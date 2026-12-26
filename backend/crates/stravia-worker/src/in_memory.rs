use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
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
    WorkerCapacityChanged, WorkerComponentJobHandle, WorkerConnectionRegistry,
    WorkerControlPlaneConfig, WorkerControlSeams, WorkerControlStream, WorkerDispatchError,
    WorkerEvent, WorkerRuntimeConnectionState, WorkerRuntimeSnapshot, WorkerTaskHandle,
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

const EVENT_CHANNEL_CAPACITY: usize = 512;
const CAPACITY_CHANNEL_CAPACITY: usize = 128;
const TASK_PROGRESS_CHANNEL_CAPACITY: usize = 64;
const COMPONENT_PROGRESS_CHANNEL_CAPACITY: usize = 64;
const RECENTLY_FINISHED_TASK_CAP: usize = 1024;
const MAX_WS_CLOSE_REASON_BYTES: usize = 123;
const SHUTDOWN_GOING_AWAY_RECONNECT_AFTER_MS: u64 = 1000;
const SHUTDOWN_GOING_AWAY_REASON: &str = "platform gateway shutting down";

async fn send_shutdown_going_away(sink: &mut dyn ControlFrameSink) {
    let close = ControlCloseFrame {
        code: 1001,
        reason: truncate_close_reason(SHUTDOWN_GOING_AWAY_REASON),
    };
    let frame_msg = PlatformToWorkerMessage::ServerGoingAway(ServerGoingAway {
        reconnect_after_ms: SHUTDOWN_GOING_AWAY_RECONNECT_AFTER_MS,
        reason: Some(SHUTDOWN_GOING_AWAY_REASON.to_owned()),
    });
    let encoded = encode_platform_message(&frame_msg).ok();
    let _ = tokio::time::timeout(Duration::from_millis(500), async {
        if let Some(text) = encoded {
            let _ = sink.send(ControlFrame::Text(text)).await;
        }
        let _ = sink.close(Some(close)).await;
    })
    .await;
}

pub struct InMemoryWorkerConnectionRegistry {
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
    pending_stream_opens: HashMap<StreamId, oneshot::Sender<Result<(), TaskError>>>,
    pending_component_preflights: HashMap<RequestId, oneshot::Sender<ComponentPreflightResult>>,
    pending_hub_resolves: HashMap<RequestId, oneshot::Sender<HubResolveResponse>>,
    pending_model_deletes: HashMap<RequestId, oneshot::Sender<ModelDeleteResponse>>,
    pending_model_probes: HashMap<RequestId, oneshot::Sender<ModelProbeLocalResponse>>,
    pending_model_imports: HashMap<RequestId, oneshot::Sender<ModelImportLocalResponse>>,
    pending_storage_gcs: HashMap<RequestId, oneshot::Sender<StorageGcResponse>>,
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
            pending_stream_opens: HashMap::new(),
            pending_component_preflights: HashMap::new(),
            pending_hub_resolves: HashMap::new(),
            pending_model_deletes: HashMap::new(),
            pending_model_probes: HashMap::new(),
            pending_model_imports: HashMap::new(),
            pending_storage_gcs: HashMap::new(),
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

    fn record_telemetry_sample(
        &mut self,
        sample: WorkerTelemetrySample,
    ) -> Option<WorkerTelemetryBucketRecord> {
        let cutoff_ms = sample.timestamp_ms.saturating_sub(TELEMETRY_RING_WINDOW_MS);
        while self
            .telemetry_ring
            .front()
            .is_some_and(|front| front.timestamp_ms < cutoff_ms)
        {
            self.telemetry_ring.pop_front();
        }
        while self.telemetry_ring.len() >= TELEMETRY_RING_MAX_SAMPLES {
            self.telemetry_ring.pop_front();
        }
        let bucket_start_ms = floor_bucket_start_ms(sample.timestamp_ms, TELEMETRY_BUCKET_MS);
        let to_flush = match self.pending_telemetry_bucket.as_mut() {
            Some(pending) if pending.bucket_start_ms == bucket_start_ms => {
                pending.record_sample(&sample);
                None
            }
            Some(_) => {
                self.pending_telemetry_bucket
                    .replace(WorkerTelemetryBucketRecord::from_sample(
                        self.worker_id.clone(),
                        &sample,
                    ))
            }
            None => {
                self.pending_telemetry_bucket = Some(WorkerTelemetryBucketRecord::from_sample(
                    self.worker_id.clone(),
                    &sample,
                ));
                None
            }
        };
        self.telemetry_ring.push_back(sample);
        to_flush
    }

    fn record_capacity_peak(
        &mut self,
        timestamp_ms: i64,
        slots_total: u32,
        slots_used: u32,
        active_tasks: u32,
    ) -> Option<WorkerTelemetryBucketRecord> {
        if let Some(latest) = self.telemetry_ring.back_mut()
            && timestamp_ms.saturating_sub(latest.timestamp_ms) <= 15_000
        {
            latest.raise_concurrency_peak(slots_total, slots_used, active_tasks);
        }
        let bucket_start_ms = floor_bucket_start_ms(timestamp_ms, TELEMETRY_BUCKET_MS);
        match self.pending_telemetry_bucket.as_mut() {
            Some(pending) if pending.bucket_start_ms == bucket_start_ms => {
                pending.record_capacity_peak(timestamp_ms, slots_total, slots_used, active_tasks);
                None
            }
            Some(_) => self.pending_telemetry_bucket.replace(
                WorkerTelemetryBucketRecord::from_capacity_update(
                    self.worker_id.clone(),
                    timestamp_ms,
                    slots_total,
                    slots_used,
                    active_tasks,
                ),
            ),
            None => {
                self.pending_telemetry_bucket =
                    Some(WorkerTelemetryBucketRecord::from_capacity_update(
                        self.worker_id.clone(),
                        timestamp_ms,
                        slots_total,
                        slots_used,
                        active_tasks,
                    ));
                None
            }
        }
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
        self.pending_stream_opens.clear();
        self.pending_component_preflights.clear();
        self.pending_hub_resolves.clear();
        self.pending_model_deletes.clear();
        self.pending_model_probes.clear();
        self.pending_model_imports.clear();
        self.pending_storage_gcs.clear();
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

// 冻结预留时的策略和身份，避免重连、策略更换或迟到的断开回收新代次。
struct Reservation {
    policy: Arc<dyn WorkerAdmissionPolicy>,
    request: WorkerAdmissionRequest,
    connection_epoch: u64,
    acknowledged: bool,
}

impl Reservation {
    async fn release(&self) -> anyhow::Result<()> {
        let result = if self.acknowledged {
            self.policy
                .disconnect(&self.request, self.connection_epoch)
                .await
        } else {
            self.policy
                .abort(&self.request, self.connection_epoch)
                .await
        };
        if let Err(error) = &result {
            tracing::warn!(worker_id = %self.request.worker_id, connection_epoch = self.connection_epoch, acknowledged = self.acknowledged, %error, "worker admission cleanup failed");
        }
        result
    }
}

#[derive(Default)]
struct ConnectionLease(Option<Reservation>);

impl ConnectionLease {
    fn epoch(&self) -> Option<u64> {
        self.0.as_ref().map(|r| r.connection_epoch)
    }
    async fn try_release(mut self) -> anyhow::Result<()> {
        let Some(reservation) = &self.0 else {
            return Ok(());
        };
        let result = reservation.release().await;
        // 已完成的失败由宿主对账；只有 future 被取消时才让 Drop 补做清理。
        self.0 = None;
        result
    }

    async fn release(self) {
        // 后台退出没有管理请求可接收错误；Reservation 已记录代次与失败原因。
        drop(self.try_release().await);
    }
}

impl Drop for ConnectionLease {
    fn drop(&mut self) {
        // 握手或清理 future 被取消时仍须通知原策略。正常路径显式等待清理。
        if let Some(reservation) = self.0.take() {
            match tokio::runtime::Handle::try_current() {
                Ok(runtime) => {
                    runtime.spawn(async move { reservation.release().await });
                }
                Err(error) => tracing::warn!(%error, "worker admission cleanup unavailable"),
            }
        }
    }
}

// 只冻结旧连接的派发，保留在途任务和返回通道。失败或取消时仅解冻原连接。
struct DispatchPause<'a> {
    registry: &'a InMemoryWorkerConnectionRegistry,
    worker_id: &'a str,
    conn_id: u64,
}

impl Drop for DispatchPause<'_> {
    fn drop(&mut self) {
        if let Some(conn) = self
            .registry
            .state
            .write()
            .workers
            .get_mut(self.worker_id)
            .and_then(|slot| slot.active_conn.as_mut())
            && conn.conn_id == self.conn_id
        {
            conn.paused = false;
        }
    }
}

// 已发布的连接如果在握手回包或读循环中被取消，不能等到下一次重连才释放代次。
struct PublishedConnection<'a> {
    registry: &'a InMemoryWorkerConnectionRegistry,
    worker_id: &'a str,
    conn_id: u64,
}

impl Drop for PublishedConnection<'_> {
    fn drop(&mut self) {
        if let Some(cleanup) =
            self.registry
                .detach_connection(self.worker_id, self.conn_id, false, None)
        {
            match tokio::runtime::Handle::try_current() {
                Ok(runtime) => {
                    runtime.spawn(cleanup.finish());
                }
                Err(error) => tracing::warn!(%error, "worker disconnect cleanup unavailable"),
            }
        }
    }
}

struct OfflineCleanup {
    worker_id: String,
    runtime_id: RuntimeId,
    lease: ConnectionLease,
    registry: crate::seams::WorkerExtensionRegistry,
}

impl OfflineCleanup {
    async fn finish(self) {
        let epoch = self.lease.epoch();
        self.lease.release().await;
        if let Err(error) = self
            .registry
            .on_worker_disconnected(&self.worker_id, Some(&self.runtime_id), epoch)
            .await
        {
            tracing::warn!(worker_id = %self.worker_id, %error, "extension disconnect cleanup failed");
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

impl InMemoryWorkerConnectionRegistry {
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

    async fn persist_telemetry_bucket(&self, bucket: WorkerTelemetryBucketRecord) {
        if let Err(error) = self
            .storage
            .workers()
            .upsert_worker_telemetry_bucket(&bucket)
            .await
        {
            tracing::warn!(
                worker_id = %bucket.worker_id,
                bucket_start_ms = bucket.bucket_start_ms,
                error = ?error,
                "failed to persist worker telemetry bucket"
            );
            // 若仍是同一分钟且节点仍在内存槽位中，将未落盘增量并回 pending，减少瞬时写锁错误造成的数据丢失。
            let mut guard = self.state.write();
            if let Some(slot) = guard.workers.get_mut(&bucket.worker_id) {
                match slot.pending_telemetry_bucket.as_mut() {
                    Some(existing) if existing.bucket_start_ms == bucket.bucket_start_ms => {
                        existing.merge_from(&bucket);
                    }
                    None => {
                        slot.pending_telemetry_bucket = Some(bucket);
                    }
                    Some(_) => {}
                }
            }
        }
    }

    async fn read_initial_hello(
        &self,
        sink: &mut dyn ControlFrameSink,
        source: &mut dyn ControlFrameSource,
    ) -> anyhow::Result<Option<Hello>> {
        let deadline = tokio::time::Instant::now() + self.config.hello_timeout;
        loop {
            if self.shutdown.is_cancelled() {
                send_shutdown_going_away(sink).await;
                return Ok(None);
            }
            let next_frame = tokio::select! {
                biased;
                _ = self.shutdown.cancelled() => {
                    send_shutdown_going_away(sink).await;
                    return Ok(None);
                }
                res = tokio::time::timeout_at(deadline, source.recv()) => res,
            };
            let frame = match next_frame {
                Ok(Ok(Some(frame))) => frame,
                Ok(Ok(None)) => return Ok(None),
                Ok(Err(ControlTransportError::MessageTooBig)) => {
                    let _ = sink
                        .close(Some(ControlCloseFrame {
                            code: 1009,
                            reason: "control frame exceeds 8 MiB limit".to_owned(),
                        }))
                        .await;
                    return Ok(None);
                }
                Ok(Err(ControlTransportError::Io(_))) => return Ok(None),
                Err(_) => {
                    let _ = self
                        .send_hello_rejection(
                            sink,
                            HelloRejectCode::InvalidHello,
                            "timed out waiting for hello handshake".to_owned(),
                            true,
                        )
                        .await;
                    return Ok(None);
                }
            };

            match frame {
                ControlFrame::Ping(payload) => {
                    if sink.send(ControlFrame::Pong(payload)).await.is_err() {
                        return Ok(None);
                    }
                }
                ControlFrame::Pong(_) => {}
                ControlFrame::Binary(_) => {
                    let _ = self
                        .send_hello_rejection(
                            sink,
                            HelloRejectCode::InvalidHello,
                            "control channel requires UTF-8 JSON text frames".to_owned(),
                            false,
                        )
                        .await;
                    let _ = sink
                        .close(Some(ControlCloseFrame {
                            code: 1003,
                            reason: "binary frames unsupported on control plane".to_owned(),
                        }))
                        .await;
                    return Ok(None);
                }
                ControlFrame::Close(_) => {
                    let _ = sink.close(None).await;
                    return Ok(None);
                }
                ControlFrame::Text(text) => match decode_worker_message(&text) {
                    Ok(WorkerToPlatformMessage::Hello(hello)) => return Ok(Some(*hello)),
                    Ok(_) => {
                        let _ = self
                            .send_hello_rejection(
                                sink,
                                HelloRejectCode::InvalidHello,
                                "first control frame must be hello".to_owned(),
                                false,
                            )
                            .await;
                        return Ok(None);
                    }
                    Err(err) => {
                        if let stravia_worker_contract::ControlFrameError::FrameTooLarge {
                            ..
                        } = err
                        {
                            let _ = sink
                                .close(Some(ControlCloseFrame {
                                    code: 1009,
                                    reason: "hello frame exceeds 8 MiB limit".to_owned(),
                                }))
                                .await;
                        } else {
                            let _ = self
                                .send_hello_rejection(
                                    sink,
                                    HelloRejectCode::InvalidHello,
                                    format!("invalid hello payload: {err}"),
                                    false,
                                )
                                .await;
                        }
                        return Ok(None);
                    }
                },
            }
        }
    }

    async fn send_hello_rejection(
        &self,
        sink: &mut dyn ControlFrameSink,
        code: HelloRejectCode,
        message: String,
        retryable: bool,
    ) -> anyhow::Result<()> {
        let ack = PlatformToWorkerMessage::HelloAck(Box::new(HelloAck::Rejected {
            code,
            message: message.clone(),
            platform_protocol_version: ProtocolVersion::CURRENT,
            retryable,
        }));
        let encoded = encode_platform_message(&ack)?;
        let _ = sink.send(ControlFrame::Text(encoded)).await;
        let _ = sink
            .close(Some(ControlCloseFrame {
                code: close_code_for_reject(code),
                reason: truncate_close_reason(&message),
            }))
            .await;
        Ok(())
    }

    fn send_to_online_worker(
        &self,
        worker_id: &str,
        msg: &PlatformToWorkerMessage,
    ) -> Result<(), WorkerDispatchError> {
        use stravia_worker_contract::{COMPONENT_ID_ENGINE_LLAMA, ENGINE_ID_LLAMA_CPP};
        let text = match msg {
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
        };
        self.enqueue_message(worker_id, msg, text)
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

    async fn handle_inbound_message(
        &self,
        worker_id: &str,
        runtime_id: &RuntimeId,
        msg: WorkerToPlatformMessage,
    ) -> Result<(), LoopExitReason> {
        let now_ms = chrono::Utc::now().timestamp_millis();
        match msg {
            WorkerToPlatformMessage::Hello(_) => {
                return Err(LoopExitReason::ProtocolViolation {
                    code: 1002,
                    reason: "unexpected duplicate hello frame after handshake".to_owned(),
                });
            }
            WorkerToPlatformMessage::Heartbeat(hb) => {
                let (event, bucket_to_flush) = {
                    let mut guard = self.state.write();
                    let Some(slot) = guard.workers.get_mut(worker_id) else {
                        return Ok(());
                    };
                    if slot.last_heartbeat_seq.is_some_and(|prev| hb.seq <= prev) {
                        return Ok(());
                    }
                    slot.last_heartbeat_seq = Some(hb.seq);
                    slot.last_seen_at_ms = Some(now_ms);
                    if let Some(telemetry) = hb.telemetry {
                        slot.telemetry = Some(telemetry);
                    }
                    let bucket_to_flush = if let Some(telemetry) = slot.telemetry.as_ref() {
                        let sample = WorkerTelemetrySample::from_heartbeat(
                            now_ms,
                            slot.hardware_snapshot.as_ref(),
                            telemetry,
                            &slot.capability_slots,
                            slot.in_flight_tasks.len(),
                        );
                        slot.record_telemetry_sample(sample)
                    } else {
                        None
                    };
                    (
                        WorkerEvent::WorkerTelemetry {
                            worker_id: worker_id.to_owned(),
                            telemetry: slot.telemetry.clone(),
                            capability_slots: slot.capability_slots.clone(),
                            timestamp_ms: now_ms,
                        },
                        bucket_to_flush,
                    )
                };
                if let Some(bucket) = bucket_to_flush {
                    self.persist_telemetry_bucket(bucket).await;
                }
                if let Err(error) = self
                    .storage
                    .workers()
                    .update_worker_snapshots(worker_id, None, None, Some(now_ms))
                    .await
                {
                    tracing::warn!(worker_id = %worker_id, error = ?error, "failed to persist heartbeat last_seen_at");
                }
                self.emit_event(event);
            }
            WorkerToPlatformMessage::CapacityUpdate(cap) => {
                let (slots, avail, bucket_to_flush) = {
                    let mut guard = self.state.write();
                    let Some(slot) = guard.workers.get_mut(worker_id) else {
                        return Ok(());
                    };
                    if slot.last_capacity_seq.is_some_and(|prev| cap.seq <= prev) {
                        return Ok(());
                    }
                    slot.last_capacity_seq = Some(cap.seq);
                    slot.last_seen_at_ms = Some(now_ms);
                    slot.capability_slots = cap.capability_slots;
                    slot.capacity_version = slot.capacity_version.wrapping_add(1);
                    let slots_total = slot
                        .capability_slots
                        .iter()
                        .map(|s| s.total_slots)
                        .fold(0u32, u32::saturating_add);
                    let slots_used = slot
                        .capability_slots
                        .iter()
                        .map(|s| s.used_slots)
                        .fold(0u32, u32::saturating_add);
                    let active_tasks = u32::try_from(slot.in_flight_tasks.len())
                        .unwrap_or(u32::MAX)
                        .max(slot.telemetry.as_ref().map_or(0, |t| t.active_tasks));
                    let bucket_to_flush =
                        slot.record_capacity_peak(now_ms, slots_total, slots_used, active_tasks);
                    (
                        slot.capability_slots.clone(),
                        slot.available_capabilities.clone(),
                        bucket_to_flush,
                    )
                };
                if let Some(bucket) = bucket_to_flush {
                    self.persist_telemetry_bucket(bucket).await;
                }
                self.emit_capacity_change(
                    worker_id,
                    WorkerRuntimeConnectionState::Online,
                    slots.clone(),
                    avail,
                    now_ms,
                );
                let telemetry = self
                    .state
                    .read()
                    .workers
                    .get(worker_id)
                    .and_then(|s| s.telemetry.clone());
                self.emit_event(WorkerEvent::WorkerTelemetry {
                    worker_id: worker_id.to_owned(),
                    telemetry,
                    capability_slots: slots,
                    timestamp_ms: now_ms,
                });
            }
            WorkerToPlatformMessage::InventoryUpdate(inv) => {
                if has_duplicate_models(&inv.models) {
                    return Err(LoopExitReason::ProtocolViolation {
                        code: 1008,
                        reason: "inventory_update contains duplicate (engine_id, model_id)"
                            .to_owned(),
                    });
                }
                let (rt_snapshot, models, slots, avail) = {
                    let mut guard = self.state.write();
                    let Some(slot) = guard.workers.get_mut(worker_id) else {
                        return Ok(());
                    };
                    if slot.last_inventory_seq.is_some_and(|prev| inv.seq <= prev) {
                        return Ok(());
                    }
                    slot.last_inventory_seq = Some(inv.seq);
                    slot.last_seen_at_ms = Some(now_ms);
                    if let Some(rt) = slot.runtime_snapshot.as_mut() {
                        rt.installed_components = inv.installed_components;
                        rt.installed_engines = inv.installed_engines;
                    }
                    slot.models = inv.models;
                    slot.available_capabilities = inv.available_capabilities;
                    (
                        slot.runtime_snapshot.clone(),
                        slot.models.clone(),
                        slot.capability_slots.clone(),
                        slot.available_capabilities.clone(),
                    )
                };

                if let Err(error) = self
                    .storage
                    .workers()
                    .update_worker_snapshots(worker_id, None, rt_snapshot.as_ref(), Some(now_ms))
                    .await
                {
                    tracing::warn!(worker_id = %worker_id, error = ?error, "failed to persist inventory runtime snapshot");
                }
                let reported = to_reported_models(&models, now_ms);
                if let Err(error) = self
                    .storage
                    .workers()
                    .sync_worker_models(worker_id, &reported, now_ms)
                    .await
                {
                    tracing::warn!(worker_id = %worker_id, error = ?error, "failed to sync worker models on inventory update");
                }
                self.emit_event(WorkerEvent::WorkerModelsChanged {
                    worker_id: worker_id.to_owned(),
                    models,
                    timestamp_ms: now_ms,
                });
                self.emit_capacity_change(
                    worker_id,
                    WorkerRuntimeConnectionState::Online,
                    slots,
                    avail,
                    now_ms,
                );
            }
            WorkerToPlatformMessage::CredentialRotated(rotated) => {
                match self
                    .storage
                    .workers()
                    .confirm_worker_credential_rotation(worker_id, &rotated.key_id)
                    .await
                {
                    Ok(true) => {
                        tracing::info!(
                            worker_id = %worker_id,
                            key_id = %rotated.key_id,
                            "worker confirmed dual-key credential rotation"
                        );
                    }
                    Ok(false) => {
                        tracing::warn!(
                            worker_id = %worker_id,
                            key_id = %rotated.key_id,
                            "credential rotation confirmation key_id did not match active key"
                        );
                    }
                    Err(error) => {
                        tracing::warn!(
                            worker_id = %worker_id,
                            key_id = %rotated.key_id,
                            error = ?error,
                            "failed to persist credential rotation confirmation"
                        );
                    }
                }
            }
            WorkerToPlatformMessage::OpenStreamAck(ack) => {
                let tx = self
                    .state
                    .write()
                    .workers
                    .get_mut(worker_id)
                    .and_then(|s| s.pending_stream_opens.remove(&ack.stream_id));
                if let Some(tx) = tx {
                    let _ = tx.send(Ok(()));
                }
            }
            WorkerToPlatformMessage::OpenStreamRejected(rej) => {
                let tx = self
                    .state
                    .write()
                    .workers
                    .get_mut(worker_id)
                    .and_then(|s| s.pending_stream_opens.remove(&rej.stream_id));
                if let Some(tx) = tx {
                    let _ = tx.send(Err(rej.error));
                }
            }
            WorkerToPlatformMessage::TaskProgress(progress) => {
                let tx = self
                    .state
                    .read()
                    .workers
                    .get(worker_id)
                    .and_then(|s| s.in_flight_tasks.get(&progress.task_id))
                    .map(|e| e.progress_tx.clone());
                if let Some(tx) = tx {
                    let _ = tx.try_send(progress);
                }
            }
            WorkerToPlatformMessage::TaskFinished(finished) => {
                let finished = *finished;
                let task_id = finished.task_id.clone();
                let (entry, active_task_ids) = {
                    let mut guard = self.state.write();
                    let Some(slot) = guard.workers.get_mut(worker_id) else {
                        return Ok(());
                    };
                    let entry = slot.in_flight_tasks.remove(&task_id);
                    slot.record_recently_finished(task_id.clone());
                    let mut active: Vec<TaskId> = slot.in_flight_tasks.keys().cloned().collect();
                    active.sort_by(|a, b| a.as_str().cmp(b.as_str()));
                    (entry, active)
                };
                if let Some(entry) = entry {
                    let _ = entry.finished_tx.send(finished.outcome);
                }
                let _ = self.send_to_online_worker(
                    worker_id,
                    &PlatformToWorkerMessage::TaskAck(TaskAck { task_id }),
                );
                self.emit_event(WorkerEvent::WorkerTasksChanged {
                    worker_id: worker_id.to_owned(),
                    active_task_ids,
                    timestamp_ms: now_ms,
                });
            }
            WorkerToPlatformMessage::ComponentPreflightResult(res) => {
                let res = *res;
                let tx = self
                    .state
                    .write()
                    .workers
                    .get_mut(worker_id)
                    .and_then(|s| s.pending_component_preflights.remove(&res.request_id));
                if let Some(tx) = tx {
                    let _ = tx.send(res);
                }
            }
            WorkerToPlatformMessage::ComponentProgress(progress) => {
                let tx = self
                    .state
                    .read()
                    .workers
                    .get(worker_id)
                    .and_then(|s| s.active_component_jobs.get(&progress.job_id))
                    .map(|e| e.progress_tx.clone());
                if let Some(tx) = tx {
                    let _ = tx.try_send(progress.clone());
                }
                self.emit_event(WorkerEvent::ComponentJob {
                    worker_id: worker_id.to_owned(),
                    job_id: progress.job_id.clone(),
                    component_id: progress.component_id.clone(),
                    progress: Some(progress),
                    finished: None,
                    timestamp_ms: now_ms,
                });
            }
            WorkerToPlatformMessage::ComponentFinished(finished) => {
                let finished = *finished;
                let entry = self
                    .state
                    .write()
                    .workers
                    .get_mut(worker_id)
                    .and_then(|s| s.active_component_jobs.remove(&finished.job_id));
                if let Some(entry) = entry {
                    let _ = entry.finished_tx.send(finished.outcome.clone());
                }
                self.emit_event(WorkerEvent::ComponentJob {
                    worker_id: worker_id.to_owned(),
                    job_id: finished.job_id,
                    component_id: finished.component_id,
                    progress: None,
                    finished: Some(finished.outcome),
                    timestamp_ms: now_ms,
                });
            }
            WorkerToPlatformMessage::ExtEvent(event) => {
                let ctx = crate::seams::WorkerExtensionContext {
                    worker_id: worker_id.to_owned(),
                    runtime_id: runtime_id.clone(),
                };
                let registry = self.seams.extension_registry.read().clone();
                if registry.get(&event.namespace).is_some() {
                    if let Err(error) = registry.handle_event(&ctx, event).await {
                        tracing::warn!(worker_id = %worker_id, error = ?error, "extension event handler error");
                    }
                } else {
                    tracing::warn!(
                        worker_id = %worker_id,
                        namespace = %event.namespace,
                        "received ext_event for unregistered namespace"
                    );
                }
            }
            WorkerToPlatformMessage::ExtResponse(response) => {
                let response = *response;
                let tx = self.state.write().workers.get_mut(worker_id).and_then(|s| {
                    s.pending_ext_requests
                        .remove(&(response.request_id.clone(), response.namespace.clone()))
                });
                let ctx = crate::seams::WorkerExtensionContext {
                    worker_id: worker_id.to_owned(),
                    runtime_id: runtime_id.clone(),
                };
                let registry = self.seams.extension_registry.read().clone();
                if registry.get(&response.namespace).is_some()
                    && let Err(error) = registry.handle_response(&ctx, response.clone()).await
                {
                    tracing::warn!(worker_id = %worker_id, error = ?error, "extension response handler error");
                }
                if let Some(tx) = tx {
                    let _ = tx.send(response);
                }
            }
            WorkerToPlatformMessage::HubResolveResponse(resp) => {
                let tx = self
                    .state
                    .write()
                    .workers
                    .get_mut(worker_id)
                    .and_then(|s| s.pending_hub_resolves.remove(&resp.request_id));
                if let Some(tx) = tx {
                    let _ = tx.send(resp);
                }
            }
            WorkerToPlatformMessage::ModelDownloadProgress(progress) => {
                self.persist_download_progress(worker_id, &progress, now_ms)
                    .await;
                self.emit_event(WorkerEvent::ModelDownload {
                    worker_id: worker_id.to_owned(),
                    job_id: progress.job_id.clone(),
                    progress: Some(progress),
                    finished: None,
                    timestamp_ms: now_ms,
                });
            }
            WorkerToPlatformMessage::ModelDownloadFinished(finished) => {
                let finished = *finished;
                if let Some(slot) = self.state.write().workers.get_mut(worker_id) {
                    slot.active_download_jobs.remove(&finished.job_id);
                }
                self.persist_download_finished(worker_id, &finished, now_ms)
                    .await;
                self.emit_event(WorkerEvent::ModelDownload {
                    worker_id: worker_id.to_owned(),
                    job_id: finished.job_id.clone(),
                    progress: None,
                    finished: Some(finished.clone()),
                    timestamp_ms: now_ms,
                });
                let _ = self.send_to_online_worker(
                    worker_id,
                    &PlatformToWorkerMessage::ModelDownloadAck(ModelDownloadAck {
                        job_id: finished.job_id,
                    }),
                );
            }
            WorkerToPlatformMessage::ModelDeleteResponse(resp) => {
                let tx = self
                    .state
                    .write()
                    .workers
                    .get_mut(worker_id)
                    .and_then(|s| s.pending_model_deletes.remove(&resp.request_id));
                if let Some(tx) = tx {
                    let _ = tx.send(resp);
                }
            }
            WorkerToPlatformMessage::ModelProbeLocalResponse(resp) => {
                let tx = self
                    .state
                    .write()
                    .workers
                    .get_mut(worker_id)
                    .and_then(|s| s.pending_model_probes.remove(&resp.request_id));
                if let Some(tx) = tx {
                    let _ = tx.send(resp);
                }
            }
            WorkerToPlatformMessage::ModelImportLocalResponse(resp) => {
                let tx = self
                    .state
                    .write()
                    .workers
                    .get_mut(worker_id)
                    .and_then(|s| s.pending_model_imports.remove(&resp.request_id));
                if let Some(tx) = tx {
                    let _ = tx.send(resp);
                }
            }
            WorkerToPlatformMessage::StorageGcResponse(resp) => {
                let tx = self
                    .state
                    .write()
                    .workers
                    .get_mut(worker_id)
                    .and_then(|s| s.pending_storage_gcs.remove(&resp.request_id));
                if let Some(tx) = tx {
                    let _ = tx.send(resp);
                }
            }
        }
        Ok(())
    }

    async fn persist_download_progress(
        &self,
        worker_id: &str,
        progress: &ModelDownloadProgress,
        now_ms: i64,
    ) {
        let workers = self.storage.workers();
        if let Ok(Some(existing)) = workers.get_download_job(progress.job_id.as_str()).await {
            if existing.worker_id != worker_id {
                return;
            }
            if existing.status == WorkerDownloadJobStatus::Queued {
                let _ = workers
                    .transition_download_job(
                        progress.job_id.as_str(),
                        TransitionDownloadJob {
                            expected_statuses: vec![WorkerDownloadJobStatus::Queued],
                            next_status: WorkerDownloadJobStatus::Running,
                            stage: None,
                            downloaded_bytes: None,
                            total_bytes: None,
                            selected_mirror: None,
                            increment_retry_count: false,
                            error_code: None,
                            error_message: None,
                        },
                        now_ms,
                    )
                    .await;
            }
        }
        let selected_mirror = progress
            .selected_mirror
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(|m| Some(m.to_owned()));
        if let Err(error) = workers
            .update_download_job_progress(
                progress.job_id.as_str(),
                UpdateDownloadJobProgress {
                    stage: map_download_stage(progress.stage),
                    downloaded_bytes: progress.downloaded_bytes,
                    total_bytes: Some(progress.total_bytes),
                    selected_mirror,
                },
                now_ms,
            )
            .await
        {
            tracing::warn!(
                worker_id = %worker_id,
                job_id = %progress.job_id,
                error = ?error,
                "failed to persist model download progress"
            );
        }
    }

    async fn persist_download_finished(
        &self,
        worker_id: &str,
        finished: &ModelDownloadFinished,
        now_ms: i64,
    ) {
        let workers = self.storage.workers();
        let Ok(Some(existing)) = workers.get_download_job(finished.job_id.as_str()).await else {
            return;
        };
        if existing.worker_id != worker_id || existing.status.is_terminal() {
            return;
        }
        if matches!(finished.outcome, ModelDownloadOutcome::Completed { .. })
            && existing.status == WorkerDownloadJobStatus::Queued
        {
            let _ = workers
                .transition_download_job(
                    finished.job_id.as_str(),
                    TransitionDownloadJob {
                        expected_statuses: vec![WorkerDownloadJobStatus::Queued],
                        next_status: WorkerDownloadJobStatus::Running,
                        stage: None,
                        downloaded_bytes: None,
                        total_bytes: None,
                        selected_mirror: None,
                        increment_retry_count: false,
                        error_code: None,
                        error_message: None,
                    },
                    now_ms,
                )
                .await;
        }
        let transition = match &finished.outcome {
            ModelDownloadOutcome::Completed { model } => TransitionDownloadJob {
                expected_statuses: vec![
                    WorkerDownloadJobStatus::Running,
                    WorkerDownloadJobStatus::Paused,
                ],
                next_status: WorkerDownloadJobStatus::Completed,
                stage: Some(Some(WorkerDownloadJobStage::Committing)),
                downloaded_bytes: Some(model.disk_bytes.max(existing.downloaded_bytes)),
                total_bytes: Some(model.disk_bytes.max(existing.total_bytes)),
                selected_mirror: None,
                increment_retry_count: false,
                error_code: Some(None),
                error_message: Some(None),
            },
            ModelDownloadOutcome::Failed { error, .. } => TransitionDownloadJob {
                expected_statuses: vec![
                    WorkerDownloadJobStatus::Queued,
                    WorkerDownloadJobStatus::Running,
                    WorkerDownloadJobStatus::Paused,
                ],
                next_status: WorkerDownloadJobStatus::Failed,
                stage: None,
                downloaded_bytes: None,
                total_bytes: None,
                selected_mirror: None,
                increment_retry_count: true,
                error_code: Some(Some(error.code.as_str().to_owned())),
                error_message: Some(Some(error.message.clone())),
            },
            ModelDownloadOutcome::Cancelled => TransitionDownloadJob {
                expected_statuses: vec![
                    WorkerDownloadJobStatus::Queued,
                    WorkerDownloadJobStatus::Running,
                    WorkerDownloadJobStatus::Paused,
                ],
                next_status: WorkerDownloadJobStatus::Cancelled,
                stage: None,
                downloaded_bytes: None,
                total_bytes: None,
                selected_mirror: None,
                increment_retry_count: false,
                error_code: Some(None),
                error_message: Some(None),
            },
        };
        if let Err(error) = workers
            .transition_download_job(finished.job_id.as_str(), transition, now_ms)
            .await
        {
            tracing::warn!(
                worker_id = %worker_id,
                job_id = %finished.job_id,
                error = ?error,
                "failed to persist model download terminal transition"
            );
        }
    }

    // 在第一个 await 之前完成摘除、发布状态并交出宽限定时器，取消不会留下无人回收的槽位。
    fn detach_connection(
        &self,
        worker_id: &str,
        conn_id: u64,
        allow_grace: bool,
        pending: Option<&mut Option<WorkerTelemetryBucketRecord>>,
    ) -> Option<OfflineCleanup> {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let mut guard = self.state.write();
        let slot = guard.workers.get_mut(worker_id)?;
        let conn = slot.active_conn.take_if(|c| c.conn_id == conn_id)?;
        slot.disconnected_at_ms = Some(now_ms);
        slot.capability_slots.clear();
        slot.capacity_version = slot.capacity_version.wrapping_add(1);
        slot.telemetry = None;
        // 取消路径不能等待写入，保留未刷盘增量供后续扫描。
        if let Some(pending) = pending {
            *pending = slot.pending_telemetry_bucket.take();
        }
        let mut drained = None;
        let cleanup = if allow_grace
            && !self.shutdown.is_cancelled()
            && !self.config.reconnect_grace.is_zero()
        {
            let grace_token = self.alloc_id();
            let (cancel_tx, grace_rx) = oneshot::channel();
            let duration = self.config.reconnect_grace;
            slot.connection_state = WorkerRuntimeConnectionState::ReconnectingGrace;
            slot.grace_expires_at_ms = Some(
                now_ms.saturating_add(i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)),
            );
            slot.grace_state = Some(GraceState {
                grace_token,
                runtime_id: conn.runtime_id.clone(),
                cancel_tx: Some(cancel_tx),
            });
            slot.abort_short_lived_rpcs();
            self.spawn_grace_expiry_task(
                worker_id.to_owned(),
                grace_token,
                conn.runtime_id.clone(),
                duration,
                grace_rx,
            );
            None
        } else {
            slot.connection_state = WorkerRuntimeConnectionState::Offline;
            slot.grace_expires_at_ms = None;
            drained = Some(slot.drain_all_execution_waiters());
            Some(OfflineCleanup {
                worker_id: worker_id.to_owned(),
                runtime_id: conn.runtime_id.clone(),
                lease: std::mem::take(&mut slot.lease),
                registry: self.seams.extension_registry.read().clone(),
            })
        };
        self.emit_event(WorkerEvent::WorkerState {
            worker_id: worker_id.to_owned(),
            connection_state: slot.connection_state,
            admin_state: Some(slot.admin_state),
            runtime_id: Some(conn.runtime_id),
            timestamp_ms: now_ms,
        });
        self.emit_capacity_change(
            worker_id,
            slot.connection_state,
            Vec::new(),
            slot.available_capabilities.clone(),
            now_ms,
        );
        if drained.as_ref().is_some_and(|d| !d.tasks.is_empty()) {
            self.emit_event(WorkerEvent::WorkerTasksChanged {
                worker_id: worker_id.to_owned(),
                active_task_ids: Vec::new(),
                timestamp_ms: now_ms,
            });
        }
        drop(guard);
        if let Some(drained) = drained {
            let err = TaskError::new(
                TaskErrorCode::ExecutionFailed,
                "worker disconnected without reconnect grace",
            );
            drained.fail_all(&err, &err);
        }
        cleanup
    }

    async fn handle_connection_exit(&self, worker_id: &str, conn_id: u64, allow_grace: bool) {
        let mut pending = None;
        if let Some(cleanup) =
            self.detach_connection(worker_id, conn_id, allow_grace, Some(&mut pending))
        {
            cleanup.finish().await;
        }
        if let Some(bucket) = pending {
            self.persist_telemetry_bucket(bucket).await;
        }
    }

    fn spawn_grace_expiry_task(
        &self,
        worker_id: String,
        grace_token: u64,
        runtime_id: RuntimeId,
        grace_duration: Duration,
        grace_rx: oneshot::Receiver<()>,
    ) {
        let state = Arc::clone(&self.state);
        let seams = self.seams.clone();
        let event_tx = self.event_tx.clone();
        let capacity_tx = self.capacity_tx.clone();
        let shutdown = self.shutdown.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = grace_rx => return,
                _ = shutdown.cancelled() => {},
                _ = tokio::time::sleep(grace_duration) => {}
            }
            let now_ms = chrono::Utc::now().timestamp_millis();
            let extracted = {
                let mut guard = state.write();
                let Some(slot) = guard.workers.get_mut(&worker_id) else {
                    return;
                };
                if slot
                    .grace_state
                    .as_ref()
                    .is_none_or(|g| g.grace_token != grace_token)
                {
                    return;
                }
                if slot.active_conn.is_some() {
                    slot.grace_state = None;
                    return;
                }
                slot.grace_state = None;
                slot.connection_state = WorkerRuntimeConnectionState::Offline;
                slot.grace_expires_at_ms = None;
                slot.capability_slots.clear();
                slot.telemetry = None;
                let drained = slot.drain_all_execution_waiters();
                (
                    slot.admin_state,
                    slot.available_capabilities.clone(),
                    drained,
                    std::mem::take(&mut slot.lease),
                )
            };

            let (admin_state, avail, drained, lease) = extracted;
            let epoch = lease.epoch();
            lease.release().await;
            let had_tasks = !drained.tasks.is_empty();
            let err = TaskError::new(
                TaskErrorCode::ExecutionFailed,
                "worker reconnect grace window expired",
            );
            drained.fail_all(&err, &err);

            let registry = seams.extension_registry.read().clone();
            if let Err(error) = registry
                .on_worker_disconnected(&worker_id, Some(&runtime_id), epoch)
                .await
            {
                tracing::warn!(worker_id = %worker_id, error = ?error, "extension grace expiry cleanup failed");
            }

            let _ = event_tx.send(WorkerEvent::WorkerState {
                worker_id: worker_id.clone(),
                connection_state: WorkerRuntimeConnectionState::Offline,
                admin_state: Some(admin_state),
                runtime_id: Some(runtime_id),
                timestamp_ms: now_ms,
            });
            let _ = capacity_tx.send(WorkerCapacityChanged {
                worker_id: worker_id.clone(),
                connection_state: WorkerRuntimeConnectionState::Offline,
                capability_slots: Vec::new(),
                available_capabilities: avail,
                timestamp_ms: now_ms,
            });
            if had_tasks {
                let _ = event_tx.send(WorkerEvent::WorkerTasksChanged {
                    worker_id,
                    active_task_ids: Vec::new(),
                    timestamp_ms: now_ms,
                });
            }
        });
    }
}

#[async_trait]
impl WorkerConnectionRegistry for InMemoryWorkerConnectionRegistry {
    fn admission_lock(&self) -> &AsyncMutex<()> {
        &self.admission_lock
    }

    fn platform_process_id(&self) -> &PlatformProcessId {
        &self.platform_process_id
    }

    fn instance_id(&self) -> &str {
        &self.instance_id
    }

    fn config(&self) -> &WorkerControlPlaneConfig {
        &self.config
    }

    async fn serve_connection(
        &self,
        auth: AuthenticatedWorker,
        stream: WorkerControlStream,
    ) -> anyhow::Result<()> {
        let worker_id = auth.worker.id.clone();
        let WorkerControlStream {
            mut sink,
            mut source,
        } = stream;

        // Step 1: Wait for Hello within hello_timeout.
        let Some(hello) = self.read_initial_hello(&mut *sink, &mut *source).await? else {
            return Ok(());
        };

        // Step 2: Phase 2 admission under exclusive admission lock so concurrent
        // Hellos cannot race past the quota policy.
        let conn_id = self.alloc_id();
        let (outbound_tx, mut outbound_rx) =
            mpsc::channel(self.config.outbound_queue_capacity.max(1));
        let (close_signal_tx, mut close_signal_rx) = watch::channel(None);

        let _published;
        let admitted = {
            let _adm_guard = self.admission_lock().lock().await;

            if self.shutdown.is_cancelled() {
                drop(_adm_guard);
                send_shutdown_going_away(&mut *sink).await;
                return Ok(());
            }

            if hello.runtime_id.as_str().trim().is_empty()
                || hello.worker_software_version.trim().is_empty()
            {
                drop(_adm_guard);
                let _ = self
                    .send_hello_rejection(
                        &mut *sink,
                        HelloRejectCode::InvalidHello,
                        "hello requires non-empty runtime_id and worker_software_version"
                            .to_owned(),
                        false,
                    )
                    .await;
                return Ok(());
            }

            if has_duplicate_models(&hello.snapshot.models) {
                drop(_adm_guard);
                let _ = self
                    .send_hello_rejection(
                        &mut *sink,
                        HelloRejectCode::InvalidHello,
                        "hello snapshot contains duplicate (engine_id, model_id)".to_owned(),
                        false,
                    )
                    .await;
                return Ok(());
            }

            let negotiated = match negotiate_protocol(
                ProtocolVersion::CURRENT,
                &self.config.supported_features,
                hello.protocol_version,
                &hello.supported_features,
            ) {
                Ok(n) => n,
                Err(err) => {
                    drop(_adm_guard);
                    let _ = self
                        .send_hello_rejection(
                            &mut *sink,
                            HelloRejectCode::ProtocolVersionMismatch,
                            err.to_string(),
                            false,
                        )
                        .await;
                    return Ok(());
                }
            };

            let Some(fresh_worker) = self.storage.workers().get_worker(&worker_id).await? else {
                drop(_adm_guard);
                let _ = self
                    .send_hello_rejection(
                        &mut *sink,
                        HelloRejectCode::WorkerRevoked,
                        "worker does not exist".to_owned(),
                        false,
                    )
                    .await;
                return Ok(());
            };

            let other_online_worker_count = {
                let guard = self.state.read();
                guard
                    .workers
                    .values()
                    .filter(|slot| {
                        slot.worker_id != worker_id && slot.connection_state.occupies_quota_slot()
                    })
                    .count()
            };

            let admission_policy = Arc::clone(self.seams.admission_policy.load().as_ref());
            let adm_req = WorkerAdmissionRequest {
                worker_id: worker_id.clone(),
                deployment_mode: fresh_worker.deployment_mode,
                admin_state: fresh_worker.admin_state,
                other_online_worker_count,
                runtime_id: hello.runtime_id.clone(),
            };
            if let Err(rej) = admission_policy.evaluate_connect(&adm_req).await {
                drop(_adm_guard);
                let _ = self
                    .send_hello_rejection(&mut *sink, rej.code, rej.message, rej.retryable)
                    .await;
                return Ok(());
            }

            let mut lease = match admission_policy.reserve(&adm_req).await {
                Ok(epoch) => ConnectionLease(epoch.map(|connection_epoch| Reservation {
                    policy: admission_policy,
                    request: adm_req,
                    connection_epoch,
                    acknowledged: false,
                })),
                Err(rej) => {
                    drop(_adm_guard);
                    self.send_hello_rejection(&mut *sink, rej.code, rej.message, rej.retryable)
                        .await?;
                    return Ok(());
                }
            };

            let next_generation = {
                let guard = self.state.read();
                guard
                    .workers
                    .get(&worker_id)
                    .map(|s| s.entitlement_generation + 1)
                    .unwrap_or(1)
            };

            let entitlement_provider = Arc::clone(self.seams.entitlement_provider.load().as_ref());
            let ent_ctx = WorkerEntitlementContext {
                worker: &fresh_worker,
                instance_id: &self.instance_id,
            };
            let entitlement = match entitlement_provider
                .build_effective_bundle(&ent_ctx, next_generation)
                .await
            {
                Ok(bundle) => bundle,
                Err(err) => {
                    lease.release().await;
                    drop(_adm_guard);
                    let _ = self
                        .send_hello_rejection(
                            &mut *sink,
                            HelloRejectCode::EntitlementConflict,
                            format!("entitlement resolution failed: {err}"),
                            false,
                        )
                        .await;
                    return Ok(());
                }
            };

            let db_downloads = match self
                .storage
                .workers()
                .list_download_jobs(Some(&worker_id), None)
                .await
            {
                Ok(jobs) => jobs,
                Err(error) => {
                    lease.release().await;
                    return Err(error);
                }
            };
            let pause = if lease.0.is_some() {
                let mut guard = self.state.write();
                guard
                    .workers
                    .get_mut(&worker_id)
                    .and_then(|slot| slot.active_conn.as_mut())
                    .map(|conn| {
                        conn.paused = true;
                        DispatchPause {
                            registry: self,
                            worker_id: &worker_id,
                            conn_id: conn.conn_id,
                        }
                    })
            } else {
                None
            };
            if let Some(reservation) = &mut lease.0
                && let Err(rej) = reservation
                    .policy
                    .commit(&reservation.request, reservation.connection_epoch)
                    .await
            {
                lease.release().await;
                drop(pause);
                drop(_adm_guard);
                self.send_hello_rejection(&mut *sink, rej.code, rej.message, rej.retryable)
                    .await?;
                return Ok(());
            }
            let now_ms = chrono::Utc::now().timestamp_millis();

            // 停机与发布必须在同一把状态锁内排序；闭包外才可等待清理和网络 I/O。
            let publish = || {
                let mut guard = self.state.write();
                if guard.closing || self.shutdown.is_cancelled() {
                    return None;
                }
                let slot = guard
                    .workers
                    .entry(worker_id.clone())
                    .or_insert_with(|| WorkerSlotState::new(&fresh_worker));

                let old_conn = slot.active_conn.take();
                let old_lease = std::mem::replace(&mut slot.lease, std::mem::take(&mut lease));
                let old_grace = slot.grace_state.take();
                let old_grace_runtime = old_grace.as_ref().map(|g| g.runtime_id.clone());
                if let Some(mut grace) = old_grace
                    && let Some(cancel_tx) = grace.cancel_tx.take()
                {
                    let _ = cancel_tx.send(());
                }

                let active_prev_runtime = old_conn
                    .as_ref()
                    .map(|c| c.runtime_id.clone())
                    .or(old_grace_runtime.clone());
                let same_runtime = active_prev_runtime.as_ref() == Some(&hello.runtime_id);

                let mut reconcile = ReconcileDirectives::default();
                let mut post_hello_messages = Vec::<PlatformToWorkerMessage>::new();
                let mut stale_waiters = None;
                let mut missing_tasks = Vec::new();

                if same_runtime {
                    slot.abort_short_lived_rpcs();

                    let reported_active: HashSet<TaskId> =
                        hello.active_task_ids.iter().cloned().collect();
                    let reported_completed: HashSet<TaskId> =
                        hello.completed_unacked_task_ids.iter().cloned().collect();

                    for tid in &hello.completed_unacked_task_ids {
                        if slot.in_flight_tasks.contains_key(tid) {
                            reconcile.resend_completed_task_ids.push(tid.clone());
                        } else {
                            post_hello_messages.push(PlatformToWorkerMessage::TaskAck(TaskAck {
                                task_id: tid.clone(),
                            }));
                        }
                    }
                    for tid in &hello.active_task_ids {
                        if slot.in_flight_tasks.get(tid).is_some_and(|task| {
                            !task.cancel_requested && !task.finished_tx.is_closed()
                        }) {
                            reconcile.retain_task_ids.push(tid.clone());
                        } else {
                            reconcile.cancel_task_ids.push(tid.clone());
                        }
                    }
                    let orphan_keys: Vec<TaskId> = slot
                        .in_flight_tasks
                        .keys()
                        .filter(|tid| {
                            !reported_active.contains(*tid) && !reported_completed.contains(*tid)
                        })
                        .cloned()
                        .collect();
                    for tid in orphan_keys {
                        if let Some(entry) = slot.in_flight_tasks.remove(&tid) {
                            missing_tasks.push((tid, entry));
                        }
                    }
                } else {
                    stale_waiters = Some(slot.drain_all_execution_waiters());
                    reconcile.cancel_task_ids = hello.active_task_ids.clone();
                    for tid in &hello.completed_unacked_task_ids {
                        post_hello_messages.push(PlatformToWorkerMessage::TaskAck(TaskAck {
                            task_id: tid.clone(),
                        }));
                    }
                }

                // Reconcile downloads against persisted worker_download_jobs.
                reconcile_downloads(
                    &hello.active_download_jobs,
                    &db_downloads,
                    text_negotiated(&negotiated),
                    &mut reconcile,
                    &mut post_hello_messages,
                );
                slot.active_download_jobs = reconcile
                    .resume_download_job_ids
                    .iter()
                    .chain(reconcile.resend_completed_download_job_ids.iter())
                    .cloned()
                    .collect();

                if fresh_worker.admin_state == WorkerAdminState::Draining {
                    post_hello_messages.push(PlatformToWorkerMessage::DrainNotice(DrainNotice {
                        draining: true,
                        reason: Some("worker is in persistent draining state".to_owned()),
                    }));
                }

                slot.admin_state = fresh_worker.admin_state;
                slot.connection_state = WorkerRuntimeConnectionState::Online;
                slot.active_conn = Some(ActiveConnectionHandle {
                    conn_id,
                    paused: false,
                    runtime_id: hello.runtime_id.clone(),
                    outbound_tx,
                    close_signal_tx,
                });
                slot.last_runtime_id = Some(hello.runtime_id.clone());
                slot.worker_software_version = Some(hello.worker_software_version.clone());
                slot.negotiated_protocol = Some(negotiated.clone());
                slot.entitlement = Some(entitlement.clone());
                slot.entitlement_generation = entitlement.generation;
                slot.hardware_snapshot = Some(hello.snapshot.hardware.clone());
                slot.runtime_snapshot = Some(hello.snapshot.runtime.clone());
                slot.models = hello.snapshot.models.clone();
                slot.capability_slots = hello.snapshot.capability_slots.clone();
                slot.capacity_version = slot.capacity_version.wrapping_add(1);
                slot.available_capabilities = hello.snapshot.available_capabilities.clone();
                slot.telemetry = None;
                slot.last_heartbeat_seq = None;
                slot.last_capacity_seq = None;
                slot.last_inventory_seq = None;
                slot.connected_at_ms = Some(now_ms);
                slot.grace_expires_at_ms = None;
                slot.last_seen_at_ms = Some(now_ms);

                let mut active_ids: Vec<TaskId> = slot.in_flight_tasks.keys().cloned().collect();
                active_ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));

                let hello_sample = WorkerTelemetrySample::from_hello(
                    now_ms,
                    &hello.snapshot.hardware,
                    &hello.snapshot.capability_slots,
                    active_ids.len(),
                );
                let hello_flush_bucket = slot.record_telemetry_sample(hello_sample);

                Some((
                    old_conn,
                    old_lease,
                    if !same_runtime {
                        active_prev_runtime
                    } else {
                        None
                    },
                    (stale_waiters, missing_tasks),
                    reconcile,
                    post_hello_messages,
                    active_ids,
                    hello_flush_bucket,
                ))
            };
            let Some((
                old_conn,
                old_lease,
                old_grace_runtime,
                stale_waiters,
                mut reconcile,
                post_hello_messages,
                active_task_ids_snapshot,
                hello_flush_bucket,
            )) = publish()
            else {
                lease.release().await;
                drop(pause);
                drop(_adm_guard);
                send_shutdown_going_away(&mut *sink).await;
                return Ok(());
            };
            drop(pause);
            _published = PublishedConnection {
                registry: self,
                worker_id: &worker_id,
                conn_id,
            };

            if let Some(bucket) = hello_flush_bucket {
                self.persist_telemetry_bucket(bucket).await;
            }

            // Outside lock: terminate superseded link, fail stale tasks, notify extension handlers.
            if let Some(old) = old_conn {
                let _ = old.close_signal_tx.send(Some((
                    1000,
                    "superseded by newer connection for same worker_id".to_owned(),
                )));
            }
            let old_epoch = old_lease.epoch();
            old_lease.release().await;
            let (stale_waiters_opt, missing_tasks) = stale_waiters;
            if let Some(stale) = stale_waiters_opt {
                let crash_err = TaskError::new(
                    TaskErrorCode::EngineCrashed,
                    "worker reconnected with new runtime_id before task completed",
                );
                stale.fail_all(&crash_err, &crash_err);
            }
            for (_, entry) in missing_tasks {
                let _ = entry.finished_tx.send(TaskOutcome::Failed {
                    error: TaskError::new(
                        TaskErrorCode::EngineCrashed,
                        "task absent from worker reconnect snapshot",
                    ),
                });
            }

            let ext_registry = self.seams.extension_registry.read().clone();
            if let Some(prev_rt) = old_grace_runtime
                && let Err(error) = ext_registry
                    .on_worker_disconnected(&worker_id, Some(&prev_rt), old_epoch)
                    .await
            {
                tracing::warn!(worker_id = %worker_id, error = ?error, "extension disconnect hook failed on runtime change");
            }

            if !ext_registry.is_empty() || !hello.active_ext_sessions.is_empty() {
                let ext_ctx = crate::seams::WorkerExtensionContext {
                    worker_id: worker_id.clone(),
                    runtime_id: hello.runtime_id.clone(),
                };
                match ext_registry
                    .reconcile_sessions(&ext_ctx, &hello.active_ext_sessions)
                    .await
                {
                    Ok(decision) => {
                        reconcile.retain_ext_sessions = decision.retain_session_ids;
                        reconcile.terminate_ext_sessions = decision.terminate_session_ids;
                    }
                    Err(error) => {
                        tracing::warn!(worker_id = %worker_id, error = ?error, "extension session reconciliation failed; terminating reported sessions");
                        reconcile.terminate_ext_sessions = hello
                            .active_ext_sessions
                            .iter()
                            .map(|s| s.session_id.clone())
                            .collect();
                    }
                }
            }

            // Persist snapshots & worker_models before completing handshake ack.
            if let Err(error) = self
                .storage
                .workers()
                .update_worker_snapshots(
                    &worker_id,
                    Some(&hello.snapshot.hardware),
                    Some(&hello.snapshot.runtime),
                    Some(now_ms),
                )
                .await
            {
                tracing::warn!(worker_id = %worker_id, error = ?error, "failed to persist worker snapshots on hello");
            }
            let reported = to_reported_models(&hello.snapshot.models, now_ms);
            if let Err(error) = self
                .storage
                .workers()
                .sync_worker_models(&worker_id, &reported, now_ms)
                .await
            {
                tracing::warn!(worker_id = %worker_id, error = ?error, "failed to sync worker models on hello");
            }

            let ack = PlatformToWorkerMessage::HelloAck(Box::new(HelloAck::Accepted {
                negotiated_minor: negotiated.negotiated_minor,
                enabled_features: negotiated.enabled_features,
                instance_id: InstanceId::new(self.instance_id.as_ref()),
                platform_process_id: self.platform_process_id.clone(),
                entitlement: Box::new(entitlement),
                reconcile: Box::new(reconcile),
            }));
            let ack_text = encode_platform_message(&ack)?;

            (
                ack_text,
                post_hello_messages,
                fresh_worker.admin_state,
                hello.runtime_id.clone(),
                hello.snapshot.models,
                hello.snapshot.capability_slots,
                hello.snapshot.available_capabilities,
                active_task_ids_snapshot,
                now_ms,
            )
        };

        let (
            ack_text,
            post_hello_messages,
            admin_state,
            runtime_id,
            models,
            capability_slots,
            available_capabilities,
            active_task_ids_snapshot,
            now_ms,
        ) = admitted;

        // Release `admission_lock` before performing WebSocket network I/O.
        if let Err(error) = sink.send(ControlFrame::Text(ack_text)).await {
            tracing::debug!(worker_id = %worker_id, error = ?error, "failed to write hello_ack");
            self.handle_connection_exit(&worker_id, conn_id, false)
                .await;
            return Ok(());
        }
        {
            let mut state = self.state.write();
            let Some(slot) = state.workers.get_mut(&worker_id) else {
                return Ok(());
            };
            if slot.active_conn.as_ref().map(|c| c.conn_id) != Some(conn_id) {
                return Ok(());
            }
            if let Some(reservation) = &mut slot.lease.0 {
                reservation.acknowledged = true;
            }
        }

        for post_msg in post_hello_messages {
            if let Ok(text) = encode_platform_message(&post_msg)
                && sink.send(ControlFrame::Text(text)).await.is_err()
            {
                self.handle_connection_exit(&worker_id, conn_id, true).await;
                return Ok(());
            }
        }

        {
            let state = self.state.read();
            if state.closing
                || self.shutdown.is_cancelled()
                || state
                    .workers
                    .get(&worker_id)
                    .and_then(|s| s.active_conn.as_ref())
                    .map(|c| c.conn_id)
                    != Some(conn_id)
            {
                return Ok(());
            }
            self.emit_event(WorkerEvent::WorkerState {
                worker_id: worker_id.clone(),
                connection_state: WorkerRuntimeConnectionState::Online,
                admin_state: Some(admin_state),
                runtime_id: Some(runtime_id.clone()),
                timestamp_ms: now_ms,
            });
            self.emit_event(WorkerEvent::WorkerModelsChanged {
                worker_id: worker_id.clone(),
                models,
                timestamp_ms: now_ms,
            });
            self.emit_capacity_change(
                &worker_id,
                WorkerRuntimeConnectionState::Online,
                capability_slots,
                available_capabilities,
                now_ms,
            );
            self.emit_event(WorkerEvent::WorkerTasksChanged {
                worker_id: worker_id.clone(),
                active_task_ids: active_task_ids_snapshot,
                timestamp_ms: now_ms,
            });
        }

        // Step 3: Steady-state reader + writer loop with heartbeat and close-signal handling.
        let internal_outbound_tx = close_signal_tx_clone_for_loop(&self.state, &worker_id, conn_id);
        let writer_shutdown = self.shutdown.clone();

        let mut writer_handle = tokio::spawn(async move {
            loop {
                if writer_shutdown.is_cancelled() {
                    send_shutdown_going_away(&mut *sink).await;
                    return LoopExitReason::GracefulPlatformClose;
                }
                tokio::select! {
                    biased;
                    _ = writer_shutdown.cancelled() => {
                        send_shutdown_going_away(&mut *sink).await;
                        return LoopExitReason::GracefulPlatformClose;
                    }
                    (code, reason) = recv_close_signal(&mut close_signal_rx) => {
                        let _ = tokio::time::timeout(
                            Duration::from_millis(200),
                            sink.close(Some(ControlCloseFrame {
                                code,
                                reason: truncate_close_reason(&reason),
                            })),
                        ).await;
                        return LoopExitReason::CloseSignaled;
                    }
                    cmd = outbound_rx.recv() => {
                        match cmd {
                            Some(OutboundCommand::Frame(text)) => {
                                tokio::select! {
                                    biased;
                                    _ = writer_shutdown.cancelled() => {
                                        send_shutdown_going_away(&mut *sink).await;
                                        return LoopExitReason::GracefulPlatformClose;
                                    }
                                    (code, reason) = recv_close_signal(&mut close_signal_rx) => {
                                        let _ = tokio::time::timeout(
                                            Duration::from_millis(200),
                                            sink.close(Some(ControlCloseFrame {
                                                code,
                                                reason: truncate_close_reason(&reason),
                                            })),
                                        ).await;
                                        return LoopExitReason::CloseSignaled;
                                    }
                                    res = sink.send(ControlFrame::Text(text)) => {
                                        if res.is_err() {
                                            return LoopExitReason::IoError;
                                        }
                                    }
                                }
                            }
                            Some(OutboundCommand::Ping(payload)) => {
                                tokio::select! {
                                    biased;
                                    _ = writer_shutdown.cancelled() => {
                                        send_shutdown_going_away(&mut *sink).await;
                                        return LoopExitReason::GracefulPlatformClose;
                                    }
                                    (code, reason) = recv_close_signal(&mut close_signal_rx) => {
                                        let _ = tokio::time::timeout(
                                            Duration::from_millis(200),
                                            sink.close(Some(ControlCloseFrame {
                                                code,
                                                reason: truncate_close_reason(&reason),
                                            })),
                                        ).await;
                                        return LoopExitReason::CloseSignaled;
                                    }
                                    res = sink.send(ControlFrame::Ping(payload)) => {
                                        if res.is_err() {
                                            return LoopExitReason::IoError;
                                        }
                                    }
                                }
                            }
                            Some(OutboundCommand::Pong(payload)) => {
                                tokio::select! {
                                    biased;
                                    _ = writer_shutdown.cancelled() => {
                                        send_shutdown_going_away(&mut *sink).await;
                                        return LoopExitReason::GracefulPlatformClose;
                                    }
                                    (code, reason) = recv_close_signal(&mut close_signal_rx) => {
                                        let _ = tokio::time::timeout(
                                            Duration::from_millis(200),
                                            sink.close(Some(ControlCloseFrame {
                                                code,
                                                reason: truncate_close_reason(&reason),
                                            })),
                                        ).await;
                                        return LoopExitReason::CloseSignaled;
                                    }
                                    res = sink.send(ControlFrame::Pong(payload)) => {
                                        if res.is_err() {
                                            return LoopExitReason::IoError;
                                        }
                                    }
                                }
                            }
                            Some(OutboundCommand::SendAndClose { text, close, done }) => {
                                let _ = tokio::time::timeout(Duration::from_millis(500), async {
                                    let _ = sink.send(ControlFrame::Text(text)).await;
                                    let _ = sink.close(Some(close)).await;
                                }).await;
                                let _ = done.send(());
                                return LoopExitReason::GracefulPlatformClose;
                            }
                            None => return LoopExitReason::IoError,
                        }
                    }
                }
            }
        });

        let mut heartbeat_seq: u64 = 0;
        let hb_interval = self
            .config
            .heartbeat_interval
            .max(Duration::from_millis(10));
        let hb_timeout = self.config.heartbeat_timeout.max(Duration::from_millis(20));
        let mut hb_tick =
            tokio::time::interval_at(tokio::time::Instant::now() + hb_interval, hb_interval);
        hb_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_inbound = tokio::time::Instant::now();
        let inactivity_sleep = tokio::time::sleep(hb_timeout);
        tokio::pin!(inactivity_sleep);

        let mut writer_finished = false;
        let reader_exit: LoopExitReason = loop {
            inactivity_sleep.as_mut().reset(last_inbound + hb_timeout);

            tokio::select! {
                biased;
                res = &mut writer_handle => {
                    writer_finished = true;
                    break res.unwrap_or(LoopExitReason::IoError);
                }
                _ = &mut inactivity_sleep => {
                    break LoopExitReason::HeartbeatTimeout;
                }
                _ = hb_tick.tick() => {
                    heartbeat_seq = heartbeat_seq.saturating_add(1);
                    if let Some(tx) = &internal_outbound_tx {
                        let hb = PlatformToWorkerMessage::Heartbeat(Heartbeat {
                            seq: heartbeat_seq,
                            telemetry: None,
                        });
                        if let Ok(encoded) = encode_platform_message(&hb)
                            && (tx.try_send(OutboundCommand::Ping(Bytes::new())).is_err()
                                || tx.try_send(OutboundCommand::Frame(encoded)).is_err())
                        {
                            break LoopExitReason::ProtocolViolation {
                                code: 1008,
                                reason: "outbound control queue overflow during heartbeat"
                                    .to_owned(),
                            };
                        }
                    }
                }
                frame_res = source.recv() => {
                    match frame_res {
                        Ok(Some(frame)) => {
                            last_inbound = tokio::time::Instant::now();
                            match frame {
                                ControlFrame::Ping(payload) => {
                                    if let Some(tx) = &internal_outbound_tx {
                                        let _ = tx.try_send(OutboundCommand::Pong(payload));
                                    }
                                }
                                ControlFrame::Pong(_) => {}
                                ControlFrame::Binary(_) => {
                                    break LoopExitReason::ProtocolViolation {
                                        code: 1003,
                                        reason: "binary frames unsupported on control plane".to_owned(),
                                    };
                                }
                                ControlFrame::Close(_) => {
                                    break LoopExitReason::ClientClosed;
                                }
                                ControlFrame::Text(text) => {
                                    match decode_worker_message(&text) {
                                        Ok(parsed) => {
                                            if let Err(viol) = self.handle_inbound_message(&worker_id, &runtime_id, parsed).await {
                                                break viol;
                                            }
                                        }
                                        Err(stravia_worker_contract::ControlFrameError::FrameTooLarge { .. }) => {
                                            break LoopExitReason::ProtocolViolation {
                                                code: 1009,
                                                reason: "control frame exceeds 8 MiB limit".to_owned(),
                                            };
                                        }
                                        Err(err) => {
                                            break LoopExitReason::ProtocolViolation {
                                                code: 1002,
                                                reason: format!("invalid worker control frame: {err}"),
                                            };
                                        }
                                    }
                                }
                            }
                        }
                        Ok(None) => break LoopExitReason::ClientClosed,
                        Err(ControlTransportError::MessageTooBig) => {
                            break LoopExitReason::ProtocolViolation {
                                code: 1009,
                                reason: "control frame exceeds 8 MiB limit".to_owned(),
                            };
                        }
                        Err(ControlTransportError::Io(_)) => {
                            break LoopExitReason::IoError;
                        }
                    }
                }
            }
        };

        if !writer_finished {
            match reader_exit {
                LoopExitReason::ProtocolViolation { code, reason } => {
                    if let Some(close_tx) =
                        close_signal_sender_for_loop(&self.state, &worker_id, conn_id)
                    {
                        let _ = close_tx.send(Some((code, reason)));
                    }
                    if tokio::time::timeout(Duration::from_millis(300), &mut writer_handle)
                        .await
                        .is_err()
                    {
                        writer_handle.abort();
                        let _ = writer_handle.await;
                    }
                }
                LoopExitReason::HeartbeatTimeout => {
                    if let Some(close_tx) =
                        close_signal_sender_for_loop(&self.state, &worker_id, conn_id)
                    {
                        let _ =
                            close_tx.send(Some((1001, "heartbeat inactivity timeout".to_owned())));
                    }
                    if tokio::time::timeout(Duration::from_millis(300), &mut writer_handle)
                        .await
                        .is_err()
                    {
                        writer_handle.abort();
                        let _ = writer_handle.await;
                    }
                }
                LoopExitReason::ClientClosed => {
                    if let Some(close_tx) =
                        close_signal_sender_for_loop(&self.state, &worker_id, conn_id)
                    {
                        let _ = close_tx.send(Some((1000, "peer closed".to_owned())));
                    }
                    if tokio::time::timeout(Duration::from_millis(300), &mut writer_handle)
                        .await
                        .is_err()
                    {
                        writer_handle.abort();
                        let _ = writer_handle.await;
                    }
                }
                LoopExitReason::IoError => {
                    writer_handle.abort();
                    let _ = writer_handle.await;
                }
                LoopExitReason::CloseSignaled | LoopExitReason::GracefulPlatformClose => {
                    if tokio::time::timeout(Duration::from_millis(300), &mut writer_handle)
                        .await
                        .is_err()
                    {
                        writer_handle.abort();
                        let _ = writer_handle.await;
                    }
                }
            }
        }

        self.handle_connection_exit(&worker_id, conn_id, true).await;
        Ok(())
    }

    async fn worker_runtime_state(&self, worker_id: &str) -> Option<WorkerRuntimeSnapshot> {
        self.state
            .read()
            .workers
            .get(worker_id)
            .map(WorkerSlotState::to_snapshot)
    }

    async fn list_runtime_states(&self) -> Vec<WorkerRuntimeSnapshot> {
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

    async fn online_worker_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .state
            .read()
            .workers
            .values()
            .filter(|s| s.connection_state.is_online())
            .map(|s| s.worker_id.clone())
            .collect();
        ids.sort();
        ids
    }

    async fn active_task_ids(&self, worker_id: &str) -> Vec<TaskId> {
        let mut ids = self
            .state
            .read()
            .workers
            .get(worker_id)
            .map(|s| s.in_flight_tasks.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        ids
    }

    fn subscribe_events(&self) -> broadcast::Receiver<WorkerEvent> {
        self.event_tx.subscribe()
    }

    fn subscribe_capacity_changes(&self) -> broadcast::Receiver<WorkerCapacityChanged> {
        self.capacity_tx.subscribe()
    }

    fn notify_worker_state_updated(&self, worker: &WorkerRecord) {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let event = {
            let mut guard = self.state.write();
            if let Some(slot) = guard.workers.get_mut(&worker.id) {
                slot.admin_state = worker.admin_state;
                Some(WorkerEvent::WorkerState {
                    worker_id: worker.id.clone(),
                    connection_state: slot.connection_state,
                    admin_state: Some(worker.admin_state),
                    runtime_id: slot.last_runtime_id.clone(),
                    timestamp_ms: now_ms,
                })
            } else {
                Some(WorkerEvent::WorkerState {
                    worker_id: worker.id.clone(),
                    connection_state: WorkerRuntimeConnectionState::Offline,
                    admin_state: Some(worker.admin_state),
                    runtime_id: None,
                    timestamp_ms: now_ms,
                })
            }
        };
        if let Some(ev) = event {
            self.emit_event(ev);
        }
    }

    async fn submit_task(
        &self,
        worker_id: &str,
        submit: TaskSubmit,
    ) -> Result<WorkerTaskHandle, WorkerDispatchError> {
        let task_id = submit.task_id.clone();
        let engine_id = submit.engine_id.clone();
        let is_text = matches!(
            submit.payload,
            TaskPayload::Embedding(_) | TaskPayload::Rerank(_)
        );
        let msg = PlatformToWorkerMessage::TaskSubmit(Box::new(submit));
        let encoded = encode_platform_message(&msg).map_err(|err| match err {
            stravia_worker_contract::ControlFrameError::FrameTooLarge {
                actual_bytes,
                max_bytes,
            } => WorkerDispatchError::FrameTooLarge {
                actual_bytes,
                max_bytes,
            },
            other => WorkerDispatchError::Internal(other.to_string()),
        })?;

        let (progress_tx, progress_rx) = mpsc::channel(TASK_PROGRESS_CHANNEL_CAPACITY);
        let (finished_tx, finished_rx) = oneshot::channel();

        let (runtime_id, active_task_ids) = {
            let mut guard = self.state.write();
            let Some(slot) = guard.workers.get_mut(worker_id) else {
                return Err(WorkerDispatchError::WorkerOffline {
                    worker_id: worker_id.to_owned(),
                });
            };
            if slot.admin_state == WorkerAdminState::Draining {
                return Err(WorkerDispatchError::WorkerDraining {
                    worker_id: worker_id.to_owned(),
                });
            }
            if slot.admin_state != WorkerAdminState::Active {
                return Err(WorkerDispatchError::WorkerNotActive {
                    worker_id: worker_id.to_owned(),
                    admin_state: slot.admin_state,
                });
            }
            match slot.connection_state {
                WorkerRuntimeConnectionState::Offline => {
                    return Err(WorkerDispatchError::WorkerOffline {
                        worker_id: worker_id.to_owned(),
                    });
                }
                WorkerRuntimeConnectionState::ReconnectingGrace => {
                    return Err(WorkerDispatchError::WorkerInReconnectGrace {
                        worker_id: worker_id.to_owned(),
                    });
                }
                WorkerRuntimeConnectionState::Online => {}
            }
            let Some(conn) = slot.active_conn.as_ref() else {
                return Err(WorkerDispatchError::WorkerOffline {
                    worker_id: worker_id.to_owned(),
                });
            };
            // 选路后可能恰逢旧版节点重连；必须在与实际派发连接相同的锁内复核协商。
            if is_text {
                slot.require_text_retrieval(TaskErrorCode::ModelUnavailable)?;
            }
            if slot.in_flight_tasks.contains_key(&task_id) {
                return Err(WorkerDispatchError::InvalidInput(format!(
                    "duplicate active task_id {}",
                    task_id
                )));
            }
            // 派发和登记在同一锁内完成，防止接管冻结后仍向旧队列写任务。
            slot.enqueue(encoded, false)?;
            slot.in_flight_tasks.insert(
                task_id.clone(),
                InFlightTaskEntry {
                    engine_id,
                    cancel_requested: false,
                    progress_tx,
                    finished_tx,
                },
            );
            let mut active: Vec<TaskId> = slot.in_flight_tasks.keys().cloned().collect();
            active.sort_by(|a, b| a.as_str().cmp(b.as_str()));
            (conn.runtime_id.clone(), active)
        };
        self.emit_event(WorkerEvent::WorkerTasksChanged {
            worker_id: worker_id.to_owned(),
            active_task_ids,
            timestamp_ms: chrono::Utc::now().timestamp_millis(),
        });
        Ok(WorkerTaskHandle {
            task_id,
            worker_id: worker_id.to_owned(),
            runtime_id,
            progress: progress_rx,
            finished: finished_rx,
        })
    }

    async fn cancel_task(
        &self,
        worker_id: &str,
        task_id: &TaskId,
        reason: TaskCancelReason,
    ) -> Result<(), WorkerDispatchError> {
        // 即使取消帧在断连期间无法送达，同一运行实例重连时也不能再保留任务。
        {
            let mut state = self.state.write();
            if let Some(slot) = state.workers.get_mut(worker_id)
                && let Some(entry) = slot.in_flight_tasks.get_mut(task_id)
            {
                entry.cancel_requested = true;
                if slot.connection_state == WorkerRuntimeConnectionState::ReconnectingGrace {
                    return Ok(());
                }
            }
        }
        self.send_to_online_worker(
            worker_id,
            &PlatformToWorkerMessage::TaskCancel(TaskCancel {
                task_id: task_id.clone(),
                reason,
            }),
        )
    }

    async fn open_stream(
        &self,
        worker_id: &str,
        open: OpenStream,
        timeout: Duration,
    ) -> Result<(), WorkerDispatchError> {
        let stream_id = open.stream_id.clone();
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.state.write();
            let Some(slot) = guard.workers.get_mut(worker_id) else {
                return Err(WorkerDispatchError::WorkerOffline {
                    worker_id: worker_id.to_owned(),
                });
            };
            if slot.connection_state != WorkerRuntimeConnectionState::Online {
                return Err(err_for_state(worker_id, slot.connection_state));
            }
            if slot.pending_stream_opens.contains_key(&stream_id) {
                return Err(WorkerDispatchError::InvalidInput(format!(
                    "duplicate stream_id {stream_id}"
                )));
            }
            slot.pending_stream_opens.insert(stream_id.clone(), tx);
        }

        if let Err(err) =
            self.send_to_online_worker(worker_id, &PlatformToWorkerMessage::OpenStream(open))
        {
            self.state
                .write()
                .workers
                .get_mut(worker_id)
                .and_then(|s| s.pending_stream_opens.remove(&stream_id));
            return Err(err);
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(task_err))) => Err(WorkerDispatchError::Rejected(task_err)),
            Ok(Err(_)) => Err(WorkerDispatchError::Disconnected {
                worker_id: worker_id.to_owned(),
            }),
            Err(_) => {
                self.state
                    .write()
                    .workers
                    .get_mut(worker_id)
                    .and_then(|s| s.pending_stream_opens.remove(&stream_id));
                Err(WorkerDispatchError::Timeout {
                    worker_id: worker_id.to_owned(),
                })
            }
        }
    }

    async fn component_preflight(
        &self,
        worker_id: &str,
        req: ComponentPreflight,
        timeout: Duration,
    ) -> Result<ComponentPreflightResult, WorkerDispatchError> {
        let req_id = req.request_id.clone();
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.state.write();
            let Some(slot) = guard.workers.get_mut(worker_id) else {
                return Err(WorkerDispatchError::WorkerOffline {
                    worker_id: worker_id.to_owned(),
                });
            };
            if slot.connection_state != WorkerRuntimeConnectionState::Online {
                return Err(err_for_state(worker_id, slot.connection_state));
            }
            slot.pending_component_preflights.insert(req_id.clone(), tx);
        }
        if let Err(err) =
            self.send_to_online_worker(worker_id, &PlatformToWorkerMessage::ComponentPreflight(req))
        {
            self.state
                .write()
                .workers
                .get_mut(worker_id)
                .and_then(|s| s.pending_component_preflights.remove(&req_id));
            return Err(err);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => Ok(res),
            Ok(Err(_)) => Err(WorkerDispatchError::Disconnected {
                worker_id: worker_id.to_owned(),
            }),
            Err(_) => {
                self.state
                    .write()
                    .workers
                    .get_mut(worker_id)
                    .and_then(|s| s.pending_component_preflights.remove(&req_id));
                Err(WorkerDispatchError::Timeout {
                    worker_id: worker_id.to_owned(),
                })
            }
        }
    }

    async fn component_install(
        &self,
        worker_id: &str,
        install: ComponentInstall,
    ) -> Result<WorkerComponentJobHandle, WorkerDispatchError> {
        let job_id = install.job_id.clone();
        let component_id = install.component_id.clone();
        self.dispatch_component_job(
            worker_id,
            job_id,
            component_id,
            &PlatformToWorkerMessage::ComponentInstall(Box::new(install)),
        )
    }

    async fn component_uninstall(
        &self,
        worker_id: &str,
        uninstall: ComponentUninstall,
    ) -> Result<WorkerComponentJobHandle, WorkerDispatchError> {
        let job_id = uninstall.job_id.clone();
        let component_id = uninstall.component_id.clone();
        self.dispatch_component_job(
            worker_id,
            job_id,
            component_id,
            &PlatformToWorkerMessage::ComponentUninstall(uninstall),
        )
    }

    async fn hub_resolve(
        &self,
        worker_id: &str,
        req: HubResolveRequest,
    ) -> Result<HubResolveResponse, WorkerDispatchError> {
        let req_id = req.request_id.clone();
        let timeout = Duration::from_millis(req.timeout_ms.max(1));
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.state.write();
            let Some(slot) = guard.workers.get_mut(worker_id) else {
                return Err(WorkerDispatchError::WorkerOffline {
                    worker_id: worker_id.to_owned(),
                });
            };
            if slot.connection_state != WorkerRuntimeConnectionState::Online {
                return Err(err_for_state(worker_id, slot.connection_state));
            }
            slot.pending_hub_resolves.insert(req_id.clone(), tx);
        }
        if let Err(err) = self.send_to_online_worker(
            worker_id,
            &PlatformToWorkerMessage::HubResolveRequest(Box::new(req)),
        ) {
            self.state
                .write()
                .workers
                .get_mut(worker_id)
                .and_then(|s| s.pending_hub_resolves.remove(&req_id));
            return Err(err);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => Ok(res),
            Ok(Err(_)) => Err(WorkerDispatchError::Disconnected {
                worker_id: worker_id.to_owned(),
            }),
            Err(_) => {
                self.state
                    .write()
                    .workers
                    .get_mut(worker_id)
                    .and_then(|s| s.pending_hub_resolves.remove(&req_id));
                Err(WorkerDispatchError::Timeout {
                    worker_id: worker_id.to_owned(),
                })
            }
        }
    }

    async fn start_model_download(
        &self,
        worker_id: &str,
        start: ModelDownloadStart,
    ) -> Result<(), WorkerDispatchError> {
        let job_id = start.job_id.clone();
        let text = start.engine_id.as_str() == stravia_worker_contract::ENGINE_ID_LLAMA_CPP;
        let encoded = encode_dispatch(&PlatformToWorkerMessage::ModelDownloadStart(Box::new(
            start,
        )))?;
        let mut state = self.state.write();
        let slot =
            state
                .workers
                .get_mut(worker_id)
                .ok_or_else(|| WorkerDispatchError::WorkerOffline {
                    worker_id: worker_id.to_owned(),
                })?;
        slot.enqueue(encoded, text)?;
        slot.active_download_jobs.insert(job_id);
        Ok(())
    }

    async fn pause_model_download(
        &self,
        worker_id: &str,
        job_id: &JobId,
    ) -> Result<(), WorkerDispatchError> {
        self.send_to_online_worker(
            worker_id,
            &PlatformToWorkerMessage::ModelDownloadPause(ModelDownloadPause {
                job_id: job_id.clone(),
            }),
        )
    }

    async fn resume_model_download(
        &self,
        worker_id: &str,
        job_id: &JobId,
    ) -> Result<(), WorkerDispatchError> {
        let job = self
            .storage
            .workers()
            .get_download_job(job_id.as_str())
            .await
            .map_err(|err| WorkerDispatchError::Internal(err.to_string()))?
            .filter(|job| job.worker_id == worker_id)
            .ok_or_else(|| WorkerDispatchError::InvalidInput("unknown download job".to_owned()))?;
        self.enqueue_message(
            worker_id,
            &PlatformToWorkerMessage::ModelDownloadResume(
                stravia_worker_contract::ModelDownloadResume {
                    job_id: job_id.clone(),
                },
            ),
            job.engine_id == stravia_worker_contract::ENGINE_ID_LLAMA_CPP,
        )
    }

    async fn cancel_model_download(
        &self,
        worker_id: &str,
        job_id: &JobId,
        cleanup_staging: bool,
    ) -> Result<(), WorkerDispatchError> {
        self.send_to_online_worker(
            worker_id,
            &PlatformToWorkerMessage::ModelDownloadCancel(
                stravia_worker_contract::ModelDownloadCancel {
                    job_id: job_id.clone(),
                    cleanup_staging,
                },
            ),
        )
    }

    async fn delete_model(
        &self,
        worker_id: &str,
        req: ModelDeleteRequest,
        timeout: Duration,
    ) -> Result<ModelDeleteResponse, WorkerDispatchError> {
        let req_id = req.request_id.clone();
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.state.write();
            let Some(slot) = guard.workers.get_mut(worker_id) else {
                return Err(WorkerDispatchError::WorkerOffline {
                    worker_id: worker_id.to_owned(),
                });
            };
            if slot.connection_state != WorkerRuntimeConnectionState::Online {
                return Err(err_for_state(worker_id, slot.connection_state));
            }
            slot.pending_model_deletes.insert(req_id.clone(), tx);
        }
        if let Err(err) =
            self.send_to_online_worker(worker_id, &PlatformToWorkerMessage::ModelDeleteRequest(req))
        {
            self.state
                .write()
                .workers
                .get_mut(worker_id)
                .and_then(|s| s.pending_model_deletes.remove(&req_id));
            return Err(err);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => Ok(res),
            Ok(Err(_)) => Err(WorkerDispatchError::Disconnected {
                worker_id: worker_id.to_owned(),
            }),
            Err(_) => {
                self.state
                    .write()
                    .workers
                    .get_mut(worker_id)
                    .and_then(|s| s.pending_model_deletes.remove(&req_id));
                Err(WorkerDispatchError::Timeout {
                    worker_id: worker_id.to_owned(),
                })
            }
        }
    }

    async fn probe_local_models(
        &self,
        worker_id: &str,
        req: ModelProbeLocalRequest,
        timeout: Duration,
    ) -> Result<ModelProbeLocalResponse, WorkerDispatchError> {
        let req_id = req.request_id.clone();
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.state.write();
            let Some(slot) = guard.workers.get_mut(worker_id) else {
                return Err(WorkerDispatchError::WorkerOffline {
                    worker_id: worker_id.to_owned(),
                });
            };
            if slot.connection_state != WorkerRuntimeConnectionState::Online {
                return Err(err_for_state(worker_id, slot.connection_state));
            }
            slot.pending_model_probes.insert(req_id.clone(), tx);
        }
        if let Err(err) = self.send_to_online_worker(
            worker_id,
            &PlatformToWorkerMessage::ModelProbeLocalRequest(req),
        ) {
            self.state
                .write()
                .workers
                .get_mut(worker_id)
                .and_then(|s| s.pending_model_probes.remove(&req_id));
            return Err(err);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => Ok(res),
            Ok(Err(_)) => Err(WorkerDispatchError::Disconnected {
                worker_id: worker_id.to_owned(),
            }),
            Err(_) => {
                self.state
                    .write()
                    .workers
                    .get_mut(worker_id)
                    .and_then(|s| s.pending_model_probes.remove(&req_id));
                Err(WorkerDispatchError::Timeout {
                    worker_id: worker_id.to_owned(),
                })
            }
        }
    }

    async fn import_local_models(
        &self,
        worker_id: &str,
        req: ModelImportLocalRequest,
        timeout: Duration,
    ) -> Result<ModelImportLocalResponse, WorkerDispatchError> {
        let req_id = req.request_id.clone();
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.state.write();
            let Some(slot) = guard.workers.get_mut(worker_id) else {
                return Err(WorkerDispatchError::WorkerOffline {
                    worker_id: worker_id.to_owned(),
                });
            };
            if slot.connection_state != WorkerRuntimeConnectionState::Online {
                return Err(err_for_state(worker_id, slot.connection_state));
            }
            slot.pending_model_imports.insert(req_id.clone(), tx);
        }
        if let Err(err) = self.send_to_online_worker(
            worker_id,
            &PlatformToWorkerMessage::ModelImportLocalRequest(req),
        ) {
            self.state
                .write()
                .workers
                .get_mut(worker_id)
                .and_then(|s| s.pending_model_imports.remove(&req_id));
            return Err(err);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => Ok(res),
            Ok(Err(_)) => Err(WorkerDispatchError::Disconnected {
                worker_id: worker_id.to_owned(),
            }),
            Err(_) => {
                self.state
                    .write()
                    .workers
                    .get_mut(worker_id)
                    .and_then(|s| s.pending_model_imports.remove(&req_id));
                Err(WorkerDispatchError::Timeout {
                    worker_id: worker_id.to_owned(),
                })
            }
        }
    }

    async fn storage_gc(
        &self,
        worker_id: &str,
        req: StorageGcRequest,
        timeout: Duration,
    ) -> Result<StorageGcResponse, WorkerDispatchError> {
        let req_id = req.request_id.clone();
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.state.write();
            let Some(slot) = guard.workers.get_mut(worker_id) else {
                return Err(WorkerDispatchError::WorkerOffline {
                    worker_id: worker_id.to_owned(),
                });
            };
            if slot.connection_state != WorkerRuntimeConnectionState::Online {
                return Err(err_for_state(worker_id, slot.connection_state));
            }
            slot.pending_storage_gcs.insert(req_id.clone(), tx);
        }
        if let Err(err) =
            self.send_to_online_worker(worker_id, &PlatformToWorkerMessage::StorageGcRequest(req))
        {
            self.state
                .write()
                .workers
                .get_mut(worker_id)
                .and_then(|s| s.pending_storage_gcs.remove(&req_id));
            return Err(err);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => Ok(res),
            Ok(Err(_)) => Err(WorkerDispatchError::Disconnected {
                worker_id: worker_id.to_owned(),
            }),
            Err(_) => {
                self.state
                    .write()
                    .workers
                    .get_mut(worker_id)
                    .and_then(|s| s.pending_storage_gcs.remove(&req_id));
                Err(WorkerDispatchError::Timeout {
                    worker_id: worker_id.to_owned(),
                })
            }
        }
    }

    async fn ext_request(
        &self,
        worker_id: &str,
        req: ExtRequest,
    ) -> Result<ExtResponse, WorkerDispatchError> {
        let key = (req.request_id.clone(), req.namespace.clone());
        let timeout = Duration::from_millis(req.timeout_ms.max(1));
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.state.write();
            let Some(slot) = guard.workers.get_mut(worker_id) else {
                return Err(WorkerDispatchError::WorkerOffline {
                    worker_id: worker_id.to_owned(),
                });
            };
            if matches!(
                slot.admin_state,
                WorkerAdminState::Disabled | WorkerAdminState::Revoked
            ) {
                return Err(WorkerDispatchError::WorkerNotActive {
                    worker_id: worker_id.to_owned(),
                    admin_state: slot.admin_state,
                });
            }
            if slot.connection_state != WorkerRuntimeConnectionState::Online {
                return Err(err_for_state(worker_id, slot.connection_state));
            }
            if slot.pending_ext_requests.contains_key(&key) {
                return Err(WorkerDispatchError::InvalidInput(format!(
                    "duplicate ext request_id {} for namespace {}",
                    key.0, key.1
                )));
            }
            slot.pending_ext_requests.insert(key.clone(), tx);
        }
        if let Err(err) = self.send_to_online_worker(
            worker_id,
            &PlatformToWorkerMessage::ExtRequest(Box::new(req)),
        ) {
            self.state
                .write()
                .workers
                .get_mut(worker_id)
                .and_then(|s| s.pending_ext_requests.remove(&key));
            return Err(err);
        }
        // 外层 select!/超时会直接丢弃 Future，不能只在内部计时器触发时清理等待者。
        struct Pending<'a> {
            registry: &'a InMemoryWorkerConnectionRegistry,
            worker_id: &'a str,
            key: (RequestId, String),
            reason: Option<TaskCancelReason>,
        }
        impl Drop for Pending<'_> {
            fn drop(&mut self) {
                let Some(reason) = self.reason.take() else {
                    return;
                };
                let removed = self
                    .registry
                    .state
                    .write()
                    .workers
                    .get_mut(self.worker_id)
                    .and_then(|slot| slot.pending_ext_requests.remove(&self.key));
                if removed.is_some() {
                    let _ = self.registry.send_to_online_worker(
                        self.worker_id,
                        &PlatformToWorkerMessage::ExtCancel(ExtCancel {
                            request_id: self.key.0.clone(),
                            namespace: self.key.1.clone(),
                            reason,
                        }),
                    );
                }
            }
        }
        let mut pending = Pending {
            registry: self,
            worker_id,
            key,
            reason: Some(TaskCancelReason::CallerDisconnected),
        };
        match tokio::time::timeout(timeout, rx).await {
            Ok(result) => {
                pending.reason = None;
                result.map_err(|_| WorkerDispatchError::Disconnected {
                    worker_id: worker_id.to_owned(),
                })
            }
            Err(_) => {
                pending.reason = Some(TaskCancelReason::ExecutionTimeout);
                Err(WorkerDispatchError::Timeout {
                    worker_id: worker_id.to_owned(),
                })
            }
        }
    }

    async fn ext_cancel(
        &self,
        worker_id: &str,
        cancel: ExtCancel,
    ) -> Result<(), WorkerDispatchError> {
        self.send_to_online_worker(worker_id, &PlatformToWorkerMessage::ExtCancel(cancel))
    }

    async fn push_entitlement_update(
        &self,
        worker_id: &str,
    ) -> Result<EffectiveEntitlementBundle, WorkerDispatchError> {
        // 在任何异步读取之前固定连接和当前推送版本，纯内存连接同样以 conn_id 防 ABA。
        let stamp = |slot: &WorkerSlotState| {
            (
                slot.active_conn.as_ref().map(|c| c.conn_id),
                slot.lease.epoch(),
                slot.entitlement_generation,
            )
        };
        let expected =
            {
                let guard = self.state.read();
                let slot = guard.workers.get(worker_id).ok_or_else(|| {
                    WorkerDispatchError::WorkerOffline {
                        worker_id: worker_id.to_owned(),
                    }
                })?;
                if !slot.connection_state.is_online() {
                    return Err(err_for_state(worker_id, slot.connection_state));
                }
                stamp(slot)
            };
        let worker = self
            .storage
            .workers()
            .get_worker(worker_id)
            .await
            .map_err(|e| WorkerDispatchError::Internal(e.to_string()))?
            .ok_or_else(|| WorkerDispatchError::WorkerNotFound {
                worker_id: worker_id.to_owned(),
            })?;

        let generation = expected.2 + 1;

        let entitlement_provider = Arc::clone(self.seams.entitlement_provider.load().as_ref());
        let ent_ctx = WorkerEntitlementContext {
            worker: &worker,
            instance_id: &self.instance_id,
        };
        let bundle = entitlement_provider
            .build_effective_bundle(&ent_ctx, generation)
            .await
            .map_err(|e| WorkerDispatchError::Internal(e.to_string()))?;
        let encoded = encode_dispatch(&PlatformToWorkerMessage::EntitlementUpdate(Box::new(
            EntitlementUpdate {
                entitlement: bundle.clone(),
            },
        )))?;

        {
            let mut guard = self.state.write();
            let Some(slot) = guard.workers.get_mut(worker_id) else {
                return Err(WorkerDispatchError::WorkerOffline {
                    worker_id: worker_id.to_owned(),
                });
            };
            if slot.connection_state != WorkerRuntimeConnectionState::Online {
                return Err(err_for_state(worker_id, slot.connection_state));
            }
            if stamp(slot) != expected {
                return Err(WorkerDispatchError::Disconnected {
                    worker_id: worker_id.to_owned(),
                });
            }
            slot.enqueue(encoded, false)?;
            slot.admin_state = worker.admin_state;
            slot.entitlement = Some(bundle.clone());
            slot.entitlement_generation = bundle.generation;
        }
        Ok(bundle)
    }

    async fn send_drain_notice(
        &self,
        worker_id: &str,
        draining: bool,
        reason: Option<String>,
    ) -> Result<(), WorkerDispatchError> {
        let worker = self
            .storage
            .workers()
            .get_worker(worker_id)
            .await
            .map_err(WorkerDispatchError::storage)?
            .ok_or_else(|| WorkerDispatchError::WorkerNotFound {
                worker_id: worker_id.to_owned(),
            })?;

        if matches!(
            worker.admin_state,
            WorkerAdminState::Disabled | WorkerAdminState::Revoked
        ) {
            return Err(WorkerDispatchError::WorkerNotActive {
                worker_id: worker_id.to_owned(),
                admin_state: worker.admin_state,
            });
        }

        let target_state = if draining {
            WorkerAdminState::Draining
        } else if worker.admin_state == WorkerAdminState::Draining {
            WorkerAdminState::Active
        } else {
            worker.admin_state
        };

        let updated = if target_state != worker.admin_state {
            self.storage
                .workers()
                .update_worker(
                    worker_id,
                    UpdateWorker {
                        admin_state: Some(target_state),
                        ..Default::default()
                    },
                )
                .await
                .map_err(WorkerDispatchError::storage)?
                .unwrap_or(worker)
        } else {
            worker
        };

        self.notify_worker_state_updated(&updated);

        let is_online = self
            .state
            .read()
            .workers
            .get(worker_id)
            .is_some_and(|s| s.connection_state.is_online());
        if is_online {
            self.send_to_online_worker(
                worker_id,
                &PlatformToWorkerMessage::DrainNotice(DrainNotice { draining, reason }),
            )
            .map_err(|_| WorkerDispatchError::NotificationAfterCommit)?;
        }
        Ok(())
    }

    async fn disconnect_worker(
        &self,
        worker_id: &str,
        reason: Option<String>,
    ) -> Result<(), WorkerDispatchError> {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let extracted = {
            let mut guard = self.state.write();
            let Some(slot) = guard.workers.get_mut(worker_id) else {
                return Ok(());
            };
            let old_conn = slot.active_conn.take();
            let mut old_grace = slot.grace_state.take();
            if let Some(g) = &mut old_grace
                && let Some(tx) = g.cancel_tx.take()
            {
                let _ = tx.send(());
            }
            let runtime_id = old_conn
                .as_ref()
                .map(|c| c.runtime_id.clone())
                .or_else(|| old_grace.map(|g| g.runtime_id));
            slot.connection_state = WorkerRuntimeConnectionState::Offline;
            slot.disconnected_at_ms = Some(now_ms);
            slot.grace_expires_at_ms = None;
            slot.capability_slots.clear();
            slot.telemetry = None;
            let drained = slot.drain_all_execution_waiters();
            (
                old_conn,
                std::mem::take(&mut slot.lease),
                runtime_id,
                drained,
                slot.admin_state,
                slot.available_capabilities.clone(),
            )
        };

        let (old_conn, lease, runtime_id, drained, admin_state, avail) = extracted;
        if let Some(conn) = old_conn {
            let _ = conn.close_signal_tx.send(Some((
                1000,
                reason.unwrap_or_else(|| "disconnected by administrator".to_owned()),
            )));
        }
        let had_tasks = !drained.tasks.is_empty();
        let err = TaskError::new(
            TaskErrorCode::Cancelled,
            "worker disconnected by administrator",
        );
        drained.fail_all(&err, &err);

        let epoch = lease.epoch();
        let mut cleanup = lease.try_release().await;
        if runtime_id.is_some() {
            let registry = self.seams.extension_registry.read().clone();
            if let Err(error) = registry
                .on_worker_disconnected(worker_id, runtime_id.as_ref(), epoch)
                .await
            {
                tracing::warn!(worker_id = %worker_id, error = ?error, "extension disconnect hook failed");
                cleanup = Err(error);
            }
        }

        if runtime_id.is_some() || had_tasks {
            self.emit_event(WorkerEvent::WorkerState {
                worker_id: worker_id.to_owned(),
                connection_state: WorkerRuntimeConnectionState::Offline,
                admin_state: Some(admin_state),
                runtime_id,
                timestamp_ms: now_ms,
            });
            self.emit_capacity_change(
                worker_id,
                WorkerRuntimeConnectionState::Offline,
                Vec::new(),
                avail,
                now_ms,
            );
            if had_tasks {
                self.emit_event(WorkerEvent::WorkerTasksChanged {
                    worker_id: worker_id.to_owned(),
                    active_task_ids: Vec::new(),
                    timestamp_ms: now_ms,
                });
            }
        }
        cleanup
            .map_err(|_| WorkerDispatchError::Internal("worker disconnect cleanup failed".into()))
    }

    async fn rotate_worker_credential(
        &self,
        worker_id: &str,
        grace_period: Option<Duration>,
    ) -> Result<IssuedWorkerCredential, WorkerDispatchError> {
        let worker = self
            .storage
            .workers()
            .get_worker(worker_id)
            .await
            .map_err(WorkerDispatchError::storage)?
            .ok_or_else(|| WorkerDispatchError::WorkerNotFound {
                worker_id: worker_id.to_owned(),
            })?;

        if worker.deployment_mode == DeploymentMode::ManagedSidecar {
            return Err(WorkerDispatchError::InvalidInput(
                "managed_sidecar worker uses ephemeral bootstrap tokens rather than rotatable swk credentials".to_owned(),
            ));
        }
        if matches!(
            worker.admin_state,
            WorkerAdminState::Disabled | WorkerAdminState::Revoked
        ) {
            return Err(WorkerDispatchError::WorkerNotActive {
                worker_id: worker_id.to_owned(),
                admin_state: worker.admin_state,
            });
        }

        let is_online = {
            let guard = self.state.read();
            let Some(slot) = guard.workers.get(worker_id) else {
                return Err(WorkerDispatchError::WorkerOffline {
                    worker_id: worker_id.to_owned(),
                });
            };
            match slot.connection_state {
                WorkerRuntimeConnectionState::Online => true,
                WorkerRuntimeConnectionState::Offline => {
                    return Err(WorkerDispatchError::WorkerOffline {
                        worker_id: worker_id.to_owned(),
                    });
                }
                WorkerRuntimeConnectionState::ReconnectingGrace => {
                    return Err(WorkerDispatchError::WorkerInReconnectGrace {
                        worker_id: worker_id.to_owned(),
                    });
                }
            }
        };
        let _ = is_online;

        let grace = grace_period.unwrap_or(self.config.credential_rotation_grace);
        let grace_ms = i64::try_from(grace.as_millis()).unwrap_or(i64::MAX).max(1);
        let grace_secs = u64::try_from((grace_ms.saturating_add(999)) / 1000)
            .unwrap_or(u64::MAX)
            .max(1);
        let now_ms = chrono::Utc::now().timestamp_millis();

        let issued = self
            .storage
            .workers()
            .rotate_worker_credential(worker_id, grace_ms, now_ms)
            .await
            .map_err(WorkerDispatchError::storage)?;

        let msg = PlatformToWorkerMessage::CredentialRotate(CredentialRotate {
            new_key_id: issued.record.key_id.clone(),
            new_credential: issued.credential.clone(),
            grace_period_secs: grace_secs,
        });
        self.send_to_online_worker(worker_id, &msg)
            .map_err(|_| WorkerDispatchError::NotificationAfterCommit)?;
        Ok(issued)
    }

    fn request_shutdown(&self) {
        let _guard = self.state.write();
        self.shutdown.cancel();
    }

    async fn broadcast_server_going_away(&self, reconnect_after_ms: u64, reason: Option<String>) {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let frame_msg = PlatformToWorkerMessage::ServerGoingAway(ServerGoingAway {
            reconnect_after_ms,
            reason: reason.clone(),
        });
        let encoded = match encode_platform_message(&frame_msg) {
            Ok(encoded) => encoded,
            Err(error) => {
                tracing::warn!(error = ?error, "failed to encode server_going_away");
                return;
            }
        };

        struct ClosingWorker {
            worker_id: String,
            conn: Option<ActiveConnectionHandle>,
            lease: ConnectionLease,
            runtime_id: Option<RuntimeId>,
            drained: DrainedExecutionWaiters,
            admin_state: WorkerAdminState,
            avail: Vec<WorkerCapability>,
        }

        let closing: Vec<ClosingWorker> = {
            let mut guard = self.state.write();
            guard.closing = true;
            let mut list = Vec::new();
            for slot in guard.workers.values_mut() {
                let conn = slot.active_conn.take();
                let mut grace = slot.grace_state.take();
                if let Some(g) = &mut grace
                    && let Some(tx) = g.cancel_tx.take()
                {
                    let _ = tx.send(());
                }
                if conn.is_none() && grace.is_none() && slot.lease.0.is_none() {
                    continue;
                }
                let runtime_id = conn
                    .as_ref()
                    .map(|c| c.runtime_id.clone())
                    .or_else(|| grace.map(|g| g.runtime_id));
                slot.connection_state = WorkerRuntimeConnectionState::Offline;
                slot.disconnected_at_ms = Some(now_ms);
                slot.grace_expires_at_ms = None;
                slot.capability_slots.clear();
                slot.telemetry = None;
                let drained = slot.drain_all_execution_waiters();
                list.push(ClosingWorker {
                    worker_id: slot.worker_id.clone(),
                    conn,
                    lease: std::mem::take(&mut slot.lease),
                    runtime_id,
                    drained,
                    admin_state: slot.admin_state,
                    avail: slot.available_capabilities.clone(),
                });
            }
            list
        };

        let mut flush_waiters = Vec::new();
        let mut retained_conns = Vec::new();
        let close_reason =
            truncate_close_reason(reason.as_deref().unwrap_or("platform shutting down"));

        for item in closing {
            if let Some(conn) = item.conn {
                let (done_tx, done_rx) = oneshot::channel();
                let cmd = OutboundCommand::SendAndClose {
                    text: encoded.clone(),
                    close: ControlCloseFrame {
                        code: 1001,
                        reason: close_reason.clone(),
                    },
                    done: done_tx,
                };
                match conn.outbound_tx.try_send(cmd) {
                    Ok(()) => {
                        flush_waiters.push(done_rx);
                        retained_conns.push(conn);
                    }
                    Err(_) => {
                        let _ = conn
                            .close_signal_tx
                            .send(Some((1001, close_reason.clone())));
                    }
                }
            }
            let had_tasks = !item.drained.tasks.is_empty();
            let err = TaskError::new(
                TaskErrorCode::ExecutionFailed,
                "platform shutting down (server_going_away)",
            );
            item.drained.fail_all(&err, &err);

            let epoch = item.lease.epoch();
            item.lease.release().await;
            if item.runtime_id.is_some() {
                let registry = self.seams.extension_registry.read().clone();
                // 关闭时没有请求接收错误，注册表已逐个记录失败。
                drop(
                    registry
                        .on_worker_disconnected(&item.worker_id, item.runtime_id.as_ref(), epoch)
                        .await,
                );
            }
            self.emit_event(WorkerEvent::WorkerState {
                worker_id: item.worker_id.clone(),
                connection_state: WorkerRuntimeConnectionState::Offline,
                admin_state: Some(item.admin_state),
                runtime_id: item.runtime_id,
                timestamp_ms: now_ms,
            });
            self.emit_capacity_change(
                &item.worker_id,
                WorkerRuntimeConnectionState::Offline,
                Vec::new(),
                item.avail,
                now_ms,
            );
            if had_tasks {
                self.emit_event(WorkerEvent::WorkerTasksChanged {
                    worker_id: item.worker_id,
                    active_task_ids: Vec::new(),
                    timestamp_ms: now_ms,
                });
            }
        }

        if !flush_waiters.is_empty() {
            let _ = tokio::time::timeout(
                Duration::from_millis(500),
                futures::future::join_all(flush_waiters),
            )
            .await;
        }
        drop(retained_conns);
    }

    fn worker_telemetry_memory_state(&self, worker_id: &str) -> WorkerTelemetryMemoryState {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let cutoff_ms = now_ms.saturating_sub(TELEMETRY_RING_WINDOW_MS);
        let guard = self.state.read();
        let Some(slot) = guard.workers.get(worker_id) else {
            return WorkerTelemetryMemoryState::default();
        };
        let ring_samples = slot
            .telemetry_ring
            .iter()
            .filter(|sample| sample.timestamp_ms >= cutoff_ms)
            .cloned()
            .collect();
        WorkerTelemetryMemoryState {
            ring_samples,
            pending_bucket: slot.pending_telemetry_bucket.clone(),
        }
    }

    async fn flush_stale_telemetry(&self, now_ms: i64) {
        let current_bucket_ms = floor_bucket_start_ms(now_ms, TELEMETRY_BUCKET_MS);
        let stale: Vec<WorkerTelemetryBucketRecord> = {
            let mut guard = self.state.write();
            guard
                .workers
                .values_mut()
                .filter_map(|slot| {
                    if slot
                        .pending_telemetry_bucket
                        .as_ref()
                        .is_some_and(|pending| pending.bucket_start_ms < current_bucket_ms)
                    {
                        slot.pending_telemetry_bucket.take()
                    } else {
                        None
                    }
                })
                .collect()
        };
        for bucket in stale {
            self.persist_telemetry_bucket(bucket).await;
        }
    }

    async fn flush_pending_telemetry(&self) {
        let pending: Vec<WorkerTelemetryBucketRecord> = {
            let mut guard = self.state.write();
            guard
                .workers
                .values_mut()
                .filter_map(|slot| slot.pending_telemetry_bucket.take())
                .collect()
        };
        for bucket in pending {
            self.persist_telemetry_bucket(bucket).await;
        }
    }
}

async fn recv_close_signal(rx: &mut watch::Receiver<Option<(u16, String)>>) -> (u16, String) {
    loop {
        if let Some(sig) = rx.borrow_and_update().clone() {
            return sig;
        }
        if rx.changed().await.is_err() {
            if let Some(sig) = rx.borrow_and_update().clone() {
                return sig;
            }
            std::future::pending::<()>().await;
        }
    }
}

impl InMemoryWorkerConnectionRegistry {
    fn dispatch_component_job(
        &self,
        worker_id: &str,
        job_id: JobId,
        component_id: ComponentId,
        msg: &PlatformToWorkerMessage,
    ) -> Result<WorkerComponentJobHandle, WorkerDispatchError> {
        let encoded = encode_platform_message(msg).map_err(|err| match err {
            stravia_worker_contract::ControlFrameError::FrameTooLarge {
                actual_bytes,
                max_bytes,
            } => WorkerDispatchError::FrameTooLarge {
                actual_bytes,
                max_bytes,
            },
            other => WorkerDispatchError::Internal(other.to_string()),
        })?;
        let (progress_tx, progress_rx) = mpsc::channel(COMPONENT_PROGRESS_CHANNEL_CAPACITY);
        let (finished_tx, finished_rx) = oneshot::channel();

        {
            let mut guard = self.state.write();
            let Some(slot) = guard.workers.get_mut(worker_id) else {
                return Err(WorkerDispatchError::WorkerOffline {
                    worker_id: worker_id.to_owned(),
                });
            };
            if matches!(
                slot.admin_state,
                WorkerAdminState::Disabled | WorkerAdminState::Revoked
            ) {
                return Err(WorkerDispatchError::WorkerNotActive {
                    worker_id: worker_id.to_owned(),
                    admin_state: slot.admin_state,
                });
            }
            if slot.connection_state != WorkerRuntimeConnectionState::Online {
                return Err(err_for_state(worker_id, slot.connection_state));
            }
            if component_id.as_str() == stravia_worker_contract::COMPONENT_ID_ENGINE_LLAMA {
                slot.require_text_retrieval(TaskErrorCode::CapabilityDisabled)?;
            }
            if slot.active_component_jobs.contains_key(&job_id) {
                return Err(WorkerDispatchError::InvalidInput(format!(
                    "duplicate active component job_id {job_id}"
                )));
            }
            slot.enqueue(encoded, false)?;
            slot.active_component_jobs.insert(
                job_id.clone(),
                ActiveComponentJobEntry {
                    component_id: component_id.clone(),
                    progress_tx,
                    finished_tx,
                },
            );
        }
        Ok(WorkerComponentJobHandle {
            job_id,
            worker_id: worker_id.to_owned(),
            component_id,
            progress: progress_rx,
            finished: finished_rx,
        })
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

fn close_signal_tx_clone_for_loop(
    state: &parking_lot::RwLock<RegistryState>,
    worker_id: &str,
    conn_id: u64,
) -> Option<mpsc::Sender<OutboundCommand>> {
    state
        .read()
        .workers
        .get(worker_id)
        .and_then(|s| s.active_conn.as_ref())
        .filter(|c| c.conn_id == conn_id)
        .map(|c| c.outbound_tx.clone())
}

fn close_signal_sender_for_loop(
    state: &parking_lot::RwLock<RegistryState>,
    worker_id: &str,
    conn_id: u64,
) -> Option<watch::Sender<Option<(u16, String)>>> {
    state
        .read()
        .workers
        .get(worker_id)
        .and_then(|s| s.active_conn.as_ref())
        .filter(|c| c.conn_id == conn_id)
        .map(|c| c.close_signal_tx.clone())
}

fn close_code_for_reject(code: HelloRejectCode) -> u16 {
    match code {
        HelloRejectCode::ProtocolVersionMismatch | HelloRejectCode::InvalidHello => 1002,
        HelloRejectCode::WorkerDisabled
        | HelloRejectCode::WorkerRevoked
        | HelloRejectCode::WorkerQuotaExceeded
        | HelloRejectCode::EntitlementConflict
        | HelloRejectCode::Unknown => 1008,
        HelloRejectCode::ServerBusy => 1013,
    }
}

fn truncate_close_reason(reason: &str) -> String {
    if reason.len() <= MAX_WS_CLOSE_REASON_BYTES {
        return reason.to_owned();
    }
    let mut end = MAX_WS_CLOSE_REASON_BYTES;
    while !reason.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    reason[..end].to_owned()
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

fn map_download_stage(stage: ModelDownloadStage) -> Option<WorkerDownloadJobStage> {
    match stage {
        ModelDownloadStage::Preflight => Some(WorkerDownloadJobStage::Preflight),
        ModelDownloadStage::ProbingMirrors => Some(WorkerDownloadJobStage::ProbingMirrors),
        ModelDownloadStage::Downloading => Some(WorkerDownloadJobStage::Downloading),
        ModelDownloadStage::Verifying => Some(WorkerDownloadJobStage::Verifying),
        ModelDownloadStage::Committing => Some(WorkerDownloadJobStage::Committing),
        ModelDownloadStage::Unknown => None,
    }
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

fn reconcile_downloads(
    reported: &[ActiveDownloadJobSnapshot],
    db_jobs: &[WorkerModelDownloadJobRecord],
    text_enabled: bool,
    reconcile: &mut ReconcileDirectives,
    post_hello_messages: &mut Vec<PlatformToWorkerMessage>,
) {
    if reported.is_empty() {
        return;
    }
    let db_by_id: HashMap<&str, &WorkerModelDownloadJobRecord> =
        db_jobs.iter().map(|j| (j.id.as_str(), j)).collect();
    for item in reported {
        let is_unacked_terminal = matches!(
            item.state,
            DownloadJobState::CompletedUnacked | DownloadJobState::FailedUnacked
        );
        match db_by_id.get(item.job_id.as_str()) {
            Some(db_job) => match db_job.status {
                WorkerDownloadJobStatus::Completed
                | WorkerDownloadJobStatus::Failed
                | WorkerDownloadJobStatus::Cancelled => {
                    if is_unacked_terminal {
                        post_hello_messages.push(PlatformToWorkerMessage::ModelDownloadAck(
                            ModelDownloadAck {
                                job_id: item.job_id.clone(),
                            },
                        ));
                    } else {
                        reconcile.cancel_download_job_ids.push(item.job_id.clone());
                    }
                }
                WorkerDownloadJobStatus::Queued | WorkerDownloadJobStatus::Running
                    if db_job.engine_id != stravia_worker_contract::ENGINE_ID_LLAMA_CPP
                        || text_enabled =>
                {
                    if is_unacked_terminal {
                        reconcile
                            .resend_completed_download_job_ids
                            .push(item.job_id.clone());
                    } else {
                        reconcile.resume_download_job_ids.push(item.job_id.clone());
                    }
                }
                WorkerDownloadJobStatus::Paused
                | WorkerDownloadJobStatus::Queued
                | WorkerDownloadJobStatus::Running => {
                    if is_unacked_terminal {
                        reconcile
                            .resend_completed_download_job_ids
                            .push(item.job_id.clone());
                    } else if item.state == DownloadJobState::Running {
                        post_hello_messages.push(PlatformToWorkerMessage::ModelDownloadPause(
                            ModelDownloadPause {
                                job_id: item.job_id.clone(),
                            },
                        ));
                    }
                }
            },
            None => {
                if is_unacked_terminal {
                    post_hello_messages.push(PlatformToWorkerMessage::ModelDownloadAck(
                        ModelDownloadAck {
                            job_id: item.job_id.clone(),
                        },
                    ));
                } else {
                    reconcile.cancel_download_job_ids.push(item.job_id.clone());
                }
            }
        }
    }
}
