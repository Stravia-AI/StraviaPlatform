//! 基于 `0001_baseline.sql` 真实表结构的 4 个社区版只读领域视图实现（D4）。
//!
//! 锚定字段核对：
//! - `admin_sessions` (`id`, `identity_id`, `credential_revision`, `refresh_hash`, `expires_at`, `revoked`)
//!   JOIN `admin_identity` (`singleton_id`, `username`, `credential_revision`)
//! - `projects` (`id`, `name`, `is_enabled`, `is_default`)
//! - `api_keys` (`id`, `project_id`, `is_enabled`, `owner_user_id`) JOIN `projects` (`id`, `is_enabled`)
//! - `prompt_admissions` (`id`, `principal`, `conversation_id`) — 同事务 `FOR KEY SHARE`

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};
use sqlx_pg as sqlx;
use stravia_runtime_contract::db::{DbValue, ExtensionTx};
use stravia_runtime_contract::domain_view::{
    AdminSessionPrincipal, ApiKeyScope, CeAdminAuthView, CeApiKeyView, CeDomainViews,
    CeProjectView, CePromptAdmissionView, ProjectSummary, ViewError,
};

use crate::extension_tx::map_sqlx_error;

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
        token_hash: &str,
        now_ms: i64,
    ) -> Result<Option<AdminSessionPrincipal>, ViewError> {
        let now_ts = DateTime::<Utc>::from_timestamp_millis(now_ms).ok_or_else(|| {
            ViewError::InvalidInput(format!("invalid now_ms timestamp: {now_ms}"))
        })?;

        let row = sqlx::query(
            "SELECT s.id, a.username, a.credential_revision \
             FROM admin_sessions s \
             JOIN admin_identity a \
               ON a.singleton_id = s.identity_id \
              AND a.credential_revision = s.credential_revision \
             WHERE s.refresh_hash = $1 \
               AND NOT s.revoked \
               AND s.expires_at > $2",
        )
        .bind(token_hash)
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
}

#[async_trait::async_trait]
impl CeProjectView for PgCeDomainViews {
    async fn get_project(&self, project_id: &str) -> Result<Option<ProjectSummary>, ViewError> {
        let row = sqlx::query(
            "SELECT id, name, is_enabled, is_default \
             FROM projects \
             WHERE id = $1",
        )
        .bind(project_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| ViewError::from(map_sqlx_error(err)))?;

        row.map(|r| decode_project_summary(&r)).transpose()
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
        let row = sqlx::query(
            "SELECT k.id AS key_id, \
                    k.project_id, \
                    p.is_enabled AS project_is_enabled, \
                    k.is_enabled AS key_is_enabled, \
                    k.owner_user_id \
             FROM api_keys k \
             JOIN projects p ON p.id = k.project_id \
             WHERE k.id = $1",
        )
        .bind(key_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| ViewError::from(map_sqlx_error(err)))?;

        row.map(|r| {
            let map_err = |err: sqlx::Error| ViewError::from(map_sqlx_error(err));
            Ok(ApiKeyScope {
                key_id: r.try_get::<String, _>("key_id").map_err(map_err)?,
                project_id: r.try_get::<String, _>("project_id").map_err(map_err)?,
                project_is_enabled: r
                    .try_get::<bool, _>("project_is_enabled")
                    .map_err(map_err)?,
                key_is_enabled: r.try_get::<bool, _>("key_is_enabled").map_err(map_err)?,
                owner_user_id: r
                    .try_get::<Option<String>, _>("owner_user_id")
                    .map_err(map_err)?,
            })
        })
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

fn decode_project_summary(row: &sqlx::postgres::PgRow) -> Result<ProjectSummary, ViewError> {
    let map_err = |err: sqlx::Error| ViewError::from(map_sqlx_error(err));
    Ok(ProjectSummary {
        id: row.try_get::<String, _>("id").map_err(map_err)?,
        name: row.try_get::<String, _>("name").map_err(map_err)?,
        is_enabled: row.try_get::<bool, _>("is_enabled").map_err(map_err)?,
        is_default: row.try_get::<bool, _>("is_default").map_err(map_err)?,
    })
}
