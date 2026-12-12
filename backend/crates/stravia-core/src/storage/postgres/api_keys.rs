use crate::storage::money::parse_spend_limit;

use super::*;

#[derive(Clone)]
pub(super) struct PostgresApiKeyStore {
    pub(super) pool: Pool<Postgres>,
}

#[async_trait]
impl ApiKeyStore for PostgresApiKeyStore {
    async fn query_keys(
        &self,
        project_id: Option<&str>,
        search: &str,
        limit: Option<u32>,
        offset: u32,
    ) -> anyhow::Result<(Vec<ApiKeyWithBindings>, i64)> {
        const FILTER: &str =
            "($1::text IS NULL OR k.project_id = $1) AND strpos(lower(k.name), lower($2)) > 0";
        let rows = sqlx::query_as::<_, ApiKeyWithBindings>(sqlx::AssertSqlSafe(format!(
            "SELECT k.id, k.token, k.name, k.project_id, p.name AS project_name,
                    k.rpm_limit, k.spend_limit_nanos, k.is_enabled, k.transparent_injection_enabled,
                    k.history_recall_enabled, to_char(k.expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS expires_at,
                    to_char(k.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS created_at,
                    to_char(k.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS updated_at,
                    COALESCE(s.spent_custom_nanos, 0) AS spent_custom_nanos,
                    COALESCE(s.spent_usd_unconverted_nanos, 0) AS spent_usd_unconverted_nanos, s.reset_at
             FROM api_keys k JOIN projects p ON p.id = k.project_id
             LEFT JOIN api_key_spend s ON s.api_key_id = k.id
             WHERE {FILTER} ORDER BY k.created_at DESC, k.id DESC LIMIT $3 OFFSET $4"
        )))
        .bind(project_id).bind(search).bind(limit.map(i64::from)).bind(i64::from(offset))
        .fetch_all(&self.pool).await?;
        let total = if limit.is_none() && offset == 0 {
            rows.len() as i64
        } else {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT COUNT(*) FROM api_keys k WHERE {FILTER}"
            )))
            .bind(project_id)
            .bind(search)
            .fetch_one(&self.pool)
            .await?
        };
        Ok((rows, total))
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
            "INSERT INTO api_keys (id, token, name, project_id, rpm_limit, spend_limit_nanos, transparent_injection_enabled, history_recall_enabled, expires_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NULLIF($9, '')::timestamptz)",
        )
        .bind(&id)
        .bind(&key)
        .bind(input.name.trim())
        .bind(&project_id)
        .bind(input.rpm_limit)
        .bind(spend_limit_nanos)
        .bind(input.transparent_injection_enabled)
        .bind(input.history_recall_enabled)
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
            "UPDATE api_keys SET token=$1, name=$2, project_id=$3, rpm_limit=$4, spend_limit_nanos=$5, is_enabled=$6, transparent_injection_enabled=$7, history_recall_enabled=$8, expires_at=NULLIF($9, '')::timestamptz, updated_at=CURRENT_TIMESTAMP WHERE id=$10",
        )
        .bind(&merged.token)
        .bind(merged.name.trim())
        .bind(merged.project_id.trim())
        .bind(merged.rpm_limit)
        .bind(merged.spend_limit_nanos)
        .bind(merged.is_enabled)
        .bind(merged.transparent_injection_enabled)
        .bind(merged.history_recall_enabled)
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

    async fn exists_by_name(
        &self,
        project_id: &str,
        name: &str,
        exclude_id: Option<&str>,
    ) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM api_keys WHERE project_id = $1 AND lower(trim(name)) = lower(trim($2)) AND ($3::text IS NULL OR id != $3))",
        ).bind(project_id).bind(name).bind(exclude_id).fetch_one(&self.pool).await?)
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
        Ok(sqlx::query_as::<_, ApiKeyAccessRecord>(
            "SELECT id, name, project_id, is_enabled, to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS expires_at, rpm_limit, spend_limit_nanos, transparent_injection_enabled, history_recall_enabled FROM api_keys WHERE token = $1",
        )
        .bind(raw_key)
        .fetch_optional(&self.pool)
        .await?)
    }

    async fn find_api_key_by_id(&self, id: &str) -> anyhow::Result<Option<ApiKeyAccessRecord>> {
        Ok(sqlx::query_as::<_, ApiKeyAccessRecord>(
            "SELECT id, name, project_id, is_enabled, to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS expires_at, rpm_limit, spend_limit_nanos, transparent_injection_enabled, history_recall_enabled FROM api_keys WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?)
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

async fn load_project_name(pool: &Pool<Postgres>, project_id: &str) -> anyhow::Result<String> {
    Ok(
        sqlx::query_scalar::<_, String>("SELECT name FROM projects WHERE id = $1")
            .bind(project_id)
            .fetch_optional(pool)
            .await?
            .unwrap_or_default(),
    )
}
