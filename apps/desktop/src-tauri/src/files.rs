use tauri::{
    ipc::{InvokeBody, Request},
    webview::NewWindowResponse,
    AppHandle, Manager, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent,
};
use tauri_plugin_dialog::DialogExt;
use verre_core::WindowTheme;

use super::{open_external, require_local_window};

const MAX_DOWNLOAD_BYTES: usize = 32 * 1024 * 1024;
const HOST_THEME_SYNC_SCRIPT: &str = r#"(() => {
    if (window.top !== window) return;
    let last = "";
    let observedMeta = null;
    const read = () => {
        const meta = document.querySelector('meta[name="theme-color"]');
        const raw = meta ? (meta.getAttribute("content") || "").trim() : "";
        const background = /^#[0-9a-f]{6}$/i.test(raw) ? raw.toLowerCase() : null;
        const dark = Boolean(document.documentElement && document.documentElement.classList.contains("dark"));
        return { theme: dark ? "dark" : "light", background };
    };
    const sync = () => {
        const invoke = window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke;
        if (!invoke) return;
        const next = read();
        const key = `${next.theme}:${next.background || ""}`;
        if (key === last) return;
        last = key;
        void invoke("sync_host_window_theme", next).catch(() => {});
    };
    const observeMeta = () => {
        const meta = document.querySelector('meta[name="theme-color"]');
        if (meta && meta !== observedMeta) {
            observedMeta = meta;
            new MutationObserver(sync).observe(meta, { attributes: true, attributeFilter: ["content"] });
            sync();
        }
    };
    const attach = () => {
        sync();
        if (document.documentElement) {
            new MutationObserver(sync).observe(document.documentElement, { attributes: true, attributeFilter: ["class"] });
        }
        observeMeta();
        if (document.head) {
            new MutationObserver(observeMeta).observe(document.head, { childList: true });
        }
    };
    if (document.readyState === "loading") {
        document.addEventListener("DOMContentLoaded", attach, { once: true });
    } else {
        attach();
    }
    window.addEventListener("load", sync, { once: true });
})();"#;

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
    let target = verre_remote::Target::new(destination.clone(), verre_port)
        .map_err(verre_remote::RemoteError::into_ui_message)?;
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
    let tunnel = target
        .start_tunnel()
        .await
        .map_err(verre_remote::RemoteError::into_ui_message)?;
    if let Some(existing) = app.get_webview_window(&label) {
        return focus_host(&existing);
    }
    let address = tunnel.address();
    let manual = (!token.is_empty()).then_some(token);
    let session = verre_remote::sign_in(address, manual, || target.ticket())
        .await
        .map_err(verre_remote::RemoteError::into_ui_message)?;
    if let Some(existing) = app.get_webview_window(&label) {
        return focus_host(&existing);
    }
    let url = Url::parse(&format!("http://{address}/"))
        .map_err(|_| "Could not open the SSH host window".to_owned())?;
    let remote = open_host_window(app, &label, &format!("SSH · {host}"), url, Some(&session))?;
    remote.on_window_event(move |event| {
        if matches!(event, tauri::WindowEvent::Destroyed) {
            tunnel.stop();
        }
    });
    Ok(())
}

#[tauri::command]
pub fn sync_host_window_theme(
    window: WebviewWindow,
    theme: Option<String>,
    background: Option<String>,
) -> Result<(), String> {
    let label = window.label();
    if !is_host_window_label(label) {
        return Err("Only available in remote host windows".into());
    }
    let parsed = parse_host_window_theme(theme, background)?;
    if let Some(windows) = window.try_state::<super::HostWindows>() {
        windows
            .0
            .lock()
            .unwrap()
            .entry(label.to_owned())
            .or_default()
            .theme = parsed.clone();
    }
    super::apply_window_theme(&window, &parsed);
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum HostWindowAction {
    StartDragging,
    Minimize,
    ToggleMaximize,
    Close,
    IsMaximized,
    IsFullscreen,
    EnableCustomChrome,
}

fn parse_host_window_action(action: &str) -> Result<HostWindowAction, String> {
    match action {
        "start_dragging" => Ok(HostWindowAction::StartDragging),
        "minimize" => Ok(HostWindowAction::Minimize),
        "toggle_maximize" => Ok(HostWindowAction::ToggleMaximize),
        "close" => Ok(HostWindowAction::Close),
        "is_maximized" => Ok(HostWindowAction::IsMaximized),
        "is_fullscreen" => Ok(HostWindowAction::IsFullscreen),
        "enable_custom_chrome" => Ok(HostWindowAction::EnableCustomChrome),
        _ => Err("Unsupported host window action".into()),
    }
}

#[cfg(target_os = "windows")]
fn enable_host_custom_chrome(window: &WebviewWindow) {
    let label = window.label().to_owned();
    let should_install = window
        .try_state::<super::HostWindows>()
        .map(|windows| {
            let mut guard = windows.0.lock().unwrap();
            let entry = guard.entry(label).or_default();
            if entry.custom_chrome {
                false
            } else {
                entry.custom_chrome = true;
                true
            }
        })
        .unwrap_or(true);
    if should_install {
        super::watch_window_state(window);
        super::windows_caption::install_win10_frameless(window, false);
    }
}

#[tauri::command]
pub fn host_window_control(
    window: WebviewWindow,
    action: String,
) -> Result<serde_json::Value, String> {
    if !is_host_window_label(window.label()) {
        return Err("Only available in remote host windows".into());
    }
    match parse_host_window_action(&action)? {
        HostWindowAction::StartDragging => {
            window.start_dragging().map_err(|e| e.to_string())?;
            Ok(serde_json::Value::Null)
        }
        HostWindowAction::Minimize => {
            window.minimize().map_err(|e| e.to_string())?;
            Ok(serde_json::Value::Null)
        }
        HostWindowAction::ToggleMaximize => {
            if window.is_maximized().map_err(|e| e.to_string())? {
                window.unmaximize().map_err(|e| e.to_string())?;
            } else {
                window.maximize().map_err(|e| e.to_string())?;
            }
            Ok(serde_json::Value::Null)
        }
        HostWindowAction::Close => {
            window.close().map_err(|e| e.to_string())?;
            Ok(serde_json::Value::Null)
        }
        HostWindowAction::IsMaximized => Ok(serde_json::Value::Bool(
            window.is_maximized().map_err(|e| e.to_string())?,
        )),
        HostWindowAction::IsFullscreen => Ok(serde_json::Value::Bool(
            window.is_fullscreen().map_err(|e| e.to_string())?,
        )),
        HostWindowAction::EnableCustomChrome => {
            #[cfg(target_os = "windows")]
            if !super::windows_caption::supports_native_caption_tint() {
                enable_host_custom_chrome(&window);
            }
            Ok(serde_json::Value::Bool(
                window.is_maximized().unwrap_or(false),
            ))
        }
    }
}

fn is_host_window_label(label: &str) -> bool {
    label.starts_with("host-") || label.starts_with("ssh-host-")
}

fn parse_host_window_theme(
    theme: Option<String>,
    background: Option<String>,
) -> Result<WindowTheme, String> {
    let theme = match theme
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some("light") => Some("light".to_owned()),
        Some("dark") => Some("dark".to_owned()),
        Some("system") | None => None,
        Some(_) => return Err("Invalid theme value".into()),
    };
    let background = match background
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(hex)
            if hex.strip_prefix('#').is_some_and(|digits| {
                digits.len() == 6 && digits.bytes().all(|byte| byte.is_ascii_hexdigit())
            }) =>
        {
            Some(hex.to_ascii_lowercase())
        }
        None => None,
        Some(_) => return Err("Invalid background hex color".into()),
    };
    Ok(WindowTheme { theme, background })
}

fn host_window_label(prefix: &str, address: &str) -> String {
    let encoded: String = address.bytes().map(|byte| format!("{byte:02x}")).collect();
    format!("{prefix}-{encoded}")
}

fn focus_host(window: &WebviewWindow) -> Result<(), String> {
    let _ = window.unminimize();
    window.set_focus().map_err(|error| error.to_string())
}

fn initial_host_theme(app: &AppHandle) -> WindowTheme {
    app.try_state::<super::MainTheme>()
        .and_then(|state| state.0.as_ref().map(|rx| rx.borrow().clone()))
        .unwrap_or_default()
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
    let initial_theme = initial_host_theme(app);
    let builder = WebviewWindowBuilder::new(app, label, WebviewUrl::External(url))
        .title(format!("Verre · {title}"))
        .inner_size(1100.0, 780.0)
        .min_inner_size(480.0, 520.0)
        .center()
        .theme(super::native_theme(initial_theme.theme.as_deref()))
        .initialization_script(HOST_THEME_SYNC_SCRIPT);
    let builder = if let Some(background) = super::window_background(&initial_theme) {
        builder.background_color(background)
    } else {
        builder
    };
    let builder = if let Some(session) = session {
        // SSH windows use the web picker and drag/drop buffers, not Windows local paths.
        builder.disable_drag_drop_handler().initialization_script(
            verre_remote::seed_session_script(&origin.ascii_serialization(), session),
        )
    } else {
        builder
    };
    #[cfg(target_os = "windows")]
    let builder = {
        let builder = builder
            .decorations(true)
            .additional_browser_args(super::BROWSER_ARGS);
        if !super::windows_caption::supports_native_caption_tint() {
            let host_title = serde_json::to_string(title).map_err(|e| e.to_string())?;
            builder.initialization_script(format!(
                r#"window.__VERRE_HOST_DESKTOP__ = {{ platform: "windows", chrome: "custom", maximized: false, fullscreen: false, hostTitle: {host_title} }};"#
            ))
        } else {
            builder
        }
    };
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
    let window = builder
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
        .map_err(|e| e.to_string())?;
    if let Some(windows) = app.try_state::<super::HostWindows>() {
        windows.0.lock().unwrap().insert(
            label.to_owned(),
            super::HostWindowEntry {
                theme: initial_theme.clone(),
                #[cfg(target_os = "windows")]
                custom_chrome: false,
            },
        );
    }
    super::apply_window_theme(&window, &initial_theme);
    let target = window.clone();
    let window_label = label.to_owned();
    window.on_window_event(move |event| match event {
        #[cfg(target_os = "windows")]
        WindowEvent::ThemeChanged(_) => {
            let current = target
                .try_state::<super::HostWindows>()
                .and_then(|windows| {
                    windows
                        .0
                        .lock()
                        .unwrap()
                        .get(&window_label)
                        .map(|entry| entry.theme.clone())
                })
                .unwrap_or_default();
            super::windows_caption::apply(&target, super::window_background(&current));
        }
        WindowEvent::Destroyed => {
            if let Some(windows) = target.try_state::<super::HostWindows>() {
                windows.0.lock().unwrap().remove(&window_label);
            }
        }
        _ => {}
    });
    Ok(window)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_window_label_check_excludes_main_window() {
        assert!(is_host_window_label("host-616263"));
        assert!(is_host_window_label("ssh-host-6767776b"));
        assert!(!is_host_window_label("main"));
        assert!(!is_host_window_label("other"));
    }

    #[test]
    fn host_window_theme_validation_accepts_hex_and_rejects_invalid_values() {
        assert_eq!(
            parse_host_window_theme(Some("light".into()), Some("#F5EDD8".into())).unwrap(),
            WindowTheme {
                theme: Some("light".into()),
                background: Some("#f5edd8".into()),
            }
        );
        assert_eq!(
            parse_host_window_theme(Some("system".into()), None).unwrap(),
            WindowTheme {
                theme: None,
                background: None,
            }
        );
        assert!(parse_host_window_theme(Some("neon".into()), None).is_err());
        assert!(parse_host_window_theme(None, Some("red".into())).is_err());
        assert!(parse_host_window_theme(None, Some("#12345".into())).is_err());
    }

    #[test]
    fn host_window_action_validation_only_allows_self_frame_controls() {
        assert_eq!(
            parse_host_window_action("start_dragging").unwrap(),
            HostWindowAction::StartDragging
        );
        assert_eq!(
            parse_host_window_action("minimize").unwrap(),
            HostWindowAction::Minimize
        );
        assert_eq!(
            parse_host_window_action("toggle_maximize").unwrap(),
            HostWindowAction::ToggleMaximize
        );
        assert_eq!(
            parse_host_window_action("close").unwrap(),
            HostWindowAction::Close
        );
        assert_eq!(
            parse_host_window_action("is_maximized").unwrap(),
            HostWindowAction::IsMaximized
        );
        assert_eq!(
            parse_host_window_action("is_fullscreen").unwrap(),
            HostWindowAction::IsFullscreen
        );
        assert_eq!(
            parse_host_window_action("enable_custom_chrome").unwrap(),
            HostWindowAction::EnableCustomChrome
        );
        assert!(parse_host_window_action("open_host").is_err());
        assert!(parse_host_window_action("").is_err());
    }
}
