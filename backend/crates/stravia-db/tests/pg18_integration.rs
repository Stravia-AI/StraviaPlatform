//! 真实 PostgreSQL 18.7 端到端集成测试。
//!
//! 通过 `STRAVIA_TEST_PG18_URL` 指向隔离的本地 PG 18 测试库执行；
//! 可选设置 `STRAVIA_TEST_EE_BASELINE_SQL` 指向外部 `ee_0001_baseline.sql` 路径，
//! 用于在测试期联立核验 18 条跨社区版外键（不提交 EE SQL 至社区版仓库）。

use std::time::Duration;

use chrono::{NaiveDate, TimeZone, Utc};
use serde_json::json;
use sqlx_pg as sqlx;
use stravia_db::partition_maintainer::{
    CE_DAILY_DETACH_ORDER, CE_DAILY_PARTITION_TABLES, CE_MONTHLY_PARTITION_TABLES,
    PartitionMaintainer,
};
use stravia_db::{
    DbPool, PgNotifyHub, PgNotifySignal, PgPoolConfig, apply_ce_baseline, apply_schema_extension,
};
use stravia_runtime_contract::db::{DbError, DbValue, ExtensionTx};
use stravia_runtime_contract::replica_lease::{
    LeaseError, ReplicaLease, ReplicaLeaseRegistration, ReplicaRole,
};
use stravia_runtime_contract::schema_extension::{HostSchemaExtension, SchemaMigration};
use uuid::Uuid;

fn pg18_url() -> String {
    std::env::var("STRAVIA_TEST_PG18_URL")
        .expect("STRAVIA_TEST_PG18_URL must be set to an isolated PostgreSQL 18 test database")
}

/// 辅助结构体：测试内从外部只读文件加载 EE 基线，验证 `HostSchemaExtension` 双账本与 18 条跨 CE 外键。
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

    // 3d. 可选：读取外部报告目录 ee_0001_baseline.sql 验证 HostSchemaExtension 与 18 条跨 CE 外键。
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
            cross_ce_fk_count, 18,
            "expected exactly 18 cross-CE foreign keys (15 active + 3 reserved)"
        );

        let total_not_valid: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM pg_constraint WHERE NOT convalidated")
                .fetch_one(pool.direct())
                .await
                .expect("query convalidated after EE");
        assert_eq!(total_not_valid, 0);
    }

    // 4. 验证 ExtensionTx 全类型读写 round-trip、NULL 绑定、SQLSTATE 映射与回滚。
    verify_extension_tx_roundtrip_and_rollback(&pool).await;

    // 5. 验证 PgNotifyHub 独立监听连接收发广播与取消监听。
    verify_notify_hub(&pool).await;

    // 6. 验证 PgReplicaLease：acquire / heartbeat / is_replica_alive / 过期接管 / release。
    verify_replica_lease(&pool).await;

    // 7. 验证 4 个 CeDomainViews 真实 SQL（含 CePromptAdmissionView 同事务 FOR KEY SHARE 锁）。
    verify_domain_views(&pool).await;

    // 8. 验证 PartitionMaintainer：17 张表零 DEFAULT、预建新分区 + 统计目标补发 + DETACH CONCURRENTLY。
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
            "SELECT flag, s32, payload, ts FROM _test_ext_tx_types WHERE id = $1",
            &[DbValue::Uuid(null_id)],
        )
        .await
        .expect("fetch null row")
        .expect("null row must exist");
    assert_eq!(null_row.get_opt_bool("flag").expect("opt bool"), None);
    assert_eq!(null_row.get_opt_i32("s32").expect("opt i32"), None);
    assert_eq!(null_row.get_opt_json("payload").expect("opt json"), None);
    assert_eq!(null_row.get_opt_timestamptz("ts").expect("opt ts"), None);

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
}

async fn verify_notify_hub(pool: &DbPool) {
    let hub = pool
        .connect_notify_hub()
        .await
        .expect("connect PgNotifyHub");
    let mut sub_a = hub.subscribe();
    let mut sub_b = hub.subscribe();

    hub.listen("stravia_pr11_events")
        .await
        .expect("listen on channel");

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

    hub.unlisten("stravia_pr11_events")
        .await
        .expect("unlisten channel");
    PgNotifyHub::notify(pool.primary(), "stravia_pr11_events", r#"{"rev":2}"#)
        .await
        .expect("send notify after unlisten");
    let after_unlisten = tokio::time::timeout(Duration::from_millis(200), sub_a.recv()).await;
    assert!(
        after_unlisten.is_err(),
        "must not receive notifications after unlisten"
    );

    hub.shutdown().await;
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

    // 模拟 replica-b 失联过期 -> is_replica_alive = false -> prune_expired -> 接管重入。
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
    let pruned = lease_a.prune_expired().await.expect("prune expired");
    assert_eq!(pruned, 1);

    // 过期清理后 replica-b 尝试直接 heartbeat 应明确返回 NotHeld，而重新 acquire 可成功接管。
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
        .verify_admin_session("hash_valid", now_ms)
        .await
        .expect("verify valid admin session")
        .expect("valid session must return principal");
    assert_eq!(valid.session_id, "sess_valid");
    assert_eq!(valid.username.as_deref(), Some("root-admin"));
    assert_eq!(valid.credential_revision, 2);

    for bad_hash in ["hash_revoked", "hash_expired", "hash_stale", "hash_missing"] {
        let rejected = views
            .admin_auth
            .verify_admin_session(bad_hash, now_ms)
            .await
            .expect("verify rejected session");
        assert!(rejected.is_none(), "expected None for {bad_hash}");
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

    // 7c. CeApiKeyView
    sqlx::query(
        "INSERT INTO api_keys (id, token, name, project_id, owner_user_id, is_enabled) \
         VALUES \
             ('ak_active',   'tok_active',   'Active Key',   'default',     'usr_dev_1', TRUE), \
             ('ak_disabled', 'tok_disabled', 'Disabled Key', 'pr_disabled', NULL,        FALSE)",
    )
    .execute(pool.primary())
    .await
    .expect("seed api_keys");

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
}

async fn verify_partition_maintainer(pool: &DbPool) {
    let maintainer = PartitionMaintainer::new(pool.direct().clone());

    // 8a. 验证全部 17 张社区版分区表均无 DEFAULT 分区（D3 硬规则）。
    for daily in CE_DAILY_PARTITION_TABLES {
        assert!(
            !maintainer
                .has_default_partition(daily)
                .await
                .expect("check daily default partition"),
            "daily table {daily} must not have a DEFAULT partition"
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
    for daily in CE_DAILY_PARTITION_TABLES {
        let created = maintainer
            .ensure_daily_partitions(daily, test_day, test_day)
            .await
            .expect("ensure future daily partition");
        assert_eq!(created, vec![format!("{daily}_p20300115")]);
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

    // 8c. 验证月分区预建与 DETACH CONCURRENTLY（以 audit_events 为例）。
    let audit_spec = CE_MONTHLY_PARTITION_TABLES
        .iter()
        .find(|s| s.parent_table == "audit_events")
        .expect("audit_events spec");
    let future_base = Utc
        .with_ymd_and_hms(2031, 6, 1, 0, 0, 0)
        .single()
        .expect("future_base");
    let created_months = maintainer
        .ensure_monthly_partitions(audit_spec, future_base)
        .await
        .expect("ensure future audit_events monthly partitions");
    assert_eq!(created_months.len(), 3);
    for child in created_months {
        maintainer
            .detach_and_drop_partition_concurrently("audit_events", &child)
            .await
            .unwrap_or_else(|e| panic!("detach monthly {child} failed: {e}"));
    }
}
