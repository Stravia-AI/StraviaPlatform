//! 4 个零 `sqlx` 的只读社区版领域视图 SPI（D4：清零专业版跨社区版原始 SQL）。

use std::collections::HashMap;
use std::sync::Arc;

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

/// API Key 及其归属项目的状态视图。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiKeyScope {
    pub key_id: String,
    pub project_id: String,
    pub project_is_enabled: bool,
    pub key_is_enabled: bool,
    pub owner_user_id: Option<String>,
}

/// 管理员会话只读校验视图（替代跨 `admin_sessions` / `admin_identity` 原始 SQL）。
#[async_trait::async_trait]
pub trait CeAdminAuthView: Send + Sync {
    async fn verify_admin_session(
        &self,
        token_hash: &str,
        now_ms: i64,
    ) -> Result<Option<AdminSessionPrincipal>, ViewError>;
}

/// 项目只读视图（替代跨 `projects` 单条与批量 `LEFT JOIN` 原始 SQL）。
#[async_trait::async_trait]
pub trait CeProjectView: Send + Sync {
    async fn get_project(&self, project_id: &str) -> Result<Option<ProjectSummary>, ViewError>;

    async fn list_projects_by_ids(
        &self,
        project_ids: &[String],
    ) -> Result<HashMap<String, ProjectSummary>, ViewError>;
}

/// API Key 作用域只读视图（替代跨 `api_keys` / `projects` 原始 SQL）。
#[async_trait::async_trait]
pub trait CeApiKeyView: Send + Sync {
    async fn get_api_key_scope(&self, key_id: &str) -> Result<Option<ApiKeyScope>, ViewError>;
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
