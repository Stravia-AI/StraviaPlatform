#[cfg(any(test, not(feature = "desktop-e2e")))]
use std::sync::Arc;
#[cfg(any(test, not(feature = "desktop-e2e")))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use stravia_admin::GatewayAdminExt;

use serde::Serialize;
use stravia_admin::updates::UpdateChannel;
use stravia_core::Gateway;
#[cfg(any(test, not(feature = "desktop-e2e")))]
use stravia_core::config::SystemProxySource;
#[cfg(any(test, not(feature = "desktop-e2e")))]
use stravia_core::outbound_proxy::{ResolvedOutboundProxy, update_proxy_mode};
#[cfg(any(test, not(feature = "desktop-e2e")))]
use stravia_core::storage::SettingsStore;
#[cfg(any(test, not(feature = "desktop-e2e")))]
use tauri::Manager;
use tauri::{AppHandle, Emitter, State};
#[cfg(not(feature = "desktop-e2e"))]
use tauri_plugin_updater::{Update, UpdaterExt};

const UPDATE_PROGRESS_EVENT: &str = "stravia://product-update-progress";
const UPDATE_STATE_EVENT: &str = "stravia://product-update-state";

fn emit_update_state(app: &AppHandle, snapshot: &DesktopUpdateSnapshot) {
    if let Err(error) = app.emit(UPDATE_STATE_EVENT, snapshot) {
        tracing::debug!(%error, "failed to emit update state snapshot");
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum DesktopUpdatePhase {
    Idle,
    Downloading,
    Downloaded,
    Installing,
    Error,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DesktopUpdateSnapshot {
    pub phase: DesktopUpdatePhase,
    pub target_version: Option<String>,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub error: Option<String>,
}

impl Default for DesktopUpdateSnapshot {
    fn default() -> Self {
        Self {
            phase: DesktopUpdatePhase::Idle,
            target_version: None,
            downloaded_bytes: 0,
            total_bytes: None,
            error: None,
        }
    }
}

#[derive(Clone, Serialize)]
struct DesktopUpdateProgress {
    target_version: String,
    downloaded_bytes: u64,
    total_bytes: Option<u64>,
    finished: bool,
}

enum DownloadedUpdate {
    #[cfg(not(feature = "desktop-e2e"))]
    Verified { update: Box<Update>, bytes: Vec<u8> },
    #[cfg(any(test, feature = "desktop-e2e"))]
    TestBridge,
}

#[derive(Debug)]
enum InstallFailure {
    Failed(String),
    RestartRequired(String),
}

#[derive(Default)]
struct DesktopUpdateInner {
    snapshot: DesktopUpdateSnapshot,
    downloaded: Option<DownloadedUpdate>,
}

#[derive(Default)]
pub struct DesktopUpdateState {
    inner: tokio::sync::Mutex<DesktopUpdateInner>,
    operation: tokio::sync::Mutex<()>,
}

impl DesktopUpdateState {
    #[cfg(test)]
    async fn snapshot(&self) -> DesktopUpdateSnapshot {
        self.inner.lock().await.snapshot.clone()
    }

    /// 切换回 Release 通道后，丢弃内存中已下载但未安装的预发布包，避免跨通道误装。
    async fn reconcile_channel(&self, channel: UpdateChannel) -> DesktopUpdateSnapshot {
        let mut inner = self.inner.lock().await;
        if inner.snapshot.phase == DesktopUpdatePhase::Downloaded
            && let Some(target_version) = inner.snapshot.target_version.as_deref()
            && !channel.allows_version_str(target_version)
        {
            inner.downloaded = None;
            inner.snapshot = DesktopUpdateSnapshot::default();
        }
        inner.snapshot.clone()
    }

    async fn begin_download(
        &self,
        target_version: &str,
    ) -> Result<Option<DesktopUpdateSnapshot>, String> {
        let mut inner = self.inner.lock().await;
        if matches!(
            inner.snapshot.phase,
            DesktopUpdatePhase::Downloading | DesktopUpdatePhase::Installing
        ) {
            return Err("A Desktop update operation is already in progress".to_string());
        }
        if inner.snapshot.phase == DesktopUpdatePhase::Downloaded
            && inner.snapshot.target_version.as_deref() == Some(target_version)
            && inner.downloaded.is_some()
        {
            return Ok(Some(inner.snapshot.clone()));
        }
        inner.downloaded = None;
        inner.snapshot = DesktopUpdateSnapshot {
            phase: DesktopUpdatePhase::Downloading,
            target_version: Some(target_version.to_string()),
            downloaded_bytes: 0,
            total_bytes: None,
            error: None,
        };
        Ok(None)
    }

    async fn complete_download(
        &self,
        target_version: &str,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        downloaded: DownloadedUpdate,
    ) -> DesktopUpdateSnapshot {
        let mut inner = self.inner.lock().await;
        inner.snapshot = DesktopUpdateSnapshot {
            phase: DesktopUpdatePhase::Downloaded,
            target_version: Some(target_version.to_string()),
            downloaded_bytes,
            total_bytes,
            error: None,
        };
        inner.downloaded = Some(downloaded);
        inner.snapshot.clone()
    }

    async fn begin_install(&self, channel: UpdateChannel) -> Result<DownloadedUpdate, String> {
        let mut inner = self.inner.lock().await;
        let Some(target_version) = inner.snapshot.target_version.as_deref() else {
            return Err("No downloaded Desktop update is available".to_string());
        };
        if inner.snapshot.phase != DesktopUpdatePhase::Downloaded {
            return Err("No downloaded Desktop update is ready to install".to_string());
        }
        if !channel.allows_version_str(target_version) {
            inner.downloaded = None;
            inner.snapshot = DesktopUpdateSnapshot::default();
            return Err("Downloaded update does not match the active update channel".to_string());
        }
        let Some(downloaded) = inner.downloaded.take() else {
            return Err("Downloaded update bytes are unavailable".to_string());
        };
        inner.snapshot.phase = DesktopUpdatePhase::Installing;
        inner.snapshot.error = None;
        Ok(downloaded)
    }

    async fn report_failed_install(
        &self,
        downloaded: Option<DownloadedUpdate>,
        failure: InstallFailure,
        emit: impl FnOnce(&DesktopUpdateSnapshot),
    ) -> String {
        let message = match failure {
            InstallFailure::Failed(message) => message,
            InstallFailure::RestartRequired(message) => {
                // 保持 Installing 且不交还安装包，直到 Tauri 退出；禁止再次发起安装。
                return format!("{message}. Desktop is restarting to recover.");
            }
        };
        let snapshot = self
            .restore_failed_install(downloaded, message.clone())
            .await;
        emit(&snapshot);
        message
    }

    async fn restore_failed_install(
        &self,
        downloaded: Option<DownloadedUpdate>,
        message: String,
    ) -> DesktopUpdateSnapshot {
        let mut inner = self.inner.lock().await;
        if let Some(downloaded) = downloaded {
            inner.downloaded = Some(downloaded);
            inner.snapshot.phase = DesktopUpdatePhase::Downloaded;
        } else {
            inner.snapshot.phase = DesktopUpdatePhase::Error;
        }
        inner.snapshot.error = Some(message);
        inner.snapshot.clone()
    }

    async fn fail(&self, target_version: Option<&str>, message: String) -> DesktopUpdateSnapshot {
        let mut inner = self.inner.lock().await;
        inner.downloaded = None;
        inner.snapshot = DesktopUpdateSnapshot {
            phase: DesktopUpdatePhase::Error,
            target_version: target_version.map(ToOwned::to_owned),
            downloaded_bytes: 0,
            total_bytes: None,
            error: Some(message),
        };
        inner.snapshot.clone()
    }
}

#[tauri::command]
pub async fn get_desktop_update_state(
    gateway: State<'_, Gateway>,
    state: State<'_, DesktopUpdateState>,
) -> Result<DesktopUpdateSnapshot, String> {
    let status = gateway
        .admin()
        .get_update_status()
        .await
        .map_err(|error| error.to_string())?;
    Ok(state.reconcile_channel(status.channel).await)
}

#[tauri::command]
pub async fn download_product_update(
    app: AppHandle,
    gateway: State<'_, Gateway>,
    state: State<'_, DesktopUpdateState>,
    version: String,
) -> Result<DesktopUpdateSnapshot, String> {
    let _operation = state.operation.lock().await;
    let status = gateway
        .admin()
        .get_update_status()
        .await
        .map_err(|error| error.to_string())?;
    let available = status
        .available_update
        .filter(|available| available.version.to_string() == version)
        .ok_or_else(|| "The requested version is not the current available update".to_string())?;
    if !status.download_supported || !available.download_available {
        return Err(available
            .download_error
            .unwrap_or_else(|| "Desktop download is unavailable for this update".to_string()));
    }
    if available.manifest_url.is_empty() {
        return Err("The selected Release has no updater manifest".to_string());
    }

    if let Some(downloaded) = state.begin_download(&version).await? {
        return Ok(downloaded);
    }
    #[cfg(feature = "desktop-e2e")]
    let result: Result<(u64, Option<u64>, DownloadedUpdate), String> = {
        let progress = DesktopUpdateProgress {
            target_version: version.clone(),
            downloaded_bytes: 64,
            total_bytes: Some(128),
            finished: false,
        };
        if let Err(error) = app.emit(UPDATE_PROGRESS_EVENT, progress) {
            tracing::debug!(%error, "failed to emit update progress");
        }
        tokio::time::sleep(Duration::from_millis(750)).await;
        Ok((128, Some(128), DownloadedUpdate::TestBridge))
    };

    #[cfg(not(feature = "desktop-e2e"))]
    let result = download_verified_update(&app, &gateway, &version, status.channel, &available)
        .await
        .map(|(update, bytes, downloaded_bytes, total_bytes)| {
            (
                downloaded_bytes,
                total_bytes,
                DownloadedUpdate::Verified {
                    update: Box::new(update),
                    bytes,
                },
            )
        });

    match result {
        Ok((downloaded_bytes, total_bytes, downloaded)) => {
            let snapshot = state
                .complete_download(&version, downloaded_bytes, total_bytes, downloaded)
                .await;
            emit_update_state(&app, &snapshot);
            Ok(snapshot)
        }
        Err(message) => {
            let snapshot = state.fail(Some(&version), message.clone()).await;
            emit_update_state(&app, &snapshot);
            Err(message)
        }
    }
}

// Windows 更新器成功交接后直接 process::exit(0)，不会触发 ExitRequested。
// 只能在退出钩子被调用时清标记，不能在构造、取消或释放更新包时清理。
#[cfg(any(test, all(windows, not(feature = "desktop-e2e"))))]
fn installer_exit_hook(
    startup: Arc<crate::startup::StartupController>,
    cleanup_before_exit: impl Fn(),
) -> impl Fn() {
    move || {
        startup.mark_clean_shutdown();
        cleanup_before_exit();
    }
}

#[cfg(not(feature = "desktop-e2e"))]
async fn download_verified_update(
    app: &AppHandle,
    gateway: &Gateway,
    version: &str,
    channel: UpdateChannel,
    available: &stravia_admin::updates::AvailableUpdate,
) -> Result<(Update, Vec<u8>, u64, Option<u64>), String> {
    let endpoint = url::Url::parse(&available.manifest_url).map_err(|error| error.to_string())?;
    if endpoint.scheme() != "https" {
        return Err("Updater manifests must use HTTPS".to_string());
    }

    let mut builder = app
        .updater_builder()
        .endpoints(vec![endpoint])
        .map_err(|error| error.to_string())?
        .timeout(Duration::from_secs(300));
    #[cfg(windows)]
    {
        let app = app.clone();
        // 补丁将该钩子移到 ShellExecuteW 成功后；保留插件默认的 Tauri 资源清理。
        let startup = Arc::clone(
            app.state::<Arc<crate::startup::StartupController>>()
                .inner(),
        );
        builder = builder.on_before_exit(installer_exit_hook(startup, move || {
            app.cleanup_before_exit();
        }));
    }
    let settings = gateway.storage.settings();
    let proxy = updater_proxy_settings(settings).await?;
    let configure = proxy
        .reqwest_client_config()
        .map_err(|error| error.to_string())?;
    let channel_feed = matches!(
        gateway.config.product_update_feed,
        stravia_core::config::ProductUpdateFeedConfig::ChannelLatest { .. }
    );
    builder = builder.configure_client(move |client| {
        let client = configure(client);
        if channel_feed {
            client.redirect(reqwest::redirect::Policy::none())
        } else {
            client
        }
    });

    if let Some(current) = gateway.config.product_version.clone() {
        builder = builder
            .version_comparator(move |_, release| release.version.cmp_precedence(&current).is_gt());
    }
    let updater = builder.build().map_err(|error| error.to_string())?;
    let update = if channel_feed {
        let manifest = gateway
            .admin()
            .verified_product_update_manifest(channel, available)
            .await
            .map_err(|error| error.to_string())?;
        // restore_update 不重新发起请求，并要求安装包签名绑定版本。
        updater.restore_update(manifest)
    } else {
        updater.check().await
    }
    .map_err(|error| error.to_string())?
    .ok_or_else(|| "The selected updater manifest has no newer version".to_string())?;
    if update.version != version {
        return Err(format!(
            "Updater manifest returned version {}, expected {version}",
            update.version
        ));
    }

    let downloaded = Arc::new(AtomicU64::new(0));
    let total = Arc::new(AtomicU64::new(u64::MAX));
    let downloaded_for_progress = Arc::clone(&downloaded);
    let total_for_progress = Arc::clone(&total);
    let app_for_progress = app.clone();
    let progress_version = version.to_string();
    let app_for_finish = app.clone();
    let finish_version = version.to_string();
    let downloaded_for_finish = Arc::clone(&downloaded);
    let total_for_finish = Arc::clone(&total);
    let bytes = update
        .download(
            move |chunk_length, content_length| {
                if let Some(content_length) = content_length {
                    total_for_progress.store(content_length, Ordering::Relaxed);
                }
                let downloaded_bytes = downloaded_for_progress
                    .fetch_add(chunk_length as u64, Ordering::Relaxed)
                    + chunk_length as u64;
                let total_bytes = atomic_optional(&total_for_progress);
                if let Err(error) = app_for_progress.emit(
                    UPDATE_PROGRESS_EVENT,
                    DesktopUpdateProgress {
                        target_version: progress_version.clone(),
                        downloaded_bytes,
                        total_bytes,
                        finished: false,
                    },
                ) {
                    tracing::debug!(%error, "failed to emit update progress");
                }
            },
            move || {
                if let Err(error) = app_for_finish.emit(
                    UPDATE_PROGRESS_EVENT,
                    DesktopUpdateProgress {
                        target_version: finish_version,
                        downloaded_bytes: downloaded_for_finish.load(Ordering::Relaxed),
                        total_bytes: atomic_optional(&total_for_finish),
                        finished: true,
                    },
                ) {
                    tracing::debug!(%error, "failed to emit update finished progress");
                }
            },
        )
        .await
        .map_err(|error| error.to_string())?;
    let downloaded_bytes = downloaded.load(Ordering::Relaxed);
    Ok((update, bytes, downloaded_bytes, atomic_optional(&total)))
}

#[cfg(any(test, all(windows, not(feature = "desktop-e2e"))))]
enum SidecarPause {
    #[cfg(all(windows, not(feature = "desktop-e2e")))]
    WorkerOnly(crate::worker_sidecar::supervisor::UpdatePause),
    WithPostgres(crate::pg_sidecar::PgUpdatePause),
}

#[cfg(any(test, all(windows, not(feature = "desktop-e2e"))))]
impl SidecarPause {
    async fn finish(self, result: Result<(), String>) -> Result<(), InstallFailure> {
        let Err(install) = result else {
            match self {
                #[cfg(all(windows, not(feature = "desktop-e2e")))]
                Self::WorkerOnly(worker) => worker.commit(),
                Self::WithPostgres(guard) => guard.commit(),
            }
            return Ok(());
        };
        let rollback = match self {
            #[cfg(all(windows, not(feature = "desktop-e2e")))]
            Self::WorkerOnly(worker) => worker.rollback().await.map(|()| false),
            Self::WithPostgres(guard) => guard
                .rollback()
                .await
                .map(|outcome| outcome.restart_required()),
        };
        match rollback {
            Ok(true) => Err(InstallFailure::RestartRequired(install)),
            Ok(false) => Err(InstallFailure::Failed(install)),
            Err(error) => Err(InstallFailure::Failed(format!(
                "{install}; sidecar recovery failed: {error:#}. Restart Desktop."
            ))),
        }
    }
}

#[cfg(any(test, all(windows, not(feature = "desktop-e2e"))))]
async fn drain_for_update<R: tauri::Runtime>(
    app: &AppHandle<R>,
    gateway: &Gateway,
    shutdown_http: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<()> {
    // 授权长轮询不监听 Gateway 取消令牌，必须先结束审批再等待 HTTP 排空。
    if let Some(approvals) = app.try_state::<crate::cli_approval::Approvals>() {
        approvals.shutdown();
    }
    shutdown_http.await?;
    app.state::<crate::commands::NativeAdminSession>()
        .revoke()
        .await
        .map_err(|_| anyhow::anyhow!("cannot revoke desktop administrator session"))?;
    gateway.shutdown().await;
    Ok(())
}

#[cfg(all(windows, not(feature = "desktop-e2e")))]
async fn pause_sidecar_for_update(
    app: &AppHandle,
    gateway: &Gateway,
    drained: &mut bool,
) -> Result<SidecarPause, String> {
    let pg = app.try_state::<Arc<crate::pg_sidecar::PgSidecarSupervisor>>();
    let worker = app
        .state::<Arc<crate::worker_sidecar::supervisor::DesktopWorkerSupervisor>>()
        .pause_for_update()
        .await
        .map_err(|error| error.to_string())?;
    let Some(pg) = pg else {
        return Ok(SidecarPause::WorkerOnly(worker));
    };
    // Windows 每次启动 PG 都轮换凭据，旧 Gateway 必须在 PG 停机前排空。
    // 重启事件沿用 lib.rs 的退出清理，释放实例锁后由新进程重建完整运行时。
    let drain = async {
        *drained = true;
        drain_for_update(app, gateway, async {
            let runtime = app.state::<Arc<crate::DesktopGatewayRuntime>>();
            runtime.request_shutdown();
            gateway.request_shutdown();
            runtime.shutdown().await
        })
        .await
    };
    let restart_app = app.clone();
    use crate::pg_sidecar::update_guard::PauseForUpdate;
    pg.pause_with_worker(
        Some(Box::new(worker)),
        Some(Box::pin(drain)),
        Some(Box::new(move || restart_app.request_restart())),
    )
    .await
    .map(SidecarPause::WithPostgres)
    .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
pub async fn install_product_update(
    app: AppHandle,
    gateway: State<'_, Gateway>,
    state: State<'_, DesktopUpdateState>,
) -> Result<(), String> {
    let _operation = state.operation.lock().await;
    let status = gateway
        .admin()
        .get_update_status()
        .await
        .map_err(|error| error.to_string())?;
    let downloaded = state.begin_install(status.channel).await?;
    #[cfg(all(windows, not(feature = "desktop-e2e")))]
    let mut drained = false;
    #[cfg(not(all(windows, not(feature = "desktop-e2e"))))]
    let drained = false;
    let (downloaded, result) = match downloaded {
        #[cfg(not(feature = "desktop-e2e"))]
        DownloadedUpdate::Verified { update, bytes } => {
            let install_update = (*update).clone();
            #[cfg(windows)]
            let pause = pause_sidecar_for_update(&app, &gateway, &mut drained).await;
            #[cfg(not(windows))]
            let pause = Ok::<(), String>(());
            match tokio::task::spawn_blocking(move || {
                // 安装期间即使命令被取消，守卫也要留在安装线程直到安装器返回。
                let result = pause.map(|guard| {
                    let result = install_update
                        .restart_after_install(true)
                        .install(&bytes)
                        .map_err(|error| error.to_string());
                    (guard, result)
                });
                (bytes, result)
            })
            .await
            {
                Ok((bytes, outcome)) => {
                    let result = match outcome {
                        Err(error) => Err(InstallFailure::Failed(error)),
                        #[cfg(windows)]
                        Ok((guard, result)) => guard.finish(result).await,
                        #[cfg(not(windows))]
                        Ok(((), result)) => result.map_err(InstallFailure::Failed),
                    };
                    (Some(DownloadedUpdate::Verified { update, bytes }), result)
                }
                Err(error) => (
                    None,
                    Err(InstallFailure::Failed(format!(
                        "Desktop update install task failed: {error}"
                    ))),
                ),
            }
        }
        #[cfg(any(test, feature = "desktop-e2e"))]
        DownloadedUpdate::TestBridge => (
            Some(DownloadedUpdate::TestBridge),
            Ok::<(), InstallFailure>(()),
        ),
    };
    if let Err(failure) = result {
        // 暂停期错误或安装线程 panic 不经过 finish，守卫仍会在排空后请求重启。
        let failure = match failure {
            InstallFailure::Failed(message) if drained => InstallFailure::RestartRequired(message),
            other => other,
        };
        return Err(state
            .report_failed_install(downloaded, failure, |snapshot| {
                emit_update_state(&app, snapshot)
            })
            .await);
    }

    #[cfg(feature = "desktop-e2e")]
    {
        let _ = app;
        Ok(())
    }

    #[cfg(all(
        not(feature = "desktop-e2e"),
        any(target_os = "linux", target_os = "macos")
    ))]
    {
        if let Some(startup) = app.try_state::<Arc<crate::startup::StartupController>>()
            && startup.begin_shutdown()
        {
            crate::shutdown_desktop(&app, startup.inner()).await;
            startup.finish_shutdown();
        }
        app.request_restart();
        Ok(())
    }

    #[cfg(all(
        not(feature = "desktop-e2e"),
        not(any(target_os = "linux", target_os = "macos"))
    ))]
    {
        let _ = app;
        Ok(())
    }
}

#[cfg(any(test, not(feature = "desktop-e2e")))]
fn atomic_optional(value: &AtomicU64) -> Option<u64> {
    match value.load(Ordering::Relaxed) {
        u64::MAX => None,
        value => Some(value),
    }
}

#[cfg(any(test, not(feature = "desktop-e2e")))]
async fn updater_proxy_settings(
    settings: &dyn SettingsStore,
) -> Result<ResolvedOutboundProxy, String> {
    let selection = update_proxy_mode(settings)
        .await
        .map_err(|error| error.to_string())?;
    ResolvedOutboundProxy::resolve_from_store(
        &selection,
        settings,
        SystemProxySource::OperatingSystem,
    )
    .await
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use stravia_core::outbound_proxy::{
        OutboundProxyEntry, OutboundProxySettings, PROXY_MODE_NONE, ResolvedOutboundProxy,
        SETTINGS_KEY, UPDATE_PROXY_MODE_KEY,
    };
    use stravia_core::storage::{MemoryStorage, WorkerStorage};

    #[tokio::test]
    async fn direct_updates_ignore_invalid_shared_proxy_configuration() {
        let storage = MemoryStorage::new(vec![], vec![], vec![]);
        let settings = storage.settings();
        settings.set(SETTINGS_KEY, "invalid JSON").await.unwrap();
        settings
            .set(UPDATE_PROXY_MODE_KEY, PROXY_MODE_NONE)
            .await
            .unwrap();
        assert_eq!(
            updater_proxy_settings(settings).await.unwrap(),
            ResolvedOutboundProxy::Direct
        );
        settings.set(UPDATE_PROXY_MODE_KEY, "p1").await.unwrap();
        assert!(updater_proxy_settings(settings).await.is_err());
    }

    #[tokio::test]
    async fn updater_proxy_callback_honors_selected_proxy_and_direct_mode() {
        use axum::Router;
        use axum::routing::get;
        use std::sync::Arc;

        let origin_hits = Arc::new(AtomicU64::new(0));
        let origin_counter = Arc::clone(&origin_hits);
        let origin = Router::new().fallback(get(move || {
            let counter = Arc::clone(&origin_counter);
            async move {
                counter.fetch_add(1, Ordering::Relaxed);
                "verified-local-update-body"
            }
        }));
        let origin_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin_listener.local_addr().unwrap();
        let origin_server = tokio::spawn(async move {
            axum::serve(origin_listener, origin).await.unwrap();
        });

        let proxy_hits = Arc::new(AtomicU64::new(0));
        let proxy_counter = Arc::clone(&proxy_hits);
        let proxy = Router::new().fallback(get(move || {
            let counter = Arc::clone(&proxy_counter);
            async move {
                counter.fetch_add(1, Ordering::Relaxed);
                "proxied-local-update-body"
            }
        }));
        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let proxy_server = tokio::spawn(async move {
            axum::serve(proxy_listener, proxy).await.unwrap();
        });

        let storage = MemoryStorage::new(vec![], vec![], vec![]);
        let settings = storage.settings();
        settings
            .set(
                SETTINGS_KEY,
                &serde_json::to_string(&OutboundProxySettings {
                    proxies: vec![OutboundProxyEntry {
                        id: "p1".into(),
                        name: "Local Proxy".into(),
                        url: format!("http://{proxy_addr}"),
                    }],
                })
                .unwrap(),
            )
            .await
            .unwrap();
        settings.set(UPDATE_PROXY_MODE_KEY, "p1").await.unwrap();
        let configure_client = updater_proxy_settings(settings)
            .await
            .unwrap()
            .reqwest_client_config()
            .unwrap();
        let client = configure_client(reqwest::Client::builder().timeout(Duration::from_secs(5)))
            .build()
            .unwrap();
        let response = client
            .get("http://updater.invalid/manifest.json")
            .send()
            .await
            .unwrap();
        assert_eq!(response.text().await.unwrap(), "proxied-local-update-body");

        settings
            .set(UPDATE_PROXY_MODE_KEY, PROXY_MODE_NONE)
            .await
            .unwrap();
        assert_eq!(
            updater_proxy_settings(settings).await.unwrap(),
            ResolvedOutboundProxy::Direct
        );
        let direct_client = reqwest::Client::builder().no_proxy().build().unwrap();
        let direct_body = direct_client
            .get(format!("http://{origin_addr}/manifest.json"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(direct_body, "verified-local-update-body");
        origin_server.abort();
        proxy_server.abort();
        assert_eq!(proxy_hits.load(Ordering::Relaxed), 1);
        assert_eq!(origin_hits.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn download_state_is_single_flight_and_failure_has_one_retryable_target() {
        let state = DesktopUpdateState::default();
        assert!(state.begin_download("1.2.0").await.unwrap().is_none());
        assert_eq!(
            state.begin_download("1.2.0").await.unwrap_err(),
            "A Desktop update operation is already in progress"
        );

        state
            .fail(Some("1.2.0"), "network unavailable".to_string())
            .await;
        let failed = state.snapshot().await;
        assert_eq!(failed.phase, DesktopUpdatePhase::Error);
        assert_eq!(failed.target_version.as_deref(), Some("1.2.0"));
        assert_eq!(failed.error.as_deref(), Some("network unavailable"));

        assert!(state.begin_download("1.2.0").await.unwrap().is_none());
        assert_eq!(
            state.snapshot().await.phase,
            DesktopUpdatePhase::Downloading
        );
    }

    #[tokio::test]
    async fn repeated_download_reuses_the_verified_same_version() {
        let state = DesktopUpdateState::default();
        assert!(state.begin_download("1.2.0").await.unwrap().is_none());
        let downloaded = state
            .complete_download("1.2.0", 42, Some(42), DownloadedUpdate::TestBridge)
            .await;

        assert_eq!(
            state.begin_download("1.2.0").await.unwrap(),
            Some(downloaded)
        );
        assert_eq!(state.snapshot().await.phase, DesktopUpdatePhase::Downloaded);
    }

    #[test]
    fn unknown_download_length_stays_indeterminate() {
        let total = AtomicU64::new(u64::MAX);
        assert_eq!(atomic_optional(&total), None);
        total.store(42, Ordering::Relaxed);
        assert_eq!(atomic_optional(&total), Some(42));
    }

    #[tokio::test]
    async fn switching_to_release_channel_clears_downloaded_prerelease_package() {
        let state = DesktopUpdateState::default();
        assert!(
            state
                .begin_download("1.3.0-beta.2")
                .await
                .unwrap()
                .is_none()
        );
        state
            .complete_download("1.3.0-beta.2", 42, Some(42), DownloadedUpdate::TestBridge)
            .await;

        assert_eq!(
            state.reconcile_channel(UpdateChannel::Beta).await.phase,
            DesktopUpdatePhase::Downloaded
        );
        let cleared = state.reconcile_channel(UpdateChannel::Release).await;
        assert_eq!(cleared, DesktopUpdateSnapshot::default());
        assert_eq!(state.snapshot().await.phase, DesktopUpdatePhase::Idle);
    }

    #[test]
    fn windows_install_only_retires_the_interruption_marker_on_handoff() {
        use crate::startup::{StartupController, StartupDiagnostics};
        use std::cell::Cell;

        let temp = tempfile::tempdir().expect("temporary diagnostics");
        let launch = || {
            let diagnostics = StartupDiagnostics::initialize(
                &crate::DesktopHostConfig::community_default(),
                Some(temp.path().into()),
            )
            .diagnostics;
            Arc::new(StartupController::new_with_previous_failure(
                diagnostics,
                false,
            ))
        };
        let cleanup = Cell::new(false);
        let original = launch();
        assert!(!original.snapshot().previous_failure);
        let handoff = installer_exit_hook(original, || cleanup.set(true));
        handoff();
        drop(handoff);
        assert!(cleanup.get());
        let updated = launch();
        assert!(!updated.snapshot().previous_failure);
        // 安装器启动失败或取消授权时，只释放已下载的更新对象，不会通知退出。
        cleanup.set(false);
        drop(installer_exit_hook(updated, || cleanup.set(true)));
        assert!(!cleanup.get());
        let interrupted = launch();
        assert!(interrupted.snapshot().previous_failure);
        interrupted.mark_clean_shutdown();
        assert!(!launch().snapshot().previous_failure);
    }

    #[tokio::test]
    async fn update_drain_releases_pending_cli_approval_before_waiting_for_http()
    -> anyhow::Result<()> {
        use futures::{StreamExt, stream::FuturesUnordered};
        use stravia_admin::identity::AdminAuth;
        let dir = tempfile::tempdir()?;
        let builder = stravia_core::GatewayBuilder::new(stravia_core::config::GatewayConfig {
            data_dir: dir.path().to_owned(),
            catalog_background_refresh: false,
            marketplace_background_refresh: false,
            allowance_background_refresh: false,
            ..Default::default()
        });
        let (gateway, routes) = crate::host::build_gateway(&(), builder).await?;
        let app = tauri::test::mock_app();
        let auth = AdminAuth::new(gateway.storage.clone());
        assert!(app.manage(crate::commands::NativeAdminSession::initialize(auth.clone()).await?));
        let routes = crate::cli_approval::install(app.handle(), &gateway, auth.clone(), routes)?;
        let router =
            stravia_server::build_http_app(gateway.clone(), crate::host::http_config(routes, auth));
        let server = stravia_server::start_http_server(("127.0.0.1", 0), router).await?;
        let client = reqwest::Client::builder().no_proxy().build()?;
        let url = format!(
            "http://{}/api/v1/cli/desktop/authorize",
            server.local_addr()
        );
        // 两个并发申请中一个返回冲突，证明另一个已经占用审批名额，不依赖 sleep。
        let mut requests = FuturesUnordered::new();
        for _ in 0..2 {
            requests.push(client.post(&url).json(&serde_json::json!({
                "client_id": "stravia-cli", "response_type": "code",
                "redirect_uri": "http://127.0.0.1:12345/callback",
                "code_challenge_method": "S256", "code_challenge": "A".repeat(43), "state": "test"
            })).send());
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            assert_eq!(
                requests
                    .next()
                    .await
                    .expect("conflicting request")?
                    .status(),
                reqwest::StatusCode::CONFLICT
            );
            drain_for_update(app.handle(), &gateway, async {
                gateway.request_shutdown();
                server.shutdown().await
            })
            .await?;
            assert_eq!(
                requests.next().await.expect("pending request")?.status(),
                reqwest::StatusCode::SERVICE_UNAVAILABLE
            );
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires STRAVIA_TEST_PG_BIN with PostgreSQL 18"]
    async fn restart_after_cancel_never_restores_or_emits_downloaded() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let bin = std::env::var_os("STRAVIA_TEST_PG_BIN").expect("PG bin");
        let pg = Arc::new(crate::pg_sidecar::PgSidecarSupervisor::new(
            temp.path(),
            bin,
        ));
        pg.start().await?;
        let state = DesktopUpdateState::default();
        state
            .complete_download("1.2.0", 42, Some(42), DownloadedUpdate::TestBridge)
            .await;
        let taken = state
            .begin_install(UpdateChannel::Release)
            .await
            .expect("download ready");
        let (restart, restarted) = tokio::sync::oneshot::channel();
        use crate::pg_sidecar::update_guard::PauseForUpdate;
        let pause = pg
            .pause_with_worker(
                None,
                Some(Box::pin(async { Ok(()) })),
                Some(Box::new(move || restart.send(()).expect("restart receipt"))),
            )
            .await?;
        let failure = SidecarPause::WithPostgres(pause)
            .finish(Err("cancelled".into()))
            .await
            .expect_err("cancelled install");
        assert!(matches!(failure, InstallFailure::RestartRequired(_)));
        restarted.await?;
        let message = state
            .report_failed_install(Some(taken), failure, |_| {
                panic!("must not emit retry state")
            })
            .await;
        assert!(message.contains("restarting"));
        assert_eq!(state.snapshot().await.phase, DesktopUpdatePhase::Installing);
        assert!(state.inner.lock().await.downloaded.is_none());
        assert!(
            matches!(state.begin_install(UpdateChannel::Release).await, Err(e) if e.contains("ready to install"))
        );
        Ok(())
    }

    #[tokio::test]
    async fn failed_install_restores_downloaded_package_for_retry_without_blocking_snapshot() {
        let state = DesktopUpdateState::default();
        assert!(state.begin_download("1.2.0").await.unwrap().is_none());
        state
            .complete_download("1.2.0", 42, Some(42), DownloadedUpdate::TestBridge)
            .await;

        let taken = state.begin_install(UpdateChannel::Release).await.unwrap();
        assert_eq!(state.snapshot().await.phase, DesktopUpdatePhase::Installing);

        state
            .restore_failed_install(Some(taken), "user cancelled authorization".to_string())
            .await;
        let restored = state.snapshot().await;
        assert_eq!(restored.phase, DesktopUpdatePhase::Downloaded);
        assert_eq!(
            restored.error.as_deref(),
            Some("user cancelled authorization")
        );

        assert!(state.begin_install(UpdateChannel::Release).await.is_ok());
    }
}
