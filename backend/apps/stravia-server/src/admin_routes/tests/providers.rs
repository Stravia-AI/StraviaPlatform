use super::*;

#[tokio::test]
async fn general_provider_endpoint_rejects_oauth_channels_without_a_session() -> anyhow::Result<()>
{
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    stravia_core::plugin::test_support::install_distributed_vendor(&gateway, "openai-codex")
        .await?;
    let catalog = gateway.admin().catalog_choices().await;
    let fingerprint = catalog
        .providers
        .iter()
        .find(|provider| provider.id == "openai-codex")
        .and_then(|provider| {
            provider
                .channels
                .iter()
                .find(|channel| channel.id == "codex")
        })
        .expect("OpenAI Codex Catalog channel")
        .fingerprint
        .clone();
    let request_body = serde_json::to_vec(&serde_json::json!({
        "name": "invalid",
        "source": {
            "type": "catalog",
            "provider_id": "openai-codex",
            "channel_id": "codex",
            "fingerprint": fingerprint
        },
        "credential": { "type": "none" },
        "proxy_mode": "none"
    }))?;
    let response = create_unprotected_router(gateway)
        .oneshot(
            Request::post("/api/v1/providers")
                .header("content-type", "application/json")
                .body(Body::from(request_body))?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), usize::MAX).await?;
    assert!(String::from_utf8_lossy(&body).contains("AUTH_SESSION_REQUIRED"));

    Ok(())
}

#[tokio::test]
async fn mid_conversation_system_is_a_custom_only_provider_option() -> anyhow::Result<()> {
    use serde_json::{Value, json};
    let directory = tempfile::tempdir()?;
    let app = create_unprotected_router(memory_gateway(directory.path()).await?);
    let save = async |builder: axum::http::request::Builder, body: Value| {
        let response = app
            .clone()
            .oneshot(
                builder
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice::<Value>(&bytes).unwrap())
    };
    for vendor in ["custom", "openai"] {
        let mut create = json!({
            "name": vendor,
            "source": {"type":"custom", "vendor":vendor, "channel":"default", "base_url":"https://example.test/v1"},
            "vendor_options":{"mid_conversation_system":"native"}
        });
        if vendor != "custom" {
            let (status, body) = save(Request::post("/api/v1/providers"), create.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert!(
                body.to_string().contains("mid_conversation_system"),
                "{body}"
            );
            create.as_object_mut().unwrap().remove("vendor_options");
        }
        let (status, body) = save(Request::post("/api/v1/providers"), create).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        if vendor == "custom" {
            assert_eq!(
                body["data"]["vendor_options"]["mid_conversation_system"],
                "native"
            );
        }
        let path = format!("/api/v1/providers/{}", body["data"]["id"].as_str().unwrap());
        for value in ["native", "user_reminder", "auto", "invalid"] {
            let (status, body) = save(
                Request::patch(&path),
                json!({"vendor_options":{"mid_conversation_system":value}}),
            )
            .await;
            if vendor == "custom" && value != "invalid" {
                assert_eq!(status, StatusCode::OK, "{body}");
                assert_eq!(
                    body["data"]["vendor_options"]["mid_conversation_system"],
                    value
                );
            } else {
                assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn provider_endpoints_keep_unavailable_profiles_visible_without_echoing_secrets()
-> anyhow::Result<()> {
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    let available = gateway
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "available-provider".into(),
            vendor: Some("openai".into()),
            protocol: "openai-compatible".into(),
            base_url: "https://api.openai.com/v1".into(),
            preset_key: Some("openai".into()),
            channel: Some("default".into()),
            models_source: Some("catalog".into()),
            static_models: None,
            api_key: "available-secret".into(),
            adapter_credentials: r#"{"apiKey":"available-secret"}"#.into(),
            vendor_options: "{}".into(),
            auth_mode: "apikey".into(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await?;
    let unavailable = gateway
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "unavailable-provider".into(),
            vendor: Some("removed-profile".into()),
            protocol: "removed-protocol".into(),
            base_url: "https://unavailable.example.test".into(),
            preset_key: Some("removed-profile".into()),
            channel: Some("default".into()),
            models_source: None,
            static_models: None,
            api_key: String::new(),
            adapter_credentials: r#"{"privateToken":"unavailable-secret"}"#.into(),
            vendor_options: r#"{"workspace":"retained"}"#.into(),
            auth_mode: "apikey".into(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await?;
    let storage = gateway.storage.clone();
    let app = create_unprotected_router(gateway);

    let response = app
        .clone()
        .oneshot(Request::get("/api/v1/providers").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await?;
    let json: serde_json::Value = serde_json::from_slice(&body)?;
    let providers = json["data"]["items"].as_array().expect("provider list");
    let available_value = providers
        .iter()
        .find(|provider| provider["id"] == available.id)
        .expect("available provider remains visible");
    assert_eq!(
        available_value["configured_credential_fields"],
        serde_json::json!(["apiKey"])
    );
    let unavailable_value = providers
        .iter()
        .find(|provider| provider["id"] == unavailable.id)
        .expect("unavailable provider remains visible");
    assert_eq!(
        unavailable_value["configured_credential_fields"],
        serde_json::json!([])
    );
    assert_eq!(unavailable_value["vendor_options"]["workspace"], "retained");
    assert!(unavailable_value.get("adapter_credentials").is_none());
    assert!(unavailable_value.get("api_key").is_none());
    let body = String::from_utf8_lossy(&body);
    assert!(!body.contains("available-secret"));
    assert!(!body.contains("unavailable-secret"));

    let response = app
        .oneshot(Request::get(format!("/api/v1/providers/{}", unavailable.id)).body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let retained = storage
        .providers()
        .get(&unavailable.id)
        .await?
        .expect("unavailable provider remains stored");
    assert_eq!(
        retained.adapter_credentials,
        r#"{"privateToken":"unavailable-secret"}"#
    );
    assert_eq!(retained.vendor_options, r#"{"workspace":"retained"}"#);
    Ok(())
}

#[tokio::test]
async fn provider_list_reports_model_inventory_with_the_effective_availability_rule()
-> anyhow::Result<()> {
    use stravia_core::provider_models::{
        NewProviderModelRecord, ProviderModelMetadata, ProviderModelPresence,
        ProviderModelSelectionPolicy, ProviderModelSourceKind, SnapshotState,
    };

    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    let create_provider = |name: &str| CreateProviderRecord {
        name: name.into(),
        vendor: Some("openai".into()),
        protocol: "openai-compatible".into(),
        base_url: "https://api.openai.com/v1".into(),
        preset_key: Some("openai".into()),
        channel: Some("default".into()),
        models_source: Some("catalog".into()),
        static_models: None,
        api_key: String::new(),
        adapter_credentials: "{}".into(),
        vendor_options: "{}".into(),
        auth_mode: "apikey".into(),
        rpm_limit: None,
        proxy_mode: "none".into(),
    };
    let stocked = gateway
        .storage
        .providers()
        .create(create_provider("stocked"))
        .await?;
    let empty = gateway
        .storage
        .providers()
        .create(create_provider("empty"))
        .await?;
    let model = |model_id: &str,
                 source_kind: ProviderModelSourceKind,
                 presence: ProviderModelPresence,
                 selection_policy: ProviderModelSelectionPolicy,
                 status: Option<&str>| NewProviderModelRecord {
        provider_id: stocked.id.clone(),
        model_id: model_id.into(),
        source_kind,
        snapshot_state: SnapshotState::Unregistered,
        source_metadata: None,
        metadata_source_provider_id: None,
        presence,
        selection_policy,
        metadata: ProviderModelMetadata {
            status: status.map(str::to_owned),
            ..ProviderModelMetadata::bare(model_id)
        },
    };
    use ProviderModelPresence::{Missing, Present};
    use ProviderModelSelectionPolicy::{Auto, ForceDisabled, ForceEnabled};
    use ProviderModelSourceKind::{Discovered, Manual};
    for record in [
        // 可用：上游在列且未弃用。
        model("present", Discovered, Present, Auto, None),
        // 不可用：上游已不再列出。
        model("missing", Discovered, Missing, Auto, None),
        // 不可用：上游标记为弃用。
        model("deprecated", Discovered, Present, Auto, Some("deprecated")),
        // 可用：人工强制启用覆盖「上游已不再列出」。
        model("forced-on", Discovered, Missing, ForceEnabled, None),
        // 不可用：人工强制停用覆盖「上游在列」。
        model("forced-off", Discovered, Present, ForceDisabled, None),
        // 可用：手动模型没有上游清单可对照。
        model("manual", Manual, Missing, Auto, None),
    ] {
        gateway
            .storage
            .provider_models()
            .create(record, None)
            .await?;
    }
    let app = create_unprotected_router(gateway);

    let response = app
        .oneshot(Request::get("/api/v1/providers").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await?;
    let json: serde_json::Value = serde_json::from_slice(&body)?;
    let providers = json["data"]["items"].as_array().expect("provider list");
    let inventory = |id: &str| {
        providers
            .iter()
            .find(|provider| provider["id"] == id)
            .expect("provider listed")["model_inventory"]
            .clone()
    };
    assert_eq!(
        inventory(&stocked.id),
        serde_json::json!({
            "total": 6,
            "available": 3,
            "route_purposes": [],
            "in_progress": false,
            "last_check": null
        })
    );
    assert_eq!(
        inventory(&empty.id),
        serde_json::json!({
            "total": 0,
            "available": 0,
            "route_purposes": [],
            "in_progress": false,
            "last_check": null
        })
    );
    Ok(())
}

#[tokio::test]
async fn provider_list_reports_supported_route_purposes_by_available_models_and_channel()
-> anyhow::Result<()> {
    use stravia_core::provider_models::{
        ModelModalities, ModelOperation, NewProviderModelRecord, ProviderModelMetadata,
        ProviderModelPresence, ProviderModelSelectionPolicy, ProviderModelSourceKind,
        SnapshotState,
    };

    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    stravia_core::plugin::test_support::install_distributed_vendor(&gateway, "antigravity").await?;
    let create_provider = |name: &str, vendor: &str, channel: &str| CreateProviderRecord {
        name: name.into(),
        vendor: Some(vendor.into()),
        protocol: "openai-compatible".into(),
        base_url: "https://api.example.com/v1".into(),
        preset_key: Some(vendor.into()),
        channel: Some(channel.into()),
        models_source: Some("catalog".into()),
        static_models: None,
        api_key: String::new(),
        adapter_credentials: "{}".into(),
        vendor_options: "{}".into(),
        auth_mode: "apikey".into(),
        rpm_limit: None,
        proxy_mode: "none".into(),
    };
    let inference_only = gateway
        .storage
        .providers()
        .create(create_provider("Devin-like", "openai", "default"))
        .await?;
    let search_capable = gateway
        .storage
        .providers()
        .create(create_provider("Antigravity", "antigravity", "oauth"))
        .await?;
    let image_only = gateway
        .storage
        .providers()
        .create(create_provider("Image", "openai", "default"))
        .await?;

    let add_model = |provider_id: &str,
                     model_id: &str,
                     selection_policy: ProviderModelSelectionPolicy,
                     output: Vec<&str>,
                     operation: ModelOperation| {
        let mut metadata = ProviderModelMetadata::bare(model_id);
        metadata.operations = vec![operation];
        metadata.modalities = Some(ModelModalities {
            input: vec!["text".into()],
            output: output.into_iter().map(str::to_owned).collect(),
        });
        NewProviderModelRecord {
            provider_id: provider_id.into(),
            model_id: model_id.into(),
            source_kind: ProviderModelSourceKind::Discovered,
            snapshot_state: SnapshotState::Unregistered,
            source_metadata: None,
            metadata_source_provider_id: None,
            presence: ProviderModelPresence::Present,
            selection_policy,
            metadata,
        }
    };
    for record in [
        // Non-search provider: available text model + disabled image model -> only inference.
        add_model(
            &inference_only.id,
            "chat",
            ProviderModelSelectionPolicy::Auto,
            vec!["text"],
            ModelOperation::Infer,
        ),
        add_model(
            &inference_only.id,
            "disabled-img",
            ProviderModelSelectionPolicy::ForceDisabled,
            vec!["image"],
            ModelOperation::ImageGeneration,
        ),
        // Search-capable channel with search-only model -> only web_search.
        add_model(
            &search_capable.id,
            "grounding",
            ProviderModelSelectionPolicy::Auto,
            vec!["text"],
            ModelOperation::WebSearch,
        ),
        // Image-only model -> only image_generation.
        add_model(
            &image_only.id,
            "painter",
            ProviderModelSelectionPolicy::Auto,
            vec!["image"],
            ModelOperation::ImageGeneration,
        ),
    ] {
        gateway
            .storage
            .provider_models()
            .create(record, None)
            .await?;
    }

    let app = create_unprotected_router(gateway);
    let response = app
        .oneshot(Request::get("/api/v1/providers").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await?;
    let json: serde_json::Value = serde_json::from_slice(&body)?;
    let providers = json["data"]["items"].as_array().expect("provider list");
    let purposes = |id: &str| {
        providers
            .iter()
            .find(|provider| provider["id"] == id)
            .expect("provider listed")["model_inventory"]["route_purposes"]
            .clone()
    };
    assert_eq!(
        purposes(&inference_only.id),
        serde_json::json!(["inference"])
    );
    assert_eq!(
        purposes(&search_capable.id),
        serde_json::json!(["web_search"])
    );
    assert_eq!(
        purposes(&image_only.id),
        serde_json::json!(["image_generation"])
    );
    Ok(())
}

#[tokio::test]
async fn catalog_pages_support_conditional_reads() -> anyhow::Result<()> {
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    let app = create_unprotected_router(gateway);

    let response = app
        .clone()
        .oneshot(Request::get("/api/v1/catalog/providers").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let etag = response
        .headers()
        .get("etag")
        .and_then(|value| value.to_str().ok())
        .expect("catalog response must include an ETag")
        .to_string();
    let body = to_bytes(response.into_body(), usize::MAX).await?;
    let json: serde_json::Value = serde_json::from_slice(&body)?;
    assert!(
        json["data"]["items"]
            .as_array()
            .is_some_and(|items| !items.is_empty())
    );
    assert_eq!(
        json["data"]["revision"].as_str(),
        Some(etag.trim_matches('"'))
    );

    let not_modified = app
        .clone()
        .oneshot(
            Request::get("/api/v1/catalog/providers")
                .header("if-none-match", etag)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);

    let canonical = app
        .clone()
        .oneshot(Request::get("/api/v1/catalog/models").body(Body::empty())?)
        .await?;
    assert_eq!(canonical.status(), StatusCode::OK);
    let canonical_etag = canonical
        .headers()
        .get("etag")
        .and_then(|value| value.to_str().ok())
        .expect("canonical catalog response must include an ETag")
        .to_string();
    let canonical_body = to_bytes(canonical.into_body(), usize::MAX).await?;
    let canonical_json: serde_json::Value = serde_json::from_slice(&canonical_body)?;
    assert!(
        canonical_json["data"]["items"]
            .as_array()
            .is_some_and(|items| !items.is_empty())
    );
    assert_eq!(
        canonical_json["data"]["revision"].as_str(),
        Some(canonical_etag.trim_matches('"'))
    );

    let canonical_not_modified = app
        .clone()
        .oneshot(
            Request::get("/api/v1/catalog/models")
                .header("if-none-match", canonical_etag)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(canonical_not_modified.status(), StatusCode::NOT_MODIFIED);

    Ok(())
}

#[tokio::test]
async fn prepare_provider_model_uses_the_post_template_contract() -> anyhow::Result<()> {
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    let provider = gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some("Template Provider".to_string()),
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
        .await?;
    let app = create_unprotected_router(gateway);

    let prepared = app
        .clone()
        .oneshot(
            Request::post(format!("/api/v1/providers/{}/model/prepare", provider.id))
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model_id":"provider-gpt-3.5","template_id":"openai/gpt-3.5-turbo"}"#,
                ))?,
        )
        .await?;
    assert_eq!(prepared.status(), StatusCode::OK);
    let prepared_body = to_bytes(prepared.into_body(), usize::MAX).await?;
    let prepared: serde_json::Value = serde_json::from_slice(&prepared_body)?;
    assert_eq!(prepared["data"]["id"], "provider-gpt-3.5");
    assert_eq!(prepared["data"]["metadata"]["id"], "provider-gpt-3.5");
    assert_eq!(prepared["data"]["metadata"]["family"], "gpt");
    assert!(
        prepared["data"]["extensions"]["benchmarks"]
            .as_array()
            .is_some_and(|benchmarks| !benchmarks.is_empty())
    );

    let bare = app
        .clone()
        .oneshot(
            Request::post(format!("/api/v1/providers/{}/model/prepare", provider.id))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"model_id":"private/model"}"#))?,
        )
        .await?;
    assert_eq!(bare.status(), StatusCode::OK);
    let bare_body = to_bytes(bare.into_body(), usize::MAX).await?;
    let bare: serde_json::Value = serde_json::from_slice(&bare_body)?;
    assert_eq!(bare["data"]["metadata"]["id"], "private/model");
    assert!(bare["data"]["metadata"]["description"].is_null());
    assert!(bare["data"]["metadata"]["modalities"].is_null());
    assert_eq!(bare["data"]["metadata"]["schema_version"], 2);
    assert_eq!(
        bare["data"]["metadata"]["operations"],
        serde_json::json!([])
    );

    let missing = app
        .clone()
        .oneshot(
            Request::post(format!("/api/v1/providers/{}/model/prepare", provider.id))
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model_id":"private/missing","template_id":"openai/not-in-catalog"}"#,
                ))?,
        )
        .await?;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    let missing_body = to_bytes(missing.into_body(), usize::MAX).await?;
    let missing: serde_json::Value = serde_json::from_slice(&missing_body)?;
    assert_eq!(missing["code"], "CATALOG_MODEL_NOT_FOUND");

    let legacy = app
        .oneshot(
            Request::get(format!("/api/v1/providers/{}/model/prepare", provider.id))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(legacy.status(), StatusCode::METHOD_NOT_ALLOWED);
    Ok(())
}

#[tokio::test]
async fn provider_model_routes_support_slash_ids_and_exact_decimal_costs() -> anyhow::Result<()> {
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    let provider = gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some("HTTP Provider Model".to_string()),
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
        .await?;
    let app = create_unprotected_router(gateway);

    let created = app
            .clone()
            .oneshot(
                Request::post(format!("/api/v1/providers/{}/models", provider.id))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"model_id":"private/model","metadata":{"id":"private/model","name":"Private Model","features":["future_tag"],"limit":{"output":128000},"cost":{"input":"0.123456789012345678"}}}"#,
                    ))?,
            )
            .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let created_body = to_bytes(created.into_body(), usize::MAX).await?;
    assert!(
        String::from_utf8_lossy(&created_body).contains("0.123456789012345678"),
        "Admin JSON must preserve arbitrary-precision decimal text"
    );
    let created_json: serde_json::Value = serde_json::from_slice(&created_body)?;
    assert_eq!(created_json["data"]["metadata"]["limit"]["output"], 128000);
    assert_eq!(
        created_json["data"]["route_purposes"],
        serde_json::json!([])
    );
    assert_eq!(
        created_json["data"]["metadata"]["operations"],
        serde_json::json!([])
    );
    let revision = created_json["data"]["revision"]
        .as_i64()
        .expect("Provider Model revision");

    let loaded = app
        .clone()
        .oneshot(
            Request::get(format!(
                "/api/v1/providers/{}/model?model_id=private%2Fmodel",
                provider.id
            ))
            .body(Body::empty())?,
        )
        .await?;
    assert_eq!(loaded.status(), StatusCode::OK);

    let updated = app
            .oneshot(
                Request::patch(format!("/api/v1/providers/{}/model", provider.id))
                    .header("content-type", "application/json")
                    .body(Body::from(format!(
                        r#"{{"model_id":"private/model","revision":{revision},"changes":{{"operations":["audio_speech"],"limit.output":null,"cost.input":{{"amount":"0.987654321098765432","currency":"usd"}}}}}}"#
                    )))?,
            )
            .await?;
    assert_eq!(updated.status(), StatusCode::OK);
    let updated_body = to_bytes(updated.into_body(), usize::MAX).await?;
    assert!(String::from_utf8_lossy(&updated_body).contains("0.987654321098765432"));
    let updated: serde_json::Value = serde_json::from_slice(&updated_body)?;
    assert!(updated["data"]["metadata"]["limit"]["output"].is_null());
    assert_eq!(
        updated["data"]["metadata"]["operations"],
        serde_json::json!(["audio_speech"])
    );
    assert_eq!(
        updated["data"]["metadata"]["features"],
        serde_json::json!(["future_tag"])
    );
    assert_eq!(
        updated["data"]["route_purposes"],
        serde_json::json!(["audio_speech"])
    );
    Ok(())
}

// 安装的专属 Vendor 必须能通过标准 catalog 流程创建；
// 目录解析失败要返回结构化错误码,而不是 200 + 裸错误串。
#[tokio::test]
async fn provider_create_accepts_builtin_vendors_and_codes_catalog_mismatches() -> anyhow::Result<()>
{
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    stravia_core::plugin::test_support::install_distributed_vendor(&gateway, "command-code")
        .await?;
    let app = create_unprotected_router(gateway);

    let catalog_response = app
        .clone()
        .oneshot(Request::get("/api/v1/catalog/providers").body(Body::empty())?)
        .await?;
    assert_eq!(catalog_response.status(), StatusCode::OK);
    let catalog_body = to_bytes(catalog_response.into_body(), usize::MAX).await?;
    let catalog: serde_json::Value = serde_json::from_slice(&catalog_body)?;
    let channel = catalog["data"]["items"]
        .as_array()
        .expect("provider list")
        .iter()
        .find(|provider| provider["id"] == "command-code")
        .and_then(|provider| provider["channels"].as_array())
        .and_then(|channels| {
            channels
                .iter()
                .find(|channel| channel["id"] == "default")
                .cloned()
        })
        .expect("command-code must be exposed as a catalog provider");
    assert_eq!(channel["protocol"], "command-code");
    assert_eq!(channel["base_url"], "https://api.commandcode.ai");
    let fingerprint = channel["fingerprint"].as_str().expect("fingerprint");

    // 发现必须同时验证账号订阅与客户端目录；所有端点均由本地夹具提供。
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let mock_models = axum::routing::get(|| async {
        axum::Json(serde_json::json!({
            "object": "list",
            "data": [
                {
                    "id": "deepseek/deepseek-v4-pro",
                    "object": "model",
                    "owned_by": "command-code",
                    "name": "DeepSeek V4 Pro (latest)",
                    "minimumPlan": "individual-pro",
                    "context_length": 1000000
                },
                {
                    "id": "claude-fable-5",
                    "object": "model",
                    "owned_by": "command-code",
                    "name": "Claude Fable 5",
                    "minimumPlan": "individual-pro",
                    "context_length": 1000000
                },
                {
                    "id": "commandcode/ccc-private-1",
                    "object": "model",
                    "owned_by": "command-code",
                    "name": "CCC Private 1",
                    "minimumPlan": "individual-pro",
                    "context_length": 64000
                }
            ]
        }))
    });
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            axum::Router::new()
                .route("/provider/v1/models", mock_models)
                .route(
                    "/v1/whoami",
                    axum::routing::get(|| async {
                        axum::Json(serde_json::json!({"org": {"id": "test-org"}}))
                    }),
                )
                .route(
                    "/v1/billing/subscriptions",
                    axum::routing::get(|| async {
                        axum::Json(serde_json::json!({
                            "success": true,
                            "data": {"planId": "individual-pro", "status": "active"}
                        }))
                    }),
                ),
        )
        .await
    });

    let create = |source: serde_json::Value| {
        app.clone().oneshot(
            Request::post("/api/v1/providers")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&serde_json::json!({
                        "name": "Command Code",
                        "source": source,
                        "credential": { "type": "api_key", "value": "sk-commandcode" }
                    }))
                    .expect("serialize create provider request"),
                ))
                .expect("build create provider request"),
        )
    };

    let created = create(serde_json::json!({
        "type": "catalog",
        "provider_id": "command-code",
        "channel_id": "default",
        "fingerprint": fingerprint,
        "base_url_override": format!("http://{address}"),
    }))
    .await?;
    assert_eq!(created.status(), StatusCode::OK);
    let created_body = to_bytes(created.into_body(), usize::MAX).await?;
    let created_json: serde_json::Value = serde_json::from_slice(&created_body)?;
    assert_eq!(created_json["data"]["vendor"], "command-code");
    assert_eq!(created_json["data"]["protocol"], "command-code");
    assert_eq!(
        created_json["data"]["base_url"],
        format!("http://{address}")
    );
    let provider_id = created_json["data"]["id"].as_str().expect("provider id");

    // 模型清单经 HTTP 发现自 mock 端点;同步后持久化,id 在 canonical 目录
    // 命中时补齐缺少的元数据,未命中时保留上游规格,不依赖远端目录 scope。
    let synced = app
        .clone()
        .oneshot(
            Request::post(format!("/api/v1/providers/{provider_id}/models/sync"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(synced.status(), StatusCode::OK);
    let synced_body = to_bytes(synced.into_body(), usize::MAX).await?;
    let synced_json: serde_json::Value = serde_json::from_slice(&synced_body)?;
    assert_eq!(synced_json["data"]["added"], 3);

    let models = app
        .clone()
        .oneshot(
            Request::get(format!("/api/v1/providers/{provider_id}/models")).body(Body::empty())?,
        )
        .await?;
    assert_eq!(models.status(), StatusCode::OK);
    let models_body = to_bytes(models.into_body(), usize::MAX).await?;
    let models_json: serde_json::Value = serde_json::from_slice(&models_body)?;
    let mut entries: Vec<serde_json::Value> = models_json["data"]["items"]
        .as_array()
        .expect("persisted models")
        .clone();
    // 发现结果没有顺序契约，按 ID 检查对应的元数据。
    entries.sort_unstable_by(|left, right| left["id"].as_str().cmp(&right["id"].as_str()));
    let model_ids: Vec<&str> = entries
        .iter()
        .map(|model| model["id"].as_str().expect("model id"))
        .collect();
    assert_eq!(
        model_ids,
        vec![
            "claude-fable-5",
            "commandcode/ccc-private-1",
            "deepseek/deepseek-v4-pro",
        ]
    );

    // canonical 目录补齐上游未提供的上下文。
    let deepseek = &entries[2];
    assert_eq!(deepseek["specification"]["limit"]["context"], 1000000);

    // 发现来源的模型默认没有固定字段，也没有可恢复字段。
    let detail = app
        .clone()
        .oneshot(
            Request::get(format!(
                "/api/v1/providers/{provider_id}/model?model_id=deepseek%2Fdeepseek-v4-pro"
            ))
            .body(Body::empty())?,
        )
        .await?;
    assert_eq!(detail.status(), StatusCode::OK);
    let detail_body = to_bytes(detail.into_body(), usize::MAX).await?;
    let detail_json: serde_json::Value = serde_json::from_slice(&detail_body)?;
    assert_eq!(detail_json["data"]["pinned_fields"], serde_json::json!([]));
    assert_eq!(
        detail_json["data"]["restorable_fields"],
        serde_json::json!([])
    );
    let revision = detail_json["data"]["revision"]
        .as_i64()
        .expect("model revision");
    let source_description = detail_json["data"]["metadata"]["description"].clone();

    // 只固定本次明确修改的字段。
    let updated = app
        .clone()
        .oneshot(
            Request::patch(format!("/api/v1/providers/{provider_id}/model"))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&serde_json::json!({
                    "model_id": "deepseek/deepseek-v4-pro",
                    "revision": revision,
                    "changes": {
                        "description": "Locally pinned description",
                        "cost.input": {"amount": "9.5", "currency": "usd"}
                    }
                }))?))?,
        )
        .await?;
    assert_eq!(updated.status(), StatusCode::OK);
    let updated_body = to_bytes(updated.into_body(), usize::MAX).await?;
    let updated_json: serde_json::Value = serde_json::from_slice(&updated_body)?;
    assert_eq!(
        updated_json["data"]["pinned_fields"],
        serde_json::json!(["description", "cost.input"])
    );
    assert_eq!(
        updated_json["data"]["restorable_fields"],
        serde_json::json!(["description", "cost.input"])
    );
    let revision = updated_json["data"]["revision"]
        .as_i64()
        .expect("updated revision");

    // 再次同步只更新未固定字段，固定值保持。
    let resynced = app
        .clone()
        .oneshot(
            Request::post(format!("/api/v1/providers/{provider_id}/models/sync"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(resynced.status(), StatusCode::OK);
    let resynced = app
        .clone()
        .oneshot(
            Request::get(format!(
                "/api/v1/providers/{provider_id}/model?model_id=deepseek%2Fdeepseek-v4-pro"
            ))
            .body(Body::empty())?,
        )
        .await?;
    let resynced_body = to_bytes(resynced.into_body(), usize::MAX).await?;
    let resynced_json: serde_json::Value = serde_json::from_slice(&resynced_body)?;
    assert_eq!(
        resynced_json["data"]["metadata"]["description"],
        "Locally pinned description"
    );
    assert_eq!(resynced_json["data"]["metadata"]["cost"]["input"], "9.5");

    // 恢复一个字段后仅解除该固定，并还原来源值。
    let restored = app
        .clone()
        .oneshot(
            Request::post(format!(
                "/api/v1/providers/{provider_id}/model/restore-sync"
            ))
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&serde_json::json!({
                "model_id": "deepseek/deepseek-v4-pro",
                "revision": revision,
                "fields": ["description"]
            }))?))?,
        )
        .await?;
    assert_eq!(restored.status(), StatusCode::OK);
    let restored_body = to_bytes(restored.into_body(), usize::MAX).await?;
    let restored_json: serde_json::Value = serde_json::from_slice(&restored_body)?;
    assert_eq!(
        restored_json["data"]["pinned_fields"],
        serde_json::json!(["cost.input"])
    );
    assert_eq!(
        restored_json["data"]["restorable_fields"],
        serde_json::json!(["cost.input"])
    );
    assert_eq!(
        restored_json["data"]["metadata"]["description"],
        source_description,
    );

    // 未固定的字段不可恢复。
    let rejected = app
        .clone()
        .oneshot(
            Request::post(format!(
                "/api/v1/providers/{provider_id}/model/restore-sync"
            ))
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&serde_json::json!({
                "model_id": "deepseek/deepseek-v4-pro",
                "revision": restored_json["data"]["revision"],
                "fields": ["description"]
            }))?))?,
        )
        .await?;
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    let rejected_body = to_bytes(rejected.into_body(), usize::MAX).await?;
    let rejected_json: serde_json::Value = serde_json::from_slice(&rejected_body)?;
    assert_eq!(rejected_json["code"], "PROVIDER_MODEL_FIELD_NOT_PINNED");

    // 本地手工模型没有来源规格，不提供恢复。
    let manual = app
        .clone()
        .oneshot(
            Request::post(format!("/api/v1/providers/{provider_id}/models"))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&serde_json::json!({
                    "model_id": "manual/local",
                    "metadata": {"id": "manual/local", "name": "Local"}
                }))?))?,
        )
        .await?;
    assert_eq!(manual.status(), StatusCode::CREATED);
    let manual_body = to_bytes(manual.into_body(), usize::MAX).await?;
    let manual_json: serde_json::Value = serde_json::from_slice(&manual_body)?;
    assert_eq!(
        manual_json["data"]["restorable_fields"],
        serde_json::json!([])
    );
    let unavailable = app
        .clone()
        .oneshot(
            Request::post(format!(
                "/api/v1/providers/{provider_id}/model/restore-sync"
            ))
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&serde_json::json!({
                "model_id": "manual/local",
                "revision": manual_json["data"]["revision"],
                "fields": []
            }))?))?,
        )
        .await?;
    assert_eq!(unavailable.status(), StatusCode::CONFLICT);
    let unavailable_body = to_bytes(unavailable.into_body(), usize::MAX).await?;
    let unavailable_json: serde_json::Value = serde_json::from_slice(&unavailable_body)?;
    assert_eq!(
        unavailable_json["code"],
        "PROVIDER_MODEL_SOURCE_UNAVAILABLE"
    );

    server.abort();

    let stale = create(serde_json::json!({
        "type": "catalog",
        "provider_id": "command-code",
        "channel_id": "default",
        "fingerprint": "stale-fingerprint",
    }))
    .await?;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    let stale_body = to_bytes(stale.into_body(), usize::MAX).await?;
    let stale_json: serde_json::Value = serde_json::from_slice(&stale_body)?;
    assert_eq!(stale_json["code"], "CATALOG_FINGERPRINT_STALE");
    assert_eq!(stale_json["params"]["provider_id"], "command-code");

    let missing = create(serde_json::json!({
        "type": "catalog",
        "provider_id": "gone-vendor",
        "channel_id": "default",
        "fingerprint": "fingerprint",
    }))
    .await?;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    let missing_body = to_bytes(missing.into_body(), usize::MAX).await?;
    let missing_json: serde_json::Value = serde_json::from_slice(&missing_body)?;
    assert_eq!(missing_json["code"], "CATALOG_PROVIDER_NOT_FOUND");
    assert_eq!(missing_json["params"]["provider_id"], "gone-vendor");

    Ok(())
}

// ── Provider Catalog parity over management HTTP ─────────────────────────
//
// The real base Wasm component fetches the catalog from an in-process
// fixture through the production `sync-catalog` boundary; management HTTP
// drives refresh, dynamic registration, provider creation, scoped models,
// the logo endpoint, and catalog removal semantics. No request reaches the
// production network — the catalog origin is injected at construction.

const CATALOG_TEST_SVG: &[u8] =
    b"<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 4 4\"><rect width=\"4\" height=\"4\"/></svg>";

#[derive(Clone)]
struct FakeCatalog {
    state: Arc<tokio::sync::RwLock<FakeCatalogState>>,
    base_url: String,
}

struct FakeCatalogState {
    revision: String,
    index: serde_json::Value,
    scopes: std::collections::HashMap<String, serde_json::Value>,
}

impl FakeCatalog {
    async fn start() -> anyhow::Result<Self> {
        let state = Arc::new(tokio::sync::RwLock::new(FakeCatalogState {
            revision: "rev-1".to_owned(),
            index: serde_json::json!({
                "fake-zen": {
                    "id": "fake-zen",
                    "name": "Fake Zen",
                    "npm": "@ai-sdk/openai-compatible",
                    "api": "http://upstream.invalid/v1"
                },
                "impossible": {
                    "id": "impossible",
                    "name": "Impossible",
                    "npm": "@totally/unknown-sdk"
                }
            }),
            scopes: std::collections::HashMap::from([(
                "fake-zen".to_owned(),
                serde_json::json!({
                    "zen-1": {
                        "id": "zen-1",
                        "name": "Zen One",
                        "tool_call": true,
                        "modalities": { "input": ["text"], "output": ["text"] },
                        "limit": { "context": 200000, "output": 8192 },
                        "cost": { "input": 1.0, "output": 2.0 }
                    }
                }),
            )]),
        }));
        let app = axum::Router::new()
            .route("/version.json", axum::routing::get(catalog_version))
            .route("/providers.json", axum::routing::get(catalog_index))
            .route("/models.json", axum::routing::get(canonical_models))
            .route(
                "/providers/{id}/models.json",
                axum::routing::get(catalog_scope),
            )
            .route("/logos/{file}", axum::routing::get(catalog_logo))
            .with_state(Arc::clone(&state));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base_url = format!("http://{}", listener.local_addr()?);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(Self { state, base_url })
    }

    async fn set_index(&self, revision: &str, index: serde_json::Value) {
        let mut state = self.state.write().await;
        state.revision = revision.to_owned();
        state.index = index;
    }
}

async fn catalog_version(
    axum::extract::State(state): axum::extract::State<Arc<tokio::sync::RwLock<FakeCatalogState>>>,
) -> impl axum::response::IntoResponse {
    let state = state.read().await;
    axum::Json(serde_json::json!({
        "revision": state.revision,
        "generated_at": "2025-01-01T00:00:00Z",
    }))
}

async fn catalog_index(
    axum::extract::State(state): axum::extract::State<Arc<tokio::sync::RwLock<FakeCatalogState>>>,
) -> impl axum::response::IntoResponse {
    let state = state.read().await;
    axum::Json(state.index.clone())
}

async fn canonical_models() -> impl axum::response::IntoResponse {
    axum::Json(serde_json::json!({
        "acme/m-1": { "id": "acme/m-1", "name": "Acme Model One" }
    }))
}

async fn catalog_scope(
    axum::extract::State(state): axum::extract::State<Arc<tokio::sync::RwLock<FakeCatalogState>>>,
    axum::extract::Path(provider_id): axum::extract::Path<String>,
) -> impl axum::response::IntoResponse {
    let state = state.read().await;
    match state.scopes.get(&provider_id) {
        Some(body) => axum::Json(body.clone()).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn catalog_logo() -> impl axum::response::IntoResponse {
    ([(header::CONTENT_TYPE, "image/svg+xml")], CATALOG_TEST_SVG)
}

#[tokio::test]
async fn catalog_parity_drives_dynamic_profiles_through_management_http() -> anyhow::Result<()> {
    stravia_core::test_support::enable_shared_test_cache();
    let catalog = FakeCatalog::start().await?;
    let data_dir = tempfile::tempdir()?;
    let gateway = Gateway::from_storage(
        GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            catalog_base_url: Some(catalog.base_url.clone()),
            ..Default::default()
        },
        Arc::new(MemoryStorage::new(Vec::new(), Vec::new(), Vec::new())),
    )
    .await?;
    let app = create_unprotected_router(gateway);

    // Remote refresh over management HTTP installs the confirmed snapshot.
    let refreshed = app
        .clone()
        .oneshot(Request::post("/api/v1/catalog/refresh").body(Body::empty())?)
        .await?;
    assert_eq!(refreshed.status(), StatusCode::OK);
    let refreshed_body = to_bytes(refreshed.into_body(), usize::MAX).await?;
    let refreshed_json: serde_json::Value = serde_json::from_slice(&refreshed_body)?;
    assert_eq!(refreshed_json["data"]["revision"], "rev-1");

    // Dynamic registration is visible through the catalog list endpoint; an
    // entry with an unmapped npm never registers.
    let providers = app
        .clone()
        .oneshot(Request::get("/api/v1/catalog/providers").body(Body::empty())?)
        .await?;
    assert_eq!(providers.status(), StatusCode::OK);
    let providers_body = to_bytes(providers.into_body(), usize::MAX).await?;
    let providers_json: serde_json::Value = serde_json::from_slice(&providers_body)?;
    let zen = providers_json["data"]["items"]
        .as_array()
        .expect("provider list")
        .iter()
        .find(|provider| provider["id"] == "fake-zen")
        .cloned()
        .expect("compatible catalog entry registers over HTTP");
    assert!(
        providers_json["data"]["items"]
            .as_array()
            .expect("provider list")
            .iter()
            .all(|provider| provider["id"] != "impossible")
    );
    let fingerprint = zen["channels"]
        .as_array()
        .and_then(|channels| {
            channels
                .iter()
                .find(|channel| channel["id"] == "default")
                .and_then(|channel| channel["fingerprint"].as_str())
        })
        .expect("default channel fingerprint")
        .to_owned();

    // Provider creation goes through management HTTP, not an internal call.
    let created = app
        .clone()
        .oneshot(
            Request::post("/api/v1/providers")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&serde_json::json!({
                        "name": "Zen",
                        "source": {
                            "type": "catalog",
                            "provider_id": "fake-zen",
                            "channel_id": "default",
                            "fingerprint": fingerprint,
                        },
                        "credential": { "type": "none" }
                    }))
                    .expect("serialize create provider request"),
                ))
                .expect("build create provider request"),
        )
        .await?;
    assert_eq!(created.status(), StatusCode::OK);
    let created_body = to_bytes(created.into_body(), usize::MAX).await?;
    let created_json: serde_json::Value = serde_json::from_slice(&created_body)?;
    assert_eq!(created_json["data"]["vendor"], "fake-zen");

    // Scoped models and the logo endpoint are management-HTTP visible.
    let models = app
        .clone()
        .oneshot(
            Request::get("/api/v1/catalog/providers/fake-zen/channels/default/models")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(models.status(), StatusCode::OK);
    let models_body = to_bytes(models.into_body(), usize::MAX).await?;
    let models_json: serde_json::Value = serde_json::from_slice(&models_body)?;
    assert!(
        models_json["data"]["items"]
            .as_array()
            .is_some_and(|items| items.iter().any(|model| model["id"] == "zen-1"))
    );

    let logo = app
        .clone()
        .oneshot(Request::get("/api/v1/catalog/providers/fake-zen/logo").body(Body::empty())?)
        .await?;
    assert_eq!(logo.status(), StatusCode::OK);
    assert_eq!(
        logo.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("image/svg+xml")
    );
    let logo_body = to_bytes(logo.into_body(), usize::MAX).await?;
    assert_eq!(logo_body, CATALOG_TEST_SVG);
    let dotted = app
        .clone()
        .oneshot(Request::get("/api/v1/catalog/providers/wafer.ai/logo").body(Body::empty())?)
        .await?;
    assert_eq!(dotted.status(), StatusCode::OK);
    assert_eq!(
        to_bytes(dotted.into_body(), usize::MAX).await?,
        CATALOG_TEST_SVG
    );
    for id in [".", "..", "..%2Fx", "a..b", "a.", ".a", &"x".repeat(129)] {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/api/v1/catalog/providers/{id}/logo")).body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{id}");
    }

    // A confirmed refresh removing the entry blocks new creations with the
    // typed catalog miss while the saved provider stays listed.
    catalog
        .set_index(
            "rev-2",
            serde_json::json!({
                "other-zen": {
                    "id": "other-zen",
                    "name": "Other Zen",
                    "npm": "@ai-sdk/openai-compatible"
                }
            }),
        )
        .await;
    let refreshed = app
        .clone()
        .oneshot(Request::post("/api/v1/catalog/refresh").body(Body::empty())?)
        .await?;
    assert_eq!(refreshed.status(), StatusCode::OK);

    let rejected = app
        .clone()
        .oneshot(
            Request::post("/api/v1/providers")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&serde_json::json!({
                        "name": "Zen Two",
                        "source": {
                            "type": "catalog",
                            "provider_id": "fake-zen",
                            "channel_id": "default",
                            "fingerprint": fingerprint,
                        },
                        "credential": { "type": "none" }
                    }))
                    .expect("serialize create provider request"),
                ))
                .expect("build create provider request"),
        )
        .await?;
    assert_eq!(rejected.status(), StatusCode::NOT_FOUND);
    let rejected_body = to_bytes(rejected.into_body(), usize::MAX).await?;
    let rejected_json: serde_json::Value = serde_json::from_slice(&rejected_body)?;
    assert_eq!(rejected_json["code"], "CATALOG_PROVIDER_NOT_FOUND");

    let listed = app
        .oneshot(Request::get("/api/v1/providers").body(Body::empty())?)
        .await?;
    assert_eq!(listed.status(), StatusCode::OK);
    let listed_body = to_bytes(listed.into_body(), usize::MAX).await?;
    let listed_json: serde_json::Value = serde_json::from_slice(&listed_body)?;
    assert!(
        listed_json["data"]["items"]
            .as_array()
            .is_some_and(|items| items
                .iter()
                .any(|provider| provider["vendor"] == "fake-zen")),
        "the saved provider survives removal from the advertised catalog"
    );

    Ok(())
}

#[tokio::test]
async fn provider_actions_do_not_shadow_connection_ids() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let ids = [
        "configuration-preview",
        "publish-bindings",
        "oauth",
        "actions",
        "presets",
        "image-capability-drifts",
    ];
    let mut provider = model_allowance_provider(&memory_gateway(dir.path()).await?, "seed").await?;
    provider.auth_mode = "apikey".into();
    let records = ids
        .iter()
        .map(|id| Provider {
            id: (*id).into(),
            name: (*id).into(),
            ..provider.clone()
        })
        .collect();
    let gw = Gateway::from_storage(
        GatewayConfig {
            data_dir: dir.path().into(),
            ..Default::default()
        },
        Arc::new(MemoryStorage::new(records, vec![], vec![])),
    )
    .await?;
    let app = create_unprotected_router(gw);
    for id in ids {
        let path = format!("/api/v1/providers/{id}");
        if id == "actions" {
            let response = app
                .clone()
                .oneshot(
                    Request::patch(format!("{path}/oauth"))
                        .header("content-type", "application/json")
                        .body(Body::from(
                            r#"{"session_id":"missing","input":{"name":"changed"}}"#,
                        ))?,
                )
                .await?;
            assert_eq!(response.status(), 200);
            let saved: serde_json::Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await?)?;
            assert_eq!(saved["data"]["provider_id"], id);
            assert_eq!(saved["data"]["commit_state"], "partial");
        }
        for (method, body, expected) in [
            ("GET", "", 200),
            ("PATCH", r#"{"is_enabled":false}"#, 200),
            ("DELETE", "", 204),
            ("GET", "", 404),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(&path)
                        .header("content-type", "application/json")
                        .body(Body::from(body))?,
                )
                .await?;
            let status = response.status();
            let body = to_bytes(response.into_body(), 1024 * 1024).await?;
            assert_eq!(
                status,
                expected,
                "{method} {id}: {}",
                String::from_utf8_lossy(&body)
            );
            if expected == 200 {
                let value: serde_json::Value = serde_json::from_slice(&body)?;
                assert_eq!(value["data"]["id"], id);
                if method == "PATCH" {
                    assert_eq!(value["data"]["is_enabled"], false);
                }
            }
            if expected == 204 {
                assert!(body.is_empty());
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn provider_inputs_reject_unrecognized_keys() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let app = create_unprotected_router(memory_gateway(dir.path()).await?);
    for (method, path, body) in [
        (
            "POST",
            "providers",
            r#"{"source":{"type":"custom","vendor":"custom","channel":"default","base_url":"","extra":1}}"#,
        ),
        (
            "POST",
            "providers",
            r#"{"source":{"type":"custom","vendor":"custom","channel":"default","base_url":""},"extra":1}"#,
        ),
        (
            "POST",
            "providers",
            r#"{"source":{"type":"custom","vendor":"custom","channel":"default","base_url":"https://fixture.invalid"},"credential":{"type":"none","extra":1}}"#,
        ),
        ("PATCH", "providers/id", r#"{"extra":1}"#),
        (
            "PATCH",
            "providers/id/oauth",
            r#"{"session_id":"x","input":{},"extra":1}"#,
        ),
        ("POST", "providers/id/test", "null"),
        ("POST", "providers/id/test", r#"{"extra":1}"#),
        (
            "POST",
            "oauth/sessions/x/complete",
            r#"{"input":{"type":"manual","value":"x","extra":1}}"#,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(format!("/api/v1/{path}"))
                    .header("content-type", "application/json")
                    .body(Body::from(body))?,
            )
            .await?;
        assert_eq!(response.status(), 422, "{path}");
        let failure: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
        assert_eq!(failure["code"], "HTTP_422");
        assert_eq!(failure["commit_state"], "none");
        assert_eq!(failure["retryable"], false);
    }
    Ok(())
}
