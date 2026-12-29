//! SQLite 直传仅覆盖毫秒时间列。秒、微秒、ISO 及复杂聚合仍交给 mapping 投影。
use super::{END, Fingerprint, HEADER, check, field, text};
use crate::{Pg, Safe, mapping, preflight};
use anyhow::{Result, bail, ensure};
use futures::TryStreamExt;
use sqlx::{Row, SqliteConnection, ValueRef, sqlite::SqliteRow};
use std::sync::atomic::AtomicBool;

pub const DIRECT: &[&str] = &[
    "contents",
    "vendor_atomic_cells",
    "vendor_atomic_checkpoint_cells",
    "turn_node_contents",
    "history_marker_contents",
    "turn_node_markers",
    "vendor_atomic_lineages",
    "prompt_admissions",
    "vendor_atomic_checkpoints",
    "history_markers",
    "instance_window_counts",
    "turn_nodes",
    "model_turn_observations",
    "target_attempt_observations",
    "observation_tail_sources",
    "observation_events",
    "observation_event_contents",
];

pub const NODE_PARTS: &[&str] = &[
    "turn_node_payloads",
    "turn_node_retention",
    "turn_node_atomic_checkpoints",
    "turn_node_gc",
];

fn joins(table: &str) -> &'static str {
    match table {
        "turn_nodes" => {
            "LEFT JOIN turn_node_payloads p USING(node_pk) LEFT JOIN turn_node_retention r USING(node_pk) LEFT JOIN turn_node_atomic_checkpoints a USING(node_pk)"
        }
        "model_turn_observations" | "target_attempt_observations" | "observation_tail_sources" => {
            "LEFT JOIN interaction_observations i ON i.id=s.interaction_id"
        }
        "observation_events" => {
            "LEFT JOIN interaction_observations i ON i.id=s.interaction_id LEFT JOIN rejected_request_observations r ON r.id=s.rejection_id LEFT JOIN history_search_progress h ON h.interaction_id=s.interaction_id"
        }
        "observation_event_contents" => {
            "LEFT JOIN observation_events e ON e.sequence=s.sequence LEFT JOIN interaction_observations i ON i.id=e.interaction_id LEFT JOIN rejected_request_observations r ON r.id=e.rejection_id"
        }
        _ => "",
    }
}

fn expression(table: &str, col: &str, source: &[String]) -> Result<String> {
    Ok(match (table, col) {
        ("instance_window_counts", "shard_id") => "0",
        ("contents", "gc_candidate_at") => {
            "CASE WHEN s.id IN (SELECT content_id FROM content_gc) THEN 1 END"
        }
        ("history_markers", "gc_candidate_at") => {
            "CASE WHEN s.reference IN (SELECT reference FROM history_marker_gc) THEN 1 END"
        }
        ("turn_nodes", "gc_candidate_at") => {
            "CASE WHEN s.node_pk IN (SELECT node_pk FROM turn_node_gc) THEN 1 END"
        }
        ("turn_nodes", "payload") => "p.payload",
        ("turn_nodes", "deleting") => "coalesce(r.deleting,0)",
        ("turn_nodes", "atomic_checkpoint_principal") => "a.principal",
        ("turn_nodes", "atomic_checkpoint_id") => "a.checkpoint_id",
        ("observation_events", "partition_day") => {
            "coalesce(i.started_at,r.occurred_at,s.occurred_at)"
        }
        ("observation_event_contents", "partition_day") => {
            "coalesce(i.started_at,r.occurred_at,e.occurred_at)"
        }
        (_, "partition_day") => "i.started_at",
        ("observation_events", "commit_xid") => {
            "CASE WHEN s.sequence<=h.last_event_sequence THEN 0 ELSE 1 END"
        }
        _ => {
            let name = mapping::source_column(source, col)
                .ok_or_else(|| anyhow::anyhow!("missing mapping: {table}.{col}"))?;
            return Ok(format!("s.\"{name}\""));
        }
    }
    .to_owned())
}

const PG_EPOCH_MS: i64 = 946_684_800_000;
fn timestamp(ms: i64) -> Option<i64> {
    let us = ms.checked_sub(PG_EPOCH_MS)?.checked_mul(1000)?;
    (-211_813_488_000_000_000..9_223_371_331_200_000_000)
        .contains(&us)
        .then_some(us)
}

struct Encoder<'a> {
    table: &'a str,
    cols: Vec<(String, String)>,
    now: i64,
    xid: i64,
}
impl Encoder<'_> {
    fn encode(
        &self,
        row: &SqliteRow,
        json: Option<&[u8]>,
        buf: &mut Vec<u8>,
        fp: &mut Fingerprint,
    ) -> Result<()> {
        let start = buf.len();
        let id = fp.rows as i64 + 1;
        buf.extend(i16::try_from(self.cols.len())?.to_be_bytes());
        let mut generated = None;
        for (i, (name, ty)) in self.cols.iter().enumerate() {
            let is_null = row.try_get_raw(i)?.is_null();
            // 与 fingerprint 的 SELECT 保持原列序；摘要只比较跨事务稳定的状态。
            if name == "gc_candidate_at" || name == "commit_xid" {
                let (flag, value) = if name == "commit_xid" {
                    let tail = row.try_get::<i64, _>(i)? == 1;
                    (tail, Some(if tail { self.xid } else { 3 }))
                } else {
                    (!is_null, (!is_null).then_some(self.now))
                };
                generated = Some((buf.len(), value));
                field(buf, Some(&[u8::from(flag)]))?;
                continue;
            }
            if is_null {
                field(buf, None)?;
                continue;
            }
            let dirty = |kind| preflight::row(self.table, name, kind, id);
            match ty.as_str() {
                "bytea" => field(buf, Some(row.try_get::<&[u8], _>(i)?))?,
                "text" => field(
                    buf,
                    Some(text(row.try_get_unchecked(i)?, self.table, name, id)?),
                )?,
                "bigint" => field(buf, Some(&row.try_get::<i64, _>(i)?.to_be_bytes()))?,
                "integer" => field(
                    buf,
                    Some(
                        &i32::try_from(row.try_get::<i64, _>(i)?)
                            .map_err(|_| dirty("integer_range"))?
                            .to_be_bytes(),
                    ),
                )?,
                "smallint" => field(
                    buf,
                    Some(
                        &i16::try_from(row.try_get::<i64, _>(i)?)
                            .map_err(|_| dirty("smallint_range"))?
                            .to_be_bytes(),
                    ),
                )?,
                "boolean" => {
                    let flag = row.try_get::<i64, _>(i)?;
                    ensure!(matches!(flag, 0 | 1), dirty("invalid_boolean"));
                    field(buf, Some(&[flag as u8]))?;
                }
                "timestamp with time zone" => {
                    let us = timestamp(row.try_get(i)?).ok_or_else(|| dirty("timestamp_range"))?;
                    field(buf, Some(&us.to_be_bytes()))?;
                }
                "date" => {
                    let us = timestamp(row.try_get(i)?).ok_or_else(|| dirty("timestamp_range"))?;
                    field(
                        buf,
                        Some(&i32::try_from(us.div_euclid(86_400_000_000))?.to_be_bytes()),
                    )?;
                }
                "jsonb" => {
                    ensure!(json.is_some(), "missing canonical JSONB");
                    field(buf, json)?;
                }
                _ => bail!("unsupported direct column {}.{name}", self.table),
            }
        }
        fp.add(&buf[start..]);
        if let Some((offset, value)) = generated {
            // 将摘要用的 1 字节布尔字段替换成 COPY 用的时间戳、xid8 或 NULL。
            if let Some(value) = value {
                buf[offset..offset + 4].copy_from_slice(&8i32.to_be_bytes());
                buf.splice(offset + 4..offset + 5, value.to_be_bytes());
            } else {
                buf[offset..offset + 4].copy_from_slice(&(-1i32).to_be_bytes());
                buf.remove(offset + 4);
            }
        }
        Ok(())
    }
}

// call_payload 必须使用 PG 的 JSONB 解析、错误码与规范字节，不能用 serde 重序列化。
// 按 1 MiB / 4096 行分批，宽 segment_payload 不进入暂存表。每批复用同一导入事务。
async fn markers(
    db: &mut Pg,
    encoder: &Encoder<'_>,
    rows: &[SqliteRow],
    sql: Option<&str>,
    fp: &mut Fingerprint,
) -> Result<()> {
    let mut values = Vec::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        let v: Option<&[u8]> = row.try_get_unchecked("call_payload")?;
        let v = v
            .map(|b| {
                text(
                    b,
                    encoder.table,
                    "call_payload",
                    fp.rows as i64 + i as i64 + 1,
                )
            })
            .transpose()?;
        values.push(v.map(std::str::from_utf8).transpose()?);
    }
    let canonical:Vec<(Option<Vec<u8>>,Option<String>)>=sqlx::query_as("SELECT CASE WHEN pg_input_is_valid(v,'jsonb') THEN jsonb_send(v::jsonb) END, (pg_input_error_info(v,'jsonb')).sql_error_code FROM unnest($1::text[]) WITH ORDINALITY t(v,n) ORDER BY n").bind(values).fetch_all(&mut *db).await?;
    ensure!(
        canonical.len() == rows.len(),
        "marker JSONB row count mismatch"
    );
    let mut buf = HEADER.to_vec();
    for (row, (bytes, error)) in rows.iter().zip(canonical) {
        if let Some(code) = error {
            bail!(preflight::invalid_json(
                encoder.table,
                "call_payload",
                &code,
                fp.rows as i64 + 1
            ));
        }
        encoder.encode(row, bytes.as_deref(), &mut buf, fp)?;
    }
    if let Some(sql) = sql {
        buf.extend(END);
        let mut sink = db.copy_in_raw(sql).await?;
        sink.send(&buf[..]).await?;
        ensure!(
            sink.finish().await? == rows.len() as u64,
            "marker COPY row count mismatch"
        );
    }
    Ok(())
}

pub async fn direct(
    db: &mut Pg,
    src: &mut SqliteConnection<'_>,
    table: &str,
    migrate: bool,
    stop: &AtomicBool,
) -> Result<(String, Fingerprint)> {
    let cols:Vec<(String,String)>=sqlx::query_as("SELECT attname::text,format_type(atttypid,atttypmod) FROM pg_attribute WHERE attrelid=to_regclass($1) AND attnum>0 AND NOT attisdropped AND attgenerated='' AND attname NOT IN ('storage_kind','external_key') ORDER BY attnum").bind(table).fetch_all(&mut *db).await?;
    let source: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?)")
        .bind(table)
        .fetch_all(&mut *src)
        .await?;
    let mut fields = Vec::new();
    let mut names = Vec::new();
    for (name, _) in &cols {
        ensure!(
            name.bytes()
                .all(|b| b.is_ascii_lowercase() || b == b'_' || b.is_ascii_digit()),
            "unexpected column in {table}"
        );
        names.push(format!("\"{name}\""));
        fields.push(expression(table, name, &source)?);
    }
    let columns = names.join(",");
    let (now,plain):(i64,bool)=sqlx::query_as("SELECT (extract(epoch FROM now())*1000000)::bigint-946684800000000,relkind='r' FROM pg_class WHERE oid=to_regclass($1)").bind(table).fetch_one(&mut *db).await?;
    let xid = if table == "observation_events" && migrate {
        sqlx::query_scalar("SELECT pg_current_xact_id()::text::bigint")
            .fetch_one(&mut *db)
            .await?
    } else {
        0
    };
    let encoder = Encoder {
        table,
        cols,
        now,
        xid,
    };
    // PostgreSQL 禁止在分区父表上使用 COPY FREEZE。
    let freeze = if plain { ", FREEZE" } else { "" };
    let sql =
        migrate.then(|| format!("COPY {table} ({columns}) FROM STDIN (FORMAT binary{freeze})"));
    let mut stream = sqlx::query(Safe(format!(
        "SELECT {} FROM main.{table} s {}",
        fields.join(","),
        joins(table)
    )))
    .fetch(src);
    let mut fp = Fingerprint::default();
    if table == "history_markers" {
        let mut batch = Vec::new();
        let mut bytes = 0;
        while let Some(row) = stream.try_next().await? {
            check(stop)?;
            bytes += row
                .try_get_unchecked::<Option<&[u8]>, _>("segment_payload")?
                .map_or(0, |b| b.len())
                + row
                    .try_get_unchecked::<Option<&[u8]>, _>("call_payload")?
                    .map_or(0, |b| b.len());
            batch.push(row);
            if batch.len() >= 4096 || bytes >= 1 << 20 {
                markers(db, &encoder, &batch, sql.as_deref(), &mut fp).await?;
                batch.clear();
                bytes = 0;
            }
        }
        if !batch.is_empty() {
            markers(db, &encoder, &batch, sql.as_deref(), &mut fp).await?;
        }
        return Ok((columns, fp));
    }
    let mut sink = match sql {
        Some(sql) => Some(db.copy_in_raw(&sql).await?),
        None => None,
    };
    let mut buf = HEADER.to_vec();
    while let Some(row) = stream.try_next().await? {
        check(stop)?;
        encoder.encode(&row, None, &mut buf, &mut fp)?;
        if buf.len() >= 1 << 20 || fp.rows.is_multiple_of(4096) {
            if let Some(out) = &mut sink {
                out.send(&buf[..]).await?;
            }
            buf.clear();
        }
    }
    if let Some(mut out) = sink {
        buf.extend(END);
        out.send(&buf[..]).await?;
        ensure!(
            out.finish().await? == fp.rows,
            "COPY row count mismatch: {table}"
        );
    }
    Ok((columns, fp))
}
