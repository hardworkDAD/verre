use std::{process::Stdio, time::Duration};

use tauri::{path::BaseDirectory, Manager, WebviewWindow};
use tokio::{io::AsyncWriteExt, time::timeout};

use crate::{require_local_window, ssh::Target};

const MAX_PAYLOAD: u64 = 96 * 1024 * 1024;
const INSTALL_SCRIPT: &str = include_str!("ssh_install.sh");

fn payload(architecture: &str) -> Option<(&'static str, &'static str)> {
    let (name, hash) = match architecture {
        "Linux x86_64" => ("verre-linux-x64", option_env!("VERRE_SSH_LINUX_X64_SHA256")),
        "Linux aarch64" => (
            "verre-linux-arm64",
            option_env!("VERRE_SSH_LINUX_ARM64_SHA256"),
        ),
        _ => return None,
    };
    let hash =
        hash.filter(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))?;
    Some((name, hash))
}

pub(crate) fn available() -> bool {
    payload("Linux x86_64").is_some() || payload("Linux aarch64").is_some()
}

// The source is compiled into the app; only a validated numeric port, byte count, and hex digest
// are passed as parameters. No destinations or credentials are interpolated into the remote shell.
fn command(port: u16, hash: &str, size: usize, replace_managed: bool) -> String {
    let quoted = INSTALL_SCRIPT.replace('\'', "'\\''");
    let mode = if replace_managed {
        "replace"
    } else {
        "install"
    };
    format!("exec sh -c '{quoted}' sh {port} {hash} {size} {mode}")
}

#[tauri::command]
pub(crate) async fn install_ssh_host(
    window: WebviewWindow,
    destination: String,
    verre_port: u16,
    replace_managed: Option<bool>,
) -> Result<(), String> {
    require_local_window(&window)?;
    let target = Target::new(destination.trim().to_owned(), verre_port)?;
    if !available() {
        return Err("SSH_INSTALL_UNSUPPORTED".into());
    }

    let replace_managed = replace_managed.unwrap_or(false);
    // A running service may only be replaced through the explicit UI confirmation. The remote
    // script then validates that it owns the exact managed unit before touching any process.
    let probe: std::net::SocketAddr = "127.0.0.1:47600".parse().expect("loopback address");
    match target.check(probe).await {
        Ok(()) if replace_managed => {}
        Ok(()) => return Err("SSH_INSTALL_ALREADY_RUNNING".into()),
        Err(error) if error == "SSH_VERRE_PORT_CLOSED" => {}
        Err(error) => return Err(error),
    }
    let architecture = target.run_setup_probe().await?;
    let (file, hash) = payload(&architecture).ok_or("SSH_INSTALL_UNSUPPORTED")?;
    let path = window
        .app_handle()
        .path()
        .resolve(format!("ssh-payloads/{file}"), BaseDirectory::Resource)
        .map_err(|_| "SSH_INSTALL_UNSUPPORTED")?;
    let mut binary = tokio::fs::File::open(path)
        .await
        .map_err(|_| "SSH_INSTALL_UNSUPPORTED")?;
    let size = binary
        .metadata()
        .await
        .map_err(|_| "SSH_INSTALL_UNSUPPORTED")?
        .len();
    if size == 0 || size > MAX_PAYLOAD {
        return Err("SSH_INSTALL_UNSUPPORTED".into());
    }

    let launch = command(verre_port, hash, size as usize, replace_managed);
    timeout(Duration::from_secs(150), async {
        let child = target
            .remote_command(&launch)
            .stdin(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| "SSH_INSTALL_FAILED")?;
        send_payload(child, &mut binary, size).await
    })
    .await
    .map_err(|_| "SSH_INSTALL_FAILED")??;

    for _ in 0..10 {
        if target.check(probe).await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    Err("SSH_INSTALL_NOT_READY".into())
}

async fn send_payload(
    mut child: tokio::process::Child,
    binary: &mut tokio::fs::File,
    size: u64,
) -> Result<(), &'static str> {
    use tokio::io::AsyncReadExt as _;
    let mut stdin = child.stdin.take().ok_or("SSH_INSTALL_FAILED")?;
    let stdout = child.stdout.take().ok_or("SSH_INSTALL_FAILED")?;
    let send = async {
        tokio::io::copy(&mut binary.take(size), &mut stdin).await?;
        stdin.shutdown().await
    };
    let read = async {
        let mut marker = Vec::new();
        stdout.take(128).read_to_end(&mut marker).await?;
        Ok::<_, std::io::Error>(marker)
    };
    let (sent, marker, status) = tokio::join!(send, read, child.wait());
    let status = status.map_err(|_| "SSH_INSTALL_FAILED")?;
    match status.code() {
        Some(0) if sent.is_ok() && marker.is_ok_and(|m| m == b"verre-installed-v1\n") => Ok(()),
        Some(23 | 24) => Err("SSH_INSTALL_UNSUPPORTED"),
        Some(25) => Err("SSH_INSTALL_USER_SERVICE"),
        Some(26) => Err("SSH_INSTALL_EXISTS"),
        Some(27) => Err("SSH_INSTALL_VERIFY_FAILED"),
        Some(28) => Err("SSH_INSTALL_NOT_READY"),
        Some(29) => Err("SSH_INSTALL_LINGER"),
        Some(30) => Err("SSH_INSTALL_BUSY"),
        _ => Err("SSH_INSTALL_FAILED"),
    }
}
