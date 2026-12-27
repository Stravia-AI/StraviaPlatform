//! PG18 历史检索。每个 (UTC 日, Interaction) 独立追赶，索引与进度一起提交。
//! 只返回定位信息；高亮和凭据替换仍由已授权的转录读取路径负责。
//! xmin 是全库水位：长事务也会挡住无关交互。调度者须周期对账、监控积压，
//! 并按部署规约配置 idle_in_transaction_session_timeout，不能只依赖事件通知。

use std::collections::{BTreeSet, HashMap};

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use chrono::{DateTime, Datelike, NaiveDate, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{FromRow, PgPool, Row};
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

pub(crate) const BATCH: usize = 512;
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

#[derive(Debug)]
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
    /// 对最近 100 个符合授权与查询条件的交互按角色权重排序，limit 不截断页内片段。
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
    conn: &mut sqlx::Transaction<'_, sqlx::Postgres>,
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
        .bind(stravia_runtime_contract::continuation_key_for(
            key.principal,
        ))
        .bind(key.day)
        .bind(sequences)
        .fetch_all(&mut **conn)
        .await
        .context("missing or inaccessible history content")?;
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
        let tokens = search_text::tokenize(&index.text);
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

    pub(crate) async fn consume(pool: &PgPool, key: InteractionKey<'_>) -> Result<usize> {
        // 竞争者可能只看到了当前批次的前缀。必须从胜者留下的水位重读，不能误报已追平。
        for _ in 0..3 {
            if let Some(n) = Self::try_consume(pool, key).await? {
                return Ok(n);
            }
        }
        anyhow::bail!("history indexing progress changed concurrently")
    }

    async fn try_consume(pool: &PgPool, key: InteractionKey<'_>) -> Result<Option<usize>> {
        let mut tx = pool.begin().await?;
        sqlx::query(super::TIER_B).execute(&mut *tx).await?;
        let state = sqlx::query_as::<_,(String,String,i32,bool,DateTime<Utc>,i64)>("SELECT i.root_id,coalesce(h.last_commit_xid::text,'0'),coalesce(pg_column_size(strip(h.merged_tokens)),0),
                (i.status NOT IN ('running','waiting_client')) IS DISTINCT FROM coalesce(h.indexed_terminal,false),i.started_at,coalesce(h.last_event_sequence,0)
            FROM interaction_observations i LEFT JOIN history_search_interactions h
            ON (h.partition_day,h.interaction_id)=(i.partition_day,i.id)
            WHERE i.partition_day=$1 AND i.id=$2 AND i.principal=$3 AND (h.principal IS NULL OR h.principal=i.principal)
              AND EXISTS (SELECT FROM inference_run_observations r WHERE r.partition_day=i.partition_day AND r.id=i.root_run_id
                  AND r.interaction_id=i.id AND r.ingress_protocol NOT IN ('mcp','cli'))")
            .bind(key.day).bind(key.interaction_id).bind(key.principal).fetch_optional(&mut *tx).await?;
        let Some((root, previous, bytes, status_changed, started, processed)) = state else {
            return Ok(Some(0));
        };
        // IDENTITY 有连接级缓存，不能以 sequence 判断新旧。WITH TIES 不拆同一事务，
        // 因此即使下一事务的序号更小，最大序号与已完整消费的 xid 仍可独立单调推进。
        // 同 xid 内仍按序号固定截断顺序，不能依赖堆扫描顺序。
        // 先按分区和交互定位，再做 xid 区间过滤，避免 generic plan 的 BitmapAnd 扫全天。
        let events = sqlx::query_as::<_, Event>(
            "WITH scoped AS MATERIALIZED (
            SELECT sequence,occurred_at,commit_xid,kind,
                CASE WHEN kind IN ('user_input_recorded','client_tool_handoff','platform_tool_started') THEN attrs END AS attrs,
                complete, CASE WHEN kind='client_visible_content' AND complete THEN envelope END AS envelope
            FROM observation_events WHERE partition_day=$1 AND interaction_id=$2)
            SELECT sequence,occurred_at,commit_xid::text AS xid,kind,attrs,complete,envelope FROM (
            SELECT * FROM scoped WHERE commit_xid>$3::text::xid8 AND commit_xid<pg_snapshot_xmin(pg_current_snapshot())
            ORDER BY commit_xid FETCH FIRST $4 ROWS WITH TIES) pending ORDER BY commit_xid,sequence",
        )
        .bind(key.day)
        .bind(key.interaction_id)
        .bind(&previous)
        .bind(BATCH as i64)
        .fetch_all(&mut *tx)
        .await?;
        if events.is_empty() && !status_changed {
            return Ok(Some(0));
        }
        let next = events.last().map_or(&previous, |e| &e.xid);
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
        // finish 可以不产生事件。仅当终态行的写事务已越过快照安全线、已覆盖交互
        // 序号且没有可见的更新事件时封口。age 用 PG 的环形 xid 比较，不以 u32 比大小。
        let changed = sqlx::query("INSERT INTO history_search_interactions AS h
            (partition_day,interaction_id,principal,root_id,occurred_at,last_event_sequence,last_commit_xid,segment_count,truncated,merged_tokens,indexed_terminal)
            SELECT partition_day,id,principal,root_id,$5,$6,$7::text::xid8,$8,$9,array_to_tsvector($10),
                status NOT IN ('running','waiting_client') AND age(xmin)>age(pg_snapshot_xmin(pg_current_snapshot())::xid)
                AND last_event_sequence <= greatest($6,$12)
                AND NOT EXISTS (SELECT FROM (SELECT commit_xid FROM observation_events WHERE partition_day=$1 AND interaction_id=$2 OFFSET 0) e
                                WHERE e.commit_xid>$7::text::xid8)
            FROM interaction_observations WHERE partition_day=$1 AND id=$2 AND principal=$3 AND root_id=$4
            ON CONFLICT (partition_day,interaction_id) DO UPDATE SET
              occurred_at=greatest(h.occurred_at,excluded.occurred_at),last_event_sequence=greatest(h.last_event_sequence,excluded.last_event_sequence),
              last_commit_xid=excluded.last_commit_xid,segment_count=h.segment_count+excluded.segment_count,
              truncated=h.truncated OR excluded.truncated,merged_tokens=h.merged_tokens || excluded.merged_tokens,indexed_terminal=excluded.indexed_terminal
            WHERE h.principal=$3 AND h.root_id=$4 AND h.last_commit_xid=$11::text::xid8 AND h.last_commit_xid<=excluded.last_commit_xid")
            .bind(key.day).bind(key.interaction_id).bind(key.principal).bind(&root)
            .bind(events.iter().map(|e|e.occurred_at).max().unwrap_or(started)).bind(events.iter().map(|e|e.sequence).max().unwrap_or(0)).bind(next)
            .bind(i32::try_from(batch.segments.len())?).bind(batch.truncated).bind(batch.words.into_iter().collect::<Vec<_>>()).bind(&previous).bind(processed)
            .execute(&mut *tx).await?.rows_affected();
        if changed == 0 {
            tx.rollback().await?;
            return Ok(None);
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
        Ok(Some(events.len()))
    }
}

#[async_trait]
impl HistorySearchIndexBackend for PgTsvectorSearchBackend {
    async fn index_interaction(&self, key: InteractionKey<'_>) -> Result<usize> {
        validate_principal(key.principal)?;
        ensure!(valid(key.interaction_id), "invalid history interaction");
        Self::consume(&PgPool::from_native(self.pool.primary().clone()), key)
            .await
            .map_err(|source| {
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
        let mut positional = Vec::new();
        for term in query.terms {
            let tokens = term
                .tokens
                .iter()
                .map(|t| format!("'{}'{}", t.text, if term.prefix { ":*" } else { "" }))
                .collect::<Vec<_>>();
            words.extend(tokens.iter().cloned());
            let phrase = tokens.join(" <-> ");
            // 交互 GIN 先做跨事件 AND。短语在截取候选前按片段复核；单词无需重复验证。
            if tokens.len() > 1 {
                positional.push(phrase.clone());
            }
            phrases.push(phrase);
        }
        // 限制参与评分的近期交互数，按交互做小聚合；只有最终页才回填字节偏移与命中词项。
        // OFFSET 0 保留参数化的日分区/交互索引扫描，避免宽词先拉取全天片段。
        let sql = format!("WITH candidates AS MATERIALIZED (
            SELECT h.partition_day,h.interaction_id,h.root_id,h.truncated
            FROM (SELECT partition_day,interaction_id,root_id,truncated,occurred_at
                  FROM history_search_interactions WHERE principal=$1 AND merged_tokens @@ $2::tsquery
                    AND ($6::text IS NULL OR root_id=$6) AND interaction_id IS DISTINCT FROM $7
                  ORDER BY occurred_at DESC,interaction_id,partition_day OFFSET 0) h
            CROSS JOIN LATERAL (SELECT 1 FROM interaction_observations i
              WHERE (i.partition_day,i.id,i.principal,i.root_id)=(h.partition_day,h.interaction_id,$1,h.root_id)
              AND i.last_active_at>$5
              AND EXISTS (WITH inference_run_observations AS NOT MATERIALIZED (
                  SELECT * FROM inference_run_observations r WHERE r.partition_day=i.partition_day AND r.interaction_id=i.id)
                  SELECT WHERE {}) OFFSET 0) member
            WHERE NOT EXISTS (SELECT FROM unnest($9::text[]) q WHERE NOT EXISTS (
                  SELECT FROM history_search_segments s WHERE s.principal=$1 AND s.partition_day=h.partition_day
                  AND s.interaction_id=h.interaction_id AND s.root_id=h.root_id AND s.tokens @@ q::tsquery))
            ORDER BY h.occurred_at DESC,h.interaction_id,h.partition_day LIMIT 100),
            page AS MATERIALIZED (
                SELECT c.*,r.score,r.recent FROM candidates c CROSS JOIN LATERAL (
                    SELECT sum(weight) AS score,max(latest) AS recent FROM (
                        SELECT n,max(s.role_weight) AS weight,max(s.occurred_at) AS latest
                        FROM (SELECT tokens,role_weight,occurred_at FROM history_search_segments
                              WHERE partition_day=c.partition_day AND interaction_id=c.interaction_id AND root_id=c.root_id AND principal=$1 OFFSET 0) s
                        JOIN unnest($4::text[]::tsquery[]) WITH ORDINALITY t(q,n) ON s.tokens @@ q GROUP BY n
                    ) matches HAVING count(*)=cardinality($4)
                ) r ORDER BY score DESC,recent DESC,interaction_id,partition_day LIMIT $8)
            SELECT * FROM (SELECT p.*,s.event_sequence,s.segment_ordinal,s.occurred_at,s.role_weight,s.byte_start,s.byte_end,
                ARRAY(SELECT (n-1)::int FROM unnest($4::text[]) WITH ORDINALITY t(q,n) WHERE s.tokens @@ q::tsquery) AS terms
            FROM page p CROSS JOIN LATERAL (
                SELECT * FROM history_search_segments WHERE partition_day=p.partition_day AND interaction_id=p.interaction_id
                    AND root_id=p.root_id AND principal=$1 AND tokens @@ $3::tsquery OFFSET 0) s) located
            ORDER BY score DESC,recent DESC,interaction_id,partition_day,cardinality(terms) DESC,occurred_at DESC,event_sequence DESC,segment_ordinal DESC",eligible("i"));
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(s.principal)
            .bind(words.join(" & "))
            .bind(phrases.join(" | "))
            .bind(phrases)
            .bind(s.active_since)
            .bind(s.root_id)
            .bind(s.exclude_interaction)
            .bind(i64::from(s.limit))
            .bind(positional)
            .fetch_all(self.pool.primary())
            .await?
            .into_iter()
            .map(|r| {
                Ok(Hit {
                    partition_day: r.try_get("partition_day")?,
                    interaction_id: r.try_get("interaction_id")?,
                    root_id: r.try_get("root_id")?,
                    score: r.try_get("score")?,
                    truncated: r.try_get("truncated")?,
                    event_sequence: r.try_get("event_sequence")?,
                    segment_ordinal: r.try_get("segment_ordinal")?,
                    occurred_at: r.try_get("occurred_at")?,
                    role_weight: r.try_get("role_weight")?,
                    byte_start: r.try_get("byte_start")?,
                    byte_end: r.try_get("byte_end")?,
                    terms: r.try_get("terms")?,
                })
            })
            .collect()
    }

    async fn prune_partition(&self, day: NaiveDate) -> Result<()> {
        ensure!(
            (1..=9999).contains(&day.year()) && day < Utc::now().date_naive(),
            "invalid history prune date"
        );
        let maintainer = self.maintainer();
        let suffix = day.format("%Y%m%d");
        let source = format!("observation_events_p{suffix}");
        ensure!(
            !maintainer
                .list_child_partitions("observation_events")
                .await?
                .contains(&source)
                && !maintainer
                    .list_pending_detach_partitions("observation_events")
                    .await?
                    .contains(&source),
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
            } else if maintainer
                .list_pending_detach_partitions(parent)
                .await?
                .contains(&child)
            {
                // 不按表名猜测孤表归属；只有目录确认仍隶属于白名单父表时才善后。
                maintainer.finalize_pending_detach(parent, &child).await?;
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP TABLE IF EXISTS {child}")))
                    .execute(self.pool.direct())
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
