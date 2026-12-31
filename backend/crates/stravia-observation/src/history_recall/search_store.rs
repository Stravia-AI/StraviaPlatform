//! 历史检索的存储适配器：每个词项分别查询命中 Interaction，再按统一规则交集、排序与选取命中段。
//!
//! SQLite 通过 FTS5 的 rowid 取得段，PostgreSQL 通过 `tsvector` 字面量与 GIN 索引取得段；
//! 两者都只按段行的主键回查元数据，分词与查询短语都由 Rust 生成，不依赖文本搜索配置。

use std::collections::{BTreeMap, BTreeSet, HashMap};

use sqlx::{Database, Encode, FromRow, PgPool, QueryBuilder, SqlitePool, Type};

#[cfg(test)]
use super::search_text::parse_query;
use super::search_text::{ParsedQuery, QueryTerm, Token};
use crate::interaction_observation::{
    InteractionObservation, SearchPool, eligible_for, index_progress_inconsistent,
};

pub(super) const TERM_INTERACTION_LIMIT: i64 = 2_000;
const SEARCH_PAGE: usize = 10;

/// 检索范围：根目录、一条链路或一轮转录。链路由调用方先校验归属。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SearchScope<'a> {
    Root,
    Chain(&'a str),
    Interaction(&'a str, &'a str),
}

/// 键集游标：上一页最后一项的（得分、最近命中时间、Interaction id）。
pub(super) type SearchCursor = (i32, i64, String);

/// 供渲染器换算为 `path:L-M` 的命中段；字节区间相对该事件的未脱敏索引文本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SearchSegment {
    pub event_sequence: i64,
    pub segment_ordinal: i64,
    pub byte_start: i64,
    pub byte_end: i64,
    pub occurred_at: i64,
    /// 本段命中的查询词项下标；用于优先选择覆盖更多词项的段。
    pub terms: Vec<usize>,
    pub role_weight: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SearchInteraction {
    pub id: String,
    pub root_id: String,
    pub has_observation_gap: bool,
    pub score: i32,
    pub latest_hit_at: i64,
    /// 全部命中段，按覆盖词项数、时间与段位置的优先顺序排列；渲染时再按命中位置去重截取。
    pub segments: Vec<SearchSegment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SearchPage {
    pub interactions: Vec<SearchInteraction>,
    pub has_more: bool,
    pub unindexed: i64,
    pub truncated_terms: Vec<String>,
}

/// 一个词项的命中 Interaction：最高角色权重与最近命中时间。
#[derive(Debug, FromRow)]
struct TermHitRow {
    interaction_id: String,
    root_id: String,
    weight: i64,
    latest_hit_at: i64,
}

/// 一个候选 Interaction 的累计排序键。
#[derive(Debug, Default)]
struct Ranked {
    root_id: String,
    score: i32,
    latest: i64,
    matched: BTreeSet<usize>,
}

/// FTS5 用 Rust 输出的词元组成短语。词元只含字母、数字和 CJK 字符；
/// 不加 `^` 前缀，否则短语只能从段首开始。词首前缀由最后的 `*` 表示。
fn sqlite_match(term: &QueryTerm) -> String {
    let phrase = phrase(term);
    format!("\"{phrase}\"{}", if term.prefix { "*" } else { "" })
}

/// `::tsquery` 字面量；显式 `<->` 表达相邻，`:*` 只用于单个 CJK 字前缀。
fn postgres_tsquery(term: &QueryTerm) -> String {
    let mut result = String::new();
    for (index, Token { text, .. }) in term.tokens.iter().enumerate() {
        if index != 0 {
            result.push_str(" <-> ");
        }
        result.push('\'');
        result.push_str(&text.replace('\'', "''"));
        result.push('\'');
        if term.prefix && index + 1 == term.tokens.len() {
            result.push_str(":*");
        }
    }
    result
}

fn phrase(term: &QueryTerm) -> String {
    let mut phrase = String::new();
    for token in &term.tokens {
        if !phrase.is_empty() {
            phrase.push(' ');
        }
        phrase.push_str(&token.text);
    }
    phrase
}

#[derive(Clone, Copy)]
enum SearchBackend {
    Sqlite,
    Postgres,
}

fn common_predicates<DB: Database>(
    builder: &mut QueryBuilder<DB>,
    project_id: &str,
    active_since: i64,
    scope: SearchScope<'_>,
) where
    DB::Arguments: Default,
    String: for<'q> Encode<'q, DB> + Type<DB>,
    i64: for<'q> Encode<'q, DB> + Type<DB>,
{
    builder
        .push(" AND i.project_id=")
        .push_bind(project_id.to_owned());
    if DB::NAME == "PostgreSQL" {
        builder
            .push(" AND i.last_active_at>to_timestamp(")
            .push_bind(active_since)
            .push("::bigint/1000.0)");
    } else {
        builder
            .push(" AND i.last_active_at>")
            .push_bind(active_since);
    }
    builder
        .push(" AND (")
        .push(eligible_for(
            "i",
            (DB::NAME == "PostgreSQL").then_some("i.partition_day"),
        ))
        .push(")");
    match scope {
        SearchScope::Root => {}
        SearchScope::Chain(root_id) => {
            builder
                .push(" AND s.root_id=")
                .push_bind(root_id.to_owned());
        }
        SearchScope::Interaction(root_id, interaction_id) => {
            builder
                .push(" AND s.root_id=")
                .push_bind(root_id.to_owned());
            builder
                .push(" AND s.interaction_id=")
                .push_bind(interaction_id.to_owned());
        }
    }
}

/// 构造每个词项的完整查询：动态值全部通过 QueryBuilder 绑定，不生成 SQL 字面量。
/// 授权、范围、保留期与 P1 成员规则全部在 GROUP BY 之前过滤，LIMIT 在分组之后。
fn term_query<DB: Database>(
    builder: &mut QueryBuilder<DB>,
    backend: SearchBackend,
    project_id: &str,
    active_since: i64,
    scope: SearchScope<'_>,
    term: &QueryTerm,
    restrict_days: impl FnOnce(&mut QueryBuilder<DB>),
) where
    DB::Arguments: Default,
    String: for<'q> Encode<'q, DB> + Type<DB>,
    i64: for<'q> Encode<'q, DB> + Type<DB>,
{
    match backend {
        SearchBackend::Sqlite => {
            // CROSS JOIN 固定连接顺序：FTS 命中在外层，按 rowid 回表，避免规划器改走 scope 索引扫描整个项目。
            builder.push("WITH hits AS MATERIALIZED (SELECT rowid FROM history_search_segments_fts WHERE history_search_segments_fts MATCH ")
                .push_bind(sqlite_match(term))
                .push(") SELECT s.interaction_id,s.root_id,CAST(MAX(s.role_weight) AS BIGINT) AS weight,MAX(s.occurred_at) AS latest_hit_at FROM hits CROSS JOIN history_search_segments s ON s.id=hits.rowid JOIN interaction_observations i ON i.id=s.interaction_id WHERE 1=1");
        }
        SearchBackend::Postgres => {
            builder.push("SELECT s.interaction_id,s.root_id,CAST(MAX(s.role_weight) AS BIGINT) AS weight,(extract(epoch from MAX(s.occurred_at))*1000)::bigint AS latest_hit_at FROM history_search_interactions h JOIN history_search_segments s USING(partition_day,interaction_id,principal) JOIN interaction_observations i ON i.partition_day=s.partition_day AND i.id=s.interaction_id AND i.principal=s.principal WHERE s.tokens @@ ")
                .push_bind(postgres_tsquery(term))
                .push("::tsquery");
            restrict_days(builder);
        }
    }
    common_predicates(builder, project_id, active_since, scope);
    builder.push(" GROUP BY s.interaction_id,s.root_id ORDER BY MAX(s.occurred_at) DESC,s.interaction_id LIMIT ")
        .push(TERM_INTERACTION_LIMIT + 1);
}

async fn sqlite_term_hits(
    pool: &SqlitePool,
    project_id: &str,
    active_since: i64,
    scope: SearchScope<'_>,
    term: &QueryTerm,
) -> anyhow::Result<Vec<TermHitRow>> {
    let mut builder = QueryBuilder::<sqlx::Sqlite>::new("");
    term_query(
        &mut builder,
        SearchBackend::Sqlite,
        project_id,
        active_since,
        scope,
        term,
        |_| {},
    );
    let query = builder.build_query_as::<TermHitRow>();
    Ok(query.fetch_all(pool).await?)
}

async fn postgres_term_hits(
    pool: &PgPool,
    project_id: &str,
    active_since: i64,
    scope: SearchScope<'_>,
    term: &QueryTerm,
) -> anyhow::Result<Vec<TermHitRow>> {
    if scope == SearchScope::Root {
        return recent_term_hits(
            pool,
            project_id,
            active_since,
            term,
            TERM_INTERACTION_LIMIT * 200,
        )
        .await;
    }
    // 归属日可能远早于最近一次续接。成员定位和词项授权必须读取同一快照。
    let (root, id) = match scope {
        SearchScope::Chain(root) => (root, None),
        SearchScope::Interaction(root, id) => (root, Some(id)),
        SearchScope::Root => unreachable!(),
    };
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await?;
    let days: Vec<chrono::NaiveDate> = sqlx::query_scalar(
        "SELECT DISTINCT partition_day FROM observation_member_index WHERE root_id=$1 AND ($2::text IS NULL OR id=$2) AND project_id=$3 AND last_active_at>to_timestamp($4::bigint/1000.0)",
    ).bind(root).bind(id).bind(project_id).bind(active_since).fetch_all(&mut *tx).await?;
    let mut builder = QueryBuilder::<sqlx::Postgres>::new("");
    term_query(
        &mut builder,
        SearchBackend::Postgres,
        project_id,
        active_since,
        scope,
        term,
        |b| {
            b.push(" AND s.partition_day=ANY(")
                .push_bind(&days)
                .push(") AND h.partition_day=ANY($2) AND i.partition_day=ANY($2)");
        },
    );
    let hits = builder
        .build_query_as::<TermHitRow>()
        .persistent(false)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(hits)
}

/// 全项目检索按段时间滚动；分区日和交互索引时间都不代表最近的命中。
/// 每批先按完整成员键合并段，再做授权。批内落在 K 之后的组
/// 不可能挤入全局前 K，除非它已经在更近的一批命中。
async fn recent_term_hits(
    pool: &PgPool,
    project_id: &str,
    active_since: i64,
    term: &QueryTerm,
    batch: i64,
) -> anyhow::Result<Vec<TermHitRow>> {
    use chrono::{DateTime, NaiveDate, Utc};
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await?;
    // 通用计划看不到词频，可能对热词执行全量 GIN + Sort；只在本次只读事务内按参数规划。
    sqlx::query("SET LOCAL plan_cache_mode = force_custom_plan")
        .execute(&mut *tx)
        .await?;
    let mut before: Option<DateTime<Utc>> = None;
    let mut keys = BTreeMap::<(String, String), (NaiveDate, String)>::new();
    let limit = TERM_INTERACTION_LIMIT + 1;
    let query = postgres_tsquery(term);
    loop {
        let mut b = QueryBuilder::<sqlx::Postgres>::new(
            "WITH grouped AS MATERIALIZED (
                SELECT partition_day,interaction_id,root_id,principal,MAX(role_weight)::bigint weight,
                       MAX(occurred_at) latest,MIN(occurred_at) oldest,COUNT(*) n
                FROM (SELECT partition_day,interaction_id,root_id,principal,role_weight,occurred_at
                      FROM history_search_segments WHERE tokens @@ ",
        );
        b.push_bind(query.clone()).push("::tsquery");
        if let Some(at) = before {
            b.push(" AND occurred_at<").push_bind(at);
        }
        // 收全边界时间戳。先排成员再做授权，放行 K 个后即可停止探测。
        b.push(" ORDER BY occurred_at DESC FETCH FIRST ").push(batch)
            .push(" ROWS WITH TIES) hits
                GROUP BY partition_day,interaction_id,root_id,principal ORDER BY latest DESC,interaction_id), matched AS (
                SELECT s.partition_day,s.principal,s.interaction_id,s.root_id,s.weight,s.latest
                FROM grouped s CROSS JOIN LATERAL (
                    SELECT 1 FROM interaction_observations i
                    WHERE i.partition_day=s.partition_day AND i.id=s.interaction_id AND i.principal=s.principal
                    AND EXISTS (SELECT 1 FROM history_search_interactions h WHERE h.partition_day=s.partition_day
                                AND h.interaction_id=s.interaction_id AND h.principal=s.principal)");
        common_predicates(&mut b, project_id, active_since, SearchScope::Root);
        b.push(" OFFSET 0) member ORDER BY s.latest DESC,s.interaction_id LIMIT ").push(limit)
            .push(") SELECT m.partition_day,m.principal,m.interaction_id,m.root_id,m.weight,(extract(epoch FROM m.latest)*1000)::bigint,
                   edge.oldest,edge.n FROM (SELECT MIN(oldest) oldest,COALESCE(SUM(n),0)::bigint n FROM grouped) edge
                   LEFT JOIN matched m ON TRUE ORDER BY m.latest DESC,m.interaction_id");
        // 即使本批没有可见成员，也要从原始命中继续向前翻。
        type WindowRow = (
            Option<NaiveDate>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<i64>,
            Option<i64>,
            Option<DateTime<Utc>>,
            i64,
        );
        let rows = b.build_query_as::<WindowRow>().fetch_all(&mut *tx).await?;
        let oldest = rows[0].6;
        let exhausted = rows[0].7 < batch;
        let mut hits = Vec::with_capacity(rows.len());
        for (day, principal, id, root, weight, at, _, _) in rows {
            if let (Some(day), Some(principal), Some(id), Some(root), Some(weight), Some(at)) =
                (day, principal, id, root, weight, at)
            {
                keys.insert((id.clone(), root.clone()), (day, principal));
                hits.push(TermHitRow {
                    interaction_id: id,
                    root_id: root,
                    weight,
                    latest_hit_at: at,
                });
            }
        }
        if exhausted && before.is_none() && hits.len() < limit as usize && keys.len() == hits.len()
        {
            tx.commit().await?;
            return Ok(hits);
        }
        if exhausted || keys.len() >= limit as usize {
            break;
        }
        before = oldest;
    }

    // FK 只保证同日存在交互，不能保证 ID 跨日唯一。批量检查已授权 ID；
    // 有重名时退回原查询，防止漏掉另一日的权重或被重复组挤出前 K 的成员。
    let mut ids: Vec<_> = keys.keys().map(|(id, _)| id.as_str()).collect();
    ids.dedup();
    let count = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM interaction_observations WHERE id=ANY($1::text[])",
    )
    .bind(&ids)
    .fetch_one(&mut *tx)
    .await?;
    let result = if count != ids.len() as i64 {
        let mut b = QueryBuilder::<sqlx::Postgres>::new("");
        term_query(
            &mut b,
            SearchBackend::Postgres,
            project_id,
            active_since,
            SearchScope::Root,
            term,
            |_| {},
        );
        b.build_query_as::<TermHitRow>().fetch_all(&mut *tx).await?
    } else {
        // 同一只读快照内复用完整授权键，直接在所属分区回查最老段的最高权重。
        let (mut days, mut principals, mut ids, mut roots) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for ((id, root), (day, principal)) in keys {
            days.push(day);
            principals.push(principal);
            ids.push(id);
            roots.push(root);
        }
        sqlx::query_as::<_,TermHitRow>("SELECT k.id interaction_id,k.root_id,m.weight,(extract(epoch FROM m.latest)*1000)::bigint latest_hit_at
             FROM unnest($1::date[],$2::text[],$3::text[],$4::text[]) k(day,principal,id,root_id)
             CROSS JOIN LATERAL (SELECT MAX(role_weight)::bigint weight,MAX(occurred_at) latest
                FROM history_search_segments s WHERE s.partition_day=k.day AND s.interaction_id=k.id
                AND s.principal=k.principal AND s.root_id=k.root_id AND s.tokens @@ $5::tsquery) m
             ORDER BY m.latest DESC,k.id LIMIT $6")
            .bind(days).bind(principals).bind(ids).bind(roots).bind(query).bind(limit)
            .fetch_all(&mut *tx).await?
    };
    tx.commit().await?;
    Ok(result)
}

fn count_unindexed_query<DB: Database>(
    builder: &mut QueryBuilder<DB>,
    project_id: &str,
    active_since: i64,
    scope: SearchScope<'_>,
    current: &[&str],
) where
    DB::Arguments: Default,
    String: for<'q> Encode<'q, DB> + Type<DB>,
    i64: for<'q> Encode<'q, DB> + Type<DB>,
{
    let (progress, behind) = if DB::NAME == "PostgreSQL" {
        (
            "history_search_interactions p ON p.partition_day=i.partition_day AND p.interaction_id=i.id",
            crate::interaction_observation::search_index_task::pg_behind("i.partition_day"),
        )
    } else {
        (
            "history_search_progress p ON p.interaction_id=i.id",
            index_progress_inconsistent("i", "p"),
        )
    };
    builder.push("WITH candidates AS MATERIALIZED (SELECT i.id,i.principal,i.root_run_id,i.status");
    if DB::NAME == "PostgreSQL" {
        builder.push(",i.partition_day");
    }
    builder
        .push(" FROM interaction_observations i LEFT JOIN ")
        .push(progress)
        .push(" WHERE i.project_id=")
        .push_bind(project_id.to_owned());
    if DB::NAME == "PostgreSQL" {
        builder
            .push(" AND i.last_active_at>to_timestamp(")
            .push_bind(active_since)
            .push("::bigint/1000.0)");
    } else {
        builder
            .push(" AND i.last_active_at>")
            .push_bind(active_since);
    }
    builder.push(" AND (").push(behind).push(")");
    match scope {
        SearchScope::Root => {}
        SearchScope::Chain(root) => {
            builder.push(" AND i.root_id=").push_bind(root.to_owned());
        }
        SearchScope::Interaction(root, id) => {
            builder.push(" AND i.root_id=").push_bind(root.to_owned());
            builder.push(" AND i.id=").push_bind(id.to_owned());
        }
    }
    if !current.is_empty() {
        builder.push(" AND i.id NOT IN (");
        let mut separated = builder.separated(",");
        for id in current {
            separated.push_bind((*id).to_owned());
        }
        separated.push_unseparated(")");
    }
    builder
        .push(") SELECT COUNT(*) FROM candidates i WHERE (")
        .push(eligible_for(
            "i",
            (DB::NAME == "PostgreSQL").then_some("i.partition_day"),
        ))
        .push(")");
}

async fn count_unindexed(
    observation: &InteractionObservation,
    project_id: &str,
    active_since: i64,
    scope: SearchScope<'_>,
    current_interaction: &[&str],
) -> anyhow::Result<i64> {
    match observation.search_pool() {
        SearchPool::Sqlite(pool) => {
            let mut builder = QueryBuilder::<sqlx::Sqlite>::new("");
            count_unindexed_query(
                &mut builder,
                project_id,
                active_since,
                scope,
                current_interaction,
            );
            Ok(builder.build_query_scalar().fetch_one(pool).await?)
        }
        SearchPool::Postgres(pool) => {
            let mut builder = QueryBuilder::<sqlx::Postgres>::new("");
            count_unindexed_query(
                &mut builder,
                project_id,
                active_since,
                scope,
                current_interaction,
            );
            Ok(builder.build_query_scalar().fetch_one(pool).await?)
        }
    }
}

pub(super) async fn search(
    observation: &InteractionObservation,
    project_id: &str,
    active_since: i64,
    scope: SearchScope<'_>,
    query: &ParsedQuery,
    after: Option<SearchCursor>,
    current_interaction: &[&str],
) -> anyhow::Result<SearchPage> {
    let unindexed = count_unindexed(
        observation,
        project_id,
        active_since,
        scope,
        current_interaction,
    )
    .await?;
    let mut truncated_terms = Vec::new();
    let pool = observation.search_pool();
    let mut ranked: BTreeMap<String, Ranked> = BTreeMap::new();
    for (index, term) in query.terms.iter().enumerate() {
        let mut rows = match pool {
            SearchPool::Sqlite(pool) => {
                sqlite_term_hits(pool, project_id, active_since, scope, term).await?
            }
            SearchPool::Postgres(pool) => {
                postgres_term_hits(pool, project_id, active_since, scope, term).await?
            }
        };
        if rows.len() > TERM_INTERACTION_LIMIT as usize {
            truncated_terms.push(term.text.clone());
            rows.truncate(TERM_INTERACTION_LIMIT as usize);
        }
        let mut term_hits: HashMap<String, (i32, i64, String)> = HashMap::with_capacity(rows.len());
        for TermHitRow {
            interaction_id,
            root_id,
            weight,
            latest_hit_at,
        } in rows
        {
            let weight = i32::try_from(weight)?;
            term_hits.insert(interaction_id, (weight, latest_hit_at, root_id));
        }
        if index == 0 {
            for (id, (weight, latest, root_id)) in term_hits.iter() {
                ranked.insert(
                    id.clone(),
                    Ranked {
                        root_id: root_id.clone(),
                        score: *weight,
                        latest: *latest,
                        matched: BTreeSet::from([index]),
                    },
                );
            }
        } else {
            ranked.retain(|id, entry| {
                let Some(&(weight, latest, _)) = term_hits.get(id) else {
                    return false;
                };
                entry.score += weight;
                entry.latest = entry.latest.max(latest);
                entry.matched.insert(index);
                true
            });
        }
    }
    let mut ordered: Vec<(String, Ranked)> = ranked
        .into_iter()
        .filter(|(id, hit)| {
            !current_interaction.contains(&id.as_str())
                && hit.matched.len() == query.terms.len()
                && after.as_ref().is_none_or(|(score, at, last_id)| {
                    hit.score < *score
                        || (hit.score == *score
                            && (hit.latest < *at || (hit.latest == *at && id > last_id)))
                })
        })
        .collect();
    ordered.sort_by(|(left_id, left), (right_id, right)| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| right.latest.cmp(&left.latest))
            .then_with(|| left_id.cmp(right_id))
    });
    let has_more = ordered.len() > SEARCH_PAGE;
    ordered.truncate(SEARCH_PAGE);
    if ordered.is_empty() {
        return Ok(SearchPage {
            interactions: Vec::new(),
            has_more: false,
            unindexed,
            truncated_terms,
        });
    }
    let ids: Vec<String> = ordered.iter().map(|(id, _)| id.clone()).collect();
    let gap_ids: std::collections::BTreeSet<String> = {
        fn build<DB: Database>(builder: &mut QueryBuilder<DB>, ids: &[String])
        where
            DB::Arguments: Default,
            String: for<'q> Encode<'q, DB> + Type<DB>,
        {
            builder
                .push("SELECT id FROM interaction_observations WHERE observation_gap AND id IN (");
            let mut separated = builder.separated(",");
            for id in ids {
                separated.push_bind(id.clone());
            }
            separated.push_unseparated(")");
        }
        match pool {
            SearchPool::Sqlite(pool) => {
                let mut builder = QueryBuilder::<sqlx::Sqlite>::new("");
                build(&mut builder, &ids);
                builder
                    .build_query_scalar()
                    .fetch_all(pool)
                    .await?
                    .into_iter()
                    .collect()
            }
            SearchPool::Postgres(pool) => {
                let mut builder = QueryBuilder::<sqlx::Postgres>::new("");
                build(&mut builder, &ids);
                builder
                    .build_query_scalar()
                    .fetch_all(pool)
                    .await?
                    .into_iter()
                    .collect()
            }
        }
    };
    let segment_rows = match pool {
        SearchPool::Sqlite(pool) => {
            sqlite_segments(pool, project_id, active_since, scope, query, &ids).await?
        }
        SearchPool::Postgres(pool) => {
            postgres_segments(pool, project_id, active_since, scope, query, &ids).await?
        }
    };
    let mut segments_by_id: HashMap<String, Vec<SearchSegment>> = HashMap::new();
    for (row, terms) in segment_rows {
        segments_by_id
            .entry(row.interaction_id.clone())
            .or_default()
            .push(SearchSegment {
                event_sequence: row.event_sequence,
                segment_ordinal: row.segment_ordinal,
                byte_start: row.byte_start,
                byte_end: row.byte_end,
                occurred_at: row.occurred_at,
                terms,
                role_weight: row.role_weight,
            });
    }
    let interactions = ordered
        .into_iter()
        .map(|(id, rank)| {
            let mut segments = segments_by_id.remove(&id).unwrap_or_default();
            segments.sort_by(|left, right| {
                right
                    .terms
                    .len()
                    .cmp(&left.terms.len())
                    .then_with(|| right.occurred_at.cmp(&left.occurred_at))
                    .then_with(|| right.event_sequence.cmp(&left.event_sequence))
                    .then_with(|| right.segment_ordinal.cmp(&left.segment_ordinal))
                    .then_with(|| left.byte_start.cmp(&right.byte_start))
                    .then_with(|| left.byte_end.cmp(&right.byte_end))
            });
            segments.dedup_by(|left, right| {
                left.event_sequence == right.event_sequence
                    && left.segment_ordinal == right.segment_ordinal
                    && left.byte_start == right.byte_start
                    && left.byte_end == right.byte_end
            });
            let has_observation_gap = gap_ids.contains(&id);
            SearchInteraction {
                id,
                root_id: rank.root_id,
                has_observation_gap,
                score: rank.score,
                latest_hit_at: rank.latest,
                segments,
            }
        })
        .collect();
    Ok(SearchPage {
        interactions,
        has_more,
        unindexed,
        truncated_terms,
    })
}

/// 段表中的一行，两个后端共用。
#[derive(Debug, FromRow)]
struct SegmentRow {
    id: i64,
    role_weight: i32,
    interaction_id: String,
    event_sequence: i64,
    segment_ordinal: i64,
    occurred_at: i64,
    byte_start: i64,
    byte_end: i64,
}

fn segment_query<DB: Database>(
    builder: &mut QueryBuilder<DB>,
    project_id: &str,
    active_since: i64,
    scope: SearchScope<'_>,
    ids: &[String],
) where
    DB::Arguments: Default,
    String: for<'q> Encode<'q, DB> + Type<DB>,
    i64: for<'q> Encode<'q, DB> + Type<DB>,
{
    common_predicates(builder, project_id, active_since, scope);
    builder.push(" AND s.interaction_id IN (");
    let mut separated = builder.separated(",");
    for id in ids {
        separated.push_bind(id.clone());
    }
    separated.push_unseparated(")");
}

async fn sqlite_segments(
    pool: &SqlitePool,
    project_id: &str,
    active_since: i64,
    scope: SearchScope<'_>,
    query: &ParsedQuery,
    ids: &[String],
) -> anyhow::Result<Vec<(SegmentRow, Vec<usize>)>> {
    let mut result = Vec::new();
    for (index, term) in query.terms.iter().enumerate() {
        let mut builder = QueryBuilder::<sqlx::Sqlite>::new(
            "SELECT s.id,s.role_weight,s.interaction_id,s.event_sequence,s.segment_ordinal,s.occurred_at,s.byte_start,s.byte_end FROM history_search_segments_fts JOIN history_search_segments s ON s.id=history_search_segments_fts.rowid JOIN interaction_observations i ON i.id=s.interaction_id WHERE history_search_segments_fts MATCH ",
        );
        builder.push_bind(sqlite_match(term));
        segment_query(&mut builder, project_id, active_since, scope, ids);
        let query = builder.build_query_as::<SegmentRow>();
        let rows = query.fetch_all(pool).await?;
        for row in rows {
            result.push((row, vec![index]));
        }
    }
    Ok(merge_segments(result))
}

async fn postgres_segments(
    pool: &PgPool,
    project_id: &str,
    active_since: i64,
    scope: SearchScope<'_>,
    query: &ParsedQuery,
    ids: &[String],
) -> anyhow::Result<Vec<(SegmentRow, Vec<usize>)>> {
    let mut result = Vec::new();
    for (index, term) in query.terms.iter().enumerate() {
        let mut builder = QueryBuilder::<sqlx::Postgres>::new(
            "SELECT s.id,s.role_weight,s.interaction_id,s.event_sequence,s.segment_ordinal,(extract(epoch from s.occurred_at)*1000)::bigint AS occurred_at,s.byte_start,s.byte_end FROM history_search_segments s JOIN interaction_observations i ON i.partition_day=s.partition_day AND i.id=s.interaction_id AND i.principal=s.principal WHERE s.tokens @@ ",
        );
        builder.push_bind(postgres_tsquery(term)).push("::tsquery");
        segment_query(&mut builder, project_id, active_since, scope, ids);
        let query = builder.build_query_as::<SegmentRow>();
        let rows = query.fetch_all(pool).await?;
        for row in rows {
            result.push((row, vec![index]));
        }
    }
    Ok(merge_segments(result))
}

/// 两个后端把被多个词项命中的同一段合并；段 id 是后端内稳定且唯一的坐标。
fn merge_segments(rows: Vec<(SegmentRow, Vec<usize>)>) -> Vec<(SegmentRow, Vec<usize>)> {
    let mut merged: BTreeMap<i64, (SegmentRow, Vec<usize>)> = BTreeMap::new();
    for (row, terms) in rows {
        let entry = merged.entry(row.id).or_insert_with(|| {
            let terms = Vec::new();
            (row, terms)
        });
        for term in terms {
            if !entry.1.contains(&term) {
                entry.1.push(term);
            }
        }
    }
    merged
        .into_values()
        .map(|(row, mut terms)| {
            terms.sort_unstable();
            (row, terms)
        })
        .collect()
}

#[cfg(test)]
#[path = "count_unindexed_tests.rs"]
mod count_unindexed_tests;

#[cfg(test)]
mod tests {
    use super::parse_query;
    use super::{SearchScope, search};
    use sqlx::SqlitePool;

    struct SearchFixture {
        observation: crate::interaction_observation::InteractionObservation,
        backend: Backend,
        _directory: tempfile::TempDir,
    }

    enum Backend {
        Sqlite(SqlitePool),
        Postgres(stravia_db::test_harness::IsolatedTestDb),
    }

    impl SearchFixture {
        async fn sqlite() -> anyhow::Result<Self> {
            let pool = crate::test_db::migrated_sqlite_pool().await?;
            let directory = tempfile::tempdir()?;
            let observation = crate::interaction_observation::InteractionObservation::new(
                Some(pool.clone()),
                None,
                directory.path().to_path_buf(),
                crate::history_retention::HistoryRetention::new(1),
                true,
                crate::test_db::noop_generations(),
            )
            .await;
            Ok(Self {
                observation,
                backend: Backend::Sqlite(pool),
                _directory: directory,
            })
        }

        async fn postgres() -> anyhow::Result<Self> {
            let directory = tempfile::tempdir()?;
            let (_template, isolated) = crate::test_db::pg18().await?;
            let observation = crate::interaction_observation::InteractionObservation::new(
                None,
                Some(sqlx::PgPool::from_native(isolated.pool().primary().clone())),
                directory.path().to_path_buf(),
                crate::history_retention::HistoryRetention::new(1),
                true,
                crate::test_db::noop_generations(),
            )
            .await;
            Ok(Self {
                observation,
                backend: Backend::Postgres(isolated),
                _directory: directory,
            })
        }

        async fn close(self) -> anyhow::Result<()> {
            self.observation.shutdown().await;
            match self.backend {
                Backend::Sqlite(pool) => pool.close().await,
                Backend::Postgres(isolated) => isolated.cleanup().await?,
            }
            Ok(())
        }
    }

    // 同一份种子生成 PG18 的交互、运行、分词段与进度；NULL tokens 表示索引滞后。
    async fn seed_postgres(
        db: &stravia_db::test_harness::IsolatedTestDb,
        rows: &'static str,
    ) -> anyhow::Result<()> {
        let pool = sqlx::PgPool::from_native(db.pool().primary().clone());
        let mut tx = pool.begin_write().await?;
        sqlx::raw_sql("CREATE TEMP TABLE seeds(id text, seq bigint, weight int, ms bigint, tokens tsvector) ON COMMIT DROP").execute(&mut *tx).await?;
        sqlx::raw_sql(rows).execute(&mut *tx).await?;
        sqlx::raw_sql("INSERT INTO interaction_observations(partition_day,id,principal,project_id,root_id,root_run_id,first_route_id,status,started_at,last_active_at)
            SELECT current_date,id,'owner','shared-project',id,id||'-run','route','completed',to_timestamp(ms/1000.0),to_timestamp(ms/1000.0) FROM seeds;
            INSERT INTO inference_run_observations(partition_day,id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at,client_output_committed)
            SELECT partition_day,root_run_id,id,CASE WHEN id='mcp' THEN 'mcp' ELSE 'responses' END,'route',status,false,started_at,last_active_at,true FROM interaction_observations;
            INSERT INTO history_search_segments(partition_day,interaction_id,principal,root_id,event_sequence,segment_ordinal,role_weight,occurred_at,byte_start,byte_end,tokens)
            SELECT current_date,id,'owner',id,seq,0,weight,to_timestamp(ms/1000.0),0,10,tokens FROM seeds WHERE tokens IS NOT NULL;
            INSERT INTO history_search_interactions(partition_day,interaction_id,principal,root_id,occurred_at,indexed_terminal,merged_tokens,segment_count)
            SELECT partition_day,interaction_id,principal,root_id,occurred_at,true,tokens,1 FROM history_search_segments").execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    /// 两个 Interaction 有相同命中词；第三个只缺进度，用来验证搜索如实报告索引滞后。
    async fn limitations_contract(fixture: &SearchFixture) -> anyhow::Result<()> {
        match &fixture.backend {
            Backend::Sqlite(pool) => {
                let mut tx = pool.begin_write().await?;
                sqlx::raw_sql("INSERT INTO interaction_observations(id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at,last_event_sequence) VALUES ('current','owner','current','current-run','route','completed',1000,1000,1),('past','owner','past','past-run','route','completed',1000,1000,1),('lag','owner','lag','lag-run','route','completed',1000,1000,1); INSERT INTO inference_run_observations(id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at,client_output_committed) VALUES ('current-run','current','responses','route','completed',false,1000,1000,true),('past-run','past','responses','route','completed',false,1000,1000,true),('lag-run','lag','responses','route','completed',false,1000,1000,true); UPDATE interaction_observations SET project_id='shared-project' WHERE principal='owner'").execute(&mut *tx).await?;
                for (id, event) in [("current", 1_i64), ("past", 2_i64)] {
                    let segment: i64 = sqlx::query_scalar("INSERT INTO history_search_segments(interaction_id,principal,root_id,event_sequence,segment_ordinal,role_weight,occurred_at,byte_start,byte_end) VALUES ($1,'owner',$1,$2,0,3,1000,0,6) RETURNING id")
                        .bind(id).bind(event).fetch_one(&mut *tx).await?;
                    sqlx::query("INSERT INTO history_search_segments_fts(rowid,tokens) VALUES ($1,'needle')").bind(segment).execute(&mut *tx).await?;
                }
                sqlx::query("INSERT INTO history_search_progress(interaction_id,last_event_sequence,indexed_terminal) VALUES ('current',1,1),('past',1,1)").execute(&mut *tx).await?;
                tx.commit().await?;
            }
            Backend::Postgres(isolated) => {
                seed_postgres(isolated, "INSERT INTO seeds VALUES ('current',1,3,1000,'needle:1'),('past',2,3,1000,'needle:1'),('lag',3,3,1000,NULL)").await?;
            }
        }
        let query = parse_query("needle").unwrap();
        let page = search(
            &fixture.observation,
            "shared-project",
            0,
            SearchScope::Root,
            &query,
            None,
            &["current"],
        )
        .await?;
        assert_eq!(
            page.interactions
                .iter()
                .map(|hit| hit.id.as_str())
                .collect::<Vec<_>>(),
            ["past"]
        );
        assert_eq!(
            page.unindexed, 1,
            "the issuing Interaction is fully indexed, only lag is pending"
        );
        assert!(page.truncated_terms.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_search_reports_index_lag_and_excludes_issuing_interaction() -> anyhow::Result<()>
    {
        let fixture = SearchFixture::sqlite().await?;
        limitations_contract(&fixture).await?;
        fixture.close().await
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn postgres_search_reports_index_lag_and_excludes_issuing_interaction()
    -> anyhow::Result<()> {
        let fixture = SearchFixture::postgres().await?;
        limitations_contract(&fixture).await?;
        fixture.close().await
    }

    /// 词项候选上限只计入当前项目 在回看时限内、可列出的 Interaction：过期与 MCP 根
    /// Interaction 命中且得分最高，也不能占用上限或出现在结果中。`broad` 命中 2,001 个可列出的
    /// Interaction，超过上限；`edge` 恰好命中 2,000 个，不算过宽。
    async fn candidate_cap_contract(fixture: &SearchFixture) -> anyhow::Result<()> {
        match &fixture.backend {
            Backend::Sqlite(pool) => {
                let mut tx = pool.begin_write().await?;
                sqlx::raw_sql("WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x<2001) INSERT INTO interaction_observations(id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at,last_event_sequence) SELECT 'i'||x,'owner','i'||x,'r'||x,'route','completed',1000,1000+x,1 FROM n; WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x<2001) INSERT INTO inference_run_observations(id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at,client_output_committed) SELECT 'r'||x,'i'||x,'responses','route','completed',false,1000,1000+x,true FROM n; INSERT INTO interaction_observations(id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at,last_event_sequence) VALUES ('expired','owner','expired','expired-run','route','completed',800,800,1),('mcp','owner','mcp','mcp-run','route','completed',5000,5000,1); INSERT INTO inference_run_observations(id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at,client_output_committed) VALUES ('expired-run','expired','responses','route','completed',false,800,800,true),('mcp-run','mcp','mcp','route','completed',false,5000,5000,true); UPDATE interaction_observations SET project_id='shared-project' WHERE principal='owner'").execute(&mut *tx).await?;
                sqlx::raw_sql("WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x<2001) INSERT INTO history_search_segments(interaction_id,principal,root_id,event_sequence,segment_ordinal,role_weight,occurred_at,byte_start,byte_end) SELECT 'i'||x,'owner','i'||x,x,0,1,1000+x,0,10 FROM n; INSERT INTO history_search_segments(interaction_id,principal,root_id,event_sequence,segment_ordinal,role_weight,occurred_at,byte_start,byte_end) VALUES ('expired','owner','expired',3001,0,3,800,0,10),('mcp','owner','mcp',3002,0,3,5000,0,10); INSERT INTO history_search_segments_fts(rowid,tokens) SELECT id,CASE WHEN event_sequence=2001 THEN 'broad' ELSE 'broad edge' END FROM history_search_segments").execute(&mut *tx).await?;
                tx.commit().await?;
            }
            Backend::Postgres(isolated) => {
                seed_postgres(isolated, "INSERT INTO seeds SELECT 'i'||x,x,1,1000+x,CASE WHEN x=2001 THEN 'broad:1'::tsvector ELSE 'broad:1 edge:2'::tsvector END FROM generate_series(1,2001) x; INSERT INTO seeds VALUES ('expired',3001,3,800,'broad:1 edge:2'),('mcp',3002,3,5000,'broad:1 edge:2')").await?;
            }
        }
        // 词项按用户原文回显（大小写、全角不归一化）。
        let query = parse_query("ＢＲＯＡＤ edge").unwrap();
        let page = search(
            &fixture.observation,
            "shared-project",
            900,
            SearchScope::Root,
            &query,
            None,
            &[],
        )
        .await?;
        assert_eq!(page.truncated_terms, ["ＢＲＯＡＤ"]);
        // `broad` 保留最近的 2,000 个（i2..i2001），与 `edge` 的交集按最近命中倒序分页。
        assert_eq!(
            page.interactions
                .iter()
                .map(|hit| hit.id.as_str())
                .collect::<Vec<_>>(),
            (1991..=2000)
                .rev()
                .map(|x| format!("i{x}"))
                .collect::<Vec<_>>()
        );
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_term_cap_counts_only_listable_interactions() -> anyhow::Result<()> {
        let fixture = SearchFixture::sqlite().await?;
        candidate_cap_contract(&fixture).await?;
        fixture.close().await
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn postgres_term_cap_counts_only_listable_interactions() -> anyhow::Result<()> {
        let fixture = SearchFixture::postgres().await?;
        candidate_cap_contract(&fixture).await?;
        fixture.close().await
    }
}

#[tokio::test]
#[ignore = "requires private PostgreSQL 18 cluster"]
async fn pg18_search_filters_project_and_reads_segments() -> anyhow::Result<()> {
    use crate::pg18::{
        events::{Event, Payload, Source},
        observations::ObservationTx,
    };
    let (_cluster, db) = crate::test_db::pg18().await?;
    let pool = PgPool::from_native(db.pool().primary().clone());
    let now = chrono::Utc::now();
    // 先分配一个更早的事务号，复现已提交事件仍被全库 xmin 挡住的窗口。
    let mut blocker = pool.begin().await?;
    sqlx::query("SELECT pg_current_xact_id()")
        .execute(&mut *blocker)
        .await?;
    let mut tx = ObservationTx::begin(db.pool()).await?;
    let interaction = tx
        .interaction("i", "principal", "i", "run", "route", now)
        .await?;
    let run = tx
        .run(&interaction, "run", "http", "route", now, false)
        .await?;
    let seq = tx
        .append(
            Source::Run(&run),
            Event {
                occurred_at: now,
                kind: "user_input_recorded",
                attrs: Some(Payload::Plain(br#"{"text":"alpha beta gamma"}"#)),
                item: None,
                contents: &[],
            },
        )
        .await?;
    tx.commit().await?;
    sqlx::query("UPDATE interaction_observations SET project_id='project' WHERE id='i'")
        .execute(&pool)
        .await?;
    let query = parse_query("alpha beta").map_err(anyhow::Error::msg)?;
    let since = now.timestamp_millis() - 1;
    super::index::index_postgres(&pool, "i").await?;
    assert!(
        postgres_term_hits(&pool, "project", since, SearchScope::Root, &query.terms[0])
            .await?
            .is_empty()
    );
    blocker.rollback().await?;

    // 与 PG18 消费端相同的安全水位；等待前置条件，不重试索引或查询断言。
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !sqlx::query_scalar::<_, bool>(
            "SELECT commit_xid < pg_snapshot_xmin(pg_current_snapshot()) FROM observation_events WHERE partition_day=$1 AND sequence=$2",
        )
        .bind(now.date_naive())
        .bind(seq)
        .fetch_one(&pool)
        .await?
        {
            tokio::task::yield_now().await;
        }
        Ok::<_, sqlx::Error>(())
    }).await??;
    super::index::index_postgres(&pool, "i").await?;
    let hits =
        postgres_term_hits(&pool, "project", since, SearchScope::Root, &query.terms[0]).await?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].interaction_id, "i");
    for scope in [SearchScope::Chain("i"), SearchScope::Interaction("i", "i")] {
        let hits = postgres_term_hits(&pool, "project", since, scope, &query.terms[0]).await?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].interaction_id, "i");
        assert!(
            postgres_term_hits(&pool, "other", since, scope, &query.terms[0])
                .await?
                .is_empty()
        );
    }
    assert!(
        postgres_term_hits(&pool, "other", since, SearchScope::Root, &query.terms[0])
            .await?
            .is_empty()
    );
    let segments = postgres_segments(
        &pool,
        "project",
        since,
        SearchScope::Root,
        &query,
        &["i".into()],
    )
    .await?;
    assert_eq!(segments.len(), 1);
    assert_eq!(segments[0].0.event_sequence, seq);
    assert_eq!(segments[0].1, [0, 1]);

    // 一批只读一段：首批只有不可见的 principal，次批同时间戳，最早一段权重最高。
    sqlx::query("INSERT INTO history_search_segments
        (partition_day,interaction_id,principal,root_id,event_sequence,segment_ordinal,role_weight,occurred_at,byte_start,byte_end,tokens)
        SELECT partition_day,interaction_id,CASE WHEN n=1 THEN 'other' ELSE principal END,root_id,event_sequence,
               100+n,n,occurred_at + (CASE WHEN n=1 THEN 1 WHEN n=4 THEN -1 ELSE 0 END)*interval '1 microsecond',
               byte_start,byte_end,tokens FROM history_search_segments CROSS JOIN generate_series(1,4) n WHERE interaction_id='i'")
        .execute(&pool).await?;
    let rolled = recent_term_hits(&pool, "project", since, &query.terms[0], 1).await?;
    assert_eq!(rolled.len(), 1);
    assert_eq!(rolled[0].interaction_id, "i");
    assert_eq!(rolled[0].weight, 4);
    assert_eq!(rolled[0].latest_hit_at, hits[0].latest_hit_at);
    assert!(
        recent_term_hits(&pool, "other", since, &query.terms[0], 1)
            .await?
            .is_empty()
    );
    // 主键只在分区内唯一。跨日重名时必须合并可见成员权重，不能只按最新命中的分区回查。
    sqlx::raw_sql("INSERT INTO interaction_observations
        (partition_day,id,principal,root_id,root_run_id,first_route_id,project_id,status,started_at,last_active_at)
        SELECT partition_day-1,id,principal,root_id,root_run_id,first_route_id,project_id,status,started_at,last_active_at
        FROM interaction_observations WHERE id='i';
        INSERT INTO history_search_interactions(partition_day,interaction_id,principal,root_id,occurred_at)
        SELECT partition_day-1,interaction_id,principal,root_id,occurred_at FROM history_search_interactions WHERE interaction_id='i';
        INSERT INTO history_search_segments
        (partition_day,interaction_id,principal,root_id,event_sequence,segment_ordinal,role_weight,occurred_at,byte_start,byte_end,tokens)
        SELECT partition_day-1,interaction_id,principal,root_id,event_sequence,segment_ordinal,7,occurred_at-interval '1 day',byte_start,byte_end,tokens
        FROM history_search_segments WHERE interaction_id='i' AND segment_ordinal=104")
        .execute(&pool).await?;
    let collision = recent_term_hits(&pool, "project", since, &query.terms[0], 1).await?;
    assert_eq!(collision.len(), 1);
    assert_eq!(collision[0].weight, 7);
    assert_eq!(collision[0].latest_hit_at, hits[0].latest_hit_at);
    for scope in [SearchScope::Chain("i"), SearchScope::Interaction("i", "i")] {
        let scoped = postgres_term_hits(&pool, "project", since, scope, &query.terms[0]).await?;
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].weight, 7);
        assert_eq!(scoped[0].latest_hit_at, hits[0].latest_hit_at);
    }
    db.cleanup().await?;
    Ok(())
}
