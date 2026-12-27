use std::{fs, path::PathBuf, sync::Arc};

use serde::Deserialize;
use tauri::State;
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;

use super::{
    DesktopWorkerError, DesktopWorkerState,
    distribution::{
        CoreUpdateDrainMode, DesktopWorkerCoreInstallResult, DesktopWorkerCoreUpdateCheck,
        OfflinePackageImportRequest, OfflinePackageImportResult,
    },
    storage::WorkerStoragePurgeScope,
    supervisor::DesktopWorkerSupervisor,
};

pub(crate) fn ensure_main_webview_label(label: &str) -> Result<(), DesktopWorkerError> {
    if label == "main" {
        Ok(())
    } else {
        Err(DesktopWorkerError::main_webview_only())
    }
}

fn ensure_main(webview: &tauri::WebviewWindow) -> Result<(), DesktopWorkerError> {
    ensure_main_webview_label(webview.label())
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PickWorkerPathMode {
    #[default]
    Directory,
    File,
}

#[derive(Clone, Debug, Deserialize)]
pub struct PickWorkerPathFilter {
    pub name: String,
    pub extensions: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct PickWorkerPathOptions {
    #[serde(default)]
    pub mode: PickWorkerPathMode,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub default_path: Option<String>,
    #[serde(default)]
    pub filters: Vec<PickWorkerPathFilter>,
}

#[tauri::command]
pub(crate) fn get_desktop_worker_state(
    webview: tauri::WebviewWindow,
    supervisor: State<'_, Arc<DesktopWorkerSupervisor>>,
) -> Result<DesktopWorkerState, DesktopWorkerError> {
    ensure_main(&webview)?;
    Ok(supervisor.state())
}

#[tauri::command]
pub(crate) async fn enable_desktop_worker(
    webview: tauri::WebviewWindow,
    supervisor: State<'_, Arc<DesktopWorkerSupervisor>>,
) -> Result<DesktopWorkerState, DesktopWorkerError> {
    ensure_main(&webview)?;
    supervisor.enable().await
}

#[tauri::command]
pub(crate) async fn disable_desktop_worker(
    webview: tauri::WebviewWindow,
    supervisor: State<'_, Arc<DesktopWorkerSupervisor>>,
) -> Result<DesktopWorkerState, DesktopWorkerError> {
    ensure_main(&webview)?;
    supervisor.disable().await
}

#[tauri::command]
pub(crate) async fn restart_desktop_worker(
    webview: tauri::WebviewWindow,
    supervisor: State<'_, Arc<DesktopWorkerSupervisor>>,
) -> Result<DesktopWorkerState, DesktopWorkerError> {
    ensure_main(&webview)?;
    supervisor.restart().await
}

#[tauri::command]
pub(crate) async fn pick_desktop_worker_path(
    webview: tauri::WebviewWindow,
    app: tauri::AppHandle,
    options: Option<PickWorkerPathOptions>,
) -> Result<Option<String>, DesktopWorkerError> {
    ensure_main(&webview)?;
    let options = options.unwrap_or_default();
    let mut dialog = app.dialog().file();
    if let Some(title) = options.title.as_deref()
        && !title.trim().is_empty()
    {
        dialog = dialog.set_title(title);
    }
    if let Some(default_path) = options.default_path.as_deref()
        && !default_path.trim().is_empty()
    {
        dialog = dialog.set_directory(PathBuf::from(default_path));
    }
    for filter in &options.filters {
        let ext_refs: Vec<&str> = filter.extensions.iter().map(String::as_str).collect();
        dialog = dialog.add_filter(&filter.name, &ext_refs);
    }

    let (tx, rx) = tokio::sync::oneshot::channel();
    match options.mode {
        PickWorkerPathMode::Directory => {
            dialog.pick_folder(move |picked| {
                let _ = tx.send(picked);
            });
        }
        PickWorkerPathMode::File => {
            dialog.pick_file(move |picked| {
                let _ = tx.send(picked);
            });
        }
    }

    let picked = rx.await.map_err(|_| {
        DesktopWorkerError::path_picker_failed("Native path picker dialog was interrupted.")
    })?;
    let Some(file_path) = picked else {
        return Ok(None);
    };
    let path = file_path
        .into_path()
        .map_err(|err| DesktopWorkerError::path_picker_failed(err.to_string()))?;
    Ok(Some(path.to_string_lossy().into_owned()))
}

#[tauri::command]
pub(crate) fn open_desktop_worker_logs(
    webview: tauri::WebviewWindow,
    app: tauri::AppHandle,
    supervisor: State<'_, Arc<DesktopWorkerSupervisor>>,
) -> Result<(), DesktopWorkerError> {
    ensure_main(&webview)?;
    let layout = supervisor.layout();
    let log_file = layout.log_file_path();
    let target = if log_file.is_file() {
        log_file
    } else {
        let logs_dir = layout.logs_dir();
        fs::create_dir_all(&logs_dir).map_err(|err| {
            DesktopWorkerError::logs_unavailable(format!(
                "Failed to prepare worker logs directory {}: {err}",
                logs_dir.display()
            ))
        })?;
        logs_dir
    };

    app.opener()
        .open_path(target.to_string_lossy().into_owned(), None::<String>)
        .map_err(|err| {
            DesktopWorkerError::logs_unavailable(format!(
                "Failed to open worker log path {}: {err}",
                target.display()
            ))
        })
}

#[tauri::command]
pub(crate) async fn check_desktop_worker_core_update(
    webview: tauri::WebviewWindow,
    supervisor: State<'_, Arc<DesktopWorkerSupervisor>>,
) -> Result<DesktopWorkerCoreUpdateCheck, DesktopWorkerError> {
    ensure_main(&webview)?;
    supervisor.check_core_update().await
}

#[tauri::command]
pub(crate) async fn install_desktop_worker_core_update(
    webview: tauri::WebviewWindow,
    supervisor: State<'_, Arc<DesktopWorkerSupervisor>>,
    drain_mode: Option<CoreUpdateDrainMode>,
) -> Result<DesktopWorkerCoreInstallResult, DesktopWorkerError> {
    ensure_main(&webview)?;
    supervisor
        .install_core_update(drain_mode.unwrap_or_default())
        .await
}

#[tauri::command]
pub(crate) async fn import_desktop_worker_offline_package(
    webview: tauri::WebviewWindow,
    supervisor: State<'_, Arc<DesktopWorkerSupervisor>>,
    request: OfflinePackageImportRequest,
) -> Result<OfflinePackageImportResult, DesktopWorkerError> {
    ensure_main(&webview)?;
    supervisor.import_offline_package(request).await
}

#[tauri::command(rename_all = "snake_case")]
pub(crate) async fn migrate_desktop_worker_runtime_root(
    webview: tauri::WebviewWindow,
    supervisor: State<'_, Arc<DesktopWorkerSupervisor>>,
    target_path: String,
) -> Result<DesktopWorkerState, DesktopWorkerError> {
    ensure_main(&webview)?;
    supervisor.migrate_runtime_root(&target_path).await
}

#[tauri::command(rename_all = "snake_case")]
pub(crate) async fn purge_desktop_worker_storage(
    webview: tauri::WebviewWindow,
    supervisor: State<'_, Arc<DesktopWorkerSupervisor>>,
    scopes: Vec<WorkerStoragePurgeScope>,
    force_with_references: Option<bool>,
) -> Result<DesktopWorkerState, DesktopWorkerError> {
    ensure_main(&webview)?;
    supervisor
        .purge_storage(scopes, force_with_references.unwrap_or(false))
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_main_webview_labels_are_rejected() {
        assert!(ensure_main_webview_label("main").is_ok());

        for label in ["secondary", "remote", "popup", "MAIN", ""] {
            let err = ensure_main_webview_label(label)
                .expect_err("non-main webview label must be rejected");
            assert_eq!(err.code, "MAIN_WEBVIEW_ONLY");
        }
    }

    #[test]
    fn desktop_worker_commands_are_never_exposed_on_http_server_routes() {
        let desktop_only_commands = [
            "get_legacy_backup_notice",
            "delete_legacy_backup",
            "export_migration_report",
            "get_desktop_worker_state",
            "enable_desktop_worker",
            "disable_desktop_worker",
            "restart_desktop_worker",
            "pick_desktop_worker_path",
            "open_desktop_worker_logs",
            "check_desktop_worker_core_update",
            "install_desktop_worker_core_update",
            "import_desktop_worker_offline_package",
            "migrate_desktop_worker_runtime_root",
            "purge_desktop_worker_storage",
        ];

        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let server_src = manifest_dir
            .parent()
            .expect("apps dir")
            .join("stravia-server")
            .join("src");
        assert!(
            server_src.is_dir(),
            "expected stravia-server/src at {}",
            server_src.display()
        );

        // 仅允许 desktop_ipc 指引中的独立条目，不能整文件豁免 HTTP 路由检查。
        let catalog = server_src.join("admin_routes/channel_only.rs");
        let content = fs::read_to_string(&catalog).expect("read channel-only catalog");
        let entries: Vec<_> = content
            .split("guide(")
            .filter_map(|guide| {
                let list = guide.trim_start().strip_prefix("\"desktop_ipc\",")?;
                let list = list.trim_start().strip_prefix("&[")?;
                Some(list.split_once(']')?.0)
            })
            .flat_map(|list| list.split(','))
            .map(str::trim)
            .collect();
        for cmd in desktop_only_commands {
            let entry = format!("\"{cmd}\"");
            assert_eq!(
                entries.iter().filter(|item| **item == entry).count(),
                1,
                "expected one desktop_ipc entry for {cmd}"
            );
        }

        let mut stack = vec![server_src];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).expect("read_dir") {
                let path = entry.expect("dir entry").path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let content = fs::read_to_string(&path).expect("read rs file");
                    for cmd in desktop_only_commands {
                        assert_eq!(
                            content.matches(cmd).count(),
                            usize::from(path == catalog),
                            "Unexpected occurrence of Desktop-only command `{cmd}` in {}",
                            path.display()
                        );
                    }
                }
            }
        }
    }
}
