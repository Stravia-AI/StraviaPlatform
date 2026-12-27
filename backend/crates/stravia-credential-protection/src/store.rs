use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use super::RedactionError;
use stravia_runtime_contract::Principal;

#[cfg(feature = "sql-store")]
mod sql;
#[cfg(feature = "sql-store")]
pub use sql::SqlMappingStore;

fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

/// 最近检出时间的最小推进间隔。同一秘密在长对话里每个请求都会被规则再次检出，
/// 每次都写库代价过高，所以该时间内的重复检出只读不写；替换与回收都把这段时间加回保留期，
/// 保证从最近一次真实检出起算，映射至少保留 N 天。
pub const RENEWAL_GRANULARITY: Duration = Duration::from_secs(60 * 60);

/// 检出时间不晚于返回值的映射已过期：停止出站替换，无历史引用时由回收删除。
/// 替换资格（[`crate::policy::RuleScope`]）与回收（[`MappingStore::sweep`]）共用这一个边界，
/// 物理删除仍等待维护扫描，并受历史引用保护。
pub fn expiry_cutoff(now: i64, retention: Duration) -> i64 {
    now.saturating_sub(millis(retention))
        .saturating_sub(millis(RENEWAL_GRANULARITY))
}

// Intentionally no Debug: mapping plaintext must never enter diagnostics.
#[derive(Clone, Serialize, Deserialize)]
pub struct Mapping {
    pub reference: String,
    pub secret: String,
    /// 创建映射时检测出它的规则；创建之前的映射为空，无法归因。
    pub rule_ids: RuleIds,
    /// 规则最近一次检出该秘密的时刻（毫秒）。只有检出推进它：出站替换、占位符还原、
    /// 历史引用与 `publish` 都不会，所以替换不能让映射自我续命。
    pub last_detected_at: i64,
}

/// 同一主体的不可变映射快照；读取与流式还原共享秘密原文，不逐请求深拷贝。
pub type MappingSnapshot = Arc<Vec<Mapping>>;

/// 映射表里以 JSON 数组文本保存的规则 ID。
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RuleIds(Vec<String>);

impl RuleIds {
    pub fn as_slice(&self) -> &[String] {
        &self.0
    }
}

impl From<Vec<String>> for RuleIds {
    fn from(rule_ids: Vec<String>) -> Self {
        Self(rule_ids)
    }
}

impl TryFrom<String> for RuleIds {
    type Error = serde_json::Error;

    fn try_from(encoded: String) -> Result<Self, Self::Error> {
        serde_json::from_str(&encoded).map(Self)
    }
}

/// 待登记的秘密及检测出它的规则；规则只在新建映射时写入，已有映射保持原样。
pub struct DetectedSecret {
    pub secret: String,
    pub rule_ids: Vec<String>,
}

impl From<&str> for DetectedSecret {
    fn from(secret: &str) -> Self {
        Self {
            secret: secret.to_owned(),
            rule_ids: Vec::new(),
        }
    }
}

// 新建下标只在事务成功提交后返回；调用者不能用扫描前状态推断创建归属。
pub struct InternedMappings {
    pub mappings: Vec<Mapping>,
    pub created: Vec<usize>,
    /// 已有映射的检出时间是否被推进。缓存的快照携带该时间，推进后必须失效。
    pub renewed: bool,
}

#[async_trait]
pub trait MappingStore: Send + Sync {
    /// 主体的全部映射，含已过期但尚未回收的。是否仍参与出站替换由 `RuleScope::allows` 判断；
    /// 占位符还原不看过期，所以这里不过滤。
    async fn active(&self, principal: &Principal) -> Result<MappingSnapshot, RedactionError>;
    /// 实例内是否存在映射，含已过期但尚未回收的映射：它们仍用于还原旧占位符。
    /// 没有映射时读取路径直接返回原响应，不做主体解析与载荷遍历。
    /// 默认返回 `true`，让未知实现保持保守行为。
    async fn any_active(&self) -> Result<bool, RedactionError> {
        Ok(true)
    }
    /// 登记规则本次检出的秘密：新秘密建立映射；已有映射（含已过期但尚未回收的）复用原占位符，
    /// 并把检出时间推进到当前，这是唯一让映射续期的路径。
    async fn intern(
        &self,
        principal: &Principal,
        secrets: &[DetectedSecret],
    ) -> Result<InternedMappings, RedactionError>;
    /// 发布只记录首次发布时刻并清空未发布下限，不延长任何保留期。
    async fn publish(
        &self,
        principal: &Principal,
        references: &[String],
    ) -> Result<(), RedactionError>;
    /// 期限扫描入队后由回收步骤删除；`retention` 是当前统一天数，边界见 [`expiry_cutoff`]。
    async fn sweep(&self, now: i64, retention: Duration) -> Result<u64, RedactionError>;
    /// 按占位符读取映射明文。占位符是映射的唯一标识，观察事件的 principal
    /// 只保存 API Key ID，与映射表的 `api-key:<id>` 存储键并不相同。
    async fn plaintext(&self, reference: &str) -> Result<Option<String>, RedactionError>;
}
