use super::supervisor::{PgSidecarSupervisor, Running};
use anyhow::{Context, Result};
use std::sync::Arc;
use tokio::{runtime::Handle, sync::OwnedMutexGuard};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PgEndpointFingerprint {
    host: String,
    port: u16,
    credential_generation: u64,
}

impl PgEndpointFingerprint {
    pub(super) fn capture(endpoint: &super::PgEndpoint) -> Result<Self> {
        let url = url::Url::parse(endpoint.expose_dsn())?;
        #[cfg(unix)]
        let host = url
            .query_pairs()
            .find(|(key, _)| key == "host")
            .context("missing PostgreSQL socket directory")?
            .1
            .into_owned();
        #[cfg(windows)]
        let host = url
            .host_str()
            .context("missing PostgreSQL loopback host")?
            .to_owned();
        #[cfg(windows)]
        let credential_generation = {
            // 每次 launch 都重新设置 SCRAM 口令；即使系统复用端口也不能复用旧池。
            use std::sync::atomic::{AtomicU64, Ordering};
            static GENERATION: AtomicU64 = AtomicU64::new(1);
            GENERATION.fetch_add(1, Ordering::Relaxed)
        };
        #[cfg(unix)]
        let credential_generation = 0;
        Ok(Self {
            host,
            port: url.port().context("missing PostgreSQL port")?,
            credential_generation,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum UpdateRollbackOutcome {
    ResumedInPlace,
    RestartRequired,
}

type Restart = Box<dyn FnOnce() + Send>;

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
    previous: Option<PgEndpointFingerprint>,
    restart: Option<Restart>,
}

impl Drop for Recovery {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.commit();
        }
    }
}

impl Recovery {
    fn request_restart(mut self) -> UpdateRollbackOutcome {
        let restart = self.restart.take();
        // 先提交 Worker 停机并释放 PG 生命周期锁，避免 Tauri 退出处理等待自身。
        drop(self);
        if let Some(restart) = restart {
            restart();
        }
        UpdateRollbackOutcome::RestartRequired
    }

    async fn resume(mut self) -> Result<UpdateRollbackOutcome> {
        if let Some(previous) = self.previous.take() {
            let pg = self
                .supervisor
                .launch()
                .await
                .context("cannot restore PostgreSQL after update")?;
            // 单独管理 PG 时没有绑定旧端点的运行时，调用方可直接获取新端点。
            if pg.fingerprint != previous && (self.worker.is_some() || self.restart.is_some()) {
                tracing::warn!(
                    endpoint_rotated = true,
                    "PostgreSQL endpoint changed during rollback; restarting Desktop"
                );
                self.supervisor
                    .shutdown_running(pg)
                    .await
                    .context("cannot stop rotated PostgreSQL after update")?;
                return Ok(self.request_restart());
            }
            *self.slot = Some(pg);
        }
        if let Some(worker) = self.worker.take() {
            worker.resume().await?;
        }
        Ok(UpdateRollbackOutcome::ResumedInPlace)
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
        self.pause_with_worker(None, async { Ok(()) }, None).await
    }

    pub(crate) async fn pause_with_worker(
        self: &Arc<Self>,
        worker: Option<Box<dyn PausedWorker>>,
        drain: impl Future<Output = Result<()>> + Send,
        restart: Option<Restart>,
    ) -> Result<PgUpdatePause> {
        let runtime = Handle::try_current()?;
        let slot = self
            .running
            .clone()
            .try_lock_owned()
            .context("PostgreSQL lifecycle operation in progress")?;
        let mut recovery = Recovery {
            supervisor: self.clone(),
            slot,
            worker,
            previous: None,
            restart,
        };
        if recovery.slot.is_some()
            && let Err(error) = drain.await
        {
            recovery.request_restart();
            return Err(error.context("cannot drain Desktop before update"));
        }
        if let Some(pg) = recovery.slot.take() {
            recovery.previous = Some(pg.fingerprint.clone());
            if let Err(stop) = self.shutdown_running(pg).await {
                // 未完成停机时不返回已武装守卫，先同步完成恢复或报告双重失败。
                recovery.resume().await.with_context(|| {
                    format!("PostgreSQL pause failed ({stop}); rollback failed")
                })?;
                return Err(stop);
            }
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

    pub async fn rollback(mut self) -> Result<UpdateRollbackOutcome> {
        let recovery = self.recovery.take().context("missing update recovery")?;
        // 即使等待结果的命令被取消，恢复任务也必须完成停机或重启交接。
        self.runtime.spawn(recovery.resume()).await?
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
            .pause_with_worker(
                Some(Box::new(Worker(tx))),
                async { Ok(()) },
                Some(Box::new(|| panic!("unexpected restart"))),
            )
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
            .pause_with_worker(
                Some(Box::new(ProbeWorker {
                    root: temp.path().to_owned(),
                    bin,
                    ack,
                })),
                async { Ok(()) },
                Some(Box::new(|| panic!("unexpected restart"))),
            )
            .await?;
        assert_eq!(receipt.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        assert_eq!(
            guard.rollback().await?,
            UpdateRollbackOutcome::ResumedInPlace
        );
        assert_eq!(receipt.try_recv(), Ok(()));
        pg.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires STRAVIA_TEST_PG_BIN with PostgreSQL 18"]
    async fn rotation_stops_both_sidecars_and_restarts_once_unless_committed() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let temp = tempfile::tempdir()?;
        let bin = std::env::var_os("STRAVIA_TEST_PG_BIN").expect("PG bin");
        let pg = Arc::new(PgSidecarSupervisor::new(temp.path(), bin));
        let socket = temp.path().join("pg-run/.s.PGSQL.5432");
        for change in ["commit", "port", "credential"] {
            pg.start().await?;
            let (tx, rx) = oneshot::channel();
            let count = Arc::new(AtomicUsize::new(0));
            let calls = count.clone();
            let mut pause = pg
                .pause_with_worker(
                    Some(Box::new(Worker(tx))),
                    async {
                        assert!(socket.exists(), "HTTP drains before PG stops");
                        Ok(())
                    },
                    Some(Box::new(move || {
                        calls.fetch_add(1, Ordering::SeqCst);
                    })),
                )
                .await?;
            assert!(!socket.exists());
            if change == "commit" {
                pause.commit();
                assert_eq!(count.load(Ordering::SeqCst), 0);
            } else {
                let previous = pause
                    .recovery
                    .as_mut()
                    .expect("armed")
                    .previous
                    .as_mut()
                    .expect("running");
                if change == "port" {
                    previous.port += 1;
                } else {
                    previous.credential_generation += 1;
                }
                assert_eq!(
                    pause.rollback().await?,
                    UpdateRollbackOutcome::RestartRequired
                );
                assert_eq!(count.load(Ordering::SeqCst), 1);
            }
            assert!(!rx.await?);
            assert!(!socket.exists());
            assert!(pg.try_socket_or_dsn().is_none());
        }
        Ok(())
    }

    #[test]
    fn fingerprint_debug_contains_no_dsn_or_credential() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let config = super::super::config::Config::new(temp.path())?;
        #[cfg(windows)]
        let mut config = config;
        #[cfg(windows)]
        let _listener = config.reserve_loopback(temp.path())?;
        let fingerprint = PgEndpointFingerprint::capture(&config.endpoint)?;
        let debug = format!("{fingerprint:?}");
        assert!(!debug.contains("postgres://"));
        assert!(!debug.contains("password"));
        #[cfg(windows)]
        assert!(!debug.contains(config.endpoint.password()?));
        Ok(())
    }

    #[tokio::test]
    async fn failed_restart_keeps_worker_stopped_and_releases_lock() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let pg = Arc::new(PgSidecarSupervisor::new(temp.path(), temp.path()));
        let (tx, rx) = oneshot::channel();
        let mut pause = pg
            .pause_with_worker(
                Some(Box::new(Worker(tx))),
                async { Ok(()) },
                Some(Box::new(|| panic!("unexpected restart"))),
            )
            .await?;
        pause.recovery.as_mut().expect("armed").previous = Some(PgEndpointFingerprint {
            host: "127.0.0.1".into(),
            port: 5432,
            credential_generation: 1,
        });
        let err = pause.rollback().await.expect_err("missing binaries");
        assert!(err.to_string().contains("cannot restore PostgreSQL"));
        assert!(!rx.await?);
        pg.shutdown().await?;
        Ok(())
    }
}
