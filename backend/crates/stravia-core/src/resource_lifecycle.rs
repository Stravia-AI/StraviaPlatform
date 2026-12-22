//! 与 API Key 及实际历史记录关联的扩展资源生命周期。

use std::sync::Arc;

/// 在权威状态变更后释放关联资源。通知不是持久队列：实现须幂等，
/// 自行处理并发接纳、失败与重启后的对账。错误会报告给调用者，不回滚已提交的变更。
#[async_trait::async_trait]
pub trait ResourceLifecycleHook: Send + Sync {
    /// `key_id` 对应的 Key 已禁用。阻止旧工作继续派发并取消在途工作，保留可复用资源。
    /// 与删除一样，在配置写锁内调用；不得重入配置写入或等待在途工作结束。
    async fn key_disabled(&self, key_id: &str) -> anyhow::Result<()>;

    /// `key_id` 对应的 Key 已删除。使旧工作失效，并清理该 Key 的资源。
    async fn key_deleted(&self, key_id: &str) -> anyhow::Result<()>;

    /// 历史清除或保留期扫描已尝试，可能部分失败。按仍存在的准入记录对账，
    /// 只释放确已删除的引用；不得取消在途工作或仅按时间推断引用已消失。
    async fn history_released(&self) -> anyhow::Result<()>;
}

// Builder 在后台扫描器创建后才装配扩展；扫描器和所有网关副本必须共享同一个槽位。
pub(crate) type ResourceLifecycleSlot =
    Arc<parking_lot::RwLock<Option<Arc<dyn ResourceLifecycleHook>>>>;
