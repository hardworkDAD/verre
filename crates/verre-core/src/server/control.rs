use std::{io, path::Path, sync::Arc, time::Duration};

use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::UnixStream,
    time::timeout,
};
use verre_proto::ThreadStatus;

use crate::{home::Home, Core};

use super::local_socket::{self, check_peer, socket_path, LocalListener};

const VERSION: u8 = 1;
const STATUS_REQUEST: &[u8] = b"verre-control/1 status\n";
const MAX_SESSIONS: usize = 128;
const MAX_RESPONSE_BYTES: u64 = 128 * 1024;
const SOCKET_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlStatus {
    pub api_version: u8,
    pub service_version: String,
    pub sessions: Vec<SessionStatus>,
    pub truncated: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStatus {
    pub id: String,
    pub agent_id: String,
    pub status: ThreadStatus,
    pub live: bool,
    pub updated_at: i64,
}

fn snapshot(core: &Core) -> ControlStatus {
    let mut sessions: Vec<_> = core
        .sessions
        .snapshot()
        .into_iter()
        .filter_map(|thread| {
            let data = thread.summary();
            let busy = matches!(
                data.status,
                ThreadStatus::Running | ThreadStatus::AwaitingInput
            );
            if !busy && !data.live {
                return None;
            }
            Some(SessionStatus {
                id: data.id,
                agent_id: data.agent_id,
                status: data.status,
                live: data.live,
                updated_at: data.updated_at,
            })
        })
        .collect();
    sessions.sort_unstable_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    let truncated = sessions.len() > MAX_SESSIONS;
    sessions.truncate(MAX_SESSIONS);
    ControlStatus {
        api_version: VERSION,
        service_version: env!("CARGO_PKG_VERSION").into(),
        sessions,
        truncated,
    }
}

pub(super) fn bind(root: &Path, port: u16) -> io::Result<LocalListener> {
    local_socket::bind(root, "control", port)
}

pub(super) async fn serve(listener: LocalListener, core: Arc<Core>) {
    while let Ok((mut stream, _)) = listener.listener.accept().await {
        if check_peer(&stream).is_err() {
            continue;
        }
        let _ = timeout(SOCKET_TIMEOUT, handle(&mut stream, &core)).await;
    }
}

async fn handle<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut S, core: &Core) -> io::Result<()> {
    let mut request = [0; STATUS_REQUEST.len()];
    stream.read_exact(&mut request).await?;
    if request.as_slice() != STATUS_REQUEST {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Unrecognized control request",
        ));
    }
    let mut response = serde_json::to_vec(&snapshot(core))?;
    if response.len() as u64 >= MAX_RESPONSE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Control response too large",
        ));
    }
    response.push(b'\n');
    stream.write_all(&response).await
}

pub async fn read_control_status(port: u16) -> io::Result<ControlStatus> {
    let (root, _) = Home::discovery_paths().map_err(io::Error::other)?;
    timeout(SOCKET_TIMEOUT, async {
        let mut stream = UnixStream::connect(socket_path(&root, "control", port)?).await?;
        check_peer(&stream)?;
        query_status(&mut stream).await
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Verre control request timed out"))?
}

async fn query_status<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
) -> io::Result<ControlStatus> {
    stream.write_all(STATUS_REQUEST).await?;
    stream.shutdown().await?;
    let mut bytes = Vec::new();
    stream
        .take(MAX_RESPONSE_BYTES + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() as u64 > MAX_RESPONSE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Control response too large",
        ));
    }
    let status: ControlStatus = serde_json::from_slice(&bytes)?;
    if status.api_version != VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Unsupported Verre control version",
        ));
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let service = tokio::spawn(async move { handle(&mut server, &core).await });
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
        let service = tokio::spawn(async move { handle(&mut server, &core).await });
        client
            .write_all(&[b'?'; STATUS_REQUEST.len()])
            .await
            .unwrap();
        client.shutdown().await.unwrap();
        let error = service.await.unwrap().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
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
}
