use async_trait::async_trait;
use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket};
use axum::extract::{DefaultBodyLimit, FromRequestParts, Request, State, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt, StreamExt};
use serde::Serialize;
use stravia_core::{
    ControlCloseFrame, ControlFrame, ControlFrameSink, ControlFrameSource, ControlTransportError,
    Gateway, WorkerAuthError, WorkerControlStream,
};
use stravia_worker_contract::{
    EnrollRequest, MAX_CONTROL_FRAME_BYTES, WORKER_ENROLL_PATH, WORKER_WS_PATH,
};

#[cfg(test)]
mod tests;

const MAX_ENROLL_BODY_BYTES: usize = 64 * 1024;

#[derive(Serialize)]
struct WorkerHttpErrorResponse<'a> {
    error: WorkerHttpErrorDetail<'a>,
}

#[derive(Serialize)]
struct WorkerHttpErrorDetail<'a> {
    code: &'a str,
    message: &'a str,
}

pub(crate) fn create_router(gateway: Gateway) -> Router {
    Router::new()
        .route(
            WORKER_ENROLL_PATH,
            post(enroll_worker_handler).layer(DefaultBodyLimit::max(MAX_ENROLL_BODY_BYTES)),
        )
        .route(WORKER_WS_PATH, get(worker_ws_handler))
        .with_state(gateway)
}

fn error_json_response(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(WorkerHttpErrorResponse {
            error: WorkerHttpErrorDetail { code, message },
        }),
    )
        .into_response()
}

fn auth_error_response(err: WorkerAuthError) -> Response {
    let status = match &err {
        WorkerAuthError::BadRequest { .. } => StatusCode::BAD_REQUEST,
        WorkerAuthError::Unauthorized { .. } => StatusCode::UNAUTHORIZED,
        WorkerAuthError::Forbidden { .. } => StatusCode::FORBIDDEN,
        WorkerAuthError::Internal { .. } => StatusCode::INTERNAL_SERVER_ERROR,
    };
    error_json_response(status, err.code(), err.message())
}

fn reject_if_query_credential(uri: &Uri) -> Option<Response> {
    if stravia_core::worker::query_contains_forbidden_credential(uri.query()) {
        Some(error_json_response(
            StatusCode::BAD_REQUEST,
            "query_credential_forbidden",
            "worker credentials must be supplied in the Authorization Bearer header, never in URL query parameters",
        ))
    } else {
        None
    }
}

fn extract_bearer_from_headers(headers: &HeaderMap) -> Result<&str, WorkerAuthError> {
    let mut raw_values = Vec::new();
    for val in headers.get_all(header::AUTHORIZATION) {
        let s = val.to_str().map_err(|_| WorkerAuthError::Unauthorized {
            code: "invalid_authorization_header",
            message: "Authorization header contains invalid characters".to_owned(),
        })?;
        raw_values.push(s);
    }
    stravia_core::worker::parse_bearer_header(raw_values)
}

async fn enroll_worker_handler(
    State(gateway): State<Gateway>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(resp) = reject_if_query_credential(&uri) {
        return resp;
    }

    let bearer = match extract_bearer_from_headers(&headers) {
        Ok(token) => token,
        Err(err) => return auth_error_response(err),
    };

    let enroll_req = if body.iter().all(|b| b.is_ascii_whitespace()) {
        None
    } else {
        match serde_json::from_slice::<EnrollRequest>(&body) {
            Ok(req) => Some(req),
            Err(_) => {
                return error_json_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_enroll_request",
                    "request body must be a valid EnrollRequest JSON payload",
                );
            }
        }
    };

    match gateway
        .worker_auth()
        .enroll_worker(bearer, enroll_req.as_ref())
        .await
    {
        Ok(response) => (StatusCode::OK, Json(response)).into_response(),
        Err(err) => auth_error_response(err),
    }
}

async fn worker_ws_handler(State(gateway): State<Gateway>, request: Request) -> Response {
    if let Some(resp) = reject_if_query_credential(request.uri()) {
        return resp;
    }

    let bearer = match extract_bearer_from_headers(request.headers()) {
        Ok(token) => token.to_owned(),
        Err(err) => return auth_error_response(err),
    };

    let auth = match gateway
        .worker_auth()
        .authenticate_worker_bearer(&bearer)
        .await
    {
        Ok(auth) => auth,
        Err(err) => return auth_error_response(err),
    };

    let (mut parts, _body) = request.into_parts();
    let ws = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(ws) => ws,
        Err(rejection) => return rejection.into_response(),
    };

    ws.max_frame_size(MAX_CONTROL_FRAME_BYTES)
        .max_message_size(MAX_CONTROL_FRAME_BYTES)
        .on_upgrade(move |socket| async move {
            let worker_id = auth.worker.id.clone();
            let stream = axum_ws_to_control_stream(socket);
            if let Err(error) = gateway
                .worker_connection_registry()
                .serve_connection(auth, stream)
                .await
            {
                tracing::warn!(
                    worker_id = %worker_id,
                    error = ?error,
                    "worker control-plane session exited with error"
                );
            }
        })
}

fn axum_ws_to_control_stream(socket: WebSocket) -> WorkerControlStream {
    let (sink, stream) = socket.split();
    WorkerControlStream {
        sink: Box::new(AxumControlSink { sink }),
        source: Box::new(AxumControlSource { stream }),
    }
}

struct AxumControlSink {
    sink: SplitSink<WebSocket, Message>,
}

#[async_trait]
impl ControlFrameSink for AxumControlSink {
    async fn send(&mut self, frame: ControlFrame) -> anyhow::Result<()> {
        let msg = match frame {
            ControlFrame::Text(text) => Message::Text(Utf8Bytes::from(text)),
            ControlFrame::Binary(bytes) => Message::Binary(bytes),
            ControlFrame::Ping(bytes) => Message::Ping(bytes),
            ControlFrame::Pong(bytes) => Message::Pong(bytes),
            ControlFrame::Close(close) => Message::Close(close.map(|c| CloseFrame {
                code: c.code,
                reason: Utf8Bytes::from(c.reason),
            })),
        };
        self.sink.send(msg).await?;
        Ok(())
    }

    async fn close(&mut self, close: Option<ControlCloseFrame>) -> anyhow::Result<()> {
        let frame = close.map(|c| CloseFrame {
            code: c.code,
            reason: Utf8Bytes::from(c.reason),
        });
        let _ = self.sink.send(Message::Close(frame)).await;
        let _ = self.sink.close().await;
        Ok(())
    }
}

struct AxumControlSource {
    stream: SplitStream<WebSocket>,
}

#[async_trait]
impl ControlFrameSource for AxumControlSource {
    async fn recv(&mut self) -> Result<Option<ControlFrame>, ControlTransportError> {
        match self.stream.next().await {
            None => Ok(None),
            Some(Ok(msg)) => {
                let frame = match msg {
                    Message::Text(text) => ControlFrame::Text(text.to_string()),
                    Message::Binary(bytes) => ControlFrame::Binary(bytes),
                    Message::Ping(bytes) => ControlFrame::Ping(bytes),
                    Message::Pong(bytes) => ControlFrame::Pong(bytes),
                    Message::Close(close) => {
                        ControlFrame::Close(close.map(|c| ControlCloseFrame {
                            code: c.code,
                            reason: c.reason.to_string(),
                        }))
                    }
                };
                Ok(Some(frame))
            }
            Some(Err(err)) => {
                let msg = err.to_string();
                let lower = msg.to_ascii_lowercase();
                if lower.contains("too long")
                    || lower.contains("too big")
                    || lower.contains("too large")
                    || lower.contains("exceeds")
                    || lower.contains("capacity")
                {
                    Err(ControlTransportError::MessageTooBig)
                } else {
                    Err(ControlTransportError::Io(msg))
                }
            }
        }
    }
}
