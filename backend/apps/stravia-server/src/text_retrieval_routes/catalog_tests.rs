use super::*;
use stravia_core::media_generation::{ImageGenerationConfig, MediaGenerationConfig};

async fn catalog(app: &Platform, key: &str) -> anyhow::Result<Value> {
    Ok(app
        .client
        .get(app.url("/v1/models"))
        .bearer_auth(key)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

async fn worker_fault(config: GatewayConfig) -> anyhow::Result<()> {
    let app = Platform::start_with(config, Default::default()).await?;
    crate::image_routes::tests::seed_catalog_routes(&app.gateway, "http://127.0.0.1:9/v1").await;
    let worker = Worker::connect(&app).await?;
    let mut route = worker.route("Dense", "embedding", &["dense", "replica"]);
    route["targets"][1]["enabled"] = json!(false);
    app.create("/api/v1/models", route).await?;
    let key = app
        .create("/api/v1/api-keys", json!({"name":"worker-catalog"}))
        .await?;
    let key = key["key"].as_str().unwrap();
    let before = catalog(&app, key).await?;
    let data = before["data"].as_array().unwrap();
    assert!(data.iter().any(|m| m["id"] == "Dense"));
    assert!(data.iter().any(|m| m["id"] == "chat-route"));
    app.fixture(r#"UPDATE worker_models SET capabilities_json='{"supported_purposes":1}' WHERE model_id IN ('foreign', 'replica')"#).await?;
    assert_eq!(catalog(&app, key).await?, before);
    app.fixture(r#"UPDATE worker_models SET capabilities_json='{"supported_purposes":1}' WHERE model_id='dense'"#).await?;
    let mut expected = before;
    let dense = expected["data"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|m| m["id"] == "Dense")
        .unwrap();
    assert_eq!(
        dense["stravia"]
            .as_object_mut()
            .unwrap()
            .remove("context_window"),
        Some(json!(512))
    );
    assert_eq!(catalog(&app, key).await?, expected);
    Ok(())
}

async fn image_fault(config: GatewayConfig) -> anyhow::Result<()> {
    let app = Platform::start_with(config, Default::default()).await?;
    let provider =
        crate::image_routes::tests::seed_catalog_routes(&app.gateway, "http://127.0.0.1:9/v1")
            .await;
    app.gateway
        .admin()
        .update_media_generation_config(MediaGenerationConfig {
            image: ImageGenerationConfig { enabled: true },
            ..Default::default()
        })
        .await?;
    // 在故障注入后删除独立的临时条目，让下一次 Provider 清单读取走冷路径。
    app.gateway
        .admin()
        .create_manual_provider_model(
            &provider,
            "spare",
            stravia_core::provider_models::CreateManualProviderModel {
                metadata: json!({
                    "id":"spare", "name":"spare", "capabilities":["infer"],
                    "modalities":{"input":["text"],"output":["text"]}
                }),
                template_id: None,
            },
        )
        .await?;
    let routes = app.gateway.admin().list_models().await?;
    let image = routes.iter().find(|r| r.model_id == "img-route").unwrap();
    let project = app
        .create(
            "/api/v1/projects",
            json!({"name":"images","allow_all_models":false,"model_ids":[image.id]}),
        )
        .await?;
    let key = app
        .create(
            "/api/v1/api-keys",
            json!({"name":"image-catalog","project_id":project["id"]}),
        )
        .await?;
    let key = key["key"].as_str().unwrap();
    let before = catalog(&app, key).await?;
    assert_eq!(before["data"].as_array().unwrap().len(), 1);
    assert_eq!(
        before["data"][0]["stravia"]["capabilities"]["image_generation_tool"],
        true
    );
    app.fixture(
        "UPDATE models SET is_enabled=false WHERE model_id='chat-route';
                 UPDATE model_backends SET thinking_level_map='[{}]' WHERE model='chat-upstream'",
    )
    .await?;
    assert_eq!(catalog(&app, key).await?, before);
    // SQLite 的文本和 PostgreSQL 的 numeric 均允许 NaN，但金额不能解码为 Decimal。
    app.fixture("INSERT INTO provider_model_cost_rules
                 (provider_id, model_id, rule_index, rule_kind, threshold_tokens, cost_input)
                 SELECT provider_id, model_id, 0, 'tier', 1, 'NaN' FROM provider_models WHERE model_id='chat-upstream'").await?;
    let store = app.gateway.storage.provider_models();
    assert!(store.delete_manual(&provider, "spare").await?);
    assert_eq!(catalog(&app, key).await?, before);
    assert!(store.list_for_provider(&provider).await.is_err());
    Ok(())
}

#[tokio::test]
async fn sqlite_worker_fault() -> anyhow::Result<()> {
    worker_fault(Default::default()).await
}
#[tokio::test]
async fn sqlite_image_fault() -> anyhow::Result<()> {
    image_fault(Default::default()).await
}
#[tokio::test]
#[ignore = "requires isolated STRAVIA_TEST_POSTGRES_URL and STRAVIA_TEST_REDIS_URL"]
async fn postgres_worker_fault() -> anyhow::Result<()> {
    window::on_postgres(worker_fault).await
}
#[tokio::test]
#[ignore = "requires isolated STRAVIA_TEST_POSTGRES_URL and STRAVIA_TEST_REDIS_URL"]
async fn postgres_image_fault() -> anyhow::Result<()> {
    window::on_postgres(image_fault).await
}
