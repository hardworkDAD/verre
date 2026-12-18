use std::{io, path::Path, sync::Arc, time::Duration};

use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    task::JoinSet,
    time::timeout,
};
use verre_proto::ThreadStatus;

use crate::Core;
mod client;
mod wire;

pub use client::{
    control_get, control_read, control_wait, read_control_status, WaitOutcome, WaitResult,
};

use wire::{invalid, respond, Request, Response, MAX_REQUEST_BYTES};

use super::local_socket::{self, check_peer, LocalListener};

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

pub(super) async fn serve(listener: LocalListener, core: Arc<Core>, allow_results: bool) {
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            _ = clients.join_next(), if !clients.is_empty() => {},
            connection = listener.listener.accept(), if clients.len() < 16 => {
                let Ok((mut stream, _)) = connection else { break };
                if check_peer(&stream).is_ok() {
                    let core = core.clone();
                    clients.spawn(async move { let _ = timeout(SOCKET_TIMEOUT, handle(&mut stream, &core, allow_results)).await; });
                }
            }
        }
    }
}

async fn handle<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    core: &Core,
    allow_results: bool,
) -> io::Result<()> {
    let mut line = Vec::new();
    BufReader::new((&mut *stream).take(MAX_REQUEST_BYTES + 1))
        .read_until(b'\n', &mut line)
        .await?;
    if line.len() as u64 > MAX_REQUEST_BYTES || line.last() != Some(&b'\n') {
        return Err(invalid("Invalid local control request frame"));
    }
    let mut bytes = if line == STATUS_REQUEST {
        serde_json::to_vec(&snapshot(core))?
    } else {
        let result = match serde_json::from_slice::<Request>(&line) {
            Ok(request) => respond(core, request, allow_results),
            Err(_) => wire::Reply::Fault(wire::Fault::InvalidRequest),
        };
        serde_json::to_vec(&Response {
            api_version: VERSION,
            result,
        })?
    };
    if bytes.len() as u64 >= MAX_RESPONSE_BYTES {
        return Err(invalid("Control response too large"));
    }
    bytes.push(b'\n');
    stream.write_all(&bytes).await
}

#[cfg(test)]
mod tests;
