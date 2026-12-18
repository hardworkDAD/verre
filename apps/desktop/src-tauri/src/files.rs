use tauri::{
    ipc::{InvokeBody, Request},
    webview::NewWindowResponse,
    AppHandle, Manager, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
};
use tauri_plugin_dialog::DialogExt;

use super::{open_external, require_local_window};

const MAX_DOWNLOAD_BYTES: usize = 32 * 1024 * 1024;

fn filter_for_extension(ext: &str) -> Option<(&'static str, &'static [&'static str])> {
    match ext {
        "md" => Some(("Markdown", &["md"])),
        "pdf" => Some(("PDF", &["pdf"])),
        "jpg" | "jpeg" => Some(("JPEG", &["jpg", "jpeg"])),
        "png" => Some(("PNG", &["png"])),
        "gif" => Some(("GIF", &["gif"])),
        "webp" => Some(("WebP", &["webp"])),
        "avif" => Some(("AVIF", &["avif"])),
        "bmp" => Some(("BMP", &["bmp"])),
        "svg" => Some(("SVG", &["svg"])),
        "ico" => Some(("ICO", &["ico"])),
        _ => None,
    }
}

fn open_remote_external(app: &AppHandle, url: &Url) {
    if matches!(url.scheme(), "http" | "https") {
        open_external(app, url);
    }
}

#[tauri::command]
pub async fn save_download(window: WebviewWindow, request: Request<'_>) -> Result<bool, String> {
    require_local_window(&window)?;
    let InvokeBody::Raw(body) = request.body() else {
        return Err("Expected a binary download".into());
    };
    let end = body
        .iter()
        .position(|b| *b == 0)
        .ok_or("Missing file name")?;
    if body.len().saturating_sub(end + 1) > MAX_DOWNLOAD_BYTES {
        return Err("File is too large to save".into());
    }
    let name = std::str::from_utf8(&body[..end]).map_err(|e| e.to_string())?;
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed != name
        || trimmed.len() > 200
        || name
            .chars()
            .any(|c| c.is_control() || "/\\:*?\"<>|".contains(c))
    {
        return Err("Invalid file name".into());
    }
    let (stem, raw_ext) = name.rsplit_once('.').ok_or("Missing extension")?;
    if stem.trim_matches(['.', ' ']).is_empty() {
        return Err("Invalid file name".into());
    }
    let ext = raw_ext.to_ascii_lowercase();
    let (filter_label, extensions) = filter_for_extension(&ext).ok_or("Unsupported file type")?;
    let dialog = window
        .dialog()
        .file()
        .set_parent(&window)
        .set_file_name(name)
        .add_filter(filter_label, extensions);
    let bytes = body[end + 1..].to_vec();
    tauri::async_runtime::spawn_blocking(move || {
        let Some(path) = dialog.blocking_save_file() else {
            return Ok(false);
        };
        let path = path.into_path().map_err(|e| e.to_string())?;
        std::fs::write(path, bytes).map_err(|e| e.to_string())?;
        Ok(true)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn desktop_recovery(
    window: WebviewWindow,
    update: Option<serde_json::Value>,
) -> Result<Option<serde_json::Value>, String> {
    require_local_window(&window)?;
    let core = window
        .state::<std::sync::Weak<verre_core::Core>>()
        .upgrade()
        .ok_or("Core unavailable")?;
    tauri::async_runtime::spawn_blocking(move || {
        core.home
            .desktop_recovery(update)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn open_host(window: WebviewWindow, address: String) -> Result<(), String> {
    require_local_window(&window)?;
    let url = Url::parse(&address).map_err(|e| e.to_string())?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("Enter an HTTPS origin without a path or credentials".into());
    }
    let origin = url.origin().ascii_serialization();
    let label = host_window_label("host", &origin);
    open_host_window(window.app_handle(), &label, &origin, url, None)?;
    Ok(())
}

#[tauri::command]
pub async fn open_ssh_host(
    window: WebviewWindow,
    destination: String,
    verre_port: u16,
    token: String,
) -> Result<(), String> {
    require_local_window(&window)?;
    let destination = destination.trim().to_owned();
    let target = super::ssh::Target::new(destination.clone(), verre_port)?;
    let host = format!("{destination}:{verre_port}");
    let label = host_window_label("ssh-host", &host);
    let app = window.app_handle();
    if let Some(existing) = app.get_webview_window(&label) {
        return focus_host(&existing);
    }
    let token = token.trim();
    if !token.is_empty()
        && (token.len() != 64 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Err("Paste the local token from the remote Verre server's startup link".into());
    }
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|error| format!("Could not bind a local SSH tunnel: {error}"))?;
    let address = listener.local_addr().map_err(|error| error.to_string())?;
    target.check(address).await?;
    if let Some(existing) = app.get_webview_window(&label) {
        return focus_host(&existing);
    }
    let std::net::SocketAddr::V4(address) = address else {
        return Err("Expected an IPv4 SSH listener".into());
    };
    let manual = (!token.is_empty()).then_some(token);
    let forwarding = target.clone();
    let task = TunnelTask(tokio::spawn(super::ssh::serve(listener, forwarding)).abort_handle());
    let session = super::ssh_auth::sign_in(address, manual, || target.ticket()).await?;
    if let Some(existing) = app.get_webview_window(&label) {
        return focus_host(&existing);
    }
    let url = Url::parse(&format!("http://{address}/"))
        .map_err(|_| "Could not open the SSH host window".to_owned())?;
    let remote = open_host_window(app, &label, &format!("SSH · {host}"), url, Some(&session))?;
    remote.on_window_event(move |event| {
        if matches!(event, tauri::WindowEvent::Destroyed) {
            task.stop();
        }
    });
    Ok(())
}

struct TunnelTask(tokio::task::AbortHandle);

impl TunnelTask {
    fn stop(&self) {
        self.0.abort();
    }
}

impl Drop for TunnelTask {
    fn drop(&mut self) {
        self.stop();
    }
}

fn host_window_label(prefix: &str, address: &str) -> String {
    let encoded: String = address.bytes().map(|byte| format!("{byte:02x}")).collect();
    format!("{prefix}-{encoded}")
}

fn focus_host(window: &WebviewWindow) -> Result<(), String> {
    let _ = window.unminimize();
    window.set_focus().map_err(|error| error.to_string())
}

fn open_host_window(
    app: &AppHandle,
    label: &str,
    title: &str,
    url: Url,
    session: Option<&str>,
) -> Result<WebviewWindow, String> {
    if let Some(existing) = app.get_webview_window(label) {
        focus_host(&existing)?;
        return Ok(existing);
    }
    let origin = url.origin();
    let builder = WebviewWindowBuilder::new(app, label, WebviewUrl::External(url))
        .title(format!("Verre · {title}"))
        .inner_size(1100.0, 780.0)
        .min_inner_size(480.0, 520.0)
        .center();
    let builder = if let Some(session) = session {
        // SSH windows use the web picker and drag/drop buffers, not Windows local paths.
        builder.disable_drag_drop_handler().initialization_script(
            super::ssh_auth::seed_session_script(&origin.ascii_serialization(), session),
        )
    } else {
        builder
    };
    #[cfg(target_os = "windows")]
    let builder = builder.additional_browser_args(super::BROWSER_ARGS);
    #[cfg(not(target_os = "macos"))]
    let builder = {
        let tag = app
            .try_state::<super::InstanceTag>()
            .and_then(|state| state.0.clone());
        if let Some(data) = super::webview_data_dir(app, tag.as_deref()) {
            builder.data_directory(data)
        } else {
            builder
        }
    };
    builder
        .on_navigation({
            let app = app.clone();
            let origin = origin.clone();
            move |target| {
                if target.origin() == origin || target.as_str() == "about:blank" {
                    return true;
                }
                open_remote_external(&app, target);
                false
            }
        })
        .on_new_window({
            let app = app.clone();
            move |target, _| {
                if target.origin() != origin {
                    open_remote_external(&app, &target);
                }
                NewWindowResponse::Deny
            }
        })
        .build()
        .map_err(|e| e.to_string())
}
