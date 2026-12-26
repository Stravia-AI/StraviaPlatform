//! 队列接收不等于提交。调用者须等待回执，失败或回执中断时用原始幂等键重提。
use super::billing::{AttemptUsage, settle};
use anyhow::{Context, Result};
use std::{sync::Arc, time::Duration};
use stravia_db::DbPool;
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{Instant, timeout_at},
};

const LIMIT: usize = 256;
const DELAY: Duration = Duration::from_millis(100);
type Outcome = Result<(), Arc<anyhow::Error>>;
pub type Receipt = oneshot::Receiver<Outcome>;
type Pending = (AttemptUsage, oneshot::Sender<Outcome>);

pub struct AttemptUsageBatcher {
    queue: mpsc::Sender<Pending>,
    worker: JoinHandle<Result<usize>>,
}
impl AttemptUsageBatcher {
    pub fn start(pool: DbPool) -> Self {
        let (queue, rx) = mpsc::channel(LIMIT * 2);
        let worker = tokio::spawn(drain(pool, rx));
        Self { queue, worker }
    }
    pub async fn enqueue(&self, usage: AttemptUsage) -> Result<Receipt> {
        let (tx, rx) = oneshot::channel();
        self.queue
            .send((usage, tx))
            .await
            .map_err(|_| anyhow::anyhow!("billing queue closed"))?;
        Ok(rx)
    }
    /// 停止接收后刷完所有已接收项，返回本实例新增的账单数。
    pub async fn shutdown(self) -> Result<usize> {
        drop(self.queue);
        self.worker
            .await
            .context("billing batcher stopped unexpectedly")?
    }
}

async fn drain(pool: DbPool, mut rx: mpsc::Receiver<Pending>) -> Result<usize> {
    let mut inserted = 0;
    let mut failed = 0;
    while let Some(first) = rx.recv().await {
        let deadline = Instant::now() + DELAY;
        let mut pending = vec![first];
        while pending.len() < LIMIT {
            match timeout_at(deadline, rx.recv()).await {
                Ok(Some(item)) => pending.push(item),
                _ => break,
            }
        }
        let (batch, receipts): (Vec<_>, Vec<_>) = pending.into_iter().unzip();
        let result = settle(&pool, &batch)
            .await
            .map(|n| inserted += n)
            .map_err(|e| {
                failed += batch.len();
                tracing::warn!(
                    count = batch.len(),
                    "billing batch failed; callers must replay original keys"
                );
                Arc::new(e)
            });
        for receipt in receipts {
            if receipt.send(result.clone()).is_err() {
                tracing::debug!("billing receipt receiver closed");
            }
        }
    }
    anyhow::ensure!(failed == 0, "{failed} billing records failed; see receipts");
    Ok(inserted)
}
