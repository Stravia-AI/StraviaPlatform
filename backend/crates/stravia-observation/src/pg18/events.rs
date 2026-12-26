use super::observations::{ObservationTx, Rejection, Run};
use crate::storage_codec;
use anyhow::Result;
use chrono::{DateTime, Utc};

type Time = DateTime<Utc>;
pub enum Source<'a> {
    Run(&'a Run),
    Rejection(&'a Rejection),
}

/// 明文只经过一次 storage_codec；已压缩/加密的二进制直接交给 EXTERNAL BYTEA。
pub enum Payload<'a> {
    Plain(&'a [u8]),
    Encoded(&'a [u8]),
}
impl Payload<'_> {
    fn bytes(self) -> Result<Vec<u8>> {
        match self {
            Self::Plain(b) => storage_codec::encode(b.into()),
            Self::Encoded(b) => Ok(b.to_vec()),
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
            Source::Rejection(r) => (r.day, None, None, Some(&r.id)),
        };
        let item = event.item.as_ref();
        let sequence: i64 = sqlx::query_scalar("INSERT INTO observation_events
            (partition_day,interaction_id,run_id,rejection_id,occurred_at,kind,attrs,item_ordinal,complete,model_turn_id,attempt_id,envelope)
            VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12) RETURNING sequence")
            .bind(day).bind(interaction).bind(run).bind(rejection).bind(event.occurred_at).bind(event.kind)
            .bind(event.attrs.map(Payload::bytes).transpose()?).bind(item.map(|i| i.ordinal)).bind(item.map(|i| i.complete))
            .bind(item.and_then(|i| i.turn)).bind(item.and_then(|i| i.attempt))
            .bind(event.item.and_then(|i| i.envelope).map(Payload::bytes).transpose()?).fetch_one(&mut *self.0).await?;
        if !event.contents.is_empty() {
            sqlx::query("INSERT INTO observation_event_contents (partition_day,sequence,ordinal,content_id,tool_id,is_error)
                SELECT $1,$2,n-1,id,tool,err FROM unnest($3::bigint[],$4::text[],$5::boolean[]) WITH ORDINALITY c(id,tool,err,n)")
                .bind(day).bind(sequence).bind(event.contents.iter().map(|c| c.id).collect::<Vec<_>>())
                .bind(event.contents.iter().map(|c| c.tool.map(|t|t.0)).collect::<Vec<_>>())
                .bind(event.contents.iter().map(|c| c.tool.map(|t|t.1)).collect::<Vec<_>>()).execute(&mut *self.0).await?;
        }
        if let Some(id) = rejection {
            sqlx::query("UPDATE rejected_request_observations SET last_event_sequence=greatest(last_event_sequence,$3) WHERE partition_day=$1 AND id=$2")
                .bind(day).bind(id).bind(sequence).execute(&mut *self.0).await?;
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
                sqlx::query("INSERT INTO observation_tail_sources (partition_day,interaction_id,principal,run_id,last_unit_hash,generation_node_id,expires_at)
                    SELECT partition_day,id,principal,$3,$4,$5,$6 FROM interaction_observations WHERE partition_day=$1 AND id=$2
                    ON CONFLICT (run_id,partition_day) DO UPDATE SET last_unit_hash=excluded.last_unit_hash,
                    generation_node_id=excluded.generation_node_id, expires_at=excluded.expires_at RETURNING run_id")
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
        sqlx::query("WITH segment AS (
            INSERT INTO history_search_segments (partition_day,interaction_id,principal,root_id,event_sequence,segment_ordinal,role_weight,occurred_at,byte_start,byte_end,tokens)
            SELECT e.partition_day,e.interaction_id,i.principal,i.root_id,e.sequence,$4,$5,e.occurred_at,$6,$7,to_tsvector('simple',$8)
            FROM observation_events e JOIN interaction_observations i ON (i.partition_day,i.id)=(e.partition_day,e.interaction_id)
            WHERE e.partition_day=$1 AND e.run_id=$2 AND e.sequence=$3 RETURNING *)
            INSERT INTO history_search_interactions AS h (partition_day,interaction_id,principal,root_id,occurred_at,last_event_sequence,segment_count,merged_tokens)
            SELECT partition_day,interaction_id,principal,root_id,occurred_at,event_sequence,1,tokens FROM segment
            ON CONFLICT (partition_day,interaction_id) DO UPDATE SET merged_tokens=h.merged_tokens || excluded.merged_tokens,
            occurred_at=greatest(h.occurred_at,excluded.occurred_at),last_event_sequence=greatest(h.last_event_sequence,excluded.last_event_sequence),
            segment_count=h.segment_count+1 RETURNING interaction_id")
            .bind(run.interaction.day).bind(&run.id).bind(sequence).bind(s.ordinal).bind(s.weight).bind(s.byte_start).bind(s.byte_end).bind(s.text).fetch_one(&mut *self.0).await?;
        Ok(())
    }
}
