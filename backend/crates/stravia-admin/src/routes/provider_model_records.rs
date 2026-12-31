use std::collections::{BTreeMap, BTreeSet};

use super::provider_model_pricing::OfficialPriceResolver;
use super::*;
use stravia_core::provider_models::{
    CreateManualProviderModel, ModelChangeItem, ModelChangeOutcome, ModelChangePage,
    ModelChangeQuery, ModelChangeRecord, ModelChangeSource, ModelChangeType,
    ModelSpecificationDiff, NewProviderModelRecord, ProviderModelDetail, ProviderModelField,
    ProviderModelInventory, ProviderModelLastCheck, ProviderModelMetadata, ProviderModelMutation,
    ProviderModelPresence, ProviderModelPresenceUpdate, ProviderModelReconciliation,
    ProviderModelRestore, ProviderModelSelectionPolicy, ProviderModelSourceKind,
    ProviderModelSummary, ProviderModelSyncFailure, ProviderModelSyncState,
    ProviderModelSyncSummary, RestoreProviderModel, RestoreProviderModelSync, SnapshotState,
    SourceStamp, UpdateProviderModel, UpdateProviderModelSelection, UpdateProviderModelSyncState,
    apply_provider_model_changes, change_fields, merge_source_specification, normalize_model_id,
    restore_source_fields, same_discovery_provider,
};
use tracing::Instrument as _;

#[derive(Debug, Clone, Serialize)]
pub struct ProviderModelList {
    pub models: Vec<ProviderModelSummary>,
    /// Active model-specific allowance suspensions: exact upstream model ID to Unix milliseconds.
    pub allowance_suspensions: BTreeMap<String, i64>,
    #[serde(skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub fingerprint_statuses:
        std::collections::HashMap<String, stravia_core::fingerprint::FingerprintStatusProjection>,
    #[serde(skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub model_routing_holds:
        std::collections::HashMap<String, stravia_core::gateway::ModelRoutingHoldInfo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PreparedProviderModel {
    pub id: String,
    pub snapshot_state: SnapshotState,
    pub metadata: ProviderModelMetadata,
    pub extensions: Value,
}

impl AdminService {
    /// Batch projection for Provider payloads. Only active suspensions are reported;
    /// `partial` requires an inventory-available model that is not suspended.
    /// Storage failures propagate, and this does not change any Provider gate.
    pub async fn provider_model_allowance_suspension_summaries(
        &self,
    ) -> anyhow::Result<std::collections::HashMap<String, &'static str>> {
        let suspensions = self
            .gw
            .storage
            .providers()
            .model_allowance_suspensions()
            .await?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        if !suspensions
            .values()
            .any(|models| models.values().any(|until| *until > now_ms))
        {
            return Ok(std::collections::HashMap::new());
        }
        let available = self
            .gw
            .storage
            .provider_models()
            .available_model_ids_by_provider()
            .await?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        Ok(suspensions
            .iter()
            .filter_map(|(provider_id, models)| {
                if !models.values().any(|until| *until > now_ms) {
                    return None;
                }
                let has_available_model = available.get(provider_id).is_some_and(|ids| {
                    ids.iter()
                        .any(|id| !models.get(id).is_some_and(|until| *until > now_ms))
                });
                Some((
                    provider_id.clone(),
                    if has_available_model {
                        "partial"
                    } else {
                        "all"
                    },
                ))
            })
            .collect())
    }

    /// Manually resume one exact upstream model, or all models when `model_id` is absent.
    /// Only model-specific evidence observed through this invocation is removed; later
    /// evidence and all other Provider gates are preserved. Missing Providers and storage
    /// failures are returned to the caller; a missing suspension is an idempotent success.
    pub async fn clear_provider_model_allowance_suspensions(
        &self,
        provider_id: &str,
        model_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let observed_through_micros = chrono::Utc::now().timestamp_micros();
        RouteModule::new(&self.gw).get_provider(provider_id).await?;
        self.gw
            .storage
            .providers()
            .clear_model_allowance_suspensions(provider_id, model_id, observed_through_micros)
            .await?;
        self.gw
            .notify_allowance_suspension_changed(provider_id, model_id);
        Ok(())
    }

    /// Read the Provider inventory plus active, exact-ID model suspension deadlines.
    /// A missing Provider or storage failure is returned without altering routing gates.
    pub async fn list_provider_models(
        &self,
        provider_id: &str,
    ) -> anyhow::Result<ProviderModelList> {
        RouteModule::new(&self.gw)
            .list_provider_models(provider_id)
            .await
    }

    pub async fn get_provider_model(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> anyhow::Result<ProviderModelDetail> {
        RouteModule::new(&self.gw)
            .get_provider_model(provider_id, model_id)
            .await
    }

    pub async fn prepare_provider_model(
        &self,
        provider_id: &str,
        model_id: &str,
        template_id: Option<&str>,
    ) -> anyhow::Result<PreparedProviderModel> {
        RouteModule::new(&self.gw)
            .prepare_provider_model(provider_id, model_id, template_id)
            .await
    }

    pub async fn create_manual_provider_model(
        &self,
        provider_id: &str,
        model_id: &str,
        input: CreateManualProviderModel,
    ) -> anyhow::Result<ProviderModelDetail> {
        RouteModule::new(&self.gw)
            .add_provider_model(provider_id, model_id, input)
            .await
    }

    pub async fn update_provider_model(
        &self,
        provider_id: &str,
        model_id: &str,
        input: UpdateProviderModel,
    ) -> anyhow::Result<ProviderModelDetail> {
        RouteModule::new(&self.gw)
            .update_provider_model(provider_id, model_id, input)
            .await
    }

    pub async fn update_provider_model_selection(
        &self,
        provider_id: &str,
        model_id: &str,
        input: UpdateProviderModelSelection,
    ) -> anyhow::Result<ProviderModelDetail> {
        RouteModule::new(&self.gw)
            .update_provider_model_selection(provider_id, model_id, input)
            .await
    }

    pub async fn restore_provider_model_sync(
        &self,
        provider_id: &str,
        model_id: &str,
        input: RestoreProviderModelSync,
    ) -> anyhow::Result<ProviderModelDetail> {
        RouteModule::new(&self.gw)
            .restore_provider_model_sync(provider_id, model_id, input)
            .await
    }

    pub async fn delete_manual_provider_model(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> anyhow::Result<()> {
        RouteModule::new(&self.gw)
            .delete_manual_provider_model(provider_id, model_id)
            .await
    }

    pub async fn sync_provider_models(
        &self,
        provider_id: &str,
    ) -> anyhow::Result<ProviderModelSyncSummary> {
        self.gw
            .sync_provider_inventory(provider_id, ModelChangeSource::ManualSync)
            .await
            .map_err(|error| {
                if error
                    .downcast_ref::<ProviderModelSyncFailure>()
                    .is_some_and(|e| e.conflict)
                {
                    let message = error.to_string();
                    error.context(AdminErrorKind::Conflict.plain(message))
                } else {
                    error
                }
            })
    }

    pub async fn provider_model_sync_state(
        &self,
        provider_id: &str,
    ) -> anyhow::Result<ProviderModelSyncState> {
        let provider = RouteModule::new(&self.gw).get_provider(provider_id).await?;
        let mut state = self
            .gw
            .storage
            .provider_models()
            .sync_state(provider_id)
            .await?;
        state.in_progress = self.gw.provider_model_sync.in_progress(provider_id);
        state.pause_reason = self
            .gw
            .provider_model_pause_reason(&provider, state.automatic_sync);
        Ok(state)
    }

    /// 供应商列表行内的清单概况：计数、用途与同步状态均批量读取，消除列表 N+1。
    pub async fn provider_model_inventories(
        &self,
        providers: &[Provider],
    ) -> anyhow::Result<std::collections::HashMap<String, ProviderModelInventory>> {
        let models = self.gw.storage.provider_models();
        let mut counts = models.count_by_provider().await?;
        let provider_ids: Vec<String> = providers.iter().map(|p| p.id.clone()).collect();
        let mut sync_states = models.list_sync_states(&provider_ids).await?;
        let mut inventories = std::collections::HashMap::with_capacity(providers.len());
        for provider in providers {
            let state = sync_states.remove(&provider.id).unwrap_or_default();
            let counts = counts.remove(&provider.id).unwrap_or_default();
            let search_channel = provider_supports_web_search(&self.gw, provider);
            inventories.insert(
                provider.id.clone(),
                ProviderModelInventory {
                    total: counts.total,
                    available: counts.available,
                    route_purposes: counts.route_purposes(search_channel),
                    in_progress: self.gw.provider_model_sync.in_progress(&provider.id),
                    last_check: state.last_check.map(|check| ProviderModelLastCheck {
                        checked_at: check.checked_at,
                        outcome: check.outcome,
                    }),
                },
            );
        }
        Ok(inventories)
    }

    pub async fn update_provider_model_sync_state(
        &self,
        provider_id: &str,
        input: UpdateProviderModelSyncState,
    ) -> anyhow::Result<ProviderModelSyncState> {
        RouteModule::new(&self.gw).get_provider(provider_id).await?;
        self.gw
            .storage
            .provider_models()
            .set_automatic_sync(provider_id, input.automatic_sync)
            .await?;
        self.provider_model_sync_state(provider_id)
            .await
            .map_err(|error| error.context(crate::OperationCommitted))
    }

    pub async fn list_model_changes(
        &self,
        query: ModelChangeQuery,
    ) -> anyhow::Result<ModelChangePage> {
        self.gw.storage.provider_models().list_changes(query).await
    }

    pub async fn get_model_change(&self, id: &str) -> anyhow::Result<ModelChangeRecord> {
        self.gw
            .storage
            .provider_models()
            .get_change(id)
            .await?
            .ok_or_else(|| {
                anyhow::Error::new(
                    crate::AdminErrorKind::NotFound.plain("Model change record not found"),
                )
            })
    }
}

impl RouteModule<'_> {
    pub(crate) async fn list_provider_models(
        &self,
        provider_id: &str,
    ) -> anyhow::Result<ProviderModelList> {
        let provider = self.get_provider(provider_id).await?;
        let search_channel = provider_supports_web_search(self.gw, &provider);
        let mut models: Vec<_> = self
            .gw
            .storage
            .provider_models()
            .list_for_provider(provider_id)
            .await?
            .iter()
            .map(|record| ProviderModelSummary::from_record(record, search_channel))
            .collect();
        models.sort_by(|left, right| {
            left.name
                .to_lowercase()
                .cmp(&right.name.to_lowercase())
                .then_with(|| left.id.cmp(&right.id))
        });
        let suspensions = self
            .gw
            .storage
            .providers()
            .model_allowance_suspensions()
            .await?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let allowance_suspensions = suspensions
            .get(provider_id)
            .into_iter()
            .flatten()
            .filter(|(_, until)| **until > now_ms)
            .map(|(model_id, until)| (model_id.clone(), *until))
            .collect();
        let fingerprint_statuses = self
            .gw
            .fingerprint_statuses(provider_id, models.iter().map(|m| m.id.clone()).collect())
            .await?;
        let available = models
            .iter()
            .filter(|m| m.available)
            .map(|m| m.id.as_str())
            .collect::<BTreeSet<_>>();
        let model_routing_holds = self
            .gw
            .model_routing_holds()
            .iter()
            .filter(|((p, m), _)| p == provider_id && available.contains(m.as_str()))
            .map(|((_, m), v)| (m.clone(), v.clone()))
            .collect();
        Ok(ProviderModelList {
            fingerprint_statuses,
            model_routing_holds,
            models,
            allowance_suspensions,
        })
    }

    pub(crate) async fn get_provider_model(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> anyhow::Result<ProviderModelDetail> {
        let provider = self.get_provider(provider_id).await?;
        let model_id = normalize_model_id(model_id)?;
        let mut detail = self
            .gw
            .storage
            .provider_models()
            .get(provider_id, &model_id)
            .await?
            .map(|record| {
                ProviderModelDetail::from_record(
                    record,
                    provider_supports_web_search(self.gw, &provider),
                )
            })
            .ok_or_else(|| provider_model_not_found(provider_id, &model_id))?;
        super::thinking_map::hide_unwritable_generated_controls(
            &provider,
            &detail.metadata,
            &mut detail.thinking_level_map,
        );
        Ok(detail)
    }

    pub(crate) async fn prepare_provider_model(
        &self,
        provider_id: &str,
        model_id: &str,
        template_id: Option<&str>,
    ) -> anyhow::Result<PreparedProviderModel> {
        self.get_provider(provider_id).await?;
        let model_id = normalize_model_id(model_id)?;
        if self
            .gw
            .storage
            .provider_models()
            .get(provider_id, &model_id)
            .await?
            .is_some()
        {
            return Err(provider_model_conflict(provider_id, &model_id));
        }
        let template = self.manual_template(&model_id, template_id).await?;
        let (mut metadata, snapshot_state) = match template {
            Some(template) => {
                let canonical_id = canonical_template_id(&template)?;
                (
                    ProviderModelMetadata::from_catalog_value(&model_id, template)?,
                    SnapshotState::Imported {
                        source: SourceStamp::Canonical {
                            model_id: canonical_id,
                        },
                        pinned: std::collections::BTreeSet::new(),
                    },
                )
            }
            None => (
                ProviderModelMetadata::from_manual_value(
                    &model_id,
                    None,
                    serde_json::json!({"name": model_id}),
                )?,
                SnapshotState::Unregistered,
            ),
        };
        let canonical_id = match snapshot_state.source() {
            Some(SourceStamp::Canonical { model_id }) => Some(model_id.as_str()),
            _ => None,
        };
        OfficialPriceResolver::new(self.gw)
            .enrich(&model_id, &mut metadata, canonical_id)
            .await?;
        let extensions = metadata.extension_value();
        Ok(PreparedProviderModel {
            id: model_id,
            snapshot_state,
            metadata,
            extensions,
        })
    }

    pub(crate) async fn add_provider_model(
        &self,
        provider_id: &str,
        model_id: &str,
        input: CreateManualProviderModel,
    ) -> anyhow::Result<ProviderModelDetail> {
        let provider = self.get_provider(provider_id).await?;
        let vendor = provider
            .vendor
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("provider vendor is missing"))?;
        let _permit = self.gw.vendor_plugins.write_permit(vendor).await?;
        let (record, change) = self
            .prepare_manual_model(&provider, model_id, input)
            .await?;
        let model_id = record.model_id.clone();
        apply_provider_model_mutation(
            self.gw,
            self.gw
                .storage
                .provider_models()
                .create(record, Some(change))
                .await?,
            &provider,
            &model_id,
        )
    }

    async fn manual_template(
        &self,
        model_id: &str,
        template_id: Option<&str>,
    ) -> anyhow::Result<Option<Value>> {
        match template_id {
            Some(id) => Ok(Some(self.gw.provider_catalog.canonical_model(id).await?)),
            None => Ok(self
                .gw
                .provider_catalog
                .canonical_model_matching_upstream_id(model_id)
                .await),
        }
    }

    pub(super) async fn prepare_manual_model(
        &self,
        provider: &Provider,
        model_id: &str,
        input: CreateManualProviderModel,
    ) -> anyhow::Result<(NewProviderModelRecord, ModelChangeRecord)> {
        let model_id = normalize_model_id(model_id)?;
        let template = self
            .manual_template(&model_id, input.template_id.as_deref())
            .await?;
        let mut metadata =
            ProviderModelMetadata::from_manual_value(&model_id, template, input.metadata)
                .map_err(invalid_changes)?;
        metadata.validate_manual_limits().map_err(invalid_changes)?;
        self.ensure_cost_currency(&metadata).await?;
        OfficialPriceResolver::new(self.gw)
            .enrich(&model_id, &mut metadata, input.template_id.as_deref())
            .await?;
        let change = manual_record(
            provider,
            change_item(
                &model_id,
                &metadata,
                None,
                ProviderModelPresence::Present,
                ProviderModelSelectionPolicy::Auto,
                vec![ModelChangeType::ManualAdded],
                vec![],
            ),
        );
        Ok((
            NewProviderModelRecord {
                provider_id: provider.id.clone(),
                model_id,
                source_kind: ProviderModelSourceKind::Manual,
                snapshot_state: SnapshotState::Local,
                source_metadata: None,
                metadata_source_provider_id: None,
                presence: ProviderModelPresence::Present,
                selection_policy: ProviderModelSelectionPolicy::Auto,
                metadata,
            },
            change,
        ))
    }

    pub(crate) async fn update_provider_model(
        &self,
        provider_id: &str,
        model_id: &str,
        input: UpdateProviderModel,
    ) -> anyhow::Result<ProviderModelDetail> {
        let provider = self.get_provider(provider_id).await?;
        let vendor = provider
            .vendor
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("provider vendor is missing"))?;
        let _permit = self.gw.vendor_plugins.write_permit(vendor).await?;
        let model_id = normalize_model_id(model_id)?;
        let existing = self
            .gw
            .storage
            .provider_models()
            .get(provider_id, &model_id)
            .await?
            .ok_or_else(|| provider_model_not_found(provider_id, &model_id))?;
        let changed_fields = change_fields(&input.changes).map_err(invalid_changes)?;
        if changed_fields.is_empty() && !input.changes.contains_key("cost.peak") {
            return self.get_provider_model(provider_id, &model_id).await;
        }
        let metadata = apply_provider_model_changes(&existing.metadata, &input.changes)
            .map_err(invalid_changes)?;
        self.ensure_cost_currency(&metadata).await?;
        let snapshot_state = match &existing.snapshot_state {
            SnapshotState::Imported { source, pinned } => {
                let mut pinned = pinned.clone();
                pinned.extend(changed_fields);
                SnapshotState::Imported {
                    source: source.clone(),
                    pinned,
                }
            }
            SnapshotState::Unregistered if !changed_fields.is_empty() => SnapshotState::Imported {
                source: SourceStamp::Discovery,
                pinned: changed_fields,
            },
            state => state.clone(),
        };
        apply_provider_model_mutation(
            self.gw,
            self.gw
                .storage
                .provider_models()
                .update_metadata(
                    provider_id,
                    &model_id,
                    metadata,
                    snapshot_state,
                    input.revision,
                )
                .await?,
            &provider,
            &model_id,
        )
    }

    pub(crate) async fn update_provider_model_selection(
        &self,
        provider_id: &str,
        model_id: &str,
        input: UpdateProviderModelSelection,
    ) -> anyhow::Result<ProviderModelDetail> {
        let provider = self.get_provider(provider_id).await?;
        let vendor = provider
            .vendor
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("provider vendor is missing"))?;
        let _permit = self.gw.vendor_plugins.write_permit(vendor).await?;
        let model_id = normalize_model_id(model_id)?;
        let current = self
            .gw
            .storage
            .provider_models()
            .get(provider_id, &model_id)
            .await?
            .ok_or_else(|| provider_model_not_found(provider_id, &model_id))?;
        let change = (current.selection_policy != input.policy).then(|| {
            manual_record(
                &provider,
                change_item(
                    &model_id,
                    &current.metadata,
                    Some(&current),
                    current.presence,
                    input.policy,
                    vec![ModelChangeType::SelectionPolicyChanged],
                    vec![],
                ),
            )
        });
        apply_provider_model_mutation(
            self.gw,
            self.gw
                .storage
                .provider_models()
                .update_selection_policy(
                    provider_id,
                    &model_id,
                    input.policy,
                    input.revision,
                    change,
                )
                .await?,
            &provider,
            &model_id,
        )
    }

    /// ADR-0084：把来源规格写回选定的已固定字段并取消固定，离线执行。
    /// 目录读取、来源值与 Generated Map 的可写性处理在事务前完成；事务读取
    /// 提交时的最新 Route/Target，仅重算 Generated 行并保留 Overridden。
    /// `model_cache` 写锁跨存储调用持有，`before_commit` 在最终提交前复检
    /// Vendor 写许可。
    pub(crate) async fn restore_provider_model_sync(
        &self,
        provider_id: &str,
        model_id: &str,
        input: RestoreProviderModelSync,
    ) -> anyhow::Result<ProviderModelDetail> {
        let provider = self.get_provider(provider_id).await?;
        let vendor = provider
            .vendor
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("provider vendor is missing"))?;
        let permit = self.gw.vendor_plugins.write_permit(vendor).await?;
        let model_id = normalize_model_id(model_id)?;
        let existing = self
            .gw
            .storage
            .provider_models()
            .get(provider_id, &model_id)
            .await?
            .ok_or_else(|| provider_model_not_found(provider_id, &model_id))?;
        let SnapshotState::Imported { source, pinned } = &existing.snapshot_state else {
            return Err(provider_model_source_unavailable(provider_id, &model_id));
        };
        let source_metadata = existing
            .source_metadata
            .as_ref()
            .ok_or_else(|| provider_model_source_unavailable(provider_id, &model_id))?;
        let mut fields = Vec::new();
        for field in &input.fields {
            let field = ProviderModelField::parse(field)
                .ok_or_else(|| invalid_restore_fields(&input.fields))?;
            if !fields.contains(&field) {
                fields.push(field);
            }
        }
        if fields.is_empty() {
            return self.get_provider_model(provider_id, &model_id).await;
        }
        let unpinned = fields
            .iter()
            .copied()
            .filter(|field| !pinned.contains(field))
            .collect::<Vec<_>>();
        if !unpinned.is_empty() {
            return Err(provider_model_field_not_pinned(
                provider_id,
                &model_id,
                &unpinned,
            ));
        }
        let metadata = restore_source_fields(&existing.metadata, source_metadata, &fields)?;
        let mut pinned = pinned.clone();
        for field in &fields {
            pinned.remove(field);
        }
        let snapshot_state = SnapshotState::Imported {
            source: source.clone(),
            pinned,
        };
        let generated = (fields.contains(&ProviderModelField::ReasoningEfforts)
            && metadata.reasoning_efforts != existing.metadata.reasoning_efforts)
            .then(|| {
                let mut generated = generate_thinking_level_map(&metadata);
                super::thinking_map::hide_unwritable_generated_controls(
                    &provider,
                    &metadata,
                    &mut generated,
                );
                generated
            });

        let _cache_write = self.gw.lock_model_cache_write().await;
        let validate_map =
            |model_id: &str,
             metadata: &ProviderModelMetadata,
             map: &[stravia_core::thinking::ThinkingLevelMapping]| {
                super::thinking_map::ensure_thinking_map_representable(
                    &provider, model_id, metadata, map,
                )
            };
        let before_commit = || permit.ensure_current();
        let outcome = self
            .gw
            .storage
            .provider_models()
            .restore(
                provider_id,
                &model_id,
                RestoreProviderModel {
                    metadata,
                    snapshot_state,
                    expected_revision: input.revision,
                    generated_thinking_level_map: generated,
                },
                &validate_map,
                &before_commit,
            )
            .await?;
        let mut detail = match outcome {
            ProviderModelRestore::Applied {
                model,
                active_routes,
            } => {
                self.gw
                    .store_model_cache(stravia_core::router::RouteCache::from_models(
                        active_routes,
                    ));
                self.gw.route_policy_state.clear_pricing();
                ProviderModelDetail::from_record(
                    *model,
                    provider_supports_web_search(self.gw, &provider),
                )
            }
            ProviderModelRestore::NotFound => {
                return Err(provider_model_not_found(provider_id, &model_id));
            }
            ProviderModelRestore::Conflict => {
                return Err(provider_model_conflict(provider_id, &model_id));
            }
        };
        super::thinking_map::hide_unwritable_generated_controls(
            &provider,
            &detail.metadata,
            &mut detail.thinking_level_map,
        );
        drop(_cache_write);
        drop(permit);
        Ok(detail)
    }

    pub(crate) async fn delete_manual_provider_model(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> anyhow::Result<()> {
        let provider = self.get_provider(provider_id).await?;
        let vendor = provider
            .vendor
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("provider vendor is missing"))?;
        let _permit = self.gw.vendor_plugins.write_permit(vendor).await?;
        let model_id = normalize_model_id(model_id)?;
        if self
            .gw
            .storage
            .provider_models()
            .delete_manual(provider_id, &model_id)
            .await?
        {
            self.gw.route_policy_state.clear_pricing();
            self.gw
                .notify_allowance_suspension_changed(provider_id, Some(&model_id));
            Ok(())
        } else {
            Err(provider_model_not_found(provider_id, &model_id))
        }
    }

    pub(crate) async fn sync(
        &self,
        provider_id: &str,
        origin: ModelChangeSource,
    ) -> anyhow::Result<ProviderModelSyncSummary> {
        let provider = self.get_provider(provider_id).await?;
        let op = self.gw.start_platform_op(
            "provider_model_sync",
            Some(provider.id.clone()),
            Some(provider.name.clone()),
        );
        op.set_vendor_context(provider.vendor.clone(), None, None);
        let sink: std::sync::Arc<dyn stravia_core::flight_recorder::OperationSink> =
            std::sync::Arc::new(op.clone());
        let mut summary = empty_summary(origin);
        let result = self
            .reconcile_sync(&provider, &mut summary, Some(sink))
            .instrument(crate::provider_probe::span(&op, provider_id))
            .await;
        match result {
            Ok(()) => {
                op.finish_ok().await;
                Ok(summary)
            }
            Err(error) => {
                let safe_error = safe_sync_error(&error);
                let status = crate::provider_probe::record_failure(&op, &error);
                op.finish_error(
                    "provider_model_sync_failed",
                    format!("{safe_error}: {error}"),
                    status,
                    true,
                )
                .await;
                tracing::warn!(
                    provider_id,
                    source = ?origin,
                    cause = %sync_failure_cause(&error),
                    summary = %safe_error,
                    "provider model inventory synchronization failed"
                );
                if error.is::<crate::OperationCommitted>() {
                    return Err(error);
                }
                summary = empty_summary(origin);
                summary.outcome = ModelChangeOutcome::Failure;
                summary.error = Some(safe_error);
                let record = sync_record(&provider, &summary, false, vec![]);
                summary.record_id = Some(record.id.clone());
                if let Err(storage_error) = self
                    .gw
                    .storage
                    .provider_models()
                    .save_sync_failure(provider_id, summary.clone(), record)
                    .await
                {
                    tracing::warn!(provider_id, error = ?storage_error, "model sync failure history could not be saved");
                    summary.record_id = None;
                    summary.error = Some(format!(
                        "{}; check history could not be saved",
                        summary.error.as_deref().unwrap_or("Synchronization failed")
                    ));
                }
                let conflict = error
                    .downcast_ref::<AdminError>()
                    .is_some_and(|e| e.kind == AdminErrorKind::Conflict);
                Err(error.context(ProviderModelSyncFailure { summary, conflict }))
            }
        }
    }

    async fn reconcile_sync(
        &self,
        provider: &Provider,
        summary: &mut ProviderModelSyncSummary,
        operation_sink: Option<std::sync::Arc<dyn stravia_core::flight_recorder::OperationSink>>,
    ) -> anyhow::Result<()> {
        let provider_id = provider.id.as_str();
        let existing = self
            .gw
            .storage
            .provider_models()
            .list_for_provider(provider_id)
            .await?;
        let state = self
            .gw
            .storage
            .provider_models()
            .sync_state(provider_id)
            .await?;
        let (sources, _publication_guard) = self
            .discover_provider_model_sources(
                provider,
                summary.source == ModelChangeSource::AutomaticSync,
                operation_sink,
            )
            .await?;
        anyhow::ensure!(
            !sources.is_empty(),
            "Provider model discovery returned an empty list"
        );
        let existing_by_id: BTreeMap<_, _> = existing
            .iter()
            .map(|model| (model.model_id.as_str(), model))
            .collect();
        let seen_ids: BTreeSet<String> = sources.keys().cloned().collect();
        let mut reconciliation = ProviderModelReconciliation {
            expected_provider: Some(provider.clone()),
            expected_revisions: existing
                .iter()
                .map(|model| (model.model_id.clone(), model.revision))
                .collect(),
            ..Default::default()
        };
        let mut changes = Vec::new();

        for (model_id, source) in sources {
            let mut metadata = source.metadata;
            let incoming_state = source.snapshot_state;
            if let Some(current) = existing_by_id.get(model_id.as_str()) {
                if current.source_kind == ProviderModelSourceKind::Manual {
                    continue;
                }
                // Missing optional enrichment is not a lifecycle declaration.
                // A Discover status (including explicit null) remains authoritative.
                if source.catalog_metadata_unavailable && !source.discovery_declares_lifecycle {
                    metadata.status = current.metadata.status.clone();
                }
                let mut types = Vec::new();
                if current.presence == ProviderModelPresence::Missing {
                    summary.restored += 1;
                    types.push(ModelChangeType::Restored);
                }
                if current.metadata.status.as_deref() != Some("deprecated")
                    && metadata.status.as_deref() == Some("deprecated")
                {
                    summary.deprecated += 1;
                    types.push(ModelChangeType::Deprecated);
                }
                if current.metadata.status.as_deref() == Some("deprecated")
                    && metadata.status.as_deref() != Some("deprecated")
                {
                    summary.deprecation_cleared += 1;
                    types.push(ModelChangeType::DeprecationCleared);
                }
                // 上游声明的规格决定未固定字段；已固定字段沿用生效规格。
                // Failed catalog enrichment is not evidence that its last valid
                // specification disappeared or changed to a Canonical fallback.
                let retain_catalog_specification = source.catalog_metadata_unavailable
                    && matches!(
                        current.snapshot_state.source(),
                        Some(SourceStamp::ProviderCatalog { .. })
                    );
                let metadata_source_provider_id = if retain_catalog_specification {
                    current.metadata_source_provider_id.clone()
                } else {
                    source.metadata_source_provider_id
                };
                let incoming_has_specification =
                    matches!(incoming_state, SnapshotState::Imported { .. });
                let follows_upstream = !retain_catalog_specification
                    && (incoming_has_specification
                        || matches!(current.snapshot_state, SnapshotState::Unregistered));
                if source.official_pricing_unavailable
                    && !metadata
                        .cost
                        .as_ref()
                        .is_some_and(stravia_core::provider_catalog::has_model_prices)
                {
                    metadata.cost = current
                        .source_metadata
                        .as_ref()
                        .and_then(|source| source.cost.clone());
                }
                let mut merged = if follows_upstream {
                    merge_source_specification(
                        &current.metadata,
                        &metadata,
                        current.snapshot_state.pinned(),
                    )?
                } else {
                    current.metadata.clone()
                };
                if !retain_catalog_specification
                    && !current
                        .snapshot_state
                        .pinned()
                        .contains(&ProviderModelField::Name)
                {
                    merged.name = metadata.name.clone();
                }
                merged.status = metadata.status.clone();
                merged.provider = metadata.provider.clone();
                merged.experimental = metadata.experimental.clone();
                merged.extensions = metadata.extensions.clone();
                let mut source_metadata = (!retain_catalog_specification
                    && incoming_has_specification)
                    .then(|| metadata.clone());
                // 仅发现 ID 时保留旧规格。目录不可用时仍接受原生正值；无目录时，
                // 即便 output 是唯一规格，明确撤销也必须更新恢复同步所用的来源。
                if !follows_upstream
                    && source.discovery_declares_output
                    && (source.native_output.is_some() || !retain_catalog_specification)
                {
                    let mut updated = current
                        .source_metadata
                        .clone()
                        .unwrap_or_else(|| metadata.clone());
                    updated.extensions.clone_from(&metadata.extensions);
                    set_output(&mut updated, source.native_output);
                    source_metadata = Some(updated);
                    if !current
                        .snapshot_state
                        .pinned()
                        .contains(&ProviderModelField::LimitOutput)
                    {
                        set_output(&mut merged, source.native_output);
                    }
                }
                let metadata_changed = merged != current.metadata;
                let source_metadata_changed = source_metadata
                    .as_ref()
                    .is_some_and(|source| current.source_metadata.as_ref() != Some(source));
                let snapshot_state = if !retain_catalog_specification && incoming_has_specification
                {
                    match &incoming_state {
                        SnapshotState::Imported { source, .. } => Some(SnapshotState::Imported {
                            source: source.clone(),
                            pinned: current.snapshot_state.pinned().clone(),
                        }),
                        _ => None,
                    }
                } else {
                    None
                };
                let snapshot_changed = snapshot_state
                    .as_ref()
                    .is_some_and(|state| state != &current.snapshot_state);
                let generated_thinking_level_map = (metadata_changed
                    && current.metadata.reasoning_efforts != merged.reasoning_efforts)
                    .then(|| {
                        let mut generated = generate_thinking_level_map(&merged);
                        super::thinking_map::hide_unwritable_generated_controls(
                            provider,
                            &merged,
                            &mut generated,
                        );
                        generated
                    });
                let specification = specification_diff(&current.metadata, &merged)?;
                if !specification.is_empty() {
                    summary.specification_updated += 1;
                    types.push(ModelChangeType::SpecificationUpdated);
                }
                if !types.is_empty() {
                    changes.push(change_item(
                        &model_id,
                        &merged,
                        Some(current),
                        ProviderModelPresence::Present,
                        current.selection_policy,
                        types,
                        specification,
                    ));
                }
                if current.presence != ProviderModelPresence::Present
                    || current.metadata.lifecycle_status() != metadata.lifecycle_status()
                    || current.metadata_source_provider_id != metadata_source_provider_id
                    || metadata_changed
                    || source_metadata_changed
                    || snapshot_changed
                {
                    reconciliation.updates.push(ProviderModelPresenceUpdate {
                        model_id,
                        expected_revision: current.revision,
                        snapshot_state,
                        metadata_source_provider_id,
                        presence: ProviderModelPresence::Present,
                        lifecycle_status: metadata.lifecycle_status().map(str::to_owned),
                        metadata: metadata_changed.then_some(merged),
                        source_metadata: source_metadata.filter(|_| source_metadata_changed),
                        generated_thinking_level_map,
                    });
                }
                continue;
            }
            summary.added += 1;
            let mut types = vec![ModelChangeType::Added];
            if metadata.status.as_deref() == Some("deprecated") {
                summary.deprecated += 1;
                types.push(ModelChangeType::Deprecated);
            }
            changes.push(change_item(
                &model_id,
                &metadata,
                None,
                ProviderModelPresence::Present,
                ProviderModelSelectionPolicy::Auto,
                types,
                vec![],
            ));
            let source_metadata =
                matches!(incoming_state, SnapshotState::Imported { .. }).then(|| metadata.clone());
            reconciliation.inserts.push(NewProviderModelRecord {
                provider_id: provider_id.to_string(),
                model_id,
                source_kind: ProviderModelSourceKind::Discovered,
                snapshot_state: incoming_state,
                source_metadata,
                metadata_source_provider_id: source.metadata_source_provider_id,
                presence: ProviderModelPresence::Present,
                selection_policy: ProviderModelSelectionPolicy::Auto,
                metadata,
            });
        }

        for current in existing
            .iter()
            .filter(|model| model.source_kind == ProviderModelSourceKind::Discovered)
        {
            if !seen_ids.contains(current.model_id.as_str())
                && current.presence != ProviderModelPresence::Missing
            {
                summary.missing += 1;
                changes.push(change_item(
                    &current.model_id,
                    &current.metadata,
                    Some(current),
                    ProviderModelPresence::Missing,
                    current.selection_policy,
                    vec![ModelChangeType::Missing],
                    vec![],
                ));
                reconciliation.updates.push(ProviderModelPresenceUpdate {
                    model_id: current.model_id.clone(),
                    expected_revision: current.revision,
                    snapshot_state: None,
                    metadata_source_provider_id: current.metadata_source_provider_id.clone(),
                    presence: ProviderModelPresence::Missing,
                    lifecycle_status: current.metadata.lifecycle_status().map(str::to_owned),
                    metadata: None,
                    source_metadata: None,
                    generated_thinking_level_map: None,
                });
            }
        }

        let latest_provider = self.get_provider(provider_id).await?;
        anyhow::ensure!(
            same_discovery_provider(provider, &latest_provider),
            AdminErrorKind::Conflict
                .plain("Provider changed while synchronizing discovered models")
        );
        let reconciled = !reconciliation.updates.is_empty() || !reconciliation.inserts.is_empty();
        summary.checked_at = checked_at();
        if !changes.is_empty() {
            let record = sync_record(provider, summary, !state.has_successful_sync, changes);
            summary.record_id = Some(record.id.clone());
            reconciliation.change_record = Some(record);
        }
        reconciliation.sync_summary = Some(summary.clone());
        let committed_record = reconciliation.change_record.clone();
        // 上游发现同步仅校验重算后的 Generated 行，保留历史 Overridden 行以防
        // 上游收窄 reasoning_efforts 时永久阻塞库存恢复。
        let validate_map =
            |model_id: &str,
             metadata: &ProviderModelMetadata,
             map: &[stravia_core::thinking::ThinkingLevelMapping]| {
                super::thinking_map::ensure_generated_thinking_map_representable(
                    provider, model_id, metadata, map,
                )
            };
        self.gw
            .storage
            .provider_models()
            .apply_reconciliation(provider_id, reconciliation, &validate_map)
            .await
            .map_err(|error| {
                // Core 的 CAS 失败还没有类型；仅在存储边界识别两条固定诊断，
                // 不把插件文案或其他上下文当作并发冲突。
                match error.to_string().as_str() {
                    "Provider changed while synchronizing discovered models"
                    | "Provider Model has changed while synchronizing discovered models" => error
                        .context(
                            AdminErrorKind::Conflict
                                .plain("Provider or model changed during discovery"),
                        ),
                    _ => error,
                }
            })?;
        if reconciled {
            self.gw.route_policy_state.clear_pricing();
            self.gw
                .reload_model_cache()
                .await
                .map_err(|error| error.context(crate::OperationCommitted))?;
        }
        if let Err(error) = self
            .gw
            .vendor_plugins
            .store
            .recovered(provider_id, "models")
            .await
        {
            summary.outcome = ModelChangeOutcome::PartialSuccess;
            tracing::warn!(provider_id, error = ?error, "model inventory committed but plugin recovery failed");
            summary.error = Some("Inventory saved; plugin recovery status could not be updated; check provider status".into());
            let had_committed_record = committed_record.is_some();
            let mut record = committed_record.unwrap_or_else(|| {
                sync_record(provider, summary, !state.has_successful_sync, vec![])
            });
            record.outcome = summary.outcome;
            record.error = summary.error.clone();
            if summary.record_id.is_none() {
                summary.record_id = Some(record.id.clone());
            }
            if let Err(storage_error) = self
                .gw
                .storage
                .provider_models()
                .save_sync_failure(provider_id, summary.clone(), record)
                .await
            {
                tracing::warn!(provider_id, error = ?storage_error, "postcommit model sync status could not be saved");
                if !had_committed_record {
                    summary.record_id = None;
                }
                summary.error = Some(format!(
                    "{}; postcommit status could not be saved",
                    summary.error.as_deref().unwrap_or("Inventory saved")
                ));
            }
        }
        Ok(())
    }

    async fn discover_provider_model_sources(
        &self,
        provider: &Provider,
        allow_retry: bool,
        operation_sink: Option<std::sync::Arc<dyn stravia_core::flight_recorder::OperationSink>>,
    ) -> anyhow::Result<(
        BTreeMap<String, DiscoveredModelSource>,
        tokio::sync::OwnedRwLockReadGuard<()>,
    )> {
        let discovered = super::model_discovery::discover_provider_models(
            self.gw,
            &provider.id,
            allow_retry,
            operation_sink,
        )
        .await?;
        // Hold the vendor publication fence until the single Provider Model
        // reconciliation has committed.
        let publication_guard = discovered.write_fence().await?;
        let mut catalog_sources = BTreeMap::new();
        let mut catalog_metadata_unavailable = false;
        if let Some(catalog_provider_id) = discovered
            .catalog_id
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                provider
                    .preset_key
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
            })
        {
            let scope = match self
                .gw
                .catalog_sync
                .provider_scope(catalog_provider_id)
                .await
            {
                Ok(scope) => Some(scope),
                Err(error)
                    if matches!(
                        error.downcast_ref::<stravia_core::provider_catalog::CatalogError>(),
                        Some(stravia_core::provider_catalog::CatalogError::ProviderNotFound { .. })
                    ) =>
                {
                    None
                }
                Err(error)
                    if matches!(
                        error.downcast_ref::<stravia_core::provider_catalog::CatalogError>(),
                        Some(stravia_core::provider_catalog::CatalogError::ScopeRefresh { .. })
                    ) =>
                {
                    // Discover already established the complete inventory. ADR-0073
                    // permits Canonical/bare metadata when optional scoped enrichment
                    // fails; this must not turn a valid upstream discovery into failure
                    // or mark the catalog refresh itself successful.
                    tracing::warn!(
                        provider_id = %provider.id,
                        "Provider Catalog metadata refresh failed; retaining discovered inventory and using Canonical or unregistered metadata"
                    );
                    catalog_metadata_unavailable = true;
                    None
                }
                Err(error) => return Err(error),
            };
            if let Some(scope) = scope {
                for source in scope.models {
                    let source_id = source
                        .metadata
                        .get("id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow::anyhow!("Provider Catalog Entry is missing id"))?;
                    catalog_sources.insert(normalize_model_id(source_id)?, source);
                }
            }
        }

        let mut sources = BTreeMap::new();
        let mut official_prices = OfficialPriceResolver::new(self.gw);
        for model in discovered.models {
            let model_id = normalize_model_id(&model.id)?;
            let discovery_declares_lifecycle = model.metadata.contains_key("status");
            let discovery_declares_output = stravia_vendor_sdk::declares_output(&model.metadata);
            let native_output = stravia_vendor_sdk::discovered_output(&model.metadata);
            let catalog_source = catalog_sources.remove(&model_id);
            let (template, metadata_source_provider_id, stamp) = match catalog_source {
                Some(source) => {
                    let provider_id = source.provider_id;
                    (
                        Some(source.metadata),
                        Some(provider_id.clone()),
                        SourceStamp::ProviderCatalog { provider_id },
                    )
                }
                None => match self
                    .gw
                    .provider_catalog
                    .canonical_model_matching_upstream_id(&model_id)
                    .await
                {
                    Some(template) => {
                        let canonical_id = canonical_template_id(&template)?;
                        (
                            Some(template),
                            None,
                            SourceStamp::Canonical {
                                model_id: canonical_id,
                            },
                        )
                    }
                    None => (None, None, SourceStamp::Discovery),
                },
            };
            let mut metadata = metadata_from_discovered_model(&model_id, model, template)?;
            let canonical_id = match &stamp {
                SourceStamp::Canonical { model_id } => Some(model_id.as_str()),
                _ => None,
            };
            let official_pricing_unavailable = official_prices
                .enrich(&model_id, &mut metadata, canonical_id)
                .await?;
            let snapshot_state = if metadata.has_specification() {
                SnapshotState::Imported {
                    source: stamp,
                    pinned: BTreeSet::new(),
                }
            } else {
                SnapshotState::Unregistered
            };
            sources.insert(
                model_id,
                DiscoveredModelSource {
                    metadata,
                    metadata_source_provider_id,
                    snapshot_state,
                    catalog_metadata_unavailable,
                    discovery_declares_lifecycle,
                    discovery_declares_output,
                    native_output,
                    official_pricing_unavailable,
                },
            );
        }
        Ok((sources, publication_guard))
    }
}

fn set_output(metadata: &mut ProviderModelMetadata, output: Option<u32>) {
    metadata.limit.get_or_insert_default().output = output;
    metadata.limit = metadata.registered_limit();
}

struct DiscoveredModelSource {
    discovery_declares_output: bool,
    native_output: Option<u32>,
    metadata: ProviderModelMetadata,
    metadata_source_provider_id: Option<String>,
    snapshot_state: SnapshotState,
    catalog_metadata_unavailable: bool,
    discovery_declares_lifecycle: bool,
    official_pricing_unavailable: bool,
}

fn canonical_template_id(template: &Value) -> anyhow::Result<String> {
    template
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("Canonical Model template is missing id"))
}

fn checked_at() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn empty_summary(source: ModelChangeSource) -> ProviderModelSyncSummary {
    ProviderModelSyncSummary {
        added: 0,
        missing: 0,
        restored: 0,
        deprecated: 0,
        checked_at: checked_at(),
        source,
        record_id: None,
        deprecation_cleared: 0,
        specification_updated: 0,
        outcome: ModelChangeOutcome::Success,
        error: None,
    }
}

fn safe_sync_error(error: &anyhow::Error) -> String {
    // Upstream diagnostics can contain arbitrary response bodies and credentials.
    // Persist only a bounded category, never plugin/network error text.
    for cause in error.chain() {
        if let Some(runtime) = cause.downcast_ref::<stravia_vendor_runtime::RuntimeError>() {
            match runtime {
                stravia_vendor_runtime::RuntimeError::Cancelled
                | stravia_vendor_runtime::RuntimeError::Plugin {
                    kind: stravia_vendor_sdk::ErrorKind::Cancelled,
                    ..
                } => return "Model discovery was cancelled".into(),
                stravia_vendor_runtime::RuntimeError::Plugin {
                    kind: stravia_vendor_sdk::ErrorKind::Auth,
                    ..
                } => return "Discovery could not authenticate; check provider credentials".into(),
                _ => {}
            }
        }
    }
    let text = error.to_string().to_ascii_lowercase();
    if error
        .downcast_ref::<AdminError>()
        .is_some_and(|e| e.kind == AdminErrorKind::Conflict)
    {
        "Provider or model changed during discovery; check current settings and sync again".into()
    } else if text.contains("empty")
        || text.contains("invalid")
        || text.contains("duplicate")
        || text.contains("pagination")
    {
        "Discovery did not return a complete valid inventory; previous inventory retained".into()
    } else if text.contains("credential") || text.contains("auth") {
        "Discovery could not authenticate; check provider credentials".into()
    } else if text.contains("cancel") {
        "Model discovery was cancelled".into()
    } else {
        "Model discovery or persistence failed; check provider settings and try again".into()
    }
}

/// 仅供服务端日志使用的脱敏失败分类：只提取宿主侧枚举、静态错误码与数据库错误类，
/// 绝不输出插件诊断文本、上游响应体、SQL 语句或凭据。
pub(crate) fn sync_failure_cause(error: &anyhow::Error) -> String {
    for cause in error.chain() {
        if let Some(runtime) = cause.downcast_ref::<stravia_vendor_runtime::RuntimeError>() {
            return match runtime.upstream_status() {
                Some(status) => format!("vendor:{runtime} (upstream_status={status})"),
                None => format!("vendor:{runtime}"),
            };
        }
        if let Some(sqlx_error) = cause.downcast_ref::<sqlx::Error>() {
            return match sqlx_error {
                sqlx::Error::Database(database) => match database.code() {
                    Some(code) => format!("database:{:?}:{code}", database.kind()),
                    None => format!("database:{:?}", database.kind()),
                },
                _ => "sqlx".to_owned(),
            };
        }
        if let Some(catalog) = cause.downcast_ref::<stravia_core::provider_catalog::CatalogError>()
        {
            return match catalog {
                stravia_core::provider_catalog::CatalogError::ScopeRefresh { .. } => {
                    "catalog:scope_refresh"
                }
                stravia_core::provider_catalog::CatalogError::ModelNotFound { .. } => {
                    "catalog:model_not_found"
                }
                stravia_core::provider_catalog::CatalogError::ProviderNotFound { .. } => {
                    "catalog:provider_not_found"
                }
                stravia_core::provider_catalog::CatalogError::ChannelNotFound { .. } => {
                    "catalog:channel_not_found"
                }
                stravia_core::provider_catalog::CatalogError::ChannelChanged { .. } => {
                    "catalog:channel_changed"
                }
            }
            .to_owned();
        }
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            return format!("io:{:?}", io.kind());
        }
        if let Some(code) = cause.downcast_ref::<AdminError>().and_then(|e| e.code)
            && !code.is_empty()
            && code
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
        {
            return format!("coded:{code}");
        }
    }
    for cause in error.chain() {
        if cause.downcast_ref::<ProviderModelSyncFailure>().is_some() {
            continue;
        }
        if cause
            .downcast_ref::<AdminError>()
            .is_some_and(|e| e.kind == AdminErrorKind::Conflict)
        {
            return "conflict".to_owned();
        }
        let text = cause.to_string().to_ascii_lowercase();
        if text.contains("pagination") {
            return "discovery:pagination".to_owned();
        }
        if text.contains("duplicate") {
            return "discovery:duplicate_model_id".to_owned();
        }
        if text.contains("no models") || text.contains("empty") {
            return "discovery:empty_inventory".to_owned();
        }
        if text.contains("invalid") {
            return "discovery:invalid_model".to_owned();
        }
        if text.contains("deadline") || text.contains("timed out") || text.contains("timeout") {
            return "discovery:timeout".to_owned();
        }
        if text.contains("credential") || text.contains("auth") {
            return "auth".to_owned();
        }
        if text.contains("cancel") {
            return "cancelled".to_owned();
        }
    }
    "internal".to_owned()
}

fn change_item(
    model_id: &str,
    metadata: &ProviderModelMetadata,
    before: Option<&stravia_core::provider_models::ProviderModelRecord>,
    presence: ProviderModelPresence,
    policy: ProviderModelSelectionPolicy,
    types: Vec<ModelChangeType>,
    specification: Vec<ModelSpecificationDiff>,
) -> ModelChangeItem {
    ModelChangeItem {
        model_id: model_id.into(),
        name: metadata.name.clone().unwrap_or_else(|| model_id.into()),
        types,
        specification,
        before_presence: before.map(|m| m.presence),
        after_presence: Some(presence),
        before_deprecated: before.map(|m| m.metadata.lifecycle_status() == Some("deprecated")),
        after_deprecated: Some(metadata.lifecycle_status() == Some("deprecated")),
        before_policy: before.map(|m| m.selection_policy),
        after_policy: Some(policy),
    }
}

fn sync_record(
    provider: &Provider,
    summary: &ProviderModelSyncSummary,
    initial_sync: bool,
    changes: Vec<ModelChangeItem>,
) -> ModelChangeRecord {
    ModelChangeRecord {
        id: stravia_runtime_contract::identifier::new_type_id(
            stravia_runtime_contract::identifier::prefix::PRV,
        ),
        provider_id: provider.id.clone(),
        provider_name: provider.name.clone(),
        provider_deleted: false,
        source: summary.source,
        checked_at: summary.checked_at.clone(),
        outcome: summary.outcome,
        initial_sync,
        changes,
        error: summary.error.clone(),
    }
}

fn manual_record(provider: &Provider, item: ModelChangeItem) -> ModelChangeRecord {
    sync_record(
        provider,
        &empty_summary(ModelChangeSource::ManualChange),
        false,
        vec![item],
    )
}

fn specification_diff(
    before: &ProviderModelMetadata,
    after: &ProviderModelMetadata,
) -> anyhow::Result<Vec<ModelSpecificationDiff>> {
    fn facts(metadata: &ProviderModelMetadata) -> anyhow::Result<[Value; 9]> {
        let modalities = metadata.declared_modalities();
        Ok([
            serde_json::to_value(&metadata.name)?,
            serde_json::to_value(metadata.registered_context())?,
            serde_json::to_value(metadata.registered_output())?,
            serde_json::to_value(modalities.as_ref().and_then(|m| m.input.as_ref()))?,
            serde_json::to_value(modalities.as_ref().and_then(|m| m.output.as_ref()))?,
            serde_json::to_value(&metadata.reasoning_efforts)?,
            serde_json::to_value(&metadata.cost)?,
            serde_json::to_value(&metadata.operations)?,
            serde_json::to_value(&metadata.features)?,
        ])
    }
    let before = facts(before)?;
    let after = facts(after)?;
    Ok([
        "display_name",
        "context",
        "limit.output",
        "input_modalities",
        "output_modalities",
        "reasoning_efforts",
        "price",
        "operations",
        "features",
    ]
    .into_iter()
    .zip(before.into_iter().zip(after))
    .filter_map(|(field, (before, after))| {
        (before != after).then(|| ModelSpecificationDiff {
            field: field.into(),
            before,
            after,
        })
    })
    .collect())
}

fn metadata_from_discovered_model(
    model_id: &str,
    mut model: stravia_vendor_sdk::DiscoveredModel,
    canonical: Option<Value>,
) -> anyhow::Result<ProviderModelMetadata> {
    if let Some(value) = model.metadata.get("cost")
        && (value.is_null()
            || !stravia_core::provider_catalog::has_model_prices(
                &stravia_core::provider_models::ModelCost::deserialize(value)?,
            ))
    {
        model.metadata.remove("cost");
    }
    let has_canonical = canonical.is_some();
    if has_canonical && model.display_name.trim() == model_id {
        model.metadata.remove("name");
    }
    let discovered_efforts_is_fallback = model
        .metadata
        .remove("reasoning_efforts_fallback")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    // 开关型厂商在发现期补齐的默认 ["none", "high"] 只是缺省值：若目录或规范模型
    // 已显式声明更细粒度的 reasoning_efforts，必须保留目录声明。
    if discovered_efforts_is_fallback
        && let Some(object) = canonical.as_ref().and_then(Value::as_object)
        && stravia_core::provider_catalog::source_reasoning_efforts(object)?.is_some()
    {
        model.metadata.remove("reasoning_efforts");
    }
    // 发现结果只覆盖实际声明的字段，不能用只有 context 的对象抹掉目录 output。
    let output = stravia_vendor_sdk::discovered_output(&model.metadata);
    let discovered = model
        .metadata
        .remove("limit")
        .filter(|v| !v.is_null())
        .map(serde_json::from_value::<stravia_core::provider_models::ModelLimit>)
        .transpose()?
        .unwrap_or_default();
    let context = model
        .metadata
        .get("context_window")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .or_else(|| discovered.registered_context());
    if context.is_some() || output.is_some() {
        let mut limits = serde_json::Map::new();
        if let Some(context) = context {
            limits.insert("context".into(), context.into());
        }
        if let Some(output) = output {
            limits.insert("output".into(), output.into());
        }
        model.metadata.insert("limit".into(), Value::Object(limits));
    }
    let mut object = serde_json::Map::from_iter(model.metadata);
    object.insert("schema_version".into(), 2.into());
    object.insert("id".into(), Value::String(model_id.to_owned()));
    let discovered_name = model.display_name.trim();
    if !has_canonical || discovered_name != model_id {
        object.insert("name".into(), Value::String(discovered_name.to_owned()));
    }
    if let Some(family) = model
        .family
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        object.insert("family".into(), Value::String(family));
    }
    if let Some(selector) = model
        .selector
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        object.insert("selector".into(), Value::String(selector));
    }
    let capabilities = model
        .capabilities
        .into_iter()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .collect::<BTreeSet<_>>();
    if !capabilities.is_empty() {
        object.insert(
            "capabilities".into(),
            Value::Array(capabilities.iter().cloned().map(Value::String).collect()),
        );
    }
    if capabilities.contains("image_input") {
        ensure_discovered_modality(&mut object, canonical.as_ref(), "input", "image")?;
    }
    if capabilities.contains("image_output") {
        ensure_discovered_modality(&mut object, canonical.as_ref(), "output", "image")?;
    }
    ProviderModelMetadata::from_discovery(model_id, canonical, Value::Object(object))
}

fn ensure_discovered_modality(
    metadata: &mut serde_json::Map<String, Value>,
    canonical: Option<&Value>,
    direction: &str,
    modality: &str,
) -> anyhow::Result<()> {
    // 能力标签只补充模态，不替代完整声明（包括显式空数组）。
    if metadata
        .get("modalities")
        .and_then(|m| m.get(direction))
        .is_some_and(|v| !v.is_null())
    {
        return Ok(());
    }
    let mut values = canonical
        .and_then(|c| c.get("modalities"))
        .and_then(|m| m.get(direction))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if values.iter().any(|value| value == modality) {
        return Ok(());
    }
    values.push(Value::String(modality.into()));
    let modalities = metadata
        .entry("modalities")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if modalities.is_null() {
        *modalities = Value::Object(serde_json::Map::new());
    }
    let modalities = modalities
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("Discovered Model modalities metadata must be an object"))?;
    modalities.insert(direction.into(), Value::Array(values));
    Ok(())
}

fn apply_provider_model_mutation(
    gw: &Gateway,
    mutation: ProviderModelMutation,
    provider: &Provider,
    model_id: &str,
) -> anyhow::Result<ProviderModelDetail> {
    match mutation {
        ProviderModelMutation::Applied(model) => {
            // The write committed: drop this Gateway's cached prices before
            // returning so the next selection sees the new values.
            gw.route_policy_state.clear_pricing();
            let mut detail = ProviderModelDetail::from_record(
                *model,
                provider_supports_web_search(gw, provider),
            );
            super::thinking_map::hide_unwritable_generated_controls(
                provider,
                &detail.metadata,
                &mut detail.thinking_level_map,
            );
            Ok(detail)
        }
        ProviderModelMutation::NotFound => Err(provider_model_not_found(&provider.id, model_id)),
        ProviderModelMutation::Conflict => Err(provider_model_conflict(&provider.id, model_id)),
    }
}

impl RouteModule<'_> {
    async fn ensure_cost_currency(&self, metadata: &ProviderModelMetadata) -> anyhow::Result<()> {
        let Some(cost) = &metadata.cost else {
            return Ok(());
        };
        if cost.custom_currency_fields.is_empty() {
            return Ok(());
        }
        let currency = self.gw.storage.money().custom_currency().await?;
        cost.validate_currency(currency.as_ref()).map_err(|error| {
            AdminErrorKind::Invalid.error(
                "PROVIDER_MODEL_CUSTOM_CURRENCY_REQUIRED",
                "Provider Model cost currency is invalid",
                serde_json::json!({ "error": error.to_string() }),
            )
        })
    }
}

fn invalid_changes(error: anyhow::Error) -> anyhow::Error {
    AdminErrorKind::Invalid.error(
        "PROVIDER_MODEL_INVALID_CHANGES",
        "Provider Model changes are invalid",
        serde_json::json!({ "error": error.to_string() }),
    )
}

fn invalid_restore_fields(fields: &[String]) -> anyhow::Error {
    AdminErrorKind::Invalid.error(
        "PROVIDER_MODEL_INVALID_CHANGES",
        "Provider Model restore fields are invalid",
        serde_json::json!({ "fields": fields }),
    )
}

fn provider_model_source_unavailable(provider_id: &str, model_id: &str) -> anyhow::Error {
    AdminErrorKind::Conflict.error(
        "PROVIDER_MODEL_SOURCE_UNAVAILABLE",
        "Provider Model has no synchronized source specification",
        serde_json::json!({ "provider_id": provider_id, "model_id": model_id }),
    )
}

fn provider_model_field_not_pinned(
    provider_id: &str,
    model_id: &str,
    fields: &[ProviderModelField],
) -> anyhow::Error {
    AdminErrorKind::Invalid.error(
        "PROVIDER_MODEL_FIELD_NOT_PINNED",
        "Provider Model fields are not pinned",
        serde_json::json!({
            "provider_id": provider_id,
            "model_id": model_id,
            "fields": fields.iter().map(|field| field.as_str()).collect::<Vec<_>>(),
        }),
    )
}

fn provider_model_not_found(provider_id: &str, model_id: &str) -> anyhow::Error {
    AdminErrorKind::NotFound.error(
        "PROVIDER_MODEL_NOT_FOUND",
        "Provider Model not found",
        serde_json::json!({ "provider_id": provider_id, "model_id": model_id }),
    )
}

fn provider_model_conflict(provider_id: &str, model_id: &str) -> anyhow::Error {
    AdminErrorKind::Conflict.error(
        "PROVIDER_MODEL_CONFLICT",
        "Provider Model has changed; reload it and retry",
        serde_json::json!({ "provider_id": provider_id, "model_id": model_id }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use stravia_vendor_runtime::RuntimeError;
    use stravia_vendor_sdk::ErrorKind;

    #[test]
    fn sync_failure_cause_redacts_secrets_and_extracts_nested_causes() {
        let upstream = anyhow::Error::new(RuntimeError::from_guest(
            ErrorKind::upstream_unknown(),
            "Authorization: Bearer sk-secret-token body".into(),
            Some(502),
        ));
        let wrapped = upstream.context(ProviderModelSyncFailure {
            conflict: false,
            summary: empty_summary(ModelChangeSource::AutomaticSync),
        });
        let cause = sync_failure_cause(&wrapped);
        assert_eq!(
            cause,
            "vendor:vendor upstream request failed (upstream_status=502)"
        );
        assert!(!cause.contains("sk-secret-token"));

        let auth = anyhow::Error::new(RuntimeError::from_guest(
            ErrorKind::Auth,
            "refresh_token=secret".into(),
            Some(401),
        ))
        .context("model discovery setup");
        assert_eq!(
            safe_sync_error(&auth),
            "Discovery could not authenticate; check provider credentials"
        );
        let auth_cause = sync_failure_cause(&auth);
        assert_eq!(
            auth_cause,
            "vendor:vendor authentication failed (upstream_status=401)"
        );
        assert!(!auth_cause.contains("secret"));

        let coded = AdminErrorKind::Invalid
            .error(
                "THINKING_CONTROL_UNREPRESENTABLE",
                "Target protocol cannot write this Target Thinking Control",
                serde_json::json!({ "provider_id": "p1", "model_id": "gpt-6.2-sol" }),
            )
            .context(ProviderModelSyncFailure {
                conflict: false,
                summary: empty_summary(ModelChangeSource::AutomaticSync),
            });
        assert_eq!(
            sync_failure_cause(&coded),
            "coded:THINKING_CONTROL_UNREPRESENTABLE"
        );
    }

    #[test]
    fn specification_diff_distinguishes_omitted_and_empty_directions() -> anyhow::Result<()> {
        let before = ProviderModelMetadata::from_discovery(
            "x",
            None,
            serde_json::json!({"modalities":{"input":[]}}),
        )?;
        let after = ProviderModelMetadata::from_discovery(
            "x",
            None,
            serde_json::json!({"modalities":{"output":[]}}),
        )?;
        let diff = specification_diff(&before, &after)?;
        assert_eq!(diff.len(), 2);
        assert_eq!(diff[0].field, "input_modalities");
        assert_eq!(diff[0].before, serde_json::json!([]));
        assert!(diff[0].after.is_null());
        assert_eq!(diff[1].field, "output_modalities");
        assert!(diff[1].before.is_null());
        assert_eq!(diff[1].after, serde_json::json!([]));
        Ok(())
    }

    #[test]
    fn discovered_operations_and_modalities_override_catalog_independently() -> anyhow::Result<()> {
        use stravia_core::provider_models::{DeclarationSource, ModelOperation};
        let catalog = serde_json::json!({
            "operations":["infer"],"features":["catalog_feature"],
            "modalities":{"input":["text"],"output":["text"]},
            "limit":{"context":4096,"output":1024}
        });
        let mut row = stravia_vendor_sdk::DiscoveredModel {
            id: "unknown-zy".into(),
            display_name: "unknown-zy".into(),
            family: None,
            selector: None,
            capabilities: vec!["image_input".into(), "future_tag".into()],
            metadata: BTreeMap::from([
                ("modalities".into(), serde_json::json!({"input":[]})),
                ("operations".into(), serde_json::json!([])),
                ("context_window".into(), 8192.into()),
            ]),
        };
        let merged = metadata_from_discovered_model(&row.id, row.clone(), Some(catalog.clone()))?;
        assert!(merged.operations.is_empty());
        assert_eq!(merged.provenance["operations"], DeclarationSource::Upstream);
        assert_eq!(merged.features, ["future_tag", "image_input"]);
        assert_eq!(
            merged.to_value()?["modalities"],
            serde_json::json!({"input":[],"output":["text"]})
        );
        assert_eq!(merged.registered_context(), Some(8192));
        assert_eq!(merged.registered_output(), Some(1024));
        row.metadata.clear();
        row.capabilities.push("image_output".into());
        let augmented = metadata_from_discovered_model(
            &row.id,
            row.clone(),
            Some(serde_json::json!({"modalities":{"input":["text","image"],"output":["text"]}})),
        )?;
        assert_eq!(
            augmented.to_value()?["modalities"],
            serde_json::json!({"input":["text","image"],"output":["text","image"]})
        );
        assert_eq!(
            augmented.provenance["modalities.input"],
            DeclarationSource::Catalog
        );
        row.capabilities.clear();
        let inherited = metadata_from_discovered_model(&row.id, row.clone(), Some(catalog))?;
        assert_eq!(inherited.operations, [ModelOperation::Infer]);
        assert_eq!(
            inherited.provenance["operations"],
            DeclarationSource::Catalog
        );
        let bare = metadata_from_discovered_model("unknown-zy", row, None)?;
        assert!(bare.operations.is_empty());
        assert!(bare.modalities.is_none());
        assert!(!bare.has_specification());
        Ok(())
    }

    #[test]
    fn discovered_explicit_null_status_and_zero_context_override_catalog_metadata() {
        let catalog = Some(serde_json::json!({
            "id": "gpt-image-2",
            "name": "GPT-Image-2",
            "status": "deprecated",
            "limit": { "context": 0 },
            "modalities": { "input": ["text", "image"], "output": ["image"] }
        }));
        let model = stravia_vendor_sdk::DiscoveredModel {
            id: "gpt-image-2".into(),
            display_name: "GPT Image 2".into(),
            family: Some("gpt-image".into()),
            selector: None,
            capabilities: vec!["media_image".into()],
            metadata: std::collections::BTreeMap::from([
                ("status".into(), Value::Null),
                (
                    "modalities".into(),
                    serde_json::json!({ "input": ["text", "image"], "output": ["image"] }),
                ),
            ]),
        };

        let merged = metadata_from_discovered_model("gpt-image-2", model, catalog).unwrap();
        assert_eq!(merged.status, None);
        assert_eq!(merged.limit, None);
        assert_eq!(merged.registered_context(), None);

        // 上游返回 context_window = 0 不应覆盖目录中有效的正数上下文窗口。
        let catalog_with_context = Some(serde_json::json!({
            "id": "gpt-5",
            "name": "GPT-5",
            "limit": { "context": 272_000, "output": 128_000 }
        }));
        let discovered_zero = stravia_vendor_sdk::DiscoveredModel {
            id: "gpt-5".into(),
            display_name: "GPT-5".into(),
            family: None,
            selector: None,
            capabilities: Vec::new(),
            metadata: std::collections::BTreeMap::from([(
                "context_window".into(),
                serde_json::json!(0),
            )]),
        };
        for (raw, expected) in [(0, 128_000), (-1, 128_000), (32_000, 32_000)] {
            let mut row = discovered_zero.clone();
            row.metadata
                .insert("limit".into(), serde_json::json!({"output":raw}));
            let merged =
                metadata_from_discovered_model("gpt-5", row, catalog_with_context.clone()).unwrap();
            assert_eq!(merged.registered_output(), Some(expected));
            assert_eq!(merged.registered_context(), Some(272_000));
        }
        let preserved =
            metadata_from_discovered_model("gpt-5", discovered_zero, catalog_with_context).unwrap();
        assert_eq!(preserved.registered_context(), Some(272_000));
    }
}
