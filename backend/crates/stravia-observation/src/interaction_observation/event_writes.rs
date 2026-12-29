//! 事件是一份完整的不可变事实。规范项元数据随事件写入；正文和工具结果只写
//! 同一张有序引用表，既表达事件内顺序，又让内容回收能按 content_id 反查。
//! PostgreSQL 小批通过可写 CTE 连同活动水位一次提交，SQLite 按外键依赖顺序写。

use serde_json::Value;
use sqlx::QueryBuilder;

use super::store::{attrs_value, encode_attrs, event_operation_id, event_tool_id};

// 给旧 SQLite 的 999 个绑定参数上限留余量。普通事件不绑定规范项的空列。
const EVENT_ROWS_PER_INSERT: usize = 900 / 13;
const REF_ROWS_PER_INSERT: usize = 900 / 5;

struct EventRow {
    sequence: i64,
    occurred_at: i64,
    kind: String,
    attrs: Option<Vec<u8>>,
    tool_id: Option<String>,
    operation_id: Option<String>,
    block: Option<BlockRow>,
}

/// Canonical Item 独有的元数据。身份、序号和通道只从所属事件获得。
pub(super) struct BlockRow {
    pub model_turn_id: Option<String>,
    pub attempt_id: Option<String>,
    pub item_ordinal: i64,
    pub complete: bool,
    pub envelope: Option<Vec<u8>>,
}

struct RefRow {
    sequence: i64,
    ordinal: i64,
    content_id: i64,
    tool: Option<(String, bool)>,
}

/// 同一 Run 的一个事务内的待写行；事件行的 Interaction 与 Run 对整批相同。
pub(super) struct EventWrites<'a> {
    interaction_id: &'a str,
    run_id: &'a str,
    pub(super) day: Option<chrono::NaiveDate>,
    events: Vec<EventRow>,
    refs: Vec<RefRow>,
}

impl<'a> EventWrites<'a> {
    /// 创建命令级缓冲，所有事件共享同一交互和 Run。
    pub(super) fn new(interaction_id: &'a str, run_id: &'a str) -> Self {
        Self {
            interaction_id,
            run_id,
            day: None,
            events: Vec::new(),
            refs: Vec::new(),
        }
    }

    pub(super) fn on_day(mut self, day: Option<chrono::NaiveDate>) -> Self {
        self.day = day;
        self
    }

    /// 记录无规范块的事实；属性无法编码时不追加。
    pub(super) fn push_event(
        &mut self,
        sequence: i64,
        occurred_at: i64,
        kind: &str,
        payload: &Value,
    ) -> anyhow::Result<()> {
        self.push_fact(sequence, occurred_at, kind, payload, None)
    }

    /// 直接把规范块归入所属事实，避免随后按序号修改事件；编码错误交给调用方回滚。
    pub(super) fn push_fact(
        &mut self,
        sequence: i64,
        occurred_at: i64,
        kind: &str,
        payload: &Value,
        block: Option<BlockRow>,
    ) -> anyhow::Result<()> {
        let attrs = attrs_value(payload);
        self.events.push(EventRow {
            sequence,
            occurred_at,
            kind: kind.to_owned(),
            block,
            attrs: encode_attrs(payload)?,
            tool_id: event_tool_id(attrs).map(str::to_owned),
            operation_id: event_operation_id(attrs).map(str::to_owned),
        });
        Ok(())
    }

    /// 内容 ID 按规范项内顺序登记。序号超出存储范围时返回错误。
    pub(super) fn push_refs(&mut self, sequence: i64, content_ids: &[i64]) -> anyhow::Result<()> {
        for (ordinal, content_id) in content_ids.iter().enumerate() {
            self.refs.push(RefRow {
                sequence,
                ordinal: i64::try_from(ordinal)?,
                content_id: *content_id,
                tool: None,
            });
        }
        Ok(())
    }

    /// 一个事件的逐项工具结果：`tools` 为 `(tool_id, is_error)`，与 `content_ids` 同序，下标即 ordinal。
    pub(super) fn push_tool_results(
        &mut self,
        sequence: i64,
        tools: impl ExactSizeIterator<Item = (String, bool)>,
        content_ids: &[i64],
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            tools.len() == content_ids.len(),
            "tool results and interned contents differ in length"
        );
        for (ordinal, (tool, content_id)) in tools.zip(content_ids).enumerate() {
            self.refs.push(RefRow {
                sequence,
                ordinal: i64::try_from(ordinal)?,
                content_id: *content_id,
                tool: Some(tool),
            });
        }
        Ok(())
    }
}

/// 事件持久化后在同一命令保存点内推进的水位。需要重算状态时返回实际 Run 快照。
#[derive(Clone, Copy)]
pub(super) enum Progress {
    /// 诊断保存点回滚，两张摘要一起回退到仍存在的准入事件。
    RestoreAdmission(i64),
    /// 非状态事件先推进 Run，调用方按命令类型决定能否合并 Interaction 水位。
    Activity { sequence: i64, at: i64 },
    /// 最后一条 UPDATE 返回的状态用于 Interaction 投影，不能用事件时间覆盖较新的活动。
    Refresh {
        sequence: i64,
        at: i64,
        background_delta: i8,
        input_sequence: Option<i64>,
        /// 仅允许计量命令把投影推迟到外层事务提交。
        defer_projection: bool,
    },
}

enum Insert<'a> {
    Events(&'a mut [EventRow]),
    Refs(&'a mut [RefRow]),
    Run(Progress),
    Interaction(i64),
}

macro_rules! flush_writes {
    ($name:ident, $push:ident, $db:ty, $writable_cte:literal, $project:ident) => {
        impl Insert<'_> {
            fn $push(self, insert: &mut QueryBuilder<$db>, interaction_id: &str, run_id: &str) {
                match self {
                    Insert::Run(progress) => {
                        insert.push("UPDATE inference_run_observations SET last_event_sequence=");
                        match progress {
                            Progress::RestoreAdmission(sequence) => { insert.push_bind(sequence); }
                            Progress::Activity { sequence, at } | Progress::Refresh { sequence, at, .. } => {
                                insert.push_bind(sequence)
                                    .push(if $writable_cte { ",last_active_at=GREATEST(last_active_at," } else { ",last_active_at=MAX(last_active_at," })
                                    .push_bind(at).push(")");
                            }
                        }
                        if let Progress::Refresh { background_delta, .. } = progress {
                            match background_delta {
                                1 => { insert.push(",background_active=background_active+1"); }
                                -1 => { insert.push(if $writable_cte {
                                    ",background_active=GREATEST(background_active-1,0)"
                                } else {
                                    ",background_active=MAX(background_active-1,0)"
                                }); }
                                0 => {}
                                _ => unreachable!("one activity transition per event"),
                            }
                        }
                        insert.push(" WHERE id=").push_bind(run_id);
                        if matches!(progress, Progress::Refresh { .. }) {
                            insert.push(" RETURNING status,background_active,last_active_at");
                        }
                    }
                    Insert::Interaction(sequence) => {
                        insert.push("UPDATE interaction_observations SET last_event_sequence=")
                            .push_bind(sequence).push(" WHERE id=").push_bind(interaction_id);
                    }
                    Insert::Events(rows) => {
                        let with_blocks = rows.iter().any(|event| event.block.is_some());
                        insert.push("INSERT INTO observation_events(sequence,occurred_at,interaction_id,run_id,kind,attrs,tool_id,operation_id");
                        if with_blocks {
                            insert.push(",model_turn_id,attempt_id,item_ordinal,complete,envelope");
                        }
                        insert.push(") ");
                        insert.push_values(rows, |mut row, event| {
                            row.push_bind(event.sequence)
                                .push_bind(event.occurred_at)
                                .push_bind(interaction_id)
                                .push_bind(run_id)
                                .push_bind(std::mem::take(&mut event.kind))
                                .push_bind(event.attrs.take())
                                .push_bind(event.tool_id.take())
                                .push_bind(event.operation_id.take());
                            if with_blocks {
                                if let Some(block) = event.block.take() {
                                    row.push_bind(block.model_turn_id)
                                        .push_bind(block.attempt_id)
                                        .push_bind(block.item_ordinal)
                                        .push_bind(block.complete)
                                        .push_bind(block.envelope);
                                } else {
                                    row.push("NULL,NULL,NULL,NULL,NULL");
                                }
                            }
                        });
                    }
                    Insert::Refs(rows) => {
                        let with_tools = rows.iter().any(|reference| reference.tool.is_some());
                        insert.push("INSERT INTO observation_event_contents(sequence,ordinal,content_id");
                        if with_tools {
                            insert.push(",tool_id,is_error");
                        }
                        insert.push(") ");
                        insert.push_values(rows, |mut row, reference| {
                            row.push_bind(reference.sequence)
                                .push_bind(reference.ordinal)
                                .push_bind(reference.content_id);
                            if with_tools {
                                if let Some((tool_id, is_error)) = reference.tool.take() {
                                    row.push_bind(tool_id).push_bind(is_error);
                                } else {
                                    row.push("NULL,NULL");
                                }
                            }
                        });
                    }
                }
            }
        }

        impl EventWrites<'_> {
            /// 在调用方事务内写入并清空缓冲；后续语句要读取这些行时（如用量修订）先调用。
            /// 任一语句出错均由调用方回滚事务，不可重用本次缓冲。
            pub(super) async fn $name(
                &mut self,
                tx: &mut sqlx::ConnectionHandle<'_, $db>,
                mut progress: Option<Progress>,
            ) -> anyhow::Result<()> {
                let refresh = progress;
                let mut events = std::mem::take(&mut self.events);
                let mut refs = std::mem::take(&mut self.refs);
                // 小批只派发一次：PostgreSQL 使用不互读的可写 CTE，SQLite 以匿名
                // 占位符按语句连续绑定、按外键顺序执行。大批仍逐片限制工作集。
                let combine = events.len() <= EVENT_ROWS_PER_INSERT
                    && refs.len() <= REF_ROWS_PER_INSERT;
                let mut events = events.chunks_mut(EVENT_ROWS_PER_INSERT);
                let mut refs = refs.chunks_mut(REF_ROWS_PER_INSERT);
                let mut interaction = match progress {
                    Some(Progress::RestoreAdmission(seq)) => Some(seq),
                    _ => None,
                };
                let mut left = events.len() + refs.len()
                    + usize::from(progress.is_some()) + usize::from(interaction.is_some());
                // 跨 await 只保存分片游标；不持有借用行切片的 Map 构造器。
                while left > 0 {
                    let mut insert = QueryBuilder::<$db>::new("");
                    let mut count = if combine { left } else { 1 };
                    left -= count;
                    if $writable_cte && count > 1 {
                        insert.push("WITH ");
                    }
                    while count > 0 {
                        let statement = if let Some(rows) = events.next() {
                            Insert::Events(rows)
                        } else if let Some(rows) = refs.next() {
                            Insert::Refs(rows)
                        } else if let Some(progress) = progress.take() {
                            Insert::Run(progress)
                        } else {
                            Insert::Interaction(interaction.take().expect("admission watermark"))
                        };
                        count -= 1;
                        if $writable_cte && count > 0 {
                            insert.push(match &statement {
                                Insert::Events(_) => "write_events AS (",
                                Insert::Refs(_) => "write_refs AS (",
                                Insert::Run(_) => "touch_run AS (",
                                Insert::Interaction(_) => unreachable!("interaction is always last"),
                            });
                        }
                        statement.$push(&mut insert, self.interaction_id, self.run_id);
                        if count > 0 {
                            insert.push(if !$writable_cte { "; " } else if count > 1 { "), " } else { ") " });
                        }
                    }
                    // 返回行只能来自最后一条语句。分片、内容引用或 Run 更新失败，
                    // 均不会提前修改保存点外的批内投影。
                    if left == 0 && let Some(Progress::Refresh { sequence, input_sequence, defer_projection, .. }) = refresh {
                        let row = insert.build_query_as().fetch_optional(&mut *tx).await?;
                        return super::store::$project(tx, self.interaction_id, sequence, input_sequence, row, defer_projection).await;
                    }
                    insert.build().execute(&mut *tx).await?;
                }
                Ok(())
            }
        }
    };
}

flush_writes!(
    flush_sqlite,
    push_sqlite,
    sqlx::Sqlite,
    false,
    project_touched_sqlite
);
impl EventWrites<'_> {
    // PG 的事件头已在应用投影前 INSERT RETURNING；补全事实后才写引用。
    pub(super) async fn flush_postgres(
        &mut self,
        tx: &mut sqlx::PgConnection<'_>,
        progress: Option<Progress>,
    ) -> anyhow::Result<()> {
        let day = self
            .day
            .ok_or_else(|| anyhow::anyhow!("missing event partition day"))?;
        for event in self.events.drain(..) {
            if event.attrs.is_none() && event.block.is_none() {
                continue;
            }
            let b = event.block;
            sqlx::query("UPDATE observation_events SET attrs=$2,tool_id=$3,operation_id=$4,model_turn_id=$5,attempt_id=$6,item_ordinal=$7,complete=$8,envelope=$9 WHERE sequence=$1 AND run_id=$10 AND partition_day=$11 RETURNING sequence")
              .bind(event.sequence).bind(event.attrs).bind(event.tool_id).bind(event.operation_id).bind(b.as_ref().and_then(|b|b.model_turn_id.as_deref())).bind(b.as_ref().and_then(|b|b.attempt_id.as_deref())).bind(b.as_ref().map(|b|b.item_ordinal)).bind(b.as_ref().map(|b|b.complete)).bind(b.as_ref().and_then(|b|b.envelope.as_deref())).bind(self.run_id).bind(day).fetch_one(&mut *tx).await?;
        }
        if !self.refs.is_empty() {
            // PG 按列绑定，保留跨事件的原 sequence、ordinal 和可空工具位。
            for refs in self.refs.chunks(4096) {
                let (sequences, ordinals, ids, tools, errors): (
                    Vec<_>,
                    Vec<_>,
                    Vec<_>,
                    Vec<_>,
                    Vec<_>,
                ) = refs
                    .iter()
                    .map(|r| {
                        (
                            r.sequence,
                            r.ordinal,
                            r.content_id,
                            r.tool.as_ref().map(|t| t.0.as_str()),
                            r.tool.as_ref().map(|t| t.1),
                        )
                    })
                    .collect();
                sqlx::query(
                    "INSERT INTO observation_event_contents(partition_day,sequence,ordinal,content_id,tool_id,is_error) \
                     SELECT $1,* FROM unnest($2::bigint[],$3::bigint[],$4::bigint[],$5::text[],$6::boolean[])",
                )
                .bind(day)
                .bind(sequences)
                .bind(ordinals)
                .bind(ids)
                .bind(tools)
                .bind(errors)
                .execute(&mut *tx)
                .await?;
            }
            self.refs.clear();
        }
        let Some(progress) = progress else {
            return Ok(());
        };
        let (sequence, at, delta) = match progress {
            Progress::RestoreAdmission(seq) => {
                sqlx::query("UPDATE interaction_observations SET last_event_sequence=GREATEST(last_event_sequence,$1) WHERE id=$2 AND partition_day=$3").bind(seq).bind(self.interaction_id).bind(day).execute(&mut *tx).await?;
                (seq, None, 0)
            }
            Progress::Activity { sequence, at } => (sequence, Some(at), 0),
            Progress::Refresh {
                sequence,
                at,
                background_delta,
                ..
            } => (sequence, Some(at), i64::from(background_delta)),
        };
        let row=sqlx::query_as("UPDATE inference_run_observations SET last_event_sequence=GREATEST(last_event_sequence,$1),last_active_at=GREATEST(last_active_at,$2),background_active=GREATEST(0,background_active+$3) WHERE id=$4 AND partition_day=$5 RETURNING status,background_active,(extract(epoch FROM last_active_at)*1000)::bigint").bind(sequence).bind(at.and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)).bind(delta).bind(self.run_id).bind(day).fetch_optional(&mut *tx).await?;
        if let Progress::Refresh {
            input_sequence,
            defer_projection,
            ..
        } = progress
        {
            super::store::project_touched_postgres(
                tx,
                day,
                self.interaction_id,
                sequence,
                input_sequence,
                row,
                defer_projection,
            )
            .await?;
        }
        Ok(())
    }
}
