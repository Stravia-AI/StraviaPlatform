use std::collections::BTreeMap;
use std::path::PathBuf;
use stravia_admin::GatewayAdminExt;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request as AxumRequest, State};
use axum::http::{HeaderMap, Method, Request, StatusCode, Uri};
use axum::response::Response;

use stravia_core::Gateway;
use stravia_core::config::GatewayConfig;
use stravia_core::data_paths::DataPaths;
use stravia_core::db::models::{
    CreateApiKey, CreateProvider, CreateRoute, CreateTarget, ProviderCredentialInput,
    ProviderSourceInput, UpdateRoute,
};
use stravia_core::plugin::{ConfirmPluginUpdate, PluginSource};
use stravia_core::provider_models::CreateManualProviderModel;
use stravia_core::proxy::server::create_router;
use stravia_runtime_contract::protocol::ir::AiResponse;
use tokio::sync::{mpsc, oneshot};
use tower::ServiceExt;

use crate::support::sqlite_fixture;
use crate::vendor_observation::{
    finished_observation, observation_bundle_records, wire_payload_bytes,
};

const LIFECYCLE_VENDOR: &str = "fixture.lifecycle";
const OTHER_VENDOR: &str = "fixture.lifecycle.other";

struct PendingUpstream {
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Vec<u8>,
    response: oneshot::Sender<UpstreamReply>,
}

impl PendingUpstream {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }

    fn reply(self, reply: UpstreamReply) {
        let _ = self.response.send(reply);
    }
}

struct UpstreamReply {
    status: StatusCode,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
    truncate: bool,
}

impl UpstreamReply {
    fn model(text: &str) -> Self {
        let mut response = AiResponse::new("fixture-response", "fixture-model");
        response.push_output_text(text);
        Self {
            status: StatusCode::OK,
            headers: vec![("content-type", "application/json".into())],
            body: serde_json::to_vec(&response).expect("serialize fixture response"),
            truncate: false,
        }
    }

    fn redirect(location: String) -> Self {
        Self {
            status: StatusCode::FOUND,
            headers: vec![("location", location)],
            body: Vec::new(),
            truncate: false,
        }
    }

    fn ndjson(lines: &[serde_json::Value]) -> Self {
        let mut body = lines
            .iter()
            .map(serde_json::Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            .into_bytes();
        body.push(b'\n');
        Self {
            status: StatusCode::OK,
            headers: vec![("content-type", "application/x-ndjson".into())],
            body,
            truncate: false,
        }
    }

    fn truncated() -> Self {
        Self {
            status: StatusCode::OK,
            headers: vec![
                ("content-type", "application/json".into()),
                ("content-length", "4096".into()),
            ],
            body: br#"{"id":"cut-off"#.to_vec(),
            truncate: true,
        }
    }
}

struct TestUpstream {
    base_url: String,
    requests: mpsc::UnboundedReceiver<PendingUpstream>,
    task: tokio::task::JoinHandle<()>,
}

impl TestUpstream {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fixture upstream");
        let address = listener.local_addr().expect("fixture upstream address");
        let (sender, requests) = mpsc::unbounded_channel();
        let router = Router::new().fallback(capture_upstream).with_state(sender);
        let task = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("serve fixture upstream");
        });
        Self {
            base_url: format!("http://{address}"),
            requests,
            task,
        }
    }

    async fn next(&mut self) -> PendingUpstream {
        self.requests
            .recv()
            .await
            .expect("fixture upstream request")
    }

    async fn next_for(
        &mut self,
        call: &mut tokio::task::JoinHandle<(StatusCode, serde_json::Value)>,
    ) -> PendingUpstream {
        tokio::select! {
            request = self.next() => request,
            response = call => panic!("call ended before reaching the expected upstream: {response:?}"),
        }
    }

    fn assert_no_request(&mut self) {
        assert!(
            self.requests.try_recv().is_err(),
            "unexpected additional upstream request"
        );
    }
}

impl Drop for TestUpstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn capture_upstream(
    State(sender): State<mpsc::UnboundedSender<PendingUpstream>>,
    request: AxumRequest,
) -> Response {
    let (parts, body) = request.into_parts();
    let body = to_bytes(body, 4 * 1024 * 1024)
        .await
        .expect("read fixture request")
        .to_vec();
    let (response, receiver) = oneshot::channel();
    sender
        .send(PendingUpstream {
            method: parts.method,
            uri: parts.uri,
            headers: parts.headers,
            body,
            response,
        })
        .expect("test still receives fixture request");
    let reply = receiver.await.unwrap_or(UpstreamReply {
        status: StatusCode::GONE,
        headers: Vec::new(),
        body: Vec::new(),
        truncate: false,
    });
    let mut builder = Response::builder().status(reply.status);
    for (name, value) in reply.headers {
        builder = builder.header(name, value);
    }
    let body = if reply.truncate {
        Body::from_stream(futures::stream::iter([
            Ok(axum::body::Bytes::from(reply.body)),
            Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "intentional fixture truncation",
            )),
        ]))
    } else {
        Body::from(reply.body)
    };
    builder.body(body).expect("fixture response")
}

#[derive(Clone)]
struct Connection {
    provider_id: String,
    route_id: String,
    target_id: String,
}

async fn new_gateway(data_dir: PathBuf) -> anyhow::Result<Gateway> {
    sqlite_fixture::seed_database(&data_dir).await?;
    Gateway::new(GatewayConfig {
        data_dir,
        ..GatewayConfig::default()
    })
    .await
}

fn fixture(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join("target/vendor-test-fixtures")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|error| {
        panic!(
            "missing lifecycle fixture {} ({error}); run `task build:vendor-fixtures`",
            path.display()
        )
    })
}

async fn install(
    gateway: &Gateway,
    artifact: &str,
    allow_data_discard: bool,
) -> anyhow::Result<stravia_core::plugin::PluginSummary> {
    let preview = gateway
        .admin()
        .preview_vendor_plugin(fixture(artifact))
        .await?;
    gateway
        .admin()
        .confirm_vendor_plugin(ConfirmPluginUpdate {
            preview_id: preview.id,
            allow_data_discard,
        })
        .await
}

async fn connection(
    gateway: &Gateway,
    vendor: &str,
    name: &str,
    route_id: &str,
    base_url: &str,
    secret: &str,
    options: serde_json::Map<String, serde_json::Value>,
) -> anyhow::Result<Connection> {
    let provider = gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some(name.into()),
            source: ProviderSourceInput::Custom {
                vendor: vendor.into(),
                channel: "default".into(),
                protocol: Some("fixture-lifecycle".into()),
                base_url: base_url.into(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::Fields {
                values: BTreeMap::from([(
                    "apiKey".into(),
                    serde_json::Value::String(secret.into()),
                )]),
            },
            vendor_options: options,
            rpm_limit: None,
            proxy_mode: "none".to_string(),
        })
        .await?;
    gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "fixture-model",
            CreateManualProviderModel {
                metadata: serde_json::json!({
                    "id": "fixture-model",
                    "name": "Fixture model",
                    "modalities": {"input": ["text"], "output": ["text"]},
                    "tool_call": true
                }),
                template_id: None,
            },
        )
        .await?;
    let route = gateway
        .admin()
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: route_id.into(),
            display_name: None,
            balance: None,
            targets: vec![CreateTarget {
                enabled: true,
                provider_id: provider.id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: "fixture-model".into(),
                priority: Some(0),
                first_token_timeout_ms: None,
                target_retry_budget: Some(0),
                target_cooldown_ms: Some(0),
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: Vec::new(),
            }],
            default_thinking_level: None,
            billing: None,
        })
        .await?;
    Ok(Connection {
        provider_id: provider.id,
        target_id: route.targets[0].id.clone().into(),
        route_id: route.id.into(),
    })
}

async fn api_key(gateway: &Gateway, routes: &[&str]) -> anyhow::Result<String> {
    let project = gateway
        .admin()
        .create_project(stravia_core::db::models::CreateProject {
            name: "Lifecycle fixture project".into(),
            model_ids: routes.iter().map(|route| (*route).into()).collect(),
            ..Default::default()
        })
        .await?;
    Ok(gateway
        .admin()
        .create_api_key(CreateApiKey {
            key: None,
            name: "Lifecycle fixture key".into(),
            project_id: Some(project.id),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: false,
            spend_limit: None,
            spend_reset_policy: None,
        })
        .await?
        .token)
}

async fn invoke(router: Router, token: String, model: String) -> (StatusCode, serde_json::Value) {
    invoke_with_previous(router, token, model, None).await
}

async fn invoke_with_previous(
    router: Router,
    token: String,
    model: String,
    previous_response_id: Option<String>,
) -> (StatusCode, serde_json::Value) {
    let mut request = serde_json::json!({
        "model": model,
        "input": "exercise the lifecycle fixture",
        "store": true
    });
    if let Some(previous_response_id) = previous_response_id {
        request["previous_response_id"] = serde_json::Value::String(previous_response_id);
    }
    let response = router
        .oneshot(
            Request::post("/v1/responses")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(request.to_string()))
                .expect("proxy request"),
        )
        .await
        .expect("proxy response");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("proxy response body");
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| serde_json::json!({ "unparsed": String::from_utf8_lossy(&bytes) }));
    (status, body)
}

async fn invoke_large(
    router: Router,
    token: String,
    model: String,
) -> (StatusCode, serde_json::Value) {
    let response = router
        .oneshot(
            Request::post("/v1/responses")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(
                    serde_json::json!({
                        "model": model,
                        "input": "exercise the lifecycle fixture",
                        "store": true
                    })
                    .to_string(),
                ))
                .expect("proxy request"),
        )
        .await
        .expect("proxy response");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("proxy response body");
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| serde_json::json!({ "unparsed": String::from_utf8_lossy(&bytes) }));
    (status, body)
}

async fn invoke_stream(
    router: Router,
    token: String,
    model: String,
) -> (StatusCode, String, String) {
    let response = router
        .oneshot(
            Request::post("/v1/responses")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(
                    serde_json::json!({
                        "model": model,
                        "input": "exercise the lifecycle fixture",
                        "store": true,
                        "stream": true
                    })
                    .to_string(),
                ))
                .expect("streaming proxy request"),
        )
        .await
        .expect("streaming proxy response");
    let status = response.status();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("streaming proxy response body");
    let body = String::from_utf8(bytes.to_vec()).expect("UTF-8 streaming proxy response");
    (status, content_type, body)
}

fn assert_success_with(response: &(StatusCode, serde_json::Value), expected: &str) {
    assert_eq!(response.0, StatusCode::OK, "proxy response: {}", response.1);
    fn contains_text(value: &serde_json::Value, expected: &str) -> bool {
        match value {
            serde_json::Value::String(text) => text.contains(expected),
            serde_json::Value::Array(values) => {
                values.iter().any(|value| contains_text(value, expected))
            }
            serde_json::Value::Object(values) => {
                values.values().any(|value| contains_text(value, expected))
            }
            _ => false,
        }
    }
    assert!(
        contains_text(&response.1, expected),
        "response did not contain {expected:?}: {}",
        response.1
    );
}

fn options(entries: &[(&str, &str)]) -> serde_json::Map<String, serde_json::Value> {
    entries
        .iter()
        .map(|(key, value)| ((*key).into(), serde_json::Value::String((*value).into())))
        .collect()
}

#[tokio::test]
async fn manual_entrypoints_preserve_raw_and_preencoded_http() -> anyhow::Result<()> {
    use async_compression::tokio::{bufread::GzipDecoder, write::GzipEncoder};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "manual-entrypoints.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let mut targets = Vec::with_capacity(3);

    for mode in ["manual", "raw", "preencoded"] {
        let target = connection(
            &gateway,
            "fixture.manual-entrypoints",
            &format!("manual {mode} account"),
            &format!("manual-{mode}"),
            &upstream.base_url,
            "manual-secret",
            options(&[("mode", mode)]),
        )
        .await?;
        targets.push((mode, target));
    }
    let route_ids = targets
        .iter()
        .map(|(_, target)| target.route_id.as_str())
        .collect::<Vec<_>>();
    let token = api_key(&gateway, &route_ids).await?;
    for (mode, target) in targets {
        let mut call = tokio::spawn(invoke(
            create_router(gateway.clone()),
            token.clone(),
            target.route_id,
        ));
        let request = upstream.next_for(&mut call).await;
        assert_eq!(
            request.header("authorization"),
            Some("Bearer manual-secret")
        );
        assert_eq!(request.header("accept"), None);
        assert_eq!(request.header("user-agent"), None);
        assert_eq!(
            request.header("accept-encoding"),
            (mode == "manual").then_some("gzip"),
        );
        if mode == "preencoded" {
            assert_eq!(request.header("content-encoding"), Some("gzip"));
            let mut application = Vec::new();
            GzipDecoder::new(request.body.as_slice())
                .read_to_end(&mut application)
                .await?;
            let application: serde_json::Value = serde_json::from_slice(&application)?;
            assert!(
                application
                    .to_string()
                    .contains("exercise the lifecycle fixture")
            );
        } else {
            assert_eq!(request.header("content-encoding"), None);
        }

        let expected = format!("manual {mode} response");
        let mut reply = UpstreamReply::model(&expected);
        if mode != "preencoded" {
            let mut encoder = GzipEncoder::new(Vec::new());
            encoder.write_all(&reply.body).await?;
            encoder.shutdown().await?;
            reply.body = encoder.into_inner();
            reply.headers.push(("content-encoding", "gzip".into()));
            reply
                .headers
                .push(("content-length", reply.body.len().to_string()));
        }
        request.reply(reply);
        assert_success_with(&call.await?, &expected);
        upstream.assert_no_request();
    }
    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn manual_entrypoints_exchange_uncompressed_websocket_messages() -> anyhow::Result<()> {
    use axum::extract::ws::{Message, WebSocketUpgrade};
    use axum::routing::get;

    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "manual-entrypoints.wasm", false).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base_url = format!("http://{}", listener.local_addr()?);
    let (observed, mut messages) = mpsc::unbounded_channel();
    let reply = UpstreamReply::model("manual WebSocket response");
    let reply = String::from_utf8(reply.body)?;
    let upstream = Router::new().route(
        "/socket",
        get(move |upgrade: WebSocketUpgrade, headers: HeaderMap| {
            let observed = observed.clone();
            let reply = reply.clone();
            async move {
                upgrade
                    .protocols(["manual-v1"])
                    .on_upgrade(move |mut socket| async move {
                        let Message::Text(text) = socket
                            .recv()
                            .await
                            .expect("request frame")
                            .expect("valid request")
                        else {
                            panic!("manual request must be text");
                        };
                        observed
                            .send((headers, text))
                            .expect("test observes request");
                        socket
                            .send(Message::Text(reply.into()))
                            .await
                            .expect("send response");
                        // 保持连接直到 guest 释放资源，避免以抢先断开掩盖 close 行为。
                        while let Some(message) = socket.recv().await {
                            if matches!(message, Ok(Message::Close(_))) {
                                break;
                            }
                        }
                    })
            }
        }),
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, upstream)
            .await
            .expect("serve manual WS upstream");
    });
    let target = connection(
        &gateway,
        "fixture.manual-entrypoints",
        "manual WebSocket account",
        "manual-websocket",
        &base_url,
        "manual-ws-secret",
        options(&[
            ("mode", "websocket"),
            (
                "auxUrl",
                &format!("{}/socket", base_url.replacen("http", "ws", 1)),
            ),
        ]),
    )
    .await?;
    let token = api_key(&gateway, &[&target.route_id]).await?;
    let mut call = tokio::spawn(invoke(
        create_router(gateway.clone()),
        token,
        target.route_id,
    ));
    let (headers, text) = tokio::select! {
        biased;
        request = messages.recv() => request.expect("manual WS request"),
        response = &mut call => panic!("manual WS returned before request: {:?}", response?),
    };
    assert_eq!(
        headers.get("authorization").unwrap(),
        "Bearer manual-ws-secret"
    );
    assert_eq!(headers.get("accept-encoding").unwrap(), "gzip");
    assert_eq!(headers.get("sec-websocket-protocol").unwrap(), "manual-v1");
    assert!(!headers.contains_key("sec-websocket-extensions"));
    let application: serde_json::Value = serde_json::from_str(&text)?;
    assert!(
        application
            .to_string()
            .contains("exercise the lifecycle fixture")
    );
    assert_success_with(&call.await?, "manual WebSocket response");
    gateway.shutdown().await;
    server.abort();
    Ok(())
}

#[tokio::test]
async fn real_wasm_compression_transports_application_bytes_in_both_directions()
-> anyhow::Result<()> {
    use async_compression::tokio::{bufread::GzipDecoder, write::GzipEncoder};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "lifecycle-v1.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let target = connection(
        &gateway,
        LIFECYCLE_VENDOR,
        "compressed account",
        "lifecycle-compression",
        &upstream.base_url,
        "local-compression-secret",
        options(&[("mode", "compression")]),
    )
    .await?;
    let token = api_key(&gateway, &[&target.route_id]).await?;
    let mut call = tokio::spawn(invoke(
        create_router(gateway.clone()),
        token,
        target.route_id,
    ));
    let request = upstream.next_for(&mut call).await;
    assert_eq!(request.header("content-encoding"), Some("gzip"));
    let mut decoder = GzipDecoder::new(request.body.as_slice());
    let mut application = Vec::new();
    decoder.read_to_end(&mut application).await?;
    let application: serde_json::Value = serde_json::from_slice(&application)?;

    assert!(
        application
            .to_string()
            .contains("exercise the lifecycle fixture")
    );

    let mut reply = UpstreamReply::model("compressed upstream response");
    let mut encoder = GzipEncoder::new(Vec::new());
    encoder.write_all(&reply.body).await?;
    encoder.shutdown().await?;
    reply.body = encoder.into_inner();
    reply.headers.push(("content-encoding", "gzip".into()));
    request.reply(reply);
    assert_success_with(&call.await?, "compressed upstream response");
    upstream.assert_no_request();
    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn real_wasm_stream_preserves_typed_quota_over_http_429() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "lifecycle-v1.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let target = connection(
        &gateway,
        LIFECYCLE_VENDOR,
        "typed quota account",
        "lifecycle-typed-quota",
        &upstream.base_url,
        "quota-secret",
        options(&[("mode", "typed-quota")]),
    )
    .await?;
    let token = api_key(&gateway, &[&target.route_id]).await?;
    let call = tokio::spawn(invoke_stream(
        create_router(gateway),
        token,
        target.route_id,
    ));

    let request = upstream.next().await;
    assert_eq!(request.method, Method::POST);
    assert_eq!(request.uri.path(), "/infer");
    request.reply(UpstreamReply {
        status: StatusCode::TOO_MANY_REQUESTS,
        headers: vec![("content-type", "application/json".into())],
        body: br#"{"error":{"type":"rate_limit_error"}}"#.to_vec(),
        truncate: false,
    });

    let (status, content_type, body) = call.await?;
    assert_eq!(status, StatusCode::OK, "streaming proxy response: {body}");
    assert!(
        content_type.starts_with("text/event-stream"),
        "streaming response content type: {content_type}"
    );
    let events = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .map(|data| serde_json::from_str::<serde_json::Value>(data).expect("SSE JSON event"))
        .collect::<Vec<_>>();
    let partial_index = events
        .iter()
        .position(|event| {
            event["type"] == "response.output_text.delta"
                && event["delta"] == "visible partial before quota"
        })
        .expect("visible partial text delta");
    let failed_indices = events
        .iter()
        .enumerate()
        .filter_map(|(index, event)| (event["type"] == "response.failed").then_some(index))
        .collect::<Vec<_>>();
    assert_eq!(
        failed_indices.len(),
        1,
        "exactly one failed terminal: {body}"
    );
    let failed_index = failed_indices[0];
    assert!(partial_index < failed_index);
    assert_eq!(
        failed_index,
        events.len() - 1,
        "failure must be terminal: {body}"
    );
    assert!(
        !events.iter().any(|event| event["type"] == "error"),
        "started response must not emit a standalone error: {body}"
    );
    let failed_response = &events[failed_index]["response"];
    let public_error = &failed_response["error"];
    assert_eq!(public_error["type"], "quota_exceeded");
    assert_eq!(public_error["code"], "quota_exceeded");
    assert_eq!(failed_response["status"], "failed");
    assert!(
        failed_response["output"]
            .as_array()
            .expect("failed response output")
            .iter()
            .any(|item| {
                item["type"] == "message"
                    && item["status"] == "incomplete"
                    && item["content"][0]["type"] == "output_text"
                    && item["content"][0]["text"] == "visible partial before quota"
            }),
        "failure must preserve partial output: {body}"
    );
    // fixture 未报告 usage，失败快照必须保留未知，不能补成零或漏掉字段。
    assert_eq!(failed_response.get("usage"), Some(&serde_json::Value::Null));
    assert!(
        !events
            .iter()
            .any(|event| event["type"] == "response.completed"),
        "failed stream must not become a successful completion: {body}"
    );
    upstream.assert_no_request();
    Ok(())
}

#[tokio::test]
async fn vendor_network_diagnostics_preserve_raw_selected_protocol_ndjson_bytes()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "lifecycle-v1.wasm", false).await?;
    let mut observations = gateway.admin().observation_subscribe(0);
    let mut upstream = TestUpstream::start().await;
    let target = connection(
        &gateway,
        LIFECYCLE_VENDOR,
        "diagnostic NDJSON account",
        "lifecycle-diagnostic-ndjson",
        &upstream.base_url,
        "license-7B9Q-X5M2",
        options(&[("mode", "diagnostics")]),
    )
    .await?;
    let token = api_key(&gateway, &[&target.route_id]).await?;
    let router = create_router(gateway.clone());
    let call = tokio::spawn(invoke(router, token, target.route_id));
    let request = upstream.next().await;
    let lines = vec![
        serde_json::json!({"type": "text-delta", "text": "first-ndjson-business"}),
        serde_json::json!({"type": "finish", "text": "second-ndjson-business"}),
    ];
    request.reply(UpstreamReply::ndjson(&lines));
    assert_success_with(&call.await?, "first-ndjson-business");
    let (interaction_id, _) = finished_observation(&gateway, &mut observations).await?;
    let records = observation_bundle_records(&gateway, &interaction_id).await?;
    let chunks = records
        .iter()
        .filter(|record| {
            record["direction"] == "upstream_response"
                && record["protocol"] == "command-code/generate/v1"
                && record["message_type"] == "body_chunk"
        })
        .collect::<Vec<_>>();
    assert!(
        !chunks.is_empty(),
        "actual Wasm HTTP response was not captured"
    );
    assert!(chunks.iter().all(|record| {
        record["layer"] == "wire"
            && record["stage"].is_null()
            && record["model_turn_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
            && record["attempt_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
    }));
    let captured = chunks.iter().try_fold(Vec::new(), |mut body, record| {
        body.extend(wire_payload_bytes(record)?);
        Ok::<_, anyhow::Error>(body)
    })?;
    let mut expected = lines
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        .into_bytes();
    expected.push(b'\n');
    assert_eq!(captured, expected);
    Ok(())
}

#[tokio::test]
async fn vendor_network_wire_and_observations_only_mask_authorization() -> anyhow::Result<()> {
    const LICENSE: &str = "license-7B9Q-X5M2";
    const PRIVATE_STATE: &str = "state-4N8P-C6R3";

    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "lifecycle-v1.wasm", false).await?;
    let mut observations = gateway.admin().observation_subscribe(0);
    let mut upstream = TestUpstream::start().await;
    let target = connection(
        &gateway,
        LIFECYCLE_VENDOR,
        "diagnostic secret account",
        "lifecycle-diagnostic-secrets",
        &upstream.base_url,
        LICENSE,
        options(&[("mode", "diagnostics")]),
    )
    .await?;
    let token = api_key(&gateway, &[&target.route_id]).await?;
    let router = create_router(gateway.clone());
    let call = tokio::spawn(invoke(router, token, target.route_id));
    let request = upstream.next().await;
    request.reply(UpstreamReply::ndjson(&[
        serde_json::json!({
            "type": "text-delta",
            "text": format!("first-live-business {LICENSE}"),
        }),
        serde_json::json!({
            "type": "finish",
            "text": format!("second-live-business {PRIVATE_STATE}"),
        }),
    ]));
    assert_success_with(&call.await?, "first-live-business");

    let (interaction_id, live) = finished_observation(&gateway, &mut observations).await?;
    assert!(
        live.contains("first-live-business"),
        "live diagnostic content: {live}"
    );
    assert!(
        live.contains("second-live-business"),
        "live diagnostic content: {live}"
    );
    assert!(live.contains(LICENSE), "live diagnostic content: {live}");
    assert!(
        live.contains(PRIVATE_STATE),
        "live diagnostic content: {live}"
    );

    let records = observation_bundle_records(&gateway, &interaction_id).await?;
    let persisted = serde_json::to_string(&records)?;
    assert!(persisted.contains("retained-network-business-field"));
    assert!(persisted.contains("first-live-business"));
    assert!(persisted.contains("second-live-business"));
    assert!(
        persisted.contains(LICENSE),
        "raw Wire body/header: {persisted}"
    );
    assert!(
        persisted.contains(PRIVATE_STATE),
        "raw Wire body/header: {persisted}"
    );
    let request = records
        .iter()
        .find(|record| {
            record["direction"] == "upstream_request"
                && record["message_type"] == "request"
                && record["url"]
                    .as_str()
                    .is_some_and(|url| url.ends_with("/infer"))
        })
        .expect("actual Wasm HTTP request wire record");
    assert_eq!(request["schema_version"], 4);
    let headers = request["headers"]
        .as_object()
        .expect("captured request headers object");
    let header = |name: &str| {
        let mut matching = headers
            .iter()
            .filter(|(field_name, _)| field_name.eq_ignore_ascii_case(name));
        let (_, value) = matching.next().expect("captured request field");
        assert!(matching.next().is_none(), "unexpected duplicate {name}");
        value
    };
    let authorization = header("authorization")
        .as_str()
        .expect("redacted authorization header");
    assert!(
        authorization.starts_with("<REDACTED:authorization:len="),
        "unexpected authorization redaction: {authorization}"
    );
    assert!(!authorization.contains(LICENSE));
    assert!(!authorization.contains(PRIVATE_STATE));
    assert_eq!(header("x-license"), &serde_json::json!(LICENSE));
    assert_eq!(header("x-plugin-state"), &serde_json::json!(PRIVATE_STATE));
    let request_body = wire_payload_bytes(request)?;
    assert!(
        request_body
            .windows(LICENSE.len())
            .any(|window| window == LICENSE.as_bytes())
    );
    assert!(
        request_body
            .windows(PRIVATE_STATE.len())
            .any(|window| window == PRIVATE_STATE.as_bytes())
    );
    Ok(())
}

#[tokio::test]
async fn protocol_selection_errors_preserve_diagnostics_but_protect_client_errors()
-> anyhow::Result<()> {
    const LICENSE: &str = "license-7B9Q-X5M2";
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "lifecycle-v1.wasm", false).await?;
    let mut observations = gateway.admin().observation_subscribe(0);
    let mut upstream = TestUpstream::start().await;
    let target = connection(
        &gateway,
        LIFECYCLE_VENDOR,
        "selection error account",
        "lifecycle-selection-error",
        &upstream.base_url,
        LICENSE,
        options(&[("mode", "selection-error")]),
    )
    .await?;
    let token = api_key(&gateway, &[&target.route_id]).await?;

    let failed = invoke(create_router(gateway.clone()), token, target.route_id).await;
    assert!(failed.0.is_server_error());
    assert!(!failed.1.to_string().contains(LICENSE));
    upstream.assert_no_request();

    let (_, live) = finished_observation(&gateway, &mut observations).await?;
    assert!(live.contains("selection-business-rejected"));
    assert!(live.contains(LICENSE));
    let admin = gateway.admin();
    admin.observation_flush().await?;
    let failures = admin.client_errors(Default::default()).await?;
    let persisted = serde_json::to_string(&failures)?;
    assert!(
        failures.items.iter().any(|failure| {
            failure
                .error
                .message
                .as_deref()
                .is_some_and(|message| message.contains("selection-business-rejected"))
        }),
        "persisted failure diagnostics: {persisted}"
    );
    assert!(persisted.contains(LICENSE));
    Ok(())
}

async fn assert_wasm_fault_is_scoped(
    mode: &str,
    context: Option<stravia_core::proxy::context::RequestContext>,
) -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "lifecycle-v1.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let fault_route = format!("lifecycle-{mode}");
    let fault = connection(
        &gateway,
        LIFECYCLE_VENDOR,
        &format!("{mode} account"),
        &fault_route,
        &upstream.base_url,
        "fault-secret",
        options(&[("mode", mode)]),
    )
    .await?;
    let healthy = connection(
        &gateway,
        LIFECYCLE_VENDOR,
        "healthy account",
        "lifecycle-after-fault",
        &upstream.base_url,
        "healthy-secret",
        options(&[]),
    )
    .await?;
    let token = api_key(&gateway, &[&fault.route_id, &healthy.route_id]).await?;
    let router = create_router(gateway.clone());
    let expected_status = if context.is_some() {
        StatusCode::GATEWAY_TIMEOUT
    } else {
        StatusCode::BAD_GATEWAY
    };
    let mut deadline_control = None;
    let fault_router = if let Some(context) = context {
        deadline_control = Some((
            context.deadline.clone(),
            gateway.admin().observation_subscribe(0),
        ));
        Router::new()
            .route(
                "/v1/responses",
                axum::routing::post(
                    stravia_core::proxy::ingress::open_responses::responses::handler,
                ),
            )
            .with_state(gateway.clone())
            .layer(axum::Extension(context))
    } else {
        router.clone()
    };

    let mut fault_call = tokio::spawn(invoke(fault_router, token.clone(), fault.route_id));
    if let Some((deadline, mut observations)) = deadline_control {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                tokio::select! {
                    response = &mut fault_call => {
                        anyhow::bail!("guest finished before its deadline was expired: {:?}", response?);
                    }
                    update = futures::StreamExt::next(&mut observations) => {
                        let Some(update) = update else {
                            anyhow::bail!("observation stream ended before the guest started");
                        };
                        // 首个 attempt 的 Started 合并进 Model Turn 开始事件。
                        if let stravia_admin::ObservationUpdate::Change(event) = update
                            && event.kind == "model_turn_started"
                        {
                            break;
                        }
                    }
                }
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        // Started 由真实 guest 发出；此后主动过期共享时限，避免等待产品的
        // 300 秒空闲窗口，也不把 CPU 死循环重新伪装成已移除的 fuel 配额错误。
        deadline.reset(std::time::Instant::now());
    }
    let failed = tokio::select! {
        response = &mut fault_call => response?,
        request = upstream.next() => {
            request.reply(UpstreamReply::model("resource limit was bypassed"));
            panic!("{mode} exceeded its budget but continued with network I/O");
        }
    };
    assert_eq!(
        failed.0, expected_status,
        "unexpected fault response: {}",
        failed.1
    );
    assert_eq!(
        failed.1.get("usage"),
        None,
        "failed operation must not report known usage: {}",
        failed.1
    );
    upstream.assert_no_request();

    let healthy_call = tokio::spawn(invoke(router, token, healthy.route_id));
    let request = upstream.next().await;
    assert_eq!(request.header("x-state-before"), Some("0"));
    assert_eq!(
        request.header("authorization"),
        Some("Bearer healthy-secret")
    );
    request.reply(UpstreamReply::model("healthy-after-wasm-fault"));
    assert_success_with(&healthy_call.await?, "healthy-after-wasm-fault");

    let summary = gateway
        .admin()
        .list_vendor_plugins()
        .await?
        .into_iter()
        .find(|plugin| plugin.vendor_id == LIFECYCLE_VENDOR)
        .expect("lifecycle plugin remains installed");
    assert_eq!(summary.version, "1.0.0");
    assert_eq!(summary.status, "ready");
    Ok(())
}

#[tokio::test]
async fn invalid_component_or_contract_never_replaces_the_working_generation() -> anyhow::Result<()>
{
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    let installed = install(&gateway, "lifecycle-v1.wasm", false).await?;
    assert_eq!(installed.version, "1.0.0");
    assert_eq!(installed.source, PluginSource::Local);

    let mut upstream = TestUpstream::start().await;
    let target = connection(
        &gateway,
        LIFECYCLE_VENDOR,
        "working lifecycle provider",
        "lifecycle-working",
        &upstream.base_url,
        "working-secret",
        options(&[]),
    )
    .await?;
    let token = api_key(&gateway, &[&target.route_id]).await?;
    let router = create_router(gateway.clone());

    let first = tokio::spawn(invoke(
        router.clone(),
        token.clone(),
        target.route_id.clone(),
    ));
    let request = upstream.next().await;
    assert_eq!(request.header("x-fixture-version"), Some("1.0.0"));
    assert_eq!(
        request.header("authorization"),
        Some("Bearer working-secret")
    );
    request.reply(UpstreamReply::model("working-before-rejection"));
    assert_success_with(&first.await?, "working-before-rejection");

    let malformed = gateway
        .admin()
        .preview_vendor_plugin(b"not a WebAssembly component".to_vec())
        .await;
    assert!(malformed.is_err());
    let unsupported = gateway
        .admin()
        .preview_vendor_plugin(fixture("lifecycle-host-incompatible.wasm"))
        .await;
    assert!(unsupported.is_err());

    let second = tokio::spawn(invoke(router, token, target.route_id));
    let request = upstream.next().await;
    assert_eq!(request.header("x-fixture-version"), Some("1.0.0"));
    assert_eq!(request.header("x-state-before"), Some("1"));
    request.reply(UpstreamReply::model("working-after-rejection"));
    assert_success_with(&second.await?, "working-after-rejection");
    Ok(())
}

#[tokio::test]
async fn provider_state_secrets_and_network_grants_remain_connection_scoped() -> anyhow::Result<()>
{
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "lifecycle-v1.wasm", false).await?;
    let mut base = TestUpstream::start().await;
    let mut auxiliary = TestUpstream::start().await;
    let mut forbidden = TestUpstream::start().await;

    let first = connection(
        &gateway,
        LIFECYCLE_VENDOR,
        "first account",
        "lifecycle-first",
        &base.base_url,
        "first-secret",
        options(&[]),
    )
    .await?;
    let second = connection(
        &gateway,
        LIFECYCLE_VENDOR,
        "second account",
        "lifecycle-second",
        &base.base_url,
        "second-secret",
        options(&[]),
    )
    .await?;
    let auxiliary_target = connection(
        &gateway,
        LIFECYCLE_VENDOR,
        "auxiliary origin",
        "lifecycle-aux",
        &base.base_url,
        "aux-secret",
        options(&[("mode", "aux"), ("auxUrl", &auxiliary.base_url)]),
    )
    .await?;
    let forbidden_target = connection(
        &gateway,
        LIFECYCLE_VENDOR,
        "undeclared origin",
        "lifecycle-forbidden",
        &base.base_url,
        "forbidden-secret",
        options(&[("mode", "target"), ("targetUrl", &forbidden.base_url)]),
    )
    .await?;
    let redirect_target = connection(
        &gateway,
        LIFECYCLE_VENDOR,
        "redirect origin",
        "lifecycle-redirect",
        &base.base_url,
        "redirect-secret",
        options(&[("mode", "redirect"), ("auxUrl", &auxiliary.base_url)]),
    )
    .await?;
    let token = api_key(
        &gateway,
        &[
            &first.route_id,
            &second.route_id,
            &auxiliary_target.route_id,
            &forbidden_target.route_id,
            &redirect_target.route_id,
        ],
    )
    .await?;
    let router = create_router(gateway.clone());

    for (target, model, secret, before, answer) in [
        (&first, "lifecycle-first", "first-secret", "0", "first-0"),
        (
            &second,
            "lifecycle-second",
            "second-secret",
            "0",
            "second-0",
        ),
        (&first, "lifecycle-first", "first-secret", "1", "first-1"),
    ] {
        let call = tokio::spawn(invoke(
            router.clone(),
            token.clone(),
            target.route_id.clone(),
        ));
        let request = base.next().await;
        assert_eq!(request.method, Method::POST);
        assert_eq!(request.uri.path(), "/infer");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&request.body)?["model"],
            model,
        );
        let expected_authorization = format!("Bearer {secret}");
        assert_eq!(
            request.header("authorization"),
            Some(expected_authorization.as_str())
        );
        assert_eq!(request.header("x-state-before"), Some(before));
        request.reply(UpstreamReply::model(answer));
        assert_success_with(&call.await?, answer);
    }

    let call = tokio::spawn(invoke(
        router.clone(),
        token.clone(),
        auxiliary_target.route_id,
    ));
    let request = auxiliary.next().await;
    assert_eq!(request.header("authorization"), Some("Bearer aux-secret"));
    request.reply(UpstreamReply::model("declared-auxiliary-origin"));
    assert_success_with(&call.await?, "declared-auxiliary-origin");

    let blocked = invoke(router.clone(), token.clone(), forbidden_target.route_id).await;
    assert_ne!(blocked.0, StatusCode::OK);
    forbidden.assert_no_request();

    let redirected = tokio::spawn(invoke(router, token, redirect_target.route_id));
    let initial = base.next().await;
    assert_eq!(initial.method, Method::GET);
    assert_eq!(initial.uri.path(), "/redirect");
    assert_eq!(
        initial.header("authorization"),
        Some("Bearer redirect-secret")
    );
    initial.reply(UpstreamReply::redirect(format!(
        "{}/redirected",
        auxiliary.base_url
    )));
    let landing = auxiliary.next().await;
    assert_eq!(landing.uri.path(), "/redirected");
    assert_eq!(landing.header("authorization"), None);
    assert_eq!(landing.header("x-fixture-version"), None);
    landing.reply(UpstreamReply::model("redirect-without-secret"));
    assert_success_with(&redirected.await?, "redirect-without-secret");
    Ok(())
}

#[tokio::test]
async fn compatible_update_keeps_continuation_recovery_on_the_original_component()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "lifecycle-v1.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let target = connection(
        &gateway,
        LIFECYCLE_VENDOR,
        "continuation recovery",
        "lifecycle-continuation-recovery",
        &upstream.base_url,
        "continuation-secret",
        options(&[("mode", "continuation")]),
    )
    .await?;
    gateway
        .admin()
        .update_model(
            "lifecycle-continuation-recovery",
            UpdateRoute {
                targets: Some(vec![CreateTarget {
                    provider_id: target.provider_id.clone(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: "fixture-model".into(),
                    enabled: true,
                    priority: Some(0),
                    first_token_timeout_ms: None,
                    target_retry_budget: Some(1),
                    target_cooldown_ms: Some(0),
                    max_queue_wait_ms: None,
                    config_mode: None,
                    thinking_level_map: Vec::new(),
                }]),
                ..Default::default()
            },
        )
        .await?;
    let token = api_key(&gateway, &[&target.route_id]).await?;
    let router = create_router(gateway.clone());

    let seeded = tokio::spawn(invoke(
        router.clone(),
        token.clone(),
        target.route_id.clone(),
    ));
    let seed_request = upstream.next().await;
    assert_eq!(seed_request.header("x-fixture-version"), Some("1.0.0"));
    seed_request.reply(UpstreamReply::model("continuation seed"));
    let seeded = seeded.await?;
    assert_success_with(&seeded, "continuation seed");
    let response_id = seeded.1["id"]
        .as_str()
        .expect("Responses result has a continuation identity")
        .to_owned();

    let mut continued = tokio::spawn(invoke_with_previous(
        router,
        token,
        target.route_id,
        Some(response_id),
    ));
    let old_request = upstream.next_for(&mut continued).await;
    assert_eq!(old_request.header("x-fixture-version"), Some("1.0.0"));
    assert!(
        String::from_utf8_lossy(&old_request.body).contains("fixture-response"),
        "first attempt must carry the upstream continuation identity"
    );

    let preview = gateway
        .admin()
        .preview_vendor_plugin(fixture("lifecycle-v2.wasm"))
        .await?;
    assert!(!preview.cancels_active_operations);
    assert!(preview.active_operations >= 1);
    let updated = gateway
        .admin()
        .confirm_vendor_plugin(ConfirmPluginUpdate {
            preview_id: preview.id,
            allow_data_discard: false,
        })
        .await?;
    assert_eq!(updated.version, "2.0.0");

    old_request.reply(UpstreamReply {
        status: StatusCode::NOT_FOUND,
        headers: vec![("content-type", "application/json".into())],
        body: br#"{"error":"continuation expired"}"#.to_vec(),
        truncate: false,
    });
    let replay = upstream.next_for(&mut continued).await;
    assert_eq!(
        replay.header("x-fixture-version"),
        Some("1.0.0"),
        "continuation recovery must remain on the originally admitted component"
    );
    assert!(
        !String::from_utf8_lossy(&replay.body).contains("previous_response_id"),
        "recovery must replay full history without the rejected continuation"
    );
    replay.reply(UpstreamReply::model("recovered on pinned component"));
    assert_success_with(&continued.await?, "recovered on pinned component");
    Ok(())
}

#[tokio::test]
async fn compatible_update_pins_old_calls_and_routes_new_calls_to_the_new_component()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "lifecycle-v1.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let target = connection(
        &gateway,
        LIFECYCLE_VENDOR,
        "compatible update",
        "lifecycle-compatible",
        &upstream.base_url,
        "compatible-secret",
        options(&[]),
    )
    .await?;
    let token = api_key(&gateway, &[&target.route_id]).await?;
    let router = create_router(gateway.clone());

    let old_call = tokio::spawn(invoke(
        router.clone(),
        token.clone(),
        target.route_id.clone(),
    ));
    let old_request = upstream.next().await;
    assert_eq!(old_request.header("x-fixture-version"), Some("1.0.0"));

    let preview = gateway
        .admin()
        .preview_vendor_plugin(fixture("lifecycle-v2.wasm"))
        .await?;
    assert!(!preview.cancels_active_operations);
    assert!(preview.active_operations >= 1);
    let updated = gateway
        .admin()
        .confirm_vendor_plugin(ConfirmPluginUpdate {
            preview_id: preview.id,
            allow_data_discard: false,
        })
        .await?;
    assert_eq!(updated.version, "2.0.0");

    let new_call = tokio::spawn(invoke(router, token, target.route_id));
    let new_request = upstream.next().await;
    assert_eq!(new_request.header("x-fixture-version"), Some("2.0.0"));
    new_request.reply(UpstreamReply::model("new-generation"));
    assert_success_with(&new_call.await?, "new-generation");

    old_request.reply(UpstreamReply::model("old-generation-finished"));
    assert_success_with(&old_call.await?, "old-generation-finished");
    Ok(())
}

#[tokio::test]
async fn incompatible_update_cancels_only_its_vendor_rejects_late_results_and_resets_only_state()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "lifecycle-v2.wasm", false).await?;
    install(&gateway, "lifecycle-other-v1.wasm", false).await?;
    let mut lifecycle_upstream = TestUpstream::start().await;
    let mut other_upstream = TestUpstream::start().await;
    let lifecycle = connection(
        &gateway,
        LIFECYCLE_VENDOR,
        "incompatible account",
        "lifecycle-incompatible",
        &lifecycle_upstream.base_url,
        "retained-secret",
        options(&[]),
    )
    .await?;
    let other = connection(
        &gateway,
        OTHER_VENDOR,
        "unrelated account",
        "lifecycle-unrelated",
        &other_upstream.base_url,
        "other-secret",
        options(&[]),
    )
    .await?;
    let token = api_key(&gateway, &[&lifecycle.route_id, &other.route_id]).await?;
    let router = create_router(gateway.clone());

    let seed = tokio::spawn(invoke(
        router.clone(),
        token.clone(),
        lifecycle.route_id.clone(),
    ));
    let seed_request = lifecycle_upstream.next().await;
    assert_eq!(seed_request.header("x-state-before"), Some("0"));
    seed_request.reply(UpstreamReply::model("seeded-state"));
    assert_success_with(&seed.await?, "seeded-state");

    let cancelled_call = tokio::spawn(invoke(
        router.clone(),
        token.clone(),
        lifecycle.route_id.clone(),
    ));
    let late_request = lifecycle_upstream.next().await;
    assert_eq!(late_request.header("x-fixture-version"), Some("2.0.0"));
    assert_eq!(late_request.header("x-state-before"), Some("1"));

    let unrelated_call = tokio::spawn(invoke(
        router.clone(),
        token.clone(),
        other.route_id.clone(),
    ));
    let unrelated_request = other_upstream.next().await;
    assert_eq!(
        unrelated_request.header("x-fixture-vendor"),
        Some(OTHER_VENDOR)
    );

    let preview = gateway
        .admin()
        .preview_vendor_plugin(fixture("lifecycle-v3.wasm"))
        .await?;
    assert!(preview.cancels_active_operations);
    assert!(preview.active_operations >= 1);
    let discarded = preview
        .discarded_data
        .iter()
        .find(|discard| discard.provider.id == lifecycle.provider_id)
        .expect("private state discard is disclosed for the affected provider");
    assert_eq!(discarded.kinds, vec!["private_state"]);
    assert!(discarded.recovery_actions.is_empty());
    let rejected = gateway
        .admin()
        .confirm_vendor_plugin(ConfirmPluginUpdate {
            preview_id: preview.id.clone(),
            allow_data_discard: false,
        })
        .await;
    assert!(rejected.is_err());
    assert!(
        !cancelled_call.is_finished(),
        "declining data discard must not cancel the active generation"
    );
    let updated = gateway
        .admin()
        .confirm_vendor_plugin(ConfirmPluginUpdate {
            preview_id: preview.id,
            allow_data_discard: true,
        })
        .await?;
    assert_eq!(updated.version, "3.0.0");

    let cancelled = cancelled_call.await?;
    assert_ne!(cancelled.0, StatusCode::OK);
    late_request.reply(UpstreamReply::model("must-not-be-published"));

    unrelated_request.reply(UpstreamReply::model("other-vendor-completed"));
    assert_success_with(&unrelated_call.await?, "other-vendor-completed");

    let after_reset = tokio::spawn(invoke(router, token, lifecycle.route_id.clone()));
    let reset_request = lifecycle_upstream.next().await;
    assert_eq!(reset_request.header("x-fixture-version"), Some("3.0.0"));
    assert_eq!(reset_request.header("x-state-before"), Some("0"));
    assert_eq!(
        reset_request.header("authorization"),
        Some("Bearer retained-secret")
    );
    reset_request.reply(UpstreamReply::model("new-generation-after-reset"));
    assert_success_with(&after_reset.await?, "new-generation-after-reset");

    let retained = gateway.admin().get_provider(&lifecycle.provider_id).await?;
    assert_eq!(retained.id, lifecycle.provider_id);
    let other_summary = gateway
        .admin()
        .list_vendor_plugins()
        .await?
        .into_iter()
        .find(|plugin| plugin.vendor_id == OTHER_VENDOR)
        .expect("other vendor remains installed");
    assert_eq!(other_summary.version, "1.0.0");
    Ok(())
}

#[tokio::test]
async fn uninstall_cancels_only_its_vendor_preserves_data_and_invalidates_old_previews()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "lifecycle-v2.wasm", false).await?;
    install(&gateway, "lifecycle-other-v1.wasm", false).await?;
    let mut lifecycle_upstream = TestUpstream::start().await;
    let mut other_upstream = TestUpstream::start().await;
    let lifecycle = connection(
        &gateway,
        LIFECYCLE_VENDOR,
        "uninstall account",
        "lifecycle-uninstall",
        &lifecycle_upstream.base_url,
        "retained-secret",
        options(&[]),
    )
    .await?;
    let other = connection(
        &gateway,
        OTHER_VENDOR,
        "unrelated uninstall account",
        "lifecycle-uninstall-unrelated",
        &other_upstream.base_url,
        "other-secret",
        options(&[]),
    )
    .await?;
    let token = api_key(&gateway, &[&lifecycle.route_id, &other.route_id]).await?;
    let router = create_router(gateway.clone());

    let seeded = tokio::spawn(invoke(
        router.clone(),
        token.clone(),
        lifecycle.route_id.clone(),
    ));
    let seed_request = lifecycle_upstream.next().await;
    assert_eq!(seed_request.header("x-state-before"), Some("0"));
    seed_request.reply(UpstreamReply::model("state-before-uninstall"));
    assert_success_with(&seeded.await?, "state-before-uninstall");

    let stale_preview = gateway
        .admin()
        .preview_vendor_plugin(fixture("lifecycle-v1.wasm"))
        .await?;
    let unrelated_preview = gateway
        .admin()
        .preview_vendor_plugin(fixture("lifecycle-other-v1.wasm"))
        .await?;
    let cancelled_call = tokio::spawn(invoke(
        router.clone(),
        token.clone(),
        lifecycle.route_id.clone(),
    ));
    let late_request = lifecycle_upstream.next().await;
    let unrelated_call = tokio::spawn(invoke(
        router.clone(),
        token.clone(),
        other.route_id.clone(),
    ));
    let unrelated_request = other_upstream.next().await;

    gateway
        .admin()
        .uninstall_vendor_plugin(LIFECYCLE_VENDOR)
        .await?;
    assert_ne!(cancelled_call.await?.0, StatusCode::OK);
    unrelated_request.reply(UpstreamReply::model("other-vendor-completed"));
    assert_success_with(&unrelated_call.await?, "other-vendor-completed");
    late_request.reply(UpstreamReply::model("must-not-be-published"));
    gateway
        .admin()
        .confirm_vendor_plugin(ConfirmPluginUpdate {
            preview_id: unrelated_preview.id,
            allow_data_discard: false,
        })
        .await?;

    let installed = gateway.admin().list_vendor_plugins().await?;
    assert!(
        installed
            .iter()
            .all(|plugin| plugin.vendor_id != LIFECYCLE_VENDOR)
    );
    assert!(
        installed
            .iter()
            .any(|plugin| plugin.vendor_id == OTHER_VENDOR)
    );
    assert_eq!(
        gateway
            .admin()
            .get_provider(&lifecycle.provider_id)
            .await?
            .id,
        lifecycle.provider_id
    );
    let retained_route = gateway.admin().get_model("lifecycle-uninstall").await?;
    assert_eq!(retained_route.targets.len(), 1);
    assert_eq!(retained_route.targets[0].id, lifecycle.target_id);

    let unavailable = invoke(router, token, lifecycle.route_id.clone()).await;
    assert_ne!(unavailable.0, StatusCode::OK);
    lifecycle_upstream.assert_no_request();
    assert!(
        gateway
            .admin()
            .confirm_vendor_plugin(ConfirmPluginUpdate {
                preview_id: stale_preview.id,
                allow_data_discard: true,
            })
            .await
            .is_err(),
        "a preview from the removed installation must never become current again"
    );

    let reinstall = gateway
        .admin()
        .preview_vendor_plugin(fixture("lifecycle-v2.wasm"))
        .await?;
    assert_eq!(reinstall.previous_version, None);
    assert!(reinstall.inherits_credentials);
    assert!(reinstall.cancels_active_operations);
    let retained_data = reinstall
        .discarded_data
        .iter()
        .find(|discard| discard.provider.id == lifecycle.provider_id)
        .expect("retained connection data requires a conservative compatibility decision");
    assert!(retained_data.kinds.iter().any(|kind| kind == "credentials"));
    assert!(
        retained_data
            .kinds
            .iter()
            .any(|kind| kind == "private_state")
    );
    assert!(
        gateway
            .admin()
            .confirm_vendor_plugin(ConfirmPluginUpdate {
                preview_id: reinstall.id,
                allow_data_discard: false,
            })
            .await
            .is_err(),
        "reinstall must not silently reuse data after its compatibility baseline was removed"
    );
    Ok(())
}

#[tokio::test]
async fn unavailable_legacy_builtin_plugin_can_be_uninstalled_and_stays_removed_after_restart()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let config = GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..GatewayConfig::default()
    };
    let gateway = Gateway::new(config.clone()).await?;
    install(&gateway, "lifecycle-v1.wasm", false).await?;
    drop(gateway);

    let mut connection = sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .filename(DataPaths::new(directory.path()).database()),
    )
    .await?;
    sqlx::query("UPDATE vendor_plugins SET source='builtin' WHERE vendor_id=$1")
        .bind(LIFECYCLE_VENDOR)
        .execute(&mut connection)
        .await?;
    drop(connection);
    for artifact in std::fs::read_dir(directory.path().join("plugins/artifacts"))? {
        std::fs::remove_file(artifact?.path())?;
    }

    let gateway = Gateway::new(config.clone()).await?;
    let unavailable = gateway
        .admin()
        .list_vendor_plugins()
        .await?
        .into_iter()
        .find(|plugin| plugin.vendor_id == LIFECYCLE_VENDOR)
        .expect("legacy builtin installation record");
    assert_eq!(unavailable.source, PluginSource::Builtin);
    assert_eq!(unavailable.status, "unavailable");
    let base_error = gateway.admin().uninstall_vendor_plugin("base").await;
    assert!(base_error.is_err());

    gateway
        .admin()
        .uninstall_vendor_plugin(LIFECYCLE_VENDOR)
        .await?;
    drop(gateway);
    let restarted = Gateway::new(config).await?;
    assert!(
        restarted
            .admin()
            .list_vendor_plugins()
            .await?
            .iter()
            .all(|plugin| plugin.vendor_id != LIFECYCLE_VENDOR)
    );
    assert!(
        restarted
            .admin()
            .list_vendor_plugins()
            .await?
            .iter()
            .any(|plugin| plugin.vendor_id == "base")
    );
    Ok(())
}

#[tokio::test]
async fn local_builtin_replacement_survives_restart_until_explicit_restore() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let config = GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..GatewayConfig::default()
    };
    let gateway = Gateway::new(config.clone()).await?;
    let preview = gateway
        .admin()
        .preview_vendor_plugin(fixture("lifecycle-base-local.wasm"))
        .await?;
    assert_eq!(preview.vendor_id, "base");
    assert_eq!(preview.author.as_deref(), Some("Stravia Builtin Team"));
    assert_eq!(preview.target_source, PluginSource::Local);
    assert!(preview.origin.is_none());
    assert!(preview.previous_origin.is_none());
    let local = gateway
        .admin()
        .confirm_vendor_plugin(ConfirmPluginUpdate {
            preview_id: preview.id,
            allow_data_discard: false,
        })
        .await?;
    assert_eq!(local.source, PluginSource::Local);
    assert_eq!(local.version, "999.0.0");
    let artifacts = directory.path().join("plugins/artifacts");
    let local_files = std::fs::read_dir(&artifacts)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<std::collections::BTreeSet<_>, _>>()?;
    drop(gateway);

    let gateway = Gateway::new(config.clone()).await?;
    let still_local = gateway
        .admin()
        .list_vendor_plugins()
        .await?
        .into_iter()
        .find(|plugin| plugin.vendor_id == "base")
        .expect("base plugin");
    assert_eq!(still_local.source, PluginSource::Local);
    assert_eq!(still_local.version, "999.0.0");

    let restore = gateway
        .admin()
        .preview_builtin_vendor_plugin("base")
        .await?;
    assert_eq!(restore.target_source, PluginSource::Builtin);
    assert!(restore.is_downgrade);
    let restored = gateway
        .admin()
        .confirm_vendor_plugin(ConfirmPluginUpdate {
            preview_id: restore.id,
            allow_data_discard: false,
        })
        .await?;
    assert_eq!(restored.source, PluginSource::Builtin);
    assert_ne!(restored.version, "999.0.0");
    assert_eq!(
        std::fs::read_dir(&artifacts)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<Result<std::collections::BTreeSet<_>, _>>()?,
        local_files,
        "restoring the embedded base must not write a Wasm artifact"
    );
    drop(gateway);
    let gateway = Gateway::new(config).await?;
    let base = gateway
        .admin()
        .list_vendor_plugins()
        .await?
        .into_iter()
        .find(|plugin| plugin.vendor_id == "base")
        .expect("restored base plugin");
    assert_eq!(base.source, PluginSource::Builtin);
    assert_eq!(base.status, "ready");
    assert_eq!(base.version, restored.version);
    Ok(())
}

#[tokio::test]
async fn installed_generation_and_private_state_survive_gateway_restart() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let config = GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..GatewayConfig::default()
    };
    let gateway = Gateway::new(config.clone()).await?;
    let installed = install(&gateway, "lifecycle-v1.wasm", false).await?;
    assert!(installed.origin.is_none());
    assert!(!installed.digest.is_empty());
    assert!(installed.installed_at > 0);
    let mut upstream = TestUpstream::start().await;
    let target = connection(
        &gateway,
        LIFECYCLE_VENDOR,
        "persistent account",
        "lifecycle-persistent",
        &upstream.base_url,
        "persistent-secret",
        options(&[]),
    )
    .await?;
    let token = api_key(&gateway, &[&target.route_id]).await?;
    let router = create_router(gateway.clone());
    let first = tokio::spawn(invoke(
        router.clone(),
        token.clone(),
        target.route_id.clone(),
    ));
    let request = upstream.next().await;
    assert_eq!(request.header("x-state-before"), Some("0"));
    request.reply(UpstreamReply::model("before-restart"));
    assert_success_with(&first.await?, "before-restart");
    drop(router);
    drop(gateway);

    let gateway = Gateway::new(config).await?;
    let persisted = gateway
        .admin()
        .list_vendor_plugins()
        .await?
        .into_iter()
        .find(|plugin| plugin.vendor_id == LIFECYCLE_VENDOR)
        .expect("persisted lifecycle plugin");
    assert_eq!(persisted.version, "1.0.0");
    assert_eq!(persisted.source, PluginSource::Local);
    assert!(persisted.origin.is_none());
    assert_eq!(persisted.digest, installed.digest);
    assert_eq!(persisted.installed_at, installed.installed_at);
    let second = tokio::spawn(invoke(create_router(gateway), token, target.route_id));
    let request = upstream.next().await;
    assert_eq!(request.header("x-state-before"), Some("1"));
    assert_eq!(
        request.header("authorization"),
        Some("Bearer persistent-secret")
    );
    request.reply(UpstreamReply::model("after-restart"));
    assert_success_with(&second.await?, "after-restart");
    Ok(())
}

#[tokio::test]
async fn one_operation_can_overlap_http_calls_without_implicitly_forwarding_credentials()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "lifecycle-v1.wasm", false).await?;
    let mut primary = TestUpstream::start().await;
    let mut auxiliary = TestUpstream::start().await;
    let target = connection(
        &gateway,
        LIFECYCLE_VENDOR,
        "Parallel auxiliary connection",
        "parallel-auxiliary-route",
        &primary.base_url,
        "primary-only-secret",
        options(&[("mode", "parallel"), ("auxUrl", &auxiliary.base_url)]),
    )
    .await?;
    let token = api_key(&gateway, &[&target.route_id]).await?;
    let mut call = tokio::spawn(invoke(create_router(gateway), token, target.route_id));
    let primary_request = primary.next_for(&mut call).await;
    let auxiliary_request = auxiliary.next_for(&mut call).await;
    assert_eq!(
        primary_request.header("authorization"),
        Some("Bearer primary-only-secret")
    );
    assert_eq!(auxiliary_request.header("authorization"), None);
    // 两个上游都已收到请求后才释放任一响应；串行的 HTTP start 实现无法越过此屏障。
    auxiliary_request.reply(UpstreamReply::model("auxiliary-complete"));
    primary_request.reply(UpstreamReply::model("parallel-complete"));
    assert_success_with(&call.await?, "parallel-complete");
    Ok(())
}

#[tokio::test]
async fn protocol_selection_cannot_perform_network_state_or_event_side_effects()
-> anyhow::Result<()> {
    for mode in ["selection-http", "selection-state", "selection-event"] {
        assert_wasm_fault_is_scoped(mode, None).await?;
    }
    Ok(())
}

#[tokio::test]
async fn an_http_origin_does_not_authorize_websocket_on_the_same_host_and_port()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "lifecycle-v1.wasm", false).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let base_url = format!("http://{address}");
    let websocket_url = format!("ws://{address}/ws");
    let target = connection(
        &gateway,
        LIFECYCLE_VENDOR,
        "HTTP-only connection",
        "http-does-not-grant-websocket",
        &base_url,
        "isolated-http-secret",
        options(&[("mode", "websocket"), ("targetUrl", &websocket_url)]),
    )
    .await?;
    let token = api_key(&gateway, &[&target.route_id]).await?;
    let call = invoke(create_router(gateway), token, target.route_id);
    let response = tokio::select! {
        connection = listener.accept() => panic!("WebSocket reached an HTTP-only origin: {connection:?}"),
        response = call => response,
    };
    assert_eq!(response.0, StatusCode::BAD_GATEWAY, "{}", response.1);
    assert_eq!(response.1.get("usage"), None);
    Ok(())
}

/// fuel 预算已移除；死循环 guest 现在由 deadline/取消机制终止，故障仍
/// 限定在该调用内且插件可继续服务。
#[tokio::test]
async fn spinning_guest_is_preempted_by_deadline_and_the_plugin_recovers() -> anyhow::Result<()> {
    let context = stravia_core::proxy::context::RequestContext::new(
        stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24,
        std::time::Duration::from_secs(300),
    );
    assert_wasm_fault_is_scoped("fuel", Some(context)).await
}

/// 沙箱的字节/内存预算已移除；这些模式原先会触顶失败，现在应与
/// 普通调用一样完成到上游。emit 过 delta 的模式下客户端内容由 delta
/// 组成（返回值只作终态），因此用 delta 载荷断言；其余模式断言上游文本。
async fn assert_wasm_operation_completes(mode: &str, expected: &str) -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "lifecycle-v1.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let target = connection(
        &gateway,
        LIFECYCLE_VENDOR,
        &format!("{mode} account"),
        &format!("lifecycle-{mode}"),
        &upstream.base_url,
        "fixture-secret",
        options(&[("mode", mode)]),
    )
    .await?;
    let token = api_key(&gateway, &[&target.route_id]).await?;
    let router = create_router(gateway.clone());

    let call = tokio::spawn(invoke_large(router, token, target.route_id));
    let request = upstream.next().await;
    assert_eq!(
        request.header("authorization"),
        Some("Bearer fixture-secret")
    );
    request.reply(UpstreamReply::model("upstream-completed"));
    assert_success_with(&call.await?, expected);
    upstream.assert_no_request();
    Ok(())
}

#[tokio::test]
async fn exceeding_the_wasm_memory_budget_ends_only_that_call_and_the_plugin_recovers()
-> anyhow::Result<()> {
    assert_wasm_operation_completes("memory", "upstream-completed").await
}

#[tokio::test]
async fn an_oversized_vendor_event_ends_only_that_call_and_the_plugin_recovers()
-> anyhow::Result<()> {
    assert_wasm_operation_completes("oversized-event", &"e".repeat(1024)).await
}

#[tokio::test]
async fn cumulative_vendor_output_ends_only_that_call_and_the_plugin_recovers() -> anyhow::Result<()>
{
    assert_wasm_operation_completes("oversized-output", &"e".repeat(1024)).await
}

#[tokio::test]
async fn a_truncated_local_upstream_response_fails_without_usage_and_recovers() -> anyhow::Result<()>
{
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "lifecycle-v1.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let target = connection(
        &gateway,
        LIFECYCLE_VENDOR,
        "truncated upstream account",
        "lifecycle-truncated-upstream",
        &upstream.base_url,
        "truncated-secret",
        options(&[]),
    )
    .await?;
    let healthy = connection(
        &gateway,
        LIFECYCLE_VENDOR,
        "healthy truncation peer",
        "lifecycle-truncation-peer",
        &upstream.base_url,
        "peer-secret",
        options(&[]),
    )
    .await?;
    let token = api_key(&gateway, &[&target.route_id, &healthy.route_id]).await?;
    let router = create_router(gateway.clone());

    let mut truncated_call = tokio::spawn(invoke(
        router.clone(),
        token.clone(),
        target.route_id.clone(),
    ));
    let failed = loop {
        tokio::select! {
            response = &mut truncated_call => break response?,
            request = upstream.next() => {
                assert_eq!(request.header("x-state-before"), Some("0"));
                assert_eq!(request.header("authorization"), Some("Bearer truncated-secret"));
                request.reply(UpstreamReply::truncated());
            }
        }
    };
    assert_eq!(
        failed.0,
        StatusCode::BAD_GATEWAY,
        "unexpected truncated response result: {}",
        failed.1
    );
    assert_eq!(
        failed.1.get("usage"),
        None,
        "truncated response must not report known usage: {}",
        failed.1
    );
    upstream.assert_no_request();

    let mut peer_call = tokio::spawn(invoke(router.clone(), token.clone(), healthy.route_id));
    let peer_request = upstream.next_for(&mut peer_call).await;
    assert_eq!(peer_request.header("x-state-before"), Some("0"));
    assert_eq!(
        peer_request.header("authorization"),
        Some("Bearer peer-secret")
    );
    peer_request.reply(UpstreamReply::model("peer-after-truncation"));
    assert_success_with(&peer_call.await?, "peer-after-truncation");

    let mut recovered_call = tokio::spawn(invoke(router, token, target.route_id));
    let recovered_request = upstream.next_for(&mut recovered_call).await;
    assert_eq!(recovered_request.header("x-state-before"), Some("0"));
    assert_eq!(
        recovered_request.header("authorization"),
        Some("Bearer truncated-secret")
    );
    recovered_request.reply(UpstreamReply::model("same-connection-after-truncation"));
    assert_success_with(&recovered_call.await?, "same-connection-after-truncation");

    let summary = gateway
        .admin()
        .list_vendor_plugins()
        .await?
        .into_iter()
        .find(|plugin| plugin.vendor_id == LIFECYCLE_VENDOR)
        .expect("lifecycle plugin remains installed");
    assert_eq!(summary.version, "1.0.0");
    assert_eq!(summary.status, "ready");
    Ok(())
}

#[tokio::test]
async fn a_guest_trap_fails_the_request_without_poisoning_the_installed_plugin()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "lifecycle-v1.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let trapped = connection(
        &gateway,
        LIFECYCLE_VENDOR,
        "trapping account",
        "lifecycle-trap",
        &upstream.base_url,
        "trap-secret",
        options(&[("mode", "trap")]),
    )
    .await?;
    let healthy = connection(
        &gateway,
        LIFECYCLE_VENDOR,
        "healthy account",
        "lifecycle-after-trap",
        &upstream.base_url,
        "healthy-secret",
        options(&[]),
    )
    .await?;
    let token = api_key(&gateway, &[&trapped.route_id, &healthy.route_id]).await?;
    let router = create_router(gateway.clone());

    let failed = invoke(router.clone(), token.clone(), trapped.route_id).await;
    assert_ne!(failed.0, StatusCode::OK);
    upstream.assert_no_request();

    let healthy_call = tokio::spawn(invoke(router, token, healthy.route_id));
    let request = upstream.next().await;
    assert_eq!(
        request.header("authorization"),
        Some("Bearer healthy-secret")
    );
    request.reply(UpstreamReply::model("healthy-after-trap"));
    assert_success_with(&healthy_call.await?, "healthy-after-trap");
    let summary = gateway
        .admin()
        .list_vendor_plugins()
        .await?
        .into_iter()
        .find(|plugin| plugin.vendor_id == LIFECYCLE_VENDOR)
        .expect("lifecycle plugin remains installed");
    assert_eq!(summary.status, "ready");
    Ok(())
}
