//! 按 Interaction 在事务内维护历史检索索引。
//!
//! 索引只存规范化词元；进度与段一起提交，正文回填或写入失败时保留原索引。

use std::collections::{HashMap, HashSet};

use futures::{StreamExt, TryStreamExt, stream};
use sqlx::{PgPool, SqlitePool};

use super::{
    render::indexable_event_text,
    search_text::{Token, tokenize},
};
use crate::interaction_observation::{
    ObservationEvent, eligible, index_events_sqlite, terminal_events_sqlite,
};

const EVENT_BATCH: i64 = 500;
const SEGMENT_TOKENS: usize = 256;
const SEGMENT_OVERLAP: usize = 15;

struct IndexText {
    sequence: i64,
    occurred_at: i64,
    weight: i32,
    text: String,
}

fn index_texts(events: Vec<ObservationEvent>) -> impl Iterator<Item = IndexText> {
    events.into_iter().filter_map(|event| {
        let text = indexable_event_text(&event)?;
        Some(IndexText {
            sequence: event.sequence,
            occurred_at: event.occurred_at,
            weight: text.weight,
            text: text.text,
        })
    })
}

struct Segment<'a> {
    ordinal: i64,
    start: i64,
    end: i64,
    tokens: &'a [Token],
}

fn segments(tokens: &[Token]) -> Vec<Segment<'_>> {
    let mut result = Vec::new();
    let mut start = 0;
    while start < tokens.len() {
        let end = (start + SEGMENT_TOKENS).min(tokens.len());
        let slice = &tokens[start..end];
        result.push(Segment {
            ordinal: result.len() as i64,
            start: slice.iter().map(|token| token.range.start).min().unwrap() as i64,
            end: slice.iter().map(|token| token.range.end).max().unwrap() as i64,
            tokens: slice,
        });
        if end == tokens.len() {
            break;
        }
        start = end - SEGMENT_OVERLAP;
    }
    result
}

struct SqliteSegment {
    sequence: i64,
    occurred_at: i64,
    weight: i32,
    ordinal: i64,
    start: i64,
    end: i64,
    tokens: String,
}

impl SqliteSegment {
    fn new(event: &IndexText, segment: &Segment<'_>) -> Self {
        let len = segment
            .tokens
            .iter()
            .map(|token| token.text.len() + 1)
            .sum::<usize>();
        let mut tokens = String::with_capacity(len - 1);
        for token in segment.tokens {
            if !tokens.is_empty() {
                tokens.push(' ');
            }
            tokens.push_str(&token.text);
        }
        Self {
            sequence: event.sequence,
            occurred_at: event.occurred_at,
            weight: event.weight,
            ordinal: segment.ordinal,
            start: segment.start,
            end: segment.end,
            tokens,
        }
    }
}

enum SqlitePage {
    Prepared(Vec<SqliteSegment>),
    Events(Vec<ObservationEvent>),
}

const SEGMENTS_PER_INSERT: usize = 16;

async fn insert_sqlite(
    tx: &mut sqlx::SqliteConnection<'_>,
    interaction: &str,
    principal: &str,
    root: &str,
    page: SqlitePage,
) -> anyhow::Result<()> {
    let events = match page {
        SqlitePage::Prepared(rows) => {
            return write_segments(tx, interaction, principal, root, &rows).await;
        }
        SqlitePage::Events(events) => events,
    };
    // 活动页、超预算重建和过期快照按小批写出，避免整轮的分词结果同时驻留。
    let mut rows = Vec::with_capacity(SEGMENTS_PER_INSERT);
    for event in index_texts(events) {
        let tokens = tokenize(&event.text);
        for segment in segments(&tokens) {
            rows.push(SqliteSegment::new(&event, &segment));
            if rows.len() == SEGMENTS_PER_INSERT {
                write_segments(tx, interaction, principal, root, &rows).await?;
                rows.clear();
            }
        }
    }
    write_segments(tx, interaction, principal, root, &rows).await
}

async fn write_segments(
    tx: &mut sqlx::SqliteConnection<'_>,
    interaction: &str,
    principal: &str,
    root: &str,
    segments: &[SqliteSegment],
) -> anyhow::Result<()> {
    // 每批至多 144 个元数据参数，FTS 文本至多 16 × 256 × (64 + 1) 字节。
    for batch in segments.chunks(SEGMENTS_PER_INSERT) {
        let mut insert = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "INSERT INTO history_search_segments (interaction_id,principal,root_id,event_sequence,segment_ordinal,role_weight,occurred_at,byte_start,byte_end) ",
        );
        insert.push_values(batch, |mut row, segment| {
            row.push_bind(interaction)
                .push_bind(principal)
                .push_bind(root)
                .push_bind(segment.sequence)
                .push_bind(segment.ordinal)
                .push_bind(segment.weight)
                .push_bind(segment.occurred_at)
                .push_bind(segment.start)
                .push_bind(segment.end);
        });
        // SQLite 不保证 RETURNING 的顺序，不能按返回顺序或连续 rowid 推断词元所属段。
        insert.push(" RETURNING event_sequence,segment_ordinal,id");
        let mut ids = insert
            .build_query_as::<(i64, i64, i64)>()
            .fetch_all(&mut *tx)
            .await?;
        ids.sort_unstable();
        anyhow::ensure!(
            ids.iter()
                .map(|&(sequence, ordinal, _)| (sequence, ordinal))
                .eq(batch.iter().map(|s| (s.sequence, s.ordinal))),
            "history search segment ordinals do not match"
        );
        let mut fts = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "INSERT INTO history_search_segments_fts (rowid,tokens) ",
        );
        fts.push_values(batch.iter().zip(ids), |mut row, (segment, (_, _, id))| {
            row.push_bind(id).push_bind(&segment.tokens);
        });
        fts.build().execute(&mut *tx).await?;
    }
    Ok(())
}

fn is_terminal_status(status: &str) -> bool {
    status != "running" && status != "waiting_client"
}

fn needs_rebuild(
    terminal: bool,
    indexed_terminal: bool,
    last: i64,
    last_event_sequence: i64,
    latest: i64,
) -> bool {
    (last > last_event_sequence && latest <= last_event_sequence)
        || (terminal && (!indexed_terminal || latest > last || last_event_sequence > last))
}

#[derive(PartialEq)]
enum IndexWork {
    Current,
    Remove,
    Write {
        principal: String,
        root: String,
        last_event_sequence: i64,
        latest: i64,
        terminal: bool,
        after: i64,
        rebuild: bool,
    },
}

fn index_work(
    principal: String,
    root: String,
    status: &str,
    last_event_sequence: i64,
    last: i64,
    indexed_terminal: bool,
    latest: i64,
) -> IndexWork {
    let terminal = is_terminal_status(status);
    let rebuild = needs_rebuild(
        terminal,
        indexed_terminal,
        last,
        last_event_sequence,
        latest,
    );
    if terminal && !rebuild {
        return IndexWork::Current;
    }
    IndexWork::Write {
        principal,
        root,
        last_event_sequence,
        latest,
        terminal,
        after: if rebuild { 0 } else { last },
        rebuild,
    }
}

// 预检和 BEGIN IMMEDIATE 后的复核使用同一份查询。主体、事件水位和游标均未变化才能复用预处理结果。
// SQLite 写租约已经串行化写入，缺少进度行时可在提交段的同时首次登记进度。
async fn sqlite_work(
    conn: &mut sqlx::SqliteConnection<'_>,
    interaction: &str,
) -> anyhow::Result<IndexWork> {
    // SQLite 3.54 对直接绑定的等值条件会随参数重新编译整条资格查询。只在主键处
    // 绑定一次，显式指定参数的文本类型，子查询沿用该行的 id；不要转换索引列。
    static SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        format!(
            "SELECT i.principal,i.root_id,i.status,i.last_event_sequence,({}), \
                    p.last_event_sequence,p.indexed_terminal, \
                    COALESCE((SELECT MAX(sequence) FROM observation_events WHERE interaction_id=i.id),0), \
                    CASE WHEN p.interaction_id IS NULL THEN EXISTS(SELECT 1 FROM history_search_segments s WHERE s.interaction_id=i.id) ELSE 0 END \
             FROM interaction_observations i \
             LEFT JOIN history_search_progress p ON p.interaction_id=i.id WHERE i.id=CAST($1 AS TEXT)",
            eligible("i")
        )
    });
    type Row = (
        String,
        String,
        String,
        i64,
        bool,
        Option<i64>,
        Option<bool>,
        i64,
        bool,
    );
    let row: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(SQL.as_str()))
        .bind(interaction)
        .fetch_optional(conn)
        .await?;
    let Some((principal, root, status, end, member, last, indexed, latest, orphan_segments)) = row
    else {
        return Ok(IndexWork::Current);
    };
    if !member {
        return Ok(if last.is_some() || orphan_segments {
            IndexWork::Remove
        } else {
            IndexWork::Current
        });
    }
    Ok(index_work(
        principal,
        root,
        &status,
        end,
        last.unwrap_or(0),
        indexed.unwrap_or(false),
        latest,
    ))
}

// 返回值表示本批之后是否还需再调用一次。进度统一记录 Interaction 的末事件序号，
// 避免状态重算写入的无事件序号让对账永不收敛。
async fn index_sqlite_in_tx(
    tx: &mut sqlx::SqliteConnection<'_>,
    interaction: &str,
    prepared: Option<(IndexWork, SqlitePage)>,
) -> anyhow::Result<bool> {
    let work = sqlite_work(tx, interaction).await?;
    let prepared = prepared.filter(|(snapshot, _)| snapshot == &work);
    let IndexWork::Write {
        principal,
        root,
        last_event_sequence,
        latest,
        terminal,
        after,
        rebuild,
    } = work
    else {
        if matches!(work, IndexWork::Remove) {
            sqlx::query("DELETE FROM history_search_segments WHERE interaction_id=$1")
                .bind(interaction)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM history_search_progress WHERE interaction_id=$1")
                .bind(interaction)
                .execute(&mut *tx)
                .await?;
        }
        return Ok(false);
    };
    if rebuild {
        sqlx::query("DELETE FROM history_search_segments WHERE interaction_id=$1")
            .bind(interaction)
            .execute(&mut *tx)
            .await?;
    }
    let (rows, through, more) = if let Some((_, rows)) = prepared {
        // 只预处理终态全量重建；活动页、读写间状态变化均走事务内路径。
        (rows, last_event_sequence.max(latest), false)
    } else {
        let limit = if rebuild { i64::MAX } else { EVENT_BATCH };
        let events = index_events_sqlite(&mut *tx, interaction, after, limit).await?;
        let more = !rebuild && events.len() as i64 == EVENT_BATCH;
        let last = events.last().map_or(after, |event| event.sequence);
        let through = if more {
            last
        } else {
            last_event_sequence.max(last)
        };
        (SqlitePage::Events(events), through, more)
    };
    insert_sqlite(&mut *tx, interaction, &principal, &root, rows).await?;
    sqlx::query("INSERT INTO history_search_progress (interaction_id,last_event_sequence,indexed_terminal) VALUES ($1,$2,$3) ON CONFLICT (interaction_id) DO UPDATE SET last_event_sequence=excluded.last_event_sequence,indexed_terminal=excluded.indexed_terminal")
        .bind(interaction)
        .bind(through)
        .bind(terminal)
        .execute(&mut *tx)
        .await?;
    Ok(more)
}

/// 预检后在写事务内复核并推进一次索引。返回是否仍需分页；失败时段和进度一起回滚。
pub async fn index_sqlite(pool: &SqlitePool, interaction: &str) -> anyhow::Result<bool> {
    let mut reader = pool.acquire().await?;
    if matches!(
        sqlite_work(&mut reader, interaction).await?,
        IndexWork::Current
    ) {
        return Ok(false);
    }
    drop(reader);
    let mut tx = pool.begin_write().await?;
    let more = index_sqlite_in_tx(&mut tx, interaction, None).await?;
    tx.commit().await?;
    Ok(more)
}

// 按原文体积限制跨 Interaction 的暂存，单个超大 Interaction 仍须独立原子重建。
const PREPARE_BYTES: usize = 256 * 1024;
const OFFLOAD_BYTES: usize = 16 * 1024;

struct Rebuild {
    work: IndexWork,
    texts: Vec<IndexText>,
    bytes: usize,
}

// 即便文本为空，回填也会持有 ordinal/ID、批量加载的 ID 和正文引用。
const REFERENCE_BYTES: usize = size_of::<(i64, i64)>() + size_of::<i64>() + size_of::<usize>();
#[derive(sqlx::FromRow)]
struct IndexSize {
    sequence: i64,
    attrs: Option<Vec<u8>>,
    envelope: Option<Vec<u8>>,
    bodies: i64,
}

// 同一快照内先读候选事件的定长编码尾部和正文长度。不可用压缩后体积估算，
// 也不能解码无关的工具结果；最终分词输入还要按格式化后的原文重新核算。
async fn prepare_sqlite(
    conn: &mut sqlx::SqliteConnection<'_>,
    work: &[(String, IndexWork)],
) -> anyhow::Result<HashMap<String, Vec<ObservationEvent>>> {
    let mut groups = HashMap::<&str, Vec<i64>>::new();
    let mut events = HashMap::with_capacity(work.len());
    let mut remaining = PREPARE_BYTES;
    let mut rows_left = EVENT_BATCH;
    for (id, candidate) in work {
        let IndexWork::Write {
            terminal: true,
            principal,
            ..
        } = candidate
        else {
            continue;
        };
        if remaining == 0 || rows_left == 0 {
            break;
        }
        let rows: Vec<IndexSize> = sqlx::query_as(concat!(
            "SELECT e.sequence,substr(e.attrs,-$3) AS attrs,substr(e.envelope,-$3) AS envelope,",
            "CAST(COALESCE((SELECT SUM(c.raw_len+$4) ",
            "FROM observation_event_contents r JOIN contents c ON c.id=r.content_id ",
            "WHERE r.sequence=e.sequence),0) AS BIGINT) AS bodies FROM observation_events e ",
            "WHERE e.interaction_id=$1 AND e.kind IN ('user_input_recorded',",
            "'client_visible_content','client_tool_handoff','platform_tool_started') ",
            "ORDER BY e.sequence LIMIT $2"
        ))
        .bind(id)
        .bind(rows_left + 1)
        .bind(crate::storage_codec::TRAILER_BYTES as i32)
        .bind(REFERENCE_BYTES as i64)
        .fetch_all(&mut *conn)
        .await?;
        if rows.len() as i64 > rows_left {
            continue;
        }
        let mut bytes = rows.len() * size_of::<ObservationEvent>();
        for row in &rows {
            bytes = bytes.saturating_add(usize::try_from(row.bodies)?);
            for trailer in [row.attrs.as_ref(), row.envelope.as_ref()]
                .into_iter()
                .flatten()
            {
                bytes = bytes.saturating_add(crate::storage_codec::decoded_size_hint(trailer)?);
            }
        }
        if bytes <= remaining {
            remaining -= bytes;
            rows_left -= rows.len() as i64;
            if rows.is_empty() {
                events.insert(id.clone(), Vec::new());
            } else {
                groups
                    .entry(principal)
                    .or_default()
                    .extend(rows.into_iter().map(|row| row.sequence));
            }
        }
    }
    for (principal, sequences) in groups {
        events.extend(terminal_events_sqlite(conn, principal, &sequences).await?);
    }
    Ok(events)
}

impl Rebuild {
    fn within_budget(
        work: IndexWork,
        events: Vec<ObservationEvent>,
        budget: &mut usize,
    ) -> Option<Self> {
        let mut texts = Vec::new();
        let mut bytes = 0;
        for event in index_texts(events) {
            bytes += event.text.len() + size_of::<IndexText>();
            if bytes > *budget {
                // 不再为本批后续 Interaction 预读正文，超大项留给事务内流式路径。
                *budget = 0;
                return None;
            }
            texts.push(event);
        }
        *budget -= bytes;
        Some(Self { work, texts, bytes })
    }

    async fn prepare<S: Send + 'static>(
        self,
        make: fn(&IndexText, &Segment<'_>) -> S,
    ) -> anyhow::Result<(IndexWork, Vec<S>)> {
        let offload = self.bytes >= OFFLOAD_BYTES;
        let encode = move || {
            let mut rows = Vec::new();
            for event in self.texts {
                let tokens = tokenize(&event.text);
                rows.extend(
                    segments(&tokens)
                        .iter()
                        .map(|segment| make(&event, segment)),
                );
            }
            (self.work, rows)
        };
        if offload {
            let submitted = std::time::Instant::now();
            Ok(tokio::task::spawn_blocking(move || {
                stravia_db::pool::INDEX_QUEUE.record_since(submitted);
                encode()
            })
            .await?)
        } else {
            Ok(encode())
        }
    }
}

/// 批量在单次 SQLite 写事务内维护多个 Interaction 的历史检索索引；
/// 事务外先通过只读查询跳过已终结且无待索引变化的 Interaction，避免无谓的写锁与 fsync。
/// 返回仍需继续分页的 Interaction ID 列表。空批次不占连接；失败时整批回滚。
pub async fn index_sqlite_batch(
    pool: &SqlitePool,
    interactions: &[String],
) -> anyhow::Result<Vec<String>> {
    if interactions.is_empty() {
        return Ok(Vec::new());
    }
    let mut reader = pool.begin().await?;
    let mut prechecked = Vec::with_capacity(interactions.len());
    let mut seen = HashSet::with_capacity(interactions.len());
    for interaction in interactions {
        if !seen.insert(interaction) {
            continue;
        }
        let work = sqlite_work(&mut reader, interaction).await?;
        if !matches!(work, IndexWork::Current) {
            prechecked.push((interaction.clone(), work));
        }
    }
    let mut pages = prepare_sqlite(&mut reader, &prechecked).await?;
    // 事件、主体及进度来自同一读快照。先归还连接，分词不占连接或 SQLite 写租约。
    reader.commit().await?;
    if prechecked.is_empty() {
        return Ok(Vec::new());
    }
    let mut budget = PREPARE_BYTES;
    let dirty = prechecked.into_iter().map(|(id, work)| {
        let rebuild = pages
            .remove(&id)
            .and_then(|events| Rebuild::within_budget(work, events, &mut budget));
        (id, rebuild)
    });
    let prepared: Vec<_> = stream::iter(dirty)
        .map(|(id, rebuild)| async move {
            let rows = match rebuild {
                Some(rebuild) => {
                    let (work, rows) = rebuild.prepare(SqliteSegment::new).await?;
                    Some((work, SqlitePage::Prepared(rows)))
                }
                None => None,
            };
            Ok::<_, anyhow::Error>((id, rows))
        })
        .buffered(4)
        .try_collect()
        .await?;
    let mut tx = pool.begin_write().await?;
    let mut more = Vec::new();
    for (interaction, rows) in prepared {
        if index_sqlite_in_tx(&mut tx, &interaction, rows).await? {
            more.push(interaction);
        }
    }
    tx.commit().await?;
    Ok(more)
}

/// 使用 PG18 事务水位消费同一交互；按项目授权的检索仍由 search_store 负责。
pub async fn index_postgres(pool: &PgPool, interaction: &str) -> anyhow::Result<bool> {
    index_postgres_on(pool, interaction, None).await
}

pub(crate) async fn index_postgres_on(
    pool: &PgPool,
    interaction: &str,
    partition: Option<chrono::NaiveDate>,
) -> anyhow::Result<bool> {
    use crate::interaction_observation::{eligible_on, partition};
    use crate::pg18::history_search::{BATCH, InteractionKey, PgTsvectorSearchBackend};
    let mut tx = pool.begin().await?;
    sqlx::query(crate::pg18::CUSTOM_PLAN)
        .execute(&mut *tx)
        .await?;
    // 命中但不符合检索条件也有可信的分区日，不应当作提示失效重扫全历史。
    let mut key: Option<(chrono::NaiveDate, String, bool)> = None;
    for hint in partition::candidates(interaction) {
        // 分日对账传递的是确定的日期，不得回退到其他分区的同名交互。
        let hint = partition.or(hint);
        let sql = format!(
            "SELECT i.partition_day,i.principal,({}) FROM interaction_observations i WHERE i.id=$1 AND ($2::date IS NULL OR i.partition_day=$2)",
            eligible_on(
                "i",
                if hint.is_some() {
                    "$2"
                } else {
                    "i.partition_day"
                }
            )
        );
        key = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(interaction)
            .bind(hint)
            .fetch_optional(&mut *tx)
            .await?;
        if key.is_some() || partition.is_some() {
            break;
        }
    }
    let Some((day, principal, true)) = key else {
        // 只有未指定日期且回退后仍找不到交互时，才在所有日期清理孤立的索引。
        let day = key.map(|(day, _, _)| day).or(partition);
        for sql in [
            "DELETE FROM history_search_segments WHERE interaction_id=$1 AND ($2::date IS NULL OR partition_day=$2)",
            "DELETE FROM history_search_interactions WHERE interaction_id=$1 AND ($2::date IS NULL OR partition_day=$2)",
        ] {
            sqlx::query(sql)
                .bind(interaction)
                .bind(day)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        if let Some(day) = day {
            partition::remember(interaction, day);
        }
        return Ok(false);
    };
    tx.commit().await?;
    partition::remember(interaction, day);
    let n = PgTsvectorSearchBackend::consume(
        pool,
        InteractionKey {
            principal: &principal,
            day,
            interaction_id: interaction,
        },
    )
    .await?;
    if n >= BATCH {
        return Ok(true);
    }
    // 短页甚至空页也可能被全库 xmin 挡住，终态之后未必再有通知。
    let behind = crate::interaction_observation::search_index_task::pg_behind("$1");
    let mut tx = pool.begin().await?;
    sqlx::query(crate::pg18::CUSTOM_PLAN)
        .execute(&mut *tx)
        .await?;
    let sql = format!("SELECT EXISTS(SELECT FROM interaction_observations i
        LEFT JOIN history_search_interactions p ON (p.partition_day,p.interaction_id)=(i.partition_day,i.id)
        WHERE i.partition_day=$1 AND i.id=$2 AND ({behind}))");
    let pending = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(day)
        .bind(interaction)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(pending)
}

pub(crate) async fn index_postgres_batch_on(
    pool: &PgPool,
    interactions: &[String],
    partition: Option<chrono::NaiveDate>,
) -> anyhow::Result<Vec<String>> {
    let mut remaining = Vec::new();
    let mut seen = HashSet::new();
    for id in interactions {
        if seen.insert(id) && index_postgres_on(pool, id, partition).await? {
            remaining.push(id.clone());
        }
    }
    Ok(remaining)
}
#[cfg(test)]
pub(crate) mod tests {
    use super::{IndexWork, PREPARE_BYTES, PgPool, Rebuild, index_postgres_batch_on, segments};
    use crate::interaction_observation::ObservationEvent;
    use crate::pg18::history_search::BATCH;

    async fn index_postgres_batch(pool: &PgPool, ids: &[String]) -> anyhow::Result<Vec<String>> {
        index_postgres_batch_on(pool, ids, None).await
    }

    // 隔离库仍共享集群 xmin。用夹具提交后的独立事务标记同时覆盖事件和终态行，
    // 只等待索引的可见性前提，不重试索引，也不串行化后续并发调用。
    pub(crate) async fn wait_for_index_fixture(pool: &PgPool) -> anyhow::Result<()> {
        let xid: String = sqlx::query_scalar("SELECT pg_current_xact_id()::text")
            .fetch_one(pool)
            .await?;
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while !sqlx::query_scalar::<_, bool>(
                "SELECT pg_snapshot_xmin(pg_current_snapshot()) > $1::text::xid8",
            )
            .bind(&xid)
            .fetch_one(pool)
            .await?
            {
                tokio::task::yield_now().await;
            }
            Ok::<_, sqlx::Error>(())
        })
        .await??;
        Ok(())
    }

    #[test]
    fn segments_overlap_and_preserve_source_ranges() {
        let text = (0..500)
            .map(|n| format!("word{n}"))
            .collect::<Vec<_>>()
            .join(" ");
        let tokens = super::tokenize(&text);
        let segments = segments(&tokens);
        assert_eq!(
            segments.iter().map(|s| s.tokens.len()).collect::<Vec<_>>(),
            [256, 256, 18]
        );
        assert_eq!(&segments[0].tokens[241..], &segments[1].tokens[..15]);
        assert_eq!(&segments[1].tokens[241..], &segments[2].tokens[..15]);
        for segment in &segments {
            let excerpt = &text[segment.start as usize..segment.end as usize];
            assert_eq!(super::tokenize(excerpt).len(), segment.tokens.len());
        }
    }

    #[test]
    fn rebuild_within_budget_zeros_budget_on_oversized_unit() {
        let work = IndexWork::Write {
            principal: "owner".into(),
            root: "r".into(),
            last_event_sequence: 1,
            latest: 1,
            terminal: true,
            after: 0,
            rebuild: true,
        };
        let oversized = vec![ObservationEvent {
            sequence: 1,
            occurred_at: 1,
            interaction_id: Some("huge".into()),
            run_id: None,
            rejection_id: None,
            kind: "user_input_recorded".into(),
            payload: serde_json::json!({ "text": "x".repeat(PREPARE_BYTES + 1) }),
        }];
        let mut budget = PREPARE_BYTES;
        assert!(Rebuild::within_budget(work, oversized, &mut budget).is_none());
        assert_eq!(budget, 0);
    }

    pub(crate) async fn seed_pg_interaction(
        pool: &PgPool,
        id: &str,
        run: &str,
        status: &str,
        last: i64,
    ) -> anyhow::Result<()> {
        sqlx::query("WITH seeded AS (
            INSERT INTO interaction_observations(partition_day,id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at,last_event_sequence)
            VALUES (DATE '1970-01-01',$1,'owner',$1,$2,'route',$3,to_timestamp(0),to_timestamp(0),$4)
            RETURNING partition_day,id,root_run_id,status,started_at,last_active_at)
            INSERT INTO inference_run_observations(partition_day,id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at,client_output_committed)
            SELECT partition_day,root_run_id,id,'responses','route',status,false,started_at,last_active_at,status='completed' FROM seeded")
            .bind(id).bind(run).bind(status).bind(last).execute(pool).await?;
        Ok(())
    }

    pub(crate) async fn insert_pg_user_event(
        pool: &sqlx::PgPool,
        interaction: &str,
        sequence: i64,
        text: &str,
    ) -> anyhow::Result<()> {
        let mut tx = pool.begin().await?;
        let mut content = [crate::interaction_observation::content_refs::text_content(
            text,
        )];
        let ids = crate::interaction_observation::content_refs::intern_postgres(
            &mut tx,
            "owner",
            &mut content,
        )
        .await?;
        sqlx::query(
            "INSERT INTO observation_events(partition_day,sequence,occurred_at,interaction_id,kind,content_ids)
             OVERRIDING SYSTEM VALUE VALUES (DATE '1970-01-01',$1,to_timestamp($1::bigint/1000.0),$2,'user_input_recorded',$3)",
        )
        .bind(sequence)
        .bind(interaction)
        .bind(ids)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires STRAVIA_TEST_POSTGRES_URL pointing to an isolated test database"]
    async fn postgres_batch_keeps_segments_and_progress_atomic_and_cleans_orphans()
    -> anyhow::Result<()> {
        let url = std::env::var("STRAVIA_TEST_POSTGRES_URL")
            .expect("set STRAVIA_TEST_POSTGRES_URL to an isolated PostgreSQL test database");
        let (isolated, pool) = crate::test_db::pg18_fixture(&url, 0, 4).await?;
        let pool = &pool;
        seed_pg_interaction(pool, "a", "run-a", "completed", 1).await?;
        seed_pg_interaction(pool, "b", "run-b", "completed", 2).await?;
        insert_pg_user_event(pool, "a", 1, "alpha").await?;
        insert_pg_user_event(pool, "b", 2, "bravo").await?;
        wait_for_index_fixture(pool).await?;

        // 乱序与重复 ID 去重并在单事务内原子提交。
        let batch = vec![
            String::from("b"),
            String::from("missing"),
            String::from("a"),
            String::from("b"),
        ];
        assert!(index_postgres_batch(pool, &batch).await?.is_empty());
        let counts: (i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM history_search_segments),(SELECT COUNT(*) FROM history_search_interactions WHERE indexed_terminal=TRUE)",
        )
        .fetch_one(pool)
        .await?;
        assert_eq!(counts, (2, 2));
        let hit: String = sqlx::query_scalar(
            "SELECT interaction_id FROM history_search_segments WHERE tokens @@ to_tsquery('simple','bravo')",
        )
        .fetch_one(pool)
        .await?;
        assert_eq!(hit, "b");

        // 进度更新失败时同批段写入一起回滚。
        insert_pg_user_event(pool, "a", 3, "delta").await?;
        sqlx::raw_sql(
            "UPDATE interaction_observations SET last_event_sequence=3 WHERE id='a'; \
             CREATE FUNCTION fail_pg_progress() RETURNS trigger AS $$ BEGIN RAISE EXCEPTION 'progress blocked'; END; $$ LANGUAGE plpgsql; \
             CREATE TRIGGER fail_pg_progress_trg BEFORE UPDATE ON history_search_interactions FOR EACH ROW EXECUTE FUNCTION fail_pg_progress();",
        )
        .execute(pool)
        .await?;
        wait_for_index_fixture(pool).await?;
        let error = index_postgres_batch(pool, &batch).await.unwrap_err();
        assert!(error.to_string().contains("progress blocked"));
        let seg_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM history_search_segments")
            .fetch_one(pool)
            .await?;
        assert_eq!(seg_count, 2);

        sqlx::raw_sql(
            "DROP TRIGGER fail_pg_progress_trg ON history_search_interactions; \
             DROP FUNCTION fail_pg_progress();",
        )
        .execute(pool)
        .await?;
        assert!(index_postgres_batch(pool, &batch).await?.is_empty());
        let seg_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM history_search_segments")
            .fetch_one(pool)
            .await?;
        assert_eq!(seg_count, 3);

        // 进度行缺失且失去资格时，仍应清理残留段。
        sqlx::raw_sql(
            "DELETE FROM history_search_interactions WHERE interaction_id='a'; \
             UPDATE interaction_observations SET principal='anonymous' WHERE id='a';",
        )
        .execute(pool)
        .await?;
        assert!(index_postgres_batch(pool, &batch).await?.is_empty());
        let rem: (i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM history_search_segments WHERE interaction_id='a'),(SELECT COUNT(*) FROM history_search_interactions WHERE interaction_id='a')",
        )
        .fetch_one(pool)
        .await?;
        assert_eq!(rem, (0, 0));

        pool.close().await;
        isolated.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires STRAVIA_TEST_POSTGRES_URL pointing to an isolated test database"]
    async fn postgres_batch_handles_oversized_active_and_concurrent_instances() -> anyhow::Result<()>
    {
        let url = std::env::var("STRAVIA_TEST_POSTGRES_URL")
            .expect("set STRAVIA_TEST_POSTGRES_URL to an isolated PostgreSQL test database");
        let (isolated, pool) = crate::test_db::pg18_fixture(&url, 0, 4).await?;
        let pool = &pool;
        let last = BATCH as i64 + 3;
        seed_pg_interaction(pool, "small", "run-small", "completed", 1).await?;
        seed_pg_interaction(pool, "huge", "run-huge", "completed", 2).await?;
        seed_pg_interaction(pool, "active", "run-active", "running", last).await?;
        insert_pg_user_event(pool, "small", 1, "smalltoken").await?;
        insert_pg_user_event(
            pool,
            "huge",
            2,
            &format!("{}charlie", "alpha ".repeat(45000)),
        )
        .await?;
        for seq in 3..=last {
            insert_pg_user_event(pool, "active", seq, "streamword").await?;
        }

        let batch = vec![
            String::from("small"),
            String::from("huge"),
            String::from("active"),
        ];
        // 首轮完成 small + huge 以及 active 首页 BATCH 条，返回 active 续页。
        wait_for_index_fixture(pool).await?;
        let more = index_postgres_batch(pool, &batch).await?;
        assert_eq!(more, vec![String::from("active")]);
        let hit: (String, i64) = sqlx::query_as(
            "SELECT interaction_id, byte_end FROM history_search_segments WHERE tokens @@ to_tsquery('simple','charlie')",
        )
        .fetch_one(pool)
        .await?;
        assert_eq!(hit, (String::from("huge"), 270007));

        // 续页消化剩余 1 条。
        assert!(index_postgres_batch(pool, &more).await?.is_empty());
        let active_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM history_search_segments WHERE interaction_id='active'",
        )
        .fetch_one(pool)
        .await?;
        assert_eq!(active_count, BATCH as i64 + 1);

        // 两个小交互都有新内容，反序并发提交仍只能各推进一次水位。
        insert_pg_user_event(pool, "small", last + 1, "newsmall").await?;
        seed_pg_interaction(pool, "peer", "run-peer", "completed", last + 2).await?;
        sqlx::query("UPDATE interaction_observations SET last_event_sequence=$1 WHERE id='small'")
            .bind(last + 1)
            .execute(pool)
            .await?;
        insert_pg_user_event(pool, "peer", last + 2, "newpeer").await?;
        let forward = vec![String::from("small"), String::from("peer")];
        let reverse = vec![String::from("peer"), String::from("small")];
        wait_for_index_fixture(pool).await?;
        let (left, right) = tokio::join!(
            index_postgres_batch(pool, &forward),
            index_postgres_batch(pool, &reverse)
        );
        assert!(left?.is_empty());
        assert!(right?.is_empty());
        let terminal_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM history_search_interactions WHERE (interaction_id,last_event_sequence) \
             IN (('small',$1),('peer',$2)) AND indexed_terminal=TRUE",
        ).bind(last+1).bind(last+2)
        .fetch_one(pool)
        .await?;
        assert_eq!(terminal_count, 2);
        let indexed: Vec<i64> = sqlx::query_scalar(
            "SELECT event_sequence FROM history_search_segments WHERE event_sequence>$1 ORDER BY event_sequence",
        ).bind(last).fetch_all(pool).await?;
        assert_eq!(indexed, [last + 1, last + 2]);

        // 极易压缩的工具参数物理体积很小，仍须走超大交互路径，正文不能丢失。
        let attrs = crate::storage_codec::encode(std::borrow::Cow::Owned(serde_json::to_vec(
            &serde_json::json!({"name":"bigtool", "input":"word ".repeat(PREPARE_BYTES / 4)}),
        )?))?;
        assert!(attrs.len() < PREPARE_BYTES);
        sqlx::query(
            "INSERT INTO observation_events(partition_day,sequence,occurred_at,interaction_id,kind,attrs) \
             OVERRIDING SYSTEM VALUE VALUES (DATE '1970-01-01',$2,to_timestamp($2::bigint/1000.0),'peer','platform_tool_started',$1)",
        )
        .bind(attrs).bind(last+3)
        .execute(pool)
        .await?;
        sqlx::query("UPDATE interaction_observations SET last_event_sequence=$1 WHERE id='peer'")
            .bind(last + 3)
            .execute(pool)
            .await?;
        wait_for_index_fixture(pool).await?;
        assert!(index_postgres_batch(pool, &forward).await?.is_empty());
        let hits: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM history_search_segments WHERE event_sequence=$1 AND tokens @@ to_tsquery('simple','bigtool')")
            .bind(last+3).fetch_one(pool).await?;
        assert_eq!(hits, 1);

        pool.close().await;
        isolated.cleanup().await?;
        Ok(())
    }
}
