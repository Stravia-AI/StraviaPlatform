//! 两种 v1 源共用隔离的 PG 临时表。传输只使用 text/null（bytea 用 hex），
//! 包括 NUMERIC 和 nanos，避免 JSON 数值/浮点中转。只在目标连接执行转换。
use super::{Args, Pg, exec};
use anyhow::{Context, Result, bail, ensure};
use sqlx::{AssertSqlSafe as Safe, PgConnection, SqliteConnection, sqlite::SqliteConnectOptions};
use std::collections::BTreeMap;

pub type Schema = BTreeMap<String, Vec<String>>;
pub enum Source {
    Pg(PgConnection<'static>),
    Sqlite(SqliteConnection<'static>),
}
const UPGRADE: &str =
    "Incomplete or incompatible v1 migrations; run the latest v1 binary before migrating";
#[derive(Debug)]
pub struct InvalidAttempts(pub i64);
impl std::fmt::Display for InvalidAttempts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "target_attempt_observations: {} rows violate legacy NOT VALID checks (backend identity, image_count, input_characters, audio_duration_ms)",
            self.0
        )
    }
}
impl std::error::Error for InvalidAttempts {}

const DIRTY: &str = "SELECT count(*) FROM target_attempt_observations
 WHERE backend_kind NOT IN ('worker','provider') OR image_count<0 OR input_characters<0 OR audio_duration_ms<0 OR NOT (
 (backend_kind='provider' AND provider_id IS NOT NULL AND provider_name IS NOT NULL AND worker_id IS NULL AND worker_name IS NULL AND engine_id IS NULL) OR
 (backend_kind='worker' AND provider_id IS NULL AND provider_name IS NULL AND coalesce(length(trim(worker_id)),0)>0 AND coalesce(length(trim(worker_name)),0)>0 AND coalesce(length(trim(engine_id)),0)>0))";
impl Source {
    pub async fn open(args: &Args) -> Result<Self> {
        let (mut src, migrations, history) = if let Some(url) = &args.source_pg_url {
            let mut db = PgConnection::connect(url)
                .await
                .map_err(|_| anyhow::anyhow!("Cannot connect to source PostgreSQL"))?;
            sqlx::raw_sql("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;
                SET LOCAL search_path=public;
                SET LOCAL timezone='UTC'; SET LOCAL DateStyle='ISO, YMD'; SET LOCAL bytea_output='hex'")
                .execute(&mut db).await?;
            ensure!(
                !sqlx::query_scalar::<_, bool>(
                    "SELECT to_regclass('public._stravia_ee_migrations') IS NOT NULL"
                )
                .fetch_one(&mut db)
                .await?,
                "EE source requires the EE migration tool"
            );
            let rows = sqlx::query_as::<_, (i64, bool, Vec<u8>)>(
                "SELECT version,success,checksum FROM public._sqlx_migrations ORDER BY version",
            )
            .fetch_all(&mut db)
            .await
            .context(UPGRADE)?;
            (
                Self::Pg(db),
                sqlx::migrate!("../stravia-core/migrations/postgres"),
                rows,
            )
        } else {
            let path = args
                .source_sqlite
                .as_ref()
                .context("Missing SQLite source")?;
            let mut db = SqliteConnection::connect_with(
                &SqliteConnectOptions::new().filename(path).read_only(true),
            )
            .await
            .context("Cannot open read-only SQLite source")?;
            sqlx::query("BEGIN").execute(&mut db).await?;
            ensure!(
                !sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='_stravia_ee_migrations')"
                )
                .fetch_one(&mut db)
                .await?,
                "EE source requires the EE migration tool"
            );
            stravia_core::migrations::check_sqlite_source_history(&mut db)
                .await
                .context(UPGRADE)?;
            let rows = sqlx::query_as::<_, (i64, bool, Vec<u8>)>(
                "SELECT version,success,checksum FROM _sqlx_migrations ORDER BY version",
            )
            .fetch_all(&mut db)
            .await
            .context(UPGRADE)?;
            (
                Self::Sqlite(db),
                sqlx::migrate!("../stravia-core/migrations/sqlite"),
                rows,
            )
        };
        ensure!(
            history.len() == migrations.iter().count()
                && history
                    .iter()
                    .zip(migrations.iter())
                    .all(|((v, ok, checksum), m)| *ok
                        && *v == m.version
                        && (matches!(src, Self::Sqlite(_))
                            || checksum.as_slice() == m.checksum.as_ref())),
            "{UPGRADE}"
        );
        let dirty = src.count(DIRTY).await?;
        if dirty > 0 {
            bail!(InvalidAttempts(dirty));
        }
        ensure!(
            src.count("SELECT count(*) FROM provider_model_fingerprints")
                .await?
                == 0,
            "provider_model_fingerprints: no CE v2 destination for v1 migration 0112; migration stopped"
        );
        Ok(src)
    }
    async fn count(&mut self, q: &'static str) -> Result<i64> {
        Ok(match self {
            Self::Pg(db) => sqlx::query_scalar(q).fetch_one(db).await?,
            Self::Sqlite(db) => sqlx::query_scalar(q).fetch_one(db).await?,
        })
    }
    async fn columns(&mut self, table: &str) -> Result<Vec<String>> {
        let mut cols: Vec<String> = match self {
            Self::Pg(db)=>sqlx::query_scalar("SELECT attname::text FROM pg_attribute
                WHERE attrelid=to_regclass('public.'||$1) AND attnum>0 AND NOT attisdropped ORDER BY attnum")
                .bind(table).fetch_all(db).await?,
            Self::Sqlite(db)=>sqlx::query_scalar("SELECT name FROM pragma_table_info(?) ORDER BY cid")
                .bind(table).fetch_all(db).await?
        };
        ensure!(!cols.is_empty(), "missing v1 table: {table}");
        for col in &mut cols {
            col.make_ascii_lowercase();
            ensure!(
                col.bytes()
                    .all(|b| b.is_ascii_lowercase() || b == b'_' || b.is_ascii_digit()),
                "unexpected v1 column in {table}"
            );
        }
        Ok(cols)
    }
    pub async fn stage(&mut self, target: &mut Pg, table: &str) -> Result<Vec<String>> {
        let mut cols = self.columns(table).await?;
        let mut expr = cols
            .iter()
            .map(|c| match self {
                Self::Pg(_) => format!("\"{c}\"::text"),
                Self::Sqlite(_) => format!(
                    "CASE typeof(\"{c}\")
                 WHEN 'blob' THEN '\\x'||hex(\"{c}\")
                 WHEN 'real' THEN printf('%!.17g',\"{c}\") ELSE CAST(\"{c}\" AS TEXT) END"
                ),
            })
            .collect::<Vec<_>>();
        if table == "history_search_segments"
            && let Self::Sqlite(db) = self
        {
            // FTS5 contentless 索引只公开词位，不从原始对话重新推断检索内容。
            sqlx::raw_sql("CREATE VIRTUAL TABLE temp.vocab USING fts5vocab(main,history_search_segments_fts,instance);
 CREATE TEMP TABLE vectors AS SELECT doc,group_concat(quote(term)||':'||(offset+1),' ' ORDER BY offset) AS terms FROM vocab GROUP BY doc;
 CREATE UNIQUE INDEX temp.vectors_doc ON vectors(doc)").execute(&mut *db).await?;
            cols.push("tokens".into());
            expr.push(
                "coalesce((SELECT terms FROM vectors WHERE doc=history_search_segments.id),'')"
                    .into(),
            );
        }
        let defs = cols
            .iter()
            .map(|c| format!("\"{c}\" text"))
            .collect::<Vec<_>>()
            .join(",");
        exec(
            target,
            format!("CREATE TEMP TABLE v1_{table} ({defs}) ON COMMIT DROP"),
        )
        .await?;
        let fields = expr.join(",");
        let insert = format!(
            "INSERT INTO v1_{table} SELECT {} FROM unnest($1::text[]::jsonb[]) AS a(j)",
            (0..cols.len())
                .map(|i| format!("j->>{i}"))
                .collect::<Vec<_>>()
                .join(",")
        );
        if let Self::Pg(db) = self {
            sqlx::query(Safe(format!("DECLARE batch NO SCROLL CURSOR FOR SELECT json_build_array({fields})::text FROM public.{table}"))).execute(db).await?;
        }
        let mut offset = 0;
        loop {
            let rows: Vec<String> = match self {
                Self::Pg(db) => {
                    sqlx::query_scalar("FETCH 512 FROM batch")
                        .fetch_all(db)
                        .await?
                }
                Self::Sqlite(db) => {
                    sqlx::query_scalar(Safe(format!(
                        "SELECT json_array({fields}) FROM main.{table} LIMIT 512 OFFSET ?"
                    )))
                    .bind(offset)
                    .fetch_all(db)
                    .await?
                }
            };
            if rows.is_empty() {
                break;
            }
            let count = rows.len();
            offset += count as i64;
            sqlx::query(Safe(insert.clone()))
                .bind(rows)
                .execute(&mut *target)
                .await?;
            if count < 512 {
                break;
            }
        }
        if let Self::Pg(db) = self {
            sqlx::query("CLOSE batch").execute(db).await?;
        }
        Ok(cols)
    }
}
