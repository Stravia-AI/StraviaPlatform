//! 节点载荷的正文外置。一条 stored node payload 是一个 descriptor：
//! `{"data": <正文位置为 null 的载荷>, "slots": [...]}`；PG18 的 `turn_nodes.content_ids`
//! （旧库为 `turn_node_contents`）持有权威的 `ordinal -> content_id` 映射。
//!
//! 正文单元由 IR 的 [`item_content_units`] 唯一确定。带调用 ID 的薄工具信封
//! 留在 descriptor，其余条目仍用 JSON 信封槽，正文使用嵌套槽。
//! 类型化解析只用于确定位置；解析失败时整条保持不透明 JSON 单元，绝不重排或
//! 改写原字节。文本单元保存原始 UTF-8，跨协议投影文本因此可以逐字节往返。
//!
//! 槽位顺序保证父容器先于嵌套槽恢复：信封槽先于自己的子槽；vendor profile
//! 容器先于其内部槽。共享单元的恢复只在最后一次使用处移动值，其余位置克隆。

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use anyhow::{Context, ensure};
use serde::Deserialize;
use serde_json::Value;
use stravia_runtime_contract::protocol::ir::AiItem;
use stravia_runtime_contract::protocol::ir::content::{ContentFormat, item_content_units};
use stravia_runtime_contract::turn_chain::{TurnNode, TurnNodeId, TurnNodeKind, TurnReadContext};

use crate::content_store::{self, Content, ContentDigest, Slot};

pub(super) use crate::content_store::LookupScope;
pub(super) use crate::content_store::prepare_missing;

/// 数组元素是原始历史条目，内部正文由 IR 定义。
const ITEM_ARRAY_KEYS: &[&str] = &[
    "items",
    "input",
    "output",
    "messages",
    "transcript",
    "client_output",
];
/// 整段是共享配置 JSON 单元。
const SCALAR_KEYS: &[&str] = &["system", "effective_system", "instructions", "tools"];
/// vendor 容器先遍历内部槽，再整体外置；父槽排在内部槽之前。
const PROFILE_KEYS: &[&str] = &[
    "__open_responses_response_profile",
    "__open_responses_effective_request",
];

pub(crate) struct Encoded {
    pub(crate) payload: Vec<u8>,
    pub(crate) contents: Vec<Content>,
    pub(super) raw_bytes: usize,
}

// 段帧已整体解压。保留明文到恢复阶段，避免逐节点再压缩、解压。
pub(super) enum StoredPayload {
    Encoded(Vec<u8>),
    Plain(Vec<u8>),
}

pub(super) struct StoredNode {
    pub node_pk: i64,
    pub scope_id: i64,
    /// 来自已核验 Principal/kind 的节点查询；只聚合数值引用，不重复传输正文。
    pub references: Vec<[i64; 3]>,
    pub id: TurnNodeId,
    pub kind: TurnNodeKind,
    pub parent_id: Option<TurnNodeId>,
    pub payload_version: u32,
    pub payload: StoredPayload,
}

// 投影要求节点别名为 n。顺序由恢复器核验，SQL 不为每个节点建立聚合排序表。
macro_rules! reference_projection {
    (sqlite) => {
        "(SELECT json_group_array(json_array(c.scope_id,c.ordinal,c.content_id)) \
         FROM turn_node_contents c WHERE c.node_pk=n.node_pk) AS content_references"
    };
    (pg18) => {
        "n.content_ids"
    };
    (postgres) => {
        "COALESCE((SELECT json_agg(json_build_array(c.scope_id,c.ordinal,c.content_id)) \
         FROM turn_node_contents c WHERE c.node_pk=n.node_pk),'[]'::json) AS content_references"
    };
}
pub(super) use reference_projection;

fn push_pointer_token(path: &mut String, token: &str) {
    path.push('/');
    for character in token.chars() {
        match character {
            '~' => path.push_str("~0"),
            '/' => path.push_str("~1"),
            character => path.push(character),
        }
    }
}

/// 只在同一条已验证的本地父链上复用正文；不缓存数据库 ID，事务仍需锁定重检。
#[derive(Default)]
pub(crate) struct ScalarMemo {
    system: std::sync::OnceLock<MemoEntry>,
    tools: std::sync::OnceLock<MemoEntry>,
}

struct MemoEntry {
    text: Option<String>,
    raw: Vec<u8>,
    digest: ContentDigest,
}

impl ScalarMemo {
    pub(crate) fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + [self.system.get(), self.tools.get()]
                .into_iter()
                .flatten()
                .map(|e| e.raw.capacity() + e.text.as_ref().map_or(0, String::capacity))
                .sum::<usize>()
    }
}

pub(crate) struct GenerationWrite {
    pub(crate) parent: Option<std::sync::Arc<ScalarMemo>>,
    pub(crate) head: std::sync::Arc<ScalarMemo>,
}

impl GenerationWrite {
    fn scalar(
        &self,
        path: &str,
        target: &Value,
    ) -> anyhow::Result<Option<(ContentDigest, Vec<u8>)>> {
        fn slot<'a>(memo: &'a ScalarMemo, path: &str) -> &'a std::sync::OnceLock<MemoEntry> {
            match path {
                "/effective_system" => &memo.system,
                _ => &memo.tools,
            }
        }
        if !matches!(path, "/effective_system" | "/effective_request/tools") {
            return Ok(None);
        }
        let previous = self.parent.as_deref().and_then(|p| slot(p, path).get());
        let raw = match previous {
            Some(entry) if entry.text.is_some() && entry.text.as_deref() == target.as_str() => {
                entry.raw.clone()
            }
            _ => serde_json::to_vec(target)?,
        };
        // 按实际字节比较，不能把对象键顺序或浮点表示的变化当成同一份正文。
        let digest = previous.filter(|e| e.raw == raw).map_or_else(
            || content_store::content_digest(ContentFormat::Json, &raw),
            |e| e.digest,
        );
        slot(&self.head, path).get_or_init(|| MemoEntry {
            text: target.as_str().map(str::to_owned),
            raw: raw.clone(),
            digest,
        });
        Ok(Some((digest, raw)))
    }
}

#[derive(Default)]
struct Extraction {
    generation: Option<GenerationWrite>,
    slots: Vec<Slot>,
    contents: Vec<Content>,
    index: HashMap<ContentDigest, usize>,
    raw_bytes: usize,
}

impl Extraction {
    fn intern(&mut self, digest: ContentDigest, format: ContentFormat, raw: Vec<u8>) -> usize {
        let ordinal = self.contents.len();
        match self.index.entry(digest) {
            std::collections::hash_map::Entry::Occupied(entry) => return *entry.get(),
            std::collections::hash_map::Entry::Vacant(entry) => entry.insert(ordinal),
        };
        self.raw_bytes = self.raw_bytes.saturating_add(raw.len());
        self.contents
            .push(Content::with_digest(digest, format, raw));
        ordinal
    }

    fn intern_text(&mut self, text: String) -> usize {
        let digest = content_store::content_digest(ContentFormat::Text, text.as_bytes());
        self.intern(digest, ContentFormat::Text, text.into_bytes())
    }

    /// 把 `target` 序列化为紧凑 JSON 单元并置空；null 是「无内容」，保持内联。
    fn externalize_json(&mut self, target: &mut Value, path: &str) -> anyhow::Result<bool> {
        if target.is_null() {
            return Ok(false);
        }
        let (digest, raw) = match self
            .generation
            .as_ref()
            .map(|g| g.scalar(path, target))
            .transpose()?
            .flatten()
        {
            Some(cached) => cached,
            None => {
                let raw = serde_json::to_vec(&*target)?;
                (
                    content_store::content_digest(ContentFormat::Json, &raw),
                    raw,
                )
            }
        };
        let ordinal = self.intern(digest, ContentFormat::Json, raw);
        self.slots.push(Slot::json(path.to_owned(), ordinal));
        *target = Value::Null;
        Ok(true)
    }
}

/// 待外置的正文单元；信封序列化后再按顺序入槽。
enum Pending {
    Text {
        pointer: String,
        prefix: Option<String>,
        text: String,
        suffix: String,
    },
    Json {
        pointer: String,
        raw: Vec<u8>,
    },
}

/// 仅判定已抽取正文后的信封是否值得单独存储，不在此推断正文位置。
/// 大参数、扩展字段仍走共享 JSON 单元，避免在每份 descriptor 中复制。
fn inline_tool_envelope(item: &Value, bytes: usize) -> bool {
    const MAX_ENVELOPE_BYTES: usize = 1024;
    if bytes > MAX_ENVELOPE_BYTES {
        return false;
    }
    let has_call_id = |value: &Value| {
        ["call_id", "tool_call_id", "tool_use_id"]
            .iter()
            .any(|key| value.get(key).is_some_and(Value::is_string))
    };
    has_call_id(item)
        || item
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|blocks| {
                blocks.iter().any(|block| {
                    has_call_id(block)
                        || (block.get("type").and_then(Value::as_str) == Some("tool_use")
                            && block.get("id").is_some_and(Value::is_string))
                })
            })
        || item
            .pointer("/tool_calls/0/id")
            .is_some_and(Value::is_string)
}

/// 正文单元按 IR 正文规则逐个外置。类型化解析失败或没有可拆正文时，
/// 整条保持不透明 JSON 单元，原字节原样保留。
fn externalize_item(target: &mut Value, path: &str, state: &mut Extraction) -> anyhow::Result<()> {
    let mut pending = Vec::new();
    // 只有本进程刚序列化的强类型数组允许走纯文本路径。其他任意 JSON
    // （包括 vendor 内同名字段）仍需由 IR 判定，损坏条目保持不透明。
    let typed_text = state.generation.is_some()
        && path.rsplit_once('/').is_some_and(|(array, _)| {
            matches!(
                array,
                "/client_delta/messages"
                    | "/client_output"
                    | "/client_history_mutation/items"
                    | "/effective_history_mutation/items"
                    | "/effective_output/items"
            )
        })
        && target.get("content").is_some_and(Value::is_string);
    let units = if typed_text {
        vec![("/content".to_owned(), ContentFormat::Text)]
    } else if let Ok(item) = AiItem::deserialize(&*target) {
        item_content_units(&item)
            .into_iter()
            .map(|u| {
                let format = u.body.format();
                (u.pointer, format)
            })
            .collect()
    } else {
        Vec::new()
    };
    {
        for (location, format) in units {
            let Some(body) = target.pointer_mut(&location) else {
                continue;
            };
            if body.is_null() {
                continue;
            }
            let pointer = format!("{path}{location}");
            match format {
                ContentFormat::Text => {
                    let Value::String(text) = body else {
                        continue;
                    };
                    let text = std::mem::take(text);
                    *body = Value::Null;
                    // 跨协议投影文本拆成字面量加共享正文；拼接校验失败则整串存储。
                    pending.push(
                        match crate::history_marker::syntax::split_projected_text(&text) {
                            Some((prefix, text, suffix)) => Pending::Text {
                                pointer,
                                prefix: Some(prefix),
                                text,
                                suffix,
                            },
                            None => Pending::Text {
                                pointer,
                                prefix: None,
                                text,
                                suffix: String::new(),
                            },
                        },
                    );
                }
                ContentFormat::Json => {
                    pending.push(Pending::Json {
                        pointer,
                        raw: serde_json::to_vec(&body.take())?,
                    });
                }
            }
        }
    }
    let raw = serde_json::to_vec(&*target)?;
    if pending.is_empty() || !inline_tool_envelope(target, raw.len()) {
        let envelope = state.intern(
            content_store::content_digest(ContentFormat::Json, &raw),
            ContentFormat::Json,
            raw,
        );
        state.slots.push(Slot::json(path.to_owned(), envelope));
        *target = Value::Null;
    }
    for unit in pending {
        match unit {
            Pending::Text {
                pointer,
                prefix: Some(prefix),
                text,
                suffix,
            } => {
                let ordinal = state.intern_text(text);
                state
                    .slots
                    .push(Slot::concat(pointer, ordinal, prefix, suffix));
            }
            Pending::Text {
                pointer,
                prefix: None,
                text,
                ..
            } => {
                let ordinal = state.intern_text(text);
                state.slots.push(Slot::text(pointer, ordinal));
            }
            Pending::Json { pointer, raw } => {
                let digest = content_store::content_digest(ContentFormat::Json, &raw);
                let ordinal = state.intern(digest, ContentFormat::Json, raw);
                state.slots.push(Slot::json(pointer, ordinal));
            }
        }
    }
    Ok(())
}

fn walk(target: &mut Value, path: &mut String, state: &mut Extraction) -> anyhow::Result<()> {
    match target {
        Value::Object(object) => {
            for (name, child) in object.iter_mut() {
                let base = path.len();
                push_pointer_token(path, name);
                let key = name.as_str();
                if ITEM_ARRAY_KEYS.contains(&key) && child.is_array() {
                    let array = child.as_array_mut().context("history item array")?;
                    for (index, item) in array.iter_mut().enumerate() {
                        let item_base = path.len();
                        let _ = write!(path, "/{index}");
                        externalize_item(item, path.as_str(), state)?;
                        path.truncate(item_base);
                    }
                } else if SCALAR_KEYS.contains(&key) {
                    state.externalize_json(child, path.as_str())?;
                } else if PROFILE_KEYS.contains(&key) {
                    // 内部槽先被发现，但父容器必须先恢复：把容器槽移到子树之前。
                    let first = state.slots.len();
                    walk(child, path, state)?;
                    if state.externalize_json(child, path.as_str())?
                        && state.slots.len() > first + 1
                    {
                        state.slots[first..].rotate_right(1);
                    }
                } else {
                    walk(child, path, state)?;
                }
                path.truncate(base);
            }
        }
        Value::Array(array) => {
            for (index, child) in array.iter_mut().enumerate() {
                let base = path.len();
                let _ = write!(path, "/{index}");
                walk(child, path, state)?;
                path.truncate(base);
            }
        }
        _ => {}
    }
    Ok(())
}

/// 外置全部正文单元；重复正文共享一个 `Content`，每次出现保留独立槽位，
/// 因此顺序、重复、转义与 null 都能还原。
pub(crate) fn encode(payload: Value) -> anyhow::Result<Encoded> {
    encode_for_commit(payload, None)
}

pub(super) fn encode_for_commit(
    mut payload: Value,
    generation: Option<GenerationWrite>,
) -> anyhow::Result<Encoded> {
    let mut state = Extraction {
        generation,
        ..Default::default()
    };
    walk(&mut payload, &mut String::new(), &mut state)?;
    drop(state.index);
    let payload = content_store::encode_descriptor(&payload, &state.slots)?;
    // 小批直接在事务外编码，省去一次单独借连接的非权威探查。任一预算超限
    // 则先查已存摘要，避免为长历史重复压缩；两种路径都在事务内锁定重检。
    Ok(Encoded {
        payload,
        raw_bytes: state.raw_bytes,
        contents: state.contents,
    })
}

/// 已 intern 的节点与去重后的正文 ID 建引用。ID 顺序就是 descriptor
/// 的 ordinal；调用方持有写事务。两库的 UNIQUE(node_pk,content_id) 同时
/// 拒绝多个 ordinal 指向同一正文，不必为每次提交再构造一份 ID 集合。
pub(super) async fn link_sqlite(
    connection: &mut sqlx::SqliteConnection<'_>,
    node_pk: i64,
    scope_id: i64,
    ids: &[i64],
) -> anyhow::Result<()> {
    i64::try_from(ids.len()).context("history content ordinal overflow")?;
    for (base, chunk) in ids.chunks(200).enumerate() {
        let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "INSERT INTO turn_node_contents (node_pk, scope_id, ordinal, content_id) ",
        );
        query.push_values(chunk.iter().enumerate(), |mut row, (offset, id)| {
            let ordinal = base * 200 + offset;
            row.push_bind(node_pk)
                .push_bind(scope_id)
                .push_bind(ordinal as i64)
                .push_bind(*id);
        });
        query.build().execute(&mut *connection).await?;
    }
    Ok(())
}

/// 仅供 v1 旧领域 fixture 重写引用。
#[cfg(test)]
pub(super) async fn link_postgres(
    connection: &mut sqlx::PgConnection<'_>,
    node_pk: i64,
    scope_id: i64,
    ids: &[i64],
) -> anyhow::Result<()> {
    i64::try_from(ids.len()).context("history content ordinal overflow")?;
    // 每个引用只绑定一个 bigint，按 64 KiB 的 ID 批次封顶，不沿用 SQLite 的参数预算。
    const IDS_PER_BATCH: usize = 8192;
    for (base, chunk) in ids.chunks(IDS_PER_BATCH).enumerate() {
        sqlx::query(
            "INSERT INTO turn_node_contents(node_pk,scope_id,ordinal,content_id) \
             SELECT $1,$2,$3::bigint + pos - 1,id \
             FROM unnest($4::bigint[]) WITH ORDINALITY AS refs(id,pos)",
        )
        .bind(node_pk)
        .bind(scope_id)
        .bind((base * IDS_PER_BATCH) as i64)
        .bind(chunk)
        .execute(&mut *connection)
        .await?;
    }
    Ok(())
}

pub(super) async fn read_sqlite(
    connection: &mut sqlx::SqliteConnection<'_>,
    scope_id: i64,
    ids: &[i64],
) -> anyhow::Result<Vec<content_store::Body>> {
    content_store::sqlite::read(connection, scope_id, ids).await
}

pub(super) async fn read_postgres(
    connection: &mut sqlx::PgConnection<'_>,
    scope_id: i64,
    ids: &[i64],
) -> anyhow::Result<Vec<content_store::Body>> {
    content_store::postgres::read(connection, scope_id, ids).await
}

pub(super) async fn lookup_sqlite(
    connection: &mut sqlx::SqliteConnection<'_>,
    scope: LookupScope<'_>,
    contents: &[Content],
    lock: bool,
) -> anyhow::Result<Vec<Option<i64>>> {
    content_store::sqlite::lookup(connection, scope, contents, lock).await
}

pub(super) async fn lookup_postgres(
    connection: &mut sqlx::PgConnection<'_>,
    scope: LookupScope<'_>,
    contents: &[Content],
    lock: bool,
) -> anyhow::Result<Vec<Option<i64>>> {
    content_store::postgres::lookup(connection, scope, contents, lock).await
}

pub(super) async fn intern_sqlite(
    connection: &mut sqlx::SqliteConnection<'_>,
    scope_id: i64,
    contents: &mut [Content],
) -> anyhow::Result<Vec<i64>> {
    content_store::sqlite::intern(connection, scope_id, contents).await
}

pub(super) async fn intern_postgres(
    connection: &mut sqlx::PgConnection<'_>,
    scope_id: i64,
    contents: &mut [Content],
) -> anyhow::Result<Vec<i64>> {
    content_store::postgres::intern(connection, scope_id, contents).await
}

pub(super) async fn put_sqlite(
    connection: &mut sqlx::SqliteConnection<'_>,
    node_pk: i64,
    scope_id: i64,
    contents: &mut [Content],
) -> anyhow::Result<()> {
    let ids = intern_sqlite(connection, scope_id, contents).await?;
    link_sqlite(connection, node_pk, scope_id, &ids).await
}

pub(super) const INLINE_CONTENT_LIMIT: usize = 16;

#[cfg(test)]
pub(super) async fn put_legacy_postgres(
    connection: &mut sqlx::PgConnection<'_>,
    node_pk: i64,
    scope_id: i64,
    contents: &mut [Content],
) -> anyhow::Result<()> {
    let ids = intern_postgres(connection, scope_id, contents).await?;
    link_postgres(connection, node_pk, scope_id, &ids).await
}

pub(super) async fn put_postgres(
    connection: &mut sqlx::PgConnection<'_>,
    scope_id: i64,
    contents: &mut [Content],
) -> anyhow::Result<Vec<i64>> {
    // Extraction 已按摘要去重。小批在事务外备好全部正文，按摘要顺序锁定已有行、
    // 插入缺失行，再按原 ordinal 建引用。并发冲突可能在本语句快照内不可见；
    // 此时不写任何引用，交回通用 intern 用新快照重读、加锁并处理 GC 竞争。
    if !contents.is_empty()
        && contents.len() <= INLINE_CONTENT_LIMIT
        && let Some((ordinals, digests, formats, lengths, bodies)) = contents
            .iter()
            .enumerate()
            .map(|(ordinal, item)| {
                let (len, body) = item.prepared_body()?;
                Some((
                    ordinal as i64,
                    item.digest(),
                    i16::from(content_store::format_code(item.format())),
                    len,
                    body,
                ))
            })
            .collect::<Option<(Vec<_>, Vec<_>, Vec<_>, Vec<_>, Vec<_>)>>()
    {
        // 同一行迭代器拆成等长列，批量大小不再改变预编译语句文本。
        let ids: Vec<i64> = sqlx::query_scalar(
            "WITH input(ord,digest,format,raw_len,body) AS (\
                SELECT * FROM unnest($1::bigint[], $2::bytea[], $3::smallint[], $4::bigint[], $5::bytea[])\
             ), locked AS MATERIALIZED (\
                SELECT c.digest,c.id FROM contents c JOIN input i USING(digest) \
                WHERE c.scope_id=$6 AND c.gc_candidate_at IS NULL ORDER BY c.digest FOR KEY SHARE OF c\
             ), added AS (\
                INSERT INTO contents(scope_id,digest,format,raw_len,body) \
                SELECT $6,i.digest,i.format,i.raw_len,i.body FROM input i \
                WHERE NOT EXISTS (SELECT 1 FROM locked l WHERE l.digest=i.digest) ORDER BY i.digest \
                ON CONFLICT(scope_id,digest) DO UPDATE SET gc_candidate_at=NULL,gc_mark_xid=NULL \
                WHERE contents.gc_candidate_at IS NOT NULL AND contents.storage_kind=0 RETURNING digest,id\
             ), resolved AS (SELECT * FROM locked UNION ALL SELECT * FROM added) \
             SELECT r.id FROM input i JOIN resolved r USING(digest) ORDER BY i.ord",
        )
            .bind(ordinals)
            .bind(digests)
            .bind(formats)
            .bind(lengths)
            .bind(bodies)
            .bind(scope_id)
            .fetch_all(&mut *connection)
            .await?;
        if ids.len() == contents.len() {
            return Ok(ids);
        }
    }
    intern_postgres(connection, scope_id, contents).await
}

/// 恢复前的结构校验：归属、ordinal 连续、descriptor 槽位可解析。
struct RestorePlan {
    scope_id: i64,
    plans: Vec<(Value, Vec<Slot>)>,
    mappings: Vec<Vec<i64>>,
    /// 每份正文的使用次数；最后一次使用直接移动值。
    uses: HashMap<i64, usize>,
    needed: Vec<i64>,
}

/// 槽位过滤函数：返回 false 时仍核验槽位与引用完整性，但不拉取或恢复该槽正文。
pub(crate) type SlotFilter = fn(&Value, &Slot) -> bool;

/// 按 `(node_index, slot)` 判定是否拉取并恢复槽位正文的过滤闭包。
pub(crate) type ChainSlotFilter = Box<dyn Fn(usize, &Slot) -> bool>;

/// 整链槽位过滤规划函数：先解码整条祖先链骨架 `descriptors`，再返回按 `(node_index, slot)` 判定的过滤闭包。
pub(crate) type ChainSlotPlan = fn(&[&Value]) -> ChainSlotFilter;

#[derive(Clone, Copy)]
pub(crate) enum RestoreFilter {
    Slot(SlotFilter),
    Chain(ChainSlotPlan),
}

fn plan_restore_filtered(
    nodes: &mut [StoredNode],
    filter: Option<RestoreFilter>,
) -> anyhow::Result<RestorePlan> {
    let scope_id = nodes[0].scope_id;
    let mut identities = HashSet::with_capacity(nodes.len());
    let mut mappings = Vec::with_capacity(nodes.len());
    for node in nodes.iter_mut() {
        ensure!(
            identities.insert(node.node_pk),
            "duplicate history node identity"
        );
        ensure!(node.scope_id == scope_id, "history node scope mismatch");
        let mut references = std::mem::take(&mut node.references);
        references.sort_unstable_by_key(|reference| reference[1]);
        let mut mapping = Vec::with_capacity(references.len());
        for [row_scope, ordinal, content_id] in references {
            ensure!(scope_id == row_scope, "history content scope mismatch");
            let ordinal = usize::try_from(ordinal).context("invalid history content ordinal")?;
            ensure!(
                ordinal == mapping.len(),
                "non-contiguous history content ordinal"
            );
            mapping.push(content_id);
        }
        mappings.push(mapping);
    }

    let mut descriptors = Vec::with_capacity(nodes.len());
    for node in nodes.iter_mut() {
        let payload = std::mem::replace(&mut node.payload, StoredPayload::Encoded(Vec::new()));
        descriptors.push(match payload {
            StoredPayload::Encoded(bytes) => content_store::decode_descriptor(&bytes)?,
            StoredPayload::Plain(bytes) => serde_json::from_slice(&bytes)?,
        });
    }

    let chain_matcher = match filter {
        Some(RestoreFilter::Chain(plan)) => {
            let data_refs: Vec<&Value> = descriptors.iter().map(|d| &d.data).collect();
            Some(plan(&data_refs))
        }
        _ => None,
    };

    let mut plans = Vec::with_capacity(descriptors.len());
    let mut uses: HashMap<i64, usize> = HashMap::new();
    for (index, descriptor) in descriptors.into_iter().enumerate() {
        let mapping = &mappings[index];
        let mut seen = vec![false; mapping.len()];
        let mut kept = Vec::with_capacity(descriptor.slots.len());
        for slot in descriptor.slots {
            ensure!(
                slot.ordinal < mapping.len(),
                "history slot ordinal out of range"
            );
            seen[slot.ordinal] = true;
            let keep = match (&filter, &chain_matcher) {
                (Some(RestoreFilter::Slot(slot_filter)), _) => slot_filter(&descriptor.data, &slot),
                (_, Some(matcher)) => matcher(index, &slot),
                _ => true,
            };
            if keep {
                *uses.entry(mapping[slot.ordinal]).or_default() += 1;
                kept.push(slot);
            }
        }
        ensure!(
            seen.iter().all(|referenced| *referenced),
            "unreferenced history content ordinal"
        );
        plans.push((descriptor.data, kept));
    }
    let mut needed: Vec<i64> = uses.keys().copied().collect();
    needed.sort_unstable();
    Ok(RestorePlan {
        scope_id,
        plans,
        mappings,
        uses,
        needed,
    })
}

enum RestoredContent {
    Owned(Value),
    Shared(std::sync::Arc<Value>),
}

impl RestoredContent {
    fn as_value(&self) -> &Value {
        match self {
            Self::Owned(value) => value,
            Self::Shared(value) => value,
        }
    }

    fn into_value(self) -> Value {
        match self {
            Self::Owned(value) => value,
            Self::Shared(value) => std::sync::Arc::unwrap_or_clone(value),
        }
    }
}

fn into_body_value(body: content_store::Body) -> anyhow::Result<Value> {
    match body.format {
        ContentFormat::Text => Ok(Value::String(
            String::from_utf8(body.bytes).context("invalid stored text content")?,
        )),
        ContentFormat::Json => body.json(),
    }
}

/// 把读取到的正文并入缓存。文本正文在缓存中表示为 `Value::String`，
/// 值本身仍是原始 UTF-8，不做 JSON 转义。
fn load_bodies(
    loaded: &mut HashMap<i64, RestoredContent>,
    bodies: Vec<content_store::Body>,
    context: &mut Option<&mut TurnReadContext>,
) -> anyhow::Result<()> {
    for body in bodies {
        let id = body.id;
        let value = into_body_value(body)?;
        let admit = context
            .as_deref()
            .is_some_and(|context| context.admission_open());
        let restored = if admit {
            let value = std::sync::Arc::new(value);
            let bytes = crate::memory::json_retained_bytes(&value)
                .saturating_add(std::mem::size_of::<(i64, (std::sync::Arc<Value>, usize))>())
                .saturating_add(2 * std::mem::size_of::<usize>());
            context
                .as_deref_mut()
                .expect("open content admission")
                .stage_content(id, value.clone(), bytes);
            RestoredContent::Shared(value)
        } else {
            RestoredContent::Owned(value)
        };
        loaded.insert(id, restored);
    }
    Ok(())
}

fn restore_payload(
    data: &mut Value,
    slots: &[Slot],
    mapping: &[i64],
    uses: &mut HashMap<i64, usize>,
    loaded: &mut HashMap<i64, RestoredContent>,
) -> anyhow::Result<()> {
    content_store::restore_slots(data, slots, |ordinal| {
        let content_id = *mapping
            .get(ordinal)
            .context("history slot ordinal out of range")?;
        let remaining = uses
            .get_mut(&content_id)
            .context("missing history content")?;
        ensure!(*remaining > 0, "history content use underflow");
        *remaining -= 1;
        if *remaining == 0 {
            Ok(loaded
                .remove(&content_id)
                .context("missing history content")?
                .into_value())
        } else {
            Ok(loaded
                .get(&content_id)
                .context("missing history content")?
                .as_value()
                .clone())
        }
    })
}

fn apply_plan(
    nodes: Vec<StoredNode>,
    plan: RestorePlan,
    loaded: &mut HashMap<i64, RestoredContent>,
) -> anyhow::Result<Vec<TurnNode>> {
    let RestorePlan {
        plans,
        mappings,
        mut uses,
        needed,
        ..
    } = plan;
    for id in &needed {
        ensure!(loaded.contains_key(id), "missing history content");
    }
    let mut restored = Vec::with_capacity(nodes.len());
    for ((stored, (mut data, slots)), mapping) in nodes.into_iter().zip(plans).zip(mappings) {
        restore_payload(&mut data, &slots, &mapping, &mut uses, loaded)?;
        restored.push(TurnNode {
            id: stored.id,
            kind: stored.kind,
            parent_id: stored.parent_id,
            payload_version: stored.payload_version,
            payload: data,
        });
    }
    Ok(restored)
}

macro_rules! restore_backend {
    ($read:ident, $restore:ident, $restore_context_filtered:ident, $conn:ty) => {
        pub(super) async fn $restore(
            connection: &mut $conn,
            nodes: Vec<StoredNode>,
        ) -> anyhow::Result<Vec<TurnNode>> {
            $restore_context_filtered(connection, nodes, None, None, |node, _| Ok(node)).await
        }

        /// 节点和 ordinal 映射来自同一条已核验归属的查询；只按缺失数值 ID
        /// 批读正文，每份正文验证后再恢复，避免共享引用重复传输大正文。
        /// 允许通过 `RestoreFilter` 跳过调用方不需要的槽位正文（仍核验引用完整性）。
        pub(super) async fn $restore_context_filtered<T>(
            connection: &mut $conn,
            mut nodes: Vec<StoredNode>,
            mut context: Option<&mut TurnReadContext>,
            filter: Option<RestoreFilter>,
            mut finish: impl FnMut(TurnNode, Option<&TurnReadContext>) -> anyhow::Result<T> + Send,
        ) -> anyhow::Result<Vec<T>> {
            if nodes.is_empty() {
                return Ok(Vec::new());
            }
            let plan = plan_restore_filtered(&mut nodes, filter)?;
            let mut loaded: HashMap<i64, RestoredContent> = HashMap::with_capacity(plan.needed.len());
            if let Some(context) = context.as_deref() {
                for id in &plan.needed {
                    if let Some(value) = context.cached_content(*id) {
                        loaded.insert(
                            *id,
                            RestoredContent::Shared(value),
                        );
                    }
                }
            }
            let missing: Vec<i64> = plan
                .needed
                .iter()
                .copied()
                .filter(|id| !loaded.contains_key(id))
                .collect();
            let read_count = missing.len();
            let bodies = $read(connection, plan.scope_id, &missing).await?;
            load_bodies(&mut loaded, bodies, &mut context)?;
            let nodes = apply_plan(nodes, plan, &mut loaded)?;
            let mut output = Vec::with_capacity(nodes.len());
            for node in nodes {
                output.push(finish(node, context.as_deref())?);
            }
            tracing::info!(target: "stravia::perf", content_read_count = read_count,
                reference_count = read_count, "turn_chain.content.restore");
            Ok(output)
        }
    };
}
restore_backend!(
    read_sqlite,
    restore_sqlite,
    restore_sqlite_context_filtered,
    sqlx::SqliteConnection<'_>
);
restore_backend!(
    read_postgres,
    restore_postgres,
    restore_postgres_context_filtered,
    sqlx::PgConnection<'_>
);

/// 迁移只保留当前节点批次；不能让调用方意外把整库送入 blocking 队列。
pub(super) const UPGRADE_NODE_BATCH: usize = 128;
/// 沿用共享正文 GC 的 8 MiB 工作批次；超大单元独占一批，不拒绝合法大正文。
const UPGRADE_CONTENT_BYTES: usize = 8 * 1024 * 1024;
/// 跨批共享正文缓存的逻辑字节预算；共享 system / tools 等只解码一次，超预算整清。
const UPGRADE_CACHE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Default)]
pub(super) struct UpgradeContentCache {
    entries: HashMap<(i64, i64), std::sync::Arc<Value>>,
    bytes: usize,
}

impl UpgradeContentCache {
    fn get(&self, scope_id: i64, id: i64) -> Option<std::sync::Arc<Value>> {
        self.entries.get(&(scope_id, id)).cloned()
    }

    fn insert(&mut self, scope_id: i64, id: i64, value: std::sync::Arc<Value>) {
        let entry_bytes = crate::memory::json_retained_bytes(&value);
        if entry_bytes > UPGRADE_CACHE_BYTES / 2 {
            return;
        }
        if self.bytes.saturating_add(entry_bytes) > UPGRADE_CACHE_BYTES {
            self.entries.clear();
            self.bytes = 0;
        }
        if self.entries.insert((scope_id, id), value).is_none() {
            self.bytes = self.bytes.saturating_add(entry_bytes);
        }
    }
}

/// 同时在途的 blocking 工作至多为可用 CPU 数且不超过 8；输入所有权只移动，
/// 不为每个 worker 克隆整个节点批次。序号在完成时恢复，不依赖任务调度顺序。
pub(crate) async fn upgrade_cpu<T: Send + 'static, U: Send + 'static>(
    jobs: Vec<T>,
    work: fn(T) -> anyhow::Result<U>,
) -> anyhow::Result<Vec<U>> {
    let workers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(8);
    let mut pending = jobs.into_iter().enumerate();
    let mut running = tokio::task::JoinSet::new();
    let mut completed = Vec::new();
    loop {
        while running.len() < workers {
            let Some((index, job)) = pending.next() else {
                break;
            };
            running.spawn_blocking(move || work(job).map(|value| (index, value)));
        }
        let Some(result) = running.join_next().await else {
            break;
        };
        completed.push(result.context("joining retention restore worker")??);
    }
    completed.sort_unstable_by_key(|(index, _)| *index);
    Ok(completed.into_iter().map(|(_, value)| value).collect())
}

type UpgradeNode = (usize, Vec<StoredNode>, RestorePlan);

fn plan_upgrade_node(
    (index, node, filter): (usize, StoredNode, Option<SlotFilter>),
) -> anyhow::Result<UpgradeNode> {
    let mut nodes = vec![node];
    let plan = plan_restore_filtered(&mut nodes, filter.map(RestoreFilter::Slot))?;
    Ok((index, nodes, plan))
}

fn decode_upgrade_body(row: content_store::EncodedBody) -> anyhow::Result<(i64, RestoredContent)> {
    let body = content_store::decode_body(row)?;
    let id = body.id;
    let value = into_body_value(body)?;
    Ok((id, RestoredContent::Shared(std::sync::Arc::new(value))))
}

fn apply_upgrade_node(
    (index, nodes, plan, mut loaded): (
        usize,
        Vec<StoredNode>,
        RestorePlan,
        HashMap<i64, RestoredContent>,
    ),
) -> anyhow::Result<(usize, TurnNode)> {
    let node = apply_plan(nodes, plan, &mut loaded)?
        .pop()
        .context("missing restored history node")?;
    Ok((index, node))
}

macro_rules! restore_upgrade_backend {
    ($restore:ident, $restore_cached:ident, $backend:ident, $conn:ty) => {
        /// 启动迁移专用：单连接读取、按 scope 共享去重、CPU 有界多核恢复。
        /// 调用方持迁移锁；不使用运行期 TurnReadContext，不创建连接或 writer。
        pub(super) async fn $restore(
            connection: &mut $conn,
            nodes: Vec<StoredNode>,
        ) -> anyhow::Result<Vec<TurnNode>> {
            $restore_cached(connection, nodes, None, None).await
        }

        /// 启动迁移与前缀重建专用：支持跨批共享正文缓存与按槽位过滤。
        pub(super) async fn $restore_cached(
            connection: &mut $conn,
            nodes: Vec<StoredNode>,
            mut cache: Option<&mut UpgradeContentCache>,
            filter: Option<SlotFilter>,
        ) -> anyhow::Result<Vec<TurnNode>> {
            if nodes.is_empty() {
                return Ok(Vec::new());
            }
            ensure!(
                nodes.len() <= UPGRADE_NODE_BATCH,
                "upgrade node batch too large"
            );
            let mut identities = HashSet::with_capacity(nodes.len());
            for node in &nodes {
                ensure!(
                    identities.insert(node.node_pk),
                    "duplicate history node identity"
                );
            }
            let planned = upgrade_cpu(
                nodes
                    .into_iter()
                    .enumerate()
                    .map(|(index, node)| (index, node, filter))
                    .collect(),
                plan_upgrade_node,
            )
            .await?;
            let mut scopes: HashMap<i64, Vec<UpgradeNode>> = HashMap::new();
            for node in planned {
                scopes.entry(node.2.scope_id).or_default().push(node);
            }
            let mut jobs = Vec::new();
            for (scope_id, nodes) in scopes {
                let mut needed: Vec<i64> = nodes
                    .iter()
                    .flat_map(|(_, _, plan)| plan.needed.iter().copied())
                    .collect();
                needed.sort_unstable();
                needed.dedup();
                let mut loaded = HashMap::with_capacity(needed.len());
                let mut missing = Vec::new();
                for id in needed {
                    if let Some(value) = cache.as_deref().and_then(|c| c.get(scope_id, id)) {
                        loaded.insert(id, RestoredContent::Shared(value));
                    } else {
                        missing.push(id);
                    }
                }
                if !missing.is_empty() {
                    let lengths = content_store::$backend::lengths(connection, &missing).await?;
                    let mut ids = missing.into_iter().peekable();
                    while ids.peek().is_some() {
                        let mut chunk = Vec::new();
                        let mut bytes = 0usize;
                        while let Some(&id) = ids.peek() {
                            let length = *lengths.get(&id).context("missing history content")?;
                            let length =
                                usize::try_from(length).context("invalid stored content length")?;
                            if !chunk.is_empty()
                                && (chunk.len() == 256
                                    || bytes.saturating_add(length) > UPGRADE_CONTENT_BYTES)
                            {
                                break;
                            }
                            chunk.push(id);
                            ids.next();
                            bytes = bytes.saturating_add(length);
                        }
                        let encoded = content_store::$backend::read_upgrade_encoded(
                            connection, scope_id, &chunk,
                        )
                        .await?;
                        for (id, body) in upgrade_cpu(encoded, decode_upgrade_body).await? {
                            if let (Some(cache), RestoredContent::Shared(value)) =
                                (cache.as_deref_mut(), &body)
                            {
                                cache.insert(scope_id, id, value.clone());
                            }
                            loaded.insert(id, body);
                        }
                    }
                }
                for (index, nodes, plan) in nodes {
                    let mut contents = HashMap::with_capacity(plan.needed.len());
                    for id in &plan.needed {
                        let value = loaded.get(id).context("missing history content")?;
                        let RestoredContent::Shared(value) = value else {
                            anyhow::bail!("unshared upgrade content");
                        };
                        contents.insert(*id, RestoredContent::Shared(value.clone()));
                    }
                    jobs.push((index, nodes, plan, contents));
                }
                // 只保留各消费节点的 Arc；最后使用者可直接移动正文。
                drop(loaded);
            }
            let mut restored = upgrade_cpu(jobs, apply_upgrade_node).await?;
            restored.sort_unstable_by_key(|(index, _)| *index);
            Ok(restored.into_iter().map(|(_, node)| node).collect())
        }
    };
}

restore_upgrade_backend!(
    restore_upgrade_sqlite,
    restore_upgrade_cached_sqlite,
    sqlite,
    sqlx::SqliteConnection<'_>
);
restore_upgrade_backend!(
    restore_upgrade_postgres,
    restore_upgrade_cached_postgres,
    postgres,
    sqlx::PgConnection<'_>
);

#[cfg(test)]
mod envelope_tests {
    use super::*;
    use crate::history_marker::syntax;
    use crate::turn_chain::{Principal, SqlTurnChainStore, TurnChainStore, TurnCommit};
    use serde_json::json;

    #[tokio::test]
    #[ignore = "pg18"]
    async fn pg18_thin_tool_envelopes_share_bodies_and_round_trip() -> anyhow::Result<()> {
        let db = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[]).await?;
        let pool = sqlx::PgPool::from_native(db.pool().primary().clone());
        let store = SqlTurnChainStore::postgres(
            pool.clone(),
            crate::history_retention::HistoryRetention::for_tests(),
        );
        let text: Vec<_> = (0..1000)
            .map(|i| json!({"role":"user","content":format!("text-{i}")}))
            .collect();
        let mut tools = Vec::new();
        for i in 0..500 {
            let id = format!("call-{i}");
            tools.push(json!({"role":"assistant","content":[{"type":"tool_use","id":id,"name":"lookup","input":{"i":i}}]}));
            tools.push(if i % 2 == 0 {
                json!({"role":"tool","tool_call_id":id,"content":format!("result-{i}")})
            } else {
                json!({"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":{"result":i}}]})
            });
        }
        let projected = syntax::render_text_projection_span(&syntax::new_reference(), 0, "shared");
        let mixed = vec![
            json!({"role":"tool","tool_call_id":"a","content":projected}),
            json!({"role":"tool","tool_call_id":"b","content":"shared"}),
            json!({"role":"tool","call_id":"c","content":"shared"}),
            json!({"role":"assistant","tool_calls":[{"id":"d","name":"lookup","arguments":"{}"}],"content":"shared"}),
            json!({"role":"assistant","content":[{"type":"tool_use","id":"e","name":"lookup","input":{}},{"type":"text","text":"shared"}]}),
            json!({"role":"invalid","tool_call_id":"bad","content":"shared","unknown":[null,42]}),
            json!({"role":"tool","tool_call_id":"large","content":"shared","extra":"x".repeat(2048)}),
        ];
        for (name, items, expected) in [
            ("text", text, 1001),
            ("tools", tools, 1000),
            // 投影与普通正文共享一行；损坏条目和大信封各占一行。
            ("mixed", mixed, 3),
        ] {
            let principal = Principal::new(name);
            let id = TurnNodeId::agent();
            let payload = json!({"messages":items});
            store
                .commit(TurnCommit {
                    atomic_checkpoint_id: None,
                    id: id.clone(),
                    kind: TurnNodeKind::Agent,
                    parent_id: None,
                    principal: principal.clone(),
                    payload_version: 1,
                    payload: payload.clone(),
                    marker_references: Vec::new(),
                    redaction_references: Vec::new(),
                    compaction_record_ids: Vec::new(),
                    reusable_prefix: None,
                })
                .await?;
            let restored = store
                .materialize(&principal, TurnNodeKind::Agent, &id)
                .await?;
            assert_eq!(
                serde_json::to_vec(&restored[0].payload)?,
                serde_json::to_vec(&payload)?
            );
            let (count, nodes): (i64, i64) = sqlx::query_as(
                "SELECT (SELECT count(*) FROM contents WHERE scope_id=s.id), \
                        (SELECT count(*) FROM turn_nodes WHERE scope_id=s.id) \
                 FROM content_scopes s WHERE s.principal=$1",
            )
            .bind(principal.continuation_key())
            .fetch_one(&pool)
            .await?;
            eprintln!("{name}: {count} contents, {nodes} turn_nodes");
            assert_eq!((count, nodes), (expected, 1), "{name}");
        }
        db.cleanup().await
    }
}

#[cfg(test)]
mod upgrade_tests {
    use super::*;

    async fn database() -> anyhow::Result<sqlx::SqliteConnection<'static>> {
        let mut connection = sqlx::SqliteConnection::connect("sqlite::memory:").await?;
        sqlx::query(
            "CREATE TABLE contents (id INTEGER PRIMARY KEY, scope_id INTEGER NOT NULL, \
             digest BLOB NOT NULL, format INTEGER NOT NULL, raw_len INTEGER NOT NULL, body BLOB NOT NULL)",
        )
        .execute(&mut connection)
        .await?;
        Ok(connection)
    }

    async fn body(
        connection: &mut sqlx::SqliteConnection<'_>,
        id: i64,
        scope_id: i64,
        text: &str,
    ) -> anyhow::Result<()> {
        let digest = content_store::content_digest(ContentFormat::Text, text.as_bytes());
        let encoded = crate::storage_codec::encode(text.as_bytes().into())?;
        sqlx::query(
            "INSERT INTO contents (id,scope_id,digest,format,raw_len,body) VALUES (?,?,?,0,?,?)",
        )
        .bind(id)
        .bind(scope_id)
        .bind(digest.to_vec())
        .bind(text.len() as i64)
        .bind(encoded)
        .execute(&mut *connection)
        .await?;
        Ok(())
    }

    fn node(node_pk: i64, scope_id: i64, content_id: i64) -> anyhow::Result<StoredNode> {
        Ok(StoredNode {
            node_pk,
            scope_id,
            references: vec![[scope_id, 0, content_id]],
            id: TurnNodeId::new(format!("upgrade-{node_pk}")),
            kind: TurnNodeKind::Response,
            parent_id: None,
            payload_version: 1,
            payload: StoredPayload::Encoded(content_store::encode_descriptor(
                &serde_json::json!({"first": null, "second": null}),
                &[
                    Slot::text("/first".to_owned(), 0),
                    Slot::text("/second".to_owned(), 0),
                ],
            )?),
        })
    }

    #[tokio::test]
    async fn upgrade_preserves_order_scopes_shared_content_and_large_units() -> anyhow::Result<()> {
        let mut connection = database().await?;
        let large = "中".repeat(UPGRADE_CONTENT_BYTES / 3 + 1);
        body(&mut connection, 1, 10, "shared\n😀").await?;
        body(&mut connection, 2, 20, &large).await?;
        let restored = restore_upgrade_sqlite(
            &mut connection,
            vec![node(3, 10, 1)?, node(1, 20, 2)?, node(2, 10, 1)?],
        )
        .await?;
        for ((restored, id), text) in restored
            .iter()
            .zip(["upgrade-3", "upgrade-1", "upgrade-2"])
            .zip(["shared\n😀", large.as_str(), "shared\n😀"])
        {
            assert_eq!(restored.id.as_str(), id);
            assert_eq!(
                restored.payload,
                serde_json::json!({"first": text, "second": text})
            );
        }
        assert!(
            restore_upgrade_sqlite(&mut connection, Vec::new())
                .await?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn upgrade_rejects_corrupt_references_and_bodies() -> anyhow::Result<()> {
        let mut connection = database().await?;
        body(&mut connection, 1, 10, "verified").await?;
        let mut wrong_scope = node(1, 10, 1)?;
        wrong_scope.references[0][0] = 20;
        assert!(
            restore_upgrade_sqlite(&mut connection, vec![wrong_scope])
                .await
                .is_err()
        );
        let mut wrong_ordinal = node(1, 10, 1)?;
        wrong_ordinal.references[0][1] = 1;
        assert!(
            restore_upgrade_sqlite(&mut connection, vec![wrong_ordinal])
                .await
                .is_err()
        );
        // A self-consistent reference row still cannot read another scope's body.
        assert!(
            restore_upgrade_sqlite(&mut connection, vec![node(1, 20, 1)?])
                .await
                .is_err()
        );
        assert!(
            restore_upgrade_sqlite(&mut connection, vec![node(1, 10, 1)?, node(1, 10, 1)?],)
                .await
                .is_err()
        );
        for corruption in [
            "UPDATE contents SET format = 99 WHERE id = 1",
            "UPDATE contents SET raw_len = raw_len + 1 WHERE id = 1",
            "UPDATE contents SET body = x'00' WHERE id = 1",
        ] {
            sqlx::query(corruption).execute(&mut connection).await?;
            assert!(
                restore_upgrade_sqlite(&mut connection, vec![node(1, 10, 1)?])
                    .await
                    .is_err(),
                "{corruption}"
            );
            sqlx::query("DELETE FROM contents")
                .execute(&mut connection)
                .await?;
            body(&mut connection, 1, 10, "verified").await?;
        }
        sqlx::query("UPDATE contents SET digest = zeroblob(32) WHERE id = 1")
            .execute(&mut connection)
            .await?;
        let error = restore_upgrade_sqlite(&mut connection, vec![node(1, 10, 1)?])
            .await
            .err()
            .context("damaged body accepted")?;
        assert!(error.to_string().contains("damaged content"), "{error:#}");
        Ok(())
    }
}
