use super::*;
use crate::Gateway;
use base64::Engine;
use bytes::Bytes;
use rmcp::model::{CallToolRequestParams, InitializeRequestParams, ProtocolVersion};
use rmcp::service::RunningService;
use rmcp::transport::{
    StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
};
use rmcp::{ClientLifecycleMode, ClientServiceExt, RoleClient};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

mod media_generation;
mod snapshots;
mod tool_executions;

struct EchoTool;

#[async_trait]
impl McpTool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> Option<&str> {
        Some("Echo an integer")
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "value": { "type": "integer", "x-mcp-header": "Value" }
            },
            "required": ["value"],
            "additionalProperties": false
        })
    }

    fn output_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": { "value": { "type": "integer" } },
            "required": ["value"],
            "additionalProperties": false
        }))
    }

    async fn available(&self, _context: &McpContext) -> Result<bool, McpToolError> {
        Ok(true)
    }

    async fn call(
        &self,
        arguments: Value,
        _context: &McpContext,
    ) -> Result<McpToolOutput, McpToolError> {
        match arguments.get("value").and_then(Value::as_i64) {
            Some(-1) => Ok(McpToolOutput::execution_error(json!({
                "value": -1
            }))),
            Some(-2) => Err(McpToolError::new("echo_failed", "echo execution failed")),
            _ => Ok(McpToolOutput::success(arguments)),
        }
    }
}

struct BlockingMcpTool {
    first_call: AtomicBool,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl McpTool for BlockingMcpTool {
    fn name(&self) -> &str {
        "blocking"
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object" })
    }

    async fn available(&self, _context: &McpContext) -> Result<bool, McpToolError> {
        Ok(true)
    }

    async fn call(
        &self,
        _arguments: Value,
        _context: &McpContext,
    ) -> Result<McpToolOutput, McpToolError> {
        if self.first_call.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(McpToolOutput::success(json!({ "complete": true })))
    }
}

struct CooperativeCleanupTool {
    cleanups: Arc<AtomicUsize>,
}

#[async_trait]
impl McpTool for CooperativeCleanupTool {
    fn name(&self) -> &str {
        "cooperative_cleanup"
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object" })
    }

    fn deadline(&self) -> Duration {
        Duration::from_millis(1)
    }

    fn await_cancellation_cleanup(&self) -> bool {
        true
    }

    async fn available(&self, _context: &McpContext) -> Result<bool, McpToolError> {
        Ok(true)
    }

    async fn call(
        &self,
        _arguments: Value,
        context: &McpContext,
    ) -> Result<McpToolOutput, McpToolError> {
        let (cancellation, _) = context.execution().expect("execution context");
        cancellation.cancelled().await;
        self.cleanups.fetch_add(1, Ordering::SeqCst);
        Ok(McpToolOutput::execution_error(json!({
            "error": "cancelled"
        })))
    }
}

#[tokio::test]
async fn cooperative_tool_cleanup_completes_before_timeout_returns() {
    let cleanups = Arc::new(AtomicUsize::new(0));
    let registry = McpToolRegistry::new(vec![Arc::new(CooperativeCleanupTool {
        cleanups: Arc::clone(&cleanups),
    })])
    .expect("registry");

    let error = registry
        .call(
            "cooperative_cleanup",
            json!({}),
            &McpContext::new("key".into()),
        )
        .await
        .expect_err("tool timeout");

    assert_eq!(error.code, "timeout");
    assert_eq!(cleanups.load(Ordering::SeqCst), 1);
}

struct InvalidSchemaTool {
    output: bool,
}

#[async_trait]
impl McpTool for InvalidSchemaTool {
    fn name(&self) -> &str {
        if self.output {
            "invalid_output"
        } else {
            "invalid_input"
        }
    }

    fn input_schema(&self) -> Value {
        if self.output {
            json!({ "type": "object" })
        } else {
            json!(true)
        }
    }

    fn output_schema(&self) -> Option<Value> {
        self.output.then_some(json!(false))
    }
    async fn available(&self, _context: &McpContext) -> Result<bool, McpToolError> {
        unreachable!("invalid schemas are rejected during registration")
    }

    async fn call(
        &self,
        _arguments: Value,
        _context: &McpContext,
    ) -> Result<McpToolOutput, McpToolError> {
        unreachable!("invalid schemas are rejected during registration")
    }
}

struct TestApp {
    _data_dir: tempfile::TempDir,
    gateway: Gateway,
    key_id: String,
    token: String,
    endpoint: String,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for TestApp {
    fn drop(&mut self) {
        self.server.abort();
    }
}

type SdkClient = RunningService<RoleClient, InitializeRequestParams>;

#[tokio::test]
async fn read_tool_responses_schema_accepts_path_and_body() {
    use crate::hook::tool::PlatformToolRegistry;
    use stravia_protocol_codec::codec::open_responses::encoder::ResponsesEncoder;
    use stravia_runtime_contract::hook::ToolId;
    use stravia_runtime_contract::protocol::ir::{AiItem, AiRequest, Role};

    let data_dir = tempfile::tempdir().expect("temp data dir");
    let gateway = Gateway::from_storage(
        crate::config::GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..Default::default()
        },
        Arc::new(crate::storage::MemoryStorage::new(
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )),
    )
    .await
    .expect("gateway");
    let tool = read::ReadTool::new(&gateway);
    let mcp_schema = McpTool::input_schema(&tool);
    let registry = PlatformToolRegistry::new(vec![Arc::new(tool)]).expect("registry");
    let exposed = registry
        .expose(&ToolId::new(read::TOOL_ID), &Default::default(), true)
        .expect("expose read tool");
    let mut input = AiItem::output_text("Read stravia://search");
    input.role = Role::User;
    let mut request = AiRequest::new("gpt-6-astra", vec![input]);
    request.tools = Some(vec![exposed.spec]);
    let (body, _) = ResponsesEncoder
        .encode_request(request)
        .expect("encode Responses request");
    let function = &body["tools"][0];
    assert_eq!(function["strict"], false);
    let schema = &function["parameters"];
    assert_eq!(schema["required"], json!(["path", "body"]));
    assert_eq!(schema["additionalProperties"], false);
    let validator = jsonschema::validator_for(schema).expect("valid schema");
    let search = json!({
        "path": "stravia://search",
        "body": {"question": "Rust", "allowed_domains": ["example.com"]},
    });
    assert!(validator.is_valid(&search));
    assert!(validator.is_valid(&json!({"path": "https://example.com/", "body": null})));
    assert!(!validator.is_valid(&json!({"path": 42, "body": null})));
    assert!(!validator.is_valid(&json!({"path": "stravia://search", "body": "not an object"})));
    assert!(!validator.is_valid(&json!({"path": "stravia://search", "question": "Rust"})));
    let mut legacy = search.clone();
    legacy["previous_path"] = json!("stravia://turns/abcdefghijklmnopqrstuvwxyzab");
    assert!(!validator.is_valid(&legacy));
    let mcp_validator = jsonschema::validator_for(&mcp_schema).expect("valid MCP schema");
    assert!(mcp_validator.is_valid(&search));
    assert!(mcp_validator.is_valid(&json!({"path": "stravia://artifacts/x"})));
}

async fn test_app() -> TestApp {
    test_app_with_tools(vec![Arc::new(EchoTool)]).await
}

async fn test_app_with_tools(mcp_tools: Vec<Arc<dyn McpTool>>) -> TestApp {
    let data_dir = tempfile::tempdir().expect("temp data dir");
    let config = crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    };
    let builder = mcp_tools
        .into_iter()
        .fold(crate::Gateway::builder(config), |builder, tool| {
            builder.mcp_tool(tool)
        });
    let gateway = builder.build().await.expect("gateway");
    let key = gateway
        .admin()
        .create_api_key(crate::db::models::CreateApiKey {
            project_id: None,
            key: None,
            name: "MCP key".into(),
            rpm_limit: None,
            expires_at: None,
            transparent_injection_enabled: true,
            history_recall_enabled: false,
            spend_reset_policy: None,
            spend_limit: None,
        })
        .await
        .expect("API key");
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("test listener");
    let address = listener.local_addr().expect("listener address");
    let app = crate::proxy::server::create_router(gateway.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("MCP test server");
    });

    TestApp {
        _data_dir: data_dir,
        gateway,
        key_id: key.id,
        token: key.token,
        endpoint: format!("http://{address}/mcp"),
        server,
    }
}

async fn isolate_mcp_key_project(
    gateway: &Gateway,
    key_id: &str,
    name: &str,
    model_ids: Vec<String>,
) -> String {
    let project = gateway
        .admin()
        .create_project(crate::db::models::CreateProject {
            name: name.into(),
            allow_all_models: Some(false),
            model_ids,
            ..Default::default()
        })
        .await
        .expect("isolated MCP project");
    gateway
        .admin()
        .update_api_key(
            key_id,
            crate::db::models::UpdateApiKey {
                project_id: Some(project.id.clone()),
                ..Default::default()
            },
        )
        .await
        .expect("bind MCP key to project");
    project.id
}

async fn set_rpm_limit(app: &TestApp, limit: i32) {
    app.gateway
        .admin()
        .update_api_key(
            &app.key_id,
            crate::db::models::UpdateApiKey {
                project_id: None,
                key: None,
                name: None,
                rpm_limit: Some(Some(limit)),
                is_enabled: None,
                transparent_injection_enabled: None,
                history_recall_enabled: None,
                expires_at: None,
                spend_reset_policy: None,
                spend_limit: None,
            },
        )
        .await
        .expect("set RPM limit");
}

async fn serve_media_report(
    source_id: stravia_runtime_contract::artifact::ArtifactId,
    answer_prefix: String,
) -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("Media provider listener");
    let address = listener.local_addr().expect("Media provider address");
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    tokio::spawn(async move {
        for _ in 0..2 {
            let (mut socket, _) = listener.accept().await.expect("Media provider request");
            let mut request = vec![0_u8; 32 * 1024];
            let read = socket.read(&mut request).await.expect("read Media request");
            observed.fetch_add(1, Ordering::SeqCst);
            assert!(
                String::from_utf8_lossy(&request[..read]).contains("data:image/jpeg;base64"),
                "Media Model must receive the JPEG derivative"
            );
            let source_path = format!("stravia://artifacts/{}", source_id.as_str());
            let report = json!({
                "answer": format!("{answer_prefix} [{source_path}]"),
                "artifacts": [{"path": source_path}],
                "limitations": []
            })
            .to_string();
            let body = json!({
                "id": "chatcmpl-media",
                "object": "chat.completion",
                "created": 1,
                "model": "vision",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": report},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write Media response");
        }
    });
    (format!("http://{address}/v1"), calls)
}

async fn media_test_app() -> (
    TestApp,
    stravia_runtime_contract::artifact::ArtifactId,
    Arc<AtomicUsize>,
) {
    media_test_app_with_answer("Direct MCP understood the image").await
}

async fn media_test_app_with_answer(
    answer_prefix: &str,
) -> (
    TestApp,
    stravia_runtime_contract::artifact::ArtifactId,
    Arc<AtomicUsize>,
) {
    let data_dir = tempfile::tempdir().expect("temp data dir");
    let config = crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    };
    let gateway = crate::Gateway::new(config).await.expect("Gateway");
    let key = gateway
        .admin()
        .create_api_key(crate::db::models::CreateApiKey {
            project_id: None,
            key: None,
            name: "Media MCP key".into(),
            rpm_limit: None,
            expires_at: None,
            transparent_injection_enabled: false,
            history_recall_enabled: false,
            spend_reset_policy: None,
            spend_limit: None,
        })
        .await
        .expect("API key");
    let principal = stravia_runtime_contract::Principal::new(key.id.clone());
    let source = gateway
            .media_derivatives
            .as_ref()
            .expect("Media store")
            .create_source(
                &principal,
                "image/png",
                Bytes::from(
                    base64::engine::general_purpose::STANDARD
                        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")
                        .expect("PNG fixture"),
                ),
                Duration::from_secs(60 * 60),
            )
            .await
            .expect("source Artifact");
    let (provider_url, calls) =
        serve_media_report(source.id.clone(), answer_prefix.to_owned()).await;
    let provider = gateway
        .admin()
        .create_provider(crate::db::models::CreateProvider {
            name: Some("MCP Vision".into()),
            source: crate::db::models::ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some("openai-compatible".into()),
                base_url: provider_url,
                models_source: None,
                static_models: None,
            },
            credential: crate::db::models::ProviderCredentialInput::ApiKey {
                value: "test-key".into(),
            },
            vendor_options: Default::default(),
            proxy_mode: "none".into(),
        })
        .await
        .expect("Media Provider");
    gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "vision",
            crate::provider_models::CreateManualProviderModel {
                metadata: json!({
                    "id": "vision",
                    "reasoning_efforts": ["medium"],
                    "modalities": {"input": ["text", "image"], "output": ["text"]}
                }),
                template_id: None,
            },
        )
        .await
        .expect("Media Provider Model");
    let model = gateway
        .admin()
        .create_model(crate::db::models::CreateRoute {
            purpose: crate::db::models::RoutePurpose::Inference,
            model_id: "mcp-vision".into(),
            display_name: None,
            balance: None,
            targets: vec![crate::db::models::CreateTarget {
                provider_id: provider.id,
                worker_id: None,
                worker_engine_id: None,
                model: "vision".into(),
                enabled: true,
                priority: None,
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: Vec::new(),
            }],
            default_thinking_level: None,
            billing: None,
        })
        .await
        .expect("Media Model");
    isolate_mcp_key_project(
        &gateway,
        &key.id,
        "Media MCP project",
        vec![model.id.to_string()],
    )
    .await;
    gateway
        .admin()
        .update_media_understanding_config(
            stravia_media::MediaKind::Image,
            stravia_media::admin::MediaUnderstandingConfigUpdate {
                enabled: true,
                model_id: Some(model.id.into()),
                thinking_level: Some(stravia_runtime_contract::thinking::ThinkingLevel::Medium),
                ..Default::default()
            },
        )
        .await
        .expect("enable Media Understanding");
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("MCP listener");
    let address = listener.local_addr().expect("MCP address");
    gateway
        .admin()
        .set_setting(
            "artifact_settings",
            &serde_json::to_string(&crate::agent::artifact::ArtifactSettings {
                client_base_url: format!("http://{address}"),
                ..Default::default()
            })
            .expect("Artifact settings"),
        )
        .await
        .expect("configure Artifact downloads");
    let app = crate::proxy::server::create_router(gateway.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("MCP test server");
    });
    (
        TestApp {
            _data_dir: data_dir,
            gateway,
            key_id: key.id,
            token: key.token,
            endpoint: format!("http://{address}/mcp"),
            server,
        },
        source.id,
        calls,
    )
}
async fn connect(app: &TestApp) -> SdkClient {
    let config = StreamableHttpClientTransportConfig::with_uri(app.endpoint.clone())
        .auth_header(app.token.clone());
    let transport = StreamableHttpClientTransport::with_client(reqwest::Client::new(), config);
    InitializeRequestParams::default()
        .serve_with_lifecycle(
            transport,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .expect("RMCP client connection")
}

fn arguments(value: i64) -> serde_json::Map<String, Value> {
    json!({ "value": value })
        .as_object()
        .expect("arguments object")
        .clone()
}

fn assert_server_metadata(meta: Option<&rmcp::model::MetaObject>) {
    let server = meta
        .and_then(|meta| meta.get("io.modelcontextprotocol/serverInfo"))
        .expect("server metadata");
    assert_eq!(server["name"], "stravia");
    assert_eq!(server["version"], env!("CARGO_PKG_VERSION"));
}

async fn assert_auth_error(
    request: reqwest::RequestBuilder,
    status: reqwest::StatusCode,
    code: &str,
    message: &str,
) {
    let response = request
        .json(&json!({}))
        .send()
        .await
        .expect("MCP auth request");
    assert_eq!(response.status(), status);
    let body: Value = response.json().await.expect("MCP auth error");
    assert_eq!(body["error"]["code"], code);
    assert_eq!(body["error"]["message"], message);
}

#[test]
fn registry_rejects_non_object_schemas() {
    for output in [false, true] {
        let error = McpToolRegistry::new(vec![Arc::new(InvalidSchemaTool { output })])
            .err()
            .expect("invalid schema rejection");
        assert!(error.to_string().contains("schema must be an object"));
    }
}

#[tokio::test]
async fn mcp_history_advertisement_and_reads_follow_live_key_permission() {
    let app = test_app().await;
    let admin = app.gateway.admin();
    let client = connect(&app).await;
    for enabled in [true, false] {
        admin
            .update_api_key(
                &app.key_id,
                crate::db::models::UpdateApiKey {
                    transparent_injection_enabled: Some(false),
                    history_recall_enabled: Some(enabled),
                    ..Default::default()
                },
            )
            .await
            .expect("configure API key History Recall independently of injection");
        let listed = client.list_tools(None).await.expect("tools/list");
        let reader = listed
            .tools
            .iter()
            .find(|tool| tool.name == "StraviaRead")
            .expect("MCP reader");
        let advertised = serde_json::to_string(reader).expect("reader description and schema");
        assert_eq!(advertised.contains("stravia://history/"), enabled);
        assert_eq!(advertised.contains("History Recall"), enabled);
        let result = client
            .call_tool(
                CallToolRequestParams::new("StraviaRead").with_arguments(
                    json!({"path": "stravia://history/"})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
            )
            .await
            .expect("MCP history result");
        assert_eq!(result.is_error, Some(!enabled), "{result:?}");
        let body = serde_json::to_string(&result).unwrap();
        if enabled {
            assert!(body.contains("# stravia://history/ · "), "{body}");
        } else {
            assert!(
                body.contains("History Recall is disabled for this API key."),
                "{body}"
            );
        }
    }
}

#[tokio::test]
async fn official_client_discovers_lists_and_calls_tools() {
    let app = test_app().await;
    let http = reqwest::Client::new();
    let unauthorized = http
        .post(&app.endpoint)
        .json(&json!({}))
        .send()
        .await
        .expect("unauthorized request");
    assert_eq!(unauthorized.status(), reqwest::StatusCode::UNAUTHORIZED);

    let invalid_origin = http
        .post(&app.endpoint)
        .bearer_auth(&app.token)
        .header("origin", "https://attacker.example")
        .json(&json!({}))
        .send()
        .await
        .expect("invalid-origin request");
    assert_eq!(invalid_origin.status(), reqwest::StatusCode::FORBIDDEN);

    let client = connect(&app).await;
    let peer = client.peer_info().expect("discovered server information");
    assert_eq!(peer.protocol_version, ProtocolVersion::V_2026_07_28);
    assert_eq!(
        peer.server_info.as_ref().map(|info| info.name.as_str()),
        Some("stravia")
    );
    assert!(peer.capabilities.tools.is_some());

    let listed = client.list_tools(None).await.expect("tools/list");
    assert_server_metadata(listed.meta.as_ref());
    assert_eq!(listed.cache_scope, Some(rmcp::model::CacheScope::Private));
    assert_eq!(listed.ttl_ms, Some(0));
    let tool = listed
        .tools
        .iter()
        .find(|tool| tool.name == "echo")
        .expect("registered Echo tool");
    assert_eq!(tool.description.as_deref(), Some("Echo an integer"));
    let encoded = serde_json::to_value(tool).expect("tool schema");
    assert_eq!(
        encoded["inputSchema"]["properties"]["value"]["x-mcp-header"],
        "Value"
    );
    assert!(encoded["outputSchema"].is_object());

    let success = client
        .call_tool(CallToolRequestParams::new("echo").with_arguments(arguments(42)))
        .await
        .expect("successful tools/call");
    assert_eq!(success.structured_content, Some(json!({ "value": 42 })));
    assert_ne!(success.is_error, Some(true));
    assert_server_metadata(success.meta.as_ref());

    let execution_error = client
        .call_tool(CallToolRequestParams::new("echo").with_arguments(arguments(-1)))
        .await
        .expect("structured execution error");
    assert_eq!(execution_error.is_error, Some(true));
    assert_eq!(
        execution_error.structured_content,
        Some(json!({ "value": -1 }))
    );
    assert_server_metadata(execution_error.meta.as_ref());

    let provider_error = client
        .call_tool(CallToolRequestParams::new("echo").with_arguments(arguments(-2)))
        .await
        .expect("provider execution error");
    assert_eq!(provider_error.is_error, Some(true));
    assert_eq!(
        provider_error
            .meta
            .as_ref()
            .and_then(|meta| meta.get("stravia/errorCode"))
            .and_then(Value::as_str),
        Some("echo_failed")
    );
    assert_server_metadata(provider_error.meta.as_ref());
}

#[tokio::test]
async fn mcp_tool_call_and_proxy_run_share_principal_rpm_limit() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let app = test_app_with_tools(vec![Arc::new(BlockingMcpTool {
        first_call: AtomicBool::new(true),
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    })])
    .await;
    set_rpm_limit(&app, 1).await;

    let client = connect(&app).await;
    let first_call = tokio::spawn(async move {
        client
            .call_tool(CallToolRequestParams::new("blocking"))
            .await
            .expect("first tools/call")
    });
    entered.notified().await;

    let http = reqwest::Client::new();
    let rejected_mcp = http
        .post(&app.endpoint)
        .bearer_auth(&app.token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "blocking", "arguments": {} }
        }))
        .send()
        .await
        .expect("rejected MCP tools/call");
    assert_eq!(
        rejected_mcp.status(),
        reqwest::StatusCode::TOO_MANY_REQUESTS
    );
    assert!(
        rejected_mcp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .is_some_and(|seconds| seconds > 0 && seconds <= 60)
    );
    let body: Value = rejected_mcp.json().await.expect("MCP limit response");
    assert_eq!(body["error"]["type"], "STRAVIA_RPM_LIMIT");

    let proxy_endpoint = app.endpoint.strip_suffix("/mcp").expect("MCP endpoint");
    let rejected_proxy = http
        .post(format!("{proxy_endpoint}/v1/chat/completions"))
        .bearer_auth(&app.token)
        .json(
            &json!({ "model": "unconfigured", "messages": [{"role": "user", "content": "hello"}] }),
        )
        .send()
        .await
        .expect("rejected Proxy Inference Run");
    assert_eq!(
        rejected_proxy.status(),
        reqwest::StatusCode::TOO_MANY_REQUESTS
    );
    assert!(
        rejected_proxy
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .is_some()
    );
    let body: Value = rejected_proxy.json().await.expect("Proxy limit response");
    assert_eq!(body["error"]["type"], "STRAVIA_RPM_LIMIT");
    let rejected_compact = http
        .post(format!("{proxy_endpoint}/v1/responses"))
        .bearer_auth(&app.token)
        .json(&json!({
            "model": "unconfigured",
            "stream": true,
            "input": [{"role":"user","content":"hello"}, {"type": "compaction_trigger"}]
        }))
        .send()
        .await
        .expect("rejected V2 remote compaction");
    assert_eq!(
        rejected_compact.status(),
        reqwest::StatusCode::TOO_MANY_REQUESTS
    );
    assert!(
        rejected_compact
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .is_some()
    );

    release.notify_one();
    let completed = first_call.await.expect("first tools/call task");
    assert_eq!(
        completed.structured_content,
        Some(json!({ "complete": true }))
    );

    let client = connect(&app).await;
    client
        .list_tools(None)
        .await
        .expect("listing remains uncharged after completion");
    let still_rejected = http
        .post(&app.endpoint)
        .bearer_auth(&app.token)
        .json(&json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "blocking", "arguments": {} }
        }))
        .send()
        .await
        .expect("completed execution retains quota");
    assert_eq!(
        still_rejected.status(),
        reqwest::StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn codex_protocol_client_initializes_and_lists_tools() {
    let app = test_app().await;
    let config = StreamableHttpClientTransportConfig::with_uri(app.endpoint.clone())
        .auth_header(app.token.clone());
    let transport = StreamableHttpClientTransport::with_client(reqwest::Client::new(), config);
    let client = InitializeRequestParams::default()
        .with_protocol_version(ProtocolVersion::V_2025_06_18)
        .serve_with_lifecycle(transport, ClientLifecycleMode::Initialize)
        .await
        .expect("Codex-compatible MCP client connection");

    let peer = client.peer_info().expect("negotiated server information");
    assert_eq!(peer.protocol_version, ProtocolVersion::V_2025_06_18);
    let listed = client.list_tools(None).await.expect("tools/list");
    assert!(listed.tools.iter().any(|tool| tool.name == "echo"));
    assert!(listed.tools.iter().any(|tool| tool.name == "StraviaRead"));
    assert!(
        listed
            .tools
            .iter()
            .all(|tool| tool.name != "StraviaGenerate")
    );
}

#[tokio::test]
async fn official_client_calls_media_with_a_principal_owned_artifact() {
    let (app, source_id, media_calls) = media_test_app().await;
    let client = connect(&app).await;
    let listed = client.list_tools(None).await.expect("tools/list");
    assert!(listed.tools.iter().any(|tool| tool.name == "StraviaRead"));
    for name in ["understand_media", "web_search", "web_fetch"] {
        assert!(listed.tools.iter().all(|tool| tool.name != name));
        let rejected = client
            .call_tool(CallToolRequestParams::new(name).with_arguments(serde_json::Map::new()))
            .await
            .expect_err("removed alias must be rejected by the MCP protocol");
        assert!(matches!(
            rejected,
            rmcp::ServiceError::McpError(error)
                if error.code == rmcp::model::ErrorCode::INVALID_PARAMS
        ));
    }
    let source_path = format!("stravia://artifacts/{}", source_id.as_str());
    let arguments = json!({
        "path": &source_path
    })
    .as_object()
    .expect("Media arguments")
    .clone();

    let result = client
        .call_tool(CallToolRequestParams::new("StraviaRead").with_arguments(arguments))
        .await
        .expect("Media tools/call");

    assert_ne!(
        result.is_error,
        Some(true),
        "{:?}",
        result.structured_content
    );
    let structured = result.structured_content.expect("structured Media result");
    assert!(structured.get("turn_id").is_none());
    assert_eq!(structured["report"]["artifacts"][0]["path"], source_path);
    assert!(
        structured["report"]["artifacts"][0]
            .get("artifact_id")
            .is_none()
    );
    assert!(
        !structured["report"]["answer"]
            .as_str()
            .unwrap_or_default()
            .contains("[sa:")
    );
    assert!(
        structured["report"]["answer"]
            .as_str()
            .is_some_and(|answer| answer.contains("Direct MCP understood"))
    );
    assert_eq!(media_calls.load(Ordering::SeqCst), 1);

    let mut second_bytes = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 2)
        .write_to(&mut second_bytes, image::ImageFormat::Png)
        .expect("second PNG fixture");
    let second_source = app
        .gateway
        .artifact_store()
        .expect("Artifact store")
        .ingest(
            &stravia_runtime_contract::Principal::new(app.key_id.clone()),
            "image/png",
            None,
            stravia_runtime_contract::artifact::bytes_stream(Bytes::from(
                second_bytes.into_inner(),
            )),
            Duration::from_secs(3600),
        )
        .await
        .expect("second input Artifact");
    let second_source_path = format!("stravia://artifacts/{}", second_source.id.as_str());
    let previous_path = structured["path"].as_str().expect("first Media Turn");
    let continued = client
        .call_tool(
            CallToolRequestParams::new("StraviaRead").with_arguments(
                json!({
                    "path": previous_path,
                    "body": {
                        "question": "What else is visible?",
                        "attachments": [&second_source_path],
                    },
                })
                .as_object()
                .expect("continuation arguments")
                .clone(),
            ),
        )
        .await
        .expect("Media continuation");
    assert_ne!(
        continued.is_error,
        Some(true),
        "{:?}",
        continued.structured_content
    );
    let continued = continued
        .structured_content
        .expect("continued Media result");
    assert_ne!(
        continued["path"].as_str().expect("next Media Turn"),
        previous_path
    );
    assert_eq!(continued["artifacts"][0]["path"], second_source_path);
    assert_eq!(continued["report"]["artifacts"][0]["path"], source_path);
    assert!(
        continued["report"]["answer"]
            .as_str()
            .is_some_and(|answer| { answer.contains(&format!("[{source_path}]")) })
    );
    assert_eq!(media_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn media_continuation_without_attachments_reuses_the_parent_sources() {
    let (app, source_id, media_calls) = media_test_app().await;
    let client = connect(&app).await;
    let source_path = format!("stravia://artifacts/{}", source_id.as_str());
    let first = client
        .call_tool(
            CallToolRequestParams::new("StraviaRead")
                .with_arguments(json!({"path": &source_path}).as_object().unwrap().clone()),
        )
        .await
        .expect("first Media turn");
    assert_ne!(first.is_error, Some(true), "{:?}", first.structured_content);
    let first = first.structured_content.expect("first Media result");
    let turn_path = first["path"].as_str().expect("first Media Turn").to_owned();

    let continued = client
        .call_tool(
            CallToolRequestParams::new("StraviaRead").with_arguments(
                json!({"path": &turn_path, "body": {"question": "Anything else?"}})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await
        .expect("Media continuation without attachments");
    assert_ne!(
        continued.is_error,
        Some(true),
        "{:?}",
        continued.structured_content
    );
    let continued = continued
        .structured_content
        .expect("continued Media result");
    assert_ne!(
        continued["path"].as_str().expect("next Media Turn"),
        turn_path
    );
    assert_eq!(media_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn turn_continuation_rejects_fields_that_do_not_fit_the_turn_kind() {
    use stravia_runtime_contract::turn_chain::{TurnCommit, TurnNodeId, TurnNodeKind};

    let (app, _, media_calls) = media_test_app().await;
    let client = connect(&app).await;
    let principal = stravia_runtime_contract::Principal::new(app.key_id.clone());
    let mut turns = Vec::new();
    for kind in [
        TurnNodeKind::WebSearch,
        TurnNodeKind::Agent,
        TurnNodeKind::Response,
    ] {
        let id = match kind {
            TurnNodeKind::WebSearch => TurnNodeId::web_search(),
            TurnNodeKind::Agent => TurnNodeId::agent(),
            TurnNodeKind::Response => TurnNodeId::response(),
        };
        app.gateway
            .turn_chains
            .commit(TurnCommit {
                atomic_checkpoint_id: None,
                id: id.clone(),
                kind,
                parent_id: None,
                principal: principal.clone(),
                payload_version: 1,
                payload: json!({"system": "continuation fixture"}),
                marker_references: Vec::new(),
                redaction_references: Vec::new(),
                compaction_record_ids: Vec::new(),
                reusable_prefix: None,
            })
            .await
            .expect("Turn fixture");
        turns.push(id.reference());
    }
    let missing = TurnNodeId::agent().reference();
    let cases = [
        (
            json!({"path": turns[0], "body": {"question": "more", "attachments": ["stravia://artifacts/abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabc"]}}),
            "body.attachments",
        ),
        (
            json!({"path": turns[1], "body": {"question": "more", "allowed_domains": ["example.com"]}}),
            "body.allowed_domains",
        ),
        (
            json!({"path": turns[2], "body": {"question": "more"}}),
            "Turn cannot be continued with StraviaRead",
        ),
        (
            json!({"path": missing, "body": {"question": "more"}}),
            "Turn unavailable",
        ),
    ];
    for (arguments, expected) in cases {
        let result = client
            .call_tool(
                CallToolRequestParams::new("StraviaRead")
                    .with_arguments(arguments.as_object().unwrap().clone()),
            )
            .await
            .expect("structured rejection");
        assert_eq!(result.is_error, Some(true), "{arguments}: {result:?}");
        assert!(
            result
                .structured_content
                .as_ref()
                .is_some_and(|content| content.to_string().contains(expected)),
            "{arguments}: expected {expected:?} in {:?}",
            result.structured_content
        );
    }
    assert_eq!(media_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn official_client_reads_html_and_raw_text_without_media_execution() {
    let (app, _, calls) = media_test_app().await;
    let client = connect(&app).await;
    let principal = stravia_runtime_contract::Principal::new(app.key_id.clone());
    let store = app.gateway.artifact_store().expect("Artifact store");
    let html = Bytes::from_static(b"<p>caf\xe9 &amp; th\xe9</p>");
    let source = store
        .ingest(
            &principal,
            "text/html; charset=iso-8859-1",
            Some(html.len() as u64),
            stravia_runtime_contract::artifact::bytes_stream(html),
            Duration::from_secs(3600),
        )
        .await
        .expect("HTML source");
    let result = client
        .call_tool(
            CallToolRequestParams::new("StraviaRead").with_arguments(
                json!({"path": source.reference(), "body": {"question": "Explain"}})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await
        .expect("read HTML");
    assert_ne!(
        result.is_error,
        Some(true),
        "{:?}",
        result.structured_content
    );
    let result = result.structured_content.unwrap();
    assert_eq!(result["content"], "café \\& thé");
    assert_eq!(result["representation"], "markdown");
    assert_eq!(result["question_applied"], false);
    assert!(result.get("download_url").is_none());
    let raw = client
        .call_tool(
            CallToolRequestParams::new("StraviaRead").with_arguments(
                json!({"path": format!("{}:raw", source.reference())})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await
        .expect("read raw HTML");
    assert_ne!(raw.is_error, Some(true), "{:?}", raw.structured_content);
    let raw = raw.structured_content.unwrap();
    assert_eq!(raw["content"], "<p>café &amp; thé</p>");
    assert_eq!(raw["representation"], "raw");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn official_client_rejects_invalid_raw_and_unsupported_content_operations() {
    let (app, _, calls) = media_test_app().await;
    let client = connect(&app).await;
    let principal = stravia_runtime_contract::Principal::new(app.key_id.clone());
    let store = app.gateway.artifact_store().expect("Artifact store");
    for (mime, bytes, selector, question) in [
        ("text/plain; charset=utf-8", &b"\xff"[..], ":raw", None),
        ("application/zip", &b"PK\x03\x04"[..], "", Some("Explain")),
        ("image/gif", &b"GIF89a"[..], "", None),
    ] {
        let source = store
            .ingest(
                &principal,
                mime,
                Some(bytes.len() as u64),
                stravia_runtime_contract::artifact::bytes_stream(Bytes::copy_from_slice(bytes)),
                Duration::from_secs(3600),
            )
            .await
            .expect("source");
        let arguments = json!({
            "path": format!("{}{selector}", source.reference()),
            "question": question,
        });
        let result = client
            .call_tool(
                CallToolRequestParams::new("StraviaRead")
                    .with_arguments(arguments.as_object().unwrap().clone()),
            )
            .await
            .expect("structured rejection");
        assert_eq!(
            result.is_error,
            Some(true),
            "{mime}: {:?}",
            result.structured_content
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn artifact_download_remains_available_without_media_and_rejects_other_principals() {
    let (app, source_id, media_calls) = media_test_app().await;
    let current = app
        .gateway
        .admin()
        .get_media_understanding_config()
        .await
        .expect("Media config");
    app.gateway
        .admin()
        .update_media_understanding_config(
            stravia_media::MediaKind::Image,
            stravia_media::admin::MediaUnderstandingConfigUpdate {
                enabled: false,
                model_id: current.image.model_id,
                thinking_level: current.image.thinking_level,
                ..Default::default()
            },
        )
        .await
        .expect("disable Media Understanding");

    let client = connect(&app).await;
    let reference = format!("stravia://artifacts/{}", source_id.as_str());
    let read_arguments = json!({"path": format!("{reference}:download")})
        .as_object()
        .expect("read arguments")
        .clone();
    let result = client
        .call_tool(CallToolRequestParams::new("StraviaRead").with_arguments(read_arguments.clone()))
        .await
        .expect("Artifact download grant");
    assert_ne!(
        result.is_error,
        Some(true),
        "{:?}",
        result.structured_content
    );
    let download = result.structured_content.expect("download information");
    assert_eq!(download["path"], reference);
    let response = reqwest::get(download["download_url"].as_str().expect("download URL"))
        .await
        .expect("signed file download");
    assert!(response.status().is_success());
    assert_eq!(
        response.bytes().await.expect("downloaded file").as_ref(),
        base64::engine::general_purpose::STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")
            .expect("source PNG").as_slice()
    );
    let understanding = client
        .call_tool(
            CallToolRequestParams::new("StraviaRead").with_arguments(
                json!({"path": reference, "question": "Describe"})
                    .as_object()
                    .expect("question arguments")
                    .clone(),
            ),
        )
        .await
        .expect("disabled understanding result");
    assert_eq!(understanding.is_error, Some(true));

    let other = app
        .gateway
        .admin()
        .create_api_key(crate::db::models::CreateApiKey {
            project_id: Some(
                app.gateway
                    .admin()
                    .get_api_key(&app.key_id)
                    .await
                    .expect("owner key")
                    .project_id,
            ),
            key: None,
            name: "Other MCP owner".into(),
            rpm_limit: None,
            expires_at: None,
            transparent_injection_enabled: false,
            history_recall_enabled: false,
            spend_reset_policy: None,
            spend_limit: None,
        })
        .await
        .expect("other API key");
    let transport = StreamableHttpClientTransport::with_client(
        reqwest::Client::new(),
        StreamableHttpClientTransportConfig::with_uri(app.endpoint.clone())
            .auth_header(other.token),
    );
    let other_client = InitializeRequestParams::default()
        .serve_with_lifecycle(
            transport,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .expect("other MCP client");
    let denied = other_client
        .call_tool(CallToolRequestParams::new("StraviaRead").with_arguments(read_arguments))
        .await
        .expect("ownership rejection");
    assert_eq!(denied.is_error, Some(true));
    assert_eq!(media_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn media_tool_requires_project_capability_independently_from_transparent_injection() {
    let (app, source_id, media_calls) = media_test_app().await;
    let admin = app.gateway.admin();
    let project_id = admin.get_api_key(&app.key_id).await.unwrap().project_id;
    let client = connect(&app).await;
    // Changing only the Key's injection flag never removes an enabled MCP capability.
    for enabled in [false, true] {
        admin
            .update_api_key(
                &app.key_id,
                crate::db::models::UpdateApiKey {
                    transparent_injection_enabled: Some(enabled),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let listed = client.list_tools(None).await.expect("tools/list");
        assert!(listed.tools.iter().any(|tool| tool.name == "StraviaRead"));
        let advertised = serde_json::to_string(
            listed
                .tools
                .iter()
                .find(|tool| tool.name == "StraviaRead")
                .unwrap(),
        )
        .unwrap();
        assert!(advertised.contains("Media:"), "{advertised}");
    }
    admin
        .update_project_media_understanding_image_override(
            &project_id,
            crate::project_features::FeatureOverride::Override(
                crate::project_features::ImageUnderstandingOverride::default(),
            ),
        )
        .await
        .expect("disable project image understanding");

    let listed = client.list_tools(None).await.expect("tools/list");
    let reader = listed
        .tools
        .iter()
        .find(|tool| tool.name == "StraviaRead")
        .expect("owned artifact reads remain discoverable");
    let advertised = serde_json::to_string(reader).unwrap();
    assert!(!advertised.contains("Media:"), "{advertised}");
    let denied = client
        .call_tool(
            CallToolRequestParams::new("StraviaRead").with_arguments(
                json!({"path": format!("stravia://artifacts/{}", source_id.as_str()),
                    "body": {"question": "Describe"}})
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await
        .expect("disabled project understanding result");
    assert_eq!(denied.is_error, Some(true), "{denied:?}");
    assert!(
        serde_json::to_string(&denied)
            .unwrap()
            .contains("unavailable"),
        "{denied:?}"
    );
    assert_eq!(media_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn web_search_requires_project_capability_independently_from_transparent_injection() {
    struct CountingSearchHandler(Arc<AtomicUsize>);

    #[async_trait]
    impl read::SearchReadHandler for CountingSearchHandler {
        async fn search(
            &self,
            _request: stravia_web_search::PublicSearchRequest,
            _context: stravia_runtime_contract::hook::ToolExecutionContext,
        ) -> Result<
            stravia_runtime_contract::hook::PlatformToolOutput,
            stravia_runtime_contract::hook::PlatformToolError,
        > {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(stravia_runtime_contract::hook::PlatformToolError::new(
                "search handler reached",
            ))
        }
    }

    let app = test_app().await;
    let project_id =
        isolate_mcp_key_project(&app.gateway, &app.key_id, "Search MCP project", Vec::new()).await;
    stravia_web_search::SettingsWebSearchConfigStore::new(Arc::new(
        crate::web_search::host::SearchSettings(app.gateway.storage.clone()),
    ))
    .save(&stravia_web_search::WebSearchConfig {
        revision: 1,
        enabled: true,
        backend: None,
        updated_at: "2026-08-17T00:00:00Z".into(),
    })
    .await
    .expect("enable Web Search gate");
    let calls = Arc::new(AtomicUsize::new(0));
    let reader = read::ReadTool::with_search_handler(
        &app.gateway,
        Arc::new(CountingSearchHandler(calls.clone())),
    );
    let context = McpContext::new(app.key_id.clone()).with_project_id(project_id.clone());
    let arguments = json!({"path": "stravia://search", "body": {"question": "Search the claim"}});
    let client = connect(&app).await;
    for enabled in [false, true] {
        app.gateway
            .admin()
            .update_api_key(
                &app.key_id,
                crate::db::models::UpdateApiKey {
                    transparent_injection_enabled: Some(enabled),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let listed = client.list_tools(None).await.expect("tools/list");
        let advertised = serde_json::to_string(
            listed
                .tools
                .iter()
                .find(|tool| tool.name == "StraviaRead")
                .unwrap(),
        )
        .unwrap();
        assert!(advertised.contains("stravia://search"), "{advertised}");
        // Exercise the MCP consumer with a counting handler, not an unbound real backend.
        let reached = McpTool::call(&reader, arguments.clone(), &context)
            .await
            .unwrap();
        assert!(
            serde_json::to_string(&reached.structured_content)
                .unwrap()
                .contains("search handler reached")
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    app.gateway
        .admin()
        .update_project_web_search_override(
            &project_id,
            crate::project_features::FeatureOverride::Override(
                crate::project_features::WebSearchOverride::default(),
            ),
        )
        .await
        .expect("disable project Web Search");

    let listed = client.list_tools(None).await.expect("tools/list");
    let advertised = serde_json::to_string(
        listed
            .tools
            .iter()
            .find(|tool| tool.name == "StraviaRead")
            .expect("owned artifact reads remain discoverable"),
    )
    .unwrap();
    assert!(!advertised.contains("stravia://search"), "{advertised}");
    let unavailable = client
        .call_tool(
            CallToolRequestParams::new("StraviaRead")
                .with_arguments(arguments.as_object().unwrap().clone()),
        )
        .await
        .expect("structured unavailable result");
    assert_eq!(unavailable.is_error, Some(true), "{unavailable:?}");
    assert!(
        serde_json::to_string(&unavailable)
            .unwrap()
            .contains("Networking is unavailable")
    );
    let denied = McpTool::call(&reader, arguments, &context).await.unwrap();
    assert!(
        serde_json::to_string(&denied.structured_content)
            .unwrap()
            .contains("Networking is unavailable")
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "disabled searches must not reach the handler"
    );
}

#[tokio::test]
async fn mcp_transport_preserves_bearer_only_authentication_mappings() {
    let app = test_app().await;
    let http = reqwest::Client::new();

    assert_auth_error(
        http.post(&app.endpoint),
        reqwest::StatusCode::UNAUTHORIZED,
        "invalid_api_key",
        "Bearer API key is required",
    )
    .await;
    assert_auth_error(
        http.post(&app.endpoint).bearer_auth("unknown-key"),
        reqwest::StatusCode::UNAUTHORIZED,
        "invalid_api_key",
        "invalid API key",
    )
    .await;
    for header_name in ["x-api-key", "x-goog-api-key"] {
        assert_auth_error(
            http.post(&app.endpoint)
                .header(header_name, app.token.as_str()),
            reqwest::StatusCode::UNAUTHORIZED,
            "invalid_api_key",
            "Bearer API key is required",
        )
        .await;
    }

    app.gateway
        .admin()
        .update_api_key(
            &app.key_id,
            crate::db::models::UpdateApiKey {
                project_id: None,
                key: None,
                name: None,
                rpm_limit: None,
                is_enabled: Some(false),
                transparent_injection_enabled: None,
                history_recall_enabled: None,
                expires_at: None,
                spend_reset_policy: None,
                spend_limit: None,
            },
        )
        .await
        .expect("disable API key");
    assert_auth_error(
        http.post(&app.endpoint).bearer_auth(&app.token),
        reqwest::StatusCode::FORBIDDEN,
        "api_key_disabled",
        "API key is disabled",
    )
    .await;
}

#[tokio::test]
async fn mcp_transport_maps_missing_auth_store_to_unavailable() {
    let data_dir = tempfile::tempdir().expect("temp data dir");
    let config = crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    };
    let storage = Arc::new(crate::storage::MemoryStorage::new(
        Vec::new(),
        Vec::new(),
        Vec::new(),
    ));
    let gateway = crate::Gateway::builder(config)
        .storage(storage)
        .mcp_tool(Arc::new(EchoTool))
        .build()
        .await
        .expect("gateway");
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("test listener");
    let address = listener.local_addr().expect("listener address");
    let app = crate::proxy::server::create_router(gateway);
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("MCP test server");
    });

    assert_auth_error(
        reqwest::Client::new()
            .post(format!("http://{address}/mcp"))
            .bearer_auth("unavailable-key"),
        reqwest::StatusCode::SERVICE_UNAVAILABLE,
        "auth_unavailable",
        "API key authentication is unavailable",
    )
    .await;
    server.abort();
}

#[tokio::test]
async fn expired_mcp_credential_uses_canonical_unauthorized_status() {
    let app = test_app().await;
    app.gateway
        .admin()
        .update_api_key(
            &app.key_id,
            crate::db::models::UpdateApiKey {
                project_id: None,
                key: None,
                name: None,
                rpm_limit: None,
                is_enabled: None,
                transparent_injection_enabled: None,
                history_recall_enabled: None,
                expires_at: Some(Some("2000-01-01T00:00:00Z".into())),
                spend_reset_policy: None,
                spend_limit: None,
            },
        )
        .await
        .expect("expire API key");

    let response = reqwest::Client::new()
        .post(&app.endpoint)
        .bearer_auth(&app.token)
        .json(&json!({}))
        .send()
        .await
        .expect("expired MCP request");
    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(
        response
            .headers()
            .get(reqwest::header::WWW_AUTHENTICATE)
            .and_then(|value| value.to_str().ok()),
        Some("Bearer")
    );
    let body: Value = response.json().await.expect("MCP auth error");
    assert_eq!(body["error"]["code"], "api_key_expired");
    assert_eq!(body["error"]["message"], "API key is expired");
}

#[tokio::test]
async fn compressed_mcp_requests_are_limited_after_decompression() {
    use crate::proxy::server::PROXY_JSON_BODY_LIMIT_BYTES;
    use async_compression::tokio::write::ZstdEncoder;
    use tokio::io::AsyncWriteExt;

    let app = test_app().await;
    let chunk = vec![0_u8; 1024 * 1024];
    let mut encoder = ZstdEncoder::new(Vec::new());
    for _ in 0..=PROXY_JSON_BODY_LIMIT_BYTES / chunk.len() {
        encoder
            .write_all(&chunk)
            .await
            .expect("encode oversized body");
    }
    encoder.shutdown().await.expect("finish oversized body");
    let oversized = encoder.into_inner();
    assert!(oversized.len() < PROXY_JSON_BODY_LIMIT_BYTES / 100);

    let http = reqwest::Client::new();
    let post = |body: Vec<u8>| {
        http.post(&app.endpoint)
            .bearer_auth(&app.token)
            .header("content-type", "application/json")
            .header("content-encoding", "zstd")
            .body(body)
            .send()
    };
    assert_eq!(
        post(oversized)
            .await
            .expect("oversized MCP request")
            .status(),
        reqwest::StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        post(b"not a zstd stream".to_vec())
            .await
            .expect("corrupt MCP request")
            .status(),
        reqwest::StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn standalone_mcp_observation_records_authenticated_project_snapshot() {
    use crate::db::models::{CreateApiKey, CreateProject};
    use stravia_runtime_contract::protocol::ir::{AiItem, AiRequest, MessageContent, Role};

    let app = test_app().await;
    let project = app
        .gateway
        .storage
        .projects()
        .expect("project store")
        .create(CreateProject {
            name: "MCP Obs Project".into(),
            description: String::new(),
            icon: Default::default(),
            is_enabled: Some(true),
            rpm_limit: None,
            spend_reset_policy: None,
            spend_limit: None,
            allow_all_models: Some(true),
            model_ids: vec![],
        })
        .await
        .expect("create project");
    let api_key = app
        .gateway
        .storage
        .api_keys()
        .expect("api key store")
        .create(CreateApiKey {
            key: None,
            name: "MCP Obs Key".into(),
            project_id: Some(project.id.clone()),
            rpm_limit: None,
            spend_reset_policy: None,
            spend_limit: None,
            transparent_injection_enabled: false,
            history_recall_enabled: false,
            expires_at: None,
        })
        .await
        .expect("create api key");

    let run_id = stravia_runtime_contract::identifier::new_id();
    let scope = crate::mcp::bridge::StandaloneMcpObservationScope::enter(&app.gateway, || {
        crate::mcp::bridge::StandaloneMcpObservation {
            run_id: run_id.clone(),
            principal_id: api_key.id.clone(),
            tool_name: "StraviaRead".into(),
            route_id: "StraviaRead".into(),
            model_display_name: Some("StraviaRead".into()),
            client_request: AiRequest::new(
                "StraviaRead",
                vec![AiItem {
                    role: Role::User,
                    content: MessageContent::Text(Arc::new("{\"path\":\"stravia://test\"}".into())),
                    tool_calls: None,
                    tool_call_id: None,
                    meta: None,
                }],
            ),
        }
    })
    .await;
    let _: Result<(), ()> = scope.run(async { Ok(()) }, |_| ("completed", None)).await;
    let admin = app.gateway.admin();
    admin.observation_flush().await.expect("flush observations");

    let forest = admin
        .observation_forest(Default::default())
        .await
        .expect("observation forest");
    let interaction = forest
        .roots
        .iter()
        .flat_map(|root| root.interactions.iter())
        .find(|item| item.first_route_id == "StraviaRead")
        .expect("standalone MCP interaction recorded");
    assert_eq!(interaction.project_id.as_deref(), Some(project.id.as_str()));
    assert_eq!(interaction.project_name.as_deref(), Some("MCP Obs Project"));
}

#[tokio::test]
async fn generate_tool_project_override_on_when_global_default_off() {
    use crate::db::models::{CreateApiKey, CreateProject};
    use crate::media_generation::ImageGenerationConfig;
    use crate::project_features::FeatureOverride;

    let app = test_app().await;
    let project = app
        .gateway
        .storage
        .projects()
        .expect("project store")
        .create(CreateProject {
            name: "Image Gen Project".into(),
            description: String::new(),
            icon: Default::default(),
            is_enabled: Some(true),
            rpm_limit: None,
            spend_reset_policy: None,
            spend_limit: None,
            allow_all_models: Some(true),
            model_ids: vec![],
        })
        .await
        .expect("create project");
    let project_key = app
        .gateway
        .storage
        .api_keys()
        .expect("api key store")
        .create(CreateApiKey {
            key: None,
            name: "Image Gen Key".into(),
            project_id: Some(project.id.clone()),
            rpm_limit: None,
            spend_reset_policy: None,
            spend_limit: None,
            transparent_injection_enabled: false,
            history_recall_enabled: false,
            expires_at: None,
        })
        .await
        .expect("create project key");

    // Global media generation is OFF by default; enable image generation only on `project`.
    let mut overrides = crate::project_features::ProjectFeatureOverrides::default();
    overrides.media_generation.image =
        FeatureOverride::Override(ImageGenerationConfig { enabled: true });
    app.gateway
        .storage
        .projects()
        .expect("project store")
        .update_feature_overrides(&project.id, overrides.to_json().unwrap())
        .await
        .expect("save project overrides");

    let tool = crate::media_generation::platform::GenerateTool::new(&app.gateway);
    assert!(!tool.platform_capability_available().await);
    assert!(
        tool.platform_capability_available_for_project(&project.id)
            .await
    );
    assert!(
        !tool
            .platform_capability_available_for_project(crate::db::models::DEFAULT_PROJECT_ID)
            .await
    );

    let default_ctx = McpContext::new(app.key_id.clone());
    assert!(
        !tool
            .available(&default_ctx)
            .await
            .expect("default available")
    );

    let project_ctx = McpContext::new(project_key.id.clone()).with_project_id(project.id.clone());
    assert!(
        !tool
            .available(&project_ctx)
            .await
            .expect("no eligible Routes in project")
    );
}

#[tokio::test]
async fn agent_call_mcp_tool_project_override_on_when_global_default_off() {
    use crate::db::models::{CreateApiKey, CreateProject};
    use crate::project_features::{FeatureOverride, ImageUnderstandingOverride, WebSearchOverride};
    use stravia_runtime_contract::agent::AgentDefinitionId;

    let app = test_app().await;
    let route = crate::db::models::RouteConfig {
        id: crate::db::identity::RouteKey::from("route-proj-override"),
        model_id: crate::db::identity::RouteId::from("proj-override-model"),
        display_name: None,
        purpose: Some(crate::db::models::RoutePurpose::Inference),
        web_search_bound: false,
        default_thinking_level: None,
        billing: None,
        balance: "traffic_equalization".into(),
        is_enabled: true,
        created_at: String::new(),
        supported_thinking_levels: Vec::new(),
        context_window: None,
        supports_image_input: true,
        supports_remote_compaction: false,
        targets: Vec::new(),
    };
    app.gateway
        .model_cache
        .write()
        .await
        .models
        .push(route.clone());

    let project = app
        .gateway
        .storage
        .projects()
        .expect("project store")
        .create(CreateProject {
            name: "Agent Override Project".into(),
            description: String::new(),
            icon: Default::default(),
            is_enabled: Some(true),
            rpm_limit: None,
            spend_reset_policy: None,
            spend_limit: None,
            allow_all_models: Some(true),
            model_ids: vec![],
        })
        .await
        .expect("create project");
    let project_key = app
        .gateway
        .storage
        .api_keys()
        .expect("api key store")
        .create(CreateApiKey {
            key: None,
            name: "Agent Override Key".into(),
            project_id: Some(project.id.clone()),
            rpm_limit: None,
            spend_reset_policy: None,
            spend_limit: None,
            transparent_injection_enabled: false,
            history_recall_enabled: false,
            expires_at: None,
        })
        .await
        .expect("create project key");

    let mut overrides = crate::project_features::ProjectFeatureOverrides::default();
    overrides.media_understanding.image = FeatureOverride::Override(ImageUnderstandingOverride {
        enabled: true,
        model_id: Some(route.id.to_string()),
        thinking_level: None,
    });
    overrides.web_search = FeatureOverride::Override(WebSearchOverride {
        enabled: true,
        backend: Some(stravia_web_search::WebSearchBackendDraft::External {
            route_id: Some(route.model_id.to_string()),
        }),
    });
    app.gateway
        .storage
        .projects()
        .expect("project store")
        .update_feature_overrides(&project.id, overrides.to_json().unwrap())
        .await
        .expect("save project overrides");

    let runner = crate::agent::AgentRunner::new(
        app.gateway.agent_definitions.clone(),
        Arc::clone(&app.gateway.model_turn),
        vec![],
        Arc::clone(&app.gateway.turn_chains),
    )
    .expect("runner");

    let mu_tool = crate::agent::AgentCallMcpTool::new(
        AgentDefinitionId::new(stravia_media::MEDIA_DEFINITION_ID),
        "media_understanding",
        "Media understanding".into(),
        runner.clone(),
        app.gateway.clone(),
    );
    let ws_tool = crate::agent::AgentCallMcpTool::new(
        AgentDefinitionId::new("web_search"),
        "web_search",
        "Web search".into(),
        runner,
        app.gateway.clone(),
    );

    assert!(!mu_tool.platform_capability_available().await);
    assert!(
        mu_tool
            .platform_capability_available_for_project(&project.id)
            .await
    );
    assert!(!ws_tool.platform_capability_available().await);
    assert!(
        ws_tool
            .platform_capability_available_for_project(&project.id)
            .await
    );

    let default_ctx = McpContext::new(app.key_id.clone());
    assert!(!mu_tool.available(&default_ctx).await.expect("mu default"));
    assert!(!ws_tool.available(&default_ctx).await.expect("ws default"));

    let project_ctx = McpContext::new(project_key.id.clone()).with_project_id(project.id.clone());
    assert!(mu_tool.available(&project_ctx).await.expect("mu project"));
    assert!(ws_tool.available(&project_ctx).await.expect("ws project"));
}
