use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use stravia_admin::GatewayAdminExt;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use serde_json::{Value, json};
use stravia_admin::identity::AdminAuth;
use stravia_core::config::GatewayConfig;
use stravia_core::db::models::{
    CreateApiKey, CreateProviderRecord, CreateRoute, CreateTarget, DEFAULT_PROJECT_ID, RoutePurpose,
};
use stravia_core::provider_models::CreateManualProviderModel;
use stravia_core::{
    Gateway, PublicReadFetchPolicyDecision, PublicReadFetchPolicyHook, PublicReadFetchPolicyRequest,
};
use stravia_runtime_contract::Principal;
use tower::ServiceExt;

use super::*;
use crate::AdminMode;

async fn sqlite_app_fixture(
    fetch_policy_hook: Option<Arc<dyn PublicReadFetchPolicyHook>>,
) -> anyhow::Result<(tempfile::TempDir, Gateway, axum::Router, String)> {
    stravia_core::test_support::enable_shared_test_cache();
    let dir = tempfile::tempdir()?;
    let mut builder = Gateway::builder(GatewayConfig {
        data_dir: dir.path().to_path_buf(),
        ..Default::default()
    });
    if let Some(hook) = fetch_policy_hook {
        builder = builder.public_read_fetch_policy_hook(hook);
    }
    let gateway = builder.build().await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let app = create_router(
        gateway.clone(),
        AdminHttpState::single_admin(auth.clone(), AdminMode::Desktop),
        Arc::new(crate::CeCapabilityProvider),
        None,
        None,
        None,
    );
    let tokens = auth.login_native().await?;
    Ok((dir, gateway, app, tokens.access_token))
}

async fn send_json(
    app: &axum::Router,
    token: &str,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> anyhow::Result<(StatusCode, Value)> {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"));
    let body = if let Some(payload) = body {
        req = req.header("content-type", "application/json");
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
        serde_json::from_slice(&bytes)?
    };
    Ok((status, json))
}

#[tokio::test]
#[ignore = "pg18"]
async fn provider_rpm_http_contract() -> anyhow::Result<()> {
    let db = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let mut config = GatewayConfig::default();
    config.storage.backend = stravia_core::config::StorageBackendKind::Postgres;
    config.storage.postgres.url = Some(db.database_url().to_owned());
    let result = tokio::spawn(provider_rpm_contract(config)).await;
    db.cleanup().await?;
    result?
}

async fn provider_rpm_contract(mut config: GatewayConfig) -> anyhow::Result<()> {
    use stravia_core::db::models::ProviderCredentialVersion;
    let dir = tempfile::tempdir()?;
    config.data_dir = dir.path().to_path_buf();
    let gw = Gateway::new(config).await?;
    let auth = AdminAuth::new(gw.storage.clone());
    auth.ensure_native_admin().await?;
    let token = auth.login_native().await?.access_token;
    let app = create_router(
        gw.clone(),
        AdminHttpState::single_admin(auth, AdminMode::Desktop),
        Arc::new(crate::CeCapabilityProvider),
        None,
        None,
        None,
    );
    let path = "/api/v1/providers";
    let mut id = String::new();
    for (i, limit) in [
        None,
        Some(Value::Null),
        Some(json!(0)),
        Some(json!(-1)),
        Some(json!(1)),
    ]
    .into_iter()
    .enumerate()
    {
        let mut body = json!({"name":format!("rpm-http-{i}"),
            "source":{"type":"custom","vendor":"custom","channel":"default","protocol":"openai-compatible","base_url":"http://127.0.0.1:1"},
            "credential":{"type":"api_key","value":uuid::Uuid::new_v4().to_string()}});
        if let Some(value) = &limit {
            body["rpm_limit"] = value.clone();
        }
        let (status, result) = send_json(&app, &token, Method::POST, path, Some(body)).await?;
        if limit
            .as_ref()
            .and_then(Value::as_i64)
            .is_some_and(|n| n <= 0)
        {
            assert_eq!(status, StatusCode::BAD_REQUEST);
            continue;
        }
        assert_eq!(status, StatusCode::OK);
        assert_eq!(result["data"]["rpm_limit"], limit.unwrap_or(Value::Null));
        id = result["data"]["id"].as_str().unwrap().to_owned();
    }
    assert!(
        gw.rpm_admission
            .try_record_provider_send(&id, "first")
            .is_ok()
    );
    assert!(
        gw.rpm_admission
            .try_record_provider_send(&id, "sibling")
            .is_err()
    );
    let store = gw.storage.providers();
    let provider = store.get(&id).await?.unwrap();
    assert!(
        store
            .mark_credential_invalid(
                &id,
                ProviderCredentialVersion {
                    provider_revision: provider.revision,
                    oauth_status_version: None
                }
            )
            .await?
    );
    let uri = format!("{path}/{id}");
    for (patch, expected) in [
        (json!({}), Some(json!(1))),
        (json!({"rpm_limit":20}), Some(json!(20))),
        (json!({"rpm_limit":0}), None),
        (json!({"rpm_limit":-1}), None),
        (json!({"rpm_limit":null}), Some(Value::Null)),
    ] {
        let (status, result) = send_json(&app, &token, Method::PATCH, &uri, Some(patch)).await?;
        if let Some(limit) = expected {
            assert_eq!(status, StatusCode::OK);
            assert_eq!(result["data"]["rpm_limit"], limit);
            assert_eq!(result["data"]["credential_status"], "invalid");
        } else {
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(store.get(&id).await?.unwrap().rpm_limit, Some(20));
        }
    }
    assert!(
        gw.rpm_admission
            .try_record_provider_send(&id, "sibling")
            .is_ok()
    );
    Ok(())
}

async fn seed_openai_provider(gw: &Gateway, name: &str) -> anyhow::Result<String> {
    let provider = gw
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: name.into(),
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
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await?;
    Ok(provider.id)
}

async fn register_manual_model(
    gw: &Gateway,
    provider_id: &str,
    model_id: &str,
    input: Vec<String>,
    output: Vec<String>,
    capabilities: Option<Vec<&str>>,
) -> anyhow::Result<()> {
    let mut metadata = json!({
        "id": model_id,
        "name": model_id,
        "limit": { "context": 128_000, "output": 8_192 },
        "modalities": { "input": input, "output": output },
        "reasoning_efforts": ["medium"],
    });
    if let Some(caps) = capabilities {
        metadata["capabilities"] = json!(caps);
    }
    gw.admin()
        .create_manual_provider_model(
            provider_id,
            model_id,
            CreateManualProviderModel {
                metadata,
                template_id: None,
            },
        )
        .await?;
    Ok(())
}

async fn create_route(
    gw: &Gateway,
    provider_id: &str,
    route_model_id: &str,
    upstream_model: &str,
    purpose: RoutePurpose,
) -> anyhow::Result<stravia_core::db::models::RouteConfig> {
    gw.admin()
        .create_model(CreateRoute {
            purpose,
            model_id: route_model_id.into(),
            display_name: Some(route_model_id.into()),
            balance: Some("traffic_equalization".into()),
            targets: vec![CreateTarget {
                provider_id: provider_id.into(),
                worker_id: None,
                worker_engine_id: None,
                model: upstream_model.into(),
                enabled: true,
                priority: Some(1),
                first_token_timeout_ms: None,
                target_retry_budget: Some(0),
                target_cooldown_ms: None,
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: Vec::new(),
            }],
            default_thinking_level: None,
            billing: None,
        })
        .await
}

/// 在同一隔离实例创建可接入的对话模型；不调用上游。
pub(super) async fn seed_chat_route(gw: &Gateway, name: &str) -> anyhow::Result<()> {
    let provider = seed_openai_provider(gw, "connect").await?;
    register_manual_model(
        gw,
        &provider,
        name,
        vec!["text".into()],
        vec!["text".into()],
        None,
    )
    .await?;
    create_route(gw, &provider, name, name, RoutePurpose::Inference).await?;
    Ok(())
}

async fn create_project_via_http(
    app: &axum::Router,
    token: &str,
    name: &str,
) -> anyhow::Result<String> {
    let (status, body) = send_json(
        app,
        token,
        Method::POST,
        "/api/v1/projects",
        Some(json!({ "name": name })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "create project failed: {body}");
    Ok(body["data"]["id"].as_str().expect("project id").to_owned())
}

#[tokio::test]
async fn project_models_expose_only_callable_models_and_client_fields() -> anyhow::Result<()> {
    let (_dir, gw, app, token) = sqlite_app_fixture(None).await?;
    let provider = seed_openai_provider(&gw, "private-provider").await?;
    register_manual_model(
        &gw,
        &provider,
        "private-engine",
        vec!["text".into(), "image".into()],
        vec!["text".into()],
        None,
    )
    .await?;
    let first = create_route(
        &gw,
        &provider,
        "first",
        "private-engine",
        RoutePurpose::Inference,
    )
    .await?;
    let second = create_route(
        &gw,
        &provider,
        "second",
        "private-engine",
        RoutePurpose::Inference,
    )
    .await?;
    for (name, ids, all, expected) in [
        ("alpha", vec![first.id.as_str()], false, vec!["first"]),
        ("beta", vec![second.id.as_str()], false, vec!["second"]),
        ("none", vec![], false, vec![]),
        ("both", vec![], true, vec!["first", "second"]),
    ] {
        let (status, created) = send_json(
            &app,
            &token,
            Method::POST,
            "/api/v1/projects",
            Some(json!({"name": name, "allow_all_models": all, "model_ids": ids})),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{created}");
        let id = created["data"]["id"].as_str().expect("project id");
        let (status, body) = send_json(
            &app,
            &token,
            Method::GET,
            &format!("/api/v1/projects/{id}/models"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        // Exercise the real gateway visibility check with a key issued to this project.
        let key = create_key_in_project(&gw, name, Some(id)).await?;
        let gateway = stravia_core::proxy::server::create_router(gw.clone());
        let (status, catalog) =
            send_json(&gateway, &key.token, Method::GET, "/v1/models", None).await?;
        assert_eq!(status, StatusCode::OK, "{catalog}");
        let visible = catalog["data"]
            .as_array()
            .expect("gateway catalog")
            .iter()
            .map(|model| model["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(visible, expected);
        let models = body["data"].as_array().expect("models");
        assert_eq!(
            models
                .iter()
                .map(|m| m["model_id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            expected
        );
        for model in models {
            assert_eq!(model["context_window"], 128000);
            assert_eq!(model["max_output_tokens"], 8192);
            assert_eq!(
                model["modalities"],
                json!({"input":["text", "image"], "output":["text"]})
            );
            assert!(!model.to_string().contains("private-"));
            for field in [
                "targets",
                "target_model",
                "target_provider",
                "balance",
                "cost",
                "api_key",
            ] {
                assert!(model.get(field).is_none(), "{model}");
            }
        }
    }
    Ok(())
}

async fn create_key_in_project(
    gw: &Gateway,
    name: &str,
    project_id: Option<&str>,
) -> anyhow::Result<stravia_core::db::models::ApiKeyWithBindings> {
    gw.admin()
        .create_api_key(CreateApiKey {
            project_id: project_id.map(str::to_owned),
            key: None,
            name: name.into(),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: true,
            spend_limit: None,
            spend_reset_policy: None,
        })
        .await
}

#[derive(Default)]
struct RecordingFetchPolicyHook {
    calls: Mutex<Vec<(String, String, String)>>,
}

#[async_trait]
impl PublicReadFetchPolicyHook for RecordingFetchPolicyHook {
    async fn evaluate(
        &self,
        request: &PublicReadFetchPolicyRequest<'_>,
    ) -> PublicReadFetchPolicyDecision {
        self.calls.lock().unwrap().push((
            request.url.to_owned(),
            request.api_key_id.to_owned(),
            request.project_id.to_owned(),
        ));
        PublicReadFetchPolicyDecision::FailClosed {
            public_message: format!("policy-checked:{}", request.project_id),
            fallback_reason: Some("test_intercept".into()),
            metadata: BTreeMap::new(),
        }
    }
}

#[tokio::test]
async fn effective_config_inherits_global_validates_routes_and_preserves_unknown_override_keys()
-> anyhow::Result<()> {
    let (_dir, gw, app, token) = sqlite_app_fixture(None).await?;
    let provider_id = seed_openai_provider(&gw, "openai-main").await?;
    register_manual_model(
        &gw,
        &provider_id,
        "text-only",
        vec!["text".into()],
        vec!["text".into()],
        None,
    )
    .await?;
    register_manual_model(
        &gw,
        &provider_id,
        "vision-a",
        vec!["text".into(), "image".into()],
        vec!["text".into()],
        None,
    )
    .await?;
    register_manual_model(
        &gw,
        &provider_id,
        "audio-stt-a",
        vec!["audio".into()],
        vec!["text".into()],
        Some(vec!["audio_transcription"]),
    )
    .await?;
    register_manual_model(
        &gw,
        &provider_id,
        "tts-a",
        vec!["text".into()],
        vec!["audio".into()],
        Some(vec!["audio_speech"]),
    )
    .await?;

    let text_route = create_route(
        &gw,
        &provider_id,
        "text-route",
        "text-only",
        RoutePurpose::Inference,
    )
    .await?;
    let vision_route = create_route(
        &gw,
        &provider_id,
        "vision-route",
        "vision-a",
        RoutePurpose::Inference,
    )
    .await?;
    let stt_route = create_route(
        &gw,
        &provider_id,
        "stt-route",
        "audio-stt-a",
        RoutePurpose::AudioTranscription,
    )
    .await?;
    let _speech_route = create_route(
        &gw,
        &provider_id,
        "speech-route",
        "tts-a",
        RoutePurpose::AudioSpeech,
    )
    .await?;

    let project_id = create_project_via_http(&app, &token, "Alpha").await?;

    // Legacy history overrides survive sibling updates but no longer affect effective config.
    gw.storage
        .projects()
        .expect("project store")
        .update_feature_overrides(
            &project_id,
            json!({
                "history_recall": { "mode": "override", "config": { "enabled": true } }
            }),
        )
        .await?;

    // Initial effective config inherits global defaults (all disabled).
    let (status, body) = send_json(
        &app,
        &token,
        Method::GET,
        &format!("/api/v1/projects/{project_id}/capabilities"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "effective-config failed: {body}");
    assert!(body["data"].get("history_recall").is_none());
    assert_eq!(body["data"]["web_search"]["mode"], "inherit");
    assert_eq!(body["data"]["web_search"]["effective"]["enabled"], false);
    assert_eq!(
        body["data"]["media_understanding"]["image"]["mode"],
        "inherit"
    );
    assert_eq!(
        body["data"]["media_understanding"]["audio"]["mode"],
        "inherit"
    );
    assert_eq!(body["data"]["media_generation"]["image"]["mode"], "inherit");
    assert_eq!(
        body["data"]["media_generation"]["speech"]["mode"],
        "inherit"
    );

    // Route purpose mismatch validations MUST fail with 400.
    // 1. Web Search rejects inference route.
    let (status, err_body) = send_json(
        &app,
        &token,
        Method::PUT,
        &format!("/api/v1/projects/{project_id}/features/web-search"),
        Some(json!({
            "mode": "override",
            "config": {
                "enabled": true,
                "backend": { "kind": "external", "route_id": text_route.model_id }
            }
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "expected 409: {err_body}");

    // 2. Image Understanding rejects text-only route.
    let (status, err_body) = send_json(
        &app,
        &token,
        Method::PUT,
        &format!("/api/v1/projects/{project_id}/features/media-understanding/image"),
        Some(json!({
            "mode": "override",
            "config": {
                "enabled": true,
                "model_id": text_route.id,
                "thinking_level": "medium"
            }
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "expected 409: {err_body}");

    // 3. Audio Understanding (stt_bridge) rejects non-STT route.
    let (status, err_body) = send_json(
        &app,
        &token,
        Method::PUT,
        &format!("/api/v1/projects/{project_id}/features/media-understanding/audio"),
        Some(json!({
            "mode": "override",
            "config": {
                "enabled": true,
                "model_id": text_route.id,
                "thinking_level": "medium",
                "mode": "stt_bridge",
                "stt_route_id": text_route.id
            }
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "expected 409: {err_body}");

    // Valid overrides succeed and preserve sibling keys in feature_overrides_json.
    let (status, body) = send_json(
        &app,
        &token,
        Method::PUT,
        &format!("/api/v1/projects/{project_id}/features/media-understanding/image"),
        Some(json!({
            "mode": "override",
            "config": {
                "enabled": true,
                "model_id": vision_route.id,
                "thinking_level": "medium"
            }
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "image override failed: {body}");
    assert_eq!(
        body["data"]["media_understanding"]["image"]["mode"],
        "override"
    );
    assert_eq!(
        body["data"]["media_understanding"]["image"]["effective"]["enabled"],
        true
    );
    assert_eq!(
        body["data"]["media_understanding"]["image"]["effective"]["model_id"],
        vision_route.id.as_str()
    );

    let (status, body) = send_json(
        &app,
        &token,
        Method::PUT,
        &format!("/api/v1/projects/{project_id}/features/media-understanding/audio"),
        Some(json!({
            "mode": "override",
            "config": {
                "enabled": true,
                "model_id": text_route.id,
                "thinking_level": "medium",
                "mode": "stt_bridge",
                "stt_route_id": stt_route.id,
                "default_language": "zh",
                "default_prompt": "transcribe clearly",
                "max_audio_duration_sec": 120
            }
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "audio override failed: {body}");
    assert_eq!(
        body["data"]["media_understanding"]["audio"]["mode"],
        "override"
    );
    assert_eq!(
        body["data"]["media_understanding"]["audio"]["effective"]["mode"],
        "stt_bridge"
    );
    assert_eq!(
        body["data"]["media_understanding"]["audio"]["effective"]["stt_route_id"],
        stt_route.id.as_str()
    );

    let (status, body) = send_json(
        &app,
        &token,
        Method::PUT,
        &format!("/api/v1/projects/{project_id}/features/media-generation/speech"),
        Some(json!({
            "mode": "override",
            "config": {
                "enabled": true
            }
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "speech override failed: {body}");
    assert_eq!(
        body["data"]["media_generation"]["speech"]["mode"],
        "override"
    );
    assert_eq!(
        body["data"]["media_generation"]["speech"]["effective"]["enabled"],
        true
    );

    // Unknown sibling key `history_recall` was preserved.
    let stored = gw.admin().get_project(&project_id).await?;
    assert_eq!(
        stored.feature_overrides["history_recall"]["config"]["enabled"],
        true
    );

    // Restoring inherit resets the override back to global default.
    let (status, body) = send_json(
        &app,
        &token,
        Method::PUT,
        &format!("/api/v1/projects/{project_id}/features/media-generation/speech"),
        Some(json!({ "mode": "inherit" })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["data"]["media_generation"]["speech"]["mode"],
        "inherit"
    );
    assert_eq!(
        body["data"]["media_generation"]["speech"]["effective"]["enabled"],
        false
    );

    Ok(())
}

#[tokio::test]
async fn media_understanding_runtime_respects_global_off_project_on_and_global_on_project_off()
-> anyhow::Result<()> {
    let (_dir, gw, app, token) = sqlite_app_fixture(None).await?;
    let provider_id = seed_openai_provider(&gw, "openai-media").await?;
    register_manual_model(
        &gw,
        &provider_id,
        "vision-a",
        vec!["text".into(), "image".into()],
        vec!["text".into()],
        None,
    )
    .await?;
    register_manual_model(
        &gw,
        &provider_id,
        "vision-b",
        vec!["text".into(), "image".into()],
        vec!["text".into()],
        None,
    )
    .await?;
    register_manual_model(
        &gw,
        &provider_id,
        "text-a",
        vec!["text".into()],
        vec!["text".into()],
        None,
    )
    .await?;
    register_manual_model(
        &gw,
        &provider_id,
        "stt-a",
        vec!["audio".into()],
        vec!["text".into()],
        Some(vec!["audio_transcription"]),
    )
    .await?;

    let vision_a = create_route(
        &gw,
        &provider_id,
        "vision-a",
        "vision-a",
        RoutePurpose::Inference,
    )
    .await?;
    let vision_b = create_route(
        &gw,
        &provider_id,
        "vision-b",
        "vision-b",
        RoutePurpose::Inference,
    )
    .await?;
    let text_a = create_route(
        &gw,
        &provider_id,
        "text-a",
        "text-a",
        RoutePurpose::Inference,
    )
    .await?;
    let stt_a = create_route(
        &gw,
        &provider_id,
        "stt-a",
        "stt-a",
        RoutePurpose::AudioTranscription,
    )
    .await?;

    let project_b = create_project_via_http(&app, &token, "Project Media B").await?;
    let key_default = create_key_in_project(&gw, "key-default", Some(DEFAULT_PROJECT_ID)).await?;
    let key_b = create_key_in_project(&gw, "key-b", Some(&project_b)).await?;
    let principal_default = Principal::new(key_default.id.clone());
    let principal_b = Principal::new(key_b.id.clone());

    let service = gw
        .media_understanding_service()
        .await
        .expect("media service");

    // 1. Global OFF + Project B ON (image=vision_b, audio=stt_bridge)
    let (status, body) = send_json(
        &app,
        &token,
        Method::PUT,
        &format!("/api/v1/projects/{project_b}/features/media-understanding/image"),
        Some(json!({
            "mode": "override",
            "config": { "enabled": true, "model_id": vision_b.id, "thinking_level": "medium" }
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "image override failed: {body}");

    let (status, body) = send_json(
        &app,
        &token,
        Method::PUT,
        &format!("/api/v1/projects/{project_b}/features/media-understanding/audio"),
        Some(json!({
            "mode": "override",
            "config": {
                "enabled": true,
                "model_id": text_a.id,
                "thinking_level": "medium",
                "mode": "stt_bridge",
                "stt_route_id": stt_a.id,
                "default_language": "en",
                "max_audio_duration_sec": 90
            }
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "audio override failed: {body}");

    // Default project sees both disabled (model_id_for_principal is None).
    assert_eq!(
        service
            .model_id_for_principal(&principal_default, stravia_media::MediaKind::Image)
            .await,
        None
    );
    assert_eq!(
        service
            .model_id_for_principal(&principal_default, stravia_media::MediaKind::Audio)
            .await,
        None
    );
    // Project B resolves its own image & audio models even while global is OFF!
    assert_eq!(
        service
            .model_id_for_principal(&principal_b, stravia_media::MediaKind::Image)
            .await
            .as_deref(),
        Some(vision_b.id.as_str())
    );
    assert_eq!(
        service
            .model_id_for_principal(&principal_b, stravia_media::MediaKind::Audio)
            .await
            .as_deref(),
        Some(text_a.id.as_str())
    );
    let audio_b = gw
        .effective_project_config()
        .resolve_audio_config_for_principal(&principal_b)
        .await?;
    assert_eq!(
        audio_b.mode,
        stravia_media::admin::AudioUnderstandingMode::SttBridge
    );
    assert_eq!(audio_b.stt_route_id.as_deref(), Some(stt_a.id.as_str()));
    assert_eq!(audio_b.default_language.as_deref(), Some("en"));
    assert_eq!(audio_b.max_audio_duration_sec, Some(90));

    // 2. Turn Global Image ON with vision_a, override Project B Image OFF.
    let (status, _) = send_json(
        &app,
        &token,
        Method::PUT,
        "/api/v1/media-understanding/image",
        Some(
            json!({"revision":gw.admin().get_media_understanding_config().await?.image.revision,
                "enabled": true,
                "model_id": vision_a.id,
                "thinking_level": "medium"
            }),
        ),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = send_json(
        &app,
        &token,
        Method::PUT,
        &format!("/api/v1/projects/{project_b}/features/media-understanding/image"),
        Some(json!({
            "mode": "override",
            "config": { "enabled": false, "model_id": vision_b.id, "thinking_level": "medium" }
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);

    // Default inherits global ON (vision_a); Project B is OFF.
    assert_eq!(
        service
            .model_id_for_principal(&principal_default, stravia_media::MediaKind::Image)
            .await
            .as_deref(),
        Some(vision_a.id.as_str())
    );
    assert_eq!(
        service
            .model_id_for_principal(&principal_b, stravia_media::MediaKind::Image)
            .await,
        None
    );

    Ok(())
}

#[tokio::test]
async fn media_generation_runtime_respects_per_project_overrides_and_routes() -> anyhow::Result<()>
{
    let (_dir, gw, app, token) = sqlite_app_fixture(None).await?;
    let provider_id = seed_openai_provider(&gw, "openai-gen").await?;
    register_manual_model(
        &gw,
        &provider_id,
        "tts-a",
        vec!["text".into()],
        vec!["audio".into()],
        Some(vec!["audio_speech"]),
    )
    .await?;
    register_manual_model(
        &gw,
        &provider_id,
        "tts-b",
        vec!["text".into()],
        vec!["audio".into()],
        Some(vec!["audio_speech"]),
    )
    .await?;

    let _speech_a = create_route(
        &gw,
        &provider_id,
        "speech-a",
        "tts-a",
        RoutePurpose::AudioSpeech,
    )
    .await?;
    let _speech_b = create_route(
        &gw,
        &provider_id,
        "speech-b",
        "tts-b",
        RoutePurpose::AudioSpeech,
    )
    .await?;

    let project_b = create_project_via_http(&app, &token, "Project Gen B").await?;
    let key_default = create_key_in_project(&gw, "key-default", Some(DEFAULT_PROJECT_ID)).await?;
    let key_b = create_key_in_project(&gw, "key-b", Some(&project_b)).await?;
    let principal_default = Principal::new(key_default.id.clone());
    let principal_b = Principal::new(key_b.id.clone());

    // 1. Global OFF + Project B Speech ON
    let (status, _) = send_json(
        &app,
        &token,
        Method::PUT,
        &format!("/api/v1/projects/{project_b}/features/media-generation/speech"),
        Some(json!({
            "mode": "override",
            "config": { "enabled": true }
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);

    let cfg_default = gw
        .effective_project_config()
        .resolve_media_generation_for_principal(&principal_default)
        .await?;
    let cfg_b = gw
        .effective_project_config()
        .resolve_media_generation_for_principal(&principal_b)
        .await?;
    assert!(!cfg_default.speech.enabled);
    assert!(cfg_b.speech.enabled);

    // 2. Global Speech ON + Project B keeps its enablement override
    let (status, _) = send_json(
        &app,
        &token,
        Method::PUT,
        "/api/v1/media-generation/config",
        Some(
            json!({"revision":gw.admin().get_media_generation_config().await?.revision,
                "image": { "enabled": false },
                "speech": { "enabled": true }
            }),
        ),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);

    let cfg_default = gw
        .effective_project_config()
        .resolve_media_generation_for_principal(&principal_default)
        .await?;
    let cfg_b = gw
        .effective_project_config()
        .resolve_media_generation_for_principal(&principal_b)
        .await?;
    assert!(cfg_default.speech.enabled);
    assert!(cfg_b.speech.enabled);

    // 3. Global Speech ON + Project B Speech OFF
    let (status, _) = send_json(
        &app,
        &token,
        Method::PUT,
        &format!("/api/v1/projects/{project_b}/features/media-generation/speech"),
        Some(json!({
            "mode": "override",
            "config": { "enabled": false }
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);

    let cfg_default = gw
        .effective_project_config()
        .resolve_media_generation_for_principal(&principal_default)
        .await?;
    let cfg_b = gw
        .effective_project_config()
        .resolve_media_generation_for_principal(&principal_b)
        .await?;
    assert!(cfg_default.speech.enabled);
    assert!(!cfg_b.speech.enabled);

    // Verify StraviaGenerate public tool reflects per-project effective availability & schema.
    let generate_tool = gw
        .public_tool_registry()
        .internal_tools()
        .into_iter()
        .find(|tool| tool.name() == "StraviaGenerate")
        .expect("StraviaGenerate public tool");
    let ctx_default = stravia_core::public_tools::ToolContext::new(key_default.id.clone())
        .with_project_id(DEFAULT_PROJECT_ID.to_owned());
    let ctx_b = stravia_core::public_tools::ToolContext::new(key_b.id.clone())
        .with_project_id(project_b.clone());
    assert!(generate_tool.available(&ctx_default).await?);
    assert!(!generate_tool.available(&ctx_b).await?);

    Ok(())
}

#[tokio::test]
async fn web_search_and_public_read_fetch_policy_hook_receive_exact_project_id()
-> anyhow::Result<()> {
    let hook = Arc::new(RecordingFetchPolicyHook::default());
    let (_dir, gw, app, token) = sqlite_app_fixture(Some(hook.clone())).await?;

    let project_b = create_project_via_http(&app, &token, "Project Search B").await?;
    let key_default = create_key_in_project(&gw, "key-default", Some(DEFAULT_PROJECT_ID)).await?;
    let key_b = create_key_in_project(&gw, "key-b", Some(&project_b)).await?;

    // Override Project B web_search enabled = true (even while global web_search is OFF!).
    // Persist directly via feature_overrides_json to test runtime resolution independent of external search vendor plugins.
    gw.storage
        .projects()
        .expect("project store")
        .update_feature_overrides(
            &project_b,
            json!({
                "web_search": {
                    "mode": "override",
                    "config": {
                        "enabled": true,
                        "backend": { "kind": "external", "route_id": "search-route-b" }
                    }
                }
            }),
        )
        .await?;

    let principal_default = Principal::new(key_default.id.clone());
    let principal_b = Principal::new(key_b.id.clone());

    let ws_default = gw
        .effective_project_config()
        .resolve_web_search_for_principal(&principal_default)
        .await?;
    let ws_b = gw
        .effective_project_config()
        .resolve_web_search_for_principal(&principal_b)
        .await?;
    assert!(!ws_default.enabled);
    assert!(ws_b.enabled);
    assert_eq!(
        ws_b.backend,
        Some(stravia_web_search::WebSearchBackendDraft::External {
            route_id: Some("search-route-b".into()),
        })
    );

    // Invoke StraviaRead via public tool seam on a public URL for Project B's key — even with Global Web Search OFF,
    // Project B has networking enabled so PublicReadFetchPolicyHook MUST be called with exact project_id.
    let read_tool = gw
        .public_tool_registry()
        .internal_tools()
        .into_iter()
        .find(|tool| tool.name() == "StraviaRead")
        .expect("StraviaRead public tool");

    let ctx_b = stravia_core::public_tools::ToolContext::new(key_b.id.clone())
        .with_project_id(project_b.clone());
    let output_b = read_tool
        .call(json!({ "path": "https://example.com/project-b" }), &ctx_b)
        .await;
    match output_b {
        Ok(out) => {
            assert!(out.is_error, "expected fail-closed policy error output");
            assert!(
                out.structured_content
                    .to_string()
                    .contains(&format!("policy-checked:{project_b}")),
                "unexpected output: {}",
                out.structured_content
            );
        }
        Err(err) => {
            assert!(
                err.message.contains(&format!("policy-checked:{project_b}")),
                "unexpected error: {}",
                err.message
            );
        }
    }

    // Calling StraviaRead for Default project's key (where web_search is still OFF) is rejected before fetch policy.
    let ctx_default = stravia_core::public_tools::ToolContext::new(key_default.id.clone())
        .with_project_id(DEFAULT_PROJECT_ID.to_owned());
    let output_default = read_tool
        .call(
            json!({ "path": "https://example.com/default-blocked" }),
            &ctx_default,
        )
        .await;
    let rejected_default = match output_default {
        Ok(out) => out.is_error,
        Err(_) => true,
    };
    assert!(rejected_default, "default project key should be rejected");

    let recorded = hook.calls.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, "https://example.com/project-b");
    assert_eq!(recorded[0].1, key_b.id);
    assert_eq!(recorded[0].2, project_b);

    Ok(())
}
