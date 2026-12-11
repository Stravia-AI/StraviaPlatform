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
        let mut spends = load_all_api_key_spends(&self.pool).await?;
        let project_names = load_all_project_names(&self.pool).await?;
        let mut items = Vec::with_capacity(rows.len());
        for row in rows {
            let mut item = api_key_with_bindings(row);
            item.project_name = project_names
                .get(&item.project_id)
                .cloned()
                .unwrap_or_default();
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
        let mut item = api_key_with_bindings(row);
        item.project_name = load_project_name(&self.pool, &item.project_id).await?;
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
        let project_id = input
            .project_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or(crate::db::models::DEFAULT_PROJECT_ID)
            .to_owned();
        let spend_limit_nanos = parse_spend_limit(input.spend_limit.as_deref())?;
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO api_keys (id, token, name, project_id, rpm_limit, spend_limit_nanos, transparent_injection_enabled, expires_at) VALUES ($1, $2, $3, $4, $5, $6, $7, NULLIF($8, '')::timestamptz)",
        )
        .bind(&id)
        .bind(&key)
        .bind(input.name.trim())
        .bind(&project_id)
        .bind(input.rpm_limit)
        .bind(spend_limit_nanos)
        .bind(input.transparent_injection_enabled)
        .bind(input.expires_at.as_deref().map(str::trim).unwrap_or(""))
        .execute(&mut *tx)
        .await?;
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
            "UPDATE api_keys SET token=$1, name=$2, project_id=$3, rpm_limit=$4, spend_limit_nanos=$5, is_enabled=$6, transparent_injection_enabled=$7, expires_at=NULLIF($8, '')::timestamptz, updated_at=CURRENT_TIMESTAMP WHERE id=$9",
        )
        .bind(&merged.token)
        .bind(merged.name.trim())
        .bind(merged.project_id.trim())
        .bind(merged.rpm_limit)
        .bind(merged.spend_limit_nanos)
        .bind(merged.is_enabled)
        .bind(merged.transparent_injection_enabled)
        .bind(merged.expires_at.as_deref().map(str::trim).unwrap_or(""))
        .bind(id)
        .execute(&mut *tx)
        .await?;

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
                String,
                bool,
                Option<String>,
                Option<i32>,
                Option<i64>,
                bool,
            ),
        >("SELECT id, name, project_id, is_enabled, to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS expires_at, rpm_limit, spend_limit_nanos, transparent_injection_enabled FROM api_keys WHERE token = $1")
        .bind(raw_key)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(
            |(
                id,
                name,
                project_id,
                is_enabled,
                expires_at,
                rpm_limit,
                spend_limit_nanos,
                transparent_injection_enabled,
            )| ApiKeyAccessRecord {
                id,
                name,
                project_id,
                is_enabled,
                expires_at,
                rpm_limit,
                spend_limit_nanos,
                transparent_injection_enabled,
            },
        ))
    }

    async fn find_api_key_by_id(&self, id: &str) -> anyhow::Result<Option<ApiKeyAccessRecord>> {
        let row = sqlx::query_as::<
            _,
            (
                String,
                String,
                String,
                bool,
                Option<String>,
                Option<i32>,
                Option<i64>,
                bool,
            ),
        >(
            "SELECT id, name, project_id, is_enabled, to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS expires_at, rpm_limit, spend_limit_nanos, transparent_injection_enabled FROM api_keys WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(
            |(
                id,
                name,
                project_id,
                is_enabled,
                expires_at,
                rpm_limit,
                spend_limit_nanos,
                transparent_injection_enabled,
            )| ApiKeyAccessRecord {
                id,
                name,
                project_id,
                is_enabled,
                expires_at,
                rpm_limit,
                spend_limit_nanos,
                transparent_injection_enabled,
            },
        ))
    }

    async fn find_project_by_id(&self, id: &str) -> anyhow::Result<Option<ProjectAccessRecord>> {
        let row = sqlx::query_as::<
            _,
            (
                String,
                String,
                bool,
                bool,
                Option<String>,
                Option<i32>,
                Option<i64>,
                bool,
                sqlx::types::Json<serde_json::Value>,
            ),
        >(
            "SELECT id, name, is_default, is_enabled, to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS expires_at, rpm_limit, spend_limit_nanos, allow_all_models, feature_overrides_json FROM projects WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(
            |(
                id,
                name,
                is_default,
                is_enabled,
                expires_at,
                rpm_limit,
                spend_limit_nanos,
                allow_all_models,
                feature_overrides_json,
            )| ProjectAccessRecord {
                id,
                name,
                is_default,
                is_enabled,
                expires_at,
                rpm_limit,
                spend_limit_nanos,
                allow_all_models,
                feature_overrides_json: feature_overrides_json.into_inner(),
            },
        ))
    }

    async fn model_access_allowed(&self, api_key_id: &str, model_id: &str) -> anyhow::Result<bool> {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (
        SELECT 1 FROM api_keys k
        JOIN projects p ON p.id = k.project_id
        WHERE k.id = $1
          AND (
              p.allow_all_models = TRUE
              OR EXISTS (
                  SELECT 1 FROM project_models pm WHERE pm.project_id = p.id AND pm.model_id = $2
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
        Ok(sqlx::query_scalar::<_, String>(
            "SELECT pm.model_id
             FROM api_keys k
             JOIN project_models pm ON pm.project_id = k.project_id
             WHERE k.id = $1
             ORDER BY pm.model_id ASC",
        )
        .bind(api_key_id)
        .fetch_all(&self.pool)
        .await?)
    }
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

async fn load_project_name(pool: &Pool<Postgres>, project_id: &str) -> anyhow::Result<String> {
    Ok(
        sqlx::query_scalar::<_, String>("SELECT name FROM projects WHERE id = $1")
            .bind(project_id)
            .fetch_optional(pool)
            .await?
            .unwrap_or_default(),
    )
}

async fn load_all_project_names(
    pool: &Pool<Postgres>,
) -> anyhow::Result<std::collections::HashMap<String, String>> {
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT id, name FROM projects")
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().collect())
}
