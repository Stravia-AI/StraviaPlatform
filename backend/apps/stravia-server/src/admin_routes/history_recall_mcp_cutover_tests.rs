use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use bytes::Bytes;
use serde_json::{Value, json};
use stravia_core::admin::identity::AdminAuth;
use stravia_core::config::GatewayConfig;
use stravia_core::db::models::{
    CreateApiKey, CreateProject, CreateProviderRecord, CreateRoute, CreateTarget, RoutePurpose,
};
use stravia_core::mcp::{
    BuiltinMcpCatalogProvider, McpCatalogProvider, McpContext, McpEndpointAccessError,
    McpToolError, McpToolOutput, ResolvedMcpTool,
};
use stravia_core::provider_models::CreateManualProviderModel;
use stravia_core::{Gateway, GatewayExtensionFactory, GatewayExtensions};
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::artifact::bytes_stream;
use tower::ServiceExt;

use crate::{AdminEntryPolicy, AdminMode, HttpAppConfig, HttpAppExtensions, build_http_app};

async fn full_http_app_fixture(
    gateway_extensions: Option<Arc<dyn GatewayExtensionFactory>>,
) -> anyhow::Result<(tempfile::TempDir, Gateway, axum::Router, String)> {
    stravia_core::test_support::enable_shared_test_cache();
    let dir = tempfile::tempdir()?;
    let mut builder = Gateway::builder(GatewayConfig {
        data_dir: dir.path().to_path_buf(),
        ..Default::default()
    });
    if let Some(factory) = gateway_extensions {
        builder = builder.extension_factory(factory);
    }
    let gateway = builder.build().await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let tokens = auth.login_native().await?;
    let app = build_http_app(
        gateway.clone(),
        HttpAppConfig {
            admin_auth: auth,
            admin_mode: AdminMode::Desktop,
            admin_entry: AdminEntryPolicy::default(),
            desktop_cors_origins: Vec::new(),
            proxy_cors_origins: Vec::new(),
            serve_embedded_webui: false,
            extensions: HttpAppExtensions::default(),
        },
    );
    Ok((dir, gateway, app, tokens.access_token))
}

async fn send_admin_json(
    app: &axum::Router,
    token: &str,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> anyhow::Result<(StatusCode, Value)> {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header("x-stravia-csrf", "1");
    let body = if let Some(payload) = body {
        req = req.header(header::CONTENT_TYPE, "application/json");
        Body::from(serde_json::to_vec(&payload)?)
    } else {
        Body::empty()
    };
    let response = app.clone().oneshot(req.body(body)?).await?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await?;
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({ "_raw": String::from_utf8_lossy(&bytes).into_owned() }))
    };
    Ok((status, json))
}

fn parse_mcp_response_body(bytes: &[u8]) -> Value {
    if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
        return value;
    }
    let text = String::from_utf8_lossy(bytes);
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("data:") {
            let trimmed = rest.trim();
            if !trimmed.is_empty()
                && let Ok(value) = serde_json::from_str::<Value>(trimmed)
            {
                return value;
            }
        }
    }
    json!({ "_raw": text.into_owned() })
}

async fn send_mcp_rpc(
    app: &axum::Router,
    api_key: &str,
    session_id: Option<&str>,
    payload: Value,
) -> anyhow::Result<(StatusCode, Option<String>, Value)> {
    let mut req = Request::builder()
        .method(Method::POST)
        .uri("/mcp")
        .header(header::HOST, "127.0.0.1")
        .header(header::AUTHORIZATION, format!("Bearer {api_key}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream");
    if let Some(sid) = session_id {
        req = req.header("mcp-session-id", sid);
    }
    let response = app
        .clone()
        .oneshot(req.body(Body::from(serde_json::to_vec(&payload)?))?)
        .await?;
    let status = response.status();
    let returned_sid = response
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let bytes = to_bytes(response.into_body(), usize::MAX).await?;
    Ok((status, returned_sid, parse_mcp_response_body(&bytes)))
}

async fn init_mcp_session(app: &axum::Router, api_key: &str) -> anyhow::Result<Option<String>> {
    let (status, sid, body) = send_mcp_rpc(
        app,
        api_key,
        None,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "1.0" }
            }
        }),
    )
    .await?;
    anyhow::ensure!(
        status == StatusCode::OK,
        "initialize failed: {status} {body}"
    );
    let _ = send_mcp_rpc(
        app,
        api_key,
        sid.as_deref(),
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }),
    )
    .await?;
    Ok(sid)
}

async fn seed_history_interaction(
    gw: &Gateway,
    interaction_id: &str,
    run_id: &str,
    api_key_id: &str,
    api_key_name: &str,
) -> anyhow::Result<()> {
    let ro_pool = gw.sqlite_pool().expect("sqlite pool");
    let (_, _, db_file): (i64, String, String) = sqlx::query_as("PRAGMA database_list")
        .fetch_one(ro_pool)
        .await?;
    let rw_pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&db_file))
        .await?;
    let now = chrono::Utc::now().timestamp_millis();
    sqlx::query(
        "INSERT INTO interaction_observations \
         (id, principal, api_key_id, api_key_name, root_id, root_run_id, first_route_id, \
          status, started_at, last_active_at) \
         VALUES (?, ?, ?, ?, ?, ?, 'demo-route', 'completed', ?, ?)",
    )
    .bind(interaction_id)
    .bind(api_key_id)
    .bind(api_key_id)
    .bind(api_key_name)
    .bind(interaction_id)
    .bind(run_id)
    .bind(now)
    .bind(now)
    .execute(&rw_pool)
    .await?;

    sqlx::query(
        "INSERT INTO inference_run_observations \
         (id, interaction_id, ingress_protocol, route_id, status, debug_enabled, \
          client_output_committed, started_at, last_active_at, finished_at) \
         VALUES (?, ?, 'openai-compatible-chat-completions-v1', 'demo-route', 'completed', 0, 1, ?, ?, ?)",
    )
    .bind(run_id)
    .bind(interaction_id)
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(&rw_pool)
    .await?;
    rw_pool.close().await;
    Ok(())
}

#[tokio::test]
async fn history_recall_global_default_and_project_override_http_api() -> anyhow::Result<()> {
    let (_dir, gw, app, token) = full_http_app_fixture(None).await?;

    // 1. Global History Recall defaults to disabled (false).
    let (status, body) = send_admin_json(
        &app,
        &token,
        Method::GET,
        "/api/v1/history-recall/config",
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["data"]["enabled"], json!(false));

    // 2. Direct settings access to history_recall_enabled is rejected as managed.
    let (status, _) = send_admin_json(
        &app,
        &token,
        Method::GET,
        "/api/v1/settings/history_recall_enabled",
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = send_admin_json(
        &app,
        &token,
        Method::PUT,
        "/api/v1/settings/history_recall_enabled",
        Some(json!({ "value": "true" })),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 3. Create two projects: one inheriting global, one overriding ON.
    let proj_a = gw
        .admin()
        .create_project(CreateProject {
            name: "Project A".into(),
            description: String::new(),
            is_enabled: Some(true),
            expires_at: None,
            rpm_limit: None,
            spend_limit: None,
            allow_all_models: Some(true),
            model_ids: Vec::new(),
        })
        .await?;
    let proj_b = gw
        .admin()
        .create_project(CreateProject {
            name: "Project B".into(),
            description: String::new(),
            is_enabled: Some(true),
            expires_at: None,
            rpm_limit: None,
            spend_limit: None,
            allow_all_models: Some(true),
            model_ids: Vec::new(),
        })
        .await?;

    let (status, body) = send_admin_json(
        &app,
        &token,
        Method::GET,
        &format!("/api/v1/projects/{}/effective-config", proj_a.id),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["data"]["history_recall"]["mode"], json!("inherit"));
    assert_eq!(
        body["data"]["history_recall"]["effective"]["enabled"],
        json!(false)
    );

    // Override Project A to ON while global is OFF.
    let (status, body) = send_admin_json(
        &app,
        &token,
        Method::PUT,
        &format!("/api/v1/projects/{}/features/history-recall", proj_a.id),
        Some(json!({
            "mode": "override",
            "config": { "enabled": true }
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["data"]["history_recall"]["mode"], json!("override"));
    assert_eq!(
        body["data"]["history_recall"]["effective"]["enabled"],
        json!(true)
    );

    // Toggle global ON -> Project B (inherit) becomes true; override Project B to OFF -> false.
    let (status, body) = send_admin_json(
        &app,
        &token,
        Method::PUT,
        "/api/v1/history-recall/config",
        Some(json!({ "enabled": true })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["data"]["enabled"], json!(true));

    let (status, body) = send_admin_json(
        &app,
        &token,
        Method::GET,
        &format!("/api/v1/projects/{}/effective-config", proj_b.id),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(
        body["data"]["history_recall"]["effective"]["enabled"],
        json!(true)
    );

    let (status, body) = send_admin_json(
        &app,
        &token,
        Method::PUT,
        &format!("/api/v1/projects/{}/features/history-recall", proj_b.id),
        Some(json!({
            "mode": "override",
            "config": { "enabled": false }
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(
        body["data"]["history_recall"]["effective"]["enabled"],
        json!(false)
    );

    // Reset Project A back to inherit -> follows global (true).
    let (status, body) = send_admin_json(
        &app,
        &token,
        Method::PUT,
        &format!("/api/v1/projects/{}/features/history-recall", proj_a.id),
        Some(json!({ "mode": "inherit" })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "body={body}");
    assert_eq!(body["data"]["history_recall"]["mode"], json!("inherit"));
    assert_eq!(
        body["data"]["history_recall"]["effective"]["enabled"],
        json!(true)
    );
    Ok(())
}

#[tokio::test]
async fn api_key_http_contract_omits_legacy_fields_and_allows_mcp_by_default() -> anyhow::Result<()>
{
    let (_dir, gw, app, token) = full_http_app_fixture(None).await?;

    // Create API key with ONLY transparent_injection_enabled (no legacy fields).
    let (status, body) = send_admin_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/api-keys",
        Some(json!({
            "name": "default-mcp-key",
            "transparent_injection_enabled": false
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "body={body}");
    let key_obj = body["data"].as_object().expect("key object");
    assert!(!key_obj.contains_key("mcp_access_enabled"));
    assert!(!key_obj.contains_key("transparent_injections"));
    assert_eq!(key_obj["transparent_injection_enabled"], json!(false));

    let key_id = key_obj["id"].as_str().unwrap().to_owned();
    let api_token = key_obj["key"].as_str().unwrap().to_owned();

    // Legacy fields rejected on PUT (deny_unknown_fields).
    let (status, _) = send_admin_json(
        &app,
        &token,
        Method::PUT,
        &format!("/api/v1/api-keys/{key_id}"),
        Some(json!({ "mcp_access_enabled": true })),
    )
    .await?;
    assert!(
        status == StatusCode::BAD_REQUEST || status == StatusCode::UNPROCESSABLE_ENTITY,
        "legacy mcp_access_enabled must be rejected on PUT, got {status}"
    );

    // Any valid API key can connect to /mcp, list StraviaRead, and read its own artifact.
    let artifact = gw
        .artifact_store()
        .expect("artifact store")
        .ingest(
            &Principal::new(key_id.clone()),
            "text/plain",
            Some(11),
            bytes_stream(Bytes::from_static(b"hello world")),
            Duration::from_secs(3600),
        )
        .await?;

    let sid = init_mcp_session(&app, &api_token).await?;
    let (status, _, list_body) = send_mcp_rpc(
        &app,
        &api_token,
        sid.as_deref(),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "list_body={list_body}");
    let tools = list_body["result"]["tools"]
        .as_array()
        .expect("tools array");
    let read_tool = tools
        .iter()
        .find(|t| t["name"] == "StraviaRead")
        .expect("StraviaRead must be exposed for any valid API key");
    let read_desc = read_tool["description"].as_str().unwrap_or("");
    assert!(read_desc.contains("stravia://artifacts/"));
    assert!(!read_desc.contains("History Recall:"));
    assert!(!read_desc.contains("Web: use `path: \"stravia://search\"`"));
    assert!(
        !tools.iter().any(|t| t["name"] == "StraviaGenerate"),
        "StraviaGenerate must not be exposed when media generation is disabled"
    );

    let (status, _, call_body) = send_mcp_rpc(
        &app,
        &api_token,
        sid.as_deref(),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "StraviaRead",
                "arguments": { "path": format!("stravia://artifacts/{}", artifact.id.as_str()) }
            }
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "call_body={call_body}");
    assert_eq!(call_body["result"]["isError"], json!(false));
    assert_eq!(
        call_body["result"]["structuredContent"]["content"],
        json!("hello world")
    );

    // Disable key -> /mcp rejects with 403.
    let (status, _) = send_admin_json(
        &app,
        &token,
        Method::PUT,
        &format!("/api/v1/api-keys/{key_id}"),
        Some(json!({ "is_enabled": false })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = send_mcp_rpc(
        &app,
        &api_token,
        None,
        json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/list", "params": {} }),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    Ok(())
}

#[tokio::test]
async fn history_recall_project_toggle_and_principal_isolation_in_mcp() -> anyhow::Result<()> {
    let (_dir, gw, app, token) = full_http_app_fixture(None).await?;

    // Global History Recall stays OFF.
    let proj_on = gw
        .admin()
        .create_project(CreateProject {
            name: "History ON".into(),
            description: String::new(),
            is_enabled: Some(true),
            expires_at: None,
            rpm_limit: None,
            spend_limit: None,
            allow_all_models: Some(true),
            model_ids: Vec::new(),
        })
        .await?;
    let proj_off = gw
        .admin()
        .create_project(CreateProject {
            name: "History OFF".into(),
            description: String::new(),
            is_enabled: Some(true),
            expires_at: None,
            rpm_limit: None,
            spend_limit: None,
            allow_all_models: Some(true),
            model_ids: Vec::new(),
        })
        .await?;

    let (status, _) = send_admin_json(
        &app,
        &token,
        Method::PUT,
        &format!("/api/v1/projects/{}/features/history-recall", proj_on.id),
        Some(json!({ "mode": "override", "config": { "enabled": true } })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);

    // Two keys in Project ON (to verify strict Principal isolation), one key in Project OFF.
    let key_a1 = gw
        .admin()
        .create_api_key(CreateApiKey {
            project_id: Some(proj_on.id.clone()),
            key: None,
            name: "key-a1".into(),
            rpm_limit: None,
            spend_limit: None,
            expires_at: None,
            transparent_injection_enabled: false,
        })
        .await?;
    let key_a2 = gw
        .admin()
        .create_api_key(CreateApiKey {
            project_id: Some(proj_on.id.clone()),
            key: None,
            name: "key-a2".into(),
            rpm_limit: None,
            spend_limit: None,
            expires_at: None,
            transparent_injection_enabled: false,
        })
        .await?;
    let key_b1 = gw
        .admin()
        .create_api_key(CreateApiKey {
            project_id: Some(proj_off.id.clone()),
            key: None,
            name: "key-b1".into(),
            rpm_limit: None,
            spend_limit: None,
            expires_at: None,
            transparent_injection_enabled: true,
        })
        .await?;

    seed_history_interaction(&gw, "int-a1", "run-a1", &key_a1.id, "key-a1").await?;
    seed_history_interaction(&gw, "int-a2", "run-a2", &key_a2.id, "key-a2").await?;
    seed_history_interaction(&gw, "int-b1", "run-b1", &key_b1.id, "key-b1").await?;

    // 1. /mcp tools/list reflects project history_recall state in StraviaRead description.
    let sid_a1 = init_mcp_session(&app, &key_a1.token).await?;
    let (_, _, list_a1) = send_mcp_rpc(
        &app,
        &key_a1.token,
        sid_a1.as_deref(),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    )
    .await?;
    let desc_a1 = list_a1["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "StraviaRead")
        .unwrap()["description"]
        .as_str()
        .unwrap();
    assert!(
        desc_a1.contains("History Recall:"),
        "Project ON must advertise History Recall in StraviaRead MCP description"
    );

    let sid_b1 = init_mcp_session(&app, &key_b1.token).await?;
    let (_, _, list_b1) = send_mcp_rpc(
        &app,
        &key_b1.token,
        sid_b1.as_deref(),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    )
    .await?;
    let desc_b1 = list_b1["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "StraviaRead")
        .unwrap()["description"]
        .as_str()
        .unwrap();
    assert!(
        !desc_b1.contains("History Recall:"),
        "Project OFF must NOT advertise History Recall in StraviaRead MCP description"
    );

    // 2. /mcp tools/call on stravia://history/ succeeds for key_a1 (even with transparent_injection_enabled=false)
    //    and strictly isolates key_a1 from key_a2 in the SAME project!
    let (status, _, call_a1) = send_mcp_rpc(
        &app,
        &key_a1.token,
        sid_a1.as_deref(),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "StraviaRead",
                "arguments": { "path": "stravia://history/" }
            }
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "call_a1={call_a1}");
    assert_eq!(
        call_a1["result"]["isError"],
        json!(false),
        "call_a1={call_a1}"
    );
    let text_a1 = call_a1["result"]["structuredContent"]["content"]
        .as_str()
        .unwrap_or("");
    assert!(
        text_a1.contains("int-a1"),
        "key_a1 should see its own history: {text_a1}"
    );
    assert!(
        !text_a1.contains("int-a2"),
        "key_a1 must NOT see key_a2's history in same project: {text_a1}"
    );

    let sid_a2 = init_mcp_session(&app, &key_a2.token).await?;
    let (status, _, call_a2) = send_mcp_rpc(
        &app,
        &key_a2.token,
        sid_a2.as_deref(),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "StraviaRead",
                "arguments": { "path": "stravia://history/" }
            }
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(call_a2["result"]["isError"], json!(false));
    let text_a2 = call_a2["result"]["structuredContent"]["content"]
        .as_str()
        .unwrap_or("");
    assert!(text_a2.contains("int-a2"));
    assert!(!text_a2.contains("int-a1"));

    // 3. /mcp tools/call on stravia://history/ is REJECTED for key_b1 (Project OFF).
    let (status, _, call_b1) = send_mcp_rpc(
        &app,
        &key_b1.token,
        sid_b1.as_deref(),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "StraviaRead",
                "arguments": { "path": "stravia://history/" }
            }
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "call_b1={call_b1}");
    assert_eq!(
        call_b1["result"]["isError"],
        json!(true),
        "Project OFF must reject stravia://history/ via MCP: {call_b1}"
    );
    Ok(())
}

struct RecordingExtensionFactory {
    authorize_calls: Arc<Mutex<Vec<(String, String, String)>>>,
}

struct RecordingCatalogProvider {
    authorize_calls: Arc<Mutex<Vec<(String, String, String)>>>,
}

#[async_trait]
impl McpCatalogProvider for RecordingCatalogProvider {
    fn parse_scope(&self, path: &str) -> Option<String> {
        BuiltinMcpCatalogProvider.parse_scope(path)
    }

    async fn authorize_endpoint(
        &self,
        gateway: &Gateway,
        api_key_id: &str,
        project_id: &str,
        scope: &str,
    ) -> Result<(), McpEndpointAccessError> {
        self.authorize_calls.lock().unwrap().push((
            api_key_id.to_owned(),
            project_id.to_owned(),
            scope.to_owned(),
        ));
        BuiltinMcpCatalogProvider
            .authorize_endpoint(gateway, api_key_id, project_id, scope)
            .await
    }

    async fn list_visible_tools(
        &self,
        gateway: &Gateway,
        context: &McpContext,
        scope: &str,
    ) -> Result<Vec<ResolvedMcpTool>, McpToolError> {
        BuiltinMcpCatalogProvider
            .list_visible_tools(gateway, context, scope)
            .await
    }

    async fn call_visible_tool(
        &self,
        gateway: &Gateway,
        name: &str,
        arguments: Value,
        context: &McpContext,
        scope: &str,
    ) -> Result<McpToolOutput, McpToolError> {
        BuiltinMcpCatalogProvider
            .call_visible_tool(gateway, name, arguments, context, scope)
            .await
    }
}

impl GatewayExtensionFactory for RecordingExtensionFactory {
    fn build_extensions(&self, _gateway: &Gateway) -> GatewayExtensions {
        GatewayExtensions {
            mcp_catalog_provider: Some(Arc::new(RecordingCatalogProvider {
                authorize_calls: Arc::clone(&self.authorize_calls),
            })),
            ..Default::default()
        }
    }
}

#[tokio::test]
async fn mcp_catalog_provider_receives_project_id_and_reflects_project_capabilities()
-> anyhow::Result<()> {
    let authorize_calls = Arc::new(Mutex::new(Vec::new()));
    let factory = Arc::new(RecordingExtensionFactory {
        authorize_calls: Arc::clone(&authorize_calls),
    });
    let (_dir, gw, app, token) = full_http_app_fixture(Some(factory)).await?;

    let project = gw
        .admin()
        .create_project(CreateProject {
            name: "Extension Seam Project".into(),
            description: String::new(),
            is_enabled: Some(true),
            expires_at: None,
            rpm_limit: None,
            spend_limit: None,
            allow_all_models: Some(true),
            model_ids: Vec::new(),
        })
        .await?;

    let key = gw
        .admin()
        .create_api_key(CreateApiKey {
            project_id: Some(project.id.clone()),
            key: None,
            name: "key-seam".into(),
            rpm_limit: None,
            spend_limit: None,
            expires_at: None,
            transparent_injection_enabled: false,
        })
        .await?;

    // 1. McpCatalogProvider::authorize_endpoint receives exact project_id.
    let _ = init_mcp_session(&app, &key.token).await?;
    {
        let calls = authorize_calls.lock().unwrap();
        assert!(
            calls.iter().any(|(kid, pid, scope)| {
                kid == &key.id && pid == &project.id && scope == "unified"
            }),
            "authorize_endpoint must receive project_id, got {calls:?}"
        );
    }

    // 2. Unified capability exposure: enabling project media generation exposes StraviaGenerate on /mcp.
    let provider = gw
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "Speech Gen Provider".into(),
            vendor: Some("openai".into()),
            protocol: "openai-compatible".into(),
            base_url: "https://api.openai.com/v1".into(),
            preset_key: Some("openai".into()),
            channel: Some("default".into()),
            models_source: Some("catalog".into()),
            static_models: None,
            api_key: "sk-test".into(),
            adapter_credentials: r#"{"apiKey":"sk-test"}"#.into(),
            vendor_options: "{}".into(),
            auth_mode: "apikey".into(),
            proxy_mode: "none".into(),
        })
        .await?;
    gw.admin()
        .create_manual_provider_model(
            &provider.id,
            "tts-model",
            CreateManualProviderModel {
                metadata: json!({
                    "id": "tts-model",
                    "name": "tts-model",
                    "limit": { "context": 128_000, "output": 8_192 },
                    "capabilities": ["audio_speech"],
                    "modalities": { "input": ["text"], "output": ["audio"] },
                    "reasoning_efforts": ["medium"]
                }),
                template_id: None,
            },
        )
        .await?;
    let _speech_route = gw
        .admin()
        .create_model(CreateRoute {
            purpose: RoutePurpose::AudioSpeech,
            model_id: "speech-gen-route".into(),
            display_name: None,
            balance: None,
            targets: vec![CreateTarget {
                provider_id: provider.id,
                worker_id: None,
                worker_engine_id: None,
                model: "tts-model".into(),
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
        .await?;

    let (status, body) = send_admin_json(
        &app,
        &token,
        Method::PUT,
        &format!(
            "/api/v1/projects/{}/features/media-generation/speech",
            project.id
        ),
        Some(json!({
            "mode": "override",
            "config": { "enabled": true }
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "body={body}");

    let sid = init_mcp_session(&app, &key.token).await?;
    let (status, _, list_body) = send_mcp_rpc(
        &app,
        &key.token,
        sid.as_deref(),
        json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/list", "params": {} }),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let tools = list_body["result"]["tools"].as_array().unwrap();
    assert!(
        tools.iter().any(|t| t["name"] == "StraviaGenerate"),
        "StraviaGenerate must be exposed on /mcp once project media generation is enabled"
    );
    Ok(())
}
