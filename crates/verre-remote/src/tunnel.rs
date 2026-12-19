use std::{
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use reqwest::{redirect::Policy, Client, StatusCode};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::{Child, ChildStderr, Command},
    sync::watch,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use crate::{auth::valid_ssh_ticket, error::RemoteError};

const TICKET_RESPONSE_LIMIT: u64 = 128;
const STDERR_CAPTURE_LIMIT: usize = 4096;
const PORT_RANGE_START: u16 = 49_200;
const PORT_RANGE_LEN: u16 = 10_000;
const PORT_PROBE_ATTEMPTS: u16 = 16;
const MAX_TUNNEL_BIND_RETRIES: usize = 3;
const INITIAL_RECONNECT_BACKOFF: Duration = Duration::from_millis(500);
const MAX_RECONNECT_BACKOFF: Duration = Duration::from_secs(8);
const RECONNECT_STABLE_WINDOW: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HealthInfo {
    pub version: String,
    pub build_timestamp: Option<u64>,
    pub git_commit: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TunnelStatus {
    Connected { local_addr: SocketAddrV4 },
    Reconnecting { attempt: u32 },
    Stopped,
}

#[derive(Clone, Debug)]
pub struct Target {
    destination: String,
    verre_port: u16,
    ssh: PathBuf,
}

pub struct TunnelHandle {
    address: SocketAddrV4,
    health: HealthInfo,
    cancel: CancellationToken,
    status_rx: watch::Receiver<TunnelStatus>,
}

impl TunnelHandle {
    pub fn address(&self) -> SocketAddrV4 {
        self.address
    }

    pub fn health(&self) -> &HealthInfo {
        &self.health
    }

    pub fn status(&self) -> watch::Receiver<TunnelStatus> {
        self.status_rx.clone()
    }

    pub fn stop(&self) {
        self.cancel.cancel();
    }
}

impl Drop for TunnelHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

pub fn valid_destination_part(part: &str) -> bool {
    part.as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && part
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

/// Computes a deterministic host-scoped preferred local port in `49200..59200` so reconnecting
/// or reopening the same SSH host preserves browser origin and local state when available.
pub fn preferred_local_port(destination: &str, verre_port: u16) -> u16 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in destination
        .bytes()
        .chain(std::iter::once(b':'))
        .chain(verre_port.to_be_bytes())
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    PORT_RANGE_START + (hash % u64::from(PORT_RANGE_LEN)) as u16
}

async fn pick_local_port(destination: &str, verre_port: u16, offset: u16) -> io::Result<u16> {
    let preferred = preferred_local_port(destination, verre_port);
    for step in 0..PORT_PROBE_ATTEMPTS {
        let relative = (preferred - PORT_RANGE_START + offset + step) % PORT_RANGE_LEN;
        let candidate = PORT_RANGE_START + relative;
        if let Ok(listener) = TcpListener::bind((Ipv4Addr::LOCALHOST, candidate)).await {
            drop(listener);
            return Ok(candidate);
        }
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

impl Target {
    pub fn new(destination: String, verre_port: u16) -> Result<Self, RemoteError> {
        Self::with_ssh_binary(destination, verre_port, system_ssh()?)
    }

    pub fn with_ssh_binary(
        destination: String,
        verre_port: u16,
        ssh: PathBuf,
    ) -> Result<Self, RemoteError> {
        let (user, host) = destination
            .split_once('@')
            .map_or((None, destination.as_str()), |(user, host)| {
                (Some(user), host)
            });
        if destination.len() > 253
            || !valid_destination_part(host)
            || user.is_some_and(|user| !valid_destination_part(user))
        {
            return Err(RemoteError::InvalidDestination);
        }
        if verre_port == 0 {
            return Err(RemoteError::InvalidPort);
        }
        Ok(Self {
            destination,
            verre_port,
            ssh,
        })
    }

    pub fn destination(&self) -> &str {
        &self.destination
    }

    pub fn verre_port(&self) -> u16 {
        self.verre_port
    }

    fn base_command(&self) -> Command {
        let mut command = Command::new(&self.ssh);
        command
            .args([
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "UpdateHostKeys=no",
                "-o",
                "ConnectTimeout=8",
                "-o",
                "ConnectionAttempts=1",
                "-o",
                "ServerAliveInterval=10",
                "-o",
                "ServerAliveCountMax=3",
                "-o",
                "ForwardAgent=no",
                "-o",
                "ForwardX11=no",
                "-o",
                "ControlPath=none",
                "-o",
                "ForkAfterAuthentication=no",
                "-o",
                "PermitLocalCommand=no",
            ])
            .kill_on_drop(true);
        #[cfg(target_os = "windows")]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        #[cfg(target_os = "linux")]
        verre_agent_api::process::remove_appimage_environment(command.as_std_mut());
        command
    }

    /// Single multiplexed local port forward (`ssh -N -L`) carrying all HTTP/WS/upload traffic.
    pub(crate) fn tunnel_command(&self, local_port: u16) -> Command {
        let mut command = self.base_command();
        command
            .args([
                "-N",
                "-o",
                "ExitOnForwardFailure=yes",
                "-L",
                &format!("127.0.0.1:{local_port}:127.0.0.1:{}", self.verre_port),
            ])
            .arg(&self.destination)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        command
    }

    fn probe_command(&self) -> Command {
        let mut command = self.base_command();
        command
            .args(["-o", "StdinNull=no", "-W"])
            .arg(format!("127.0.0.1:{}", self.verre_port))
            .arg(&self.destination)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    pub fn remote_command(&self, script: &str) -> Command {
        let mut command = self.base_command();
        command
            .args([
                "-o",
                "StdinNull=no",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "RemoteCommand=none",
            ])
            .arg(&self.destination)
            .arg(script)
            .stdout(Stdio::piped());
        command
    }

    pub async fn run_setup_probe(&self) -> Result<String, RemoteError> {
        let output = timeout(Duration::from_secs(12), async {
            let mut child = self
                .remote_command("exec uname -sm")
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            let mut result = Vec::new();
            child
                .stdout
                .take()
                .expect("piped")
                .take(128)
                .read_to_end(&mut result)
                .await?;
            if result.len() >= 128 || !child.wait().await?.success() {
                return Err(io::Error::other("Invalid setup probe response"));
            }
            String::from_utf8(result)
                .map(|value| value.trim().to_owned())
                .map_err(io::Error::other)
        })
        .await;
        output
            .map_err(|_| RemoteError::InstallFailed)?
            .map_err(|_| RemoteError::InstallFailed)
    }

    pub(crate) fn ticket_command(&self) -> Command {
        let port = self.verre_port;
        let script = format!(
            r#"verre ssh-ticket --port {port} 2>/dev/null || {{ base="$HOME/.local/share/verre-desktop-managed/v1"; [ -x "$base/verre" ] && VERRE_HOME="$base/state" exec "$base/verre" ssh-ticket --port {port}; }}"#
        );
        let mut command = self.remote_command(&script);
        command.stdin(Stdio::null()).stderr(Stdio::null());
        command
    }

    pub async fn ticket(&self) -> Result<String, RemoteError> {
        timeout(Duration::from_secs(12), async {
            let mut child = self
                .ticket_command()
                .spawn()
                .map_err(|_| RemoteError::AutoLoginUnavailable)?;
            let mut output = Vec::new();
            let size = child
                .stdout
                .take()
                .expect("piped")
                .take(TICKET_RESPONSE_LIMIT)
                .read_to_end(&mut output)
                .await
                .map_err(|_| RemoteError::AutoLoginUnavailable)?;
            if size as u64 == TICKET_RESPONSE_LIMIT {
                return Err(RemoteError::AutoLoginUnavailable);
            }
            if !child
                .wait()
                .await
                .map_err(|_| RemoteError::AutoLoginUnavailable)?
                .success()
            {
                return Err(RemoteError::AutoLoginUnavailable);
            }
            let ticket =
                String::from_utf8(output).map_err(|_| RemoteError::AutoLoginUnavailable)?;
            if valid_ssh_ticket(&ticket) {
                Ok(ticket)
            } else {
                Err(RemoteError::AutoLoginUnavailable)
            }
        })
        .await
        .map_err(|_| RemoteError::AutoLoginUnavailable)?
    }

    /// One-shot remote `/api/health` check over `ssh -W`, without binding a local port.
    pub async fn check_health(&self) -> Result<HealthInfo, RemoteError> {
        timeout(Duration::from_secs(12), self.probe_stdio())
            .await
            .map_err(|_| RemoteError::TimedOut)?
    }

    async fn probe_stdio(&self) -> Result<HealthInfo, RemoteError> {
        let mut child = self
            .probe_command()
            .spawn()
            .map_err(|error| RemoteError::SpawnFailed(error.to_string()))?;
        let mut input = child.stdin.take().expect("piped");
        let mut output = child.stdout.take().expect("piped").take(4096);
        let mut errors = child.stderr.take().expect("piped").take(4096);
        let local: SocketAddr = (Ipv4Addr::LOCALHOST, self.verre_port).into();
        let request =
            format!("GET /api/health HTTP/1.1\r\nHost: {local}\r\nConnection: close\r\n\r\n");
        input
            .write_all(request.as_bytes())
            .await
            .map_err(|error| RemoteError::SshFailed(error.to_string()))?;
        let mut response = Vec::new();
        let mut chunk = [0; 512];
        loop {
            let size = output
                .read(&mut chunk)
                .await
                .map_err(|error| RemoteError::SshFailed(error.to_string()))?;
            if size == 0 {
                break;
            }
            response.extend_from_slice(&chunk[..size]);
            if let Some(info) = parse_health_http(&response) {
                return Ok(info);
            }
        }
        drop(input);
        let mut diagnostics = Vec::new();
        errors
            .read_to_end(&mut diagnostics)
            .await
            .map_err(|error| RemoteError::SshFailed(error.to_string()))?;
        Err(classify_ssh_stderr(&diagnostics))
    }

    /// Starts the SSH tunnel and authenticates in parallel when using automatic SSH ticket login,
    /// avoiding a second sequential SSH handshake before the remote window can open.
    pub async fn connect_and_sign_in(
        &self,
        manual: Option<&str>,
    ) -> Result<(TunnelHandle, String), RemoteError> {
        if let Some(token) = manual {
            let tunnel = self.start_tunnel().await?;
            let session =
                crate::auth::sign_in(tunnel.address(), Some(token), || self.ticket()).await?;
            return Ok((tunnel, session));
        }
        let (tunnel_res, ticket_res) = tokio::join!(self.start_tunnel(), self.ticket());
        let tunnel = tunnel_res?;
        let prefetched = ticket_res.ok();
        let session =
            crate::auth::sign_in_with_prefetched(tunnel.address(), None, prefetched, || {
                self.ticket()
            })
            .await?;
        Ok((tunnel, session))
    }

    /// Starts a single supervised `ssh -N -L` tunnel on a host-scoped preferred local port,
    /// verifies `/api/health` through that tunnel, and keeps it alive across network drops.
    pub async fn start_tunnel(&self) -> Result<TunnelHandle, RemoteError> {
        let client = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .retry(reqwest::retry::never())
            // Keep loopback connect timeout tight: on Windows, Winsock retries SYN on an
            // unbound 127.0.0.1 port for ~2s, while an active ssh -L listener accepts in <1ms.
            .connect_timeout(Duration::from_millis(75))
            .timeout(Duration::from_secs(3))
            .build()
            .map_err(|error| RemoteError::SshFailed(error.to_string()))?;

        let mut last_error = RemoteError::TimedOut;
        for retry in 0..MAX_TUNNEL_BIND_RETRIES {
            let local_port = pick_local_port(&self.destination, self.verre_port, retry as u16)
                .await
                .map_err(|error| RemoteError::LocalBindFailed(error.to_string()))?;
            let local_addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, local_port);
            match self
                .start_tunnel_on_port(local_addr, &client, retry + 1 < MAX_TUNNEL_BIND_RETRIES)
                .await
            {
                Ok(handle) => return Ok(handle),
                Err(StartAttemptError::RetryBind(error)) => {
                    tracing::debug!(
                        destination = %self.destination,
                        local_port,
                        "local tunnel port contended; retrying on next port"
                    );
                    last_error = error;
                }
                Err(StartAttemptError::Fatal(error)) => return Err(error),
            }
        }
        Err(last_error)
    }

    async fn start_tunnel_on_port(
        &self,
        local_addr: SocketAddrV4,
        client: &Client,
        can_retry_bind: bool,
    ) -> Result<TunnelHandle, StartAttemptError> {
        let SpawnedTunnel {
            mut child,
            stderr_buf,
            stderr_done,
        } = spawn_tunnel_process(self, local_addr.port()).map_err(StartAttemptError::Fatal)?;

        let ready = timeout(Duration::from_secs(12), async {
            tokio::select! {
                exit = child.wait() => {
                    let _ = timeout(Duration::from_millis(200), stderr_done).await;
                    let captured = stderr_buf.lock().unwrap().clone();
                    let error = if !captured.is_empty() {
                        classify_ssh_stderr(&captured)
                    } else if let Ok(status) = exit {
                        RemoteError::SshFailed(format!("OpenSSH exited with {status}"))
                    } else {
                        RemoteError::NotVerreServer
                    };
                    if can_retry_bind && is_local_bind_failure(&captured) {
                        Err(StartAttemptError::RetryBind(error))
                    } else {
                        Err(StartAttemptError::Fatal(error))
                    }
                }
                result = poll_tunnel_health(local_addr, &stderr_buf, client) => {
                    result.map_err(StartAttemptError::Fatal)
                }
            }
        })
        .await;

        let health = match ready {
            Ok(Ok(health)) => health,
            Ok(Err(error)) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(error);
            }
            Err(_) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                let captured = stderr_buf.lock().unwrap().clone();
                if is_port_closed_stderr(&captured) {
                    return Err(StartAttemptError::Fatal(RemoteError::PortClosed));
                }
                return Err(StartAttemptError::Fatal(RemoteError::TimedOut));
            }
        };

        let cancel = CancellationToken::new();
        let (status_tx, status_rx) = watch::channel(TunnelStatus::Connected { local_addr });
        let target = self.clone();
        let supervisor_cancel = cancel.clone();
        tokio::spawn(async move {
            supervise_tunnel(target, local_addr, child, supervisor_cancel, status_tx).await;
        });

        tracing::info!(
            destination = %self.destination,
            remote_port = self.verre_port,
            %local_addr,
            remote_version = %health.version,
            "SSH tunnel established"
        );

        Ok(TunnelHandle {
            address: local_addr,
            health,
            cancel,
            status_rx,
        })
    }
}

enum StartAttemptError {
    RetryBind(RemoteError),
    Fatal(RemoteError),
}

struct SpawnedTunnel {
    child: Child,
    stderr_buf: Arc<Mutex<Vec<u8>>>,
    stderr_done: tokio::task::JoinHandle<()>,
}

fn spawn_tunnel_process(target: &Target, local_port: u16) -> Result<SpawnedTunnel, RemoteError> {
    let mut child = target
        .tunnel_command(local_port)
        .spawn()
        .map_err(|error| RemoteError::SpawnFailed(error.to_string()))?;
    let stderr = child.stderr.take().expect("piped");
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_done =
        spawn_stderr_drainer(stderr, Arc::clone(&stderr_buf), target.destination.clone());
    Ok(SpawnedTunnel {
        child,
        stderr_buf,
        stderr_done,
    })
}

/// Continuously drains `ssh` stderr so the long-lived tunnel never blocks on a full stderr pipe.
fn spawn_stderr_drainer(
    stderr: ChildStderr,
    captured: Arc<Mutex<Vec<u8>>>,
    destination: String,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut line = Vec::new();
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    {
                        let mut buf = captured.lock().unwrap();
                        if buf.len() < STDERR_CAPTURE_LIMIT {
                            let remaining = STDERR_CAPTURE_LIMIT - buf.len();
                            buf.extend_from_slice(&line[..line.len().min(remaining)]);
                        }
                    }
                    let text = String::from_utf8_lossy(&line);
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        tracing::debug!(
                            target: "verre_remote::ssh",
                            destination = %destination,
                            "{trimmed}"
                        );
                    }
                }
            }
        }
    })
}

async fn poll_tunnel_health(
    local_addr: SocketAddrV4,
    stderr_buf: &Arc<Mutex<Vec<u8>>>,
    client: &Client,
) -> Result<HealthInfo, RemoteError> {
    let endpoint = format!("http://{local_addr}/api/health");
    loop {
        if is_port_closed_stderr(&stderr_buf.lock().unwrap()) {
            return Err(RemoteError::PortClosed);
        }
        match client.get(&endpoint).send().await {
            Ok(response) => {
                if response.status() != StatusCode::OK {
                    return Err(RemoteError::NotVerreServer);
                }
                let body = response
                    .bytes()
                    .await
                    .map_err(|_| RemoteError::NotVerreServer)?;
                return parse_health_json(&body).ok_or(RemoteError::NotVerreServer);
            }
            Err(_) => {
                // Give stderr a brief moment to record `open failed: connect failed` if remote refused.
                tokio::time::sleep(Duration::from_millis(20)).await;
                if is_port_closed_stderr(&stderr_buf.lock().unwrap()) {
                    return Err(RemoteError::PortClosed);
                }
            }
        }
    }
}

async fn supervise_tunnel(
    target: Target,
    local_addr: SocketAddrV4,
    mut child: Child,
    cancel: CancellationToken,
    status_tx: watch::Sender<TunnelStatus>,
) {
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                let _ = status_tx.send(TunnelStatus::Stopped);
                return;
            }
            exit = child.wait() => {
                tracing::warn!(
                    destination = %target.destination,
                    %local_addr,
                    ?exit,
                    "SSH tunnel exited unexpectedly; reconnecting on same local port"
                );
            }
        }

        let mut attempt = 0u32;
        let mut backoff = INITIAL_RECONNECT_BACKOFF;
        loop {
            attempt = attempt.saturating_add(1);
            let _ = status_tx.send(TunnelStatus::Reconnecting { attempt });
            tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = status_tx.send(TunnelStatus::Stopped);
                    return;
                }
                _ = tokio::time::sleep(backoff) => {}
            }
            match spawn_tunnel_process(&target, local_addr.port()) {
                Ok(SpawnedTunnel {
                    child: mut next_child,
                    ..
                }) => {
                    tokio::select! {
                        _ = cancel.cancelled() => {
                            let _ = next_child.kill().await;
                            let _ = next_child.wait().await;
                            let _ = status_tx.send(TunnelStatus::Stopped);
                            return;
                        }
                        exit = next_child.wait() => {
                            tracing::debug!(
                                destination = %target.destination,
                                %local_addr,
                                attempt,
                                ?exit,
                                "SSH tunnel reconnect attempt exited early"
                            );
                            backoff = (backoff * 2).min(MAX_RECONNECT_BACKOFF);
                        }
                        _ = tokio::time::sleep(RECONNECT_STABLE_WINDOW) => {
                            child = next_child;
                            let _ = status_tx.send(TunnelStatus::Connected { local_addr });
                            tracing::info!(
                                destination = %target.destination,
                                %local_addr,
                                attempt,
                                "SSH tunnel reconnected"
                            );
                            break;
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        destination = %target.destination,
                        %local_addr,
                        attempt,
                        %error,
                        "failed to respawn SSH tunnel"
                    );
                    backoff = (backoff * 2).min(MAX_RECONNECT_BACKOFF);
                }
            }
        }
    }
}

fn sanitize_stderr(diagnostics: &[u8]) -> String {
    String::from_utf8_lossy(diagnostics)
        .chars()
        .filter(|ch| !ch.is_control() || *ch == '\n')
        .take(500)
        .collect()
}

fn is_port_closed_stderr(diagnostics: &[u8]) -> bool {
    let reason = sanitize_stderr(diagnostics);
    reason.lines().any(|line| {
        let normalized = line.to_ascii_lowercase();
        normalized.contains("open failed: connect failed: connection refused")
    })
}

fn is_local_bind_failure(diagnostics: &[u8]) -> bool {
    let reason = sanitize_stderr(diagnostics).to_ascii_lowercase();
    reason.contains("cannot listen to port")
        || reason.contains("could not request local forwarding")
        || reason.contains("address already in use")
}

fn classify_ssh_stderr(diagnostics: &[u8]) -> RemoteError {
    if is_port_closed_stderr(diagnostics) {
        return RemoteError::PortClosed;
    }
    let reason = sanitize_stderr(diagnostics);
    if reason.trim().is_empty() {
        RemoteError::NotVerreServer
    } else {
        RemoteError::SshFailed(reason.trim().to_owned())
    }
}

pub(crate) fn parse_health_http(response: &[u8]) -> Option<HealthInfo> {
    let text = std::str::from_utf8(response).ok()?;
    let (headers, body) = text.split_once("\r\n\r\n")?;
    if !headers.starts_with("HTTP/1.1 200 ") {
        return None;
    }
    parse_health_json(body.as_bytes())
}

pub(crate) fn parse_health_json(body: &[u8]) -> Option<HealthInfo> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    if value["ok"] != true {
        return None;
    }
    let version = value["version"].as_str()?.to_owned();
    let build_timestamp = value
        .get("buildTimestamp")
        .and_then(serde_json::Value::as_u64);
    let git_commit = value
        .get("gitCommit")
        .and_then(serde_json::Value::as_str)
        .filter(|commit| !commit.is_empty())
        .map(str::to_owned);
    Some(HealthInfo {
        version,
        build_timestamp,
        git_commit,
    })
}

fn system_ssh() -> Result<PathBuf, RemoteError> {
    #[cfg(target_os = "windows")]
    let paths = [std::env::var_os("SystemRoot")
        .map(|root| PathBuf::from(root).join("System32/OpenSSH/ssh.exe"))
        .unwrap_or_default()];
    #[cfg(not(target_os = "windows"))]
    let paths = [PathBuf::from("/usr/bin/ssh"), PathBuf::from("/bin/ssh")];
    paths
        .into_iter()
        .find(|path| path.is_absolute() && path.is_file())
        .ok_or(RemoteError::OpenSshMissing)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_arguments_and_non_host_syntax() {
        for destination in [
            "",
            "-proxy",
            "u@-host",
            "host:22",
            "bad host",
            "ssh://host",
            "user@host@other",
            "user;cmd@host",
            "a\n",
            "u@host/name",
        ] {
            assert_eq!(
                Target::with_ssh_binary(destination.into(), 47600, "/test/ssh".into()).unwrap_err(),
                RemoteError::InvalidDestination,
                "{destination:?}"
            );
        }
        assert_eq!(
            Target::with_ssh_binary("host".into(), 0, "/test/ssh".into()).unwrap_err(),
            RemoteError::InvalidPort
        );
    }

    #[test]
    fn preferred_local_port_is_deterministic_and_within_range() {
        let a = preferred_local_port("ggwk@192.168.127.11", 47600);
        let b = preferred_local_port("ggwk@192.168.127.11", 47600);
        let c = preferred_local_port("ggwk@192.168.127.11", 47601);
        assert_eq!(a, b);
        assert!((PORT_RANGE_START..PORT_RANGE_START + PORT_RANGE_LEN).contains(&a));
        assert!((PORT_RANGE_START..PORT_RANGE_START + PORT_RANGE_LEN).contains(&c));
        assert_ne!(a, c);
    }

    #[tokio::test]
    async fn pick_local_port_falls_back_when_preferred_port_is_occupied() {
        let preferred = preferred_local_port("busy@host", 47600);
        let held = TcpListener::bind((Ipv4Addr::LOCALHOST, preferred))
            .await
            .unwrap();
        let chosen = pick_local_port("busy@host", 47600, 0).await.unwrap();
        assert_ne!(chosen, preferred);
        drop(held);
    }

    #[test]
    fn parses_verre_health_with_optional_build_metadata() {
        assert_eq!(
            parse_health_http(
                b"HTTP/1.1 200 OK\r\n\r\n{\"ok\":true,\"version\":\"0.7.4\",\"buildTimestamp\":1797600000,\"gitCommit\":\"c4ae02e\"}"
            ),
            Some(HealthInfo {
                version: "0.7.4".into(),
                build_timestamp: Some(1_797_600_000),
                git_commit: Some("c4ae02e".into()),
            })
        );
        assert_eq!(
            parse_health_http(b"HTTP/1.1 200 OK\r\n\r\n{\"ok\":true,\"version\":\"0.7.4\"}"),
            Some(HealthInfo {
                version: "0.7.4".into(),
                build_timestamp: None,
                git_commit: None,
            })
        );
        assert!(parse_health_http(
            b"HTTP/1.1 403 Forbidden\r\n\r\n{\"ok\":true,\"version\":\"0.7.4\"}"
        )
        .is_none());
        assert!(parse_health_http(b"HTTP/1.1 200 OK\r\n\r\n{\"ok\":true}").is_none());
        assert!(parse_health_http(b"HTTP/1.1 200 OK\r\n\r\n{\"ok\":").is_none());
    }

    #[test]
    fn automatic_login_runs_only_the_fixed_verre_helper_without_forwarding() {
        let target = Target::with_ssh_binary("me@box".into(), 48000, "/test/ssh".into()).unwrap();
        let command = target.ticket_command();
        let args: Vec<_> = command.as_std().get_args().collect();
        assert!(args.iter().any(|arg| *arg == "StrictHostKeyChecking=yes"));
        assert!(args.iter().any(|arg| *arg == "ClearAllForwardings=yes"));
        assert!(!args.iter().any(|arg| *arg == "-W"));
        assert!(!args.iter().any(|arg| *arg == "-L"));
        assert_eq!(
            &args[args.len() - 2..],
            &[
                "me@box",
                r#"verre ssh-ticket --port 48000 2>/dev/null || { base="$HOME/.local/share/verre-desktop-managed/v1"; [ -x "$base/verre" ] && VERRE_HOME="$base/state" exec "$base/verre" ssh-ticket --port 48000; }"#,
            ]
        );
    }

    #[test]
    fn tunnel_command_uses_single_multiplexed_local_forward_with_strict_hardening() {
        let target =
            Target::with_ssh_binary("me@example.com".into(), 48000, "/test/ssh".into()).unwrap();
        let command = target.tunnel_command(51234);
        let args: Vec<_> = command.as_std().get_args().collect();
        assert!(args.iter().any(|arg| *arg == "StrictHostKeyChecking=yes"));
        assert!(args.iter().any(|arg| *arg == "BatchMode=yes"));
        assert!(args.iter().any(|arg| *arg == "ForwardAgent=no"));
        assert!(args.iter().any(|arg| *arg == "ForwardX11=no"));
        assert!(args.iter().any(|arg| *arg == "PermitLocalCommand=no"));
        assert!(args.iter().any(|arg| *arg == "ExitOnForwardFailure=yes"));
        assert!(!args.iter().any(|arg| *arg == "-W"));
        assert_eq!(
            &args[args.len() - 6..],
            &[
                "-N",
                "-o",
                "ExitOnForwardFailure=yes",
                "-L",
                "127.0.0.1:51234:127.0.0.1:48000",
                "me@example.com"
            ]
        );
    }

    #[test]
    fn classifies_connection_refused_and_bind_errors() {
        assert_eq!(
            classify_ssh_stderr(b"channel 2: open failed: connect failed: Connection refused\n"),
            RemoteError::PortClosed
        );
        assert!(is_local_bind_failure(
            b"bind [127.0.0.1]:51234: Address already in use\nchannel_setup_fwd_listener_tcpip: cannot listen to port: 51234\n"
        ));
    }

    #[tokio::test]
    #[ignore = "requires live SSH host in VERRE_TEST_SSH_HOST"]
    async fn live_connect_and_sign_in_timing() {
        let Ok(host) = std::env::var("VERRE_TEST_SSH_HOST") else {
            return;
        };
        let port: u16 = std::env::var("VERRE_TEST_SSH_PORT")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(47600);
        let target = Target::new(host, port).expect("target");
        let start = std::time::Instant::now();
        let (tunnel, session) = target
            .connect_and_sign_in(None)
            .await
            .expect("connect_and_sign_in");
        let elapsed = start.elapsed();
        assert_eq!(session.len(), 64);
        eprintln!(
            "live connect_and_sign_in: {}ms (addr={})",
            elapsed.as_millis(),
            tunnel.address()
        );
        tunnel.stop();
    }
}
