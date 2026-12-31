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
use stravia_pg_sidecar::{PgSidecarSupervisor, ShutdownOutcome, SocketPathTooLong};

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
    assert_eq!(query(&root, "SHOW max_connections")?, "32");
    assert_eq!(
        query(&root, "SHOW idle_in_transaction_session_timeout")?,
        "30s"
    );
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
    let codec = query(
        &root,
        "SELECT CASE WHEN bool_and('lz4'=ANY(enumvals)) THEN 'lz4' ELSE 'pglz' END FROM pg_settings WHERE name IN ('default_toast_compression','wal_compression')",
    )?;
    assert_eq!(query(&root, "SHOW default_toast_compression")?, codec);
    assert_eq!(query(&root, "SHOW wal_compression")?, codec);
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
    let endpoint = pg.try_socket_or_dsn().expect("running");
    assert_eq!(format!("{endpoint:?}"), "PgEndpoint([redacted])");
    assert_eq!(pg.shutdown().await?, ShutdownOutcome::Clean);
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert!(!root.join("pg-run/.s.PGSQL.5432").exists());
    let stopped = state(&root)?;
    assert!(stopped["last_clean_shutdown_at"].is_string());
    assert_eq!(pg.shutdown().await?, ShutdownOutcome::AlreadyStopped);
    assert_eq!(state(&root)?, stopped);
    let server = PgSidecarSupervisor::new(&root, bin())
        .with_profile(stravia_pg_sidecar::RuntimeProfile::Server);
    server.start().await?;
    assert_eq!(query(&root, "SHOW max_connections")?, "64");
    assert_eq!(query(&root, "SHOW max_wal_size")?, "1GB");
    assert!(
        fs::read_to_string(root.join("pg-data/18/postgresql.auto.conf"))?
            .contains("max_connections = 64")
    );
    assert_eq!(server.shutdown().await?, ShutdownOutcome::Clean);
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
async fn lifecycle_lock_excludes_start_until_explicit_release() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let pg = Arc::new(PgSidecarSupervisor::new(root, bin()));
    pg.start().await?;
    let socket = root.join("pg-run/.s.PGSQL.5432");
    let mut pause = pg.try_lifecycle()?;
    let previous = pause.fingerprint().expect("running");
    assert_eq!(pause.stop().await?, ShutdownOutcome::Clean);
    assert!(!socket.exists());
    assert_eq!(pause.restart().await?, previous);
    assert!(matches!(pg.try_lifecycle(), Err(error) if error.to_string().contains("in progress")));
    drop(pause);
    assert_eq!(query(root, "SELECT 1")?, "1");
    pg.shutdown().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN with PostgreSQL 18"]
async fn special_characters_are_one_socket_directory_and_lock_excludes_second_supervisor()
-> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("本地 数据'\\\",+#");
    let pg = PgSidecarSupervisor::new(&root, bin());
    pg.start().await?;
    // libpq -h 把逗号当作多主机分隔符；以产品使用的 SQLx DSN 做独立探活。
    let endpoint = pg.try_socket_or_dsn().expect("ready");
    use sqlx_pg::Connection;
    let mut db = sqlx_pg::PgConnection::connect(endpoint.expose_dsn()).await?;
    db.ping().await?;
    db.close().await?;
    assert!(root.join("pg-run/.s.PGSQL.5432").exists());
    for path in ["pg-run/supervisor.lock", "pg-state.json"] {
        assert_eq!(
            fs::metadata(root.join(path))?.permissions().mode() & 0o777,
            0o600
        );
    }
    let second = PgSidecarSupervisor::new(&root, bin());
    let error = second.start().await.expect_err("exclusive lock");
    assert!(error.to_string().contains("already supervised"));
    pg.shutdown().await?;
    second.start().await?;
    second.shutdown().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN with PostgreSQL 18"]
async fn refuses_symlinks_in_layout_and_state() -> Result<()> {
    for path in [
        "pg-run",
        "pg-data",
        "pg-data/18",
        "pg-state.json",
        "pg-run/supervisor.lock",
    ] {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("root");
        let target = temp.path().join("external");
        let link = root.join(path);
        fs::create_dir_all(link.parent().expect("parent"))?;
        fs::create_dir(&target)?;
        std::os::unix::fs::symlink(&target, &link)?;
        let error = PgSidecarSupervisor::new(&root, bin())
            .start()
            .await
            .expect_err("symlink");
        assert!(error.to_string().contains("invalid"), "{path}: {error}");
        assert_eq!(fs::read_dir(target)?.count(), 0);
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN with PostgreSQL 18"]
async fn socket_path_includes_filename_and_terminator() -> Result<()> {
    let limit = if cfg!(target_os = "macos") { 104 } else { 108 };
    let temp = tempfile::tempdir_in("/tmp")?;
    for length in [limit - 1, limit] {
        let overhead = temp.path().join("x/pg-run/.s.PGSQL.5432").as_os_str().len() - 1;
        let root = temp.path().join("s".repeat(length - overhead));
        let pg = PgSidecarSupervisor::new(&root, bin());
        if length == limit {
            let err = pg.start().await.expect_err("no space for NUL");
            let detail = err
                .downcast_ref::<SocketPathTooLong>()
                .expect("typed error");
            assert_eq!((detail.bytes, detail.limit), (limit, limit));
        } else {
            pg.start().await?;
            assert_eq!(query(&root, "SELECT 1")?, "1");
            pg.shutdown().await?;
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN with PostgreSQL 18"]
async fn immediate_shutdown_releases_handles_without_marking_clean() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let tools = temp.path().join("bin");
    fs::create_dir(&tools)?;
    // 转发给原绝对路径；initdb 通过 argv[0] 定位同安装树的 share/postgresql。
    for name in ["initdb", "postgres", "pg_ctl"] {
        let tool = tools.join(name);
        fs::write(
            &tool,
            r#"#!/bin/sh
if [ "$1" = stop ] && [ "$5" = fast ]; then exit 1; fi
exec "$STRAVIA_TEST_PG_BIN/${0##*/}" "$@"
"#,
        )?;
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o700))?;
    }
    let root = temp.path().join("cluster");
    let pg = Arc::new(PgSidecarSupervisor::new(&root, tools));
    pg.start().await?;
    assert_eq!(pg.shutdown().await?, ShutdownOutcome::Immediate);
    assert!(state(&root)?["last_clean_shutdown_at"].is_null());
    pg.start().await?;
    assert_eq!(
        pg.try_lifecycle()?.stop().await?,
        ShutdownOutcome::Immediate
    );
    assert!(state(&root)?["last_clean_shutdown_at"].is_null());
    assert!(!root.join("pg-run/.s.PGSQL.5432").exists());
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN with PostgreSQL 18"]
async fn failed_init_never_publishes_partial_cluster() -> Result<()> {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("root");
    let tools = temp.path().join("bin");
    fs::create_dir(&tools)?;
    for name in ["postgres", "pg_ctl", "real-initdb"] {
        symlink(
            bin().join(name.trim_start_matches("real-")),
            tools.join(name),
        )?;
    }
    let fake = tools.join("initdb");
    fs::write(
        &fake,
        r#"#!/bin/sh
if [ "$1" = --version ]; then exec "${0%/*}/real-initdb" --version; fi
[ "$4" = -D ] || exit 2
printf '18\n' > "$5/PG_VERSION"
exit 1
"#,
    )?;
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o700))?;
    let err = PgSidecarSupervisor::new(&root, tools)
        .start()
        .await
        .expect_err("injected initdb failure");
    assert!(err.to_string().contains("initdb failed"), "{err}");
    assert_eq!(fs::read_dir(root.join("pg-data"))?.count(), 0);
    let pg = PgSidecarSupervisor::new(&root, bin());
    pg.start().await?;
    pg.shutdown().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN with PostgreSQL 18"]
async fn interrupted_init_is_cleaned_before_first_publish() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let partial = root.join(format!("pg-data/.18.init.{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(partial.join("base"))?;
    fs::write(partial.join("PG_VERSION"), "18\n")?;
    fs::write(partial.join("postgresql.conf"), "")?;
    let pg = PgSidecarSupervisor::new(root, bin());
    pg.start().await?;
    pg.shutdown().await?;
    assert!(!partial.exists());
    assert!(root.join("pg-data/18/global/pg_control").is_file());
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN with PostgreSQL 18"]
async fn host_pg_environment_cannot_override_peer_identity() -> Result<()> {
    if std::env::var_os("STRAVIA_PG_ENV_CHILD").is_none() {
        let status = Command::new(std::env::current_exe()?)
            .args([
                "--ignored",
                "--exact",
                "host_pg_environment_cannot_override_peer_identity",
            ])
            .env("STRAVIA_PG_ENV_CHILD", "1")
            .env("PGUSER", "other_sidecar_user")
            .env("PGDATABASE", "other_sidecar_database")
            .env("PGHOST", "/nonexistent")
            .env("PGPORT", "1")
            .env("PGPASSFILE", "/nonexistent")
            .status()?;
        assert!(status.success());
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let pg = PgSidecarSupervisor::new(temp.path(), bin());
    pg.start().await?;
    pg.shutdown().await?;
    tokio::time::timeout(Duration::from_secs(5), pg.start()).await??;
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
