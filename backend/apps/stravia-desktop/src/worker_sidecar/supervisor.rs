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
mod tests {
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        path::Path,
        sync::{
            Mutex,
            atomic::{AtomicBool, AtomicU16, Ordering},
        },
    };

    use stravia_worker_contract::SIDECAR_BOOTSTRAP_PREFIX;

    use super::*;
    use crate::{
        desktop_gateway_runtime::DesktopPreferences,
        worker_sidecar::{ActiveBinaryPointer, LocalActiveCoreProvider},
    };

    struct InMemoryPrefs {
        inner: Mutex<DesktopPreferences>,
    }

    impl InMemoryPrefs {
        fn new(worker_enabled: bool, worker_runtime_root: Option<PathBuf>) -> Self {
            Self {
                inner: Mutex::new(DesktopPreferences {
                    worker_enabled,
                    worker_runtime_root,
                    ..Default::default()
                }),
            }
        }
    }

    impl DesktopPreferenceStore for InMemoryPrefs {
        fn load(&self) -> Result<DesktopPreferences, String> {
            Ok(self.inner.lock().expect("prefs lock").clone())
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

        fn save_worker_enabled(&self, enabled: bool) -> Result<(), String> {
            self.inner.lock().expect("prefs lock").worker_enabled = enabled;
            Ok(())
        }

        fn save_worker_runtime_root(&self, root: Option<&Path>) -> Result<(), String> {
            self.inner.lock().expect("prefs lock").worker_runtime_root =
                root.map(Path::to_path_buf);
            Ok(())
        }
    }

    struct MockHostBridge {
        port: AtomicU16,
        going_away_notified: AtomicBool,
        draining_notified: AtomicBool,
        token_counter: AtomicU16,
        active_tasks: std::sync::atomic::AtomicUsize,
        channel: Mutex<UpdateChannel>,
        events_tx: broadcast::Sender<WorkerEvent>,
        events_log: Arc<Mutex<Vec<String>>>,
    }

    impl MockHostBridge {
        fn new(port: u16) -> Self {
            let (events_tx, _) = broadcast::channel(64);
            Self {
                port: AtomicU16::new(port),
                going_away_notified: AtomicBool::new(false),
                draining_notified: AtomicBool::new(false),
                token_counter: AtomicU16::new(0),
                active_tasks: std::sync::atomic::AtomicUsize::new(0),
                channel: Mutex::new(UpdateChannel::Release),
                events_tx,
                events_log: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn emit_worker_online(&self, worker_id: &str) {
            let _ = self.events_tx.send(WorkerEvent::WorkerState {
                worker_id: worker_id.to_string(),
                connection_state: WorkerRuntimeConnectionState::Online,
                admin_state: Some(stravia_worker_contract::WorkerAdminState::Active),
                runtime_id: Some("rt-test".to_string().into()),
                timestamp_ms: 1_700_000_000_000,
            });
        }

        fn set_active_tasks(&self, count: usize) {
            self.active_tasks.store(count, Ordering::SeqCst);
            let active_task_ids = (0..count)
                .map(|i| stravia_worker_contract::TaskId::new(format!("task-{i}")))
                .collect();
            let _ = self.events_tx.send(WorkerEvent::WorkerTasksChanged {
                worker_id: "worker-managed-sidecar-test".to_string(),
                active_task_ids,
                timestamp_ms: 1_700_000_000_000,
            });
        }
    }

    #[async_trait]
    impl SidecarHostBridge for MockHostBridge {
        async fn ensure_managed_sidecar_worker_id(&self) -> anyhow::Result<String> {
            Ok("worker-managed-sidecar-test".to_string())
        }

        fn issue_bootstrap_token(&self, _worker_id: &str) -> anyhow::Result<RedactedSecret> {
            let n = self.token_counter.fetch_add(1, Ordering::Relaxed) + 1;
            Ok(RedactedSecret::new(format!(
                "{SIDECAR_BOOTSTRAP_PREFIX}test-secret-{n}"
            )))
        }

        fn clear_bootstrap_token(&self, _worker_id: &str) {
            self.events_log
                .lock()
                .expect("log lock")
                .push("clear_bootstrap_token".to_string());
        }

        fn current_platform_port(&self) -> u16 {
            self.port.load(Ordering::Relaxed)
        }

        async fn notify_worker_draining(&self, _worker_id: &str, reason: &str) {
            self.draining_notified.store(true, Ordering::Relaxed);
            self.events_log
                .lock()
                .expect("log lock")
                .push(format!("draining:{reason}"));
        }

        async fn notify_server_going_away(&self, _worker_id: &str, reason: &str) {
            self.going_away_notified.store(true, Ordering::Relaxed);
            self.events_log
                .lock()
                .expect("log lock")
                .push(format!("server_going_away:{reason}"));
        }

        async fn disconnect_managed_sidecar(&self, worker_id: &str, reason: &str) {
            self.events_log
                .lock()
                .expect("log lock")
                .push(format!("disconnect:{worker_id}:{reason}"));
        }

        fn subscribe_worker_events(&self) -> broadcast::Receiver<WorkerEvent> {
            self.events_tx.subscribe()
        }

        async fn active_task_count(&self, _worker_id: &str) -> usize {
            self.active_tasks.load(Ordering::SeqCst)
        }

        async fn current_update_channel(&self) -> UpdateChannel {
            *self.channel.lock().expect("channel lock")
        }

        async fn resolve_outbound_proxy(&self) -> Result<ResolvedOutboundProxy, String> {
            Ok(ResolvedOutboundProxy::Direct)
        }

        async fn find_storage_purge_blockers(&self) -> anyhow::Result<Vec<ResourceBlocker>> {
            Ok(Vec::new())
        }
    }

    struct RecordingEventSink {
        events: Mutex<Vec<DesktopWorkerState>>,
    }

    impl RecordingEventSink {
        fn new() -> Self {
            Self {
                events: Mutex::new(Vec::new()),
            }
        }

        fn states(&self) -> Vec<DesktopWorkerProcessState> {
            self.events
                .lock()
                .expect("events lock")
                .iter()
                .map(|s| s.process_state)
                .collect()
        }
    }

    impl StateEventSink for RecordingEventSink {
        fn emit_state_changed(&self, state: &DesktopWorkerState) {
            self.events.lock().expect("events lock").push(state.clone());
        }
    }

    fn install_fake_worker_script(layout: &WorkerLayout, version: &str, script_body: &str) {
        let version_dir = layout.version_dir(version).expect("version dir");
        fs::create_dir_all(&version_dir).expect("create version dir");
        let binary_path = version_dir.join("stravia-worker");
        fs::write(&binary_path, script_body).expect("write fake worker");
        let mut perms = fs::metadata(&binary_path).expect("metadata").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&binary_path, perms).expect("chmod +x");

        layout
            .write_active_pointer(&ActiveBinaryPointer {
                version: version.to_string(),
                binary_rel_path: "stravia-worker".to_string(),
                sha256: None,
                updated_at_ms: 1_700_000_000_000,
            })
            .expect("write active.json");
    }

    async fn wait_for_state(
        supervisor: &DesktopWorkerSupervisor,
        expected: DesktopWorkerProcessState,
        timeout: Duration,
    ) -> DesktopWorkerState {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let state = supervisor.state();
            if state.process_state == expected {
                return state;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for process_state {expected:?}; current={:?}, last_error={:?}",
                state.process_state,
                state.last_exit_error
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    #[tokio::test]
    async fn stdin_bootstrap_and_port_switch_reconnect_without_secret_leak() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime_root = dir.path().join("worker-runtime");
        let state_dir = dir.path().join("worker-state");
        let layout = WorkerLayout::new(runtime_root.clone(), state_dir.clone());
        let record_dir = dir.path().join("recorded");
        fs::create_dir_all(&record_dir).expect("record dir");

        let args_file = record_dir.join("args.txt");
        let env_file = record_dir.join("env.txt");
        let stdin_file = record_dir.join("stdin.jsonl");

        let script = format!(
            r#"#!/bin/sh
printf '%s\n' "$@" > "{args}"
env > "{env}"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "{stdin}"
  case "$line" in
    *'"op":"shutdown"'*) exit 0 ;;
  esac
done
exit 0
"#,
            args = args_file.display(),
            env = env_file.display(),
            stdin = stdin_file.display(),
        );
        install_fake_worker_script(&layout, "0.1.0", &script);

        let prefs = Arc::new(InMemoryPrefs::new(false, None));
        let host = Arc::new(MockHostBridge::new(23471));
        let sink = Arc::new(RecordingEventSink::new());
        let supervisor = DesktopWorkerSupervisor::new_with_components(
            SupervisorConfig::new(runtime_root.clone(), state_dir.clone()),
            prefs.clone(),
            host.clone(),
            Arc::new(LocalActiveCoreProvider),
            sink.clone(),
        );

        // Fresh install: default enabled == false, auto_start_if_enabled does not spawn.
        let initial = supervisor
            .auto_start_if_enabled()
            .await
            .expect("auto start no-op");
        assert!(!initial.enabled);
        assert_eq!(initial.process_state, DesktopWorkerProcessState::Stopped);

        // Enable starts sidecar and sends bootstrap over stdin.
        let running = supervisor.enable().await.expect("enable sidecar");
        assert!(running.enabled);
        assert_eq!(running.process_state, DesktopWorkerProcessState::Running);
        assert_eq!(running.installed_core_version.as_deref(), Some("0.1.0"));

        // Dynamic port switch delivers reconnect frame without restarting.
        host.port.store(24567, Ordering::Relaxed);
        supervisor.notify_port_switched(24567);

        // Wait until both bootstrap and reconnect lines are recorded.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let stdin_lines = loop {
            if let Ok(content) = fs::read_to_string(&stdin_file) {
                let lines: Vec<String> = content.lines().map(ToOwned::to_owned).collect();
                if lines.len() >= 2 {
                    break lines;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for bootstrap + reconnect stdin frames"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };

        let bootstrap_json: serde_json::Value =
            serde_json::from_str(&stdin_lines[0]).expect("bootstrap json");
        assert_eq!(bootstrap_json["op"], "bootstrap");
        assert_eq!(bootstrap_json["worker_id"], "worker-managed-sidecar-test");
        assert_eq!(bootstrap_json["platform_url"], "http://127.0.0.1:23471");
        let token = bootstrap_json["bootstrap_token"]
            .as_str()
            .expect("bootstrap_token string");
        assert!(token.starts_with(SIDECAR_BOOTSTRAP_PREFIX));

        let reconnect_json: serde_json::Value =
            serde_json::from_str(&stdin_lines[1]).expect("reconnect json");
        assert_eq!(reconnect_json["op"], "reconnect");
        assert_eq!(reconnect_json["platform_url"], "http://127.0.0.1:24567");

        // Verify argv and env contain NO swb_ secret!
        let args_text = fs::read_to_string(&args_file).expect("read args");
        let env_text = fs::read_to_string(&env_file).expect("read env");
        assert!(
            !args_text.contains(SIDECAR_BOOTSTRAP_PREFIX),
            "argv must never contain swb_ bootstrap token"
        );
        assert!(
            !env_text.contains(SIDECAR_BOOTSTRAP_PREFIX),
            "env must never contain swb_ bootstrap token"
        );
        assert!(args_text.contains("--sidecar-stdin"));
        assert!(args_text.contains("--runtime-root"));
        assert!(args_text.contains("--state-dir"));
        assert!(args_text.contains("--log-file"));

        // Disable stops sidecar gracefully, persists enabled=false, and retains files.
        let disabled = supervisor.disable().await.expect("disable sidecar");
        assert!(!disabled.enabled);
        assert_eq!(disabled.process_state, DesktopWorkerProcessState::Stopped);
        assert!(layout.active_pointer_path().is_file());
        assert!(!prefs.load().expect("prefs").worker_enabled);
        assert!(host.draining_notified.load(Ordering::Relaxed));

        let recorded_states = sink.states();
        assert!(recorded_states.contains(&DesktopWorkerProcessState::Starting));
        assert!(recorded_states.contains(&DesktopWorkerProcessState::Running));
        assert!(recorded_states.contains(&DesktopWorkerProcessState::Draining));
        assert!(recorded_states.contains(&DesktopWorkerProcessState::Stopped));
    }

    #[tokio::test]
    async fn exit_code_1_trips_5x_backoff_circuit_breaker_and_manual_restart_recovers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime_root = dir.path().join("worker-runtime");
        let state_dir = dir.path().join("worker-state");
        let layout = WorkerLayout::new(runtime_root.clone(), state_dir.clone());
        let mode_file = dir.path().join("mode.txt");
        let count_file = dir.path().join("count.txt");
        fs::write(&mode_file, "crash").expect("write mode");

        let script = format!(
            r#"#!/bin/sh
echo x >> "{count}"
mode=$(cat "{mode}")
if [ "$mode" = "crash" ]; then
  exit 1
fi
while IFS= read -r line; do
  case "$line" in
    *'"op":"shutdown"'*) exit 0 ;;
  esac
done
exit 0
"#,
            count = count_file.display(),
            mode = mode_file.display(),
        );
        install_fake_worker_script(&layout, "0.1.0", &script);

        let mut cfg = SupervisorConfig::new(runtime_root, state_dir);
        cfg.backoff_schedule = vec![
            Duration::from_millis(11),
            Duration::from_millis(12),
            Duration::from_millis(13),
            Duration::from_millis(14),
            Duration::from_millis(15),
        ];
        cfg.max_consecutive_crashes = 5;

        let events = Arc::new(RecordingEventSink::new());
        let supervisor = DesktopWorkerSupervisor::new_with_components(
            cfg,
            Arc::new(InMemoryPrefs::new(false, None)),
            Arc::new(MockHostBridge::new(23471)),
            Arc::new(LocalActiveCoreProvider),
            Arc::clone(&events) as Arc<dyn StateEventSink>,
        );

        let _ = supervisor.enable().await.expect("enable");
        let tripped = wait_for_state(
            &supervisor,
            DesktopWorkerProcessState::CrashedBackoffStopped,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(tripped.consecutive_crash_count, 6);
        assert!(tripped.last_exit_error.is_some());

        // Verify all 5 distinct backoff delays in the schedule were actually scheduled.
        let retry_messages: Vec<String> = events
            .events
            .lock()
            .expect("events lock")
            .iter()
            .filter_map(|s| s.last_exit_error.clone())
            .collect();
        for (idx, delay_ms) in [11, 12, 13, 14, 15].iter().enumerate() {
            let expected_fragment = format!("retrying in {delay_ms}ms ({}/5)", idx + 1);
            assert!(
                retry_messages
                    .iter()
                    .any(|msg| msg.contains(&expected_fragment)),
                "expected backoff delay fragment `{expected_fragment}` in {retry_messages:?}"
            );
        }

        let launches = fs::read_to_string(&count_file)
            .expect("count file")
            .lines()
            .count();
        assert_eq!(
            launches, 6,
            "should run initial attempt + all 5 backoff retries before circuit breaker trips"
        );

        // Switch fake worker to healthy mode and manually restart -> resets counter & runs!
        fs::write(&mode_file, "healthy").expect("switch mode");
        let recovered = supervisor.restart().await.expect("manual restart");
        assert_eq!(recovered.process_state, DesktopWorkerProcessState::Running);
        assert_eq!(recovered.consecutive_crash_count, 0);
        assert!(recovered.last_exit_error.is_none());

        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn deterministic_exit_codes_0_2_10_11_stop_restart_loop() {
        for (exit_code, expected_state, expect_error) in [
            (0, DesktopWorkerProcessState::Stopped, false),
            (2, DesktopWorkerProcessState::Stopped, true),
            (10, DesktopWorkerProcessState::UpgradeRequired, true),
            (11, DesktopWorkerProcessState::Stopped, true),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let runtime_root = dir.path().join("worker-runtime");
            let state_dir = dir.path().join("worker-state");
            let layout = WorkerLayout::new(runtime_root.clone(), state_dir.clone());
            let count_file = dir.path().join("count.txt");

            let script = format!(
                r#"#!/bin/sh
echo x >> "{count}"
exit {exit_code}
"#,
                count = count_file.display(),
            );
            install_fake_worker_script(&layout, "0.1.0", &script);

            let mut cfg = SupervisorConfig::new(runtime_root, state_dir);
            cfg.backoff_schedule = vec![Duration::from_millis(10); 5];

            let supervisor = DesktopWorkerSupervisor::new_with_components(
                cfg,
                Arc::new(InMemoryPrefs::new(false, None)),
                Arc::new(MockHostBridge::new(23471)),
                Arc::new(LocalActiveCoreProvider),
                Arc::new(RecordingEventSink::new()),
            );

            let _ = supervisor.enable().await.expect("enable");
            let final_state =
                wait_for_state(&supervisor, expected_state, Duration::from_secs(3)).await;

            // Ensure no background restart fires after waiting longer than backoff.
            tokio::time::sleep(Duration::from_millis(80)).await;
            let launches = fs::read_to_string(&count_file)
                .expect("count file")
                .lines()
                .count();
            assert_eq!(
                launches, 1,
                "exit code {exit_code} must stop restart loop immediately"
            );
            assert_eq!(
                final_state.last_exit_error.is_some(),
                expect_error,
                "exit code {exit_code} last_exit_error expectation mismatch"
            );
            supervisor.shutdown().await;
        }
    }

    #[tokio::test]
    async fn cancelled_desktop_update_can_resume_only_the_previously_active_worker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let layout = WorkerLayout::new(dir.path().join("runtime"), dir.path().join("state"));
        install_fake_worker_script(&layout, "0.1.0", "#!/bin/sh\ncat >/dev/null\n");
        let supervisor = DesktopWorkerSupervisor::new_with_components(
            SupervisorConfig::new(dir.path().join("runtime"), dir.path().join("state")),
            Arc::new(InMemoryPrefs::new(false, None)),
            Arc::new(MockHostBridge::new(23471)),
            Arc::new(LocalActiveCoreProvider),
            Arc::new(RecordingEventSink::new()),
        );
        let paused = supervisor.pause_for_update().await.expect("pause disabled");
        assert!(
            matches!(supervisor.pause_for_update().await,Err(error) if error.code == "MIGRATION_IN_PROGRESS")
        );
        drop(paused);
        supervisor.enable().await.expect("enable");
        let paused = supervisor.pause_for_update().await.expect("pause worker");
        assert_eq!(
            supervisor.state().process_state,
            DesktopWorkerProcessState::Stopped
        );
        let mut restart = Box::pin(supervisor.restart());
        assert!(futures::poll!(&mut restart).is_pending());
        drop(paused);
        let resumed = restart.await.expect("queued restart");
        assert_eq!(resumed.process_state, DesktopWorkerProcessState::Running);
        supervisor
            .pause_for_update()
            .await
            .expect("pause again")
            .rollback()
            .await
            .expect("resume worker");
        assert_eq!(
            supervisor.state().process_state,
            DesktopWorkerProcessState::Running
        );
        supervisor
            .pause_for_update()
            .await
            .expect("pause before commit")
            .commit();
        supervisor.cmd_tx.closed().await;
        assert_eq!(
            supervisor.state().process_state,
            DesktopWorkerProcessState::Stopped
        );
    }

    #[tokio::test]
    async fn shutdown_sends_server_going_away_and_force_kills_after_drain_timeout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime_root = dir.path().join("worker-runtime");
        let state_dir = dir.path().join("worker-state");
        let layout = WorkerLayout::new(runtime_root.clone(), state_dir.clone());
        let grandchild_pid_file = dir.path().join("grandchild.pid");

        // Hung worker: ignores stdin EOF and SIGTERM, spawns a grandchild.
        let script = format!(
            r#"#!/bin/sh
trap '' TERM
sleep 60 &
echo $! > "{pid_file}"
sleep 60
"#,
            pid_file = grandchild_pid_file.display(),
        );
        install_fake_worker_script(&layout, "0.1.0", &script);

        let mut cfg = SupervisorConfig::new(runtime_root, state_dir);
        cfg.shutdown_drain_timeout = Duration::from_millis(150);

        let host = Arc::new(MockHostBridge::new(23471));
        let supervisor = DesktopWorkerSupervisor::new_with_components(
            cfg,
            Arc::new(InMemoryPrefs::new(false, None)),
            host.clone(),
            Arc::new(LocalActiveCoreProvider),
            Arc::new(RecordingEventSink::new()),
        );

        let _ = supervisor.enable().await.expect("enable");

        let mut grandchild_pid: Option<i32> = None;
        for _ in 0..50 {
            if let Ok(text) = fs::read_to_string(&grandchild_pid_file)
                && let Ok(pid) = text.trim().parse::<i32>()
            {
                grandchild_pid = Some(pid);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let grandchild_pid = grandchild_pid.expect("grandchild spawned");

        let started = tokio::time::Instant::now();
        supervisor.shutdown().await;
        let elapsed = started.elapsed();

        assert!(
            host.going_away_notified.load(Ordering::Relaxed),
            "shutdown must send ServerGoingAway before killing sidecar"
        );
        assert!(
            elapsed >= Duration::from_millis(120) && elapsed < Duration::from_secs(3),
            "shutdown should honor drain timeout then force-kill quickly (elapsed={elapsed:?})"
        );
        assert_eq!(
            supervisor.state().process_state,
            DesktopWorkerProcessState::Stopped
        );

        // Verify grandchild is dead (zero orphan).
        let mut alive = true;
        for _ in 0..30 {
            let rc = unsafe { libc::kill(grandchild_pid, 0) };
            if rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                alive = false;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            !alive,
            "grandchild {grandchild_pid} must be killed on shutdown timeout"
        );
    }

    struct MockUpdaterRelease {
        version: String,
        archive_bytes: Vec<u8>,
        archive_sig: String,
        manifest_sha256: String,
        manifest_sig_override: Option<String>,
    }

    struct MockUpdaterServer {
        base_url: String,
        request_count: Arc<std::sync::atomic::AtomicUsize>,
        release: Arc<RwLock<MockUpdaterRelease>>,
        _task: tokio::task::JoinHandle<()>,
    }

    impl MockUpdaterServer {
        async fn start(
            keypair: Arc<crate::worker_sidecar::distribution::test_support::TestMinisignKeypair>,
            initial_release: MockUpdaterRelease,
        ) -> Self {
            use axum::{Router, extract::State, http::StatusCode, routing::get};

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind mock updater");
            let addr = listener.local_addr().expect("local addr");
            let base_url = format!("http://{addr}");
            let request_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let release = Arc::new(RwLock::new(initial_release));

            #[derive(Clone)]
            struct AppState {
                base_url: String,
                keypair:
                    Arc<crate::worker_sidecar::distribution::test_support::TestMinisignKeypair>,
                request_count: Arc<std::sync::atomic::AtomicUsize>,
                release: Arc<RwLock<MockUpdaterRelease>>,
            }

            let state = AppState {
                base_url: base_url.clone(),
                keypair,
                request_count: Arc::clone(&request_count),
                release: Arc::clone(&release),
            };

            fn build_manifest_bytes(state: &AppState) -> Vec<u8> {
                let rel = state.release.read();
                let mut platforms = std::collections::BTreeMap::new();
                platforms.insert(
                    crate::worker_sidecar::distribution::current_target_platform().to_string(),
                    crate::worker_sidecar::distribution::WorkerCorePlatformArtifact {
                        url: format!("{}/artifacts/worker.tar.gz", state.base_url),
                        signature_url: format!(
                            "{}/artifacts/worker.tar.gz.minisig",
                            state.base_url
                        ),
                        sha256: rel.manifest_sha256.clone(),
                        size: Some(rel.archive_bytes.len() as u64),
                        format: "tar.gz".to_string(),
                        binary_rel_path: "stravia-worker".to_string(),
                    },
                );
                let manifest = crate::worker_sidecar::distribution::WorkerCoreReleaseManifest {
                    schema_version: 1,
                    version: rel.version.clone(),
                    channel: Some("release".to_string()),
                    published_at: Some("2026-12-03T00:00:00Z".to_string()),
                    notes: Some(format!("Release {}", rel.version)),
                    protocol_major: Some(1),
                    platforms,
                };
                serde_json::to_vec(&manifest).expect("serialize manifest")
            }

            let app = Router::new()
                .route(
                    "/worker-core/release/manifest.json",
                    get(|State(s): State<AppState>| async move {
                        s.request_count.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::OK, build_manifest_bytes(&s))
                    }),
                )
                .route(
                    "/worker-core/release/manifest.json.minisig",
                    get(|State(s): State<AppState>| async move {
                        s.request_count.fetch_add(1, Ordering::SeqCst);
                        let bytes = build_manifest_bytes(&s);
                        let sig = s
                            .release
                            .read()
                            .manifest_sig_override
                            .clone()
                            .unwrap_or_else(|| s.keypair.sign(&bytes));
                        (StatusCode::OK, sig)
                    }),
                )
                .route(
                    "/artifacts/worker.tar.gz",
                    get(|State(s): State<AppState>| async move {
                        s.request_count.fetch_add(1, Ordering::SeqCst);
                        let bytes = s.release.read().archive_bytes.clone();
                        (StatusCode::OK, bytes)
                    }),
                )
                .route(
                    "/artifacts/worker.tar.gz.minisig",
                    get(|State(s): State<AppState>| async move {
                        s.request_count.fetch_add(1, Ordering::SeqCst);
                        let sig = s.release.read().archive_sig.clone();
                        (StatusCode::OK, sig)
                    }),
                )
                .with_state(state);

            let task = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });

            Self {
                base_url,
                request_count,
                release,
                _task: task,
            }
        }

        fn set_release(&self, next: MockUpdaterRelease) {
            *self.release.write() = next;
        }
    }

    fn signed_script_release(
        keypair: &crate::worker_sidecar::distribution::test_support::TestMinisignKeypair,
        version: &str,
        script_body: &str,
    ) -> MockUpdaterRelease {
        use sha2::{Digest, Sha256};
        let archive_bytes = crate::worker_sidecar::distribution::test_support::build_tar_gz_bytes(
            &[("stravia-worker", script_body.as_bytes())],
        );
        let sha256 = hex::encode(Sha256::digest(&archive_bytes));
        let archive_sig = keypair.sign(&archive_bytes);
        MockUpdaterRelease {
            version: version.to_string(),
            archive_bytes,
            archive_sig,
            manifest_sha256: sha256,
            manifest_sig_override: None,
        }
    }

    fn has_any_staging_dir(runtime_root: &Path) -> bool {
        fs::read_dir(runtime_root)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with(crate::worker_sidecar::STAGING_DIR_PREFIX))
            })
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn enable_lazily_downloads_verifies_activates_and_starts_without_redownloading() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime_root = dir.path().join("worker-runtime");
        let state_dir = dir.path().join("worker-state");
        let kp = Arc::new(
            crate::worker_sidecar::distribution::test_support::TestMinisignKeypair::from_seed(
                [21u8; 32],
                *b"LAZYDL01",
            ),
        );
        let healthy_script = "#!/bin/sh\nwhile IFS= read -r line; do\n  case \"$line\" in *shutdown*) exit 0 ;; esac\ndone\nexit 0\n";
        let server = MockUpdaterServer::start(
            Arc::clone(&kp),
            signed_script_release(&kp, "0.1.0", healthy_script),
        )
        .await;

        let mut cfg = SupervisorConfig::new(runtime_root.clone(), state_dir.clone());
        cfg.distribution.updater_base_url = server.base_url.clone();
        cfg.distribution.minisign_public_key = kp.public_key().to_string();
        cfg.shutdown_drain_timeout = Duration::from_secs(2);

        let host = Arc::new(MockHostBridge::new(19081));
        let sink = Arc::new(RecordingEventSink::new());
        let supervisor = DesktopWorkerSupervisor::new_with_lazy_distribution(
            cfg,
            Arc::new(InMemoryPrefs::new(false, None)),
            host,
            sink.clone(),
        );

        let state = supervisor
            .enable()
            .await
            .expect("lazy enable should succeed");
        assert!(state.enabled);
        assert_eq!(state.process_state, DesktopWorkerProcessState::Running);
        assert_eq!(state.installed_core_version.as_deref(), Some("0.1.0"));
        assert!(!has_any_staging_dir(&runtime_root));

        let layout = WorkerLayout::new(runtime_root.clone(), state_dir);
        let active = layout
            .read_active_binary()
            .expect("read active")
            .expect("active binary installed");
        assert_eq!(active.version, "0.1.0");
        let mode = fs::metadata(&active.binary_path)
            .expect("binary metadata")
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0, "installed core binary must be executable");

        // Progress events must have been emitted via desktop-worker-state-changed.
        let stages: Vec<String> = sink
            .events
            .lock()
            .expect("events")
            .iter()
            .filter_map(|s| s.operation_progress.as_ref().map(|p| p.stage.clone()))
            .collect();
        assert!(
            stages.iter().any(|s| s == "downloading"),
            "expected downloading progress event, got {stages:?}"
        );
        assert!(
            stages.iter().any(|s| s == "verifying"),
            "expected verifying progress event, got {stages:?}"
        );

        let requests_after_first_enable = server.request_count.load(Ordering::SeqCst);
        assert!(requests_after_first_enable >= 4);

        // Disable and re-enable: core is already installed, so zero updater requests are made.
        supervisor.disable().await.expect("disable");
        let state2 = supervisor.enable().await.expect("second enable");
        assert_eq!(state2.process_state, DesktopWorkerProcessState::Running);
        assert_eq!(
            server.request_count.load(Ordering::SeqCst),
            requests_after_first_enable,
            "already-installed core must start directly without re-downloading"
        );

        supervisor.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn core_update_rejects_tampered_signature_and_sha256_mismatch_without_touching_active_pointer()
     {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime_root = dir.path().join("worker-runtime");
        let state_dir = dir.path().join("worker-state");
        let layout = WorkerLayout::new(runtime_root.clone(), state_dir.clone());
        let kp = Arc::new(
            crate::worker_sidecar::distribution::test_support::TestMinisignKeypair::from_seed(
                [22u8; 32],
                *b"TAMPER01",
            ),
        );
        let healthy_script = "#!/bin/sh\nwhile IFS= read -r line; do\n  case \"$line\" in *shutdown*) exit 0 ;; esac\ndone\nexit 0\n";
        install_fake_worker_script(&layout, "0.1.0", healthy_script);

        // 1. Tampered artifact signature.
        let mut tampered_sig_release = signed_script_release(&kp, "0.2.0", healthy_script);
        let other_kp =
            crate::worker_sidecar::distribution::test_support::TestMinisignKeypair::from_seed(
                [99u8; 32],
                *b"EVILKEY1",
            );
        tampered_sig_release.archive_sig = other_kp.sign(&tampered_sig_release.archive_bytes);

        let server = MockUpdaterServer::start(Arc::clone(&kp), tampered_sig_release).await;

        let mut cfg = SupervisorConfig::new(runtime_root.clone(), state_dir.clone());
        cfg.distribution.updater_base_url = server.base_url.clone();
        cfg.distribution.minisign_public_key = kp.public_key().to_string();

        let supervisor = DesktopWorkerSupervisor::new_with_lazy_distribution(
            cfg,
            Arc::new(InMemoryPrefs::new(false, None)),
            Arc::new(MockHostBridge::new(19082)),
            Arc::new(RecordingEventSink::new()),
        );

        let check = supervisor.check_core_update().await.expect("check update");
        assert!(check.update_available);
        assert_eq!(check.current_version.as_deref(), Some("0.1.0"));
        assert_eq!(check.latest_version, "0.2.0");

        let err = supervisor
            .install_core_update(CoreUpdateDrainMode::Graceful)
            .await
            .expect_err("tampered artifact signature must be rejected");
        assert_eq!(err.code, "SIGNATURE_VERIFICATION_FAILED");
        assert_eq!(
            layout
                .read_active_pointer()
                .expect("read pointer")
                .expect("pointer exists")
                .version,
            "0.1.0",
            "active.json must remain untouched on signature failure"
        );
        assert!(!has_any_staging_dir(&runtime_root));

        // 2. Valid Minisign signature on artifact bytes, but SHA-256 mismatch in manifest.
        let mut bad_sha_release = signed_script_release(&kp, "0.2.0", healthy_script);
        bad_sha_release.manifest_sha256 = "0".repeat(64);
        server.set_release(bad_sha_release);

        let err = supervisor
            .install_core_update(CoreUpdateDrainMode::Graceful)
            .await
            .expect_err("SHA-256 mismatch must be rejected");
        assert_eq!(err.code, "SHA256_MISMATCH");
        assert_eq!(
            layout
                .read_active_pointer()
                .expect("read pointer")
                .expect("pointer exists")
                .version,
            "0.1.0",
            "active.json must remain untouched on SHA-256 failure"
        );
        assert!(!has_any_staging_dir(&runtime_root));

        supervisor.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn graceful_core_update_drains_tasks_verifies_hello_ack_and_gcs_old_version_dir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime_root = dir.path().join("worker-runtime");
        let state_dir = dir.path().join("worker-state");
        let layout = WorkerLayout::new(runtime_root.clone(), state_dir.clone());
        let kp = Arc::new(
            crate::worker_sidecar::distribution::test_support::TestMinisignKeypair::from_seed(
                [23u8; 32],
                *b"GRACE001",
            ),
        );
        let healthy_script = "#!/bin/sh\nwhile IFS= read -r line; do\n  case \"$line\" in *shutdown*) exit 0 ;; esac\ndone\nexit 0\n";
        install_fake_worker_script(&layout, "0.1.0", healthy_script);

        let v2_marker = dir.path().join("v2-started");
        let v2_script = format!(
            "#!/bin/sh\necho started > '{}'\nwhile IFS= read -r line; do\n  case \"$line\" in *shutdown*) exit 0 ;; esac\ndone\nexit 0\n",
            v2_marker.display()
        );
        let server = MockUpdaterServer::start(
            Arc::clone(&kp),
            signed_script_release(&kp, "0.2.0", &v2_script),
        )
        .await;

        let mut cfg = SupervisorConfig::new(runtime_root.clone(), state_dir.clone());
        cfg.distribution.updater_base_url = server.base_url.clone();
        cfg.distribution.minisign_public_key = kp.public_key().to_string();
        cfg.distribution.hello_ack_timeout = Duration::from_secs(3);
        cfg.distribution.drain_timeout = Duration::from_secs(3);
        cfg.shutdown_drain_timeout = Duration::from_secs(2);

        let host = Arc::new(MockHostBridge::new(19083));
        let supervisor = DesktopWorkerSupervisor::new_with_lazy_distribution(
            cfg,
            Arc::new(InMemoryPrefs::new(false, None)),
            host.clone(),
            Arc::new(RecordingEventSink::new()),
        );

        supervisor.enable().await.expect("enable v0.1.0");
        host.set_active_tasks(2);

        // Spawn helper that waits for draining notification, clears tasks, then emits Online once v2 starts.
        let host_bg = Arc::clone(&host);
        let marker_bg = v2_marker.clone();
        let driver = tokio::spawn(async move {
            for _ in 0..100 {
                if host_bg.draining_notified.load(Ordering::Relaxed) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(
                host_bg.draining_notified.load(Ordering::Relaxed),
                "graceful update must notify worker draining"
            );
            tokio::time::sleep(Duration::from_millis(40)).await;
            host_bg.set_active_tasks(0);

            for _ in 0..150 {
                if marker_bg.is_file() {
                    host_bg.emit_worker_online("worker-managed-sidecar-test");
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });

        let result = supervisor
            .install_core_update(CoreUpdateDrainMode::Graceful)
            .await
            .expect("graceful core update should succeed");
        driver.await.expect("driver task");

        assert!(!result.rolled_back);
        assert_eq!(result.installed_version, "0.2.0");
        assert_eq!(result.previous_version.as_deref(), Some("0.1.0"));
        assert!(result.old_version_cleaned);
        assert!(
            !layout.version_dir("0.1.0").expect("v1 dir").exists(),
            "old version directory must be deleted after HelloAck success"
        );
        assert!(layout.version_dir("0.2.0").expect("v2 dir").is_dir());
        assert_eq!(
            layout
                .read_active_pointer()
                .expect("read active")
                .expect("active pointer")
                .version,
            "0.2.0"
        );

        supervisor.shutdown().await;
    }

    struct FixedDiskSpaceChecker {
        available: u64,
    }

    impl DiskSpaceChecker for FixedDiskSpaceChecker {
        fn available_bytes(&self, _path: &Path) -> io::Result<u64> {
            Ok(self.available)
        }
    }

    struct GatewayBackedTestHostBridge {
        gateway: Gateway,
        port: u16,
    }

    #[async_trait]
    impl SidecarHostBridge for GatewayBackedTestHostBridge {
        async fn ensure_managed_sidecar_worker_id(&self) -> anyhow::Result<String> {
            let record = self
                .gateway
                .storage
                .workers()
                .get_or_create_managed_sidecar(CreateManagedSidecarWorker::default())
                .await?;
            Ok(record.id)
        }

        fn issue_bootstrap_token(&self, worker_id: &str) -> anyhow::Result<RedactedSecret> {
            self.gateway.sidecar_bootstrap().issue_for_worker(worker_id)
        }

        fn clear_bootstrap_token(&self, worker_id: &str) {
            let _ = self.gateway.sidecar_bootstrap().clear_for_worker(worker_id);
        }

        fn current_platform_port(&self) -> u16 {
            self.port
        }

        async fn notify_worker_draining(&self, _worker_id: &str, _reason: &str) {}

        async fn notify_server_going_away(&self, _worker_id: &str, _reason: &str) {}

        async fn disconnect_managed_sidecar(&self, worker_id: &str, reason: &str) {
            let _ = self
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
                .await;
            let _ = self
                .gateway
                .worker_control_plane()
                .disconnect_worker(worker_id, Some(reason.to_string()))
                .await;
        }

        fn subscribe_worker_events(&self) -> broadcast::Receiver<WorkerEvent> {
            self.gateway.worker_control_plane().subscribe_events()
        }

        async fn active_task_count(&self, worker_id: &str) -> usize {
            self.gateway
                .worker_control_plane()
                .worker_runtime_state(worker_id)
                .map_or(0, |state| state.active_task_ids.len())
        }

        async fn current_update_channel(&self) -> UpdateChannel {
            UpdateChannel::Release
        }

        async fn resolve_outbound_proxy(&self) -> Result<ResolvedOutboundProxy, String> {
            Ok(ResolvedOutboundProxy::Direct)
        }

        async fn find_storage_purge_blockers(&self) -> anyhow::Result<Vec<ResourceBlocker>> {
            find_gateway_managed_sidecar_blockers(&self.gateway).await
        }
    }

    struct StaticTestDeleteGuard {
        blockers: Vec<ResourceBlocker>,
    }

    #[async_trait]
    impl stravia_worker::WorkerDeleteGuard for StaticTestDeleteGuard {
        async fn check_delete(&self, _worker_id: &str) -> anyhow::Result<Vec<ResourceBlocker>> {
            Ok(self.blockers.clone())
        }
    }

    fn healthy_sidecar_script() -> &'static str {
        "#!/bin/sh\nwhile IFS= read -r line; do :; done\nexit 0\n"
    }

    #[tokio::test]
    async fn migrate_same_fs_stops_renames_persists_and_restarts_running_sidecar() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source_root = dir.path().join("worker-runtime");
        let state_dir = dir.path().join("worker-state");
        let layout = WorkerLayout::new(source_root.clone(), state_dir.clone());
        install_fake_worker_script(&layout, "0.2.0", healthy_sidecar_script());
        fs::create_dir_all(layout.models_dir()).expect("models dir");
        fs::write(layout.models_dir().join("weights.bin"), vec![9u8; 512]).expect("write model");

        let prefs = Arc::new(InMemoryPrefs::new(false, None));
        let host = Arc::new(MockHostBridge::new(23471));
        let events = Arc::new(RecordingEventSink::new());
        let supervisor = DesktopWorkerSupervisor::new_with_components(
            SupervisorConfig::new(source_root.clone(), state_dir),
            prefs.clone(),
            host.clone(),
            Arc::new(LocalActiveCoreProvider),
            events.clone(),
        );

        let enabled_state = supervisor.enable().await.expect("enable");
        assert_eq!(
            enabled_state.process_state,
            DesktopWorkerProcessState::Running
        );
        assert_eq!(enabled_state.disk_usage_breakdown.models, 512);

        let target_root = dir.path().join("migrated-runtime");
        let migrated = supervisor
            .migrate_runtime_root(target_root.to_str().unwrap())
            .await
            .expect("same-FS migration must succeed");

        assert_eq!(migrated.process_state, DesktopWorkerProcessState::Running);
        assert!(migrated.enabled);
        assert_eq!(migrated.runtime_root, target_root.to_string_lossy());
        assert_eq!(migrated.installed_core_version.as_deref(), Some("0.2.0"));
        assert_eq!(migrated.disk_usage_breakdown.models, 512);
        assert!(migrated.operation_progress.is_none());
        assert!(!source_root.exists(), "source must be moved atomically");
        assert_eq!(
            fs::read(target_root.join("models/weights.bin")).expect("read migrated model"),
            vec![9u8; 512]
        );
        assert_eq!(
            prefs.load().expect("prefs").worker_runtime_root,
            Some(target_root)
        );
        assert!(host.draining_notified.load(Ordering::Relaxed));

        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn migrate_cross_fs_copies_verifies_sha256_emits_progress_and_deletes_source() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source_root = dir.path().join("worker-runtime");
        let state_dir = dir.path().join("worker-state");
        let layout = WorkerLayout::new(source_root.clone(), state_dir.clone());
        install_fake_worker_script(&layout, "0.3.0", healthy_sidecar_script());
        fs::create_dir_all(layout.models_dir()).expect("models dir");
        fs::write(layout.models_dir().join("a.bin"), vec![42u8; 4096]).expect("write a");
        fs::write(layout.models_dir().join("b.bin"), vec![77u8; 2048]).expect("write b");

        let prefs = Arc::new(InMemoryPrefs::new(false, None));
        let events = Arc::new(RecordingEventSink::new());
        let supervisor = DesktopWorkerSupervisor::new_with_components(
            SupervisorConfig::new(source_root.clone(), state_dir),
            prefs.clone(),
            Arc::new(MockHostBridge::new(23471)),
            Arc::new(LocalActiveCoreProvider),
            events.clone(),
        );

        let _ = supervisor.enable().await.expect("enable");
        let target_root = dir.path().join("cross-fs-runtime");
        let migrated = supervisor
            .migrate_runtime_root_with_options(
                target_root.to_str().unwrap(),
                MigrationTransferOptions {
                    force_cross_fs_copy: true,
                    fail_copy_after_files: None,
                    corrupt_target_after_copy: false,
                },
            )
            .await
            .expect("cross-FS migration must succeed");

        assert_eq!(migrated.process_state, DesktopWorkerProcessState::Running);
        assert_eq!(migrated.runtime_root, target_root.to_string_lossy());
        assert!(
            !source_root.exists(),
            "source must be deleted after SHA-256 verification"
        );
        assert_eq!(
            fs::read(target_root.join("models/a.bin")).expect("read a"),
            vec![42u8; 4096]
        );
        assert_eq!(
            fs::read(target_root.join("models/b.bin")).expect("read b"),
            vec![77u8; 2048]
        );

        {
            let recorded = events.events.lock().expect("events lock");
            assert!(
                recorded.iter().any(|s| {
                    s.operation_progress
                        .as_ref()
                        .is_some_and(|p| p.kind == "migration" && p.stage == "copying")
                }),
                "migration must emit copying progress via desktop-worker-state-changed"
            );
            assert!(
                recorded.iter().any(|s| {
                    s.operation_progress
                        .as_ref()
                        .is_some_and(|p| p.kind == "migration" && p.stage == "verifying")
                }),
                "migration must emit verifying progress via desktop-worker-state-changed"
            );
        }

        supervisor.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn force_core_update_interrupts_without_draining_and_gcs_old_version() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime_root = dir.path().join("worker-runtime");
        let state_dir = dir.path().join("worker-state");
        let layout = WorkerLayout::new(runtime_root.clone(), state_dir.clone());
        let kp = Arc::new(
            crate::worker_sidecar::distribution::test_support::TestMinisignKeypair::from_seed(
                [24u8; 32],
                *b"FORCE001",
            ),
        );
        let healthy_script = "#!/bin/sh\nwhile IFS= read -r line; do\n  case \"$line\" in *shutdown*) exit 0 ;; esac\ndone\nexit 0\n";
        install_fake_worker_script(&layout, "0.1.0", healthy_script);

        let v2_marker = dir.path().join("v2-force-started");
        let v2_script = format!(
            "#!/bin/sh\necho started > '{}'\nwhile IFS= read -r line; do\n  case \"$line\" in *shutdown*) exit 0 ;; esac\ndone\nexit 0\n",
            v2_marker.display()
        );
        let server = MockUpdaterServer::start(
            Arc::clone(&kp),
            signed_script_release(&kp, "0.2.0", &v2_script),
        )
        .await;

        let mut cfg = SupervisorConfig::new(runtime_root.clone(), state_dir.clone());
        cfg.distribution.updater_base_url = server.base_url.clone();
        cfg.distribution.minisign_public_key = kp.public_key().to_string();
        cfg.distribution.hello_ack_timeout = Duration::from_secs(3);
        cfg.distribution.drain_timeout = Duration::from_secs(10);

        let host = Arc::new(MockHostBridge::new(19084));
        let supervisor = DesktopWorkerSupervisor::new_with_lazy_distribution(
            cfg,
            Arc::new(InMemoryPrefs::new(false, None)),
            host.clone(),
            Arc::new(RecordingEventSink::new()),
        );

        supervisor.enable().await.expect("enable v0.1.0");
        // Leave 3 active tasks that are never cleared; Force mode must NOT wait for drain.
        host.set_active_tasks(3);

        let host_bg = Arc::clone(&host);
        let marker_bg = v2_marker.clone();
        let driver = tokio::spawn(async move {
            for _ in 0..150 {
                if marker_bg.is_file() {
                    host_bg.emit_worker_online("worker-managed-sidecar-test");
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });

        let started = tokio::time::Instant::now();
        let result = supervisor
            .install_core_update(CoreUpdateDrainMode::Force)
            .await
            .expect("force core update should succeed");
        let elapsed = started.elapsed();
        driver.await.expect("driver task");

        assert!(
            elapsed < Duration::from_secs(3),
            "force update should bypass drain timeout (elapsed={elapsed:?})"
        );
        assert!(
            !host.draining_notified.load(Ordering::Relaxed),
            "force update should not enter draining wait"
        );
        assert!(!result.rolled_back);
        assert_eq!(result.installed_version, "0.2.0");
        assert!(result.old_version_cleaned);
        assert!(!layout.version_dir("0.1.0").expect("v1 dir").exists());

        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn migrate_insufficient_disk_space_fails_without_stopping_running_sidecar() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source_root = dir.path().join("worker-runtime");
        let state_dir = dir.path().join("worker-state");
        let layout = WorkerLayout::new(source_root.clone(), state_dir.clone());
        install_fake_worker_script(&layout, "0.1.0", healthy_sidecar_script());
        fs::create_dir_all(layout.models_dir()).expect("models dir");
        fs::write(layout.models_dir().join("big.bin"), vec![1u8; 4096]).expect("write big");

        let host = Arc::new(MockHostBridge::new(23471));
        let supervisor = DesktopWorkerSupervisor::new_with_storage_components(
            SupervisorConfig::new(source_root.clone(), state_dir),
            Arc::new(InMemoryPrefs::new(false, None)),
            host.clone(),
            Arc::new(LocalActiveCoreProvider),
            Arc::new(RecordingEventSink::new()),
            Arc::new(FixedDiskSpaceChecker { available: 128 }),
        );

        let _ = supervisor.enable().await.expect("enable");
        let target_root = dir.path().join("small-disk-target");
        let err = supervisor
            .migrate_runtime_root(target_root.to_str().unwrap())
            .await
            .expect_err("insufficient space must fail");

        assert_eq!(err.code, "INSUFFICIENT_DISK_SPACE");
        assert!(
            !host.draining_notified.load(Ordering::Relaxed),
            "sidecar must NEVER be stopped when target disk space is insufficient"
        );
        assert_eq!(
            supervisor.state().process_state,
            DesktopWorkerProcessState::Running
        );
        assert!(!target_root.exists());

        supervisor.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn core_update_startup_exit_failure_rolls_back_active_pointer_and_restarts_old_version() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime_root = dir.path().join("worker-runtime");
        let state_dir = dir.path().join("worker-state");
        let layout = WorkerLayout::new(runtime_root.clone(), state_dir.clone());
        let kp = Arc::new(
            crate::worker_sidecar::distribution::test_support::TestMinisignKeypair::from_seed(
                [25u8; 32],
                *b"ROLLBK01",
            ),
        );
        let v1_starts = dir.path().join("v1-starts.log");
        let v1_script = format!(
            "#!/bin/sh\necho up >> '{}'\nwhile IFS= read -r line; do\n  case \"$line\" in *shutdown*) exit 0 ;; esac\ndone\nexit 0\n",
            v1_starts.display()
        );
        install_fake_worker_script(&layout, "0.1.0", &v1_script);

        // Broken v0.2.0 exits with code 10 (protocol incompatible) before HelloAck.
        let broken_v2_script = "#!/bin/sh\nexit 10\n";
        let server = MockUpdaterServer::start(
            Arc::clone(&kp),
            signed_script_release(&kp, "0.2.0", broken_v2_script),
        )
        .await;

        let mut cfg = SupervisorConfig::new(runtime_root.clone(), state_dir.clone());
        cfg.distribution.updater_base_url = server.base_url.clone();
        cfg.distribution.minisign_public_key = kp.public_key().to_string();
        cfg.distribution.hello_ack_timeout = Duration::from_secs(2);

        let host = Arc::new(MockHostBridge::new(19085));
        let sink = Arc::new(RecordingEventSink::new());
        let supervisor = DesktopWorkerSupervisor::new_with_lazy_distribution(
            cfg,
            Arc::new(InMemoryPrefs::new(false, None)),
            host,
            sink.clone(),
        );

        supervisor.enable().await.expect("enable v0.1.0");
        tokio::time::sleep(Duration::from_millis(60)).await;

        let result = supervisor
            .install_core_update(CoreUpdateDrainMode::Force)
            .await
            .expect("rollback should return structured result");

        assert!(result.rolled_back);
        assert_eq!(result.installed_version, "0.1.0");
        assert!(!result.old_version_cleaned);
        assert!(
            result
                .rollback_reason
                .as_deref()
                .is_some_and(|r| r.contains("exit") && r.contains("10")),
            "expected exit code 10 rollback reason, got {:?}",
            result.rollback_reason
        );
        assert_eq!(
            layout
                .read_active_pointer()
                .expect("read active")
                .expect("active pointer")
                .version,
            "0.1.0",
            "active.json must be rolled back to 0.1.0"
        );
        assert!(layout.version_dir("0.1.0").expect("v1 dir").is_dir());
        assert_eq!(
            result.state.process_state,
            DesktopWorkerProcessState::Running
        );
        assert_eq!(
            result.state.installed_core_version.as_deref(),
            Some("0.1.0")
        );
        assert!(
            result
                .state
                .last_exit_error
                .as_deref()
                .is_some_and(|msg| msg.contains("rolled back to 0.1.0")),
            "state must surface rollback alert: {:?}",
            result.state.last_exit_error
        );

        // Verify v0.1.0 was actually started twice (initial + post-rollback restart).
        let mut start_lines = 0usize;
        for _ in 0..50 {
            if let Ok(content) = fs::read_to_string(&v1_starts) {
                start_lines = content.lines().count();
                if start_lines >= 2 {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            start_lines >= 2,
            "old version 0.1.0 must be restarted after rollback (starts={start_lines})"
        );

        supervisor.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn core_update_hello_ack_timeout_rolls_back_and_brings_old_version_back_online() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime_root = dir.path().join("worker-runtime");
        let state_dir = dir.path().join("worker-state");
        let layout = WorkerLayout::new(runtime_root.clone(), state_dir.clone());
        let kp = Arc::new(
            crate::worker_sidecar::distribution::test_support::TestMinisignKeypair::from_seed(
                [26u8; 32],
                *b"ROLLBK02",
            ),
        );
        let healthy_script = "#!/bin/sh\nwhile IFS= read -r line; do\n  case \"$line\" in *shutdown*) exit 0 ;; esac\ndone\nexit 0\n";
        install_fake_worker_script(&layout, "0.1.0", healthy_script);

        // Hanging v0.2.0 stays alive but never emits HelloAck Online.
        let server = MockUpdaterServer::start(
            Arc::clone(&kp),
            signed_script_release(&kp, "0.2.0", healthy_script),
        )
        .await;

        let mut cfg = SupervisorConfig::new(runtime_root.clone(), state_dir.clone());
        cfg.distribution.updater_base_url = server.base_url.clone();
        cfg.distribution.minisign_public_key = kp.public_key().to_string();
        cfg.distribution.hello_ack_timeout = Duration::from_millis(250);
        cfg.distribution.upgrade_max_start_attempts = 1;

        let supervisor = DesktopWorkerSupervisor::new_with_lazy_distribution(
            cfg,
            Arc::new(InMemoryPrefs::new(false, None)),
            Arc::new(MockHostBridge::new(19086)),
            Arc::new(RecordingEventSink::new()),
        );

        supervisor.enable().await.expect("enable v0.1.0");
        let result = supervisor
            .install_core_update(CoreUpdateDrainMode::Force)
            .await
            .expect("timeout rollback should succeed");

        assert!(result.rolled_back);
        assert_eq!(result.installed_version, "0.1.0");
        assert!(
            result
                .rollback_reason
                .as_deref()
                .is_some_and(|r| r.contains("timed out")),
            "expected timeout rollback reason, got {:?}",
            result.rollback_reason
        );
        assert_eq!(
            layout
                .read_active_pointer()
                .expect("read active")
                .expect("pointer")
                .version,
            "0.1.0"
        );
        assert_eq!(
            result.state.process_state,
            DesktopWorkerProcessState::Running
        );

        supervisor.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn offline_core_package_import_verifies_minisign_hello_ack_and_gcs_old_version() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime_root = dir.path().join("worker-runtime");
        let state_dir = dir.path().join("worker-state");
        let layout = WorkerLayout::new(runtime_root.clone(), state_dir.clone());
        let kp = Arc::new(
            crate::worker_sidecar::distribution::test_support::TestMinisignKeypair::from_seed(
                [27u8; 32],
                *b"OFFCR001",
            ),
        );
        let healthy_script = "#!/bin/sh\nwhile IFS= read -r line; do\n  case \"$line\" in *shutdown*) exit 0 ;; esac\ndone\nexit 0\n";
        install_fake_worker_script(&layout, "0.1.0", healthy_script);

        let v2_marker = dir.path().join("offline-v2-started");
        let v2_script = format!(
            "#!/bin/sh\necho offline-v2 > '{}'\nwhile IFS= read -r line; do\n  case \"$line\" in *shutdown*) exit 0 ;; esac\ndone\nexit 0\n",
            v2_marker.display()
        );
        let archive_bytes = crate::worker_sidecar::distribution::test_support::build_tar_gz_bytes(
            &[("stravia-worker", v2_script.as_bytes())],
        );
        let archive_path = dir.path().join("stravia-worker-0.3.0.tar.gz");
        let sig_path = dir.path().join("stravia-worker-0.3.0.tar.gz.minisig");
        fs::write(&archive_path, &archive_bytes).expect("write archive");
        fs::write(&sig_path, kp.sign(&archive_bytes)).expect("write sig");

        let mut cfg = SupervisorConfig::new(runtime_root.clone(), state_dir.clone());
        cfg.distribution.minisign_public_key = kp.public_key().to_string();
        cfg.distribution.hello_ack_timeout = Duration::from_secs(3);

        let host = Arc::new(MockHostBridge::new(19087));
        let supervisor = DesktopWorkerSupervisor::new_with_lazy_distribution(
            cfg,
            Arc::new(InMemoryPrefs::new(false, None)),
            host.clone(),
            Arc::new(RecordingEventSink::new()),
        );

        supervisor.enable().await.expect("enable v0.1.0");

        let host_bg = Arc::clone(&host);
        let marker_bg = v2_marker.clone();
        let driver = tokio::spawn(async move {
            for _ in 0..150 {
                if marker_bg.is_file() {
                    host_bg.emit_worker_online("worker-managed-sidecar-test");
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });

        let import_res = supervisor
            .import_offline_package(OfflinePackageImportRequest {
                package_kind: OfflinePackageKind::WorkerCore,
                archive_path: archive_path.to_string_lossy().into_owned(),
                signature_path: None,
                version: Some("0.3.0".to_string()),
                variant: None,
                drain_mode: CoreUpdateDrainMode::Force,
            })
            .await
            .expect("signed offline core import should succeed");
        driver.await.expect("driver");

        assert!(import_res.provenance.trusted_by_stravia_minisign);
        let core_install = import_res.core_install.expect("core_install present");
        assert!(!core_install.rolled_back);
        assert_eq!(core_install.installed_version, "0.3.0");
        assert!(core_install.old_version_cleaned);
        assert!(!layout.version_dir("0.1.0").expect("v1 dir").exists());

        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn migrate_copy_and_sha256_failures_rollback_target_and_restore_sidecar() {
        for (fail_copy_after_files, corrupt_target_after_copy) in [(Some(1), false), (None, true)] {
            let dir = tempfile::tempdir().expect("tempdir");
            let source_root = dir.path().join("worker-runtime");
            let state_dir = dir.path().join("worker-state");
            let layout = WorkerLayout::new(source_root.clone(), state_dir.clone());
            install_fake_worker_script(&layout, "0.1.0", healthy_sidecar_script());
            fs::create_dir_all(layout.models_dir()).expect("models dir");
            fs::write(layout.models_dir().join("one.bin"), b"original-one").expect("one");
            fs::write(layout.models_dir().join("two.bin"), b"original-two").expect("two");

            let prefs = Arc::new(InMemoryPrefs::new(false, None));
            let supervisor = DesktopWorkerSupervisor::new_with_components(
                SupervisorConfig::new(source_root.clone(), state_dir),
                prefs.clone(),
                Arc::new(MockHostBridge::new(23471)),
                Arc::new(LocalActiveCoreProvider),
                Arc::new(RecordingEventSink::new()),
            );

            let _ = supervisor.enable().await.expect("enable");
            let target_root = dir.path().join("failed-target");
            let err = supervisor
                .migrate_runtime_root_with_options(
                    target_root.to_str().unwrap(),
                    MigrationTransferOptions {
                        force_cross_fs_copy: true,
                        fail_copy_after_files,
                        corrupt_target_after_copy,
                    },
                )
                .await
                .expect_err("simulated failure must fail migration");

            assert_eq!(err.code, "MIGRATION_FAILED");
            assert!(
                !target_root.exists(),
                "partial target must be cleaned on rollback"
            );
            assert_eq!(
                fs::read(source_root.join("models/one.bin")).expect("source intact"),
                b"original-one"
            );
            assert_eq!(
                fs::read(source_root.join("models/two.bin")).expect("source intact"),
                b"original-two"
            );
            assert_eq!(prefs.load().expect("prefs").worker_runtime_root, None);
            assert_eq!(
                supervisor.state().process_state,
                DesktopWorkerProcessState::Running,
                "sidecar must be restored to Running after migration rollback"
            );

            supervisor.shutdown().await;
        }
    }

    #[tokio::test]
    async fn migrate_rejects_self_descendant_and_concurrent_reentrancy() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source_root = dir.path().join("worker-runtime");
        let state_dir = dir.path().join("worker-state");
        fs::create_dir_all(&source_root).expect("create source");

        let supervisor = DesktopWorkerSupervisor::new_with_components(
            SupervisorConfig::new(source_root.clone(), state_dir),
            Arc::new(InMemoryPrefs::new(false, None)),
            Arc::new(MockHostBridge::new(23471)),
            Arc::new(LocalActiveCoreProvider),
            Arc::new(RecordingEventSink::new()),
        );

        let self_err = supervisor
            .migrate_runtime_root(source_root.to_str().unwrap())
            .await
            .expect_err("self migration rejected");
        assert_eq!(self_err.code, "INVALID_MIGRATION_TARGET");

        let child_err = supervisor
            .migrate_runtime_root(source_root.join("sub/dir").to_str().unwrap())
            .await
            .expect_err("descendant migration rejected");
        assert_eq!(child_err.code, "INVALID_MIGRATION_TARGET");

        let _active_guard =
            StorageOpGuard::try_acquire(&supervisor.storage_op_in_progress).expect("acquire guard");
        let target_root = dir.path().join("another-target");
        let reentrant_err = supervisor
            .migrate_runtime_root(target_root.to_str().unwrap())
            .await
            .expect_err("concurrent migration rejected");
        assert_eq!(reentrant_err.code, "MIGRATION_IN_PROGRESS");

        let purge_err = supervisor
            .purge_storage(vec![WorkerStoragePurgeScope::Models], true)
            .await
            .expect_err("purge during migration rejected");
        assert_eq!(purge_err.code, "WORKER_MUST_BE_STOPPED");

        drop(_active_guard);
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn purge_rejects_running_or_enabled_sidecar() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime_root = dir.path().join("worker-runtime");
        let state_dir = dir.path().join("worker-state");
        let layout = WorkerLayout::new(runtime_root.clone(), state_dir.clone());
        install_fake_worker_script(&layout, "0.1.0", healthy_sidecar_script());

        let supervisor = DesktopWorkerSupervisor::new_with_components(
            SupervisorConfig::new(runtime_root, state_dir),
            Arc::new(InMemoryPrefs::new(false, None)),
            Arc::new(MockHostBridge::new(23471)),
            Arc::new(LocalActiveCoreProvider),
            Arc::new(RecordingEventSink::new()),
        );

        let _ = supervisor.enable().await.expect("enable");
        let err = supervisor
            .purge_storage(vec![WorkerStoragePurgeScope::Models], true)
            .await
            .expect_err("running sidecar must reject purge");
        assert_eq!(err.code, "WORKER_MUST_BE_STOPPED");
        let err = supervisor
            .import_offline_package(OfflinePackageImportRequest {
                package_kind: OfflinePackageKind::EngineLlama,
                archive_path: "unused.tar.gz".into(),
                signature_path: None,
                version: None,
                variant: None,
                drain_mode: CoreUpdateDrainMode::Force,
            })
            .await
            .expect_err("force cannot bypass the stopped gate");
        assert_eq!(err.code, "WORKER_MUST_BE_STOPPED");

        supervisor.shutdown().await;
    }

    #[tokio::test]
    #[ignore = "requires STRAVIA_TEST_WORKER_BIN and STRAVIA_TEST_LLAMA_ARCHIVE"]
    async fn stopped_sidecar_imports_purges_and_reinstalls_verified_text_engine() {
        let dir = tempfile::tempdir().unwrap();
        let supervisor = DesktopWorkerSupervisor::new_with_components(
            SupervisorConfig::new(dir.path().join("runtime"), dir.path().join("state")),
            Arc::new(InMemoryPrefs::new(false, None)),
            Arc::new(MockHostBridge::new(23471)),
            Arc::new(LocalActiveCoreProvider),
            Arc::new(RecordingEventSink::new()),
        );
        let layout = supervisor.layout();
        let bin_dir = layout.version_dir("1.0.0").unwrap();
        fs::create_dir_all(&bin_dir).unwrap();
        std::os::unix::fs::symlink(
            std::env::var_os("STRAVIA_TEST_WORKER_BIN").unwrap(),
            bin_dir.join("stravia-worker"),
        )
        .unwrap();
        layout
            .write_active_pointer(&ActiveBinaryPointer {
                version: "1.0.0".into(),
                binary_rel_path: "stravia-worker".into(),
                sha256: None,
                updated_at_ms: 1,
            })
            .unwrap();
        let request = OfflinePackageImportRequest {
            package_kind: OfflinePackageKind::EngineLlama,
            archive_path: std::env::var("STRAVIA_TEST_LLAMA_ARCHIVE").unwrap(),
            signature_path: None,
            version: None,
            variant: Some("cpu".into()),
            drain_mode: CoreUpdateDrainMode::Graceful,
        };
        let first = supervisor
            .import_offline_package(request.clone())
            .await
            .unwrap();
        assert!(Path::new(&first.install_dir).join("libllama.so").is_file());
        assert!(supervisor.state().disk_usage_breakdown.engine_llama > 0);
        let purged = supervisor
            .purge_storage(vec![WorkerStoragePurgeScope::EngineLlama], false)
            .await
            .unwrap();
        assert_eq!(purged.disk_usage_breakdown.engine_llama, 0);
        let second = supervisor.import_offline_package(request).await.unwrap();
        assert_eq!(
            first.provenance.archive_sha256,
            second.provenance.archive_sha256
        );
        assert!(Path::new(&second.install_dir).join("libllama.so").is_file());
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn purge_returns_route_and_delete_guard_blockers_and_succeeds_when_forced() {
        use stravia_core::{
            config::GatewayConfig,
            db::{
                identity::RouteId,
                models::{CreateTarget, PutRoute, RoutePurpose, TargetConfigMode},
            },
            storage::MemoryStorage,
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let runtime_root = dir.path().join("worker-runtime");
        let state_dir = dir.path().join("worker-state");
        let layout = WorkerLayout::new(runtime_root.clone(), state_dir.clone());

        // Populate all 5 storage tiers.
        install_fake_worker_script(&layout, "0.4.0", healthy_sidecar_script());
        fs::create_dir_all(layout.engine_audio_dir().join("v1-cpu")).expect("engine-audio");
        fs::write(
            layout.engine_audio_dir().join("v1-cpu/lib.so"),
            vec![1u8; 300],
        )
        .expect("audio");
        fs::create_dir_all(layout.iris_bundle_dir().join("v1")).expect("iris-bundle");
        fs::write(
            layout.iris_bundle_dir().join("v1/libcef.so"),
            vec![2u8; 400],
        )
        .expect("iris");
        fs::write(
            layout.components_active_pointer_path(),
            serde_json::to_vec(&serde_json::json!({
                "engine-audio": { "version": "v1-cpu" },
                "iris-bundle": { "version": "v1" }
            }))
            .expect("json"),
        )
        .expect("components active.json");
        fs::create_dir_all(layout.models_dir().join("blobs")).expect("models");
        fs::write(layout.models_dir().join("blobs/m.gguf"), vec![3u8; 600]).expect("model");
        fs::create_dir_all(layout.logs_dir()).expect("logs");
        fs::write(layout.log_file_path(), vec![4u8; 100]).expect("log");

        // Build real Gateway with MemoryStorage + custom WorkerDeleteGuard (simulating EE profile blocker).
        let guard = Arc::new(StaticTestDeleteGuard {
            blockers: vec![ResourceBlocker::new(
                "ee_browser_profile",
                "prof-local-1",
                "work-browser",
                Some("Named profile bound to local worker".to_string()),
            )],
        });
        let storage = Arc::new(MemoryStorage::new(Vec::new(), Vec::new(), Vec::new()));
        let gateway = Gateway::builder(GatewayConfig {
            data_dir: dir.path().join("gateway-data"),
            ..Default::default()
        })
        .storage(storage)
        .worker_delete_guard(guard)
        .build()
        .await
        .expect("build gateway");

        // Create managed_sidecar worker and bind a route target in model_backends.
        let worker = gateway
            .storage
            .workers()
            .get_or_create_managed_sidecar(CreateManagedSidecarWorker::default())
            .await
            .expect("create managed sidecar");

        gateway
            .storage
            .routes()
            .put(PutRoute {
                id: None,
                model_id: RouteId::from("local-tts-route"),
                display_name: None,
                purpose: Some(RoutePurpose::AudioSpeech),
                default_thinking_level: None,
                billing: None,
                selection_strategy: "priority".to_string(),
                is_enabled: true,
                targets: Some(vec![CreateTarget {
                    provider_id: String::new(),
                    worker_id: Some(worker.id.clone()),
                    worker_engine_id: Some("audio.cpp".to_string()),
                    model: "kokoro-82m".to_string(),
                    enabled: true,
                    priority: Some(1),
                    first_token_timeout_ms: Some(30_000),
                    target_retry_budget: Some(0),
                    target_cooldown_ms: Some(0),
                    max_queue_wait_ms: None,
                    config_mode: Some(TargetConfigMode::Shared),
                    thinking_level_map: vec![],
                }]),
            })
            .await
            .expect("put route");

        let events = Arc::new(RecordingEventSink::new());
        let supervisor = DesktopWorkerSupervisor::new_with_components(
            SupervisorConfig::new(runtime_root.clone(), state_dir.clone()),
            Arc::new(InMemoryPrefs::new(false, None)),
            Arc::new(GatewayBackedTestHostBridge {
                gateway: gateway.clone(),
                port: 23471,
            }),
            Arc::new(LocalActiveCoreProvider),
            events.clone(),
        );

        // 1. Unforced purge must fail with RESOURCE_IN_USE containing both blockers.
        let err = supervisor
            .purge_storage(
                vec![
                    WorkerStoragePurgeScope::WorkerCore,
                    WorkerStoragePurgeScope::EngineAudio,
                    WorkerStoragePurgeScope::Models,
                ],
                false,
            )
            .await
            .expect_err("referenced worker purge without force must fail");
        assert_eq!(err.code, "RESOURCE_IN_USE");
        assert_eq!(err.blockers.len(), 2);
        assert!(
            err.blockers
                .iter()
                .any(|b| b.kind == "route" && b.label == "local-tts-route")
        );
        assert!(
            err.blockers
                .iter()
                .any(|b| b.kind == "ee_browser_profile" && b.id == "prof-local-1")
        );
        // Nothing deleted yet.
        assert!(layout.models_dir().join("blobs/m.gguf").is_file());

        // 2. Confirmed purge (force_with_references = true) deletes ONLY selected scopes,
        // reconciles active.json, updates disk_usage_breakdown, and emits state-changed event.
        let events_before = events.events.lock().expect("events lock").len();
        let after = supervisor
            .purge_storage(
                vec![
                    WorkerStoragePurgeScope::WorkerCore,
                    WorkerStoragePurgeScope::EngineAudio,
                    WorkerStoragePurgeScope::Models,
                ],
                true,
            )
            .await
            .expect("confirmed purge must succeed");

        assert!(after.installed_core_version.is_none());
        assert_eq!(after.disk_usage_breakdown.worker_core, 0);
        assert_eq!(after.disk_usage_breakdown.engine_audio, 0);
        assert_eq!(after.disk_usage_breakdown.models, 0);
        assert_eq!(after.disk_usage_breakdown.iris_bundle, 400);
        assert_eq!(after.disk_usage_breakdown.worker_state, 100);
        assert!(!layout.worker_bin_dir().exists());
        assert!(!layout.engine_audio_dir().exists());
        assert!(!layout.models_dir().exists());
        assert!(layout.iris_bundle_dir().join("v1/libcef.so").is_file());
        assert!(layout.log_file_path().is_file());

        // components/active.json kept iris-bundle and removed engine-audio.
        let active: serde_json::Value = serde_json::from_slice(
            &fs::read(layout.components_active_pointer_path()).expect("active.json"),
        )
        .expect("parse active.json");
        assert!(active.get("engine-audio").is_none());
        assert!(active.get("iris-bundle").is_some());

        assert!(
            events.events.lock().expect("events lock").len() > events_before,
            "purge must emit desktop-worker-state-changed"
        );

        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn disable_synchronously_releases_managed_sidecar_quota_via_host_bridge() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime_root = dir.path().join("worker-runtime");
        let state_dir = dir.path().join("worker-state");
        let layout = WorkerLayout::new(runtime_root.clone(), state_dir.clone());
        install_fake_worker_script(&layout, "0.1.0", healthy_sidecar_script());

        let bridge = Arc::new(MockHostBridge::new(23480));
        let supervisor = DesktopWorkerSupervisor::new_with_components(
            SupervisorConfig::new(runtime_root, state_dir),
            Arc::new(InMemoryPrefs::new(false, None)),
            Arc::clone(&bridge) as Arc<dyn SidecarHostBridge>,
            Arc::new(LocalActiveCoreProvider),
            Arc::new(RecordingEventSink::new()),
        );

        let enabled = supervisor.enable().await.expect("enable");
        assert_eq!(enabled.process_state, DesktopWorkerProcessState::Running);

        let disabled = supervisor.disable().await.expect("disable");
        assert!(!disabled.enabled);
        assert_eq!(disabled.process_state, DesktopWorkerProcessState::Stopped);

        let log = bridge.events_log.lock().expect("log lock").clone();
        assert!(
            log.iter()
                .any(|entry| entry == "disconnect:worker-managed-sidecar-test:disabled_by_user"),
            "handle_disable must synchronously invoke disconnect_managed_sidecar before returning, got {log:?}"
        );

        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn core_update_and_offline_import_reject_when_storage_op_in_progress() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime_root = dir.path().join("worker-runtime");
        let state_dir = dir.path().join("worker-state");

        let supervisor = DesktopWorkerSupervisor::new_with_components(
            SupervisorConfig::new(runtime_root, state_dir),
            Arc::new(InMemoryPrefs::new(false, None)),
            Arc::new(MockHostBridge::new(23481)),
            Arc::new(LocalActiveCoreProvider),
            Arc::new(RecordingEventSink::new()),
        );

        // Hold the StorageOpGuard directly to simulate an active migration/purge.
        let _held_guard = StorageOpGuard::try_acquire(&supervisor.storage_op_in_progress)
            .expect("acquire storage_op_in_progress");

        let update_err = supervisor
            .install_core_update(CoreUpdateDrainMode::Graceful)
            .await
            .expect_err("install_core_update must reject while storage op is active");
        assert_eq!(update_err.code, "MIGRATION_IN_PROGRESS");

        let import_err = supervisor
            .import_offline_package(OfflinePackageImportRequest {
                package_kind: OfflinePackageKind::WorkerCore,
                archive_path: dir
                    .path()
                    .join("missing.tar.gz")
                    .to_string_lossy()
                    .into_owned(),
                signature_path: None,
                version: Some("1.0.0".to_string()),
                variant: None,
                drain_mode: CoreUpdateDrainMode::Graceful,
            })
            .await
            .expect_err("import_offline_package must reject while storage op is active");
        assert_eq!(import_err.code, "MIGRATION_IN_PROGRESS");

        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn same_version_core_update_hello_ack_failure_restores_previous_binary() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime_root = dir.path().join("worker-runtime");
        let state_dir = dir.path().join("worker-state");
        let layout = WorkerLayout::new(runtime_root.clone(), state_dir.clone());
        let marker_file = dir.path().join("active_marker.txt");

        let good_script = format!(
            r#"#!/bin/sh
echo "good-v1" > "{marker}"
while IFS= read -r line; do
  case "$line" in
    *'"op":"shutdown"'*) exit 0 ;;
  esac
done
exit 0
"#,
            marker = marker_file.display()
        );
        install_fake_worker_script(&layout, "1.0.0", &good_script);

        // Same version "1.0.0" but broken binary that exits immediately with code 2 (fatal).
        let bad_script = format!(
            r#"#!/bin/sh
echo "bad-v1" > "{marker}"
exit 2
"#,
            marker = marker_file.display()
        );
        let keypair = Arc::new(
            crate::worker_sidecar::distribution::test_support::TestMinisignKeypair::from_seed(
                [0x42; 32],
                *b"WRTSAME1",
            ),
        );
        let bad_release = signed_script_release(&keypair, "1.0.0", &bad_script);
        let server = MockUpdaterServer::start(Arc::clone(&keypair), bad_release).await;

        let mut cfg = SupervisorConfig::new(runtime_root, state_dir);
        cfg.distribution.updater_base_url = server.base_url.clone();
        cfg.distribution.minisign_public_key = keypair.public_key().to_string();
        cfg.distribution.hello_ack_timeout = Duration::from_millis(500);
        cfg.distribution.upgrade_max_start_attempts = 1;

        let bridge = Arc::new(MockHostBridge::new(23482));
        let supervisor = DesktopWorkerSupervisor::new_with_components(
            cfg,
            Arc::new(InMemoryPrefs::new(false, None)),
            Arc::clone(&bridge) as Arc<dyn SidecarHostBridge>,
            Arc::new(LocalActiveCoreProvider),
            Arc::new(RecordingEventSink::new()),
        );

        let started = supervisor.enable().await.expect("enable good v1.0.0");
        assert_eq!(started.process_state, DesktopWorkerProcessState::Running);

        // Attempt same-version update to broken 1.0.0 -> HelloAck fails -> must restore good 1.0.0!
        let result = supervisor
            .install_core_update(CoreUpdateDrainMode::Force)
            .await
            .expect("same-version rollback should return rolled_back=true");
        assert!(result.rolled_back);
        assert_eq!(result.installed_version, "1.0.0");
        assert_eq!(
            result.state.process_state,
            DesktopWorkerProcessState::Running
        );

        // Verify the on-disk binary was restored to the original good script and no .backup-* remains.
        let restored_binary = fs::read_to_string(
            layout
                .version_dir("1.0.0")
                .expect("version dir")
                .join("stravia-worker"),
        )
        .expect("read restored binary");
        assert!(
            restored_binary.contains("good-v1"),
            "previous working binary must be restored intact, got: {restored_binary}"
        );
        let leftover_backups: Vec<_> = fs::read_dir(layout.worker_bin_dir())
            .expect("read worker-bin")
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".backup-"))
            .collect();
        assert!(
            leftover_backups.is_empty(),
            "no .backup-* directories should remain after rollback"
        );

        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn consecutive_crash_count_resets_after_healthy_stability_and_hello_ack() {
        // Part A: resets after staying alive past `healthy_stability_window`.
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let runtime_root = dir.path().join("worker-runtime");
            let state_dir = dir.path().join("worker-state");
            let layout = WorkerLayout::new(runtime_root.clone(), state_dir.clone());
            let count_file = dir.path().join("count.txt");

            // Crash on attempt 1, then stay healthy on attempt 2.
            let script = format!(
                r#"#!/bin/sh
echo x >> "{count}"
n=$(wc -l < "{count}")
if [ "$n" -le 1 ]; then
  exit 1
fi
while IFS= read -r line; do
  case "$line" in
    *'"op":"shutdown"'*) exit 0 ;;
  esac
done
exit 0
"#,
                count = count_file.display()
            );
            install_fake_worker_script(&layout, "0.1.0", &script);

            let mut cfg = SupervisorConfig::new(runtime_root, state_dir);
            cfg.backoff_schedule = vec![Duration::from_millis(20)];
            cfg.healthy_stability_window = Duration::from_millis(80);

            let supervisor = DesktopWorkerSupervisor::new_with_components(
                cfg,
                Arc::new(InMemoryPrefs::new(false, None)),
                Arc::new(MockHostBridge::new(23483)),
                Arc::new(LocalActiveCoreProvider),
                Arc::new(RecordingEventSink::new()),
            );

            let _ = supervisor.enable().await.expect("enable");
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            loop {
                let s = supervisor.state();
                let launches = fs::read_to_string(&count_file)
                    .map(|c| c.lines().count())
                    .unwrap_or(0);
                if launches >= 2
                    && s.process_state == DesktopWorkerProcessState::Running
                    && s.consecutive_crash_count == 0
                {
                    assert!(s.last_exit_error.is_none());
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for stability window crash-counter reset; state={s:?}"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            supervisor.shutdown().await;
        }

        // Part B: resets immediately when WorkerRuntimeConnectionState::Online arrives.
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let runtime_root = dir.path().join("worker-runtime");
            let state_dir = dir.path().join("worker-state");
            let layout = WorkerLayout::new(runtime_root.clone(), state_dir.clone());
            let count_file = dir.path().join("count.txt");

            let script = format!(
                r#"#!/bin/sh
echo x >> "{count}"
n=$(wc -l < "{count}")
if [ "$n" -le 1 ]; then
  exit 1
fi
while IFS= read -r line; do
  case "$line" in
    *'"op":"shutdown"'*) exit 0 ;;
  esac
done
exit 0
"#,
                count = count_file.display()
            );
            install_fake_worker_script(&layout, "0.1.0", &script);

            let mut cfg = SupervisorConfig::new(runtime_root, state_dir);
            cfg.backoff_schedule = vec![Duration::from_millis(20)];
            // Long stability window so only HelloAck Online event can trigger the reset.
            cfg.healthy_stability_window = Duration::from_secs(60);

            let bridge = Arc::new(MockHostBridge::new(23484));
            let supervisor = DesktopWorkerSupervisor::new_with_components(
                cfg,
                Arc::new(InMemoryPrefs::new(false, None)),
                Arc::clone(&bridge) as Arc<dyn SidecarHostBridge>,
                Arc::new(LocalActiveCoreProvider),
                Arc::new(RecordingEventSink::new()),
            );

            let _ = supervisor.enable().await.expect("enable");
            // Wait until attempt 2 is Running with consecutive_crash_count == 1.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            loop {
                let s = supervisor.state();
                let launches = fs::read_to_string(&count_file)
                    .map(|c| c.lines().count())
                    .unwrap_or(0);
                if launches >= 2
                    && s.process_state == DesktopWorkerProcessState::Running
                    && s.consecutive_crash_count == 1
                {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for retry launch; state={s:?}"
                );
                tokio::time::sleep(Duration::from_millis(15)).await;
            }

            bridge.emit_worker_online("worker-managed-sidecar-test");

            let reset_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                let s = supervisor.state();
                if s.consecutive_crash_count == 0 {
                    assert!(s.last_exit_error.is_none());
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < reset_deadline,
                    "timed out waiting for HelloAck Online crash-counter reset; state={s:?}"
                );
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            supervisor.shutdown().await;
        }
    }
}
