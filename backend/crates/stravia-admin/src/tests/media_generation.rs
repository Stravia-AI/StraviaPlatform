use crate::GatewayAdminExt;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use serde_json::json;
use stravia_core::Gateway;
use stravia_core::config::GatewayConfig;
use stravia_core::db::models::{
    CreateProviderRecord, CreateRoute, CreateTarget, Provider, RouteConfig, UpdateRoute,
};
use stravia_core::media_generation::{
    ImageGenerationConfig, MediaGenerationConfig, MediaGenerationKind, SpeechGenerationConfig,
};
use stravia_core::provider_models::CreateManualProviderModel;

const CODEX_MODEL: &str = "gpt-5.4";

struct GenerationRouteFixture {
    gateway: Gateway,
    compatible_provider: Provider,
    incompatible_provider: Provider,
    upstream_calls: Arc<AtomicUsize>,
    upstream_task: tokio::task::JoinHandle<()>,
    _data_dir: tempfile::TempDir,
}

impl Drop for GenerationRouteFixture {
    fn drop(&mut self) {
        self.upstream_task.abort();
    }
}

impl GenerationRouteFixture {
    async fn new() -> anyhow::Result<Self> {
        let data_dir = tempfile::tempdir()?;
        let gateway = Gateway::from_storage(
            GatewayConfig {
                data_dir: data_dir.path().to_path_buf(),
                ..GatewayConfig::default()
            },
            Arc::new(stravia_core::storage::MemoryStorage::new(
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )),
        )
        .await?;
        stravia_core::plugin::test_support::install_test_fixture_vendor(
            &gateway,
            "capability-multi",
        )
        .await?;

        let upstream_calls = Arc::new(AtomicUsize::new(0));
        let observed_calls = upstream_calls.clone();
        let app = axum::Router::new().fallback(move || {
            let observed_calls = observed_calls.clone();
            async move {
                observed_calls.fetch_add(1, Ordering::SeqCst);
                axum::http::StatusCode::NO_CONTENT
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let upstream_url = format!("http://{}", listener.local_addr()?);
        let upstream_task = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve local generation observer");
        });

        let compatible_provider = gateway
            .storage
            .providers()
            .create(CreateProviderRecord {
                name: "Fixture image Provider".into(),
                vendor: Some("fixture.capability-contract".into()),
                protocol: "openai-compatible".into(),
                base_url: upstream_url.clone(),
                preset_key: None,
                channel: Some("default".into()),
                models_source: None,
                static_models: None,
                api_key: "local-test-key".into(),
                adapter_credentials: "{}".into(),
                vendor_options: "{}".into(),
                auth_mode: "apikey".into(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            })
            .await?;
        let incompatible_provider = gateway
            .storage
            .providers()
            .create(CreateProviderRecord {
                name: "Ordinary OpenAI-compatible Provider".into(),
                vendor: Some("custom".into()),
                protocol: "openai-compatible".into(),
                base_url: upstream_url.clone(),
                preset_key: None,
                channel: Some("default".into()),
                models_source: None,
                static_models: None,
                api_key: "local-test-key".into(),
                adapter_credentials: "{}".into(),
                vendor_options: "{}".into(),
                auth_mode: "apikey".into(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            })
            .await?;

        for provider in [&compatible_provider, &incompatible_provider] {
            gateway
                .admin()
                .create_manual_provider_model(
                    &provider.id,
                    CODEX_MODEL,
                    CreateManualProviderModel {
                        metadata: json!({
                            "id": CODEX_MODEL,
                            "name": "Local test model",
                            "schema_version": 2,
                            "operations": ["infer", "image_generation"],
                            "modalities": {"input": ["text", "image"], "output": ["text", "image"]}
                        }),
                        template_id: None,
                    },
                )
                .await?;
        }

        Ok(Self {
            gateway,
            compatible_provider,
            incompatible_provider,
            upstream_calls,
            upstream_task,
            _data_dir: data_dir,
        })
    }

    async fn create_route(
        &self,
        model_id: &str,
        incompatible_enabled: bool,
    ) -> anyhow::Result<RouteConfig> {
        self.gateway
            .admin()
            .create_model(CreateRoute {
                purpose: stravia_core::db::models::RoutePurpose::ImageGeneration,
                model_id: model_id.into(),
                display_name: Some("Image Route".into()),
                balance: Some("latency_preference".into()),
                targets: vec![
                    CreateTarget {
                        provider_id: self.compatible_provider.id.clone(),
                        worker_id: None,
                        worker_engine_id: None,
                        model: CODEX_MODEL.into(),
                        enabled: true,
                        priority: Some(17),
                        first_token_timeout_ms: Some(1_234),
                        target_retry_budget: Some(2),
                        target_cooldown_ms: Some(5_678),
                        max_queue_wait_ms: None,
                        config_mode: None,
                        thinking_level_map: Vec::new(),
                    },
                    CreateTarget {
                        provider_id: self.incompatible_provider.id.clone(),
                        worker_id: None,
                        worker_engine_id: None,
                        model: CODEX_MODEL.into(),
                        enabled: incompatible_enabled,
                        priority: Some(-3),
                        first_token_timeout_ms: Some(4_321),
                        target_retry_budget: Some(1),
                        target_cooldown_ms: Some(8_765),
                        max_queue_wait_ms: None,
                        config_mode: None,
                        thinking_level_map: Vec::new(),
                    },
                ],
                default_thinking_level: None,
                billing: None,
            })
            .await
    }

    fn config(_route: &RouteConfig, enabled: bool) -> MediaGenerationConfig {
        MediaGenerationConfig {
            image: ImageGenerationConfig { enabled },
            speech: SpeechGenerationConfig::default(),
        }
    }

    fn targets_with_incompatible_enabled(&self, route: &RouteConfig) -> Vec<CreateTarget> {
        route
            .targets
            .iter()
            .map(|target| {
                let mut created = CreateTarget::from_target_config(target);
                created.enabled = target.enabled
                    || target
                        .provider_id()
                        .is_some_and(|id| id.as_str() == self.incompatible_provider.id.as_str());
                created
            })
            .collect()
    }
}

#[tokio::test]
async fn route_qualification_is_dynamic_and_enabled_can_be_saved_without_candidates()
-> anyhow::Result<()> {
    let fixture = GenerationRouteFixture::new().await?;
    let admin = fixture.gateway.admin();

    let eligible_route = fixture.create_route("public-image-model", false).await?;
    let saved = admin
        .update_media_generation_config(GenerationRouteFixture::config(&eligible_route, true))
        .await?;
    assert!(saved.validation.image.valid);

    let mixed_route = fixture.create_route("mixed-image-model", true).await?;
    let eligible = admin
        .list_eligible_media_generation_routes(MediaGenerationKind::Image)
        .await?;
    let listed = eligible
        .iter()
        .find(|route| route.id == eligible_route.model_id.as_str())
        .expect("eligible Route is listed by its client-facing model ID");
    assert!(
        eligible
            .iter()
            .all(|route| route.id != mixed_route.model_id.as_str()),
        "a Route with an enabled incompatible Target must not be eligible"
    );
    assert_ne!(
        listed.id,
        eligible_route.id.as_str(),
        "storage ID must not escape"
    );
    assert_eq!(listed.name.as_deref(), Some("Image Route"));

    let persisted_route = admin.get_model(&eligible_route.model_id).await?;
    assert_eq!(persisted_route.balance, "latency_preference");
    let primary = persisted_route
        .targets
        .iter()
        .find(|target| {
            target
                .provider_id()
                .is_some_and(|id| id.as_str() == fixture.compatible_provider.id.as_str())
        })
        .expect("image-capable Target");
    assert_eq!(
        (
            primary.priority,
            primary.first_token_timeout_ms,
            primary.target_retry_budget,
            primary.target_cooldown_ms,
        ),
        (17, 1_234, 2, 5_678)
    );
    let standby = persisted_route
        .targets
        .iter()
        .find(|target| {
            target
                .provider_id()
                .is_some_and(|id| id.as_str() == fixture.incompatible_provider.id.as_str())
        })
        .expect("disabled incompatible Target");
    assert!(!standby.enabled);
    assert_eq!(
        (
            standby.priority,
            standby.first_token_timeout_ms,
            standby.target_retry_budget,
            standby.target_cooldown_ms,
        ),
        (-3, 4_321, 1, 8_765)
    );
    assert_eq!(fixture.upstream_calls.load(Ordering::SeqCst), 0);

    admin
        .update_model(
            &eligible_route.model_id,
            UpdateRoute {
                targets: Some(fixture.targets_with_incompatible_enabled(&persisted_route)),
                ..Default::default()
            },
        )
        .await?;
    let stale = admin.get_media_generation_config().await?;
    assert!(!stale.validation.image.valid);
    assert_eq!(
        stale.validation.image.code,
        Some("media_generation_no_eligible_routes")
    );

    let disabled = admin
        .update_media_generation_config(GenerationRouteFixture::config(&eligible_route, false))
        .await?;
    assert!(!disabled.config.image.enabled);
    let persisted_disabled = admin.get_media_generation_config().await?;
    assert!(!persisted_disabled.config.image.enabled);
    assert_eq!(fixture.upstream_calls.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn generation_enablement_does_not_block_route_purpose_changes_or_deletion()
-> anyhow::Result<()> {
    let fixture = GenerationRouteFixture::new().await?;
    let admin = fixture.gateway.admin();
    let route = fixture.create_route("unbound-image", false).await?;
    admin
        .update_media_generation_config(GenerationRouteFixture::config(&route, true))
        .await?;
    admin
        .update_model(
            &route.model_id,
            UpdateRoute {
                purpose: Some(stravia_core::db::models::RoutePurpose::Inference),
                ..Default::default()
            },
        )
        .await?;
    assert!(
        admin
            .list_eligible_media_generation_routes(MediaGenerationKind::Image)
            .await?
            .is_empty()
    );
    assert!(
        !admin
            .get_media_generation_config()
            .await?
            .validation
            .image
            .valid
    );
    admin.delete_model(&route.model_id).await?;
    assert!(
        admin
            .get_media_generation_config()
            .await?
            .config
            .image
            .enabled
    );
    assert_eq!(fixture.upstream_calls.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn operation_filter_excludes_only_mismatches_before_real_adapter_validation()
-> anyhow::Result<()> {
    let fixture = GenerationRouteFixture::new().await?;
    let admin = fixture.gateway.admin();
    let route = fixture.create_route("filtered-image", true).await?;
    let provider_id = &fixture.incompatible_provider.id;
    let model = admin.get_provider_model(provider_id, CODEX_MODEL).await?;
    admin
        .update_provider_model(
            provider_id,
            CODEX_MODEL,
            stravia_core::provider_models::UpdateProviderModel {
                changes: std::collections::BTreeMap::from([(
                    "operations".to_string(),
                    json!(["infer"]),
                )]),
                revision: model.revision,
            },
        )
        .await?;
    let saved = admin
        .update_media_generation_config(GenerationRouteFixture::config(&route, true))
        .await?;
    assert!(
        saved.validation.image.valid,
        "mismatched incompatible Target is excluded before adapter validation"
    );
    let retained = admin.get_model(&route.model_id).await?;
    assert_eq!(retained.targets.len(), 2);
    assert!(
        retained
            .targets
            .iter()
            .find(|target| target
                .provider_id()
                .is_some_and(|id| id.as_str() == provider_id))
            .unwrap()
            .purpose_mismatch
    );

    let model = admin.get_provider_model(provider_id, CODEX_MODEL).await?;
    admin
        .update_provider_model(
            provider_id,
            CODEX_MODEL,
            stravia_core::provider_models::UpdateProviderModel {
                changes: std::collections::BTreeMap::from([(
                    "operations".to_string(),
                    json!(["infer", "image_generation"]),
                )]),
                revision: model.revision,
            },
        )
        .await?;
    let invalid = admin.get_media_generation_config().await?;
    assert_eq!(
        invalid.validation.image.code,
        Some("media_generation_no_eligible_routes")
    );
    for provider_id in [
        &fixture.compatible_provider.id,
        &fixture.incompatible_provider.id,
    ] {
        let model = admin.get_provider_model(provider_id, CODEX_MODEL).await?;
        admin
            .update_provider_model(
                provider_id,
                CODEX_MODEL,
                stravia_core::provider_models::UpdateProviderModel {
                    changes: std::collections::BTreeMap::from([(
                        "operations".to_string(),
                        json!(["infer"]),
                    )]),
                    revision: model.revision,
                },
            )
            .await?;
    }
    let drifted = admin.get_media_generation_config().await?;
    assert!(!drifted.validation.image.valid);
    assert_eq!(
        drifted.validation.image.code,
        Some("media_generation_no_eligible_routes")
    );
    assert!(
        admin
            .list_eligible_media_generation_routes(MediaGenerationKind::Image)
            .await?
            .iter()
            .all(|candidate| candidate.id != route.model_id.as_str())
    );
    let saved = admin
        .update_media_generation_config(GenerationRouteFixture::config(&route, true))
        .await?;
    assert!(saved.config.image.enabled);
    assert!(!saved.validation.image.valid);
    let disabled = admin
        .update_media_generation_config(GenerationRouteFixture::config(&route, false))
        .await?;
    assert!(!disabled.config.image.enabled);
    assert_eq!(fixture.upstream_calls.load(Ordering::SeqCst), 0);
    Ok(())
}
