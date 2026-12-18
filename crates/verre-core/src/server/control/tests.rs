#[path = "../../../tests/fixtures/mod.rs"]
mod fixture;

use super::client::query_status;
use super::*;
use crate::{home::Home, server::local_socket::socket_path};
use tokio::net::UnixStream;

fn core_in(directory: &tempfile::TempDir) -> Arc<Core> {
    let path = directory.path();
    let home = Home::open(path.join(".verre"), path.to_owned()).unwrap();
    Core::new(home, crate::registry::Registry::default())
}

#[tokio::test]
async fn status_uses_live_core_state_and_excludes_idle_history() {
    let directory = tempfile::tempdir().unwrap();
    let core = core_in(&directory);
    core.sessions
        .insert_test_status(&core, "running", ThreadStatus::Running);
    core.sessions
        .insert_test_status(&core, "idle", ThreadStatus::Idle);
    core.sessions
        .insert_test_status(&core, "approval", ThreadStatus::AwaitingInput);
    let (mut client, mut server) = tokio::io::duplex(2048);
    let service = tokio::spawn(async move { handle(&mut server, &core, false).await });
    let result = query_status(&mut client).await.unwrap();
    assert_eq!(result.api_version, 1);
    assert!(!result.truncated);
    assert_eq!(result.sessions.len(), 2);
    assert!(result
        .sessions
        .iter()
        .any(|item| item.id == "codex:running" && item.status == ThreadStatus::Running));
    assert!(result
        .sessions
        .iter()
        .any(|item| item.id == "codex:approval" && item.status == ThreadStatus::AwaitingInput));
    service.await.unwrap().unwrap();
}

#[tokio::test]
async fn unsupported_operation_is_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let core = core_in(&directory);
    let (mut client, mut server) = tokio::io::duplex(2048);
    let service = tokio::spawn(async move { handle(&mut server, &core, false).await });
    client
        .write_all(&[b'?'; STATUS_REQUEST.len()])
        .await
        .unwrap();
    client.shutdown().await.unwrap();
    let error = service.await.unwrap().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
}

async fn frame(core: Arc<Core>, request: &str, allow: bool) -> serde_json::Value {
    let (mut client, mut server) = tokio::io::duplex(1024);
    let service = tokio::spawn(async move { handle(&mut server, &core, allow).await });
    client.write_all(request.as_bytes()).await.unwrap();
    client.write_all(b"\n").await.unwrap();
    client.shutdown().await.unwrap();
    let mut bytes = Vec::new();
    client.read_to_end(&mut bytes).await.unwrap();
    service.await.unwrap().unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn new_frames_preserve_status_privacy_and_default_deny_read() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let core = core_in(&dir);
    core.sessions
        .insert_test_status(&core, "one", ThreadStatus::AwaitingInput);
    let args = |ver, op| json!({"apiVersion":ver,"operation":op}).to_string();
    let get = json!({"op":"inspect","threadId":"codex:one"});
    let read = json!({"op":"read","threadId":"codex:one","endId":"absent"});
    let status = frame(core.clone(), &args(1, get.clone()), false).await;
    assert_eq!(
        status["result"],
        json!({"type":"observation","data":{"threadId":"codex:one","status":"awaiting_input","completion":null}})
    );
    for (line, allow, expected) in [
        (args(1, read.clone()), false, "results_disabled"),
        (args(1, read), true, "unknown_completion"),
        (
            args(1, json!({"op":"inspect","threadId":"absent"})),
            false,
            "thread_not_resident",
        ),
        (
            args(
                1,
                json!({"op":"inspect","threadId":"codex:one","after":"wrong"}),
            ),
            false,
            "unknown_completion",
        ),
        (args(2, get), false, "unsupported_version"),
        (
            args(1, json!({"op":"inspect","threadId":""})),
            false,
            "invalid_request",
        ),
        (
            args(
                1,
                json!({"op":"inspect","threadId":"codex:one","write":true}),
            ),
            false,
            "invalid_request",
        ),
        (
            args(1, json!({"op":"send","threadId":"codex:one"})),
            true,
            "invalid_request",
        ),
    ] {
        assert_eq!(
            frame(core.clone(), &line, allow).await["result"],
            json!({"type":"fault","data":expected})
        );
    }
}

#[tokio::test]
async fn oversized_frame_is_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let core = core_in(&dir);
    let (mut client, mut server) = tokio::io::duplex(2 * MAX_REQUEST_BYTES as usize);
    let service = tokio::spawn(async move { handle(&mut server, &core, false).await });
    client
        .write_all(&vec![b'x'; MAX_REQUEST_BYTES as usize + 1])
        .await
        .unwrap();
    assert_eq!(
        service.await.unwrap().unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

#[tokio::test]
async fn control_uses_a_private_same_user_socket_when_enabled() {
    let directory = tempfile::tempdir().unwrap();
    let core = core_in(&directory);
    let root = core.home.root().to_owned();
    let mut service = super::super::Server::bind(core, Some(0)).await.unwrap();
    let port = service.address().port();
    let path = socket_path(&root, "control", port).unwrap();
    assert!(!path.exists());
    service.enable_local_control().unwrap();

    let (stop, stopped) = tokio::sync::oneshot::channel();
    let running = tokio::spawn(service.serve(async {
        let _ = stopped.await;
    }));
    let mut stream = UnixStream::connect(&path).await.unwrap();
    check_peer(&stream).unwrap();
    assert!(query_status(&mut stream).await.unwrap().sessions.is_empty());
    stop.send(()).unwrap();
    running.await.unwrap().unwrap();
    assert!(!path.exists());
}

#[tokio::test]
async fn two_consumers_read_the_same_real_session_result_without_duplicate_work() {
    use serde_json::json;
    use std::sync::atomic::Ordering;
    use verre_agent_api::Agent;
    use verre_proto::{
        rpc::{ThreadRespondParams, ThreadStartParams},
        ContentBlock, RequestResolution,
    };
    let dir = tempfile::tempdir().unwrap();
    let fake = Arc::new(fixture::Fake {
        cwd: dir.path().to_owned(),
        authenticated: Arc::new(true.into()),
        ..Default::default()
    });
    let core = Core::new(
        Home::open(dir.path().join(".verre"), dir.path().to_owned()).unwrap(),
        crate::registry::Registry::new([fake.clone() as Arc<dyn Agent>]).unwrap(),
    );
    core.handoff_capture.enable(true);
    let (summary, thread) = core
        .start(ThreadStartParams {
            agent_id: "fake".into(),
            cwd: dir.path().to_string_lossy().into_owned(),
            content: vec![ContentBlock::Text {
                text: "private operator prompt".into(),
            }],
            options: Default::default(),
            client_message_id: None,
            recover_only: None,
        })
        .await
        .unwrap();
    let get =
        json!({"apiVersion":1,"operation":{"op":"inspect","threadId":summary.id}}).to_string();
    timeout(Duration::from_secs(2), async {
        while frame(core.clone(), &get, false).await["result"]["data"]["status"] != "awaiting_input"
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    thread
        .respond(ThreadRespondParams {
            thread_id: summary.id.clone(),
            request_id: "permission".into(),
            resolution: RequestResolution::Selected {
                option_id: "allow".into(),
            },
        })
        .await
        .unwrap();
    let selected = timeout(Duration::from_secs(2), async {
        loop {
            let result = frame(core.clone(), &get, false).await;
            if let Some(end) = result["result"]["data"]["completion"]["endId"].as_str() {
                break end.to_owned();
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let read =
        json!({"apiVersion":1,"operation":{"op":"read","threadId":summary.id,"endId":selected}})
            .to_string();
    assert_eq!(
        frame(core.clone(), &read, false).await["result"]["data"],
        "results_disabled"
    );
    let (a, b) = tokio::join!(
        frame(core.clone(), &read, true),
        frame(core.clone(), &read, true)
    );
    assert_eq!(a, b);
    assert_eq!(a["result"]["data"]["text"], "Fake stream");
    assert_eq!(a["result"]["data"]["truncated"], false);
    assert!(!a.to_string().contains("private operator prompt"));
    assert_eq!(fake.starts.load(Ordering::Relaxed), 1);
    assert_eq!(fake.prompts.lock().unwrap().len(), 1);
    assert_eq!(fake.attaches.load(Ordering::Relaxed), 0);
    core.shutdown().await;
}
