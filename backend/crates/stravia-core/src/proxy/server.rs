use std::pin::Pin;
use std::task::{Context, Poll};

use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, State};
use axum::middleware;
use axum::routing::{get, post};
use futures::Stream;
use tower_http::compression::predicate::{DefaultPredicate, NotForContentType, Predicate};
use tower_http::compression::{CompressionLayer, CompressionLevel};
use tower_http::decompression::RequestDecompressionLayer;
use tower_http::trace::TraceLayer;

use axum::http::StatusCode;
use axum::response::Response;

use crate::interaction_observation::{IngressCapture, RunEvent};

use super::context::inject_context;
use super::handler;
use super::ingress;
pub use super::ingress::open_responses::websocket::AllowedWebSocketOrigins;
use crate::Gateway;

// 单文件限制按解码字节执行；JSON 入口须容纳对应 base64 与协议元数据。
// 压缩请求体先解压再计量，因此该上限同时约束解压后的大小。
pub(crate) const PROXY_JSON_BODY_LIMIT_BYTES: usize = 140 * 1024 * 1024;

/// 按客户端 `Accept-Encoding` 压缩响应体（gzip/deflate/br/zstd）。
///
/// - 默认谓词已跳过 SSE（压缩缓冲会延迟事件）、图片、gRPC 和小于 32 字节的响应；
///   这里再跳过音视频，Artifact 下载多为已压缩媒体，重复压缩只耗 CPU。
/// - 使用最快档：brotli 默认质量为 11，压缩速度远低于 gzip，会拖慢大 JSON 响应。
fn response_compression() -> CompressionLayer<impl Predicate> {
    CompressionLayer::new()
        .quality(CompressionLevel::Fastest)
        .compress_when(
            DefaultPredicate::new()
                .and(NotForContentType::new("audio/"))
                .and(NotForContentType::new("video/")),
        )
}

mod search;

pub fn create_router(gateway: Gateway) -> Router {
    let observation_gateway = gateway.clone();
    let router = Router::new()
        .route("/v1/web/search", post(search::handler))
        .route("/v1/artifacts", post(super::artifacts::upload))
        .route(
            "/v1/artifacts/downloads/{token}",
            get(super::artifacts::download),
        )
        .route(
            "/v1/chat/completions",
            post(ingress::openai_compatible::chat_completions::handler),
        )
        .route(
            "/v1/responses",
            post(ingress::open_responses::responses::handler)
                .get(ingress::open_responses::websocket::handler),
        )
        .route(
            "/v1/messages",
            post(ingress::anthropic_messages::messages::handler),
        )
        .route(
            "/v1beta/models/{model_action}",
            post(ingress::google_generative::generate_content::handler),
        )
        .route("/v1/models", get(handler::models_list))
        .route("/codex/models", get(handler::codex_models_list))
        // 旧桌面扩展和 Nix 安装保留一个发版兼容窗；新插件统一读取 /v1/models。
        .route("/omp/models", get(handler::omp_models_list))
        .route("/antigravity/models", get(handler::antigravity_models_list))
        .with_state(gateway)
        .fallback(protocol_not_found)
        .method_not_allowed_fallback(protocol_not_found);

    router
        .layer(DefaultBodyLimit::max(PROXY_JSON_BODY_LIMIT_BYTES))
        .layer(middleware::from_fn_with_state(
            observation_gateway.clone(),
            observe_inference_ingress,
        ))
        // 客户端可能以 gzip/deflate/br/zstd 压缩请求体。解压位于观测之外：
        // Interaction Observation 与各入口看到的是解码后的字节，Content-Encoding / Content-Length
        // 已被移除。不支持的编码由该层直接返回 415。
        .layer(RequestDecompressionLayer::new())
        .layer(response_compression())
        .layer(middleware::from_fn_with_state(observation_gateway, inject_context))
        .layer(TraceLayer::new_for_http().make_span_with(|request: &axum::extract::Request| {
            let (uri, _) = crate::interaction_observation::redact_url(&request.uri().to_string());
            tracing::debug_span!("request", method=%request.method(), uri=%uri, version=?request.version())
        }))
}

async fn observe_inference_ingress(
    State(gateway): State<Gateway>,
    mut request: axum::extract::Request,
    next: middleware::Next,
) -> Response {
    let protocol = if request.method() != axum::http::Method::POST {
        None
    } else {
        match request.uri().path() {
            "/v1/chat/completions" => {
                Some(stravia_runtime_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1)
            }
            "/v1/responses" => {
                Some(stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24)
            }
            "/v1/messages" => {
                Some(stravia_runtime_contract::protocol::ids::ANTHROPIC_MESSAGES_2023_06_01)
            }
            path if path.starts_with("/v1beta/models/") => {
                Some(stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA)
            }
            _ => None,
        }
    };
    if let Some(protocol) = protocol
        && let Some(context) = request
            .extensions()
            .get::<super::context::RequestContext>()
            .cloned()
    {
        let (redacted_uri, _) =
            crate::interaction_observation::redact_url(&request.uri().to_string());
        let observer =
            gateway
                .observation
                .observe_ingress(crate::interaction_observation::IngressStart {
                    id: context.request_id.clone(),
                    method: request.method().to_string(),
                    path: redacted_uri.clone(),
                    protocol: protocol.to_string(),
                });
        observer.record_debug(|| RunEvent::Wire {
            direction: "client_to_platform".into(),
            transport: "http".into(),
            protocol: protocol.to_string(),
            message_type: "request_head".into(),
            model_turn_id: None,
            attempt_id: None,
            status_code: None,
            url: Some(redacted_uri.clone()),
            headers: crate::interaction_observation::wire_headers_pairs(request.headers()),
            payload: serde_json::Value::Null.into(),
        });
        if let Some(capture) = observer.capture() {
            let body = std::mem::replace(request.body_mut(), Body::empty());
            // 仅 Responses 可能包含跨分片的密封项，其他协议即使断连也要保留已收前缀。
            let stream =
                CapturedBodyStream::new(body, capture, protocol, context.extensions.clone());
            *request.body_mut() = Body::from_stream(stream);
        }
        context.extensions.insert(observer);
    }
    next.run(request).await
}

pub(super) struct JsonCapture {
    pub bytes: bytes::Bytes,
    pub byte_len: usize,
}

struct CapturedBodyStream {
    protocol: stravia_runtime_contract::protocol::ids::ProtocolId,
    deferred: Option<(super::context::ContextBag, bytes::BytesMut)>,
    inner: Pin<Box<dyn Stream<Item = Result<bytes::Bytes, axum::Error>> + Send>>,
    capture: IngressCapture,
    byte_len: usize,
    overflowed: bool,
    finalized: bool,
}

impl CapturedBodyStream {
    fn new(
        body: Body,
        capture: IngressCapture,
        protocol: stravia_runtime_contract::protocol::ids::ProtocolId,
        extensions: super::context::ContextBag,
    ) -> Self {
        Self {
            inner: Box::pin(body.into_data_stream()),
            capture,
            protocol,
            deferred: (protocol
                == stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24)
                .then(|| (extensions, bytes::BytesMut::new())),
            byte_len: 0,
            overflowed: false,
            finalized: false,
        }
    }

    fn capture_chunk(&mut self, chunk: &bytes::Bytes) {
        let limit = PROXY_JSON_BODY_LIMIT_BYTES.min(IngressCapture::MAX_BODY_BYTES);
        let remaining = limit.saturating_sub(self.byte_len);
        self.byte_len = self.byte_len.saturating_add(chunk.len());
        if self.overflowed {
            return;
        }
        let captured = chunk.slice(..chunk.len().min(remaining));
        if !captured.is_empty() {
            if let Some((_, buffer)) = &mut self.deferred {
                buffer.extend_from_slice(&captured);
            } else {
                self.capture.record(ingress::body_chunk(
                    self.protocol,
                    crate::interaction_observation::WirePayload::Bytes(captured),
                ));
            }
        }
        if chunk.len() > remaining {
            self.overflowed = true;
            self.capture.mark_partial("run_size_limit");
        }
    }

    fn finish_complete(&mut self) {
        if let Some((extensions, buffer)) = self.deferred.take() {
            extensions.insert(JsonCapture {
                bytes: buffer.freeze(),
                byte_len: self.byte_len,
            });
        }
        self.finalized = true;
    }

    fn finish_partial(&mut self, reason: &'static str) {
        if !self.finalized {
            self.finalized = true;
            self.capture.mark_partial(reason);
        }
    }
}

impl Stream for CapturedBodyStream {
    type Item = Result<bytes::Bytes, axum::Error>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.inner.as_mut().poll_next(context) {
            Poll::Ready(Some(Ok(chunk))) => {
                self.capture_chunk(&chunk);
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(error))) => {
                self.finish_partial("request_body_read_failed");
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(None) => {
                self.finish_complete();
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for CapturedBodyStream {
    fn drop(&mut self) {
        self.finish_partial("request_body_incomplete");
    }
}

#[tokio::test]
async fn only_responses_defers_wire_bytes_to_the_json_extractor() {
    use stravia_runtime_contract::protocol::ids::{
        ANTHROPIC_MESSAGES_2023_06_01, GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
        OPEN_RESPONSES_2026_04_24, OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
    };
    let dir = tempfile::tempdir().unwrap();
    let gateway = Gateway::new(crate::config::GatewayConfig {
        data_dir: dir.path().to_owned(),
        ..Default::default()
    })
    .await
    .unwrap();
    for protocol in [
        OPEN_RESPONSES_2026_04_24,
        OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        ANTHROPIC_MESSAGES_2023_06_01,
        GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
    ] {
        let observer =
            gateway
                .observation
                .observe_ingress(crate::interaction_observation::IngressStart {
                    id: uuid::Uuid::new_v4().to_string(),
                    method: "POST".into(),
                    path: "/".into(),
                    protocol: protocol.to_string(),
                });
        let extensions = super::context::ContextBag::new();
        let chunks = [b"{".as_slice(), b"\xff".as_slice()];
        let body = Body::from_stream(futures::stream::iter(
            chunks.map(Ok::<_, std::convert::Infallible>),
        ));
        let stream = CapturedBodyStream::new(
            body,
            observer.capture().unwrap(),
            protocol,
            extensions.clone(),
        );
        let delivered = axum::body::to_bytes(Body::from_stream(stream), 64)
            .await
            .unwrap();
        assert_eq!(delivered.as_ref(), b"{\xff");
        let deferred = extensions.take::<JsonCapture>();
        if protocol == OPEN_RESPONSES_2026_04_24 {
            assert_eq!(deferred.unwrap().bytes, delivered);
        } else {
            assert!(
                deferred.is_none(),
                "{protocol} must not record the body twice"
            );
        }
    }
    gateway.shutdown().await;
}

async fn protocol_not_found() -> Response {
    ingress::open_responses::responses::protocol_error(
        StatusCode::NOT_FOUND,
        "not_found",
        None,
        "The requested protocol resource was not found.",
    )
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod compaction_tests;

#[cfg(test)]
mod upload_grant_tests;
