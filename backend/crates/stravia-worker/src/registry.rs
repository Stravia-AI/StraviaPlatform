use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use stravia_worker_contract::{
    CREDENTIAL_ROTATION_GRACE_SECS, CapabilitySlot, ComponentId, ComponentInstall,
    ComponentOutcome, ComponentPreflight, ComponentPreflightResult, ComponentProgress,
    ComponentUninstall, EffectiveEntitlementBundle, ExtCancel, ExtRequest, ExtResponse,
    FEATURE_BINARY_STREAMS, FEATURE_COMPONENT_LIFECYCLE, FEATURE_CREDENTIAL_ROTATION,
    FEATURE_EXTENSION_CHANNEL, FEATURE_MODEL_DOWNLOAD, FEATURE_TRANSFER_GRANTS,
    HEARTBEAT_INTERVAL_SECS, HEARTBEAT_TIMEOUT_SECS, HardwareSnapshot, HubResolveRequest,
    HubResolveResponse, JobId, MAX_OUTBOUND_CONTROL_QUEUE, ModelDeleteRequest, ModelDeleteResponse,
    ModelDownloadFinished, ModelDownloadProgress, ModelDownloadStart, ModelImportLocalRequest,
    ModelImportLocalResponse, ModelProbeLocalRequest, ModelProbeLocalResponse, NegotiatedProtocol,
    OpenStream, PlatformProcessId, RECONNECT_GRACE_SECS, RuntimeId, RuntimeSnapshot,
    StorageGcRequest, StorageGcResponse, TaskCancelReason, TaskError, TaskErrorCode, TaskId,
    TaskOutcome, TaskProgress, TaskSubmit, TelemetrySnapshot, WorkerAdminState, WorkerCapability,
    WorkerConnectionState, WorkerEngineId, WorkerModelSnapshot,
};
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::auth::AuthenticatedWorker;
use crate::seams::{WorkerAdmissionPolicy, WorkerEntitlementProvider, WorkerExtensionRegistry};
use crate::types::{IssuedWorkerCredential, WorkerRecord};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerRuntimeConnectionState {
    Offline,
    Online,
    ReconnectingGrace,
}

impl WorkerRuntimeConnectionState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Offline => "offline",
            Self::Online => "online",
            Self::ReconnectingGrace => "reconnecting_grace",
        }
    }

    pub const fn as_wire_state(self) -> WorkerConnectionState {
        match self {
            Self::Online => WorkerConnectionState::Online,
            Self::Offline | Self::ReconnectingGrace => WorkerConnectionState::Offline,
        }
    }

    pub const fn is_online(self) -> bool {
        matches!(self, Self::Online)
    }

    pub const fn occupies_quota_slot(self) -> bool {
        matches!(self, Self::Online | Self::ReconnectingGrace)
    }
}

#[derive(Debug, Clone)]
pub struct WorkerControlPlaneConfig {
    pub heartbeat_interval: Duration,
    pub heartbeat_timeout: Duration,
    pub reconnect_grace: Duration,
    pub hello_timeout: Duration,
    pub credential_rotation_grace: Duration,
    pub outbound_queue_capacity: usize,
    pub supported_features: Vec<String>,
}

impl Default for WorkerControlPlaneConfig {
    fn default() -> Self {
        Self {
            heartbeat_interval: Duration::from_secs(HEARTBEAT_INTERVAL_SECS),
            heartbeat_timeout: Duration::from_secs(HEARTBEAT_TIMEOUT_SECS),
            reconnect_grace: Duration::from_secs(RECONNECT_GRACE_SECS),
            hello_timeout: Duration::from_secs(15),
            credential_rotation_grace: Duration::from_secs(CREDENTIAL_ROTATION_GRACE_SECS),
            outbound_queue_capacity: MAX_OUTBOUND_CONTROL_QUEUE,
            supported_features: vec![
                FEATURE_BINARY_STREAMS.to_owned(),
                FEATURE_TRANSFER_GRANTS.to_owned(),
                FEATURE_EXTENSION_CHANNEL.to_owned(),
                FEATURE_MODEL_DOWNLOAD.to_owned(),
                FEATURE_COMPONENT_LIFECYCLE.to_owned(),
                stravia_worker_contract::FEATURE_TEXT_RETRIEVAL.to_owned(),
                FEATURE_CREDENTIAL_ROTATION.to_owned(),
            ],
        }
    }
}

/// Shared dynamic seams consulted during `Hello` admission, entitlement generation,
/// and extension routing.
#[derive(Clone)]
pub struct WorkerControlSeams {
    pub admission_policy: Arc<parking_lot::RwLock<Arc<dyn WorkerAdmissionPolicy>>>,
    pub entitlement_provider: Arc<parking_lot::RwLock<Arc<dyn WorkerEntitlementProvider>>>,
    pub extension_registry: Arc<parking_lot::RwLock<WorkerExtensionRegistry>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlCloseFrame {
    pub code: u16,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlFrame {
    Text(String),
    Binary(Bytes),
    Ping(Bytes),
    Pong(Bytes),
    Close(Option<ControlCloseFrame>),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ControlTransportError {
    #[error("control frame exceeds maximum allowed size")]
    MessageTooBig,
    #[error("control transport error: {0}")]
    Io(String),
}

#[async_trait]
pub trait ControlFrameSink: Send + Sync {
    async fn send(&mut self, frame: ControlFrame) -> anyhow::Result<()>;
    async fn close(&mut self, close: Option<ControlCloseFrame>) -> anyhow::Result<()>;
}

#[async_trait]
pub trait ControlFrameSource: Send + Sync {
    async fn recv(&mut self) -> Result<Option<ControlFrame>, ControlTransportError>;
}

/// Transport-neutral bidirectional frame stream bridging WebSocket adapters
/// (such as Axum WS in `stravia-server`) or in-memory test peers to the control plane.
pub struct WorkerControlStream {
    pub sink: Box<dyn ControlFrameSink>,
    pub source: Box<dyn ControlFrameSource>,
}

impl WorkerControlStream {
    /// Create a connected in-memory bidirectional pair for transport-neutral tests.
    pub fn duplex(capacity: usize) -> (Self, Self) {
        let (tx_a, rx_a) = mpsc::channel(capacity);
        let (tx_b, rx_b) = mpsc::channel(capacity);
        let left = Self {
            sink: Box::new(ChannelControlSink { tx: Some(tx_a) }),
            source: Box::new(ChannelControlSource { rx: rx_b }),
        };
        let right = Self {
            sink: Box::new(ChannelControlSink { tx: Some(tx_b) }),
            source: Box::new(ChannelControlSource { rx: rx_a }),
        };
        (left, right)
    }
}

struct ChannelControlSink {
    tx: Option<mpsc::Sender<ControlFrame>>,
}

#[async_trait]
impl ControlFrameSink for ChannelControlSink {
    async fn send(&mut self, frame: ControlFrame) -> anyhow::Result<()> {
        let Some(tx) = self.tx.as_ref() else {
            anyhow::bail!("control stream closed");
        };
        tx.send(frame)
            .await
            .map_err(|_| anyhow::anyhow!("control stream peer closed"))
    }

    async fn close(&mut self, close: Option<ControlCloseFrame>) -> anyhow::Result<()> {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(ControlFrame::Close(close)).await;
        }
        Ok(())
    }
}

struct ChannelControlSource {
    rx: mpsc::Receiver<ControlFrame>,
}

#[async_trait]
impl ControlFrameSource for ChannelControlSource {
    async fn recv(&mut self) -> Result<Option<ControlFrame>, ControlTransportError> {
        Ok(self.rx.recv().await)
    }
}

// 克隆派发错误时共享原始错误链；不能把存储诊断串化到任务或 HTTP 消息里。
#[derive(Debug, Clone)]
pub struct WorkerStorageFailure(Arc<anyhow::Error>);
impl std::fmt::Display for WorkerStorageFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("worker storage operation failed")
    }
}
impl std::error::Error for WorkerStorageFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref().as_ref())
    }
}
impl PartialEq for WorkerStorageFailure {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for WorkerStorageFailure {}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorkerDispatchError {
    #[error(transparent)]
    Storage(WorkerStorageFailure),
    #[error("worker change committed but notification failed")]
    NotificationAfterCommit,
    #[error("worker {worker_id} is offline")]
    WorkerOffline { worker_id: String },
    #[error("worker {worker_id} is in reconnect grace")]
    WorkerInReconnectGrace { worker_id: String },
    #[error("worker {worker_id} is draining")]
    WorkerDraining { worker_id: String },
    #[error("worker {worker_id} is not active (admin_state={admin_state:?})")]
    WorkerNotActive {
        worker_id: String,
        admin_state: WorkerAdminState,
    },
    #[error("worker {worker_id} disconnected due to slow outbound queue overflow")]
    SlowConsumerDisconnected { worker_id: String },
    #[error("control frame size {actual_bytes} exceeds limit {max_bytes}")]
    FrameTooLarge {
        actual_bytes: usize,
        max_bytes: usize,
    },
    #[error("worker {worker_id} RPC timed out")]
    Timeout { worker_id: String },
    #[error("worker {worker_id} disconnected before response")]
    Disconnected { worker_id: String },
    #[error("worker rejected request: {0}")]
    Rejected(TaskError),
    #[error("invalid dispatch input: {0}")]
    InvalidInput(String),
    #[error("worker {worker_id} not found")]
    WorkerNotFound { worker_id: String },
    #[error("internal worker control plane error: {0}")]
    Internal(String),
}

impl WorkerDispatchError {
    pub fn storage(error: anyhow::Error) -> Self {
        Self::Storage(WorkerStorageFailure(Arc::new(error)))
    }
    pub fn to_task_error(&self) -> TaskError {
        match self {
            Self::WorkerOffline { .. } | Self::WorkerInReconnectGrace { .. } => {
                TaskError::new(TaskErrorCode::ModelUnavailable, self.to_string())
            }
            Self::WorkerDraining { .. } => {
                TaskError::new(TaskErrorCode::WorkerDraining, self.to_string())
            }
            Self::WorkerNotActive { .. } => {
                TaskError::new(TaskErrorCode::CapabilityDisabled, self.to_string())
            }
            Self::SlowConsumerDisconnected { .. } | Self::Disconnected { .. } => {
                TaskError::new(TaskErrorCode::ExecutionFailed, self.to_string())
            }
            Self::FrameTooLarge { .. } => {
                TaskError::new(TaskErrorCode::PayloadTooLarge, self.to_string())
            }
            Self::Timeout { .. } => TaskError::new(TaskErrorCode::QueueTimeout, self.to_string()),
            Self::Rejected(err) => err.clone(),
            Self::InvalidInput(msg) => TaskError::new(TaskErrorCode::InvalidInput, msg.clone()),
            Self::WorkerNotFound { .. } => {
                TaskError::new(TaskErrorCode::ModelUnavailable, self.to_string())
            }
            Self::Storage(_) | Self::NotificationAfterCommit => {
                TaskError::new(TaskErrorCode::InternalError, self.to_string())
            }
            Self::Internal(msg) => TaskError::new(TaskErrorCode::InternalError, msg.clone()),
        }
    }
}

pub struct WorkerTaskHandle {
    pub task_id: TaskId,
    pub worker_id: String,
    pub runtime_id: RuntimeId,
    pub progress: mpsc::Receiver<TaskProgress>,
    pub finished: oneshot::Receiver<TaskOutcome>,
}

pub struct WorkerComponentJobHandle {
    pub job_id: JobId,
    pub worker_id: String,
    pub component_id: ComponentId,
    pub progress: mpsc::Receiver<ComponentProgress>,
    pub finished: oneshot::Receiver<ComponentOutcome>,
}

#[derive(Debug, Clone)]
pub struct WorkerRuntimeSnapshot {
    pub worker_id: String,
    pub connection_state: WorkerRuntimeConnectionState,
    /// 已提交且尚未释放的宿主连接代次，含重连宽限；纯内存准入为 None。
    pub connection_epoch: Option<u64>,
    pub runtime_id: Option<RuntimeId>,
    pub worker_software_version: Option<String>,
    pub negotiated_protocol: Option<NegotiatedProtocol>,
    pub entitlement: Option<EffectiveEntitlementBundle>,
    pub hardware_snapshot: Option<HardwareSnapshot>,
    pub runtime_snapshot: Option<RuntimeSnapshot>,
    pub models: Vec<WorkerModelSnapshot>,
    pub capability_slots: Vec<CapabilitySlot>,
    pub capacity_version: u64,
    pub available_capabilities: Vec<WorkerCapability>,
    pub telemetry: Option<TelemetrySnapshot>,
    pub active_task_ids: Vec<TaskId>,
    /// 与 active_task_ids 同一批在途记录的引擎归属，不依赖节点额外上报。
    pub active_engine_tasks: Vec<(WorkerEngineId, TaskId)>,
    pub active_component_job_ids: Vec<JobId>,
    /// 组件操作与其所属组件，按作业 ID 排序。
    pub active_component_jobs: Vec<(ComponentId, JobId)>,
    pub active_download_job_ids: Vec<JobId>,
    pub connected_at_ms: Option<i64>,
    pub disconnected_at_ms: Option<i64>,
    pub grace_expires_at_ms: Option<i64>,
    pub last_seen_at_ms: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct WorkerCapacityChanged {
    pub worker_id: String,
    pub connection_state: WorkerRuntimeConnectionState,
    pub capability_slots: Vec<CapabilitySlot>,
    pub available_capabilities: Vec<WorkerCapability>,
    pub timestamp_ms: i64,
}

#[derive(Debug, Clone)]
pub enum WorkerEvent {
    WorkerState {
        worker_id: String,
        connection_state: WorkerRuntimeConnectionState,
        admin_state: Option<WorkerAdminState>,
        runtime_id: Option<RuntimeId>,
        timestamp_ms: i64,
    },
    WorkerTelemetry {
        worker_id: String,
        telemetry: Option<TelemetrySnapshot>,
        capability_slots: Vec<CapabilitySlot>,
        timestamp_ms: i64,
    },
    ComponentJob {
        worker_id: String,
        job_id: JobId,
        component_id: ComponentId,
        progress: Option<ComponentProgress>,
        finished: Option<ComponentOutcome>,
        timestamp_ms: i64,
    },
    ModelDownload {
        worker_id: String,
        job_id: JobId,
        progress: Option<ModelDownloadProgress>,
        finished: Option<ModelDownloadFinished>,
        timestamp_ms: i64,
    },
    WorkerModelsChanged {
        worker_id: String,
        models: Vec<WorkerModelSnapshot>,
        timestamp_ms: i64,
    },
    WorkerTasksChanged {
        worker_id: String,
        active_task_ids: Vec<TaskId>,
        timestamp_ms: i64,
    },
}

/// Transport-neutral control-plane connection registry abstraction.
///
/// First-wave single-instance implementation lives in [`crate::InMemoryWorkerConnectionRegistry`],
/// maintaining HA-ready state keys (`worker_id`, `runtime_id`, `platform_process_id`,
/// `task_id`, `stream_token`) for seamless multi-instance routing later.
#[async_trait]
pub trait WorkerConnectionRegistry: Send + Sync {
    /// Hello 读取管理态到发布连接、远端切换复核配额到断开旧代次必须互斥。
    fn admission_lock(&self) -> &tokio::sync::Mutex<()>;

    fn platform_process_id(&self) -> &PlatformProcessId;

    fn instance_id(&self) -> &str;

    fn config(&self) -> &WorkerControlPlaneConfig;

    /// Drive a newly authenticated WebSocket control connection through Phase 2
    /// `Hello` admission, Last-Connect-Wins replacement, steady-state loop, and
    /// 60s reconnect grace.
    async fn serve_connection(
        &self,
        auth: AuthenticatedWorker,
        stream: WorkerControlStream,
    ) -> anyhow::Result<()>;

    async fn worker_runtime_state(&self, worker_id: &str) -> Option<WorkerRuntimeSnapshot>;

    async fn list_runtime_states(&self) -> Vec<WorkerRuntimeSnapshot>;

    async fn online_worker_ids(&self) -> Vec<String>;

    async fn active_task_ids(&self, worker_id: &str) -> Vec<TaskId>;

    fn subscribe_events(&self) -> broadcast::Receiver<WorkerEvent>;

    fn subscribe_capacity_changes(&self) -> broadcast::Receiver<WorkerCapacityChanged>;

    fn notify_worker_state_updated(&self, worker: &WorkerRecord);

    async fn submit_task(
        &self,
        worker_id: &str,
        submit: TaskSubmit,
    ) -> Result<WorkerTaskHandle, WorkerDispatchError>;

    async fn cancel_task(
        &self,
        worker_id: &str,
        task_id: &TaskId,
        reason: TaskCancelReason,
    ) -> Result<(), WorkerDispatchError>;

    async fn open_stream(
        &self,
        worker_id: &str,
        open: OpenStream,
        timeout: Duration,
    ) -> Result<(), WorkerDispatchError>;

    async fn component_preflight(
        &self,
        worker_id: &str,
        req: ComponentPreflight,
        timeout: Duration,
    ) -> Result<ComponentPreflightResult, WorkerDispatchError>;

    async fn component_install(
        &self,
        worker_id: &str,
        install: ComponentInstall,
    ) -> Result<WorkerComponentJobHandle, WorkerDispatchError>;

    async fn component_uninstall(
        &self,
        worker_id: &str,
        uninstall: ComponentUninstall,
    ) -> Result<WorkerComponentJobHandle, WorkerDispatchError>;

    async fn hub_resolve(
        &self,
        worker_id: &str,
        req: HubResolveRequest,
    ) -> Result<HubResolveResponse, WorkerDispatchError>;

    async fn start_model_download(
        &self,
        worker_id: &str,
        start: ModelDownloadStart,
    ) -> Result<(), WorkerDispatchError>;

    async fn pause_model_download(
        &self,
        worker_id: &str,
        job_id: &JobId,
    ) -> Result<(), WorkerDispatchError>;

    async fn resume_model_download(
        &self,
        worker_id: &str,
        job_id: &JobId,
    ) -> Result<(), WorkerDispatchError>;

    async fn cancel_model_download(
        &self,
        worker_id: &str,
        job_id: &JobId,
        cleanup_staging: bool,
    ) -> Result<(), WorkerDispatchError>;

    async fn delete_model(
        &self,
        worker_id: &str,
        req: ModelDeleteRequest,
        timeout: Duration,
    ) -> Result<ModelDeleteResponse, WorkerDispatchError>;

    async fn probe_local_models(
        &self,
        worker_id: &str,
        req: ModelProbeLocalRequest,
        timeout: Duration,
    ) -> Result<ModelProbeLocalResponse, WorkerDispatchError>;

    async fn import_local_models(
        &self,
        worker_id: &str,
        req: ModelImportLocalRequest,
        timeout: Duration,
    ) -> Result<ModelImportLocalResponse, WorkerDispatchError>;

    async fn storage_gc(
        &self,
        worker_id: &str,
        req: StorageGcRequest,
        timeout: Duration,
    ) -> Result<StorageGcResponse, WorkerDispatchError>;

    async fn ext_request(
        &self,
        worker_id: &str,
        req: ExtRequest,
    ) -> Result<ExtResponse, WorkerDispatchError>;

    async fn ext_cancel(
        &self,
        worker_id: &str,
        cancel: ExtCancel,
    ) -> Result<(), WorkerDispatchError>;

    async fn push_entitlement_update(
        &self,
        worker_id: &str,
    ) -> Result<EffectiveEntitlementBundle, WorkerDispatchError>;

    async fn send_drain_notice(
        &self,
        worker_id: &str,
        draining: bool,
        reason: Option<String>,
    ) -> Result<(), WorkerDispatchError>;

    async fn disconnect_worker(
        &self,
        worker_id: &str,
        reason: Option<String>,
    ) -> Result<(), WorkerDispatchError>;

    async fn rotate_worker_credential(
        &self,
        worker_id: &str,
        grace_period: Option<Duration>,
    ) -> Result<IssuedWorkerCredential, WorkerDispatchError>;

    /// 请求控制面长连接协同停机：向在线 Worker 发送 `ServerGoingAway` 并关闭控制面连接。
    /// 供宿主在 HTTP 排空阶段调用；默认空实现，生产实现幂等。
    fn request_shutdown(&self) {}

    async fn broadcast_server_going_away(&self, reconnect_after_ms: u64, reason: Option<String>);

    /// Read in-memory near-realtime 15s samples and the un-flushed 1-minute delta bucket.
    fn worker_telemetry_memory_state(&self, _worker_id: &str) -> crate::WorkerTelemetryMemoryState {
        crate::WorkerTelemetryMemoryState::default()
    }

    /// Flush any completed (past-minute) in-memory telemetry buckets to persistent storage.
    async fn flush_stale_telemetry(&self, _now_ms: i64) {}

    /// Flush all pending in-memory telemetry buckets (including the active minute) to storage.
    async fn flush_pending_telemetry(&self) {}
}
