use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use crate::Gateway;
use crate::config::GatewayConfig;
use crate::db::models::{
    CreateProviderRecord, CreateRoute, CreateTarget, Provider, RouteConfig, UpdateRoute,
    UpsertOAuthCredential,
};
use crate::media_generation::{
    ImageGenerationConfig, MediaGenerationConfig, MediaGenerationKind, SpeechGenerationConfig,
};
use crate::provider_models::CreateManualProviderModel;
use serde_json::json;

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
            Arc::new(crate::storage::MemoryStorage::new(
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )),
        )
        .await?;
        crate::plugin::test_support::install_distributed_vendor(&gateway, "openai-codex").await?;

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
                name: "Codex image Provider".into(),
                vendor: Some("openai-codex".into()),
                protocol: "open-responses".into(),
                base_url: upstream_url.clone(),
                preset_key: Some("openai".into()),
                channel: Some("codex".into()),
                models_source: None,
                static_models: None,
                api_key: String::new(),
                adapter_credentials: "{}".into(),
                vendor_options: "{}".into(),
                auth_mode: "oauth".into(),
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
                proxy_mode: "none".into(),
            })
            .await?;

        gateway
            .storage
            .oauth_credentials()
            .upsert(
                &compatible_provider.id,
                UpsertOAuthCredential {
                    driver_key: "openai-codex".into(),
                    scheme: "oauth_auth_code_pkce".into(),
                    access_token: "local-test-access-token".into(),
                    resource_url: Some(upstream_url),
                    ..Default::default()
                },
            )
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
                            "capabilities": ["infer", "media_image"],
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
                purpose: crate::db::models::RoutePurpose::ImageGeneration,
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

    fn config(route: &RouteConfig, enabled: bool) -> MediaGenerationConfig {
        MediaGenerationConfig {
            image: ImageGenerationConfig {
                enabled,
                route_id: Some(route.model_id.clone().into()),
            },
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
async fn route_qualification_is_atomic_and_a_stale_binding_can_be_disabled() -> anyhow::Result<()> {
    let fixture = GenerationRouteFixture::new().await?;
    let admin = fixture.gateway.admin();

    let eligible_route = fixture.create_route("public-image-model", false).await?;
    let saved = admin
        .update_media_generation_config(GenerationRouteFixture::config(&eligible_route, true))
        .await?;
    assert!(saved.validation.image.valid);
    assert_eq!(
        saved.config.image.route_id.as_deref(),
        Some("public-image-model")
    );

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

    let error = admin
        .update_media_generation_config(GenerationRouteFixture::config(&mixed_route, true))
        .await
        .expect_err("an enabled incompatible Target must reject the whole binding");
    assert_eq!(error.code, "media_generation_target_incompatible");
    let after_rejection = admin.get_media_generation_config().await?;
    assert!(after_rejection.config.image.enabled);
    assert_eq!(
        after_rejection.config.image.route_id.as_deref(),
        Some("public-image-model"),
        "a rejected binding must not overwrite the active configuration"
    );
    assert!(after_rejection.validation.image.valid);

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
        Some("media_generation_target_incompatible")
    );

    let disabled = admin
        .update_media_generation_config(GenerationRouteFixture::config(&eligible_route, false))
        .await?;
    assert!(!disabled.config.image.enabled);
    assert_eq!(
        disabled.config.image.route_id.as_deref(),
        Some("public-image-model")
    );
    let persisted_disabled = admin.get_media_generation_config().await?;
    assert!(!persisted_disabled.config.image.enabled);
    assert_eq!(fixture.upstream_calls.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn image_reference_blocks_text_even_when_disabled_until_explicitly_cleared()
-> anyhow::Result<()> {
    let fixture = GenerationRouteFixture::new().await?;
    let admin = fixture.gateway.admin();
    let route = fixture.create_route("referenced-image", false).await?;
    admin
        .update_media_generation_config(GenerationRouteFixture::config(&route, false))
        .await?;
    let error = admin
        .update_model(
            &route.model_id,
            UpdateRoute {
                purpose: Some(crate::db::models::RoutePurpose::Inference),
                ..Default::default()
            },
        )
        .await
        .expect_err("disabled image generation still holds its Route reference");
    let in_use = error
        .downcast_ref::<crate::ResourceInUseError>()
        .expect("bound route purpose change returns ResourceInUseError");
    assert_eq!(in_use.blockers.len(), 1);
    assert_eq!(in_use.blockers[0].kind, "media_generation");
    assert_eq!(in_use.blockers[0].id, "image");
    assert_eq!(
        admin.get_model(&route.model_id).await?.purpose,
        Some(crate::db::models::RoutePurpose::ImageGeneration)
    );

    let cleared = admin
        .update_media_generation_config(MediaGenerationConfig {
            image: ImageGenerationConfig {
                enabled: false,
                route_id: None,
            },
            speech: SpeechGenerationConfig::default(),
        })
        .await?;
    assert!(!cleared.config.image.enabled);
    assert!(cleared.config.image.route_id.is_none());
    admin
        .update_model(
            &route.model_id,
            UpdateRoute {
                purpose: Some(crate::db::models::RoutePurpose::Inference),
                ..Default::default()
            },
        )
        .await?;
    assert!(
        admin
            .list_eligible_media_generation_routes(MediaGenerationKind::Image)
            .await?
            .iter()
            .all(|candidate| candidate.id != route.model_id.as_str())
    );
    let error = admin
        .update_media_generation_config(GenerationRouteFixture::config(&route, true))
        .await
        .expect_err("a text-output Route cannot be bound as image generation");
    assert_eq!(error.code, "media_generation_route_purpose_mismatch");
    assert_eq!(fixture.upstream_calls.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn modality_filter_excludes_only_mismatches_before_real_adapter_validation()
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
            crate::provider_models::UpdateProviderModel {
                changes: std::collections::BTreeMap::from([(
                    "modalities.output".to_string(),
                    json!(["text"]),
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
            crate::provider_models::UpdateProviderModel {
                changes: std::collections::BTreeMap::from([(
                    "modalities.output".to_string(),
                    json!(["text", "image"]),
                )]),
                revision: model.revision,
            },
        )
        .await?;
    let invalid = admin.get_media_generation_config().await?;
    assert_eq!(
        invalid.validation.image.code,
        Some("media_generation_target_incompatible")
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
                crate::provider_models::UpdateProviderModel {
                    changes: std::collections::BTreeMap::from([(
                        "modalities.output".to_string(),
                        json!(["text"]),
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
        Some("media_generation_targets_purpose_mismatch")
    );
    assert!(
        admin
            .list_eligible_media_generation_routes(MediaGenerationKind::Image)
            .await?
            .iter()
            .all(|candidate| candidate.id != route.model_id.as_str())
    );
    let error = admin
        .update_media_generation_config(GenerationRouteFixture::config(&route, true))
        .await
        .expect_err("enabled Targets with output drift cannot qualify an image Route");
    assert_eq!(error.code, "media_generation_targets_purpose_mismatch");
    let disabled = admin
        .update_media_generation_config(GenerationRouteFixture::config(&route, false))
        .await?;
    assert!(!disabled.config.image.enabled);
    assert_eq!(
        disabled.config.image.route_id.as_deref(),
        Some("filtered-image")
    );
    let cleared = admin
        .update_media_generation_config(MediaGenerationConfig {
            image: ImageGenerationConfig {
                enabled: false,
                route_id: None,
            },
            speech: SpeechGenerationConfig::default(),
        })
        .await?;
    assert!(cleared.config.image.route_id.is_none());
    assert_eq!(fixture.upstream_calls.load(Ordering::SeqCst), 0);
    Ok(())
}
