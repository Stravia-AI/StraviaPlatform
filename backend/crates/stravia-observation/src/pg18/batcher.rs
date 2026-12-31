//! 队列接收不等于提交。调用者须等待回执，失败或回执中断时用原始幂等键重提。
use super::billing::{AttemptUsage, settle_observed};
use anyhow::{Context, Result};
use sqlx::{PgPool, types::Json};
use std::{sync::Arc, time::Duration};
use stravia_db::DbPool;
use tokio::{
    sync::oneshot,
    task::JoinHandle,
    time::{Instant, timeout_at},
};

const LIMIT: usize = 256;
const DELAY: Duration = Duration::from_millis(100);
type Outcome = Result<(), Arc<anyhow::Error>>;
pub type Receipt = oneshot::Receiver<Outcome>;
pub(super) enum Confirmation {
    Async(oneshot::Sender<Outcome>),
    Sync(std::sync::mpsc::SyncSender<Outcome>),
}
impl Confirmation {
    pub(super) fn deliver(self, result: Outcome) -> bool {
        match self {
            Self::Async(tx) => tx.send(result).is_ok(),
            Self::Sync(tx) => tx.send(result).is_ok(),
        }
    }
}
pub(super) type Pending = (
    AttemptUsage,
    (Option<Json<serde_json::Value>>, Confirmation),
);

#[derive(Default)]
pub(super) struct Drained {
    pub stats: BatchStats,
    pub undelivered_failed: usize,
}

#[derive(Default, Debug)]
pub struct BatchStats {
    pub inserted: usize,
    /// 失败回执次数（原键重提成功不会抹去此前失败）。
    pub failed: usize,
}

pub struct AttemptUsageBatcher {
    queue: async_channel::Sender<Pending>,
    worker: JoinHandle<Drained>,
}
impl AttemptUsageBatcher {
    pub fn start(pool: DbPool) -> Self {
        let (queue, rx) = async_channel::bounded(LIMIT * 2);
        let worker = tokio::spawn(drain(
            PgPool::from_native(pool.primary().clone()),
            rx,
            LIMIT,
            DELAY,
        ));
        Self { queue, worker }
    }
    pub async fn enqueue(&self, usage: AttemptUsage) -> Result<Receipt> {
        usage.validate()?;
        let (tx, rx) = oneshot::channel();
        self.queue
            .send((usage, (None, Confirmation::Async(tx))))
            .await
            .map_err(|_| anyhow::anyhow!("billing queue closed"))?;
        Ok(rx)
    }
    /// 停止接收后刷完所有已接收项，历史失败由回执与统计报告，不是停机错误。
    pub async fn shutdown(self) -> Result<BatchStats> {
        drop(self.queue);
        self.worker
            .await
            .context("billing batcher stopped unexpectedly")
            .map(|drained| drained.stats)
    }
}

// 行级数据错误、额度累加溢出和锁定前账户被删可以隔离。连接或事务故障不能扇出重试。
fn classify(error: &anyhow::Error) -> (bool, String) {
    match error
        .chain()
        .find_map(|cause| cause.downcast_ref::<sqlx::Error>())
    {
        Some(sqlx::Error::Database(db)) => {
            let code = db.code().unwrap_or_default();
            (
                code.starts_with("22") || code.starts_with("23") || code == "54000",
                code.into_owned(),
            )
        }
        Some(sqlx::Error::ColumnDecode { .. }) | None => {
            (true, "invalid settlement or ledger data".into())
        }
        Some(_) => (false, "database operation failed".into()),
    }
}

pub(super) async fn drain(
    pool: PgPool,
    rx: async_channel::Receiver<Pending>,
    limit: usize,
    delay: Duration,
) -> Drained {
    let mut drained = Drained::default();
    let stats = &mut drained.stats;
    while let Ok(first) = rx.recv().await {
        let deadline = Instant::now() + delay;
        let mut pending = vec![first];
        while pending.len() < limit {
            match timeout_at(deadline, rx.recv()).await {
                Ok(Ok(item)) => pending.push(item),
                _ => break,
            }
        }
        let (batch, (observations, receipts)): (Vec<_>, (Vec<_>, Vec<_>)) =
            pending.into_iter().unzip();
        let mut receipts = receipts.into_iter();
        let mut work = Vec::new();
        work.push(0..batch.len());
        while let Some(part) = work.pop() {
            let snapshots = observations[part.clone()]
                .iter()
                .any(Option::is_some)
                .then(|| {
                    observations[part.clone()]
                        .iter()
                        .map(|value| value.clone().unwrap_or_else(|| Json(serde_json::json!({}))))
                        .collect()
                });
            let result = match settle_observed(&pool, &batch[part.clone()], snapshots).await {
                Ok(n) => {
                    stats.inserted += n;
                    Ok(())
                }
                Err(error) => {
                    let (isolatable, e) = classify(&error);
                    if isolatable && part.len() > 1 {
                        let mid = part.start + part.len() / 2;
                        // 栈先处理左半，保持回执顺序和同键首条优先。
                        work.extend([mid..part.end, part.start..mid]);
                        continue;
                    }
                    stats.failed += part.len();
                    metrics::counter!("stravia_billing_commit_failures_total")
                        .increment(part.len() as u64);
                    tracing::warn!(error=%e,count=part.len(),"billing settlement failed; replay original keys");
                    Err(Arc::new(error))
                }
            };
            for receipt in receipts.by_ref().take(part.len()) {
                if !receipt.deliver(result.clone()) {
                    if result.is_err() {
                        drained.undelivered_failed += 1;
                    }
                    tracing::debug!("billing receipt receiver closed");
                }
            }
        }
    }
    drained
}

#[cfg(test)]
#[test]
fn wrapped_connection_fault_does_not_split_settlement() {
    let error = anyhow::Error::new(sqlx::Error::PoolClosed)
        .context("settle")
        .context("outer");
    assert!(!classify(&error).0);
}
