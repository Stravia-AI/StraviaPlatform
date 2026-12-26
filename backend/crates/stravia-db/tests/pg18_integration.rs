//! 真实 PostgreSQL 18.7 端到端集成测试。
//!
//! 通过 `STRAVIA_TEST_PG18_URL` 指向隔离的本地 PG 18 测试库执行；
//! 可选设置 `STRAVIA_TEST_EE_BASELINE_SQL` 指向外部 `ee_0001_baseline.sql` 路径，
//! 用于在测试期联立核验 19 条跨社区版外键（不提交 EE SQL 至社区版仓库）。

use std::time::Duration;

use chrono::{NaiveDate, TimeZone, Utc};
use serde_json::json;
use sqlx_pg as sqlx;
use stravia_db::partition_maintainer::{
    CE_DAILY_DETACH_ORDER, CE_DAILY_PARTITION_SPECS, CE_DAILY_PARTITION_TABLES,
    CE_MONTHLY_DETACH_ORDER, CE_MONTHLY_PARTITION_TABLES, PartitionMaintainer,
};
use stravia_db::{
    DbPool, ListenStatus, PgNotifyHub, PgNotifySignal, PgPoolConfig, apply_ce_baseline,
    apply_schema_extension,
};
use stravia_runtime_contract::db::{DbError, DbValue, ExtensionTx};
use stravia_runtime_contract::replica_lease::{
    LeaseError, ReplicaLease, ReplicaLeaseRegistration, ReplicaRole,
};
use stravia_runtime_contract::schema_extension::{
    HostSchemaExtension, PartitionSpec, PartitionTimeUnit, SchemaMigration,
};
use tokio::sync::broadcast::error::RecvError;
use uuid::Uuid;

fn pg18_url() -> String {
    std::env::var("STRAVIA_TEST_PG18_URL")
        .expect("STRAVIA_TEST_PG18_URL must be set to an isolated PostgreSQL 18 test database")
}

/// 辅助结构体：测试内从外部只读文件加载 EE 基线，验证 `HostSchemaExtension` 双账本与 19 条跨 CE 外键。
struct ExternalEeBaselineExtension {
    migrations: &'static [SchemaMigration],
}

impl HostSchemaExtension for ExternalEeBaselineExtension {
    fn extension_id(&self) -> &'static str {
        "ee"
    }

    fn ledger_table(&self) -> &'static str {
        "_stravia_ee_migrations"
    }

    fn advisory_lock_key(&self) -> i64 {
        0x5354_5241_5649_4545
    }

    fn migrations(&self) -> &'static [SchemaMigration] {
        self.migrations
    }
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG18_URL pointing to an isolated PG 18 instance"]
async fn pg18_end_to_end_baseline_capabilities_spi_and_domain_views() {
    let base_url = pg18_url();

    // 1. 验证 DbConfig / DbPool 默认回退与 direct_url / listen_url 独立分流。
    let fallback_pool = DbPool::connect(PgPoolConfig::server(&base_url))
        .await
        .expect("connect fallback pool");
    assert!(!fallback_pool.has_dedicated_direct_pool());
    assert_eq!(fallback_pool.config().effective_direct_url(), base_url);
    assert_eq!(fallback_pool.listen_url(), base_url);

    let sep = if base_url.contains('?') { "&" } else { "?" };
    let direct_url = format!("{base_url}{sep}connect_timeout=5");
    let listen_url = format!("{base_url}{sep}connect_timeout=6");
    let split_cfg = PgPoolConfig::server(&base_url)
        .with_direct_url(&direct_url)
        .with_listen_url(&listen_url)
        .with_max_connections(8)
        .with_application_name("stravia-pr11-test");
    let pool = DbPool::connect(split_cfg)
        .await
        .expect("connect split-channel pool");
    assert!(pool.has_dedicated_direct_pool());
    assert_eq!(pool.config().effective_direct_url(), direct_url);
    assert_eq!(pool.listen_url(), listen_url);

    // 实测 primary 与 direct 独立连接池均可用且 application_name 区分清晰。
    let primary_app: String = sqlx::query_scalar("SHOW application_name")
        .fetch_one(pool.primary())
        .await
        .expect("query primary application_name");
    let direct_app: String = sqlx::query_scalar("SHOW application_name")
        .fetch_one(pool.direct())
        .await
        .expect("query direct application_name");
    assert_eq!(primary_app, "stravia-pr11-test");
    assert_eq!(direct_app, "stravia-pr11-test-direct");
    fallback_pool.close().await;

    // 2. 验证 DbCapabilities 探测：PG 18.7 + 5 项官方 contrib + 内置 C.UTF-8。
    let caps = pool.capabilities().await.expect("probe PG 18 capabilities");
    assert!(
        caps.server_version_num >= 180_000,
        "expected PG 18+, got {} ({})",
        caps.server_version_num,
        caps.server_version
    );
    assert_eq!(caps.locale_provider, "builtin");
    assert!(
        caps.has_builtin_c_utf8,
        "expected builtin C.UTF-8 collation"
    );
    assert!(
        caps.has_lz4_toast,
        "expected PG 18 default_toast_compression to include lz4"
    );
    assert!(
        caps.has_all_tier1_contrib(),
        "expected all 5 Tier 1 contrib extensions, got: btree_gin={}, btree_gist={}, pg_trgm={}, pg_stat_statements={}, pg_prewarm={}",
        caps.has_btree_gin,
        caps.has_btree_gist,
        caps.has_pg_trgm,
        caps.has_pg_stat_statements,
        caps.has_pg_prewarm
    );
    assert!(caps.meets_pg18_baseline());
    assert!(!caps.available_extensions.is_empty());
    assert!(
        caps.available_extensions.windows(2).all(|w| w[0] <= w[1]),
        "available_extensions should be sorted"
    );

    // 3. 幂等引导社区版 0001_baseline.sql，核验 0 NOT VALID 约束与 PG 18 特性。
    let first_apply = apply_ce_baseline(&pool)
        .await
        .expect("apply CE 0001_baseline.sql");
    assert!(first_apply.applied_now, "fresh database should apply v1");
    let second_apply = apply_ce_baseline(&pool)
        .await
        .expect("re-apply CE baseline idempotently");
    assert!(
        !second_apply.applied_now,
        "second apply should be a checksum-verified no-op"
    );
    assert_eq!(first_apply.sha256, second_apply.sha256);

    let mut conn = pool.direct().acquire().await.expect("CE ledger connection");
    assert!(
        stravia_db::baseline::check_ce_migrations_applied(&mut conn)
            .await
            .expect("validate CE migration checksums")
    );
    drop(conn);

    let not_valid_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM pg_constraint WHERE NOT convalidated")
            .fetch_one(pool.direct())
            .await
            .expect("query convalidated");
    assert_eq!(
        not_valid_count, 0,
        "baseline must have 0 NOT VALID constraints"
    );

    // 3a. 验证原生 uuidv7() 默认值。
    let flow_id: Uuid = sqlx::query_scalar(
        "INSERT INTO ephemeral_auth_flows \
             (flow_kind, lookup_key_hash, state, payload_json, expires_at) \
         VALUES ('cli_step_up', 'hash-uuidv7-test', 'pending', '{}'::jsonb, now() + interval '5 minutes') \
         RETURNING id",
    )
    .fetch_one(pool.primary())
    .await
    .expect("insert ephemeral_auth_flows with uuidv7()");
    assert_eq!(flow_id.get_version_num(), 7, "expected RFC 9562 UUIDv7");

    // 3b. 验证 GENERATED ALWAYS AS (...) VIRTUAL 列（artifacts.is_staged & usage_rollups_15m.total_tokens）。
    let staged_flag: bool = sqlx::query_scalar(
        "INSERT INTO artifacts \
             (id, principal, mime_type, size, backend_key, state, staging_expires_at, expires_at) \
         VALUES \
             ('art_virtual_1', 'api-key:test', 'application/octet-stream', 12, 'bk_1', 'staging', \
              now() + interval '5 minutes', now() + interval '1 day') \
         RETURNING is_staged",
    )
    .fetch_one(pool.primary())
    .await
    .expect("insert staging artifact");
    assert!(staged_flag, "VIRTUAL is_staged should be true for staging");

    let ready_flag: bool = sqlx::query_scalar(
        "UPDATE artifacts \
         SET state = 'ready', staging_expires_at = NULL \
         WHERE id = 'art_virtual_1' \
         RETURNING is_staged",
    )
    .fetch_one(pool.primary())
    .await
    .expect("promote artifact to ready");
    assert!(
        !ready_flag,
        "VIRTUAL is_staged should flip to false for ready"
    );

    let rollup_total: i64 = sqlx::query_scalar(
        "INSERT INTO usage_rollups_15m \
             (scope, identity, bucket_start, label, input_tokens_sum, output_tokens_sum, last_used_at) \
         VALUES ('project', 'default', date_trunc('hour', now()), 'Default', 1200, 345, now()) \
         RETURNING total_tokens",
    )
    .fetch_one(pool.primary())
    .await
    .expect("insert usage_rollups_15m");
    assert_eq!(rollup_total, 1545);

    // 3c. 验证 PG 18 WITHOUT OVERLAPS 时态唯一约束（相邻允许，重叠返回 SQLSTATE 23P01）。
    let mut tx = pool.begin_tx().await.expect("begin temporal test tx");
    let t1 = Utc
        .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
        .single()
        .expect("t1");
    let t2 = Utc
        .with_ymd_and_hms(2026, 2, 1, 0, 0, 0)
        .single()
        .expect("t2");
    let t3 = Utc
        .with_ymd_and_hms(2026, 3, 1, 0, 0, 0)
        .single()
        .expect("t3");
    let t_overlap_start = Utc
        .with_ymd_and_hms(2026, 1, 15, 0, 0, 0)
        .single()
        .expect("t_overlap_start");
    let t_overlap_end = Utc
        .with_ymd_and_hms(2026, 2, 15, 0, 0, 0)
        .single()
        .expect("t_overlap_end");

    tx.execute(
        "INSERT INTO provider_cost_plans (id, provider_id, effective_from, effective_to, basis) \
         VALUES ($1, $2, $3, $4, 'per_token')",
        &[
            DbValue::text("plan_1"),
            DbValue::text("prov_temporal"),
            DbValue::Timestamptz(t1),
            DbValue::Timestamptz(t2),
        ],
    )
    .await
    .expect("insert first temporal window [t1, t2)");

    tx.execute(
        "INSERT INTO provider_cost_plans (id, provider_id, effective_from, effective_to, basis) \
         VALUES ($1, $2, $3, $4, 'per_token')",
        &[
            DbValue::text("plan_2"),
            DbValue::text("prov_temporal"),
            DbValue::Timestamptz(t2),
            DbValue::Timestamptz(t3),
        ],
    )
    .await
    .expect("adjacent half-open window [t2, t3) must succeed");

    let overlap_err = tx
        .execute(
            "INSERT INTO provider_cost_plans (id, provider_id, effective_from, effective_to, basis) \
             VALUES ($1, $2, $3, $4, 'per_token')",
            &[
                DbValue::text("plan_overlap"),
                DbValue::text("prov_temporal"),
                DbValue::Timestamptz(t_overlap_start),
                DbValue::Timestamptz(t_overlap_end),
            ],
        )
        .await
        .expect_err("overlapping window must trigger WITHOUT OVERLAPS 23P01");
    assert!(
        matches!(overlap_err, DbError::ExclusionViolation { .. }),
        "expected DbError::ExclusionViolation (23P01), got {overlap_err:?}"
    );
    tx.rollback().await.expect("rollback aborted temporal tx");

    // 3d. 可选：读取外部报告目录 ee_0001_baseline.sql 验证 HostSchemaExtension 与 19 条跨 CE 外键。
    if let Ok(ee_sql_path) = std::env::var("STRAVIA_TEST_EE_BASELINE_SQL") {
        let ee_sql_owned = std::fs::read_to_string(&ee_sql_path)
            .unwrap_or_else(|e| panic!("failed to read EE baseline SQL at {ee_sql_path}: {e}"));
        let ee_sql_static: &'static str = Box::leak(ee_sql_owned.into_boxed_str());
        let ee_migrations: &'static [SchemaMigration] = Box::leak(Box::new([SchemaMigration {
            version: 1,
            description: "ee_0001_baseline",
            sql: ee_sql_static,
            sha256: "",
        }]));
        let ee_ext = ExternalEeBaselineExtension {
            migrations: ee_migrations,
        };

        let applied = apply_schema_extension(&pool, &ee_ext)
            .await
            .expect("apply EE baseline via HostSchemaExtension");
        assert_eq!(applied, vec![1]);

        let reapplied = apply_schema_extension(&pool, &ee_ext)
            .await
            .expect("re-apply EE baseline idempotently");
        assert!(reapplied.is_empty());

        let cross_ce_fk_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) \
             FROM pg_constraint con \
             JOIN pg_class src ON src.oid = con.conrelid \
             JOIN pg_class dst ON dst.oid = con.confrelid \
             WHERE con.contype = 'f' \
               AND src.relname LIKE 'ee\\_%' ESCAPE '\\' \
               AND dst.relname NOT LIKE 'ee\\_%' ESCAPE '\\'",
        )
        .fetch_one(pool.direct())
        .await
        .expect("count cross-CE foreign keys");
        assert_eq!(
            cross_ce_fk_count, 19,
            "expected exactly 19 cross-CE foreign keys (16 active + 3 reserved)"
        );

        let total_not_valid: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM pg_constraint WHERE NOT convalidated")
                .fetch_one(pool.direct())
                .await
                .expect("query convalidated after EE");
        assert_eq!(total_not_valid, 0);

        // 校验自定义 PartitionSpec::with_skewed_columns 可直接作用于 EE 扩展表 ee_wallet_ledger。
        let maintainer = PartitionMaintainer::new(pool.direct().clone());
        let ee_wallet_spec = PartitionSpec::monthly(
            "ee_wallet_ledger",
            "occurred_at",
            PartitionTimeUnit::Timestamptz,
            0,
            None,
            "",
        )
        .with_skewed_columns(&["wallet_id", "end_user_id", "entry_type"]);
        let future_ee = Utc
            .with_ymd_and_hms(2032, 3, 1, 0, 0, 0)
            .single()
            .expect("future_ee");
        let ee_parts = maintainer
            .ensure_monthly_partitions(&ee_wallet_spec, future_ee)
            .await
            .expect("ensure ee_wallet_ledger monthly partition with skewed_columns");
        assert_eq!(ee_parts, vec!["ee_wallet_ledger_p203203"]);
        let ee_stat: i16 = sqlx::query_scalar(
            "SELECT attstattarget \
             FROM pg_attribute \
             WHERE attrelid = 'ee_wallet_ledger_p203203'::regclass \
               AND attname = 'entry_type'",
        )
        .fetch_one(pool.direct())
        .await
        .expect("query ee_wallet_ledger attstattarget");
        assert_eq!(ee_stat, 1000);
        maintainer
            .detach_and_drop_partition_concurrently("ee_wallet_ledger", "ee_wallet_ledger_p203203")
            .await
            .expect("detach ee_wallet_ledger test partition");
    }

    // 4. 验证 ExtensionTx 全类型读写 round-trip、NULL 绑定、SQLSTATE 映射与回滚。
    verify_extension_tx_roundtrip_and_rollback(&pool).await;

    // 5. 验证 PgNotifyHub 独立监听连接收发广播与取消监听。
    verify_notify_hub(&pool).await;

    // 6. 验证 PgReplicaLease：acquire / heartbeat / is_replica_alive / 过期接管 / release。
    verify_replica_lease(&pool).await;

    // 7. 验证 4 个 CeDomainViews 真实 SQL（含 CePromptAdmissionView 同事务 FOR KEY SHARE 锁）。
    verify_domain_views(&pool).await;

    // 8. 验证 PartitionMaintainer：18 张表零 DEFAULT、预建新分区 + 统计目标补发 + DETACH CONCURRENTLY。
    verify_partition_maintainer(&pool).await;

    pool.close().await;
}

async fn verify_extension_tx_roundtrip_and_rollback(pool: &DbPool) {
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS _test_ext_tx_types ( \
             id          UUID        PRIMARY KEY, \
             flag        BOOLEAN, \
             s16         SMALLINT, \
             s32         INTEGER, \
             s64         BIGINT, \
             f64         DOUBLE PRECISION, \
             txt         TEXT, \
             raw_bytes   BYTEA, \
             payload     JSONB, \
             ts          TIMESTAMPTZ, \
             day         DATE, \
             tags        TEXT[], \
             nums        BIGINT[] \
         )",
    )
    .execute(pool.primary())
    .await
    .expect("create _test_ext_tx_types");

    let row_id = Uuid::now_v7();
    let ts = Utc
        .with_ymd_and_hms(2026, 12, 25, 10, 20, 30)
        .single()
        .expect("ts");
    let day = NaiveDate::from_ymd_opt(2026, 12, 25).expect("day");
    let json_val = json!({"k": "v", "nested": [1, 2, 3]});
    let bytes_val = vec![0xde, 0xad, 0xbe, 0xef];
    let tags = vec!["alpha".to_owned(), "beta".to_owned()];
    let nums = vec![10_i64, -20_i64, 30_i64];

    // 4a. 全类型写入 + 读回 + 提交。
    let mut tx = pool.begin_tx().await.expect("begin commit tx");
    let affected = tx
        .execute(
            "INSERT INTO _test_ext_tx_types \
                 (id, flag, s16, s32, s64, f64, txt, raw_bytes, payload, ts, day, tags, nums) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)",
            &[
                DbValue::Uuid(row_id),
                DbValue::Bool(true),
                DbValue::I16(7),
                DbValue::I32(-42),
                DbValue::I64(9_000_000_001),
                DbValue::F64(3.25),
                DbValue::text("hello-pg18"),
                DbValue::bytes(bytes_val.as_slice()),
                DbValue::json_ref(&json_val),
                DbValue::Timestamptz(ts),
                DbValue::Date(day),
                DbValue::text_array(tags.as_slice()),
                DbValue::i64_array(nums.as_slice()),
            ],
        )
        .await
        .expect("insert full-type row");
    assert_eq!(affected, 1);

    // 同事务验证全列 NULL 绑定（OID=0 UNSPECIFIED 通吃任意类型）。
    let null_id = Uuid::now_v7();
    tx.execute(
        "INSERT INTO _test_ext_tx_types \
             (id, flag, s16, s32, s64, f64, txt, raw_bytes, payload, ts, day, tags, nums) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)",
        &[
            DbValue::Uuid(null_id),
            DbValue::Null,
            DbValue::Null,
            DbValue::Null,
            DbValue::Null,
            DbValue::Null,
            DbValue::Null,
            DbValue::Null,
            DbValue::Null,
            DbValue::Null,
            DbValue::Null,
            DbValue::Null,
            DbValue::Null,
        ],
    )
    .await
    .expect("insert all-NULL row via untyped NULL");

    tx.commit().await.expect("commit full-type tx");

    let mut read_tx = pool.begin_tx().await.expect("begin read tx");
    let loaded = read_tx
        .fetch_optional(
            "SELECT id, flag, s16, s32, s64, f64, txt, raw_bytes, payload, ts, day, tags, nums \
             FROM _test_ext_tx_types WHERE id = $1",
            &[DbValue::Uuid(row_id)],
        )
        .await
        .expect("fetch full-type row")
        .expect("row must exist after commit");

    assert_eq!(loaded.get_uuid("id").expect("uuid"), row_id);
    assert!(loaded.get_bool("flag").expect("bool"));
    assert_eq!(loaded.get_i16("s16").expect("i16"), 7);
    assert_eq!(loaded.get_i32("s32").expect("i32"), -42);
    assert_eq!(loaded.get_i64("s64").expect("i64"), 9_000_000_001);
    assert!((loaded.get_f64("f64").expect("f64") - 3.25).abs() < f64::EPSILON);
    assert_eq!(loaded.get_str("txt").expect("text"), "hello-pg18");
    assert_eq!(
        loaded.get_bytes("raw_bytes").expect("bytes"),
        bytes_val.as_slice()
    );
    assert_eq!(loaded.get_json("payload").expect("json"), &json_val);
    assert_eq!(loaded.get_timestamptz("ts").expect("timestamptz"), ts);
    assert_eq!(loaded.get_date("day").expect("date"), day);
    assert_eq!(
        loaded.get_text_array("tags").expect("text[]"),
        tags.as_slice()
    );
    assert_eq!(
        loaded.get_i64_array("nums").expect("i64[]"),
        nums.as_slice()
    );

    let null_row = read_tx
        .fetch_optional(
            "SELECT flag, s32, payload, ts, tags, nums FROM _test_ext_tx_types WHERE id = $1",
            &[DbValue::Uuid(null_id)],
        )
        .await
        .expect("fetch null row")
        .expect("null row must exist");
    assert_eq!(null_row.get_opt_bool("flag").expect("opt bool"), None);
    assert_eq!(null_row.get_opt_i32("s32").expect("opt i32"), None);
    assert_eq!(null_row.get_opt_json("payload").expect("opt json"), None);
    assert_eq!(null_row.get_opt_timestamptz("ts").expect("opt ts"), None);
    assert_eq!(
        null_row.get_opt_text_array("tags").expect("opt text[]"),
        None
    );
    assert_eq!(null_row.get_opt_i64_array("nums").expect("opt i64[]"), None);
    assert_eq!(
        loaded.get_opt_text_array("tags").expect("some opt text[]"),
        Some(tags.as_slice())
    );
    assert_eq!(
        loaded.get_opt_i64_array("nums").expect("some opt i64[]"),
        Some(nums.as_slice())
    );

    // 4a-2. 验证 PG 内部单字节 `"char"` (OID 18，如 pg_database.datlocprovider) 通过 ExtensionTx 解码正常。
    let char_row = read_tx
        .fetch_optional(
            "SELECT datlocprovider FROM pg_database WHERE datname = current_database()",
            &[],
        )
        .await
        .expect("fetch pg_database.datlocprovider via ExtensionTx")
        .expect("current database must exist");
    assert_eq!(
        char_row.get_str("datlocprovider").expect("char as text"),
        "b"
    );

    // 4b. 验证 SQLSTATE 23505 (UniqueViolation) 精确映射。
    let dup_err = read_tx
        .execute(
            "INSERT INTO _test_ext_tx_types (id) VALUES ($1)",
            &[DbValue::Uuid(row_id)],
        )
        .await
        .expect_err("duplicate PK must fail with 23505");
    assert!(
        matches!(dup_err, DbError::UniqueViolation { .. }),
        "expected UniqueViolation, got {dup_err:?}"
    );
    read_tx.rollback().await.expect("rollback read tx");

    // 4b-2. 验证 SQLSTATE 23502 (NotNullViolation) 通过 PgDatabaseError::column() 精确提取列名。
    let mut nn_tx = pool.begin_tx().await.expect("begin not-null tx");
    let nn_err = nn_tx
        .execute(
            "INSERT INTO settings (name, value) VALUES ($1, $2)",
            &[DbValue::text("_test_nn_key"), DbValue::Null],
        )
        .await
        .expect_err("NULL into settings.value must fail with 23502");
    match nn_err {
        DbError::NotNullViolation { column, .. } => {
            assert_eq!(
                column.as_deref(),
                Some("value"),
                "23502 NotNullViolation must report column name 'value'"
            );
        }
        other => panic!("expected NotNullViolation with column 'value', got {other:?}"),
    }
    nn_tx.rollback().await.expect("rollback not-null tx");

    // 4c. 验证显式 rollback 彻底撤销写入。
    let rolled_back_id = Uuid::now_v7();
    let mut rb_tx = pool.begin_tx().await.expect("begin rollback tx");
    rb_tx
        .execute(
            "INSERT INTO _test_ext_tx_types (id, txt) VALUES ($1, $2)",
            &[DbValue::Uuid(rolled_back_id), DbValue::text("ephemeral")],
        )
        .await
        .expect("insert before rollback");
    rb_tx.rollback().await.expect("rollback tx");

    let mut verify_tx = pool.begin_tx().await.expect("begin verify rollback tx");
    let gone = verify_tx
        .fetch_optional(
            "SELECT id FROM _test_ext_tx_types WHERE id = $1",
            &[DbValue::Uuid(rolled_back_id)],
        )
        .await
        .expect("query rolled back id");
    assert!(gone.is_none(), "rolled back row must not be visible");
    verify_tx.commit().await.expect("commit verify tx");

    sqlx::raw_sql("DROP TABLE IF EXISTS _test_ext_tx_types")
        .execute(pool.primary())
        .await
        .expect("cleanup _test_ext_tx_types");
}

async fn verify_notify_hub(pool: &DbPool) {
    let hub = pool
        .connect_notify_hub()
        .await
        .expect("connect PgNotifyHub");
    assert!(hub.is_healthy());
    let mut sub_a = hub.subscribe();
    let mut sub_b = hub.subscribe();

    // 验证 application_name 已透传至监听长连接（<app>-listen）。
    let listen_conn_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pg_stat_activity WHERE application_name = 'stravia-pr11-test-listen'",
    )
    .fetch_one(pool.direct())
    .await
    .expect("query pg_stat_activity for listen connection");
    assert_eq!(
        listen_conn_count, 1,
        "expected dedicated PgNotifyHub connection with application_name='stravia-pr11-test-listen'"
    );

    let status = hub
        .listen("stravia_pr11_events")
        .await
        .expect("listen on channel");
    assert_eq!(status, ListenStatus::Active);

    PgNotifyHub::notify(pool.primary(), "stravia_pr11_events", r#"{"rev":1}"#)
        .await
        .expect("send pg_notify");

    let sig_a = tokio::time::timeout(Duration::from_secs(5), sub_a.recv())
        .await
        .expect("timeout waiting sub_a")
        .expect("recv sub_a");
    let sig_b = tokio::time::timeout(Duration::from_secs(5), sub_b.recv())
        .await
        .expect("timeout waiting sub_b")
        .expect("recv sub_b");

    match (sig_a, sig_b) {
        (PgNotifySignal::Message(a), PgNotifySignal::Message(b)) => {
            assert_eq!(a.channel, "stravia_pr11_events");
            assert_eq!(a.payload, r#"{"rev":1}"#);
            assert_eq!(a, b);
        }
        other => panic!("unexpected notify signals: {other:?}"),
    }

    // 强杀服务端监听后端（模拟 57P01 / 网络断链）：验证显式状态机发出 Disconnected -> Reconnected 并自动重订阅。
    let terminated: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM ( \
             SELECT pg_terminate_backend(pid) \
             FROM pg_stat_activity \
             WHERE application_name = 'stravia-pr11-test-listen' \
               AND pid <> pg_backend_pid() \
         ) t",
    )
    .fetch_one(pool.direct())
    .await
    .expect("terminate notify backend");
    assert_eq!(terminated, 1, "should terminate the active listen backend");

    let mut saw_disconnected = false;
    let mut saw_reconnected = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !saw_reconnected {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for PgNotifySignal::Reconnected after backend termination"
        );
        match tokio::time::timeout(remaining, sub_a.recv())
            .await
            .expect("timeout receiving reconnect signal")
            .expect("broadcast receive")
        {
            PgNotifySignal::Disconnected => saw_disconnected = true,
            PgNotifySignal::Reconnected => saw_reconnected = true,
            PgNotifySignal::Message(_) => {}
        }
    }
    assert!(
        saw_disconnected,
        "expected PgNotifySignal::Disconnected before Reconnected"
    );
    assert!(
        hub.is_healthy(),
        "hub should be healthy after Reconnected signal"
    );

    // 验证重连后旧频道自动恢复订阅，新 NOTIFY 正常送达。
    PgNotifyHub::notify(
        pool.primary(),
        "stravia_pr11_events",
        r#"{"rev":2,"after":"reconnect"}"#,
    )
    .await
    .expect("send pg_notify after reconnect");

    let recovered_msg = tokio::time::timeout(Duration::from_secs(5), sub_a.recv())
        .await
        .expect("timeout waiting message after reconnect")
        .expect("recv after reconnect");
    match recovered_msg {
        PgNotifySignal::Message(ev) => {
            assert_eq!(ev.channel, "stravia_pr11_events");
            assert_eq!(ev.payload, r#"{"rev":2,"after":"reconnect"}"#);
        }
        other => panic!("expected Message after reconnect, got {other:?}"),
    }

    hub.unlisten("stravia_pr11_events")
        .await
        .expect("unlisten channel");
    PgNotifyHub::notify(pool.primary(), "stravia_pr11_events", r#"{"rev":3}"#)
        .await
        .expect("send notify after unlisten");
    let after_unlisten = tokio::time::timeout(Duration::from_millis(200), sub_a.recv()).await;
    assert!(
        after_unlisten.is_err(),
        "must not receive notifications after unlisten"
    );

    // 关闭 hub 后，未消耗的订阅者必须立即感知 RecvError::Closed（绝不永久挂死）。
    hub.shutdown().await;
    let closed_res = tokio::time::timeout(Duration::from_secs(2), sub_a.recv())
        .await
        .expect("subscriber must not hang after hub shutdown");
    assert!(
        matches!(closed_res, Err(RecvError::Closed)),
        "expected RecvError::Closed after shutdown, got {closed_res:?}"
    );
}

async fn verify_replica_lease(pool: &DbPool) {
    let mut reg_a = ReplicaLeaseRegistration::new("replica-a", ReplicaRole::Gateway);
    reg_a.hostname = Some("node-a".to_owned());
    reg_a.internal_addr = Some("127.0.0.1:8081".to_owned());
    reg_a.ttl_secs = 30;
    let lease_a = pool.replica_lease(reg_a);

    let mut reg_b = ReplicaLeaseRegistration::new("replica-b", ReplicaRole::WorkerHub);
    reg_b.ttl_secs = 30;
    let lease_b = pool.replica_lease(reg_b);

    let info_a = lease_a.acquire().await.expect("acquire replica-a");
    assert_eq!(info_a.replica_id, "replica-a");
    assert_eq!(info_a.role, "gateway");
    assert!(
        lease_a
            .is_replica_alive("replica-a")
            .await
            .expect("alive a")
    );
    assert!(
        !lease_a
            .is_replica_alive("replica-b")
            .await
            .expect("not alive b")
    );

    let _ = lease_b.acquire().await.expect("acquire replica-b");
    let live = lease_a.list_live_replicas().await.expect("list live");
    assert_eq!(live.len(), 2);

    tokio::time::sleep(Duration::from_millis(20)).await;
    let renewed = lease_a.heartbeat().await.expect("heartbeat replica-a");
    assert!(renewed.expires_at >= info_a.expires_at);
    lease_a.renew().await.expect("renew alias");

    // 模拟 replica-b 失联过期 -> 在 prune_expired 之前调用 heartbeat 不得复活，必须返回 NotHeld！
    sqlx::query(
        "UPDATE replica_leases \
         SET expires_at = now() - interval '5 seconds' \
         WHERE replica_id = 'replica-b'",
    )
    .execute(pool.primary())
    .await
    .expect("expire replica-b");

    assert!(
        !lease_a
            .is_replica_alive("replica-b")
            .await
            .expect("expired replica-b must not be alive")
    );
    let revive_err = lease_b
        .heartbeat()
        .await
        .expect_err("heartbeat on expired unpruned lease must fail with NotHeld");
    assert!(matches!(revive_err, LeaseError::NotHeld { .. }));
    assert!(
        !lease_a
            .is_replica_alive("replica-b")
            .await
            .expect("expired replica-b must stay dead after rejected heartbeat")
    );

    let pruned = lease_a.prune_expired().await.expect("prune expired");
    assert_eq!(pruned, 1);

    // 过期清理后 replica-b 尝试直接 heartbeat 同样返回 NotHeld，而重新 acquire 可成功接管。
    let hb_err = lease_b
        .heartbeat()
        .await
        .expect_err("heartbeat after prune must return NotHeld");
    assert!(matches!(hb_err, LeaseError::NotHeld { .. }));

    let reclaimed = lease_b.acquire().await.expect("reclaim replica-b lease");
    assert_eq!(reclaimed.replica_id, "replica-b");
    assert!(
        lease_a
            .is_replica_alive("replica-b")
            .await
            .expect("reclaimed alive")
    );

    // 释放租约后立即失效。
    lease_a.release().await.expect("release replica-a");
    lease_b.release().await.expect("release replica-b");
    assert!(!lease_a.is_replica_alive("replica-a").await.expect("dead a"));
    assert!(!lease_b.is_replica_alive("replica-b").await.expect("dead b"));
}

async fn verify_domain_views(pool: &DbPool) {
    let views = pool.domain_views();

    // 7a. CeAdminAuthView
    sqlx::query(
        "INSERT INTO admin_identity (singleton_id, username, password_hash, jwt_secret, credential_revision) \
         VALUES (1, 'root-admin', 'argon2-hash', 'jwt-secret-placeholder', 2) \
         ON CONFLICT (singleton_id) DO UPDATE \
             SET username = EXCLUDED.username, credential_revision = EXCLUDED.credential_revision",
    )
    .execute(pool.primary())
    .await
    .expect("seed admin_identity");

    let now_ms = Utc::now().timestamp_millis();
    sqlx::query(
        "INSERT INTO admin_sessions (id, identity_id, credential_revision, refresh_hash, expires_at, revoked) \
         VALUES \
             ('sess_valid',   1, 2, 'hash_valid',   now() + interval '1 hour',  FALSE), \
             ('sess_revoked', 1, 2, 'hash_revoked', now() + interval '1 hour',  TRUE), \
             ('sess_expired', 1, 2, 'hash_expired', now() - interval '1 minute', FALSE), \
             ('sess_stale',   1, 1, 'hash_stale',   now() + interval '1 hour',  FALSE)",
    )
    .execute(pool.primary())
    .await
    .expect("seed admin_sessions");

    let valid = views
        .admin_auth
        .verify_admin_session("sess_valid", now_ms)
        .await
        .expect("verify valid admin session by session_id")
        .expect("valid session must return principal");
    assert_eq!(valid.session_id, "sess_valid");
    assert_eq!(valid.username.as_deref(), Some("root-admin"));
    assert_eq!(valid.credential_revision, 2);

    // 同步验证同事务变体 verify_admin_session_in_tx（对应 ee-membership apply_guarded 场景）。
    let mut auth_tx = pool.begin_tx().await.expect("begin admin auth tx");
    let valid_in_tx = views
        .admin_auth
        .verify_admin_session_in_tx(&mut auth_tx, "sess_valid", now_ms)
        .await
        .expect("verify_admin_session_in_tx")
        .expect("valid session in tx");
    assert_eq!(valid_in_tx, valid);
    assert!(
        views
            .admin_auth
            .verify_admin_session_in_tx(&mut auth_tx, "sess_revoked", now_ms)
            .await
            .expect("revoked session in tx")
            .is_none()
    );
    auth_tx.commit().await.expect("commit admin auth tx");

    // 注意：传 refresh_hash（如 'hash_valid'）也必须返回 None，确认按 s.id 而非 s.refresh_hash 查询。
    for bad_id in [
        "sess_revoked",
        "sess_expired",
        "sess_stale",
        "sess_missing",
        "hash_valid",
    ] {
        let rejected = views
            .admin_auth
            .verify_admin_session(bad_id, now_ms)
            .await
            .expect("verify rejected session");
        assert!(rejected.is_none(), "expected None for {bad_id}");
    }

    // 7b. CeProjectView
    sqlx::query(
        "INSERT INTO projects (id, name, is_default, is_enabled) \
         VALUES ('pr_disabled', 'Disabled Project', FALSE, FALSE)",
    )
    .execute(pool.primary())
    .await
    .expect("seed disabled project");

    let default_proj = views
        .projects
        .get_project("default")
        .await
        .expect("get default project")
        .expect("default project must exist from baseline seed");
    assert!(default_proj.is_default);
    assert!(default_proj.is_enabled);
    assert_eq!(default_proj.name, "Default");

    let mut proj_tx = pool.begin_tx().await.expect("begin project tx");
    let proj_in_tx = views
        .projects
        .get_project_in_tx(&mut proj_tx, "default", true)
        .await
        .expect("get_project_in_tx FOR SHARE")
        .expect("default project in tx");
    assert_eq!(proj_in_tx, default_proj);
    proj_tx.commit().await.expect("commit project tx");

    let batch = views
        .projects
        .list_projects_by_ids(&[
            "default".to_owned(),
            "pr_disabled".to_owned(),
            "pr_missing".to_owned(),
        ])
        .await
        .expect("list_projects_by_ids");
    assert_eq!(batch.len(), 2);
    assert!(batch["default"].is_enabled);
    assert!(!batch["pr_disabled"].is_enabled);
    assert!(
        views
            .projects
            .list_projects_by_ids(&[])
            .await
            .expect("empty list_projects_by_ids")
            .is_empty()
    );

    // 7c. CeApiKeyView（含 expires_at、transparent_injection_enabled 与同事务 FOR SHARE）
    sqlx::query(
        "INSERT INTO api_keys (id, token, name, project_id, owner_user_id, is_enabled, expires_at, transparent_injection_enabled) \
         VALUES \
             ('ak_active',   'tok_active',   'Active Key',   'default',     'usr_dev_1', TRUE,  now() + interval '1 day',    TRUE), \
             ('ak_expired',  'tok_expired',  'Expired Key',  'default',     'usr_dev_1', TRUE,  now() - interval '1 minute', FALSE), \
             ('ak_disabled', 'tok_disabled', 'Disabled Key', 'pr_disabled', NULL,        FALSE, NULL,                        FALSE)",
    )
    .execute(pool.primary())
    .await
    .expect("seed api_keys");

    let now_utc = Utc::now();
    let active_scope = views
        .api_keys
        .get_api_key_scope("ak_active")
        .await
        .expect("get active key scope")
        .expect("ak_active exists");
    assert_eq!(active_scope.project_id, "default");
    assert!(active_scope.project_is_enabled);
    assert!(active_scope.key_is_enabled);
    assert_eq!(active_scope.owner_user_id.as_deref(), Some("usr_dev_1"));
    assert!(active_scope.expires_at.is_some());
    assert!(active_scope.transparent_injection_enabled);
    assert!(active_scope.is_active_at(now_utc));

    let expired_scope = views
        .api_keys
        .get_api_key_scope("ak_expired")
        .await
        .expect("get expired key scope")
        .expect("ak_expired exists");
    assert!(expired_scope.expires_at.is_some());
    assert!(!expired_scope.transparent_injection_enabled);
    assert!(!expired_scope.is_active_at(now_utc));

    // 同事务 FOR SHARE 查询（覆盖 ee-browser admission 场景）。
    let mut key_tx = pool.begin_tx().await.expect("begin api key share tx");
    let shared_scope = views
        .api_keys
        .get_api_key_scope_in_tx(&mut key_tx, "ak_active", true)
        .await
        .expect("get_api_key_scope_in_tx FOR SHARE")
        .expect("ak_active in tx");
    assert_eq!(shared_scope, active_scope);
    key_tx.commit().await.expect("commit api key share tx");

    let disabled_scope = views
        .api_keys
        .get_api_key_scope("ak_disabled")
        .await
        .expect("get disabled key scope")
        .expect("ak_disabled exists");
    assert_eq!(disabled_scope.project_id, "pr_disabled");
    assert!(!disabled_scope.project_is_enabled);
    assert!(!disabled_scope.key_is_enabled);
    assert_eq!(disabled_scope.owner_user_id, None);
    assert_eq!(disabled_scope.expires_at, None);
    assert!(!disabled_scope.transparent_injection_enabled);
    assert!(!disabled_scope.is_active_at(now_utc));
    assert!(
        views
            .api_keys
            .get_api_key_scope("ak_missing")
            .await
            .expect("get missing key")
            .is_none()
    );

    // 7d. CePromptAdmissionView（验证同事务 FOR KEY SHARE 真正锁行防止并发删除）。
    sqlx::query(
        "INSERT INTO prompt_admissions ( \
             id, principal, ordinal, history_count, prefix_digest, controls_digest, \
             created_at, conversation_id, conversation_created_at, logical_turn_id, logical_turn_created_at \
         ) VALUES ( \
             'pa_lock_test', 'api-key:ak_active', 0, 0, 'pref_1', 'ctrl_1', \
             now(), 'conv_1', now(), 'turn_1', now() \
         )",
    )
    .execute(pool.primary())
    .await
    .expect("seed prompt_admissions");

    let mut pin_tx = pool.begin_tx().await.expect("begin admission pin tx");
    let matched = views
        .prompt_admissions
        .verify_and_pin_admission(&mut pin_tx, "pa_lock_test", "api-key:ak_active", "conv_1")
        .await
        .expect("verify_and_pin_admission");
    assert!(matched, "matching admission must return true");

    let wrong_conv = views
        .prompt_admissions
        .verify_and_pin_admission(
            &mut pin_tx,
            "pa_lock_test",
            "api-key:ak_active",
            "conv_other",
        )
        .await
        .expect("mismatched conversation_id");
    assert!(!wrong_conv);

    // 并发连接在 pin_tx 未提交前尝试 DELETE 该行并设 lock_timeout=150ms，必须被 FOR KEY SHARE 阻塞！
    let mut del_tx = pool
        .primary()
        .begin()
        .await
        .expect("begin competing delete tx");
    sqlx::query("SET LOCAL lock_timeout = '150ms'")
        .execute(&mut *del_tx)
        .await
        .expect("set lock_timeout");
    let del_res = sqlx::query("DELETE FROM prompt_admissions WHERE id = 'pa_lock_test'")
        .execute(&mut *del_tx)
        .await;
    assert!(
        del_res.is_err(),
        "DELETE on prompt_admissions must be blocked while FOR KEY SHARE is held"
    );
    del_tx
        .rollback()
        .await
        .expect("rollback competing delete tx");

    pin_tx.commit().await.expect("commit pin_tx");

    // 事务释放 FOR KEY SHARE 后，DELETE 立即成功。
    let deleted = sqlx::query("DELETE FROM prompt_admissions WHERE id = 'pa_lock_test'")
        .execute(pool.primary())
        .await
        .expect("delete after FOR KEY SHARE release");
    assert_eq!(deleted.rows_affected(), 1);

    // 清理本节测试数据，保证同库可重复执行。
    sqlx::query("DELETE FROM api_keys WHERE id IN ('ak_active', 'ak_expired', 'ak_disabled')")
        .execute(pool.primary())
        .await
        .expect("cleanup api_keys");
    sqlx::query("DELETE FROM projects WHERE id = 'pr_disabled'")
        .execute(pool.primary())
        .await
        .expect("cleanup projects");
    sqlx::query(
        "DELETE FROM admin_sessions WHERE id IN ('sess_valid', 'sess_revoked', 'sess_expired', 'sess_stale')",
    )
    .execute(pool.primary())
    .await
    .expect("cleanup admin_sessions");
}

async fn verify_partition_maintainer(pool: &DbPool) {
    let maintainer = PartitionMaintainer::new(pool.direct().clone());

    // 8a. 验证全部 18 张社区版分区表均无 DEFAULT 分区且无残留 pending detach。
    for daily in CE_DAILY_PARTITION_TABLES {
        assert!(
            !maintainer
                .has_default_partition(daily)
                .await
                .expect("check daily default partition"),
            "daily table {daily} must not have a DEFAULT partition"
        );
        assert!(
            maintainer
                .list_pending_detach_partitions(daily)
                .await
                .expect("list pending detach")
                .is_empty()
        );
    }
    for monthly in CE_MONTHLY_PARTITION_TABLES {
        assert!(
            !maintainer
                .has_default_partition(monthly.parent_table)
                .await
                .expect("check monthly default partition"),
            "monthly table {} must not have a DEFAULT partition",
            monthly.parent_table
        );
    }

    // 8b. 预建一个远期单日测试分区（2030-01-15），核验倾斜列 attstattarget = 1000 补发与逆向 FK DETACH CONCURRENTLY。
    let test_day = NaiveDate::from_ymd_opt(2030, 1, 15).expect("test_day");
    for spec in CE_DAILY_PARTITION_SPECS {
        let created = maintainer
            .ensure_daily_partitions(spec, test_day, test_day)
            .await
            .expect("ensure future daily partition via PartitionSpec");
        assert_eq!(created, vec![format!("{}_p20300115", spec.parent_table)]);
    }

    let stat_target: i16 = sqlx::query_scalar(
        "SELECT attstattarget \
         FROM pg_attribute \
         WHERE attrelid = 'interaction_observations_p20300115'::regclass \
           AND attname = 'project_id'",
    )
    .fetch_one(pool.direct())
    .await
    .expect("query attstattarget on newly created child partition");
    assert_eq!(
        stat_target, 1000,
        "PartitionMaintainer must mirror SET STATISTICS 1000 onto new leaf partitions"
    );

    // 按逆向 FK 顺序逐一执行无锁 DETACH PARTITION CONCURRENTLY + DROP。
    for daily in CE_DAILY_DETACH_ORDER {
        let child = format!("{daily}_p20300115");
        maintainer
            .detach_and_drop_partition_concurrently(daily, &child)
            .await
            .unwrap_or_else(|e| panic!("detach {child} from {daily} failed: {e}"));
    }

    // 8c. 验证月分区按外键顺序预建与 DETACH CONCURRENTLY（涵盖 worker_telemetry_gpu_buckets -> worker_telemetry_buckets 与 audit_events）。
    let future_base = Utc
        .with_ymd_and_hms(2031, 6, 1, 0, 0, 0)
        .single()
        .expect("future_base");
    for spec in CE_MONTHLY_PARTITION_TABLES {
        let created_months = maintainer
            .ensure_monthly_partitions(spec, future_base)
            .await
            .expect("ensure future monthly partitions");
        assert_eq!(created_months.len(), (spec.lookahead_units + 1) as usize);
    }
    let audit_stat: i16 = sqlx::query_scalar(
        "SELECT attstattarget \
         FROM pg_attribute \
         WHERE attrelid = 'audit_events_p203106'::regclass \
           AND attname = 'action'",
    )
    .fetch_one(pool.direct())
    .await
    .expect("query audit_events attstattarget");
    assert_eq!(audit_stat, 1000);

    for parent in CE_MONTHLY_DETACH_ORDER {
        for ym in ["203106", "203107", "203108"] {
            let child = format!("{parent}_p{ym}");
            maintainer
                .detach_and_drop_partition_concurrently(parent, &child)
                .await
                .unwrap_or_else(|e| panic!("detach monthly {child} failed: {e}"));
        }
    }
}
