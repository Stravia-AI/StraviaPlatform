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
//! 2. 常规迁移与账本 `INSERT` 同事务。0013..0016、0018 先在维护锁下分批提交可续跑的准备段，
//!    最后核验或发布与账本写入同事务；账本仍校验完整文件。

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

const OBS_DETACH_SQL: &str = include_str!("../../../migrations/postgres-v2/0013_obs_detach_o1.sql");
const TAIL_INDEX_SQL: &str =
    include_str!("../../../migrations/postgres-v2/0014_tail_source_index.sql");
const OBS_INDEX_SQL: &str =
    include_str!("../../../migrations/postgres-v2/0015_observation_keys_and_members.sql");
const TURN_ARRAYS_SQL: &str =
    include_str!("../../../migrations/postgres-v2/0016_turn_content_arrays_and_xid_gc.sql");
const OBS_ARRAYS_SQL: &str =
    include_str!("../../../migrations/postgres-v2/0018_fold_obs_event_contents.sql");
const BLAKE3_SQL: &str =
    include_str!("../../../migrations/postgres-v2/0019_blake3_digests_and_hot_params.sql");
const ATOMIC_LEDGER: &str = "-- CE_ATOMIC_LEDGER";

// 直接复用持久帧实现，避免 db -> observation -> db 的 crate 循环。
#[path = "../../stravia-observation/src/storage_codec.rs"]
#[allow(dead_code)]
mod storage_codec;

use stravia_runtime_contract::protocol::ir::canonical::blake3_slices;

const CONTENT_DOMAIN: &[u8] = b"stravia.content.v1\0";
pub fn content_digest(format: u8, raw: &[u8]) -> [u8; 32] {
    blake3_slices(&[CONTENT_DOMAIN, &[format], raw])
}

/// 仅在升级边界接受旧摘要。v1 桥接程序可能刚完成旧库的正文归一化。
pub fn upgrade_content_digest(
    format: i64,
    len: i64,
    body: &[u8],
    old: &[u8],
) -> anyhow::Result<[u8; 32]> {
    anyhow::ensure!(matches!(format, 0 | 1), "invalid content format");
    let raw = storage_codec::decode(body)?;
    anyhow::ensure!(usize::try_from(len)? == raw.len(), "invalid content length");
    let digest = content_digest(format as u8, &raw);
    if digest != old {
        let sha = Sha256::new()
            .chain_update(CONTENT_DOMAIN)
            .chain_update([format as u8])
            .chain_update(&raw)
            .finalize();
        anyhow::ensure!(sha.as_slice() == old, "invalid legacy content digest");
    }
    Ok(digest)
}

/// 在调用方事务内生成一对一映射。有效旧行已按 (scope, format, raw) 去重，
/// 不改任何 ID；意外冲突由唯一约束中止整次升级，绝不猜测或合并不同正文。
pub async fn stage_content_digests(
    conn: &mut PgConnection,
    v1: bool,
    check: impl Fn() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    if v1 {
        sqlx::raw_sql("CREATE UNIQUE INDEX ON _stravia_v1_contents ((id::bigint)); CREATE TEMP VIEW stravia_source_0019 AS SELECT id::bigint, format::bigint, raw_len::bigint, body::bytea, digest::bytea FROM _stravia_v1_contents").execute(&mut *conn).await?;
    } else {
        sqlx::raw_sql("LOCK TABLE contents IN SHARE ROW EXCLUSIVE MODE; CREATE TEMP VIEW stravia_source_0019 AS SELECT id,format::bigint,raw_len,body,digest FROM contents").execute(&mut *conn).await?;
    }
    sqlx::query("CREATE TEMP TABLE stravia_digest_0019(id bigint PRIMARY KEY, digest bytea NOT NULL) ON COMMIT DROP").execute(&mut *conn).await?;
    type DigestSourceRow = (i64, i64, i64, Option<Vec<u8>>, Vec<u8>);
    let mut last = None;
    let mut processed = 0usize;
    loop {
        check()?;
        // 只探查薄元数据，首个超预算单元独占一批；不把整张表的 TOAST 拉进内存。
        let rows: Vec<DigestSourceRow> = sqlx::query_as(
            "WITH batch AS MATERIALIZED (SELECT id,raw_len FROM pg_temp.stravia_source_0019
             WHERE id >= coalesce($1, '-9223372036854775808'::bigint) ORDER BY id LIMIT 512),
             sizes AS (SELECT id,sum(raw_len) OVER (ORDER BY id) AS bytes,row_number() OVER (ORDER BY id) AS n FROM batch)
             SELECT c.id,c.format,c.raw_len,c.body,c.digest FROM sizes JOIN pg_temp.stravia_source_0019 c USING(id)
             WHERE n=1 OR bytes<=8388608 ORDER BY c.id")
            .bind(last).fetch_all(&mut *conn).await?;
        if rows.is_empty() {
            break;
        }
        let (ids, hashes) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let mut ids = Vec::with_capacity(rows.len());
            let mut hashes = Vec::with_capacity(rows.len());
            for (id, format, len, body, old) in rows {
                let body = body.ok_or_else(|| {
                    anyhow::anyhow!("external content {id} requires materialization before upgrade")
                })?;
                let hash = upgrade_content_digest(format, len, &body, &old)
                    .map_err(|error| anyhow::anyhow!("content {id}: {error}"))?;
                ids.push(id);
                hashes.push(hash.to_vec());
            }
            Ok((ids, hashes))
        })
        .await??;
        sqlx::query("INSERT INTO pg_temp.stravia_digest_0019 SELECT * FROM unnest($1::bigint[],$2::bytea[])").bind(&ids).bind(hashes).execute(&mut *conn).await?;
        processed += ids.len();
        tracing::info!(processed, "Staged shared content digests (uncommitted)");
        last = ids.last().and_then(|id| id.checked_add(1));
        if last.is_none() {
            break;
        }
    }
    sqlx::query("DROP VIEW pg_temp.stravia_source_0019")
        .execute(&mut *conn)
        .await?;
    if v1 {
        sqlx::query("ALTER TABLE _stravia_v1_contents ADD COLUMN legacy_digest bytea")
            .execute(&mut *conn)
            .await?;
        sqlx::query("UPDATE _stravia_v1_contents c SET legacy_digest=NULLIF(c.digest::bytea,m.digest), digest=m.digest::text FROM pg_temp.stravia_digest_0019 m WHERE c.id::bigint=m.id").execute(conn).await?;
    }
    Ok(())
}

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
    SchemaMigration {
        version: 13,
        description: "0013_obs_detach_o1",
        sql: OBS_DETACH_SQL,
        sha256: "",
    },
    SchemaMigration {
        version: 14,
        description: "0014_tail_source_index",
        sql: TAIL_INDEX_SQL,
        sha256: "",
    },
    SchemaMigration {
        version: 15,
        description: "0015_observation_keys_and_members",
        sql: OBS_INDEX_SQL,
        sha256: "",
    },
    SchemaMigration {
        version: 16,
        description: "0016_turn_content_arrays_and_xid_gc",
        sql: TURN_ARRAYS_SQL,
        sha256: "",
    },
    SchemaMigration {
        version: 17,
        description: "0017_drop_turn_node_contents",
        sql: include_str!("../../../migrations/postgres-v2/0017_drop_turn_node_contents.sql"),
        sha256: "",
    },
    SchemaMigration {
        version: 18,
        description: "0018_fold_obs_event_contents",
        sql: OBS_ARRAYS_SQL,
        sha256: "",
    },
    SchemaMigration {
        version: 19,
        description: "0019_blake3_digests_and_hot_params",
        sql: BLAKE3_SQL,
        sha256: "",
    },
    SchemaMigration {
        version: 20,
        description: "0020_incremental_turn_checkpoints",
        sql: include_str!("../../../migrations/postgres-v2/0020_incremental_turn_checkpoints.sql"),
        sha256: "",
    },
    SchemaMigration {
        version: 21,
        description: "0021_monthly_detach_and_rollups_part",
        sql: include_str!(
            "../../../migrations/postgres-v2/0021_monthly_detach_and_rollups_part.sql"
        ),
        sha256: "",
    },
    SchemaMigration {
        version: 22,
        description: "0022_provider_rpm",
        sql: include_str!("../../../migrations/postgres-v2/0022_provider_rpm.sql"),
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

    if ledger_table == CE_MIGRATION_LEDGER_TABLE
        && let Some(last) = migrations.last()
    {
        let newer: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT FROM _stravia_migrations WHERE version > $1)")
                .bind(last.version)
                .fetch_one(&mut *conn)
                .await
                .map_err(map_sqlx_error)?;
        if newer {
            return Err(DbError::Other(
                "database schema is newer than this binary".into(),
            ));
        }
    }
    let mut maintenance_locked = false;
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
        // 顶层 DO 分批释放叶锁；会话锁跨事务持有至全部迁移完成。
        let atomic_sql = if ledger_table == CE_MIGRATION_LEDGER_TABLE
            && matches!(
                migration.sql,
                OBS_DETACH_SQL | TAIL_INDEX_SQL | OBS_INDEX_SQL | TURN_ARRAYS_SQL | OBS_ARRAYS_SQL
            ) {
            let (prepare, verify) = migration
                .sql
                .split_once(ATOMIC_LEDGER)
                .ok_or_else(|| DbError::Other("missing migration verification boundary".into()))?;
            if !maintenance_locked {
                sqlx::query("SELECT pg_advisory_lock($1)")
                    .bind(crate::PARTITION_MAINTAINER_ADVISORY_LOCK_KEY)
                    .execute(&mut *conn)
                    .await
                    .map_err(map_sqlx_error)?;
                crate::PartitionMaintainer::recover_pending_days(conn).await?;
                maintenance_locked = true;
            }
            sqlx::raw_sql(sqlx::AssertSqlSafe(prepare))
                .execute(&mut *conn)
                .await
                .map_err(map_sqlx_error)?;
            verify
        } else {
            migration.sql
        };
        // 最终检查与账本 INSERT 同事务；失败后按目录续跑，不重复删除已移除的父键。
        let mut tx = conn.begin().await.map_err(map_sqlx_error)?;
        // 只限定 CE 基线显式命名的操作符类，不把外部 schema 加入业务 search_path。
        // btree_gin / btree_gist 的默认操作符类由 PG 按类型和访问方法查找；
        // 尚未安装的扩展仍由基线安装到当前 schema。账本始终校验原始脚本。
        let mut ddl = std::borrow::Cow::Borrowed(atomic_sql);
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
        if ledger_table == CE_MIGRATION_LEDGER_TABLE && migration.sql == BLAKE3_SQL {
            tracing::info!("Preparing shared content digests and table storage settings");
            if !maintenance_locked {
                sqlx::query("SELECT pg_advisory_xact_lock($1)")
                    .bind(crate::PARTITION_MAINTAINER_ADVISORY_LOCK_KEY)
                    .execute(&mut *tx)
                    .await
                    .map_err(map_sqlx_error)?;
            }
            stage_content_digests(&mut tx, false, || Ok(()))
                .await
                .map_err(|err| DbError::Other(format!("0019 content migration: {err}")))?;
            tracing::info!("Applying 0019 table and index changes");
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

    // 正常启动后维护器可能立即 try_lock；不等断连异步释放。异常和取消仍由脱池连接关闭兜底。
    if maintenance_locked {
        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(crate::PARTITION_MAINTAINER_ADVISORY_LOCK_KEY)
            .execute(&mut *conn)
            .await
            .map_err(map_sqlx_error)?;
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
        assert!(sqlx::query_scalar::<_,bool>("SELECT to_regclass('idx_inference_runs_parent') IS NOT NULL
            AND NOT EXISTS(SELECT FROM pg_constraint WHERE conrelid='inference_run_observations'::regclass AND confrelid='interaction_observations'::regclass)
            AND NOT EXISTS(SELECT FROM pg_inherits r WHERE r.inhparent='inference_run_observations'::regclass AND NOT EXISTS(
                SELECT FROM pg_constraint k JOIN pg_inherits i ON i.inhrelid=k.confrelid
                WHERE i.inhparent='interaction_observations'::regclass AND k.conrelid=r.inhrelid AND k.confdeltype='c' AND k.convalidated))").fetch_one(pool.primary()).await.unwrap());
    }

    #[cfg(feature = "test-harness")]
    #[tokio::test]
    #[ignore = "requires isolated PostgreSQL 18"]
    async fn upgrade_0019_rehashes_once_and_survives_disconnect() -> anyhow::Result<()> {
        let cluster = crate::test_harness::LocalPg18Cluster::start()?;
        let mut admin = PgConnection::connect(cluster.admin_url()).await?;
        sqlx::raw_sql(
            "CREATE SCHEMA private_ce; ALTER DATABASE postgres SET search_path=private_ce",
        )
        .execute(&mut admin)
        .await?;
        let pool = DbPool::connect(crate::PgPoolConfig::server(cluster.admin_url())).await?;
        apply_migrations_under_lock(
            &pool,
            CE_MIGRATION_LEDGER_TABLE,
            CE_MIGRATION_ADVISORY_LOCK_KEY,
            &CE_MIGRATIONS[..18],
            Some(&ce_baseline_sha256()),
        )
        .await?;
        let db = pool.primary();
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT current_schema()::text")
                .fetch_one(db)
                .await?,
            "private_ce"
        );
        let raw = vec![b'a'; 9 * 1024 * 1024];
        let encoded = storage_codec::encode(std::borrow::Cow::Borrowed(&raw))?;
        let old = Sha256::new()
            .chain_update(CONTENT_DOMAIN)
            .chain_update([0])
            .chain_update(&raw)
            .finalize();
        sqlx::query("INSERT INTO content_scopes(principal) VALUES ('one'),('two')")
            .execute(db)
            .await?;
        sqlx::query("INSERT INTO contents(scope_id,digest,format,raw_len,body) SELECT id,$1,0,$2,$3 FROM content_scopes")
            .bind(old.as_slice()).bind(raw.len() as i64).bind(encoded).execute(db).await?;
        sqlx::query("INSERT INTO contents(scope_id,digest,format,raw_len,body)
            SELECT 1,sha256($1::bytea || int4send(i)),0,4,int4send(i)||decode('0000000000040000000000000001','hex') FROM generate_series(1,1025) i")
            .bind([CONTENT_DOMAIN,&[0]].concat()).execute(db).await?;
        sqlx::raw_sql("INSERT INTO turn_nodes(id,scope_id,kind,payload_version,payload,created_at,content_ids,prefix_fingerprint,prefix_controls_fingerprint,prefix_context_fingerprint)
            SELECT 'turn-'||i,1,'response',1,'',now(),ARRAY[1::bigint],repeat('ab',32),repeat('cd',32),repeat('ef',32) FROM generate_series(1,2) i;
            INSERT INTO stats_rollup_outbox(source_kind,source_id,bucket_start,payload) VALUES
            (3,'retry',now(),'{\"_retry_at\":\"2035-01-01T00:00:00Z\",\"_tries\":2}'),(3,'dead',now(),'{\"_dead\":true}');
            INSERT INTO usage_rollups_15m(scope,identity,label,bucket_start,last_used_at,request_count,cost_custom_nanos)
            VALUES ('api_key','before','Before','2021-01-31 23:45Z','2021-01-31 23:50Z',7,9007199254740993);
            INSERT INTO model_rollups_15m(filter_scope,filter_id,model_kind,provider_id,model_key,label,bucket_start,request_count)
            VALUES ('api_key','before','model','provider','model','Before','2021-02-01 00:00Z',7);
            CREATE FUNCTION interrupt_0019() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_terminate_backend(pg_backend_pid()); RETURN NEW; END $$;
            CREATE TRIGGER interrupt BEFORE INSERT ON _stravia_migrations FOR EACH ROW WHEN (NEW.version=19) EXECUTE FUNCTION interrupt_0019()")
            .execute(db).await?;
        assert!(apply_ce_baseline(&pool).await.is_err());
        assert!(sqlx::query_scalar::<_,bool>("SELECT (SELECT max(version) FROM _stravia_migrations)=18 AND (SELECT digest=$1 FROM contents WHERE id=1) AND (SELECT prefix_fingerprint=repeat('ab',32) FROM turn_nodes LIMIT 1)").bind(old.as_slice()).fetch_one(db).await?);
        sqlx::query("DROP TRIGGER interrupt ON _stravia_migrations")
            .execute(db)
            .await?;
        let started = Instant::now();
        apply_ce_baseline(&pool).await?;
        eprintln!("0019 1027 rows, 18 MiB raw: {:?}", started.elapsed());
        assert!(!apply_ce_baseline(&pool).await?.applied_now);
        let digest = content_digest(0, &raw);
        assert!(sqlx::query_scalar::<_,bool>("SELECT (SELECT max(version) FROM _stravia_migrations)=22
            AND (SELECT count(*)=1 AND sum(request_count)=7 AND sum(cost_custom_nanos)=9007199254740993 AND bool_and(tableoid='usage_rollups_15m_p202101'::regclass) FROM usage_rollups_15m)
            AND (SELECT count(*)=1 AND sum(request_count)=7 AND bool_and(tableoid='model_rollups_15m_p202102'::regclass) FROM model_rollups_15m)
            AND (SELECT count(*) FROM contents WHERE digest=$1)=2
            AND (SELECT count(*) FROM turn_nodes n JOIN contents c ON c.scope_id=n.scope_id AND c.id=n.content_ids[1]
            WHERE c.digest=$1 AND c.legacy_digest=$2 AND n.prefix_fingerprint=decode(repeat('ab',32),'hex') AND n.prefix_controls_fingerprint=decode(repeat('cd',32),'hex') AND n.prefix_context_fingerprint=decode(repeat('ef',32),'hex'))=2
            AND (SELECT dead FROM stats_rollup_outbox WHERE source_id='dead')
            AND (SELECT NOT dead AND retry_at='2035-01-01T00:00:00Z' AND payload=' {\"_tries\":2}'::jsonb FROM stats_rollup_outbox WHERE source_id='retry')").bind(digest.as_slice()).bind(old.as_slice()).fetch_one(db).await?);
        assert_eq!(sqlx::query("INSERT INTO contents(scope_id,digest,format,raw_len,body) SELECT scope_id,digest,format,raw_len,body FROM contents ON CONFLICT(scope_id,digest) DO NOTHING").execute(db).await?.rows_affected(),0);
        Ok(())
    }

    #[cfg(feature = "test-harness")]
    #[tokio::test]
    #[ignore = "requires isolated PostgreSQL 18"]
    async fn upgrade_0018_preserves_event_xids_across_batches_and_restart()
    -> Result<(), Box<dyn std::error::Error>> {
        let cluster = crate::test_harness::LocalPg18Cluster::start()?;
        let pool = DbPool::connect(crate::PgPoolConfig::server(cluster.admin_url())).await?;
        apply_migrations_under_lock(
            &pool,
            CE_MIGRATION_LEDGER_TABLE,
            CE_MIGRATION_ADVISORY_LOCK_KEY,
            &CE_MIGRATIONS[..15],
            Some(&ce_baseline_sha256()),
        )
        .await?;
        let db = pool.primary();
        sqlx::raw_sql(include_str!("../tests/obs_array_upgrade.sql"))
            .execute(db)
            .await?;
        // 0018 夹具中的占位字节不是有效帧，补上 0019 要校验的真实旧正文。
        sqlx::query("UPDATE contents SET digest=sha256($1::bytea || body),body=body || decode('0000000000010000000000000001','hex')").bind([CONTENT_DOMAIN, &[0]].concat()).execute(db).await?;
        sqlx::query("ALTER TABLE _stravia_migrations ADD CONSTRAINT stop_fold CHECK(version<18)")
            .execute(db)
            .await?;
        let err = apply_ce_baseline(&pool).await.unwrap_err();
        assert!(err.to_string().contains("stop_fold"), "{err}");
        sqlx::query("ALTER TABLE _stravia_migrations DROP CONSTRAINT stop_fold")
            .execute(db)
            .await?;
        apply_ce_baseline(&pool).await?;
        let preserved:i64=sqlx::query_scalar("SELECT count(*) FROM observation_events e JOIN event_snapshot s USING(partition_day,sequence)
            WHERE xid8send(e.commit_xid)=s.xid AND e.content_ids=s.ids AND e.tool_ids=ARRAY['first','second'] AND e.tool_is_errors=ARRAY[false,true]
              AND to_regclass('observation_event_contents') IS NULL").fetch_one(db).await?;
        assert_eq!(preserved, 16);
        Ok(())
    }

    #[cfg(feature = "test-harness")]
    #[tokio::test]
    #[ignore = "requires isolated PostgreSQL 18"]
    async fn upgrade_0014_backfills_tail_project_by_day_and_rolls_back() {
        let cluster = crate::test_harness::LocalPg18Cluster::start().unwrap();
        let pool = DbPool::connect(crate::PgPoolConfig::server(cluster.admin_url()))
            .await
            .unwrap();
        apply_migrations_under_lock(
            &pool,
            CE_MIGRATION_LEDGER_TABLE,
            CE_MIGRATION_ADVISORY_LOCK_KEY,
            &CE_MIGRATIONS[..13],
            Some(&ce_baseline_sha256()),
        )
        .await
        .unwrap();
        let db = pool.primary();
        sqlx::raw_sql("INSERT INTO interaction_observations
            (partition_day,id,principal,project_id,root_id,root_run_id,first_route_id,status,started_at,last_active_at)
            SELECT current_date-n,'i','owner',n::text,'i','r','route','running',now(),now() FROM generate_series(0,1)n;
            INSERT INTO inference_run_observations(partition_day,id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at)
            SELECT partition_day,'r',id,'http','route','running',false,now(),now() FROM interaction_observations;
            INSERT INTO observation_tail_sources(partition_day,run_id,interaction_id,principal,last_unit_hash,expires_at)
            SELECT partition_day,id,interaction_id,'owner','hash','epoch' FROM inference_run_observations;
            ALTER TABLE _stravia_migrations ADD CONSTRAINT stop_tail CHECK(version<14)")
            .execute(db).await.unwrap();
        assert!(apply_ce_baseline(&pool).await.is_err());
        assert!(
            sqlx::query_scalar::<_, bool>(
                "SELECT to_regclass('observation_tail_source_index') IS NULL"
            )
            .fetch_one(db)
            .await
            .unwrap()
        );
        sqlx::query("ALTER TABLE _stravia_migrations DROP CONSTRAINT stop_tail")
            .execute(db)
            .await
            .unwrap();
        apply_ce_baseline(&pool).await.unwrap();
        let rows: Vec<String> = sqlx::query_scalar("SELECT project_id FROM observation_tail_source_index WHERE expires_at='epoch' ORDER BY partition_day DESC").fetch_all(db).await.unwrap();
        assert_eq!(rows, ["0", "1"]);
        let leaf: String = sqlx::query_scalar("SELECT tableoid::regclass::text FROM observation_tail_sources WHERE partition_day=current_date-1")
            .fetch_one(db).await.unwrap();
        pool.partition_maintainer()
            .detach_and_drop_partition_concurrently("observation_tail_sources", &leaf)
            .await
            .unwrap();
        let remaining: Vec<String> =
            sqlx::query_scalar("SELECT project_id FROM observation_tail_source_index")
                .fetch_all(db)
                .await
                .unwrap();
        assert_eq!(remaining, ["0"]);
    }

    #[cfg(feature = "test-harness")]
    #[tokio::test]
    #[ignore = "requires isolated PostgreSQL 18"]
    async fn upgrade_0013_recovers_pending_and_resumes_after_ledger_rollback() {
        let cluster = crate::test_harness::LocalPg18Cluster::start().unwrap();
        let pool = DbPool::connect(crate::PgPoolConfig::server(cluster.admin_url()))
            .await
            .unwrap();
        apply_migrations_under_lock(
            &pool,
            CE_MIGRATION_LEDGER_TABLE,
            CE_MIGRATION_ADVISORY_LOCK_KEY,
            &CE_MIGRATIONS[..12],
            Some(&ce_baseline_sha256()),
        )
        .await
        .unwrap();
        // 读者只阻塞 CONCURRENTLY 第二阶段。等目录真实出现 pending，再取消该连接的 DDL。
        let mut reader = pool.direct().begin().await.unwrap();
        sqlx::query("SELECT 1 FROM observation_event_contents LIMIT 1")
            .execute(&mut *reader)
            .await
            .unwrap();
        let mut ddl = pool.direct().acquire().await.unwrap();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *ddl)
            .await
            .unwrap();
        let child: String = sqlx::query_scalar("SELECT min(inhrelid::regclass::text) FROM pg_inherits WHERE inhparent='observation_event_contents'::regclass").fetch_one(&mut *ddl).await.unwrap();
        validate_sql_identifier("child", &child).unwrap();
        let detach = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "ALTER TABLE observation_event_contents DETACH PARTITION {child} CONCURRENTLY"
        )))
        .execute(&mut *ddl);
        let maintainer = pool.partition_maintainer();
        let cancel = async {
            while maintainer
                .list_pending_detach_partitions("observation_event_contents")
                .await
                .unwrap()
                .is_empty()
            {
                tokio::task::yield_now().await;
            }
            assert!(
                sqlx::query_scalar::<_, bool>("SELECT pg_cancel_backend($1)")
                    .bind(pid)
                    .fetch_one(pool.direct())
                    .await
                    .unwrap()
            );
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(detach, cancel)
        })
        .await
        .unwrap();
        assert_eq!(
            result
                .unwrap_err()
                .as_database_error()
                .unwrap()
                .code()
                .as_deref(),
            Some("57014")
        );
        reader.rollback().await.unwrap();
        drop(ddl);
        // 迁移启动阶段汇总器尚未启动，待汇总行不能阻断旧 pending 的善后。
        sqlx::query("INSERT INTO stats_rollup_outbox(source_kind,source_id,bucket_start,payload) VALUES (3,'pending',to_date(right($1,8),'YYYYMMDD')::timestamp AT TIME ZONE 'UTC','{}')").bind(&child).execute(pool.direct()).await.unwrap();
        sqlx::query(
            "ALTER TABLE _stravia_migrations ADD CONSTRAINT stop_cutover CHECK(version < 13)",
        )
        .execute(pool.direct())
        .await
        .unwrap();
        let error = apply_ce_baseline(&pool).await.unwrap_err();
        assert!(error.to_string().contains("stop_cutover"), "{error}");
        assert!(
            sqlx::query_scalar::<_, bool>("SELECT to_regclass($1) IS NULL")
                .bind(child)
                .fetch_one(pool.direct())
                .await
                .unwrap()
        );
        let counts = || {
            sqlx::query_as::<_,(i64,i64,i64)>("SELECT (SELECT max(version) FROM _stravia_migrations),
            count(*) FILTER(WHERE conrelid='observation_events'::regclass AND contype='f' AND conparentid=0),
            count(*) FILTER(WHERE conname LIKE 'fk_obs_%' AND convalidated) FROM pg_constraint").fetch_one(pool.direct())
        };
        let (version, parents, leaves) = counts().await.unwrap();
        assert_eq!((version, parents), (12, 0));
        assert!(leaves > 4 * 17);
        // 此时已经没有内部父键。续跑仍须重建缺失的叶键，不能直接补写账本。
        sqlx::raw_sql("DO $$ DECLARE leaf regclass; BEGIN
            SELECT inhrelid INTO leaf FROM pg_inherits WHERE inhparent='observation_events'::regclass LIMIT 1;
            EXECUTE format('ALTER TABLE %s DROP CONSTRAINT fk_obs_interaction_id',leaf);
        END $$;").execute(pool.direct()).await.unwrap();
        assert_eq!(counts().await.unwrap(), (12, 0, leaves - 1));
        sqlx::query("ALTER TABLE _stravia_migrations DROP CONSTRAINT stop_cutover")
            .execute(pool.direct())
            .await
            .unwrap();
        apply_ce_baseline(&pool).await.unwrap();
        assert_eq!(counts().await.unwrap(), (22, 0, leaves - 8));
    }

    #[cfg(feature = "test-harness")]
    #[tokio::test]
    #[ignore = "requires isolated PostgreSQL 18"]
    async fn upgrade_0013_resumes_after_one_parent_drop() {
        let cluster = crate::test_harness::LocalPg18Cluster::start().unwrap();
        let pool = DbPool::connect(crate::PgPoolConfig::server(cluster.admin_url()))
            .await
            .unwrap();
        apply_migrations_under_lock(
            &pool,
            CE_MIGRATION_LEDGER_TABLE,
            CE_MIGRATION_ADVISORY_LOCK_KEY,
            &CE_MIGRATIONS[..12],
            Some(&ce_baseline_sha256()),
        )
        .await
        .unwrap();
        let state = || {
            sqlx::query_as::<_,(i64,i64,i64)>("WITH family AS (SELECT to_regclass(t) AS id FROM unnest($1::text[] || ARRAY['observation_event_contents']) t)
            SELECT (SELECT max(version) FROM _stravia_migrations),
                   count(*) FILTER (WHERE conrelid IN (SELECT id FROM family) AND confrelid IN (SELECT id FROM family)),
                   count(*) FILTER (WHERE conname LIKE 'fk_obs_%' AND convalidated)
            FROM pg_constraint WHERE contype='f' AND conparentid=0")
            .bind(crate::CE_DAILY_PARTITION_TABLES).fetch_one(pool.direct())
        };
        assert_eq!(state().await.unwrap(), (12, 17, 0));
        // 第二次 DROP 强制报错：只允许第一条父键消失，不得提前登记版本。
        sqlx::raw_sql("CREATE SEQUENCE drop_attempt;
            CREATE FUNCTION interrupt_fk_cutover() RETURNS event_trigger LANGUAGE plpgsql AS $$
            BEGIN IF nextval('drop_attempt')=2 THEN RAISE EXCEPTION 'stop second parent'; END IF; END $$;
            CREATE EVENT TRIGGER interrupt_cutover ON sql_drop WHEN TAG IN ('ALTER TABLE') EXECUTE FUNCTION interrupt_fk_cutover();")
            .execute(pool.direct()).await.unwrap();
        let error = apply_ce_baseline(&pool).await.unwrap_err();
        assert!(error.to_string().contains("stop second parent"), "{error}");
        let (version, parents, leaves) = state().await.unwrap();
        assert_eq!((version, parents), (12, 16));
        assert_eq!(leaves, 17 * 9);
        sqlx::query("DROP EVENT TRIGGER interrupt_cutover")
            .execute(pool.direct())
            .await
            .unwrap();
        apply_ce_baseline(&pool).await.unwrap();
        assert_eq!(state().await.unwrap(), (22, 0, leaves - 9));
        assert!(pool.check_ce_migrations_applied().await.unwrap());
    }

    #[cfg(feature = "test-harness")]
    #[tokio::test]
    #[ignore = "requires isolated PostgreSQL 18"]
    async fn projections_follow_imported_leaves_cascades_and_detach() -> Result<(), DbError> {
        let db = crate::test_harness::TemplateDb::shared(&[])
            .await?
            .clone_isolated()
            .await?;
        let maintainer = db.pool().partition_maintainer();
        let day = chrono::NaiveDate::from_ymd_opt(2030, 1, 15).unwrap();
        for spec in crate::CE_DAILY_PARTITION_SPECS {
            maintainer.ensure_import_partitions(spec, &[day]).await?;
            maintainer.ensure_daily_partitions(spec, day, day).await?;
        }
        let pool = db.pool().primary();
        sqlx::raw_sql("INSERT INTO interaction_observations
            (partition_day,id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at)
            VALUES ('2030-01-15','i','owner','root','r','route','completed','epoch','epoch'),
                   ('2030-01-15','later','owner','root','r2','route','completed','epoch',now());
            INSERT INTO rejected_request_observations
            (partition_day,id,occurred_at,method,path,ingress_protocol,stage,code,status_code,debug_enabled,last_event_sequence)
            VALUES ('2030-01-15','bad',now(),'POST','/','http','auth','bad',400,false,1);
            INSERT INTO observation_events(partition_day,interaction_id,rejection_id,kind,occurred_at)
            VALUES ('2030-01-15','i',NULL,'run_admitted',now()),('2030-01-15',NULL,'bad','rejected',now());")
            .execute(pool).await.unwrap();
        let state = || {
            sqlx::query_as::<_, (i64, Option<bool>)>(
                "SELECT
            (SELECT count(*) FROM observation_event_keys),max(last_active_at)='epoch'
            FROM observation_member_index WHERE root_id='root'",
            )
            .fetch_one(pool)
        };
        assert_eq!(state().await.unwrap(), (2, Some(false)));
        sqlx::raw_sql(
            "DELETE FROM rejected_request_observations WHERE id='bad';
            DELETE FROM interaction_observations WHERE id='later'",
        )
        .execute(pool)
        .await
        .unwrap();
        assert_eq!(state().await.unwrap(), (1, Some(true)));
        for parent in crate::CE_DAILY_DETACH_ORDER {
            maintainer
                .detach_and_drop_partition_concurrently(parent, &format!("{parent}_p20300115"))
                .await?;
        }
        assert_eq!(state().await.unwrap(), (0, None));
        db.cleanup().await
    }

    #[test]
    fn batched_migrations_have_one_atomic_ledger_boundary() {
        for sql in [
            OBS_DETACH_SQL,
            TAIL_INDEX_SQL,
            OBS_INDEX_SQL,
            TURN_ARRAYS_SQL,
            OBS_ARRAYS_SQL,
        ] {
            assert_eq!(sql.matches(ATOMIC_LEDGER).count(), 1);
        }
    }

    #[test]
    fn registered_ce_migrations_are_ordered() {
        validate_migration_versions(CE_MIGRATIONS).expect("ordered CE migrations");
        assert!(
            CE_MIGRATIONS
                .iter()
                .map(|migration| migration.version)
                .eq(1..=22)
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
