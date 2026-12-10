use crate::storage::money::parse_spend_limit;

use super::*;

#[derive(Clone)]
pub(super) struct SqliteApiKeyStore {
    pub(super) pool: SqlitePool,
}

#[async_trait]
impl ApiKeyStore for SqliteApiKeyStore {
    async fn list(&self) -> anyhow::Result<Vec<ApiKeyWithBindings>> {
        let rows = sqlx::query_as::<_, ApiKey>(
    "SELECT id, token, name, rpm_limit, spend_limit_nanos, is_enabled, mcp_access_enabled, transparent_injection_enabled, transparent_injections, expires_at, created_at, updated_at, allow_all_models FROM api_keys ORDER BY created_at DESC",
            )
            .fetch_all(&self.pool)
            .await?;

        let mut model_ids = load_all_api_key_model_ids(&self.pool).await?;
        let mut spends = load_all_api_key_spends(&self.pool).await?;
        let mut items = Vec::with_capacity(rows.len());
        for row in rows {
            let key_model_ids = model_ids.remove(&row.id).unwrap_or_default();
            let spend = spends.remove(&row.id).unwrap_or_default();
            items.push(ApiKeyWithBindings {
                id: row.id,
                token: row.token,
                name: row.name,
                rpm_limit: row.rpm_limit,
                spend_limit_nanos: row.spend_limit_nanos,
                spend,
                is_enabled: row.is_enabled,
                mcp_access_enabled: row.mcp_access_enabled,
                transparent_injection_enabled: row.transparent_injection_enabled,
                transparent_injections: row.transparent_injections,
                expires_at: row.expires_at,
                created_at: row.created_at,
                updated_at: row.updated_at,
                allow_all_models: row.allow_all_models,
                model_ids: key_model_ids,
            });
        }
        Ok(items)
    }

    async fn get(&self, id: &str) -> anyhow::Result<Option<ApiKeyWithBindings>> {
        let row = sqlx::query_as::<_, ApiKey>(
    "SELECT id, token, name, rpm_limit, spend_limit_nanos, is_enabled, mcp_access_enabled, transparent_injection_enabled, transparent_injections, expires_at, created_at, updated_at, allow_all_models FROM api_keys WHERE id = ?",
            )
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;

        let Some(row) = row else {
            return Ok(None);
        };
        let model_ids = list_api_key_model_ids(&self.pool, id).await?;
        let spend = load_api_key_spend(&self.pool, id).await?;
        Ok(Some(ApiKeyWithBindings {
            id: row.id,
            token: row.token,
            name: row.name,
            rpm_limit: row.rpm_limit,
            spend_limit_nanos: row.spend_limit_nanos,
            spend,
            is_enabled: row.is_enabled,
            mcp_access_enabled: row.mcp_access_enabled,
            transparent_injection_enabled: row.transparent_injection_enabled,
            transparent_injections: row.transparent_injections,
            expires_at: row.expires_at,
            created_at: row.created_at,
            updated_at: row.updated_at,
            allow_all_models: row.allow_all_models,
            model_ids,
        }))
    }

    async fn create(&self, input: CreateApiKey) -> anyhow::Result<ApiKeyWithBindings> {
        let id = stravia_runtime_contract::identifier::new_type_id(
            stravia_runtime_contract::identifier::prefix::KEY,
        );
        let key = input
            .key
            .unwrap_or_else(|| format!("sk-{}", uuid::Uuid::new_v4().simple()));
        let spend_limit_nanos = parse_spend_limit(input.spend_limit.as_deref())?;
        let (allow_all_models, model_ids) =
            crate::storage::resolve_create_model_scope(input.allow_all_models, &input.model_ids)?;
        let mut connection = self.pool.begin_write().await?;
        sqlx::query(
    "INSERT INTO api_keys (id, token, name, rpm_limit, spend_limit_nanos, mcp_access_enabled, transparent_injection_enabled, transparent_injections, expires_at, allow_all_models) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&id)
            .bind(&key)
            .bind(input.name.trim())
            .bind(input.rpm_limit)
            .bind(spend_limit_nanos)
            .bind(input.mcp_access_enabled)
            .bind(input.transparent_injection_enabled)
            .bind(sqlx::types::Json(&input.transparent_injections))
            .bind(input.expires_at.as_ref().map(|v| v.trim()).filter(|v| !v.is_empty()))
            .bind(allow_all_models)
            .execute(&mut *connection)
            .await?;
        replace_api_key_models_tx(&mut connection, &id, &model_ids).await?;
        connection.commit().await?;
        self.get(&id).await?.context("api key missing after create")
    }

    async fn update(&self, id: &str, input: UpdateApiKey) -> anyhow::Result<ApiKeyWithBindings> {
        let mut connection = self.pool.begin_write().await?;
        let current = sqlx::query_as::<_, ApiKey>(
    "SELECT id, token, name, rpm_limit, spend_limit_nanos, is_enabled, mcp_access_enabled, transparent_injection_enabled, transparent_injections, expires_at, created_at, updated_at, allow_all_models FROM api_keys WHERE id = ?",
            )
            .bind(id)
            .fetch_optional(&mut *connection)
            .await?
            .context("api key not found for update")?;

        let merged = crate::storage::merge_api_key_update(current, input)?;

        sqlx::query(
    "UPDATE api_keys SET token=?, name=?, rpm_limit=?, spend_limit_nanos=?, is_enabled=?, mcp_access_enabled=?, transparent_injection_enabled=?, transparent_injections=?, expires_at=?, allow_all_models=?, updated_at=datetime('now') WHERE id=?",
            )
            .bind(&merged.token)
            .bind(merged.name.trim())
            .bind(merged.rpm_limit)
            .bind(merged.spend_limit_nanos)
            .bind(merged.is_enabled)
            .bind(merged.mcp_access_enabled)
            .bind(merged.transparent_injection_enabled)
            .bind(sqlx::types::Json(&merged.transparent_injections))
            .bind(merged.expires_at.as_ref().map(|v| v.trim()).filter(|v| !v.is_empty()))
            .bind(merged.allow_all_models)
            .bind(id)
            .execute(&mut *connection)
            .await?;
        if let Some(model_ids) = merged.model_ids.as_deref() {
            replace_api_key_models_tx(&mut connection, id, model_ids).await?;
        }
        connection.commit().await?;

        self.get(id).await?.context("api key missing after update")
    }

    async fn delete(&self, id: &str) -> anyhow::Result<()> {
        let mut connection = self.pool.begin_write().await?;
        sqlx::query("DELETE FROM api_keys WHERE id = ?")
            .bind(id)
            .execute(&mut *connection)
            .await?;
        connection.commit().await?;
        Ok(())
    }

    async fn exists_by_name(&self, name: &str, exclude_id: Option<&str>) -> anyhow::Result<bool> {
        let sql = if exclude_id.is_some() {
            "SELECT id FROM api_keys WHERE lower(trim(name)) = lower(trim(?)) AND id != ? LIMIT 1"
        } else {
            "SELECT id FROM api_keys WHERE lower(trim(name)) = lower(trim(?)) LIMIT 1"
        };

        let row = if let Some(exclude_id) = exclude_id {
            sqlx::query_scalar::<_, String>(sql)
                .bind(name)
                .bind(exclude_id)
                .fetch_optional(&self.pool)
                .await?
        } else {
            sqlx::query_scalar::<_, String>(sql)
                .bind(name)
                .fetch_optional(&self.pool)
                .await?
        };
        Ok(row.is_some())
    }

    async fn exists_by_key(&self, key: &str, exclude_id: Option<&str>) -> anyhow::Result<bool> {
        let row = if let Some(exclude_id) = exclude_id {
            sqlx::query_scalar::<_, String>(
                "SELECT id FROM api_keys WHERE token = ? AND id != ? LIMIT 1",
            )
            .bind(key)
            .bind(exclude_id)
            .fetch_optional(&self.pool)
            .await?
        } else {
            sqlx::query_scalar::<_, String>("SELECT id FROM api_keys WHERE token = ? LIMIT 1")
                .bind(key)
                .fetch_optional(&self.pool)
                .await?
        };
        Ok(row.is_some())
    }
}

#[derive(Clone)]
pub(super) struct SqliteAuthAccessStore {
    pub(super) pool: SqlitePool,
}

#[async_trait]
impl AuthAccessStore for SqliteAuthAccessStore {
    async fn find_api_key(&self, raw_key: &str) -> anyhow::Result<Option<ApiKeyAccessRecord>> {
        let row = sqlx::query_as::<
    _,
    (
        String,
        String,
        bool,
        Option<String>,
        Option<i32>,
        Option<i64>,
        bool,
        sqlx::types::Json<TransparentInjectionSet>,
        bool,
    ),
            >("SELECT id, name, is_enabled, expires_at, rpm_limit, spend_limit_nanos, transparent_injection_enabled, transparent_injections, allow_all_models FROM api_keys WHERE token = ?")
            .bind(raw_key)
            .fetch_optional(&self.pool)
            .await?;

        Ok(row.map(
            |(
                id,
                name,
                is_enabled,
                expires_at,
                rpm_limit,
                spend_limit_nanos,
                transparent_injection_enabled,
                transparent_injections,
                allow_all_models,
            )| ApiKeyAccessRecord {
                id,
                name,
                is_enabled,
                expires_at,
                rpm_limit,
                spend_limit_nanos,
                transparent_injection_enabled,
                transparent_injections: transparent_injections.into_inner(),
                allow_all_models,
            },
        ))
    }

    async fn find_api_key_by_id(&self, id: &str) -> anyhow::Result<Option<ApiKeyAccessRecord>> {
        let row = sqlx::query_as::<
            _,
            (
                String,
                String,
                bool,
                Option<String>,
                Option<i32>,
                Option<i64>,
                bool,
                sqlx::types::Json<TransparentInjectionSet>,
                bool,
            ),
        >("SELECT id, name, is_enabled, expires_at, rpm_limit, spend_limit_nanos, transparent_injection_enabled, transparent_injections, allow_all_models FROM api_keys WHERE id = ?")
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(
            |(
                id,
                name,
                is_enabled,
                expires_at,
                rpm_limit,
                spend_limit_nanos,
                transparent_injection_enabled,
                transparent_injections,
                allow_all_models,
            )| ApiKeyAccessRecord {
                id,
                name,
                is_enabled,
                expires_at,
                rpm_limit,
                spend_limit_nanos,
                transparent_injection_enabled,
                transparent_injections: transparent_injections.into_inner(),
                allow_all_models,
            },
        ))
    }

    async fn model_access_allowed(&self, api_key_id: &str, model_id: &str) -> anyhow::Result<bool> {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (
        SELECT 1 FROM api_keys
        WHERE id = ?
          AND (
              allow_all_models = 1
              OR EXISTS (
                  SELECT 1 FROM api_key_models WHERE api_key_id = ? AND model_id = ?
              )
          )
    )",
        )
        .bind(api_key_id)
        .bind(api_key_id)
        .bind(model_id)
        .fetch_one(&self.pool)
        .await
        .map_err(Into::into)
    }

    async fn list_bound_model_ids(&self, api_key_id: &str) -> anyhow::Result<Vec<String>> {
        list_api_key_model_ids(&self.pool, api_key_id).await
    }
}

pub(super) async fn list_api_key_model_ids(
    pool: &SqlitePool,
    api_key_id: &str,
) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar::<_, String>(
        "SELECT model_id FROM api_key_models WHERE api_key_id = ? ORDER BY model_id ASC",
    )
    .bind(api_key_id)
    .fetch_all(pool)
    .await?)
}

async fn replace_api_key_models_tx(
    tx: &mut sqlx::SqliteConnection<'_>,
    api_key_id: &str,
    model_ids: &[String],
) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM api_key_models WHERE api_key_id = ?")
        .bind(api_key_id)
        .execute(&mut *tx)
        .await?;

    for model_id in crate::storage::normalized_api_key_model_ids(model_ids) {
        sqlx::query("INSERT OR IGNORE INTO api_key_models (api_key_id, model_id) VALUES (?, ?)")
            .bind(api_key_id)
            .bind(model_id)
            .execute(&mut *tx)
            .await?;
    }

    Ok(())
}

async fn load_api_key_spend(
    pool: &SqlitePool,
    id: &str,
) -> anyhow::Result<crate::storage::traits::ApiKeySpend> {
    let row: Option<(i64, i64, Option<String>)> = sqlx::query_as(
        "SELECT spent_custom_nanos, spent_usd_unconverted_nanos, reset_at \
         FROM api_key_spend WHERE api_key_id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row
        .map(
            |(spent_custom_nanos, spent_usd_unconverted_nanos, reset_at)| {
                crate::storage::traits::ApiKeySpend {
                    spent_custom_nanos,
                    spent_usd_unconverted_nanos,
                    reset_at,
                }
            },
        )
        .unwrap_or_default())
}

async fn load_all_api_key_model_ids(
    pool: &SqlitePool,
) -> anyhow::Result<std::collections::HashMap<String, Vec<String>>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT api_key_id, model_id FROM api_key_models \
         ORDER BY api_key_id ASC, model_id ASC",
    )
    .fetch_all(pool)
    .await?;
    let mut by_key = std::collections::HashMap::new();
    for (api_key_id, model_id) in rows {
        by_key
            .entry(api_key_id)
            .or_insert_with(Vec::new)
            .push(model_id);
    }
    Ok(by_key)
}

async fn load_all_api_key_spends(
    pool: &SqlitePool,
) -> anyhow::Result<std::collections::HashMap<String, crate::storage::traits::ApiKeySpend>> {
    let rows: Vec<(String, i64, i64, Option<String>)> = sqlx::query_as(
        "SELECT api_key_id, spent_custom_nanos, spent_usd_unconverted_nanos, reset_at \
         FROM api_key_spend",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(api_key_id, spent_custom_nanos, spent_usd_unconverted_nanos, reset_at)| {
                (
                    api_key_id,
                    crate::storage::traits::ApiKeySpend {
                        spent_custom_nanos,
                        spent_usd_unconverted_nanos,
                        reset_at,
                    },
                )
            },
        )
        .collect())
}

#[cfg(test)]
mod tests {
    use sqlx::sqlite::SqlitePoolOptions;

    use super::*;

    #[tokio::test]
    async fn sqlite_api_key_model_scope_persists_empty_restricted_allowlist_and_trigger_enforces_bool()
    -> anyhow::Result<()> {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await?;
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&pool)
            .await?;
        crate::migrations::migrate_sqlite(&pool, None).await?;
        let keys = SqliteApiKeyStore { pool: pool.clone() };
        let auth = SqliteAuthAccessStore { pool: pool.clone() };

        let zero = keys
            .create(CreateApiKey {
                key: None,
                name: "sqlite-zero-models".into(),
                rpm_limit: None,
                spend_limit: None,
                expires_at: None,
                mcp_access_enabled: false,
                transparent_injection_enabled: false,
                transparent_injections: Default::default(),
                allow_all_models: Some(false),
                model_ids: Vec::new(),
            })
            .await?;
        assert!(!zero.allow_all_models);
        assert!(zero.model_ids.is_empty());
        assert!(
            !auth
                .find_api_key(&zero.token)
                .await?
                .expect("record")
                .allow_all_models
        );
        assert!(!auth.model_access_allowed(&zero.id, "any-route").await?);

        // Boolean trigger on `allow_all_models` rejects non-boolean values.
        assert!(
            sqlx::query("UPDATE api_keys SET allow_all_models = 2 WHERE id = ?")
                .bind(&zero.id)
                .execute(&pool)
                .await
                .is_err()
        );
        Ok(())
    }
}
