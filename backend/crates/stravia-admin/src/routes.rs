use super::*;
use crate::GatewayAdminExt;
use std::collections::BTreeMap;
use stravia_core::db::models::{RoutePurpose, worker_model_route_purposes, worker_text_model};
use stravia_core::error::{ResourceBlocker, ResourceInUseError};
use stravia_core::provider_models::ModelIndex;
use stravia_core::provider_models::{
    NewProviderModelRecord, ProviderModelRecord, model_id_match_key, normalize_model_id,
};
use stravia_core::storage::traits::BindingChanges;
use stravia_core::thinking::ThinkingMappingSource;
use stravia_core::thinking::generate_thinking_level_map;
use stravia_runtime_contract::thinking::ThinkingLevel;

mod edit;
pub use edit::{RouteEdit, RouteSnapshot};
mod model_discovery;
mod model_records;
mod provider_model_pricing;
mod provider_model_records;
mod thinking_map;
use model_discovery::RouteModelDiscoveryError;
pub use model_records::RouteTargetStatus;
pub(crate) use provider_model_records::sync_failure_cause;

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "backend_kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BindRouteInput {
    Provider {
        #[serde(default)]
        route_id: Option<String>,
        #[serde(default)]
        purpose: Option<RoutePurpose>,
        provider_id: String,
        model: String,
        #[serde(default)]
        priority: Option<i32>,
        #[serde(default)]
        first_token_timeout_ms: Option<i64>,
        #[serde(default)]
        target_retry_budget: Option<i32>,
        #[serde(default)]
        target_cooldown_ms: Option<i64>,
    },
    Worker {
        #[serde(default)]
        route_id: Option<String>,
        #[serde(default)]
        purpose: Option<RoutePurpose>,
        worker_id: String,
        engine_id: String,
        model: String,
        #[serde(default)]
        priority: Option<i32>,
        #[serde(default)]
        first_token_timeout_ms: Option<i64>,
        #[serde(default)]
        target_retry_budget: Option<i32>,
        #[serde(default)]
        target_cooldown_ms: Option<i64>,
        #[serde(default)]
        max_queue_wait_ms: Option<u64>,
    },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "backend_kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum UnbindRouteInput {
    Provider {
        route_id: String,
        provider_id: String,
        model: String,
    },
    Worker {
        route_id: String,
        worker_id: String,
        engine_id: String,
        model: String,
    },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetGroupThinkingResetInput {
    pub enabled: bool,
    pub priority: i32,
    pub model: String,
    #[serde(default)]
    pub provider_type: Option<String>,
    pub level: ThinkingLevel,
    #[serde(default)]
    pub include_custom: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetGroupThinkingRegenerateInput {
    pub enabled: bool,
    pub priority: i32,
    pub model: String,
    #[serde(default)]
    pub provider_type: Option<String>,
    #[serde(default)]
    pub include_custom: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RouteBindTarget {
    Provider {
        provider_id: String,
        model: String,
    },
    Worker {
        worker_id: String,
        engine_id: String,
        model: String,
        max_queue_wait_ms: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RouteBind {
    OneClick {
        target: RouteBindTarget,
        purpose: Option<RoutePurpose>,
    },
    At {
        route_id: String,
        target: RouteBindTarget,
        purpose: Option<RoutePurpose>,
        priority: Option<i32>,
        first_token_timeout_ms: Option<i64>,
        target_retry_budget: Option<i32>,
        target_cooldown_ms: Option<i64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RouteUnbindTarget {
    Provider {
        provider_id: String,
        model: String,
    },
    Worker {
        worker_id: String,
        engine_id: String,
        model: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RouteUnbind {
    pub route_id: String,
    pub target: RouteUnbindTarget,
}

#[derive(Debug, thiserror::Error)]
#[error("BATCH_BIND_REFRESH_FAILED: Bindings saved, but route refresh failed")]
pub struct BatchBindRefreshFailed;

enum PreparedBind {
    Unchanged(RouteConfig),
    Write(PutRoute),
}

pub(crate) struct RouteModule<'a> {
    gw: &'a Gateway,
    // 复制和编辑都让用途、可用性与思考映射校验读取同一份尚未落库的清单。
    staged_models: BTreeMap<String, ModelIndex>,
    staged_provider: Option<&'a Provider>,
}

// Core 尚未对单条路由写入返回类型化约束错误。仅在写入边界核对包含本次 ID 的
// 完整存储诊断；不可用任意上下文或用户输入中的关键词决定分类。
fn route_write_error(error: anyhow::Error, id: &str) -> anyhow::Error {
    let message = error.to_string();
    if message == format!("Route ID already exists: {id}") {
        AdminErrorKind::Conflict.error(
            "ROUTE_ID_CONFLICT",
            &message,
            serde_json::json!({ "route_id": id }),
        )
    } else if message == format!("Route not found: {id}") || message == "Route not found for update"
    {
        error.context(AdminErrorKind::NotFound.plain(message))
    } else {
        route_space_error(error)
    }
}

fn route_space_error(error: anyhow::Error) -> anyhow::Error {
    if error.is::<stravia_core::storage::RouteSpaceMismatch>() {
        return AdminErrorKind::Invalid.error(
            "ROUTE_SPACE_MISMATCH",
            &error.to_string(),
            serde_json::json!({ "action": "create_route" }),
        );
    }
    error
}

fn provider_supports_web_search(gw: &Gateway, provider: &Provider) -> bool {
    use stravia_vendor_sdk::Capability;

    provider
        .vendor
        .as_deref()
        .map(str::trim)
        .is_some_and(|vendor| {
            gw.vendor_plugins
                .descriptor(vendor)
                .is_ok_and(|descriptor| {
                    let channel_id = provider.channel.as_deref().unwrap_or("default");
                    descriptor.channels.iter().any(|channel| {
                        channel.id == channel_id
                            && channel.capabilities.contains(&Capability::Search)
                    })
                })
        })
}

impl<'a> RouteModule<'a> {
    pub(crate) fn new(gw: &'a Gateway) -> Self {
        Self {
            gw,
            staged_models: BTreeMap::new(),
            staged_provider: None,
        }
    }

    async fn target_model(
        &self,
        provider_id: &str,
        model: &str,
    ) -> anyhow::Result<Option<ProviderModelRecord>> {
        if let Some(index) = self.staged_models.get(provider_id) {
            return Ok(index.find(model));
        }
        self.gw
            .storage
            .provider_models()
            .find(provider_id, model)
            .await
    }

    async fn same_model(&self, provider: &str, left: &str, right: &str) -> anyhow::Result<bool> {
        if left == right {
            return Ok(true);
        }
        if !stravia_core::provider_models::model_alias_allowed(left, right)
            || model_id_match_key(left) != model_id_match_key(right)
        {
            return Ok(false);
        }
        let Some(left) = self.target_model(provider, left).await? else {
            return Ok(false);
        };
        Ok(self
            .target_model(provider, right)
            .await?
            .is_some_and(|row| row.model_id == left.model_id))
    }

    async fn has_target(
        &self,
        targets: &[TargetConfig],
        provider: &str,
        model: &str,
    ) -> anyhow::Result<bool> {
        for target in targets {
            if let Some((id, saved)) = target.destination.as_provider()
                && id.as_str() == provider
                && self.same_model(provider, saved.as_str(), model).await?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Route module 唯一的 Provider 读投影入口；与 ProviderConnection::get
    /// 共享「provider not found」错误契约。
    async fn get_provider(&self, provider_id: &str) -> anyhow::Result<Provider> {
        if let Some(provider) = self.staged_provider
            && provider.id == provider_id
        {
            return Ok(provider.clone());
        }
        self.gw
            .storage
            .providers()
            .get(provider_id)
            .await?
            .ok_or_else(|| anyhow::Error::new(crate::AdminError::missing_provider(provider_id)))
    }

    pub(crate) async fn discover_provider_model_ids(
        &self,
        provider_id: &str,
    ) -> Result<Vec<String>, RouteModelDiscoveryError> {
        let discovered =
            model_discovery::discover_provider_models(self.gw, provider_id, false, None).await?;
        let _publication_guard = discovered.write_fence().await.map_err(|error| {
            RouteModelDiscoveryError::DiscoverySetup {
                provider_id: provider_id.to_owned(),
                source: error,
            }
        })?;
        Ok(discovered
            .models
            .into_iter()
            .map(|model| model.id)
            .collect())
    }

    pub(crate) async fn create(&self, input: CreateRoute) -> anyhow::Result<RouteConfig> {
        let _guard = self.gw.route_media_mutation.lock().await;
        let record = self.prepare_create(input).await?;
        self.save_record(record).await
    }

    // 一次级联删除可涉及多条路由，平台绑定只读取一次。检查与写入共用 route_media_mutation。
    async fn collect_route_binding_blockers(
        &self,
        routes: &[RouteConfig],
        next_purpose: Option<RoutePurpose>,
    ) -> anyhow::Result<Vec<ResourceBlocker>> {
        use stravia_runtime_contract::agent::AgentDefinitionId;
        let mut blockers = Vec::new();
        let image = self
            .gw
            .agent_definitions
            .get_current(&AgentDefinitionId::new(
                stravia_media::MediaKind::Image.definition_id(),
            ))
            .await
            .ok();
        let audio = self
            .gw
            .agent_definitions
            .get_current(&AgentDefinitionId::new(stravia_media::AUDIO_DEFINITION_ID))
            .await
            .ok();
        let audio_cfg =
            stravia_core::media::stt_bridge::load_audio_config(&self.gw.storage).await?;
        let search_route_id = self
            .gw
            .admin()
            .get_web_search_config()
            .await?
            .backend
            .and_then(|stravia_web_search::WebSearchBackendDraft::External { route_id }| route_id);
        for route in routes {
            let matches_route =
                |bound: &str| bound == route.id.as_str() || bound == route.model_id.as_str();
            if next_purpose != Some(RoutePurpose::Inference)
                && image
                    .as_ref()
                    .and_then(|record| record.config.model_id.as_deref())
                    .is_some_and(matches_route)
            {
                blockers.push(ResourceBlocker::new(
                    "media_understanding",
                    "image",
                    "Media Understanding (Image)",
                    Some("image".to_owned()),
                ));
            }
            if next_purpose != Some(RoutePurpose::AudioTranscription)
                && audio_cfg.stt_route_id.as_deref().is_some_and(matches_route)
            {
                blockers.push(ResourceBlocker::new(
                    "media_understanding_audio_stt",
                    stravia_media::AUDIO_DEFINITION_ID,
                    "Audio Understanding (STT Bridge)",
                    Some(format!(
                        "Bound as audio_transcription route ({})",
                        route.model_id
                    )),
                ));
            }
            if next_purpose != Some(RoutePurpose::Inference)
                && let Some(record) = &audio
                && (record.config.enabled
                    || audio_cfg.mode == stravia_media::AudioUnderstandingMode::SttBridge)
                && record.config.model_id.as_deref().is_some_and(matches_route)
            {
                blockers.push(ResourceBlocker::new(
                    "media_understanding_audio",
                    stravia_media::AUDIO_DEFINITION_ID,
                    "Audio Understanding",
                    Some(format!("Bound as inference route ({})", route.model_id)),
                ));
            }
            if next_purpose != Some(RoutePurpose::WebSearch)
                && search_route_id.as_deref() == Some(route.model_id.as_str())
            {
                blockers.push(ResourceBlocker::new(
                    "web_search",
                    "external",
                    "Web Search",
                    Some("external".to_owned()),
                ));
            }
        }
        Ok(blockers)
    }

    async fn prepare_create(&self, mut input: CreateRoute) -> anyhow::Result<PutRoute> {
        ensure_route_targets_valid(&input.targets)?;
        self.ensure_new_targets_available(&[], &input.targets)
            .await?;
        self.ensure_targets_match(input.purpose, &[], &input.targets, true)
            .await?;
        if input.purpose == RoutePurpose::Inference {
            self.prepare_thinking_maps(&[], &mut input.targets).await?;
            self.ensure_thinking_controls_representable(&input.targets)
                .await?;
        } else if input
            .targets
            .iter()
            .any(|target| !target.thinking_level_map.is_empty())
        {
            return Err(AdminErrorKind::Invalid.error(
                "THINKING_MAP_NOT_SUPPORTED",
                "thinking_level_map is only supported on inference routes",
                serde_json::json!({ "purpose": input.purpose }),
            ));
        }
        self.resolve_target_config_modes(&[], &mut input.targets)
            .await?;
        self.create_record(input)
    }

    pub(crate) async fn change(
        &self,
        route_id: &str,
        input: UpdateRoute,
    ) -> anyhow::Result<RouteConfig> {
        let _guard = self.gw.route_media_mutation.lock().await;
        self.change_locked(route_id, input).await
    }

    async fn change_locked(
        &self,
        route_id: &str,
        input: UpdateRoute,
    ) -> anyhow::Result<RouteConfig> {
        let current = self.get(route_id).await?;
        let record = self.prepare_change(current, input).await?;
        self.save_record(record).await
    }

    async fn prepare_change(
        &self,
        current: RouteConfig,
        mut input: UpdateRoute,
    ) -> anyhow::Result<PutRoute> {
        if let Some(purpose) = input.purpose {
            let blockers = self
                .collect_route_binding_blockers(std::slice::from_ref(&current), Some(purpose))
                .await?;
            if !blockers.is_empty() {
                return Err(ResourceInUseError::new(
                    "Unbind this Route from active platform features before changing its purpose",
                    blockers,
                )
                .into());
            }
            let retained;
            let targets = match input.targets.as_deref() {
                Some(targets) => targets,
                None => {
                    retained = route_targets_for_update(&current);
                    &retained
                }
            };
            ensure_route_targets_valid(targets)?;
            self.ensure_new_targets_available(&current.targets, targets)
                .await?;
            self.ensure_targets_match(purpose, &[], targets, true)
                .await?;
        } else if let Some(targets) = input.targets.as_deref() {
            let adds_target = targets.iter().any(|target| {
                let Ok(dest) = target.resolve_destination() else {
                    return true;
                };
                !current
                    .targets
                    .iter()
                    .any(|existing| existing.destination == dest)
            });
            if let Some(purpose) = current.purpose {
                self.ensure_targets_match(purpose, &current.targets, targets, false)
                    .await?;
            } else if adds_target {
                return Err(route_unconfigured_error(&current.model_id));
            }
        }
        let effective_purpose = input.purpose.or(current.purpose);
        let auto_cleared_targets = input.targets.is_none()
            && input.purpose.is_some()
            && effective_purpose != Some(RoutePurpose::Inference)
            && current
                .targets
                .iter()
                .any(|target| !target.thinking_level_map.is_empty());
        if auto_cleared_targets {
            let mut cleared = route_targets_for_update(&current);
            for target in &mut cleared {
                target.thinking_level_map.clear();
            }
            input.targets = Some(cleared);
        }
        if let Some(targets) = input.targets.as_mut() {
            if input.purpose.is_none() {
                ensure_route_targets_valid(targets)?;
                self.ensure_new_targets_available(&current.targets, targets)
                    .await?;
            }
            if effective_purpose == Some(RoutePurpose::Inference) {
                self.prepare_thinking_maps(&current.targets, targets)
                    .await?;
                self.ensure_thinking_controls_representable(targets).await?;
            } else if !auto_cleared_targets
                && targets
                    .iter()
                    .any(|target| !target.thinking_level_map.is_empty())
            {
                return Err(AdminErrorKind::Invalid.error(
                    "THINKING_MAP_NOT_SUPPORTED",
                    "thinking_level_map is only supported on inference routes",
                    serde_json::json!({ "purpose": effective_purpose }),
                ));
            }
            self.resolve_target_config_modes(&current.targets, targets)
                .await?;
        }
        self.update_record(current, input)
    }

    async fn ensure_targets_match(
        &self,
        purpose: RoutePurpose,
        existing: &[TargetConfig],
        proposed: &[CreateTarget],
        validate_all: bool,
    ) -> anyhow::Result<()> {
        use stravia_core::db::identity::TargetDestination;

        for target in proposed {
            let dest = target.resolve_destination()?;
            if !validate_all && existing.iter().any(|current| current.destination == dest) {
                continue;
            }
            match dest {
                TargetDestination::Model {
                    provider_id,
                    model_id,
                } => {
                    let provider_id = provider_id.as_str();
                    let model_id = normalize_model_id(model_id.as_str())?;
                    let record = self.target_model(provider_id, &model_id).await?;
                    let matches = record
                        .is_some_and(|record| record.metadata.supports_route_purpose(purpose));
                    if !matches
                        || (purpose == RoutePurpose::WebSearch
                            && !provider_supports_web_search(
                                self.gw,
                                &self.get_provider(provider_id).await?,
                            ))
                    {
                        return Err(AdminErrorKind::Invalid.error(
                            "ROUTE_PURPOSE_MISMATCH",
                            "Select a Target that supports this Route purpose",
                            serde_json::json!({
                                "provider_id": provider_id, "model_id": model_id,
                                "purpose": purpose, "action": "repair_target_purpose"
                            }),
                        ));
                    }
                }
                TargetDestination::WorkerEngine {
                    worker_id,
                    engine_id,
                    model_id,
                } => {
                    let worker_id_str = worker_id.as_str();
                    let engine_id_str = engine_id.as_str();
                    let model_id_str = model_id.as_str();
                    let matches = self
                        .gw
                        .storage
                        .workers()
                        .get_worker_model(worker_id_str, engine_id_str, model_id_str)
                        .await?
                        .is_some_and(|model| {
                            worker_model_route_purposes(engine_id_str, &model.capabilities)
                                .any(|candidate| candidate == purpose)
                        });
                    if !matches {
                        return Err(AdminErrorKind::Invalid.error(
                            "ROUTE_PURPOSE_MISMATCH",
                            "Select a Worker Model that supports this Route purpose",
                            serde_json::json!({
                                "worker_id": worker_id_str,
                                "worker_engine_id": engine_id_str,
                                "model_id": model_id_str,
                                "purpose": purpose,
                                "action": "repair_target_purpose"
                            }),
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    async fn ensure_new_targets_available(
        &self,
        existing: &[TargetConfig],
        proposed: &[CreateTarget],
    ) -> anyhow::Result<()> {
        use stravia_core::db::identity::TargetDestination;

        for target in proposed {
            match target.resolve_destination()? {
                TargetDestination::Model {
                    provider_id,
                    model_id,
                } => {
                    let provider_id = provider_id.as_str();
                    let provider_model_id = normalize_model_id(model_id.as_str())?;
                    if self
                        .has_target(existing, provider_id, &provider_model_id)
                        .await?
                    {
                        continue;
                    }
                    let Some(provider_model) =
                        self.target_model(provider_id, &provider_model_id).await?
                    else {
                        return Err(AdminErrorKind::NotFound.error(
                            "PROVIDER_MODEL_NOT_FOUND",
                            "Provider Model not found",
                            serde_json::json!({
                                "provider_id": provider_id,
                                "model_id": provider_model_id,
                            }),
                        ));
                    };
                    if !provider_model.effective_available() {
                        return Err(AdminErrorKind::Conflict.error(
                            "PROVIDER_MODEL_UNAVAILABLE",
                            "Provider Model is not available for a new Target",
                            serde_json::json!({
                                "provider_id": provider_id,
                                "model_id": provider_model_id,
                            }),
                        ));
                    }
                }
                TargetDestination::WorkerEngine {
                    worker_id,
                    engine_id,
                    model_id,
                } => {
                    let dest = TargetDestination::WorkerEngine {
                        worker_id: worker_id.clone(),
                        engine_id: engine_id.clone(),
                        model_id: model_id.clone(),
                    };
                    if existing.iter().any(|current| current.destination == dest) {
                        continue;
                    }
                    let Some(_worker) = self
                        .gw
                        .storage
                        .workers()
                        .get_worker(worker_id.as_str())
                        .await?
                    else {
                        return Err(AdminErrorKind::NotFound.error(
                            "WORKER_NOT_FOUND",
                            "Worker not found",
                            serde_json::json!({ "worker_id": worker_id.as_str() }),
                        ));
                    };
                    let Some(model) = self
                        .gw
                        .storage
                        .workers()
                        .get_worker_model(worker_id.as_str(), engine_id.as_str(), model_id.as_str())
                        .await?
                    else {
                        return Err(AdminErrorKind::NotFound.error(
                            "WORKER_MODEL_NOT_FOUND",
                            "Worker Model not found",
                            serde_json::json!({
                                "worker_id": worker_id.as_str(),
                                "worker_engine_id": engine_id.as_str(),
                                "model_id": model_id.as_str(),
                            }),
                        ));
                    };
                    if model.install_state != stravia_worker_contract::ModelInstallState::Ready
                        || model.selection_policy
                            == stravia_worker::WorkerModelSelectionPolicy::ForceDisabled
                    {
                        return Err(AdminErrorKind::Conflict.error(
                            "WORKER_MODEL_UNAVAILABLE",
                            "Worker Model is not available for a new Target",
                            serde_json::json!({
                                "worker_id": worker_id.as_str(),
                                "worker_engine_id": engine_id.as_str(),
                                "model_id": model_id.as_str(),
                            }),
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// 调用方持有 route_media_mutation，目标是尚未创建的全新连接，不能为它预读空库存。
    pub(crate) async fn prepare_provider_copy(
        mut self,
        source: &str,
        provider: &'a Provider,
        changes: &mut BindingChanges,
    ) -> anyhow::Result<Vec<PutRoute>> {
        let destination = &provider.id;
        let store = self.gw.storage.provider_models();
        let routes = self.gw.storage.routes().list().await?;
        let mut additions = BTreeMap::new();
        let mut resolved = BTreeMap::new();
        // 先收齐所有新增项，避免较早路由的短名按半份清单通过校验。
        for target in routes.iter().flat_map(|route| &route.targets) {
            let Some((provider, model)) = target.destination.as_provider() else {
                continue;
            };
            if provider.as_str() != source || resolved.contains_key(model.as_str()) {
                continue;
            }
            let mut record = store.find(source, model.as_str()).await?.ok_or_else(|| {
                AdminErrorKind::NotFound.error(
                    "PROVIDER_MODEL_NOT_FOUND",
                    "Provider Model not found",
                    serde_json::json!({"provider_id":source,"model_id":model.as_str()}),
                )
            })?;
            let id = record.model_id.clone();
            record.provider_id = destination.clone();
            additions.entry(id.clone()).or_insert(record);
            resolved.insert(model.as_str().to_owned(), id);
        }
        let index = ModelIndex::new(additions.into_values().collect());
        self.staged_models.insert(destination.clone(), index);
        self.staged_provider = Some(provider);
        let mut pending = Vec::new();
        for route in routes {
            let mut targets = Vec::new();
            for target in &route.targets {
                let Some((provider, model)) = target.destination.as_provider() else {
                    continue;
                };
                if provider.as_str() != source {
                    continue;
                }
                if targets.is_empty() {
                    targets = route_targets_for_update(&route);
                }
                let id = &resolved[model.as_str()];
                let mut duplicate = false;
                for existing in targets.iter().filter(|t| t.provider_id == *destination) {
                    if self.same_model(destination, &existing.model, id).await? {
                        duplicate = true;
                        break;
                    }
                }
                if duplicate {
                    continue;
                }
                let mut copy = CreateTarget::from_target_config(target);
                copy.provider_id = destination.to_owned();
                copy.model = id.clone();
                if route.purpose != Some(RoutePurpose::Inference) {
                    copy.thinking_level_map.clear();
                }
                targets.push(copy);
            }
            if targets.len() > route.targets.len() {
                let previous = route.targets.len();
                let mut prepared = self
                    .prepare_change(
                        route,
                        UpdateRoute {
                            targets: Some(targets),
                            ..Default::default()
                        },
                    )
                    .await?;
                prepared
                    .targets
                    .as_mut()
                    .context("missing copied targets")?
                    .drain(..previous);
                pending.push(prepared);
            }
        }
        let models = self
            .staged_models
            .remove(destination.as_str())
            .unwrap()
            .into_records()
            .into_iter()
            .map(|record| NewProviderModelRecord {
                provider_id: record.provider_id,
                model_id: record.model_id,
                source_kind: record.source_kind,
                metadata_source_provider_id: record.metadata_source_provider_id,
                presence: record.presence,
                selection_policy: record.selection_policy,
                snapshot_state: record.snapshot_state,
                source_metadata: record.source_metadata,
                metadata: record.metadata,
            })
            .collect();
        changes.models = models;
        changes.append_to = Some(destination.clone());
        Ok(pending)
    }

    /// 调用方须持有 route_media_mutation 直至删除完成，防止检查后新增平台引用。
    pub(super) async fn ensure_provider_removal_allowed(&self, id: &str) -> anyhow::Result<()> {
        let mut routes = self.gw.storage.routes().list().await?;
        routes.retain(|route| route.orphaned_by_provider_removal(id));
        self.ensure_routes_deletable(&routes).await
    }

    async fn ensure_routes_deletable(&self, routes: &[RouteConfig]) -> anyhow::Result<()> {
        if routes.is_empty() {
            return Ok(());
        }
        let blockers = self.collect_route_binding_blockers(routes, None).await?;
        if !blockers.is_empty() {
            return Err(ResourceInUseError::new(
                "Unbind this Route from active platform features before deleting it",
                blockers,
            )
            .into());
        }
        Ok(())
    }

    pub(crate) async fn delete(&self, route_id: &str) -> anyhow::Result<()> {
        let _guard = self.gw.route_media_mutation.lock().await;
        self.delete_locked(route_id).await
    }

    async fn delete_locked(&self, route_id: &str) -> anyhow::Result<()> {
        let route_id = normalize_name(route_id, "model ID sent by clients")?;
        if let Some(current) = self.gw.storage.routes().get(&route_id).await? {
            self.ensure_routes_deletable(std::slice::from_ref(&current))
                .await?;
        }
        self.delete_record(&route_id).await
    }

    pub(crate) async fn bind(&self, input: RouteBind) -> anyhow::Result<RouteConfig> {
        let _guard = self.gw.route_media_mutation.lock().await;
        match self.prepare_bind(input, &BTreeMap::new()).await? {
            // 批量绑定不返回路由；只有单笔的幂等返回需要在此补齐展示投影。
            PreparedBind::Unchanged(mut route) => {
                self.refresh_route_target_projections(std::slice::from_mut(&mut route))
                    .await?;
                Ok(route)
            }
            PreparedBind::Write(record) => self.save_record(record).await,
        }
    }

    async fn bind_batch(&self, inputs: Vec<BindRouteInput>) -> anyhow::Result<()> {
        const MAX_ITEMS: usize = 1024;
        if !(1..=MAX_ITEMS).contains(&inputs.len()) {
            return Err(AdminErrorKind::Invalid.error(
                "BATCH_BIND_INVALID_SIZE",
                "Select between 1 and 1024 bindings",
                serde_json::json!({"min": 1, "max": MAX_ITEMS}),
            ));
        }
        let _guard = self.gw.route_media_mutation.lock().await;
        let mut pending = BTreeMap::new();
        for (index, input) in inputs.into_iter().enumerate() {
            let plan = self
                .prepare_bind(input.into(), &pending)
                .await
                .map_err(|error| bind_item_error(index, error))?;
            if let PreparedBind::Write(record) = plan {
                // 草稿的临时主键不能写回；同一路由的后续绑定只累加目标。
                if let Some(previous) = pending.get_mut(record.model_id.as_str()) {
                    previous.targets = record.targets;
                } else {
                    pending.insert(record.model_id.as_str().to_owned(), record);
                }
            }
        }
        if pending.is_empty() {
            return Ok(());
        }
        self.gw
            .storage
            .routes()
            .put_batch(pending.into_values().collect(), BindingChanges::default())
            .await
            .map_err(route_space_error)?;
        self.publish_bindings().await
    }

    pub(crate) async fn publish_bindings(&self) -> anyhow::Result<()> {
        self.reload_cache()
            .await
            .context(OperationCommitted)
            .context(BatchBindRefreshFailed)
    }

    // 同一遍匹配决定落层与继承来源。Custom 也参与选层，但不能提供共享配置。
    async fn provider_bind_lane<'route>(
        &self,
        targets: &'route [TargetConfig],
        provider: &Provider,
        model: &str,
        priority: Option<i32>,
        inherit_shared: bool,
    ) -> anyhow::Result<(i32, Option<&'route TargetConfig>)> {
        let provider_type = thinking_map::target_group_provider_type(provider);
        let mut lane = priority;
        let mut shared_peer = None;
        for target in targets.iter().filter(|target| target.enabled) {
            let Some((peer_id, peer_model)) = target.destination.as_provider() else {
                continue;
            };
            let can_inherit = inherit_shared && target.config_mode == TargetConfigMode::Shared;
            if peer_model.as_str() != model {
                continue;
            }
            match lane {
                Some(p) if p == target.priority && can_inherit && shared_peer.is_none() => {}
                Some(p) if priority.is_some() || p >= target.priority => continue,
                _ => {}
            }
            let peer = self.get_provider(peer_id.as_str()).await?;
            if thinking_map::target_group_provider_type(&peer) == provider_type {
                lane = Some(target.priority);
                shared_peer = can_inherit.then_some(target);
                if priority.is_some() {
                    break;
                }
            }
        }
        let lane = lane.or_else(|| {
            targets
                .iter()
                .filter(|t| t.enabled)
                .map(|t| t.priority)
                .max()
        });
        Ok((lane.unwrap_or(DEFAULT_TARGET_PRIORITY), shared_peer))
    }

    async fn prepare_bind(
        &self,
        input: RouteBind,
        pending: &BTreeMap<String, PutRoute>,
    ) -> anyhow::Result<PreparedBind> {
        let one_click = matches!(&input, RouteBind::OneClick { .. });
        let (
            route_id,
            target,
            requested_purpose,
            priority,
            first_token_timeout_ms,
            target_retry_budget,
            target_cooldown_ms,
        ) = match input {
            RouteBind::OneClick { target, purpose } => {
                let route_id = match &target {
                    RouteBindTarget::Provider { model, .. }
                    | RouteBindTarget::Worker { model, .. } => model.clone(),
                };
                (route_id, target, purpose, None, None, None, None)
            }
            RouteBind::At {
                route_id,
                target,
                purpose,
                priority,
                first_token_timeout_ms,
                target_retry_budget,
                target_cooldown_ms,
            } => {
                let candidate = match &target {
                    RouteBindTarget::Provider { provider_id, model } => CreateTarget {
                        provider_id: provider_id.clone(),
                        worker_id: None,
                        worker_engine_id: None,
                        model: model.clone(),
                        enabled: true,
                        priority,
                        first_token_timeout_ms,
                        target_retry_budget,
                        target_cooldown_ms,
                        max_queue_wait_ms: None,
                        config_mode: None,
                        thinking_level_map: Vec::new(),
                    },
                    RouteBindTarget::Worker {
                        worker_id,
                        engine_id,
                        model,
                        max_queue_wait_ms,
                    } => CreateTarget {
                        provider_id: String::new(),
                        worker_id: Some(worker_id.clone()),
                        worker_engine_id: Some(engine_id.clone()),
                        model: model.clone(),
                        enabled: true,
                        priority,
                        first_token_timeout_ms,
                        target_retry_budget,
                        target_cooldown_ms,
                        max_queue_wait_ms: *max_queue_wait_ms,
                        config_mode: None,
                        thinking_level_map: Vec::new(),
                    },
                };
                ensure_route_targets_valid(std::slice::from_ref(&candidate))?;
                (
                    route_id,
                    target,
                    purpose,
                    priority,
                    first_token_timeout_ms,
                    target_retry_budget,
                    target_cooldown_ms,
                )
            }
        };
        // 指定路由或优先级不是执行配置覆盖。保留显式传入默认值与未传值的区别。
        let inherit_shared = first_token_timeout_ms.is_none()
            && target_retry_budget.is_none()
            && target_cooldown_ms.is_none();
        let first_token_timeout_ms =
            first_token_timeout_ms.unwrap_or(DEFAULT_FIRST_TOKEN_TIMEOUT_MS);
        let target_retry_budget = target_retry_budget.unwrap_or(DEFAULT_TARGET_RETRY_BUDGET);
        let target_cooldown_ms = target_cooldown_ms.unwrap_or(DEFAULT_TARGET_COOLDOWN_MS);
        let route_id = normalize_name(&route_id, "model ID sent by clients")?;
        let existing = match pending.get(&route_id) {
            Some(record) => Some(record.clone().into_draft()?),
            None => self.gw.storage.routes().get(&route_id).await?,
        };
        if existing.is_none() && !one_click && requested_purpose.is_none() {
            return Err(AdminErrorKind::NotFound.error(
                "ROUTE_NOT_FOUND",
                "Create the Route with an explicit purpose before binding a Target",
                serde_json::json!({"route_id": route_id, "action": "create_route"}),
            ));
        }
        match target {
            RouteBindTarget::Provider {
                provider_id,
                model: provider_model_id,
            } => {
                let provider_model_id = normalize_model_id(&provider_model_id)?;
                let provider = self.get_provider(&provider_id).await?;
                let provider_model = self
                    .gw
                    .storage
                    .provider_models()
                    .find(&provider_id, &provider_model_id)
                    .await?
                    .ok_or_else(|| {
                        AdminErrorKind::NotFound.error(
                            "PROVIDER_MODEL_NOT_FOUND",
                            "Provider Model not found",
                            serde_json::json!({
                                "provider_id": provider_id,
                                "model_id": provider_model_id,
                            }),
                        )
                    })?;
                let search_channel = provider_supports_web_search(self.gw, &provider);
                let eligible = || {
                    stravia_core::provider_models::eligible_route_purposes(
                        &provider_model.metadata,
                        search_channel,
                    )
                };
                let purpose = match existing.as_ref() {
                    Some(route) => {
                        let current_purpose = route
                            .purpose
                            .ok_or_else(|| route_unconfigured_error(&route_id))?;
                        if let Some(requested) = requested_purpose
                            && requested != current_purpose
                        {
                            return Err(AdminErrorKind::Invalid.error(
                                "ROUTE_PURPOSE_MISMATCH",
                                "Select a matching Route or manually reconfigure its purpose",
                                serde_json::json!({"route_id": route_id, "provider_id": provider_id,
                                    "model_id": provider_model_id, "purpose": current_purpose,
                                    "requested_purpose": requested,
                                    "action": "reconfigure_route"}),
                            ));
                        }
                        current_purpose
                    }
                    None => match requested_purpose {
                        Some(requested) => {
                            if !eligible().any(|candidate| candidate == requested) {
                                return Err(AdminErrorKind::Invalid.error(
                                    "ROUTE_PURPOSE_MISMATCH",
                                    "Select a matching Route or manually reconfigure its purpose",
                                    serde_json::json!({"route_id": route_id, "provider_id": provider_id,
                                        "model_id": provider_model_id, "purpose": requested,
                                        "action": "reconfigure_route"}),
                                ));
                            }
                            requested
                        }
                        None => eligible().next().ok_or_else(|| {
                            AdminErrorKind::Invalid.error(
                                "ROUTE_PURPOSE_UNREGISTERED",
                                "No supported Route purpose is registered for this Provider Model",
                                serde_json::json!({"provider_id": provider_id, "model_id": provider_model_id,
                                    "action": "register_route_purpose"}),
                            )
                        })?,
                    },
                };
                if existing.is_some() && !eligible().any(|candidate| candidate == purpose) {
                    return Err(AdminErrorKind::Invalid.error(
                        "ROUTE_PURPOSE_MISMATCH",
                        "Select a matching Route or manually reconfigure its purpose",
                        serde_json::json!({"route_id": route_id, "provider_id": provider_id,
                            "model_id": provider_model_id, "purpose": purpose,
                            "action": "reconfigure_route"}),
                    ));
                }
                if let Some(route) = existing.as_ref()
                    && self
                        .has_target(&route.targets, &provider_id, &provider_model_id)
                        .await?
                {
                    return Ok(PreparedBind::Unchanged(route.clone()));
                }
                if !provider_model.effective_available() {
                    return Err(AdminErrorKind::Conflict.error(
                        "PROVIDER_MODEL_UNAVAILABLE",
                        "Provider Model is not available for a new Target",
                        serde_json::json!({"provider_id": provider_id, "model_id": provider_model_id}),
                    ));
                }

                let Some(existing) = existing else {
                    return self
                        .prepare_create(CreateRoute {
                            model_id: route_id,
                            purpose,
                            display_name: provider_model.metadata.name,
                            balance: Some("traffic_equalization".into()),
                            default_thinking_level: None,
                            billing: None,
                            targets: vec![CreateTarget {
                                provider_id,
                                worker_id: None,
                                worker_engine_id: None,
                                model: provider_model_id,
                                enabled: true,
                                priority: Some(priority.unwrap_or(DEFAULT_TARGET_PRIORITY)),
                                first_token_timeout_ms: Some(first_token_timeout_ms),
                                target_retry_budget: Some(target_retry_budget),
                                target_cooldown_ms: Some(target_cooldown_ms),
                                max_queue_wait_ms: None,
                                config_mode: Some(TargetConfigMode::Shared),
                                thinking_level_map: Vec::new(),
                            }],
                        })
                        .await
                        .map(PreparedBind::Write);
                };
                let (priority, shared_peer) = self
                    .provider_bind_lane(
                        &existing.targets,
                        &provider,
                        &provider_model_id,
                        priority,
                        inherit_shared,
                    )
                    .await?;
                let mut targets = route_targets_for_update(&existing);
                let (bound_timeout_ms, bound_retry_budget, bound_cooldown_ms, bound_thinking_map) =
                    if let Some(peer) = shared_peer {
                        if purpose == RoutePurpose::Inference {
                            let compatible = thinking_map::ensure_thinking_map_representable(
                                &provider,
                                &provider_model_id,
                                &provider_model.metadata,
                                &peer.thinking_level_map,
                            )
                            .is_ok();
                            if compatible {
                                (
                                    peer.first_token_timeout_ms,
                                    peer.target_retry_budget,
                                    peer.target_cooldown_ms,
                                    peer.thinking_level_map.clone(),
                                )
                            } else {
                                (
                                    first_token_timeout_ms,
                                    target_retry_budget,
                                    target_cooldown_ms,
                                    Vec::new(),
                                )
                            }
                        } else {
                            (
                                peer.first_token_timeout_ms,
                                peer.target_retry_budget,
                                peer.target_cooldown_ms,
                                Vec::new(),
                            )
                        }
                    } else {
                        (
                            first_token_timeout_ms,
                            target_retry_budget,
                            target_cooldown_ms,
                            Vec::new(),
                        )
                    };
                targets.push(CreateTarget {
                    provider_id,
                    worker_id: None,
                    worker_engine_id: None,
                    model: provider_model_id,
                    enabled: true,
                    priority: Some(priority),
                    first_token_timeout_ms: Some(bound_timeout_ms),
                    target_retry_budget: Some(bound_retry_budget),
                    target_cooldown_ms: Some(bound_cooldown_ms),
                    max_queue_wait_ms: None,
                    config_mode: None,
                    thinking_level_map: bound_thinking_map,
                });
                self.prepare_change(
                    existing,
                    UpdateRoute {
                        targets: Some(targets),
                        ..UpdateRoute::default()
                    },
                )
                .await
                .map(PreparedBind::Write)
            }
            RouteBindTarget::Worker {
                worker_id,
                engine_id,
                model,
                max_queue_wait_ms,
            } => {
                let worker_id = worker_id.trim().to_owned();
                let engine_id = engine_id.trim().to_owned();
                let model = model.trim().to_owned();
                if worker_id.is_empty() {
                    anyhow::bail!("worker_id cannot be empty");
                }
                if engine_id.is_empty() {
                    anyhow::bail!("engine_id cannot be empty");
                }
                if model.is_empty() {
                    anyhow::bail!("backend model cannot be empty");
                }
                if let Some(wait_ms) = max_queue_wait_ms
                    && i64::try_from(wait_ms).is_err()
                {
                    anyhow::bail!("max_queue_wait_ms exceeds maximum supported range");
                }
                let Some(_worker) = self.gw.storage.workers().get_worker(&worker_id).await? else {
                    return Err(AdminErrorKind::NotFound.error(
                        "WORKER_NOT_FOUND",
                        "Worker not found",
                        serde_json::json!({ "worker_id": worker_id }),
                    ));
                };
                let Some(worker_model) = self
                    .gw
                    .storage
                    .workers()
                    .get_worker_model(&worker_id, &engine_id, &model)
                    .await?
                else {
                    return Err(AdminErrorKind::NotFound.error(
                        "WORKER_MODEL_NOT_FOUND",
                        "Worker Model not found",
                        serde_json::json!({
                            "worker_id": worker_id,
                            "worker_engine_id": engine_id,
                            "model_id": model,
                        }),
                    ));
                };
                let eligible =
                    || worker_model_route_purposes(&engine_id, &worker_model.capabilities);
                let purpose = match existing.as_ref() {
                    Some(route) => {
                        let current_purpose = route
                            .purpose
                            .ok_or_else(|| route_unconfigured_error(&route_id))?;
                        if let Some(requested) = requested_purpose
                            && requested != current_purpose
                        {
                            return Err(AdminErrorKind::Invalid.error(
                                "ROUTE_PURPOSE_MISMATCH",
                                "Select a matching Route or manually reconfigure its purpose",
                                serde_json::json!({
                                    "route_id": route_id,
                                    "worker_id": worker_id,
                                    "worker_engine_id": engine_id,
                                    "model_id": model,
                                    "purpose": current_purpose,
                                    "requested_purpose": requested,
                                    "action": "reconfigure_route",
                                }),
                            ));
                        }
                        current_purpose
                    }
                    None => match requested_purpose {
                        Some(requested) => {
                            if !eligible().any(|candidate| candidate == requested) {
                                return Err(AdminErrorKind::Invalid.error(
                                    "ROUTE_PURPOSE_MISMATCH",
                                    "Select a matching Route or manually reconfigure its purpose",
                                    serde_json::json!({
                                        "route_id": route_id,
                                        "worker_id": worker_id,
                                        "worker_engine_id": engine_id,
                                        "model_id": model,
                                        "purpose": requested,
                                        "action": "reconfigure_route",
                                    }),
                                ));
                            }
                            requested
                        }
                        None => eligible().next().ok_or_else(|| {
                            AdminErrorKind::Invalid.error(
                                "ROUTE_PURPOSE_UNREGISTERED",
                                "No supported Route purpose is registered for this Worker Model",
                                serde_json::json!({
                                    "worker_id": worker_id,
                                    "worker_engine_id": engine_id,
                                    "model_id": model,
                                    "action": "register_route_purpose",
                                }),
                            )
                        })?,
                    },
                };
                if existing.is_some() && !eligible().any(|candidate| candidate == purpose) {
                    return Err(AdminErrorKind::Invalid.error(
                        "ROUTE_PURPOSE_MISMATCH",
                        "Select a matching Route or manually reconfigure its purpose",
                        serde_json::json!({
                            "route_id": route_id,
                            "worker_id": worker_id,
                            "worker_engine_id": engine_id,
                            "model_id": model,
                            "purpose": purpose,
                            "action": "reconfigure_route",
                        }),
                    ));
                }
                let dest = stravia_core::db::identity::TargetDestination::worker(
                    worker_id.clone().into(),
                    engine_id.clone().into(),
                    model.clone().into(),
                );
                if let Some(route) = existing.as_ref()
                    && route.targets.iter().any(|t| t.destination == dest)
                {
                    // 幂等绑定读取的是未投影记录，不会经过写入校验；批内草稿则在提交时统一核验。
                    if purpose.is_text_retrieval()
                        && !pending.contains_key(&route_id)
                        && worker_text_model(&engine_id, &worker_model.capabilities)
                            .map(|(_, meta)| meta.space_id)
                            != self
                                .gw
                                .storage
                                .routes()
                                .text_space_id(route.id.as_str())
                                .await?
                    {
                        return Err(route_space_error(
                            stravia_core::storage::RouteSpaceMismatch.into(),
                        ));
                    }
                    return Ok(PreparedBind::Unchanged(route.clone()));
                }
                if worker_model.install_state != stravia_worker_contract::ModelInstallState::Ready
                    || worker_model.selection_policy
                        == stravia_worker::WorkerModelSelectionPolicy::ForceDisabled
                {
                    return Err(AdminErrorKind::Conflict.error(
                        "WORKER_MODEL_UNAVAILABLE",
                        "Worker Model is not available for a new Target",
                        serde_json::json!({
                            "worker_id": worker_id,
                            "worker_engine_id": engine_id,
                            "model_id": model,
                        }),
                    ));
                }

                let new_target = CreateTarget {
                    provider_id: String::new(),
                    worker_id: Some(worker_id),
                    worker_engine_id: Some(engine_id),
                    model,
                    enabled: true,
                    priority: Some(priority.unwrap_or(DEFAULT_TARGET_PRIORITY)),
                    first_token_timeout_ms: Some(first_token_timeout_ms),
                    target_retry_budget: Some(target_retry_budget),
                    target_cooldown_ms: Some(target_cooldown_ms),
                    max_queue_wait_ms,
                    config_mode: Some(TargetConfigMode::Shared),
                    thinking_level_map: Vec::new(),
                };
                let Some(existing) = existing else {
                    return self
                        .prepare_create(CreateRoute {
                            model_id: route_id,
                            purpose,
                            display_name: worker_model.display_name,
                            balance: Some("traffic_equalization".into()),
                            default_thinking_level: None,
                            billing: None,
                            targets: vec![new_target],
                        })
                        .await
                        .map(PreparedBind::Write);
                };
                let mut targets = route_targets_for_update(&existing);
                targets.push(new_target);
                self.prepare_change(
                    existing,
                    UpdateRoute {
                        targets: Some(targets),
                        ..UpdateRoute::default()
                    },
                )
                .await
                .map(PreparedBind::Write)
            }
        }
    }

    pub(crate) async fn unbind(&self, input: RouteUnbind) -> anyhow::Result<Option<RouteConfig>> {
        let _guard = self.gw.route_media_mutation.lock().await;
        let route_id = normalize_name(&input.route_id, "model ID sent by clients")?;
        let route = self
            .gw
            .storage
            .routes()
            .get(&route_id)
            .await?
            .ok_or_else(|| {
                anyhow::Error::new(
                    crate::AdminErrorKind::NotFound.plain(format!("Route not found: {route_id}")),
                )
            })?;
        let allow_thinking_map = route.purpose == Some(RoutePurpose::Inference);
        let to_create_target = |target: &TargetConfig| {
            let mut created = CreateTarget::from_target_config(target);
            if !allow_thinking_map {
                created.thinking_level_map.clear();
            }
            created
        };
        let targets = match input.target {
            RouteUnbindTarget::Provider { provider_id, model } => {
                let provider_id = provider_id.trim();
                let provider_model_id = normalize_model_id(&model)?;
                let mut retained = Vec::new();
                for target in &route.targets {
                    if let Some((id, model)) = target.destination.as_provider()
                        && id.as_str() == provider_id
                        && self
                            .same_model(provider_id, model.as_str(), &provider_model_id)
                            .await?
                    {
                        continue;
                    }
                    retained.push(to_create_target(target));
                }
                retained
            }
            RouteUnbindTarget::Worker {
                worker_id,
                engine_id,
                model,
            } => {
                let dest = stravia_core::db::identity::TargetDestination::worker(
                    worker_id.trim().into(),
                    engine_id.trim().into(),
                    model.trim().into(),
                );
                route
                    .targets
                    .iter()
                    .filter(|target| target.destination != dest)
                    .map(to_create_target)
                    .collect::<Vec<_>>()
            }
        };
        if targets.len() == route.targets.len() {
            return Ok(Some(route));
        }
        if targets.is_empty() {
            self.delete_locked(&route.model_id).await?;
            return Ok(None);
        }
        self.change_locked(
            &route.model_id,
            UpdateRoute {
                targets: Some(targets),
                ..UpdateRoute::default()
            },
        )
        .await
        .map(Some)
    }
}

fn bind_item_error(index: usize, error: anyhow::Error) -> anyhow::Error {
    if is_storage_error(&error) {
        return error;
    }
    let mut error = error;
    if let Some(domain) = error.downcast_mut::<AdminError>() {
        domain.at_item(index);
        return error;
    }
    AdminErrorKind::Invalid.error(
        "ROUTE_BIND_FAILED",
        &error.to_string(),
        serde_json::json!({"item_index": index}),
    )
}

impl From<BindRouteInput> for RouteBind {
    fn from(input: BindRouteInput) -> Self {
        match input {
            BindRouteInput::Provider {
                route_id,
                purpose,
                provider_id,
                model,
                priority,
                first_token_timeout_ms,
                target_retry_budget,
                target_cooldown_ms,
            } => {
                let target = RouteBindTarget::Provider { provider_id, model };
                match route_id {
                    Some(route_id) => RouteBind::At {
                        route_id,
                        target,
                        purpose,
                        priority,
                        first_token_timeout_ms,
                        target_retry_budget,
                        target_cooldown_ms,
                    },
                    None => RouteBind::OneClick { target, purpose },
                }
            }
            BindRouteInput::Worker {
                route_id,
                purpose,
                worker_id,
                engine_id,
                model,
                priority,
                first_token_timeout_ms,
                target_retry_budget,
                target_cooldown_ms,
                max_queue_wait_ms,
            } => {
                let target = RouteBindTarget::Worker {
                    worker_id,
                    engine_id,
                    model,
                    max_queue_wait_ms,
                };
                match route_id {
                    Some(route_id) => RouteBind::At {
                        route_id,
                        target,
                        purpose,
                        priority,
                        first_token_timeout_ms,
                        target_retry_budget,
                        target_cooldown_ms,
                    },
                    None => RouteBind::OneClick { target, purpose },
                }
            }
        }
    }
}

impl AdminService {
    /// 绑定或创建路由，重复绑定返回原路由。Provider 绑定到已有路由时，省略 priority 默认加入
    /// 同类型且上游模型 ID 完全匹配的最高启用层，无匹配则加入路由的最高启用层。
    /// 无论层级是指定还是自动选择，不覆盖执行参数时均继承同组兼容的共享配置。
    /// 用途、目标可用性或配置校验失败时不提交更改。
    pub async fn bind_route(&self, input: BindRouteInput) -> anyhow::Result<RouteConfig> {
        RouteModule::new(&self.gw).bind(input.into()).await
    }

    /// 按输入顺序准备 1–1024 个绑定，整批提交后刷新一次路由。校验错误的 params.item_index
    /// 为从零开始的输入位置；提交前失败不写入，提交后刷新失败单独返回 BATCH_BIND_REFRESH_FAILED。
    pub async fn bind_routes(&self, inputs: Vec<BindRouteInput>) -> anyhow::Result<()> {
        RouteModule::new(&self.gw).bind_batch(inputs).await
    }

    pub async fn unbind_route(
        &self,
        input: UnbindRouteInput,
    ) -> anyhow::Result<Option<RouteConfig>> {
        let unbind = match input {
            UnbindRouteInput::Provider {
                route_id,
                provider_id,
                model,
            } => RouteUnbind {
                route_id,
                target: RouteUnbindTarget::Provider { provider_id, model },
            },
            UnbindRouteInput::Worker {
                route_id,
                worker_id,
                engine_id,
                model,
            } => RouteUnbind {
                route_id,
                target: RouteUnbindTarget::Worker {
                    worker_id,
                    engine_id,
                    model,
                },
            },
        };
        RouteModule::new(&self.gw).unbind(unbind).await
    }

    pub async fn reset_target_thinking_mapping(
        &self,
        route_id: &str,
        target_id: &str,
        level: ThinkingLevel,
    ) -> anyhow::Result<RouteConfig> {
        RouteModule::new(&self.gw)
            .reset_thinking_mapping(route_id, target_id, level)
            .await
    }

    pub async fn regenerate_target_thinking_map(
        &self,
        route_id: &str,
        target_id: &str,
    ) -> anyhow::Result<RouteConfig> {
        RouteModule::new(&self.gw)
            .regenerate_thinking_map(route_id, target_id)
            .await
    }

    pub async fn reset_target_group_thinking_mapping(
        &self,
        route_id: &str,
        input: TargetGroupThinkingResetInput,
    ) -> anyhow::Result<RouteConfig> {
        RouteModule::new(&self.gw)
            .reset_group_thinking_mapping(route_id, input)
            .await
    }

    pub async fn regenerate_target_group_thinking_map(
        &self,
        route_id: &str,
        input: TargetGroupThinkingRegenerateInput,
    ) -> anyhow::Result<RouteConfig> {
        RouteModule::new(&self.gw)
            .regenerate_group_thinking_map(route_id, input)
            .await
    }
}

fn route_unconfigured_error(route_id: &str) -> anyhow::Error {
    AdminErrorKind::Invalid.error(
        "ROUTE_PURPOSE_UNCONFIGURED",
        "Explicitly select an output modality and repair all Targets before using this Route",
        serde_json::json!({"route_id": route_id, "action": "reconfigure_route"}),
    )
}

fn route_targets_for_update(route: &RouteConfig) -> Vec<CreateTarget> {
    let allow_thinking_map = route.purpose == Some(RoutePurpose::Inference);
    route
        .targets
        .iter()
        .map(|target| {
            let mut created = CreateTarget::from_target_config(target);
            if !allow_thinking_map {
                created.thinking_level_map.clear();
            }
            created
        })
        .collect()
}

#[cfg(test)]
mod tests;
