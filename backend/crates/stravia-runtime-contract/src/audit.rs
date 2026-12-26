//! `[RESERVED — Phase 2+ 实施前零运行期写入/UI/回调]` 统一操作记录审计 SPI。
//!
//! 对应社区版按月分区表 `audit_events`（零双写收口社区版管理操作与专业版成员审计）。
//! Phase 1 仅提供类型、trait 与 [`NoopAuditEventWriter`]，零运行期写入。

use std::net::IpAddr;

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use uuid::Uuid;

use crate::db::{DbError, ExtensionTx};

/// `[RESERVED — Phase 2+ 实施前零运行期写入/UI/回调]`
/// 统一操作审计事件记录（字段严格对齐 `0001_baseline.sql` 中的 `audit_events` 表）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditEventRecord {
    /// 租户 ID（默认 `"default"`）。
    pub tenant_id: String,
    /// 平台/实例级操作为 `None`。
    pub project_id: Option<String>,
    /// 合法取值：`"admin" | "member" | "end_user" | "api_key" | "cli" | "system"`。
    pub actor_kind: String,
    pub actor_id: Option<String>,
    pub actor_label: Option<String>,
    pub session_id: Option<String>,
    pub client_ip: Option<IpAddr>,
    pub user_agent: Option<String>,
    /// 所属子域（例如 `"membership"`、`"api_key"`、`"provider"`）。
    pub domain: String,
    /// 规范动作名 `resource.verb`（例如 `"api_key.create"`、`"membership.revoke"`）。
    pub action: String,
    /// 合法取值：`"succeeded" | "denied" | "failed"`。
    pub outcome: String,
    pub error_code: Option<String>,
    pub reason: Option<String>,
    pub target_kind: Option<String>,
    pub target_id: Option<String>,
    pub target_label: Option<String>,
    /// 白名单脱敏后的变更摘要 JSON 对象（敏感字段固定替换为 `"[REDACTED]"`）。
    pub changes_json: JsonValue,
    pub request_id: Option<String>,
}

/// `[RESERVED — Phase 2+ 实施前零运行期写入/UI/回调]`
/// 零 `sqlx` 的统一操作审计写入契约。
///
/// 审计 4 条硬纪律：
/// 1. 成功变更须调用 [`Self::record_in_tx`] 在同一业务事务内原子落库；
/// 2. 拒绝/失败须调用 [`Self::record_standalone`] 在独立短事务内落库，防回滚吞日志；
/// 3. `changes_json` 须经白名单脱敏；
/// 4. 运行期禁止 `UPDATE`/`DELETE`，历史数据仅按月并发卸载分区归档。
#[async_trait::async_trait]
pub trait AuditEventWriter: Send + Sync {
    async fn record_in_tx(
        &self,
        tx: &mut dyn ExtensionTx,
        event: &AuditEventRecord,
    ) -> Result<Uuid, DbError>;

    async fn record_standalone(&self, event: &AuditEventRecord) -> Result<Uuid, DbError>;
}

/// Phase 1 默认零运行期写入实现（不触库、返回 `Uuid::nil()`）。
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopAuditEventWriter;

#[async_trait::async_trait]
impl AuditEventWriter for NoopAuditEventWriter {
    async fn record_in_tx(
        &self,
        _tx: &mut dyn ExtensionTx,
        _event: &AuditEventRecord,
    ) -> Result<Uuid, DbError> {
        Ok(Uuid::nil())
    }

    async fn record_standalone(&self, _event: &AuditEventRecord) -> Result<Uuid, DbError> {
        Ok(Uuid::nil())
    }
}
