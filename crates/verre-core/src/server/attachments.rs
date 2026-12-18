use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use axum::{
    body::to_bytes,
    extract::{Extension, Query, Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Semaphore;

use super::{auth, HttpState, RequestHost};

const MAX_FILE: usize = 8 * 1024 * 1024;
const MAX_TOTAL: u64 = 256 * 1024 * 1024;
const MAX_ENTRIES: usize = 512;
static RECEIVING: Semaphore = Semaphore::const_new(4);
static STORE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Deserialize)]
pub(super) struct AttachmentQuery {
    name: String,
}

pub(super) async fn upload(
    State(state): State<Arc<HttpState>>,
    Extension(host): Extension<RequestHost>,
    Query(query): Query<AttachmentQuery>,
    request: Request,
) -> Response {
    let Some(client) = auth::bearer_client(&state, &host, request.headers()) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    // A paired network browser is not the host. The same-user desktop SSH tunnel authenticates
    // via the regular loopback login and gets the same permission as the local desktop.
    if client.remote() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !valid_name(&query.name) {
        return (StatusCode::BAD_REQUEST, "Invalid attachment name").into_response();
    }
    let Ok(_permit) = RECEIVING.try_acquire() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    let Ok(bytes) = to_bytes(request.into_body(), MAX_FILE).await else {
        return (StatusCode::PAYLOAD_TOO_LARGE, "Attachment exceeds 8 MiB").into_response();
    };
    let root = state.core.home.root().to_path_buf();
    match tokio::task::spawn_blocking(move || stage(&root, &query.name, &bytes)).await {
        Ok(Ok(path)) => Json(json!({ "path": path })).into_response(),
        Ok(Err(error)) if error.kind() == io::ErrorKind::StorageFull => (
            StatusCode::INSUFFICIENT_STORAGE,
            "The Verre attachment store is full",
        )
            .into_response(),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not store attachment",
        )
            .into_response(),
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 180
        && name.trim() == name
        && !name.ends_with('.')
        && !name.chars().any(|ch| {
            ch.is_control() || matches!(ch, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
        })
}

fn stage(root: &Path, name: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    if !valid_name(name) || bytes.len() > MAX_FILE {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let _lock = STORE_LOCK
        .lock()
        .map_err(|_| io::Error::other("Attachment store lock"))?;
    let root = root.canonicalize()?;
    let store = root.join("attachments");
    if !store.exists() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&store)?;
    }
    let meta = fs::symlink_metadata(&store)?;
    if !meta.is_dir() || store.canonicalize()?.parent() != Some(root.as_path()) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    let mut used = bytes.len() as u64;
    let mut scanned = 0;
    for (index, dir) in fs::read_dir(&store)?.enumerate() {
        if index + 1 >= MAX_ENTRIES {
            return Err(io::ErrorKind::StorageFull.into());
        }
        let dir = dir?;
        if !dir.file_type()?.is_dir() {
            continue;
        }
        for entry in fs::read_dir(dir.path())? {
            scanned += 1;
            let entry = entry?;
            if entry.file_type()?.is_file() {
                used = used.saturating_add(entry.metadata()?.len());
            }
            if used > MAX_TOTAL || scanned >= MAX_ENTRIES {
                return Err(io::ErrorKind::StorageFull.into());
            }
        }
    }
    let upload = tempfile::Builder::new()
        .prefix("drop-")
        .tempdir_in(&store)?;
    // Always prefix the on-disk name, including Windows device names like NUL.txt.
    let path = upload.path().join(format!("attached-{name}"));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&path)?;
    file.write_all(bytes)?;
    drop(file);
    let _ = upload.keep();
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachments_are_bounded_unique_and_do_not_take_paths() {
        let root = tempfile::tempdir().unwrap();
        for name in ["../x", "dir\\x", "c:x", ".", "x\n", "x."] {
            assert!(stage(root.path(), name, b"test").is_err(), "{name}");
        }
        assert!(stage(root.path(), "huge.txt", &vec![0; MAX_FILE + 1]).is_err());
        assert!(!root.path().join("attachments").exists());
        let one = stage(root.path(), "Notes 中文.txt", b"first").unwrap();
        let two = stage(root.path(), "Notes 中文.txt", b"second").unwrap();
        assert_ne!(one, two);
        assert!(one.starts_with(root.path().canonicalize().unwrap().join("attachments")));
        assert_eq!(fs::read(one).unwrap(), b"first");
        assert_eq!(fs::read(two).unwrap(), b"second");
    }

    #[tokio::test]
    async fn only_an_authenticated_local_session_can_upload_an_attachment() {
        use reqwest::Client;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(".verre");
        let home = crate::home::Home::open(root.clone(), tmp.path().into()).unwrap();
        let login = home.local_token();
        let core = crate::Core::new(home, crate::registry::Registry::default());
        let server = super::super::Server::bind(core, Some(0)).await.unwrap();
        let address = server.address();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let serving = tokio::spawn(server.serve(async {
            let _ = stopped.await;
        }));
        let client = Client::builder().no_proxy().build().unwrap();
        let url = format!("http://{address}");
        let endpoint = format!("{url}/api/workspace/attachment?name=notes.txt");
        let sent = client
            .post(&endpoint)
            .body("private bytes")
            .send()
            .await
            .unwrap();
        assert_eq!(sent.status(), StatusCode::UNAUTHORIZED);
        assert!(!root.join("attachments").exists());

        let session: serde_json::Value = client
            .post(format!("{url}/api/auth/local"))
            .json(&json!({"token": login}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let token = session["session"].as_str().unwrap();
        let denied = client
            .post(&endpoint)
            .header("origin", "https://elsewhere.invalid")
            .bearer_auth(token)
            .body("private bytes")
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        assert!(!root.join("attachments").exists());

        let receipt: serde_json::Value = client
            .post(&endpoint)
            .bearer_auth(token)
            .body("allowed bytes")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let path = PathBuf::from(receipt["path"].as_str().unwrap());
        assert!(path.starts_with(root.canonicalize().unwrap().join("attachments")));
        assert_eq!(fs::read(path).unwrap(), b"allowed bytes");
        stop.send(()).unwrap();
        serving.await.unwrap().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn attachment_store_rejects_symlink() {
        let root = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(other.path(), root.path().join("attachments")).unwrap();
        assert!(stage(root.path(), "file.txt", b"x").is_err());
        assert_eq!(fs::read_dir(other.path()).unwrap().count(), 0);
    }
}
