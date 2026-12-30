//! 后台维护历史检索索引，并在通知丢失或升级后逐批对账。

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use stravia_runtime_contract::CancellationToken;
use tokio::sync::{Semaphore, broadcast, mpsc};
use tokio::time::Instant;

use super::{ObservationUpdate, eligible, eligible_on, store::ObservationStore};
use crate::history_recall::index::{
    index_postgres, index_postgres_batch_on, index_postgres_on, index_sqlite, index_sqlite_batch,
};

const PG_RECONCILE_INTERVAL: Duration = Duration::from_secs(30);
const RECONCILE_BATCH: i64 = 64;
const RECONCILE_PRESSURE_BATCH: i64 = 16;
const COALESCE_DELAY: Duration = Duration::from_millis(50);
// 前台存在积压时拉长终态合并窗口与批间冷却，减少写租约争用，同时保持有界推进不饿死。
const PRESSURE_COALESCE_DELAY: Duration = Duration::from_millis(250);
const PRESSURE_BATCH_GAP: Duration = Duration::from_millis(200);
const PRESSURE_PAGE_DELAY: Duration = Duration::from_millis(50);
const RECONCILE_PRESSURE_POLL: Duration = Duration::from_millis(50);
const RECONCILE_PRESSURE_MAX_WAIT: Duration = Duration::from_millis(500);
const INDEX_BATCH_LIMIT: usize = 64;
// 运行中的增量只保留 ID。终态会重建完整索引，短请求不必为每个阶段抢占写租约。
const ACTIVE_WINDOW: Duration = Duration::from_secs(2);
const PRESSURE_ACTIVE_WINDOW: Duration = Duration::from_secs(4);
const MAX_PENDING: usize = INDEX_BATCH_LIMIT * 4;
// 同一实例的增量与对账共用预算。SQLite 不并行暂存两批正文；PostgreSQL 只并行不同交互。
const PG_INDEX_CONCURRENCY: usize = 2;

fn index_slots(db: &ObservationStore) -> Semaphore {
    Semaphore::new(match db {
        ObservationStore::Sqlite(_, _) => 1,
        ObservationStore::Postgres(_, _) => PG_INDEX_CONCURRENCY,
    })
}

async fn with_slot<T>(slots: &Semaphore, work: impl Future<Output = T>) -> T {
    let _permit = slots
        .acquire()
        .await
        .expect("index semaphore is never closed");
    work.await
}

#[derive(Default)]
struct PendingIndex {
    active: BTreeSet<String>,
    ready: BTreeSet<String>,
    active_since: Option<Instant>,
    ready_since: Option<Instant>,
    // 仍有未消化完的 ready 积压或分页续批时置位，低负载立即续批、高负载仅受批间冷却约束。
    drain_ready: bool,
    last_indexed_at: Option<Instant>,
    pg_continuation: bool,
}

impl PendingIndex {
    /// 返回 `true` 表示达到待处理上限而丢弃了新 ID，需要后续对账补齐。
    fn push(&mut self, update: ObservationUpdate, now: Instant) -> bool {
        let (id, kind) = match update {
            ObservationUpdate::Event(event) => (event.interaction_id, event.kind),
            ObservationUpdate::Change(change) => (change.interaction_id, change.kind),
            _ => return false,
        };
        let Some(id) = id else { return false };
        if matches!(kind.as_str(), "run_finished" | "run_state_changed") {
            if !self.ready.contains(&id) && !self.active.contains(&id) && self.full() {
                return true;
            }
            self.active.remove(&id);
            if self.active.is_empty() {
                self.active_since = None;
            }
            if self.ready.insert(id) {
                self.ready_since.get_or_insert(now);
            }
        } else if !self.ready.contains(&id) && !self.active.contains(&id) {
            if self.full() {
                return true;
            }
            self.active.insert(id);
            // 从第一次通知起算，连续流式事件不能把截止时间向后推。
            self.active_since.get_or_insert(now);
        }
        false
    }

    fn full(&self) -> bool {
        self.active.len() + self.ready.len() >= MAX_PENDING
    }

    fn cooldown_until(&self, pressured: bool) -> Option<Instant> {
        (pressured || self.pg_continuation)
            .then_some(self.last_indexed_at)
            .flatten()
            .map(|at| {
                at + if pressured {
                    PRESSURE_BATCH_GAP
                } else {
                    COALESCE_DELAY
                }
            })
    }

    fn active_deadline(&self, pressured: bool) -> Option<Instant> {
        let window = if pressured {
            PRESSURE_ACTIVE_WINDOW
        } else {
            ACTIVE_WINDOW
        };
        self.active_since.map(|at| at + window)
    }

    fn ready_deadline(&self, now: Instant, pressured: bool) -> Option<Instant> {
        if self.ready.is_empty() {
            return None;
        }
        let base = if self.drain_ready || self.ready.len() >= INDEX_BATCH_LIMIT {
            now
        } else {
            let delay = if pressured {
                PRESSURE_COALESCE_DELAY
            } else {
                COALESCE_DELAY
            };
            self.ready_since.map_or(now, |at| at + delay)
        };
        Some(match self.cooldown_until(pressured) {
            Some(cooldown) => base.max(cooldown),
            None => base,
        })
    }

    fn deadline(&self, now: Instant, pressured: bool) -> Option<Instant> {
        let cooldown = self.cooldown_until(pressured);
        let active = self
            .active_deadline(pressured)
            .map(|at| cooldown.map_or(at, |cd| at.max(cd)));
        self.ready_deadline(now, pressured)
            .into_iter()
            .chain(active)
            .min()
    }

    fn due(&mut self, now: Instant, pressured: bool) -> bool {
        if !self.active.is_empty()
            && (self.full() || self.active_deadline(pressured).is_some_and(|at| now >= at))
        {
            self.ready.append(&mut self.active);
            self.active_since = None;
            self.ready_since.get_or_insert(now);
            self.drain_ready = true;
        }
        self.ready_deadline(now, pressured)
            .is_some_and(|at| now >= at)
    }

    fn take_batch(&mut self) -> Vec<String> {
        let mut batch = Vec::with_capacity(self.ready.len().min(INDEX_BATCH_LIMIT));
        while batch.len() < INDEX_BATCH_LIMIT {
            let Some(id) = self.ready.pop_first() else {
                break;
            };
            batch.push(id);
        }
        if self.ready.is_empty() {
            self.ready_since = None;
            self.drain_ready = false;
        }
        batch
    }

    fn finish_batch(&mut self, remaining: Vec<String>, now: Instant) {
        self.ready.extend(remaining);
        self.last_indexed_at = Some(now);
        if self.ready.is_empty() {
            self.ready_since = None;
            self.drain_ready = false;
        } else {
            self.ready_since.get_or_insert(now);
            self.drain_ready = true;
        }
    }
}

pub fn index_progress_inconsistent(interaction: &str, progress: &str) -> String {
    format!(
        "{progress}.interaction_id IS NULL OR {interaction}.last_event_sequence<>{progress}.last_event_sequence OR ({interaction}.status NOT IN ('running','waiting_client'))<>COALESCE({progress}.indexed_terminal,FALSE)"
    )
}

pub(crate) fn pg_behind(day: &str) -> String {
    format!(
        "p.interaction_id IS NULL OR (i.status NOT IN ('running','waiting_client'))<>p.indexed_terminal OR EXISTS (SELECT FROM observation_events e WHERE e.partition_day={day} AND e.interaction_id=i.id AND e.commit_xid>p.last_commit_xid)"
    )
}
pub(super) fn reconcile_sql(pg: bool) -> String {
    let member = if pg {
        eligible_on("i", "$3")
    } else {
        eligible("i")
    };
    let day = if pg { " AND i.partition_day=$3" } else { "" };
    let segment_day = if pg { " AND s.partition_day=$3" } else { "" };
    let (progress, inconsistent) = if pg {
        (
            "history_search_interactions p ON p.partition_day=$3 AND p.interaction_id=i.id",
            pg_behind("$3"),
        )
    } else {
        (
            "history_search_progress p ON p.interaction_id=i.id",
            index_progress_inconsistent("i", "p"),
        )
    };
    format!(
        "SELECT i.id FROM interaction_observations i LEFT JOIN {progress} WHERE i.id>$1{day} AND CASE WHEN {member} THEN ({inconsistent}) ELSE p.interaction_id IS NOT NULL OR EXISTS (SELECT 1 FROM history_search_segments s WHERE s.interaction_id=i.id{segment_day}) END ORDER BY i.id LIMIT $2"
    )
}

/// 异步合并已提交事件并补齐历史索引；启动对账不阻塞 Gateway 就绪。
/// 通知丢失后重新对账；取消时结束在途索引与对账任务，未提交的进度由下次启动恢复。
#[cfg(feature = "test-support")]
pub async fn run(
    db: ObservationStore,
    updates: broadcast::Receiver<ObservationUpdate>,
    sweeps: mpsc::Receiver<()>,
    cancellation: CancellationToken,
) {
    run_with_pressure(db, updates, sweeps, cancellation, || false).await;
}

/// 与 [`run`] 相同，但根据前台积压信号 `pressure` 对增量终态合并与启动/补偿对账做有界让步。
///
/// - `pressure()` 为 `false` 时保持低负载实时路径，不引入额外等待；
/// - `pressure()` 持续为 `true` 时仍以有界周期推进增量与对账，防止后台饿死；
/// - 所有让步等待均在不持有索引槽位与数据库事务时执行，且响应 `cancellation` 立即退出。
pub(super) async fn run_with_pressure(
    db: ObservationStore,
    mut updates: broadcast::Receiver<ObservationUpdate>,
    mut sweeps: mpsc::Receiver<()>,
    cancellation: CancellationToken,
    pressure: impl Fn() -> bool + Send + Sync + 'static,
) {
    let slots = Arc::new(index_slots(&db));
    let pressure: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(pressure);
    let mut reconcile_needed = true;
    // PG 每轮只对账一个 UTC 日。通知优先今天，旧日按降序轮转，覆盖跨日续接、
    // 升级及丢通知；即使连续收到重置，也给历史补偿保留轮次。
    let pg = matches!(db, ObservationStore::Postgres(..));
    let mut before = None;
    let mut next = Instant::now();
    let mut cold_due = false;
    let mut reconciliation: Option<
        tokio::task::JoinHandle<anyhow::Result<Option<chrono::NaiveDate>>>,
    > = None;
    let mut pending = PendingIndex::default();
    loop {
        if (reconcile_needed || before.is_some())
            && reconciliation.is_none()
            && Instant::now() >= next
        {
            let historical = pg && before.is_some() && (cold_due || !reconcile_needed);
            if !historical {
                reconcile_needed = false;
            }
            cold_due = !historical;
            if pg {
                next = Instant::now() + PG_RECONCILE_INTERVAL;
            }
            let db = db.clone();
            let cancellation = cancellation.clone();
            let slots = Arc::clone(&slots);
            let pressure = Arc::clone(&pressure);
            reconciliation = Some(tokio::spawn(async move {
                let day = match &db {
                    ObservationStore::Postgres(pool, _) if historical => {
                        sqlx::query_scalar::<_, Option<chrono::NaiveDate>>("SELECT max(partition_day) FROM observation_member_index WHERE partition_day<$1")
                            .bind(before).fetch_one(pool).await?
                    }
                    ObservationStore::Postgres(..) => Some(chrono::Utc::now().date_naive()),
                    _ => None,
                };
                if !historical || day.is_some() {
                    reconcile_with_slots(&db, &cancellation, &slots, pressure.as_ref(), day)
                        .await?;
                }
                Ok(if historical { day } else { before.or(day) })
            }));
        }
        let now = Instant::now();
        let pressured = pressure();
        if pending.due(now, pressured) {
            let batch = pending.take_batch();
            let remaining =
                index_batch(&db, &batch, &cancellation, &slots, pressure.as_ref(), None).await;
            // PG 的剩余项可能在等全库 xmin；交回事件循环合并通知，避免持续空转。
            pending.pg_continuation =
                matches!(db, ObservationStore::Postgres(..)) && !remaining.is_empty();
            pending.finish_batch(remaining, Instant::now());
            if cancellation.is_cancelled() {
                break;
            }
            // 低负载下仍有积压或大 Interaction 分页续批时立即继续，不再追加合并等待。
            if !pending.ready.is_empty() && !pressure() {
                tokio::task::yield_now().await;
                continue;
            }
        }
        let deadline = pending.deadline(Instant::now(), pressure());
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => break,
            _ = async {
                match deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            } => {}
            _ = tokio::time::sleep_until(next), if pg && (reconcile_needed || before.is_some()) && reconciliation.is_none() => {},
            result = async {
                match reconciliation.as_mut() {
                    Some(task) => task.await,
                    None => std::future::pending().await,
                }
            } => {
                match result {
                    Ok(Ok(cursor)) => before = cursor,
                    Ok(Err(error)) => tracing::warn!(error = ?error, "history search reconciliation failed"),
                    Err(error) => tracing::warn!(error = ?error, "history search reconciliation task failed"),
                }
                reconciliation = None;
            }
            update = updates.recv() => match update {
                Ok(ObservationUpdate::ResetRequired { .. })
                | Err(broadcast::error::RecvError::Lagged(_)) => reconcile_needed = true,
                Ok(update) => {
                    if pending.push(update, Instant::now()) {
                        reconcile_needed = true;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
            sweep = sweeps.recv() => match sweep {
                Some(()) => reconcile_needed = true,
                None => break,
            },
        }
        // 合并已排队的通知；PG 通过日游标补齐丢失的更新。
        let drain_now = Instant::now();
        for _ in 0..MAX_PENDING {
            match updates.try_recv() {
                Ok(ObservationUpdate::ResetRequired { .. })
                | Err(broadcast::error::TryRecvError::Lagged(_)) => reconcile_needed = true,
                Ok(update) => {
                    if pending.push(update, drain_now) {
                        reconcile_needed = true;
                    }
                }
                Err(
                    broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed,
                ) => break,
            }
        }
        while sweeps.try_recv().is_ok() {
            reconcile_needed = true;
        }
    }
    // 不让子任务脱离 Gateway 生命周期；关闭时中断事务并等待回滚清理。
    if let Some(task) = reconciliation {
        task.abort();
        if let Err(error) = task.await
            && !error.is_cancelled()
        {
            tracing::warn!(error = ?error, "history search reconciliation task failed");
        }
    }
}

async fn index_batch(
    db: &ObservationStore,
    batch: &[String],
    cancellation: &CancellationToken,
    slots: &Semaphore,
    pressure: &(dyn Fn() -> bool + Send + Sync),
    day: Option<chrono::NaiveDate>,
) -> Vec<String> {
    if batch.is_empty() {
        return Vec::new();
    }
    match db {
        ObservationStore::Sqlite(pool, _) => {
            let result = tokio::select! {
                _ = cancellation.cancelled() => return Vec::new(),
                result = with_slot(slots, index_sqlite_batch(pool, batch)) => result,
            };
            match result {
                Ok(more) => more,
                Err(error) => {
                    // 单个失败不阻断同批其它 Interaction：回退到逐条索引隔离故障。
                    tracing::debug!(error = ?error, batch_len = batch.len(), "batched history search indexing failed; falling back to per-interaction indexing");
                    for id in batch {
                        index_until_current(db, id, cancellation, slots, pressure).await;
                        if cancellation.is_cancelled() {
                            break;
                        }
                    }
                    Vec::new()
                }
            }
        }
        ObservationStore::Postgres(pool, _) => {
            // 对账已知分区，通知只有 ID；失败回退也保留同一分区约束。
            let result = tokio::select! {
                _ = cancellation.cancelled() => return Vec::new(),
                result = with_slot(slots, index_postgres_batch_on(pool, batch, day)) => result,
            };
            match result {
                Ok(more) => more,
                Err(error) => {
                    // 单个失败不阻断同批其它 Interaction：回退到逐条单页索引隔离故障。
                    tracing::debug!(
                        error = ?error,
                        batch_len = batch.len(),
                        "batched postgres history search indexing failed; falling back to per-interaction indexing"
                    );
                    let mut more = Vec::new();
                    for id in batch {
                        if cancellation.is_cancelled() {
                            break;
                        }
                        let result = tokio::select! {
                            _ = cancellation.cancelled() => return Vec::new(),
                            result = with_slot(slots, index_postgres_on(pool, id, day)) => result,
                        };
                        match result {
                            Ok(true) => more.push(id.clone()),
                            Ok(false) => {}
                            Err(error) => {
                                tracing::warn!(error = ?error, interaction = id, "history search indexing failed");
                            }
                        }
                    }
                    more
                }
            }
        }
    }
}

async fn index_until_current(
    db: &ObservationStore,
    id: &str,
    cancellation: &CancellationToken,
    slots: &Semaphore,
    pressure: &(dyn Fn() -> bool + Send + Sync),
) {
    loop {
        let result = tokio::select! {
            _ = cancellation.cancelled() => return,
            result = with_slot(slots, index_one(db, id)) => result,
        };
        match result {
            Ok(true) => {
                if !yield_under_pressure(cancellation, pressure, PRESSURE_PAGE_DELAY).await {
                    return;
                }
            }
            Ok(false) => return,
            Err(error) => {
                tracing::warn!(error = ?error, interaction = id, "history search indexing failed");
                return;
            }
        }
    }
}

/// 键集分页保证单个失败不阻断后续 Interaction；下一次对账重试失败目标。
/// PostgreSQL 按提交事务水位推进，多实例通过旧水位比较避免重复建段。
#[cfg(any(test, feature = "test-support"))]
pub async fn reconcile(
    db: &ObservationStore,
    cancellation: &CancellationToken,
) -> anyhow::Result<()> {
    let slots = index_slots(db);
    let ObservationStore::Postgres(pool, _) = db else {
        return reconcile_with_slots(db, cancellation, &slots, &|| false, None).await;
    };
    // 显式对账覆盖所有现存分区，不受后台游标和节流影响。
    let days: Vec<chrono::NaiveDate> = tokio::select! {
        _ = cancellation.cancelled() => return Ok(()),
        days = sqlx::query_scalar("SELECT DISTINCT partition_day FROM observation_member_index ORDER BY partition_day DESC").fetch_all(pool) => days?,
    };
    for day in days {
        if cancellation.is_cancelled() {
            break;
        }
        reconcile_with_slots(db, cancellation, &slots, &|| false, Some(day)).await?;
    }
    Ok(())
}

#[tracing::instrument(target = "stravia::perf", name = "history.search.reconcile", skip_all, fields(?day))]
async fn reconcile_with_slots(
    db: &ObservationStore,
    cancellation: &CancellationToken,
    slots: &Semaphore,
    pressure: &(dyn Fn() -> bool + Send + Sync),
    day: Option<chrono::NaiveDate>,
) -> anyhow::Result<()> {
    let sql = reconcile_sql(matches!(db, ObservationStore::Postgres(..)));
    let mut cursor = String::new();
    loop {
        if !wait_reconcile_pressure(cancellation, pressure).await {
            return Ok(());
        }
        let limit = if pressure() {
            RECONCILE_PRESSURE_BATCH
        } else {
            RECONCILE_BATCH
        };
        let rows: Vec<String> = tokio::select! {
            _ = cancellation.cancelled() => return Ok(()),
            result = with_slot(slots, behind_rows(db, &sql, &cursor, limit, day)) => result?,
        };
        let Some(last) = rows.last() else {
            return Ok(());
        };
        let done = (rows.len() as i64) < limit;
        cursor.clone_from(last);
        let mut remaining = index_batch(db, &rows, cancellation, slots, pressure, day).await;
        while !remaining.is_empty() && !cancellation.is_cancelled() {
            if !wait_reconcile_pressure(cancellation, pressure).await {
                return Ok(());
            }
            if matches!(db, ObservationStore::Postgres(..)) {
                // 等候全库 xmin 前移，不持有连接或调度槽位。
                tokio::select! {
                    _ = cancellation.cancelled() => return Ok(()),
                    _ = tokio::time::sleep(COALESCE_DELAY) => {}
                }
            } else {
                tokio::task::yield_now().await;
            }
            remaining = index_batch(db, &remaining, cancellation, slots, pressure, day).await;
        }
        if done || cancellation.is_cancelled() {
            return Ok(());
        }
        tokio::task::yield_now().await;
    }
}

/// 在不持有任何槽位或数据库事务的前提下，于分页续批间按压力有界让步。
async fn yield_under_pressure(
    cancellation: &CancellationToken,
    pressure: &(dyn Fn() -> bool + Send + Sync),
    delay: Duration,
) -> bool {
    if cancellation.is_cancelled() {
        return false;
    }
    if !pressure() {
        tokio::task::yield_now().await;
        return !cancellation.is_cancelled();
    }
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => false,
        _ = tokio::time::sleep(delay) => true,
    }
}

/// 在不持有任何槽位或数据库事务的前提下，对账遇到前台积压时按小步轮询有界让步。
/// 积压解除立即恢复；持续积压最多等待 `RECONCILE_PRESSURE_MAX_WAIT` 后仍推进，避免饿死。
async fn wait_reconcile_pressure(
    cancellation: &CancellationToken,
    pressure: &(dyn Fn() -> bool + Send + Sync),
) -> bool {
    if cancellation.is_cancelled() {
        return false;
    }
    if !pressure() {
        return true;
    }
    let deadline = Instant::now() + RECONCILE_PRESSURE_MAX_WAIT;
    while pressure() {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let step = (deadline - now).min(RECONCILE_PRESSURE_POLL);
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => return false,
            _ = tokio::time::sleep(step) => {}
        }
    }
    !cancellation.is_cancelled()
}

#[tracing::instrument(
    target = "stravia::perf",
    name = "history.search.behind_rows",
    skip_all
)]
async fn behind_rows(
    db: &ObservationStore,
    sql: &str,
    cursor: &str,
    limit: i64,
    day: Option<chrono::NaiveDate>,
) -> anyhow::Result<Vec<String>> {
    match db {
        ObservationStore::Sqlite(pool, _) => Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(cursor)
            .bind(limit)
            .fetch_all(pool)
            .await?),
        ObservationStore::Postgres(pool, _) => {
            let mut conn = pool.acquire().await?;
            behind_postgres(
                &mut conn,
                sql,
                cursor,
                limit,
                day.expect("PG reconciliation day"),
            )
            .await
        }
    }
}

// 即使最终选中自定义计划，PG 第六次执行时试建通用计划也会锁定全部日分区。
pub(super) async fn behind_postgres(
    conn: &mut sqlx::PgConnection<'_>,
    sql: &str,
    cursor: &str,
    limit: i64,
    day: chrono::NaiveDate,
) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(cursor)
        .bind(limit)
        .bind(day)
        .persistent(false)
        .fetch_all(conn)
        .await?)
}

async fn index_one(db: &ObservationStore, interaction: &str) -> anyhow::Result<bool> {
    match db {
        ObservationStore::Sqlite(pool, _) => index_sqlite(pool, interaction).await,
        ObservationStore::Postgres(pool, _) => index_postgres(pool, interaction).await,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::interaction_observation::ObservationEvent;

    fn event(id: &str, kind: &str) -> ObservationUpdate {
        ObservationUpdate::Event(ObservationEvent {
            sequence: 1,
            occurred_at: 1,
            interaction_id: Some(id.into()),
            run_id: None,
            rejection_id: None,
            kind: kind.into(),
            payload: serde_json::Value::Null,
        })
    }

    #[tokio::test(start_paused = true)]
    async fn finished_runs_advance_without_starving_active_streams() {
        let mut pending = PendingIndex::default();
        pending.push(event("stream", "run_admitted"), Instant::now());
        pending.push(event("short", "user_input_recorded"), Instant::now());
        tokio::time::advance(COALESCE_DELAY).await;
        assert!(!pending.due(Instant::now(), false));
        pending.push(event("short", "run_finished"), Instant::now());
        pending.push(event("short", "model_turn_finished"), Instant::now());
        tokio::time::advance(COALESCE_DELAY).await;
        assert!(pending.due(Instant::now(), false));
        assert_eq!(pending.take_batch(), vec!["short"]);
        pending.finish_batch(Vec::new(), Instant::now());
        pending.push(event("stream", "client_visible_content"), Instant::now());
        tokio::time::advance(ACTIVE_WINDOW - COALESCE_DELAY * 2).await;
        assert!(pending.due(Instant::now(), false));
        assert_eq!(pending.take_batch(), vec!["stream"]);
        pending.finish_batch(Vec::new(), Instant::now());
    }

    #[tokio::test(start_paused = true)]
    async fn pressure_coalesces_terminals_and_paces_without_starving() {
        let mut pending = PendingIndex::default();
        pending.push(event("a", "run_finished"), Instant::now());
        tokio::time::advance(COALESCE_DELAY).await;
        assert!(
            !pending.due(Instant::now(), true),
            "under pressure, terminal runs coalesce past low-load delay"
        );
        // 压力解除时立即恢复低负载实时路径。
        assert!(pending.due(Instant::now(), false));

        // 持续压力下在 PRESSURE_COALESCE_DELAY 到期并合并期间到达的终态。
        pending.push(event("b", "run_state_changed"), Instant::now());
        tokio::time::advance(PRESSURE_COALESCE_DELAY - COALESCE_DELAY).await;
        assert!(pending.due(Instant::now(), true));
        assert_eq!(pending.take_batch(), vec!["a", "b"]);
        pending.finish_batch(Vec::new(), Instant::now());

        // 满批在持续压力下仍受批间冷却约束，但到期后必推进不饿死。
        for i in 0..INDEX_BATCH_LIMIT {
            assert!(!pending.push(event(&format!("id-{i:03}"), "run_finished"), Instant::now()));
        }
        assert!(!pending.due(Instant::now(), true));
        tokio::time::advance(PRESSURE_BATCH_GAP - Duration::from_millis(1)).await;
        assert!(!pending.due(Instant::now(), true));
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(pending.due(Instant::now(), true));
        assert_eq!(pending.take_batch().len(), INDEX_BATCH_LIMIT);
        pending.finish_batch(Vec::new(), Instant::now());

        // 活跃流在持续压力下推迟到 PRESSURE_ACTIVE_WINDOW，但不饿死。
        pending.push(event("stream", "run_admitted"), Instant::now());
        tokio::time::advance(ACTIVE_WINDOW).await;
        assert!(!pending.due(Instant::now(), true));
        tokio::time::advance(PRESSURE_ACTIVE_WINDOW - ACTIVE_WINDOW).await;
        assert!(pending.due(Instant::now(), true));
        assert_eq!(pending.take_batch(), vec!["stream"]);
    }

    #[tokio::test(start_paused = true)]
    async fn full_pending_bounds_memory_and_still_promotes_active_to_ready() {
        let mut pending = PendingIndex::default();
        for i in 0..MAX_PENDING {
            assert!(!pending.push(event(&format!("a-{i:03}"), "run_admitted"), Instant::now()));
        }
        assert!(pending.full());
        // 未追踪的新 ID 触发对账兜底，不突破 MAX_PENDING。
        assert!(pending.push(event("overflow", "run_finished"), Instant::now()));
        assert_eq!(pending.active.len() + pending.ready.len(), MAX_PENDING);
        // 已追踪的活跃 ID 仍可原位晋升为终态。
        assert!(!pending.push(event("a-000", "run_finished"), Instant::now()));
        assert!(pending.ready.contains("a-000"));
        assert_eq!(pending.active.len() + pending.ready.len(), MAX_PENDING);
    }

    #[tokio::test(start_paused = true)]
    async fn reconciliation_resumes_on_relief_timeout_or_cancellation() {
        let cancel = CancellationToken::new();
        let busy = AtomicBool::new(true);
        let probe = || busy.load(Ordering::Relaxed);
        let mut waiting = Box::pin(wait_reconcile_pressure(&cancel, &probe));
        assert!(futures::poll!(&mut waiting).is_pending());
        busy.store(false, Ordering::Relaxed);
        tokio::time::advance(RECONCILE_PRESSURE_POLL).await;
        assert!(matches!(
            futures::poll!(&mut waiting),
            std::task::Poll::Ready(true)
        ));

        busy.store(true, Ordering::Relaxed);
        let mut sustained = Box::pin(wait_reconcile_pressure(&cancel, &probe));
        assert!(futures::poll!(&mut sustained).is_pending());
        tokio::time::advance(RECONCILE_PRESSURE_MAX_WAIT).await;
        assert!(matches!(
            futures::poll!(&mut sustained),
            std::task::Poll::Ready(true)
        ));

        let mut cancelled = Box::pin(wait_reconcile_pressure(&cancel, &probe));
        assert!(futures::poll!(&mut cancelled).is_pending());
        cancel.cancel();
        assert!(matches!(
            futures::poll!(&mut cancelled),
            std::task::Poll::Ready(false)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn paginated_remaining_requeues_with_pressure_cooldown_without_starving() {
        let mut pending = PendingIndex::default();
        pending.push(event("huge", "run_finished"), Instant::now());
        tokio::time::advance(COALESCE_DELAY).await;
        assert!(pending.due(Instant::now(), false));
        assert_eq!(pending.take_batch(), vec!["huge"]);
        // 模拟单页未消化完返回 remaining；低负载立即可续批，压力下受 PRESSURE_BATCH_GAP 节流但不饿死。
        pending.finish_batch(vec!["huge".into()], Instant::now());
        assert!(pending.due(Instant::now(), false));
        assert!(!pending.due(Instant::now(), true));
        tokio::time::advance(PRESSURE_BATCH_GAP).await;
        assert!(pending.due(Instant::now(), true));
        assert_eq!(pending.take_batch(), vec!["huge"]);
    }
}
