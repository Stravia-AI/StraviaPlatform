use super::*;

async fn add_test_inference_route(
    gateway: &Gateway,
) -> anyhow::Result<stravia_core::db::models::RouteConfig> {
    let provider = gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some("Target Status Provider".into()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some("openai-compatible".into()),
                base_url: "https://example.test/v1".into(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::None,
            vendor_options: Default::default(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await?;
    gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "upstream-model",
            CreateManualProviderModel {
                metadata: serde_json::json!({
                    "id": "upstream-model",
                    "name": "Upstream Model",
                    "modalities": {"input": ["text"], "output": ["text"]}
                }),
                template_id: None,
            },
        )
        .await?;
    gateway
        .admin()
        .create_model(CreateRoute {
            model_id: "statused-model".into(),
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            display_name: None,
            balance: None,
            targets: vec![stravia_core::db::models::CreateTarget {
                provider_id: provider.id,
                worker_id: None,
                worker_engine_id: None,
                model: "upstream-model".into(),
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
}

#[tokio::test]
async fn platform_generation_http_preserves_public_prompts_and_titles() -> anyhow::Result<()> {
    use stravia_core::{
        model_turn::InMemoryModelTurnExecutor, platform_llm::UpdatePlatformLlmConfig,
    };
    use stravia_runtime_contract::protocol::ir::AiResponse;
    let dir = tempfile::tempdir()?;
    let mut gateway = memory_gateway(dir.path()).await?;
    stravia_core::plugin::test_support::install_distributed_vendor(&gateway, "antigravity").await?;
    let route = add_test_inference_route(&gateway).await?;
    gateway
        .admin()
        .update_platform_llm_config(UpdatePlatformLlmConfig {
            route_id: Some(route.id.into()),
        })
        .await?;
    // 首个响应是标题；两个生成分组各两次无效输出，强制走真实插件本地回退。
    let title = "Fix Bearer token forwarding";
    gateway.model_turn = Arc::new(InMemoryModelTurnExecutor::scripted(
        [title, "{}", "{}", "{}", "{}"]
            .into_iter()
            .enumerate()
            .map(|(i, text)| {
                let mut result = AiResponse::new(format!("response-{i}"), "statused-model");
                result.push_output_text(text);
                result
            }),
    ));
    let app = create_unprotected_router(gateway);
    let post = |path: &str, body: serde_json::Value| {
        let req = Request::post(format!("/api/v1/platform-llm/{path}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let app = app.clone();
        async move {
            let response = app.oneshot(req).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["data"].take()
        }
    };
    let result = post(
        "conversation-title",
        serde_json::json!({"api_key_id":"test-id","user_message":"Explain token forwarding"}),
    )
    .await;
    assert_eq!(result["title"], title);
    for (group, key, marker) in [
        ("acp_prompt", "acp_append_prompt", "file://"),
        ("opencode_prompt", "opencode_append_prompt", "<env>"),
    ] {
        let result = post(
            "provider-config-group",
            serde_json::json!({"vendor_id":"antigravity","group_id":group}),
        )
        .await;
        assert_eq!(result["fallback_applied"], true);
        assert!(result["values"][key].as_str().unwrap().contains(marker));
    }
    Ok(())
}

#[tokio::test]
async fn model_target_statuses_stay_behind_admin_auth() -> anyhow::Result<()> {
    stravia_core::test_support::enable_shared_test_cache();
    let data_dir = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .await?;
    add_test_inference_route(&gateway).await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let app = desktop_admin_router(gateway, auth.clone());

    let denied = app
        .clone()
        .oneshot(Request::get("/api/v1/models/statused-model/target-statuses").body(Body::empty())?)
        .await?;
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

    let tokens = auth.login_native().await?;
    let allowed = app
        .clone()
        .oneshot(
            Request::get("/api/v1/models/statused-model/target-statuses")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(allowed.status(), StatusCode::OK);

    let missing = app
        .oneshot(
            Request::get("/api/v1/models/no-such-model/target-statuses")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    let body = to_bytes(missing.into_body(), usize::MAX).await?;
    let payload: serde_json::Value = serde_json::from_slice(&body)?;
    assert!(payload["message"].is_string());
    assert!(payload.get("data").is_none());
    Ok(())
}

#[tokio::test]
async fn route_purpose_http_contract_rejects_invalid_and_mismatched_writes() -> anyhow::Result<()> {
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    let provider = gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some("Modality contract".into()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some("openai-compatible".into()),
                base_url: "https://example.test/v1".into(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::None,
            vendor_options: Default::default(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await?;
    gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "vision",
            CreateManualProviderModel {
                metadata: serde_json::json!({
                    "id": "vision",
                    "modalities": {"input": ["text", "image"], "output": ["text"]}
                }),
                template_id: None,
            },
        )
        .await?;
    let app = create_unprotected_router(gateway);
    let base = serde_json::json!({
        "model_id": "modality-contract",
        "targets": [{"backend_kind": "provider", "provider_id": provider.id, "model": "vision"}]
    });
    for modality in [
        None,
        Some(serde_json::Value::Null),
        Some(serde_json::json!("audio")),
        Some(serde_json::json!("text")),
        Some(serde_json::json!("image")),
    ] {
        let mut input = base.clone();
        if let Some(modality) = modality {
            input["purpose"] = modality;
        }
        let response = app
            .clone()
            .oneshot(
                Request::post("/api/v1/models")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&input)?))?,
            )
            .await?;
        assert!(response.status().is_client_error());
    }

    let mut input = base;
    input["purpose"] = serde_json::json!("image_generation");
    let mismatch = app
        .clone()
        .oneshot(
            Request::post("/api/v1/models")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&input)?))?,
        )
        .await?;
    assert_eq!(mismatch.status(), StatusCode::BAD_REQUEST);
    let envelope: serde_json::Value =
        serde_json::from_slice(&to_bytes(mismatch.into_body(), usize::MAX).await?)?;
    assert_eq!(envelope["code"], "ROUTE_PURPOSE_MISMATCH");
    assert_eq!(envelope["params"]["provider_id"], provider.id);
    assert_eq!(envelope["params"]["model_id"], "vision");
    assert_eq!(envelope["params"]["purpose"], "image_generation");

    let listed = app
        .clone()
        .oneshot(Request::get("/api/v1/models").body(Body::empty())?)
        .await?;
    assert_eq!(listed.status(), StatusCode::OK);
    let listed: serde_json::Value =
        serde_json::from_slice(&to_bytes(listed.into_body(), usize::MAX).await?)?;
    assert!(
        listed["data"]["items"]
            .as_array()
            .expect("Route list")
            .iter()
            .all(|route| route["model_id"] != "modality-contract")
    );

    input["purpose"] = serde_json::json!("inference");
    let created = app
        .clone()
        .oneshot(
            Request::post("/api/v1/models")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&input)?))?,
        )
        .await?;
    assert_eq!(created.status(), StatusCode::OK);
    let route: serde_json::Value =
        serde_json::from_slice(&to_bytes(created.into_body(), usize::MAX).await?)?;
    let route_id = route["data"]["model_id"].as_str().unwrap();
    let read = app
        .clone()
        .oneshot(Request::get(format!("/api/v1/models/{route_id}")).body(Body::empty())?)
        .await?;
    assert_eq!(read.status(), StatusCode::OK);
    let read: serde_json::Value =
        serde_json::from_slice(&to_bytes(read.into_body(), usize::MAX).await?)?;
    assert_eq!(read["data"]["purpose"], "inference");
    assert!(read["data"].get("image_generation_bound").is_none());
    assert!(read["data"].get("speech_generation_bound").is_none());
    assert_eq!(read["data"]["targets"][0]["purpose_mismatch"], false);

    let null_update = app
        .oneshot(
            Request::patch(format!("/api/v1/models/{route_id}"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"purpose":null}"#))?,
        )
        .await?;
    assert!(null_update.status().is_client_error());
    Ok(())
}

#[tokio::test]
async fn route_atomic_snapshot_create_disabled_patch_and_id_boundary() -> anyhow::Result<()> {
    use serde_json::{Value, json};
    let dir = tempfile::tempdir()?;
    let gateway = memory_gateway(dir.path()).await?;
    let provider = route_bind_provider(&gateway).await?;
    let app = create_unprotected_router(gateway.clone());
    let input = |name: &str| json!({"model_id":"Public","purpose":"inference","is_enabled":false,"snapshots":[{"provider_id":provider.id,"model":name}],"targets":[{"backend_kind":"provider","provider_id":provider.id,"model":name}]});
    let send = |body: Value| {
        app.clone().oneshot(
            Request::post("/api/v1/models")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
    };
    let mut invalid = input("new");
    invalid["is_enabled"] = Value::Null;
    assert!(send(invalid).await?.status().is_client_error());
    let undeclared = send(input("new")).await?;
    assert!(undeclared.status().is_client_error());
    let error: Value =
        serde_json::from_slice(&to_bytes(undeclared.into_body(), usize::MAX).await?)?;
    assert_eq!(error["code"], "ROUTE_PURPOSE_MISMATCH");
    assert!(
        gateway
            .storage
            .provider_models()
            .get(&provider.id, "new")
            .await?
            .is_none()
    );
    let created = send(input("openai/gpt-3.5-turbo")).await?;
    let status = created.status();
    let created: Value = serde_json::from_slice(&to_bytes(created.into_body(), usize::MAX).await?)?;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["data"]["is_enabled"], false);
    assert!(
        !gateway
            .storage
            .routes()
            .get("Public")
            .await?
            .unwrap()
            .is_enabled
    );
    assert!(
        gateway
            .storage
            .provider_models()
            .get(&provider.id, "openai/gpt-3.5-turbo")
            .await?
            .is_some()
    );
    let duplicate = send(input("openai/gpt-4o")).await?;
    assert_eq!(duplicate.status(), StatusCode::CONFLICT);
    let error: stravia_api_contract::ErrorEnvelope =
        serde_json::from_slice(&to_bytes(duplicate.into_body(), usize::MAX).await?)?;
    assert_eq!(error.code, "ROUTE_ID_CONFLICT");
    assert_eq!(error.params, Some(json!({"route_id": "Public"})));
    assert!(
        gateway
            .storage
            .provider_models()
            .get(&provider.id, "openai/gpt-4o")
            .await?
            .is_none()
    );
    let record_id = created["data"]["id"].as_str().unwrap();
    for path in [
        format!("/api/v1/models/{record_id}"),
        "/api/v1/models/public".into(),
        "/api/v1/routes".into(),
        "/api/v1/routes/Public".into(),
    ] {
        assert_eq!(
            app.clone()
                .oneshot(Request::get(path).body(Body::empty())?)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    let patch = app
        .oneshot(
            Request::patch("/api/v1/models/Public")
                .header("content-type", "application/json")
                .body(Body::from(input("openai/gpt-4o-mini").to_string()))?,
        )
        .await?;
    assert_eq!(patch.status(), StatusCode::OK);
    let route = gateway.admin().get_model("Public").await?;
    assert_eq!(route.targets[0].model_str(), "openai/gpt-4o-mini");
    assert!(!route.is_enabled);
    Ok(())
}

#[tokio::test]
async fn route_snapshot_requires_separate_model_permission() -> anyhow::Result<()> {
    use stravia_admin::identity::{
        AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef, AuthorizationDenied,
    };
    struct Restricted;
    #[async_trait::async_trait]
    impl AdminAuthorizer for Restricted {
        async fn authorize(
            &self,
            _: &AdminPrincipal,
            _: AdminAction,
            resource: &AdminResourceRef<'_>,
        ) -> Result<(), AuthorizationDenied> {
            if resource.kind == "provider_model" {
                return Err(AuthorizationDenied::forbidden("denied", "Denied"));
            }
            Ok(())
        }
    }
    let dir = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: dir.path().to_path_buf(),
        ..Default::default()
    })
    .await?;
    let provider = route_bind_provider(&gateway).await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let token = auth.login_native().await?;
    let mut state = AdminHttpState::single_admin(auth, AdminMode::Desktop);
    state.authorizer = Arc::new(Restricted);
    let app = create_router(
        gateway.clone(),
        state,
        Arc::new(CeCapabilityProvider),
        None,
        None,
        None,
    );
    let response=app.oneshot(Request::post("/api/v1/models").header("authorization",format!("Bearer {}",token.access_token)).header("content-type","application/json").body(Body::from(serde_json::json!({"model_id":"denied","purpose":"inference","snapshots":[{"provider_id":provider.id,"model":"new"}],"targets":[{"backend_kind":"provider","provider_id":provider.id,"model":"new"}]}).to_string()))?).await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(gateway.storage.routes().get("denied").await?.is_none());
    assert!(
        gateway
            .storage
            .provider_models()
            .get(&provider.id, "new")
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn route_unknown_fields_are_rejected_before_writing() -> anyhow::Result<()> {
    use serde_json::{Value, json};
    let dir = tempfile::tempdir()?;
    let gateway = memory_gateway(dir.path()).await?;
    let provider = route_bind_provider(&gateway).await?;
    let app = create_unprotected_router(gateway.clone());
    let create = json!({"model_id":"strict","purpose":"inference",
        "snapshots":[{"provider_id":provider.id,"model":"openai/gpt-3.5-turbo"}],
        "targets":[{"backend_kind":"provider","provider_id":provider.id,"model":"openai/gpt-3.5-turbo"}]});
    let submit = |request: axum::http::request::Builder, body: Value| {
        app.clone().oneshot(
            request
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
    };
    async fn rejected(response: axum::response::Response) -> anyhow::Result<()> {
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
        assert_eq!(body["code"], "HTTP_422");
        assert_eq!(body["commit_state"], "none");
        assert_eq!(body["retryable"], false);
        Ok(())
    }
    for field in ["enabled", "typo"] {
        let mut body = create.clone();
        body[field] = json!(false);
        rejected(submit(Request::post("/api/v1/models"), body).await?).await?;
    }
    assert!(gateway.storage.routes().get("strict").await?.is_none());
    assert!(
        gateway
            .storage
            .provider_models()
            .get(&provider.id, "openai/gpt-3.5-turbo")
            .await?
            .is_none()
    );
    assert_eq!(
        submit(Request::post("/api/v1/models"), create)
            .await?
            .status(),
        StatusCode::OK
    );
    rejected(
        submit(
            Request::patch("/api/v1/models/strict"),
            json!({"is_enabld":false,"display_name":"ignored"}),
        )
        .await?,
    )
    .await?;
    assert!(
        gateway
            .admin()
            .get_model("strict")
            .await?
            .display_name
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn route_action_names_remain_addressable() -> anyhow::Result<()> {
    use serde_json::{Value, json};
    let dir = tempfile::tempdir()?;
    let gateway = memory_gateway(dir.path()).await?;
    let provider = route_bind_provider(&gateway).await?;
    let app = create_unprotected_router(gateway);
    for id in ["bind", "bind-batch", "unbind"] {
        let path = format!("/api/v1/models/{id}");
        let input = json!({"model_id":id,"purpose":"inference","is_enabled":false,
            "snapshots":[{"provider_id":provider.id,"model":"openai/gpt-3.5-turbo"}],
            "targets":[{"backend_kind":"provider","provider_id":provider.id,"model":"openai/gpt-3.5-turbo"}]});
        let created = app
            .clone()
            .oneshot(
                Request::post("/api/v1/models")
                    .header("content-type", "application/json")
                    .body(Body::from(input.to_string()))?,
            )
            .await?;
        assert_eq!(created.status(), StatusCode::OK);
        let patch = app
            .clone()
            .oneshot(
                Request::patch(&path)
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"display_name":"Edited"}"#))?,
            )
            .await?;
        assert_eq!(patch.status(), StatusCode::OK);
        let response = app
            .clone()
            .oneshot(Request::get(&path).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
        assert_eq!(body["data"]["model_id"], id);
        assert_eq!(body["data"]["display_name"], "Edited");
        assert_eq!(body["data"]["is_enabled"], false);
        assert_eq!(
            app.clone()
                .oneshot(Request::delete(&path).body(Body::empty())?)
                .await?
                .status(),
            StatusCode::NO_CONTENT
        );
    }
    Ok(())
}

async fn route_bind_provider(gateway: &Gateway) -> anyhow::Result<Provider> {
    gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some("Route Bind Provider".to_string()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".to_string(),
                channel: "default".to_string(),
                protocol: Some("openai-compatible".into()),
                base_url: "https://example.test/v1".to_string(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::None,
            vendor_options: Default::default(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await
}

#[tokio::test]
async fn route_bind_endpoint_owns_one_click_target_creation() -> anyhow::Result<()> {
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    let provider = route_bind_provider(&gateway).await?;
    gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "route-model",
            CreateManualProviderModel {
                metadata: serde_json::json!({
                    "id": "route-model",
                    "name": "Route Model",
                    "modalities": {"input": ["text"], "output": ["text"]}
                }),
                template_id: None,
            },
        )
        .await?;
    let app = create_unprotected_router(gateway);
    let body = serde_json::to_vec(&serde_json::json!({
        "backend_kind": "provider",
        "provider_id": provider.id,
        "model": "route-model"
    }))?;

    for _ in 0..2 {
        let response = app
            .clone()
            .oneshot(
                Request::post("/api/v1/models/actions/bind")
                    .header("content-type", "application/json")
                    .body(Body::from(body.clone()))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
    }

    let response = app
        .oneshot(Request::get("/api/v1/models").body(Body::empty())?)
        .await?;
    let response_body = to_bytes(response.into_body(), usize::MAX).await?;
    let routes: serde_json::Value = serde_json::from_slice(&response_body)?;
    assert_eq!(routes["data"]["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(routes["data"]["items"][0]["model_id"], "route-model");
    assert_eq!(routes["data"]["items"][0]["purpose"], "inference");
    assert_eq!(
        routes["data"]["items"][0]["targets"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    Ok(())
}

#[tokio::test]
async fn batch_bind_http_distinguishes_item_errors_storage_and_committed_refresh_failure()
-> anyhow::Result<()> {
    use serde_json::{Value, json};
    use stravia_core::storage::SqliteStorage;

    async fn post(app: &Router, items: Value) -> anyhow::Result<(StatusCode, Value)> {
        let response = app
            .clone()
            .oneshot(
                Request::post("/api/v1/models/actions/bind-batch")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&json!({"items":items}))?))?,
            )
            .await?;
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await?;
        Ok((
            status,
            if body.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&body)?
            },
        ))
    }

    let directory = tempfile::tempdir()?;
    let pool = stravia_core::test_support::migrated_sqlite_file_pool(directory.path()).await?;
    let gateway = Gateway::from_storage(
        GatewayConfig {
            data_dir: directory.path().to_path_buf(),
            ..Default::default()
        },
        Arc::new(SqliteStorage::from_pool(pool.clone())),
    )
    .await?;
    let provider = route_bind_provider(&gateway).await?;
    gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "chat",
            CreateManualProviderModel {
                metadata: json!({"id":"chat", "modalities":{"input":["text"],"output":["text"]}}),
                template_id: None,
            },
        )
        .await?;
    let app = create_unprotected_router(gateway.clone());
    let item = json!({"backend_kind":"provider", "provider_id":provider.id, "model":"chat"});
    for items in [json!([]), json!(vec![item.clone(); 1025])] {
        let (status, body) = post(&app, items).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "BATCH_BIND_INVALID_SIZE");
        assert_eq!(body["params"], json!({"min":1,"max":1024}));
    }
    for (field, value, status, code) in [
        (
            "route_id",
            " ",
            StatusCode::BAD_REQUEST,
            "ROUTE_BIND_FAILED",
        ),
        (
            "model",
            "missing",
            StatusCode::NOT_FOUND,
            "PROVIDER_MODEL_NOT_FOUND",
        ),
        (
            "provider_id",
            "unknown",
            StatusCode::NOT_FOUND,
            "PROVIDER_NOT_FOUND",
        ),
    ] {
        let mut invalid = item.clone();
        invalid[field] = json!(value);
        let (actual, body) = post(&app, json!([item, invalid])).await?;
        assert_eq!(actual, status, "{body}");
        assert_eq!(body["code"], code);
        assert_eq!(body["params"]["item_index"], 1);
        assert!(gateway.storage.routes().get("chat").await?.is_none());
    }
    let (status, body) = post(&app, json!([item])).await?;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(body.is_null());
    assert!(gateway.storage.routes().get("chat").await?.is_some());

    // epoch 与路由同事务写入；拒绝更新应回滚整批，不是提交后刷新失败。
    let mut tx = pool.begin_write().await?;
    sqlx::query("CREATE TRIGGER reject_epoch BEFORE INSERT ON settings WHEN NEW.name = 'config_epoch' BEGIN SELECT RAISE(ABORT, 'epoch update failed'); END")
        .execute(&mut *tx).await?;
    tx.commit().await?;
    let mut next = item.clone();
    next["route_id"] = json!("committed");
    next["purpose"] = json!("inference");
    let (status, body) = post(&app, json!([next])).await?;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["code"], "STORAGE_ERROR");
    assert!(!body.to_string().contains("epoch update failed"));
    assert!(gateway.storage.routes().get("committed").await?.is_none());

    // 旧路由的映射无法解码，只让提交后的全量刷新失败，不影响新路由写入和读取。
    let mut tx = pool.begin_write().await?;
    sqlx::query("DROP TRIGGER reject_epoch")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE model_backends SET thinking_level_map = '[null]' \
         WHERE model_id = (SELECT id FROM models WHERE model_id = 'chat')",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let (status, body) = post(&app, json!([next])).await?;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["code"], "BATCH_BIND_REFRESH_FAILED", "{body}");
    assert!(body["params"]["item_index"].is_null());
    assert_eq!(body["commit_state"], "committed");
    assert_eq!(body["retryable"], false);
    assert!(gateway.storage.routes().get("committed").await?.is_some());
    let response = app
        .clone()
        .oneshot(
            Request::patch("/api/v1/models/committed")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"is_enabled":false}"#))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
    assert_eq!(body["code"], "OPERATION_COMMITTED");
    assert_eq!(body["commit_state"], "committed");
    assert_eq!(body["retryable"], false);
    assert!(
        !gateway
            .storage
            .routes()
            .get("committed")
            .await?
            .unwrap()
            .is_enabled
    );

    pool.close().await;
    let (status, body) = post(&app, json!([item])).await?;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(body["params"]["item_index"].is_null());
    assert_eq!(body["code"], "STORAGE_ERROR");
    Ok(())
}

#[tokio::test]
async fn target_group_thinking_map_endpoints_update_shared_members_and_preserve_custom()
-> anyhow::Result<()> {
    stravia_core::test_support::enable_shared_test_cache();
    let directory = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        ..Default::default()
    })
    .await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let tokens = auth.login_native().await?;
    let app = desktop_admin_router(gateway.clone(), auth);

    let admin = gateway.admin();
    let mut provider_ids = Vec::new();
    for name in ["Pool 1", "Pool 2"] {
        let provider = admin
            .create_provider(stravia_core::db::models::CreateProvider {
                name: Some(name.into()),
                source: stravia_core::db::models::ProviderSourceInput::Custom {
                    vendor: "custom".into(),
                    channel: "default".into(),
                    protocol: Some("anthropic-messages".into()),
                    base_url: "http://127.0.0.1:9".into(),
                    models_source: None,
                    static_models: None,
                },
                credential: stravia_core::db::models::ProviderCredentialInput::None,
                vendor_options: Default::default(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            })
            .await?;
        admin
            .create_manual_provider_model(
                &provider.id,
                "shared-model",
                stravia_core::provider_models::CreateManualProviderModel {
                    template_id: None,
                    metadata: serde_json::json!({
                        "id": "shared-model",
                        "modalities": { "input": ["text"], "output": ["text"] },
                        "reasoning_efforts": ["none", "medium", "high"]
                    }),
                },
            )
            .await?;
        provider_ids.push(provider.id);
    }

    let hidden_all = [
        "off", "minimal", "low", "medium", "high", "xhigh", "max",
    ]
    .into_iter()
    .map(|level| serde_json::json!({ "level": level, "control": { "type": "hidden" }, "source": "overridden" }))
    .collect::<Vec<_>>();

    let create_response = app
        .clone()
        .oneshot(
            Request::post("/api/v1/models")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "model_id": "group-route",
                        "purpose": "inference",
                        "targets": [
                            {
                                "backend_kind": "provider",
                                "provider_id": provider_ids[0],
                                "model": "shared-model",
                                "enabled": true,
                                "priority": 0,
                                "first_token_timeout_ms": 300000,
                                "config_mode": "shared",
                                "thinking_level_map": hidden_all,
                            },
                            {
                                "backend_kind": "provider",
                                "provider_id": provider_ids[1],
                                "model": "shared-model",
                                "enabled": true,
                                "priority": 0,
                                "first_token_timeout_ms": 60000,
                                "config_mode": "custom",
                                "thinking_level_map": hidden_all,
                            }
                        ]
                    })
                    .to_string(),
                ))?,
        )
        .await?;
    assert_eq!(create_response.status(), StatusCode::OK);

    let regen_response = app
        .clone()
        .oneshot(
            Request::post("/api/v1/models/group-route/target-groups/thinking-map/regenerate")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "enabled": true,
                        "priority": 0,
                        "model": "shared-model",
                        "include_custom": false
                    })
                    .to_string(),
                ))?,
        )
        .await?;
    assert_eq!(regen_response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(regen_response.into_body(), usize::MAX).await?)?;
    let targets = body["data"]["targets"].as_array().expect("targets array");
    let shared = targets
        .iter()
        .find(|t| t["provider_id"] == provider_ids[0])
        .expect("shared target");
    let custom = targets
        .iter()
        .find(|t| t["provider_id"] == provider_ids[1])
        .expect("custom target");
    assert_eq!(shared["config_mode"], "shared");
    assert_eq!(custom["config_mode"], "custom");
    assert_eq!(
        shared["thinking_level_map"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["level"] == "high")
            .unwrap()["control"]["value"],
        "high"
    );
    assert_eq!(
        custom["thinking_level_map"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["level"] == "high")
            .unwrap()["control"]["type"],
        "hidden"
    );

    let reset_response = app
        .clone()
        .oneshot(
            Request::post("/api/v1/models/group-route/target-groups/thinking-map/reset")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "enabled": true,
                        "priority": 0,
                        "model": "shared-model",
                        "level": "high",
                        "include_custom": true
                    })
                    .to_string(),
                ))?,
        )
        .await?;
    assert_eq!(reset_response.status(), StatusCode::OK);
    let reset_body: serde_json::Value =
        serde_json::from_slice(&to_bytes(reset_response.into_body(), usize::MAX).await?)?;
    let custom_after = reset_body["data"]["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["provider_id"] == provider_ids[1])
        .unwrap();
    assert_eq!(
        custom_after["thinking_level_map"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["level"] == "high")
            .unwrap()["control"]["value"],
        "high"
    );

    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn polymorphic_models_http_api_bind_unbind_target_statuses_and_409_blockers()
-> anyhow::Result<()> {
    use stravia_worker::{ControlFrame, WorkerControlStream};
    use stravia_worker_contract::{
        HardwareSnapshot, Hello, ModelCapabilityMetadata, ModelInstallState, ModelPurposeKind,
        NodeSnapshot, PlatformToWorkerMessage, ProtocolVersion, RuntimeId, RuntimeSnapshot,
        StorageSnapshot, TelemetrySnapshot, WorkerEngineId, WorkerModelId, WorkerModelSnapshot,
        WorkerToPlatformMessage,
    };

    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    let provider = gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some("Hybrid Audio Provider".into()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some("openai-compatible".into()),
                base_url: "https://example.test/v1".into(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::None,
            vendor_options: Default::default(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await?;
    gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "cloud-tts",
            CreateManualProviderModel {
                metadata: serde_json::json!({
                    "id": "cloud-tts",
                    "name": "Cloud TTS",
                    "modalities": {"input": ["text"], "output": ["audio"]},
                    "capabilities": ["audio_speech"]
                }),
                template_id: None,
            },
        )
        .await?;
    gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "cloud-img",
            CreateManualProviderModel {
                metadata: serde_json::json!({
                    "id": "cloud-img",
                    "name": "Cloud Image",
                    "modalities": {"input": ["text"], "output": ["image"]}
                }),
                template_id: None,
            },
        )
        .await?;

    // Create worker + model + connect live mock worker reporting queued_tasks = 3
    let created_worker = gateway
        .admin()
        .create_worker(stravia_admin::workers::CreateWorkerRequest {
            name: "http-audio-worker".into(),
            notes: None,
            tags: None,
            node_policy: None,
        })
        .await?;
    let worker_id = created_worker.worker.id.clone();
    let enrolled = gateway
        .worker_auth()
        .enroll_worker(&created_worker.enrollment_token.token, None)
        .await?;
    let auth_worker = gateway
        .worker_auth()
        .authenticate_worker_bearer(enrolled.worker_credential.expose_secret())
        .await?;
    gateway
        .storage
        .workers()
        .sync_worker_models(
            &worker_id,
            &[stravia_worker::ReportedWorkerModel {
                engine_id: "audiocpp".into(),
                model_id: "kokoro".into(),
                install_state: ModelInstallState::Ready,
                disk_bytes: 128_000_000,
                capabilities: ModelCapabilityMetadata {
                    supported_purposes: vec![ModelPurposeKind::AudioSpeech],
                    supports_streaming: true,
                    ..Default::default()
                },
                source: None,
                last_reported_at: 1_700_000_000_000,
            }],
            1_700_000_000_000,
        )
        .await?;

    // Connect a live worker stream to verify live worker_online + active_queue_depth
    let (mut client_stream, server_stream) = WorkerControlStream::duplex(32);
    let registry = gateway.worker_control_plane().clone();
    let serve_handle =
        tokio::spawn(async move { registry.serve_connection(auth_worker, server_stream).await });

    // Send Hello + Heartbeat with queued_tasks = 3
    let hello = WorkerToPlatformMessage::Hello(Box::new(Hello {
        runtime_id: RuntimeId::new("rt-http-1"),
        protocol_version: ProtocolVersion::new(1, 0),
        worker_software_version: "0.7.10".into(),
        supported_features: vec![],
        snapshot: NodeSnapshot {
            hardware: HardwareSnapshot {
                os: "linux".into(),
                arch: "x86_64".into(),
                hostname: Some("test-host".into()),
                cpu_model: "Test CPU".into(),
                cpu_cores: 8,
                total_memory_bytes: 16 * 1024 * 1024 * 1024,
                available_memory_bytes: 12 * 1024 * 1024 * 1024,
                gpu_devices: vec![],
                storage: StorageSnapshot {
                    runtime_root_total_bytes: 100 * 1024 * 1024 * 1024,
                    runtime_root_available_bytes: 50 * 1024 * 1024 * 1024,
                    state_dir_available_bytes: None,
                },
            },
            runtime: RuntimeSnapshot {
                worker_software_version: "0.7.10".into(),
                protocol_version: ProtocolVersion::new(1, 0),
                supported_features: vec![],
                installed_components: vec![],
                installed_engines: vec![],
            },
            models: vec![WorkerModelSnapshot {
                engine_id: WorkerEngineId::new("audiocpp"),
                model_id: WorkerModelId::new("kokoro"),
                install_state: ModelInstallState::Ready,
                disk_bytes: 128_000_000,
                shared_blob_bytes: None,
                capabilities: ModelCapabilityMetadata {
                    supported_purposes: vec![ModelPurposeKind::AudioSpeech],
                    supports_streaming: true,
                    ..Default::default()
                },
                source: None,
            }],
            capability_slots: vec![],
            available_capabilities: vec![stravia_worker_contract::WorkerCapability::Tts],
        },
        active_task_ids: vec![],
        completed_unacked_task_ids: vec![],
        active_ext_sessions: vec![],
        active_download_jobs: vec![],
    }));
    client_stream
        .sink
        .send(ControlFrame::Text(serde_json::to_string(&hello)?))
        .await?;
    let ack = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        client_stream.source.recv(),
    )
    .await??
    .expect("expected HelloAck");
    let ControlFrame::Text(ack_txt) = ack else {
        panic!("expected HelloAck text frame");
    };
    let msg: PlatformToWorkerMessage = serde_json::from_str(&ack_txt)?;
    assert!(matches!(msg, PlatformToWorkerMessage::HelloAck(_)));

    let hb = WorkerToPlatformMessage::Heartbeat(stravia_worker_contract::Heartbeat {
        seq: 1,
        telemetry: Some(TelemetrySnapshot {
            active_tasks: 1,
            queued_tasks: 3,
            active_downloads: 0,
            ..Default::default()
        }),
    });
    client_stream
        .sink
        .send(ControlFrame::Text(serde_json::to_string(&hb)?))
        .await?;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let app = create_unprotected_router(gateway.clone());

    // 1. Implicit provider-only payload without backend_kind MUST fail (zero shims)
    let implicit = app
        .clone()
        .oneshot(
            Request::post("/api/v1/models")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&serde_json::json!({
                    "model_id": "bad-implicit",
                    "purpose": "audio_speech",
                    "targets": [{"provider_id": provider.id, "model": "cloud-tts"}]
                }))?))?,
        )
        .await?;
    assert!(implicit.status().is_client_error());

    // 2. Create mixed audio_speech route with provider + worker + PerMillionCharacters billing
    let created = app
        .clone()
        .oneshot(
            Request::post("/api/v1/models")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&serde_json::json!({
                    "model_id": "tts-http",
                    "purpose": "audio_speech",
                    "billing": {
                        "mode": "per_million_characters",
                        "amount": "12.5",
                        "currency": "usd"
                    },
                    "targets": [
                        {
                            "backend_kind": "provider",
                            "provider_id": provider.id,
                            "model": "cloud-tts",
                            "priority": 10
                        },
                        {
                            "backend_kind": "worker",
                            "worker_id": worker_id,
                            "engine_id": "audiocpp",
                            "model": "kokoro",
                            "priority": 10,
                            "max_queue_wait_ms": 2500
                        }
                    ]
                }))?))?,
        )
        .await?;
    assert_eq!(created.status(), StatusCode::OK);
    let created_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(created.into_body(), usize::MAX).await?)?;
    assert_eq!(created_json["data"]["purpose"], "audio_speech");
    assert_eq!(
        created_json["data"]["billing"]["mode"],
        "per_million_characters"
    );
    assert_eq!(
        created_json["data"]["targets"].as_array().map(Vec::len),
        Some(2)
    );

    // 3. GET /api/v1/models/{route_id}/target-statuses returns live worker fields
    let status_resp = app
        .clone()
        .oneshot(Request::get("/api/v1/models/tts-http/target-statuses").body(Body::empty())?)
        .await?;
    assert_eq!(status_resp.status(), StatusCode::OK);
    let status_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(status_resp.into_body(), usize::MAX).await?)?;
    let statuses = status_json["data"]["items"]
        .as_array()
        .expect("statuses array");
    assert_eq!(statuses.len(), 2);
    let worker_status = statuses
        .iter()
        .find(|s| s["backend_kind"] == "worker")
        .expect("worker status");
    assert_eq!(worker_status["worker_id"], worker_id);
    assert_eq!(worker_status["engine_id"], "audiocpp");
    assert_eq!(worker_status["model"], "kokoro");
    assert_eq!(worker_status["worker_online"], true);
    assert_eq!(worker_status["model_ready"], true);
    assert_eq!(worker_status["active_queue_depth"], 3);

    // 4. POST /api/v1/models/actions/bind & /unbind for worker target
    let bind_resp = app
        .clone()
        .oneshot(
            Request::post("/api/v1/models/actions/bind")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&serde_json::json!({
                    "backend_kind": "worker",
                    "worker_id": worker_id,
                    "engine_id": "audiocpp",
                    "model": "kokoro",
                    "max_queue_wait_ms": 1500
                }))?))?,
        )
        .await?;
    assert_eq!(bind_resp.status(), StatusCode::OK);
    let unbind_resp = app
        .clone()
        .oneshot(
            Request::post("/api/v1/models/actions/unbind")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&serde_json::json!({
                    "backend_kind": "worker",
                    "route_id": "kokoro",
                    "worker_id": worker_id,
                    "engine_id": "audiocpp",
                    "model": "kokoro"
                }))?))?,
        )
        .await?;
    assert_eq!(unbind_resp.status(), StatusCode::OK);

    // 5. Generation enablement is not a Route deletion reference
    let img_create = app
        .clone()
        .oneshot(
            Request::post("/api/v1/models")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&serde_json::json!({
                    "model_id": "img-http-bound",
                    "purpose": "image_generation",
                    "targets": [{
                        "backend_kind": "provider",
                        "provider_id": provider.id,
                        "model": "cloud-img"
                    }]
                }))?))?,
        )
        .await?;
    assert_eq!(img_create.status(), StatusCode::OK);
    gateway
        .admin()
        .update_media_generation_config(stravia_core::media_generation::MediaGenerationConfig {
            image: stravia_core::media_generation::ImageGenerationConfig { enabled: true },
            speech: Default::default(),
        })
        .await?;
    let delete = app
        .clone()
        .oneshot(Request::delete("/api/v1/models/img-http-bound").body(Body::empty())?)
        .await?;
    assert_eq!(delete.status(), StatusCode::NO_CONTENT);

    drop(client_stream);
    serve_handle.abort();
    gateway.shutdown().await;
    Ok(())
}
