use super::{
    config::{Config, PgEndpoint},
    process::{self, Diagnostic, Postmaster},
    state::{Layout, State, atomic_write},
};
use anyhow::{Context, Result, bail, ensure};
use futures::FutureExt;
use sqlx_pg::{Connection, PgConnection};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
#[cfg(windows)]
use stravia_host::ManagedProcessTree;
use stravia_v1_to_v2::orchestrator::UpgradeOutcome;
use tokio::{
    process::Command,
    sync::Mutex,
    time::{sleep, timeout},
};
use uuid::Uuid;

const STOP_TIMEOUT: Duration = Duration::from_secs(8);
// 暂存集群首次停机要同步新建表和分区的大量文件，不能复用 UI 退出预算。
const MIGRATION_FAST_STOP_TIMEOUT: Duration = Duration::from_secs(120);

pub struct PgSidecarSupervisor {
    pub(super) root: PathBuf,
    bin: PathBuf,
    profile: super::RuntimeProfile,
    running: Arc<Mutex<Option<Running>>>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ShutdownOutcome {
    Clean,
    Immediate,
    AlreadyStopped,
}

struct Running {
    process: Postmaster,
    layout: Layout,
    state: State,
    fingerprint: super::config::PgEndpointFingerprint,
    endpoint: PgEndpoint,
}

impl Running {
    fn commit_migration(&mut self) -> Result<()> {
        // 停机还会持久化当前状态；写盘失败时必须保留 publishing。
        let mut next = self.state.clone();
        next.complete()?;
        self.layout.save(&next)?;
        self.state = next;
        Ok(())
    }
}

#[cfg(all(test, windows))]
#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN with PostgreSQL 18"]
async fn windows_desktop_starts_and_stops_with_canonical_paths() -> Result<()> {
    let run = tempfile::Builder::new()
        .prefix("stravia-desktop-e2e-")
        .tempdir()?;
    let root = run.path().canonicalize()?.join("data");
    let bin = PathBuf::from(std::env::var_os("STRAVIA_TEST_PG_BIN").context("missing PG bin")?);
    // Tauri 的 resource_dir 来自 canonicalize 后的桌面程序路径。
    let pg = PgSidecarSupervisor::new(root, bin.canonicalize()?);
    pg.start().await?;
    assert_eq!(pg.shutdown().await?, ShutdownOutcome::Clean);
    Ok(())
}

#[cfg(test)]
#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN"]
async fn failed_completion_save_keeps_publishing_after_clean_shutdown() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let pg = PgSidecarSupervisor::new(
        root,
        std::env::var_os("STRAVIA_TEST_PG_BIN").context("missing test runtime")?,
    );
    let id = Uuid::new_v4();
    pg.start_migration(id).await?;
    assert_eq!(pg.shutdown().await?, ShutdownOutcome::Clean);
    Layout::prepare(root)?.publish_migration(
        id,
        &UpgradeOutcome {
            backup_file: "stravia.db.v1.bak",
            backup_sha256: "ab".repeat(32),
            verified_at: chrono::Utc::now(),
            report: stravia_v1_to_v2::MigrationReport {
                ok: true,
                tables: Default::default(),
                details: Default::default(),
            },
        },
        pg.profile,
    )?;
    pg.start().await?;
    // 用目录占住 rename 目标，仅阻断完成标记这次写入，停机前恢复正常写盘。
    let state = root.join("pg-state.json");
    let saved = root.join("saved-state");
    fs::rename(&state, &saved)?;
    fs::create_dir(&state)?;
    let error = pg
        .running
        .lock()
        .await
        .as_mut()
        .context("missing running database")?
        .commit_migration()
        .expect_err("rename should fail");
    assert!(error.downcast_ref::<std::io::Error>().is_some());
    fs::remove_dir(&state)?;
    fs::rename(&saved, &state)?;
    assert_eq!(pg.shutdown().await?, ShutdownOutcome::Clean);
    let json: serde_json::Value = serde_json::from_slice(&fs::read(state)?)?;
    assert_eq!(json["migration_from_sqlite"]["status"], "publishing");
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN"]
async fn stopped_publication_preserves_io_failure_and_recovers_on_restart() -> Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let bin = std::env::var_os("STRAVIA_TEST_PG_BIN").context("missing test runtime")?;
    let pg = PgSidecarSupervisor::new(root, &bin);
    let endpoint = pg.start_migration(Uuid::new_v4()).await?;
    let mut db = PgConnection::connect(endpoint.expose_dsn()).await?;
    let limits: (i32,i32,i64,i64,i32) = sqlx_pg::query_as("SELECT current_setting('max_connections')::int,
        current_setting('max_locks_per_transaction')::int,pg_size_bytes(current_setting('max_wal_size')),
        pg_size_bytes(current_setting('min_wal_size')),extract(epoch FROM current_setting('checkpoint_timeout')::interval)::int").fetch_one(&mut db).await?;
    assert_eq!(limits, (16, 1024, 4 << 30, 512 << 20, 1800));
    assert!(sqlx_pg::query_scalar::<_,bool>("SELECT current_setting('fsync')='on' AND current_setting('full_page_writes')='off' AND current_setting('wal_level')='minimal' AND pg_size_bytes(current_setting('temp_buffers'))=268435456").fetch_one(&mut db).await?);
    db.close().await?;
    assert_eq!(pg.discard_migration().await?, ShutdownOutcome::Immediate);
    stravia_v1_to_v2::orchestrator::cleanup_stale_staging(root)?;
    let id = Uuid::new_v4();
    pg.start_migration(id).await?;
    assert_eq!(pg.shutdown().await?, ShutdownOutcome::Clean);
    let outcome = UpgradeOutcome {
        backup_file: "stravia.db.v1.bak",
        backup_sha256: "ab".repeat(32),
        verified_at: chrono::Utc::now(),
        report: stravia_v1_to_v2::MigrationReport {
            ok: true,
            tables: Default::default(),
            details: Default::default(),
        },
    };
    let cancelled = AtomicBool::new(true);
    let error = pg
        .publish_stopped(id, &outcome, &cancelled)
        .await
        .expect_err("cancelled before publication");
    assert!(matches!(
        error.downcast_ref::<stravia_v1_to_v2::MigrationError>(),
        Some(stravia_v1_to_v2::MigrationError::Cancelled)
    ));
    assert!(!root.join("pg-data/18").exists());
    cancelled.store(false, Ordering::Release);
    let path = root.join("pg-state.json");
    let saved = root.join("saved-state");
    let error = pg
        .publish_stopped_with(id, &outcome, &cancelled, |layout, state| {
            // 发布目录已切换；让完成标记的原子 rename 失败，同时触发晚到的取消。
            fs::rename(&path, &saved)?;
            fs::create_dir(&path)?;
            cancelled.store(true, Ordering::Release);
            layout.stopped(state)
        })
        .await
        .expect_err("completion rename should fail");
    assert!(error.is::<std::io::Error>());
    fs::remove_dir(&path)?;
    fs::rename(&saved, &path)?;
    let json: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
    assert_eq!(json["migration_from_sqlite"]["status"], "publishing");
    drop(pg);
    let restarted = PgSidecarSupervisor::new(root, bin).with_profile(super::RuntimeProfile::Server);
    assert!(restarted.prepare_migration().await?);
    stravia_v1_to_v2::orchestrator::cleanup_stale_staging(root)?;
    let next = Uuid::new_v4();
    restarted.start_migration(next).await?;
    assert_eq!(restarted.shutdown().await?, ShutdownOutcome::Clean);
    restarted
        .publish_stopped(next, &outcome, &AtomicBool::new(false))
        .await?;
    assert!(restarted.completed_at()?.is_some());
    let published = fs::read_to_string(root.join("pg-data/18/postgresql.auto.conf"))?;
    assert_eq!(published, super::RuntimeProfile::Server.tuning());
    for forbidden in [
        "synchronous_commit = off",
        "wal_level = minimal",
        "autovacuum = off",
        "full_page_writes = off",
        "checkpoint_timeout = 30min",
        "temp_buffers = 256MB",
    ] {
        assert!(!published.contains(forbidden));
    }
    Ok(())
}

/// 排他生命周期操作。宿主可以在停机和恢复之间排空请求，但不能取走进程句柄。
pub struct PgLifecycle {
    supervisor: Arc<PgSidecarSupervisor>,
    slot: tokio::sync::OwnedMutexGuard<Option<Running>>,
}

impl PgLifecycle {
    pub fn fingerprint(&self) -> Option<super::PgEndpointFingerprint> {
        self.slot.as_ref().map(|pg| pg.fingerprint.clone())
    }
    pub async fn stop(&mut self) -> Result<ShutdownOutcome> {
        match self.slot.take() {
            Some(pg) => self.supervisor.shutdown_running(pg, false).await,
            None => Ok(ShutdownOutcome::AlreadyStopped),
        }
    }
    pub async fn restart(&mut self) -> Result<super::PgEndpointFingerprint> {
        ensure!(self.slot.is_none(), "PostgreSQL is already running");
        Ok(self
            .slot
            .insert(self.supervisor.launch().await?)
            .fingerprint
            .clone())
    }
}

impl PgSidecarSupervisor {
    pub fn try_lifecycle(self: &Arc<Self>) -> Result<PgLifecycle> {
        Ok(PgLifecycle {
            supervisor: self.clone(),
            slot: self
                .running
                .clone()
                .try_lock_owned()
                .context("PostgreSQL lifecycle operation in progress")?,
        })
    }
    pub fn new(root: impl Into<PathBuf>, bin: impl Into<PathBuf>) -> Self {
        let bin = bin.into();
        // Tauri 在 Windows 返回 \\?\C:\…；initdb 的 find_other_exec 会把它转成
        // //?/C:/… 再通过管道执行 postgres -V，导致误报缺失。仅在普通路径能
        // 还原为同一规范目录时使用它，不改变数据目录或运行时文件校验。
        #[cfg(windows)]
        let bin = bin
            .to_str()
            .and_then(|s| s.strip_prefix(r"\\?\"))
            .map(Path::new)
            .filter(|path| path.is_absolute() && path.canonicalize().is_ok_and(|p| p == bin))
            .map(Path::to_owned)
            .unwrap_or(bin);
        Self {
            root: root.into(),
            profile: super::RuntimeProfile::Desktop,
            bin,
            running: Arc::default(),
        }
    }

    pub fn with_profile(mut self, profile: super::RuntimeProfile) -> Self {
        self.profile = profile;
        self
    }

    /// 非阻塞快照。未运行或生命周期变更（暂停、启动、恢复、关机）期间返回 None。
    pub fn try_socket_or_dsn(&self) -> Option<PgEndpoint> {
        self.running
            .try_lock()
            .ok()?
            .as_ref()
            .map(|pg| pg.endpoint.clone())
    }

    fn command(&self, name: &str) -> Command {
        Self::configure(Command::new(
            self.bin
                .join(format!("{name}{}", std::env::consts::EXE_SUFFIX)),
        ))
    }

    fn configure(mut cmd: Command) -> Command {
        cmd.kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().to_ascii_uppercase().starts_with("PG") {
                cmd.env_remove(key);
            }
        }
        #[cfg(windows)]
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        cmd
    }

    pub async fn binary_version(&self) -> Result<String> {
        let mut version = String::new();
        for name in ["postgres", "initdb", "pg_ctl"] {
            let out = self
                .command(name)
                .arg("--version")
                .stdout(Stdio::piped())
                .output()
                .await
                .with_context(|| format!("cannot run {name}"))?;
            let text = std::str::from_utf8(&out.stdout)?;
            let found = text
                .split_whitespace()
                .nth(2)
                .context("missing PostgreSQL version")?;
            ensure!(
                out.status.success()
                    && found.starts_with("18.")
                    && (version.is_empty() || version == found),
                "expected matching PostgreSQL 18 binaries"
            );
            version = found.to_owned();
        }
        Ok(version)
    }

    pub async fn start(&self) -> Result<()> {
        let mut slot = self.running.lock().await;
        if let Some(pg) = slot.as_mut() {
            // SIGCHLD 可能尚未被 Tokio 分发；一次 Pending 不能证明数据库仍然在线。
            let status = tokio::select! {
                biased;
                status = pg.process.tree.wait() => status?,
                ready = pg.endpoint.probe() => {
                    if ready { return Ok(()); }
                    timeout(Duration::from_secs(1), pg.process.tree.wait()).await
                        .context("running PostgreSQL failed readiness query")??
                }
            };
            tracing::warn!(%status, "PostgreSQL exited; recovering cluster");
            *slot = None;
        }
        *slot = Some(self.launch().await?);
        Ok(())
    }

    pub fn completed_at(&self) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
        let completed = Layout::read_state(&self.root)?.completed_at()?;
        ensure!(
            completed.is_none() || self.root.join("pg-data/18/PG_VERSION").is_file(),
            "missing upgraded cluster"
        );
        Ok(completed)
    }

    /// 外层始终持有实例锁。共享编排器会清理所有暂存目录，先核验并停止残留进程。
    pub(super) async fn prepare_migration(&self) -> Result<bool> {
        if !self.root.join("pg-data").try_exists()? {
            return Ok(true);
        }
        let layout = Layout::prepare(&self.root)?;
        for entry in fs::read_dir(self.root.join("pg-data"))? {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && let Some(id) = entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.strip_prefix(".18.migrating."))
                    .and_then(|s| Uuid::parse_str(s).ok())
                && entry.path().file_name() == layout.migration_path(id).file_name()
            {
                self.clear_residual(&layout.migration_path(id)).await?;
            }
        }
        if layout.data.try_exists()? {
            if !layout.interrupted_publish()? {
                return Ok(false);
            }
            self.clear_residual(&layout.data).await?;
            fs::rename(&layout.data, layout.migration_path(Uuid::new_v4()))?;
        }
        Ok(true)
    }

    pub(super) async fn start_migration(&self, id: Uuid) -> Result<PgEndpoint> {
        let mut slot = self.running.lock().await;
        ensure!(slot.is_none(), "sidecar already running");
        let layout = Layout::prepare(&self.root)?.for_migration(id);
        ensure!(
            !layout.data.try_exists()?,
            "migration target already exists"
        );
        let running = self.launch_in(layout, self.binary_version().await?).await?;
        let endpoint = running.endpoint.clone();
        *slot = Some(running);
        Ok(endpoint)
    }

    /// v1 服务端不能启动已发布的 v2 库。停妥的集群仅原子切换目录和状态。
    pub(super) async fn publish_stopped(
        &self,
        id: Uuid,
        outcome: &UpgradeOutcome,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<()> {
        self.publish_stopped_with(id, outcome, cancelled, Layout::stopped)
            .await
    }

    async fn publish_stopped_with(
        &self,
        id: Uuid,
        outcome: &UpgradeOutcome,
        cancelled: &std::sync::atomic::AtomicBool,
        persist: impl FnOnce(&Layout, &mut State) -> Result<()>,
    ) -> Result<()> {
        let slot = self.running.lock().await;
        ensure!(slot.is_none(), "migration cluster still running");
        let version = self.binary_version().await?;
        let layout = Layout::prepare(&self.root)?;
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return Err(stravia_v1_to_v2::MigrationError::Cancelled.into());
        }
        layout.publish_migration(id, outcome, self.profile)?;
        let mut state = layout.load(version)?;
        state.complete()?;
        persist(&layout, &mut state)
    }

    pub(super) async fn publish_migration(&self, id: Uuid, outcome: &UpgradeOutcome) -> Result<()> {
        let mut slot = self.running.lock().await;
        ensure!(slot.is_none(), "migration cluster still running");
        let layout = Layout::prepare(&self.root)?;
        layout.publish_migration(id, outcome, self.profile)?;
        let pg = slot.insert(self.launch_in(layout, self.binary_version().await?).await?);
        pg.commit_migration()
    }

    async fn launch(&self) -> Result<Running> {
        let version = self.binary_version().await?;
        self.launch_in(Layout::prepare(&self.root)?, version).await
    }

    async fn launch_in(&self, layout: Layout, version: String) -> Result<Running> {
        let mut state = layout.load(version)?;
        let mut config = Config::for_profile(&layout.run, self.profile)?;
        // 代次与本次配置生成的临时口令绑定；换端口重试或重复读取指纹不生成新代次。
        #[cfg(windows)]
        let credential_generation = {
            use std::sync::atomic::{AtomicU64, Ordering};
            static GENERATION: AtomicU64 = AtomicU64::new(1);
            GENERATION.fetch_add(1, Ordering::Relaxed)
        };
        #[cfg(unix)]
        let credential_generation = 0;
        let data = &layout.data;
        if !data.join("PG_VERSION").try_exists()? {
            ensure!(
                state.last_pid == 0
                    && (!data.try_exists()? || fs::read_dir(data)?.next().is_none()),
                "missing or incomplete PostgreSQL cluster"
            );
            if data.try_exists()? {
                fs::remove_dir(data)?;
            }
            let staging = layout.staging()?;
            let mut init = self.command("initdb");
            init.args([
                "--encoding=UTF8",
                "--locale-provider=builtin",
                "--builtin-locale=C.UTF-8",
                "-D",
            ])
            .arg(staging.path());
            #[cfg(unix)]
            init.args(["--auth-local=peer", "--auth-host=reject"]);
            #[cfg(windows)]
            init.args(["--username=postgres", "--auth=reject"]);
            ensure!(
                process::status(&mut init, "initdb").await?.success(),
                "PostgreSQL initdb failed"
            );
            layout.publish(staging)?;
        }
        ensure!(
            fs::read_to_string(data.join("PG_VERSION"))?.trim() == "18",
            "expected PostgreSQL 18 cluster"
        );
        self.clear_residual(data).await?;
        atomic_write(&data.join("postgresql.conf"), config.base.as_bytes())?;
        config
            .apply_runtime_tuning(self.profile, self.command("postgres"), data)
            .await?;
        let tuning = if layout.migrating {
            super::config::migration_tuning(&config.tuning)
        } else {
            config.tuning.clone()
        };
        atomic_write(&data.join("postgresql.auto.conf"), tuning.as_bytes())?;
        #[cfg(unix)]
        atomic_write(&data.join("pg_hba.conf"), b"local all all peer\n")?;
        #[cfg(windows)]
        {
            atomic_write(
                &data.join("pg_hba.conf"),
                b"host all postgres 127.0.0.1/32 scram-sha-256\n",
            )?;
            self.rotate_password(data, config.endpoint.password()?)
                .await?;
        }
        #[cfg(windows)]
        let mut config = config;
        let attempts = if cfg!(windows) { 3 } else { 1 };
        for attempt in 1..=attempts {
            #[cfg(target_os = "macos")]
            let mut cmd = Self::configure(process::watched_command(&self.bin.join("postgres")));
            #[cfg(not(target_os = "macos"))]
            let mut cmd = self.command("postgres");
            cmd.arg("-D").arg(data);
            // 直至配置落盘才释放端口。仅对已退出且 stderr 确认的绑定冲突换端口。
            #[cfg(windows)]
            drop(config.reserve_loopback(data)?);
            let fingerprint = super::config::PgEndpointFingerprint::capture(
                &config.endpoint,
                credential_generation,
            )?;
            let mut process = Postmaster::spawn(cmd).await?;
            match process.ready(data, &config.endpoint).await {
                Ok(None) => {
                    let pid = postmaster_pid(data)?;
                    ensure!(
                        process.tree.id() == Some(pid),
                        "unexpected PostgreSQL child PID"
                    );
                    layout.started(&mut state, pid)?;
                    return Ok(Running {
                        process,
                        layout,
                        state,
                        fingerprint,
                        endpoint: config.endpoint,
                    });
                }
                Ok(Some(Diagnostic::PortConflict)) if attempt < attempts => {
                    tracing::warn!(attempt, "PostgreSQL loopback port in use")
                }
                Ok(Some(reason)) => bail!("PostgreSQL exited during startup: {reason:?}"),
                Err(error) => {
                    process.tree.force_kill_tree().await?;
                    return Err(error);
                }
            }
        }
        bail!("PostgreSQL port allocation exhausted")
    }

    #[cfg(windows)]
    async fn rotate_password(&self, data: &Path, password: &str) -> Result<()> {
        // 单用户后端不监听网络，口令只经匿名管道传入，不经参数、配置或临时文件。
        let mut cmd = self.command("postgres");
        cmd.arg("--single").arg("-D").arg(data).args([
            "-c",
            "log_statement=none",
            "-c",
            "log_min_error_statement=panic",
            "postgres",
        ]);
        cmd.stderr(Stdio::piped());
        let mut tree = ManagedProcessTree::spawn(&mut cmd)?;
        let stderr = tree.take_stderr().context("missing PostgreSQL stderr")?;
        let rotation = async {
            let run = async {
                let written = tree
                    .write_stdin_line(&format!("ALTER ROLE postgres PASSWORD '{password}';"))
                    .await;
                tree.close_stdin();
                Ok::<_, anyhow::Error>((tree.wait().await?, written))
            };
            let ((exit, written), reason) = tokio::try_join!(run, process::diagnostic(stderr))?;
            process::report_exit("postgres --single", exit, reason);
            written?;
            ensure!(exit.success(), "PostgreSQL credential rotation failed");
            Ok(())
        };
        match timeout(Duration::from_secs(10), rotation).await {
            Ok(result) => result,
            Err(_) => {
                tree.force_kill_tree().await?;
                bail!("PostgreSQL credential rotation timed out");
            }
        }
    }

    async fn clear_residual(&self, data: &Path) -> Result<()> {
        if !data.join("postmaster.pid").try_exists()? {
            return Ok(());
        }
        let status = process::status(
            self.command("pg_ctl").arg("status").arg("-D").arg(data),
            "pg_ctl status",
        )
        .await?;
        // 不手删锁文件；由 PostgreSQL 自己复核 PID、共享内存和 socket 锁并执行 WAL 恢复。
        if status.code() == Some(3) {
            return Ok(());
        }
        ensure!(status.success(), "cannot determine PostgreSQL status");
        let pid = postmaster_pid(data)?;
        // pg_ctl status 仅证明 PID 存活，不能单独证明其身份。
        #[cfg(unix)]
        super::identity::verify(pid, &self.bin, data)?;
        #[cfg(windows)]
        {
            // Job Object 随宿主退出关闭。若 PID 仍活跃，拒绝向不属于本 Job 的进程发信号。
            bail!("active PostgreSQL PID {pid} outside the desktop job");
        }
        #[cfg(unix)]
        {
            ensure!(
                self.stop(data, pid, "fast", STOP_TIMEOUT).await?,
                "residual PostgreSQL did not stop"
            );
            Ok(())
        }
    }

    async fn stop(&self, data: &Path, pid: u32, mode: &str, budget: Duration) -> Result<bool> {
        ensure!(
            postmaster_pid(data)? == pid,
            "PostgreSQL PID changed; refusing to signal"
        );
        let status = process::status(
            self.command("pg_ctl")
                .arg("stop")
                .arg("-D")
                .arg(data)
                .args(["-m", mode, "-t"])
                .arg(budget.as_secs().to_string()),
            "pg_ctl stop",
        )
        .await?;
        Ok(status.success())
    }

    pub async fn shutdown(&self) -> Result<ShutdownOutcome> {
        self.stop_cluster(false).await
    }

    pub(super) async fn discard_migration(&self) -> Result<ShutdownOutcome> {
        self.stop_cluster(true).await
    }

    async fn stop_cluster(&self, discard: bool) -> Result<ShutdownOutcome> {
        let mut slot = self.running.lock().await;
        if discard && slot.as_ref().is_some_and(|pg| !pg.layout.migrating) {
            bail!("Refusing to discard a published cluster");
        }
        match slot.take() {
            Some(pg) => self.shutdown_running(pg, discard).await,
            None => Ok(ShutdownOutcome::AlreadyStopped),
        }
    }

    async fn shutdown_running(&self, mut pg: Running, discard: bool) -> Result<ShutdownOutcome> {
        let tree = &mut pg.process.tree;
        if let Some(status) = tree.wait().now_or_never() {
            bail!("PostgreSQL already exited: {}", status?);
        }
        let fast = if pg.layout.migrating {
            MIGRATION_FAST_STOP_TIMEOUT
        } else {
            STOP_TIMEOUT
        };
        let modes = [("fast", fast), ("immediate", STOP_TIMEOUT)];
        for (mode, budget) in modes.into_iter().skip(usize::from(discard)) {
            let stop = self.stop(&pg.layout.data, pg.state.last_pid, mode, budget);
            match timeout(budget + Duration::from_secs(1), stop).await {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => tracing::warn!(mode, "pg_ctl stop failed"),
                Ok(Err(error)) => tracing::warn!(mode,%error,"cannot run pg_ctl stop"),
                Err(_) => tracing::warn!(mode, "pg_ctl timed out"),
            }
            if let Ok(status) = timeout(Duration::from_secs(1), tree.wait()).await {
                let exit = status?;
                if mode == "immediate" {
                    if !discard {
                        tracing::warn!(%exit,"PostgreSQL stopped immediately; WAL recovery required");
                    }
                    return Ok(ShutdownOutcome::Immediate);
                }
                ensure!(exit.success(), "PostgreSQL did not shut down cleanly");
                pg.layout.stopped(&mut pg.state)?;
                return Ok(ShutdownOutcome::Clean);
            }
        }
        tree.force_kill_tree().await?;
        bail!("PostgreSQL required forced termination")
    }
}

fn postmaster_pid(data: &Path) -> Result<u32> {
    let file = fs::read_to_string(data.join("postmaster.pid"))?;
    let mut lines = file.lines();
    let pid = lines
        .next()
        .context("missing postmaster PID")?
        .parse::<u32>()?;
    let dir = lines.next().context("missing postmaster directory")?;
    ensure!(
        pid > 1
            && pid <= i32::MAX as u32
            && Path::new(dir).canonicalize()? == data.canonicalize()?,
        "invalid postmaster PID or directory"
    );
    Ok(pid)
}

impl PgEndpoint {
    async fn probe(&self) -> bool {
        timeout(Duration::from_secs(1), async {
            let mut db = PgConnection::connect(self.expose_dsn()).await?;
            db.ping().await?;
            db.close().await
        })
        .await
        .is_ok_and(|result| result.is_ok())
    }
}

impl Postmaster {
    async fn ready(&mut self, data: &Path, endpoint: &PgEndpoint) -> Result<Option<Diagnostic>> {
        let child = self.tree.id().context("missing PostgreSQL PID")?;
        let probe = async {
            loop {
                // 不向抢占端口的本地服务发送认证信息；等待本次子进程明确完成监听。
                if fs::read_to_string(data.join("postmaster.pid")).is_ok_and(|text| {
                    text.lines().next().and_then(|pid| pid.parse::<u32>().ok()) == Some(child)
                        && text
                            .lines()
                            .nth(7)
                            .is_some_and(|state| state.trim() == "ready")
                }) && endpoint.probe().await
                {
                    break;
                }
                sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::select! {
            biased;
            status=self.tree.wait()=>{
                let exit=status?;
                let reason=self.exit_reason().await?;
                process::report_exit("postgres", exit, reason);
                return Ok(Some(reason));
            },
            result=timeout(Duration::from_secs(15),probe)=>result.context("PostgreSQL readiness query timed out")?,
        }
        Ok(None)
    }
}
