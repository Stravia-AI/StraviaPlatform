use serde_json::{Value, json};

use super::{AdminService, routes::RouteModule};
use stravia_core::connect_client_apply::{
    ConnectClientApplyError, ConnectClientApplyInput, ConnectClientId, ConnectClientModel,
};
use stravia_core::db::models::{RouteConfig, RoutePurpose};
use stravia_core::error::GatewayError;
use stravia_core::media_generation::config::eligible_image_routes_for_access;
use stravia_core::proxy::security::{ClientCredential, ModelCatalogAccess, Security};

struct OmpChoices {
    routes: Vec<RouteConfig>,
    image_generation: &'static str,
    image_model_count: usize,
    search: &'static str,
    media_understanding: bool,
}

impl AdminService {
    /// 实时客户端目录和接入页共享项目授权与公开路由身份。不要持有缓存读锁执行能力探测。
    pub(crate) async fn client_routes(
        &self,
        access: &ModelCatalogAccess,
        with_compaction: bool,
    ) -> anyhow::Result<Vec<RouteConfig>> {
        self.project_routes(access, with_compaction, false).await
    }

    async fn project_routes(
        &self,
        access: &ModelCatalogAccess,
        with_compaction: bool,
        legacy: bool,
    ) -> anyhow::Result<Vec<RouteConfig>> {
        let mut routes = self
            .gw
            .model_cache
            .load()
            .models()
            .iter()
            .filter(|route| {
                (route.purpose == Some(RoutePurpose::Inference)
                    || (legacy && route.purpose == Some(RoutePurpose::ImageGeneration)))
                    && !route.model_id.trim().is_empty()
                    && access.allows(&route.id)
            })
            .cloned()
            .collect::<Vec<_>>();
        RouteModule::new(&self.gw)
            .project_client_capabilities(&mut routes, with_compaction)
            .await?;
        routes.sort_by(|left, right| {
            left.effective_display_name()
                .cmp(right.effective_display_name())
                .then_with(|| left.model_id.cmp(&right.model_id))
        });
        Ok(routes)
    }

    /// 以接入 Key 查询客户端扩展的对话、生图可用状态和项目搜索状态。只读，不执行推理或工具。
    /// 鉴权、存储或配置读取失败时返回错误，不能降级成空的候选列表。
    pub async fn omp_options(&self, api_key: String) -> Result<Value, GatewayError> {
        let choices = self.omp_choices(api_key, false).await?;
        let models = choices.routes.iter()
            .map(|route| json!({"modelId":route.model_id, "displayName":route.effective_display_name()}))
            .collect::<Vec<_>>();
        Ok(json!({
            "models": models,
            "imageGeneration": choices.image_generation,
            "imageModelCount": choices.image_model_count,
            "webSearch": choices.search
        }))
    }

    /// 预览与确认时重新校验扩展选择，使用服务端真实投影判断静态配置归属。
    /// 失效的 Key 或路由必须重新选择，不能按旧目录写入；其他客户端保持原有规划方式。
    pub async fn prepare_connect_client(
        &self,
        input: &mut ConnectClientApplyInput,
        for_desktop: bool,
    ) -> Result<(), ConnectClientApplyError> {
        if !input.uses_extension() {
            return Ok(());
        }
        let invalid = || ConnectClientApplyError {
            code: "invalid_input",
            message: "Refresh the API key and available models and tools".into(),
            path: None,
        };
        let choices = self
            .omp_choices(input.api_key.clone(), for_desktop)
            .await
            .map_err(|error| {
                if error.http_status().is_client_error() {
                    invalid()
                } else {
                    tracing::warn!(
                        code = error.stable_code(),
                        "client extension options unavailable"
                    );
                    ConnectClientApplyError {
                        code: "options_unavailable",
                        message: "Could not load available models and tools".into(),
                        path: None,
                    }
                }
            })?;
        if let Some(options) = &input.omp
            && ((options.web_search && choices.search != "available")
                || (options.image_generation && choices.image_generation != "available"))
        {
            return Err(invalid());
        }
        if input.omp.is_none() && !matches!(input.tool, ConnectClientId::Omp) {
            // 无模型的扩展升级保留现有选择，不能转换成静态模型安装。
            return Ok(());
        }
        input.models = choices
            .routes
            .iter()
            .map(ConnectClientModel::from)
            .collect();
        input.transparent_image_input_enabled = choices.media_understanding;
        Ok(())
    }

    async fn omp_choices(
        &self,
        api_key: String,
        for_desktop: bool,
    ) -> Result<OmpChoices, GatewayError> {
        let access = Security::new(self.gw.storage.auth())
            .model_catalog_access(&ClientCredential::from_secret(Some(api_key)))
            .await?;
        self.project_omp_options(&access, for_desktop)
            .await
            .map_err(GatewayError::internal)
    }

    async fn project_omp_options(
        &self,
        access: &ModelCatalogAccess,
        for_desktop: bool,
    ) -> anyhow::Result<OmpChoices> {
        let search = self
            .gw
            .effective_project_config()
            .resolve_web_search(&access.project_id)
            .await?;
        let status = if !search.enabled {
            "disabled"
        } else if stravia_core::web_search::has_valid_binding(&self.gw, &search).await? {
            "available"
        } else {
            "unbound"
        };
        let (image_generation, image_model_count) =
            match eligible_image_routes_for_access(&self.gw, access).await? {
                None => ("disabled", 0),
                Some(images) if images.is_empty() => ("no_models", 0),
                Some(images) => ("available", images.len()),
            };
        // 旧版把生图和对话路由写在一起；仅桌面迁移验证需复原该投影。
        let routes = self
            .project_routes(access, for_desktop, for_desktop)
            .await?;
        Ok(OmpChoices {
            routes,
            image_generation,
            image_model_count,
            search: status,
            media_understanding: access.media_understanding(),
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::GatewayAdminExt;
    use stravia_core::Gateway;
    use stravia_core::config::GatewayConfig;
    use stravia_core::db::models::{
        CreateApiKey, CreateProject, CreateProvider, CreateRoute, CreateTarget,
        ProviderCredentialInput, ProviderSourceInput, RoutePurpose, UpdateProject,
    };

    #[tokio::test]
    async fn omp_options_preserves_duplicate_display_names_and_respects_project_revocation() {
        let data_dir = tempfile::tempdir().expect("temp data dir");
        let gateway = Gateway::new(GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .expect("gateway init");
        let provider = gateway
            .admin()
            .create_provider(CreateProvider {
                name: Some("Omp Options Provider".into()),
                source: ProviderSourceInput::Custom {
                    vendor: "custom".into(),
                    channel: "default".into(),
                    protocol: Some("openai-compatible".into()),
                    base_url: "http://127.0.0.1:9/v1".into(),
                    models_source: None,
                    static_models: None,
                },
                credential: ProviderCredentialInput::ApiKey {
                    value: "test-key".into(),
                },
                vendor_options: Default::default(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            })
            .await
            .expect("create provider");
        for model_id in ["upstream-a", "upstream-b"] {
            gateway
                .admin()
                .create_manual_provider_model(
                    &provider.id,
                    model_id,
                    stravia_core::provider_models::CreateManualProviderModel {
                        metadata: serde_json::json!({
                            "id": model_id,
                            "name": model_id,
                            "modalities": {
                                "input": ["text"],
                                "output": ["text"]
                            }
                        }),
                        template_id: None,
                    },
                )
                .await
                .expect("create manual provider model");
        }
        let mk_target = |model: &str| CreateTarget {
            provider_id: provider.id.clone(),
            worker_id: None,
            worker_engine_id: None,
            model: model.into(),
            enabled: true,
            priority: Some(0),
            first_token_timeout_ms: None,
            target_retry_budget: None,
            target_cooldown_ms: None,
            max_queue_wait_ms: None,
            config_mode: None,
            thinking_level_map: vec![],
        };
        let first = gateway
            .admin()
            .create_model(CreateRoute {
                purpose: RoutePurpose::Inference,
                model_id: "first-model".into(),
                display_name: Some("Shared label".into()),
                balance: None,
                billing: None,
                default_thinking_level: None,
                targets: vec![mk_target("upstream-a")],
            })
            .await
            .expect("create first route");
        let second = gateway
            .admin()
            .create_model(CreateRoute {
                purpose: RoutePurpose::Inference,
                model_id: "second-model".into(),
                display_name: Some("Shared label".into()),
                balance: None,
                billing: None,
                default_thinking_level: None,
                targets: vec![mk_target("upstream-b")],
            })
            .await
            .expect("create second route");
        let project = gateway
            .admin()
            .create_project(CreateProject {
                name: "Scoped".into(),
                description: String::new(),
                icon: Default::default(),
                is_enabled: Some(true),
                rpm_limit: None,
                spend_limit: None,
                spend_reset_policy: None,
                allow_all_models: Some(false),
                model_ids: vec![first.id.to_string(), second.id.to_string()],
            })
            .await
            .expect("create project");
        let key = gateway
            .admin()
            .create_api_key(CreateApiKey {
                key: None,
                name: "omp-key".into(),
                project_id: Some(project.id.clone()),
                rpm_limit: None,
                spend_limit: None,
                spend_reset_policy: None,
                expires_at: None,
                history_recall_enabled: false,
                transparent_injection_enabled: false,
            })
            .await
            .expect("create key");

        let options = gateway
            .admin()
            .omp_options(key.token.clone())
            .await
            .expect("omp options");
        assert_eq!(
            options["models"],
            serde_json::json!([
                {"modelId": "first-model", "displayName": "Shared label"},
                {"modelId": "second-model", "displayName": "Shared label"}
            ])
        );

        // 便携扩展和提示词使用完全相同的文件。读取说明不能续期，文件链接不能越权领取。
        let admin = gateway.admin();
        let input: super::ConnectClientApplyInput = serde_json::from_value(serde_json::json!({
            "tool": "omp", "apiKey": key.token, "host": "http://localhost:7331",
            "models": [], "omp": {"webSearch": false, "compactionModel": "first-model"}
        }))
        .unwrap();
        let early_link = admin
            .issue_connect_prompt(project.id.clone(), key.id.clone(), input.clone())
            .await
            .unwrap();
        let link = admin
            .issue_connect_prompt(project.id.clone(), key.id.clone(), input)
            .await
            .unwrap();
        let ticket = link.rsplit('/').next().unwrap();
        let text = admin.connect_prompt(ticket).unwrap();
        assert!(!text.contains(&key.token));
        assert!(text.contains("\"compactionModel\": \"first-model\""));
        let files = text
            .lines()
            .filter_map(|line| line.strip_prefix("GET "))
            .collect::<Vec<_>>();
        let file_id = files[0].rsplit('/').nth(2).unwrap();
        let mut downloads = files.iter().map(|url| {
            let index = url.rsplit('/').next().unwrap().parse().unwrap();
            admin.connect_prompt_file(file_id, index).unwrap()
        });
        let config = downloads.next().unwrap();
        assert!(config.contains("__STRAVIA_API_KEY__"));
        assert!(!config.contains(&key.token));
        let plugin = downloads.next().unwrap();
        assert!(plugin.contains("stravia.json"));
        assert!(!plugin.contains(&key.token));
        assert!(admin.claim_connect_key(file_id).await.unwrap().is_none());
        assert!(admin.connect_prompt(file_id).is_none());
        fn claim_ticket(text: &str) -> &str {
            text.split('\'')
                .find(|s| s.ends_with("/key"))
                .unwrap()
                .rsplit('/')
                .nth(1)
                .unwrap()
        }
        let early_text = admin
            .connect_prompt(early_link.rsplit('/').next().unwrap())
            .unwrap();
        let early = claim_ticket(&early_text);
        let late = claim_ticket(&text);
        // 只在推进时间时暂停，避免 SQLite 等待连接期间 Tokio 自动跳到定时器终点。
        async fn advance(seconds: u64) {
            tokio::time::pause();
            tokio::time::advance(std::time::Duration::from_secs(seconds)).await;
            tokio::time::resume();
        }
        advance(300).await;
        assert!(
            admin.claim_connect_key(early).await.unwrap().as_deref() == Some(key.token.as_str())
        );
        advance(599).await;
        assert!(admin.connect_prompt(ticket).is_some());
        advance(1).await;
        assert!(admin.connect_prompt(ticket).is_none());
        assert!(admin.connect_prompt_file(file_id, 0).is_none());
        advance(300).await;
        assert!(
            admin.claim_connect_key(late).await.unwrap().as_deref() == Some(key.token.as_str())
        );
        advance(899).await;
        assert!(
            admin.claim_connect_key(early).await.unwrap().as_deref() == Some(key.token.as_str())
        );
        advance(1).await;
        assert!(admin.claim_connect_key(early).await.unwrap().is_none());
        advance(599).await;
        assert!(
            admin.claim_connect_key(late).await.unwrap().as_deref() == Some(key.token.as_str())
        );
        advance(1).await;
        assert!(admin.claim_connect_key(late).await.unwrap().is_none());

        gateway
            .admin()
            .update_project(
                &project.id,
                UpdateProject {
                    model_ids: Some(Vec::new()),
                    ..Default::default()
                },
            )
            .await
            .expect("revoke");
        let empty = gateway
            .admin()
            .omp_options(key.token.clone())
            .await
            .expect("empty options");
        assert_eq!(empty["models"], serde_json::json!([]));
        assert_eq!(empty["imageGeneration"], serde_json::json!("disabled"));
        assert_eq!(empty["imageModelCount"], serde_json::json!(0));

        for tool in [
            "pi",
            "deepseek-harness",
            "opencode",
            "openclaw",
            "hermes-agent",
        ] {
            let mut input = serde_json::from_value(serde_json::json!({
                "tool": tool, "apiKey": key.token, "host": "http://localhost:7331",
                "models": [{"modelId": "first-model", "displayName": "Shared label"}],
                "omp": {"webSearch": false, "imageGeneration": false},
            }))
            .unwrap();
            gateway
                .admin()
                .prepare_connect_client(&mut input, false)
                .await
                .unwrap();
            assert!(input.models.is_empty());
            assert_eq!(
                stravia_core::connect_client_apply::preview_connect_client_apply(&input)
                    .unwrap_err()
                    .code,
                "invalid_input"
            );
            input.omp.as_mut().unwrap().image_generation = true;
            assert_eq!(
                gateway
                    .admin()
                    .prepare_connect_client(&mut input, false)
                    .await
                    .unwrap_err()
                    .code,
                "invalid_input"
            );
        }

        gateway
            .admin()
            .update_media_generation_config(stravia_core::media_generation::MediaGenerationConfig {
                image: stravia_core::media_generation::ImageGenerationConfig { enabled: true },
                speech: stravia_core::media_generation::SpeechGenerationConfig { enabled: false },
            })
            .await
            .expect("enable image generation");
        let no_models = gateway
            .admin()
            .omp_options(key.token)
            .await
            .expect("no_models options");
        assert_eq!(no_models["imageGeneration"], serde_json::json!("no_models"));
        assert_eq!(no_models["imageModelCount"], serde_json::json!(0));
    }
}
