//! Windows CI/KVM 使用真实 PostgreSQL 18 执行；不需要 psql。
use super::{
    PgSidecarSupervisor,
    config::Config,
    process::{Diagnostic, Postmaster},
};
use anyhow::Result;
use std::{path::PathBuf, sync::Arc, time::Duration};
use windows_sys::Win32::{
    Foundation::{CloseHandle, WAIT_OBJECT_0},
    System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
};

#[tokio::test]
#[ignore = "requires Windows STRAVIA_TEST_PG_BIN with PostgreSQL 18"]
async fn loopback_conflict_rotation_and_job_cleanup() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("桌面 运行");
    let data = root.join("pg-data/18");
    let bin = PathBuf::from(std::env::var_os("STRAVIA_TEST_PG_BIN").expect("PG bin"));
    let pg = Arc::new(PgSidecarSupervisor::new(&root, &bin));
    pg.start().await?;
    let first = pg.try_socket_or_dsn().expect("first launch");
    assert_eq!(format!("{first:?}"), "PgEndpoint([redacted])");
    pg.shutdown().await?;

    // 确定性占用第一次候选端口，验证真实 postmaster 的冲突诊断，而非英文错误文本快照。
    let mut config = Config::new(&root.join("pg-run"))?;
    let reserved = config.reserve_loopback(&data)?;
    let mut cmd = tokio::process::Command::new(bin.join("postgres.exe"));
    cmd.arg("-D").arg(&data);
    let mut child = Postmaster::spawn(cmd).await?;
    let exit = tokio::time::timeout(Duration::from_secs(15), child.tree.wait()).await??;
    assert!(!exit.success());
    assert_eq!(child.exit_reason().await?, Diagnostic::PortConflict);
    pg.start().await?;
    let second = pg.try_socket_or_dsn().expect("new loopback endpoint");
    assert!(first.password()? != second.password()?);
    assert_ne!(
        url::Url::parse(second.expose_dsn())?.port(),
        Some(reserved.local_addr()?.port())
    );
    drop(reserved);
    let mut lifecycle = pg.try_lifecycle()?;
    lifecycle.stop().await?;
    lifecycle.restart().await?;
    drop(lifecycle);
    assert!(second.password()? != pg.try_socket_or_dsn().expect("rollback").password()?);
    let state = std::fs::read_to_string(root.join("pg-state.json"))?;
    assert!(!state.contains(first.password()?) && !state.contains(second.password()?));
    let pid = serde_json::from_str::<serde_json::Value>(&state)?["last_pid"]
        .as_u64()
        .expect("pid") as u32;
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    assert!(!process.is_null());
    drop(pg);
    let result = unsafe { WaitForSingleObject(process, 10_000) };
    assert_ne!(unsafe { CloseHandle(process) }, 0);
    assert_eq!(result, WAIT_OBJECT_0);
    Ok(())
}
