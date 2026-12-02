//! Thin Axum HTTP adapter for `POST /v1/audio/speech`.
//!
//! Mounted explicitly OUTSIDE `CompressionLayer` so `application/octet-stream`
//! (PCM), compressed audio (`mp3`, `wav`, `opus`, `flac`), and `text/event-stream`
//! (SSE) are never buffered or re-compressed regardless of `Accept-Encoding`.

use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use bytes::Bytes;
use serde::Serialize;
use stravia_core::Gateway;
use stravia_core::audio_speech::{AudioSpeechError, SpeechDelivery, SpeechRequest};
use stravia_runtime_contract::CancellationToken;

#[cfg(test)]
mod tests;

const MAX_SPEECH_REQUEST_BODY_BYTES: usize = 1024 * 1024;

#[derive(Serialize)]
struct OpenAiErrorEnvelope<'a> {
    error: OpenAiErrorDetail<'a>,
}

#[derive(Serialize)]
struct OpenAiErrorDetail<'a> {
    message: &'a str,
    #[serde(rename = "type")]
    error_type: &'a str,
    param: Option<&'a str>,
    code: &'a str,
}

/// Cancels the in-flight speech request if the HTTP client disconnects before
/// response headers are committed.
struct CancelOnDrop {
    token: CancellationToken,
    armed: bool,
}

impl CancelOnDrop {
    fn new(token: CancellationToken) -> Self {
        Self { token, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.token.cancel();
        }
    }
}

pub(crate) fn create_router(gateway: Gateway) -> Router {
    Router::new()
        .route("/v1/audio/speech", post(audio_speech_handler))
        .with_state(gateway)
        .layer(DefaultBodyLimit::max(MAX_SPEECH_REQUEST_BODY_BYTES))
}

fn extract_api_key(headers: &HeaderMap) -> Option<String> {
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let mut parts = auth.split_whitespace();
        if let (Some(scheme), Some(token), None) = (parts.next(), parts.next(), parts.next())
            && scheme.eq_ignore_ascii_case("Bearer")
            && !token.is_empty()
        {
            return Some(token.to_owned());
        }
    }
    headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn error_response(err: &AudioSpeechError) -> Response {
    let status = StatusCode::from_u16(err.status_code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = OpenAiErrorEnvelope {
        error: OpenAiErrorDetail {
            message: &err.message,
            error_type: err.error_type,
            param: err.param.as_deref(),
            code: err.code,
        },
    };
    (status, axum::Json(body)).into_response()
}

async fn audio_speech_handler(
    State(gateway): State<Gateway>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let request: SpeechRequest = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(err) => {
            return error_response(&AudioSpeechError::invalid_request(
                None,
                format!("Invalid JSON request body: {err}"),
            ));
        }
    };

    let raw_api_key = extract_api_key(&headers);
    let cancellation = CancellationToken::new();
    let mut guard = CancelOnDrop::new(cancellation.clone());

    let delivery = match gateway
        .audio_speech()
        .execute_http_speech(raw_api_key.as_deref(), request, cancellation)
        .await
    {
        Ok(delivery) => delivery,
        Err(err) => {
            guard.disarm();
            return error_response(&err);
        }
    };

    // Headers are ready to be sent; streaming disconnect is now driven by
    // `SpeechByteStream` receiver drop -> `tx.closed()` in `stravia-core`.
    guard.disarm();

    match delivery {
        SpeechDelivery::Stream {
            content_type,
            stream,
        } => {
            let mut builder = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
            if content_type == "text/event-stream" {
                builder = builder
                    .header(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"))
                    .header("x-accel-buffering", HeaderValue::from_static("no"));
            }
            builder
                .body(Body::from_stream(stream))
                .expect("audio speech streaming response should be valid")
        }
        SpeechDelivery::Buffered {
            content_type,
            bytes,
        } => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, HeaderValue::from_static(content_type))
            .body(Body::from(bytes))
            .expect("audio speech buffered response should be valid"),
    }
}
