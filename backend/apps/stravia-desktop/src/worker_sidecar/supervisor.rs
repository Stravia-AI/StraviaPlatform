use std::{
    io,
    path::PathBuf,
    pin::Pin,
    process::ExitStatus,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use parking_lot::RwLock;
use serde::Serialize;
use stravia_core::{
    Gateway,
    error::ResourceBlocker,
    worker::{CreateManagedSidecarWorker, WorkerListFilter},
};
use stravia_worker_contract::{DeploymentMode, RedactedSecret};
use tauri::Emitter;
use tokio::{
    process::Command,
    sync::{mpsc, oneshot},
};

use crate::desktop_gateway_runtime::{DesktopGatewayRuntime, DesktopPreferenceStore};

use super::{
    DEFAULT_BACKOFF_SCHEDULE, DEFAULT_MAX_CONSECUTIVE_CRASHES, DEFAULT_SHUTDOWN_DRAIN_TIMEOUT,
    DESKTOP_WORKER_STATE_CHANGED_EVENT, DesktopWorkerError, DesktopWorkerOperationProgress,
    DesktopWorkerProcessState, DesktopWorkerState, LocalActiveCoreProvider,
    SIDECAR_EXIT_CONFIG_OR_PERMISSION, SIDECAR_EXIT_CREDENTIAL_REVOKED, SIDECAR_EXIT_OK,
    SIDECAR_EXIT_PROTOCOL_INCOMPATIBLE, SIDECAR_EXIT_RECOVERABLE, WorkerCoreProvider, WorkerLayout,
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
        Ok(record.id)
    }

    fn issue_bootstrap_token(&self, worker_id: &str) -> anyhow::Result<RedactedSecret> {
        self.gateway.sidecar_bootstrap().issue_for_worker(worker_id)
    }

    fn clear_bootstrap_token(&self, worker_id: &str) {
        let _ = self
            .gateway
            .sidecar_bootstrap()
            .clear_for_worker(worker_id);
    }

    fn current_platform_port(&self) -> u16 {
        self.runtime.current_port()
    }

    async fn notify_worker_draining(&self, worker_id: &str, reason: &str) {
        let _ = self
            .gateway
            .worker_connection_registry()
            .send_drain_notice(worker_id, true, Some(reason.to_string()))
            .await;
    }

    async fn notify_server_going_away(&self, worker_id: &str, reason: &str) {
        let registry = self.gateway.worker_connection_registry();
        registry
            .broadcast_server_going_away(0, Some(reason.to_string()))
            .await;
        let _ = registry
            .send_drain_notice(worker_id, true, Some(reason.to_string()))
            .await;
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

#[derive(Clone, Debug)]
pub(crate) struct SupervisorConfig {
    pub default_runtime_root: PathBuf,
    pub state_dir: PathBuf,
    pub backoff_schedule: Vec<Duration>,
    pub max_consecutive_crashes: u32,
    pub shutdown_drain_timeout: Duration,
}

impl SupervisorConfig {
    pub(crate) fn new(default_runtime_root: PathBuf, state_dir: PathBuf) -> Self {
        Self {
            default_runtime_root,
            state_dir,
            backoff_schedule: DEFAULT_BACKOFF_SCHEDULE.to_vec(),
            max_consecutive_crashes: DEFAULT_MAX_CONSECUTIVE_CRASHES,
            shutdown_drain_timeout: DEFAULT_SHUTDOWN_DRAIN_TIMEOUT,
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
    PauseForMigration {
        reply: oneshot::Sender<MigrationSuspendState>,
    },
    FinishMigration {
        restart_if_enabled: bool,
        reply: oneshot::Sender<Result<DesktopWorkerState, DesktopWorkerError>>,
    },
    VerifyStoppedForPurge {
        reply: oneshot::Sender<Result<WorkerLayout, DesktopWorkerError>>,
    },
    RefreshAfterPurge {
        reply: oneshot::Sender<DesktopWorkerState>,
    },
    PortSwitched {
        port: u16,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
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
    ) -> Arc<Self> {
        let config = SupervisorConfig::new(default_runtime_root, state_dir);
        let host_bridge = Arc::new(GatewaySidecarHostBridge::new(gateway, runtime));
        let core_provider = Arc::new(LocalActiveCoreProvider);
        let event_sink = Arc::new(TauriWorkerEventSink::new(app));
        Self::new_with_components(config, preferences, host_bridge, core_provider, event_sink)
    }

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

        let initial_state = DesktopWorkerState {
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
        };

        let state = Arc::new(RwLock::new(initial_state));
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let initial_port = host_bridge.current_platform_port();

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
        };
        tokio::spawn(actor.run());

        Arc::new(Self {
            cmd_tx,
            state,
            preferences,
            host_bridge,
            event_sink,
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
                let _ = tokio::task::spawn_blocking(move || {
                    rollback_migration_target(&rollback_validated);
                })
                .await;
                let _ = self.finish_migration(suspend.was_enabled).await;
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
            let _ = tokio::task::spawn_blocking(move || match outcome {
                TransferOutcome::Renamed => {
                    let _ = std::fs::rename(&rollback_validated.target_path, &rollback_source);
                    if rollback_validated.target_existed_empty {
                        let _ = std::fs::create_dir_all(&rollback_validated.target_path);
                    }
                }
                TransferOutcome::CopiedAndVerified | TransferOutcome::EmptySourceCreated => {
                    rollback_migration_target(&rollback_validated);
                }
            })
            .await;
            let _ = self.finish_migration(suspend.was_enabled).await;
            return Err(DesktopWorkerError::preference_save_failed(pref_err));
        }

        if outcome == TransferOutcome::CopiedAndVerified {
            let source_to_remove = source.clone();
            let remove_result = tokio::task::spawn_blocking(move || {
                remove_migration_source(&source_to_remove)
            })
            .await
            .map_err(|err| DesktopWorkerError::migration_failed(err.to_string()))
            .and_then(|res| res);
            if let Err(err) = remove_result {
                let _ = self.finish_migration(suspend.was_enabled).await;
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

        // Hard gate: MUST require process_state == Stopped && !enabled.
        let (check_tx, check_rx) = oneshot::channel();
        self.cmd_tx
            .send(SupervisorCommand::VerifyStoppedForPurge { reply: check_tx })
            .map_err(|_| DesktopWorkerError::supervisor_unavailable())?;
        let layout = check_rx
            .await
            .map_err(|_| DesktopWorkerError::supervisor_unavailable())??;

        // Reference protection: query model_backends + WorkerDeleteGuard unless explicitly forced.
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

        tokio::task::spawn_blocking(move || execute_scoped_purge(&layout, &scopes))
            .await
            .map_err(|err| DesktopWorkerError::purge_failed(err.to_string()))??;

        let (refresh_tx, refresh_rx) = oneshot::channel();
        self.cmd_tx
            .send(SupervisorCommand::RefreshAfterPurge { reply: refresh_tx })
            .map_err(|_| DesktopWorkerError::supervisor_unavailable())?;
        refresh_rx
            .await
            .map_err(|_| DesktopWorkerError::supervisor_unavailable())
    }

    pub(crate) fn notify_port_switched(&self, port: u16) {
        let _ = self.cmd_tx.send(SupervisorCommand::PortSwitched { port });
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
            }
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
            SupervisorCommand::PauseForMigration { reply } => {
                self.pending_backoff = None;
                let was_enabled = self.state.read().enabled;
                self.stop_active_child(false, "runtime_root_migration").await;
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
            SupervisorCommand::VerifyStoppedForPurge { reply } => {
                let state = self.snapshot();
                let result = if state.enabled
                    || state.process_state != DesktopWorkerProcessState::Stopped
                    || self.active_child.is_some()
                    || self.pending_backoff.is_some()
                {
                    Err(DesktopWorkerError::worker_must_be_stopped(
                        "Desktop worker must be disabled and stopped before purging storage.",
                    ))
                } else {
                    Ok(self.current_layout())
                };
                let _ = reply.send(result);
                false
            }
            SupervisorCommand::RefreshAfterPurge { reply } => {
                let layout = self.current_layout();
                let installed_core_version = layout
                    .read_active_binary()
                    .ok()
                    .flatten()
                    .map(|binary| binary.version);
                let disk_usage_breakdown = compute_disk_usage_breakdown(&layout);
                let snapshot = self.update_state(|state| {
                    state.installed_core_version = installed_core_version;
                    state.disk_usage_breakdown = disk_usage_breakdown;
                    state.last_exit_error = None;
                    state.operation_progress = None;
                });
                let _ = reply.send(snapshot);
                false
            }
            SupervisorCommand::PortSwitched { port } => {
                self.handle_port_switched(port).await;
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

        self.stop_active_child(false, "disabled_by_user").await;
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
                let _ = tree.force_kill_tree().await;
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

        Ok(self.update_state(|state| {
            state.process_state = DesktopWorkerProcessState::Running;
        }))
    }

    async fn stop_active_child(&mut self, server_going_away: bool, reason: &str) {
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
        if let Ok(line) = serde_json::to_string(&shutdown_frame) {
            let _ = child.write_stdin_line(&line).await;
        }
        child.close_stdin();

        let timeout = self.config.shutdown_drain_timeout;
        match tokio::time::timeout(timeout, child.wait()).await {
            Ok(Ok(_status)) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, "error waiting for sidecar graceful exit; force-killing process tree");
                let _ = child.force_kill_tree().await;
            }
            Err(_) => {
                tracing::warn!(
                    timeout_ms = timeout.as_millis() as u64,
                    "sidecar graceful drain timed out; force-killing process tree"
                );
                let _ = child.force_kill_tree().await;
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
                let max_crashes = self.config.max_consecutive_crashes.max(1);

                if next_count >= max_crashes {
                    self.clear_active_bootstrap_token();
                    self.update_state(|state| {
                        state.consecutive_crash_count = next_count;
                        state.process_state = DesktopWorkerProcessState::CrashedBackoffStopped;
                        state.last_exit_error = Some(format!(
                            "Sidecar crashed {next_count} consecutive times ({exit_label}); automatic restart paused. Check logs and restart manually."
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
                            "Sidecar exited unexpectedly ({exit_label}); retrying in {}ms ({next_count}/{max_crashes}).",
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
            let max_crashes = self.config.max_consecutive_crashes.max(1);
            if next_count >= max_crashes {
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
        worker_sidecar::ActiveBinaryPointer,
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
        events_log: Arc<Mutex<Vec<String>>>,
    }

    impl MockHostBridge {
        fn new(port: u16) -> Self {
            Self {
                port: AtomicU16::new(port),
                going_away_notified: AtomicBool::new(false),
                draining_notified: AtomicBool::new(false),
                token_counter: AtomicU16::new(0),
                events_log: Arc::new(Mutex::new(Vec::new())),
            }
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
            Duration::from_millis(15),
            Duration::from_millis(15),
            Duration::from_millis(15),
            Duration::from_millis(15),
            Duration::from_millis(15),
        ];
        cfg.max_consecutive_crashes = 5;

        let supervisor = DesktopWorkerSupervisor::new_with_components(
            cfg,
            Arc::new(InMemoryPrefs::new(false, None)),
            Arc::new(MockHostBridge::new(23471)),
            Arc::new(LocalActiveCoreProvider),
            Arc::new(RecordingEventSink::new()),
        );

        let _ = supervisor.enable().await.expect("enable");
        let tripped = wait_for_state(
            &supervisor,
            DesktopWorkerProcessState::CrashedBackoffStopped,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(tripped.consecutive_crash_count, 5);
        assert!(tripped.last_exit_error.is_some());

        let launches = fs::read_to_string(&count_file)
            .expect("count file")
            .lines()
            .count();
        assert_eq!(launches, 5, "should attempt exactly 5 times before circuit breaker trips");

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
        assert!(!alive, "grandchild {grandchild_pid} must be killed on shutdown timeout");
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
            let _ = self
                .gateway
                .sidecar_bootstrap()
                .clear_for_worker(worker_id);
        }

        fn current_platform_port(&self) -> u16 {
            self.port
        }

        async fn notify_worker_draining(&self, _worker_id: &str, _reason: &str) {}

        async fn notify_server_going_away(&self, _worker_id: &str, _reason: &str) {}

        async fn find_storage_purge_blockers(&self) -> anyhow::Result<Vec<ResourceBlocker>> {
            find_gateway_managed_sidecar_blockers(&self.gateway).await
        }
    }

    struct StaticTestDeleteGuard {
        blockers: Vec<ResourceBlocker>,
    }

    #[async_trait]
    impl stravia_core::worker::WorkerDeleteGuard for StaticTestDeleteGuard {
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
        assert_eq!(enabled_state.process_state, DesktopWorkerProcessState::Running);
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
        assert!(!source_root.exists(), "source must be deleted after SHA-256 verification");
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

    #[tokio::test]
    async fn migrate_copy_and_sha256_failures_rollback_target_and_restore_sidecar() {
        for (fail_copy_after_files, corrupt_target_after_copy) in
            [(Some(1), false), (None, true)]
        {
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
            assert!(!target_root.exists(), "partial target must be cleaned on rollback");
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

        // Simulate in-flight migration holding the concurrency guard -> concurrent call rejected.
        let _active_guard = StorageOpGuard::try_acquire(&supervisor.storage_op_in_progress)
            .expect("acquire guard");
        let target_root = dir.path().join("another-target");
        let reentrant_err = supervisor
            .migrate_runtime_root(target_root.to_str().unwrap())
            .await
            .expect_err("concurrent migration rejected");
        assert_eq!(reentrant_err.code, "MIGRATION_IN_PROGRESS");

        // Purge during active migration is also rejected.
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
        fs::write(layout.engine_audio_dir().join("v1-cpu/lib.so"), vec![1u8; 300]).expect("audio");
        fs::create_dir_all(layout.iris_bundle_dir().join("v1")).expect("iris-bundle");
        fs::write(layout.iris_bundle_dir().join("v1/libcef.so"), vec![2u8; 400]).expect("iris");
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
}
