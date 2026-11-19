//! Supervision: exec-provider spawn via PTY, readiness pattern, stop semantics.

use devforge_core::ipc::{Reply, Verb};
use devforge_core::server::Engine;
use devforge_core::state::ServiceState;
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

#[tokio::test]
async fn crash_after_ready_line_is_failed_never_up() {
    let tmp = tempfile::tempdir().unwrap();
    let dev = tmp.path().join(".devforge");
    std::fs::create_dir_all(&dev).unwrap();
    std::fs::write(
        dev.join("scenario.toml"),
        r#"
[scenario]
name = "t"

[services.crasher]
provider = "exec"
command = "sh -c 'echo boot; exit 5'"
ready_when = "boot"
"#,
    )
    .unwrap();
    let engine = Engine::open(tmp.path().to_path_buf()).await.unwrap();

    // The old bug: the ready line raced the exit watch and could land `up`
    // after the crash row, leaving a dead service permanently `up`.
    for _ in 0..10 {
        let t0 = std::time::Instant::now();
        let reply = engine
            .dispatch(Verb::ServiceStart {
                name: "crasher".into(),
                wait_for_ready: Some(true),
            })
            .await;
        let Reply::Ok(state) = reply else {
            panic!("start failed: {reply:?}");
        };
        assert_eq!(state["state"], json!("failed"), "{state}");
        // fast failure: no full-cap blocking wait either
        assert!(t0.elapsed() < std::time::Duration::from_secs(5), "{state}");
        assert_eq!(live_state(&engine, "crasher").await, Some("failed".into()));
    }
}

#[tokio::test]
async fn wait_for_ready_honors_start_timeout_not_a_fixed_cap() {
    let tmp = tempfile::tempdir().unwrap();
    let dev = tmp.path().join(".devforge");
    std::fs::create_dir_all(&dev).unwrap();
    std::fs::write(
        dev.join("scenario.toml"),
        r#"
[scenario]
name = "t"

[services.late]
provider = "exec"
command = "sh -c 'sleep 3; echo ready; while true; do sleep 1; done'"
ready_when = "ready"
start_timeout = 8

[services.never]
provider = "exec"
command = "sleep 30"
start_timeout = 2
"#,
    )
    .unwrap();
    let engine = Engine::open(tmp.path().to_path_buf()).await.unwrap();

    // slower than the old hard-coded 30s would have needed to prove, but the
    // point is the loop keys on the per-service timeout: up at ~3s.
    let t0 = std::time::Instant::now();
    let reply = engine
        .dispatch(Verb::ServiceStart {
            name: "late".into(),
            wait_for_ready: Some(true),
        })
        .await;
    let Reply::Ok(state) = reply else {
        panic!("start failed: {reply:?}")
    };
    assert_eq!(state["state"], json!("up"), "{state}");
    assert!(t0.elapsed() < std::time::Duration::from_secs(7));
    engine
        .dispatch(Verb::ServiceStop {
            name: "late".into(),
        })
        .await;

    // never-ready at start_timeout=2: failed promptly, not a 30s "timeout".
    let t0 = std::time::Instant::now();
    let reply = engine
        .dispatch(Verb::ServiceStart {
            name: "never".into(),
            wait_for_ready: Some(true),
        })
        .await;
    let Reply::Ok(state) = reply else {
        panic!("start failed: {reply:?}")
    };
    assert_eq!(state["state"], json!("failed"), "{state}");
    assert!(t0.elapsed() < std::time::Duration::from_secs(5), "{state}");
}

#[tokio::test]
async fn concurrent_double_start_spawns_one_run() {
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
command = "sleep 60"
"#,
    )
    .unwrap();
    let engine = Engine::open(tmp.path().to_path_buf()).await.unwrap();

    // Two starts racing: exactly one may spawn (the second sees the claim).
    let (a, b) = tokio::join!(
        engine.dispatch(Verb::ServiceStart {
            name: "sleeper".into(),
            wait_for_ready: None,
        }),
        engine.dispatch(Verb::ServiceStart {
            name: "sleeper".into(),
            wait_for_ready: None,
        })
    );
    let (Reply::Ok(a), Reply::Ok(b)) = (&a, &b) else {
        panic!("starts failed: {a:?} {b:?}")
    };
    let spawns = [a["started"].as_bool(), b["started"].as_bool()]
        .iter()
        .filter(|s| **s == Some(true))
        .count();
    assert_eq!(spawns, 1, "exactly one start may spawn: {a} {b}");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    // end-result check: exactly one child process in the root, not two
    assert_eq!(count_procs_in(tmp.path()), 1, "double-spawned children");

    // one stop suffices and leaves no orphan second child behind
    engine
        .dispatch(Verb::ServiceStop {
            name: "sleeper".into(),
        })
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(live_state(&engine, "sleeper").await, Some("idle".into()));
    assert_eq!(
        count_procs_in(tmp.path()),
        0,
        "orphan child survived the stop"
    );
}

/// Processes whose cwd is `dir` — counts spawned children end-to-end.
fn count_procs_in(dir: &std::path::Path) -> usize {
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.chars().all(|c| c.is_ascii_digit()))
        })
        .filter(|e| {
            let p = format!("/proc/{}/cwd", e.file_name().to_str().unwrap());
            std::fs::read_link(p).is_ok_and(|l| l == dir)
        })
        .count()
}

#[tokio::test]
async fn daemon_restart_reconciles_stale_state_and_open_runs() {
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
command = "sh -c 'echo boot; sleep 60'"
ready_when = "boot"
"#,
    )
    .unwrap();

    // Simulate a daemon that died mid-run: plant the rows a kill -9 leaves
    // behind — a `up` state row and a never-ended run row. The run's pid is
    // 0 (not a real group leader), so the orphan sweep must skip it.
    {
        use devforge_core::state::{Transition, TransitionCause};
        use devforge_core::store::Store;
        let store = Store::open(&dev.join("state.sqlite3")).await.unwrap();
        store
            .record_transition(&Transition {
                service: "sleeper".into(),
                from: ServiceState::Idle,
                to: ServiceState::Up,
                cause: TransitionCause::UserRequest,
                at_unix_ms: 0,
            })
            .await
            .unwrap();
        store
            .record_run_start(
                "sleeper".into(),
                None,
                Some(0),
                String::new(),
                String::new(),
                0,
            )
            .await
            .unwrap();
    }

    // Next daemon boot reconciles: no ghost `up`, no open runs.
    let engine = Engine::open(tmp.path().to_path_buf()).await.unwrap();
    engine.reconcile_boot().await.unwrap();
    assert_eq!(live_state(&engine, "sleeper").await, Some("idle".into()));

    // the run row the dead daemon never reaped is closed now
    let pids = engine.store.open_run_pids().await.unwrap();
    assert!(pids.is_empty(), "{pids:?}");
    let rows = engine.store.current_state().await.unwrap();
    assert!(
        rows.iter().all(|r| r.state == ServiceState::Idle),
        "{rows:?}"
    );

    // and a fresh start works over the reconciled rows
    let reply = engine
        .dispatch(Verb::ServiceStart {
            name: "sleeper".into(),
            wait_for_ready: Some(true),
        })
        .await;
    assert!(matches!(reply, Reply::Ok(_)));
    engine
        .dispatch(Verb::ServiceStop {
            name: "sleeper".into(),
        })
        .await;
}

/// A spawn failure (bad argv) rolls back as a `crash` transition with no
/// exit code — instant, and never the start-watch `timeout` cause (89f4490e).
#[tokio::test]
async fn spawn_failure_records_crash_not_timeout() {
    let tmp = tempfile::tempdir().unwrap();
    let dev = tmp.path().join(".devforge");
    std::fs::create_dir_all(&dev).unwrap();
    std::fs::write(
        dev.join("scenario.toml"),
        r#"
[scenario]
name = "t"

[services.bad]
provider = "exec"
command = "definitely-not-a-real-binary-xyz"
"#,
    )
    .unwrap();
    let engine = Engine::open(tmp.path().to_path_buf()).await.unwrap();

    let reply = engine
        .dispatch(Verb::ServiceStart {
            name: "bad".into(),
            wait_for_ready: Some(true),
        })
        .await;
    let Reply::Err { message } = reply else {
        panic!("bad argv must surface a spawn error: {reply:?}");
    };
    assert!(message.contains("spawn `bad`"), "{message}");

    let Reply::Ok(events) = engine
        .dispatch(Verb::EventQuery {
            filter: Some("service=bad".into()),
        })
        .await
    else {
        panic!("event query failed");
    };
    let rows = events["events"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}"); // starting, then the rollback row
    assert_eq!(
        rows[0]["payload"].as_str().unwrap(),
        "{\"cause\":\"user_request\"}"
    );
    assert_eq!(
        rows[1]["payload"].as_str().unwrap(),
        "{\"cause\":\"crash\",\"exit_code\":null}"
    );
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
