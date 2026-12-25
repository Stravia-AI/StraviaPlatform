//! 4 个零 `sqlx` 的只读社区版领域视图 SPI（D4：清零专业版跨社区版原始 SQL）。

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::db::{DbError, ExtensionTx};

/// 领域只读视图错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ViewError {
    #[error("invalid view query input: {0}")]
    InvalidInput(String),
    #[error("view database error: {0}")]
    Database(String),
}

impl From<DbError> for ViewError {
    fn from(error: DbError) -> Self {
        Self::Database(error.to_string())
    }
}

/// 经校验有效的管理员会话主体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminSessionPrincipal {
    pub session_id: String,
    pub username: Option<String>,
    pub credential_revision: i64,
}

/// 项目基础元数据摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSummary {
    pub id: String,
    pub name: String,
    pub is_enabled: bool,
    pub is_default: bool,
}

/// API Key 及其归属项目的完整只读准入视图。
///
/// 覆盖专业版 MCP（`transparent_injection_enabled` / `expires_at`）与 Browser
/// （`is_enabled` / `project_id` / `expires_at`）准入所需的全部社区版列。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiKeyScope {
    pub key_id: String,
    pub project_id: String,
    pub project_is_enabled: bool,
    pub key_is_enabled: bool,
    pub owner_user_id: Option<String>,
    /// API Key 过期时刻（UTC）；`None` 表示永不过期。
    pub expires_at: Option<DateTime<Utc>>,
    /// 是否允许透明 MCP 工具注入（对应 `api_keys.transparent_injection_enabled`）。
    pub transparent_injection_enabled: bool,
}

impl ApiKeyScope {
    /// 判断该 Key 与其归属项目在 `now` 时刻是否均启用且未过期。
    pub fn is_active_at(&self, now: DateTime<Utc>) -> bool {
        self.key_is_enabled
            && self.project_is_enabled
            && self.expires_at.is_none_or(|exp| exp > now)
    }
}

/// 管理员会话只读校验视图（按 `admin_sessions.id` 校验，对齐专业版 `AdminPrincipal.session_id`）。
#[async_trait::async_trait]
pub trait CeAdminAuthView: Send + Sync {
    /// 通过独立连接池校验管理员 `session_id` 是否有效、未撤销、未过期且与当前 `credential_revision` 一致。
    async fn verify_admin_session(
        &self,
        session_id: &str,
        now_ms: i64,
    ) -> Result<Option<AdminSessionPrincipal>, ViewError>;

    /// 在调用方已有写事务 `tx` 内强一致校验管理员 `session_id`（满足 `ee-membership` `apply_guarded` 需求）。
    async fn verify_admin_session_in_tx(
        &self,
        tx: &mut dyn ExtensionTx,
        session_id: &str,
        now_ms: i64,
    ) -> Result<Option<AdminSessionPrincipal>, ViewError>;
}

/// 项目只读视图（替代跨 `projects` 单条与批量 `LEFT JOIN` 原始 SQL）。
#[async_trait::async_trait]
pub trait CeProjectView: Send + Sync {
    async fn get_project(&self, project_id: &str) -> Result<Option<ProjectSummary>, ViewError>;

    /// 在调用方已有事务 `tx` 内读取项目摘要；`for_share = true` 时附加 `FOR SHARE` 锁行防并发禁用/删除。
    async fn get_project_in_tx(
        &self,
        tx: &mut dyn ExtensionTx,
        project_id: &str,
        for_share: bool,
    ) -> Result<Option<ProjectSummary>, ViewError>;

    async fn list_projects_by_ids(
        &self,
        project_ids: &[String],
    ) -> Result<HashMap<String, ProjectSummary>, ViewError>;
}

/// API Key 作用域只读视图（替代跨 `api_keys` / `projects` 原始 SQL）。
#[async_trait::async_trait]
pub trait CeApiKeyView: Send + Sync {
    async fn get_api_key_scope(&self, key_id: &str) -> Result<Option<ApiKeyScope>, ViewError>;

    /// 在调用方已有事务 `tx` 内读取 Key 作用域；`for_share = true` 时附加 `FOR SHARE` 锁行防并发禁用/删除。
    async fn get_api_key_scope_in_tx(
        &self,
        tx: &mut dyn ExtensionTx,
        key_id: &str,
        for_share: bool,
    ) -> Result<Option<ApiKeyScope>, ViewError>;
}

/// Prompt 准入记录同事务锁行校验视图（D1：保留 `FOR KEY SHARE` 防并发删除竞争）。
#[async_trait::async_trait]
pub trait CePromptAdmissionView: Send + Sync {
    /// 在调用方已有事务 `tx` 内以 `FOR KEY SHARE` 锁定并校验 `admission_id` 归属。
    async fn verify_and_pin_admission(
        &self,
        tx: &mut dyn ExtensionTx,
        admission_id: &str,
        expected_principal: &str,
        expected_conversation_id: &str,
    ) -> Result<bool, ViewError>;
}

/// 打包注入宿主的 4 个社区版只读领域视图集合。
#[derive(Clone)]
pub struct CeDomainViews {
    pub admin_auth: Arc<dyn CeAdminAuthView>,
    pub projects: Arc<dyn CeProjectView>,
    pub api_keys: Arc<dyn CeApiKeyView>,
    pub prompt_admissions: Arc<dyn CePromptAdmissionView>,
}
