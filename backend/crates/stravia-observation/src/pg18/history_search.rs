//! PG18 历史检索。每个 (UTC 日, Interaction) 独立追赶，索引与进度一起提交。
//! 只返回定位信息；高亮和凭据替换仍由已授权的转录读取路径负责。

use std::collections::{BTreeSet, HashMap};

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use chrono::{DateTime, Datelike, NaiveDate, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{FromRow, PgTransaction};
use stravia_db::{CE_GIN_PARTITION_TABLES, DbPool, PartitionMaintainer};
use stravia_runtime_contract::protocol::ir::{AiItem, content::item_content_units};

use crate::{
    content_store::{Body, decode_body},
    history_recall::render::indexable_event_text,
    interaction_observation::{ObservationEvent, eligible},
    storage_codec,
};

// 并行迁移期 v1 模块私有；直接编译同一份分词/短语解析规则，避免分叉。
#[expect(
    clippy::duplicate_mod,
    reason = "v1 私有模块在迁移期保持不变，共用唯一分词源码"
)]
#[path = "../history_recall/search_text.rs"]
mod search_text;

const BATCH: usize = 512;
const SEGMENT: usize = 256;
const OVERLAP: usize = 15;
const VECTOR_LIMIT: usize = 1 << 20;

#[derive(Clone, Copy)]
pub struct InteractionKey<'a> {
    pub principal: &'a str,
    pub day: NaiveDate,
    pub interaction_id: &'a str,
}

pub struct Search<'a> {
    pub principal: &'a str,
    pub query: &'a str,
    pub active_since: DateTime<Utc>,
    pub root_id: Option<&'a str>,
    pub exclude_interaction: Option<&'a str>,
    pub limit: u32,
}

#[derive(Debug, FromRow)]
pub struct Hit {
    pub partition_day: NaiveDate,
    pub interaction_id: String,
    pub root_id: String,
    pub score: i64,
    pub truncated: bool,
    pub event_sequence: i64,
    pub segment_ordinal: i64,
    pub occurred_at: DateTime<Utc>,
    pub role_weight: i32,
    pub byte_start: i64,
    pub byte_end: i64,
    /// 从零开始的命中词项下标，对应 parse_query 的顺序。
    pub terms: Vec<i32>,
}

#[derive(Debug, thiserror::Error)]
#[error("history search partition unavailable for {day} (SQLSTATE 23514)")]
pub struct MissingPartition {
    pub day: NaiveDate,
    #[source]
    source: anyhow::Error,
}

#[async_trait]
pub trait HistorySearchIndexBackend: Send + Sync {
    /// 推进一批，返回本次实际提交进度的事件数。与同步单段写入路径互斥。
    async fn index_interaction(&self, key: InteractionKey<'_>) -> Result<usize>;
    /// limit 作用于交互，不截断该页交互的命中片段。
    async fn search_interactions(&self, search: Search<'_>) -> Result<Vec<Hit>>;
    /// 由保留期维护者在源事件分区卸载之后调用。
    async fn prune_partition(&self, day: NaiveDate) -> Result<()>;
    async fn clean_active_pending_lists(&self) -> Result<usize>;
}

pub struct PgTsvectorSearchBackend {
    pool: DbPool,
}

fn valid(value: &str) -> bool {
    !value.trim().is_empty() && !value.contains('\0')
}

fn validate_principal(principal: &str) -> Result<()> {
    ensure!(
        valid(principal) && principal != "anonymous",
        "invalid history principal"
    );
    Ok(())
}

#[derive(FromRow)]
struct Event {
    sequence: i64,
    occurred_at: DateTime<Utc>,
    xid: String,
    kind: String,
    attrs: Option<Vec<u8>>,
    complete: Option<bool>,
    envelope: Option<Vec<u8>>,
}

fn decode(frame: &[u8]) -> Result<Value> {
    Ok(serde_json::from_slice(&storage_codec::decode(frame)?)?)
}

// 正文引用按原顺序回填。LEFT JOIN 使越界、缺失或非本地正文均显式失败，不能跳过并推进水位。
async fn bodies(
    conn: &mut PgTransaction<'_>,
    key: InteractionKey<'_>,
    events: &[Event],
) -> Result<HashMap<i64, Vec<Body>>> {
    let sequences: Vec<_> = events
        .iter()
        .filter(|e| {
            e.kind == "user_input_recorded"
                || (e.kind == "client_visible_content" && e.complete == Some(true))
        })
        .map(|e| e.sequence)
        .collect();
    let mut out = HashMap::<i64, Vec<Body>>::new();
    if !sequences.is_empty() {
        let rows = sqlx::query_as::<_, (i64, i64, Vec<u8>, i64, i64, Vec<u8>)>(
            "SELECT r.sequence,r.content_id,c.digest,c.format::bigint,c.raw_len,c.body
             FROM observation_event_contents r LEFT JOIN contents c ON c.id=r.content_id
             AND c.scope_id=(SELECT id FROM content_scopes WHERE principal=$1)
             WHERE r.partition_day=$2 AND r.sequence=ANY($3) ORDER BY r.sequence,r.ordinal",
        )
        .bind(key.principal)
        .bind(key.day)
        .bind(sequences)
        .fetch_all(&mut **conn)
        .await?;
        for (seq, id, digest, format, len, bytes) in rows {
            out.entry(seq)
                .or_default()
                .push(decode_body((id, digest, format, len, bytes))?);
        }
    }
    Ok(out)
}

fn visible_text(envelope: Option<&[u8]>, bodies: &[Body]) -> Result<String> {
    if let Some(bytes) = envelope {
        let mut value = decode(bytes)?;
        let item = AiItem::deserialize(&value)?;
        let units = item_content_units(&item);
        ensure!(
            units.len() == bodies.len(),
            "history content count mismatch"
        );
        for (unit, body) in units.into_iter().zip(bodies) {
            *value
                .pointer_mut(&unit.pointer)
                .context("missing history content slot")? = body.value()?;
        }
        let item = AiItem::deserialize(&value)?;
        if let Some(text) = item.output_text_ref().or_else(|| item.refusal_ref()) {
            return Ok(text.to_owned());
        }
    }
    Ok(bodies
        .iter()
        .map(Body::text)
        .collect::<Result<Vec<_>>>()?
        .join("\n\n"))
}

struct Segment {
    sequence: i64,
    at: DateTime<Utc>,
    ordinal: i64,
    weight: i32,
    start: i64,
    end: i64,
    vector: String,
}

#[derive(Default)]
struct Batch {
    segments: Vec<Segment>,
    words: BTreeSet<String>,
    bytes: usize,
    truncated: bool,
}

impl Batch {
    fn append(&mut self, event: &Event, bodies: &[Body]) -> Result<()> {
        let payload = match event.kind.as_str() {
            "user_input_recorded" if !bodies.is_empty() => {
                json!({"text": bodies.iter().map(Body::text).collect::<Result<Vec<_>>>()?.join("\n")})
            }
            "client_visible_content" if event.complete == Some(true) => {
                json!({"complete": true,"channel":"visible","text":visible_text(event.envelope.as_deref(), bodies)?})
            }
            "user_input_recorded" | "platform_tool_started" | "client_tool_handoff" => event
                .attrs
                .as_deref()
                .map(decode)
                .transpose()?
                .unwrap_or(Value::Null),
            _ => return Ok(()),
        };
        let Some(index) = indexable_event_text(&ObservationEvent {
            sequence: event.sequence,
            occurred_at: event.occurred_at.timestamp_millis(),
            interaction_id: None,
            run_id: None,
            rejection_id: None,
            kind: event.kind.clone(),
            payload,
        }) else {
            return Ok(());
        };
        let text = &index.text[..index.text.floor_char_boundary(64 * 1024)];
        self.truncated |= text.len() != index.text.len();
        let tokens = search_text::tokenize(text);
        // 每段最多 256 个 64 字节词元，远小于向量硬限。位置来自同一分词器，不经 PG 再分词。
        for (ordinal, start) in (0..tokens.len()).step_by(SEGMENT - OVERLAP).enumerate() {
            let end = tokens.len().min(start + SEGMENT);
            let slice = &tokens[start..end];
            let mut vector = String::new();
            for (position, t) in slice.iter().enumerate() {
                use std::fmt::Write;
                write!(vector, "'{}':{} ", t.text, position + 1)?;
                // strip 后每词一个 4 字节 WordEntry；预留两个向量头，旧向量按未压缩大小计费。
                if self.bytes + 4 + t.text.len() + 16 >= VECTOR_LIMIT {
                    self.truncated = true;
                } else if self.words.insert(t.text.clone()) {
                    self.bytes += 4 + t.text.len();
                }
            }
            self.segments.push(Segment {
                sequence: event.sequence,
                at: event.occurred_at,
                ordinal: ordinal as i64,
                weight: index.weight,
                start: slice
                    .iter()
                    .map(|t| t.range.start)
                    .min()
                    .context("empty segment")? as i64,
                end: slice
                    .iter()
                    .map(|t| t.range.end)
                    .max()
                    .context("empty segment")? as i64,
                vector,
            });
            if end == tokens.len() {
                break;
            }
        }
        Ok(())
    }
}

impl PgTsvectorSearchBackend {
    pub fn new(pool: DbPool) -> Self {
        Self { pool }
    }

    fn maintainer(&self) -> PartitionMaintainer {
        PartitionMaintainer::new(self.pool.direct().clone())
    }

    async fn consume(&self, key: InteractionKey<'_>) -> Result<usize> {
        let mut tx = super::tier_b(&self.pool).await?;
        let state = sqlx::query_as::<_,(String,String,i32)>("SELECT i.root_id,coalesce(h.last_commit_xid::text,'0'),coalesce(pg_column_size(strip(h.merged_tokens)),0)
            FROM interaction_observations i LEFT JOIN history_search_interactions h
            ON (h.partition_day,h.interaction_id)=(i.partition_day,i.id)
            WHERE i.partition_day=$1 AND i.id=$2 AND i.principal=$3 AND (h.principal IS NULL OR h.principal=i.principal)")
            .bind(key.day).bind(key.interaction_id).bind(key.principal).fetch_optional(&mut *tx).await?;
        let Some((root, previous, bytes)) = state else {
            return Ok(0);
        };
        // IDENTITY 有连接级缓存，不能以 sequence 判断新旧。WITH TIES 不拆同一事务，
        // 因此即使下一事务的序号更小，最大序号与已完整消费的 xid 仍可独立单调推进。
        // 同 xid 内仍按序号固定截断顺序，不能依赖堆扫描顺序。
        let events = sqlx::query_as::<_, Event>(
            "SELECT sequence,occurred_at,commit_xid::text AS xid,kind,attrs,complete,envelope FROM (
            SELECT sequence,occurred_at,commit_xid,kind,
                CASE WHEN kind IN ('user_input_recorded','client_tool_handoff','platform_tool_started') THEN attrs END AS attrs,
                complete, CASE WHEN kind='client_visible_content' AND complete THEN envelope END AS envelope
            FROM observation_events WHERE partition_day=$1 AND interaction_id=$2
            AND commit_xid>$3::text::xid8 AND commit_xid<pg_snapshot_xmin(pg_current_snapshot())
            ORDER BY commit_xid FETCH FIRST $4 ROWS WITH TIES) pending ORDER BY commit_xid,sequence",
        )
        .bind(key.day)
        .bind(key.interaction_id)
        .bind(&previous)
        .bind(BATCH as i64)
        .fetch_all(&mut *tx)
        .await?;
        let Some(last) = events.last() else {
            return Ok(0);
        };
        let mut batch = Batch {
            bytes: bytes.try_into()?,
            ..Default::default()
        };
        for chunk in events.chunks(BATCH) {
            let mut refs = bodies(&mut tx, key, chunk).await?;
            for event in chunk {
                batch.append(event, &refs.remove(&event.sequence).unwrap_or_default())?;
            }
        }
        // 乐观比较旧水位，竞争失败不写片段。新行和冲突更新都从权威交互再次核对归属。
        let changed = sqlx::query("INSERT INTO history_search_interactions AS h
            (partition_day,interaction_id,principal,root_id,occurred_at,last_event_sequence,last_commit_xid,segment_count,truncated,merged_tokens,indexed_terminal)
            SELECT partition_day,id,principal,root_id,$5,$6,$7::text::xid8,$8,$9,array_to_tsvector($10),
                status NOT IN ('running','waiting_client') AND NOT EXISTS (SELECT FROM observation_events e WHERE e.partition_day=$1 AND e.interaction_id=$2 AND e.commit_xid>$7::text::xid8)
            FROM interaction_observations WHERE partition_day=$1 AND id=$2 AND principal=$3 AND root_id=$4
            ON CONFLICT (partition_day,interaction_id) DO UPDATE SET
              occurred_at=greatest(h.occurred_at,excluded.occurred_at),last_event_sequence=greatest(h.last_event_sequence,excluded.last_event_sequence),
              last_commit_xid=excluded.last_commit_xid,segment_count=h.segment_count+excluded.segment_count,
              truncated=h.truncated OR excluded.truncated,merged_tokens=h.merged_tokens || excluded.merged_tokens,indexed_terminal=excluded.indexed_terminal
            WHERE h.principal=$3 AND h.root_id=$4 AND h.last_commit_xid=$11::text::xid8 AND h.last_commit_xid<excluded.last_commit_xid")
            .bind(key.day).bind(key.interaction_id).bind(key.principal).bind(&root)
            .bind(events.iter().map(|e|e.occurred_at).max()).bind(events.iter().map(|e|e.sequence).max()).bind(&last.xid)
            .bind(i32::try_from(batch.segments.len())?).bind(batch.truncated).bind(batch.words.into_iter().collect::<Vec<_>>()).bind(previous)
            .execute(&mut *tx).await?.rows_affected();
        if changed == 0 {
            return Ok(0);
        }
        for chunk in batch.segments.chunks(BATCH) {
            sqlx::query("INSERT INTO history_search_segments
                (partition_day,interaction_id,principal,root_id,event_sequence,occurred_at,segment_ordinal,role_weight,byte_start,byte_end,tokens)
                SELECT $1,$2,$3,$4,seq,ts,ord,weight,lo,hi,vec::tsvector FROM unnest($5::bigint[],$6::timestamptz[],$7::bigint[],$8::int[],$9::bigint[],$10::bigint[],$11::text[]) s(seq,ts,ord,weight,lo,hi,vec)")
                .bind(key.day).bind(key.interaction_id).bind(key.principal).bind(&root)
                .bind(chunk.iter().map(|s|s.sequence).collect::<Vec<_>>()).bind(chunk.iter().map(|s|s.at).collect::<Vec<_>>())
                .bind(chunk.iter().map(|s|s.ordinal).collect::<Vec<_>>()).bind(chunk.iter().map(|s|s.weight).collect::<Vec<_>>())
                .bind(chunk.iter().map(|s|s.start).collect::<Vec<_>>()).bind(chunk.iter().map(|s|s.end).collect::<Vec<_>>())
                .bind(chunk.iter().map(|s|s.vector.as_str()).collect::<Vec<_>>()).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(events.len())
    }
}

#[async_trait]
impl HistorySearchIndexBackend for PgTsvectorSearchBackend {
    async fn index_interaction(&self, key: InteractionKey<'_>) -> Result<usize> {
        validate_principal(key.principal)?;
        ensure!(valid(key.interaction_id), "invalid history interaction");
        self.consume(key).await.map_err(|source| {
            if let Some(sqlx::Error::Database(e)) = source.downcast_ref::<sqlx::Error>()
                && e.code().as_deref() == Some("23514")
                && e.constraint().is_none()
            {
                return MissingPartition {
                    day: key.day,
                    source,
                }
                .into();
            }
            source
        })
    }

    async fn search_interactions(&self, s: Search<'_>) -> Result<Vec<Hit>> {
        validate_principal(s.principal)?;
        ensure!(
            (1..=100).contains(&s.limit)
                && s.root_id.is_none_or(valid)
                && s.exclude_interaction.is_none_or(valid)
                && valid(s.query),
            "invalid history search"
        );
        let query = search_text::parse_query(s.query).map_err(anyhow::Error::msg)?;
        let mut words = Vec::new();
        let mut phrases = Vec::new();
        for term in query.terms {
            let tokens = term
                .tokens
                .iter()
                .map(|t| format!("'{}'{}", t.text, if term.prefix { ":*" } else { "" }))
                .collect::<Vec<_>>();
            words.extend(tokens.iter().cloned());
            phrases.push(tokens.join(" <-> "));
        }
        // 汇总只做 AND 粗筛；短语必须在同一片段按位置复核，不能跨事件拼接。
        // v1 的成员规则依赖唯一 Run id，PG18 还需把其两个子查询都限于同一日的当前交互。
        let sql = format!("WITH hits AS MATERIALIZED (
            SELECT h.partition_day,h.interaction_id,h.root_id,h.truncated,s.event_sequence,s.segment_ordinal,s.occurred_at,s.role_weight,s.byte_start,s.byte_end,
                ARRAY(SELECT (n-1)::int FROM unnest($4::text[]) WITH ORDINALITY t(q,n) WHERE s.tokens @@ q::tsquery) AS terms
            FROM history_search_interactions h JOIN history_search_segments s USING(partition_day,interaction_id,principal,root_id)
            JOIN interaction_observations i ON (i.partition_day,i.id,i.principal,i.root_id)=(h.partition_day,h.interaction_id,h.principal,h.root_id)
            WHERE h.principal=$1 AND s.principal=$1 AND h.merged_tokens @@ $2::tsquery AND s.tokens @@ $3::tsquery
              AND i.last_active_at>$5 AND ($6::text IS NULL OR h.root_id=$6) AND h.interaction_id IS DISTINCT FROM $7
              AND EXISTS (WITH inference_run_observations AS NOT MATERIALIZED (
                  SELECT * FROM inference_run_observations r WHERE r.partition_day=i.partition_day AND r.interaction_id=i.id)
                  SELECT WHERE {})),
            per_term AS (SELECT partition_day,interaction_id,term,max(role_weight) AS weight,max(occurred_at) AS latest
                FROM hits CROSS JOIN LATERAL unnest(terms) term GROUP BY partition_day,interaction_id,term),
            page AS (SELECT partition_day,interaction_id,sum(weight) AS score,max(latest) AS recent FROM per_term
                GROUP BY partition_day,interaction_id HAVING count(*)=cardinality($4) ORDER BY score DESC,recent DESC,interaction_id,partition_day LIMIT $8)
            SELECT hits.*,score FROM page JOIN hits USING(partition_day,interaction_id)
            ORDER BY score DESC,recent DESC,interaction_id,partition_day,cardinality(terms) DESC,occurred_at DESC,event_sequence,segment_ordinal",eligible("i"));
        Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(s.principal)
            .bind(words.join(" & "))
            .bind(phrases.join(" | "))
            .bind(phrases)
            .bind(s.active_since)
            .bind(s.root_id)
            .bind(s.exclude_interaction)
            .bind(i64::from(s.limit))
            .fetch_all(self.pool.primary())
            .await?)
    }

    async fn prune_partition(&self, day: NaiveDate) -> Result<()> {
        ensure!(
            (1..=9999).contains(&day.year()) && day < Utc::now().date_naive(),
            "invalid history prune date"
        );
        let maintainer = self.maintainer();
        let suffix = day.format("%Y%m%d");
        ensure!(
            !maintainer
                .list_child_partitions("observation_events")
                .await?
                .contains(&format!("observation_events_p{suffix}")),
            "source partition is still active"
        );
        for parent in CE_GIN_PARTITION_TABLES.iter().rev() {
            let child = format!("{parent}_p{suffix}");
            if maintainer
                .list_child_partitions(parent)
                .await?
                .contains(&child)
            {
                maintainer
                    .detach_and_drop_partition_concurrently(parent, &child)
                    .await?;
            }
        }
        Ok(())
    }

    async fn clean_active_pending_lists(&self) -> Result<usize> {
        Ok(self
            .maintainer()
            .clean_gin_pending_lists(CE_GIN_PARTITION_TABLES)
            .await?
            .cleaned_indexes
            .len())
    }
}
