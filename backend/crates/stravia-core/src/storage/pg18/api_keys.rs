use crate::db::models::{ApiKey, ApiKeyWithBindings, CreateApiKey, UpdateApiKey};
use crate::storage::spend::{self, Owner};
use crate::storage::traits::{ApiKeyAccessRecord, ProjectAccessRecord};

use super::*;

const KEY_WITH_SPEND: &str = "SELECT k.id, k.token, k.name, k.project_id, p.name AS project_name,
    k.owner_user_id, k.rpm_limit, k.spend_limit_nanos, k.is_enabled, k.transparent_injection_enabled,
    k.history_recall_enabled, to_char(k.expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS expires_at,
    to_char(k.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS created_at,
    to_char(k.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS updated_at,
    COALESCE(s.spent_custom_nanos, 0) AS spent_custom_nanos,
    COALESCE(s.spent_usd_unconverted_nanos, 0) AS spent_usd_unconverted_nanos,
    to_char(s.reset_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS reset_at,
    s.reset_policy, floor(extract(epoch FROM s.next_reset_at))::bigint AS next_reset_at
    FROM api_keys k JOIN projects p ON p.id = k.project_id
    LEFT JOIN spend_ledgers s ON s.owner_kind=1 AND s.owner_id = k.id
    WHERE ($1::text IS NULL OR k.project_id = $1) AND strpos(lower(k.name), lower($2)) > 0
    ORDER BY k.created_at DESC, k.id DESC LIMIT $3 OFFSET $4";

const KEY_BY_ID: &str = r#"SELECT k.id, k.token, k.name, k.project_id, p.name AS project_name,
    k.owner_user_id, k.rpm_limit, k.spend_limit_nanos, k.is_enabled, k.transparent_injection_enabled,
    k.history_recall_enabled, to_char(k.expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS expires_at,
    to_char(k.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS created_at,
    to_char(k.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS updated_at,
    COALESCE(s.spent_custom_nanos, 0) AS spent_custom_nanos,
    COALESCE(s.spent_usd_unconverted_nanos, 0) AS spent_usd_unconverted_nanos,
    to_char(s.reset_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS"Z"') AS reset_at,
    s.reset_policy, floor(extract(epoch FROM s.next_reset_at))::bigint AS next_reset_at
    FROM api_keys k JOIN projects p ON p.id = k.project_id
    LEFT JOIN spend_ledgers s ON s.owner_kind=1 AND s.owner_id = k.id
    WHERE k.id=$1"#;

async fn read_key<'c>(
    executor: impl sqlx::Executor<'c, Database = Postgres>,
    id: &str,
) -> anyhow::Result<Option<ApiKeyWithBindings>> {
    let mut key = sqlx::query_as::<_, ApiKeyWithBindings>(KEY_BY_ID)
        .bind(id)
        .fetch_optional(executor)
        .await
        .map_err(map_sqlx_error)?;
    if let Some(key) = &mut key {
        key.spend.advance(chrono::Utc::now().timestamp())?;
    }
    Ok(key)
}

#[async_trait]
impl ApiKeyStore for Pg18DomainStore {
    async fn user_rpm_limit(&self, user_id: &str) -> anyhow::Result<Option<i32>> {
        Ok(
            sqlx::query_scalar("SELECT rpm_limit FROM user_rpm_limits WHERE user_id = $1")
                .bind(user_id)
                .fetch_optional(self.pool.primary())
                .await
                .map_err(map_sqlx_error)?
                .flatten(),
        )
    }

    async fn set_user_rpm_limit(
        &self,
        user_id: &str,
        limit: Option<i32>,
        expected: Option<i32>,
    ) -> anyhow::Result<()> {
        let updated=sqlx::query("INSERT INTO user_rpm_limits (user_id, rpm_limit) VALUES ($1, $2) ON CONFLICT (user_id) DO UPDATE SET rpm_limit = excluded.rpm_limit WHERE user_rpm_limits.rpm_limit IS NOT DISTINCT FROM $3")
            .bind(user_id).bind(limit).bind(expected).execute(self.pool.primary()).await.map_err(map_sqlx_error)?;
        anyhow::ensure!(updated.rows_affected() == 1, "RPM write conflict");
        Ok(())
    }

    async fn query_keys(
        &self,
        project_id: Option<&str>,
        search: &str,
        limit: Option<u32>,
        offset: u32,
    ) -> anyhow::Result<(Vec<ApiKeyWithBindings>, i64)> {
        let mut rows = sqlx::query_as::<_, ApiKeyWithBindings>(KEY_WITH_SPEND)
            .bind(project_id)
            .bind(search)
            .bind(limit.map(i64::from))
            .bind(i64::from(offset))
            .fetch_all(self.pool.primary())
            .await
            .map_err(map_sqlx_error)?;
        let total = if limit.is_none() && offset == 0 {
            rows.len() as i64
        } else {
            sqlx::query_scalar("SELECT COUNT(*) FROM api_keys k WHERE ($1::text IS NULL OR k.project_id = $1) AND strpos(lower(k.name), lower($2)) > 0")
            .bind(project_id)
            .bind(search)
            .fetch_one(self.pool.primary())
            .await.map_err(map_sqlx_error)?
        };
        let now = chrono::Utc::now().timestamp();
        for row in &mut rows {
            row.spend.advance(now)?;
        }
        Ok((rows, total))
    }

    async fn get(&self, id: &str) -> anyhow::Result<Option<ApiKeyWithBindings>> {
        read_key(self.pool.primary(), id).await
    }

    async fn create(
        &self,
        owner_user_id: Option<&str>,
        input: CreateApiKey,
    ) -> anyhow::Result<ApiKeyWithBindings> {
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
        let (spend_limit_nanos, spend_change) = spend::merge_limit(
            None,
            Some(input.spend_limit),
            input.spend_reset_policy.map(Some),
        )?;
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        sqlx::query(
            "INSERT INTO api_keys (id, token, name, project_id, rpm_limit, spend_limit_nanos, transparent_injection_enabled, history_recall_enabled, expires_at, owner_user_id) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NULLIF($9, '')::timestamptz, $10)",
        )
        .bind(&id)
        .bind(&key)
        .bind(input.name.trim())
        .bind(&project_id)
        .bind(input.rpm_limit)
        .bind(spend_limit_nanos)
        .bind(input.transparent_injection_enabled)
        .bind(input.history_recall_enabled)
        .bind(oauth::bindable_timestamptz(input.expires_at.as_deref()))
        .bind(owner_user_id)
        .execute(&mut *tx)
        .await.map_err(map_sqlx_error)?;
        if let Some(change) = spend_change {
            spends::change(&mut tx, Owner::Key, &id, change).await?;
        }
        let saved = read_key(&mut *tx, &id)
            .await?
            .context("api key missing after create")?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(saved)
    }

    async fn update(&self, id: &str, input: UpdateApiKey) -> anyhow::Result<ApiKeyWithBindings> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let current = sqlx::query_as::<_, ApiKey>("SELECT id, token, name, project_id, rpm_limit, spend_limit_nanos, is_enabled, transparent_injection_enabled, history_recall_enabled,
          to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS expires_at,
          to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS created_at,
          to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS updated_at FROM api_keys WHERE id = $1 FOR NO KEY UPDATE")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await.map_err(map_sqlx_error)?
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
        .bind(oauth::bindable_timestamptz(merged.expires_at.as_deref()))
        .bind(id)
        .execute(&mut *tx)
        .await.map_err(map_sqlx_error)?;

        if let Some(change) = merged.spend_change {
            spends::change(&mut tx, Owner::Key, id, change).await?;
        }
        // 提交后不能再因回读失败或并发写入漏掉本次禁用通知。
        let updated = read_key(&mut *tx, id)
            .await?
            .context("api key missing after update")?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(updated)
    }

    async fn delete(&self, id: &str) -> anyhow::Result<()> {
        spends::delete_owner(self, Owner::Key, id).await
    }

    async fn exists_by_name(
        &self,
        project_id: &str,
        name: &str,
        exclude_id: Option<&str>,
    ) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM api_keys WHERE project_id = $1 AND lower(trim(name)) = lower(trim($2)) AND ($3::text IS NULL OR id != $3))",
        ).bind(project_id).bind(name).bind(exclude_id).fetch_one(self.pool.primary()).await.map_err(map_sqlx_error)?)
    }

    async fn exists_by_key(&self, key: &str, exclude_id: Option<&str>) -> anyhow::Result<bool> {
        let row = if let Some(exclude_id) = exclude_id {
            sqlx::query_scalar::<_, String>(
                "SELECT id FROM api_keys WHERE token = $1 AND id != $2 LIMIT 1",
            )
            .bind(key)
            .bind(exclude_id)
            .fetch_optional(self.pool.primary())
            .await
            .map_err(map_sqlx_error)?
        } else {
            sqlx::query_scalar::<_, String>("SELECT id FROM api_keys WHERE token = $1 LIMIT 1")
                .bind(key)
                .fetch_optional(self.pool.primary())
                .await
                .map_err(map_sqlx_error)?
        };
        Ok(row.is_some())
    }
}

#[async_trait]
impl AuthAccessStore for Pg18DomainStore {
    async fn find_api_key(&self, raw_key: &str) -> anyhow::Result<Option<ApiKeyAccessRecord>> {
        Ok(sqlx::query_as::<_, ApiKeyAccessRecord>(
            "SELECT id, name, project_id, owner_user_id, (SELECT rpm_limit FROM user_rpm_limits WHERE user_id = api_keys.owner_user_id) AS user_rpm_limit, is_enabled, to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS expires_at, rpm_limit, spend_limit_nanos, transparent_injection_enabled, history_recall_enabled FROM api_keys WHERE token = $1",
        )
        .bind(raw_key)
        .fetch_optional(self.pool.primary())
        .await.map_err(map_sqlx_error)?)
    }

    async fn find_api_key_by_id(&self, id: &str) -> anyhow::Result<Option<ApiKeyAccessRecord>> {
        Ok(sqlx::query_as::<_, ApiKeyAccessRecord>(
            "SELECT id, name, project_id, owner_user_id, (SELECT rpm_limit FROM user_rpm_limits WHERE user_id = api_keys.owner_user_id) AS user_rpm_limit, is_enabled, to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS expires_at, rpm_limit, spend_limit_nanos, transparent_injection_enabled, history_recall_enabled FROM api_keys WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(self.pool.primary())
        .await.map_err(map_sqlx_error)?)
    }

    async fn find_project_by_id(&self, id: &str) -> anyhow::Result<Option<ProjectAccessRecord>> {
        let row = sqlx::query_as::<
            _,
            (
                String,
                String,
                bool,
                bool,
                Option<i32>,
                Option<i64>,
                bool,
                sqlx::types::Json<serde_json::Value>,
            ),
        >(
            "SELECT id, name, is_default, is_enabled, rpm_limit, spend_limit_nanos, allow_all_models, feature_overrides_json FROM projects WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(self.pool.primary())
        .await.map_err(map_sqlx_error)?;
        Ok(row.map(
            |(
                id,
                name,
                is_default,
                is_enabled,
                rpm_limit,
                spend_limit_nanos,
                allow_all_models,
                feature_overrides_json,
            )| ProjectAccessRecord {
                id,
                name,
                is_default,
                is_enabled,
                rpm_limit,
                spend_limit_nanos,
                allow_all_models,
                feature_overrides_json: feature_overrides_json.into_inner(),
            },
        ))
    }

    async fn project_model_ids(&self, project_id: &str) -> anyhow::Result<Vec<String>> {
        Ok(
            sqlx::query_scalar("SELECT model_id FROM project_models WHERE project_id = $1")
                .bind(project_id)
                .fetch_all(self.pool.primary())
                .await
                .map_err(map_sqlx_error)?,
        )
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
        .fetch_one(self.pool.primary())
        .await
        .map_err(map_sqlx_error)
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
        .fetch_all(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?)
    }
}
