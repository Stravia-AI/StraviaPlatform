use crate::db::models::RoutePurpose;
use crate::storage::sql::routes::{RouteRow, TargetRow, TextTargetRow};
use stravia_runtime_contract::thinking::ThinkingLevel;

use super::*;

use crate::db::models::{
    DEFAULT_FIRST_TOKEN_TIMEOUT_MS, DEFAULT_TARGET_COOLDOWN_MS, DEFAULT_TARGET_PRIORITY,
    DEFAULT_TARGET_RETRY_BUDGET, PutRoute, RouteConfig, TargetConfig,
};
use crate::storage::traits::RouteStore;

// 所有绑定写入依次锁 Provider、Route、Target。不存在的行由唯一索引仲裁。
async fn lock_routes(
    conn: &mut Connection,
    routes: &[PutRoute],
    models: &[crate::provider_models::NewProviderModelRecord],
) -> anyhow::Result<()> {
    let mut providers = models
        .iter()
        .map(|m| m.provider_id.as_str())
        .collect::<Vec<_>>();
    for target in routes.iter().filter_map(|r| r.targets.as_ref()).flatten() {
        if target.worker_id.is_none() {
            providers.push(target.provider_id.trim());
        }
    }
    sqlx::query("SELECT id FROM providers WHERE id = ANY($1) ORDER BY id FOR UPDATE")
        .bind(providers)
        .execute(&mut *conn)
        .await
        .map_err(map_sqlx_error)?;
    let ids = routes
        .iter()
        .filter_map(|r| r.id.as_ref().map(|id| id.as_str()))
        .collect::<Vec<_>>();
    sqlx::query("SELECT id FROM models WHERE id = ANY($1) ORDER BY id FOR UPDATE")
        .bind(ids)
        .execute(&mut *conn)
        .await
        .map_err(map_sqlx_error)?;
    Ok(())
}

// Provider 父行已锁，新的绑定不能越过此处。重新读取等待期间完成的改绑。
pub(super) async fn lock_bound_routes(
    conn: &mut Connection,
    provider_id: &str,
) -> anyhow::Result<()> {
    sqlx::query("SELECT id FROM models WHERE id IN (SELECT model_id FROM model_backends WHERE provider_id=$1) ORDER BY id FOR UPDATE").bind(provider_id).execute(&mut *conn).await.map_err(map_sqlx_error)?;
    sqlx::query("SELECT id FROM model_backends WHERE provider_id=$1 ORDER BY id FOR UPDATE")
        .bind(provider_id)
        .execute(&mut *conn)
        .await
        .map_err(map_sqlx_error)?;
    Ok(())
}
impl Pg18DomainStore {
    async fn load_routes(&self, active_only: bool) -> anyhow::Result<Vec<RouteConfig>> {
        let mut conn = self
            .pool
            .primary()
            .acquire()
            .await
            .map_err(map_sqlx_error)?;
        load_routes(&mut conn, active_only).await
    }

    async fn load_route(&self, route_id: &str) -> anyhow::Result<Option<RouteConfig>> {
        let mut conn = self
            .pool
            .primary()
            .acquire()
            .await
            .map_err(map_sqlx_error)?;
        load_route(&mut conn, route_id).await
    }
}

/// Load Route rows together with their Targets on an existing connection, so a
/// caller transaction reads the same snapshot it is about to commit.
pub(super) async fn load_routes(
    conn: &mut Connection,
    active_only: bool,
) -> anyhow::Result<Vec<RouteConfig>> {
    let mut routes = sqlx::query_as::<_, RouteRow>(
        "SELECT id, model_id, display_name, purpose, default_thinking_level, billing_json, balance, is_enabled,
         to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS created_at
         FROM models WHERE NOT $1 OR is_enabled ORDER BY models.created_at DESC, models.id DESC")
        .bind(active_only)
        .fetch_all(&mut *conn)
        .await.map_err(map_sqlx_error)?
        .into_iter()
        .map(RouteRow::into_route)
        .collect::<Vec<_>>();
    let mut targets_by_route = load_targets_for_routes(
        conn,
        &routes
            .iter()
            .map(|route| route.id.as_str())
            .collect::<Vec<_>>(),
    )
    .await?;
    for route in &mut routes {
        route.targets = targets_by_route
            .remove(route.id.as_str())
            .unwrap_or_default();
        route.refresh_supported_thinking_levels();
    }
    Ok(routes)
}

async fn load_targets_for_routes(
    conn: &mut Connection,
    route_storage_ids: &[&str],
) -> anyhow::Result<std::collections::HashMap<String, Vec<TargetConfig>>> {
    let mut grouped: std::collections::HashMap<String, Vec<TargetConfig>> =
        std::collections::HashMap::with_capacity(route_storage_ids.len());
    if route_storage_ids.is_empty() {
        return Ok(grouped);
    }
    let rows = sqlx::query_as::<_,TargetRow>(
            "SELECT id, model_id, backend_kind, provider_id, worker_id, worker_engine_id, model, \
             enabled, priority, first_token_timeout_ms, target_retry_budget, target_cooldown_ms, \
             config_mode, to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS created_at, \
             thinking_level_map, max_queue_wait_ms FROM model_backends WHERE model_id = ANY($1) ORDER BY model_id ASC, priority DESC, model_backends.created_at ASC, id")
            .bind(route_storage_ids)
            .fetch_all(&mut *conn)
            .await.map_err(map_sqlx_error)?;
    for row in rows {
        let route_id = row.model_id.clone();
        let target = row.try_into_target()?;
        grouped.entry(route_id).or_default().push(target);
    }
    Ok(grouped)
}

async fn load_targets(
    conn: &mut Connection,
    route_storage_id: &str,
) -> anyhow::Result<Vec<TargetConfig>> {
    sqlx::query_as::<_, TargetRow>(
        "SELECT id, model_id, backend_kind, provider_id, worker_id, worker_engine_id, model, \
         enabled, priority, first_token_timeout_ms, target_retry_budget, target_cooldown_ms, \
         config_mode, to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS created_at, \
         thinking_level_map, max_queue_wait_ms \
         FROM model_backends WHERE model_id = $1 ORDER BY priority DESC, model_backends.created_at ASC, id",
    )
    .bind(route_storage_id)
    .fetch_all(&mut *conn)
    .await.map_err(map_sqlx_error)?
    .into_iter()
    .map(TargetRow::try_into_target)
    .collect()
}

pub(super) async fn load_route(
    conn: &mut Connection,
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
    .await
    .map_err(map_sqlx_error)?;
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
    conn: &mut Connection,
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
    .await.map_err(map_sqlx_error)?;
    for (id, map) in targets {
        let mut map = map.0;
        let changed = crate::thinking::refresh_generated_thinking_level_map(&mut map, generated)?;
        validate_map(provider_model_id, metadata, &map)?;
        if changed {
            sqlx::query("UPDATE model_backends SET thinking_level_map = $1 WHERE id = $2")
                .bind(sqlx::types::Json(&map))
                .bind(&id)
                .execute(&mut *conn)
                .await
                .map_err(map_sqlx_error)?;
        }
    }
    Ok(())
}

#[async_trait]
impl RouteStore for Pg18DomainStore {
    async fn list(&self) -> anyhow::Result<Vec<RouteConfig>> {
        self.load_routes(false).await
    }

    async fn list_active(&self) -> anyhow::Result<Vec<RouteConfig>> {
        self.load_routes(true).await
    }

    async fn get(&self, route_id: &str) -> anyhow::Result<Option<RouteConfig>> {
        self.load_route(route_id).await
    }

    async fn text_space_id(&self, route_key: &str) -> anyhow::Result<Option<String>> {
        Ok(
            sqlx::query_scalar("SELECT embedding_space_id FROM models WHERE id=$1")
                .bind(route_key)
                .fetch_optional(self.pool.primary())
                .await
                .map_err(map_sqlx_error)?
                .flatten(),
        )
    }
    async fn put(&self, route: PutRoute) -> anyhow::Result<RouteConfig> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        lock_routes(&mut tx, std::slice::from_ref(&route), &[]).await?;
        Self::put_in(&mut tx, &route).await?;
        let saved = load_route(&mut tx, route.model_id.as_str().trim())
            .await?
            .context("Route missing after put")?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(saved)
    }

    async fn put_batch(
        &self,
        routes: Vec<PutRoute>,
        changes: crate::storage::traits::BindingChanges,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        if let Some((provider, credential)) = changes.connection {
            super::providers::insert_provider(&mut tx, &provider).await?;
            if let Some(input) = credential {
                super::oauth::write_oauth(&mut tx, &provider.id, input).await?;
            }
        }
        lock_routes(&mut tx, &routes, &changes.models).await?;
        for mut route in routes {
            if let Some(destination) = &changes.append_to {
                let current = load_route(&mut tx, route.model_id.as_str())
                    .await?
                    .context("Route removed during copy")?;
                crate::storage::traits::append_targets(&mut route, &current, destination)?;
            }
            Self::put_in(&mut tx, &route).await?;
        }
        for model in changes.models {
            super::provider_models::insert_record(&mut tx, model).await?;
        }
        for record in &changes.model_changes {
            super::provider_models::insert_change(&mut tx, record).await?;
        }
        super::provider_models::bump_config_epoch(&mut tx).await?;
        if let Some(fence) = changes.publication {
            fence.ensure_current()?;
        }
        tx.commit()
            .await
            .map_err(map_sqlx_error)
            .context(crate::storage::traits::BindingCommitUnknown)?;
        Ok(())
    }
    async fn delete(&self, route_id: &str) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM models WHERE model_id = $1")
            .bind(route_id)
            .execute(self.pool.primary())
            .await
            .map_err(map_sqlx_error)?;
        Ok(())
    }
}

impl Pg18DomainStore {
    async fn put_in(tx: &mut Connection, route: &PutRoute) -> anyhow::Result<()> {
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
        let conflict = sqlx::query_scalar::<_, String>(
            "SELECT id FROM models WHERE model_id = $1 AND id != $2 LIMIT 1",
        )
        .bind(route.model_id.as_str().trim())
        .bind(&route_storage_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        if conflict.is_some() {
            anyhow::bail!(
                "Route ID already exists: {}",
                route.model_id.as_str().trim()
            );
        }

        // 先锁定原用途，避免并发改绑后误将用途变更视为单纯停用。
        let mut verify_space = route.purpose.filter(|p| p.is_text_retrieval());
        if let Some(purpose) = verify_space
            && !route.is_enabled
            && route.targets.is_none()
            && sqlx::query(
                "SELECT 1 FROM models m \
                 WHERE m.id = $1 AND m.purpose = $2 AND m.embedding_space_id IS NOT NULL FOR UPDATE",
            )
            .bind(&route_storage_id)
            .bind(purpose.as_str())
            .fetch_optional(&mut *tx)
            .await.map_err(map_sqlx_error)?
            .is_some()
        {
            verify_space = None;
        }

        if route.id.is_some() {
            let updated = sqlx::query(
                "UPDATE models SET model_id = $1, display_name = $2, balance = $3, is_enabled = $4, default_thinking_level = $5, purpose = $6, embedding_space_id = CASE WHEN $6 IN ('embedding','rerank') THEN embedding_space_id END, billing_json = CASE WHEN $7 THEN $8 ELSE billing_json END WHERE id = $9",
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
            .await.map_err(map_sqlx_error)?;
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
            .await.map_err(map_sqlx_error)?;
        }

        if let Some(targets) = route.targets.as_ref() {
            let existing = sqlx::query_as::<_, TargetRow>(
                "SELECT id, model_id, backend_kind, provider_id, worker_id, worker_engine_id, model, \
                 enabled, priority, first_token_timeout_ms, target_retry_budget, target_cooldown_ms, \
                 config_mode, to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS created_at, \
                 thinking_level_map, max_queue_wait_ms FROM model_backends WHERE model_id = $1 ORDER BY id FOR UPDATE",
            )
            .bind(&route_storage_id)
            .fetch_all(&mut *tx)
            .await.map_err(map_sqlx_error)?;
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
                        .await
                        .map_err(map_sqlx_error)?;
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
                .await.map_err(map_sqlx_error)?;
            }
        }

        if let Some(purpose) = verify_space {
            // 上面的 models 行锁串行化同路由保存；库存行共享锁阻止核验后、提交前发生漂移。
            let frozen: Option<String> =
                sqlx::query_scalar("SELECT embedding_space_id FROM models WHERE id = $1")
                    .bind(&route_storage_id)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(map_sqlx_error)?;
            let targets = sqlx::query_as::<_, TextTargetRow>(
                "SELECT b.worker_engine_id, (SELECT w.capabilities_json FROM worker_models w \
                 WHERE w.worker_id = b.worker_id AND w.engine_id = b.worker_engine_id \
                 AND w.model_id = b.model FOR SHARE) AS capabilities \
                 FROM model_backends b WHERE b.model_id = $1",
            )
            .bind(&route_storage_id)
            .fetch_all(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;
            if let Some(space) = crate::storage::checked_text_space(
                purpose,
                frozen.as_deref(),
                targets.iter().map(TextTargetRow::model),
            )? {
                sqlx::query("UPDATE models SET embedding_space_id=$2 WHERE id=$1")
                    .bind(&route_storage_id)
                    .bind(space)
                    .execute(&mut *tx)
                    .await
                    .map_err(map_sqlx_error)?;
            }
        }
        Ok(())
    }
}
