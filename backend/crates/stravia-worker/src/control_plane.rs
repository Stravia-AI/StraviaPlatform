use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use stravia_worker_contract::{
    ActiveDownloadJobSnapshot, CapabilitySlot, ComponentId, ComponentInstall, ComponentOutcome,
    ComponentPreflight, ComponentPreflightResult, ComponentProgress, ComponentUninstall,
    CredentialRotate, DeploymentMode, DownloadJobState, DrainNotice, EffectiveEntitlementBundle,
    EntitlementUpdate, ExtCancel, ExtRequest, ExtResponse, HardwareSnapshot, Heartbeat, Hello,
    HelloAck, HelloRejectCode, HubResolveRequest, HubResolveResponse, InstanceId, JobId,
    ModelDeleteRequest, ModelDeleteResponse, ModelDownloadAck, ModelDownloadFinished,
    ModelDownloadOutcome, ModelDownloadPause, ModelDownloadProgress, ModelDownloadStage,
    ModelDownloadStart, ModelImportLocalRequest, ModelImportLocalResponse, ModelProbeLocalRequest,
    ModelProbeLocalResponse, NegotiatedProtocol, OpenStream, PlatformProcessId,
    PlatformToWorkerMessage, ProtocolVersion, ReconcileDirectives, RequestId, RuntimeId,
    RuntimeSnapshot, ServerGoingAway, StorageGcRequest, StorageGcResponse, StreamId, TaskAck,
    TaskCancel, TaskCancelReason, TaskError, TaskErrorCode, TaskId, TaskOutcome, TaskPayload,
    TaskProgress, TaskSubmit, TelemetrySnapshot, WorkerAdminState, WorkerCapability,
    WorkerEngineId, WorkerModelSnapshot, WorkerToPlatformMessage, decode_worker_message,
    encode_platform_message, negotiate_protocol,
};
use tokio::sync::{Mutex as AsyncMutex, broadcast, mpsc, oneshot, watch};

use crate::auth::AuthenticatedWorker;
use crate::crypto::new_uuid_v7;
use crate::registry::{
    ControlCloseFrame, ControlFrame, ControlFrameSink, ControlFrameSource, ControlTransportError,
    WorkerCapacityChanged, WorkerComponentJobHandle, WorkerControlPlaneConfig, WorkerControlSeams,
    WorkerControlStream, WorkerDispatchError, WorkerEvent, WorkerRuntimeConnectionState,
    WorkerRuntimeSnapshot, WorkerTaskHandle,
};
use crate::seams::{WorkerAdmissionPolicy, WorkerAdmissionRequest, WorkerEntitlementContext};
use crate::store::DynWorkerStorage;
use crate::telemetry::{
    TELEMETRY_BUCKET_MS, TELEMETRY_RING_MAX_SAMPLES, TELEMETRY_RING_WINDOW_MS,
    WorkerTelemetryBucketRecord, WorkerTelemetryMemoryState, WorkerTelemetrySample,
    floor_bucket_start_ms,
};
use crate::types::{
    IssuedWorkerCredential, ReportedWorkerModel, TransitionDownloadJob, UpdateDownloadJobProgress,
    UpdateWorker, WorkerDownloadJobStage, WorkerDownloadJobStatus, WorkerModelDownloadJobRecord,
    WorkerRecord,
};

mod admin;
mod connection;
mod dispatch;
mod downloads;
mod inbound;
mod rpc;
mod telemetry;
mod writer;

use connection::ConnectionLease;
use downloads::reconcile_downloads;
use rpc::PendingRpcs;
use writer::{
    check_writer_join, close_signal_tx_clone_for_loop, finish_writer, run_writer,
    send_shutdown_going_away, truncate_close_reason,
};

const EVENT_CHANNEL_CAPACITY: usize = 512;
const CAPACITY_CHANNEL_CAPACITY: usize = 128;
const TASK_PROGRESS_CHANNEL_CAPACITY: usize = 64;
const COMPONENT_PROGRESS_CHANNEL_CAPACITY: usize = 64;
const RECENTLY_FINISHED_TASK_CAP: usize = 1024;
const MAX_WS_CLOSE_REASON_BYTES: usize = 123;
const SHUTDOWN_GOING_AWAY_RECONNECT_AFTER_MS: u64 = 1000;
const SHUTDOWN_GOING_AWAY_REASON: &str = "platform gateway shutting down";

pub struct WorkerControlPlane {
    storage: DynWorkerStorage,
    instance_id: Arc<str>,
    platform_process_id: PlatformProcessId,
    config: WorkerControlPlaneConfig,
    seams: WorkerControlSeams,
    admission_lock: AsyncMutex<()>,
    next_id: AtomicU64,
    state: Arc<parking_lot::RwLock<RegistryState>>,
    event_tx: broadcast::Sender<WorkerEvent>,
    capacity_tx: broadcast::Sender<WorkerCapacityChanged>,
    shutdown: stravia_runtime_contract::CancellationToken,
}

#[derive(Default)]
struct RegistryState {
    workers: HashMap<String, WorkerSlotState>,
    closing: bool,
}

struct WorkerSlotState {
    worker_id: String,
    admin_state: WorkerAdminState,
    connection_state: WorkerRuntimeConnectionState,
    active_conn: Option<ActiveConnectionHandle>,
    grace_state: Option<GraceState>,
    lease: ConnectionLease,
    last_runtime_id: Option<RuntimeId>,
    worker_software_version: Option<String>,
    negotiated_protocol: Option<NegotiatedProtocol>,
    entitlement: Option<EffectiveEntitlementBundle>,
    entitlement_generation: u64,
    hardware_snapshot: Option<HardwareSnapshot>,
    runtime_snapshot: Option<RuntimeSnapshot>,
    models: Vec<WorkerModelSnapshot>,
    capability_slots: Vec<CapabilitySlot>,
    capacity_version: u64,
    available_capabilities: Vec<WorkerCapability>,
    telemetry: Option<TelemetrySnapshot>,
    telemetry_ring: VecDeque<WorkerTelemetrySample>,
    pending_telemetry_bucket: Option<WorkerTelemetryBucketRecord>,
    last_heartbeat_seq: Option<u64>,
    last_capacity_seq: Option<u64>,
    last_inventory_seq: Option<u64>,
    connected_at_ms: Option<i64>,
    disconnected_at_ms: Option<i64>,
    grace_expires_at_ms: Option<i64>,
    last_seen_at_ms: Option<i64>,
    in_flight_tasks: HashMap<TaskId, InFlightTaskEntry>,
    recently_finished_tasks: VecDeque<TaskId>,
    recently_finished_set: HashSet<TaskId>,
    active_component_jobs: HashMap<JobId, ActiveComponentJobEntry>,
    active_download_jobs: HashSet<JobId>,
    pending: PendingRpcs,
    pending_ext_requests: HashMap<(RequestId, String), oneshot::Sender<ExtResponse>>,
}

impl WorkerSlotState {
    fn new(worker: &WorkerRecord) -> Self {
        Self {
            worker_id: worker.id.clone(),
            admin_state: worker.admin_state,
            connection_state: WorkerRuntimeConnectionState::Offline,
            active_conn: None,
            grace_state: None,
            lease: ConnectionLease::default(),
            last_runtime_id: None,
            worker_software_version: None,
            negotiated_protocol: None,
            entitlement: None,
            entitlement_generation: 0,
            hardware_snapshot: worker.hardware_snapshot.clone(),
            runtime_snapshot: worker.runtime_snapshot.clone(),
            models: Vec::new(),
            capability_slots: Vec::new(),
            capacity_version: 0,
            available_capabilities: Vec::new(),
            telemetry: None,
            telemetry_ring: VecDeque::with_capacity(64),
            pending_telemetry_bucket: None,
            last_heartbeat_seq: None,
            last_capacity_seq: None,
            last_inventory_seq: None,
            connected_at_ms: None,
            disconnected_at_ms: None,
            grace_expires_at_ms: None,
            last_seen_at_ms: worker.last_seen_at,
            in_flight_tasks: HashMap::new(),
            recently_finished_tasks: VecDeque::with_capacity(64),
            recently_finished_set: HashSet::with_capacity(64),
            active_component_jobs: HashMap::new(),
            active_download_jobs: HashSet::new(),
            pending: PendingRpcs::default(),
            pending_ext_requests: HashMap::new(),
        }
    }

    fn require_text_retrieval(&self, code: TaskErrorCode) -> Result<(), WorkerDispatchError> {
        if self
            .negotiated_protocol
            .as_ref()
            .is_some_and(text_negotiated)
        {
            Ok(())
        } else {
            Err(WorkerDispatchError::Rejected(TaskError::new(
                code,
                "text retrieval was not negotiated",
            )))
        }
    }

    fn enqueue(&self, encoded: String, text: bool) -> Result<(), WorkerDispatchError> {
        if self.connection_state != WorkerRuntimeConnectionState::Online {
            return Err(err_for_state(&self.worker_id, self.connection_state));
        }
        let conn = self
            .active_conn
            .as_ref()
            .ok_or_else(|| WorkerDispatchError::WorkerOffline {
                worker_id: self.worker_id.clone(),
            })?;
        if conn.paused {
            return Err(WorkerDispatchError::WorkerInReconnectGrace {
                worker_id: self.worker_id.clone(),
            });
        }
        if text {
            self.require_text_retrieval(TaskErrorCode::CapabilityDisabled)?;
        }
        match conn.outbound_tx.try_send(OutboundCommand::Frame(encoded)) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                let _ = conn.close_signal_tx.send(Some((
                    1008,
                    "outbound control queue overflow (slow consumer)".to_owned(),
                )));
                Err(WorkerDispatchError::SlowConsumerDisconnected {
                    worker_id: self.worker_id.clone(),
                })
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Err(WorkerDispatchError::Disconnected {
                worker_id: self.worker_id.clone(),
            }),
        }
    }

    fn record_recently_finished(&mut self, task_id: TaskId) {
        if self.recently_finished_set.contains(&task_id) {
            return;
        }
        while self.recently_finished_tasks.len() >= RECENTLY_FINISHED_TASK_CAP {
            if let Some(evicted) = self.recently_finished_tasks.pop_front() {
                self.recently_finished_set.remove(&evicted);
            }
        }
        self.recently_finished_set.insert(task_id.clone());
        self.recently_finished_tasks.push_back(task_id);
    }

    fn to_snapshot(&self) -> WorkerRuntimeSnapshot {
        let mut active_engine_tasks: Vec<_> = self
            .in_flight_tasks
            .iter()
            .map(|(id, task)| (task.engine_id.clone(), id.clone()))
            .collect();
        active_engine_tasks.sort_unstable_by(|a, b| a.1.as_str().cmp(b.1.as_str()));
        let active_task_ids = active_engine_tasks
            .iter()
            .map(|(_, id)| id.clone())
            .collect();
        let mut active_component_jobs: Vec<_> = self
            .active_component_jobs
            .iter()
            .map(|(id, job)| (job.component_id.clone(), id.clone()))
            .collect();
        active_component_jobs.sort_unstable_by(|a, b| a.1.as_str().cmp(b.1.as_str()));
        let active_component_job_ids = active_component_jobs
            .iter()
            .map(|(_, id)| id.clone())
            .collect();
        let mut active_download_job_ids: Vec<JobId> =
            self.active_download_jobs.iter().cloned().collect();
        active_download_job_ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        WorkerRuntimeSnapshot {
            worker_id: self.worker_id.clone(),
            connection_state: self.connection_state,
            connection_epoch: self.lease.epoch(),
            runtime_id: self.last_runtime_id.clone(),
            worker_software_version: self.worker_software_version.clone(),
            negotiated_protocol: self.negotiated_protocol.clone(),
            entitlement: self.entitlement.clone(),
            hardware_snapshot: self.hardware_snapshot.clone(),
            runtime_snapshot: self.runtime_snapshot.clone(),
            models: self.models.clone(),
            capability_slots: self.capability_slots.clone(),
            capacity_version: self.capacity_version,
            available_capabilities: self.available_capabilities.clone(),
            telemetry: self.telemetry.clone(),
            active_task_ids,
            active_engine_tasks,
            active_component_job_ids,
            active_component_jobs,
            active_download_job_ids,
            connected_at_ms: self.connected_at_ms,
            disconnected_at_ms: self.disconnected_at_ms,
            grace_expires_at_ms: self.grace_expires_at_ms,
            last_seen_at_ms: self.last_seen_at_ms,
        }
    }

    fn abort_short_lived_rpcs(&mut self) {
        self.pending = PendingRpcs::default();
    }

    fn drain_all_execution_waiters(&mut self) -> DrainedExecutionWaiters {
        self.abort_short_lived_rpcs();
        DrainedExecutionWaiters {
            tasks: self.in_flight_tasks.drain().collect(),
            component_jobs: self.active_component_jobs.drain().collect(),
            ext_requests: self
                .pending_ext_requests
                .drain()
                .map(|(_, tx)| tx)
                .collect(),
        }
    }
}

struct ActiveConnectionHandle {
    conn_id: u64,
    paused: bool,
    runtime_id: RuntimeId,
    outbound_tx: mpsc::Sender<OutboundCommand>,
    close_signal_tx: watch::Sender<Option<(u16, String)>>,
}

struct GraceState {
    grace_token: u64,
    runtime_id: RuntimeId,
    cancel_tx: Option<oneshot::Sender<()>>,
}

struct InFlightTaskEntry {
    engine_id: WorkerEngineId,
    cancel_requested: bool,
    progress_tx: mpsc::Sender<TaskProgress>,
    finished_tx: oneshot::Sender<TaskOutcome>,
}

struct ActiveComponentJobEntry {
    component_id: ComponentId,
    progress_tx: mpsc::Sender<ComponentProgress>,
    finished_tx: oneshot::Sender<ComponentOutcome>,
}

struct DrainedExecutionWaiters {
    tasks: Vec<(TaskId, InFlightTaskEntry)>,
    component_jobs: Vec<(JobId, ActiveComponentJobEntry)>,
    ext_requests: Vec<oneshot::Sender<ExtResponse>>,
}

impl DrainedExecutionWaiters {
    fn fail_all(self, task_error: &TaskError, component_error: &TaskError) {
        for (_, entry) in self.tasks {
            let _ = entry.finished_tx.send(TaskOutcome::Failed {
                error: task_error.clone(),
            });
        }
        for (_, entry) in self.component_jobs {
            let _ = entry.finished_tx.send(ComponentOutcome::Failed {
                error: component_error.clone(),
            });
        }
        drop(self.ext_requests);
    }
}

enum OutboundCommand {
    Frame(String),
    Ping(Bytes),
    Pong(Bytes),
    SendAndClose {
        text: String,
        close: ControlCloseFrame,
        done: oneshot::Sender<()>,
    },
}

enum LoopExitReason {
    GracefulPlatformClose,
    CloseSignaled,
    ClientClosed,
    IoError,
    HeartbeatTimeout,
    ProtocolViolation { code: u16, reason: String },
}

impl WorkerControlPlane {
    pub fn new(
        storage: DynWorkerStorage,
        instance_id: Arc<str>,
        seams: WorkerControlSeams,
        config: WorkerControlPlaneConfig,
    ) -> Self {
        let (event_tx, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let (capacity_tx, _) = broadcast::channel(CAPACITY_CHANNEL_CAPACITY);
        Self {
            storage,
            instance_id,
            platform_process_id: PlatformProcessId::new(new_uuid_v7()),
            config,
            seams,
            admission_lock: AsyncMutex::new(()),
            next_id: AtomicU64::new(1),
            state: Arc::new(parking_lot::RwLock::new(RegistryState::default())),
            event_tx,
            capacity_tx,
            shutdown: stravia_runtime_contract::CancellationToken::new(),
        }
    }

    fn alloc_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    fn emit_event(&self, event: WorkerEvent) {
        let _ = self.event_tx.send(event);
    }

    fn emit_capacity_change(
        &self,
        worker_id: &str,
        connection_state: WorkerRuntimeConnectionState,
        capability_slots: Vec<CapabilitySlot>,
        available_capabilities: Vec<WorkerCapability>,
        timestamp_ms: i64,
    ) {
        let _ = self.capacity_tx.send(WorkerCapacityChanged {
            worker_id: worker_id.to_owned(),
            connection_state,
            capability_slots,
            available_capabilities,
            timestamp_ms,
        });
    }
}

impl WorkerControlPlane {
    fn send_to_online_worker(
        &self,
        worker_id: &str,
        msg: &PlatformToWorkerMessage,
    ) -> Result<(), WorkerDispatchError> {
        self.enqueue_message(worker_id, msg, Self::requires_text(msg))
    }

    fn requires_text(msg: &PlatformToWorkerMessage) -> bool {
        use stravia_worker_contract::{COMPONENT_ID_ENGINE_LLAMA, ENGINE_ID_LLAMA_CPP};
        match msg {
            PlatformToWorkerMessage::ModelImportLocalRequest(req) => {
                req.engine_id.as_str() == ENGINE_ID_LLAMA_CPP
            }
            PlatformToWorkerMessage::ModelProbeLocalRequest(req) => req
                .engine_id
                .as_ref()
                .is_some_and(|engine| engine.as_str() == ENGINE_ID_LLAMA_CPP),
            PlatformToWorkerMessage::ModelDeleteRequest(req) => {
                req.engine_id.as_str() == ENGINE_ID_LLAMA_CPP
            }
            PlatformToWorkerMessage::ComponentPreflight(req) => {
                req.component_id.as_str() == COMPONENT_ID_ENGINE_LLAMA
            }
            _ => false,
        }
    }

    fn enqueue_message(
        &self,
        worker_id: &str,
        msg: &PlatformToWorkerMessage,
        text: bool,
    ) -> Result<(), WorkerDispatchError> {
        let encoded = encode_dispatch(msg)?;
        let state = self.state.read();
        let slot =
            state
                .workers
                .get(worker_id)
                .ok_or_else(|| WorkerDispatchError::WorkerOffline {
                    worker_id: worker_id.to_owned(),
                })?;
        slot.enqueue(encoded, text)
    }
}

/// 测试宿主装配时验证出站队列配置，不向生产调用方暴露控制面配置。
#[cfg(feature = "test-support")]
pub fn outbound_queue_capacity(plane: &WorkerControlPlane) -> usize {
    plane.config.outbound_queue_capacity
}

impl crate::WorkerRuntimeView for WorkerControlPlane {
    fn worker_runtime_state(&self, worker_id: &str) -> Option<WorkerRuntimeSnapshot> {
        self.state
            .read()
            .workers
            .get(worker_id)
            .map(WorkerSlotState::to_snapshot)
    }

    fn list_runtime_states(&self) -> Vec<WorkerRuntimeSnapshot> {
        let mut list: Vec<WorkerRuntimeSnapshot> = self
            .state
            .read()
            .workers
            .values()
            .map(WorkerSlotState::to_snapshot)
            .collect();
        list.sort_by(|a, b| a.worker_id.cmp(&b.worker_id));
        list
    }

    fn subscribe_events(&self) -> broadcast::Receiver<WorkerEvent> {
        self.event_tx.subscribe()
    }

    fn subscribe_capacity_changes(&self) -> broadcast::Receiver<WorkerCapacityChanged> {
        self.capacity_tx.subscribe()
    }
}

impl WorkerControlPlane {
    /// 与 Hello 准入互斥；只在闭包内复核配额、提交管理态并摘除旧连接。
    /// 不可重入，不得等待对端响应。
    pub async fn with_admission_lock<F, Fut, T>(&self, f: F) -> T
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = T>,
    {
        let _guard = self.admission_lock.lock().await;
        f().await
    }

    pub fn platform_process_id(&self) -> &PlatformProcessId {
        &self.platform_process_id
    }
}

fn err_for_state(worker_id: &str, state: WorkerRuntimeConnectionState) -> WorkerDispatchError {
    match state {
        WorkerRuntimeConnectionState::Offline => WorkerDispatchError::WorkerOffline {
            worker_id: worker_id.to_owned(),
        },
        WorkerRuntimeConnectionState::ReconnectingGrace => {
            WorkerDispatchError::WorkerInReconnectGrace {
                worker_id: worker_id.to_owned(),
            }
        }
        WorkerRuntimeConnectionState::Online => WorkerDispatchError::Disconnected {
            worker_id: worker_id.to_owned(),
        },
    }
}

fn has_duplicate_models(models: &[WorkerModelSnapshot]) -> bool {
    if models.len() <= 1 {
        return false;
    }
    let mut seen = HashSet::with_capacity(models.len());
    for m in models {
        if !seen.insert((m.engine_id.as_str(), m.model_id.as_str())) {
            return true;
        }
    }
    false
}

fn to_reported_models(models: &[WorkerModelSnapshot], now_ms: i64) -> Vec<ReportedWorkerModel> {
    models
        .iter()
        .map(|m| ReportedWorkerModel {
            engine_id: m.engine_id.as_str().to_owned(),
            model_id: m.model_id.as_str().to_owned(),
            install_state: m.install_state,
            capabilities: m.capabilities.clone(),
            source: m.source.clone(),
            disk_bytes: m.disk_bytes,
            last_reported_at: now_ms,
        })
        .collect()
}

fn encode_dispatch(msg: &PlatformToWorkerMessage) -> Result<String, WorkerDispatchError> {
    encode_platform_message(msg).map_err(|err| match err {
        stravia_worker_contract::ControlFrameError::FrameTooLarge {
            actual_bytes,
            max_bytes,
        } => WorkerDispatchError::FrameTooLarge {
            actual_bytes,
            max_bytes,
        },
        other => WorkerDispatchError::Internal(other.to_string()),
    })
}

pub(crate) fn text_negotiated(protocol: &NegotiatedProtocol) -> bool {
    protocol
        .enabled_features
        .iter()
        .any(|feature| feature == stravia_worker_contract::FEATURE_TEXT_RETRIEVAL)
}
