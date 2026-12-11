use crate::db::models::{RoutePurpose, TargetConfigMode};
use stravia_runtime_contract::thinking::ThinkingLevel;

use super::*;

#[derive(sqlx::FromRow)]
struct RouteRow {
    id: String,
    model_id: String,
    display_name: Option<String>,
    purpose: Option<RoutePurpose>,
    default_thinking_level: Option<String>,
    billing_json: Option<sqlx::types::Json<crate::pricing::BillingConfig>>,
    balance: String,
    is_enabled: bool,
    created_at: String,
}

impl RouteRow {
    fn into_route(self) -> RouteConfig {
        RouteConfig {
            id: self.id.into(),
            model_id: self.model_id.into(),
            display_name: self.display_name,
            purpose: self.purpose,
            image_generation_bound: false,
            speech_generation_bound: false,
            web_search_bound: false,
            default_thinking_level: self.default_thinking_level,
            billing: self.billing_json.map(|billing| billing.0),
            balance: self.balance,
            is_enabled: self.is_enabled,
            created_at: self.created_at,
            supported_thinking_levels: Vec::new(),
            context_window: None,
            supports_image_input: false,
            supports_remote_compaction: false,
            targets: Vec::new(),
        }
    }
}

#[derive(sqlx::FromRow)]
struct TargetRow {
    id: String,
    model_id: String,
    backend_kind: String,
    provider_id: Option<String>,
    worker_id: Option<String>,
    worker_engine_id: Option<String>,
    model: String,
    enabled: bool,
    priority: i32,
    first_token_timeout_ms: i64,
    target_retry_budget: i32,
    target_cooldown_ms: i64,
    config_mode: TargetConfigMode,
    created_at: String,
    thinking_level_map: sqlx::types::Json<Vec<crate::thinking::ThinkingLevelMapping>>,
    max_queue_wait_ms: Option<i64>,
}

impl TargetRow {
    fn destination(&self) -> anyhow::Result<crate::db::identity::TargetDestination> {
        match self.backend_kind.as_str() {
            "provider" => {
                let provider_id = self
                    .provider_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .context("provider target missing provider_id")?;
                Ok(crate::db::identity::TargetDestination::new(
                    provider_id.into(),
                    self.model.as_str().into(),
                ))
            }
            "worker" => {
                let worker_id = self
                    .worker_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .context("worker target missing worker_id")?;
                let engine_id = self
                    .worker_engine_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .context("worker target missing worker_engine_id")?;
                Ok(crate::db::identity::TargetDestination::worker(
                    worker_id.into(),
                    engine_id.into(),
                    self.model.as_str().into(),
                ))
            }
            other => anyhow::bail!("unknown target backend_kind: {other}"),
        }
    }

    fn try_into_target(self) -> anyhow::Result<TargetConfig> {
        let destination = self.destination()?;
        let max_queue_wait_ms = self
            .max_queue_wait_ms
            .map(|value| u64::try_from(value).context("negative max_queue_wait_ms"))
            .transpose()?;
        Ok(TargetConfig {
            id: self.id.into(),
            model_id: self.model_id.into(),
            destination,
            enabled: self.enabled,
            priority: self.priority,
            first_token_timeout_ms: self.first_token_timeout_ms,
            target_retry_budget: self.target_retry_budget,
            target_cooldown_ms: self.target_cooldown_ms,
            max_queue_wait_ms,
            config_mode: self.config_mode,
            created_at: self.created_at,
            thinking_level_map: self.thinking_level_map.0,
            model_name: None,
            purpose_mismatch: false,
            route_purposes: Vec::new(),
        })
    }
}

#[derive(Clone)]
pub(super) struct SqliteRouteStore {
    pub(super) pool: SqlitePool,
}

/// Narrow projection for Generated Thinking Level Mapping refreshes; Target
/// identity and every other column stay untouched.
#[derive(sqlx::FromRow)]
struct TargetMapRow {
    id: String,
    thinking_level_map: sqlx::types::Json<Vec<crate::thinking::ThinkingLevelMapping>>,
}

impl SqliteRouteStore {
    pub(super) async fn load_routes(
        connection: &mut sqlx::ConnectionHandle<'_, sqlx::Sqlite>,
        active_only: bool,
    ) -> anyhow::Result<Vec<RouteConfig>> {
        let where_clause = if active_only {
            " WHERE is_enabled = 1"
        } else {
            ""
        };
        let sql = format!(
            "SELECT id, model_id, display_name, purpose, default_thinking_level, \
             billing_json, balance, is_enabled, created_at \
             FROM models{where_clause} ORDER BY created_at DESC"
        );
        let mut routes = sqlx::query_as::<_, RouteRow>(sqlx::AssertSqlSafe(sql))
            .fetch_all(&mut *connection)
            .await?
            .into_iter()
            .map(RouteRow::into_route)
            .collect::<Vec<_>>();
        let mut targets_by_route = Self::load_targets_for_routes(
            &mut *connection,
            &routes.iter().map(|route| route.id.as_str()).collect::<Vec<_>>(),
        )
        .await?;
        for route in &mut routes {
            route.targets = targets_by_route.remove(route.id.as_str()).unwrap_or_default();
            route.refresh_supported_thinking_levels();
        }
        Ok(routes)
    }

    async fn load_targets_for_routes(
        connection: &mut sqlx::ConnectionHandle<'_, sqlx::Sqlite>,
        route_storage_ids: &[&str],
    ) -> anyhow::Result<std::collections::HashMap<String, Vec<TargetConfig>>> {
        let mut grouped: std::collections::HashMap<String, Vec<TargetConfig>> =
            std::collections::HashMap::with_capacity(route_storage_ids.len());
        if route_storage_ids.is_empty() {
            return Ok(grouped);
        }
        for chunk in route_storage_ids.chunks(400) {
            let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "SELECT id, model_id, backend_kind, provider_id, worker_id, worker_engine_id, model, \
                 enabled, priority, first_token_timeout_ms, target_retry_budget, target_cooldown_ms, \
                 config_mode, created_at, thinking_level_map, max_queue_wait_ms \
                 FROM model_backends WHERE model_id IN (",
            );
            let mut separated = query.separated(", ");
            for id in chunk {
                separated.push_bind(*id);
            }
            separated.push_unseparated(") ORDER BY model_id ASC, priority DESC, created_at ASC");
            let rows = query
                .build_query_as::<TargetRow>()
                .fetch_all(&mut *connection)
                .await?;
            for row in rows {
                let route_id = row.model_id.clone();
                let target = row.try_into_target()?;
                grouped.entry(route_id).or_default().push(target);
            }
        }
        Ok(grouped)
    }

    async fn load_targets(
        connection: &mut sqlx::ConnectionHandle<'_, sqlx::Sqlite>,
        route_storage_id: &str,
    ) -> anyhow::Result<Vec<TargetConfig>> {
        sqlx::query_as::<_, TargetRow>(
            "SELECT id, model_id, backend_kind, provider_id, worker_id, worker_engine_id, model, \
             enabled, priority, first_token_timeout_ms, target_retry_budget, target_cooldown_ms, \
             config_mode, created_at, thinking_level_map, max_queue_wait_ms \
             FROM model_backends WHERE model_id = ? ORDER BY priority DESC, created_at ASC",
        )
        .bind(route_storage_id)
        .fetch_all(&mut *connection)
        .await?
        .into_iter()
        .map(TargetRow::try_into_target)
        .collect()
    }

    async fn load_route(
        connection: &mut sqlx::ConnectionHandle<'_, sqlx::Sqlite>,
        route_id: &str,
    ) -> anyhow::Result<Option<RouteConfig>> {
        let route = sqlx::query_as::<_, RouteRow>(
            "SELECT id, model_id, display_name, purpose, default_thinking_level, \
             billing_json, balance, is_enabled, created_at \
             FROM models WHERE model_id = ?",
        )
        .bind(route_id)
        .fetch_optional(&mut *connection)
        .await?;
        let Some(route) = route else {
            return Ok(None);
        };
        let mut route = route.into_route();
        route.targets = Self::load_targets(&mut *connection, &route.id).await?;
        route.refresh_supported_thinking_levels();
        Ok(Some(route))
    }

    /// Recompute the Generated Thinking Level Mapping rows of every Target bound
    /// to `provider_id` + `provider_model_id`, inside the caller's transaction.
    /// Overridden rows, Target IDs and all other columns are preserved.
    pub(super) async fn refresh_generated_thinking_maps(
        connection: &mut sqlx::ConnectionHandle<'_, sqlx::Sqlite>,
        provider_id: &str,
        provider_model_id: &str,
        metadata: &crate::provider_models::ProviderModelMetadata,
        generated: &[crate::thinking::ThinkingLevelMapping],
        validate_map: &crate::provider_models::ProviderModelThinkingMapValidator<'_>,
    ) -> anyhow::Result<()> {
        let rows = sqlx::query_as::<_, TargetMapRow>(
            "SELECT mb.id, mb.thinking_level_map FROM model_backends mb \
             JOIN models m ON m.id = mb.model_id \
             WHERE mb.backend_kind = 'provider' AND mb.provider_id = ? AND mb.model = ? \
               AND m.purpose = 'inference' \
             ORDER BY mb.id",
        )
        .bind(provider_id)
        .bind(provider_model_id)
        .fetch_all(&mut *connection)
        .await?;
        for row in rows {
            let mut map = row.thinking_level_map.0;
            let changed =
                crate::thinking::refresh_generated_thinking_level_map(&mut map, generated)?;
            validate_map(provider_model_id, metadata, &map)?;
            if !changed {
                continue;
            }
            sqlx::query("UPDATE model_backends SET thinking_level_map = ? WHERE id = ?")
                .bind(sqlx::types::Json(map))
                .bind(&row.id)
                .execute(&mut *connection)
                .await?;
        }
        Ok(())
    }
}

#[async_trait]
impl RouteStore for SqliteRouteStore {
    async fn list(&self) -> anyhow::Result<Vec<RouteConfig>> {
        let mut connection = self.pool.acquire().await?;
        Self::load_routes(&mut connection, false).await
    }

    async fn list_active(&self) -> anyhow::Result<Vec<RouteConfig>> {
        let mut connection = self.pool.acquire().await?;
        Self::load_routes(&mut connection, true).await
    }

    async fn get(&self, route_id: &str) -> anyhow::Result<Option<RouteConfig>> {
        let mut connection = self.pool.acquire().await?;
        Self::load_route(&mut connection, route_id).await
    }

    async fn put(&self, route: PutRoute) -> anyhow::Result<RouteConfig> {
        if route
            .targets
            .as_ref()
            .is_some_and(|targets| !targets.iter().any(|target| target.enabled))
        {
            anyhow::bail!("a Route requires at least one enabled Target");
        }
        anyhow::ensure!(
            route.id.is_some() || route.targets.is_some(),
            "a new Route requires Targets"
        );
        let route_storage_id = route
            .id
            .as_ref()
            .map(|id| id.as_str().to_owned())
            .unwrap_or_else(|| {
                stravia_runtime_contract::identifier::RouteRecordId::new().into_string()
            });
        let billing_present = route.billing.is_some();
        let billing_json = route
            .billing
            .clone()
            .map(|billing| billing.map(sqlx::types::Json));
        let mut tx = self.pool.begin_write().await?;
        let conflict = sqlx::query_scalar::<_, String>(
            "SELECT id FROM models WHERE model_id = ? AND id != ? LIMIT 1",
        )
        .bind(route.model_id.as_str().trim())
        .bind(&route_storage_id)
        .fetch_optional(&mut *tx)
        .await?;
        if conflict.is_some() {
            anyhow::bail!(
                "Route ID already exists: {}",
                route.model_id.as_str().trim()
            );
        }

        if route.id.is_some() {
            let updated = sqlx::query(
                "UPDATE models SET model_id = ?, display_name = ?, balance = ?, is_enabled = ?, default_thinking_level = ?, purpose = ?, billing_json = CASE WHEN ? THEN ? ELSE billing_json END WHERE id = ?",
            )
            .bind(route.model_id.as_str().trim())
            .bind(route.display_name.as_deref())
            .bind(route.selection_strategy.trim())
            .bind(route.is_enabled)
            .bind(route.default_thinking_level.map(ThinkingLevel::as_str))
            .bind(route.purpose.map(RoutePurpose::as_str))
            .bind(billing_present)
            .bind(billing_json)
            .bind(&route_storage_id)
            .execute(&mut *tx)
            .await?;
            if updated.rows_affected() == 0 {
                anyhow::bail!("Route not found: {}", route.model_id.as_str().trim());
            }
        } else {
            sqlx::query(
                "INSERT INTO models (id, model_id, display_name, balance, is_enabled, default_thinking_level, purpose, billing_json) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            )
                .bind(&route_storage_id)
                .bind(route.model_id.as_str().trim())
                .bind(route.display_name.as_deref())
                .bind(route.selection_strategy.trim())
                .bind(route.is_enabled)
                .bind(route.default_thinking_level.map(ThinkingLevel::as_str))
                .bind(route.purpose.map(RoutePurpose::as_str))
                .bind(billing_json.flatten())
                .execute(&mut *tx)
                .await?;
        }

        if let Some(targets) = route.targets.as_ref() {
            let existing = sqlx::query_as::<_, TargetRow>(
                "SELECT id, model_id, backend_kind, provider_id, worker_id, worker_engine_id, model, \
                 enabled, priority, first_token_timeout_ms, target_retry_budget, target_cooldown_ms, \
                 config_mode, created_at, thinking_level_map, max_queue_wait_ms \
                 FROM model_backends WHERE model_id = ?",
            )
            .bind(&route_storage_id)
            .fetch_all(&mut *tx)
            .await?;
            let existing_destinations = existing
                .iter()
                .map(|row| Ok((row.id.clone(), row.destination()?)))
                .collect::<anyhow::Result<Vec<_>>>()?;
            let resolved_targets = targets
                .iter()
                .map(|target| Ok((target, target.resolve_destination()?)))
                .collect::<anyhow::Result<Vec<_>>>()?;

            for (existing_id, existing_dest) in &existing_destinations {
                if !resolved_targets
                    .iter()
                    .any(|(_, dest)| dest == existing_dest)
                {
                    sqlx::query("DELETE FROM model_backends WHERE id = ?")
                        .bind(existing_id)
                        .execute(&mut *tx)
                        .await?;
                }
            }

            for (target, dest) in resolved_targets {
                let id = existing_destinations
                    .iter()
                    .find(|(_, existing_dest)| existing_dest == &dest)
                    .map(|(existing_id, _)| existing_id.clone())
                    .unwrap_or_else(|| {
                        stravia_runtime_contract::identifier::TargetRecordId::new().into_string()
                    });
                let (
                    backend_kind,
                    provider_id,
                    worker_id,
                    worker_engine_id,
                    model,
                    max_queue_wait_ms,
                ) = match &dest {
                    crate::db::identity::TargetDestination::Model {
                        provider_id,
                        model_id,
                    } => (
                        "provider",
                        Some(provider_id.as_str()),
                        None,
                        None,
                        model_id.as_str(),
                        None,
                    ),
                    crate::db::identity::TargetDestination::WorkerEngine {
                        worker_id,
                        engine_id,
                        model_id,
                    } => (
                        "worker",
                        None,
                        Some(worker_id.as_str()),
                        Some(engine_id.as_str()),
                        model_id.as_str(),
                        target
                            .max_queue_wait_ms
                            .map(|v| i64::try_from(v).context("max_queue_wait_ms overflow"))
                            .transpose()?,
                    ),
                };
                sqlx::query(
                    "INSERT INTO model_backends (id, model_id, backend_kind, provider_id, worker_id, worker_engine_id, model, enabled, priority, first_token_timeout_ms, target_retry_budget, target_cooldown_ms, config_mode, thinking_level_map, max_queue_wait_ms) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(id) DO UPDATE SET backend_kind = excluded.backend_kind, provider_id = excluded.provider_id, worker_id = excluded.worker_id, worker_engine_id = excluded.worker_engine_id, model = excluded.model, enabled = excluded.enabled, priority = excluded.priority, first_token_timeout_ms = excluded.first_token_timeout_ms, target_retry_budget = excluded.target_retry_budget, target_cooldown_ms = excluded.target_cooldown_ms, config_mode = excluded.config_mode, thinking_level_map = excluded.thinking_level_map, max_queue_wait_ms = excluded.max_queue_wait_ms",
                )
                .bind(id)
                .bind(&route_storage_id)
                .bind(backend_kind)
                .bind(provider_id)
                .bind(worker_id)
                .bind(worker_engine_id)
                .bind(model)
                .bind(target.enabled)
                .bind(target.priority.unwrap_or(DEFAULT_TARGET_PRIORITY))
                .bind(
                    target
                        .first_token_timeout_ms
                        .unwrap_or(DEFAULT_FIRST_TOKEN_TIMEOUT_MS),
                )
                .bind(
                    target
                        .target_retry_budget
                        .unwrap_or(DEFAULT_TARGET_RETRY_BUDGET),
                )
                .bind(
                    target
                        .target_cooldown_ms
                        .unwrap_or(DEFAULT_TARGET_COOLDOWN_MS),
                )
                .bind(target.config_mode.unwrap_or_default())
                .bind(sqlx::types::Json(&target.thinking_level_map))
                .bind(max_queue_wait_ms)
                .execute(&mut *tx)
                .await?;
            }
        }

        tx.commit().await?;
        self.get(route.model_id.as_str().trim())
            .await?
            .context("Route missing after put")
    }

    async fn delete(&self, route_id: &str) -> anyhow::Result<()> {
        let mut tx = self.pool.begin_write().await?;
        sqlx::query("DELETE FROM models WHERE model_id = ?")
            .bind(route_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn target(provider_id: &str, model: &str) -> crate::db::models::CreateTarget {
        crate::db::models::CreateTarget {
            enabled: true,
            provider_id: provider_id.into(),
            worker_id: None,
            worker_engine_id: None,
            model: model.into(),
            priority: Some(0),
            first_token_timeout_ms: None,
            target_retry_budget: None,
            target_cooldown_ms: None,
            max_queue_wait_ms: None,
            config_mode: None,
            thinking_level_map: Vec::new(),
        }
    }

    #[tokio::test]
    async fn failed_route_put_keeps_the_previous_aggregate() {
        let pool = crate::test_support::migrated_sqlite_pool_unleased()
            .await
            .expect("SQLite pool");
        sqlx::query(
            "INSERT INTO providers (
                id, name, protocol, base_url, api_key, auth_mode
             ) VALUES ('provider-1', 'Provider 1', 'openai-compatible', 'https://example.com', '', 'apikey')",
        )
        .execute(&pool)
        .await
        .expect("Provider");
        let store = SqliteRouteStore { pool };
        let route = store
            .put(PutRoute {
                purpose: Some(crate::db::models::RoutePurpose::Inference),
                id: None,
                model_id: "atomic-route".into(),
                display_name: None,
                selection_strategy: "traffic_equalization".into(),
                is_enabled: true,
                targets: Some(vec![target("provider-1", "working-model")]),
                default_thinking_level: None,
                billing: None,
            })
            .await
            .expect("initial Route");

        let failed = store
            .put(PutRoute {
                purpose: Some(crate::db::models::RoutePurpose::Inference),
                id: Some(route.id),
                model_id: "atomic-route".into(),
                display_name: None,
                selection_strategy: "latency_preference".into(),
                is_enabled: true,
                targets: Some(vec![target("missing-provider", "broken-model")]),
                default_thinking_level: None,
                billing: None,
            })
            .await;
        assert!(failed.is_err());

        let persisted = store
            .get("atomic-route")
            .await
            .expect("get")
            .expect("Route");
        assert_eq!(persisted.balance, "traffic_equalization");
        assert_eq!(persisted.targets.len(), 1);
        assert_eq!(persisted.targets[0].provider_id().unwrap(), "provider-1");
        assert_eq!(
            persisted.targets[0].model().unwrap().as_str(),
            "working-model"
        );

        sqlx::query("CREATE TRIGGER reject_target_delete BEFORE DELETE ON model_backends BEGIN SELECT RAISE(FAIL, 'target deleted'); END")
            .execute(&store.pool).await.expect("delete guard");
        sqlx::query("CREATE TRIGGER reject_target_insert BEFORE INSERT ON model_backends BEGIN SELECT RAISE(FAIL, 'target inserted'); END")
            .execute(&store.pool).await.expect("insert guard");
        let updated = store
            .put(PutRoute {
                purpose: Some(crate::db::models::RoutePurpose::Inference),
                id: Some(persisted.id.clone()),
                model_id: persisted.model_id.clone(),
                display_name: Some("Renamed".into()),
                selection_strategy: "latency_preference".into(),
                is_enabled: persisted.is_enabled,
                targets: None,
                default_thinking_level: None,
                billing: None,
            })
            .await
            .expect("metadata-only patch must not write Target rows");
        assert_eq!(updated.display_name.as_deref(), Some("Renamed"));
        assert_eq!(updated.targets[0].id, persisted.targets[0].id);
        assert_eq!(
            updated.targets[0].created_at,
            persisted.targets[0].created_at
        );
    }

    #[tokio::test]
    async fn route_put_waits_for_a_concurrent_sqlite_writer() {
        let data_dir = tempfile::tempdir().expect("temporary data directory");
        let pool = crate::test_support::migrated_sqlite_file_pool(data_dir.path())
            .await
            .expect("SQLite pool");
        let mut writer = pool.begin_write().await.expect("writer transaction");
        sqlx::query(
            "INSERT INTO providers (
                id, name, protocol, base_url, api_key, auth_mode
             ) VALUES ('provider-1', 'Provider 1', 'openai-compatible', 'https://example.com', '', 'apikey')",
        )
        .execute(&mut *writer)
        .await
        .expect("Provider");
        writer.commit().await.expect("release fixture lease");
        let store = SqliteRouteStore { pool: pool.clone() };

        let mut writer = sqlx::sqlite::SqliteConnection::connect_with(&pool.connect_options())
            .await
            .expect("outside writer connection");
        let writer_tx = writer
            .begin_with("BEGIN IMMEDIATE")
            .await
            .expect("writer transaction");
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let put_task = tokio::spawn(async move {
            started_tx.send(()).expect("signal Route put start");
            store
                .put(PutRoute {
                    purpose: Some(crate::db::models::RoutePurpose::Inference),
                    id: None,
                    model_id: "concurrent-route".into(),
                    display_name: None,
                    selection_strategy: "traffic_equalization".into(),
                    is_enabled: true,
                    targets: Some(vec![target("provider-1", "provider-model")]),
                    default_thinking_level: None,
                    billing: None,
                })
                .await
        });
        started_rx.await.expect("Route put start");

        let mut put_task = put_task;
        assert!(
            tokio::time::timeout(Duration::from_millis(250), &mut put_task)
                .await
                .is_err(),
            "Route put must wait while another write transaction owns the database"
        );
        writer_tx
            .commit()
            .await
            .expect("release writer transaction");

        let route = put_task
            .await
            .expect("Route put task")
            .expect("create Route");
        assert_eq!(route.model_id, "concurrent-route");
    }
}
