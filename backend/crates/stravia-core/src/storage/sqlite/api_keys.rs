use crate::storage::money::parse_spend_limit;

use super::*;

#[derive(Clone)]
pub(super) struct SqliteApiKeyStore {
    pub(super) pool: SqlitePool,
}

#[async_trait]
impl ApiKeyStore for SqliteApiKeyStore {
    async fn query_keys(
        &self,
        project_id: Option<&str>,
        search: &str,
        limit: Option<u32>,
        offset: u32,
    ) -> anyhow::Result<(Vec<ApiKeyWithBindings>, i64)> {
        const FILTER: &str =
            "(?1 IS NULL OR k.project_id = ?1) AND instr(lower(k.name), lower(?2)) > 0";
        let rows = sqlx::query_as::<_, ApiKeyWithBindings>(sqlx::AssertSqlSafe(format!(
            "SELECT k.id, k.token, k.name, k.project_id, p.name AS project_name,
                    k.rpm_limit, k.spend_limit_nanos, k.is_enabled, k.transparent_injection_enabled,
                    k.history_recall_enabled, k.expires_at,
                    k.created_at,
                    k.updated_at,
                    COALESCE(s.spent_custom_nanos, 0) AS spent_custom_nanos,
                    COALESCE(s.spent_usd_unconverted_nanos, 0) AS spent_usd_unconverted_nanos, s.reset_at
             FROM api_keys k JOIN projects p ON p.id = k.project_id
             LEFT JOIN api_key_spend s ON s.api_key_id = k.id
             WHERE {FILTER} ORDER BY k.created_at DESC, k.id DESC LIMIT ?3 OFFSET ?4"
        )))
        .bind(project_id).bind(search).bind(limit.map(i64::from).unwrap_or(-1)).bind(i64::from(offset))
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
        let row = sqlx::query_as::<_, ApiKey>(
            "SELECT id, token, name, project_id, rpm_limit, spend_limit_nanos, is_enabled, transparent_injection_enabled, history_recall_enabled, expires_at, created_at, updated_at FROM api_keys WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;

        let Some(row) = row else {
            return Ok(None);
        };
        let spend = load_api_key_spend(&self.pool, id).await?;
        let project_name = load_project_name(&self.pool, &row.project_id).await?;
        Ok(Some(ApiKeyWithBindings {
            id: row.id,
            token: row.token,
            name: row.name,
            project_id: row.project_id,
            project_name,
            rpm_limit: row.rpm_limit,
            spend_limit_nanos: row.spend_limit_nanos,
            spend,
            is_enabled: row.is_enabled,
            transparent_injection_enabled: row.transparent_injection_enabled,
            history_recall_enabled: row.history_recall_enabled,
            expires_at: row.expires_at,
            created_at: row.created_at,
            updated_at: row.updated_at,
        }))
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
        let mut connection = self.pool.begin_write().await?;
        sqlx::query(
            "INSERT INTO api_keys (id, token, name, project_id, rpm_limit, spend_limit_nanos, transparent_injection_enabled, history_recall_enabled, expires_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(&key)
        .bind(input.name.trim())
        .bind(&project_id)
        .bind(input.rpm_limit)
        .bind(spend_limit_nanos)
        .bind(input.transparent_injection_enabled)
        .bind(input.history_recall_enabled)
        .bind(
            input
                .expires_at
                .as_ref()
                .map(|v| v.trim())
                .filter(|v| !v.is_empty()),
        )
        .execute(&mut *connection)
        .await?;
        connection.commit().await?;
        self.get(&id).await?.context("api key missing after create")
    }

    async fn update(&self, id: &str, input: UpdateApiKey) -> anyhow::Result<ApiKeyWithBindings> {
        let mut connection = self.pool.begin_write().await?;
        let current = sqlx::query_as::<_, ApiKey>(
            "SELECT id, token, name, project_id, rpm_limit, spend_limit_nanos, is_enabled, transparent_injection_enabled, history_recall_enabled, expires_at, created_at, updated_at FROM api_keys WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&mut *connection)
        .await?
        .context("api key not found for update")?;

        let merged = crate::storage::merge_api_key_update(current, input)?;

        sqlx::query(
            "UPDATE api_keys SET token=?, name=?, project_id=?, rpm_limit=?, spend_limit_nanos=?, is_enabled=?, transparent_injection_enabled=?, history_recall_enabled=?, expires_at=?, updated_at=datetime('now') WHERE id=?",
        )
        .bind(&merged.token)
        .bind(merged.name.trim())
        .bind(merged.project_id.trim())
        .bind(merged.rpm_limit)
        .bind(merged.spend_limit_nanos)
        .bind(merged.is_enabled)
        .bind(merged.transparent_injection_enabled)
        .bind(merged.history_recall_enabled)
        .bind(
            merged
                .expires_at
                .as_ref()
                .map(|v| v.trim())
                .filter(|v| !v.is_empty()),
        )
        .bind(id)
        .execute(&mut *connection)
        .await?;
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

    async fn exists_by_name(
        &self,
        project_id: &str,
        name: &str,
        exclude_id: Option<&str>,
    ) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM api_keys WHERE project_id = ?1 AND lower(trim(name)) = lower(trim(?2)) AND (?3 IS NULL OR id != ?3))",
        ).bind(project_id).bind(name).bind(exclude_id).fetch_one(&self.pool).await?)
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
        Ok(sqlx::query_as::<_, ApiKeyAccessRecord>(
            "SELECT id, name, project_id, is_enabled, expires_at, rpm_limit, spend_limit_nanos, transparent_injection_enabled, history_recall_enabled FROM api_keys WHERE token = ?",
        )
        .bind(raw_key)
        .fetch_optional(&self.pool)
        .await?)
    }

    async fn find_api_key_by_id(&self, id: &str) -> anyhow::Result<Option<ApiKeyAccessRecord>> {
        Ok(sqlx::query_as::<_, ApiKeyAccessRecord>(
            "SELECT id, name, project_id, is_enabled, expires_at, rpm_limit, spend_limit_nanos, transparent_injection_enabled, history_recall_enabled FROM api_keys WHERE id = ?",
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
        >("SELECT id, name, is_default, is_enabled, expires_at, rpm_limit, spend_limit_nanos, allow_all_models, feature_overrides_json FROM projects WHERE id = ?")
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
        WHERE k.id = ?
          AND (
              p.allow_all_models = 1
              OR EXISTS (
                  SELECT 1 FROM project_models pm WHERE pm.project_id = p.id AND pm.model_id = ?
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
             WHERE k.id = ?
             ORDER BY pm.model_id ASC",
        )
        .bind(api_key_id)
        .fetch_all(&self.pool)
        .await?)
    }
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

async fn load_project_name(pool: &SqlitePool, project_id: &str) -> anyhow::Result<String> {
    Ok(
        sqlx::query_scalar::<_, String>("SELECT name FROM projects WHERE id = ?")
            .bind(project_id)
            .fetch_optional(pool)
            .await?
            .unwrap_or_default(),
    )
}
