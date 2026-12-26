use anyhow::Result;
use chrono::{TimeDelta, Utc};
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
use stravia_db::test_harness::LocalPg18Cluster;
use stravia_v1_to_v2::{MigrationError, MigrationStage, Progress, orchestrator::*};
use uuid::Uuid;

fn setup() -> Result<tempfile::TempDir> {
    let root = tempfile::tempdir()?;
    fs::create_dir(DataPaths::new(root.path()).database_dir())?;
    Ok(root)
}
fn hash(path: &Path) -> Result<String> {
    Ok(hex::encode(Sha256::digest(fs::read(path)?)))
}
fn snapshot(db: &Path) -> Result<[String; 2]> {
    Ok([hash(db)?, hash(&sqlite_sidecar(db, "-wal"))?])
}

// 保持连接空闲，不让最后一个连接关闭时的隐式 checkpoint 消去 WAL。
async fn legacy(db: &Path) -> Result<SqlitePool> {
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(db)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal),
    )
    .await?;
    let migrations = sqlx::migrate!("../stravia-core/migrations/sqlite");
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
    sqlx::query("INSERT INTO instance_window_counts VALUES ('private-marker',1706745599999,7)")
        .execute(&pool)
        .await?;
    assert!(fs::metadata(sqlite_sidecar(db, "-wal"))?.len() > 0);
    Ok(pool)
}

struct Available(u64);
impl DiskSpace for Available {
    fn available(&self, _: &Path) -> Result<(PathBuf, u64), MigrationError> {
        Ok(("/".into(), self.0))
    }
}
#[tokio::test]
async fn disk_refusal_precedes_staging_and_init() -> Result<()> {
    let temp = setup()?;
    let root = temp.path();
    let paths = DataPaths::new(root);
    let db = paths.database();
    fs::write(&db, b"123")?;
    fs::write(sqlite_sidecar(&db, "-wal"), b"45")?;
    let before = snapshot(&db)?;
    let stop = AtomicBool::new(false);
    let result = run_seamless_upgrade(
        root,
        TargetKind::Embedded,
        &Available(1),
        &mut Progress::new(&stop, |_| {}),
        || async { panic!("must not start PG") },
    )
    .await;
    assert!(
        matches!(result,Err(MigrationError::DiskSpace{required_bytes,available_bytes:1,..}) if required_bytes==(256<<20)+18)
    );
    assert_eq!(snapshot(&db)?, before);
    assert_eq!(fs::read_dir(root)?.count(), 1);
    assert_eq!(fs::read_dir(paths.database_dir())?.count(), 2);
    Ok(())
}

#[tokio::test]
async fn split_mount_adds_its_own_buffer_to_pg_size() -> Result<()> {
    struct Split;
    impl DiskSpace for Split {
        fn available(&self, directory: &Path) -> Result<(PathBuf, u64), MigrationError> {
            if directory.ends_with("pg-data") {
                Ok((directory.to_owned(), (128 << 20) + 7))
            } else {
                Ok(("/".into(), (128 << 20) + 10))
            }
        }
    }
    let temp = setup()?;
    let root = temp.path();
    fs::create_dir(root.join("pg-data"))?;
    fs::write(DataPaths::new(root).database(), b"12345")?;
    let stop = AtomicBool::new(false);
    let result = run_seamless_upgrade(
        root,
        TargetKind::Embedded,
        &Split,
        &mut Progress::new(&stop, |_| {}),
        || async { panic!("must not start PG") },
    )
    .await;
    assert!(
        matches!(result,Err(MigrationError::DiskSpace{required_bytes,path,..}) if required_bytes==(128<<20)+8 && path.ends_with("pg-data"))
    );
    Ok(())
}

#[test]
fn probe_orphans_and_links() -> Result<()> {
    let temp = setup()?;
    let root = temp.path();
    let db = DataPaths::new(root).database();
    assert!(!detect_legacy_sqlite(root, false)?);
    for suffix in ["-wal", "-journal", ""] {
        let path = sqlite_sidecar(&db, suffix);
        fs::write(&path, [])?;
        assert!(detect_legacy_sqlite(root, false)?);
        assert!(!detect_legacy_sqlite(root, true)?);
        fs::remove_file(path)?;
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("missing", &db)?;
        assert!(matches!(
            detect_legacy_sqlite(root, false),
            Err(MigrationError::Unsupported { .. })
        ));
    }
    Ok(())
}

#[tokio::test]
async fn changed_database_aborts_before_sqlite_open() -> Result<()> {
    let temp = setup()?;
    let root = temp.path();
    let db = DataPaths::new(root).database();
    fs::write(&db, b"before")?;
    let stop = AtomicBool::new(false);
    let mut progress = Progress::new(&stop, |event| {
        if event.stage == MigrationStage::CopyAndBackup && event.completed > 0 {
            fs::write(&db, b"changed").expect("simulate external write")
        }
    });
    let result = run_seamless_upgrade(
        root,
        TargetKind::Embedded,
        &Available(u64::MAX),
        &mut progress,
        || async { panic!("must not start PG") },
    )
    .await;
    assert!(matches!(result, Err(MigrationError::SourceModified)));
    assert_eq!(fs::read(&db)?, b"changed");
    assert!(!root.join("stravia.db.v1.bak").try_exists()?);
    Ok(())
}

#[test]
fn explicit_backup_retention_and_conflict() -> Result<()> {
    let temp = setup()?;
    let root = temp.path();
    let db = DataPaths::new(root).database();
    fs::write(&db, b"original")?;
    let pg = root.join("pg-data/18");
    fs::create_dir_all(&pg)?;
    let stop = AtomicBool::new(false);
    let mut progress = Progress::new(&stop, |_| {});
    let sha = archive_backup(root, &db, &mut progress)?;
    assert_eq!(archive_backup(root, &db, &mut progress)?, sha);
    let now = Utc::now();
    let notice = |days| backup_retention_notice(root, now - TimeDelta::days(days), now);
    assert!(notice(13)?.is_none());
    assert_eq!(notice(14)?.expect("due").size_bytes, 8);
    let name = notice(15)?.expect("still due").backup_file;
    fs::write(&db, b"new")?;
    assert!(matches!(
        archive_backup(root, &db, &mut progress),
        Err(MigrationError::Unsupported { .. })
    ));
    for invalid in [
        "../stravia.db.v1.bak",
        "db/../stravia.db.v1.bak",
        "db/gateway.db",
        "pg-data/18",
    ] {
        assert!(matches!(
            delete_backup_confirmed(root, invalid),
            Err(MigrationError::Unsupported { .. })
        ));
    }
    assert_eq!(hash(&root.join(name))?, sha);
    delete_backup_confirmed(root, name)?;
    assert!(notice(15)?.is_none());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&db, root.join(name))?;
        assert!(matches!(
            delete_backup_confirmed(root, name),
            Err(MigrationError::Unsupported { .. })
        ));
        assert!(root.join(name).is_symlink());
    }
    assert!(pg.is_dir());
    assert_eq!(fs::read(db)?, b"new");
    Ok(())
}

#[tokio::test]
async fn dirty_snapshot_preserves_original_and_redacts_report() -> Result<()> {
    let temp = setup()?;
    let root = temp.path();
    let paths = DataPaths::new(root);
    let db = paths.database();
    let pool = legacy(&db).await?;
    sqlx::raw_sql("INSERT INTO providers(id,name,protocol,base_url,api_key) VALUES ('p','private-marker','openai','','');
        INSERT INTO provider_cost_plans(id,provider_id,effective_from,basis,created_at) VALUES ('a','p',1706745600000,'payg','2024-02-01T00:00:00Z'),('b','p',1706745600000,'payg','2024-02-01T00:00:01Z')").execute(&pool).await?;
    let before = snapshot(&db)?;
    let stop = AtomicBool::new(false);
    let result = run_seamless_upgrade(
        root,
        TargetKind::External,
        &Available(u64::MAX),
        &mut Progress::new(&stop, |_| {}),
        || async { Ok("not-a-dsn-marker".into()) },
    )
    .await;
    assert!(
        matches!(result, Err(MigrationError::DirtyData { .. })),
        "{result:?}"
    );
    assert_eq!(snapshot(&db)?, before);
    let file = fs::read_dir(paths.diagnostics())?.next().expect("report")?;
    assert!(
        file.file_name()
            .to_string_lossy()
            .starts_with("migration-v2-report-")
    );
    let report = fs::read_to_string(file.path())?;
    assert!(report.contains("provider_cost_plans"));
    assert!(!report.contains("private-marker") && !report.contains("not-a-dsn-marker"));
    pool.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN (PG 18)"]
async fn interrupted_0111_wal_upgrade_recovers_to_verified_pg18() -> Result<()> {
    let temp = setup()?;
    let root = temp.path();
    let paths = DataPaths::new(root);
    let db = paths.database();
    let pool = legacy(&db).await?;
    let before = snapshot(&db)?;
    let stop = AtomicBool::new(false);
    let mut cancel = Progress::new(&stop, |p| {
        if p.stage == MigrationStage::SqliteUpgrade {
            stop.store(true, Ordering::Release)
        }
    });
    let result = run_seamless_upgrade(
        root,
        TargetKind::Embedded,
        &SystemSpace,
        &mut cancel,
        || async { panic!("cancel before PG") },
    )
    .await;
    assert!(
        matches!(result, Err(MigrationError::Cancelled)),
        "{result:?}"
    );
    assert_eq!(snapshot(&db)?, before);
    assert_eq!(fs::read_dir(paths.database_dir())?.count(), 3);
    let pg = root.join("pg-data");
    fs::create_dir_all(pg.join("18"))?;
    let stale = [
        paths
            .database_dir()
            .join(format!(".stravia-migrate-{}", Uuid::new_v4())),
        pg.join(format!(".18.init.{}", Uuid::new_v4())),
        pg.join(format!(".18.migrating.{}", Uuid::new_v4())),
    ];
    for dir in &stale {
        fs::create_dir(dir)?;
    }
    let partial = root.join(format!(".stravia.db.v1.bak.tmp.{}", Uuid::new_v4()));
    fs::write(&partial, b"partial")?;
    let unrelated = paths.database_dir().join(".stravia-migrate-not-a-uuid");
    fs::create_dir(&unrelated)?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(&unrelated, pg.join(format!(".18.init.{}", Uuid::new_v4())))?;
    stop.store(false, Ordering::Release);
    let cluster = LocalPg18Cluster::start()?;
    let mut events = Vec::new();
    let outcome = run_seamless_upgrade(
        root,
        TargetKind::Embedded,
        &SystemSpace,
        &mut Progress::new(&stop, |p| events.push(p)),
        || async { Ok(cluster.admin_url().into()) },
    )
    .await?;
    assert!(outcome.report.ok);
    assert!(
        outcome
            .report
            .tables
            .contains_key("provider_model_fingerprints")
    );
    assert!(
        outcome
            .report
            .tables
            .values()
            .all(|rows| rows.as_array().is_some_and(|items| !items.is_empty()
                && items.iter().all(|r| r["summary"]["sha256"]
                    .as_str()
                    .is_some_and(|s| s.len() == 64))))
    );
    assert_eq!(
        events.last().expect("cutover").stage,
        MigrationStage::Cutover
    );
    for stage in [MigrationStage::Import, MigrationStage::Verify] {
        assert!(events.iter().any(|p| p.stage == stage
            && p.total == Some(outcome.report.tables.len() as u64)
            && p.total == Some(p.completed)));
    }
    let target = sqlx::PgPool::connect(cluster.admin_url()).await?;
    let count: i64 = sqlx::query_scalar("SELECT cumulative FROM instance_window_counts")
        .fetch_one(&target)
        .await?;
    assert_eq!(count, 7);
    target.close().await;
    assert_eq!(snapshot(&db)?, before);
    assert_eq!(outcome.backup_sha256, before[0]);
    assert_eq!(hash(&root.join(outcome.backup_file))?, before[0]);
    for dir in stale {
        assert!(!dir.try_exists()?);
    }
    assert!(!partial.try_exists()?);
    assert!(unrelated.is_dir() && pg.join("18").is_dir());
    pool.close().await;
    Ok(())
}
