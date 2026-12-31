//! 读取侧把归一化行还原成事件视图。
//!
//! 事件表保存块元数据，`attrs` 只含 kind 独有属性，正文在共享内容存储。
//! 批量读取后统一回填 `ObservationEvent.payload`，避免每个查询各写一套拼装逻辑。

use std::collections::HashMap;

use anyhow::Context;
use serde_json::{Value, json};
use sqlx::Row;

use crate::content_store::Body;

use super::{
    blocks::{BlockChannel, fill},
    content_refs::read_scoped,
    store::ObservationStore,
    types::{ObservationEvent, canonical_item_block_id},
};

/// 每条查询绑定的事件序号数，低于 SQLite 的绑定参数限制。
const SEQUENCE_BATCH: usize = 400;

struct BlockRow {
    model_turn_id: Option<String>,
    attempt_id: Option<String>,
    item_ordinal: i64,
    complete: bool,
    envelope: Option<Value>,
}

/// 批量回填需要正文的 kind；其余事件只把 attrs 解码成 payload。
pub(super) async fn hydrate(
    store: &ObservationStore,
    events: &mut [ObservationEvent],
) -> anyhow::Result<()> {
    let sequences = body_sequences(events);
    if sequences.is_empty() {
        return Ok(());
    }
    let rows = load_rows(store, &sequences).await?;
    let contents = read_bodies(store, events, &rows).await?;
    apply_body_payloads(events, &rows, &contents, &sequences)
}

fn body_sequences(events: &[ObservationEvent]) -> Vec<i64> {
    events
        .iter()
        .filter(|event| {
            matches!(
                event.kind.as_str(),
                "model_thinking"
                    | "client_visible_content"
                    | "user_input_recorded"
                    | "client_tool_result"
            )
        })
        .map(|event| event.sequence)
        .collect()
}

/// 详情页只含一个 Interaction；引用与正文必须从同一连接读取。
pub(super) async fn hydrate_interaction<
    S: std::ops::DerefMut<Target = sqlx::SqliteConnection<'static>>,
    P: std::ops::DerefMut<Target = sqlx::PgConnection<'static>>,
>(
    reader: &mut super::query::InteractionReader<S, P>,
    id: &str,
    days: &[chrono::NaiveDate],
    events: &mut [ObservationEvent],
) -> anyhow::Result<()> {
    use super::query::InteractionReader;
    let sequences = body_sequences(events);
    if sequences.is_empty() {
        return Ok(());
    }
    let rows = match reader {
        InteractionReader::Sqlite(conn) => load_rows_sqlite(conn, &sequences).await?,
        InteractionReader::Postgres(conn) => {
            load_rows_postgres(conn, &sequences, Some(days)).await?
        }
    };
    let ids: Vec<_> = rows
        .refs
        .values()
        .flatten()
        .copied()
        .chain(
            rows.tool_results
                .values()
                .flatten()
                .map(|row| row.content_id),
        )
        .collect();
    let contents = BodySet(vec![reader.read_interaction_bodies(id, &ids).await?]);
    apply_body_payloads(events, &rows, &contents, &sequences)
}

/// 只回填 `sequences` 中的事件；建索引只请求可检索的 kind，其余事件保持原样。
fn apply_body_payloads(
    events: &mut [ObservationEvent],
    rows: &BodyRows,
    contents: &BodySet,
    sequences: &[i64],
) -> anyhow::Result<()> {
    let wanted: std::collections::HashSet<i64> = sequences.iter().copied().collect();
    let BodyRows {
        blocks,
        refs,
        tool_results,
    } = rows;
    for event in events
        .iter_mut()
        .filter(|event| wanted.contains(&event.sequence))
    {
        match event.kind.as_str() {
            "model_thinking" | "client_visible_content" => {
                let block = blocks.get(&event.sequence).with_context(|| {
                    format!("observation block row missing for event {}", event.sequence)
                })?;
                let bodies = bodies_for(event.sequence, refs.get(&event.sequence), contents)?;
                let (channel, name) = if event.kind == "model_thinking" {
                    (BlockChannel::Thinking, "thinking")
                } else {
                    (BlockChannel::Visible, "visible")
                };
                let filled = fill(block.envelope.as_ref(), &bodies, channel)
                    .with_context(|| format!("restore block body of event {}", event.sequence))?;
                let run_id = event.run_id.as_deref().context("block without run")?;
                let interaction_id = event
                    .interaction_id
                    .as_deref()
                    .context("block without interaction")?;
                let scope = block.attempt_id.as_deref().unwrap_or(run_id);
                let item_ordinal = usize::try_from(block.item_ordinal).with_context(|| {
                    format!("invalid block item ordinal {}", block.item_ordinal)
                })?;
                let block_id = canonical_item_block_id(scope, item_ordinal);
                let mut payload = json!({
                    "kind": event.kind,
                    "text": filled.text,
                    "parts": filled.parts,
                    "block_id": block_id,
                    "item": filled.item,
                    "complete": block.complete,
                    "channel": name,
                    "interaction_id": interaction_id,
                    "run_id": run_id,
                });
                if channel == BlockChannel::Thinking {
                    payload["model_turn_id"] = json!(block.model_turn_id);
                    payload["attempt_id"] = json!(block.attempt_id);
                }
                // 首次接收时间与接收顺序在事件 attrs 里，块元数据重建时要带上。
                for key in ["first_received_at", "receive_order"] {
                    if let Some(value) = event.payload.get(key) {
                        payload[key] = value.clone();
                    }
                }
                event.payload = payload;
            }
            "user_input_recorded" => {
                let bodies = bodies_for(event.sequence, refs.get(&event.sequence), contents)?;
                let text = bodies
                    .iter()
                    .map(|body| body.text())
                    .collect::<anyhow::Result<Vec<_>>>()?
                    .join("\n");
                event.payload["text"] = Value::String(text);
            }
            "client_tool_result" => {
                let results = tool_results
                    .get(&event.sequence)
                    .into_iter()
                    .flatten()
                    .map(|row| {
                        let body = contents.get(&row.content_id).with_context(|| {
                            format!(
                                "tool result content {} missing for event {}",
                                row.content_id, event.sequence
                            )
                        })?;
                        Ok(json!({
                            "tool_id": row.tool_id,
                            "content": body.value()?,
                            "is_error": row.is_error,
                        }))
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?;
                event.payload["results"] = Value::Array(results);
            }
            _ => {}
        }
    }
    Ok(())
}

/// 按 Principal 分批读到的正文；content id 全局唯一，查找时逐批尝试。
struct BodySet(Vec<crate::content_store::Bodies>);

impl BodySet {
    fn get(&self, id: &i64) -> Option<&Body> {
        self.0.iter().find_map(|bodies| bodies.get(*id))
    }
}

/// 事件引用的全部正文，按引用顺序；任何一个读不到都是存储损坏，不能静默少拼一段。
fn bodies_for<'a>(
    sequence: i64,
    refs: Option<&Vec<i64>>,
    contents: &'a BodySet,
) -> anyhow::Result<Vec<&'a Body>> {
    refs.into_iter()
        .flatten()
        .map(|content_id| {
            contents.get(content_id).with_context(|| {
                format!("content {content_id} referenced by event {sequence} is missing")
            })
        })
        .collect()
}

/// 正文按交互 Principal 所在的 scope 读取；content id 全局唯一，合并成一张表。
async fn read_bodies(
    store: &ObservationStore,
    events: &[ObservationEvent],
    rows: &BodyRows,
) -> anyhow::Result<BodySet> {
    let BodyRows {
        refs, tool_results, ..
    } = rows;
    let referenced = events.iter().filter(|event| {
        refs.contains_key(&event.sequence) || tool_results.contains_key(&event.sequence)
    });
    let interactions: Vec<String> = referenced
        .clone()
        .filter_map(|event| event.interaction_id.as_ref())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .cloned()
        .collect();
    let principals = store.interaction_principals(&interactions).await?;
    let mut by_principal: HashMap<&str, Vec<i64>> = HashMap::new();
    for event in referenced {
        let principal = event
            .interaction_id
            .as_ref()
            .and_then(|id| principals.get(id))
            .with_context(|| {
                format!(
                    "event {} references content but has no interaction principal",
                    event.sequence
                )
            })?;
        let ids = by_principal.entry(principal.as_str()).or_default();
        if let Some(contents) = refs.get(&event.sequence) {
            ids.extend_from_slice(contents);
        }
        if let Some(results) = tool_results.get(&event.sequence) {
            ids.extend(results.iter().map(|row| row.content_id));
        }
    }
    let mut contents = Vec::with_capacity(by_principal.len());
    for (principal, ids) in by_principal {
        contents.push(read_scoped(store, principal, &ids).await?);
    }
    Ok(BodySet(contents))
}

pub(crate) async fn index_events_sqlite(
    connection: &mut sqlx::SqliteConnection<'_>,
    id: &str,
    after: i64,
    limit: i64,
) -> anyhow::Result<Vec<ObservationEvent>> {
    let rows = sqlx::query("SELECT sequence,occurred_at,interaction_id,run_id,rejection_id,kind,attrs FROM observation_events WHERE interaction_id=$1 AND sequence>$2 ORDER BY sequence LIMIT $3")
        .bind(id).bind(after).bind(limit).fetch_all(&mut *connection).await?;
    let mut events = super::query::map_sqlite_events(rows)?;
    if !events.is_empty() {
        let principal: String =
            sqlx::query_scalar("SELECT principal FROM interaction_observations WHERE id=$1")
                .bind(id)
                .fetch_one(&mut *connection)
                .await?;
        hydrate_sqlite_transaction(connection, &mut events, &principal).await?;
    }
    Ok(events)
}

/// 仅供终态整页重建。调用方在同一读快照内核过主体、事件数与字节预算；
/// 每组只用一个内容作用域，不能把不同 Principal 的引用合并回填。
pub(crate) async fn terminal_events_sqlite(
    conn: &mut sqlx::SqliteConnection<'_>,
    principal: &str,
    sequences: &[i64],
) -> anyhow::Result<HashMap<String, Vec<ObservationEvent>>> {
    let mut results = HashMap::<String, Vec<ObservationEvent>>::new();
    for chunk in sequences.chunks(SEQUENCE_BATCH) {
        let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "SELECT sequence,occurred_at,interaction_id,run_id,rejection_id,kind,attrs FROM observation_events WHERE sequence IN (",
        );
        let mut bindings = query.separated(",");
        for sequence in chunk {
            bindings.push_bind(*sequence);
        }
        bindings.push_unseparated(") ORDER BY sequence");
        let mut events =
            super::query::map_sqlite_events(query.build().fetch_all(&mut *conn).await?)?;
        hydrate_sqlite_transaction(conn, &mut events, principal).await?;
        for event in events {
            let id = event
                .interaction_id
                .as_deref()
                .context("index event without interaction")?;
            if let Some(group) = results.get_mut(id) {
                group.push(event);
            } else {
                results.insert(id.to_owned(), vec![event]);
            }
        }
    }
    Ok(results)
}

/// 在建索引事务内回填可检索事件的载荷；行与池读取共用同一份查询。
async fn hydrate_sqlite_transaction(
    connection: &mut sqlx::SqliteConnection<'_>,
    events: &mut [ObservationEvent],
    principal: &str,
) -> anyhow::Result<()> {
    let sequences: Vec<i64> = events
        .iter()
        .filter(|event| {
            matches!(
                event.kind.as_str(),
                "client_visible_content" | "user_input_recorded"
            )
        })
        .map(|event| event.sequence)
        .collect();
    let rows = load_rows_sqlite(connection, &sequences).await?;
    let ids: Vec<i64> = rows.refs.values().flatten().copied().collect();
    let contents = if ids.is_empty() {
        BodySet(Vec::new())
    } else {
        let scope = crate::content_store::sqlite::scope_id(
            connection,
            &super::content_refs::scope_key(principal),
        )
        .await?;
        let bodies = match scope {
            Some(scope) => crate::content_store::sqlite::read(connection, scope, &ids).await?,
            None => Vec::new(),
        };
        BodySet(vec![crate::content_store::Bodies::from_rows(bodies)])
    };
    apply_body_payloads(events, &rows, &contents, &sequences)
}

#[derive(Debug)]
struct ToolResultRow {
    tool_id: String,
    is_error: bool,
    content_id: i64,
}

/// 事件的块元数据、正文引用与工具结果，按事件序号索引。
struct BodyRows {
    blocks: HashMap<i64, BlockRow>,
    refs: HashMap<i64, Vec<i64>>,
    tool_results: HashMap<i64, Vec<ToolResultRow>>,
}

async fn load_rows(store: &ObservationStore, sequences: &[i64]) -> anyhow::Result<BodyRows> {
    match store {
        ObservationStore::Sqlite(pool, _) => {
            let mut connection = pool.acquire().await?;
            load_rows_sqlite(&mut connection, sequences).await
        }
        ObservationStore::Postgres(pool, _) => {
            let mut connection = pool.acquire().await?;
            load_rows_postgres(&mut connection, sequences, None).await
        }
    }
}

/// 池读取与建索引事务读取同一组行；按连接实现，事务内读取才能看到未提交的写入。
macro_rules! row_loader {
    ($name:ident, $connection:ty, $db:ty, $refs:literal $(, $days:ident)?) => {
        async fn $name(
            connection: &mut $connection,
            sequences: &[i64],
            $($days: Option<&[chrono::NaiveDate]>,)?
        ) -> anyhow::Result<BodyRows> {
            let mut rows = BodyRows {
                blocks: HashMap::new(),
                refs: HashMap::new(),
                tool_results: HashMap::new(),
            };
            // 日期数组需在规划时可见，否则通用计划仍会锁定所有叶表。
            let persistent = true $(&& $days.is_none())?;
            for chunk in sequences.chunks(SEQUENCE_BATCH) {
                let mut query = sqlx::QueryBuilder::<$db>::new(
                    "SELECT sequence,model_turn_id,attempt_id,item_ordinal,complete,envelope FROM observation_events WHERE item_ordinal IS NOT NULL AND sequence IN (",
                );
                let mut separated = query.separated(",");
                for sequence in chunk {
                    separated.push_bind(*sequence);
                }
                separated.push_unseparated(")");
                $(if let Some(days) = $days {
                    query.push(" AND partition_day=ANY(").push_bind(days).push(")");
                })?
                for row in query.build().persistent(persistent).fetch_all(&mut *connection).await? {
                    let envelope: Option<Vec<u8>> = row.try_get("envelope")?;
                    rows.blocks.insert(
                        row.try_get("sequence")?,
                        BlockRow {
                            model_turn_id: row.try_get("model_turn_id")?,
                            attempt_id: row.try_get("attempt_id")?,
                            item_ordinal: row.try_get("item_ordinal")?,
                            complete: row.try_get("complete")?,
                            envelope: envelope
                                .map(|bytes| -> anyhow::Result<Value> {
                                    Ok(serde_json::from_slice(&crate::storage_codec::decode(
                                        &bytes,
                                    )?)?)
                                })
                                .transpose()?,
                        },
                    );
                }
                let mut query = sqlx::QueryBuilder::<$db>::new(
                    $refs,
                );
                let mut separated = query.separated(",");
                for sequence in chunk {
                    separated.push_bind(*sequence);
                }
                separated.push_unseparated(")");
                $(if let Some(days) = $days {
                    query.push(" AND partition_day=ANY(").push_bind(days).push(")");
                })?
                query.push(" ORDER BY sequence,ordinal");
                for row in query.build().persistent(persistent).fetch_all(&mut *connection).await? {
                    let sequence = row.try_get("sequence")?;
                    let content_id = row.try_get("content_id")?;
                    if let Some(tool_id) = row.try_get::<Option<String>, _>("tool_id")? {
                        rows.tool_results
                            .entry(sequence)
                            .or_default()
                            .push(ToolResultRow {
                                tool_id,
                                is_error: row.try_get("is_error")?,
                                content_id,
                            });
                    } else {
                        rows.refs.entry(sequence).or_default().push(content_id);
                    }
                }
            }
            Ok(rows)
        }
    };
}

row_loader!(
    load_rows_sqlite,
    sqlx::SqliteConnection<'_>,
    sqlx::Sqlite,
    "SELECT sequence,content_id,tool_id,is_error FROM observation_event_contents WHERE sequence IN ("
);
row_loader!(load_rows_postgres, sqlx::PgConnection<'_>, sqlx::Postgres,
    "SELECT sequence,t.content_id,t.tool_id,t.is_error FROM observation_events e CROSS JOIN LATERAL
        unnest(e.content_ids,e.tool_ids,e.tool_is_errors) WITH ORDINALITY t(content_id,tool_id,is_error,ordinal)
        WHERE e.content_ids IS NOT NULL AND sequence IN (", days);
