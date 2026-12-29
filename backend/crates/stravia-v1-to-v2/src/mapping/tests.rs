use super::*;
use crate::{MigrationSource, Progress, Source, Staging::Private, exec};
use sqlx::Connection;
use std::{
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};
use stravia_db::test_harness::LocalPg18Cluster;

#[tokio::test]
#[ignore = "requires isolated PG18"]
async fn large_folds_reject_orphans_without_quadratic_scans() -> Result<()> {
    let cluster = LocalPg18Cluster::start()?;
    let pool = sqlx::PgPool::connect(cluster.admin_url()).await?;
    let migrations = sqlx::migrate!("../stravia-core/migrations/postgres");
    stravia_core::migrations::run_postgres_migrator(&pool, &migrations, None).await?;
    let (mut source, _) = Source::open(MigrationSource::Postgres(cluster.admin_url())).await?;
    let mut db = Pg::connect(cluster.admin_url()).await?;
    let stop = AtomicBool::new(false);
    let mut progress = Progress::new(&stop, |_| {});
    for table in SAME.split_whitespace().chain(EXTRA.split_whitespace()) {
        source.stage(&mut db, table, &mut progress, Private).await?;
    }
    crate::preflight::constraints(&mut db, Private).await?;
    exec(
        &mut db,
        "INSERT INTO _stravia_v1_turn_nodes(node_pk) SELECT generate_series(1,30000)::text".into(),
    )
    .await?;
    let children = [
        "turn_node_payloads",
        "turn_node_retention",
        "turn_node_atomic_checkpoints",
    ];
    for child in children {
        exec(
            &mut db,
            format!("INSERT INTO _stravia_v1_{child}(node_pk) SELECT node_pk FROM _stravia_v1_turn_nodes"),
        )
        .await?;
        let sql = orphan_sql(child, "node_pk", "turn_nodes", "node_pk");
        let plan = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!("EXPLAIN {sql}")))
            .fetch_all(&mut db)
            .await?
            .join("\n");
        assert!(
            plan.contains("Hash Anti Join")
                || plan.contains("Merge Anti Join")
                || plan.contains("Index Scan")
                || plan.contains("Index Only Scan"),
            "{plan}"
        );
    }
    let mut tx = db.begin().await?;
    let start = Instant::now();
    prepare(&mut tx, &mut progress, Private, &mut source).await?;
    let elapsed = start.elapsed();
    eprintln!("30k turn nodes prepare: {elapsed:?}");
    assert!(elapsed < Duration::from_secs(2));
    tx.rollback().await?;
    for (child, dirty) in children.into_iter().zip(["'30001'", "NULL", "'01'"]) {
        let mut tx = db.begin().await?;
        exec(
            &mut tx,
            format!("INSERT INTO _stravia_v1_{child}(node_pk) VALUES ({dirty})"),
        )
        .await?;
        let err = prepare(&mut tx, &mut progress, Private, &mut source)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), format!("orphaned rows in {child}"));
        tx.rollback().await?;
    }
    Ok(())
}
