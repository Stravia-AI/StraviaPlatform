//! 合成离线 SQLite → 嵌入式 PG18，计时含备份、建库、复核、干净停机与发布。
use anyhow::Result;
use sqlx::{SqlitePool, sqlite::SqliteConnectOptions};
use std::{sync::atomic::AtomicBool, time::Instant};
use stravia_core::migrations::{V1SqliteUpgrade, run_sqlite_migrator};
use stravia_pg_sidecar::{PgSidecarSupervisor, stage_upgrade};
use stravia_v1_to_v2::{Progress, orchestrator::SystemSpace};

#[tokio::test(flavor = "multi_thread")]
#[ignore = "synthetic throughput; requires STRAVIA_TEST_PG_BIN"]
async fn synthetic_import() -> Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::create_dir(root.path().join("db"))?;
    let path = root.path().join("db/gateway.db");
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
    sqlx::raw_sql("INSERT INTO content_scopes VALUES(1,'scope');
 INSERT INTO interaction_observations(id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at) VALUES('i','scope','i','run','route','completed',0,0);
 INSERT INTO history_search_progress(interaction_id) VALUES('i');
 WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<20000) INSERT INTO history_search_segments SELECT i,'i','scope','i',i,0,1,0,0,500 FROM n;").execute(&pool).await?;
    let words = (0..100).map(|i| format!("word{i} ")).collect::<String>();
    sqlx::query("INSERT INTO history_search_segments_fts(rowid,tokens) SELECT id,?||id FROM history_search_segments").bind(words).execute(&pool).await?;
    let raw: Vec<u8> = sqlx::query_scalar("SELECT randomblob(512)")
        .fetch_one(&pool)
        .await?;
    let body = zstd::encode_all(raw.repeat(3).as_slice(), 1)?;
    sqlx::query("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<100000) INSERT INTO contents SELECT i,1,randomblob(32),1,1536,? FROM n").bind(body).execute(&pool).await?;
    pool.close().await;
    let pg = PgSidecarSupervisor::new(
        root.path(),
        std::env::var_os("STRAVIA_TEST_PG_BIN").expect("PG bin"),
    );
    let stop = AtomicBool::new(false);
    let start = Instant::now();
    let staged = stage_upgrade(
        &pg,
        &stop,
        &mut Progress::new(&stop, |e| {
            eprintln!(
                "{:?} {:?} {} {}",
                start.elapsed(),
                e.stage,
                e.completed,
                e.message
            )
        }),
        &V1SqliteUpgrade,
        &SystemSpace,
    )
    .await
    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    staged.publish_stopped(&stop).await?;
    assert!(pg.completed_at()?.is_some());
    assert_eq!(
        path.metadata()?.len(),
        root.path().join("stravia.db.v1.bak").metadata()?.len()
    );
    let wal_bytes = std::fs::read_dir(root.path().join("pg-data/18/pg_wal"))?
        .map(|entry| {
            entry
                .and_then(|e| e.metadata())
                .map(|m| if m.is_file() { m.len() } else { 0 })
        })
        .sum::<std::io::Result<u64>>()?;
    eprintln!(
        "{} bytes {:?}, pg_wal={wal_bytes} bytes",
        path.metadata()?.len(),
        start.elapsed()
    );
    Ok(())
}
