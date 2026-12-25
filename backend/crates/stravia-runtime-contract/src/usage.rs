//! 零 `sqlx` 的窗口策略、批量用量上报与资源生命周期事务前置钩子 SPI。

use serde::{Deserialize, Serialize};

use crate::db::{DbError, ExtensionTx};

/// 跨扩展钩子的中性错误类型。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HookError {
    #[error("hook unavailable: {0}")]
    Unavailable(String),
    #[error("invalid hook input: {0}")]
    InvalidInput(String),
    #[error("hook database error: {0}")]
    Database(String),
    #[error("hook failed: {0}")]
    Other(String),
}

impl From<DbError> for HookError {
    fn from(error: DbError) -> Self {
        Self::Database(error.to_string())
    }
}

/// 本地实例滚动 24 小时免费窗口模式（与 ADR-0118 语义一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FreeWindowMode {
    Enforce,
    CountOnly,
}

/// 实例窗口策略钩子错误（对应 `WindowError` 跨层语义，不依赖 HTTP/DB 驱动类型）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WindowHookError {
    #[error("instance request limit reached; earliest release: {at_ms} (Unix ms)")]
    Exhausted { at_ms: i64, retry_after: u64 },
    #[error("instance request clock anomaly")]
    Clock,
    #[error("instance request window policy unavailable: {0}")]
    Unavailable(String),
}

impl From<DbError> for WindowHookError {
    fn from(error: DbError) -> Self {
        Self::Unavailable(error.to_string())
    }
}

/// 零 `sqlx` 的窗口策略钩子（取代原暴露 `sqlx` 事务的 `WindowPolicyProvider`）。
#[async_trait::async_trait]
pub trait WindowPolicyHook: Send + Sync {
    /// 快速读路径：允许实现直接读取进程内无锁缓存（如 `ArcSwap`），零 DB 往返。
    async fn current_policy(&self, instance_id: &str) -> Result<FreeWindowMode, WindowHookError>;

    /// 仅当 Enforce 模式需将策略钉入同一写事务时调用；通过中性 `&mut dyn ExtensionTx` 透传。
    async fn pin_policy_tx(
        &self,
        tx: &mut dyn ExtensionTx,
        instance_id: &str,
    ) -> Result<FreeWindowMode, WindowHookError>;
}

/// 单条已确认的模型尝试用量记录（中性 DTO，与 EE §3.4.1 逐字段对齐）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttemptUsageRecord {
    /// 原始 32 字节 SHA-256 摘要（EE 按首字节低 4 位路由至 `0..=15` 分片，入库为 64 位小写 hex）。
    pub attempt_ref: [u8; 32],
    /// 请求开始时间戳（UTC Unix 毫秒）。
    pub start_ms: i64,
    /// 用量确认时间戳（UTC Unix 毫秒）。
    pub confirmed_ms: i64,
    /// 观测源单调修订号。
    pub source_revision: i64,
    /// 本次尝试总 Token 数。
    pub total_tokens: i64,
}

impl AttemptUsageRecord {
    /// 与 EE §3.4.2 约定的 16 分片确定性路由规则（`0..=15`）。
    pub const fn shard_id(&self) -> i16 {
        (self.attempt_ref[0] & 0x0F) as i16
    }

    /// 编码为 64 字符小写十六进制字符串，用于入库幂等主键。
    pub fn attempt_ref_hex(&self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(64);
        for byte in self.attempt_ref {
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0F) as usize] as char);
        }
        out
    }
}

/// 零 `sqlx` 的批量用量上报钩子（取代原同步单条 `AttemptUsageSink`）。
///
/// 社区版内存双级缓冲每 100ms 或满 256 条触发一次批量投递（停机时同步 drain）；
/// 实现必须保证按 `attempt_ref` 幂等去重，避免重复累加 `total_tokens`。
#[async_trait::async_trait]
pub trait AttemptUsageHook: Send + Sync {
    async fn record_attempts(&self, batch: &[AttemptUsageRecord]) -> Result<(), HookError>;
}

/// D1 / FK #14 同事务删前钩子契约（零 `sqlx`）。
///
/// 在 `DELETE FROM api_keys WHERE id = $1` 触发级联外键（如 `ee_js_sessions`）之前，
/// 允许扩展在同一数据库事务内原子登记待回收外部对象（如 `ee_js_blob_gc`）。
#[async_trait::async_trait]
pub trait BeforeKeyDeletedHook: Send + Sync {
    async fn before_key_deleted(
        &self,
        _tx: &mut dyn ExtensionTx,
        _key_id: &str,
    ) -> Result<(), HookError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attempt_usage_record_shard_and_hex_encoding_are_deterministic() {
        let mut digest = [0u8; 32];
        digest[0] = 0xab;
        digest[31] = 0x0f;
        let rec = AttemptUsageRecord {
            attempt_ref: digest,
            start_ms: 1_700_000_000_000,
            confirmed_ms: 1_700_000_001_000,
            source_revision: 1,
            total_tokens: 128,
        };
        assert_eq!(rec.shard_id(), 0x0b);
        let hex = rec.attempt_ref_hex();
        assert_eq!(hex.len(), 64);
        assert!(hex.starts_with("ab00"));
        assert!(hex.ends_with("000f"));
    }
}
