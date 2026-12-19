use std::{future::Future, net::SocketAddrV4, time::Duration};

use reqwest::{redirect::Policy, Client, StatusCode};
use verre_proto::rpc::AuthSession;

use crate::error::RemoteError;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESPONSE_BYTES: usize = 1024;

#[derive(Debug, PartialEq, Eq)]
enum ExchangeError {
    Rejected,
    Interrupted,
    Unexpected,
}

pub fn valid_ssh_ticket(ticket: &str) -> bool {
    ticket.strip_prefix("ssh_").is_some_and(|secret| {
        secret.len() == 64
            && secret
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

pub async fn sign_in<F, Fut>(
    address: SocketAddrV4,
    manual: Option<&str>,
    fresh_ticket: F,
) -> Result<String, RemoteError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<String, RemoteError>>,
{
    sign_in_with_prefetched(address, manual, None, fresh_ticket).await
}

pub async fn sign_in_with_prefetched<F, Fut>(
    address: SocketAddrV4,
    manual: Option<&str>,
    prefetched_ticket: Option<String>,
    mut fresh_ticket: F,
) -> Result<String, RemoteError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<String, RemoteError>>,
{
    let client = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|_| {
            if manual.is_some() {
                RemoteError::ManualTokenUnavailable
            } else {
                RemoteError::AutoLoginUnavailable
            }
        })?;
    let endpoint = format!("http://{address}/api/auth/local");
    if let Some(token) = manual {
        return exchange(&client, &endpoint, token).await.map_err(|error| {
            if error == ExchangeError::Rejected {
                RemoteError::ManualTokenRejected
            } else {
                RemoteError::ManualTokenUnavailable
            }
        });
    }

    let ticket = match prefetched_ticket {
        Some(ticket) => ticket,
        None => fresh_ticket().await?,
    };
    match exchange(&client, &endpoint, &ticket).await {
        Ok(session) => Ok(session),
        // A response can be lost after the server has consumed the first ticket.
        Err(ExchangeError::Rejected | ExchangeError::Interrupted) => {
            let ticket = fresh_ticket().await?;
            exchange(&client, &endpoint, &ticket)
                .await
                .map_err(|_| RemoteError::AutoLoginUnavailable)
        }
        Err(ExchangeError::Unexpected) => Err(RemoteError::AutoLoginUnavailable),
    }
}

async fn exchange(client: &Client, endpoint: &str, token: &str) -> Result<String, ExchangeError> {
    let mut response = client
        .post(endpoint)
        .json(&serde_json::json!({ "token": token }))
        .send()
        .await
        .map_err(|_| ExchangeError::Interrupted)?;
    match response.status() {
        StatusCode::OK => {}
        StatusCode::UNAUTHORIZED => return Err(ExchangeError::Rejected),
        _ => return Err(ExchangeError::Unexpected),
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| ExchangeError::Interrupted)?
    {
        if chunk.len() > MAX_RESPONSE_BYTES - body.len() {
            return Err(ExchangeError::Unexpected);
        }
        body.extend_from_slice(&chunk);
    }
    let result: AuthSession =
        serde_json::from_slice(&body).map_err(|_| ExchangeError::Unexpected)?;
    if result.remote_client
        || result.session.len() != 64
        || !result
            .session
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(ExchangeError::Unexpected);
    }
    Ok(result.session)
}

pub fn seed_session_script(origin: &str, session: &str) -> String {
    let origin = serde_json::to_string(origin).expect("serialize origin string");
    let session = serde_json::to_string(session).expect("serialize session string");
    format!(
        r#"(() => {{
            if (window.top !== window || location.origin !== {origin}) return;
            try {{
                if (sessionStorage.getItem("verre:ssh-bootstrap")) return;
                sessionStorage.setItem("verre:session", {session});
                sessionStorage.setItem("verre:ssh-bootstrap", "1");
            }} catch {{}}
        }})();"#
    )
}

#[cfg(test)]
mod tests {
    use std::{future, net::Ipv4Addr};

    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    const OK: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 99\r\nConnection: close\r\n\r\n{\"session\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\"remoteClient\":false}";
    const UNAUTHORIZED: &[u8] =
        b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    const REDIRECT: &[u8] = b"HTTP/1.1 302 Found\r\nContent-Length: 0\r\nLocation: http://127.0.0.1:9/\r\nConnection: close\r\n\r\n";

    async fn fixture(
        replies: &[&'static [u8]],
    ) -> (SocketAddrV4, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let std::net::SocketAddr::V4(address) = listener.local_addr().unwrap() else {
            unreachable!()
        };
        let replies = replies.to_vec();
        let task = tokio::spawn(async move {
            let mut bodies = Vec::new();
            for response in replies {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let (body, length) = loop {
                    let mut chunk = [0; 2048];
                    let n = stream.read(&mut chunk).await.unwrap();
                    assert_ne!(n, 0);
                    bytes.extend_from_slice(&chunk[..n]);
                    let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let headers = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
                    let length: usize = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .unwrap()
                        .trim()
                        .parse()
                        .unwrap();
                    if bytes.len() >= end + 4 + length {
                        break (end + 4, length);
                    }
                };
                let json: serde_json::Value =
                    serde_json::from_slice(&bytes[body..body + length]).unwrap();
                bodies.push(json["token"].as_str().unwrap().to_owned());
                if !response.is_empty() {
                    stream.write_all(response).await.unwrap();
                }
            }
            bodies
        });
        (address, task)
    }

    #[test]
    fn validates_ssh_ticket_format() {
        assert!(valid_ssh_ticket(&format!("ssh_{}", "a".repeat(64))));
        assert!(!valid_ssh_ticket(&format!("ssh_{}", "A".repeat(64))));
        assert!(!valid_ssh_ticket(&format!("ssh_{}", "a".repeat(63))));
        assert!(!valid_ssh_ticket(&"a".repeat(64)));
    }

    #[tokio::test]
    async fn refreshes_ticket_after_denial_or_lost_response_without_reusing_it() {
        for replies in [&[UNAUTHORIZED, OK][..], &[&b""[..], OK][..]] {
            let (addr, server) = fixture(replies).await;
            let mut count = 0;
            let session = sign_in(addr, None, || {
                count += 1;
                future::ready(Ok(format!("test-ticket-{count}")))
            })
            .await
            .unwrap();
            assert_eq!(session, "a".repeat(64));
            assert_eq!(server.await.unwrap(), ["test-ticket-1", "test-ticket-2"]);
        }
    }

    #[tokio::test]
    async fn automatic_exchange_retries_at_most_once() {
        let (addr, server) = fixture(&[UNAUTHORIZED, UNAUTHORIZED]).await;
        let mut count = 0;
        let error = sign_in(addr, None, || {
            count += 1;
            future::ready(Ok(format!("test-ticket-{count}")))
        })
        .await
        .unwrap_err();
        assert_eq!(error, RemoteError::AutoLoginUnavailable);
        assert_eq!(count, 2);
        assert_eq!(server.await.unwrap(), ["test-ticket-1", "test-ticket-2"]);
    }

    #[tokio::test]
    async fn prefetched_ticket_skips_extra_ssh_roundtrip_and_falls_back_on_rejection() {
        let (addr, server) = fixture(&[OK]).await;
        let session = sign_in_with_prefetched(
            addr,
            None,
            Some("prefetched-ticket".into()),
            || -> future::Ready<Result<String, RemoteError>> {
                panic!("fresh_ticket must not be called when prefetched ticket succeeds")
            },
        )
        .await
        .unwrap();
        assert_eq!(session, "a".repeat(64));
        assert_eq!(server.await.unwrap(), ["prefetched-ticket"]);

        let (addr2, server2) = fixture(&[UNAUTHORIZED, OK]).await;
        let mut fallback_calls = 0;
        let session2 = sign_in_with_prefetched(addr2, None, Some("stale-ticket".into()), || {
            fallback_calls += 1;
            future::ready(Ok(format!("fresh-ticket-{fallback_calls}")))
        })
        .await
        .unwrap();
        assert_eq!(session2, "a".repeat(64));
        assert_eq!(fallback_calls, 1);
        assert_eq!(server2.await.unwrap(), ["stale-ticket", "fresh-ticket-1"]);
    }

    #[tokio::test]
    async fn manual_exchange_uses_one_request_and_does_not_follow_redirects() {
        for (replies, expected) in [
            (&[UNAUTHORIZED][..], RemoteError::ManualTokenRejected),
            (&[REDIRECT][..], RemoteError::ManualTokenUnavailable),
        ] {
            let (addr, server) = fixture(replies).await;
            let error = sign_in(
                addr,
                Some("test-manual"),
                || -> future::Ready<Result<String, RemoteError>> {
                    panic!("manual login must not request a ticket")
                },
            )
            .await
            .unwrap_err();
            assert_eq!(error, expected);
            assert_eq!(server.await.unwrap(), ["test-manual"]);
        }
    }
}
