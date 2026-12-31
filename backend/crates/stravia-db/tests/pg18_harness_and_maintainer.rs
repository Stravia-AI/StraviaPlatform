//! PR-1.2a PostgreSQL 18.7 实测集成测试：
//! - 3 层测试夹具（`TemplateDb` / `IsolatedTestDb` / `RollbackTestTx` + `LocalPg18Cluster`）
//! - `PartitionMaintainer` 后台运行器、`ReplicaLease` 互斥单活、`clean_gin_pending_lists` 叶子索引、
//!   新建子分区 `SET STATISTICS 1000` + `ANALYZE`、`CE_MONTHLY_DETACH_ORDER`、`dry_run` 与扩展规格注入
//! - `PgNotifyHub` 停机先释放广播通道 + 统一 `ListenStatus::QueuedForReconnect` 重连语义
//! - `CeProjectView::get_project_in_tx` 同事务 `FOR SHARE` 锁行语义

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{NaiveDate, TimeZone, Utc};
use sqlx_pg as sqlx;
use stravia_db::partition_maintainer::{
    CE_GIN_PARTITION_TABLES, CE_MONTHLY_DETACH_ORDER, CE_MONTHLY_PARTITION_TABLES,
    LeaderRunOutcome, PartitionMaintainerConfig, PartitionMaintenancePlan,
};
use stravia_db::test_harness::TemplateDb;
use stravia_db::{ListenStatus, PgNotifyHub, PgNotifySignal};
use stravia_runtime_contract::db::{DbValue, ExtensionTx};
use stravia_runtime_contract::replica_lease::{
    ReplicaLease, ReplicaLeaseRegistration, ReplicaRole,
};
use stravia_runtime_contract::schema_extension::{PartitionSpec, PartitionTimeUnit};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;

#[tokio::test]
#[ignore = "requires local PG 18 binary (STRAVIA_TEST_PG_BIN / PATH) or STRAVIA_TEST_PG18_URL"]
async fn pg18_billing_detach_guards() {
    let template = TemplateDb::shared(&[]).await.unwrap();
    let db = template.clone_isolated().await.unwrap();
    let maintainer = db.pool().partition_maintainer();
    for parent in [
        "billing_entries",
        "audit_events",
        "usage_rollups_15m",
        "model_rollups_15m",
    ] {
        let child = format!("{parent}_p202601");
        for result in [
            maintainer
                .detach_and_drop_partition_concurrently(parent, &child)
                .await,
            maintainer.finalize_pending_detach(parent, &child).await,
        ] {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("protected partition parent")
            );
        }
    }
    let day = NaiveDate::from_ymd_opt(2025, 1, 31).unwrap();
    for spec in stravia_db::CE_DAILY_PARTITION_SPECS {
        maintainer
            .ensure_daily_partitions(spec, day, day)
            .await
            .unwrap();
    }
    let spec = PartitionMaintenancePlan::ce_default()
        .daily_specs
        .into_iter()
        .find(|s| s.parent_table == "observation_events")
        .unwrap();
    let child = "observation_events_p20250131";
    let pool = db.pool().primary();
    sqlx::query("INSERT INTO stats_rollup_outbox(source_kind,source_id,bucket_start,payload) VALUES (3,'attempt','2025-01-31 23:45:00+00','{}')").execute(pool).await.unwrap();
    assert!(
        maintainer
            .detach_and_drop_partition_concurrently(spec.parent_table, child)
            .await
            .unwrap_err()
            .to_string()
            .contains("pending rollup outbox")
    );
    assert!(
        maintainer
            .drop_history_day(
                day,
                day.succ_opt()
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap()
                    .and_utc(),
                std::time::Duration::from_secs(1)
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("pending rollup outbox")
    );
    sqlx::query("UPDATE stats_rollup_outbox SET dead=true WHERE source_id='attempt'")
        .execute(pool)
        .await
        .unwrap();
    maintainer
        .detach_and_drop_partition_concurrently(spec.parent_table, child)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires local PG 18 binary (STRAVIA_TEST_PG_BIN / PATH) or STRAVIA_TEST_PG18_URL"]
async fn partition_maintenance_survives_closed_primary() {
    let template = TemplateDb::shared(&[]).await.expect("create TemplateDb");
    let url = template.admin_url();
    let sep = if url.contains('?') { '&' } else { '?' };
    let config = stravia_db::PgPoolConfig::server(url)
        .with_direct_url(format!("{url}{sep}connect_timeout=5"));
    let pool = stravia_db::DbPool::connect(config).await.unwrap();
    assert!(pool.has_dedicated_direct_pool());
    pool.primary().close().await;
    let maintainer = pool.partition_maintainer();
    maintainer.list_child_partitions("pg_class").await.unwrap();
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires local PG 18 binary (STRAVIA_TEST_PG_BIN / PATH) or STRAVIA_TEST_PG18_URL"]
async fn pg18_three_layer_harness_speed_and_isolation() {
    // Layer 1: 同一 schema_hash 在进程内仅初始化 1 次模板库。
    let t0 = Instant::now();
    let tpl1 = TemplateDb::shared(&[])
        .await
        .expect("create Layer 1 TemplateDb");
    let first_seed_ms = t0.elapsed().as_millis();

    let t1 = Instant::now();
    let tpl2 = TemplateDb::shared(&[])
        .await
        .expect("reuse cached TemplateDb");
    let cache_hit_ms = t1.elapsed().as_millis();

    assert!(Arc::ptr_eq(&tpl1, &tpl2), "同进程必须复用模板句柄");
    assert_eq!(tpl1.template_name(), tpl2.template_name());
    assert_eq!(tpl1.schema_hash(), tpl2.schema_hash());
    assert!(
        cache_hit_ms < 50,
        "cached TemplateDb lookup should be near-instant, got {cache_hit_ms}ms (first seed {first_seed_ms}ms)"
    );

    // Layer 2: 瞬时克隆两个独立库，验证并发隔离与速度。
    let clone_start = Instant::now();
    let iso_a = tpl1.clone_isolated().await.expect("clone iso_a");
    let clone_a_ms = clone_start.elapsed().as_millis();
    let iso_b = tpl1.clone_isolated().await.expect("clone iso_b");
    assert_ne!(iso_a.database_name(), iso_b.database_name());
    assert!(
        clone_a_ms < 5_000,
        "FILE_COPY template clone should be fast, got {clone_a_ms}ms"
    );

    if std::env::var("STRAVIA_TEST_PG18_TEMPLATE_CACHE").as_deref() == Ok("1")
        && std::env::var("STRAVIA_TEST_PG18_URL").is_ok_and(|url| !url.trim().is_empty())
    {
        let allows_connections: bool =
            sqlx::query_scalar("SELECT datallowconn FROM pg_database WHERE datname = $1")
                .bind(tpl1.template_name())
                .fetch_one(iso_a.pool().primary())
                .await
                .expect("inspect shared template");
        assert!(!allows_connections, "共享模板禁止跨进程直连写入");
    }

    // 验证 iso_a 使用了 builtin C.UTF-8。
    let caps = iso_a.pool().capabilities().await.expect("probe iso_a caps");
    assert_eq!(caps.locale_provider, "builtin");
    assert!(caps.meets_pg18_baseline());

    // 在 iso_a 写入项目，验证 iso_b 完全不可见（真实库级隔离）。
    sqlx::query("INSERT INTO projects (id, name) VALUES ('pr_only_a', 'Only In A')")
        .execute(iso_a.pool().primary())
        .await
        .expect("insert project into iso_a");

    let in_b: Option<String> = sqlx::query_scalar("SELECT id FROM projects WHERE id = 'pr_only_a'")
        .fetch_optional(iso_b.pool().primary())
        .await
        .expect("query iso_b");
    assert!(in_b.is_none(), "write in iso_a must not leak into iso_b");

    // Layer 3: RollbackTestTx 单连接写入后回滚，状态零泄漏。
    let mut rb_tx = iso_b
        .begin_rollback_tx()
        .await
        .expect("begin Layer 3 rollback tx");
    rb_tx
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, $2)",
            &[DbValue::text("pr_rollback_1"), DbValue::text("Transient")],
        )
        .await
        .expect("insert inside rollback tx");
    let visible_inside = rb_tx
        .fetch_optional(
            "SELECT name FROM projects WHERE id = $1",
            &[DbValue::text("pr_rollback_1")],
        )
        .await
        .expect("read inside rollback tx")
        .expect("row must be visible inside tx");
    assert_eq!(visible_inside.get_str("name").expect("name"), "Transient");
    rb_tx.rollback().await.expect("explicit rollback");

    let after_rb: Option<String> =
        sqlx::query_scalar("SELECT id FROM projects WHERE id = 'pr_rollback_1'")
            .fetch_optional(iso_b.pool().primary())
            .await
            .expect("query after rollback");
    assert!(after_rb.is_none(), "RollbackTestTx must leave zero rows");

    // 验证带 extra_sql 的模板库支持自定义扩展 DDL（使用本测试独享 DDL，消除与并行测试共享 `&[]` 模板的竞态）。
    const EXT_MARKER_SQL: &str = "CREATE TABLE _test_harness_ext_marker (id INTEGER PRIMARY KEY);";
    let ext_tpl = TemplateDb::shared(&[EXT_MARKER_SQL])
        .await
        .expect("create extended TemplateDb");
    let ext_tpl2 = TemplateDb::shared(&[EXT_MARKER_SQL])
        .await
        .expect("reuse extended TemplateDb");
    assert_eq!(ext_tpl.template_name(), ext_tpl2.template_name());
    assert_ne!(ext_tpl.template_name(), tpl1.template_name());
    let ext_iso = ext_tpl.clone_isolated().await.expect("clone ext_iso");
    sqlx::query("INSERT INTO _test_harness_ext_marker (id) VALUES (42)")
        .execute(ext_iso.pool().primary())
        .await
        .expect("write into extra_sql table");

    // 显式清理并验证数据库被彻底移除。
    let dropped_name = iso_a.database_name().to_owned();
    iso_a.cleanup().await.expect("cleanup iso_a");
    let still_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_database WHERE datname = $1)")
            .bind(&dropped_name)
            .fetch_one(iso_b.pool().direct())
            .await
            .expect("check dropped db");
    assert!(!still_exists, "cleaned up isolated db must be dropped");

    iso_b.cleanup().await.expect("cleanup iso_b");
    ext_iso.cleanup().await.expect("cleanup ext_iso");

    // 共享 `&[]` 模板：仍有并行持有者 tpl2 时必然返回 Ok(false) 且模板仍可克隆；
    // 释放 tpl2 时不强断 Ok(true)，避免同进程并行测试仍持有共享 `&[]` 模板造成偶发误报。
    let dropped_early = tpl1
        .drop_template()
        .await
        .expect("drop tpl1 while tpl2 held");
    assert!(
        !dropped_early,
        "drop_template must not drop shared template while another Arc<TemplateDb> holder exists"
    );
    let iso_after_early = tpl2
        .clone_isolated()
        .await
        .expect("tpl2 must remain cloneable after sibling dropped its handle");
    iso_after_early
        .cleanup()
        .await
        .expect("cleanup iso_after_early");
    let _ = tpl2.drop_template().await.expect("drop tpl2 handle");

    // 独享扩展模板：严格验证引用计数保护（早释放返回 Ok(false) 且仍可克隆）与最后持有者删库（Ok(true)）。
    let ext_dropped_early = ext_tpl
        .drop_template()
        .await
        .expect("drop ext_tpl while ext_tpl2 held");
    assert!(
        !ext_dropped_early,
        "drop_template must not drop extended template while ext_tpl2 is held"
    );
    let ext_iso_after_early = ext_tpl2
        .clone_isolated()
        .await
        .expect("ext_tpl2 must remain cloneable after sibling dropped its handle");
    ext_iso_after_early
        .cleanup()
        .await
        .expect("cleanup ext_iso_after_early");
    let ext_dropped_last = ext_tpl2
        .drop_template()
        .await
        .expect("drop last ext_tpl2 handle");
    assert!(
        ext_dropped_last,
        "final drop_template handle on exclusive extended template must drop the template database"
    );

    eprintln!(
        "[harness-bench] template_seed_ms={first_seed_ms}, cache_hit_ms={cache_hit_ms}, clone_ms={clone_a_ms}"
    );
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL 18"]
async fn pg18_partition_maintainer_preserves_same_day_foreign_keys() {
    let tpl = TemplateDb::shared(&[]).await.unwrap();
    let db = tpl.clone_isolated().await.unwrap();
    let pool = db.pool();
    let maintainer = pool.partition_maintainer();
    let today = Utc::now().date_naive();
    let future = today + chrono::Days::new(60);
    let history = today - chrono::Days::new(60);
    for spec in stravia_db::CE_DAILY_PARTITION_SPECS {
        maintainer
            .ensure_daily_partitions(spec, future, future)
            .await
            .unwrap();
        maintainer
            .ensure_import_partitions(spec, &[history])
            .await
            .unwrap();
    }
    // 迁移、滚动预建和 v1 离线补建必须得到完全相同的列、目标和级联行为。
    const EDGES: &str =
        "SELECT p.relname::text, q.relname::text, replace(pg_get_constraintdef(k.oid), $1, '')
         FROM pg_constraint k JOIN pg_inherits i ON i.inhrelid=k.conrelid
         JOIN pg_inherits j ON j.inhrelid=k.confrelid
         JOIN pg_class p ON p.oid=i.inhparent JOIN pg_class q ON q.oid=j.inhparent
         WHERE k.contype='f' AND k.convalidated AND k.confdeltype='c' AND k.conparentid=0
           AND k.conrelid=to_regclass(p.relname||$1) AND k.confrelid=to_regclass(q.relname||$1)
         ORDER BY 1,2,3";
    let edges = |day: NaiveDate| {
        sqlx::query_as::<_, (String, String, String)>(EDGES)
            .bind(format!("_p{}", day.format("%Y%m%d")))
            .fetch_all(pool.direct())
    };
    let migrated = edges(today).await.unwrap();
    assert_eq!(migrated.len(), 16);
    assert_eq!(edges(future).await.unwrap(), migrated);
    assert_eq!(edges(history).await.unwrap(), migrated);
    // 旧维护器留下无 FK 的现有表，IF NOT EXISTS 不得将其视为预建成功。
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "ALTER TABLE observation_events_p{} DROP CONSTRAINT fk_obs_run_id",
        future.format("%Y%m%d")
    )))
    .execute(pool.direct())
    .await
    .unwrap();
    let events = stravia_db::CE_DAILY_PARTITION_SPECS
        .iter()
        .find(|s| s.parent_table == "observation_events")
        .unwrap();
    let error = maintainer
        .ensure_daily_partitions(events, future, future)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("missing validated observation FK"),
        "{error}"
    );
    let error = sqlx::query("INSERT INTO observation_events(partition_day,interaction_id,occurred_at,kind) VALUES($1,'missing',now(),'meta')")
        .bind(history).execute(pool.primary()).await.unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("23503")
    );
    db.cleanup().await.unwrap();
}

#[tokio::test]
#[ignore = "requires local PG 18 binary (STRAVIA_TEST_PG_BIN / PATH) or STRAVIA_TEST_PG18_URL"]
async fn pg18_partition_maintainer_gin_stats_monthly_and_leader_exclusivity() {
    let tpl = TemplateDb::shared(&[]).await.expect("create TemplateDb");
    let iso = tpl.clone_isolated().await.expect("clone isolated db");
    let pool = iso.pool();
    let maintainer = pool.partition_maintainer();

    // 1. 验证 PG 18.7 对分区父表虚拟 GIN 索引直接调 gin_clean_pending_list 必然报错，
    //    而 PartitionMaintainer::clean_gin_pending_lists 经 pg_inherits 定位叶子索引全部成功！
    let virtual_err = sqlx::query_scalar::<_, i64>(
        "SELECT gin_clean_pending_list('idx_history_search_interactions_tokens'::regclass)",
    )
    .fetch_one(pool.direct())
    .await
    .expect_err(
        "calling gin_clean_pending_list on partitioned parent GIN index must fail in PG 18",
    );
    assert!(
        virtual_err.to_string().contains("GIN") || virtual_err.to_string().contains("gin"),
        "unexpected error for parent virtual GIN index: {virtual_err}"
    );

    // 写入当日交互与全文检索样本行以填充叶子 GIN pending list。
    let today = Utc::now().date_naive();
    sqlx::query(
        "INSERT INTO interaction_observations \
             (partition_day, id, principal, api_key_id, project_id, root_id, root_run_id, \
              first_route_id, status, started_at, last_active_at) \
         VALUES \
             ($1, 'io_gin_1', 'api-key:ak_gin', 'ak_gin', 'default', 'root_gin_1', 'run_gin_1', \
              'route_gin_1', 'completed', now(), now())",
    )
    .bind(today)
    .execute(pool.primary())
    .await
    .expect("seed interaction_observations");

    sqlx::query(
        "INSERT INTO history_search_interactions \
             (partition_day, interaction_id, principal, root_id, occurred_at, \
              last_event_sequence, last_commit_xid, merged_tokens) \
         VALUES \
             ($1, 'io_gin_1', 'api-key:ak_gin', 'root_gin_1', now(), \
              1, pg_current_xact_id(), to_tsvector('simple', 'stravia pg18 gin pending cleanup'))",
    )
    .bind(today)
    .execute(pool.primary())
    .await
    .expect("seed history_search_interactions");

    sqlx::query(
        "INSERT INTO history_search_segments \
             (partition_day, interaction_id, principal, root_id, event_sequence, segment_ordinal, \
              role_weight, occurred_at, byte_start, byte_end, tokens) \
         VALUES \
             ($1, 'io_gin_1', 'api-key:ak_gin', 'root_gin_1', 1, 0, \
              1, now(), 0, 24, to_tsvector('simple', 'leaf partition gin index'))",
    )
    .bind(today)
    .execute(pool.primary())
    .await
    .expect("seed history_search_segments");

    let leaf_indexes = maintainer
        .list_leaf_gin_indexes("history_search_interactions")
        .await
        .expect("list leaf GIN indexes");
    assert!(
        !leaf_indexes.is_empty(),
        "must discover leaf GIN indexes for history_search_interactions"
    );
    assert!(
        leaf_indexes
            .iter()
            .all(|name| !name.ends_with("idx_history_search_interactions_tokens")),
        "leaf GIN index list must not include parent virtual index: {leaf_indexes:?}"
    );

    let gin_report = maintainer
        .clean_gin_pending_lists(CE_GIN_PARTITION_TABLES)
        .await
        .expect("clean_gin_pending_lists must succeed on leaf GIN indexes");
    assert!(
        gin_report.cleaned_indexes.len() >= 18,
        "expected >= 18 leaf GIN indexes across 9 days x 2 tables, got {}",
        gin_report.cleaned_indexes.len()
    );

    // 2. 验证新建子分区自动补发 SET STATISTICS 1000 并执行 ANALYZE。
    let future_day = NaiveDate::from_ymd_opt(2033, 4, 10).expect("future_day");
    let io_spec = stravia_db::CE_DAILY_PARTITION_SPECS
        .iter()
        .find(|s| s.parent_table == "interaction_observations")
        .expect("interaction_observations spec");
    maintainer
        .ensure_daily_partitions(io_spec, future_day, future_day)
        .await
        .expect("ensure future daily partition");

    let stat_target: i16 = sqlx::query_scalar(
        "SELECT attstattarget \
         FROM pg_attribute \
         WHERE attrelid = 'interaction_observations_p20330410'::regclass \
           AND attname = 'project_id'",
    )
    .fetch_one(pool.direct())
    .await
    .expect("query attstattarget");
    assert_eq!(stat_target, 1000);

    // 统计收集器异步刷新，短暂轮询确认 ANALYZE 已落账。
    let mut analyzed = false;
    for _ in 0..20 {
        let has_analyze: bool = sqlx::query_scalar(
            "SELECT last_analyze IS NOT NULL \
             FROM pg_stat_all_tables \
             WHERE relname = 'interaction_observations_p20330410'",
        )
        .fetch_one(pool.direct())
        .await
        .expect("query pg_stat_all_tables.last_analyze");
        if has_analyze {
            analyzed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        analyzed,
        "newly created partition must have ANALYZE executed automatically"
    );
    maintainer
        .detach_and_drop_partition_concurrently(
            "interaction_observations",
            "interaction_observations_p20330410",
        )
        .await
        .expect("cleanup future daily test partition");

    // 3. 验证月分区过期按 CE_MONTHLY_DETACH_ORDER 逆向 FK 顺序卸载 + dry_run + 不自动卸载 retention=None 的表。
    let old_month = Utc
        .with_ymd_and_hms(2020, 1, 1, 0, 0, 0)
        .single()
        .expect("2020-01");
    for spec in CE_MONTHLY_PARTITION_TABLES {
        let single_month_spec = PartitionSpec {
            lookahead_units: 0,
            ..*spec
        };
        maintainer
            .ensure_monthly_partitions(&single_month_spec, old_month)
            .await
            .expect("seed 2020-01 monthly partitions");
    }

    // 构造 worker_telemetry_buckets -> worker_telemetry_gpu_buckets 真实父子外键行，验证必须子先于父卸载。
    sqlx::query(
        "INSERT INTO workers (id, deployment_mode, name, admin_state) \
         VALUES ('wk_pm_1', 'remote', 'Worker PM', 'active')",
    )
    .execute(pool.primary())
    .await
    .expect("seed worker");
    sqlx::query(
        "INSERT INTO worker_telemetry_buckets (worker_id, bucket_start, sample_count) \
         VALUES ('wk_pm_1', $1, 1)",
    )
    .bind(old_month)
    .execute(pool.primary())
    .await
    .expect("seed old telemetry bucket");
    sqlx::query(
        "INSERT INTO worker_telemetry_gpu_buckets (worker_id, bucket_start, device_id) \
         VALUES ('wk_pm_1', $1, 'gpu-0')",
    )
    .bind(old_month)
    .execute(pool.primary())
    .await
    .expect("seed old telemetry gpu bucket");

    sqlx::raw_sql(
        "INSERT INTO providers(id,name,protocol,base_url,api_key) VALUES ('pm_p','pm','openai','https://example.invalid','');
         INSERT INTO provider_allowance_samples(provider_id,sampled_at,allowance_key) VALUES ('pm_p','2020-01-01','k');
         INSERT INTO provider_allowance_samples_v2(provider_id,account_identity,raw_item_key,item_kind,item_state,event_kind,sampled_at,is_heartbeat)
         VALUES ('pm_p','a','r','k','s','e','2020-01-01',false);",
    ).execute(pool.primary()).await.unwrap();
    // 删除和级联必须在同一个事务内；回滚后让实际维护器卸载有数据的叶子。
    let mut deletion = pool.primary().begin().await.unwrap();
    sqlx::raw_sql("DELETE FROM providers WHERE id='pm_p'; DELETE FROM workers WHERE id='wk_pm_1';")
        .execute(&mut *deletion)
        .await
        .unwrap();
    let remaining: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM provider_allowance_samples WHERE provider_id='pm_p'
                       UNION ALL SELECT FROM provider_allowance_samples_v2 WHERE provider_id='pm_p'
                       UNION ALL SELECT FROM worker_telemetry_buckets WHERE worker_id='wk_pm_1'
                       UNION ALL SELECT FROM worker_telemetry_gpu_buckets WHERE worker_id='wk_pm_1')",
    ).fetch_one(&mut *deletion).await.unwrap();
    assert!(!remaining);
    deletion.rollback().await.unwrap();

    // dry_run 必须前置校验 PartitionSpec，不能演练放过非法规格。
    let bad_dry_plan = PartitionMaintenancePlan::empty()
        .with_extra_specs(&[PartitionSpec::daily(
            "interaction_observations",
            "partition_day",
            1,
            None,
            "fillfactor = 90; DROP TABLE projects",
        )])
        .with_dry_run(true);
    assert!(
        maintainer
            .run_maintenance_cycle(&bad_dry_plan, Utc::now())
            .await
            .is_err(),
        "dry_run must validate PartitionSpec before planning"
    );

    // dry_run=true 不得真正卸载 2020-01 分区，但须报告计划卸载清单，且 ensured_partitions 与实跑口径一致。
    let dry_plan = PartitionMaintenancePlan::ce_default().with_dry_run(true);
    let dry_report = maintainer
        .run_maintenance_cycle(&dry_plan, Utc::now())
        .await
        .expect("run dry_run cycle");
    assert!(dry_report.dry_run);
    assert!(
        !dry_report.ensured_partitions.is_empty(),
        "dry_run ensured_partitions must align with real run target window"
    );
    assert!(
        dry_report
            .detached_partitions
            .contains(&"worker_telemetry_gpu_buckets_p202001".to_owned())
    );
    assert!(
        dry_report
            .detached_partitions
            .contains(&"worker_telemetry_buckets_p202001".to_owned())
    );
    assert!(
        !dry_report
            .detached_partitions
            .contains(&"billing_entries_p202001".to_owned()),
        "retention=None table billing_entries must never be auto-detached"
    );
    assert!(
        !dry_report
            .detached_partitions
            .contains(&"audit_events_p202001".to_owned()),
        "retention=None table audit_events must never be auto-detached"
    );

    // 真实执行：验证按 CE_MONTHLY_DETACH_ORDER 先卸载 gpu_buckets 再卸载 buckets，且不碰 billing_entries/audit_events。
    let real_plan = PartitionMaintenancePlan::ce_default();
    let real_report = maintainer
        .run_maintenance_cycle(&real_plan, Utc::now())
        .await
        .expect("run real maintenance cycle");
    assert_eq!(
        dry_report.ensured_partitions, real_report.ensured_partitions,
        "dry_run and real run must report the exact same ensured_partitions window"
    );
    let gpu_pos = real_report
        .detached_partitions
        .iter()
        .position(|p| p == "worker_telemetry_gpu_buckets_p202001")
        .expect("gpu 2020-01 detached");
    let bucket_pos = real_report
        .detached_partitions
        .iter()
        .position(|p| p == "worker_telemetry_buckets_p202001")
        .expect("bucket 2020-01 detached");
    assert!(
        gpu_pos < bucket_pos,
        "CE_MONTHLY_DETACH_ORDER must detach child gpu_buckets before parent buckets: {:?}",
        CE_MONTHLY_DETACH_ORDER
    );
    assert!(
        maintainer
            .list_child_partitions("billing_entries")
            .await
            .expect("list billing_entries")
            .contains(&"billing_entries_p202001".to_owned())
    );
    assert!(
        maintainer
            .list_child_partitions("audit_events")
            .await
            .expect("list audit_events")
            .contains(&"audit_events_p202001".to_owned())
    );

    for spec in CE_MONTHLY_PARTITION_TABLES {
        let name = format!("{}_p202001", spec.parent_table);
        let exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
            .bind(&name)
            .fetch_one(pool.primary())
            .await
            .unwrap();
        assert_eq!(exists, spec.retention_units.is_none(), "{name}");
    }

    // 4. 验证自定义扩展 PartitionSpec 注入与 ReplicaLease 多副本互斥单活运行器 run_until_shutdown。
    sqlx::raw_sql(
        "CREATE TABLE _test_ee_monthly_ext ( \
             hour_ms BIGINT NOT NULL, \
             tenant_id TEXT NOT NULL, \
             PRIMARY KEY (hour_ms, tenant_id) \
         ) PARTITION BY RANGE (hour_ms);",
    )
    .execute(pool.direct())
    .await
    .expect("create custom partitioned ext table");
    const EXT_SKEWED: &[&str] = &["tenant_id"];
    const EXT_SPEC: PartitionSpec = PartitionSpec::monthly(
        "_test_ee_monthly_ext",
        "hour_ms",
        PartitionTimeUnit::EpochMillis,
        1,
        None,
        "fillfactor = 90",
    )
    .with_skewed_columns(EXT_SKEWED);

    let ext_plan = PartitionMaintenancePlan::empty()
        .with_extra_specs(&[EXT_SPEC])
        .with_extra_monthly_detach_order(&["_test_ee_monthly_ext"]);

    // 刻意注册一个字典序小于所有 gateway 副本的 worker_hub 副本，验证同角色隔离选主不会饿死 gateway！
    let lease_worker_hub = Arc::new(pool.replica_lease(ReplicaLeaseRegistration::new(
        "00-worker-hub",
        ReplicaRole::WorkerHub,
    )));
    let lease_leader = Arc::new(pool.replica_lease(ReplicaLeaseRegistration::new(
        "replica-01",
        ReplicaRole::Gateway,
    )));
    let lease_follower = Arc::new(pool.replica_lease(ReplicaLeaseRegistration::new(
        "replica-02",
        ReplicaRole::Gateway,
    )));
    lease_worker_hub
        .acquire()
        .await
        .expect("acquire 00-worker-hub");
    lease_leader.acquire().await.expect("acquire replica-01");
    lease_follower.acquire().await.expect("acquire replica-02");

    // 单次调用验证：尽管 00-worker-hub 字典序更小，gateway 角色内 leader 仍为 replica-01；replica-02 跳过。
    let follower_res = maintainer
        .try_run_once_as_leader(lease_follower.as_ref(), &ext_plan, Utc::now())
        .await
        .expect("follower attempt");
    assert_eq!(
        follower_res,
        LeaderRunOutcome::SkippedNotLeader {
            leader_id: Some("replica-01".to_owned())
        }
    );

    // 并发启动两个 run_until_shutdown 后台循环，验证仅 replica-01 执行 DDL，replica-02 全部跳过。
    let (shutdown_tx_a, shutdown_rx_a) = watch::channel(false);
    let (shutdown_tx_b, shutdown_rx_b) = watch::channel(false);

    let cfg = PartitionMaintainerConfig::new(Duration::from_millis(60), ext_plan.clone())
        .with_run_immediately(true);
    let m_a = maintainer.clone();
    let m_b = maintainer.clone();
    let la: Arc<dyn ReplicaLease> = lease_leader.clone();
    let lb: Arc<dyn ReplicaLease> = lease_follower.clone();

    let handle_a =
        tokio::spawn(async move { m_a.run_until_shutdown(la, cfg.clone(), shutdown_rx_a).await });
    let cfg_b = PartitionMaintainerConfig::new(Duration::from_millis(60), ext_plan.clone())
        .with_run_immediately(true);
    let handle_b =
        tokio::spawn(async move { m_b.run_until_shutdown(lb, cfg_b, shutdown_rx_b).await });

    tokio::time::sleep(Duration::from_millis(160)).await;
    let _ = shutdown_tx_a.send(true);
    let summary_a = tokio::time::timeout(Duration::from_secs(3), handle_a)
        .await
        .expect("runner a shutdown timeout")
        .expect("runner a join");

    // 释放 replica-01 租约后，replica-02 自动接任 leader 并执行维护！
    lease_leader.release().await.expect("release replica-01");
    tokio::time::sleep(Duration::from_millis(160)).await;
    let _ = shutdown_tx_b.send(true);
    let summary_b = tokio::time::timeout(Duration::from_secs(3), handle_b)
        .await
        .expect("runner b shutdown timeout")
        .expect("runner b join");

    assert!(
        summary_a.executed_cycles >= 1 && summary_a.error_count == 0,
        "leader replica-01 must execute maintenance cycles cleanly: {summary_a:?}"
    );
    assert!(
        summary_b.skipped_not_leader >= 1,
        "follower replica-02 must skip while replica-01 holds lease: {summary_b:?}"
    );
    assert!(
        summary_b.executed_cycles >= 1 && summary_b.error_count == 0,
        "replica-02 must take over after replica-01 releases lease: {summary_b:?}"
    );

    // 验证扩展表的月分区已建且倾斜列 SET STATISTICS 1000 生效。
    let ext_children = maintainer
        .list_child_partitions("_test_ee_monthly_ext")
        .await
        .expect("list ext children");
    assert_eq!(ext_children.len(), 2);
    let ext_stat: i16 = sqlx::query_scalar(
        "SELECT attstattarget \
         FROM pg_attribute \
         WHERE attrelid = $1::regclass \
           AND attname = 'tenant_id'",
    )
    .bind(&ext_children[0])
    .fetch_one(pool.direct())
    .await
    .expect("query ext skewed stat");
    assert_eq!(ext_stat, 1000);

    lease_follower.release().await.expect("release replica-02");
    lease_worker_hub
        .release()
        .await
        .expect("release 00-worker-hub");
    iso.cleanup().await.expect("cleanup iso");
    let _ = tpl.drop_template().await.expect("drop tpl");
}

#[tokio::test]
#[ignore = "requires local PG 18 binary (STRAVIA_TEST_PG_BIN / PATH) or STRAVIA_TEST_PG18_URL"]
async fn pg18_notify_reconnect_listen_semantics_and_project_view_in_tx() {
    let tpl = TemplateDb::shared(&[]).await.expect("create TemplateDb");
    let iso = tpl.clone_isolated().await.expect("clone isolated db");
    let pool = iso.pool();

    // 1. 验证 CeProjectView::get_project_in_tx 的普通读取与 FOR SHARE 真锁行保护。
    let views = pool.domain_views();
    sqlx::query(
        "INSERT INTO projects (id, name, is_enabled) VALUES ('pr_tx_lock', 'Lock Me', TRUE)",
    )
    .execute(pool.primary())
    .await
    .expect("seed pr_tx_lock");

    let mut share_tx = pool.begin_tx().await.expect("begin share tx");
    let p_plain = views
        .projects
        .get_project_in_tx(&mut share_tx, "pr_tx_lock", false)
        .await
        .expect("get_project_in_tx plain")
        .expect("project exists");
    assert_eq!(p_plain.name, "Lock Me");
    assert!(p_plain.is_enabled);

    let p_shared = views
        .projects
        .get_project_in_tx(&mut share_tx, "pr_tx_lock", true)
        .await
        .expect("get_project_in_tx FOR SHARE")
        .expect("project exists");
    assert_eq!(p_shared, p_plain);

    // 竞争连接在 FOR SHARE 持有期间尝试 UPDATE 同一行（150ms 超时），必须被阻塞。
    let mut comp_tx = pool
        .primary()
        .begin()
        .await
        .expect("begin competing update tx");
    sqlx::query("SET LOCAL lock_timeout = '150ms'")
        .execute(&mut *comp_tx)
        .await
        .expect("set lock_timeout");
    let update_res = sqlx::query("UPDATE projects SET is_enabled = FALSE WHERE id = 'pr_tx_lock'")
        .execute(&mut *comp_tx)
        .await;
    assert!(
        update_res.is_err(),
        "UPDATE on projects must be blocked while CeProjectView::get_project_in_tx(for_share=true) holds FOR SHARE"
    );
    comp_tx.rollback().await.expect("rollback competing tx");
    share_tx.commit().await.expect("commit share tx");

    // 释放锁后 UPDATE 立即成功。
    let updated = sqlx::query("UPDATE projects SET is_enabled = FALSE WHERE id = 'pr_tx_lock'")
        .execute(pool.primary())
        .await
        .expect("update after FOR SHARE released");
    assert_eq!(updated.rows_affected(), 1);

    // 2. 验证 PgNotifyHub 重连态下 listen() 返回 QueuedForReconnect 并在重连后自动生效 + shutdown 立即关闭广播通道。
    let hub = PgNotifyHub::connect_with_app_name(pool.listen_url(), "stravia-pr12a-notify-test")
        .await
        .expect("connect notify hub");
    let mut sub = hub.subscribe();

    let st_active = hub
        .listen("ch_before_drop")
        .await
        .expect("listen when healthy");
    assert_eq!(st_active, ListenStatus::Active);

    // 强杀服务端监听后端，迫使连接进入重连退避期（首次退避 100ms），立即在重连窗口内调用 listen()。
    let terminated: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM ( \
             SELECT pg_terminate_backend(pid) \
             FROM pg_stat_activity \
             WHERE application_name = 'stravia-pr12a-notify-test' \
               AND pid <> pg_backend_pid() \
         ) t",
    )
    .fetch_one(pool.direct())
    .await
    .expect("terminate notify backend");
    assert_eq!(terminated, 1);

    // 等待收到 Disconnected 信号（此时 hub 明确进入 100ms 退避等待态）。
    let sig = tokio::time::timeout(Duration::from_secs(3), sub.recv())
        .await
        .expect("timeout waiting Disconnected")
        .expect("recv Disconnected");
    assert_eq!(sig, PgNotifySignal::Disconnected);
    assert!(!hub.is_healthy());

    // 在重连退避期内调用 listen()，必须返回 Ok(QueuedForReconnect)（不丢弃也不伪报 Active）。
    let st_queued = hub
        .listen("ch_during_reconnect")
        .await
        .expect("listen during reconnect must return Ok(QueuedForReconnect)");
    assert_eq!(st_queued, ListenStatus::QueuedForReconnect);

    // 等待自动重连并发出 Reconnected。
    let reconn_sig = tokio::time::timeout(Duration::from_secs(3), sub.recv())
        .await
        .expect("timeout waiting Reconnected")
        .expect("recv Reconnected");
    assert_eq!(reconn_sig, PgNotifySignal::Reconnected);
    assert!(hub.is_healthy());

    // 验证重连期间排队的新频道 ch_during_reconnect 已自动生效！
    PgNotifyHub::notify(pool.primary(), "ch_during_reconnect", "queued-ok")
        .await
        .expect("notify queued channel");
    let msg = tokio::time::timeout(Duration::from_secs(3), sub.recv())
        .await
        .expect("timeout waiting queued channel message")
        .expect("recv queued channel message");
    match msg {
        PgNotifySignal::Message(ev) => {
            assert_eq!(ev.channel, "ch_during_reconnect");
            assert_eq!(ev.payload, "queued-ok");
        }
        other => panic!("expected Message on ch_during_reconnect, got {other:?}"),
    }

    // 验证 shutdown 立即关闭广播通道，订阅者毫秒级收到 RecvError::Closed。
    let shutdown_start = Instant::now();
    hub.shutdown().await;
    let closed = tokio::time::timeout(Duration::from_secs(1), sub.recv())
        .await
        .expect("subscriber must immediately unblock on shutdown");
    assert!(matches!(closed, Err(RecvError::Closed)));
    assert!(
        shutdown_start.elapsed() < Duration::from_secs(2),
        "shutdown should complete promptly"
    );

    iso.cleanup().await.expect("cleanup iso");
    let _ = tpl.drop_template().await.expect("drop tpl");
}
