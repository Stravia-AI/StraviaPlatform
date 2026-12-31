//! 源校验及复杂类型的隔离投影。SQLite BLOB 保持原始字节，数字不经 JSON。
use super::{MigrationError, MigrationSource, Pg, Progress};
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
use super::{copy, preflight};
use anyhow::{Context, Result, bail, ensure};
use futures::TryStreamExt;
use sqlx::{
    AssertSqlSafe as Safe, Connection, Row, SqliteConnection, sqlite::SqliteConnectOptions,
};
use std::collections::BTreeMap;

pub type Schema = BTreeMap<String, Vec<String>>;
pub enum Source {
    Pg(Pg),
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
pub fn sqlite_options(path: &std::path::Path) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .immutable(true)
        .pragma("cache_size", "-65536")
        .pragma("mmap_size", "536870912")
}
const PG_SETTINGS: &str = "SET LOCAL search_path=public; SET LOCAL timezone='UTC'; SET LOCAL DateStyle='ISO, YMD'; SET LOCAL bytea_output='hex'";
#[derive(Clone)]
pub enum Reader {
    Pg(String, String),
    Sqlite(std::path::PathBuf),
}
impl Reader {
    pub async fn open(self) -> Result<Source> {
        Ok(match self {
            Self::Sqlite(path) => {
                Source::Sqlite(SqliteConnection::connect_with(&sqlite_options(&path)).await?)
            }
            Self::Pg(url, snapshot) => {
                let mut db = Pg::connect(&url).await?;
                crate::exec(&mut db,format!("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; SET TRANSACTION SNAPSHOT {snapshot}; {PG_SETTINGS}")).await?;
                Source::Pg(db)
            }
        })
    }
}
impl Source {
    pub async fn reader(&mut self, pg_url: Option<&str>) -> Result<Reader> {
        Ok(match self {
            Self::Sqlite(db) => {
                let path: String =
                    sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name='main'")
                        .fetch_one(db)
                        .await?;
                Reader::Sqlite(path.into())
            }
            Self::Pg(db) => Reader::Pg(
                pg_url.context("missing source URL")?.to_owned(),
                sqlx::query_scalar("SELECT quote_literal(pg_export_snapshot())")
                    .fetch_one(db)
                    .await?,
            ),
        })
    }
    pub async fn open(source: MigrationSource<'_>) -> Result<(Self, bool)> {
        let (mut src, migrations, history) = match source {
            MigrationSource::Postgres(url) => {
                let mut db = Pg::connect(url)
                    .await
                    .map_err(|_| MigrationError::database("Cannot connect to source PostgreSQL"))?;
                crate::exec(
                    &mut db,
                    format!("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; {PG_SETTINGS}"),
                )
                .await?;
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
            MigrationSource::Sqlite(path, sqlite) => {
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
                let mut db = SqliteConnection::connect_with(&sqlite_options(&path))
                    .await
                    .context("Cannot open read-only SQLite source")?;
                sqlx::query("BEGIN").execute(&mut db).await?;
                ensure!(
                    !sqlx::query_scalar::<_, bool>(SQLITE_EE)
                        .fetch_one(&mut db)
                        .await?,
                    "{EE_SOURCE}"
                );
                sqlite.check_history(&mut db).await.context(UPGRADE)?;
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
    pub async fn export_fts(
        &mut self,
        target: &mut Pg,
        staging: crate::Staging,
        progress: &mut Progress<'_>,
    ) -> Result<Vec<serde_json::Value>> {
        let Self::Sqlite(db) = self else {
            return Ok(vec![]);
        };
        let path: String =
            sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name='main'")
                .fetch_one(&mut *db)
                .await?;
        let total: i64 = sqlx::query_scalar("SELECT count(*) FROM history_search_segments")
            .fetch_one(db)
            .await?;
        crate::fts::export(target, path.into(), total as u64, staging, progress).await
    }
    pub async fn stage(
        &mut self,
        target: &mut Pg,
        table: &str,
        progress: &mut Progress<'_>,
        staging: crate::Staging,
    ) -> Result<Vec<String>> {
        progress.check()?;
        let cols = self.columns(table).await?;
        let sqlite = matches!(self, Self::Sqlite(_));
        let fts = sqlite && table == "history_search_segments";
        let blob = |c: &str| {
            sqlite
                && matches!(
                    (table, c),
                    ("turn_node_payloads", "payload")
                        | ("history_markers", "segment_payload")
                        | ("observation_events", "attrs" | "envelope")
                )
        };
        let expr = cols
            .iter()
            .map(|c| match self {
                Self::Pg(_) => format!("\"{c}\"::text"),
                Self::Sqlite(_) if blob(c) => format!("\"{c}\""),
                Self::Sqlite(_) => format!(
                    "CASE typeof(\"{c}\")
                 WHEN 'blob' THEN '\\x'||hex(\"{c}\")
                 WHEN 'real' THEN printf('%!.17g',\"{c}\") ELSE CAST(\"{c}\" AS TEXT) END"
                ),
            })
            .collect::<Vec<_>>();
        let defs = cols
            .iter()
            .map(|c| {
                format!(
                    "\"{c}\" {} STORAGE EXTERNAL",
                    if blob(c) { "bytea" } else { "text" }
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        let raw = if fts { "segment_meta" } else { table };
        staging
            .ddl(
                target,
                format!("CREATE TEMP TABLE _stravia_v1_{raw} ({defs}, _source_row bigint)"),
            )
            .await?;
        let fields = expr.join(",");
        if let Self::Pg(db) = self {
            let mut src=db.copy_out_raw(&format!("COPY (SELECT {fields},row_number() OVER () FROM public.{table}) TO STDOUT (FORMAT binary)")).await?;
            let mut dst = target
                .copy_in_raw(&format!(
                    "COPY _stravia_v1_{raw} FROM STDIN (FORMAT binary)"
                ))
                .await?;
            while let Some(bytes) = src.try_next().await? {
                progress.check()?;
                dst.send(bytes).await?;
            }
            dst.finish().await?;
            if table == "contents" {
                // stage 也允许在独立会话中直接调用，ON COMMIT DROP 映射须跨批有效。
                let mut tx = target.begin().await?;
                let cancelled = progress.cancelled;
                stravia_db::baseline::stage_content_digests(&mut tx, true, || {
                    copy::check(cancelled)
                })
                .await?;
                tx.commit().await?;
            }
            return Ok(cols);
        }
        if let Self::Sqlite(db) = self {
            let has_rowid: bool = sqlx::query_scalar("SELECT type='table' AND wr=0 FROM pragma_table_list WHERE schema='main' AND name=?")
                    .bind(table).fetch_one(&mut *db).await?;
            let locator = if has_rowid {
                "rowid"
            } else {
                "row_number() OVER ()"
            };
            let keys: Vec<i64> = if has_rowid {
                Vec::new()
            } else {
                sqlx::query_scalar("SELECT cid FROM pragma_table_info(?) WHERE pk>0 ORDER BY pk")
                    .bind(table)
                    .fetch_all(&mut *db)
                    .await?
            };
            let names = &cols;
            let mut stream =
                sqlx::query(Safe(format!("SELECT {locator},{fields} FROM main.{table}"))).fetch(db);
            let mut dst = target
                .copy_in_raw(&format!(
                    "COPY _stravia_v1_{raw} FROM STDIN (FORMAT binary)"
                ))
                .await?;
            let mut buf = copy::HEADER.to_vec();
            let mut count = 0;
            while let Some(r) = stream.try_next().await? {
                let id: i64 = r.try_get(0)?;
                let dirty = |col: &str, category: &str| {
                    if has_rowid {
                        return preflight::row(table, col, category, id);
                    }
                    // WITHOUT ROWID 的复合键可能本身就有坏字节；只报告可读键分量和快照行号。
                    let mut key = serde_json::Map::new();
                    for &index in &keys {
                        let i = index as usize;
                        if let Ok(s) = r.try_get_unchecked::<&str, _>(i + 1)
                            && !s.contains('\0')
                        {
                            key.insert(names[i].clone(), json!(s));
                        }
                    }
                    preflight::violation(
                        table,
                        col,
                        category,
                        json!({"row_number":id,"primary_key":key}),
                    )
                };
                buf.extend(i16::try_from(names.len() + 1)?.to_be_bytes());
                for (i, col) in names.iter().enumerate() {
                    let bytes: Option<&[u8]> = r.try_get_unchecked(i + 1)?;
                    if blob(col) {
                        copy::field(&mut buf, bytes)?;
                        continue;
                    }
                    let value = bytes
                        .map(std::str::from_utf8)
                        .transpose()
                        .map_err(|_| dirty(col, "invalid_utf8"))?;
                    if value.is_some_and(|s| s.contains('\0')) {
                        bail!(dirty(col, "nul"));
                    }
                    copy::field(&mut buf, bytes)?;
                }
                copy::field(&mut buf, Some(&id.to_be_bytes()))?;
                count += 1;
                if count == 4096 || buf.len() >= 1 << 20 {
                    progress.check()?;
                    dst.send(&buf[..]).await?;
                    buf.clear();
                    count = 0;
                }
            }
            buf.extend(copy::END);
            dst.send(&buf[..]).await?;
            dst.finish().await?;
        }
        let mut cols = cols;
        if fts {
            staging.ddl(target,"CREATE TEMP VIEW _stravia_v1_history_search_segments AS SELECT s.*,coalesce(f.tokens,'') tokens FROM _stravia_v1_segment_meta s LEFT JOIN _stravia_v1_fts_segments f ON f.doc=s.id::bigint".into()).await?;
            cols.push("tokens".into());
        }
        Ok(cols)
    }
}
