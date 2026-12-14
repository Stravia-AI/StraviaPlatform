//! 后台维护历史检索索引，并在通知丢失或升级后逐批对账。

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use futures::{StreamExt, stream::FuturesUnordered};
use stravia_runtime_contract::CancellationToken;
use tokio::sync::{Semaphore, broadcast, mpsc};
use tokio::time::Instant;

use super::{ObservationUpdate, eligible, store::ObservationStore};
use crate::history_recall::index::{index_postgres, index_sqlite, index_sqlite_batch};

const RECONCILE_BATCH: i64 = 64;
const COALESCE_DELAY: Duration = Duration::from_millis(50);
const INDEX_BATCH_LIMIT: usize = 64;
// 运行中的增量只保留 ID。终态会重建完整索引，短请求不必为每个阶段抢占写租约。
const ACTIVE_WINDOW: Duration = Duration::from_secs(2);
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
    active_until: Option<Instant>,
    flush_at: Option<Instant>,
}

impl PendingIndex {
    fn push(&mut self, update: ObservationUpdate) {
        let (id, kind) = match update {
            ObservationUpdate::Event(event) => (event.interaction_id, event.kind),
            ObservationUpdate::Change(change) => (change.interaction_id, change.kind),
            _ => return,
        };
        let Some(id) = id else { return };
        if matches!(kind.as_str(), "run_finished" | "run_state_changed") {
            self.active.remove(&id);
            if self.active.is_empty() {
                self.active_until = None;
            }
            self.ready.insert(id);
            self.flush_at
                .get_or_insert_with(|| Instant::now() + COALESCE_DELAY);
        } else if !self.ready.contains(&id) {
            self.active.insert(id);
            // 从第一次通知起算，连续流式事件不能把截止时间向后推。
            self.active_until
                .get_or_insert_with(|| Instant::now() + ACTIVE_WINDOW);
        }
    }

    fn full(&self) -> bool {
        self.active.len() + self.ready.len() >= MAX_PENDING
    }

    fn deadline(&self) -> Option<Instant> {
        self.flush_at.into_iter().chain(self.active_until).min()
    }

    fn due(&mut self) -> bool {
        let now = Instant::now();
        if self.full() || self.active_until.is_some_and(|at| now >= at) {
            self.ready.append(&mut self.active);
            self.active_until = None;
            self.flush_at = Some(now);
        }
        self.ready.len() >= INDEX_BATCH_LIMIT || self.flush_at.is_some_and(|at| now >= at)
    }
}

pub fn index_progress_inconsistent(interaction: &str, progress: &str) -> String {
    format!(
        "{progress}.interaction_id IS NULL OR {interaction}.last_event_sequence<>{progress}.last_event_sequence OR ({interaction}.status NOT IN ('running','waiting_client'))<>COALESCE({progress}.indexed_terminal,FALSE)"
    )
}

fn reconcile_sql() -> String {
    let member = eligible("i");
    let inconsistent = index_progress_inconsistent("i", "p");
    format!(
        "SELECT i.id FROM interaction_observations i LEFT JOIN history_search_progress p ON p.interaction_id=i.id WHERE i.id>$1 AND ((({member}) AND ({inconsistent})) OR (NOT ({member}) AND (p.interaction_id IS NOT NULL OR EXISTS (SELECT 1 FROM history_search_segments s WHERE s.interaction_id=i.id)))) ORDER BY i.id LIMIT $2"
    )
}

/// 异步合并已提交事件并补齐历史索引；启动对账不阻塞 Gateway 就绪。
/// 通知丢失后重新对账；取消时结束在途索引与对账任务，未提交的进度由下次启动恢复。
pub async fn run(
    db: ObservationStore,
    mut updates: broadcast::Receiver<ObservationUpdate>,
    mut sweeps: mpsc::Receiver<()>,
    cancellation: CancellationToken,
) {
    let slots = Arc::new(index_slots(&db));
    let mut reconcile_needed = true;
    let mut reconciliation: Option<tokio::task::JoinHandle<anyhow::Result<()>>> = None;
    let mut pending = PendingIndex::default();
    loop {
        if reconcile_needed && reconciliation.is_none() {
            let db = db.clone();
            let cancellation = cancellation.clone();
            let slots = Arc::clone(&slots);
            reconciliation = Some(tokio::spawn(async move {
                reconcile_with_slots(&db, &cancellation, &slots).await
            }));
            reconcile_needed = false;
        }
        if pending.due() {
            let mut batch = Vec::with_capacity(pending.ready.len().min(INDEX_BATCH_LIMIT));
            while batch.len() < INDEX_BATCH_LIMIT {
                let Some(id) = pending.ready.pop_first() else {
                    break;
                };
                batch.push(id);
            }
            let remaining = index_batch(&db, &batch, &cancellation, &slots).await;
            pending.ready.extend(remaining);
            if cancellation.is_cancelled() {
                break;
            }
            // 仍有积压或大 Interaction 分页续批时立即继续，不再追加合并等待。
            pending.flush_at = (!pending.ready.is_empty()).then(Instant::now);
            if !pending.ready.is_empty() {
                tokio::task::yield_now().await;
                continue;
            }
        }
        let deadline = pending.deadline();
        tokio::select! {
            _ = cancellation.cancelled() => break,
            _ = async {
                match deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            } => {}
            result = async {
                match reconciliation.as_mut() {
                    Some(task) => task.await,
                    None => std::future::pending().await,
                }
            } => {
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => tracing::warn!(error = ?error, "history search reconciliation failed"),
                    Err(error) => tracing::warn!(error = ?error, "history search reconciliation task failed"),
                }
                reconciliation = None;
            }
            update = updates.recv() => match update {
                Ok(ObservationUpdate::ResetRequired { .. })
                | Err(broadcast::error::RecvError::Lagged(_)) => reconcile_needed = true,
                Ok(update) => pending.push(update),
                Err(broadcast::error::RecvError::Closed) => break,
            },
            sweep = sweeps.recv() => match sweep {
                Some(()) => reconcile_needed = true,
                None => break,
            },
        }
        // 合并已排队的通知；丢失通知时全量对账覆盖所有受影响的 Interaction。
        for _ in 0..MAX_PENDING {
            if pending.full() {
                break;
            }
            match updates.try_recv() {
                Ok(ObservationUpdate::ResetRequired { .. })
                | Err(broadcast::error::TryRecvError::Lagged(_)) => reconcile_needed = true,
                Ok(update) => pending.push(update),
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
                        index_until_current(db, id, cancellation, slots).await;
                        if cancellation.is_cancelled() {
                            break;
                        }
                    }
                    Vec::new()
                }
            }
        }
        ObservationStore::Postgres(_, _) => {
            // 批内 ID 已去重；同一 Interaction 的分页仍按序执行。取消直接丢弃在途
            // future，事务随之回滚；不分离任务，也不改变观测事件的全局提交顺序。
            let mut jobs = FuturesUnordered::new();
            for id in batch {
                if cancellation.is_cancelled() {
                    return Vec::new();
                }
                jobs.push(index_until_current(db, id, cancellation, slots));
                if jobs.len() == PG_INDEX_CONCURRENCY {
                    jobs.next().await;
                }
            }
            while jobs.next().await.is_some() {}
            Vec::new()
        }
    }
}

async fn index_until_current(
    db: &ObservationStore,
    id: &str,
    cancellation: &CancellationToken,
    slots: &Semaphore,
) {
    loop {
        let result = tokio::select! {
            _ = cancellation.cancelled() => return,
            result = with_slot(slots, index_one(db, id)) => result,
        };
        match result {
            Ok(true) => tokio::task::yield_now().await,
            Ok(false) => return,
            Err(error) => {
                tracing::warn!(error = ?error, interaction = id, "history search indexing failed");
                return;
            }
        }
    }
}

/// 键集分页保证单个失败不阻断后续 Interaction；下一次对账重试失败目标。
/// PostgreSQL 的索引事务先锁 Interaction 再锁进度，多实例重复选择不会重复建段。
pub async fn reconcile(
    db: &ObservationStore,
    cancellation: &CancellationToken,
) -> anyhow::Result<()> {
    reconcile_with_slots(db, cancellation, &index_slots(db)).await
}

async fn reconcile_with_slots(
    db: &ObservationStore,
    cancellation: &CancellationToken,
    slots: &Semaphore,
) -> anyhow::Result<()> {
    let sql = reconcile_sql();
    let mut cursor = String::new();
    loop {
        let rows: Vec<String> = tokio::select! {
            _ = cancellation.cancelled() => return Ok(()),
            result = with_slot(slots, behind_rows(db, &sql, &cursor)) => result?,
        };
        let Some(last) = rows.last() else {
            return Ok(());
        };
        cursor.clone_from(last);
        let mut remaining = index_batch(db, &rows, cancellation, slots).await;
        while !remaining.is_empty() && !cancellation.is_cancelled() {
            tokio::task::yield_now().await;
            remaining = index_batch(db, &remaining, cancellation, slots).await;
        }
        if cancellation.is_cancelled() {
            return Ok(());
        }
        tokio::task::yield_now().await;
    }
}

async fn behind_rows(
    db: &ObservationStore,
    sql: &str,
    cursor: &str,
) -> anyhow::Result<Vec<String>> {
    match db {
        ObservationStore::Sqlite(pool, _) => Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(cursor)
            .bind(RECONCILE_BATCH)
            .fetch_all(pool)
            .await?),
        ObservationStore::Postgres(pool, _) => Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(cursor)
            .bind(RECONCILE_BATCH)
            .fetch_all(pool)
            .await?),
    }
}

async fn index_one(db: &ObservationStore, interaction: &str) -> anyhow::Result<bool> {
    match db {
        ObservationStore::Sqlite(pool, _) => index_sqlite(pool, interaction).await,
        ObservationStore::Postgres(pool, _) => index_postgres(pool, interaction).await,
    }
}

#[cfg(test)]
mod tests {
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
        pending.push(event("stream", "run_admitted"));
        pending.push(event("short", "user_input_recorded"));
        tokio::time::advance(COALESCE_DELAY).await;
        assert!(!pending.due());
        pending.push(event("short", "run_finished"));
        pending.push(event("short", "model_turn_finished"));
        tokio::time::advance(COALESCE_DELAY).await;
        assert!(pending.due());
        assert_eq!(pending.ready.pop_first().as_deref(), Some("short"));
        assert!(pending.ready.is_empty());
        pending.flush_at = None;
        pending.push(event("stream", "client_visible_content"));
        tokio::time::advance(ACTIVE_WINDOW - COALESCE_DELAY * 2).await;
        assert!(pending.due());
        assert_eq!(pending.ready.pop_first().as_deref(), Some("stream"));
        assert!(pending.ready.is_empty());
    }
}
