//! 0087 → 0088: replay only retained checkpoints. The cursor and bucket credits
//! commit together under the migration lock; 0088 drops the cursor atomically
//! with the source view cutover. No key's current assignment is consulted.
use crate::startup_progress::report;

const PHASE: &str = "project_key_usage";
const LABEL: &str = "Updating project key usage";
const BYTE_LIMIT: i64 = 1 << 20;
const ROW_LIMIT: i64 = 512;

// The PK order allows seeking past even unpaired checkpoints without OFFSET
// over completed batches. Only lengths, not arbitrary labels, reach the client.
macro_rules! page {
    () => {
        " FROM stats_usage_checkpoints k
        WHERE source_kind IN ('turn','attempt') AND scope='api_key'
        AND (source_kind,source_id,scope,identity,bucket_start) > ($1,$2,'api_key',$3,$4)
        ORDER BY source_kind,source_id,scope,identity,bucket_start LIMIT "
    };
}

macro_rules! backend {
    ($name:ident, $connection:ty, $bytes:literal) => {
        pub(super) async fn $name(connection: &mut $connection) -> anyhow::Result<()> {
            report(PHASE, LABEL, 0, None);
            sqlx::query("CREATE TABLE IF NOT EXISTS project_key_usage_cursor (
                singleton INTEGER PRIMARY KEY CHECK(singleton=1), kind TEXT NOT NULL, id TEXT NOT NULL,
                key_id TEXT NOT NULL, bucket BIGINT NOT NULL, completed BIGINT NOT NULL, total BIGINT NOT NULL)")
                .execute(&mut *connection).await?;
            let saved: Option<(String,String,String,i64,i64,i64)> = sqlx::query_as(
                "SELECT kind,id,key_id,bucket,completed,total FROM project_key_usage_cursor")
                .fetch_optional(&mut *connection).await?;
            let (mut kind, mut id, mut key, mut bucket, mut completed, total) = match saved {
                Some(cursor) => cursor,
                None => {
                    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM stats_usage_checkpoints
                        WHERE source_kind IN ('turn','attempt') AND scope='api_key'").fetch_one(&mut *connection).await?;
                    (String::new(),String::new(),String::new(),0,0,count)
                }
            };
            report(PHASE,LABEL,completed as u64,Some(total as u64));
            while completed < total {
                // Include the fixed numeric columns plus both identities and nullable text.
                let sizes: Vec<i64> = sqlx::query_scalar(concat!("SELECT CAST(512 + ", $bytes, " AS BIGINT)",page!(),"$5"))
                    .bind(&kind).bind(&id).bind(&key).bind(bucket).bind(ROW_LIMIT)
                    .fetch_all(&mut *connection).await?;
                let mut bytes = 0;
                let mut rows = 0i64;
                for size in sizes {
                    if rows > 0 && bytes + size > BYTE_LIMIT { break; }
                    rows += 1;
                    bytes += size;
                }
                anyhow::ensure!(rows > 0, "missing project usage source checkpoints");
                let next: (String,String,String,i64) = sqlx::query_as(concat!(
                    "SELECT source_kind,source_id,identity,bucket_start",page!(),"1 OFFSET $5"))
                    .bind(&kind).bind(&id).bind(&key).bind(bucket).bind(rows-1)
                    .fetch_one(&mut *connection).await?;
                let mut tx = connection.begin().await?;
                sqlx::query(include_str!("project_key_usage.sql"))
                    .bind(&kind).bind(&id).bind(&key).bind(bucket).bind(rows)
                    .execute(&mut *tx).await?;
                (kind,id,key,bucket) = next;
                sqlx::query("INSERT INTO project_key_usage_cursor VALUES(1,$1,$2,$3,$4,$5,$6)
                    ON CONFLICT(singleton) DO UPDATE SET kind=excluded.kind,id=excluded.id,
                    key_id=excluded.key_id,bucket=excluded.bucket,completed=excluded.completed")
                    .bind(&kind).bind(&id).bind(&key).bind(bucket).bind(completed+rows).bind(total)
                    .execute(&mut *tx).await?;
                tx.commit().await?;
                completed += rows;
                report(PHASE,LABEL,completed as u64,Some(total as u64));
            }
            report("schema_migrations", "Applying database schema migrations", 0, None);
            Ok(())
        }
    };
}

backend!(sqlite, sqlx::SqliteConnection<'_>,
    "length(CAST(source_kind AS BLOB)) + length(CAST(source_id AS BLOB)) + length(CAST(identity AS BLOB)) + length(CAST(label AS BLOB)) + length(CAST(COALESCE(entity_id,'') AS BLOB))
    + COALESCE((SELECT length(CAST(p.identity AS BLOB)) FROM stats_usage_checkpoints p
        WHERE p.source_kind=k.source_kind AND p.source_id=k.source_id AND p.scope='project'
        AND p.bucket_start=k.bucket_start),0)"
);
backend!(postgres, sqlx::PgConnection<'_>,
    "octet_length(source_kind) + octet_length(source_id) + octet_length(identity) + octet_length(label) + octet_length(COALESCE(entity_id,''))
    + COALESCE((SELECT octet_length(p.identity) FROM stats_usage_checkpoints p
        WHERE p.source_kind=k.source_kind AND p.source_id=k.source_id AND p.scope='project'
        AND p.bucket_start=k.bucket_start),0)"
);
