use anyhow::{Context, Result};
use std::{
    process::{ExitStatus, Stdio},
    time::Duration,
};
use stravia_host::ManagedProcessTree;
use tokio::{
    io::AsyncReadExt,
    process::{ChildStderr, Command},
    task::JoinHandle,
    time::timeout,
};

/// 不把 stderr 原文带入日志或 IPC。仅用有界前缀分类，之后继续排空以避免堵塞进程。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Diagnostic {
    PortConflict,
    AccessDenied,
    DiskFull,
    Configuration,
    RestrictedToken,
    AdministrativePrivileges,
    InvalidLocale,
    PostgresLookupFailed,
    MissingInputFile,
    DirectoryAccess,
    DirectoryCreation,
    DirectoryNotEmpty,
    FileAccess,
    EmptyStderr,
    Other,
}

pub(super) async fn diagnostic(mut stderr: ChildStderr) -> Result<Diagnostic> {
    let mut buf = Vec::new();
    (&mut stderr).take(8192).read_to_end(&mut buf).await?;
    tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await?;
    Ok(classify(&String::from_utf8_lossy(&buf)))
}

fn classify(text: &str) -> Diagnostic {
    if text.contains("could not bind IPv4 address") || text.contains("Address already in use") {
        Diagnostic::PortConflict
    } else if text.contains("administrative permissions") {
        Diagnostic::AdministrativePrivileges
    } else if text.contains("restricted token") {
        Diagnostic::RestrictedToken
    } else if text.contains("Permission denied") || text.contains("Access is denied") {
        Diagnostic::AccessDenied
    } else if text.contains("No space left") {
        Diagnostic::DiskFull
    } else if text.contains("invalid locale") || text.contains("invalid LC_") {
        Diagnostic::InvalidLocale
    } else if text.contains("was not found in the same directory") {
        Diagnostic::PostgresLookupFailed
    } else if text.contains("file \"") && text.contains("does not exist") {
        Diagnostic::MissingInputFile
    } else if text.contains("could not access directory") {
        Diagnostic::DirectoryAccess
    } else if text.contains("could not create directory") {
        Diagnostic::DirectoryCreation
    } else if text.contains("exists but is not empty") {
        Diagnostic::DirectoryNotEmpty
    } else if text.contains("could not open file") || text.contains("could not access file") {
        Diagnostic::FileAccess
    } else if text.contains("configuration file") {
        Diagnostic::Configuration
    } else if text.is_empty() {
        Diagnostic::EmptyStderr
    } else {
        Diagnostic::Other
    }
}

#[test]
fn stderr_diagnostics_never_forward_paths_or_sql() {
    for (text, expected) in [
        (
            "initdb: error: program \"postgres\" is needed by initdb but was not found in the same directory as \"<private>\"",
            Diagnostic::PostgresLookupFailed,
        ),
        (
            "initdb: error: could not access directory \"<private>\"",
            Diagnostic::DirectoryAccess,
        ),
        (
            "initdb: error: file \"<private>\" does not exist",
            Diagnostic::MissingInputFile,
        ),
        (
            "pg_ctl: could not open file <private>: Permission denied",
            Diagnostic::AccessDenied,
        ),
        (
            "STATEMENT: ALTER ROLE postgres PASSWORD '<private>'",
            Diagnostic::Other,
        ),
    ] {
        assert_eq!(classify(text), expected);
    }
}

pub(super) fn report_exit(label: &str, exit: ExitStatus, reason: Diagnostic) {
    if exit.success() || (label == "pg_ctl status" && exit.code() == Some(3)) {
        return;
    }
    tracing::warn!(label,%exit,?reason,"PostgreSQL command failed");
    // WDIO 的恢复窗口不会抛出 launcher 异常。只发出固定命令名、退出码和 stderr 分类。
    if std::env::var_os("STRAVIA_DESKTOP_E2E_RUN_ROOT").is_some() {
        eprintln!(
            "[pg-sidecar] {label} exit={} stderr={reason:?}",
            exit.code().unwrap_or(-1)
        );
    }
}

pub(super) async fn status(cmd: &mut Command, label: &str) -> Result<ExitStatus> {
    let mut child = cmd.stderr(Stdio::piped()).spawn()?;
    let stderr = child.stderr.take().context("missing PostgreSQL stderr")?;
    let (exit, reason) = tokio::try_join!(
        async { Ok::<_, anyhow::Error>(child.wait().await?) },
        diagnostic(stderr)
    )?;
    report_exit(label, exit, reason);
    Ok(exit)
}

pub(super) struct Postmaster {
    pub tree: ManagedProcessTree,
    diagnostics: JoinHandle<Result<Diagnostic>>,
    #[cfg(target_os = "linux")]
    _owner: std::sync::mpsc::Sender<()>,
}

impl Postmaster {
    pub async fn spawn(mut command: Command) -> Result<Self> {
        command.stderr(Stdio::piped());
        // PDEATHSIG 绑定 fork 所在线程，而非整个进程。专用线程存活到受管进程退出，
        // 不依赖 Tokio 调度线程寿命；沿用 Worker 的 SIGKILL，崩溃后由 WAL 恢复。
        #[cfg(target_os = "linux")]
        let (mut tree, owner) = {
            let handle = tokio::runtime::Handle::current();
            let (tx, rx) = tokio::sync::oneshot::channel();
            let (owner, done) = std::sync::mpsc::channel();
            std::thread::Builder::new()
                .name("pg-parent".into())
                .spawn(move || {
                    let _runtime = handle.enter();
                    if tx.send(ManagedProcessTree::spawn(&mut command)).is_ok() {
                        let _ = done.recv();
                    }
                })?;
            (rx.await??, owner)
        };
        #[cfg(not(target_os = "linux"))]
        let mut tree = ManagedProcessTree::spawn(&mut command)?;
        let stderr = tree.take_stderr().context("missing PostgreSQL stderr")?;
        Ok(Self {
            tree,
            diagnostics: tokio::spawn(diagnostic(stderr)),
            #[cfg(target_os = "linux")]
            _owner: owner,
        })
    }

    pub async fn exit_reason(&mut self) -> Result<Diagnostic> {
        timeout(Duration::from_secs(1), &mut self.diagnostics)
            .await
            .context("PostgreSQL stderr did not close")??
    }
}

#[cfg(any(target_os = "macos", all(test, unix)))]
pub(super) fn watched_command(exe: &std::path::Path) -> Command {
    // postgres 不读取 stdin。独立进程组内的哨兵继承宿主管道读端，宿主死亡时
    // EOF 触发 fast shutdown。exec 保留组长 PID；哨兵在组内存活期间该 PGID 不可复用。
    // 所有路径作为位置参数传入，绝不拼接进脚本。
    let mut cmd = Command::new("/bin/sh");
    cmd.args([
        "-c",
        r#"exec 3<&0
leader=$$
(IFS= read -r line <&3 || kill -INT "$leader") >/dev/null 2>&1 &
exec 3<&-
exec "$@""#,
        "pg-watch",
    ])
    .arg(exe);
    cmd
}

#[cfg(all(test, unix))]
#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN with PostgreSQL 18"]
async fn parent_pipe_eof_stops_postmaster_even_though_postgres_ignores_stdin() -> Result<()> {
    let root = tempfile::tempdir()?;
    let bin = std::path::PathBuf::from(std::env::var_os("STRAVIA_TEST_PG_BIN").expect("PG bin"));
    let pg = super::PgSidecarSupervisor::new(root.path(), &bin);
    pg.start().await?;
    pg.shutdown().await?;
    let data = root.path().join("pg-data/18");
    let mut cmd = watched_command(&bin.join("postgres"));
    cmd.arg("-D").arg(&data);
    let mut process = Postmaster::spawn(cmd).await?;
    timeout(Duration::from_secs(15), async {
        while !std::fs::read_to_string(data.join("postmaster.pid"))
            .is_ok_and(|content| content.trim_end().ends_with("ready"))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    process.tree.close_stdin();
    assert!(
        timeout(Duration::from_secs(10), process.tree.wait())
            .await??
            .success()
    );
    assert!(!data.join("postmaster.pid").exists());
    Ok(())
}
