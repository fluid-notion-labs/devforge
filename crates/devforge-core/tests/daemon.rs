//! IPC round-trip: verb in, Reply out, over a real unix socket.

use std::sync::Arc;

use devforge_core::ipc::{Reply, Verb};
use devforge_core::server::Engine;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

async fn connect(
    socket: &std::path::Path,
) -> (
    tokio::io::Lines<tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>>,
    tokio::net::unix::OwnedWriteHalf,
) {
    let stream = UnixStream::connect(socket).await.unwrap();
    let (r, w) = stream.into_split();
    (BufReader::new(r).lines(), w)
}

async fn roundtrip(
    reader: &mut tokio::io::Lines<tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>>,
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    verb: &Verb,
) -> Reply {
    let mut line = serde_json::to_vec(verb).unwrap();
    line.push(b'\n');
    writer.write_all(&line).await.unwrap();
    let out = reader.next_line().await.unwrap().unwrap();
    serde_json::from_str(&out).unwrap()
}

#[tokio::test]
async fn status_roundtrip_and_unknown_verb() {
    let tmp = tempfile::tempdir().unwrap();
    let socket = tmp.path().join(".devforge/socket");
    std::fs::create_dir_all(tmp.path().join(".devforge")).unwrap();

    let engine = Arc::new(Engine::open(tmp.path().to_path_buf()).await.unwrap());
    tokio::spawn(engine.serve());
    // wait for bind
    for _ in 0..50 {
        if UnixStream::connect(&socket).await.is_ok() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let (mut reader, mut writer) = connect(&socket).await;
    let _ = reader;

    match roundtrip(&mut reader, &mut writer, &Verb::ScenarioStatus).await {
        Reply::Ok(v) => {
            assert_eq!(v["services"], serde_json::json!([]));
            assert!(v["name"].is_string());
        }
        other => panic!("expected Ok, got {other:?}"),
    }

    match roundtrip(
        &mut reader,
        &mut writer,
        &Verb::ScenarioStart {
            profile: Some("nope".into()),
        },
    )
    .await
    {
        Reply::Err { message } => assert!(message.contains("not defined"), "{message}"),
        other => panic!("expected Err, got {other:?}"),
    }

    match roundtrip(
        &mut reader,
        &mut writer,
        &Verb::ServiceLogs {
            name: "web".into(),
            tail: None,
            before: None,
        },
    )
    .await
    {
        Reply::Err { message } => assert!(message.contains("unknown service"), "{message}"),
        other => panic!("expected Err, got {other:?}"),
    }
}

#[tokio::test]
async fn second_bind_rejected_while_daemon_live() {
    let tmp = tempfile::tempdir().unwrap();
    let engine = Arc::new(Engine::open(tmp.path().to_path_buf()).await.unwrap());
    tokio::spawn(engine.clone().serve());
    let socket = engine.socket_path().await;
    for _ in 0..50 {
        if UnixStream::connect(&socket).await.is_ok() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let second = Arc::new(Engine::open(tmp.path().to_path_buf()).await.unwrap());
    let err = second.serve().await.unwrap_err();
    assert!(err.to_string().contains("already answers"), "{err}");
}

#[tokio::test]
async fn stream_subscriber_receives_events() {
    let tmp = tempfile::tempdir().unwrap();
    let engine = Arc::new(Engine::open(tmp.path().to_path_buf()).await.unwrap());
    tokio::spawn(engine.clone().serve());
    let socket = engine.socket_path().await;
    for _ in 0..50 {
        if UnixStream::connect(&socket).await.is_ok() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let (_reader, _writer) = connect(&socket).await;

    // Subscribe: first line is the Ok framing reply, then pushed events.
    use tokio::io::AsyncWriteExt;
    let mut sub = UnixStream::connect(&socket).await.unwrap();
    sub.write_all(b"{\"verb\":\"subscribe\"}\n").await.unwrap();
    let mut sub_lines = tokio::io::BufReader::new(sub).lines();
    let framing = sub_lines.next_line().await.unwrap().unwrap();
    assert!(framing.contains("\"subscribed\""));

    tokio::time::sleep(std::time::Duration::from_millis(50)).await; // let the pump start
    engine.emit(devforge_core::ipc::StreamEvent::BuildSignal {
        service: "web".into(),
        signal: "test-signal".into(),
    });
    let event = sub_lines.next_line().await.unwrap().unwrap();
    let parsed: devforge_core::ipc::StreamEvent = serde_json::from_str(&event).unwrap();
    match parsed {
        devforge_core::ipc::StreamEvent::BuildSignal { service, signal } => {
            assert_eq!((service.as_str(), signal.as_str()), ("web", "test-signal"));
        }
        other => panic!("expected BuildSignal, got {other:?}"),
    }
}

#[tokio::test]
async fn logs_page_paginates_backwards() {
    let tmp = tempfile::tempdir().unwrap();
    let dev = tmp.path().join(".devforge");
    std::fs::create_dir_all(&dev).unwrap();
    std::fs::write(
        dev.join("scenario.toml"),
        r#"
[scenario]
name = "t"
[services.web]
provider = "exec"
command = '''sh -c 'echo boot; while true; do sleep 1; done' '''
[services.ghost]
provider = "exec"
command = "true"
"#,
    )
    .unwrap();
    let engine = Engine::open(tmp.path().to_path_buf()).await.unwrap();
    engine
        .dispatch(Verb::ServiceStart {
            name: "web".into(),
            wait_for_ready: None,
        })
        .await;

    // write 7 log rows through the store
    let now = devforge_core::supervisor::now_ms();
    for i in 0..7 {
        engine
            .store
            .append_log("ghost".into(), format!("line-{i}"), now + i)
            .await
            .unwrap();
    }

    // latest page: 3 newest, oldest last, has_more true
    let reply = engine
        .dispatch(Verb::ServiceLogs {
            name: "ghost".into(),
            tail: Some(3),
            before: None,
        })
        .await;
    let Reply::Ok(v) = reply else { panic!() };
    let lines: Vec<&str> = v["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["line"].as_str().unwrap())
        .collect();
    assert_eq!(lines, vec!["line-4", "line-5", "line-6"]);
    assert_eq!(v["has_more"], serde_json::json!(true));

    // next older page: strictly older than line-4's `at`
    let before = v["lines"][0]["at"].as_u64().unwrap();
    let reply = engine
        .dispatch(Verb::ServiceLogs {
            name: "ghost".into(),
            tail: Some(3),
            before: Some(before),
        })
        .await;
    let Reply::Ok(v) = reply else { panic!() };
    let lines: Vec<&str> = v["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["line"].as_str().unwrap())
        .collect();
    assert_eq!(lines, vec!["line-1", "line-2", "line-3"]);

    // exhaustive page: everything older than line-2, no more
    let before = v["lines"][1]["at"].as_u64().unwrap();
    let reply = engine
        .dispatch(Verb::ServiceLogs {
            name: "ghost".into(),
            tail: Some(3),
            before: Some(before),
        })
        .await;
    let Reply::Ok(v) = reply else { panic!() };
    let lines: Vec<&str> = v["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["line"].as_str().unwrap())
        .collect();
    assert_eq!(lines, vec!["line-0", "line-1"]);
    assert_eq!(v["has_more"], serde_json::json!(false));
}
