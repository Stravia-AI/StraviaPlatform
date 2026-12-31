mod sqlite_batch;

use super::*;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use content::StoredPayload;
use std::collections::HashMap;

const CHECKPOINT_INTERVAL: i64 = 64;

// 物理检查点不能把逻辑节点合并成一次 Replace：客户端与有效历史可独立
// 替换，且 materialize 和前缀重建需要逐节点看到原始 descriptor。
#[derive(serde::Deserialize)]
struct Checkpoint<T = StoredPayload> {
    ancestors: Vec<CheckpointEntry<T>>,
    head: T,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CheckpointEntry<T> {
    node_pk: i64,
    id: String,
    created_at: i64,
    payload_version: i64,
    descriptor: T,
    count: usize,
}

impl<T> CheckpointEntry<T> {
    fn map<U>(self, f: impl FnOnce(T) -> anyhow::Result<U>) -> anyhow::Result<CheckpointEntry<U>> {
        Ok(CheckpointEntry {
            node_pk: self.node_pk,
            id: self.id,
            created_at: self.created_at,
            payload_version: self.payload_version,
            descriptor: f(self.descriptor)?,
            count: self.count,
        })
    }
}

impl Checkpoint {
    // 版本在共享存储帧内：首行是本节点的紧凑 JSON，随后每行一个祖先。
    const SEGMENT: u8 = 1;

    fn decode(payload: &[u8]) -> anyhow::Result<Self> {
        let raw = crate::storage_codec::decode(payload)?;
        if let Some(segment) = raw.strip_prefix(&[Self::SEGMENT]) {
            let mut lines = segment.split(|b| *b == b'\n');
            let head = lines
                .next()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow::anyhow!("missing checkpoint head"))?;
            let mut ancestors = Vec::new();
            for line in lines {
                anyhow::ensure!(
                    ancestors.len() < CHECKPOINT_INTERVAL as usize - 1,
                    "oversized checkpoint segment"
                );
                let entry: CheckpointEntry<String> = serde_json::from_slice(line)?;
                ancestors.push(entry.map(|s| Ok(StoredPayload::Plain(s.into_bytes())))?);
            }
            return Ok(Self {
                ancestors,
                head: StoredPayload::Plain(head.to_vec()),
            });
        }
        // 0016 全量帧：祖先和头仍是独立存储帧的 Base64。
        let legacy: Checkpoint<String> = serde_json::from_slice(&raw)?;
        let decode = |s: String| Ok(StoredPayload::Encoded(STANDARD.decode(s)?));
        Ok(Self {
            ancestors: legacy
                .ancestors
                .into_iter()
                .map(|entry| entry.map(decode))
                .collect::<anyhow::Result<_>>()?,
            head: decode(legacy.head)?,
        })
    }

    fn pack(
        rows: Vec<StoredAncestorRow>,
        head: Vec<u8>,
        ids: Vec<i64>,
    ) -> anyhow::Result<(Vec<u8>, Vec<i64>)> {
        anyhow::ensure!(
            rows.len() < CHECKPOINT_INTERVAL as usize,
            "oversized checkpoint segment"
        );
        let mut raw = vec![Self::SEGMENT];
        raw.extend_from_slice(&crate::storage_codec::decode(&head)?);
        let mut flat = Vec::new();
        for row in rows {
            let count = row.content_references.0.len();
            flat.extend(row.content_references.0.into_iter().map(|r| r[2]));
            let Some(StoredPayload::Encoded(bytes)) = row.payload.0 else {
                anyhow::bail!("unexpected nested checkpoint");
            };
            let plain = crate::storage_codec::decode(&bytes)?;
            raw.push(b'\n');
            serde_json::to_writer(
                &mut raw,
                &CheckpointEntry {
                    node_pk: row.node_pk,
                    id: row.id,
                    created_at: row.created_at,
                    payload_version: row.payload_version,
                    descriptor: std::str::from_utf8(&plain)?,
                    count,
                },
            )?;
        }
        flat.extend(ids);
        Ok((crate::storage_codec::encode(raw.into())?, flat))
    }
}

#[derive(sqlx::FromRow)]
struct PgAncestor {
    node_pk: i64,
    scope_id: i64,
    parent_pk: Option<i64>,
    parent_id: Option<String>,
    id: String,
    created_at: i64,
    payload_version: i64,
    payload: Vec<u8>,
    content_ids: Vec<i64>,
    is_checkpoint: bool,
    prev_checkpoint_pk: Option<i64>,
    prev_checkpoint_id: Option<String>,
}

fn references(scope: i64, ids: &[i64]) -> Vec<[i64; 3]> {
    ids.iter()
        .enumerate()
        .map(|(i, id)| [scope, i as i64, *id])
        .collect()
}

impl PgAncestor {
    fn expand(self, rows: &mut Vec<StoredAncestorRow>) -> anyhow::Result<()> {
        let mut ids = self.content_ids.as_slice();
        let payload = if self.is_checkpoint && self.parent_pk.is_some() {
            let packed = Checkpoint::decode(&self.payload)?;
            anyhow::ensure!(
                matches!(packed.head, StoredPayload::Plain(_)) == self.prev_checkpoint_pk.is_some(),
                "checkpoint anchor mismatch"
            );
            let mut parent_pk = self.prev_checkpoint_pk;
            let mut parent_id = self.prev_checkpoint_id;
            for entry in packed.ancestors {
                let (local, rest) = ids
                    .split_at_checked(entry.count)
                    .ok_or_else(|| anyhow::anyhow!("truncated checkpoint references"))?;
                ids = rest;
                rows.push(StoredAncestorRow {
                    node_pk: entry.node_pk,
                    scope_id: self.scope_id,
                    content_references: sqlx::types::Json(references(self.scope_id, local)),
                    parent_pk,
                    parent_id,
                    id: entry.id.clone(),
                    created_at: entry.created_at,
                    payload_version: entry.payload_version,
                    payload: AncestorPayload(Some(entry.descriptor)),
                });
                parent_pk = Some(entry.node_pk);
                parent_id = Some(entry.id);
            }
            anyhow::ensure!(
                parent_pk == self.parent_pk && parent_id == self.parent_id,
                "checkpoint parent mismatch"
            );
            packed.head
        } else {
            StoredPayload::Encoded(self.payload)
        };
        rows.push(StoredAncestorRow {
            node_pk: self.node_pk,
            scope_id: self.scope_id,
            content_references: sqlx::types::Json(references(self.scope_id, ids)),
            parent_pk: self.parent_pk,
            parent_id: self.parent_id,
            id: self.id,
            created_at: self.created_at,
            payload_version: self.payload_version,
            payload: AncestorPayload(Some(payload)),
        });
        Ok(())
    }
}

async fn pg_ancestors(
    connection: &mut sqlx::PgConnection<'_>,
    principal: &str,
    kind: TurnNodeKind,
    id: &TurnNodeId,
    known: Option<&[String]>,
) -> Result<Vec<StoredAncestorRow>, TurnUnavailable> {
    let known = known.unwrap_or_default();
    let rows = sqlx::query_as::<_,PgAncestor>(concat!(
        "WITH RECURSIVE ancestors AS (\
         SELECT n.node_pk,n.scope_id,n.kind,CASE WHEN n.is_checkpoint THEN n.prev_checkpoint_pk ELSE n.parent_pk END AS next_pk FROM turn_nodes n \
         JOIN content_scopes s ON s.id=n.scope_id WHERE n.id=$1 AND s.principal=$2 AND n.kind=$3 AND NOT n.deleting \
         UNION SELECT n.node_pk,n.scope_id,n.kind,CASE WHEN n.is_checkpoint THEN n.prev_checkpoint_pk ELSE n.parent_pk END FROM ancestors a \
         JOIN turn_nodes n ON n.node_pk=a.next_pk AND n.scope_id=a.scope_id AND n.kind=a.kind \
         WHERE NOT n.deleting AND NOT (n.id=ANY($4::text[]))) \
         SELECT n.node_pk,n.scope_id,n.parent_pk,n.id,p.id AS parent_id,n.payload_version,n.payload,n.prev_checkpoint_pk,c.id AS prev_checkpoint_id,\
         (extract(epoch FROM n.created_at)*1000)::bigint AS created_at,n.is_checkpoint,",content::reference_projection!(pg18),
        " FROM ancestors a JOIN turn_nodes n USING(node_pk) LEFT JOIN turn_nodes p ON p.node_pk=n.parent_pk LEFT JOIN turn_nodes c ON c.node_pk=n.prev_checkpoint_pk"
    )).bind(id.as_str()).bind(principal).bind(kind.as_str()).bind(known)
        .fetch_all(connection).await.map_err(read_sql("turn_chain.select_ancestors"))?;
    tracing::Span::current().record("node_count", rows.len() as u64);
    let rows_read = rows.len();
    let mut expanded = Vec::with_capacity(rows_read);
    for row in rows {
        row.expand(&mut expanded).map_err(restore_error)?;
    }
    let mut ordered = order_ancestors(expanded, id)?;
    // CTE 看不到检查点中封装的逻辑祖先，展开后仍须遵守请求内已验证前缀。
    if !known.is_empty() && ordered.len() > rows_read {
        let cached: std::collections::HashSet<_> = known.iter().collect();
        if let Some(index) = ordered[..ordered.len() - 1]
            .iter()
            .rposition(|row| cached.contains(&row.id))
        {
            ordered.drain(..=index);
        }
    }
    Ok(ordered)
}

/// 统一保留期由存储持有；读写不按节点到期时间过滤，缓存有效期按头节点
/// `created_at + N` 现算，因此修改 N 后下一次读取立即按新值判断。
#[derive(Clone)]
pub struct SqlTurnChainStore {
    pub(super) backend: Backend,
    sqlite_groups: std::sync::Arc<sqlite_batch::Groups>,
    pub(super) retention: crate::history_retention::HistoryRetention,
}

#[derive(Clone)]
pub(super) enum Backend {
    Sqlite(SqlitePool),
    Postgres(PgPool),
}

// 短列表直接使用行值 IN。长列表展开成 OR 容易命中低选择性索引，且每种长度都
// 需要单独规划。按去重后的 (指纹,长度) 驱动点查，避免重复项复制候选。
const PG_PREFIX_BATCH: usize = 16;
type PrefixRows = Vec<(String, i64, i64)>;
type GenerationPrefixBatch = (Vec<ReusablePrefixCandidate>, Vec<ReusablePrefixCandidate>);
type ProjectionQuery = stravia_runtime_contract::turn_chain::ReusablePrefixProjectionQuery;

enum PrefixLookup<'a> {
    Exact(&'a ReusablePrefixQuery),
    Projection(&'a ProjectionQuery),
}

async fn postgres_prefix_batch(
    pool: &PgPool,
    principal: &str,
    kind: TurnNodeKind,
    namespace: &str,
    lookup: PrefixLookup<'_>,
) -> Result<PrefixRows, sqlx::Error> {
    let mut sql = postgres_prefix_pairs(match lookup {
        PrefixLookup::Exact(query) => &query.fingerprints,
        PrefixLookup::Projection(query) => &query.context_fingerprints,
    });
    sql.push("SELECT q.id,q.prefix_item_count,(extract(epoch FROM q.prefix_completed_at)*1000)::bigint FROM (");
    push_postgres_prefix_scan(&mut sql, principal, kind, namespace, lookup);
    sql.push(PG_PREFIX_ORDER);
    sql.build_query_as().fetch_all(pool).await
}

const PG_PREFIX_ORDER: &str =
    ") q ORDER BY q.prefix_item_count DESC,q.prefix_completed_at DESC,q.id DESC";

fn push_prefix_inputs(sql: &mut sqlx::QueryBuilder<sqlx::Postgres>, pairs: &[(String, u32)]) {
    let (hashes, lengths): (Vec<_>, Vec<_>) = pairs
        .iter()
        .map(|(hash, n)| (hash.as_str(), i64::from(*n)))
        .unzip();
    sql.push("(SELECT stravia_prefix_bytes(h),n FROM unnest(")
        .push_bind(hashes)
        .push("::text[],")
        .push_bind(lengths)
        .push("::bigint[]) AS input(h,n))");
}

fn postgres_prefix_pairs(pairs: &[(String, u32)]) -> sqlx::QueryBuilder<sqlx::Postgres> {
    // 普通指纹、投影证明和跨会话查找共享同一批输入，只传输、去重一次。
    let mut sql = sqlx::QueryBuilder::new("WITH pairs AS (SELECT DISTINCT * FROM ");
    push_prefix_inputs(&mut sql, pairs);
    sql.push(" AS p(hash,items)) ");
    sql
}

fn push_postgres_prefix_scan(
    sql: &mut sqlx::QueryBuilder<sqlx::Postgres>,
    principal: &str,
    kind: TurnNodeKind,
    namespace: &str,
    lookup: PrefixLookup<'_>,
) {
    sql.push("SELECT q.*,")
        .push(match lookup {
            PrefixLookup::Exact(_) => "false",
            PrefixLookup::Projection(_) => "true",
        })
        .push(" AS projected FROM pairs u \
        CROSS JOIN LATERAL (SELECT n.id,n.prefix_item_count,n.prefix_completed_at FROM turn_nodes n \
        WHERE n.scope_id=(SELECT id FROM content_scopes WHERE principal=")
        .push_bind(principal).push(") AND n.kind=").push_bind(kind.as_str())
        .push(" AND n.prefix_namespace=").push_bind(namespace)
        .push(" AND n.prefix_item_count=u.items AND NOT n.deleting");
    match lookup {
        PrefixLookup::Projection(query) => {
            sql.push(" AND n.prefix_projection_version=")
                .push_bind(i64::from(query.version))
                .push(" AND n.prefix_controls_fingerprint=stravia_prefix_bytes(")
                .push_bind(&query.controls_fingerprint)
                .push(") AND n.prefix_context_fingerprint=u.hash");
        }
        PrefixLookup::Exact(query) => {
            sql.push(" AND n.prefix_fingerprint=u.hash");
            if let Some(proof) = query
                .projection
                .as_ref()
                .filter(|p| p.version == REUSABLE_PREFIX_PROJECTION_VERSION)
            {
                sql.push(" AND (n.prefix_projection_version IS NULL OR n.prefix_projection_version<>")
                    .push_bind(i64::from(proof.version))
                    .push(" OR n.prefix_controls_fingerprint IS NULL OR n.prefix_context_fingerprint IS NULL OR (n.prefix_controls_fingerprint=stravia_prefix_bytes(")
                    .push_bind(&proof.controls_fingerprint)
                    .push(") AND (n.prefix_context_fingerprint,n.prefix_item_count) IN (SELECT * FROM ");
                if proof.context_fingerprints == query.fingerprints {
                    sql.push("pairs");
                } else {
                    // 同会话查询的主指纹是会话标识，不能当作上下文证明。
                    push_prefix_inputs(sql, &proof.context_fingerprints);
                }
                sql.push(")))");
            }
        }
    }
    // 保留参数化内层扫描；否则规划器可能拉平 JOIN，退回整段命名空间扫描。
    sql.push(" OFFSET 0) q");
}

fn prefix_candidate(
    (id, count, completed_at): (String, i64, i64),
) -> Result<ReusablePrefixCandidate, TurnUnavailable> {
    Ok(ReusablePrefixCandidate {
        node_id: TurnNodeId::new(id),
        item_count: u32::try_from(count).map_err(storage)?,
        completed_at,
    })
}

fn storage(error: impl std::fmt::Display) -> TurnUnavailable {
    TurnUnavailable::Storage(error.to_string())
}

fn read_sql(operation: &'static str) -> impl Fn(sqlx::Error) -> TurnUnavailable {
    move |error| {
        crate::storage::sql::warn_sql_error(operation, &error);
        match error {
            sqlx::Error::Decode(_) | sqlx::Error::ColumnDecode { .. } => {
                TurnUnavailable::Decode(error.to_string())
            }
            _ => storage(error),
        }
    }
}

fn restore_error(error: anyhow::Error) -> TurnUnavailable {
    match error.downcast::<sqlx::Error>() {
        Ok(error) => read_sql("turn_chain.restore")(error),
        Err(error) => error.downcast::<TurnUnavailable>().unwrap_or_else(storage),
    }
}

fn commit_storage(error: impl std::fmt::Display) -> TurnCommitError {
    TurnCommitError::Storage(error.to_string())
}

// 每个依赖批在一条语句内限定 Principal、按固定顺序锁行并登记引用。SQLite
// 已持有 BEGIN IMMEDIATE。新节点的引用已去重，受信依赖可直接核对插入行数。
macro_rules! link_dependencies {
    ($name:ident, $db:ty, $conn:ty, $lock:literal) => {
        async fn $name(
            connection: &mut $conn,
            node_pk: i64,
            principal: &str,
            markers: &[String],
            mappings: &[String],
            compactions: &[String],
        ) -> Result<(), TurnCommitError> {
            for (insert, select, filter, lock, references, required) in [
                (
                    "INSERT INTO turn_node_markers(node_pk,reference) SELECT ",
                    ",reference FROM history_markers WHERE principal=",
                    " AND reference IN (",
                    concat!(" ORDER BY reference", $lock),
                    markers,
                    false,
                ),
                (
                    "INSERT INTO turn_node_redaction_mappings(node_pk,reference) SELECT ",
                    ",reference FROM reversible_redaction_mappings WHERE principal=",
                    " AND reference IN (",
                    concat!(" ORDER BY reference", $lock),
                    mappings,
                    true,
                ),
                (
                    "INSERT INTO turn_node_compactions(node_pk,record_id) SELECT ",
                    ",id FROM native_compactions WHERE principal=",
                    " AND id IN (",
                    concat!(" ORDER BY id", $lock),
                    compactions,
                    true,
                ),
            ] {
                for chunk in references.chunks(400) {
                    let mut query = sqlx::QueryBuilder::<$db>::new(insert);
                    query.push_bind(node_pk).push(select).push_bind(principal);
                    query.push(filter);
                    let mut list = query.separated(",");
                    for reference in chunk {
                        list.push_bind(reference);
                    }
                    list.push_unseparated(")");
                    query.push(lock);
                    let inserted = query
                        .build()
                        .execute(&mut *connection)
                        .await
                        .map_err(commit_storage)?
                        .rows_affected();
                    if required && inserted != chunk.len() as u64 {
                        return Err(TurnCommitError::DependencyUnavailable);
                    }
                }
            }
            Ok(())
        }
    };
}
link_dependencies!(
    link_dependencies_sqlite,
    sqlx::Sqlite,
    sqlx::SqliteConnection<'_>,
    ""
);
link_dependencies!(
    link_dependencies_postgres,
    sqlx::Postgres,
    sqlx::PgConnection<'_>,
    " FOR KEY SHARE"
);

macro_rules! insert_node {
    () => {
        "INSERT INTO turn_nodes(id,scope_id,kind,parent_pk,payload_version,created_at,\
         prefix_namespace,prefix_fingerprint,prefix_item_count,prefix_completed_at,\
         prefix_projection_version,prefix_controls_fingerprint,prefix_context_fingerprint) \
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13) \
         ON CONFLICT(id) DO NOTHING RETURNING node_pk"
    };
}

// 冲突时 RETURNING 为空，不会给旧节点写入载荷或重置其回收状态。
const INSERT_NODE_POSTGRES: &str = "INSERT INTO turn_nodes(id,scope_id,kind,parent_pk,payload_version,created_at,\
    prefix_namespace,prefix_fingerprint,prefix_item_count,prefix_completed_at,\
    prefix_projection_version,prefix_controls_fingerprint,prefix_context_fingerprint,payload,gc_candidate_at,content_ids,is_checkpoint,\
    prev_checkpoint_pk,atomic_checkpoint_principal,atomic_checkpoint_id) \
    VALUES($1,$2,$3,$4,$5,to_timestamp($6::bigint/1000.0),$7,stravia_prefix_bytes($8),$9,to_timestamp($10::bigint/1000.0),$11,stravia_prefix_bytes($12),stravia_prefix_bytes($13),$14,to_timestamp($15::bigint/1000.0),$16,$17,$18,$19,$20) \
    ON CONFLICT(id) DO NOTHING RETURNING node_pk";

macro_rules! live_node {
    (sqlite) => {
        "NOT EXISTS(SELECT 1 FROM turn_node_retention r WHERE r.node_pk=n.node_pk AND r.deleting)"
    };
    (postgres) => {
        "NOT n.deleting"
    };
}
macro_rules! prefix_fn {
    (sqlite) => {
        ""
    };
    (postgres) => {
        "stravia_prefix_bytes"
    };
}

macro_rules! completed_at {
    (sqlite) => {
        "n.prefix_completed_at"
    };
    (postgres) => {
        "(extract(epoch FROM n.prefix_completed_at)*1000)::bigint"
    };
}

fn deadline_from_unix_millis(expires_at: i64, now: i64) -> std::time::Instant {
    let remaining =
        u64::try_from(expires_at.saturating_sub(now.max(chrono::Utc::now().timestamp_millis())))
            .unwrap_or(0);
    std::time::Instant::now()
        .checked_add(Duration::from_millis(remaining))
        .unwrap_or_else(std::time::Instant::now)
}

impl StoredAncestorRow {
    fn into_stored(self, kind: TurnNodeKind) -> Result<content::StoredNode, TurnUnavailable> {
        if self.parent_pk.is_some() && self.parent_id.is_none() {
            return Err(TurnUnavailable::Unavailable);
        }
        Ok(content::StoredNode {
            node_pk: self.node_pk,
            scope_id: self.scope_id,
            references: self.content_references.0,
            id: TurnNodeId::new(self.id),
            kind,
            parent_id: self.parent_id.map(TurnNodeId::new),
            payload_version: u32::try_from(self.payload_version).map_err(storage)?,
            payload: self
                .payload
                .0
                .ok_or_else(|| storage("missing history payload"))?,
        })
    }
}

// CTE 只传递窄身份，UNION 同时终止损坏的环；正文不进入递归工作表或排序。
// SQL 不承诺递归输出顺序，按持久父边恢复顺序，不依赖数字 ID 的分配顺序。
fn order_ancestors(
    rows: Vec<StoredAncestorRow>,
    head: &TurnNodeId,
) -> Result<Vec<StoredAncestorRow>, TurnUnavailable> {
    let Some(head_pk) = rows
        .iter()
        .find(|row| row.id == head.as_str())
        .map(|row| row.node_pk)
    else {
        return Err(TurnUnavailable::Unavailable);
    };
    let mut remaining: HashMap<_, _> = rows.into_iter().map(|row| (row.node_pk, row)).collect();
    let mut chain = Vec::with_capacity(remaining.len());
    let mut next = Some(head_pk);
    while let Some(node_pk) = next {
        let Some(row) = remaining.remove(&node_pk) else {
            break;
        };
        if row.parent_pk.is_some() && row.parent_id.is_none() {
            return Err(TurnUnavailable::Unavailable);
        }
        next = row.parent_pk;
        chain.push(row);
    }
    if !remaining.is_empty()
        || next.is_some_and(|parent| chain.iter().any(|row| row.node_pk == parent))
    {
        return Err(TurnUnavailable::Unavailable);
    }
    chain.reverse();
    Ok(chain)
}

impl SqlTurnChainStore {
    pub(crate) fn sqlite(
        pool: SqlitePool,
        retention: crate::history_retention::HistoryRetention,
    ) -> Self {
        Self {
            backend: Backend::Sqlite(pool),
            retention,
            sqlite_groups: Default::default(),
        }
    }
    pub(crate) fn postgres(
        pool: PgPool,
        retention: crate::history_retention::HistoryRetention,
    ) -> Self {
        Self {
            backend: Backend::Postgres(pool),
            retention,
            sqlite_groups: Default::default(),
        }
    }

    /// 同会话优先查完后，普通指纹与跨会话投影总是成对查询。长批共用一次
    /// 快照和往返，保留来源供调用方按原规则排除已验证的会话候选。
    #[tracing::instrument(
        target = "stravia::perf",
        name = "turn_chain.generation_prefix_batch",
        skip_all,
        fields(candidate_count = 0_u64)
    )]
    pub(crate) async fn generation_prefix_batch(
        &self,
        principal: &Principal,
        exact: &ReusablePrefixQuery,
        session_namespace: &str,
    ) -> Result<Option<GenerationPrefixBatch>, TurnUnavailable> {
        let (Backend::Postgres(pool), Some(projection)) = (&self.backend, &exact.projection) else {
            return Ok(None);
        };
        if exact.fingerprints.len() < PG_PREFIX_BATCH
            || projection.context_fingerprints != exact.fingerprints
            || projection.version != REUSABLE_PREFIX_PROJECTION_VERSION
        {
            return Ok(None);
        }
        let principal = principal.continuation_key();
        let mut sql = postgres_prefix_pairs(&exact.fingerprints);
        sql.push("SELECT q.id,q.prefix_item_count,(extract(epoch FROM q.prefix_completed_at)*1000)::bigint,q.projected FROM (");
        push_postgres_prefix_scan(
            &mut sql,
            &principal,
            TurnNodeKind::Response,
            &exact.namespace,
            PrefixLookup::Exact(exact),
        );
        sql.push(" UNION ALL ");
        push_postgres_prefix_scan(
            &mut sql,
            &principal,
            TurnNodeKind::Response,
            session_namespace,
            PrefixLookup::Projection(projection),
        );
        sql.push(PG_PREFIX_ORDER);
        let rows = sql
            .build_query_as::<(String, i64, i64, bool)>()
            .fetch_all(pool)
            .await
            .map_err(read_sql("turn_chain.generation_prefix_batch"))?;
        tracing::Span::current().record("candidate_count", rows.len() as u64);
        let (mut direct, mut cross) = (Vec::new(), Vec::new());
        for (id, count, at, projected) in rows {
            let candidates = if projected { &mut cross } else { &mut direct };
            candidates.push(prefix_candidate((id, count, at))?);
        }
        Ok(Some((direct, cross)))
    }

    /// 共享正文回收句柄，供 `HistoryMaintenance` 在所有引用方回收之后使用。
    pub(crate) fn content_gc(&self) -> crate::history_retention::ContentGc {
        match &self.backend {
            Backend::Sqlite(pool) => crate::history_retention::ContentGc::Sqlite(pool.clone()),
            Backend::Postgres(pool) => crate::history_retention::ContentGc::Postgres(pool.clone()),
        }
    }

    #[cfg(test)]
    pub(crate) fn sqlite_pool_for_test(&self) -> Option<&sqlx::SqlitePool> {
        match &self.backend {
            Backend::Sqlite(pool) => Some(pool),
            Backend::Postgres(_) => None,
        }
    }

    #[tracing::instrument(
        target = "stravia::perf",
        name = "turn_chain.ancestor.select",
        skip_all,
        fields(node_count)
    )]
    async fn select_ancestors(
        &self,
        principal: &Principal,
        kind: TurnNodeKind,
        id: &TurnNodeId,
        known: Option<&[String]>,
    ) -> Result<Vec<StoredAncestorRow>, TurnUnavailable> {
        let principal = principal.continuation_key();
        macro_rules! select {
            ($pool:expr, $db:ty, $backend:ident, $payload:literal, $join:literal, $known_start:literal, $known_end:literal) => {{
                let mut query = sqlx::QueryBuilder::<$db>::new(
                    "WITH RECURSIVE ancestors(node_pk,parent_pk,scope_id,kind,created_at) AS (\
                     SELECT n.node_pk,n.parent_pk,n.scope_id,n.kind,n.created_at FROM turn_nodes n \
                     JOIN content_scopes s ON s.id=n.scope_id \
                     WHERE n.id=",
                );
                query.push_bind(id.as_str()).push(" AND s.principal=").push_bind(&principal)
                    .push(" AND n.kind=").push_bind(kind.as_str())
                    .push(" AND ").push(live_node!($backend)).push(" \
                           UNION SELECT n.node_pk,n.parent_pk,n.scope_id,n.kind,n.created_at FROM ancestors a \
                           CROSS JOIN turn_nodes n \
                           WHERE n.node_pk=a.parent_pk AND n.scope_id=a.scope_id AND n.kind=a.kind \
                           AND ").push(live_node!($backend));
                if let Some(known) = known {
                    query.push($known_start).push_bind(serde_json::to_string(known).map_err(storage)?).push($known_end);
                }
                query.push(") SELECT n.node_pk,n.scope_id,n.parent_pk,n.id,parent.id AS parent_id,n.payload_version,")
                    .push($payload).push(content::reference_projection!($backend))
                    .push(" FROM ancestors a JOIN turn_nodes n ON n.node_pk=a.node_pk \
                            LEFT JOIN turn_nodes parent ON parent.node_pk=n.parent_pk ").push($join);
                query.build_query_as::<StoredAncestorRow>().fetch_all($pool).await
            }};
        }
        let rows = match &self.backend {
            Backend::Sqlite(pool) => select!(
                pool,
                sqlx::Sqlite,
                sqlite,
                "p.payload,a.created_at,",
                "LEFT JOIN turn_node_payloads p ON p.node_pk=n.node_pk",
                " AND n.id NOT IN (SELECT value FROM json_each(",
                "))"
            ),
            Backend::Postgres(pool) => {
                return pg_ancestors(
                    &mut *pool.acquire().await.map_err(storage)?,
                    &principal,
                    kind,
                    id,
                    known,
                )
                .await;
            }
        }
        .map_err(read_sql("turn_chain.select_ancestors"))?;
        tracing::Span::current().record("node_count", rows.len() as u64);
        order_ancestors(rows, id)
    }

    pub(super) async fn finish_context_read(
        &self,
        principal: &Principal,
        kind: TurnNodeKind,
        context: &mut TurnReadContext,
        rows: Vec<StoredAncestorRow>,
        completed_at: std::time::Instant,
    ) -> Result<SharedMaterializedTurnChain, TurnUnavailable> {
        self.finish_context_read_filtered(principal, kind, context, rows, completed_at, None)
            .await
    }

    pub(super) async fn finish_context_read_filtered(
        &self,
        principal: &Principal,
        kind: TurnNodeKind,
        context: &mut TurnReadContext,
        rows: Vec<StoredAncestorRow>,
        completed_at: std::time::Instant,
        filter: Option<content::SlotFilter>,
    ) -> Result<SharedMaterializedTurnChain, TurnUnavailable> {
        let restore_filter = filter.map(content::RestoreFilter::Slot);
        let now = chrono::Utc::now().timestamp_millis();
        if rows.is_empty() {
            return Err(TurnUnavailable::Unavailable);
        }
        // 整条链共用头节点（最新节点）的计时；祖先因有子节点而继续保留。
        let head_created_at = rows.last().expect("nonempty SQL suffix").created_at;
        let expires_at = deadline_from_unix_millis(self.retention.deadline(head_created_at), now);
        let mut prefix = match rows[0].parent_id.as_ref() {
            Some(parent) => match context.get_at(&TurnNodeId::new(parent), completed_at) {
                Some(prefix) => prefix,
                None => {
                    // SQL await 期间局部证明过期，重新读取完整事实而不是把缓存失效当成丢失。
                    context.begin_read();
                    let head = TurnNodeId::new(&rows.last().expect("nonempty SQL suffix").id);
                    drop(rows);
                    let chain = self
                        .materialize_with_expiry_restore_filter(
                            principal,
                            kind,
                            &head,
                            restore_filter,
                        )
                        .await?;
                    return Ok(SharedMaterializedTurnChain {
                        expires_at: chain.expires_at,
                        nodes: chain
                            .nodes
                            .into_iter()
                            .map(|node| context.prepare_node(node, chain.expires_at))
                            .collect::<Result<_, _>>()?,
                    });
                }
            },
            None => SharedMaterializedTurnChain {
                nodes: Vec::new(),
                expires_at,
            },
        };
        let nodes = rows
            .into_iter()
            .map(|row| row.into_stored(kind))
            .collect::<Result<Vec<_>, _>>()?;
        let finish = |node, context: Option<&TurnReadContext>| {
            context
                .expect("history read context")
                .prepare_node(node, expires_at)
                .map_err(anyhow::Error::new)
        };
        let storage = read_sql("turn_chain.acquire");
        let restored = match &self.backend {
            Backend::Sqlite(pool) => {
                content::restore_sqlite_context_filtered(
                    &mut *pool.acquire().await.map_err(storage)?,
                    nodes,
                    Some(context),
                    restore_filter,
                    finish,
                )
                .await
            }
            Backend::Postgres(pool) => {
                content::restore_postgres_context_filtered(
                    &mut *pool.acquire().await.map_err(storage)?,
                    nodes,
                    Some(context),
                    restore_filter,
                    finish,
                )
                .await
            }
        };
        let nodes = restored.map_err(|error| {
            context.begin_read();
            restore_error(error)
        })?;
        // 整条链共用头节点的计时：缓存前缀来自更早的头节点，不能把链的有效期拉回祖先自己的期限。
        prefix.expires_at = expires_at;
        for node in nodes {
            prefix.nodes.push(node);
        }
        Ok(prefix)
    }

    pub(crate) async fn materialize_with_expiry_filtered(
        &self,
        principal: &Principal,
        kind: TurnNodeKind,
        id: &TurnNodeId,
        filter: Option<content::SlotFilter>,
    ) -> Result<MaterializedTurnChain, TurnUnavailable> {
        self.materialize_with_expiry_restore_filter(
            principal,
            kind,
            id,
            filter.map(content::RestoreFilter::Slot),
        )
        .await
    }

    /// 先按完整父边校验归属、可见性和根节点，再决定是否只恢复头节点正文。
    /// 返回的前缀覆盖头节点的直接父节点（含）及其全部祖先，期限仍取自头节点。
    pub(crate) async fn materialize_with_expiry_chain_filtered<T>(
        &self,
        principal: &Principal,
        kind: TurnNodeKind,
        id: &TurnNodeId,
        plan: content::ChainSlotPlan,
        cached_parent: impl FnOnce(&TurnNodeId) -> Option<T>,
    ) -> Result<(MaterializedTurnChain, Option<T>), TurnUnavailable> {
        let (mut nodes, expires_at) = self.load_stored_chain(principal, kind, id).await?;
        let parent = nodes
            .last()
            .and_then(|node| node.parent_id.as_ref())
            .and_then(cached_parent);
        if parent.is_some() {
            nodes.drain(..nodes.len() - 1);
        }
        let chain = self
            .restore_stored_chain(nodes, expires_at, Some(content::RestoreFilter::Chain(plan)))
            .await?;
        Ok((chain, parent))
    }

    async fn materialize_with_expiry_restore_filter(
        &self,
        principal: &Principal,
        kind: TurnNodeKind,
        id: &TurnNodeId,
        filter: Option<content::RestoreFilter>,
    ) -> Result<MaterializedTurnChain, TurnUnavailable> {
        let (nodes, expires_at) = self.load_stored_chain(principal, kind, id).await?;
        self.restore_stored_chain(nodes, expires_at, filter).await
    }

    async fn load_stored_chain(
        &self,
        principal: &Principal,
        kind: TurnNodeKind,
        id: &TurnNodeId,
    ) -> Result<(Vec<content::StoredNode>, std::time::Instant), TurnUnavailable> {
        let rows = self.select_ancestors(principal, kind, id, None).await?;
        if rows.first().is_none_or(|row| row.parent_pk.is_some()) {
            return Err(TurnUnavailable::Unavailable);
        }
        let now = chrono::Utc::now().timestamp_millis();
        let expires_at = deadline_from_unix_millis(
            self.retention
                .deadline(rows.last().expect("nonempty history rows").created_at),
            now,
        );
        let nodes = rows
            .into_iter()
            .map(|row| row.into_stored(kind))
            .collect::<Result<Vec<_>, _>>()?;
        Ok((nodes, expires_at))
    }

    async fn restore_stored_chain(
        &self,
        nodes: Vec<content::StoredNode>,
        expires_at: std::time::Instant,
        filter: Option<content::RestoreFilter>,
    ) -> Result<MaterializedTurnChain, TurnUnavailable> {
        let storage = read_sql("turn_chain.acquire");
        let nodes = match &self.backend {
            Backend::Sqlite(pool) => {
                content::restore_sqlite_context_filtered(
                    &mut *pool.acquire().await.map_err(storage)?,
                    nodes,
                    None,
                    filter,
                    |node, _| Ok(node),
                )
                .await
            }
            Backend::Postgres(pool) => {
                content::restore_postgres_context_filtered(
                    &mut *pool.acquire().await.map_err(storage)?,
                    nodes,
                    None,
                    filter,
                    |node, _| Ok(node),
                )
                .await
            }
        }
        .map_err(restore_error)?;
        Ok(MaterializedTurnChain { nodes, expires_at })
    }

    #[tracing::instrument(
        target = "stravia::perf",
        name = "turn_chain.materialize.filtered",
        skip_all,
        fields(node_count = 0_u64)
    )]
    pub(crate) async fn materialize_in_context_filtered<T>(
        &self,
        principal: &Principal,
        kind: TurnNodeKind,
        id: &TurnNodeId,
        context: &mut TurnReadContext,
        filter: content::SlotFilter,
        cached_parent: impl FnOnce(&TurnNodeId) -> Option<T>,
    ) -> Result<(SharedMaterializedTurnChain, Option<T>), TurnUnavailable> {
        context.begin_read();
        if !context.matches(principal, kind) {
            return Err(TurnUnavailable::Unavailable);
        }
        if let Some(chain) = context.get(id) {
            return Ok((chain, None));
        }
        let known = context.validated_ids();
        let mut rows = self
            .select_ancestors(principal, kind, id, Some(&known))
            .await?;
        tracing::Span::current().record("node_count", rows.len() as u64);
        // 仅在 SQL 已独立核验到根时截断正文恢复。命中工作区边界的链仍走原来的
        // 到期重检；只恢复头部时，调用者不能将后缀作为完整链放回工作区。
        if rows.first().is_some_and(|row| row.parent_pk.is_none())
            && let Some(parent) = rows
                .last()
                .and_then(|row| row.parent_id.as_ref())
                .and_then(|id| cached_parent(&TurnNodeId::new(id)))
        {
            let head = rows.pop().expect("verified nonempty chain");
            let expires_at = deadline_from_unix_millis(
                self.retention.deadline(head.created_at),
                chrono::Utc::now().timestamp_millis(),
            );
            let suffix = self
                .restore_stored_chain(
                    vec![head.into_stored(kind)?],
                    expires_at,
                    Some(content::RestoreFilter::Slot(filter)),
                )
                .await?;
            let nodes = suffix
                .nodes
                .into_iter()
                .map(|node| context.prepare_node(node, expires_at))
                .collect::<Result<_, _>>()?;
            return Ok((
                SharedMaterializedTurnChain { nodes, expires_at },
                Some(parent),
            ));
        }
        self.finish_context_read_filtered(
            principal,
            kind,
            context,
            rows,
            std::time::Instant::now(),
            Some(filter),
        )
        .await
        .map(|chain| (chain, None))
    }
}

#[derive(sqlx::FromRow)]
struct PrefixRebuildNode {
    node_pk: i64,
    id: String,
    scope_id: i64,
    parent_pk: Option<i64>,
    parent_id: Option<String>,
    completed_at: Option<i64>,
    stale: i32,
    #[sqlx(skip)]
    state: PrefixRebuildVisit,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum PrefixRebuildVisit {
    #[default]
    Unseen,
    Visiting,
    Ready,
    Unavailable,
}

fn prefix_rebuild_order(nodes: &mut [PrefixRebuildNode]) -> Vec<usize> {
    let by_id: HashMap<_, _> = nodes
        .iter()
        .enumerate()
        .map(|(index, node)| (node.node_pk, index))
        .collect();
    let mut states = vec![PrefixRebuildVisit::Unseen; nodes.len()];
    let mut order = Vec::new();
    let mut path = Vec::new();
    for head in 0..nodes.len() {
        if nodes[head].stale == 0 || states[head] != PrefixRebuildVisit::Unseen {
            continue;
        }
        path.clear();
        let mut current = head;
        let valid = loop {
            match states[current] {
                PrefixRebuildVisit::Ready => break true,
                PrefixRebuildVisit::Visiting | PrefixRebuildVisit::Unavailable => break false,
                PrefixRebuildVisit::Unseen => {}
            }
            states[current] = PrefixRebuildVisit::Visiting;
            path.push(current);
            let Some(parent_id) = nodes[current].parent_pk else {
                break true;
            };
            let Some(&parent) = by_id.get(&parent_id) else {
                break false;
            };
            if nodes[parent].scope_id != nodes[current].scope_id {
                break false;
            }
            current = parent;
        };
        for &index in path.iter().rev() {
            states[index] = if valid {
                PrefixRebuildVisit::Ready
            } else {
                PrefixRebuildVisit::Unavailable
            };
            if valid {
                order.push(index);
            }
        }
    }
    for (node, state) in nodes.iter_mut().zip(states) {
        node.state = state;
    }
    order
}

macro_rules! prefix_rebuild_stale_exists_sql {
    ($backend:ident) => {
        concat!(
            "\
    SELECT EXISTS(\
        SELECT 1 FROM turn_nodes n \
        WHERE n.kind='response' \
        AND n.prefix_namespace IS NOT NULL AND n.prefix_namespace NOT LIKE $1 \
        AND ",
            live_node!($backend),
            "\
    )"
        )
    };
}

macro_rules! prefix_rebuild_ancestors_sql { ($backend:ident) => { concat!("\
    WITH RECURSIVE ancestors(node_pk,scope_id,parent_pk,completed_at,stale) AS (\
        SELECT n.node_pk,n.scope_id,n.parent_pk,",completed_at!($backend),",1 FROM turn_nodes n \
        WHERE n.kind='response' \
        AND n.prefix_namespace IS NOT NULL AND n.prefix_namespace NOT LIKE $1 \
        AND ",live_node!($backend)," \
        UNION SELECT n.node_pk,n.scope_id,n.parent_pk,\
        CASE WHEN n.prefix_namespace IS NOT NULL THEN ",completed_at!($backend)," ELSE NULL END,\
        CASE WHEN n.prefix_namespace IS NOT NULL AND n.prefix_namespace NOT LIKE $1 THEN 1 ELSE 0 END \
        FROM ancestors a JOIN turn_nodes n ON n.node_pk=a.parent_pk AND n.scope_id=a.scope_id \
        WHERE n.kind='response' \
        AND ",live_node!($backend),"\
    ) \
    SELECT n.node_pk,n.id,n.scope_id,n.parent_pk,p.id AS parent_id,a.completed_at,a.stale \
    FROM ancestors a JOIN turn_nodes n ON n.node_pk=a.node_pk \
    LEFT JOIN turn_nodes p ON p.node_pk=n.parent_pk") }; }

struct PrefixUpdateRow {
    node_pk: i64,
    namespace: String,
    fingerprint: String,
    item_count: i64,
    projection_version: Option<i64>,
    controls_fingerprint: Option<String>,
    context_fingerprint: Option<String>,
}

macro_rules! prefix_rebuild_io {
    ($payload:literal, $refs:literal, $fetch:ident, $clear:ident, $update:ident, $backend:ident, $db:ty, $conn:ty) => {
        async fn $fetch(
            connection: &mut $conn,
            nodes: &[PrefixRebuildNode],
            indices: &[usize],
        ) -> Result<Vec<content::StoredNode>, TurnUnavailable> {
            if indices.is_empty() {
                return Ok(Vec::new());
            }
            let mut payload_query = sqlx::QueryBuilder::<$db>::new(
                $payload,
            );
            let mut list = payload_query.separated(",");
            for &index in indices {
                list.push_bind(nodes[index].node_pk);
            }
            list.push_unseparated(")");
            let payload_rows: Vec<(i64, i64, Option<Vec<u8>>,bool)> = payload_query
                .build_query_as()
                .fetch_all(&mut *connection)
                .await
                .map_err(storage)?;
            let mut payloads =
                HashMap::with_capacity(payload_rows.len());
            for (node_pk, version, payload,checkpoint) in payload_rows {
                payloads.insert(node_pk, (version, payload,checkpoint));
            }

            let mut ref_query = sqlx::QueryBuilder::<$db>::new($refs);
            let mut list = ref_query.separated(",");
            for &index in indices {
                list.push_bind(nodes[index].node_pk);
            }
            list.push_unseparated(")");
            let ref_rows: Vec<(i64, i64, i64, i64)> = ref_query
                .build_query_as()
                .fetch_all(&mut *connection)
                .await
                .map_err(storage)?;
            let mut refs_by_pk: HashMap<i64, Vec<[i64; 3]>> = HashMap::with_capacity(indices.len());
            for (node_pk, scope_id, ordinal, content_id) in ref_rows {
                refs_by_pk
                    .entry(node_pk)
                    .or_default()
                    .push([scope_id, ordinal, content_id]);
            }

            let mut stored = Vec::with_capacity(indices.len());
            for &index in indices {
                let metadata = &nodes[index];
                let (version, payload,checkpoint) = payloads
                    .remove(&metadata.node_pk)
                    .ok_or_else(|| storage("missing history node"))?;
                let payload = payload.ok_or_else(|| storage("missing history payload"))?;
                let mut references = refs_by_pk.remove(&metadata.node_pk).unwrap_or_default();
                let payload = if checkpoint && metadata.parent_pk.is_some() {
                    let packed = Checkpoint::decode(&payload).map_err(restore_error)?;
                    let offset = packed.ancestors.iter().try_fold(0i64,|n,e| n.checked_add(i64::try_from(e.count).ok()?)).ok_or_else(|| storage("checkpoint ordinal overflow"))?;
                    references.retain_mut(|r| { r[1] -= offset; r[1] >= 0 });
                    packed.head
                } else { StoredPayload::Encoded(payload) };
                stored.push(content::StoredNode {
                    node_pk: metadata.node_pk,
                    scope_id: metadata.scope_id,
                    references,
                    id: TurnNodeId::new(metadata.id.clone()),
                    kind: TurnNodeKind::Response,
                    parent_id: metadata.parent_id.as_ref().map(TurnNodeId::new),
                    payload_version: u32::try_from(version).map_err(storage)?,
                    payload,
                });
            }
            Ok(stored)
        }

        async fn $clear(
            connection: &mut $conn,
            node_pks: &[i64],
            stale_guard: Option<&str>,
        ) -> Result<(), TurnUnavailable> {
            for chunk in node_pks.chunks(400) {
                let mut query = sqlx::QueryBuilder::<$db>::new(
                    "UPDATE turn_nodes SET prefix_namespace=NULL,prefix_fingerprint=NULL,\
                     prefix_item_count=NULL,prefix_completed_at=NULL,prefix_projection_version=NULL,\
                     prefix_controls_fingerprint=NULL,prefix_context_fingerprint=NULL \
                     WHERE node_pk IN (",
                );
                let mut list = query.separated(",");
                for &pk in chunk {
                    list.push_bind(pk);
                }
                list.push_unseparated(")");
                if let Some(stale) = stale_guard {
                    query
                        .push(" AND prefix_namespace IS NOT NULL AND prefix_namespace NOT LIKE ")
                        .push_bind(stale);
                }
                query.build().execute(&mut *connection).await.map_err(storage)?;
            }
            Ok(())
        }

        async fn $update(
            connection: &mut $conn,
            updates: &[PrefixUpdateRow],
            stale_guard: Option<&str>,
        ) -> Result<(), TurnUnavailable> {
            for chunk in updates.chunks(100) {
                let mut query = sqlx::QueryBuilder::<$db>::new(
                    "WITH v(pk,ns,fp,cnt,pv,cf,xf) AS (",
                );
                query.push_values(chunk, |mut row, item| {
                    row.push_bind(item.node_pk)
                        .push_bind(&item.namespace)
                        .push_bind(&item.fingerprint)
                        .push_bind(item.item_count)
                        .push_bind(item.projection_version)
                        .push_bind(item.controls_fingerprint.as_deref())
                        .push_bind(item.context_fingerprint.as_deref());
                });
                query.push(
                    concat!(") UPDATE turn_nodes SET \
                     prefix_namespace=v.ns,\
                     prefix_fingerprint=",prefix_fn!($backend),"(v.fp),\
                     prefix_item_count=v.cnt,\
                     prefix_projection_version=v.pv,\
                     prefix_controls_fingerprint=",prefix_fn!($backend),"(v.cf),\
                     prefix_context_fingerprint=",prefix_fn!($backend),"(v.xf) \
                     FROM v WHERE turn_nodes.node_pk=v.pk"),
                );
                if let Some(stale) = stale_guard {
                    query
                        .push(
                            " AND turn_nodes.prefix_namespace IS NOT NULL \
                             AND turn_nodes.prefix_namespace NOT LIKE ",
                        )
                        .push_bind(stale);
                }
                query.build().execute(&mut *connection).await.map_err(storage)?;
            }
            Ok(())
        }
    };
}

prefix_rebuild_io!(
    "SELECT n.node_pk,n.payload_version,p.payload,FALSE FROM turn_nodes n LEFT JOIN turn_node_payloads p ON p.node_pk=n.node_pk WHERE n.node_pk IN (",
    "SELECT node_pk,scope_id,ordinal,content_id FROM turn_node_contents WHERE node_pk IN (",
    fetch_rebuild_batch_sqlite,
    clear_prefixes_batch_sqlite,
    update_prefixes_batch_sqlite,
    sqlite,
    sqlx::Sqlite,
    sqlx::SqliteConnection<'_>
);
prefix_rebuild_io!(
    "SELECT n.node_pk,n.payload_version,n.payload,n.is_checkpoint FROM turn_nodes n WHERE n.node_pk IN (",
    "SELECT node_pk,scope_id,pos-1,content_id FROM turn_nodes CROSS JOIN LATERAL unnest(content_ids) WITH ORDINALITY r(content_id,pos) WHERE node_pk IN (",
    fetch_rebuild_batch_postgres,
    clear_prefixes_batch_postgres,
    update_prefixes_batch_postgres,
    postgres,
    sqlx::Postgres,
    sqlx::PgConnection<'_>
);

impl SqlTurnChainStore {
    /// 启动期前缀重建优化路径：只读快路径判空，按批读取与多核槽位过滤恢复，
    /// 仅在每批写回时短暂持有写事务，批提交后推进真实启动进度；中断可从剩余旧节点续跑。
    pub(crate) async fn rebuild_prefixes_batched(
        &self,
        namespace_prefix: &str,
        slot_filter: Option<content::SlotFilter>,
        progress: Option<(&'static str, &'static str)>,
        decode: &mut (
                 dyn FnMut(TurnNode, Option<i64>) -> Result<Option<ReusablePrefixMetadata>, String>
                     + Send
             ),
    ) -> Result<(), TurnUnavailable> {
        let stale = format!("{namespace_prefix}%");
        let report_progress = |completed: u64, total: Option<u64>| {
            if let Some((phase, label)) = progress {
                crate::startup_progress::report(phase, label, completed, total);
            }
        };
        macro_rules! rebuild_batched {
            ($pool:expr, $backend:ident, $fetch:ident, $restore:ident, $clear:ident, $update:ident, $lock:literal) => {{
                let has_stale: bool =
                    sqlx::query_scalar(prefix_rebuild_stale_exists_sql!($backend))
                        .bind(&stale)
                        .fetch_one($pool)
                        .await
                        .map_err(storage)?;
                if !has_stale {
                    return Ok(());
                }
                report_progress(0, None);
                let mut reader = $pool.acquire().await.map_err(storage)?;
                let mut nodes: Vec<PrefixRebuildNode> =
                    sqlx::query_as(prefix_rebuild_ancestors_sql!($backend))
                        .bind(&stale)
                        .fetch_all(&mut *reader)
                        .await
                        .map_err(storage)?;
                let order = prefix_rebuild_order(&mut nodes);
                let unavailable: Vec<i64> = nodes
                    .iter()
                    .filter(|node| node.stale != 0 && node.state == PrefixRebuildVisit::Unavailable)
                    .map(|node| node.node_pk)
                    .collect();
                let total_stale = nodes.iter().filter(|node| node.stale != 0).count() as u64;
                if total_stale == 0 {
                    return Ok(());
                }
                let mut completed = 0u64;
                report_progress(0, Some(total_stale));
                drop(reader);

                for chunk in unavailable.chunks(400) {
                    let mut transaction = $pool.begin_write().await.map_err(storage)?;
                    if !$lock.is_empty() {
                        sqlx::query($lock)
                            .execute(&mut *transaction)
                            .await
                            .map_err(storage)?;
                    }
                    $clear(&mut transaction, chunk, Some(&stale)).await?;
                    transaction.commit().await.map_err(storage)?;
                    completed += chunk.len() as u64;
                    report_progress(completed, Some(total_stale));
                }

                let mut cache = content::UpgradeContentCache::default();
                for chunk in order.chunks(content::UPGRADE_NODE_BATCH) {
                    let restored = {
                        let mut reader = $pool.acquire().await.map_err(storage)?;
                        let stored = $fetch(&mut reader, &nodes, chunk).await?;
                        content::$restore(&mut reader, stored, Some(&mut cache), slot_filter)
                            .await
                            .map_err(storage)?
                    };
                    let mut to_clear = Vec::new();
                    let mut to_update = Vec::new();
                    let mut batch_stale = 0u64;
                    for (&index, node) in chunk.iter().zip(restored) {
                        let metadata = &nodes[index];
                        let prefix = decode(node, metadata.completed_at)
                            .map_err(TurnUnavailable::Storage)?;
                        if metadata.stale == 0 {
                            continue;
                        }
                        batch_stale += 1;
                        let Some(prefix) = prefix else {
                            to_clear.push(metadata.node_pk);
                            continue;
                        };
                        let proof = prefix.projection.as_ref();
                        to_update.push(PrefixUpdateRow {
                            node_pk: metadata.node_pk,
                            namespace: prefix.namespace,
                            fingerprint: prefix.fingerprint,
                            item_count: i64::from(prefix.item_count),
                            projection_version: proof.map(|p| i64::from(p.version)),
                            controls_fingerprint: proof.map(|p| p.controls_fingerprint.clone()),
                            context_fingerprint: proof.map(|p| p.context_fingerprint.clone()),
                        });
                    }
                    if !to_clear.is_empty() || !to_update.is_empty() {
                        let mut transaction = $pool.begin_write().await.map_err(storage)?;
                        if !$lock.is_empty() {
                            sqlx::query($lock)
                                .execute(&mut *transaction)
                                .await
                                .map_err(storage)?;
                        }
                        if !to_clear.is_empty() {
                            $clear(&mut transaction, &to_clear, Some(&stale)).await?;
                        }
                        if !to_update.is_empty() {
                            $update(&mut transaction, &to_update, Some(&stale)).await?;
                        }
                        transaction.commit().await.map_err(storage)?;
                    }
                    if batch_stale > 0 {
                        completed += batch_stale;
                        report_progress(completed, Some(total_stale));
                    }
                }
            }};
        }
        match &self.backend {
            Backend::Sqlite(pool) => rebuild_batched!(
                pool,
                sqlite,
                fetch_rebuild_batch_sqlite,
                restore_upgrade_cached_sqlite,
                clear_prefixes_batch_sqlite,
                update_prefixes_batch_sqlite,
                ""
            ),
            Backend::Postgres(pool) => rebuild_batched!(
                pool,
                postgres,
                fetch_rebuild_batch_postgres,
                restore_upgrade_cached_postgres,
                clear_prefixes_batch_postgres,
                update_prefixes_batch_postgres,
                "LOCK TABLE turn_nodes IN ROW EXCLUSIVE MODE"
            ),
        }
        Ok(())
    }

    #[tracing::instrument(
        target = "stravia::perf",
        name = "turn_chain.commit",
        skip_all,
        fields(reference_count)
    )]
    pub(crate) async fn commit_with_atomic_checkpoint(
        &self,
        mut commit: TurnCommit,
        inline_checkpoint: Option<InlineAtomicCheckpoint>,
        generation: Option<content::GenerationWrite>,
    ) -> Result<TurnNodeId, TurnCommitError> {
        let principal = commit.principal.continuation_key();
        let now = chrono::Utc::now().timestamp_millis();
        let raw = commit.payload.take();
        let replace = ["effective_history_mutation", "client_history_mutation"]
            .iter()
            .any(|key| {
                raw.get(key)
                    .and_then(|m| m.get("type"))
                    .is_some_and(|t| t == "replace")
            });
        let validated_parent = generation.as_ref().is_some_and(|g| g.parent.is_some());
        let mut encoded =
            tokio::task::spawn_blocking(move || content::encode_for_commit(raw, generation))
                .await
                .map_err(commit_storage)?
                .map_err(commit_storage)?;
        tracing::Span::current().record("reference_count", encoded.contents.len() as u64);
        if !encoded.contents.is_empty() {
            macro_rules! hint {
                ($pool:expr, $lookup:ident) => {{
                    let mut connection = $pool.acquire().await.map_err(commit_storage)?;
                    content::$lookup(
                        &mut connection,
                        content::LookupScope::Principal(&principal),
                        &encoded.contents,
                        false,
                    )
                    .await
                    .map_err(commit_storage)?
                }};
            }
            // PG 热续接的小批可合并正文与引用，限定预编码量，长历史仍先探查去重。
            let inline_budget = if validated_parent && matches!(self.backend, Backend::Postgres(_))
            {
                64 * 1024
            } else {
                4096
            };
            let ids = if encoded.contents.len() > content::INLINE_CONTENT_LIMIT
                || encoded.raw_bytes > inline_budget
            {
                match &self.backend {
                    Backend::Sqlite(pool) => hint!(pool, lookup_sqlite),
                    Backend::Postgres(pool) => hint!(pool, lookup_postgres),
                }
            } else {
                vec![None; encoded.contents.len()]
            };
            content::prepare_missing(&mut encoded.contents, &ids)
                .await
                .map_err(commit_storage)?;
        }
        // descriptor 不含数据库分配的 ID，编码和大正文压缩都在写协调之前完成。
        for references in [
            &mut commit.marker_references,
            &mut commit.redaction_references,
            &mut commit.compaction_record_ids,
        ] {
            references.sort_unstable();
            references.dedup();
        }
        let mut prepared = PreparedTurn {
            commit,
            inline_checkpoint,
            encoded,
            principal,
            now,
        };
        match &self.backend {
            Backend::Sqlite(pool) => self.sqlite_groups.submit(pool, Box::new(prepared)).await,
            Backend::Postgres(pool) => {
                let mut tx = pool.begin_write().await.map_err(commit_storage)?;
                prepared
                    .write(CommitConnection::Postgres(&mut tx, replace), false)
                    .await?;
                tx.commit().await.map_err(commit_storage)?;
                Ok(prepared.commit.id)
            }
        }
    }
}

struct PreparedTurn {
    commit: TurnCommit,
    inline_checkpoint: Option<InlineAtomicCheckpoint>,
    encoded: content::Encoded,
    principal: String,
    now: i64,
}

enum CommitConnection<'a, 'c> {
    Sqlite(&'a mut sqlx::SqliteConnection<'c>),
    Postgres(&'a mut sqlx::PgConnection<'c>, bool),
}

impl PreparedTurn {
    async fn write(
        &mut self,
        connection: CommitConnection<'_, '_>,
        preserve: bool,
    ) -> Result<(), TurnCommitError> {
        let commit = &self.commit;
        let principal = self.principal.as_str();
        let prefix = commit.reusable_prefix.as_ref();
        let projection = prefix.and_then(|prefix| prefix.projection.as_ref());
        // 动态保留期可能缩短；两种写入均按下限排期，回收时复核当轮配置。
        let gc_candidate_at = self.now.saturating_add(
            i64::from(crate::history_retention::MIN_RETENTION_DAYS)
                * crate::history_retention::DAY_MILLIS,
        );
        macro_rules! insert {
            (postgres, $transaction:expr, $replace:expr) => {{
                let transaction = $transaction;
                sqlx::query("LOCK TABLE turn_nodes IN ROW EXCLUSIVE MODE").execute(&mut *transaction).await.map_err(commit_storage)?;
                let scope = crate::content_store::postgres::resolve_scope(transaction,principal).await.map_err(commit_storage)?;
                let mut checkpoint = commit.parent_id.is_none() || $replace;
                let mut anchor = None;
                let parent_pk = if let Some(parent) = &commit.parent_id {
                    // KEY SHARE 防止 GC 删除直接父行，但不阻塞兄弟删除后的父行补标。
                    // 同父在途提交竞争非阻塞事务锁，竞争者保守按 Fork 处理；获锁者
                    // 再用新快照查已提交的兄弟，避免两个首子同时走增量写。
                    let state: Option<(i64,i64,bool,i64,String)> = sqlx::query_as(
                        "WITH RECURSIVE seed AS (SELECT node_pk,parent_pk,is_checkpoint FROM turn_nodes \
                         WHERE id=$1 AND scope_id=$2 AND kind=$3 AND NOT deleting FOR KEY SHARE), \
                         chain AS (SELECT * FROM seed UNION SELECT n.node_pk,n.parent_pk,n.is_checkpoint \
                         FROM chain a JOIN turn_nodes n ON n.node_pk=a.parent_pk \
                         WHERE NOT a.is_checkpoint AND n.scope_id=$2 AND n.kind=$3 AND NOT n.deleting) \
                         SELECT seed.node_pk,(SELECT count(*) FROM chain),pg_try_advisory_xact_lock(hashtext('stravia:turn-child'),hashtext($1)),a.node_pk,a.id \
                         FROM seed CROSS JOIN chain c JOIN turn_nodes a ON a.node_pk=c.node_pk WHERE c.parent_pk IS NULL OR c.is_checkpoint")
                        .bind(parent.as_str()).bind(scope).bind(commit.kind.as_str()).fetch_optional(&mut *transaction).await.map_err(commit_storage)?;
                    let Some((pk,depth,exclusive,prev_pk,prev_id)) = state else {
                        let duplicate: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM turn_nodes WHERE id=$1)")
                            .bind(commit.id.as_str()).fetch_one(&mut *transaction).await.map_err(commit_storage)?;
                        return Err(if duplicate { TurnCommitError::AlreadyExists } else { TurnCommitError::ParentUnavailable });
                    };
                    checkpoint = checkpoint || !exclusive || depth >= CHECKPOINT_INTERVAL || sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT FROM turn_nodes WHERE parent_pk=$1)").bind(pk).fetch_one(&mut *transaction).await.map_err(commit_storage)?;
                    if checkpoint {
                        // 0016 之前的普通链可能超过 64 跳：首个新段从直接父边续读，
                        // 不把整个历史复制到新行，也不篡改历史节点。
                        anchor = Some(if depth > CHECKPOINT_INTERVAL {
                            (pk, parent.as_str().to_owned())
                        } else { (prev_pk, prev_id) });
                    }
                    Some(pk)
                } else { None };
                let mut ids = content::put_postgres(transaction,scope,&mut self.encoded.contents).await.map_err(commit_storage)?;
                let mut payload = std::mem::take(&mut self.encoded.payload);
                if let Some((prev_pk,prev_id)) = &anchor && let Some(parent) = &commit.parent_id {
                    let rows = if Some(*prev_pk) == parent_pk {
                        Vec::new()
                    } else {
                        let rows = pg_ancestors(transaction,principal,commit.kind,parent,Some(std::slice::from_ref(prev_id))).await.map_err(commit_storage)?;
                        if rows.first().is_none_or(|row| row.parent_pk != Some(*prev_pk)) { return Err(TurnCommitError::ParentUnavailable); }
                        rows
                    };
                    (payload,ids) = tokio::task::spawn_blocking(move || Checkpoint::pack(rows,payload,ids)).await.map_err(commit_storage)?.map_err(commit_storage)?;
                }
                let atomic_id = prepare_atomic!(transaction, true,
                    "", "SELECT pg_advisory_xact_lock_shared(7342179085017261)",
                    crate::plugin::store::apply_pending_model_turns_in_tx_postgres,
                    crate::plugin::store::checkpoint_atomic_state_in_tx_postgres);
                let node_pk = sqlx::query_scalar::<_,i64>(INSERT_NODE_POSTGRES)
                    .bind(commit.id.as_str()).bind(scope).bind(commit.kind.as_str()).bind(parent_pk)
                    .bind(i64::from(commit.payload_version)).bind(self.now)
                    .bind(prefix.map(|p| p.namespace.as_str())).bind(prefix.map(|p| p.fingerprint.as_str()))
                    .bind(prefix.map(|p| i64::from(p.item_count))).bind(prefix.map(|p| p.completed_at))
                    .bind(projection.map(|p| i64::from(p.version))).bind(projection.map(|p| p.controls_fingerprint.as_str()))
                    .bind(projection.map(|p| p.context_fingerprint.as_str())).bind(payload).bind(gc_candidate_at).bind(ids).bind(checkpoint)
                    .bind(anchor.map(|a| a.0)).bind(atomic_id.map(|_| principal)).bind(atomic_id)
                    .fetch_optional(&mut *transaction).await.map_err(commit_storage)?.ok_or(TurnCommitError::AlreadyExists)?;
                node_pk
            }};
            (sqlite, $transaction:expr, $replace:expr) => {{
                let transaction = $transaction;
                let scope = crate::content_store::sqlite::resolve_scope(transaction, principal)
                    .await.map_err(commit_storage)?;
                // 祖先链只检查存在与 `deleting`；到期但未扫描的链仍可续接。
                let parent_pk = match commit.parent_id.as_ref() {
                    Some(parent) => {
                        // 一条父边至多到达一个根。UNION 终止损坏的环；只有到达同
                        // scope、同 kind、未删除的根才返回 seed，不传输整条祖先链。
                        let parent_pk: Option<i64> = sqlx::query_scalar(
                            concat!("WITH RECURSIVE seed AS (\
                             SELECT n.node_pk,n.parent_pk FROM turn_nodes n \
                             WHERE n.id=$1 AND n.scope_id=$2 AND n.kind=$3 \
                             AND ",live_node!(sqlite),"\
                             ), ancestors(node_pk,parent_pk) AS (\
                             SELECT node_pk,parent_pk FROM seed UNION \
                             SELECT n.node_pk,n.parent_pk FROM ancestors a \
                             CROSS JOIN turn_nodes n \
                             WHERE n.node_pk=a.parent_pk AND n.scope_id=$2 AND n.kind=$3 \
                             AND ",live_node!(sqlite),") \
                             SELECT node_pk FROM seed WHERE EXISTS(SELECT 1 FROM ancestors WHERE parent_pk IS NULL)"),
                        ).bind(parent.as_str()).bind(scope).bind(commit.kind.as_str())
                            .fetch_optional(&mut *transaction).await.map_err(commit_storage)?;
                        if parent_pk.is_none() {
                            // 失败路径仍让重复 ID 优先于父节点缺失；正常提交由唯一键判重。
                            let duplicate: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM turn_nodes WHERE id=$1)")
                                .bind(commit.id.as_str()).fetch_one(&mut *transaction).await.map_err(commit_storage)?;
                            return Err(if duplicate { TurnCommitError::AlreadyExists } else { TurnCommitError::ParentUnavailable });
                        }
                        parent_pk
                    }
                    None => None,
                };
                let insert = sqlx::query_scalar::<_, i64>(
                    insert_node!(),
                ).bind(commit.id.as_str()).bind(scope).bind(commit.kind.as_str()).bind(parent_pk)
                    .bind(i64::from(commit.payload_version)).bind(self.now)
                    .bind(prefix.map(|prefix| prefix.namespace.as_str()))
                    .bind(prefix.map(|prefix| prefix.fingerprint.as_str()))
                    .bind(prefix.map(|prefix| i64::from(prefix.item_count)))
                    .bind(prefix.map(|prefix| prefix.completed_at))
                    .bind(projection.map(|proof| i64::from(proof.version)))
                    .bind(projection.map(|proof| proof.controls_fingerprint.as_str()))
                    .bind(projection.map(|proof| proof.context_fingerprint.as_str()));
                let node_pk = insert
                    .fetch_optional(&mut *transaction).await.map_err(commit_storage)?
                    .ok_or(TurnCommitError::AlreadyExists)?;
                {
                    sqlx::query("INSERT INTO turn_node_payloads(node_pk,payload) VALUES($1,$2)")
                        .bind(node_pk).bind(self.encoded.payload.as_slice()).execute(&mut *transaction).await.map_err(commit_storage)?;
                    sqlx::query("INSERT INTO turn_node_retention(node_pk,deleting) VALUES($1,FALSE)")
                        .bind(node_pk).execute(&mut *transaction).await.map_err(commit_storage)?;
                }
                // 同组请求仍可能取消时，保留共享句柄供 SQLite 撤销后重写。
                let mut shared;
                let contents = if preserve {
                    shared = self.encoded.contents.clone();
                    &mut shared
                } else { &mut self.encoded.contents };
                content::put_sqlite(transaction,node_pk,scope,contents).await.map_err(commit_storage)?;
                node_pk
            }};
        }
        macro_rules! prepare_atomic {
            ($conn:expr, $postgres:expr, $checkpoint_lock:literal, $inline_lock:literal, $apply_turns:path, $inline_ckpt:path) => {{
                let transaction = &mut *$conn;
                if let Some(inline) = self.inline_checkpoint.as_ref() {
                    if !$inline_lock.is_empty() {
                        sqlx::query($inline_lock)
                            .execute(&mut *transaction).await.map_err(commit_storage)?;
                    }
                    if $postgres {
                        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('lineage:' || $1),hashtext($2))")
                            .bind(principal)
                            .bind(&inline.admission_id)
                            .execute(&mut *transaction)
                            .await
                            .map_err(commit_storage)?;
                    }
                    if !inline.pending_model_turns.is_empty() {
                        $apply_turns(
                            transaction,
                            principal,
                            &inline.admission_id,
                            &inline.lease_id,
                            &inline.pending_model_turns,
                        )
                        .await
                        .map_err(map_inline_atomic_error)?;
                    }
                    $inline_ckpt(
                        transaction,
                        principal,
                        &inline.admission_id,
                        &inline.checkpoint_id,
                        &inline.lease_id,
                    )
                    .await
                    .map_err(map_inline_atomic_error)?;
                    Some(inline.checkpoint_id.as_str())
                } else if let Some(checkpoint_id) = commit.atomic_checkpoint_id.as_ref() {
                    // SQLite serializes publication and collection with its write transaction.
                    // PostgreSQL uses the lease and checkpoint row locks below.
                    if !$checkpoint_lock.is_empty() {
                        sqlx::query($checkpoint_lock)
                            .execute(&mut *transaction).await.map_err(commit_storage)?;
                    }
                    let lease_sql = if $postgres {
                        "SELECT (extract(epoch FROM l.expires_at)*1000)::bigint FROM vendor_atomic_leases l JOIN vendor_atomic_checkpoints c USING(principal,admission_id,lease_id) WHERE c.principal=$1 AND c.checkpoint_id=$2 FOR UPDATE OF l FOR KEY SHARE OF c"
                    } else { concat!(
                        "SELECT l.expires_at_ms FROM vendor_atomic_leases l ",
                        "JOIN vendor_atomic_checkpoints c ON c.principal=l.principal AND c.admission_id=l.admission_id AND c.lease_id=l.lease_id ",
                        "WHERE c.principal=$1 AND c.checkpoint_id=$2"
                    ) };
                    let expires_at: Option<i64> = sqlx::query_scalar(lease_sql)
                        .bind(principal).bind(checkpoint_id)
                        .fetch_optional(&mut *transaction).await.map_err(commit_storage)?;
                    if !expires_at.is_some_and(|expiry| expiry > chrono::Utc::now().timestamp_millis()) {
                        return Err(TurnCommitError::AtomicStateUnavailable);
                    }
                    Some(checkpoint_id.as_str())
                } else { None }
            }};
        }
        match connection {
            CommitConnection::Sqlite(conn) => {
                let node_pk = insert!(sqlite, &mut *conn, false);
                link_dependencies_sqlite(
                    conn,
                    node_pk,
                    principal,
                    &commit.marker_references,
                    &commit.redaction_references,
                    &commit.compaction_record_ids,
                )
                .await?;
                let atomic_id = prepare_atomic!(
                    conn,
                    false,
                    "UPDATE vendor_atomic_revision SET revision=revision WHERE id=1",
                    "UPDATE vendor_atomic_revision SET revision=revision WHERE id=1",
                    crate::plugin::store::apply_pending_model_turns_in_tx_sqlite,
                    crate::plugin::store::checkpoint_atomic_state_in_tx_sqlite
                );
                if let Some(id) = atomic_id {
                    sqlx::query("INSERT INTO turn_node_atomic_checkpoints(node_pk,principal,checkpoint_id) VALUES($1,$2,$3)")
                        .bind(node_pk).bind(principal).bind(id)
                        .execute(&mut *conn).await.map_err(commit_storage)?;
                }
            }
            CommitConnection::Postgres(conn, replace) => {
                let node_pk = insert!(postgres, &mut *conn, replace);
                link_dependencies_postgres(
                    conn,
                    node_pk,
                    principal,
                    &commit.marker_references,
                    &commit.redaction_references,
                    &commit.compaction_record_ids,
                )
                .await?;
            }
        }
        Ok(())
    }
}

pub(crate) struct InlineAtomicCheckpoint {
    pub(crate) admission_id: String,
    pub(crate) lease_id: String,
    pub(crate) checkpoint_id: String,
    pub(crate) pending_model_turns: Vec<crate::plugin::atomic_lease::PendingModelTurn>,
}

fn map_inline_atomic_error(error: crate::plugin::PluginStorageError) -> TurnCommitError {
    match error {
        crate::plugin::PluginStorageError::StaleOperation
        | crate::plugin::PluginStorageError::MissingLineage => {
            TurnCommitError::AtomicStateUnavailable
        }
        other => TurnCommitError::Storage(other.to_string()),
    }
}

#[async_trait]
impl TurnChainStore for SqlTurnChainStore {
    async fn redaction_references(
        &self,
        principal: &Principal,
        id: &TurnNodeId,
    ) -> Result<Vec<String>, TurnUnavailable> {
        let principal = principal.continuation_key();
        let query = "SELECT m.reference FROM turn_nodes n \
                     JOIN content_scopes s ON s.id=n.scope_id \
                     LEFT JOIN turn_node_redaction_mappings m ON m.node_pk=n.node_pk \
                     WHERE n.id=$1 AND s.principal=$2 \
                     AND NOT EXISTS(SELECT 1 FROM turn_node_retention r \
                                    WHERE r.node_pk=n.node_pk AND r.deleting) \
                     ORDER BY m.reference";
        let rows: Vec<Option<String>> = match &self.backend {
            Backend::Sqlite(pool) => {
                sqlx::query_scalar(query)
                    .bind(id.as_str())
                    .bind(&principal)
                    .fetch_all(pool)
                    .await
            }
            Backend::Postgres(pool) => {
                sqlx::query_scalar(
                    "SELECT m.reference FROM turn_nodes n \
                     JOIN content_scopes s ON s.id=n.scope_id \
                     LEFT JOIN turn_node_redaction_mappings m ON m.node_pk=n.node_pk \
                     WHERE n.id=$1 AND s.principal=$2 \
                     AND NOT n.deleting \
                     ORDER BY m.reference",
                )
                .bind(id.as_str())
                .bind(&principal)
                .fetch_all(pool)
                .await
            }
        }
        .map_err(storage)?;
        if rows.is_empty() {
            return Err(TurnUnavailable::Unavailable);
        }
        Ok(rows.into_iter().flatten().collect())
    }

    async fn materialize(
        &self,
        principal: &Principal,
        kind: TurnNodeKind,
        id: &TurnNodeId,
    ) -> Result<Vec<TurnNode>, TurnUnavailable> {
        Ok(self
            .materialize_with_expiry(principal, kind, id)
            .await?
            .nodes)
    }

    #[tracing::instrument(
        target = "stravia::perf",
        name = "turn_chain.materialize",
        skip_all,
        fields(node_count)
    )]
    async fn materialize_with_expiry(
        &self,
        principal: &Principal,
        kind: TurnNodeKind,
        id: &TurnNodeId,
    ) -> Result<MaterializedTurnChain, TurnUnavailable> {
        let rows = self.select_ancestors(principal, kind, id, None).await?;
        tracing::Span::current().record("node_count", rows.len() as u64);
        if rows.first().is_none_or(|row| row.parent_pk.is_some()) {
            return Err(TurnUnavailable::Unavailable);
        }
        let now = chrono::Utc::now().timestamp_millis();
        let expires_at = deadline_from_unix_millis(
            self.retention
                .deadline(rows.last().expect("nonempty history rows").created_at),
            now,
        );
        let nodes = rows
            .into_iter()
            .map(|row| row.into_stored(kind))
            .collect::<Result<Vec<_>, _>>()?;
        let storage = read_sql("turn_chain.acquire");
        let nodes = match &self.backend {
            Backend::Sqlite(pool) => {
                content::restore_sqlite(&mut *pool.acquire().await.map_err(storage)?, nodes).await
            }
            Backend::Postgres(pool) => {
                content::restore_postgres(&mut *pool.acquire().await.map_err(storage)?, nodes).await
            }
        }
        .map_err(restore_error)?;
        Ok(MaterializedTurnChain { nodes, expires_at })
    }

    /// 媒体历史只需要已提交的模态身份，不读取祖先和外置的 transcript 正文。
    async fn agent_definitions(
        &self,
        principal: &Principal,
        ids: &[TurnNodeId],
    ) -> Result<
        Vec<(
            TurnNodeId,
            stravia_runtime_contract::agent::AgentDefinitionId,
        )>,
        TurnUnavailable,
    > {
        let principal = principal.continuation_key();
        let cutoff = chrono::Utc::now()
            .timestamp_millis()
            .saturating_sub(self.retention.window_millis());
        let ids = serde_json::to_string(ids).map_err(storage)?;
        macro_rules! query {
            ($pool:expr, $sql:literal) => {
                sqlx::query_as::<_, (String, Option<Vec<u8>>, bool)>($sql)
                    .bind(&principal)
                    .bind(cutoff)
                    .bind(&ids)
                    .fetch_all($pool)
                    .await
            };
        }
        let rows = match &self.backend {
            Backend::Sqlite(pool) => query!(pool, "SELECT n.id,p.payload,FALSE FROM turn_nodes n JOIN content_scopes s ON s.id=n.scope_id LEFT JOIN turn_node_payloads p ON p.node_pk=n.node_pk WHERE n.kind='agent' AND s.principal=$1 AND n.created_at>$2 AND n.id IN (SELECT value FROM json_each($3)) AND NOT EXISTS(SELECT 1 FROM turn_node_retention r WHERE r.node_pk=n.node_pk AND r.deleting)"),
            Backend::Postgres(pool) => query!(pool, "SELECT n.id,n.payload,n.is_checkpoint AND n.parent_pk IS NOT NULL FROM turn_nodes n JOIN content_scopes s ON s.id=n.scope_id WHERE n.kind='agent' AND s.principal=$1 AND n.created_at>to_timestamp($2::bigint/1000.0) AND n.id IN (SELECT jsonb_array_elements_text($3::text::jsonb)) AND NOT n.deleting"),
        }
        .map_err(storage)?;
        rows.into_iter()
            .map(|(id, payload, packed)| {
                let payload = payload.ok_or_else(|| storage("Missing Agent Turn payload"))?;
                let head = if packed {
                    Checkpoint::decode(&payload).map_err(restore_error)?.head
                } else {
                    StoredPayload::Encoded(payload)
                };
                let descriptor = match head {
                    StoredPayload::Encoded(bytes) => {
                        crate::content_store::decode_descriptor(&bytes).map_err(storage)?
                    }
                    StoredPayload::Plain(bytes) => {
                        serde_json::from_slice(&bytes).map_err(storage)?
                    }
                };
                let definition = descriptor
                    .data
                    .get("definition_id")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| TurnUnavailable::Decode("Missing Agent Definition ID".into()))?;
                Ok((
                    TurnNodeId::new(id),
                    stravia_runtime_contract::agent::AgentDefinitionId::new(definition),
                ))
            })
            .collect()
    }

    /// 与 `materialize` 使用同一可见性规则：Principal 范围、统一保留期和未开始删除。
    /// 只查询一次 `turn_nodes`，不读取正文或祖先链。
    async fn node_kind(
        &self,
        principal: &Principal,
        id: &TurnNodeId,
    ) -> Result<TurnNodeKind, TurnUnavailable> {
        let principal = principal.continuation_key();
        let cutoff = chrono::Utc::now()
            .timestamp_millis()
            .saturating_sub(self.retention.window_millis());
        let query = "SELECT n.kind FROM turn_nodes n \
                     JOIN content_scopes s ON s.id=n.scope_id \
                     WHERE n.id=$1 AND s.principal=$2 AND n.created_at>$3 \
                     AND NOT EXISTS(SELECT 1 FROM turn_node_retention r \
                                    WHERE r.node_pk=n.node_pk AND r.deleting)";
        let kind: Option<String> = match &self.backend {
            Backend::Sqlite(pool) => {
                sqlx::query_scalar(query)
                    .bind(id.as_str())
                    .bind(&principal)
                    .bind(cutoff)
                    .fetch_optional(pool)
                    .await
            }
            Backend::Postgres(pool) => {
                sqlx::query_scalar("SELECT n.kind FROM turn_nodes n \
                     JOIN content_scopes s ON s.id=n.scope_id \
                     WHERE n.id=$1 AND s.principal=$2 AND n.created_at>to_timestamp($3::bigint/1000.0) \
                     AND NOT n.deleting")
                    .bind(id.as_str())
                    .bind(&principal)
                    .bind(cutoff)
                    .fetch_optional(pool)
                    .await
            }
        }
        .map_err(storage)?;
        match kind.as_deref() {
            Some("response") => Ok(TurnNodeKind::Response),
            Some("agent") => Ok(TurnNodeKind::Agent),
            Some("web_search") => Ok(TurnNodeKind::WebSearch),
            Some(_) => Err(storage("unknown Turn node kind")),
            None => Err(TurnUnavailable::Unavailable),
        }
    }

    #[tracing::instrument(
        target = "stravia::perf",
        name = "turn_chain.materialize",
        skip_all,
        fields(node_count = 0_u64)
    )]
    async fn materialize_in_context(
        &self,
        principal: &Principal,
        kind: TurnNodeKind,
        id: &TurnNodeId,
        context: &mut TurnReadContext,
    ) -> Result<SharedMaterializedTurnChain, TurnUnavailable> {
        context.begin_read();
        if !context.matches(principal, kind) {
            return Err(TurnUnavailable::Unavailable);
        }
        if let Some(chain) = context.get(id) {
            return Ok(chain);
        }
        let known = context.validated_ids();
        let rows = self
            .select_ancestors(principal, kind, id, Some(&known))
            .await?;
        tracing::Span::current().record("node_count", rows.len() as u64);
        self.finish_context_read(principal, kind, context, rows, std::time::Instant::now())
            .await
    }

    async fn commit(&self, commit: TurnCommit) -> Result<TurnNodeId, TurnCommitError> {
        self.commit_with_atomic_checkpoint(commit, None, None).await
    }

    #[tracing::instrument(
        target = "stravia::perf",
        name = "turn_chain.prefix.lookup",
        skip_all,
        fields(candidate_count = 0_u64)
    )]
    async fn find_reusable_prefixes(
        &self,
        principal: &Principal,
        kind: TurnNodeKind,
        query: &ReusablePrefixQuery,
    ) -> Result<Vec<ReusablePrefixCandidate>, TurnUnavailable> {
        if query.fingerprints.is_empty() {
            return Ok(Vec::new());
        }
        let principal = principal.continuation_key();
        macro_rules! select {
            ($pool:expr, $db:ty, $backend:ident, $values:literal) => {{
                let mut builder = sqlx::QueryBuilder::<$db>::new(
                    concat!("SELECT n.id,n.prefix_item_count,",completed_at!($backend)," FROM turn_nodes n WHERE n.scope_id=(SELECT id FROM content_scopes WHERE principal="),
                );
                builder.push_bind(&principal).push(") AND n.kind=").push_bind(kind.as_str())
                    .push(" AND prefix_namespace=").push_bind(&query.namespace)
                    .push(" AND ").push(live_node!($backend))
                    .push(" AND (prefix_fingerprint,prefix_item_count) IN (").push($values);
                for (index, (fingerprint, count)) in query.fingerprints.iter().enumerate() {
                    if index > 0 { builder.push(","); }
                    builder.push(concat!("(",prefix_fn!($backend),"(")).push_bind(fingerprint).push("),").push_bind(i64::from(*count)).push(")");
                }
                builder.push(")");
                if let Some(proof) = query.projection.as_ref().filter(|proof| proof.version == REUSABLE_PREFIX_PROJECTION_VERSION) {
                    // 不完整或未知版本的投影仍进入权威读取，不能凭缺失派生值排除历史。
                    builder.push(" AND (prefix_projection_version IS NULL OR prefix_projection_version<>")
                        .push_bind(i64::from(REUSABLE_PREFIX_PROJECTION_VERSION))
                        .push(" OR prefix_controls_fingerprint IS NULL OR prefix_context_fingerprint IS NULL OR (prefix_controls_fingerprint=")
                        .push(prefix_fn!($backend)).push("(").push_bind(&proof.controls_fingerprint).push(")");
                    if proof.context_fingerprints.is_empty() {
                        builder.push(" AND 1=0");
                    } else {
                        builder.push(" AND (prefix_context_fingerprint,prefix_item_count) IN (").push($values);
                        for (index, (fingerprint, count)) in proof.context_fingerprints.iter().enumerate() {
                            if index > 0 { builder.push(","); }
                            builder.push(concat!("(",prefix_fn!($backend),"(")).push_bind(fingerprint).push("),").push_bind(i64::from(*count)).push(")");
                        }
                        builder.push(")");
                    }
                    builder.push("))");
                }
                builder.push(" ORDER BY prefix_item_count DESC,prefix_completed_at DESC,n.id DESC");
                builder.build_query_as::<(String,i64,i64)>().fetch_all($pool).await
            }};
        }
        let rows = match &self.backend {
            Backend::Sqlite(pool) => select!(pool, sqlx::Sqlite, sqlite, "VALUES "),
            Backend::Postgres(pool) if query.fingerprints.len() >= PG_PREFIX_BATCH => {
                postgres_prefix_batch(
                    pool,
                    &principal,
                    kind,
                    &query.namespace,
                    PrefixLookup::Exact(query),
                )
                .await
            }
            Backend::Postgres(pool) => select!(pool, sqlx::Postgres, postgres, ""),
        }
        .map_err(read_sql("turn_chain.find_reusable_prefixes"))?;
        tracing::Span::current().record("candidate_count", rows.len() as u64);
        rows.into_iter().map(prefix_candidate).collect()
    }

    #[tracing::instrument(
        target = "stravia::perf",
        name = "turn_chain.find_reusable_prefixes_by_projection",
        skip_all,
        fields(candidate_count = 0_u64)
    )]
    async fn find_reusable_prefixes_by_projection(
        &self,
        principal: &Principal,
        kind: TurnNodeKind,
        namespace: &str,
        projection: &stravia_runtime_contract::turn_chain::ReusablePrefixProjectionQuery,
    ) -> Result<Vec<ReusablePrefixCandidate>, TurnUnavailable> {
        if projection.version != REUSABLE_PREFIX_PROJECTION_VERSION
            || projection.context_fingerprints.is_empty()
        {
            return Ok(Vec::new());
        }
        let principal = principal.continuation_key();
        macro_rules! select {
            ($pool:expr, $db:ty, $backend:ident, $values:literal) => {{
                let mut builder = sqlx::QueryBuilder::<$db>::new(
                    concat!("SELECT n.id,n.prefix_item_count,",completed_at!($backend)," FROM turn_nodes n WHERE n.scope_id=(SELECT id FROM content_scopes WHERE principal="),
                );
                builder
                    .push_bind(&principal)
                    .push(") AND n.kind=")
                    .push_bind(kind.as_str())
                    .push(" AND n.prefix_projection_version=")
                    .push_bind(i64::from(projection.version))
                    .push(" AND n.prefix_controls_fingerprint=")
                    .push(prefix_fn!($backend)).push("(").push_bind(&projection.controls_fingerprint).push(")")
                    // SQLite 无法从行值 IN 推导非空条件，需显式满足投影部分索引的谓词。
                    .push(" AND n.prefix_context_fingerprint IS NOT NULL")
                    .push(" AND (n.prefix_context_fingerprint,n.prefix_item_count) IN (")
                    .push($values);
                for (index, (fingerprint, count)) in
                    projection.context_fingerprints.iter().enumerate()
                {
                    if index > 0 {
                        builder.push(",");
                    }
                    builder
                        .push(concat!("(",prefix_fn!($backend),"("))
                        .push_bind(fingerprint)
                        .push("),")
                        .push_bind(i64::from(*count))
                        .push(")");
                }
                builder
                    .push(") AND n.prefix_namespace=")
                    .push_bind(namespace)
                    .push(" AND ").push(live_node!($backend))
                    .push(" ORDER BY n.prefix_item_count DESC,n.prefix_completed_at DESC,n.id DESC");
                builder
                    .build_query_as::<(String, i64, i64)>()
                    .fetch_all($pool)
                    .await
            }};
        }
        let rows = match &self.backend {
            Backend::Sqlite(pool) => select!(pool, sqlx::Sqlite, sqlite, "VALUES "),
            Backend::Postgres(pool) if projection.context_fingerprints.len() >= PG_PREFIX_BATCH => {
                postgres_prefix_batch(
                    pool,
                    &principal,
                    kind,
                    namespace,
                    PrefixLookup::Projection(projection),
                )
                .await
            }
            Backend::Postgres(pool) => select!(pool, sqlx::Postgres, postgres, ""),
        }
        .map_err(read_sql("turn_chain.find_reusable_prefixes_by_projection"))?;
        tracing::Span::current().record("candidate_count", rows.len() as u64);
        rows.into_iter().map(prefix_candidate).collect()
    }

    async fn list_child_prefixes(
        &self,
        principal: &Principal,
        kind: TurnNodeKind,
        parent: &TurnNodeId,
        controls_fingerprint: &str,
        limit: usize,
    ) -> Result<Vec<ReusablePrefixCandidate>, TurnUnavailable> {
        let principal = principal.continuation_key();
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        macro_rules! children {
            ($pool:expr,$backend:ident) => {
                sqlx::query_as::<_, (String, i64, i64)>(concat!("SELECT n.id,n.prefix_item_count,",completed_at!($backend)," FROM turn_nodes p \
                     JOIN turn_nodes n ON n.parent_pk=p.node_pk AND n.scope_id=p.scope_id AND n.kind=p.kind \
                     WHERE p.id=$1 AND p.kind=$2 \
                       AND p.scope_id=(SELECT id FROM content_scopes WHERE principal=$3) \
                       AND n.prefix_controls_fingerprint=",prefix_fn!($backend),"($4) \
                       AND ",live_node!($backend)," \
                     ORDER BY n.prefix_item_count DESC,n.node_pk DESC LIMIT $5"))
                    .bind(parent.as_str())
                    .bind(kind.as_str())
                    .bind(&principal)
                    .bind(controls_fingerprint)
                    .bind(limit)
                    .fetch_all($pool)
                    .await
            };
        }
        let rows = match &self.backend {
            Backend::Sqlite(pool) => children!(pool, sqlite),
            Backend::Postgres(pool) => children!(pool, postgres),
        }
        .map_err(storage)?;
        rows.into_iter()
            .map(|(id, count, completed_at)| {
                Ok(ReusablePrefixCandidate {
                    node_id: TurnNodeId::new(id),
                    item_count: u32::try_from(count).map_err(storage)?,
                    completed_at,
                })
            })
            .collect()
    }

    async fn list_recent_turn_ids(
        &self,
        principal: &Principal,
        kind: TurnNodeKind,
        since_created_at: i64,
        limit: usize,
    ) -> Result<Vec<TurnNodeId>, TurnUnavailable> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let principal = principal.continuation_key();
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows: Vec<String> = match &self.backend {
            Backend::Sqlite(pool) => sqlx::query_scalar(
                "SELECT n.id FROM turn_nodes n \
                 WHERE n.scope_id=(SELECT id FROM content_scopes WHERE principal=?) \
                   AND n.kind=? \
                   AND n.created_at>=? \
                   AND NOT EXISTS(SELECT 1 FROM turn_node_retention r WHERE r.node_pk=n.node_pk AND r.deleting) \
                 ORDER BY n.created_at DESC,n.node_pk DESC LIMIT ?",
            )
            .bind(&principal)
            .bind(kind.as_str())
            .bind(since_created_at)
            .bind(limit)
            .fetch_all(pool)
            .await
            .map_err(storage)?,
            Backend::Postgres(pool) => sqlx::query_scalar(
                "SELECT n.id FROM turn_nodes n \
                 WHERE n.scope_id=(SELECT id FROM content_scopes WHERE principal=$1) \
                   AND n.kind=$2 \
                   AND n.created_at>=to_timestamp($3::bigint/1000.0) AND NOT n.deleting \
                 ORDER BY n.created_at DESC,n.node_pk DESC LIMIT $4",
            )
            .bind(&principal)
            .bind(kind.as_str())
            .bind(since_created_at)
            .bind(limit)
            .fetch_all(pool)
            .await
            .map_err(storage)?,
        };
        Ok(rows.into_iter().map(TurnNodeId::new).collect())
    }

    async fn rebuild_prefixes(
        &self,
        namespace_prefix: &str,
        decode: &mut (
                 dyn FnMut(TurnNode, Option<i64>) -> Result<Option<ReusablePrefixMetadata>, String>
                     + Send
             ),
    ) -> Result<(), TurnUnavailable> {
        let stale = format!("{namespace_prefix}%");
        macro_rules! rebuild {
            ($pool:expr, $backend:ident, $fetch:ident, $restore:ident, $clear:ident, $update:ident, $lock:literal) => {{
                let has_stale: bool =
                    sqlx::query_scalar(prefix_rebuild_stale_exists_sql!($backend))
                        .bind(&stale)
                        .fetch_one($pool)
                        .await
                        .map_err(storage)?;
                if !has_stale {
                    return Ok(());
                }
                let mut transaction = $pool.begin_write().await.map_err(storage)?;
                if !$lock.is_empty() {
                    sqlx::query($lock)
                        .execute(&mut *transaction)
                        .await
                        .map_err(storage)?;
                }
                let mut nodes: Vec<PrefixRebuildNode> =
                    sqlx::query_as(prefix_rebuild_ancestors_sql!($backend))
                        .bind(&stale)
                        .fetch_all(&mut *transaction)
                        .await
                        .map_err(storage)?;
                let order = prefix_rebuild_order(&mut nodes);
                let unavailable: Vec<i64> = nodes
                    .iter()
                    .filter(|node| node.stale != 0 && node.state == PrefixRebuildVisit::Unavailable)
                    .map(|node| node.node_pk)
                    .collect();
                if !unavailable.is_empty() {
                    $clear(&mut transaction, &unavailable, None).await?;
                }
                let mut cache = content::UpgradeContentCache::default();
                for chunk in order.chunks(content::UPGRADE_NODE_BATCH) {
                    let stored = $fetch(&mut transaction, &nodes, chunk).await?;
                    let restored =
                        content::$restore(&mut transaction, stored, Some(&mut cache), None)
                            .await
                            .map_err(storage)?;
                    let mut to_clear = Vec::new();
                    let mut to_update = Vec::new();
                    for (&index, node) in chunk.iter().zip(restored) {
                        let metadata = &nodes[index];
                        let prefix = decode(node, metadata.completed_at)
                            .map_err(TurnUnavailable::Storage)?;
                        if metadata.stale == 0 {
                            continue;
                        }
                        let Some(prefix) = prefix else {
                            to_clear.push(metadata.node_pk);
                            continue;
                        };
                        let proof = prefix.projection.as_ref();
                        to_update.push(PrefixUpdateRow {
                            node_pk: metadata.node_pk,
                            namespace: prefix.namespace,
                            fingerprint: prefix.fingerprint,
                            item_count: i64::from(prefix.item_count),
                            projection_version: proof.map(|p| i64::from(p.version)),
                            controls_fingerprint: proof.map(|p| p.controls_fingerprint.clone()),
                            context_fingerprint: proof.map(|p| p.context_fingerprint.clone()),
                        });
                    }
                    if !to_clear.is_empty() {
                        $clear(&mut transaction, &to_clear, None).await?;
                    }
                    if !to_update.is_empty() {
                        $update(&mut transaction, &to_update, None).await?;
                    }
                }
                transaction.commit().await.map_err(storage)?;
            }};
        }
        match &self.backend {
            Backend::Sqlite(pool) => rebuild!(
                pool,
                sqlite,
                fetch_rebuild_batch_sqlite,
                restore_upgrade_cached_sqlite,
                clear_prefixes_batch_sqlite,
                update_prefixes_batch_sqlite,
                ""
            ),
            Backend::Postgres(pool) => rebuild!(
                pool,
                postgres,
                fetch_rebuild_batch_postgres,
                restore_upgrade_cached_postgres,
                clear_prefixes_batch_postgres,
                update_prefixes_batch_postgres,
                "LOCK TABLE turn_nodes IN ROW EXCLUSIVE MODE"
            ),
        }
        Ok(())
    }

    async fn sweep_history(&self, now: i64) -> Result<u64, TurnUnavailable> {
        super::gc::sweep(self, now).await.map_err(storage)
    }
}
