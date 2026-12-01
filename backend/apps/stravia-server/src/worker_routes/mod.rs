use std::io::SeekFrom;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket};
use axum::extract::{DefaultBodyLimit, FromRequestParts, Path, Request, State, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt, StreamExt};
use serde::Serialize;
use stravia_core::worker::crypto::Sha256Hasher;
use stravia_core::worker::transfers::{
    HttpByteRange, Utf8StreamValidator, mime_matches_allowed_prefixes, parse_http_byte_range,
    parse_upload_content_type, principal_from_grant_field, validate_upload_magic_and_mime,
};
use stravia_core::worker::types::DownloadTransferSource;
use stravia_core::worker::{EphemeralStoreError, StreamTokenError, TransferServiceError};
use stravia_core::{
    ConsumedStreamDelivery, ControlCloseFrame, ControlFrame, ControlFrameSink, ControlFrameSource,
    ControlTransportError, Gateway, WorkerAuthError, WorkerControlStream,
    WorkerExtensionStreamInfo, WorkerStream, WorkerStreamFrame, WorkerStreamSink,
    WorkerStreamSource,
};
use stravia_runtime_contract::artifact::{
    ArtifactByteStream, ArtifactError, ArtifactId, ArtifactReadGuard, ArtifactSource,
};
use stravia_worker_contract::{
    BINARY_STREAM_HEADER_LEN, EnrollRequest, MAX_BINARY_FRAME_PAYLOAD_BYTES,
    MAX_CONTROL_FRAME_BYTES, RuntimeId, WORKER_ENROLL_PATH, WORKER_STREAMS_PATH_PREFIX,
    WORKER_TRANSFERS_PATH_PREFIX, WORKER_WS_PATH,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufWriter};

#[cfg(test)]
mod tests;

const MAX_ENROLL_BODY_BYTES: usize = 64 * 1024;
const MAX_STREAM_WS_MESSAGE_BYTES: usize =
    MAX_BINARY_FRAME_PAYLOAD_BYTES as usize + BINARY_STREAM_HEADER_LEN + 1024;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const UPLOAD_MAGIC_SNIFF_BYTES: usize = 512;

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
    let stream_route = format!("{WORKER_STREAMS_PATH_PREFIX}{{stream_token}}");
    let transfer_route = format!("{WORKER_TRANSFERS_PATH_PREFIX}{{token}}");
    Router::new()
        .route(
            WORKER_ENROLL_PATH,
            post(enroll_worker_handler).layer(DefaultBodyLimit::max(MAX_ENROLL_BODY_BYTES)),
        )
        .route(WORKER_WS_PATH, get(worker_ws_handler))
        .route(&stream_route, get(worker_stream_ws_handler))
        .route(
            &transfer_route,
            get(worker_transfer_download_handler)
                .put(worker_transfer_upload_handler)
                .layer(DefaultBodyLimit::disable()),
        )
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

fn stream_token_error_response(err: StreamTokenError) -> Response {
    let status = match &err {
        StreamTokenError::InvalidInput(_) => StatusCode::BAD_REQUEST,
        StreamTokenError::WorkerMismatch => StatusCode::FORBIDDEN,
        StreamTokenError::NotFound | StreamTokenError::UnsupportedNamespace(_) => {
            StatusCode::NOT_FOUND
        }
        StreamTokenError::RuntimeMismatch
        | StreamTokenError::AlreadyConsumed
        | StreamTokenError::Revoked
        | StreamTokenError::Expired
        | StreamTokenError::ConsumerClosed => StatusCode::GONE,
    };
    error_json_response(status, err.code(), &err.to_string())
}

fn transfer_error_response(err: TransferServiceError, is_download: bool) -> Response {
    let code = err.code();
    match err {
        TransferServiceError::MethodMismatch { allowed } => {
            let mut resp =
                error_json_response(StatusCode::METHOD_NOT_ALLOWED, code, &err.to_string());
            resp.headers_mut()
                .insert(header::ALLOW, header::HeaderValue::from_static(allowed));
            resp
        }
        TransferServiceError::Artifact(art_err) => artifact_error_response(art_err),
        other => {
            let status = match &other {
                TransferServiceError::InvalidInput(_) => StatusCode::BAD_REQUEST,
                TransferServiceError::WorkerMismatch => StatusCode::FORBIDDEN,
                TransferServiceError::NotFound | TransferServiceError::SourceNotFound => {
                    StatusCode::NOT_FOUND
                }
                TransferServiceError::AlreadyConsumed => {
                    if is_download {
                        StatusCode::GONE
                    } else {
                        StatusCode::CONFLICT
                    }
                }
                TransferServiceError::Revoked | TransferServiceError::Expired => StatusCode::GONE,
                TransferServiceError::PayloadTooLarge { .. } => StatusCode::PAYLOAD_TOO_LARGE,
                TransferServiceError::UnsupportedMediaType(_) => StatusCode::UNSUPPORTED_MEDIA_TYPE,
                TransferServiceError::StorageUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
                TransferServiceError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
                TransferServiceError::MethodMismatch { .. } | TransferServiceError::Artifact(_) => {
                    unreachable!()
                }
            };
            error_json_response(status, code, &other.to_string())
        }
    }
}

fn artifact_error_response(err: ArtifactError) -> Response {
    let (status, code, message) = match &err {
        ArtifactError::Invalid(msg) => (
            StatusCode::BAD_REQUEST,
            "invalid_transfer_request",
            msg.clone(),
        ),
        ArtifactError::NotFound => (
            StatusCode::NOT_FOUND,
            "transfer_source_not_found",
            err.to_string(),
        ),
        ArtifactError::Forbidden => (StatusCode::FORBIDDEN, "transfer_forbidden", err.to_string()),
        ArtifactError::Unauthorized => (
            StatusCode::UNAUTHORIZED,
            "transfer_unauthorized",
            err.to_string(),
        ),
        ArtifactError::Storage(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "artifact_storage_failed",
            "Artifact storage failed".to_owned(),
        ),
    };
    error_json_response(status, code, &message)
}

async fn worker_stream_ws_handler(
    State(gateway): State<Gateway>,
    Path(stream_token): Path<String>,
    request: Request,
) -> Response {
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

    let actual_runtime_id = gateway
        .worker_connection_registry()
        .worker_runtime_state(&auth.worker.id)
        .await
        .and_then(|state| state.runtime_id);

    let delivery = match gateway.worker_stream_broker().consume_stream_token(
        &stream_token,
        &auth.worker.id,
        actual_runtime_id.as_ref(),
    ) {
        Ok(delivery) => delivery,
        Err(err) => return stream_token_error_response(err),
    };

    ws.max_frame_size(MAX_STREAM_WS_MESSAGE_BYTES)
        .max_message_size(MAX_STREAM_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
            let stream = axum_ws_to_worker_stream(socket);
            match delivery {
                ConsumedStreamDelivery::Core { binding, sender } => {
                    if sender.send(stream).is_err() {
                        tracing::debug!(
                            worker_id = %binding.worker_id,
                            stream_id = %binding.stream_id,
                            namespace = %binding.namespace,
                            "core binary stream receiver dropped before upgrade completed"
                        );
                    }
                }
                ConsumedStreamDelivery::Extension { binding, registry } => {
                    let info = WorkerExtensionStreamInfo {
                        stream_id: binding.stream_id.clone(),
                        namespace: binding.namespace.clone(),
                        worker_id: binding.worker_id.clone(),
                        runtime_id: actual_runtime_id
                            .or(binding.expected_runtime_id.clone())
                            .unwrap_or_else(|| RuntimeId::new("unknown")),
                        metadata: binding.metadata.clone(),
                    };
                    if let Err(error) = registry.handle_stream(info, stream).await {
                        tracing::warn!(
                            worker_id = %binding.worker_id,
                            stream_id = %binding.stream_id,
                            namespace = %binding.namespace,
                            error = ?error,
                            "worker extension binary stream exited with error"
                        );
                    }
                }
            }
        })
}

fn axum_ws_to_worker_stream(socket: WebSocket) -> WorkerStream {
    let (sink, stream) = socket.split();
    WorkerStream {
        sink: Box::new(AxumWorkerStreamSink { sink }),
        source: Box::new(AxumWorkerStreamSource { stream }),
    }
}

struct AxumWorkerStreamSink {
    sink: SplitSink<WebSocket, Message>,
}

#[async_trait]
impl WorkerStreamSink for AxumWorkerStreamSink {
    async fn send(&mut self, frame: WorkerStreamFrame) -> anyhow::Result<()> {
        let msg = match frame {
            WorkerStreamFrame::Text(text) => Message::Text(Utf8Bytes::from(text)),
            WorkerStreamFrame::Binary(bytes) => Message::Binary(bytes),
        };
        self.sink.send(msg).await?;
        Ok(())
    }

    async fn close(&mut self) -> anyhow::Result<()> {
        let _ = self.sink.send(Message::Close(None)).await;
        let _ = self.sink.close().await;
        Ok(())
    }
}

struct AxumWorkerStreamSource {
    stream: SplitStream<WebSocket>,
}

#[async_trait]
impl WorkerStreamSource for AxumWorkerStreamSource {
    async fn recv(&mut self) -> anyhow::Result<Option<WorkerStreamFrame>> {
        loop {
            match self.stream.next().await {
                None => return Ok(None),
                Some(Ok(Message::Text(text))) => {
                    return Ok(Some(WorkerStreamFrame::Text(text.to_string())));
                }
                Some(Ok(Message::Binary(bytes))) => {
                    return Ok(Some(WorkerStreamFrame::Binary(bytes)));
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                Some(Ok(Message::Close(_))) => return Ok(None),
                Some(Err(err)) => return Err(err.into()),
            }
        }
    }
}

async fn worker_transfer_download_handler(
    State(gateway): State<Gateway>,
    Path(token): Path<String>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if let Some(resp) = reject_if_query_credential(&uri) {
        return resp;
    }

    let bearer = match extract_bearer_from_headers(&headers) {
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

    let authorized = match gateway
        .worker_transfer_service()
        .authorize_download(&token, &auth.worker.id)
        .await
    {
        Ok(auth) => auth,
        Err(err) => return transfer_error_response(err, true),
    };

    let (file, total_size, mime_type, guard): (
        tokio::fs::File,
        u64,
        String,
        Option<Arc<dyn ArtifactReadGuard>>,
    ) = match authorized.source {
        DownloadTransferSource::EphemeralFile { ref ephemeral_key } => {
            match gateway
                .ephemeral_transfer_store()
                .open_reader(ephemeral_key)
                .await
            {
                Ok((file, size)) => (file, size, "application/octet-stream".to_owned(), None),
                Err(EphemeralStoreError::NotFound) => {
                    return transfer_error_response(TransferServiceError::SourceNotFound, true);
                }
                Err(EphemeralStoreError::InvalidKey(k)) => {
                    return transfer_error_response(
                        TransferServiceError::InvalidInput(format!("invalid ephemeral_key: {k}")),
                        true,
                    );
                }
                Err(err) => {
                    return transfer_error_response(
                        TransferServiceError::Internal(err.to_string()),
                        true,
                    );
                }
            }
        }
        DownloadTransferSource::Artifact { ref artifact_id } => {
            let principal = match principal_from_grant_field(
                authorized.record.principal.as_deref().unwrap_or(""),
            ) {
                Ok(p) => p,
                Err(err) => return transfer_error_response(err, true),
            };
            let Some(store) = gateway.artifact_store() else {
                return transfer_error_response(
                    TransferServiceError::StorageUnavailable(
                        "artifact storage is unavailable".to_owned(),
                    ),
                    true,
                );
            };
            let reader = match store.open(&principal, &ArtifactId::new(artifact_id)).await {
                Ok(r) => r,
                Err(err) => return artifact_error_response(err),
            };
            match reader.source {
                ArtifactSource::LocalPath(path) => match tokio::fs::File::open(&path).await {
                    Ok(file) => (
                        file,
                        reader.artifact.size,
                        reader.artifact.mime_type,
                        Some(reader.guard),
                    ),
                    Err(err) => {
                        return artifact_error_response(ArtifactError::Storage(err.to_string()));
                    }
                },
                ArtifactSource::HttpsUrl(_) => {
                    return artifact_error_response(ArtifactError::Storage(
                        "unsupported remote artifact reader source".to_owned(),
                    ));
                }
            }
        }
    };

    let range_header = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok());
    let range = match parse_http_byte_range(range_header, total_size) {
        Ok(r) => r,
        Err(_) => {
            let mut resp = error_json_response(
                StatusCode::RANGE_NOT_SATISFIABLE,
                "range_not_satisfiable",
                "requested byte range is not satisfiable",
            );
            resp.headers_mut().insert(
                header::CONTENT_RANGE,
                header::HeaderValue::from_str(&format!("bytes */{total_size}"))
                    .expect("valid content-range header"),
            );
            resp.headers_mut().insert(
                header::ACCEPT_RANGES,
                header::HeaderValue::from_static("bytes"),
            );
            return resp;
        }
    };

    let content_type_hdr = match header::HeaderValue::from_str(&mime_type) {
        Ok(v) => v,
        Err(_) => header::HeaderValue::from_static("application/octet-stream"),
    };

    match range {
        HttpByteRange::Single { start, end } => {
            let len = end - start + 1;
            let mut file = file;
            if let Err(err) = file.seek(SeekFrom::Start(start)).await {
                return transfer_error_response(
                    TransferServiceError::Internal(err.to_string()),
                    true,
                );
            }
            let limited = file.take(len);
            let body = Body::from_stream(futures::stream::try_unfold(
                (limited, guard),
                |(mut reader, guard)| async move {
                    let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
                    let n = reader.read(&mut buf).await?;
                    if n == 0 {
                        Ok::<_, std::io::Error>(None)
                    } else {
                        buf.truncate(n);
                        Ok(Some((Bytes::from(buf), (reader, guard))))
                    }
                },
            ));
            let mut resp = (StatusCode::PARTIAL_CONTENT, body).into_response();
            let hdrs = resp.headers_mut();
            hdrs.insert(header::CONTENT_TYPE, content_type_hdr);
            hdrs.insert(
                header::ACCEPT_RANGES,
                header::HeaderValue::from_static("bytes"),
            );
            hdrs.insert(
                header::CONTENT_RANGE,
                header::HeaderValue::from_str(&format!("bytes {start}-{end}/{total_size}"))
                    .expect("valid content-range header"),
            );
            hdrs.insert(
                header::CONTENT_LENGTH,
                header::HeaderValue::from_str(&len.to_string())
                    .expect("valid content-length header"),
            );
            resp
        }
        HttpByteRange::None | HttpByteRange::Ignored => {
            let body = Body::from_stream(futures::stream::try_unfold(
                (file, guard),
                |(mut reader, guard)| async move {
                    let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
                    let n = reader.read(&mut buf).await?;
                    if n == 0 {
                        Ok::<_, std::io::Error>(None)
                    } else {
                        buf.truncate(n);
                        Ok(Some((Bytes::from(buf), (reader, guard))))
                    }
                },
            ));
            let mut resp = (StatusCode::OK, body).into_response();
            let hdrs = resp.headers_mut();
            hdrs.insert(header::CONTENT_TYPE, content_type_hdr);
            hdrs.insert(
                header::ACCEPT_RANGES,
                header::HeaderValue::from_static("bytes"),
            );
            hdrs.insert(
                header::CONTENT_LENGTH,
                header::HeaderValue::from_str(&total_size.to_string())
                    .expect("valid content-length header"),
            );
            resp
        }
    }
}

async fn worker_transfer_upload_handler(
    State(gateway): State<Gateway>,
    Path(token): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Some(resp) = reject_if_query_credential(&uri) {
        return resp;
    }

    let bearer = match extract_bearer_from_headers(&headers) {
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

    let authorized = match gateway
        .worker_transfer_service()
        .authorize_upload(&token, &auth.worker.id)
        .await
    {
        Ok(auth) => auth,
        Err(err) => return transfer_error_response(err, false),
    };

    if gateway.artifact_store().is_none() {
        return transfer_error_response(
            TransferServiceError::StorageUnavailable("artifact storage is unavailable".to_owned()),
            false,
        );
    }

    let (declared_mime, essence) = match parse_upload_content_type(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
    ) {
        Ok(parsed) => parsed,
        Err(err) => return transfer_error_response(err, false),
    };

    if !mime_matches_allowed_prefixes(&essence, &authorized.allowed_mime_prefixes) {
        return transfer_error_response(
            TransferServiceError::UnsupportedMediaType(format!(
                "MIME type {essence} is not permitted by this transfer grant"
            )),
            false,
        );
    }

    if let Some(raw_len) = headers.get(header::CONTENT_LENGTH) {
        let Ok(len_str) = raw_len.to_str() else {
            return transfer_error_response(
                TransferServiceError::InvalidInput("invalid Content-Length header".to_owned()),
                false,
            );
        };
        let Ok(declared_len) = len_str.trim().parse::<u64>() else {
            return transfer_error_response(
                TransferServiceError::InvalidInput("invalid Content-Length header".to_owned()),
                false,
            );
        };
        if declared_len > authorized.effective_max_bytes {
            return transfer_error_response(
                TransferServiceError::PayloadTooLarge {
                    max_bytes: authorized.effective_max_bytes,
                },
                false,
            );
        }
    }

    let (mut staging_guard, staging_file) = match gateway
        .ephemeral_transfer_store()
        .create_staging_file()
        .await
    {
        Ok(pair) => pair,
        Err(err) => {
            return transfer_error_response(TransferServiceError::Internal(err.to_string()), false);
        }
    };

    let mut writer = BufWriter::new(staging_file);
    let mut hasher = Sha256Hasher::new();
    let mut total_bytes = 0u64;
    let mut prefix = Vec::with_capacity(UPLOAD_MAGIC_SNIFF_BYTES);
    let mut utf8_validator = Utf8StreamValidator::new();
    let mut data_stream = body.into_data_stream();

    while let Some(chunk_res) = data_stream.next().await {
        let chunk = match chunk_res {
            Ok(c) => c,
            Err(err) => {
                drop(writer);
                staging_guard.cleanup().await;
                return error_json_response(
                    StatusCode::BAD_REQUEST,
                    "upload_stream_aborted",
                    &format!("upload stream interrupted before completion: {err}"),
                );
            }
        };

        let chunk_len = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
        let next_total = total_bytes.checked_add(chunk_len);
        if next_total.is_none_or(|n| n > authorized.effective_max_bytes) {
            drop(writer);
            staging_guard.cleanup().await;
            return transfer_error_response(
                TransferServiceError::PayloadTooLarge {
                    max_bytes: authorized.effective_max_bytes,
                },
                false,
            );
        }
        total_bytes = next_total.unwrap();

        hasher.update(&chunk);
        if prefix.len() < UPLOAD_MAGIC_SNIFF_BYTES {
            let take = (UPLOAD_MAGIC_SNIFF_BYTES - prefix.len()).min(chunk.len());
            prefix.extend_from_slice(&chunk[..take]);
        }
        utf8_validator.update(&chunk);

        if let Err(err) = writer.write_all(&chunk).await {
            drop(writer);
            staging_guard.cleanup().await;
            return transfer_error_response(TransferServiceError::Internal(err.to_string()), false);
        }
    }

    if let Err(err) = writer.flush().await {
        drop(writer);
        staging_guard.cleanup().await;
        return transfer_error_response(TransferServiceError::Internal(err.to_string()), false);
    }
    drop(writer);

    let (utf8_valid, contains_nul) = utf8_validator.finish();
    if let Err(err) =
        validate_upload_magic_and_mime(&essence, &prefix, total_bytes, utf8_valid, contains_nul)
    {
        staging_guard.cleanup().await;
        return transfer_error_response(err, false);
    }

    let sha256_hex = hasher.finish_hex();
    let retention = match gateway.load_retention_window().await {
        Ok(r) => r,
        Err(err) => {
            staging_guard.cleanup().await;
            return transfer_error_response(TransferServiceError::Internal(err.to_string()), false);
        }
    };

    let read_file = match tokio::fs::File::open(staging_guard.path()).await {
        Ok(f) => f,
        Err(err) => {
            staging_guard.cleanup().await;
            return transfer_error_response(TransferServiceError::Internal(err.to_string()), false);
        }
    };
    let artifact_stream: ArtifactByteStream = Box::pin(futures::stream::try_unfold(
        read_file,
        |mut file| async move {
            let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
            let n = file
                .read(&mut buf)
                .await
                .map_err(|e| ArtifactError::Storage(e.to_string()))?;
            if n == 0 {
                Ok(None)
            } else {
                buf.truncate(n);
                Ok(Some((Bytes::from(buf), file)))
            }
        },
    ));

    let commit_result = gateway
        .worker_transfer_service()
        .commit_upload(
            &authorized,
            &declared_mime,
            total_bytes,
            sha256_hex,
            artifact_stream,
            retention,
        )
        .await;
    staging_guard.cleanup().await;

    match commit_result {
        Ok(response) => (StatusCode::OK, Json(response)).into_response(),
        Err(err) => transfer_error_response(err, false),
    }
}
