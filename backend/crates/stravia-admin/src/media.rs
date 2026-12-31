use super::AdminService;
use stravia_media::MediaKind;
use stravia_media::admin::{
    MediaAdmin, MediaUnderstandingConfigError, MediaUnderstandingConfigUpdate,
    MediaUnderstandingConfigView,
};

impl AdminService {
    pub(crate) fn media_admin(&self) -> MediaAdmin {
        self.gw.media_admin()
    }

    pub async fn get_media_understanding_config(
        &self,
    ) -> Result<MediaUnderstandingConfigView, MediaUnderstandingConfigError> {
        self.media_admin().get_media_understanding_config().await
    }

    pub async fn compare_media_understanding(
        &self,
        kind: MediaKind,
        update: MediaUnderstandingConfigUpdate,
        revision: i64,
    ) -> Result<MediaUnderstandingConfigView, MediaUnderstandingConfigError> {
        let _guard = self.gw.route_media_mutation.lock().await;
        self.media_admin()
            .compare_and_update(kind, update, revision)
            .await
    }
    /// 校验并保存指定模态的全局理解配置，返回更新后的视图；已被删除的路由无法重新绑定。
    pub async fn update_media_understanding_config(
        &self,
        kind: MediaKind,
        update: MediaUnderstandingConfigUpdate,
    ) -> Result<MediaUnderstandingConfigView, MediaUnderstandingConfigError> {
        // 与路由及供应商删除共用锁，覆盖候选校验、定义写入及 STT 配置写入。
        // GatewayMediaAdminHost 只读路由并访问定义/存储，不回调加锁的路由写入口。
        let _guard = self.gw.route_media_mutation.lock().await;
        self.media_admin()
            .update_media_understanding_config(kind, update)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GatewayAdminExt;
    use stravia_media::admin::MediaUnderstandingState;
    use stravia_runtime_contract::thinking::ThinkingLevel;

    #[tokio::test]
    async fn route_config_writes_wait_for_route_mutation() -> anyhow::Result<()> {
        use stravia_core::platform_llm::UpdatePlatformLlmConfig;
        use stravia_core::storage::MemoryStorage;
        let dir = tempfile::tempdir()?;
        // 内存存储不会因等待数据库 I/O 而让未持锁的写入也返回 Pending。
        let gateway = stravia_core::Gateway::from_storage(
            stravia_core::config::GatewayConfig {
                data_dir: dir.path().to_owned(),
                catalog_base_url: None,
                ..Default::default()
            },
            std::sync::Arc::new(MemoryStorage::new(vec![], vec![], vec![])),
        )
        .await?;
        let admin = gateway.admin();
        let guard = gateway.route_media_mutation.lock().await;
        let generation = admin.compare_media_generation(Default::default(), 0);
        let platform = admin.compare_platform_llm(UpdatePlatformLlmConfig { route_id: None }, 0);
        tokio::pin!(generation, platform);
        assert!(futures::poll!(&mut generation).is_pending());
        assert!(futures::poll!(&mut platform).is_pending());
        drop(guard);
        assert_eq!(generation.await?.revision, 1);
        assert_eq!(platform.await?.revision, 1);
        gateway.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn enabling_media_requires_and_persists_an_explicit_image_model() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let gateway = stravia_core::Gateway::builder(stravia_core::config::GatewayConfig {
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
            .create(stravia_core::db::models::CreateProviderRecord {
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
                rpm_limit: None,
                proxy_mode: "none".into(),
            })
            .await
            .expect("Provider");
        admin
            .create_manual_provider_model(
                &provider.id,
                "vision",
                stravia_core::provider_models::CreateManualProviderModel {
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
                stravia_core::provider_models::CreateManualProviderModel {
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
            .create_model(stravia_core::db::models::CreateRoute {
                purpose: stravia_core::db::models::RoutePurpose::Inference,
                model_id: "Visual Route".into(),
                display_name: None,
                balance: Some("traffic_equalization".into()),
                targets: vec![stravia_core::db::models::CreateTarget {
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
            .create_model(stravia_core::db::models::CreateRoute {
                purpose: stravia_core::db::models::RoutePurpose::Inference,
                model_id: "Mixed Route".into(),
                display_name: None,
                balance: Some("traffic_equalization".into()),
                targets: vec![
                    stravia_core::db::models::CreateTarget {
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
                    stravia_core::db::models::CreateTarget {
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
                stravia_core::provider_models::CreateManualProviderModel {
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
                stravia_core::provider_models::CreateManualProviderModel {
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
        let target = |model: &str| stravia_core::db::models::CreateTarget {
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
            .create_model(stravia_core::db::models::CreateRoute {
                purpose: stravia_core::db::models::RoutePurpose::Inference,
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
            .create_model(stravia_core::db::models::CreateRoute {
                purpose: stravia_core::db::models::RoutePurpose::ImageGeneration,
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

        // 配置先排队：即使先调度级联删除，它也必须看到已保存的引用。
        let guard = gateway.route_media_mutation.lock().await;
        let update = admin.update_media_understanding_config(
            MediaKind::Image,
            MediaUnderstandingConfigUpdate {
                enabled: true,
                model_id: Some(model.id.clone().into()),
                thinking_level: Some(ThinkingLevel::Medium),
                ..Default::default()
            },
        );
        tokio::pin!(update);
        assert!(futures::poll!(&mut update).is_pending());
        drop(guard);
        assert!(gateway.route_media_mutation.try_lock().is_err());
        let (deleted, updated) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(biased; admin.delete_provider(&provider.id), update)
        })
        .await
        .expect("media callbacks must not re-enter the route lock");
        let updated = updated.expect("eligible Media config");
        let error = deleted.expect_err("media binding must block provider cascade");
        assert!(
            error
                .downcast_ref::<stravia_core::error::ResourceInUseError>()
                .is_some()
        );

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

    #[tokio::test]
    async fn audio_stt_bridge_config_validation_and_route_blocker_protection() {
        use crate::GatewayAdminExt;
        use stravia_core::Gateway;
        use stravia_core::config::GatewayConfig;
        use stravia_core::db::models::{
            CreateProviderRecord, CreateRoute, CreateTarget, RoutePurpose, UpdateRoute,
        };
        use stravia_core::error::ResourceInUseError;
        use stravia_core::provider_models::CreateManualProviderModel;
        use stravia_media::admin::AudioUnderstandingMode;
        use stravia_worker::{CreateWorker, ReportedWorkerModel};
        use stravia_worker_contract::{
            DeploymentMode, ModelCapabilityMetadata, ModelInstallState, ModelPurposeKind,
            NodePolicy, WorkerAdminState,
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let gateway = Gateway::builder(GatewayConfig {
            data_dir: dir.path().to_path_buf(),
            ..Default::default()
        })
        .admin_runtime(crate::AdminRuntime::shared())
        .build()
        .await
        .expect("Gateway");
        let admin = gateway.admin();

        let provider = gateway
            .storage
            .providers()
            .create(CreateProviderRecord {
                name: "Text Provider".into(),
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
                rpm_limit: None,
                proxy_mode: "none".into(),
            })
            .await
            .expect("provider");

        admin
            .create_manual_provider_model(
                &provider.id,
                "text-llm",
                CreateManualProviderModel {
                    metadata: serde_json::json!({
                        "id": "text-llm",
                        "reasoning_efforts": ["medium"],
                        "modalities": { "input": ["text"], "output": ["text"] }
                    }),
                    template_id: None,
                },
            )
            .await
            .expect("text provider model");

        let text_route = admin
            .create_model(CreateRoute {
                purpose: RoutePurpose::Inference,
                model_id: "text-analysis-route".into(),
                display_name: Some("Text Analysis".into()),
                balance: Some("traffic_equalization".into()),
                targets: vec![CreateTarget {
                    provider_id: provider.id.clone(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: "text-llm".into(),
                    enabled: true,
                    priority: None,
                    first_token_timeout_ms: None,
                    target_retry_budget: None,
                    target_cooldown_ms: None,
                    max_queue_wait_ms: None,
                    config_mode: None,
                    thinking_level_map: Vec::new(),
                }],
                default_thinking_level: Some(ThinkingLevel::Medium),
                billing: None,
            })
            .await
            .expect("text route");

        let worker = gateway
            .storage
            .workers()
            .create_worker(CreateWorker {
                deployment_mode: DeploymentMode::Remote,
                name: "STT Worker".into(),
                notes: String::new(),
                tags: Vec::new(),
                admin_state: WorkerAdminState::Active,
                node_policy: NodePolicy::default(),
                cost_config_json: None,
            })
            .await
            .expect("worker");

        let stt_caps = ModelCapabilityMetadata {
            supported_purposes: vec![ModelPurposeKind::AudioTranscription],
            supports_timestamps: true,
            ..Default::default()
        };
        gateway
            .storage
            .workers()
            .sync_worker_models(
                &worker.id,
                &[ReportedWorkerModel {
                    engine_id: "audio.cpp".into(),
                    model_id: "whisper-v3".into(),
                    install_state: ModelInstallState::Ready,
                    capabilities: stt_caps,
                    disk_bytes: 1024,
                    last_reported_at: 1_000,
                    source: None,
                }],
                1_000,
            )
            .await
            .expect("sync worker models");

        let stt_route = admin
            .create_model(CreateRoute {
                purpose: RoutePurpose::AudioTranscription,
                model_id: "whisper-stt-route".into(),
                display_name: Some("Whisper STT".into()),
                balance: Some("traffic_equalization".into()),
                targets: vec![CreateTarget {
                    provider_id: Default::default(),
                    worker_id: Some(worker.id.clone()),
                    worker_engine_id: Some("audio.cpp".into()),
                    model: "whisper-v3".into(),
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
            .expect("stt route");

        let initial = admin
            .get_media_understanding_config()
            .await
            .expect("initial config");
        assert_eq!(initial.audio.state, MediaUnderstandingState::Disabled);
        assert_eq!(
            initial.audio.mode,
            Some(AudioUnderstandingMode::NativeInference)
        );
        assert_eq!(
            initial
                .audio
                .eligible_stt_routes
                .as_ref()
                .expect("eligible_stt_routes")
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            vec![stt_route.id.as_str()]
        );
        assert_eq!(
            initial
                .audio
                .eligible_text_models
                .as_ref()
                .expect("eligible_text_models")
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec![text_route.id.as_str()]
        );

        let missing_stt = admin
            .update_media_understanding_config(
                MediaKind::Audio,
                MediaUnderstandingConfigUpdate {
                    enabled: true,
                    model_id: Some(text_route.id.clone().into()),
                    thinking_level: Some(ThinkingLevel::Medium),
                    mode: Some(AudioUnderstandingMode::SttBridge),
                    stt_route_id: None,
                    ..Default::default()
                },
            )
            .await
            .expect_err("missing stt_route_id must fail");
        assert_eq!(missing_stt.code, "MEDIA_UNDERSTANDING_STT_ROUTE_REQUIRED");

        let wrong_stt = admin
            .update_media_understanding_config(
                MediaKind::Audio,
                MediaUnderstandingConfigUpdate {
                    enabled: true,
                    model_id: Some(text_route.id.clone().into()),
                    thinking_level: Some(ThinkingLevel::Medium),
                    mode: Some(AudioUnderstandingMode::SttBridge),
                    stt_route_id: Some(text_route.id.clone().into()),
                    ..Default::default()
                },
            )
            .await
            .expect_err("non-STT route must fail");
        assert_eq!(wrong_stt.code, "MEDIA_UNDERSTANDING_STT_ROUTE_UNAVAILABLE");

        let wrong_analysis = admin
            .update_media_understanding_config(
                MediaKind::Audio,
                MediaUnderstandingConfigUpdate {
                    enabled: true,
                    model_id: Some(stt_route.id.clone().into()),
                    thinking_level: Some(ThinkingLevel::Medium),
                    mode: Some(AudioUnderstandingMode::SttBridge),
                    stt_route_id: Some(stt_route.id.clone().into()),
                    ..Default::default()
                },
            )
            .await
            .expect_err("non-inference route must fail");
        assert_eq!(wrong_analysis.code, "MEDIA_UNDERSTANDING_MODEL_UNAVAILABLE");

        let saved = admin
            .update_media_understanding_config(
                MediaKind::Audio,
                MediaUnderstandingConfigUpdate {
                    enabled: true,
                    model_id: Some(text_route.id.clone().into()),
                    thinking_level: Some(ThinkingLevel::Medium),
                    mode: Some(AudioUnderstandingMode::SttBridge),
                    stt_route_id: Some(stt_route.id.clone().into()),
                    default_language: Some("zh".into()),
                    default_prompt: Some("technical meeting".into()),
                    max_audio_duration_sec: Some(600),
                },
            )
            .await
            .expect("valid stt_bridge config");
        assert_eq!(saved.audio.state, MediaUnderstandingState::Available);
        assert_eq!(saved.audio.mode, Some(AudioUnderstandingMode::SttBridge));
        assert_eq!(
            saved.audio.stt_route_id.as_deref(),
            Some(stt_route.id.as_str())
        );
        assert_eq!(saved.audio.default_language.as_deref(), Some("zh"));
        assert_eq!(
            saved.audio.default_prompt.as_deref(),
            Some("technical meeting")
        );
        assert_eq!(saved.audio.max_audio_duration_sec, Some(600));

        let del_stt_err = admin
            .delete_model(&stt_route.model_id)
            .await
            .expect_err("bound stt_route cannot be deleted");
        let in_use = del_stt_err
            .downcast_ref::<ResourceInUseError>()
            .expect("ResourceInUseError");
        assert_eq!(in_use.code(), "resource_in_use");
        assert!(
            in_use
                .blockers
                .iter()
                .any(|b| b.kind == "media_understanding_audio_stt")
        );

        let del_text_err = admin
            .delete_model(&text_route.model_id)
            .await
            .expect_err("bound inference route cannot be deleted");
        let in_use = del_text_err
            .downcast_ref::<ResourceInUseError>()
            .expect("ResourceInUseError");
        assert_eq!(in_use.code(), "resource_in_use");
        assert!(
            in_use
                .blockers
                .iter()
                .any(|b| b.kind == "media_understanding_audio")
        );

        let change_purpose_err = admin
            .update_model(
                &stt_route.model_id,
                UpdateRoute {
                    purpose: Some(RoutePurpose::Inference),
                    ..Default::default()
                },
            )
            .await
            .expect_err("bound stt_route purpose cannot be changed");
        assert!(
            change_purpose_err
                .downcast_ref::<ResourceInUseError>()
                .is_some()
        );

        admin
            .update_media_understanding_config(
                MediaKind::Audio,
                MediaUnderstandingConfigUpdate {
                    enabled: false,
                    model_id: None,
                    thinking_level: None,
                    mode: Some(AudioUnderstandingMode::NativeInference),
                    stt_route_id: None,
                    ..Default::default()
                },
            )
            .await
            .expect("disable audio");
        // 删除先排队：并发更新必须重新校验，不能留下已删除的 STT 引用。
        let guard = gateway.route_media_mutation.lock().await;
        let delete = admin.delete_model(&stt_route.model_id);
        tokio::pin!(delete);
        assert!(futures::poll!(&mut delete).is_pending());
        let update = admin.update_media_understanding_config(
            MediaKind::Audio,
            MediaUnderstandingConfigUpdate {
                enabled: true,
                model_id: Some(text_route.id.clone().into()),
                thinking_level: Some(ThinkingLevel::Medium),
                mode: Some(AudioUnderstandingMode::SttBridge),
                stt_route_id: Some(stt_route.id.clone().into()),
                ..Default::default()
            },
        );
        tokio::pin!(update);
        assert!(futures::poll!(&mut update).is_pending());
        drop(guard);
        let (deleted, updated) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(delete, update)
        })
        .await
        .expect("concurrent route delete and media update must finish");
        deleted.expect("unbound stt_route can now be deleted");
        assert_eq!(
            updated.unwrap_err().code,
            "MEDIA_UNDERSTANDING_STT_ROUTE_UNAVAILABLE"
        );
        assert_eq!(
            admin
                .get_media_understanding_config()
                .await
                .unwrap()
                .audio
                .state,
            MediaUnderstandingState::Disabled
        );
    }
}
