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

#[derive(Default, Debug)]
pub struct BatchStats {
    pub inserted: usize,
    /// 失败回执次数（原键重提成功不会抹去此前失败）。
    pub failed: usize,
}

pub struct AttemptUsageBatcher {
    queue: mpsc::Sender<Pending>,
    worker: JoinHandle<BatchStats>,
}
impl AttemptUsageBatcher {
    pub fn start(pool: DbPool) -> Self {
        let (queue, rx) = mpsc::channel(LIMIT * 2);
        let worker = tokio::spawn(drain(pool, rx));
        Self { queue, worker }
    }
    pub async fn enqueue(&self, usage: AttemptUsage) -> Result<Receipt> {
        usage.validate()?;
        let (tx, rx) = oneshot::channel();
        self.queue
            .send((usage, tx))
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
    }
}

// 行级数据错误、额度累加溢出和锁定前账户被删可以隔离。连接或事务故障不能扇出重试。
fn classify(error: &anyhow::Error) -> (bool, String) {
    match error.downcast_ref::<sqlx::Error>() {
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

async fn drain(pool: DbPool, mut rx: mpsc::Receiver<Pending>) -> BatchStats {
    let mut stats = BatchStats::default();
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
        let mut receipts = receipts.into_iter();
        let mut work = vec![batch.as_slice()];
        while let Some(part) = work.pop() {
            let result = match settle(&pool, part).await {
                Ok(n) => {
                    stats.inserted += n;
                    Ok(())
                }
                Err(error) => {
                    let (isolatable, e) = classify(&error);
                    if isolatable && part.len() > 1 {
                        let (left, right) = part.split_at(part.len() / 2);
                        // 栈先处理左半，保持回执顺序和同键首条优先。
                        work.extend([right, left]);
                        continue;
                    }
                    stats.failed += part.len();
                    tracing::warn!(error=%e,count=part.len(),"billing settlement failed; replay original keys");
                    Err(Arc::new(error))
                }
            };
            for receipt in receipts.by_ref().take(part.len()) {
                if receipt.send(result.clone()).is_err() {
                    tracing::debug!("billing receipt receiver closed");
                }
            }
        }
    }
    stats
}
