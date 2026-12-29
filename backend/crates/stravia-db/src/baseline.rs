//! PostgreSQL 18 Clean-Slate 基线 Schema（`0001_baseline.sql`）与扩展迁移引导器。
//!
//! 遵循 ADR-0110 独立账本隔离：社区版记录于 `_stravia_migrations`，各 [`HostSchemaExtension`]
//! （如专业版 `"ee"`）在自身 `advisory_lock_key()` 下独立记录于 `ledger_table()`
//! （如 `_stravia_ee_migrations`）。
//!
//! 原子性与锁安全保障：
//! 1. 从 `pool.direct()` 获取连接后立即 `detach()` 脱离连接池，在独立物理连接上获取会话级
//!    咨询锁；无论成功、出错、解锁失败还是调用方在 `await` 期间取消 Future，连接均显式关闭
//!    或随 drop 断连，PostgreSQL 立即自动释放会话级咨询锁，绝不将持锁连接归还连接池。
//! 2. 每条迁移脚本与账本 `INSERT` 处于同一个事务中（`0001_baseline.sql` 与 EE 扩展基线均
//!    不含顶层 `BEGIN`/`COMMIT` 与 `CONCURRENTLY` DDL），避免 DDL 成功而账本写入失败造成半迁移状态。

use std::time::Instant;

use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection, Row};
use sqlx_pg as sqlx;
use stravia_runtime_contract::db::DbError;
use stravia_runtime_contract::schema_extension::{HostSchemaExtension, SchemaMigration};

use crate::extension_tx::map_sqlx_error;
use crate::pool::DbPool;

/// 社区版 Clean-Slate PostgreSQL 18 基线 DDL 正文（原样内嵌）。
pub const CE_BASELINE_V2_SQL: &str =
    include_str!("../../../migrations/postgres-v2/0001_baseline.sql");

pub(crate) const CE_MIGRATIONS: &[SchemaMigration] = &[
    SchemaMigration {
        version: 1,
        description: "0001_baseline",
        sql: CE_BASELINE_V2_SQL,
        sha256: "",
    },
    SchemaMigration {
        version: 2,
        description: "0002_allowance_v2",
        sql: include_str!("../../../migrations/postgres-v2/0002_allowance_v2.sql"),
        sha256: "",
    },
    SchemaMigration {
        version: 3,
        description: "0003_provider_model_fingerprints",
        sql: include_str!("../../../migrations/postgres-v2/0003_provider_model_fingerprints.sql"),
        sha256: "",
    },
    SchemaMigration {
        version: 4,
        description: "0004_fix_outbound_proxy_default",
        sql: include_str!("../../../migrations/postgres-v2/0004_fix_outbound_proxy_default.sql"),
        sha256: "",
    },
    SchemaMigration {
        version: 5,
        description: "0005_observation_event_order",
        sql: include_str!("../../../migrations/postgres-v2/0005_observation_event_order.sql"),
        sha256: "",
    },
    SchemaMigration {
        version: 6,
        description: "0006_observation_key_owner",
        sql: include_str!("../../../migrations/postgres-v2/0006_observation_key_owner.sql"),
        sha256: "",
    },
    SchemaMigration {
        version: 7,
        description: "0007_observation_progress",
        sql: include_str!("../../../migrations/postgres-v2/0007_observation_progress.sql"),
        sha256: "",
    },
    SchemaMigration {
        version: 8,
        description: "0008_cross_day_run_lineage",
        sql: include_str!("../../../migrations/postgres-v2/0008_cross_day_run_lineage.sql"),
        sha256: "",
    },
    SchemaMigration {
        version: 9,
        description: "0009_perf_indexes_and_lineage",
        sql: include_str!("../../../migrations/postgres-v2/0009_perf_indexes_and_lineage.sql"),
        sha256: "",
    },
    SchemaMigration {
        version: 10,
        description: "0010_window_shards",
        sql: include_str!("../../../migrations/postgres-v2/0010_window_shards.sql"),
        sha256: "",
    },
    SchemaMigration {
        version: 11,
        description: "0011_history_100x_indexes",
        sql: include_str!("../../../migrations/postgres-v2/0011_history_100x_indexes.sql"),
        sha256: "",
    },
    SchemaMigration {
        version: 12,
        description: "0012_tool_lineage_projection",
        sql: include_str!("../../../migrations/postgres-v2/0012_tool_lineage_projection.sql"),
        sha256: "",
    },
];

/// 社区版迁移账本表名。
pub const CE_MIGRATION_LEDGER_TABLE: &str = "_stravia_migrations";

/// 社区版迁移会话级咨询锁键（ASCII `"STRAVIAC"`）。
pub const CE_MIGRATION_ADVISORY_LOCK_KEY: i64 = 0x5354_5241_5649_4143;

/// 基线引导执行结果摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineApplyReport {
    /// 是否本次实际执行了 `0001_baseline.sql`（若此前已存在且校验和匹配则为 `false`）。
    pub applied_now: bool,
    pub version: i64,
    pub sha256: String,
}

/// 计算任意 SQL 文本的 lowercase hex SHA-256 校验和。
pub fn sha256_hex(content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    hex::encode(hasher.finalize())
}

/// 计算社区版基线 SQL 的 SHA-256 校验和。
pub fn ce_baseline_sha256() -> String {
    sha256_hex(CE_BASELINE_V2_SQL)
}

/// 仅供 `legacy_upgrade` 在已持锁的独立会话中核对；该调用迁移后收回可见性。
/// 其他调用方使用 [`DbPool::check_ce_migrations_applied`]。
pub async fn check_ce_migrations_applied(conn: &mut PgConnection) -> Result<bool, DbError> {
    static EXPECTED: std::sync::LazyLock<Vec<(i64, String)>> = std::sync::LazyLock::new(|| {
        CE_MIGRATIONS
            .iter()
            .map(|m| (m.version, sha256_hex(m.sql)))
            .collect()
    });
    let applied: Vec<(i64, String)> =
        sqlx::query_as("SELECT version, checksum FROM _stravia_migrations ORDER BY version")
            .fetch_all(conn)
            .await
            .map_err(map_sqlx_error)?;
    Ok(applied == *EXPECTED)
}

/// 依次应用社区版基线及增量迁移，报告仍只描述基线。
pub async fn apply_ce_baseline(pool: &DbPool) -> Result<BaselineApplyReport, DbError> {
    let checksum = ce_baseline_sha256();
    let applied = apply_migrations_under_lock(
        pool,
        CE_MIGRATION_LEDGER_TABLE,
        CE_MIGRATION_ADVISORY_LOCK_KEY,
        CE_MIGRATIONS,
        Some(&checksum),
    )
    .await?;

    Ok(BaselineApplyReport {
        applied_now: applied.contains(&1),
        version: 1,
        sha256: checksum,
    })
}

/// 在扩展声明的 `advisory_lock_key()` 与独立 `ledger_table()` 下幂等执行 [`HostSchemaExtension`]。
///
/// 返回本次新应用的迁移版本号列表（按升序）。
pub async fn apply_schema_extension(
    pool: &DbPool,
    extension: &dyn HostSchemaExtension,
) -> Result<Vec<i64>, DbError> {
    apply_migrations_under_lock(
        pool,
        extension.ledger_table(),
        extension.advisory_lock_key(),
        extension.migrations(),
        None,
    )
    .await
}

async fn apply_migrations_under_lock(
    pool: &DbPool,
    ledger_table: &str,
    advisory_lock_key: i64,
    migrations: &[SchemaMigration],
    override_first_sha256: Option<&str>,
) -> Result<Vec<i64>, DbError> {
    validate_sql_identifier("ledger_table", ledger_table)?;
    validate_migration_versions(migrations)?;

    let pool_conn = pool.direct().acquire().await.map_err(map_sqlx_error)?;
    // 脱离连接池：即使 Future 在中途取消或解锁失败，drop 即关闭物理连接，自动释放会话咨询锁，绝不污染池。
    let mut conn = pool_conn.detach();
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(advisory_lock_key)
        .execute(&mut conn)
        .await
        .map_err(map_sqlx_error)?;

    let run_result =
        run_migrations_on_locked_conn(&mut conn, ledger_table, migrations, override_first_sha256)
            .await;

    let unlock_res = sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock($1)")
        .bind(advisory_lock_key)
        .fetch_one(&mut conn)
        .await;
    match &unlock_res {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!(
                advisory_lock_key,
                ledger_table,
                "pg_advisory_unlock returned false; closing detached migration connection"
            );
        }
        Err(unlock_err) => {
            tracing::warn!(
                %unlock_err,
                advisory_lock_key,
                ledger_table,
                "failed to release migration advisory lock; closing detached migration connection"
            );
        }
    }

    if let Err(close_err) = conn.close().await {
        tracing::debug!(
            %close_err,
            ledger_table,
            "closing detached migration connection returned error"
        );
    }

    let applied = run_result?;
    if let Err(unlock_err) = unlock_res {
        return Err(map_sqlx_error(unlock_err));
    }
    Ok(applied)
}

async fn run_migrations_on_locked_conn(
    conn: &mut PgConnection,
    ledger_table: &str,
    migrations: &[SchemaMigration],
    override_first_sha256: Option<&str>,
) -> Result<Vec<i64>, DbError> {
    let create_ledger_sql = format!(
        "CREATE TABLE IF NOT EXISTS {ledger_table} ( \
             version      BIGINT      PRIMARY KEY, \
             description  TEXT        NOT NULL, \
             checksum     TEXT        NOT NULL, \
             applied_at   TIMESTAMPTZ NOT NULL DEFAULT now(), \
             execution_ms BIGINT      NOT NULL CHECK (execution_ms >= 0) \
         )"
    );
    // ledger_table 已通过 validate_sql_identifier 严格白名单校验（仅 [a-z0-9_]，首字符非数字）。
    sqlx::raw_sql(sqlx::AssertSqlSafe(create_ledger_sql))
        .execute(&mut *conn)
        .await
        .map_err(map_sqlx_error)?;

    let select_sql = format!("SELECT checksum FROM {ledger_table} WHERE version = $1");
    let insert_sql = format!(
        "INSERT INTO {ledger_table} (version, description, checksum, execution_ms) \
         VALUES ($1, $2, $3, $4)"
    );

    let mut applied_versions = Vec::new();
    for (idx, migration) in migrations.iter().enumerate() {
        let computed = sha256_hex(migration.sql);
        let expected_sha = if idx == 0 {
            override_first_sha256.unwrap_or(migration.sha256)
        } else {
            migration.sha256
        };
        if !expected_sha.is_empty() && expected_sha != computed {
            return Err(DbError::Other(format!(
                "migration v{} ('{}') declared sha256 mismatch: expected {}, computed {}",
                migration.version, migration.description, expected_sha, computed
            )));
        }

        let existing = sqlx::query(sqlx::AssertSqlSafe(select_sql.as_str()))
            .bind(migration.version)
            .fetch_optional(&mut *conn)
            .await
            .map_err(map_sqlx_error)?;

        if let Some(row) = existing {
            let stored_checksum: String = row.try_get("checksum").map_err(map_sqlx_error)?;
            if stored_checksum != computed {
                return Err(DbError::Other(format!(
                    "migration v{} in '{ledger_table}' checksum mismatch: database has {stored_checksum}, binary has {computed}",
                    migration.version
                )));
            }
            continue;
        }

        let started = Instant::now();
        // 单事务包裹 DDL 与账本 INSERT：任一步失败整体回滚，杜绝半应用无账本状态。
        let mut tx = conn.begin().await.map_err(map_sqlx_error)?;
        // 只限定 CE 基线显式命名的操作符类，不把外部 schema 加入业务 search_path。
        // btree_gin / btree_gist 的默认操作符类由 PG 按类型和访问方法查找；
        // 尚未安装的扩展仍由基线安装到当前 schema。账本始终校验原始脚本。
        let mut ddl = std::borrow::Cow::Borrowed(migration.sql);
        if idx == 0
            && override_first_sha256.is_some()
            && let Some(schema) = sqlx::query_scalar::<_, String>(
                "SELECT pg_catalog.quote_ident(n.nspname) FROM pg_catalog.pg_extension e
                 JOIN pg_catalog.pg_namespace n ON n.oid=e.extnamespace WHERE e.extname='pg_trgm'",
            )
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_sqlx_error)?
        {
            ddl = std::borrow::Cow::Owned(migration.sql.replace(
                "search_text gin_trgm_ops",
                &format!("search_text {schema}.gin_trgm_ops"),
            ));
        }
        sqlx::raw_sql(sqlx::AssertSqlSafe(ddl.as_ref()))
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;
        let elapsed_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);

        sqlx::query(sqlx::AssertSqlSafe(insert_sql.as_str()))
            .bind(migration.version)
            .bind(migration.description)
            .bind(&computed)
            .bind(elapsed_ms)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;

        tx.commit().await.map_err(map_sqlx_error)?;
        applied_versions.push(migration.version);
    }

    Ok(applied_versions)
}

fn validate_migration_versions(migrations: &[SchemaMigration]) -> Result<(), DbError> {
    let mut prev: Option<i64> = None;
    for migration in migrations {
        if migration.version <= 0 {
            return Err(DbError::Other(format!(
                "migration version must be positive, got {} ('{}')",
                migration.version, migration.description
            )));
        }
        if let Some(last) = prev
            && migration.version <= last
        {
            return Err(DbError::Other(format!(
                "migration versions must be strictly ascending: {} followed by {} ('{}')",
                last, migration.version, migration.description
            )));
        }
        prev = Some(migration.version);
    }
    Ok(())
}

/// 严格校验 PostgreSQL 简单标识符（仅允许 ASCII 小写字母、数字与下划线，首字符不能为数字）。
pub(crate) fn validate_sql_identifier(kind: &str, ident: &str) -> Result<(), DbError> {
    if ident.is_empty() || ident.len() > 63 {
        return Err(DbError::Other(format!(
            "invalid {kind} identifier '{ident}': length must be in 1..=63"
        )));
    }
    let bytes = ident.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0] == b'_') {
        return Err(DbError::Other(format!(
            "invalid {kind} identifier '{ident}': must start with lowercase ASCII letter or '_'"
        )));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
    {
        return Err(DbError::Other(format!(
            "invalid {kind} identifier '{ident}': only lowercase ASCII letters, digits and '_' are allowed"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "test-harness")]
    #[tokio::test]
    #[ignore = "requires isolated PostgreSQL 18"]
    async fn upgrade_0007_preserves_checksums_and_parent_index() {
        let cluster = crate::test_harness::LocalPg18Cluster::start().unwrap();
        let pool = DbPool::connect(crate::PgPoolConfig::server(cluster.admin_url()))
            .await
            .unwrap();
        let versions = apply_migrations_under_lock(
            &pool,
            CE_MIGRATION_LEDGER_TABLE,
            CE_MIGRATION_ADVISORY_LOCK_KEY,
            &CE_MIGRATIONS[..7],
            Some(&ce_baseline_sha256()),
        )
        .await
        .unwrap();
        assert_eq!(versions, [1, 2, 3, 4, 5, 6, 7]);
        let fk = "SELECT EXISTS(SELECT FROM pg_constraint WHERE conrelid='inference_run_observations'::regclass AND conname='inference_run_observations_partition_day_parent_run_id_fkey')";
        assert!(
            sqlx::query_scalar::<_, bool>(fk)
                .fetch_one(pool.primary())
                .await
                .unwrap()
        );
        assert!(!apply_ce_baseline(&pool).await.unwrap().applied_now);
        assert!(pool.check_ce_migrations_applied().await.unwrap());
        assert!(
            !sqlx::query_scalar::<_, bool>(fk)
                .fetch_one(pool.primary())
                .await
                .unwrap()
        );
        assert!(sqlx::query_scalar::<_,bool>("SELECT to_regclass('idx_inference_runs_parent') IS NOT NULL AND EXISTS(SELECT FROM pg_constraint WHERE conrelid='inference_run_observations'::regclass AND confrelid='interaction_observations'::regclass)").fetch_one(pool.primary()).await.unwrap());
    }

    #[test]
    fn registered_ce_migrations_are_ordered() {
        validate_migration_versions(CE_MIGRATIONS).expect("ordered CE migrations");
        assert!(
            CE_MIGRATIONS
                .iter()
                .map(|migration| migration.version)
                .eq(1..=12)
        );
    }

    #[test]
    fn baseline_sql_is_embedded_and_non_empty() {
        assert!(CE_BASELINE_V2_SQL.contains("CREATE TABLE replica_leases"));
        assert!(CE_BASELINE_V2_SQL.contains("CREATE TABLE audit_events"));
        assert_eq!(ce_baseline_sha256().len(), 64);
    }

    #[test]
    fn sql_identifier_validator_blocks_injection() {
        assert!(validate_sql_identifier("ledger", "_stravia_migrations").is_ok());
        assert!(validate_sql_identifier("ledger", "_stravia_ee_migrations").is_ok());
        assert!(validate_sql_identifier("ledger", "bad; DROP TABLE x").is_err());
        assert!(validate_sql_identifier("ledger", "1leading_digit").is_err());
        assert!(validate_sql_identifier("ledger", "UpperCase").is_err());
        assert!(validate_sql_identifier("ledger", "").is_err());
    }

    #[test]
    fn migration_versions_must_be_positive_and_strictly_ascending() {
        let m1 = SchemaMigration {
            version: 1,
            description: "v1",
            sql: "SELECT 1;",
            sha256: "",
        };
        let m2 = SchemaMigration {
            version: 2,
            description: "v2",
            sql: "SELECT 2;",
            sha256: "",
        };
        assert!(validate_migration_versions(&[m1, m2]).is_ok());
        assert!(validate_migration_versions(&[m2, m1]).is_err());
        assert!(validate_migration_versions(&[m1, m1]).is_err());
        assert!(
            validate_migration_versions(&[SchemaMigration {
                version: 0,
                description: "v0",
                sql: "SELECT 0;",
                sha256: "",
            }])
            .is_err()
        );
    }
}
