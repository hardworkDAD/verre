use std::{
    fs, io,
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

use tokio::net::{UnixListener, UnixStream};

fn uid() -> u32 {
    // SAFETY: geteuid has no arguments or memory preconditions.
    unsafe { libc::geteuid() }
}

pub(super) fn socket_path(root: &Path, name: &str, port: u16) -> io::Result<PathBuf> {
    let root = root.canonicalize()?;
    let info = root.metadata()?;
    if !info.is_dir() || info.uid() != uid() || info.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Requires a private Verre data directory",
        ));
    }
    Ok(root.join(format!("{name}-{port}.sock")))
}

pub(super) fn check_peer(stream: &UnixStream) -> io::Result<()> {
    if stream.peer_cred()?.uid() != uid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Requires the Verre service's Linux user",
        ));
    }
    Ok(())
}

pub(super) struct LocalListener {
    pub(super) listener: UnixListener,
    path: PathBuf,
}

impl Drop for LocalListener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub(super) fn bind(root: &Path, name: &str, port: u16) -> io::Result<LocalListener> {
    let path = socket_path(root, name, port)?;
    // The running core holds the data directory lock, so only a stale socket can be here.
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_socket() && meta.uid() == uid() => fs::remove_file(&path)?,
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Verre local socket path is occupied",
            ))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = LocalListener {
        listener: UnixListener::bind(&path)?,
        path,
    };
    fs::set_permissions(&listener.path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}
