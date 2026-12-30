//! PG 18 实例窗口，独立使用和 Gateway 共用同一事务。
use super::{LIMIT, WINDOW_MS, WindowError, WindowStatus};
use crate::storage::pg18::window::{Cleanup, Ledger, SHARDS};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
};
use stravia_db::DbPool;
use stravia_runtime_contract::CancellationToken;
use stravia_runtime_contract::usage::{FreeWindowMode, WindowHookError, WindowPolicyHook};
use tokio::sync::{Mutex, Semaphore, mpsc};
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
    queues: Arc<Queues>,
    instance: Arc<str>,
    mode: FreeWindowMode,
    policy: Option<Arc<dyn WindowPolicyHook>>,
    utc_offset_ms: i64,
}

// 每片最多一笔快路径在途。临界区按序取得所有锁，必须等这些事务都完成；
// 即使其它副本同时推进，最后一个低于阈值的快照也保留足够余量。
const SAFETY_MARGIN: u64 = 500;
const _: () = assert!(SAFETY_MARGIN >= SHARDS as u64 && SAFETY_MARGIN < LIMIT);

struct Queues {
    next: AtomicUsize,
    shards: [Mutex<()>; SHARDS],
    slots: Arc<Semaphore>,
    width: u32,
    strict: AtomicBool,
    progress: parking_lot::Mutex<Instant>,
    cleanup: parking_lot::Mutex<Worker>,
    cleanup_stop: CancellationToken,
}

enum Worker {
    Idle,
    Running(mpsc::Sender<Cleanup>, tokio::task::JoinHandle<()>),
    Closed,
}

enum Attempt<'a> {
    LockAll,
    Ready(Prepared<'a>),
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
        // 按主池配置分配至多一半连接；单连接池只能串行复用。
        let width =
            (pool.migration_pool().options().get_max_connections() / 2).clamp(1, SHARDS as u32);
        Self {
            pool,
            queues: Arc::new(Queues {
                next: AtomicUsize::new(rand::random_range(0..SHARDS)),
                shards: std::array::from_fn(|_| Mutex::new(())),
                slots: Arc::new(Semaphore::new(width as usize)),
                width,
                strict: AtomicBool::new(false),
                progress: parking_lot::Mutex::new(Instant::now()),
                cleanup: parking_lot::Mutex::new(Worker::Idle),
                cleanup_stop: CancellationToken::new(),
            }),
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
        let started = Instant::now();
        let q = &self.queues;
        let shard = q.next.fetch_add(1, Relaxed) % SHARDS;
        let queue = q.shards[shard].lock().await;
        // strict 仅是排队提示。每笔都以锁内快照裁决；升级时先回滚，再重新固定策略和时间。
        let mut all = op == Operation::Status || q.strict.load(Relaxed);
        let (prepared, permit) = loop {
            let permit = q
                .slots
                .acquire_many(if all { q.width } else { 1 })
                .await
                .expect("open semaphore");
            let progress = *q.progress.lock();
            match super::store::bounded(
                started.max(progress),
                self.prepare(op, gateway, started, shard as i16, all),
            )
            .await?
            {
                Attempt::LockAll => all = true,
                Attempt::Ready(prepared) => break (prepared, permit),
            }
        };
        let Prepared {
            ledger,
            now,
            status,
        } = prepared;
        if op == Operation::Admit && status.available != Some(0) && !confirm() {
            ledger.rollback().await?;
            return Ok(None);
        }
        // 发送 COMMIT 后取消等待不能撤回写入，必须以数据库的确认决定准入。
        let cleanup = ledger.commit().await?;
        *q.progress.lock() = Instant::now();
        drop(permit);
        drop(queue);
        if let Some(cleanup) = cleanup {
            self.schedule(cleanup);
        }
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
    // 仅回收已提交事务的过期数据。满队列时等下一分钟或下 128 笔再触发，不能阻塞派发。
    fn schedule(&self, job: Cleanup) {
        let mut worker = self.queues.cleanup.lock();
        if self.queues.cleanup_stop.is_cancelled() {
            return;
        }
        if matches!(*worker, Worker::Idle) {
            let (sender, mut receiver) = mpsc::channel::<Cleanup>(SHARDS);
            let pool = self.pool.clone();
            let instance = self.instance.clone();
            let slots = self.queues.slots.clone();
            let stop = self.queues.cleanup_stop.clone();
            let task = tokio::spawn(async move {
                loop {
                    // 收到取消后不再取任务或等待配额，只让已开始的单条 SQL 完成。
                    let next = tokio::select! {
                        biased;
                        _ = stop.cancelled() => break,
                        next = async {
                            let job = receiver.recv().await?;
                            let permit = slots.acquire().await.expect("open semaphore");
                            Some((job, permit))
                        } => next,
                    };
                    let Some((job, _permit)) = next else { break };
                    if let Err(error) = job.run(&pool, &instance).await {
                        tracing::warn!(%error, "PG window cleanup failed");
                    }
                }
            });
            *worker = Worker::Running(sender, task);
        }
        if let Worker::Running(sender, _) = &*worker {
            match sender.try_send(job) {
                Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    tracing::warn!("PG window cleanup worker unavailable");
                }
            }
        }
    }
    pub(super) fn request_shutdown(&self) {
        self.queues.cleanup_stop.cancel();
    }
    pub async fn shutdown(&self) {
        self.request_shutdown();
        self.join_cleanup().await;
    }
    #[cfg(feature = "test-support")]
    pub async fn drain_cleanup(&self) {
        self.join_cleanup().await;
    }
    async fn join_cleanup(&self) {
        let worker = std::mem::replace(&mut *self.queues.cleanup.lock(), Worker::Closed);
        if let Worker::Running(sender, task) = worker {
            drop(sender);
            if let Err(error) = task.await {
                tracing::warn!(%error, "PG window cleanup worker failed");
            }
        }
    }
    async fn prepare(
        &self,
        op: Operation,
        gateway: Option<&super::Window>,
        started: Instant,
        shard: i16,
        all: bool,
    ) -> Result<Attempt<'_>, WindowError> {
        let queued = started.elapsed();
        let mut ledger = Ledger::lock(&self.pool, &self.instance, shard, all)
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
        let aggregate = self.mode == FreeWindowMode::Enforce || op == Operation::Status;
        let (now, top, total) = ledger.snapshot(WINDOW_MS, aggregate).await?;
        if now.abs_diff(self.utc_offset_ms + elapsed_ms()) > 60_000 {
            return Err(WindowError::Clock);
        }
        let applies = pinned.map_or_else(
            || gateway.is_none_or(|window| (window.policy)(&self.instance, now)),
            |policy| policy(now),
        );
        let limit =
            (applies && self.mode == FreeWindowMode::Enforce && policy == FreeWindowMode::Enforce)
                .then_some(LIMIT as i64);
        let strict = limit.is_some() && total >= (LIMIT - SAFETY_MARGIN) as i64;
        self.queues.strict.store(strict, Relaxed);
        if strict && !all {
            ledger.rollback().await?;
            return Ok(Attempt::LockAll);
        }
        let available = limit.map(|cap| (cap - total).max(0));
        let full = available == Some(0);
        let mut earliest_release_at_ms = None;
        if op == Operation::Admit && !full {
            ledger
                .increment(
                    now,
                    top.checked_add(1).ok_or(WindowError::Unavailable)?,
                    WINDOW_MS,
                )
                .await?;
        } else if let Some(cap) = limit
            && total > 0
            && (full || op == Operation::Status)
        {
            earliest_release_at_ms =
                Some(ledger.first_after(now - WINDOW_MS, now, total, cap).await? + WINDOW_MS);
        }
        let status = WindowStatus {
            version: 1,
            window_seconds: WINDOW_MS / 1000,
            total,
            limit,
            available,
            earliest_release_at_ms,
        };
        Ok(Attempt::Ready(Prepared {
            ledger,
            now,
            status,
        }))
    }
}
