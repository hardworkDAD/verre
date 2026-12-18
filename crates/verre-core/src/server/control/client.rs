use std::{io, time::Duration};

use serde::{de::DeserializeOwned, Serialize};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::UnixStream,
    time::{sleep, timeout},
};
use verre_proto::{StopReason, ThreadStatus};

use super::{
    super::local_socket::{check_peer, socket_path},
    wire::{invalid, Operation, Reply, Request, Response, MAX_REQUEST_BYTES},
    ControlStatus, MAX_RESPONSE_BYTES, SOCKET_TIMEOUT, STATUS_REQUEST, VERSION,
};
use crate::{
    home::Home,
    sessions::handoff::{Answer, Observation},
};

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WaitOutcome {
    Completed,
    Cancelled,
    Refused,
    MaxTokens,
    AwaitingInput,
    Failed,
    TimedOut,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WaitResult {
    pub outcome: WaitOutcome,
    pub observation: Option<Observation>,
}

async fn connect(port: u16) -> io::Result<UnixStream> {
    let (root, _) = Home::discovery_paths().map_err(io::Error::other)?;
    let stream = UnixStream::connect(socket_path(&root, "control", port)?).await?;
    check_peer(&stream)?;
    Ok(stream)
}

fn timed_out(_: tokio::time::error::Elapsed) -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "Verre local control service did not respond",
    )
}

async fn exchange<S, T>(stream: &mut S, request: &[u8]) -> io::Result<T>
where
    S: AsyncRead + AsyncWrite + Unpin,
    T: DeserializeOwned,
{
    stream.write_all(request).await?;
    stream.shutdown().await?;
    let mut bytes = Vec::new();
    stream
        .take(MAX_RESPONSE_BYTES + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() as u64 > MAX_RESPONSE_BYTES {
        return Err(invalid("Control response too large"));
    }
    serde_json::from_slice(&bytes).map_err(Into::into)
}

pub(super) async fn query_status<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
) -> io::Result<ControlStatus> {
    let result: ControlStatus = exchange(stream, STATUS_REQUEST).await?;
    if result.api_version != VERSION {
        return Err(invalid("Unsupported Verre control version"));
    }
    Ok(result)
}

pub async fn read_control_status(port: u16) -> io::Result<ControlStatus> {
    timeout(SOCKET_TIMEOUT, async {
        query_status(&mut connect(port).await?).await
    })
    .await
    .map_err(timed_out)?
}

async fn request(port: u16, operation: Operation) -> io::Result<Reply> {
    operation.validate()?;
    let mut frame = serde_json::to_vec(&Request {
        api_version: VERSION,
        operation,
    })?;
    frame.push(b'\n');
    if frame.len() as u64 > MAX_REQUEST_BYTES {
        return Err(invalid("Control request too large"));
    }
    let res: Response = timeout(SOCKET_TIMEOUT, async {
        exchange(&mut connect(port).await?, &frame).await
    })
    .await
    .map_err(timed_out)??;
    if res.api_version != VERSION {
        return Err(invalid("Unsupported Verre control version"));
    }
    match res.result {
        Reply::Fault(f) => Err(f.error()),
        other => Ok(other),
    }
}

pub async fn control_get(
    port: u16,
    thread_id: &str,
    after: Option<&str>,
) -> io::Result<Observation> {
    match request(
        port,
        Operation::Inspect {
            thread_id: thread_id.into(),
            after: after.map(Into::into),
        },
    )
    .await?
    {
        Reply::Observation(value) => Ok(value),
        _ => Err(invalid("Unexpected response to control get")),
    }
}

pub async fn control_read(port: u16, thread_id: &str, end_id: &str) -> io::Result<Answer> {
    match request(
        port,
        Operation::Read {
            thread_id: thread_id.into(),
            end_id: end_id.into(),
        },
    )
    .await?
    {
        Reply::Answer(value) => Ok(value),
        _ => Err(invalid("Unexpected response to control read")),
    }
}

pub async fn control_wait(
    port: u16,
    thread_id: &str,
    after: Option<&str>,
    seconds: u16,
) -> io::Result<WaitResult> {
    wait_for(seconds, after.map(str::to_owned), |cursor| async move {
        control_get(port, thread_id, cursor.as_deref()).await
    })
    .await
}

// The deadline belongs to the caller, not the daemon: a disconnection never cancels a turn,
// and a waiting consumer holds neither a server worker nor the thread's timeline lock.
async fn wait_for<F, Fut>(
    seconds: u16,
    mut cursor: Option<String>,
    mut observe: F,
) -> io::Result<WaitResult>
where
    F: FnMut(Option<String>) -> Fut,
    Fut: std::future::Future<Output = io::Result<Observation>>,
{
    if !(1..=300).contains(&seconds) {
        return Err(invalid("Wait timeout must be between 1 and 300 seconds"));
    }
    let mut last = None;
    let mut first = true;
    let waited = timeout(Duration::from_secs(seconds.into()), async {
        loop {
            let mut observation = observe(cursor.clone()).await?;
            // Without an explicit cursor, follow the turn already running at first contact.
            // A prior success must not mask a newer approval request or unmarked failure.
            if first && cursor.is_none() {
                match observation.status {
                    ThreadStatus::Running | ThreadStatus::AwaitingInput => {
                        cursor = observation.completion.take().map(|end| end.end_id);
                    }
                    ThreadStatus::Error
                        if !observation
                            .completion
                            .as_ref()
                            .is_some_and(|end| end.stop_reason == StopReason::Error) =>
                    {
                        observation.completion = None;
                    }
                    _ => {}
                }
            }
            first = false;
            let outcome = match (
                observation.completion.as_ref().map(|v| v.stop_reason),
                observation.status,
            ) {
                (Some(reason), _) => Some(match reason {
                    StopReason::EndTurn => WaitOutcome::Completed,
                    StopReason::Error => WaitOutcome::Failed,
                    StopReason::Cancelled => WaitOutcome::Cancelled,
                    StopReason::Refusal => WaitOutcome::Refused,
                    StopReason::MaxTokens => WaitOutcome::MaxTokens,
                }),
                (_, ThreadStatus::AwaitingInput) => Some(WaitOutcome::AwaitingInput),
                (_, ThreadStatus::Error) => Some(WaitOutcome::Failed),
                _ => None,
            };
            if let Some(outcome) = outcome {
                return Ok(WaitResult {
                    outcome,
                    observation: Some(observation),
                });
            }
            last = Some(observation);
            sleep(Duration::from_millis(750)).await;
        }
    })
    .await;
    match waited {
        Ok(result) => result,
        Err(elapsed) if last.is_none() => Err(timed_out(elapsed)),
        Err(_) => Ok(WaitResult {
            outcome: WaitOutcome::TimedOut,
            observation: last,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::handoff::Completion;

    fn observed(status: ThreadStatus, reason: Option<StopReason>) -> Observation {
        Observation {
            thread_id: "test:1".into(),
            status,
            completion: reason.map(|stop_reason| Completion {
                end_id: "end".into(),
                stop_reason,
            }),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn wait_distinguishes_all_terminal_and_nonterminal_outcomes() {
        for (status, reason, expected) in [
            (
                ThreadStatus::Idle,
                Some(StopReason::EndTurn),
                WaitOutcome::Completed,
            ),
            (
                ThreadStatus::Idle,
                Some(StopReason::MaxTokens),
                WaitOutcome::MaxTokens,
            ),
            (
                ThreadStatus::Idle,
                Some(StopReason::Refusal),
                WaitOutcome::Refused,
            ),
            (
                ThreadStatus::Idle,
                Some(StopReason::Cancelled),
                WaitOutcome::Cancelled,
            ),
            (
                ThreadStatus::Error,
                Some(StopReason::Error),
                WaitOutcome::Failed,
            ),
            (
                ThreadStatus::AwaitingInput,
                None,
                WaitOutcome::AwaitingInput,
            ),
            (ThreadStatus::Error, None, WaitOutcome::Failed),
            (ThreadStatus::Idle, None, WaitOutcome::TimedOut),
            (ThreadStatus::Running, None, WaitOutcome::TimedOut),
        ] {
            let result = wait_for(1, None, |_| {
                std::future::ready(Ok(observed(status, reason)))
            })
            .await
            .unwrap();
            assert_eq!(result.outcome, expected);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_wait_never_mistakes_a_previous_success_for_the_active_turn() {
        for (status, expected) in [
            (ThreadStatus::AwaitingInput, WaitOutcome::AwaitingInput),
            (ThreadStatus::Error, WaitOutcome::Failed),
        ] {
            let result = wait_for(1, None, |_| {
                std::future::ready(Ok(observed(status, Some(StopReason::EndTurn))))
            })
            .await
            .unwrap();
            assert_eq!(result.outcome, expected);
            assert!(result.observation.unwrap().completion.is_none());
        }
        let mut count = 0;
        let waited = wait_for(3, None, |cursor| {
            count += 1;
            let mut obs = observed(ThreadStatus::Running, Some(StopReason::EndTurn));
            if count == 1 {
                assert!(cursor.is_none());
            } else {
                assert_eq!(cursor.as_deref(), Some("end"));
                obs.completion.as_mut().unwrap().end_id = "next".into();
            }
            std::future::ready(Ok(obs))
        })
        .await
        .unwrap();
        assert_eq!(count, 2);
        assert_eq!(
            waited.observation.unwrap().completion.unwrap().end_id,
            "next"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wait_observes_transition_but_does_not_hide_a_missing_session_or_service() {
        let mut count = 0;
        let result = wait_for(3, None, |_| {
            count += 1;
            std::future::ready(Ok(observed(
                ThreadStatus::Running,
                (count == 2).then_some(StopReason::EndTurn),
            )))
        })
        .await
        .unwrap();
        assert_eq!(result.outcome, WaitOutcome::Completed);
        assert_eq!(count, 2);
        assert_eq!(
            wait_for(1, None, |_| std::future::ready(Err(
                io::ErrorKind::NotFound.into()
            )))
            .await
            .unwrap_err()
            .kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            wait_for(1, None, |_| std::future::pending())
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
    }
}
