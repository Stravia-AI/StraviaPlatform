//! 两种 v1 源共用隔离的 PG 临时表。传输只使用 text/null（bytea 用 hex），
//! 包括 NUMERIC 和 nanos，避免 JSON 数值/浮点中转。只在目标连接执行转换。
use super::{MigrationError, MigrationSource, Pg, Progress, exec};
use serde_json::json;
pub const SQLITE_EE: &str =
    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='_stravia_ee_migrations')";
pub const EE_SOURCE: &str = "EE source requires the EE migration tool";
pub const V1_LAST: i64 = 112;
pub fn sqlite_baseline() -> sqlx::migrate::Migrator {
    let migrations = sqlx::migrate!("../stravia-core/migrations/sqlite");
    sqlx::migrate::Migrator::with_migrations(
        migrations
            .iter()
            .filter(|m| m.version <= V1_LAST)
            .cloned()
            .collect(),
    )
}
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
#[derive(Debug, serde::Serialize, sqlx::FromRow)]
pub struct InvalidAttempts {
    #[serde(skip_serializing)]
    pub invalid_rows: i64,
    backend_kind: i64,
    image_count: i64,
    input_characters: i64,
    audio_duration_ms: i64,
    backend_identity_contract: i64,
}
impl std::fmt::Display for InvalidAttempts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "target_attempt_observations: {} rows violate legacy NOT VALID checks (backend identity, image_count, input_characters, audio_duration_ms)",
            self.invalid_rows
        )
    }
}
impl std::error::Error for InvalidAttempts {}

const DIRTY: &str = "WITH checks AS (
 SELECT backend_kind NOT IN ('worker','provider') AS bad_kind,
 image_count<0 AS bad_image, input_characters<0 AS bad_input, audio_duration_ms<0 AS bad_audio, NOT (
 (backend_kind='provider' AND provider_id IS NOT NULL AND provider_name IS NOT NULL AND worker_id IS NULL AND worker_name IS NULL AND engine_id IS NULL) OR
 (backend_kind='worker' AND provider_id IS NULL AND provider_name IS NULL AND coalesce(length(trim(worker_id)),0)>0 AND coalesce(length(trim(worker_name)),0)>0 AND coalesce(length(trim(engine_id)),0)>0)) AS bad_identity
 FROM target_attempt_observations)
 SELECT count(*) AS invalid_rows, count(*) FILTER(WHERE bad_kind) AS backend_kind,
 count(*) FILTER(WHERE bad_image) AS image_count, count(*) FILTER(WHERE bad_input) AS input_characters,
 count(*) FILTER(WHERE bad_audio) AS audio_duration_ms, count(*) FILTER(WHERE bad_identity) AS backend_identity_contract
 FROM checks WHERE bad_kind OR bad_image OR bad_input OR bad_audio OR bad_identity";
impl Source {
    pub async fn open(source: MigrationSource<'_>) -> Result<(Self, bool)> {
        let (mut src, migrations, history) = match source {
            MigrationSource::Postgres(url) => {
                let mut db = PgConnection::connect(url)
                    .await
                    .map_err(|_| MigrationError::database("Cannot connect to source PostgreSQL"))?;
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
                    "{EE_SOURCE}"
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
            }
            MigrationSource::Sqlite(path) => {
                // immutable 不会回放 WAL 或热日志。只允许已停写并完成 checkpoint 的快照。
                let path = path.canonicalize().context("Cannot locate SQLite source")?;
                for suffix in ["-wal", "-journal"] {
                    let mut sidecar = path.as_os_str().to_owned();
                    sidecar.push(suffix);
                    match std::fs::metadata(sidecar) {
                        Ok(meta) => ensure!(
                            meta.is_file() && meta.len() == 0,
                            "Nonempty SQLite {suffix}: stop writers, recover with the v1 binary and run PRAGMA wal_checkpoint(TRUNCATE) before retrying"
                        ),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e).context("Cannot inspect SQLite journal"),
                    }
                }
                let mut db = SqliteConnection::connect_with(
                    &SqliteConnectOptions::new()
                        .filename(path)
                        .read_only(true)
                        .immutable(true),
                )
                .await
                .context("Cannot open read-only SQLite source")?;
                sqlx::query("BEGIN").execute(&mut db).await?;
                ensure!(
                    !sqlx::query_scalar::<_, bool>(SQLITE_EE)
                        .fetch_one(&mut db)
                        .await?,
                    "{EE_SOURCE}"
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
                (Self::Sqlite(db), sqlite_baseline(), rows)
            }
        };
        // v0.8.5（0111）尚未包含 0112 新增的唯一一张表。
        let release = matches!(src, Self::Pg(_)) && history.last().is_some_and(|row| row.0 == 111);
        let last = if release { 111 } else { V1_LAST };
        ensure!(
            history.len() == migrations.iter().filter(|m| m.version <= last).count()
                && history
                    .iter()
                    .zip(migrations.iter())
                    .all(|((v, ok, checksum), m)| *ok
                        && *v == m.version
                        && (matches!(src, Self::Sqlite(_))
                            || checksum.as_slice() == m.checksum.as_ref())),
            "{UPGRADE}"
        );
        let dirty: InvalidAttempts = match &mut src {
            Self::Pg(db) => sqlx::query_as(DIRTY).fetch_one(db).await?,
            Self::Sqlite(db) => sqlx::query_as(DIRTY).fetch_one(db).await?,
        };
        if dirty.invalid_rows > 0 {
            let mut error = MigrationError::dirty(dirty.to_string(), "target_attempt_observations");
            if let MigrationError::DirtyData { report, .. } = &mut error {
                report
                    .details
                    .insert("invalid_rows".into(), json!(dirty.invalid_rows));
                report.details.insert("violations".into(), json!(dirty));
            }
            bail!(error);
        }
        // 相同起点按 id 可确定先后，但 v2 WITHOUT OVERLAPS 不允许把较早的计划写为空区间。
        ensure!(
            src.count(
                "SELECT count(*) FROM (SELECT provider_id,effective_from FROM provider_cost_plans
            GROUP BY provider_id,effective_from HAVING count(*)>1) duplicates"
            )
            .await?
                == 0,
            MigrationError::dirty(
                "provider_cost_plans: duplicate effective_from for one provider would create an empty v2 time range".into(),
                "provider_cost_plans"
            )
        );
        let skip_fingerprints = release
            && src
                .count("SELECT count(to_regclass('public.provider_model_fingerprints'))")
                .await?
                == 0;
        Ok((src, skip_fingerprints))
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
    pub async fn stage(
        &mut self,
        target: &mut Pg,
        table: &str,
        progress: &mut Progress<'_>,
    ) -> Result<Vec<String>> {
        progress.check()?;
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
        exec(target, format!("CREATE TEMP TABLE v1_{table} ({defs})")).await?;
        let fields = expr.join(",");
        let insert = format!(
            "INSERT INTO v1_{table} SELECT {} FROM unnest($1::text[]::jsonb[]) AS a(j)",
            (0..cols.len())
                .map(|i| format!("j->>{i}"))
                .collect::<Vec<_>>()
                .join(",")
        );
        // 两种驱动都只执行一次 SELECT，避免每批重算聚合视图。BoxStream 直接按需轮询。
        let mut stream = match self {
            Self::Pg(db) => sqlx::query_scalar::<_, String>(Safe(format!(
                "SELECT json_build_array({fields})::text FROM public.{table}"
            )))
            .fetch(db),
            Self::Sqlite(db) => sqlx::query_scalar::<_, String>(Safe(format!(
                "SELECT json_array({fields}) FROM main.{table}"
            )))
            .fetch(db),
        };
        let mut rows = Vec::with_capacity(512);
        loop {
            let next = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx))
                .await
                .transpose()?;
            let done = next.is_none();
            if let Some(row) = next {
                rows.push(row);
            }
            if !rows.is_empty() && (done || rows.len() == 512) {
                progress.check()?;
                sqlx::query(Safe(insert.clone()))
                    .bind(&rows)
                    .execute(&mut *target)
                    .await?;
                rows.clear();
            }
            if done {
                break;
            }
        }
        Ok(cols)
    }
}
