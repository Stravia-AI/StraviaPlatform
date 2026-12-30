//! 共享正文存储的后端 SQL。两个后端行为一致；锁协议按计划区分：
//! PostgreSQL 用行锁（复用 `FOR KEY SHARE`，GC `FOR UPDATE SKIP LOCKED`），
//! SQLite 用共享写租约与 `BEGIN IMMEDIATE`。

use super::*;

const CONTENT_BATCH: usize = 512;
/// 单条读取语句的 `IN` 参数上限，低于 SQLite 的绑定参数限制。
const READ_BATCH: usize = 256;
const CONTENT_BYTES: i64 = 8 * 1024 * 1024;

/// Existing reverse references; the journal table is checked separately because older
/// migration stages run content GC before that table exists.
macro_rules! referenced {
    ($c:literal) => {
        concat!(
            "EXISTS(SELECT 1 FROM turn_node_contents r WHERE r.content_id=",
            $c,
            ")",
            " OR EXISTS(SELECT 1 FROM history_marker_contents r WHERE r.content_id=",
            $c,
            ")",
            " OR EXISTS(SELECT 1 FROM observation_event_contents r WHERE r.content_id=",
            $c,
            ")"
        )
    };
}

macro_rules! unreferenced {
    ($c:literal) => {
        concat!("NOT (", referenced!($c), ")")
    };
}

/// 领取候选的列：被引用的候选字节数记 0，不占批次的字节预算。
macro_rules! claim_columns {
    ($size:literal) => {
        concat!(
            "SELECT c.id, c.scope_id, CASE WHEN ",
            referenced!("c.id"),
            " THEN 0 ELSE ",
            $size,
            " END"
        )
    };
}

/// SQLite 写租约外的只读预读：预热历史与 Observation 引用索引页；journal
/// 表在旧迁移阶段可能不存在，因此只在事务内作权威检查。结果不参与任何判断。
pub async fn read_ahead_unreferenced(
    conn: &mut sqlx::SqliteConnection<'_>,
    ids: &[i64],
) -> anyhow::Result<()> {
    for chunk in ids.chunks(400) {
        let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "SELECT COUNT(*) FROM contents c WHERE c.id IN (",
        );
        let mut list = query.separated(",");
        for id in chunk {
            list.push_bind(*id);
        }
        list.push_unseparated(") AND ");
        query.push(unreferenced!("c.id"));
        query.build().fetch_one(&mut *conn).await?;
    }
    Ok(())
}

// SQLite 的参数上限要求拆分 VALUES；PG 绑定列数组，避免按行生成 SQL 与参数。
mod sqlite_bind {
    use super::*;
    type Query = sqlx::QueryBuilder<sqlx::Sqlite>;

    pub(super) fn bind_digests(query: &mut Query, digests: &[ContentDigest]) {
        query.push(" AND digest IN (");
        let mut list = query.separated(",");
        for digest in digests {
            list.push_bind(digest.as_slice());
        }
        list.push_unseparated(")");
    }

    pub(super) fn insert_batch(unique: &[usize], _: &[Content]) -> usize {
        unique.len().min(180)
    }

    pub(super) fn bind_contents(
        query: &mut Query,
        scope_id: i64,
        chunk: &[usize],
        contents: &[Content],
    ) {
        query.push_values(chunk.iter().map(|&i| &contents[i]), |mut row, content| {
            row.push_bind(scope_id)
                .push_bind(content.digest.as_slice())
                .push_bind(i64::from(format_code(content.format)))
                .push_bind(content.raw_len)
                .push_bind(content.bytes.as_ref());
        });
    }
}

mod postgres_bind {
    use super::*;
    type Query = sqlx::QueryBuilder<sqlx::Postgres>;

    pub(super) fn bind_digests(query: &mut Query, digests: &[ContentDigest]) {
        query
            .push(" AND gc_candidate_at IS NULL AND digest=ANY(")
            .push_bind(digests.iter().map(|d| d.as_slice()).collect::<Vec<_>>())
            .push("::bytea[])");
    }

    pub(super) fn insert_batch(unique: &[usize], contents: &[Content]) -> usize {
        // 另限每批正文 8 MiB，单个超大帧独占一批，不让它把其余短正文也拆成单行。
        let mut bytes = 0usize;
        unique
            .iter()
            .take(4096)
            .take_while(|&&i| {
                bytes = bytes.saturating_add(contents[i].bytes.len());
                bytes <= 8 * 1024 * 1024
            })
            .count()
            .max(1)
    }

    pub(super) fn bind_contents(
        query: &mut Query,
        scope_id: i64,
        chunk: &[usize],
        contents: &[Content],
    ) {
        // 顺序来自已按摘要排序的同一迭代器，保持锁序与 RETURNING 映射。
        let (digests, formats, lengths, bodies): (Vec<_>, Vec<_>, Vec<_>, Vec<_>) = chunk
            .iter()
            .map(|&i| {
                let c = &contents[i];
                (
                    c.digest.as_slice(),
                    i16::from(format_code(c.format)),
                    c.raw_len,
                    c.bytes.as_ref(),
                )
            })
            .collect();
        query
            .push("SELECT ")
            .push_bind(scope_id)
            .push(", * FROM unnest(")
            .push_bind(digests)
            .push("::bytea[],")
            .push_bind(formats)
            .push("::smallint[],")
            .push_bind(lengths)
            .push("::bigint[],")
            .push_bind(bodies)
            .push("::bytea[])");
    }
}

macro_rules! backend {
    (
        $module:ident, $bindings:ident,
        $db:ty,
        $conn:ty,
        $key_share:literal,
        $skip_locked:literal,
        $gc:ident
    ) => {
        pub mod $module {
            use super::*;
            use super::$bindings::*;
            const PG: bool = !$key_share.is_empty();

            /// 取得 Principal 的 scope；不存在时插入。调用方持有写事务。
            ///
            /// 已有 scope 一律带 `FOR KEY SHARE`（行锁后端），清理方的 `FOR UPDATE` 领取
            /// 因此不会与写入方交错。插入冲突说明别的事务刚创建了它：回到加锁查询重读，
            /// 而不是裸读；该 scope 若恰好被清理删除，则下一轮重新插入。
            pub async fn resolve_scope(
                connection: &mut $conn,
                principal: &str,
            ) -> anyhow::Result<i64> {
                for _ in 0..4 {
                    let scope: Option<i64> = {
                        let mut query = sqlx::QueryBuilder::<$db>::new(
                            "SELECT id FROM content_scopes WHERE principal = ",
                        );
                        query.push_bind(principal);
                        query.push($key_share);
                        query.build_query_scalar().fetch_optional(&mut *connection).await?
                    };
                    if let Some(scope) = scope {
                        return Ok(scope);
                    }
                    let inserted = insert_scope(connection, principal).await?;
                    if let Some(scope) = inserted {
                        return Ok(scope);
                    }
                }
                anyhow::bail!("content scope could not be resolved")
            }

            async fn insert_scope(
                connection: &mut $conn,
                principal: &str,
            ) -> anyhow::Result<Option<i64>> {
                let mut query = sqlx::QueryBuilder::<$db>::new(
                    "INSERT INTO content_scopes(principal) VALUES(",
                );
                query.push_bind(principal);
                query.push(") ON CONFLICT(principal) DO NOTHING RETURNING id");
                Ok(query.build_query_scalar().fetch_optional(&mut *connection).await?)
            }

            /// 只读的 scope 查询。
            pub async fn scope_id(
                connection: &mut $conn,
                principal: &str,
            ) -> anyhow::Result<Option<i64>> {
                let mut query =
                    sqlx::QueryBuilder::<$db>::new("SELECT id FROM content_scopes WHERE principal = ");
                query.push_bind(principal);
                query
                    .build_query_scalar()
                    .fetch_optional(&mut *connection)
                    .await
                    .map_err(anyhow::Error::from)
            }

            /// 存在性探查。没有调用方事务锁时只是提示；`lock` 在行锁后端加共享锁。
            pub async fn lookup(
                connection: &mut $conn,
                scope: LookupScope<'_>,
                contents: &[Content],
                lock: bool,
            ) -> anyhow::Result<Vec<Option<i64>>> {
                let mut ids = vec![None; contents.len()];
                if contents.is_empty() {
                    return Ok(ids);
                }
                let positions = DigestPositions::new(contents);
                let mut digests: Vec<ContentDigest> = positions.digests().collect();
                digests.sort_unstable();
                lookup_sorted(connection, scope, &digests, lock, &positions, &mut ids).await?;
                Ok(ids)
            }

            pub use super::$gc::*;

            async fn lookup_sorted(
                connection: &mut $conn,
                scope: LookupScope<'_>,
                digests: &[ContentDigest],
                lock: bool,
                positions: &DigestPositions,
                ids: &mut [Option<i64>],
            ) -> anyhow::Result<()> {
                for chunk in digests.chunks(400) {
                    let mut query = sqlx::QueryBuilder::<$db>::new(
                        "SELECT id, digest FROM contents WHERE scope_id = ",
                    );
                    match scope {
                        LookupScope::Id(id) => {
                            query.push_bind(id);
                        }
                        LookupScope::Principal(principal) => {
                            query.push("(SELECT id FROM content_scopes WHERE principal = ")
                                .push_bind(principal)
                                .push(")");
                        }
                    }
                    bind_digests(&mut query, chunk);
                    // 并发提交按固定摘要顺序取锁。
                    query.push(" ORDER BY digest");
                    if lock {
                        query.push($key_share);
                    }
                    let rows: Vec<(i64, Vec<u8>)> =
                        query.build_query_as().fetch_all(&mut *connection).await?;
                    for (id, digest) in rows {
                        positions.observe(ids, &digest, id)?;
                    }
                }
                Ok(())
            }

            /// 按 Principal 登记正文。调用方持有写事务；返回与输入同序的 ID，
            /// 成功后释放正文缓冲。作用域竞争、编码或 SQL 错误交给调用方回滚。
            pub(crate) async fn intern_principal(
                connection: &mut $conn,
                principal: &str,
                contents: &mut [Content],
            ) -> anyhow::Result<Vec<i64>> {
                intern_scoped(connection, LookupScope::Principal(principal), contents).await
            }

            /// 事务内权威查找加缺失行插入。调用方已锁定 scope；按输入位置返回 ID。
            /// 成功后释放正文缓冲；编码、SQL 或有界竞争重试失败时由调用方回滚。
            pub async fn intern(
                connection: &mut $conn,
                scope_id: i64,
                contents: &mut [Content],
            ) -> anyhow::Result<Vec<i64>> {
                intern_scoped(connection, LookupScope::Id(scope_id), contents).await
            }

            // 已有 scope 和第一批正文只走一次往返。先锁 scope 再锁正文；不能给
            // LEFT JOIN 的可空侧直接加行锁，也不能把空 scope 与未命中正文混淆。
            async fn lookup_principal(
                connection: &mut $conn,
                principal: &str,
                digests: &[ContentDigest],
                positions: &DigestPositions,
                ids: &mut [Option<i64>],
            ) -> anyhow::Result<Option<i64>> {
                let mut query = sqlx::QueryBuilder::<$db>::new("");
                if $key_share.is_empty() {
                    // SQLite 已持有写租约，不需要为行锁物化中间结果。
                    query.push("SELECT s.id, c.id, c.digest FROM content_scopes s LEFT JOIN contents c ON c.scope_id = s.id");
                    bind_digests(&mut query, digests);
                    query.push(" WHERE s.principal = ").push_bind(principal);
                } else {
                    query.push("WITH locked_scope AS (SELECT id FROM content_scopes WHERE principal = ");
                    query.push_bind(principal).push($key_share);
                    query.push("), hits AS (SELECT id, digest FROM contents WHERE scope_id = (SELECT id FROM locked_scope)");
                    bind_digests(&mut query, digests);
                    query.push(" ORDER BY digest").push($key_share);
                    query.push(") SELECT s.id, h.id, h.digest FROM locked_scope s LEFT JOIN hits h ON true");
                }
                let rows: Vec<(i64, Option<i64>, Option<Vec<u8>>)> =
                    query.build_query_as().fetch_all(&mut *connection).await?;
                let scope = rows.first().map(|row| row.0);
                for (_, id, digest) in rows {
                    if let Some(id) = id {
                        positions.observe(ids, &digest.context("missing content digest")?, id)?;
                    }
                }
                Ok(scope)
            }

            async fn intern_scoped(
                connection: &mut $conn,
                scope: LookupScope<'_>,
                contents: &mut [Content],
            ) -> anyhow::Result<Vec<i64>> {
                if contents.is_empty() {
                    return Ok(Vec::new());
                }
                let positions = DigestPositions::new(contents);
                let mut ids = vec![None; contents.len()];
                let mut digests: Vec<_> = positions.digests().collect();
                digests.sort_unstable();
                let mut remaining = digests.as_slice();
                let scope_id = match scope {
                    LookupScope::Id(id) => id,
                    LookupScope::Principal(principal) => {
                        let (first, rest) = remaining.split_at(remaining.len().min(400));
                        match lookup_principal(connection, principal, first, &positions, &mut ids).await? {
                            Some(id) => {
                                remaining = rest;
                                id
                            }
                            None => match insert_scope(connection, principal).await? {
                                Some(id) => {
                                    // 本事务刚创建的 scope 不可能已有正文。
                                    remaining = &[];
                                    id
                                }
                                // 其他事务刚创建 scope，重新锁定后查全批。
                                None => resolve_scope(connection, principal).await?,
                            },
                        }
                    }
                };
                let scope = LookupScope::Id(scope_id);
                lookup_sorted(connection, scope, remaining, true, &positions, &mut ids).await?;
                for (content, id) in contents.iter_mut().zip(&ids) {
                    if id.is_some() {
                        content.release();
                    }
                }
                if ids.iter().all(Option::is_some) {
                    return Ok(ids.into_iter().map(|id| id.expect("all ids resolved")).collect());
                }
                prepare_missing(contents, &ids).await?;
                // 复用首次查询的去重、排序结果；只将每个缺失摘要的一个代表交给插入。
                let mut unique: Vec<_> = digests.iter().map(|key| positions.first[key])
                    .filter(|&index| ids[index].is_none()).collect();
                // 有界重试只覆盖「冲突后重读，行已被 GC 删除」；不是外键错误重试。
                for _ in 0..4 {
                    let mut pending = unique.as_slice();
                    while !pending.is_empty() {
                        let (chunk, rest) = pending.split_at(insert_batch(pending, contents));
                        pending = rest;
                        for index in chunk {
                            ensure!(
                                contents[*index].encoded && !contents[*index].bytes.is_empty(),
                                "missing prepared content"
                            );
                        }
                        let mut query = sqlx::QueryBuilder::<$db>::new(
                            "INSERT INTO contents (scope_id, digest, format, raw_len, body) ",
                        );
                        bind_contents(&mut query, scope_id, chunk, contents);
                        query.push(if PG {
                            " ON CONFLICT (scope_id, digest) DO UPDATE SET gc_candidate_at=NULL, gc_mark_xid=NULL \
                              WHERE contents.gc_candidate_at IS NOT NULL AND contents.storage_kind=0 RETURNING id, digest"
                        } else {
                            " ON CONFLICT (scope_id, digest) DO NOTHING RETURNING id, digest"
                        });
                        let inserted: Vec<(i64, Vec<u8>)> = query
                            .build_query_as()
                            .fetch_all(&mut *connection)
                            .await?;
                        for (id, digest) in inserted {
                            positions.observe(&mut ids, &digest, id)?;
                        }
                    }
                    unique.retain(|&index| ids[index].is_none());
                    if unique.is_empty() {
                        break;
                    }
                    // 新语句快照下按同一顺序加锁；若已被删除，下一轮重新插入。
                    digests.clear();
                    digests.extend(unique.iter().map(|&index| contents[index].digest));
                    lookup_sorted(connection, scope, &digests, true, &positions, &mut ids).await?;
                    unique.retain(|&index| ids[index].is_none());
                    if unique.is_empty() {
                        break;
                    }
                }
                let ids = ids
                    .into_iter()
                    .map(|id| id.context("missing content"))
                    .collect::<anyhow::Result<Vec<_>>>()?;
                for content in contents.iter_mut() {
                    content.release();
                }
                Ok(ids)
            }

            /// 批量读取同一 scope 内的正文并逐条校验身份与长度。
            pub async fn read(
                connection: &mut $conn,
                scope_id: i64,
                ids: &[i64],
            ) -> anyhow::Result<Vec<Body>> {
                read_filtered(connection, Some(scope_id), ids, None).await
            }

            /// Read only rows with a visible observation reference in the same SQL
            /// statement as the body, so an ID cannot be reused between authorization
            /// and retrieval.
            pub async fn read_observation_visible(
                connection: &mut $conn,
                ids: &[i64],
                project_id: Option<&str>,
            ) -> anyhow::Result<Vec<Body>> {
                read_filtered(connection, None, ids, project_id).await
            }

            // 历史逐轮增长时避免为每一种长度缓存一份预编译语句。
            // 小批原样绑定；正向 IN 补 NULL 不会产生额外命中，最多多绑 7 项。
            fn bind_read_ids(query: &mut sqlx::QueryBuilder<$db>, ids: &[i64]) {
                let mut list = query.separated(",");
                for id in ids {
                    list.push_bind(*id);
                }
                if ids.len() > 8 {
                    for _ in ids.len()..ids.len().next_multiple_of(8) {
                        list.push_bind(None::<i64>);
                    }
                }
                list.push_unseparated(")");
            }

            /// 内容的原始字节数（`id → raw_len`）；只读元数据列，不读取也不解码正文。
            /// 列表摘要只需要长度，缺失的 id 不出现在结果里，由调用方判定为悬空引用。
            pub async fn lengths(
                connection: &mut $conn,
                ids: &[i64],
            ) -> anyhow::Result<HashMap<i64, i64>> {
                let mut lengths = HashMap::with_capacity(ids.len());
                for chunk in ids.chunks(READ_BATCH) {
                    let mut query =
                        sqlx::QueryBuilder::<$db>::new("SELECT id, raw_len FROM contents WHERE id IN (");
                    bind_read_ids(&mut query, chunk);
                    let rows: Vec<(i64, i64)> =
                        query.build_query_as().fetch_all(&mut *connection).await?;
                    lengths.extend(rows);
                }
                Ok(lengths)
            }

            async fn read_filtered(
                connection: &mut $conn,
                scope_id: Option<i64>,
                ids: &[i64],
                project_id: Option<&str>,
            ) -> anyhow::Result<Vec<Body>> {
                let mut sorted;
                let unique = if ids.windows(2).all(|pair| pair[0] < pair[1]) {
                    ids
                } else {
                    sorted = ids.to_vec();
                    sorted.sort_unstable();
                    sorted.dedup();
                    &sorted
                };
                let mut bodies = Vec::with_capacity(unique.len());
                for chunk in unique.chunks(READ_BATCH) {
                    for row in read_encoded_filtered(connection, scope_id, chunk, project_id).await? {
                        bodies.push(super::super::decode_body(row)?);
                    }
                }
                Ok(bodies)
            }

            /// 仅供启动迁移：单连接读取有界的一批编码行，CPU 校验由调用方在
            /// blocking worker 上使用 `decode_body` 完成，不能直接暴露为正文。
            pub async fn read_upgrade_encoded(
                connection: &mut $conn,
                scope_id: i64,
                ids: &[i64],
            ) -> anyhow::Result<Vec<super::super::EncodedBody>> {
                ensure!(ids.len() <= READ_BATCH, "upgrade content batch too large");
                if ids.is_empty() {
                    return Ok(Vec::new());
                }
                read_encoded_filtered(connection, Some(scope_id), ids, None).await
            }

            async fn read_encoded_filtered(
                connection: &mut $conn,
                scope_id: Option<i64>,
                ids: &[i64],
                project_id: Option<&str>,
            ) -> anyhow::Result<Vec<super::super::EncodedBody>> {
                let mut query = sqlx::QueryBuilder::<$db>::new(
                    "SELECT id, digest, CAST(format AS BIGINT), raw_len, body FROM contents WHERE id IN (",
                );
                bind_read_ids(&mut query, ids);
                if let Some(scope_id) = scope_id {
                    query.push(" AND scope_id = ").push_bind(scope_id);
                } else {
                    query.push(" AND EXISTS(SELECT 1 FROM observation_event_contents ec JOIN observation_events e ON e.sequence=ec.sequence");
                    if PG { query.push(" AND e.partition_day=ec.partition_day"); }
                    if let Some(project) = project_id {
                        query.push(" JOIN interaction_observations i ON i.id=e.interaction_id");
                        if PG { query.push(" AND i.partition_day=e.partition_day"); }
                        query.push(" WHERE ec.content_id=contents.id AND i.project_id=").push_bind(project).push(")");
                    } else {
                        query.push(" WHERE ec.content_id=contents.id AND e.interaction_id IS NOT NULL)");
                    }
                }
                query.push(" ORDER BY id");
                Ok(query.build_query_as().fetch_all(&mut *connection).await?)
            }


            /// 删除既无节点、也无正文的 scope。
            ///
            /// 行锁后端先以 `FOR UPDATE SKIP LOCKED` 领取：写入方持有的 `FOR KEY SHARE`
            /// 会让对应 scope 被跳过（留给之后的回收），因此不会撞上外键错误；领取之后
            /// 的删除语句使用新快照重检节点与正文。
            pub async fn prune_scopes(
                connection: &mut $conn,
                scopes: &[i64],
            ) -> anyhow::Result<()> {
                if scopes.is_empty() {
                    return Ok(());
                }
                let mut unique: Vec<i64> = scopes.to_vec();
                unique.sort_unstable();
                unique.dedup();
                for chunk in unique.chunks(400) {
                    let claimed: Vec<i64> = if $skip_locked.is_empty() {
                        chunk.to_vec()
                    } else {
                        let mut claim = sqlx::QueryBuilder::<$db>::new(
                            "SELECT id FROM content_scopes WHERE id IN (",
                        );
                        let mut list = claim.separated(",");
                        for scope in chunk {
                            list.push_bind(*scope);
                        }
                        list.push_unseparated(") ORDER BY id");
                        claim.push($skip_locked);
                        claim.build_query_scalar().fetch_all(&mut *connection).await?
                    };
                    if claimed.is_empty() {
                        continue;
                    }
                    let mut query = sqlx::QueryBuilder::<$db>::new(
                        "DELETE FROM content_scopes WHERE id IN (",
                    );
                    let mut list = query.separated(",");
                    for scope in &claimed {
                        list.push_bind(*scope);
                    }
                    list.push_unseparated(")");
                    query.push(
                        " AND NOT EXISTS(SELECT 1 FROM turn_nodes n WHERE n.scope_id=content_scopes.id) \
                         AND NOT EXISTS(SELECT 1 FROM contents c WHERE c.scope_id=content_scopes.id)",
                    );
                    query.build().execute(&mut *connection).await?;
                }
                Ok(())
            }

        }
    };
}

mod sqlite_gc {
    use super::*;
    const JOURNAL_EXISTS: &str = "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='vendor_atomic_journal_nodes')";

    pub async fn enqueue_unreferenced(
        connection: &mut sqlx::SqliteConnection<'_>,
        ids: &[i64],
    ) -> anyhow::Result<u64> {
        if ids.is_empty() {
            return Ok(0);
        }
        let journal_exists: bool = sqlx::query_scalar(JOURNAL_EXISTS)
            .fetch_one(&mut *connection)
            .await?;
        let mut unique = ids.to_vec();
        unique.sort_unstable();
        unique.dedup();
        let mut enqueued = 0;
        for chunk in unique.chunks(400) {
            let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "INSERT INTO content_gc(content_id) SELECT c.id FROM contents c WHERE c.id IN (",
            );
            let mut list = query.separated(",");
            for id in chunk {
                list.push_bind(*id);
            }
            list.push_unseparated(") AND ");
            query.push(unreferenced!("c.id"));
            if journal_exists {
                query.push(" AND NOT EXISTS(SELECT 1 FROM vendor_atomic_journal_nodes r WHERE r.content_id=c.id)");
            }
            query.push(" ON CONFLICT(content_id) DO NOTHING");
            enqueued += query
                .build()
                .execute(&mut *connection)
                .await?
                .rows_affected();
        }
        Ok(enqueued)
    }

    /// 内容回收：循环领取一批、提交、释放写协调，直到队列排空。每批至多
    /// [`CONTENT_BATCH`] 行或 [`CONTENT_BYTES`] 字节（ADR-0076），因此单次事务与
    /// 写租约占用都有界；ADR-0076 要求批次之间让出写协调。
    pub async fn sweep(pool: &SqlitePool) -> anyhow::Result<u64> {
        let mut removed = 0u64;
        loop {
            let mut transaction = pool.begin_write().await?;
            let journal_exists: bool = sqlx::query_scalar(JOURNAL_EXISTS)
                .fetch_one(&mut *transaction)
                .await?;
            let claim_sql = sqlx::AssertSqlSafe(format!(
                "WITH candidates AS MATERIALIZED (SELECT content_id FROM content_gc ORDER BY content_id LIMIT {CONTENT_BATCH}) {} FROM candidates g JOIN contents c ON c.id=g.content_id ORDER BY c.id",
                claim_columns!("length(c.body)")
            ));
            let rows: Vec<(i64, i64, i64)> = sqlx::query_as(claim_sql)
                .fetch_all(&mut *transaction)
                .await?;
            if rows.is_empty() {
                transaction.commit().await?;
                return Ok(removed);
            }
            let mut selected = Vec::with_capacity(rows.len());
            let mut bytes = 0i64;
            for row in rows {
                if !selected.is_empty() && bytes.saturating_add(row.2) > CONTENT_BYTES {
                    break;
                }
                bytes = bytes.saturating_add(row.2);
                selected.push(row);
            }
            let mut delete =
                sqlx::QueryBuilder::<sqlx::Sqlite>::new("DELETE FROM contents WHERE id IN (");
            let mut list = delete.separated(",");
            for row in &selected {
                list.push_bind(row.0);
            }
            list.push_unseparated(")");
            delete.push(" AND ");
            delete.push(unreferenced!("contents.id"));
            if journal_exists {
                delete.push(" AND NOT EXISTS(SELECT 1 FROM vendor_atomic_journal_nodes r WHERE r.content_id=contents.id)");
            }
            removed += delete
                .build()
                .execute(&mut *transaction)
                .await?
                .rows_affected();
            // 仍被引用的候选只移出队列；最后一条引用删除时会再次入队。
            let mut queue = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "DELETE FROM content_gc WHERE content_id IN (",
            );
            let mut list = queue.separated(",");
            for row in &selected {
                list.push_bind(row.0);
            }
            list.push_unseparated(")");
            queue.build().execute(&mut *transaction).await?;
            let scopes: Vec<i64> = selected.iter().map(|row| row.1).collect();
            super::sqlite::prune_scopes(&mut transaction, &scopes).await?;
            transaction.commit().await?;
        }
    }
}

backend!(
    sqlite,
    sqlite_bind,
    sqlx::Sqlite,
    sqlx::SqliteConnection<'_>,
    "",
    "",
    sqlite_gc
);
backend!(
    postgres,
    postgres_bind,
    sqlx::Postgres,
    sqlx::PgConnection<'_>,
    " FOR KEY SHARE",
    " FOR UPDATE SKIP LOCKED",
    postgres_gc
);

pub(crate) mod postgres_gc {
    use super::*;
    use sqlx::PgConnection;
    use std::collections::HashSet;

    // pg_snapshot_xmin 是集群水位，即使独立测试库也会受其他库的在途事务影响。
    // 单轮排空断言先等夹具正文成为老行；不重试 GC，也不改变产品水位。
    #[cfg(any(test, feature = "test-support"))]
    pub async fn wait_for_fixture_watermark(pool: &PgPool) -> anyhow::Result<()> {
        let latest: Option<String> =
            sqlx::query_scalar("SELECT max(created_xid)::text FROM contents")
                .fetch_one(pool)
                .await?;
        let Some(latest) = latest else {
            return Ok(());
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while !sqlx::query_scalar::<_, bool>(
                "SELECT pg_snapshot_xmin(pg_current_snapshot()) > $1::text::xid8",
            )
            .bind(&latest)
            .fetch_one(pool)
            .await?
            {
                tokio::task::yield_now().await;
            }
            Ok::<_, sqlx::Error>(())
        })
        .await
        .context("fixture contents still above GC watermark")??;
        Ok(())
    }

    #[derive(Default)]
    pub struct SweepStats {
        pub deleted: usize,
        pub referenced: usize,
        pub blocked: usize,
        pub external_keys: Vec<String>,
    }

    // 不能 DO NOTHING：删除方必须产生新行版本，否则旧快照的 GC 会吃掉并发入队。
    pub const DIRTY_SCOPES: &str = "INSERT INTO content_gc_dirty_scopes(scope_id)
        SELECT DISTINCT id FROM unnest($1::bigint[]) t(id) ORDER BY id
        ON CONFLICT(scope_id) DO UPDATE SET marked_at=clock_timestamp()";

    pub async fn enqueue_unreferenced(
        conn: &mut PgConnection<'_>,
        ids: &[i64],
    ) -> anyhow::Result<u64> {
        if ids.is_empty() {
            return Ok(0);
        }
        let scopes: Vec<i64> =
            sqlx::query_scalar("SELECT DISTINCT scope_id FROM contents WHERE id=ANY($1)")
                .bind(ids)
                .fetch_all(&mut *conn)
                .await?;
        Ok(sqlx::query(DIRTY_SCOPES)
            .bind(scopes)
            .execute(conn)
            .await?
            .rows_affected())
    }

    // 掉日分区仍产生旧候选；进程也可能在两阶段之间退出。先将到期标记重新交给
    // 脏队列，不沿用丢失了 xmin 的旧结论。并发回收者的旧 CAS 会自然失效。
    async fn recover(pool: &PgPool, scope: i64, limit: usize) -> anyhow::Result<HashSet<i64>> {
        let mut recovered = HashSet::new();
        // 并行扫描可重新标记刚清掉的行；游标保证每个 ID 本轮至多处理一次。
        let mut cursor = i64::MIN;
        while recovered.len() < limit {
            let n = CONTENT_BATCH.min(limit - recovered.len());
            let mut tx = pool.begin_write().await?;
            sqlx::query(DIRTY_SCOPES)
                .bind(vec![scope])
                .execute(&mut *tx)
                .await?;
            let ids: Vec<i64> = sqlx::query_scalar(
                "WITH locked AS (
                SELECT id FROM contents WHERE scope_id=$1 AND id>$3 AND gc_candidate_at<=now()
                ORDER BY id LIMIT $2 FOR UPDATE SKIP LOCKED)
                UPDATE contents c SET gc_candidate_at=NULL,gc_mark_xid=NULL FROM locked l
                WHERE c.id=l.id RETURNING c.id",
            )
            .bind(scope)
            .bind(n as i64)
            .bind(cursor)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            if let Some(last) = ids.iter().max() {
                cursor = *last;
            }
            let full = ids.len() == n;
            recovered.extend(ids);
            if !full {
                break;
            }
        }
        Ok(recovered)
    }

    pub(crate) struct Snapshot {
        pub(crate) scope: i64,
        generation: String,
        xmin: String,
        pub(crate) suspects: Vec<(i64, i64)>,
        complete: bool,
    }

    pub(crate) async fn snapshot(pool: &PgPool, scope: i64) -> anyhow::Result<Option<Snapshot>> {
        let mut tx = pool
            .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .await?;
        let version: Option<(String, String)> = sqlx::query_as(
            "SELECT xmin::text, pg_snapshot_xmin(pg_current_snapshot())::text
            FROM content_gc_dirty_scopes WHERE scope_id=$1",
        )
        .bind(scope)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((generation, xmin)) = version else {
            tx.commit().await?;
            return Ok(None);
        };
        // 0018 前 observation_event_contents 是权威全集，不能按事件年龄裁剪。
        // 年轻孤儿也必须保留脏标，直到阻挡 xmin 的长事务结束。
        let rows: Vec<(i64, Option<i64>)> = sqlx::query_as(
            "WITH live(id) AS (
            SELECT unnest(content_ids) FROM turn_nodes WHERE scope_id=$1
            UNION ALL SELECT content_id FROM history_marker_contents
            UNION ALL SELECT content_id FROM vendor_atomic_journal_nodes
            UNION ALL SELECT content_id FROM observation_event_contents)
            SELECT c.id, CASE WHEN c.created_xid<$2::text::xid8 THEN coalesce(octet_length(c.body),0)::bigint END
            FROM contents c WHERE c.scope_id=$1 AND c.gc_candidate_at IS NULL
            AND NOT EXISTS (SELECT FROM live WHERE live.id=c.id) ORDER BY c.id",
        )
        .bind(scope).bind(&xmin).fetch_all(&mut *tx).await?;
        tx.commit().await?;
        let n = rows.len();
        let suspects: Vec<_> = rows
            .into_iter()
            .filter_map(|(id, bytes)| bytes.map(|b| (id, b)))
            .collect();
        Ok(Some(Snapshot {
            scope,
            generation,
            xmin,
            complete: suspects.len() == n,
            suspects,
        }))
    }

    pub(crate) struct Mark {
        xid: String,
        pub(crate) ids: Vec<i64>,
    }

    pub(crate) async fn mark(pool: &PgPool, ids: &[i64]) -> anyhow::Result<Mark> {
        let mut tx = pool.begin_write().await?;
        let xid: String = sqlx::query_scalar("SELECT pg_current_xact_id()::text")
            .fetch_one(&mut *tx)
            .await?;
        let ids = sqlx::query_scalar(
            "WITH locked AS (
            SELECT id FROM contents WHERE id=ANY($1) AND gc_candidate_at IS NULL
            ORDER BY id FOR UPDATE SKIP LOCKED)
            UPDATE contents c SET gc_candidate_at=clock_timestamp(),gc_mark_xid=pg_current_xact_id()
            FROM locked l WHERE c.id=l.id RETURNING c.id",
        )
        .bind(ids)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Mark { xid, ids })
    }

    // 每批提交后再用同一个新快照核验。旧正文的创建时间不能代表新引用的时间。
    pub(crate) async fn verify(
        pool: &PgPool,
        s: &Snapshot,
        marks: Vec<Mark>,
        stats: &mut SweepStats,
    ) -> anyhow::Result<()> {
        if marks.is_empty() {
            return Ok(());
        }
        let live: HashSet<i64> = sqlx::query_scalar(
            "SELECT unnest(content_ids) FROM turn_nodes
            WHERE scope_id=$1 AND (created_xid::text)::numeric >= ($2::text)::numeric
            UNION ALL SELECT r.content_id FROM observation_events e JOIN observation_event_contents r
            USING(partition_day,sequence) WHERE e.commit_xid >= $2::text::xid8
            UNION ALL SELECT content_id FROM history_marker_contents
            UNION ALL SELECT content_id FROM vendor_atomic_journal_nodes",
        )
        .bind(s.scope).bind(&s.xmin).fetch_all(pool).await?.into_iter().collect();
        for Mark { xid, ids } in marks {
            let (rescued, doomed): (Vec<_>, Vec<_>) =
                ids.into_iter().partition(|id| live.contains(id));
            if !rescued.is_empty() {
                stats.referenced += sqlx::query(
                    "WITH locked AS (
                    SELECT id FROM contents WHERE id=ANY($1) AND gc_mark_xid=$2::text::xid8
                    ORDER BY id FOR UPDATE SKIP LOCKED)
                    UPDATE contents c SET gc_candidate_at=NULL,gc_mark_xid=NULL FROM locked l
                    WHERE c.id=l.id AND c.gc_mark_xid=$2::text::xid8",
                )
                .bind(rescued)
                .bind(&xid)
                .execute(pool)
                .await?
                .rows_affected() as usize;
            }
            reap(pool, &xid, &doomed, stats).await?;
        }
        Ok(())
    }

    async fn reap(
        pool: &PgPool,
        xid: &str,
        ids: &[i64],
        stats: &mut SweepStats,
    ) -> anyhow::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut tx = pool.begin_write().await?;
        sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
            .execute(&mut *tx)
            .await?;
        // 未知外键仍需隔离并退避；只报告成功提交的外部对象。
        let mut pending = vec![ids];
        while let Some(batch) = pending.pop() {
            let mut sp = tx.begin().await?;
            let rows = sqlx::query_as::<_, (Option<String>, i64)>(
                "WITH doomed AS (
                SELECT id FROM contents WHERE id=ANY($1) AND gc_candidate_at IS NOT NULL
                AND gc_mark_xid=$2::text::xid8 ORDER BY id FOR UPDATE SKIP LOCKED)
                DELETE FROM contents c USING doomed d WHERE c.id=d.id AND c.gc_candidate_at IS NOT NULL
                AND c.gc_mark_xid=$2::text::xid8 RETURNING c.external_key,c.scope_id",
            )
            .bind(batch).bind(xid).fetch_all(&mut *sp).await;
            match rows {
                Ok(rows) => {
                    sp.commit().await?;
                    stats.deleted += rows.len();
                    stats
                        .external_keys
                        .extend(rows.into_iter().filter_map(|r| r.0));
                }
                Err(sqlx::Error::Database(err))
                    if matches!(err.code().as_deref(), Some("23001" | "23503")) =>
                {
                    sp.rollback().await?;
                    if batch.len() > 1 {
                        let (left, right) = batch.split_at(batch.len() / 2);
                        pending.extend([right, left]);
                    } else {
                        sqlx::query("UPDATE contents SET gc_candidate_at=clock_timestamp()+interval '60 seconds',gc_mark_xid=NULL
                            WHERE id=$1 AND gc_mark_xid=$2::text::xid8")
                            .bind(batch[0]).bind(xid).execute(&mut *tx).await?;
                        stats.blocked += 1;
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn collect(pool: &PgPool, mut limit: usize) -> anyhow::Result<SweepStats> {
        let mut stats = SweepStats::default();
        let scopes: Vec<(i64, bool)> = sqlx::query_as(
            "SELECT scope_id,bool_or(recovery) FROM (
            SELECT scope_id,false AS recovery FROM content_gc_dirty_scopes
            UNION ALL SELECT scope_id,true FROM contents WHERE gc_candidate_at<=now()) q
            GROUP BY scope_id ORDER BY scope_id",
        )
        .fetch_all(pool)
        .await?;
        for (scope, recovery) in scopes {
            if limit == 0 {
                break;
            }
            let mut old = if recovery {
                recover(pool, scope, limit).await?
            } else {
                HashSet::new()
            };
            let Some(mut s) = snapshot(pool, scope).await? else {
                continue;
            };
            for (id, _) in &s.suspects {
                old.remove(id);
            }
            stats.referenced += old.len();
            limit = limit.saturating_sub(old.len());
            let mut marks = Vec::new();
            let mut remaining = s.suspects.as_slice();
            while !remaining.is_empty() && limit > 0 {
                let mut bytes = 0;
                let batch: Vec<i64> = remaining
                    .iter()
                    .take(limit.min(CONTENT_BATCH))
                    .take_while(|(_, size)| {
                        let first = bytes == 0;
                        bytes += size;
                        first || bytes <= CONTENT_BYTES
                    })
                    .map(|r| r.0)
                    .collect();
                remaining = &remaining[batch.len()..];
                let m = mark(pool, &batch).await?;
                s.complete &= m.ids.len() == batch.len();
                limit -= m.ids.len();
                if !m.ids.is_empty() {
                    marks.push(m);
                }
            }
            verify(pool, &s, marks, &mut stats).await?;
            if s.complete && remaining.is_empty() {
                let mut tx = pool.begin_write().await?;
                // 若只剩空 scope 而有写者持锁，保留队列；否则写者回滚后将无人再清理它。
                let ack = sqlx::query(
                    "DELETE FROM content_gc_dirty_scopes WHERE scope_id=$1 AND xmin::text=$2
                     AND (EXISTS (SELECT FROM contents WHERE scope_id=$1)
                       OR EXISTS (SELECT FROM turn_nodes WHERE scope_id=$1)
                       OR NOT EXISTS (SELECT FROM content_scopes WHERE id=$1)
                       OR EXISTS (SELECT FROM content_scopes WHERE id=$1 FOR UPDATE SKIP LOCKED))",
                )
                .bind(scope)
                .bind(&s.generation)
                .execute(&mut *tx)
                .await?;
                if ack.rows_affected() > 0 {
                    postgres::prune_scopes(&mut tx, &[scope]).await?;
                }
                tx.commit().await?;
            }
        }
        Ok(stats)
    }

    pub async fn sweep(pool: &PgPool) -> anyhow::Result<u64> {
        Ok(collect(pool, usize::MAX).await?.deleted as u64)
    }
}
