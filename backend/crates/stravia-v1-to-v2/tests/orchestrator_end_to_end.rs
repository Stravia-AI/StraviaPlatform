use anyhow::Result;
use aws_lc_rs::digest;
use chrono::{TimeDelta, Utc};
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
    migrations::{V1SqliteUpgrade, run_sqlite_migrator},
};
use stravia_db::test_harness::LocalPg18Cluster;
use stravia_v1_to_v2::{MigrationError, MigrationStage, Progress, orchestrator::*};
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN (PG 18)"]
async fn postgres_required_stop_and_fingerprint_upgrade() -> Result<()> {
    use stravia_v1_to_v2::{MigrationSource, migrate_and_verify};
    let source = LocalPg18Cluster::start()?;
    let pool = sqlx::PgPool::connect(source.admin_url()).await?;
    let migrations = sqlx::migrate!("../stravia-core/migrations/postgres");
    let stop = AtomicBool::new(false);
    for version in [111, 112] {
        let prefix = sqlx::migrate::Migrator::with_migrations(
            migrations
                .iter()
                .filter(|m| m.version <= version)
                .cloned()
                .collect(),
        );
        stravia_core::migrations::run_postgres_migrator(&pool, &prefix, None).await?;
        if version == 111 {
            sqlx::raw_sql("INSERT INTO content_scopes(id, principal) VALUES(1,'turn-owner');
                INSERT INTO contents(id, scope_id, digest, format, raw_len, body)
                    SELECT 9007199254741004-i, 1, sha256('stravia.content.v1'::bytea || decode('0000','hex') || int4send(i)), 0, 4, int4send(i) || decode('0000000000040000000000000001','hex') FROM generate_series(0,11) i;
                INSERT INTO turn_nodes(node_pk,id,scope_id,kind,parent_pk,payload_version,created_at)
                    SELECT n,'node-'||n,1,'response',nullif(n-1,0),4,1700000000000 FROM generate_series(1,66) n;
                INSERT INTO turn_node_payloads(node_pk,payload) SELECT node_pk,int8send(node_pk) FROM turn_nodes;
                INSERT INTO turn_node_contents(node_pk,scope_id,ordinal,content_id)
                    SELECT 1,1,i,9007199254741004-i FROM generate_series(11,0,-1) i;
                INSERT INTO turn_node_contents(node_pk,scope_id,ordinal,content_id) VALUES(66,1,1,9007199254740993);")
                .execute(&pool).await?;
        }
        let target = LocalPg18Cluster::start()?;
        if version == 111 {
            // 末节点缺少 ordinal 0，不能压缩空洞。修复源后同一目标应可重跑。
            let failed = migrate_and_verify(
                MigrationSource::Postgres(source.admin_url()),
                target.admin_url(),
                &mut Progress::new(&stop, |_| {}),
            )
            .await;
            assert!(
                matches!(failed,Err(MigrationError::DirtyData { ref report, .. }) if report.details["table"] == "turn_node_contents"),
                "{failed:?}"
            );
            sqlx::query("UPDATE turn_node_contents SET ordinal=0 WHERE node_pk=66")
                .execute(&pool)
                .await?;
        }
        let report = migrate_and_verify(
            MigrationSource::Postgres(source.admin_url()),
            target.admin_url(),
            &mut Progress::new(&stop, |_| {}),
        )
        .await?;
        assert!(report.ok);
        assert!(!report.tables.contains_key("turn_node_contents"));
        let migrated = sqlx::PgPool::connect(target.admin_url()).await?;
        let expected: Vec<i64> = (9007199254740993..=9007199254741004).rev().collect();
        let valid: bool = sqlx::query_scalar("SELECT to_regclass('turn_node_contents') IS NULL AND count(*)=66
            AND bool_and(is_checkpoint=(node_pk=1) AND parent_pk IS NOT DISTINCT FROM nullif(node_pk-1,0)
                AND payload=int8send(node_pk) AND array_send(content_ids)=array_send(CASE node_pk
                    WHEN 1 THEN $1::bigint[] WHEN 66 THEN ARRAY[9007199254740993] ELSE '{}'::bigint[] END)) FROM turn_nodes")
            .bind(expected).fetch_one(&migrated).await?;
        assert!(valid);
        migrated.close().await;
        assert_eq!(
            report.tables.contains_key("provider_model_fingerprints"),
            version == 112
        );
    }
    pool.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN (PG 18)"]
async fn sqlite_turn_arrays_preserve_tool_links_and_verify_order() -> Result<()> {
    use stravia_v1_to_v2::{MigrationSource, migrate_and_verify, verify_only};
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("turns.db");
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true),
    )
    .await?;
    run_sqlite_migrator(
        &pool,
        &sqlx::migrate!("../stravia-core/migrations/sqlite"),
        None,
    )
    .await?;
    sqlx::raw_sql("INSERT INTO content_scopes(id,principal) VALUES(1,'tools'),(2,'other');
        INSERT INTO contents(id,scope_id,digest,format,raw_len,body) VALUES
            (4,1,x'4891f7ef07d4eebbf571a6ac0a12f07be2e983317254cb14355e0388ab278ee1',0,2,x'00ff0000000000020000000000000001'),
            (7,1,x'85163585e9518bc87d6e75d04ec5ddfe4219b78c5a93a426e9d0467ce33de4a4',1,2,x'7b7d0000000000020000000000000001'),
            (8,2,x'bce93f2b35cf52ab5f17a4c6981f0e203005c340af9429f1e03237e038030b88',0,1,x'000000000000010000000000000001');
        INSERT INTO turn_nodes(node_pk,id,scope_id,kind,payload_version,created_at) VALUES(1,'root',1,'response',4,1700000000000);
        INSERT INTO turn_node_payloads(node_pk,payload) VALUES(1,x'00ff01');
        INSERT INTO turn_node_contents(node_pk,scope_id,ordinal,content_id) VALUES(1,1,1,4),(1,1,0,7);
        INSERT INTO observation_events(sequence,occurred_at,kind,tool_id) VALUES(1,1700000000000,'client_tool_result','tool-1');
        INSERT INTO observation_event_contents(sequence,ordinal,content_id,tool_id,is_error) VALUES(1,0,4,'tool-1',0);")
        .execute(&pool).await?;
    // 首次导入模拟 v1 在未启用外键时写入了跨作用域引用。
    sqlx::raw_sql(
        "PRAGMA foreign_keys=OFF; UPDATE turn_node_contents SET content_id=8 WHERE ordinal=0;",
    )
    .execute(&pool)
    .await?;
    pool.close().await;
    let target = LocalPg18Cluster::start()?;
    let url = target.admin_url();
    let source = || MigrationSource::Sqlite(&path, &V1SqliteUpgrade);
    let stop = AtomicBool::new(false);
    let mut progress = Progress::new(&stop, |_| {});
    let invalid = migrate_and_verify(source(), url, &mut progress).await;
    assert!(
        matches!(invalid, Err(MigrationError::VerifyFailed { ref table, ref message }) if table == "turn_nodes" && message.contains("out-of-scope")),
        "{invalid:?}"
    );
    let pool = SqlitePool::connect_with(SqliteConnectOptions::new().filename(&path)).await?;
    sqlx::query("UPDATE turn_node_contents SET content_id=7 WHERE ordinal=0")
        .execute(&pool)
        .await?;
    pool.close().await;
    let report = migrate_and_verify(source(), url, &mut progress).await?;
    assert!(!report.tables.contains_key("observation_event_contents"));
    assert!(!report.tables.contains_key("turn_node_contents"));
    let pg = sqlx::PgPool::connect(url).await?;
    let valid: bool = sqlx::query_scalar(
        "SELECT to_regclass('turn_node_contents') IS NULL
        AND array_send(n.content_ids)=array_send(ARRAY[7,4]::bigint[])
        AND n.payload=decode('00ff01','hex') AND n.is_checkpoint AND c.body=decode('00ff0000000000020000000000000001','hex') AND c.digest=$1 AND c.legacy_digest=decode('4891f7ef07d4eebbf571a6ac0a12f07be2e983317254cb14355e0388ab278ee1','hex')
        AND r.content_ids=ARRAY[4::bigint] AND r.tool_ids=ARRAY['tool-1'] AND r.tool_is_errors=ARRAY[false]
        FROM turn_nodes n JOIN observation_events r ON r.content_ids[1]=n.content_ids[2]
        JOIN contents c ON c.id=r.content_ids[1] WHERE n.node_pk=1 AND r.sequence=1",
    )
    .bind(stravia_db::baseline::content_digest(0, &[0, 255]).as_slice())
    .fetch_one(&pg)
    .await?;
    assert!(valid);
    assert!(verify_only(source(), url, &mut progress).await?.ok);
    assert!(matches!(
        migrate_and_verify(source(), url, &mut progress).await,
        Err(MigrationError::TargetNotEmpty)
    ));
    sqlx::query("UPDATE turn_nodes SET content_ids=ARRAY[4,7]::bigint[]")
        .execute(&pg)
        .await?;
    let failed = verify_only(source(), url, &mut progress).await;
    assert!(
        matches!(failed, Err(MigrationError::VerifyFailed { ref table, .. }) if table == "turn_nodes"),
        "{failed:?}"
    );
    pg.close().await;
    Ok(())
}

fn setup() -> Result<tempfile::TempDir> {
    let root = tempfile::tempdir()?;
    fs::create_dir(DataPaths::new(root.path()).database_dir())?;
    Ok(root)
}
fn hash(path: &Path) -> Result<String> {
    Ok(hex::encode(digest::digest(
        &digest::SHA256,
        &fs::read(path)?,
    )))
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
        &V1SqliteUpgrade,
        &Available(1),
        &mut Progress::new(&stop, |_| {}),
        || async { panic!("must not start PG") },
    )
    .await;
    assert!(
        matches!(result,Err(MigrationError::DiskSpace{required_bytes,available_bytes:1,..}) if required_bytes==(256<<20)+33)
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
                Ok((directory.to_owned(), (128 << 20) + 19))
            } else {
                Ok(("/".into(), (128 << 20) + 13))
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
        &V1SqliteUpgrade,
        &Split,
        &mut Progress::new(&stop, |_| {}),
        || async { panic!("must not start PG") },
    )
    .await;
    assert!(
        matches!(result,Err(MigrationError::DiskSpace{required_bytes,path,..}) if required_bytes==(128<<20)+20 && path.ends_with("pg-data"))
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

#[cfg(unix)]
#[test]
fn probe_refuses_linked_or_inaccessible_db_directory() -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let root = setup()?;
    let paths = DataPaths::new(root.path());
    let dir = paths.database_dir();
    fs::write(paths.database(), [])?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o000))?;
    let accessible = fs::symlink_metadata(paths.database()).is_ok();
    let result = detect_legacy_sqlite(root.path(), false);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    if !accessible {
        assert!(matches!(
            result,
            Err(MigrationError::Io(std::io::ErrorKind::PermissionDenied))
        ));
    }
    fs::rename(&dir, root.path().join("original"))?;
    symlink("original", dir)?;
    assert!(matches!(
        detect_legacy_sqlite(root.path(), false),
        Err(MigrationError::Unsupported { .. })
    ));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn system_space_uses_actual_device_even_on_tmpfs() -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    for dir in [Path::new("/"), Path::new("/dev/shm")] {
        if dir.try_exists()? {
            let (device, available) = SystemSpace.available(dir)?;
            assert_eq!(device, PathBuf::from(dir.metadata()?.dev().to_string()));
            let stats = rustix::fs::statvfs(dir)?;
            assert!(available <= stats.f_blocks * stats.f_frsize);
        }
    }
    Ok(())
}

#[tokio::test]
async fn ee_is_rejected_before_backup_or_upgrade() -> Result<()> {
    let root = setup()?;
    let db = DataPaths::new(root.path()).database();
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(&db)
            .create_if_missing(true),
    )
    .await?;
    sqlx::query("CREATE TABLE _stravia_ee_migrations(id INTEGER)")
        .execute(&pool)
        .await?;
    pool.close().await;
    let stop = AtomicBool::new(false);
    let result = run_seamless_upgrade(
        root.path(),
        TargetKind::Embedded,
        &V1SqliteUpgrade,
        &Available(u64::MAX),
        &mut Progress::new(&stop, |event| {
            assert_ne!(event.stage, MigrationStage::SqliteUpgrade)
        }),
        || async { panic!("PG should not start") },
    )
    .await;
    assert!(
        matches!(result,Err(MigrationError::Unsupported{message}) if message.contains("EE source"))
    );
    assert!(!root.path().join("stravia.db.v1.bak").try_exists()?);
    Ok(())
}

#[tokio::test]
async fn rollback_journal_recovers_before_backup_and_private_upgrade() -> Result<()> {
    let root = setup()?;
    let db = DataPaths::new(root.path()).database();
    legacy(&db).await?.close().await;
    let mut writer = sqlx::SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(&db)
            .journal_mode(SqliteJournalMode::Delete),
    )
    .await?;
    // 让脏页溢出到主文件。文件组在隔离目录中没有写锁，等同于写者异常退出后的热日志。
    sqlx::raw_sql("PRAGMA cache_size=5; BEGIN IMMEDIATE; UPDATE instance_window_counts SET cumulative=8; CREATE TABLE spill(data BLOB); INSERT INTO spill VALUES(zeroblob(2097152))").execute(&mut writer).await?;
    let journal = sqlite_sidecar(&db, "-journal");
    assert!(journal.metadata()?.len() > 512);
    let before = (hash(&db)?, hash(&journal)?);
    let stop = AtomicBool::new(false);
    let mut progress = Progress::new(&stop, |_| {});
    let recovered = archive_backup(root.path(), &db, &mut progress).await?;
    assert_ne!(recovered, before.0, "must not archive the dirty main file");
    assert_eq!(
        read_backup(&root.path().join("stravia.db.v1.bak")).await?,
        (111, 7)
    );
    let dir = tempfile::tempdir()?;
    let copy =
        prepare_isolated_sqlite_copy(&V1SqliteUpgrade, root.path(), dir.path(), &mut progress)
            .await?;
    assert_eq!(read_backup(&copy).await?, (112, 7));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(copy.metadata()?.permissions().mode() & 0o777, 0o600);
        assert_eq!(
            copy.parent()
                .expect("parent")
                .metadata()?
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
    assert_eq!(before, (hash(&db)?, hash(&journal)?));
    sqlx::query("ROLLBACK").execute(&mut writer).await?;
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
        &V1SqliteUpgrade,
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
    let backup = root.join("stravia.db.v1.bak");
    fs::copy(&db, &backup)?;
    let sha = hash(&backup)?;
    let now = Utc::now();
    let notice = |days| backup_retention_notice(root, now - TimeDelta::days(days), now);
    assert!(notice(13)?.is_none());
    assert_eq!(notice(14)?.expect("due").size_bytes, 8);
    let name = notice(15)?.expect("still due").backup_file;
    fs::write(&db, b"new")?;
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
        &V1SqliteUpgrade,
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
    fs::rename(paths.diagnostics(), root.join("reports"))?;
    fs::write(paths.diagnostics(), b"not a directory")?;
    let retry = run_seamless_upgrade(
        root,
        TargetKind::External,
        &V1SqliteUpgrade,
        &Available(u64::MAX),
        &mut Progress::new(&stop, |_| {}),
        || async { Ok("not-a-dsn-marker".into()) },
    )
    .await;
    assert!(
        matches!(retry, Err(MigrationError::DirtyData { .. })),
        "{retry:?}"
    );
    pool.close().await;
    Ok(())
}

async fn read_backup(file: &Path) -> Result<(i64, i64)> {
    let dir = tempfile::tempdir()?;
    let isolated = dir.path().join("isolated.db");
    fs::copy(file, &isolated)?;
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(&isolated)
            .immutable(true)
            .read_only(true),
    )
    .await?;
    let result=sqlx::query_as("SELECT (SELECT max(version) FROM _sqlx_migrations), (SELECT coalesce(max(cumulative),0) FROM instance_window_counts)").fetch_one(&pool).await?;
    pool.close().await;
    Ok(result)
}

#[tokio::test]
async fn standalone_backup_recovers_wal_and_refuses_wal_only_drift() -> Result<()> {
    let temp = setup()?;
    let root = temp.path();
    let db = DataPaths::new(root).database();
    let pool = legacy(&db).await?;
    let before = snapshot(&db)?;
    let stop = AtomicBool::new(false);
    let mut messages = Vec::new();
    let backup = root.join("stravia.db.v1.bak");
    let sha = archive_backup(
        root,
        &db,
        &mut Progress::new(&stop, |p| messages.push(p.message)),
    )
    .await?;
    let first = messages
        .iter()
        .position(|s| *s == "Archiving original SQLite file")
        .expect("archive progress");
    assert!(
        messages[first..]
            .iter()
            .all(|s| *s == "Archiving original SQLite file")
    );
    let mut progress = Progress::new(&stop, |_| {});
    assert_eq!(read_backup(&backup).await?, (111, 7));
    assert_eq!(snapshot(&db)?, before);
    assert_eq!(archive_backup(root, &db, &mut progress).await?, sha);
    sqlx::query("UPDATE instance_window_counts SET cumulative=8")
        .execute(&pool)
        .await?;
    let changed = snapshot(&db)?;
    assert_eq!(before[0], changed[0]);
    assert_ne!(before[1], changed[1]);
    assert!(matches!(
        archive_backup(root, &db, &mut progress).await,
        Err(MigrationError::Unsupported { .. })
    ));
    assert_eq!(snapshot(&db)?, changed);
    cleanup_stale_staging(root)?;
    assert_eq!(hash(&backup)?, sha);
    assert_eq!(snapshot(&db)?, changed);
    delete_backup_confirmed(root, "stravia.db.v1.bak")?;
    for suffix in ["", "-journal", "-shm", "-wal"] {
        assert!(!sqlite_sidecar(&backup, suffix).try_exists()?);
    }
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
    sqlx::raw_sql("INSERT INTO interaction_observations(id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at) VALUES ('parent','p','parent','r','x','completed',1706745599999,1706745599999),('child','p','parent','s','x','completed',1706745600000,1706745600000);
        INSERT INTO inference_run_observations(id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at) VALUES ('r','parent','openai','x','completed',0,1706745599999,1706745599999);
        WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<24)
        INSERT INTO inference_run_observations(id,interaction_id,parent_run_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at) SELECT 's'||i,'child','r','openai','x','completed',0,1706745600000,1706745600000 FROM n").execute(&pool).await?;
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
        &V1SqliteUpgrade,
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
        &V1SqliteUpgrade,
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
    assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM inference_run_observations c JOIN inference_run_observations p ON c.parent_run_id=p.id WHERE c.partition_day=p.partition_day+1").fetch_one(&target).await?,24);
    let count: i64 = sqlx::query_scalar("SELECT cumulative FROM instance_window_counts")
        .fetch_one(&target)
        .await?;
    assert_eq!(count, 7);
    target.close().await;
    assert_eq!(snapshot(&db)?, before);
    let backup = root.join(outcome.backup_file);
    assert_eq!(read_backup(&backup).await?, (111, 7));
    assert_eq!(hash(&backup)?, outcome.backup_sha256);
    for dir in stale {
        assert!(!dir.try_exists()?);
    }
    assert!(!partial.try_exists()?);
    assert!(unrelated.is_dir() && pg.join("18").is_dir());
    pool.close().await;
    Ok(())
}
