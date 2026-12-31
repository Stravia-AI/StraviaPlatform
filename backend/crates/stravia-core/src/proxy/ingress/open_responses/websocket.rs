//! Open Responses 2026-04-24 WebSocket transport.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::proxy::error_envelope::ProtocolErrorEnvelope;
use crate::proxy::ingress::ProtocolJson;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use bytes::{Bytes, BytesMut};
use futures::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::Value;
use tokio::sync::mpsc;
use tungstenite_deflate::protocol::frame::{CloseFrame, coding::CloseCode};
use tungstenite_deflate::{Message, Utf8Bytes};

use crate::Gateway;
use crate::proxy::context::RequestContext;
use stravia_runtime_contract::CancellationToken;
use stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24;

mod upgrade;
use upgrade::{Socket, Upgrade};

const MAX_MESSAGE_BYTES: usize = 100 * 1024 * 1024;
const OUTGOING_QUEUE_CAPACITY: usize = 64;
const CONNECTION_TTL: Duration = Duration::from_secs(60 * 60);
const WRITER_SHUTDOWN_GRACE: Duration = Duration::from_secs(1);
const RUN_DEADLINE: Duration = Duration::from_secs(300);

#[derive(Clone, Debug)]
pub struct AllowedWebSocketOrigins {
    allow_any: bool,
    origins: Arc<HashSet<String>>,
}

impl AllowedWebSocketOrigins {
    pub fn new(origins: impl IntoIterator<Item = String>) -> Self {
        let origins: HashSet<String> = origins
            .into_iter()
            .map(|origin| origin.trim().to_owned())
            .filter(|origin| !origin.is_empty())
            .collect();
        Self {
            allow_any: origins.contains("*"),
            origins: Arc::new(origins),
        }
    }

    pub(crate) fn allows(&self, origin: &str) -> bool {
        self.allow_any || self.origins.contains(origin)
    }
}

fn ws_wire(
    direction: &str,
    message_type: &str,
    payload: impl Into<crate::interaction_observation::WirePayload>,
) -> crate::interaction_observation::RunEvent {
    crate::interaction_observation::RunEvent::Wire {
        direction: direction.into(),
        transport: "websocket".into(),
        protocol: OPEN_RESPONSES_2026_04_24.to_string(),
        message_type: message_type.into(),
        model_turn_id: None,
        attempt_id: None,
        status_code: None,
        url: Some("/v1/responses".into()),
        headers: crate::flight_recorder::WireHeaders::Empty,
        payload: payload.into(),
    }
}

fn handshake_ingress(
    gateway: &Gateway,
    headers: &HeaderMap,
) -> crate::interaction_observation::IngressObserver {
    let observer =
        gateway
            .observation
            .observe_ingress(crate::interaction_observation::IngressStart {
                id: stravia_runtime_contract::identifier::new_id(),
                method: "GET".into(),
                path: "/v1/responses".into(),
                protocol: OPEN_RESPONSES_2026_04_24.to_string(),
            });
    observer.record_debug(|| crate::interaction_observation::RunEvent::Wire {
        direction: "client_to_platform".into(),
        transport: "http".into(),
        protocol: OPEN_RESPONSES_2026_04_24.to_string(),
        message_type: "request_head".into(),
        model_turn_id: None,
        attempt_id: None,
        status_code: None,
        url: Some("/v1/responses".into()),
        headers: crate::interaction_observation::wire_headers_pairs(headers),
        payload: Value::Null.into(),
    });
    observer
}

struct PendingHandshakeRequest {
    recorded_at: i64,
    headers: crate::flight_recorder::WireHeaders,
}

struct PendingHandshake {
    request: PendingHandshakeRequest,
    response_recorded_at: i64,
    response_status: u16,
    response_headers: crate::flight_recorder::WireHeaders,
}

fn websocket_ingress(
    gateway: &Gateway,
    pending_handshake: Option<PendingHandshake>,
) -> crate::interaction_observation::IngressObserver {
    let observer =
        gateway
            .observation
            .observe_ingress(crate::interaction_observation::IngressStart {
                id: stravia_runtime_contract::identifier::new_id(),
                method: "WEBSOCKET".into(),
                path: "/v1/responses".into(),
                protocol: OPEN_RESPONSES_2026_04_24.to_string(),
            });
    if let Some(handshake) = pending_handshake {
        observer.record_debug_at(handshake.request.recorded_at, || {
            crate::interaction_observation::RunEvent::Wire {
                direction: "client_to_platform".into(),
                transport: "http".into(),
                protocol: OPEN_RESPONSES_2026_04_24.to_string(),
                message_type: "handshake_request".into(),
                model_turn_id: None,
                attempt_id: None,
                status_code: None,
                url: Some("/v1/responses".into()),
                headers: handshake.request.headers,
                payload: Value::Null.into(),
            }
        });
        observer.record_debug_at(handshake.response_recorded_at, || {
            crate::interaction_observation::RunEvent::Wire {
                direction: "platform_to_client".into(),
                transport: "http".into(),
                protocol: OPEN_RESPONSES_2026_04_24.to_string(),
                message_type: "handshake_response".into(),
                model_turn_id: None,
                attempt_id: None,
                status_code: Some(handshake.response_status),
                url: Some("/v1/responses".into()),
                headers: handshake.response_headers,
                payload: Value::Null.into(),
            }
        });
    }
    observer
}

/// Authenticate and validate connection-scoped headers before upgrading. Invalid
/// plugin declarations return HTTP 400; each response.create uses the same headers.
pub async fn handler(
    upgrade: Result<Upgrade, Response>,
    State(gateway): State<Gateway>,
    headers: HeaderMap,
    origins: Option<Extension<AllowedWebSocketOrigins>>,
) -> Response {
    let pending_handshake_request = Some(PendingHandshakeRequest {
        recorded_at: chrono::Utc::now().timestamp_millis(),
        headers: crate::interaction_observation::wire_headers_pairs_for_async(&headers),
    });
    if let Some(origin) = headers
        .get(axum::http::header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        && !origins
            .as_ref()
            .is_some_and(|origins| origins.allows(origin))
    {
        let ingress = handshake_ingress(&gateway, &headers);
        let response = super::responses::protocol_error(
            StatusCode::FORBIDDEN,
            "origin_not_allowed",
            None,
            "WebSocket Origin is not allowed.",
        );
        return crate::proxy::ingress::observation::reject(
            ingress,
            "protocol",
            "origin_not_allowed",
            response,
        );
    }
    let upgrade = match upgrade {
        Ok(upgrade) => upgrade,
        Err(rejection) => {
            let status = rejection.status();
            let code = if status.is_server_error() {
                "server_error"
            } else {
                "invalid_request"
            };
            return crate::proxy::ingress::observation::reject(
                handshake_ingress(&gateway, &headers),
                "protocol",
                code,
                super::responses::protocol_error(status, code, None, "WebSocket upgrade failed."),
            );
        }
    };
    if let Err(response) = super::responses::authenticate(&gateway, &headers).await {
        let ingress = handshake_ingress(&gateway, &headers);
        return crate::proxy::ingress::observation::reject(
            ingress,
            "authentication",
            "authentication_error",
            *response,
        );
    }

    if let Err(message) = crate::proxy::skip_injection::parse(&headers) {
        let ingress = handshake_ingress(&gateway, &headers);
        let code = "invalid_skip_injection";
        let response =
            super::responses::protocol_error(StatusCode::BAD_REQUEST, code, None, message);
        return crate::proxy::ingress::observation::reject(ingress, "protocol", code, response);
    }

    let (handshake_sender, handshake_receiver) = tokio::sync::oneshot::channel();
    let response = upgrade.on_upgrade(MAX_MESSAGE_BYTES, move |socket| async move {
        let pending_handshake = handshake_receiver.await.unwrap_or(None);
        serve(socket, gateway, headers, pending_handshake).await;
    });
    let pending_handshake = pending_handshake_request.map(|request| PendingHandshake {
        request,
        response_recorded_at: chrono::Utc::now().timestamp_millis(),
        response_status: response.status().as_u16(),
        response_headers: crate::interaction_observation::wire_headers_pairs_for_async(
            response.headers(),
        ),
    });
    let _ = handshake_sender.send(pending_handshake);
    response
}

struct OutgoingMessage {
    message: Message,
    delivered: Option<tokio::sync::oneshot::Sender<()>>,
    run_delivery: Option<Arc<Mutex<crate::proxy::dispatcher::WebSocketRunDelivery>>>,
}

type SharedRunDelivery =
    Arc<Mutex<Option<Arc<Mutex<crate::proxy::dispatcher::WebSocketRunDelivery>>>>>;

#[derive(Clone, Debug, Default)]
struct StreamForwardProgress {
    response: Option<Value>,
    next_sequence_number: u64,
    terminal_failure: Option<String>,
}

impl StreamForwardProgress {
    fn observe_delivered(&mut self, event: &str) {
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        if let Some((kind, sequence)) = crate::proxy::ingress::host_json::event(event)
            && !matches!(kind, "response.created" | "response.failed")
        {
            self.observe_sequence(sequence);
            return;
        }
        let Ok(mut body) = crate::proxy::ingress::host_json::parse_value(event.as_bytes()) else {
            return;
        };
        self.observe_sequence(body.get("sequence_number").and_then(Value::as_u64));
        if body.get("type").and_then(Value::as_str) == Some("response.created") {
            self.response = body.get_mut("response").map(Value::take);
        }
        if body.get("type").and_then(Value::as_str) == Some("response.failed") {
            self.terminal_failure = Some(
                body.pointer("/response/error/code")
                    .and_then(Value::as_str)
                    .unwrap_or("response_failed")
                    .to_owned(),
            );
        }
    }

    fn observe_sequence(&mut self, sequence: Option<u64>) {
        if let Some(number) = sequence {
            self.next_sequence_number = self.next_sequence_number.max(number + 1);
        }
    }
}

fn terminal_event(text: &str) -> bool {
    let terminal = |kind: &str| {
        matches!(
            kind,
            "response.completed" | "response.failed" | "response.incomplete"
        )
    };
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    if let Some((kind, _)) = crate::proxy::ingress::host_json::event(text) {
        return terminal(kind);
    }
    crate::proxy::ingress::host_json::parse_value(text.as_bytes())
        .ok()
        .is_some_and(|event| {
            event
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(terminal)
        })
}

async fn serve(
    socket: Socket,
    gateway: Gateway,
    headers: HeaderMap,
    mut pending_handshake: Option<PendingHandshake>,
) {
    let (mut sink, mut source) = socket.split();
    let (outgoing, mut outgoing_rx) = mpsc::channel::<OutgoingMessage>(OUTGOING_QUEUE_CAPACITY);
    let terminal_started = Arc::new(AtomicBool::new(false));
    let writer_terminal_started = terminal_started.clone();
    let run_finished = Arc::new(tokio::sync::Notify::new());
    let writer = tokio::spawn(async move {
        while let Some(message) = outgoing_rx.recv().await {
            if let Message::Text(text) = &message.message
                && terminal_event(text)
            {
                writer_terminal_started.store(true, Ordering::Release);
            }
            // Utf8Bytes clones share the frame bytes; keep the successful-send
            // observation without copying the wire payload.
            let sent_text = message
                .run_delivery
                .as_ref()
                .and_then(|_| match &message.message {
                    Message::Text(text) => Some(text.clone()),
                    _ => None,
                });
            if sink.send(message.message).await.is_err() {
                break;
            }
            if let (Some(delivery), Some(text)) = (message.run_delivery, sent_text) {
                // The authoritative socket Sent seam, before ACK can wake a
                // forwarding task or a continuation can rely on this output.
                delivery.lock().sent_text(&text);
            }
            if let Some(delivered) = message.delivered {
                let _ = delivered.send(());
            }
        }
    });
    let in_flight = Arc::new(AtomicBool::new(false));
    let cancellation = Arc::new(Mutex::new(None::<CancellationToken>));
    let active_observer = Arc::new(Mutex::new(
        None::<crate::interaction_observation::RunObserver>,
    ));
    let active_delivery: SharedRunDelivery = Arc::new(Mutex::new(None));
    let shutdown = gateway.lifecycle.cancellation.clone();
    let connection_observation = crate::interaction_observation::ClientConnectionObservation::new(
        gateway.observation.clone(),
    );

    let read_loop = async {
        while let Some(message) = source.next().await {
            let Ok(message) = message else {
                break;
            };
            match message {
                Message::Text(text) => {
                    let request_context =
                        RequestContext::new(OPEN_RESPONSES_2026_04_24, RUN_DEADLINE);
                    if request_context.cancellation.is_cancelled() {
                        break;
                    }
                    request_context
                        .extensions
                        .insert(connection_observation.clone());
                    let ingress = websocket_ingress(&gateway, pending_handshake.take());
                    let parsed = crate::proxy::ingress::host_json::parse_value(text.as_bytes());
                    ingress.record_debug(|| {
                        ws_wire(
                            "client_to_platform",
                            "text",
                            super::responses::observed_input(
                                parsed.as_ref().ok(),
                                text.clone().into(),
                            ),
                        )
                    });
                    let Ok(mut event) = parsed else {
                        if send_error(
                            &outgoing,
                            400,
                            "invalid_request",
                            "WebSocket message must be valid JSON.",
                        )
                        .await
                        {
                            ingress.record_debug(|| {
                                ws_wire(
                                    "platform_to_client",
                                    "text",
                                    Value::String(
                                        error_body(
                                            400,
                                            "invalid_request",
                                            "WebSocket message must be valid JSON.",
                                        )
                                        .to_string(),
                                    ),
                                )
                            });
                        }
                        ingress.reject(crate::interaction_observation::RejectedOutcome {
                            stage: "decode".into(),
                            code: "invalid_request".into(),
                            status_code: 400,
                            failure: Some(
                                crate::interaction_observation::FailureDiagnostic::platform(
                                    "invalid_request",
                                    "WebSocket message must be valid JSON.",
                                    400,
                                ),
                            ),
                        });
                        continue;
                    };
                    if event.get("type").and_then(Value::as_str) != Some("response.create") {
                        if send_error(
                            &outgoing,
                            400,
                            "invalid_request",
                            "WebSocket message type must be response.create.",
                        )
                        .await
                        {
                            ingress.record_debug(|| {
                                ws_wire(
                                    "platform_to_client",
                                    "text",
                                    Value::String(
                                        error_body(
                                            400,
                                            "invalid_request",
                                            "WebSocket message type must be response.create.",
                                        )
                                        .to_string(),
                                    ),
                                )
                            });
                        }
                        ingress.reject(crate::interaction_observation::RejectedOutcome {
                            stage: "protocol".into(),
                            code: "invalid_request".into(),
                            status_code: 400,
                            failure: Some(
                                crate::interaction_observation::FailureDiagnostic::platform(
                                    "invalid_request",
                                    "WebSocket message type must be response.create.",
                                    400,
                                ),
                            ),
                        });
                        continue;
                    }
                    // A terminal frame may reach the client before delivery bookkeeping
                    // finishes. Serialize that handoff, but still reject overlapping turns.
                    loop {
                        let finished = run_finished.notified();
                        if !in_flight.load(Ordering::Acquire)
                            || !terminal_started.load(Ordering::Acquire)
                        {
                            break;
                        }
                        finished.await;
                    }
                    if in_flight.swap(true, Ordering::AcqRel) {
                        if send_error(
                            &outgoing,
                            409,
                            "response_in_progress",
                            "A response is already in progress on this connection.",
                        )
                        .await
                        {
                            ingress.record_debug(|| {
                                ws_wire(
                                    "platform_to_client",
                                    "text",
                                    Value::String(
                                        error_body(
                                            409,
                                            "response_in_progress",
                                            "A response is already in progress on this connection.",
                                        )
                                        .to_string(),
                                    ),
                                )
                            });
                        }
                        ingress.reject(crate::interaction_observation::RejectedOutcome {
                            stage: "admission".into(),
                            code: "response_in_progress".into(),
                            status_code: 409,
                            failure: Some(
                                crate::interaction_observation::FailureDiagnostic::platform(
                                    "response_in_progress",
                                    "A response is already in progress on this connection.",
                                    409,
                                ),
                            ),
                        });
                        continue;
                    }
                    terminal_started.store(false, Ordering::Release);
                    {
                        let Some(object) = event.as_object_mut() else {
                            in_flight.store(false, Ordering::Release);
                            if send_error(
                                &outgoing,
                                400,
                                "invalid_request",
                                "response.create must be an object.",
                            )
                            .await
                            {
                                ingress.record_debug(|| {
                                    ws_wire(
                                        "platform_to_client",
                                        "text",
                                        Value::String(
                                            error_body(
                                                400,
                                                "invalid_request",
                                                "response.create must be an object.",
                                            )
                                            .to_string(),
                                        ),
                                    )
                                });
                            }
                            ingress.reject(crate::interaction_observation::RejectedOutcome {
                                stage: "decode".into(),
                                code: "invalid_request".into(),
                                status_code: 400,
                                failure: Some(
                                    crate::interaction_observation::FailureDiagnostic::platform(
                                        "invalid_request",
                                        "response.create must be an object.",
                                        400,
                                    ),
                                ),
                            });
                            continue;
                        };
                        object.remove("type");
                        object.insert("stream".into(), Value::Bool(true));
                    }
                    let gateway = gateway.clone();
                    let headers = headers.clone();
                    let outgoing = outgoing.clone();
                    let in_flight = in_flight.clone();
                    let run_finished = run_finished.clone();
                    let cancellation_slot = cancellation.clone();
                    let active_observer = active_observer.clone();
                    request_context.extensions.insert(ingress);
                    crate::proxy::dispatcher::defer_websocket_delivery(&request_context);
                    let request_cancellation = request_context.cancellation.clone();
                    let timeout_context = request_context.clone();
                    *cancellation_slot.lock() = Some(request_cancellation.clone());
                    let progress = Arc::new(Mutex::new(StreamForwardProgress::default()));
                    let delivery_slot = active_delivery.clone();
                    tokio::spawn(async move {
                        let deadline = request_context.deadline.clone();
                        let timed_out = tokio::select! {
                            () = forward_response(
                                gateway,
                                headers,
                                request_context,
                                event,
                                ResponseForwardSinks {
                                    outgoing: &outgoing,
                                    progress: &progress,
                                    active_observer: &active_observer,
                                    delivery_slot: &delivery_slot,
                                },
                            ) => false,
                            () = deadline.wait() => true,
                        };
                        if timed_out {
                            request_cancellation.cancel();
                            if active_observer.lock().is_none()
                                && let Some(observer) = timeout_context
                                    .extensions
                                    .get::<crate::interaction_observation::RunObserver>(
                                )
                            {
                                *active_observer.lock() = Some(observer);
                            }
                            if tokio::time::timeout(
                                WRITER_SHUTDOWN_GRACE,
                                send_run_timeout(
                                    &outgoing,
                                    &progress,
                                    &delivery_slot,
                                    &active_observer,
                                ),
                            )
                            .await
                            .is_err()
                            {
                                tracing::debug!(
                                    "run-timeout notification exceeded writer shutdown grace"
                                );
                            }
                        }
                        *cancellation_slot.lock() = None;
                        *active_observer.lock() = None;
                        *delivery_slot.lock() = None;
                        in_flight.store(false, Ordering::Release);
                        run_finished.notify_waiters();
                    });
                }
                Message::Ping(payload) => {
                    let observer = active_observer.lock().clone();
                    let observed_payload = observer.as_ref().map(|_| payload.clone());
                    if let (Some(observer), Some(observed_payload)) =
                        (&observer, observed_payload.as_ref())
                    {
                        observer.record_debug(|| ws_wire(
                            "client_to_platform",
                            "ping",
                            serde_json::json!({"encoding":"base64","data":base64::Engine::encode(&base64::engine::general_purpose::STANDARD, observed_payload)}),
                        ));
                    }
                    let (delivered, delivered_rx) = tokio::sync::oneshot::channel();
                    if outgoing
                        .send(OutgoingMessage {
                            message: Message::Pong(payload),
                            delivered: Some(delivered),
                            run_delivery: None,
                        })
                        .await
                        .is_err()
                        || delivered_rx.await.is_err()
                    {
                        break;
                    }
                    if let (Some(observer), Some(observed_payload)) = (observer, observed_payload) {
                        observer.record_debug(|| ws_wire(
                            "platform_to_client",
                            "pong",
                            serde_json::json!({"encoding":"base64","data":base64::Engine::encode(&base64::engine::general_purpose::STANDARD, observed_payload)}),
                        ));
                    }
                }
                Message::Pong(payload) => {
                    if let Some(observer) = active_observer.lock().clone() {
                        observer.record_debug(|| ws_wire(
                            "client_to_platform",
                            "pong",
                            serde_json::json!({"encoding":"base64","data":base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &payload)}),
                        ));
                    }
                }
                Message::Close(frame) => {
                    if let Some(observer) = active_observer.lock().clone() {
                        observer.record_debug(|| {
                            ws_wire(
                                "client_to_platform",
                                "close",
                                frame.map_or(Value::Null, |frame| {
                                    serde_json::json!({
                                        "code": u16::from(frame.code),
                                        "reason": frame.reason.as_str(),
                                    })
                                }),
                            )
                        });
                    }
                    break;
                }
                // 读取路径不会产出原始帧；列出分支以保持匹配穷尽。
                Message::Frame(_) => {}
                Message::Binary(payload) => {
                    let ingress = websocket_ingress(&gateway, pending_handshake.take());
                    ingress.record_debug(|| binary_observation(payload.len()));
                    if send_error(
                        &outgoing,
                        400,
                        "invalid_request",
                        "WebSocket request messages must be text.",
                    )
                    .await
                    {
                        ingress.record_debug(|| {
                            ws_wire(
                                "platform_to_client",
                                "text",
                                Value::String(
                                    error_body(
                                        400,
                                        "invalid_request",
                                        "WebSocket request messages must be text.",
                                    )
                                    .to_string(),
                                ),
                            )
                        });
                    }
                    ingress.reject(crate::interaction_observation::RejectedOutcome {
                        stage: "decode".into(),
                        code: "invalid_request".into(),
                        status_code: 400,
                        failure: Some(crate::interaction_observation::FailureDiagnostic::platform(
                            "invalid_request",
                            "WebSocket request messages must be text.",
                            400,
                        )),
                    });
                }
            }
        }
    };

    enum LoopExit {
        Closed,
        Expired,
        Shutdown,
    }
    let exit = tokio::select! {
        biased;
        _ = shutdown.cancelled() => LoopExit::Shutdown,
        result = tokio::time::timeout(CONNECTION_TTL, read_loop) => {
            if result.is_err() {
                LoopExit::Expired
            } else {
                LoopExit::Closed
            }
        }
    };
    connection_observation.close();
    match exit {
        LoopExit::Expired => {
            terminate_expired_connection(
                &outgoing,
                &cancellation,
                &active_observer,
                &active_delivery,
                &writer,
                WRITER_SHUTDOWN_GRACE,
            )
            .await;
        }
        LoopExit::Shutdown => {
            if let Some(token) = cancellation.lock().take() {
                token.cancel();
            }
            // 停机时尽量发送 GoingAway 关闭帧并限时等待写任务退出，避免空闲连接拖住排空。
            let _ = tokio::time::timeout(
                WRITER_SHUTDOWN_GRACE,
                outgoing.send(OutgoingMessage {
                    message: Message::Close(Some(CloseFrame {
                        code: CloseCode::Away,
                        reason: Utf8Bytes::from_static("Server shutting down"),
                    })),
                    delivered: None,
                    run_delivery: None,
                }),
            )
            .await;
        }
        LoopExit::Closed => {
            if let Some(token) = cancellation.lock().take() {
                token.cancel();
            }
        }
    }
    drop(outgoing);
    let mut writer = writer;
    if matches!(exit, LoopExit::Shutdown) {
        if tokio::time::timeout(WRITER_SHUTDOWN_GRACE, &mut writer)
            .await
            .is_err()
        {
            writer.abort();
            let _ = writer.await;
        }
    } else if let Err(error) = writer.await {
        tracing::debug!(%error, "outgoing writer task failed during shutdown");
    }
}

struct ResponseForwardSinks<'a> {
    outgoing: &'a mpsc::Sender<OutgoingMessage>,
    progress: &'a Arc<Mutex<StreamForwardProgress>>,
    active_observer: &'a Arc<Mutex<Option<crate::interaction_observation::RunObserver>>>,
    delivery_slot: &'a SharedRunDelivery,
}

async fn forward_response(
    gateway: Gateway,
    headers: HeaderMap,
    context: RequestContext,
    body: Value,
    sinks: ResponseForwardSinks<'_>,
) {
    let ResponseForwardSinks {
        outgoing,
        progress,
        active_observer,
        delivery_slot,
    } = sinks;
    let mut response = super::responses::handler(
        State(gateway),
        Extension(context.clone()),
        headers,
        ProtocolJson(Ok(body)),
    )
    .await;
    let rejection_observer =
        crate::proxy::ingress::observation::take_rejection_observer(&mut response);
    let delivery = crate::proxy::dispatcher::take_websocket_delivery(&context)
        .map(|delivery| Arc::new(Mutex::new(delivery)));
    *delivery_slot.lock() = delivery.clone();
    if let Some(delivery) = delivery.as_ref() {
        *active_observer.lock() = Some(delivery.lock().observer());
    }
    let status = response.status();
    let upstream_error = response
        .extensions()
        .get::<crate::model_turn::UpstreamErrorResponse>()
        .is_some();
    let mut stream = response.into_body().into_data_stream();
    let mut buffer = Bytes::new();
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else {
            if send_error(outgoing, 500, "server_error", "Response stream failed.").await
                && let Some(delivery) = delivery.as_ref()
            {
                delivery.lock().sent_error_text(
                    &error_body(500, "server_error", "Response stream failed.").to_string(),
                );
            }
            if let Some(delivery) = delivery.as_ref() {
                delivery
                    .lock()
                    .finish("delivery_failed", Some("response_stream_failed".into()));
            }
            return;
        };
        let Ok(_) = std::str::from_utf8(&chunk) else {
            if send_error(
                outgoing,
                500,
                "server_error",
                "Response stream was not UTF-8.",
            )
            .await
                && let Some(delivery) = delivery.as_ref()
            {
                delivery.lock().sent_error_text(
                    &error_body(500, "server_error", "Response stream was not UTF-8.").to_string(),
                );
            }
            if let Some(delivery) = delivery.as_ref() {
                delivery
                    .lock()
                    .finish("delivery_failed", Some("response_stream_not_utf8".into()));
            }
            return;
        };
        if buffer.is_empty() {
            buffer = chunk;
        } else {
            let mut joined = std::mem::take(&mut buffer)
                .try_into_mut()
                .unwrap_or_else(|bytes| BytesMut::from(bytes.as_ref()));
            joined.extend_from_slice(&chunk);
            buffer = joined.freeze();
        }
        if status.is_success()
            && !forward_sse_frames(&mut buffer, outgoing, progress, delivery.as_ref()).await
        {
            return;
        }
    }
    if status.is_success() {
        let terminal_failure = progress.lock().terminal_failure.clone();
        if let Some(delivery) = delivery.as_ref() {
            if let Some(reason) = terminal_failure {
                delivery.lock().finish("delivery_failed", Some(reason));
            } else {
                crate::proxy::dispatcher::WebSocketRunDelivery::complete(delivery).await;
            }
        }
    } else {
        let decoded = crate::proxy::ingress::host_json::parse_value(&buffer).ok();
        let message = decoded
            .as_ref()
            .and_then(|body| {
                body.pointer("/error/message")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| format!("Request failed with HTTP status {status}."));
        let code = decoded
            .as_ref()
            .and_then(|body| {
                body.pointer("/error/code")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "invalid_request".into());
        let event = if let Some(error) = decoded
            .as_ref()
            .and_then(|body| body.get("error"))
            .filter(|error| upstream_error || error.is_object())
        {
            serde_json::json!({"type": "error", "status": status.as_u16(), "error": error})
        } else {
            error_body(status.as_u16(), &code, &message)
        };
        let error_text: Utf8Bytes = event.to_string().into();
        if send_error_text(outgoing, error_text.clone()).await {
            if let Some(observer) = rejection_observer.as_ref() {
                observer.record_debug(|| {
                    ws_wire(
                        "platform_to_client",
                        "text",
                        crate::interaction_observation::WirePayload::Bytes(
                            error_text.clone().into(),
                        ),
                    )
                });
            }
            if let Some(delivery) = delivery.as_ref() {
                delivery.lock().sent_error_text(&error_text);
            }
        }
        if let Some(delivery) = delivery.as_ref() {
            delivery.lock().finish("delivery_failed", Some(code));
        }
    }
}

async fn forward_sse_frames(
    buffer: &mut Bytes,
    outgoing: &mpsc::Sender<OutgoingMessage>,
    progress: &Arc<Mutex<StreamForwardProgress>>,
    delivery: Option<&Arc<Mutex<crate::proxy::dispatcher::WebSocketRunDelivery>>>,
) -> bool {
    while let Some((end, delimiter_len)) = sse_frame_boundary(buffer) {
        let frame = buffer.split_to(end + delimiter_len);
        let text = std::str::from_utf8(&frame[..end]).expect("validated response UTF-8");
        let mut offset = 0;
        for line in text.split_inclusive('\n') {
            let start = offset;
            offset += line.len();
            let line = line.trim_end_matches(['\r', '\n']);
            let Some(data) = line.strip_prefix("data: ") else {
                continue;
            };
            if data == "[DONE]" {
                continue;
            }
            let (delivered, delivered_rx) = tokio::sync::oneshot::channel();
            if outgoing
                .send(OutgoingMessage {
                    message: Message::Text(
                        Utf8Bytes::try_from(
                            frame.slice(start + "data: ".len()..start + line.len()),
                        )
                        .expect("validated response UTF-8"),
                    ),
                    delivered: Some(delivered),
                    run_delivery: delivery.cloned(),
                })
                .await
                .is_err()
                || delivered_rx.await.is_err()
            {
                if let Some(delivery) = delivery {
                    delivery
                        .lock()
                        .finish("delivery_failed", Some("websocket_write_failed".into()));
                }
                return false;
            }
            progress.lock().observe_delivered(data);
        }
    }
    true
}

fn sse_frame_boundary(buffer: &[u8]) -> Option<(usize, usize)> {
    let mut previous_eol = None;
    let mut index = 0;
    while index < buffer.len() {
        let eol_len = match buffer[index] {
            b'\n' => 1,
            b'\r' if buffer.get(index + 1) == Some(&b'\n') => 2,
            b'\r' if index + 1 == buffer.len() => break,
            b'\r' => 1,
            _ => {
                index += 1;
                continue;
            }
        };
        if let Some((start, end)) = previous_eol
            && end == index
        {
            return Some((start, index + eol_len - start));
        }
        previous_eol = Some((index, index + eol_len));
        index += eol_len;
    }
    None
}

async fn send_run_timeout(
    outgoing: &mpsc::Sender<OutgoingMessage>,
    progress: &Arc<Mutex<StreamForwardProgress>>,
    delivery_slot: &SharedRunDelivery,
    active_observer: &Arc<Mutex<Option<crate::interaction_observation::RunObserver>>>,
) {
    let delivery = delivery_slot.lock().clone();
    let progress = progress.lock().clone();
    let Some(mut response) = progress.response else {
        if send_error(
            outgoing,
            408,
            "request_timeout",
            "The response exceeded the 300 second deadline.",
        )
        .await
        {
            let error_text = error_body(
                408,
                "request_timeout",
                "The response exceeded the 300 second deadline.",
            )
            .to_string();
            if let Some(delivery) = delivery.as_ref() {
                delivery.lock().sent_error_text(&error_text);
            } else if let Some(observer) = active_observer.lock().clone() {
                observer.record_debug(|| {
                    ws_wire("platform_to_client", "text", Value::String(error_text))
                });
            }
        }
        if let Some(delivery) = delivery {
            delivery
                .lock()
                .finish("delivery_failed", Some("request_timeout".into()));
        }
        return;
    };
    let public_error = serde_json::json!({
        "type": "server_error",
        "code": "request_timeout",
        "message": "The response exceeded the 300 second deadline.",
        "param": null
    });
    response["status"] = Value::String("failed".into());
    response["error"] = public_error.clone();
    response["completed_at"] = Value::from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
    );
    for body in [
        serde_json::json!({
            "type": "error",
            "sequence_number": progress.next_sequence_number,
            "error": public_error,
        }),
        serde_json::json!({
            "type": "response.failed",
            "sequence_number": progress.next_sequence_number + 1,
            "response": response,
        }),
    ] {
        let (delivered, delivered_rx) = tokio::sync::oneshot::channel();
        let text: Utf8Bytes = body.to_string().into();
        if outgoing
            .send(OutgoingMessage {
                message: Message::Text(text.clone()),
                delivered: Some(delivered),
                run_delivery: None,
            })
            .await
            .is_err()
            || delivered_rx.await.is_err()
        {
            if let Some(delivery) = delivery.as_ref() {
                delivery
                    .lock()
                    .finish("delivery_failed", Some("websocket_write_failed".into()));
            }
            return;
        }
        if let Some(delivery) = delivery.as_ref() {
            delivery.lock().sent_error_text(&text);
        } else if let Some(observer) = active_observer.lock().clone() {
            observer.record_debug(|| {
                ws_wire(
                    "platform_to_client",
                    "text",
                    crate::interaction_observation::WirePayload::Bytes(text.into()),
                )
            });
        }
    }
    if let Some(delivery) = delivery {
        delivery
            .lock()
            .finish("delivery_failed", Some("request_timeout".into()));
    }
}

async fn terminate_expired_connection(
    outgoing: &mpsc::Sender<OutgoingMessage>,
    cancellation: &Arc<Mutex<Option<CancellationToken>>>,
    active_observer: &Arc<Mutex<Option<crate::interaction_observation::RunObserver>>>,
    active_delivery: &SharedRunDelivery,
    writer: &tokio::task::JoinHandle<()>,
    grace: Duration,
) {
    if matches!(
        tokio::time::timeout(grace, send_connection_limit_error(outgoing)).await,
        Ok(true)
    ) {
        let error_text = error_body(
            429,
            "websocket_connection_limit_reached",
            "The WebSocket connection exceeded the 60 minute limit.",
        )
        .to_string();
        if let Some(delivery) = active_delivery.lock().clone() {
            let mut delivery = delivery.lock();
            delivery.sent_error_text(&error_text);
            delivery.finish(
                "cancelled",
                Some("websocket_connection_limit_reached".into()),
            );
        } else if let Some(observer) = active_observer.lock().clone() {
            observer
                .record_debug(|| ws_wire("platform_to_client", "text", Value::String(error_text)));
        }
    }
    if let Some(token) = cancellation.lock().take() {
        token.cancel();
    }
    writer.abort();
}

async fn send_connection_limit_error(outgoing: &mpsc::Sender<OutgoingMessage>) -> bool {
    send_error(
        outgoing,
        429,
        "websocket_connection_limit_reached",
        "The WebSocket connection exceeded the 60 minute limit.",
    )
    .await
}

fn binary_observation(byte_len: usize) -> crate::interaction_observation::RunEvent {
    ws_wire(
        "client_to_platform",
        "binary",
        crate::proxy::ingress::omitted("binary_frame_unsupported", Some(byte_len)),
    )
}

fn error_body(status: u16, code: &str, message: &str) -> Value {
    let mut body = ProtocolErrorEnvelope::new(
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        code,
        message,
    )
    .body(OPEN_RESPONSES_2026_04_24.protocol);
    body["type"] = "error".into();
    body["status"] = status.into();
    body
}

async fn send_error(
    outgoing: &mpsc::Sender<OutgoingMessage>,
    status: u16,
    code: &str,
    message: &str,
) -> bool {
    let body = error_body(status, code, message);
    send_error_text(outgoing, body.to_string().into()).await
}

async fn send_error_text(outgoing: &mpsc::Sender<OutgoingMessage>, text: Utf8Bytes) -> bool {
    let (delivered, delivered_rx) = tokio::sync::oneshot::channel();
    outgoing
        .send(OutgoingMessage {
            message: Message::Text(text),
            delivered: Some(delivered),
            run_delivery: None,
        })
        .await
        .is_ok()
        && delivered_rx.await.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn websocket_origin_allowlist_is_exact() {
        let origins = AllowedWebSocketOrigins::new([
            "https://console.example".to_string(),
            "tauri://localhost".to_string(),
        ]);
        assert!(origins.allows("https://console.example"));
        assert!(origins.allows("tauri://localhost"));
        assert!(!origins.allows("https://console.example.attacker.test"));
    }

    #[test]
    fn stream_metadata_preserves_duplicate_keys_and_delivery_progress() {
        assert!(!terminal_event(
            r#"{"type":"response.failed","type":"response.output_text.delta"}"#
        ));
        assert!(terminal_event(
            r#"{"type":"delta","type":"response.completed"}"#
        ));
        assert!(!terminal_event(r#"{"type":"response.completed"} extra"#));
        let mut progress = StreamForwardProgress::default();
        progress.observe_delivered(
            r#"{"type":"response.created","sequence_number":0,"response":{"id":"r"}}"#,
        );
        assert_eq!(progress.response.as_ref().unwrap()["id"], "r");
        progress.observe_delivered(
            r#"{"type":"response.output_text.delta","sequence_number":7,"delta":"\ud83c\udfb5"}"#,
        );
        assert_eq!(progress.next_sequence_number, 8);
        progress.observe_delivered(r#"{"type":"response.failed","sequence_number":10,"response":{"error":{"code":"failed"}}}"#);
        assert_eq!(progress.terminal_failure.as_deref(), Some("failed"));
        assert_eq!(progress.next_sequence_number, 11);
    }

    #[tokio::test]
    async fn sse_bridge_forwards_json_events_without_done_sentinel() {
        let (tx, mut rx) = mpsc::channel(4);
        let buffer = concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"sequence_number\":0}\n\n",
            "data: [DONE]\n\n"
        )
        .as_bytes();
        let mut buffer = Bytes::from_static(buffer);
        let progress = Arc::new(Mutex::new(StreamForwardProgress::default()));
        let forwarding = async { forward_sse_frames(&mut buffer, &tx, &progress, None).await };
        let receiving = async {
            let Some(OutgoingMessage {
                message: Message::Text(event),
                delivered: Some(delivered),
                ..
            }) = rx.recv().await
            else {
                panic!("forwarded event");
            };
            delivered.send(()).expect("delivery ack receiver");
            event
        };
        let (forwarded, event) = tokio::join!(forwarding, receiving);
        assert!(forwarded);
        assert_eq!(event, r#"{"type":"response.created","sequence_number":0}"#);
        drop(tx);
        assert!(rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn sse_bridge_preserves_crlf_unicode_order_and_partial_frame() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut buffer = Bytes::from_static(
            "event: response.output_text.delta\r\ndata: {\"delta\":\"世界\"}\r\n\r\ndata: {\"delta\":\"next\"}\n\ndata: partial"
                .as_bytes(),
        );
        let progress = Arc::new(Mutex::new(StreamForwardProgress::default()));
        let forwarding = forward_sse_frames(&mut buffer, &tx, &progress, None);
        let receiving = async {
            let mut messages = Vec::new();
            for _ in 0..2 {
                let OutgoingMessage {
                    message: Message::Text(event),
                    delivered: Some(delivered),
                    ..
                } = rx.recv().await.expect("forwarded event")
                else {
                    panic!("text event with delivery acknowledgment");
                };
                messages.push(event);
                delivered.send(()).expect("delivery ack receiver");
            }
            messages
        };
        let (forwarded, messages) = tokio::join!(forwarding, receiving);
        assert!(forwarded);
        assert_eq!(&buffer[..], b"data: partial");
        drop(buffer);
        assert_eq!(messages[0], r#"{"delta":"世界"}"#);
        assert_eq!(messages[1], r#"{"delta":"next"}"#);
    }

    #[test]
    fn binary_wire_has_only_length_and_reason() {
        let crate::interaction_observation::RunEvent::Wire {
            payload: crate::interaction_observation::WirePayload::Json(value),
            ..
        } = binary_observation(4096)
        else {
            panic!("expected JSON omission")
        };
        assert_eq!(
            value,
            serde_json::json!({"original_wire_bytes":false,"content_capture":"omitted","reason":"binary_frame_unsupported","byte_len":4096})
        );
        assert_eq!(
            error_body(500, "server_error", "failed")["error"]["type"],
            "server_error"
        );
    }

    #[test]
    fn offline_search_rejection_keeps_status_and_code_in_websocket_error() {
        let event = error_body(422, "unsupported_feature", "external_web_access=false");
        assert_eq!(event["type"], "error");
        assert_eq!(event["status"], 422);
        assert_eq!(event["error"]["type"], "invalid_request");
        assert_eq!(event["error"]["code"], "unsupported_feature");
    }

    #[tokio::test]
    async fn websocket_errors_include_the_http_style_status() {
        let (tx, mut rx) = mpsc::channel(1);
        let sending = send_error(&tx, 409, "response_in_progress", "busy");
        let receiving = async {
            let OutgoingMessage {
                message: Message::Text(event),
                delivered: Some(delivered),
                ..
            } = rx.recv().await.expect("error event")
            else {
                panic!("text error event");
            };
            delivered.send(()).expect("delivery ack receiver");
            event
        };
        let (delivered, event) = tokio::join!(sending, receiving);
        assert!(delivered);
        let body: Value = serde_json::from_str(&event).expect("error JSON");
        assert_eq!(body["type"], "error");
        assert_eq!(body["status"], 409);
        assert_eq!(body["error"]["code"], "response_in_progress");
        assert!(body.get("sequence_number").is_none());
    }

    #[tokio::test]
    async fn connection_ttl_uses_the_protocol_limit_error() {
        let (tx, mut rx) = mpsc::channel(1);
        let sending = send_connection_limit_error(&tx);
        let receiving = async {
            let OutgoingMessage {
                message: Message::Text(event),
                delivered: Some(delivered),
                ..
            } = rx.recv().await.expect("connection limit event")
            else {
                panic!("text connection limit event");
            };
            delivered.send(()).expect("delivery ack receiver");
            event
        };
        let (delivered, event) = tokio::join!(sending, receiving);
        assert!(delivered);
        let body: Value = serde_json::from_str(&event).expect("error JSON");
        assert_eq!(body["status"], 429);
        assert_eq!(body["error"]["code"], "websocket_connection_limit_reached");
    }

    #[tokio::test]
    async fn post_commit_run_timeout_emits_error_then_failed() {
        let (tx, mut rx) = mpsc::channel(2);
        let progress = Arc::new(Mutex::new(StreamForwardProgress {
            response: Some(
                stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
                    "resp-timeout",
                    "logical-model",
                    "in_progress",
                    Vec::new(),
                    Value::Null,
                    Value::Null,
                    Value::Null,
                ),
            ),
            next_sequence_number: 7,
            terminal_failure: None,
        }));
        let delivery = Arc::new(Mutex::new(None));
        let active_observer = Arc::new(Mutex::new(None));
        let sending = send_run_timeout(&tx, &progress, &delivery, &active_observer);
        let receiving = async {
            let mut bodies = Vec::new();
            for _ in 0..2 {
                let OutgoingMessage {
                    message: Message::Text(event),
                    delivered: Some(delivered),
                    ..
                } = rx.recv().await.expect("timeout event")
                else {
                    panic!("text timeout event");
                };
                delivered.send(()).expect("delivery ack receiver");
                bodies.push(serde_json::from_str::<Value>(&event).expect("timeout event JSON"));
            }
            bodies
        };
        let ((), bodies) = tokio::join!(sending, receiving);

        assert_eq!(bodies[0]["type"], "error");
        assert_eq!(bodies[0]["sequence_number"], 7);
        assert_eq!(bodies[0]["error"]["code"], "request_timeout");
        assert_eq!(bodies[1]["type"], "response.failed");
        assert_eq!(bodies[1]["sequence_number"], 8);
        assert_eq!(bodies[1]["response"]["id"], "resp-timeout");
        assert_eq!(bodies[1]["response"]["status"], "failed");
    }
    #[tokio::test]
    async fn ttl_shutdown_cancels_the_run_and_aborts_a_blocked_writer() {
        let (tx, _rx) = mpsc::channel(1);
        tx.send(OutgoingMessage {
            message: Message::Text("queued".into()),
            delivered: None,
            run_delivery: None,
        })
        .await
        .expect("fill outgoing queue");
        let token = CancellationToken::new();
        let cancellation = Arc::new(Mutex::new(Some(token.clone())));
        let writer = tokio::spawn(std::future::pending::<()>());

        terminate_expired_connection(
            &tx,
            &cancellation,
            &Arc::new(Mutex::new(None)),
            &Arc::new(Mutex::new(None)),
            &writer,
            Duration::from_millis(10),
        )
        .await;

        assert!(token.is_cancelled());
        assert!(
            writer
                .await
                .expect_err("writer must be aborted")
                .is_cancelled()
        );
    }
}
