//! Self-contained SQLite / PostgreSQL test database harness for `stravia-observation` unit tests.

use std::path::Path;
use std::sync::Arc;

use sha2::{Digest, Sha256};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqliteOwnedBuf, SqlitePoolOptions};
use sqlx::{PgConnection, PgPool, SqlitePool};
use tokio::sync::{OnceCell, Semaphore};

static SQLITE_TEMPLATE: OnceCell<Vec<u8>> = OnceCell::const_new();
static PG_SCHEMA_DROP_SEMAPHORE: Semaphore = Semaphore::const_new(4);

static SQLITE_MIGRATOR: sqlx::migrate::Migrator =
    sqlx::migrate!("../stravia-core/migrations/sqlite");
static POSTGRES_MIGRATOR: sqlx::migrate::Migrator =
    sqlx::migrate!("../stravia-core/migrations/postgres");

fn sqlite_template_cache_path() -> std::path::PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(b"stravia-observation-sqlite-v1");
    for m in SQLITE_MIGRATOR.iter() {
        hasher.update(m.version.to_le_bytes());
        hasher.update(m.checksum.as_ref());
    }
    let hex: String = hasher
        .finalize()
        .iter()
        .take(12)
        .map(|b| format!("{b:02x}"))
        .collect();
    std::env::temp_dir().join(format!("stravia-obs-sqlite-template-{hex}.db"))
}

async fn sqlite_template() -> anyhow::Result<&'static [u8]> {
    let bytes = SQLITE_TEMPLATE
        .get_or_try_init(|| async {
            let cache_path = sqlite_template_cache_path();
            if let Ok(cached) = std::fs::read(&cache_path)
                && !cached.is_empty()
            {
                return Ok::<Vec<u8>, anyhow::Error>(cached);
            }
            let pool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect("sqlite::memory:")
                .await?;
            SQLITE_MIGRATOR.run(pool.migration_pool()).await?;
            let mut conn = pool.acquire().await?;
            // Match `content_upgrade::run_sqlite`: migration 0037 leaves `turn_scopes`
            // for the Rust upgrade hook to rename under foreign_keys=ON.
            sqlx::query("PRAGMA foreign_keys = ON")
                .execute(&mut *conn)
                .await?;
            sqlx::query("ALTER TABLE turn_scopes RENAME TO content_scopes")
                .execute(&mut *conn)
                .await?;
            let snapshot = conn.serialize(None).await?;
            drop(conn);
            pool.close().await;
            let raw = snapshot.as_ref().to_vec();
            let tmp = cache_path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4().simple()));
            if std::fs::write(&tmp, &raw).is_ok() {
                let _ = std::fs::rename(&tmp, &cache_path);
                let _ = std::fs::remove_file(&tmp);
            }
            Ok(raw)
        })
        .await?;
    Ok(bytes.as_slice())
}

pub(crate) async fn run_sqlite_migrations(pool: &SqlitePool) -> anyhow::Result<()> {
    SQLITE_MIGRATOR.run(pool.migration_pool()).await?;
    Ok(())
}

pub(crate) async fn migrated_sqlite_pool() -> anyhow::Result<SqlitePool> {
    let template = sqlite_template().await?;
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .require_write_lease()
        .connect("sqlite::memory:")
        .await?;
    #[expect(
        clippy::disallowed_methods,
        reason = "sqlite3_deserialize 不能在事务内执行"
    )]
    let mut conn = pool.acquire_write().await?;
    conn.deserialize(None, SqliteOwnedBuf::try_from(template)?, false)
        .await?;
    conn.finish().await?;
    Ok(pool)
}

pub(crate) async fn migrated_sqlite_pool_unleased() -> anyhow::Result<SqlitePool> {
    let template = sqlite_template().await?;
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await?;
    let mut conn = pool.acquire().await?;
    conn.deserialize(None, SqliteOwnedBuf::try_from(template)?, false)
        .await?;
    drop(conn);
    Ok(pool)
}

pub(crate) async fn seed_sqlite_file_latest(database_path: &Path) -> anyhow::Result<()> {
    if let Some(parent) = database_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let template = sqlite_template().await?;
    std::fs::write(database_path, template)?;
    Ok(())
}

pub(crate) async fn migrated_sqlite_file_pool(data_dir: &Path) -> anyhow::Result<SqlitePool> {
    let db_dir = data_dir.join("database");
    std::fs::create_dir_all(&db_dir)?;
    let db_path = db_dir.join("stravia.db");
    if !db_path.exists() {
        seed_sqlite_file_latest(&db_path).await?;
    }
    let options = SqliteConnectOptions::new()
        .filename(&db_path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(std::time::Duration::from_secs(5))
        .statement_cache_capacity(256);
    Ok(SqlitePoolOptions::new()
        .max_connections(4)
        .require_write_lease()
        .connect_with(options)
        .await?)
}

pub(crate) fn noop_generations() -> Arc<dyn crate::seam::AncestorHistorySource> {
    Arc::new(crate::seam::NoopAncestorHistorySource)
}

fn strip_options_from_pg_url(url: &str) -> String {
    let Ok(mut parsed) = url::Url::parse(url) else {
        return url.to_owned();
    };
    let kept: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| k != "options")
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    parsed.set_query(None);
    if !kept.is_empty() {
        let mut pairs = parsed.query_pairs_mut();
        for (k, v) in kept {
            pairs.append_pair(&k, &v);
        }
    }
    parsed.into()
}

pub(crate) struct IsolatedPostgresSchema {
    pub pool: PgPool,
    schema: String,
    base_url: String,
}

// 空测试 schema 无历史内容要转换，但与 turn_chain::upgrade 一样，必须在
// 0033 删除旧节点之前移除 0007 为迁移保留的旧引用表及其外键。
async fn migrate_empty_postgres(pool: &PgPool) -> anyhow::Result<()> {
    let migrations = POSTGRES_MIGRATOR.migrations.as_ref();
    let prefix = migrations.partition_point(|migration| migration.version < 33);
    let prepare = sqlx::migrate::Migrator {
        migrations: std::borrow::Cow::Borrowed(&migrations[..prefix]),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    prepare.run(pool.migration_pool()).await?;
    sqlx::raw_sql("DROP TABLE turn_chain_legacy_refs; DROP TABLE turn_chain_legacy_contents;")
        .execute(pool)
        .await?;
    POSTGRES_MIGRATOR.run(pool.migration_pool()).await?;
    Ok(())
}

impl IsolatedPostgresSchema {
    pub async fn connect_latest(
        url: &str,
        prefix: &str,
        max_connections: u32,
    ) -> anyhow::Result<Self> {
        let base_url = strip_options_from_pg_url(url);
        let schema = format!("{prefix}_{}", uuid::Uuid::new_v4().simple());
        {
            let mut admin = PgConnection::connect(&base_url).await?;
            sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
                .execute(&mut admin)
                .await?;
            admin.close().await?;
        }
        let options: PgConnectOptions = base_url.parse()?;
        let pool = match PgPoolOptions::new()
            .max_connections(max_connections)
            .connect_with(options.options([
                ("search_path", schema.as_str()),
                ("synchronous_commit", "off"),
            ]))
            .await
        {
            Ok(pool) => pool,
            Err(error) => {
                Self::drop_schema_best_effort(&base_url, &schema).await;
                return Err(error.into());
            }
        };
        if let Err(error) = migrate_empty_postgres(&pool).await {
            pool.close().await;
            Self::drop_schema_best_effort(&base_url, &schema).await;
            return Err(error);
        }
        Ok(Self {
            pool,
            schema,
            base_url,
        })
    }

    pub fn schema(&self) -> &str {
        &self.schema
    }

    pub async fn close(self) -> anyhow::Result<()> {
        self.pool.close().await;
        let _permit = PG_SCHEMA_DROP_SEMAPHORE.acquire().await?;
        let mut admin = PgConnection::connect(&self.base_url).await?;
        let drop_res = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA IF EXISTS {} CASCADE",
            self.schema
        )))
        .execute(&mut admin)
        .await;
        let close_res = admin.close().await;
        drop_res?;
        close_res?;
        Ok(())
    }

    async fn drop_schema_best_effort(base_url: &str, schema: &str) {
        let Ok(_permit) = PG_SCHEMA_DROP_SEMAPHORE.acquire().await else {
            return;
        };
        if let Ok(mut admin) = PgConnection::connect(base_url).await {
            let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
                "DROP SCHEMA IF EXISTS {schema} CASCADE"
            )))
            .execute(&mut admin)
            .await;
            let _ = admin.close().await;
        }
    }
}
