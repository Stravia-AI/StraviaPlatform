//! PG 18 实例窗口，独立使用和 Gateway 共用同一事务。
use super::{LIMIT, WINDOW_MS, WindowError, WindowStatus};
use crate::storage::pg18::window::Ledger;
use std::{sync::Arc, time::Duration};
use stravia_db::DbPool;
use stravia_runtime_contract::usage::{FreeWindowMode, WindowHookError, WindowPolicyHook};

// 与 v1 一样，Linux/Darwin 的休眠时间也属于 24h 窗口。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn elapsed_ms() -> i64 {
    #[cfg(target_os = "linux")]
    let clock = rustix::time::ClockId::Boottime;
    #[cfg(target_os = "macos")]
    let clock = rustix::time::ClockId::Monotonic;
    let ts = rustix::time::clock_gettime(clock);
    ts.tv_sec * 1000 + (ts.tv_nsec / 1_000_000) as i64
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn elapsed_ms() -> i64 {
    static START: std::sync::LazyLock<std::time::Instant> =
        std::sync::LazyLock::new(std::time::Instant::now);
    START.elapsed().as_millis() as i64
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Operation {
    Check,
    Admit,
    Status,
}

#[derive(Clone)]
pub struct Pg18Window {
    pool: sqlx::PgPool,
    instance: Arc<str>,
    mode: FreeWindowMode,
    policy: Option<Arc<dyn WindowPolicyHook>>,
    utc_offset_ms: i64,
}

impl Pg18Window {
    pub fn new(pool: DbPool, instance: impl Into<Arc<str>>, mode: FreeWindowMode) -> Self {
        Self::from_primary(
            sqlx::PgPool::from_native(pool.primary().clone()),
            instance.into(),
            mode,
        )
    }
    pub(super) fn from_primary(
        pool: sqlx::PgPool,
        instance: Arc<str>,
        mode: FreeWindowMode,
    ) -> Self {
        Self {
            pool,
            instance,
            mode,
            policy: None,
            utc_offset_ms: chrono::Utc::now().timestamp_millis() - elapsed_ms(),
        }
    }
    pub fn with_policy(mut self, policy: Arc<dyn WindowPolicyHook>) -> Self {
        self.policy = Some(policy);
        self
    }
    pub async fn status(&self) -> Result<WindowStatus, WindowError> {
        self.run(Operation::Status, || true)
            .await?
            .ok_or(WindowError::Unavailable)
    }
    pub async fn check(&self) -> Result<(), WindowError> {
        self.run(Operation::Check, || true).await.map(|_| ())
    }
    pub async fn admit(&self) -> Result<(), WindowError> {
        self.admit_if(|| true).await.map(|_| ())
    }
    /// 在提交前同步确认；不得执行阻塞操作或 I/O。
    pub async fn admit_if(&self, confirm: impl FnOnce() -> bool) -> Result<bool, WindowError> {
        self.run(Operation::Admit, confirm)
            .await
            .map(|s| s.is_some())
    }
    async fn run(
        &self,
        op: Operation,
        confirm: impl FnOnce() -> bool,
    ) -> Result<Option<WindowStatus>, WindowError> {
        tokio::time::timeout(Duration::from_secs(5), self.transaction(op, confirm, None))
            .await
            .map_err(|_| WindowError::Unavailable)?
    }
    pub(super) async fn transaction(
        &self,
        op: Operation,
        confirm: impl FnOnce() -> bool,
        gateway: Option<&super::Window>,
    ) -> Result<Option<WindowStatus>, WindowError> {
        let mut ledger = Ledger::lock(&self.pool, &self.instance).await?;
        let pinned = if let Some(provider) = gateway.and_then(super::Window::provider) {
            Some(
                provider
                    .pin_policy_tx(
                        super::WindowPolicyTx::Postgres(ledger.transaction()),
                        &self.instance,
                    )
                    .await
                    .map_err(|error| match error {
                        WindowError::Exhausted { .. } => WindowError::Unavailable,
                        other => other,
                    })?,
            )
        } else {
            None
        };
        let policy = match &self.policy {
            // 预检、快照与本机强制 CountOnly 不占用扩展事务锁。正式 Enforce
            // 准入必须重新固定策略，不能沿用预检时可能已经过期的不限额权益。
            Some(hook) if op == Operation::Admit && self.mode == FreeWindowMode::Enforce => {
                hook.pin_policy_tx(ledger.policy_tx(), &self.instance).await
            }
            Some(hook) => hook.current_policy(&self.instance).await,
            None => Ok(FreeWindowMode::Enforce),
        }
        .map_err(|error| match error {
            WindowHookError::Clock => WindowError::Clock,
            _ => WindowError::Unavailable,
        })?;
        let (now, top, base) = ledger.snapshot(WINDOW_MS).await?;
        if now.abs_diff(self.utc_offset_ms + elapsed_ms()) > 60_000 {
            return Err(WindowError::Clock);
        }
        let total = top
            .checked_sub(base)
            .filter(|n| *n >= 0)
            .ok_or(WindowError::Unavailable)?;
        let applies = pinned.map_or_else(
            || gateway.is_none_or(|window| (window.policy)(&self.instance, now)),
            |policy| policy(now),
        );
        let limit =
            (applies && self.mode == FreeWindowMode::Enforce && policy == FreeWindowMode::Enforce)
                .then_some(LIMIT as i64);
        let available = limit.map(|cap| (cap - total).max(0));
        let full = available == Some(0);
        let mut earliest_release_at_ms = None;
        if op == Operation::Admit && !full {
            ledger
                .increment(
                    now,
                    top.checked_add(1).ok_or(WindowError::Unavailable)?,
                    base,
                    WINDOW_MS,
                )
                .await?;
            if !confirm() {
                ledger.rollback().await?;
                return Ok(None);
            }
        } else if let Some(cap) = limit
            && total > 0
            && (full || op == Operation::Status)
        {
            earliest_release_at_ms =
                Some(ledger.first_after(base.max(top - cap)).await? + WINDOW_MS);
        }
        ledger.commit().await?;
        if full && op != Operation::Status {
            let at_ms = earliest_release_at_ms.ok_or(WindowError::Unavailable)?;
            return Err(WindowError::Exhausted {
                at_ms,
                retry_after: now.abs_diff(at_ms).div_ceil(1000),
            });
        }
        Ok(Some(WindowStatus {
            version: 1,
            window_seconds: WINDOW_MS / 1000,
            total,
            limit,
            available,
            earliest_release_at_ms,
        }))
    }
}
