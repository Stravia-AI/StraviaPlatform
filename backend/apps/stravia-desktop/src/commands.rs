use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};
use stravia_admin::GatewayAdminExt;

use chrono::{DateTime, Utc};
use stravia_admin::identity::{AdminAuth, AuthError, SessionTokens};
use stravia_admin::provider_allowance::{
    ProviderAllowanceResetError, ProviderAllowanceResetRequest, ProviderAllowanceResetResult,
};
use stravia_core::Gateway;
use stravia_core::connect_client_apply::{
    ConnectClientApplyError, ConnectClientApplyInput, ConnectClientApplyPlan,
    PlannedConnectClientFile, connect_client_targets, plan_connect_client_apply,
};
use stravia_v1_to_v2::orchestrator::{self, BackupNotice};
use tauri::{Manager, State};

use crate::desktop_gateway_runtime::{
    DesktopGatewayRuntime, DesktopPortState, DesktopPreferenceStore, PortOperationError,
    lan_ipv4_addresses,
};

pub(crate) struct NativeAdminSession {
    auth: AdminAuth,
    tokens: tokio::sync::Mutex<Option<SessionTokens>>,
}

#[derive(serde::Serialize)]
pub struct NativeAdminAccess {
    access_token: String,
}

impl NativeAdminSession {
    pub(crate) async fn initialize(auth: AdminAuth) -> Result<Self, AuthError> {
        auth.ensure_native_admin().await?;
        let tokens = auth.login_native().await?;
        Ok(Self {
            auth,
            tokens: tokio::sync::Mutex::new(Some(tokens)),
        })
    }

    async fn get(&self) -> Result<NativeAdminAccess, AuthError> {
        let mut current = self.tokens.lock().await;
        // 初始化始终建立会话；空值只表示退出已经开始，不能再授予新会话。
        if current.is_none() {
            return Err(AuthError::Unauthorized);
        }
        let now = unix_timestamp();
        if let Some(tokens) = current.as_ref()
            && tokens.session_expires_at > now
            && tokens.access_expires_at > now
        {
            match self.auth.authenticate(&tokens.access_token).await {
                Ok(_) => {
                    return Ok(NativeAdminAccess {
                        access_token: tokens.access_token.clone(),
                    });
                }
                Err(AuthError::Unauthorized) => {}
                Err(error) => return Err(error),
            }
        }

        let refreshed = if let Some(tokens) = current.as_ref()
            && tokens.session_expires_at > now
        {
            match self.auth.refresh(&tokens.refresh_token).await {
                Ok(tokens) => tokens,
                Err(AuthError::Unauthorized) => self.auth.login_native().await?,
                Err(error) => return Err(error),
            }
        } else {
            self.auth.login_native().await?
        };
        let response = NativeAdminAccess {
            access_token: refreshed.access_token.clone(),
        };
        *current = Some(refreshed);
        Ok(response)
    }

    /// 刷新原生会话并解析当前用户，不将桌面凭据交给 CLI。
    pub(crate) async fn principal(
        &self,
    ) -> Result<stravia_admin::identity::AdminPrincipal, AuthError> {
        let access = self.get().await?;
        self.auth
            .authenticate(&access.access_token)
            .await
            .map(stravia_admin::identity::AdminPrincipal::from_single_admin_session)
    }

    #[cfg(feature = "desktop-e2e")]
    pub(crate) async fn test_access(&self) -> Result<NativeAdminAccess, AuthError> {
        self.get().await
    }

    pub(crate) async fn revoke(&self) -> Result<(), AuthError> {
        let mut current = self.tokens.lock().await;
        if let Some(tokens) = current.as_ref() {
            self.auth.logout(&tokens.session_id).await?;
            *current = None;
        }
        Ok(())
    }
}

fn unix_timestamp() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs() as i64)
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LegacyBackupNotice {
    backup_file: &'static str,
    size_bytes: u64,
    verified_at: DateTime<Utc>,
}

fn refresh_backup(
    root: &Path,
    managed: &BackupNotice,
    verified_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<LegacyBackupNotice>> {
    let Some(current) = orchestrator::backup_retention_notice(root, verified_at, now)? else {
        return Ok(None);
    };
    anyhow::ensure!(
        current.backup_file == managed.backup_file && current.size_bytes == managed.size_bytes,
        "Backup changed"
    );
    Ok(Some(LegacyBackupNotice {
        backup_file: current.backup_file,
        size_bytes: current.size_bytes,
        verified_at,
    }))
}

// 启动时注册的 BackupNotice 不可变；用删除标记让它失效，避免 unmanage 产生悬空引用。
struct BackupDeleted;

fn upgrade_command_error(operation: &'static str, error: anyhow::Error) -> String {
    // 不记录错误链（可能包含数据路径或业务内容），只记录错误类别和本模块的静态校验原因。
    let io_kind = error
        .downcast_ref::<std::io::Error>()
        .map(std::io::Error::kind)
        .or_else(
            || match error.downcast_ref::<stravia_v1_to_v2::MigrationError>() {
                Some(stravia_v1_to_v2::MigrationError::Io(kind)) => Some(*kind),
                _ => None,
            },
        );
    let json_kind = error
        .downcast_ref::<serde_json::Error>()
        .map(serde_json::Error::classify);
    let validation = match error.downcast_ref::<&'static str>().copied() {
        Some("Backup changed") => "backup_changed",
        Some("Invalid report name") => "invalid_name",
        Some("Invalid data directory") => "invalid_directory",
        Some("Invalid report file") => "invalid_file",
        Some("Report too large") => "size_limit",
        Some("Invalid report") => "invalid_format",
        _ => "other",
    };
    tracing::warn!(
        operation,
        ?io_kind,
        ?json_kind,
        ?validation,
        "Desktop upgrade command failed"
    );
    operation.into()
}

fn backup_available(label: &str, deleted: bool) -> Result<bool, String> {
    if label != "main" {
        return Err("Main window required".into());
    }
    Ok(!deleted)
}

#[tauri::command]
pub(crate) fn get_legacy_backup_notice(
    webview: tauri::WebviewWindow,
    root: State<'_, PathBuf>,
) -> Result<Option<LegacyBackupNotice>, String> {
    if !backup_available(
        webview.label(),
        webview.try_state::<BackupDeleted>().is_some(),
    )? {
        return Ok(None);
    }
    let Some(managed) = webview.try_state::<BackupNotice>() else {
        return Ok(None);
    };
    let verified_at = webview
        .try_state::<Arc<crate::pg_sidecar::PgSidecarSupervisor>>()
        .ok_or("Database unavailable")?
        .completed_at()
        .map_err(|error| upgrade_command_error("Cannot check upgrade date", error))?
        .ok_or("Upgrade date unavailable")?;
    refresh_backup(&root, &managed, verified_at, Utc::now())
        .map_err(|error| upgrade_command_error("Cannot check backup", error))
}

fn delete_backup(
    root: &Path,
    notice: Option<LegacyBackupNotice>,
    confirmed: bool,
) -> Result<(), String> {
    if !confirmed {
        return Err("Confirmation required".into());
    }
    let notice = notice.ok_or("No eligible backup")?;
    orchestrator::delete_backup_confirmed(root, notice.backup_file)
        .map_err(|error| upgrade_command_error("Cannot remove backup", error.into()))
}

#[tauri::command]
pub(crate) fn delete_legacy_backup(
    webview: tauri::WebviewWindow,
    root: State<'_, PathBuf>,
    confirmed: bool,
) -> Result<(), String> {
    let notice = get_legacy_backup_notice(webview.clone(), root.clone())?;
    delete_backup(&root, notice, confirmed)?;
    webview.manage(BackupDeleted);
    Ok(())
}

const REPORT_LIMIT: u64 = 256 * 1024;

#[cfg(unix)]
fn open_report(dir: &Path, name: &str) -> std::io::Result<fs::File> {
    use std::os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::OpenOptionsExt,
    };
    let directory = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(dir)?;
    let name = std::ffi::CString::new(name)?;
    // SAFETY: 目录句柄和单一文件名在调用期间有效；不跟随链接，也不在管道上阻塞。
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: openat 成功返回的新描述符仅交给 File 一次。
    Ok(unsafe { fs::File::from_raw_fd(fd) })
}

#[cfg(windows)]
fn open_report(dir: &Path, name: &str) -> std::io::Result<fs::File> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_READ,
    };
    // 持有不可重命名的目录句柄，拒绝目录联接与文件重解析点。
    let open = |path: &Path| -> std::io::Result<fs::File> {
        let file = fs::File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        Ok(file)
    };
    let open_directory = |path: &Path| -> std::io::Result<fs::File> {
        let handle = open(path)?;
        if !handle.metadata()?.is_dir() {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        Ok(handle)
    };
    let _root = open_directory(dir.parent().ok_or(std::io::ErrorKind::InvalidInput)?)?;
    let _directory = open_directory(dir)?;
    open(&dir.join(name))
}

fn read_report(root: &Path, name: &str, code: &str) -> anyhow::Result<String> {
    use std::io::Read;
    let failure = crate::legacy_upgrade::UpgradeFailure {
        code: "",
        details: String::new(),
        report_path: Some(name.into()),
    };
    anyhow::ensure!(
        failure.report_name() == Some(name) && !name.contains(['/', '\\']) && !name.contains(".."),
        "Invalid report name"
    );
    anyhow::ensure!(root.symlink_metadata()?.is_dir(), "Invalid data directory");
    let dir = stravia_core::data_paths::DataPaths::new(root).diagnostics();
    let file = open_report(&dir, name)?;
    let metadata = file.metadata()?;
    anyhow::ensure!(metadata.is_file(), "Invalid report file");
    anyhow::ensure!(metadata.len() <= REPORT_LIMIT, "Report too large");
    let mut bytes = Vec::new();
    file.take(REPORT_LIMIT + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() as u64 <= REPORT_LIMIT, "Report too large");
    let raw: serde_json::Value = serde_json::from_slice(&bytes)?;
    anyhow::ensure!(
        raw["ok"] == false && raw["error"].is_string(),
        "Invalid report"
    );
    // 即使磁盘上的报告被替换，也不透传错误原文、路径或业务数据。
    let mut report = serde_json::json!({"ok": false, "error": code});
    if raw["phase"] == "preflight" {
        report["phase"] = raw["phase"].clone();
    }
    if matches!(
        raw["table"].as_str(),
        Some("target_attempt_observations" | "provider_cost_plans" | "provider_model_fingerprints")
    ) {
        report["table"] = raw["table"].clone();
    }
    if raw["invalid_rows"].is_u64() {
        report["invalid_rows"] = raw["invalid_rows"].clone();
    }
    for key in [
        "backend_kind",
        "image_count",
        "input_characters",
        "audio_duration_ms",
        "backend_identity_contract",
    ] {
        if raw["violations"][key].is_u64() {
            report["violations"][key] = raw["violations"][key].clone();
        }
    }
    Ok(serde_json::to_string_pretty(&report)?)
}

fn report_available(
    label: &str,
    stage: crate::startup::StartupStage,
    status: crate::startup::StartupStatus,
) -> bool {
    label == "main"
        && stage == crate::startup::StartupStage::DatabaseUpgrade
        && status == crate::startup::StartupStatus::Failed
}

#[tauri::command]
pub(crate) fn export_migration_report(
    webview: tauri::WebviewWindow,
    root: State<'_, PathBuf>,
    startup: State<'_, Arc<crate::startup::StartupController>>,
) -> Result<String, String> {
    let snapshot = startup.snapshot();
    if !report_available(webview.label(), snapshot.stage, snapshot.status) {
        return Err("Upgrade failure required".into());
    }
    let error = snapshot.error.ok_or("No upgrade failure")?;
    let path = error.report_path.ok_or("No report")?;
    let name = Path::new(&path)
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("Invalid report name")?;
    read_report(&root, name, &error.code)
        .map_err(|error| upgrade_command_error("Cannot export upgrade report", error))
}

#[tauri::command]
pub async fn get_admin_session(
    webview: tauri::WebviewWindow,
    session: State<'_, NativeAdminSession>,
) -> Result<NativeAdminAccess, String> {
    if webview.label() != "main" {
        return Err("native admin sessions are available only to the main WebView".to_string());
    }
    session
        .get()
        .await
        .map_err(|_| "failed to establish the native admin session".to_string())
}

#[tauri::command]
pub async fn reset_provider_allowance(
    webview: tauri::WebviewWindow,
    gateway: State<'_, Gateway>,
    session: State<'_, NativeAdminSession>,
    provider_id: String,
    request: ProviderAllowanceResetRequest,
) -> Result<ProviderAllowanceResetResult, String> {
    if webview.label() != "main" {
        return Err("provider allowance resets are available only to the main WebView".to_string());
    }
    session
        .get()
        .await
        .map_err(|_| "failed to establish the native admin session".to_string())?;
    gateway
        .admin()
        .reset_provider_allowance(&provider_id, request)
        .await
        .map_err(|error| {
            if matches!(
                error.downcast_ref::<ProviderAllowanceResetError>(),
                Some(ProviderAllowanceResetError::UnknownRequest)
            ) {
                return serde_json::json!({
                    "code": "PROVIDER_ALLOWANCE_RESET_UNKNOWN_REQUEST",
                    "error": "This process cannot confirm the previous reset outcome. Review upstream Usage before taking further action.",
                })
                .to_string();
            }
            tracing::error!(provider_id, %error, "Failed to reset provider allowance");
            "failed to reset provider allowance".to_string()
        })
}

#[tauri::command]
pub fn get_server_port(runtime: State<'_, Arc<DesktopGatewayRuntime>>) -> u16 {
    runtime.current_port()
}

#[tauri::command]
pub async fn get_desktop_port_state(
    runtime: State<'_, Arc<DesktopGatewayRuntime>>,
) -> Result<DesktopPortState, String> {
    Ok(runtime.snapshot().await)
}

#[tauri::command]
pub async fn set_desktop_fixed_port(
    port: u32,
    runtime: State<'_, Arc<DesktopGatewayRuntime>>,
) -> Result<DesktopPortState, PortOperationError> {
    runtime.configure_fixed_port(port).await
}

#[tauri::command]
pub async fn recheck_desktop_fixed_port(
    runtime: State<'_, Arc<DesktopGatewayRuntime>>,
) -> Result<DesktopPortState, PortOperationError> {
    runtime.recheck_fixed_port().await
}

#[tauri::command]
pub async fn set_desktop_external_access(
    enabled: bool,
    runtime: State<'_, Arc<DesktopGatewayRuntime>>,
) -> Result<DesktopPortState, PortOperationError> {
    runtime.set_external_access(enabled).await
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopClientSettings {
    pub launch_at_login: bool,
    pub silent_start: bool,
    pub lan_addresses: Vec<String>,
}

fn autostart_manager(
    app: &tauri::AppHandle,
) -> Result<State<'_, tauri_plugin_autostart::AutoLaunchManager>, String> {
    app.try_state::<tauri_plugin_autostart::AutoLaunchManager>()
        .ok_or_else(|| "autostart is unavailable".to_string())
}

fn client_settings(
    app: &tauri::AppHandle,
    store: &Arc<dyn DesktopPreferenceStore>,
) -> Result<DesktopClientSettings, String> {
    let launch_at_login = autostart_manager(app)?
        .is_enabled()
        .map_err(|error| error.to_string())?;
    let silent_start = store.load()?.silent_start;
    Ok(DesktopClientSettings {
        launch_at_login,
        silent_start,
        lan_addresses: lan_ipv4_addresses(),
    })
}

#[tauri::command]
pub fn get_desktop_client_settings(
    app: tauri::AppHandle,
    store: State<'_, Arc<dyn DesktopPreferenceStore>>,
) -> Result<DesktopClientSettings, String> {
    client_settings(&app, &store)
}

#[tauri::command]
pub fn set_desktop_launch_at_login(
    enabled: bool,
    app: tauri::AppHandle,
    store: State<'_, Arc<dyn DesktopPreferenceStore>>,
) -> Result<DesktopClientSettings, String> {
    let autostart = autostart_manager(&app)?;
    let result = if enabled {
        autostart.enable()
    } else {
        autostart.disable()
    };
    result.map_err(|error| error.to_string())?;
    client_settings(&app, &store)
}

#[tauri::command]
pub fn set_desktop_silent_start(
    enabled: bool,
    app: tauri::AppHandle,
    store: State<'_, Arc<dyn DesktopPreferenceStore>>,
) -> Result<DesktopClientSettings, String> {
    store.save_silent_start(enabled)?;
    client_settings(&app, &store)
}

/// 仅更新已安装扩展时，由原生会话在本机核对原配置的密钥，不向 WebView 交付明文。
#[derive(serde::Deserialize)]
#[serde(untagged)]
pub enum DesktopConnectRequest {
    Upgrade {
        tool: stravia_core::connect_client_apply::ConnectClientId,
        host: String,
        #[serde(rename = "projectId")]
        project_id: String,
        #[serde(rename = "apiKeyId")]
        api_key_id: String,
    },
    Install(ConnectClientApplyInput),
}

async fn desktop_connect(
    gateway: &Gateway,
    session: &NativeAdminSession,
    request: DesktopConnectRequest,
    apply: bool,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    let admin = gateway.admin();
    let mut input = match request {
        DesktopConnectRequest::Install(input) => input,
        DesktopConnectRequest::Upgrade {
            tool,
            host,
            project_id,
            api_key_id,
        } => {
            let invalid = || ConnectClientApplyError {
                code: "invalid_input",
                message: "Check the selected project and API key.".into(),
                path: None,
            };
            let principal = session.principal().await.map_err(|_| invalid())?;
            let api_key = admin
                .reveal_api_key(
                    &principal,
                    &stravia_admin::identity::SingleAdminAuthorizer,
                    &api_key_id,
                    Some(&project_id),
                )
                .await
                .map_err(|_| invalid())?;
            let input = ConnectClientApplyInput {
                tool,
                host,
                api_key,
                models: Vec::new(),
                transparent_image_input_enabled: false,
                mappings: None,
                omp: None,
            };
            if !input.uses_extension() {
                return Err(invalid());
            }
            input
        }
    };
    // 仍需执行原有失效校验以及已安装配置的 host/key 一致性检查。
    let upgrade = input.uses_extension() && input.omp.is_none();
    admin.prepare_connect_client(&mut input, true).await?;
    let mut plan = run_connect_client(&input, &std::env::vars().collect(), apply)?;
    if upgrade {
        plan.downloads.clear();
    }
    Ok(plan)
}

/// Preview user-level changes after checking all existing targets, without writing files.
#[tauri::command]
pub async fn plan_connect_client(
    gateway: State<'_, Gateway>,
    session: State<'_, NativeAdminSession>,
    input: DesktopConnectRequest,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    desktop_connect(&gateway, &session, input, false).await
}

/// Replan on confirmation, stage all files and restore committed changes on failure.
/// A rollback error lists every target requiring manual recovery.
#[tauri::command]
pub async fn apply_connect_client(
    gateway: State<'_, Gateway>,
    session: State<'_, NativeAdminSession>,
    input: DesktopConnectRequest,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    desktop_connect(&gateway, &session, input, true).await
}

fn run_connect_client(
    input: &ConnectClientApplyInput,
    environment: &BTreeMap<String, String>,
    apply: bool,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    // Tauri runs asynchronous commands concurrently. Never interleave two local installs.
    static INSTALL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = INSTALL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut existing = BTreeMap::new();
    for (root, path) in connect_client_targets(input, environment)? {
        validate_global_target(&root, &path)?;
        match fs::read(&path) {
            Ok(bytes) => {
                existing.insert(path, bytes);
            }
            Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => {}
            Err(cause) => {
                return Err(io_error(
                    "read_error",
                    format!("Failed to read Connect Client Global Config: {cause}"),
                    &path,
                ));
            }
        }
    }
    let plan = plan_connect_client_apply(input, environment, &existing)?;
    if apply {
        let staged = stage_files(&plan.files, &existing)?;
        commit_files(staged, input.uses_extension())?;
    }
    Ok(plan)
}

fn validate_global_target(root: &Path, target: &Path) -> Result<(), ConnectClientApplyError> {
    if !root.is_absolute()
        || !target.starts_with(root)
        || target == root
        || target
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err(io_error(
            "path_escape",
            "Connect Client Apply target escapes the resolved global directory",
            target,
        ));
    }
    // Check each component from the root down, including dangling links and parents of
    // missing files. Canonicalizing only the leaf cannot protect a first install.
    let mut path = root.to_path_buf();
    let mut components = target
        .strip_prefix(root)
        .expect("validated target prefix")
        .iter();
    loop {
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => break,
            Err(cause) => return Err(io_error("path_error", cause.to_string(), &path)),
        };
        #[cfg(windows)]
        let redirected = {
            use std::os::windows::fs::MetadataExt;
            // FILE_ATTRIBUTE_REPARSE_POINT also covers junctions.
            meta.file_attributes() & 0x400 != 0
        };
        #[cfg(not(windows))]
        let redirected = meta.is_symlink();
        if redirected || (path == target && !meta.is_file()) || (path != target && !meta.is_dir()) {
            return Err(io_error(
                "path_escape",
                "Connect Client Apply refuses symbolic links and unexpected file types",
                &path,
            ));
        }
        let Some(next) = components.next() else {
            break;
        };
        path.push(next);
    }
    Ok(())
}

fn stage_bytes(target: &Path, prefix: &str, bytes: &[u8]) -> std::io::Result<tempfile::TempPath> {
    let parent = target.parent().expect("validated target has a parent");
    // Unlike renaming or copying the original, this never inherits a permissive file mode.
    let mut temporary = tempfile::Builder::new()
        .prefix(prefix)
        .tempfile_in(parent)?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    Ok(temporary.into_temp_path())
}

struct StagedConnectClientFile<'a> {
    file: &'a PlannedConnectClientFile,
    original: Option<&'a Vec<u8>>,
    temporary: Option<tempfile::TempPath>,
    backup: Option<tempfile::TempPath>,
}

fn stage_files<'a>(
    files: &'a [PlannedConnectClientFile],
    existing: &'a BTreeMap<PathBuf, Vec<u8>>,
) -> Result<Vec<StagedConnectClientFile<'a>>, ConnectClientApplyError> {
    let mut staged = Vec::with_capacity(files.len());
    for file in files {
        let target = Path::new(&file.path);
        let root = Path::new(&file.root);
        validate_global_target(root, target)?;
        let original = existing.get(target);
        if original == Some(&file.bytes) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let meta = fs::metadata(target)
                    .map_err(|e| io_error("path_error", e.to_string(), target))?;
                if meta.permissions().mode() & 0o077 == 0 {
                    continue;
                }
            }
            #[cfg(not(unix))]
            continue;
        }
        let parent = target.parent().expect("validated target has a parent");
        let write_error =
            |cause: std::io::Error| io_error("write_error", cause.to_string(), target);
        fs::create_dir_all(parent).map_err(write_error)?;
        validate_global_target(root, target)?;
        let temporary = stage_bytes(target, ".stravia-stage-", &file.bytes).map_err(write_error)?;
        let backup = original
            .map(|bytes| {
                let name = target
                    .file_name()
                    .expect("validated file name")
                    .to_string_lossy();
                stage_bytes(target, &format!(".stravia-backup-{name}-"), bytes)
            })
            .transpose()
            .map_err(write_error)?;
        staged.push(StagedConnectClientFile {
            file,
            original,
            temporary: Some(temporary),
            backup,
        });
    }
    Ok(staged)
}

fn check_snapshot(
    file: &PlannedConnectClientFile,
    expected: &[u8],
) -> Result<(), ConnectClientApplyError> {
    let path = Path::new(&file.path);
    let bytes = fs::read(path).map_err(|e| io_error("read_error", e.to_string(), path))?;
    if bytes != expected {
        return Err(io_error(
            "merge_error",
            "File changed during Connect Client Apply",
            path,
        ));
    }
    Ok(())
}

impl StagedConnectClientFile<'_> {
    fn commit(&mut self) -> Result<(), ConnectClientApplyError> {
        let path = Path::new(&self.file.path);
        validate_global_target(Path::new(&self.file.root), path)?;
        let staged = self.temporary.take().expect("commit once");
        if let Some(original) = self.original {
            check_snapshot(self.file, original)?;
            staged.persist(path)
        } else {
            staged.persist_noclobber(path)
        }
        .map_err(|cause| io_error("write_error", cause.error.to_string(), path))
    }

    fn restore(&mut self) -> Result<(), ConnectClientApplyError> {
        let path = Path::new(&self.file.path);
        validate_global_target(Path::new(&self.file.root), path)?;
        check_snapshot(self.file, &self.file.bytes)?;
        if let Some(mut backup) = self.backup.take() {
            backup.disable_cleanup(true);
            backup
                .persist(path)
                .map_err(|cause| io_error("rollback_error", cause.error.to_string(), path))
        } else {
            fs::remove_file(path)
                .map_err(|cause| io_error("rollback_error", cause.to_string(), path))
        }
    }
}

fn commit_files(
    mut files: Vec<StagedConnectClientFile<'_>>,
    keep_backups: bool,
) -> Result<(), ConnectClientApplyError> {
    for index in 0..files.len() {
        if let Err(cause) = files[index].commit() {
            let mut failures = Vec::new();
            for committed in files[..index].iter_mut().rev() {
                if committed.restore().is_err() {
                    if let Some(backup) = &mut committed.backup {
                        backup.disable_cleanup(true);
                    }
                    failures.push(committed.file.path.as_str());
                }
            }
            if !failures.is_empty() {
                let paths = failures.join(", ");
                return Err(ConnectClientApplyError {
                    code: "rollback_error",
                    message: format!("Apply failed; could not restore: {paths}"),
                    path: Some(paths),
                });
            }
            return Err(cause);
        }
    }
    if keep_backups {
        for backup in files.iter_mut().filter_map(|file| file.backup.as_mut()) {
            backup.disable_cleanup(true);
        }
    }
    Ok(())
}

fn io_error(
    code: &'static str,
    message: impl Into<String>,
    path: &Path,
) -> ConnectClientApplyError {
    ConnectClientApplyError {
        code,
        message: message.into(),
        path: Some(path.display().to_string()),
    }
}

#[tauri::command]
pub async fn set_desktop_locale(
    locale: String,
    app: tauri::AppHandle,
    gateway: State<'_, Gateway>,
) -> Result<(), String> {
    if !matches!(locale.as_str(), "en-US" | "zh-CN") {
        return Err(format!("unsupported interface language: {locale}"));
    }
    if let Some(tray) = app.try_state::<crate::DesktopTray>() {
        tray.set_locale(&locale)
            .map_err(|error| error.to_string())?;
    }
    gateway
        .storage
        .settings()
        .set("ui_locale", &locale)
        .await
        .map_err(|_| "failed to persist the interface language".to_string())
}

#[cfg(test)]
mod upgrade_tests {
    use super::*;
    use chrono::TimeDelta;

    const REPORT: &str =
        "migration-v2-report-20261227T123456123456789Z-9ef2188c-f68e-4377-b672-5cf254c6f000.json";

    #[test]
    fn upgrade_close_without_a_js_receipt_never_traps_the_window() {
        use crate::startup::{
            StartupStage::{DatabaseUpgrade, Gateway},
            StartupStatus::{Failed, Starting},
        };
        use std::sync::atomic::{AtomicBool, Ordering};
        let pending = AtomicBool::new(false);
        let close = |label, stage, status, stopping| {
            crate::begin_upgrade_close(label, stage, status, stopping, &pending)
        };
        assert!(!close("secondary", DatabaseUpgrade, Starting, false));
        assert!(!close("main", Gateway, Starting, false));
        assert!(!close("main", DatabaseUpgrade, Failed, false));
        assert!(!close("main", DatabaseUpgrade, Starting, true));
        assert!(close("main", DatabaseUpgrade, Starting, false));
        // 正常渲染确认框后允许再次询问；未挂载、监听失败或白屏都不会发回执。
        pending.store(false, Ordering::Release);
        assert!(close("main", DatabaseUpgrade, Starting, false));
        assert!(!close("main", DatabaseUpgrade, Starting, false));
    }

    #[test]
    fn upgrade_commands_require_main_window_and_matching_state() {
        use crate::startup::{
            StartupStage::{DatabaseUpgrade, Gateway},
            StartupStatus::{Failed, Starting},
        };
        assert!(backup_available("main", false).expect("main"));
        assert!(!backup_available("main", true).expect("deleted"));
        assert_eq!(
            backup_available("other", false).unwrap_err(),
            "Main window required"
        );
        assert!(report_available("main", DatabaseUpgrade, Failed));
        assert!(!report_available("other", DatabaseUpgrade, Failed));
        assert!(!report_available("main", Gateway, Failed));
        assert!(!report_available("main", DatabaseUpgrade, Starting));
    }

    #[test]
    fn backup_requires_retention_and_confirmation() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let backup = root.join("stravia.db.v1.bak");
        fs::write(&backup, b"original")?;
        fs::create_dir(root.join("pg-data"))?;
        let other = root.join("pg-data/keep");
        fs::write(&other, b"keep")?;
        let now = Utc::now();
        let verified = now - TimeDelta::days(15);
        let managed =
            orchestrator::backup_retention_notice(root, verified, now)?.expect("eligible backup");
        let notice = |days| refresh_backup(root, &managed, now - TimeDelta::days(days), now);
        assert!(notice(13)?.is_none());
        assert_eq!(
            delete_backup(root, notice(13)?, true).unwrap_err(),
            "No eligible backup"
        );
        let current = notice(14)?.expect("eligible at 14 days");
        assert_eq!(current.backup_file, "stravia.db.v1.bak");
        assert_eq!(current.size_bytes, 8);
        assert_eq!(notice(15)?.expect("still retained").verified_at, verified);
        assert_eq!(
            delete_backup(root, notice(15)?, false).unwrap_err(),
            "Confirmation required"
        );
        assert_eq!(fs::read(&backup)?, b"original");
        delete_backup(root, notice(15)?, true).expect("confirmed deletion");
        assert!(notice(15)?.is_none());
        assert_eq!(fs::read(other)?, b"keep");
        Ok(())
    }

    #[test]
    fn report_is_bounded_and_redacted() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let dir = root.join("diagnostics");
        fs::create_dir(&dir)?;
        let report = dir.join(REPORT);
        fs::write(&report, br#"{"ok":false,"error":"private","phase":"preflight","table":"target_attempt_observations","invalid_rows":3,"violations":{"backend_kind":2,"private":1},"extra":"private"}"#)?;
        let read = |name: &str| read_report(root, name, "dirty_data");
        let data: serde_json::Value = serde_json::from_str(&read(REPORT)?)?;
        assert_eq!(
            data,
            serde_json::json!({"ok":false,"error":"dirty_data","phase":"preflight","table":"target_attempt_observations","invalid_rows":3,"violations":{"backend_kind":2}})
        );
        for name in [
            format!("{REPORT}\0"),
            format!("../{REPORT}"),
            format!("other/{REPORT}"),
            format!("..\\{REPORT}"),
            format!("/{REPORT}"),
            "migration-v2-report-..json".into(),
            "other.json".into(),
        ] {
            assert_eq!(read(&name).unwrap_err().to_string(), "Invalid report name");
        }
        fs::remove_file(&report)?;
        fs::create_dir(&report)?;
        assert_eq!(read(REPORT).unwrap_err().to_string(), "Invalid report file");
        fs::remove_dir(&report)?;
        fs::File::create(report)?.set_len(REPORT_LIMIT + 1)?;
        assert_eq!(read(REPORT).unwrap_err().to_string(), "Report too large");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn links_cannot_redirect_reports_or_deletion() -> anyhow::Result<()> {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let outside = tempfile::tempdir()?;
        let target = outside.path().join(REPORT);
        fs::write(&target, br#"{"ok":false,"error":"io"}"#)?;
        let dir = root.join("diagnostics");
        symlink(outside.path(), &dir)?;
        read_report(root, REPORT, "io").expect_err("linked directory");
        fs::remove_file(&dir)?;
        fs::create_dir(&dir)?;
        symlink(&target, dir.join(REPORT))?;
        read_report(root, REPORT, "io").expect_err("linked file");
        let backup = root.join("stravia.db.v1.bak");
        fs::write(&backup, b"backup")?;
        let now = Utc::now();
        let at = now - TimeDelta::days(15);
        let managed = orchestrator::backup_retention_notice(root, at, now)?.expect("backup");
        let notice = refresh_backup(root, &managed, at, now)?;
        fs::remove_file(&backup)?;
        symlink(&target, &backup)?;
        assert_eq!(
            delete_backup(root, notice, true).unwrap_err(),
            "Cannot remove backup"
        );
        assert!(target.exists() && backup.is_symlink());
        Ok(())
    }
}

#[cfg(test)]
mod connect_client_tests {
    use super::*;

    fn install(
        home: &Path,
        apply: bool,
    ) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
        let env = BTreeMap::from([(
            if cfg!(windows) { "USERPROFILE" } else { "HOME" }.to_owned(),
            home.display().to_string(),
        )]);
        let input = serde_json::from_value(serde_json::json!({
            "tool": "omp", "host": "http://localhost:7331", "apiKey": "synthetic-test-key",
            "models": [{
                "modelId": "chat", "displayName": "Chat", "supportsImageInput": true,
                "supportedThinkingLevels": ["medium"], "defaultThinkingLevel": "medium",
                "contextWindow": 200000, "supportsRemoteCompaction": true
            }],
            "omp": {"webSearch": true, "compactionModel": "chat"}
        }))
        .unwrap();
        run_connect_client(&input, &env, apply)
    }

    #[test]
    fn desktop_migrates_once_and_keeps_a_private_restorable_backup() {
        let home = tempfile::tempdir().unwrap();
        let agent = home.path().join(".omp/agent");
        fs::create_dir_all(&agent).unwrap();
        let legacy = agent.join("models.yml");
        let original = br#"providers:
  other:
    name: Other
  stravia:
    baseUrl: http://localhost:7331/v1
    apiKey: synthetic-test-key
    api: openai-responses
    authHeader: true
    compat: {supportsStrictMode: true, statefulResponses: true}
    models:
      - id: chat
        name: Chat
        reasoning: true
        thinking: {mode: effort, efforts: [medium], defaultLevel: medium}
        input: [text, image]
        imageCountBudget: 20
        preferWebsockets: true
        contextWindow: 200000
        remoteCompaction: {enabled: true, v2StreamingEnabled: true}
modelRoles:
  default: other/current
"#;
        fs::write(&legacy, original).unwrap();
        let preview = install(home.path(), false).unwrap();
        assert!(preview.paths.contains(&legacy.display().to_string()));
        assert!(!preview.preview.contains("synthetic-test-key"));
        assert_eq!(fs::read_dir(&agent).unwrap().count(), 1);
        assert_eq!(fs::read(&legacy).unwrap(), original.as_slice());
        let applied = install(home.path(), true).unwrap();
        assert_eq!(applied.downloads.len(), 2);
        for download in &applied.downloads {
            let path = home.path().join(download.path.strip_prefix("~/").unwrap());
            assert_eq!(fs::read(&path).unwrap(), download.content.as_bytes());
        }
        let migrated = fs::read_to_string(&legacy).unwrap();
        assert!(migrated.contains("Other"));
        assert!(migrated.contains("other/current"));
        assert!(!migrated.contains("stravia"));
        assert!(!migrated.contains("synthetic-test-key"));
        let reapplied = install(home.path(), true).unwrap();
        assert_eq!(reapplied.downloads, applied.downloads);
        assert!(!reapplied.paths.contains(&legacy.display().to_string()));
        let backups = fs::read_dir(&agent)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".stravia-backup-")
            })
            .collect::<Vec<_>>();
        assert_eq!(backups.len(), 1);
        assert_eq!(fs::read(&backups[0]).unwrap(), original.as_slice());
        #[cfg(unix)]
        for path in [&backups[0], &agent.join("stravia.json"), &legacy] {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o077, 0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn desktop_refuses_redirected_omp_directories_and_symlink_files_before_writing() {
        use std::os::unix::fs::symlink;
        for suffix in [
            ".omp",
            ".omp/agent",
            ".omp/agent/extensions",
            ".omp/agent/models.yml",
            ".omp/agent/stravia.json",
            ".omp/agent/extensions/stravia.js",
        ] {
            let home = tempfile::tempdir().unwrap();
            let external = tempfile::tempdir().unwrap();
            let link = home.path().join(suffix);
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            symlink(external.path(), &link).unwrap();
            let error = install(home.path(), true).unwrap_err();
            assert_eq!(error.code, "path_escape");
            assert_eq!(fs::read_dir(external.path()).unwrap().count(), 0);
            assert!(link.is_symlink());
            assert!(!home.path().join(".omp/agent/stravia.json").is_file());
            assert!(
                !home
                    .path()
                    .join(".omp/agent/extensions/stravia.js")
                    .is_file()
            );
        }
    }

    #[test]
    fn failed_install_restores_originals_and_reports_any_missing_recovery_files() {
        for missing_backup in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let root = home.path();
            let original = root.join("original");
            let new_file = root.join("new");
            let last = root.join("last");
            fs::write(&original, b"private-key").unwrap();
            let snapshot = BTreeMap::from([(original.clone(), b"private-key".to_vec())]);
            let files = [&original, &new_file, &last].map(|path| PlannedConnectClientFile {
                root: root.display().to_string(),
                path: path.display().to_string(),
                bytes: b"replacement".to_vec(),
            });
            let staged = stage_files(&files, &snapshot).unwrap();
            // Another writer claims the last destination after staging. No clobber on install or rollback.
            fs::write(&last, b"unrelated").unwrap();
            if missing_backup {
                fs::remove_file(staged[0].backup.as_ref().unwrap()).unwrap();
            }
            let error = commit_files(staged, false).unwrap_err();
            assert_eq!(fs::read(last).unwrap(), b"unrelated");
            assert!(!new_file.exists());
            assert!(!error.message.contains("private-key"));
            if missing_backup {
                assert_eq!(error.code, "rollback_error");
                assert!(error.message.contains(&original.display().to_string()));
            } else {
                assert_eq!(fs::read(original).unwrap(), b"private-key");
                assert_eq!(error.code, "write_error");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use stravia_admin::identity::AdminAuth;
    use stravia_core::{Gateway, config::GatewayConfig};
    use stravia_server::{AdminMode, HttpAppConfig, build_http_app, desktop_origins};

    use super::NativeAdminSession;
    use crate::desktop_gateway_runtime::{
        BindScope, DesktopGatewayRuntime, DesktopPreferenceStore, DesktopPreferences, PortOwner,
        PortOwnerResolver,
    };

    struct MissingStore;

    impl DesktopPreferenceStore for MissingStore {
        fn load(&self) -> Result<DesktopPreferences, String> {
            Ok(DesktopPreferences::default())
        }

        fn save_fixed_port(&self, _port: u16) -> Result<(), String> {
            Ok(())
        }

        fn save_external_access(&self, _enabled: bool) -> Result<(), String> {
            Ok(())
        }

        fn save_silent_start(&self, _enabled: bool) -> Result<(), String> {
            Ok(())
        }

        fn save_worker_enabled(&self, _enabled: bool) -> Result<(), String> {
            Ok(())
        }

        fn save_worker_runtime_root(&self, _root: Option<&std::path::Path>) -> Result<(), String> {
            Ok(())
        }
    }

    struct NoOwners;

    impl PortOwnerResolver for NoOwners {
        fn resolve(&self, _scope: BindScope, _port: u16) -> Result<Vec<PortOwner>, String> {
            Ok(vec![])
        }
    }

    async fn start_desktop_runtime() -> (
        tempfile::TempDir,
        Arc<DesktopGatewayRuntime>,
        NativeAdminSession,
    ) {
        let data = tempfile::tempdir().expect("isolated desktop database");
        let gateway = Gateway::new(GatewayConfig {
            data_dir: data.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .expect("desktop gateway should initialize from SQLite");
        let admin_auth = AdminAuth::new(gateway.storage.clone());
        let native_session = NativeAdminSession::initialize(admin_auth.clone())
            .await
            .expect("native identity should initialize");
        let cors_origins = desktop_origins();
        let app = build_http_app(
            gateway,
            HttpAppConfig {
                admin_auth,
                admin_mode: AdminMode::Desktop,
                admin_entry: Default::default(),
                desktop_cors_origins: cors_origins.clone(),
                proxy_cors_origins: cors_origins,
                serve_embedded_webui: false,
                extensions: Default::default(),
            },
        );

        let runtime = DesktopGatewayRuntime::start(
            &crate::DesktopHostConfig::community_default(),
            app,
            Arc::new(MissingStore),
            Arc::new(NoOwners),
        )
        .await
        .expect("desktop runtime should bind an OS-assigned port");
        (data, runtime, native_session)
    }

    #[tokio::test]
    async fn native_session_is_reused_until_app_exit_revokes_it() {
        let data = tempfile::tempdir().expect("isolated native identity");
        let prepared = Gateway::prepare(GatewayConfig {
            data_dir: data.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .expect("native identity storage");
        let auth = AdminAuth::new(Arc::clone(prepared.storage()));
        let session = NativeAdminSession::initialize(auth.clone())
            .await
            .expect("native identity should initialize");

        let first = session.get().await.expect("first native session");
        let reused = session.get().await.expect("reused native session");
        let first_principal = auth
            .authenticate(&first.access_token)
            .await
            .expect("first native authorization");
        let reused_principal = auth
            .authenticate(&reused.access_token)
            .await
            .expect("reused native authorization");
        assert_eq!(reused_principal.session_id, first_principal.session_id);

        auth.logout(&first_principal.session_id)
            .await
            .expect("external session revocation");
        let rebuilt = session
            .get()
            .await
            .expect("revoked native session should be rebuilt");
        assert_ne!(
            auth.authenticate(&rebuilt.access_token)
                .await
                .expect("rebuilt native authorization")
                .session_id,
            first_principal.session_id
        );

        session.revoke().await.expect("native session revocation");
        assert!(matches!(
            auth.authenticate(&rebuilt.access_token).await,
            Err(stravia_admin::identity::AuthError::Unauthorized)
        ));
        assert!(matches!(
            session.get().await,
            Err(stravia_admin::identity::AuthError::Unauthorized)
        ));
    }

    #[tokio::test]
    async fn desktop_discovery_returns_distinct_loopback_servers_with_http_management() {
        let (_first_data, first, first_session) = start_desktop_runtime().await;
        let (_second_data, second, second_session) = start_desktop_runtime().await;
        let first_port = first.current_port();
        let second_port = second.current_port();

        assert_ne!(first_port, second_port);

        let client = reqwest::Client::new();
        for (port, session) in [(first_port, &first_session), (second_port, &second_session)] {
            let unauthenticated = client
                .get(format!("http://127.0.0.1:{port}/api/v1/status"))
                .send()
                .await
                .expect("unauthenticated desktop status request");
            assert_eq!(unauthenticated.status(), reqwest::StatusCode::UNAUTHORIZED);

            let tokens = session.get().await.expect("native session tokens");
            let status = client
                .get(format!("http://127.0.0.1:{port}/api/v1/status"))
                .bearer_auth(&tokens.access_token)
                .send()
                .await
                .expect("authenticated desktop status request");
            assert_eq!(status.status(), reqwest::StatusCode::OK);

            let models = client
                .get(format!("http://127.0.0.1:{port}/v1/models"))
                .bearer_auth(&tokens.access_token)
                .send()
                .await
                .expect("desktop proxy models request");
            assert_eq!(models.status(), reqwest::StatusCode::UNAUTHORIZED);
        }

        let packaged_origin = client
            .request(
                reqwest::Method::OPTIONS,
                format!("http://127.0.0.1:{first_port}/api/v1/providers"),
            )
            .header(reqwest::header::ORIGIN, "tauri://localhost")
            .header("access-control-request-method", "POST")
            .send()
            .await
            .expect("desktop CORS preflight");
        assert_eq!(packaged_origin.status(), reqwest::StatusCode::OK);
        assert_eq!(
            packaged_origin
                .headers()
                .get("access-control-allow-origin")
                .and_then(|value| value.to_str().ok()),
            Some("tauri://localhost")
        );

        #[cfg(debug_assertions)]
        {
            let development_origin = client
                .request(
                    reqwest::Method::OPTIONS,
                    format!("http://127.0.0.1:{first_port}/api/v1/providers"),
                )
                .header(reqwest::header::ORIGIN, "http://localhost:5173")
                .header("access-control-request-method", "POST")
                .send()
                .await
                .expect("desktop development CORS preflight");
            assert_eq!(development_origin.status(), reqwest::StatusCode::OK);
            assert_eq!(
                development_origin
                    .headers()
                    .get("access-control-allow-origin")
                    .and_then(|value| value.to_str().ok()),
                Some("http://localhost:5173")
            );
        }

        #[cfg(not(debug_assertions))]
        {
            let development_origin = client
                .request(
                    reqwest::Method::OPTIONS,
                    format!("http://127.0.0.1:{first_port}/api/v1/providers"),
                )
                .header(reqwest::header::ORIGIN, "http://localhost:5173")
                .header("access-control-request-method", "POST")
                .send()
                .await
                .expect("desktop development CORS preflight");
            assert_eq!(development_origin.status(), reqwest::StatusCode::OK);
            assert!(
                development_origin
                    .headers()
                    .get(reqwest::header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .is_none()
            );
        }

        let switched_port = {
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
                .expect("reserve a desktop switch port");
            listener.local_addr().unwrap().port()
        };
        first
            .configure_fixed_port(u32::from(switched_port))
            .await
            .expect("desktop port switch");
        let tokens = first_session
            .get()
            .await
            .expect("native session survives port switch");
        let switched_status = client
            .get(format!("http://127.0.0.1:{switched_port}/api/v1/status"))
            .bearer_auth(tokens.access_token)
            .send()
            .await
            .expect("authenticated desktop status after port switch");
        assert_eq!(switched_status.status(), reqwest::StatusCode::OK);

        first.shutdown().await.expect("first runtime should stop");
        second.shutdown().await.expect("second runtime should stop");
    }
}
