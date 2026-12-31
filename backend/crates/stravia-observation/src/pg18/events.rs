use super::observations::{ObservationTx, Rejection, Run};
use crate::storage_codec;
use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};

type Time = DateTime<Utc>;
pub enum Source<'a> {
    Run(&'a Run),
    Rejection(&'a Rejection),
}

// 所有来源写入都以 $1 绑定归属日。以 RETURNING 的最终值为准（包括
// ON CONFLICT 保留的节点），在同一条语句投影不可变的入场项目。
macro_rules! project_tail {
    ($write:literal) => {
        concat!(
            "WITH source AS (", $write, " RETURNING *)
            INSERT INTO observation_tail_source_index
                (partition_day,run_id,interaction_id,principal,project_id,last_unit_hash,generation_node_id,expires_at)
            SELECT s.partition_day,s.run_id,s.interaction_id,s.principal,i.project_id,
                   s.last_unit_hash,s.generation_node_id,s.expires_at
            FROM source s JOIN interaction_observations i
              ON i.partition_day=$1 AND i.partition_day=s.partition_day AND i.id=s.interaction_id
            ON CONFLICT (partition_day,run_id) DO UPDATE SET
                interaction_id=excluded.interaction_id,principal=excluded.principal,project_id=excluded.project_id,
                last_unit_hash=excluded.last_unit_hash,generation_node_id=excluded.generation_node_id,expires_at=excluded.expires_at
            RETURNING partition_day"
        )
    };
}
pub(crate) use project_tail;

const PAYLOAD_LIMIT: usize = 8 * 1024 * 1024;

/// 明文只编码一次；已编码输入必须是可完整解码的 storage_codec 单帧。
pub enum Payload<'a> {
    Plain(&'a [u8]),
    Encoded(&'a [u8]),
}
impl Payload<'_> {
    fn bytes(self) -> Result<Vec<u8>> {
        match self {
            Self::Plain(b) => {
                ensure!(b.len() <= PAYLOAD_LIMIT, "event payload too large");
                storage_codec::encode(b.into())
            }
            Self::Encoded(b) => {
                ensure!(
                    b.len() <= PAYLOAD_LIMIT + storage_codec::TRAILER_BYTES,
                    "event payload too large"
                );
                let trailer = &b[b.len().saturating_sub(storage_codec::TRAILER_BYTES)..];
                ensure!(
                    storage_codec::decoded_size_hint(trailer)? <= PAYLOAD_LIMIT,
                    "event payload too large"
                );
                storage_codec::decode(b)?;
                Ok(b.to_vec())
            }
        }
    }
}
pub struct Item<'a> {
    pub ordinal: i64,
    pub complete: bool,
    pub turn: Option<&'a str>,
    pub attempt: Option<&'a str>,
    pub envelope: Option<Payload<'a>>,
}
pub struct Content<'a> {
    pub id: i64,
    pub tool: Option<(&'a str, bool)>,
}
pub struct Event<'a> {
    pub occurred_at: Time,
    pub kind: &'a str,
    pub attrs: Option<Payload<'a>>,
    pub item: Option<Item<'a>>,
    pub contents: &'a [Content<'a>],
}

pub enum Reference<'a> {
    DeliveredMarker(&'a str),
    PendingTool(&'a str),
    Tail {
        hash: &'a str,
        generation_node: Option<&'a str>,
    },
}

pub struct Segment<'a> {
    pub ordinal: i64,
    pub weight: i32,
    pub byte_start: i64,
    pub byte_end: i64,
    /// 已分词的文本，不接受外部 SQL 或 tsquery 表达式。
    pub text: &'a str,
}

impl ObservationTx {
    pub async fn append(&mut self, source: Source<'_>, event: Event<'_>) -> Result<i64> {
        let (day, interaction, run, rejection) = match source {
            Source::Run(r) => (
                r.interaction.day,
                Some(&r.interaction.id),
                Some(&r.id),
                None,
            ),
            Source::Rejection(r) => {
                anyhow::ensure!(
                    event.contents.is_empty(),
                    "rejection events cannot reference contents"
                );
                (r.day, None, None, Some(&r.id))
            }
        };
        let item = event.item.as_ref();
        let tools = event.contents.iter().any(|c| c.tool.is_some());
        let sequence: i64 = sqlx::query_scalar("INSERT INTO observation_events
            (partition_day,interaction_id,run_id,rejection_id,occurred_at,kind,attrs,item_ordinal,complete,model_turn_id,attempt_id,envelope,content_ids,tool_ids,tool_is_errors)
            VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15) RETURNING sequence")
            .bind(day).bind(interaction).bind(run).bind(rejection).bind(event.occurred_at).bind(event.kind)
            .bind(event.attrs.map(Payload::bytes).transpose()?).bind(item.map(|i| i.ordinal)).bind(item.map(|i| i.complete))
            .bind(item.and_then(|i| i.turn)).bind(item.and_then(|i| i.attempt))
            .bind(event.item.and_then(|i| i.envelope).map(Payload::bytes).transpose()?)
            .bind((!event.contents.is_empty()).then(||event.contents.iter().map(|c|c.id).collect::<Vec<_>>()))
            .bind(tools.then(||event.contents.iter().map(|c|c.tool.map(|t|t.0)).collect::<Vec<_>>()))
            .bind(tools.then(||event.contents.iter().map(|c|c.tool.map(|t|t.1)).collect::<Vec<_>>()))
            .fetch_one(&mut *self.0).await?;
        if let Some(id) = rejection {
            sqlx::query("UPDATE rejected_request_observations SET last_event_sequence=greatest(last_event_sequence,$3) WHERE partition_day=$1 AND id=$2")
                .bind(day).bind(id).bind(sequence).execute(&mut *self.0).await?;
        } else if let (Some(run), Some(interaction)) = (run, interaction) {
            // 与 finish 保持相同锁序，崩溃前最后一次已提交事件也能推进水位。
            sqlx::query("UPDATE inference_run_observations SET last_active_at=greatest(last_active_at,$4),last_event_sequence=greatest(last_event_sequence,$3) WHERE partition_day=$1 AND id=$2")
                .bind(day).bind(run).bind(sequence).bind(event.occurred_at).execute(&mut *self.0).await?;
            sqlx::query("UPDATE interaction_observations SET last_active_at=greatest(last_active_at,$4),last_event_sequence=greatest(last_event_sequence,$3) WHERE partition_day=$1 AND id=$2")
                .bind(day).bind(interaction).bind(sequence).bind(event.occurred_at).execute(&mut *self.0).await?;
        }
        Ok(sequence)
    }

    pub async fn reference(
        &mut self,
        run: &Run,
        reference: Reference<'_>,
        expires: Time,
    ) -> Result<()> {
        let key = &run.interaction;
        let (kind, value) = match reference {
            Reference::DeliveredMarker(value) => (1_i16, value),
            Reference::PendingTool(value) => (2, value),
            Reference::Tail {
                hash,
                generation_node,
            } => {
                sqlx::query(project_tail!("INSERT INTO observation_tail_sources (partition_day,interaction_id,principal,run_id,last_unit_hash,generation_node_id,expires_at)
                    SELECT partition_day,id,principal,$3,$4,$5,$6 FROM interaction_observations WHERE partition_day=$1 AND id=$2
                    ON CONFLICT (run_id,partition_day) DO UPDATE SET last_unit_hash=excluded.last_unit_hash,
                    generation_node_id=excluded.generation_node_id, expires_at=excluded.expires_at"))
                    .persistent(false)
                    .bind(key.day).bind(&key.id).bind(&run.id).bind(hash).bind(generation_node).bind(expires).fetch_one(&mut *self.0).await?;
                return Ok(());
            }
        };
        sqlx::query("INSERT INTO observation_ephemeral_refs (partition_day,interaction_id,principal,run_id,ref_kind,ref_key,expires_at)
            SELECT partition_day,id,principal,$3,$4,$5,$6 FROM interaction_observations WHERE partition_day=$1 AND id=$2
            ON CONFLICT (principal,ref_kind,ref_key,run_id,partition_day) DO UPDATE SET expires_at=excluded.expires_at RETURNING run_id")
            .bind(key.day).bind(&key.id).bind(&run.id).bind(kind).bind(value).bind(expires).fetch_one(&mut *self.0).await?;
        Ok(())
    }

    pub async fn reuse(
        &mut self,
        run: &Run,
        marker: &str,
        source: &str,
        tool: Option<&str>,
        latest_input: bool,
        at: Time,
    ) -> Result<()> {
        sqlx::query("INSERT INTO credential_mapping_reuses AS r (partition_day,interaction_id,run_id,marker,source_type,tool_id,latest_input,last_reused_at)
            VALUES ($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT (marker,interaction_id,source_type,tool_id,latest_input,partition_day)
            DO UPDATE SET run_id=excluded.run_id,last_reused_at=excluded.last_reused_at WHERE r.last_reused_at<=excluded.last_reused_at")
            .bind(run.interaction.day).bind(&run.interaction.id).bind(&run.id).bind(marker).bind(source).bind(tool.unwrap_or_default()).bind(latest_input).bind(at).execute(&mut *self.0).await?;
        Ok(())
    }

    pub async fn index_segment(&mut self, run: &Run, sequence: i64, s: Segment<'_>) -> Result<()> {
        // 限制单段分词输入，避免构造向量本身越限；合并前 strip 既去词位又解 TOAST，
        // 按未压缩向量大小预检，不能用磁盘压缩大小估计 PG 的 1 MiB 硬限。
        let text = &s.text[..s.text.floor_char_boundary(64 * 1024)];
        sqlx::query("WITH segment AS (
            INSERT INTO history_search_segments (partition_day,interaction_id,principal,root_id,event_sequence,segment_ordinal,role_weight,occurred_at,byte_start,byte_end,tokens)
            SELECT e.partition_day,e.interaction_id,i.principal,i.root_id,e.sequence,$4,$5,e.occurred_at,$6,$7,to_tsvector('simple',$8)
            FROM observation_events e JOIN interaction_observations i ON (i.partition_day,i.id)=(e.partition_day,e.interaction_id)
            WHERE e.partition_day=$1 AND e.run_id=$2 AND e.sequence=$3 RETURNING *)
            INSERT INTO history_search_interactions AS h (partition_day,interaction_id,principal,root_id,occurred_at,last_event_sequence,segment_count,merged_tokens,last_commit_xid,truncated)
            SELECT partition_day,interaction_id,principal,root_id,occurred_at,event_sequence,1,strip(tokens),pg_current_xact_id(),$9 FROM segment
            ON CONFLICT (partition_day,interaction_id) DO UPDATE SET
            (merged_tokens,truncated)=(SELECT CASE WHEN over_limit THEN h.merged_tokens ELSE h.merged_tokens || excluded.merged_tokens END,
                over_limit OR excluded.truncated FROM (SELECT h.truncated OR
                    pg_column_size(strip(h.merged_tokens))+pg_column_size(excluded.merged_tokens)>=1048576 AS over_limit) budget),
            last_commit_xid=greatest(h.last_commit_xid,excluded.last_commit_xid),
            occurred_at=greatest(h.occurred_at,excluded.occurred_at),last_event_sequence=greatest(h.last_event_sequence,excluded.last_event_sequence),
            segment_count=h.segment_count+1 RETURNING interaction_id")
            .bind(run.interaction.day).bind(&run.id).bind(sequence).bind(s.ordinal).bind(s.weight).bind(s.byte_start).bind(s.byte_end).bind(text).bind(text.len()!=s.text.len()).fetch_one(&mut *self.0).await?;
        Ok(())
    }
}
