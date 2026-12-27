use super::*;
use crate::GatewayAdminExt;
use std::collections::BTreeMap;
use stravia_core::provider_models::ModelModalities;
use stravia_core::proxy::security::VisibleModels;
use stravia_core::router::TargetRuntimeState;
use stravia_worker::WorkerRuntimeView;

/// 每次投影单独创建；仅复用压缩探针的身份，不保留凭据、授权或模型资格。
#[derive(Default)]
struct CompactionIdentities {
    providers: BTreeMap<String, Option<String>>,
    vendors: BTreeMap<String, Option<String>>,
}

impl CompactionIdentities {
    async fn key(
        &mut self,
        provider_id: &str,
        model: &str,
        revision: i64,
        load_provider: impl AsyncFnOnce() -> anyhow::Result<Option<(i64, String)>>,
        sync_vendor: impl AsyncFnOnce(&str) -> Option<String>,
    ) -> anyhow::Result<Option<String>> {
        use std::collections::btree_map::Entry;
        let prefix = match self.providers.entry(provider_id.to_owned()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let prefix = if let Some((version, vendor)) = load_provider().await? {
                    let identity = match self.vendors.entry(vendor.clone()) {
                        Entry::Occupied(entry) => entry.into_mut(),
                        Entry::Vacant(entry) => entry.insert(sync_vendor(&vendor).await),
                    };
                    identity
                        .as_ref()
                        .map(|id| format!("{provider_id}:{version}:{vendor}:{id}"))
                } else {
                    None
                };
                entry.insert(prefix)
            }
        };
        Ok(prefix
            .as_ref()
            .map(|prefix| format!("{prefix}:{model}:{revision}")))
    }
}

#[cfg(test)]
#[tokio::test]
async fn compaction_identity_loads_once_per_provider_and_vendor_per_projection()
-> anyhow::Result<()> {
    use std::cell::Cell;
    let reads = Cell::new(0);
    let syncs = Cell::new(0);
    for version in [1, 2] {
        let mut identities = CompactionIdentities::default();
        for (provider, model, revision) in [
            ("a", "chat", 1),
            ("a", "code", 1),
            ("a", "chat", 2),
            ("b", "chat", 1),
        ] {
            let key = identities
                .key(
                    provider,
                    model,
                    revision,
                    async || {
                        reads.set(reads.get() + 1);
                        Ok(Some((version, "shared".to_owned())))
                    },
                    async |vendor| {
                        assert_eq!(vendor, "shared");
                        syncs.set(syncs.get() + 1);
                        Some("component:7".to_owned())
                    },
                )
                .await?;
            assert_eq!(
                key,
                Some(format!(
                    "{provider}:{version}:shared:component:7:{model}:{revision}"
                ))
            );
        }
        assert_eq!((reads.get(), syncs.get()), (version * 2, version));
    }
    Ok(())
}

/// 一个 Target 所选 Provider Model 快照中、管理面读取 Route 时需要投影的字段。
struct TargetModelProjection {
    name: Option<String>,
    context_window: Option<u64>,
    max_output_tokens: Option<u32>,
    modalities: Option<ModelModalities>,
    route_purposes: [Option<RoutePurpose>; RoutePurpose::ALL.len()],
    text_space_id: Option<String>,
    supports_remote_compaction: bool,
}

/// Runtime cooldown/probe projection for one persisted Target of a Route.
/// Read-only view of `RoutePolicyState` (and live Worker runtime state for
/// Worker targets); never stored and never part of the configured Route/Target DTOs.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "backend_kind", rename_all = "snake_case")]
pub enum RouteTargetStatus {
    Provider {
        target_id: String,
        provider_id: String,
        model: String,
        state: TargetRuntimeState,
        /// Owning Provider is administratively disabled (`is_enabled = false`) and
        /// cannot receive routed traffic regardless of circuit state.
        provider_disabled: bool,
        /// ADR-0073：Provider 凭据失效时置位。失效压过冷却态呈现——凭据死了
        /// 冷却无意义；与 `state` 熔断状态机正交，不新增枚举值。
        credential_invalid: bool,
        /// Provider allowance guard or this exact upstream model is suspended.
        allowance_suspended: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        model_routing_hold: Option<stravia_core::gateway::ModelRoutingHoldInfo>,
        cooldown_remaining_ms: Option<u64>,
    },
    Worker {
        target_id: String,
        worker_id: String,
        engine_id: String,
        model: String,
        state: TargetRuntimeState,
        worker_online: bool,
        model_ready: bool,
        active_queue_depth: u32,
        cooldown_remaining_ms: Option<u64>,
    },
}

impl RouteTargetStatus {
    pub fn target_id(&self) -> &str {
        match self {
            Self::Provider { target_id, .. } | Self::Worker { target_id, .. } => target_id,
        }
    }
}

impl AdminService {
    /// Project-scoped callable models, sorted by client name. Unknown projects and storage
    /// failures are errors; disabled or unallocated projects have no callable models.
    pub async fn project_models(&self, id: &str) -> anyhow::Result<Vec<ProjectModel>> {
        let project = self.get_project(id).await?;
        if !project.is_enabled {
            return Ok(Vec::new());
        }
        let scope = if project.allow_all_models {
            VisibleModels::All
        } else {
            VisibleModels::Restricted(project.model_ids.into_iter().collect())
        };
        let mut routes = self
            .gw
            .model_cache
            .load()
            .models()
            .iter()
            .filter(|route| {
                scope.allows(route.id.as_str())
                    && route.is_enabled
                    && !matches!(route.purpose, None | Some(RoutePurpose::WebSearch))
                    && !route.model_id.trim().is_empty()
            })
            .cloned()
            .collect::<Vec<_>>();
        if routes.is_empty() {
            return Ok(Vec::new());
        }
        routes.sort_by(|a, b| {
            a.effective_display_name()
                .cmp(b.effective_display_name())
                .then_with(|| a.model_id.cmp(&b.model_id))
        });
        let projections = RouteModule::new(&self.gw)
            .project_route_targets(&mut routes, true, None)
            .await?;
        Ok(routes
            .into_iter()
            .filter_map(|route| {
                let purpose = route.purpose?;
                let modalities = common_modalities(&route, &projections);
                Some(ProjectModel {
                    id: route.id,
                    model_id: route.model_id,
                    display_name: route.display_name,
                    purpose,
                    is_enabled: route.is_enabled,
                    billing: route.billing,
                    modalities,
                    context_window: route.context_window,
                    max_output_tokens: route.max_output_tokens,
                    supports_image_input: route.supports_image_input,
                    supports_remote_compaction: route.supports_remote_compaction,
                    default_thinking_level: route.default_thinking_level,
                    supported_thinking_levels: route.supported_thinking_levels,
                })
            })
            .collect())
    }

    pub async fn list_models(&self) -> anyhow::Result<Vec<RouteConfig>> {
        RouteModule::new(&self.gw).list().await
    }

    pub async fn get_model(&self, route_id: &str) -> anyhow::Result<RouteConfig> {
        RouteModule::new(&self.gw).get(route_id).await
    }

    pub async fn get_model_target_statuses(
        &self,
        route_id: &str,
    ) -> anyhow::Result<Vec<RouteTargetStatus>> {
        RouteModule::new(&self.gw).target_statuses(route_id).await
    }

    pub async fn create_model(&self, input: CreateRoute) -> anyhow::Result<RouteConfig> {
        RouteModule::new(&self.gw).create(input).await
    }

    pub async fn update_model(
        &self,
        route_id: &str,
        input: UpdateRoute,
    ) -> anyhow::Result<RouteConfig> {
        RouteModule::new(&self.gw).change(route_id, input).await
    }

    pub async fn delete_model(&self, route_id: &str) -> anyhow::Result<()> {
        RouteModule::new(&self.gw).delete(route_id).await
    }
}

impl RouteModule<'_> {
    pub(crate) async fn list(&self) -> anyhow::Result<Vec<RouteConfig>> {
        let mut routes = self.gw.storage.routes().list().await?;
        self.refresh_route_target_projections(&mut routes).await?;
        Ok(routes)
    }

    pub(crate) async fn get(&self, route_id: &str) -> anyhow::Result<RouteConfig> {
        let route_id = normalize_name(route_id, "model ID sent by clients")?;
        let mut route = self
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
        self.refresh_route_target_projections(std::slice::from_mut(&mut route))
            .await?;
        Ok(route)
    }

    async fn text_space_id(&self, route: &RouteConfig) -> anyhow::Result<Option<String>> {
        if route.purpose.is_some_and(RoutePurpose::is_text_retrieval) {
            self.gw
                .storage
                .routes()
                .text_space_id(route.id.as_str())
                .await
        } else {
            Ok(None)
        }
    }

    pub(crate) async fn target_statuses(
        &self,
        route_id: &str,
    ) -> anyhow::Result<Vec<RouteTargetStatus>> {
        let route_id = normalize_name(route_id, "model ID sent by clients")?;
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
        let credential_invalid = self
            .gw
            .storage
            .providers()
            .credential_invalid_provider_ids()
            .await?;
        let allowance_suspended = self
            .gw
            .storage
            .providers()
            .allowance_suspended_provider_ids()
            .await?;
        let model_allowance_suspensions = self
            .gw
            .storage
            .providers()
            .model_allowance_suspensions()
            .await?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let mut provider_disabled_cache: BTreeMap<String, bool> = BTreeMap::new();
        let mut worker_runtime_cache: BTreeMap<
            String,
            Option<stravia_worker::WorkerRuntimeSnapshot>,
        > = BTreeMap::new();
        let mut worker_models_cache: BTreeMap<String, Vec<stravia_worker::WorkerModelRecord>> =
            BTreeMap::new();

        let space_id = self.text_space_id(&route).await?;
        let routing_holds = self.gw.model_routing_holds();
        let mut statuses = Vec::with_capacity(route.targets.len());
        for target in route.targets {
            let key = stravia_core::router::persisted_target_key(&target);
            let status = self.gw.route_policy_state.target_status(&key);
            match target.destination {
                stravia_core::db::identity::TargetDestination::Model {
                    provider_id,
                    model_id,
                } => {
                    let is_provider_disabled =
                        match provider_disabled_cache.get(provider_id.as_str()) {
                            Some(&disabled) => disabled,
                            None => {
                                let disabled = self
                                    .gw
                                    .storage
                                    .providers()
                                    .get(provider_id.as_str())
                                    .await?
                                    .is_some_and(|provider| !provider.is_enabled);
                                provider_disabled_cache
                                    .insert(provider_id.as_str().to_owned(), disabled);
                                disabled
                            }
                        };
                    let is_cred_invalid = credential_invalid.contains(provider_id.as_str());
                    let is_allowance_suspended =
                        if allowance_suspended.contains(provider_id.as_str()) {
                            true
                        } else if model_allowance_suspensions.contains_key(provider_id.as_str()) {
                            self.gw
                                .storage
                                .provider_models()
                                .find(provider_id.as_str(), model_id.as_str())
                                .await?
                                .is_some_and(|model| {
                                    stravia_core::router::selector::model_allowance_is_suspended(
                                        &model_allowance_suspensions,
                                        provider_id.as_str(),
                                        &model.model_id,
                                        now_ms,
                                    )
                                })
                        } else {
                            false
                        };
                    let model_routing_hold = if routing_holds.is_empty() {
                        None
                    } else {
                        self.gw
                            .storage
                            .provider_models()
                            .find(provider_id.as_str(), model_id.as_str())
                            .await?
                            .filter(|m| m.effective_available())
                            .and_then(|m| routing_holds.get(&(m.provider_id, m.model_id)).cloned())
                    };
                    statuses.push(RouteTargetStatus::Provider {
                        model_routing_hold,
                        target_id: target.id.into(),
                        provider_id: provider_id.into(),
                        model: model_id.into(),
                        state: status.state,
                        provider_disabled: is_provider_disabled,
                        credential_invalid: is_cred_invalid,
                        allowance_suspended: is_allowance_suspended,
                        cooldown_remaining_ms: status.cooldown_remaining_ms,
                    });
                }
                stravia_core::db::identity::TargetDestination::WorkerEngine {
                    worker_id,
                    engine_id,
                    model_id,
                } => {
                    let w_id = worker_id.as_str();
                    let e_id = engine_id.as_str();
                    let m_id = model_id.as_str();
                    if !worker_runtime_cache.contains_key(w_id) {
                        let runtime = self.gw.worker_control_plane.worker_runtime_state(w_id);
                        worker_runtime_cache.insert(w_id.to_owned(), runtime);
                    }
                    if !worker_models_cache.contains_key(w_id) {
                        let models = self
                            .gw
                            .storage
                            .workers()
                            .list_worker_models(Some(w_id), None)
                            .await?;
                        worker_models_cache.insert(w_id.to_owned(), models);
                    }
                    let runtime = worker_runtime_cache.get(w_id).and_then(Option::as_ref);
                    let worker_online =
                        runtime.is_some_and(|snapshot| snapshot.connection_state.is_online());
                    let active_queue_depth = runtime
                        .and_then(|snapshot| snapshot.telemetry.as_ref())
                        .map(|telemetry| telemetry.queued_tasks)
                        .unwrap_or(0);
                    let model_ready = worker_models_cache
                        .get(w_id)
                        .and_then(|models| {
                            models
                                .iter()
                                .find(|m| m.engine_id == e_id && m.model_id == m_id)
                        })
                        .is_some_and(|model| {
                            stravia_core::router::worker_model_ready(
                                route.purpose,
                                space_id.as_deref(),
                                model,
                                runtime,
                            )
                        });
                    statuses.push(RouteTargetStatus::Worker {
                        target_id: target.id.into(),
                        worker_id: worker_id.into(),
                        engine_id: engine_id.into(),
                        model: model_id.into(),
                        state: status.state,
                        worker_online,
                        model_ready,
                        active_queue_depth,
                        cooldown_remaining_ms: status.cooldown_remaining_ms,
                    });
                }
            }
        }
        Ok(statuses)
    }

    pub(super) fn create_record(&self, input: CreateRoute) -> anyhow::Result<PutRoute> {
        let route_id = normalize_name(&input.model_id, "model ID sent by clients")?;
        let display_name = normalize_display_name(input.display_name.as_deref());
        let selection_strategy = normalize_model_balance(input.balance.as_deref())?;
        ensure_route_targets_valid(&input.targets)?;
        if let Some(billing) = input.billing.as_ref() {
            billing.validate(self.gw.custom_currency_snapshot().as_deref())?;
        }
        Ok(PutRoute {
            id: None,
            model_id: route_id.into(),
            purpose: Some(input.purpose),
            display_name,
            selection_strategy,
            is_enabled: true,
            targets: Some(input.targets),
            default_thinking_level: input.default_thinking_level,
            billing: Some(input.billing),
        })
    }

    pub(super) async fn change_record(
        &self,
        route_id: &str,
        input: UpdateRoute,
    ) -> anyhow::Result<RouteConfig> {
        let current = self.get(route_id).await?;
        let record = self.update_record(current, input)?;
        self.save_record(record).await
    }

    pub(super) fn update_record(
        &self,
        current: RouteConfig,
        input: UpdateRoute,
    ) -> anyhow::Result<PutRoute> {
        let next_route_id = normalize_name(
            input.model_id.as_deref().unwrap_or(&current.model_id),
            "model ID sent by clients",
        )?;
        let display_name = match input.display_name.as_ref() {
            Some(value) => normalize_display_name(value.as_deref()),
            None => current.display_name.clone(),
        };
        let selection_strategy =
            normalize_model_balance(input.balance.as_deref().or(Some(&current.balance)))?;
        let default_thinking_level = match input.default_thinking_level {
            Some(level) => level,
            None => current
                .default_thinking_level
                .as_deref()
                .and_then(|value| ThinkingLevel::from_wire(value).ok()),
        };
        if let Some(targets) = input.targets.as_deref() {
            ensure_route_targets_valid(targets)?;
        }
        if let Some(Some(billing)) = input.billing.as_ref() {
            billing.validate(self.gw.custom_currency_snapshot().as_deref())?;
        }
        Ok(PutRoute {
            id: Some(current.id),
            model_id: next_route_id.into(),
            purpose: input.purpose.or(current.purpose),
            display_name,
            selection_strategy,
            is_enabled: input.is_enabled.unwrap_or(current.is_enabled),
            targets: input.targets,
            default_thinking_level,
            billing: input.billing,
        })
    }

    pub(super) async fn save_record(&self, record: PutRoute) -> anyhow::Result<RouteConfig> {
        let id = record.model_id.clone();
        let route = self
            .gw
            .storage
            .routes()
            .put(record)
            .await
            .map_err(|error| route_write_error(error, &id))?;
        self.after_write().await?;
        self.get(&route.model_id).await.context(OperationCommitted)
    }

    pub(super) async fn delete_record(&self, route_id: &str) -> anyhow::Result<()> {
        let route_id = normalize_name(route_id, "model ID sent by clients")?;
        self.gw.storage.routes().delete(&route_id).await?;
        self.after_write().await
    }

    pub(super) async fn after_write(&self) -> anyhow::Result<()> {
        self.reload_cache().await.context(OperationCommitted)?;
        stravia_core::storage::bump_config_epoch(self.gw.storage.settings())
            .await
            .context(OperationCommitted)?;
        Ok(())
    }

    pub(crate) async fn reload_cache(&self) -> anyhow::Result<()> {
        // Provider 删除会级联移除价格；路由重载失败也不能保留旧定价。
        self.gw.route_policy_state.clear_pricing();
        let _write = self.gw.lock_model_cache_write().await;
        let fresh = stravia_core::router::RouteCache::load(self.gw.storage.routes()).await?;
        self.gw.store_model_cache(fresh);
        // Publish the new route snapshot and its admission version under the same
        // write guard while readers continue lock-free.
        self.gw.rpm_admission.targets_changed();
        Ok(())
    }

    pub(super) async fn refresh_route_target_projections(
        &self,
        routes: &mut [RouteConfig],
    ) -> anyhow::Result<()> {
        #[cfg(test)]
        super::tests::PROJECTION_COUNT
            .try_with(|count| count.set(count.get() + routes.len()))
            .ok();
        self.project_route_targets(routes, true, None)
            .await
            .map(drop)
    }

    /// 图片与上下文能力始终投影；仅支持原生压缩的客户端需要额外准备 Vendor 协议探针。
    pub(crate) async fn project_client_capabilities(
        &self,
        routes: &mut [RouteConfig],
        probe_remote_compaction: bool,
    ) -> anyhow::Result<()> {
        self.project_route_targets(routes, probe_remote_compaction, None)
            .await
            .map(drop)
    }

    pub(crate) async fn project_public_catalog(
        &self,
        routes: &mut [RouteConfig],
    ) -> anyhow::Result<stravia_core::admin_seam::RouteModelSpecs> {
        // 公开目录不加载整家 Provider 的清单或价格。禁用目标仍参与压缩资格判定，
        // 但缺失或损坏的单行规格只会使对应能力不可用。
        // 同一目标可能被多种用途引用，先处理推理路由，避免为其他用途单独探测压缩。
        routes.sort_by_key(|route| route.purpose != Some(RoutePurpose::Inference));
        let specs = stravia_core::admin_seam::route_model_specs(self.gw, routes).await?;
        self.project_route_targets(routes, true, Some(&specs))
            .await?;
        Ok(specs)
    }

    async fn project_route_targets(
        &self,
        routes: &mut [RouteConfig],
        probe_remote_compaction: bool,
        catalog: Option<&stravia_core::admin_seam::RouteModelSpecs>,
    ) -> anyhow::Result<BTreeMap<String, TargetModelProjection>> {
        let mut projections = BTreeMap::<String, TargetModelProjection>::new();
        let search_route_id = if probe_remote_compaction && catalog.is_none() {
            self.gw
                .admin()
                .get_web_search_config()
                .await?
                .backend
                .and_then(
                    |stravia_web_search::WebSearchBackendDraft::External { route_id }| route_id,
                )
        } else {
            None
        };
        let mut identities = CompactionIdentities::default();
        let mut search_channels = BTreeMap::<String, bool>::new();
        let context = stravia_core::plugin::VendorCallContext::new(
            self.gw.lifecycle.cancellation.clone(),
            stravia_runtime_contract::Deadline::fixed(
                std::time::Instant::now() + std::time::Duration::from_secs(30),
            ),
        );

        // 压缩开关覆盖全部配置的 Target，防止重新启用 Target 后客户端配置误报支持；
        // 图片输入和上下文窗口仍按已启用 Target 汇总。
        let mut worker_models_cache: BTreeMap<String, Vec<stravia_worker::WorkerModelRecord>> =
            BTreeMap::new();
        for route in &mut *routes {
            route.web_search_bound = search_route_id.as_deref() == Some(route.model_id.as_str());
            let frozen_space = if catalog.is_none() {
                self.text_space_id(route).await?
            } else {
                None
            };
            for target in &mut route.targets {
                target.purpose_mismatch = true;
                target.route_purposes.clear();
                match &target.destination {
                    stravia_core::db::identity::TargetDestination::Model {
                        provider_id,
                        model_id,
                    } => {
                        let provider_id = provider_id.as_str();
                        let model = model_id.as_str();
                        let key = format!("provider\u{0}{provider_id}\u{0}{model}");
                        if !projections.contains_key(&key) {
                            let record = match catalog {
                                Some(specs) => specs
                                    .get(&(provider_id.to_owned(), model.trim().to_owned()))
                                    .cloned(),
                                None => {
                                    self.gw
                                        .storage
                                        .provider_models()
                                        .find(provider_id, model)
                                        .await?
                                }
                            };
                            let Some(record) = record else {
                                continue;
                            };
                            let context_window = record.metadata.registered_context();
                            let search_channel = if catalog.is_none()
                                && probe_remote_compaction
                                && record
                                    .metadata
                                    .supports_route_purpose(RoutePurpose::WebSearch)
                            {
                                match search_channels.get(provider_id) {
                                    Some(&supported) => supported,
                                    None => {
                                        let supported = self
                                            .gw
                                            .storage
                                            .providers()
                                            .get(provider_id)
                                            .await?
                                            .is_some_and(|provider| {
                                                provider_supports_web_search(self.gw, &provider)
                                            });
                                        search_channels.insert(provider_id.to_owned(), supported);
                                        supported
                                    }
                                }
                            } else {
                                false
                            };
                            let supports_remote_compaction = probe_remote_compaction
                                && (catalog.is_none()
                                    || route.purpose == Some(RoutePurpose::Inference))
                                && self
                                    .target_supports_remote_compaction(
                                        provider_id,
                                        model,
                                        &record,
                                        &context,
                                        &mut identities,
                                    )
                                    .await?;
                            let route_purposes = {
                                let mut purposes =
                                    stravia_core::provider_models::eligible_route_purposes(
                                        &record.metadata,
                                        search_channel,
                                    );
                                std::array::from_fn(|_| purposes.next())
                            };
                            projections.insert(
                                key.clone(),
                                TargetModelProjection {
                                    name: normalize_display_name(record.metadata.name.as_deref()),
                                    context_window,
                                    max_output_tokens: record.metadata.effective_output(),
                                    route_purposes,
                                    modalities: record.metadata.modalities,
                                    text_space_id: None,
                                    supports_remote_compaction,
                                },
                            );
                        }
                        if let Some(projection) = projections.get(&key) {
                            target.model_name.clone_from(&projection.name);
                            target
                                .route_purposes
                                .extend(projection.route_purposes.into_iter().flatten());
                        }
                        target.purpose_mismatch = route
                            .purpose
                            .is_none_or(|purpose| !target.route_purposes.contains(&purpose));
                    }
                    stravia_core::db::identity::TargetDestination::WorkerEngine {
                        worker_id,
                        engine_id,
                        model_id,
                    } => {
                        let w_id = worker_id.as_str();
                        let e_id = engine_id.as_str();
                        let m_id = model_id.as_str();
                        let key = format!("worker\u{0}{w_id}\u{0}{e_id}\u{0}{m_id}");
                        if !projections.contains_key(&key) {
                            let selected;
                            let record = if catalog.is_some() {
                                // Worker 仅为启用的检索目标贡献上下文，不读取同一节点的其他模型。
                                if !target.enabled
                                    || !route.purpose.is_some_and(|p| p.is_text_retrieval())
                                {
                                    continue;
                                }
                                selected = match self
                                    .gw
                                    .storage
                                    .workers()
                                    .get_worker_model(w_id, e_id, m_id)
                                    .await
                                {
                                    Ok(Some(record)) => record,
                                    Ok(None) => continue,
                                    Err(error)
                                        if error
                                            .chain()
                                            .any(|cause| cause.is::<serde_json::Error>()) =>
                                    {
                                        tracing::warn!(
                                            worker_id = w_id,
                                            engine_id = e_id,
                                            model_id = m_id,
                                            "Ignoring invalid Worker catalog metadata"
                                        );
                                        continue;
                                    }
                                    Err(error) => return Err(error),
                                };
                                &selected
                            } else {
                                if !worker_models_cache.contains_key(w_id) {
                                    let models = self
                                        .gw
                                        .storage
                                        .workers()
                                        .list_worker_models(Some(w_id), None)
                                        .await?;
                                    worker_models_cache.insert(w_id.to_owned(), models);
                                }
                                let Some(record) = worker_models_cache[w_id]
                                    .iter()
                                    .find(|m| m.engine_id == e_id && m.model_id == m_id)
                                else {
                                    continue;
                                };
                                record
                            };
                            let mut route_purposes = [None; RoutePurpose::ALL.len()];
                            let mut idx = 0;
                            for rp in worker_model_route_purposes(e_id, &record.capabilities) {
                                if !route_purposes[..idx].contains(&Some(rp))
                                    && idx < route_purposes.len()
                                {
                                    route_purposes[idx] = Some(rp);
                                    idx += 1;
                                }
                            }
                            let text =
                                worker_text_model(e_id, &record.capabilities).map(|(_, meta)| meta);
                            projections.insert(
                                key.clone(),
                                TargetModelProjection {
                                    name: normalize_display_name(record.display_name.as_deref()),
                                    max_output_tokens: None,
                                    context_window: text
                                        .as_ref()
                                        .map(|meta| u64::from(meta.max_input_tokens)),
                                    text_space_id: text.map(|meta| meta.space_id),
                                    modalities: None,
                                    route_purposes,
                                    supports_remote_compaction: false,
                                },
                            );
                        }
                        if let Some(projection) = projections.get(&key) {
                            target.model_name.clone_from(&projection.name);
                            target
                                .route_purposes
                                .extend(projection.route_purposes.into_iter().flatten());
                            target.purpose_mismatch = route.purpose.is_none_or(|purpose| {
                                !target.route_purposes.contains(&purpose)
                                    || (purpose.is_text_retrieval()
                                        && projection.text_space_id != frozen_space)
                            });
                        }
                    }
                }
            }
        }

        for route in routes {
            route.context_window =
                common_target_limit(&route.targets, &projections, |capabilities| {
                    capabilities.context_window
                });
            let raw_max_output = route
                .targets
                .iter()
                .filter(|target| target.enabled)
                .filter_map(|target| target_capabilities(target, &projections)?.max_output_tokens)
                .max();
            route.max_output_tokens =
                stravia_runtime_contract::protocol::ir::clamp_max_output_tokens(
                    raw_max_output,
                    route.context_window,
                );
            route.supports_image_input =
                all_targets_support_image_input(&route.targets, &projections);
            route.supports_remote_compaction = !route.targets.is_empty()
                && route.targets.iter().all(|target| {
                    target_capabilities(target, &projections)
                        .is_some_and(|projection| projection.supports_remote_compaction)
                });
        }
        Ok(projections)
    }

    async fn target_supports_remote_compaction(
        &self,
        provider_id: &str,
        model: &str,
        record: &stravia_core::provider_models::ProviderModelRecord,
        context: &stravia_core::plugin::VendorCallContext,
        identities: &mut CompactionIdentities,
    ) -> anyhow::Result<bool> {
        use stravia_runtime_contract::protocol::ids::{OPEN_RESPONSES_2026_04_24, Protocol};
        use stravia_vendor_sdk::{Capability, Operation};

        if !record.effective_available() {
            return Ok(false);
        }
        let cache_key = identities.key(provider_id, model, record.revision,
            async || {
                let provider = self.gw.storage.providers().get(provider_id).await?;
                Ok(provider.filter(|p| p.is_enabled).and_then(|p| {
                    let vendor = p.vendor.as_deref()?.trim();
                    (!vendor.is_empty()).then(|| (p.revision, vendor.to_owned()))
                }))
            },
            async |vendor_id| {
                let synchronized = tokio::select! {
                    biased;
                    _ = context.cancellation.cancelled() => return None,
                    () = context.deadline.wait() => return None,
                    result = self.gw.vendor_plugins.synchronize_vendor(self.gw, vendor_id) => result,
                };
                if let Err(error) = synchronized {
                    tracing::warn!(%error, "vendor plugin synchronization failed during capability projection");
                    return None;
                }
                let (plugin, _, data_epoch) = self.gw.vendor_plugins.acquire(vendor_id).ok()?;
                Some(format!("{}:{data_epoch}", plugin.component.identity()))
            }).await?;
        let Some(key) = cache_key else {
            return Ok(false);
        };
        if let Some(cached) = self
            .gw
            .runtime_cache
            .get::<bool>("route.remote_compaction", &key)
            .await
        {
            return Ok(*cached);
        }
        // 复用实际执行的组件准入与纯协议选择，不探测上游，也不凭保存的协议猜能力。
        let selected = async {
            // 执行准备包含其他操作的异步分支，不能把整棵 future 布局嵌入管理读路径。
            let mut prepared = Box::pin(self.gw.prepare_vendor_protocol_probe(
                provider_id,
                Some(model),
                Operation::Compact,
                context,
            ))
            .await?;
            let channel = prepared
                .descriptor()
                .channels
                .iter()
                .find(|channel| channel.id == prepared.provider().channel)
                .ok_or_else(|| anyhow::anyhow!("Provider channel is unavailable"))?;
            stravia_core::model_turn::validate_target_capability(
                channel,
                model,
                Some(record),
                Capability::Compact,
            )?;
            let mut request =
                stravia_runtime_contract::protocol::ir::AiRequest::new(model, Vec::new());
            request.meta.source_protocol = Some(OPEN_RESPONSES_2026_04_24);
            stravia_protocol_codec::codec::compaction::prepare_responses_compaction_request(
                &mut request,
            );
            self.gw
                .select_vendor_protocol(&mut prepared, &request, context)
                .await?;
            Ok::<_, anyhow::Error>(
                stravia_protocol_codec::registry::ProtocolRegistry::global()
                    .resolve_alias(prepared.protocol())
                    .is_some_and(|endpoint| endpoint.protocol == Protocol::OpenResponses),
            )
        }
        .await;
        match selected {
            Ok(supported) => {
                self.gw
                    .runtime_cache
                    .put(
                        "route.remote_compaction",
                        &key,
                        std::sync::Arc::new(supported),
                        128,
                        std::time::Duration::from_secs(300),
                    )
                    .await;
                Ok(supported)
            }
            Err(error) => {
                tracing::debug!(provider_id, model, %error, "Remote compaction capability is unavailable");
                Ok(false)
            }
        }
    }
}

fn normalize_display_name(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn target_capabilities<'a>(
    target: &TargetConfig,
    projections: &'a BTreeMap<String, TargetModelProjection>,
) -> Option<&'a TargetModelProjection> {
    match &target.destination {
        stravia_core::db::identity::TargetDestination::Model {
            provider_id,
            model_id,
        } => projections.get(&format!(
            "provider\u{0}{}\u{0}{}",
            provider_id.as_str(),
            model_id.as_str()
        )),
        stravia_core::db::identity::TargetDestination::WorkerEngine {
            worker_id,
            engine_id,
            model_id,
        } => projections.get(&format!(
            "worker\u{0}{}\u{0}{}\u{0}{}",
            worker_id.as_str(),
            engine_id.as_str(),
            model_id.as_str()
        )),
    }
}

// A client cannot choose the target: advertise only modalities shared by enabled targets.
fn common_modalities(
    route: &RouteConfig,
    projections: &BTreeMap<String, TargetModelProjection>,
) -> Option<ModelModalities> {
    let mut enabled = route
        .targets
        .iter()
        .filter(|target| target.enabled)
        .map(|target| {
            target_capabilities(target, projections)?
                .modalities
                .as_ref()
        });
    let mut shared = enabled.next()??.clone();
    for modalities in enabled {
        let modalities = modalities?;
        shared
            .input
            .retain(|value| modalities.input.contains(value));
        shared
            .output
            .retain(|value| modalities.output.contains(value));
    }
    Some(shared)
}

fn common_target_limit(
    targets: &[TargetConfig],
    projections: &BTreeMap<String, TargetModelProjection>,
    select: impl Fn(&TargetModelProjection) -> Option<u64>,
) -> Option<u64> {
    let mut limits = targets
        .iter()
        .filter(|target| target.enabled)
        .map(|target| {
            target_capabilities(target, projections)
                .and_then(&select)
                .filter(|limit| *limit > 0)
        });
    let first = limits.next()??;
    limits.try_fold(first, |common, limit| Some(common.min(limit?)))
}

fn all_targets_support_image_input(
    targets: &[TargetConfig],
    projections: &BTreeMap<String, TargetModelProjection>,
) -> bool {
    targets.iter().any(|target| target.enabled)
        && targets
            .iter()
            .filter(|target| target.enabled)
            .all(|target| {
                target_capabilities(target, projections)
                    .and_then(|capabilities| capabilities.modalities.as_ref())
                    .is_some_and(|modalities| modalities.input.iter().any(|value| value == "image"))
            })
}
