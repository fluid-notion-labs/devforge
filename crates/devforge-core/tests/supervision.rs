//! Supervision: exec-provider spawn via PTY, readiness pattern, stop semantics.

use devforge_core::ipc::{Reply, Verb};
use devforge_core::server::Engine;
use serde_json::json;

#[tokio::test]
async fn start_ready_stop_cycle() {
    let tmp = tempfile::tempdir().unwrap();
    let dev = tmp.path().join(".devforge");
    std::fs::create_dir_all(&dev).unwrap();
    std::fs::write(
        dev.join("scenario.toml"),
        r#"
[scenario]
name = "t"

[services.sleeper]
provider = "exec"
command = "sh -c 'echo boot; while true; do sleep 1; done'"
ready_when = "boot"

[jobs.nothing]
command = "true"
"#,
    )
    .unwrap();

    let engine = Engine::open(tmp.path().to_path_buf()).await.unwrap();

    // start with wait_for_ready → state up
    let reply = engine
        .dispatch(Verb::ServiceStart {
            name: "sleeper".into(),
            wait_for_ready: Some(true),
        })
        .await;
    let Reply::Ok(state) = reply else {
        panic!("start failed: {reply:?}");
    };
    assert_eq!(state["state"], json!("up"), "{state}");

    // status shows live up state across the IPC surface of truth
    let reply = engine.dispatch(Verb::ScenarioStatus).await;
    let Reply::Ok(status) = reply else {
        panic!("status failed")
    };
    assert_eq!(status["services"][0]["state"], json!("up"), "{status}");

    // stop → state idle; logs recorded
    let reply = engine
        .dispatch(Verb::ServiceStop {
            name: "sleeper".into(),
        })
        .await;
    matches!(reply, Reply::Ok(_));

    let status = engine.dispatch(Verb::ScenarioStatus).await;
    let Reply::Ok(status) = status else {
        panic!("status failed")
    };
    assert_eq!(status["services"][0]["state"], json!("idle"), "{status}");

    let reply = engine
        .dispatch(Verb::ServiceLogs {
            name: "sleeper".into(),
            tail: None,
            before: None,
        })
        .await;
    let Reply::Ok(logs) = reply else {
        panic!("logs failed")
    };
    let lines = logs["lines"].as_array().unwrap();
    assert!(
        lines
            .iter()
            .any(|l| l["line"].as_str().unwrap().contains("boot")),
        "boot line missing in log tail: {lines:?}"
    );
}

#[tokio::test]
async fn job_run_records_result() {
    let tmp = tempfile::tempdir().unwrap();
    let dev = tmp.path().join(".devforge");
    std::fs::create_dir_all(&dev).unwrap();
    std::fs::write(
        dev.join("scenario.toml"),
        r#"
[scenario]
name = "t"

[jobs.echoer]
command = "echo hello-from-job"
"#,
    )
    .unwrap();
    let engine = Engine::open(tmp.path().to_path_buf()).await.unwrap();

    let reply = engine
        .dispatch(Verb::JobRun {
            name: "echoer".into(),
        })
        .await;
    let Reply::Ok(v) = reply else {
        panic!("job failed: {reply:?}")
    };
    assert_eq!(v["exit_code"], serde_json::json!(0));
    assert_eq!(v["success"], serde_json::json!(true));
    assert!(
        v["tail"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l.as_str().unwrap().contains("hello-from-job"))
    );

    // fail case
    std::fs::write(
        dev.join("scenario.toml"),
        r#"
[scenario]
name = "t"

[jobs.failer]
command = "sh -c 'echo oops >&2; exit 3'"
"#,
    )
    .unwrap();
    engine.dispatch(Verb::ScenarioReload).await;
    let reply = engine
        .dispatch(Verb::JobRun {
            name: "failer".into(),
        })
        .await;
    let Reply::Ok(v) = reply else {
        panic!("job failed: {reply:?}")
    };
    assert_eq!(v["exit_code"], serde_json::json!(3));
    assert_eq!(v["success"], serde_json::json!(false));
    assert!(
        v["tail"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l.as_str().unwrap().contains("oops"))
    );

    // unknown job
    let reply = engine
        .dispatch(Verb::JobRun {
            name: "nope".into(),
        })
        .await;
    assert!(matches!(reply, Reply::Err { .. }));
}

#[tokio::test]
async fn staleness_badges_and_stamps() {
    let tmp = tempfile::tempdir().unwrap();
    let dev = tmp.path().join(".devforge");
    std::fs::create_dir_all(&dev).unwrap();
    std::fs::create_dir_all(tmp.path().join("src")).unwrap();
    std::fs::write(tmp.path().join("src/core.rs"), "fn a() {}").unwrap();
    std::fs::write(
        dev.join("scenario.toml"),
        r#"
[scenario]
name = "t"

[jobs.setup]
command = "echo fine"
stale_when = ["src/**"]
"#,
    )
    .unwrap();
    let engine = Engine::open(tmp.path().to_path_buf()).await.unwrap();

    // stale before any clean run: stamp missing
    let reply = engine.dispatch(Verb::ScenarioStatus).await;
    let Reply::Ok(v) = reply else { panic!() };
    assert_eq!(v["jobs"][0]["stale"], serde_json::json!(true));

    // clean run stamps → no longer stale
    let reply = engine
        .dispatch(Verb::JobRun {
            name: "setup".into(),
        })
        .await;
    assert!(matches!(reply, Reply::Ok(_)));
    let reply = engine.dispatch(Verb::ScenarioStatus).await;
    let Reply::Ok(v) = reply else { panic!() };
    assert_eq!(v["jobs"][0]["stale"], serde_json::json!(false));

    // touch a watched file → stale again
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(tmp.path().join("src/core.rs"), "fn b() {}").unwrap();
    let reply = engine.dispatch(Verb::ScenarioStatus).await;
    let Reply::Ok(v) = reply else { panic!() };
    assert_eq!(v["jobs"][0]["stale"], serde_json::json!(true));
}

#[tokio::test]
async fn watchdog_stops_idle_lazy_service() {
    let tmp = tempfile::tempdir().unwrap();
    let dev = tmp.path().join(".devforge");
    std::fs::create_dir_all(&dev).unwrap();
    std::fs::write(
        dev.join("scenario.toml"),
        r#"
[scenario]
name = "t"
[watchdog]
lazy_idle_stop = "1s"

[services.sleepy]
provider = "exec"
command = '''sh -c 'echo booted; sleep 60' '''
ready_when = "booted"
lazy = true
"#,
    )
    .unwrap();
    let engine = Engine::open(tmp.path().to_path_buf()).await.unwrap();
    let reply = engine
        .dispatch(Verb::ServiceStart {
            name: "sleepy".into(),
            wait_for_ready: None,
        })
        .await;
    assert!(matches!(reply, Reply::Ok(_)));
    engine.watchdog_tick().await.unwrap(); // fresh — under the idle window
    assert_eq!(live_state(&engine, "sleepy").await, Some("starting".into()));

    // past the idle window with no new stdout → stop; poll until it lands
    for _ in 0..30 {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        engine.watchdog_tick().await.unwrap();
        if live_state(&engine, "sleepy").await.as_deref() != Some("up") {
            break;
        }
    }
    assert_eq!(live_state(&engine, "sleepy").await, Some("idle".into()));
}

#[tokio::test]
async fn npm_preflight_refuses_missing_node_modules() {
    let tmp = tempfile::tempdir().unwrap();
    let dev = tmp.path().join(".devforge");
    std::fs::create_dir_all(&dev).unwrap();
    std::fs::write(
        dev.join("scenario.toml"),
        r#"
[scenario]
name = "t"
[services.web]
provider = "npm"
script = "dev"
cwd = "web"
"#,
    )
    .unwrap();
    let engine = Engine::open(tmp.path().to_path_buf()).await.unwrap();

    // cwd exists but has no package.json / node_modules → refuse with hint
    std::fs::create_dir_all(tmp.path().join("web")).unwrap();
    let reply = engine
        .dispatch(Verb::ServiceStart {
            name: "web".into(),
            wait_for_ready: None,
        })
        .await;
    let Reply::Err { message } = reply else {
        panic!("expected preflight error, got {reply:?}");
    };
    assert!(message.contains("node_modules"), "{message}");
    assert!(message.contains("npm install"), "{message}");
    // no live entry: the service stayed in its pre-spawn state
    assert_eq!(live_state(&engine, "web").await, Some("idle".into()));
}

/// ScenarioStatus view: service state as the reply serializes it.
async fn live_state(engine: &Engine, name: &str) -> Option<String> {
    let Reply::Ok(status) = engine.dispatch(Verb::ScenarioStatus).await else {
        return None;
    };
    status["services"]
        .as_array()?
        .iter()
        .find(|s| s["name"] == json!(name))
        .and_then(|s| s["state"].as_str().map(String::from))
}
