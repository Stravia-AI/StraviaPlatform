mod observation_facts;
mod project_key_usage;

use std::borrow::Cow;
use std::path::Path;
use std::sync::LazyLock;

use crate::data_paths::{copy_migration_file, migration_staging, sqlite_sidecar};
use crate::startup_progress::report;
use anyhow::{Context, ensure};
use sha2::{Digest, Sha384};
use sqlx::{
    AssertSqlSafe, PgPool, SqlSafeStr, Sqlite, SqlitePool, WriteConnection,
    migrate::{Migrate, Migration, MigrationType, Migrator},
};

static SQLITE_MIGRATOR: LazyLock<Migrator> = LazyLock::new(|| {
    load_packed_migrator(include_bytes!(concat!(
        env!("OUT_DIR"),
        "/sqlite_migrations.zst"
    )))
});
static POSTGRES_MIGRATOR: LazyLock<Migrator> = LazyLock::new(|| {
    load_packed_migrator(include_bytes!(concat!(
        env!("OUT_DIR"),
        "/postgres_migrations.zst"
    )))
});

fn load_packed_migrator(compressed: &[u8]) -> Migrator {
    let raw = zstd::stream::decode_all(compressed)
        .expect("embedded migration archive must decompress cleanly");
    let mut cursor = raw.as_slice();
    let take_u32 = |buf: &mut &[u8]| -> usize {
        let (head, tail) = buf.split_at(4);
        *buf = tail;
        u32::from_le_bytes(head.try_into().expect("u32")) as usize
    };
    let count = take_u32(&mut cursor);
    let mut migrations = Vec::with_capacity(count);
    for _ in 0..count {
        let (ver_bytes, tail) = cursor.split_at(8);
        let version = i64::from_le_bytes(ver_bytes.try_into().expect("i64"));
        let no_tx = tail[0] != 0;
        cursor = &tail[1..];
        let desc_len = take_u32(&mut cursor);
        let (desc_bytes, tail) = cursor.split_at(desc_len);
        let description = std::str::from_utf8(desc_bytes)
            .expect("embedded migration description must be valid UTF-8")
            .to_owned();
        cursor = tail;
        let sql_len = take_u32(&mut cursor);
        let (sql_bytes, tail) = cursor.split_at(sql_len);
        let sql = std::str::from_utf8(sql_bytes)
            .expect("embedded migration SQL must be valid UTF-8")
            .to_owned();
        cursor = tail;
        migrations.push(Migration::new(
            version,
            Cow::Owned(description),
            MigrationType::Simple,
            AssertSqlSafe(sql).into_sql_str(),
            no_tx,
        ));
    }
    assert!(
        cursor.is_empty(),
        "embedded migration archive had trailing bytes"
    );
    Migrator {
        migrations: Cow::Owned(migrations),
        ..Migrator::DEFAULT
    }
}

const INCOMPATIBLE_HISTORY: &str =
    "database has unknown, missing, or failed Stravia migration history; refusing to migrate";
const UNRECOGNIZED_TABLES: &str = "database contains tables but no Stravia migration history; refusing to initialize over unrecognized data";

fn unlocked_runner(migrator: &Migrator) -> Migrator {
    Migrator {
        migrations: migrator.migrations.clone(),
        ignore_missing: migrator.ignore_missing,
        locking: false,
        no_tx: migrator.no_tx,
        table_name: migrator.table_name.clone(),
        create_schemas: migrator.create_schemas.clone(),
    }
}

fn matches_line_ending_checksum(sql: &str, checksum: &[u8]) -> bool {
    let mut lf = Sha384::new();
    let mut crlf = Sha384::new();
    for line in sql.as_bytes().split_inclusive(|byte| *byte == b'\n') {
        if let Some(content) = line.strip_suffix(b"\n") {
            let content = content.strip_suffix(b"\r").unwrap_or(content);
            lf.update(content);
            lf.update(b"\n");
            crlf.update(content);
            crlf.update(b"\r\n");
        } else {
            lf.update(line);
            crlf.update(line);
        }
    }
    checksum == &lf.finalize()[..] || checksum == &crlf.finalize()[..]
}

/// 接受成功、连续的迁移前缀；只有同一 SQL 的 LF/CRLF 表示可使用历史校验和。
fn supported_history(rows: &[(i64, bool, Vec<u8>)], migrator: &mut Migrator) -> anyhow::Result<()> {
    ensure!(
        rows.len() <= migrator.iter().count(),
        "{INCOMPATIBLE_HISTORY}"
    );
    for (index, (version, success, checksum)) in rows.iter().enumerate() {
        let migration = &migrator.migrations[index];
        ensure!(
            *success && *version == migration.version,
            "{INCOMPATIBLE_HISTORY}"
        );
        if checksum.as_slice() != migration.checksum.as_ref() {
            ensure!(
                matches_line_ending_checksum(migration.sql.as_str(), checksum),
                "{INCOMPATIBLE_HISTORY}"
            );
            // SQLx 会再次校验历史。只调整本次 runner，保留数据库中的原始记录。
            migrator.migrations.to_mut()[index].checksum = checksum.clone().into();
        }
    }
    Ok(())
}

/// Offline copy accepts an existing supported prefix; startup upgrades the copy.
pub async fn check_sqlite_source_history(
    connection: &mut sqlx::SqliteConnection<'_>,
) -> anyhow::Result<()> {
    let mut runner = unlocked_runner(&SQLITE_MIGRATOR);
    reject_incompatible_sqlite(connection, &mut runner).await?;
    Ok(())
}

pub struct V1SqliteUpgrade;

#[async_trait::async_trait]
impl stravia_host::SqliteUpgrade for V1SqliteUpgrade {
    async fn check_history(&self, db: &mut sqlx::SqliteConnection<'_>) -> anyhow::Result<()> {
        check_sqlite_source_history(db).await
    }

    async fn migrate_copy(
        &self,
        pool: &SqlitePool,
        baseline: &Migrator,
        progress: tokio::sync::mpsc::UnboundedSender<(u64, Option<u64>, &'static str)>,
    ) -> anyhow::Result<()> {
        crate::startup_progress::observe_startup(
            move |event| {
                // 观察者不跨任务；关闭只会发生在整个升级被放弃时。
                let _ = progress.send((event.completed, event.total, event.label));
            },
            run_sqlite_migrator(pool, baseline, None),
        )
        .await
    }
}

struct SqliteMigrationConnection {
    connection: Option<WriteConnection<Sqlite>>,
    foreign_keys_may_be_off: bool,
}

impl SqliteMigrationConnection {
    fn connection(&mut self) -> &mut sqlx::SqliteConnection<'static> {
        self.connection
            .as_mut()
            .expect("live SQLite migration connection")
    }

    /// 外键约束已恢复，按正常路径归还连接并释放写租约。
    async fn finish(mut self) -> anyhow::Result<()> {
        self.foreign_keys_may_be_off = false;
        if let Some(connection) = self.connection.take() {
            connection.finish().await?;
        }
        Ok(())
    }
}

impl Drop for SqliteMigrationConnection {
    fn drop(&mut self) {
        if self.foreign_keys_may_be_off
            && let Some(connection) = self.connection.as_mut()
        {
            connection.close_on_drop();
        }
    }
}

/// 轻量启动路径不会关闭外键约束；仍确保连接以开启状态回到池中。
async fn ensure_sqlite_foreign_keys(
    connection: &mut sqlx::SqliteConnection<'_>,
) -> anyhow::Result<()> {
    sqlx::query("PRAGMA foreign_keys=ON")
        .execute(&mut *connection)
        .await?;
    let enabled: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
        .fetch_one(&mut *connection)
        .await?;
    ensure!(enabled == 1, "SQLite foreign keys could not be enabled");
    Ok(())
}

/// 已审查外键策略的 SQLite 迁移版本上界；新增迁移必须审查后推进该常量，
/// 若涉及重建被外键引用的父表，须同时登记到 `SQLITE_FK_REBUILD_VERSIONS`。
const SQLITE_FK_POLICY_AUDITED_THROUGH: i64 = 112;
/// 需要关闭外键约束并在迁移前后做全库 `PRAGMA foreign_key_check` 审计的重构/重建迁移。
const SQLITE_FK_REBUILD_VERSIONS: &[i64] = &[2, 7, 8, 12, 24, 32, 33, 37, 38, 40, 72, 109];

fn sqlite_migration_keeps_foreign_keys(migration: &sqlx::migrate::Migration) -> bool {
    // 52/54/58/67 虽重建表，但目标表均无入站外键；65 仅升级 PostgreSQL 释放触发器（SQLite 为空操作）；
    // 66 仅给 api_keys 新增非外键列 allow_all_models、回填存量值并刷新布尔触发器；
    // 68 仅刷新统计源视图、回填 api_key 统计检查点并新增独立模型分布窄桶表与触发器；
    // 69 仅给模型分布窄桶表与检查点表新增非外键 Token 聚合列、刷新源视图与触发器并回填存量 Token；
    // 70 仅新增独立子表 provider_account_holds（外键指向 providers(id) ON DELETE CASCADE），不重建任何父表；
    // 71 仅给 turn_nodes 新增局部前缀投影索引，不重建任何表；
    // 72 重建被外键引用的 models 与 model_backends（且同步重建 target_attempt_observations），
    // 已纳入 SQLITE_FK_REBUILD_VERSIONS 在迁移前后做全库 PRAGMA foreign_key_check 审计；
    // 73 仅给观测表与统计桶/检查点追加非外键列并重建视图/触发器、回填检查点，不删除或重建父表；
    // 74 仅新增独立子表 worker_telemetry_buckets（外键引用 workers(id) ON DELETE CASCADE）及索引，不修改既有父表；
    // 75 仅通过前置 Rust 钩子原地升级 Antigravity 连接的 `providers.vendor_options` JSON 并写入完成标记，不修改表结构或外键；
    // 76 仅新增独立子表 worker_telemetry_gpu_buckets（复合外键引用 worker_telemetry_buckets(worker_id, bucket_start_ms) ON DELETE CASCADE），不修改既有父表；
    // 77 仅清空非 inference 路由下 model_backends.thinking_level_map 的存量非空数组，不修改表结构或外键；
    // 78 仅给 artifacts 表补充摘要列/索引，不重建父表；
    // 79 仅给 vendor_atomic_cells 新增 (provider_id) 二级索引以覆盖 providers(id) ON DELETE CASCADE，不修改或重建任何表；
    // 80 新增 projects / project_models / project_spend 表并给 api_keys 追加 project_id（REFERENCES projects(id)）及默认项目种子，不重建父表；
    // 81 新增 project_spend 累计统计触发器，不重建任何表；
    // 82 仅给 credential_custom_rules 追加可空外键列 project_id（REFERENCES projects(id) ON DELETE CASCADE）及索引，不重建任何父表；
    // 83 仅给观测表追加可空非外键列 project_id / project_name、更新 project_spend 触发器并重建统计源视图与更新触发器，不重建父表；
    // 84 完成存量 API Key 聚类迁移至 projects/project_models、删除无入站外键子表 api_key_models 及 api_keys 废弃非外键列并重建布尔触发器，不重建父表；
    // 85 仅新增上游模型额度暂停子表（复合外键引用 provider_models），不修改既有父表；
    // 86 仅转换 settings 与 projects 中的媒体生成 JSON，不修改表结构或外键；
    // 87 仅给 api_keys 追加默认关闭的历史回看布尔列并约束取值，不重建父表；
    // 88 扩展用量源视图并回填项目密钥交叉桶，不重建父表；
    // 89 改写统计来源视图与等待超时索引，保留历史桶与检查点，不修改表或外键；
    // 90 归并无外键的模型分解检查点，原汇总表转为归档；来源父表与既有外键不变；
    // 91 新增事实列和升级游标；92 仅移除无入站引用的旧子表、非键列与游标，父表主键及外键不变；
    // 93 新增仅在写事务内使用的批标记和来源表，替换统计触发器，不重建已有数据表；
    // 94 仅给 projects 追加带默认值和取值约束的图标列，不重建父表；
    // 95 仅删除 projects 的可空非外键列 expires_at，不重建父表；
    // 96 仅给两张消费累计表追加可空计划和下次边界，不回填、不重建父表；
    // 97 只给 api_keys 追加可空的个人所有者，存量密钥不回填，不重建父表；
    // 98 仅创建独立 CLI 授权表和到期索引，不扫描或重建已有表；
    // 103 新增用户消费累计表与密钥归属投影，不重建父表，不回填历史账目；
    // 104 仅创建独立的用户 RPM 表，无外键、无历史数据转换；
    // 105 仅给 cli_grants 增加可空非外键列和部分唯一索引，不重建父表；
    // 106 仅新增非外键 CLI 用户快照并替换计量视图与触发器，不重建父表；
    // 107 仅建空账本、回执索引与触发器，新表间级联清理，不改既有外键或历史行；
    // 108 从旧账本汇总到无外键的新表，移除发布触发器，不改旧表及外键；
    // 109 重建被引用的 models、model_turn_observations 及 target_attempt_observations，前后审计外键；
    // 110 只新增交付子表与索引，引用 history_markers，不重建父表；
    // 111 仅给 observation_events 新增活动计数部分索引，不修改或重建任何表；
    // 其余已审查的非重建迁移不删除或重建父表，始终保持外键约束开启。
    // 新迁移须审查后推进 SQLITE_FK_POLICY_AUDITED_THROUGH；未知 SQL 不凭版本号继承已审核 SQL 的检查策略。
    if migration.version < 1
        || migration.version > SQLITE_FK_POLICY_AUDITED_THROUGH
        || SQLITE_FK_REBUILD_VERSIONS.contains(&migration.version)
    {
        return false;
    }
    let Ok(index) = SQLITE_MIGRATOR
        .migrations
        .binary_search_by_key(&migration.version, |known| known.version)
    else {
        return false;
    };
    let known = &SQLITE_MIGRATOR.migrations[index];
    migration.checksum == known.checksum
        || matches_line_ending_checksum(known.sql.as_str(), migration.checksum.as_ref())
}

/// 宿主独立账本。核心按固定顺序取得迁移锁，任一预检失败都不得应用迁移。
/// 应用失败按已提交的批次恢复，不承诺跨账本回滚。
#[async_trait::async_trait]
pub trait HostMigrations: Send + Sync {
    /// 只读核对 SQLite 快照中的完整历史；不兼容时返回错误。
    async fn validate_sqlite(&self, conn: &mut sqlx::SqliteConnection<'_>) -> anyhow::Result<()>;
    /// 在独占单连接池应用增量，返回提交数。若重建需关闭外键，须在同一事务
    /// 写完迁移标记后、提交前审计外键；失败回滚该批并恢复约束。
    async fn apply_sqlite(&self, pool: &SqlitePool) -> anyhow::Result<usize>;
    /// 宿主与独立执行器共享的 PostgreSQL advisory lock 键。
    fn postgres_lock_key(&self) -> i64;
    /// 双锁内只读核对当前 schema 的历史；不兼容时返回错误。
    async fn validate_postgres(&self, conn: &mut sqlx::PgConnection<'_>) -> anyhow::Result<()>;
    /// 在已锁定的专用连接上提交宿主事务；失败回滚该事务。
    async fn apply_postgres(&self, conn: &mut sqlx::PgConnection<'_>) -> anyhow::Result<()>;
}

async fn check_sqlite_snapshot(
    reader: &mut sqlx::SqliteConnection<'_>,
    host: &dyn HostMigrations,
) -> anyhow::Result<()> {
    let mut snapshot = reader.begin().await?;
    check_sqlite_source_history(&mut snapshot).await?;
    host.validate_sqlite(&mut snapshot).await?;
    snapshot.commit().await?;
    Ok(())
}

fn check_single_database_journal(journal: &Path) -> anyhow::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(journal)?;
    // SQLite readSuperJournal 的尾记录至少包含长度、校验和、8 字节魔数。
    // 短于 16 字节的截断头不可能是尾记录，即使头魔数完整；其余可疑尾标仍保守拒绝。
    if file.metadata()?.len() >= 16 {
        file.seek(SeekFrom::End(-8))?;
        let mut trailer = [0; 8];
        file.read_exact(&mut trailer)?;
        ensure!(
            trailer != [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7],
            "SQLite multi-database recovery required"
        );
    }
    Ok(())
}

// 仅在 SQLITE_READONLY_ROLLBACK 时使用。阻塞任务持有目录锁与临时目录，
// 把连接独占借给调用方核账。即使调用方取消，归还借用后仍先等 SQLite worker
// 关闭文件，再删除副本；不依赖异步连接与 TempDir 各自的 Drop 时序。
async fn check_hot_sqlite_snapshot(
    source: &Path,
    host: &dyn HostMigrations,
    guard: &std::fs::File,
) -> anyhow::Result<()> {
    use tokio::sync::{Mutex, oneshot};
    let source = source.to_owned();
    let lock = guard.try_clone()?;
    let (send, receive) = oneshot::channel();
    let worker = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let _lock = lock;
        let journal = sqlite_sidecar(&source, "-journal");
        ensure!(
            source.symlink_metadata()?.is_file()
                && journal.symlink_metadata()?.is_file()
                && !sqlite_sidecar(&source, "-wal").try_exists()?,
            "ambiguous SQLite recovery files"
        );
        check_single_database_journal(&journal)?;
        let staging = migration_staging(source.parent().context("missing SQLite directory")?)?;
        let result = (|| -> anyhow::Result<()> {
            let database = staging.path().join("snapshot.db");
            copy_migration_file(&source, &database)?;
            copy_migration_file(&journal, &sqlite_sidecar(&database, "-journal"))?;
            let options = sqlx::sqlite::SqliteConnectOptions::new().filename(database);
            let runtime = tokio::runtime::Handle::current();
            let reader = runtime.block_on(sqlx::SqliteConnection::connect_with(&options))?;
            let lease = std::sync::Arc::new(Mutex::new(Some(reader)));
            // 接收端提前取消时 send 会退回持锁值，必须在重新取锁前释放。
            drop(send.send(lease.clone().blocking_lock_owned()));
            let reader = lease.blocking_lock().take().expect("snapshot returned");
            runtime.block_on(reader.close())?;
            Ok(())
        })();
        staging
            .close()
            .context("remove private SQLite recovery directory")?;
        result
    });
    let checked = match receive.await {
        Ok(mut lease) => check_sqlite_snapshot(lease.as_mut().expect("live snapshot"), host).await,
        Err(error) => Err(error.into()),
    };
    worker.await??;
    checked
}

async fn preflight_sqlite(
    database: &Path,
    host: &dyn HostMigrations,
    guard: &std::fs::File,
) -> anyhow::Result<()> {
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(database)
        .read_only(true);
    let result = async {
        let mut reader = sqlx::SqliteConnection::connect_with(&options).await?;
        let checked = check_sqlite_snapshot(&mut reader, host).await;
        reader.close().await?;
        checked
    }
    .await;
    match result {
        Err(error) if matches!(error.downcast_ref::<sqlx::Error>(), Some(sqlx::Error::Database(db)) if db.code().as_deref() == Some("776")) => {
            check_hot_sqlite_snapshot(database, host, guard).await
        }
        other => other,
    }
}

/// SQLite 的 SQLx 迁移锁是空操作，同池写租约也不覆盖其它进程。
/// 先独占文件，跨所有 DDL 事务保持同一连接；验证成功前连 WAL 模式也不切换。
pub(crate) async fn migrate_sqlite_host(
    paths: crate::data_paths::DataPaths<'_>,
    host: &dyn HostMigrations,
) -> anyhow::Result<()> {
    use sqlx::sqlite::{SqliteConnectOptions, SqliteLockingMode, SqlitePoolOptions};
    use std::sync::atomic::{AtomicBool, Ordering};

    report(
        "migration_validate",
        "Waiting for database migration lock",
        0,
        None,
    );
    let guard = paths.lock_migrations().await?;
    let database = paths.database();
    if database.try_exists()? {
        // 已有未检查点的 WAL 时，最后一个可写连接即便回滚也会在关闭时回写主文件。
        // 先按真实只读快照拒绝旧冲突；通过后仍须在写锁内重验以防外部写者插队。
        preflight_sqlite(&database, host, &guard).await?;
    }
    let opened = AtomicBool::new(false);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .max_lifetime(None)
        .idle_timeout(None)
        .test_before_acquire(false)
        .after_connect(move |_, _| {
            let replaced = opened.swap(true, Ordering::Relaxed);
            Box::pin(async move {
                if replaced {
                    return Err(sqlx::Error::Protocol("lost SQLite migration lock".into()));
                }
                Ok(())
            })
        })
        // 此私有池仅迁移器可见，不能拆分专用读写池，否则会跨物理连接丢失独占锁。
        .connect_with(
            SqliteConnectOptions::new()
                .filename(database)
                .create_if_missing(true)
                .locking_mode(SqliteLockingMode::Exclusive)
                .busy_timeout(std::time::Duration::from_secs(5)),
        )
        .await?;
    let result = async {
        run_sqlite_locked(
            &pool,
            &SQLITE_MIGRATOR,
            Some(&paths.diagnostics()),
            Some(host),
        )
        .await?;
        // 普通写入由 SQLite 的事务约束检查；需关闭外键的宿主重建须在提交前自审。
        host.apply_sqlite(&pool).await?;
        report("migration_verify", "Verifying database integrity", 0, None);
        let mut connection = pool.acquire().await?;
        let fk: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&mut *connection)
            .await?;
        ensure!(fk == 1, "SQLite foreign keys disabled after migration");
        Ok(())
    }
    .await;
    pool.close().await;
    result
}

/// 应用受支持的增量迁移并转换历史数据。旧 Debug manifest 非空时必须提供诊断目录。
pub async fn migrate_sqlite(pool: &SqlitePool, diagnostics: Option<&Path>) -> anyhow::Result<()> {
    run_sqlite_migrator(pool, &SQLITE_MIGRATOR, diagnostics).await
}

/// 生成 SQLite 模板缓存键：绑定迁移版本号、每条迁移校验和与前缀上限，
/// 任何迁移改动都会自然失效旧模板。
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn sqlite_template_cache_key(max_version: Option<i64>) -> String {
    use sha2::Sha256;
    let mut hasher = Sha256::new();
    hasher.update(b"sqlite-template-v1\0");
    match max_version {
        Some(limit) => {
            hasher.update(b"prefix:");
            hasher.update(limit.to_le_bytes());
        }
        None => hasher.update(b"full"),
    }
    for migration in SQLITE_MIGRATOR
        .iter()
        .filter(|migration| max_version.is_none_or(|limit| migration.version <= limit))
    {
        hasher.update(migration.version.to_le_bytes());
        hasher.update((migration.checksum.len() as u64).to_le_bytes());
        hasher.update(migration.checksum.as_ref());
    }
    stravia_runtime_contract::protocol::ir::canonical::hash_hex(&hasher.finalize().into())
}

/// 将 SQLite 数据库迁移到完整版本或指定版本前缀，仅供测试模板缓存构建使用。
#[cfg(any(test, feature = "test-support"))]
pub async fn migrate_sqlite_through(
    pool: &SqlitePool,
    max_version: Option<i64>,
) -> anyhow::Result<()> {
    match max_version {
        None => migrate_sqlite(pool, None).await,
        Some(limit) => {
            let prefix = Migrator::with_migrations(
                SQLITE_MIGRATOR
                    .iter()
                    .filter(|migration| migration.version <= limit)
                    .cloned()
                    .collect(),
            );
            run_sqlite_migrator(pool, &prefix, None).await
        }
    }
}

/// 生成 PostgreSQL 模板缓存键：绑定迁移版本号、每条迁移校验和与前缀上限，
/// 任何迁移改动都会自然失效旧模板。
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn postgres_template_cache_key(max_version: Option<i64>) -> String {
    use sha2::Sha256;
    let mut hasher = Sha256::new();
    hasher.update(b"postgres-template-v1\0");
    match max_version {
        Some(limit) => {
            hasher.update(b"prefix:");
            hasher.update(limit.to_le_bytes());
        }
        None => hasher.update(b"full"),
    }
    for migration in POSTGRES_MIGRATOR
        .iter()
        .filter(|migration| max_version.is_none_or(|limit| migration.version <= limit))
    {
        hasher.update(migration.version.to_le_bytes());
        hasher.update((migration.checksum.len() as u64).to_le_bytes());
        hasher.update(migration.checksum.as_ref());
    }
    stravia_runtime_contract::protocol::ir::canonical::hash_hex(&hasher.finalize().into())
}

/// 将 PostgreSQL 数据库迁移到完整版本或指定版本前缀，仅供测试模板缓存构建使用。
#[cfg(any(test, feature = "test-support"))]
pub(crate) async fn migrate_postgres_through(
    pool: &PgPool,
    max_version: Option<i64>,
) -> anyhow::Result<()> {
    match max_version {
        None => migrate_postgres(pool, None).await,
        Some(limit) => {
            let prefix = Migrator::with_migrations(
                POSTGRES_MIGRATOR
                    .iter()
                    .filter(|migration| migration.version <= limit)
                    .cloned()
                    .collect(),
            );
            run_postgres_migrator(pool, &prefix, None).await
        }
    }
}

/// Used by the isolated schema exporter with its runtime-resolved migration directory.
/// 普通增量迁移保持外键约束；重建或未分类 SQL 保留迁移前后的全库审计。
/// 已完整升级时只校验历史并保持外键开启，不执行历史转换。
pub async fn run_sqlite_migrator(
    pool: &SqlitePool,
    migrator: &Migrator,
    diagnostics: Option<&Path>,
) -> anyhow::Result<()> {
    run_sqlite_locked(pool, migrator, diagnostics, None).await
}

async fn run_sqlite_locked(
    pool: &SqlitePool,
    migrator: &Migrator,
    diagnostics: Option<&Path>,
    host: Option<&dyn HostMigrations>,
) -> anyhow::Result<()> {
    let started = std::time::Instant::now();
    tracing::info!(backend = "sqlite", "Starting database migration");
    // 宿主已在取得目录锁前上报等待，不能在快照核准后再次回到等待阶段。
    if host.is_none() {
        report(
            "migration_validate",
            "Waiting for database migration lock",
            0,
            None,
        );
    }
    // 迁移与升级钩子在同一写租约内运行；运行期写者须在其后排队，池连接在租约外只读。
    #[expect(
        clippy::disallowed_methods,
        reason = "PRAGMA foreign_keys 与 SQLx 迁移器须在事务外执行"
    )]
    let mut pinned = SqliteMigrationConnection {
        connection: Some(pool.acquire_write().await?),
        // 保守标记：迁移会话可能执行过 PRAGMA foreign_keys=OFF，失败或取消时必须关闭连接。
        foreign_keys_may_be_off: true,
    };
    let mut runner = unlocked_runner(migrator);
    Migrate::lock(pinned.connection()).await?;
    report(
        "migration_validate",
        "Checking database migration history",
        0,
        None,
    );
    let applied = if let Some(host) = host {
        // 首次可写打开由 SQLite 自行回放热日志。写锁内重新核准两账，不能复用快照结论。
        let mut tx = pinned.connection().begin_with("BEGIN IMMEDIATE").await?;
        let applied = reject_incompatible_sqlite(&mut tx, &mut runner).await?;
        host.validate_sqlite(&mut tx).await?;
        tx.commit().await?;
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode=WAL")
            .fetch_one(pinned.connection())
            .await?;
        ensure!(mode == "wal", "could not enable SQLite WAL");
        applied
    } else {
        reject_incompatible_sqlite(pinned.connection(), &mut runner).await?
    };
    let last_applied = if applied == 0 {
        0
    } else {
        runner.migrations[applied - 1].version
    };
    // 仅在历史校验成功且已覆盖当前列表时跳过升级工作。
    if applied == runner.iter().count() {
        // 已完整升级：不关闭外键约束、不扫描全部业务表，也不运行没有待处理工作的历史转换。
        ensure_sqlite_foreign_keys(pinned.connection()).await?;
        Migrate::unlock(pinned.connection()).await?;
        pinned.finish().await?;
        tracing::info!(
            backend = "sqlite",
            applied_migrations = applied,
            elapsed_ms = started.elapsed().as_millis(),
            "Database migration history is current; skipped full database verification"
        );
        return Ok(());
    }
    let requires_rebuild = runner
        .iter()
        .skip(applied)
        .any(|migration| !sqlite_migration_keeps_foreign_keys(migration));
    ensure_sqlite_foreign_keys(pinned.connection()).await?;
    if requires_rebuild {
        let existing_violations: Vec<(String, i64, String, i64)> =
            sqlx::query_as("PRAGMA foreign_key_check")
                .fetch_all(pinned.connection())
                .await?;
        ensure!(
            existing_violations.is_empty(),
            "database already has foreign key violations: {existing_violations:?}"
        );
        sqlx::query("PRAGMA foreign_keys=OFF")
            .execute(pinned.connection())
            .await?;
    }
    if runner.version_exists(7) && last_applied < 33 {
        report("history_schema", "Preparing history schema", 0, None);
        runner
            .run_direct(Some(6), pinned.connection(), false)
            .await?;
        runner
            .run_direct(Some(7), pinned.connection(), false)
            .await?;
        report("history_data", "Checking history conversion", 0, None);
        crate::turn_chain::upgrade::convert_history_sqlite(pinned.connection()).await?;
    }
    if runner.version_exists(8) && last_applied < 42 {
        report("debug_manifests", "Checking diagnostic manifests", 0, None);
        crate::interaction_observation::upgrade::export_debug_manifests_sqlite(
            pinned.connection(),
            diagnostics,
        )
        .await?;
        report(
            "observation_schema",
            "Preparing observation schema",
            0,
            None,
        );
        runner
            .run_direct(Some(8), pinned.connection(), false)
            .await?;
        report(
            "observation_data",
            "Checking observation conversion",
            0,
            None,
        );
        crate::interaction_observation::upgrade::convert_event_storage_sqlite(pinned.connection())
            .await?;
    }
    // 0027 只能在错误详情回填完成后提交；之后的新升级不再扫描历史事件。
    if runner.version_exists(26) && last_applied < 27 {
        report(
            "usage_backfill",
            "Preparing request classification counters",
            0,
            None,
        );
        // 0026 先建立新列、视图与触发器；尝试错误详情必须在其后、计数回填 0027 之前写入。
        runner
            .run_direct(Some(26), pinned.connection(), false)
            .await?;
        report(
            "usage_backfill",
            "Backfilling attempt error details",
            0,
            None,
        );
        crate::interaction_observation::upgrade::backfill_attempt_error_details_sqlite(
            pinned.connection(),
        )
        .await?;
    }
    if runner.version_exists(30) && last_applied < 31 {
        runner
            .run_direct(Some(30), pinned.connection(), false)
            .await?;
        report(
            "model_pinning",
            "Converting edited Provider Model snapshots",
            0,
            None,
        );
        crate::provider_models::pinning_migration::run_sqlite(pinned.connection()).await?;
    }
    if runner.version_exists(32) && last_applied < 33 {
        runner
            .run_direct(Some(32), pinned.connection(), false)
            .await?;
        let finalized: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version=33 AND success)",
        )
        .fetch_one(pinned.connection())
        .await?;
        if !finalized {
            report("history_data", "Normalizing history storage", 0, None);
            crate::turn_chain::upgrade::normalize_sqlite(pinned.connection()).await?;
        }
    }
    if runner.version_exists(35) && last_applied < 35 {
        // 先应用凭据迁移之前的 schema，清理才能依赖已存在的观察与映射表。
        runner
            .run_direct(Some(34), pinned.connection(), false)
            .await?;
        let finalized: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version=35 AND success)",
        )
        .fetch_one(pinned.connection())
        .await?;
        if !finalized {
            report(
                "credential_cleanup",
                "Removing retired credential rules",
                0,
                None,
            );
            crate::interaction_observation::upgrade::retire_kingfisher_discoveries_sqlite(
                pinned.connection(),
            )
            .await?;
        }
    }
    if runner.version_exists(37) && last_applied < 38 {
        runner
            .run_direct(Some(37), pinned.connection(), false)
            .await?;
        let finalized: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version=38 AND success)",
        )
        .fetch_one(pinned.connection())
        .await?;
        if !finalized {
            report(
                "content_store",
                "Converting shared content storage",
                0,
                None,
            );
            crate::content_upgrade::run_sqlite(pinned.connection()).await?;
        }
    }
    if runner.version_exists(39) && last_applied < 40 {
        // 0039 只新增列与引用表；回填读取旧 expires_at，0040 才移除它并收紧约束。
        runner
            .run_direct(Some(39), pinned.connection(), false)
            .await?;
        let finalized: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version=40 AND success)",
        )
        .fetch_one(pinned.connection())
        .await?;
        if !finalized {
            report("retention_data", "Converting dependency retention", 0, None);
            crate::turn_chain::upgrade::retention_sqlite(pinned.connection()).await?;
        }
    }
    if runner.version_exists(41) && last_applied < 42 {
        report(
            "observation_schema",
            "Preparing normalized observation schema",
            0,
            None,
        );
        runner
            .run_direct(Some(41), pinned.connection(), false)
            .await?;
        let finalized: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version=42 AND success)",
        )
        .fetch_one(pinned.connection())
        .await?;
        if !finalized {
            report(
                "observation_data",
                "Normalizing observation history",
                0,
                None,
            );
            crate::interaction_observation::upgrade_normalize::normalize_sqlite(
                pinned.connection(),
            )
            .await?;
        }
    }
    if runner.version_exists(53) && last_applied < 53 {
        runner
            .run_direct(Some(52), pinned.connection(), false)
            .await?;
        let finalized: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version=53 AND success)",
        )
        .fetch_one(pinned.connection())
        .await?;
        if !finalized {
            // 更早的重建可能关闭了外键；删除映射与执行 0053 必须保持外键开启以触发 GC 级联。
            ensure_sqlite_foreign_keys(pinned.connection()).await?;
            crate::credential_mapping_upgrade::run_sqlite(pinned.connection()).await?;
            runner
                .run_direct(Some(53), pinned.connection(), false)
                .await?;
        }
    }
    if runner.version_exists(55) && last_applied < 55 {
        runner
            .run_direct(Some(54), pinned.connection(), false)
            .await?;
        let finalized: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version=55 AND success)",
        )
        .fetch_one(pinned.connection())
        .await?;
        if !finalized {
            // 0055 删除退役映射依赖 redaction_mapping_gc 外键级联，必须在关闭外键执行 0072 前保持外键开启完成 0055。
            ensure_sqlite_foreign_keys(pinned.connection()).await?;
            crate::credential_mapping_upgrade::retire_sqlite(pinned.connection()).await?;
            runner
                .run_direct(Some(55), pinned.connection(), false)
                .await?;
        }
    }
    report(
        "schema_migrations",
        "Applying database schema migrations",
        0,
        None,
    );
    if requires_rebuild && runner.version_exists(72) && last_applied < 72 {
        // 55..71 均不重建被引用表，保持外键开启直到 0072 重建前再关闭外键约束。
        runner
            .run_direct(Some(71), pinned.connection(), false)
            .await?;
        sqlx::query("PRAGMA foreign_keys=OFF")
            .execute(pinned.connection())
            .await?;
    } else if requires_rebuild {
        sqlx::query("PRAGMA foreign_keys=OFF")
            .execute(pinned.connection())
            .await?;
    }
    if runner.version_exists(88) && last_applied < 88 {
        runner
            .run_direct(Some(87), pinned.connection(), false)
            .await?;
        ensure_sqlite_foreign_keys(pinned.connection()).await?;
        project_key_usage::sqlite(pinned.connection()).await?;
    }
    // 0090 归并历史检查点，0092 与 0109 构建观测索引。只在升级连接上让排序使用临时文件；
    // 失败或取消时 pinned 关闭连接，成功时恢复调用方配置，正常启动不切换。
    let migrate_facts = runner.version_exists(92) && last_applied < 92;
    let rebuild_text_routes = last_applied < 109 && runner.version_exists(109);
    let spill =
        migrate_facts || rebuild_text_routes || (runner.version_exists(90) && last_applied < 90);
    let temp_store: i64 = if spill {
        let mode = sqlx::query_scalar("PRAGMA temp_store")
            .fetch_one(pinned.connection())
            .await?;
        if mode != 1 {
            sqlx::query("PRAGMA temp_store=FILE")
                .execute(pinned.connection())
                .await?;
        }
        mode
    } else {
        1
    };
    if migrate_facts {
        runner
            .run_direct(Some(91), pinned.connection(), false)
            .await?;
        report("observation_data", "Migrating observation records", 0, None);
        observation_facts::sqlite(pinned.connection()).await?;
    }
    if last_applied < 97 && runner.version_exists(97) {
        if last_applied < 96 {
            runner
                .run_direct(Some(96), pinned.connection(), false)
                .await?;
        }
        report("api_key_ownership", "Updating API key ownership", 0, None);
        runner
            .run_direct(Some(97), pinned.connection(), false)
            .await?;
        report(
            "schema_migrations",
            "Applying database schema migrations",
            0,
            None,
        );
    }
    if rebuild_text_routes {
        // 从 0087 或更早版本跨级升级时，0088 的数据钩子已重新开启外键。
        // 0109 切换父表前必须再次关闭，否则 DROP TABLE 会级联删除目标和项目引用。
        if last_applied < 108 {
            runner
                .run_direct(Some(108), pinned.connection(), false)
                .await?;
        }
        sqlx::query("PRAGMA foreign_keys=OFF")
            .execute(pinned.connection())
            .await?;
    }
    runner.run_direct(None, pinned.connection(), false).await?;
    if temp_store != 1 {
        sqlx::query(if temp_store == 2 {
            "PRAGMA temp_store=MEMORY"
        } else {
            "PRAGMA temp_store=DEFAULT"
        })
        .execute(pinned.connection())
        .await?;
    }
    if host.is_none() {
        report("migration_verify", "Verifying database integrity", 0, None);
    }
    if requires_rebuild {
        let violations: Vec<(String, i64, String, i64)> =
            sqlx::query_as("PRAGMA foreign_key_check")
                .fetch_all(pinned.connection())
                .await?;
        ensure!(
            violations.is_empty(),
            "migration created foreign key violations: {violations:?}"
        );
    }
    ensure_sqlite_foreign_keys(pinned.connection()).await?;
    Migrate::unlock(pinned.connection()).await?;
    pinned.finish().await?;
    tracing::info!(
        backend = "sqlite",
        elapsed_ms = started.elapsed().as_millis(),
        "Database migration completed"
    );
    Ok(())
}

/// 应用受支持的增量迁移并转换历史数据。旧 Debug manifest 非空时必须提供诊断目录。
pub async fn migrate_postgres(pool: &PgPool, diagnostics: Option<&Path>) -> anyhow::Result<()> {
    run_postgres_migrator(pool, &POSTGRES_MIGRATOR, diagnostics).await
}

/// Isolate SQLx's session-level advisory lock, including in schema exports.
/// 已完整升级时只校验历史，不执行历史转换。
pub async fn run_postgres_migrator(
    pool: &PgPool,
    migrator: &Migrator,
    diagnostics: Option<&Path>,
) -> anyhow::Result<()> {
    run_postgres_locked(pool, migrator, diagnostics, None).await
}

async fn run_postgres_locked(
    pool: &PgPool,
    migrator: &Migrator,
    diagnostics: Option<&Path>,
    host: Option<&dyn HostMigrations>,
) -> anyhow::Result<()> {
    let started = std::time::Instant::now();
    tracing::info!(backend = "postgres", "Starting database migration");
    report(
        "migration_validate",
        "Waiting for database migration lock",
        0,
        None,
    );
    let mut connection = pool.acquire().await?;
    // 失败和取消时也不能把会话锁、search_path 或未决事务带回连接池。
    connection.close_on_drop();
    Migrate::lock(&mut *connection).await?;
    if let Some(host) = host {
        // 不在持有核心锁时无限阻塞后端：等待期间取消必须能立即关闭会话。
        let wait = async {
            while !sqlx::query_scalar::<_, bool>("SELECT pg_catalog.pg_try_advisory_lock($1)")
                .bind(host.postgres_lock_key())
                .fetch_one(&mut *connection)
                .await?
            {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Ok::<_, sqlx::Error>(())
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), wait)
            .await
            .map_err(|_| anyhow::anyhow!("timed out waiting for host migration lock"))??;
    }
    report(
        "migration_validate",
        "Checking database migration history",
        0,
        None,
    );
    let mut runner = unlocked_runner(migrator);
    let applied = reject_incompatible_postgres(&mut connection, &mut runner).await?;
    if let Some(host) = host {
        host.validate_postgres(&mut connection).await?;
    }
    pin_postgres_schema(&mut connection, false).await?;
    let last_applied = if applied == 0 {
        0
    } else {
        runner.migrations[applied - 1].version
    };
    // 在 advisory lock 内判定，避免与其他启动实例交错。
    if applied == runner.iter().count() {
        // 已完整升级：不再执行没有待处理工作的历史转换或重复校验。
        if let Some(host) = host {
            host.apply_postgres(&mut connection).await?;
        }
        report(
            "migration_verify",
            "Releasing database migration lock",
            0,
            None,
        );
        release_postgres_locks(&mut connection, host).await?;
        tracing::info!(
            backend = "postgres",
            applied_migrations = applied,
            elapsed_ms = started.elapsed().as_millis(),
            "Database migration history is current; skipped history conversions"
        );
        return Ok(());
    }
    if runner.version_exists(7) && last_applied < 33 {
        report("history_schema", "Preparing history schema", 0, None);
        runner.run_direct(Some(6), &mut *connection, false).await?;
        runner.run_direct(Some(7), &mut *connection, false).await?;
        report("history_data", "Checking history conversion", 0, None);
        crate::turn_chain::upgrade::convert_history_postgres(&mut connection).await?;
    }
    if runner.version_exists(8) && last_applied < 42 {
        report("debug_manifests", "Checking diagnostic manifests", 0, None);
        crate::interaction_observation::upgrade::export_debug_manifests_postgres(
            &mut connection,
            diagnostics,
        )
        .await?;
        report(
            "observation_schema",
            "Preparing observation schema",
            0,
            None,
        );
        runner.run_direct(Some(8), &mut *connection, false).await?;
        report(
            "observation_data",
            "Checking observation conversion",
            0,
            None,
        );
        crate::interaction_observation::upgrade::convert_event_storage_postgres(&mut connection)
            .await?;
    }
    // 0027 只能在错误详情回填完成后提交；之后的新升级不再扫描历史事件。
    if runner.version_exists(26) && last_applied < 27 {
        report(
            "usage_backfill",
            "Preparing request classification counters",
            0,
            None,
        );
        // 0026 先建立新列、视图与触发器；尝试错误详情必须在其后、计数回填 0027 之前写入。
        runner.run_direct(Some(26), &mut *connection, false).await?;
        report(
            "usage_backfill",
            "Backfilling attempt error details",
            0,
            None,
        );
        crate::interaction_observation::upgrade::backfill_attempt_error_details_postgres(
            &mut connection,
        )
        .await?;
    }
    if runner.version_exists(30) && last_applied < 31 {
        runner.run_direct(Some(30), &mut *connection, false).await?;
        report(
            "model_pinning",
            "Converting edited Provider Model snapshots",
            0,
            None,
        );
        crate::provider_models::pinning_migration::run_postgres(&mut connection).await?;
    }
    if runner.version_exists(32) && last_applied < 33 {
        runner.run_direct(Some(32), &mut *connection, false).await?;
        let finalized: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version=33 AND success)",
        )
        .fetch_one(&mut *connection)
        .await?;
        if !finalized {
            report("history_data", "Normalizing history storage", 0, None);
            crate::turn_chain::upgrade::normalize_postgres(&mut connection).await?;
        }
    }
    if runner.version_exists(35) && last_applied < 35 {
        // 先应用凭据迁移之前的 schema，清理才能依赖已存在的观察与映射表。
        runner.run_direct(Some(34), &mut *connection, false).await?;
        let finalized: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version=35 AND success)",
        )
        .fetch_one(&mut *connection)
        .await?;
        if !finalized {
            report(
                "credential_cleanup",
                "Removing retired credential rules",
                0,
                None,
            );
            crate::interaction_observation::upgrade::retire_kingfisher_discoveries_postgres(
                &mut connection,
            )
            .await?;
        }
    }
    if runner.version_exists(37) && last_applied < 38 {
        runner.run_direct(Some(37), &mut *connection, false).await?;
        let finalized: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version=38 AND success)",
        )
        .fetch_one(&mut *connection)
        .await?;
        if !finalized {
            report(
                "content_store",
                "Converting shared content storage",
                0,
                None,
            );
            crate::content_upgrade::run_postgres(&mut connection).await?;
        }
    }
    if runner.version_exists(39) && last_applied < 40 {
        // 0039 只新增列与引用表；回填读取旧 expires_at，0040 才移除它并收紧约束。
        runner.run_direct(Some(39), &mut *connection, false).await?;
        let finalized: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version=40 AND success)",
        )
        .fetch_one(&mut *connection)
        .await?;
        if !finalized {
            report("retention_data", "Converting dependency retention", 0, None);
            crate::turn_chain::upgrade::retention_postgres(&mut connection).await?;
        }
    }
    if runner.version_exists(41) && last_applied < 42 {
        report(
            "observation_schema",
            "Preparing normalized observation schema",
            0,
            None,
        );
        runner.run_direct(Some(41), &mut *connection, false).await?;
        let finalized: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version=42 AND success)",
        )
        .fetch_one(&mut *connection)
        .await?;
        if !finalized {
            report(
                "observation_data",
                "Normalizing observation history",
                0,
                None,
            );
            crate::interaction_observation::upgrade_normalize::normalize_postgres(&mut connection)
                .await?;
        }
    }
    if runner.version_exists(53) && last_applied < 53 {
        runner.run_direct(Some(52), &mut *connection, false).await?;
        let finalized: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version=53 AND success)",
        )
        .fetch_one(&mut *connection)
        .await?;
        if !finalized {
            crate::credential_mapping_upgrade::run_postgres(&mut connection).await?;
        }
    }
    if runner.version_exists(55) && last_applied < 55 {
        runner.run_direct(Some(54), &mut *connection, false).await?;
        let finalized: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version=55 AND success)",
        )
        .fetch_one(&mut *connection)
        .await?;
        if !finalized {
            crate::credential_mapping_upgrade::retire_postgres(&mut connection).await?;
        }
    }
    report(
        "schema_migrations",
        "Applying database schema migrations",
        0,
        None,
    );
    if runner.version_exists(88) && last_applied < 88 {
        runner.run_direct(Some(87), &mut *connection, false).await?;
        project_key_usage::postgres(&mut connection).await?;
    }
    if runner.version_exists(92) && last_applied < 92 {
        runner.run_direct(Some(91), &mut *connection, false).await?;
        report("observation_data", "Migrating observation records", 0, None);
        observation_facts::postgres(&mut connection).await?;
    }
    if last_applied < 97 && runner.version_exists(97) {
        if last_applied < 96 {
            runner.run_direct(Some(96), &mut *connection, false).await?;
        }
        report("api_key_ownership", "Updating API key ownership", 0, None);
        runner.run_direct(Some(97), &mut *connection, false).await?;
        report(
            "schema_migrations",
            "Applying database schema migrations",
            0,
            None,
        );
    }
    runner.run_direct(None, &mut *connection, false).await?;
    if let Some(host) = host {
        host.apply_postgres(&mut connection).await?;
    }
    report(
        "migration_verify",
        "Releasing database migration lock",
        0,
        None,
    );
    release_postgres_locks(&mut connection, host).await?;
    tracing::info!(
        backend = "postgres",
        elapsed_ms = started.elapsed().as_millis(),
        "Database migration completed"
    );
    Ok(())
}

/// 校验历史兼容性，并返回连续成功应用的迁移数量；该数量用于判定是否已完整升级。
async fn reject_incompatible_sqlite(
    connection: &mut sqlx::SqliteConnection<'_>,
    migrator: &mut Migrator,
) -> anyhow::Result<usize> {
    let has_history: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = '_sqlx_migrations')")
        .fetch_one(&mut *connection)
    .await?;
    if has_history {
        let rows: Vec<(i64, bool, Vec<u8>)> = sqlx::query_as(
            "SELECT version, success = 1, checksum FROM _sqlx_migrations ORDER BY version",
        )
        .fetch_all(&mut *connection)
        .await?;
        if rows.is_empty() {
            let tables: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND name <> '_sqlx_migrations'",
            )
            .fetch_one(&mut *connection)
            .await?;
            ensure!(tables == 0, "{UNRECOGNIZED_TABLES}");
        }
        supported_history(&rows, migrator)?;
        Ok(rows.len())
    } else {
        let tables: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        )
        .fetch_one(&mut *connection)
        .await?;
        ensure!(tables == 0, "{UNRECOGNIZED_TABLES}");
        Ok(0)
    }
}

async fn release_postgres_locks(
    connection: &mut sqlx::PgConnection<'_>,
    host: Option<&dyn HostMigrations>,
) -> anyhow::Result<()> {
    if let Some(host) = host {
        let released: bool = sqlx::query_scalar("SELECT pg_catalog.pg_advisory_unlock($1)")
            .bind(host.postgres_lock_key())
            .fetch_one(&mut *connection)
            .await?;
        ensure!(released, "host migration lock not held");
    }
    Migrate::unlock(connection).await?;
    Ok(())
}

/// 在原 search_path 中核对未限定的账本名是否指向当前 schema 的持久普通表。
/// 仅真正缺表返回 false；空路径、临时遮蔽、跨 schema 回退和非表对象均报错。
pub async fn postgres_ledger_exists(
    connection: &mut sqlx::PgConnection<'_>,
    name: &str,
) -> anyhow::Result<bool> {
    let (schema, local, valid): (Option<String>, Option<bool>, Option<bool>) = sqlx::query_as(
        "SELECT pg_catalog.current_schema()::text, n.nspname = pg_catalog.current_schema(),
                c.relkind = 'r' AND c.relpersistence = 'p'
         FROM (SELECT 1) AS anchor LEFT JOIN pg_catalog.pg_class c
           ON c.relname = $1 AND pg_catalog.pg_table_is_visible(c.oid)
         LEFT JOIN pg_catalog.pg_namespace n ON c.relnamespace = n.oid",
    )
    .bind(name)
    .fetch_one(connection)
    .await?;
    ensure!(schema.is_some(), "no migration schema in search_path");
    ensure!(
        local != Some(false),
        "migration ledger {name} outside current schema"
    );
    ensure!(
        valid != Some(false),
        "migration ledger {name} is not a permanent table"
    );
    Ok(valid.is_some())
}

/// 在已核准的 PostgreSQL 迁移会话固定查找与建表位置。独立执行器必须传 local=true
/// 并置于事务内；会话级设置仅用于关闭后不归池的专用连接。路径不可用时报错。
pub async fn pin_postgres_schema(
    connection: &mut sqlx::PgConnection<'_>,
    local: bool,
) -> anyhow::Result<()> {
    let schema: Option<String> = sqlx::query_scalar(
        "SELECT pg_catalog.set_config('search_path',pg_catalog.quote_ident(pg_catalog.current_schema()) || ', pg_temp', $1)",
    ).bind(local).fetch_one(connection).await?;
    ensure!(schema.is_some(), "no migration schema in search_path");
    Ok(())
}

/// 校验历史兼容性，并返回连续成功应用的迁移数量；该数量用于判定是否已完整升级。
async fn reject_incompatible_postgres(
    connection: &mut sqlx::PgConnection<'_>,
    migrator: &mut Migrator,
) -> anyhow::Result<usize> {
    let has_history = postgres_ledger_exists(connection, "_sqlx_migrations").await?;
    if has_history {
        let rows: Vec<(i64, bool, Vec<u8>)> = sqlx::query_as(
            "SELECT version, success, checksum FROM _sqlx_migrations ORDER BY version",
        )
        .fetch_all(&mut *connection)
        .await?;
        if rows.is_empty() {
            let tables: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = current_schema() AND table_type = 'BASE TABLE' AND table_name <> '_sqlx_migrations'",
            )
            .fetch_one(&mut *connection)
            .await?;
            ensure!(tables == 0, "{UNRECOGNIZED_TABLES}");
        }
        supported_history(&rows, migrator)?;
        Ok(rows.len())
    } else {
        let tables: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM information_schema.tables \
             WHERE table_schema = current_schema() AND table_type = 'BASE TABLE'",
        )
        .fetch_one(&mut *connection)
        .await?;
        ensure!(tables == 0, "{UNRECOGNIZED_TABLES}");
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::{SQLITE_MIGRATOR, migrate_postgres, migrate_sqlite};
    use sqlx::{
        SqlSafeStr,
        migrate::{Migration, MigrationType, Migrator},
        sqlite::SqlitePoolOptions,
    };

    macro_rules! generation_config_upgrade_fixture {
        ($name:ident, $pool:ty, $migrate:ident, $project_update:expr, $project_select:expr) => {
            async fn $name(pool: &$pool, old: serde_json::Value, image: bool, speech: bool) {
                sqlx::query("INSERT INTO settings(name,value) VALUES ('media_generation_config',$1) ON CONFLICT(name) DO UPDATE SET value=excluded.value")
                    .bind(old.to_string()).execute(pool).await.unwrap();
                let overrides = serde_json::json!({
                    "media_generation": {
                        "image": {"mode":"override","config":{"enabled":false,"route_id":"deleted-image","model_ids":["gone"]}},
                        "speech": {"mode":"override","config":{"enabled":true,"route_id":"deleted-speech"}}
                    },
                    "history_recall":{"mode":"override","config":{"enabled":true}},
                    "future_feature":{"kept":42}
                });
                sqlx::query($project_update).bind(overrides.to_string()).execute(pool).await.unwrap();
                // A separate project exercises explicit inheritance and the inverse booleans.
                sqlx::query("INSERT INTO projects(id,name) VALUES ('inherit-gen','Inherit generation'),('inverse-gen','Inverse generation')")
                    .execute(pool).await.unwrap();
                let inherit = serde_json::json!({"media_generation":{"image":{"mode":"inherit"},"speech":{"mode":"inherit"}},"kept":true});
                let update_inherit = $project_update.replace("id='default'", "id='inherit-gen'");
                sqlx::query(sqlx::AssertSqlSafe(update_inherit)).bind(inherit.to_string()).execute(pool).await.unwrap();
                let inverse = serde_json::json!({"media_generation":{"image":{"mode":"override","config":{"enabled":true,"route_id":null}},"speech":{"mode":"override","config":{"enabled":false,"route_id":"stale"}}}});
                let update_inverse = $project_update.replace("id='default'", "id='inverse-gen'");
                sqlx::query(sqlx::AssertSqlSafe(update_inverse)).bind(inverse.to_string()).execute(pool).await.unwrap();
                $migrate(pool, None).await.unwrap();
                let raw: String = sqlx::query_scalar("SELECT value FROM settings WHERE name='media_generation_config'").fetch_one(pool).await.unwrap();
                assert_eq!(serde_json::from_str::<serde_json::Value>(&raw).unwrap(), serde_json::json!({"image":{"enabled":image},"speech":{"enabled":speech}}));
                let projects: Vec<(String,String)> = sqlx::query_as($project_select).fetch_all(pool).await.unwrap();
                let read = |id: &str| -> serde_json::Value { serde_json::from_str(&projects.iter().find(|(key,_)| key == id).unwrap().1).unwrap() };
                let default = read("default");
                assert_eq!(default["media_generation"], serde_json::json!({"image":{"mode":"override","config":{"enabled":false}},"speech":{"mode":"override","config":{"enabled":true}}}));
                assert_eq!(default["history_recall"], overrides["history_recall"]);
                assert_eq!(default["future_feature"], overrides["future_feature"]);
                assert_eq!(read("inherit-gen"), inherit);
                assert_eq!(read("inverse-gen")["media_generation"], serde_json::json!({"image":{"mode":"override","config":{"enabled":true}},"speech":{"mode":"override","config":{"enabled":false}}}));
                let before: Vec<(i64, Vec<u8>)> = sqlx::query_as("SELECT version,checksum FROM _sqlx_migrations ORDER BY version").fetch_all(pool).await.unwrap();
                $migrate(pool, None).await.unwrap();
                let after: Vec<(i64, Vec<u8>)> = sqlx::query_as("SELECT version,checksum FROM _sqlx_migrations ORDER BY version").fetch_all(pool).await.unwrap();
                assert_eq!(before, after);
                assert_eq!(sqlx::query_scalar::<_,String>("SELECT value FROM settings WHERE name='media_generation_config'").fetch_one(pool).await.unwrap(), raw);
                assert_eq!(sqlx::query_as::<_,(String,String)>($project_select).fetch_all(pool).await.unwrap(), projects);
            }
        };
    }

    generation_config_upgrade_fixture!(
        sqlite_generation_config_fixture,
        sqlx::SqlitePool,
        migrate_sqlite,
        "UPDATE projects SET feature_overrides_json=$1 WHERE id='default'",
        "SELECT id,feature_overrides_json FROM projects ORDER BY id"
    );
    generation_config_upgrade_fixture!(
        postgres_generation_config_fixture,
        sqlx::PgPool,
        migrate_postgres,
        "UPDATE projects SET feature_overrides_json=$1::jsonb WHERE id='default'",
        "SELECT id,feature_overrides_json::text FROM projects ORDER BY id"
    );

    fn old_generation_configs() -> [(serde_json::Value, bool, bool); 5] {
        [
            (
                serde_json::json!({"enabled":true,"image":{"route_id":"deleted-route"}}),
                true,
                false,
            ),
            (
                serde_json::json!({"enabled":false,"image":{"route_id":null}}),
                false,
                false,
            ),
            (
                serde_json::json!({"image":{"enabled":false,"route_id":"stale"},"speech":{"enabled":true,"route_id":"missing"}}),
                false,
                true,
            ),
            (
                serde_json::json!({"image":{"enabled":true,"route_id":"missing","model_ids":["removed"]},"speech":{"enabled":false,"route_id":"gone"}}),
                true,
                false,
            ),
            (
                serde_json::json!({"enabled":true,"image":{"enabled":false,"route_id":"missing"},"speech":{"enabled":false,"route_id":null}}),
                false,
                false,
            ),
        ]
    }

    #[tokio::test]
    async fn sqlite_generation_config_upgrade_preserves_enablement_and_project_overrides() {
        for (old, image, speech) in old_generation_configs() {
            let pool = sqlite_pool_through(85).await;
            sqlite_generation_config_fixture(&pool, old, image, speech).await;
            pool.close().await;
        }
    }

    #[tokio::test]
    async fn postgres_generation_config_upgrade_preserves_enablement_and_project_overrides_when_configured()
     {
        let Some(url) = std::env::var("STRAVIA_TEST_POSTGRES_URL")
            .ok()
            .or_else(|| std::env::var("DB_URL").ok())
            .or_else(|| std::env::var("DATABASE_URL").ok())
        else {
            return;
        };
        for (old, image, speech) in old_generation_configs() {
            let isolated = crate::test_support::IsolatedPostgresSchema::connect_through(
                &url,
                "generation_config",
                85,
                2,
            )
            .await
            .unwrap();
            postgres_generation_config_fixture(&isolated.pool, old, image, speech).await;
            isolated.close().await.unwrap();
        }
    }

    const RETAINED_VALUE_SQL: &str = "CREATE TABLE retained_value (\n    id INTEGER PRIMARY KEY,\n    value TEXT NOT NULL\n);\nINSERT INTO retained_value VALUES (1, 'kept');\n";

    fn retained_value_migrator(sql: String, upgrade: bool) -> Migrator {
        let mut migrations = vec![Migration::new(
            1,
            "retained value".into(),
            MigrationType::Simple,
            sqlx::AssertSqlSafe(sql).into_sql_str(),
            false,
        )];
        if upgrade {
            migrations.push(Migration::new(
                2,
                "upgrade version".into(),
                MigrationType::Simple,
                "ALTER TABLE retained_value ADD COLUMN upgrade_version INTEGER NOT NULL DEFAULT 2;\n"
                    .into_sql_str(),
                false,
            ));
        }
        Migrator::with_migrations(migrations)
    }

    fn parent_child_migrator(upgrade: bool) -> Migrator {
        let mut migrations = vec![Migration::new(
            1,
            "foreign key fixture".into(),
            MigrationType::Simple,
            "CREATE TABLE parent (id TEXT PRIMARY KEY);\nCREATE TABLE child (id TEXT PRIMARY KEY, parent_id TEXT NOT NULL REFERENCES parent(id));\nINSERT INTO parent VALUES ('kept');\n".into_sql_str(),
            false,
        )];
        if upgrade {
            migrations.push(Migration::new(
                2,
                "upgrade version".into(),
                MigrationType::Simple,
                "ALTER TABLE parent ADD COLUMN upgrade_version INTEGER NOT NULL DEFAULT 2;\n"
                    .into_sql_str(),
                false,
            ));
        }
        Migrator::with_migrations(migrations)
    }

    const ROUTE_PURPOSE_FIXTURE: &str = r#"
        INSERT INTO providers(id,name,protocol,base_url,api_key) VALUES ('p','Provider','openai','https://example.invalid','key');
        INSERT INTO models(id,model_id,output_modality) VALUES
            ('route','public','text'), ('collision','public-web-search','image'), ('unknown','unknown',NULL);
        INSERT INTO settings(name,value) VALUES ('web_search_config',
            '{"enabled":false,"revision":7,"backend":{"kind":"external","route_id":"public"},"max_turns":4,"extra":"kept"}');
        INSERT INTO provider_models(provider_id,model_id,source_kind,presence,metadata_json) VALUES
            ('p','text-model','manual','present','{"modalities":{"output":["text"]}}'),
            ('p','image-model','manual','present','{"modalities":{"output":["image"]}}'),
            ('p','vendor/Alias','manual','present','{"modalities":{"output":["text"]}}'),
            ('p','a/ambiguous','manual','present','{"modalities":{"output":["text"]}}'),
            ('p','b/ambiguous','manual','present','{"modalities":{"output":["text"]}}');
        INSERT INTO model_backends(id,model_id,provider_id,model) VALUES
            ('t1','route','p','text-model'), ('t2','route','p','image-model'),
            ('t3','route','p','other/ALIAS'), ('t4','route','p','ambiguous'),
            ('t5','route','p','missing'), ('t6','route','p','text-model');
        UPDATE model_backends SET enabled = false WHERE id = 't6';
        INSERT INTO model_backends(id,model_id,provider_id,model)
            VALUES ('web-search-target:7431:0','collision','p','text-model');
    "#;

    macro_rules! assert_route_purpose_upgrade {
        ($pool:expr) => {{
            let config: String = sqlx::query_scalar("SELECT value FROM settings WHERE name='web_search_config'")
                .fetch_one(&$pool).await.unwrap();
            let config: serde_json::Value = serde_json::from_str(&config).unwrap();
            assert_eq!(config["backend"]["route_id"], "public-web-search-1");
            assert_eq!(config["enabled"], false);
            assert_eq!(config["revision"], 7);
            assert_eq!(config["extra"], "kept");
            let routes: Vec<(String, Option<String>)> = sqlx::query_as(
                "SELECT model_id, purpose FROM models ORDER BY model_id")
                .fetch_all(&$pool).await.unwrap();
            assert_eq!(routes, vec![
                ("public".into(), Some("inference".into())),
                ("public-web-search".into(), Some("image_generation".into())),
                ("public-web-search-1".into(), Some("web_search".into())),
                ("unknown".into(), None),
            ]);
            let targets: Vec<(String, i32)> = sqlx::query_as(
                "SELECT t.model, CAST(CASE WHEN t.enabled THEN 1 ELSE 0 END AS INTEGER) FROM model_backends t JOIN models m ON m.id=t.model_id WHERE m.model_id='public-web-search-1' ORDER BY t.model, t.enabled")
                .fetch_all(&$pool).await.unwrap();
            assert_eq!(targets, vec![("ambiguous".into(), 0), ("image-model".into(), 0),
                ("missing".into(), 0), ("other/ALIAS".into(), 1),
                ("text-model".into(), 0), ("text-model".into(), 1)]);
            let originals: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM model_backends WHERE model_id='route'")
                .fetch_one(&$pool).await.unwrap();
            assert_eq!(originals, 6);
            let collision_copy: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM model_backends WHERE id='web-search-target:7431:1'")
                .fetch_one(&$pool).await.unwrap();
            assert_eq!(collision_copy, 1);
            assert!(sqlx::query("UPDATE models SET purpose='text' WHERE id='route'")
                .execute(&$pool).await.is_err());
            assert!(sqlx::query("SELECT output_modality FROM models")
                .execute(&$pool).await.is_err());
        }};
    }

    #[tokio::test]
    async fn sqlite_route_purpose_upgrade_preserves_search_binding_and_eligibility() {
        let pool = sqlite_pool_through(56).await;
        sqlx::raw_sql(ROUTE_PURPOSE_FIXTURE)
            .execute(&pool)
            .await
            .unwrap();
        migrate_sqlite(&pool, None).await.unwrap();
        assert_route_purpose_upgrade!(pool);
        migrate_sqlite(&pool, None).await.unwrap();
        assert_route_purpose_upgrade!(pool);
    }

    #[tokio::test]
    async fn postgres_route_purpose_upgrade_preserves_search_binding_and_eligibility_when_configured()
     {
        let Some(url) = std::env::var("DB_URL")
            .ok()
            .or_else(|| std::env::var("DATABASE_URL").ok())
        else {
            return;
        };
        let isolated = crate::test_support::IsolatedPostgresSchema::connect_through(
            &url,
            "route_purpose",
            56,
            2,
        )
        .await
        .unwrap();
        let pool = isolated.pool.clone();
        sqlx::raw_sql(ROUTE_PURPOSE_FIXTURE)
            .execute(&pool)
            .await
            .unwrap();
        migrate_postgres(&pool, None).await.unwrap();
        assert_route_purpose_upgrade!(pool);
        migrate_postgres(&pool, None).await.unwrap();
        assert_route_purpose_upgrade!(pool);
        isolated.close().await.unwrap();
    }

    macro_rules! assert_unresolved_route_binding {
        ($pool:expr) => {{
            let value: String =
                sqlx::query_scalar("SELECT value FROM settings WHERE name='web_search_config'")
                    .fetch_one(&$pool)
                    .await
                    .unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&value).unwrap()["backend"]["route_id"],
                "missing-route"
            );
            let routes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM models")
                .fetch_one(&$pool)
                .await
                .unwrap();
            assert_eq!(routes, 1);
        }};
    }

    #[tokio::test]
    async fn sqlite_route_purpose_failure_rolls_back_and_retries() {
        let directory = tempfile::tempdir().unwrap();
        let pool = sqlite_file_pool_through(directory.path(), 56).await;
        sqlx::raw_sql(ROUTE_PURPOSE_FIXTURE)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql("CREATE TRIGGER reject_search_copy BEFORE INSERT ON model_backends WHEN NEW.id LIKE 'web-search-target:%' BEGIN SELECT RAISE(ABORT, 'injected failure'); END;")
            .execute(&pool).await.unwrap();
        assert!(migrate_sqlite(&pool, None).await.is_err());
        let version: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(version, 56);
        let old: String = sqlx::query_scalar("SELECT output_modality FROM models WHERE id='route'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(old, "text");
        sqlx::query("DROP TRIGGER reject_search_copy")
            .execute(&pool)
            .await
            .unwrap();
        migrate_sqlite(&pool, None).await.unwrap();
        assert_route_purpose_upgrade!(pool);
    }

    #[tokio::test]
    async fn sqlite_route_purpose_keeps_unresolved_binding() {
        let pool = sqlite_pool_through(56).await;
        sqlx::raw_sql("INSERT INTO models(id,model_id,output_modality) VALUES ('r','public','image'); INSERT INTO settings(name,value) VALUES ('web_search_config','{\"enabled\":true,\"backend\":{\"kind\":\"external\",\"route_id\":\"missing-route\"}}');")
            .execute(&pool).await.unwrap();
        migrate_sqlite(&pool, None).await.unwrap();
        assert_unresolved_route_binding!(pool);
    }

    #[tokio::test]
    async fn postgres_route_purpose_keeps_unresolved_binding_when_configured() {
        let Some(url) = std::env::var("DB_URL")
            .ok()
            .or_else(|| std::env::var("DATABASE_URL").ok())
        else {
            return;
        };
        let isolated = crate::test_support::IsolatedPostgresSchema::connect_through(
            &url,
            "route_purpose_missing",
            56,
            2,
        )
        .await
        .unwrap();
        let pool = isolated.pool.clone();
        sqlx::raw_sql("INSERT INTO models(id,model_id,output_modality) VALUES ('r','public','image'); INSERT INTO settings(name,value) VALUES ('web_search_config','{\"enabled\":true,\"backend\":{\"kind\":\"external\",\"route_id\":\"missing-route\"}}');")
            .execute(&pool).await.unwrap();
        migrate_postgres(&pool, None).await.unwrap();
        assert_unresolved_route_binding!(pool);
        isolated.close().await.unwrap();
    }

    async fn sqlite_pool() -> sqlx::SqlitePool {
        SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("SQLite pool")
    }

    async fn sqlite_file_pool(directory: &std::path::Path) -> sqlx::SqlitePool {
        SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(directory.join("gateway.db"))
                    .create_if_missing(true)
                    .foreign_keys(true),
            )
            .await
            .expect("file-backed SQLite pool")
    }

    async fn sqlite_pool_through(max_version: i64) -> sqlx::SqlitePool {
        crate::test_support::migrated_sqlite_pool_through(max_version)
            .await
            .expect("cached prefix SQLite pool")
    }

    async fn sqlite_file_pool_through(
        directory: &std::path::Path,
        max_version: i64,
    ) -> sqlx::SqlitePool {
        crate::test_support::seed_sqlite_file_through(&directory.join("gateway.db"), max_version)
            .await
            .expect("cached prefix SQLite file");
        sqlite_file_pool(directory).await
    }

    // 同一序号的工具引用跨批；最后一个与普通引用冲突。首批必须可恢复，
    // 失败批不能推进游标或丢弃旧表，纠正源数据后不得重复第一批的引用。
    macro_rules! observation_fact_fixture {
        ($test:ident, $pool:ty, $migrate:ident) => {
            async fn $test(pool: &$pool) -> anyhow::Result<()> {
                sqlx::raw_sql(r#"
                    INSERT INTO interaction_observations(id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at)
                        VALUES('i','alice','i','r','route','failed',10,20);
                    INSERT INTO inference_run_observations(id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at,
                        inferred_retry,grouping_reason,diagnostic_source_run_id,has_new_user,superseded_by,failure_json)
                        VALUES('r','i','responses','route','superseded',FALSE,10,20,TRUE,'retry','p',TRUE,'child','{"code":"sample"}');
                    INSERT INTO observation_events(sequence,occurred_at,interaction_id,run_id,kind) VALUES
                        (0,10,'i','r','run_admitted'),(1,11,'i','r','model_thinking'),(2,12,'i','r','client_tool_result'),
                        (3,13,'i','r','request_failed'),(4,14,'i','r','run_state_changed'),(5,15,'i','r','client_tool_result');
                    INSERT INTO observation_blocks(sequence,interaction_id,run_id,model_turn_id,attempt_id,item_ordinal,channel,complete)
                        VALUES(1,'i','r','turn','attempt',7,'thinking',FALSE);
                    INSERT INTO content_scopes(id,principal) VALUES(99,'alice');
                "#).execute(pool).await?;
                let body = crate::storage_codec::encode(b"body".as_slice().into())?;
                sqlx::query("INSERT INTO contents(id,scope_id,digest,format,raw_len,body) VALUES(99,99,$1,0,4,$2)")
                    .bind(vec![0u8;32]).bind(body).execute(pool).await?;
                sqlx::raw_sql("INSERT INTO observation_event_contents(sequence,ordinal,content_id) VALUES(1,0,99),(5,0,99);
                    WITH RECURSIVE ids(n) AS (SELECT 0 UNION ALL SELECT n+1 FROM ids WHERE n < 404)
                    INSERT INTO observation_tool_results(sequence,ordinal,tool_id,is_error,content_id)
                    SELECT 2,n,'call',n=404,99 FROM ids;
                    INSERT INTO observation_tool_results(sequence,ordinal,tool_id,is_error,content_id) VALUES(5,0,'conflict',FALSE,99);")
                    .execute(pool).await?;
                assert!($migrate(pool,None).await.is_err());
                let done: i64 = sqlx::query_scalar("SELECT completed FROM observation_fact_cursor WHERE source=2").fetch_one(pool).await?;
                assert!(done > 0 && done < 405);
                let retained:i64 = sqlx::query_scalar("SELECT COUNT(*) FROM observation_tool_results").fetch_one(pool).await?;
                assert_eq!(retained,406);
                let copied:i64 = sqlx::query_scalar("SELECT COUNT(*) FROM observation_event_contents WHERE sequence=2").fetch_one(pool).await?;
                assert_eq!(copied,done);
                sqlx::query("DELETE FROM observation_event_contents WHERE sequence=5").execute(pool).await?;
                // 只有普通引用、没有旧工具结果行的事件不会经过工具迁移循环。
                sqlx::raw_sql("INSERT INTO observation_events(sequence,occurred_at,interaction_id,run_id,kind)
                    VALUES(6,16,'i','r','client_tool_result');
                    INSERT INTO observation_event_contents(sequence,ordinal,content_id) VALUES(6,0,99);")
                    .execute(pool).await?;
                let error = $migrate(pool,None).await.expect_err("invalid reference must block cutover");
                assert!(format!("{error:#}").contains("sequence 6"), "{error:#}");
                let retained:i64 = sqlx::query_scalar("SELECT COUNT(*) FROM observation_tool_results").fetch_one(pool).await?;
                assert_eq!(retained,406);
                sqlx::query("DELETE FROM observation_event_contents WHERE sequence=6").execute(pool).await?;
                $migrate(pool,None).await?;
                $migrate(pool,None).await?;
                let refs:(i64,i64) = sqlx::query_as("SELECT COUNT(*), COUNT(CASE WHEN ordinal=404 AND is_error THEN 1 END)
                    FROM observation_event_contents WHERE tool_id='call' AND sequence=2 AND content_id=99").fetch_one(pool).await?;
                assert_eq!(refs,(405,1));
                let block:(String,String,i64,bool) = sqlx::query_as("SELECT model_turn_id,attempt_id,item_ordinal,complete FROM observation_events WHERE sequence=1")
                    .fetch_one(pool).await?;
                assert_eq!(block,("turn".into(),"attempt".into(),7,false));
                // 当前 Run 投影改变不应改写旧快照。
                sqlx::query("UPDATE inference_run_observations SET status='completed',failure_json=NULL WHERE id='r'").execute(pool).await?;
                let rows:Vec<Vec<u8>> = sqlx::query_scalar("SELECT attrs FROM observation_events WHERE sequence IN (0,3,4) ORDER BY sequence").fetch_all(pool).await?;
                let payloads:Vec<serde_json::Value> = rows.iter().map(|bytes| -> anyhow::Result<_> {
                    Ok(serde_json::from_slice(&crate::storage_codec::decode(bytes)?)?)
                }).collect::<anyhow::Result<_>>()?;
                assert_eq!(payloads, [serde_json::json!({"inferred_retry":true,"has_new_user":true,"grouping_reason":"retry","diagnostic_source_run_id":"p"}),
                    serde_json::json!({"error":{"code":"sample"}}),serde_json::json!({"status":"superseded","superseded_by":"child"})]);
                for sql in ["UPDATE observation_events SET kind='changed' WHERE sequence=0",
                    "UPDATE observation_event_contents SET tool_id='different' WHERE sequence=2"] {
                    let error=sqlx::query(sql).execute(pool).await.expect_err("committed facts must be immutable");
                    assert!(error.to_string().contains("immutable"),"{error}");
                }
                sqlx::query("DELETE FROM interaction_observations WHERE id='i'").execute(pool).await?;
                let refs:i64=sqlx::query_scalar("SELECT COUNT(*) FROM observation_event_contents").fetch_one(pool).await?;
                assert_eq!(refs,0);
                Ok(())
            }
        };
    }
    observation_fact_fixture!(sqlite_upgrade_facts, sqlx::SqlitePool, migrate_sqlite);
    observation_fact_fixture!(postgres_upgrade_facts, sqlx::PgPool, migrate_postgres);

    #[tokio::test]
    async fn sqlite_observation_fact_upgrade_resumes_after_conflict() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = sqlite_file_pool_through(directory.path(), 90).await;
        sqlite_upgrade_facts(&pool).await
    }

    #[tokio::test]
    async fn postgres_observation_fact_upgrade_resumes_after_conflict() -> anyhow::Result<()> {
        let Some(url) = std::env::var("STRAVIA_TEST_POSTGRES_URL")
            .ok()
            .or_else(|| std::env::var("DB_URL").ok())
        else {
            return Ok(());
        };
        let isolated = crate::test_support::IsolatedPostgresSchema::connect_through(
            &url,
            "upgrade_facts",
            90,
            2,
        )
        .await?;
        let result = tokio::spawn({
            let pool = isolated.pool.clone();
            async move { postgres_upgrade_facts(&pool).await }
        })
        .await;
        isolated.close().await?;
        result?
    }

    // 相同来源在独立提交、同一批和保存点回滚后必须给出完全相同的贡献。
    // 两个请求共用 Provider、Key 和模型；第二次尝试覆盖同一桶，迟到用量含真零。
    const USAGE_RUNS: &str = "
        INSERT INTO interaction_observations(id,principal,api_key_id,api_key_name,root_id,root_run_id,first_route_id,status,started_at,last_active_at)
          VALUES('i1','p','k','Key','i1','r1','m','running',899990,899990),('i2','p','k','Key','i2','r2','m','running',899991,899991);
        INSERT INTO inference_run_observations(id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at)
          VALUES('r1','i1','responses','m','running',FALSE,899990,899990),('r2','i2','responses','m','running',FALSE,899991,899991);
        UPDATE interaction_observations SET project_id='p', project_name='Project' WHERE id='i2';";
    const USAGE_STARTS: &str = "
        INSERT INTO model_turn_observations(id,run_id,interaction_id,route_id,model_display_name,api_key_id,api_key_name,status,started_at,last_event_sequence)
          VALUES('t1','r1','i1','m','model','k','Key','running',899992,1),('t2','r2','i2','m','renamed','k','New Key','running',899993,2);
        INSERT INTO target_attempt_observations(id,model_turn_id,run_id,interaction_id,target_id,provider_id,provider_name,upstream_model,protocol,status,started_at,last_event_sequence)
          VALUES('a1','t1','r1','i1','target','provider','Provider','model','responses','running',899994,3),
                ('a2','t2','r2','i2','target','provider','New Provider','model','responses','running',899996,4);
        SAVEPOINT abandoned;
        UPDATE target_attempt_observations SET status='completed',output_tokens=999,finished_at=900001 WHERE id='a2';
        ROLLBACK TO SAVEPOINT abandoned;
        RELEASE SAVEPOINT abandoned;";
    const USAGE_RETRY: &str = "
        UPDATE target_attempt_observations SET status='failed',error_source='upstream',duration_ms=2,finished_at=899996 WHERE id='a1';
        INSERT INTO target_attempt_observations(id,model_turn_id,run_id,interaction_id,target_id,provider_id,provider_name,upstream_model,protocol,status,started_at,last_event_sequence)
          VALUES('a3','t1','r1','i1','target','provider','Provider','model','responses','running',900001,5);
        UPDATE target_attempt_observations SET status='completed',finished_at=900012,duration_ms=16,usage_recorded=TRUE,
          input_tokens=10,output_tokens=8,cache_read_tokens=0,billing_state='charged',billing_usd_nanos=100 WHERE id='a2';
        UPDATE target_attempt_observations SET status='completed',finished_at=900015,duration_ms=14,usage_recorded=TRUE,
          input_tokens=5,cache_read_tokens=1,output_tokens=0 WHERE id='a3';
        UPDATE model_turn_observations SET finished_at=900016,status='completed';
        UPDATE inference_run_observations SET finished_at=900017,status='completed';
        UPDATE target_attempt_observations SET output_tokens=0,cache_write_tokens=3 WHERE id='a2';";

    macro_rules! cli_accounting_upgrade {
        ($name:ident, $pool:ty, $migrate:ident) => {
            async fn $name(pool: &$pool) -> anyhow::Result<()> {
                sqlx::query("INSERT INTO api_keys(id,token,name,owner_user_id) VALUES('k','test','Key','owner')").execute(pool).await?;
                let mut tx = pool.begin().await?;
                for sql in [USAGE_RUNS, USAGE_STARTS, USAGE_RETRY] {
                    sqlx::raw_sql(sql).execute(&mut *tx).await?;
                }
                tx.commit().await?;
                let balances = || sqlx::query_as::<_, (i64,i64)>("SELECT spent_usd_unconverted_nanos,
                    (SELECT CAST(SUM(billing_usd_unconverted_nanos) AS BIGINT) FROM stats_usage_buckets WHERE scope='global')
                    FROM user_spend WHERE user_id='owner'");
                assert_eq!(balances().fetch_one(pool).await?, (100,100));
                sqlx::query("UPDATE user_spend SET spent_usd_unconverted_nanos=0 WHERE user_id='owner'").execute(pool).await?;
                for _ in 0..2 {
                    $migrate(pool, None).await?;
                    sqlx::query("UPDATE target_attempt_observations SET billing_state='charged' WHERE id='a2'").execute(pool).await?;
                    assert_eq!(balances().fetch_one(pool).await?, (0,100));
                }
                Ok(())
            }
        };
    }
    cli_accounting_upgrade!(sqlite_cli_upgrade, sqlx::SqlitePool, migrate_sqlite);
    cli_accounting_upgrade!(postgres_cli_upgrade, sqlx::PgPool, migrate_postgres);

    #[tokio::test]
    async fn sqlite_cli_accounting_upgrade_preserves_reset() -> anyhow::Result<()> {
        sqlite_cli_upgrade(&sqlite_pool_through(105).await).await
    }

    #[tokio::test]
    async fn postgres_cli_accounting_upgrade_preserves_reset() -> anyhow::Result<()> {
        let Some(url) = std::env::var("STRAVIA_TEST_POSTGRES_URL")
            .ok()
            .or_else(|| std::env::var("DB_URL").ok())
        else {
            return Ok(());
        };
        let isolated = crate::test_support::IsolatedPostgresSchema::connect_through(
            &url,
            "cli_accounting",
            105,
            2,
        )
        .await?;
        let result = tokio::spawn({
            let pool = isolated.pool.clone();
            async move { postgres_cli_upgrade(&pool).await }
        })
        .await;
        isolated.close().await?;
        result?
    }

    macro_rules! usage_batch_fixture {
        ($name:ident, $pool:ty, $migrate:ident, $refresh:ident) => {
            async fn $name(pool: &$pool) -> anyhow::Result<()> {
                sqlx::query("INSERT INTO api_keys(id,token,name) VALUES('k','test','Key')").execute(pool).await?;
                let mut initial=pool.begin().await?;
                for sql in [USAGE_RUNS, USAGE_STARTS, USAGE_RETRY] {
                    sqlx::raw_sql(sql).execute(&mut *initial).await?;
                }
                initial.commit().await?;
                sqlx::raw_sql("CREATE TABLE expected_checkpoints AS SELECT * FROM stats_usage_checkpoints;
                    CREATE TABLE expected_buckets AS SELECT * FROM stats_usage_buckets;").execute(pool).await?;
                $migrate(pool,None).await?;
                for phase in ["upgrade", "immediate", "batched"] {
                    if phase != "upgrade" {
                        let mut tx = pool.begin().await?;
                        sqlx::raw_sql("DELETE FROM interaction_observations; DELETE FROM stats_usage_buckets;
                            DELETE FROM api_key_spend;").execute(&mut *tx).await?;
                        if phase == "batched" {
                            sqlx::query("INSERT INTO stats_usage_batch(id) VALUES(1)").execute(&mut *tx).await?;
                        }
                        for sql in [USAGE_RUNS, USAGE_STARTS, USAGE_RETRY] {
                            sqlx::raw_sql(sql).execute(&mut *tx).await?;
                        }
                        let charged: i64 = sqlx::query_scalar("SELECT spent_usd_unconverted_nanos FROM api_key_spend WHERE api_key_id='k'")
                            .fetch_one(&mut *tx).await?;
                        assert_eq!(charged, 100, "spend must be visible before projecting stats");
                        if phase == "batched" {
                            sqlx::query("DELETE FROM stats_usage_batch WHERE id=1").execute(&mut *tx).await?;
                        }
                        tx.commit().await?;
                    }
                    for query in [
                        "SELECT COUNT(*) FROM (SELECT * FROM stats_usage_checkpoints EXCEPT SELECT * FROM expected_checkpoints) diff",
                        "SELECT COUNT(*) FROM (SELECT * FROM expected_checkpoints EXCEPT SELECT * FROM stats_usage_checkpoints) diff",
                        "SELECT COUNT(*) FROM (SELECT * FROM stats_usage_buckets EXCEPT SELECT * FROM expected_buckets) diff",
                        "SELECT COUNT(*) FROM (SELECT * FROM expected_buckets EXCEPT SELECT * FROM stats_usage_buckets) diff",
                        "SELECT COUNT(*) FROM stats_usage_batch_sources",
                    ] {
                        let diff:i64=sqlx::query_scalar(query).fetch_one(pool).await?;
                        assert_eq!(diff,0,"{phase}: {query}");
                    }
                }
                // 误提前提交时，延迟外键必须阻止半批状态逃出写事务。
                let mut tx=pool.begin().await?;
                sqlx::query("INSERT INTO stats_usage_batch(id) VALUES(1)").execute(&mut *tx).await?;
                sqlx::query("UPDATE target_attempt_observations SET output_tokens=42 WHERE id='a2'").execute(&mut *tx).await?;
                let failed=tx.commit().await.expect_err("unsettled usage batch must not commit");
                assert!(failed.as_database_error().is_some_and(|error| error.is_foreign_key_violation()),"{failed}");
                let output:i64 = sqlx::query_scalar("SELECT output_tokens FROM target_attempt_observations WHERE id='a2'").fetch_one(pool).await?;
                assert_eq!(output,0);

                // 准入已提交且尚无后端；中断通知可能先于首试到达，不能重复增加后端请求。
                let mut tx = pool.begin().await?;
                sqlx::raw_sql("DELETE FROM interaction_observations; DELETE FROM stats_usage_buckets;").execute(&mut *tx).await?;
                sqlx::raw_sql(USAGE_RUNS).execute(&mut *tx).await?;
                sqlx::raw_sql("INSERT INTO stats_usage_batch(id) VALUES(1);
                    UPDATE inference_run_observations SET terminal_reason='user_interrupted' WHERE id='r1';").execute(&mut *tx).await?;
                sqlx::raw_sql(USAGE_STARTS).execute(&mut *tx).await?;
                sqlx::query("DELETE FROM stats_usage_batch WHERE id=1").execute(&mut *tx).await?;
                let requests: i64 = sqlx::query_scalar("SELECT request_count FROM stats_usage_buckets WHERE scope='provider' AND identity='provider'")
                    .fetch_one(&mut *tx).await?;
                assert_eq!(requests, 2);

                // 第一个来源的迟到修订改回旧值，净差额为零，但最后一次写入仍决定名称。
                sqlx::raw_sql("UPDATE target_attempt_observations SET status='completed',output_tokens=7,finished_at=900008 WHERE id='a1';
                    UPDATE target_attempt_observations SET status='completed',output_tokens=8,finished_at=900009 WHERE id='a2';
                    INSERT INTO stats_usage_batch(id) VALUES(1);
                    UPDATE target_attempt_observations SET output_tokens=9 WHERE id='a1';
                    UPDATE target_attempt_observations SET output_tokens=7 WHERE id='a1';
                    DELETE FROM stats_usage_batch WHERE id=1;").execute(&mut *tx).await?;
                let last: (String, i64) = sqlx::query_as("SELECT label,output_tokens_sum FROM stats_usage_buckets WHERE scope='provider' AND identity='provider'")
                    .fetch_one(&mut *tx).await?;
                assert_eq!(last, ("Provider".into(), 15));

                // Run 先结束，之后才报告缺口；后续缺口刷新前不能追溯改写收尾时可见的证据。
                sqlx::raw_sql("INSERT INTO stats_usage_batch(id) VALUES(1);
                    UPDATE inference_run_observations SET status='completed',finished_at=900015 WHERE id='r2';
                    UPDATE interaction_observations SET observation_gap=TRUE WHERE id='i2';
                    DELETE FROM stats_usage_batch WHERE id=1;").execute(&mut *tx).await?;
                let known: i64 = sqlx::query_scalar("SELECT recovery_known_request_count FROM stats_usage_checkpoints WHERE source_id='r2' AND scope='project'")
                    .fetch_one(&mut *tx).await?;
                assert_eq!(known, 1);
                // 显式刷新后，项目、全局与密钥桶必须同时撤回这次「一次通过」判定。
                crate::storage::sql::recovery::$refresh(&mut tx, "i2").await?;
                let coverage: Vec<(String, i64, i64)> = sqlx::query_as(
                    "SELECT scope,terminal_request_count,recovery_known_request_count FROM stats_usage_buckets
                     WHERE scope IN ('global','api_key','project') AND terminal_request_count > 0 ORDER BY scope"
                ).fetch_all(&mut *tx).await?;
                assert_eq!(coverage, [("api_key".into(), 1, 0), ("global".into(), 1, 0), ("project".into(), 1, 0)]);
                tx.rollback().await?;
                Ok(())
            }
        };
    }
    usage_batch_fixture!(
        sqlite_batch_projection,
        sqlx::SqlitePool,
        migrate_sqlite,
        refresh_sqlite
    );
    usage_batch_fixture!(
        postgres_batch_projection,
        sqlx::PgPool,
        migrate_postgres,
        refresh_postgres
    );

    #[tokio::test]
    async fn sqlite_usage_batch_matches_pre_upgrade_and_rejects_partial_commit()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = sqlite_file_pool_through(directory.path(), 92).await;
        sqlite_batch_projection(&pool).await
    }

    #[tokio::test]
    async fn postgres_usage_batch_matches_pre_upgrade_and_rejects_partial_commit()
    -> anyhow::Result<()> {
        let Some(url) = std::env::var("STRAVIA_TEST_POSTGRES_URL")
            .ok()
            .or_else(|| std::env::var("DB_URL").ok())
        else {
            return Ok(());
        };
        let isolated = crate::test_support::IsolatedPostgresSchema::connect_through(
            &url,
            "batch_usage",
            92,
            2,
        )
        .await?;
        let result = tokio::spawn({
            let pool = isolated.pool.clone();
            async move { postgres_batch_projection(&pool).await }
        })
        .await;
        isolated.close().await?;
        result?
    }

    macro_rules! usage_pair_fixture {
        ($test:ident, $pool:ty, $migrate:ident) => {
            async fn $test(pool: &$pool) -> anyhow::Result<()> {
                // Cross the row boundary; the unpaired key must not be assigned to either project.
                sqlx::query("WITH RECURSIVE ids(n) AS (
                    SELECT 1 UNION ALL SELECT n + 1 FROM ids WHERE n < 514
                ) INSERT INTO stats_usage_checkpoints
                    (source_kind,source_id,scope,identity,bucket_start,label,request_count,last_used_at,billing_custom_nanos)
                SELECT CASE WHEN n <= 512 THEN 'attempt' ELSE 'turn' END,
                       CAST(n AS TEXT), scope,
                       CASE WHEN scope='api_key' THEN 'shared' WHEN n<=512 THEN 'first' ELSE 'second' END,
                       0, 'label', 1, 1, 25
                FROM ids CROSS JOIN (SELECT 'api_key' AS scope UNION ALL SELECT 'project') AS scopes
                WHERE scope='api_key' OR n<514").execute(pool).await?;
                $migrate(pool,None).await?;
                let rows: Vec<(String,i64,i64)> = sqlx::query_as("SELECT scope,request_count,billing_custom_nanos
                    FROM stats_usage_buckets WHERE identity='shared' ORDER BY scope").fetch_all(pool).await?;
                assert_eq!(rows, [
                    ("api_key".into(),514,12850),
                    ("project_api_key:first".into(),512,12800),
                    ("project_api_key:second".into(),1,25),
                ]);
                Ok(())
            }
        };
    }
    usage_pair_fixture!(sqlite_usage_pairs, sqlx::SqlitePool, migrate_sqlite);
    usage_pair_fixture!(postgres_usage_pairs, sqlx::PgPool, migrate_postgres);

    #[tokio::test]
    async fn sqlite_project_usage_pairs_only_retained_facts() -> anyhow::Result<()> {
        sqlite_usage_pairs(&sqlite_pool_through(87).await).await
    }

    #[tokio::test]
    async fn postgres_project_usage_pairs_only_retained_facts_when_configured() -> anyhow::Result<()>
    {
        let Some(url) = std::env::var("STRAVIA_TEST_POSTGRES_URL")
            .ok()
            .or_else(|| std::env::var("DB_URL").ok())
            .or_else(|| std::env::var("DATABASE_URL").ok())
        else {
            return Ok(());
        };
        let isolated = crate::test_support::IsolatedPostgresSchema::connect_through(
            &url,
            "project_usage",
            87,
            2,
        )
        .await?;
        let result = tokio::spawn({
            let pool = isolated.pool.clone();
            async move { postgres_usage_pairs(&pool).await }
        })
        .await;
        isolated.close().await?;
        result?
    }

    #[tokio::test]
    async fn sqlite_project_usage_resumes_after_failed_batch() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = sqlite_file_pool_through(directory.path(), 87).await;
        sqlx::raw_sql("INSERT INTO stats_usage_checkpoints(source_kind, source_id, scope, identity, bucket_start, label, request_count, last_used_at)
            SELECT 'turn', id, scope, identity, 0, CASE WHEN id='a' THEN hex(zeroblob(600000)) ELSE 'key' END, 1, 1
            FROM (SELECT 'a' id UNION ALL SELECT 'b' UNION ALL SELECT 'c') ids
            CROSS JOIN (SELECT 'api_key' scope,'key' identity UNION ALL SELECT 'project','original') scopes;
            CREATE TRIGGER reject_tail BEFORE INSERT ON stats_usage_checkpoints WHEN NEW.source_id='c' AND NEW.scope='project_api_key:original'
            BEGIN SELECT RAISE(ABORT, 'interrupted'); END;").execute(&pool).await?;
        let run = || async {
            let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let observed = events.clone();
            let result = crate::startup_progress::observe_startup(
                move |event| {
                    if event.phase == "project_key_usage" && event.total == Some(3) {
                        observed.lock().unwrap().push(event.completed);
                    }
                },
                migrate_sqlite(&pool, None),
            )
            .await;
            (result, events)
        };
        let (failed, events) = run().await;
        assert!(failed.is_err());
        assert_eq!(*events.lock().unwrap(), [0, 1]);
        let count =
            "SELECT request_count FROM stats_usage_buckets WHERE scope='project_api_key:original'";
        assert_eq!(
            sqlx::query_scalar::<_, i64>(count).fetch_one(&pool).await?,
            1
        );
        sqlx::query("DROP TRIGGER reject_tail")
            .execute(&pool)
            .await?;
        let (result, events) = run().await;
        result?;
        assert_eq!(*events.lock().unwrap(), [1, 3]);
        assert_eq!(
            sqlx::query_scalar::<_, i64>(count).fetch_one(&pool).await?,
            3
        );
        let (result, events) = run().await;
        result?;
        assert!(events.lock().unwrap().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_crlf_history_upgrades_without_rewriting_applied_migrations() {
        for (historical, current_sql) in [
            (
                RETAINED_VALUE_SQL.replace('\n', "\r\n"),
                RETAINED_VALUE_SQL.to_owned(),
            ),
            (
                RETAINED_VALUE_SQL.to_owned(),
                RETAINED_VALUE_SQL.replace('\n', "\r\n"),
            ),
        ] {
            let pool = sqlite_pool().await;
            retained_value_migrator(historical, false)
                .run(pool.migration_pool())
                .await
                .unwrap();
            let installed: (Vec<u8>, String, i64, bool) = sqlx::query_as("SELECT checksum, CAST(installed_on AS TEXT), execution_time, success FROM _sqlx_migrations WHERE version=1")
            .fetch_one(&pool)
            .await
            .unwrap();
            let current = retained_value_migrator(current_sql, true);

            super::run_sqlite_migrator(&pool, &current, None)
                .await
                .expect("the same SQL must accept its other line-ending checksum");
            super::run_sqlite_migrator(&pool, &current, None)
                .await
                .expect("restarting must preserve the historical checksum");
            let retained: (String, i64) =
                sqlx::query_as("SELECT value, upgrade_version FROM retained_value WHERE id=1")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(retained, ("kept".into(), 2));
            let after: (Vec<u8>, String, i64, bool) = sqlx::query_as(
                "SELECT checksum, CAST(installed_on AS TEXT), execution_time, success FROM _sqlx_migrations WHERE version=1",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(after, installed);
        }
    }

    #[tokio::test]
    async fn sqlite_rejects_changes_beyond_lf_crlf_without_modifying_data() {
        for historical in [
            RETAINED_VALUE_SQL.replace("'kept'", "'edited'"),
            RETAINED_VALUE_SQL.trim_end().to_owned(),
            format!("{RETAINED_VALUE_SQL}\n"),
            RETAINED_VALUE_SQL.replacen('\n', "\r", 1),
            RETAINED_VALUE_SQL.replacen('\n', "\r\n", 1),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let pool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(
                    sqlx::sqlite::SqliteConnectOptions::new()
                        .filename(directory.path().join("history.db"))
                        .create_if_missing(true),
                )
                .await
                .unwrap();
            retained_value_migrator(historical, false)
                .run(pool.migration_pool())
                .await
                .unwrap();
            let before: Vec<(i64, String)> = sqlx::query_as("SELECT id, value FROM retained_value")
                .fetch_all(&pool)
                .await
                .unwrap();
            let installed: Vec<(i64, Vec<u8>)> =
                sqlx::query_as("SELECT version, checksum FROM _sqlx_migrations ORDER BY version")
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            let current = retained_value_migrator(RETAINED_VALUE_SQL.to_owned(), true);

            assert!(
                super::run_sqlite_migrator(&pool, &current, None)
                    .await
                    .is_err()
            );
            let after: Vec<(i64, String)> = sqlx::query_as("SELECT id, value FROM retained_value")
                .fetch_all(&pool)
                .await
                .unwrap();
            assert_eq!(after, before);
            let columns: Vec<String> = sqlx::query_scalar(
                "SELECT name FROM pragma_table_info('retained_value') ORDER BY cid",
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(columns, ["id", "value"]);
            let history: Vec<(i64, Vec<u8>)> =
                sqlx::query_as("SELECT version, checksum FROM _sqlx_migrations ORDER BY version")
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            assert_eq!(history, installed);
        }
    }

    #[tokio::test]
    async fn sqlite_offline_copy_and_startup_preserve_crlf_allowance_migration_history() {
        let pool = sqlite_pool().await;
        let mut historical = super::unlocked_runner(&SQLITE_MIGRATOR);
        let migration = historical
            .migrations
            .to_mut()
            .iter_mut()
            .find(|migration| migration.version == 10)
            .unwrap();
        *migration = Migration::new(
            migration.version,
            migration.description.clone(),
            migration.migration_type,
            sqlx::AssertSqlSafe(migration.sql.as_str().replace('\n', "\r\n")).into_sql_str(),
            migration.no_tx,
        );
        super::run_sqlite_migrator(&pool, &historical, None)
            .await
            .unwrap();
        let installed: Vec<(i64, Vec<u8>)> =
            sqlx::query_as("SELECT version, checksum FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&pool)
                .await
                .unwrap();

        super::check_sqlite_source_history(&mut pool.acquire().await.unwrap())
            .await
            .expect("offline copies must accept historical CRLF SQL without repairing metadata");
        migrate_sqlite(&pool, None).await.unwrap();
        let after: Vec<(i64, Vec<u8>)> =
            sqlx::query_as("SELECT version, checksum FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(after, installed);
    }

    #[tokio::test]
    async fn postgres_crlf_history_upgrades_but_sql_changes_are_rejected_when_configured() {
        let Some(url) = std::env::var("DB_URL")
            .ok()
            .or_else(|| std::env::var("DATABASE_URL").ok())
        else {
            return;
        };
        let admin = sqlx::PgPool::connect(&url).await.unwrap();
        let schema = format!("stravia_newline_test_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await
            .unwrap();
        let options: sqlx::postgres::PgConnectOptions = url.parse().unwrap();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect_with(options.options([("search_path", schema.as_str())]))
            .await
            .unwrap();
        retained_value_migrator(RETAINED_VALUE_SQL.replace('\n', "\r\n"), false)
            .run(pool.migration_pool())
            .await
            .unwrap();
        let installed: (Vec<u8>, String, i64, bool) = sqlx::query_as("SELECT checksum, CAST(installed_on AS TEXT), execution_time, success FROM _sqlx_migrations WHERE version=1")
        .fetch_one(&pool)
        .await
        .unwrap();
        let current = retained_value_migrator(RETAINED_VALUE_SQL.to_owned(), true);

        super::run_postgres_migrator(&pool, &current, None)
            .await
            .unwrap();
        super::run_postgres_migrator(&pool, &current, None)
            .await
            .unwrap();
        let changed =
            retained_value_migrator(RETAINED_VALUE_SQL.replace("'kept'", "'edited'"), true);
        assert!(
            super::run_postgres_migrator(&pool, &changed, None)
                .await
                .is_err()
        );
        let retained: (String, i32) =
            sqlx::query_as("SELECT value, upgrade_version FROM retained_value WHERE id=1")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(retained, ("kept".into(), 2));
        let after: (Vec<u8>, String, i64, bool) = sqlx::query_as(
            "SELECT checksum, CAST(installed_on AS TEXT), execution_time, success FROM _sqlx_migrations WHERE version=1",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(after, installed);
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await
            .unwrap();
        admin.close().await;
    }

    #[tokio::test]
    async fn sqlite_error_backfill_only_reads_payloads_until_its_completion_boundary() {
        for version in [26, 27] {
            let directory = tempfile::tempdir().unwrap();
            let pool = sqlite_file_pool_through(directory.path(), version).await;
            sqlx::raw_sql(
                "INSERT INTO interaction_observations \
                 (id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at,expires_at) \
                 VALUES ('i','owner','i','r','route','failed',1,2,9999999999999);
                 INSERT INTO inference_run_observations \
                 (id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at,finished_at,expires_at) \
                 VALUES ('r','i','responses','route','failed',FALSE,1,2,2,9999999999999);
                 INSERT INTO model_turn_observations \
                 (id,run_id,interaction_id,route_id,status,started_at,finished_at,last_event_sequence) \
                 VALUES ('t','r','i','route','failed',1,2,1);
                 INSERT INTO target_attempt_observations \
                 (id,model_turn_id,run_id,interaction_id,target_id,provider_id,provider_name,upstream_model,protocol,status,started_at,finished_at,last_event_sequence) \
                 VALUES ('a','t','r','i','target','provider','Provider','upstream','responses','failed',1,2,1);
                 INSERT INTO observation_events \
                 (sequence,occurred_at,interaction_id,run_id,kind,payload,expires_at) \
                 VALUES (1,2,'i','r','target_attempt_finished',X'FF',9999999999999);",
            )
            .execute(&pool)
            .await
            .unwrap();

            let result = migrate_sqlite(&pool, None).await;
            // 0027 提交前仍欠错误详情回填；之后无关升级不得重新解码历史诊断。
            let expected_version = if version == 26 {
                assert!(
                    result.is_err(),
                    "unfinished backfill must validate its payload"
                );
                26
            } else {
                result.expect("completed backfill must not run again on a later upgrade");
                SQLITE_MIGRATOR.iter().last().unwrap().version
            };
            let actual_version: i64 =
                sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(actual_version, expected_version);
            if version == 26 {
                let retained: Vec<u8> =
                    sqlx::query_scalar("SELECT payload FROM observation_events WHERE sequence=1")
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                assert_eq!(retained, [0xff]);
            } else {
                // 无法解码的历史诊断不阻断升级：事件行保留，载荷按空对象迁移。
                let kept: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM observation_events WHERE sequence=1")
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                assert_eq!(kept, 1);
            }
            let source: Option<String> = sqlx::query_scalar(
                "SELECT error_source FROM target_attempt_observations WHERE id='a'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(source, None);
            pool.close().await;
        }
    }

    #[tokio::test]
    async fn sqlite_usage_backfill_recovers_interrupted_supported_upgrade() {
        let pool = sqlite_pool_through(17).await;
        sqlx::raw_sql("INSERT INTO interaction_observations(id,principal,api_key_id,api_key_name,root_id,root_run_id,first_route_id,status,started_at,last_active_at,expires_at) VALUES ('historical','owner','deleted-key','Old Key','historical','historical','deleted-model','completed',900000,900100,1);\nINSERT INTO inference_run_observations(id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at,finished_at,expires_at) VALUES ('historical','historical','responses','deleted-model','completed',FALSE,900000,900100,900100,1);\nINSERT INTO model_turn_observations(id,run_id,interaction_id,route_id,model_display_name,api_key_id,api_key_name,status,started_at,finished_at,last_event_sequence) VALUES ('turn','historical','historical','deleted-model','Old Model','deleted-key','Old Key','completed',1800000,1800200,1);\nINSERT INTO target_attempt_observations(id,model_turn_id,run_id,interaction_id,target_id,provider_id,provider_name,upstream_model,protocol,status,started_at,duration_ms,input_tokens,output_tokens,cache_read_tokens,last_event_sequence) VALUES ('known','turn','historical','historical','target','deleted-provider','Old Provider','upstream','responses','completed',1800000,100,10,0,2,1), ('unknown','turn','historical','historical','target','deleted-provider','Old Provider','upstream','responses','completed',1800000,NULL,NULL,NULL,NULL,2);\nINSERT INTO rejected_request_observations(id,occurred_at,method,path,ingress_protocol,stage,code,status_code,debug_enabled,last_event_sequence,expires_at) VALUES ('rejected',900000,'POST','/v1/responses','responses','admission','invalid_request',400,FALSE,3,1);")
            .execute(&pool).await.unwrap();
        let mut interrupted = pool.begin().await.unwrap();
        sqlx::raw_sql(include_str!("../migrations/sqlite/0018_stats_usage.sql"))
            .execute(&mut *interrupted)
            .await
            .unwrap();
        interrupted.rollback().await.unwrap();
        migrate_sqlite(&pool, None).await.unwrap();
        migrate_sqlite(&pool, None).await.unwrap();
        let totals: (i64,i64,i64,i64,i64) = sqlx::query_as("SELECT CAST(SUM(request_count) AS BIGINT),CAST(SUM(input_tokens_sum) AS BIGINT),CAST(SUM(output_tokens_sum) AS BIGINT),CAST(SUM(output_tokens_known) AS BIGINT),CAST(SUM(successful_attempt_count) AS BIGINT) FROM stats_usage_buckets WHERE scope='global'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(totals, (2, 8, 0, 1, 2));
        let historical: Vec<(String,String)> = sqlx::query_as("SELECT entity_id,label FROM stats_usage_buckets WHERE scope='model' ORDER BY identity,bucket_start")
            .fetch_all(&pool).await.unwrap();
        assert_eq!(
            historical,
            vec![("deleted-model".into(), "Old Model".into())]
        );
        sqlx::query("DELETE FROM interaction_observations WHERE id='historical'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM rejected_request_observations WHERE id='rejected'")
            .execute(&pool)
            .await
            .unwrap();
        let after: (i64,i64,i64,i64,i64) = sqlx::query_as("SELECT CAST(SUM(request_count) AS BIGINT),CAST(SUM(input_tokens_sum) AS BIGINT),CAST(SUM(output_tokens_sum) AS BIGINT),CAST(SUM(output_tokens_known) AS BIGINT),CAST(SUM(successful_attempt_count) AS BIGINT) FROM stats_usage_buckets WHERE scope='global'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(after, totals);
        let checkpoints: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM stats_usage_checkpoints")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(checkpoints, 0);
        pool.close().await;
    }

    #[tokio::test]
    async fn postgres_usage_backfill_recovers_interrupted_supported_upgrade_when_configured() {
        let Some(url) = std::env::var("DB_URL")
            .ok()
            .or_else(|| std::env::var("DATABASE_URL").ok())
        else {
            return;
        };
        let isolated = crate::test_support::IsolatedPostgresSchema::connect_through(
            &url,
            "stravia_usage_upgrade",
            17,
            2,
        )
        .await
        .unwrap();
        let pool = isolated.pool.clone();
        sqlx::raw_sql("INSERT INTO interaction_observations(id,principal,api_key_id,api_key_name,root_id,root_run_id,first_route_id,status,started_at,last_active_at,expires_at) VALUES ('historical','owner','deleted-key','Old Key','historical','historical','deleted-model','completed',900000,900100,1);\nINSERT INTO inference_run_observations(id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at,finished_at,expires_at) VALUES ('historical','historical','responses','deleted-model','completed',FALSE,900000,900100,900100,1);\nINSERT INTO model_turn_observations(id,run_id,interaction_id,route_id,model_display_name,api_key_id,api_key_name,status,started_at,finished_at,last_event_sequence) VALUES ('turn','historical','historical','deleted-model','Old Model','deleted-key','Old Key','completed',1800000,1800200,1);\nINSERT INTO target_attempt_observations(id,model_turn_id,run_id,interaction_id,target_id,provider_id,provider_name,upstream_model,protocol,status,started_at,duration_ms,input_tokens,output_tokens,cache_read_tokens,last_event_sequence) VALUES ('known','turn','historical','historical','target','deleted-provider','Old Provider','upstream','responses','completed',1800000,100,10,0,2,1), ('unknown','turn','historical','historical','target','deleted-provider','Old Provider','upstream','responses','completed',1800000,NULL,NULL,NULL,NULL,2);\nINSERT INTO rejected_request_observations(id,occurred_at,method,path,ingress_protocol,stage,code,status_code,debug_enabled,last_event_sequence,expires_at) VALUES ('rejected',900000,'POST','/v1/responses','responses','admission','invalid_request',400,FALSE,3,1);")
            .execute(&pool).await.unwrap();
        let mut interrupted = pool.begin().await.unwrap();
        sqlx::raw_sql(include_str!("../migrations/postgres/0018_stats_usage.sql"))
            .execute(&mut *interrupted)
            .await
            .unwrap();
        interrupted.rollback().await.unwrap();
        migrate_postgres(&pool, None).await.unwrap();
        migrate_postgres(&pool, None).await.unwrap();
        let totals: (i64,i64,i64,i64,i64) = sqlx::query_as("SELECT CAST(SUM(request_count) AS BIGINT),CAST(SUM(input_tokens_sum) AS BIGINT),CAST(SUM(output_tokens_sum) AS BIGINT),CAST(SUM(output_tokens_known) AS BIGINT),CAST(SUM(successful_attempt_count) AS BIGINT) FROM stats_usage_buckets WHERE scope='global'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(totals, (2, 8, 0, 1, 2));
        let historical: Vec<(String,String)> = sqlx::query_as("SELECT entity_id,label FROM stats_usage_buckets WHERE scope='model' ORDER BY identity,bucket_start")
            .fetch_all(&pool).await.unwrap();
        assert_eq!(
            historical,
            vec![("deleted-model".into(), "Old Model".into())]
        );
        sqlx::query("DELETE FROM interaction_observations WHERE id='historical'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM rejected_request_observations WHERE id='rejected'")
            .execute(&pool)
            .await
            .unwrap();
        let after: (i64,i64,i64,i64,i64) = sqlx::query_as("SELECT CAST(SUM(request_count) AS BIGINT),CAST(SUM(input_tokens_sum) AS BIGINT),CAST(SUM(output_tokens_sum) AS BIGINT),CAST(SUM(output_tokens_known) AS BIGINT),CAST(SUM(successful_attempt_count) AS BIGINT) FROM stats_usage_buckets WHERE scope='global'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(after, totals);
        let checkpoints: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM stats_usage_checkpoints")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(checkpoints, 0);
        isolated.close().await.unwrap();
    }

    #[tokio::test]
    async fn sqlite_context_index_v34_upgrades_without_rewriting_history() {
        let pool = sqlite_pool().await;
        let mut migrations: Vec<_> = SQLITE_MIGRATOR
            .iter()
            .filter(|migration| migration.version <= 33)
            .cloned()
            .collect();
        let mut context_index = SQLITE_MIGRATOR
            .iter()
            .find(|migration| migration.description == "observation context events index")
            .unwrap()
            .clone();
        // 已有实例在版本 34 安装了上下文索引，不能随当前目录重新编号其历史。
        context_index.version = 34;
        migrations.push(context_index);
        super::run_sqlite_migrator(&pool, &Migrator::with_migrations(migrations), None)
            .await
            .unwrap();
        let history: Vec<(i64, Vec<u8>)> =
            sqlx::query_as("SELECT version, checksum FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&pool)
                .await
                .unwrap();
        // 0055 保留仍存在的自定义规则；否则该发现会作为退役归因整体删除。
        sqlx::query("INSERT INTO credential_custom_rules(id,name,description,enabled,spec,created_at,updated_at) VALUES('custom.kept','Fixture','',0,?,1,1)")
            .bind(serde_json::json!({"mode":"simple","text":"IsolatedFixture9!"}).to_string())
            .execute(&pool)
            .await
            .unwrap();
        let payload = serde_json::json!({
            "kind": "credential_mappings_created",
            "discoveries": [{
                "rule_ids": ["kingfisher.retired", "custom.kept"],
                "source_types": ["user_message"],
                "marker": "retained-marker"
            }]
        });
        let encoded =
            crate::storage_codec::encode(serde_json::to_vec(&payload).unwrap().into()).unwrap();
        sqlx::query("INSERT INTO observation_events(sequence, occurred_at, kind, payload, expires_at) VALUES (1, 1, 'credential_mappings_created', ?, 9999999999999)")
            .bind(encoded)
            .execute(&pool)
            .await
            .unwrap();

        migrate_sqlite(&pool, None).await.unwrap();
        migrate_sqlite(&pool, None).await.unwrap();

        let retained: Vec<(i64, Vec<u8>)> = sqlx::query_as(
            "SELECT version, checksum FROM _sqlx_migrations WHERE version <= 34 ORDER BY version",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(retained, history);
        let credential_migration: (String, bool) =
            sqlx::query_as("SELECT description, success FROM _sqlx_migrations WHERE version=35")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            credential_migration,
            ("credential hit records".into(), true)
        );
        let stored: Vec<u8> =
            sqlx::query_scalar("SELECT attrs FROM observation_events WHERE sequence=1")
                .fetch_one(&pool)
                .await
                .unwrap();
        let actual: serde_json::Value =
            serde_json::from_slice(&crate::storage_codec::decode(&stored).unwrap()).unwrap();
        let mut expected = payload;
        expected.as_object_mut().unwrap().remove("kind");
        expected["discoveries"][0]["rule_ids"] = serde_json::json!(["custom.kept"]);
        assert_eq!(actual, expected);
    }

    // 命中详情按 tool_id 回溯同一主体更早的工具事件；0042 误删索引后该查询沿主键扫描整张事件表。
    #[tokio::test]
    async fn sqlite_principal_tool_event_lookup_is_served_by_an_index() {
        let pool = crate::test_support::migrated_sqlite_pool_unleased()
            .await
            .unwrap();

        let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(
            "EXPLAIN QUERY PLAN SELECT e.sequence,e.attrs FROM observation_events e JOIN interaction_observations i ON i.id=e.interaction_id WHERE e.kind IN ('platform_tool_finished') AND e.tool_id=? AND i.principal=? AND e.sequence<=? ORDER BY e.sequence DESC LIMIT 1",
        )
        .bind("call-1")
        .bind("principal")
        .bind(100_i64)
        .fetch_all(&pool)
        .await
        .unwrap();

        let events_step = plan
            .iter()
            .map(|(_, _, _, detail)| detail.as_str())
            .find(|detail| detail.starts_with("SEARCH e ") || detail.starts_with("SCAN e"))
            .unwrap();
        assert!(
            events_step.contains("USING INDEX"),
            "tool_id lookup must not scan observation_events: {plan:?}"
        );
    }

    fn expected_injections(bits: i32) -> serde_json::Value {
        let items: Vec<&str> = ["web_search", "media_understanding", "media_generation"]
            .into_iter()
            .enumerate()
            .filter_map(|(index, item)| (bits & (1 << index) != 0).then_some(item))
            .collect();
        serde_json::json!(items)
    }

    #[tokio::test]
    async fn sqlite_api_key_injections_migrate_all_combinations_and_enforce_contracts() {
        // 迁移失败会丢弃连接；文件库才能继续验证数据保全与修复后重试。
        let directory = tempfile::tempdir().unwrap();
        let pool = sqlite_file_pool_through(directory.path(), 48).await;
        sqlx::raw_sql(
            "PRAGMA foreign_keys=OFF;
             INSERT INTO provider_models(provider_id,model_id,source_kind,presence,metadata_json)
             VALUES ('missing-provider','orphan','manual','present','{}');
             PRAGMA foreign_keys=ON;",
        )
        .execute(&pool)
        .await
        .unwrap();
        for bits in 0..8 {
            sqlx::query("INSERT INTO api_keys (id, token, name, inject_web_search, inject_media_understanding, inject_media_generation, transparent_injection_enabled) VALUES (?, ?, 'Key', ?, ?, ?, ?)")
                .bind(format!("key-{bits}"))
                .bind(format!("token-{bits}"))
                .bind(bits & 1 != 0)
                .bind(bits & 2 != 0)
                .bind(bits & 4 != 0)
                .bind(bits & 1 != 0)
                .execute(&pool).await.unwrap();
        }
        // 49..=71 全部保持外键开启，增量升级不扫描无关历史表的既有孤儿，但新写入仍强制校验外键。
        // 0072 重建被外键引用的父表，按策略须在迁移前后执行全库 PRAGMA foreign_key_check 审计。
        let non_rebuild_prefix = Migrator::with_migrations(
            SQLITE_MIGRATOR
                .iter()
                .filter(|migration| migration.version <= 71)
                .cloned()
                .collect(),
        );
        super::run_sqlite_migrator(&pool, &non_rebuild_prefix, None)
            .await
            .unwrap();
        let retained: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM provider_models WHERE provider_id = 'missing-provider'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(retained, 1);
        let error = sqlx::query("INSERT INTO provider_models(provider_id,model_id,source_kind,presence,metadata_json) VALUES ('missing-provider','another-orphan','manual','present','{}')")
            .execute(&pool).await.expect_err("foreign keys remain enforced after migration");
        assert!(
            error
                .as_database_error()
                .unwrap()
                .is_foreign_key_violation()
        );
        for bits in 0..8 {
            let (json, enabled): (String, bool) = sqlx::query_as("SELECT transparent_injections, transparent_injection_enabled FROM api_keys WHERE id = ?")
                .bind(format!("key-{bits}"))
                .fetch_one(&pool).await.unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&json).unwrap(),
                expected_injections(bits)
            );
            assert_eq!(enabled, bits & 1 != 0);
        }
        for column in [
            "is_enabled",
            "mcp_access_enabled",
            "transparent_injection_enabled",
        ] {
            let update = format!("UPDATE api_keys SET {column} = 2 WHERE id = 'key-0'");
            assert!(
                sqlx::query(sqlx::AssertSqlSafe(update))
                    .execute(&pool)
                    .await
                    .is_err()
            );
            let insert = format!(
                "INSERT INTO api_keys (id, token, name, {column}) VALUES ('invalid', 'invalid', 'Key', 2)"
            );
            assert!(
                sqlx::query(sqlx::AssertSqlSafe(insert))
                    .execute(&pool)
                    .await
                    .is_err()
            );
        }
        for value in ["{}", "null", "42", "\"string\"", "not json"] {
            assert!(
                sqlx::query("UPDATE api_keys SET transparent_injections = ? WHERE id = 'key-0'")
                    .bind(value)
                    .execute(&pool)
                    .await
                    .is_err()
            );
            assert!(sqlx::query("INSERT INTO api_keys (id, token, name, transparent_injections) VALUES ('invalid', 'invalid', 'Key', ?)")
                .bind(value).execute(&pool).await.is_err());
        }
        sqlx::query(
            "UPDATE api_keys SET transparent_injections = '[\"future_item\"]' WHERE id = 'key-0'",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert!(
            sqlx::query("UPDATE api_keys SET transparent_injections = NULL WHERE id = 'key-0'")
                .execute(&pool)
                .await
                .is_err()
        );
        for column in [
            "inject_web_search",
            "inject_media_understanding",
            "inject_media_generation",
        ] {
            assert!(
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "SELECT {column} FROM api_keys"
                )))
                .execute(&pool)
                .await
                .is_err()
            );
        }
    }

    #[tokio::test]
    async fn postgres_api_key_injections_migrate_all_combinations_and_enforce_contracts_when_configured()
     {
        let Some(url) = std::env::var("DB_URL")
            .ok()
            .or_else(|| std::env::var("DATABASE_URL").ok())
        else {
            return;
        };
        let isolated = crate::test_support::IsolatedPostgresSchema::connect_through(
            &url,
            "api_key_injections",
            48,
            2,
        )
        .await
        .unwrap();
        let pool = isolated.pool.clone();
        for bits in 0..8 {
            sqlx::query("INSERT INTO api_keys (id, token, name, inject_web_search, inject_media_understanding, inject_media_generation, transparent_injection_enabled) VALUES ($1, $2, 'Key', $3, $4, $5, $6)")
                .bind(format!("key-{bits}"))
                .bind(format!("token-{bits}"))
                .bind(bits & 1 != 0)
                .bind(bits & 2 != 0)
                .bind(bits & 4 != 0)
                .bind(bits & 1 != 0)
                .execute(&pool).await.unwrap();
        }
        // 0049 合并旧开关；0084 会移除此中间契约，必须在该迁移的版本边界断言。
        super::migrate_postgres_through(&pool, Some(49))
            .await
            .unwrap();
        for bits in 0..8 {
            let (json, enabled): (String, bool) = sqlx::query_as("SELECT transparent_injections::text, transparent_injection_enabled FROM api_keys WHERE id = $1")
                .bind(format!("key-{bits}"))
                .fetch_one(&pool).await.unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&json).unwrap(),
                expected_injections(bits)
            );
            assert_eq!(enabled, bits & 1 != 0);
        }
        for column in [
            "is_enabled",
            "mcp_access_enabled",
            "transparent_injection_enabled",
        ] {
            let update = format!("UPDATE api_keys SET {column} = 2 WHERE id = 'key-0'");
            assert!(
                sqlx::query(sqlx::AssertSqlSafe(update))
                    .execute(&pool)
                    .await
                    .is_err()
            );
            let insert = format!(
                "INSERT INTO api_keys (id, token, name, {column}) VALUES ('invalid', 'invalid', 'Key', 2)"
            );
            assert!(
                sqlx::query(sqlx::AssertSqlSafe(insert))
                    .execute(&pool)
                    .await
                    .is_err()
            );
        }
        for value in ["{}", "null", "42", "\"string\"", "not json"] {
            assert!(sqlx::query("UPDATE api_keys SET transparent_injections = $1::text::jsonb WHERE id = 'key-0'")
                .bind(value).execute(&pool).await.is_err());
            assert!(sqlx::query("INSERT INTO api_keys (id, token, name, transparent_injections) VALUES ('invalid', 'invalid', 'Key', $1::text::jsonb)")
                .bind(value).execute(&pool).await.is_err());
        }
        sqlx::query("UPDATE api_keys SET transparent_injections = '[\"future_item\"]'::jsonb WHERE id = 'key-0'")
            .execute(&pool).await.unwrap();
        assert!(
            sqlx::query("UPDATE api_keys SET transparent_injections = NULL WHERE id = 'key-0'")
                .execute(&pool)
                .await
                .is_err()
        );
        for column in [
            "inject_web_search",
            "inject_media_understanding",
            "inject_media_generation",
        ] {
            assert!(
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "SELECT {column} FROM api_keys"
                )))
                .execute(&pool)
                .await
                .is_err()
            );
        }
        migrate_postgres(&pool, None).await.unwrap();
        isolated.close().await.unwrap();
    }

    macro_rules! credential_expiry_upgrade_fixture {
        ($name:ident, $pool:ty, $migrate:ident, $setup:expr, $trigger:expr, $drop:expr) => {
            async fn $name(pool: &$pool, retention_days: i64) {
                const DAY: i64 = 86_400_000;
                let now = chrono::Utc::now().timestamp_millis();
                sqlx::query("INSERT INTO settings(name, value) VALUES ('log_retention_days', $1) ON CONFLICT(name) DO UPDATE SET value = excluded.value")
                    .bind(retention_days.to_string()).execute(pool).await.unwrap();
                sqlx::query("UPDATE history_retention_watermarks SET position = 12345 WHERE name = 'reversible_redaction_mappings.last_used_at'")
                    .execute(pool).await.unwrap();
                // Old use timestamps may have been renewed independently of detection.
                for (reference, age, published, pending) in [
                    ("expired", 8 * DAY, true, None),
                    ("referenced", 8 * DAY, true, None),
                    ("variable", 3 * DAY, true, None),
                    ("grace", retention_days * DAY + 30 * 60_000, true, None),
                    ("fresh", DAY / 2, true, None),
                    ("unpublished-expired", 8 * DAY, false, Some(now - DAY)),
                    ("unpublished-referenced", 8 * DAY, false, Some(now - DAY)),
                    ("unpublished-pending", DAY / 2, false, Some(now + DAY)),
                ] {
                    sqlx::query(r#"INSERT INTO reversible_redaction_mappings(reference,principal,secret,published_at,pending_until,created_at,last_used_at,rule_ids) VALUES($1,'api-key:alice','secret',$2,$3,$4,$5,'["generic-api-key"]')"#)
                        .bind(reference).bind(published.then_some(now - age)).bind(pending)
                        .bind(now - age).bind(now - 1_000).execute(pool).await.unwrap();
                }
                let scope: i64 = sqlx::query_scalar("INSERT INTO content_scopes(principal) VALUES('api-key:alice') RETURNING id")
                    .fetch_one(pool).await.unwrap();
                let node: i64 = sqlx::query_scalar("INSERT INTO turn_nodes(id,scope_id,kind,payload_version,created_at) VALUES('credential-node',$1,'response',6,1) RETURNING node_pk")
                    .bind(scope).fetch_one(pool).await.unwrap();
                for reference in ["referenced", "unpublished-referenced"] {
                    sqlx::query("INSERT INTO turn_node_redaction_mappings(node_pk,reference) VALUES($1,$2)")
                        .bind(node).bind(reference).execute(pool).await.unwrap();
                }
                for reference in ["expired", "referenced"] {
                    sqlx::query("INSERT INTO redaction_mapping_gc(reference) VALUES($1)")
                        .bind(reference).execute(pool).await.unwrap();
                }
                let mut tx = pool.begin().await.unwrap();
                for n in 0..1025 {
                    sqlx::query(r#"INSERT INTO reversible_redaction_mappings(reference,principal,secret,published_at,created_at,last_used_at,rule_ids) VALUES($1,'api-key:alice','secret',$2,$2,$3,'["generic-api-key"]')"#)
                        .bind(format!("batch-{n:04}")).bind(now - 8 * DAY).bind(now)
                        .execute(&mut *tx).await.unwrap();
                }
                tx.commit().await.unwrap();
                sqlx::query($setup).execute(pool).await.unwrap();
                sqlx::query($trigger).execute(pool).await.unwrap();
                let interrupted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
                let observed = interrupted.clone();
                assert!(crate::startup_progress::observe_startup(
                    move |event| observed.lock().unwrap().push(event), $migrate(pool, None),
                ).await.is_err());
                let first_progress: Vec<_> = interrupted.lock().unwrap().iter().copied()
                    .filter(|event| event.phase == "credential_expiry").collect();
                let total = if retention_days == 2 { 1028 } else { 1027 };
                assert_eq!(first_progress.last().map(|event| (event.completed, event.total)), Some((512, Some(total))));
                let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM reversible_redaction_mappings WHERE reference LIKE 'batch-%'")
                    .fetch_one(pool).await.unwrap();
                assert_eq!(remaining, 513);
                let finalized: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version=53 AND success)")
                    .fetch_one(pool).await.unwrap();
                assert!(!finalized);
                sqlx::query($drop).execute(pool).await.unwrap();
                let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
                let observed = events.clone();
                crate::startup_progress::observe_startup(
                    move |event| observed.lock().unwrap().push(event),
                    $migrate(pool, None),
                ).await.unwrap();
                let progress: Vec<_> = events.lock().unwrap().iter().copied().filter(|event| event.phase == "credential_expiry").collect();
                let deleted = if retention_days == 2 { 516 } else { 515 };
                assert_eq!(progress.first().map(|event| (event.completed, event.total)), Some((0, None)));
                assert!(progress.iter().any(|event| event.completed == 0 && event.total == Some(deleted)));
                assert_eq!(progress.last().map(|event| (event.completed, event.total)), Some((deleted, Some(deleted))));
                let rows: Vec<(String, i64, i64)> = sqlx::query_as("SELECT reference,created_at,last_detected_at FROM reversible_redaction_mappings ORDER BY reference")
                    .fetch_all(pool).await.unwrap();
                let names: Vec<&str> = rows.iter().map(|row| row.0.as_str()).collect();
                let mut expected = vec!["fresh", "grace", "referenced", "unpublished-pending", "unpublished-referenced"];
                if retention_days == 7 { expected.push("variable"); }
                assert_eq!(names, expected);
                assert!(rows.iter().all(|(_, created, detected)| created == detected));
                let queued: Vec<String> = sqlx::query_scalar("SELECT reference FROM redaction_mapping_gc ORDER BY reference")
                    .fetch_all(pool).await.unwrap();
                assert_eq!(queued, ["referenced"]);
                assert!(sqlx::query("DELETE FROM reversible_redaction_mappings WHERE reference = 'referenced'")
                    .execute(pool).await.is_err());
                // A normal restart must not reset detection timestamps or repeat cleanup.
                sqlx::query("UPDATE reversible_redaction_mappings SET last_detected_at = $1 WHERE reference = 'fresh'")
                    .bind(now).execute(pool).await.unwrap();
                let before: Vec<(String, i64, i64)> = sqlx::query_as("SELECT reference,created_at,last_detected_at FROM reversible_redaction_mappings ORDER BY reference").fetch_all(pool).await.unwrap();
                let history: Vec<(i64, Vec<u8>)> = sqlx::query_as("SELECT version,checksum FROM _sqlx_migrations ORDER BY version").fetch_all(pool).await.unwrap();
                assert!(history.iter().any(|(version, _)| *version == 53));
                let rerun_events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
                let observed = rerun_events.clone();
                crate::startup_progress::observe_startup(move |event| observed.lock().unwrap().push(event), $migrate(pool, None)).await.unwrap();
                let after: Vec<(String, i64, i64)> = sqlx::query_as("SELECT reference,created_at,last_detected_at FROM reversible_redaction_mappings ORDER BY reference").fetch_all(pool).await.unwrap();
                assert_eq!(after, before);
                let after_history: Vec<(i64, Vec<u8>)> = sqlx::query_as("SELECT version,checksum FROM _sqlx_migrations ORDER BY version").fetch_all(pool).await.unwrap();
                assert_eq!(after_history, history);
                assert!(!rerun_events.lock().unwrap().iter().any(|event| event.phase == "credential_expiry"));
            }
        };
    }

    credential_expiry_upgrade_fixture!(
        sqlite_credential_expiry_fixture,
        sqlx::SqlitePool,
        migrate_sqlite,
        "SELECT 1",
        "CREATE TRIGGER fail_credential_delete BEFORE DELETE ON reversible_redaction_mappings WHEN OLD.reference = 'batch-0512' BEGIN SELECT RAISE(ABORT, 'interrupted'); END",
        "DROP TRIGGER fail_credential_delete"
    );
    credential_expiry_upgrade_fixture!(
        postgres_credential_expiry_fixture,
        sqlx::PgPool,
        migrate_postgres,
        "CREATE FUNCTION fail_credential_delete() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF OLD.reference = 'batch-0512' THEN RAISE EXCEPTION 'interrupted'; END IF; RETURN OLD; END $$",
        "CREATE TRIGGER fail_credential_delete BEFORE DELETE ON reversible_redaction_mappings FOR EACH ROW EXECUTE FUNCTION fail_credential_delete()",
        "DROP TRIGGER fail_credential_delete ON reversible_redaction_mappings"
    );

    #[tokio::test]
    async fn sqlite_credential_expiry_upgrade_preserves_live_mappings() {
        for days in [2, 7] {
            // 失败的迁移会丢弃连接；用文件库验证已提交批次在重连后仍然存在。
            let directory = tempfile::tempdir().unwrap();
            let pool = sqlite_file_pool_through(directory.path(), 52).await;
            sqlite_credential_expiry_fixture(&pool, days).await;
            pool.close().await;
        }
    }

    #[tokio::test]
    async fn postgres_credential_expiry_upgrade_preserves_live_mappings_when_configured() {
        let Ok(url) = std::env::var("STRAVIA_TEST_POSTGRES_URL") else {
            return;
        };
        let run = |days: i64| {
            let url = url.clone();
            async move {
                let isolated = crate::test_support::IsolatedPostgresSchema::connect_through(
                    &url,
                    "credential_expiry",
                    52,
                    2,
                )
                .await
                .unwrap();
                postgres_credential_expiry_fixture(&isolated.pool, days).await;
                isolated.close().await.unwrap();
            }
        };
        tokio::join!(run(2), run(7));
    }

    #[tokio::test]
    async fn sqlite_baseline_applies_to_empty_database_and_is_idempotent() {
        let pool = sqlite_pool().await;
        migrate_sqlite(&pool, None).await.expect("fresh baseline");
        migrate_sqlite(&pool, None)
            .await
            .expect("baseline re-run is a no-op");

        sqlx::query("INSERT INTO api_keys (id, token, name) VALUES ('k', 'sk-test', 'Key')")
            .execute(&pool)
            .await
            .expect("insert relying on column defaults");
        let (enabled, ti_enabled, project_id): (bool, bool, String) = sqlx::query_as(
            "SELECT is_enabled, transparent_injection_enabled, project_id FROM api_keys WHERE id = 'k'",
        )
        .fetch_one(&pool)
        .await
        .expect("defaults materialized");
        assert!(enabled);
        assert!(!ti_enabled);
        assert_eq!(project_id, "default");

        let provider_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM web_providers")
            .fetch_one(&pool)
            .await
            .expect("empty fresh web_providers");
        assert_eq!(provider_count, 0);
        for key in [
            "web_access_search_provider_ids",
            "web_access_fetch_provider_ids",
        ] {
            let value: String = sqlx::query_scalar("SELECT value FROM settings WHERE name = ?")
                .bind(key)
                .fetch_one(&pool)
                .await
                .expect("initial Web Access priority");
            assert_eq!(
                serde_json::from_str::<Vec<String>>(&value).unwrap(),
                Vec::<String>::new()
            );
        }
        assert!(
            sqlx::query("INSERT INTO web_providers (id, name, kind, api_key) VALUES ('blank', 'Blank', '   ', 'secret')")
                .execute(&pool)
                .await
                .is_err()
        );
        assert!(
            sqlx::query("INSERT INTO web_providers (id, name, kind, config_json) VALUES ('bad-cfg', 'BadCfg', 'worker', '[]')")
                .execute(&pool)
                .await
                .is_err()
        );
        sqlx::query(
            "INSERT INTO web_providers (id, name, kind, config_json) VALUES ('custom-worker', 'Worker', 'worker-web', '{\"endpoint\":\"http://127.0.0.1:9000\"}')",
        )
        .execute(&pool)
        .await
        .expect("custom registered kind persists with JSON object config");
    }

    #[tokio::test]
    async fn sqlite_upgrade_0058_removes_local_seed_and_preserves_custom_providers() {
        let directory = tempfile::tempdir().unwrap();
        let pool = sqlite_file_pool_through(directory.path(), 57).await;
        sqlx::query(
            "INSERT INTO web_providers (id, name, kind, api_key, use_proxy) VALUES ('existing-exa', 'Existing Exa', 'exa', 'secret-key', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE settings SET value = '[\"web-provider-local\",\"existing-exa\"]' WHERE name = 'web_access_search_provider_ids'",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO settings (name, value) VALUES ('web_access_browser_path', '/usr/bin/chromium')",
        )
        .execute(&pool)
        .await
        .unwrap();

        super::migrate_sqlite(&pool, None).await.unwrap();

        type WebProviderRow = (String, String, Option<String>, String, Option<String>);
        let rows: Vec<WebProviderRow> = sqlx::query_as(
            "SELECT id, kind, api_key, proxy_mode, config_json FROM web_providers ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![(
                "existing-exa".into(),
                "exa".into(),
                Some("secret-key".into()),
                "system".into(),
                None
            )]
        );
        let search_ids: String = sqlx::query_scalar(
            "SELECT value FROM settings WHERE name = 'web_access_search_provider_ids'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<String>>(&search_ids).unwrap(),
            vec!["existing-exa"]
        );
        let fetch_ids: String = sqlx::query_scalar(
            "SELECT value FROM settings WHERE name = 'web_access_fetch_provider_ids'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<String>>(&fetch_ids).unwrap(),
            Vec::<String>::new()
        );
        let browser_setting: Option<String> =
            sqlx::query_scalar("SELECT value FROM settings WHERE name = 'web_access_browser_path'")
                .fetch_optional(&pool)
                .await
                .unwrap();
        assert!(browser_setting.is_none());
    }

    #[tokio::test]
    async fn sqlite_incremental_upgrade_preserves_unrelated_orphans_and_enforces_new_writes() {
        let directory = tempfile::tempdir().unwrap();
        let pool = sqlite_file_pool(directory.path()).await;
        let prefix = |version| {
            Migrator::with_migrations(
                SQLITE_MIGRATOR
                    .iter()
                    .filter(|migration| migration.version <= version)
                    .cloned()
                    .collect(),
            )
        };
        super::run_sqlite_migrator(&pool, &prefix(21), None)
            .await
            .unwrap();
        sqlx::raw_sql(
            "INSERT INTO models(id,model_id) VALUES ('route','model');
             PRAGMA foreign_keys=OFF;
             INSERT INTO provider_models(provider_id,model_id,source_kind,presence,metadata_json)
             VALUES ('missing-provider','orphan','manual','present','{}');
             PRAGMA foreign_keys=ON;",
        )
        .execute(&pool)
        .await
        .unwrap();

        super::run_sqlite_migrator(&pool, &prefix(22), None)
            .await
            .expect("an unrelated existing orphan is not part of the Route default migration");
        let output: String =
            sqlx::query_scalar("SELECT output_modality FROM models WHERE id='route'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(output, "text");
        let retained: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM provider_models WHERE provider_id='missing-provider'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(retained, 1);
        let error = sqlx::query(
            "INSERT INTO provider_models(provider_id,model_id,source_kind,presence,metadata_json)
             VALUES ('missing-provider','another-orphan','manual','present','{}')",
        )
        .execute(&pool)
        .await
        .expect_err("incremental migration must leave foreign key enforcement enabled");
        assert!(
            error
                .as_database_error()
                .unwrap()
                .is_foreign_key_violation()
        );
        pool.close().await;
    }

    #[tokio::test]
    async fn sqlite_incremental_upgrade_rolls_back_invalid_foreign_key_writes() {
        let directory = tempfile::tempdir().unwrap();
        let pool = sqlite_file_pool(directory.path()).await;
        let prefix = |version| {
            Migrator::with_migrations(
                SQLITE_MIGRATOR
                    .iter()
                    .filter(|migration| migration.version <= version)
                    .cloned()
                    .collect(),
            )
        };
        super::run_sqlite_migrator(&pool, &prefix(21), None)
            .await
            .unwrap();
        sqlx::raw_sql(
            "INSERT INTO models(id,model_id) VALUES ('route','model');
             CREATE TRIGGER invalid_migration_write AFTER UPDATE ON models BEGIN
                 INSERT INTO provider_models(provider_id,model_id,source_kind,presence,metadata_json)
                 VALUES ('missing-provider','orphan','manual','present','{}');
             END;",
        )
        .execute(&pool)
        .await
        .unwrap();

        assert!(
            super::run_sqlite_migrator(&pool, &prefix(22), None)
                .await
                .is_err()
        );
        let version: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            version, 21,
            "invalid writes must fail before migration commit"
        );
        let output: Option<String> =
            sqlx::query_scalar("SELECT output_modality FROM models WHERE id='route'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(output, None);
        let orphans: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM provider_models")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(orphans, 0);
        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(foreign_keys, 1);
        pool.close().await;
    }

    #[tokio::test]
    async fn sqlite_index_only_upgrades_skip_full_foreign_key_audit() {
        let directory = tempfile::tempdir().unwrap();
        let pool = sqlite_file_pool_through(directory.path(), 42).await;
        // 全库外键审计会拒绝这条既有孤儿行；在生产规模 HDD 库上它要扫描约半小时。
        sqlx::raw_sql(
            "PRAGMA foreign_keys=OFF;
             INSERT INTO provider_models(provider_id,model_id,source_kind,presence,metadata_json)
             VALUES ('missing-provider','orphan','manual','present','{}');
             PRAGMA foreign_keys=ON;",
        )
        .execute(&pool)
        .await
        .unwrap();

        let index_upgrade = Migrator::with_migrations(
            SQLITE_MIGRATOR
                .iter()
                .filter(|migration| migration.version <= 44)
                .cloned()
                .collect(),
        );
        super::run_sqlite_migrator(&pool, &index_upgrade, None)
            .await
            .expect("adding indexes must not audit every foreign key in the database");
        let indexes: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name IN ('observation_events_tool_idx','observation_blocks_run_idx')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(indexes, 2);
        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(foreign_keys, 1);
        pool.close().await;
    }

    #[tokio::test]
    async fn sqlite_complete_history_skips_full_foreign_key_scan_and_keeps_enforcement() {
        let pool = crate::test_support::migrated_sqlite_pool_unleased()
            .await
            .unwrap();
        // 全库扫描会拒绝这条既有外键违规；轻量启动必须保留数据且不执行该扫描。
        sqlx::query("PRAGMA foreign_keys=OFF")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO provider_models (provider_id, model_id, source_kind, presence, metadata_json) \
             VALUES ('missing-provider', 'orphan-model', 'manual', 'present', '{}')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("PRAGMA foreign_keys=ON")
            .execute(&pool)
            .await
            .unwrap();
        let history: Vec<(i64, Vec<u8>)> =
            sqlx::query_as("SELECT version, checksum FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&pool)
                .await
                .unwrap();

        migrate_sqlite(&pool, None)
            .await
            .expect("a current database must start without scanning every table");

        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(foreign_keys, 1);
        let retained: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM provider_models WHERE provider_id='missing-provider'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(retained, 1);
        let violations: Vec<(String, i64, String, i64)> =
            sqlx::query_as("PRAGMA foreign_key_check")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(violations.len(), 1);
        let after: Vec<(i64, Vec<u8>)> =
            sqlx::query_as("SELECT version, checksum FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(after, history);
        let error = sqlx::query(
            "INSERT INTO provider_models (provider_id, model_id, source_kind, presence, metadata_json) \
             VALUES ('another-missing-provider', 'orphan-model-2', 'manual', 'present', '{}')",
        )
        .execute(&pool)
        .await
        .expect_err("foreign key enforcement must remain active after the lightweight startup");
        assert!(
            error
                .as_database_error()
                .unwrap()
                .is_foreign_key_violation(),
            "{error}"
        );
    }

    #[tokio::test]
    async fn sqlite_v1_upgrade_preserves_history_and_enforces_contracts() {
        let pool = sqlite_pool().await;
        SQLITE_MIGRATOR
            .run_to(1, pool.migration_pool())
            .await
            .unwrap();
        sqlx::query("INSERT INTO providers (id, name, protocol, base_url, api_key) VALUES ('p', 'Provider', 'openai', 'https://example.invalid', '')")
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO provider_models (provider_id, model_id, source_kind, presence, metadata_json) VALUES ('p', 'upstream', 'manual', 'present', '{\"name\":\"original\"}')")
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO models (id, model_id) VALUES ('r', 'route')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO model_backends (id, model_id, provider_id, model, priority, target_retry_budget, first_token_timeout_ms, target_cooldown_ms, enabled) VALUES ('t', 'r', 'p', 'm', -3, 3, 90000, 91000, 0)")
            .execute(&pool).await.unwrap();
        let expires_at = chrono::Utc::now().timestamp_millis() + 60_000;
        for (id, parent, payload, format) in [
            ("parent", None, r#"{"items":[1]}"#, 0),
            (
                "child",
                Some("parent"),
                r#"{"data":{"items":[null]},"references":1}"#,
                1,
            ),
        ] {
            sqlx::query("INSERT INTO turn_chain_nodes (id, kind, parent_id, principal, payload_version, payload, created_at, expires_at, storage_format) VALUES (?, 'response', ?, 'api-key:alice', 1, ?, 1, ?, ?)")
                .bind(id).bind(parent).bind(payload).bind(expires_at).bind(format).execute(&pool).await.unwrap();
        }
        use sha2::Digest;
        let marker_reference = "abcdefghijklmnopqrstuvwxyzab";
        let artifact_id = stravia_runtime_contract::identifier::encode_digest(
            &sha2::Sha256::digest(b"isolated migration media").into(),
        );
        let media = serde_json::json!({
            "type": "image", "source": {"type": "url", "url": format!("stravia://artifacts/{artifact_id}")}, "detail": "high"
        });
        let historical = serde_json::json!({
            "id": "raw-item-id", "phase": "final", "meta": {"source": "fixture", "reference": marker_reference},
            "content": [
                {"type": "text", "text": "historical payload".repeat(100)},
                media.clone(),
                {"type": "text", "text": format!("<!--sh:{marker_reference}-->\n")}
            ]
        });
        let content = serde_json::to_string(&historical).unwrap();
        let key = stravia_runtime_contract::identifier::encode_digest(
            &sha2::Sha256::digest(content.as_bytes()).into(),
        );
        sqlx::query("INSERT INTO turn_chain_contents (principal, content_key, content) VALUES ('api-key:alice', ?, ?)")
            .bind(&key).bind(&content).execute(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO turn_chain_content_refs VALUES ('child', 'api-key:alice', '/items/0', ?)",
        )
        .bind(&key)
        .execute(&pool)
        .await
        .unwrap();
        let call = serde_json::json!({"id": "call-fixture", "name": "fixture-tool", "arguments": "{\"query\":\"rust\"}"});
        let segment = serde_json::json!({
            "kind": "platform", "call": call,
            "result": {"type": "tool_result", "tool_use_id": "call-fixture", "content": [media], "content_kind": "content_blocks", "is_error": false}
        });
        let segment_bytes = serde_json::to_string(&segment).unwrap();
        sqlx::query("INSERT INTO history_markers (reference, principal, kind, activity, tool_id, call_payload, segment_payload, execution_state, execution_deadline, published_at, created_at, updated_at, expires_at) VALUES (?, 'api-key:alice', 'platform', 'Fixture platform call', 'call-fixture', ?, ?, 'completed', ?, 1, 1, 1, ?)")
            .bind(marker_reference).bind(serde_json::to_string(&call).unwrap()).bind(&segment_bytes).bind(expires_at).bind(expires_at).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO native_compactions (id, principal, source_generation_id, operation_id, payload, created_at, expires_at) VALUES ('compaction-fixture', 'api-key:alice', 'child', 'op-fixture', '{}', 1, ?)")
            .bind(expires_at).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO interaction_observations (id, principal, root_id, root_run_id, first_route_id, status, started_at, last_active_at, expires_at) VALUES ('interaction', 'api-key:alice', 'interaction', 'run', 'r', 'active', 1, 1, 100)")
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO inference_run_observations (id, interaction_id, ingress_protocol, route_id, status, background_active, debug_enabled, started_at, last_active_at, expires_at) VALUES ('run', 'interaction', 'openai', 'r', 'active', 2, 0, 1, 1, 100)")
            .execute(&pool).await.unwrap();

        migrate_sqlite(&pool, None).await.unwrap();
        migrate_sqlite(&pool, None).await.unwrap();
        let target: (i64, i32, i64, i32, i32) = sqlx::query_as(
            "SELECT first_token_timeout_ms, target_retry_budget, target_cooldown_ms, priority, enabled FROM model_backends WHERE id = 't'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(target, (90_000, 3, 91_000, -3, 0));
        let default_timeout: i64 = sqlx::query_scalar(
            "INSERT INTO model_backends (id, model_id, provider_id, model) VALUES ('t-default', 'r', 'p', 'new-model') RETURNING first_token_timeout_ms",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(default_timeout, 120_000);
        let (snapshot, metadata): (String, String) = sqlx::query_as("SELECT snapshot_state, metadata_json FROM provider_models WHERE provider_id='p' AND model_id='upstream'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(snapshot, "{\"type\":\"edited\",\"source\":null}");
        assert_eq!(metadata, "{\"name\":\"original\"}");
        assert!(sqlx::query("UPDATE provider_models SET snapshot_state='{\"type\":\"imported\",\"source\":{\"type\":\"canonical\",\"model_id\":\"c\"}}' WHERE provider_id='p' AND model_id='upstream'")
            .execute(&pool).await.is_ok());
        assert!(sqlx::query("UPDATE provider_models SET snapshot_state='{\"type\":\"imported\",\"source\":{\"type\":\"canonical\"}}' WHERE provider_id='p' AND model_id='upstream'")
            .execute(&pool).await.is_err());
        assert!(sqlx::query("UPDATE provider_models SET snapshot_state='not json' WHERE provider_id='p' AND model_id='upstream'")
            .execute(&pool).await.is_err());
        use stravia_runtime_contract::turn_chain::{TurnChainStore, TurnNodeId, TurnNodeKind};
        let nodes = crate::turn_chain::SqlTurnChainStore::sqlite(
            pool.clone(),
            crate::history_retention::HistoryRetention::for_tests(),
        )
        .materialize(
            &stravia_runtime_contract::Principal::new("alice"),
            TurnNodeKind::Response,
            &TurnNodeId::new("child"),
        )
        .await
        .unwrap();
        assert_eq!(nodes[0].payload, serde_json::json!({"items":[1]}));
        assert_eq!(nodes[1].payload, serde_json::json!({"items":[historical]}));
        use crate::history_marker::{
            HiddenHistorySegment, HistoryMarkerStore, PlatformExecutionState, SqlHistoryMarkerStore,
        };
        let restored = SqlHistoryMarkerStore::sqlite(pool.clone())
            .resolve(
                &stravia_runtime_contract::Principal::new("alice"),
                marker_reference,
            )
            .await
            .unwrap()
            .expect("retained platform marker");
        assert_eq!(
            restored.execution_state,
            Some(PlatformExecutionState::Completed)
        );
        assert!(restored.published);
        let expected_segment: HiddenHistorySegment = serde_json::from_value(segment).unwrap();
        assert_eq!(
            serde_json::to_value(restored.segment.unwrap()).unwrap(),
            serde_json::to_value(expected_segment).unwrap()
        );
        assert!(
            SqlHistoryMarkerStore::sqlite(pool.clone())
                .resolve(
                    &stravia_runtime_contract::Principal::new("bob"),
                    marker_reference
                )
                .await
                .unwrap()
                .is_none()
        );
        let (native_source, native_payload): (String, String) = sqlx::query_as("SELECT source_generation_id, payload FROM native_compactions WHERE id='compaction-fixture'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(native_source, "child");
        assert_eq!(native_payload, "{}");
        assert!(
            sqlx::query("DELETE FROM turn_nodes WHERE id='child'")
                .execute(&pool)
                .await
                .is_err()
        );
        let retained: i64 = sqlx::query_scalar(
            "SELECT background_active FROM inference_run_observations WHERE id='run'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(retained, 2);
        sqlx::query("UPDATE inference_run_observations SET background_active = 3 WHERE id = 'run'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            sqlx::query(
                "UPDATE inference_run_observations SET background_active = -1 WHERE id = 'run'"
            )
            .execute(&pool)
            .await
            .is_err()
        );
        assert!(
            sqlx::query("UPDATE model_backends SET priority = 2147483648 WHERE id = 't'")
                .execute(&pool)
                .await
                .is_err()
        );
        assert!(
            sqlx::query("UPDATE model_backends SET thinking_level_map = '{}' WHERE id = 't'")
                .execute(&pool)
                .await
                .is_err()
        );
        assert!(
            sqlx::query("UPDATE models SET balance = 'unrecognized' WHERE id = 'r'")
                .execute(&pool)
                .await
                .is_err()
        );
        assert!(
            sqlx::query("UPDATE providers SET vendor_options = 'not json' WHERE id = 'p'")
                .execute(&pool)
                .await
                .is_err()
        );
        sqlx::query("INSERT INTO content_scopes(principal) VALUES('api-key:bob') ON CONFLICT(principal) DO NOTHING")
            .execute(&pool).await.unwrap();
        for (id, kind, principal) in [
            ("foreign", "response", "api-key:bob"),
            ("wrong-kind", "agent", "api-key:alice"),
        ] {
            let error = sqlx::query("INSERT INTO turn_nodes(id,kind,parent_pk,scope_id,payload_version,created_at) SELECT $1,$2,p.node_pk,s.id,1,1 FROM turn_nodes p CROSS JOIN content_scopes s WHERE p.id='parent' AND s.principal=$3")
                .bind(id).bind(kind).bind(principal).execute(&pool).await.unwrap_err();
            assert!(
                error
                    .as_database_error()
                    .unwrap()
                    .is_foreign_key_violation(),
                "{error}"
            );
        }
        let fk: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(fk, 1);
    }

    #[tokio::test]
    async fn sqlite_interrupted_history_conversion_completes_before_lightweight_restart() {
        let pool = sqlite_pool().await;
        SQLITE_MIGRATOR
            .run_to(7, pool.migration_pool())
            .await
            .unwrap();
        // 模拟迁移 7 已提交、历史数据转换尚未开始的中断状态。
        sqlx::query(
            "INSERT INTO turn_chain_nodes (id, kind, parent_id, principal, payload_version, payload, legacy_payload, created_at, expires_at, storage_format) \
             VALUES ('legacy-node', 'response', NULL, 'api-key:alice', 1, X'', '{\"slot\":true}', 1, 9999999999999, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();

        migrate_sqlite(&pool, None).await.unwrap();
        migrate_sqlite(&pool, None)
            .await
            .expect("completed history must take the lightweight path");

        let version: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(version, SQLITE_MIGRATOR.iter().last().unwrap().version);
        use stravia_runtime_contract::turn_chain::{TurnChainStore, TurnNodeId, TurnNodeKind};
        let nodes = crate::turn_chain::SqlTurnChainStore::sqlite(
            pool.clone(),
            crate::history_retention::HistoryRetention::for_tests(),
        )
        .materialize(
            &stravia_runtime_contract::Principal::new("alice"),
            TurnNodeKind::Response,
            &TurnNodeId::new("legacy-node"),
        )
        .await
        .unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].payload, serde_json::json!({"slot": true}));
        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(foreign_keys, 1);
    }

    #[tokio::test]
    async fn sqlite_interrupted_observation_conversion_completes_before_lightweight_restart() {
        let pool = sqlite_pool().await;
        SQLITE_MIGRATOR
            .run_to(8, pool.migration_pool())
            .await
            .unwrap();
        // 迁移 8 已提交但两个转换都未运行：legacy 列和 legacy 事件表仍在。
        let legacy_tables: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type='table' AND name='observation_events_legacy'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(legacy_tables, 1);

        migrate_sqlite(&pool, None).await.unwrap();
        migrate_sqlite(&pool, None)
            .await
            .expect("completed history must take the lightweight path");

        let version: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(version, SQLITE_MIGRATOR.iter().last().unwrap().version);
        let legacy_tables: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type='table' AND name='observation_events_legacy'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(legacy_tables, 0);
        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(foreign_keys, 1);
    }

    /// 升级用的 failover Turn 夹具：首个 attempt 失败、第二个成功。
    fn failover_turn_events() -> [(i64, i64, &'static str, serde_json::Value); 6] {
        [
            (
                1,
                101,
                "model_turn_started",
                serde_json::json!({"kind": "model_turn_started", "model_turn_id": "turn", "route_id": "route", "retention_detached": false}),
            ),
            (
                2,
                102,
                "target_attempt_started",
                serde_json::json!({"kind": "target_attempt_started", "model_turn_id": "turn", "attempt_id": "first", "target_id": "t1"}),
            ),
            (
                3,
                103,
                "target_attempt_finished",
                serde_json::json!({"kind": "target_attempt_finished", "model_turn_id": "turn", "attempt_id": "first", "status": "failed", "duration_ms": 1}),
            ),
            (
                4,
                104,
                "target_attempt_started",
                serde_json::json!({"kind": "target_attempt_started", "model_turn_id": "turn", "attempt_id": "second", "target_id": "t2"}),
            ),
            (
                5,
                105,
                "target_attempt_finished",
                serde_json::json!({"kind": "target_attempt_finished", "model_turn_id": "turn", "attempt_id": "second", "status": "completed", "duration_ms": 2}),
            ),
            (
                6,
                106,
                "model_turn_finished",
                serde_json::json!({"kind": "model_turn_finished", "model_turn_id": "turn", "status": "completed", "retention_detached": false}),
            ),
        ]
    }

    const FAILOVER_PARENTS: &str = "INSERT INTO interaction_observations(id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at,expires_at) VALUES ('failover','owner','failover','failover-run','route','completed',100,200,9999999999999);\nINSERT INTO inference_run_observations(id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at,finished_at,expires_at) VALUES ('failover-run','failover','responses','route','completed',FALSE,100,200,200,9999999999999);";

    /// 首个 attempt 开始并入 Turn 开始行；最后一个 attempt 的结束并入 Turn 结束行；
    /// 被取代的 attempt 保留自己的结束行与后续 attempt 的开始行，不丢信息。
    fn assert_failover_turn_upgraded(rows: &[(i64, String, Option<Vec<u8>>)]) {
        let attrs = |bytes: &Option<Vec<u8>>| -> serde_json::Value {
            serde_json::from_slice(&crate::storage_codec::decode(bytes.as_ref().unwrap()).unwrap())
                .unwrap()
        };
        let kinds: Vec<(i64, &str)> = rows.iter().map(|(s, k, _)| (*s, k.as_str())).collect();
        assert_eq!(
            kinds,
            vec![
                (1, "model_turn_started"),
                (3, "target_attempt_finished"),
                (4, "target_attempt_started"),
                (6, "model_turn_finished"),
            ],
            "only the first start and the last finish are merged"
        );
        let start = attrs(&rows[0].2);
        assert_eq!(start["attempt"]["attempt_id"], "first");
        assert_eq!(start["attempt_at"], 102);
        let superseded = attrs(&rows[1].2);
        assert_eq!(superseded["attempt_id"], "first");
        assert_eq!(superseded["status"], "failed");
        let second_start = attrs(&rows[2].2);
        assert_eq!(second_start["attempt_id"], "second");
        let finish = attrs(&rows[3].2);
        assert_eq!(finish["attempt"]["attempt_id"], "second");
        assert_eq!(finish["attempt"]["status"], "completed");
        assert_eq!(finish["attempt_at"], 105);
    }

    #[tokio::test]
    async fn sqlite_failover_turn_upgrade_merges_the_last_attempt_and_keeps_superseded_rows() {
        let pool = sqlite_pool_through(36).await;
        sqlx::raw_sql(FAILOVER_PARENTS)
            .execute(&pool)
            .await
            .unwrap();
        for (sequence, at, kind, payload) in failover_turn_events() {
            let encoded =
                crate::storage_codec::encode(serde_json::to_vec(&payload).unwrap().into()).unwrap();
            sqlx::query("INSERT INTO observation_events(sequence,occurred_at,interaction_id,run_id,kind,payload,expires_at) VALUES (?,?,'failover','failover-run',?,?,9999999999999)")
                .bind(sequence)
                .bind(at)
                .bind(kind)
                .bind(encoded)
                .execute(&pool)
                .await
                .unwrap();
        }

        migrate_sqlite(&pool, None).await.unwrap();

        let rows: Vec<(i64, String, Option<Vec<u8>>)> = sqlx::query_as(
            "SELECT sequence,kind,attrs FROM observation_events WHERE interaction_id='failover' ORDER BY sequence",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_failover_turn_upgraded(&rows);
        pool.close().await;
    }

    #[tokio::test]
    async fn postgres_failover_turn_upgrade_merges_the_last_attempt_and_keeps_superseded_rows_when_configured()
     {
        let Some(url) = std::env::var("DB_URL")
            .ok()
            .or_else(|| std::env::var("DATABASE_URL").ok())
        else {
            return;
        };
        let isolated = crate::test_support::IsolatedPostgresSchema::connect_through(
            &url,
            "failover_upgrade",
            36,
            2,
        )
        .await
        .unwrap();
        let pool = isolated.pool.clone();
        sqlx::raw_sql(FAILOVER_PARENTS)
            .execute(&pool)
            .await
            .unwrap();
        for (sequence, at, kind, payload) in failover_turn_events() {
            let encoded =
                crate::storage_codec::encode(serde_json::to_vec(&payload).unwrap().into()).unwrap();
            sqlx::query("INSERT INTO observation_events(sequence,occurred_at,interaction_id,run_id,kind,payload,expires_at) VALUES ($1,$2,'failover','failover-run',$3,$4,9999999999999)")
                .bind(sequence)
                .bind(at)
                .bind(kind)
                .bind(encoded)
                .execute(&pool)
                .await
                .unwrap();
        }

        migrate_postgres(&pool, None).await.unwrap();

        let rows: Vec<(i64, String, Option<Vec<u8>>)> = sqlx::query_as(
            "SELECT sequence,kind,attrs FROM observation_events WHERE interaction_id='failover' ORDER BY sequence",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_failover_turn_upgraded(&rows);
        isolated.close().await.unwrap();
    }

    #[tokio::test]
    async fn sqlite_rejects_unversioned_tables() {
        let pool = sqlite_pool().await;
        sqlx::query("CREATE TABLE stray (id INTEGER)")
            .execute(&pool)
            .await
            .unwrap();
        let error = migrate_sqlite(&pool, None).await.unwrap_err().to_string();
        assert!(error.contains("unrecognized"), "{error}");
    }

    #[tokio::test]
    async fn sqlite_rejects_business_tables_with_empty_migration_history() {
        let pool = sqlite_pool().await;
        sqlx::query(
            "CREATE TABLE _sqlx_migrations (\
             version BIGINT PRIMARY KEY, description TEXT NOT NULL, \
             installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP, \
             success BOOLEAN NOT NULL, checksum BLOB NOT NULL, execution_time BIGINT NOT NULL)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("CREATE TABLE stray (id INTEGER)")
            .execute(&pool)
            .await
            .unwrap();
        let error = migrate_sqlite(&pool, None).await.unwrap_err().to_string();
        assert!(error.contains("unrecognized"), "{error}");
    }

    #[tokio::test]
    async fn sqlite_rejects_foreign_migration_history() {
        let pool = sqlite_pool().await;
        sqlx::query(
            "CREATE TABLE _sqlx_migrations (\
             version BIGINT PRIMARY KEY, description TEXT NOT NULL, \
             installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP, \
             success BOOLEAN NOT NULL, checksum BLOB NOT NULL, execution_time BIGINT NOT NULL)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
             VALUES (?, 'historical migration', 1, X'00', 0)",
        )
        .bind(SQLITE_MIGRATOR.iter().last().unwrap().version + 1)
        .execute(&pool)
        .await
        .unwrap();
        let error = migrate_sqlite(&pool, None).await.unwrap_err().to_string();
        assert!(error.contains("unknown, missing, or failed"), "{error}");
    }

    #[tokio::test]
    async fn sqlite_complete_history_still_rejects_incompatible_migration_history() {
        for mutation in [
            "UPDATE _sqlx_migrations SET checksum = X'00' WHERE version = 1",
            "UPDATE _sqlx_migrations SET success = 0 WHERE version = 1",
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) VALUES (999, 'unknown', 1, X'00', 0)",
        ] {
            let directory = tempfile::tempdir().unwrap();
            crate::test_support::seed_sqlite_file_latest(&directory.path().join("gateway.db"))
                .await
                .unwrap();
            let pool = sqlite_file_pool(directory.path()).await;
            sqlx::query("INSERT INTO providers (id, name, protocol, base_url, api_key) VALUES ('p', 'Provider', 'openai', 'https://example.invalid', '')")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(mutation).execute(&pool).await.unwrap();

            assert!(
                migrate_sqlite(&pool, None).await.is_err(),
                "a complete history must still be validated: {mutation}"
            );
            let name: String = sqlx::query_scalar("SELECT name FROM providers WHERE id='p'")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(name, "Provider");
            let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(foreign_keys, 1);
        }
    }

    #[tokio::test]
    async fn sqlite_pending_upgrade_still_rejects_existing_foreign_key_violations() {
        let directory = tempfile::tempdir().unwrap();
        let pool = sqlite_file_pool(directory.path()).await;
        parent_child_migrator(false)
            .run(pool.migration_pool())
            .await
            .unwrap();
        sqlx::query("PRAGMA foreign_keys=OFF")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO child (id, parent_id) VALUES ('orphan', 'missing')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("PRAGMA foreign_keys=ON")
            .execute(&pool)
            .await
            .unwrap();

        // 与已审核增量迁移同号的自定义 SQL 仍须保守审计，不能只按版本号放行。
        let mut upgrade = parent_child_migrator(true);
        upgrade.migrations.to_mut()[1].version = 22;
        let error = super::run_sqlite_migrator(&pool, &upgrade, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("foreign key violations"), "{error}");
        let versions: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(versions, [1]);
        let columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('parent') ORDER BY cid")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(columns, ["id"]);
        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(foreign_keys, 1);
    }

    #[tokio::test]
    async fn sqlite_interrupted_migration_never_returns_fk_off_connection() {
        let pool = sqlite_pool().await;
        #[expect(clippy::disallowed_methods, reason = "复现迁移会话的连接级写租约")]
        let mut pinned = super::SqliteMigrationConnection {
            connection: Some(pool.acquire_write().await.unwrap()),
            foreign_keys_may_be_off: true,
        };
        sqlx::query("PRAGMA foreign_keys=OFF")
            .execute(pinned.connection())
            .await
            .unwrap();
        drop(pinned); // Equivalent to cancelling after FK-off and before SQLx finishes.
        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(foreign_keys, 1);
        migrate_sqlite(&pool, None).await.unwrap();
        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(foreign_keys, 1);
    }

    #[test]
    fn history_must_be_a_successful_embedded_prefix() {
        let first = SQLITE_MIGRATOR.iter().next().unwrap();
        let second = SQLITE_MIGRATOR.iter().nth(1).unwrap();
        let v1 = (first.version, true, first.checksum.to_vec());
        let v2 = (second.version, true, second.checksum.to_vec());
        let mut runner = super::unlocked_runner(&SQLITE_MIGRATOR);
        super::supported_history(&[], &mut runner).unwrap();
        super::supported_history(std::slice::from_ref(&v1), &mut runner).unwrap();
        super::supported_history(&[v1.clone(), v2.clone()], &mut runner).unwrap();
        for history in [
            vec![(second.version, true, second.checksum.to_vec())],
            vec![(first.version, false, first.checksum.to_vec())],
            vec![
                v1.clone(),
                (second.version + 1, true, second.checksum.to_vec()),
            ],
            vec![
                v1.clone(),
                (second.version, false, second.checksum.to_vec()),
            ],
            vec![(first.version, true, vec![0])],
        ] {
            assert!(super::supported_history(&history, &mut runner).is_err());
        }
    }

    #[tokio::test]
    async fn sqlite_invalid_v1_data_rolls_back_without_dropping_original_tables() {
        let directory = tempfile::tempdir().unwrap();
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(directory.path().join("legacy.db"))
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        SQLITE_MIGRATOR
            .run_to(1, pool.migration_pool())
            .await
            .unwrap();
        sqlx::query("INSERT INTO models (id, model_id, balance) VALUES ('r', 'route', 'invalid')")
            .execute(&pool)
            .await
            .unwrap();
        assert!(migrate_sqlite(&pool, None).await.is_err());
        let original: String = sqlx::query_scalar("SELECT balance FROM models WHERE id = 'r'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(original, "invalid");
        let version: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(version, 1);
        sqlx::query("UPDATE models SET balance='traffic_equalization' WHERE id='r'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO turn_chain_nodes (id, kind, principal, payload_version, payload, created_at, expires_at) VALUES ('parent', 'response', 'api-key:alice', 1, '{}', 1, 2)")
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO turn_chain_nodes (id, kind, parent_id, principal, payload_version, payload, created_at, expires_at) VALUES ('child', 'response', 'parent', 'bob', 1, '{}', 1, 2)")
            .execute(&pool).await.unwrap();
        assert!(migrate_sqlite(&pool, None).await.is_err());
        let legacy_parent: String =
            sqlx::query_scalar("SELECT parent_id FROM turn_chain_nodes WHERE id='child'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(legacy_parent, "parent");
        sqlx::query("UPDATE turn_chain_nodes SET principal='api-key:alice' WHERE id='child'")
            .execute(&pool)
            .await
            .unwrap();
        migrate_sqlite(&pool, None).await.unwrap();
        let fk: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(fk, 1);
    }

    #[tokio::test]
    async fn postgres_baseline_applies_when_configured() {
        let Some(url) = std::env::var("DB_URL")
            .ok()
            .or_else(|| std::env::var("DATABASE_URL").ok())
        else {
            return;
        };
        let options: sqlx::postgres::PgConnectOptions = url.parse().unwrap();
        let admin = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await
            .unwrap();
        // SQLx's migration advisory lock is database-wide, not search_path-scoped.
        // This deadline tests failure/lock cleanup, so unrelated schema migrations
        // must not consume its ten-second window.
        let database = format!("stravia_baseline_test_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE DATABASE \"{database}\" WITH TEMPLATE template0 ENCODING 'UTF8'"
        )))
        .execute(&admin)
        .await
        .expect("create isolated migration test database (requires CREATEDB)");
        let pool_result = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect_with(options.database(&database))
            .await;
        let pool = match pool_result {
            Ok(pool) => pool,
            Err(error) => {
                sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE \"{database}\"")))
                    .execute(&admin)
                    .await
                    .expect("clean up migration test database after connection failure");
                panic!("connect isolated migration test database: {error}");
            }
        };
        // Preserve cleanup even when a migration or assertion panics.
        let source_url = stravia_db::test_harness::with_database_name(&url, &database).unwrap();
        let scenario_pool = pool.clone();
        let result = tokio::spawn(async move {
        let pool = scenario_pool;
        super::POSTGRES_MIGRATOR.run_to(1, pool.migration_pool())
            .await
            .expect("v1 baseline");
        let expires_at = chrono::Utc::now().timestamp_millis() + 600_000;
        let marker_reference = "abcdefghijklmnopqrstuvwxyzab";
        let item = serde_json::json!({
            "id": "pg-raw-item", "phase": "final", "meta": {"reference": marker_reference},
            "content": [
                {"type": "text", "text": "迁移媒体😀".repeat(100)},
                {"type": "image", "source": {"type": "url", "url": "https://example.invalid/fixture.png"}, "detail": "high"},
                {"type": "text", "text": format!("<!--sh:{marker_reference}-->\n")}
            ]
        });
        let parent_payload = serde_json::json!({"items": [item.clone()]});
        sqlx::query("INSERT INTO turn_chain_nodes (id,kind,principal,payload_version,payload,created_at,expires_at,storage_format) VALUES ('pg-parent','response','api-key:alice',6,$1,1,$2,0)")
            .bind(serde_json::to_string(&parent_payload).unwrap()).bind(expires_at).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO turn_chain_nodes (id,kind,parent_id,principal,payload_version,payload,created_at,expires_at,storage_format) VALUES ('pg-child','response','pg-parent','api-key:alice',6,'{\"data\":{\"items\":[null]},\"references\":1}',1,$1,1)")
            .bind(expires_at).execute(&pool).await.unwrap();
        use sha2::Digest;
        let item_bytes = serde_json::to_string(&item).unwrap();
        let content_key = stravia_runtime_contract::identifier::encode_digest(
            &sha2::Sha256::digest(item_bytes.as_bytes()).into(),
        );
        sqlx::query("INSERT INTO turn_chain_contents (principal,content_key,content) VALUES ('api-key:alice',$1,$2)")
            .bind(&content_key).bind(&item_bytes).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO turn_chain_content_refs (node_id,principal,path,content_key) VALUES ('pg-child','api-key:alice','/items/0',$1)")
            .bind(&content_key).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO native_compactions (id,principal,source_generation_id,operation_id,payload,created_at,expires_at) VALUES ('pg-compaction','api-key:alice','pg-child','pg-op','{}',1,$1)")
            .bind(expires_at).execute(&pool).await.unwrap();
        let call = serde_json::json!({"id":"pg-call","name":"fixture-tool","arguments":"{}"});
        let segment = serde_json::json!({"kind":"platform","call":call,"result":{"type":"tool_result","tool_use_id":"pg-call","content":[item["content"][0].clone(),item["content"][1].clone()],"content_kind":"content_blocks","is_error":false}});
        let segment_bytes = serde_json::to_string(&segment).unwrap();
        sqlx::query("INSERT INTO history_markers (reference,principal,kind,activity,tool_id,call_payload,segment_payload,execution_state,execution_deadline,published_at,created_at,updated_at,expires_at) VALUES ($1,'api-key:alice','platform','Fixture platform call','pg-call',$2,$3,'completed',$4,1,1,1,$4)")
            .bind(marker_reference).bind(serde_json::to_string(&call).unwrap()).bind(&segment_bytes).bind(expires_at).execute(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO models (id, model_id, balance) VALUES ('invalid', 'invalid', 'unknown')",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                migrate_postgres(&pool, None)
            )
            .await
            .expect("migration failure must not hang")
            .is_err()
        );
        sqlx::query("UPDATE models SET balance='traffic_equalization' WHERE id='invalid'")
            .execute(&pool)
            .await
            .unwrap();
        // 0017 added prefix_projection_version as INT4 on the legacy table, so a
        // real 0031 database can hold a non-NULL value. Reach 0031 through the
        // production runner (including the 0007 data hook), seed the legacy
        // prefix projection, then run 0032's data hook and 0033 over it.
        let mut to_0031 = super::unlocked_runner(&super::POSTGRES_MIGRATOR);
        to_0031
            .migrations
            .to_mut()
            .retain(|migration| migration.version <= 31);
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            super::run_postgres_migrator(&pool, &to_0031, None),
        )
        .await
        .expect("failed migration leaked advisory lock")
        .expect("v1 upgrade through 0031");
        sqlx::query(
            "UPDATE turn_chain_nodes SET prefix_namespace='fixture-prefix', \
             prefix_fingerprint='fixture-fingerprint', prefix_item_count=3, \
             prefix_completed_at=1, prefix_projection_version=7, \
             prefix_controls_fingerprint='fixture-controls', \
             prefix_context_fingerprint='fixture-context' WHERE id='pg-child'",
        )
        .execute(&pool)
        .await
        .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            migrate_postgres(&pool, None),
        )
        .await
        .expect("0032 history conversion hung")
        .expect("0031 upgrade");
        migrate_postgres(&pool, None)
            .await
            .expect("upgrade re-run is a no-op");
        #[derive(sqlx::FromRow)]
        struct PrefixProjection {
            prefix_namespace: Option<String>,
            prefix_fingerprint: Option<String>,
            prefix_item_count: Option<i64>,
            prefix_completed_at: Option<i64>,
            prefix_projection_version: Option<i64>,
            prefix_controls_fingerprint: Option<String>,
            prefix_context_fingerprint: Option<String>,
        }
        let prefix: PrefixProjection = sqlx::query_as(
            "SELECT prefix_namespace, prefix_fingerprint, prefix_item_count, \
             prefix_completed_at, prefix_projection_version, \
             prefix_controls_fingerprint, prefix_context_fingerprint \
             FROM turn_nodes WHERE id='pg-child'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(prefix.prefix_namespace.as_deref(), Some("fixture-prefix"));
        assert_eq!(prefix.prefix_fingerprint.as_deref(), Some("fixture-fingerprint"));
        assert_eq!(prefix.prefix_item_count, Some(3));
        assert_eq!(prefix.prefix_completed_at, Some(1));
        assert_eq!(prefix.prefix_projection_version, Some(7));
        assert_eq!(prefix.prefix_controls_fingerprint.as_deref(), Some("fixture-controls"));
        assert_eq!(prefix.prefix_context_fingerprint.as_deref(), Some("fixture-context"));
        let parent_id: String = sqlx::query_scalar(
            "SELECT p.id FROM turn_nodes c JOIN turn_nodes p ON p.node_pk=c.parent_pk \
             WHERE c.id='pg-child'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(parent_id, "pg-parent");
        let parent_projection: Option<i64> = sqlx::query_scalar(
            "SELECT prefix_projection_version FROM turn_nodes WHERE id='pg-parent'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(parent_projection, None);
        use stravia_runtime_contract::turn_chain::{TurnChainStore, TurnNodeId, TurnNodeKind};
        let principal = stravia_runtime_contract::Principal::new("alice");
        // 旧库完成原地迁移后，经真实离线升级导入独立 PG 18，当前运行时只读取 v2。
        let target = stravia_db::test_harness::LocalPg18Cluster::start().unwrap();
        stravia_v1_to_v2::migrate_and_verify(
            stravia_v1_to_v2::MigrationSource::Postgres(&source_url),
            target.admin_url(),
            &mut stravia_v1_to_v2::Progress::new(&std::sync::atomic::AtomicBool::new(false), |_| {}),
        ).await.unwrap();
        let v2 = sqlx::PgPool::connect(target.admin_url()).await.unwrap();
        let restored = crate::turn_chain::SqlTurnChainStore::postgres(v2.clone(), crate::history_retention::HistoryRetention::for_tests())
            .materialize(
                &principal,
                TurnNodeKind::Response,
                &TurnNodeId::new("pg-child"),
            )
            .await
            .unwrap();
        assert_eq!(restored[0].payload, parent_payload);
        assert_eq!(restored[1].payload, serde_json::json!({"items": [item]}));
        use crate::history_marker::{
            HiddenHistorySegment, HistoryMarkerStore, SqlHistoryMarkerStore,
        };
        let marker = SqlHistoryMarkerStore::postgres(v2.clone())
            .resolve(&principal, marker_reference)
            .await
            .unwrap()
            .unwrap();
        let expected_segment: HiddenHistorySegment = serde_json::from_value(segment).unwrap();
        assert_eq!(
            serde_json::to_value(marker.segment.unwrap()).unwrap(),
            serde_json::to_value(expected_segment).unwrap()
        );
        v2.close().await;
        target.stop();
        let source: String = sqlx::query_scalar(
            "SELECT source_generation_id FROM native_compactions WHERE id='pg-compaction'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(source, "pg-child");
        sqlx::query("INSERT INTO interaction_observations (id, principal, root_id, root_run_id, first_route_id, status, started_at, last_active_at) VALUES ('interaction', 'api-key:alice', 'interaction', 'run', 'r', 'active', 1, 1)")
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO inference_run_observations (id, interaction_id, ingress_protocol, route_id, status, background_active, debug_enabled, started_at, last_active_at) VALUES ('run', 'interaction', 'openai', 'r', 'active', 2, false, 1, 1)")
            .execute(&pool).await.unwrap();
        sqlx::query("UPDATE inference_run_observations SET background_active=3 WHERE id='run'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            sqlx::query(
                "UPDATE inference_run_observations SET background_active=-1 WHERE id='run'"
            )
            .execute(&pool)
            .await
            .is_err()
        );

        let provider_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM web_providers")
            .fetch_one(&pool)
            .await
            .expect("empty fresh web_providers");
        assert_eq!(provider_count, 0);
        for key in [
            "web_access_search_provider_ids",
            "web_access_fetch_provider_ids",
        ] {
            let value: String = sqlx::query_scalar("SELECT value FROM settings WHERE name = $1")
                .bind(key)
                .fetch_one(&pool)
                .await
                .expect("initial Web Access priority");
            assert_eq!(
                serde_json::from_str::<Vec<String>>(&value).unwrap(),
                Vec::<String>::new()
            );
        }
        assert!(
            sqlx::query("INSERT INTO web_providers (id, name, kind, api_key) VALUES ('blank', 'Blank', '   ', 'secret')")
                .execute(&pool)
                .await
                .is_err()
        );
        assert!(
            sqlx::query("INSERT INTO web_providers (id, name, kind, config_json) VALUES ('bad-cfg', 'BadCfg', 'worker', '[]'::jsonb)")
                .execute(&pool)
                .await
                .is_err()
        );
        sqlx::query(
            "INSERT INTO web_providers (id, name, kind, config_json) VALUES ('custom-worker', 'Worker', 'worker-web', '{\"endpoint\":\"http://127.0.0.1:9000\"}'::jsonb)",
        )
        .execute(&pool)
        .await
        .expect("custom registered kind persists with JSON object config");
        })
        .await;
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE \"{database}\"")))
            .execute(&admin)
            .await
            .expect("remove isolated migration test database");
        admin.close().await;
        if let Err(error) = result {
            if error.is_panic() {
                std::panic::resume_unwind(error.into_panic());
            }
            panic!("migration test task failed: {error}");
        }
    }

    fn legacy_0059_fixture_maps() -> (serde_json::Value, serde_json::Value, serde_json::Value) {
        let mixed = serde_json::json!([
            {"level": "off", "control": {"type": "disabled"}, "source": "generated"},
            {"level": "minimal", "control": {"type": "budget", "value": 0}, "source": "overridden"},
            {"level": "low", "control": {"type": "budget", "value": 2048}, "source": "overridden"},
            {"level": "medium", "control": {"type": "enabled"}, "source": "generated"},
            {"level": "high", "control": {"type": "effort", "value": "high"}, "source": "overridden"},
            {"level": "xhigh", "control": {"type": "hidden"}, "source": "generated"},
            {"level": "max", "control": {"type": "budget", "value": 32768}, "source": "overridden"}
        ]);
        let off_enabled = serde_json::json!([
            {"level": "off", "control": {"type": "enabled"}, "source": "overridden"},
            {"level": "low", "control": {"type": "budget", "value": 1024}, "source": "generated"}
        ]);
        let clean = serde_json::json!([
            {"level": "off", "control": {"type": "effort", "value": "none"}, "source": "generated"},
            {"level": "high", "control": {"type": "effort", "value": "high"}, "source": "overridden"},
            {"level": "max", "control": {"type": "hidden"}, "source": "generated"}
        ]);
        (mixed, off_enabled, clean)
    }

    fn assert_0059_migrated_maps(
        mixed: &serde_json::Value,
        off_enabled: &serde_json::Value,
        clean: &serde_json::Value,
        empty: &serde_json::Value,
    ) {
        use crate::thinking::{ThinkingLevelMapping, ThinkingMappingSource};
        use stravia_runtime_contract::thinking::{TargetThinkingControl, ThinkingLevel};

        let expected_mixed = vec![
            ThinkingLevelMapping {
                level: ThinkingLevel::Off,
                control: TargetThinkingControl::Effort {
                    value: "none".into(),
                },
                source: ThinkingMappingSource::Generated,
            },
            ThinkingLevelMapping {
                level: ThinkingLevel::Minimal,
                control: TargetThinkingControl::Effort {
                    value: "none".into(),
                },
                source: ThinkingMappingSource::Overridden,
            },
            ThinkingLevelMapping {
                level: ThinkingLevel::Low,
                control: TargetThinkingControl::Effort {
                    value: "low".into(),
                },
                source: ThinkingMappingSource::Overridden,
            },
            ThinkingLevelMapping {
                level: ThinkingLevel::Medium,
                control: TargetThinkingControl::Effort {
                    value: "medium".into(),
                },
                source: ThinkingMappingSource::Generated,
            },
            ThinkingLevelMapping {
                level: ThinkingLevel::High,
                control: TargetThinkingControl::Effort {
                    value: "high".into(),
                },
                source: ThinkingMappingSource::Overridden,
            },
            ThinkingLevelMapping {
                level: ThinkingLevel::Xhigh,
                control: TargetThinkingControl::Hidden,
                source: ThinkingMappingSource::Generated,
            },
            ThinkingLevelMapping {
                level: ThinkingLevel::Max,
                control: TargetThinkingControl::Effort {
                    value: "max".into(),
                },
                source: ThinkingMappingSource::Overridden,
            },
        ];
        let parsed_mixed: Vec<ThinkingLevelMapping> =
            serde_json::from_value(mixed.clone()).expect("mixed map deserializes cleanly");
        assert_eq!(parsed_mixed, expected_mixed);

        let parsed_off_enabled: Vec<ThinkingLevelMapping> =
            serde_json::from_value(off_enabled.clone()).expect("off_enabled map deserializes");
        assert_eq!(
            parsed_off_enabled,
            vec![
                ThinkingLevelMapping {
                    level: ThinkingLevel::Off,
                    control: TargetThinkingControl::Effort {
                        value: "none".into(),
                    },
                    source: ThinkingMappingSource::Overridden,
                },
                ThinkingLevelMapping {
                    level: ThinkingLevel::Low,
                    control: TargetThinkingControl::Effort {
                        value: "low".into(),
                    },
                    source: ThinkingMappingSource::Generated,
                },
            ]
        );

        let parsed_clean: Vec<ThinkingLevelMapping> =
            serde_json::from_value(clean.clone()).expect("clean map deserializes");
        assert_eq!(parsed_clean.len(), 3);
        assert_eq!(
            parsed_clean[0].control,
            TargetThinkingControl::Effort {
                value: "none".into()
            }
        );
        assert_eq!(
            parsed_clean[1].control,
            TargetThinkingControl::Effort {
                value: "high".into()
            }
        );
        assert_eq!(parsed_clean[2].control, TargetThinkingControl::Hidden);

        let parsed_empty: Vec<ThinkingLevelMapping> =
            serde_json::from_value(empty.clone()).expect("empty array preserved");
        assert!(parsed_empty.is_empty());
    }

    #[tokio::test]
    async fn sqlite_0059_simplifies_thinking_level_map_with_fk_on_and_idempotency() {
        let directory = tempfile::tempdir().unwrap();
        let migration_59 = super::SQLITE_MIGRATOR
            .iter()
            .find(|migration| migration.version == 59)
            .expect("0059 SQLite migration");
        assert!(
            super::sqlite_migration_keeps_foreign_keys(migration_59),
            "0059 must keep SQLite PRAGMA foreign_keys = ON"
        );
        let pool = sqlite_file_pool_through(directory.path(), 58).await;

        sqlx::query(
            "INSERT INTO providers (id, name, protocol, base_url, api_key) \
             VALUES ('p-59', 'Provider 59', 'anthropic-messages', 'https://example.invalid', '')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO models (id, model_id, balance, purpose) \
             VALUES ('r-59', 'route-59', 'traffic_equalization', 'inference')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let (mixed, off_enabled, clean) = legacy_0059_fixture_maps();
        for (id, model, map_json) in [
            ("t-mixed", "claude-legacy", mixed.to_string()),
            ("t-off-enabled", "toggle-edge", off_enabled.to_string()),
            ("t-clean", "already-clean", clean.to_string()),
            ("t-empty", "empty-map", "[]".to_string()),
        ] {
            sqlx::query(
                "INSERT INTO model_backends (id, model_id, provider_id, model, priority, thinking_level_map) \
                 VALUES (?, 'r-59', 'p-59', ?, 0, ?)",
            )
            .bind(id)
            .bind(model)
            .bind(map_json)
            .execute(&pool)
            .await
            .unwrap();
        }
        // Synthetic load: 500 legacy rows + 500 clean rows to verify bounded migration time.
        let mut tx = pool.begin_write().await.unwrap();
        for i in 0..500 {
            sqlx::query(
                "INSERT INTO model_backends (id, model_id, provider_id, model, priority, thinking_level_map) \
                 VALUES (?, 'r-59', 'p-59', ?, 0, ?)",
            )
            .bind(format!("t-bulk-legacy-{i}"))
            .bind(format!("bulk-legacy-{i}"))
            .bind(mixed.to_string())
            .execute(&mut *tx)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO model_backends (id, model_id, provider_id, model, priority, thinking_level_map) \
                 VALUES (?, 'r-59', 'p-59', ?, 0, ?)",
            )
            .bind(format!("t-bulk-clean-{i}"))
            .bind(format!("bulk-clean-{i}"))
            .bind(clean.to_string())
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();

        migrate_sqlite(&pool, None)
            .await
            .expect("upgrade 0058 -> 0059");

        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(foreign_keys, 1);

        let load_json = |id: &'static str| {
            let pool = pool.clone();
            async move {
                let raw: String = sqlx::query_scalar(
                    "SELECT thinking_level_map FROM model_backends WHERE id = ?",
                )
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
                serde_json::from_str::<serde_json::Value>(&raw).unwrap()
            }
        };
        assert_0059_migrated_maps(
            &load_json("t-mixed").await,
            &load_json("t-off-enabled").await,
            &load_json("t-clean").await,
            &load_json("t-empty").await,
        );
        let remaining_legacy: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM model_backends WHERE EXISTS (\
                SELECT 1 FROM json_each(thinking_level_map) AS je \
                WHERE json_extract(je.value, '$.control.type') IN ('disabled', 'enabled', 'budget')\
             )",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(remaining_legacy, 0);

        // Idempotent fast-path re-run: already at 0059 and direct SQL re-execution matches 0 rows.
        migrate_sqlite(&pool, None)
            .await
            .expect("idempotent re-run at 0059");
        let rerun = sqlx::query(include_str!(
            "../migrations/sqlite/0059_simplify_thinking_level_map.sql"
        ))
        .execute(&pool)
        .await
        .expect("re-executing 0059 SQL must be a no-op fast path");
        assert_eq!(rerun.rows_affected(), 0);
        assert_0059_migrated_maps(
            &load_json("t-mixed").await,
            &load_json("t-off-enabled").await,
            &load_json("t-clean").await,
            &load_json("t-empty").await,
        );
    }

    #[tokio::test]
    async fn postgres_0059_simplifies_thinking_level_map_when_configured() {
        let Some(url) = std::env::var("DB_URL")
            .ok()
            .or_else(|| std::env::var("DATABASE_URL").ok())
        else {
            return;
        };
        let isolated = crate::test_support::IsolatedPostgresSchema::connect_through(
            &url,
            "stravia_0059_test",
            58,
            2,
        )
        .await
        .expect("connect isolated 0059 migration test schema");
        let scenario_pool = isolated.pool.clone();
        let result = tokio::spawn(async move {
            let pool = scenario_pool;

            sqlx::query(
                "INSERT INTO providers (id, name, protocol, base_url, api_key) \
                 VALUES ('p-59', 'Provider 59', 'anthropic-messages', 'https://example.invalid', '')",
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO models (id, model_id, balance, purpose) \
                 VALUES ('r-59', 'route-59', 'traffic_equalization', 'inference')",
            )
            .execute(&pool)
            .await
            .unwrap();
            let (mixed, off_enabled, clean) = legacy_0059_fixture_maps();
            for (id, model, map_json) in [
                ("t-mixed", "claude-legacy", mixed.clone()),
                ("t-off-enabled", "toggle-edge", off_enabled.clone()),
                ("t-clean", "already-clean", clean.clone()),
                ("t-empty", "empty-map", serde_json::json!([])),
            ] {
                sqlx::query(
                    "INSERT INTO model_backends (id, model_id, provider_id, model, priority, thinking_level_map) \
                     VALUES ($1, 'r-59', 'p-59', $2, 0, $3)",
                )
                .bind(id)
                .bind(model)
                .bind(sqlx::types::Json(&map_json))
                .execute(&pool)
                .await
                .unwrap();
            }
            let mut tx = pool.begin().await.unwrap();
            for i in 0..500 {
                sqlx::query(
                    "INSERT INTO model_backends (id, model_id, provider_id, model, priority, thinking_level_map) \
                     VALUES ($1, 'r-59', 'p-59', $2, 0, $3)",
                )
                .bind(format!("t-bulk-legacy-{i}"))
                .bind(format!("bulk-legacy-{i}"))
                .bind(sqlx::types::Json(&mixed))
                .execute(&mut *tx)
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO model_backends (id, model_id, provider_id, model, priority, thinking_level_map) \
                     VALUES ($1, 'r-59', 'p-59', $2, 0, $3)",
                )
                .bind(format!("t-bulk-clean-{i}"))
                .bind(format!("bulk-clean-{i}"))
                .bind(sqlx::types::Json(&clean))
                .execute(&mut *tx)
                .await
                .unwrap();
            }
            tx.commit().await.unwrap();

            migrate_postgres(&pool, None)
                .await
                .expect("upgrade Postgres 0058 -> 0059");

            let rerun = sqlx::query(include_str!(
                "../migrations/postgres/0059_simplify_thinking_level_map.sql"
            ))
            .execute(&pool)
            .await
            .expect("re-executing Postgres 0059 SQL must be a no-op fast path");
            assert_eq!(rerun.rows_affected(), 0);

            let load_json = |id: &'static str| {
                let pool = pool.clone();
                async move {
                    let row: sqlx::types::Json<serde_json::Value> = sqlx::query_scalar(
                        "SELECT thinking_level_map FROM model_backends WHERE id = $1",
                    )
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                    row.0
                }
            };
            assert_0059_migrated_maps(
                &load_json("t-mixed").await,
                &load_json("t-off-enabled").await,
                &load_json("t-clean").await,
                &load_json("t-empty").await,
            );
            let remaining_legacy: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM model_backends WHERE EXISTS (\
                    SELECT 1 FROM jsonb_array_elements(thinking_level_map) AS elem \
                    WHERE elem -> 'control' ->> 'type' IN ('disabled', 'enabled', 'budget')\
                 )",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(remaining_legacy, 0);

            migrate_postgres(&pool, None)
                .await
                .expect("idempotent Postgres re-run at 0059");
            assert_0059_migrated_maps(
                &load_json("t-mixed").await,
                &load_json("t-off-enabled").await,
                &load_json("t-clean").await,
                &load_json("t-empty").await,
            );
        })
        .await;
        isolated
            .close()
            .await
            .expect("drop isolated 0059 migration test schema");
        if let Err(error) = result {
            if error.is_panic() {
                std::panic::resume_unwind(error.into_panic());
            }
            panic!("0059 Postgres migration test panicked: {error}");
        }
    }

    #[tokio::test]
    async fn sqlite_incremental_upgrades_from_v45_v52_and_v57_skip_full_fk_audit_and_historical_phases()
     {
        let prefix = |version| {
            Migrator::with_migrations(
                SQLITE_MIGRATOR
                    .iter()
                    .filter(|migration| migration.version <= version)
                    .cloned()
                    .collect(),
            )
        };
        for (from, to) in [(45, 48), (52, 59), (57, 59)] {
            let directory = tempfile::tempdir().unwrap();
            let pool = sqlite_file_pool_through(directory.path(), from).await;
            // 既有无关孤儿会被全库 PRAGMA foreign_key_check 拒绝；白名单增量升级必须跳过全库扫描。
            sqlx::raw_sql(
                "PRAGMA foreign_keys=OFF;
                 INSERT INTO provider_models(provider_id,model_id,source_kind,presence,metadata_json)
                 VALUES ('missing-provider','orphan','manual','present','{}');
                 PRAGMA foreign_keys=ON;",
            )
            .execute(&pool)
            .await
            .unwrap();

            let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let observed = events.clone();
            crate::startup_progress::observe_startup(
                move |event| observed.lock().unwrap().push(event.phase),
                super::run_sqlite_migrator(&pool, &prefix(to), None),
            )
            .await
            .expect("whitelisted incremental upgrades must skip full-database foreign key audits");

            let fk: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(fk, 1);
            let error = sqlx::query(
                "INSERT INTO provider_models(provider_id,model_id,source_kind,presence,metadata_json)
                 VALUES ('missing-provider','new-orphan','manual','present','{}')",
            )
            .execute(&pool)
            .await
            .expect_err("foreign key enforcement must remain active");
            assert!(
                error
                    .as_database_error()
                    .unwrap()
                    .is_foreign_key_violation()
            );

            if from == 57 {
                let phases = events.lock().unwrap();
                for historical in [
                    "history_schema",
                    "history_data",
                    "debug_manifests",
                    "observation_schema",
                    "observation_data",
                    "model_pinning",
                    "content_store",
                    "retention_data",
                    "credential_expiry",
                    "credential_cleanup",
                ] {
                    assert!(
                        !phases.contains(&historical),
                        "v57->v59 must not emit historical phase {historical:?}: {phases:?}"
                    );
                }
            }
            pool.close().await;
        }
    }

    // 单步性能预算只覆盖目标迁移；后续重建和数据转换仍由各用例升级到最新版验证。
    async fn assert_sqlite_single_step(pool: &sqlx::SqlitePool, version: i64) {
        let current = || {
            sqlx::query_scalar::<_, i64>("SELECT MAX(version) FROM _sqlx_migrations WHERE success")
                .fetch_one(pool)
        };
        assert_eq!(current().await.unwrap(), version - 1);
        let started = std::time::Instant::now();
        super::migrate_sqlite_through(pool, Some(version))
            .await
            .expect("upgrade SQLite by one migration");
        let elapsed = started.elapsed();
        assert!(
            elapsed.as_secs() < 5,
            "{version:04} upgrade unexpectedly slow: {elapsed:?}"
        );
        assert_eq!(current().await.unwrap(), version);
        let fk: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(fk, 1);
        super::migrate_sqlite_through(pool, Some(version))
            .await
            .expect("idempotent re-run at the target version");
        eprintln!("SQLite {version:04} single-step upgrade: {elapsed:?}");
    }

    #[tokio::test]
    async fn sqlite_0061_adds_target_config_mode_preserves_divergence_and_fk_on() {
        let directory = tempfile::tempdir().unwrap();
        let migration_61 = super::SQLITE_MIGRATOR
            .iter()
            .find(|migration| migration.version == 61)
            .expect("0061 SQLite migration");
        assert!(
            super::sqlite_migration_keeps_foreign_keys(migration_61),
            "0061 must keep SQLite PRAGMA foreign_keys = ON"
        );
        let pool = sqlite_file_pool_through(directory.path(), 60).await;

        for pid in ["p1", "p2", "p3", "p4"] {
            sqlx::query(
                "INSERT INTO providers (id, name, protocol, base_url, api_key) \
                 VALUES (?, ?, 'anthropic-messages', 'https://example.invalid', '')",
            )
            .bind(pid)
            .bind(pid)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query("INSERT INTO models (id, model_id, balance) VALUES ('r-61', 'route-61', 'traffic_equalization')")
            .execute(&pool)
            .await
            .unwrap();

        // 1) 同配置组（一致 300s）：全部保持 shared
        for (id, pid) in [("same-1", "p1"), ("same-2", "p2")] {
            sqlx::query(
                "INSERT INTO model_backends (id, model_id, provider_id, model, enabled, priority, first_token_timeout_ms) \
                 VALUES (?, 'r-61', ?, 'model-same', 1, 10, 300000)",
            )
            .bind(id)
            .bind(pid)
            .execute(&pool)
            .await
            .unwrap();
        }
        // 2) 3v1 分歧组：3 个 300s 保持 shared，1 个 60s 标为 custom
        for (id, pid, timeout) in [
            ("maj-1", "p1", 300_000_i64),
            ("maj-2", "p2", 300_000_i64),
            ("maj-3", "p3", 300_000_i64),
            ("maj-outlier", "p4", 60_000_i64),
        ] {
            sqlx::query(
                "INSERT INTO model_backends (id, model_id, provider_id, model, enabled, priority, first_token_timeout_ms) \
                 VALUES (?, 'r-61', ?, 'model-majority', 1, 5, ?)",
            )
            .bind(id)
            .bind(pid)
            .bind(timeout)
            .execute(&pool)
            .await
            .unwrap();
        }
        // 3) 1v1 平局分歧组：两者均标为 custom，避免猜测覆盖
        for (id, pid, timeout) in [("tie-1", "p1", 120_000_i64), ("tie-2", "p2", 90_000_i64)] {
            sqlx::query(
                "INSERT INTO model_backends (id, model_id, provider_id, model, enabled, priority, first_token_timeout_ms) \
                 VALUES (?, 'r-61', ?, 'model-tie', 1, 0, ?)",
            )
            .bind(id)
            .bind(pid)
            .bind(timeout)
            .execute(&pool)
            .await
            .unwrap();
        }

        assert_sqlite_single_step(&pool, 61).await;
        migrate_sqlite(&pool, None)
            .await
            .expect("upgrade 0061 to latest");

        let fk: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(fk, 1);

        let mode_of = |id: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, String>(
                    "SELECT config_mode FROM model_backends WHERE id = ?",
                )
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };
        assert_eq!(mode_of("same-1").await, "shared");
        assert_eq!(mode_of("same-2").await, "shared");
        assert_eq!(mode_of("maj-1").await, "shared");
        assert_eq!(mode_of("maj-2").await, "shared");
        assert_eq!(mode_of("maj-3").await, "shared");
        assert_eq!(mode_of("maj-outlier").await, "custom");
        assert_eq!(mode_of("tie-1").await, "custom");
        assert_eq!(mode_of("tie-2").await, "custom");

        // 契约触发器与 CHECK 拒绝非法 config_mode
        assert!(
            sqlx::query("UPDATE model_backends SET config_mode = 'invalid' WHERE id = 'same-1'",)
                .execute(&pool)
                .await
                .is_err()
        );
        // 幂等再执行
        migrate_sqlite(&pool, None)
            .await
            .expect("idempotent re-run after 0061 upgrade to latest");
        pool.close().await;
    }

    #[tokio::test]
    async fn postgres_0061_adds_target_config_mode_when_configured() {
        let Some(url) = std::env::var("DB_URL")
            .ok()
            .or_else(|| std::env::var("DATABASE_URL").ok())
        else {
            return;
        };
        let isolated = crate::test_support::IsolatedPostgresSchema::connect_through(
            &url,
            "stravia_0061_test",
            60,
            2,
        )
        .await
        .expect("connect isolated 0061 migration test schema");
        let scenario_pool = isolated.pool.clone();
        let result = tokio::spawn(async move {
            let pool = scenario_pool;

            for pid in ["p1", "p2", "p3", "p4"] {
                sqlx::query(
                    "INSERT INTO providers (id, name, protocol, base_url, api_key) \
                     VALUES ($1, $2, 'anthropic-messages', 'https://example.invalid', '')",
                )
                .bind(pid)
                .bind(pid)
                .execute(&pool)
                .await
                .unwrap();
            }
            sqlx::query(
                "INSERT INTO models (id, model_id, balance) VALUES ('r-61', 'route-61', 'traffic_equalization')",
            )
            .execute(&pool)
            .await
            .unwrap();

            for (id, pid, model, prio, timeout) in [
                ("same-1", "p1", "model-same", 10, 300_000_i64),
                ("same-2", "p2", "model-same", 10, 300_000_i64),
                ("maj-1", "p1", "model-majority", 5, 300_000_i64),
                ("maj-2", "p2", "model-majority", 5, 300_000_i64),
                ("maj-3", "p3", "model-majority", 5, 300_000_i64),
                ("maj-outlier", "p4", "model-majority", 5, 60_000_i64),
                ("tie-1", "p1", "model-tie", 0, 120_000_i64),
                ("tie-2", "p2", "model-tie", 0, 90_000_i64),
            ] {
                sqlx::query(
                    "INSERT INTO model_backends (id, model_id, provider_id, model, enabled, priority, first_token_timeout_ms) \
                     VALUES ($1, 'r-61', $2, $3, true, $4, $5)",
                )
                .bind(id)
                .bind(pid)
                .bind(model)
                .bind(prio)
                .bind(timeout)
                .execute(&pool)
                .await
                .unwrap();
            }

            migrate_postgres(&pool, None)
                .await
                .expect("upgrade Postgres 0060 -> 0061");

            for (id, expected) in [
                ("same-1", "shared"),
                ("same-2", "shared"),
                ("maj-1", "shared"),
                ("maj-2", "shared"),
                ("maj-3", "shared"),
                ("maj-outlier", "custom"),
                ("tie-1", "custom"),
                ("tie-2", "custom"),
            ] {
                let actual: String = sqlx::query_scalar(
                    "SELECT config_mode FROM model_backends WHERE id = $1",
                )
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!(actual, expected, "unexpected config_mode for {id}");
            }

            assert!(
                sqlx::query(
                    "UPDATE model_backends SET config_mode = 'invalid' WHERE id = 'same-1'",
                )
                .execute(&pool)
                .await
                .is_err()
            );
            migrate_postgres(&pool, None)
                .await
                .expect("idempotent Postgres re-run at 0061");
        })
        .await;
        isolated
            .close()
            .await
            .expect("drop isolated 0061 migration test schema");
        if let Err(error) = result {
            if error.is_panic() {
                std::panic::resume_unwind(error.into_panic());
            }
            panic!("0061 Postgres migration test panicked: {error}");
        }
    }

    #[tokio::test]
    async fn sqlite_0063_adds_observation_delivered_markers_and_keeps_fk_on() {
        let directory = tempfile::tempdir().unwrap();
        let pool = sqlite_file_pool_through(directory.path(), 62).await;
        let migration_63 = super::SQLITE_MIGRATOR
            .iter()
            .find(|migration| migration.version == 63)
            .expect("0063 SQLite migration");
        assert!(
            super::sqlite_migration_keeps_foreign_keys(migration_63),
            "0063 must keep SQLite PRAGMA foreign_keys = ON"
        );

        assert_sqlite_single_step(&pool, 63).await;
        migrate_sqlite(&pool, None)
            .await
            .expect("upgrade 0063 to latest");

        let fk: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(fk, 1);

        // Verify foreign key cascade on run/interaction deletion.
        sqlx::query(
            "INSERT INTO interaction_observations (id, principal, root_id, root_run_id, first_route_id, status, started_at, last_active_at) \
             VALUES ('int-63', 'owner', 'int-63', 'run-63', 'route-63', 'completed', 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO inference_run_observations (id, interaction_id, ingress_protocol, route_id, status, debug_enabled, started_at, last_active_at) \
             VALUES ('run-63', 'int-63', 'chat_completions', 'route-63', 'completed', 0, 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO observation_delivered_markers (principal, marker_reference, run_id, interaction_id, expires_at) \
             VALUES ('owner', 'abcdefghijklmnopqrstuvwxyzab', 'run-63', 'int-63', 100)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("DELETE FROM inference_run_observations WHERE id = 'run-63'")
            .execute(&pool)
            .await
            .unwrap();
        let remaining: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM observation_delivered_markers WHERE run_id = 'run-63'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(remaining, 0);

        migrate_sqlite(&pool, None)
            .await
            .expect("idempotent re-run after 0063 upgrade to latest");
        pool.close().await;
    }

    #[tokio::test]
    async fn sqlite_remove_local_web_search_0064() {
        let migration_64 = super::SQLITE_MIGRATOR
            .iter()
            .find(|migration| migration.version == 64)
            .expect("0064 SQLite migration");
        assert!(
            super::sqlite_migration_keeps_foreign_keys(migration_64),
            "0064 must keep SQLite PRAGMA foreign_keys = ON"
        );

        let local_pool = sqlite_pool().await;
        let prefix = Migrator::with_migrations(
            SQLITE_MIGRATOR
                .iter()
                .filter(|m| m.version <= 63)
                .cloned()
                .collect(),
        );
        super::run_sqlite_migrator(&local_pool, &prefix, None)
            .await
            .unwrap();
        sqlx::query("INSERT INTO settings(name, value) VALUES ('web_search_config', ?)")
            .bind(r#"{"revision":4,"enabled":true,"backend":{"kind":"local","model_id":"m1"},"max_turns":12,"total_time_seconds":600,"updated_at":"2026-08-11T00:00:00Z"}"#)
            .execute(&local_pool)
            .await
            .unwrap();
        migrate_sqlite(&local_pool, None).await.unwrap();
        let raw: String =
            sqlx::query_scalar("SELECT value FROM settings WHERE name='web_search_config'")
                .fetch_one(&local_pool)
                .await
                .unwrap();
        let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(json["enabled"], false);
        assert!(json["backend"].is_null());
        assert!(json.get("max_turns").is_none());
        assert!(json.get("total_time_seconds").is_none());
        let parsed: stravia_web_search::WebSearchConfig = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed.revision, 4);
        assert!(!parsed.enabled);
        assert_eq!(parsed.backend, None);

        let external_pool = sqlite_pool().await;
        super::run_sqlite_migrator(&external_pool, &prefix, None)
            .await
            .unwrap();
        sqlx::query("INSERT INTO settings(name, value) VALUES ('web_search_config', ?)")
            .bind(r#"{"revision":9,"enabled":true,"backend":{"kind":"external","route_id":"ext-search"},"max_turns":10,"total_time_seconds":300,"updated_at":"2026-08-11T00:00:00Z"}"#)
            .execute(&external_pool)
            .await
            .unwrap();
        migrate_sqlite(&external_pool, None).await.unwrap();
        let raw: String =
            sqlx::query_scalar("SELECT value FROM settings WHERE name='web_search_config'")
                .fetch_one(&external_pool)
                .await
                .unwrap();
        let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(json["enabled"], true);
        assert_eq!(json["backend"]["kind"], "external");
        assert_eq!(json["backend"]["route_id"], "ext-search");
        assert!(json.get("max_turns").is_none());
        assert!(json.get("total_time_seconds").is_none());
        let parsed: stravia_web_search::WebSearchConfig = serde_json::from_str(&raw).unwrap();
        assert!(parsed.enabled);
        assert_eq!(
            parsed.backend,
            Some(stravia_web_search::WebSearchBackendDraft::External {
                route_id: Some("ext-search".into()),
            })
        );
    }

    #[tokio::test]
    async fn postgres_remove_local_web_search_0064_when_configured() {
        let Some(url) = std::env::var("DB_URL")
            .ok()
            .or_else(|| std::env::var("DATABASE_URL").ok())
        else {
            return;
        };
        let isolated = crate::test_support::IsolatedPostgresSchema::connect_through(
            &url,
            "remove_local_search",
            63,
            2,
        )
        .await
        .unwrap();
        let result = tokio::spawn({
            let pool = isolated.pool.clone();
            async move {
                sqlx::query("INSERT INTO settings(name, value) VALUES ('web_search_config', $1)")
                    .bind(r#"{"revision":4,"enabled":true,"backend":{"kind":"local","model_id":"m1"},"max_turns":12,"total_time_seconds":600,"updated_at":"2026-08-11T00:00:00Z"}"#)
                    .execute(&pool)
                    .await
                    .unwrap();
                migrate_postgres(&pool, None).await.unwrap();
                let raw: String =
                    sqlx::query_scalar("SELECT value FROM settings WHERE name='web_search_config'")
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
                assert_eq!(json["enabled"], false);
                assert!(json["backend"].is_null());
                assert!(json.get("max_turns").is_none());
                assert!(json.get("total_time_seconds").is_none());
                let parsed: stravia_web_search::WebSearchConfig =
                    serde_json::from_str(&raw).unwrap();
                assert_eq!(parsed.revision, 4);
                assert!(!parsed.enabled);
                assert_eq!(parsed.backend, None);
            }
        })
        .await;
        isolated.close().await.unwrap();
        if let Err(error) = result {
            if error.is_panic() {
                std::panic::resume_unwind(error.into_panic());
            }
            panic!("0064 Postgres migration test panicked: {error}");
        }
    }

    #[tokio::test]
    async fn sqlite_0067_media_derivative_profiles_preserves_rows_and_keeps_fk_on() {
        let directory = tempfile::tempdir().unwrap();
        let pool = sqlite_file_pool_through(directory.path(), 66).await;

        let now = chrono::Utc::now().timestamp_millis();
        let src_id = "a".repeat(64);
        let deriv_a = "b".repeat(64);
        let deriv_b = "c".repeat(64);
        for id in [&src_id, &deriv_a, &deriv_b] {
            sqlx::query(
                "INSERT INTO artifacts (id, principal, mime_type, size, backend_key, state, expires_at, created_at) VALUES (?, 'api_key:p1', 'image/jpeg', 128, ?, 'ready', ?, ?)",
            )
            .bind(id)
            .bind(id)
            .bind(now + 60_000)
            .bind(now)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO media_derivatives (principal, source_artifact_id, derivative_artifact_id, created_at) VALUES ('api_key:p1', ?, ?, ?)",
        )
        .bind(&src_id)
        .bind(&deriv_a)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();

        migrate_sqlite(&pool, None).await.unwrap();

        let fk_violations: Vec<(String, i64, String, i64)> =
            sqlx::query_as("PRAGMA foreign_key_check")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(fk_violations.is_empty(), "FK violations: {fk_violations:?}");

        let existing: (String, String) = sqlx::query_as(
            "SELECT profile_key, derivative_artifact_id FROM media_derivatives WHERE principal = 'api_key:p1' AND source_artifact_id = ?",
        )
        .bind(&src_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(existing.0, "media-understanding:v1");
        assert_eq!(existing.1, deriv_a);

        // Multiple profile_keys for the same (principal, source_artifact_id) now coexist.
        sqlx::query(
            "INSERT INTO media_derivatives (principal, source_artifact_id, profile_key, derivative_artifact_id, created_at) VALUES ('api_key:p1', ?, 'proxy-img:v1:jpeg:e1568:q80', ?, ?)",
        )
        .bind(&src_id)
        .bind(&deriv_b)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();

        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_derivatives WHERE principal = 'api_key:p1' AND source_artifact_id = ?",
        )
        .bind(&src_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 2);
        pool.close().await;
    }

    #[tokio::test]
    async fn postgres_0067_media_derivative_profiles_when_configured() {
        let Some(url) = std::env::var("DB_URL")
            .ok()
            .or_else(|| std::env::var("STRAVIA_TEST_POSTGRES_URL").ok())
            .filter(|value| !value.trim().is_empty())
        else {
            return;
        };
        let isolated = crate::test_support::IsolatedPostgresSchema::connect_through(
            &url,
            "media_derivative_profiles",
            66,
            2,
        )
        .await
        .unwrap();
        let result = tokio::spawn({
            let pool = isolated.pool.clone();
            async move {
                let now = chrono::Utc::now().timestamp_millis();
                let src_id = "a".repeat(64);
                let deriv_a = "b".repeat(64);
                let deriv_b = "c".repeat(64);
                for id in [&src_id, &deriv_a, &deriv_b] {
                    sqlx::query(
                        "INSERT INTO artifacts (id, principal, mime_type, size, backend_key, state, expires_at, created_at) VALUES ($1, 'api_key:p1', 'image/jpeg', 128, $2, 'ready', $3, $4)",
                    )
                    .bind(id)
                    .bind(id)
                    .bind(now + 60_000)
                    .bind(now)
                    .execute(&pool)
                    .await
                    .unwrap();
                }
                sqlx::query(
                    "INSERT INTO media_derivatives (principal, source_artifact_id, derivative_artifact_id, created_at) VALUES ('api_key:p1', $1, $2, $3)",
                )
                .bind(&src_id)
                .bind(&deriv_a)
                .bind(now)
                .execute(&pool)
                .await
                .unwrap();

                migrate_postgres(&pool, None).await.unwrap();

                let existing: (String, String) = sqlx::query_as(
                    "SELECT profile_key, derivative_artifact_id FROM media_derivatives WHERE principal = 'api_key:p1' AND source_artifact_id = $1",
                )
                .bind(&src_id)
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!(existing.0, "media-understanding:v1");
                assert_eq!(existing.1, deriv_a);

                sqlx::query(
                    "INSERT INTO media_derivatives (principal, source_artifact_id, profile_key, derivative_artifact_id, created_at) VALUES ('api_key:p1', $1, 'proxy-img:v1:jpeg:e1568:q80', $2, $3)",
                )
                .bind(&src_id)
                .bind(&deriv_b)
                .bind(now)
                .execute(&pool)
                .await
                .unwrap();

                let count: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM media_derivatives WHERE principal = 'api_key:p1' AND source_artifact_id = $1",
                )
                .bind(&src_id)
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!(count, 2);
            }
        })
        .await;
        isolated.close().await.unwrap();
        if let Err(error) = result {
            if error.is_panic() {
                std::panic::resume_unwind(error.into_panic());
            }
            panic!("0067 Postgres migration test panicked: {error}");
        }
    }

    #[test]
    fn sqlite_fk_policy_covers_all_embedded_migrations_and_rejects_unreviewed() {
        let latest = super::SQLITE_MIGRATOR
            .migrations
            .last()
            .expect("embedded SQLite migrations");
        assert_eq!(
            latest.version,
            super::SQLITE_FK_POLICY_AUDITED_THROUGH,
            "new SQLite migrations must be audited and reflected in SQLITE_FK_POLICY_AUDITED_THROUGH"
        );

        for migration in super::SQLITE_MIGRATOR.iter() {
            let expected_keeps_fk = !super::SQLITE_FK_REBUILD_VERSIONS.contains(&migration.version);
            assert_eq!(
                super::sqlite_migration_keeps_foreign_keys(migration),
                expected_keeps_fk,
                "unexpected FK policy for migration {}",
                migration.version
            );
        }

        let mut unreviewed = latest.clone();
        unreviewed.version = super::SQLITE_FK_POLICY_AUDITED_THROUGH + 1;
        assert!(
            !super::sqlite_migration_keeps_foreign_keys(&unreviewed),
            "versions above SQLITE_FK_POLICY_AUDITED_THROUGH must fall back to full audit"
        );

        let mut tampered = super::SQLITE_MIGRATOR
            .iter()
            .find(|migration| migration.version == 1)
            .expect("0001 SQLite migration")
            .clone();
        tampered.checksum = vec![0u8; 48].into();
        assert!(
            !super::sqlite_migration_keeps_foreign_keys(&tampered),
            "modified SQL checksum must fall back to full audit"
        );
    }

    #[tokio::test]
    async fn sqlite_v67_to_v68_backfills_api_key_availability_and_model_breakdown() {
        let pool = sqlite_pool_through(67).await;
        let now = 1_770_000_000_000_i64;
        let bucket = (now / 900_000) * 900_000;

        sqlx::query(
            "INSERT INTO interaction_observations
             (id,principal,api_key_id,api_key_name,root_id,root_run_id,first_route_id,status,started_at,last_active_at)
             VALUES ('ix-1','owner','key-1','Primary Key','ix-1','run-1','route-1','completed',?,?)",
        )
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO inference_run_observations
             (id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at,finished_at,last_event_sequence)
             VALUES ('run-1','ix-1','responses','route-1','completed',0,?,?,?,0)",
        )
        .bind(now)
        .bind(now)
        .bind(now + 100)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO model_turn_observations
             (id,run_id,interaction_id,route_id,model_display_name,api_key_id,api_key_name,status,started_at,finished_at,last_event_sequence)
             VALUES ('turn-1','run-1','ix-1','route-1','Route One','key-1','Primary Key','completed',?,?,0)",
        )
        .bind(now)
        .bind(now + 100)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO target_attempt_observations
             (id,model_turn_id,run_id,interaction_id,target_id,provider_id,provider_name,upstream_model,protocol,status,error_source,started_at,finished_at,duration_ms,last_event_sequence)
             VALUES ('att-fail','turn-1','run-1','ix-1','t1','prov-1','Prov 1','gpt-4o','openai_chat','failed','upstream',?,?,30,0),
                    ('att-ok','turn-1','run-1','ix-1','t2','prov-2','Prov 2','openai/gpt-4o','openai_chat','completed',NULL,?,?,70,1)",
        )
        .bind(now)
        .bind(now + 30)
        .bind(now + 30)
        .bind(now + 100)
        .execute(&pool)
        .await
        .unwrap();

        // v67 时 api_key 桶无终态/恢复/上游尝试计数
        let before: (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT terminal_request_count, recovered_request_count, upstream_request_count, upstream_error_count
             FROM stats_usage_buckets WHERE scope='api_key' AND identity='key-1' AND bucket_start=?",
        )
        .bind(bucket)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(before, (0, 0, 0, 0));

        super::migrate_sqlite(&pool, None)
            .await
            .expect("upgrade v67 -> latest");

        let after: (i64, i64, i64, i64, i64) = sqlx::query_as(
            "SELECT request_count, terminal_request_count, recovered_request_count, upstream_request_count, upstream_error_count
             FROM stats_usage_buckets WHERE scope='api_key' AND identity='key-1' AND bucket_start=?",
        )
        .bind(bucket)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(after, (1, 1, 1, 2, 1));

        let upstream_count: i64 = sqlx::query_scalar(
            "SELECT SUM(request_count) FROM stats_model_breakdown_buckets
             WHERE filter_scope='provider' AND model_kind='upstream' AND bucket_start=?",
        )
        .bind(bucket)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(upstream_count, 2);

        let api_key_routes: i64 = sqlx::query_scalar(
            "SELECT SUM(request_count) FROM stats_model_breakdown_buckets
             WHERE filter_scope='api_key' AND filter_id='key-1' AND model_kind='route' AND bucket_start=?",
        )
        .bind(bucket)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(api_key_routes, 1);

        pool.close().await;
    }

    #[tokio::test]
    async fn postgres_v67_to_v68_backfills_api_key_availability_and_model_breakdown_when_configured()
     {
        let Some(url) = std::env::var("DB_URL")
            .ok()
            .or_else(|| std::env::var("DATABASE_URL").ok())
        else {
            return;
        };
        let isolated =
            crate::test_support::IsolatedPostgresSchema::connect_through(&url, "stats_0068", 67, 2)
                .await
                .unwrap();
        let result = tokio::spawn({
            let pool = isolated.pool.clone();
            async move {
                let now = 1_770_000_000_000_i64;
                let bucket = (now / 900_000) * 900_000;
                sqlx::query(
                    "INSERT INTO interaction_observations
                     (id,principal,api_key_id,api_key_name,root_id,root_run_id,first_route_id,status,started_at,last_active_at)
                     VALUES ('ix-1','owner','key-1','Primary Key','ix-1','run-1','route-1','completed',$1,$2)",
                )
                .bind(now)
                .bind(now)
                .execute(&pool)
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO inference_run_observations
                     (id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at,finished_at,last_event_sequence)
                     VALUES ('run-1','ix-1','responses','route-1','completed',FALSE,$1,$2,$3,0)",
                )
                .bind(now)
                .bind(now)
                .bind(now + 100)
                .execute(&pool)
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO model_turn_observations
                     (id,run_id,interaction_id,route_id,model_display_name,api_key_id,api_key_name,status,started_at,finished_at,last_event_sequence)
                     VALUES ('turn-1','run-1','ix-1','route-1','Route One','key-1','Primary Key','completed',$1,$2,0)",
                )
                .bind(now)
                .bind(now + 100)
                .execute(&pool)
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO target_attempt_observations
                     (id,model_turn_id,run_id,interaction_id,target_id,provider_id,provider_name,upstream_model,protocol,status,error_source,started_at,finished_at,duration_ms,last_event_sequence)
                     VALUES ('att-fail','turn-1','run-1','ix-1','t1','prov-1','Prov 1','gpt-4o','openai_chat','failed','upstream',$1,$2,30,0),
                            ('att-ok','turn-1','run-1','ix-1','t2','prov-2','Prov 2','openai/gpt-4o','openai_chat','completed',NULL,$3,$4,70,1)",
                )
                .bind(now)
                .bind(now + 30)
                .bind(now + 30)
                .bind(now + 100)
                .execute(&pool)
                .await
                .unwrap();

                let before: (i64, i64, i64, i64) = sqlx::query_as(
                    "SELECT COALESCE(SUM(terminal_request_count),0)::BIGINT,
                            COALESCE(SUM(recovered_request_count),0)::BIGINT,
                            COALESCE(SUM(upstream_request_count),0)::BIGINT,
                            COALESCE(SUM(upstream_error_count),0)::BIGINT
                     FROM stats_usage_buckets WHERE scope='api_key' AND identity='key-1'",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!(before, (0, 0, 0, 0));

                migrate_postgres(&pool, None).await.unwrap();

                let after: (i64, i64, i64, i64, i64) = sqlx::query_as(
                    "SELECT COALESCE(SUM(terminal_request_count),0)::BIGINT,
                            COALESCE(SUM(recovered_request_count),0)::BIGINT,
                            COALESCE(SUM(recovery_known_request_count),0)::BIGINT,
                            COALESCE(SUM(upstream_request_count),0)::BIGINT,
                            COALESCE(SUM(upstream_error_count),0)::BIGINT
                     FROM stats_usage_buckets WHERE scope='api_key' AND identity='key-1'",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!(after, (1, 1, 1, 2, 1));

                let upstream_count: i64 = sqlx::query_scalar(
                    "SELECT COALESCE(SUM(request_count), 0)::BIGINT
                     FROM stats_model_breakdown_buckets
                     WHERE filter_scope = 'provider' AND model_kind = 'upstream' AND bucket_start = $1",
                )
                .bind(bucket)
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!(upstream_count, 2);

                let api_key_routes: i64 = sqlx::query_scalar(
                    "SELECT COALESCE(SUM(request_count), 0)::BIGINT
                     FROM stats_model_breakdown_buckets
                     WHERE filter_scope = 'api_key' AND filter_id = 'key-1' AND model_kind = 'route' AND bucket_start = $1",
                )
                .bind(bucket)
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!(api_key_routes, 1);
            }
        })
        .await;
        isolated.close().await.unwrap();
        if let Err(error) = result {
            std::panic::resume_unwind(error.into_panic());
        }
    }

    #[tokio::test]
    async fn sqlite_v68_to_v69_backfills_model_breakdown_tokens_without_double_counting_requests() {
        let pool = sqlite_pool_through(68).await;

        let now = 1_770_000_000_000_i64;
        let bucket = (now / 900_000) * 900_000;
        sqlx::query(
            "INSERT INTO interaction_observations
             (id,principal,api_key_id,api_key_name,root_id,root_run_id,first_route_id,status,started_at,last_active_at)
             VALUES ('ix-1','owner','key-1','Primary Key','ix-1','run-1','route-1','completed',?,?)",
        )
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO inference_run_observations
             (id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at,finished_at,last_event_sequence)
             VALUES ('run-1','ix-1','responses','route-1','completed',0,?,?,?,0)",
        )
        .bind(now)
        .bind(now)
        .bind(now + 100)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO model_turn_observations
             (id,run_id,interaction_id,route_id,model_display_name,api_key_id,api_key_name,status,started_at,finished_at,last_event_sequence)
             VALUES ('turn-1','run-1','ix-1','route-1','Route One','key-1','Primary Key','completed',?,?,0)",
        )
        .bind(now)
        .bind(now + 100)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO target_attempt_observations
             (id,model_turn_id,run_id,interaction_id,target_id,provider_id,provider_name,upstream_model,protocol,status,error_source,input_tokens,output_tokens,cache_read_tokens,cache_write_tokens,started_at,finished_at,duration_ms,last_event_sequence)
             VALUES ('att-fail','turn-1','run-1','ix-1','t1','prov-1','Prov 1','gpt-4o','openai_chat','failed','upstream',NULL,NULL,NULL,NULL,?,?,30,0),
                    ('att-ok','turn-1','run-1','ix-1','t2','prov-2','Prov 2','openai/gpt-4o','openai_chat','completed',NULL,300,80,100,25,?,?,70,1)",
        )
        .bind(now)
        .bind(now + 30)
        .bind(now + 30)
        .bind(now + 100)
        .execute(&pool)
        .await
        .unwrap();

        migrate_sqlite(&pool, None).await.unwrap();

        // 1. provider × upstream：request_count 保持 2（未重复累加），且 Token 精准回填（净输入 300-100=200）
        let prov_upstream: (i64, i64, i64, i64, i64) = sqlx::query_as(
            "SELECT COALESCE(SUM(request_count), 0),
                    COALESCE(SUM(input_tokens_sum), 0),
                    COALESCE(SUM(output_tokens_sum), 0),
                    COALESCE(SUM(cache_read_tokens_sum), 0),
                    COALESCE(SUM(cache_write_tokens_sum), 0)
             FROM stats_model_breakdown_buckets
             WHERE filter_scope = 'provider' AND model_kind = 'upstream' AND bucket_start = ?",
        )
        .bind(bucket)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(prov_upstream, (2, 200, 80, 100, 25));

        // 2. api_key × route：request_count 保持 1（来自 turn），Token 由新增 attempt 支路补齐
        let api_key_route: (i64, i64, i64, i64, i64) = sqlx::query_as(
            "SELECT COALESCE(SUM(request_count), 0),
                    COALESCE(SUM(input_tokens_sum), 0),
                    COALESCE(SUM(output_tokens_sum), 0),
                    COALESCE(SUM(cache_read_tokens_sum), 0),
                    COALESCE(SUM(cache_write_tokens_sum), 0)
             FROM stats_model_breakdown_buckets
             WHERE filter_scope = 'api_key' AND filter_id = 'key-1' AND model_kind = 'route' AND bucket_start = ?",
        )
        .bind(bucket)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(api_key_route, (1, 200, 80, 100, 25));

        // 3. 升级后修改 attempt Token，触发器须同步增量刷新
        sqlx::query(
            "UPDATE target_attempt_observations SET output_tokens = 120 WHERE id = 'att-ok'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let updated_output: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(output_tokens_sum), 0)
             FROM stats_model_breakdown_buckets
             WHERE filter_scope = 'api_key' AND filter_id = 'key-1' AND model_kind = 'route' AND bucket_start = ?",
        )
        .bind(bucket)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(updated_output, 120);

        pool.close().await;
    }

    #[tokio::test]
    async fn postgres_v68_to_v69_backfills_model_breakdown_tokens_when_configured() {
        let Some(url) = std::env::var("DB_URL")
            .ok()
            .or_else(|| std::env::var("DATABASE_URL").ok())
        else {
            return;
        };
        let isolated =
            crate::test_support::IsolatedPostgresSchema::connect_through(&url, "stats_0069", 68, 2)
                .await
                .unwrap();
        let result = tokio::spawn({
            let pool = isolated.pool.clone();
            async move {
                let now = 1_770_000_000_000_i64;
                let bucket = (now / 900_000) * 900_000;
                sqlx::query(
                    "INSERT INTO interaction_observations
                     (id,principal,api_key_id,api_key_name,root_id,root_run_id,first_route_id,status,started_at,last_active_at)
                     VALUES ('ix-1','owner','key-1','Primary Key','ix-1','run-1','route-1','completed',$1,$2)",
                )
                .bind(now)
                .bind(now)
                .execute(&pool)
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO inference_run_observations
                     (id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at,finished_at,last_event_sequence)
                     VALUES ('run-1','ix-1','responses','route-1','completed',FALSE,$1,$2,$3,0)",
                )
                .bind(now)
                .bind(now)
                .bind(now + 100)
                .execute(&pool)
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO model_turn_observations
                     (id,run_id,interaction_id,route_id,model_display_name,api_key_id,api_key_name,status,started_at,finished_at,last_event_sequence)
                     VALUES ('turn-1','run-1','ix-1','route-1','Route One','key-1','Primary Key','completed',$1,$2,0)",
                )
                .bind(now)
                .bind(now + 100)
                .execute(&pool)
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO target_attempt_observations
                     (id,model_turn_id,run_id,interaction_id,target_id,provider_id,provider_name,upstream_model,protocol,status,error_source,input_tokens,output_tokens,cache_read_tokens,cache_write_tokens,started_at,finished_at,duration_ms,last_event_sequence)
                     VALUES ('att-fail','turn-1','run-1','ix-1','t1','prov-1','Prov 1','gpt-4o','openai_chat','failed','upstream',NULL,NULL,NULL,NULL,$1,$2,30,0),
                            ('att-ok','turn-1','run-1','ix-1','t2','prov-2','Prov 2','openai/gpt-4o','openai_chat','completed',NULL,300,80,100,25,$3,$4,70,1)",
                )
                .bind(now)
                .bind(now + 30)
                .bind(now + 30)
                .bind(now + 100)
                .execute(&pool)
                .await
                .unwrap();

                migrate_postgres(&pool, None).await.unwrap();

                let prov_upstream: (i64, i64, i64, i64, i64) = sqlx::query_as(
                    "SELECT COALESCE(SUM(request_count), 0)::BIGINT,
                            COALESCE(SUM(input_tokens_sum), 0)::BIGINT,
                            COALESCE(SUM(output_tokens_sum), 0)::BIGINT,
                            COALESCE(SUM(cache_read_tokens_sum), 0)::BIGINT,
                            COALESCE(SUM(cache_write_tokens_sum), 0)::BIGINT
                     FROM stats_model_breakdown_buckets
                     WHERE filter_scope = 'provider' AND model_kind = 'upstream' AND bucket_start = $1",
                )
                .bind(bucket)
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!(prov_upstream, (2, 200, 80, 100, 25));

                let api_key_route: (i64, i64, i64, i64, i64) = sqlx::query_as(
                    "SELECT COALESCE(SUM(request_count), 0)::BIGINT,
                            COALESCE(SUM(input_tokens_sum), 0)::BIGINT,
                            COALESCE(SUM(output_tokens_sum), 0)::BIGINT,
                            COALESCE(SUM(cache_read_tokens_sum), 0)::BIGINT,
                            COALESCE(SUM(cache_write_tokens_sum), 0)::BIGINT
                     FROM stats_model_breakdown_buckets
                     WHERE filter_scope = 'api_key' AND filter_id = 'key-1' AND model_kind = 'route' AND bucket_start = $1",
                )
                .bind(bucket)
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!(api_key_route, (1, 200, 80, 100, 25));
            }
        })
        .await;
        isolated.close().await.unwrap();
        if let Err(error) = result {
            std::panic::resume_unwind(error.into_panic());
        }
    }

    const LEGACY_WORKER_ROUTES: &str = "
        INSERT INTO models(id, model_id, purpose) VALUES
            ('chat','Chat','inference'), ('image','Image','image_generation'),
            ('search','Search','web_search'), ('tts','Speech','audio_speech'),
            ('stt','Transcript','audio_transcription'), ('legacy','Legacy',NULL);
        INSERT INTO workers(id, deployment_mode, name, admin_state, created_at, updated_at)
            VALUES ('w','remote','Worker','active',1,1);
        INSERT INTO model_backends(id, model_id, backend_kind, worker_id, worker_engine_id, model)
            VALUES ('audio','stt','worker','w','audio.cpp','whisper');
        INSERT INTO project_models(project_id, model_id) VALUES ('default','stt');
        INSERT INTO interaction_observations(id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at)
            VALUES ('i','owner','i','run','stt','completed',10,20);
        INSERT INTO inference_run_observations(id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at,finished_at)
            VALUES ('run','i','openai','stt','completed',FALSE,10,20,20);
        INSERT INTO model_turn_observations(id,run_id,interaction_id,route_id,route_purpose,project_id,status,started_at,last_event_sequence)
            VALUES ('t','run','i','stt','audio_transcription','default','completed',10,1);
        INSERT INTO target_attempt_observations(id,model_turn_id,run_id,interaction_id,target_id,backend_kind,
            worker_id,worker_name,engine_id,upstream_model,route_purpose,protocol,status,started_at,last_event_sequence,
            audio_duration_ms,billing_state,billing_usd_nanos)
            VALUES ('a','t','run','i','audio','worker','w','Worker','audio.cpp','whisper','audio_transcription',
                'worker','completed',10,2,4500,'charged',37);";
    const TEXT_WORKER_ROUTES: &str = "
        INSERT INTO models(id,model_id,purpose) VALUES ('e','Embed','embedding'), ('r','Rank','rerank');
        INSERT INTO worker_text_route_spaces(route_id,space_id) VALUES ('e','space-e'),('r','space-r');
        INSERT INTO model_turn_observations(id,run_id,interaction_id,route_id,route_purpose,status,started_at,last_event_sequence)
            SELECT id,'run','i',id,purpose,'completed',12,3 FROM models WHERE id IN ('e','r');
        INSERT INTO target_attempt_observations(id,model_turn_id,run_id,interaction_id,target_id,backend_kind,
            worker_id,worker_name,engine_id,upstream_model,route_purpose,protocol,status,started_at,last_event_sequence,input_tokens)
            SELECT id,id,'run','i',id,'worker','w','Worker','llama.cpp',model_id,purpose,'worker','completed',12,4,11
            FROM models WHERE id IN ('e','r');";

    macro_rules! text_route_upgrade_fixture {
        ($name:ident, $pool:ty, $migrate:ident) => {
            async fn $name(pool: &$pool) -> anyhow::Result<()> {
                sqlx::raw_sql(LEGACY_WORKER_ROUTES).execute(pool).await?;
                // 在结构切换后制造冲突；整个迁移和账本记录必须一起回滚。
                sqlx::query("CREATE TABLE worker_text_route_spaces (unrelated INTEGER)")
                    .execute(pool).await?;
                assert!($migrate(pool, None).await.is_err());
                assert_eq!(sqlx::query_scalar::<_, i64>("SELECT MAX(version) FROM _sqlx_migrations")
                    .fetch_one(pool).await?, 108);
                assert!(sqlx::query("UPDATE models SET purpose='embedding' WHERE id='chat'")
                    .execute(pool).await.is_err());
                sqlx::query("DROP TABLE worker_text_route_spaces").execute(pool).await?;

                let progress = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
                let observed = progress.clone();
                crate::startup_progress::observe_startup(
                    move |event| observed.lock().unwrap().push(event),
                    $migrate(pool, None),
                ).await?;
                for phase in ["migration_validate", "schema_migrations", "migration_verify"] {
                    assert!(progress.lock().unwrap().iter().any(|e| e.phase == phase && e.total.is_none()));
                }
                let purposes: Vec<Option<String>> = sqlx::query_scalar("SELECT purpose FROM models ORDER BY id")
                    .fetch_all(pool).await?;
                assert_eq!(purposes, [Some("inference".into()), Some("image_generation".into()), None,
                    Some("web_search".into()), Some("audio_transcription".into()), Some("audio_speech".into())]);
                let audio: String = sqlx::query_scalar("SELECT b.model FROM model_backends b
                    JOIN project_models p ON p.model_id=b.model_id AND p.project_id='default'
                    JOIN model_turn_observations t ON t.route_id=p.model_id AND t.route_purpose='audio_transcription'
                    JOIN target_attempt_observations a ON a.model_turn_id=t.id AND a.target_id=b.id
                    WHERE a.route_purpose=t.route_purpose AND a.worker_id=b.worker_id AND a.engine_id=b.worker_engine_id")
                    .fetch_one(pool).await?;
                assert_eq!(audio, "whisper");
                assert!(sqlx::query("DELETE FROM workers WHERE id='w'").execute(pool).await.is_err());
                sqlx::raw_sql(TEXT_WORKER_ROUTES).execute(pool).await?;
                $migrate(pool, None).await?;
                let spaces: Vec<(String, String)> = sqlx::query_as("SELECT a.route_purpose,s.space_id
                    FROM worker_text_route_spaces s JOIN models m ON s.route_id=m.id
                    JOIN model_turn_observations t ON t.route_id=m.id AND t.route_purpose=m.purpose
                    JOIN target_attempt_observations a ON a.model_turn_id=t.id AND a.route_purpose=t.route_purpose
                    ORDER BY m.id").fetch_all(pool).await?;
                assert_eq!(spaces, [("embedding".into(),"space-e".into()), ("rerank".into(),"space-r".into())]);
                let usage: (i64, i64, i64, i64) = sqlx::query_as("SELECT input_tokens_sum, audio_duration_ms_sum,
                    tps_excluded_attempt_count, billing_usd_unconverted_nanos FROM stats_usage_buckets
                    WHERE scope='worker' AND identity='w'").fetch_one(pool).await?;
                assert_eq!(usage, (22, 4500, 3, 37));
                for invalid in [
                    "UPDATE models SET purpose='unknown' WHERE id='e'",
                    "UPDATE model_turn_observations SET route_purpose='unknown' WHERE id='e'",
                    "UPDATE target_attempt_observations SET route_purpose='unknown' WHERE id='r'",
                    "INSERT INTO worker_text_route_spaces VALUES ('missing','space')",
                    "INSERT INTO worker_text_route_spaces VALUES ('e','other')",
                    "UPDATE worker_text_route_spaces SET space_id='   ' WHERE route_id='e'",
                ] {
                    assert!(sqlx::query(invalid).execute(pool).await.is_err(), "{invalid}");
                }
                sqlx::query("DELETE FROM models WHERE id='e'").execute(pool).await?;
                assert_eq!(sqlx::query_scalar::<_, String>("SELECT route_id FROM worker_text_route_spaces")
                    .fetch_all(pool).await?, ["r"]);
                Ok(())
            }
        };
    }
    text_route_upgrade_fixture!(sqlite_text_routes, sqlx::SqlitePool, migrate_sqlite);
    text_route_upgrade_fixture!(postgres_text_routes, sqlx::PgPool, migrate_postgres);

    #[tokio::test]
    async fn sqlite_worker_text_route_upgrade_recovers_and_preserves_usage() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let pool = sqlite_file_pool_through(dir.path(), 108).await;
        sqlite_text_routes(&pool).await?;
        assert!(
            sqlx::query("PRAGMA foreign_key_check")
                .fetch_optional(&pool)
                .await?
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn postgres_worker_text_route_upgrade_recovers_and_preserves_usage() -> anyhow::Result<()>
    {
        let Some(url) = std::env::var("STRAVIA_TEST_POSTGRES_URL")
            .ok()
            .or_else(|| std::env::var("DB_URL").ok())
        else {
            return Ok(());
        };
        let isolated = crate::test_support::IsolatedPostgresSchema::connect_through(
            &url,
            "text_routes",
            108,
            2,
        )
        .await?;
        let result = tokio::spawn({
            let pool = isolated.pool.clone();
            async move { postgres_text_routes(&pool).await }
        })
        .await;
        isolated.close().await?;
        result?
    }

    #[tokio::test]
    async fn sqlite_worker_foundation_0072_constraints_stats_and_fk_integrity() {
        let migration_72 = super::SQLITE_MIGRATOR
            .iter()
            .find(|m| m.version == 72)
            .expect("0072 SQLite migration");
        assert!(
            !super::sqlite_migration_keeps_foreign_keys(migration_72),
            "0072 rebuilds models/model_backends and must run under controlled FK rebuild audit"
        );

        let dir = std::env::temp_dir().join(format!("stravia-0072-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = sqlite_file_pool_through(&dir, 71).await;

        // Seed pre-0072 data across api_keys, providers, models, model_backends,
        // observations, stats_usage_buckets, stats_usage_checkpoints, stats_model_breakdown_buckets, and api_key_spend.
        sqlx::query("INSERT INTO api_keys(id, token, name) VALUES ('k1', 'sk-test-1', 'Key 1')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO providers(id, name, protocol, base_url, api_key) VALUES ('p1', 'Provider One', 'openai', 'https://example.com', 'secret')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO models(id, model_id, purpose) VALUES ('m1', 'chat-1', 'inference')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO model_backends(id, model_id, provider_id, model) VALUES ('t1', 'm1', 'p1', 'gpt-4o')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO artifacts(id, principal, mime_type, size, backend_key, state, expires_at, created_at) VALUES ('art-src', 'user-1', 'audio/mpeg', 128, 'k-src', 'ready', 9999999, 1000), ('art-drv', 'user-1', 'text/plain; charset=utf-8', 64, 'k-drv', 'ready', 9999999, 1000)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO interaction_observations(id, principal, api_key_id, api_key_name, root_id, root_run_id, first_route_id, first_model_display_name, status, started_at, last_active_at, last_event_sequence, observation_gap) VALUES ('int1', 'owner', 'k1', 'Key 1', 'int1', 'run1', 'chat-1', 'Chat 1', 'completed', 900000, 902000, 1, 0)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO inference_run_observations(id, interaction_id, ingress_protocol, route_id, request_model, model_display_name, status, rejected_before_target, debug_enabled, started_at, last_active_at, finished_at, last_event_sequence) VALUES ('run1', 'int1', 'openai', 'chat-1', 'chat-1', 'Chat 1', 'completed', 0, 0, 900000, 902000, 902000, 1)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO model_turn_observations(id, run_id, interaction_id, route_id, model_display_name, api_key_id, api_key_name, status, started_at, finished_at, last_event_sequence) VALUES ('turn1', 'run1', 'int1', 'chat-1', 'Chat 1', 'k1', 'Key 1', 'completed', 900000, 902000, 1)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO target_attempt_observations(id, model_turn_id, run_id, interaction_id, target_id, provider_id, provider_name, upstream_model, protocol, status, started_at, finished_at, duration_ms, output_tokens, last_event_sequence, billing_state, billing_usd_nanos) VALUES ('att1', 'turn1', 'run1', 'int1', 't1', 'p1', 'Provider One', 'gpt-4o', 'openai', 'completed', 900000, 902000, 2000, 200, 1, 'charged', 5000)")
            .execute(&pool)
            .await
            .unwrap();

        let pre_provider_ok: i64 = sqlx::query_scalar(
            "SELECT successful_attempt_count FROM stats_usage_buckets WHERE scope='provider' AND identity='p1' AND bucket_start=900000",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(pre_provider_ok, 1);

        // Verify mid-migration failure rolls back atomically via real migrate_sqlite, then recovers cleanly.
        sqlx::query("CREATE TABLE audio_transcript_derivatives (dummy INTEGER)")
            .execute(&pool)
            .await
            .unwrap();
        assert!(migrate_sqlite(&pool, None).await.is_err());
        let partial_workers: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('workers', 'target_attempt_observations_new')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(partial_workers, 0);
        let applied_72: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM _sqlx_migrations WHERE version = 72 AND success = 1",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(applied_72, 0);
        sqlx::query("DROP TABLE audio_transcript_derivatives")
            .execute(&pool)
            .await
            .unwrap();

        let progress = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = progress.clone();
        crate::startup_progress::observe_startup(
            move |event| observed.lock().unwrap().push(event),
            migrate_sqlite(&pool, None),
        )
        .await
        .unwrap();
        // Idempotent rerun must succeed cleanly without touching existing buckets.
        migrate_sqlite(&pool, None).await.unwrap();
        {
            let events = progress.lock().unwrap();
            assert!(
                events
                    .iter()
                    .any(|e| e.phase == "schema_migrations" && e.total.is_none())
            );
            assert!(
                events
                    .iter()
                    .any(|e| e.phase == "migration_verify" && e.total.is_none())
            );
        }

        // Verify foreign_key_check is clean and FK pragma remains enabled.
        let fk_violations: Vec<(String, i64, String, i64)> =
            sqlx::query_as("PRAGMA foreign_key_check")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(
            fk_violations.is_empty(),
            "unexpected FK violations: {fk_violations:?}"
        );
        let fk_enabled: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(fk_enabled, 1);

        // Pre-0072 bucket totals, model breakdown, and api_key_spend remain intact without backfill drift.
        let post_provider_ok: i64 = sqlx::query_scalar(
            "SELECT successful_attempt_count FROM stats_usage_buckets WHERE scope='provider' AND identity='p1' AND bucket_start=900000",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(post_provider_ok, 1);
        let post_pre_breakdown: i64 = sqlx::query_scalar(
            "SELECT request_count FROM stats_model_breakdown_buckets WHERE filter_scope='provider' AND filter_id='p1' AND model_kind='upstream' AND provider_id='p1' AND model_key='gpt-4o' AND bucket_start=900000",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(post_pre_breakdown, 1);
        let pre_spend: i64 = sqlx::query_scalar(
            "SELECT spent_usd_unconverted_nanos FROM api_key_spend WHERE api_key_id='k1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(pre_spend, 5000);

        // Verify 5-state models.purpose CHECK + invalid value rejection.
        sqlx::query("INSERT INTO models(id, model_id, purpose) VALUES ('m-tts', 'tts-1', 'audio_speech'), ('m-stt', 'stt-1', 'audio_transcription')")
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            sqlx::query("INSERT INTO models(id, model_id, purpose) VALUES ('m-bad', 'bad-1', 'invalid_purpose')")
                .execute(&pool)
                .await
                .is_err()
        );

        // Verify workers singleton sidecar & admin_state CHECK.
        sqlx::query("INSERT INTO workers(id, deployment_mode, name, admin_state, created_at, updated_at) VALUES ('w-sidecar', 'managed_sidecar', 'Local Sidecar', 'active', 1000, 1000), ('w-remote', 'remote', 'GPU Worker', 'pending', 1000, 1000)")
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            sqlx::query("INSERT INTO workers(id, deployment_mode, name, admin_state, created_at, updated_at) VALUES ('w-sidecar-2', 'managed_sidecar', 'Dup Sidecar', 'active', 1000, 1000)")
                .execute(&pool)
                .await
                .is_err()
        );
        assert!(
            sqlx::query("INSERT INTO workers(id, deployment_mode, name, admin_state, created_at, updated_at) VALUES ('w-bad', 'remote', 'Bad', 'unknown_state', 1000, 1000)")
                .execute(&pool)
                .await
                .is_err()
        );

        // Verify worker_credentials active uniqueness & retiring requires expires_at.
        sqlx::query("INSERT INTO worker_credentials(key_id, worker_id, secret_hash, status, expires_at, created_at) VALUES ('k-act', 'w-remote', 'hash1', 'active', NULL, 1000), ('k-ret', 'w-remote', 'hash2', 'retiring', 2000, 1000)")
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            sqlx::query("INSERT INTO worker_credentials(key_id, worker_id, secret_hash, status, expires_at, created_at) VALUES ('k-act2', 'w-remote', 'hash3', 'active', NULL, 1000)")
                .execute(&pool)
                .await
                .is_err()
        );
        assert!(
            sqlx::query("INSERT INTO worker_credentials(key_id, worker_id, secret_hash, status, expires_at, created_at) VALUES ('k-ret-bad', 'w-remote', 'hash4', 'retiring', NULL, 1000)")
                .execute(&pool)
                .await
                .is_err()
        );

        // Verify worker_enrollment_tokens consumed_at / revoked_at mutex.
        sqlx::query("INSERT INTO worker_enrollment_tokens(token_hash, worker_id, expires_at, consumed_at, revoked_at, created_at) VALUES ('enr-ok', 'w-remote', 5000, 1500, NULL, 1000)")
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            sqlx::query("INSERT INTO worker_enrollment_tokens(token_hash, worker_id, expires_at, consumed_at, revoked_at, created_at) VALUES ('enr-bad', 'w-remote', 5000, 1500, 1600, 1000)")
                .execute(&pool)
                .await
                .is_err()
        );

        // Verify worker_models read-only/selection_policy CHECK.
        sqlx::query("INSERT INTO worker_models(worker_id, engine_id, model_id, install_state, capabilities_json, source_meta_json, disk_bytes, last_reported_at, selection_policy, updated_at) VALUES ('w-remote', 'kokoro', 'af_heart', 'ready', '{}', '{}', 1024, 1000, 'auto', 1000)")
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            sqlx::query("INSERT INTO worker_models(worker_id, engine_id, model_id, install_state, capabilities_json, source_meta_json, disk_bytes, last_reported_at, selection_policy, updated_at) VALUES ('w-remote', 'kokoro', 'bad', 'ready', '{}', '{}', 0, 1000, 'force_enabled', 1000)")
                .execute(&pool)
                .await
                .is_err()
        );

        // Verify worker_transfer_grants download/upload mutex & source_kind mutex.
        sqlx::query("INSERT INTO worker_transfer_grants(token_hash, direction, worker_id, task_id, source_kind, artifact_id, expires_at, created_at) VALUES ('g-dl-art', 'download', 'w-remote', 'task-1', 'artifact', 'art-src', 9999, 1000)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO worker_transfer_grants(token_hash, direction, worker_id, task_id, source_kind, ephemeral_key, expires_at, created_at) VALUES ('g-dl-eph', 'download', 'w-remote', 'task-2', 'ephemeral_file', 'eph-1', 9999, 1000)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO worker_transfer_grants(token_hash, direction, worker_id, task_id, principal, max_bytes, allowed_mime_prefixes_json, upload_receipt, result_artifact_id, expires_at, created_at) VALUES ('g-ul', 'upload', 'w-remote', 'task-3', 'user-1', 4096, '[\"audio/\"]', 'rcpt-1', 'art-drv', 9999, 1000)")
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            sqlx::query("INSERT INTO worker_transfer_grants(token_hash, direction, worker_id, task_id, source_kind, artifact_id, ephemeral_key, expires_at, created_at) VALUES ('g-bad', 'download', 'w-remote', 'task-4', 'artifact', 'art-src', 'eph-bad', 9999, 1000)")
                .execute(&pool)
                .await
                .is_err()
        );
        assert!(
            sqlx::query("INSERT INTO worker_transfer_grants(token_hash, direction, worker_id, task_id, expires_at, created_at) VALUES ('g-ul-bad', 'upload', 'w-remote', 'task-5', 9999, 1000)")
                .execute(&pool)
                .await
                .is_err()
        );

        // Verify worker_engine_spec_caches, worker_model_license_acceptances, worker_model_download_jobs, audio_transcript_derivatives.
        sqlx::query("INSERT INTO worker_engine_spec_caches(engine_id, engine_tag, specs_json, licenses_json, source_kind, fetched_at) VALUES ('kokoro', 'v1.0', '[]', '{}', 'github_upstream', 1000)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO worker_model_license_acceptances(model_source_key, license_id, accepted_by, accepted_at) VALUES ('hf:org/model', 'mit', 'admin', 1000)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO worker_model_download_jobs(id, worker_id, engine_id, worker_model_id, status, stage, request_spec_json, created_at, updated_at) VALUES ('dj-1', 'w-remote', 'kokoro', 'af_heart', 'running', 'downloading', '{}', 1000, 1000), ('dj-2', 'w-remote', 'kokoro', 'af_heart', 'completed', NULL, '{}', 900, 950)")
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            sqlx::query("INSERT INTO worker_model_download_jobs(id, worker_id, engine_id, worker_model_id, status, stage, request_spec_json, created_at, updated_at) VALUES ('dj-dup', 'w-remote', 'kokoro', 'af_heart', 'queued', 'preflight', '{}', 1001, 1001)")
                .execute(&pool)
                .await
                .is_err()
        );
        sqlx::query("INSERT INTO audio_transcript_derivatives(source_artifact_id, stt_route_id, params_hash, principal, derivative_artifact_id, audio_duration_ms, created_at) VALUES ('art-src', 'm-stt', 'ph1', 'user-1', 'art-drv', 4200, 1000)")
            .execute(&pool)
            .await
            .unwrap();

        // Verify model_backends worker target + RESTRICT deletion on both providers and workers.
        sqlx::query("INSERT INTO model_backends(id, model_id, backend_kind, provider_id, worker_id, worker_engine_id, model, max_queue_wait_ms) VALUES ('t-w1', 'm-tts', 'worker', NULL, 'w-remote', 'kokoro', 'af_heart', 15000)")
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            sqlx::query("INSERT INTO model_backends(id, model_id, backend_kind, provider_id, worker_id, worker_engine_id, model) VALUES ('t-bad', 'm-tts', 'worker', 'p1', 'w-remote', 'kokoro', 'af_heart')")
                .execute(&pool)
                .await
                .is_err()
        );
        assert!(
            sqlx::query("DELETE FROM providers WHERE id='p1'")
                .execute(&pool)
                .await
                .is_err(),
            "model_backends.provider_id ON DELETE RESTRICT must reject deleting referenced provider"
        );
        assert!(
            sqlx::query("DELETE FROM workers WHERE id='w-remote'")
                .execute(&pool)
                .await
                .is_err(),
            "model_backends.worker_id ON DELETE RESTRICT must reject deleting referenced worker"
        );

        // Verify target_attempt_observations mutex + worker stats + physical metrics + avg_output_tps denominator guard + api_key_spend + model breakdown.
        assert!(
            sqlx::query("INSERT INTO target_attempt_observations(id, model_turn_id, run_id, interaction_id, target_id, backend_kind, provider_id, provider_name, worker_id, worker_name, engine_id, upstream_model, protocol, status, started_at, last_event_sequence) VALUES ('att-bad', 'turn1', 'run1', 'int1', 't-w1', 'worker', 'p1', 'Provider One', 'w-remote', 'GPU Worker', 'kokoro', 'af_heart', 'worker_rpc', 'completed', 900000, 2)")
                .execute(&pool)
                .await
                .is_err()
        );
        sqlx::query("INSERT INTO interaction_observations(id, principal, api_key_id, api_key_name, root_id, root_run_id, first_route_id, first_model_display_name, status, started_at, last_active_at, last_event_sequence, observation_gap) VALUES ('int2', 'owner', 'k1', 'Key 1', 'int2', 'run2', 'tts-1', 'TTS 1', 'completed', 900000, 905000, 1, 0)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO inference_run_observations(id, interaction_id, ingress_protocol, route_id, request_model, model_display_name, status, rejected_before_target, debug_enabled, started_at, last_active_at, finished_at, last_event_sequence) VALUES ('run2', 'int2', 'openai', 'tts-1', 'tts-1', 'TTS 1', 'completed', 0, 0, 900000, 905000, 905000, 1)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO model_turn_observations(id, run_id, interaction_id, route_id, model_display_name, api_key_id, api_key_name, status, started_at, finished_at, last_event_sequence) VALUES ('turn2', 'run2', 'int2', 'tts-1', 'TTS 1', 'k1', 'Key 1', 'completed', 900000, 905000, 1)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO target_attempt_observations(id, model_turn_id, run_id, interaction_id, target_id, backend_kind, provider_id, provider_name, worker_id, worker_name, engine_id, upstream_model, protocol, status, started_at, last_event_sequence) VALUES ('att-w1', 'turn2', 'run2', 'int2', 't-w1', 'worker', NULL, NULL, 'w-remote', 'GPU Worker', 'kokoro', 'af_heart', 'worker_rpc', 'running', 900000, 1)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE target_attempt_observations SET status='completed', finished_at=905000, duration_ms=5000, output_tokens=NULL, image_count=2, input_characters=150, audio_duration_ms=4200, last_event_sequence=2, billing_state='charged', billing_usd_nanos=2500 WHERE id='att-w1'")
            .execute(&pool)
            .await
            .unwrap();

        // Global bucket now has att1 (200 output tokens, 2000ms) + att-w1 (NULL output tokens, 5000ms, 2 images, 150 chars, 4200ms audio).
        // avg_output_tps denominator MUST only include att1 (2000ms), NOT att-w1 (5000ms).
        let (ok_count, out_known, dur_known, out_sum, dur_sum, img_sum, char_sum, aud_sum, aud_known): (i64, i64, i64, i64, i64, i64, i64, i64, i64) = sqlx::query_as(
            "SELECT successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count FROM stats_usage_buckets WHERE scope='global' AND identity='' AND bucket_start=900000",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(ok_count, 2);
        assert_eq!(out_known, 1);
        assert_eq!(dur_known, 1);
        assert_eq!(out_sum, 200);
        assert_eq!(dur_sum, 2000);
        assert_eq!(img_sum, 2);
        assert_eq!(char_sum, 150);
        assert_eq!(aud_sum, 4200);
        assert_eq!(aud_known, 1);

        // scope='provider' must NOT receive worker attempt and must have zero NULL identities.
        let null_identities: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM stats_usage_buckets WHERE scope='provider' AND identity IS NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(null_identities, 0);
        let provider_chars: i64 = sqlx::query_scalar(
            "SELECT input_characters_sum FROM stats_usage_buckets WHERE scope='provider' AND identity='p1' AND bucket_start=900000",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(provider_chars, 0);

        // scope='worker' accumulates run request_count + attempt physical metrics.
        let (w_req, w_ok, w_img, w_char, w_aud, w_aud_known, w_bill): (i64, i64, i64, i64, i64, i64, i64) = sqlx::query_as(
            "SELECT request_count, successful_attempt_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, billing_usd_unconverted_nanos FROM stats_usage_buckets WHERE scope='worker' AND identity='w-remote' AND bucket_start=900000",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            (w_req, w_ok, w_img, w_char, w_aud, w_aud_known, w_bill),
            (1, 1, 2, 150, 4200, 1, 2500)
        );

        // scope='api_key' keeps full request-level + upstream availability counts across provider & worker attempts.
        let (k_term, k_up): (i64, i64) = sqlx::query_as(
            "SELECT terminal_request_count, upstream_request_count FROM stats_usage_buckets WHERE scope='api_key' AND identity='k1' AND bucket_start=900000",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((k_term, k_up), (2, 2));

        // stats_model_breakdown_buckets triggers survived target_attempt_observations rebuild and track worker attempts.
        let (w_up_mb, w_rt_mb, k_up_w_mb): (i64, i64, i64) = (
            sqlx::query_scalar("SELECT request_count FROM stats_model_breakdown_buckets WHERE filter_scope='worker' AND filter_id='w-remote' AND model_kind='upstream' AND provider_id='w-remote' AND model_key='af_heart' AND bucket_start=900000")
                .fetch_one(&pool)
                .await
                .unwrap(),
            sqlx::query_scalar("SELECT request_count FROM stats_model_breakdown_buckets WHERE filter_scope='worker' AND filter_id='w-remote' AND model_kind='route' AND provider_id='' AND model_key='tts-1' AND bucket_start=900000")
                .fetch_one(&pool)
                .await
                .unwrap(),
            sqlx::query_scalar("SELECT request_count FROM stats_model_breakdown_buckets WHERE filter_scope='api_key' AND filter_id='k1' AND model_kind='upstream' AND provider_id='w-remote' AND model_key='af_heart' AND bucket_start=900000")
                .fetch_one(&pool)
                .await
                .unwrap(),
        );
        assert_eq!((w_up_mb, w_rt_mb, k_up_w_mb), (1, 1, 1));

        // api_key_spend received att-w1 charge cleanly (5000 + 2500 = 7500).
        let post_spend: i64 = sqlx::query_scalar(
            "SELECT spent_usd_unconverted_nanos FROM api_key_spend WHERE api_key_id='k1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(post_spend, 7500);
        pool.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn postgres_worker_foundation_0072_when_configured() {
        let Some(url) = std::env::var("DB_URL")
            .ok()
            .or_else(|| std::env::var("DATABASE_URL").ok())
        else {
            return;
        };
        let isolated = crate::test_support::IsolatedPostgresSchema::connect_through(
            &url,
            "worker_foundation",
            71,
            2,
        )
        .await
        .unwrap();
        let result = tokio::spawn({
            let pool = isolated.pool.clone();
            async move {
                sqlx::query("INSERT INTO api_keys(id, token, name) VALUES ('k1', 'sk-test-1', 'Key 1')")
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query("INSERT INTO providers(id, name, protocol, base_url, api_key) VALUES ('p1', 'Provider One', 'openai', 'https://example.com', 'secret')")
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query("INSERT INTO models(id, model_id, purpose) VALUES ('m1', 'chat-1', 'inference')")
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query("INSERT INTO model_backends(id, model_id, provider_id, model) VALUES ('t1', 'm1', 'p1', 'gpt-4o')")
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query("INSERT INTO artifacts(id, principal, mime_type, size, backend_key, state, expires_at, created_at) VALUES ('art-src', 'user-1', 'audio/mpeg', 128, 'k-src', 'ready', 9999999, 1000), ('art-drv', 'user-1', 'text/plain; charset=utf-8', 64, 'k-drv', 'ready', 9999999, 1000)")
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query("INSERT INTO interaction_observations(id, principal, api_key_id, api_key_name, root_id, root_run_id, first_route_id, first_model_display_name, status, started_at, last_active_at, last_event_sequence, observation_gap) VALUES ('int1', 'owner', 'k1', 'Key 1', 'int1', 'run1', 'chat-1', 'Chat 1', 'completed', 900000, 902000, 1, false)")
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query("INSERT INTO inference_run_observations(id, interaction_id, ingress_protocol, route_id, request_model, model_display_name, status, rejected_before_target, debug_enabled, started_at, last_active_at, finished_at, last_event_sequence) VALUES ('run1', 'int1', 'openai', 'chat-1', 'chat-1', 'Chat 1', 'completed', false, false, 900000, 902000, 902000, 1)")
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query("INSERT INTO model_turn_observations(id, run_id, interaction_id, route_id, model_display_name, api_key_id, api_key_name, status, started_at, finished_at, last_event_sequence) VALUES ('turn1', 'run1', 'int1', 'chat-1', 'Chat 1', 'k1', 'Key 1', 'completed', 900000, 902000, 1)")
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query("INSERT INTO target_attempt_observations(id, model_turn_id, run_id, interaction_id, target_id, provider_id, provider_name, upstream_model, protocol, status, started_at, finished_at, duration_ms, output_tokens, last_event_sequence, billing_state, billing_usd_nanos) VALUES ('att1', 'turn1', 'run1', 'int1', 't1', 'p1', 'Provider One', 'gpt-4o', 'openai', 'completed', 900000, 902000, 2000, 200, 1, 'charged', 5000)")
                    .execute(&pool)
                    .await
                    .unwrap();

                // Verify mid-migration failure rolls back atomically, then recovers cleanly with real startup progress + idempotent rerun.
                sqlx::query("CREATE TABLE audio_transcript_derivatives (dummy integer)")
                    .execute(&pool)
                    .await
                    .unwrap();
                assert!(migrate_postgres(&pool, None).await.is_err());
                let partial_workers: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM information_schema.tables WHERE table_schema = current_schema() AND table_name = 'workers')",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                assert!(!partial_workers);
                let applied_72: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version = 72 AND success)",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                assert!(!applied_72);
                sqlx::query("DROP TABLE audio_transcript_derivatives")
                    .execute(&pool)
                    .await
                    .unwrap();

                let progress = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
                let observed = progress.clone();
                crate::startup_progress::observe_startup(
                    move |event| observed.lock().unwrap().push(event),
                    migrate_postgres(&pool, None),
                )
                .await
                .unwrap();
                migrate_postgres(&pool, None).await.unwrap();
                {
                    let events = progress.lock().unwrap();
                    assert!(events.iter().any(|e| e.phase == "schema_migrations" && e.total.is_none()));
                    assert!(events.iter().any(|e| e.phase == "migration_verify" && e.total.is_none()));
                }

                let post_provider_ok: i64 = sqlx::query_scalar(
                    "SELECT successful_attempt_count FROM stats_usage_buckets WHERE scope='provider' AND identity='p1' AND bucket_start=900000",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!(post_provider_ok, 1);

                sqlx::query("INSERT INTO models(id, model_id, purpose) VALUES ('m-tts', 'tts-1', 'audio_speech'), ('m-stt', 'stt-1', 'audio_transcription')")
                    .execute(&pool)
                    .await
                    .unwrap();
                assert!(
                    sqlx::query("INSERT INTO models(id, model_id, purpose) VALUES ('m-bad', 'bad-1', 'invalid_purpose')")
                        .execute(&pool)
                        .await
                        .is_err()
                );
                sqlx::query("INSERT INTO workers(id, deployment_mode, name, admin_state, created_at, updated_at) VALUES ('w-sidecar', 'managed_sidecar', 'Local Sidecar', 'active', 1000, 1000), ('w-remote', 'remote', 'GPU Worker', 'pending', 1000, 1000)")
                    .execute(&pool)
                    .await
                    .unwrap();
                assert!(
                    sqlx::query("INSERT INTO workers(id, deployment_mode, name, admin_state, created_at, updated_at) VALUES ('w-sidecar-2', 'managed_sidecar', 'Dup Sidecar', 'active', 1000, 1000)")
                        .execute(&pool)
                        .await
                        .is_err()
                );
                sqlx::query("INSERT INTO worker_credentials(key_id, worker_id, secret_hash, status, expires_at, created_at) VALUES ('k-act', 'w-remote', 'hash1', 'active', NULL, 1000), ('k-ret', 'w-remote', 'hash2', 'retiring', 2000, 1000)")
                    .execute(&pool)
                    .await
                    .unwrap();
                assert!(
                    sqlx::query("INSERT INTO worker_credentials(key_id, worker_id, secret_hash, status, expires_at, created_at) VALUES ('k-act2', 'w-remote', 'hash3', 'active', NULL, 1000)")
                        .execute(&pool)
                        .await
                        .is_err()
                );
                assert!(
                    sqlx::query("INSERT INTO worker_credentials(key_id, worker_id, secret_hash, status, expires_at, created_at) VALUES ('k-ret-bad', 'w-remote', 'hash4', 'retiring', NULL, 1000)")
                        .execute(&pool)
                        .await
                        .is_err()
                );
                sqlx::query("INSERT INTO worker_enrollment_tokens(token_hash, worker_id, expires_at, consumed_at, revoked_at, created_at) VALUES ('enr-ok', 'w-remote', 5000, 1500, NULL, 1000)")
                    .execute(&pool)
                    .await
                    .unwrap();
                assert!(
                    sqlx::query("INSERT INTO worker_enrollment_tokens(token_hash, worker_id, expires_at, consumed_at, revoked_at, created_at) VALUES ('enr-bad', 'w-remote', 5000, 1500, 1600, 1000)")
                        .execute(&pool)
                        .await
                        .is_err()
                );
                sqlx::query("INSERT INTO worker_models(worker_id, engine_id, model_id, install_state, capabilities_json, source_meta_json, disk_bytes, last_reported_at, selection_policy, updated_at) VALUES ('w-remote', 'kokoro', 'af_heart', 'ready', '{}'::jsonb, '{}'::jsonb, 1024, 1000, 'auto', 1000)")
                    .execute(&pool)
                    .await
                    .unwrap();
                assert!(
                    sqlx::query("INSERT INTO worker_models(worker_id, engine_id, model_id, install_state, capabilities_json, source_meta_json, disk_bytes, last_reported_at, selection_policy, updated_at) VALUES ('w-remote', 'kokoro', 'bad', 'ready', '[]'::jsonb, '{}'::jsonb, 0, 1000, 'auto', 1000)")
                        .execute(&pool)
                        .await
                        .is_err()
                );
                sqlx::query("INSERT INTO worker_transfer_grants(token_hash, direction, worker_id, task_id, source_kind, artifact_id, expires_at, created_at) VALUES ('g-dl-art', 'download', 'w-remote', 'task-1', 'artifact', 'art-src', 9999, 1000)")
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query("INSERT INTO worker_transfer_grants(token_hash, direction, worker_id, task_id, principal, max_bytes, allowed_mime_prefixes_json, upload_receipt, result_artifact_id, expires_at, created_at) VALUES ('g-ul', 'upload', 'w-remote', 'task-3', 'user-1', 4096, '[\"audio/\"]'::jsonb, 'rcpt-1', 'art-drv', 9999, 1000)")
                    .execute(&pool)
                    .await
                    .unwrap();
                assert!(
                    sqlx::query("INSERT INTO worker_transfer_grants(token_hash, direction, worker_id, task_id, source_kind, artifact_id, ephemeral_key, expires_at, created_at) VALUES ('g-bad', 'download', 'w-remote', 'task-4', 'artifact', 'art-src', 'eph-bad', 9999, 1000)")
                        .execute(&pool)
                        .await
                        .is_err()
                );
                sqlx::query("INSERT INTO worker_engine_spec_caches(engine_id, engine_tag, specs_json, licenses_json, source_kind, fetched_at) VALUES ('kokoro', 'v1.0', '[]'::jsonb, '{}'::jsonb, 'github_upstream', 1000)")
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query("INSERT INTO worker_model_license_acceptances(model_source_key, license_id, accepted_by, accepted_at) VALUES ('hf:org/model', 'mit', 'admin', 1000)")
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query("INSERT INTO worker_model_download_jobs(id, worker_id, engine_id, worker_model_id, status, stage, request_spec_json, created_at, updated_at) VALUES ('dj-1', 'w-remote', 'kokoro', 'af_heart', 'running', 'downloading', '{}'::jsonb, 1000, 1000), ('dj-2', 'w-remote', 'kokoro', 'af_heart', 'completed', NULL, '{}'::jsonb, 900, 950)")
                    .execute(&pool)
                    .await
                    .unwrap();
                assert!(
                    sqlx::query("INSERT INTO worker_model_download_jobs(id, worker_id, engine_id, worker_model_id, status, stage, request_spec_json, created_at, updated_at) VALUES ('dj-dup', 'w-remote', 'kokoro', 'af_heart', 'queued', 'preflight', '{}'::jsonb, 1001, 1001)")
                        .execute(&pool)
                        .await
                        .is_err()
                );
                sqlx::query("INSERT INTO audio_transcript_derivatives(source_artifact_id, stt_route_id, params_hash, principal, derivative_artifact_id, audio_duration_ms, created_at) VALUES ('art-src', 'm-stt', 'ph1', 'user-1', 'art-drv', 4200, 1000)")
                    .execute(&pool)
                    .await
                    .unwrap();

                sqlx::query("INSERT INTO model_backends(id, model_id, backend_kind, provider_id, worker_id, worker_engine_id, model, max_queue_wait_ms) VALUES ('t-w1', 'm-tts', 'worker', NULL, 'w-remote', 'kokoro', 'af_heart', 15000)")
                    .execute(&pool)
                    .await
                    .unwrap();
                assert!(
                    sqlx::query("DELETE FROM providers WHERE id='p1'")
                        .execute(&pool)
                        .await
                        .is_err()
                );
                assert!(
                    sqlx::query("DELETE FROM workers WHERE id='w-remote'")
                        .execute(&pool)
                        .await
                        .is_err()
                );

                sqlx::query("INSERT INTO interaction_observations(id, principal, api_key_id, api_key_name, root_id, root_run_id, first_route_id, first_model_display_name, status, started_at, last_active_at, last_event_sequence, observation_gap) VALUES ('int2', 'owner', 'k1', 'Key 1', 'int2', 'run2', 'tts-1', 'TTS 1', 'completed', 900000, 905000, 1, false)")
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query("INSERT INTO inference_run_observations(id, interaction_id, ingress_protocol, route_id, request_model, model_display_name, status, rejected_before_target, debug_enabled, started_at, last_active_at, finished_at, last_event_sequence) VALUES ('run2', 'int2', 'openai', 'tts-1', 'tts-1', 'TTS 1', 'completed', false, false, 900000, 905000, 905000, 1)")
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query("INSERT INTO model_turn_observations(id, run_id, interaction_id, route_id, model_display_name, api_key_id, api_key_name, status, started_at, finished_at, last_event_sequence) VALUES ('turn2', 'run2', 'int2', 'tts-1', 'TTS 1', 'k1', 'Key 1', 'completed', 900000, 905000, 1)")
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query("INSERT INTO target_attempt_observations(id, model_turn_id, run_id, interaction_id, target_id, backend_kind, provider_id, provider_name, worker_id, worker_name, engine_id, upstream_model, protocol, status, started_at, last_event_sequence) VALUES ('att-w1', 'turn2', 'run2', 'int2', 't-w1', 'worker', NULL, NULL, 'w-remote', 'GPU Worker', 'kokoro', 'af_heart', 'worker_rpc', 'running', 900000, 1)")
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query("UPDATE target_attempt_observations SET status='completed', finished_at=905000, duration_ms=5000, output_tokens=NULL, image_count=2, input_characters=150, audio_duration_ms=4200, last_event_sequence=2, billing_state='charged', billing_usd_nanos=2500 WHERE id='att-w1'")
                    .execute(&pool)
                    .await
                    .unwrap();

                let (ok_count, out_known, dur_known, out_sum, dur_sum, img_sum, char_sum, aud_sum, aud_known): (i64, i64, i64, i64, i64, i64, i64, i64, i64) = sqlx::query_as(
                    "SELECT successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count FROM stats_usage_buckets WHERE scope='global' AND identity='' AND bucket_start=900000",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!((ok_count, out_known, dur_known, out_sum, dur_sum, img_sum, char_sum, aud_sum, aud_known), (2, 1, 1, 200, 2000, 2, 150, 4200, 1));

                let null_identities: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM stats_usage_buckets WHERE scope='provider' AND identity IS NULL",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!(null_identities, 0);

                let (w_req, w_ok, w_img, w_char, w_aud, w_aud_known, w_bill): (i64, i64, i64, i64, i64, i64, i64) = sqlx::query_as(
                    "SELECT request_count, successful_attempt_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, billing_usd_unconverted_nanos FROM stats_usage_buckets WHERE scope='worker' AND identity='w-remote' AND bucket_start=900000",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!((w_req, w_ok, w_img, w_char, w_aud, w_aud_known, w_bill), (1, 1, 2, 150, 4200, 1, 2500));

                let (k_term, k_up): (i64, i64) = sqlx::query_as(
                    "SELECT terminal_request_count, upstream_request_count FROM stats_usage_buckets WHERE scope='api_key' AND identity='k1' AND bucket_start=900000",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!((k_term, k_up), (2, 2));

                let (w_up_mb, w_rt_mb, k_up_w_mb): (i64, i64, i64) = (
                    sqlx::query_scalar("SELECT request_count FROM stats_model_breakdown_buckets WHERE filter_scope='worker' AND filter_id='w-remote' AND model_kind='upstream' AND provider_id='w-remote' AND model_key='af_heart' AND bucket_start=900000")
                        .fetch_one(&pool)
                        .await
                        .unwrap(),
                    sqlx::query_scalar("SELECT request_count FROM stats_model_breakdown_buckets WHERE filter_scope='worker' AND filter_id='w-remote' AND model_kind='route' AND provider_id='' AND model_key='tts-1' AND bucket_start=900000")
                        .fetch_one(&pool)
                        .await
                        .unwrap(),
                    sqlx::query_scalar("SELECT request_count FROM stats_model_breakdown_buckets WHERE filter_scope='api_key' AND filter_id='k1' AND model_kind='upstream' AND provider_id='w-remote' AND model_key='af_heart' AND bucket_start=900000")
                        .fetch_one(&pool)
                        .await
                        .unwrap(),
                );
                assert_eq!((w_up_mb, w_rt_mb, k_up_w_mb), (1, 1, 1));

                let post_spend: i64 = sqlx::query_scalar(
                    "SELECT spent_usd_unconverted_nanos FROM api_key_spend WHERE api_key_id='k1'",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!(post_spend, 7500);
            }
        })
        .await;
        isolated.close().await.unwrap();
        if let Err(error) = result {
            if error.is_panic() {
                std::panic::resume_unwind(error.into_panic());
            }
            panic!("0072 Postgres migration test panicked: {error}");
        }
    }

    #[tokio::test]
    #[ignore = "explicit large-DB benchmark for 0072 worker_foundation"]
    async fn sqlite_worker_foundation_0072_large_db_benchmark() {
        let rows: i64 = std::env::var("STRAVIA_0072_BENCH_ROWS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(250_000);
        let dir = std::env::temp_dir().join(format!("stravia-0072-bench-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = sqlite_file_pool_through(&dir, 71).await;

        sqlx::query("INSERT INTO api_keys(id, token, name) VALUES ('k1', 'sk-bench', 'Bench Key')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO providers(id, name, protocol, base_url, api_key) VALUES ('p1', 'Provider One', 'openai', 'https://example.com', 'secret')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO models(id, model_id, purpose) VALUES ('m1', 'chat-1', 'inference')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO model_backends(id, model_id, provider_id, model) VALUES ('t1', 'm1', 'p1', 'gpt-4o')")
            .execute(&pool)
            .await
            .unwrap();
        // Seed 25,000 (interaction, run, turn) parents x 10 attempts = 250,000 attempts (realistic cardinality, O(N) setup).
        let parent_runs = (rows / 10).max(1);
        sqlx::query(
            "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < ?1)
             INSERT INTO interaction_observations(id, principal, api_key_id, api_key_name, root_id, root_run_id, first_route_id, first_model_display_name, status, started_at, last_active_at, last_event_sequence, observation_gap)
             SELECT 'int-' || n, 'owner', 'k1', 'Bench Key', 'int-' || n, 'run-' || n, 'chat-1', 'Chat 1', 'completed', 900000, 902000, 1, 0 FROM seq",
        )
        .bind(parent_runs)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < ?1)
             INSERT INTO inference_run_observations(id, interaction_id, ingress_protocol, route_id, request_model, model_display_name, status, rejected_before_target, debug_enabled, started_at, last_active_at, finished_at, last_event_sequence)
             SELECT 'run-' || n, 'int-' || n, 'openai', 'chat-1', 'chat-1', 'Chat 1', 'completed', 0, 0, 900000, 902000, 902000, 1 FROM seq",
        )
        .bind(parent_runs)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < ?1)
             INSERT INTO model_turn_observations(id, run_id, interaction_id, route_id, model_display_name, api_key_id, api_key_name, status, started_at, finished_at, last_event_sequence)
             SELECT 'turn-' || n, 'run-' || n, 'int-' || n, 'chat-1', 'Chat 1', 'k1', 'Bench Key', 'completed', 900000, 902000, 1 FROM seq",
        )
        .bind(parent_runs)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < ?1)
             INSERT INTO target_attempt_observations(id, model_turn_id, run_id, interaction_id, target_id, provider_id, provider_name, upstream_model, protocol, status, started_at, finished_at, duration_ms, input_tokens, output_tokens, cache_read_tokens, last_event_sequence, billing_state, billing_usd_nanos)
             SELECT 'att-' || n, 'turn-' || (((n - 1) % ?2) + 1), 'run-' || (((n - 1) % ?2) + 1), 'int-' || (((n - 1) % ?2) + 1), 't1', 'p1', 'Provider One', 'gpt-4o', 'openai', 'completed', 900000, 901000, 1000, 100, 50, 10, n, CASE WHEN n <= 1000 THEN 'charged' ELSE NULL END, CASE WHEN n <= 1000 THEN 100 ELSE NULL END
             FROM seq",
        )
        .bind(rows)
        .bind(parent_runs)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&pool)
            .await
            .unwrap();

        let disk_bytes = |path: &std::path::Path| -> u64 {
            ["gateway.db", "gateway.db-wal", "gateway.db-shm"]
                .iter()
                .map(|name| {
                    std::fs::metadata(path.join(name))
                        .map(|m| m.len())
                        .unwrap_or(0)
                })
                .sum()
        };
        let pre_bytes = disk_bytes(&dir);
        let pre_global: (i64, i64, i64, i64, i64) = sqlx::query_as(
            "SELECT successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum FROM stats_usage_buckets WHERE scope='global' AND identity='' AND bucket_start=900000",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let pre_spend: i64 = sqlx::query_scalar(
            "SELECT spent_usd_unconverted_nanos FROM api_key_spend WHERE api_key_id='k1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();

        let started = std::time::Instant::now();
        migrate_sqlite(&pool, None).await.unwrap();
        let upgrade_elapsed = started.elapsed();

        let rerun_started = std::time::Instant::now();
        migrate_sqlite(&pool, None).await.unwrap();
        let rerun_elapsed = rerun_started.elapsed();

        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&pool)
            .await
            .unwrap();
        let post_bytes = disk_bytes(&dir);

        let post_attempts: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM target_attempt_observations")
                .fetch_one(&pool)
                .await
                .unwrap();
        let post_global: (i64, i64, i64, i64, i64) = sqlx::query_as(
            "SELECT successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum FROM stats_usage_buckets WHERE scope='global' AND identity='' AND bucket_start=900000",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let post_spend: i64 = sqlx::query_scalar(
            "SELECT spent_usd_unconverted_nanos FROM api_key_spend WHERE api_key_id='k1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(post_attempts, rows);
        assert_eq!(post_global, pre_global);
        assert_eq!(post_spend, pre_spend);

        eprintln!(
            "BENCH sqlite 0072 rows={rows} upgrade_ms={} rerun_ms={} pre_bytes={pre_bytes} post_bytes={post_bytes} delta_bytes={}",
            upgrade_elapsed.as_millis(),
            rerun_elapsed.as_millis(),
            post_bytes as i64 - pre_bytes as i64
        );
        pool.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    #[ignore = "explicit large-DB benchmark for 0072 worker_foundation"]
    async fn postgres_worker_foundation_0072_large_db_benchmark() {
        let Some(url) = std::env::var("DB_URL")
            .ok()
            .or_else(|| std::env::var("DATABASE_URL").ok())
        else {
            return;
        };
        let rows: i64 = std::env::var("STRAVIA_0072_BENCH_ROWS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(250_000);
        let isolated =
            crate::test_support::IsolatedPostgresSchema::connect_through(&url, "bench_0072", 71, 2)
                .await
                .unwrap();
        let pool = isolated.pool.clone();
        sqlx::query("INSERT INTO api_keys(id, token, name) VALUES ('k1', 'sk-bench', 'Bench Key')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO providers(id, name, protocol, base_url, api_key) VALUES ('p1', 'Provider One', 'openai', 'https://example.com', 'secret')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO models(id, model_id, purpose) VALUES ('m1', 'chat-1', 'inference')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO model_backends(id, model_id, provider_id, model) VALUES ('t1', 'm1', 'p1', 'gpt-4o')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO interaction_observations(id, principal, api_key_id, api_key_name, root_id, root_run_id, first_route_id, first_model_display_name, status, started_at, last_active_at, last_event_sequence, observation_gap) VALUES ('int1', 'owner', 'k1', 'Bench Key', 'int1', 'run1', 'chat-1', 'Chat 1', 'completed', 900000, 902000, 1, false)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO inference_run_observations(id, interaction_id, ingress_protocol, route_id, request_model, model_display_name, status, rejected_before_target, debug_enabled, started_at, last_active_at, finished_at, last_event_sequence) VALUES ('run1', 'int1', 'openai', 'chat-1', 'chat-1', 'Chat 1', 'completed', false, false, 900000, 902000, 902000, 1)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO model_turn_observations(id, run_id, interaction_id, route_id, model_display_name, api_key_id, api_key_name, status, started_at, finished_at, last_event_sequence) VALUES ('turn1', 'run1', 'int1', 'chat-1', 'Chat 1', 'k1', 'Bench Key', 'completed', 900000, 902000, 1)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO target_attempt_observations(id, model_turn_id, run_id, interaction_id, target_id, provider_id, provider_name, upstream_model, protocol, status, started_at, finished_at, duration_ms, input_tokens, output_tokens, cache_read_tokens, last_event_sequence, billing_state, billing_usd_nanos)
             SELECT 'att-real-' || g, 'turn1', 'run1', 'int1', 't1', 'p1', 'Provider One', 'gpt-4o', 'openai', 'completed', 900000 + g, 901000 + g, 1000, 100, 50, 10, g, 'charged', 100
             FROM generate_series(1, 1000) AS g",
        )
        .execute(&pool)
        .await
        .unwrap();
        if rows > 1000 {
            let bulk = rows - 1000;
            sqlx::query("ALTER TABLE target_attempt_observations DISABLE TRIGGER USER")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO target_attempt_observations(id, model_turn_id, run_id, interaction_id, target_id, provider_id, provider_name, upstream_model, protocol, status, started_at, finished_at, duration_ms, input_tokens, output_tokens, cache_read_tokens, last_event_sequence, billing_state, billing_usd_nanos)
                 SELECT 'att-bulk-' || g, 'turn1', 'run1', 'int1', 't1', 'p1', 'Provider One', 'gpt-4o', 'openai', 'completed', 900000, 901000, 1000, 100, 50, 10, g + 1000, NULL, NULL
                 FROM generate_series(1, $1) AS g",
            )
            .bind(bulk)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query("ALTER TABLE target_attempt_observations ENABLE TRIGGER USER")
                .execute(&pool)
                .await
                .unwrap();
        }

        let pre_bytes: i64 =
            sqlx::query_scalar("SELECT pg_total_relation_size('target_attempt_observations')")
                .fetch_one(&pool)
                .await
                .unwrap();
        let pre_global: (i64, i64, i64, i64, i64) = sqlx::query_as(
            "SELECT successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum FROM stats_usage_buckets WHERE scope='global' AND identity='' AND bucket_start=900000",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let pre_spend: i64 = sqlx::query_scalar(
            "SELECT spent_usd_unconverted_nanos FROM api_key_spend WHERE api_key_id='k1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();

        let started = std::time::Instant::now();
        migrate_postgres(&pool, None).await.unwrap();
        let upgrade_elapsed = started.elapsed();

        let rerun_started = std::time::Instant::now();
        migrate_postgres(&pool, None).await.unwrap();
        let rerun_elapsed = rerun_started.elapsed();

        let post_bytes: i64 =
            sqlx::query_scalar("SELECT pg_total_relation_size('target_attempt_observations')")
                .fetch_one(&pool)
                .await
                .unwrap();
        let post_attempts: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM target_attempt_observations")
                .fetch_one(&pool)
                .await
                .unwrap();
        let post_global: (i64, i64, i64, i64, i64) = sqlx::query_as(
            "SELECT successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum FROM stats_usage_buckets WHERE scope='global' AND identity='' AND bucket_start=900000",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let post_spend: i64 = sqlx::query_scalar(
            "SELECT spent_usd_unconverted_nanos FROM api_key_spend WHERE api_key_id='k1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(post_attempts, rows);
        assert_eq!(post_global, pre_global);
        assert_eq!(post_spend, pre_spend);

        eprintln!(
            "BENCH postgres 0072 rows={rows} upgrade_ms={} rerun_ms={} pre_rel_bytes={pre_bytes} post_rel_bytes={post_bytes} delta_bytes={}",
            upgrade_elapsed.as_millis(),
            rerun_elapsed.as_millis(),
            post_bytes - pre_bytes
        );
        isolated.close().await.unwrap();
    }

    #[tokio::test]
    async fn sqlite_v76_to_v77_clears_non_inference_thinking_maps_and_preserves_inference() {
        let pool = sqlite_pool_through(76).await;
        let legacy_map = r#"[{"level":"off","control":{"type":"hidden"},"source":"generated"},{"level":"high","control":{"type":"effort","value":"high"},"source":"overridden"}]"#;

        sqlx::query("INSERT INTO providers(id, name, protocol, base_url, api_key) VALUES ('p1', 'Provider', 'openai', 'https://example.invalid', 'key')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO models(id, model_id, purpose) VALUES \
             ('m-inf', 'route-inf', 'inference'), \
             ('m-web', 'route-web', 'web_search'), \
             ('m-img', 'route-img', 'image_generation'), \
             ('m-null', 'route-null', NULL)",
        )
        .execute(&pool)
        .await
        .unwrap();
        for (target_id, model_id) in [
            ("t-inf", "m-inf"),
            ("t-web", "m-web"),
            ("t-img", "m-img"),
            ("t-null", "m-null"),
        ] {
            sqlx::query(
                "INSERT INTO model_backends(id, model_id, provider_id, model, thinking_level_map) VALUES (?, ?, 'p1', 'upstream', ?)",
            )
            .bind(target_id)
            .bind(model_id)
            .bind(legacy_map)
            .execute(&pool)
            .await
            .unwrap();
        }

        migrate_sqlite(&pool, None).await.unwrap();
        // Idempotent rerun after full upgrade
        migrate_sqlite(&pool, None).await.unwrap();

        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT id, thinking_level_map FROM model_backends ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        let by_id: std::collections::BTreeMap<String, String> = rows.into_iter().collect();
        assert_eq!(by_id["t-inf"], legacy_map);
        assert_eq!(by_id["t-web"], "[]");
        assert_eq!(by_id["t-img"], "[]");
        assert_eq!(by_id["t-null"], "[]");
    }

    #[tokio::test]
    async fn postgres_v76_to_v77_clears_non_inference_thinking_maps_when_configured() {
        let Some(url) = std::env::var("DB_URL")
            .ok()
            .or_else(|| std::env::var("DATABASE_URL").ok())
        else {
            return;
        };
        let isolated = crate::test_support::IsolatedPostgresSchema::connect_through(
            &url,
            "clear_non_inference_thinking_maps",
            76,
            2,
        )
        .await
        .unwrap();
        let legacy_map = serde_json::json!([
            {"level": "off", "control": {"type": "hidden"}, "source": "generated"},
            {"level": "high", "control": {"type": "effort", "value": "high"}, "source": "overridden"}
        ]);

        let result = tokio::spawn({
            let pool = isolated.pool.clone();
            let legacy_map = legacy_map.clone();
            async move {
                sqlx::query("INSERT INTO providers(id, name, protocol, base_url, api_key) VALUES ('p1', 'Provider', 'openai', 'https://example.invalid', 'key')")
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query(
                    "INSERT INTO models(id, model_id, purpose) VALUES \
                     ('m-inf', 'route-inf', 'inference'), \
                     ('m-web', 'route-web', 'web_search'), \
                     ('m-img', 'route-img', 'image_generation'), \
                     ('m-null', 'route-null', NULL)",
                )
                .execute(&pool)
                .await
                .unwrap();
                for (target_id, model_id) in [
                    ("t-inf", "m-inf"),
                    ("t-web", "m-web"),
                    ("t-img", "m-img"),
                    ("t-null", "m-null"),
                ] {
                    sqlx::query(
                        "INSERT INTO model_backends(id, model_id, provider_id, model, thinking_level_map) VALUES ($1, $2, 'p1', 'upstream', $3)",
                    )
                    .bind(target_id)
                    .bind(model_id)
                    .bind(sqlx::types::Json(&legacy_map))
                    .execute(&pool)
                    .await
                    .unwrap();
                }

                migrate_postgres(&pool, None).await.unwrap();
                migrate_postgres(&pool, None).await.unwrap();

                let rows: Vec<(String, serde_json::Value)> = sqlx::query_as(
                    "SELECT id, thinking_level_map FROM model_backends ORDER BY id",
                )
                .fetch_all(&pool)
                .await
                .unwrap();
                let by_id: std::collections::BTreeMap<String, serde_json::Value> =
                    rows.into_iter().collect();
                assert_eq!(by_id["t-inf"], legacy_map);
                assert_eq!(by_id["t-web"], serde_json::json!([]));
                assert_eq!(by_id["t-img"], serde_json::json!([]));
                assert_eq!(by_id["t-null"], serde_json::json!([]));
            }
        })
        .await;
        isolated.close().await.unwrap();
        result.unwrap();
    }

    #[tokio::test]
    async fn sqlite_v79_to_v80_creates_projects_default_and_backfills_api_keys() {
        let pool = sqlite_pool_through(79).await;

        sqlx::query(
            "INSERT INTO api_keys(id, token, name) VALUES ('k1', 'sk-legacy-1', 'Legacy Key')",
        )
        .execute(&pool)
        .await
        .unwrap();

        migrate_sqlite(&pool, None).await.unwrap();
        migrate_sqlite(&pool, None).await.unwrap();

        let default_project: (String, String, bool, bool, bool, String) = sqlx::query_as(
            "SELECT id, name, is_default, is_enabled, allow_all_models, feature_overrides_json FROM projects WHERE is_default = 1",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            default_project,
            (
                "default".to_string(),
                "Default".to_string(),
                true,
                true,
                true,
                "{}".to_string()
            )
        );

        let key_project_id: String =
            sqlx::query_scalar("SELECT project_id FROM api_keys WHERE id = 'k1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(key_project_id, "default");

        // Partial unique index forbids a second default project.
        let dup_default = sqlx::query(
            "INSERT INTO projects(id, name, is_default) VALUES ('p2', 'Second Default', 1)",
        )
        .execute(&pool)
        .await;
        assert!(dup_default.is_err());

        // Boolean trigger rejects non-0/1 integers on projects.
        let bad_bool =
            sqlx::query("INSERT INTO projects(id, name, is_enabled) VALUES ('p3', 'Bad Bool', 2)")
                .execute(&pool)
                .await;
        assert!(bad_bool.is_err());

        // Foreign key ON DELETE RESTRICT blocks deleting a project referenced by an API key.
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&pool)
            .await
            .unwrap();
        let delete_referenced = sqlx::query("DELETE FROM projects WHERE id = 'default'")
            .execute(&pool)
            .await;
        assert!(delete_referenced.is_err());
    }

    #[tokio::test]
    async fn postgres_v79_to_v80_creates_projects_default_and_backfills_api_keys_when_configured() {
        let Some(url) = std::env::var("STRAVIA_TEST_POSTGRES_URL")
            .ok()
            .or_else(|| std::env::var("DB_URL").ok())
            .or_else(|| std::env::var("DATABASE_URL").ok())
        else {
            return;
        };
        let isolated = crate::test_support::IsolatedPostgresSchema::connect_through(
            &url,
            "projects_core_v80",
            79,
            2,
        )
        .await
        .unwrap();

        let result = tokio::spawn({
            let pool = isolated.pool.clone();
            async move {
                sqlx::query("INSERT INTO api_keys(id, token, name) VALUES ('k1', 'sk-legacy-1', 'Legacy Key')")
                    .execute(&pool)
                    .await
                    .unwrap();

                migrate_postgres(&pool, None).await.unwrap();
                migrate_postgres(&pool, None).await.unwrap();

                let default_project: (String, String, bool, bool, bool, serde_json::Value) = sqlx::query_as(
                    "SELECT id, name, is_default, is_enabled, allow_all_models, feature_overrides_json FROM projects WHERE is_default = TRUE",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!(
                    default_project,
                    (
                        "default".to_string(),
                        "Default".to_string(),
                        true,
                        true,
                        true,
                        serde_json::json!({})
                    )
                );

                let key_project_id: String =
                    sqlx::query_scalar("SELECT project_id FROM api_keys WHERE id = 'k1'")
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                assert_eq!(key_project_id, "default");

                let dup_default = sqlx::query(
                    "INSERT INTO projects(id, name, is_default) VALUES ('p2', 'Second Default', TRUE)",
                )
                .execute(&pool)
                .await;
                assert!(dup_default.is_err());

                let delete_referenced = sqlx::query("DELETE FROM projects WHERE id = 'default'")
                    .execute(&pool)
                    .await;
                assert!(delete_referenced.is_err());
            }
        })
        .await;
        isolated.close().await.unwrap();
        result.unwrap();
    }

    #[tokio::test]
    async fn sqlite_v80_to_v81_credits_project_spend_and_isolates_key_rebind() {
        let pool = sqlite_pool_through(80).await;
        migrate_sqlite(&pool, None).await.unwrap();
        migrate_sqlite(&pool, None).await.unwrap();

        sqlx::query("INSERT INTO projects(id, name) VALUES ('proj-a', 'Project A'), ('proj-b', 'Project B')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO api_keys(id, token, name, project_id) VALUES ('k1', 'sk-k1', 'Key 1', 'proj-a')")
            .execute(&pool)
            .await
            .unwrap();

        let now = 1_770_000_000_000_i64;
        sqlx::query(
            "INSERT INTO interaction_observations
             (id,principal,api_key_id,api_key_name,root_id,root_run_id,first_route_id,status,started_at,last_active_at)
             VALUES ('ix-1','k1','k1','Key 1','ix-1','run-1','route-1','completed',?,?)",
        )
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO inference_run_observations
             (id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at,finished_at,last_event_sequence)
             VALUES ('run-1','ix-1','responses','route-1','completed',0,?,?,?,0)",
        )
        .bind(now)
        .bind(now)
        .bind(now + 100)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO model_turn_observations
             (id,run_id,interaction_id,route_id,model_display_name,api_key_id,api_key_name,status,started_at,finished_at,last_event_sequence)
             VALUES ('turn-1','run-1','ix-1','route-1','Route One','k1','Key 1','completed',?,?,0),
                    ('turn-2','run-1','ix-1','route-1','Route One','k1','Key 1','completed',?,?,0),
                    ('turn-3','run-1','ix-1','route-1','Route One','k1','Key 1','completed',?,?,0)",
        )
        .bind(now)
        .bind(now + 10)
        .bind(now + 10)
        .bind(now + 20)
        .bind(now + 20)
        .bind(now + 30)
        .execute(&pool)
        .await
        .unwrap();

        // 1. Charged on INSERT credits both api_key_spend and proj-a project_spend.
        sqlx::query(
            "INSERT INTO target_attempt_observations
             (id,model_turn_id,run_id,interaction_id,target_id,provider_id,provider_name,upstream_model,protocol,status,started_at,finished_at,duration_ms,last_event_sequence,billing_state,billing_usd_nanos)
             VALUES ('att-1','turn-1','run-1','ix-1','t1','p1','P1','gpt-4o','openai_chat','completed',?,?,10,0,'charged',500)",
        )
        .bind(now)
        .bind(now + 10)
        .execute(&pool)
        .await
        .unwrap();

        // 2. Charged on UPDATE OF billing_state credits both api_key_spend and proj-a project_spend.
        sqlx::query(
            "INSERT INTO target_attempt_observations
             (id,model_turn_id,run_id,interaction_id,target_id,provider_id,provider_name,upstream_model,protocol,status,started_at,finished_at,duration_ms,last_event_sequence,billing_state,billing_usd_nanos)
             VALUES ('att-2','turn-2','run-1','ix-1','t1','p1','P1','gpt-4o','openai_chat','completed',?,?,10,0,'pending',300)",
        )
        .bind(now + 10)
        .bind(now + 20)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE target_attempt_observations SET billing_state = 'charged' WHERE id = 'att-2'",
        )
        .execute(&pool)
        .await
        .unwrap();

        // 3. Reassign key k1 from proj-a to proj-b, then charge att-3:
        //    proj-a keeps 800, proj-b gets 250, k1 has 1050.
        sqlx::query("UPDATE api_keys SET project_id = 'proj-b' WHERE id = 'k1'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO target_attempt_observations
             (id,model_turn_id,run_id,interaction_id,target_id,provider_id,provider_name,upstream_model,protocol,status,started_at,finished_at,duration_ms,last_event_sequence,billing_state,billing_usd_nanos)
             VALUES ('att-3','turn-3','run-1','ix-1','t1','p1','P1','gpt-4o','openai_chat','completed',?,?,10,0,'charged',250)",
        )
        .bind(now + 20)
        .bind(now + 30)
        .execute(&pool)
        .await
        .unwrap();

        let key_spend: i64 = sqlx::query_scalar(
            "SELECT spent_usd_unconverted_nanos FROM api_key_spend WHERE api_key_id = 'k1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let proj_a_spend: i64 = sqlx::query_scalar(
            "SELECT spent_usd_unconverted_nanos FROM project_spend WHERE project_id = 'proj-a'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let proj_b_spend: i64 = sqlx::query_scalar(
            "SELECT spent_usd_unconverted_nanos FROM project_spend WHERE project_id = 'proj-b'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();

        assert_eq!(key_spend, 1050);
        assert_eq!(proj_a_spend, 800);
        assert_eq!(proj_b_spend, 250);
    }

    #[tokio::test]
    async fn postgres_v80_to_v81_credits_project_spend_and_isolates_key_rebind_when_configured() {
        let Some(url) = std::env::var("STRAVIA_TEST_POSTGRES_URL")
            .ok()
            .or_else(|| std::env::var("DB_URL").ok())
            .or_else(|| std::env::var("DATABASE_URL").ok())
        else {
            return;
        };
        let isolated = crate::test_support::IsolatedPostgresSchema::connect_through(
            &url,
            "project_spend_triggers_v81",
            80,
            2,
        )
        .await
        .unwrap();

        let result = tokio::spawn({
            let pool = isolated.pool.clone();
            async move {
                migrate_postgres(&pool, None).await.unwrap();
                migrate_postgres(&pool, None).await.unwrap();

                sqlx::query("INSERT INTO projects(id, name) VALUES ('proj-a', 'Project A'), ('proj-b', 'Project B')")
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query("INSERT INTO api_keys(id, token, name, project_id) VALUES ('k1', 'sk-k1', 'Key 1', 'proj-a')")
                    .execute(&pool)
                    .await
                    .unwrap();

                let now = 1_770_000_000_000_i64;
                sqlx::query(
                    "INSERT INTO interaction_observations
                     (id,principal,api_key_id,api_key_name,root_id,root_run_id,first_route_id,status,started_at,last_active_at)
                     VALUES ('ix-1','k1','k1','Key 1','ix-1','run-1','route-1','completed',$1,$2)",
                )
                .bind(now)
                .bind(now)
                .execute(&pool)
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO inference_run_observations
                     (id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at,finished_at,last_event_sequence)
                     VALUES ('run-1','ix-1','responses','route-1','completed',FALSE,$1,$2,$3,0)",
                )
                .bind(now)
                .bind(now)
                .bind(now + 100)
                .execute(&pool)
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO model_turn_observations
                     (id,run_id,interaction_id,route_id,model_display_name,api_key_id,api_key_name,status,started_at,finished_at,last_event_sequence)
                     VALUES ('turn-1','run-1','ix-1','route-1','Route One','k1','Key 1','completed',$1,$2,0),
                            ('turn-2','run-1','ix-1','route-1','Route One','k1','Key 1','completed',$3,$4,0),
                            ('turn-3','run-1','ix-1','route-1','Route One','k1','Key 1','completed',$5,$6,0)",
                )
                .bind(now)
                .bind(now + 10)
                .bind(now + 10)
                .bind(now + 20)
                .bind(now + 20)
                .bind(now + 30)
                .execute(&pool)
                .await
                .unwrap();

                sqlx::query(
                    "INSERT INTO target_attempt_observations
                     (id,model_turn_id,run_id,interaction_id,target_id,provider_id,provider_name,upstream_model,protocol,status,started_at,finished_at,duration_ms,last_event_sequence,billing_state,billing_usd_nanos)
                     VALUES ('att-1','turn-1','run-1','ix-1','t1','p1','P1','gpt-4o','openai_chat','completed',$1,$2,10,0,'charged',500)",
                )
                .bind(now)
                .bind(now + 10)
                .execute(&pool)
                .await
                .unwrap();

                sqlx::query(
                    "INSERT INTO target_attempt_observations
                     (id,model_turn_id,run_id,interaction_id,target_id,provider_id,provider_name,upstream_model,protocol,status,started_at,finished_at,duration_ms,last_event_sequence,billing_state,billing_usd_nanos)
                     VALUES ('att-2','turn-2','run-1','ix-1','t1','p1','P1','gpt-4o','openai_chat','completed',$1,$2,10,0,'pending',300)",
                )
                .bind(now + 10)
                .bind(now + 20)
                .execute(&pool)
                .await
                .unwrap();
                sqlx::query("UPDATE target_attempt_observations SET billing_state = 'charged' WHERE id = 'att-2'")
                    .execute(&pool)
                    .await
                    .unwrap();

                sqlx::query("UPDATE api_keys SET project_id = 'proj-b' WHERE id = 'k1'")
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query(
                    "INSERT INTO target_attempt_observations
                     (id,model_turn_id,run_id,interaction_id,target_id,provider_id,provider_name,upstream_model,protocol,status,started_at,finished_at,duration_ms,last_event_sequence,billing_state,billing_usd_nanos)
                     VALUES ('att-3','turn-3','run-1','ix-1','t1','p1','P1','gpt-4o','openai_chat','completed',$1,$2,10,0,'charged',250)",
                )
                .bind(now + 20)
                .bind(now + 30)
                .execute(&pool)
                .await
                .unwrap();

                let key_spend: i64 = sqlx::query_scalar(
                    "SELECT spent_usd_unconverted_nanos FROM api_key_spend WHERE api_key_id = 'k1'",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                let proj_a_spend: i64 = sqlx::query_scalar(
                    "SELECT spent_usd_unconverted_nanos FROM project_spend WHERE project_id = 'proj-a'",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                let proj_b_spend: i64 = sqlx::query_scalar(
                    "SELECT spent_usd_unconverted_nanos FROM project_spend WHERE project_id = 'proj-b'",
                )
                .fetch_one(&pool)
                .await
                .unwrap();

                assert_eq!(key_spend, 1050);
                assert_eq!(proj_a_spend, 800);
                assert_eq!(proj_b_spend, 250);
            }
        })
        .await;
        isolated.close().await.unwrap();
        result.unwrap();
    }

    #[tokio::test]
    async fn sqlite_v80_to_v82_adds_project_id_to_credential_custom_rules_and_cascades_on_project_delete()
     {
        let pool = sqlite_pool_through(80).await;

        sqlx::query(
            "INSERT INTO credential_custom_rules(id, name, description, enabled, spec, created_at, updated_at)
             VALUES ('custom.global1', 'Global Rule', 'desc', 1, '{\"mode\":\"simple\",\"text\":\"secret-global\"}', 100, 100)",
        )
        .execute(&pool)
        .await
        .unwrap();

        migrate_sqlite(&pool, None).await.unwrap();
        migrate_sqlite(&pool, None).await.unwrap();

        let global_project_id: Option<String> = sqlx::query_scalar(
            "SELECT project_id FROM credential_custom_rules WHERE id = 'custom.global1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(global_project_id, None);

        sqlx::query("INSERT INTO projects(id, name) VALUES ('proj-redaction', 'Redaction Proj')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO credential_custom_rules(id, project_id, name, description, enabled, spec, created_at, updated_at)
             VALUES ('custom.proj1', 'proj-redaction', 'Project Rule', '', 1, '{\"mode\":\"simple\",\"text\":\"secret-proj\"}', 200, 200)",
        )
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&pool)
            .await
            .unwrap();
        let invalid_fk = sqlx::query(
            "INSERT INTO credential_custom_rules(id, project_id, name, description, enabled, spec, created_at, updated_at)
             VALUES ('custom.bad', 'no-such-project', 'Bad', '', 1, '{\"mode\":\"simple\",\"text\":\"x\"}', 200, 200)",
        )
        .execute(&pool)
        .await;
        assert!(invalid_fk.is_err());

        sqlx::query("DELETE FROM projects WHERE id = 'proj-redaction'")
            .execute(&pool)
            .await
            .unwrap();

        let remaining: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT id, project_id FROM credential_custom_rules ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(remaining, vec![("custom.global1".to_string(), None)]);
    }

    #[tokio::test]
    async fn postgres_v80_to_v82_adds_project_id_to_credential_custom_rules_and_cascades_on_project_delete_when_configured()
     {
        let Some(url) = std::env::var("STRAVIA_TEST_POSTGRES_URL")
            .ok()
            .or_else(|| std::env::var("DB_URL").ok())
            .or_else(|| std::env::var("DATABASE_URL").ok())
        else {
            return;
        };
        let isolated = crate::test_support::IsolatedPostgresSchema::connect_through(
            &url,
            "project_redaction_v82",
            80,
            2,
        )
        .await
        .unwrap();

        let result = tokio::spawn({
            let pool = isolated.pool.clone();
            async move {
                sqlx::query(
                    "INSERT INTO credential_custom_rules(id, name, description, enabled, spec, created_at, updated_at)
                     VALUES ('custom.global1', 'Global Rule', 'desc', TRUE, '{\"mode\":\"simple\",\"text\":\"secret-global\"}', 100, 100)",
                )
                .execute(&pool)
                .await
                .unwrap();

                migrate_postgres(&pool, None).await.unwrap();
                migrate_postgres(&pool, None).await.unwrap();

                let global_project_id: Option<String> = sqlx::query_scalar(
                    "SELECT project_id FROM credential_custom_rules WHERE id = 'custom.global1'",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!(global_project_id, None);

                sqlx::query("INSERT INTO projects(id, name) VALUES ('proj-redaction', 'Redaction Proj')")
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query(
                    "INSERT INTO credential_custom_rules(id, project_id, name, description, enabled, spec, created_at, updated_at)
                     VALUES ('custom.proj1', 'proj-redaction', 'Project Rule', '', TRUE, '{\"mode\":\"simple\",\"text\":\"secret-proj\"}', 200, 200)",
                )
                .execute(&pool)
                .await
                .unwrap();

                let invalid_fk = sqlx::query(
                    "INSERT INTO credential_custom_rules(id, project_id, name, description, enabled, spec, created_at, updated_at)
                     VALUES ('custom.bad', 'no-such-project', 'Bad', '', TRUE, '{\"mode\":\"simple\",\"text\":\"x\"}', 200, 200)",
                )
                .execute(&pool)
                .await;
                assert!(invalid_fk.is_err());

                sqlx::query("DELETE FROM projects WHERE id = 'proj-redaction'")
                    .execute(&pool)
                    .await
                    .unwrap();

                let remaining: Vec<(String, Option<String>)> = sqlx::query_as(
                    "SELECT id, project_id FROM credential_custom_rules ORDER BY id",
                )
                .fetch_all(&pool)
                .await
                .unwrap();
                assert_eq!(remaining, vec![("custom.global1".to_string(), None)]);
            }
        })
        .await;
        isolated.close().await.unwrap();
        result.unwrap();
    }

    #[tokio::test]
    async fn sqlite_v79_to_latest_stage_a_clusters_legacy_api_keys_and_drops_legacy_contract() {
        let pool = sqlite_pool_through(79).await;

        for (id, model_id, display_name) in [
            ("route-1", "gpt-5", "GPT-5"),
            ("route-2", "claude-4", "Claude 4"),
            ("route-3", "gemini-2.5", "Gemini 2.5"),
        ] {
            sqlx::query("INSERT INTO models (id, model_id, display_name) VALUES (?, ?, ?)")
                .bind(id)
                .bind(model_id)
                .bind(display_name)
                .execute(&pool)
                .await
                .unwrap();
        }

        // 1. Default unrestricted, TI disabled -> stays in Default project
        sqlx::query(
            "INSERT INTO api_keys (id, token, name, allow_all_models, transparent_injection_enabled, transparent_injections, mcp_access_enabled)
             VALUES ('k-default', 'sk-default', 'Default Key', 1, 0, '[]', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();

        // 2. Default unrestricted, TI enabled with standard 3 capabilities -> stays in Default project
        sqlx::query(
            "INSERT INTO api_keys (id, token, name, allow_all_models, transparent_injection_enabled, transparent_injections, mcp_access_enabled)
             VALUES ('k-default-ti', 'sk-default-ti', 'Default TI Key', 1, 1, '[\"web_search\",\"media_understanding\",\"media_generation\"]', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();

        // 3. Single-key restricted + partial TI -> own project named 'Solo App'
        sqlx::query(
            "INSERT INTO api_keys (id, token, name, allow_all_models, transparent_injection_enabled, transparent_injections, mcp_access_enabled)
             VALUES ('k-solo', 'sk-solo', 'Solo App', 0, 1, '[\"web_search\"]', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO api_key_models (api_key_id, model_id) VALUES ('k-solo', 'route-1')",
        )
        .execute(&pool)
        .await
        .unwrap();

        // 4 & 5. Two keys with identical fingerprint (route-1 + route-2, all TI incl history_recall) -> shared 'Migrated Project #1'
        for (id, tok, name) in [
            ("k-cluster-1", "sk-cluster-1", "Cluster One"),
            ("k-cluster-2", "sk-cluster-2", "Cluster Two"),
        ] {
            sqlx::query(
                "INSERT INTO api_keys (id, token, name, allow_all_models, transparent_injection_enabled, transparent_injections, mcp_access_enabled)
                 VALUES (?, ?, ?, 0, 1, '[\"web_search\",\"media_understanding\",\"media_generation\",\"history_recall\"]', 1)",
            )
            .bind(id)
            .bind(tok)
            .bind(name)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query("INSERT INTO api_key_models (api_key_id, model_id) VALUES (?, 'route-2')")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO api_key_models (api_key_id, model_id) VALUES (?, 'route-1')")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }

        // 6. Single key whose name collides case-insensitively with 'Default' -> deduplicated to 'default (2)'
        sqlx::query(
            "INSERT INTO api_keys (id, token, name, allow_all_models, transparent_injection_enabled, transparent_injections, mcp_access_enabled)
             VALUES ('k-collide', 'sk-collide', 'default', 0, 0, '[]', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO api_key_models (api_key_id, model_id) VALUES ('k-collide', 'route-3')",
        )
        .execute(&pool)
        .await
        .unwrap();

        // 7. Another single key named 'default (2)' -> collides with #6's assigned name, so iterative dedup produces 'default (2) (2)'
        sqlx::query(
            "INSERT INTO api_keys (id, token, name, allow_all_models, transparent_injection_enabled, transparent_injections, mcp_access_enabled)
             VALUES ('k-collide-chain', 'sk-collide-chain', 'default (2)', 0, 1, '[\"history_recall\"]', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO api_key_models (api_key_id, model_id) VALUES ('k-collide-chain', 'route-3')",
        )
        .execute(&pool)
        .await
        .unwrap();

        // 8. Blank-name single-key restricted group -> uses shared fallback counter ('Migrated Project #2')
        sqlx::query(
            "INSERT INTO api_keys (id, token, name, allow_all_models, transparent_injection_enabled, transparent_injections, mcp_access_enabled)
             VALUES ('k-blank', 'sk-blank', '   ', 0, 0, '[]', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO api_key_models (api_key_id, model_id) VALUES ('k-blank', 'route-2')",
        )
        .execute(&pool)
        .await
        .unwrap();

        migrate_sqlite(&pool, None).await.unwrap();
        migrate_sqlite(&pool, None).await.unwrap();

        // Legacy table and columns are gone.
        let legacy_table_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'api_key_models'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(legacy_table_count, 0);

        let api_key_cols: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('api_keys')")
                .fetch_all(&pool)
                .await
                .unwrap();
        for dropped in [
            "allow_all_models",
            "mcp_access_enabled",
            "transparent_injections",
        ] {
            assert!(
                !api_key_cols.iter().any(|c| c == dropped),
                "column {dropped} must be dropped from api_keys"
            );
        }

        // Boolean triggers work on the new schema.
        let bad_bool = sqlx::query(
            "INSERT INTO api_keys (id, token, name, project_id, is_enabled) VALUES ('k-bad', 'sk-bad', 'Bad', 'default', 2)",
        )
        .execute(&pool)
        .await;
        assert!(
            bad_bool.is_err(),
            "boolean trigger must reject is_enabled=2"
        );

        sqlx::query(
            "INSERT INTO api_keys (id, token, name, project_id, is_enabled, transparent_injection_enabled)
             VALUES ('k-new', 'sk-new', 'New Key', 'default', 1, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();

        // Verify key assignments.
        let key_project = |key_id: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, String>("SELECT project_id FROM api_keys WHERE id = ?")
                    .bind(key_id)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(key_project("k-default").await, "default");
        assert_eq!(key_project("k-default-ti").await, "default");

        let solo_proj_id = key_project("k-solo").await;
        assert_ne!(solo_proj_id, "default");
        let (solo_name, solo_allow_all, solo_overrides): (String, bool, String) = sqlx::query_as(
            "SELECT name, allow_all_models, feature_overrides_json FROM projects WHERE id = ?",
        )
        .bind(&solo_proj_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(solo_name, "Solo App");
        assert!(!solo_allow_all);
        let solo_overrides_val: serde_json::Value = serde_json::from_str(&solo_overrides).unwrap();
        // Partial legacy transparent_injections must NOT emit disabling overrides
        // that would tighten explicit or MCP capability calls.
        assert_eq!(solo_overrides_val, serde_json::json!({}));
        let solo_models: Vec<String> = sqlx::query_scalar(
            "SELECT model_id FROM project_models WHERE project_id = ? ORDER BY model_id",
        )
        .bind(&solo_proj_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(solo_models, vec!["route-1"]);

        let c1_proj_id = key_project("k-cluster-1").await;
        let c2_proj_id = key_project("k-cluster-2").await;
        assert_eq!(c1_proj_id, c2_proj_id);
        assert_ne!(c1_proj_id, "default");
        let (cluster_name, cluster_allow_all, cluster_overrides): (String, bool, String) =
            sqlx::query_as(
                "SELECT name, allow_all_models, feature_overrides_json FROM projects WHERE id = ?",
            )
            .bind(&c1_proj_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(cluster_name, "Migrated Project #2");
        assert!(!cluster_allow_all);
        let cluster_overrides_val: serde_json::Value =
            serde_json::from_str(&cluster_overrides).unwrap();
        assert_eq!(
            cluster_overrides_val["history_recall"]["config"]["enabled"],
            serde_json::json!(true)
        );
        let cluster_models: Vec<String> = sqlx::query_scalar(
            "SELECT model_id FROM project_models WHERE project_id = ? ORDER BY model_id",
        )
        .bind(&c1_proj_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(cluster_models, vec!["route-1", "route-2"]);

        let collide_proj_id = key_project("k-collide").await;
        assert_ne!(collide_proj_id, "default");
        let collide_name: String = sqlx::query_scalar("SELECT name FROM projects WHERE id = ?")
            .bind(&collide_proj_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(collide_name, "default (2)");

        let collide_chain_proj_id = key_project("k-collide-chain").await;
        let collide_chain_name: String =
            sqlx::query_scalar("SELECT name FROM projects WHERE id = ?")
                .bind(&collide_chain_proj_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(collide_chain_name, "default (2) (2)");

        let blank_proj_id = key_project("k-blank").await;
        let blank_name: String = sqlx::query_scalar("SELECT name FROM projects WHERE id = ?")
            .bind(&blank_proj_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(blank_name, "Migrated Project #1");

        let fk_violations: Vec<(String, i64, String, i64)> =
            sqlx::query_as("PRAGMA foreign_key_check")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(fk_violations.is_empty(), "FK violations: {fk_violations:?}");
    }

    #[tokio::test]
    async fn postgres_v79_to_latest_stage_a_clusters_legacy_api_keys_and_drops_legacy_contract_when_configured()
     {
        let Some(url) = std::env::var("STRAVIA_TEST_POSTGRES_URL")
            .ok()
            .or_else(|| std::env::var("DB_URL").ok())
            .or_else(|| std::env::var("DATABASE_URL").ok())
        else {
            return;
        };
        let isolated = crate::test_support::IsolatedPostgresSchema::connect_through(
            &url,
            "stage_a_v79",
            79,
            2,
        )
        .await
        .unwrap();

        let result = tokio::spawn({
            let pool = isolated.pool.clone();
            async move {
                for (id, model_id, display_name) in [
                    ("route-1", "gpt-5", "GPT-5"),
                    ("route-2", "claude-4", "Claude 4"),
                    ("route-3", "gemini-2.5", "Gemini 2.5"),
                ] {
                    sqlx::query(
                        "INSERT INTO models (id, model_id, display_name) VALUES ($1, $2, $3)",
                    )
                    .bind(id)
                    .bind(model_id)
                    .bind(display_name)
                    .execute(&pool)
                    .await
                    .unwrap();
                }

                sqlx::query(
                    "INSERT INTO api_keys (id, token, name, allow_all_models, transparent_injection_enabled, transparent_injections, mcp_access_enabled)
                     VALUES ('k-default', 'sk-default', 'Default Key', TRUE, FALSE, '[]'::jsonb, FALSE)",
                )
                .execute(&pool)
                .await
                .unwrap();

                sqlx::query(
                    "INSERT INTO api_keys (id, token, name, allow_all_models, transparent_injection_enabled, transparent_injections, mcp_access_enabled)
                     VALUES ('k-default-ti', 'sk-default-ti', 'Default TI Key', TRUE, TRUE, '[\"web_search\",\"media_understanding\",\"media_generation\"]'::jsonb, FALSE)",
                )
                .execute(&pool)
                .await
                .unwrap();

                sqlx::query(
                    "INSERT INTO api_keys (id, token, name, allow_all_models, transparent_injection_enabled, transparent_injections, mcp_access_enabled)
                     VALUES ('k-solo', 'sk-solo', 'Solo App', FALSE, TRUE, '[\"web_search\"]'::jsonb, FALSE)",
                )
                .execute(&pool)
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO api_key_models (api_key_id, model_id) VALUES ('k-solo', 'route-1')",
                )
                .execute(&pool)
                .await
                .unwrap();

                for (id, tok, name) in [
                    ("k-cluster-1", "sk-cluster-1", "Cluster One"),
                    ("k-cluster-2", "sk-cluster-2", "Cluster Two"),
                ] {
                    sqlx::query(
                        "INSERT INTO api_keys (id, token, name, allow_all_models, transparent_injection_enabled, transparent_injections, mcp_access_enabled)
                         VALUES ($1, $2, $3, FALSE, TRUE, '[\"web_search\",\"media_understanding\",\"media_generation\",\"history_recall\"]'::jsonb, TRUE)",
                    )
                    .bind(id)
                    .bind(tok)
                    .bind(name)
                    .execute(&pool)
                    .await
                    .unwrap();
                    sqlx::query(
                        "INSERT INTO api_key_models (api_key_id, model_id) VALUES ($1, 'route-2')",
                    )
                    .bind(id)
                    .execute(&pool)
                    .await
                    .unwrap();
                    sqlx::query(
                        "INSERT INTO api_key_models (api_key_id, model_id) VALUES ($1, 'route-1')",
                    )
                    .bind(id)
                    .execute(&pool)
                    .await
                    .unwrap();
                }

                sqlx::query(
                    "INSERT INTO api_keys (id, token, name, allow_all_models, transparent_injection_enabled, transparent_injections, mcp_access_enabled)
                     VALUES ('k-collide', 'sk-collide', 'default', FALSE, FALSE, '[]'::jsonb, FALSE)",
                )
                .execute(&pool)
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO api_key_models (api_key_id, model_id) VALUES ('k-collide', 'route-3')",
                )
                .execute(&pool)
                .await
                .unwrap();

                migrate_postgres(&pool, None).await.unwrap();
                migrate_postgres(&pool, None).await.unwrap();

                let legacy_table_count: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM information_schema.tables
                     WHERE table_schema = current_schema() AND table_name = 'api_key_models'",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!(legacy_table_count, 0);

                let dropped_cols: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM information_schema.columns
                     WHERE table_schema = current_schema()
                       AND table_name = 'api_keys'
                       AND column_name IN ('allow_all_models', 'mcp_access_enabled', 'transparent_injections')",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!(dropped_cols, 0);

                let key_project = |key_id: &'static str| {
                    let pool = pool.clone();
                    async move {
                        sqlx::query_scalar::<_, String>(
                            "SELECT project_id FROM api_keys WHERE id = $1",
                        )
                        .bind(key_id)
                        .fetch_one(&pool)
                        .await
                        .unwrap()
                    }
                };
                assert_eq!(key_project("k-default").await, "default");
                assert_eq!(key_project("k-default-ti").await, "default");

                let solo_proj_id = key_project("k-solo").await;
                assert_ne!(solo_proj_id, "default");
                let (solo_name, solo_allow_all, solo_overrides): (String, bool, serde_json::Value) =
                    sqlx::query_as(
                        "SELECT name, allow_all_models, feature_overrides_json FROM projects WHERE id = $1",
                    )
                    .bind(&solo_proj_id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                assert_eq!(solo_name, "Solo App");
                assert!(!solo_allow_all);
                assert_eq!(solo_overrides, serde_json::json!({}));

                let c1_proj_id = key_project("k-cluster-1").await;
                let c2_proj_id = key_project("k-cluster-2").await;
                assert_eq!(c1_proj_id, c2_proj_id);
                let (cluster_name, cluster_allow_all, cluster_overrides): (
                    String,
                    bool,
                    serde_json::Value,
                ) = sqlx::query_as(
                    "SELECT name, allow_all_models, feature_overrides_json FROM projects WHERE id = $1",
                )
                .bind(&c1_proj_id)
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!(cluster_name, "Migrated Project #1");
                assert!(!cluster_allow_all);
                assert_eq!(
                    cluster_overrides["history_recall"]["config"]["enabled"],
                    serde_json::json!(true)
                );
                let cluster_models: Vec<String> = sqlx::query_scalar(
                    "SELECT model_id FROM project_models WHERE project_id = $1 ORDER BY model_id",
                )
                .bind(&c1_proj_id)
                .fetch_all(&pool)
                .await
                .unwrap();
                assert_eq!(cluster_models, vec!["route-1", "route-2"]);

                let collide_proj_id = key_project("k-collide").await;
                let collide_name: String =
                    sqlx::query_scalar("SELECT name FROM projects WHERE id = $1")
                        .bind(&collide_proj_id)
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                assert_eq!(collide_name, "default (2)");
            }
        })
        .await;
        isolated.close().await.unwrap();
        result.unwrap();
    }

    #[tokio::test]
    async fn sqlite_v94_to_v95_drops_project_expires_at() {
        let pool = sqlite_pool_through(94).await;
        sqlx::query(
            "INSERT INTO projects(id, name, description, is_default, is_enabled, expires_at, rpm_limit, spend_limit_nanos, allow_all_models, icon) \
             VALUES ('p-exp', 'Legacy Expiring', 'desc', 0, 1, '2030-01-01T00:00:00Z', 60, 5000000000, 1, 'rocket')",
        )
        .execute(&pool)
        .await
        .unwrap();

        migrate_sqlite(&pool, None).await.unwrap();
        migrate_sqlite(&pool, None).await.unwrap();

        let has_expires_at: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info('projects') WHERE name = 'expires_at'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(has_expires_at, 0);

        let preserved: (String, String, bool, Option<i32>, Option<i64>, String) = sqlx::query_as(
            "SELECT name, description, is_enabled, rpm_limit, spend_limit_nanos, icon FROM projects WHERE id = 'p-exp'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            preserved,
            (
                "Legacy Expiring".to_string(),
                "desc".to_string(),
                true,
                Some(60),
                Some(5_000_000_000),
                "rocket".to_string()
            )
        );
    }

    #[tokio::test]
    async fn postgres_v94_to_v95_drops_project_expires_at_when_configured() {
        let Some(url) = std::env::var("STRAVIA_TEST_POSTGRES_URL")
            .ok()
            .or_else(|| std::env::var("DB_URL").ok())
            .or_else(|| std::env::var("DATABASE_URL").ok())
        else {
            return;
        };
        let isolated = crate::test_support::IsolatedPostgresSchema::connect_through(
            &url,
            "drop_project_expires_at_v95",
            94,
            2,
        )
        .await
        .unwrap();

        let result = tokio::spawn({
            let pool = isolated.pool.clone();
            async move {
                sqlx::query(
                    "INSERT INTO projects(id, name, description, is_default, is_enabled, expires_at, rpm_limit, spend_limit_nanos, allow_all_models, icon) \
                     VALUES ('p-exp', 'Legacy Expiring', 'desc', FALSE, TRUE, '2030-01-01T00:00:00Z'::timestamptz, 60, 5000000000, TRUE, 'rocket')",
                )
                .execute(&pool)
                .await
                .unwrap();

                migrate_postgres(&pool, None).await.unwrap();
                migrate_postgres(&pool, None).await.unwrap();

                let has_expires_at: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM information_schema.columns \
                     WHERE table_schema = current_schema() AND table_name = 'projects' AND column_name = 'expires_at'",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!(has_expires_at, 0);

                let preserved: (String, String, bool, Option<i32>, Option<i64>, String) = sqlx::query_as(
                    "SELECT name, description, is_enabled, rpm_limit, spend_limit_nanos, icon FROM projects WHERE id = 'p-exp'",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!(
                    preserved,
                    (
                        "Legacy Expiring".to_string(),
                        "desc".to_string(),
                        true,
                        Some(60),
                        Some(5_000_000_000),
                        "rocket".to_string()
                    )
                );
            }
        })
        .await;
        isolated.close().await.unwrap();
        result.unwrap();
    }

    #[tokio::test]
    async fn packed_migrators_match_sqlx_directory_source() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        for (label, packed, dir) in [
            (
                "sqlite",
                &*super::SQLITE_MIGRATOR,
                root.join("migrations/sqlite"),
            ),
            (
                "postgres",
                &*super::POSTGRES_MIGRATOR,
                root.join("migrations/postgres"),
            ),
        ] {
            let expected = sqlx::migrate::Migrator::new(dir).await.unwrap();
            assert_eq!(
                packed.migrations.len(),
                expected.migrations.len(),
                "{label} migration count mismatch"
            );
            for (actual, want) in packed.migrations.iter().zip(expected.migrations.iter()) {
                assert_eq!(actual.version, want.version, "{label} version mismatch");
                assert_eq!(
                    actual.description, want.description,
                    "{label} description mismatch for v{}",
                    want.version
                );
                assert_eq!(
                    actual.migration_type, want.migration_type,
                    "{label} type mismatch for v{}",
                    want.version
                );
                assert_eq!(
                    actual.sql.as_str(),
                    want.sql.as_str(),
                    "{label} SQL mismatch for v{}",
                    want.version
                );
                assert_eq!(
                    actual.checksum, want.checksum,
                    "{label} checksum mismatch for v{}",
                    want.version
                );
                assert_eq!(
                    actual.no_tx, want.no_tx,
                    "{label} no_tx mismatch for v{}",
                    want.version
                );
            }
        }
    }
}
