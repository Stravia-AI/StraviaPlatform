use super::{
    FreeWindowMode, LIMIT, WINDOW_MS, Window, WindowError, WindowPolicyProvider, WindowPolicyTx,
    WindowStatus,
};
use std::{sync::Arc, time::Duration};

// Linux 和 Darwin 的 Instant 不计休眠；Darwin CLOCK_MONOTONIC 与 CLOCK_UPTIME_RAW 不同，含休眠。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn elapsed_ms() -> i64 {
    #[cfg(target_os = "linux")]
    let clock = rustix::time::ClockId::Boottime;
    #[cfg(target_os = "macos")]
    let clock = rustix::time::ClockId::Monotonic;
    let t = rustix::time::clock_gettime(clock);
    t.tv_sec * 1000 + (t.tv_nsec / 1_000_000) as i64
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn elapsed_ms() -> i64 {
    static START: std::sync::LazyLock<std::time::Instant> =
        std::sync::LazyLock::new(std::time::Instant::now);
    START.elapsed().as_millis() as i64
}

enum Backend {
    Sqlite(sqlx::SqlitePool),
    Postgres(sqlx::PgPool),
}

// 限制包括连接池在内的同步等待。PG 还须在服务端中止锁等待，否则取消 future 后
// 被阻塞的语句仍可占用连接，阻止驱动送达回滚。SQLite 使用池已有的 busy_timeout。
async fn bounded<T>(work: impl Future<Output = Result<T, WindowError>>) -> Result<T, WindowError> {
    tokio::time::timeout(Duration::from_secs(5), work)
        .await
        .map_err(|_| {
            tracing::warn!("instance window transaction timed out");
            WindowError::Unavailable
        })?
}

async fn begin_postgres(
    pool: &sqlx::PgPool,
) -> Result<sqlx::WriteTransaction<sqlx::Postgres>, WindowError> {
    let mut tx = pool.begin_write().await?;
    sqlx::query("SET LOCAL lock_timeout = '2s'")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

async fn lock_postgres(
    tx: &mut sqlx::WriteTransaction<sqlx::Postgres>,
    instance: &str,
) -> Result<i64, WindowError> {
    const LOCK: &str =
        "SELECT last_at_ms FROM instance_window_clock WHERE instance_id=$1 FOR UPDATE";
    if let Some(last) = sqlx::query_scalar(LOCK)
        .bind(instance)
        .fetch_optional(&mut **tx)
        .await?
    {
        return Ok(last);
    }
    // 首次并发初始化：冲突时等另一事务退出，再用新语句快照取得已提交的高水位。
    sqlx::query("INSERT INTO instance_window_clock (instance_id,last_at_ms) VALUES ($1,0) ON CONFLICT (instance_id) DO NOTHING")
        .bind(instance).execute(&mut **tx).await?;
    Ok(sqlx::query_scalar(LOCK)
        .bind(instance)
        .fetch_one(&mut **tx)
        .await?)
}

async fn lock_sqlite(
    tx: &mut sqlx::WriteTransaction<sqlx::Sqlite>,
    instance: &str,
) -> Result<i64, WindowError> {
    // BEGIN IMMEDIATE 已取得数据库写锁。
    Ok(
        sqlx::query_scalar("SELECT last_at_ms FROM instance_window_clock WHERE instance_id=$1")
            .bind(instance)
            .fetch_optional(&mut **tx)
            .await?
            .unwrap_or(0),
    )
}

pub(super) struct WindowStore {
    mode: FreeWindowMode,
    backend: Backend,
    instance: Arc<str>,
    anchor: (i64, i64),
    provider: std::sync::OnceLock<Arc<dyn WindowPolicyProvider>>,
}

impl WindowStore {
    pub(super) fn new(
        instance: Arc<str>,
        sqlite: Option<sqlx::SqlitePool>,
        postgres: Option<sqlx::PgPool>,
        mode: FreeWindowMode,
    ) -> Self {
        Self {
            mode,
            backend: match sqlite {
                Some(pool) => Backend::Sqlite(pool),
                None => Backend::Postgres(postgres.expect("Gateway requires a SQL store")),
            },
            instance,
            anchor: (elapsed_ms(), chrono::Utc::now().timestamp_millis()),
            provider: std::sync::OnceLock::new(),
        }
    }

    fn effective_limit(&self, applies: bool) -> Option<u64> {
        (self.mode == FreeWindowMode::Enforce && applies).then_some(LIMIT)
    }
}

fn check_clock(
    (origin, utc): (i64, i64),
    last: i64,
    now: i64,
    elapsed: i64,
) -> Result<(), WindowError> {
    let expected = utc + (elapsed - origin);
    if now < last || now.abs_diff(expected) > 60_000 {
        tracing::warn!(now, last, expected, "check instance and database clocks");
        return Err(WindowError::Clock);
    }
    Ok(())
}

#[test]
fn instance_window_sleep_advances_elapsed_but_does_not_allow_rollback() {
    let anchor = (400, 1_700_000_000_000);
    let (elapsed, start) = anchor;
    let wake = start + 3_600_000;
    assert_eq!(
        check_clock(anchor, start, wake, elapsed + 3_600_000),
        Ok(())
    );
    assert_eq!(
        check_clock(anchor, start, wake, elapsed),
        Err(WindowError::Clock)
    );
    assert_eq!(
        check_clock(anchor, wake, wake - 1, elapsed + 3_600_000),
        Err(WindowError::Clock)
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Check,
    Admit,
    Status,
}

impl Window {
    pub(crate) fn install_policy_provider(
        &self,
        provider: Arc<dyn WindowPolicyProvider>,
    ) -> anyhow::Result<()> {
        self.store
            .provider
            .set(provider)
            .map_err(|_| anyhow::anyhow!("instance window policy provider already installed"))
    }

    // 只验证当前是否允许准备提示和 Hook；不预占，不跨 Hook 持锁。
    pub(crate) async fn check(&self) -> Result<(), WindowError> {
        bounded(self.transaction(Operation::Check, || true))
            .await
            .map(|_| ())
    }

    pub(crate) async fn admit(&self) -> Result<(), WindowError> {
        self.admit_if(|| true).await.map(|_| ())
    }

    /// 在账本仍可回滚时同步确认外部资格。返回 false 表示未受理、未计次，
    /// 调用方必须在事务外重新竞争；回调不得阻塞或执行 I/O。
    pub(crate) async fn admit_if(
        &self,
        confirm: impl FnOnce() -> bool,
    ) -> Result<bool, WindowError> {
        bounded(self.transaction(Operation::Admit, confirm))
            .await
            .map(|status| status.is_some())
    }

    pub(super) async fn status(&self) -> Result<WindowStatus, WindowError> {
        Ok(bounded(self.transaction(Operation::Status, || true))
            .await?
            .expect("unconditional status"))
    }

    // 返回锁内写入前的快照；仅条件准入放弃提交时返回 None。
    async fn transaction(
        &self,
        operation: Operation,
        confirm: impl FnOnce() -> bool,
    ) -> Result<Option<WindowStatus>, WindowError> {
        let store = &self.store;
        let instance = &*store.instance;
        macro_rules! run {
            ($begin:expr, $lock:ident, $backend:ident, $clock:literal, $save:literal) => {{
                let mut tx = $begin.await?;
                let last = $lock(&mut tx, instance).await?;
                let pinned = match store.provider.get() {
                    Some(provider) => Some(provider.pin_policy_tx(WindowPolicyTx::$backend(&mut tx), instance).await.map_err(|error| match error {
                        WindowError::Exhausted { .. } => WindowError::Unavailable,
                        other => other,
                    })?),
                    None => None,
                };
                let now: i64 = sqlx::query_scalar($clock).fetch_one(&mut *tx).await?;
                check_clock(store.anchor, last, now, elapsed_ms())?;
                let applies = pinned.map_or_else(|| (self.policy)(instance, now), |policy| policy(now));
                let limit = store.effective_limit(applies).map(i64::try_from).transpose()
                    .map_err(|_| WindowError::Unavailable)?;
                if now != last {
                    sqlx::query($save).bind(now).bind(instance).execute(&mut *tx).await?;
                }
                // 每行是该毫秒结束时的累计序号。两次索引定位给出 (now-24h, now] 的笔数。
                let (top, base): (i64, i64) = sqlx::query_as(
                    "SELECT COALESCE((SELECT cumulative FROM instance_window_counts WHERE instance_id=$1 \
                         ORDER BY started_at_ms DESC LIMIT 1),0), \
                       COALESCE((SELECT cumulative FROM instance_window_counts WHERE instance_id=$1 \
                         AND started_at_ms<=$2 ORDER BY started_at_ms DESC LIMIT 1),0)"
                ).bind(instance).bind(now - WINDOW_MS).fetch_one(&mut *tx).await?;
                let total = top - base;
                let available = limit.map(|cap| (cap - total).max(0));
                let full = available == Some(0);
                let mut earliest_release_at_ms = None;
                if operation == Operation::Admit && !full {
                    let next = top.checked_add(1).ok_or(WindowError::Unavailable)?;
                    sqlx::query("INSERT INTO instance_window_counts(instance_id,started_at_ms,cumulative) \
                        VALUES ($1,$2,$3) ON CONFLICT(instance_id,started_at_ms) DO UPDATE SET cumulative=excluded.cumulative")
                        .bind(instance).bind(now).bind(next).execute(&mut *tx).await?;
                    // 保留最后一个已过期基点；分批回收更旧的前缀，不让停机后的首个请求清扫全表。
                    if base > 0 && next % 128 == 0 {
                        sqlx::query("DELETE FROM instance_window_counts WHERE instance_id=$1 AND started_at_ms IN \
                            (SELECT started_at_ms FROM instance_window_counts WHERE instance_id=$1 AND cumulative<$2 \
                             ORDER BY cumulative LIMIT 512)")
                            .bind(instance).bind(base).execute(&mut *tx).await?;
                    }
                } else if let Some(cap) = limit && total > 0 && (full || operation == Operation::Status) {
                    // 超额时需退出 total-cap+1 笔，同毫秒整组同时退出。未满时定位第一笔。
                    let start: i64 = sqlx::query_scalar("SELECT started_at_ms FROM instance_window_counts \
                        WHERE instance_id=$1 AND cumulative>$2 ORDER BY cumulative LIMIT 1")
                        .bind(instance).bind(base.max(top - cap)).fetch_one(&mut *tx).await?;
                    earliest_release_at_ms = Some(start + WINDOW_MS);
                }
                if operation == Operation::Admit && !full && !confirm() {
                    tx.rollback().await?;
                    return Ok(None);
                }
                tx.commit().await?;
                if operation != Operation::Status && full {
                    let at_ms = earliest_release_at_ms.expect("full window has a release time");
                    return Err(WindowError::Exhausted { at_ms, retry_after: now.abs_diff(at_ms).div_ceil(1000) });
                }
                Ok(Some(WindowStatus {
                    version: 1, window_seconds: WINDOW_MS / 1000, total, limit, available, earliest_release_at_ms,
                }))
            }};
        }
        match &store.backend {
            Backend::Sqlite(pool) => run!(
                pool.begin_write(),
                lock_sqlite,
                Sqlite,
                "SELECT CAST(round(unixepoch('subsec')*1000) AS INTEGER)",
                "INSERT INTO instance_window_clock(last_at_ms,instance_id) VALUES ($1,$2) ON CONFLICT(instance_id) DO UPDATE SET last_at_ms=excluded.last_at_ms"
            ),
            Backend::Postgres(pool) => run!(
                begin_postgres(pool),
                lock_postgres,
                Postgres,
                "SELECT floor(extract(epoch FROM clock_timestamp())*1000)::bigint",
                "UPDATE instance_window_clock SET last_at_ms=$1 WHERE instance_id=$2"
            ),
        }
    }
}
