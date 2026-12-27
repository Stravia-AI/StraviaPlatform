//! ADR-0121：v1 同步触发器的历史结果必须完整迁移；v2 的迟到用量修订不能改写冻结账本。
use super::*;
use crate::storage::pg18::Pg18DomainStore;
use stravia_db::{DbPool, PartitionMaintenancePlan, PgPoolConfig, test_harness::LocalPg18Cluster};
use stravia_observation::pg18::rollup_worker::StatsRollupWorker;
use stravia_v1_to_v2::{MigrationSource, Progress, migrate_and_verify};

struct Snapshot {
    db: Database,
    pool: DbPool,
    stats: Pg18DomainStore,
    observation: ObservationStore,
    cluster: LocalPg18Cluster,
    _directory: tempfile::TempDir,
}

impl Snapshot {
    async fn migrate(source: &sqlx::SqlitePool) -> anyhow::Result<Self> {
        let directory = tempfile::tempdir()?;
        let file = directory.path().join("source.db");
        {
            #[expect(
                clippy::disallowed_methods,
                reason = "VACUUM INTO 生成迁移快照必须在事务外执行，且只读连接不能写出文件"
            )]
            let mut writer = source.acquire_write().await?;
            sqlx::query("VACUUM INTO ?")
                .bind(file.to_str().unwrap())
                .execute(&mut *writer)
                .await?;
        }
        let cluster = LocalPg18Cluster::start()?;
        migrate_and_verify(
            MigrationSource::Sqlite(&file, &crate::migrations::V1SqliteUpgrade),
            cluster.admin_url(),
            &mut Progress::new(&std::sync::atomic::AtomicBool::new(false), |_| {}),
        )
        .await?;
        let pool =
            DbPool::connect(PgPoolConfig::server(cluster.admin_url()).with_max_connections(1))
                .await?;
        let db = Database::Postgres(sqlx::PgPool::from_native(pool.primary().clone()));
        let stats = Pg18DomainStore::new(pool.clone());
        let observation = db.observation(directory.path())?;
        Ok(Self {
            db,
            pool,
            stats,
            observation,
            cluster,
            _directory: directory,
        })
    }

    async fn close(self) {
        self.pool.close().await;
        self.cluster.stop();
    }

    async fn settlement(&self) -> anyhow::Result<()> {
        let mut spec = PartitionMaintenancePlan::ce_default()
            .monthly_specs
            .into_iter()
            .find(|spec| spec.parent_table == "billing_entries")
            .unwrap();
        spec.lookahead_units = 0;
        self.pool
            .partition_maintainer()
            .ensure_monthly_partitions(&spec, chrono::DateTime::UNIX_EPOCH)
            .await?;
        let db = &self.db;
        let spend = db.scalar(KEY_SPEND).await?;
        let selected = window(BATCH, BATCH + QUARTER);
        let before = self
            .stats
            .stats_overview(selected, StatsFilter::All)
            .await?;
        persist_and_check_revisions(&self.observation).await?;
        assert_eq!(db.scalar(KEY_SPEND).await? - spend, 80);
        assert_eq!(db.scalar("SELECT count(*) FROM billing_entries").await?, 2);
        assert_eq!(
            db.scalar(
                "SELECT count(*) FROM stats_rollup_outbox WHERE payload->>'input_tokens'='10' AND payload->>'output_tokens'='7'"
            )
            .await?,
            2
        );
        let worker = StatsRollupWorker::new(self.pool.clone());
        // 两个汇总桶与出队同事务；即使后一个桶写失败也不能丢增量或重复扣款。
        for table in ["usage_rollups_15m", "model_rollups_15m"] {
            db.install_fault(table, "INSERT").await?;
            assert!(worker.fold_once().await.is_err());
            db.remove_fault(table).await?;
            assert_eq!(
                db.scalar("SELECT count(*) FROM stats_rollup_outbox")
                    .await?,
                2
            );
            assert_eq!(
                self.stats
                    .stats_overview(selected, StatsFilter::All)
                    .await?
                    .total_output_tokens,
                before.total_output_tokens
            );
        }
        assert_eq!(worker.fold_once().await?, 2);
        assert_eq!(worker.fold_once().await?, 0);
        let after = self
            .stats
            .stats_overview(selected, StatsFilter::All)
            .await?;
        assert_eq!(after.total_input_tokens, Some(20));
        assert_eq!(after.total_output_tokens, Some(14));
        assert_eq!(
            after.upstream_request_count,
            before.upstream_request_count + 2
        );
        assert_eq!(after.money.billing_usd_unconverted_nanos, 80);
        assert_eq!(after.money.cost_usd_unconverted_nanos, 200);
        assert_eq!(db.scalar(KEY_SPEND).await? - spend, 80);
        Ok(())
    }
}

pub(super) async fn exercise() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let source = crate::test_support::migrated_sqlite_file_pool(directory.path()).await?;
    let db = Database::Sqlite(source.clone());
    let storage = SqliteStorage::from_pool(source.clone());
    let stats = storage.usage_stats();
    let observation = db.observation(directory.path())?;

    cross_quarter_and_weighted_metrics(&db, stats).await?;
    let pg = Snapshot::migrate(&source).await?;
    assert_weighted_metrics(&pg.stats).await?;
    expire_completed(&pg.db, &pg.stats, &pg.observation).await?;
    pg.close().await;
    expire_completed(&db, stats, &observation).await?;
    legacy_failed_clear(&db, stats, &observation).await?;

    seed_retention_batches(&db).await?;
    let pg = Snapshot::migrate(&source).await?;
    retention_across_batches(&pg.db, &pg.stats, &pg.observation).await?;
    pg.close().await;
    retention_across_batches(&db, stats, &observation).await?;
    seed_atomic_retention(&db).await?;
    let pg = Snapshot::migrate(&source).await?;
    failed_parent_delete_restores_children_and_usage(&pg.db, &pg.stats, &pg.observation).await?;
    pg.close().await;
    failed_parent_delete_restores_children_and_usage(&db, stats, &observation).await?;

    let spend = seed_ordered_batches(&db, stats).await?;
    let pg = Snapshot::migrate(&source).await?;
    pg.settlement().await?;
    admission_follow_ups_commit_with_the_admission(&pg.db, &pg.observation).await?;
    pg.close().await;
    persist_and_check_revisions(&observation).await?;
    assert_batch_rollup(&db, stats, spend).await?;
    // 在同一 Key 的项目历史产生额外扣款之前，单独核对迁移后的累计消费。
    let pg = Snapshot::migrate(&source).await?;
    assert_batch_rollup(&pg.db, &pg.stats, spend).await?;
    pg.close().await;

    seed_project_history(&db).await?;
    db.seed("malformed-block", BATCH, BATCH, 1000, 20, 0)
        .await?;
    let pg = Snapshot::migrate(&source).await?;
    malformed_block_id_fails_the_write(&pg.db, &pg.observation).await?;
    project_key_history(&pg.stats, &pg.observation).await?;
    pg.close().await;
    source.close().await;
    Ok(())
}
