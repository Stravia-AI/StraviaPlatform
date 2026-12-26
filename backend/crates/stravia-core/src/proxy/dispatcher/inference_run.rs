use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};

mod engine;

use axum::http::HeaderMap;
use axum::response::Response;
use futures::Stream;
use tracing::Instrument as _;

use crate::Gateway;
use crate::interaction_observation::{IngressStart, RunEvent, RunObserver, RunOutcome};
use crate::proxy::context::RequestContext;
use stravia_runtime_contract::protocol::ids::ProtocolId;
use stravia_runtime_contract::protocol::ir::AiRequest;
use stravia_runtime_contract::protocol::ir::RawEnvelope;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Created,
    Request,
    Selecting,
    Calling,
    Inspecting,
    HiddenRound,
    SemanticComplete,
    AwaitingDelivery,
    Finished,
}

pub(super) struct PhaseTracker {
    current: Phase,
}

impl Default for PhaseTracker {
    fn default() -> Self {
        Self {
            current: Phase::Created,
        }
    }
}

impl PhaseTracker {
    pub(crate) fn current(&self) -> Phase {
        self.current
    }

    pub(crate) fn at(current: Phase) -> Self {
        Self { current }
    }

    pub(crate) fn transition(&mut self, next: Phase) -> Result<(), String> {
        let current = self.current;
        let valid = matches!(
            (current, next),
            (Phase::Created, Phase::Request)
                | (
                    Phase::Request,
                    Phase::Selecting | Phase::SemanticComplete | Phase::Finished
                )
                | (Phase::Selecting, Phase::Calling | Phase::Finished)
                | (
                    Phase::Calling,
                    Phase::Inspecting
                        | Phase::Selecting
                        | Phase::AwaitingDelivery
                        | Phase::Finished
                )
                | (
                    Phase::Inspecting,
                    Phase::HiddenRound
                        | Phase::SemanticComplete
                        | Phase::AwaitingDelivery
                        | Phase::Finished
                )
                | (
                    Phase::HiddenRound,
                    Phase::Selecting | Phase::SemanticComplete | Phase::Finished
                )
                | (
                    Phase::SemanticComplete,
                    Phase::AwaitingDelivery | Phase::Finished
                )
                | (Phase::AwaitingDelivery, Phase::Finished)
        );
        if !valid {
            return Err(format!(
                "invalid Inference Run phase transition: {current:?} -> {next:?}"
            ));
        }
        self.current = next;
        Ok(())
    }

    pub(crate) fn finish(&mut self) {
        self.current = Phase::Finished;
    }
}

struct Run {
    input: RunInput,
    phase: PhaseTracker,
    inference_run: Option<crate::hook::InferenceRun>,
}

impl Run {
    async fn execute(mut self) -> Response {
        if let Err(error) = self.phase.transition(Phase::Request) {
            return engine::hook_failure_response(error);
        }
        let cancellation = self.input.context.cancellation.clone();
        let deadline = self.input.context.deadline.clone();
        let deadline_monitor = tokio::spawn(async move {
            deadline.wait().await;
            cancellation.cancel();
        });
        let span = tracing::info_span!(target: "stravia::perf", "proxy.inference_run.orchestrate", status = tracing::field::Empty);
        let response = crate::rpm::scope_root_request(
            crate::rpm::RootRequest::default(),
            // 根作用域只持有指针，不能把整个编排 Future 再嵌入 HTTP worker 栈帧。
            Box::pin(engine::orchestrate(
                self.input,
                &mut self.inference_run,
                &mut self.phase,
            )),
        )
        .instrument(span.clone())
        .await;
        span.record(
            "status",
            if response.status().as_u16() == 499 {
                "cancelled"
            } else if response.status().is_success() {
                "completed"
            } else {
                "error"
            },
        );
        drop(span);
        wrap_deadline_monitor(response, deadline_monitor)
    }
}

struct DeadlineLeaseStream {
    inner: Pin<Box<dyn Stream<Item = Result<bytes::Bytes, axum::Error>> + Send>>,
    monitor: Option<tokio::task::JoinHandle<()>>,
}

// HTTP handler 返回时只完成了响应头；最后一个 body poll/Drop 才释放根 span。
struct RootDeliveryStream {
    inner: Pin<Box<dyn Stream<Item = Result<bytes::Bytes, axum::Error>> + Send>>,
    root: tracing::Span,
    request_usage: Option<crate::performance::ResourceLease>,
}

impl Stream for RootDeliveryStream {
    type Item = Result<bytes::Bytes, axum::Error>;

    fn poll_next(self: Pin<&mut Self>, context: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        // 只围绕一次同步 poll enter，不将 guard 穿越 await。
        let this = self.get_mut();
        let _entered = this.root.enter();
        let result = this.inner.as_mut().poll_next(context);
        if matches!(&result, Poll::Ready(None | Some(Err(_)))) {
            this.request_usage.take();
        }
        result
    }
}

impl DeadlineLeaseStream {
    fn stop_monitor(&mut self) {
        if let Some(monitor) = self.monitor.take() {
            monitor.abort();
        }
    }
}

impl Stream for DeadlineLeaseStream {
    type Item = Result<bytes::Bytes, axum::Error>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        context: &mut TaskContext<'_>,
    ) -> Poll<Option<Self::Item>> {
        match self.inner.as_mut().poll_next(context) {
            Poll::Ready(None) => {
                self.stop_monitor();
                Poll::Ready(None)
            }
            Poll::Ready(Some(Err(error))) => {
                self.stop_monitor();
                Poll::Ready(Some(Err(error)))
            }
            other => other,
        }
    }
}

impl Drop for DeadlineLeaseStream {
    fn drop(&mut self) {
        self.stop_monitor();
    }
}

fn wrap_deadline_monitor(response: Response, monitor: tokio::task::JoinHandle<()>) -> Response {
    let (parts, body) = response.into_parts();
    let stream = DeadlineLeaseStream {
        inner: Box::pin(body.into_data_stream()),
        monitor: Some(monitor),
    };
    Response::from_parts(parts, axum::body::Body::from_stream(stream))
}

#[derive(Clone, Copy)]
pub(crate) struct DeferredWebSocketDelivery;

pub(crate) struct WebSocketRunDelivery {
    root: tracing::Span,
    request_usage: Option<crate::performance::ResourceLease>,
    delivery_span: tracing::Span,
    observer: RunObserver,
    connection: Option<crate::interaction_observation::ClientConnectionObservation>,
    terminal: RunTerminalContext,
    stream_completion: Option<StreamDeliveryCompletion>,
    delivery_completed_at: Option<i64>,
    committed: bool,
    finished: bool,
    decoder: stravia_protocol_codec::codec::open_responses::parser::ResponsesStreamParser,
}

impl WebSocketRunDelivery {
    pub(crate) async fn complete(delivery: &parking_lot::Mutex<Self>) {
        let completion = delivery.lock().stream_completion.take();
        let result = match completion {
            Some(completion) => Some(completion.0.await),
            None => None,
        };
        let mut delivery = delivery.lock();
        match result {
            Some(Ok(Some(terminal))) => {
                // 协议帧发送完不代表生产任务已提交生成链或确定工具交接状态。
                delivery.terminal = terminal;
                delivery.finish("delivered", None);
            }
            None => delivery.finish("delivered", None),
            Some(Ok(None)) => {
                delivery.finish("delivery_failed", Some("stream_incomplete".into()));
            }
            Some(Err(_)) => {
                delivery.finish("delivery_failed", Some("stream_task_aborted".into()));
            }
        }
    }

    pub(crate) fn observer(&self) -> RunObserver {
        self.observer.clone()
    }

    pub(crate) fn sent_text(&mut self, text: &str) {
        let sent_at = chrono::Utc::now().timestamp_millis();
        if !self.committed {
            self.committed = true;
            self.terminal.shared().visible_committed = true;
            self.observer.record(RunEvent::ClientOutputCommitted);
        }
        self.record_wire_text(text);
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
            if matches!(
                value.get("type").and_then(serde_json::Value::as_str),
                Some("response.completed" | "response.incomplete")
            ) {
                self.delivery_completed_at.get_or_insert(sent_at);
                self.terminal.publish_prepared_client_completion(sent_at);
            }
            if value.get("type").and_then(serde_json::Value::as_str) == Some("response.completed") {
                // 独立压缩结果在校验后整体缓冲交付;终态帧发出即与 HTTP 完整响应体
                // 等价，此前的 compaction 条目帧已按序发送。
                self.terminal.receive_standalone_completion(&self.observer);
            }
            if self.terminal.has_pending_inline_publications() {
                self.terminal.receive_native_event(&self.observer, &value);
            }
            if let Ok(deltas) = self.decoder.parse_websocket_event(&value) {
                self.terminal
                    .observe_visible_deltas(&self.observer, &deltas);
            }
        }
    }

    pub(crate) fn sent_error_text(&self, text: &str) {
        self.record_wire_text(text);
    }

    fn record_wire_text(&self, text: &str) {
        self.observer.record_debug(|| RunEvent::Wire {
            direction: "platform_to_client".into(),
            transport: "websocket".into(),
            protocol: stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24
                .to_string(),
            message_type: "text".into(),
            model_turn_id: None,
            attempt_id: None,
            status_code: None,
            url: None,
            headers: crate::flight_recorder::WireHeaders::Empty,
            payload: serde_json::Value::String(text.to_owned()).into(),
        });
    }

    pub(crate) fn finish(&mut self, status: &str, reason: Option<String>) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.request_usage.take();
        let metric_status = match status {
            "delivered" => "completed",
            "cancelled" => "cancelled",
            _ => "error",
        };
        self.delivery_span.record("status", metric_status);
        self.root.record("status", metric_status);
        let delivery_completed_at = (status == "delivered")
            .then_some(self.delivery_completed_at)
            .flatten();
        self.terminal
            .finish_visible_items(&self.observer, status == "delivered");
        self.observer.record(RunEvent::DeliveryFinished {
            status: status.to_owned(),
            reason: reason.clone(),
        });
        let delivered = status == "delivered";
        self.terminal.finish_delivery_associations(&self.observer);
        self.observer.finish(RunOutcome {
            client_output_committed: false,
            delivery: Some(crate::interaction_observation::DeliveryOutcome {
                status: status.to_owned(),
                reason: reason.clone(),
                completed_at: delivery_completed_at,
            }),
            delivery_completed_at,
            status: if delivered {
                if self.terminal.waiting_client() {
                    "waiting_client"
                } else {
                    "completed"
                }
            } else if status == "cancelled" {
                "cancelled"
            } else {
                "failed"
            }
            .into(),
            terminal_reason: reason,
            generation_node_id: (delivered
                && self
                    .terminal
                    .generation_committed
                    .load(std::sync::atomic::Ordering::Acquire))
            .then(|| self.terminal.generation_node_id.clone())
            .flatten(),
            generation_root_id: (delivered
                && self
                    .terminal
                    .generation_committed
                    .load(std::sync::atomic::Ordering::Acquire))
            .then(|| self.terminal.generation_root_id.clone())
            .flatten(),
        });
        if delivered
            && self.terminal.waiting_client()
            && let Some(connection) = &self.connection
        {
            connection.waiting(&self.observer);
        }
    }
}

impl Drop for WebSocketRunDelivery {
    fn drop(&mut self) {
        if !self.finished {
            self.finish("cancelled", Some("websocket_delivery_dropped".into()));
        }
    }
}

/// Terminal observation state for one Inference Run.
///
/// Cloning shares the mutable delivery state: the streaming task, the HTTP
/// body wrapper, and WebSocket delivery each hold a clone, and a settlement
/// staged after the Response was built must still land on the same values the
/// finisher observes. Construction through `RunTerminalContext::new` keeps the
/// run's identity fields (Generation ids, principal, compaction handles)
/// separate from the delivery-side cells.
#[derive(Clone)]
pub(super) struct RunTerminalContext {
    shared: std::sync::Arc<parking_lot::Mutex<TerminalDelivery>>,
    pub generation_node_id: Option<String>,
    pub generation_root_id: Option<String>,
    pub generation_committed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub compaction: crate::compaction::Compaction,
    pub principal: stravia_runtime_contract::Principal,
    pub compaction_records: crate::model_turn::CompactionPublications,
}

#[derive(Default)]
struct TerminalDelivery {
    delivery_completed_at: Option<i64>,
    waiting_client: bool,
    visible_text: Vec<(usize, usize, Arc<String>)>,
    visible_stream_started: bool,
    visible_item_offset: usize,
    visible_model_leg: Option<usize>,
    visible_finished_items: Vec<(usize, stravia_runtime_contract::protocol::ir::AiItem)>,
    visible_stream: stravia_protocol_codec::accumulator::StreamResponseAccumulator,
    canonical_output: Option<Vec<stravia_runtime_contract::protocol::ir::AiItem>>,
    visible_committed: bool,
    // Keep the admitted snapshot shared until Gemini projection edits its prefix.
    client_request: Option<std::sync::Arc<AiRequest>>,
    client_output: Option<Vec<stravia_runtime_contract::protocol::ir::AiItem>>,
    client_completion_published: bool,
    prepared_client_completion: Option<(RunObserver, VendorWriteGuards)>,
}

#[derive(Default)]
struct GuardedVendorPublications {
    _guards: Vec<tokio::sync::OwnedRwLockReadGuard<()>>,
    publications: Vec<crate::plugin::VendorPublicationFence>,
    confirmed_sent: std::sync::atomic::AtomicBool,
}

impl GuardedVendorPublications {
    fn ensure_current(&self) -> anyhow::Result<()> {
        for publication in &self.publications {
            publication.ensure_current()?;
        }
        Ok(())
    }

    fn ensure_for_settlement(&self) -> anyhow::Result<()> {
        if !self
            .confirmed_sent
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return self.ensure_current();
        }
        // Sent was strictly validated synchronously at the body poll. A later
        // caller drop or deadline cannot undo delivered bytes, but provider
        // generation revocation still suppresses every result-derived write.
        for publication in &self.publications {
            publication.ensure_generation_current()?;
        }
        Ok(())
    }
}

type VendorWriteGuards = std::sync::Arc<GuardedVendorPublications>;

pub(super) struct StreamDeliveryCompletion(
    tokio::sync::oneshot::Receiver<Option<RunTerminalContext>>,
);

struct ObservedDeliveryStream {
    inner: Pin<Box<dyn Stream<Item = Result<bytes::Bytes, axum::Error>> + Send>>,
    delivery_span: Option<tracing::Span>,
    root: tracing::Span,
    observer: RunObserver,
    protocol: String,
    transport: &'static str,
    status_code: u16,
    terminal: RunTerminalContext,
    stream_completion: Option<StreamDeliveryCompletion>,
    unary_native_items: Vec<serde_json::Value>,
    committed: bool,
    finished: bool,
}

impl ObservedDeliveryStream {
    fn receive_body_chunk(&mut self, bytes: &[u8]) {
        if self.status_code >= 400 || !self.terminal.has_pending_inline_publications() {
            return;
        }
        let Ok(text) = std::str::from_utf8(bytes) else {
            return;
        };
        if self.transport != "sse" {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
                self.unary_native_items
                    .extend(native_delivery_items(&value));
            }
            return;
        }
        // DeliveryAdapter emits complete SseEvent frames, including for buffered
        // delivery. Inspect those existing boundaries, never accumulate a turn or
        // parse ordinary deltas. Only a complete frame returned to the HTTP body
        // consumer constitutes the existing HTTP delivery receipt.
        for frame in text.split_inclusive("\n\n") {
            if !frame.ends_with("\n\n")
                || !(frame.starts_with("event: response.output_item.added\n")
                    || frame.starts_with("event: response.output_item.done\n")
                    || frame.starts_with("event: response.completed\n")
                    || frame.starts_with("event: response.incomplete\n")
                    || frame.starts_with("event: response.failed\n"))
            {
                continue;
            }
            for data in frame.lines().filter_map(|line| line.strip_prefix("data: ")) {
                if data.contains("\"compaction\"")
                    && let Ok(value) = serde_json::from_str::<serde_json::Value>(data)
                {
                    self.terminal.receive_native_event(&self.observer, &value);
                }
            }
        }
    }

    fn finish(&mut self, delivery_status: &'static str, reason: Option<String>) {
        if self.finished {
            return;
        }
        self.finished = true;
        let delivery_span = self.delivery_span.take();
        let root = self.root.clone();
        let delivery_completed_at = (delivery_status == "delivered" && self.status_code < 400)
            .then(|| {
                self.terminal
                    .delivery_completed_at()
                    .unwrap_or_else(|| chrono::Utc::now().timestamp_millis())
            });
        let Some(mut completion) = self.stream_completion.take() else {
            self.terminal.finish_http_delivery(
                &self.observer,
                self.status_code,
                delivery_status,
                reason,
                delivery_completed_at,
            );
            if let Some(span) = delivery_span {
                let status = match delivery_status {
                    "delivered" => "completed",
                    "cancelled" => "cancelled",
                    _ => "error",
                };
                span.record("status", status);
                root.record("status", status);
            }
            return;
        };
        let observer = self.observer.clone();
        let terminal = self.terminal.clone();
        let status_code = self.status_code;
        // HTTP body 的 Drop/EOF 可能早于生成链落盘；协议终态与落盘结果由生产任务裁决。
        let finish = move |result: Result<Option<RunTerminalContext>, ()>| {
            let metric_status = match &result {
                Ok(Some(_)) => "completed",
                Ok(None) if delivery_status == "cancelled" => "cancelled",
                _ => "error",
            };
            match result {
                Ok(Some(terminal)) => {
                    terminal.finish_http_delivery(
                        &observer,
                        status_code,
                        "delivered",
                        None,
                        terminal.delivery_completed_at(),
                    );
                }
                Ok(None) if delivery_status != "delivered" => {
                    terminal.finish_http_delivery(
                        &observer,
                        status_code,
                        delivery_status,
                        reason,
                        None,
                    );
                }
                Ok(None) => terminal.finish_http_delivery(
                    &observer,
                    status_code,
                    "delivery_failed",
                    Some("stream_incomplete".into()),
                    None,
                ),
                Err(()) => terminal.finish_http_delivery(
                    &observer,
                    status_code,
                    "delivery_failed",
                    Some("stream_task_aborted".into()),
                    None,
                ),
            }
            if let Some(span) = delivery_span {
                span.record("status", metric_status);
                root.record("status", metric_status);
            }
        };
        match completion.0.try_recv() {
            Ok(result) => finish(Ok(result)),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => finish(Err(())),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                tokio::spawn(async move {
                    finish(completion.0.await.map_err(|_| ()));
                });
            }
        }
    }
}

fn native_delivery_items(value: &serde_json::Value) -> Vec<serde_json::Value> {
    let native = |item: &&serde_json::Value| {
        item.get("type").and_then(serde_json::Value::as_str) == Some("compaction")
    };
    match value.get("type").and_then(serde_json::Value::as_str) {
        Some("response.output_item.added" | "response.output_item.done") => value
            .get("item")
            .filter(native)
            .cloned()
            .into_iter()
            .collect(),
        Some("response.completed" | "response.incomplete" | "response.failed") => value
            .pointer("/response/output")
            .and_then(serde_json::Value::as_array)
            .map(|items| items.iter().filter(native).cloned().collect())
            .unwrap_or_default(),
        None => value
            .get("output")
            .and_then(serde_json::Value::as_array)
            .map(|items| items.iter().filter(native).cloned().collect())
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn compaction_delivery_event(
    record: &crate::model_turn::CompactionPublication,
    phase: crate::interaction_observation::CompactionPhase,
    error_code: Option<String>,
) -> RunEvent {
    RunEvent::CompactionOperation {
        operation_id: record.operation_id.clone(),
        model_turn_id: record.model_turn_id.clone(),
        attempt_id: None,
        mode: record.mode.clone(),
        phase,
        source_generation_id: record.source_generation_id.clone(),
        source_operation_id: None,
        registration_id: Some(record.record_id.clone()),
        duration_ms: None,
        error_code,
    }
}

impl RunTerminalContext {
    pub(super) fn new(
        generation_node_id: Option<String>,
        generation_root_id: Option<String>,
        client_request: std::sync::Arc<AiRequest>,
        compaction: crate::compaction::Compaction,
        principal: stravia_runtime_contract::Principal,
        compaction_records: crate::model_turn::CompactionPublications,
    ) -> Self {
        Self {
            shared: std::sync::Arc::new(parking_lot::Mutex::new(TerminalDelivery {
                client_request: Some(client_request),
                ..TerminalDelivery::default()
            })),
            generation_node_id,
            generation_root_id,
            generation_committed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            compaction,
            principal,
            compaction_records,
        }
    }

    fn shared(&self) -> parking_lot::MutexGuard<'_, TerminalDelivery> {
        self.shared.lock()
    }

    pub(super) fn delivery_completed_at(&self) -> Option<i64> {
        self.shared().delivery_completed_at
    }

    pub(super) fn set_delivery_completed_at(&self, delivered_at: i64) {
        self.shared()
            .delivery_completed_at
            .get_or_insert(delivered_at);
    }

    pub(super) fn mark_waiting_client(&self) {
        self.shared().waiting_client = true;
    }

    fn waiting_client(&self) -> bool {
        self.shared().waiting_client
    }

    pub(super) fn observe_visible_leg(&self, leg: usize) {
        if self.shared().visible_model_leg == Some(leg) {
            return;
        }
        self.begin_visible_leg();
        self.shared().visible_model_leg = Some(leg);
    }

    fn begin_visible_leg(&self) {
        let mut shared = self.shared();
        let (response, ordinals) =
            std::mem::take(&mut shared.visible_stream).into_ai_response_with_ordinals();
        let offset = shared.visible_item_offset;
        let count = ordinals.iter().max().map_or(0, |ordinal| ordinal + 1);
        shared.visible_finished_items.extend(
            ordinals
                .into_iter()
                .zip(response.items)
                .map(|(ordinal, item)| (offset + ordinal, item)),
        );
        shared.visible_item_offset += count;
    }

    pub(super) fn observe_visible_deltas(
        &self,
        observer: &RunObserver,
        deltas: &[stravia_runtime_contract::protocol::ir::AiStreamDelta],
    ) {
        let mut shared = self.shared();
        shared.visible_committed = true;
        shared.visible_stream_started |= !deltas.is_empty();
        for delta in deltas {
            if let Some((item_ordinal, part_index)) =
                shared.visible_stream.apply_with_identity(delta)
                && let Some(text) =
                    engine::visible_delta_text(delta).filter(|text| !text.is_empty())
            {
                observer.record(RunEvent::ClientVisibleContentDelta {
                    item_ordinal: shared.visible_item_offset + item_ordinal,
                    part_index,
                    text: text.to_owned(),
                });
            }
        }
    }

    fn finish_visible_items(&self, observer: &RunObserver, complete: bool) {
        let items = {
            let mut shared = self.shared();
            if !complete && !shared.visible_committed {
                return;
            }
            if !complete || shared.visible_stream_started {
                shared.canonical_output.take();
                let (response, ordinals) =
                    std::mem::take(&mut shared.visible_stream).into_ai_response_with_ordinals();
                let offset = shared.visible_item_offset;
                let mut items = std::mem::take(&mut shared.visible_finished_items);
                items.extend(
                    ordinals
                        .into_iter()
                        .zip(response.items)
                        .map(|(ordinal, item)| (offset + ordinal, item)),
                );
                items
            } else {
                shared
                    .canonical_output
                    .take()
                    .unwrap_or_default()
                    .into_iter()
                    .enumerate()
                    .collect()
            }
        };
        for (ordinal, item) in items {
            let Some(text) = item.output_text_ref().or_else(|| item.refusal_ref()) else {
                continue;
            };
            let block_id =
                crate::interaction_observation::canonical_item_block_id(observer.run_id(), ordinal);
            let parts = match &item.content {
                stravia_runtime_contract::protocol::ir::MessageContent::Blocks(parts) => parts
                    .iter()
                    .filter_map(|part| serde_json::to_value(part).ok())
                    .collect(),
                stravia_runtime_contract::protocol::ir::MessageContent::Text(text) => {
                    vec![serde_json::json!({"type":"text", "text":text})]
                }
            };
            observer.record(RunEvent::ClientVisibleContent {
                text: text.to_owned(),
                parts,
                block_id: block_id.to_owned(),
                item: serde_json::to_value(&item).expect("canonical item serializes"),
                complete,
            });
        }
    }

    pub(super) fn extend_visible_text(
        &self,
        texts: impl IntoIterator<Item = (usize, usize, Arc<String>)>,
    ) {
        self.shared().visible_text.extend(texts);
    }

    fn take_visible_text(&self) -> Vec<(usize, usize, Arc<String>)> {
        std::mem::take(&mut self.shared().visible_text)
    }

    pub(super) fn stage_client_output(
        &self,
        ingress: stravia_runtime_contract::protocol::ids::ProtocolId,
        response: &stravia_runtime_contract::protocol::ir::AiResponse,
    ) {
        // 诊断比较客户端实际回放的 ingress 形态，不比较交付前的 canonical 分块。
        let mut shared = self.shared();
        shared.canonical_output = Some(response.items.clone());
        if ingress == stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA
        {
            // 编码器交付实际 parts 后再记录诊断前缀。
            return;
        }
        shared.client_output =
            match crate::generation_chain::project_client_history(ingress, response, &mut []) {
                Ok(output) => Some(output),
                Err(error) => {
                    tracing::warn!(%error, "diagnostic client history projection failed");
                    None
                }
            };
    }

    fn stage_gemini_delivery(&self, output: Vec<stravia_runtime_contract::protocol::ir::AiItem>) {
        let mut shared = self.shared();
        let request = shared
            .client_request
            .as_mut()
            .expect("terminal client request");
        if !request.meta.gemini_thought_joins.is_empty() {
            stravia_protocol_codec::codec::google::gemini::decoder::project_client_thoughts(
                std::sync::Arc::make_mut(request),
            );
        }
        let prefix = if crate::generation_chain::has_gemini_tool_calls(&request.items) {
            std::sync::Arc::make_mut(request).items.as_mut_slice()
        } else {
            &mut []
        };
        shared.client_output = Some(crate::generation_chain::project_gemini_history(
            output, prefix,
        ));
    }

    fn has_pending_inline_publications(&self) -> bool {
        self.compaction_records.lock().iter().any(|record| {
            record.receipt == crate::model_turn::CompactionReceipt::Pending
                && matches!(
                    record.mode,
                    crate::interaction_observation::CompactionMode::Inline
                )
        })
    }

    fn receive_native_items(
        &self,
        items: &[serde_json::Value],
        standalone_body_delivered: bool,
    ) -> Vec<crate::model_turn::CompactionPublication> {
        let mut records = self.compaction_records.lock();
        records
            .iter_mut()
            .filter_map(|record| {
                if record.receipt != crate::model_turn::CompactionReceipt::Pending {
                    return None;
                }
                let received = match record.mode {
                    crate::interaction_observation::CompactionMode::Standalone => {
                        standalone_body_delivered
                    }
                    crate::interaction_observation::CompactionMode::Inline => {
                        stravia_runtime_contract::protocol::ir::canonical::native_compaction_item(
                            &record.state,
                        )
                        .is_some_and(|state| items.contains(&state))
                    }
                };
                if !received {
                    return None;
                }
                record.receipt = crate::model_turn::CompactionReceipt::Delivered;
                Some(record.clone())
            })
            .collect()
    }

    fn confirm_native_receipts(
        &self,
        observer: &RunObserver,
        records: Vec<crate::model_turn::CompactionPublication>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        if records.is_empty() {
            return None;
        }
        // Publication is a delivery fact, independent of the enclosing Generation.
        for record in &records {
            observer.record(compaction_delivery_event(
                record,
                crate::interaction_observation::CompactionPhase::Published,
                None,
            ));
        }
        let compaction = self.compaction.clone();
        let principal = self.principal.clone();
        let observer = observer.clone();
        Some(tokio::spawn(async move {
            let ids = records
                .iter()
                .map(|record| record.record_id.clone())
                .collect::<Vec<_>>();
            if let Err(error) = compaction.confirm_delivery(&principal, &ids).await {
                for record in &records {
                    observer.record(compaction_delivery_event(
                        record,
                        crate::interaction_observation::CompactionPhase::DeliveryUnconfirmed,
                        Some(error.code().to_owned()),
                    ));
                }
                tracing::warn!(
                    code = error.code(),
                    "Compaction delivery confirmation failed; durable registration remains pending"
                );
            }
        }))
    }

    fn receive_standalone_completion(&self, observer: &RunObserver) {
        let receipts = self.receive_native_items(&[], true);
        let _ = self.confirm_native_receipts(observer, receipts);
    }

    fn receive_native_event(&self, observer: &RunObserver, value: &serde_json::Value) {
        let items = native_delivery_items(value);
        let receipts = self.receive_native_items(&items, false);
        let _ = self.confirm_native_receipts(observer, receipts);
    }

    /// Publish only from the existing confirmed-Sent settlement seam, while its
    /// Vendor guards are held. Finishing the run must never republish history.
    pub(super) fn publish_client_completion(&self, observer: &RunObserver, delivered_at: i64) {
        let mut shared = self.shared();
        if shared.client_completion_published {
            return;
        }
        shared.delivery_completed_at.get_or_insert(delivered_at);
        shared.client_completion_published = true;
        observer.observe_client_completion(
            &shared
                .client_request
                .as_ref()
                .expect("terminal client request")
                .items,
            shared.client_output.as_deref().unwrap_or_default(),
            delivered_at,
            shared.waiting_client,
        );
        if shared.client_output.is_none() {
            observer.record(RunEvent::ObservationGap {
                reason: "client_history_projection_unavailable".into(),
            });
        }
    }

    fn prepare_client_completion(&self, observer: RunObserver, guards: VendorWriteGuards) {
        self.shared().prepared_client_completion = Some((observer, guards));
    }

    pub(super) fn publish_prepared_client_completion(&self, delivered_at: i64) {
        let prepared = self.shared().prepared_client_completion.take();
        if let Some((observer, guards)) = prepared {
            // The read locks fence epoch revocation; caller/deadline validity
            // must also remain true at the actual synchronous Sent boundary.
            if guards.ensure_current().is_ok() {
                guards
                    .confirmed_sent
                    .store(true, std::sync::atomic::Ordering::Release);
                self.publish_client_completion(&observer, delivered_at);
            }
        }
    }

    fn finish_delivery_associations(&self, observer: &RunObserver) {
        self.shared().prepared_client_completion.take();
        let records = self.compaction_records.lock();
        for record in records
            .iter()
            .filter(|record| record.receipt == crate::model_turn::CompactionReceipt::Pending)
        {
            observer.record(compaction_delivery_event(
                record,
                crate::interaction_observation::CompactionPhase::DeliveryUnconfirmed,
                None,
            ));
        }
    }

    fn finish_http_delivery(
        &self,
        observer: &RunObserver,
        status_code: u16,
        delivery_status: &str,
        reason: Option<String>,
        delivery_completed_at: Option<i64>,
    ) {
        self.finish_visible_items(
            observer,
            delivery_status == "delivered" && status_code < 400,
        );
        observer.record(RunEvent::DeliveryFinished {
            status: delivery_status.to_owned(),
            reason: reason.clone(),
        });
        let status = if delivery_status == "delivered" {
            if self.waiting_client() {
                "waiting_client"
            } else {
                "completed"
            }
        } else if delivery_status == "cancelled" {
            "cancelled"
        } else {
            "failed"
        };
        let delivered = delivery_status == "delivered";
        self.finish_delivery_associations(observer);
        observer.finish(RunOutcome {
            client_output_committed: false,
            delivery: Some(crate::interaction_observation::DeliveryOutcome {
                status: delivery_status.to_owned(),
                reason: reason.clone(),
                completed_at: delivery_completed_at,
            }),
            delivery_completed_at,
            status: status.to_owned(),
            terminal_reason: reason,
            generation_node_id: (delivered
                && self
                    .generation_committed
                    .load(std::sync::atomic::Ordering::Acquire))
            .then(|| self.generation_node_id.clone())
            .flatten(),
            generation_root_id: (delivered
                && self
                    .generation_committed
                    .load(std::sync::atomic::Ordering::Acquire))
            .then(|| self.generation_root_id.clone())
            .flatten(),
        });
    }
}

impl Stream for ObservedDeliveryStream {
    type Item = Result<bytes::Bytes, axum::Error>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        context: &mut TaskContext<'_>,
    ) -> Poll<Option<Self::Item>> {
        match self.inner.as_mut().poll_next(context) {
            Poll::Ready(Some(Ok(bytes))) => {
                self.receive_body_chunk(&bytes);
                if !self.committed && self.status_code < 400 {
                    self.committed = true;
                    self.terminal.shared().visible_committed = true;
                    self.observer.record(RunEvent::ClientOutputCommitted);
                    for (item_ordinal, part_index, text) in self.terminal.take_visible_text() {
                        self.observer.record_visible_delta(
                            item_ordinal,
                            (false, part_index),
                            text.as_str(),
                        );
                    }
                }
                self.observer.record_debug(|| RunEvent::Wire {
                    direction: "platform_to_client".into(),
                    transport: self.transport.into(),
                    protocol: self.protocol.clone(),
                    message_type: "body_chunk".into(),
                    model_turn_id: None,
                    attempt_id: None,
                    status_code: Some(self.status_code),
                    url: None,
                    headers: crate::flight_recorder::WireHeaders::Empty,
                    payload: crate::interaction_observation::WirePayload::Bytes(bytes.clone()),
                });
                Poll::Ready(Some(Ok(bytes)))
            }
            Poll::Ready(Some(Err(error))) => {
                self.finish("delivery_failed", Some(error.to_string()));
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(None) => {
                if self.status_code < 400 {
                    // Standalone results are validated and buffered before delivery;
                    // both JSON and SSE require the complete HTTP body receipt.
                    let receipts = self
                        .terminal
                        .receive_native_items(&self.unary_native_items, true);
                    let _ = self
                        .terminal
                        .confirm_native_receipts(&self.observer, receipts);
                    self.finish("delivered", None);
                } else if self.status_code == 499 {
                    self.finish("cancelled", Some("request_cancelled".into()));
                } else {
                    let reason = format!("http_status_{}", self.status_code);
                    self.finish("delivery_failed", Some(reason));
                }
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for ObservedDeliveryStream {
    fn drop(&mut self) {
        if !self.finished {
            self.finish("cancelled", Some("client_disconnected".into()));
        }
    }
}

fn wrap_observed_delivery(
    response: Response,
    root: tracing::Span,
    observer: RunObserver,
    protocol: String,
    terminal: RunTerminalContext,
    stream_completion: Option<StreamDeliveryCompletion>,
) -> Response {
    let status_code = response.status().as_u16();
    observer.record_debug(|| {
        let headers = crate::interaction_observation::wire_headers_pairs(response.headers());
        RunEvent::Wire {
            direction: "platform_to_client".into(),
            transport: "http".into(),
            protocol: protocol.clone(),
            message_type: "response_head".into(),
            model_turn_id: None,
            attempt_id: None,
            status_code: Some(status_code),
            url: None,
            headers,
            payload: serde_json::Value::Null.into(),
        }
    });
    let transport = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .filter(|value| value.starts_with("text/event-stream"))
        .map_or("http", |_| "sse");
    let (parts, body) = response.into_parts();
    let stream = ObservedDeliveryStream {
        inner: Box::pin(body.into_data_stream()),
        delivery_span: Some(
            tracing::info_span!(target: "stravia::perf", parent: &root, "proxy.client_delivery", status = tracing::field::Empty),
        ),
        root,
        observer,
        protocol,
        transport,
        status_code,
        terminal,
        stream_completion,
        unary_native_items: Vec::new(),
        committed: false,
        finished: false,
    };
    Response::from_parts(parts, axum::body::Body::from_stream(stream))
}

pub(super) struct RunInput {
    pub gateway: Gateway,
    pub executor: std::sync::Arc<dyn crate::agent::ModelTurnExecutor>,
    pub headers: HeaderMap,
    pub envelope: RawEnvelope,
    pub request: AiRequest,
    pub ingress: ProtocolId,
    pub context: RequestContext,
}

pub(super) fn execute(
    input: RunInput,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>> {
    // Erase the run future so callers do not have to prove Send across the entire vendor runtime.
    // Keep the complete run state out of each caller's async frame, including
    // callers that poll directly rather than spawning a separately boxed task.
    Box::pin(async move {
        static REQUESTS: std::sync::LazyLock<crate::performance::ResourceUsage> =
            std::sync::LazyLock::new(|| {
                crate::performance::ResourceUsage::new("requests", "inference_run")
            });
        let request_usage = REQUESTS.lease(1, 0);
        let root = tracing::info_span!(target: "stravia::perf", "proxy.inference_run",
            request_id = input.context.request_id.as_str(), status = tracing::field::Empty);
        execute_observed(input, root.clone(), request_usage)
            .instrument(root)
            .await
    })
}

async fn execute_observed(
    input: RunInput,
    root: tracing::Span,
    request_usage: crate::performance::ResourceLease,
) -> Response {
    let mut request_usage = Some(request_usage);
    let extensions = input.context.extensions.clone();
    let ingress = input.ingress;
    let protocol = input.ingress.to_string();
    if !extensions.contains::<crate::interaction_observation::IngressObserver>() {
        extensions.insert(input.gateway.observation.observe_ingress(IngressStart {
            id: input.context.request_id.clone(),
            method: input.envelope.method.clone(),
            path: input.envelope.path.clone(),
            protocol: protocol.clone(),
        }));
    }
    let response = Run {
        input,
        phase: PhaseTracker::default(),
        inference_run: None,
    }
    .execute()
    .await;
    let response = if let Some(body) = response
        .extensions()
        .get::<crate::interaction_observation::FailureDiagnostic>()
        .and_then(|diagnostic| {
            use stravia_runtime_contract::protocol::ids::Protocol;
            let message = diagnostic.message.as_deref().unwrap_or_default();
            let code = match diagnostic.code.as_deref() {
                Some("allowance_suspended") => "allowance_suspended",
                Some("STRAVIA_SPEND_LIMIT" | "spend_limit") => "api_key_spend_limit_reached",
                Some("STRAVIA_USER_SPEND_LIMIT" | "user_spend_limit") => "user_spend_limit_reached",
                _ => return None,
            };
            Some(match ingress.protocol {
                Protocol::AnthropicMessages => serde_json::json!({
                    "type": "error",
                    "error": {"type": "rate_limit_error", "message": message}
                }),
                Protocol::GoogleGemini => serde_json::json!({
                    "error": {"code": 429, "status": "RESOURCE_EXHAUSTED", "message": message}
                }),
                _ => serde_json::json!({
                    "error": {"type": "insufficient_quota", "code": code, "message": message}
                }),
            })
        }) {
        let (mut parts, _) = response.into_parts();
        parts.headers.remove(axum::http::header::RETRY_AFTER);
        parts.headers.remove(axum::http::header::CONTENT_LENGTH);
        Response::from_parts(parts, axum::body::Body::from(body.to_string()))
    } else {
        response
    };
    if !extensions.contains::<RunObserver>() && response.status().as_u16() >= 400 {
        root.record(
            "status",
            if response.status().as_u16() == 499 {
                "cancelled"
            } else {
                "error"
            },
        );
    }
    if response.status().as_u16() >= 400
        && response.status().as_u16() != 499
        && let Some(observer) = extensions.get::<RunObserver>()
        && let Some(error) = response
            .extensions()
            .get::<crate::interaction_observation::FailureDiagnostic>()
    {
        observer.record_response_failure(error.clone());
    }
    let response = match (
        extensions.get::<RunObserver>(),
        extensions.get::<engine::RunLedger>(),
    ) {
        (Some(observer), Some(ledger)) if extensions.contains::<DeferredWebSocketDelivery>() => {
            extensions.insert(WebSocketRunDelivery {
                root: root.clone(),
                request_usage: request_usage.take(),
                delivery_span: tracing::info_span!(target: "stravia::perf", parent: &root, "proxy.client_delivery", status = tracing::field::Empty),
                observer,
                connection: extensions
                    .get::<crate::interaction_observation::ClientConnectionObservation>(),
                terminal: ledger.terminal.clone(),
                stream_completion: ledger.take_stream_completion(),
                delivery_completed_at: None,
                committed: false,
                finished: false,
                decoder: stravia_protocol_codec::codec::open_responses::parser::ResponsesStreamParser::default(),
            });
            response
        }
        (Some(observer), Some(ledger)) => wrap_observed_delivery(
            response,
            root.clone(),
            observer,
            protocol,
            ledger.terminal.clone(),
            ledger.take_stream_completion(),
        ),
        _ => response,
    };
    if extensions.contains::<DeferredWebSocketDelivery>() {
        response
    } else {
        let (parts, body) = response.into_parts();
        let stream = RootDeliveryStream {
            inner: Box::pin(body.into_data_stream()),
            root,
            request_usage,
        };
        Response::from_parts(parts, axum::body::Body::from_stream(stream))
    }
}

pub(crate) fn decode_error_response(error: impl std::fmt::Display) -> Response {
    engine::error_response(400, &error.to_string())
}

#[cfg(test)]
mod delivery_tests;
#[cfg(test)]
mod tests;
