use std::{
    fs::{self, OpenOptions},
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use axum::{
    body::Body,
    extract::{Extension, Query, Request, State},
    http::{header::CONTENT_LENGTH, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::json;
use tokio::{io::AsyncWriteExt, sync::Semaphore};

use super::{auth, HttpState, RequestHost};

const GIB: u64 = 1024 * 1024 * 1024;
const DEFAULT_QUOTA: u64 = 16 * GIB;
const FREE_RESERVE: u64 = GIB / 2;
const MAX_ENTRIES: usize = 4096;
const UPLOAD_IDLE: Duration = Duration::from_secs(90);
const STAGING_PREFIX: &str = ".upload-";
const COMPLETE_PREFIX: &str = "drop-";
const FILE_PREFIX: &str = "attached-";
const ID_LEN: usize = 6;
// One writer at a time makes the byte quota atomic across simultaneous composer sends.
// Home also holds an exclusive OS lock, so another Verre cannot write to the same store.
static RECEIVING: Semaphore = Semaphore::const_new(1);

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
    // A paired network browser is not the host. SSH desktop authenticates on loopback.
    if client.remote() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !valid_name(&query.name) {
        return (StatusCode::BAD_REQUEST, "Invalid attachment name").into_response();
    }
    let Ok(permit) = RECEIVING.try_acquire() else {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            "Another attachment is uploading; try again",
        )
            .into_response();
    };
    let length = request
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    let protected: Vec<String> = request
        .headers()
        .get("x-verre-attachment-keep")
        .and_then(|header| header.to_str().ok())
        .unwrap_or_default()
        .split(',')
        .take(8)
        .filter(|id| valid_id(id, COMPLETE_PREFIX))
        .map(str::to_owned)
        .collect();
    let root = state.core.home.root().to_path_buf();
    let prepared = tokio::task::spawn_blocking(move || {
        let staged = Staged::new(&root, &query.name, quota(), &protected);
        (staged, permit)
    })
    .await;
    let Ok((staged, _permit)) = prepared else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let result = match staged {
        Ok(staged) => staged.receive(request.into_body(), length).await,
        Err(error) => Err(error),
    };
    match result {
        Ok(path) => Json(json!({ "path": path })).into_response(),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
            ) =>
        {
            (
                StatusCode::INSUFFICIENT_STORAGE,
                "Not enough attachment storage on the Verre host",
            )
                .into_response()
        }
        Err(error) if error.kind() == io::ErrorKind::TimedOut => (
            StatusCode::REQUEST_TIMEOUT,
            "Attachment upload paused for too long; try again",
        )
            .into_response(),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => (
            StatusCode::BAD_REQUEST,
            "Attachment upload was interrupted; try again",
        )
            .into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not store attachment",
        )
            .into_response(),
    }
}

fn quota() -> Option<u64> {
    match std::env::var("VERRE_ATTACHMENT_QUOTA_GIB")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        Some(0) => None,
        Some(n) => Some(n.saturating_mul(GIB)),
        None => Some(DEFAULT_QUOTA),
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

fn valid_id(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix).is_some_and(|suffix| {
        suffix.len() == ID_LEN && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

struct Completed {
    dir: PathBuf,
    file: PathBuf,
    retained_since: SystemTime,
    bytes: u64,
    protected: bool,
}

struct Staged {
    dir: tempfile::TempDir,
    name: String,
    store: PathBuf,
    max_incoming: u64,
    quota: u64,
    completed: Vec<Completed>,
}

impl Staged {
    fn new(root: &Path, name: &str, quota: Option<u64>, keep: &[String]) -> io::Result<Self> {
        if !valid_name(name) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let root = root.canonicalize()?;
        let store = root.join("attachments");
        if !store.exists() {
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.recursive(false).create(&store)?;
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
        let mut completed = Vec::new();
        for dir in fs::read_dir(&store)? {
            let dir = dir?;
            if !dir.file_type()?.is_dir() {
                continue;
            }
            let name = dir.file_name();
            let Some(id) = name.to_str() else { continue };
            if valid_id(id, STAGING_PREFIX) {
                // A process crash may leave an unpublished directory behind.
                fs::remove_dir_all(dir.path())?;
                continue;
            }
            if !valid_id(id, COMPLETE_PREFIX) {
                continue;
            }
            let mut entries = fs::read_dir(dir.path())?;
            let (Some(entry), None) = (entries.next().transpose()?, entries.next().transpose()?)
            else {
                continue;
            };
            if !entry.file_type()?.is_file()
                || !entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.strip_prefix(FILE_PREFIX).is_some_and(valid_name))
            {
                continue;
            }
            completed.push(Completed {
                dir: dir.path(),
                file: entry.path(),
                retained_since: dir.metadata()?.modified()?,
                bytes: entry.metadata()?.len(),
                protected: keep.iter().any(|saved| saved == id),
            });
        }
        completed.sort_unstable_by(|a, b| {
            a.retained_since
                .cmp(&b.retained_since)
                .then_with(|| a.dir.cmp(&b.dir))
        });
        let quota = quota.unwrap_or(u64::MAX);
        let protected_bytes = completed
            .iter()
            .filter(|item| item.protected)
            .fold(0_u64, |used, item| used.saturating_add(item.bytes));
        let dir = tempfile::Builder::new()
            .prefix(STAGING_PREFIX)
            .rand_bytes(ID_LEN)
            .tempdir_in(&store)?;
        Ok(Self {
            dir,
            name: format!("{FILE_PREFIX}{name}"),
            store,
            max_incoming: quota.saturating_sub(protected_bytes),
            quota,
            completed,
        })
    }

    async fn receive(self, body: Body, length: Option<u64>) -> io::Result<PathBuf> {
        let available = |bytes| -> io::Result<()> {
            if free_bytes(&self.store)? < FREE_RESERVE.saturating_add(bytes) {
                return Err(io::ErrorKind::StorageFull.into());
            }
            Ok(())
        };
        if let Some(bytes) = length {
            if bytes > self.max_incoming {
                return Err(io::ErrorKind::StorageFull.into());
            }
            available(bytes)?;
        }
        available(0)?;
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = tokio::fs::File::from_std(opts.open(self.dir.path().join(&self.name))?);
        let mut stream = body.into_data_stream();
        let mut written = 0_u64;
        while let Some(chunk) = tokio::time::timeout(UPLOAD_IDLE, stream.next())
            .await
            .map_err(|_| io::ErrorKind::TimedOut)?
        {
            let chunk = chunk.map_err(|_| io::ErrorKind::UnexpectedEof)?;
            let next = written.saturating_add(chunk.len() as u64);
            if next > self.max_incoming {
                return Err(io::ErrorKind::StorageFull.into());
            }
            available(chunk.len() as u64)?;
            file.write_all(&chunk).await?;
            written = next;
        }
        if length.is_some_and(|bytes| bytes != written) {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        file.sync_data().await?;
        drop(file);
        let suffix = self
            .dir
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix(STAGING_PREFIX))
            .ok_or_else(|| io::Error::other("Invalid attachment staging directory"))?;
        let completed = self.store.join(format!("{COMPLETE_PREFIX}{suffix}"));
        if fs::symlink_metadata(&completed).is_ok() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        self.evict_for(written)?;
        fs::rename(self.dir.path(), &completed)?;
        Ok(completed.join(&self.name))
    }

    fn evict_for(&self, incoming: u64) -> io::Result<()> {
        let mut bytes = self
            .completed
            .iter()
            .fold(incoming as u128, |sum, item| sum + item.bytes as u128);
        let mut count = self.completed.len() + 1;
        let mut evictions = Vec::new();
        for item in self.completed.iter().filter(|item| !item.protected) {
            if bytes <= self.quota as u128 && count <= MAX_ENTRIES {
                break;
            }
            evictions.push(item);
            bytes -= item.bytes as u128;
            count -= 1;
        }
        if bytes > self.quota as u128 || count > MAX_ENTRIES {
            return Err(io::ErrorKind::StorageFull.into());
        }
        for item in evictions {
            // Only the recognized file and its empty directory are removed; no recursive prune.
            fs::remove_file(&item.file)?;
            fs::remove_dir(&item.dir)?;
        }
        Ok(())
    }
}

#[cfg(unix)]
fn free_bytes(path: &Path) -> io::Result<u64> {
    use std::{ffi::CString, mem::MaybeUninit, os::unix::ffi::OsStrExt};
    let path = CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)?;
    let mut info = MaybeUninit::<libc::statvfs>::uninit();
    // statvfs initializes the struct on success only.
    if unsafe { libc::statvfs(path.as_ptr(), info.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let info = unsafe { info.assume_init() };
    // libc uses different field widths on supported Unix targets.
    Ok(((info.f_bavail as u128) * (info.f_frsize as u128)).min(u64::MAX as u128) as u64)
}

#[cfg(windows)]
fn free_bytes(path: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut available = 0_u64;
    // path is UTF-16 and NUL-terminated; the unused outputs are optional.
    let result = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if result == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(available)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn store(root: &Path, name: &str, bytes: &'static str) -> io::Result<PathBuf> {
        Staged::new(root, name, Some(1024), &[])?
            .receive(Body::from(bytes), Some(bytes.len() as u64))
            .await
    }

    #[tokio::test]
    async fn attachments_are_unique_and_do_not_take_paths() {
        let root = tempfile::tempdir().unwrap();
        for name in ["../x", "dir\\x", "c:x", ".", "x\n", "x."] {
            assert!(Staged::new(root.path(), name, None, &[]).is_err(), "{name}");
        }
        assert!(!root.path().join("attachments").exists());
        let one = store(root.path(), "Notes 中文.txt", "first").await.unwrap();
        let two = store(root.path(), "Notes 中文.txt", "second")
            .await
            .unwrap();
        assert_ne!(one, two);
        assert!(one.starts_with(root.path().canonicalize().unwrap().join("attachments")));
        assert_eq!(fs::read(one).unwrap(), b"first");
        assert_eq!(fs::read(two).unwrap(), b"second");
    }

    #[tokio::test]
    async fn streams_larger_files_and_enforces_total_quota_for_unknown_lengths() {
        let root = tempfile::tempdir().unwrap();
        let stale = root.path().join("attachments/.upload-stale1");
        fs::create_dir(root.path().join("attachments")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(stale.parent().unwrap(), fs::Permissions::from_mode(0o700))
                .unwrap();
        }
        fs::create_dir(&stale).unwrap();
        fs::write(stale.join("partial"), b"stale").unwrap();
        let budget = 12 * 1024 * 1024;
        let chunk = axum::body::Bytes::from(vec![b'x'; 1024 * 1024]);
        let chunks = (0..10)
            .map(|_| Ok::<_, io::Error>(chunk.clone()))
            .collect::<Vec<_>>();
        let large = Staged::new(root.path(), "large.txt", Some(budget), &[])
            .unwrap()
            .receive(Body::from_stream(futures_util::stream::iter(chunks)), None)
            .await
            .unwrap();
        assert!(!stale.exists());
        assert_eq!(fs::metadata(&large).unwrap().len(), 10 * 1024 * 1024);
        let chunks = (0..13)
            .map(|_| Ok::<_, io::Error>(chunk.clone()))
            .collect::<Vec<_>>();
        let error = Staged::new(root.path(), "over.txt", Some(budget), &[])
            .unwrap()
            .receive(Body::from_stream(futures_util::stream::iter(chunks)), None)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert_eq!(
            fs::read_dir(large.parent().unwrap().parent().unwrap())
                .unwrap()
                .count(),
            1
        );
        let interrupted = futures_util::stream::iter([
            Ok(axum::body::Bytes::from_static(b"part")),
            Err(io::Error::other("lost")),
        ]);
        let error = Staged::new(root.path(), "interrupted.txt", None, &[])
            .unwrap()
            .receive(Body::from_stream(interrupted), None)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(
            fs::read_dir(large.parent().unwrap().parent().unwrap())
                .unwrap()
                .count(),
            1
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn prunes_oldest_only_after_successful_upload_and_preserves_current_draft() {
        use std::fs::FileTimes;
        let root = tempfile::tempdir().unwrap();
        let first = store(root.path(), "first.txt", "aa").await.unwrap();
        let kept = store(root.path(), "kept.txt", "bb").await.unwrap();
        let last = store(root.path(), "last.txt", "cc").await.unwrap();
        for (index, path) in [&kept, &first, &last].into_iter().enumerate() {
            let time = SystemTime::UNIX_EPOCH + Duration::from_secs(100 + index as u64);
            fs::File::open(path.parent().unwrap())
                .unwrap()
                .set_times(FileTimes::new().set_modified(time))
                .unwrap();
        }
        let keep = &[kept
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned()];
        let interrupted = futures_util::stream::iter([
            Ok(axum::body::Bytes::from_static(b"part")),
            Err(io::Error::other("lost")),
        ]);
        assert!(Staged::new(root.path(), "broken.txt", Some(8), keep)
            .unwrap()
            .receive(Body::from_stream(interrupted), None)
            .await
            .is_err());
        assert!(first.exists() && kept.exists() && last.exists());
        let new = Staged::new(root.path(), "new.txt", Some(8), keep)
            .unwrap()
            .receive(Body::from("dddd"), Some(4))
            .await
            .unwrap();
        assert!(!first.exists());
        assert!(kept.exists() && last.exists() && new.exists());
    }

    #[tokio::test]
    async fn only_an_authenticated_local_session_can_stream_a_large_attachment() {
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

        let payload = vec![0x5a_u8; 12 * 1024 * 1024];
        let receipt: serde_json::Value = client
            .post(&endpoint)
            .bearer_auth(token)
            .body(payload.clone())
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
        assert_eq!(fs::read(path).unwrap(), payload);
        stop.send(()).unwrap();
        serving.await.unwrap().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn attachment_store_rejects_symlink() {
        let root = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(other.path(), root.path().join("attachments")).unwrap();
        assert!(Staged::new(root.path(), "file.txt", None, &[]).is_err());
        assert_eq!(fs::read_dir(other.path()).unwrap().count(), 0);
    }
}
