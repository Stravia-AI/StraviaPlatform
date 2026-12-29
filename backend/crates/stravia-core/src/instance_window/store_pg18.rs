//! PG 18 实例窗口，独立使用和 Gateway 共用同一事务。
use super::{LIMIT, WINDOW_MS, WindowError, WindowStatus};
use crate::storage::pg18::window::Ledger;
use std::sync::Arc;
use stravia_db::DbPool;
use stravia_runtime_contract::usage::{FreeWindowMode, WindowHookError, WindowPolicyHook};
use tokio::time::Instant;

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
    queue: Arc<tokio::sync::Mutex<Instant>>,
    instance: Arc<str>,
    mode: FreeWindowMode,
    policy: Option<Arc<dyn WindowPolicyHook>>,
    utc_offset_ms: i64,
}

struct Prepared<'a> {
    ledger: Ledger<'a>,
    now: i64,
    status: WindowStatus,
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
            queue: Arc::new(tokio::sync::Mutex::new(Instant::now())),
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
        self.run(Operation::Status, || true, None)
            .await?
            .ok_or(WindowError::Unavailable)
    }
    pub async fn check(&self) -> Result<(), WindowError> {
        self.run(Operation::Check, || true, None).await.map(|_| ())
    }
    pub async fn admit(&self) -> Result<(), WindowError> {
        self.admit_if(|| true).await.map(|_| ())
    }
    /// 在提交前同步确认；不得执行阻塞操作或 I/O。
    pub async fn admit_if(&self, confirm: impl FnOnce() -> bool) -> Result<bool, WindowError> {
        self.run(Operation::Admit, confirm, None)
            .await
            .map(|s| s.is_some())
    }
    pub(super) async fn run(
        &self,
        op: Operation,
        confirm: impl FnOnce() -> bool,
        gateway: Option<&super::Window>,
    ) -> Result<Option<WindowStatus>, WindowError> {
        // 同一窗口在取连接前排队；独立窗口和跨进程并发仍由数据库行锁仲裁。
        // 前一笔成功提交时才刷新等待者的预算，避免慢 WAL 提交累加成超时，
        // 也避免主池故障时每个等待者再各等 5 秒。耗尽同样经过了成功提交。
        let started = Instant::now();
        let mut progress = self.queue.lock().await;
        let Some(Prepared {
            ledger,
            now,
            status,
        }) = super::store::bounded(
            started.max(*progress),
            self.prepare(op, confirm, gateway, started),
        )
        .await?
        else {
            return Ok(None);
        };
        // 发送 COMMIT 后取消等待不能撤回写入，必须以数据库的确认决定准入。
        ledger.commit().await?;
        *progress = Instant::now();
        if status.available == Some(0) && op != Operation::Status {
            let at_ms = status
                .earliest_release_at_ms
                .ok_or(WindowError::Unavailable)?;
            return Err(WindowError::Exhausted {
                at_ms,
                retry_after: now.abs_diff(at_ms).div_ceil(1000),
            });
        }
        Ok(Some(status))
    }
    async fn prepare(
        &self,
        op: Operation,
        confirm: impl FnOnce() -> bool,
        gateway: Option<&super::Window>,
        started: Instant,
    ) -> Result<Option<Prepared<'_>>, WindowError> {
        let queued = started.elapsed();
        let mut ledger = Ledger::lock(&self.pool, &self.instance)
            .await
            .map_err(|error| {
                let sqlstate = error.as_database_error().and_then(|e| e.code());
                let reason = match &error {
                    sqlx::Error::PoolTimedOut => "pool_timeout",
                    _ if sqlstate.as_deref() == Some("55P03") => "lock_timeout",
                    _ => "ledger_lock",
                };
                tracing::warn!(
                    %error, reason, sqlstate = sqlstate.as_deref(),
                    queued_ms = queued.as_millis(), elapsed_ms = started.elapsed().as_millis(),
                    "PG 18 instance ledger unavailable"
                );
                WindowError::Unavailable
            })?;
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
        let status = WindowStatus {
            version: 1,
            window_seconds: WINDOW_MS / 1000,
            total,
            limit,
            available,
            earliest_release_at_ms,
        };
        Ok(Some(Prepared {
            ledger,
            now,
            status,
        }))
    }
}
