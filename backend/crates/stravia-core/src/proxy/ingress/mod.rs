pub(crate) mod admission;
#[cfg(test)]
mod admission_tests;
pub(crate) mod anthropic_messages;
pub mod google_generative;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod host_json;
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
mod host_json {
    pub(super) fn parse_value(bytes: &[u8]) -> serde_json::Result<serde_json::Value> {
        serde_json::from_slice(bytes)
    }
}
pub(crate) mod observation;
pub mod open_responses;
pub mod openai_compatible;

use super::{
    context::RequestContext,
    error_envelope::{CanonicalErrorCode as Code, ProtocolErrorEnvelope},
    server::JsonCapture,
};
use crate::interaction_observation::{IngressObserver, RunEvent, WirePayload};
use axum::{
    Json,
    extract::{FromRequest, Request, rejection::JsonRejection},
    http::StatusCode,
    response::Response,
};
use serde_json::{Value, json};
use stravia_runtime_contract::protocol::ids::Protocol;

/// 让 axum 校验媒体类型、字节上限与语法；取得请求观测器后才交付拒绝。
pub struct ProtocolJson<T>(Result<T, ProtocolErrorEnvelope>);

impl<S: Send + Sync, T: serde::de::DeserializeOwned + 'static> FromRequest<S> for ProtocolJson<T> {
    type Rejection = std::convert::Infallible;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        // 只对明确的 JSON 媒体类型走捷径；参数、+json 及其他类型交由 axum 判断。
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        if request
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .is_some_and(|v| v == "application/json")
        {
            let result = bytes::Bytes::from_request(request, state)
                .await
                .map_err(JsonRejection::from)
                .and_then(|bytes| {
                    let mut body = None::<T>;
                    if let Some(value) =
                        (&mut body as &mut dyn std::any::Any).downcast_mut::<Option<Value>>()
                    {
                        *value = host_json::parse_value(&bytes).ok();
                    }
                    match body {
                        Some(body) => Ok(body),
                        None => Json::<T>::from_bytes(&bytes).map(|Json(body)| body),
                    }
                });
            return Ok(Self(result.map_err(json_rejection)));
        }
        Ok(Self(
            Json::<T>::from_request(request, state)
                .await
                .map(|Json(body)| body)
                .map_err(json_rejection),
        ))
    }
}

fn json_rejection(rejection: JsonRejection) -> ProtocolErrorEnvelope {
    match rejection {
        JsonRejection::MissingJsonContentType(_) => {
            let mut error = ProtocolErrorEnvelope::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                Code::UnsupportedMediaType,
                "Content-Type must be application/json.",
            );
            error.param = Some("content_type");
            error
        }
        JsonRejection::BytesRejection(ref error)
            if error.status() == StatusCode::PAYLOAD_TOO_LARGE =>
        {
            ProtocolErrorEnvelope::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                Code::RequestTooLarge,
                "Request body exceeds the size limit.",
            )
        }
        JsonRejection::JsonSyntaxError(_) => ProtocolErrorEnvelope::new(
            StatusCode::BAD_REQUEST,
            Code::InvalidJson,
            "Request body must be valid JSON.",
        ),
        _ => ProtocolErrorEnvelope::new(
            StatusCode::BAD_REQUEST,
            Code::InvalidRequest,
            "Invalid request body.",
        ),
    }
}

fn omitted(reason: &str, byte_len: Option<usize>) -> Value {
    let mut value =
        json!({"original_wire_bytes":false,"content_capture":"omitted","reason":reason});
    if let Some(len) = byte_len {
        value["byte_len"] = len.into();
    }
    value
}

pub(super) fn body_chunk(
    protocol: stravia_runtime_contract::protocol::ids::ProtocolId,
    payload: WirePayload,
) -> RunEvent {
    RunEvent::Wire {
        direction: "client_to_platform".into(),
        transport: "http".into(),
        protocol: protocol.to_string(),
        message_type: "body_chunk".into(),
        model_turn_id: None,
        attempt_id: None,
        status_code: None,
        url: None,
        headers: crate::flight_recorder::WireHeaders::Empty,
        payload,
    }
}

fn decode_error_response(
    protocol: Protocol,
    public: &str,
    error: impl std::fmt::Display,
) -> Response {
    let mut response =
        ProtocolErrorEnvelope::new(StatusCode::BAD_REQUEST, Code::InvalidRequest, public)
            .response(protocol);
    if let Some(diagnostic) = response
        .extensions_mut()
        .get_mut::<crate::interaction_observation::FailureDiagnostic>()
    {
        diagnostic.message = Some(crate::interaction_observation::redact_text(
            &error.to_string(),
        ));
    }
    response
}

impl ProtocolJson<Value> {
    fn observed(
        self,
        ctx: &RequestContext,
        observer: IngressObserver,
    ) -> Result<(Value, IngressObserver), Box<Response>> {
        let protocol = ctx.ingress_protocol;
        if let Some(raw) = ctx.extensions.take::<JsonCapture>() {
            observer.record_debug(|| {
                body_chunk(
                    protocol,
                    match &self.0 {
                        Err(error) => omitted(error.code.as_str(), Some(raw.byte_len)).into(),
                        Ok(body) => {
                            open_responses::responses::observed_input(Some(body), raw.bytes)
                        }
                    },
                )
            });
        } else if let Err(error) = &self.0
            && (protocol.protocol == Protocol::OpenResponses
                || matches!(error.status.as_u16(), 413 | 415))
        {
            // 提取器可能未读至 EOF，不能将已读前缀长度当作完整长度。
            observer
                .record_debug(|| body_chunk(protocol, omitted(error.code.as_str(), None).into()));
        }
        match self.0 {
            Ok(body) => Ok((body, observer)),
            Err(error) => {
                let code = error.code.clone();
                Err(Box::new(observation::reject(
                    observer,
                    "decode",
                    code.as_str(),
                    error.response(protocol.protocol),
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Gateway,
        config::GatewayConfig,
        interaction_observation::FailureDiagnostic,
        proxy::server::{PROXY_JSON_BODY_LIMIT_BYTES, create_router},
    };
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;

    #[tokio::test]
    async fn decode_detail_is_only_available_in_the_diagnostic() {
        for protocol in [
            Protocol::OpenAICompatible,
            Protocol::AnthropicMessages,
            Protocol::GoogleGemini,
        ] {
            let response = decode_error_response(protocol, "Invalid request.", "missing messages");
            let diagnostic = response.extensions().get::<FailureDiagnostic>().unwrap();
            assert_eq!(diagnostic.message.as_deref(), Some("missing messages"));
            let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["error"]["message"], "Invalid request.");
            assert!(!body.to_string().contains("missing messages"));
        }
    }

    #[tokio::test]
    async fn json_data_rejection_is_not_a_syntax_error() {
        let request = Request::post("/")
            .header("content-type", "application/json")
            .body(Body::from("\"not a number\""))
            .unwrap();
        let ProtocolJson(result) = ProtocolJson::<u32>::from_request(request, &())
            .await
            .unwrap();
        let error = result.unwrap_err();
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert_eq!(error.code, Code::InvalidRequest);
        assert!(!error.message.contains("not a number"));
    }

    #[tokio::test]
    async fn request_json_matches_axum_on_wire_boundaries() {
        let text = "\"\\\n🎵世界".repeat(24_000);
        let messages = json!({
            "model": "example",
            "messages": [{"role":"user", "content":[
                {"type":"text", "text":text},
                {"type":"image_url", "image_url":{"url":"data:image/png;base64,AAAA"}},
                {"type":"tool_use", "name":"lookup", "input":{"city":"東京"}}
            ]}]
        });
        let nested = |n| format!("{}null{}", "[".repeat(n), "]".repeat(n)).into_bytes();
        for bytes in [
            serde_json::to_vec(&messages).unwrap(),
            br#"{"input":[{"type":"function_call","arguments":"{\"x\":1}"}],"model":"a","\u006dodel":"b"}"#.to_vec(),
            br#"{"n":[-0,-0.0,0.12500,1e-3000,1E+3000,18446744073709551616,-9223372036854775809]}"#.to_vec(),
            br#"{"n":[1.230000000000000000000000000007,18446744073709551615]}"#.to_vec(),
            br#"{"input":"\ud83c\udfb5"}"#.to_vec(),
            br#"{"input":"\ud800"}"#.to_vec(),
            br#"{"a":1,}"#.to_vec(),
            br#"{"a":01}"#.to_vec(),
            br#"{"a":true} null"#.to_vec(),
            b"\"\xff\"".to_vec(),
            nested(127),
            nested(128),
        ] {
            let expected = Json::<Value>::from_bytes(&bytes).map(|Json(v)| v).map_err(json_rejection);
            let request = Request::post("/").header("content-type", "application/json")
                .body(Body::from(bytes)).unwrap();
            let ProtocolJson(actual) = ProtocolJson::<Value>::from_request(request, &()).await.unwrap();
            let outcome = |result: Result<Value, ProtocolErrorEnvelope>| result
                .map(|v| v.to_string()).map_err(|e| (e.status, e.code, e.message));
            assert_eq!(outcome(actual), outcome(expected));
        }
    }

    #[tokio::test]
    async fn inference_routes_reject_bad_bodies_in_the_client_protocol() {
        let dir = tempfile::tempdir().unwrap();
        let gateway = Gateway::new(GatewayConfig {
            data_dir: dir.path().to_owned(),
            ..Default::default()
        })
        .await
        .unwrap();
        let router = create_router(gateway.clone());
        for (path, protocol) in [
            ("/v1/responses", Protocol::OpenResponses),
            ("/v1/chat/completions", Protocol::OpenAICompatible),
            ("/v1/messages", Protocol::AnthropicMessages),
            (
                "/v1beta/models/example:generateContent",
                Protocol::GoogleGemini,
            ),
        ] {
            for (status, reason) in [
                (400, "invalid_json"),
                (413, "request_too_large"),
                (415, "unsupported_media_type"),
            ] {
                let mut request = Request::post(path);
                if status != 415 {
                    request = request.header("content-type", "application/json");
                }
                let body = if status == 413 {
                    // 重用一块内存，经过实际的解压、观测和字节上限层。
                    let block = bytes::Bytes::from(vec![b' '; 1024 * 1024]);
                    let count = PROXY_JSON_BODY_LIMIT_BYTES / block.len() + 1;
                    Body::from_stream(futures::stream::iter(
                        (0..count).map(move |_| Ok::<_, std::convert::Infallible>(block.clone())),
                    ))
                } else {
                    Body::from("{\"private_body_fragment\":")
                };
                let response = router
                    .clone()
                    .oneshot(request.body(body).unwrap())
                    .await
                    .unwrap();
                assert_eq!(response.status().as_u16(), status, "{path}");
                assert_eq!(response.headers()["content-type"], "application/json");
                let diagnostic = response.extensions().get::<FailureDiagnostic>().unwrap();
                assert_eq!(diagnostic.code.as_deref(), Some(reason));
                assert!(
                    !diagnostic
                        .message
                        .as_ref()
                        .unwrap()
                        .contains("private_body_fragment")
                );
                let body: Value =
                    serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap())
                        .unwrap();
                assert!(!body.to_string().contains("private_body_fragment"));
                let error = &body["error"];
                if protocol == Protocol::GoogleGemini {
                    assert_eq!(error["status"], "INVALID_ARGUMENT");
                    assert_eq!(error["code"], status);
                    assert_eq!(error["details"][0]["reason"], reason);
                } else {
                    assert_eq!(error["code"], reason);
                    if protocol == Protocol::AnthropicMessages {
                        assert_eq!(body["type"], "error");
                        assert_eq!(
                            error["type"],
                            if status == 413 {
                                "request_too_large"
                            } else {
                                "invalid_request_error"
                            }
                        );
                    }
                }
            }
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let response = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("http://{address}/v1/responses"))
            .header("connection", "upgrade")
            .header("upgrade", "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
            .header("origin", "https://blocked.invalid")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body: Value = serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
        assert_eq!(body["error"]["code"], "origin_not_allowed");
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        gateway.shutdown().await;
        if let Some(pool) = &gateway._sqlite_pool {
            pool.close().await;
        }
        drop(gateway);
        crate::proxy::test_cleanup::close_temp_dir(dir);
    }
}
