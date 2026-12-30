//! 同步 Drop 收尾和异步请求共用有界队列。结算在独立线程推进 I/O，
//! 同步路径不进入 Tokio 执行器，异步路径在队列满时让出调用方线程。
use super::AttemptUsage;
use crate::pg18::batcher::{Confirmation, Drained, Pending, Receipt, drain};
use anyhow::{Context, Result, ensure};
use async_channel::Sender;
use parking_lot::Mutex;
use sqlx::{PgPool, postgres::PgPoolOptions, types::Json};
use std::{thread::JoinHandle, time::Duration};
use tokio::sync::oneshot;

#[cfg(test)]
mod tests;

const MAX_BATCH: usize = 64;
const WINDOW: Duration = Duration::from_millis(3);

#[derive(Clone)]
pub(crate) struct Settlement {
    pub usage: AttemptUsage,
    pub observation: serde_json::Value,
}

pub(crate) struct BillingSettler {
    sender: Mutex<Option<Sender<Pending>>>,
    worker: tokio::sync::Mutex<Option<JoinHandle<Result<Drained>>>>,
}

impl BillingSettler {
    pub(crate) fn start(pool: &PgPool) -> Self {
        let (sender, receiver) = async_channel::bounded(MAX_BATCH * 8);
        let options = pool.connect_options();
        let config = pool.migration_pool().options();
        // 仅在借用空闲连接、尚未 BEGIN 时探活并让 SQLx 丢弃坏连接。COMMIT 结果不明不得重试。
        let dedicated = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(config.get_acquire_timeout())
            .idle_timeout(config.get_idle_timeout())
            .max_lifetime(config.get_max_lifetime())
            .test_before_acquire(true);
        let worker = std::thread::Builder::new()
            .name("billing".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                Ok(runtime.block_on(async move {
                    let pool = dedicated.connect_lazy_with((*options).clone());
                    let drained = drain(pool.clone(), receiver, MAX_BATCH, WINDOW).await;
                    pool.close().await;
                    drained
                }))
            });
        if let Err(error) = &worker {
            tracing::error!(%error, "billing worker unavailable");
        }
        Self {
            sender: Mutex::new(Some(sender)),
            worker: tokio::sync::Mutex::new(worker.ok()),
        }
    }

    fn sender(&self) -> Result<Sender<Pending>> {
        self.sender
            .lock()
            .clone()
            .context("billing worker stopped")
            .inspect_err(|_| {
                metrics::counter!("stravia_billing_shutdown_rejections_total").increment(1);
            })
    }

    pub(crate) async fn submit_async(&self, entry: Settlement) -> Result<Receipt> {
        entry.usage.validate()?;
        let (ack, done) = oneshot::channel();
        self.sender()?
            .send((
                entry.usage,
                (Some(Json(entry.observation)), Confirmation::Async(ack)),
            ))
            .await
            .map_err(|_| anyhow::anyhow!("billing worker unavailable"))?;
        Ok(done)
    }

    pub(crate) fn submit_sync(&self, entry: Settlement) -> Result<()> {
        entry.usage.validate()?;
        let (ack, done) = std::sync::mpsc::sync_channel(1);
        self.sender()?
            .send_blocking((
                entry.usage,
                (Some(Json(entry.observation)), Confirmation::Sync(ack)),
            ))
            .map_err(|_| anyhow::anyhow!("billing worker unavailable"))?;
        done.recv()?
            .map_err(|_| anyhow::anyhow!("billing commit not confirmed"))
    }

    pub(crate) async fn shutdown(&self) -> Result<()> {
        // 已拿到发送端的请求可继续排队，最后一个发送端释放后，工作线程排空并关闭池。
        drop(self.sender.lock().take());
        let mut worker = self.worker.lock().await;
        if let Some(handle) = worker.take() {
            let drained = tokio::task::spawn_blocking(move || handle.join())
                .await?
                .map_err(|_| anyhow::anyhow!("billing worker panicked"))??;
            ensure!(
                drained.undelivered_failed == 0,
                "undelivered billing failures: {}",
                drained.undelivered_failed
            );
        }
        Ok(())
    }
}
