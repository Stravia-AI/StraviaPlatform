//! 按 Interaction 在事务内维护历史检索索引。
//!
//! 索引只存规范化词元；进度与段一起提交，正文回填或写入失败时保留原索引。

use futures::{StreamExt, TryStreamExt, stream};
use sqlx::{PgPool, SqlitePool};

use super::{
    render::indexable_event_text,
    search_text::{Token, tokenize},
};
use crate::interaction_observation::{
    ObservationEvent, eligible, index_events_postgres, index_events_sqlite,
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

async fn insert_postgres(
    tx: &mut sqlx::PgConnection<'_>,
    interaction: &str,
    principal: &str,
    root: &str,
    events: Vec<ObservationEvent>,
) -> anyhow::Result<()> {
    // 词元只含字母与数字；显式位置保留短语相邻关系，不依赖 PostgreSQL 文本检索配置。
    let mut vector = String::new();
    for event in index_texts(events) {
        let tokens = tokenize(&event.text);
        for segment in segments(&tokens) {
            vector.clear();
            for (position, token) in segment.tokens.iter().enumerate() {
                use std::fmt::Write;
                if position != 0 {
                    vector.push(' ');
                }
                write!(vector, "'{}':{}", token.text, position + 1)
                    .expect("writing to a String cannot fail");
            }
            sqlx::query("INSERT INTO history_search_segments (interaction_id,principal,root_id,event_sequence,segment_ordinal,role_weight,occurred_at,byte_start,byte_end,tokens) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10::tsvector)")
        .bind(interaction).bind(principal).bind(root).bind(event.sequence).bind(segment.ordinal)
        .bind(event.weight).bind(event.occurred_at).bind(segment.start).bind(segment.end).bind(&vector)
        .execute(&mut *tx).await?;
        }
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

// PostgreSQL 与删除操作保持相同的锁顺序：先锁 Interaction，再建齐并锁住进度行。
async fn postgres_work(
    tx: &mut sqlx::PgConnection<'_>,
    interaction: &str,
) -> anyhow::Result<IndexWork> {
    let sql = format!(
        "SELECT i.principal,i.root_id,i.status,i.last_event_sequence,({}) FROM interaction_observations i WHERE i.id=$1 FOR UPDATE OF i",
        eligible("i")
    );
    let row: Option<(String, String, String, i64, bool)> =
        sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(interaction)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((principal, root, status, end, member)) = row else {
        return Ok(IndexWork::Current);
    };
    if !member {
        return Ok(IndexWork::Remove);
    }
    sqlx::query("INSERT INTO history_search_progress (interaction_id) VALUES ($1) ON CONFLICT (interaction_id) DO NOTHING")
        .bind(interaction).execute(&mut *tx).await?;
    let (last, indexed) = sqlx::query_as("SELECT last_event_sequence,indexed_terminal FROM history_search_progress WHERE interaction_id=$1 FOR UPDATE")
        .bind(interaction).fetch_one(&mut *tx).await?;
    let latest = sqlx::query_scalar(
        "SELECT COALESCE(MAX(sequence),0) FROM observation_events WHERE interaction_id=$1",
    )
    .bind(interaction)
    .fetch_one(&mut *tx)
    .await?;
    Ok(index_work(
        principal, root, &status, end, last, indexed, latest,
    ))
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
    std::convert::identity,
    Vec<ObservationEvent>,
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

    fn encode(self) -> (IndexWork, SqlitePage) {
        let mut rows = Vec::new();
        for event in self.texts {
            let tokens = tokenize(&event.text);
            rows.extend(
                segments(&tokens)
                    .iter()
                    .map(|segment| SqliteSegment::new(&event, segment)),
            );
        }
        (self.work, SqlitePage::Prepared(rows))
    }

    async fn prepare(self) -> anyhow::Result<(IndexWork, SqlitePage)> {
        if self.bytes >= OFFLOAD_BYTES {
            Ok(tokio::task::spawn_blocking(move || self.encode()).await?)
        } else {
            Ok(self.encode())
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
    let mut dirty = Vec::with_capacity(interactions.len());
    let mut budget = PREPARE_BYTES;
    for (position, interaction) in interactions.iter().enumerate() {
        let work = sqlite_work(&mut reader, interaction).await?;
        if matches!(work, IndexWork::Current) {
            continue;
        }
        let rebuild = if budget > 0 && matches!(work, IndexWork::Write { terminal: true, .. }) {
            let events = index_events_sqlite(&mut reader, interaction, 0, i64::MAX).await?;
            Rebuild::within_budget(work, events, &mut budget)
        } else {
            None
        };
        dirty.push((position, rebuild));
    }
    // 事件、主体及进度来自同一读快照。先归还连接，分词不占连接或 SQLite 写租约。
    reader.commit().await?;
    if dirty.is_empty() {
        return Ok(Vec::new());
    }
    let prepared: Vec<_> = stream::iter(dirty)
        .map(|(position, rebuild)| async move {
            let rows = match rebuild {
                Some(rebuild) => Some(rebuild.prepare().await?),
                None => None,
            };
            Ok::<_, anyhow::Error>((position, rows))
        })
        .buffered(4)
        .try_collect()
        .await?;
    let mut tx = pool.begin_write().await?;
    let mut more = Vec::new();
    for (position, rows) in prepared {
        let interaction = &interactions[position];
        if index_sqlite_in_tx(&mut tx, interaction, rows).await? {
            more.push(interaction.to_owned());
        }
    }
    tx.commit().await?;
    Ok(more)
}

pub async fn index_postgres(pool: &PgPool, interaction: &str) -> anyhow::Result<bool> {
    let mut tx = pool.begin_write().await?;
    let more = index_postgres_in_tx(&mut tx, interaction, None).await?;
    tx.commit().await?;
    Ok(more)
}

#[cfg(test)]
mod tests {
    use super::segments;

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
}
