use serde_json::{Value, json};

use super::{AdminService, routes::RouteModule};
use crate::connect_client_apply::{
    ConnectClientApplyError, ConnectClientApplyInput, ConnectClientId, ConnectClientModel,
};
use crate::db::models::{RouteConfig, RoutePurpose};
use crate::error::GatewayError;
use crate::media_generation::{
    EligibleGenerationRoute, MediaGenerationKind, config::eligible_routes_in_scope,
};
use crate::proxy::security::{ClientCredential, ModelCatalogAccess, Security};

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
        } else if crate::web_search::has_valid_binding(&self.gw, &search).await? {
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
