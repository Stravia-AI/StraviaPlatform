//! 统一历史保留期：一个内存中的天数 N 与唯一的扫描入口。
//!
//! Turn Chain 与 Observation 共用管理员的「历史保留」天数。Marker、可逆脱敏
//! 映射与原生压缩登记不保存到期时间：仍被 Turn 节点引用时不回收，失去引用后
//! 才按未发布窗口 `pending_until` 或首次发布/确认时刻 + N 回收。读取没有时间
//! 条件，扫描是唯一的删除方。

use std::sync::Arc;
use std::time::Duration;

use stravia_runtime_contract::turn_chain::TurnChainStore;

use stravia_credential_protection::store::MappingStore;

#[allow(unused_imports)]
pub use stravia_observation::history_retention::{
    ContentGc, DAY_MILLIS, DEFAULT_RETENTION_DAYS, HistoryRetention, MIN_RETENTION_DAYS,
    PG_GC_LOCK, PG_GC_LOCK_SHARED,
};

/// Core 的单一历史维护入口。顺序固定为 Observation、Turn 节点、依赖、正文，
/// 先删引用方，同一轮释放的依赖与正文在同一轮删除。
pub struct HistoryMaintenance {
    pub(crate) retention: HistoryRetention,
    pub(crate) resource_lifecycle_hook: crate::resource_lifecycle::ResourceLifecycleSlot,
    pub(crate) observation: crate::interaction_observation::InteractionObservation,
    pub(crate) turn_chain: Arc<dyn TurnChainStore>,
    pub(crate) prompt_admissions: Arc<dyn crate::storage::PromptAdmissionStore>,
    pub(crate) atomic_state: crate::plugin::PluginStore,
    pub(crate) history_markers: Arc<dyn crate::history_marker::HistoryMarkerStore>,
    pub(crate) mappings: Arc<dyn MappingStore>,
    pub(crate) compaction: crate::compaction::Compaction,
    pub(crate) content: ContentGc,
}

impl HistoryMaintenance {
    async fn release_resources(&self) -> anyhow::Result<()> {
        let hook = self.resource_lifecycle_hook.load().as_deref().cloned();
        if let Some(hook) = hook {
            hook.history_released().await?;
        }
        Ok(())
    }

    /// 尝试清除历史和关联资源。部分失败时仍执行后续清理，最后汇总报告错误。
    pub async fn clear_history(
        &self,
    ) -> anyhow::Result<crate::interaction_observation::ClearHistoryResult> {
        let history = self.observation.clear_history().await;
        let atomic = self
            .atomic_state
            .clear_conversation_atomic_state(self.prompt_admissions.as_ref())
            .await;
        let journal = self.atomic_state.sweep_atomic_journal().await;
        let resources = self.release_resources().await;
        let mut failures = Vec::new();
        for (step, error) in [
            ("observation", history.as_ref().err()),
            ("atomic conversation state", atomic.as_ref().err()),
            ("atomic state journal", journal.as_ref().err()),
            ("associated resources", resources.as_ref().err()),
        ] {
            if let Some(error) = error {
                tracing::warn!(step, error = %format!("{error:#}"), "history clear step failed");
                failures.push(format!("{step}: {error:#}"));
            }
        }
        if failures.is_empty() {
            history
        } else {
            anyhow::bail!(
                "history clear partially failed; some cleanup may have succeeded: {}",
                failures.join("; ")
            )
        }
    }

    #[tracing::instrument(
        target = "stravia::perf",
        name = "history.sweep",
        skip_all,
        fields(deleted)
    )]
    /// 每一步都会尝试：某一步失败只记录并在最后统一返回错误，不会让其余步骤
    /// （尤其是依赖已成功回收之后的正文回收）被跳过。
    pub(crate) async fn sweep_history(&self, now: i64) -> anyhow::Result<u64> {
        let window_ms = self.retention.window_millis();
        let retention = Duration::from_millis(u64::try_from(window_ms).unwrap_or(u64::MAX));
        let mut failures: Vec<String> = Vec::new();
        macro_rules! step {
            ($name:literal, $call:expr) => {
                match $call.await {
                    Ok(count) => count,
                    Err(error) => {
                        let error = anyhow::Error::from(error);
                        tracing::warn!(step = $name, error = %format!("{error:#}"), "history sweep step failed");
                        failures.push(format!("{}: {error:#}", $name));
                        Default::default()
                    }
                }
            };
        }
        let mut deleted = step!(
            "observation",
            self.observation.sweep_history(now, retention)
        );
        // 原生登记删除会释放来源节点，节点删除又会释放 Marker 与映射，因此依赖回收
        // 重复到某一轮没有任何删除为止（每轮至少删除一行，必然终止）；失败的一轮不再重复。
        loop {
            let failed_before = failures.len();
            let mut round = step!("turn nodes", self.turn_chain.sweep_history(now));
            round = round.saturating_add(step!(
                "history markers",
                self.history_markers.sweep(now, retention)
            ));
            round = round.saturating_add(step!("mappings", self.mappings.sweep(now, retention)));
            round = round.saturating_add(step!(
                "native compactions",
                self.compaction.sweep(now, retention)
            ));
            deleted = deleted.saturating_add(round);
            if round == 0 || failures.len() > failed_before {
                break;
            }
        }
        deleted = deleted.saturating_add(step!(
            "prompt admissions",
            self.prompt_admissions
                .prune_before(now.saturating_sub(window_ms))
        ));
        deleted = deleted.saturating_add(step!(
            "atomic conversation state",
            self.atomic_state.sweep_conversation_atomic_state(
                now.saturating_sub(window_ms),
                self.prompt_admissions.as_ref()
            )
        ));
        deleted = deleted.saturating_add(step!(
            "atomic state journal",
            self.atomic_state.sweep_atomic_journal()
        ));
        deleted = deleted.saturating_add(step!("content", self.content.sweep()));
        // 无新增删除时也对账，补偿上次失败或中断的清理。不把扩展资源计入历史行数。
        step!("associated resources", self.release_resources());
        tracing::Span::current().record("deleted", deleted);
        if failures.is_empty() {
            Ok(deleted)
        } else {
            anyhow::bail!("history sweep failed: {}", failures.join("; "))
        }
    }
}

#[cfg(test)]
mod tests;
