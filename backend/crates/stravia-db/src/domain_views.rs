//! 基于 `0001_baseline.sql` 真实表结构的 4 个社区版只读领域视图实现（D4）。
//!
//! 锚定字段核对：
//! - `admin_sessions` (`id`, `identity_id`, `credential_revision`, `expires_at`, `revoked`)
//!   JOIN `admin_identity` (`singleton_id`, `username`, `credential_revision`) —— 按 `s.id` 匹配
//! - `projects` (`id`, `name`, `is_enabled`, `is_default`)
//! - `api_keys` (`id`, `project_id`, `is_enabled`, `owner_user_id`, `expires_at`, `transparent_injection_enabled`)
//!   JOIN `projects` (`id`, `is_enabled`)
//! - `prompt_admissions` (`id`, `principal`, `conversation_id`) —— 同事务 `FOR KEY SHARE`

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};
use sqlx_pg as sqlx;
use stravia_runtime_contract::db::{DbRow, DbValue, ExtensionTx};
use stravia_runtime_contract::domain_view::{
    AdminSessionPrincipal, ApiKeyScope, CeAdminAuthView, CeApiKeyView, CeDomainViews,
    CeProjectView, CePromptAdmissionView, ProjectSummary, ViewError,
};

use crate::extension_tx::map_sqlx_error;

const VERIFY_ADMIN_SESSION_SQL: &str = "SELECT s.id, a.username, a.credential_revision \
     FROM admin_sessions s \
     JOIN admin_identity a \
       ON a.singleton_id = s.identity_id \
      AND a.credential_revision = s.credential_revision \
     WHERE s.id = $1 \
       AND NOT s.revoked \
       AND s.expires_at > $2";

const GET_PROJECT_SQL: &str = "SELECT id, name, is_enabled, is_default \
     FROM projects \
     WHERE id = $1";

const GET_PROJECT_FOR_SHARE_SQL: &str = "SELECT id, name, is_enabled, is_default \
     FROM projects \
     WHERE id = $1 \
     FOR SHARE";

const GET_API_KEY_SCOPE_SQL: &str = "SELECT k.id AS key_id, \
            k.project_id, \
            p.is_enabled AS project_is_enabled, \
            k.is_enabled AS key_is_enabled, \
            k.owner_user_id, \
            k.expires_at, \
            k.transparent_injection_enabled \
     FROM api_keys k \
     JOIN projects p ON p.id = k.project_id \
     WHERE k.id = $1";

const GET_API_KEY_SCOPE_FOR_SHARE_SQL: &str = "SELECT k.id AS key_id, \
            k.project_id, \
            p.is_enabled AS project_is_enabled, \
            k.is_enabled AS key_is_enabled, \
            k.owner_user_id, \
            k.expires_at, \
            k.transparent_injection_enabled \
     FROM api_keys k \
     JOIN projects p ON p.id = k.project_id \
     WHERE k.id = $1 \
     FOR SHARE OF k, p";

/// 社区版只读领域视图的 PostgreSQL 18 统一实现。
#[derive(Clone)]
pub struct PgCeDomainViews {
    pool: PgPool,
}

impl PgCeDomainViews {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// 打包为宿主注入用的 [`CeDomainViews`]（4 个视图共享同一底层连接池）。
    pub fn into_domain_views(self) -> CeDomainViews {
        let shared = Arc::new(self);
        CeDomainViews {
            admin_auth: Arc::clone(&shared) as Arc<dyn CeAdminAuthView>,
            projects: Arc::clone(&shared) as Arc<dyn CeProjectView>,
            api_keys: Arc::clone(&shared) as Arc<dyn CeApiKeyView>,
            prompt_admissions: shared as Arc<dyn CePromptAdmissionView>,
        }
    }
}

#[async_trait::async_trait]
impl CeAdminAuthView for PgCeDomainViews {
    async fn verify_admin_session(
        &self,
        session_id: &str,
        now_ms: i64,
    ) -> Result<Option<AdminSessionPrincipal>, ViewError> {
        let now_ts = parse_now_ms(now_ms)?;

        let row = sqlx::query(VERIFY_ADMIN_SESSION_SQL)
            .bind(session_id)
            .bind(now_ts)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| ViewError::from(map_sqlx_error(err)))?;

        row.map(|r| {
            let map_err = |err: sqlx::Error| ViewError::from(map_sqlx_error(err));
            Ok(AdminSessionPrincipal {
                session_id: r.try_get::<String, _>("id").map_err(map_err)?,
                username: r
                    .try_get::<Option<String>, _>("username")
                    .map_err(map_err)?,
                credential_revision: r
                    .try_get::<i64, _>("credential_revision")
                    .map_err(map_err)?,
            })
        })
        .transpose()
    }

    async fn verify_admin_session_in_tx(
        &self,
        tx: &mut dyn ExtensionTx,
        session_id: &str,
        now_ms: i64,
    ) -> Result<Option<AdminSessionPrincipal>, ViewError> {
        let now_ts = parse_now_ms(now_ms)?;

        let row = tx
            .fetch_optional(
                VERIFY_ADMIN_SESSION_SQL,
                &[DbValue::text(session_id), DbValue::Timestamptz(now_ts)],
            )
            .await?;

        row.map(|r| decode_admin_session_from_db_row(&r))
            .transpose()
    }
}

#[async_trait::async_trait]
impl CeProjectView for PgCeDomainViews {
    async fn get_project(&self, project_id: &str) -> Result<Option<ProjectSummary>, ViewError> {
        let row = sqlx::query(GET_PROJECT_SQL)
            .bind(project_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| ViewError::from(map_sqlx_error(err)))?;

        row.map(|r| decode_project_summary(&r)).transpose()
    }

    async fn get_project_in_tx(
        &self,
        tx: &mut dyn ExtensionTx,
        project_id: &str,
        for_share: bool,
    ) -> Result<Option<ProjectSummary>, ViewError> {
        let sql = if for_share {
            GET_PROJECT_FOR_SHARE_SQL
        } else {
            GET_PROJECT_SQL
        };
        let row = tx.fetch_optional(sql, &[DbValue::text(project_id)]).await?;
        row.map(|r| decode_project_summary_from_db_row(&r))
            .transpose()
    }

    async fn list_projects_by_ids(
        &self,
        project_ids: &[String],
    ) -> Result<HashMap<String, ProjectSummary>, ViewError> {
        if project_ids.is_empty() {
            return Ok(HashMap::new());
        }

        let rows = sqlx::query(
            "SELECT id, name, is_enabled, is_default \
             FROM projects \
             WHERE id = ANY($1)",
        )
        .bind(project_ids)
        .fetch_all(&self.pool)
        .await
        .map_err(|err| ViewError::from(map_sqlx_error(err)))?;

        let mut out = HashMap::with_capacity(rows.len());
        for row in rows {
            let summary = decode_project_summary(&row)?;
            out.insert(summary.id.clone(), summary);
        }
        Ok(out)
    }
}

#[async_trait::async_trait]
impl CeApiKeyView for PgCeDomainViews {
    async fn get_api_key_scope(&self, key_id: &str) -> Result<Option<ApiKeyScope>, ViewError> {
        let row = sqlx::query(GET_API_KEY_SCOPE_SQL)
            .bind(key_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| ViewError::from(map_sqlx_error(err)))?;

        row.map(|r| decode_api_key_scope_from_pg_row(&r))
            .transpose()
    }

    async fn get_api_key_scope_in_tx(
        &self,
        tx: &mut dyn ExtensionTx,
        key_id: &str,
        for_share: bool,
    ) -> Result<Option<ApiKeyScope>, ViewError> {
        let sql = if for_share {
            GET_API_KEY_SCOPE_FOR_SHARE_SQL
        } else {
            GET_API_KEY_SCOPE_SQL
        };
        let row = tx.fetch_optional(sql, &[DbValue::text(key_id)]).await?;
        row.map(|r| decode_api_key_scope_from_db_row(&r))
            .transpose()
    }
}

#[async_trait::async_trait]
impl CePromptAdmissionView for PgCeDomainViews {
    async fn verify_and_pin_admission(
        &self,
        tx: &mut dyn ExtensionTx,
        admission_id: &str,
        expected_principal: &str,
        expected_conversation_id: &str,
    ) -> Result<bool, ViewError> {
        let row = tx
            .fetch_optional(
                "SELECT 1 AS ok \
                 FROM prompt_admissions \
                 WHERE id = $1 \
                   AND principal = $2 \
                   AND conversation_id = $3 \
                 FOR KEY SHARE",
                &[
                    DbValue::text(admission_id),
                    DbValue::text(expected_principal),
                    DbValue::text(expected_conversation_id),
                ],
            )
            .await?;
        Ok(row.is_some())
    }
}

fn parse_now_ms(now_ms: i64) -> Result<DateTime<Utc>, ViewError> {
    DateTime::<Utc>::from_timestamp_millis(now_ms)
        .ok_or_else(|| ViewError::InvalidInput(format!("invalid now_ms timestamp: {now_ms}")))
}

fn decode_admin_session_from_db_row(row: &DbRow) -> Result<AdminSessionPrincipal, ViewError> {
    Ok(AdminSessionPrincipal {
        session_id: row.get_str("id")?.to_owned(),
        username: row.get_opt_str("username")?.map(str::to_owned),
        credential_revision: row.get_i64("credential_revision")?,
    })
}

fn decode_api_key_scope_from_pg_row(row: &sqlx::postgres::PgRow) -> Result<ApiKeyScope, ViewError> {
    let map_err = |err: sqlx::Error| ViewError::from(map_sqlx_error(err));
    Ok(ApiKeyScope {
        key_id: row.try_get::<String, _>("key_id").map_err(map_err)?,
        project_id: row.try_get::<String, _>("project_id").map_err(map_err)?,
        project_is_enabled: row
            .try_get::<bool, _>("project_is_enabled")
            .map_err(map_err)?,
        key_is_enabled: row.try_get::<bool, _>("key_is_enabled").map_err(map_err)?,
        owner_user_id: row
            .try_get::<Option<String>, _>("owner_user_id")
            .map_err(map_err)?,
        expires_at: row
            .try_get::<Option<DateTime<Utc>>, _>("expires_at")
            .map_err(map_err)?,
        transparent_injection_enabled: row
            .try_get::<bool, _>("transparent_injection_enabled")
            .map_err(map_err)?,
    })
}

fn decode_api_key_scope_from_db_row(row: &DbRow) -> Result<ApiKeyScope, ViewError> {
    Ok(ApiKeyScope {
        key_id: row.get_str("key_id")?.to_owned(),
        project_id: row.get_str("project_id")?.to_owned(),
        project_is_enabled: row.get_bool("project_is_enabled")?,
        key_is_enabled: row.get_bool("key_is_enabled")?,
        owner_user_id: row.get_opt_str("owner_user_id")?.map(str::to_owned),
        expires_at: row.get_opt_timestamptz("expires_at")?,
        transparent_injection_enabled: row.get_bool("transparent_injection_enabled")?,
    })
}

fn decode_project_summary(row: &sqlx::postgres::PgRow) -> Result<ProjectSummary, ViewError> {
    let map_err = |err: sqlx::Error| ViewError::from(map_sqlx_error(err));
    Ok(ProjectSummary {
        id: row.try_get::<String, _>("id").map_err(map_err)?,
        name: row.try_get::<String, _>("name").map_err(map_err)?,
        is_enabled: row.try_get::<bool, _>("is_enabled").map_err(map_err)?,
        is_default: row.try_get::<bool, _>("is_default").map_err(map_err)?,
    })
}

fn decode_project_summary_from_db_row(row: &DbRow) -> Result<ProjectSummary, ViewError> {
    Ok(ProjectSummary {
        id: row.get_str("id")?.to_owned(),
        name: row.get_str("name")?.to_owned(),
        is_enabled: row.get_bool("is_enabled")?,
        is_default: row.get_bool("is_default")?,
    })
}
