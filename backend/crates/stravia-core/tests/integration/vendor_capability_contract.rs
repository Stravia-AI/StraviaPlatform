use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes, to_bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use base64::Engine as _;
use futures::StreamExt as _;
use rmcp::model::{CallToolRequestParams, InitializeRequestParams, ProtocolVersion};
use rmcp::service::RunningService;
use rmcp::transport::{
    StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
};
use rmcp::{ClientLifecycleMode, ClientServiceExt, RoleClient};
use serde_json::{Value, json};
use stravia_core::Gateway;
use stravia_core::config::GatewayConfig;
use stravia_core::data_paths::DataPaths;
use stravia_core::db::models::{
    CreateApiKey, CreateProvider, CreateProviderRecord, CreateRoute, CreateTarget,
    ProviderCredentialInput, ProviderSourceInput, UpsertOAuthCredential,
};
use stravia_core::media_generation::{ImageGenerationConfig, MediaGenerationConfig};
use stravia_core::plugin::{ConfirmPluginUpdate, PluginSource};
use stravia_core::provider_models::CreateManualProviderModel;

use stravia_runtime_contract::artifact::ArtifactId;
use stravia_runtime_contract::protocol::ir::AiResponse;
use stravia_runtime_contract::{CancellationToken, Principal};
use stravia_vendor_sdk::Capability;
use stravia_web_search::{
    SearchTurnId, WebSearchBackendDraft, WebSearchConfig, WebSearchEvent, WebSearchInput,
    WebSearchRunPolicy,
};
use tokio::sync::{Mutex, oneshot};
use tower::ServiceExt;

use crate::vendor_plugin_artifacts::install_distributed_vendor_plugin;

const SOURCE_URL: &str = "https://93.184.216.34/verified";
const PNG_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

type McpClient = RunningService<RoleClient, InitializeRequestParams>;

struct TestHarness {
    _data_dir: tempfile::TempDir,
    gateway: Gateway,
    key_id: String,
    token: String,
    endpoint: String,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for TestHarness {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl TestHarness {
    async fn new() -> anyhow::Result<Self> {
        Self::new_with_catalog(None).await
    }

    async fn new_with_catalog(catalog_base_url: Option<String>) -> anyhow::Result<Self> {
        let data_dir = tempfile::tempdir()?;
        let gateway = Gateway::new(GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            catalog_base_url,
            ..GatewayConfig::default()
        })
        .await?;
        let key = gateway
            .admin()
            .create_api_key(CreateApiKey {
                key: None,
                name: "Capability contract owner".into(),
                project_id: None,
                rpm_limit: None,
                expires_at: None,
                transparent_injection_enabled: false,
                spend_limit: None,
            })
            .await?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let app = stravia_core::proxy::server::create_router(gateway.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve capability contract gateway");
        });
        let endpoint = format!("http://{address}/mcp");
        gateway
            .admin()
            .set_setting(
                "artifact_settings",
                &json!({"client_base_url": endpoint.trim_end_matches("/mcp")}).to_string(),
            )
            .await?;
        Ok(Self {
            _data_dir: data_dir,
            gateway,
            key_id: key.id,
            token: key.token,
            endpoint,
            server,
        })
    }

    async fn create_key(&self, name: &str) -> anyhow::Result<(String, String)> {
        let key = self
            .gateway
            .admin()
            .create_api_key(CreateApiKey {
                key: None,
                name: name.into(),
                project_id: None,
                rpm_limit: None,
                expires_at: None,
                transparent_injection_enabled: false,
                spend_limit: None,
            })
            .await?;
        Ok((key.id, key.token))
    }

    async fn connect(&self) -> McpClient {
        connect_mcp(&self.endpoint, &self.token).await
    }
}

/// Provider scopes arrive through the base plugin's `sync-catalog` export and
/// land in the on-disk cache; tests seed the bootstrap revision directly so
/// scope reads stay offline.
fn seed_provider_scope(
    data_dir: &std::path::Path,
    provider_id: &str,
    body: &[u8],
) -> anyhow::Result<()> {
    let path = stravia_core::data_paths::DataPaths::new(data_dir)
        .catalog_root()
        .join("catalog/scopes/bootstrap")
        .join(format!("{provider_id}.json"));
    std::fs::create_dir_all(path.parent().expect("scope path has a parent"))?;
    std::fs::write(path, body)?;
    Ok(())
}

struct LocalUpstream {
    url: String,
    state: Arc<UpstreamState>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for LocalUpstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Clone, Debug)]
struct CapturedRequest {
    path: String,
    body: Value,
    headers: HeaderMap,
    state_before: Option<String>,
}

struct UpstreamState {
    replies: Mutex<HashMap<String, VecDeque<UpstreamReply>>>,
    requests: Mutex<Vec<CapturedRequest>>,
}

enum UpstreamReply {
    Json(StatusCode, Value),
    Bytes(StatusCode, String, Vec<u8>),
    ResponsesStream(Value),
    Barrier {
        entered: oneshot::Sender<()>,
        release: oneshot::Receiver<()>,
        responded: oneshot::Sender<()>,
        status: StatusCode,
        body: Value,
        retry_after_seconds: Option<u64>,
    },
}

impl LocalUpstream {
    async fn start() -> anyhow::Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let state = Arc::new(UpstreamState {
            replies: Mutex::new(HashMap::new()),
            requests: Mutex::new(Vec::new()),
        });
        let app = Router::new()
            .route("/{*path}", post(upstream_handler).get(upstream_handler))
            .with_state(Arc::clone(&state));
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve controlled capability upstream");
        });
        Ok(Self {
            url: format!("http://{address}"),
            state,
            task,
        })
    }

    async fn push_json(&self, path: &str, status: StatusCode, body: Value) {
        self.state
            .replies
            .lock()
            .await
            .entry(path.into())
            .or_default()
            .push_back(UpstreamReply::Json(status, body));
    }

    async fn push_bytes(&self, path: &str, status: StatusCode, content_type: &str, body: Vec<u8>) {
        self.state
            .replies
            .lock()
            .await
            .entry(path.into())
            .or_default()
            .push_back(UpstreamReply::Bytes(status, content_type.into(), body));
    }

    async fn push_responses_stream(&self, body: Value) {
        self.state
            .replies
            .lock()
            .await
            .entry("/responses".into())
            .or_default()
            .push_back(UpstreamReply::ResponsesStream(body));
    }

    async fn push_barrier(
        &self,
        path: &str,
        status: StatusCode,
        body: Value,
    ) -> (
        oneshot::Receiver<()>,
        oneshot::Sender<()>,
        oneshot::Receiver<()>,
    ) {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let (responded_tx, responded_rx) = oneshot::channel();
        self.state
            .replies
            .lock()
            .await
            .entry(path.into())
            .or_default()
            .push_back(UpstreamReply::Barrier {
                entered: entered_tx,
                release: release_rx,
                responded: responded_tx,
                status,
                body,
                retry_after_seconds: None,
            });
        (entered_rx, release_tx, responded_rx)
    }

    async fn push_retry_barrier(
        &self,
        path: &str,
        body: Value,
        retry_after_seconds: u64,
    ) -> (
        oneshot::Receiver<()>,
        oneshot::Sender<()>,
        oneshot::Receiver<()>,
    ) {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let (responded_tx, responded_rx) = oneshot::channel();
        self.state
            .replies
            .lock()
            .await
            .entry(path.into())
            .or_default()
            .push_back(UpstreamReply::Barrier {
                entered: entered_tx,
                release: release_rx,
                responded: responded_tx,
                status: StatusCode::TOO_MANY_REQUESTS,
                body,
                retry_after_seconds: Some(retry_after_seconds),
            });
        (entered_rx, release_tx, responded_rx)
    }

    async fn requests(&self) -> Vec<CapturedRequest> {
        self.state.requests.lock().await.clone()
    }

    async fn call_count(&self, path: &str) -> usize {
        self.state
            .requests
            .lock()
            .await
            .iter()
            .filter(|request| request.path == path)
            .count()
    }
}

async fn upstream_handler(
    State(state): State<Arc<UpstreamState>>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri.path().to_owned();
    let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let streaming = body.get("stream").and_then(Value::as_bool) == Some(true);
    let state_before = headers
        .get("x-state-before")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    state.requests.lock().await.push(CapturedRequest {
        path: path.clone(),
        body,
        headers,
        state_before,
    });
    let reply = state
        .replies
        .lock()
        .await
        .get_mut(&path)
        .and_then(VecDeque::pop_front);
    match reply {
        Some(UpstreamReply::Json(status, body)) => (status, Json(body)).into_response(),
        Some(UpstreamReply::Bytes(status, content_type, body)) => (
            status,
            [(axum::http::header::CONTENT_TYPE, content_type)],
            body,
        )
            .into_response(),
        Some(UpstreamReply::ResponsesStream(body)) => {
            if !streaming {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"detail":"stream must be set to true"})),
                )
                    .into_response();
            }
            let mut created = body.clone();
            created["status"] = "in_progress".into();
            created["output"] = json!([]);
            created["usage"] = Value::Null;
            let mut frames = vec![json!({
                "type":"response.created","sequence_number":0,"response":created
            })];
            let mut emit = |mut event: Value| {
                event["sequence_number"] = frames.len().into();
                frames.push(event);
            };
            for (output_index, item) in body["output"].as_array().unwrap().iter().enumerate() {
                let mut added = item.clone();
                added["status"] = "in_progress".into();
                if item["type"] == "message" {
                    added["content"] = json!([]);
                }
                emit(
                    json!({"type":"response.output_item.added","output_index":output_index,"item":added}),
                );
                if item["type"] == "message" {
                    for (content_index, part) in
                        item["content"].as_array().unwrap().iter().enumerate()
                    {
                        let mut added = part.clone();
                        added["text"] = "".into();
                        emit(
                            json!({"type":"response.content_part.added","output_index":output_index,
                            "content_index":content_index,"item_id":item["id"],"part":added}),
                        );
                        emit(
                            json!({"type":"response.output_text.delta","output_index":output_index,
                            "content_index":content_index,"item_id":item["id"],"delta":part["text"]}),
                        );
                        emit(
                            json!({"type":"response.output_text.done","output_index":output_index,
                            "content_index":content_index,"item_id":item["id"],"text":part["text"]}),
                        );
                        emit(
                            json!({"type":"response.content_part.done","output_index":output_index,
                            "content_index":content_index,"item_id":item["id"],"part":part}),
                        );
                    }
                }
                emit(
                    json!({"type":"response.output_item.done","output_index":output_index,"item":item}),
                );
            }
            emit(json!({"type":"response.completed","response":body}));
            let stream = frames
                .into_iter()
                .map(|event| {
                    format!(
                        "event: {}\ndata: {event}\n\n",
                        event["type"].as_str().unwrap()
                    )
                })
                .collect::<String>();
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                stream,
            )
                .into_response()
        }
        Some(UpstreamReply::Barrier {
            entered,
            release,
            responded,
            status,
            body,
            retry_after_seconds,
        }) => {
            let _ = entered.send(());
            let _ = release.await;
            let _ = responded.send(());
            let mut response = (status, Json(body)).into_response();
            if let Some(seconds) = retry_after_seconds {
                response.headers_mut().insert(
                    axum::http::header::RETRY_AFTER,
                    seconds.to_string().parse().expect("valid Retry-After"),
                );
            }
            response
        }
        None => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error":{"message":format!("no queued reply for {path}")}})),
        )
            .into_response(),
    }
}

async fn connect_mcp(endpoint: &str, token: &str) -> McpClient {
    let config = StreamableHttpClientTransportConfig::with_uri(endpoint.to_owned())
        .auth_header(token.to_owned());
    let transport = StreamableHttpClientTransport::with_client(reqwest::Client::new(), config);
    InitializeRequestParams::default()
        .serve_with_lifecycle(
            transport,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .expect("connect official MCP client")
}

fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join("target/vendor-test-fixtures")
        .join(name)
}

async fn fixture_bytes(name: &str) -> Vec<u8> {
    let path = fixture_path(name);
    tokio::fs::read(&path).await.unwrap_or_else(|error| {
        panic!(
            "missing real Wasm fixture {} ({error}); run task build:vendor-fixtures",
            path.display()
        )
    })
}

async fn install_fixture(
    gateway: &Gateway,
    name: &str,
    allow_data_discard: bool,
) -> anyhow::Result<stravia_core::plugin::PluginSummary> {
    let preview = gateway
        .admin()
        .preview_vendor_plugin(fixture_bytes(name).await)
        .await?;
    gateway
        .admin()
        .confirm_vendor_plugin(ConfirmPluginUpdate {
            preview_id: preview.id,
            allow_data_discard,
        })
        .await
}

async fn preview_fixture(
    gateway: &Gateway,
    name: &str,
) -> anyhow::Result<stravia_core::plugin::PluginPreview> {
    gateway
        .admin()
        .preview_vendor_plugin(fixture_bytes(name).await)
        .await
}

async fn create_provider(
    gateway: &Gateway,
    name: &str,
    vendor: &str,
    base_url: &str,
    protocol: &str,
) -> anyhow::Result<stravia_core::db::models::Provider> {
    gateway
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: name.into(),
            vendor: Some(vendor.into()),
            protocol: protocol.into(),
            base_url: base_url.into(),
            preset_key: None,
            channel: Some("default".into()),
            models_source: None,
            static_models: None,
            api_key: "fixture-secret-not-production".into(),
            adapter_credentials: r#"{"apiKey":"fixture-secret-not-production"}"#.into(),
            vendor_options: "{}".into(),
            auth_mode: "apikey".into(),
            proxy_mode: "none".to_string(),
        })
        .await
}

async fn create_route(
    gateway: &Gateway,
    route_id: &str,
    targets: Vec<(&stravia_core::db::models::Provider, &str, i32)>,
    target_retry_budget: i32,
    output_modality: stravia_core::db::models::RoutePurpose,
) -> anyhow::Result<stravia_core::db::models::RouteConfig> {
    for (provider, model, _) in &targets {
        if gateway
            .storage
            .provider_models()
            .find(&provider.id, model)
            .await?
            .is_none()
        {
            gateway
                .admin()
                .create_manual_provider_model(
                    &provider.id,
                    model,
                    CreateManualProviderModel {
                        metadata: json!({
                            "id": model,
                            "name": model,
                            "attachment": true,
                            "tool_call": true,
                            "capabilities": ["infer", "search", "media_image"],
                            "modalities": {"input":["text","image"],"output":["text","image"]}
                        }),
                        template_id: None,
                    },
                )
                .await?;
        }
    }
    gateway
        .admin()
        .create_model(CreateRoute {
            purpose: output_modality,
            model_id: route_id.into(),
            display_name: Some(route_id.into()),
            balance: Some("latency_preference".into()),
            targets: targets
                .into_iter()
                .map(|(provider, model, priority)| CreateTarget {
                    provider_id: provider.id.clone(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: model.to_owned(),
                    enabled: true,
                    priority: Some(priority),
                    first_token_timeout_ms: None,
                    target_retry_budget: Some(target_retry_budget),
                    target_cooldown_ms: Some(0),
                    max_queue_wait_ms: None,
                    config_mode: None,
                    thinking_level_map: Vec::new(),
                })
                .collect(),
            default_thinking_level: None,
            billing: None,
        })
        .await
}

async fn configure_external_search(gateway: &Gateway, route_id: &str) -> anyhow::Result<()> {
    let current = gateway.admin().get_web_search_config().await?;
    gateway
        .admin()
        .update_web_search_config(WebSearchConfig {
            revision: current.revision,
            enabled: true,
            backend: Some(WebSearchBackendDraft::External {
                route_id: Some(route_id.into()),
            }),
            updated_at: current.updated_at.clone(),
        })
        .await?;
    Ok(())
}

async fn configure_image_generation(gateway: &Gateway, route_id: &str) -> anyhow::Result<()> {
    let view = gateway
        .admin()
        .update_media_generation_config(MediaGenerationConfig {
            image: ImageGenerationConfig { enabled: true },
            speech: Default::default(),
        })
        .await?;
    anyhow::ensure!(view.validation.image.valid, "image Route must be valid");
    anyhow::ensure!(
        gateway
            .admin()
            .list_eligible_media_generation_routes(
                stravia_core::media_generation::MediaGenerationKind::Image
            )
            .await?
            .iter()
            .any(|candidate| candidate.id == route_id),
        "selected image Route must be eligible"
    );
    Ok(())
}

async fn terminal_search(
    gateway: &Gateway,
    principal: Principal,
    query: &str,
    previous_turn_id: Option<SearchTurnId>,
    cancellation: CancellationToken,
) -> WebSearchEvent {
    // Keep absolute deadlines on the Tokio clock used by the cooldown test.
    // After virtual advancement, a wall-clock deadline is already behind Tokio's
    // timer clock and Deadline::wait can repeatedly wake without yielding.
    terminal_search_with_deadline(
        gateway,
        principal,
        query,
        previous_turn_id,
        cancellation,
        (tokio::time::Instant::now() + Duration::from_secs(30)).into_std(),
    )
    .await
}

async fn terminal_search_with_deadline(
    gateway: &Gateway,
    principal: Principal,
    query: &str,
    previous_turn_id: Option<SearchTurnId>,
    cancellation: CancellationToken,
    deadline: Instant,
) -> WebSearchEvent {
    let runner = gateway
        .web_search_runner()
        .await
        .expect("Web Search Runner");
    let mut events = runner.run(WebSearchInput {
        principal,
        query: query.into(),
        previous_turn_id,
        policy: Some(WebSearchRunPolicy::default()),
        cancellation,
        deadline,
    });
    while let Some(event) = events.next().await {
        if event.is_terminal() {
            return event;
        }
    }
    panic!("Web Search stream ended without a terminal event")
}

fn completed_search(event: WebSearchEvent) -> stravia_web_search::WebSearchResult {
    match event {
        WebSearchEvent::Completed(result) => result,
        other => panic!("expected completed Search, got {other:?}"),
    }
}

fn failed_search(event: WebSearchEvent) -> stravia_web_search::WebSearchError {
    match event {
        WebSearchEvent::Failed(error) => error,
        other => panic!("expected failed Search, got {other:?}"),
    }
}

fn search_response(answer: &str) -> Value {
    json!({
        "answer": answer,
        "sources": [{
            "id": "fixture-source",
            "url": SOURCE_URL,
            "title": "Verified source",
            "snippet": "Controlled test evidence",
            "published_at": null
        }],
        "limitations": [],
        "usage": null
    })
}

fn image_response() -> Value {
    json!({
        "artifacts": [{
            "media_type": "image/png",
            "bytes": PNG_BASE64,
            "upstream_ref": "controlled-upstream-image",
            "metadata": {"fixture": true}
        }],
        "revised_prompt": null,
        "usage": null
    })
}

fn infer_response(id: &str, text: &str) -> Value {
    let mut response = AiResponse::new(id, "fixture-model");
    response.push_output_text(text);
    serde_json::to_value(response).expect("serialize controlled inference response")
}

async fn mark_base_as_previous_builtin(directory: &Path) -> anyhow::Result<()> {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(DataPaths::new(directory).database()),
        )
        .await?;
    let updated =
        sqlx::query("UPDATE vendor_plugins SET source = 'builtin' WHERE vendor_id = 'base'")
            .execute(&pool)
            .await?;
    assert_eq!(updated.rows_affected(), 1);
    let digest: String =
        sqlx::query_scalar("SELECT digest FROM vendor_plugins WHERE vendor_id = 'base'")
            .fetch_one(&pool)
            .await?;
    assert!(
        DataPaths::new(directory)
            .plugins()
            .join("artifacts")
            .join(format!("{digest}.wasm"))
            .is_file(),
        "direct metadata fixture must retain its real content-addressed artifact"
    );
    pool.close().await;
    Ok(())
}

async fn call_generate(
    client: &McpClient,
    model: &str,
    mut input: Value,
) -> rmcp::model::CallToolResult {
    input["model"] = json!(model);
    client
        .call_tool(
            CallToolRequestParams::new("StraviaGenerate")
                .with_arguments(input.as_object().expect("generation input object").clone()),
        )
        .await
        .expect("StraviaGenerate tools/call")
}

#[tokio::test]
async fn model_search_targets_enforce_complete_report_contracts() -> anyhow::Result<()> {
    let harness = TestHarness::new().await?;
    install_fixture(&harness.gateway, "capability-pure-search.wasm", false).await?;
    let upstream = LocalUpstream::start().await?;
    let provider = create_provider(
        &harness.gateway,
        "Model research",
        "fixture.capability-search",
        &upstream.url,
        "fixture-search",
    )
    .await?;

    harness
        .gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "research-model",
            CreateManualProviderModel {
                metadata: json!({
                    "id": "research-model",
                    "name": "Search only",
                    "capabilities": ["search"],
                    "modalities": {"input": ["text"], "output": []}
                }),
                template_id: None,
            },
        )
        .await?;
    let inference = create_route(
        &harness.gateway,
        "search-only-inference",
        vec![(&provider, "research-model", 10)],
        0,
        stravia_core::db::models::RoutePurpose::Inference,
    )
    .await;
    assert!(
        inference.is_err(),
        "search-only metadata must not bind to inference"
    );
    let model_route = create_route(
        &harness.gateway,
        "model-search",
        vec![(&provider, "research-model", 10)],
        0,
        stravia_core::db::models::RoutePurpose::WebSearch,
    )
    .await?;
    configure_external_search(&harness.gateway, &model_route.model_id).await?;
    upstream
        .push_json(
            "/search",
            StatusCode::OK,
            search_response("Model-qualified answer [sc:fixture-source]"),
        )
        .await;
    let model_result = completed_search(
        terminal_search(
            &harness.gateway,
            Principal::new(harness.key_id.clone()),
            "model query",
            None,
            CancellationToken::new(),
        )
        .await,
    );
    assert!(
        model_result
            .report
            .answer
            .contains("Model-qualified answer")
    );
    assert_eq!(model_result.report.sources.len(), 1);
    let source_path = format!("{}/sources/1", model_result.turn_id.reference());
    assert_eq!(model_result.report.sources[0].path, source_path);
    assert!(
        model_result
            .report
            .answer
            .contains(&format!("[{source_path}]"))
    );

    harness
        .gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "image-metadata-only",
            CreateManualProviderModel {
                metadata: json!({
                    "id":"image-metadata-only",
                    "name":"Not a Search Model",
                    "modalities":{"input":["text"],"output":["text"]},
                    "capabilities":["infer", "media_image"]
                }),
                template_id: None,
            },
        )
        .await?;
    let ineligible_model_route = create_route(
        &harness.gateway,
        "ineligible-model-search",
        vec![(&provider, "image-metadata-only", 10)],
        0,
        stravia_core::db::models::RoutePurpose::Inference,
    )
    .await?;
    let current = harness.gateway.admin().get_web_search_config().await?;
    let rejected_binding = harness
        .gateway
        .admin()
        .update_web_search_config(WebSearchConfig {
            revision: current.revision,
            enabled: true,
            backend: Some(WebSearchBackendDraft::External {
                route_id: Some(ineligible_model_route.model_id.clone().into()),
            }),
            updated_at: current.updated_at.clone(),
        })
        .await;
    assert!(rejected_binding.is_err());

    upstream
        .push_json(
            "/search",
            StatusCode::OK,
            search_response("Independent report [sc:fixture-source]"),
        )
        .await;
    let root = completed_search(
        terminal_search(
            &harness.gateway,
            Principal::new(harness.key_id.clone()),
            "independent root",
            None,
            CancellationToken::new(),
        )
        .await,
    );
    let calls_before_continuation = upstream.call_count("/search").await;
    let continuation = failed_search(
        terminal_search(
            &harness.gateway,
            Principal::new(harness.key_id.clone()),
            "attempt continuation",
            Some(root.turn_id),
            CancellationToken::new(),
        )
        .await,
    );
    assert_eq!(continuation.code, "continuation_unsupported");
    assert_eq!(
        upstream.call_count("/search").await,
        calls_before_continuation,
        "external continuation must be rejected before the Vendor or upstream"
    );

    let eligible = harness
        .gateway
        .admin()
        .list_external_search_routes()
        .await?;
    assert!(
        eligible
            .iter()
            .any(|route| { route.model_id == model_route.model_id.as_str() && route.available })
    );
    assert!(
        !eligible
            .iter()
            .any(|route| { route.model_id == ineligible_model_route.model_id.as_str() })
    );
    Ok(())
}

#[tokio::test]
async fn external_search_half_open_probe_sends_once_and_recovers_the_target() -> anyhow::Result<()>
{
    let harness = TestHarness::new().await?;
    install_fixture(&harness.gateway, "capability-pure-search.wasm", false).await?;
    let upstream = LocalUpstream::start().await?;
    let provider = create_provider(
        &harness.gateway,
        "Half-open search",
        "fixture.capability-search",
        &upstream.url,
        "fixture-search",
    )
    .await?;
    harness
        .gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "research-model",
            CreateManualProviderModel {
                metadata: json!({
                    "id": "research-model",
                    "name": "Research Model",
                    "capabilities": ["search"],
                    "modalities": {"input": ["text"], "output": ["text"]}
                }),
                template_id: None,
            },
        )
        .await?;
    let route = harness
        .gateway
        .admin()
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::WebSearch,
            model_id: "half-open-search".into(),
            display_name: None,
            balance: None,
            targets: vec![CreateTarget {
                provider_id: provider.id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: "research-model".into(),
                enabled: true,
                priority: Some(0),
                first_token_timeout_ms: None,
                target_retry_budget: Some(0),
                target_cooldown_ms: Some(60_000),
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: Vec::new(),
            }],
            default_thinking_level: None,
            billing: None,
        })
        .await?;
    configure_external_search(&harness.gateway, &route.model_id).await?;
    upstream
        .push_json(
            "/search",
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error":{"message":"controlled outage"}}),
        )
        .await;
    upstream
        .push_json(
            "/search",
            StatusCode::OK,
            search_response("Probe recovered [sc:fixture-source]"),
        )
        .await;
    upstream
        .push_json(
            "/search",
            StatusCode::OK,
            search_response("Healthy again [sc:fixture-source]"),
        )
        .await;
    let principal = Principal::new(harness.key_id.clone());
    failed_search(
        terminal_search(
            &harness.gateway,
            principal.clone(),
            "outage",
            None,
            CancellationToken::new(),
        )
        .await,
    );
    failed_search(
        terminal_search(
            &harness.gateway,
            principal.clone(),
            "still cooling",
            None,
            CancellationToken::new(),
        )
        .await,
    );
    assert_eq!(upstream.call_count("/search").await, 1);
    // Search revalidation and real HTTP need live timers. Pause only to move
    // the cooldown clock, not while awaiting those operations.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::time::resume();
    let probe = completed_search(
        terminal_search(
            &harness.gateway,
            principal.clone(),
            "probe",
            None,
            CancellationToken::new(),
        )
        .await,
    );
    assert!(probe.report.answer.contains("Probe recovered"));
    let healthy = completed_search(
        terminal_search(
            &harness.gateway,
            principal,
            "normal",
            None,
            CancellationToken::new(),
        )
        .await,
    );
    assert!(healthy.report.answer.contains("Healthy again"));
    assert_eq!(upstream.call_count("/search").await, 3);
    Ok(())
}

#[tokio::test]
async fn external_search_retry_after_outside_window() -> anyhow::Result<()> {
    for backup in [true, false] {
        let harness = TestHarness::new().await?;
        install_fixture(&harness.gateway, "capability-pure-search.wasm", false).await?;
        let limited = LocalUpstream::start().await?;
        let healthy = LocalUpstream::start().await?;
        let primary = create_provider(
            &harness.gateway,
            "Limited",
            "fixture.capability-search",
            &limited.url,
            "fixture-search",
        )
        .await?;
        let fallback = create_provider(
            &harness.gateway,
            "Backup",
            "fixture.capability-search",
            &healthy.url,
            "fixture-search",
        )
        .await?;
        let mut targets = vec![(&primary, "research-model", 20)];
        if backup {
            targets.push((&fallback, "research-model", 10));
        }
        let route = create_route(
            &harness.gateway,
            "retry-window-search",
            targets,
            5,
            stravia_core::db::models::RoutePurpose::WebSearch,
        )
        .await?;
        configure_external_search(&harness.gateway, &route.model_id).await?;
        let (entered, release, responded) = limited
            .push_retry_barrier(
                "/search",
                json!({"error":{"message":"explicit upstream rate limit"}}),
                11450,
            )
            .await;
        healthy
            .push_json(
                "/search",
                StatusCode::OK,
                search_response("Window fallback [sc:fixture-source]"),
            )
            .await;
        let gateway = harness.gateway.clone();
        let principal = Principal::new(harness.key_id.clone());
        let task = tokio::spawn(async move {
            terminal_search_with_deadline(
                &gateway,
                principal,
                "window query",
                None,
                CancellationToken::new(),
                Instant::now() + Duration::from_secs(5),
            )
            .await
        });
        entered.await?;
        release.send(()).unwrap();
        responded.await?;
        let event = tokio::time::timeout(Duration::from_secs(2), task).await??;
        if backup {
            assert!(
                completed_search(event)
                    .report
                    .answer
                    .contains("Window fallback")
            );
            assert_eq!(healthy.call_count("/search").await, 1);
        } else {
            let error = failed_search(event);
            assert_eq!(error.code, "upstream_failed");
            assert_eq!(healthy.call_count("/search").await, 0);
        }
        assert_eq!(limited.call_count("/search").await, 1);
    }
    Ok(())
}

#[tokio::test]
async fn external_search_lineage_survives_retry_and_failover_and_isolates_principals()
-> anyhow::Result<()> {
    let harness = TestHarness::new().await?;
    install_fixture(&harness.gateway, "capability-pure-search.wasm", false).await?;
    let primary_upstream = LocalUpstream::start().await?;
    let fallback_upstream = LocalUpstream::start().await?;
    let primary = create_provider(
        &harness.gateway,
        "Lineage primary",
        "fixture.capability-search",
        &primary_upstream.url,
        "fixture-search",
    )
    .await?;
    let fallback = create_provider(
        &harness.gateway,
        "Lineage fallback",
        "fixture.capability-search",
        &fallback_upstream.url,
        "fixture-search",
    )
    .await?;
    let route = create_route(
        &harness.gateway,
        "lineage-search",
        vec![
            (&primary, "research-model", 20),
            (&fallback, "research-model", 10),
        ],
        1,
        stravia_core::db::models::RoutePurpose::WebSearch,
    )
    .await?;
    configure_external_search(&harness.gateway, &route.model_id).await?;
    for _ in 0..2 {
        primary_upstream
            .push_json(
                "/search",
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"error":{"message":"retryable"}}),
            )
            .await;
    }
    fallback_upstream
        .push_json(
            "/search",
            StatusCode::OK,
            search_response("First answer [sc:fixture-source]"),
        )
        .await;
    completed_search(
        terminal_search(
            &harness.gateway,
            Principal::new(harness.key_id.clone()),
            "lineage-probe first",
            None,
            CancellationToken::new(),
        )
        .await,
    );
    let primary_requests = primary_upstream.requests().await;
    let fallback_requests = fallback_upstream.requests().await;
    assert_eq!(primary_requests.len(), 2);
    assert_eq!(fallback_requests.len(), 1);
    let first = &primary_requests[0].headers;
    for name in [
        "x-probe-logical-turn-id",
        "x-probe-logical-turn-started-at-ms",
        "x-probe-context-window-id",
        "x-probe-context-window-index",
    ] {
        let expected = first.get(name).expect("lineage metadata");
        assert_eq!(primary_requests[1].headers.get(name), Some(expected));
        assert_eq!(fallback_requests[0].headers.get(name), Some(expected));
    }
    uuid::Uuid::parse_str(first["x-probe-logical-turn-id"].to_str()?)?;
    uuid::Uuid::parse_str(first["x-probe-context-window-id"].to_str()?)?;
    assert!(
        first["x-probe-logical-turn-started-at-ms"]
            .to_str()?
            .parse::<i64>()?
            > 0
    );
    assert_eq!(first["x-probe-context-window-index"], "0");
    assert_eq!(first["x-probe-state-before"], "0");
    assert_eq!(primary_requests[1].headers["x-probe-state-before"], "1");
    // Conversation cells are also scoped by Provider, even across failover.
    assert_eq!(fallback_requests[0].headers["x-probe-state-before"], "0");

    let route = create_route(
        &harness.gateway,
        "lineage-second-principal",
        vec![(&fallback, "research-model", 10)],
        0,
        stravia_core::db::models::RoutePurpose::WebSearch,
    )
    .await?;
    configure_external_search(&harness.gateway, &route.model_id).await?;
    let (other_key, _) = harness.create_key("Other lineage owner").await?;
    fallback_upstream
        .push_json(
            "/search",
            StatusCode::OK,
            search_response("Second answer [sc:fixture-source]"),
        )
        .await;
    completed_search(
        terminal_search(
            &harness.gateway,
            Principal::new(other_key),
            "lineage-probe second",
            None,
            CancellationToken::new(),
        )
        .await,
    );
    let requests = fallback_upstream.requests().await;
    assert_eq!(requests.len(), 2);
    let second = &requests[1].headers;
    assert_eq!(second["x-probe-state-before"], "0");
    assert_ne!(
        second["x-probe-logical-turn-id"],
        first["x-probe-logical-turn-id"]
    );
    assert_ne!(
        second["x-probe-context-window-id"],
        first["x-probe-context-window-id"]
    );
    Ok(())
}

#[tokio::test]
async fn external_search_switches_only_retryable_started_failures() -> anyhow::Result<()> {
    let harness = TestHarness::new().await?;
    install_fixture(&harness.gateway, "capability-pure-search.wasm", false).await?;
    let primary_upstream = LocalUpstream::start().await?;
    let fallback_upstream = LocalUpstream::start().await?;
    let primary = create_provider(
        &harness.gateway,
        "Retryable primary",
        "fixture.capability-search",
        &primary_upstream.url,
        "fixture-search",
    )
    .await?;
    let fallback = create_provider(
        &harness.gateway,
        "Healthy fallback",
        "fixture.capability-search",
        &fallback_upstream.url,
        "fixture-search",
    )
    .await?;
    let route = create_route(
        &harness.gateway,
        "search-failover",
        vec![
            (&primary, "research-model", 20),
            (&fallback, "research-model", 10),
        ],
        0,
        stravia_core::db::models::RoutePurpose::WebSearch,
    )
    .await?;
    configure_external_search(&harness.gateway, &route.model_id).await?;

    primary_upstream
        .push_json(
            "/search",
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error":{"message":"controlled retryable outage"}}),
        )
        .await;
    fallback_upstream
        .push_json(
            "/search",
            StatusCode::OK,
            search_response("Fallback answer [sc:fixture-source]"),
        )
        .await;
    let result = completed_search(
        terminal_search(
            &harness.gateway,
            Principal::new(harness.key_id.clone()),
            "retryable query",
            None,
            CancellationToken::new(),
        )
        .await,
    );
    assert!(result.report.answer.contains("Fallback answer"));
    assert_eq!(primary_upstream.call_count("/search").await, 1);
    assert_eq!(fallback_upstream.call_count("/search").await, 1);

    let parameter_upstream = LocalUpstream::start().await?;
    let parameter_provider = create_provider(
        &harness.gateway,
        "Parameter rejection",
        "fixture.capability-search",
        &parameter_upstream.url,
        "fixture-search",
    )
    .await?;
    let parameter_route = create_route(
        &harness.gateway,
        "search-parameter-error",
        vec![(&parameter_provider, "research-model", 10)],
        3,
        stravia_core::db::models::RoutePurpose::WebSearch,
    )
    .await?;
    configure_external_search(&harness.gateway, &parameter_route.model_id).await?;
    parameter_upstream
        .push_json(
            "/search",
            StatusCode::BAD_REQUEST,
            json!({"error":{"message":"controlled invalid query","type":"invalid_request"}}),
        )
        .await;
    let parameter_error = failed_search(
        terminal_search(
            &harness.gateway,
            Principal::new(harness.key_id.clone()),
            "invalid upstream parameter",
            None,
            CancellationToken::new(),
        )
        .await,
    );
    assert_eq!(parameter_error.code, "upstream_failed");
    assert_eq!(
        parameter_upstream.call_count("/search").await,
        1,
        "parameter failures must not consume the retry budget"
    );

    let deadline_upstream = LocalUpstream::start().await?;
    let deadline_provider = create_provider(
        &harness.gateway,
        "Deadline target",
        "fixture.capability-search",
        &deadline_upstream.url,
        "fixture-search",
    )
    .await?;
    let deadline_route = create_route(
        &harness.gateway,
        "search-deadline",
        vec![(&deadline_provider, "research-model", 10)],
        3,
        stravia_core::db::models::RoutePurpose::WebSearch,
    )
    .await?;
    configure_external_search(&harness.gateway, &deadline_route.model_id).await?;
    let (deadline_entered, deadline_release, deadline_responded) = deadline_upstream
        .push_barrier(
            "/search",
            StatusCode::OK,
            search_response("Expired Search must not publish [sc:fixture-source]"),
        )
        .await;
    let deadline_task = {
        let gateway = harness.gateway.clone();
        let principal = Principal::new(harness.key_id.clone());
        tokio::spawn(async move {
            terminal_search_with_deadline(
                &gateway,
                principal,
                "deadline query",
                None,
                CancellationToken::new(),
                Instant::now() + Duration::from_secs(2),
            )
            .await
        })
    };
    deadline_entered
        .await
        .expect("deadline Search reached controlled upstream");
    let deadline_error = failed_search(deadline_task.await?);
    assert_eq!(deadline_error.code, "deadline_exceeded");
    let _ = deadline_release.send(());
    let _ = deadline_responded.await;
    assert_eq!(
        deadline_upstream.call_count("/search").await,
        1,
        "deadline must not retry"
    );

    let cancellation_upstream = LocalUpstream::start().await?;
    let cancellation_provider = create_provider(
        &harness.gateway,
        "Cancellation target",
        "fixture.capability-search",
        &cancellation_upstream.url,
        "fixture-search",
    )
    .await?;
    let cancellation_route = create_route(
        &harness.gateway,
        "search-cancellation",
        vec![(&cancellation_provider, "research-model", 10)],
        3,
        stravia_core::db::models::RoutePurpose::WebSearch,
    )
    .await?;
    configure_external_search(&harness.gateway, &cancellation_route.model_id).await?;
    let (entered, release, responded) = cancellation_upstream
        .push_barrier(
            "/search",
            StatusCode::OK,
            search_response("Too late [sc:fixture-source]"),
        )
        .await;
    let cancellation = CancellationToken::new();
    let task = {
        let gateway = harness.gateway.clone();
        let principal = Principal::new(harness.key_id.clone());
        let request_cancellation = cancellation.clone();
        tokio::spawn(async move {
            terminal_search(
                &gateway,
                principal,
                "cancelled query",
                None,
                request_cancellation,
            )
            .await
        })
    };
    entered.await.expect("search reached controlled upstream");
    cancellation.cancel();
    let cancelled = failed_search(task.await?);
    assert_eq!(cancelled.code, "cancelled");
    let _ = release.send(());
    // 取消可能已关闭 HTTP 连接，故上游响应既可能发送成功，也可能已被丢弃。
    let _ = responded.await;
    assert_eq!(
        cancellation_upstream.call_count("/search").await,
        1,
        "cancellation must not retry"
    );
    Ok(())
}

#[tokio::test]
async fn image_route_filters_reference_inputs_before_priority_and_failover() -> anyhow::Result<()> {
    let harness = TestHarness::new().await?;
    install_fixture(&harness.gateway, "capability-pure-image.wasm", false).await?;
    let text_upstream = LocalUpstream::start().await?;
    let image_upstream = LocalUpstream::start().await?;
    let text_provider = create_provider(
        &harness.gateway,
        "Text-to-image Provider",
        "fixture.capability-image",
        &text_upstream.url,
        "fixture-image",
    )
    .await?;
    let image_provider = create_provider(
        &harness.gateway,
        "Image-to-image Provider",
        "fixture.capability-image",
        &image_upstream.url,
        "fixture-image",
    )
    .await?;
    for (provider, model, inputs) in [
        (&text_provider, "text-to-image", json!(["text"])),
        (&image_provider, "image-to-image", json!(["text", "image"])),
    ] {
        harness
            .gateway
            .admin()
            .create_manual_provider_model(
                &provider.id,
                model,
                CreateManualProviderModel {
                    metadata: json!({
                        "id": model,
                        "capabilities": ["media_image"],
                        "modalities": {"input": inputs, "output": ["image"]}
                    }),
                    template_id: None,
                },
            )
            .await?;
    }
    let route = create_route(
        &harness.gateway,
        "mixed-image-inputs",
        vec![
            (&text_provider, "text-to-image", 20),
            (&image_provider, "image-to-image", 10),
        ],
        0,
        stravia_core::db::models::RoutePurpose::ImageGeneration,
    )
    .await?;
    configure_image_generation(&harness.gateway, &route.model_id).await?;
    let client = harness.connect().await;

    text_upstream
        .push_json("/image", StatusCode::OK, image_response())
        .await;
    let generated = call_generate(
        &client,
                &route.model_id,
        json!({"type":"image","input":{"prompt":"generate without a reference","reference_images":[]}}),
    )
    .await;
    assert_ne!(generated.is_error, Some(true), "{generated:?}");
    assert_eq!(text_upstream.call_count("/image").await, 1);
    assert_eq!(image_upstream.call_count("/image").await, 0);
    let reference = generated.structured_content.expect("generated Artifact")["path"]
        .as_str()
        .expect("Artifact Reference")
        .to_owned();

    // 无参考图时两类均可执行，优先级和失败切换不因输入能力另设顺序。
    text_upstream
        .push_json(
            "/image",
            StatusCode::BAD_GATEWAY,
            json!({"error":"overloaded"}),
        )
        .await;
    image_upstream
        .push_json("/image", StatusCode::OK, image_response())
        .await;
    let fallback = call_generate(
        &client,
        &route.model_id,
        json!({"type":"image","input":{"prompt":"generate through the fallback"}}),
    )
    .await;
    assert_ne!(fallback.is_error, Some(true), "{fallback:?}");
    assert_eq!(text_upstream.call_count("/image").await, 2);
    assert_eq!(image_upstream.call_count("/image").await, 1);

    text_upstream
        .push_json("/image", StatusCode::OK, image_response())
        .await;
    image_upstream
        .push_json("/image", StatusCode::OK, image_response())
        .await;
    let edited = call_generate(
        &client,
                &route.model_id,
        json!({"type":"image","input":{"prompt":"edit the reference","reference_images":[reference]}}),
    )
    .await;
    assert_ne!(edited.is_error, Some(true), "{edited:?}");
    assert_eq!(
        text_upstream.call_count("/image").await,
        2,
        "reference images must exclude text-only input before selecting the higher-priority Target"
    );
    assert_eq!(image_upstream.call_count("/image").await, 2);
    let requests = image_upstream.requests().await;
    assert_eq!(requests[1].body["references"][0]["media_type"], "image/png");

    let text_only_route = create_route(
        &harness.gateway,
        "text-to-image-only",
        vec![(&text_provider, "text-to-image", 0)],
        0,
        stravia_core::db::models::RoutePurpose::ImageGeneration,
    )
    .await?;
    configure_image_generation(&harness.gateway, &text_only_route.model_id).await?;
    let rejected = call_generate(
        &client,
        &text_only_route.model_id,
        json!({"type":"image","input":{"prompt":"cannot edit","reference_images":[reference]}}),
    )
    .await;
    assert_eq!(rejected.is_error, Some(true), "{rejected:?}");
    assert_eq!(text_upstream.call_count("/image").await, 2);

    // 保存后的规格漂移立即生效，旧附件标志不能代替实际图片输入登记。
    let detail = harness
        .gateway
        .admin()
        .get_provider_model(&image_provider.id, "image-to-image")
        .await?;
    harness
        .gateway
        .admin()
        .update_provider_model(
            &image_provider.id,
            "image-to-image",
            stravia_core::provider_models::UpdateProviderModel {
                revision: detail.revision,
                changes: std::collections::BTreeMap::from([
                    ("modalities.input".to_string(), json!(["text"])),
                    ("modalities.output".to_string(), json!(["image"])),
                ]),
            },
        )
        .await?;
    configure_image_generation(&harness.gateway, &route.model_id).await?;
    let drifted = call_generate(
        &client,
                &route.model_id,
        json!({"type":"image","input":{"prompt":"cannot edit after input drift","reference_images":[reference]}}),
    )
    .await;
    assert_eq!(drifted.is_error, Some(true), "{drifted:?}");
    assert_eq!(text_upstream.call_count("/image").await, 2);
    assert_eq!(image_upstream.call_count("/image").await, 2);
    Ok(())
}

#[tokio::test]
async fn minimax_profiles_generate_and_edit_owned_images_through_base() -> anyhow::Result<()> {
    let harness = TestHarness::new().await?;
    let upstream = LocalUpstream::start().await?;
    let client = harness.connect().await;
    let expected_bytes = base64::engine::general_purpose::STANDARD.decode(PNG_BASE64)?;
    let mut second_png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 3).write_to(&mut second_png, image::ImageFormat::Png)?;
    let second_base64 = base64::engine::general_purpose::STANDARD.encode(second_png.into_inner());
    let response = |encoded: &str| json!({"data":[{"b64_json":encoded}],"output_format":"png"});
    let mut first_reference = None;

    for profile in [
        "minimax",
        "minimax-cn",
        "minimax-coding-plan",
        "minimax-cn-coding-plan",
    ] {
        let model = "future-image-model-not-h3";
        let provider = create_provider(
            &harness.gateway,
            profile,
            profile,
            &format!("{}/gateway/anthropic/v1", upstream.url),
            "anthropic-messages",
        )
        .await?;
        harness
            .gateway
            .admin()
            .create_manual_provider_model(
                &provider.id,
                model,
                CreateManualProviderModel {
                    metadata: json!({
                        "id":model,
                        "capabilities":["media_image"],
                        "modalities":{"input":["text","image"],"output":["image"]}
                    }),
                    template_id: None,
                },
            )
            .await?;
        let route = create_route(
            &harness.gateway,
            &format!("{profile}-image-route"),
            vec![(&provider, model, 0)],
            0,
            stravia_core::db::models::RoutePurpose::ImageGeneration,
        )
        .await?;
        configure_image_generation(&harness.gateway, &route.model_id).await?;
        upstream
            .push_json(
                "/gateway/v1/images/generations",
                StatusCode::OK,
                response(PNG_BASE64),
            )
            .await;
        let generated = call_generate(
            &client,
            &route.model_id,
            json!({
                "type":"image",
                "input":{"prompt":"a controlled image","aspect_ratio":"16:9","resolution":"4K"}
            }),
        )
        .await;
        assert_ne!(generated.is_error, Some(true), "{profile}: {generated:?}");
        let output = generated.structured_content.expect("generated Artifact");
        assert_eq!(output["mime_type"], "image/png");
        assert_eq!(output["media"], json!({"width":1,"height":1}));
        let reference = output["path"]
            .as_str()
            .expect("Artifact reference")
            .to_owned();
        let artifact_id = ArtifactId::from_reference(&reference)?;
        let store = harness.gateway.artifact_store().expect("Artifact store");
        let reader = store
            .open(&Principal::new(harness.key_id.clone()), &artifact_id)
            .await?;
        assert_eq!(reader.artifact.mime_type, "image/png");
        let stravia_runtime_contract::artifact::ArtifactSource::LocalPath(path) = &reader.source
        else {
            panic!("generated Artifact must be locally readable");
        };
        let stored = tokio::fs::read(path).await?;
        assert_eq!(stored, expected_bytes);
        assert!(
            store
                .open(&Principal::new("another-principal"), &artifact_id)
                .await
                .is_err()
        );
        if first_reference.is_none() {
            first_reference = Some(reference);
            upstream
                .push_json(
                    "/gateway/v1/images/generations",
                    StatusCode::OK,
                    response(&second_base64),
                )
                .await;
            let second = call_generate(
                &client,
                &route.model_id,
                json!({"type":"image","input":{"prompt":"second image"}}),
            )
            .await;
            assert_ne!(second.is_error, Some(true), "{second:?}");
            let second_reference = second.structured_content.expect("second Artifact")["path"]
                .as_str()
                .expect("second Artifact reference")
                .to_owned();
            upstream
                .push_json(
                    "/gateway/v1/images/edits",
                    StatusCode::OK,
                    response(PNG_BASE64),
                )
                .await;
            let edited = call_generate(&client,
                &route.model_id, json!({
                "type":"image",
                "input":{"prompt":"edit both images","reference_images":[first_reference.as_ref().unwrap(),second_reference],"aspect_ratio":"16:9","resolution":"4K"}
            })).await;
            assert_ne!(edited.is_error, Some(true), "{edited:?}");
            assert_eq!(
                edited.structured_content.expect("edited Artifact")["mime_type"],
                "image/png"
            );
        }
    }

    let requests = upstream.requests().await;
    assert_eq!(requests.len(), 6);
    for request in &requests {
        assert_eq!(
            request.headers["authorization"],
            "Bearer fixture-secret-not-production"
        );
        assert_eq!(request.body["model"], "future-image-model-not-h3");
        assert_eq!(request.body["n"], 1);
        assert_eq!(request.body["stream"], false);
        assert_eq!(request.body["response_format"], "b64_json");
        assert_eq!(request.body["output_format"], "jpeg");
        assert!(!request.body.to_string().contains("stravia://"));
        if request.body["prompt"] != "second image" {
            assert_eq!(request.body["aspect_ratio"], "16:9");
            assert_eq!(request.body["area"], "4K");
        }
    }
    assert_eq!(requests[0].path, "/gateway/v1/images/generations");
    assert_eq!(requests[1].path, "/gateway/v1/images/generations");
    assert_eq!(requests[2].path, "/gateway/v1/images/edits");
    assert_eq!(
        requests[2].body["images"],
        json!([
            {"image_url":format!("data:image/png;base64,{PNG_BASE64}")},
            {"image_url":format!("data:image/png;base64,{second_base64}")}
        ])
    );
    assert!(
        requests[3..]
            .iter()
            .all(|request| request.path == "/gateway/v1/images/generations")
    );
    Ok(())
}

#[tokio::test]
async fn volcengine_profiles_discover_generate_and_edit_owned_images_through_base()
-> anyhow::Result<()> {
    let upstream = LocalUpstream::start().await?;
    let text_catalog_models = json!({
        "doubao-seed-2-0-pro": {
            "id": "doubao-seed-2-0-pro",
            "name": "Doubao Seed 2.0 Pro",
            "tool_call": true,
            "temperature": true,
            "modalities": { "input": ["text"], "output": ["text"] },
            "limit": { "context": 256000, "output": 8192 },
            "cost": { "input": 1.0, "output": 2.0 }
        }
    });
    let providers_index = json!({
        "volcengine": {
            "id": "volcengine",
            "name": "Volcengine Ark",
            "npm": "@ai-sdk/openai-compatible",
            "api": format!("{}/api/v3", upstream.url)
        },
        "volcengine-coding-plan": {
            "id": "volcengine-coding-plan",
            "name": "Volcengine Coding Plan",
            "npm": "@ai-sdk/openai-compatible",
            "api": format!("{}/api/coding/v3", upstream.url)
        },
        "volcengine-agent-plan": {
            "id": "volcengine-agent-plan",
            "name": "Volcengine Agent Plan",
            "npm": "@ai-sdk/openai-compatible",
            "api": format!("{}/api/plan/v3", upstream.url)
        },
        "volcengine-token-plan": {
            "id": "volcengine-token-plan",
            "name": "Volcengine Token Plan",
            "npm": "@ai-sdk/openai-compatible",
            "api": format!("{}/api/plan/v3", upstream.url)
        },
        "byteplus": {
            "id": "byteplus",
            "name": "BytePlus ModelArk",
            "npm": "@ai-sdk/openai-compatible",
            "api": format!("{}/byteplus/api/v3", upstream.url)
        }
    });
    let catalog_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let catalog_url = format!("http://{}", catalog_listener.local_addr()?);
    let catalog_app = Router::new()
        .route(
            "/version.json",
            axum::routing::get(|| async {
                Json(json!({"revision": "rev-1", "generated_at": "2026-11-21T00:00:00Z"}))
            }),
        )
        .route(
            "/models.json",
            axum::routing::get(|| async {
                Json(json!({
                    "bytedance/doubao-seed-2-0-pro": {
                        "id": "bytedance/doubao-seed-2-0-pro",
                        "name": "Doubao Seed 2.0 Pro",
                        "modalities": { "input": ["text"], "output": ["text"] },
                        "limit": { "context": 256000, "output": 8192 },
                        "cost": { "input": 1.0, "output": 2.0 }
                    }
                }))
            }),
        )
        .route(
            "/providers.json",
            axum::routing::get({
                let providers_index = providers_index.clone();
                move || {
                    let body = providers_index.clone();
                    async move { Json(body) }
                }
            }),
        )
        .route(
            "/providers/{profile}/models.json",
            axum::routing::get({
                let text_catalog_models = text_catalog_models.clone();
                move || {
                    let body = text_catalog_models.clone();
                    async move { Json(body) }
                }
            }),
        );
    let _catalog_server = tokio::spawn(async move {
        axum::serve(catalog_listener, catalog_app)
            .await
            .expect("serve controlled volcengine catalog");
    });

    let harness = TestHarness::new_with_catalog(Some(catalog_url)).await?;
    harness.gateway.catalog_sync.refresh().await?;
    let client = harness.connect().await;

    // 1) Standard Volcengine Ark discovery merges dynamic /api/v3/models image models
    //    with existing catalog text models and preserves image_to_image input support.
    let ark_provider = create_provider(
        &harness.gateway,
        "volcengine-ark",
        "volcengine",
        &format!("{}/api/v3", upstream.url),
        "openai-compatible",
    )
    .await?;
    upstream
        .push_json(
            "/api/v3/models",
            StatusCode::OK,
            json!({
                "object": "list",
                "data": [
                    {
                        "id": "doubao-seedream-5-5-261028",
                        "domain": "ImageGeneration",
                        "api_supported": {"images/generations": true},
                        "modalities": {
                            "input_modalities": ["text", "image"],
                            "output_modalities": ["image"]
                        },
                        "task_type": ["text_to_image", "image_to_image"]
                    },
                    {
                        "id": "doubao-seedream-4-0-20260415",
                        "domain": "ImageGeneration"
                    }
                ]
            }),
        )
        .await;
    harness
        .gateway
        .admin()
        .sync_provider_models(&ark_provider.id)
        .await?;
    let seedream_55 = harness
        .gateway
        .admin()
        .get_provider_model(&ark_provider.id, "doubao-seedream-5-5-261028")
        .await?;
    assert_eq!(
        seedream_55.metadata.modalities.as_ref().unwrap().input,
        vec!["text".to_string(), "image".to_string()]
    );
    assert_eq!(
        seedream_55.metadata.modalities.as_ref().unwrap().output,
        vec!["image".to_string()]
    );
    let seedream_40 = harness
        .gateway
        .admin()
        .get_provider_model(&ark_provider.id, "doubao-seedream-4-0-20260415")
        .await?;
    assert_eq!(
        seedream_40.metadata.modalities.as_ref().unwrap().input,
        vec!["text".to_string()]
    );
    assert_eq!(
        seedream_40.metadata.modalities.as_ref().unwrap().output,
        vec!["image".to_string()]
    );
    let text_model = harness
        .gateway
        .admin()
        .get_provider_model(&ark_provider.id, "doubao-seed-2-0-pro")
        .await?;
    assert_eq!(
        text_model.metadata.modalities.as_ref().unwrap().output,
        vec!["text".to_string()]
    );

    // 2) Coding Plan (/api/coding/v3) does not expose /images/generations, so discovery
    //    must not advertise uncallable image models.
    let coding_provider = create_provider(
        &harness.gateway,
        "volcengine-coding",
        "volcengine-coding-plan",
        &format!("{}/api/coding/v3", upstream.url),
        "openai-compatible",
    )
    .await?;
    harness
        .gateway
        .admin()
        .sync_provider_models(&coding_provider.id)
        .await?;
    assert!(
        harness
            .gateway
            .admin()
            .get_provider_model(&coding_provider.id, "doubao-seed-2-0-pro")
            .await
            .is_ok()
    );
    assert!(
        harness
            .gateway
            .admin()
            .get_provider_model(&coding_provider.id, "doubao-seedream-5-5-261028")
            .await
            .is_err()
    );

    // 3) Agent Plan (/api/plan) tolerates 404 on /api/plan/v3/models without failing sync.
    let agent_plan_provider = create_provider(
        &harness.gateway,
        "volcengine-agent",
        "volcengine-agent-plan",
        &format!("{}/api/plan", upstream.url),
        "anthropic-messages",
    )
    .await?;
    upstream
        .push_json(
            "/api/plan/v3/models",
            StatusCode::NOT_FOUND,
            json!({"error": {"code": "NotFound", "message": "not found"}}),
        )
        .await;
    harness
        .gateway
        .admin()
        .sync_provider_models(&agent_plan_provider.id)
        .await?;
    assert!(
        harness
            .gateway
            .admin()
            .get_provider_model(&agent_plan_provider.id, "doubao-seed-2-0-pro")
            .await
            .is_ok()
    );

    // 4) End-to-end image generation + single/multi-reference editing across profiles.
    let expected_bytes = base64::engine::general_purpose::STANDARD.decode(PNG_BASE64)?;
    let mut second_png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 3).write_to(&mut second_png, image::ImageFormat::Png)?;
    let second_base64 = base64::engine::general_purpose::STANDARD.encode(second_png.into_inner());

    let cases = [
        (
            "volcengine",
            format!("{}/api/v3", upstream.url),
            "openai-compatible",
            "doubao-seedream-5-5-261028",
            "/api/v3/images/generations",
            true,
        ),
        (
            "volcengine-agent-plan",
            format!("{}/api/plan", upstream.url),
            "anthropic-messages",
            "doubao-seedream-5.5",
            "/api/plan/v3/images/generations",
            false,
        ),
        (
            "volcengine-token-plan",
            format!("{}/api/plan/v3", upstream.url),
            "openai-compatible",
            "doubao-seedream-5.0-pro",
            "/api/plan/v3/images/generations",
            true,
        ),
        (
            "byteplus",
            format!("{}/byteplus/api/v3", upstream.url),
            "openai-compatible",
            "dola-seedream-5-0-pro-260628",
            "/byteplus/api/v3/images/generations",
            false,
        ),
    ];

    let mut first_reference = None;
    for (profile, base_url, protocol, model, expected_path, include_output_format) in cases {
        let provider = create_provider(
            &harness.gateway,
            &format!("{profile}-gen"),
            profile,
            &base_url,
            protocol,
        )
        .await?;
        harness
            .gateway
            .admin()
            .create_manual_provider_model(
                &provider.id,
                model,
                CreateManualProviderModel {
                    metadata: json!({
                        "id": model,
                        "capabilities": ["media_image"],
                        "modalities": {"input": ["text", "image"], "output": ["image"]}
                    }),
                    template_id: None,
                },
            )
            .await?;
        let route = create_route(
            &harness.gateway,
            &format!("{profile}-volc-image-route"),
            vec![(&provider, model, 0)],
            0,
            stravia_core::db::models::RoutePurpose::ImageGeneration,
        )
        .await?;
        configure_image_generation(&harness.gateway, &route.model_id).await?;

        let response = |encoded: &str| {
            if include_output_format {
                json!({
                    "data": [{"b64_json": encoded, "output_format": "png"}],
                    "usage": {"generated_images": 1, "output_tokens": 16384, "total_tokens": 16384}
                })
            } else {
                json!({"data": [{"b64_json": encoded}]})
            }
        };

        upstream
            .push_json(expected_path, StatusCode::OK, response(PNG_BASE64))
            .await;
        let generated = call_generate(
            &client,
                &route.model_id,
            json!({
                "type": "image",
                "input": {"prompt": "a controlled volc image", "aspect_ratio": "16:9", "resolution": "4K"}
            }),
        )
        .await;
        assert_ne!(generated.is_error, Some(true), "{profile}: {generated:?}");
        let output = generated.structured_content.expect("generated Artifact");
        assert_eq!(output["mime_type"], "image/png");
        assert_eq!(output["media"], json!({"width": 1, "height": 1}));
        let reference = output["path"]
            .as_str()
            .expect("Artifact reference")
            .to_owned();
        let artifact_id = ArtifactId::from_reference(&reference)?;
        let store = harness.gateway.artifact_store().expect("Artifact store");
        let reader = store
            .open(&Principal::new(harness.key_id.clone()), &artifact_id)
            .await?;
        assert_eq!(reader.artifact.mime_type, "image/png");
        let stravia_runtime_contract::artifact::ArtifactSource::LocalPath(path) = &reader.source
        else {
            panic!("generated Artifact must be locally readable");
        };
        assert_eq!(tokio::fs::read(path).await?, expected_bytes);
        assert!(
            store
                .open(&Principal::new("another-principal"), &artifact_id)
                .await
                .is_err()
        );

        if first_reference.is_none() {
            first_reference = Some(reference);
            upstream
                .push_json(expected_path, StatusCode::OK, response(&second_base64))
                .await;
            let second = call_generate(
                &client,
                &route.model_id,
                json!({"type": "image", "input": {"prompt": "second volc image"}}),
            )
            .await;
            assert_ne!(second.is_error, Some(true), "{second:?}");
            let second_reference = second.structured_content.expect("second Artifact")["path"]
                .as_str()
                .expect("second Artifact reference")
                .to_owned();

            // Multi-image editing uses the same /images/generations endpoint with image array.
            upstream
                .push_json(expected_path, StatusCode::OK, response(PNG_BASE64))
                .await;
            let edited = call_generate(
                &client,
                &route.model_id,
                json!({
                    "type": "image",
                    "input": {
                        "prompt": "edit both volc images",
                        "reference_images": [first_reference.as_ref().unwrap(), second_reference],
                        "aspect_ratio": "16:9",
                        "resolution": "4K"
                    }
                }),
            )
            .await;
            assert_ne!(edited.is_error, Some(true), "{edited:?}");
            assert_eq!(
                edited.structured_content.expect("edited Artifact")["mime_type"],
                "image/png"
            );
        }
    }

    let post_requests: Vec<_> = upstream
        .requests()
        .await
        .into_iter()
        .filter(|request| request.path.ends_with("/images/generations"))
        .collect();
    assert_eq!(post_requests.len(), 6);
    for request in &post_requests {
        assert_eq!(
            request.headers["authorization"],
            "Bearer fixture-secret-not-production"
        );
        assert_eq!(request.body["response_format"], "b64_json");
        assert!(request.body.get("stream").is_none());
        assert!(request.body.get("output_format").is_none());
        assert!(!request.body.to_string().contains("stravia://"));
        if request.body["prompt"] == "second volc image" {
            assert!(request.body.get("size").is_none());
        } else {
            assert_eq!(request.body["size"], "2816x1584");
        }
    }
    assert_eq!(post_requests[0].path, "/api/v3/images/generations");
    assert_eq!(post_requests[1].path, "/api/v3/images/generations");
    assert_eq!(post_requests[2].path, "/api/v3/images/generations");
    assert_eq!(
        post_requests[2].body["image"],
        json!([
            format!("data:image/png;base64,{PNG_BASE64}"),
            format!("data:image/png;base64,{second_base64}")
        ])
    );
    assert_eq!(post_requests[3].path, "/api/plan/v3/images/generations");
    assert_eq!(post_requests[4].path, "/api/plan/v3/images/generations");
    assert_eq!(post_requests[5].path, "/byteplus/api/v3/images/generations");
    Ok(())
}

#[tokio::test]
async fn alibaba_profiles_discover_generate_and_edit_owned_images_through_base()
-> anyhow::Result<()> {
    let harness = TestHarness::new().await?;
    let upstream = LocalUpstream::start().await?;
    let client = harness.connect().await;
    let expected_bytes = base64::engine::general_purpose::STANDARD.decode(PNG_BASE64)?;
    let mut second_png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 3).write_to(&mut second_png, image::ImageFormat::Png)?;
    let second_base64 = base64::engine::general_purpose::STANDARD.encode(second_png.into_inner());

    // Seed offline catalog scopes for alibaba-cn (text only) and alibaba-token-plan-cn
    // (text + catalog-declared image model).
    seed_provider_scope(
        harness._data_dir.path(),
        "alibaba-cn",
        &serde_json::to_vec(&json!({
            "qwen-plus": {
                "id": "qwen-plus",
                "name": "Qwen Plus",
                "modalities": { "input": ["text"], "output": ["text"] }
            }
        }))?,
    )?;
    seed_provider_scope(
        harness._data_dir.path(),
        "alibaba-token-plan-cn",
        &serde_json::to_vec(&json!({
            "qwen3.8-max": {
                "id": "qwen3.8-max",
                "name": "Qwen 3.8 Max",
                "modalities": { "input": ["text"], "output": ["text"] }
            },
            "qwen-image-2.0-pro": {
                "id": "qwen-image-2.0-pro",
                "name": "Qwen Image 2.0 Pro",
                "modalities": { "input": ["text", "image"], "output": ["image"] }
            }
        }))?,
    )?;

    // 1) Standard Alibaba (China) discovery merges dynamic /api/v1/models image models
    //    with catalog text models and preserves image input capability from request_modality.
    let cn_provider = create_provider(
        &harness.gateway,
        "alibaba-cn-discovery",
        "alibaba-cn",
        &format!("{}/bailian/compatible-mode/v1", upstream.url),
        "openai-compatible",
    )
    .await?;
    upstream
        .push_json(
            "/bailian/api/v1/models",
            StatusCode::OK,
            json!({
                "output": {
                    "total": 4,
                    "page_size": 100,
                    "models": [
                        {
                            "model": "qwen-image-3.0-pro",
                            "name": "Qwen-Image-3.0-Pro",
                            "capabilities": ["IG"],
                            "inference_metadata": {
                                "request_modality": ["Image", "Text"],
                                "response_modality": ["Image"]
                            },
                            "inference_offline_info": null
                        },
                        {
                            "model": "z-image-turbo",
                            "name": "Z-Image-Turbo",
                            "capabilities": ["IG"],
                            "inference_metadata": {
                                "request_modality": ["Text"],
                                "response_modality": ["Text", "Image"]
                            },
                            "inference_offline_info": null
                        },
                        {
                            "model": "wanx-v1",
                            "name": "wanx-t2i",
                            "capabilities": ["IG"],
                            "inference_metadata": {
                                "request_modality": ["Text"],
                                "response_modality": ["Image"]
                            },
                            "inference_offline_info": null
                        },
                        {
                            "model": "kling/kling-v3-image-generation",
                            "name": "Kling Image 3.0",
                            "capabilities": ["IG"],
                            "inference_metadata": {
                                "request_modality": ["Text", "Image"],
                                "response_modality": ["Image"]
                            },
                            "inference_offline_info": null
                        }
                    ]
                }
            }),
        )
        .await;
    harness
        .gateway
        .admin()
        .sync_provider_models(&cn_provider.id)
        .await?;
    let cn_models = harness
        .gateway
        .admin()
        .list_provider_models(&cn_provider.id)
        .await?
        .models;
    assert!(cn_models.iter().any(|m| m.id == "qwen-image-3.0-pro"));
    let qwen_img = harness
        .gateway
        .admin()
        .get_provider_model(&cn_provider.id, "qwen-image-3.0-pro")
        .await?;
    assert_eq!(
        serde_json::to_value(&qwen_img.metadata.modalities)?,
        json!({"input": ["text", "image"], "output": ["image"]})
    );
    assert!(cn_models.iter().any(|m| m.id == "z-image-turbo"));
    let z_img = harness
        .gateway
        .admin()
        .get_provider_model(&cn_provider.id, "z-image-turbo")
        .await?;
    assert_eq!(
        serde_json::to_value(&z_img.metadata.modalities)?,
        json!({"input": ["text"], "output": ["image"]})
    );
    assert!(
        cn_models.iter().any(|m| m.id == "qwen-plus"),
        "existing catalog text model must remain"
    );
    assert!(
        !cn_models
            .iter()
            .any(|m| m.id == "wanx-v1" || m.id == "kling/kling-v3-image-generation"),
        "legacy async and partner models must not be advertised"
    );

    // 2) Token Plan tolerates HTTP 404 on /api/v1/models and preserves catalog image models
    //    with media_image capability attached.
    let token_plan_provider = create_provider(
        &harness.gateway,
        "alibaba-token-plan-cn-discovery",
        "alibaba-token-plan-cn",
        &format!("{}/token-plan/compatible-mode/v1", upstream.url),
        "openai-compatible",
    )
    .await?;
    upstream
        .push_json(
            "/token-plan/api/v1/models",
            StatusCode::NOT_FOUND,
            json!({"error": "Not Found"}),
        )
        .await;
    harness
        .gateway
        .admin()
        .sync_provider_models(&token_plan_provider.id)
        .await?;
    let tp_models = harness
        .gateway
        .admin()
        .list_provider_models(&token_plan_provider.id)
        .await?
        .models;
    assert!(tp_models.iter().any(|m| m.id == "qwen3.8-max"));
    assert!(tp_models.iter().any(|m| m.id == "qwen-image-2.0-pro"));
    let tp_img = harness
        .gateway
        .admin()
        .get_provider_model(&token_plan_provider.id, "qwen-image-2.0-pro")
        .await?;
    assert!(
        tp_img
            .route_purposes
            .contains(&stravia_core::db::models::RoutePurpose::ImageGeneration),
        "catalog image model must be eligible for image_generation route purpose"
    );

    // 3) End-to-end text-to-image (URL download + data URL) and reference-image editing
    //    across all four supported Alibaba profiles.
    let mut first_reference = None;
    for profile in [
        "alibaba",
        "alibaba-cn",
        "alibaba-token-plan",
        "alibaba-token-plan-cn",
    ] {
        let model = if profile == "alibaba-token-plan-cn" {
            "wan2.7-image-pro"
        } else {
            "qwen-image-3.0-pro"
        };
        let provider = create_provider(
            &harness.gateway,
            profile,
            profile,
            &format!("{}/gateway/compatible-mode/v1", upstream.url),
            "openai-compatible",
        )
        .await?;
        harness
            .gateway
            .admin()
            .create_manual_provider_model(
                &provider.id,
                model,
                CreateManualProviderModel {
                    metadata: json!({
                        "id": model,
                        "capabilities": ["media_image"],
                        "modalities": {"input": ["text", "image"], "output": ["image"]}
                    }),
                    template_id: None,
                },
            )
            .await?;
        let route = create_route(
            &harness.gateway,
            &format!("{profile}-image-route"),
            vec![(&provider, model, 0)],
            0,
            stravia_core::db::models::RoutePurpose::ImageGeneration,
        )
        .await?;
        configure_image_generation(&harness.gateway, &route.model_id).await?;

        // First call returns an image URL on the same mock origin to verify unauthenticated
        // GET image download + Artifact storage.
        let image_download_path = format!("/oss-result/{profile}.png");
        upstream
            .push_json(
                "/gateway/api/v1/services/aigc/multimodal-generation/generation",
                StatusCode::OK,
                json!({
                    "output": {
                        "choices": [{
                            "finish_reason": "stop",
                            "message": {
                                "role": "assistant",
                                "content": [{
                                    "image": format!("{}{}", upstream.url, image_download_path),
                                    "type": "image"
                                }]
                            }
                        }]
                    },
                    "usage": {"image_count": 1, "width": 1, "height": 1},
                    "request_id": format!("req-{profile}")
                }),
            )
            .await;
        upstream
            .push_bytes(
                &image_download_path,
                StatusCode::OK,
                "image/png",
                expected_bytes.clone(),
            )
            .await;

        let generated = call_generate(
            &client,
            &route.model_id,
            json!({
                "type": "image",
                "input": {
                    "prompt": "a controlled alibaba image",
                    "aspect_ratio": "16:9",
                    "resolution": "4K"
                }
            }),
        )
        .await;
        assert_ne!(generated.is_error, Some(true), "{profile}: {generated:?}");
        let output = generated.structured_content.expect("generated Artifact");
        assert_eq!(output["mime_type"], "image/png");
        assert_eq!(output["media"], json!({"width": 1, "height": 1}));
        let reference = output["path"]
            .as_str()
            .expect("Artifact reference")
            .to_owned();
        let artifact_id = ArtifactId::from_reference(&reference)?;
        let store = harness.gateway.artifact_store().expect("Artifact store");
        let reader = store
            .open(&Principal::new(harness.key_id.clone()), &artifact_id)
            .await?;
        let stravia_runtime_contract::artifact::ArtifactSource::LocalPath(path) = &reader.source
        else {
            panic!("generated Artifact must be locally readable");
        };
        assert_eq!(tokio::fs::read(path).await?, expected_bytes);

        if first_reference.is_none() {
            first_reference = Some(reference);
            // Second call returns a data URL directly (no extra GET download).
            upstream
                .push_json(
                    "/gateway/api/v1/services/aigc/multimodal-generation/generation",
                    StatusCode::OK,
                    json!({
                        "output": {
                            "choices": [{
                                "finish_reason": "stop",
                                "message": {
                                    "role": "assistant",
                                    "content": [{
                                        "image": format!("data:image/png;base64,{second_base64}")
                                    }]
                                }
                            }]
                        },
                        "request_id": "req-data-url"
                    }),
                )
                .await;
            let second = call_generate(
                &client,
                &route.model_id,
                json!({"type": "image", "input": {"prompt": "second alibaba image"}}),
            )
            .await;
            assert_ne!(second.is_error, Some(true), "{second:?}");
            let second_reference = second.structured_content.expect("second Artifact")["path"]
                .as_str()
                .expect("second Artifact reference")
                .to_owned();

            // Third call exercises multi-reference image editing.
            upstream
                .push_json(
                    "/gateway/api/v1/services/aigc/multimodal-generation/generation",
                    StatusCode::OK,
                    json!({
                        "output": {
                            "choices": [{
                                "finish_reason": "stop",
                                "message": {
                                    "role": "assistant",
                                    "content": [{
                                        "image": format!("data:image/png;base64,{PNG_BASE64}")
                                    }]
                                }
                            }]
                        },
                        "request_id": "req-edit"
                    }),
                )
                .await;
            let edited = call_generate(
                &client,
                &route.model_id,
                json!({
                    "type": "image",
                    "input": {
                        "prompt": "edit both alibaba images",
                        "reference_images": [first_reference.as_ref().unwrap(), second_reference],
                        "aspect_ratio": "16:9",
                        "resolution": "4K"
                    }
                }),
            )
            .await;
            assert_ne!(edited.is_error, Some(true), "{edited:?}");
            assert_eq!(
                edited.structured_content.expect("edited Artifact")["mime_type"],
                "image/png"
            );
        }
    }

    let requests = upstream.requests().await;
    // Verify image downloads did NOT carry Authorization headers.
    let download_requests: Vec<_> = requests
        .iter()
        .filter(|r| r.path.starts_with("/oss-result/"))
        .collect();
    assert_eq!(download_requests.len(), 4);
    for req in download_requests {
        assert!(
            !req.headers.contains_key("authorization"),
            "OSS image download must not forward provider credentials"
        );
    }

    let gen_requests: Vec<_> = requests
        .iter()
        .filter(|r| r.path == "/gateway/api/v1/services/aigc/multimodal-generation/generation")
        .collect();
    assert_eq!(gen_requests.len(), 6);
    for req in &gen_requests {
        assert_eq!(
            req.headers["authorization"],
            "Bearer fixture-secret-not-production"
        );
        assert!(!req.body.to_string().contains("stravia://"));
    }
    // qwen-image-3.0-pro clamps 4K 16:9 to 2560*1440.
    assert_eq!(gen_requests[0].body["parameters"]["size"], "2560*1440");
    // Second request omitted aspect_ratio and resolution -> no parameters object.
    assert!(gen_requests[1].body.get("parameters").is_none());
    // Third request (edit) carries ordered reference images before text prompt.
    assert_eq!(
        gen_requests[2].body["input"]["messages"][0]["content"],
        json!([
            {"image": format!("data:image/png;base64,{PNG_BASE64}")},
            {"image": format!("data:image/png;base64,{second_base64}")},
            {"text": "edit both alibaba images"}
        ])
    );
    // Last profile (alibaba-token-plan-cn) uses wan2.7-image-pro text-to-image -> 4K 16:9 = 5120*2880.
    assert_eq!(gen_requests[5].body["model"], "wan2.7-image-pro");
    assert_eq!(gen_requests[5].body["parameters"]["size"], "5120*2880");
    Ok(())
}

#[tokio::test]
async fn pure_image_vendor_stores_real_owned_png_and_cannot_chat() -> anyhow::Result<()> {
    let harness = TestHarness::new().await?;
    install_fixture(&harness.gateway, "capability-pure-image.wasm", false).await?;
    install_fixture(&harness.gateway, "capability-pure-search.wasm", false).await?;
    let upstream = LocalUpstream::start().await?;
    let provider = create_provider(
        &harness.gateway,
        "Pure image Provider",
        "fixture.capability-image",
        &upstream.url,
        "fixture-image",
    )
    .await?;
    let route = create_route(
        &harness.gateway,
        "pure-image-route",
        vec![(&provider, "image-only-model", 10)],
        0,
        stravia_core::db::models::RoutePurpose::ImageGeneration,
    )
    .await?;
    let client = harness.connect().await;
    assert!(
        client
            .list_tools(None)
            .await?
            .tools
            .iter()
            .all(|tool| tool.name != "StraviaGenerate"),
        "disabled platform capability must hide the media tool"
    );

    let search_only_provider = create_provider(
        &harness.gateway,
        "Search-only mixed Target",
        "fixture.capability-search",
        &upstream.url,
        "fixture-search",
    )
    .await?;
    let mixed_route = create_route(
        &harness.gateway,
        "mixed-image-route",
        vec![
            (&provider, "image-only-model", 20),
            (&search_only_provider, "search-only-model", 10),
        ],
        0,
        stravia_core::db::models::RoutePurpose::ImageGeneration,
    )
    .await?;
    harness
        .gateway
        .admin()
        .update_media_generation_config(MediaGenerationConfig {
            image: ImageGenerationConfig { enabled: true },
            speech: Default::default(),
        })
        .await?;
    assert!(
        harness
            .gateway
            .admin()
            .list_eligible_media_generation_routes(
                stravia_core::media_generation::MediaGenerationKind::Image
            )
            .await?
            .iter()
            .all(|candidate| candidate.id != mixed_route.model_id.as_str())
    );

    configure_image_generation(&harness.gateway, &route.model_id).await?;
    assert!(
        client
            .list_tools(None)
            .await?
            .tools
            .iter()
            .any(|tool| tool.name == "StraviaGenerate"),
        "MCP access may use an enabled media tool without transparent injection"
    );
    upstream
        .push_json("/image", StatusCode::OK, image_response())
        .await;

    let generated = call_generate(
        &client,
        &route.model_id,
        json!({
            "type":"image",
            "input":{"prompt":"a controlled one pixel image","aspect_ratio":"1:1","resolution":"1K"}
        }),
    )
    .await;
    assert_ne!(generated.is_error, Some(true), "{generated:?}");
    let output = generated
        .structured_content
        .expect("structured generation result");
    assert_eq!(output["mime_type"], "image/png");
    assert_eq!(output["media"], json!({"width":1,"height":1}));
    let expected_bytes = base64::engine::general_purpose::STANDARD.decode(PNG_BASE64)?;
    assert_eq!(output["size"], expected_bytes.len());
    let reference = output["path"].as_str().expect("Artifact Reference");
    let artifact_id = ArtifactId::from_reference(reference)
        .expect("generated output must be a plain Artifact Reference");
    let store = harness
        .gateway
        .artifact_store()
        .expect("SQLite Gateway Artifact store");
    let owner_reader = store
        .open(&Principal::new(harness.key_id.clone()), &artifact_id)
        .await?;
    assert_eq!(owner_reader.artifact.mime_type, "image/png");
    assert_eq!(owner_reader.artifact.size, expected_bytes.len() as u64);
    assert!(
        store
            .open(&Principal::new("different-principal"), &artifact_id)
            .await
            .is_err(),
        "Artifact identity must not grant cross-Principal access"
    );

    let (_other_id, other_token) = harness.create_key("Different capability owner").await?;
    let other_client = connect_mcp(&harness.endpoint, &other_token).await;
    let calls_before_foreign_reference = upstream.call_count("/image").await;
    let foreign = call_generate(
        &other_client,
        &route.model_id,
        json!({
            "type":"image",
            "input":{"prompt":"attempt a foreign edit","reference_images":[reference]}
        }),
    )
    .await;
    assert_eq!(foreign.is_error, Some(true));
    assert_eq!(
        upstream.call_count("/image").await,
        calls_before_foreign_reference,
        "foreign Artifact references must be rejected before Vendor execution"
    );

    harness
        .gateway
        .admin()
        .update_api_key(
            &harness.key_id,
            serde_json::from_value(json!({"model_ids":[route.id.clone()]}))?,
        )
        .await?;
    let calls_before_chat = upstream.call_count("/image").await;
    let response = reqwest::Client::new()
        .post(harness.endpoint.trim_end_matches("/mcp").to_owned() + "/v1/responses")
        .bearer_auth(&harness.token)
        .json(&json!({"model":route.model_id,"input":"this must not become image generation"}))
        .send()
        .await?;
    assert!(
        !response.status().is_success(),
        "a pure image model must not be admitted as chat inference"
    );
    assert_eq!(upstream.call_count("/image").await, calls_before_chat);
    assert_eq!(upstream.call_count("/infer").await, 0);
    Ok(())
}

#[tokio::test]
async fn model_turn_unsupported_target_fails_over_without_retry_or_health_penalty()
-> anyhow::Result<()> {
    model_turn_guest_input_error("unsupported", true, false).await
}

#[tokio::test]
async fn model_turn_invalid_target_input_remains_terminal() -> anyhow::Result<()> {
    model_turn_guest_input_error("invalid", false, false).await
}

#[tokio::test]
async fn model_turn_unsupported_opaque_conversation_remains_terminal() -> anyhow::Result<()> {
    model_turn_guest_input_error("unsupported", false, true).await
}

async fn model_turn_guest_input_error(
    mode: &str,
    should_fail_over: bool,
    opaque_conversation: bool,
) -> anyhow::Result<()> {
    use stravia_core::thinking::{ThinkingLevelMapping, ThinkingMappingSource};
    use stravia_runtime_contract::thinking::{TargetThinkingControl, ThinkingLevel};

    let harness = TestHarness::new().await?;
    install_fixture(&harness.gateway, "capability-multi.wasm", false).await?;
    let primary_upstream = LocalUpstream::start().await?;
    let fallback_upstream = LocalUpstream::start().await?;
    let primary = create_provider(
        &harness.gateway,
        "Locally incompatible inference",
        "fixture.capability-contract",
        &primary_upstream.url,
        "fixture-multi",
    )
    .await?;
    let fallback = create_provider(
        &harness.gateway,
        "Compatible inference",
        "custom",
        &fallback_upstream.url,
        "openai-compatible",
    )
    .await?;
    let route = create_route(
        &harness.gateway,
        "guest-input-error",
        vec![(&primary, "primary", 20), (&fallback, "fallback", 10)],
        5,
        stravia_core::db::models::RoutePurpose::Inference,
    )
    .await?;
    for (provider, model, efforts) in [
        (&primary, "primary", vec!["low"]),
        (&fallback, "fallback", vec!["low", "high"]),
    ] {
        let detail = harness
            .gateway
            .admin()
            .get_provider_model(&provider.id, model)
            .await?;
        harness
            .gateway
            .admin()
            .update_provider_model(
                &provider.id,
                model,
                stravia_core::provider_models::UpdateProviderModel {
                    revision: detail.revision,
                    changes: std::collections::BTreeMap::from([
                        ("modalities.input".to_string(), json!(["text"])),
                        ("modalities.output".to_string(), json!(["text"])),
                        ("reasoning_efforts".to_string(), json!(efforts)),
                    ]),
                },
            )
            .await?;
    }
    let targets = [(&primary, "primary", 20), (&fallback, "fallback", 10)]
        .into_iter()
        .map(|(provider, model, priority)| CreateTarget {
            provider_id: provider.id.clone(),
            worker_id: None,
            worker_engine_id: None,
            model: model.into(),
            enabled: true,
            priority: Some(priority),
            first_token_timeout_ms: None,
            target_retry_budget: Some(5),
            target_cooldown_ms: Some(60_000),
            max_queue_wait_ms: None,
            config_mode: None,
            thinking_level_map: ThinkingLevel::ALL
                .into_iter()
                .map(|level| ThinkingLevelMapping {
                    level,
                    control: if level == ThinkingLevel::Low
                        || (provider.id == fallback.id && level == ThinkingLevel::High)
                    {
                        TargetThinkingControl::Effort {
                            value: level.as_str().into(),
                        }
                    } else {
                        TargetThinkingControl::Hidden
                    },
                    source: ThinkingMappingSource::Overridden,
                })
                .collect(),
        })
        .collect();
    harness
        .gateway
        .admin()
        .update_model(
            &route.model_id,
            stravia_core::db::models::UpdateRoute {
                targets: Some(targets),
                ..Default::default()
            },
        )
        .await?;
    harness
        .gateway
        .admin()
        .update_api_key(
            &harness.key_id,
            serde_json::from_value(json!({"model_ids":[route.id]}))?,
        )
        .await?;

    // 重复独立请求可暴露错误累计的健康失败；每次仍应恰好尝试一次不适配的首选 Target。
    let request_count = if should_fail_over { 7 } else { 1 };
    let client = reqwest::Client::new();
    for attempt in 1..=request_count {
        primary_upstream
            .push_json(
                "/infer",
                StatusCode::OK,
                json!({"fixture_infer_error": mode}),
            )
            .await;
        fallback_upstream
            .push_json(
                "/v1/chat/completions",
                StatusCode::OK,
                json!({
                    "id": "chatcmpl-compatible",
                    "object": "chat.completion",
                    "created": 1,
                    "model": "fallback",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "compatible Target completed"},
                        "finish_reason": "stop"
                    }],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
                }),
            )
            .await;
        let (path, request) = if opaque_conversation {
            (
                "/v1/responses",
                json!({
                    "model": route.model_id,
                    "input": "Continue the opaque upstream conversation",
                    "conversation": "conversation-not-replayable-on-another-target",
                    "reasoning": {"effort": "high"},
                    "stream": false
                }),
            )
        } else {
            (
                "/v1/chat/completions",
                json!({
                    "model": route.model_id,
                    "messages": [{"role":"user","content":"Use the original high effort on fallback"}],
                    "reasoning_effort": "high",
                    "stream": false
                }),
            )
        };
        let response = client
            .post(harness.endpoint.trim_end_matches("/mcp").to_owned() + path)
            .bearer_auth(&harness.token)
            .json(&request)
            .send()
            .await?;
        let status = response.status();
        let body: Value = response.json().await?;
        assert_eq!(
            primary_upstream.call_count("/infer").await,
            attempt,
            "local incompatibility must neither retry the same Target nor make it unhealthy"
        );
        if should_fail_over {
            let requests = fallback_upstream.requests().await;
            assert!(
                status.is_success(),
                "{status}: {body}; fallback paths: {:?}",
                requests
                    .iter()
                    .map(|request| request.path.as_str())
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                body["choices"][0]["message"]["content"],
                "compatible Target completed"
            );
            assert_eq!(requests.len(), attempt);
            assert_eq!(
                requests.last().unwrap().body["reasoning_effort"],
                "high",
                "fallback must restart from the client's level, not the first Target's low clamp"
            );
        } else {
            assert!(!status.is_success(), "{status}: {body}");
            assert!(
                fallback_upstream.requests().await.is_empty(),
                "terminal input errors must not dispatch any fallback request"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn mixed_capability_channel_keeps_image_only_models_out_of_chat() -> anyhow::Result<()> {
    let harness = TestHarness::new().await?;
    install_fixture(&harness.gateway, "capability-multi.wasm", false).await?;
    let upstream = LocalUpstream::start().await?;
    let provider = create_provider(
        &harness.gateway,
        "Mixed inference and image Provider",
        "fixture.capability-contract",
        &upstream.url,
        "fixture-multi",
    )
    .await?;

    for (model, capabilities, modalities) in [
        (
            "media-image-only",
            json!(["media_image"]),
            json!({"input":["text","image"],"output":["image"]}),
        ),
        (
            "image-output-only",
            json!(["infer", "media_image"]),
            json!({"input":["text","image"],"output":["text","image"]}),
        ),
    ] {
        harness
            .gateway
            .admin()
            .create_manual_provider_model(
                &provider.id,
                model,
                CreateManualProviderModel {
                    metadata: json!({
                        "id": model,
                        "name": model,
                        "capabilities": capabilities,
                        "modalities": modalities,
                    }),
                    template_id: None,
                },
            )
            .await?;
    }
    harness
        .gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "legacy-text-model",
            CreateManualProviderModel {
                metadata: json!({
                    "id":"legacy-text-model",
                    "name":"Legacy text model without an explicit infer label",
                    "modalities":{"input":["text"],"output":["text"]},
                }),
                template_id: None,
            },
        )
        .await?;

    let image_route = create_route(
        &harness.gateway,
        "mixed-channel-image-only",
        vec![(&provider, "media-image-only", 10)],
        0,
        stravia_core::db::models::RoutePurpose::ImageGeneration,
    )
    .await?;
    let failover_route = create_route(
        &harness.gateway,
        "mixed-channel-chat-failover",
        vec![
            (&provider, "image-output-only", 20),
            (&provider, "legacy-text-model", 10),
        ],
        0,
        stravia_core::db::models::RoutePurpose::Inference,
    )
    .await?;
    // The binding was valid when saved; a later specification change makes
    // this target image-only while retaining its original binding.
    let detail = harness
        .gateway
        .admin()
        .get_provider_model(&provider.id, "image-output-only")
        .await?;
    harness
        .gateway
        .admin()
        .update_provider_model(
            &provider.id,
            "image-output-only",
            stravia_core::provider_models::UpdateProviderModel {
                changes: std::collections::BTreeMap::from([(
                    "modalities.output".to_string(),
                    json!(["image"]),
                )]),
                revision: detail.revision,
            },
        )
        .await?;
    harness
        .gateway
        .admin()
        .update_api_key(
            &harness.key_id,
            serde_json::from_value(json!({
                "model_ids":[image_route.id.clone(), failover_route.id.clone()]
            }))?,
        )
        .await?;

    configure_image_generation(&harness.gateway, &image_route.model_id).await?;
    harness
        .gateway
        .admin()
        .set_setting(
            "artifact_settings",
            &json!({
                "client_base_url": harness.endpoint.trim_end_matches("/mcp"),
                "external_signed_downloads": true,
                "file_public_base_url": "https://files.invalid/not-the-client"
            })
            .to_string(),
        )
        .await?;
    upstream
        .push_json("/image", StatusCode::OK, image_response())
        .await;
    let client = harness.connect().await;
    let generated = call_generate(
        &client,
        &image_route.model_id,
        json!({"type":"image","input":{"prompt":"mixed-channel image remains available"}}),
    )
    .await;
    assert_ne!(generated.is_error, Some(true), "{generated:?}");
    assert_eq!(upstream.call_count("/image").await, 1);
    let image = generated
        .structured_content
        .expect("generated image result");
    let download_url = image["download_url"].as_str().expect("image download URL");
    assert!(download_url.starts_with(harness.endpoint.trim_end_matches("/mcp")));
    assert!(image.get("expires_at").is_none());
    let downloaded = reqwest::get(download_url).await?;
    assert_eq!(downloaded.status(), StatusCode::OK);
    assert_eq!(downloaded.headers()["content-type"], "image/png");
    assert_eq!(
        downloaded.bytes().await?.as_ref(),
        base64::engine::general_purpose::STANDARD
            .decode(PNG_BASE64)?
            .as_slice()
    );

    let endpoint = harness.endpoint.trim_end_matches("/mcp").to_owned() + "/v1/responses";
    let rejected = reqwest::Client::new()
        .post(&endpoint)
        .bearer_auth(&harness.token)
        .json(&json!({"model":image_route.model_id,"input":"ordinary chat must be ineligible"}))
        .send()
        .await?;
    let rejected_status = rejected.status();
    let rejected_body = rejected.text().await?;
    assert_eq!(
        rejected_status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{rejected_body}"
    );
    assert_eq!(
        upstream.call_count("/infer").await,
        0,
        "image-only Provider Model must be rejected before network execution"
    );

    upstream
        .push_json(
            "/infer",
            StatusCode::OK,
            infer_response("legacy-chat", "Legacy text inference remains available"),
        )
        .await;
    let chat = reqwest::Client::new()
        .post(endpoint)
        .bearer_auth(&harness.token)
        .json(&json!({"model":failover_route.model_id,"input":"use a genuinely eligible Target"}))
        .send()
        .await?;
    let chat_status = chat.status();
    let chat_body = chat.text().await?;
    assert_eq!(chat_status, StatusCode::OK, "{chat_body}");
    assert!(chat_body.contains("Legacy text inference remains available"));
    assert_eq!(upstream.call_count("/infer").await, 1);
    for base in ["", "file:///invalid-client-base"] {
        // 模拟缺失或损坏的持久配置；管理面正常保存会先拒绝这些值。
        harness
            .gateway
            .storage
            .settings()
            .set(
                "artifact_settings",
                &json!({"client_base_url":base}).to_string(),
            )
            .await?;
        let rejected = call_generate(
            &client,
            &image_route.model_id,
            json!({"type":"image","input":{"prompt":"must not incur a paid call"}}),
        )
        .await;
        assert_eq!(rejected.is_error, Some(true));
        assert_eq!(upstream.call_count("/image").await, 1);
    }

    harness
        .gateway
        .admin()
        .set_setting(
            "artifact_settings",
            &json!({"client_base_url":harness.endpoint.trim_end_matches("/mcp")}).to_string(),
        )
        .await?;
    let (entered, release, responded) = upstream
        .push_barrier("/image", StatusCode::OK, image_response())
        .await;
    let pending = {
        let client = harness.connect().await;
        let image_model = image_route.model_id.clone();
        tokio::spawn(async move {
            call_generate(
                &client,
                &image_model,
                json!({"type":"image","input":{"prompt":"retain this paid image"}}),
            )
            .await
        })
    };
    entered.await?;
    // Configuration changes after admission must not discard an already paid image.
    harness
        .gateway
        .storage
        .settings()
        .set(
            "artifact_settings",
            &json!({"client_base_url":""}).to_string(),
        )
        .await?;
    release.send(()).expect("release image response");
    responded.await?;
    let failed = pending.await?;
    assert_eq!(failed.is_error, Some(true));
    let failed = failed
        .structured_content
        .expect("structured download failure");
    assert_eq!(failed["error"]["code"], "artifact_download_failed");
    let retained =
        ArtifactId::from_reference(failed["artifact"]["path"].as_str().expect("retained image"))?;
    let reader = harness
        .gateway
        .artifact_store()
        .unwrap()
        .open(&Principal::new(harness.key_id.clone()), &retained)
        .await?;
    assert_eq!(reader.artifact.mime_type, "image/png");
    assert_eq!(
        upstream.call_count("/image").await,
        2,
        "issuance failure must not regenerate"
    );
    Ok(())
}

#[tokio::test]
async fn compatible_update_keeps_search_and_image_retries_on_the_pinned_component()
-> anyhow::Result<()> {
    let harness = TestHarness::new().await?;
    install_fixture(&harness.gateway, "capability-multi.wasm", false).await?;
    let upstream = LocalUpstream::start().await?;
    let provider = create_provider(
        &harness.gateway,
        "Pinned retry Provider",
        "fixture.capability-contract",
        &upstream.url,
        "fixture-multi",
    )
    .await?;
    let search_route = create_route(
        &harness.gateway,
        "pinned-retry-search",
        vec![(&provider, "research-model", 10)],
        1,
        stravia_core::db::models::RoutePurpose::WebSearch,
    )
    .await?;
    let image_route = create_route(
        &harness.gateway,
        "pinned-retry-image",
        vec![(&provider, "multi-image", 10)],
        1,
        stravia_core::db::models::RoutePurpose::ImageGeneration,
    )
    .await?;
    configure_external_search(&harness.gateway, &search_route.model_id).await?;
    configure_image_generation(&harness.gateway, &image_route.model_id).await?;
    harness
        .gateway
        .admin()
        .update_api_key(
            &harness.key_id,
            serde_json::from_value(json!({"model_ids":[image_route.id.clone()]}))?,
        )
        .await?;

    let (search_entered, search_release, search_responded) = upstream
        .push_retry_barrier(
            "/search",
            json!({"error":{"message":"retry pinned Search"}}),
            1,
        )
        .await;
    upstream
        .push_json(
            "/search",
            StatusCode::OK,
            search_response("Pinned Search result [sc:fixture-source]"),
        )
        .await;
    let (image_entered, image_release, image_responded) = upstream
        .push_retry_barrier(
            "/image",
            json!({"error":{"message":"retry pinned image"}}),
            1,
        )
        .await;
    upstream
        .push_json("/image", StatusCode::OK, image_response())
        .await;

    let search_task = {
        let gateway = harness.gateway.clone();
        let principal = Principal::new(harness.key_id.clone());
        tokio::spawn(async move {
            terminal_search(
                &gateway,
                principal,
                "compatible update during Search retry",
                None,
                CancellationToken::new(),
            )
            .await
        })
    };
    let image_task = {
        let client = harness.connect().await;
        let image_model = image_route.model_id.clone();
        tokio::spawn(async move {
            call_generate(
                &client,
                &image_model,
                json!({"type":"image","input":{"prompt":"compatible retry image"}}),
            )
            .await
        })
    };
    search_entered.await.expect("Search reached old component");
    image_entered.await.expect("image reached old component");

    let preview = preview_fixture(&harness.gateway, "capability-removed.wasm").await?;
    assert!(!preview.cancels_active_operations);
    assert_eq!(preview.active_operations, 2);
    harness
        .gateway
        .admin()
        .confirm_vendor_plugin(ConfirmPluginUpdate {
            preview_id: preview.id,
            allow_data_discard: false,
        })
        .await?;
    search_release
        .send(())
        .expect("release retryable Search response");
    image_release
        .send(())
        .expect("release retryable image response");
    search_responded.await.expect("Search retry response sent");
    image_responded.await.expect("image retry response sent");

    let search = completed_search(search_task.await?);
    assert!(search.report.answer.contains("Pinned Search result"));
    let image = image_task.await?;
    assert_ne!(image.is_error, Some(true), "{image:?}");
    assert!(
        image
            .structured_content
            .as_ref()
            .is_some_and(|value| value.get("path").is_some())
    );
    assert_eq!(upstream.call_count("/search").await, 2);
    assert_eq!(upstream.call_count("/image").await, 2);
    Ok(())
}

#[tokio::test]
async fn compatible_update_keeps_search_and_image_failover_on_the_supplier_component()
-> anyhow::Result<()> {
    let harness = TestHarness::new().await?;
    install_fixture(&harness.gateway, "capability-multi.wasm", false).await?;
    let primary_upstream = LocalUpstream::start().await?;
    let fallback_upstream = LocalUpstream::start().await?;
    let primary = create_provider(
        &harness.gateway,
        "Pinned supplier primary",
        "fixture.capability-contract",
        &primary_upstream.url,
        "fixture-multi",
    )
    .await?;
    let fallback = create_provider(
        &harness.gateway,
        "Pinned supplier fallback",
        "fixture.capability-contract",
        &fallback_upstream.url,
        "fixture-multi",
    )
    .await?;
    let search_route = create_route(
        &harness.gateway,
        "pinned-supplier-search-failover",
        vec![
            (&primary, "research-model", 20),
            (&fallback, "research-model", 10),
        ],
        0,
        stravia_core::db::models::RoutePurpose::WebSearch,
    )
    .await?;
    let image_route = create_route(
        &harness.gateway,
        "pinned-supplier-image-failover",
        vec![
            (&primary, "multi-image", 20),
            (&fallback, "multi-image", 10),
        ],
        0,
        stravia_core::db::models::RoutePurpose::ImageGeneration,
    )
    .await?;
    configure_external_search(&harness.gateway, &search_route.model_id).await?;
    configure_image_generation(&harness.gateway, &image_route.model_id).await?;
    harness
        .gateway
        .admin()
        .update_api_key(
            &harness.key_id,
            serde_json::from_value(json!({"model_ids":[image_route.id.clone()]}))?,
        )
        .await?;

    let (search_entered, search_release, search_responded) = primary_upstream
        .push_barrier(
            "/search",
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error":{"message":"fail over pinned Search"}}),
        )
        .await;
    fallback_upstream
        .push_json(
            "/search",
            StatusCode::OK,
            search_response("Pinned supplier Search fallback [sc:fixture-source]"),
        )
        .await;
    let (image_entered, image_release, image_responded) = primary_upstream
        .push_barrier(
            "/image",
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error":{"message":"fail over pinned image"}}),
        )
        .await;
    fallback_upstream
        .push_json("/image", StatusCode::OK, image_response())
        .await;

    let search_task = {
        let gateway = harness.gateway.clone();
        let principal = Principal::new(harness.key_id.clone());
        tokio::spawn(async move {
            terminal_search(
                &gateway,
                principal,
                "compatible update during Search failover",
                None,
                CancellationToken::new(),
            )
            .await
        })
    };
    let image_task = {
        let client = harness.connect().await;
        let image_model = image_route.model_id.clone();
        tokio::spawn(async move {
            call_generate(
                &client,
                &image_model,
                json!({"type":"image","input":{"prompt":"compatible failover image"}}),
            )
            .await
        })
    };
    search_entered.await.expect("Search reached primary Target");
    image_entered.await.expect("image reached primary Target");

    let preview = preview_fixture(&harness.gateway, "capability-removed.wasm").await?;
    assert!(!preview.cancels_active_operations);
    assert_eq!(preview.active_operations, 2);
    harness
        .gateway
        .admin()
        .confirm_vendor_plugin(ConfirmPluginUpdate {
            preview_id: preview.id,
            allow_data_discard: false,
        })
        .await?;
    search_release
        .send(())
        .expect("release failed Search primary");
    image_release
        .send(())
        .expect("release failed image primary");
    search_responded.await.expect("Search failure sent");
    image_responded.await.expect("image failure sent");

    let search = completed_search(search_task.await?);
    assert!(
        search
            .report
            .answer
            .contains("Pinned supplier Search fallback")
    );
    let image = image_task.await?;
    assert_ne!(image.is_error, Some(true), "{image:?}");
    assert!(
        image
            .structured_content
            .as_ref()
            .is_some_and(|value| value.get("path").is_some())
    );
    assert_eq!(primary_upstream.call_count("/search").await, 1);
    assert_eq!(fallback_upstream.call_count("/search").await, 1);
    assert_eq!(primary_upstream.call_count("/image").await, 1);
    assert_eq!(fallback_upstream.call_count("/image").await, 1);
    Ok(())
}

#[tokio::test]
async fn incompatible_update_cancels_search_and_image_retry_backoff_without_replay()
-> anyhow::Result<()> {
    let harness = TestHarness::new().await?;
    install_fixture(&harness.gateway, "capability-multi.wasm", false).await?;
    let upstream = LocalUpstream::start().await?;
    let provider = create_provider(
        &harness.gateway,
        "Cancelled retry Provider",
        "fixture.capability-contract",
        &upstream.url,
        "fixture-multi",
    )
    .await?;
    let search_route = create_route(
        &harness.gateway,
        "cancelled-retry-search",
        vec![(&provider, "research-model", 10)],
        1,
        stravia_core::db::models::RoutePurpose::WebSearch,
    )
    .await?;
    let image_route = create_route(
        &harness.gateway,
        "cancelled-retry-image",
        vec![(&provider, "multi-image", 10)],
        1,
        stravia_core::db::models::RoutePurpose::ImageGeneration,
    )
    .await?;
    configure_external_search(&harness.gateway, &search_route.model_id).await?;
    configure_image_generation(&harness.gateway, &image_route.model_id).await?;
    harness
        .gateway
        .admin()
        .update_api_key(
            &harness.key_id,
            serde_json::from_value(json!({"model_ids":[image_route.id.clone()]}))?,
        )
        .await?;

    let (search_entered, search_release, search_responded) = upstream
        .push_retry_barrier(
            "/search",
            json!({"error":{"message":"cancel Search retry backoff"}}),
            2,
        )
        .await;
    upstream
        .push_json(
            "/search",
            StatusCode::OK,
            search_response("Replayed Search must not publish [sc:fixture-source]"),
        )
        .await;
    let (image_entered, image_release, image_responded) = upstream
        .push_retry_barrier(
            "/image",
            json!({"error":{"message":"cancel image retry backoff"}}),
            2,
        )
        .await;
    upstream
        .push_json("/image", StatusCode::OK, image_response())
        .await;

    let search_task = {
        let gateway = harness.gateway.clone();
        let principal = Principal::new(harness.key_id.clone());
        tokio::spawn(async move {
            terminal_search(
                &gateway,
                principal,
                "incompatible update during Search retry backoff",
                None,
                CancellationToken::new(),
            )
            .await
        })
    };
    let image_task = {
        let client = harness.connect().await;
        let image_model = image_route.model_id.clone();
        tokio::spawn(async move {
            call_generate(
                &client,
                &image_model,
                json!({"type":"image","input":{"prompt":"cancelled retry image"}}),
            )
            .await
        })
    };
    search_entered.await.expect("Search reached first attempt");
    image_entered.await.expect("image reached first attempt");
    // Wasm compilation belongs outside the retry window; both operations are
    // already active while their first upstream responses remain blocked.
    let preview = preview_fixture(&harness.gateway, "capability-incompatible.wasm").await?;
    assert!(preview.cancels_active_operations);
    assert_eq!(
        preview.active_operations, 2,
        "both pending capabilities must remain owned by the old Vendor"
    );
    search_release
        .send(())
        .expect("release retryable Search response");
    image_release
        .send(())
        .expect("release retryable image response");
    search_responded.await.expect("Search retry response sent");
    image_responded.await.expect("image retry response sent");
    tokio::task::yield_now().await;

    harness
        .gateway
        .admin()
        .confirm_vendor_plugin(ConfirmPluginUpdate {
            preview_id: preview.id,
            allow_data_discard: true,
        })
        .await?;

    let search = failed_search(search_task.await?);
    assert_eq!(search.code, "cancelled");
    let image = image_task.await?;
    assert_eq!(image.is_error, Some(true));
    assert_eq!(
        image
            .structured_content
            .as_ref()
            .and_then(|value| value.pointer("/error/code"))
            .and_then(Value::as_str),
        Some("cancelled")
    );
    assert!(
        image
            .structured_content
            .as_ref()
            .is_none_or(|value| value.get("path").is_none())
    );
    assert_eq!(
        upstream.call_count("/search").await,
        1,
        "cancelled Search retry must not replay through the new component"
    );
    assert_eq!(
        upstream.call_count("/image").await,
        1,
        "cancelled image retry must not replay through the new component"
    );
    Ok(())
}

#[tokio::test]
async fn compatible_capability_removal_preserves_inflight_result_and_binding() -> anyhow::Result<()>
{
    let harness = TestHarness::new().await?;
    install_fixture(&harness.gateway, "capability-multi.wasm", false).await?;
    let upstream = LocalUpstream::start().await?;
    let provider = create_provider(
        &harness.gateway,
        "Capability removal Provider",
        "fixture.capability-contract",
        &upstream.url,
        "fixture-multi",
    )
    .await?;
    let route = create_route(
        &harness.gateway,
        "capability-removal-search",
        vec![(&provider, "research-model", 10)],
        0,
        stravia_core::db::models::RoutePurpose::WebSearch,
    )
    .await?;
    configure_external_search(&harness.gateway, &route.model_id).await?;
    let (entered, release, responded) = upstream
        .push_barrier(
            "/search",
            StatusCode::OK,
            search_response("Old version result [sc:fixture-source]"),
        )
        .await;
    let inflight = {
        let gateway = harness.gateway.clone();
        let principal = Principal::new(harness.key_id.clone());
        tokio::spawn(async move {
            terminal_search(
                &gateway,
                principal,
                "started before compatible update",
                None,
                CancellationToken::new(),
            )
            .await
        })
    };
    entered
        .await
        .expect("old Search entered controlled upstream");

    let preview = preview_fixture(&harness.gateway, "capability-removed.wasm").await?;
    assert!(!preview.cancels_active_operations);
    assert_eq!(preview.active_operations, 1);
    assert!(preview.affected_bindings.iter().any(|impact| {
        impact.route_id == route.model_id.as_str() && impact.capability == "search"
    }));
    harness
        .gateway
        .admin()
        .confirm_vendor_plugin(ConfirmPluginUpdate {
            preview_id: preview.id,
            allow_data_discard: false,
        })
        .await?;
    release.send(()).expect("release old Search response");
    responded.await.expect("old Search response sent");
    let old_result = completed_search(inflight.await?);
    assert!(old_result.report.answer.contains("Old version result"));

    let config = harness.gateway.admin().get_web_search_config().await?;
    assert!(matches!(
        config.backend.as_ref(),
        Some(WebSearchBackendDraft::External { route_id: Some(id) }) if id.as_str() == route.model_id.as_str()
    ));
    let persisted_route = harness.gateway.admin().get_model(&route.model_id).await?;
    assert_eq!(persisted_route.targets.len(), 1);
    let calls_before_new = upstream.call_count("/search").await;
    failed_search(
        terminal_search(
            &harness.gateway,
            Principal::new(harness.key_id.clone()),
            "started after capability removal",
            None,
            CancellationToken::new(),
        )
        .await,
    );
    assert_eq!(upstream.call_count("/search").await, calls_before_new);
    let summary = harness
        .gateway
        .admin()
        .list_vendor_plugins()
        .await?
        .into_iter()
        .find(|plugin| plugin.vendor_id == "fixture.capability-contract")
        .expect("updated fixture summary");
    assert_eq!(summary.version, "2.0.0");
    assert!(summary.affected_bindings.iter().any(|impact| {
        impact.route_id == route.model_id.as_str() && impact.capability == "search"
    }));
    Ok(())
}

#[tokio::test]
async fn incompatible_update_cancels_late_inference_search_and_image_without_harming_other_vendor()
-> anyhow::Result<()> {
    let harness = TestHarness::new().await?;
    install_fixture(&harness.gateway, "capability-multi.wasm", false).await?;
    install_fixture(&harness.gateway, "capability-pure-search.wasm", false).await?;
    let updating_upstream = LocalUpstream::start().await?;
    let other_upstream = LocalUpstream::start().await?;
    let updating_provider = create_provider(
        &harness.gateway,
        "Updating multi-capability Provider",
        "fixture.capability-contract",
        &updating_upstream.url,
        "fixture-multi",
    )
    .await?;
    let other_provider = create_provider(
        &harness.gateway,
        "Independent search Provider",
        "fixture.capability-search",
        &other_upstream.url,
        "fixture-search",
    )
    .await?;
    let search_route = create_route(
        &harness.gateway,
        "updating-search",
        vec![(&updating_provider, "research-model", 10)],
        0,
        stravia_core::db::models::RoutePurpose::WebSearch,
    )
    .await?;
    let image_route = create_route(
        &harness.gateway,
        "updating-image",
        vec![(&updating_provider, "multi-image", 10)],
        0,
        stravia_core::db::models::RoutePurpose::ImageGeneration,
    )
    .await?;
    let other_route = create_route(
        &harness.gateway,
        "independent-search",
        vec![(&other_provider, "research-model", 10)],
        0,
        stravia_core::db::models::RoutePurpose::WebSearch,
    )
    .await?;
    configure_external_search(&harness.gateway, &search_route.model_id).await?;
    configure_image_generation(&harness.gateway, &image_route.model_id).await?;
    harness
        .gateway
        .admin()
        .update_api_key(
            &harness.key_id,
            serde_json::from_value(json!({"model_ids":[image_route.id.clone()]}))?,
        )
        .await?;

    let (infer_entered, infer_release, infer_responded) = updating_upstream
        .push_barrier(
            "/infer",
            StatusCode::OK,
            infer_response("late-inference", "Late inference must not be published"),
        )
        .await;
    let (search_entered, search_release, search_responded) = updating_upstream
        .push_barrier(
            "/search",
            StatusCode::OK,
            search_response("Late Search report [sc:fixture-source]"),
        )
        .await;
    let (image_entered, image_release, image_responded) = updating_upstream
        .push_barrier("/image", StatusCode::OK, image_response())
        .await;
    let infer_task = {
        let endpoint = harness.endpoint.trim_end_matches("/mcp").to_owned() + "/v1/responses";
        let token = harness.token.clone();
        let route_id = image_route.model_id.clone();
        tokio::spawn(async move {
            let response = reqwest::Client::new()
                .post(endpoint)
                .bearer_auth(token)
                .json(&json!({"model":route_id,"input":"inference interrupted by update"}))
                .send()
                .await?;
            let status = response.status();
            let body = response.text().await?;
            Ok::<_, reqwest::Error>((status, body))
        })
    };
    let search_task = {
        let gateway = harness.gateway.clone();
        let principal = Principal::new(harness.key_id.clone());
        tokio::spawn(async move {
            terminal_search(
                &gateway,
                principal,
                "Search interrupted by incompatible update",
                None,
                CancellationToken::new(),
            )
            .await
        })
    };
    let image_task = {
        let client = harness.connect().await;
        let image_model = image_route.model_id.clone();
        tokio::spawn(async move {
            call_generate(
                &client,
                &image_model,
                json!({"type":"image","input":{"prompt":"late incompatible image"}}),
            )
            .await
        })
    };
    infer_entered
        .await
        .expect("inference reached controlled upstream");
    search_entered
        .await
        .expect("Search reached controlled upstream");
    image_entered
        .await
        .expect("image reached controlled upstream");

    let preview = preview_fixture(&harness.gateway, "capability-incompatible.wasm").await?;
    assert!(preview.cancels_active_operations);
    assert!(preview.active_operations >= 3);
    harness
        .gateway
        .admin()
        .confirm_vendor_plugin(ConfirmPluginUpdate {
            preview_id: preview.id,
            allow_data_discard: true,
        })
        .await?;

    let infer_terminal = infer_task.await??;
    let search_terminal = search_task.await?;
    let image_terminal = image_task.await?;
    let _ = infer_release.send(());
    let _ = search_release.send(());
    let _ = image_release.send(());
    // 连接关闭和仍在上游执行后返回都合法；下面验证两种情形均不能提交旧结果。
    let _ = infer_responded.await;
    let _ = search_responded.await;
    let _ = image_responded.await;
    assert!(!infer_terminal.0.is_success());
    assert!(
        !infer_terminal
            .1
            .contains("Late inference must not be published")
    );
    assert_eq!(failed_search(search_terminal).code, "cancelled");
    assert_eq!(image_terminal.is_error, Some(true));
    assert_eq!(
        image_terminal
            .structured_content
            .as_ref()
            .and_then(|value| value.pointer("/error/code"))
            .and_then(Value::as_str),
        Some("cancelled")
    );
    assert!(
        image_terminal
            .structured_content
            .as_ref()
            .is_none_or(|value| value.get("path").is_none()),
        "cancelled old image bytes must not be published as an Artifact"
    );

    let updated = harness
        .gateway
        .admin()
        .list_vendor_plugins()
        .await?
        .into_iter()
        .find(|plugin| plugin.vendor_id == "fixture.capability-contract")
        .expect("updated multi-capability fixture");
    assert_eq!(updated.version, "3.0.0");

    updating_upstream
        .push_json(
            "/infer",
            StatusCode::OK,
            infer_response("after-reset", "New generation after reset"),
        )
        .await;
    let after_reset = reqwest::Client::new()
        .post(harness.endpoint.trim_end_matches("/mcp").to_owned() + "/v1/responses")
        .bearer_auth(&harness.token)
        .json(&json!({"model":image_route.model_id,"input":"verify reset state"}))
        .send()
        .await?;
    let after_reset_status = after_reset.status();
    let after_reset_body = after_reset.text().await?;
    assert!(after_reset_status.is_success(), "{after_reset_body}");
    assert!(after_reset_body.contains("New generation after reset"));
    let reset_request = updating_upstream
        .requests()
        .await
        .into_iter()
        .rev()
        .find(|request| request.path == "/infer")
        .expect("new inference reached updated fixture");
    assert_eq!(reset_request.state_before.as_deref(), Some("0"));

    let independent = harness
        .gateway
        .admin()
        .list_vendor_plugins()
        .await?
        .into_iter()
        .find(|plugin| plugin.vendor_id == "fixture.capability-search")
        .expect("independent Vendor remains installed");
    assert_eq!(independent.status, "ready");

    configure_external_search(&harness.gateway, &other_route.model_id).await?;
    other_upstream
        .push_json(
            "/search",
            StatusCode::OK,
            search_response("Independent Vendor survived [sc:fixture-source]"),
        )
        .await;
    let independent_result = completed_search(
        terminal_search(
            &harness.gateway,
            Principal::new(harness.key_id.clone()),
            "independent Vendor query",
            None,
            CancellationToken::new(),
        )
        .await,
    );
    assert!(
        independent_result
            .report
            .answer
            .contains("Independent Vendor survived")
    );
    assert_eq!(other_upstream.call_count("/search").await, 1);
    Ok(())
}

#[tokio::test]
async fn newer_builtin_removes_bound_search_and_media_without_confirmation_or_rebinding()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let first = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..GatewayConfig::default()
    })
    .await?;
    let bundled = first
        .admin()
        .list_vendor_plugins()
        .await?
        .into_iter()
        .find(|plugin| plugin.vendor_id == "base")
        .expect("bundled base plugin");
    let previous = install_fixture(&first, "capability-base-older.wasm", false).await?;
    assert_eq!(previous.source, PluginSource::Local);
    assert_eq!(previous.version, "0.0.0");

    let upstream = LocalUpstream::start().await?;
    let provider = first
        .admin()
        .create_provider(CreateProvider {
            name: Some("Previous builtin multi-capability connection".into()),
            source: ProviderSourceInput::Custom {
                vendor: "openai".into(),
                channel: "default".into(),
                protocol: None,
                base_url: upstream.url.clone(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::Fields {
                values: BTreeMap::from([(
                    "api_key".into(),
                    json!("previous-builtin-secret-not-production"),
                )]),
            },
            vendor_options: Default::default(),
            proxy_mode: "none".to_string(),
        })
        .await?;
    let search_route = create_route(
        &first,
        "previous-builtin-search",
        vec![(&provider, "research-model", 10)],
        0,
        stravia_core::db::models::RoutePurpose::WebSearch,
    )
    .await?;
    let image_route = create_route(
        &first,
        "previous-builtin-image",
        vec![(&provider, "fixture-image", 10)],
        0,
        stravia_core::db::models::RoutePurpose::ImageGeneration,
    )
    .await?;
    configure_external_search(&first, &search_route.model_id).await?;
    configure_image_generation(&first, &image_route.model_id).await?;
    let project = first
        .admin()
        .create_project(stravia_core::db::models::CreateProject {
            name: "Previous builtin capability project".into(),
            model_ids: vec![image_route.id.clone().into()],
            ..Default::default()
        })
        .await?;
    let key = first
        .admin()
        .create_api_key(CreateApiKey {
            key: None,
            name: "Previous builtin capability owner".into(),
            project_id: Some(project.id),
            rpm_limit: None,
            expires_at: None,
            transparent_injection_enabled: false,
            spend_limit: None,
        })
        .await?;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let first_endpoint = format!("http://{}/mcp", listener.local_addr()?);
    first
        .admin()
        .set_setting(
            "artifact_settings",
            &json!({"client_base_url":first_endpoint.trim_end_matches("/mcp")}).to_string(),
        )
        .await?;
    let first_router = stravia_core::proxy::server::create_router(first.clone());
    let first_server = tokio::spawn(async move {
        axum::serve(listener, first_router)
            .await
            .expect("serve previous builtin Gateway");
    });

    upstream
        .push_json(
            "/search",
            StatusCode::OK,
            search_response("Previous builtin Search works [sc:fixture-source]"),
        )
        .await;
    let prior_search = completed_search(
        terminal_search(
            &first,
            Principal::new(key.id.clone()),
            "bound before bundled update",
            None,
            CancellationToken::new(),
        )
        .await,
    );
    assert!(
        prior_search
            .report
            .answer
            .contains("Previous builtin Search works")
    );
    upstream
        .push_json("/image", StatusCode::OK, image_response())
        .await;
    let first_client = connect_mcp(&first_endpoint, &key.token).await;
    let prior_image = call_generate(
        &first_client,
        &image_route.model_id,
        json!({"type":"image","input":{"prompt":"bound before bundled update"}}),
    )
    .await;
    assert_ne!(prior_image.is_error, Some(true), "{prior_image:?}");
    drop(first_client);
    first_server.abort();
    let _ = first_server.await;
    drop(first);
    mark_base_as_previous_builtin(directory.path()).await?;

    let restarted = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..GatewayConfig::default()
    })
    .await?;
    let updated = restarted
        .admin()
        .list_vendor_plugins()
        .await?
        .into_iter()
        .find(|plugin| plugin.vendor_id == "base")
        .expect("automatically updated base plugin");
    assert_eq!(updated.source, PluginSource::Builtin);
    assert_eq!(updated.version, bundled.version);
    assert_eq!(updated.status, "ready");
    assert!(updated.pending_update.is_none());
    assert!(updated.affected_bindings.iter().any(|impact| {
        impact.route_id == search_route.model_id.as_str() && impact.capability == "search"
    }));
    assert!(updated.affected_bindings.iter().any(|impact| {
        impact.route_id == image_route.model_id.as_str() && impact.capability == "media_image"
    }));

    let retained_provider = restarted.admin().get_provider(&provider.id).await?;
    assert_eq!(retained_provider.id, provider.id);
    for route in [&search_route, &image_route] {
        let retained = restarted.admin().get_model(&route.model_id).await?;
        assert_eq!(retained.targets.len(), 1);
        assert_eq!(
            retained.targets[0].provider_id().unwrap().as_str(),
            provider.id.as_str()
        );
    }
    let search_config = restarted.admin().get_web_search_config().await?;
    assert!(matches!(
        &search_config.backend,
        Some(WebSearchBackendDraft::External { route_id: Some(id) })
            if id.as_str() == search_route.model_id.as_str()
    ));
    let media_config = restarted.admin().get_media_generation_config().await?;
    assert!(media_config.config.image.enabled);
    assert!(!media_config.validation.image.valid);
    assert_eq!(
        media_config.validation.image.code,
        Some("media_generation_no_eligible_routes")
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let restarted_endpoint = format!("http://{}/mcp", listener.local_addr()?);
    restarted
        .admin()
        .set_setting(
            "artifact_settings",
            &json!({"client_base_url":restarted_endpoint.trim_end_matches("/mcp")}).to_string(),
        )
        .await?;
    let restarted_router = stravia_core::proxy::server::create_router(restarted.clone());
    let restarted_server = tokio::spawn(async move {
        axum::serve(listener, restarted_router)
            .await
            .expect("serve updated builtin Gateway");
    });

    let search_calls = upstream.call_count("/search").await;
    failed_search(
        terminal_search(
            &restarted,
            Principal::new(key.id.clone()),
            "removed builtin Search capability",
            None,
            CancellationToken::new(),
        )
        .await,
    );
    assert_eq!(upstream.call_count("/search").await, search_calls);
    let image_calls = upstream.call_count("/image").await;
    let restarted_client = connect_mcp(&restarted_endpoint, &key.token).await;
    let rejected_image = call_generate(
        &restarted_client,
        &image_route.model_id,
        json!({"type":"image","input":{"prompt":"removed builtin image capability"}}),
    )
    .await;
    assert_eq!(rejected_image.is_error, Some(true));
    assert!(
        rejected_image
            .structured_content
            .as_ref()
            .is_none_or(|value| value.get("path").is_none())
    );
    assert_eq!(upstream.call_count("/image").await, image_calls);
    drop(restarted_client);
    restarted_server.abort();
    let _ = restarted_server.await;
    Ok(())
}

#[tokio::test]
async fn dedicated_profile_wholly_replaces_base_and_never_falls_back_when_its_artifact_is_missing()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..GatewayConfig::default()
    })
    .await?;
    let base_deepseek = gateway.admin().vendor_metadata("deepseek")?;
    assert!(base_deepseek.capabilities.contains(&Capability::Infer));
    assert!(
        base_deepseek
            .channels
            .iter()
            .any(|channel| channel.id == "default")
    );

    let upstream = LocalUpstream::start().await?;
    let preexisting = create_provider(
        &gateway,
        "DeepSeek connection created from base",
        "deepseek",
        &upstream.url,
        "openai-compatible",
    )
    .await?;
    let inference_route = create_route(
        &gateway,
        "deepseek-base-inference",
        vec![(&preexisting, "deepseek-v4", 10)],
        0,
        stravia_core::db::models::RoutePurpose::Inference,
    )
    .await?;
    let project = gateway
        .admin()
        .create_project(stravia_core::db::models::CreateProject {
            name: "Dedicated takeover project".into(),
            model_ids: vec![inference_route.id.clone().into()],
            ..Default::default()
        })
        .await?;
    let key = gateway
        .admin()
        .create_api_key(CreateApiKey {
            key: None,
            name: "Dedicated takeover owner".into(),
            project_id: Some(project.id),
            rpm_limit: None,
            expires_at: None,
            transparent_injection_enabled: false,
            spend_limit: None,
        })
        .await?;

    let dedicated = install_fixture(&gateway, "capability-dedicated-deepseek.wasm", false).await?;
    assert_eq!(dedicated.vendor_id, "deepseek");
    let effective = gateway.admin().vendor_metadata("deepseek")?;
    assert_eq!(effective.catalog_id.as_deref(), Some("deepseek"));
    assert_eq!(
        effective.capabilities,
        std::collections::BTreeSet::from([Capability::Search])
    );
    assert_eq!(
        effective
            .channels
            .iter()
            .map(|channel| channel.id.as_str())
            .collect::<Vec<_>>(),
        ["dedicated"]
    );

    let dedicated_provider = gateway
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "Dedicated DeepSeek search".into(),
            vendor: Some("deepseek".into()),
            protocol: "fixture-deepseek".into(),
            base_url: upstream.url.clone(),
            preset_key: Some("deepseek".into()),
            channel: Some("dedicated".into()),
            models_source: None,
            static_models: None,
            api_key: String::new(),
            adapter_credentials: "{}".into(),
            vendor_options: "{}".into(),
            auth_mode: "apikey".into(),
            proxy_mode: "none".to_string(),
        })
        .await?;
    let search_route = create_route(
        &gateway,
        "deepseek-dedicated-search",
        vec![(&dedicated_provider, "research-model", 10)],
        0,
        stravia_core::db::models::RoutePurpose::WebSearch,
    )
    .await?;
    configure_external_search(&gateway, &search_route.model_id).await?;
    upstream
        .push_json(
            "/search",
            StatusCode::OK,
            search_response("Dedicated profile answered [sc:fixture-source]"),
        )
        .await;
    let searched = completed_search(
        terminal_search(
            &gateway,
            Principal::new(key.id.clone()),
            "prove dedicated auxiliary capability",
            None,
            CancellationToken::new(),
        )
        .await,
    );
    assert!(
        searched
            .report
            .answer
            .contains("Dedicated profile answered")
    );

    let response = stravia_core::proxy::server::create_router(gateway.clone())
        .oneshot(
            Request::post("/v1/responses")
                .header("authorization", format!("Bearer {}", key.token))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"model":inference_route.model_id,"input":"must not fall back to base"})
                        .to_string(),
                ))?,
        )
        .await?;
    let status = response.status();
    let body = to_bytes(response.into_body(), 1024 * 1024).await?;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        String::from_utf8_lossy(&body)
    );
    assert_eq!(
        upstream.requests().await.len(),
        1,
        "missing dedicated inference/channel capability must fail before any base wire request"
    );

    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(DataPaths::new(directory.path()).database()),
        )
        .await?;
    let columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('vendor_plugins')")
            .fetch_all(&pool)
            .await?;
    assert!(!columns.iter().any(|column| column == "component"));
    let digest: String =
        sqlx::query_scalar("SELECT digest FROM vendor_plugins WHERE vendor_id = 'deepseek'")
            .fetch_one(&pool)
            .await?;
    pool.close().await;
    let artifact = DataPaths::new(directory.path())
        .plugins()
        .join("artifacts")
        .join(format!("{digest}.wasm"));
    assert!(
        artifact.is_file(),
        "installed SQL metadata must reference a real artifact file"
    );
    drop(gateway);
    std::fs::remove_file(&artifact)?;

    let restarted = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..GatewayConfig::default()
    })
    .await?;
    let unavailable = restarted
        .admin()
        .list_vendor_plugins()
        .await?
        .into_iter()
        .find(|plugin| plugin.vendor_id == "deepseek")
        .expect("dedicated record remains authoritative");
    assert_eq!(unavailable.status, "unavailable");
    assert!(restarted.admin().vendor_metadata("deepseek").is_err());
    let unaffected = restarted.admin().vendor_metadata("openai")?;
    assert!(unaffected.capabilities.contains(&Capability::Infer));
    assert!(
        unaffected
            .channels
            .iter()
            .any(|channel| channel.id == "default")
    );
    let openai = restarted
        .admin()
        .create_provider(CreateProvider {
            name: Some("Unaffected base OpenAI".into()),
            source: ProviderSourceInput::Custom {
                vendor: "openai".into(),
                channel: "default".into(),
                protocol: Some("openai-compatible".into()),
                base_url: upstream.url.clone(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey {
                value: "unaffected-base-key".into(),
            },
            vendor_options: Default::default(),
            proxy_mode: "none".to_string(),
        })
        .await?;
    let openai_route = create_route(
        &restarted,
        "unaffected-base-inference",
        vec![(&openai, "gpt-test", 10)],
        0,
        stravia_core::db::models::RoutePurpose::Inference,
    )
    .await?;
    let project = restarted
        .admin()
        .create_project(stravia_core::db::models::CreateProject {
            name: "Unaffected base inference project".into(),
            model_ids: vec![openai_route.id.clone().into()],
            ..Default::default()
        })
        .await?;
    let openai_key = restarted
        .admin()
        .create_api_key(CreateApiKey {
            key: None,
            name: "Unaffected base inference owner".into(),
            project_id: Some(project.id),
            rpm_limit: None,
            expires_at: None,
            transparent_injection_enabled: false,
            spend_limit: None,
        })
        .await?;
    upstream
        .push_json(
            "/v1/responses",
            StatusCode::OK,
            stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
                "unaffected-base-response",
                "gpt-test",
                "completed",
                vec![json!({
                    "id":"unaffected-base-message",
                    "type":"message",
                    "role":"assistant",
                    "status":"completed",
                    "content":[{"type":"output_text","text":"base remains usable","annotations":[]}]
                })],
                Value::Null,
                Value::Null,
                json!({
                    "input_tokens":1,"output_tokens":1,"total_tokens":2,
                    "input_tokens_details":{"cached_tokens":0},
                    "output_tokens_details":{"reasoning_tokens":0}
                }),
            ),
        )
        .await;
    let response = stravia_core::proxy::server::create_router(restarted)
        .oneshot(
            Request::post("/v1/responses")
                .header("authorization", format!("Bearer {}", openai_key.token))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"model":openai_route.model_id,"input":"prove base is unaffected"})
                        .to_string(),
                ))?,
        )
        .await?;
    let status = response.status();
    let body = to_bytes(response.into_body(), 1024 * 1024).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert!(String::from_utf8_lossy(&body).contains("base remains usable"));
    Ok(())
}

async fn only_deepseek_card(
    gateway: &Gateway,
) -> anyhow::Result<stravia_core::plugin::ProviderMetadata> {
    let mut cards: Vec<_> = gateway
        .admin()
        .list_selectable_vendor_metadata()
        .await?
        .into_iter()
        .filter(|card| card.descriptor.provider_id == "deepseek")
        .collect();
    anyhow::ensure!(
        cards.len() == 1,
        "expected exactly one deepseek card, got {}",
        cards.len()
    );
    Ok(cards.remove(0))
}

#[tokio::test]
async fn management_metadata_names_the_loaded_plugin_and_returns_to_base_without_touching_connections()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..GatewayConfig::default()
    })
    .await?;
    let saved = create_provider(
        &gateway,
        "DeepSeek connection created from base",
        "deepseek",
        "http://127.0.0.1:1",
        "openai-compatible",
    )
    .await?;
    let base_card = only_deepseek_card(&gateway).await?;
    assert_eq!(base_card.plugin.id, "base");
    assert_eq!(base_card.plugin.name, "Stravia Base Providers");
    assert_eq!(
        base_card.descriptor,
        gateway.admin().vendor_metadata("deepseek")?
    );

    install_fixture(&gateway, "capability-dedicated-deepseek.wasm", false).await?;
    let dedicated_card = only_deepseek_card(&gateway).await?;
    assert_eq!(dedicated_card.plugin.id, "deepseek");
    assert_eq!(
        dedicated_card.plugin.name,
        "Capability Contract (dedicated-deepseek)"
    );
    assert_eq!(dedicated_card.descriptor.provider_id, "deepseek");
    assert_eq!(
        dedicated_card.descriptor.catalog_id.as_deref(),
        Some("deepseek")
    );
    assert_eq!(
        dedicated_card
            .descriptor
            .channels
            .iter()
            .map(|channel| channel.id.as_str())
            .collect::<Vec<_>>(),
        ["dedicated"],
        "a channel that no base channel matches keeps its own card and name"
    );
    assert_eq!(
        dedicated_card.descriptor,
        gateway.admin().vendor_metadata("deepseek")?,
        "runtime resolution reports the raw dedicated profile"
    );

    gateway.admin().uninstall_vendor_plugin("deepseek").await?;
    let restored_card = only_deepseek_card(&gateway).await?;
    assert_eq!(restored_card, base_card);
    assert_eq!(
        restored_card.descriptor,
        gateway.admin().vendor_metadata("deepseek")?
    );

    let retained = gateway.admin().get_provider(&saved.id).await?;
    assert_eq!(retained.vendor.as_deref(), Some("deepseek"));
    assert_eq!(retained.channel.as_deref(), Some("default"));
    assert_eq!(retained.protocol, "openai-compatible");
    Ok(())
}

#[tokio::test]
async fn manually_installed_codex_component_reuses_one_connection_for_search_and_image()
-> anyhow::Result<()> {
    let harness = TestHarness::new().await?;
    install_distributed_vendor_plugin(&harness.gateway, "openai-codex").await?;
    let descriptor = harness
        .gateway
        .admin()
        .list_vendor_metadata()
        .await?
        .into_iter()
        .map(|card| card.descriptor)
        .find(|descriptor| descriptor.provider_id == "openai-codex")
        .expect("manually installed OpenAI Codex provider profile");
    let codex = descriptor
        .channels
        .iter()
        .find(|channel| channel.id == "codex")
        .expect("Codex channel");
    assert!(codex.capabilities.contains(&Capability::Infer));
    assert!(codex.capabilities.contains(&Capability::Search));
    assert!(codex.capabilities.contains(&Capability::MediaImage));

    let upstream = LocalUpstream::start().await?;
    let provider = harness
        .gateway
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "Local Codex component".into(),
            vendor: Some("openai-codex".into()),
            protocol: "open-responses".into(),
            base_url: upstream.url.clone(),
            preset_key: Some("openai".into()),
            channel: Some("codex".into()),
            models_source: None,
            static_models: Some("gpt-5.4".into()),
            api_key: String::new(),
            adapter_credentials: "{}".into(),
            vendor_options: "{}".into(),
            auth_mode: "oauth".into(),
            proxy_mode: "none".to_string(),
        })
        .await?;
    harness
        .gateway
        .storage
        .oauth_credentials()
        .upsert(
            &provider.id,
            UpsertOAuthCredential {
                driver_key: "openai-codex".into(),
                scheme: "oauth_auth_code_pkce".into(),
                access_token: "controlled-codex-token-not-production".into(),
                resource_url: Some(upstream.url.clone()),
                ..UpsertOAuthCredential::default()
            },
        )
        .await?;
    // Static IDs do not prove hosted image support; declare the fixture's
    // capabilities explicitly instead of relying on model-name inference.
    harness
        .gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "gpt-5.4",
            CreateManualProviderModel {
                metadata: json!({
                    "id": "gpt-5.4",
                    "name": "GPT-5.4",
                    "capabilities": ["infer", "search", "media_image"],
                    "modalities": {"input": ["text", "image"], "output": ["text", "image"]},
                    "limit": {"context": 272000, "output": 128000},
                    "cost": {"input": 2.5, "output": 15.0}
                }),
                template_id: None,
            },
        )
        .await?;
    let route = create_route(
        &harness.gateway,
        "codex-multi-capability",
        vec![(&provider, "gpt-5.4", 10)],
        0,
        stravia_core::db::models::RoutePurpose::Inference,
    )
    .await?;
    let search_route = create_route(
        &harness.gateway,
        "codex-search-capability",
        vec![(&provider, "gpt-5.4", 10)],
        0,
        stravia_core::db::models::RoutePurpose::WebSearch,
    )
    .await?;
    let image_route = create_route(
        &harness.gateway,
        "codex-image-capability",
        vec![(&provider, "gpt-5.4", 10)],
        0,
        stravia_core::db::models::RoutePurpose::ImageGeneration,
    )
    .await?;
    configure_external_search(&harness.gateway, &search_route.model_id).await?;
    configure_image_generation(&harness.gateway, &image_route.model_id).await?;
    harness
        .gateway
        .admin()
        .update_api_key(
            &harness.key_id,
            serde_json::from_value(json!({"model_ids":[route.id.clone()]}))?,
        )
        .await?;

    upstream
        .push_responses_stream(
            stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
                "resp_infer_fixture", "gpt-5.4", "completed",
                vec![json!({
                    "id":"msg_infer_fixture","type":"message","role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":"Codex inference completed","annotations":[]}]
                })],
                Value::Null,
                Value::Null,
                json!({
                    "input_tokens":2,"input_tokens_details":{"cached_tokens":0},
                    "output_tokens":3,"output_tokens_details":{"reasoning_tokens":0},
                    "total_tokens":5
                }),
            ),
        )
        .await;
    let turn_context = json!({
        "installation_id":"spoofed-installation",
        "session_id":"spoofed-session",
        "thread_id":"spoofed-thread",
        "window_id":"spoofed-window",
        "turn_id":"spoofed-turn",
        "custom_hint":"native-consumer-context"
    })
    .to_string();
    let declared_headers = [
        ("X-CODEX-BETA-FEATURES", "native-beta"),
        ("X-CODEX-INSTALLATION-ID", "client-installation"),
        ("X-CODEX-TURN-METADATA", turn_context.as_str()),
        ("X-CODEX-TURN-STATE", "native-turn-state"),
        ("X-CODEX-WINDOW-ID", "raw-window"),
    ];
    let mut infer_request = reqwest::Client::new()
        .post(harness.endpoint.trim_end_matches("/mcp").to_owned() + "/v1/responses")
        .bearer_auth(&harness.token)
        .header("cookie", "client-session=never-upstream")
        .header("idempotency-key", "public-client-request")
        .header("x-session-id", "shared-client-session")
        .header("session_id", "lower-priority-client-session")
        .header("x-client-request-id", "independent-request-correlation")
        .header("x-undeclared-plugin-context", "never-upstream");
    for (name, value) in &declared_headers {
        infer_request = infer_request.header(*name, *value);
    }
    let inferred = infer_request
        .json(&json!({
            "model":route.model_id,
            "input":"Codex inference through Wasm",
            "temperature":0.2,
            "top_p":0.9,
            "max_output_tokens":256,
            "parallel_tool_calls":false,
            "metadata":{"verification":"canonical-final"},
            "prompt_cache_key":"canonical-final-smoke",
            "prompt_cache_retention":"24h",
            "store":false
        }))
        .send()
        .await?;
    let infer_status = inferred.status();
    let infer_body: Value = inferred.json().await?;
    assert!(infer_status.is_success(), "{infer_body}");
    assert!(
        infer_body["output"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| {
                item["content"].as_array().is_some_and(|content| {
                    content
                        .iter()
                        .any(|part| part["text"] == "Codex inference completed")
                })
            }))
    );

    upstream
        .push_responses_stream(
            stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
                "resp_child_fixture", "gpt-5.4", "completed",
                vec![json!({
                    "id":"msg_child_fixture","type":"message","role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":"Follow-up retained full history","annotations":[]}]
                })],
                Value::Null,
                Value::Null,
                json!({
                    "input_tokens":8,"input_tokens_details":{"cached_tokens":0},
                    "output_tokens":4,"output_tokens_details":{"reasoning_tokens":0},
                    "total_tokens":12
                }),
            ),
        )
        .await;
    let child = reqwest::Client::new()
        .post(harness.endpoint.trim_end_matches("/mcp").to_owned() + "/v1/responses")
        .bearer_auth(&harness.token)
        .header("x-session-id", "shared-client-session")
        .header("x-client-request-id", "child-request-correlation")
        .json(&json!({
            "model":route.model_id,
            "previous_response_id":infer_body["id"],
            "input":"Continue the prior Codex exchange",
            "store":false
        }))
        .send()
        .await?;
    let child_status = child.status();
    let child_body: Value = child.json().await?;
    assert!(child_status.is_success(), "{child_body}");
    assert!(child_body["output"].as_array().is_some_and(|items| {
        items.iter().any(|item| {
            item["content"].as_array().is_some_and(|content| {
                content
                    .iter()
                    .any(|part| part["text"] == "Follow-up retained full history")
            })
        })
    }));

    upstream
        .push_responses_stream(json!({
            "id":"resp_search_fixture",
            "status":"completed",
            "output":[{
                "type":"message",
                "role":"assistant",
                "content":[{
                    "type":"output_text",
                    "text":"Verified",
                    "annotations":[{
                        "type":"url_citation",
                        "start_index":0,
                        "end_index":8,
                        "url":SOURCE_URL,
                        "title":"Verified source"
                    }]
                }]
            }, {"type":"web_search_call","id":"search_fixture","status":"completed"}],
            "usage":{"input_tokens":3,"output_tokens":5,"total_tokens":8}
        }))
        .await;
    let searched = completed_search(
        terminal_search(
            &harness.gateway,
            Principal::new(harness.key_id.clone()),
            "Codex hosted search through Wasm",
            None,
            CancellationToken::new(),
        )
        .await,
    );
    assert!(searched.report.answer.contains("Verified"));
    assert_eq!(searched.report.sources[0].url, SOURCE_URL);

    upstream
        .push_json(
            "/images/generations",
            StatusCode::OK,
            json!({
                "created": 1796832188,
                "background": "opaque",
                "data": [{
                    "b64_json": PNG_BASE64,
                    "generation_id": "image_fixture"
                }],
                "model": "gpt-5.4",
                "output_format": "png",
                "quality": "auto",
                "size": "auto",
                "usage": {"input_tokens": 4, "output_tokens": 6, "total_tokens": 10}
            }),
        )
        .await;
    let client = harness.connect().await;
    let generated = call_generate(
        &client,
        &image_route.model_id,
        json!({"type":"image","input":{"prompt":"Codex hosted image"}}),
    )
    .await;
    assert_ne!(generated.is_error, Some(true), "{generated:?}");
    let image = generated.structured_content.expect("Codex image result");
    assert_eq!(image["mime_type"], "image/png");
    assert_eq!(image["media"], json!({"width":1,"height":1}));
    let reference = image["path"]
        .as_str()
        .expect("Codex output Artifact Reference")
        .to_owned();

    upstream
        .push_json(
            "/images/edits",
            StatusCode::OK,
            json!({
                "created": 1796832189,
                "background": "opaque",
                "data": [{
                    "b64_json": PNG_BASE64,
                    "generation_id": "image_edit_fixture"
                }],
                "model": "gpt-5.4",
                "output_format": "png",
                "quality": "auto",
                "size": "auto",
                "usage": {"input_tokens": 7, "output_tokens": 6, "total_tokens": 13}
            }),
        )
        .await;
    let edited = call_generate(
        &client,
        &image_route.model_id,
        json!({
            "type":"image",
            "input":{"prompt":"Edit the owned Codex image","reference_images":[reference]}
        }),
    )
    .await;
    assert_ne!(edited.is_error, Some(true), "{edited:?}");
    assert_eq!(
        edited.structured_content.expect("Codex edited image")["mime_type"],
        "image/png"
    );

    let (_, other_token) = harness.create_key("Isolated Codex consumer").await?;
    upstream
        .push_responses_stream(
            stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
                "resp_isolated_fixture", "gpt-5.4", "completed",
                vec![json!({
                    "id":"msg_isolated_fixture","type":"message","role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":"Isolated consumer completed","annotations":[]}]
                })],
                Value::Null,
                Value::Null,
                json!({
                    "input_tokens":2,"input_tokens_details":{"cached_tokens":0},
                    "output_tokens":3,"output_tokens_details":{"reasoning_tokens":0},
                    "total_tokens":5
                }),
            ),
        )
        .await;
    let isolated = reqwest::Client::new()
        .post(harness.endpoint.trim_end_matches("/mcp").to_owned() + "/v1/responses")
        .bearer_auth(&other_token)
        .header("x-session-id", "shared-client-session")
        .header("session_id", "lower-priority-client-session")
        .header("x-client-request-id", "other-request-correlation")
        .json(&json!({"model":route.model_id,"input":"Isolated Codex consumer"}))
        .send()
        .await?;
    let isolated_status = isolated.status();
    let isolated_body: Value = isolated.json().await?;
    assert!(isolated_status.is_success(), "{isolated_body}");
    assert!(isolated_body["output"].as_array().is_some_and(|items| {
        items.iter().any(|item| {
            item["content"].as_array().is_some_and(|content| {
                content
                    .iter()
                    .any(|part| part["text"] == "Isolated consumer completed")
            })
        })
    }));

    let requests = upstream.requests().await;
    assert_eq!(requests.len(), 6);
    let paths: Vec<&str> = requests
        .iter()
        .map(|request| request.path.as_str())
        .collect();
    assert_eq!(
        paths,
        [
            "/responses",
            "/responses",
            "/responses",
            "/images/generations",
            "/images/edits",
            "/responses",
        ]
    );
    let spoofed = [
        "shared-client-session",
        "lower-priority-client-session",
        "spoofed-session",
        "spoofed-thread",
        "raw-window",
        "spoofed-window",
    ];
    let mut turn_ids = Vec::with_capacity(requests.len());
    for request in &requests {
        let turn: Value = serde_json::from_str(request.headers["x-codex-turn-metadata"].to_str()?)?;
        for field in ["session_id", "thread_id", "window_id"] {
            let identity = turn[field].as_str().expect("turn metadata identity");
            assert!(!spoofed.contains(&identity));
        }
        let turn_id = turn["turn_id"].as_str().expect("turn_id").to_owned();
        assert_ne!(turn_id, "spoofed-turn");
        assert!(turn.get("custom_hint").is_none());
        if request.path == "/responses" {
            for (header, key) in [
                ("session-id", "session_id"),
                ("thread-id", "thread_id"),
                ("x-codex-window-id", "x-codex-window-id"),
                ("x-codex-turn-metadata", "x-codex-turn-metadata"),
            ] {
                let identity = request.headers[header].to_str()?;
                assert_eq!(request.body["client_metadata"][key], identity);
                assert!(!spoofed.contains(&identity));
            }
            assert_eq!(
                turn["session_id"],
                request.body["client_metadata"]["session_id"]
            );
            assert_eq!(
                turn["thread_id"],
                request.body["client_metadata"]["thread_id"]
            );
            assert_eq!(
                turn["window_id"],
                request.body["client_metadata"]["x-codex-window-id"]
            );
            assert_eq!(turn["turn_id"], request.body["client_metadata"]["turn_id"]);
        } else {
            assert_eq!(
                request.headers["x-codex-image-turn-id"].to_str()?,
                turn_id.as_str()
            );
        }
        turn_ids.push(turn_id);
        assert!(!request.headers.contains_key("session_id"));
        assert!(!request.headers.contains_key("x-session-id"));
        assert!(!request.headers.contains_key("idempotency-key"));
    }
    let infer_turn: Value =
        serde_json::from_str(requests[0].headers["x-codex-turn-metadata"].to_str()?)?;
    // 0.172.0 只在 client_metadata 与 turn metadata 中携带 installation ID，不再发送同名请求头。
    let installation_id = requests[0].body["client_metadata"]["x-codex-installation-id"]
        .as_str()
        .expect("installation ID in client_metadata")
        .to_owned();
    uuid::Uuid::parse_str(&installation_id)?;
    assert_ne!(installation_id, "client-installation");
    assert_eq!(infer_turn["installation_id"], installation_id);
    assert!(infer_turn.get("custom_hint").is_none());
    for request in &requests {
        let turn: Value = serde_json::from_str(request.headers["x-codex-turn-metadata"].to_str()?)?;
        assert_eq!(turn["installation_id"], installation_id);
        assert!(!request.headers.contains_key("x-codex-installation-id"));
        if request.path == "/responses" {
            assert_eq!(
                request.body["client_metadata"]["x-codex-installation-id"],
                installation_id
            );
            assert_eq!(
                request
                    .headers
                    .get("x-codex-beta-features")
                    .and_then(|value| value.to_str().ok()),
                Some("remote_compaction_v2"),
                "client beta features never reach upstream"
            );
            assert_ne!(
                request
                    .headers
                    .get("x-codex-turn-state")
                    .and_then(|value| value.to_str().ok()),
                Some("native-turn-state")
            );
        }
    }
    for header in ["session-id", "thread-id", "x-codex-window-id"] {
        assert_eq!(
            requests[0].headers[header], requests[1].headers[header],
            "HTTP continuation retains the same principal-scoped session"
        );
        assert_ne!(requests[0].headers[header], requests[5].headers[header]);
    }
    for (index, turn_id) in turn_ids.iter().enumerate() {
        for earlier in &turn_ids[..index] {
            assert_ne!(turn_id, earlier);
        }
    }
    assert_eq!(
        requests[0]
            .headers
            .get("authorization")
            .and_then(|value| value.to_str().ok()),
        Some("Bearer controlled-codex-token-not-production"),
    );
    assert!(!requests[0].headers.contains_key("cookie"));
    assert!(
        !requests[0]
            .headers
            .contains_key("x-undeclared-plugin-context")
    );
    assert_eq!(requests[0].body["model"], "gpt-5.4");
    for unsupported in [
        "metadata",
        "prompt_cache_retention",
        "temperature",
        "top_p",
        "max_output_tokens",
    ] {
        assert!(
            requests[0].body.get(unsupported).is_none(),
            "unsupported native control: {unsupported}"
        );
    }
    assert_eq!(requests[0].body["parallel_tool_calls"], false);
    assert_eq!(
        requests[0].body["prompt_cache_key"],
        "canonical-final-smoke"
    );
    assert!(requests[1].body.get("previous_response_id").is_none());
    let child_history = requests[1].body["input"].as_array().expect("full history");
    for text in [
        "Codex inference through Wasm",
        "Codex inference completed",
        "Continue the prior Codex exchange",
    ] {
        assert!(
            child_history.iter().any(|item| {
                item["content"]
                    .as_array()
                    .is_some_and(|content| content.iter().any(|part| part["text"] == text))
            }),
            "missing HTTP continuation history: {text}"
        );
    }
    assert_eq!(requests[2].body["model"], "gpt-5.4");
    assert!(
        requests[2].body["tools"]
            .as_array()
            .is_some_and(|tools| { tools.iter().any(|tool| tool["type"] == "web_search") })
    );
    assert_eq!(requests[3].body["model"], "gpt-5.4");
    assert_eq!(requests[3].body["prompt"], "Codex hosted image");
    assert_eq!(requests[3].body["background"], "opaque");
    assert_eq!(requests[3].body["size"], "auto");
    assert_eq!(requests[3].body["quality"], "auto");
    assert!(requests[3].body.get("images").is_none());
    assert_eq!(requests[4].body["model"], "gpt-5.4");
    assert_eq!(requests[4].body["prompt"], "Edit the owned Codex image");
    assert_eq!(requests[4].body["background"], "opaque");
    assert_eq!(
        requests[4].body["images"],
        json!([{"image_url": format!("data:image/png;base64,{PNG_BASE64}")}])
    );
    Ok(())
}

struct CodexContinuationUpstream {
    url: String,
    state: Arc<CodexContinuationState>,
    task: tokio::task::JoinHandle<()>,
}

struct CodexContinuationState {
    handshakes: Mutex<Vec<HeaderMap>>,
    frames: Mutex<Vec<(usize, Value)>>,
    shutdown: tokio::sync::watch::Sender<bool>,
}

impl Drop for CodexContinuationUpstream {
    fn drop(&mut self) {
        self.state.shutdown.send_replace(true);
        self.task.abort();
    }
}

impl CodexContinuationUpstream {
    async fn start() -> anyhow::Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let (shutdown, _) = tokio::sync::watch::channel(false);
        let state = Arc::new(CodexContinuationState {
            handshakes: Mutex::new(Vec::new()),
            frames: Mutex::new(Vec::new()),
            shutdown,
        });
        let app = Router::new()
            .route(
                "/responses",
                axum::routing::get(codex_continuation_websocket),
            )
            .with_state(Arc::clone(&state));
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve local Codex continuation upstream");
        });
        Ok(Self {
            url: format!("http://{address}"),
            state,
            task,
        })
    }
}

async fn codex_continuation_websocket(
    State(state): State<Arc<CodexContinuationState>>,
    headers: HeaderMap,
    upgrade: axum::extract::ws::WebSocketUpgrade,
) -> impl IntoResponse {
    let socket = {
        let mut handshakes = state.handshakes.lock().await;
        let socket = handshakes.len();
        handshakes.push(headers);
        socket
    };
    let mut shutdown = state.shutdown.subscribe();
    upgrade.on_upgrade(move |mut websocket| async move {
        loop {
            let message = tokio::select! {
                _ = shutdown.changed() => break,
                message = websocket.recv() => message,
            };
            let Some(Ok(axum::extract::ws::Message::Text(text))) = message else {
                break;
            };
            let frame: Value = serde_json::from_str(&text).expect("Codex response.create JSON");
            let ordinal = {
                let mut frames = state.frames.lock().await;
                let ordinal = frames.len();
                frames.push((socket, frame));
                ordinal
            };
            // Accept full replays too: the regression must detect lost reuse even when
            // the host's fallback still produces a successful public response.
            let output = if ordinal < 2 {
                json!({
                    "id":format!("fc_codex_{ordinal}"), "type":"function_call",
                    "status":"completed", "call_id":format!("call_codex_{ordinal}"),
                    "name":"lookup", "arguments":format!("{{\"step\":{ordinal}}}")
                })
            } else {
                json!({
                    "id":"msg_codex_final", "type":"message", "role":"assistant",
                    "status":"completed", "content":[{
                        "type":"output_text", "text":"Both tool results received", "annotations":[]
                    }]
                })
            };
            let completed =
                stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
                    &format!("resp_codex_{ordinal}"), "gpt-5.4", "completed",
                    vec![output.clone()], Value::Null, Value::Null,
                    json!({"input_tokens":2,"output_tokens":3,"total_tokens":5,
                        "input_tokens_details":{"cached_tokens":0},
                        "output_tokens_details":{"reasoning_tokens":0}}),
                );
            let mut created = completed.clone();
            created["status"] = json!("in_progress");
            created["output"] = json!([]);
            created["usage"] = Value::Null;
            let mut added = output.clone();
            added["status"] = json!("in_progress");
            let mut events = vec![json!({"type":"response.created","response":created})];
            if output["type"] == "function_call" {
                added["arguments"] = json!("");
                events.push(json!({"type":"response.output_item.added","output_index":0,"item":added}));
                events.push(json!({"type":"response.function_call_arguments.delta",
                    "output_index":0,"item_id":output["id"],"delta":output["arguments"]}));
                events.push(json!({"type":"response.function_call_arguments.done",
                    "output_index":0,"item_id":output["id"],"arguments":output["arguments"]}));
            } else {
                added["content"] = json!([]);
                events.push(json!({"type":"response.output_item.added","output_index":0,"item":added}));
                let part = &output["content"][0];
                let mut empty_part = part.clone();
                empty_part["text"] = json!("");
                events.push(json!({"type":"response.content_part.added","output_index":0,
                    "content_index":0,"item_id":output["id"],"part":empty_part}));
                events.push(json!({"type":"response.output_text.delta","output_index":0,
                    "content_index":0,"item_id":output["id"],"delta":part["text"]}));
                events.push(json!({"type":"response.output_text.done","output_index":0,
                    "content_index":0,"item_id":output["id"],"text":part["text"]}));
                events.push(json!({"type":"response.content_part.done","output_index":0,
                    "content_index":0,"item_id":output["id"],"part":part}));
            }
            events.push(json!({"type":"response.output_item.done","output_index":0,"item":output}));
            events.push(json!({"type":"response.completed","response":completed}));
            for (sequence, mut event) in events.into_iter().enumerate() {
                event["sequence_number"] = sequence.into();
                if websocket.send(axum::extract::ws::Message::Text(event.to_string().into())).await.is_err() {
                    return;
                }
            }
        }
    })
}

#[tokio::test]
async fn manually_installed_codex_component_continues_client_tool_results_on_one_websocket()
-> anyhow::Result<()> {
    let harness = TestHarness::new().await?;
    install_distributed_vendor_plugin(&harness.gateway, "openai-codex").await?;
    let upstream = CodexContinuationUpstream::start().await?;
    let provider = harness.gateway.storage.providers().create(CreateProviderRecord {
        name: "Local Codex tool continuation".into(),
        vendor: Some("openai-codex".into()),
        protocol: "open-responses".into(),
        base_url: upstream.url.clone(),
        preset_key: Some("openai".into()),
        channel: Some("codex".into()),
        models_source: None,
        static_models: Some("gpt-5.4".into()),
        api_key: String::new(),
        adapter_credentials: "{}".into(),
        vendor_options: json!({
            "websocket_url":format!("{}/responses", upstream.url.replacen("http://", "ws://", 1))
        }).to_string(),
        auth_mode: "oauth".into(),
        proxy_mode: "none".to_string(),
    }).await?;
    harness
        .gateway
        .storage
        .oauth_credentials()
        .upsert(
            &provider.id,
            UpsertOAuthCredential {
                driver_key: "openai-codex".into(),
                scheme: "oauth_auth_code_pkce".into(),
                access_token: "controlled-codex-continuation-token".into(),
                resource_url: Some(upstream.url.clone()),
                ..UpsertOAuthCredential::default()
            },
        )
        .await?;
    seed_provider_scope(
        &harness.gateway.config.data_dir,
        "openai",
        br#"{
        "gpt-5.4": {
            "id":"gpt-5.4", "name":"GPT-5.4", "tool_call":true,
            "modalities":{"input":["text"],"output":["text"]},
            "limit":{"context":272000,"output":128000},
            "cost":{"input":2.5,"output":15.0}
        }
    }"#,
    )?;
    harness
        .gateway
        .admin()
        .sync_provider_models(&provider.id)
        .await?;
    let route = create_route(
        &harness.gateway,
        "codex-client-tool-continuation",
        vec![(&provider, "gpt-5.4", 10)],
        0,
        stravia_core::db::models::RoutePurpose::Inference,
    )
    .await?;
    harness
        .gateway
        .admin()
        .update_api_key(
            &harness.key_id,
            serde_json::from_value(json!({"model_ids":[route.id.clone()]}))?,
        )
        .await?;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;
    let mut history = vec![json!({"role":"user","content":"Look up both steps, then summarize."})];
    let mut tool_results = Vec::new();
    let follow_up = "Now give a short follow-up.";
    for turn in 0..4 {
        let response = client
            .post(harness.endpoint.trim_end_matches("/mcp").to_owned() + "/v1/responses")
            .bearer_auth(&harness.token)
            .header("x-session-id", "codex-client-tool-session")
            .header("x-client-request-id", format!("codex-tool-request-{turn}"))
            .header(
                "x-codex-turn-metadata",
                json!({"turn_id":format!("client-turn-{turn}")}).to_string(),
            )
            .json(&json!({
                "model":route.model_id, "store":false,
                "prompt_cache_key":"codex-client-tool-session", "input":history,
                "tools":[{"type":"function","name":"lookup","description":"Look up one step",
                    "parameters":{"type":"object","properties":{"step":{"type":"integer"}},
                        "required":["step"],"additionalProperties":false},"strict":true}]
            }))
            .send()
            .await?;
        let status = response.status();
        let body: Value = response.json().await?;
        assert_eq!(status, StatusCode::OK, "turn {turn}: {body}");
        let output = body["output"].as_array().expect("Responses output");
        if turn < 2 {
            let call = output
                .iter()
                .find(|item| item["type"] == "function_call")
                .expect("client tool call");
            assert_eq!(call["name"], "lookup");
            assert_eq!(call["call_id"], format!("call_codex_{turn}"));
            assert_eq!(
                serde_json::from_str::<Value>(call["arguments"].as_str().expect("tool arguments"))?,
                json!({"step":turn})
            );
            history.extend(output.iter().cloned());
            let result = json!({"type":"function_call_output","call_id":call["call_id"],
                "output":format!("step {turn} result")});
            history.push(result.clone());
            tool_results.push(result);
        } else {
            assert_eq!(
                output[0]["content"][0]["text"],
                "Both tool results received"
            );
            if turn == 2 {
                history.extend(output.iter().cloned());
                history.push(json!({"role":"user","content":follow_up}));
            }
        }
    }

    let frames = upstream.state.frames.lock().await;
    let handshakes = upstream.state.handshakes.lock().await;
    assert_eq!(
        frames.len(),
        4,
        "one response.create per public turn: {frames:?}"
    );
    assert_eq!(
        handshakes.len(),
        1,
        "all client tool turns reuse one socket: {handshakes:?}"
    );
    assert_eq!(
        handshakes[0]["authorization"],
        "Bearer controlled-codex-continuation-token"
    );
    assert!(!handshakes[0].contains_key("x-codex-turn-state"));
    for (turn, (socket, frame)) in frames.iter().enumerate() {
        assert_eq!(*socket, 0);
        assert_eq!(frame["type"], "response.create");
        let metadata = &frame["client_metadata"];
        for (header, key) in [("session-id", "session_id"), ("thread-id", "thread_id")] {
            assert_eq!(metadata[key], handshakes[0][header].to_str()?);
        }
        let context: Value = serde_json::from_str(
            metadata["x-codex-turn-metadata"]
                .as_str()
                .expect("per-frame Codex turn context"),
        )?;
        uuid::Uuid::parse_str(metadata["turn_id"].as_str().expect("native turn UUID"))?;
        assert_eq!(context["turn_id"], metadata["turn_id"]);
        assert_eq!(
            metadata["session_id"],
            frames[0].1["client_metadata"]["session_id"]
        );
        if turn < 3 {
            assert_eq!(
                metadata["turn_id"], frames[0].1["client_metadata"]["turn_id"],
                "tool continuations retain the logical user turn"
            );
        } else {
            assert_ne!(
                metadata["turn_id"], frames[0].1["client_metadata"]["turn_id"],
                "a new user prompt changes turn metadata on the same socket"
            );
        }
        if turn == 0 {
            assert!(frame.get("previous_response_id").is_none_or(Value::is_null));
        } else {
            assert_eq!(
                frame["previous_response_id"],
                format!("resp_codex_{}", turn - 1)
            );
            if turn < 3 {
                assert_eq!(
                    frame["input"],
                    json!([tool_results[turn - 1]]),
                    "only the new client tool result is sent, never full history"
                );
            } else {
                let input = frame["input"].as_array().expect("follow-up input");
                assert_eq!(input.len(), 1, "only the new user prompt is sent");
                assert_eq!(input[0]["role"], "user");
                assert_eq!(input[0]["content"][0]["text"], follow_up);
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn client_image_apis_execute_openai_and_gemini_with_url_n_edits_and_sse() -> anyhow::Result<()>
{
    let harness = TestHarness::new().await?;
    let upstream = LocalUpstream::start().await?;
    let expected_bytes = base64::engine::general_purpose::STANDARD.decode(PNG_BASE64)?;
    let mut second_png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 3).write_to(&mut second_png, image::ImageFormat::Png)?;
    let second_bytes = second_png.into_inner();
    let second_base64 = base64::engine::general_purpose::STANDARD.encode(&second_bytes);

    let model = "client-image-test-model";
    let provider = create_provider(
        &harness.gateway,
        "minimax",
        "minimax",
        &format!("{}/gateway/anthropic/v1", upstream.url),
        "anthropic-messages",
    )
    .await?;
    harness
        .gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            model,
            CreateManualProviderModel {
                metadata: json!({
                    "id": model,
                    "capabilities": ["media_image"],
                    "modalities": {"input": ["text", "image"], "output": ["image"]}
                }),
                template_id: None,
            },
        )
        .await?;
    let route = create_route(
        &harness.gateway,
        "client-image-route",
        vec![(&provider, model, 0)],
        0,
        stravia_core::db::models::RoutePurpose::ImageGeneration,
    )
    .await?;

    // Configure client_base_url so response_format="url" signs downloadable Artifact URLs.
    harness
        .gateway
        .storage
        .settings()
        .set(
            "artifact_settings",
            &serde_json::to_string(&stravia_runtime_contract::artifact::ArtifactSettings {
                client_base_url: "http://127.0.0.1:8080".into(),
                ..Default::default()
            })?,
        )
        .await?;

    let mm_resp = |encoded: &str| json!({"data":[{"b64_json":encoded}],"output_format":"png"});

    // 1. OpenAI generate with n=2 and response_format="url" -> 2 upstream calls + downloadable artifacts.
    upstream
        .push_json(
            "/gateway/v1/images/generations",
            StatusCode::OK,
            mm_resp(PNG_BASE64),
        )
        .await;
    upstream
        .push_json(
            "/gateway/v1/images/generations",
            StatusCode::OK,
            mm_resp(&second_base64),
        )
        .await;
    let url_res = harness
        .gateway
        .image_generation()
        .execute_openai_generate(
            Some(&harness.token),
            stravia_core::media_generation::client::OpenAiImageGenerateRequest {
                model: route.model_id.to_string(),
                prompt: "two snowy cabins".into(),
                n: Some(2),
                size: Some("1792x1024".into()),
                response_format: Some("url".into()),
                output_format: None,
                aspect_ratio: None,
                resolution: None,
                quality: None,
                style: None,
                user: None,
            },
            CancellationToken::new(),
        )
        .await
        .map_err(|err| anyhow::anyhow!("openai generate url failed: {}", err.message))?;
    let items = url_res["data"].as_array().expect("data array");
    assert_eq!(items.len(), 2);
    let download_url = items[0]["url"].as_str().expect("signed download url");
    assert!(
        download_url.starts_with("http://127.0.0.1:8080/v1/artifacts/downloads/"),
        "unexpected url: {download_url}"
    );
    let download_path = download_url
        .strip_prefix("http://127.0.0.1:8080")
        .expect("relative download path");
    let proxy_router = stravia_core::proxy::server::create_router(harness.gateway.clone());
    let dl_resp = proxy_router
        .clone()
        .oneshot(Request::get(download_path).body(Body::empty())?)
        .await?;
    assert_eq!(dl_resp.status(), StatusCode::OK);
    let dl_bytes = to_bytes(dl_resp.into_body(), usize::MAX).await?;
    assert!(
        dl_bytes.as_ref() == expected_bytes.as_slice()
            || dl_bytes.as_ref() == second_bytes.as_slice()
    );

    // 2. OpenAI edit with 2 ordered reference images -> calls /gateway/v1/images/edits.
    upstream
        .push_json(
            "/gateway/v1/images/edits",
            StatusCode::OK,
            mm_resp(PNG_BASE64),
        )
        .await;
    let edit_res = harness
        .gateway
        .image_generation()
        .execute_openai_edit(
            Some(&harness.token),
            stravia_core::media_generation::client::OpenAiImageEditRequest {
                model: route.model_id.to_string(),
                prompt: "merge both scenes".into(),
                references: vec![
                    stravia_core::media_generation::client::RawReferenceImage {
                        bytes: Bytes::from(expected_bytes.clone()),
                        declared_mime: Some("image/png".into()),
                    },
                    stravia_core::media_generation::client::RawReferenceImage {
                        bytes: Bytes::from(second_bytes.clone()),
                        declared_mime: Some("image/png".into()),
                    },
                ],
                has_mask: false,
                n: Some(1),
                size: Some("2048x2048".into()),
                response_format: Some("b64_json".into()),
                output_format: None,
                aspect_ratio: None,
                resolution: None,
                quality: None,
                user: None,
            },
            CancellationToken::new(),
        )
        .await
        .map_err(|err| anyhow::anyhow!("openai edit failed: {}", err.message))?;
    assert_eq!(edit_res["data"][0]["b64_json"], PNG_BASE64);

    // 3. Gemini :generateContent with multi-turn inlineData + candidateCount=2.
    upstream
        .push_json(
            "/gateway/v1/images/edits",
            StatusCode::OK,
            mm_resp(PNG_BASE64),
        )
        .await;
    upstream
        .push_json(
            "/gateway/v1/images/edits",
            StatusCode::OK,
            mm_resp(&second_base64),
        )
        .await;
    let gemini_body = json!({
        "contents": [
            {
                "role": "user",
                "parts": [
                    { "text": "Keep the cabin" },
                    { "inlineData": { "mimeType": "image/png", "data": PNG_BASE64 } }
                ]
            },
            {
                "role": "model",
                "parts": [
                    { "inlineData": { "mimeType": "image/png", "data": second_base64 } }
                ]
            },
            {
                "role": "user",
                "parts": [{ "text": "Switch to sunset" }]
            }
        ],
        "generationConfig": {
            "responseModalities": ["IMAGE"],
            "candidateCount": 2,
            "imageConfig": { "aspectRatio": "16:9", "imageSize": "2K" }
        }
    });
    let gemini_resp = proxy_router
        .clone()
        .oneshot(
            Request::post(format!("/v1beta/models/{}:generateContent", route.model_id))
                .header("x-goog-api-key", &harness.token)
                .header("content-type", "application/json")
                .body(Body::from(gemini_body.to_string()))?,
        )
        .await?;
    assert_eq!(gemini_resp.status(), StatusCode::OK);
    let gemini_json: Value =
        serde_json::from_slice(&to_bytes(gemini_resp.into_body(), usize::MAX).await?)?;
    assert_eq!(gemini_json["candidates"].as_array().unwrap().len(), 2);
    assert_eq!(
        gemini_json["candidates"][0]["content"]["parts"][0]["inlineData"]["mimeType"],
        "image/png"
    );

    // 4. Gemini :streamGenerateContent returns single-frame SSE `data: <GenerateContentResponse>\n\n`.
    upstream
        .push_json(
            "/gateway/v1/images/generations",
            StatusCode::OK,
            mm_resp(PNG_BASE64),
        )
        .await;
    let sse_resp = proxy_router
        .oneshot(
            Request::post(format!(
                "/v1beta/models/{}:streamGenerateContent?alt=sse&key={}",
                route.model_id, harness.token
            ))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "contents": [{"role": "user", "parts": [{"text": "minimal poster"}]}],
                    "generationConfig": { "imageConfig": { "aspectRatio": "3:4", "imageSize": "1K" } }
                })
                .to_string(),
            ))?,
        )
        .await?;
    assert_eq!(sse_resp.status(), StatusCode::OK);
    assert_eq!(
        sse_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/event-stream")
    );
    let sse_text = String::from_utf8(to_bytes(sse_resp.into_body(), usize::MAX).await?.to_vec())?;
    assert!(sse_text.starts_with("data: "), "unexpected SSE: {sse_text}");
    assert!(sse_text.ends_with("\n\n"));
    let frame: Value = serde_json::from_str(sse_text.trim_start_matches("data: ").trim())?;
    assert_eq!(
        frame["candidates"][0]["content"]["parts"][0]["inlineData"]["data"],
        PNG_BASE64
    );

    Ok(())
}
