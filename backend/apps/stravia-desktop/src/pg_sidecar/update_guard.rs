use super::supervisor::{PgSidecarSupervisor, Running};
use anyhow::{Context, Result};
use std::sync::Arc;
use tokio::{runtime::Handle, sync::OwnedMutexGuard};

/// 暂停期间持有生命周期锁，防止安装覆写与启动/关机交错。
#[must_use]
pub struct PgUpdatePause<T: Send + 'static = ()> {
    supervisor: Arc<PgSidecarSupervisor>,
    runtime: Handle,
    slot: Option<OwnedMutexGuard<Option<Running>>>,
    worker: Option<T>,
    restart: bool,
}

impl PgSidecarSupervisor {
    pub async fn pause_for_update(self: &Arc<Self>) -> Result<PgUpdatePause> {
        self.pause_with_worker(()).await
    }

    pub(crate) async fn pause_with_worker<T: Send + 'static>(
        self: &Arc<Self>,
        worker: T,
    ) -> Result<PgUpdatePause<T>> {
        let mut slot = self
            .running
            .clone()
            .try_lock_owned()
            .context("PostgreSQL lifecycle operation in progress")?;
        let running = slot.take();
        let pause = PgUpdatePause {
            supervisor: self.clone(),
            runtime: Handle::current(),
            slot: Some(slot),
            worker: Some(worker),
            restart: running.is_some(),
        };
        if let Some(pg) = running {
            self.shutdown_running(pg).await?;
        }
        Ok(pause)
    }
}

impl<T: Send + 'static> PgUpdatePause<T> {
    pub fn commit(mut self) {
        self.restart = false;
    }
}

impl<T: Send + 'static> Drop for PgUpdatePause<T> {
    fn drop(&mut self) {
        if self.restart
            && let Some(mut slot) = self.slot.take()
        {
            let supervisor = self.supervisor.clone();
            let worker = self.worker.take();
            // 安装器可能在阻塞线程中取消；回到原运行时，PG 恢复后再释放 Worker 暂停守卫。
            self.runtime.spawn(async move {
                match supervisor.launch().await {
                    Ok(pg) => *slot = Some(pg),
                    Err(error) => {
                        tracing::warn!(%error,"PostgreSQL restart after cancelled update failed")
                    }
                }
                drop(slot);
                drop(worker);
            });
        }
    }
}
