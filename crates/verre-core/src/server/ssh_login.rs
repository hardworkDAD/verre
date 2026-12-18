use std::{
    collections::VecDeque,
    fs, io,
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    time::timeout,
};

use crate::home::{device_token_hash, equal, secret};

use super::HttpState;

const TTL: Duration = Duration::from_secs(60);
const SOCKET_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_TICKETS: usize = 32;

#[derive(Default)]
pub(super) struct Tickets(Mutex<VecDeque<(Instant, String)>>);

impl Tickets {
    fn issue(&self, now: Instant) -> io::Result<String> {
        let ticket = format!("ssh_{}", secret(32).map_err(io::Error::other)?);
        let mut entries = self.0.lock().unwrap();
        entries.retain(|(issued, _)| now.saturating_duration_since(*issued) < TTL);
        if entries.len() >= MAX_TICKETS {
            entries.pop_front();
        }
        entries.push_back((now, device_token_hash(&ticket)));
        Ok(ticket)
    }

    pub(super) fn redeem(&self, ticket: &str, now: Instant) -> bool {
        if !super::valid_ssh_ticket(ticket) {
            return false;
        }
        let hash = device_token_hash(ticket);
        let mut entries = self.0.lock().unwrap();
        entries.retain(|(issued, _)| now.saturating_duration_since(*issued) < TTL);
        let index = entries.iter().position(|(_, entry)| equal(entry, &hash));
        index.and_then(|index| entries.remove(index)).is_some()
    }
}

fn uid() -> u32 {
    // SAFETY: geteuid has no arguments or memory preconditions.
    unsafe { libc::geteuid() }
}

fn socket_path(root: &Path, port: u16) -> io::Result<PathBuf> {
    let root = root.canonicalize()?;
    let info = root.metadata()?;
    if !info.is_dir() || info.uid() != uid() || info.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "SSH login requires a private Verre data directory",
        ));
    }
    Ok(root.join(format!("ssh-{port}.sock")))
}

fn check_peer(stream: &UnixStream) -> io::Result<()> {
    if stream.peer_cred()?.uid() != uid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "SSH login requires the Verre service's Linux user",
        ));
    }
    Ok(())
}

pub(super) struct LoginListener {
    listener: UnixListener,
    path: PathBuf,
}

impl Drop for LoginListener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub(super) fn bind(root: &Path, port: u16) -> io::Result<LoginListener> {
    let path = socket_path(root, port)?;
    // The running core holds the data directory lock, so only a stale socket can be here.
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_socket() && meta.uid() == uid() => fs::remove_file(&path)?,
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "SSH login socket path is occupied",
            ))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = LoginListener {
        listener: UnixListener::bind(&path)?,
        path,
    };
    fs::set_permissions(&listener.path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

pub(super) async fn serve(listener: LoginListener, state: Arc<HttpState>) {
    while let Ok((mut stream, _)) = listener.listener.accept().await {
        if check_peer(&stream).is_err() {
            continue;
        }
        let Ok(ticket) = state.ssh_tickets.issue(Instant::now()) else {
            continue;
        };
        let _ = timeout(SOCKET_TIMEOUT, stream.write_all(ticket.as_bytes())).await;
    }
}

pub async fn read_ssh_ticket(port: u16) -> io::Result<String> {
    let (root, _) = crate::home::Home::discovery_paths().map_err(io::Error::other)?;
    read_ticket(&root, port).await
}

async fn read_ticket(root: &Path, port: u16) -> io::Result<String> {
    timeout(SOCKET_TIMEOUT, async move {
        let stream = UnixStream::connect(socket_path(root, port)?).await?;
        check_peer(&stream)?;
        let mut ticket = String::new();
        stream.take(69).read_to_string(&mut ticket).await?;
        if !super::valid_ssh_ticket(&ticket) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid SSH login response",
            ));
        }
        Ok(ticket)
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Verre SSH login timed out"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tickets_are_bound_to_the_issuer_and_expire_after_one_minute() {
        let issuer = Tickets::default();
        let other = Tickets::default();
        let now = Instant::now();
        let ticket = issuer.issue(now).unwrap();
        assert!(!other.redeem(&ticket, now));
        assert!(issuer.redeem(&ticket, now + TTL - Duration::from_secs(1)));
        assert!(!issuer.redeem(&ticket, now + TTL - Duration::from_secs(1)));

        let expired = issuer.issue(now).unwrap();
        assert!(!issuer.redeem(&expired, now + TTL));
    }

    #[tokio::test]
    async fn http_endpoint_redeems_a_ticket_once_and_refuses_forwarded_requests() {
        use reqwest::{Client, StatusCode};

        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join(".verre");
        let home = crate::home::Home::open(dir.clone(), root.path().into()).unwrap();
        let core = crate::Core::new(home, crate::registry::Registry::default());
        let server = super::super::Server::bind(core, Some(0)).await.unwrap();
        let address = server.address();
        let ticket = server.state.ssh_tickets.issue(Instant::now()).unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let serving = tokio::spawn(server.serve(async {
            let _ = stopped.await;
        }));

        let client = Client::builder().no_proxy().build().unwrap();
        let endpoint = format!("http://{address}/api/auth/local");
        let attempt = || {
            client
                .post(&endpoint)
                .json(&serde_json::json!({ "token": ticket }))
        };
        let forwarded = attempt()
            .header("x-forwarded-host", "not-local.example")
            .send()
            .await
            .unwrap();
        assert_eq!(forwarded.status(), StatusCode::FORBIDDEN);

        let (left, right) = tokio::join!(attempt().send(), attempt().send());
        let left = left.unwrap();
        let right = right.unwrap();
        let session = match (left.status(), right.status()) {
            (StatusCode::OK, StatusCode::UNAUTHORIZED) => left,
            (StatusCode::UNAUTHORIZED, StatusCode::OK) => right,
            statuses => panic!("expected one successful redemption, got {statuses:?}"),
        }
        .json::<serde_json::Value>()
        .await
        .unwrap();
        assert_eq!(session["remoteClient"], false);
        let session_check = client
            .get(format!("http://{address}/api/auth/session"))
            .bearer_auth(session["session"].as_str().unwrap())
            .send()
            .await
            .unwrap();
        assert_eq!(session_check.status(), StatusCode::OK);

        stop.send(()).unwrap();
        serving.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn enabled_unix_listener_issues_ticket_to_local_user_and_cleans_up() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join(".verre");
        let home = crate::home::Home::open(dir.clone(), root.path().into()).unwrap();
        let core = crate::Core::new(home, crate::registry::Registry::default());
        let mut server = super::super::Server::bind(core, Some(0)).await.unwrap();
        let port = server.address().port();

        assert!(read_ticket(&dir, port).await.is_err());
        let path = socket_path(&dir, port).unwrap();
        fs::write(&path, "not a socket").unwrap();
        assert_eq!(
            server.enable_ssh_login().unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "not a socket");
        fs::remove_file(&path).unwrap();
        server.enable_ssh_login().unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);

        let state = server.state.clone();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let serving = tokio::spawn(server.serve(async {
            let _ = stopped.await;
        }));
        let first = read_ticket(&dir, port).await.unwrap();
        let second = read_ticket(&dir, port).await.unwrap();
        assert!(first != second);
        assert!(state.ssh_tickets.redeem(&first, Instant::now()));
        assert!(!state.ssh_tickets.redeem(&first, Instant::now()));

        stop.send(()).unwrap();
        serving.await.unwrap().unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn issuance_is_bounded() {
        let issuer = Tickets::default();
        let now = Instant::now();
        let first = issuer.issue(now).unwrap();
        let mut last = String::new();
        for _ in 0..MAX_TICKETS {
            last = issuer.issue(now).unwrap();
        }
        assert!(!issuer.redeem(&first, now));
        assert!(issuer.redeem(&last, now));
    }
}
