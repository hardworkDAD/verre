use std::{io, net::SocketAddr, path::PathBuf, process::Stdio, time::Duration};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    process::Command,
    task::JoinSet,
    time::timeout,
};

const MAX_STREAMS: usize = 8;
const TICKET_RESPONSE_LIMIT: u64 = 128;

#[derive(Clone)]
pub(crate) struct Target {
    destination: String,
    verre_port: u16,
    ssh: PathBuf,
}

pub(super) fn valid_destination_part(part: &str) -> bool {
    part.as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && part
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

impl Target {
    pub(crate) fn new(destination: String, verre_port: u16) -> Result<Self, String> {
        let (user, host) = destination
            .split_once('@')
            .map_or((None, destination.as_str()), |(user, host)| {
                (Some(user), host)
            });
        if destination.len() > 253
            || !valid_destination_part(host)
            || user.is_some_and(|user| !valid_destination_part(user))
        {
            return Err("Enter an SSH host, user@host, or an alias from your SSH config".into());
        }
        if verre_port == 0 {
            return Err("Enter a Verre port between 1 and 65535".into());
        }
        Ok(Self {
            destination,
            verre_port,
            ssh: system_ssh()?,
        })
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
                "StdinNull=no",
                "-o",
                "PermitLocalCommand=no",
            ])
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(target_os = "windows")]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        #[cfg(target_os = "linux")]
        verre_agent_api::process::remove_appimage_environment(command.as_std_mut());
        command
    }

    fn command(&self) -> Command {
        let mut command = self.base_command();
        command
            .arg("-W")
            .arg(format!("127.0.0.1:{}", self.verre_port))
            .arg(&self.destination)
            .stdin(Stdio::piped());
        command
    }

    pub(crate) fn remote_command(&self, script: &str) -> Command {
        let mut command = self.base_command();
        command
            .args(["-o", "ClearAllForwardings=yes", "-o", "RemoteCommand=none"])
            .arg(&self.destination)
            .arg(script);
        command
    }

    pub(crate) async fn run_setup_probe(&self) -> Result<String, String> {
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
            .map_err(|_| "SSH_INSTALL_FAILED".to_owned())?
            .map_err(|_| "SSH_INSTALL_FAILED".to_owned())
    }

    fn ticket_command(&self) -> Command {
        let port = self.verre_port;
        let script = format!(
            r#"verre ssh-ticket --port {port} 2>/dev/null || {{ base="$HOME/.local/share/verre-desktop-managed/v1"; [ -x "$base/verre" ] && VERRE_HOME="$base/state" exec "$base/verre" ssh-ticket --port {port}; }}"#
        );
        let mut command = self.remote_command(&script);
        command.stdin(Stdio::null()).stderr(Stdio::null());
        command
    }

    pub(crate) async fn ticket(&self) -> Result<String, String> {
        use crate::ssh_auth::AUTO_UNAVAILABLE as UNAVAILABLE;
        timeout(Duration::from_secs(12), async {
            let mut child = self.ticket_command().spawn().map_err(|_| UNAVAILABLE)?;
            let mut output = Vec::new();
            let size = child
                .stdout
                .take()
                .expect("piped")
                .take(TICKET_RESPONSE_LIMIT)
                .read_to_end(&mut output)
                .await
                .map_err(|_| UNAVAILABLE)?;
            if size as u64 == TICKET_RESPONSE_LIMIT {
                return Err(UNAVAILABLE);
            }
            if !child.wait().await.map_err(|_| UNAVAILABLE)?.success() {
                return Err(UNAVAILABLE);
            }
            let ticket = String::from_utf8(output).map_err(|_| UNAVAILABLE)?;
            if verre_core::server::valid_ssh_ticket(&ticket) {
                Ok(ticket)
            } else {
                Err(UNAVAILABLE)
            }
        })
        .await
        .map_err(|_| UNAVAILABLE)?
        .map_err(str::to_owned)
    }

    pub(crate) async fn check(&self, local: SocketAddr) -> Result<(), String> {
        timeout(Duration::from_secs(12), self.probe(local))
            .await
            .map_err(|_| "Timed out reaching the Verre server through SSH".to_owned())?
    }

    async fn probe(&self, local: SocketAddr) -> Result<(), String> {
        let mut child = self
            .command()
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("Could not start OpenSSH: {error}"))?;
        let mut input = child.stdin.take().expect("piped");
        let mut output = child.stdout.take().expect("piped").take(4096);
        let mut errors = child.stderr.take().expect("piped").take(4096);
        let request =
            format!("GET /api/health HTTP/1.1\r\nHost: {local}\r\nConnection: close\r\n\r\n");
        input
            .write_all(request.as_bytes())
            .await
            .map_err(|error| error.to_string())?;
        let mut response = Vec::new();
        let mut chunk = [0; 512];
        loop {
            let size = output
                .read(&mut chunk)
                .await
                .map_err(|error| error.to_string())?;
            if size == 0 {
                break;
            }
            response.extend_from_slice(&chunk[..size]);
            if health_response(&response) {
                return Ok(());
            }
        }
        drop(input);
        let mut diagnostics = Vec::new();
        errors
            .read_to_end(&mut diagnostics)
            .await
            .map_err(|error| error.to_string())?;
        let reason: String = String::from_utf8_lossy(&diagnostics)
            .chars()
            .filter(|ch| !ch.is_control() || *ch == '\n')
            .take(500)
            .collect();
        if reason.lines().any(|line| {
            let normalized = line.to_ascii_lowercase();
            normalized.contains("open failed: connect failed: connection refused")
        }) {
            Err("SSH_VERRE_PORT_CLOSED".into())
        } else if reason.trim().is_empty() {
            Err("The remote port did not respond as a Verre server".into())
        } else {
            Err(format!(
                "Could not reach Verre through SSH: {}",
                reason.trim()
            ))
        }
    }

    async fn forward(&self, socket: TcpStream) -> io::Result<()> {
        let mut child = self.command().stderr(Stdio::null()).spawn()?;
        let mut stdin = child.stdin.take().expect("piped");
        let mut stdout = child.stdout.take().expect("piped");
        let (mut read, mut write) = socket.into_split();
        let upload = async move {
            tokio::io::copy(&mut read, &mut stdin).await?;
            stdin.shutdown().await
        };
        let download = async move {
            tokio::io::copy(&mut stdout, &mut write).await?;
            write.shutdown().await
        };
        tokio::pin!(download);
        tokio::select! {
            result = &mut download => result,
            result = upload => {
                result?;
                download.await
            }
        }
    }
}

fn health_response(response: &[u8]) -> bool {
    std::str::from_utf8(response)
        .ok()
        .and_then(|response| response.split_once("\r\n\r\n"))
        .filter(|(headers, _)| headers.starts_with("HTTP/1.1 200 "))
        .and_then(|(_, body)| serde_json::from_str::<serde_json::Value>(body).ok())
        .is_some_and(|value| value["ok"] == true && value["version"].is_string())
}

fn system_ssh() -> Result<PathBuf, String> {
    #[cfg(target_os = "windows")]
    let paths = [std::env::var_os("SystemRoot")
        .map(|root| PathBuf::from(root).join("System32/OpenSSH/ssh.exe"))
        .unwrap_or_default()];
    #[cfg(not(target_os = "windows"))]
    let paths = [PathBuf::from("/usr/bin/ssh"), PathBuf::from("/bin/ssh")];
    paths
        .into_iter()
        .find(|path| path.is_absolute() && path.is_file())
        .ok_or_else(|| "Install the system OpenSSH client to use SSH hosts".into())
}

pub(crate) async fn serve(listener: TcpListener, target: Target) {
    // Keeping this listener bound means a reconnect never reuses somebody else's local port.
    let mut streams = JoinSet::new();
    loop {
        tokio::select! {
            _ = streams.join_next(), if !streams.is_empty() => {}
            accepted = listener.accept(), if streams.len() < MAX_STREAMS => {
                let Ok((socket, _)) = accepted else { break };
                let target = target.clone();
                streams.spawn(async move { let _ = target.forward(socket).await; });
            }
        }
    }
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
            assert!(
                Target::new(destination.into(), 47600).is_err(),
                "{destination:?}"
            );
        }
        assert!(Target::new("host".into(), 0).is_err());
    }

    #[test]
    fn requires_a_successful_verre_health_response() {
        assert!(health_response(
            b"HTTP/1.1 200 OK\r\n\r\n{\"ok\":true,\"version\":\"0.7.4\"}"
        ));
        assert!(!health_response(
            b"HTTP/1.1 403 Forbidden\r\n\r\n{\"ok\":true,\"version\":\"0.7.4\"}"
        ));
        assert!(!health_response(b"HTTP/1.1 200 OK\r\n\r\n{\"ok\":true}"));
        assert!(!health_response(b"HTTP/1.1 200 OK\r\n\r\n{\"ok\":"));
    }

    #[test]
    fn automatic_login_runs_only_the_fixed_verre_helper_without_forwarding() {
        let target = Target {
            destination: "me@box".into(),
            verre_port: 48000,
            ssh: "/test/ssh".into(),
        };
        let command = target.ticket_command();
        let args: Vec<_> = command.as_std().get_args().collect();
        assert!(args.iter().any(|arg| *arg == "StrictHostKeyChecking=yes"));
        assert!(args.iter().any(|arg| *arg == "ClearAllForwardings=yes"));
        assert!(!args.iter().any(|arg| *arg == "-W"));
        assert_eq!(
            &args[args.len() - 2..],
            &[
                "me@box",
                r#"verre ssh-ticket --port 48000 2>/dev/null || { base="$HOME/.local/share/verre-desktop-managed/v1"; [ -x "$base/verre" ] && VERRE_HOME="$base/state" exec "$base/verre" ssh-ticket --port 48000; }"#,
            ]
        );
    }

    #[test]
    fn forwards_only_to_remote_loopback_with_strict_host_checking() {
        let target = Target {
            destination: "me@example.com".into(),
            verre_port: 48000,
            ssh: "/test/ssh".into(),
        };
        let command = target.command();
        let args: Vec<_> = command.as_std().get_args().collect();
        assert!(args.iter().any(|arg| *arg == "StrictHostKeyChecking=yes"));
        assert!(args.iter().any(|arg| *arg == "BatchMode=yes"));
        assert!(args.iter().any(|arg| *arg == "ForwardAgent=no"));
        assert_eq!(
            &args[args.len() - 3..],
            &["-W", "127.0.0.1:48000", "me@example.com"]
        );
    }
}
