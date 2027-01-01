mod thinking;
mod trace_queue;

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Weak,
        atomic::{AtomicI64, Ordering},
    },
    time::{Duration, Instant},
};

use crate::performance::{self, PerfContext, ResourceLease, ResourceUsage};
use parking_lot::Mutex;
use stravia_protocol_codec::accumulator::CanonicalPartIndex;
use tokio::sync::{broadcast, mpsc, oneshot};
use tracing::Instrument as _;

use super::{
    attribution::{ObservationEvidence, RunAttribution},
    store::{
        Admission, MISSING_ATTEMPT_AND_TERMINAL, ObservationStore, PersistInvariantError,
        TailSource,
    },
    types::*,
};

/// Admission carries only the bounded received window and a full-request hash,
/// never an unbounded request snapshot behind a slow SQL writer.
pub(super) struct AdmitPayload {
    pub start: RunStart,
    pub facts: super::attribution::PreparedAdmission,
    pub received_at: i64,
    pub occurred_at: i64,
    pub metadata: super::RequestMetadata,
    pub debug_enabled: bool,
    pub trace: Option<crate::flight_recorder::FlightTraceHandle>,
    pub interaction_id: tokio::sync::watch::Sender<Option<String>>,
}

// 为突发请求的生命周期命令留出余量；正文槽独立限量，避免扩容同步放大在途正文。
pub(super) const QUEUE_CAPACITY: usize = 3072;
pub(super) const TEXT_SLOTS: usize = 1024;
const QUEUE_PRESSURE: u64 = 128;
const PACK_COMMANDS: usize = 6;
const PACK_BYTES: usize = 8 * 1024;

// 仅追加到 FIFO 最后一槽。控制命令和可增长的正文切断合并；弱引用不延长槽或租约的寿命。
type SharedPack = Mutex<Option<CommandPack>>;
type QueueTail = Arc<Mutex<Weak<SharedPack>>>;

struct CommandPack {
    bytes: usize,
    following: Vec<CommandEnvelope>,
}

struct CommandEnvelope {
    command: WriterCommand,
    context: PerfContext,
    enqueued: Instant,
    _lease: QueueLease,
    pack: Option<Arc<SharedPack>>,
}

struct WriterReceiver {
    receiver: mpsc::Receiver<CommandEnvelope>,
    following: std::vec::IntoIter<CommandEnvelope>,
}

impl WriterReceiver {
    fn unpack(&mut self, mut head: CommandEnvelope) -> CommandEnvelope {
        if let Some(pack) = head.pack.take() {
            // 与最后一次追加互斥。取走后，即使生产者刚升级了弱引用也不能再追加。
            self.following = pack
                .lock()
                .take()
                .expect("queued pack")
                .following
                .into_iter();
        }
        head
    }

    async fn recv(&mut self) -> Option<CommandEnvelope> {
        if let Some(next) = self.following.next() {
            return Some(next);
        }
        let head = self.receiver.recv().await?;
        Some(self.unpack(head))
    }

    fn try_recv(&mut self) -> Result<CommandEnvelope, mpsc::error::TryRecvError> {
        if let Some(next) = self.following.next() {
            return Ok(next);
        }
        let head = self.receiver.try_recv()?;
        Ok(self.unpack(head))
    }

    fn len(&self) -> usize {
        self.receiver.len() + self.following.len()
    }
}

enum QueueLease {
    Direct { _lease: ResourceLease },
    Text(Arc<Mutex<QueuedText>>),
}

impl Drop for QueueLease {
    fn drop(&mut self) {
        if let Self::Text(text) = self {
            drop(text.lock().lease.take());
        }
    }
}

impl CommandEnvelope {
    // 预留凭证保证的是发送时仍有容量，不代表已经占据某个 FIFO 位置。
    // 所有生产者在同一把尾锁内决定追加或发送，接收方取走包后禁止再追加。
    fn pack(mut self, tail: &mut Weak<SharedPack>, bytes: usize, pressured: bool) -> Option<Self> {
        if !pressured
            || bytes >= PACK_BYTES
            || !matches!(
                self.command,
                WriterCommand::Event { .. }
                    | WriterCommand::AfterOverflow { .. }
                    | WriterCommand::UserInput { .. }
                    | WriterCommand::Admit(_)
                    | WriterCommand::ClientCompletion { .. }
                    | WriterCommand::Finish { .. }
                    | WriterCommand::Finalize { .. }
                    | WriterCommand::ClientToolResults { .. }
                    | WriterCommand::CommitTurnStart { .. }
                    | WriterCommand::Reject { .. }
            )
        {
            *tail = Weak::new();
            return Some(self);
        }
        if let Some(slot) = tail.upgrade()
            && let Some(pack) = slot.lock().as_mut()
            && pack.following.len() < PACK_COMMANDS - 1
            && pack.bytes + bytes <= PACK_BYTES
        {
            pack.bytes += bytes;
            pack.following.push(self);
            return None;
        }
        let slot = Arc::new(Mutex::new(Some(CommandPack {
            bytes,
            following: Vec::new(),
        })));
        *tail = Arc::downgrade(&slot);
        self.pack = Some(slot);
        Some(self)
    }

    fn dequeue(self) -> (WriterCommand, PerfContext) {
        performance::record_wait(
            "observation.queue.wait",
            self.context,
            self.enqueued,
            "completed",
        );
        drop(self._lease);
        (self.command, self.context)
    }
}

#[derive(Clone)]
pub(super) struct WriterSender {
    sender: mpsc::Sender<CommandEnvelope>,
    usage: ResourceUsage,
    tail: QueueTail,
}

pub(super) struct WriterPermit {
    permit: mpsc::OwnedPermit<CommandEnvelope>,
    usage: ResourceUsage,
    tail: QueueTail,
}

pub(super) struct QueuedText {
    pub(super) event: Option<RunEvent>,
    pub(super) occurred_at: i64,
    lease: Option<ResourceLease>,
    base_bytes: usize,
}

impl QueuedText {
    pub(super) fn new(event: RunEvent, occurred_at: i64) -> Self {
        Self {
            event: Some(event),
            occurred_at,
            lease: None,
            base_bytes: 0,
        }
    }

    pub(super) fn resize_usage(&mut self) {
        let bytes = self.base_bytes + self.event.as_ref().map_or(0, event_bytes);
        if let Some(lease) = self.lease.as_mut() {
            lease.resize(1, bytes as u64);
        }
    }
}

impl WriterSender {
    fn channel(capacity: usize) -> (Self, WriterReceiver) {
        let (sender, receiver) = mpsc::channel(capacity);
        (
            Self {
                sender,
                usage: ResourceUsage::new("observation_queue", "observation"),
                tail: QueueTail::default(),
            },
            WriterReceiver {
                receiver,
                following: Default::default(),
            },
        )
    }

    pub(super) fn pressure_probe(&self) -> impl Fn() -> bool + Send + Sync + 'static {
        // 预留但未使用的生命周期槽不算积压。回调不持有 Sender，不能阻止关停。
        let usage = self.usage.clone();
        move || usage.items() >= QUEUE_PRESSURE
    }

    fn envelope(usage: &ResourceUsage, command: WriterCommand) -> (CommandEnvelope, usize) {
        let bytes;
        let lease = if let WriterCommand::Text { run_id, event, .. } = &command {
            let mut text = event.lock();
            text.base_bytes = std::mem::size_of::<WriterCommand>() + run_id.len();
            bytes = text.base_bytes + text.event.as_ref().map_or(0, event_bytes);
            text.lease = Some(usage.lease(1, bytes as u64));
            QueueLease::Text(Arc::clone(event))
        } else {
            bytes = command.logical_bytes();
            QueueLease::Direct {
                _lease: usage.lease(1, bytes as u64),
            }
        };
        (
            CommandEnvelope {
                _lease: lease,
                command,
                context: performance::current_context(),
                enqueued: Instant::now(),
                pack: None,
            },
            bytes,
        )
    }

    pub(super) fn capacity(&self) -> usize {
        self.sender.capacity()
    }
    pub(super) fn is_closed(&self) -> bool {
        self.sender.is_closed()
    }

    pub(super) async fn send(
        &self,
        command: WriterCommand,
    ) -> Result<(), mpsc::error::SendError<()>> {
        self.send_with_context(command, performance::current_context())
            .await
    }

    pub(super) async fn send_with_context(
        &self,
        command: WriterCommand,
        context: PerfContext,
    ) -> Result<(), mpsc::error::SendError<()>> {
        // Preserve the originating context across admission backpressure, but
        // start queue residence only once a channel slot is actually available.
        let permit = match self.sender.reserve().await {
            Ok(permit) => permit,
            Err(_) => return Err(mpsc::error::SendError(())),
        };
        let (mut envelope, _) = Self::envelope(&self.usage, command);
        envelope.context = context;
        let mut tail = self.tail.lock();
        *tail = Weak::new();
        permit.send(envelope);
        Ok(())
    }

    pub(super) fn try_send(
        &self,
        command: WriterCommand,
    ) -> Result<(), mpsc::error::TrySendError<Box<WriterCommand>>> {
        let (envelope, bytes) = Self::envelope(&self.usage, command);
        let mut tail = self.tail.lock();
        let pressured = self.usage.items() >= QUEUE_PRESSURE && !self.sender.is_closed();
        let Some(envelope) = envelope.pack(&mut tail, bytes, pressured) else {
            return Ok(());
        };
        self.sender.try_send(envelope).map_err(|error| match error {
            mpsc::error::TrySendError::Full(envelope) => {
                mpsc::error::TrySendError::Full(Box::new(envelope.command))
            }
            mpsc::error::TrySendError::Closed(envelope) => {
                mpsc::error::TrySendError::Closed(Box::new(envelope.command))
            }
        })
    }

    pub(super) fn try_reserve_owned(self) -> Result<WriterPermit, ()> {
        self.sender
            .try_reserve_owned()
            .map(|permit| WriterPermit {
                permit,
                usage: self.usage,
                tail: self.tail,
            })
            .map_err(|_| ())
    }
}

impl WriterPermit {
    pub(super) fn send(self, command: WriterCommand) -> WriterSender {
        let (envelope, bytes) = WriterSender::envelope(&self.usage, command);
        let mut tail = self.tail.lock();
        let sender = match envelope.pack(&mut tail, bytes, self.usage.items() >= QUEUE_PRESSURE) {
            Some(head) => self.permit.send(head),
            // 先将命令和独立的资源租约交给末槽，再归还未使用的预留容量。
            None => self.permit.release(),
        };
        drop(tail);
        WriterSender {
            sender,
            usage: self.usage,
            tail: self.tail,
        }
    }
}

/// Host-only gate: accepting a loopback socket holds the actual bounded
/// consumer until that socket closes. No synthetic queue errors are injected.
#[cfg(feature = "test-support")]
struct TestQueueHold {
    listener: Option<tokio::net::TcpListener>,
    held: Option<tokio::net::TcpStream>,
    draining: bool,
}

#[cfg(feature = "test-support")]
impl TestQueueHold {
    fn new() -> Self {
        let listener = std::env::var("STRAVIA_TEST_OBSERVATION_QUEUE_HOLD_ADDR")
            .ok()
            .map(|value| {
                let address: std::net::SocketAddr = value.parse().expect("test queue hold address");
                assert!(
                    address.ip().is_loopback(),
                    "test queue gate must be loopback"
                );
                let listener = std::net::TcpListener::bind(address).expect("bind test queue gate");
                listener
                    .set_nonblocking(true)
                    .expect("nonblocking test queue gate");
                tokio::net::TcpListener::from_std(listener).expect("test queue gate runtime")
            });
        Self {
            listener,
            held: None,
            draining: false,
        }
    }

    async fn recv(&mut self, rx: &mut WriterReceiver) -> Option<CommandEnvelope> {
        use tokio::io::AsyncReadExt;
        loop {
            if let Some(stream) = &mut self.held {
                // The outer writer timers may cancel this read. Keep the socket
                // in the gate state so cancellation never resumes consumption.
                let mut byte = [0];
                match stream.read(&mut byte).await {
                    Ok(0) | Err(_) => {
                        self.held = None;
                        self.draining = true;
                        println!("STRAVIA_TEST_OBSERVATION_QUEUE_RELEASED");
                    }
                    Ok(_) => {}
                }
                continue;
            }
            if self.draining && rx.len() == 0 {
                self.draining = false;
                println!("STRAVIA_TEST_OBSERVATION_QUEUE_DRAINED");
            }
            let Some(listener) = &self.listener else {
                return rx.recv().await;
            };
            tokio::select! {
                accepted = listener.accept() => {
                    let (stream, _) = accepted.expect("accept test queue gate");
                    self.held = Some(stream);
                    println!("STRAVIA_TEST_OBSERVATION_QUEUE_HELD");
                }
                command = rx.recv() => return command,
            }
        }
    }
}

pub(super) const LIVE_COALESCE_BYTES: usize = 16 * 1024;

pub(super) enum WriterCommand {
    ClearTail,
    ClientDisconnected {
        runs: Vec<String>,
        occurred_at: i64,
    },
    ClientToolResults {
        run_id: String,
        events: Vec<RunEvent>,
        occurred_at: i64,
    },
    UserInput {
        run_id: String,
        units: Vec<String>,
        occurred_at: i64,
    },
    /// 生产方即将进入可能长时间阻塞的等待（如 RPM 排队）：
    /// 缓冲中的 Turn 开始不能再等首个 attempt，立即单独落盘。
    CommitTurnStart {
        run_id: String,
        occurred_at: i64,
    },
    Purge {
        expired_before: Option<i64>,
        reset: Arc<super::PurgeReset>,
        day: Option<(stravia_db::PartitionMaintainer, chrono::NaiveDate)>,
        done: oneshot::Sender<anyhow::Result<PurgeProgress>>,
    },
    ClientCompletion {
        run_id: String,
        principal: String,
        window: Option<super::tail::Window>,
        delivered_at: i64,
        waiting_client: bool,
    },
    Admit(Box<AdmitPayload>),
    // 一个队列槽，出队后先记录缺口，再按正常事件处理确认。
    AfterOverflow {
        run_id: String,
        event: RunEvent,
        occurred_at: i64,
    },
    Event {
        run_id: String,
        event: RunEvent,
        occurred_at: i64,
    },
    Text {
        run_id: String,
        event: Arc<Mutex<QueuedText>>,
        _slot: tokio::sync::OwnedSemaphorePermit,
    },
    Finish {
        run_id: String,
        outcome: RunOutcome,
        finished_at: i64,
        /// 请求阶段 Hook 拒绝或上游发送前的请求校验拒绝。
        rejected_before_target: bool,
    },
    Reject {
        ingress: IngressStart,
        outcome: RejectedOutcome,
        metadata: super::RequestMetadata,
        debug_enabled: bool,
        started_at: i64,
        duration_ms: i64,
        occurred_at: i64,
    },
    Finalize {
        run_id: Option<String>,
        rejection_id: Option<String>,
        trace: Option<crate::flight_recorder::FlightTraceHandle>,
        pending_finish: Option<(RunOutcome, i64, bool)>,
        credential_events: i64,
        gap: bool,
        occurred_at: i64,
    },
    FlushInteraction {
        interaction_id: String,
        done: oneshot::Sender<()>,
    },
    DrainTraces(oneshot::Sender<anyhow::Result<()>>),
    Barrier(oneshot::Sender<anyhow::Result<()>>),
    Shutdown(oneshot::Sender<()>),
}

fn optional_len(value: &Option<String>) -> usize {
    value.as_ref().map_or(0, String::len)
}

// Borrow-only logical payload estimate: string UTF-8, JSON scalar widths and
// container entries, plus inline command/event sizes. Never serialize content.
fn json_bytes(value: &serde_json::Value) -> usize {
    use serde_json::Value;
    match value {
        Value::Null => 0,
        Value::Bool(_) => 1,
        Value::Number(_) => 8,
        Value::String(value) => value.len(),
        Value::Array(values) => values
            .iter()
            .map(|v| std::mem::size_of_val(v) + json_bytes(v))
            .sum(),
        Value::Object(values) => values
            .iter()
            .map(|(k, v)| k.len() + std::mem::size_of_val(v) + json_bytes(v))
            .sum(),
    }
}

fn failure_bytes(value: &FailureDiagnostic) -> usize {
    optional_len(&value.source)
        + optional_len(&value.code)
        + optional_len(&value.message)
        + optional_len(&value.upstream_code)
}

fn diagnostics_bytes(value: &super::PlatformToolDiagnostics) -> usize {
    let ext_bytes: usize = value
        .extension_metadata
        .as_ref()
        .map(|map| map.iter().map(|(k, v)| k.len() + v.len()).sum())
        .unwrap_or(0);
    optional_len(&value.execution_location)
        + optional_len(&value.worker_id)
        + optional_len(&value.web_provider_id)
        + optional_len(&value.fetch_stage)
        + optional_len(&value.fallback_reason)
        + std::mem::size_of_val(&value.attempts)
        + std::mem::size_of_val(&value.transferred_bytes)
        + ext_bytes
}

fn event_bytes(event: &RunEvent) -> usize {
    use RunEvent::*;
    let payload = match event {
        RequestFailed { error } => failure_bytes(error),
        CredentialMappingsCreated { discoveries, .. }
        | CredentialMappingsReused { discoveries, .. } => {
            discoveries.iter().map(CredentialDiscovery::bytes).sum()
        }
        CompactionOperation {
            operation_id,
            model_turn_id,
            attempt_id,
            source_generation_id,
            source_operation_id,
            registration_id,
            error_code,
            ..
        } => {
            operation_id.len()
                + model_turn_id.len()
                + [
                    attempt_id,
                    source_generation_id,
                    source_operation_id,
                    registration_id,
                    error_code,
                ]
                .into_iter()
                .map(optional_len)
                .sum::<usize>()
        }
        NativeCompactionAssociated {
            source_generation_id,
            source_operation_id,
            registration_id,
        } => {
            optional_len(source_generation_id)
                + optional_len(source_operation_id)
                + registration_id.len()
        }
        RetainedTailAssociated {
            source_run_id,
            source_interaction_id,
            status,
            ..
        } => optional_len(source_run_id) + optional_len(source_interaction_id) + status.len(),
        GenerationAssociated {
            root_id, parent_id, ..
        } => root_id.len() + optional_len(parent_id),
        ModelTurnStarted {
            model_turn_id,
            route_id,
            model_display_name,
            ..
        } => model_turn_id.len() + route_id.len() + optional_len(model_display_name),
        ModelTurnFinished {
            model_turn_id,
            status,
            ..
        } => model_turn_id.len() + status.len(),
        TargetAttemptStarted {
            model_turn_id,
            attempt_id,
            target_id,
            provider_id,
            provider_name,
            worker_id,
            worker_name,
            engine_id,
            upstream_model,
            protocol,
            upstream_url,
            ..
        } => {
            [
                model_turn_id,
                attempt_id,
                target_id,
                upstream_model,
                protocol,
                upstream_url,
            ]
            .into_iter()
            .map(String::len)
            .sum::<usize>()
                + optional_len(provider_id)
                + optional_len(provider_name)
                + optional_len(worker_id)
                + optional_len(worker_name)
                + optional_len(engine_id)
        }
        TargetAttemptFinished {
            model_turn_id,
            attempt_id,
            status,
            error_code,
            error,
            ..
        } => {
            model_turn_id.len()
                + attempt_id.len()
                + status.len()
                + optional_len(error_code)
                + error.as_ref().map_or(0, failure_bytes)
        }
        UsageConfirmed {
            model_turn_id,
            attempt_id,
            ..
        }
        | ModelThinkingFinished {
            model_turn_id,
            attempt_id,
        } => model_turn_id.len() + attempt_id.len(),
        PlatformToolStarted {
            model_turn_id,
            tool_id,
            name,
            input,
        } => {
            model_turn_id.len() + tool_id.len() + name.len() + input.as_ref().map_or(0, json_bytes)
        }
        PlatformToolFinished {
            model_turn_id,
            tool_id,
            status,
            content,
            diagnostics,
            ..
        } => {
            model_turn_id.len()
                + tool_id.len()
                + status.len()
                + content.as_ref().map_or(0, json_bytes)
                + diagnostics.as_ref().map_or(0, diagnostics_bytes)
        }
        ClientToolHandoff {
            tool_id,
            name,
            input,
        } => tool_id.len() + name.len() + input.as_ref().map_or(0, json_bytes),
        ClientToolResult {
            tool_id, content, ..
        } => tool_id.len() + json_bytes(content),
        ModelThinking {
            model_turn_id,
            attempt_id,
            text,
            parts,
            block_id,
            item,
            ..
        } => {
            model_turn_id.len()
                + attempt_id.len()
                + text.len()
                + parts.iter().map(json_bytes).sum::<usize>()
                + block_id.len()
                + json_bytes(item)
        }
        ClientVisibleContent {
            text,
            parts,
            block_id,
            item,
            ..
        } => {
            text.len()
                + parts.iter().map(json_bytes).sum::<usize>()
                + block_id.len()
                + json_bytes(item)
        }
        ModelThinkingDelta {
            model_turn_id,
            attempt_id,
            text,
            ..
        } => model_turn_id.len() + attempt_id.len() + text.len(),
        ClientVisibleContentDelta { text, .. } => text.len(),
        ClientOutputCommitted => 0,
        DeliveryFinished { status, reason } => status.len() + optional_len(reason),
        Wire {
            direction,
            transport,
            protocol,
            message_type,
            model_turn_id,
            attempt_id,
            url,
            headers,
            payload,
            ..
        } => {
            [direction, transport, protocol, message_type]
                .into_iter()
                .map(String::len)
                .sum::<usize>()
                + optional_len(model_turn_id)
                + optional_len(attempt_id)
                + optional_len(url)
                + headers.approx_byte_len()
                + match payload {
                    super::WirePayload::Json(value) => json_bytes(value),
                    super::WirePayload::Bytes(bytes) | super::WirePayload::Base64(bytes) => {
                        bytes.len()
                    }
                }
        }
        ObservationGap { reason } => reason.len(),
    };
    std::mem::size_of_val(event) + payload
}

fn outcome_bytes(outcome: &RunOutcome) -> usize {
    outcome.status.len()
        + optional_len(&outcome.terminal_reason)
        + optional_len(&outcome.generation_node_id)
        + optional_len(&outcome.generation_root_id)
        + outcome
            .delivery
            .as_ref()
            .map_or(0, |d| d.status.len() + optional_len(&d.reason))
}

impl WriterCommand {
    fn logical_bytes(&self) -> usize {
        let payload = match self {
            Self::ClearTail
            | Self::Purge { .. }
            | Self::DrainTraces(_)
            | Self::Barrier(_)
            | Self::Shutdown(_) => 0,
            Self::ClientDisconnected { runs, .. } => runs.iter().map(String::len).sum(),
            Self::ClientToolResults { run_id, events, .. } => {
                run_id.len() + events.iter().map(event_bytes).sum::<usize>()
            }
            Self::UserInput { run_id, units, .. } => {
                run_id.len() + units.iter().map(String::len).sum::<usize>()
            }
            Self::CommitTurnStart { run_id, .. } => run_id.len(),
            Self::ClientCompletion {
                run_id,
                principal,
                window,
                ..
            } => {
                run_id.len()
                    + principal.len()
                    + window
                        .as_ref()
                        .map_or(0, super::tail::Window::logical_bytes)
            }
            Self::Admit(payload) => {
                let s = &payload.start;
                std::mem::size_of_val(payload.as_ref())
                    + s.id.len()
                    + s.principal.len()
                    + s.route_id.len()
                    + s.ingress_protocol.len()
                    + optional_len(&s.api_key_id)
                    + optional_len(&s.api_key_name)
                    + optional_len(&s.model_display_name)
                    + payload.facts.logical_bytes()
                    + metadata_bytes(&payload.metadata)
            }
            Self::Event { run_id, event, .. } | Self::AfterOverflow { run_id, event, .. } => {
                run_id.len() + event_bytes(event)
            }
            Self::Text { run_id, event, .. } => {
                run_id.len() + event.lock().event.as_ref().map_or(0, event_bytes)
            }
            Self::Finish {
                run_id, outcome, ..
            } => run_id.len() + outcome_bytes(outcome),
            Self::Reject {
                ingress,
                outcome,
                metadata,
                ..
            } => {
                ingress.id.len()
                    + ingress.method.len()
                    + ingress.path.len()
                    + ingress.protocol.len()
                    + outcome.stage.len()
                    + outcome.code.len()
                    + outcome.failure.as_ref().map_or(0, failure_bytes)
                    + metadata_bytes(metadata)
            }
            Self::Finalize {
                run_id,
                rejection_id,
                pending_finish,
                ..
            } => {
                optional_len(run_id)
                    + optional_len(rejection_id)
                    + pending_finish
                        .as_ref()
                        .map_or(0, |(outcome, _, _)| outcome_bytes(outcome))
            }
            Self::FlushInteraction { interaction_id, .. } => interaction_id.len(),
        };
        std::mem::size_of_val(self) + payload
    }
}

/// 静态命令分类，只用于观测命令处理墙钟；不携带任何请求内容或运行标识。
fn command_kind(command: Option<&WriterCommand>) -> &'static str {
    match command {
        Some(WriterCommand::ClearTail) => "clear_tail",
        Some(WriterCommand::ClientDisconnected { .. }) => "client_disconnected",
        Some(WriterCommand::ClientToolResults { .. }) => "client_tool_results",
        Some(WriterCommand::UserInput { .. }) => "user_input",
        Some(WriterCommand::CommitTurnStart { .. }) => "commit_turn_start",
        Some(WriterCommand::Purge { .. }) => "purge",
        Some(WriterCommand::ClientCompletion { .. }) => "client_completion",
        Some(WriterCommand::Admit(_)) => "admit",
        Some(WriterCommand::Event { .. } | WriterCommand::AfterOverflow { .. }) => "event",
        Some(WriterCommand::Text { .. }) => "text",
        Some(WriterCommand::Finish { .. }) => "finish",
        Some(WriterCommand::Reject { .. }) => "reject",
        Some(WriterCommand::Finalize { .. }) => "finalize",
        Some(WriterCommand::FlushInteraction { .. }) => "flush_interaction",
        Some(WriterCommand::DrainTraces(_)) => "drain_traces",
        Some(WriterCommand::Barrier(_)) => "barrier",
        Some(WriterCommand::Shutdown(_)) => "shutdown",
        None => "closed",
    }
}

fn metadata_bytes(metadata: &super::RequestMetadata) -> usize {
    optional_len(&metadata.model)
        + optional_len(&metadata.api_key_id)
        + optional_len(&metadata.api_key_name)
}

pub(super) struct WriterDeps {
    pub attempt_usage_sink: super::attempt_usage::SinkSlot,
    pub model_rollup: Arc<tokio::sync::Notify>,
    pub store: ObservationStore,
    pub flight_recorder: crate::flight_recorder::FlightRecorderEngine,
    pub retention: crate::history_retention::HistoryRetention,
    pub updates: broadcast::Sender<ObservationUpdate>,
    pub trace_sequence: Arc<AtomicI64>,
    pub active_traces: Arc<Mutex<HashMap<String, crate::flight_recorder::FlightTraceHandle>>>,
    pub live: Arc<super::live::LiveState>,
    pub generation_chains: Arc<dyn crate::seam::AncestorHistorySource>,
}

/// 一批保留期清理的进展：本批移除的交互与拒绝记录数，以及是否还有后续批。
pub(super) struct PurgeProgress {
    pub counts: ClearHistoryResult,
    pub has_more: bool,
}

struct WriterContext<'a> {
    store: &'a ObservationStore,
    updates: &'a broadcast::Sender<ObservationUpdate>,
    trace_sequence: &'a AtomicI64,
    live: &'a super::live::LiveState,
}

/// 轮次开始阶段：Turn 开始、凭据映射、首个 attempt、用户输入与待回传工具结果同批落盘。
struct PendingTurn {
    run_id: String,
    turn: RunEvent,
    at: i64,
    attempt: Option<(RunEvent, i64)>,
    input: Option<(Vec<String>, i64)>,
    tool_results: Vec<(RunEvent, i64)>,
    /// 工具结果先于输入到达（生产方顺序）；落盘时事件序号据此排列。
    tools_first: bool,
    leading: Vec<(RunEvent, i64)>,
}

/// 轮次结算阶段：最后一个 attempt 结束与用量并入 Turn 结束行。
struct PendingTurnFinish {
    run_id: String,
    model_turn_id: String,
    attempt_id: Option<String>,
    attempt: RunEvent,
    at: i64,
    confirmed_at: i64,
}

impl PendingTurnFinish {
    // 尚未持久化的 attempt 可直接合并确认；一旦终态已提交，后到修订必须另占序号。
    fn merge_usage(&mut self, revision: &ConfirmedUsage) {
        let RunEvent::TargetAttemptFinished { usage, .. } = &mut self.attempt else {
            unreachable!("attempt finish")
        };
        super::store::coalesce_usage(usage, revision);
    }

    // 终态事件保存点已回滚。用量确认是独立事实，即使终态无法写入也要保住它；
    // 终态本身的缺口仍阻止历史清理。只在失败路径构造单独的修订。
    async fn preserve_usage(
        store: &ObservationStore,
        interaction: &str,
        run_id: &str,
        event: &RunEvent,
        at: i64,
        updates: &broadcast::Sender<ObservationUpdate>,
        trace_sequence: &AtomicI64,
    ) {
        let RunEvent::TargetAttemptFinished {
            model_turn_id,
            attempt_id,
            usage: Some(usage),
            ..
        } = event
        else {
            return;
        };
        let revision = RunEvent::UsageConfirmed {
            model_turn_id: model_turn_id.clone(),
            attempt_id: attempt_id.clone(),
            usage: usage.clone(),
        };
        match store
            .persist_run_events(interaction, run_id, &[(revision, None, at)])
            .await
        {
            Ok(events) => {
                for event in events {
                    publish(updates, trace_sequence, event);
                }
            }
            Err(error) => {
                tracing::warn!(%run_id, cause=%redacted_persist_cause(&error), "confirmed usage persistence failed after terminal rollback");
            }
        }
    }

    // 正常完成走合并路径。独立结算和故障补偿的写事务 Future 在使用时才装箱，
    // 不让嵌套保存点和完整 RunEvent 撑大常驻 writer 的状态机与 poll 栈帧。
    async fn persist_alone(
        self,
        store: &ObservationStore,
        interaction: &str,
        updates: &broadcast::Sender<ObservationUpdate>,
        trace_sequence: &AtomicI64,
    ) -> anyhow::Result<Vec<ObservationEvent>> {
        let batch = [(self.attempt, None, self.at)];
        let result = super::attempt_usage::CONFIRMED_AT
            .scope(
                self.confirmed_at,
                store.persist_run_events(interaction, &self.run_id, &batch),
            )
            .await;
        if result.is_err() {
            Box::pin(Self::preserve_usage(
                store,
                interaction,
                &self.run_id,
                &batch[0].0,
                self.confirmed_at,
                updates,
                trace_sequence,
            ))
            .await;
        }
        result
    }
}

async fn persist_turn_start_phase(
    store: &ObservationStore,
    interaction: &str,
    pending: PendingTurn,
) -> anyhow::Result<Vec<ObservationEvent>> {
    // Run 行缺失（准入未能落库）时没有可挂靠的子事实，存储层以 `None` 明示；此时不发布任何事件。
    let Some(events) = store
        .persist_turn_start(
            interaction,
            &pending.run_id,
            super::store::TurnStart {
                turn: &pending.turn,
                at: pending.at,
                attempt: pending.attempt.as_ref().map(|(attempt, _)| attempt),
                attempt_at: pending.attempt.as_ref().map_or(pending.at, |(_, at)| *at),
                input: pending.input.as_ref().map(|(units, _)| units.as_slice()),
                input_at: pending.input.as_ref().map_or(pending.at, |(_, at)| *at),
                tool_results: &pending.tool_results,
                tools_first: pending.tools_first,
                leading: &pending.leading,
            },
        )
        .await?
    else {
        return Ok(Vec::new());
    };
    debug_assert_eq!(
        events.len(),
        1 + pending
            .leading
            .iter()
            .filter(|(event, _)| !super::store::is_empty_credential_mapping(event))
            .count()
            + usize::from(pending.input.is_some())
            + usize::from(!pending.tool_results.is_empty())
    );
    Ok(events)
}

async fn persist_turn_finish_phase(
    store: &ObservationStore,
    interaction: &str,
    pending: &PendingTurnFinish,
    turn: &RunEvent,
    at: i64,
) -> anyhow::Result<Option<ObservationEvent>> {
    let write = store.persist_turn_finish(
        interaction,
        &pending.run_id,
        turn,
        at,
        Some((&pending.attempt, pending.at)),
    );
    super::attempt_usage::CONFIRMED_AT
        .scope(pending.confirmed_at, write)
        .await
}

const BATCH_COALESCE_WINDOW: Duration = Duration::from_millis(2);

// 只有已排满一大批时才延长持锁预算，不为凑大批增加空闲等待。
// 在命令间检查软上限；单次写入和最终提交仍不可拆分。
fn sqlite_batch_limits(backlog: usize) -> (usize, Duration) {
    const BUSY_BATCH: usize = 64;
    if backlog >= BUSY_BATCH {
        (BUSY_BATCH, Duration::from_millis(24))
    } else {
        (16, Duration::from_millis(4))
    }
}

fn is_batchable_command(command: &WriterCommand) -> bool {
    !matches!(
        command,
        WriterCommand::Purge { .. }
            | WriterCommand::FlushInteraction { .. }
            | WriterCommand::DrainTraces(_)
            | WriterCommand::Barrier(_)
            | WriterCommand::Shutdown(_)
    )
}

// 一个轮次会发送多个通知。PG 只合并 Turn 和 Attempt，单次收尾的额外
// 结算往返比即时更新更贵。SQLite 还合并 Run，同一请求内就可以折叠状态。
// 只看本批已有的写入，不为凑批等待；正文、诊断、空操作均不计数。
fn should_batch_usage<'a>(
    store: &ObservationStore,
    commands: impl Iterator<Item = &'a WriterCommand>,
) -> bool {
    let sqlite = matches!(store, ObservationStore::Sqlite(..));
    let minimum = if sqlite { 2 } else { 3 };
    commands
        .filter(|cmd| match cmd {
            WriterCommand::Event { event, .. } => match event {
                RunEvent::TargetAttemptStarted { .. } | RunEvent::TargetAttemptFinished { .. } => {
                    true
                }
                RunEvent::ModelTurnStarted { .. }
                | RunEvent::ModelTurnFinished { .. }
                | RunEvent::UsageConfirmed { .. }
                | RunEvent::RequestFailed { .. } => sqlite,
                _ => false,
            },
            WriterCommand::CommitTurnStart { .. } | WriterCommand::Finish { .. } => sqlite,
            _ => false,
        })
        .nth(minimum - 1)
        .is_some()
}

#[derive(Default)]
struct BatchPostCommit {
    events: Vec<ObservationEvent>,
    live_updates: Vec<ObservationUpdate>,
    retired_thinking: Vec<String>,
    admitted_runs: Vec<String>,
    touched_interactions: HashMap<String, i64>,
    first_usage_run: Option<String>,
    actions: Vec<DeferredTraceAction>,
}

struct PendingPromotion {
    owner: crate::flight_recorder::TraceOwner,
    reason: crate::flight_recorder::PromotionReason,
    failed_attempt_ids: Option<HashSet<String>>,
    domain: String,
    protocol: String,
    subject_name: String,
    summary: String,
    error_code: Option<String>,
    http_status: Option<u16>,
    terminal_reason: Option<String>,
    occurred_at: i64,
}

enum DeferredTraceAction {
    Drain(oneshot::Sender<()>),
    FlushActive(Vec<String>),
    FlushTrace {
        trace: crate::flight_recorder::FlightTraceHandle,
    },
    FinalizeTrace {
        run_id: Option<String>,
        interaction_id: Option<String>,
        trace: crate::flight_recorder::FlightTraceHandle,
        promotion: Option<Box<PendingPromotion>>,
    },
}

tokio::task_local! {
    static BATCH_POST_COMMIT: std::cell::RefCell<BatchPostCommit>;
}

fn emit_live(live: &super::live::LiveState, update: ObservationUpdate) {
    let mut update = Some(update);
    if BATCH_POST_COMMIT
        .try_with(|cell| {
            cell.borrow_mut()
                .live_updates
                .push(update.take().expect("live update"));
        })
        .is_ok()
    {
        return;
    }
    live.emit(update.expect("live update"));
}

async fn finalize_and_maybe_pin(
    store: &ObservationStore,
    flight_recorder: &crate::flight_recorder::FlightRecorderEngine,
    active_traces: &Mutex<HashMap<String, crate::flight_recorder::FlightTraceHandle>>,
    run_id: Option<String>,
    interaction_id: Option<String>,
    trace: crate::flight_recorder::FlightTraceHandle,
    promotion: Option<PendingPromotion>,
) {
    let _manifest = trace.finish().await;
    if let Some(promo) = promotion {
        let trace_id = trace.trace_id().to_owned();
        // Content Store 固化保护检查：凡未被当前 interaction 的 DB 行保护的摘要，回填到 pinned/cas。
        let mut unprotected_contents = HashMap::new();
        let content_refs = flight_recorder.content_refs_of(&trace_id).await;
        if !content_refs.is_empty() {
            let mut raw_digests = Vec::new();
            let mut hex_by_raw: Vec<([u8; 32], String)> = Vec::new();
            for content_ref in &content_refs {
                if let Some(raw) = super::bundle::decode_hex_32(&content_ref.digest_hex) {
                    raw_digests.push(raw);
                    hex_by_raw.push((raw, content_ref.digest_hex.clone()));
                }
            }
            if !raw_digests.is_empty() {
                let protected = match interaction_id.as_deref() {
                    Some(iid) => match store
                        .content_digests_protected_by_interaction(iid, &raw_digests)
                        .await
                    {
                        Ok(set) => set,
                        Err(error) => {
                            tracing::warn!(%trace_id, interaction_id = %iid, %error, "failed to check protected content digests; treating all as unprotected");
                            HashSet::new()
                        }
                    },
                    None => HashSet::new(),
                };
                let missing_raw: Vec<[u8; 32]> = hex_by_raw
                    .into_iter()
                    .filter(|(_, hex)| !protected.contains(hex))
                    .map(|(raw, _)| raw)
                    .collect();
                if !missing_raw.is_empty() {
                    match store.resolve_contents_by_digests(&missing_raw).await {
                        Ok(resolved) => unprotected_contents = resolved,
                        Err(error) => {
                            tracing::warn!(%trace_id, %error, "content ref backfill during pin failed");
                        }
                    }
                }
            }
        }
        let predecessor_trace_ids =
            if promo.reason == crate::flight_recorder::PromotionReason::FailedRequest {
                interaction_id
                    .as_deref()
                    .map(|iid| flight_recorder.recent_predecessor_traces(iid, &trace_id))
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
        let error_fingerprint = crate::flight_recorder::compute_error_fingerprint(
            &crate::flight_recorder::ErrorFingerprintInput {
                stage: promo.reason.as_str(),
                error_code: promo.error_code.as_deref().unwrap_or(""),
                domain_or_vendor: &promo.domain,
                protocol: &promo.protocol,
                http_status: promo.http_status,
                upstream_error_type: promo.terminal_reason.as_deref().unwrap_or(""),
            },
        );
        let linked_ops = trace.linked_ops();
        let req = crate::flight_recorder::PinRequest {
            trace_id: trace_id.clone(),
            owner: promo.owner,
            reason: promo.reason,
            pinned_at: promo.occurred_at,
            expires_at: None,
            runtime_snapshot: trace.runtime_snapshot(),
            error_fingerprint: Some(error_fingerprint),
            error_chain: Vec::new(),
            linked_ops,
            linked_run_id: run_id.clone(),
            subject_name: Some(promo.subject_name),
            summary_message: Some(promo.summary),
            http_status: promo.http_status,
            error_code: promo.error_code,
            failed_attempt_ids: promo.failed_attempt_ids,
            unprotected_contents,
            predecessor_trace_ids,
            provider_id_hint: None,
        };
        if let Err(error) = flight_recorder.pin_trace(req).await {
            tracing::warn!(%trace_id, %error, "flight recorder error promotion failed");
        }
    }
    if let Some(run_id) = run_id {
        active_traces.lock().remove(&run_id);
    }
}

// Writer 只保存展示，直接调用 ObservationStore 的导入/修订路径仍需自行结算。
tokio::task_local! { pub(super) static DISPLAY_ONLY: (); }

pub(super) fn spawn(
    days: super::partition::DayHints,
    deps: WriterDeps,
) -> (WriterSender, tokio::task::JoinHandle<()>) {
    let WriterDeps {
        attempt_usage_sink,
        model_rollup,
        store,
        flight_recorder,
        retention,
        updates,
        trace_sequence,
        active_traces,
        live,
        generation_chains,
    } = deps;
    #[cfg(feature = "test-support")]
    let capacity = std::env::var("STRAVIA_TEST_OBSERVATION_QUEUE_CAPACITY")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|capacity| (1..=QUEUE_CAPACITY).contains(capacity))
        .unwrap_or(QUEUE_CAPACITY);
    #[cfg(not(feature = "test-support"))]
    let capacity = QUEUE_CAPACITY;
    #[cfg(feature = "test-support")]
    let mut queue_hold = TestQueueHold::new();
    let (tx, mut rx) = WriterSender::channel(capacity);
    let queued = tx.usage.clone();
    let (traces, trace_worker) = trace_queue::TraceQueue::spawn(
        store.clone(),
        flight_recorder,
        active_traces.clone(),
        days.clone(),
    );
    let run = async move {
        let mut attribution =
            RunAttribution::new(ObservationEvidence::new(store.clone(), generation_chains));
        // Volatile previews may be coalesced for live subscribers only. Durable
        // diagnostic content arrives separately at canonical item boundaries.
        let mut receive_order = 0_u64;
        let mut pending_text = TextBuffer {
            thinking: thinking::Thinking::default(),
            retained_bytes: 0,
            blocks: HashMap::new(),
            live: Arc::clone(&live),
        };
        let mut terminal_facts: HashMap<String, (Option<DeliveryOutcome>, bool)> = HashMap::new();
        let mut replayed_tool_results = HashSet::new();
        let mut failed_attempts_by_run: HashMap<String, HashSet<String>> = HashMap::new();
        let mut run_terminal_meta: HashMap<String, (String, bool, Option<String>)> = HashMap::new();
        let mut rejected_outcomes: HashMap<String, (RejectedOutcome, String)> = HashMap::new();
        let mut interval = tokio::time::interval(Duration::from_millis(100));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut deferred = None;
        let mut pending_batch: std::collections::VecDeque<(WriterCommand, PerfContext)> =
            std::collections::VecDeque::new();
        let mut batch_queue = std::collections::VecDeque::new();
        let mut maintenance = tokio::time::Instant::now();
        let mut model_dirty = false;
        let mut next_live_publish = tokio::time::Instant::now() + Duration::from_millis(100);
        // A discarded stats-bearing transaction cannot be declared summarized by a later barrier.
        // Keep cleanup blocked for this runtime; ordinary diagnostic gaps do not set this state.
        let mut failures = PersistFailures::default();
        let mut orphans = OrphanUsage::default();
        let mut phases = PhaseBuffers {
            turns: HashMap::new(),
            finishes: HashMap::new(),
            completions: HashMap::new(),
        };
        let context = WriterContext {
            store: &store,
            updates: &updates,
            trace_sequence: trace_sequence.as_ref(),
            live: live.as_ref(),
        };
        loop {
            // Deferred batches bypass select!, so check the fixed deadline on
            // every writer turn as well as waking the idle writer with interval.
            if tokio::time::Instant::now() >= next_live_publish {
                pending_text.publish_live();
                next_live_publish = tokio::time::Instant::now() + Duration::from_millis(100);
            }
            // 仅重试缺失标记及可重算的覆盖，不重放发现，避免重复计数。
            let mut gap_projection_failed = false;
            for (interaction_id, occurred_at) in std::mem::take(&mut failures.gaps) {
                if retention.deadline(occurred_at) <= now() {
                    continue;
                }
                let persisted = match store.mark_observation_gap(&interaction_id).await {
                    Ok(persisted) => persisted,
                    Err(error) => {
                        gap_projection_failed = true;
                        tracing::debug!(%interaction_id, cause=%redacted_persist_cause(&error), "failed to refresh observation gap recovery coverage");
                        false
                    }
                };
                if !persisted {
                    failures.gaps.insert(interaction_id, occurred_at);
                }
            }
            let command = if let Some(next) = pending_batch.pop_front() {
                Some(next)
            } else if deferred.is_some() {
                deferred.take()
            } else {
                tokio::select! {
                    _ = tokio::time::sleep_until(next_live_publish) => {
                        pending_text.publish_live();
                        next_live_publish = tokio::time::Instant::now() + Duration::from_millis(100);
                        continue;
                    },
                    _ = interval.tick() => {
                        // 在已有的空闲维护点合并一次通知。仅成功提交的结算触发，不逐请求抢写租约。
                        if model_dirty && rx.len() == 0 {
                            model_dirty = false;
                            model_rollup.notify_one();
                        }
                        attribution.sweep(now());
                        if maintenance.elapsed() < Duration::from_secs(2) { continue; }
                        maintenance = tokio::time::Instant::now();
                        queue_active_traces(&traces, &attribution, &active_traces, None).await;
                        continue;
                    },
                    command = async {
                        #[cfg(feature = "test-support")]
                        { queue_hold.recv(&mut rx).await }
                        #[cfg(not(feature = "test-support"))]
                        { rx.recv().await }
                    } => command.map(CommandEnvelope::dequeue),
                }
            };
            let in_batch = command
                .as_ref()
                .is_some_and(|(cmd, _)| is_batchable_command(cmd));
            let (batch_limit, hold_limit) = if in_batch {
                // 合包后槽数不再代表工作量。已从接收端移出的剩余命令不再持有队列租约。
                let backlog = pending_batch.len() + queued.items() as usize;
                match &store {
                    ObservationStore::Sqlite(..) => sqlite_batch_limits(backlog),
                    // 单个有序提交点：不按 Run 分片，以免较大 sequence 先提交使游标越过早期事件。
                    // 积压时按已有工作量摊薄事务与结算成本，不额外等候，仍受同一持锁时限约束。
                    ObservationStore::Postgres(..) if backlog >= 64 => {
                        (backlog.min(256), Duration::from_millis(96))
                    }
                    ObservationStore::Postgres(..) => (16, Duration::from_millis(20)),
                }
            } else {
                (1, Duration::ZERO)
            };
            batch_queue.reserve(batch_limit);
            if in_batch {
                let first = command.expect("batchable command");
                let should_coalesce = {
                    let non_text = !matches!(first.0, WriterCommand::Text { .. });
                    #[cfg(feature = "test-support")]
                    {
                        non_text && queue_hold.listener.is_none()
                    }
                    #[cfg(not(feature = "test-support"))]
                    {
                        non_text
                    }
                };
                let mut saw_flush_trigger = matches!(
                    first.0,
                    WriterCommand::Finish { .. } | WriterCommand::Reject { .. }
                );
                batch_queue.push_back(Some(first));
                while batch_queue.len() < batch_limit {
                    let Some((cmd, ctx)) = pending_batch.pop_front() else {
                        break;
                    };
                    saw_flush_trigger |= matches!(
                        cmd,
                        WriterCommand::Finish { .. } | WriterCommand::Reject { .. }
                    );
                    batch_queue.push_back(Some((cmd, ctx)));
                }
                let queue_held = {
                    #[cfg(feature = "test-support")]
                    {
                        queue_hold.held.is_some()
                    }
                    #[cfg(not(feature = "test-support"))]
                    {
                        false
                    }
                };
                if !queue_held && pending_batch.is_empty() && deferred.is_none() {
                    while batch_queue.len() < batch_limit {
                        match rx.try_recv().map(CommandEnvelope::dequeue) {
                            Ok((cmd, ctx)) if is_batchable_command(&cmd) => {
                                saw_flush_trigger |= matches!(
                                    cmd,
                                    WriterCommand::Finish { .. } | WriterCommand::Reject { .. }
                                );
                                batch_queue.push_back(Some((cmd, ctx)));
                            }
                            Ok(other) => {
                                deferred = Some(other);
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                }
                if should_coalesce
                    && !saw_flush_trigger
                    && deferred.is_none()
                    && pending_batch.is_empty()
                    && batch_queue.len() < batch_limit
                {
                    let deadline = tokio::time::Instant::now() + BATCH_COALESCE_WINDOW;
                    while batch_queue.len() < batch_limit {
                        tokio::select! {
                            biased;
                            next = rx.recv() => {
                                let Some(env) = next else {
                                    break;
                                };
                                let (cmd, ctx) = env.dequeue();
                                if !is_batchable_command(&cmd) {
                                    deferred = Some((cmd, ctx));
                                    break;
                                }
                                let is_trigger = matches!(
                                    cmd,
                                    WriterCommand::Finish { .. } | WriterCommand::Reject { .. }
                                );
                                batch_queue.push_back(Some((cmd, ctx)));
                                if is_trigger {
                                    while batch_queue.len() < batch_limit {
                                        match rx.try_recv().map(CommandEnvelope::dequeue) {
                                            Ok((cmd, ctx)) if is_batchable_command(&cmd) => {
                                                batch_queue.push_back(Some((cmd, ctx)));
                                            }
                                            Ok(other) => {
                                                deferred = Some(other);
                                                break;
                                            }
                                            Err(_) => break,
                                        }
                                    }
                                    break;
                                }
                            }
                            _ = tokio::time::sleep_until(deadline) => break,
                        }
                    }
                }
            } else {
                batch_queue.push_back(command);
            }
            let batch_usage = in_batch
                && should_batch_usage(&store, batch_queue.iter().flatten().map(|(cmd, _)| cmd));
            // 缺口提交前不发布展示值，也不能让后续缓冲终态读取未提交的确认。
            let mut staged_orphan = None;
            let run_batch = async {
                let mut should_stop = false;
                let mut processed = 0_usize;
                while !batch_queue.is_empty() {
                    if in_batch && processed > 0 && store.batch_hold_exceeded(hold_limit) {
                        break;
                    }
                    let Some(command) = batch_queue.pop_front() else {
                        break;
                    };
                    processed += 1;
                    let (command, perf_context) = command
                        .map_or((None, PerfContext::default()), |(command, context)| {
                            (Some(command), context)
                        });
                    let processing = tracing::info_span!(
                        target: "stravia::perf", "observation.command.process",
                        causal_parent_id = perf_context.span_id(),
                        causal_epoch = perf_context.epoch(),
                        command_kind = command_kind(command.as_ref())
                    );
                    let stop = async {
            let mut command = match command {
                Some(WriterCommand::AfterOverflow { run_id, event, occurred_at }) => {
                    // 命令可能被分到下一批，但确认绝不会越过缺口。
                    batch_queue.push_front(Some((WriterCommand::Event {
                        run_id: run_id.clone(), event, occurred_at,
                    }, perf_context)));
                    Some(WriterCommand::Event {
                        run_id, event: RunEvent::ObservationGap { reason: "writer_overflow".into() }, occurred_at,
                    })
                }
                Some(WriterCommand::Text { run_id, event, .. }) => {
                    let mut text = event.lock();
                    let Some(event) = text.event.take() else {
                        return false;
                    };
                    let occurred_at = text.occurred_at;
                    Some(WriterCommand::Event {
                        run_id,
                        event,
                        occurred_at,
                    })
                }
                command => command,
            };
            match &mut command {
                Some(WriterCommand::Event { run_id, event: RunEvent::TargetAttemptFinished { attempt_id, usage, .. }, .. }) => orphans.merge(run_id, attempt_id, usage),
                Some(WriterCommand::Finish { run_id, .. } | WriterCommand::Finalize { run_id: Some(run_id), .. }) => orphans.clear(run_id),
                _ => {}
            }
            // 规范项可能出现在 attempt 与 turn 结束之间。暂存它不应拆开同一轮的结算。
            let command = match command {
                Some(WriterCommand::Event { run_id, event: event @ RunEvent::ModelThinking { .. }, occurred_at })
                    if !run_terminal_meta.contains_key(&run_id) => {
                    if let Some(interaction) = attribution.interaction_for_run(&run_id) {
                        receive_order += 1;
                        if !pending_text.stage_thinking(interaction, &run_id, event, occurred_at, receive_order) {
                            failures.gaps.insert(interaction.to_owned(), occurred_at);
                            live.emit(ObservationUpdate::LiveGap {
                                interaction_id: interaction.into(), run_id: run_id.clone(), reason: "thinking_capacity".into(),
                            });
                            failures.run_has_gap.insert(run_id);
                        }
                    }
                    return false;
                }
                Some(WriterCommand::Event { run_id, event: RunEvent::ModelThinkingFinished { .. }, .. }) => {
                    flush_one(&mut pending_text, &run_id);
                    return false;
                }
                // 纯投影信号只参与 Run 收尾，无需组批、查询或分配事件序号。
                Some(WriterCommand::Event { run_id, event: RunEvent::ClientOutputCommitted, .. }) => {
                    attribution.output_committed(&run_id);
                    terminal_facts.entry(run_id).or_default().1 = true;
                    return false;
                }
                Some(WriterCommand::Event { run_id, event: RunEvent::DeliveryFinished { status, reason }, occurred_at }) => {
                    flush_one(&mut pending_text, &run_id);
                    terminal_facts.entry(run_id).or_default().0 = Some(DeliveryOutcome {
                        completed_at: (status == "delivered").then_some(occurred_at), status, reason,
                    });
                    return false;
                }
                other => other,
            };
            if let Some(WriterCommand::Event {
                run_id, event: RunEvent::UsageConfirmed { model_turn_id, attempt_id, usage }, ..
            }) = &command
                && !phases.finishes.contains_key(run_id)
                && confirmed_by_queued_finish(run_id, model_turn_id, attempt_id, usage, &batch_queue)
            {
                return false;
            }
            // 轮次开始：Turn 开始、凭据映射、首个 attempt、输入与工具结果在 attempt 开始时一次落盘。
            let command = match command {
                Some(WriterCommand::Event {
                    run_id,
                    event,
                    occurred_at,
                }) if phases.turns.contains_key(&run_id) => {
                    let mut turn = phases.turns.remove(&run_id).expect("pending turn");
                    match event {
                        RunEvent::TargetAttemptStarted { .. } => {
                            turn.attempt = Some((event, occurred_at));
                            if let Some(interaction) = attribution.interaction_for_run(&run_id) {
                                let interaction = interaction.to_owned();
                                match persist_turn_start_phase(&store, &interaction, turn).await {
                                    Ok(events) => {
                                        for event in events {
                                            publish(&updates, &trace_sequence, event);
                                        }
                                    }
                                    Err(error) => {
                                        failures.lose_usage(interaction, occurred_at, &run_id, "turn_start", &error);
                                        tracing::warn!(%run_id, cause=%redacted_persist_cause(&error), "turn start persistence failed");
                                    }
                                }
                            }
                            return false;
                        }
                        event if is_turn_leading(&event) => {
                            turn.leading.push((event, occurred_at));
                            phases.turns.insert(run_id.clone(), turn);
                            return false;
                        }
                        // 其余事件（正文块、工具结果、Turn 结束等）需要各自的块/引用写入路径，
                        // 不能当作开始事务里的普通前置行：先把没有 attempt 的 Turn 开始落盘，
                        // 再让该事件走常规路径。
                        event => {
                            phases.turns.insert(run_id.clone(), turn);
                            commit_buffered_phases(
                                &context,
                                &attribution,
                                &mut failures,
                                &mut phases,
                                        |id| id == run_id,
                                occurred_at,
                            )
                            .await;
                            Some(WriterCommand::Event {
                                run_id,
                                event,
                                occurred_at,
                            })
                        }
                    }
                }
                Some(WriterCommand::Event {
                    run_id,
                    event,
                    occurred_at,
                }) if matches!(event, RunEvent::ModelTurnStarted { .. })
                    && !phases.turns.contains_key(&run_id) =>
                {
                    let key = run_id.clone();
                    phases.turns.insert(key, PendingTurn {
                        run_id,
                        turn: event,
                        at: occurred_at,
                        attempt: None,
                        input: None,
                        tool_results: Vec::new(),
                        tools_first: false,
                        leading: Vec::new(),
                    });
                    return false;
                }
                Some(WriterCommand::UserInput {
                    run_id,
                    units,
                    occurred_at,
                }) if phases.turns.contains_key(&run_id)
                    && attribution.has_new_user(&run_id) =>
                {
                    let mut turn = phases.turns.remove(&run_id).expect("pending turn");
                    turn.input = Some((units, occurred_at));
                    phases.turns.insert(run_id.clone(), turn);
                    return false;
                }
                Some(WriterCommand::ClientToolResults {
                    run_id,
                    events,
                    occurred_at,
                }) if phases.turns.contains_key(&run_id) => {
                    if replayed_tool_results.remove(&run_id) {
                        return false;
                    }
                    let Some(interaction) = attribution.interaction_for_run(&run_id) else {
                        return false;
                    };
                    match store
                        .filter_client_tool_results(interaction, &run_id, events, occurred_at)
                        .await
                    {
                        Ok(events) => {
                            let mut turn = phases.turns.remove(&run_id).expect("pending turn");
                            if turn.tool_results.is_empty() && turn.input.is_none() {
                                turn.tools_first = true;
                            }
                            turn.tool_results
                                .extend(events.into_iter().map(|event| (event, occurred_at)));
                            phases.turns.insert(run_id.clone(), turn);
                        }
                        Err(error) => {
                            failures.gaps.insert(interaction.to_owned(), occurred_at);
                            tracing::warn!(%run_id, cause=%redacted_persist_cause(&error), "client tool result persistence failed");
                        }
                    }
                    return false;
                }
                Some(WriterCommand::Event {
                    run_id,
                    event,
                    occurred_at,
                }) if phases.finishes.contains_key(&run_id) => {
                    let mut finish = phases.finishes.remove(&run_id).expect("pending finish");
                    match event {
                        RunEvent::UsageConfirmed {
                            attempt_id, usage, ..
                        } if finish.attempt_id.as_deref() == Some(attempt_id.as_str()) => {
                            finish.merge_usage(&usage);
                            finish.confirmed_at = finish.confirmed_at.max(occurred_at);
                            phases.finishes.insert(run_id.clone(), finish);
                            return false;
                        }
                        RunEvent::ModelTurnFinished {
                            ref model_turn_id,
                            ..
                        } if &finish.model_turn_id == model_turn_id => {
                            if let Some(interaction) = attribution.interaction_for_run(&run_id) {
                                let interaction = interaction.to_owned();
                                match persist_turn_finish_phase(
                                    &store,
                                    &interaction,
                                    &finish,
                                    &event,
                                    occurred_at,
                                )
                                .await
                                {
                                    Ok(Some(event)) => {
                                        publish(&updates, &trace_sequence, event);
                                    }
                                    Ok(None) => {}
                                    Err(error) => {
                                        Box::pin(PendingTurnFinish::preserve_usage(&store, &interaction, &run_id, &finish.attempt, finish.confirmed_at, &updates, &trace_sequence)).await;
                                        failures.lose_usage(interaction, occurred_at, &run_id, "turn_finish", &error);
                                        tracing::warn!(%run_id, cause=%redacted_persist_cause(&error), "turn finish persistence failed");
                                    }
                                }
                            }
                            return false;
                        }
                        // 请求失败只回填 Run 的失败列，不携带 attrs；先于 Turn 结束行落盘，
                        // 缓冲的 attempt 结束仍并入随后的 Turn 结束行，不被它打断。
                        event @ RunEvent::RequestFailed { .. } => {
                            if let Some(interaction) = attribution.interaction_for_run(&run_id) {
                                let interaction = interaction.to_owned();
                                match store
                                    .persist_run_events(
                                        &interaction,
                                        &run_id,
                                        &[(event, None, occurred_at)],
                                    )
                                    .await
                                {
                                    Ok(events) => {
                                        for event in events {
                                            publish(&updates, &trace_sequence, event);
                                        }
                                    }
                                    Err(error) => {
                                        failures.lose_usage(interaction, occurred_at, &run_id, "request_failure", &error);
                                        tracing::warn!(%run_id, cause=%redacted_persist_cause(&error), "request failure persistence failed");
                                    }
                                }
                            }
                            phases.finishes.insert(run_id.clone(), finish);
                            return false;
                        }
                        // 与 Turn/attempt 生命周期无关的客户端交付与诊断事件：先于合并后的
                        // Turn 结束行落盘，缓冲的 attempt 结束继续等待 Turn 结束。
                        event if is_turn_independent(&event) => {
                            phases.finishes.insert(run_id.clone(), finish);
                            Some(WriterCommand::Event {
                                run_id,
                                event,
                                occurred_at,
                            })
                        }
                        event => {
                            if let Some(interaction) = attribution.interaction_for_run(&run_id) {
                                let interaction = interaction.to_owned();
                                let at = finish.at;
                                match Box::pin(finish.persist_alone(&store, &interaction, &updates, &trace_sequence)).await
                                {
                                    Ok(events) => {
                                        for event in events {
                                            publish(&updates, &trace_sequence, event);
                                        }
                                    }
                                    Err(error) => {
                                        failures.lose_usage(interaction, at, &run_id, "attempt_finish", &error);
                                        tracing::warn!(%run_id, cause=%redacted_persist_cause(&error), "attempt finish persistence failed");
                                    }
                                }
                            }
                            Some(WriterCommand::Event {
                                run_id,
                                event,
                                occurred_at,
                            })
                        }
                    }
                }
                Some(WriterCommand::Event {
                    run_id,
                    event,
                    occurred_at,
                }) if matches!(event, RunEvent::TargetAttemptFinished { .. })
                    && !phases.finishes.contains_key(&run_id) =>
                {
                    let (model_turn_id, attempt_id) = match &event {
                        RunEvent::TargetAttemptFinished {
                            model_turn_id,
                            attempt_id,
                            status,
                            ..
                        } => {
                            if status != "completed" {
                                failed_attempts_by_run
                                    .entry(run_id.clone())
                                    .or_default()
                                    .insert(attempt_id.clone());
                            }
                            (model_turn_id.clone(), Some(attempt_id.clone()))
                        }
                        _ => unreachable!("guarded target attempt finish"),
                    };
                    phases.finishes.insert(run_id.clone(), PendingTurnFinish {
                        run_id,
                        model_turn_id,
                        attempt_id,
                        attempt: event,
                        at: occurred_at,
                        confirmed_at: occurred_at,
                    });
                    return false;
                }
                command => command,
            };
            if !matches!(
                &command,
                Some(WriterCommand::Event {
                    event: RunEvent::ClientVisibleContentDelta { .. }
                        | RunEvent::ModelThinkingDelta { .. },
                    ..
                })
            ) {
                attribution.sweep(now());
            }
            if let Some(WriterCommand::Finalize {
                run_id: Some(run_id),
                ..
            }) = &command
            {
                flush_one(&mut pending_text, run_id);
            }
            match command {
                Some(WriterCommand::ClearTail) => attribution.clear_tail(),
                Some(WriterCommand::ClientDisconnected { runs, occurred_at }) => {
                    commit_buffered_completions(
                        &context,
                        &attribution,
                        &mut failures,
                        &mut phases,
                        |_, _| true,
                    )
                    .await;
                    for run_id in runs {
                        match store.disconnect_waiting_client(&run_id, occurred_at).await {
                            Ok(Some(event)) => publish(&updates, &trace_sequence, event),
                            Ok(None) => {}
                            Err(error) => {
                                if let Some(interaction) = attribution.interaction_for_run(&run_id)
                                {
                                    failures.gaps.insert(interaction.to_owned(), occurred_at);
                                }
                                tracing::warn!(%run_id, cause=%redacted_persist_cause(&error), "client disconnect persistence failed");
                            }
                        }
                    }
                }
                Some(WriterCommand::ClientToolResults {
                    run_id,
                    events,
                    occurred_at,
                }) => {
                    if replayed_tool_results.remove(&run_id) {
                        return false;
                    }
                    let Some(interaction) = attribution.interaction_for_run(&run_id) else {
                        return false;
                    };
                    let at = occurred_at;
                    let result = async {
                        let events = store
                            .filter_client_tool_results(interaction, &run_id, events, at)
                            .await?;
                        let events: Vec<_> = events.into_iter().map(|event| (event, at)).collect();
                        for chunk in events.chunks(TOOL_RESULT_BATCH) {
                            if let Some(event) = store
                                .persist_tool_results(interaction, &run_id, chunk)
                                .await?
                            {
                                publish(&updates, &trace_sequence, event);
                            }
                        }
                        Ok::<_, anyhow::Error>(())
                    }
                    .await;
                    if let Err(error) = result {
                        failures.gaps.insert(interaction.to_owned(), at);
                        // SQL errors may include result bind values; never log payloads.
                        tracing::warn!(%run_id, cause=%redacted_persist_cause(&error), "client tool result persistence failed");
                    }
                }
                Some(WriterCommand::CommitTurnStart {
                    run_id,
                    occurred_at,
                }) => {
                    commit_buffered_phases(
                        &context,
                        &attribution,
                        &mut failures,
                        &mut phases,
                        |id| id == run_id,
                        occurred_at,
                    )
                    .await;
                }
                Some(WriterCommand::UserInput {
                    run_id,
                    units,
                    occurred_at,
                }) => {
                    if !attribution.has_new_user(&run_id) {
                        return false;
                    }
                    let Some(interaction) = attribution.interaction_for_run(&run_id) else {
                        return false;
                    };
                    let at = occurred_at;
                    match store
                        .persist_user_input(interaction, &run_id, &units, at)
                        .await
                    {
                        Ok(Some(event)) => {
                            publish(&updates, &trace_sequence, event);
                        }
                        Ok(None) => {}
                        Err(error) => {
                            // Never include SQL bind values or input text in diagnostics.
                            tracing::warn!(%run_id, cause=%redacted_persist_cause(&error), "user input persistence failed");
                            failures.gaps.insert(interaction.to_owned(), at);
                        }
                    }
                }
                Some(WriterCommand::Purge {
                    expired_before,
                    reset,
                    day,
                    done,
                }) => {
                    commit_buffered_completions(
                        &context,
                        &attribution,
                        &mut failures,
                        &mut phases,
                        |_, _| true,
                    )
                    .await;
                    traces.drain().await;
                    if let Err(error) = ensure_usage_complete(failures.incomplete_usage || gap_projection_failed) {
                        let _ = done.send(Err(error));
                        return false;
                    }
                    let result = async {
                        let (removed, counts, has_more) = match expired_before {
                            Some(at) => {
                                let batch = if let Some((maintainer, day)) = &day {
                                    let cutoff = chrono::DateTime::from_timestamp_millis(at)
                                        .ok_or_else(|| anyhow::anyhow!("invalid retention cutoff"))?;
                                    let (removed_interactions, removed_rejections) = maintainer
                                        .drop_history_day(*day, cutoff, crate::pg18::retention::DAY_DDL_BUDGET).await?.unwrap_or_default();
                                    super::retention::RetentionBatch { removed_interactions, removed_rejections, has_more: false }
                                } else {
                                    store.purge_expired_batch(at).await?
                                };
                                let counts = ClearHistoryResult {
                                    deleted_interactions: batch.removed_interactions.len() as u64,
                                    deleted_rejections: batch.removed_rejections,
                                    skipped_active: 0,
                                };
                                (batch.removed_interactions, counts, batch.has_more)
                            }
                            None => {
                                let (removed, counts) = store.purge_clear_rows().await?;
                                (removed, counts, false)
                            }
                        };
                        // 每批提交后立即失效；续批由调用方重新排队，不能独占 writer。
                        live.invalidate(&removed);
                        if !removed.is_empty() || expired_before.is_none() {
                            reset.pending.store(true, Ordering::Release);
                        }
                        attribution.forget_interactions(&removed);
                        failures.gaps.retain(|interaction, _| !removed.contains(interaction));
                        let retained = |run: &str| attribution.interaction_for_run(run).is_some();
                        pending_text.retain(retained);
                        pending_text.thinking.retain(retained);
                        failures.run_has_gap.retain(|run| retained(run));
                        orphans.retain(retained);
                        if expired_before.is_none() {
                            attribution.clear_tail();
                            store.remove_orphan_manifests().await?;
                        }
                        if !has_more && expired_before.is_some() && day.is_none() {
                            store.remove_orphan_manifests().await?;
                        }
                        Ok::<_, anyhow::Error>(PurgeProgress {
                            counts,
                            has_more,
                        })
                    }
                    .await;
                    drop(reset);
                    let _ = done.send(result);
                }
                Some(WriterCommand::ClientCompletion {
                    run_id,
                    principal,
                    window,
                    delivered_at,
                    waiting_client,
                }) => {
                    let expiry = retention.deadline(delivered_at);
                    let Some(interaction) = attribution.interaction_for_run(&run_id) else {
                        return false;
                    };
                    // 客户端生命周期不依赖尾窗口或工具关联证据是否可捕获。交付结算与尾源
                    // 先缓冲，随 Run 收尾事务一并提交；其间任何会读取持久尾源的命令
                    // （准入、屏障等）都会先把它单独落盘。
                    let pending_tool_ids = window
                        .as_ref()
                        .and_then(super::tail::Window::pending_tool_ids)
                        .unwrap_or_default();
                    let delivered_markers = window
                        .as_ref()
                        .map(|window| window.delivered_markers().to_vec())
                        .unwrap_or_default();
                    let tail = window
                        .as_ref()
                        .and_then(super::tail::Window::last_hash_hex)
                        .map(|last_unit_hash| PendingTail {
                            last_unit_hash,
                            pending_tool_ids,
                            delivered_markers,
                            expires_at: expiry,
                        });
                    phases.completions.insert(
                        run_id.clone(),
                        PendingCompletion {
                            principal: principal.clone(),
                            delivered_at,
                            waiting_client,
                            tail,
                        },
                    );
                    if let Some(window) = window {
                        attribution.insert_tail_source(
                            run_id,
                            window,
                            expiry,
                            principal,
                            interaction.to_owned(),
                        );
                    }
                }
                Some(WriterCommand::Admit(payload)) => {
                    let AdmitPayload {
                        start,
                        mut facts,
                        received_at,
                        occurred_at,
                        metadata,
                        debug_enabled,
                        trace,
                        interaction_id,
                    } = *payload;
                    let now = occurred_at;
                    // 无关准入不再强制前一批交付单独结算，保留与 Finish 合并的机会。
                    // 若大量交付等待收尾，按现有压力边界主动释放积压，不延长等待。
                    if !phases.completions.is_empty() {
                        let drain = phases.completions.len() >= QUEUE_PRESSURE as usize;
                        let dependent = attribution.receipt_dependency(
                            metadata.project_id.as_deref(), &start, &facts,
                        );
                        commit_buffered_completions(
                            &context,
                            &attribution,
                            &mut failures,
                            &mut phases,
                            |run, receipt| drain || (receipt.principal == start.principal && dependent(run, receipt.write().tail)),
                        )
                        .await;
                    }
                    // Run Attribution owns the placement decision end to end; the
                    // writer only persists the outcome and publishes it.
                    let mut decision = attribution
                        .admit(metadata.project_id.as_deref(), &start, &mut facts, received_at, now)
                        .await;
                    // 分叉会中断父交互中所有仍活跃的 Run，包括未命中本次尾指纹的同级 Run。
                    if decision.interrupt_parent
                        && let Some(parent) = decision.parent_interaction_id.as_deref()
                        && !phases.completions.is_empty()
                    {
                        commit_buffered_completions(
                            &context,
                            &attribution,
                            &mut failures,
                            &mut phases,
                            |run, _| attribution.interaction_for_run(run) == Some(parent),
                        )
                        .await;
                    }
                    drop(interaction_id.send_replace(Some(decision.interaction_id.clone())));
                    if decision.fingerprint_gap
                        && let Some(trace) = &trace
                    {
                        trace.mark_partial("observation_gap", false);
                    }
                    if let Some(error) = &decision.parent_evidence_error {
                        tracing::warn!(run_id=%start.id, %error, "observation parent lookup failed");
                    }
                    // 无关请求不应切碎活跃流；只刷新可能被本次准入中断的父链。
                    let affected: Vec<_> = pending_text
                        .blocks
                        .keys()
                        .filter(|run| {
                            decision.parent_run_id.as_deref() == Some(run.as_str())
                                || decision
                                    .parent_interaction_id
                                    .as_deref()
                                    .is_some_and(|parent| {
                                        attribution.interaction_for_run(run) == Some(parent)
                                    })
                        })
                        .cloned()
                        .collect();
                    for run in affected {
                        flush_one(&mut pending_text, &run);
                    }
                    let expires = retention.deadline(now);
                    if decision.replayed_client_tool_results {
                        replayed_tool_results.insert(start.id.clone());
                    }
                    // 缺口与尾源诊断是准入的随附事件：与 `run_admitted` 同一事务提交，
                    // 其写入失败不回滚准入（可选诊断不得拖垮用量事实）。
                    let requests_parent_gap = decision.grouping_reason == "unmatched_parent"
                        || decision.parent_evidence_error.is_some();
                    let mut follow_ups = Vec::with_capacity(2);
                    if requests_parent_gap {
                        follow_ups.push(RunEvent::ObservationGap {
                            reason: "generation_parent_observation_unavailable".into(),
                        });
                    }
                    follow_ups.extend(decision.diagnostic_event.take());
                    match store
                        .admit_assigned(Admission {
                            start: &start,
                            metadata: Some(&metadata),
                            interaction_id: &decision.interaction_id,
                            generation_root_id: facts.generation_root_id.as_deref(),
                            generation_parent_id: facts.generation_parent_id.as_deref(),
                            has_new_user: decision.has_new_user,
                            ingress_received_at: decision.ingress_received_at,
                            parent_run_id: decision.parent_run_id.as_deref(),
                            parent_interaction_id: decision.parent_interaction_id.as_deref(),
                            debug_enabled,
                            inferred_retry: decision.inferred_retry,
                            grouping_reason: decision.grouping_reason,
                            diagnostic_source_run_id: decision.diagnostic_source_run_id.as_deref(),
                            interrupt_parent: decision.interrupt_parent,
                            follow_ups: &follow_ups,
                            now,
                        })
                        .await
                    {
                        Ok(admitted) => {
                            if in_batch {
                                let _ = BATCH_POST_COMMIT.try_with(|cell| {
                                    cell.borrow_mut().admitted_runs.push(start.id.clone());
                                });
                            }
                            if let Some(input) = decision.received_input.take() {
                                attribution.cache_received_input(start.id.clone(), input, expires);
                            }
                            if let Some(trace) = trace {
                                trace.update_owner(
                                    crate::flight_recorder::TraceOwner::InferenceRun {
                                        interaction_id: Some(decision.interaction_id.clone()),
                                        run_id: start.id.clone(),
                                    },
                                );
                                trace.record_checkpoint(
                                    None,
                                    None,
                                    crate::flight_recorder::DecisionCheckpoint::Attribution {
                                        matched_rule: decision.grouping_reason.to_owned(),
                                        parent_run_id: decision.parent_run_id.clone(),
                                        interaction_id: Some(decision.interaction_id.clone()),
                                        rejected_candidates: Vec::new(),
                                    },
                                );
                            }
                            publish(&updates, &trace_sequence, admitted.event);
                            for event in admitted.follow_ups {
                                publish(&updates, &trace_sequence, event);
                            }
                            if let Some(error) = admitted.follow_up_failure {
                                // 父缺口未能随准入落库时交给缺口重试；尾源诊断只是附加信息，丢弃即可。
                                if requests_parent_gap {
                                    failures.gaps.insert(decision.interaction_id.clone(), now);
                                }
                                tracing::warn!(run_id=%start.id, %error, "admission follow-up observation persistence failed");
                            }
                        }
                        Err(error) => {
                            attribution.abandon_admission(&start.id);
                            replayed_tool_results.remove(&start.id);
                            failures.latch(&start.id, "admission", &error);
                            tracing::warn!(run_id=%start.id, cause=%redacted_persist_cause(&error), "observation admission persistence failed")
                        }
                    }
                }
                Some(WriterCommand::Event {
                    run_id,
                    event:
                        event @ (RunEvent::ClientVisibleContentDelta { .. }
                        | RunEvent::ModelThinkingDelta { .. }),
                    occurred_at,
                }) => {
                    let Some(interaction) =
                        attribution.interaction_for_run(&run_id).map(str::to_owned)
                    else {
                        return false;
                    };
                    let mut event = event;
                    receive_order += 1;

                    let id = delta_block_id(&event, &run_id);
                    let part_index = delta_part_index(&event);
                    let incoming = std::mem::take(text_mut(&mut event).expect("text event"));
                    let retained_bytes = pending_text.retained_bytes;
                    let block = pending_text.blocks.entry(id).or_insert_with(|| {
                        let mut block = TextBlock::new(
                            event,
                            interaction.clone(),
                            run_id.clone(),
                            occurred_at,
                        );
                        block.receive_order = Some(receive_order);
                        block
                    });
                    if block.overflowed {
                        // Canonical close is persisted independently; a capacity
                        // gap must not resurrect an incomplete volatile block.
                        return false;
                    }
                    let previous_bytes = block.allocated_bytes;
                    let growth_headroom = match &block.event {
                        RunEvent::ClientVisibleContentDelta { text, .. }
                        | RunEvent::ModelThinkingDelta { text, .. } => {
                            text.capacity().saturating_mul(2)
                        }
                        _ => 0,
                    };
                    if retained_bytes
                        .saturating_add(growth_headroom)
                        .saturating_add(incoming.len().saturating_mul(4))
                        > 8 * 1024 * 1024
                    {
                        block.overflowed = true;
                        block.parts.clear();
                        block.allocated_bytes = 0;
                        *text_mut(&mut block.event).expect("text block") = String::new();
                        block.revision += 1;
                    } else {
                        let ordered_append = block
                            .parts
                            .keys()
                            .next_back()
                            .is_none_or(|last| part_index >= *last);
                        block.append_part(part_index, &incoming);
                        if block.revision == 1 || !ordered_append {
                            if !pending_text.live.replace(block.live()) {
                                block.overflowed = true;
                            }
                        } else if !pending_text
                            .live
                            .append(&block.id, &incoming, block.revision)
                        {
                            block.overflowed = true;
                        }
                    }
                    pending_text.retained_bytes =
                        retained_bytes - previous_bytes + block.allocated_bytes;
                    if block.published == 0 || block.overflowed {
                        TextBuffer::publish_block(
                            &pending_text.live,
                            &mut pending_text.retained_bytes,
                            block,
                        );
                    }
                }
                Some(WriterCommand::Event {
                    run_id,
                    event,
                    occurred_at,
                }) => {
                    receive_order += 1;
                    let block_id = canonical_block_id(&event);
                    // Optional diagnostic writes must not roll back usage facts in
                    // the same transaction and poison their durability barrier.
                    let usage_bearing = affects_usage(&event);
                    // 已知缺口的 PG 展示确认单独占用保存点，避免降级时回滚其他确认。
                    let may_defer = matches!(event, RunEvent::UsageConfirmed { .. })
                        && failures.run_has_gap.contains(&run_id)
                        && matches!(store, ObservationStore::Postgres(..))
                        && DISPLAY_ONLY.try_with(|_| ()).is_ok();
                    let mut latest_at = occurred_at;
                    let mut batch = vec![(event, block_id, occurred_at)];
                    let mut received = vec![(occurred_at, receive_order)];
                    let mut batch_spans = Vec::new();
                    while !may_defer && batch.len() < 64 {
                        let next_item = if in_batch {
                            match batch_queue.pop_front() {
                                Some(Some(item)) => Some(item),
                                Some(None) => {
                                    batch_queue.push_front(None);
                                    None
                                }
                                None => None,
                            }
                        } else {
                            rx.try_recv().map(CommandEnvelope::dequeue).ok()
                        };
                        match next_item {
                            Some((WriterCommand::Event {
                                run_id: next_run,
                                event,
                                occurred_at: next_occurred_at,
                            }, context)) if next_run == run_id
                                && affects_usage(&event) == usage_bearing
                                // 开始可能因缺失父 Turn 降级为缺口；必须先消费该结果，
                                // 再判断后续确认是否允许暂存。
                                && (!matches!(event, RunEvent::UsageConfirmed { .. })
                                    || matches!(batch[0].0, RunEvent::UsageConfirmed { .. })
                                    || matches!(store, ObservationStore::Sqlite(..)))
                                && !matches!(
                                    event,
                                    RunEvent::ClientVisibleContentDelta { .. }
                                        | RunEvent::ModelThinkingDelta { .. }
                                        | RunEvent::ModelThinking { .. }
                                        | RunEvent::ModelThinkingFinished { .. }
                                        | RunEvent::ClientOutputCommitted
                                        | RunEvent::DeliveryFinished { .. }
                                        | RunEvent::NativeCompactionAssociated { .. }
                                        // 轮次与 attempt 的开始/结束是阶段边界：交回主循环，
                                        // 由写入端缓冲按阶段合并，不并进流式批次。
                                        | RunEvent::ModelTurnStarted { .. }
                                        | RunEvent::TargetAttemptStarted { .. }
                                        | RunEvent::TargetAttemptFinished { .. }
                                        | RunEvent::ModelTurnFinished { .. }
                                ) =>
                            {
                                batch_spans.push(tracing::info_span!(
                                    target: "stravia::perf",
                                    parent: None,
                                    "observation.command.process",
                                    causal_parent_id = context.span_id(),
                                    causal_epoch = context.epoch(),
                                    command_kind = "event"
                                ));
                                let block_id = canonical_block_id(&event);
                                receive_order += 1;
                                received.push((next_occurred_at, receive_order));
                                batch.push((event, block_id, next_occurred_at));
                                latest_at = latest_at.max(next_occurred_at);
                            }
                            Some(command) => {
                                if in_batch {
                                    batch_queue.push_front(Some(command));
                                } else {
                                    deferred = Some(command);
                                }
                                break;
                            }
                            None => break,
                        }
                    }
                    for (index, (event, block_id, _)) in batch.iter().enumerate() {
                        if matches!(event, RunEvent::ObservationGap { .. }) {
                            failures.run_has_gap.insert(run_id.clone());
                        }
                        if block_id.is_some() {
                            flush_one(&mut pending_text, &run_id);
                        }
                        if let Some(id) = block_id {
                            if let Some(block) = pending_text.blocks.remove(id) {
                                received[index] = (block.at, block.receive_order.unwrap_or(received[index].1));
                                pending_text.retained_bytes -= block.allocated_bytes;
                            }
                            pending_text.live.remove(id);
                        }
                    }
                    if let Some(interaction) = attribution.interaction_for_run(&run_id) {
                        let at = latest_at;
                        let mut result = store.persist_ordered_run_events(interaction, &run_id, &batch, &received).await;
                        if may_defer
                            && let Err(error) = &result
                            && error.downcast_ref::<PersistInvariantError>() == Some(&MISSING_ATTEMPT_AND_TERMINAL)
                            && let RunEvent::UsageConfirmed { attempt_id, usage, .. } = &batch[0].0
                        {
                            let gap = RunEvent::ObservationGap { reason: "attempt_start_unavailable".into() };
                            result = store.persist_run_events(interaction, &run_id, &[(gap, None, at)]).await;
                            if result.is_ok() {
                                staged_orphan = Some((run_id.clone(), attempt_id.clone(), usage.clone()));
                            }
                        }
                        match result {
                            Ok(events) => {
                                // 按原命令登记提交责任：即使只更新投影或被改写成缺口也不能漏记。
                                if usage_bearing {
                                    let _ = BATCH_POST_COMMIT.try_with(|cell| {
                                        let mut post = cell.borrow_mut();
                                        post.first_usage_run.get_or_insert_with(|| run_id.clone());
                                        post.touched_interactions.insert(interaction.to_owned(), at);
                                    });
                                }
                                for event in events {
                                    // 缺失父 Turn 时，store 会将 attempt 开始改写为缺口。
                                    if event.kind == "observation_gap" {
                                        failures.run_has_gap.insert(run_id.clone());
                                    }
                                    publish(&updates, &trace_sequence, event);
                                }
                            }
                            Err(error) => {
                                if usage_bearing {
                                    failures.latch(&run_id, "event", &error);
                                }
                                failures.gaps.insert(interaction.to_owned(), at);
                                live.emit(ObservationUpdate::LiveGap {
                                    interaction_id: interaction.to_owned(),
                                    run_id: run_id.clone(),
                                    reason: "persistence_failed".into(),
                                });
                                let kinds = match batch[0].0 {
                                    RunEvent::UsageConfirmed { .. } => "usage_confirmed",
                                    RunEvent::TargetAttemptStarted { .. } => "target_attempt_started",
                                    RunEvent::TargetAttemptFinished { .. } => "target_attempt_finished",
                                    RunEvent::ModelTurnFinished { .. } => "model_turn_finished",
                                    _ => "diagnostic",
                                };
                                tracing::warn!(%run_id, usage_bearing, kinds, cause=%redacted_persist_cause(&error), "observation event persistence failed");
                            }
                        }
                    }
                }
                Some(WriterCommand::Finish {
                    run_id,
                    mut outcome,
                    finished_at,
                    rejected_before_target,
                }) => {
                    replayed_tool_results.remove(&run_id);
                    // 收尾前先落盘尚未完成的轮次阶段，避免末轮输入或 attempt 事实丢失。
                    commit_buffered_phases(
                        &context,
                        &attribution,
                        &mut failures,
                        &mut phases,
                        |buffered| buffered == run_id,
                        finished_at,
                    )
                    .await;
                    if let Some((delivery, committed)) = terminal_facts.remove(&run_id) {
                        outcome.client_output_committed |= committed;
                        if outcome.delivery.is_none() {
                            outcome.delivery = delivery;
                        }
                    }
                    run_terminal_meta.insert(
                        run_id.clone(),
                        (
                            outcome.status.clone(),
                            rejected_before_target,
                            outcome.terminal_reason.clone(),
                        ),
                    );
                    let trace = active_traces.lock().get(&run_id).cloned();
                    if let Some(trace) = trace {
                        traces.after_commit(in_batch, DeferredTraceAction::FlushTrace { trace }).await;
                    }
                    persist_finish(
                        &mut failures,
                        &context,
                        &mut attribution,
                        &mut pending_text,
                        &run_id,
                        &outcome,
                        FinishFacts {
                            at: finished_at,
                            rejected_before_target,
                            completion: phases.completions.remove(&run_id),
                        },
                    )
                    .await;
                }
                Some(WriterCommand::Reject {
                    ingress,
                    outcome,
                    metadata,
                    debug_enabled,
                    started_at,
                    duration_ms,
                    occurred_at,
                }) => {
                    rejected_outcomes.insert(
                        ingress.id.clone(),
                        (outcome.clone(), ingress.protocol.clone()),
                    );
                    let at = occurred_at;
                    match store
                        .reject(super::store::Rejection {
                            ingress: &ingress,
                            outcome: &outcome,
                            metadata: &metadata,
                            debug_enabled,
                            occurred_at: at,
                            started_at,
                            duration_ms,
                        })
                        .await
                    {
                        Ok(value) => {
                            publish(&updates, &trace_sequence, value);
                        }
                        Err(error) => {
                            failures.latch(&ingress.id, "rejection", &error);
                            tracing::warn!(rejection_id=%ingress.id,cause=%redacted_persist_cause(&error),"rejection observation persistence failed")
                        }
                    }
                }
                Some(WriterCommand::Finalize {
                    run_id,
                    rejection_id,
                    trace,
                    pending_finish,
                    credential_events,
                    gap,
                    occurred_at,
                }) => {
                    let mut final_meta = pending_finish.as_ref().map(|(o, _, r)| {
                        (o.status.clone(), *r, o.terminal_reason.clone())
                    });
                    if let Some(run_id) = run_id.as_deref() {
                        commit_buffered_phases(
                            &context,
                            &attribution,
                            &mut failures,
                            &mut phases,
                            |buffered| buffered == run_id,
                            occurred_at,
                        )
                        .await;
                        if pending_finish.is_none() {
                            commit_buffered_completions(
                                &context,
                                &attribution,
                                &mut failures,
                                &mut phases,
                                |buffered, _| buffered == run_id,
                            )
                            .await;
                        }
                        replayed_tool_results.remove(run_id);
                        if gap {
                            failures.run_has_gap.insert(run_id.to_owned());
                            if let Some(trace) = &trace {
                                trace.mark_partial("writer_overflow", false);
                            }
                            if let Some(interaction) = attribution.interaction_for_run(run_id) {
                                let at = occurred_at;
                                let event = RunEvent::ObservationGap {
                                    reason: "writer_overflow".into(),
                                };
                                match store
                                    .persist_run_event(interaction, run_id, &event, at)
                                    .await
                                {
                                    Ok(Some(event)) => {
                                        publish(&updates, &trace_sequence, event);
                                    }
                                    Ok(None) => {}
                                    Err(error) => {
                                        failures.gaps.insert(interaction.to_owned(), at);
                                        tracing::warn!(%run_id,cause=%redacted_persist_cause(&error),"observation gap persistence failed")
                                    }
                                }
                            }
                        }
                        if let Some((mut outcome, finished_at, rejected_before_target)) =
                            pending_finish
                        {
                            if let Some((delivery, committed)) = terminal_facts.remove(run_id) {
                                outcome.client_output_committed |= committed;
                                if outcome.delivery.is_none() {
                                    outcome.delivery = delivery;
                                }
                            }
                            persist_finish(
                                &mut failures,
                                &context,
                                &mut attribution,
                                &mut pending_text,
                                run_id,
                                &outcome,
                                FinishFacts {
                                    at: finished_at,
                                    rejected_before_target,
                                    completion: phases.completions.remove(run_id),
                                },
                            )
                            .await;
                        }
                        if final_meta.is_none() {
                            final_meta = run_terminal_meta.remove(run_id);
                        } else {
                            run_terminal_meta.remove(run_id);
                        }
                        if let Some(interaction) = attribution.interaction_for_run(run_id) {
                            let at = occurred_at;
                            match store.finalize_activity(interaction, run_id, at).await {
                                Ok(Some(event)) => publish(&updates, &trace_sequence, event),
                                Ok(None) if credential_events > 0 && !gap && !failures.run_has_gap.contains(run_id) && !failures.gaps.contains_key(interaction) => {
                                    match store.seal_credential_publication(interaction, run_id, credential_events, at).await {
                                        Ok(event) => publish(&updates, &trace_sequence, event),
                                        Err(error) => {
                                        failures.gaps.insert(interaction.to_owned(), at);
                                        tracing::warn!(%run_id, cause=%redacted_persist_cause(&error), "credential publication finalization failed");
                                        }
                                    }
                                }
                                Ok(None) => {}
                                Err(error) => {
                                    failures.gaps.insert(interaction.to_owned(), at);
                                    tracing::warn!(%run_id, cause=%redacted_persist_cause(&error), "observation activity finalization failed");
                                }
                            }
                        }
                        super::attempt_usage::SINK.with(|slot| {
                            if let Some(sink) = slot.get() {
                                sink.forget(run_id);
                            }
                        });
                    }
                    let interaction_id = run_id
                        .as_deref()
                        .and_then(|id| attribution.interaction_for_run(id))
                        .map(str::to_owned);
                    let failed_attempts = run_id
                        .as_deref()
                        .and_then(|id| failed_attempts_by_run.remove(id))
                        .unwrap_or_default();
                    let recorded_gap = run_id.as_deref().is_some_and(|id| failures.run_has_gap.remove(id));
                    let had_gap = gap || recorded_gap;
                    let promotion = if let Some(rej_id) = rejection_id.as_deref() {
                        let (rej_outcome, protocol) = rejected_outcomes
                            .remove(rej_id)
                            .unwrap_or_else(|| {
                                (
                                    RejectedOutcome {
                                        stage: "rejected".into(),
                                        code: "rejected".into(),
                                        status_code: 400,
                                        failure: None,
                                    },
                                    "unknown".into(),
                                )
                            });
                        let summary = rej_outcome
                            .failure
                            .as_ref()
                            .and_then(|f| f.message.clone())
                            .unwrap_or_else(|| rej_outcome.code.clone());
                        Some(PendingPromotion {
                            owner: crate::flight_recorder::TraceOwner::RejectedRequest {
                                rejection_id: rej_id.to_owned(),
                            },
                            reason: crate::flight_recorder::PromotionReason::RejectedRequest,
                            failed_attempt_ids: None,
                            domain: "rejected_request".into(),
                            protocol: protocol.clone(),
                            subject_name: protocol,
                            summary,
                            error_code: Some(rej_outcome.code),
                            http_status: Some(rej_outcome.status_code),
                            terminal_reason: Some(rej_outcome.stage),
                            occurred_at,
                        })
                    } else if let Some(run_id) = &run_id {
                        let (status, rejected_before_target, terminal_reason) =
                            final_meta.unwrap_or_else(|| ("completed".into(), false, None));
                        let owner = crate::flight_recorder::TraceOwner::InferenceRun {
                            interaction_id: interaction_id.clone(),
                            run_id: run_id.clone(),
                        };
                        if status == "failed" || rejected_before_target {
                            Some(PendingPromotion {
                                owner,
                                reason: crate::flight_recorder::PromotionReason::FailedRequest,
                                failed_attempt_ids: None,
                                domain: "inference_run".into(),
                                protocol: String::new(),
                                subject_name: interaction_id
                                    .clone()
                                    .unwrap_or_else(|| run_id.clone()),
                                summary: terminal_reason
                                    .clone()
                                    .unwrap_or_else(|| "inference run failed".into()),
                                error_code: terminal_reason.clone(),
                                http_status: None,
                                terminal_reason,
                                occurred_at,
                            })
                        } else if had_gap {
                            Some(PendingPromotion {
                                owner,
                                reason: crate::flight_recorder::PromotionReason::ObservationGap,
                                failed_attempt_ids: None,
                                domain: "inference_run".into(),
                                protocol: String::new(),
                                subject_name: interaction_id
                                    .clone()
                                    .unwrap_or_else(|| run_id.clone()),
                                summary: "observation gap recorded".into(),
                                error_code: Some("observation_gap".into()),
                                http_status: None,
                                terminal_reason,
                                occurred_at,
                            })
                        } else if matches!(status.as_str(), "completed" | "waiting_client")
                            && !failed_attempts.is_empty()
                        {
                            Some(PendingPromotion {
                                owner,
                                reason: crate::flight_recorder::PromotionReason::RecoveredRequest,
                                failed_attempt_ids: Some(failed_attempts),
                                domain: "inference_run".into(),
                                protocol: String::new(),
                                subject_name: interaction_id
                                    .clone()
                                    .unwrap_or_else(|| run_id.clone()),
                                summary: "recovered after failed target attempt".into(),
                                error_code: Some("recovered_request".into()),
                                http_status: None,
                                terminal_reason,
                                occurred_at,
                            })
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some(id) = &run_id {
                        terminal_facts.remove(id);
                    }
                    if let Some(trace) = trace {
                        traces.after_commit(in_batch, DeferredTraceAction::FinalizeTrace {
                            run_id,
                            interaction_id,
                            trace,
                            promotion: promotion.map(Box::new),
                        }).await;
                    } else if let Some(id) = run_id {
                        active_traces.lock().remove(&id);
                    }
                }
                Some(WriterCommand::FlushInteraction {
                    interaction_id,
                    done,
                }) => {
                    let runs: Vec<_> = pending_text
                        .blocks
                        .keys()
                        .filter(|run| {
                            attribution.interaction_for_run(run) == Some(interaction_id.as_str())
                        })
                        .cloned()
                        .collect();
                    for run in runs {
                        flush_one(&mut pending_text, &run);
                    }
                    commit_buffered_phases(
                        &context,
                        &attribution,
                        &mut failures,
                        &mut phases,
                        |buffered| attribution.interaction_for_run(buffered) == Some(interaction_id.as_str()),
                        now(),
                    )
                    .await;
                    commit_buffered_completions(
                        &context,
                        &attribution,
                        &mut failures,
                        &mut phases,
                        |buffered, _| attribution.interaction_for_run(buffered) == Some(interaction_id.as_str()),
                    )
                    .await;
                    queue_active_traces(&traces, &attribution, &active_traces, Some(&interaction_id)).await;
                    traces.drain().await;
                    let _ = done.send(());
                }
                Some(WriterCommand::DrainTraces(done)) => {
                    traces.drain().await;
                    let _ = done.send(Ok(()));
                }
                Some(WriterCommand::Barrier(done)) => {
                    commit_buffered_phases(
                        &context,
                        &attribution,
                        &mut failures,
                        &mut phases,
                        |_| true,
                        now(),
                    )
                    .await;
                    commit_buffered_completions(
                        &context,
                        &attribution,
                        &mut failures,
                        &mut phases,
                        |_, _| true,
                    )
                    .await;
                    // 读己之写屏障不绕过正文限频；新订阅从当前镜像读取。
                    queue_active_traces(&traces, &attribution, &active_traces, None).await;
                    traces.drain().await;
                    let _ = done.send(ensure_usage_complete(failures.incomplete_usage || gap_projection_failed));
                }
                Some(WriterCommand::Shutdown(done)) => {
                    commit_buffered_phases(
                        &context,
                        &attribution,
                        &mut failures,
                        &mut phases,
                        |_| true,
                        now(),
                    )
                    .await;
                    commit_buffered_completions(
                        &context,
                        &attribution,
                        &mut failures,
                        &mut phases,
                        |_, _| true,
                    )
                    .await;
                    pending_text.publish_live();
                    traces.drain().await;
                    let _ = done.send(());
                    return true;
                }
                None => {
                    pending_text.publish_live();
                    return true;
                }
                Some(WriterCommand::Text { .. } | WriterCommand::AfterOverflow { .. }) => unreachable!("envelope resolved above"),
            }
            false
            }.instrument(processing).await;
                    if stop || staged_orphan.is_some() {
                        should_stop = stop;
                        break;
                    }
                }
                should_stop
            };
            // debug 构建不会消去嵌套任务作用域的 Future 副本；让批事务只移动指针，
            // 为 SQL 驱动和宿主回调保留栈空间。发布构建不增加每批分配。
            #[cfg(debug_assertions)]
            let run_batch = Box::pin(run_batch);
            let stop = if in_batch {
                let ((should_stop, post), commit_result) = store
                    .with_batch(
                        batch_usage,
                        BATCH_POST_COMMIT.scope(
                            std::cell::RefCell::new(BatchPostCommit::default()),
                            async {
                                let should_stop = run_batch.await;
                                let post = BATCH_POST_COMMIT
                                    .with(|cell| std::mem::take(&mut *cell.borrow_mut()));
                                (should_stop, post)
                            },
                        ),
                    )
                    .await;
                // 即使保存点已成功，新订阅者在外层提交前仍要看到实时正文。
                for block_id in post.retired_thinking {
                    live.remove(&block_id);
                }
                match commit_result {
                    Ok(_) => {
                        if let Some((run_id, attempt_id, usage)) = staged_orphan {
                            orphans.remember(&run_id, &attempt_id, &usage);
                        }
                        for event in post.events {
                            model_dirty = model_dirty
                                || matches!(
                                    event.kind.as_str(),
                                    "model_turn_finished"
                                        | "target_attempt_finished"
                                        | "run_finished"
                                );
                            publish(&updates, &trace_sequence, event);
                        }
                        for update in post.live_updates {
                            live.emit(update);
                        }
                        for action in post.actions {
                            traces.submit(action).await;
                        }
                    }
                    Err(error) => {
                        if let Some(run_id) = &post.first_usage_run {
                            failures.latch(run_id, "batch_commit", &error);
                        }
                        for run_id in &post.admitted_runs {
                            orphans.clear(run_id);
                            attribution.abandon_admission(run_id);
                            pending_text.take_thinking(run_id);
                            replayed_tool_results.remove(run_id);
                        }
                        // 之前已经提交的 Run 仍需结束 Trace；明确标注缺口，不把失败批当作完整记录。
                        for action in post.actions {
                            if let DeferredTraceAction::FinalizeTrace {
                                run_id: Some(run_id),
                                interaction_id,
                                trace,
                                promotion,
                            } = action
                            {
                                if post.admitted_runs.contains(&run_id) {
                                    active_traces.lock().remove(&run_id);
                                    continue;
                                }
                                trace.mark_observation_gap();
                                traces
                                    .submit(DeferredTraceAction::FinalizeTrace {
                                        run_id: Some(run_id),
                                        interaction_id,
                                        trace,
                                        promotion,
                                    })
                                    .await;
                            }
                        }
                        for (interaction_id, at) in post.touched_interactions {
                            failures.gaps.insert(interaction_id.clone(), at);
                            live.emit(ObservationUpdate::LiveGap {
                                interaction_id,
                                run_id: String::new(),
                                reason: "persistence_failed".into(),
                            });
                        }
                        tracing::warn!(
                            cause = %redacted_persist_cause(&error),
                            "observation batch commit failed"
                        );
                    }
                }
                should_stop
            } else {
                run_batch.await
            };
            while let Some(leftover) = batch_queue.pop_back() {
                if let Some(leftover) = leftover {
                    pending_batch.push_front(leftover);
                }
            }
            if stop {
                break;
            }
        }
        drop(traces);
        if let Err(error) = trace_worker.await {
            tracing::error!(%error, "trace worker failed");
        }
    };
    let handle = tokio::spawn(super::partition::HINTS.scope(
        days,
        DISPLAY_ONLY.scope(
            (),
            super::attempt_usage::SINK.scope(attempt_usage_sink, Box::pin(run)),
        ),
    ));
    (tx, handle)
}

async fn queue_active_traces(
    traces: &trace_queue::TraceQueue,
    attribution: &RunAttribution<ObservationEvidence>,
    active_traces: &Mutex<HashMap<String, crate::flight_recorder::FlightTraceHandle>>,
    only_interaction: Option<&str>,
) {
    let runs: Vec<_> = active_traces
        .lock()
        .keys()
        .filter(|id| {
            attribution
                .interaction_for_run(id)
                .is_some_and(|interaction| only_interaction.is_none_or(|only| only == interaction))
        })
        .cloned()
        .collect();
    if !runs.is_empty() {
        traces.submit(DeferredTraceAction::FlushActive(runs)).await;
    }
}

/// 只记录静态不变量码、序列化错误类别或驱动错误类别与错误码，不展开 SQL 和载荷。
pub(crate) fn redacted_persist_cause(error: &anyhow::Error) -> String {
    if let Some(invariant) = error.downcast_ref::<PersistInvariantError>() {
        return format!("invariant:{}", invariant.code);
    }
    for cause in error.chain() {
        if cause.is::<serde_json::Error>() {
            return "serde_json".to_owned();
        }
        match cause.downcast_ref::<sqlx::Error>() {
            Some(sqlx::Error::Database(database)) => {
                return match database.code() {
                    Some(code) => format!("database:{:?}:{code}", database.kind()),
                    None => format!("database:{:?}", database.kind()),
                };
            }
            Some(_) => return "sqlx".to_owned(),
            None => {}
        }
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            return format!("io:{:?}", io.kind());
        }
    }
    "persistence".to_owned()
}

/// 仅暂存已标缺口的 PG 展示值；不回送结算入口。全局限额也约束单 Run 多次重试。
#[derive(Default)]
struct OrphanUsage {
    runs: HashMap<String, HashMap<String, Option<ConfirmedUsage>>>,
    count: usize,
}

impl OrphanUsage {
    fn remember(&mut self, run: &str, attempt: &str, usage: &ConfirmedUsage) {
        if let Some(value) = self.runs.get_mut(run).and_then(|r| r.get_mut(attempt)) {
            super::store::coalesce_usage(value, usage);
        } else if self.count < QUEUE_CAPACITY {
            self.runs
                .entry(run.to_owned())
                .or_default()
                .insert(attempt.to_owned(), Some(usage.clone()));
            self.count += 1;
        } else {
            tracing::warn!(
                run_id = run,
                reason = "orphan_usage_capacity",
                "observation display usage unavailable"
            );
        }
    }

    fn merge(&mut self, run: &str, attempt: &str, terminal: &mut Option<ConfirmedUsage>) {
        let Some(values) = self.runs.get_mut(run) else {
            return;
        };
        let Some(mut early) = values.remove(attempt) else {
            return;
        };
        self.count -= 1;
        if values.is_empty() {
            self.runs.remove(run);
        }
        if let Some(newer) = terminal.as_ref() {
            super::store::coalesce_usage(&mut early, newer);
        }
        *terminal = early;
    }

    fn clear(&mut self, run: &str) {
        if let Some(values) = self.runs.remove(run) {
            self.count -= values.len();
            tracing::warn!(
                run_id = run,
                reason = "attempt_finish_unavailable",
                count = values.len(),
                "observation display usage unavailable"
            );
        }
    }

    fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.runs.retain(|id, _| keep(id));
        self.count = self.runs.values().map(HashMap::len).sum();
    }
}

/// 每个 Run 各自缓冲的阶段：轮次开始与 attempt 结束。并发 Run 的阶段事件在队列里交错到达，
/// 缓冲按 Run 分开，互不占用也互不打断。
struct PhaseBuffers {
    turns: HashMap<String, PendingTurn>,
    finishes: HashMap<String, PendingTurnFinish>,
    /// 客户端交付结算：等 Run 收尾时并入收尾事务；其他会读取持久状态的命令前先落盘。
    completions: HashMap<String, PendingCompletion>,
}

/// 已到达但尚未落盘的客户端交付结算与尾源。
struct PendingCompletion {
    principal: String,
    delivered_at: i64,
    waiting_client: bool,
    tail: Option<PendingTail>,
}

struct PendingTail {
    last_unit_hash: String,
    pending_tool_ids: Vec<String>,
    delivered_markers: Vec<String>,
    expires_at: i64,
}

impl PendingCompletion {
    fn write(&self) -> super::store::ClientCompletionWrite<'_> {
        super::store::ClientCompletionWrite {
            delivered_at: self.delivered_at,
            waiting_client: self.waiting_client,
            tail: self.tail.as_ref().map(|tail| TailSource {
                principal: &self.principal,
                last_unit_hash: &tail.last_unit_hash,
                pending_tool_ids: &tail.pending_tool_ids,
                delivered_markers: &tail.delivered_markers,
                expires_at: tail.expires_at,
            }),
        }
    }
}

/// 把选中 Run 的缓冲交付结算单独落盘；Run 收尾时它们改由收尾事务一并提交。
async fn commit_buffered_completions(
    context: &WriterContext<'_>,
    attribution: &RunAttribution<ObservationEvidence>,
    failures: &mut PersistFailures,
    buffers: &mut PhaseBuffers,
    selects: impl Fn(&str, &PendingCompletion) -> bool,
) {
    let runs: Vec<String> = buffers
        .completions
        .iter()
        .filter(|(run, completion)| selects(run, completion))
        .map(|(run, _)| run.clone())
        .collect();
    for run_id in runs {
        let Some(completion) = buffers.completions.remove(&run_id) else {
            continue;
        };
        let Some(interaction) = attribution.interaction_for_run(&run_id) else {
            continue;
        };
        let interaction = interaction.to_owned();
        let write = completion.write();
        match context
            .store
            .persist_client_completion(
                &run_id,
                &interaction,
                write.delivered_at,
                write.waiting_client,
                write.tail,
            )
            .await
        {
            Ok(Some(event)) => publish(context.updates, context.trace_sequence, event),
            Ok(None) => {}
            Err(error) => {
                failures.latch(&run_id, "client_completion", &error);
                tracing::warn!(%run_id, cause=%redacted_persist_cause(&error), "client completion persistence failed");
                failures.gaps.insert(interaction, completion.delivered_at);
            }
        }
    }
}

/// 客户端工具返回一次事务写入的条数。
const TOOL_RESULT_BATCH: usize = 64;

/// 落盘失败留下的后果：待补记的观察缺口，以及是否丢过承载用量的事务。
///
/// 被丢弃的用量事务不能被后来的屏障宣告为已汇总，因此 `incomplete_usage` 一旦置位就阻止清理，
/// 直到本进程结束；普通诊断缺口只进 `gaps` 等待重试。
#[derive(Default)]
struct PersistFailures {
    run_has_gap: HashSet<String>,
    gaps: HashMap<String, i64>,
    incomplete_usage: bool,
}

impl PersistFailures {
    fn latch(&mut self, run_id: &str, site: &'static str, error: &anyhow::Error) {
        if !self.incomplete_usage {
            self.incomplete_usage = true;
            tracing::error!(run_id, site, cause=%redacted_persist_cause(error), "incomplete usage blocked history cleanup");
        }
    }

    /// 承载 Turn/用量事实的写入失败：记缺口并阻止清理。
    fn lose_usage(
        &mut self,
        interaction: String,
        at: i64,
        run_id: &str,
        site: &'static str,
        error: &anyhow::Error,
    ) {
        self.latch(run_id, site, error);
        self.gaps.insert(interaction, at);
    }
}

/// 把尚缓冲的轮次开始与 attempt 结束阶段落盘；屏障、关停与 Run 收尾都经这里提交。
/// 阶段事务失败整体记为一个观察缺口，且因这些阶段承载 Turn/用量事实而阻止清理。
async fn commit_buffered_phases(
    context: &WriterContext<'_>,
    attribution: &RunAttribution<ObservationEvidence>,
    failures: &mut PersistFailures,
    buffers: &mut PhaseBuffers,
    selects: impl Fn(&str) -> bool,
    at: i64,
) {
    let turn_runs: Vec<String> = buffers
        .turns
        .keys()
        .filter(|run| selects(run))
        .cloned()
        .collect();
    for run_id in turn_runs {
        let Some(turn) = buffers.turns.remove(&run_id) else {
            continue;
        };
        let Some(interaction) = attribution.interaction_for_run(&run_id) else {
            continue;
        };
        let interaction = interaction.to_owned();
        match persist_turn_start_phase(context.store, &interaction, turn).await {
            Ok(events) => {
                for event in events {
                    publish(context.updates, context.trace_sequence, event);
                }
            }
            Err(error) => {
                failures.lose_usage(interaction, at, &run_id, "turn_start", &error);
                tracing::warn!(%run_id, cause=%redacted_persist_cause(&error), "turn start persistence failed");
            }
        }
    }
    let finish_runs: Vec<String> = buffers
        .finishes
        .keys()
        .filter(|run| selects(run))
        .cloned()
        .collect();
    for run_id in finish_runs {
        let Some(finish) = buffers.finishes.remove(&run_id) else {
            continue;
        };
        let Some(interaction) = attribution.interaction_for_run(&run_id) else {
            continue;
        };
        let interaction = interaction.to_owned();
        let at = finish.at;
        match Box::pin(finish.persist_alone(
            context.store,
            &interaction,
            context.updates,
            context.trace_sequence,
        ))
        .await
        {
            Ok(events) => {
                for event in events {
                    publish(context.updates, context.trace_sequence, event);
                }
            }
            Err(error) => {
                failures.lose_usage(interaction, at, &run_id, "attempt_finish", &error);
                tracing::warn!(%run_id, cause=%redacted_persist_cause(&error), "attempt finish persistence failed");
            }
        }
    }
}

fn publish(
    updates: &broadcast::Sender<ObservationUpdate>,
    trace_sequence: &AtomicI64,
    event: ObservationEvent,
) {
    let mut event = Some(event);
    if BATCH_POST_COMMIT
        .try_with(|cell| {
            let event = event.take().expect("observation event");
            let mut post = cell.borrow_mut();
            if let Some(interaction_id) = &event.interaction_id {
                post.touched_interactions
                    .entry(interaction_id.clone())
                    .and_modify(|ts| *ts = (*ts).max(event.occurred_at))
                    .or_insert(event.occurred_at);
            }
            if matches!(
                event.kind.as_str(),
                "run_admitted"
                    | "run_state_changed"
                    | "run_finished"
                    | "request_rejected"
                    | "model_turn_started"
                    | "model_turn_finished"
                    | "target_attempt_started"
                    | "target_attempt_finished"
                    | "delivery_finished"
                    | "client_output_committed"
            ) {
                post.first_usage_run.get_or_insert_with(|| {
                    event
                        .run_id
                        .clone()
                        .or_else(|| event.rejection_id.clone())
                        .unwrap_or_default()
                });
            }
            post.events.push(event);
        })
        .is_ok()
    {
        return;
    }
    let event = event.expect("observation event");
    trace_sequence.fetch_max(event.sequence, Ordering::AcqRel);
    let _ = updates.send(ObservationUpdate::Event(event));
}

/// 计量命令与可选诊断不能共享命令保存点或延迟写入的交互投影。
pub(super) fn affects_usage(event: &RunEvent) -> bool {
    matches!(
        event,
        RunEvent::ModelTurnStarted { .. }
            | RunEvent::ModelTurnFinished { .. }
            | RunEvent::TargetAttemptStarted { .. }
            | RunEvent::TargetAttemptFinished { .. }
            | RunEvent::UsageConfirmed { .. }
            | RunEvent::DeliveryFinished { .. }
            | RunEvent::ClientOutputCommitted
    )
}

fn ensure_usage_complete(incomplete_usage: bool) -> anyhow::Result<()> {
    anyhow::ensure!(
        !incomplete_usage,
        "usage statistics could not be reliably persisted; request history cleanup is blocked"
    );
    Ok(())
}

/// 收口时与 `RunOutcome` 一起写入的运行级事实；独立成组以免 `persist_finish` 参数继续膨胀。
struct FinishFacts {
    at: i64,
    rejected_before_target: bool,
    /// 尚未落盘的客户端交付结算，并入收尾事务。
    completion: Option<PendingCompletion>,
}

async fn persist_finish(
    failures: &mut PersistFailures,
    context: &WriterContext<'_>,
    attribution: &mut RunAttribution<ObservationEvidence>,
    pending_text: &mut TextBuffer,
    run_id: &str,
    outcome: &RunOutcome,
    finish: FinishFacts,
) {
    let FinishFacts {
        at,
        rejected_before_target,
        completion,
    } = finish;
    flush_one(pending_text, run_id);
    pending_text.retain(|run| run != run_id);
    let thinking = pending_text.take_thinking(run_id);
    if let Some(interaction) = attribution.interaction_for_run(run_id) {
        // 同一有序事务、独立保存点：思考项失败要标记缺口，不能阻止用量与交付结算。
        if let Some(items) = thinking {
            match context
                .store
                .persist_ordered_run_events(interaction, run_id, &items.events, &items.received)
                .await
            {
                Ok(events) => {
                    for event in events {
                        publish(context.updates, context.trace_sequence, event);
                    }
                }
                Err(error) => {
                    failures.gaps.insert(interaction.to_owned(), at);
                    failures.run_has_gap.insert(run_id.to_owned());
                    context.live.emit(ObservationUpdate::LiveGap {
                        interaction_id: interaction.into(),
                        run_id: run_id.into(),
                        reason: "persistence_failed".into(),
                    });
                    tracing::warn!(%run_id, cause=%redacted_persist_cause(&error), "thinking persistence failed");
                }
            }
        }
        use tracing::Instrument as _;
        let span = tracing::info_span!(target: "stravia::perf", "observation.writer.finish_run", status = tracing::field::Empty);
        let result = context
            .store
            .finish_run_with_completion(
                interaction,
                run_id,
                outcome,
                at,
                rejected_before_target,
                completion.as_ref().map(PendingCompletion::write),
            )
            .instrument(span.clone())
            .await;
        span.record("status", if result.is_ok() { "completed" } else { "error" });
        drop(span);
        match result {
            Ok(value) => {
                publish(context.updates, context.trace_sequence, value);
            }
            Err(error) => {
                failures.latch(run_id, "run_finish", &error);
                failures.run_has_gap.insert(run_id.to_owned());
                // 与其他写入失败一样在事务外补记，避免失败批整体回滚时连缺口也丢失。
                failures.gaps.insert(interaction.to_owned(), at);
                context.live.emit(ObservationUpdate::LiveGap {
                    interaction_id: interaction.to_owned(),
                    run_id: run_id.to_owned(),
                    reason: "persistence_failed".into(),
                });
                tracing::warn!(%run_id, cause=%redacted_persist_cause(&error), "observation finish persistence failed");
            }
        }
    }
    if let Some(interaction) = attribution.interaction_for_run(run_id) {
        emit_live(
            context.live,
            ObservationUpdate::LiveFinished {
                interaction_id: interaction.to_owned(),
                run_id: run_id.to_owned(),
            },
        );
    }
    // 首次提交信号可能因队列满而丢失；保留槽中的收尾携带权威提交位。
    if outcome.client_output_committed {
        attribution.output_committed(run_id);
    }
    attribution.finish(run_id, &outcome.status, at);
}

fn flush_one(pending: &mut TextBuffer, run_id: &str) {
    for block in pending
        .blocks
        .values_mut()
        .filter(|block| block.run == run_id)
    {
        TextBuffer::publish_block(&pending.live, &mut pending.retained_bytes, block);
    }
}

/// Turn 开始与首个 attempt 开始之间可以并入开始事务的前置事件：只有凭据映射登记，
/// 它们是不带块、引用与用量的普通事件行。
fn is_turn_leading(event: &RunEvent) -> bool {
    matches!(
        event,
        RunEvent::CredentialMappingsCreated { .. } | RunEvent::CredentialMappingsReused { .. }
    )
}

/// 只折叠队列里已存在的同值确认，不等待未来命令。首次确认若没有配对终态
/// 必须立即可落库；重试、部分报告和迟到修订仍各自经过原有持久化路径。
fn confirmed_by_queued_finish(
    run: &str,
    turn: &str,
    attempt: &str,
    confirmed: &ConfirmedUsage,
    commands: &std::collections::VecDeque<Option<(WriterCommand, PerfContext)>>,
) -> bool {
    let mut paired = false;
    for next in commands {
        match next.as_ref().map(|(cmd, _)| cmd) {
            Some(WriterCommand::Event { run_id, event, .. }) if run_id == run => match event {
                RunEvent::TargetAttemptFinished {
                    model_turn_id,
                    attempt_id,
                    usage: Some(usage),
                    status,
                    ..
                } if !paired
                    && status == "completed"
                    && model_turn_id == turn
                    && attempt_id == attempt
                    && usage == confirmed =>
                {
                    paired = true
                }
                RunEvent::ModelTurnFinished { model_turn_id, .. } => {
                    return paired && model_turn_id == turn;
                }
                event if is_turn_independent(event) => (),
                _ => return false,
            },
            Some(WriterCommand::Event { .. } | WriterCommand::Text { .. }) => (),
            _ => return false,
        }
    }
    false
}

/// 这些信号不修改尝试的结算，不需要先提交缓冲中的 attempt。
fn is_turn_independent(event: &RunEvent) -> bool {
    matches!(
        event,
        RunEvent::ClientOutputCommitted
            | RunEvent::ClientVisibleContentDelta { .. }
            | RunEvent::DeliveryFinished { .. }
            | RunEvent::Wire { .. }
    )
}

pub(super) fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

struct TextBlock {
    id: String,
    interaction: String,
    run: String,
    event: RunEvent,
    at: i64,
    receive_order: Option<u64>,
    revision: u64,
    published: u64,
    parts: std::collections::BTreeMap<CanonicalPartIndex, String>,
    overflowed: bool,
    allocated_bytes: usize,
}
impl TextBlock {
    fn new(event: RunEvent, interaction: String, run: String, at: i64) -> Self {
        Self {
            id: delta_block_id(&event, &run),
            interaction,
            run,
            event,
            at,
            receive_order: None,
            revision: 0,
            published: 0,
            parts: Default::default(),
            overflowed: false,
            allocated_bytes: 0,
        }
    }
    #[cfg(test)]
    fn append(&mut self, text: &str) -> usize {
        self.append_part(delta_part_index(&self.event), text);
        text.len()
    }
    fn append_part(&mut self, part_index: CanonicalPartIndex, text: &str) {
        if text.is_empty() || self.overflowed {
            return;
        }
        if text_mut(&mut self.event)
            .expect("text block")
            .len()
            .saturating_add(text.len())
            > 8 * 1024 * 1024
        {
            self.overflowed = true;
            self.parts.clear();
            self.allocated_bytes = 0;
            *text_mut(&mut self.event).expect("text block") = String::new();
            self.revision += 1;
            return;
        }
        let appends_at_end = self
            .parts
            .keys()
            .next_back()
            .is_none_or(|last| part_index >= *last);
        let part = self.parts.entry(part_index).or_default();
        let previous_part_capacity = part.capacity();
        part.push_str(text);
        self.allocated_bytes += part.capacity() - previous_part_capacity;
        let pending = text_mut(&mut self.event).expect("text block");
        let previous_text_capacity = pending.capacity();
        if appends_at_end {
            pending.push_str(text);
        } else {
            pending.clear();
            for part in self.parts.values() {
                pending.push_str(part);
            }
        }
        self.allocated_bytes += pending.capacity() - previous_text_capacity;
        self.revision += 1;
    }
    fn live(&self) -> LiveContentBlock {
        let (kind, turn, attempt, text) = match &self.event {
            RunEvent::ClientVisibleContentDelta { text, .. } => {
                ("client_visible_content_delta", None, None, text)
            }
            RunEvent::ModelThinkingDelta {
                model_turn_id,
                attempt_id,
                text,
                ..
            } => (
                "model_thinking_delta",
                Some(model_turn_id.clone()),
                Some(attempt_id.clone()),
                text,
            ),
            _ => unreachable!("text block"),
        };
        LiveContentBlock {
            block_id: self.id.clone(),
            interaction_id: self.interaction.clone(),
            run_id: self.run.clone(),
            kind: kind.into(),
            model_turn_id: turn,
            attempt_id: attempt,
            occurred_at: self.at,
            receive_order: self.receive_order,
            revision: self.revision,
            text: text.clone(),
        }
    }
}
struct TextBuffer {
    thinking: thinking::Thinking,
    retained_bytes: usize,
    blocks: HashMap<String, TextBlock>,
    live: Arc<super::live::LiveState>,
}
impl TextBuffer {
    fn publish_block(
        live: &super::live::LiveState,
        retained_bytes: &mut usize,
        block: &mut TextBlock,
    ) {
        if block.revision == block.published {
            return;
        }
        if !block.overflowed {
            live.publish(&block.id);
        } else {
            *retained_bytes -= block.allocated_bytes;
            block.allocated_bytes = 0;
            block.parts.clear();
            *text_mut(&mut block.event).expect("text block") = String::new();
            live.remove(&block.id);
            live.emit(ObservationUpdate::LiveGap {
                interaction_id: block.interaction.clone(),
                run_id: block.run.clone(),
                reason: "live_capacity".into(),
            });
        }
        block.published = block.revision;
    }
    fn publish_live(&mut self) {
        for block in self.blocks.values_mut() {
            Self::publish_block(&self.live, &mut self.retained_bytes, block);
        }
    }
    fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.blocks.retain(|_, block| {
            if keep(&block.run) {
                true
            } else {
                self.retained_bytes -= block.allocated_bytes;
                self.live.remove(&block.id);
                false
            }
        });
    }
}
fn canonical_block_id(event: &RunEvent) -> Option<String> {
    match event {
        RunEvent::ModelThinking { block_id, .. }
        | RunEvent::ClientVisibleContent { block_id, .. } => Some(block_id.clone()),
        _ => None,
    }
}

pub(super) fn text_mut(event: &mut RunEvent) -> Option<&mut String> {
    match event {
        RunEvent::ClientVisibleContentDelta { text, .. }
        | RunEvent::ModelThinkingDelta { text, .. } => Some(text),
        _ => None,
    }
}
pub(super) fn same_scope(left: &RunEvent, right: &RunEvent) -> bool {
    match (left, right) {
        (
            RunEvent::ClientVisibleContentDelta { .. },
            RunEvent::ClientVisibleContentDelta { .. },
        ) => delta_identity(left) == delta_identity(right),
        (
            RunEvent::ModelThinkingDelta {
                model_turn_id: l,
                attempt_id: a,
                ..
            },
            RunEvent::ModelThinkingDelta {
                model_turn_id: r,
                attempt_id: b,
                ..
            },
        ) => l == r && a == b && delta_identity(left) == delta_identity(right),
        _ => false,
    }
}

fn delta_identity(event: &RunEvent) -> (usize, CanonicalPartIndex) {
    match event {
        RunEvent::ClientVisibleContentDelta {
            item_ordinal,
            part_index,
            ..
        }
        | RunEvent::ModelThinkingDelta {
            item_ordinal,
            part_index,
            ..
        } => (*item_ordinal, *part_index),
        _ => unreachable!("canonical delta"),
    }
}
fn delta_part_index(event: &RunEvent) -> CanonicalPartIndex {
    delta_identity(event).1
}
fn delta_block_id(event: &RunEvent, run_id: &str) -> String {
    let scope = match event {
        RunEvent::ModelThinkingDelta { attempt_id, .. } => attempt_id.as_str(),
        _ => run_id,
    };
    super::canonical_item_block_id(scope, delta_identity(event).0)
}

#[cfg(test)]
mod block_tests {
    #[tokio::test]
    async fn packed_commands_respect_reserved_and_async_barriers_and_release_leases() {
        let depth = QUEUE_PRESSURE as usize - 1;
        let (writer, mut receiver) = WriterSender::channel(depth + 5);
        let pressure = writer.pressure_probe();
        let reserved = writer.clone().try_reserve_owned().ok().unwrap();
        for _ in 0..depth {
            assert!(writer.try_send(WriterCommand::ClearTail).is_ok());
        }
        assert!(!pressure(), "unfilled permits are not work");
        let event = |at: i64| WriterCommand::Event {
            run_id: at.to_string(),
            event: RunEvent::ClientOutputCommitted,
            occurred_at: at,
        };
        for at in 1..=2 {
            assert!(writer.try_send(event(at)).is_ok());
        }
        assert!(pressure());
        let (before, _) = oneshot::channel();
        reserved.send(WriterCommand::Barrier(before));
        assert!(writer.try_send(event(3)).is_ok());
        let (after, _) = oneshot::channel();
        writer.send(WriterCommand::Barrier(after)).await.unwrap();
        for at in 4..4 + PACK_COMMANDS as i64 {
            assert!(writer.try_send(event(at)).is_ok());
        }
        assert!(matches!(
            writer.try_send(event(100)),
            Err(mpsc::error::TrySendError::Full(_))
        ));
        for _ in 0..depth {
            assert!(matches!(
                receiver.try_recv().unwrap().dequeue().0,
                WriterCommand::ClearTail
            ));
        }
        for expected in [1, 2, 0, 3, 0, 4] {
            match receiver.recv().await.unwrap().dequeue().0 {
                WriterCommand::Event { occurred_at, .. } => assert_eq!(occurred_at, expected),
                WriterCommand::Barrier(_) => assert_eq!(expected, 0),
                _ => panic!("unexpected command"),
            }
        }
        assert_eq!(writer.usage.totals().0, (PACK_COMMANDS - 1) as u64);
        drop(receiver);
        assert!(matches!(
            writer.try_send(event(101)),
            Err(mpsc::error::TrySendError::Closed(_))
        ));
        assert_eq!(writer.usage.totals(), (0, 0));
    }

    #[tokio::test]
    async fn packed_receipt_frees_reserved_capacity_without_overtaking_a_barrier() {
        let depth = QUEUE_PRESSURE as usize - 1;
        let (writer, mut receiver) = WriterSender::channel(depth + 2);
        let reserved = writer.clone().try_reserve_owned().ok().unwrap();
        for _ in 0..depth {
            assert!(writer.try_send(WriterCommand::ClearTail).is_ok());
        }
        let event = |at| WriterCommand::Event {
            run_id: "pending".into(),
            event: RunEvent::ClientOutputCommitted,
            occurred_at: at,
        };
        assert!(writer.try_send(event(10)).is_ok());
        assert_eq!(writer.capacity(), 0);
        reserved.send(WriterCommand::ClientCompletion {
            run_id: "pending".into(),
            principal: "project".into(),
            window: None,
            delivered_at: 11,
            waiting_client: false,
        });
        // 不消费任何命令，释放的预留容量应能供真实屏障使用，屏障之后不得再加入旧包。
        let (done, _) = oneshot::channel();
        assert!(writer.try_send(WriterCommand::Barrier(done)).is_ok());
        assert!(matches!(
            writer.try_send(event(12)),
            Err(mpsc::error::TrySendError::Full(_))
        ));
        for _ in 0..depth {
            assert!(matches!(
                receiver.try_recv().unwrap().dequeue().0,
                WriterCommand::ClearTail
            ));
        }
        assert!(matches!(
            receiver.try_recv().unwrap().dequeue().0,
            WriterCommand::Event {
                occurred_at: 10,
                ..
            }
        ));
        assert!(matches!(
            receiver.try_recv().unwrap().dequeue().0,
            WriterCommand::ClientCompletion {
                delivered_at: 11,
                ..
            }
        ));
        assert!(matches!(
            receiver.try_recv().unwrap().dequeue().0,
            WriterCommand::Barrier(_)
        ));
        assert_eq!(writer.usage.totals(), (0, 0));
    }

    #[tokio::test]
    async fn large_input_cannot_hide_behind_a_full_slot() {
        let (writer, receiver) = WriterSender::channel(QUEUE_PRESSURE as usize);
        for _ in 1..QUEUE_PRESSURE {
            assert!(writer.try_send(WriterCommand::ClearTail).is_ok());
        }
        let input = |len| WriterCommand::UserInput {
            run_id: "run".into(),
            units: vec!["x".repeat(len)],
            occurred_at: 1,
        };
        assert!(writer.try_send(input(PACK_BYTES / 2)).is_ok());
        assert!(matches!(
            writer.try_send(input(PACK_BYTES / 2)),
            Err(mpsc::error::TrySendError::Full(_))
        ));
        drop(receiver);
        assert_eq!(writer.usage.totals(), (0, 0));
    }

    #[tokio::test]
    async fn queue_text_accounting_releases_on_dequeue_failure_and_receiver_drop() {
        let (writer, mut receiver) = WriterSender::channel(1);
        let slots = Arc::new(tokio::sync::Semaphore::new(4));
        let command = || {
            let text = Arc::new(Mutex::new(QueuedText::new(
                RunEvent::ClientVisibleContentDelta {
                    item_ordinal: 0,
                    part_index: (false, 0),
                    text: "first".into(),
                },
                1,
            )));
            let command = WriterCommand::Text {
                run_id: "run".into(),
                event: text.clone(),
                _slot: slots.clone().try_acquire_owned().unwrap(),
            };
            (command, text)
        };
        let (first, text) = command();
        assert!(writer.try_send(first).is_ok());
        let (items, bytes) = writer.usage.totals();
        assert_eq!(items, 1);
        {
            let mut text = text.lock();
            text_mut(text.event.as_mut().unwrap())
                .unwrap()
                .push_str(" next");
            text.resize_usage();
        }
        assert_eq!(writer.usage.totals(), (1, bytes + 5));
        let (overflow, _overflow_text) = command();
        assert!(writer.try_send(overflow).is_err());
        assert_eq!(writer.usage.totals(), (1, bytes + 5));
        let (dequeued, _) = receiver.recv().await.unwrap().dequeue();
        assert_eq!(writer.usage.totals(), (0, 0));
        drop(dequeued);
        let (last, _last_text) = command();
        assert!(writer.try_send(last).is_ok());
        drop(receiver);
        assert_eq!(writer.usage.totals(), (0, 0));
        assert_eq!(slots.available_permits(), 4);
    }

    #[tokio::test]
    async fn cancelled_queue_admission_preserves_reserved_control_slot_and_fifo() {
        let (writer, mut receiver) = WriterSender::channel(2);
        let permit = writer.clone().try_reserve_owned().ok().unwrap();
        assert!(writer.try_send(WriterCommand::ClearTail).is_ok());
        let (done, mut cancelled) = oneshot::channel();
        let mut blocked = Box::pin(writer.send(WriterCommand::Shutdown(done)));
        assert!(futures::poll!(&mut blocked).is_pending());
        drop(blocked);
        assert!(matches!(
            cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        assert_eq!(writer.capacity(), 0);
        let (done, receive) = oneshot::channel();
        permit.send(WriterCommand::Shutdown(done));
        assert!(matches!(
            receiver.recv().await.unwrap().dequeue().0,
            WriterCommand::ClearTail
        ));
        let (command, _) = receiver.recv().await.unwrap().dequeue();
        let WriterCommand::Shutdown(done) = command else {
            panic!("reserved shutdown lost")
        };
        assert!(done.send(()).is_ok());
        assert!(receive.await.is_ok());
        assert_eq!(writer.capacity(), 2);
    }
    use super::*;

    #[test]
    fn persistence_causes_and_first_latch_are_redacted() {
        use tracing_subscriber::layer::SubscriberExt;
        struct Errors(Arc<AtomicI64>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Errors {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                if *event.metadata().level() == tracing::Level::ERROR {
                    for field in ["run_id", "cause", "site"] {
                        assert!(event.metadata().fields().field(field).is_some());
                    }
                    self.0.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        let error = anyhow::anyhow!("SELECT private_payload").context(MISSING_ATTEMPT_AND_TERMINAL);
        assert_eq!(
            redacted_persist_cause(&error),
            "invariant:usage_confirmation_missing_attempt_and_terminal"
        );
        let json = serde_json::from_str::<u32>("\"private_payload\"").unwrap_err();
        assert_eq!(redacted_persist_cause(&json.into()), "serde_json");
        assert_eq!(
            redacted_persist_cause(&anyhow::anyhow!("SELECT private_payload")),
            "persistence"
        );
        let count = Arc::new(AtomicI64::new(0));
        let subscriber = tracing_subscriber::registry().with(Errors(count.clone()));
        tracing::subscriber::with_default(subscriber, || {
            let mut failures = PersistFailures::default();
            failures.latch("first", "event", &error);
            failures.latch("second", "batch_commit", &error);
            assert!(failures.incomplete_usage);
        });
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn orphan_usage_is_bounded_and_released_by_attempt_and_run() {
        let mut orphans = OrphanUsage::default();
        let usage = ConfirmedUsage {
            input_tokens: Some(7),
            ..Default::default()
        };
        for n in 0..=QUEUE_CAPACITY {
            orphans.remember("run", &n.to_string(), &usage);
        }
        assert_eq!(orphans.count, QUEUE_CAPACITY);
        let mut terminal = None;
        orphans.merge("run", "0", &mut terminal);
        assert_eq!(terminal, Some(usage.clone()));
        assert_eq!(orphans.count, QUEUE_CAPACITY - 1);
        orphans.remember("other", "0", &usage);
        orphans.clear("run");
        assert_eq!(orphans.count, 1);
        orphans.merge("other", "0", &mut terminal);
        assert!(orphans.runs.is_empty());
        assert_eq!(orphans.count, 0);
    }

    #[tokio::test]
    async fn live_revisions_replace_and_committed_identity_is_removable() {
        use futures::StreamExt;
        let mirror = Arc::new(super::super::live::LiveState::default());
        let mut buffer = TextBuffer {
            thinking: thinking::Thinking::default(),
            retained_bytes: 0,
            blocks: HashMap::new(),
            live: mirror.clone(),
        };
        let mut receiver = mirror.subscribe("interaction".into());
        assert!(
            matches!(receiver.next().await, Some(ObservationUpdate::LiveSnapshot { blocks }) if blocks.is_empty())
        );
        let mut block = TextBlock::new(
            RunEvent::ClientVisibleContentDelta {
                item_ordinal: 0,
                part_index: (false, 0),
                text: String::new(),
            },
            "interaction".into(),
            "run".into(),
            1,
        );
        block.append("first");
        mirror.replace(block.live());
        let id = block.id.clone();
        buffer.retained_bytes = block.allocated_bytes;
        buffer.blocks.insert(id.clone(), block);
        buffer.publish_live();
        let Some(ObservationUpdate::LiveContent(first)) = receiver.next().await else {
            panic!("live block");
        };
        let block = buffer.blocks.get_mut(&id).unwrap();
        let previous = block.allocated_bytes;
        block.append(" second");
        buffer.retained_bytes += block.allocated_bytes - previous;
        mirror.replace(block.live());
        flush_one(&mut buffer, "run");
        let Some(ObservationUpdate::LiveContent(second)) = receiver.next().await else {
            panic!("live block");
        };
        assert_eq!(first.block_id, second.block_id);
        assert!(first.revision < second.revision);
        let mut current = mirror.subscribe("interaction".into());
        assert!(
            matches!(current.next().await, Some(ObservationUpdate::LiveSnapshot { blocks }) if blocks[0].text == "first second")
        );
        mirror.remove(&second.block_id);
        let mut retired = mirror.subscribe("interaction".into());
        assert!(
            matches!(retired.next().await, Some(ObservationUpdate::LiveSnapshot { blocks }) if blocks.is_empty())
        );
    }
    #[tokio::test]
    async fn overflow_boundary_retires_current_body_and_terminal_preserves_gap_order() {
        use futures::StreamExt;
        let live = Arc::new(super::super::live::LiveState::default());
        let mut buffer = TextBuffer {
            thinking: thinking::Thinking::default(),
            retained_bytes: 0,
            blocks: HashMap::new(),
            live: live.clone(),
        };
        let mut block = TextBlock::new(
            RunEvent::ClientVisibleContentDelta {
                item_ordinal: 0,
                part_index: (false, 0),
                text: String::new(),
            },
            "interaction".into(),
            "run".into(),
            1,
        );
        block.append("actual partial");
        live.replace(block.live());
        let id = block.id.clone();
        buffer.retained_bytes = block.allocated_bytes;
        buffer.blocks.insert(id.clone(), block);
        let mut existing = live.subscribe("interaction".into());
        assert!(
            matches!(existing.next().await, Some(ObservationUpdate::LiveSnapshot { blocks }) if blocks[0].text == "actual partial")
        );
        let block = buffer.blocks.get_mut(&id).unwrap();
        block.overflowed = true;
        // The first publication path uses the same cleanup as timer/terminal.
        flush_one(&mut buffer, "run");
        let mut reconnect = live.subscribe("interaction".into());
        assert!(
            matches!(reconnect.next().await, Some(ObservationUpdate::LiveSnapshot { blocks }) if blocks.is_empty())
        );
        assert!(
            matches!(reconnect.next().await, Some(ObservationUpdate::LiveGap { reason, .. }) if reason == "live_capacity")
        );
        live.emit(ObservationUpdate::LiveFinished {
            interaction_id: "interaction".into(),
            run_id: "run".into(),
        });
        assert!(
            matches!(existing.next().await, Some(ObservationUpdate::LiveGap { reason, .. }) if reason == "live_capacity")
        );
        assert!(
            matches!(existing.next().await, Some(ObservationUpdate::LiveFinished { run_id, .. }) if run_id == "run")
        );
        let mut switched = live.subscribe("interaction".into());
        assert!(
            matches!(switched.next().await, Some(ObservationUpdate::LiveSnapshot { blocks }) if blocks.is_empty())
        );
        buffer.publish_live();
        let mut recovered = live.subscribe("interaction".into());
        assert!(
            matches!(recovered.next().await, Some(ObservationUpdate::LiveSnapshot { blocks }) if blocks.is_empty())
        );
    }
    #[test]
    fn canonical_items_keep_identity_ordered_parts_and_cumulative_revisions() {
        let delta = |ordinal| RunEvent::ClientVisibleContentDelta {
            item_ordinal: ordinal,
            part_index: (false, 0),
            text: String::new(),
        };
        let mut first = TextBlock::new(delta(3), "interaction".into(), "run".into(), 1);
        let second = TextBlock::new(delta(4), "interaction".into(), "run".into(), 1);
        assert!(!same_scope(&first.event, &second.event));
        assert_ne!(first.id, second.id);
        first.append_part((false, 1), "tail");
        let initial = first.live();
        first.append_part((false, 0), "head");
        first.append_part((false, 1), "!");
        let final_live = first.live();
        assert_eq!(final_live.text, "headtail!");
        assert_eq!(initial.block_id, final_live.block_id);
        assert!(final_live.revision > initial.revision);
        let durable = RunEvent::ClientVisibleContent {
            text: final_live.text,
            parts: vec![],
            block_id: super::super::canonical_item_block_id("run", 3),
            item: serde_json::json!({"id":"late-provider-id"}),
            complete: true,
        };
        assert_eq!(
            canonical_block_id(&durable).as_deref(),
            Some(first.id.as_str())
        );
        first.append_part((false, 0), &"x".repeat(LIVE_COALESCE_BYTES * 2));
        assert_eq!(first.id, initial.block_id);
        assert!(first.live().text.ends_with("tail!"));
        assert!(first.revision > final_live.revision);
    }
}
