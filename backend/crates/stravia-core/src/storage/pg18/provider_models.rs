use std::collections::{BTreeMap, HashMap};
use std::str::FromStr;

use anyhow::Context;
use async_trait::async_trait;
use rust_decimal::Decimal;

use super::{Connection, Pg18DomainStore, map_sqlx_error, parse_utc};
use crate::provider_models::{
    ModelChangePage, ModelChangeQuery, ModelChangeRecord, NewProviderModelRecord, PriceComponents,
    ProviderModelCostRule, ProviderModelCostRuleKind, ProviderModelCounts, ProviderModelMetadata,
    ProviderModelMutation, ProviderModelPresence, ProviderModelPresenceUpdate,
    ProviderModelReconciliation, ProviderModelRecord, ProviderModelRestore,
    ProviderModelSelectionPolicy, ProviderModelSourceKind, ProviderModelStateGroup,
    ProviderModelSyncState, ProviderModelSyncSummary, RestoreProviderModel, SnapshotState,
    count_provider_models,
};
use crate::storage::traits::ProviderModelStore;

#[derive(sqlx::FromRow)]
struct ProviderModelRow {
    vendor: Option<String>,
    provider_id: String,
    model_id: String,
    source_kind: String,
    snapshot_state: String,
    source_metadata_json: Option<String>,
    metadata_source_provider_id: Option<String>,
    presence: String,
    selection_policy: String,
    metadata_json: String,
    revision: i64,
    created_at: chrono::DateTime<chrono::Utc>,
    updated_at: chrono::DateTime<chrono::Utc>,
}

#[derive(sqlx::FromRow)]
struct CostRuleRow {
    provider_id: String,
    model_id: String,
    rule_index: i32,
    rule_kind: String,
    threshold_tokens: i64,
    cost_input: Option<Decimal>,
    cost_output: Option<Decimal>,
    cost_cache_read: Option<Decimal>,
    cost_cache_write: Option<Decimal>,
}

#[async_trait]
impl ProviderModelStore for Pg18DomainStore {
    async fn list_for_provider(
        &self,
        provider_id: &str,
    ) -> anyhow::Result<Vec<ProviderModelRecord>> {
        let mut conn = self
            .pool
            .primary()
            .acquire()
            .await
            .map_err(map_sqlx_error)?;
        let rows = sqlx::query_as::<_, ProviderModelRow>(
    r#"SELECT provider_id, model_id, source_kind, snapshot_state::text AS snapshot_state, source_metadata_json::text AS source_metadata_json, metadata_source_provider_id,
              presence, selection_policy, metadata_json::text AS metadata_json,
              (SELECT vendor FROM providers WHERE id = provider_models.provider_id) AS vendor,
              revision, created_at, updated_at
       FROM provider_models
       WHERE provider_id = $1
       ORDER BY LOWER(COALESCE(name, model_id)), model_id"#,
            )
            .bind(provider_id)
            .fetch_all(&mut *conn)
            .await.map_err(map_sqlx_error)?;
        let rules = load_rules_for_provider(&mut conn, provider_id).await?;
        rows.into_iter()
            .map(|row| {
                let cost_rules = rules.get(&row.model_id).cloned().unwrap_or_default();
                decode_record(row, cost_rules)
            })
            .collect()
    }

    async fn route_model_specs(
        &self,
        targets: &std::collections::HashSet<(String, String)>,
    ) -> anyhow::Result<HashMap<(String, String), ProviderModelRecord>> {
        let rows = sqlx::query_as::<_, ProviderModelRow>(
            r#"WITH wanted(p, m) AS (
                   SELECT value->>0, value->>1 FROM jsonb_array_elements($1::jsonb)
               )
               SELECT provider_id, model_id, source_kind, snapshot_state::text AS snapshot_state, source_metadata_json::text AS source_metadata_json,
                      (SELECT vendor FROM providers WHERE id = provider_models.provider_id) AS vendor,
                      metadata_source_provider_id, presence, selection_policy, metadata_json::text AS metadata_json,
                      revision, created_at, updated_at
               FROM provider_models
               WHERE (provider_id, model_id) IN (SELECT p, m FROM wanted)
                  OR provider_id IN (SELECT p FROM wanted WHERE NOT EXISTS (
                      SELECT 1 FROM provider_models WHERE provider_id = p AND model_id = m
                  ))"#,
        )
        .bind(serde_json::to_string(targets)?)
        .fetch_all(self.pool.primary())
        .await.map_err(map_sqlx_error)?;
        crate::provider_models::ModelIndex::project_rows(
            targets,
            rows,
            |row| (&row.provider_id, &row.model_id),
            |row| decode_record(row, Vec::new()),
        )
    }

    async fn count_by_provider(&self) -> anyhow::Result<HashMap<String, ProviderModelCounts>> {
        let mut conn = self
            .pool
            .primary()
            .acquire()
            .await
            .map_err(map_sqlx_error)?;
        let rows = sqlx::query_as::<
            _,
            (
                String,
                String,
                String,
                Option<String>,
                String,
                Option<String>,
                Option<String>,
                Option<String>,
                i64,
            ),
        >(
            r#"SELECT provider_id,
                      source_kind,
                      presence,
                      lifecycle_status,
                      selection_policy,
                      CASE WHEN (selection_policy = 'force_enabled'
                                 OR (selection_policy = 'auto'
                                     AND (source_kind = 'manual' OR presence = 'present')
                                     AND (lifecycle_status IS NULL OR lifecycle_status != 'deprecated')))
                                AND jsonb_typeof(metadata_json->'modalities'->'output') = 'array'
                           THEN (metadata_json->'modalities'->'output')::text
                      END AS output_modalities,
                      CASE WHEN (selection_policy = 'force_enabled'
                                 OR (selection_policy = 'auto'
                                     AND (source_kind = 'manual' OR presence = 'present')
                                     AND (lifecycle_status IS NULL OR lifecycle_status != 'deprecated')))
                                AND jsonb_typeof(metadata_json->'capabilities') = 'array'
                           THEN (metadata_json->'capabilities')::text
                      END AS capabilities,
                      CASE WHEN (selection_policy = 'force_enabled'
                                 OR (selection_policy = 'auto'
                                     AND (source_kind = 'manual' OR presence = 'present')
                                     AND (lifecycle_status IS NULL OR lifecycle_status != 'deprecated')))
                           THEN CASE WHEN jsonb_typeof(metadata_json->'operations') = 'array'
                                     THEN (metadata_json->'operations')::text
                                     WHEN jsonb_typeof(metadata_json->'schema_version') = 'number'
                                          AND metadata_json->'schema_version' >= '2'::jsonb
                                     THEN '[]' END
                      END AS operations,
                      COUNT(*)
               FROM provider_models
               GROUP BY provider_id, source_kind, presence, lifecycle_status, selection_policy, output_modalities, capabilities, operations"#,
        )
        .fetch_all(&mut *conn)
        .await.map_err(map_sqlx_error)?;
        count_provider_models(rows.into_iter().map(
            |(
                provider_id,
                source_kind,
                presence,
                lifecycle_status,
                selection_policy,
                output_modalities,
                capabilities,
                operations,
                count,
            )| {
                ProviderModelStateGroup {
                    provider_id,
                    source_kind,
                    presence,
                    lifecycle_status,
                    selection_policy,
                    output_modalities,
                    capabilities,
                    operations,
                    count,
                }
            },
        ))
    }

    async fn available_model_ids_by_provider(
        &self,
    ) -> anyhow::Result<HashMap<String, std::collections::HashSet<String>>> {
        let rows: Vec<(String, String, String, String, String, Option<String>)> = sqlx::query_as(
            "SELECT provider_id, model_id, selection_policy, source_kind, presence, lifecycle_status FROM provider_models",
        ).fetch_all(self.pool.primary()).await.map_err(map_sqlx_error)?;
        let mut ids = HashMap::<String, std::collections::HashSet<String>>::new();
        for (provider_id, model_id, policy, source, presence, lifecycle) in rows {
            if crate::provider_models::effective_availability(
                ProviderModelSelectionPolicy::from_str(&policy)?,
                ProviderModelSourceKind::from_str(&source)?,
                ProviderModelPresence::from_str(&presence)?,
                lifecycle.as_deref(),
            ) {
                ids.entry(provider_id).or_default().insert(model_id);
            }
        }
        Ok(ids)
    }

    async fn get(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> anyhow::Result<Option<ProviderModelRecord>> {
        let mut conn = self
            .pool
            .primary()
            .acquire()
            .await
            .map_err(map_sqlx_error)?;
        get_record(&mut conn, provider_id, model_id).await
    }

    async fn apply_reconciliation(
        &self,
        provider_id: &str,
        reconciliation: ProviderModelReconciliation,
        validate_map: &crate::provider_models::ProviderModelThinkingMapValidator<'_>,
    ) -> anyhow::Result<()> {
        let refresh_maps = reconciliation
            .updates
            .iter()
            .any(|update| update.generated_thinking_level_map.is_some());
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let provider = super::providers::lock_provider(&mut tx, provider_id).await?;
        if refresh_maps {
            super::routes::lock_bound_routes(&mut tx, provider_id).await?;
        }
        if let Some(expected) = &reconciliation.expected_provider {
            anyhow::ensure!(
                provider.as_ref().is_some_and(|provider| {
                    crate::provider_models::same_discovery_provider(provider, expected)
                }),
                "Provider changed while synchronizing discovered models"
            );
        }
        for (model_id, revision) in &reconciliation.expected_revisions {
            let current = sqlx::query_scalar::<_, i64>(
                "SELECT revision FROM provider_models WHERE provider_id = $1 AND model_id = $2 FOR UPDATE"
            ).bind(provider_id).bind(model_id).fetch_optional(&mut *tx).await.map_err(map_sqlx_error)?;
            anyhow::ensure!(
                current == Some(*revision),
                "Provider Model has changed while synchronizing discovered models"
            );
        }
        let has_writes = !reconciliation.updates.is_empty() || !reconciliation.inserts.is_empty();
        for update in &reconciliation.updates {
            let revision = sqlx::query_scalar::<_, i64>(
        "SELECT revision FROM provider_models WHERE provider_id = $1 AND model_id = $2 AND source_kind = 'discovered' FOR UPDATE",
                    )
                    .bind(provider_id)
                    .bind(&update.model_id)
                    .fetch_optional(&mut *tx)
                    .await.map_err(map_sqlx_error)?;
            anyhow::ensure!(
                revision == Some(update.expected_revision),
                "Provider Model has changed while synchronizing discovered models"
            );
        }
        for input in &reconciliation.inserts {
            let exists = sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM provider_models WHERE provider_id = $1 AND model_id = $2",
            )
            .bind(provider_id)
            .bind(&input.model_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;
            anyhow::ensure!(
                exists == 0,
                "Provider Model has changed while synchronizing discovered models"
            );
        }
        for update in reconciliation.updates {
            apply_discovered_metadata_update(&mut tx, provider_id, &update).await?;
            if let Some(generated) = update.generated_thinking_level_map.as_deref() {
                let metadata = update
                    .metadata
                    .as_ref()
                    .context("Provider Model thinking map update is missing metadata")?;
                super::routes::refresh_generated_target_maps(
                    &mut tx,
                    provider_id,
                    &update.model_id,
                    metadata,
                    generated,
                    validate_map,
                )
                .await?;
            }
        }
        for input in reconciliation.inserts {
            insert_record(&mut tx, input).await?;
        }
        if let Some(summary) = reconciliation.sync_summary {
            save_summary(&mut tx, provider_id, &summary, true).await?;
        }
        if let Some(record) = reconciliation.change_record {
            insert_change(&mut tx, &record).await?;
        }
        // Presence/metadata changes alter model resolution and prices; notify
        // other replicas in the same commit. An empty reconciliation writes
        // nothing and must not publish a spurious epoch.
        if has_writes {
            bump_config_epoch(&mut tx).await?;
        }
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(())
    }

    async fn create(
        &self,
        input: NewProviderModelRecord,
        change_record: Option<ModelChangeRecord>,
    ) -> anyhow::Result<ProviderModelMutation> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        sqlx::query("SELECT id FROM providers WHERE id = $1 FOR UPDATE")
            .bind(&input.provider_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;
        let exists = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM provider_models WHERE provider_id = $1 AND model_id = $2",
        )
        .bind(&input.provider_id)
        .bind(&input.model_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_sqlx_error)?
            > 0;
        if exists {
            return Ok(ProviderModelMutation::Conflict);
        }
        let provider_id = input.provider_id.clone();
        let model_id = input.model_id.clone();
        insert_record(&mut tx, input).await?;
        if let Some(change) = change_record {
            insert_change(&mut tx, &change).await?;
        }
        bump_config_epoch(&mut tx).await?;
        let record = get_record(&mut tx, &provider_id, &model_id)
            .await?
            .context("created Provider Model not found")?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(ProviderModelMutation::Applied(Box::new(record)))
    }

    async fn update_metadata(
        &self,
        provider_id: &str,
        model_id: &str,
        metadata: ProviderModelMetadata,
        snapshot_state: SnapshotState,
        expected_revision: i64,
    ) -> anyhow::Result<ProviderModelMutation> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let updated = update_record_metadata(
            &mut tx,
            provider_id,
            model_id,
            &metadata,
            &snapshot_state,
            expected_revision,
        )
        .await?;
        if !updated {
            let exists = model_exists(&mut tx, provider_id, model_id).await?;
            return Ok(if exists {
                ProviderModelMutation::Conflict
            } else {
                ProviderModelMutation::NotFound
            });
        }
        replace_cost_rules(&mut tx, provider_id, model_id, &metadata.cost_rules()).await?;
        bump_config_epoch(&mut tx).await?;
        let record = get_record(&mut tx, provider_id, model_id)
            .await?
            .context("updated Provider Model not found")?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(ProviderModelMutation::Applied(Box::new(record)))
    }

    async fn restore(
        &self,
        provider_id: &str,
        model_id: &str,
        input: RestoreProviderModel,
        validate_map: &crate::provider_models::ProviderModelThinkingMapValidator<'_>,
        before_commit: &(dyn Fn() -> anyhow::Result<()> + Send + Sync),
    ) -> anyhow::Result<ProviderModelRestore> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        sqlx::query("SELECT id FROM providers WHERE id=$1 FOR UPDATE")
            .bind(provider_id)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;
        super::routes::lock_bound_routes(&mut tx, provider_id).await?;
        // Every Provider Model writer takes this row lock before touching cost
        // rules, so the locked read serializes the revision check.
        let revision = sqlx::query_scalar::<_, i64>(
            "SELECT revision FROM provider_models WHERE provider_id = $1 AND model_id = $2 FOR UPDATE",
        )
        .bind(provider_id)
        .bind(model_id)
        .fetch_optional(&mut *tx)
        .await.map_err(map_sqlx_error)?;
        let Some(revision) = revision else {
            return Ok(ProviderModelRestore::NotFound);
        };
        if revision != input.expected_revision {
            return Ok(ProviderModelRestore::Conflict);
        }
        let updated = update_record_metadata(
            &mut tx,
            provider_id,
            model_id,
            &input.metadata,
            &input.snapshot_state,
            input.expected_revision,
        )
        .await?;
        anyhow::ensure!(updated, "Provider Model changed during restore");
        replace_cost_rules(&mut tx, provider_id, model_id, &input.metadata.cost_rules()).await?;
        if let Some(generated) = input.generated_thinking_level_map.as_deref() {
            super::routes::refresh_generated_target_maps(
                &mut tx,
                provider_id,
                model_id,
                &input.metadata,
                generated,
                validate_map,
            )
            .await?;
        }
        bump_config_epoch(&mut tx).await?;
        // Prepare the full return snapshot inside the transaction: no fallible
        // reads happen after commit.
        let model = get_record(&mut tx, provider_id, model_id)
            .await?
            .context("restored Provider Model not found")?;
        let active_routes = super::routes::load_routes(&mut tx, true).await?;
        before_commit()?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(ProviderModelRestore::Applied {
            model: Box::new(model),
            active_routes,
        })
    }

    async fn update_selection_policy(
        &self,
        provider_id: &str,
        model_id: &str,
        policy: ProviderModelSelectionPolicy,
        expected_revision: i64,
        change_record: Option<ModelChangeRecord>,
    ) -> anyhow::Result<ProviderModelMutation> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        sqlx::query("SELECT revision FROM provider_models WHERE provider_id = $1 AND model_id = $2 FOR UPDATE")
            .bind(provider_id).bind(model_id).fetch_optional(&mut *tx).await.map_err(map_sqlx_error)?;
        if let Some(record) = get_record(&mut tx, provider_id, model_id).await? {
            if record.revision != expected_revision {
                return Ok(ProviderModelMutation::Conflict);
            }
            if record.selection_policy == policy {
                return Ok(ProviderModelMutation::Applied(Box::new(record)));
            }
        } else {
            return Ok(ProviderModelMutation::NotFound);
        }
        let result = sqlx::query(
            r#"UPDATE provider_models
       SET selection_policy = $1, revision = revision + 1, updated_at = NOW()
       WHERE provider_id = $2 AND model_id = $3 AND revision = $4"#,
        )
        .bind(policy.as_str())
        .bind(provider_id)
        .bind(model_id)
        .bind(expected_revision)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        if result.rows_affected() == 0 {
            return Ok(
                if get_record(&mut tx, provider_id, model_id).await?.is_some() {
                    ProviderModelMutation::Conflict
                } else {
                    ProviderModelMutation::NotFound
                },
            );
        }
        // Selection policy gates whether the resolved model may serve traffic;
        // publish the change atomically with the write it accompanies.
        bump_config_epoch(&mut tx).await?;
        if let Some(change) = change_record {
            insert_change(&mut tx, &change).await?;
        }
        let record = get_record(&mut tx, provider_id, model_id)
            .await?
            .context("updated Provider Model not found")?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(ProviderModelMutation::Applied(Box::new(record)))
    }

    async fn sync_state(&self, provider_id: &str) -> anyhow::Result<ProviderModelSyncState> {
        load_sync_state(
            &mut *self
                .pool
                .primary()
                .acquire()
                .await
                .map_err(map_sqlx_error)?,
            provider_id,
        )
        .await
    }

    async fn list_sync_states(
        &self,
        provider_ids: &[String],
    ) -> anyhow::Result<HashMap<String, ProviderModelSyncState>> {
        let mut states = HashMap::with_capacity(provider_ids.len());
        if provider_ids.is_empty() {
            return Ok(states);
        }
        let rows:Vec<(String,bool,bool,Option<String>)> = sqlx::query_as("SELECT provider_id, automatic_sync, has_successful_sync, last_check::text FROM provider_model_sync_state WHERE provider_id = ANY($1)").bind(provider_ids).fetch_all(self.pool.primary()).await.map_err(map_sqlx_error)?;
        for (provider_id, automatic_sync, has_successful_sync, last_check) in rows {
            states.insert(
                provider_id,
                ProviderModelSyncState {
                    automatic_sync,
                    has_successful_sync,
                    last_check: last_check
                        .map(|json| serde_json::from_str(&json))
                        .transpose()?,
                    ..Default::default()
                },
            );
        }
        Ok(states)
    }

    async fn set_automatic_sync(
        &self,
        provider_id: &str,
        enabled: bool,
    ) -> anyhow::Result<ProviderModelSyncState> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        sqlx::query("INSERT INTO provider_model_sync_state (provider_id, automatic_sync) VALUES ($1, $2) ON CONFLICT(provider_id) DO UPDATE SET automatic_sync = excluded.automatic_sync")
            .bind(provider_id).bind(enabled).execute(&mut *tx).await.map_err(map_sqlx_error)?;
        let state = load_sync_state(&mut tx, provider_id).await?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(state)
    }

    async fn save_sync_failure(
        &self,
        provider_id: &str,
        summary: ProviderModelSyncSummary,
        mut record: ModelChangeRecord,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        if sqlx::query_scalar::<_, String>("SELECT id FROM providers WHERE id = $1 FOR UPDATE")
            .bind(provider_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_sqlx_error)?
            .is_some()
        {
            save_summary(&mut tx, provider_id, &summary, false).await?;
        }
        if let Some(json) = sqlx::query_scalar::<_, String>(
            "SELECT record_json::text FROM model_changes WHERE id = $1 FOR UPDATE",
        )
        .bind(&record.id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx_error)?
        {
            let mut existing: ModelChangeRecord = serde_json::from_str(&json)?;
            existing.outcome = record.outcome;
            existing.error = record.error;
            record = existing;
            sqlx::query("UPDATE model_changes SET record_json = $1::text::jsonb, change_types=$3 WHERE id = $2")
                .bind(serde_json::to_string(&record)?)
                .bind(&record.id).bind(change_types(&record))
                .execute(&mut *tx)
                .await.map_err(map_sqlx_error)?;
        } else {
            insert_change(&mut tx, &record).await?;
        }
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(())
    }

    async fn list_changes(&self, query: ModelChangeQuery) -> anyhow::Result<ModelChangePage> {
        let cursor = crate::storage::model_changes::cursor(&query)?;
        let limit = query.limit.unwrap_or(25).clamp(1, 100);
        // 仅追加实际过滤条件，避免可空参数的 OR 使 generic plan 无法使用 GIN。
        let mut sql=sqlx::QueryBuilder::<sqlx::Postgres>::new(
            "SELECT c.record_json::text, NOT EXISTS(SELECT 1 FROM providers p WHERE p.id=c.provider_id)
             FROM model_changes c WHERE c.checked_at >= ");
        sql.push_bind(parse_utc(&crate::storage::model_changes::cutoff())?);
        if let Some(provider) = query.provider_id {
            sql.push(" AND c.provider_id=").push_bind(provider);
        }
        if let Some(source) = query.source {
            sql.push(" AND c.source=").push_bind(source.as_str());
        }
        if let Some((time, id)) = cursor {
            sql.push(" AND (c.checked_at,c.id)<(")
                .push_bind(parse_utc(&time)?)
                .push(",")
                .push_bind(id)
                .push(")");
        }
        if let Some(kind) = query.change_type {
            sql.push(" AND c.change_types @> ARRAY[")
                .push_bind(kind.as_str())
                .push("]");
        }
        if let Some(q) = query.q {
            let pattern = format!(
                "%{}%",
                q.to_lowercase()
                    .replace('!', "!!")
                    .replace('%', "!%")
                    .replace('_', "!_")
            );
            sql.push(" AND c.search_text LIKE ")
                .push_bind(pattern)
                .push(" ESCAPE '!'");
        }
        sql.push(" ORDER BY c.checked_at DESC,c.id DESC LIMIT ")
            .push_bind((limit + 1) as i64);
        let rows: Vec<(String, bool)> = sql
            .build_query_as()
            .fetch_all(self.pool.primary())
            .await
            .map_err(map_sqlx_error)?;
        let records = rows
            .into_iter()
            .map(|(json, deleted)| {
                let mut record: ModelChangeRecord = serde_json::from_str(&json)?;
                record.provider_deleted = deleted;
                Ok(record)
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        crate::storage::model_changes::page(records, limit)
    }

    async fn get_change(&self, id: &str) -> anyhow::Result<Option<ModelChangeRecord>> {
        let row = sqlx::query_as::<_, (String, bool)>("SELECT c.record_json::text, NOT EXISTS(SELECT 1 FROM providers p WHERE p.id = c.provider_id) FROM model_changes c WHERE c.id = $1 AND c.checked_at >= $2")
            .bind(id).bind(parse_utc(&crate::storage::model_changes::cutoff())?).fetch_optional(self.pool.primary()).await.map_err(map_sqlx_error)?;
        row.map(|(json, deleted)| {
            let mut record: ModelChangeRecord = serde_json::from_str(&json)?;
            record.provider_deleted = deleted;
            Ok(record)
        })
        .transpose()
    }

    async fn prune_changes(&self, before: &str) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM model_changes WHERE checked_at < $1")
            .bind(parse_utc(before)?)
            .execute(self.pool.primary())
            .await
            .map_err(map_sqlx_error)?;
        Ok(())
    }

    async fn delete_manual(&self, provider_id: &str, model_id: &str) -> anyhow::Result<bool> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let result = sqlx::query(
    "DELETE FROM provider_models WHERE provider_id = $1 AND model_id = $2 AND source_kind = 'manual'",
            )
            .bind(provider_id)
            .bind(model_id)
            .execute(&mut *tx)
            .await.map_err(map_sqlx_error)?;
        let deleted = result.rows_affected() == 1;
        if deleted {
            // Removing a manual record changes loose resolution results;
            // other replicas must reload together with this commit.
            bump_config_epoch(&mut tx).await?;
        }
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(deleted)
    }
}

async fn load_sync_state(
    connection: &mut Connection,
    provider_id: &str,
) -> anyhow::Result<ProviderModelSyncState> {
    let row = sqlx::query_as::<_, (bool, bool, Option<String>)>("SELECT automatic_sync, has_successful_sync, last_check::text FROM provider_model_sync_state WHERE provider_id = $1")
        .bind(provider_id).fetch_optional(connection).await.map_err(map_sqlx_error)?;
    let Some((automatic_sync, has_successful_sync, last_check)) = row else {
        return Ok(Default::default());
    };
    Ok(ProviderModelSyncState {
        automatic_sync,
        has_successful_sync,
        last_check: last_check
            .map(|json| serde_json::from_str(&json))
            .transpose()?,
        ..Default::default()
    })
}

async fn save_summary(
    tx: &mut Connection,
    provider_id: &str,
    summary: &ProviderModelSyncSummary,
    success: bool,
) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO provider_model_sync_state (provider_id, last_check, has_successful_sync) VALUES ($1, $2::text::jsonb, $3) ON CONFLICT(provider_id) DO UPDATE SET last_check = excluded.last_check, has_successful_sync = provider_model_sync_state.has_successful_sync OR excluded.has_successful_sync")
        .bind(provider_id).bind(serde_json::to_string(summary)?).bind(success).execute(&mut *tx).await.map_err(map_sqlx_error)?;
    Ok(())
}

pub(super) async fn insert_change(
    tx: &mut Connection,
    record: &ModelChangeRecord,
) -> anyhow::Result<()> {
    // v1 的调用者会持有显式 ID 用于同步失败补写；未分配 ID 时由 PG 生成，JSON 与主键一致。
    let search = record
        .changes
        .iter()
        .filter(|i| !i.types.is_empty())
        .flat_map(|i| [i.name.to_lowercase(), i.model_id.to_lowercase()])
        .collect::<Vec<_>>()
        .join("\n");
    sqlx::query("WITH change_id AS (SELECT COALESCE(NULLIF($1::text,''),uuidv7()::text) AS id)
    INSERT INTO model_changes (id, provider_id, checked_at, source, record_json, change_types, search_text)
    SELECT id,$2,$3,$4,jsonb_set($5::jsonb,'{id}',to_jsonb(id)),$6,$7 FROM change_id")
    .bind(&record.id).bind(&record.provider_id).bind(parse_utc(&record.checked_at)?).bind(record.source.as_str())
    .bind(sqlx::types::Json(record)).bind(change_types(record)).bind(search).execute(&mut *tx).await.map_err(map_sqlx_error)?;
    Ok(())
}

fn change_types(record: &ModelChangeRecord) -> Vec<&'static str> {
    let mut types = record
        .changes
        .iter()
        .flat_map(|i| i.types.iter().map(|t| t.as_str()))
        .collect::<Vec<_>>();
    if record.error.is_some() {
        types.push("sync_failed");
    }
    types.sort_unstable();
    types.dedup();
    types
}

#[cfg(test)]
#[tokio::test]
#[ignore = "pg18"]
async fn get_record_preserves_missing_empty_and_ordered_nullable_rules() -> anyhow::Result<()> {
    let db = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let mut conn = db.pool().primary().acquire().await?;
    sqlx::query("INSERT INTO providers(id,name,vendor,protocol,base_url,api_key) VALUES ('p','P','sample','openai','https://example.invalid','')").execute(&mut *conn).await?;
    assert!(get_record(&mut conn, "p", "m").await?.is_none());
    sqlx::query("INSERT INTO provider_models(provider_id,model_id,source_kind,presence,metadata_json) VALUES ('p','m','manual','present','{}')").execute(&mut *conn).await?;
    assert!(
        get_record(&mut conn, "p", "m")
            .await?
            .unwrap()
            .cost_rules
            .is_empty()
    );
    sqlx::query("INSERT INTO provider_model_cost_rules(provider_id,model_id,rule_index,rule_kind,threshold_tokens,cost_input,cost_output) VALUES ('p','m',1,'tier',200,2,NULL),('p','m',0,'tier',100,NULL,1)").execute(&mut *conn).await?;
    let rules = get_record(&mut conn, "p", "m").await?.unwrap().cost_rules;
    assert_eq!(
        rules
            .iter()
            .map(|r| (
                r.rule_index,
                r.threshold_tokens,
                r.prices.input,
                r.prices.output
            ))
            .collect::<Vec<_>>(),
        [
            (0, 100, None, Some(Decimal::ONE)),
            (1, 200, Some(Decimal::from(2)), None)
        ]
    );
    drop(conn);
    db.cleanup().await
}

async fn get_record(
    conn: &mut Connection,
    provider_id: &str,
    model_id: &str,
) -> anyhow::Result<Option<ProviderModelRecord>> {
    // 模型与费率必须来自同一条主库语句的 MVCC 快照，不能在两次读取之间混入改价。
    use sqlx::{FromRow, Row};
    let rows = sqlx::query(
        r#"SELECT m.provider_id, m.model_id, m.source_kind, m.snapshot_state::text AS snapshot_state,
                  m.source_metadata_json::text AS source_metadata_json, m.metadata_source_provider_id,
                  m.presence, m.selection_policy, m.metadata_json::text AS metadata_json,
                  p.vendor, m.revision, m.created_at, m.updated_at,
                  r.rule_index, r.rule_kind, r.threshold_tokens, r.cost_input, r.cost_output,
                  r.cost_cache_read, r.cost_cache_write
           FROM provider_models m
           LEFT JOIN providers p ON p.id = m.provider_id
           LEFT JOIN provider_model_cost_rules r USING (provider_id, model_id)
           WHERE m.provider_id = $1 AND m.model_id = $2
           ORDER BY r.rule_index"#,
    )
    .bind(provider_id)
    .bind(model_id)
    .fetch_all(&mut *conn)
    .await.map_err(map_sqlx_error)?;
    let Some(first) = rows.first() else {
        return Ok(None);
    };
    let row = ProviderModelRow::from_row(first)?;
    let mut rules = Vec::new();
    for rule in &rows {
        if rule.try_get::<Option<i32>, _>("rule_index")?.is_some() {
            rules.push(decode_rule(CostRuleRow::from_row(rule)?)?);
        }
    }
    decode_record(row, rules).map(Some)
}

async fn load_rules_for_provider(
    conn: &mut Connection,
    provider_id: &str,
) -> anyhow::Result<BTreeMap<String, Vec<ProviderModelCostRule>>> {
    let rows = sqlx::query_as::<_, CostRuleRow>(
        r#"SELECT provider_id, model_id, rule_index, rule_kind, threshold_tokens,
                  cost_input, cost_output, cost_cache_read,
                  cost_cache_write
           FROM provider_model_cost_rules
           WHERE provider_id = $1
           ORDER BY model_id, rule_index"#,
    )
    .bind(provider_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(map_sqlx_error)?;
    let mut rules = BTreeMap::<String, Vec<ProviderModelCostRule>>::new();
    for row in rows {
        let model_id = row.model_id.clone();
        rules.entry(model_id).or_default().push(decode_rule(row)?);
    }
    Ok(rules)
}

fn decode_record(
    row: ProviderModelRow,
    cost_rules: Vec<ProviderModelCostRule>,
) -> anyhow::Result<ProviderModelRecord> {
    Ok(ProviderModelRecord {
        provider_id: row.provider_id,
        model_id: row.model_id,
        source_kind: ProviderModelSourceKind::from_str(&row.source_kind)?,
        snapshot_state: serde_json::from_str(&row.snapshot_state)
            .context("decode Provider Model snapshot state")?,
        source_metadata: row
            .source_metadata_json
            .map(|json| {
                serde_json::from_str(&json).context("decode Provider Model source metadata")
            })
            .transpose()?,
        metadata_source_provider_id: row.metadata_source_provider_id,
        presence: ProviderModelPresence::from_str(&row.presence)?,
        selection_policy: ProviderModelSelectionPolicy::from_str(&row.selection_policy)?,
        metadata: serde_json::from_str(&row.metadata_json)
            .context("decode Provider Model metadata")?,
        revision: row.revision,
        created_at: row.created_at.to_rfc3339(),
        updated_at: row.updated_at.to_rfc3339(),
        cost_rules,
    }
    .with_legacy_discovered_output(row.vendor.as_deref()))
}

fn decode_rule(row: CostRuleRow) -> anyhow::Result<ProviderModelCostRule> {
    let _ = row.provider_id;
    Ok(ProviderModelCostRule {
        rule_index: i64::from(row.rule_index),
        kind: ProviderModelCostRuleKind::from_str(&row.rule_kind)?,
        threshold_tokens: u64::try_from(row.threshold_tokens)
            .context("negative Provider Model cost threshold")?,
        prices: PriceComponents {
            input: row.cost_input,
            output: row.cost_output,
            cache_read: row.cost_cache_read,
            cache_write: row.cost_cache_write,
        },
    })
}

async fn apply_discovered_metadata_update(
    tx: &mut Connection,
    provider_id: &str,
    update: &ProviderModelPresenceUpdate,
) -> anyhow::Result<()> {
    let (metadata_json, source_metadata_json, snapshot_state) =
        sqlx::query_as::<_, (String, Option<String>, String)>(
            "SELECT metadata_json::text, source_metadata_json::text, snapshot_state::text FROM provider_models \
             WHERE provider_id = $1 AND model_id = $2 AND source_kind = 'discovered'",
        )
        .bind(provider_id)
        .bind(&update.model_id)
        .fetch_optional(&mut *tx)
        .await.map_err(map_sqlx_error)?
        .context("Provider Model disappeared during reconciliation")?;
    let mut metadata = match &update.metadata {
        Some(updated) => updated.clone(),
        None => serde_json::from_str(&metadata_json)
            .context("decode Provider Model metadata during reconciliation")?,
    };
    metadata.status = update.lifecycle_status.clone();
    let source_metadata_json = match &update.source_metadata {
        Some(source) => Some(serde_json::to_string(source)?),
        None => source_metadata_json,
    };
    let snapshot_state = match &update.snapshot_state {
        Some(state) => serde_json::to_string(state)?,
        None => snapshot_state,
    };
    let limit = metadata.limit.as_ref();
    let prices = metadata.cost.as_ref().map(|cost| &cost.prices);
    let result = sqlx::query(
        r#"UPDATE provider_models SET
               presence = $1, lifecycle_status = $2, name = $3, family = $4, open_weights = $5, limit_context = $6, cost_input = $7, cost_output = $8, cost_cache_read = $9,
               cost_cache_write = $10, metadata_json = $11::jsonb, source_metadata_json = COALESCE($12::jsonb, source_metadata_json), snapshot_state = $13::jsonb, metadata_source_provider_id = $14, revision = revision + 1, updated_at = NOW()
           WHERE provider_id = $15 AND model_id = $16 AND source_kind = 'discovered' AND revision = $17"#,
    )
    .bind(update.presence.as_str())
    .bind(metadata.lifecycle_status())
    .bind(&metadata.name)
    .bind(&metadata.family)
    .bind(metadata.open_weights)
    .bind(limit.and_then(|limit| to_i64(limit.context)).transpose()?)
    .bind(prices.and_then(|prices| prices.input))
    .bind(prices.and_then(|prices| prices.output))
    .bind(prices.and_then(|prices| prices.cache_read))
    .bind(prices.and_then(|prices| prices.cache_write))
    .bind(serde_json::to_string(&metadata)?)
    .bind(source_metadata_json)
    .bind(snapshot_state)
    .bind(&update.metadata_source_provider_id)
    .bind(provider_id)
    .bind(&update.model_id)
    .bind(update.expected_revision)
    .execute(&mut *tx)
    .await.map_err(map_sqlx_error)?;
    anyhow::ensure!(
        result.rows_affected() == 1,
        "Provider Model has changed while synchronizing discovered models"
    );
    replace_cost_rules(tx, provider_id, &update.model_id, &metadata.cost_rules()).await
}

pub(super) async fn insert_record(
    tx: &mut Connection,
    input: NewProviderModelRecord,
) -> anyhow::Result<()> {
    if input.source_kind == ProviderModelSourceKind::Manual
        && input.snapshot_state == SnapshotState::Local
    {
        input.metadata.validate_manual_limits()?;
    }
    let metadata_json = serde_json::to_string(&input.metadata)?;
    let limit = input.metadata.limit.as_ref();
    let prices = input.metadata.cost.as_ref().map(|cost| &cost.prices);
    sqlx::query(
        r#"INSERT INTO provider_models (
               provider_id, model_id, source_kind, snapshot_state, source_metadata_json, metadata_source_provider_id,
               presence, lifecycle_status, selection_policy, name, family,
               open_weights, limit_context, cost_input, cost_output, cost_cache_read, cost_cache_write,
               metadata_json
           ) VALUES ($1, $2, $3, $4::jsonb, $5::jsonb, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18::jsonb)"#,
    )
    .bind(&input.provider_id)
    .bind(&input.model_id)
    .bind(input.source_kind.as_str())
    .bind(serde_json::to_string(&input.snapshot_state)?)
    .bind(
        input
            .source_metadata
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?,
    )
    .bind(&input.metadata_source_provider_id)
    .bind(input.presence.as_str())
    .bind(input.metadata.lifecycle_status())
    .bind(input.selection_policy.as_str())
    .bind(&input.metadata.name)
    .bind(&input.metadata.family)
    .bind(input.metadata.open_weights)
    .bind(limit.and_then(|limit| to_i64(limit.context)).transpose()?)
    .bind(prices.and_then(|prices| prices.input))
    .bind(prices.and_then(|prices| prices.output))
    .bind(prices.and_then(|prices| prices.cache_read))
    .bind(prices.and_then(|prices| prices.cache_write))
    .bind(metadata_json)
    .execute(&mut *tx)
    .await.map_err(map_sqlx_error)?;
    replace_cost_rules(
        tx,
        &input.provider_id,
        &input.model_id,
        &input.metadata.cost_rules(),
    )
    .await
}

async fn update_record_metadata(
    tx: &mut Connection,
    provider_id: &str,
    model_id: &str,
    metadata: &ProviderModelMetadata,
    snapshot_state: &SnapshotState,
    expected_revision: i64,
) -> anyhow::Result<bool> {
    if *snapshot_state == SnapshotState::Local {
        metadata.validate_manual_limits()?;
    }
    let limit = metadata.limit.as_ref();
    let prices = metadata.cost.as_ref().map(|cost| &cost.prices);
    let result = sqlx::query(
        r#"UPDATE provider_models SET
               lifecycle_status = $1, name = $2, family = $3, open_weights = $4, limit_context = $5, cost_input = $6, cost_output = $7, cost_cache_read = $8,
               cost_cache_write = $9, metadata_json = $10::jsonb, snapshot_state = $11::jsonb, revision = revision + 1, updated_at = NOW()
           WHERE provider_id = $12 AND model_id = $13 AND revision = $14"#,
    )
    .bind(metadata.lifecycle_status())
    .bind(&metadata.name)
    .bind(&metadata.family)
    .bind(metadata.open_weights)
    .bind(limit.and_then(|limit| to_i64(limit.context)).transpose()?)
    .bind(prices.and_then(|prices| prices.input))
    .bind(prices.and_then(|prices| prices.output))
    .bind(prices.and_then(|prices| prices.cache_read))
    .bind(prices.and_then(|prices| prices.cache_write))
    .bind(serde_json::to_string(metadata)?)
    .bind(serde_json::to_string(snapshot_state)?)
    .bind(provider_id)
    .bind(model_id)
    .bind(expected_revision)
    .execute(&mut *tx)
    .await.map_err(map_sqlx_error)?;
    Ok(result.rows_affected() == 1)
}

async fn replace_cost_rules(
    tx: &mut Connection,
    provider_id: &str,
    model_id: &str,
    rules: &[ProviderModelCostRule],
) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM provider_model_cost_rules WHERE provider_id = $1 AND model_id = $2")
        .bind(provider_id)
        .bind(model_id)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
    for rule in rules {
        sqlx::query(
            r#"INSERT INTO provider_model_cost_rules (
                   provider_id, model_id, rule_index, rule_kind, threshold_tokens,
                   cost_input, cost_output, cost_cache_read, cost_cache_write
               ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)"#,
        )
        .bind(provider_id)
        .bind(model_id)
        .bind(i32::try_from(rule.rule_index).context("cost rule index exceeds database range")?)
        .bind(rule.kind.as_str())
        .bind(
            i64::try_from(rule.threshold_tokens)
                .context("cost threshold exceeds database range")?,
        )
        .bind(rule.prices.input)
        .bind(rule.prices.output)
        .bind(rule.prices.cache_read)
        .bind(rule.prices.cache_write)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
    }
    Ok(())
}

async fn model_exists(
    tx: &mut Connection,
    provider_id: &str,
    model_id: &str,
) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM provider_models WHERE provider_id = $1 AND model_id = $2",
    )
    .bind(provider_id)
    .bind(model_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(map_sqlx_error)?
        > 0)
}

/// 持有 epoch 行锁直至整笔配置提交；解析与溢出行为与其他后端一致。
pub(super) async fn bump_config_epoch(tx: &mut Connection) -> anyhow::Result<()> {
    sqlx::query(
        r#"INSERT INTO settings (name, value, updated_at)
           VALUES ($1, '0', CURRENT_TIMESTAMP)
           ON CONFLICT (name) DO NOTHING"#,
    )
    .bind(crate::storage::CONFIG_EPOCH_KEY)
    .execute(&mut *tx)
    .await
    .map_err(map_sqlx_error)?;
    let value: String = sqlx::query_scalar("SELECT value FROM settings WHERE name = $1 FOR UPDATE")
        .bind(crate::storage::CONFIG_EPOCH_KEY)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
    let next_epoch = value
        .parse::<i64>()
        .unwrap_or(0)
        .checked_add(1)
        .context("config epoch overflow")?;
    sqlx::query("UPDATE settings SET value = $1, updated_at = CURRENT_TIMESTAMP WHERE name = $2 RETURNING pg_notify($2, '')")
        .bind(next_epoch.to_string())
        .bind(crate::storage::CONFIG_EPOCH_KEY)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
    super::routing_availability::publish_availability_changed(tx).await?;
    Ok(())
}

fn to_i64(value: Option<u64>) -> Option<anyhow::Result<i64>> {
    value.map(|value| {
        i64::try_from(value).context("Provider Model token limit exceeds database range")
    })
}
