use anyhow::{Context, Result, ensure};
use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode},
};
use std::{fs, path::Path, process::Stdio, time::Duration};
use stravia_core::{
    config::GatewayConfig,
    data_paths::{DataPaths, sqlite_sidecar},
    migrations::run_sqlite_migrator,
};
use stravia_server::{AdminEntryPolicy, ServerStartupConfig, StartupHttpApp};
use tokio::{process::Command, time::timeout};

pub async fn legacy(root: &Path) -> Result<SqlitePool> {
    let db = DataPaths::new(root).database();
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(&db)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal),
    )
    .await?;
    let migrations = sqlx::migrate!("../../crates/stravia-core/migrations/sqlite");
    let prefix = sqlx::migrate::Migrator::with_migrations(
        migrations
            .iter()
            .filter(|m| m.version <= 111)
            .cloned()
            .collect(),
    );
    run_sqlite_migrator(&pool, &prefix, None).await?;
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO instance_window_counts VALUES ('private-row-marker',1706745599999,7)")
        .execute(&pool)
        .await?;
    assert!(fs::metadata(sqlite_sidecar(&db, "-wal"))?.len() > 0);
    Ok(pool)
}

pub fn startup(root: &Path) -> Result<StartupHttpApp> {
    Ok(StartupHttpApp::new(ServerStartupConfig {
        config_path: DataPaths::new(root).server_config(),
        gateway: GatewayConfig {
            data_dir: root.into(),
            ..Default::default()
        },
        admin_entry: AdminEntryPolicy::new(&[], &[])?,
        proxy_cors_origins: vec![],
        serve_embedded_webui: false,
        extensions: Default::default(),
    }))
}
pub fn redacted(text: &str) {
    for marker in [
        "private-row-marker",
        "private-dsn-marker",
        "postgresql://",
        "postgres://",
    ] {
        assert!(!text.contains(marker), "migration leaked private data");
    }
}
pub async fn failure(root: &Path, expected: &str) -> Result<()> {
    let err = startup(root)?
        .prepare()
        .await
        .err()
        .context("unexpected v1 startup")?;
    let text = format!("{err:#}");
    redacted(&text);
    ensure!(text.contains(expected), "expected {expected}: {text}");
    Ok(())
}
pub fn host(root: &Path) -> Result<tokio::process::Child> {
    host_command(root, Path::new(env!("CARGO_BIN_EXE_stravia-server")))
        .spawn()
        .map_err(Into::into)
}
pub fn host_command(root: &Path, exe: &Path) -> Command {
    let mut command = Command::new(exe);
    command
        .current_dir(root)
        .args(["--port", "0", "--host", "127.0.0.1", "--data-dir"])
        .arg(root)
        .env_remove("STRAVIA_CONFIG")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}
pub async fn output(child: tokio::process::Child) -> Result<String> {
    let out = timeout(Duration::from_secs(120), child.wait_with_output()).await??;
    assert!(!out.status.success());
    let text = String::from_utf8(out.stdout)? + &String::from_utf8(out.stderr)?;
    redacted(&text);
    Ok(text)
}
