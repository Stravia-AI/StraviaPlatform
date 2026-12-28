//! 真实 PG 18 子进程；每个测试独占新建的临时数据目录，不访问外部数据库。
use anyhow::{Context, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode},
};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};
use stravia_core::{
    data_paths::{DataPaths, sqlite_sidecar},
    migrations::run_sqlite_migrator,
};
use stravia_desktop_lib::{
    legacy_upgrade::start,
    pg_sidecar::{PgSidecarSupervisor, ShutdownOutcome},
};

fn bin() -> Result<PathBuf> {
    Ok(std::env::var_os("STRAVIA_TEST_PG_BIN")
        .context("set STRAVIA_TEST_PG_BIN")?
        .into())
}
fn hash(file: &Path) -> Result<String> {
    Ok(hex::encode(Sha256::digest(fs::read(file)?)))
}
fn source(root: &Path) -> Result<[String; 2]> {
    let db = DataPaths::new(root).database();
    let wal = sqlite_sidecar(&db, "-wal");
    assert!(fs::metadata(&wal)?.len() > 0);
    Ok([hash(&db)?, hash(&wal)?])
}

// 保持空闲连接，避免 SQLite 关闭最后一个连接时自动 checkpoint。
async fn legacy(root: &Path) -> Result<SqlitePool> {
    let paths = DataPaths::new(root);
    fs::create_dir(paths.database_dir())?;
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(paths.database())
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal),
    )
    .await?;
    let migrations = sqlx::migrate!("../../crates/stravia-core/migrations/sqlite");
    let old = sqlx::migrate::Migrator::with_migrations(
        migrations
            .iter()
            .filter(|m| m.version <= 111)
            .cloned()
            .collect(),
    );
    run_sqlite_migrator(&pool, &old, None).await?;
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO instance_window_counts VALUES ('private-marker',1706745599999,7)")
        .execute(&pool)
        .await?;
    Ok(pool)
}
async fn connect(pg: &PgSidecarSupervisor) -> Result<sqlx::PgPool> {
    let endpoint = pg.try_socket_or_dsn().context("missing endpoint")?;
    sqlx::PgPool::connect(endpoint.expose_dsn())
        .await
        .map_err(|_| anyhow::anyhow!("could not connect to managed cluster"))
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN"]
async fn interrupted_wal_upgrade_retries_publishes_and_skips_completed() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let _instance = DataPaths::new(root).lock()?;
    let bin = bin()?;
    let pool = legacy(root).await?;
    let before = source(root)?;
    let stop = AtomicBool::new(false);
    let Err(error) = start(root, &bin, &stop, |event| {
        if event.phase == "upgrade_verify" {
            stop.store(true, Ordering::Release);
        }
    })
    .await
    else {
        panic!("unexpected cutover")
    };
    assert_eq!(error.code, "cancelled", "{error:?}");
    assert!(error.report_path.is_none());
    assert!(!DataPaths::new(root).diagnostics().try_exists()?);
    assert_eq!(source(root)?, before);
    let data = root.join("pg-data");
    let stale = fs::read_dir(&data)?.next().context("staging")??.path();
    assert!(
        stale
            .file_name()
            .context("directory")?
            .to_string_lossy()
            .starts_with(".18.migrating.")
    );
    assert!(!stale.join("postmaster.pid").try_exists()?);
    assert!(!data.join("18").try_exists()?);
    let state = root.join("pg-state.json");
    assert!(!state.try_exists()?);
    stop.store(false, Ordering::Release);
    let mut stages = Vec::new();
    let (pg, notice) = start(root, &bin, &stop, |event| {
        if stages.last() != Some(&event.phase) {
            stages.push(event.phase);
        }
    })
    .await?;
    assert!(notice.is_none());
    assert_eq!(
        stages,
        [
            "upgrade_preflight",
            "upgrade_copy_backup",
            "upgrade_sqlite_schema",
            "upgrade_pg_init",
            "upgrade_fts_export",
            "upgrade_load",
            "upgrade_import",
            "upgrade_index",
            "upgrade_validate_fk",
            "upgrade_verify",
            "upgrade_analyze",
            "upgrade_cutover"
        ]
    );
    assert!(!stale.try_exists()?);
    assert!(data.join("18/postmaster.pid").is_file());
    let backup = root.join("stravia.db.v1.bak");
    let digest = hash(&backup)?;
    let json: Value = serde_json::from_slice(&fs::read(&state)?)?;
    let migration = &json["migration_from_sqlite"];
    assert_eq!(migration["status"], "completed");
    assert_eq!(migration["backup_file"], "stravia.db.v1.bak");
    assert_eq!(migration["backup_sha256"], digest);
    let _: chrono::DateTime<chrono::Utc> = migration["verified_at"]
        .as_str()
        .context("verified_at")?
        .parse()?;
    let target = connect(&pg).await?;
    let count: i64 = sqlx::query_scalar("SELECT cumulative FROM instance_window_counts")
        .fetch_one(&target)
        .await?;
    assert_eq!(count, 7);
    sqlx::query("UPDATE instance_window_counts SET cumulative=8")
        .execute(&target)
        .await?;
    target.close().await;
    assert_eq!(pg.shutdown().await?, ShutdownOutcome::Clean);
    let modified = backup.metadata()?.modified()?;
    let (pg, notice) = start(root, &bin, &stop, |_| panic!("unexpected second upgrade")).await?;
    assert!(notice.is_none());
    let target = connect(&pg).await?;
    let count: i64 = sqlx::query_scalar("SELECT cumulative FROM instance_window_counts")
        .fetch_one(&target)
        .await?;
    assert_eq!(count, 8);
    target.close().await;
    assert_eq!(pg.shutdown().await?, ShutdownOutcome::Clean);
    let mut json: Value = serde_json::from_slice(&fs::read(&state)?)?;
    json["migration_from_sqlite"]["verified_at"] = "2020-01-01T00:00:00Z".into();
    fs::write(&state, serde_json::to_vec(&json)?)?;
    let (pg, notice) = start(root, &bin, &stop, |_| panic!("unexpected upgrade")).await?;
    assert_eq!(
        notice.context("retention notice")?.size_bytes,
        backup.metadata()?.len()
    );
    assert_eq!(pg.shutdown().await?, ShutdownOutcome::Clean);
    // 已切流后即便正式库缺失或损坏，也不能重新导入过时的 SQLite 数据。
    let cluster = data.join("18");
    fs::rename(&cluster, data.join("saved-cluster"))?;
    for damaged in [false, true] {
        if damaged {
            fs::create_dir(&cluster)?;
            fs::write(cluster.join("PG_VERSION"), "17")?;
        }
        let Err(failure) = start(root, &bin, &stop, |_| panic!("unexpected reimport")).await else {
            panic!("missing or damaged cluster accepted")
        };
        assert_eq!(failure.code, "pg_sidecar");
        assert!(!cluster.join("global/pg_control").try_exists()?);
        let json: Value = serde_json::from_slice(&fs::read(&state)?)?;
        assert_eq!(json["migration_from_sqlite"]["status"], "completed");
    }
    assert_eq!(hash(&backup)?, digest);
    assert_eq!(backup.metadata()?.modified()?, modified);
    assert_eq!(source(root)?, before);
    pool.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN"]
async fn only_reclaims_an_interrupted_publish_not_an_unrelated_cluster() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let _instance = DataPaths::new(root).lock()?;
    let bin = bin()?;
    let stop = AtomicBool::new(false);
    let (fresh, _) = start(root, &bin, &stop, |_| panic!("no legacy source")).await?;
    assert_eq!(fresh.shutdown().await?, ShutdownOutcome::Clean);
    let pool = legacy(root).await?;
    let before = source(root)?;
    let state = root.join("pg-state.json");
    let cluster = root.join("pg-data/18");
    let mut json: Value = serde_json::from_slice(&fs::read(&state)?)?;
    json["migration_from_sqlite"] = serde_json::json!({
        "status":"publishing", "backup_file":"stravia.db.v1.bak",
        "backup_sha256":"ab".repeat(32), "verified_at":"2020-01-01T00:00:00Z"
    });
    fs::write(&state, serde_json::to_vec(&json)?)?;
    let Err(error) = start(root, &bin, &stop, |_| {}).await else {
        panic!("unrelated cluster replaced")
    };
    assert_eq!(error.code, "target_not_empty");
    assert!(cluster.join("PG_VERSION").is_file());
    // 模拟 rename 成功、正式实例尚未写入 completed 时中断。
    fs::write(cluster.join(".stravia-migration"), "ab".repeat(32))?;
    let mut cutover = false;
    let (pg, _) = start(root, &bin, &stop, |event| {
        cutover |= event.phase == "upgrade_cutover"
    })
    .await?;
    assert!(cutover);
    assert_eq!(pg.shutdown().await?, ShutdownOutcome::Clean);
    let json: Value = serde_json::from_slice(&fs::read(state)?)?;
    assert_eq!(json["migration_from_sqlite"]["status"], "completed");
    assert_eq!(source(root)?, before);
    pool.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN"]
async fn dirty_data_stops_before_publish_and_redacts_report() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let _instance = DataPaths::new(root).lock()?;
    let pool = legacy(root).await?;
    sqlx::raw_sql("INSERT INTO providers(id,name,protocol,base_url,api_key) VALUES ('p','private-marker','openai','','');
        INSERT INTO provider_cost_plans(id,provider_id,effective_from,basis,created_at) VALUES ('a','p',1706745600000,'payg','2024-02-01T00:00:00Z'),('b','p',1706745600000,'payg','2024-02-01T00:00:01Z')").execute(&pool).await?;
    let before = source(root)?;
    let Err(error) = start(root, &bin()?, &AtomicBool::new(false), |_| {}).await else {
        panic!("dirty rows accepted")
    };
    assert_eq!(error.code, "dirty_data");
    let report = fs::read_to_string(error.report_path.as_ref().context("report")?)?;
    assert!(report.contains("provider_cost_plans"));
    for marker in ["private-marker", "postgres://", "password="] {
        assert!(!report.contains(marker) && !error.details.contains(marker));
    }
    assert!(!root.join("pg-data/18").try_exists()?);
    assert_eq!(source(root)?, before);
    pool.close().await;
    Ok(())
}
