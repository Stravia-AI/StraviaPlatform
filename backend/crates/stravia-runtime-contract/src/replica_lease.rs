//! 零 `sqlx` 的多副本统一身份与存活租约 SPI（D2：CE 与 EE 共享同一 `replica_leases` 事实源）。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::db::DbError;

/// 副本角色，严格对应 `replica_leases.role` 约束。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplicaRole {
    Gateway,
    Desktop,
    WorkerHub,
}

impl ReplicaRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Gateway => "gateway",
            Self::Desktop => "desktop",
            Self::WorkerHub => "worker_hub",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "gateway" => Some(Self::Gateway),
            "desktop" => Some(Self::Desktop),
            "worker_hub" => Some(Self::WorkerHub),
            _ => None,
        }
    }
}

/// 副本租约注册参数。
#[derive(Debug, Clone, PartialEq)]
pub struct ReplicaLeaseRegistration {
    pub replica_id: String,
    pub role: ReplicaRole,
    pub hostname: Option<String>,
    pub internal_addr: Option<String>,
    /// 租约有效期（秒，默认推荐 30s）。
    pub ttl_secs: u64,
    /// 附加 JSON 对象元数据（须为 JSON object）。
    pub metadata: JsonValue,
}

impl ReplicaLeaseRegistration {
    pub const DEFAULT_TTL_SECS: u64 = 30;

    pub fn new(replica_id: impl Into<String>, role: ReplicaRole) -> Self {
        Self {
            replica_id: replica_id.into(),
            role,
            hostname: None,
            internal_addr: None,
            ttl_secs: Self::DEFAULT_TTL_SECS,
            metadata: JsonValue::Object(serde_json::Map::new()),
        }
    }
}

/// 活跃副本租约快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicaInfo {
    pub replica_id: String,
    pub role: String,
    pub hostname: Option<String>,
    pub internal_addr: Option<String>,
    pub started_at: DateTime<Utc>,
    pub heartbeat_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// 副本租约错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LeaseError {
    #[error("invalid replica lease configuration: {0}")]
    InvalidConfig(String),
    #[error("replica lease '{replica_id}' is not currently held or has expired")]
    NotHeld { replica_id: String },
    #[error("replica lease database error: {0}")]
    Database(String),
}

impl From<DbError> for LeaseError {
    fn from(error: DbError) -> Self {
        Self::Database(error.to_string())
    }
}

/// 统一多副本存活租约 SPI（D2）。
///
/// 社区版崩溃恢复（`interaction_observations`、`public_tool_executions`、`worker_replica_routes`）
/// 与专业版槽位/会话亲和（`ee_worker_slots`、`ee_js_sessions`、`ee_js_executions`）均通过此契约
/// 共享同一副本身份与存活判定。
#[async_trait::async_trait]
pub trait ReplicaLease: Send + Sync {
    /// 当前副本不可变身份标识。
    fn replica_id(&self) -> &str;

    /// 获取或重入当前副本租约（幂等注册并刷新 `expires_at`）。
    async fn acquire(&self) -> Result<ReplicaInfo, LeaseError>;

    /// 续期当前副本租约心跳（更新 `heartbeat_at` 与 `expires_at`）。
    async fn heartbeat(&self) -> Result<ReplicaInfo, LeaseError>;

    /// 优雅停机时显式释放租约，立即触发故障转移与关联路由级联清理。
    async fn release(&self) -> Result<(), LeaseError>;

    /// 判定指定副本当前是否仍持有未过期租约。
    async fn is_replica_alive(&self, replica_id: &str) -> Result<bool, LeaseError>;

    /// 列出所有尚未过期的活跃副本快照。
    async fn list_live_replicas(&self) -> Result<Vec<ReplicaInfo>, LeaseError>;

    /// 便捷续期别名（与规格书 §2.2.7 `renew()` 签名兼容）。
    async fn renew(&self) -> Result<(), LeaseError> {
        self.heartbeat().await.map(|_| ())
    }
}
