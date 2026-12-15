//! 按 Interaction 在事务内维护历史检索索引。
//!
//! 索引只存规范化词元；进度与段一起提交，正文回填或写入失败时保留原索引。

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use futures::{StreamExt, TryStreamExt, stream};
use sqlx::{PgPool, SqlitePool};

use super::{
    render::indexable_event_text,
    search_text::{Token, tokenize},
};
use crate::interaction_observation::{
    ObservationEvent, eligible, index_events_postgres, index_events_sqlite,
    terminal_events_postgres, terminal_events_sqlite,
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

struct PostgresSegment {
    sequence: i64,
    occurred_at: i64,
    weight: i32,
    ordinal: i64,
    start: i64,
    end: i64,
    tokens: String,
}

impl PostgresSegment {
    fn new(event: &IndexText, segment: &Segment<'_>) -> Self {
        // 词元只含字母与数字；显式位置保留短语相邻关系，不依赖 PostgreSQL 文本检索配置。
        let cap = segment
            .tokens
            .iter()
            .map(|token| token.text.len() + 7)
            .sum();
        let mut tokens = String::with_capacity(cap);
        for (position, token) in segment.tokens.iter().enumerate() {
            if position != 0 {
                tokens.push(' ');
            }
            write!(tokens, "'{}':{}", token.text, position + 1)
                .expect("writing to a String cannot fail");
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

enum PostgresPage {
    Prepared(Vec<PostgresSegment>),
    Events(Vec<ObservationEvent>),
}

// 每批 128 段以固定 10 个数组参数 UNNEST 写入，复用单条 prepared statement 并限制单次包体与内存占用。
const PG_SEGMENTS_PER_INSERT: usize = 128;

async fn write_postgres_segments(
    tx: &mut sqlx::PgConnection<'_>,
    pages: &[(&str, &str, &str, &[PostgresSegment])],
) -> anyhow::Result<()> {
    let mut remaining: usize = pages.iter().map(|page| page.3.len()).sum();
    if remaining == 0 {
        return Ok(());
    }
    const SQL: &str = "INSERT INTO history_search_segments \
        (interaction_id,principal,root_id,event_sequence,segment_ordinal,role_weight,occurred_at,byte_start,byte_end,tokens) \
        SELECT interaction_id,principal,root_id,event_sequence,segment_ordinal,role_weight,occurred_at,byte_start,byte_end,tokens::tsvector \
        FROM UNNEST($1::text[],$2::text[],$3::text[],$4::bigint[],$5::bigint[],$6::integer[],$7::bigint[],$8::bigint[],$9::bigint[],$10::text[]) \
        AS t(interaction_id,principal,root_id,event_sequence,segment_ordinal,role_weight,occurred_at,byte_start,byte_end,tokens)";
    let cap = remaining.min(PG_SEGMENTS_PER_INSERT);
    let mut interaction_ids = Vec::with_capacity(cap);
    let mut principals = Vec::with_capacity(cap);
    let mut roots = Vec::with_capacity(cap);
    let mut sequences = Vec::with_capacity(cap);
    let mut ordinals = Vec::with_capacity(cap);
    let mut weights = Vec::with_capacity(cap);
    let mut occurred_ats = Vec::with_capacity(cap);
    let mut starts = Vec::with_capacity(cap);
    let mut ends = Vec::with_capacity(cap);
    let mut tokens = Vec::with_capacity(cap);
    for &(interaction, principal, root, segments) in pages {
        for segment in segments {
            interaction_ids.push(interaction);
            principals.push(principal);
            roots.push(root);
            sequences.push(segment.sequence);
            ordinals.push(segment.ordinal);
            weights.push(segment.weight);
            occurred_ats.push(segment.occurred_at);
            starts.push(segment.start);
            ends.push(segment.end);
            tokens.push(segment.tokens.as_str());
            remaining -= 1;
            if remaining != 0 && tokens.len() < cap {
                continue;
            }
            sqlx::query(SQL)
                .bind(&interaction_ids)
                .bind(&principals)
                .bind(&roots)
                .bind(&sequences)
                .bind(&ordinals)
                .bind(&weights)
                .bind(&occurred_ats)
                .bind(&starts)
                .bind(&ends)
                .bind(&tokens)
                .execute(&mut *tx)
                .await?;
            interaction_ids.clear();
            principals.clear();
            roots.clear();
            sequences.clear();
            ordinals.clear();
            weights.clear();
            occurred_ats.clear();
            starts.clear();
            ends.clear();
            tokens.clear();
        }
    }
    Ok(())
}

async fn insert_postgres(
    tx: &mut sqlx::PgConnection<'_>,
    interaction: &str,
    principal: &str,
    root: &str,
    page: PostgresPage,
) -> anyhow::Result<()> {
    let events = match page {
        PostgresPage::Prepared(rows) => {
            return write_postgres_segments(tx, &[(interaction, principal, root, rows.as_slice())])
                .await;
        }
        PostgresPage::Events(events) => events,
    };
    // 活动页、超预算重建和过期快照按小批写出，避免整轮的分词结果同时驻留。
    let mut rows = Vec::with_capacity(PG_SEGMENTS_PER_INSERT);
    for event in index_texts(events) {
        let tokens = tokenize(&event.text);
        for segment in segments(&tokens) {
            rows.push(PostgresSegment::new(&event, &segment));
            if rows.len() == PG_SEGMENTS_PER_INSERT {
                write_postgres_segments(tx, &[(interaction, principal, root, rows.as_slice())])
                    .await?;
                rows.clear();
            }
        }
    }
    write_postgres_segments(tx, &[(interaction, principal, root, rows.as_slice())]).await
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

// 集合式无锁预检与锁后复核共用同一份查询；仅在已持进度行锁后复核才用于决定写入，避免多实例倒退。
async fn postgres_read_work(
    conn: &mut sqlx::PgConnection<'_>,
    interactions: &[&str],
) -> anyhow::Result<Vec<(String, IndexWork)>> {
    if interactions.is_empty() {
        return Ok(Vec::new());
    }
    static SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        format!(
            "SELECT i.id,i.principal,i.root_id,i.status,i.last_event_sequence,({}), \
                    p.last_event_sequence,p.indexed_terminal, \
                    COALESCE((SELECT MAX(e.sequence) FROM observation_events e WHERE e.interaction_id=i.id),0), \
                    CASE WHEN p.interaction_id IS NULL THEN EXISTS(SELECT 1 FROM history_search_segments s WHERE s.interaction_id=i.id) ELSE FALSE END \
             FROM interaction_observations i \
             LEFT JOIN history_search_progress p ON p.interaction_id=i.id \
             WHERE i.id = ANY($1) \
             ORDER BY i.id",
            eligible("i")
        )
    });
    type Row = (
        String,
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
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(SQL.as_str()))
        .bind(interactions)
        .fetch_all(conn)
        .await?;
    Ok(rows
        .into_iter()
        .map(
            |(id, principal, root, status, end, member, last, indexed, latest, orphan_segments)| {
                let work = if !member {
                    if last.is_some() || orphan_segments {
                        IndexWork::Remove
                    } else {
                        IndexWork::Current
                    }
                } else {
                    index_work(
                        principal,
                        root,
                        &status,
                        end,
                        last.unwrap_or(0),
                        indexed.unwrap_or(false),
                        latest,
                    )
                };
                (id, work)
            },
        )
        .collect())
}

// 清理先锁 Interaction，再锁进度。KEY SHARE 不阻塞前台普通 UPDATE；即便要清理
// 的孤儿段没有进度，也必须和同一 Interaction 的重建互斥。PostgreSQL 会先锁住
// ON CONFLICT 的目标行再判断 WHERE；恒假条件只取锁，不创建重复版本。RETURNING
// 因而只给出新建的行，读写快照漂移时可在移交单项重建前撤掉这些临时进度。
async fn lock_postgres_work(
    tx: &mut sqlx::PgConnection<'_>,
    ids: &[&str],
) -> anyhow::Result<(Vec<(String, IndexWork)>, HashSet<String>)> {
    let locked: Vec<String> = sqlx::query_scalar(
        "SELECT i.id FROM interaction_observations i WHERE i.id = ANY($1) ORDER BY i.id FOR KEY SHARE OF i",
    ).bind(ids).fetch_all(&mut *tx).await?;
    if locked.is_empty() {
        return Ok((Vec::new(), HashSet::new()));
    }
    let inserted: Vec<String> = sqlx::query_scalar(
        "INSERT INTO history_search_progress AS p (interaction_id) \
         SELECT id FROM UNNEST($1::text[]) AS id ORDER BY id \
         ON CONFLICT (interaction_id) DO UPDATE SET last_event_sequence = p.last_event_sequence \
         WHERE FALSE RETURNING interaction_id",
    )
    .bind(&locked)
    .fetch_all(&mut *tx)
    .await?;
    let ids: Vec<_> = locked.iter().map(String::as_str).collect();
    let work = postgres_read_work(tx, &ids).await?;
    Ok((work, inserted.into_iter().collect()))
}

async fn postgres_work(
    tx: &mut sqlx::PgConnection<'_>,
    interaction: &str,
) -> anyhow::Result<IndexWork> {
    let (mut work, _) = lock_postgres_work(tx, &[interaction]).await?;
    Ok(work.pop().map_or(IndexWork::Current, |(_, work)| work))
}

// 返回值表示本批之后是否还需再调用一次。进度统一记录 Interaction 的末事件序号，
// 避免状态重算写入的无事件序号让对账永不收敛。
macro_rules! index_in_tx {
    ($name:ident, $conn:ty, $load:ident, $save:literal, $fetch:ident, $encode:path, $row:ty, $insert:ident) => {
        async fn $name(
            tx: &mut $conn,
            interaction: &str,
            prepared: Option<(IndexWork, $row)>,
        ) -> anyhow::Result<bool> {
            let work = $load(tx, interaction).await?;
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
                let events = $fetch(&mut *tx, interaction, after, limit).await?;
                let more = !rebuild && events.len() as i64 == EVENT_BATCH;
                let last = events.last().map_or(after, |event| event.sequence);
                let through = if more {
                    last
                } else {
                    last_event_sequence.max(last)
                };
                ($encode(events), through, more)
            };
            $insert(&mut *tx, interaction, &principal, &root, rows).await?;
            sqlx::query($save)
                .bind(interaction)
                .bind(through)
                .bind(terminal)
                .execute(&mut *tx)
                .await?;
            Ok(more)
        }
    };
}

index_in_tx!(
    index_sqlite_in_tx,
    sqlx::SqliteConnection<'_>,
    sqlite_work,
    "INSERT INTO history_search_progress (interaction_id,last_event_sequence,indexed_terminal) VALUES ($1,$2,$3) ON CONFLICT (interaction_id) DO UPDATE SET last_event_sequence=excluded.last_event_sequence,indexed_terminal=excluded.indexed_terminal",
    index_events_sqlite,
    SqlitePage::Events,
    SqlitePage,
    insert_sqlite
);
index_in_tx!(
    index_postgres_in_tx,
    sqlx::PgConnection<'_>,
    postgres_work,
    "UPDATE history_search_progress SET last_event_sequence=$2,indexed_terminal=$3 WHERE interaction_id=$1",
    index_events_postgres,
    PostgresPage::Events,
    PostgresPage,
    insert_postgres
);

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
macro_rules! prepare_events {
    ($name:ident, $db:ty, $trailer:literal, $envelope:literal, $load:ident) => {
        async fn $name(
            conn: &mut $db,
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
                    "SELECT e.sequence,", $trailer, " AS attrs,", $envelope, " AS envelope,",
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
                    for trailer in [row.attrs.as_ref(), row.envelope.as_ref()].into_iter().flatten() {
                        bytes =
                            bytes.saturating_add(crate::storage_codec::decoded_size_hint(trailer)?);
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
                events.extend($load(conn, principal, &sequences).await?);
            }
            Ok(events)
        }
    };
}
prepare_events!(
    prepare_postgres,
    sqlx::PgConnection<'_>,
    "substr(e.attrs,GREATEST(1,octet_length(e.attrs)-$3+1))",
    "substr(e.envelope,GREATEST(1,octet_length(e.envelope)-$3+1))",
    terminal_events_postgres
);
prepare_events!(
    prepare_sqlite,
    sqlx::SqliteConnection<'_>,
    "substr(e.attrs,-$3)",
    "substr(e.envelope,-$3)",
    terminal_events_sqlite
);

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
            Ok(tokio::task::spawn_blocking(encode).await?)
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

/// 预检并在预算内于事务外准备终态分词向量，再在短写事务内复核并推进一次索引。
/// 返回是否仍需分页；失败时段和进度一起回滚。
pub async fn index_postgres(pool: &PgPool, interaction: &str) -> anyhow::Result<bool> {
    let mut reader = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await?;
    let mut work = postgres_read_work(&mut reader, &[interaction]).await?;
    let mut pages = prepare_postgres(&mut reader, &work).await?;
    reader.commit().await?;
    let Some((_, work)) = work.pop() else {
        return Ok(false);
    };
    if matches!(work, IndexWork::Current) {
        return Ok(false);
    }
    let mut budget = PREPARE_BYTES;
    let rebuild = pages
        .remove(interaction)
        .and_then(|events| Rebuild::within_budget(work, events, &mut budget));
    let prepared = match rebuild {
        Some(rebuild) => {
            let (snapshot, rows) = rebuild.prepare(PostgresSegment::new).await?;
            Some((snapshot, PostgresPage::Prepared(rows)))
        }
        None => None,
    };
    let mut tx = pool.begin_write().await?;
    let more = index_postgres_in_tx(&mut tx, interaction, prepared).await?;
    tx.commit().await?;
    Ok(more)
}

/// 批量维护多个 PostgreSQL Interaction 的历史检索索引：
/// 1. 事务外以只读快照集合式预检并跳过已终结且无变化的项，避免无谓行锁与事务；
/// 2. 预算内的终态重建在事务外并行分词并打包为 tsvector，随后在单次短写事务内按
///    `interaction_observations (ORDER BY id FOR KEY SHARE)` → `history_search_progress (ORDER BY interaction_id FOR UPDATE)`
///    顺序加锁复核并集合式落盘（段与进度同事务原子提交）；
/// 3. 超出预处理预算的大交互、活动态分页或快照漂移项各自走独立短事务流式写入，不让慢项持有同批其它行的锁。
///
/// 返回仍需继续分页的 Interaction ID 列表。空批次不占连接。
pub(crate) async fn index_postgres_batch(
    pool: &PgPool,
    interactions: &[String],
) -> anyhow::Result<Vec<String>> {
    if interactions.is_empty() {
        return Ok(Vec::new());
    }
    let mut unique: Vec<&str> = interactions.iter().map(String::as_str).collect();
    unique.sort_unstable();
    unique.dedup();

    let mut reader = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await?;
    let prechecked = postgres_read_work(&mut reader, &unique).await?;
    let mut pages = prepare_postgres(&mut reader, &prechecked).await?;
    let mut fast_removals = Vec::new();
    let mut to_prepare = Vec::new();
    let mut fallback_ids = Vec::new();
    let mut budget = PREPARE_BYTES;
    for (id, work) in prechecked {
        match work {
            IndexWork::Current => {}
            IndexWork::Remove => fast_removals.push(id),
            IndexWork::Write { terminal: true, .. } => {
                if let Some(events) = pages.remove(&id) {
                    match Rebuild::within_budget(work, events, &mut budget) {
                        Some(rebuild) => to_prepare.push((id, rebuild)),
                        None => fallback_ids.push(id),
                    }
                } else {
                    fallback_ids.push(id);
                }
            }
            IndexWork::Write {
                terminal: false, ..
            } => fallback_ids.push(id),
        }
    }
    // 事件、主体及进度来自同一只读快照。先归还连接，分词不占连接或行锁。
    reader.commit().await?;

    if fast_removals.is_empty() && to_prepare.is_empty() && fallback_ids.is_empty() {
        return Ok(Vec::new());
    }

    let prepared: HashMap<String, (IndexWork, Vec<PostgresSegment>)> = stream::iter(to_prepare)
        .map(|(id, rebuild)| async move {
            Ok::<_, anyhow::Error>((id, rebuild.prepare(PostgresSegment::new).await?))
        })
        .buffered(4)
        .try_collect()
        .await?;

    if !fast_removals.is_empty() || !prepared.is_empty() {
        let mut fast_ids: Vec<&str> = Vec::with_capacity(fast_removals.len() + prepared.len());
        fast_ids.extend(fast_removals.iter().map(String::as_str));
        fast_ids.extend(prepared.keys().map(String::as_str));

        let mut tx = pool.begin_write().await?;
        let (fresh, inserted) = lock_postgres_work(&mut tx, &fast_ids).await?;
        if !fresh.is_empty() {
            let mut delete_seg_ids: Vec<String> = Vec::new();
            let mut delete_prog_ids: Vec<String> = Vec::new();
            let mut progress_ids: Vec<String> = Vec::new();
            let mut progress_seqs: Vec<i64> = Vec::new();
            let mut progress_terminals: Vec<bool> = Vec::new();
            let mut write_entries: Vec<(String, String, String)> = Vec::new();

            for (id, work) in fresh {
                match work {
                    IndexWork::Current => {}
                    IndexWork::Remove => {
                        delete_prog_ids.push(id.clone());
                        delete_seg_ids.push(id);
                    }
                    ref write_work @ IndexWork::Write {
                        ref principal,
                        ref root,
                        last_event_sequence,
                        latest,
                        terminal,
                        rebuild,
                        ..
                    } => {
                        let matches_prepared = prepared
                            .get(&id)
                            .is_some_and(|(snapshot, _)| snapshot == write_work);
                        if matches_prepared {
                            if rebuild {
                                delete_seg_ids.push(id.clone());
                            }
                            progress_ids.push(id.clone());
                            progress_seqs.push(last_event_sequence.max(latest));
                            progress_terminals.push(terminal);
                            write_entries.push((id, principal.clone(), root.clone()));
                        } else {
                            // 读写间状态或资格漂移：交由独立短事务重读，避免写入过期预处理结果。
                            if inserted.contains(&id) {
                                delete_prog_ids.push(id.clone());
                            }
                            fallback_ids.push(id);
                        }
                    }
                }
            }

            if !delete_seg_ids.is_empty() {
                sqlx::query("DELETE FROM history_search_segments WHERE interaction_id = ANY($1)")
                    .bind(&delete_seg_ids)
                    .execute(&mut *tx)
                    .await?;
            }
            if !delete_prog_ids.is_empty() {
                sqlx::query("DELETE FROM history_search_progress WHERE interaction_id = ANY($1)")
                    .bind(&delete_prog_ids)
                    .execute(&mut *tx)
                    .await?;
            }
            if !write_entries.is_empty() {
                let pages: Vec<_> = write_entries
                    .iter()
                    .map(|(id, principal, root)| {
                        (
                            id.as_str(),
                            principal.as_str(),
                            root.as_str(),
                            prepared[id].1.as_slice(),
                        )
                    })
                    .collect();
                write_postgres_segments(&mut tx, &pages).await?;
                sqlx::query(
                    "UPDATE history_search_progress AS p \
                     SET last_event_sequence = u.last_event_sequence, \
                         indexed_terminal = u.indexed_terminal \
                     FROM UNNEST($1::text[],$2::bigint[],$3::boolean[]) \
                         AS u(interaction_id,last_event_sequence,indexed_terminal) \
                     WHERE p.interaction_id = u.interaction_id",
                )
                .bind(&progress_ids)
                .bind(&progress_seqs)
                .bind(&progress_terminals)
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
    }

    let mut more = Vec::new();
    for id in fallback_ids {
        let mut tx = pool.begin_write().await?;
        let needs_more = index_postgres_in_tx(&mut tx, &id, None).await?;
        tx.commit().await?;
        if needs_more {
            more.push(id);
        }
    }
    Ok(more)
}

#[cfg(test)]
mod tests {
    use super::{
        IndexText, IndexWork, PREPARE_BYTES, PostgresSegment, Rebuild, index_postgres_batch,
        segments,
    };
    use crate::interaction_observation::ObservationEvent;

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
    fn postgres_segment_formats_positional_tsvector() {
        let event = IndexText {
            sequence: 7,
            occurred_at: 42,
            weight: 3,
            text: "alpha beta gamma".into(),
        };
        let tokens = super::tokenize(&event.text);
        let segs = segments(&tokens);
        assert_eq!(segs.len(), 1);
        let pg = PostgresSegment::new(&event, &segs[0]);
        assert_eq!(pg.sequence, 7);
        assert_eq!(pg.occurred_at, 42);
        assert_eq!(pg.weight, 3);
        assert_eq!(pg.ordinal, 0);
        assert_eq!(pg.start, 0);
        assert_eq!(pg.end, 16);
        assert_eq!(pg.tokens, "'alpha':1 'beta':2 'gamma':3");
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

    async fn insert_pg_user_event(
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
            "INSERT INTO observation_events(sequence,occurred_at,interaction_id,kind) VALUES ($1,$1,$2,'user_input_recorded')",
        )
        .bind(sequence)
        .bind(interaction)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO observation_event_contents(sequence,ordinal,content_id) VALUES ($1,0,$2)",
        )
        .bind(sequence)
        .bind(ids[0])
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
        let isolated = crate::test_db::IsolatedPostgresSchema::connect_latest(
            &url,
            "stravia_pg_batch_atomic",
            4,
        )
        .await?;
        let pool = &isolated.pool;

        sqlx::raw_sql(
            "INSERT INTO interaction_observations(id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at,last_event_sequence) \
             VALUES ('a','owner','a','run-a','route','completed',0,0,1), ('b','owner','b','run-b','route','completed',0,0,2); \
             INSERT INTO inference_run_observations(id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at,client_output_committed) \
             VALUES ('run-a','a','responses','route','completed',false,0,0,true), ('run-b','b','responses','route','completed',false,0,0,true);",
        )
        .execute(pool)
        .await?;
        insert_pg_user_event(pool, "a", 1, "alpha").await?;
        insert_pg_user_event(pool, "b", 2, "bravo").await?;

        // 乱序与重复 ID 去重并在单事务内原子提交。
        let batch = vec![
            String::from("b"),
            String::from("missing"),
            String::from("a"),
            String::from("b"),
        ];
        assert!(index_postgres_batch(pool, &batch).await?.is_empty());
        let counts: (i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM history_search_segments),(SELECT COUNT(*) FROM history_search_progress WHERE indexed_terminal=TRUE)",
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
             CREATE TRIGGER fail_pg_progress_trg BEFORE UPDATE ON history_search_progress FOR EACH ROW EXECUTE FUNCTION fail_pg_progress();",
        )
        .execute(pool)
        .await?;
        let error = index_postgres_batch(pool, &batch).await.unwrap_err();
        assert!(error.to_string().contains("progress blocked"));
        let seg_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM history_search_segments")
            .fetch_one(pool)
            .await?;
        assert_eq!(seg_count, 2);

        sqlx::raw_sql(
            "DROP TRIGGER fail_pg_progress_trg ON history_search_progress; \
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
            "DELETE FROM history_search_progress WHERE interaction_id='a'; \
             UPDATE interaction_observations SET principal='anonymous' WHERE id='a';",
        )
        .execute(pool)
        .await?;
        assert!(index_postgres_batch(pool, &batch).await?.is_empty());
        let rem: (i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM history_search_segments WHERE interaction_id='a'),(SELECT COUNT(*) FROM history_search_progress WHERE interaction_id='a')",
        )
        .fetch_one(pool)
        .await?;
        assert_eq!(rem, (0, 0));

        isolated.close().await
    }

    #[tokio::test]
    #[ignore = "requires STRAVIA_TEST_POSTGRES_URL pointing to an isolated test database"]
    async fn postgres_batch_handles_oversized_active_and_concurrent_instances() -> anyhow::Result<()>
    {
        let url = std::env::var("STRAVIA_TEST_POSTGRES_URL")
            .expect("set STRAVIA_TEST_POSTGRES_URL to an isolated PostgreSQL test database");
        let isolated = crate::test_db::IsolatedPostgresSchema::connect_latest(
            &url,
            "stravia_pg_batch_mixed",
            4,
        )
        .await?;
        let pool = &isolated.pool;

        sqlx::raw_sql(
            "INSERT INTO interaction_observations(id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at,last_event_sequence) \
             VALUES ('small','owner','small','run-small','route','completed',0,0,1), \
                    ('huge','owner','huge','run-huge','route','completed',0,0,2), \
                    ('active','owner','active','run-active','route','running',0,0,503); \
             INSERT INTO inference_run_observations(id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at,client_output_committed) \
             VALUES ('run-small','small','responses','route','completed',false,0,0,true), \
                    ('run-huge','huge','responses','route','completed',false,0,0,true), \
                    ('run-active','active','responses','route','running',false,0,0,false);",
        )
        .execute(pool)
        .await?;
        insert_pg_user_event(pool, "small", 1, "smalltoken").await?;
        insert_pg_user_event(
            pool,
            "huge",
            2,
            &format!("{}charlie", "alpha ".repeat(45000)),
        )
        .await?;
        for seq in 3..=503 {
            insert_pg_user_event(pool, "active", seq, "streamword").await?;
        }

        let batch = vec![
            String::from("small"),
            String::from("huge"),
            String::from("active"),
        ];
        // 首轮完成 small + huge（超预算独立流式提交）以及 active 首页 500 条，返回 active 续页。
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
        assert_eq!(active_count, 501);

        // 两个小交互都有新内容，反序提交需要同时锁住这两条进度，不能只命中 Current。
        insert_pg_user_event(pool, "small", 504, "newsmall").await?;
        sqlx::raw_sql(
            "INSERT INTO interaction_observations(id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at,last_event_sequence) \
             VALUES ('peer','owner','peer','run-peer','route','completed',0,0,505); \
             INSERT INTO inference_run_observations(id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at,client_output_committed) \
             VALUES ('run-peer','peer','responses','route','completed',false,0,0,true); \
             UPDATE interaction_observations SET last_event_sequence=504 WHERE id='small';",
        ).execute(pool).await?;
        insert_pg_user_event(pool, "peer", 505, "newpeer").await?;
        let forward = vec![String::from("small"), String::from("peer")];
        let reverse = vec![String::from("peer"), String::from("small")];
        let (left, right) = tokio::join!(
            index_postgres_batch(pool, &forward),
            index_postgres_batch(pool, &reverse)
        );
        assert!(left?.is_empty());
        assert!(right?.is_empty());
        let terminal_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM history_search_progress WHERE (interaction_id,last_event_sequence) \
             IN (('small',504),('peer',505)) AND indexed_terminal=TRUE",
        )
        .fetch_one(pool)
        .await?;
        assert_eq!(terminal_count, 2);
        let indexed: Vec<i64> = sqlx::query_scalar(
            "SELECT event_sequence FROM history_search_segments WHERE event_sequence>=504 ORDER BY event_sequence",
        ).fetch_all(pool).await?;
        assert_eq!(indexed, [504, 505]);

        // 媒体外壳和重复短引用不能依赖压缩后大小或去重后的正文长度限流。
        let mut tx = pool.begin_write().await?;
        let large = crate::storage_codec::encode(std::borrow::Cow::Owned(serde_json::to_vec(
            &serde_json::json!({"role":"assistant", "content":"a".repeat(PREPARE_BYTES)}),
        )?))?;
        sqlx::query("INSERT INTO observation_events(sequence,occurred_at,interaction_id,run_id,kind,item_ordinal,complete,envelope) \
            VALUES(506,506,'small','run-small','client_visible_content',0,TRUE,$1)").bind(large).execute(&mut *tx).await?;
        sqlx::raw_sql("UPDATE interaction_observations SET last_event_sequence=506 WHERE id='small'; \
            UPDATE interaction_observations SET last_event_sequence=507 WHERE id='peer'; \
            INSERT INTO observation_events(sequence,occurred_at,interaction_id,kind) VALUES(507,507,'peer','user_input_recorded'); \
            INSERT INTO observation_event_contents(sequence,ordinal,content_id) SELECT 507,n,content_id FROM observation_event_contents \
            CROSS JOIN generate_series(0,9999) n WHERE sequence=505;").execute(&mut *tx).await?;
        let work = super::postgres_read_work(&mut tx, &["small", "peer"]).await?;
        assert!(super::prepare_postgres(&mut tx, &work).await?.is_empty());
        tx.rollback().await?;

        // 极易压缩的工具参数物理体积很小，仍须走超大交互路径，正文不能丢失。
        let attrs = crate::storage_codec::encode(std::borrow::Cow::Owned(serde_json::to_vec(
            &serde_json::json!({"name":"bigtool", "input":"word ".repeat(PREPARE_BYTES / 4)}),
        )?))?;
        assert!(attrs.len() < PREPARE_BYTES);
        sqlx::query(
            "INSERT INTO observation_events(sequence,occurred_at,interaction_id,kind,attrs) \
                     VALUES (506,506,'peer','platform_tool_started',$1)",
        )
        .bind(attrs)
        .execute(pool)
        .await?;
        sqlx::query("UPDATE interaction_observations SET last_event_sequence=506 WHERE id='peer'")
            .execute(pool)
            .await?;
        let mut reader = pool.begin().await?;
        let work = super::postgres_read_work(&mut reader, &["peer"]).await?;
        assert!(
            super::prepare_postgres(&mut reader, &work)
                .await?
                .is_empty()
        );
        reader.commit().await?;
        assert!(index_postgres_batch(pool, &forward).await?.is_empty());
        let hits: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM history_search_segments WHERE event_sequence=506 AND tokens @@ to_tsquery('simple','bigtool')")
            .fetch_one(pool).await?;
        assert_eq!(hits, 1);

        isolated.close().await
    }
}
