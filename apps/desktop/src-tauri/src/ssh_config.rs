#[tauri::command]
pub(crate) async fn list_ssh_aliases(window: tauri::WebviewWindow) -> Result<Vec<String>, String> {
    super::require_local_window(&window)?;
    tauri::async_runtime::spawn_blocking(verre_remote::list_local_ssh_aliases)
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}
