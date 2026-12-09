use super::*;
use crate::db::models::RoutePurpose;
use crate::error::{ResourceBlocker, ResourceInUseError};
use crate::provider_models::{
    NewProviderModelRecord, ProviderModelMutation, ProviderModelPresence,
    ProviderModelSelectionPolicy, ProviderModelSourceKind, model_id_match_key, normalize_model_id,
};
use crate::thinking::ThinkingMappingSource;
use crate::thinking::generate_thinking_level_map;
use stravia_runtime_contract::thinking::ThinkingLevel;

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
        priority: i32,
        first_token_timeout_ms: i64,
        target_retry_budget: i32,
        target_cooldown_ms: i64,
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

pub(crate) struct RouteModule<'a> {
    gw: &'a Gateway,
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
        Self { gw }
    }

    /// Route module 唯一的 Provider 读投影入口；与 ProviderConnection::get
    /// 共享「provider not found」错误契约。
    async fn get_provider(&self, provider_id: &str) -> anyhow::Result<Provider> {
        self.gw
            .storage
            .providers()
            .get(provider_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("provider not found: {provider_id}"))
    }

    pub(crate) async fn discover_provider_model_ids(
        &self,
        provider_id: &str,
    ) -> Result<Vec<String>, RouteModelDiscoveryError> {
        let discovered =
            model_discovery::discover_provider_models(self.gw, provider_id, None).await?;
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
        self.create_locked(input).await
    }

    async fn collect_route_binding_blockers(
        &self,
        route: &RouteConfig,
        next_purpose: Option<RoutePurpose>,
    ) -> anyhow::Result<Vec<ResourceBlocker>> {
        let mut blockers = Vec::new();
        let route_id = route.model_id.as_str();

        // 1. Media Generation (Image & Speech)
        let media_gen = crate::media_generation::config::load(self.gw).await?;
        if media_gen.image.route_id.as_deref() == Some(route_id)
            && next_purpose != Some(RoutePurpose::ImageGeneration)
        {
            blockers.push(ResourceBlocker::new(
                "media_generation",
                "image",
                "Media Generation (Image)",
                Some("image".to_owned()),
            ));
        }
        if media_gen.speech.route_id.as_deref() == Some(route_id)
            && next_purpose != Some(RoutePurpose::AudioSpeech)
        {
            blockers.push(ResourceBlocker::new(
                "media_generation",
                "speech",
                "Media Generation (Speech)",
                Some("speech".to_owned()),
            ));
        }

        // 2. Media Understanding (Image + Audio / Audio STT Bridge)
        let image_def_id = stravia_runtime_contract::agent::AgentDefinitionId::new(
            stravia_media::MediaKind::Image.definition_id(),
        );
        if let Ok(record) = self.gw.agent_definitions.get_current(&image_def_id).await
            && record
                .config
                .model_id
                .as_deref()
                .is_some_and(|bound| bound == route.id.as_str() || bound == route_id)
            && next_purpose != Some(RoutePurpose::Inference)
        {
            blockers.push(ResourceBlocker::new(
                "media_understanding",
                "image",
                "Media Understanding (Image)",
                Some("image".to_owned()),
            ));
        }
        blockers.extend(
            self.find_media_understanding_route_blockers(route, next_purpose)
                .await?,
        );

        // 3. Web Search (External Route)
        let search_route_id = self
            .gw
            .admin()
            .get_web_search_config()
            .await?
            .backend
            .and_then(|stravia_web_search::WebSearchBackendDraft::External { route_id }| route_id);
        if search_route_id.as_deref() == Some(route_id)
            && next_purpose != Some(RoutePurpose::WebSearch)
        {
            blockers.push(ResourceBlocker::new(
                "web_search",
                "external",
                "Web Search",
                Some("external".to_owned()),
            ));
        }

        Ok(blockers)
    }

    async fn create_locked(&self, mut input: CreateRoute) -> anyhow::Result<RouteConfig> {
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
            return Err(coded_error(
                "THINKING_MAP_NOT_SUPPORTED",
                "thinking_level_map is only supported on inference routes",
                serde_json::json!({ "purpose": input.purpose }),
            ));
        }
        self.resolve_target_config_modes(&[], &mut input.targets)
            .await?;
        self.create_record(input).await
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
        mut input: UpdateRoute,
    ) -> anyhow::Result<RouteConfig> {
        let current = self.get(route_id).await?;
        if let Some(purpose) = input.purpose {
            let blockers = self
                .collect_route_binding_blockers(&current, Some(purpose))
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
                return Err(route_unconfigured_error(route_id));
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
                return Err(coded_error(
                    "THINKING_MAP_NOT_SUPPORTED",
                    "thinking_level_map is only supported on inference routes",
                    serde_json::json!({ "purpose": effective_purpose }),
                ));
            }
            self.resolve_target_config_modes(&current.targets, targets)
                .await?;
        }
        self.change_record(route_id, input).await
    }

    async fn ensure_targets_match(
        &self,
        purpose: RoutePurpose,
        existing: &[TargetConfig],
        proposed: &[CreateTarget],
        validate_all: bool,
    ) -> anyhow::Result<()> {
        use crate::db::identity::TargetDestination;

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
                    let record = self
                        .gw
                        .storage
                        .provider_models()
                        .find(provider_id, &model_id)
                        .await?;
                    let matches = record
                        .is_some_and(|record| record.metadata.supports_route_purpose(purpose));
                    if !matches
                        || (purpose == RoutePurpose::WebSearch
                            && !provider_supports_web_search(
                                self.gw,
                                &self.get_provider(provider_id).await?,
                            ))
                    {
                        return Err(coded_error(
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
                    let expected_purpose = match purpose {
                        RoutePurpose::AudioSpeech => {
                            stravia_worker_contract::ModelPurposeKind::AudioSpeech
                        }
                        RoutePurpose::AudioTranscription => {
                            stravia_worker_contract::ModelPurposeKind::AudioTranscription
                        }
                        _ => {
                            return Err(coded_error(
                                "ROUTE_PURPOSE_MISMATCH",
                                "Worker engine targets are only supported on audio routes",
                                serde_json::json!({
                                    "worker_id": worker_id_str,
                                    "worker_engine_id": engine_id_str,
                                    "model_id": model_id_str,
                                    "purpose": purpose,
                                    "action": "repair_target_purpose"
                                }),
                            ));
                        }
                    };
                    let matches = self
                        .gw
                        .storage
                        .workers()
                        .get_worker_model(worker_id_str, engine_id_str, model_id_str)
                        .await?
                        .is_some_and(|model| {
                            model
                                .capabilities
                                .supported_purposes
                                .contains(&expected_purpose)
                        });
                    if !matches {
                        return Err(coded_error(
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
        use crate::db::identity::TargetDestination;

        for target in proposed {
            match target.resolve_destination()? {
                TargetDestination::Model {
                    provider_id,
                    model_id,
                } => {
                    let provider_id = provider_id.as_str();
                    let provider_model_id = normalize_model_id(model_id.as_str())?;
                    if existing.iter().any(|current| {
                        current
                            .provider_id()
                            .is_some_and(|p| p.as_str() == provider_id)
                            && current
                                .model()
                                .is_some_and(|m| same_target_model(m.as_str(), &provider_model_id))
                    }) {
                        continue;
                    }
                    let Some(provider_model) = self
                        .gw
                        .storage
                        .provider_models()
                        .find(provider_id, &provider_model_id)
                        .await?
                    else {
                        return Err(coded_error(
                            "PROVIDER_MODEL_NOT_FOUND",
                            "Provider Model not found",
                            serde_json::json!({
                                "provider_id": provider_id,
                                "model_id": provider_model_id,
                            }),
                        ));
                    };
                    if !provider_model.effective_available() {
                        return Err(coded_error(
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
                        return Err(coded_error(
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
                        return Err(coded_error(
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
                            == crate::worker::WorkerModelSelectionPolicy::ForceDisabled
                    {
                        return Err(coded_error(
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

    pub(crate) async fn copy_provider_targets(
        &self,
        original_provider_id: &str,
        copied_provider_id: &str,
    ) -> anyhow::Result<()> {
        let routes = self.list().await?;
        for route in routes {
            if !route.targets.iter().any(|target| {
                target
                    .provider_id()
                    .is_some_and(|id| id.as_str() == original_provider_id)
            }) {
                continue;
            }
            let copied_targets = route
                .targets
                .iter()
                .filter(|target| {
                    target
                        .provider_id()
                        .is_some_and(|id| id.as_str() == original_provider_id)
                })
                .cloned()
                .collect::<Vec<_>>();

            for target in &copied_targets {
                if let Some(model) = target.model() {
                    self.copy_provider_model(
                        original_provider_id,
                        copied_provider_id,
                        model.as_str(),
                    )
                    .await?;
                }
            }

            let allow_thinking_map = route.purpose == Some(RoutePurpose::Inference);
            let mut targets = route_targets_for_update(&route);
            targets.extend(copied_targets.into_iter().map(|target| {
                let (_, model) = target
                    .destination
                    .into_parts()
                    .expect("filtered to provider targets");
                CreateTarget {
                    provider_id: copied_provider_id.to_string(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: model.into(),
                    enabled: target.enabled,
                    priority: Some(target.priority),
                    first_token_timeout_ms: Some(target.first_token_timeout_ms),
                    target_retry_budget: Some(target.target_retry_budget),
                    target_cooldown_ms: Some(target.target_cooldown_ms),
                    max_queue_wait_ms: target.max_queue_wait_ms,
                    config_mode: Some(target.config_mode),
                    thinking_level_map: if allow_thinking_map {
                        target.thinking_level_map
                    } else {
                        Vec::new()
                    },
                }
            }));

            self.change(
                &route.model_id,
                UpdateRoute {
                    targets: Some(targets),
                    ..UpdateRoute::default()
                },
            )
            .await?;
        }
        Ok(())
    }

    async fn copy_provider_model(
        &self,
        original_provider_id: &str,
        copied_provider_id: &str,
        provider_model_id: &str,
    ) -> anyhow::Result<()> {
        let store = self.gw.storage.provider_models();
        if store
            .get(copied_provider_id, provider_model_id)
            .await?
            .is_some()
        {
            return Ok(());
        }

        let input = match store.get(original_provider_id, provider_model_id).await? {
            Some(original) => NewProviderModelRecord {
                provider_id: copied_provider_id.to_string(),
                model_id: original.model_id,
                source_kind: original.source_kind,
                metadata_source_provider_id: original.metadata_source_provider_id,
                presence: original.presence,
                selection_policy: original.selection_policy,
                snapshot_state: original.snapshot_state,
                source_metadata: original.source_metadata,
                metadata: original.metadata,
            },
            None => NewProviderModelRecord {
                provider_id: copied_provider_id.to_string(),
                model_id: provider_model_id.to_string(),
                source_kind: ProviderModelSourceKind::Manual,
                metadata_source_provider_id: None,
                presence: ProviderModelPresence::Present,
                selection_policy: ProviderModelSelectionPolicy::Auto,
                snapshot_state: crate::provider_models::SnapshotState::Local,
                source_metadata: None,
                metadata: serde_json::from_value(serde_json::json!({
                    "id": provider_model_id,
                    "name": provider_model_id,
                }))?,
            },
        };

        match store.create(input, None).await? {
            ProviderModelMutation::Applied(_) | ProviderModelMutation::Conflict => Ok(()),
            ProviderModelMutation::NotFound => {
                anyhow::bail!("copied Provider Model unexpectedly disappeared")
            }
        }
    }

    async fn find_media_understanding_route_blockers(
        &self,
        route: &RouteConfig,
        new_purpose: Option<RoutePurpose>,
    ) -> anyhow::Result<Vec<crate::error::ResourceBlocker>> {
        let mut blockers = Vec::new();
        let matches_route =
            |bound: &str| bound == route.id.as_str() || bound == route.model_id.as_str();

        let audio_cfg = crate::media::stt_bridge::load_audio_config(&self.gw.storage)
            .await
            .unwrap_or_default();
        if let Some(stt_id) = audio_cfg.stt_route_id.as_deref()
            && matches_route(stt_id)
            && new_purpose != Some(RoutePurpose::AudioTranscription)
        {
            blockers.push(crate::error::ResourceBlocker::new(
                "media_understanding_audio_stt",
                stravia_media::AUDIO_DEFINITION_ID,
                "Audio Understanding (STT Bridge)",
                Some(format!(
                    "Bound as audio_transcription route ({})",
                    route.model_id
                )),
            ));
        }

        if let Ok(audio_def) = self
            .gw
            .agent_definitions
            .get_current(&stravia_runtime_contract::agent::AgentDefinitionId::new(
                stravia_media::AUDIO_DEFINITION_ID,
            ))
            .await
            && (audio_def.config.enabled
                || audio_cfg.mode == stravia_media::AudioUnderstandingMode::SttBridge)
            && audio_def
                .config
                .model_id
                .as_deref()
                .is_some_and(matches_route)
            && new_purpose != Some(RoutePurpose::Inference)
        {
            blockers.push(crate::error::ResourceBlocker::new(
                "media_understanding_audio",
                stravia_media::AUDIO_DEFINITION_ID,
                "Audio Understanding",
                Some(format!("Bound as inference route ({})", route.model_id)),
            ));
        }

        Ok(blockers)
    }

    pub(crate) async fn delete(&self, route_id: &str) -> anyhow::Result<()> {
        let _guard = self.gw.route_media_mutation.lock().await;
        self.delete_locked(route_id).await
    }

    async fn delete_locked(&self, route_id: &str) -> anyhow::Result<()> {
        let route_id = normalize_name(route_id, "model ID sent by clients")?;
        if let Ok(current) = self.get(&route_id).await {
            let blockers = self.collect_route_binding_blockers(&current, None).await?;
            if !blockers.is_empty() {
                return Err(ResourceInUseError::new(
                    "Unbind this Route from active platform features before deleting it",
                    blockers,
                )
                .into());
            }
        }
        self.delete_record(&route_id).await
    }

    pub(crate) async fn bind(&self, input: RouteBind) -> anyhow::Result<RouteConfig> {
        let _guard = self.gw.route_media_mutation.lock().await;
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
                (
                    route_id,
                    target,
                    purpose,
                    DEFAULT_TARGET_PRIORITY,
                    DEFAULT_FIRST_TOKEN_TIMEOUT_MS,
                    DEFAULT_TARGET_RETRY_BUDGET,
                    DEFAULT_TARGET_COOLDOWN_MS,
                )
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
                        priority: Some(priority),
                        first_token_timeout_ms: Some(first_token_timeout_ms),
                        target_retry_budget: Some(target_retry_budget),
                        target_cooldown_ms: Some(target_cooldown_ms),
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
                        priority: Some(priority),
                        first_token_timeout_ms: Some(first_token_timeout_ms),
                        target_retry_budget: Some(target_retry_budget),
                        target_cooldown_ms: Some(target_cooldown_ms),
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
        let route_id = normalize_name(&route_id, "model ID sent by clients")?;
        let mut existing = self.gw.storage.routes().get(&route_id).await?;
        if existing.is_none() && !one_click && requested_purpose.is_none() {
            return Err(coded_error(
                "ROUTE_NOT_FOUND",
                "Create the Route with an explicit purpose before binding a Target",
                serde_json::json!({"route_id": route_id, "action": "create_route"}),
            ));
        }
        if let Some(route) = existing.as_mut() {
            self.refresh_route_target_projections(std::slice::from_mut(route))
                .await?;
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
                        coded_error(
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
                    crate::provider_models::eligible_route_purposes(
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
                            return Err(coded_error(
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
                                return Err(coded_error(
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
                            coded_error(
                                "ROUTE_PURPOSE_UNREGISTERED",
                                "No supported Route purpose is registered for this Provider Model",
                                serde_json::json!({"provider_id": provider_id, "model_id": provider_model_id,
                                    "action": "register_route_purpose"}),
                            )
                        })?,
                    },
                };
                if existing.is_some() && !eligible().any(|candidate| candidate == purpose) {
                    return Err(coded_error(
                        "ROUTE_PURPOSE_MISMATCH",
                        "Select a matching Route or manually reconfigure its purpose",
                        serde_json::json!({"route_id": route_id, "provider_id": provider_id,
                            "model_id": provider_model_id, "purpose": purpose,
                            "action": "reconfigure_route"}),
                    ));
                }
                if let Some(route) = existing.as_ref()
                    && route.targets.iter().any(|target| {
                        target
                            .provider_id()
                            .is_some_and(|id| id.as_str() == provider_id)
                            && target
                                .model()
                                .is_some_and(|m| same_target_model(m.as_str(), &provider_model_id))
                    })
                {
                    return Ok(route.clone());
                }
                if !provider_model.effective_available() {
                    return Err(coded_error(
                        "PROVIDER_MODEL_UNAVAILABLE",
                        "Provider Model is not available for a new Target",
                        serde_json::json!({"provider_id": provider_id, "model_id": provider_model_id}),
                    ));
                }

                let Some(existing) = existing else {
                    return self
                        .create_locked(CreateRoute {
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
                                priority: Some(priority),
                                first_token_timeout_ms: Some(first_token_timeout_ms),
                                target_retry_budget: Some(target_retry_budget),
                                target_cooldown_ms: Some(target_cooldown_ms),
                                max_queue_wait_ms: None,
                                config_mode: Some(TargetConfigMode::Shared),
                                thinking_level_map: Vec::new(),
                            }],
                        })
                        .await;
                };
                let provider_type = thinking_map::target_group_provider_type(&provider);
                let mut shared_peer = None;
                if one_click {
                    for target in &existing.targets {
                        let Some((peer_provider_id, peer_model)) = target.destination.as_provider()
                        else {
                            continue;
                        };
                        if !target.enabled
                            || target.priority != priority
                            || peer_model.as_str() != provider_model_id
                            || target.config_mode != TargetConfigMode::Shared
                        {
                            continue;
                        }
                        let peer_provider = self.get_provider(peer_provider_id.as_str()).await?;
                        if thinking_map::target_group_provider_type(&peer_provider) == provider_type
                        {
                            shared_peer = Some(target);
                            break;
                        }
                    }
                }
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
                self.change_locked(
                    &existing.model_id,
                    UpdateRoute {
                        targets: Some(targets),
                        ..UpdateRoute::default()
                    },
                )
                .await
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
                    return Err(coded_error(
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
                    return Err(coded_error(
                        "WORKER_MODEL_NOT_FOUND",
                        "Worker Model not found",
                        serde_json::json!({
                            "worker_id": worker_id,
                            "worker_engine_id": engine_id,
                            "model_id": model,
                        }),
                    ));
                };
                let eligible: Vec<RoutePurpose> = worker_model
                    .capabilities
                    .supported_purposes
                    .iter()
                    .filter_map(|p| match p {
                        stravia_worker_contract::ModelPurposeKind::AudioSpeech => {
                            Some(RoutePurpose::AudioSpeech)
                        }
                        stravia_worker_contract::ModelPurposeKind::AudioTranscription => {
                            Some(RoutePurpose::AudioTranscription)
                        }
                        _ => None,
                    })
                    .collect();
                let purpose = match existing.as_ref() {
                    Some(route) => {
                        let current_purpose = route
                            .purpose
                            .ok_or_else(|| route_unconfigured_error(&route_id))?;
                        if let Some(requested) = requested_purpose
                            && requested != current_purpose
                        {
                            return Err(coded_error(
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
                            if !eligible.contains(&requested) {
                                return Err(coded_error(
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
                        None => eligible.first().copied().ok_or_else(|| {
                            coded_error(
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
                if existing.is_some() && !eligible.contains(&purpose) {
                    return Err(coded_error(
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
                let dest = crate::db::identity::TargetDestination::worker(
                    worker_id.clone().into(),
                    engine_id.clone().into(),
                    model.clone().into(),
                );
                if let Some(route) = existing.as_ref()
                    && route
                        .targets
                        .iter()
                        .any(|target| target.destination == dest)
                {
                    return Ok(route.clone());
                }
                if worker_model.install_state != stravia_worker_contract::ModelInstallState::Ready
                    || worker_model.selection_policy
                        == crate::worker::WorkerModelSelectionPolicy::ForceDisabled
                {
                    return Err(coded_error(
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
                    priority: Some(priority),
                    first_token_timeout_ms: Some(first_token_timeout_ms),
                    target_retry_budget: Some(target_retry_budget),
                    target_cooldown_ms: Some(target_cooldown_ms),
                    max_queue_wait_ms,
                    config_mode: Some(TargetConfigMode::Shared),
                    thinking_level_map: Vec::new(),
                };
                let Some(existing) = existing else {
                    return self
                        .create_locked(CreateRoute {
                            model_id: route_id,
                            purpose,
                            display_name: worker_model.display_name,
                            balance: Some("traffic_equalization".into()),
                            default_thinking_level: None,
                            billing: None,
                            targets: vec![new_target],
                        })
                        .await;
                };
                let mut targets = route_targets_for_update(&existing);
                targets.push(new_target);
                self.change_locked(
                    &existing.model_id,
                    UpdateRoute {
                        targets: Some(targets),
                        ..UpdateRoute::default()
                    },
                )
                .await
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
            .ok_or_else(|| anyhow::anyhow!("Route not found: {route_id}"))?;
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
                route
                    .targets
                    .iter()
                    .filter(|target| {
                        !target
                            .provider_id()
                            .is_some_and(|id| id.as_str() == provider_id)
                            || !target
                                .model()
                                .is_some_and(|m| same_target_model(m.as_str(), &provider_model_id))
                    })
                    .map(to_create_target)
                    .collect::<Vec<_>>()
            }
            RouteUnbindTarget::Worker {
                worker_id,
                engine_id,
                model,
            } => {
                let dest = crate::db::identity::TargetDestination::worker(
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

impl AdminService {
    pub async fn bind_route(&self, input: BindRouteInput) -> anyhow::Result<RouteConfig> {
        let bind = match input {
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
                        priority: priority.unwrap_or(DEFAULT_TARGET_PRIORITY),
                        first_token_timeout_ms: first_token_timeout_ms
                            .unwrap_or(DEFAULT_FIRST_TOKEN_TIMEOUT_MS),
                        target_retry_budget: target_retry_budget
                            .unwrap_or(DEFAULT_TARGET_RETRY_BUDGET),
                        target_cooldown_ms: target_cooldown_ms
                            .unwrap_or(DEFAULT_TARGET_COOLDOWN_MS),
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
                        priority: priority.unwrap_or(DEFAULT_TARGET_PRIORITY),
                        first_token_timeout_ms: first_token_timeout_ms
                            .unwrap_or(DEFAULT_FIRST_TOKEN_TIMEOUT_MS),
                        target_retry_budget: target_retry_budget
                            .unwrap_or(DEFAULT_TARGET_RETRY_BUDGET),
                        target_cooldown_ms: target_cooldown_ms
                            .unwrap_or(DEFAULT_TARGET_COOLDOWN_MS),
                    },
                    None => RouteBind::OneClick { target, purpose },
                }
            }
        };
        RouteModule::new(&self.gw).bind(bind).await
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

fn same_target_model(left: &str, right: &str) -> bool {
    model_id_match_key(left) == model_id_match_key(right)
}

fn route_unconfigured_error(route_id: &str) -> anyhow::Error {
    coded_error(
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
