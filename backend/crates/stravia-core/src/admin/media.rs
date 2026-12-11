use super::AdminService;
use async_trait::async_trait;
use std::sync::Arc;
use stravia_media::MediaKind;
use stravia_media::admin::{
    EligibleMediaModel, MediaUnderstandingConfigError, MediaUnderstandingConfigUpdate,
    MediaUnderstandingConfigView,
};
use stravia_media::admin::{MediaAdmin, MediaAdminHost, MediaAdminModel};
use stravia_runtime_contract::agent::AgentDefinitionConfig;
use stravia_runtime_contract::agent::AgentDefinitionId;

struct AdminHost(AdminService);
#[async_trait]
impl MediaAdminHost for AdminHost {
    fn storage_available(&self) -> bool {
        self.0.gw.media_derivatives.is_some()
    }
    async fn config(&self, kind: MediaKind) -> Result<AgentDefinitionConfig, ()> {
        self.0
            .gw
            .agent_definitions
            .get_current(&AgentDefinitionId::new(kind.definition_id()))
            .await
            .map(|record| record.config)
            .map_err(|_| ())
    }
    async fn patch_config(&self, kind: MediaKind, config: AgentDefinitionConfig) -> Result<(), ()> {
        self.0
            .gw
            .agent_definitions
            .patch_config(&AgentDefinitionId::new(kind.definition_id()), config)
            .await
            .map(|_| ())
            .map_err(|_| ())
    }
    async fn audio_config(&self) -> Result<stravia_media::admin::AudioUnderstandingConfig, ()> {
        crate::media::stt_bridge::load_audio_config(&self.0.gw.storage)
            .await
            .map_err(|_| ())
    }
    async fn patch_audio_config(
        &self,
        config: stravia_media::admin::AudioUnderstandingConfig,
    ) -> Result<(), ()> {
        crate::media::stt_bridge::save_audio_config(&self.0.gw.storage, &config)
            .await
            .map_err(|_| ())
    }
    async fn models(&self) -> Result<Vec<MediaAdminModel>, ()> {
        let mut result = Vec::new();
        for model in self.0.list_models().await.map_err(|_| ())? {
            let route = crate::media::route_metadata(&self.0.gw, &model).await;
            let display_name = model.effective_display_name().to_string();
            result.push(MediaAdminModel {
                route,
                view: EligibleMediaModel {
                    id: model.id.into(),
                    model_id: model.model_id.into(),
                    display_name,
                    supported_thinking_levels: model.supported_thinking_levels,
                },
            });
        }
        Ok(result)
    }
}
impl AdminService {
    pub(crate) fn media_admin(&self) -> MediaAdmin {
        MediaAdmin::new(Arc::new(AdminHost(self.clone())))
    }

    pub async fn get_media_understanding_config(
        &self,
    ) -> Result<MediaUnderstandingConfigView, MediaUnderstandingConfigError> {
        self.media_admin().get_media_understanding_config().await
    }
    pub async fn update_media_understanding_config(
        &self,
        kind: MediaKind,
        update: MediaUnderstandingConfigUpdate,
    ) -> Result<MediaUnderstandingConfigView, MediaUnderstandingConfigError> {
        self.media_admin()
            .update_media_understanding_config(kind, update)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stravia_media::admin::MediaUnderstandingState;
    use stravia_runtime_contract::thinking::ThinkingLevel;

    #[tokio::test]
    async fn enabling_media_requires_and_persists_an_explicit_image_model() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let gateway = crate::Gateway::builder(crate::config::GatewayConfig {
            data_dir: directory.path().to_path_buf(),
            ..Default::default()
        })
        .build()
        .await
        .expect("Gateway");
        let admin = gateway.admin();
        let provider = admin
            .gw
            .storage
            .providers()
            .create(crate::db::models::CreateProviderRecord {
                name: "Vision Provider".into(),
                vendor: Some("custom".into()),
                protocol: "openai-compatible".into(),
                base_url: "https://example.com/v1".into(),
                preset_key: None,
                channel: Some("default".into()),
                models_source: None,
                static_models: None,
                api_key: "sk-test".into(),
                adapter_credentials: r#"{"apiKey":"sk-test"}"#.into(),
                vendor_options: "{}".into(),
                auth_mode: "apikey".into(),
                proxy_mode: "none".into(),
            })
            .await
            .expect("Provider");
        admin
            .create_manual_provider_model(
                &provider.id,
                "vision",
                crate::provider_models::CreateManualProviderModel {
                    metadata: serde_json::json!({
                        "id": "vision",
                        "reasoning_efforts": ["medium"],
                        "modalities": { "input": ["text", "image"], "output": ["text"] }
                    }),
                    template_id: None,
                },
            )
            .await
            .expect("Provider Model");
        admin
            .create_manual_provider_model(
                &provider.id,
                "text",
                crate::provider_models::CreateManualProviderModel {
                    metadata: serde_json::json!({
                        "id": "text",
                        "modalities": { "input": ["text"], "output": ["text"] }
                    }),
                    template_id: None,
                },
            )
            .await
            .expect("text-only Provider Model");
        let model = admin
            .create_model(crate::db::models::CreateRoute {
                purpose: crate::db::models::RoutePurpose::Inference,
                model_id: "Visual Route".into(),
                display_name: None,
                balance: Some("traffic_equalization".into()),
                targets: vec![crate::db::models::CreateTarget {
                    provider_id: provider.id.clone(),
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
            .expect("Model");
        let mixed_model = admin
            .create_model(crate::db::models::CreateRoute {
                purpose: crate::db::models::RoutePurpose::Inference,
                model_id: "Mixed Route".into(),
                display_name: None,
                balance: Some("traffic_equalization".into()),
                targets: vec![
                    crate::db::models::CreateTarget {
                        provider_id: provider.id.clone(),
                        worker_id: None,
                        worker_engine_id: None,
                        model: "vision".into(),
                        enabled: true,
                        priority: Some(1),
                        first_token_timeout_ms: None,
                        target_retry_budget: None,
                        target_cooldown_ms: None,
                        max_queue_wait_ms: None,
                        config_mode: None,
                        thinking_level_map: Vec::new(),
                    },
                    crate::db::models::CreateTarget {
                        provider_id: provider.id.clone(),
                        worker_id: None,
                        worker_engine_id: None,
                        model: "text".into(),
                        enabled: true,
                        priority: Some(2),
                        first_token_timeout_ms: None,
                        target_retry_budget: None,
                        target_cooldown_ms: None,
                        max_queue_wait_ms: None,
                        config_mode: None,
                        thinking_level_map: Vec::new(),
                    },
                ],
                default_thinking_level: None,
                billing: None,
            })
            .await
            .expect("mixed Model");
        admin
            .create_manual_provider_model(
                &provider.id,
                "listener",
                crate::provider_models::CreateManualProviderModel {
                    metadata: serde_json::json!({
                        "id": "listener",
                        "reasoning_efforts": ["medium"],
                        "modalities": { "input": ["text", "audio"], "output": ["text"] }
                    }),
                    template_id: None,
                },
            )
            .await
            .expect("audio Provider Model");
        admin
            .create_manual_provider_model(
                &provider.id,
                "painter",
                crate::provider_models::CreateManualProviderModel {
                    metadata: serde_json::json!({
                        "id": "painter",
                        "reasoning_efforts": ["medium"],
                        "modalities": { "input": ["text", "image"], "output": ["image"] }
                    }),
                    template_id: None,
                },
            )
            .await
            .expect("image-output Provider Model");
        let target = |model: &str| crate::db::models::CreateTarget {
            provider_id: provider.id.clone(),
            worker_id: None,
            worker_engine_id: None,
            model: model.into(),
            enabled: true,
            priority: None,
            first_token_timeout_ms: None,
            target_retry_budget: None,
            target_cooldown_ms: None,
            max_queue_wait_ms: None,
            config_mode: None,
            thinking_level_map: Vec::new(),
        };
        let audio_model = admin
            .create_model(crate::db::models::CreateRoute {
                purpose: crate::db::models::RoutePurpose::Inference,
                model_id: "Audio Route".into(),
                display_name: None,
                balance: Some("traffic_equalization".into()),
                targets: vec![target("listener")],
                default_thinking_level: None,
                billing: None,
            })
            .await
            .expect("audio Model");
        let painter_model = admin
            .create_model(crate::db::models::CreateRoute {
                purpose: crate::db::models::RoutePurpose::ImageGeneration,
                model_id: "Painter Route".into(),
                display_name: None,
                balance: Some("traffic_equalization".into()),
                targets: vec![target("painter")],
                default_thinking_level: None,
                billing: None,
            })
            .await
            .expect("image-output Model");

        let before_update = admin
            .get_media_understanding_config()
            .await
            .expect("Media config");
        let eligible = before_update
            .image
            .eligible_models
            .iter()
            .find(|candidate| candidate.id == model.id.as_str())
            .expect("all-image Model should be eligible");
        assert!(
            eligible
                .supported_thinking_levels
                .contains(&ThinkingLevel::Medium)
        );
        assert!(
            !before_update
                .image
                .eligible_models
                .iter()
                .any(|candidate| candidate.id == mixed_model.id.as_str())
        );
        assert!(
            !before_update
                .image
                .eligible_models
                .iter()
                .any(|candidate| candidate.id == painter_model.id.as_str()),
            "an image-output Route accepts images but cannot answer in text"
        );
        let audio_ids = before_update
            .audio
            .eligible_models
            .iter()
            .map(|candidate| candidate.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(audio_ids, [audio_model.id.as_str()]);

        let unsupported_error = admin
            .update_media_understanding_config(
                MediaKind::Image,
                MediaUnderstandingConfigUpdate {
                    enabled: true,
                    model_id: Some(model.id.clone().into()),
                    thinking_level: Some(ThinkingLevel::Max),
                    ..Default::default()
                },
            )
            .await
            .expect_err("hidden Thinking Level should be rejected");
        assert_eq!(
            unsupported_error.code,
            "MEDIA_UNDERSTANDING_THINKING_LEVEL_UNAVAILABLE"
        );
        let wrong_modality = admin
            .update_media_understanding_config(
                MediaKind::Audio,
                MediaUnderstandingConfigUpdate {
                    enabled: true,
                    model_id: Some(model.id.clone().into()),
                    thinking_level: Some(ThinkingLevel::Medium),
                    ..Default::default()
                },
            )
            .await
            .expect_err("an image-only Model cannot be the audio understanding Model");
        assert_eq!(wrong_modality.code, "MEDIA_UNDERSTANDING_MODEL_UNAVAILABLE");

        let updated = admin
            .update_media_understanding_config(
                MediaKind::Image,
                MediaUnderstandingConfigUpdate {
                    enabled: true,
                    model_id: Some(model.id.clone().into()),
                    thinking_level: Some(ThinkingLevel::Medium),
                    ..Default::default()
                },
            )
            .await
            .expect("eligible Media config");

        assert_eq!(updated.image.state, MediaUnderstandingState::Available);
        assert_eq!(updated.image.model_id.as_deref(), Some(model.id.as_str()));
        assert_eq!(updated.image.thinking_level, Some(ThinkingLevel::Medium));
        assert_eq!(
            updated.audio.state,
            MediaUnderstandingState::Disabled,
            "saving the image binding must not enable audio understanding"
        );
        let audio_updated = admin
            .update_media_understanding_config(
                MediaKind::Audio,
                MediaUnderstandingConfigUpdate {
                    enabled: true,
                    model_id: Some(audio_model.id.clone().into()),
                    thinking_level: Some(ThinkingLevel::Medium),
                    ..Default::default()
                },
            )
            .await
            .expect("eligible audio config");
        assert_eq!(
            audio_updated.audio.state,
            MediaUnderstandingState::Available
        );
        assert_eq!(
            audio_updated.image.model_id.as_deref(),
            Some(model.id.as_str())
        );
        let persisted = admin
            .get_media_understanding_config()
            .await
            .expect("persisted Media configuration");
        assert_eq!(
            (persisted.image.model_id, persisted.image.thinking_level),
            (Some(model.id.into()), Some(ThinkingLevel::Medium))
        );
        assert_eq!(
            (persisted.audio.model_id, persisted.audio.thinking_level),
            (Some(audio_model.id.into()), Some(ThinkingLevel::Medium))
        );
    }
}
