use tauri::{path::BaseDirectory, Manager, WebviewWindow};
use verre_remote::{
    install_managed, BuildVersion, InstallOptions, InstallPayload, RemoteError, Target,
};

use crate::require_local_window;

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

#[tauri::command]
pub(crate) async fn install_ssh_host(
    window: WebviewWindow,
    destination: String,
    verre_port: u16,
    replace_managed: Option<bool>,
    allow_downgrade: Option<bool>,
) -> Result<(), String> {
    require_local_window(&window)?;
    let target = Target::new(destination.trim().to_owned(), verre_port)
        .map_err(RemoteError::into_ui_message)?;
    if !available() {
        return Err(RemoteError::InstallUnsupported.into_ui_message());
    }

    let app = window.app_handle().clone();
    let options = InstallOptions {
        replace_managed: replace_managed.unwrap_or(false),
        allow_downgrade: allow_downgrade.unwrap_or(false),
    };
    install_managed(&target, options, |architecture| {
        let (file, hash) = payload(architecture).ok_or(RemoteError::InstallUnsupported)?;
        let path = app
            .path()
            .resolve(format!("ssh-payloads/{file}"), BaseDirectory::Resource)
            .map_err(|_| RemoteError::InstallUnsupported)?;
        Ok(InstallPayload {
            path,
            sha256: hash.to_owned(),
            build: BuildVersion::current_package(),
        })
    })
    .await
    .map_err(RemoteError::into_ui_message)
}
