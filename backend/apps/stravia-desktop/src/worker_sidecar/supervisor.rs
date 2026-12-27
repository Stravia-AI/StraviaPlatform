use std::{
    fs, io,
    path::PathBuf,
    pin::Pin,
    process::ExitStatus,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use stravia_admin::GatewayAdminExt;

use async_trait::async_trait;
use parking_lot::RwLock;
use serde::Serialize;
use stravia_admin::updates::UpdateChannel;
use stravia_core::{
    Gateway,
    config::SystemProxySource,
    error::ResourceBlocker,
    outbound_proxy::{ResolvedOutboundProxy, update_proxy_mode},
};
use stravia_worker::{
    CreateManagedSidecarWorker, UpdateWorker, WorkerEvent, WorkerListFilter,
    WorkerRuntimeConnectionState, WorkerRuntimeView,
};
use stravia_worker_contract::{DeploymentMode, RedactedSecret, WorkerAdminState};
use tauri::Emitter;
use tokio::{
    process::Command,
    sync::{broadcast, mpsc, oneshot},
};

use crate::desktop_gateway_runtime::{DesktopGatewayRuntime, DesktopPreferenceStore};

use super::{
    DEFAULT_BACKOFF_SCHEDULE, DEFAULT_MAX_CONSECUTIVE_CRASHES, DEFAULT_SHUTDOWN_DRAIN_TIMEOUT,
    DESKTOP_WORKER_STATE_CHANGED_EVENT, DesktopWorkerError, DesktopWorkerOperationProgress,
    DesktopWorkerProcessState, DesktopWorkerState, SIDECAR_EXIT_CONFIG_OR_PERMISSION,
    SIDECAR_EXIT_CREDENTIAL_REVOKED, SIDECAR_EXIT_OK, SIDECAR_EXIT_PROTOCOL_INCOMPATIBLE,
    SIDECAR_EXIT_RECOVERABLE, WorkerCoreProvider, WorkerLayout,
    distribution::{
        CoreUpdateDrainMode, DesktopWorkerCoreInstallResult, DesktopWorkerCoreUpdateCheck,
        LazyDownloadCoreProvider, OfflinePackageImportRequest, OfflinePackageImportResult,
        OfflinePackageKind, ProgressEmitter, StagedCoreRelease, WorkerDistributionConfig,
        WorkerDistributionService,
    },
    process_tree::ManagedProcessTree,
    storage::{
        DiskSpaceChecker, MigrationTransferOptions, SystemDiskSpaceChecker, TransferOutcome,
        WorkerStoragePurgeScope, compute_disk_usage_breakdown, directory_size_bytes,
        execute_scoped_purge, remove_migration_source, rollback_migration_target,
        transfer_runtime_root, validate_migration_target,
    },
};

#[async_trait]
pub(crate) trait SidecarHostBridge: Send + Sync {
    async fn ensure_managed_sidecar_worker_id(&self) -> anyhow::Result<String>;
    fn issue_bootstrap_token(&self, worker_id: &str) -> anyhow::Result<RedactedSecret>;
    fn clear_bootstrap_token(&self, worker_id: &str);
    fn current_platform_port(&self) -> u16;
    async fn notify_worker_draining(&self, worker_id: &str, reason: &str);
    async fn notify_server_going_away(&self, worker_id: &str, reason: &str);
    async fn disconnect_managed_sidecar(&self, worker_id: &str, reason: &str);
    fn subscribe_worker_events(&self) -> broadcast::Receiver<WorkerEvent>;
    async fn active_task_count(&self, worker_id: &str) -> usize;
    async fn current_update_channel(&self) -> UpdateChannel;
    async fn resolve_outbound_proxy(&self) -> Result<ResolvedOutboundProxy, String>;
    async fn find_storage_purge_blockers(&self) -> anyhow::Result<Vec<ResourceBlocker>> {
        Ok(Vec::new())
    }
}

pub(crate) struct GatewaySidecarHostBridge {
    gateway: Gateway,
    runtime: Arc<DesktopGatewayRuntime>,
}

impl GatewaySidecarHostBridge {
    pub(crate) fn new(gateway: Gateway, runtime: Arc<DesktopGatewayRuntime>) -> Self {
        Self { gateway, runtime }
    }
}

#[async_trait]
impl SidecarHostBridge for GatewaySidecarHostBridge {
    async fn ensure_managed_sidecar_worker_id(&self) -> anyhow::Result<String> {
        let record = self
            .gateway
            .storage
            .workers()
            .get_or_create_managed_sidecar(CreateManagedSidecarWorker::default())
            .await?;
        if record.admin_state == WorkerAdminState::Disabled {
            self.gateway
                .storage
                .workers()
                .update_worker(
                    &record.id,
                    UpdateWorker {
                        admin_state: Some(WorkerAdminState::Active),
                        ..Default::default()
                    },
                )
                .await?;
        }
        Ok(record.id)
    }

    fn issue_bootstrap_token(&self, worker_id: &str) -> anyhow::Result<RedactedSecret> {
        self.gateway.sidecar_bootstrap().issue_for_worker(worker_id)
    }

    fn clear_bootstrap_token(&self, worker_id: &str) {
        let _ = self.gateway.sidecar_bootstrap().clear_for_worker(worker_id);
    }

    fn current_platform_port(&self) -> u16 {
        self.runtime.current_port()
    }

    async fn notify_worker_draining(&self, worker_id: &str, reason: &str) {
        if let Err(error) = self
            .gateway
            .worker_control_plane()
            .send_drain_notice(worker_id, true, Some(reason.to_string()))
            .await
        {
            tracing::debug!(%worker_id, %error, "failed to send worker drain notice");
        }
    }

    async fn notify_server_going_away(&self, worker_id: &str, reason: &str) {
        let registry = self.gateway.worker_control_plane();
        registry
            .broadcast_server_going_away(0, Some(reason.to_string()))
            .await;
        if let Err(error) = registry
            .send_drain_notice(worker_id, true, Some(reason.to_string()))
            .await
        {
            tracing::debug!(%worker_id, %error, "failed to send worker drain notice during server going away");
        }
    }

    async fn disconnect_managed_sidecar(&self, worker_id: &str, reason: &str) {
        if let Err(error) = self
            .gateway
            .storage
            .workers()
            .update_worker(
                worker_id,
                UpdateWorker {
                    admin_state: Some(WorkerAdminState::Disabled),
                    ..Default::default()
                },
            )
            .await
        {
            tracing::warn!(%worker_id, %error, "failed to mark managed sidecar worker disabled");
        }
        if let Err(error) = self
            .gateway
            .worker_control_plane()
            .disconnect_worker(worker_id, Some(reason.to_string()))
            .await
        {
            tracing::warn!(
                %worker_id,
                %error,
                "failed to disconnect managed sidecar worker from registry"
            );
        }
    }

    fn subscribe_worker_events(&self) -> broadcast::Receiver<WorkerEvent> {
        self.gateway.worker_control_plane().subscribe_events()
    }

    async fn active_task_count(&self, worker_id: &str) -> usize {
        let registry = self.gateway.worker_control_plane();
        if let Some(snapshot) = registry.worker_runtime_state(worker_id) {
            snapshot.active_task_ids.len()
                + snapshot.active_component_job_ids.len()
                + snapshot.active_download_job_ids.len()
        } else {
            0
        }
    }

    async fn current_update_channel(&self) -> UpdateChannel {
        self.gateway
            .admin()
            .get_update_status()
            .await
            .map(|status| status.channel)
            .unwrap_or(UpdateChannel::Release)
    }

    async fn resolve_outbound_proxy(&self) -> Result<ResolvedOutboundProxy, String> {
        let settings = self.gateway.storage.settings();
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
    async fn find_storage_purge_blockers(&self) -> anyhow::Result<Vec<ResourceBlocker>> {
        find_gateway_managed_sidecar_blockers(&self.gateway).await
    }
}

/// Queries `model_backends` route references and `Gateway::worker_delete_guard()` for
/// the local `managed_sidecar` worker, matching `admin/workers.rs::delete_worker`.
pub(crate) async fn find_gateway_managed_sidecar_blockers(
    gateway: &Gateway,
) -> anyhow::Result<Vec<ResourceBlocker>> {
    let workers = gateway
        .storage
        .workers()
        .list_workers(WorkerListFilter {
            deployment_mode: Some(DeploymentMode::ManagedSidecar),
            ..Default::default()
        })
        .await?;
    let Some(worker) = workers.into_iter().next() else {
        return Ok(Vec::new());
    };
    let mut blockers = gateway
        .storage
        .workers()
        .find_worker_delete_blockers(&worker.id)
        .await?;
    blockers.extend(
        gateway
            .worker_delete_guard()
            .check_delete(&worker.id)
            .await?,
    );
    Ok(blockers)
}

pub(crate) trait StateEventSink: Send + Sync {
    fn emit_state_changed(&self, state: &DesktopWorkerState);
}

pub(crate) struct TauriWorkerEventSink {
    app: tauri::AppHandle,
}

impl TauriWorkerEventSink {
    pub(crate) fn new(app: tauri::AppHandle) -> Self {
        Self { app }
    }
}

impl StateEventSink for TauriWorkerEventSink {
    fn emit_state_changed(&self, state: &DesktopWorkerState) {
        if let Err(error) = self.app.emit(DESKTOP_WORKER_STATE_CHANGED_EVENT, state) {
            tracing::debug!(%error, "failed to emit desktop-worker-state-changed event");
        }
    }
}

pub(crate) const DEFAULT_HEALTHY_STABILITY_WINDOW: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
pub(crate) struct SupervisorConfig {
    pub default_runtime_root: PathBuf,
    pub state_dir: PathBuf,
    pub backoff_schedule: Vec<Duration>,
    pub max_consecutive_crashes: u32,
    pub shutdown_drain_timeout: Duration,
    pub healthy_stability_window: Duration,
    pub distribution: WorkerDistributionConfig,
}

impl SupervisorConfig {
    #[cfg(test)]
    pub(crate) fn new(default_runtime_root: PathBuf, state_dir: PathBuf) -> Self {
        Self::with_updater(default_runtime_root, state_dir, None)
    }

    fn with_updater(
        default_runtime_root: PathBuf,
        state_dir: PathBuf,
        updater_url: Option<&str>,
    ) -> Self {
        Self {
            default_runtime_root,
            state_dir,
            backoff_schedule: DEFAULT_BACKOFF_SCHEDULE.to_vec(),
            max_consecutive_crashes: DEFAULT_MAX_CONSECUTIVE_CRASHES,
            shutdown_drain_timeout: DEFAULT_SHUTDOWN_DRAIN_TIMEOUT,
            healthy_stability_window: DEFAULT_HEALTHY_STABILITY_WINDOW,
            distribution: WorkerDistributionConfig::from_updater_url(updater_url),
        }
    }
}

#[derive(Serialize)]
struct SidecarBootstrapFrame<'a> {
    op: &'static str,
    worker_id: &'a str,
    bootstrap_token: &'a RedactedSecret,
    platform_url: &'a str,
}

#[derive(Serialize)]
struct SidecarReconnectFrame<'a> {
    op: &'static str,
    platform_url: &'a str,
}

#[derive(Serialize)]
struct SidecarShutdownFrame<'a> {
    op: &'static str,
    reason: &'a str,
}

#[derive(Clone, Copy, Debug)]
struct MigrationSuspendState {
    was_enabled: bool,
}

enum SupervisorCommand {
    Enable {
        reply: oneshot::Sender<Result<DesktopWorkerState, DesktopWorkerError>>,
    },
    Disable {
        reply: oneshot::Sender<Result<DesktopWorkerState, DesktopWorkerError>>,
    },
    Restart {
        reply: oneshot::Sender<Result<DesktopWorkerState, DesktopWorkerError>>,
    },
    AutoStartIfEnabled {
        reply: oneshot::Sender<Result<DesktopWorkerState, DesktopWorkerError>>,
    },
    InstallStagedCore {
        staged: StagedCoreRelease,
        drain_mode: CoreUpdateDrainMode,
        reply: oneshot::Sender<Result<DesktopWorkerCoreInstallResult, DesktopWorkerError>>,
    },
    PauseForMigration {
        reply: oneshot::Sender<MigrationSuspendState>,
    },
    FinishMigration {
        restart_if_enabled: bool,
        reply: oneshot::Sender<Result<DesktopWorkerState, DesktopWorkerError>>,
    },
    ImportLlama {
        request: OfflinePackageImportRequest,
        guard: StorageOpGuard,
        reply: oneshot::Sender<Result<OfflinePackageImportResult, DesktopWorkerError>>,
    },
    Purge {
        scopes: Vec<WorkerStoragePurgeScope>,
        force_with_references: bool,
        guard: StorageOpGuard,
        reply: oneshot::Sender<Result<DesktopWorkerState, DesktopWorkerError>>,
    },
    PortSwitched {
        port: u16,
    },
    #[cfg(any(test, all(windows, not(feature = "desktop-e2e"))))]
    PauseForUpdate {
        reply: oneshot::Sender<oneshot::Sender<UpdateDecision>>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

/// 仅在 Windows 安装器尝试接管期间持有。释放时恢复命令处理和原有退避计时。
#[cfg(any(test, all(windows, not(feature = "desktop-e2e"))))]
pub(crate) struct UpdatePause {
    _storage: StorageOpGuard,
    decision: oneshot::Sender<UpdateDecision>,
}

#[cfg(any(test, all(windows, not(feature = "desktop-e2e"))))]
enum UpdateDecision {
    Commit,
    Resume(oneshot::Sender<bool>),
}

#[cfg(any(test, all(windows, not(feature = "desktop-e2e"))))]
impl UpdatePause {
    pub(crate) fn commit(self) {
        // 交接后 actor 退出；即使安装器意外返回，也不能再次打开程序文件。
        let _ = self.decision.send(UpdateDecision::Commit);
    }

    pub(crate) async fn rollback(self) -> anyhow::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.decision
            .send(UpdateDecision::Resume(tx))
            .map_err(|_| anyhow::anyhow!("worker supervisor unavailable"))?;
        anyhow::ensure!(rx.await?, "desktop Worker failed to restart after update");
        Ok(())
    }
}

struct StorageOpGuard {
    flag: Arc<AtomicBool>,
}

impl StorageOpGuard {
    fn try_acquire(flag: &Arc<AtomicBool>) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self {
                flag: Arc::clone(flag),
            })
    }
}

impl Drop for StorageOpGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

pub(crate) struct DesktopWorkerSupervisor {
    cmd_tx: mpsc::UnboundedSender<SupervisorCommand>,
    state: Arc<RwLock<DesktopWorkerState>>,
    preferences: Arc<dyn DesktopPreferenceStore>,
    host_bridge: Arc<dyn SidecarHostBridge>,
    event_sink: Arc<dyn StateEventSink>,
    distribution: WorkerDistributionService,
    disk_space_checker: Arc<dyn DiskSpaceChecker>,
    storage_op_in_progress: Arc<AtomicBool>,
    default_runtime_root: PathBuf,
    state_dir: PathBuf,
}

impl DesktopWorkerSupervisor {
    pub(crate) fn new_for_desktop(
        app: tauri::AppHandle,
        gateway: Gateway,
        runtime: Arc<DesktopGatewayRuntime>,
        preferences: Arc<dyn DesktopPreferenceStore>,
        default_runtime_root: PathBuf,
        state_dir: PathBuf,
        updater_url: Option<&str>,
    ) -> Arc<Self> {
        let config = SupervisorConfig::with_updater(default_runtime_root, state_dir, updater_url);
        let host_bridge = Arc::new(GatewaySidecarHostBridge::new(gateway, runtime));
        let event_sink = Arc::new(TauriWorkerEventSink::new(app));
        Self::new_with_lazy_distribution(config, preferences, host_bridge, event_sink)
    }

    pub(crate) fn new_with_lazy_distribution(
        config: SupervisorConfig,
        preferences: Arc<dyn DesktopPreferenceStore>,
        host_bridge: Arc<dyn SidecarHostBridge>,
        event_sink: Arc<dyn StateEventSink>,
    ) -> Arc<Self> {
        let state = Self::build_initial_state(&config, preferences.as_ref());
        let distribution = WorkerDistributionService::new(config.distribution.clone());
        let core_provider: Arc<dyn WorkerCoreProvider> = Arc::new(LazyDownloadCoreProvider::new(
            distribution.clone(),
            Arc::clone(&host_bridge),
            Arc::clone(&state),
            Arc::clone(&event_sink),
        ));
        Self::spawn_with_state(
            config,
            preferences,
            host_bridge,
            core_provider,
            event_sink,
            Arc::new(SystemDiskSpaceChecker),
            state,
        )
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn new_with_components(
        config: SupervisorConfig,
        preferences: Arc<dyn DesktopPreferenceStore>,
        host_bridge: Arc<dyn SidecarHostBridge>,
        core_provider: Arc<dyn WorkerCoreProvider>,
        event_sink: Arc<dyn StateEventSink>,
    ) -> Arc<Self> {
        Self::new_with_storage_components(
            config,
            preferences,
            host_bridge,
            core_provider,
            event_sink,
            Arc::new(SystemDiskSpaceChecker),
        )
    }

    pub(crate) fn new_with_storage_components(
        config: SupervisorConfig,
        preferences: Arc<dyn DesktopPreferenceStore>,
        host_bridge: Arc<dyn SidecarHostBridge>,
        core_provider: Arc<dyn WorkerCoreProvider>,
        event_sink: Arc<dyn StateEventSink>,
        disk_space_checker: Arc<dyn DiskSpaceChecker>,
    ) -> Arc<Self> {
        let state = Self::build_initial_state(&config, preferences.as_ref());
        Self::spawn_with_state(
            config,
            preferences,
            host_bridge,
            core_provider,
            event_sink,
            disk_space_checker,
            state,
        )
    }

    fn build_initial_state(
        config: &SupervisorConfig,
        preferences: &dyn DesktopPreferenceStore,
    ) -> Arc<RwLock<DesktopWorkerState>> {
        let prefs = preferences.load().unwrap_or_default();
        let runtime_root = prefs
            .worker_runtime_root
            .unwrap_or_else(|| config.default_runtime_root.clone());
        let layout = WorkerLayout::new(runtime_root, config.state_dir.clone());
        let installed_core_version = layout
            .read_active_binary()
            .ok()
            .flatten()
            .map(|binary| binary.version);
        let disk_usage_breakdown = compute_disk_usage_breakdown(&layout);

        Arc::new(RwLock::new(DesktopWorkerState {
            enabled: prefs.worker_enabled,
            process_state: DesktopWorkerProcessState::Stopped,
            worker_id: None,
            installed_core_version,
            runtime_root: layout.runtime_root().to_string_lossy().into_owned(),
            disk_usage_breakdown,
            last_exit_error: None,
            log_path: layout.log_file_path().to_string_lossy().into_owned(),
            consecutive_crash_count: 0,
            operation_progress: None,
        }))
    }

    fn spawn_with_state(
        config: SupervisorConfig,
        preferences: Arc<dyn DesktopPreferenceStore>,
        host_bridge: Arc<dyn SidecarHostBridge>,
        core_provider: Arc<dyn WorkerCoreProvider>,
        event_sink: Arc<dyn StateEventSink>,
        disk_space_checker: Arc<dyn DiskSpaceChecker>,
        state: Arc<RwLock<DesktopWorkerState>>,
    ) -> Arc<Self> {
        let distribution = WorkerDistributionService::new(config.distribution.clone());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let initial_port = host_bridge.current_platform_port();

        let worker_events_rx = Some(host_bridge.subscribe_worker_events());
        let actor = SupervisorActor {
            config: config.clone(),
            preferences: Arc::clone(&preferences),
            host_bridge: Arc::clone(&host_bridge),
            core_provider,
            event_sink: Arc::clone(&event_sink),
            state: Arc::clone(&state),
            cmd_rx,
            active_child: None,
            active_worker_id: None,
            current_port: initial_port,
            pending_backoff: None,
            pending_stability_reset: None,
            worker_events_rx,
        };
        tokio::spawn(actor.run());

        Arc::new(Self {
            cmd_tx,
            state,
            preferences,
            host_bridge,
            event_sink,
            distribution,
            disk_space_checker,
            storage_op_in_progress: Arc::new(AtomicBool::new(false)),
            default_runtime_root: config.default_runtime_root,
            state_dir: config.state_dir,
        })
    }

    pub(crate) fn state(&self) -> DesktopWorkerState {
        let breakdown = compute_disk_usage_breakdown(&self.layout());
        let mut guard = self.state.write();
        guard.disk_usage_breakdown = breakdown;
        guard.clone()
    }

    pub(crate) fn layout(&self) -> WorkerLayout {
        let runtime_root = self
            .preferences
            .load()
            .ok()
            .and_then(|prefs| prefs.worker_runtime_root)
            .unwrap_or_else(|| self.default_runtime_root.clone());
        WorkerLayout::new(runtime_root, self.state_dir.clone())
    }

    pub(crate) async fn auto_start_if_enabled(
        &self,
    ) -> Result<DesktopWorkerState, DesktopWorkerError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SupervisorCommand::AutoStartIfEnabled { reply: reply_tx })
            .map_err(|_| DesktopWorkerError::supervisor_unavailable())?;
        reply_rx
            .await
            .map_err(|_| DesktopWorkerError::supervisor_unavailable())?
    }

    pub(crate) async fn enable(&self) -> Result<DesktopWorkerState, DesktopWorkerError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SupervisorCommand::Enable { reply: reply_tx })
            .map_err(|_| DesktopWorkerError::supervisor_unavailable())?;
        reply_rx
            .await
            .map_err(|_| DesktopWorkerError::supervisor_unavailable())?
    }

    pub(crate) async fn disable(&self) -> Result<DesktopWorkerState, DesktopWorkerError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SupervisorCommand::Disable { reply: reply_tx })
            .map_err(|_| DesktopWorkerError::supervisor_unavailable())?;
        reply_rx
            .await
            .map_err(|_| DesktopWorkerError::supervisor_unavailable())?
    }

    pub(crate) async fn restart(&self) -> Result<DesktopWorkerState, DesktopWorkerError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SupervisorCommand::Restart { reply: reply_tx })
            .map_err(|_| DesktopWorkerError::supervisor_unavailable())?;
        reply_rx
            .await
            .map_err(|_| DesktopWorkerError::supervisor_unavailable())?
    }

    pub(crate) async fn check_core_update(
        &self,
    ) -> Result<DesktopWorkerCoreUpdateCheck, DesktopWorkerError> {
        let layout = self.layout();
        let channel = self.host_bridge.current_update_channel().await;
        let proxy = self
            .host_bridge
            .resolve_outbound_proxy()
            .await
            .map_err(DesktopWorkerError::update_check_failed)?;
        self.distribution
            .check_core_update(&layout, channel, &proxy)
            .await
    }

    pub(crate) async fn install_core_update(
        &self,
        drain_mode: CoreUpdateDrainMode,
    ) -> Result<DesktopWorkerCoreInstallResult, DesktopWorkerError> {
        let _guard = StorageOpGuard::try_acquire(&self.storage_op_in_progress)
            .ok_or_else(DesktopWorkerError::migration_in_progress)?;

        let layout = self.layout();
        let channel = self.host_bridge.current_update_channel().await;
        let proxy = self
            .host_bridge
            .resolve_outbound_proxy()
            .await
            .map_err(DesktopWorkerError::download_failed)?;
        let progress = ProgressEmitter::new(Arc::clone(&self.state), Arc::clone(&self.event_sink));
        let staged = self
            .distribution
            .download_and_stage_core(&layout, channel, &proxy, &progress)
            .await?;

        self.apply_staged_core(staged, drain_mode).await
    }

    pub(crate) async fn import_offline_package(
        &self,
        request: OfflinePackageImportRequest,
    ) -> Result<OfflinePackageImportResult, DesktopWorkerError> {
        let _guard = StorageOpGuard::try_acquire(&self.storage_op_in_progress)
            .ok_or_else(DesktopWorkerError::migration_in_progress)?;

        let layout = self.layout();
        let progress = ProgressEmitter::new(Arc::clone(&self.state), Arc::clone(&self.event_sink));

        match request.package_kind {
            OfflinePackageKind::WorkerCore => {
                let distribution = self.distribution.clone();
                let req_clone = request.clone();
                let layout_clone = layout.clone();
                let state_clone = Arc::clone(&self.state);
                let sink_clone = Arc::clone(&self.event_sink);
                let (staged, provenance) = tokio::task::spawn_blocking(move || {
                    let progress = ProgressEmitter::new(state_clone, sink_clone);
                    distribution.stage_offline_core_package(&layout_clone, &req_clone, &progress)
                })
                .await
                .map_err(|err| DesktopWorkerError::invalid_archive(err.to_string()))??;

                let install_dir = staged.version_dir.to_string_lossy().into_owned();
                let version = staged.pointer.version.clone();
                let core_install = self.apply_staged_core(staged, request.drain_mode).await?;

                Ok(OfflinePackageImportResult {
                    package_kind: OfflinePackageKind::WorkerCore,
                    version,
                    variant: None,
                    install_dir,
                    provenance,
                    core_install: Some(core_install),
                })
            }
            OfflinePackageKind::EngineLlama => {
                let (reply, result) = oneshot::channel();
                self.cmd_tx
                    .send(SupervisorCommand::ImportLlama {
                        request,
                        guard: _guard,
                        reply,
                    })
                    .map_err(|_| DesktopWorkerError::supervisor_unavailable())?;
                result
                    .await
                    .map_err(|_| DesktopWorkerError::supervisor_unavailable())?
            }
            OfflinePackageKind::IrisBundle | OfflinePackageKind::EngineAudio => {
                let distribution = self.distribution.clone();
                tokio::task::spawn_blocking(move || {
                    distribution.import_offline_component(&layout, &request, &progress)
                })
                .await
                .map_err(|err| DesktopWorkerError::invalid_archive(err.to_string()))?
            }
        }
    }

    async fn apply_staged_core(
        &self,
        staged: StagedCoreRelease,
        drain_mode: CoreUpdateDrainMode,
    ) -> Result<DesktopWorkerCoreInstallResult, DesktopWorkerError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SupervisorCommand::InstallStagedCore {
                staged,
                drain_mode,
                reply: reply_tx,
            })
            .map_err(|_| DesktopWorkerError::supervisor_unavailable())?;
        reply_rx
            .await
            .map_err(|_| DesktopWorkerError::supervisor_unavailable())?
    }

    pub(crate) async fn migrate_runtime_root(
        &self,
        target_path: &str,
    ) -> Result<DesktopWorkerState, DesktopWorkerError> {
        self.migrate_runtime_root_with_options(target_path, MigrationTransferOptions::default())
            .await
    }

    pub(crate) async fn migrate_runtime_root_with_options(
        &self,
        target_path: &str,
        options: MigrationTransferOptions,
    ) -> Result<DesktopWorkerState, DesktopWorkerError> {
        let _guard = StorageOpGuard::try_acquire(&self.storage_op_in_progress)
            .ok_or_else(DesktopWorkerError::migration_in_progress)?;

        let source = self.layout().runtime_root().to_path_buf();
        let validated = validate_migration_target(&source, target_path)?;

        // Pre-check target disk space BEFORE stopping the sidecar.
        let required_bytes = {
            let src = source.clone();
            tokio::task::spawn_blocking(move || directory_size_bytes(&src))
                .await
                .map_err(|err| DesktopWorkerError::migration_failed(err.to_string()))?
        };
        let available_bytes = self
            .disk_space_checker
            .available_bytes(&validated.probe_dir)
            .map_err(|err| {
                DesktopWorkerError::migration_failed(format!(
                    "Failed to inspect free disk space for {}: {err}",
                    validated.probe_dir.display()
                ))
            })?;
        if available_bytes < required_bytes {
            return Err(DesktopWorkerError::insufficient_disk_space(
                required_bytes,
                available_bytes,
            ));
        }

        // Gracefully stop sidecar (remembering whether it was enabled).
        let (pause_tx, pause_rx) = oneshot::channel();
        self.cmd_tx
            .send(SupervisorCommand::PauseForMigration { reply: pause_tx })
            .map_err(|_| DesktopWorkerError::supervisor_unavailable())?;
        let suspend = pause_rx
            .await
            .map_err(|_| DesktopWorkerError::supervisor_unavailable())?;

        // Run transfer on blocking thread pool while emitting progress events.
        let state_arc = Arc::clone(&self.state);
        let event_sink = Arc::clone(&self.event_sink);
        let source_for_transfer = source.clone();
        let validated_for_transfer = validated.clone();
        let transfer_result = tokio::task::spawn_blocking(move || {
            transfer_runtime_root(
                &source_for_transfer,
                &validated_for_transfer,
                &options,
                |progress| {
                    let snapshot = {
                        let mut guard = state_arc.write();
                        guard.operation_progress = Some(progress);
                        guard.clone()
                    };
                    event_sink.emit_state_changed(&snapshot);
                },
            )
        })
        .await
        .map_err(|err| DesktopWorkerError::migration_failed(err.to_string()))
        .and_then(|res| res);

        let outcome = match transfer_result {
            Ok(outcome) => outcome,
            Err(err) => {
                let rollback_validated = validated.clone();
                if let Err(join_err) = tokio::task::spawn_blocking(move || {
                    rollback_migration_target(&rollback_validated);
                })
                .await
                {
                    tracing::warn!(error = %join_err, "migration target rollback task failed");
                }
                if let Err(finish_err) = self.finish_migration(suspend.was_enabled).await {
                    tracing::warn!(error = %finish_err, "failed to resume supervisor after migration error");
                }
                return Err(err);
            }
        };

        // Persist new runtime_root preference before removing source on cross-FS copy.
        if let Err(pref_err) = self
            .preferences
            .save_worker_runtime_root(Some(&validated.target_path))
        {
            let rollback_source = source.clone();
            let rollback_validated = validated.clone();
            if let Err(join_err) = tokio::task::spawn_blocking(move || match outcome {
                TransferOutcome::Renamed => {
                    if let Err(rename_err) =
                        std::fs::rename(&rollback_validated.target_path, &rollback_source)
                    {
                        tracing::warn!(
                            target = %rollback_validated.target_path.display(),
                            source = %rollback_source.display(),
                            error = %rename_err,
                            "failed to rename runtime root back after preference save error"
                        );
                    }
                    if rollback_validated.target_existed_empty
                        && let Err(create_err) =
                            std::fs::create_dir_all(&rollback_validated.target_path)
                    {
                        tracing::warn!(
                            target = %rollback_validated.target_path.display(),
                            error = %create_err,
                            "failed to recreate empty target directory after preference rollback"
                        );
                    }
                }
                TransferOutcome::CopiedAndVerified | TransferOutcome::EmptySourceCreated => {
                    rollback_migration_target(&rollback_validated);
                }
            })
            .await
            {
                tracing::warn!(error = %join_err, "preference rollback task failed");
            }
            if let Err(finish_err) = self.finish_migration(suspend.was_enabled).await {
                tracing::warn!(error = %finish_err, "failed to resume supervisor after preference rollback");
            }
            return Err(DesktopWorkerError::preference_save_failed(pref_err));
        }

        if outcome == TransferOutcome::CopiedAndVerified {
            let source_to_remove = source.clone();
            let remove_result =
                tokio::task::spawn_blocking(move || remove_migration_source(&source_to_remove))
                    .await
                    .map_err(|err| DesktopWorkerError::migration_failed(err.to_string()))
                    .and_then(|res| res);
            if let Err(err) = remove_result {
                if let Err(finish_err) = self.finish_migration(suspend.was_enabled).await {
                    tracing::warn!(error = %finish_err, "failed to resume supervisor after source cleanup error");
                }
                return Err(err);
            }
        }

        self.finish_migration(suspend.was_enabled).await
    }

    async fn finish_migration(
        &self,
        restart_if_enabled: bool,
    ) -> Result<DesktopWorkerState, DesktopWorkerError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SupervisorCommand::FinishMigration {
                restart_if_enabled,
                reply: reply_tx,
            })
            .map_err(|_| DesktopWorkerError::supervisor_unavailable())?;
        reply_rx
            .await
            .map_err(|_| DesktopWorkerError::supervisor_unavailable())?
    }

    pub(crate) async fn purge_storage(
        &self,
        scopes: Vec<WorkerStoragePurgeScope>,
        force_with_references: bool,
    ) -> Result<DesktopWorkerState, DesktopWorkerError> {
        let _guard = StorageOpGuard::try_acquire(&self.storage_op_in_progress).ok_or_else(|| {
            DesktopWorkerError::worker_must_be_stopped(
                "Cannot purge worker storage while a runtime root migration or storage operation is in progress.",
            )
        })?;

        if scopes.is_empty() {
            return Err(DesktopWorkerError::invalid_purge_scope(
                "At least one storage scope must be selected for purge.",
            ));
        }

        let (reply, result) = oneshot::channel();
        self.cmd_tx
            .send(SupervisorCommand::Purge {
                scopes,
                force_with_references,
                guard: _guard,
                reply,
            })
            .map_err(|_| DesktopWorkerError::supervisor_unavailable())?;
        result
            .await
            .map_err(|_| DesktopWorkerError::supervisor_unavailable())?
    }

    pub(crate) fn notify_port_switched(&self, port: u16) {
        let _ = self.cmd_tx.send(SupervisorCommand::PortSwitched { port });
    }

    /// 互斥于核心安装、清理和迁移，等待 Worker 释放文件，再返回安装期暂停守卫。
    #[cfg(any(test, all(windows, not(feature = "desktop-e2e"))))]
    pub(crate) async fn pause_for_update(&self) -> Result<UpdatePause, DesktopWorkerError> {
        let storage = StorageOpGuard::try_acquire(&self.storage_op_in_progress)
            .ok_or_else(DesktopWorkerError::migration_in_progress)?;
        let (reply, paused) = oneshot::channel();
        self.cmd_tx
            .send(SupervisorCommand::PauseForUpdate { reply })
            .map_err(|_| DesktopWorkerError::supervisor_unavailable())?;
        Ok(UpdatePause {
            _storage: storage,
            decision: paused
                .await
                .map_err(|_| DesktopWorkerError::supervisor_unavailable())?,
        })
    }

    pub(crate) async fn shutdown(&self) {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SupervisorCommand::Shutdown { reply: reply_tx })
            .is_ok()
        {
            let _ = reply_rx.await;
        }
    }
}

struct SupervisorActor {
    config: SupervisorConfig,
    preferences: Arc<dyn DesktopPreferenceStore>,
    host_bridge: Arc<dyn SidecarHostBridge>,
    core_provider: Arc<dyn WorkerCoreProvider>,
    event_sink: Arc<dyn StateEventSink>,
    state: Arc<RwLock<DesktopWorkerState>>,
    cmd_rx: mpsc::UnboundedReceiver<SupervisorCommand>,
    active_child: Option<ManagedProcessTree>,
    active_worker_id: Option<String>,
    current_port: u16,
    pending_backoff: Option<Pin<Box<tokio::time::Sleep>>>,
    pending_stability_reset: Option<Pin<Box<tokio::time::Sleep>>>,
    worker_events_rx: Option<broadcast::Receiver<WorkerEvent>>,
}

impl SupervisorActor {
    async fn run(mut self) {
        loop {
            tokio::select! {
                cmd = self.cmd_rx.recv() => {
                    let Some(cmd) = cmd else {
                        self.stop_active_child(true, "supervisor_dropped").await;
                        break;
                    };
                    if self.handle_command(cmd).await {
                        break;
                    }
                }
                status = async {
                    match self.active_child.as_mut() {
                        Some(child) => child.wait().await,
                        None => std::future::pending().await,
                    }
                }, if self.active_child.is_some() => {
                    self.active_child = None;
                    self.pending_stability_reset = None;
                    self.handle_child_exit(status).await;
                }
                () = async {
                    match self.pending_backoff.as_mut() {
                        Some(timer) => timer.await,
                        None => std::future::pending().await,
                    }
                }, if self.pending_backoff.is_some() => {
                    self.pending_backoff = None;
                    self.handle_backoff_elapsed().await;
                }
                () = async {
                    match self.pending_stability_reset.as_mut() {
                        Some(timer) => timer.await,
                        None => std::future::pending().await,
                    }
                }, if self.pending_stability_reset.is_some() && self.active_child.is_some() => {
                    self.pending_stability_reset = None;
                    self.reset_crash_counter_on_healthy();
                }
                evt = async {
                    match self.worker_events_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                }, if self.worker_events_rx.is_some() => {
                    match evt {
                        Ok(WorkerEvent::WorkerState {
                            worker_id,
                            connection_state: WorkerRuntimeConnectionState::Online,
                            ..
                        }) if self.active_child.is_some()
                            && self.active_worker_id.as_deref() == Some(worker_id.as_str()) =>
                        {
                            self.pending_stability_reset = None;
                            self.reset_crash_counter_on_healthy();
                        }
                        Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => {
                            self.worker_events_rx = None;
                        }
                    }
                }
            }
        }
    }

    fn reset_crash_counter_on_healthy(&self) {
        if self.state.read().consecutive_crash_count > 0 {
            self.update_state(|state| {
                state.consecutive_crash_count = 0;
                state.last_exit_error = None;
            });
        }
    }

    fn current_layout(&self) -> WorkerLayout {
        let runtime_root = self
            .preferences
            .load()
            .ok()
            .and_then(|prefs| prefs.worker_runtime_root)
            .unwrap_or_else(|| self.config.default_runtime_root.clone());
        WorkerLayout::new(runtime_root, self.config.state_dir.clone())
    }

    fn update_state<F>(&self, mutate: F) -> DesktopWorkerState
    where
        F: FnOnce(&mut DesktopWorkerState),
    {
        let snapshot = {
            let mut guard = self.state.write();
            mutate(&mut guard);
            guard.clone()
        };
        self.event_sink.emit_state_changed(&snapshot);
        snapshot
    }

    fn snapshot(&self) -> DesktopWorkerState {
        self.state.read().clone()
    }

    fn stopped_layout(&self) -> Result<WorkerLayout, DesktopWorkerError> {
        let state = self.snapshot();
        if state.enabled
            || state.process_state != DesktopWorkerProcessState::Stopped
            || self.active_child.is_some()
            || self.pending_backoff.is_some()
        {
            return Err(DesktopWorkerError::worker_must_be_stopped(
                "Disable the desktop worker and wait until it stops before changing offline storage.",
            ));
        }
        Ok(self.current_layout())
    }

    // 停机检查、引用检查与清理必须在同一条 actor 命令内，不能让启用请求插入其间。
    async fn purge_stopped_storage(
        &self,
        scopes: Vec<WorkerStoragePurgeScope>,
        force_with_references: bool,
    ) -> Result<DesktopWorkerState, DesktopWorkerError> {
        let layout = self.stopped_layout()?;
        if !force_with_references {
            let blockers = self
                .host_bridge
                .find_storage_purge_blockers()
                .await
                .map_err(|err| {
                    DesktopWorkerError::purge_failed(format!(
                        "Failed to evaluate worker storage references: {err}"
                    ))
                })?;
            if !blockers.is_empty() {
                return Err(DesktopWorkerError::resource_in_use(
                    "Cannot purge desktop worker storage while this local worker is still referenced by routes or extensions.",
                    blockers,
                ));
            }
        }
        let (installed_core_version, disk_usage_breakdown) =
            tokio::task::spawn_blocking(move || {
                execute_scoped_purge(&layout, &scopes)?;
                let version = layout.read_active_binary()?.map(|binary| binary.version);
                Ok::<_, DesktopWorkerError>((version, compute_disk_usage_breakdown(&layout)))
            })
            .await
            .map_err(|err| DesktopWorkerError::purge_failed(err.to_string()))??;
        Ok(self.update_state(|state| {
            state.installed_core_version = installed_core_version;
            state.disk_usage_breakdown = disk_usage_breakdown;
            state.last_exit_error = None;
            state.operation_progress = None;
        }))
    }

    async fn handle_command(&mut self, cmd: SupervisorCommand) -> bool {
        match cmd {
            SupervisorCommand::AutoStartIfEnabled { reply } => {
                let enabled = self
                    .preferences
                    .load()
                    .map(|prefs| prefs.worker_enabled)
                    .unwrap_or(false);
                if !enabled {
                    let _ = reply.send(Ok(self.snapshot()));
                    return false;
                }
                if self.active_child.is_some() {
                    let _ = reply.send(Ok(self.snapshot()));
                    return false;
                }
                let result = self.start_sidecar(false).await;
                let _ = reply.send(result);
                false
            }
            SupervisorCommand::Enable { reply } => {
                self.pending_backoff = None;
                let result = self.handle_enable().await;
                let _ = reply.send(result);
                false
            }
            SupervisorCommand::Disable { reply } => {
                self.pending_backoff = None;
                let result = self.handle_disable().await;
                let _ = reply.send(result);
                false
            }
            SupervisorCommand::Restart { reply } => {
                self.pending_backoff = None;
                let result = self.handle_restart().await;
                let _ = reply.send(result);
                false
            }
            SupervisorCommand::InstallStagedCore {
                staged,
                drain_mode,
                reply,
            } => {
                self.pending_backoff = None;
                let result = self.handle_install_staged_core(staged, drain_mode).await;
                let _ = reply.send(result);
                false
            }
            SupervisorCommand::PauseForMigration { reply } => {
                self.pending_backoff = None;
                let was_enabled = self.state.read().enabled;
                self.stop_active_child(false, "runtime_root_migration")
                    .await;
                self.clear_active_bootstrap_token();
                self.update_state(|state| {
                    state.process_state = DesktopWorkerProcessState::Stopped;
                    state.operation_progress = Some(DesktopWorkerOperationProgress {
                        kind: "migration".to_string(),
                        stage: "preparing".to_string(),
                        completed_bytes: 0,
                        total_bytes: None,
                        message: Some("Preparing runtime root migration...".to_string()),
                    });
                });
                let _ = reply.send(MigrationSuspendState { was_enabled });
                false
            }
            SupervisorCommand::FinishMigration {
                restart_if_enabled,
                reply,
            } => {
                let layout = self.current_layout();
                let installed_core_version = layout
                    .read_active_binary()
                    .ok()
                    .flatten()
                    .map(|binary| binary.version);
                let disk_usage_breakdown = compute_disk_usage_breakdown(&layout);
                let snapshot = self.update_state(|state| {
                    state.runtime_root = layout.runtime_root().to_string_lossy().into_owned();
                    state.installed_core_version = installed_core_version;
                    state.disk_usage_breakdown = disk_usage_breakdown;
                    state.operation_progress = None;
                });
                let result = if restart_if_enabled {
                    self.start_sidecar(false).await
                } else {
                    Ok(snapshot)
                };
                let _ = reply.send(result);
                false
            }
            SupervisorCommand::ImportLlama {
                request,
                guard,
                reply,
            } => {
                let result = match self.stopped_layout() {
                    Ok(layout) => {
                        let progress = ProgressEmitter::new(
                            Arc::clone(&self.state),
                            Arc::clone(&self.event_sink),
                        );
                        WorkerDistributionService::import_offline_llama(
                            &layout, &request, &progress,
                        )
                        .await
                    }
                    Err(error) => Err(error),
                };
                drop(guard);
                let _ = reply.send(result);
                false
            }
            SupervisorCommand::Purge {
                scopes,
                force_with_references,
                guard,
                reply,
            } => {
                let result = self
                    .purge_stopped_storage(scopes, force_with_references)
                    .await;
                drop(guard);
                let _ = reply.send(result);
                false
            }
            SupervisorCommand::PortSwitched { port } => {
                self.handle_port_switched(port).await;
                false
            }
            #[cfg(any(test, all(windows, not(feature = "desktop-e2e"))))]
            SupervisorCommand::PauseForUpdate { reply } => {
                let was_running = self.active_child.is_some();
                if was_running {
                    self.stop_active_child(true, "desktop_update").await;
                    self.clear_active_bootstrap_token();
                    self.update_state(|state| {
                        state.process_state = DesktopWorkerProcessState::Stopped
                    });
                }
                // 单个 actor 暂停收取命令，避免安装期间再次启动；保留原有退避截止时间。
                let (decision, outcome) = oneshot::channel();
                let ack = if reply.send(decision).is_ok() {
                    match outcome.await {
                        Ok(UpdateDecision::Commit) => return true,
                        Ok(UpdateDecision::Resume(ack)) => Some(ack),
                        Err(_) => None, // 未提交的守卫被取消，沿用原先的自动恢复语义。
                    }
                } else {
                    None
                };
                if was_running {
                    self.handle_backoff_elapsed().await;
                }
                if let Some(ack) = ack {
                    let _ = ack.send(!was_running || self.active_child.is_some());
                }
                false
            }
            SupervisorCommand::Shutdown { reply } => {
                self.pending_backoff = None;
                self.stop_active_child(true, "desktop_shutdown").await;
                self.clear_active_bootstrap_token();
                self.update_state(|state| {
                    state.process_state = DesktopWorkerProcessState::Stopped;
                });
                let _ = reply.send(());
                true
            }
        }
    }

    async fn handle_enable(&mut self) -> Result<DesktopWorkerState, DesktopWorkerError> {
        let layout = self.current_layout();
        // Verify / prepare core binary before persisting enabled = true so missing core
        // does not leave a broken auto-start flag behind.
        let _binary = self.core_provider.ensure_core_binary(&layout).await?;

        self.preferences
            .save_worker_enabled(true)
            .map_err(DesktopWorkerError::preference_save_failed)?;

        if self.active_child.is_some() {
            return Ok(self.update_state(|state| {
                state.enabled = true;
            }));
        }

        self.start_sidecar(true).await
    }

    async fn handle_disable(&mut self) -> Result<DesktopWorkerState, DesktopWorkerError> {
        self.preferences
            .save_worker_enabled(false)
            .map_err(DesktopWorkerError::preference_save_failed)?;

        let worker_id = self
            .active_worker_id
            .clone()
            .or_else(|| self.state.read().worker_id.clone());

        self.stop_active_child(false, "disabled_by_user").await;
        if let Some(worker_id) = worker_id.as_deref() {
            self.host_bridge
                .disconnect_managed_sidecar(worker_id, "disabled_by_user")
                .await;
        }
        self.clear_active_bootstrap_token();

        Ok(self.update_state(|state| {
            state.enabled = false;
            state.process_state = DesktopWorkerProcessState::Stopped;
            state.consecutive_crash_count = 0;
            state.last_exit_error = None;
        }))
    }

    async fn handle_restart(&mut self) -> Result<DesktopWorkerState, DesktopWorkerError> {
        let layout = self.current_layout();
        let _binary = self.core_provider.ensure_core_binary(&layout).await?;

        self.stop_active_child(false, "manual_restart").await;
        self.clear_active_bootstrap_token();

        self.preferences
            .save_worker_enabled(true)
            .map_err(DesktopWorkerError::preference_save_failed)?;

        self.start_sidecar(true).await
    }

    async fn handle_install_staged_core(
        &mut self,
        staged: StagedCoreRelease,
        drain_mode: CoreUpdateDrainMode,
    ) -> Result<DesktopWorkerCoreInstallResult, DesktopWorkerError> {
        let layout = self.current_layout();
        let previous_pointer = layout.read_active_pointer().ok().flatten();
        let previous_version = previous_pointer.as_ref().map(|p| p.version.clone());
        let new_version = staged.pointer.version.clone();

        let was_running = self.active_child.is_some();
        let was_enabled = self.state.read().enabled;

        if was_running {
            match drain_mode {
                CoreUpdateDrainMode::Graceful => {
                    self.drain_active_tasks_before_switch().await;
                    self.stop_active_child(false, "core_update").await;
                }
                CoreUpdateDrainMode::Force => {
                    self.force_stop_active_child().await;
                }
            }
            self.clear_active_bootstrap_token();
        }

        // Atomically replace <runtime-root>/worker-bin/active.json.
        if let Err(err) = layout.write_active_pointer(&staged.pointer) {
            staged.restore_backup();
            return Err(DesktopWorkerError::download_failed(err.to_string()));
        }

        // If sidecar was neither running nor enabled, just update installed version & GC old dir.
        if !was_running && !was_enabled {
            staged.cleanup_backup();
            let old_version_cleaned =
                cleanup_old_core_version_dir(&layout, previous_version.as_deref(), &new_version);
            let snapshot = self.update_state(|state| {
                state.installed_core_version = Some(new_version.clone());
                state.operation_progress = None;
            });
            return Ok(DesktopWorkerCoreInstallResult {
                state: snapshot,
                installed_version: new_version,
                previous_version,
                rolled_back: false,
                rollback_reason: None,
                old_version_cleaned,
            });
        }

        // Start new version and verify HelloAck liveness via WorkerControlPlane events.
        match self.start_and_verify_hello_ack(&new_version).await {
            Ok(()) => {
                staged.cleanup_backup();
                let old_version_cleaned = cleanup_old_core_version_dir(
                    &layout,
                    previous_version.as_deref(),
                    &new_version,
                );
                let snapshot = self.update_state(|state| {
                    state.installed_core_version = Some(new_version.clone());
                    state.last_exit_error = None;
                    state.consecutive_crash_count = 0;
                    state.operation_progress = None;
                });
                Ok(DesktopWorkerCoreInstallResult {
                    state: snapshot,
                    installed_version: new_version,
                    previous_version,
                    rolled_back: false,
                    rollback_reason: None,
                    old_version_cleaned,
                })
            }
            Err(failure_reason) => {
                // Ensure failed new child is completely terminated before rollback.
                self.force_stop_active_child().await;
                self.clear_active_bootstrap_token();

                // Restore any same-version directory that was moved aside before promotion.
                staged.restore_backup();

                let Some(prev) = previous_pointer else {
                    self.update_state(|state| {
                        state.process_state = DesktopWorkerProcessState::Stopped;
                        state.operation_progress = None;
                        state.last_exit_error = Some(failure_reason.clone());
                    });
                    return Err(DesktopWorkerError::core_health_check_failed(failure_reason));
                };

                // Roll back active.json to previous working version.
                layout
                    .write_active_pointer(&prev)
                    .map_err(|err| DesktopWorkerError::core_health_check_failed(err.to_string()))?;

                // Clean up the failed new version directory if distinct from the previous version
                // (and not restored from a pre-existing backup).
                if prev.version != new_version
                    && staged.replaced_backup_dir.is_none()
                    && let Ok(bad_dir) = layout.version_dir(&new_version)
                    && let Err(error) = fs::remove_dir_all(&bad_dir)
                {
                    tracing::warn!(
                        path = %bad_dir.display(),
                        %error,
                        "failed to remove failed core version directory during rollback"
                    );
                }

                // Restart the previous working version.
                let restart_res = self.start_sidecar(true).await;
                let alert = match restart_res {
                    Ok(_) => format!(
                        "Worker core update to {new_version} failed before HelloAck ({failure_reason}); automatically rolled back to {}.",
                        prev.version
                    ),
                    Err(restart_err) => format!(
                        "Worker core update to {new_version} failed before HelloAck ({failure_reason}); rolled back active.json to {}, but restarting previous version failed: {}.",
                        prev.version, restart_err.message
                    ),
                };

                let snapshot = self.update_state(|state| {
                    state.installed_core_version = Some(prev.version.clone());
                    state.operation_progress = None;
                    state.last_exit_error = Some(alert.clone());
                });

                Ok(DesktopWorkerCoreInstallResult {
                    state: snapshot,
                    installed_version: prev.version.clone(),
                    previous_version: Some(prev.version),
                    rolled_back: true,
                    rollback_reason: Some(failure_reason),
                    old_version_cleaned: false,
                })
            }
        }
    }

    async fn drain_active_tasks_before_switch(&mut self) {
        let Some(worker_id) = self.active_worker_id.clone() else {
            return;
        };

        self.update_state(|state| {
            state.process_state = DesktopWorkerProcessState::Draining;
            state.operation_progress = Some(DesktopWorkerOperationProgress {
                kind: "core_update".to_string(),
                stage: "draining".to_string(),
                completed_bytes: 0,
                total_bytes: None,
                message: Some("Draining in-flight worker tasks before core switch...".to_string()),
            });
        });

        self.host_bridge
            .notify_worker_draining(&worker_id, "core_update")
            .await;

        let mut events_rx = self.host_bridge.subscribe_worker_events();
        let deadline = tokio::time::Instant::now() + self.config.distribution.drain_timeout;

        loop {
            if self.host_bridge.active_task_count(&worker_id).await == 0 {
                break;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                tracing::warn!(
                    worker_id = %worker_id,
                    "graceful drain before core update timed out; proceeding with switch"
                );
                break;
            }
            let wait_for = (deadline - now).min(Duration::from_millis(50));
            tokio::select! {
                evt = events_rx.recv() => {
                    if let Ok(WorkerEvent::WorkerTasksChanged {
                        worker_id: evt_wid,
                        active_task_ids,
                        ..
                    }) = evt
                        && evt_wid == worker_id
                        && active_task_ids.is_empty()
                    {
                        break;
                    }
                }
                () = tokio::time::sleep(wait_for) => {}
            }
        }
    }

    async fn force_stop_active_child(&mut self) {
        self.pending_stability_reset = None;
        if let Some(mut child) = self.active_child.take() {
            child.close_stdin();
            if let Err(error) = child.force_kill_tree().await {
                tracing::warn!(%error, "failed to force-kill sidecar process tree");
            }
        }
    }

    async fn start_and_verify_hello_ack(&mut self, new_version: &str) -> Result<(), String> {
        let max_attempts = self.config.distribution.upgrade_max_start_attempts.max(1);
        let timeout = self.config.distribution.hello_ack_timeout;
        let retry_delay = self.config.distribution.upgrade_retry_delay;
        let mut last_reason = "HelloAck handshake timed out".to_string();

        self.update_state(|state| {
            state.operation_progress = Some(DesktopWorkerOperationProgress {
                kind: "core_update".to_string(),
                stage: "verifying_health".to_string(),
                completed_bytes: 0,
                total_bytes: None,
                message: Some(format!(
                    "Verifying StraviaWorker {new_version} HelloAck handshake..."
                )),
            });
        });

        for attempt in 1..=max_attempts {
            // Subscribe BEFORE spawning so a fast Online event cannot be missed.
            let mut events_rx = self.host_bridge.subscribe_worker_events();

            if let Err(err) = self.start_sidecar(true).await {
                last_reason = err.message;
                if attempt < max_attempts {
                    tokio::time::sleep(retry_delay).await;
                    continue;
                }
                return Err(last_reason);
            }

            let target_worker_id = self.active_worker_id.clone().unwrap_or_default();
            let deadline = tokio::time::sleep(timeout);
            tokio::pin!(deadline);

            let attempt_result = loop {
                tokio::select! {
                    evt = events_rx.recv() => {
                        match evt {
                            Ok(WorkerEvent::WorkerState {
                                worker_id,
                                connection_state: WorkerRuntimeConnectionState::Online,
                                ..
                            }) if worker_id == target_worker_id => {
                                break Ok(());
                            }
                            Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                            Err(broadcast::error::RecvError::Closed) => {
                                break Err((false, "worker event stream closed before HelloAck".to_string()));
                            }
                        }
                    }
                    status = async {
                        match self.active_child.as_mut() {
                            Some(child) => child.wait().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        self.active_child = None;
                        self.clear_active_bootstrap_token();
                        let code = status.ok().and_then(|s| s.code());
                        let fatal = matches!(
                            code,
                            Some(
                                SIDECAR_EXIT_CONFIG_OR_PERMISSION
                                    | SIDECAR_EXIT_PROTOCOL_INCOMPATIBLE
                                    | SIDECAR_EXIT_CREDENTIAL_REVOKED
                            )
                        );
                        let reason = match code {
                            Some(c) => format!("sidecar exited with code {c} before HelloAck"),
                            None => "sidecar terminated by signal before HelloAck".to_string(),
                        };
                        break Err((fatal, reason));
                    }
                    () = &mut deadline => {
                        break Err((
                            true,
                            format!(
                                "HelloAck handshake timed out after {}ms",
                                timeout.as_millis()
                            ),
                        ));
                    }
                }
            };

            match attempt_result {
                Ok(()) => return Ok(()),
                Err((fatal, reason)) => {
                    last_reason = reason;
                    if fatal || attempt >= max_attempts {
                        return Err(last_reason);
                    }
                    tokio::time::sleep(retry_delay).await;
                }
            }
        }

        Err(last_reason)
    }

    async fn handle_port_switched(&mut self, port: u16) {
        self.current_port = port;
        let Some(child) = self.active_child.as_mut() else {
            return;
        };
        let platform_url = format!("http://127.0.0.1:{port}");
        let frame = SidecarReconnectFrame {
            op: "reconnect",
            platform_url: &platform_url,
        };
        match serde_json::to_string(&frame) {
            Ok(line) => {
                if let Err(error) = child.write_stdin_line(&line).await {
                    tracing::warn!(port, %error, "failed to deliver reconnect frame to sidecar stdin");
                }
            }
            Err(error) => {
                tracing::warn!(port, %error, "failed to serialize sidecar reconnect frame");
            }
        }
    }

    async fn start_sidecar(
        &mut self,
        reset_crash_counter: bool,
    ) -> Result<DesktopWorkerState, DesktopWorkerError> {
        let layout = self.current_layout();
        let binary = self.core_provider.ensure_core_binary(&layout).await?;
        layout
            .ensure_state_dirs()
            .map_err(|err| DesktopWorkerError::sidecar_spawn_failed(err.to_string()))?;

        let worker_id = self
            .host_bridge
            .ensure_managed_sidecar_worker_id()
            .await
            .map_err(|err| DesktopWorkerError::sidecar_spawn_failed(err.to_string()))?;
        let bootstrap_token = self
            .host_bridge
            .issue_bootstrap_token(&worker_id)
            .map_err(|err| DesktopWorkerError::sidecar_spawn_failed(err.to_string()))?;

        self.current_port = self.host_bridge.current_platform_port();
        let platform_url = format!("http://127.0.0.1:{}", self.current_port);
        let log_path = layout.log_file_path();

        self.update_state(|state| {
            state.enabled = true;
            state.worker_id = Some(worker_id.clone());
            state.installed_core_version = Some(binary.version.clone());
            state.runtime_root = layout.runtime_root().to_string_lossy().into_owned();
            state.log_path = log_path.to_string_lossy().into_owned();
            state.process_state = DesktopWorkerProcessState::Starting;
            if reset_crash_counter {
                state.consecutive_crash_count = 0;
                state.last_exit_error = None;
            }
        });

        // Build sidecar command: NEVER pass swb_* via argv or env!
        let mut cmd = Command::new(&binary.binary_path);
        cmd.arg("run")
            .arg("--sidecar-stdin")
            .arg("--runtime-root")
            .arg(layout.runtime_root())
            .arg("--state-dir")
            .arg(layout.state_dir())
            .arg("--log-file")
            .arg(&log_path);

        let mut tree = match ManagedProcessTree::spawn(&mut cmd) {
            Ok(tree) => tree,
            Err(err) => {
                self.host_bridge.clear_bootstrap_token(&worker_id);
                let message = format!(
                    "Failed to spawn sidecar binary {}: {err}",
                    binary.binary_path.display()
                );
                self.update_state(|state| {
                    state.process_state = DesktopWorkerProcessState::Stopped;
                    state.last_exit_error = Some(message.clone());
                });
                return Err(DesktopWorkerError::sidecar_spawn_failed(message));
            }
        };

        let bootstrap_frame = SidecarBootstrapFrame {
            op: "bootstrap",
            worker_id: &worker_id,
            bootstrap_token: &bootstrap_token,
            platform_url: &platform_url,
        };
        let frame_line = serde_json::to_string(&bootstrap_frame)
            .map_err(|err| DesktopWorkerError::sidecar_spawn_failed(err.to_string()))?;

        if let Err(err) = tree.write_stdin_line(&frame_line).await {
            if err.kind() != io::ErrorKind::BrokenPipe {
                if let Err(kill_err) = tree.force_kill_tree().await {
                    tracing::warn!(
                        error = %kill_err,
                        "failed to force-kill sidecar after bootstrap stdin failure"
                    );
                }
                self.host_bridge.clear_bootstrap_token(&worker_id);
                let message = format!("Failed to write sidecar stdin bootstrap frame: {err}");
                self.update_state(|state| {
                    state.process_state = DesktopWorkerProcessState::Stopped;
                    state.last_exit_error = Some(message.clone());
                });
                return Err(DesktopWorkerError::sidecar_spawn_failed(message));
            }
            // BrokenPipe means the child exited before consuming stdin; keep the handle so
            // the supervisor loop immediately reaps its exact exit status and runs the
            // deterministic exit-code state machine.
            tracing::debug!(%err, "sidecar stdin closed during bootstrap write; deferring to exit status");
        }

        self.active_worker_id = Some(worker_id);
        self.active_child = Some(tree);
        if self.state.read().consecutive_crash_count > 0 {
            self.pending_stability_reset = Some(Box::pin(tokio::time::sleep(
                self.config.healthy_stability_window,
            )));
        } else {
            self.pending_stability_reset = None;
        }

        Ok(self.update_state(|state| {
            state.process_state = DesktopWorkerProcessState::Running;
        }))
    }

    async fn stop_active_child(&mut self, server_going_away: bool, reason: &str) {
        self.pending_stability_reset = None;
        let Some(mut child) = self.active_child.take() else {
            return;
        };

        self.update_state(|state| {
            state.process_state = DesktopWorkerProcessState::Draining;
        });

        if let Some(worker_id) = self.active_worker_id.as_deref() {
            if server_going_away {
                self.host_bridge
                    .notify_server_going_away(worker_id, reason)
                    .await;
            } else {
                self.host_bridge
                    .notify_worker_draining(worker_id, reason)
                    .await;
            }
        }

        let shutdown_frame = SidecarShutdownFrame {
            op: "shutdown",
            reason,
        };
        if let Ok(line) = serde_json::to_string(&shutdown_frame)
            && let Err(error) = child.write_stdin_line(&line).await
        {
            tracing::debug!(%error, "failed to write shutdown frame to sidecar stdin");
        }
        child.close_stdin();

        let timeout = self.config.shutdown_drain_timeout;
        match tokio::time::timeout(timeout, child.wait()).await {
            Ok(Ok(_status)) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, "error waiting for sidecar graceful exit; force-killing process tree");
                if let Err(kill_err) = child.force_kill_tree().await {
                    tracing::warn!(error = %kill_err, "failed to force-kill sidecar after wait error");
                }
            }
            Err(_) => {
                tracing::warn!(
                    timeout_ms = timeout.as_millis() as u64,
                    "sidecar graceful drain timed out; force-killing process tree"
                );
                if let Err(kill_err) = child.force_kill_tree().await {
                    tracing::warn!(error = %kill_err, "failed to force-kill sidecar after drain timeout");
                }
            }
        }
    }

    async fn handle_child_exit(&mut self, status: io::Result<ExitStatus>) {
        let code = status.ok().and_then(|s| s.code());
        let enabled = self.state.read().enabled;

        if !enabled {
            self.clear_active_bootstrap_token();
            self.update_state(|state| {
                state.process_state = DesktopWorkerProcessState::Stopped;
            });
            return;
        }

        match code {
            Some(SIDECAR_EXIT_OK) => {
                self.clear_active_bootstrap_token();
                self.update_state(|state| {
                    state.process_state = DesktopWorkerProcessState::Stopped;
                    state.consecutive_crash_count = 0;
                    state.last_exit_error = None;
                });
            }
            Some(SIDECAR_EXIT_CONFIG_OR_PERMISSION) => {
                self.clear_active_bootstrap_token();
                self.update_state(|state| {
                    state.process_state = DesktopWorkerProcessState::Stopped;
                    state.last_exit_error = Some(
                        "Sidecar exited due to invalid configuration, CLI arguments, or file permissions (exit code 2). Automatic restart stopped."
                            .to_string(),
                    );
                });
            }
            Some(SIDECAR_EXIT_PROTOCOL_INCOMPATIBLE) => {
                self.clear_active_bootstrap_token();
                self.update_state(|state| {
                    state.process_state = DesktopWorkerProcessState::UpgradeRequired;
                    state.last_exit_error = Some(
                        "Sidecar protocol major version is incompatible with this Desktop release (exit code 10). Upgrade StraviaWorker core to continue."
                            .to_string(),
                    );
                });
            }
            Some(SIDECAR_EXIT_CREDENTIAL_REVOKED) => {
                self.clear_active_bootstrap_token();
                self.update_state(|state| {
                    state.process_state = DesktopWorkerProcessState::Stopped;
                    state.last_exit_error = Some(
                        "Sidecar credentials are permanently invalid or the worker node was revoked (exit code 11). Automatic restart stopped."
                            .to_string(),
                    );
                });
            }
            other_code => {
                let exit_label = match other_code {
                    Some(SIDECAR_EXIT_RECOVERABLE) => "exit code 1".to_string(),
                    Some(code) => format!("exit code {code}"),
                    None => "terminated by signal".to_string(),
                };
                let next_count = self.state.read().consecutive_crash_count.saturating_add(1);
                let max_retries = self.config.max_consecutive_crashes.max(1);

                // Exercise all `max_retries` backoff delays (e.g. 1s -> 2s -> 4s -> 8s -> 16s)
                // before tripping the circuit breaker when the final backoff retry also fails.
                if next_count > max_retries {
                    self.clear_active_bootstrap_token();
                    self.update_state(|state| {
                        state.consecutive_crash_count = next_count;
                        state.process_state = DesktopWorkerProcessState::CrashedBackoffStopped;
                        state.last_exit_error = Some(format!(
                            "Sidecar crashed {next_count} consecutive times ({exit_label}) after {max_retries} backoff retries; automatic restart paused. Check logs and restart manually."
                        ));
                    });
                } else {
                    let delay_idx = (next_count - 1) as usize;
                    let delay = self
                        .config
                        .backoff_schedule
                        .get(delay_idx)
                        .copied()
                        .or_else(|| self.config.backoff_schedule.last().copied())
                        .unwrap_or(Duration::from_secs(1));

                    self.update_state(|state| {
                        state.consecutive_crash_count = next_count;
                        state.process_state = DesktopWorkerProcessState::Starting;
                        state.last_exit_error = Some(format!(
                            "Sidecar exited unexpectedly ({exit_label}); retrying in {}ms ({next_count}/{max_retries}).",
                            delay.as_millis()
                        ));
                    });
                    self.pending_backoff = Some(Box::pin(tokio::time::sleep(delay)));
                }
            }
        }
    }

    async fn handle_backoff_elapsed(&mut self) {
        if !self.state.read().enabled || self.active_child.is_some() {
            return;
        }
        if let Err(err) = self.start_sidecar(false).await {
            let next_count = self.state.read().consecutive_crash_count.saturating_add(1);
            let max_retries = self.config.max_consecutive_crashes.max(1);
            if next_count > max_retries {
                self.update_state(|state| {
                    state.consecutive_crash_count = next_count;
                    state.process_state = DesktopWorkerProcessState::CrashedBackoffStopped;
                    state.last_exit_error = Some(err.message);
                });
            } else {
                let delay_idx = (next_count - 1) as usize;
                let delay = self
                    .config
                    .backoff_schedule
                    .get(delay_idx)
                    .copied()
                    .or_else(|| self.config.backoff_schedule.last().copied())
                    .unwrap_or(Duration::from_secs(1));
                self.update_state(|state| {
                    state.consecutive_crash_count = next_count;
                    state.process_state = DesktopWorkerProcessState::Starting;
                    state.last_exit_error = Some(err.message);
                });
                self.pending_backoff = Some(Box::pin(tokio::time::sleep(delay)));
            }
        }
    }

    fn clear_active_bootstrap_token(&mut self) {
        if let Some(worker_id) = self.active_worker_id.take() {
            self.host_bridge.clear_bootstrap_token(&worker_id);
        }
    }
}

fn cleanup_old_core_version_dir(
    layout: &WorkerLayout,
    previous_version: Option<&str>,
    new_version: &str,
) -> bool {
    let Some(old_version) = previous_version else {
        return false;
    };
    if old_version == new_version {
        return false;
    }
    let Ok(old_dir) = layout.version_dir(old_version) else {
        return false;
    };
    if !old_dir.exists() {
        return false;
    }
    match fs::remove_dir_all(&old_dir) {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(
                old_version,
                path = %old_dir.display(),
                %error,
                "failed to garbage-collect previous worker core directory"
            );
            false
        }
    }
}

#[cfg(test)]
mod tests;
