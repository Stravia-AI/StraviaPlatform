use super::supervisor::{PgSidecarSupervisor, Running};
use anyhow::{Context, Result};
use std::sync::Arc;
use tokio::{runtime::Handle, sync::OwnedMutexGuard};

#[async_trait::async_trait]
pub(crate) trait PausedWorker: Send {
    fn commit(self: Box<Self>);
    async fn resume(self: Box<Self>) -> Result<()>;
}

#[cfg(any(test, all(windows, not(feature = "desktop-e2e"))))]
#[async_trait::async_trait]
impl PausedWorker for crate::worker_sidecar::supervisor::UpdatePause {
    fn commit(self: Box<Self>) {
        (*self).commit();
    }
    async fn resume(self: Box<Self>) -> Result<()> {
        (*self).rollback().await
    }
}

/// 只有确认数据库可用后才发恢复指令。停机/重启被取消、失败或提交时保持 Worker 停止。
struct Recovery {
    supervisor: Arc<PgSidecarSupervisor>,
    slot: OwnedMutexGuard<Option<Running>>,
    worker: Option<Box<dyn PausedWorker>>,
    restart: bool,
}

impl Drop for Recovery {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.commit();
        }
    }
}

impl Recovery {
    async fn resume(mut self) -> Result<()> {
        if self.restart {
            *self.slot = Some(
                self.supervisor
                    .launch()
                    .await
                    .context("cannot restore PostgreSQL after update")?,
            );
        }
        if let Some(worker) = self.worker.take() {
            worker.resume().await?;
        }
        Ok(())
    }
}

/// 暂停期间持有生命周期锁，防止安装覆写与启动/关机交错。
#[must_use]
pub struct PgUpdatePause {
    runtime: Handle,
    recovery: Option<Recovery>,
}

impl PgSidecarSupervisor {
    pub async fn pause_for_update(self: &Arc<Self>) -> Result<PgUpdatePause> {
        self.pause_with_worker(None).await
    }

    pub(crate) async fn pause_with_worker(
        self: &Arc<Self>,
        worker: Option<Box<dyn PausedWorker>>,
    ) -> Result<PgUpdatePause> {
        let runtime = Handle::try_current()?;
        let mut slot = self
            .running
            .clone()
            .try_lock_owned()
            .context("PostgreSQL lifecycle operation in progress")?;
        let running = slot.take();
        let recovery = Recovery {
            supervisor: self.clone(),
            slot,
            worker,
            restart: running.is_some(),
        };
        if let Some(pg) = running
            && let Err(stop) = self.shutdown_running(pg).await
        {
            // 未完成停机时不返回已武装守卫，先同步完成恢复或报告双重失败。
            recovery
                .resume()
                .await
                .with_context(|| format!("PostgreSQL pause failed ({stop}); rollback failed"))?;
            return Err(stop);
        }
        Ok(PgUpdatePause {
            runtime,
            recovery: Some(recovery),
        })
    }
}

impl PgUpdatePause {
    pub fn commit(mut self) {
        drop(self.recovery.take());
    }

    pub async fn rollback(mut self) -> Result<()> {
        if let Some(recovery) = self.recovery.take() {
            recovery.resume().await?;
        }
        Ok(())
    }
}

impl Drop for PgUpdatePause {
    fn drop(&mut self) {
        // 安装器取消走显式 rollback；仅在 panic 或调用方丢弃 future 时安排兜底。
        if let Some(recovery) = self.recovery.take() {
            self.runtime.spawn(async move {
                if let Err(error) = recovery.resume().await {
                    tracing::error!(%error,"sidecar update rollback failed; restart Desktop to recover");
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    struct Worker(oneshot::Sender<bool>);
    #[async_trait::async_trait]
    impl PausedWorker for Worker {
        fn commit(self: Box<Self>) {
            self.0.send(false).expect("commit receipt");
        }
        async fn resume(self: Box<Self>) -> Result<()> {
            self.0.send(true).expect("resume receipt");
            Ok(())
        }
    }

    #[tokio::test]
    async fn commit_does_not_resume_worker() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let supervisor = Arc::new(PgSidecarSupervisor::new(temp.path(), temp.path()));
        let (tx, rx) = oneshot::channel();
        let pause = supervisor
            .pause_with_worker(Some(Box::new(Worker(tx))))
            .await?;
        assert!(
            matches!(supervisor.pause_for_update().await, Err(e) if e.to_string().contains("in progress"))
        );
        pause.commit();
        assert!(!rx.await?);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires STRAVIA_TEST_PG_BIN with PostgreSQL 18 and psql"]
    async fn rollback_waits_for_pg_before_resuming_worker() -> Result<()> {
        use std::path::PathBuf;
        struct ProbeWorker {
            root: PathBuf,
            bin: PathBuf,
            ack: oneshot::Sender<()>,
        }
        #[async_trait::async_trait]
        impl PausedWorker for ProbeWorker {
            fn commit(self: Box<Self>) {}
            async fn resume(self: Box<Self>) -> Result<()> {
                let out = tokio::process::Command::new(self.bin.join("psql"))
                    .env_remove("PGUSER")
                    .env_remove("PGHOSTADDR")
                    .env_remove("PGPASSWORD")
                    .env_remove("PGPASSFILE")
                    .args(["-XAtw", "-h"])
                    .arg(self.root.join("pg-run"))
                    .args(["-p", "5432", "-d", "postgres", "-c", "SELECT 1"])
                    .output()
                    .await?;
                anyhow::ensure!(
                    out.status.success() && out.stdout == b"1\n",
                    "Worker resumed before PostgreSQL"
                );
                self.ack.send(()).expect("worker receipt");
                Ok(())
            }
        }
        let temp = tempfile::tempdir()?;
        let bin = PathBuf::from(std::env::var_os("STRAVIA_TEST_PG_BIN").expect("PG bin"));
        let pg = Arc::new(PgSidecarSupervisor::new(temp.path(), &bin));
        pg.start().await?;
        let (ack, mut receipt) = oneshot::channel();
        let guard = pg
            .pause_with_worker(Some(Box::new(ProbeWorker {
                root: temp.path().to_owned(),
                bin,
                ack,
            })))
            .await?;
        assert_eq!(receipt.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        guard.rollback().await?;
        assert_eq!(receipt.try_recv(), Ok(()));
        pg.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn failed_restart_keeps_worker_stopped_and_releases_lock() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let pg = Arc::new(PgSidecarSupervisor::new(temp.path(), temp.path()));
        let (tx, rx) = oneshot::channel();
        let mut pause = pg.pause_with_worker(Some(Box::new(Worker(tx)))).await?;
        pause.recovery.as_mut().expect("armed").restart = true;
        let err = pause.rollback().await.expect_err("missing binaries");
        assert!(err.to_string().contains("cannot restore PostgreSQL"));
        assert!(!rx.await?);
        pg.shutdown().await?;
        Ok(())
    }
}
