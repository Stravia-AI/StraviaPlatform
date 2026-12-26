#![cfg(unix)]
use anyhow::Result;
use std::time::Duration;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};
use stravia_desktop_lib::pg_sidecar::{PgSidecarSupervisor, SocketPathTooLong};

fn bin() -> PathBuf {
    std::env::var_os("STRAVIA_TEST_PG_BIN")
        .expect("set STRAVIA_TEST_PG_BIN")
        .into()
}

fn query(root: &Path, sql: &str) -> Result<String> {
    let output = Command::new(bin().join("psql"))
        .args(["-XAtw", "-h"])
        .arg(root.join("pg-run"))
        .args(["-p", "5432", "-d", "postgres", "-c", sql])
        .output()?;
    assert!(output.status.success(), "local query failed");
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn state(root: &Path) -> Result<serde_json::Value> {
    Ok(serde_json::from_slice(&fs::read(
        root.join("pg-state.json"),
    )?)?)
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN with PostgreSQL 18 and psql"]
async fn cold_start_and_fast_shutdown() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("本地 数据");
    let pg = Arc::new(PgSidecarSupervisor::new(&root, bin()));
    pg.start().await?;
    assert_eq!(
        query(
            &root,
            "SELECT 1; SHOW fsync; SHOW synchronous_commit; SHOW full_page_writes; SELECT datlocprovider,datlocale FROM pg_database WHERE datname='postgres'"
        )?,
        "1\non\non\non\nb|C.UTF-8"
    );
    assert_eq!(
        fs::metadata(root.join("pg-run"))?.permissions().mode() & 0o777,
        0o700
    );
    let data = root.join("pg-data/18");
    assert_eq!(fs::read_to_string(data.join("PG_VERSION"))?.trim(), "18");
    for name in ["postgresql.conf", "postgresql.auto.conf"] {
        assert!(!fs::read_to_string(data.join(name))?.contains("lz4"));
    }
    let meta = state(&root)?;
    assert_eq!(meta.as_object().expect("object").len(), 12);
    assert_eq!(meta["schema_version"], 1);
    assert_eq!(meta["active_major"], 18);
    assert_eq!(meta["data_dir_rel"], "pg-data/18");
    assert_eq!(meta["locale_provider"], "builtin");
    assert_eq!(meta["builtin_locale"], "C.UTF-8");
    assert_eq!(meta["auth_mode"], "peer_uds_or_scram_loopback");
    assert!(
        meta["binary_version"]
            .as_str()
            .expect("version")
            .starts_with("18.")
    );
    assert!(
        meta["last_started_at"]
            .as_str()
            .expect("started")
            .ends_with('Z')
    );
    assert!(meta["last_clean_shutdown_at"].is_null());
    assert!(meta["pending_major_upgrade"].is_null());
    assert!(meta["migration_from_sqlite"].is_null());
    let pid = meta["last_pid"].as_i64().expect("pid") as i32;
    assert!(pid > 1);
    let endpoint = pg.socket_or_dsn().await.expect("running");
    assert_eq!(format!("{endpoint:?}"), "PgEndpoint([redacted])");
    pg.shutdown().await?;
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert!(!root.join("pg-run/.s.PGSQL.5432").exists());
    let stopped = state(&root)?;
    assert!(stopped["last_clean_shutdown_at"].is_string());
    pg.shutdown().await?;
    assert_eq!(state(&root)?, stopped);
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN with PostgreSQL 18 and psql"]
async fn crash_recovery_replays_committed_wal_and_refuses_unrelated_pid() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let pg = PgSidecarSupervisor::new(root, bin());
    pg.start().await?;
    query(root, "CREATE TABLE proof AS SELECT 42 AS value")?;
    let pid = state(root)?["last_pid"].as_i64().expect("PID") as i32;
    assert!(pid > 1);
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    // 只等内核报告死亡，保留 wait 权给监督器。
    let mut info = std::mem::MaybeUninit::uninit();
    assert_eq!(
        unsafe {
            libc::waitid(
                libc::P_PID,
                pid as _,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        },
        0
    );
    let data = root.join("pg-data/18");
    assert!(data.join("postmaster.pid").exists());
    pg.start().await?;
    assert_ne!(state(root)?["last_pid"], pid);
    assert_eq!(query(root, "SELECT value FROM proof")?, "42");
    let pid_file = fs::read_to_string(data.join("postmaster.pid"))?;
    pg.shutdown().await?;
    let mut unrelated = tokio::process::Command::new("sleep")
        .arg("60")
        .kill_on_drop(true)
        .spawn()?;
    let (_, rest) = pid_file.split_once('\n').expect("PID file");
    fs::write(
        data.join("postmaster.pid"),
        format!("{}\n{rest}", unrelated.id().expect("child PID")),
    )?;
    let err = pg.start().await.expect_err("must refuse unrelated process");
    assert!(err.to_string().contains("unrelated process"), "{err}");
    assert!(unrelated.try_wait()?.is_none());
    unrelated.kill().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN with PostgreSQL 18 and psql"]
async fn takes_over_verified_residual_postmaster() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let pg = PgSidecarSupervisor::new(root, bin());
    pg.start().await?;
    pg.shutdown().await?;
    let data = root.join("pg-data/18");
    let mut residual = tokio::process::Command::new(bin().join("postgres"))
        .arg("-D")
        .arg(&data)
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    tokio::time::timeout(Duration::from_secs(15), async {
        while !fs::read_to_string(data.join("postmaster.pid"))
            .is_ok_and(|file| file.trim_end().ends_with("ready"))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    let old_pid = residual.id().expect("residual PID");
    pg.start().await?;
    assert!(residual.wait().await?.success());
    assert_ne!(state(root)?["last_pid"], old_pid);
    assert_eq!(query(root, "SELECT 1")?, "1");
    pg.shutdown().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN with PostgreSQL 18 and psql"]
async fn update_rollback_restarts_but_commit_keeps_postgres_stopped() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let pg = Arc::new(PgSidecarSupervisor::new(root, bin()));
    pg.start().await?;
    let socket = root.join("pg-run/.s.PGSQL.5432");
    let pause = pg.pause_for_update().await?;
    assert!(!socket.exists());
    assert!(pg.socket_or_dsn().await.is_none());
    drop(pause);
    tokio::time::timeout(Duration::from_secs(20), async {
        while pg.socket_or_dsn().await.is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    assert_eq!(query(root, "SELECT 1")?, "1");
    pg.pause_for_update().await?.commit();
    assert!(!socket.exists());
    assert!(pg.socket_or_dsn().await.is_none());
    pg.shutdown().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN with PostgreSQL 18"]
async fn rejects_overlong_socket_before_initdb() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("界".repeat(36));
    let err = PgSidecarSupervisor::new(&root, bin())
        .start()
        .await
        .expect_err("overlong socket");
    assert!(
        err.downcast_ref::<SocketPathTooLong>()
            .expect("typed path error")
            .bytes
            >= 108
    );
    assert!(!root.join("pg-data/18/PG_VERSION").exists());
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN with PostgreSQL 18"]
async fn rejects_state_path_traversal_and_foreign_major() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let pg = PgSidecarSupervisor::new(root, bin());
    pg.start().await?;
    pg.shutdown().await?;
    let valid = state(root)?;
    for (key, value) in [
        ("data_dir_rel", serde_json::json!("../external")),
        ("active_major", serde_json::json!(19)),
    ] {
        let mut invalid = valid.clone();
        invalid[key] = value;
        fs::write(root.join("pg-state.json"), serde_json::to_vec(&invalid)?)?;
        let error = pg
            .start()
            .await
            .expect_err("invalid state must block startup");
        assert!(
            error
                .to_string()
                .contains("unsupported PostgreSQL data directory")
        );
    }
    Ok(())
}
