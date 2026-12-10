use crate::storage::money::parse_spend_limit;

use super::*;

#[derive(Clone)]
pub(super) struct PostgresApiKeyStore {
    pub(super) pool: Pool<Postgres>,
}

#[async_trait]
impl ApiKeyStore for PostgresApiKeyStore {
    async fn list(&self) -> anyhow::Result<Vec<ApiKeyWithBindings>> {
        let rows = sqlx::query_as::<_, ApiKey>(sqlx::AssertSqlSafe(api_key_select(None)))
            .fetch_all(&self.pool)
            .await?;
        let mut model_ids = load_all_api_key_model_ids(&self.pool).await?;
        let mut spends = load_all_api_key_spends(&self.pool).await?;
        let mut items = Vec::with_capacity(rows.len());
        for row in rows {
            let key_model_ids = model_ids.remove(&row.id).unwrap_or_default();
            let mut item = api_key_with_bindings(row, key_model_ids);
            item.spend = spends.remove(&item.id).unwrap_or_default();
            items.push(item);
        }
        Ok(items)
    }

    async fn get(&self, id: &str) -> anyhow::Result<Option<ApiKeyWithBindings>> {
        let row =
            sqlx::query_as::<_, ApiKey>(sqlx::AssertSqlSafe(api_key_select(Some("WHERE id = $1"))))
                .bind(id)
                .fetch_optional(&self.pool)
                .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let model_ids = list_api_key_model_ids(&self.pool, id).await?;
        let mut item = api_key_with_bindings(row, model_ids);
        item.spend = load_api_key_spend(&self.pool, id).await?;
        Ok(Some(item))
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
        let mut tx = self.pool.begin().await?;
        sqlx::query(
    "INSERT INTO api_keys (id, token, name, rpm_limit, spend_limit_nanos, mcp_access_enabled, transparent_injection_enabled, transparent_injections, expires_at, allow_all_models) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NULLIF($9, '')::timestamptz, $10)",
            )
            .bind(&id)
            .bind(&key)
            .bind(input.name.trim())
            .bind(input.rpm_limit)
            .bind(spend_limit_nanos)
            .bind(input.mcp_access_enabled)
            .bind(input.transparent_injection_enabled)
            .bind(sqlx::types::Json(&input.transparent_injections))
            .bind(input.expires_at.as_deref().map(str::trim).unwrap_or(""))
            .bind(allow_all_models)
            .execute(&mut *tx)
            .await?;
        replace_api_key_models_tx(&mut tx, &id, &model_ids).await?;
        tx.commit().await?;
        self.get(&id).await?.context("api key missing after create")
    }

    async fn update(&self, id: &str, input: UpdateApiKey) -> anyhow::Result<ApiKeyWithBindings> {
        let mut tx = self.pool.begin().await?;
        let current = sqlx::query_as::<_, ApiKey>(sqlx::AssertSqlSafe(api_key_select(Some(
            "WHERE id = $1 FOR UPDATE",
        ))))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .context("api key not found for update")?;
        let merged = crate::storage::merge_api_key_update(current, input)?;

        sqlx::query(
    "UPDATE api_keys SET token=$1, name=$2, rpm_limit=$3, spend_limit_nanos=$4, is_enabled=$5, mcp_access_enabled=$6, transparent_injection_enabled=$7, transparent_injections=$8, expires_at=NULLIF($9, '')::timestamptz, allow_all_models=$10, updated_at=CURRENT_TIMESTAMP WHERE id=$11",
            )
            .bind(&merged.token)
            .bind(merged.name.trim())
            .bind(merged.rpm_limit)
            .bind(merged.spend_limit_nanos)
            .bind(merged.is_enabled)
            .bind(merged.mcp_access_enabled)
            .bind(merged.transparent_injection_enabled)
            .bind(sqlx::types::Json(&merged.transparent_injections))
            .bind(merged.expires_at.as_deref().map(str::trim).unwrap_or(""))
            .bind(merged.allow_all_models)
            .bind(id)
            .execute(&mut *tx)
            .await?;

        if let Some(model_ids) = merged.model_ids.as_deref() {
            replace_api_key_models_tx(&mut tx, id, model_ids).await?;
        }
        tx.commit().await?;
        self.get(id).await?.context("api key missing after update")
    }

    async fn delete(&self, id: &str) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM api_keys WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn exists_by_name(&self, name: &str, exclude_id: Option<&str>) -> anyhow::Result<bool> {
        let row = if let Some(exclude_id) = exclude_id {
            sqlx::query_scalar::<_, String>(
        "SELECT id FROM api_keys WHERE lower(trim(name)) = lower(trim($1)) AND id != $2 LIMIT 1",
                    )
                    .bind(name)
                    .bind(exclude_id)
                    .fetch_optional(&self.pool)
                    .await?
        } else {
            sqlx::query_scalar::<_, String>(
                "SELECT id FROM api_keys WHERE lower(trim(name)) = lower(trim($1)) LIMIT 1",
            )
            .bind(name)
            .fetch_optional(&self.pool)
            .await?
        };
        Ok(row.is_some())
    }

    async fn exists_by_key(&self, key: &str, exclude_id: Option<&str>) -> anyhow::Result<bool> {
        let row = if let Some(exclude_id) = exclude_id {
            sqlx::query_scalar::<_, String>(
                "SELECT id FROM api_keys WHERE token = $1 AND id != $2 LIMIT 1",
            )
            .bind(key)
            .bind(exclude_id)
            .fetch_optional(&self.pool)
            .await?
        } else {
            sqlx::query_scalar::<_, String>("SELECT id FROM api_keys WHERE token = $1 LIMIT 1")
                .bind(key)
                .fetch_optional(&self.pool)
                .await?
        };
        Ok(row.is_some())
    }
}

#[derive(Clone)]
pub(super) struct PostgresAuthAccessStore {
    pub(super) pool: Pool<Postgres>,
}

#[async_trait]
impl AuthAccessStore for PostgresAuthAccessStore {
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
            >("SELECT id, name, is_enabled, to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS expires_at, rpm_limit, spend_limit_nanos, transparent_injection_enabled, transparent_injections, allow_all_models FROM api_keys WHERE token = $1")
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
        >(
            "SELECT id, name, is_enabled, to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS expires_at, rpm_limit, spend_limit_nanos, transparent_injection_enabled, transparent_injections, allow_all_models FROM api_keys WHERE id = $1",
        )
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
        WHERE id = $1
          AND (
              allow_all_models = TRUE
              OR EXISTS (
                  SELECT 1 FROM api_key_models WHERE api_key_id = $1 AND model_id = $2
              )
          )
    )",
        )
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
    pool: &Pool<Postgres>,
    api_key_id: &str,
) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar::<_, String>(
        "SELECT model_id FROM api_key_models WHERE api_key_id = $1 ORDER BY model_id ASC",
    )
    .bind(api_key_id)
    .fetch_all(pool)
    .await?)
}

async fn replace_api_key_models_tx(
    tx: &mut sqlx::PgConnection<'_>,
    api_key_id: &str,
    model_ids: &[String],
) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM api_key_models WHERE api_key_id = $1")
        .bind(api_key_id)
        .execute(&mut *tx)
        .await?;

    for model_id in crate::storage::normalized_api_key_model_ids(model_ids) {
        sqlx::query(
            "INSERT INTO api_key_models (api_key_id, model_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
        .bind(api_key_id)
        .bind(model_id)
        .execute(&mut *tx)
        .await?;
    }

    Ok(())
}

async fn load_api_key_spend(
    pool: &Pool<Postgres>,
    id: &str,
) -> anyhow::Result<crate::storage::traits::ApiKeySpend> {
    let row: Option<(i64, i64, Option<String>)> = sqlx::query_as(
        "SELECT spent_custom_nanos, spent_usd_unconverted_nanos, reset_at \
         FROM api_key_spend WHERE api_key_id = $1",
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
    pool: &Pool<Postgres>,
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
    pool: &Pool<Postgres>,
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
    use sqlx::postgres::PgPoolOptions;

    use super::*;

    #[tokio::test]
    async fn postgres_api_key_model_scope_persists_empty_restricted_allowlist() -> anyhow::Result<()>
    {
        let Ok(url) = std::env::var("DB_URL") else {
            eprintln!("skip PostgreSQL api key verification: DB_URL is not set");
            return Ok(());
        };
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await?;
        let schema = format!("stravia_api_key_test_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let options: sqlx::postgres::PgConnectOptions = url.parse()?;
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.options([("search_path", schema.as_str())]))
            .await?;

        let result = async {
            crate::migrations::migrate_postgres(&pool, None).await?;
            let keys = PostgresApiKeyStore { pool: pool.clone() };
            let auth = PostgresAuthAccessStore { pool: pool.clone() };

            let zero = keys
                .create(CreateApiKey {
                    key: None,
                    name: "pg-zero-models".into(),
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

            let widened = keys
                .update(
                    &zero.id,
                    UpdateApiKey {
                        key: None,
                        name: None,
                        rpm_limit: None,
                        spend_limit: None,
                        is_enabled: None,
                        mcp_access_enabled: None,
                        transparent_injection_enabled: None,
                        transparent_injections: None,
                        expires_at: None,
                        allow_all_models: Some(true),
                        model_ids: None,
                    },
                )
                .await?;
            assert!(widened.allow_all_models);
            assert!(auth.model_access_allowed(&zero.id, "any-route").await?);

            let narrowed = keys
                .update(
                    &zero.id,
                    UpdateApiKey {
                        key: None,
                        name: None,
                        rpm_limit: None,
                        spend_limit: None,
                        is_enabled: None,
                        mcp_access_enabled: None,
                        transparent_injection_enabled: None,
                        transparent_injections: None,
                        expires_at: None,
                        allow_all_models: Some(false),
                        model_ids: Some(Vec::new()),
                    },
                )
                .await?;
            assert!(!narrowed.allow_all_models);
            assert!(narrowed.model_ids.is_empty());
            assert!(!auth.model_access_allowed(&zero.id, "any-route").await?);
            Ok::<_, anyhow::Error>(())
        }
        .await;

        pool.close().await;
        let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA IF EXISTS {schema} CASCADE"
        )))
        .execute(&admin)
        .await;
        admin.close().await;
        result
    }
}
