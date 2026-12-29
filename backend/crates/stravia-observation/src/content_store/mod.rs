//! 共享正文存储：Turn Chain、History Marker 与 Interaction Observation 平级使用
//! 同一张按 Principal 隔离、内容寻址的正文表。
//!
//! 内容只按引用判活，本模块不理解任何一方的语义，也不保存到期时间。内容身份是
//! `SHA-256(域前缀 || format || raw_bytes)`：文本单元保存原始 UTF-8，JSON 单元保存
//! 紧凑 serde JSON；`format` 计入摘要，字节相同的文本与 JSON 不会合并。`body` 经
//! `storage_codec` 编码，压缩只发生在这一层。
//!
//! 引用方删除引用时，必须在同一事务内调用 [`enqueue_unreferenced`]，把失去最后引用的
//! 内容登记进 `content_gc`；最终删除只发生在 [`sweep_sqlite`] / [`sweep_postgres`]，
//! 它在锁协议内重检历史、Observation 与 journal 的反向引用；旧迁移阶段尚无 journal
//! 表时跳过该项。写入方没有固定先后角色：先到的一方插入正文，其余
//! 方按摘要命中已有行、只写引用。摘要命中只是提示，事务内重检。

use std::collections::HashMap;
use std::sync::LazyLock;

use anyhow::{Context, ensure};
use aws_lc_rs::digest::{Context as Sha256Context, SHA256};
use bytes::Bytes;
use sqlx::{PgPool, SqlitePool};

use stravia_runtime_contract::protocol::ir::content::{ContentFormat, ContentUnitBody};

mod descriptor;
pub mod sql;
#[cfg(test)]
mod tests;

pub use descriptor::{Slot, decode_descriptor, encode_descriptor, restore_slots, validate_slots};

// 对外稳定名称：content_store::sqlite::… 与 content_store::postgres::…。
pub mod sqlite {
    pub use super::sql::read_ahead_unreferenced;
    pub use super::sql::sqlite::*;
}
pub mod postgres {
    pub use super::sql::postgres::*;
}

/// SQLite 内容回收入口；调用方已持有写租约语义。
pub async fn sweep_sqlite(pool: &SqlitePool) -> anyhow::Result<u64> {
    sql::sqlite::sweep(pool).await
}

/// PostgreSQL 内容回收入口。
pub async fn sweep_postgres(pool: &PgPool) -> anyhow::Result<u64> {
    sql::postgres::sweep(pool).await
}

/// 内容身份域前缀；与旧 `turn-content.v1` 不共享身份。
const CONTENT_DIGEST_DOMAIN: &[u8] = b"stravia.content.v1\0";

pub type ContentDigest = [u8; 32];

/// 使用 `aws-lc-rs` 硬件加速实现计算多切片 SHA-256（无 SHA-NI 的 x86_64 CPU 上仍走 AVX2 汇编）。
#[inline]
pub fn sha256_slices(chunks: &[&[u8]]) -> ContentDigest {
    let mut ctx = Sha256Context::new(&SHA256);
    for chunk in chunks {
        ctx.update(chunk);
    }
    ctx.finish()
        .as_ref()
        .try_into()
        .expect("SHA-256 digest is 32 bytes")
}

/// 向 `stravia-runtime-contract` 注册宿主侧 `aws-lc-rs` SHA-256 实现。
pub fn install_native_sha256() {
    stravia_runtime_contract::protocol::ir::canonical::register_native_sha256(sha256_slices);
}

/// 内容身份：`SHA-256(域前缀 || format_byte || raw_bytes)`。
/// 使用 `aws-lc-rs` 硬件加速实现（无 SHA-NI 的 x86_64 CPU 上仍走 AVX2 汇编）。
pub fn content_digest(format: ContentFormat, raw: &[u8]) -> ContentDigest {
    let format_byte = [format_code(format)];
    sha256_slices(&[CONTENT_DIGEST_DOMAIN, &format_byte, raw])
}

/// 正文格式的持久化编码：同时是摘要前缀字节与 `contents.format` 列的取值，
/// 数值一经写入不得改动或复用。
pub fn format_code(format: ContentFormat) -> u8 {
    match format {
        ContentFormat::Text => 0,
        ContentFormat::Json => 1,
    }
}

pub fn format_from_code(code: i64) -> Option<ContentFormat> {
    match code {
        0 => Some(ContentFormat::Text),
        1 => Some(ContentFormat::Json),
        _ => None,
    }
}

/// 一份待写入的正文。`bytes` 在 `prepare_missing` 之前是原始字节，之后是 codec 字节；
/// `encoded` 记录当前形态，陈旧的存在性提示可以在不重新序列化的前提下重建正文。
#[derive(Clone)]
pub struct Content {
    digest: ContentDigest,
    format: ContentFormat,
    raw_len: i64,
    bytes: Bytes,
    encoded: bool,
}

impl Content {
    /// 文本正文构造器，供 Observation 等引用方使用；Turn Chain 与 History Marker 已持有摘要，
    /// 走 `with_digest`。
    pub fn text(text: impl Into<String>) -> Self {
        let raw = text.into().into_bytes();
        Self::with_digest(
            content_digest(ContentFormat::Text, &raw),
            ContentFormat::Text,
            raw,
        )
    }

    /// JSON 正文构造器；`raw` 必须是紧凑 JSON 字节。
    pub fn json(raw: Vec<u8>) -> Self {
        Self::with_digest(
            content_digest(ContentFormat::Json, &raw),
            ContentFormat::Json,
            raw,
        )
    }

    /// 由共享正文单元定义产出的单元构造：文本保存原始 UTF-8，JSON 保存紧凑 serde JSON。
    /// Turn Chain、History Marker 与 Observation 对同一段正文必须得到同一份字节，
    /// 所以三方都经由这里构造，不各自重复编码。
    pub fn from_unit_body(body: ContentUnitBody<'_>) -> Self {
        match body {
            ContentUnitBody::Text(text) => Self::text(text),
            ContentUnitBody::Json(value) => Self::json(value.to_string().into_bytes()),
        }
    }

    pub fn digest(&self) -> ContentDigest {
        self.digest
    }

    pub fn format(&self) -> ContentFormat {
        self.format
    }

    /// 由调用方已计算的摘要构造，避免对同一批字节再次哈希。
    pub fn with_digest(digest: ContentDigest, format: ContentFormat, raw: Vec<u8>) -> Self {
        let raw_len = i64::try_from(raw.len()).unwrap_or(i64::MAX);
        Self {
            digest,
            format,
            raw_len,
            bytes: raw.into(),
            encoded: false,
        }
    }

    /// 释放正文；只有在调用方的事务已锁定对应行（或已写入）后才可调用。
    /// 仅返回已编码且尚未释放的存储正文；探查命中不等于正文仍然存在。
    pub fn prepared_body(&self) -> Option<(i64, &[u8])> {
        (self.encoded && !self.bytes.is_empty()).then_some((self.raw_len, self.bytes.as_ref()))
    }

    fn release(&mut self) {
        self.bytes = Bytes::new();
        self.encoded = true;
    }
}

/// 已读取的正文；文本以 UTF-8 直接返回，不经过 `serde_json`。
pub struct Body {
    pub id: i64,
    pub format: ContentFormat,
    /// 读取时已校验过的内容身份；管理端内容端点的 ETag 以它为输入。
    pub digest: ContentDigest,
    pub bytes: Vec<u8>,
}

/// 尚未解码的数据库行。迁移读取把所有权交给有界 blocking worker；
/// 普通读取仍在原路径调用同一校验，不改变缓存与读取契约。
pub type EncodedBody = (i64, Vec<u8>, i64, i64, Vec<u8>);

/// 校验编码帧、原始长度和内容摘要，返回持有正文的行；损坏或未知格式返回错误。
pub fn decode_body(
    (id, digest, format, raw_len, mut encoded): EncodedBody,
) -> anyhow::Result<Body> {
    let format = format_from_code(format).context("invalid stored content format")?;
    let raw = crate::storage_codec::decode(&encoded)?;
    ensure!(
        i64::try_from(raw.len()).unwrap_or(i64::MAX) == raw_len,
        "stored content length mismatch"
    );
    let computed = content_digest(format, &raw);
    ensure!(computed == digest.as_slice(), "damaged content");
    let bytes = match raw {
        std::borrow::Cow::Owned(bytes) => bytes,
        // RAW 帧的正文就在原缓冲区开头，只需去掉已校验的尾部。
        std::borrow::Cow::Borrowed(bytes) => {
            encoded.truncate(bytes.len());
            encoded
        }
    };
    Ok(Body {
        id,
        format,
        digest: computed,
        bytes,
    })
}

impl Body {
    pub fn text(&self) -> anyhow::Result<&str> {
        ensure!(
            self.format == ContentFormat::Text,
            "content row is not a text unit"
        );
        std::str::from_utf8(&self.bytes).context("invalid stored text content")
    }

    pub fn json(&self) -> anyhow::Result<serde_json::Value> {
        ensure!(
            self.format == ContentFormat::Json,
            "content row is not a JSON unit"
        );
        serde_json::from_slice(&self.bytes).context("invalid stored JSON content")
    }

    /// 调用方看到的 JSON 值：文本包装为字符串（保持原始 UTF-8），JSON 原样解析。
    pub fn value(&self) -> anyhow::Result<serde_json::Value> {
        match self.format {
            ContentFormat::Text => Ok(serde_json::Value::String(self.text()?.to_owned())),
            ContentFormat::Json => self.json(),
        }
    }
}

#[derive(Clone, Copy)]
pub enum LookupScope<'a> {
    Id(i64),
    Principal(&'a str),
}

/// 一次事务内可用的正文读取集合。
pub struct Bodies {
    by_id: HashMap<i64, Body>,
}

impl Bodies {
    pub fn from_rows(rows: Vec<Body>) -> Self {
        Self {
            by_id: rows.into_iter().map(|body| (body.id, body)).collect(),
        }
    }

    pub fn get(&self, id: i64) -> Option<&Body> {
        self.by_id.get(&id)
    }

    /// 按给定顺序取出全部正文；任何一个缺失都是引用悬空，返回错误而不是少拼一段。
    pub fn require(&self, ids: impl IntoIterator<Item = i64>) -> anyhow::Result<Vec<&Body>> {
        ids.into_iter()
            .map(|id| {
                self.get(id)
                    .with_context(|| format!("referenced content {id} is missing"))
            })
            .collect()
    }
}

// 等效工作量包含每帧固定开销。小批在当前任务完成，大批最多分给四个阻塞任务。
const PREPARE_WORK_UNIT: usize = 64 * 1024;
const MAX_PREPARE_WORKERS: usize = 4;
static PREPARE_WORKERS: LazyLock<usize> = LazyLock::new(|| {
    std::thread::available_parallelism()
        .map(|n| n.get().min(MAX_PREPARE_WORKERS))
        .unwrap_or(1)
});

fn encode_work(bytes: usize) -> usize {
    if bytes < crate::storage_codec::MIN_COMPRESS_BYTES {
        256
    } else {
        bytes.saturating_add(16 * 1024)
    }
}

impl Content {
    fn take_raw(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.bytes).into()
    }

    fn set_encoded(&mut self, bytes: Bytes) {
        self.bytes = bytes;
        self.encoded = true;
    }
}

/// 只压缩未命中的摘要。重复项共享编码帧，每个位置都能单独交给后续事务重检。
pub async fn prepare_missing(contents: &mut [Content], ids: &[Option<i64>]) -> anyhow::Result<()> {
    ensure!(contents.len() == ids.len(), "content id count mismatch");
    if !contents
        .iter()
        .zip(ids)
        .any(|(c, id)| id.is_none() && !c.encoded)
    {
        return Ok(());
    }
    let mut pending = Vec::new();
    let mut duplicates = Vec::new();
    let mut first = HashMap::new();
    let mut work = 0usize;
    for (i, (content, id)) in contents.iter().zip(ids).enumerate() {
        if id.is_some() {
            continue;
        }
        if contents.len() > 1 {
            let representative = *first.entry(content.digest).or_insert(i);
            if representative != i {
                if !content.encoded {
                    duplicates.push((i, representative));
                }
                continue;
            }
        }
        if !content.encoded {
            work = work.saturating_add(encode_work(content.bytes.len()));
            pending.push(i);
        }
    }
    if work <= PREPARE_WORK_UNIT {
        for i in pending {
            let bytes = crate::storage_codec::encode(contents[i].take_raw().into())?;
            contents[i].set_encoded(bytes.into());
        }
    } else {
        let workers = (work / PREPARE_WORK_UNIT)
            .min(*PREPARE_WORKERS)
            .min(pending.len());
        // 从最重的帧开始分配，避免大帧集中在同一任务。只移动字节，原位置与 SQL 锁序不变。
        if workers > 1 {
            pending.sort_unstable_by_key(|&i| std::cmp::Reverse(contents[i].bytes.len()));
        }
        let mut buckets = vec![Vec::new(); workers];
        let mut loads = [0usize; MAX_PREPARE_WORKERS];
        for i in pending {
            let target = (0..workers)
                .min_by_key(|&j| loads[j])
                .expect("nonempty work");
            let raw = contents[i].take_raw();
            loads[target] = loads[target].saturating_add(encode_work(raw.len()));
            buckets[target].push((i, raw));
        }
        let mut jobs = tokio::task::JoinSet::new();
        for mut bucket in buckets {
            jobs.spawn_blocking(move || {
                for (_, raw) in &mut bucket {
                    *raw = crate::storage_codec::encode(std::mem::take(raw).into())?;
                }
                Ok::<_, anyhow::Error>(bucket)
            });
        }
        while let Some(result) = jobs.join_next().await {
            for (i, bytes) in result.context("content preparation worker failed")?? {
                contents[i].set_encoded(bytes.into());
            }
        }
    }
    for (i, representative) in duplicates {
        let bytes = contents[representative].bytes.clone();
        contents[i].set_encoded(bytes);
    }
    Ok(())
}

/// 内容位置按摘要分组，不按摘要分配：首次出现覆盖常见的唯一情形，只有真正的重复
/// 才使用一个小溢出向量。命中只是提示，写入方仍须在事务内重检。
struct DigestPositions {
    first: HashMap<ContentDigest, usize>,
    duplicates: HashMap<ContentDigest, Vec<usize>>,
}

impl DigestPositions {
    fn new(contents: &[Content]) -> Self {
        let mut first = HashMap::with_capacity(contents.len());
        let mut duplicates: HashMap<ContentDigest, Vec<usize>> = HashMap::new();
        for (index, content) in contents.iter().enumerate() {
            match first.entry(content.digest) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(index);
                }
                std::collections::hash_map::Entry::Occupied(entry) => {
                    duplicates.entry(*entry.key()).or_default().push(index);
                }
            }
        }
        Self { first, duplicates }
    }

    fn digests(&self) -> impl Iterator<Item = ContentDigest> + '_ {
        self.first.keys().copied()
    }

    fn observe(&self, ids: &mut [Option<i64>], digest: &[u8], id: i64) -> anyhow::Result<()> {
        let digest: ContentDigest = digest.try_into().context("invalid stored content digest")?;
        if let Some(index) = self.first.get(&digest) {
            ids[*index] = Some(id);
            if let Some(indices) = self.duplicates.get(&digest) {
                for index in indices {
                    ids[*index] = Some(id);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod prepare_tests {
    use super::*;

    fn synthetic_incompressible(len: usize, seed: u64) -> Vec<u8> {
        let mut x = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            let bytes = x.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes();
            let take = (len - out.len()).min(bytes.len());
            out.extend_from_slice(&bytes[..take]);
        }
        out
    }

    #[tokio::test]
    async fn missing_and_duplicate_frames_survive_partial_hints_and_reordering()
    -> anyhow::Result<()> {
        let raws = [
            b"small".to_vec(),
            "compressed".repeat(20_000).into_bytes(),
            synthetic_incompressible(200_000, 1),
            b"small".to_vec(),
            "compressed".repeat(20_000).into_bytes(),
            synthetic_incompressible(200_000, 2),
        ];
        let mut contents: Vec<_> = raws
            .iter()
            .map(|raw| {
                Content::with_digest(
                    content_digest(ContentFormat::Text, raw),
                    ContentFormat::Text,
                    raw.clone(),
                )
            })
            .collect();
        prepare_missing(&mut contents, &[None, None, None, Some(1), None, None]).await?;
        // 提示在事务内失效，再准备先前跳过的内容。拆批、换序后每个位置仍持有完整正文。
        assert!(!contents[3].encoded);
        prepare_missing(&mut contents, &[None; 6]).await?;
        for (content, raw) in contents.into_iter().rev().zip(raws.iter().rev()) {
            assert_eq!(crate::storage_codec::decode(&content.bytes)?.as_ref(), raw);
        }
        Ok(())
    }
}
