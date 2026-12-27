use anyhow::{Context, Result};
use std::sync::Arc;
use stravia_pg_sidecar::{PgEndpointFingerprint, PgLifecycle, PgSidecarSupervisor};
use tokio::runtime::Handle;

#[derive(Debug, PartialEq, Eq)]
pub enum UpdateRollbackOutcome {
    ResumedInPlace,
    RestartRequired,
}

impl UpdateRollbackOutcome {
    pub fn restart_required(&self) -> bool {
        *self == Self::RestartRequired
    }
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
    slot: PgLifecycle,
    worker: Option<Box<dyn PausedWorker>>,
    previous: Option<PgEndpointFingerprint>,
    drained: bool,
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
        if self.drained {
            // 排空一旦开始，HTTP、会话和 Gateway 就不能原地恢复。排空失败或被取消时
            // PG 可能还在运行；即使停机失败也必须交给新进程恢复，绝不再次 launch。
            let stop = self.slot.stop().await;
            let outcome = self.request_restart();
            stop.context("cannot stop PostgreSQL after interrupted Desktop drain")?;
            return Ok(outcome);
        }
        if let Some(previous) = self.previous.take() {
            let fingerprint = self
                .slot
                .restart()
                .await
                .context("cannot restore PostgreSQL after update")?;
            if fingerprint != previous {
                tracing::warn!(
                    endpoint_rotated = true,
                    "PostgreSQL endpoint changed during rollback; restarting Desktop"
                );
                // 单独管理 PG 时没有绑定旧端点的运行时，调用方可直接获取新端点。
                if self.worker.is_none() && self.restart.is_none() {
                    return Ok(UpdateRollbackOutcome::RestartRequired);
                }
                let stop = self.slot.stop().await;
                let outcome = self.request_restart();
                stop.context("cannot stop rotated PostgreSQL after update")?;
                return Ok(outcome);
            }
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

pub(crate) trait PauseForUpdate {
    async fn pause_with_worker(
        &self,
        worker: Option<Box<dyn PausedWorker>>,
        drain: Option<futures::future::BoxFuture<'_, Result<()>>>,
        restart: Option<Restart>,
    ) -> Result<PgUpdatePause>;
}
impl PauseForUpdate for Arc<PgSidecarSupervisor> {
    async fn pause_with_worker(
        &self,
        worker: Option<Box<dyn PausedWorker>>,
        drain: Option<futures::future::BoxFuture<'_, Result<()>>>,
        restart: Option<Restart>,
    ) -> Result<PgUpdatePause> {
        let runtime = Handle::try_current()?;
        let slot = self.try_lifecycle()?;
        // 在第一次不可逆操作前武装守卫；取消 drain 或停机 future 也走同一个回滚入口。
        let drained = slot.fingerprint().is_some() && drain.is_some();
        let mut guard = PgUpdatePause {
            runtime,
            recovery: Some(Recovery {
                slot,
                worker,
                previous: None,
                drained,
                restart,
            }),
        };
        let pause: Result<()> = async {
            if drained && let Some(drain) = drain {
                drain.await.context("cannot drain Desktop before update")?;
            }
            let recovery = guard.recovery.as_mut().context("missing update recovery")?;
            recovery.previous = recovery.slot.fingerprint();
            recovery.slot.stop().await?;
            Ok(())
        }
        .await;
        if let Err(error) = pause {
            guard
                .rollback()
                .await
                .with_context(|| format!("PostgreSQL pause failed ({error:#}); rollback failed"))?;
            return Err(error);
        }
        Ok(guard)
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
                None,
                Some(Box::new(|| panic!("unexpected restart"))),
            )
            .await?;
        assert!(
            matches!(supervisor.pause_with_worker(None,None,None).await, Err(e) if e.to_string().contains("in progress"))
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
                None,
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
                    None,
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

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires STRAVIA_TEST_PG_BIN with PostgreSQL 18"]
    async fn drained_host_restarts_without_relaunching_postgres() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let bin = std::env::var_os("STRAVIA_TEST_PG_BIN").expect("PG bin");
        let pg = Arc::new(PgSidecarSupervisor::new(temp.path(), bin));
        pg.start().await?;
        let (tx, rx) = oneshot::channel();
        let (restart, restarted) = oneshot::channel();
        let pause = pg
            .pause_with_worker(
                Some(Box::new(Worker(tx))),
                Some(Box::pin(async { Ok(()) })),
                Some(Box::new(move || restart.send(()).expect("restart receipt"))),
            )
            .await?;
        let state = temp.path().join("pg-state.json");
        let stopped = std::fs::read(&state)?;
        assert_eq!(
            pause.rollback().await?,
            UpdateRollbackOutcome::RestartRequired
        );
        restarted.await?;
        assert!(!rx.await?);
        assert_eq!(std::fs::read(state)?, stopped);
        assert!(pg.try_socket_or_dsn().is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires STRAVIA_TEST_PG_BIN with PostgreSQL 18"]
    async fn interrupted_host_drain_restarts_once_after_releasing_both_sidecars() -> Result<()> {
        use std::time::Duration;
        let temp = tempfile::tempdir()?;
        let bin =
            std::path::PathBuf::from(std::env::var_os("STRAVIA_TEST_PG_BIN").expect("PG bin"));
        let pg = Arc::new(PgSidecarSupervisor::new(temp.path(), &bin));
        let socket = temp.path().join("pg-run/.s.PGSQL.5432");
        for case in ["error", "cancel", "drop", "stop_failure"] {
            pg.start().await?;
            let (tx, mut rx) = oneshot::channel();
            let (restart, restarted) = oneshot::channel();
            let supervisor = pg.clone();
            let drain = async {
                assert!(socket.exists(), "HTTP drains before PG stops");
                match case {
                    "error" => anyhow::bail!("drain interrupted"),
                    "cancel" => std::future::pending().await,
                    "stop_failure" => {
                        let output = tokio::process::Command::new(bin.join("pg_ctl"))
                            .arg("-D")
                            .arg(temp.path().join("pg-data/18"))
                            .args(["stop", "-m", "fast", "-w"])
                            .output()
                            .await?;
                        anyhow::ensure!(output.status.success(), "test pg_ctl failed");
                        Ok(())
                    }
                    _ => Ok(()),
                }
            };
            let mut pause = Box::pin(pg.pause_with_worker(
                Some(Box::new(Worker(tx))),
                Some(Box::pin(drain)),
                Some(Box::new(move || {
                    assert!(!rx.try_recv().expect("worker committed before restart"));
                    assert!(
                        supervisor
                            .try_lifecycle()
                            .expect("lock released")
                            .fingerprint()
                            .is_none()
                    );
                    restart.send(()).expect("exactly one restart");
                })),
            ));
            match case {
                "cancel" => {
                    assert!(futures::poll!(&mut pause).is_pending());
                    drop(pause);
                }
                "drop" => drop(pause.await?),
                "error" => assert!(
                    matches!(pause.await, Err(e) if format!("{e:#}").contains("drain interrupted"))
                ),
                _ => assert!(
                    matches!(pause.await, Err(e) if e.to_string().contains("already exited"))
                ),
            }
            tokio::time::timeout(Duration::from_secs(20), restarted).await??;
            assert!(!socket.exists());
        }
        Ok(())
    }

    #[tokio::test]
    async fn drained_rollback_never_attempts_to_launch_missing_binaries() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let pg = Arc::new(PgSidecarSupervisor::new(temp.path(), temp.path()));
        let (tx, rx) = oneshot::channel();
        let (restart, restarted) = oneshot::channel();
        let mut pause = pg
            .pause_with_worker(
                Some(Box::new(Worker(tx))),
                None,
                Some(Box::new(move || restart.send(()).expect("restart receipt"))),
            )
            .await?;
        let recovery = pause.recovery.as_mut().expect("armed");
        recovery.drained = true;
        recovery.previous = Some(PgEndpointFingerprint {
            host: "127.0.0.1".into(),
            port: 5432,
            credential_generation: 1,
        });
        assert_eq!(
            pause.rollback().await?,
            UpdateRollbackOutcome::RestartRequired
        );
        restarted.await?;
        assert!(!rx.await?);
        Ok(())
    }

    #[test]
    fn fingerprint_debug_contains_no_dsn_or_credential() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let config = stravia_pg_sidecar::Config::new(temp.path())?;
        #[cfg(windows)]
        let mut config = config;
        #[cfg(windows)]
        let _listener = config.reserve_loopback(temp.path())?;
        let fingerprint = PgEndpointFingerprint::capture(&config.endpoint, 1)?;
        assert_eq!(
            fingerprint,
            PgEndpointFingerprint::capture(&config.endpoint, 1)?
        );
        assert_ne!(
            fingerprint,
            PgEndpointFingerprint::capture(&config.endpoint, 2)?
        );
        let debug = format!("{fingerprint:?}");
        assert!(!debug.contains("postgres://"));
        assert!(!debug.contains("password"));
        #[cfg(windows)]
        assert!(
            !debug.contains(
                url::Url::parse(config.endpoint.expose_dsn())?
                    .password()
                    .expect("Windows password")
            )
        );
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
                None,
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

#[cfg(all(test, unix))]
mod lifecycle_tests {
    use super::*;
    use std::{
        path::{Path, PathBuf},
        process::Command,
        time::Duration,
    };
    fn bin() -> PathBuf {
        std::env::var_os("STRAVIA_TEST_PG_BIN")
            .expect("set STRAVIA_TEST_PG_BIN")
            .into()
    }

    fn query(root: &Path, sql: &str) -> Result<String> {
        let output = Command::new(bin().join("psql"))
            .env_remove("PGUSER")
            .env_remove("PGHOSTADDR")
            .env_remove("PGPASSWORD")
            .env_remove("PGPASSFILE")
            .args(["-XAtw", "-h"])
            .arg(root.join("pg-run"))
            .args(["-p", "5432", "-d", "postgres", "-c", sql])
            .output()?;
        assert!(output.status.success(), "local query failed");
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    #[tokio::test]
    #[ignore = "requires STRAVIA_TEST_PG_BIN with PostgreSQL 18 and psql"]
    async fn update_rollback_restarts_but_commit_keeps_postgres_stopped() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let pg = Arc::new(PgSidecarSupervisor::new(root, bin()));
        pg.start().await?;
        let socket = root.join("pg-run/.s.PGSQL.5432");
        let pause = pg.pause_with_worker(None, None, None).await?;
        assert!(!socket.exists());
        assert!(pg.try_socket_or_dsn().is_none());
        pause.rollback().await?;
        assert_eq!(query(root, "SELECT 1")?, "1");
        drop(pg.pause_with_worker(None, None, None).await?);
        tokio::time::timeout(Duration::from_secs(20), async {
            while pg.try_socket_or_dsn().is_none() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        assert_eq!(query(root, "SELECT 1")?, "1");
        pg.pause_with_worker(None, None, None).await?.commit();
        assert!(!socket.exists());
        assert!(pg.try_socket_or_dsn().is_none());
        pg.shutdown().await?;
        Ok(())
    }
}
