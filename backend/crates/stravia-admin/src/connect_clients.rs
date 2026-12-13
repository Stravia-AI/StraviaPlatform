use serde_json::{Value, json};

use super::{AdminService, routes::RouteModule};
use stravia_core::connect_client_apply::{
    ConnectClientApplyError, ConnectClientApplyInput, ConnectClientId, ConnectClientModel,
};
use stravia_core::db::models::{RouteConfig, RoutePurpose};
use stravia_core::error::GatewayError;
use stravia_core::media_generation::{
    EligibleGenerationRoute, MediaGenerationKind, config::eligible_routes_in_scope,
};
use stravia_core::proxy::security::{ClientCredential, ModelCatalogAccess, Security};

struct OmpChoices {
    routes: Vec<RouteConfig>,
    images: Vec<EligibleGenerationRoute>,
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
            .read()
            .await
            .models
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

    /// 以接入 Key 查询 omp 的对话、生图候选和项目搜索状态。只读，不执行推理或工具。
    /// 鉴权、存储或配置读取失败时返回错误，不能降级成空的候选列表。
    pub async fn omp_options(&self, api_key: String) -> Result<Value, GatewayError> {
        let choices = self.omp_choices(api_key, false).await?;
        let models = choices.routes.iter()
            .map(|route| json!({"modelId":route.model_id, "displayName":route.effective_display_name()}))
            .collect::<Vec<_>>();
        let image_models = choices
            .images
            .iter()
            .map(|route| {
                json!({
                    "modelId": route.id, "displayName": route.name.as_ref().unwrap_or(&route.id)
                })
            })
            .collect::<Vec<_>>();
        Ok(json!({"models":models, "imageModels":image_models, "webSearch":choices.search}))
    }

    /// 预览与确认时重新校验 omp 选择，使用服务端真实投影判断静态配置归属。
    /// 失效的 Key 或路由必须重新选择，不能按旧目录写入；其他客户端保持原有规划方式。
    pub async fn prepare_connect_client(
        &self,
        input: &mut ConnectClientApplyInput,
        for_desktop: bool,
    ) -> Result<(), ConnectClientApplyError> {
        if !matches!(input.tool, ConnectClientId::Omp) {
            return Ok(());
        }
        let invalid = || ConnectClientApplyError {
            code: "invalid_input",
            message: "Refresh the API key and available omp models and tools".into(),
            path: None,
        };
        let choices = self
            .omp_choices(input.api_key.clone(), for_desktop)
            .await
            .map_err(|error| {
                if error.http_status().is_client_error() {
                    invalid()
                } else {
                    tracing::warn!(code = error.stable_code(), "omp options unavailable");
                    ConnectClientApplyError {
                        code: "options_unavailable",
                        message: "Could not load available omp models and tools".into(),
                        path: None,
                    }
                }
            })?;
        if let Some(options) = &input.omp
            && ((options.web_search && choices.search != "available")
                || options
                    .image_model
                    .as_ref()
                    .is_some_and(|id| !choices.images.iter().any(|image| &image.id == id)))
        {
            return Err(invalid());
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
        // 旧版把生图和对话路由写在一起；仅桌面迁移验证需复原该投影。
        let routes = self
            .project_routes(access, for_desktop, for_desktop)
            .await?;
        let mut images =
            eligible_routes_in_scope(&self.gw, MediaGenerationKind::Image, |id| access.allows(id))
                .await?;
        images.sort_by(|a, b| {
            a.name
                .as_ref()
                .unwrap_or(&a.id)
                .cmp(b.name.as_ref().unwrap_or(&b.id))
                .then(a.id.cmp(&b.id))
        });
        Ok(OmpChoices {
            routes,
            images,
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
                is_enabled: Some(true),
                expires_at: None,
                rpm_limit: None,
                spend_limit: None,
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
            .omp_options(key.token)
            .await
            .expect("empty options");
        assert_eq!(empty["models"], serde_json::json!([]));
        assert_eq!(empty["imageModels"], serde_json::json!([]));
    }
}
