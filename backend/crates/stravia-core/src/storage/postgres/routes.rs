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
pub(super) struct PostgresRouteStore {
    pub(super) pool: Pool<Postgres>,
}

impl PostgresRouteStore {
    async fn load_routes(&self, active_only: bool) -> anyhow::Result<Vec<RouteConfig>> {
        let mut conn = self.pool.acquire().await?;
        load_routes(&mut conn, active_only).await
    }

    async fn load_route(&self, route_id: &str) -> anyhow::Result<Option<RouteConfig>> {
        let mut conn = self.pool.acquire().await?;
        load_route(&mut conn, route_id).await
    }
}

/// Load Route rows together with their Targets on an existing connection, so a
/// caller transaction reads the same snapshot it is about to commit.
pub(super) async fn load_routes(
    conn: &mut sqlx::PgConnection<'_>,
    active_only: bool,
) -> anyhow::Result<Vec<RouteConfig>> {
    let where_clause = if active_only { " WHERE is_enabled" } else { "" };
    let sql = format!(
        "SELECT id, model_id, display_name, purpose, default_thinking_level, \
         billing_json, balance, is_enabled, \
         to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS created_at \
         FROM models{where_clause} ORDER BY created_at DESC"
    );
    let mut routes = sqlx::query_as::<_, RouteRow>(sqlx::AssertSqlSafe(sql))
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .map(RouteRow::into_route)
        .collect::<Vec<_>>();
    let mut targets_by_route = load_targets_for_routes(
        conn,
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
    conn: &mut sqlx::PgConnection<'_>,
    route_storage_ids: &[&str],
) -> anyhow::Result<std::collections::HashMap<String, Vec<TargetConfig>>> {
    let mut grouped: std::collections::HashMap<String, Vec<TargetConfig>> =
        std::collections::HashMap::with_capacity(route_storage_ids.len());
    if route_storage_ids.is_empty() {
        return Ok(grouped);
    }
    for chunk in route_storage_ids.chunks(400) {
        let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new(
            "SELECT id, model_id, backend_kind, provider_id, worker_id, worker_engine_id, model, \
             enabled, priority, first_token_timeout_ms, target_retry_budget, target_cooldown_ms, \
             config_mode, to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS created_at, \
             thinking_level_map, max_queue_wait_ms \
             FROM model_backends WHERE model_id IN (",
        );
        let mut separated = query.separated(", ");
        for id in chunk {
            separated.push_bind(*id);
        }
        separated.push_unseparated(") ORDER BY model_id ASC, priority DESC, created_at ASC");
        let rows = query
            .build_query_as::<TargetRow>()
            .fetch_all(&mut *conn)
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
    conn: &mut sqlx::PgConnection<'_>,
    route_storage_id: &str,
) -> anyhow::Result<Vec<TargetConfig>> {
    sqlx::query_as::<_, TargetRow>(
        "SELECT id, model_id, backend_kind, provider_id, worker_id, worker_engine_id, model, \
         enabled, priority, first_token_timeout_ms, target_retry_budget, target_cooldown_ms, \
         config_mode, to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS created_at, \
         thinking_level_map, max_queue_wait_ms \
         FROM model_backends WHERE model_id = $1 ORDER BY priority DESC, created_at ASC",
    )
    .bind(route_storage_id)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(TargetRow::try_into_target)
    .collect()
}

pub(super) async fn load_route(
    conn: &mut sqlx::PgConnection<'_>,
    route_id: &str,
) -> anyhow::Result<Option<RouteConfig>> {
    let route = sqlx::query_as::<_, RouteRow>(
        "SELECT id, model_id, display_name, purpose, default_thinking_level, \
         billing_json, balance, is_enabled, \
         to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS created_at \
         FROM models WHERE model_id = $1",
    )
    .bind(route_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(route) = route else {
        return Ok(None);
    };
    let mut route = route.into_route();
    route.targets = load_targets(conn, &route.id).await?;
    route.refresh_supported_thinking_levels();
    Ok(Some(route))
}

/// 调用方已在事务中按 models → model_backends 顺序阻止并发 Route 写入；
/// 此处读取最新绑定（含禁用项），只更新 Generated 行，不重建 Target。
pub(super) async fn refresh_generated_target_maps(
    conn: &mut sqlx::PgConnection<'_>,
    provider_id: &str,
    provider_model_id: &str,
    metadata: &crate::provider_models::ProviderModelMetadata,
    generated: &[crate::thinking::ThinkingLevelMapping],
    validate_map: &crate::provider_models::ProviderModelThinkingMapValidator<'_>,
) -> anyhow::Result<()> {
    let targets = sqlx::query_as::<_, (
        String,
        sqlx::types::Json<Vec<crate::thinking::ThinkingLevelMapping>>,
    )>(
        "SELECT mb.id, mb.thinking_level_map FROM model_backends mb JOIN models m ON m.id = mb.model_id WHERE mb.backend_kind = 'provider' AND mb.provider_id = $1 AND mb.model = $2 AND m.purpose = 'inference' ORDER BY mb.id",
    )
    .bind(provider_id)
    .bind(provider_model_id)
    .fetch_all(&mut *conn)
    .await?;
    for (id, map) in targets {
        let mut map = map.0;
        let changed = crate::thinking::refresh_generated_thinking_level_map(&mut map, generated)?;
        validate_map(provider_model_id, metadata, &map)?;
        if changed {
            sqlx::query("UPDATE model_backends SET thinking_level_map = $1 WHERE id = $2")
                .bind(sqlx::types::Json(&map))
                .bind(&id)
                .execute(&mut *conn)
                .await?;
        }
    }
    Ok(())
}

#[async_trait]
impl RouteStore for PostgresRouteStore {
    async fn list(&self) -> anyhow::Result<Vec<RouteConfig>> {
        self.load_routes(false).await
    }

    async fn list_active(&self) -> anyhow::Result<Vec<RouteConfig>> {
        self.load_routes(true).await
    }

    async fn get(&self, route_id: &str) -> anyhow::Result<Option<RouteConfig>> {
        self.load_route(route_id).await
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
        let mut tx = self.pool.begin().await?;
        let conflict = sqlx::query_scalar::<_, String>(
            "SELECT id FROM models WHERE model_id = $1 AND id != $2 LIMIT 1",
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
                "UPDATE models SET model_id = $1, display_name = $2, balance = $3, is_enabled = $4, default_thinking_level = $5, purpose = $6, billing_json = CASE WHEN $7 THEN $8 ELSE billing_json END WHERE id = $9",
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
                "INSERT INTO models (id, model_id, display_name, balance, is_enabled, default_thinking_level, purpose, billing_json) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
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
                 config_mode, to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS created_at, \
                 thinking_level_map, max_queue_wait_ms FROM model_backends WHERE model_id = $1",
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
                    sqlx::query("DELETE FROM model_backends WHERE id = $1")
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
                    "INSERT INTO model_backends (id, model_id, backend_kind, provider_id, worker_id, worker_engine_id, model, enabled, priority, first_token_timeout_ms, target_retry_budget, target_cooldown_ms, config_mode, thinking_level_map, max_queue_wait_ms) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15) ON CONFLICT(id) DO UPDATE SET backend_kind = EXCLUDED.backend_kind, provider_id = EXCLUDED.provider_id, worker_id = EXCLUDED.worker_id, worker_engine_id = EXCLUDED.worker_engine_id, model = EXCLUDED.model, enabled = EXCLUDED.enabled, priority = EXCLUDED.priority, first_token_timeout_ms = EXCLUDED.first_token_timeout_ms, target_retry_budget = EXCLUDED.target_retry_budget, target_cooldown_ms = EXCLUDED.target_cooldown_ms, config_mode = EXCLUDED.config_mode, thinking_level_map = EXCLUDED.thinking_level_map, max_queue_wait_ms = EXCLUDED.max_queue_wait_ms",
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
        sqlx::query("DELETE FROM models WHERE model_id = $1")
            .bind(route_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}
