use std::collections::{BTreeMap, HashMap};
use std::str::FromStr;

use anyhow::Context;
use async_trait::async_trait;
use rust_decimal::Decimal;
use sqlx::{PgConnection, Postgres, Transaction};

use super::PostgresStorage;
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
    created_at: String,
    updated_at: String,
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
impl ProviderModelStore for PostgresStorage {
    async fn list_for_provider(
        &self,
        provider_id: &str,
    ) -> anyhow::Result<Vec<ProviderModelRecord>> {
        let mut conn = self.pool.acquire().await?;
        let rows = sqlx::query_as::<_, ProviderModelRow>(
    r#"SELECT provider_id, model_id, source_kind, snapshot_state::text AS snapshot_state, source_metadata_json::text AS source_metadata_json, metadata_source_provider_id,
              presence, selection_policy, metadata_json::text AS metadata_json,
              (SELECT vendor FROM providers WHERE id = provider_models.provider_id) AS vendor,
              revision, created_at::text AS created_at, updated_at::text AS updated_at
       FROM provider_models
       WHERE provider_id = $1
       ORDER BY LOWER(COALESCE(name, model_id)), model_id"#,
            )
            .bind(provider_id)
            .fetch_all(&mut *conn)
            .await?;
        let rules = load_rules_for_provider(&mut conn, provider_id).await?;
        rows.into_iter()
            .map(|row| {
                let cost_rules = rules.get(&row.model_id).cloned().unwrap_or_default();
                decode_record(row, cost_rules)
            })
            .collect()
    }

    async fn route_model_metadata(
        &self,
        targets: &std::collections::HashSet<(String, String)>,
    ) -> anyhow::Result<HashMap<(String, String), ProviderModelMetadata>> {
        let rows = sqlx::query_as::<_, ProviderModelRow>(
            r#"WITH wanted(p, m) AS (
                   SELECT value->>0, value->>1 FROM jsonb_array_elements($1::jsonb)
               )
               SELECT provider_id, model_id, source_kind, snapshot_state::text AS snapshot_state, source_metadata_json::text AS source_metadata_json,
                      (SELECT vendor FROM providers WHERE id = provider_models.provider_id) AS vendor,
                      metadata_source_provider_id, presence, selection_policy, metadata_json::text AS metadata_json,
                      revision, created_at::text AS created_at, updated_at::text AS updated_at
               FROM provider_models
               WHERE (provider_id, model_id) IN (SELECT p, m FROM wanted)
                  OR provider_id IN (SELECT p FROM wanted WHERE NOT EXISTS (
                      SELECT 1 FROM provider_models WHERE provider_id = p AND model_id = m
                  ))"#,
        )
        .bind(serde_json::to_string(targets)?)
        .fetch_all(&self.pool)
        .await?;
        crate::provider_models::ModelIndex::project_rows(
            targets,
            rows,
            |row| (&row.provider_id, &row.model_id),
            |row| Ok(decode_record(row, Vec::new())?.metadata),
        )
    }

    async fn count_by_provider(&self) -> anyhow::Result<HashMap<String, ProviderModelCounts>> {
        let mut conn = self.pool.acquire().await?;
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
                      COUNT(*)
               FROM provider_models
               GROUP BY provider_id, source_kind, presence, lifecycle_status, selection_policy, output_modalities, capabilities"#,
        )
        .fetch_all(&mut *conn)
        .await?;
        count_provider_models(rows.into_iter().map(
            |(
                provider_id,
                source_kind,
                presence,
                lifecycle_status,
                selection_policy,
                output_modalities,
                capabilities,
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
        ).fetch_all(&self.pool).await?;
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
        let mut conn = self.pool.acquire().await?;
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
        let mut tx = self.pool.begin().await?;
        if refresh_maps {
            // 与 restore 相同的锁序：先冻结 Route 写集合，再锁 Provider Model 行，
            // 让 Generated Mapping 的重算覆盖等待期间新绑定的 Target。
            sqlx::query("LOCK TABLE models, model_backends IN SHARE ROW EXCLUSIVE MODE")
                .execute(&mut *tx)
                .await?;
        }
        let provider = sqlx::query_as::<_, crate::db::models::Provider>(sqlx::AssertSqlSafe(
            super::bootstrap::provider_select(Some("WHERE id = $1 FOR UPDATE")),
        ))
        .bind(provider_id)
        .fetch_optional(&mut *tx)
        .await?;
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
            ).bind(provider_id).bind(model_id).fetch_optional(&mut *tx).await?;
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
                    .await?;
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
            .await?;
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
        tx.commit().await?;
        Ok(())
    }

    async fn create(
        &self,
        input: NewProviderModelRecord,
        change_record: Option<ModelChangeRecord>,
    ) -> anyhow::Result<ProviderModelMutation> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT id FROM providers WHERE id = $1 FOR UPDATE")
            .bind(&input.provider_id)
            .fetch_optional(&mut *tx)
            .await?;
        let exists = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM provider_models WHERE provider_id = $1 AND model_id = $2",
        )
        .bind(&input.provider_id)
        .bind(&input.model_id)
        .fetch_one(&mut *tx)
        .await?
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
        tx.commit().await?;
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
        let mut tx = self.pool.begin().await?;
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
        tx.commit().await?;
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
        let mut tx = self.pool.begin().await?;
        // 先冻结 Route 写集合，才能覆盖等待期间新绑定的 Target，并让
        // 返回的完整快照处于同一写入边界。锁序与 RouteStore::put 一致。
        sqlx::query("LOCK TABLE models, model_backends IN SHARE ROW EXCLUSIVE MODE")
            .execute(&mut *tx)
            .await?;
        // Every Provider Model writer takes this row lock before touching cost
        // rules, so the locked read serializes the revision check.
        let revision = sqlx::query_scalar::<_, i64>(
            "SELECT revision FROM provider_models WHERE provider_id = $1 AND model_id = $2 FOR UPDATE",
        )
        .bind(provider_id)
        .bind(model_id)
        .fetch_optional(&mut *tx)
        .await?;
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
        tx.commit().await?;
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
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT revision FROM provider_models WHERE provider_id = $1 AND model_id = $2 FOR UPDATE")
            .bind(provider_id).bind(model_id).fetch_optional(&mut *tx).await?;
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
        .await?;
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
        tx.commit().await?;
        Ok(ProviderModelMutation::Applied(Box::new(record)))
    }

    async fn sync_state(&self, provider_id: &str) -> anyhow::Result<ProviderModelSyncState> {
        load_sync_state(&mut *self.pool.acquire().await?, provider_id).await
    }

    async fn list_sync_states(
        &self,
        provider_ids: &[String],
    ) -> anyhow::Result<HashMap<String, ProviderModelSyncState>> {
        let mut states = HashMap::with_capacity(provider_ids.len());
        if provider_ids.is_empty() {
            return Ok(states);
        }
        let mut connection = self.pool.acquire().await?;
        for chunk in provider_ids.chunks(400) {
            let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new(
                "SELECT provider_id, automatic_sync, has_successful_sync, last_check \
                 FROM provider_model_sync_state WHERE provider_id IN (",
            );
            let mut separated = query.separated(", ");
            for id in chunk {
                separated.push_bind(id);
            }
            separated.push_unseparated(")");
            let rows: Vec<(String, bool, bool, Option<String>)> =
                query.build_query_as().fetch_all(&mut *connection).await?;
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
        }
        Ok(states)
    }

    async fn set_automatic_sync(
        &self,
        provider_id: &str,
        enabled: bool,
    ) -> anyhow::Result<ProviderModelSyncState> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("INSERT INTO provider_model_sync_state (provider_id, automatic_sync) VALUES ($1, $2) ON CONFLICT(provider_id) DO UPDATE SET automatic_sync = excluded.automatic_sync")
            .bind(provider_id).bind(enabled).execute(&mut *tx).await?;
        let state = load_sync_state(&mut tx, provider_id).await?;
        tx.commit().await?;
        Ok(state)
    }

    async fn save_sync_failure(
        &self,
        provider_id: &str,
        summary: ProviderModelSyncSummary,
        mut record: ModelChangeRecord,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        if sqlx::query_scalar::<_, String>("SELECT id FROM providers WHERE id = $1 FOR UPDATE")
            .bind(provider_id)
            .fetch_optional(&mut *tx)
            .await?
            .is_some()
        {
            save_summary(&mut tx, provider_id, &summary, false).await?;
        }
        if let Some(json) = sqlx::query_scalar::<_, String>(
            "SELECT record_json FROM model_changes WHERE id = $1 FOR UPDATE",
        )
        .bind(&record.id)
        .fetch_optional(&mut *tx)
        .await?
        {
            let mut existing: ModelChangeRecord = serde_json::from_str(&json)?;
            existing.outcome = record.outcome;
            existing.error = record.error;
            record = existing;
            sqlx::query("UPDATE model_changes SET record_json = $1 WHERE id = $2")
                .bind(serde_json::to_string(&record)?)
                .bind(&record.id)
                .execute(&mut *tx)
                .await?;
        } else {
            insert_change(&mut tx, &record).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn list_changes(&self, query: ModelChangeQuery) -> anyhow::Result<ModelChangePage> {
        let cursor = crate::storage::model_changes::cursor(&query)?;
        let limit = query.limit.unwrap_or(25).clamp(1, 100);
        let mut builder = sqlx::QueryBuilder::<Postgres>::new(
            "SELECT c.record_json, NOT EXISTS(SELECT 1 FROM providers p WHERE p.id = c.provider_id) AS deleted FROM model_changes c WHERE c.checked_at >= ",
        );
        builder.push_bind(crate::storage::model_changes::cutoff());
        if let Some(id) = query.provider_id {
            builder.push(" AND c.provider_id = ").push_bind(id);
        }
        if let Some(source) = query.source {
            builder.push(" AND c.source = ").push_bind(source.as_str());
        }
        if let Some((time, id)) = cursor {
            builder
                .push(" AND (c.checked_at, c.id) < (")
                .push_bind(time)
                .push(", ")
                .push_bind(id)
                .push(")");
        }
        if let Some(kind) = query.change_type {
            let kind = kind.as_str();
            builder.push(" AND (EXISTS(SELECT 1 FROM model_change_items item WHERE item.record_id = c.id AND item.change_type = ").push_bind(kind).push(")");
            if kind == "sync_failed" {
                builder.push(" OR c.record_json::jsonb->>'error' IS NOT NULL");
            }
            builder.push(")");
        }
        if let Some(q) = query.q {
            let q = q.to_lowercase();
            builder.push(" AND EXISTS(SELECT 1 FROM model_change_items item WHERE item.record_id = c.id AND (strpos(item.name_key, ").push_bind(q.clone())
                .push(") > 0 OR strpos(item.model_id_key, ").push_bind(q).push(") > 0))");
        }
        builder
            .push(" ORDER BY c.checked_at DESC, c.id DESC LIMIT ")
            .push_bind((limit + 1) as i64);
        let rows: Vec<(String, bool)> = builder.build_query_as().fetch_all(&self.pool).await?;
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
        let row = sqlx::query_as::<_, (String, bool)>("SELECT c.record_json, NOT EXISTS(SELECT 1 FROM providers p WHERE p.id = c.provider_id) FROM model_changes c WHERE c.id = $1 AND c.checked_at >= $2")
            .bind(id).bind(crate::storage::model_changes::cutoff()).fetch_optional(&self.pool).await?;
        row.map(|(json, deleted)| {
            let mut record: ModelChangeRecord = serde_json::from_str(&json)?;
            record.provider_deleted = deleted;
            Ok(record)
        })
        .transpose()
    }

    async fn prune_changes(&self, before: &str) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM model_changes WHERE checked_at < $1")
            .bind(before)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn delete_manual(&self, provider_id: &str, model_id: &str) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin().await?;
        let result = sqlx::query(
    "DELETE FROM provider_models WHERE provider_id = $1 AND model_id = $2 AND source_kind = 'manual'",
            )
            .bind(provider_id)
            .bind(model_id)
            .execute(&mut *tx)
            .await?;
        let deleted = result.rows_affected() == 1;
        if deleted {
            // Removing a manual record changes loose resolution results;
            // other replicas must reload together with this commit.
            bump_config_epoch(&mut tx).await?;
        }
        tx.commit().await?;
        Ok(deleted)
    }
}

async fn load_sync_state(
    connection: &mut PgConnection<'_>,
    provider_id: &str,
) -> anyhow::Result<ProviderModelSyncState> {
    let row = sqlx::query_as::<_, (bool, bool, Option<String>)>("SELECT automatic_sync, has_successful_sync, last_check FROM provider_model_sync_state WHERE provider_id = $1")
        .bind(provider_id).fetch_optional(connection).await?;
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
    tx: &mut Transaction<'_, Postgres>,
    provider_id: &str,
    summary: &ProviderModelSyncSummary,
    success: bool,
) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO provider_model_sync_state (provider_id, last_check, has_successful_sync) VALUES ($1, $2, $3) ON CONFLICT(provider_id) DO UPDATE SET last_check = excluded.last_check, has_successful_sync = provider_model_sync_state.has_successful_sync OR excluded.has_successful_sync")
        .bind(provider_id).bind(serde_json::to_string(summary)?).bind(success).execute(&mut **tx).await?;
    Ok(())
}

pub(super) async fn insert_change(
    tx: &mut Transaction<'_, Postgres>,
    record: &ModelChangeRecord,
) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO model_changes (id, provider_id, checked_at, source, record_json) VALUES ($1, $2, $3, $4, $5)")
    .bind(&record.id)
    .bind(&record.provider_id)
    .bind(&record.checked_at)
    .bind(record.source.as_str())
    .bind(serde_json::to_string(record)?)
    .execute(&mut **tx).await?;
    for item in &record.changes {
        let name_key = item.name.to_lowercase();
        let model_id_key = item.model_id.to_lowercase();
        for kind in &item.types {
            sqlx::query("INSERT INTO model_change_items (record_id, name_key, model_id_key, change_type) VALUES ($1, $2, $3, $4)")
            .bind(&record.id)
            .bind(&name_key)
            .bind(&model_id_key)
            .bind(kind.as_str())
            .execute(&mut **tx).await?;
        }
    }
    Ok(())
}

async fn get_record(
    conn: &mut PgConnection<'_>,
    provider_id: &str,
    model_id: &str,
) -> anyhow::Result<Option<ProviderModelRecord>> {
    let row = sqlx::query_as::<_, ProviderModelRow>(
        r#"SELECT provider_id, model_id, source_kind, snapshot_state::text AS snapshot_state, source_metadata_json::text AS source_metadata_json, metadata_source_provider_id,
                  presence, selection_policy, metadata_json::text AS metadata_json,
                  (SELECT vendor FROM providers WHERE id = provider_models.provider_id) AS vendor,
                  revision, created_at::text AS created_at, updated_at::text AS updated_at
           FROM provider_models
           WHERE provider_id = $1 AND model_id = $2"#,
    )
    .bind(provider_id)
    .bind(model_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let rules = load_rules_for_model(conn, provider_id, model_id).await?;
    decode_record(row, rules).map(Some)
}

async fn load_rules_for_provider(
    conn: &mut PgConnection<'_>,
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
    .await?;
    let mut rules = BTreeMap::<String, Vec<ProviderModelCostRule>>::new();
    for row in rows {
        let model_id = row.model_id.clone();
        rules.entry(model_id).or_default().push(decode_rule(row)?);
    }
    Ok(rules)
}

async fn load_rules_for_model(
    conn: &mut PgConnection<'_>,
    provider_id: &str,
    model_id: &str,
) -> anyhow::Result<Vec<ProviderModelCostRule>> {
    sqlx::query_as::<_, CostRuleRow>(
        r#"SELECT provider_id, model_id, rule_index, rule_kind, threshold_tokens,
                  cost_input, cost_output, cost_cache_read,
                  cost_cache_write
           FROM provider_model_cost_rules
           WHERE provider_id = $1 AND model_id = $2
           ORDER BY rule_index"#,
    )
    .bind(provider_id)
    .bind(model_id)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(decode_rule)
    .collect()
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
        created_at: row.created_at,
        updated_at: row.updated_at,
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
    tx: &mut Transaction<'_, Postgres>,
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
        .fetch_optional(&mut **tx)
        .await?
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
    .execute(&mut **tx)
    .await?;
    anyhow::ensure!(
        result.rows_affected() == 1,
        "Provider Model has changed while synchronizing discovered models"
    );
    replace_cost_rules(tx, provider_id, &update.model_id, &metadata.cost_rules()).await
}

pub(super) async fn insert_record(
    tx: &mut Transaction<'_, Postgres>,
    input: NewProviderModelRecord,
) -> anyhow::Result<()> {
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
    .execute(&mut **tx)
    .await?;
    replace_cost_rules(
        tx,
        &input.provider_id,
        &input.model_id,
        &input.metadata.cost_rules(),
    )
    .await
}

async fn update_record_metadata(
    tx: &mut Transaction<'_, Postgres>,
    provider_id: &str,
    model_id: &str,
    metadata: &ProviderModelMetadata,
    snapshot_state: &SnapshotState,
    expected_revision: i64,
) -> anyhow::Result<bool> {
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
    .execute(&mut **tx)
    .await?;
    Ok(result.rows_affected() == 1)
}

async fn replace_cost_rules(
    tx: &mut Transaction<'_, Postgres>,
    provider_id: &str,
    model_id: &str,
    rules: &[ProviderModelCostRule],
) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM provider_model_cost_rules WHERE provider_id = $1 AND model_id = $2")
        .bind(provider_id)
        .bind(model_id)
        .execute(&mut **tx)
        .await?;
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
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

async fn model_exists(
    tx: &mut Transaction<'_, Postgres>,
    provider_id: &str,
    model_id: &str,
) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM provider_models WHERE provider_id = $1 AND model_id = $2",
    )
    .bind(provider_id)
    .bind(model_id)
    .fetch_one(&mut **tx)
    .await?
        > 0)
}

/// 持有 epoch 行锁直至整笔配置提交；解析与溢出行为与其他后端一致。
pub(super) async fn bump_config_epoch(tx: &mut Transaction<'_, Postgres>) -> anyhow::Result<()> {
    sqlx::query(
        r#"INSERT INTO settings (name, value, updated_at)
           VALUES ($1, '0', CURRENT_TIMESTAMP)
           ON CONFLICT (name) DO NOTHING"#,
    )
    .bind(crate::storage::CONFIG_EPOCH_KEY)
    .execute(&mut **tx)
    .await?;
    let value: String = sqlx::query_scalar("SELECT value FROM settings WHERE name = $1 FOR UPDATE")
        .bind(crate::storage::CONFIG_EPOCH_KEY)
        .fetch_one(&mut **tx)
        .await?;
    let next_epoch = value
        .parse::<i64>()
        .unwrap_or(0)
        .checked_add(1)
        .context("config epoch overflow")?;
    sqlx::query("UPDATE settings SET value = $1, updated_at = CURRENT_TIMESTAMP WHERE name = $2")
        .bind(next_epoch.to_string())
        .bind(crate::storage::CONFIG_EPOCH_KEY)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

fn to_i64(value: Option<u64>) -> Option<anyhow::Result<i64>> {
    value.map(|value| {
        i64::try_from(value).context("Provider Model token limit exceeds database range")
    })
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use sqlx::PgPool;
    use stravia_runtime_contract::thinking::{TargetThinkingControl, ThinkingLevel};

    #[tokio::test]
    async fn retired_price_upgrade_preserves_snapshot_and_decimal_precision() {
        let Some((admin, pool, schema, _)) = postgres_storage_before_cutover(true).await else {
            return;
        };
        let metadata = r#"{"id":"model","reasoning_efforts":["high","custom"],"modalities":{"input":["text","audio"],"output":["audio"]},"custom":"keep","cost":{"input":0.1234567890123456789012345678,"output":2,"cache_read":3,"cache_write":4,"reasoning":5,"input_audio":6,"output_audio":7,"context_over_200k":{"input":0.1234567890123456789012345678,"reasoning":5,"input_audio":6,"output_audio":7},"tiers":[{"tier":{"type":"context","size":100},"input":0.1234567890123456789012345678,"reasoning":5,"input_audio":6,"output_audio":7},{"tier":{"type":"context","size":200},"output":2,"reasoning":8}]}}"#;
        sqlx::query("INSERT INTO providers (id, name, protocol, base_url, api_key) VALUES ('provider', 'Provider', 'openai', 'https://example.com', 'key')")
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO provider_models (provider_id, model_id, source_kind, presence, revision, cost_input, metadata_json) VALUES ('provider','model','manual','present',7,0.1234567890123456789012345678,$1::jsonb)")
            .bind(metadata).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO provider_model_cost_rules (provider_id, model_id, rule_index, rule_kind, threshold_tokens, cost_input, cost_reasoning) VALUES ('provider','model',0,'tier',100,0.1234567890123456789012345678,5)")
            .execute(&pool).await.unwrap();
        let mut expected: serde_json::Value = serde_json::from_str(metadata).unwrap();
        let identity_before: (String, String, String, Option<String>) = sqlx::query_as(
            "SELECT provider_id, model_id, snapshot_state::text, metadata_source_provider_id FROM provider_models")
            .fetch_one(&pool).await.unwrap();
        let cost = expected["cost"].as_object_mut().unwrap();
        for key in ["reasoning", "input_audio", "output_audio"] {
            cost.remove(key);
        }
        for key in ["reasoning", "input_audio", "output_audio"] {
            cost.get_mut("context_over_200k")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove(key);
        }
        for tier in cost.get_mut("tiers").unwrap().as_array_mut().unwrap() {
            for key in ["reasoning", "input_audio", "output_audio"] {
                tier.as_object_mut().unwrap().remove(key);
            }
        }
        sqlx::raw_sql(include_str!(
            "../../../migrations/postgres/0013_remove_extra_model_prices.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        let (json, revision, price): (String, i64, String) = sqlx::query_as(
            "SELECT metadata_json::text, revision, cost_input::text FROM provider_models",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&json).unwrap(),
            expected
        );
        assert_eq!(revision, 7);
        assert_eq!(price, "0.1234567890123456789012345678");
        let rule_price: String =
            sqlx::query_scalar("SELECT cost_input::text FROM provider_model_cost_rules")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(rule_price, price);
        let identity_after: (String, String, String, Option<String>) = sqlx::query_as(
            "SELECT provider_id, model_id, snapshot_state::text, metadata_source_provider_id FROM provider_models")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(identity_after, identity_before);
        let removed_columns: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM information_schema.columns WHERE table_schema = current_schema() AND table_name IN ('provider_models','provider_model_cost_rules') AND column_name IN ('cost_reasoning','cost_input_audio','cost_output_audio')")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(removed_columns, 0);
        cleanup(admin, pool, &schema).await;
    }

    #[tokio::test]
    async fn model_specification_upgrade_preserves_data_and_target_maps() {
        let Some((admin, pool, schema, _)) = postgres_storage_before_cutover(true).await else {
            return;
        };
        sqlx::raw_sql(r#"INSERT INTO providers (id, name, protocol, base_url, api_key) VALUES ('provider', 'Provider', 'openai', 'https://example.com', 'key');
            INSERT INTO models (id, model_id) VALUES ('route', 'client-model');
            INSERT INTO model_backends (id, model_id, provider_id, model) VALUES ('target', 'route', 'provider', 'model');
            INSERT INTO provider_models (provider_id, model_id, source_kind, presence, metadata_source_provider_id, revision, metadata_json)
            VALUES ('provider', 'model', 'discovered', 'present', 'catalog', 7,
            '{"id":"model","name":"Retained","attachment":true,"reasoning":true,"tool_call":true,"structured_output":true,"temperature":true,"interleaved":{"field":"reasoning_content"},"reasoning_levels":["low"],"thinking_toggle":true,"limit":{"context":12345,"input":100,"output":200},"reasoning_options":[{"type":"toggle"},{"type":"effort","values":[null,"default","null"," DEFAULT ","","none","high","custom","high"]},{"type":"budget_tokens","min":1024}],"custom":"keep"}');"#)
            .execute(&pool).await.unwrap();
        let retained_map = serde_json::json!([
            {"level":"low","control":{"type":"effort","value":"old-generated"},"source":"generated"},
            {"level":"high","control":{"type":"effort","value":"manual"},"source":"overridden"}
        ]).to_string();
        sqlx::query("UPDATE model_backends SET thinking_level_map = $1::jsonb WHERE id = 'target'")
            .bind(retained_map)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(r#"INSERT INTO provider_models (provider_id, model_id, source_kind, presence, metadata_json)
            VALUES ('provider', 'toggle-only', 'manual', 'present', '{"id":"toggle-only","reasoning":true,"reasoning_options":[{"type":"toggle"},{"type":"effort","values":[null,"default",""]}]}'),
                   ('provider', 'already-explicit', 'manual', 'present', '{"id":"already-explicit","reasoning_efforts":[null,"default","null","xhigh","vendor-effort","xhigh"],"reasoning_options":[{"type":"effort","values":["xhigh","stale-effort"]}]}'),
                   ('provider', 'explicit-empty', 'manual', 'present', '{"id":"explicit-empty","reasoning_efforts":[],"reasoning_options":[{"type":"effort","values":["stale-effort"]}]}');"#)
            .execute(&pool).await.unwrap();
        let original_map: String = sqlx::query_scalar(
            "SELECT thinking_level_map::text FROM model_backends WHERE id = 'target'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::raw_sql(include_str!(
            "../../../migrations/postgres/0006_model_specification.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        let json: String = sqlx::query_scalar("SELECT metadata_json::text FROM provider_models WHERE provider_id = 'provider' AND model_id = 'model'").fetch_one(&pool).await.unwrap();
        let metadata: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            metadata["reasoning_efforts"],
            serde_json::json!(["none", "high", "custom"])
        );
        assert_eq!(metadata["limit"], serde_json::json!({"context":12345}));
        assert_eq!(metadata["custom"], "keep");
        assert_eq!(metadata["name"], "Retained");
        for key in [
            "attachment",
            "reasoning",
            "tool_call",
            "structured_output",
            "temperature",
            "interleaved",
            "reasoning_options",
            "reasoning_levels",
            "thinking_toggle",
        ] {
            assert!(metadata.get(key).is_none(), "obsolete key {key}");
        }
        let empty_json: String = sqlx::query_scalar(
            "SELECT metadata_json::text FROM provider_models WHERE model_id = 'toggle-only'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let empty: serde_json::Value = serde_json::from_str(&empty_json).unwrap();
        assert!(empty.get("reasoning_efforts").is_none());
        assert!(empty.get("reasoning_options").is_none());
        let explicit_json: String = sqlx::query_scalar(
            "SELECT metadata_json::text FROM provider_models WHERE model_id = 'already-explicit'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let explicit: serde_json::Value = serde_json::from_str(&explicit_json).unwrap();
        assert_eq!(
            explicit["reasoning_efforts"],
            serde_json::json!(["xhigh", "vendor-effort"])
        );
        let explicit_empty_json: String = sqlx::query_scalar(
            "SELECT metadata_json::text FROM provider_models WHERE model_id = 'explicit-empty'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let explicit_empty: serde_json::Value = serde_json::from_str(&explicit_empty_json).unwrap();
        assert!(explicit_empty.get("reasoning_efforts").is_none());
        let map: String = sqlx::query_scalar(
            "SELECT thinking_level_map::text FROM model_backends WHERE id = 'target'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(map, original_map);
        let state: (i64, Option<String>) = sqlx::query_as("SELECT revision, metadata_source_provider_id FROM provider_models WHERE model_id = 'model'").fetch_one(&pool).await.unwrap();
        assert_eq!(state, (7, Some("catalog".into())));
        cleanup(admin, pool, &schema).await;
    }

    use super::*;
    use crate::provider_models::{ModelCost, SourceStamp};
    use crate::thinking::{ThinkingLevelMapping, ThinkingMappingSource};

    async fn postgres_storage() -> Option<(
        crate::test_support::IsolatedPostgresSchema,
        PgPool,
        String,
        PostgresStorage,
    )> {
        postgres_storage_before_cutover(false).await
    }

    async fn postgres_storage_before_cutover(
        before_cutover: bool,
    ) -> Option<(
        crate::test_support::IsolatedPostgresSchema,
        PgPool,
        String,
        PostgresStorage,
    )> {
        let Ok(url) = std::env::var("DB_URL") else {
            eprintln!("skip PostgreSQL restore verification: DB_URL is not set");
            return None;
        };
        let isolated = if before_cutover {
            crate::test_support::IsolatedPostgresSchema::connect_through(
                &url,
                "stravia_restore_test",
                5,
                4,
            )
            .await
            .expect("pre-cutover isolated PostgreSQL schema")
        } else {
            crate::test_support::IsolatedPostgresSchema::connect_latest(
                &url,
                "stravia_restore_test",
                4,
            )
            .await
            .expect("isolated PostgreSQL schema")
        };
        let pool = isolated.pool.clone();
        let schema = isolated.schema().to_owned();
        let storage = PostgresStorage::from_pool(pool.clone());
        Some((isolated, pool, schema, storage))
    }

    async fn cleanup(
        isolated: crate::test_support::IsolatedPostgresSchema,
        _pool: PgPool,
        _schema: &str,
    ) {
        isolated
            .close()
            .await
            .expect("drop isolated PostgreSQL schema");
    }

    async fn seed_provider_and_model(storage: &PostgresStorage, pool: &PgPool) {
        sqlx::query(
            "INSERT INTO providers (id, name, protocol, base_url, api_key) VALUES ('provider', 'Provider', 'openai', 'https://example.com', 'key')",
        )
        .execute(pool)
        .await
        .expect("seed Provider");
        storage
            .create(
                NewProviderModelRecord {
                    provider_id: "provider".into(),
                    model_id: "model".into(),
                    source_kind: ProviderModelSourceKind::Discovered,
                    snapshot_state: SnapshotState::Unregistered,
                    source_metadata: None,
                    metadata_source_provider_id: Some("catalog".into()),
                    presence: ProviderModelPresence::Present,
                    selection_policy: ProviderModelSelectionPolicy::Auto,
                    metadata: ProviderModelMetadata::bare("model"),
                },
                None,
            )
            .await
            .expect("seed Provider Model");
    }

    #[tokio::test]
    async fn route_projection_batches_legacy_specs_and_alias_candidates() {
        let Some((admin, pool, schema, storage)) = postgres_storage().await else {
            return;
        };
        seed_provider_and_model(&storage, &pool).await;
        sqlx::query(
            "UPDATE provider_models SET metadata_json = $1::jsonb WHERE model_id = 'model'",
        )
        .bind(serde_json::json!({"id":"model", "max_tokens":128000}).to_string())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE providers SET vendor = 'claude-code' WHERE id = 'provider'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO provider_models(provider_id, model_id, source_kind, presence, metadata_json) VALUES ('provider','unrelated','manual','present',$1::jsonb)")
            .bind(serde_json::json!({"id":1}).to_string()).execute(&pool).await.unwrap();
        for name in ["model", "MODEL"] {
            let key = ("provider".into(), name.into());
            let rows = storage
                .route_model_metadata(&std::collections::HashSet::from([key.clone()]))
                .await
                .unwrap();
            assert_eq!(rows[&key].registered_output(), Some(128_000));
        }
        cleanup(admin, pool, &schema).await;
    }

    async fn insert_route(pool: &PgPool, storage_id: &str, route_id: &str, enabled: bool) {
        sqlx::query(
            "INSERT INTO models (id, model_id, is_enabled, purpose) VALUES ($1, $2, $3, 'inference')",
        )
            .bind(storage_id)
            .bind(route_id)
            .bind(enabled)
            .execute(pool)
            .await
            .expect("insert Route");
    }

    async fn insert_target(
        pool: &PgPool,
        target_id: &str,
        route_storage_id: &str,
        model: Option<&str>,
        priority: i32,
        map: &[ThinkingLevelMapping],
    ) {
        sqlx::query(
            "INSERT INTO model_backends (id, model_id, provider_id, model, enabled, priority, thinking_level_map) VALUES ($1, $2, 'provider', $3, true, $4, $5)",
        )
        .bind(target_id)
        .bind(route_storage_id)
        .bind(model)
        .bind(priority)
        .bind(sqlx::types::Json(map))
        .execute(pool)
        .await
        .expect("insert Target");
    }

    async fn target_map_in_db(pool: &PgPool, target_id: &str) -> Vec<ThinkingLevelMapping> {
        sqlx::query_scalar::<_, sqlx::types::Json<Vec<ThinkingLevelMapping>>>(
            "SELECT thinking_level_map FROM model_backends WHERE id = $1",
        )
        .bind(target_id)
        .fetch_one(pool)
        .await
        .expect("Target Thinking Level Map")
        .0
    }

    async fn config_epoch(pool: &PgPool) -> Option<i64> {
        sqlx::query_scalar::<_, String>("SELECT value FROM settings WHERE name = $1")
            .bind(crate::storage::CONFIG_EPOCH_KEY)
            .fetch_optional(pool)
            .await
            .expect("config_epoch")
            .map(|value| value.parse().expect("numeric config_epoch"))
    }

    /// Every level Generated+Hidden except the listed Overridden rows.
    fn target_map(
        overrides: &[(ThinkingLevel, TargetThinkingControl)],
    ) -> Vec<ThinkingLevelMapping> {
        ThinkingLevel::ALL
            .into_iter()
            .map(|level| {
                if let Some((_, control)) =
                    overrides.iter().find(|(candidate, _)| *candidate == level)
                {
                    ThinkingLevelMapping {
                        level,
                        control: control.clone(),
                        source: ThinkingMappingSource::Overridden,
                    }
                } else {
                    ThinkingLevelMapping {
                        level,
                        control: TargetThinkingControl::Hidden,
                        source: ThinkingMappingSource::Generated,
                    }
                }
            })
            .collect()
    }

    /// A catalog-fresh Generated map: `low` becomes Effort("low"), the rest Hidden.
    fn fresh_generated_map() -> Vec<ThinkingLevelMapping> {
        ThinkingLevel::ALL
            .into_iter()
            .map(|level| ThinkingLevelMapping {
                level,
                control: if level == ThinkingLevel::Low {
                    TargetThinkingControl::Effort {
                        value: "low".into(),
                    }
                } else {
                    TargetThinkingControl::Hidden
                },
                source: ThinkingMappingSource::Generated,
            })
            .collect()
    }

    fn restore_input(expected_revision: i64) -> RestoreProviderModel {
        RestoreProviderModel {
            metadata: ProviderModelMetadata {
                name: Some("Fresh catalog name".into()),
                cost: Some(ModelCost {
                    prices: PriceComponents::default(),
                    context_over_200k: Some(PriceComponents {
                        input: Some(Decimal::new(3, 0)),
                        ..PriceComponents::default()
                    }),
                    tiers: Vec::new(),
                    ..ModelCost::default()
                }),
                ..ProviderModelMetadata::bare("model")
            },
            snapshot_state: SnapshotState::Imported {
                source: SourceStamp::ProviderCatalog {
                    provider_id: "catalog".into(),
                },
                pinned: std::collections::BTreeSet::new(),
            },
            expected_revision,
            generated_thinking_level_map: Some(fresh_generated_map()),
        }
    }

    fn map_row(map: &[ThinkingLevelMapping], level: ThinkingLevel) -> &ThinkingLevelMapping {
        map.iter().find(|row| row.level == level).expect("map row")
    }

    #[tokio::test]
    async fn restore_applies_snapshot_targets_and_epoch_atomically() {
        let Some((admin, pool, schema, storage)) = postgres_storage().await else {
            return;
        };
        seed_provider_and_model(&storage, &pool).await;
        insert_route(&pool, "route-1", "route-a", true).await;
        insert_route(&pool, "route-2", "route-b", false).await;
        insert_target(
            &pool,
            "target-1",
            "route-1",
            Some("model"),
            5,
            &target_map(&[(
                ThinkingLevel::High,
                TargetThinkingControl::Effort {
                    value: "high".into(),
                },
            )]),
        )
        .await;
        insert_target(
            &pool,
            "target-2",
            "route-2",
            Some("model"),
            0,
            &target_map(&[]),
        )
        .await;
        insert_target(
            &pool,
            "target-3",
            "route-1",
            Some("other-model"),
            0,
            &target_map(&[]),
        )
        .await;
        insert_target(
            &pool,
            "target-4",
            "route-1",
            Some("unrelated-model"),
            0,
            &[],
        )
        .await;
        let epoch_before = config_epoch(&pool).await.unwrap();

        let result = storage
            .restore(
                "provider",
                "model",
                restore_input(1),
                &|_, _, _| Ok(()),
                &|| anyhow::Ok(()),
            )
            .await
            .expect("restore");
        let ProviderModelRestore::Applied {
            model,
            active_routes,
        } = result
        else {
            panic!("restore must apply");
        };

        assert_eq!(model.revision, 2);
        assert_eq!(model.metadata.name.as_deref(), Some("Fresh catalog name"));
        assert_eq!(
            model.metadata_source_provider_id.as_deref(),
            Some("catalog")
        );
        assert_eq!(
            model.snapshot_state,
            SnapshotState::Imported {
                source: SourceStamp::ProviderCatalog {
                    provider_id: "catalog".into(),
                },
                pinned: std::collections::BTreeSet::new(),
            }
        );
        assert_eq!(model.cost_rules.len(), 1);
        assert_eq!(
            model.cost_rules[0].kind,
            ProviderModelCostRuleKind::ContextOver200k
        );
        assert_eq!(config_epoch(&pool).await, Some(epoch_before + 1));

        // The complete active Route snapshot was prepared inside the transaction.
        assert_eq!(active_routes.len(), 1);
        let route = &active_routes[0];
        assert_eq!(route.model_id.as_str(), "route-a");
        let target = route
            .targets
            .iter()
            .find(|target| target.id.as_str() == "target-1")
            .expect("matched Target");
        // The Target row was updated in place: identity and priority survive.
        assert_eq!(target.priority, 5);
        let high = map_row(&target.thinking_level_map, ThinkingLevel::High);
        assert_eq!(high.source, ThinkingMappingSource::Overridden);
        assert_eq!(
            high.control,
            TargetThinkingControl::Effort {
                value: "high".into()
            }
        );
        let low = map_row(&target.thinking_level_map, ThinkingLevel::Low);
        assert_eq!(low.source, ThinkingMappingSource::Generated);
        assert_eq!(
            low.control,
            TargetThinkingControl::Effort {
                value: "low".into()
            }
        );

        // 无关模型的 Target 保持不变；已禁用 Route 的匹配 Target 仍原地刷新。
        let other = target_map_in_db(&pool, "target-3").await;
        assert_eq!(
            map_row(&other, ThinkingLevel::Low).control,
            TargetThinkingControl::Hidden
        );
        assert!(target_map_in_db(&pool, "target-4").await.is_empty());
        let disabled = target_map_in_db(&pool, "target-2").await;
        assert_eq!(
            map_row(&disabled, ThinkingLevel::Low).control,
            TargetThinkingControl::Effort {
                value: "low".into()
            }
        );

        cleanup(admin, pool, &schema).await;
    }

    #[tokio::test]
    async fn restore_conflict_and_not_found_leave_state_untouched() {
        let Some((admin, pool, schema, storage)) = postgres_storage().await else {
            return;
        };
        seed_provider_and_model(&storage, &pool).await;
        insert_route(&pool, "route-1", "route-a", true).await;
        insert_target(
            &pool,
            "target-1",
            "route-1",
            Some("model"),
            0,
            &target_map(&[]),
        )
        .await;

        let epoch_before = config_epoch(&pool).await;
        let conflict = storage
            .restore(
                "provider",
                "model",
                restore_input(99),
                &|_, _, _| Ok(()),
                &|| anyhow::Ok(()),
            )
            .await
            .expect("stale revision check");
        assert!(matches!(conflict, ProviderModelRestore::Conflict));
        let missing = storage
            .restore(
                "provider",
                "ghost",
                restore_input(1),
                &|_, _, _| Ok(()),
                &|| anyhow::Ok(()),
            )
            .await
            .expect("missing model check");
        assert!(matches!(missing, ProviderModelRestore::NotFound));

        let model = storage
            .get("provider", "model")
            .await
            .unwrap()
            .expect("Provider Model");
        assert_eq!(model.revision, 1);
        assert_eq!(model.snapshot_state, SnapshotState::Unregistered);
        assert_eq!(model.metadata.name.as_deref(), Some("model"));
        assert_eq!(config_epoch(&pool).await, epoch_before);
        assert_eq!(
            map_row(
                &target_map_in_db(&pool, "target-1").await,
                ThinkingLevel::Low
            )
            .control,
            TargetThinkingControl::Hidden
        );

        cleanup(admin, pool, &schema).await;
    }

    #[tokio::test]
    async fn restore_permit_failure_rolls_back_everything() {
        let Some((admin, pool, schema, storage)) = postgres_storage().await else {
            return;
        };
        seed_provider_and_model(&storage, &pool).await;
        insert_route(&pool, "route-1", "route-a", true).await;
        insert_target(
            &pool,
            "target-1",
            "route-1",
            Some("model"),
            0,
            &target_map(&[]),
        )
        .await;

        let epoch_before = config_epoch(&pool).await;
        // A permit rejection must surface verbatim, not as a storage/sqlx error.
        let error = storage
            .restore(
                "provider",
                "model",
                restore_input(1),
                &|_, _, _| Ok(()),
                &|| anyhow::bail!("vendor write permit revoked"),
            )
            .await
            .expect_err("permit failure must abort restore");
        assert!(
            error.to_string().contains("vendor write permit revoked"),
            "{error}"
        );

        let model = storage
            .get("provider", "model")
            .await
            .unwrap()
            .expect("Provider Model");
        assert_eq!(model.revision, 1);
        assert_eq!(model.snapshot_state, SnapshotState::Unregistered);
        assert_eq!(model.metadata.name.as_deref(), Some("model"));
        assert!(model.cost_rules.is_empty());
        assert_eq!(config_epoch(&pool).await, epoch_before);
        assert_eq!(
            map_row(
                &target_map_in_db(&pool, "target-1").await,
                ThinkingLevel::Low
            )
            .control,
            TargetThinkingControl::Hidden
        );

        cleanup(admin, pool, &schema).await;
    }

    #[tokio::test]
    async fn restore_map_failure_rolls_back_everything() {
        let Some((admin, pool, schema, storage)) = postgres_storage().await else {
            return;
        };
        seed_provider_and_model(&storage, &pool).await;
        insert_route(&pool, "route-1", "route-a", true).await;
        let original_map = target_map(&[(
            ThinkingLevel::High,
            TargetThinkingControl::Effort {
                value: "max".into(),
            },
        )]);
        insert_target(
            &pool,
            "target-1",
            "route-1",
            Some("model"),
            0,
            &original_map,
        )
        .await;

        let epoch_before = config_epoch(&pool).await;
        // Generated 行未变，也必须检查模型不再声明的现有 Overridden 行；
        // 此时快照与成本规则已写入事务，校验失败必须全部回滚。
        let mut input = restore_input(1);
        input.metadata.reasoning_efforts = Some(vec!["low".into()]);
        input.generated_thinking_level_map = Some(target_map(&[]));
        let result = storage
            .restore(
                "provider",
                "model",
                input,
                &|_, metadata, map| {
                    anyhow::ensure!(
                        map.iter().all(|row| crate::thinking::control_is_writable(
                            "openai-compatible",
                            metadata,
                            &row.control
                        )),
                        "unsupported manual control"
                    );
                    Ok(())
                },
                &|| Ok(()),
            )
            .await;
        assert!(result.is_err());

        let model = storage
            .get("provider", "model")
            .await
            .unwrap()
            .expect("Provider Model");
        assert_eq!(model.revision, 1);
        assert_eq!(model.snapshot_state, SnapshotState::Unregistered);
        assert!(model.cost_rules.is_empty());
        assert_eq!(config_epoch(&pool).await, epoch_before);
        assert_eq!(target_map_in_db(&pool, "target-1").await, original_map);

        cleanup(admin, pool, &schema).await;
    }

    #[tokio::test]
    async fn restore_waits_for_route_writer_and_uses_latest_override() {
        let Some((admin, pool, schema, storage)) = postgres_storage().await else {
            return;
        };
        seed_provider_and_model(&storage, &pool).await;
        insert_route(&pool, "route-1", "route-a", true).await;
        insert_target(&pool, "target-1", "route-1", Some("other-model"), 0, &[]).await;

        // 此前没有关联 Target；并发编辑将已有 Target 绑定到该模型，
        // 同时手工覆盖一行。重导入必须等待并读取新的绑定集合。
        let mut blocker = pool.begin().await.expect("blocker transaction");
        sqlx::query("UPDATE models SET display_name = 'blocking writer' WHERE id = 'route-1'")
            .execute(&mut *blocker)
            .await
            .expect("lock Route row");
        sqlx::query("UPDATE model_backends SET model = 'model', thinking_level_map = $1 WHERE id = 'target-1'")
            .bind(sqlx::types::Json(target_map(&[(
                ThinkingLevel::High,
                TargetThinkingControl::Effort {
                    value: "high".into(),
                },
            )])))
            .execute(&mut *blocker)
            .await
            .expect("edit Target map");
        let blocker_xid: String = sqlx::query_scalar("SELECT txid_current()::text")
            .fetch_one(&mut *blocker)
            .await
            .expect("blocker transaction id");

        let restore_storage = storage.clone();
        let mut task = tokio::spawn(async move {
            restore_storage
                .restore(
                    "provider",
                    "model",
                    restore_input(1),
                    &|_, _, _| Ok(()),
                    &|| anyhow::Ok(()),
                )
                .await
        });

        // 根据实际锁等待释放并发写入，不用固定延迟猜测调度顺序。
        let relation = format!("{schema}.models");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pg_locks WHERE NOT granted AND \
                 ((locktype IN ('relation', 'tuple') AND relation = to_regclass($1)) OR \
                  (locktype = 'transactionid' AND transactionid::text = $2))",
            )
            .bind(&relation)
            .bind(&blocker_xid)
            .fetch_one(&pool)
            .await
            .expect("inspect pg_locks");
            if waiting > 0 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "restore never waited on the Route row lock"
            );
        }
        blocker.commit().await.expect("commit blocking write");

        let result = tokio::time::timeout(Duration::from_secs(10), &mut task)
            .await
            .expect("restore finishes once the Route writer commits")
            .expect("restore task")
            .expect("restore result");
        let ProviderModelRestore::Applied {
            model: _,
            active_routes,
        } = result
        else {
            panic!("restore must apply");
        };

        // The returned snapshot was read after the blocker committed.
        assert_eq!(
            active_routes[0].display_name.as_deref(),
            Some("blocking writer")
        );
        let map = &active_routes[0].targets[0].thinking_level_map;
        let high = map_row(map, ThinkingLevel::High);
        assert_eq!(high.source, ThinkingMappingSource::Overridden);
        assert_eq!(
            high.control,
            TargetThinkingControl::Effort {
                value: "high".into()
            }
        );
        assert_eq!(
            map_row(map, ThinkingLevel::Low).control,
            TargetThinkingControl::Effort {
                value: "low".into()
            }
        );

        cleanup(admin, pool, &schema).await;
    }

    #[tokio::test]
    async fn count_by_provider_aggregates_availability_and_route_purposes() {
        use crate::db::models::RoutePurpose;
        use crate::provider_models::ModelModalities;

        let Some((admin, pool, schema, storage)) = postgres_storage().await else {
            return;
        };
        for provider_id in ["text-only", "search-only", "disabled-only"] {
            sqlx::query(
                "INSERT INTO providers (id, name, protocol, base_url, api_key)
                 VALUES ($1, $1, 'openai', 'https://example.com', 'key')",
            )
            .bind(provider_id)
            .execute(&pool)
            .await
            .expect("insert provider");
        }
        let record = |provider_id: &str,
                      model_id: &str,
                      selection_policy: ProviderModelSelectionPolicy,
                      output: Option<Vec<&str>>,
                      capabilities: Option<Vec<&str>>| {
            let mut metadata = ProviderModelMetadata::bare(model_id);
            metadata.modalities = output.map(|values| ModelModalities {
                input: vec!["text".into()],
                output: values.into_iter().map(str::to_owned).collect(),
            });
            if let Some(values) = capabilities {
                metadata
                    .extensions
                    .insert("capabilities".into(), serde_json::json!(values));
            }
            NewProviderModelRecord {
                provider_id: provider_id.into(),
                model_id: model_id.into(),
                source_kind: ProviderModelSourceKind::Discovered,
                snapshot_state: SnapshotState::Unregistered,
                source_metadata: None,
                metadata_source_provider_id: None,
                presence: ProviderModelPresence::Present,
                selection_policy,
                metadata,
            }
        };
        for item in [
            record(
                "text-only",
                "chat",
                ProviderModelSelectionPolicy::Auto,
                Some(vec!["text"]),
                Some(vec!["infer"]),
            ),
            record(
                "text-only",
                "disabled-img",
                ProviderModelSelectionPolicy::ForceDisabled,
                Some(vec!["image"]),
                None,
            ),
            record(
                "search-only",
                "searcher",
                ProviderModelSelectionPolicy::Auto,
                Some(vec!["text"]),
                Some(vec!["search"]),
            ),
            record(
                "disabled-only",
                "off",
                ProviderModelSelectionPolicy::ForceDisabled,
                Some(vec!["text", "image"]),
                None,
            ),
        ] {
            let mutation = storage.create(item, None).await.expect("create model");
            assert!(matches!(mutation, ProviderModelMutation::Applied(_)));
        }

        let counts = storage
            .count_by_provider()
            .await
            .expect("count_by_provider");
        assert_eq!(counts["text-only"].total, 2);
        assert_eq!(counts["text-only"].available, 1);
        assert_eq!(
            counts["text-only"].route_purposes(true),
            vec![RoutePurpose::Inference]
        );
        assert_eq!(counts["search-only"].route_purposes(false), vec![]);
        assert_eq!(
            counts["search-only"].route_purposes(true),
            vec![RoutePurpose::WebSearch]
        );
        assert_eq!(counts["disabled-only"].available, 0);
        assert_eq!(counts["disabled-only"].route_purposes(true), vec![]);

        cleanup(admin, pool, &schema).await;
    }
}
