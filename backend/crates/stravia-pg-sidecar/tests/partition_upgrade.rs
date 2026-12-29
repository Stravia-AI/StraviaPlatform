//! 在真实嵌入式连接数与锁表预算下覆盖跨季历史库。
use anyhow::{Context, Result};
use sqlx::{SqlitePool, sqlite::SqliteConnectOptions};
use std::sync::atomic::AtomicBool;
use stravia_core::migrations::{V1SqliteUpgrade, run_sqlite_migrator};
use stravia_pg_sidecar::{PgSidecarSupervisor, ShutdownOutcome, stage_upgrade};
use stravia_v1_to_v2::{MigrationStage, Progress, orchestrator::SystemSpace};

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires STRAVIA_TEST_PG_BIN (PG18), creates 1800 partitions"]
async fn embedded_150_days() -> Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::create_dir(root.path().join("db"))?;
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(root.path().join("db/gateway.db"))
            .create_if_missing(true),
    )
    .await?;
    run_sqlite_migrator(
        &pool,
        &sqlx::migrate!("../stravia-core/migrations/sqlite"),
        None,
    )
    .await?;
    sqlx::raw_sql("WITH RECURSIVE days(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM days WHERE i<150)
        INSERT INTO interaction_observations(id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at)
        SELECT 'i'||i,'scope','i'||i,'run'||i,'route','completed',i*86400000,i*86400000 FROM days;
        INSERT INTO history_search_progress(interaction_id) SELECT id FROM interaction_observations;")
        .execute(&pool).await?;
    pool.close().await;
    let pg = PgSidecarSupervisor::new(
        root.path(),
        std::env::var_os("STRAVIA_TEST_PG_BIN").context("PG bin")?,
    );
    let stop = AtomicBool::new(false);
    let mut stages = Vec::new();
    let staged = stage_upgrade(
        &pg,
        &stop,
        &mut Progress::new(&stop, |e| {
            if stages.last() != Some(&e.stage) {
                stages.push(e.stage);
            }
        }),
        &V1SqliteUpgrade,
        &SystemSpace,
    )
    .await
    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    assert!(stages.windows(3).any(|s| s
        == [
            MigrationStage::Index,
            MigrationStage::ValidateFk,
            MigrationStage::Verify
        ]));
    staged.publish_and_start().await?;
    let endpoint = pg.try_socket_or_dsn().context("missing runtime endpoint")?;
    let db = sqlx::PgPool::connect(endpoint.expose_dsn()).await?;
    let counts: (i32,i32,i64,i64)=sqlx::query_as("SELECT current_setting('max_connections')::int,current_setting('max_locks_per_transaction')::int,
        (SELECT count(*) FROM interaction_observations),
        (SELECT count(*) FROM (SELECT inhparent FROM pg_inherits JOIN pg_class ON oid=inhparent WHERE relkind='p' GROUP BY inhparent HAVING count(*)>=150) parents)").fetch_one(&db).await?;
    assert!(sqlx::query_scalar::<_,bool>("SELECT current_setting('fsync')='on' AND current_setting('synchronous_commit')='on' AND current_setting('full_page_writes')='on' AND current_setting('wal_level')<>'minimal' AND current_setting('autovacuum')='on' AND current_setting('temp_buffers')<>'256MB' AND current_setting('checkpoint_timeout')='10min'
        AND NOT EXISTS (SELECT FROM pg_class WHERE relnamespace=quote_ident(current_schema())::regnamespace AND starts_with(relname,'_stravia_v1_'))
        AND NOT EXISTS (SELECT FROM pg_proc WHERE pronamespace=quote_ident(current_schema())::regnamespace AND starts_with(proname,'_stravia_v1_'))").fetch_one(&db).await?);
    db.close().await;
    assert_eq!(pg.shutdown().await?, ShutdownOutcome::Clean);
    assert_eq!(counts, (32, 256, 150, 12));
    Ok(())
}
