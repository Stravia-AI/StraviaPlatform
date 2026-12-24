use std::sync::{Arc, Mutex};
use std::time::Duration;
use stravia_admin::GatewayAdminExt;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use bytes::Bytes;
use serde_json::{Value, json};
use stravia_admin::identity::AdminAuth;
use stravia_core::config::GatewayConfig;
use stravia_core::db::models::{
    CreateApiKey, CreateProject, CreateProviderRecord, CreateRoute, CreateTarget, RoutePurpose,
};
use stravia_core::provider_models::CreateManualProviderModel;
use stravia_core::public_tools::{
    AuthorizedTools, BuiltinToolCatalogProvider, ResolvedTool, ToolAccessError,
    ToolCatalogProvider, ToolContext, ToolError, ToolOutput,
};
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

async fn seed_history_interaction(
    gw: &Gateway,
    interaction_id: &str,
    run_id: &str,
    api_key_id: &str,
    api_key_name: &str,
    project_id: &str,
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
         (id, principal, api_key_id, api_key_name, project_id, root_id, root_run_id, first_route_id, \
          status, started_at, last_active_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, 'demo-route', 'completed', ?, ?)",
    )
    .bind(interaction_id)
    .bind(api_key_id)
    .bind(api_key_id)
    .bind(api_key_name)
    .bind(project_id)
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
async fn retired_history_settings_are_unavailable() -> anyhow::Result<()> {
    let (_dir, gw, app, token) = full_http_app_fixture(None).await?;
    let project = history_project(&gw, "Legacy").await?;
    let project_path = format!("/api/v1/projects/{project}/features/history-recall");
    for (method, path, body) in [
        (Method::GET, "/api/v1/history-recall/config", None),
        (
            Method::PUT,
            "/api/v1/history-recall/config",
            Some(json!({ "enabled": true })),
        ),
        (
            Method::PUT,
            project_path.as_str(),
            Some(json!({ "mode": "override", "config": { "enabled": true } })),
        ),
    ] {
        let (status, body) = send_admin_json(&app, &token, method, path, body).await?;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
    }

    // The generic settings API must not expose or revive a retired setting.
    for (method, payload) in [
        (Method::GET, None),
        (Method::PUT, Some(json!({ "value": "true" }))),
    ] {
        let (status, _) = send_admin_json(
            &app,
            &token,
            method,
            "/api/v1/settings/history_recall_enabled",
            payload,
        )
        .await?;
        assert!(matches!(
            status,
            StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
        ));
    }
    Ok(())
}

#[tokio::test]
async fn api_key_http_contract_omits_legacy_fields_and_preserves_key_owned_artifacts()
-> anyhow::Result<()> {
    let (_dir, gw, app, token) = full_http_app_fixture(None).await?;

    // Create API key with ONLY transparent_injection_enabled (no legacy fields).
    let (status, body) = send_admin_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/api-keys",
        Some(json!({
            "name": "private-artifact-key",
            "transparent_injection_enabled": false
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "body={body}");
    let key_obj = body["data"].as_object().expect("key object");
    assert!(!key_obj.contains_key("mcp_access_enabled"));
    assert!(!key_obj.contains_key("transparent_injections"));
    assert_eq!(key_obj["transparent_injection_enabled"], json!(false));
    assert_eq!(key_obj["history_recall_enabled"], false);

    let key_id = key_obj["id"].as_str().unwrap().to_owned();

    // Legacy fields rejected on PUT (deny_unknown_fields).
    let (status, _) = send_admin_json(
        &app,
        &token,
        Method::PATCH,
        &format!("/api/v1/api-keys/{key_id}"),
        Some(json!({ "mcp_access_enabled": true })),
    )
    .await?;
    assert!(
        status == StatusCode::BAD_REQUEST || status == StatusCode::UNPROCESSABLE_ENTITY,
        "legacy mcp_access_enabled must be rejected on PUT, got {status}"
    );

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

    let catalog = key_tools(&gw, &key_id, key_obj["project_id"].as_str().unwrap()).await;
    let tools = catalog.list().await?;
    let read_tool = tools
        .iter()
        .find(|t| t.exposed_name == "StraviaRead")
        .expect("StraviaRead must be exposed for any valid API key");
    let read_desc = read_tool.description.as_deref().unwrap_or("");
    assert!(read_desc.contains("stravia://artifacts/"));
    assert!(!read_desc.contains("History Recall:"));
    assert!(!read_desc.contains("Web: use `path: \"stravia://search\"`"));
    assert!(
        !tools.iter().any(|t| t.exposed_name == "StraviaGenerate"),
        "StraviaGenerate must not be exposed when media generation is disabled"
    );

    let output = read(
        &catalog,
        &format!("stravia://artifacts/{}", artifact.id.as_str()),
    )
    .await?;
    assert!(!output.is_error);
    assert_eq!(output.structured_content["content"], "hello world");

    let (status, _) = send_admin_json(
        &app,
        &token,
        Method::PATCH,
        &format!("/api/v1/api-keys/{key_id}"),
        Some(json!({ "is_enabled": false })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        catalog.list().await.unwrap_err().code,
        "authorization_failed"
    );
    Ok(())
}

async fn history_project(gw: &Gateway, name: &str) -> anyhow::Result<String> {
    let project = gw
        .admin()
        .create_project(CreateProject {
            name: name.into(),
            description: String::new(),
            icon: Default::default(),
            is_enabled: Some(true),
            rpm_limit: None,
            spend_limit: None,
            spend_reset_policy: None,
            allow_all_models: Some(true),
            model_ids: Vec::new(),
        })
        .await?;
    Ok(project.id)
}

async fn key_tools(gw: &Gateway, id: &str, project: &str) -> AuthorizedTools {
    gw.authorize_tools(
        ToolContext::new(id.to_owned()).with_project_id(project.to_owned()),
        "unified",
    )
    .await
    .unwrap()
}

async fn read(catalog: &AuthorizedTools, path: &str) -> Result<ToolOutput, ToolError> {
    catalog
        .call("StraviaRead", json!({"path":path}), Default::default())
        .await
}

#[tokio::test]
async fn catalog_history_follows_key_permission_and_interaction_project() -> anyhow::Result<()> {
    let (_dir, gw, app, token) = full_http_app_fixture(None).await?;
    let a = history_project(&gw, "Project A").await?;
    let b = history_project(&gw, "Project B").await?;
    gw.storage
        .settings()
        .set("history_recall_enabled", "true")
        .await?;
    gw.storage
        .projects()
        .expect("project store")
        .update_feature_overrides(
            &a,
            json!({ "history_recall": { "mode": "override", "config": { "enabled": true } } }),
        )
        .await?;

    let (status, reader) = send_admin_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/api-keys",
        Some(json!({
            "name": "reader",
            "project_id": a,
            "history_recall_enabled": true,
            "transparent_injection_enabled": false
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{reader}");
    assert_eq!(reader["data"]["history_recall_enabled"], true);
    let reader_id = reader["data"]["id"].as_str().unwrap();
    let key_path = format!("/api/v1/api-keys/{reader_id}");
    seed_history_interaction(&gw, "int-a1", "run-a1", reader_id, "reader", &a).await?;

    let seed_key = async |project: &str, name: &str, interaction: &str, run: &str| {
        let (status, key) = send_admin_json(
            &app,
            &token,
            Method::POST,
            "/api/v1/api-keys",
            Some(json!({
                "name": name,
                "project_id": project,
                "transparent_injection_enabled": true
            })),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{key}");
        assert_eq!(key["data"]["history_recall_enabled"], false);
        let id = key["data"]["id"].as_str().unwrap();
        seed_history_interaction(&gw, interaction, run, id, name, project).await?;
        Ok::<_, anyhow::Error>(key)
    };
    let sibling = seed_key(&a, "sibling", "int-a2", "run-a2").await?;
    seed_key(&b, "other", "int-b1", "run-b1").await?;
    let sibling_id = sibling["data"]["id"].as_str().unwrap();
    let sibling_tools = key_tools(&gw, sibling_id, &a).await;
    let reader_tools = key_tools(&gw, reader_id, &a).await;
    for (catalog, enabled) in [(&reader_tools, true), (&sibling_tools, false)] {
        let tools = catalog.list().await?;
        let description = tools
            .iter()
            .find(|t| t.exposed_name == "StraviaRead")
            .unwrap()
            .description
            .as_deref()
            .unwrap();
        assert_eq!(description.contains("History Recall:"), enabled);
    }

    let root = "stravia://history/";
    for path in [root, "stravia://history/int-a2/"] {
        let denied = read(&sibling_tools, path).await?;
        assert!(denied.is_error, "{denied:?}");
    }

    // Updating within the same project preserves access even without transparent injection.
    let (status, updated) = send_admin_json(
        &app,
        &token,
        Method::PATCH,
        &key_path,
        Some(json!({ "name": "renamed" })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["data"]["history_recall_enabled"], true);
    let listing = read(&reader_tools, root).await?;
    assert!(!listing.is_error, "{listing:?}");
    let text = listing.structured_content["content"].as_str().unwrap();
    assert!(text.contains("int-a1") && text.contains("int-a2"), "{text}");
    assert!(!text.contains("int-b1"), "{text}");
    let shared = read(&reader_tools, "stravia://history/int-a2/").await?;
    assert!(!shared.is_error, "{shared:?}");
    let foreign = read(&reader_tools, "stravia://history/int-b1/").await?;
    assert!(foreign.is_error, "{foreign:?}");

    // A move revokes the grant for the previous catalog.
    let (status, moved) = send_admin_json(
        &app,
        &token,
        Method::POST,
        &format!("{key_path}/rebind"),
        Some(json!({ "project_id": b })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert_eq!(moved["data"]["project_id"], b);
    assert_eq!(moved["data"]["history_recall_enabled"], false);
    assert_eq!(
        read(&reader_tools, root).await.unwrap_err().code,
        "authorization_failed"
    );
    let reader_tools = key_tools(&gw, reader_id, &b).await;
    assert!(read(&reader_tools, root).await?.is_error);

    let (status, granted) = send_admin_json(
        &app,
        &token,
        Method::PATCH,
        &key_path,
        Some(json!({ "history_recall_enabled": true })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{granted}");
    let listing = read(&reader_tools, root).await?;
    assert!(!listing.is_error, "{listing:?}");
    let text = listing.structured_content["content"].as_str().unwrap();
    assert!(text.contains("int-b1"), "{text}");
    assert!(
        !text.contains("int-a1") && !text.contains("int-a2"),
        "{text}"
    );
    let old = read(&reader_tools, "stravia://history/int-a1/").await?;
    assert!(old.is_error, "{old:?}");

    // The original project still owns the interaction after its author moves away.
    let (status, granted) = send_admin_json(
        &app,
        &token,
        Method::PATCH,
        &format!("/api/v1/api-keys/{sibling_id}"),
        Some(json!({ "history_recall_enabled": true })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{granted}");
    let retained = read(&sibling_tools, root).await?;
    assert!(!retained.is_error, "{retained:?}");
    let text = retained.structured_content["content"].as_str().unwrap();
    assert!(text.contains("int-a1"), "{text}");
    Ok(())
}

struct RecordingExtensionFactory {
    authorize_calls: Arc<Mutex<Vec<(String, String, String)>>>,
}

struct RecordingCatalogProvider {
    authorize_calls: Arc<Mutex<Vec<(String, String, String)>>>,
}

#[async_trait]
impl ToolCatalogProvider for RecordingCatalogProvider {
    async fn authorize_scope(
        &self,
        gateway: &Gateway,
        context: &ToolContext,
        scope: &str,
    ) -> Result<(), ToolAccessError> {
        self.authorize_calls.lock().unwrap().push((
            context
                .key_principal()
                .unwrap()
                .api_key_id()
                .unwrap()
                .to_owned(),
            context.project_id.clone(),
            scope.to_owned(),
        ));
        BuiltinToolCatalogProvider
            .authorize_scope(gateway, context, scope)
            .await
    }

    async fn list_visible_tools(
        &self,
        gateway: &Gateway,
        context: &ToolContext,
        scope: &str,
    ) -> Result<Vec<ResolvedTool>, ToolError> {
        BuiltinToolCatalogProvider
            .list_visible_tools(gateway, context, scope)
            .await
    }

    async fn call_visible_tool(
        &self,
        gateway: &Gateway,
        name: &str,
        arguments: Value,
        context: &ToolContext,
        scope: &str,
    ) -> Result<ToolOutput, ToolError> {
        BuiltinToolCatalogProvider
            .call_visible_tool(gateway, name, arguments, context, scope)
            .await
    }
}

impl GatewayExtensionFactory for RecordingExtensionFactory {
    fn build_extensions(&self, _gateway: &Gateway) -> GatewayExtensions {
        GatewayExtensions {
            tool_catalog_provider: Some(Arc::new(RecordingCatalogProvider {
                authorize_calls: Arc::clone(&self.authorize_calls),
            })),
            ..Default::default()
        }
    }
}

#[tokio::test]
async fn catalog_provider_receives_project_id_and_reflects_project_capabilities()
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
            icon: Default::default(),
            is_enabled: Some(true),
            rpm_limit: None,
            spend_limit: None,
            spend_reset_policy: None,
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
            spend_reset_policy: None,
            expires_at: None,
            transparent_injection_enabled: false,
            history_recall_enabled: false,
        })
        .await?;

    // 1. ToolCatalogProvider::authorize_scope receives exact project_id.
    let catalog = key_tools(&gw, &key.id, &project.id).await;
    {
        let calls = authorize_calls.lock().unwrap();
        assert!(
            calls.iter().any(|(kid, pid, scope)| {
                kid == &key.id && pid == &project.id && scope == "unified"
            }),
            "authorize_scope must receive project_id, got {calls:?}"
        );
    }

    // 2. Unified capability exposure: enabling project media generation exposes StraviaGenerate.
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

    let tools = catalog.list().await?;
    assert!(
        tools.iter().any(|t| t.exposed_name == "StraviaGenerate"),
        "StraviaGenerate must be exposed once project media generation is enabled"
    );
    Ok(())
}
