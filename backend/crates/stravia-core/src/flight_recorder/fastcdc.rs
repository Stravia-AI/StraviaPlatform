//! 零新增生产依赖的 Gear-hash FastCDC 分块、带主体域分隔的 SHA-256 摘要、
//! Base64 高熵媒体直存快速路径与全局有界（8 MiB）LRU 内容寻址索引。

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};

use aws_lc_rs::digest::{Context as Sha256Context, SHA256};

/// 触发 FastCDC 分块的最小载荷字节数（4 KiB）。
pub(crate) const FASTCDC_MIN_INPUT: usize = 4 * 1024;
/// FastCDC 最小块（4 KiB）。
pub(crate) const FASTCDC_MIN_CHUNK: usize = 4 * 1024;
/// FastCDC 平均目标块大小（8 KiB，位于 8~16 KiB 区间）。
pub(crate) const FASTCDC_AVG_CHUNK: usize = 8 * 1024;
/// FastCDC 最大块（32 KiB）。
pub(crate) const FASTCDC_MAX_CHUNK: usize = 32 * 1024;

/// 全局 CAS 内存索引硬预算（8 MiB）；仅存摘要到位置映射，绝不缓存原始字节。
pub(crate) const CAS_INDEX_BUDGET_BYTES: usize = 8 * 1024 * 1024;
/// 每条索引项的保守逻辑开销估计（32B key + 位置元数据 + HashMap/队列负载）。
const CAS_ENTRY_ESTIMATED_BYTES: usize = 96;
/// 允许缓存的最大索引条目数。
pub(crate) const CAS_INDEX_MAX_ENTRIES: usize = CAS_INDEX_BUDGET_BYTES / CAS_ENTRY_ESTIMATED_BYTES;

/// 本地 CAS 摘要域前缀，与数据库 `stravia.content.v1\0` 隔离。
const FR_CAS_DIGEST_DOMAIN: &[u8] = b"stravia.fr.cas.v1\0";

/// 触发 Zstd 压缩的最小字节数。
const MIN_ZSTD_BYTES: usize = 128;

/// 跳过 Zstd 压缩的 Base64 高熵载荷最小字节数（2 KiB）。
const MIN_HIGH_ENTROPY_BASE64_BYTES: usize = 2 * 1024;

/// 块编码标记。
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChunkCodec {
    Raw = 0,
    Zstd = 1,
}

impl ChunkCodec {
    pub(crate) fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Raw),
            1 => Some(Self::Zstd),
            _ => None,
        }
    }
}

/// 确定性 Gear 哈希查找表（由固定 SplitMix64 种子在编译期生成，零运行时初始化开销）。
const GEAR_TABLE: [u64; 256] = {
    let mut table = [0u64; 256];
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut i = 0usize;
    while i < 256 {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        table[i] = z ^ (z >> 31);
        i += 1;
    }
    table
};

// 归一化 FastCDC 掩码：平均 8 KiB（13 bits）；[MIN, AVG) 使用 14-bit 掩码，[AVG, MAX) 使用 12-bit 掩码。
const MASK_S: u64 = 0x0000_d903_0353_0000; // 14 bits set
const MASK_L: u64 = 0x0000_d900_0353_0000; // 12 bits set

/// 按 Gear-hash FastCDC 将字节切片切分为确定性内容定义块边界 `(start, end)`。
/// 小于 4 KiB 的输入直接返回单一完整块，不额外切分。
pub(crate) fn chunk_boundaries(data: &[u8]) -> Vec<(usize, usize)> {
    if data.is_empty() {
        return Vec::new();
    }
    if data.len() < FASTCDC_MIN_INPUT {
        return vec![(0, data.len())];
    }
    let mut chunks = Vec::with_capacity(data.len() / FASTCDC_AVG_CHUNK + 1);
    let mut start = 0usize;
    while start < data.len() {
        let remaining = data.len() - start;
        if remaining <= FASTCDC_MIN_CHUNK {
            chunks.push((start, data.len()));
            break;
        }
        let normal_size = remaining.min(FASTCDC_AVG_CHUNK);
        let max_size = remaining.min(FASTCDC_MAX_CHUNK);
        let slice = &data[start..start + max_size];
        let mut fp: u64 = 0;
        let mut pos = FASTCDC_MIN_CHUNK;
        let mut cut = max_size;

        while pos < normal_size {
            fp = (fp << 1).wrapping_add(GEAR_TABLE[slice[pos] as usize]);
            if (fp & MASK_S) == 0 {
                cut = pos + 1;
                break;
            }
            pos += 1;
        }
        if cut == max_size {
            while pos < max_size {
                fp = (fp << 1).wrapping_add(GEAR_TABLE[slice[pos] as usize]);
                if (fp & MASK_L) == 0 {
                    cut = pos + 1;
                    break;
                }
                pos += 1;
            }
        }
        chunks.push((start, start + cut));
        start += cut;
    }
    chunks
}

/// 带主体（Principal）域分隔的 SHA-256 块摘要，防止跨主体去重侧信道。
/// `principal_scope` 为空时用于无主体平台操作（如 `process_crash` 或 `platform_op`）。
#[inline]
pub(crate) fn cas_chunk_digest(principal_scope: &str, raw: &[u8]) -> [u8; 32] {
    let mut ctx = Sha256Context::new(&SHA256);
    ctx.update(FR_CAS_DIGEST_DOMAIN);
    ctx.update(principal_scope.as_bytes());
    ctx.update(&[0]);
    ctx.update(raw);
    ctx.finish()
        .as_ref()
        .try_into()
        .expect("SHA-256 digest is 32 bytes")
}

/// 检测载荷是否为高熵 Base64 媒体数据（如 data URI 内联图片/音频/PDF 或纯 Base64 大块）。
/// 命中时仍参与跨轮内容寻址去重，但跳过 Zstd 压缩以节省后台 CPU。
pub(crate) fn is_high_entropy_base64(bytes: &[u8]) -> bool {
    let payload = if bytes.starts_with(b"data:") {
        // data:<mime>;base64,<payload>
        let Some(comma) = bytes.iter().take(128).position(|&b| b == b',') else {
            return false;
        };
        if !bytes[..comma].windows(7).any(|w| w == b";base64") {
            return false;
        }
        &bytes[comma + 1..]
    } else {
        bytes
    };
    if payload.len() < MIN_HIGH_ENTROPY_BASE64_BYTES {
        return false;
    }
    // 采样前 512 字节与尾部 256 字节，判断字符集与唯一字节数，O(1) 开销。
    let sample_head = &payload[..payload.len().min(512)];
    let sample_tail = &payload[payload.len().saturating_sub(256)..];
    let mut seen = [false; 256];
    let mut unique = 0usize;
    for &b in sample_head.iter().chain(sample_tail.iter()) {
        if !(b.is_ascii_alphanumeric()
            || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_' | b'\r' | b'\n'))
        {
            return false;
        }
        if !seen[b as usize] {
            seen[b as usize] = true;
            unique += 1;
        }
    }
    // 真正随机/压缩过的 Base64 媒体（JPEG/PNG/WebP/MP3/PDF）512B 内通常出现 >= 50 种字符。
    unique >= 48
}

thread_local! {
    static FR_COMPRESSOR: RefCell<Option<zstd::bulk::Compressor<'static>>> = const { RefCell::new(None) };
    static FR_DECOMPRESSOR: RefCell<Option<zstd::bulk::Decompressor<'static>>> = const { RefCell::new(None) };
}

/// 按规则编码单个 CAS 块：
/// - `skip_compression == true`（高熵 Base64 媒体快速路径）或小于 128B：直接以 `RAW` 存储。
/// - 否则使用 `zstd(level=1)` 压缩，仅当压缩后更小时存 `ZSTD`，否则退回 `RAW`。
pub(crate) fn compress_chunk(raw: &[u8], skip_compression: bool) -> (ChunkCodec, Vec<u8>) {
    if skip_compression || raw.len() < MIN_ZSTD_BYTES {
        return (ChunkCodec::Raw, raw.to_vec());
    }
    let compressed = FR_COMPRESSOR.with(|cell| -> Option<Vec<u8>> {
        let mut state = cell.borrow_mut();
        if state.is_none() {
            let mut compressor = zstd::bulk::Compressor::new(1).ok()?;
            compressor
                .set_parameter(zstd::zstd_safe::CParameter::ChecksumFlag(true))
                .ok()?;
            *state = Some(compressor);
        }
        let bound = zstd::zstd_safe::compress_bound(raw.len());
        let mut out = Vec::with_capacity(bound);
        state.as_mut()?.compress_to_buffer(raw, &mut out).ok()?;
        Some(out)
    });
    match compressed {
        Some(out) if out.len() < raw.len() => (ChunkCodec::Zstd, out),
        _ => (ChunkCodec::Raw, raw.to_vec()),
    }
}

/// 解码单个 CAS 块并验证原始长度。
pub(crate) fn decompress_chunk<'a>(
    codec: ChunkCodec,
    stored: &'a [u8],
    raw_len: usize,
) -> std::io::Result<Cow<'a, [u8]>> {
    match codec {
        ChunkCodec::Raw => {
            if stored.len() != raw_len {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "raw cas chunk length mismatch",
                ));
            }
            Ok(Cow::Borrowed(stored))
        }
        ChunkCodec::Zstd => {
            let decoded = FR_DECOMPRESSOR.with(|cell| -> std::io::Result<Vec<u8>> {
                let mut state = cell.borrow_mut();
                if state.is_none() {
                    *state = Some(
                        zstd::bulk::Decompressor::new()
                            .map_err(|e| std::io::Error::other(e.to_string()))?,
                    );
                }
                let mut out = Vec::with_capacity(raw_len);
                state
                    .as_mut()
                    .expect("decompressor initialized")
                    .decompress_to_buffer(stored, &mut out)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                Ok(out)
            })?;
            if decoded.len() != raw_len {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "decompressed cas chunk length mismatch",
                ));
            }
            Ok(Cow::Owned(decoded))
        }
    }
}

/// 单个 CAS 块的磁盘物理位置（Rolling 桶内偏移）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CasLocation {
    RollingBucket {
        bucket_id: i64,
        offset: u64,
        stored_len: u32,
        raw_len: u32,
        codec: ChunkCodec,
    },
}

/// 全局固定预算（默认 8 MiB）LRU 哈希索引；只保留 `digest -> CasLocation`，不保存原始字节。
pub(crate) struct BoundedCasIndex {
    max_entries: usize,
    entries: HashMap<[u8; 32], (CasLocation, u64)>,
    order: VecDeque<([u8; 32], u64)>,
    tick: u64,
}

impl Default for BoundedCasIndex {
    fn default() -> Self {
        Self::with_capacity(CAS_INDEX_MAX_ENTRIES)
    }
}

impl BoundedCasIndex {
    pub(crate) fn with_capacity(max_entries: usize) -> Self {
        let max_entries = max_entries.max(1);
        Self {
            max_entries,
            entries: HashMap::new(),
            order: VecDeque::new(),
            tick: 0,
        }
    }

    pub(crate) fn get(&mut self, digest: &[u8; 32]) -> Option<CasLocation> {
        let loc = self.entries.get(digest).map(|(loc, _)| *loc)?;
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some(entry) = self.entries.get_mut(digest) {
            entry.1 = tick;
        }
        self.order.push_back((*digest, tick));
        self.compact_order_if_needed();
        Some(loc)
    }

    pub(crate) fn insert(&mut self, digest: [u8; 32], location: CasLocation) {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        self.entries.insert(digest, (location, tick));
        self.order.push_back((digest, tick));
        while self.entries.len() > self.max_entries {
            self.evict_oldest();
        }
        self.compact_order_if_needed();
    }

    /// 滚动桶被整桶淘汰时，从索引中移除指向该桶的全部条目。
    pub(crate) fn remove_bucket(&mut self, expired_bucket_id: i64) {
        self.entries.retain(|_, (loc, _)| {
            !matches!(
                loc,
                CasLocation::RollingBucket { bucket_id, .. } if *bucket_id == expired_bucket_id
            )
        });
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.tick = 0;
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    fn evict_oldest(&mut self) {
        while let Some((digest, seen_tick)) = self.order.pop_front() {
            if let Some((_, current_tick)) = self.entries.get(&digest)
                && *current_tick == seen_tick
            {
                self.entries.remove(&digest);
                return;
            }
        }
    }

    fn compact_order_if_needed(&mut self) {
        if self.order.len() > self.max_entries.saturating_mul(4) {
            let entries = &self.entries;
            self.order
                .retain(|(digest, tick)| entries.get(digest).is_some_and(|(_, cur)| cur == tick));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fastcdc_preserves_shared_chunks_after_prefix_or_suffix_append() {
        let mut base = Vec::with_capacity(64 * 1024);
        let mut x: u64 = 0x1234_5678_9abc_def0;
        for _ in 0..(64 * 1024) {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
            base.push((x >> 56) as u8);
        }
        let mut extended = base.clone();
        extended.extend_from_slice(b"appended user turn message with extra context");

        let c1: Vec<_> = chunk_boundaries(&base)
            .into_iter()
            .map(|(s, e)| cas_chunk_digest("p1", &base[s..e]))
            .collect();
        let c2: Vec<_> = chunk_boundaries(&extended)
            .into_iter()
            .map(|(s, e)| cas_chunk_digest("p1", &extended[s..e]))
            .collect();

        // 末尾追加消息后，前面的全部完整块应完全命中去重。
        assert!(c1.len() >= 3);
        let shared = c1.iter().filter(|d| c2.contains(d)).count();
        assert!(
            shared >= c1.len() - 1,
            "expected at least {} shared chunks, got {}",
            c1.len() - 1,
            shared
        );
    }

    #[test]
    fn cas_digest_is_isolated_by_principal_scope() {
        let payload = b"same prompt content across two principals";
        assert_ne!(
            cas_chunk_digest("principal-a", payload),
            cas_chunk_digest("principal-b", payload)
        );
    }

    #[test]
    fn high_entropy_base64_skips_zstd_while_text_compresses() {
        let mut raw_media = vec![0u8; 4096];
        let mut x: u64 = 0xfeed_face_cafe_babe;
        for byte in &mut raw_media {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *byte = (x >> 56) as u8;
        }
        use base64::Engine as _;
        let encoded = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&raw_media)
        );
        assert!(is_high_entropy_base64(encoded.as_bytes()));
        let (codec, stored) = compress_chunk(encoded.as_bytes(), true);
        assert_eq!(codec, ChunkCodec::Raw);
        assert_eq!(stored, encoded.as_bytes());

        let repetitive = "hello stravia flight recorder ".repeat(200);
        assert!(!is_high_entropy_base64(repetitive.as_bytes()));
        let (codec, stored) = compress_chunk(repetitive.as_bytes(), false);
        assert_eq!(codec, ChunkCodec::Zstd);
        assert!(stored.len() < repetitive.len() / 5);
        let restored = decompress_chunk(codec, &stored, repetitive.len()).unwrap();
        assert_eq!(restored.as_ref(), repetitive.as_bytes());
    }

    #[test]
    fn bounded_cas_index_evicts_lru_and_drops_expired_buckets() {
        let mut index = BoundedCasIndex::with_capacity(2);
        let d1 = cas_chunk_digest("p", b"1");
        let d2 = cas_chunk_digest("p", b"2");
        let d3 = cas_chunk_digest("p", b"3");
        let loc = |bucket_id| CasLocation::RollingBucket {
            bucket_id,
            offset: 0,
            stored_len: 10,
            raw_len: 10,
            codec: ChunkCodec::Raw,
        };
        index.insert(d1, loc(1));
        index.insert(d2, loc(1));
        assert!(index.get(&d1).is_some()); // d1 becomes MRU
        index.insert(d3, loc(2)); // evicts d2
        assert_eq!(index.len(), 2);
        assert!(index.get(&d2).is_none());
        assert!(index.get(&d1).is_some());
        assert!(index.get(&d3).is_some());

        index.remove_bucket(1);
        assert_eq!(index.len(), 1);
        assert!(index.get(&d1).is_none());
        assert!(index.get(&d3).is_some());
    }
}
