//! Core-internal test fixture helper (`#[cfg(test)]` only).
//!
//! Provides direct storage/cache/runtime fixture seeding for `stravia-core`
//! unit tests without introducing a dev-dependency cycle on `stravia-admin`.
//! Tests of actual `AdminService` business logic live in `stravia-admin`.

use std::sync::Arc;

use crate::Gateway;
use crate::db::identity::RouteId;
use crate::db::models::{
    ApiKeyWithBindings, CreateApiKey, CreateProject, CreateProvider, CreateProviderRecord,
    CreateRoute, CreateWebProvider, ProjectWithBindings, Provider, ProviderCredentialInput,
    ProviderSourceInput, PutRoute, RouteConfig, StatsFilter, StatsOverview, StatsWindow,
    UpdateApiKey, UpdateProject, UpdateProvider, UpdateRoute, WebAccessSettings, WebProvider,
};
use crate::interaction_observation::{
    BundleRequest, BundleStream, DownloadTicket, ForestPage, ForestQuery, InteractionDetail,
};
use crate::media_generation::{GenerationError, MediaGenerationConfig, MediaGenerationConfigView};
use crate::plugin::{ConfirmPluginUpdate, PluginPreview, PluginSource, PluginSummary};
use crate::project_features::{
    FeatureOverride, ImageUnderstandingOverride, ProjectFeatureOverrides, WebSearchOverride,
};
use crate::provider_models::{
    CreateManualProviderModel, ModelChangeOutcome, ModelChangeSource, NewProviderModelRecord,
    ProviderModelDetail, ProviderModelMetadata, ProviderModelMutation, ProviderModelPresence,
    ProviderModelSelectionPolicy, ProviderModelSourceKind, ProviderModelSyncSummary, SnapshotState,
    UpdateProviderModel,
};
use stravia_credential_protection::policy::DISABLED_RULES_KEY;
use stravia_media::MediaKind;
use stravia_media::admin::{
    MediaUnderstandingConfigError, MediaUnderstandingConfigUpdate, MediaUnderstandingConfigView,
};
use stravia_web_search::WebSearchConfig;
use stravia_web_search::admin::{SearchAdmin, WebSearchConfigError};

pub(crate) struct TestFixtureAdmin<'a> {
    gw: &'a Gateway,
}

fn normalize_fixture_balance(balance: Option<&str>) -> String {
    match balance
        .unwrap_or("traffic_equalization")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "weighted" | "priority" | "cooldown" => "traffic_equalization".to_owned(),
        "latency" => "latency_preference".to_owned(),
        other => other.to_owned(),
    }
}

impl Gateway {
    pub(crate) fn admin(&self) -> TestFixtureAdmin<'_> {
        TestFixtureAdmin { gw: self }
    }
}

impl TestFixtureAdmin<'_> {
    async fn reload_model_cache(&self) -> anyhow::Result<()> {
        self.gw.rpm_admission.policy.clear_pricing();
        self.gw.reload_model_cache().await?;
        self.gw.rpm_admission.targets_changed();
        Ok(())
    }

    // ── Settings ──

    pub(crate) async fn get_setting(&self, key: &str) -> anyhow::Result<Option<String>> {
        self.gw.storage.settings().get(key).await
    }

    pub(crate) async fn set_setting(&self, key: &str, value: &str) -> anyhow::Result<()> {
        if key == crate::media_generation::config::SETTINGS_KEY {
            self.update_media_generation_config(serde_json::from_str(value)?)
                .await?;
            return Ok(());
        }
        if key == crate::rpm::SETTINGS_KEY {
            let config = crate::rpm::RpmConfig::from_setting(Some(value))?;
            self.gw
                .storage
                .settings()
                .set(key, &serde_json::to_string(&config)?)
                .await?;
            self.gw.rpm_admission.apply_capacity_config(config);
            crate::storage::bump_config_epoch(self.gw.storage.settings()).await?;
            return Ok(());
        }
        if key == "artifact_settings" {
            let settings: crate::agent::artifact::ArtifactSettings = serde_json::from_str(value)?;
            settings.validate()?;
            let store = self
                .gw
                .artifact_store()
                .ok_or_else(|| anyhow::anyhow!("artifact storage unavailable"))?;
            store.configure(&settings).await?;
            self.gw
                .storage
                .settings()
                .set(key, &serde_json::to_string(&settings)?)
                .await?;
            return Ok(());
        }
        if key == crate::outbound_proxy::SETTINGS_KEY {
            let mut settings =
                crate::outbound_proxy::OutboundProxySettings::from_setting(Some(value))?;
            settings.normalize();
            settings.validate()?;
            self.gw
                .storage
                .settings()
                .set(key, &serde_json::to_string(&settings)?)
                .await?;
            return Ok(());
        }
        let retention_days = if key == "log_retention_days" {
            Some(value.parse::<u32>()?)
        } else {
            None
        };
        self.gw.storage.settings().set(key, value).await?;
        if let Some(days) = retention_days {
            self.gw.retention().set_days(days);
            self.gw.observation.apply_retention_change().await?;
            self.gw.sweep_history().await?;
        }
        Ok(())
    }

    pub(crate) async fn set_credential_disabled_rules(
        &self,
        rule_ids: Vec<String>,
    ) -> anyhow::Result<Vec<String>> {
        let json = serde_json::to_string(&rule_ids)?;
        self.gw
            .storage
            .settings()
            .set(DISABLED_RULES_KEY, &json)
            .await?;
        Ok(rule_ids)
    }

    // ── Providers ──

    pub(crate) async fn list_providers(&self) -> anyhow::Result<Vec<Provider>> {
        self.gw.storage.providers().list().await
    }

    pub(crate) async fn create_provider(&self, input: CreateProvider) -> anyhow::Result<Provider> {
        let (name, vendor, channel, protocol, base_url, preset_key, models_source, static_models) =
            match input.source {
                ProviderSourceInput::Custom {
                    vendor,
                    channel,
                    protocol,
                    base_url,
                    models_source,
                    static_models,
                } => {
                    let vendor = vendor.trim().to_owned();
                    let vendor_opt = if vendor.is_empty() {
                        None
                    } else {
                        Some(vendor)
                    };
                    (
                        input.name.unwrap_or_else(|| format!("Provider {base_url}")),
                        vendor_opt,
                        Some(channel),
                        protocol.unwrap_or_else(|| "openai-compatible".into()),
                        base_url,
                        None,
                        models_source,
                        static_models.map(|v| serde_json::to_string(&v).unwrap_or_default()),
                    )
                }
                ProviderSourceInput::Catalog {
                    provider_id,
                    channel_id,
                    base_url_override,
                    ..
                } => {
                    let descriptors = self.gw.vendor_plugins.descriptors();
                    let snap = self.gw.provider_catalog.providers(&descriptors).await;
                    let cp = snap
                        .providers
                        .iter()
                        .find(|p| p.id == provider_id)
                        .ok_or_else(|| {
                            anyhow::anyhow!("catalog provider not found: {provider_id}")
                        })?;
                    let ch = cp
                        .channels
                        .iter()
                        .find(|c| c.id == channel_id)
                        .ok_or_else(|| {
                            anyhow::anyhow!("catalog channel not found: {channel_id}")
                        })?;
                    (
                        input.name.unwrap_or_else(|| cp.name.clone()),
                        Some(cp.id.clone()),
                        Some(ch.id.clone()),
                        ch.protocol.clone(),
                        base_url_override.unwrap_or_else(|| ch.base_url.clone()),
                        cp.catalog_id.clone(),
                        None,
                        None,
                    )
                }
            };
        let (api_key, adapter_credentials, auth_mode) = match input.credential {
            ProviderCredentialInput::ApiKey { value } => (
                value.clone(),
                serde_json::json!({ "apiKey": value }).to_string(),
                "apikey".to_owned(),
            ),
            ProviderCredentialInput::SetupToken { value } => (
                value.clone(),
                serde_json::json!({ "setup_token": value }).to_string(),
                "apikey".to_owned(),
            ),
            ProviderCredentialInput::Fields { values } => {
                let api_key = values
                    .get("apiKey")
                    .or_else(|| values.get("api_key"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_owned();
                (
                    api_key,
                    serde_json::to_string(&values)?,
                    "apikey".to_owned(),
                )
            }
            ProviderCredentialInput::None => (String::new(), "{}".to_owned(), "apikey".to_owned()),
        };
        let vendor_options = serde_json::to_string(&input.vendor_options)?;
        let provider = self
            .gw
            .storage
            .providers()
            .create(CreateProviderRecord {
                name,
                vendor,
                protocol,
                base_url,
                preset_key,
                channel,
                models_source,
                static_models,
                api_key,
                adapter_credentials,
                vendor_options,
                auth_mode,
                rpm_limit: input.rpm_limit,
                proxy_mode: input.proxy_mode,
            })
            .await?;
        self.gw
            .rpm_admission
            .apply_provider_limit(&provider.id, provider.rpm_limit);
        Ok(provider)
    }

    pub(crate) async fn update_provider(
        &self,
        id: &str,
        mut input: UpdateProvider,
    ) -> anyhow::Result<Provider> {
        if let Some(key) = &input.api_key
            && input.adapter_credentials.is_none()
        {
            input.adapter_credentials = Some(std::collections::BTreeMap::from([(
                "apiKey".to_owned(),
                serde_json::Value::String(key.clone()),
            )]));
        }
        let provider = self.gw.storage.providers().update(id, input).await?;
        self.gw
            .rpm_admission
            .apply_provider_limit(id, provider.rpm_limit);
        Ok(provider)
    }

    // ── Provider Models ──

    pub(crate) async fn get_provider_model(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> anyhow::Result<ProviderModelDetail> {
        let record = self
            .gw
            .storage
            .provider_models()
            .get(provider_id, model_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Provider Model not found: {provider_id}/{model_id}"))?;
        Ok(ProviderModelDetail::from_record(record, false))
    }

    pub(crate) async fn create_manual_provider_model(
        &self,
        provider_id: &str,
        model_id: &str,
        input: CreateManualProviderModel,
    ) -> anyhow::Result<ProviderModelDetail> {
        let metadata = ProviderModelMetadata::from_value(model_id, input.metadata)?;
        let mutation = self
            .gw
            .storage
            .provider_models()
            .create(
                NewProviderModelRecord {
                    provider_id: provider_id.to_owned(),
                    model_id: model_id.to_owned(),
                    source_kind: ProviderModelSourceKind::Manual,
                    presence: ProviderModelPresence::Present,
                    selection_policy: ProviderModelSelectionPolicy::Auto,
                    snapshot_state: SnapshotState::Local,
                    metadata,
                    source_metadata: None,
                    metadata_source_provider_id: None,
                },
                None,
            )
            .await?;
        let ProviderModelMutation::Applied(record) = mutation else {
            anyhow::bail!("provider model create conflict or not found");
        };
        self.reload_model_cache().await?;
        Ok(ProviderModelDetail::from_record(*record, false))
    }

    pub(crate) async fn update_provider_model(
        &self,
        provider_id: &str,
        model_id: &str,
        input: UpdateProviderModel,
    ) -> anyhow::Result<ProviderModelDetail> {
        let current = self
            .gw
            .storage
            .provider_models()
            .get(provider_id, model_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Provider Model not found: {provider_id}/{model_id}"))?;
        let metadata = crate::provider_models::apply_provider_model_changes(
            &current.metadata,
            &input.changes,
        )?;
        let mutation = self
            .gw
            .storage
            .provider_models()
            .update_metadata(
                provider_id,
                model_id,
                metadata,
                SnapshotState::Local,
                input.revision,
            )
            .await?;
        let ProviderModelMutation::Applied(record) = mutation else {
            anyhow::bail!("provider model update conflict or not found");
        };
        self.reload_model_cache().await?;
        Ok(ProviderModelDetail::from_record(*record, false))
    }

    pub(crate) async fn delete_manual_provider_model(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> anyhow::Result<()> {
        self.gw
            .storage
            .provider_models()
            .delete_manual(provider_id, model_id)
            .await?;
        self.reload_model_cache().await?;
        Ok(())
    }

    pub(crate) async fn sync_provider_models(
        &self,
        provider_id: &str,
    ) -> anyhow::Result<ProviderModelSyncSummary> {
        let provider = self
            .gw
            .storage
            .providers()
            .get(provider_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Provider not found: {provider_id}"))?;
        let url = provider
            .models_source
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("Provider has no models_source"))?;
        let payload: serde_json::Value = self
            .gw
            .http_client
            .get(url)
            .bearer_auth(&provider.api_key)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let data = payload
            .get("data")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let mut added = 0usize;
        for item in data {
            let Some(id) = item.get("id").and_then(|v| v.as_str()).map(str::to_owned) else {
                continue;
            };
            let metadata = ProviderModelMetadata::from_source_value(&id, item)?;
            if self
                .gw
                .storage
                .provider_models()
                .get(provider_id, &id)
                .await?
                .is_none()
            {
                self.gw
                    .storage
                    .provider_models()
                    .create(
                        NewProviderModelRecord {
                            provider_id: provider_id.to_owned(),
                            model_id: id,
                            source_kind: ProviderModelSourceKind::Discovered,
                            presence: ProviderModelPresence::Present,
                            selection_policy: ProviderModelSelectionPolicy::Auto,
                            snapshot_state: SnapshotState::Local,
                            metadata,
                            source_metadata: None,
                            metadata_source_provider_id: None,
                        },
                        None,
                    )
                    .await?;
                added += 1;
            }
        }
        self.reload_model_cache().await?;
        Ok(ProviderModelSyncSummary {
            added,
            missing: 0,
            restored: 0,
            deprecated: 0,
            checked_at: chrono::Utc::now().to_rfc3339(),
            source: ModelChangeSource::ManualSync,
            record_id: None,
            deprecation_cleared: 0,
            specification_updated: 0,
            outcome: ModelChangeOutcome::Success,
            error: None,
        })
    }

    // ── Routes / Models ──

    async fn prepare_fixture_thinking_maps(
        &self,
        existing: &[crate::db::models::TargetConfig],
        proposed: &mut [crate::db::models::CreateTarget],
    ) -> anyhow::Result<()> {
        use crate::thinking::{ThinkingLevelMapping, ThinkingMappingSource};
        use stravia_runtime_contract::thinking::{TargetThinkingControl, ThinkingLevel};

        for target in proposed {
            if target.worker_id.is_some() {
                target.thinking_level_map.clear();
                continue;
            }
            let provider_id = target.provider_id.trim();
            let model_id = target.model.trim();
            let Some(provider_model) = self
                .gw
                .storage
                .provider_models()
                .find(provider_id, model_id)
                .await?
            else {
                continue;
            };
            let provider = self.gw.storage.providers().get(provider_id).await?;
            let hide_unwritable = |map: &mut [ThinkingLevelMapping]| {
                if let Some(provider) = &provider {
                    for row in map.iter_mut() {
                        if row.source == ThinkingMappingSource::Generated
                            && !crate::thinking::control_is_writable(
                                &provider.protocol,
                                &provider_model.metadata,
                                &row.control,
                            )
                        {
                            row.control = TargetThinkingControl::Hidden;
                        }
                    }
                }
            };
            let current = existing.iter().find(|c| {
                c.provider_id().is_some_and(|id| id.as_str() == provider_id)
                    && c.model().is_some_and(|m| m.as_str() == model_id)
            });
            if let Some(current) = current {
                if target.thinking_level_map.is_empty() {
                    if current.thinking_level_map.is_empty() {
                        target.thinking_level_map =
                            crate::thinking::generate_thinking_level_map(&provider_model.metadata);
                    } else {
                        target.thinking_level_map = current.thinking_level_map.clone();
                    }
                } else {
                    let submitted = std::mem::take(&mut target.thinking_level_map);
                    target.thinking_level_map = ThinkingLevel::ALL
                        .into_iter()
                        .map(|level| {
                            if let Some(mut row) =
                                submitted.iter().find(|r| r.level == level).cloned()
                            {
                                let unchanged = current
                                    .thinking_level_map
                                    .iter()
                                    .find(|old| old.level == level)
                                    .is_some_and(|old| old.control == row.control);
                                row.source = if unchanged {
                                    current
                                        .thinking_level_map
                                        .iter()
                                        .find(|old| old.level == level)
                                        .map(|old| old.source)
                                        .unwrap_or(ThinkingMappingSource::Overridden)
                                } else {
                                    ThinkingMappingSource::Overridden
                                };
                                row
                            } else {
                                current
                                    .thinking_level_map
                                    .iter()
                                    .find(|old| old.level == level)
                                    .cloned()
                                    .unwrap_or(ThinkingLevelMapping {
                                        level,
                                        control: TargetThinkingControl::Hidden,
                                        source: ThinkingMappingSource::Generated,
                                    })
                            }
                        })
                        .collect();
                }
                hide_unwritable(&mut target.thinking_level_map);
                continue;
            }
            let mut generated =
                crate::thinking::generate_thinking_level_map(&provider_model.metadata);
            hide_unwritable(&mut generated);
            let submitted = std::mem::take(&mut target.thinking_level_map);
            target.thinking_level_map = ThinkingLevel::ALL
                .into_iter()
                .map(|level| {
                    let generated_row = generated
                        .iter()
                        .find(|r| r.level == level)
                        .cloned()
                        .expect("generated map contains every Thinking Level");
                    submitted
                        .iter()
                        .find(|r| r.level == level)
                        .cloned()
                        .map(|mut row| {
                            if !(row.source == ThinkingMappingSource::Generated
                                && row.control == generated_row.control)
                            {
                                row.source = ThinkingMappingSource::Overridden;
                            }
                            row
                        })
                        .unwrap_or(generated_row)
                })
                .collect();
        }
        Ok(())
    }

    pub(crate) async fn list_models(&self) -> anyhow::Result<Vec<RouteConfig>> {
        let mut routes = self.gw.storage.routes().list().await?;
        crate::admin_seam::project_basic_route_targets(self.gw, &mut routes).await?;
        Ok(routes)
    }

    pub(crate) async fn get_model(&self, route_id: &str) -> anyhow::Result<RouteConfig> {
        let mut route = self
            .gw
            .storage
            .routes()
            .get(route_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Route not found: {route_id}"))?;
        crate::admin_seam::project_basic_route_targets(self.gw, std::slice::from_mut(&mut route))
            .await?;
        Ok(route)
    }

    pub(crate) async fn create_model(&self, mut input: CreateRoute) -> anyhow::Result<RouteConfig> {
        let model_id = RouteId::from(input.model_id.trim().to_owned());
        let display_name = input
            .display_name
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let selection_strategy = normalize_fixture_balance(input.balance.as_deref());
        self.prepare_fixture_thinking_maps(&[], &mut input.targets)
            .await?;
        let route = self
            .gw
            .storage
            .routes()
            .put(PutRoute {
                purpose: Some(input.purpose),
                id: None,
                model_id,
                display_name,
                selection_strategy,
                is_enabled: true,
                targets: Some(input.targets),
                default_thinking_level: input.default_thinking_level,
                billing: input.billing.map(Some),
            })
            .await?;
        self.reload_model_cache().await?;
        self.get_model(&route.model_id).await
    }

    pub(crate) async fn update_model(
        &self,
        route_id: &str,
        mut input: UpdateRoute,
    ) -> anyhow::Result<RouteConfig> {
        let existing = self.get_model(route_id).await?;
        let model_id = match input.model_id {
            Some(next) => RouteId::from(next.trim().to_owned()),
            None => existing.model_id.clone(),
        };
        let display_name = match input.display_name {
            Some(Some(s)) if !s.trim().is_empty() => Some(s.trim().to_owned()),
            Some(_) => None,
            None => existing.display_name.clone(),
        };
        if let Some(targets) = &mut input.targets {
            self.prepare_fixture_thinking_maps(&existing.targets, targets)
                .await?;
        }
        let route = self
            .gw
            .storage
            .routes()
            .put(PutRoute {
                purpose: existing.purpose,
                id: Some(existing.id.clone()),
                model_id,
                display_name,
                selection_strategy: normalize_fixture_balance(
                    input.balance.as_deref().or(Some(&existing.balance)),
                ),
                is_enabled: input.is_enabled.unwrap_or(existing.is_enabled),
                targets: input.targets,
                default_thinking_level: match input.default_thinking_level {
                    Some(level) => level,
                    None => existing.default_thinking_level.as_deref().and_then(|v| {
                        stravia_runtime_contract::thinking::ThinkingLevel::from_wire(v).ok()
                    }),
                },
                billing: input.billing,
            })
            .await?;
        self.reload_model_cache().await?;
        self.get_model(&route.model_id).await
    }

    // ── Projects ──

    pub(crate) async fn create_project(
        &self,
        input: CreateProject,
    ) -> anyhow::Result<ProjectWithBindings> {
        let created = self
            .gw
            .storage
            .projects()
            .ok_or_else(|| anyhow::anyhow!("projects store unavailable"))?
            .create(input)
            .await?;
        self.gw
            .project_admission
            .set_limit(&created.id, created.rpm_limit);
        Ok(created)
    }

    pub(crate) async fn update_project(
        &self,
        id: &str,
        input: UpdateProject,
    ) -> anyhow::Result<ProjectWithBindings> {
        let updated = self
            .gw
            .storage
            .projects()
            .ok_or_else(|| anyhow::anyhow!("projects store unavailable"))?
            .update(id, input)
            .await?;
        self.gw
            .project_admission
            .set_limit(&updated.id, updated.rpm_limit);
        Ok(updated)
    }

    pub(crate) async fn update_project_web_search_override(
        &self,
        project_id: &str,
        input: FeatureOverride<WebSearchOverride>,
    ) -> anyhow::Result<()> {
        let store = self
            .gw
            .storage
            .projects()
            .ok_or_else(|| anyhow::anyhow!("projects store unavailable"))?;
        let project = store
            .get(project_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Project not found: {project_id}"))?;
        let mut overrides = ProjectFeatureOverrides::from_json(&project.feature_overrides)?;
        overrides.web_search = input;
        store
            .update_feature_overrides(project_id, overrides.to_json()?)
            .await?;
        crate::storage::bump_config_epoch(self.gw.storage.settings()).await?;
        Ok(())
    }

    pub(crate) async fn update_project_media_understanding_image_override(
        &self,
        project_id: &str,
        input: FeatureOverride<ImageUnderstandingOverride>,
    ) -> anyhow::Result<()> {
        let store = self
            .gw
            .storage
            .projects()
            .ok_or_else(|| anyhow::anyhow!("projects store unavailable"))?;
        let project = store
            .get(project_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Project not found: {project_id}"))?;
        let mut overrides = ProjectFeatureOverrides::from_json(&project.feature_overrides)?;
        overrides.media_understanding.image = input;
        store
            .update_feature_overrides(project_id, overrides.to_json()?)
            .await?;
        crate::storage::bump_config_epoch(self.gw.storage.settings()).await?;
        Ok(())
    }

    pub(crate) async fn update_project_media_generation_image_override(
        &self,
        project_id: &str,
        input: FeatureOverride<crate::media_generation::ImageGenerationConfig>,
    ) -> anyhow::Result<()> {
        let store = self
            .gw
            .storage
            .projects()
            .ok_or_else(|| anyhow::anyhow!("projects store unavailable"))?;
        let project = store
            .get(project_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Project not found: {project_id}"))?;
        let mut overrides = ProjectFeatureOverrides::from_json(&project.feature_overrides)?;
        overrides.media_generation.image = input;
        store
            .update_feature_overrides(project_id, overrides.to_json()?)
            .await?;
        crate::storage::bump_config_epoch(self.gw.storage.settings()).await?;
        Ok(())
    }

    // ── API Keys ──

    pub(crate) async fn list_api_keys(&self) -> anyhow::Result<Vec<ApiKeyWithBindings>> {
        self.gw
            .storage
            .api_keys()
            .ok_or_else(|| anyhow::anyhow!("api_keys store unavailable"))?
            .list()
            .await
    }

    pub(crate) async fn get_api_key(&self, id: &str) -> anyhow::Result<ApiKeyWithBindings> {
        self.gw
            .storage
            .api_keys()
            .ok_or_else(|| anyhow::anyhow!("api_keys store unavailable"))?
            .get(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("API key not found: {id}"))
    }

    pub(crate) async fn create_api_key(
        &self,
        input: CreateApiKey,
    ) -> anyhow::Result<ApiKeyWithBindings> {
        let created = self
            .gw
            .storage
            .api_keys()
            .ok_or_else(|| anyhow::anyhow!("api_keys store unavailable"))?
            .create(None, input)
            .await?;
        self.gw
            .principal_admission
            .set_limit(&created.id, created.rpm_limit);
        Ok(created)
    }

    pub(crate) async fn update_api_key(
        &self,
        id: &str,
        input: UpdateApiKey,
    ) -> anyhow::Result<ApiKeyWithBindings> {
        let updated = self
            .gw
            .storage
            .api_keys()
            .ok_or_else(|| anyhow::anyhow!("api_keys store unavailable"))?
            .update(id, input)
            .await?;
        self.gw
            .principal_admission
            .set_limit(&updated.id, updated.rpm_limit);
        Ok(updated)
    }

    pub(crate) async fn delete_api_key(&self, id: &str) -> anyhow::Result<()> {
        self.gw
            .storage
            .api_keys()
            .ok_or_else(|| anyhow::anyhow!("api_keys store unavailable"))?
            .delete(id)
            .await?;
        self.gw.principal_admission.remove_principal(id);
        Ok(())
    }

    // ── Plugins ──

    pub(crate) async fn list_vendor_plugins(&self) -> anyhow::Result<Vec<PluginSummary>> {
        self.gw.vendor_plugins.list(self.gw).await
    }

    pub(crate) async fn preview_vendor_plugin(
        &self,
        component: Vec<u8>,
    ) -> anyhow::Result<PluginPreview> {
        self.gw
            .vendor_plugins
            .preview(self.gw, component.into(), PluginSource::Local, None)
            .await
    }

    pub(crate) async fn confirm_vendor_plugin(
        &self,
        input: ConfirmPluginUpdate,
    ) -> anyhow::Result<PluginSummary> {
        self.gw.vendor_plugins.confirm(self.gw, input).await
    }

    // ── Media / Web Access / Web Search ──

    pub(crate) async fn get_media_understanding_config(
        &self,
    ) -> Result<MediaUnderstandingConfigView, MediaUnderstandingConfigError> {
        self.gw.media_admin().get_media_understanding_config().await
    }

    pub(crate) async fn update_media_understanding_config(
        &self,
        kind: MediaKind,
        update: MediaUnderstandingConfigUpdate,
    ) -> Result<MediaUnderstandingConfigView, MediaUnderstandingConfigError> {
        self.gw
            .media_admin()
            .update_media_understanding_config(kind, update)
            .await
    }

    pub(crate) async fn update_media_generation_config(
        &self,
        config: MediaGenerationConfig,
    ) -> Result<MediaGenerationConfigView, GenerationError> {
        crate::media_generation::config::save(self.gw, config).await
    }

    pub(crate) async fn list_web_providers(&self) -> anyhow::Result<Vec<WebProvider>> {
        self.gw
            .storage
            .web_providers()
            .ok_or_else(|| anyhow::anyhow!("web providers unavailable"))?
            .list()
            .await
    }

    pub(crate) async fn create_web_provider(
        &self,
        input: CreateWebProvider,
    ) -> anyhow::Result<WebProvider> {
        self.gw
            .storage
            .web_providers()
            .ok_or_else(|| anyhow::anyhow!("web providers unavailable"))?
            .create(input)
            .await
    }

    pub(crate) async fn update_web_access_settings(
        &self,
        settings: WebAccessSettings,
    ) -> anyhow::Result<WebAccessSettings> {
        self.gw
            .storage
            .web_providers()
            .ok_or_else(|| anyhow::anyhow!("web providers unavailable"))?
            .save_settings(&settings)
            .await?;
        Ok(settings)
    }

    pub(crate) async fn get_web_search_config(
        &self,
    ) -> Result<WebSearchConfig, WebSearchConfigError> {
        SearchAdmin::new(Arc::new(crate::web_search::host::SearchHost(
            self.gw.clone(),
        )))
        .get_web_search_config()
        .await
    }

    pub(crate) async fn update_web_search_config(
        &self,
        config: WebSearchConfig,
    ) -> Result<WebSearchConfig, WebSearchConfigError> {
        SearchAdmin::new(Arc::new(crate::web_search::host::SearchHost(
            self.gw.clone(),
        )))
        .update_web_search_config(config)
        .await
    }

    // ── Observation / Stats ──

    pub(crate) async fn observation_flush(&self) -> anyhow::Result<()> {
        self.gw.observation.flush().await
    }

    pub(crate) async fn observation_forest(
        &self,
        query: ForestQuery,
    ) -> anyhow::Result<ForestPage> {
        self.gw.observation.query_forest(query).await
    }

    pub(crate) async fn observation_interaction(
        &self,
        id: &str,
        filters: ForestQuery,
    ) -> anyhow::Result<Option<InteractionDetail>> {
        self.gw.observation.get_interaction(id, filters).await
    }

    pub(crate) async fn issue_observation_bundle_ticket(
        &self,
        request: BundleRequest,
    ) -> anyhow::Result<DownloadTicket> {
        self.gw.observation.issue_bundle_ticket(request).await
    }

    pub(crate) async fn consume_observation_bundle_ticket(
        &self,
        ticket: &str,
    ) -> anyhow::Result<BundleStream> {
        self.gw.observation.consume_bundle_ticket(ticket).await
    }

    pub(crate) async fn get_stats_overview(
        &self,
        window: StatsWindow,
        filter: StatsFilter,
    ) -> anyhow::Result<StatsOverview> {
        self.gw
            .storage
            .usage_stats()
            .stats_overview(window, filter)
            .await
    }
}
