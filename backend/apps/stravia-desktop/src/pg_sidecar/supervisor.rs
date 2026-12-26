use super::{
    config::{Config, PgEndpoint},
    state::{Layout, State, atomic_write},
};
use crate::worker_sidecar::process_tree::ManagedProcessTree;
use anyhow::{Context, Result, bail, ensure};
use futures::FutureExt;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use stravia_core::storage::{postgres::PostgresAdapter, sql::config::SqlBackendConfig};
use tokio::{
    process::Command,
    sync::Mutex,
    time::{sleep, timeout},
};

pub struct PgSidecarSupervisor {
    root: PathBuf,
    bin: PathBuf,
    pub(super) running: Arc<Mutex<Option<Running>>>,
}

pub(super) struct Running {
    tree: ManagedProcessTree,
    layout: Layout,
    state: State,
    endpoint: PgEndpoint,
}

impl PgSidecarSupervisor {
    pub fn new(root: impl Into<PathBuf>, bin: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            bin: bin.into(),
            running: Arc::default(),
        }
    }

    pub async fn socket_or_dsn(&self) -> Option<PgEndpoint> {
        self.running
            .try_lock()
            .ok()?
            .as_ref()
            .map(|pg| pg.endpoint.clone())
    }

    fn command(&self, name: &str) -> Command {
        let mut cmd = Command::new(
            self.bin
                .join(format!("{name}{}", std::env::consts::EXE_SUFFIX)),
        );
        cmd.kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("PG") {
                cmd.env_remove(key);
            }
        }
        #[cfg(windows)]
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        cmd
    }

    async fn binary_version(&self) -> Result<String> {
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
                status = pg.tree.wait() => status?,
                ready = pg.endpoint.probe() => {
                    if ready { return Ok(()); }
                    timeout(Duration::from_secs(1), pg.tree.wait()).await
                        .context("running PostgreSQL failed readiness query")??
                }
            };
            tracing::warn!(%status, "PostgreSQL exited; recovering cluster");
            *slot = None;
        }
        *slot = Some(self.launch().await?);
        Ok(())
    }

    pub(super) async fn launch(&self) -> Result<Running> {
        let version = self.binary_version().await?;
        let layout = Layout::prepare(&self.root)?;
        let state = layout.load(version)?;
        let config = Config::new(&layout.run)?;
        let data = &layout.data;
        self.clear_residual(data).await?;
        if !data.join("PG_VERSION").try_exists()? {
            ensure!(
                state.last_pid == 0 && fs::read_dir(data)?.next().is_none(),
                "missing or incomplete PostgreSQL cluster"
            );
            let mut init = self.command("initdb");
            init.args([
                "--encoding=UTF8",
                "--locale-provider=builtin",
                "--builtin-locale=C.UTF-8",
                "-D",
            ])
            .arg(data);
            #[cfg(unix)]
            init.args(["--auth-local=peer", "--auth-host=reject"]);
            #[cfg(windows)]
            init.args(["--username=postgres", "--auth=reject"]);
            ensure!(init.status().await?.success(), "PostgreSQL initdb failed");
        }
        ensure!(
            fs::read_to_string(data.join("PG_VERSION"))?.trim() == "18",
            "expected PostgreSQL 18 cluster"
        );
        atomic_write(&data.join("postgresql.conf"), config.base.as_bytes())?;
        atomic_write(&data.join("postgresql.auto.conf"), config.tuning.as_bytes())?;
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
        let tree = ManagedProcessTree::spawn(self.command("postgres").arg("-D").arg(data))?;
        let mut pg = Running {
            tree,
            layout,
            state,
            endpoint: config.endpoint,
        };
        if let Err(error) = pg.ready().await {
            pg.tree.force_kill_tree().await?;
            return Err(error);
        }
        Ok(pg)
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
        let mut tree = ManagedProcessTree::spawn(&mut cmd)?;
        tree.write_stdin_line(&format!("ALTER ROLE postgres PASSWORD '{password}';"))
            .await?;
        tree.close_stdin();
        ensure!(
            tree.wait().await?.success(),
            "PostgreSQL credential rotation failed"
        );
        Ok(())
    }

    async fn clear_residual(&self, data: &Path) -> Result<()> {
        if !data.join("postmaster.pid").try_exists()? {
            return Ok(());
        }
        let status = self
            .command("pg_ctl")
            .arg("status")
            .arg("-D")
            .arg(data)
            .status()
            .await?;
        // 不手删锁文件；由 PostgreSQL 自己复核 PID、共享内存和 socket 锁并执行 WAL 恢复。
        if status.code() == Some(3) {
            return Ok(());
        }
        ensure!(status.success(), "cannot determine PostgreSQL status");
        let pid = postmaster_pid(data)?;
        // pg_ctl status 仅证明 PID 存活，不能单独证明其身份。
        #[cfg(target_os = "linux")]
        {
            let proc = PathBuf::from(format!("/proc/{pid}"));
            ensure!(
                fs::read_link(proc.join("exe"))? == self.bin.join("postgres").canonicalize()?
                    && fs::read_link(proc.join("cwd"))? == data.canonicalize()?,
                "refusing to stop unrelated process"
            );
        }
        #[cfg(target_os = "macos")]
        {
            let out = Command::new("/bin/ps")
                .args(["-ww", "-p", &pid.to_string(), "-o", "command="])
                .output()
                .await?;
            ensure!(
                out.status.success()
                    && std::str::from_utf8(&out.stdout)?.trim()
                        == format!(
                            "{} -D {}",
                            self.bin.join("postgres").display(),
                            data.display()
                        ),
                "refusing to stop unrelated process"
            );
        }
        #[cfg(windows)]
        {
            // Job Object 随宿主退出关闭。若 PID 仍活跃，拒绝向不属于本 Job 的进程发信号。
            bail!("active PostgreSQL PID {pid} outside the desktop job");
        }
        #[cfg(unix)]
        {
            ensure!(
                self.stop(data, pid, "fast").await?,
                "residual PostgreSQL did not stop"
            );
            Ok(())
        }
    }

    async fn stop(&self, data: &Path, pid: u32, mode: &str) -> Result<bool> {
        ensure!(
            postmaster_pid(data)? == pid,
            "PostgreSQL PID changed; refusing to signal"
        );
        let status = self
            .command("pg_ctl")
            .arg("stop")
            .arg("-D")
            .arg(data)
            .args(["-m", mode, "-t", "8"])
            .status()
            .await?;
        Ok(status.success())
    }

    pub async fn shutdown(&self) -> Result<()> {
        let mut slot = self.running.lock().await;
        if let Some(pg) = slot.take() {
            self.shutdown_running(pg).await?;
        }
        Ok(())
    }

    pub(super) async fn shutdown_running(&self, mut pg: Running) -> Result<()> {
        if let Some(status) = pg.tree.wait().now_or_never() {
            bail!("PostgreSQL already exited: {}", status?);
        }
        for mode in ["fast", "immediate"] {
            let stop = self.stop(&pg.layout.data, pg.state.last_pid, mode);
            match timeout(Duration::from_secs(9), stop).await {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => tracing::warn!(mode, "pg_ctl stop failed"),
                Ok(Err(error)) => tracing::warn!(mode,%error,"cannot run pg_ctl stop"),
                Err(_) => tracing::warn!(mode, "pg_ctl timed out"),
            }
            if let Ok(status) = timeout(Duration::from_secs(1), pg.tree.wait()).await {
                ensure!(
                    status?.success() && mode == "fast",
                    "PostgreSQL did not shut down cleanly"
                );
                return pg.layout.stopped(&mut pg.state);
            }
        }
        pg.tree.force_kill_tree().await?;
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
        let cfg = SqlBackendConfig {
            max_connections: 1,
            min_connections: 0,
            acquire_timeout: Duration::from_secs(1),
            ..SqlBackendConfig::with_url(self.expose_dsn())
        };
        let Ok(adapter) = PostgresAdapter::connect(cfg).await else {
            return false;
        };
        let result = adapter.ping().await;
        adapter.pool().close().await;
        result.is_ok()
    }
}

impl Running {
    async fn ready(&mut self) -> Result<()> {
        let probe = async {
            while !self.endpoint.probe().await {
                sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::select! {
            biased;
            status=self.tree.wait()=>bail!("PostgreSQL exited during startup: {}",status?),
            result=timeout(Duration::from_secs(15),probe)=>result.context("PostgreSQL readiness query timed out")?,
        }
        let pid = postmaster_pid(&self.layout.data)?;
        self.layout.started(&mut self.state, pid)
    }
}
