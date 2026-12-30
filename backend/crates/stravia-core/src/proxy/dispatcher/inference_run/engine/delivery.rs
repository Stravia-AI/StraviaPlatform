use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures::Stream;
use tokio_stream::wrappers::ReceiverStream;

use stravia_protocol_codec::SseEvent;
use stravia_protocol_codec::transform::{ProtocolTransform, StreamEncodeStage, TransformError};
use stravia_runtime_contract::CancellationToken;
use stravia_runtime_contract::protocol::ids::Protocol;
use stravia_runtime_contract::protocol::ids::ProtocolId;
use stravia_runtime_contract::protocol::ir::AiItem;
use stravia_runtime_contract::protocol::ir::AiResponse;
use stravia_runtime_contract::protocol::ir::AiStreamDelta;

use super::RoundOutcome;
use crate::proxy::error_envelope::{CanonicalErrorCode as Code, ProtocolErrorEnvelope};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DeliveryProgress {
    Sent,
    Cancelled,
    ReceiverClosed,
    ProtocolFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BufferedDeliveryProgress {
    Prepared,
    ProtocolFailed,
}

fn json_value_response(status: StatusCode, value: &serde_json::Value) -> Response {
    // `Value::to_string` 走 `serde_json` 预编译的非泛型 `Display` 实现，避免大响应体
    // 在调用方重新展开通用序列化循环，并将生成的 `String` 直接移交给响应体。
    (
        status,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        value.to_string(),
    )
        .into_response()
}

/// 缓冲交付只在绑定结算前暂存实际编码后的 Gemini 模型输出。
#[derive(Clone)]
pub(super) struct GeminiDelivery(pub(super) Vec<AiItem>);

pub(super) struct BufferedDelivery {
    pub(super) response: Response,
    pub(super) progress: BufferedDeliveryProgress,
}

/// Static transport choice for one Inference Run.
///
/// The adapter receives canonical IR only. It owns ingress encoding,
/// backpressure, cancellation and receiver-closure observation, while the Run
/// keeps every lifecycle decision.
pub(super) enum DeliveryAdapter {
    NonStream {
        ingress: ProtocolId,
        egress: ProtocolId,
    },
    Stream {
        ingress: ProtocolId,
        egress: ProtocolId,
        encoder: Box<StreamEncodeStage>,
        failed: bool,
        live: Option<LiveStreamSink>,
    },
}

pub(super) struct LiveStreamRequest {
    pub(super) ingress: ProtocolId,
    pub(super) egress: Option<ProtocolId>,
    pub(super) tx: tokio::sync::mpsc::Sender<Result<String, Infallible>>,
    pub(super) cancellation: CancellationToken,
    pub(super) preflight: tokio::sync::oneshot::Sender<Result<(), RoundOutcome>>,
    pub(super) terminal_delivery: tokio::sync::oneshot::Receiver<i64>,
    pub(super) commit: tokio::sync::oneshot::Receiver<()>,
}

pub(super) struct LiveStreamSink {
    tx: tokio::sync::mpsc::Sender<Result<String, Infallible>>,
    cancellation: CancellationToken,
    preflight: Option<tokio::sync::oneshot::Sender<Result<(), RoundOutcome>>>,
    commit: Option<tokio::sync::oneshot::Receiver<()>>,
    terminal_delivery: Option<tokio::sync::oneshot::Receiver<i64>>,
    committed: bool,
    error_delivered: bool,
}

impl DeliveryAdapter {
    pub(super) fn non_stream(ingress: ProtocolId, egress: Option<ProtocolId>) -> Self {
        // With no compatibility hint the plugin output is canonical IR, so encode
        // directly for the real client ingress without claiming an upstream wire.
        let response_profile = match egress {
            Some(protocol) => protocol,
            None => ingress,
        };
        Self::NonStream {
            ingress,
            egress: response_profile,
        }
    }

    pub(super) fn buffered_stream(ingress: ProtocolId, egress: Option<ProtocolId>) -> Self {
        let response_profile = match egress {
            Some(protocol) => protocol,
            None => ingress,
        };
        Self::Stream {
            ingress,
            egress: response_profile,
            encoder: Box::new(stream_encoder(ingress, response_profile)),
            failed: false,
            live: None,
        }
    }

    pub(super) fn live_stream(request: LiveStreamRequest) -> Self {
        let LiveStreamRequest {
            ingress,
            egress,
            tx,
            cancellation,
            preflight,
            terminal_delivery,
            commit,
        } = request;
        let response_profile = match egress {
            Some(protocol) => protocol,
            None => ingress,
        };
        Self::Stream {
            ingress,
            egress: response_profile,
            encoder: Box::new(stream_encoder(ingress, response_profile)),
            failed: false,
            live: Some(LiveStreamSink {
                tx,
                cancellation,
                preflight: Some(preflight),
                commit: Some(commit),
                terminal_delivery: Some(terminal_delivery),
                committed: false,
                error_delivered: false,
            }),
        }
    }

    pub(super) fn set_response_profile(
        &mut self,
        request: &stravia_runtime_contract::protocol::ir::AiRequest,
        previous_response_id: Option<&str>,
    ) {
        if let Self::Stream { encoder, .. } = self {
            encoder.set_response_profile(request, previous_response_id);
        }
    }

    pub(super) fn begin_output_segment(&mut self) {
        if let Self::Stream { encoder, .. } = self {
            encoder.begin_output_segment();
        }
    }

    pub(super) fn deliver_canonical(
        &mut self,
        response: &AiResponse,
        status: StatusCode,
    ) -> BufferedDelivery {
        match self {
            Self::NonStream { ingress, egress } => {
                let pair = ProtocolTransform::global()
                    .bind(*ingress, *egress)
                    .expect("registered protocol pair");
                match pair.encode_response(response) {
                    Ok(mut output) => {
                        let mut response = json_value_response(status, &output);
                        if ingress.protocol == Protocol::GoogleGemini {
                            let parts = output["candidates"][0]["content"]["parts"]
                                .as_array_mut()
                                .expect("Gemini formatter emits candidate parts");
                            let items = stravia_protocol_codec::codec::google::gemini::decoder::decode_model_parts(std::mem::take(parts));
                            response.extensions_mut().insert(GeminiDelivery(items));
                        }
                        BufferedDelivery {
                            response,
                            progress: BufferedDeliveryProgress::Prepared,
                        }
                    }
                    Err(error) => BufferedDelivery {
                        response: transform_failure(&error).response(ingress.protocol),
                        progress: BufferedDeliveryProgress::ProtocolFailed,
                    },
                }
            }
            Self::Stream {
                ingress,
                encoder,
                failed,
                live,
                ..
            } => {
                debug_assert!(
                    live.is_none(),
                    "live stream cannot be delivered as one body"
                );
                let mut parts = Vec::new();
                let result = encode_events(
                    ingress.protocol,
                    encoder,
                    &super::ai_response_to_deltas(response),
                )
                .and_then(|mut events| {
                    events.extend(encoder.finish()?);
                    Ok(events)
                });
                let progress = match result {
                    Ok(events) => {
                        for event in events {
                            parts.push(event.to_sse_string());
                        }
                        BufferedDeliveryProgress::Prepared
                    }
                    Err(error) => {
                        *failed = true;
                        for event in failure_events(ingress.protocol, encoder, &error) {
                            parts.push(event.to_sse_string());
                        }
                        BufferedDeliveryProgress::ProtocolFailed
                    }
                };
                let mut response = streaming_response(Body::from(parts.join("")));
                if progress == BufferedDeliveryProgress::Prepared
                    && let Some(output) = encoder.take_gemini_history()
                {
                    response.extensions_mut().insert(GeminiDelivery(output));
                }
                BufferedDelivery { response, progress }
            }
        }
    }

    pub(super) async fn send_deltas(&mut self, deltas: &[AiStreamDelta]) -> DeliveryProgress {
        self.send_batch(deltas, None).await
    }

    async fn send_batch(
        &mut self,
        deltas: &[AiStreamDelta],
        before_terminal: Option<&mut (dyn FnMut(Vec<AiItem>) + Send)>,
    ) -> DeliveryProgress {
        let Self::Stream {
            ingress,
            encoder,
            failed,
            live,
            ..
        } = self
        else {
            unreachable!("non-stream delivery cannot send deltas")
        };
        if *failed {
            return DeliveryProgress::ProtocolFailed;
        }
        let sink = live.as_mut().expect("live stream sink");
        if sink.error_delivered {
            return DeliveryProgress::Sent;
        }
        let events = match encode_events(ingress.protocol, encoder, deltas) {
            Ok(events) => events,
            Err(error) => {
                let terminal_events = failure_events(ingress.protocol, encoder, &error);
                *failed = true;
                for event in terminal_events {
                    let progress = send_event(sink, event.to_sse_string()).await;
                    if progress != DeliveryProgress::Sent {
                        return progress;
                    }
                }
                return DeliveryProgress::ProtocolFailed;
            }
        };
        sink.error_delivered = matches!(
            ingress.protocol,
            Protocol::AnthropicMessages | Protocol::GoogleGemini
        ) && deltas
            .iter()
            .any(|delta| matches!(delta, AiStreamDelta::StreamError { .. }));
        // Done 会冲刷最后的签名和调用；在终帧可见前登记严格前缀栅栏。
        if let Some(stage) = before_terminal
            && let Some(output) = encoder.take_gemini_history()
        {
            stage(output);
        }
        for event in events {
            let progress = send_event(
                live.as_mut().expect("live stream sink"),
                event.to_sse_string(),
            )
            .await;
            if progress != DeliveryProgress::Sent {
                return progress;
            }
        }
        DeliveryProgress::Sent
    }

    pub(super) async fn finish_stream(
        &mut self,
        stop_reason: String,
        before_terminal: Option<&mut (dyn FnMut(Vec<AiItem>) + Send)>,
    ) -> DeliveryProgress {
        // Anthropic / Gemini 的错误帧本身就是终帧；Chat 仍须编码 failed 与 [DONE]。
        if let Self::Stream {
            live: Some(sink), ..
        } = self
            && sink.error_delivered
        {
            return DeliveryProgress::Sent;
        }
        let done = [AiStreamDelta::Done { stop_reason }];
        let progress = self.send_batch(&done, before_terminal).await;
        if progress != DeliveryProgress::Sent {
            return progress;
        }
        let Self::Stream {
            encoder,
            failed,
            live,
            ..
        } = self
        else {
            unreachable!("non-stream delivery cannot finish a stream")
        };
        if *failed {
            return DeliveryProgress::ProtocolFailed;
        }
        let events = match encoder.finish() {
            Ok(events) => events,
            Err(_) => {
                *failed = true;
                return DeliveryProgress::ProtocolFailed;
            }
        };
        for event in events {
            let progress = send_event(
                live.as_mut().expect("live stream sink"),
                event.to_sse_string(),
            )
            .await;
            if progress != DeliveryProgress::Sent {
                return progress;
            }
        }
        DeliveryProgress::Sent
    }

    pub(super) fn reset_stream_encoder(&mut self) {
        let Self::Stream {
            ingress,
            egress,
            encoder,
            failed,
            ..
        } = self
        else {
            unreachable!("non-stream delivery has no stream encoder")
        };
        **encoder = stream_encoder(*ingress, *egress);
        *failed = false;
    }

    pub(super) fn fail_before_commit(&mut self, outcome: RoundOutcome) -> bool {
        let Self::Stream { live, .. } = self else {
            return false;
        };
        live.as_mut()
            .and_then(|sink| sink.preflight.take())
            .is_some_and(|preflight| preflight.send(Err(outcome)).is_ok())
    }

    pub(super) fn response_from_receiver(
        receiver: tokio::sync::mpsc::Receiver<Result<String, Infallible>>,
        commit: tokio::sync::oneshot::Sender<()>,
        terminal_delivery: tokio::sync::oneshot::Sender<i64>,
        egress: ProtocolId,
        terminal: Option<super::super::RunTerminalContext>,
    ) -> Response {
        streaming_response(Body::from_stream(CommitOnPollStream::new(
            receiver,
            commit,
            terminal_delivery,
            egress,
            terminal,
            STREAM_KEEPALIVE_INTERVAL,
        )))
    }
    pub(super) fn take_confirmed_terminal_delivery(&mut self) -> Option<i64> {
        let Self::Stream {
            live: Some(live), ..
        } = self
        else {
            return None;
        };
        let receipt = live.terminal_delivery.as_mut()?;
        match receipt.try_recv() {
            Ok(delivered_at) => {
                live.terminal_delivery.take();
                Some(delivered_at)
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => None,
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                live.terminal_delivery.take();
                None
            }
        }
    }

    pub(super) async fn wait_for_terminal_delivery(&mut self) -> Option<i64> {
        let Self::Stream {
            live: Some(live), ..
        } = self
        else {
            return None;
        };
        let terminal_delivery = live.terminal_delivery.take()?;
        tokio::select! {
            // A confirmed terminal receipt wins over subsequent body cancellation.
            biased;
            result = terminal_delivery => result.ok(),
            _ = live.cancellation.cancelled() => None,
        }
    }
}

fn stream_encoder(ingress: ProtocolId, egress: ProtocolId) -> StreamEncodeStage {
    let mut encoder = ProtocolTransform::global()
        .bind(ingress, egress)
        .expect("registered protocol pair")
        .stream()
        .expect("stream-capable protocol pair")
        .into_parts()
        .1;
    encoder.capture_gemini_history();
    encoder
}

fn protocol_error_classification(error: &TransformError) -> (StatusCode, &'static str) {
    match error {
        TransformError::Unsupported { .. } | TransformError::UnsupportedOperation { .. } => {
            (StatusCode::BAD_REQUEST, "STRAVIA_PROTOCOL_UNSUPPORTED")
        }
        TransformError::Wire {
            direction: "client_request",
            ..
        }
        | TransformError::Protocol {
            direction: "client_request",
            ..
        } => (StatusCode::BAD_REQUEST, "STRAVIA_BAD_REQUEST"),
        TransformError::Wire {
            direction: "upstream_response",
            ..
        }
        | TransformError::Protocol {
            direction: "upstream_response",
            ..
        } => (StatusCode::BAD_GATEWAY, "STRAVIA_UPSTREAM_ERROR"),
        TransformError::Wire {
            direction: "upstream_stream",
            ..
        }
        | TransformError::Protocol {
            direction: "upstream_stream",
            ..
        } => (StatusCode::BAD_GATEWAY, "STRAVIA_STREAM_PARSE_ERROR"),
        TransformError::Wire { .. }
        | TransformError::Protocol { .. }
        | TransformError::StreamClosed { .. } => {
            (StatusCode::INTERNAL_SERVER_ERROR, "STRAVIA_INTERNAL_ERROR")
        }
    }
}

fn transform_failure(error: &TransformError) -> ProtocolErrorEnvelope {
    let (status, code) = protocol_error_classification(error);
    ProtocolErrorEnvelope::new(status, code, "Protocol conversion failed.")
}

fn failure_events(
    protocol: Protocol,
    encoder: &mut StreamEncodeStage,
    error: &TransformError,
) -> Vec<SseEvent> {
    let failure = transform_failure(error);
    if protocol == Protocol::OpenResponses {
        // 裸 error 是否仍可发送由持有流状态的编码器决定。
        return encoder.fail(stravia_runtime_contract::protocol::ir::AiError::new(
            stravia_runtime_contract::protocol::ir::AiErrorKind::StreamMidError,
            failure.message,
        ));
    }
    let name = (protocol == Protocol::AnthropicMessages).then_some("error");
    let mut events = vec![SseEvent::new(name, failure.body(protocol).to_string())];
    if protocol == Protocol::OpenAICompatible {
        events.push(SseEvent::new(None, "[DONE]"));
    }
    events
}

fn encode_events(
    protocol: Protocol,
    encoder: &mut StreamEncodeStage,
    deltas: &[AiStreamDelta],
) -> Result<Vec<SseEvent>, TransformError> {
    if protocol == Protocol::GoogleGemini
        && let Some((index, error)) =
            deltas
                .iter()
                .enumerate()
                .find_map(|(index, delta)| match delta {
                    AiStreamDelta::StreamError { error } => Some((index, error)),
                    _ => None,
                })
        // The native encoder owns deterministic parse errors, including the retry flag.
        && !stravia_runtime_contract::protocol::is_platform_stream_parse_error(error)
    {
        let mut events = encoder.encode_deltas(&deltas[..index])?;
        let status = error
            .status_code
            .and_then(|value| StatusCode::from_u16(value).ok())
            .filter(|status| status.as_u16() >= 400)
            .unwrap_or(StatusCode::BAD_GATEWAY);
        let failure =
            match stravia_runtime_contract::redaction::platform_redaction_stream_error(error) {
                Some((code, message)) => ProtocolErrorEnvelope::new(status, code, message),
                None => ProtocolErrorEnvelope::new(
                    status,
                    Code::UpstreamStreamError,
                    "Upstream stream failed.",
                ),
            };
        events.push(SseEvent::new(None, failure.body(protocol).to_string()));
        return Ok(events);
    }
    encoder.encode_deltas(deltas)
}

const STREAM_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
const STREAM_KEEPALIVE_FRAME: &str = ": keepalive\n\n";

struct CommitOnPollStream {
    inner: ReceiverStream<Result<String, Infallible>>,
    commit: Option<tokio::sync::oneshot::Sender<()>>,
    terminal_delivery: Option<tokio::sync::oneshot::Sender<i64>>,
    egress: ProtocolId,
    terminal: Option<super::super::RunTerminalContext>,
    keepalive_interval: Duration,
    keepalive: Pin<Box<tokio::time::Sleep>>,
}

impl CommitOnPollStream {
    fn new(
        receiver: tokio::sync::mpsc::Receiver<Result<String, Infallible>>,
        commit: tokio::sync::oneshot::Sender<()>,
        terminal_delivery: tokio::sync::oneshot::Sender<i64>,
        egress: ProtocolId,
        terminal: Option<super::super::RunTerminalContext>,
        keepalive_interval: Duration,
    ) -> Self {
        Self {
            inner: ReceiverStream::new(receiver),
            commit: Some(commit),
            terminal_delivery: Some(terminal_delivery),
            egress,
            terminal,
            keepalive_interval,
            keepalive: Box::pin(tokio::time::sleep(keepalive_interval)),
        }
    }
}

impl Stream for CommitOnPollStream {
    type Item = Result<String, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let just_committed = if let Some(commit) = self.commit.take() {
            let _ = commit.send(());
            true
        } else {
            false
        };
        let poll = Pin::new(&mut self.inner).poll_next(context);
        match &poll {
            Poll::Ready(Some(Ok(payload))) => {
                let deadline = tokio::time::Instant::now() + self.keepalive_interval;
                self.keepalive.as_mut().reset(deadline);
                if terminal_payload_delivered(self.egress, payload)
                    && let Some(terminal_delivery) = self.terminal_delivery.take()
                {
                    let delivered_at = chrono::Utc::now().timestamp_millis();
                    if let Some(terminal) = &self.terminal {
                        // Queue attribution before exposing the final frame to the
                        // caller; no producer scheduling or async fence lies between.
                        terminal.publish_prepared_client_completion(delivered_at);
                    }
                    let _ = terminal_delivery.send(delivered_at);
                }
                poll
            }
            Poll::Ready(_) => poll,
            Poll::Pending => {
                if just_committed {
                    let deadline = tokio::time::Instant::now() + self.keepalive_interval;
                    self.keepalive.as_mut().reset(deadline);
                }
                if self.keepalive.as_mut().poll(context).is_ready() {
                    let deadline = tokio::time::Instant::now() + self.keepalive_interval;
                    self.keepalive.as_mut().reset(deadline);
                    return Poll::Ready(Some(Ok(STREAM_KEEPALIVE_FRAME.to_owned())));
                }
                Poll::Pending
            }
        }
    }
}

struct DeliveryConfirmedBody {
    inner: axum::body::BodyDataStream,
    task: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
    inner_complete: bool,
    inner_failed: bool,
}

impl Stream for DeliveryConfirmedBody {
    type Item = Result<axum::body::Bytes, axum::Error>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if !self.inner_complete {
            match Pin::new(&mut self.inner).poll_next(context) {
                Poll::Ready(None) => self.inner_complete = true,
                Poll::Ready(Some(Err(error))) => {
                    self.inner_failed = true;
                    self.inner_complete = true;
                    return Poll::Ready(Some(Err(error)));
                }
                poll => return poll,
            }
        }
        if self.inner_failed {
            return Poll::Ready(None);
        }
        let Some(task) = self.task.as_mut() else {
            return Poll::Ready(None);
        };
        match task.as_mut().poll(context) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(()) => {
                self.task = None;
                Poll::Ready(None)
            }
        }
    }
}

pub(super) fn after_body_delivery<F>(response: Response, task: F) -> Response
where
    F: Future<Output = ()> + Send + 'static,
{
    let (parts, body) = response.into_parts();
    let body = Body::from_stream(DeliveryConfirmedBody {
        inner: body.into_data_stream(),
        task: Some(Box::pin(task)),
        inner_complete: false,
        inner_failed: false,
    });
    Response::from_parts(parts, body)
}

fn terminal_payload_delivered(egress: ProtocolId, payload: &str) -> bool {
    match egress.protocol {
        Protocol::OpenAICompatible | Protocol::OpenResponses => {
            payload.lines().any(|line| line.trim() == "data: [DONE]")
        }
        Protocol::AnthropicMessages => {
            payload
                .lines()
                .any(|line| line.trim() == "event: message_stop")
                || payload.contains(r#""type":"message_stop""#)
        }
        Protocol::GoogleGemini => payload.contains(r#""finishReason":"#),
        Protocol::BedrockConverse => false,
        Protocol::CohereChat => payload.contains(r#""type":"message-end""#),
        Protocol::WatsonxTextChat => payload.contains(r#""finish_reason":"#),
        Protocol::GatewayLanguageModel => payload.contains(r#""type":"finish""#),
    }
}

async fn send_event(sink: &mut LiveStreamSink, event: String) -> DeliveryProgress {
    if sink.cancellation.is_cancelled() {
        return DeliveryProgress::Cancelled;
    }
    let result = tokio::select! {
        biased;
        _ = sink.cancellation.cancelled() => DeliveryProgress::Cancelled,
        result = sink.tx.send(Ok(event)) => {
            if result.is_ok() {
                DeliveryProgress::Sent
            } else {
                DeliveryProgress::ReceiverClosed
            }
        }
    };
    if result != DeliveryProgress::Sent {
        return result;
    }
    if let Some(preflight) = sink.preflight.take() {
        if preflight.send(Ok(())).is_err() {
            return DeliveryProgress::ReceiverClosed;
        }
        let Some(commit) = sink.commit.take() else {
            return DeliveryProgress::ReceiverClosed;
        };
        let committed = tokio::select! {
            biased;
            _ = sink.cancellation.cancelled() => DeliveryProgress::Cancelled,
            _ = sink.tx.closed() => DeliveryProgress::ReceiverClosed,
            result = commit => {
                if result.is_ok() {
                    sink.committed = true;
                    DeliveryProgress::Sent
                } else {
                    DeliveryProgress::ReceiverClosed
                }
            }
        };
        if committed != DeliveryProgress::Sent {
            return committed;
        }
    }
    DeliveryProgress::Sent
}

pub(super) fn streaming_response(body: Body) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONNECTION, "keep-alive")
        .body(body)
        .expect("valid streaming response")
}

#[cfg(test)]
mod tests {
    use super::*;
    use stravia_runtime_contract::protocol::ids::ANTHROPIC_MESSAGES_2023_06_01;
    use stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
    use stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24;
    use stravia_runtime_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1;

    type DeliveryReceiver = tokio::sync::mpsc::Receiver<Result<String, Infallible>>;
    type DeliveryPreflight = tokio::sync::oneshot::Receiver<Result<(), RoundOutcome>>;
    type DeliveryCommit = tokio::sync::oneshot::Sender<()>;
    type LiveDelivery = (
        DeliveryAdapter,
        DeliveryReceiver,
        DeliveryPreflight,
        DeliveryCommit,
    );

    fn live_delivery(cancellation: CancellationToken) -> LiveDelivery {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let (preflight_tx, preflight_rx) = tokio::sync::oneshot::channel();
        let (commit_tx, commit_rx) = tokio::sync::oneshot::channel();
        let (_terminal_delivery_tx, terminal_delivery_rx) = tokio::sync::oneshot::channel();
        (
            DeliveryAdapter::live_stream(LiveStreamRequest {
                ingress: OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
                egress: Some(OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1),
                tx,
                cancellation,
                preflight: preflight_tx,
                terminal_delivery: terminal_delivery_rx,
                commit: commit_rx,
            }),
            rx,
            preflight_rx,
            commit_tx,
        )
    }

    #[tokio::test]
    async fn terminal_poll_publishes_before_the_producer_receipt_is_resumed() {
        use crate::interaction_observation::{AdmissionFacts, IngressStart, RunEvent, RunStart};
        use futures::StreamExt;
        use stravia_runtime_contract::protocol::ir::{AiItem, AiRequest, ToolCall};
        let directory = tempfile::tempdir().expect("temporary Gateway");
        let gateway = crate::Gateway::new(crate::config::GatewayConfig {
            data_dir: directory.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .expect("Gateway");
        let observer = gateway
            .observation
            .observe_ingress(IngressStart {
                id: "terminal-poll-run".into(),
                method: "POST".into(),
                path: "/v1/chat/completions".into(),
                protocol: OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1.to_string(),
            })
            .admit(
                RunStart {
                    id: "terminal-poll-run".into(),
                    principal: "owner".into(),
                    api_key_id: None,
                    api_key_name: None,
                    route_id: "route".into(),
                    model_display_name: None,
                    ingress_protocol: OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1.to_string(),
                },
                AdmissionFacts {
                    client_request: (AiRequest::new("model", Vec::new())).into(),
                    has_new_user: true,
                    has_matching_pending_tool_result: false,
                    generation_root_id: None,
                    generation_parent_id: None,
                },
            );
        let terminal = super::super::super::RunTerminalContext::new(
            None,
            None,
            std::sync::Arc::new(AiRequest::new("model", Vec::new())),
            gateway.compaction.clone(),
            stravia_runtime_contract::Principal::new("owner"),
            Default::default(),
        );
        let call = ToolCall {
            id: "terminal-poll-tool".into(),
            name: "inspect".into(),
            arguments: "{}".into(),
            format: Default::default(),
        };
        let mut response = AiResponse::new("response", "model");
        response.items = vec![AiItem::function_call(call.clone())];
        observer.record(RunEvent::ClientToolHandoff {
            tool_id: call.id.to_string(),
            name: call.name.clone(),
            input: None,
        });
        terminal.stage_client_output(OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1, &response);
        terminal.prepare_client_completion(observer, std::sync::Arc::new(Default::default()));
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let (commit_tx, _commit_rx) = tokio::sync::oneshot::channel();
        let (receipt_tx, mut receipt_rx) = tokio::sync::oneshot::channel();
        let response = DeliveryAdapter::response_from_receiver(
            rx,
            commit_tx,
            receipt_tx,
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            Some(terminal.clone()),
        );
        tx.send(Ok("data: [DONE]\n\n".into()))
            .await
            .expect("terminal payload");
        let mut body = response.into_body().into_data_stream();
        body.next()
            .await
            .expect("complete frame")
            .expect("complete bytes");
        // The producer is deterministically gated: no task/future has polled
        // receipt_rx and no settlement has run. Publication must already be
        // queued synchronously by the authoritative terminal-poll callback.
        let _continued = gateway
            .observation
            .observe_ingress(IngressStart {
                id: "terminal-poll-continued".into(),
                method: "POST".into(),
                path: "/v1/chat/completions".into(),
                protocol: OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1.to_string(),
            })
            .admit(
                RunStart {
                    id: "terminal-poll-continued".into(),
                    principal: "owner".into(),
                    api_key_id: None,
                    api_key_name: None,
                    route_id: "route".into(),
                    model_display_name: None,
                    ingress_protocol: OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1.to_string(),
                },
                AdmissionFacts {
                    client_request: (AiRequest::new(
                        "model",
                        vec![
                            AiItem::function_call(call),
                            AiItem::function_call_output(
                                "terminal-poll-tool",
                                serde_json::json!("result"),
                            ),
                        ],
                    ))
                    .into(),
                    has_new_user: false,
                    has_matching_pending_tool_result: true,
                    generation_root_id: None,
                    generation_parent_id: None,
                },
            );
        let delivered_at = terminal.delivery_completed_at().expect("Sent timestamp");
        assert_eq!(receipt_rx.try_recv().expect("receipt queued"), delivered_at);
        terminal.publish_prepared_client_completion(delivered_at + 1);
        assert_eq!(terminal.delivery_completed_at(), Some(delivered_at));
        gateway
            .observation
            .flush()
            .await
            .expect("publication flush");
        let forest = gateway
            .observation
            .query_forest(Default::default())
            .await
            .expect("forest");
        let interactions: Vec<_> = forest
            .roots
            .iter()
            .flat_map(|root| &root.interactions)
            .collect();
        assert_eq!(
            interactions.len(),
            1,
            "publication precedes admission without any producer progress"
        );
        let detail = gateway
            .observation
            .get_interaction(&interactions[0].id, Default::default())
            .await
            .expect("interaction query")
            .expect("interaction");
        let continued = detail
            .runs
            .iter()
            .find(|run| run.id == "terminal-poll-continued")
            .expect("continued run");
        assert_eq!(
            continued.parent_run_id.as_deref(),
            Some("terminal-poll-run")
        );
        gateway.observation.shutdown().await;
    }

    #[tokio::test]
    async fn terminal_receipt_survives_later_cancellation_without_retiming() {
        use futures::StreamExt;
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let (commit_tx, commit_rx) = tokio::sync::oneshot::channel();
        let (terminal_tx, terminal_rx) = tokio::sync::oneshot::channel();
        let (preflight_tx, _preflight_rx) = tokio::sync::oneshot::channel();
        let cancellation = CancellationToken::new();
        let mut delivery = DeliveryAdapter::live_stream(LiveStreamRequest {
            ingress: OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            egress: Some(OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1),
            tx: tx.clone(),
            cancellation: cancellation.clone(),
            preflight: preflight_tx,
            terminal_delivery: terminal_rx,
            commit: commit_rx,
        });
        let response = DeliveryAdapter::response_from_receiver(
            rx,
            commit_tx,
            terminal_tx,
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            None,
        );
        tx.send(Ok("data: [DONE]\n\n".into())).await.unwrap();
        let before = chrono::Utc::now().timestamp_millis();
        let mut body = response.into_body().into_data_stream();
        assert_eq!(
            body.next().await.unwrap().unwrap().as_ref(),
            b"data: [DONE]\n\n"
        );
        let after = chrono::Utc::now().timestamp_millis();
        cancellation.cancel();
        let received_at = delivery.wait_for_terminal_delivery().await.unwrap();
        assert!((before..=after).contains(&received_at));
        assert_eq!(delivery.wait_for_terminal_delivery().await, None);
    }

    #[tokio::test]
    async fn confirmed_terminal_receipt_survives_cancelled_finish() {
        use futures::StreamExt;
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let (commit_tx, commit_rx) = tokio::sync::oneshot::channel();
        let (terminal_tx, terminal_rx) = tokio::sync::oneshot::channel();
        let (preflight_tx, _preflight_rx) = tokio::sync::oneshot::channel();
        let cancellation = CancellationToken::new();
        let mut delivery = DeliveryAdapter::live_stream(LiveStreamRequest {
            ingress: OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            egress: Some(OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1),
            tx: tx.clone(),
            cancellation: cancellation.clone(),
            preflight: preflight_tx,
            terminal_delivery: terminal_rx,
            commit: commit_rx,
        });
        assert_eq!(delivery.take_confirmed_terminal_delivery(), None);
        let response = DeliveryAdapter::response_from_receiver(
            rx,
            commit_tx,
            terminal_tx,
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            None,
        );
        tx.send(Ok("data: [DONE]\n\n".into())).await.unwrap();
        let before = chrono::Utc::now().timestamp_millis();
        let mut body = response.into_body().into_data_stream();
        assert_eq!(
            body.next().await.unwrap().unwrap().as_ref(),
            b"data: [DONE]\n\n"
        );
        let after = chrono::Utc::now().timestamp_millis();
        drop(body);
        cancellation.cancel();
        assert_eq!(
            delivery.finish_stream("stop".into(), None).await,
            DeliveryProgress::Cancelled
        );
        let delivered_at = delivery
            .take_confirmed_terminal_delivery()
            .expect("actual terminal receipt");
        assert!((before..=after).contains(&delivered_at));
        assert_eq!(delivery.take_confirmed_terminal_delivery(), None);
    }

    #[test]
    fn delivery_errors_classify_invalid_wire_by_direction() {
        for (direction, status, code) in [
            (
                "client_request",
                StatusCode::BAD_REQUEST,
                "STRAVIA_BAD_REQUEST",
            ),
            (
                "upstream_response",
                StatusCode::BAD_GATEWAY,
                "STRAVIA_UPSTREAM_ERROR",
            ),
            (
                "upstream_stream",
                StatusCode::BAD_GATEWAY,
                "STRAVIA_STREAM_PARSE_ERROR",
            ),
            (
                "client_response",
                StatusCode::INTERNAL_SERVER_ERROR,
                "STRAVIA_INTERNAL_ERROR",
            ),
        ] {
            let error = TransformError::Wire {
                endpoint: OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
                direction,
                source: anyhow::anyhow!("malformed payload"),
            };
            assert_eq!(protocol_error_classification(&error), (status, code));
            let body = transform_failure(&error).body(Protocol::OpenAICompatible);
            assert_eq!(body["error"]["code"], code);
            assert!(!body.to_string().contains("malformed payload"));
            let google = transform_failure(&error).body(Protocol::GoogleGemini);
            assert_eq!(google["error"]["code"], status.as_u16());
            assert_eq!(google["error"]["details"][0]["reason"], code);

            let protocol_error = TransformError::Protocol {
                endpoint: OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
                direction,
                source: anyhow::anyhow!("protocol violation"),
            };
            assert_eq!(
                protocol_error_classification(&protocol_error),
                (status, code)
            );
        }
        for error in [
            TransformError::Unsupported {
                endpoint: OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            },
            TransformError::UnsupportedOperation {
                endpoint: OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
                operation: "stream",
            },
        ] {
            assert_eq!(
                protocol_error_classification(&error),
                (StatusCode::BAD_REQUEST, "STRAVIA_PROTOCOL_UNSUPPORTED")
            );
        }
        let closed = TransformError::StreamClosed {
            endpoint: OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            direction: "client_response",
        };
        assert_eq!(
            protocol_error_classification(&closed),
            (StatusCode::INTERNAL_SERVER_ERROR, "STRAVIA_INTERNAL_ERROR")
        );
    }

    #[tokio::test]
    async fn non_stream_delivery_omits_cross_protocol_metadata_without_failing() {
        let mut response = AiResponse::new("response", "model");
        response.vendor.passthrough_safe.insert(
            "provider_metadata".into(),
            serde_json::json!({"trace": "opaque"}),
        );
        let mut delivery = DeliveryAdapter::non_stream(
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            Some(ANTHROPIC_MESSAGES_2023_06_01),
        );

        let delivered = delivery.deliver_canonical(&response, StatusCode::OK);

        assert_eq!(delivered.progress, BufferedDeliveryProgress::Prepared);
        assert_eq!(delivered.response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(delivered.response.into_body(), usize::MAX)
            .await
            .expect("delivery body");
        let body: serde_json::Value = serde_json::from_slice(&body).expect("JSON response");
        assert_eq!(body["id"], "response");
        assert_eq!(body["model"], "model");
        assert!(body.get("provider_metadata").is_none());
        assert!(body.get("error").is_none());
    }

    #[tokio::test]
    async fn live_stream_delivery_omits_unknown_deltas_and_preserves_text() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let (preflight_tx, _preflight_rx) = tokio::sync::oneshot::channel();
        let (commit_tx, commit_rx) = tokio::sync::oneshot::channel();
        let (_terminal_delivery_tx, terminal_delivery_rx) = tokio::sync::oneshot::channel();
        commit_tx.send(()).expect("commit receiver");
        let mut delivery = DeliveryAdapter::live_stream(LiveStreamRequest {
            ingress: OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            egress: Some(ANTHROPIC_MESSAGES_2023_06_01),
            tx,
            cancellation: CancellationToken::new(),
            preflight: preflight_tx,
            terminal_delivery: terminal_delivery_rx,
            commit: commit_rx,
        });

        let progress = delivery
            .send_deltas(&[
                AiStreamDelta::Unknown {
                    raw: "event: provider_metadata".into(),
                },
                AiStreamDelta::TextDelta("representable text".into()),
            ])
            .await;

        assert_eq!(progress, DeliveryProgress::Sent);
        let mut events = String::new();
        while let Ok(event) = rx.try_recv() {
            events.push_str(&event.expect("infallible protocol event"));
        }
        assert!(events.contains("representable text"));
        assert!(!events.contains("provider_metadata"));
        assert!(!events.contains("error"));
    }

    #[tokio::test]
    async fn receiver_close_stops_delivery_before_commit() {
        let (mut delivery, receiver, _preflight, _commit) = live_delivery(CancellationToken::new());
        drop(receiver);

        let progress = delivery
            .send_deltas(&[AiStreamDelta::TextDelta("unobserved".into())])
            .await;

        assert_eq!(progress, DeliveryProgress::ReceiverClosed);
    }

    #[tokio::test]
    async fn cancellation_wins_before_delivery_commit() {
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let (mut delivery, _receiver, _preflight, _commit) = live_delivery(cancellation);

        let progress = delivery
            .send_deltas(&[AiStreamDelta::TextDelta("cancelled".into())])
            .await;

        assert_eq!(progress, DeliveryProgress::Cancelled);
    }

    #[tokio::test]
    async fn first_sent_frame_commits_without_retaining_payload() {
        let (mut delivery, mut receiver, preflight, commit) =
            live_delivery(CancellationToken::new());
        commit.send(()).expect("commit receiver");

        let progress = delivery
            .send_deltas(&[AiStreamDelta::TextDelta("visible".into())])
            .await;

        assert_eq!(progress, DeliveryProgress::Sent);
        assert!(preflight.await.expect("preflight sender").is_ok());
        let event = receiver
            .recv()
            .await
            .expect("first wire event")
            .expect("infallible wire event");
        assert!(event.contains("visible"));
    }

    #[test]
    fn committed_protocol_error_is_explicit_in_all_client_streams() {
        use super::super::leg::LegFailure;
        use stravia_runtime_contract::model_turn::ModelTurnError;
        use stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA as GEMINI;
        let code = "STRAVIA_STREAM_PARSE_ERROR";
        let error = LegFailure::ModelTurn(ModelTurnError::new(code, "private diagnostic"))
            .public_stream_error();
        let spoofed = LegFailure::TerminalFault(Some(error.clone())).public_stream_error();
        for ingress in [
            GEMINI,
            ANTHROPIC_MESSAGES_2023_06_01,
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            OPEN_RESPONSES_2026_04_24,
        ] {
            let render = |error| {
                let mut encoder = stream_encoder(ingress, OPEN_RESPONSES_2026_04_24);
                let events = encode_events(
                    ingress.protocol,
                    &mut encoder,
                    &[
                        AiStreamDelta::MessageStart {
                            id: "resp1".into(),
                            model: "model".into(),
                        },
                        AiStreamDelta::StreamError { error },
                    ],
                )
                .unwrap();
                let event = events.last().unwrap();
                let body: serde_json::Value = serde_json::from_str(&event.data).unwrap();
                assert!(!event.data.contains("private diagnostic"));
                assert!(!event.data.contains("__stravia"));
                if ingress == OPEN_RESPONSES_2026_04_24 {
                    assert_eq!(body["type"], "response.failed");
                    body["response"]["error"].clone()
                } else {
                    body["error"].clone()
                }
            };
            let out = render(error.clone());
            assert_eq!(out["retryable"], false, "{ingress}: {out}");
            if ingress == GEMINI {
                assert_eq!(out["status"], "UNAVAILABLE");
                assert_eq!(out["code"], 502);
                assert_eq!(out["details"][0]["reason"], code);
            } else if ingress == OPEN_RESPONSES_2026_04_24 {
                assert_eq!(out["code"], "invalid_upstream_response");
            } else {
                assert_eq!(
                    out["type"],
                    if ingress == ANTHROPIC_MESSAGES_2023_06_01 {
                        "api_error"
                    } else {
                        "server_error"
                    }
                );
                assert_eq!(out["code"], code);
            }
            let fake = render(spoofed.clone());
            assert_ne!(fake["retryable"], false, "{ingress}: {fake}");
        }
    }

    #[test]
    fn stream_errors_use_the_client_protocol() {
        use stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA as GEMINI;
        use stravia_runtime_contract::protocol::ir::{AiError, AiErrorKind};
        for ingress in [
            GEMINI,
            ANTHROPIC_MESSAGES_2023_06_01,
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            OPEN_RESPONSES_2026_04_24,
        ] {
            let mut encoder = stream_encoder(ingress, ingress);
            let mut error = AiError::new(AiErrorKind::StreamMidError, "upstream interrupted");
            error.status_code = Some(503);
            let events = encode_events(
                ingress.protocol,
                &mut encoder,
                &[AiStreamDelta::StreamError { error }],
            )
            .unwrap();
            let last = events.last().expect("error frame");
            match ingress.protocol {
                Protocol::GoogleGemini => {
                    assert!(last.event.is_none());
                    let body: serde_json::Value = serde_json::from_str(&last.data).unwrap();
                    assert_eq!(body["error"]["status"], "UNAVAILABLE");
                    assert_eq!(
                        body["error"]["details"][0]["reason"],
                        "upstream_stream_error"
                    );
                }
                Protocol::AnthropicMessages => assert_eq!(last.event.as_deref(), Some("error")),
                Protocol::OpenAICompatible => {
                    let mut terminal = encoder
                        .encode_deltas(&[AiStreamDelta::Done {
                            stop_reason: "failed".into(),
                        }])
                        .unwrap();
                    terminal.extend(encoder.finish().unwrap());
                    assert!(
                        terminal
                            .iter()
                            .any(|event| event.data.contains(r#""finish_reason":"failed""#))
                    );
                    assert_eq!(terminal.last().unwrap().data, "[DONE]");
                    assert!(events.iter().any(|event| event.data.contains("\"error\"")));
                }
                Protocol::OpenResponses => {
                    assert!(
                        events
                            .iter()
                            .any(|event| event.event.as_deref() == Some("error"))
                    );
                    assert!(
                        events
                            .iter()
                            .any(|event| event.event.as_deref() == Some("response.failed"))
                    );
                }
                _ => unreachable!(),
            }
        }
    }

    #[tokio::test]
    async fn open_responses_upstream_error_keeps_failed_terminal_sequence() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(32);
        let (preflight_tx, _preflight_rx) = tokio::sync::oneshot::channel();
        let (commit_tx, commit_rx) = tokio::sync::oneshot::channel();
        let (_terminal_delivery_tx, terminal_delivery_rx) = tokio::sync::oneshot::channel();
        commit_tx.send(()).expect("commit receiver");
        let mut delivery = DeliveryAdapter::live_stream(LiveStreamRequest {
            ingress: OPEN_RESPONSES_2026_04_24,
            egress: Some(ANTHROPIC_MESSAGES_2023_06_01),
            tx,
            cancellation: CancellationToken::new(),
            preflight: preflight_tx,
            terminal_delivery: terminal_delivery_rx,
            commit: commit_rx,
        });

        let progress = delivery
            .send_deltas(&[
                AiStreamDelta::TextDelta("already delivered".into()),
                AiStreamDelta::StreamError {
                    error: stravia_runtime_contract::protocol::ir::AiError::new(
                        stravia_runtime_contract::protocol::ir::AiErrorKind::StreamMidError,
                        "upstream interrupted",
                    ),
                },
            ])
            .await;
        assert_eq!(
            delivery.finish_stream("stop".into(), None).await,
            DeliveryProgress::Sent
        );
        let mut wire = String::new();
        while let Ok(event) = rx.try_recv() {
            wire.push_str(&event.expect("infallible protocol event"));
        }

        assert_eq!(progress, DeliveryProgress::Sent);
        assert!(wire.contains("already delivered"));
        assert!(wire.contains("event: response.failed"));
        assert!(!wire.contains("event: error"));
        assert!(!wire.contains("event: response.completed"));
        assert!(wire.contains("data: [DONE]"));
    }
    #[tokio::test]
    async fn buffered_delivery_task_waits_for_the_complete_body() {
        let (delivered, mut delivered_rx) = tokio::sync::oneshot::channel();
        let response =
            after_body_delivery((StatusCode::OK, "payload").into_response(), async move {
                let _ = delivered.send(());
            });

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read response body");

        assert_eq!(body, "payload");
        assert_eq!(delivered_rx.try_recv(), Ok(()));
    }

    #[tokio::test]
    async fn dropping_a_buffered_body_discards_its_delivery_task() {
        let (delivered, mut delivered_rx) = tokio::sync::oneshot::channel();
        let response =
            after_body_delivery((StatusCode::OK, "payload").into_response(), async move {
                let _ = delivered.send(());
            });

        drop(response);
        tokio::task::yield_now().await;

        assert!(matches!(
            delivered_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ));
    }

    #[test]
    fn terminal_delivery_detection_covers_every_sse_egress() {
        assert!(terminal_payload_delivered(
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            "data: [DONE]\n\n"
        ));
        assert!(terminal_payload_delivered(
            OPEN_RESPONSES_2026_04_24,
            "data: [DONE]\n\n"
        ));
        assert!(terminal_payload_delivered(
            ANTHROPIC_MESSAGES_2023_06_01,
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        ));
        assert!(terminal_payload_delivered(
            GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
            "data: {\"candidates\":[{\"finishReason\":\"STOP\"}]}\n\n"
        ));
    }

    #[tokio::test]
    async fn commit_on_poll_stream_emits_sse_keepalive_during_idle_without_triggering_terminal() {
        use futures::StreamExt;

        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let (commit_tx, commit_rx) = tokio::sync::oneshot::channel();
        let (terminal_tx, mut terminal_rx) = tokio::sync::oneshot::channel();
        let mut stream = CommitOnPollStream::new(
            rx,
            commit_tx,
            terminal_tx,
            OPEN_RESPONSES_2026_04_24,
            None,
            Duration::from_millis(25),
        );

        tx.send(Ok("event: response.output_text.delta\ndata: {}\n\n".into()))
            .await
            .unwrap();
        let first = stream.next().await.unwrap().unwrap();
        assert!(first.contains("response.output_text.delta"));
        assert_eq!(commit_rx.await, Ok(()));
        assert!(matches!(
            terminal_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));

        // Idle past keepalive interval produces an SSE comment frame without terminal delivery.
        let keepalive = tokio::time::timeout(Duration::from_secs(1), stream.next())
            .await
            .expect("keepalive frame should arrive")
            .unwrap()
            .unwrap();
        assert_eq!(keepalive, STREAM_KEEPALIVE_FRAME);
        assert!(matches!(
            terminal_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));

        // Subsequent terminal frame still publishes terminal delivery and ends cleanly.
        tx.send(Ok("data: [DONE]\n\n".into())).await.unwrap();
        drop(tx);
        let done = stream.next().await.unwrap().unwrap();
        assert_eq!(done, "data: [DONE]\n\n");
        assert!(terminal_rx.try_recv().is_ok());
        assert!(stream.next().await.is_none());
    }
}
