//! 双层飞行记录器存储引擎（1 小时 10 分钟分桶 Rolling 热池 + Error Pinned 固化区）。
//!
//! 架构不变量：
//! - 热路径只通过单一有界非阻塞通道入队轻量值对象，零全局互斥锁、零同步序列化、零 `fsync`。
//! - 所有归并、正文摘要回指、FastCDC、SHA-256、Zstd 压缩、桶写入与错误固化都在独立后台 OS 线程执行，
//!   不占用 Tokio 异步执行器。
//! - Rolling 热池不设硬容量上限，严格按 10 分钟分桶、1 小时窗口整桶淘汰，全程不碰共享数据库锁。
//! - Pinned 固化区按原子临时文件 + `fsync` + 重命名发布；`InferenceRun` / `RejectedRequest`
//!   随数据库归属对象存活直至删除，`PlatformOp` 遵循 `log_retention_days` 并按 `(domain, subject_id)` 封顶 20 条。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use stravia_runtime_contract::protocol::ir::content::ContentFormat;
use tokio::sync::{mpsc, oneshot};

use crate::content_store::ContentDigest;
use crate::interaction_observation::{TraceManifest, WirePayload};

use super::checkpoints::{DecisionCheckpoint, ErrorCause, LinkedPlatformOpRef, RuntimeSnapshot};
use super::crash::{CRASHES_SUBDIR, CrashRecord, drain_pending_crashes};
use super::fastcdc::{
    BoundedCasIndex, CasLocation, ChunkCodec, FASTCDC_MIN_INPUT, cas_chunk_digest,
    chunk_boundaries, compress_chunk, decompress_chunk, is_high_entropy_base64,
};
use super::frame::{
    CasChunkRef, ContentLookup, ContentRefBody, ContentRefMeta, PendingStreamBlock, RawTraceEvent,
    StoredFrame, StoredHeaders, StoredPayload, StreamCoalescer, decode_binary_frame,
    encode_binary_frame, restore_content_refs, restore_content_refs_and_cas,
    substitute_with_lookup,
};
use super::redaction::RedactionMode;
use super::ring_tracing::{RingLogEntry, snapshot_for_error};

/// 10 分钟滚动桶时长（毫秒）。
pub const ROLLING_BUCKET_MS: i64 = 10 * 60 * 1000;
/// 1 小时滚动保留窗口（毫秒）。
pub const ROLLING_RETENTION_MS: i64 = 60 * 60 * 1000;
/// `PlatformOp` 单个 `(domain, subject_id)` 最多保留的固化错误条数。
pub const PLATFORM_OP_SUBJECT_CAP: usize = 20;
/// 推理错误固化时最多回溯同 `interaction_id` 的紧邻前序 Run 个数。
pub const MAX_PREDECESSOR_CONTEXT_RUNS: usize = 2;
/// 单条载荷捕获上限（64 MiB）。
pub const WIRE_CAPTURE_LIMIT_BYTES: usize = 64 * 1024 * 1024;
/// 后台通道容量（单向非阻塞 `try_send`）。
const CHANNEL_CAPACITY: usize = 4096;

const ROLLING_SUBDIR: &str = "rolling";
const PINNED_SUBDIR: &str = "pinned";
const PINNED_CAS_SUBDIR: &str = "cas";
const PINNED_TRACES_SUBDIR: &str = "traces";
const PINNED_MANIFESTS_SUBDIR: &str = "manifests";
const ROLLING_CAS_MAGIC: [u8; 2] = *b"SC";
const PINNED_MANIFEST_SCHEMA_VERSION: u32 = 4;

pub const REASON_WRITER_OVERFLOW: &str = "writer_overflow";
pub const REASON_STORAGE_ERROR: &str = "storage_error";
pub const REASON_WIRE_CAPTURE_LIMIT: &str = "wire_capture_limit";
pub const REASON_DEBUG_DATA_CLEARED: &str = "debug_data_cleared";
pub const REASON_RECOVERED_ATTEMPT_TRIMMED: &str = "recovered_attempt_trimmed";

/// 统一 `OperationTrace` 归属模型（覆盖推理运行、被拒请求与全平台操作）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TraceOwner {
    InferenceRun {
        interaction_id: Option<String>,
        run_id: String,
    },
    RejectedRequest {
        rejection_id: String,
    },
    PlatformOp {
        domain: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subject_id: Option<String>,
        op_id: String,
    },
}

/// 触发错误固化（Error Promotion）的原因。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PromotionReason {
    FailedRequest,
    RejectedRequest,
    RecoveredRequest,
    ObservationGap,
    PlatformError,
    LinkedCascade,
    ContextPredecessor,
}

impl PromotionReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::FailedRequest => "failed_request",
            Self::RejectedRequest => "rejected_request",
            Self::RecoveredRequest => "recovered_request",
            Self::ObservationGap => "observation_gap",
            Self::PlatformError => "platform_error",
            Self::LinkedCascade => "linked_cascade",
            Self::ContextPredecessor => "context_predecessor",
        }
    }
}

/// 写入 `pinned/manifests/<trace_id>.json` 的不可变固化清单。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PinnedManifest {
    pub schema_version: u32,
    pub trace_id: String,
    pub owner: TraceOwner,
    pub status: String,
    pub bytes_written: u64,
    pub event_count: u64,
    pub reasons: Vec<String>,
    pub created_at: i64,
    pub completed_at: Option<i64>,
    pub pinned_at: i64,
    /// `InferenceRun` / `RejectedRequest` 为 `None`（随数据库归属对象存活）；
    /// `PlatformOp` 为 `Some(pinned_at + log_retention_days)`。
    pub expires_at: Option<i64>,
    pub promotion_reason: PromotionReason,
    pub runtime_snapshot: RuntimeSnapshot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub error_chain: Vec<ErrorCause>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linked_ops: Vec<LinkedPlatformOpRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checkpoints: Vec<DecisionCheckpoint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tracing_window: Vec<RingLogEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cas_digests: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

impl PinnedManifest {
    pub fn to_trace_manifest(&self) -> TraceManifest {
        TraceManifest {
            trace_id: self.trace_id.clone(),
            enabled: true,
            status: self.status.clone(),
            bytes_written: self.bytes_written,
            event_count: self.event_count,
            reasons: self.reasons.clone(),
        }
    }
}

/// 错误固化参数。
pub struct PinRequest {
    pub trace_id: String,
    pub owner: TraceOwner,
    pub reason: PromotionReason,
    pub pinned_at: i64,
    pub expires_at: Option<i64>,
    pub runtime_snapshot: RuntimeSnapshot,
    pub error_fingerprint: Option<String>,
    pub error_chain: Vec<ErrorCause>,
    pub linked_ops: Vec<LinkedPlatformOpRef>,
    pub linked_run_id: Option<String>,
    pub subject_name: Option<String>,
    pub summary_message: Option<String>,
    pub http_status: Option<u16>,
    pub error_code: Option<String>,
    /// 仅当 `reason == RecoveredRequest` 时使用：保留失败尝试的 ID 集合，过滤掉成功尝试的长流式输出。
    pub failed_attempt_ids: Option<HashSet<String>>,
    /// 固化瞬间未受当前 `interaction_id` 数据库引用保护的 `Content Store` 正文补存表（`digest_hex -> raw_bytes`）。
    pub unprotected_contents: HashMap<String, Vec<u8>>,
    /// 若需要一并固化同交互中最近 1 小时内的紧邻前序 Run（最多 2 个）。
    pub predecessor_trace_ids: Vec<(String, String)>, // (trace_id, run_id)
    /// 附带给 ring tracing 截取用的 provider_id。
    pub provider_id_hint: Option<String>,
}

/// 某条 Trace 的只读物理快照（用于 Debug Bundle 导出）。
#[derive(Debug, Clone)]
pub struct FlightTraceSnapshot {
    pub bytes: u64,
    pub frames: Vec<StoredFrame>,
    pub cas_locations: HashMap<String, SnapshotCasSource>,
}

impl FlightTraceSnapshot {
    pub(crate) fn runtime_snapshot(&self) -> Option<&RuntimeSnapshot> {
        self.frames.iter().rev().find_map(|frame| match frame {
            StoredFrame::Checkpoint {
                checkpoint: DecisionCheckpoint::RuntimeSnapshot { runtime_snapshot },
                ..
            } => Some(runtime_snapshot.as_ref()),
            _ => None,
        })
    }
}

#[derive(Debug, Clone)]
pub enum SnapshotCasSource {
    RollingBucket {
        path: PathBuf,
        offset: u64,
        stored_len: u32,
        raw_len: u32,
        codec: ChunkCodec,
    },
    PinnedFile {
        path: PathBuf,
        raw_len: u32,
        codec: ChunkCodec,
    },
}

/// Rolling 池中每条 Trace 的内存索引项。
#[derive(Debug, Clone)]
struct RollingTraceMeta {
    trace_id: String,
    owner: TraceOwner,
    principal: String,
    created_at: i64,
    completed_at: Option<i64>,
    buckets: BTreeSet<i64>,
    bytes_written: u64,
    event_count: u64,
    status: String,
    reasons: Vec<String>,
    content_refs: Vec<ContentRefMeta>,
}

/// 单个正在追加写入的 10 分钟 Rolling 桶。
struct ActiveRollingBucket {
    bucket_id: i64,
    dat: BufWriter<File>,
    idx: BufWriter<File>,
    dat_offset: u64,
    idx_bytes: u64,
    dirty_bytes: usize,
}

impl ActiveRollingBucket {
    fn open(rolling_dir: &Path, bucket_id: i64) -> io::Result<Self> {
        let dat_path = rolling_dir.join(format!("bucket-{bucket_id}.dat"));
        let idx_path = rolling_dir.join(format!("bucket-{bucket_id}.idx"));
        let dat_file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&dat_path)?;
        let idx_file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&idx_path)?;
        let dat_offset = dat_file.metadata()?.len();
        let idx_bytes = idx_file.metadata()?.len();
        Ok(Self {
            bucket_id,
            dat: BufWriter::with_capacity(64 * 1024, dat_file),
            idx: BufWriter::with_capacity(16 * 1024, idx_file),
            dat_offset,
            idx_bytes,
            dirty_bytes: 0,
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        #[cfg(feature = "test-support")]
        if self.dirty_bytes > 0 {
            crate::storage_test_faults::inject_io("debug")?;
        }
        self.dat.flush()?;
        self.idx.flush()?;
        self.dirty_bytes = 0;
        Ok(())
    }

    /// 将一个 Rolling CAS 块追加写入当前桶的数据文件，返回载荷偏移与写入字节数。
    fn write_cas_chunk(
        &mut self,
        digest: &[u8; 32],
        codec: ChunkCodec,
        raw_len: u32,
        stored: &[u8],
    ) -> io::Result<(u64, u64)> {
        let mut header = [0u8; 43];
        header[0..2].copy_from_slice(&ROLLING_CAS_MAGIC);
        header[2] = codec as u8;
        header[3..7].copy_from_slice(&raw_len.to_le_bytes());
        header[7..11].copy_from_slice(&(stored.len() as u32).to_le_bytes());
        header[11..43].copy_from_slice(digest);
        self.dat.write_all(&header)?;
        let payload_offset = self.dat_offset + 43;
        self.dat.write_all(stored)?;
        let written = (43 + stored.len()) as u64;
        self.dat_offset += written;
        self.dirty_bytes += written as usize;
        Ok((payload_offset, written))
    }

    /// 将一个紧凑二进制帧追加写入当前桶的数据文件与索引文件。
    fn write_frame(&mut self, trace_id: &str, frame: &StoredFrame) -> io::Result<(u64, u64)> {
        let encoded = encode_binary_frame(trace_id, frame)?;
        let offset = self.dat_offset;
        let len = encoded.len() as u64;
        self.dat.write_all(&encoded)?;
        self.dat_offset += len;
        let idx_line = format!(
            "{trace_id} {offset} {len} {} {}\n",
            frame.sequence(),
            frame.max_sequence()
        );
        self.idx.write_all(idx_line.as_bytes())?;
        let idx_len = idx_line.len() as u64;
        self.idx_bytes += idx_len;
        self.dirty_bytes += encoded.len() + idx_line.len();
        if self.dirty_bytes >= 64 * 1024 {
            self.flush()?;
        }
        Ok((len, len + idx_len))
    }
}

/// 活动 Trace 的无锁原子状态（由热路径持有，不加互斥锁）。
pub struct FlightTraceState {
    pub clear_generation: u64,
    pub redaction_mode: RedactionMode,
    pub principal: String,
    pub queued_sequence: AtomicI64,
    pub bytes_written: AtomicU64,
    pub event_count: AtomicU64,
    pub stopped: AtomicBool,
    pub finished: AtomicBool,
    pub reasons: dashmap::DashSet<String>,
    pub protected: crate::interaction_observation::ProtectedSecrets,
    /// 本轮已知的数据库 `Content Store` 正文摘要集合（只增不删，后台线程按需读取）。
    pub known_content_digests: parking_lot::RwLock<HashSet<ContentDigest>>,
    /// 已登记的 `Artifact` 摘要引用表（`sha256 -> stravia-artifact://...`），供后台工作线程复用。
    pub known_artifacts: parking_lot::RwLock<HashMap<[u8; 32], String>>,
    /// 本次运行捕获到的关联平台操作。
    pub linked_ops: parking_lot::Mutex<Vec<LinkedPlatformOpRef>>,
    runtime_snapshot: parking_lot::Mutex<RuntimeSnapshot>,
    /// 关联的推理运行 ID（仅 `TraceOwner::InferenceRun` 存在），用于自动标注检查点与错误链。
    pub run_id: parking_lot::RwLock<Option<String>>,
}

/// 发往后台 `stravia-flight-recorder` OS 线程的命令。
enum WorkerMsg {
    Create {
        trace_id: String,
        owner: TraceOwner,
        principal: String,
        created_at: i64,
        state: Arc<FlightTraceState>,
    },
    UpdateOwner {
        trace_id: String,
        owner: TraceOwner,
    },
    Record {
        trace_id: Arc<str>,
        state: Arc<FlightTraceState>,
        max_json_bytes: Arc<AtomicUsize>,
        event: Box<RawTraceEvent>,
        recorded_at: i64,
    },
    Flush {
        trace_id: Arc<str>,
        response: oneshot::Sender<io::Result<()>>,
    },
    Finish {
        trace_id: Arc<str>,
        state: Arc<FlightTraceState>,
        completed_at: i64,
        response: oneshot::Sender<io::Result<()>>,
    },
    Snapshot {
        trace_id: String,
        through_sequence: i64,
        response: oneshot::Sender<io::Result<FlightTraceSnapshot>>,
    },
    ReadPrefixDiagnostics {
        trace_id: String,
        response: oneshot::Sender<Vec<DecisionCheckpoint>>,
    },
    Pin {
        request: Box<PinRequest>,
        response: oneshot::Sender<io::Result<PinnedManifest>>,
    },
    ContentRefsOf {
        trace_id: String,
        response: oneshot::Sender<Vec<ContentRefMeta>>,
    },
    SweepRolling {
        now_ms: i64,
        response: oneshot::Sender<io::Result<u64>>,
    },
    SweepPlatformOps {
        now_ms: i64,
        response: oneshot::Sender<io::Result<u64>>,
    },
    UpdatePlatformRetention {
        retention_days: u32,
        response: oneshot::Sender<io::Result<()>>,
    },
    DeleteByOwners {
        interaction_ids: HashSet<String>,
        rejection_ids: HashSet<String>,
        response: oneshot::Sender<io::Result<u64>>,
    },
    SweepOrphans {
        live_interaction_ids: HashSet<String>,
        live_rejection_ids: HashSet<String>,
        response: oneshot::Sender<io::Result<u64>>,
    },
    ClearAll {
        response: oneshot::Sender<io::Result<()>>,
    },
    IngestCrash {
        crash: CrashRecord,
        retention_days: u32,
        response: oneshot::Sender<io::Result<PinnedManifest>>,
    },
    Shutdown {
        response: oneshot::Sender<()>,
    },
}

/// 跨线程可读的共享只读索引快照（供 Admin API 与 Bundle 导出零等待查询）。
#[derive(Default)]
struct SharedIndex {
    #[cfg(test)]
    next_pin: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    rolling_traces: HashMap<String, RollingTraceMeta>,
    rolling_by_run: HashMap<String, String>,
    rolling_by_rejection: HashMap<String, String>,
    rolling_by_interaction: HashMap<String, Vec<(i64, String, String)>>, // interaction_id -> [(created_at, trace_id, run_id)]
    pinned_manifests: HashMap<String, PinnedManifest>,
    pinned_by_run: HashMap<String, String>,
    pinned_by_rejection: HashMap<String, String>,
    pinned_by_op: HashMap<String, String>,
}

impl SharedIndex {
    fn insert_pinned(&mut self, manifest: PinnedManifest) {
        match &manifest.owner {
            TraceOwner::InferenceRun { run_id, .. } => {
                self.pinned_by_run
                    .insert(run_id.clone(), manifest.trace_id.clone());
            }
            TraceOwner::RejectedRequest { rejection_id } => {
                self.pinned_by_rejection
                    .insert(rejection_id.clone(), manifest.trace_id.clone());
            }
            TraceOwner::PlatformOp { op_id, .. } => {
                self.pinned_by_op
                    .insert(op_id.clone(), manifest.trace_id.clone());
            }
        }
        self.pinned_manifests
            .insert(manifest.trace_id.clone(), manifest);
    }

    fn remove_pinned(&mut self, trace_id: &str) -> Option<PinnedManifest> {
        let removed = self.pinned_manifests.remove(trace_id)?;
        match &removed.owner {
            TraceOwner::InferenceRun { run_id, .. } => {
                self.pinned_by_run.remove(run_id);
            }
            TraceOwner::RejectedRequest { rejection_id } => {
                self.pinned_by_rejection.remove(rejection_id);
            }
            TraceOwner::PlatformOp { op_id, .. } => {
                self.pinned_by_op.remove(op_id);
            }
        }
        Some(removed)
    }

    fn insert_rolling(&mut self, meta: RollingTraceMeta) {
        match &meta.owner {
            TraceOwner::InferenceRun {
                interaction_id,
                run_id,
            } => {
                self.rolling_by_run
                    .insert(run_id.clone(), meta.trace_id.clone());
                if let Some(iid) = interaction_id {
                    let list = self.rolling_by_interaction.entry(iid.clone()).or_default();
                    if !list.iter().any(|(_, tid, _)| tid == &meta.trace_id) {
                        list.push((meta.created_at, meta.trace_id.clone(), run_id.clone()));
                    }
                }
            }
            TraceOwner::RejectedRequest { rejection_id } => {
                self.rolling_by_rejection
                    .insert(rejection_id.clone(), meta.trace_id.clone());
            }
            TraceOwner::PlatformOp { .. } => {}
        }
        self.rolling_traces.insert(meta.trace_id.clone(), meta);
    }

    fn update_rolling_owner(&mut self, trace_id: &str, owner: TraceOwner) {
        let Some(meta) = self.rolling_traces.get_mut(trace_id) else {
            return;
        };
        let old_owner = std::mem::replace(&mut meta.owner, owner.clone());
        let created_at = meta.created_at;
        match old_owner {
            TraceOwner::InferenceRun {
                interaction_id,
                run_id,
            } => {
                if self
                    .rolling_by_run
                    .get(&run_id)
                    .is_some_and(|tid| tid == trace_id)
                {
                    self.rolling_by_run.remove(&run_id);
                }
                if let Some(iid) = interaction_id
                    && let Some(list) = self.rolling_by_interaction.get_mut(&iid)
                {
                    list.retain(|(_, tid, _)| tid != trace_id);
                    if list.is_empty() {
                        self.rolling_by_interaction.remove(&iid);
                    }
                }
            }
            TraceOwner::RejectedRequest { rejection_id } => {
                if self
                    .rolling_by_rejection
                    .get(&rejection_id)
                    .is_some_and(|tid| tid == trace_id)
                {
                    self.rolling_by_rejection.remove(&rejection_id);
                }
            }
            TraceOwner::PlatformOp { .. } => {}
        }
        match owner {
            TraceOwner::InferenceRun {
                interaction_id,
                run_id,
            } => {
                self.rolling_by_run
                    .insert(run_id.clone(), trace_id.to_owned());
                if let Some(iid) = interaction_id {
                    let list = self.rolling_by_interaction.entry(iid).or_default();
                    if !list.iter().any(|(_, tid, _)| tid == trace_id) {
                        list.push((created_at, trace_id.to_owned(), run_id));
                    }
                }
            }
            TraceOwner::RejectedRequest { rejection_id } => {
                self.rolling_by_rejection
                    .insert(rejection_id, trace_id.to_owned());
            }
            TraceOwner::PlatformOp { .. } => {}
        }
    }

    fn remove_rolling(&mut self, trace_id: &str) {
        if let Some(removed) = self.rolling_traces.remove(trace_id) {
            match removed.owner {
                TraceOwner::InferenceRun {
                    interaction_id,
                    run_id,
                } => {
                    if self
                        .rolling_by_run
                        .get(&run_id)
                        .is_some_and(|tid| tid == trace_id)
                    {
                        self.rolling_by_run.remove(&run_id);
                    }
                    if let Some(iid) = interaction_id
                        && let Some(list) = self.rolling_by_interaction.get_mut(&iid)
                    {
                        list.retain(|(_, id, _)| id != trace_id);
                        if list.is_empty() {
                            self.rolling_by_interaction.remove(&iid);
                        }
                    }
                }
                TraceOwner::RejectedRequest { rejection_id } => {
                    if self
                        .rolling_by_rejection
                        .get(&rejection_id)
                        .is_some_and(|tid| tid == trace_id)
                    {
                        self.rolling_by_rejection.remove(&rejection_id);
                    }
                }
                TraceOwner::PlatformOp { .. } => {}
            }
        }
    }

    fn remove_rolling_bucket(&mut self, expired_bucket_id: i64) {
        let mut expired_traces = Vec::new();
        for (tid, meta) in &mut self.rolling_traces {
            meta.buckets.remove(&expired_bucket_id);
            if meta.buckets.is_empty() {
                expired_traces.push(tid.clone());
            }
        }
        for tid in expired_traces {
            if let Some(removed) = self.rolling_traces.remove(&tid) {
                match removed.owner {
                    TraceOwner::InferenceRun {
                        interaction_id,
                        run_id,
                    } => {
                        self.rolling_by_run.remove(&run_id);
                        if let Some(iid) = interaction_id
                            && let Some(list) = self.rolling_by_interaction.get_mut(&iid)
                        {
                            list.retain(|(_, id, _)| id != &tid);
                            if list.is_empty() {
                                self.rolling_by_interaction.remove(&iid);
                            }
                        }
                    }
                    TraceOwner::RejectedRequest { rejection_id } => {
                        self.rolling_by_rejection.remove(&rejection_id);
                    }
                    TraceOwner::PlatformOp { .. } => {}
                }
            }
        }
    }
}

/// 飞行记录器共享内核句柄。
#[derive(Clone)]
pub struct FlightRecorderEngine {
    inner: Arc<EngineInner>,
}

struct EngineInner {
    tx: mpsc::Sender<WorkerMsg>,
    index: Arc<parking_lot::RwLock<SharedIndex>>,
    rolling_bytes: Arc<AtomicU64>,
    pinned_bytes: Arc<AtomicU64>,
    clear_generation: Arc<AtomicU64>,
    available: bool,
    #[cfg(feature = "test-support")]
    wire_capture_limit_bytes: usize,
}

/// 单个操作的飞行记录器句柄（推理 Run、RejectedRequest 或 PlatformOp 共用）。
#[derive(Clone)]
pub struct FlightTraceHandle {
    trace_id: Arc<str>,
    state: Arc<FlightTraceState>,
    // 与 known_content_digests 共用读写锁；事件入队后仍可能登记新的正文。
    max_json_bytes: Arc<AtomicUsize>,
    engine: FlightRecorderEngine,
}

impl FlightRecorderEngine {
    pub fn new(diagnostics_root: PathBuf, retention_days: u32) -> io::Result<Self> {
        let requested_root = diagnostics_root.join("observation-debug");
        fs::create_dir_all(&requested_root)?;
        if fs::symlink_metadata(&requested_root)?
            .file_type()
            .is_symlink()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "flight recorder root is a symlink",
            ));
        }
        let root = requested_root.canonicalize()?;
        let rolling_dir = root.join(ROLLING_SUBDIR);
        let pinned_dir = root.join(PINNED_SUBDIR);
        let crashes_dir = root.join(CRASHES_SUBDIR);
        fs::create_dir_all(&rolling_dir)?;
        fs::create_dir_all(pinned_dir.join(PINNED_CAS_SUBDIR))?;
        fs::create_dir_all(pinned_dir.join(PINNED_TRACES_SUBDIR))?;
        fs::create_dir_all(pinned_dir.join(PINNED_MANIFESTS_SUBDIR))?;
        fs::create_dir_all(&crashes_dir)?;

        // 升级过渡：异步退休旧版单目录 Debug 格式，不阻塞实例启动与就绪。
        retire_legacy_trace_directories_async(root.clone());

        let mut initial_index = SharedIndex::default();
        let initial_rolling_bytes = scan_rolling_directory(&rolling_dir, &mut initial_index);
        let initial_pinned_bytes = scan_pinned_directory(&pinned_dir, &mut initial_index);

        let index = Arc::new(parking_lot::RwLock::new(initial_index));
        let rolling_bytes = Arc::new(AtomicU64::new(initial_rolling_bytes));
        let pinned_bytes = Arc::new(AtomicU64::new(initial_pinned_bytes));
        let clear_generation = Arc::new(AtomicU64::new(0));
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);

        let worker_root = root.clone();
        let worker_index = Arc::clone(&index);
        let worker_rolling = Arc::clone(&rolling_bytes);
        let worker_pinned = Arc::clone(&pinned_bytes);
        let worker_clear_gen = Arc::clone(&clear_generation);

        let worker_retention_days = retention_days.max(1);

        std::thread::Builder::new()
            .name("stravia-flight-recorder".into())
            .spawn(move || {
                let mut worker = RecorderWorker::new(
                    worker_root,
                    worker_index,
                    worker_rolling,
                    worker_pinned,
                    worker_clear_gen,
                    worker_retention_days,
                );
                worker.run(rx);
            })?;

        let engine = Self {
            inner: Arc::new(EngineInner {
                tx,
                index,
                rolling_bytes,
                pinned_bytes,
                clear_generation,
                available: true,
                #[cfg(feature = "test-support")]
                wire_capture_limit_bytes: std::env::var(
                    "STRAVIA_TEST_TRACE_WIRE_CAPTURE_LIMIT_BYTES",
                )
                .ok()
                .and_then(|value| value.parse::<usize>().ok())
                .filter(|limit| (1..=WIRE_CAPTURE_LIMIT_BYTES).contains(limit))
                .unwrap_or(WIRE_CAPTURE_LIMIT_BYTES),
            }),
        };

        // 扫描上次崩溃留下的 panic 遗言文件，归入 `PlatformOp(domain = "process_crash")`。
        let crashes = drain_pending_crashes(&crashes_dir);
        for crash in crashes {
            let (resp_tx, _resp_rx) = oneshot::channel();
            if let Err(error) = engine.inner.tx.try_send(WorkerMsg::IngestCrash {
                crash,
                retention_days,
                response: resp_tx,
            }) {
                tracing::warn!(%error, "failed to enqueue startup crash record for ingestion");
            }
        }

        Ok(engine)
    }

    pub fn degraded() -> Self {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        Self {
            inner: Arc::new(EngineInner {
                tx,
                index: Arc::new(parking_lot::RwLock::new(SharedIndex::default())),
                rolling_bytes: Arc::new(AtomicU64::new(0)),
                pinned_bytes: Arc::new(AtomicU64::new(0)),
                clear_generation: Arc::new(AtomicU64::new(0)),
                available: false,
                #[cfg(feature = "test-support")]
                wire_capture_limit_bytes: WIRE_CAPTURE_LIMIT_BYTES,
            }),
        }
    }

    pub fn rolling_bytes(&self) -> u64 {
        self.inner.rolling_bytes.load(Ordering::Acquire)
    }

    pub fn pinned_bytes(&self) -> u64 {
        self.inner.pinned_bytes.load(Ordering::Acquire)
    }

    pub fn create_trace(
        &self,
        owner: TraceOwner,
        principal: String,
        redaction_mode: RedactionMode,
        created_at: i64,
    ) -> FlightTraceHandle {
        let trace_id = stravia_runtime_contract::identifier::new_type_id(
            stravia_runtime_contract::identifier::prefix::TRC,
        );
        let initial_run_id = match &owner {
            TraceOwner::InferenceRun { run_id, .. } => Some(run_id.clone()),
            _ => None,
        };
        let state = Arc::new(FlightTraceState {
            clear_generation: self.inner.clear_generation.load(Ordering::Acquire),
            redaction_mode,
            principal: principal.clone(),
            queued_sequence: AtomicI64::new(0),
            bytes_written: AtomicU64::new(0),
            event_count: AtomicU64::new(0),
            stopped: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            reasons: dashmap::DashSet::new(),
            protected: crate::interaction_observation::ProtectedSecrets::default(),
            known_content_digests: parking_lot::RwLock::new(HashSet::new()),
            known_artifacts: parking_lot::RwLock::new(HashMap::new()),
            linked_ops: parking_lot::Mutex::new(Vec::new()),
            runtime_snapshot: parking_lot::Mutex::new(RuntimeSnapshot::current()),
            run_id: parking_lot::RwLock::new(initial_run_id),
        });
        let handle = FlightTraceHandle {
            trace_id: Arc::from(trace_id.clone()),
            state: Arc::clone(&state),
            max_json_bytes: Arc::new(AtomicUsize::new(0)),
            engine: self.clone(),
        };
        if !self.inner.available {
            handle.mark_partial(REASON_STORAGE_ERROR, true);
        } else if self
            .inner
            .tx
            .try_send(WorkerMsg::Create {
                trace_id,
                owner,
                principal,
                created_at,
                state,
            })
            .is_err()
        {
            handle.mark_partial(REASON_WRITER_OVERFLOW, true);
        }
        handle
    }

    pub fn for_run(&self, run_id: &str) -> Option<TraceManifest> {
        let idx = self.inner.index.read();
        if let Some(tid) = idx.pinned_by_run.get(run_id)
            && let Some(m) = idx.pinned_manifests.get(tid)
        {
            // 若固化副本因 RecoveredRequest 被裁剪，而 Rolling 热池内仍保留完整未裁剪的帧，
            // 优先返回完整 Rolling 清单以与 `build_snapshot` 导出内容保持一致。
            let trimmed_pinned = m
                .reasons
                .iter()
                .any(|reason| reason == REASON_RECOVERED_ATTEMPT_TRIMMED);
            if trimmed_pinned
                && let Some(rolling_tid) = idx.rolling_by_run.get(run_id)
                && let Some(rm) = idx.rolling_traces.get(rolling_tid)
                && !rm.buckets.is_empty()
            {
                return Some(TraceManifest {
                    trace_id: rm.trace_id.clone(),
                    enabled: true,
                    status: rm.status.clone(),
                    bytes_written: rm.bytes_written,
                    event_count: rm.event_count,
                    reasons: rm.reasons.clone(),
                });
            }
            return Some(m.to_trace_manifest());
        }
        if let Some(tid) = idx.rolling_by_run.get(run_id)
            && let Some(m) = idx.rolling_traces.get(tid)
        {
            return Some(TraceManifest {
                trace_id: m.trace_id.clone(),
                enabled: true,
                status: m.status.clone(),
                bytes_written: m.bytes_written,
                event_count: m.event_count,
                reasons: m.reasons.clone(),
            });
        }
        None
    }

    pub fn for_rejection(&self, rejection_id: &str) -> Option<TraceManifest> {
        let idx = self.inner.index.read();
        if let Some(tid) = idx.pinned_by_rejection.get(rejection_id)
            && let Some(m) = idx.pinned_manifests.get(tid)
        {
            return Some(m.to_trace_manifest());
        }
        if let Some(tid) = idx.rolling_by_rejection.get(rejection_id)
            && let Some(m) = idx.rolling_traces.get(tid)
        {
            return Some(TraceManifest {
                trace_id: m.trace_id.clone(),
                enabled: true,
                status: m.status.clone(),
                bytes_written: m.bytes_written,
                event_count: m.event_count,
                reasons: m.reasons.clone(),
            });
        }
        None
    }

    /// 与详情使用同一份去重索引。只在读锁内复制 ID，不让授权等待占用索引锁。
    pub fn platform_error_ids(&self) -> Vec<String> {
        self.inner
            .index
            .read()
            .pinned_by_op
            .keys()
            .cloned()
            .collect()
    }

    pub fn for_platform_op(&self, op_id: &str) -> Option<PinnedManifest> {
        let idx = self.inner.index.read();
        idx.pinned_by_op
            .get(op_id)
            .and_then(|tid| idx.pinned_manifests.get(tid))
            .cloned()
    }

    pub fn linked_ops_for_run(&self, run_id: &str) -> Vec<LinkedPlatformOpRef> {
        let idx = self.inner.index.read();
        idx.pinned_by_run
            .get(run_id)
            .and_then(|tid| idx.pinned_manifests.get(tid))
            .map(|m| m.linked_ops.clone())
            .unwrap_or_default()
    }

    /// 轻量读取单次推理 Run 的 `DecisionCheckpoint::PrefixDiagnostics` 检查点。
    ///
    /// 仅用于详情查询接口；优先命中内存中的 Pinned 清单，未固化或优先读取完整 Rolling
    /// 热池时按 `trace_id` 顺序过滤检查点帧，不扫描 CAS 且任何缺失/读错均 fail-open 返回空。
    pub async fn prefix_diagnostics_for_run(&self, run_id: &str) -> Vec<DecisionCheckpoint> {
        let trace_id = {
            let idx = self.inner.index.read();
            if let Some(tid) = idx.pinned_by_run.get(run_id)
                && let Some(m) = idx.pinned_manifests.get(tid)
            {
                let trimmed_pinned = m.promotion_reason == PromotionReason::RecoveredRequest
                    || m.reasons
                        .iter()
                        .any(|reason| reason == REASON_RECOVERED_ATTEMPT_TRIMMED);
                if trimmed_pinned
                    && let Some(rolling_tid) = idx.rolling_by_run.get(run_id)
                    && let Some(rm) = idx.rolling_traces.get(rolling_tid)
                    && !rm.buckets.is_empty()
                {
                    Some(rm.trace_id.clone())
                } else {
                    return m
                        .checkpoints
                        .iter()
                        .filter(|cp| matches!(cp, DecisionCheckpoint::PrefixDiagnostics { .. }))
                        .cloned()
                        .collect();
                }
            } else {
                idx.rolling_by_run.get(run_id).cloned()
            }
        };
        let Some(trace_id) = trace_id else {
            return Vec::new();
        };
        if !self.inner.available {
            return Vec::new();
        }
        let (response, rx) = oneshot::channel();
        if self
            .inner
            .tx
            .send(WorkerMsg::ReadPrefixDiagnostics { trace_id, response })
            .await
            .is_err()
        {
            return Vec::new();
        }
        rx.await.unwrap_or_default()
    }

    pub fn debug_state(&self, retention_days: u32) -> crate::interaction_observation::DebugState {
        let rolling_bytes = self.rolling_bytes();
        let pinned_bytes = self.pinned_bytes();
        let idx = self.inner.index.read();
        let pinned_error_count = idx.pinned_manifests.len() as u64;
        let partial_pinned = idx
            .pinned_manifests
            .values()
            .filter(|m| {
                if m.status != "partial" {
                    return false;
                }
                if let Some(rm) = idx.rolling_traces.get(&m.trace_id) {
                    // Rolling 仍保留同一 Trace 时：已由 partial_rolling 计数，或 Rolling 完整副本
                    // 优先于被裁剪的 RecoveredRequest 固化副本，均不重复记入 partial_pinned。
                    if rm.status == "partial" {
                        return false;
                    }
                    if m.reasons
                        .iter()
                        .any(|reason| reason == REASON_RECOVERED_ATTEMPT_TRIMMED)
                        && !rm.buckets.is_empty()
                    {
                        return false;
                    }
                }
                true
            })
            .count() as u64;
        let partial_rolling = idx
            .rolling_traces
            .values()
            .filter(|m| m.status == "partial")
            .count() as u64;
        crate::interaction_observation::DebugState {
            always_on: true,
            rolling_window_secs: (ROLLING_RETENTION_MS / 1000) as u64,
            rolling_bytes,
            pinned_bytes,
            retained_bytes: rolling_bytes.saturating_add(pinned_bytes),
            pinned_error_count,
            partial_trace_count: partial_pinned.saturating_add(partial_rolling),
            retention_days,
        }
    }

    pub fn query_platform_errors(
        &self,
        query: &super::PlatformErrorQuery,
    ) -> super::PlatformErrorPage {
        let limit = query.limit.unwrap_or(50).clamp(1, 200) as usize;
        let all = self.list_platform_errors(
            query.domain.as_deref(),
            query.subject_id.as_deref(),
            query.start_at,
            query.end_at,
        );
        let total = all.len();
        let start_idx = if let Some(cursor) = query.cursor.as_deref() {
            all.iter()
                .position(
                    |m| matches!(&m.owner, TraceOwner::PlatformOp { op_id, .. } if op_id == cursor),
                )
                .map_or(0, |pos| pos + 1)
        } else {
            0
        };
        let mut items: Vec<super::PlatformErrorSummary> = all
            .iter()
            .skip(start_idx)
            .take(limit + 1)
            .filter_map(PinnedManifest::to_platform_error_summary)
            .collect();
        let next_cursor = if items.len() > limit {
            items.truncate(limit);
            items.last().map(|item| item.id.clone())
        } else {
            None
        };
        super::PlatformErrorPage {
            items,
            total,
            next_cursor,
        }
    }

    pub fn get_platform_error(&self, op_id: &str) -> Option<super::PlatformErrorDetail> {
        self.for_platform_op(op_id)
            .and_then(|m| m.to_platform_error_detail())
    }

    /// 查找同一 `interaction_id` 在滚动池中紧邻的最多 2 个前序 Run `(trace_id, run_id)`。
    pub fn recent_predecessor_traces(
        &self,
        interaction_id: &str,
        exclude_trace_id: &str,
    ) -> Vec<(String, String)> {
        let idx = self.inner.index.read();
        let Some(list) = idx.rolling_by_interaction.get(interaction_id) else {
            return Vec::new();
        };
        let mut candidates: Vec<_> = list
            .iter()
            .filter(|(_, tid, _)| {
                tid != exclude_trace_id && !idx.pinned_manifests.contains_key(tid)
            })
            .cloned()
            .collect();
        candidates.sort_by_key(|(created_at, _, _)| *created_at);
        let skip = candidates
            .len()
            .saturating_sub(MAX_PREDECESSOR_CONTEXT_RUNS);
        candidates
            .into_iter()
            .skip(skip)
            .map(|(_, tid, rid)| (tid, rid))
            .collect()
    }

    /// 列出已固化的 `PlatformOp` 清单（按 `pinned_at` 倒序）。
    pub fn list_platform_errors(
        &self,
        domain: Option<&str>,
        subject_id: Option<&str>,
        start_at: Option<i64>,
        end_at: Option<i64>,
    ) -> Vec<PinnedManifest> {
        let idx = self.inner.index.read();
        let mut items: Vec<PinnedManifest> = idx
            .pinned_manifests
            .values()
            .filter(|m| match &m.owner {
                TraceOwner::PlatformOp {
                    domain: d,
                    subject_id: sid,
                    ..
                } => {
                    if let Some(filter_domain) = domain
                        && d != filter_domain
                    {
                        return false;
                    }
                    if let Some(filter_subject) = subject_id
                        && sid.as_deref() != Some(filter_subject)
                    {
                        return false;
                    }
                    if let Some(start) = start_at
                        && m.pinned_at < start
                    {
                        return false;
                    }
                    if let Some(end) = end_at
                        && m.pinned_at >= end
                    {
                        return false;
                    }
                    true
                }
                _ => false,
            })
            .cloned()
            .collect();
        items.sort_by(|a, b| {
            b.pinned_at
                .cmp(&a.pinned_at)
                .then_with(|| b.trace_id.cmp(&a.trace_id))
        });
        items
    }

    /// 收集当前本地已固化清单中涉及的全部数据库归属 ID（用于多实例孤儿对账）。
    pub fn pinned_db_owner_ids(&self) -> (HashSet<String>, HashSet<String>) {
        let idx = self.inner.index.read();
        let mut interactions = HashSet::new();
        let mut rejections = HashSet::new();
        for manifest in idx.pinned_manifests.values() {
            match &manifest.owner {
                TraceOwner::InferenceRun {
                    interaction_id: Some(iid),
                    ..
                } => {
                    interactions.insert(iid.clone());
                }
                TraceOwner::RejectedRequest { rejection_id } => {
                    rejections.insert(rejection_id.clone());
                }
                _ => {}
            }
        }
        (interactions, rejections)
    }

    pub async fn content_refs_of(&self, trace_id: &str) -> Vec<ContentRefMeta> {
        if !self.inner.available {
            return Vec::new();
        }
        let (response, rx) = oneshot::channel();
        if self
            .inner
            .tx
            .send(WorkerMsg::ContentRefsOf {
                trace_id: trace_id.to_owned(),
                response,
            })
            .await
            .is_err()
        {
            return Vec::new();
        }
        rx.await.unwrap_or_default()
    }

    pub async fn snapshot(
        &self,
        trace_id: &str,
        through_sequence: i64,
    ) -> io::Result<FlightTraceSnapshot> {
        if !self.inner.available {
            return Err(writer_unavailable());
        }
        let (response, rx) = oneshot::channel();
        self.inner
            .tx
            .send(WorkerMsg::Snapshot {
                trace_id: trace_id.to_owned(),
                through_sequence,
                response,
            })
            .await
            .map_err(|_| writer_unavailable())?;
        rx.await.map_err(|_| writer_unavailable())?
    }

    #[cfg(test)]
    pub(crate) fn hold_next_pin(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (start, started) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        self.inner.index.write().next_pin = Some((start, wait));
        (started, release)
    }

    pub async fn pin_trace(&self, request: PinRequest) -> io::Result<PinnedManifest> {
        #[cfg(test)]
        {
            let gate = self.inner.index.write().next_pin.take();
            if let Some((start, wait)) = gate {
                start.send(()).expect("pin observer");
                wait.await.map_err(|_| writer_unavailable())?;
            }
        }
        if !self.inner.available {
            return Err(writer_unavailable());
        }
        let (response, rx) = oneshot::channel();
        self.inner
            .tx
            .send(WorkerMsg::Pin {
                request: Box::new(request),
                response,
            })
            .await
            .map_err(|_| writer_unavailable())?;
        rx.await.map_err(|_| writer_unavailable())?
    }

    /// 显式时间驱动的 Rolling 1 小时过期整桶淘汰（后台每 5 分钟调用，测试可直接传入 `now_ms`）。
    pub async fn sweep_rolling(&self, now_ms: i64) -> io::Result<u64> {
        if !self.inner.available {
            return Ok(0);
        }
        let (response, rx) = oneshot::channel();
        self.inner
            .tx
            .send(WorkerMsg::SweepRolling { now_ms, response })
            .await
            .map_err(|_| writer_unavailable())?;
        rx.await.map_err(|_| writer_unavailable())?
    }

    /// 清理超过 `log_retention_days` 的已固化 `PlatformOp` 并回收无引用 CAS 块。
    pub async fn sweep_platform_ops(&self, now_ms: i64) -> io::Result<u64> {
        if !self.inner.available {
            return Ok(0);
        }
        let (response, rx) = oneshot::channel();
        self.inner
            .tx
            .send(WorkerMsg::SweepPlatformOps { now_ms, response })
            .await
            .map_err(|_| writer_unavailable())?;
        rx.await.map_err(|_| writer_unavailable())?
    }

    pub async fn update_platform_retention(&self, retention_days: u32) -> io::Result<()> {
        if !self.inner.available {
            return Ok(());
        }
        let (response, rx) = oneshot::channel();
        self.inner
            .tx
            .send(WorkerMsg::UpdatePlatformRetention {
                retention_days,
                response,
            })
            .await
            .map_err(|_| writer_unavailable())?;
        rx.await.map_err(|_| writer_unavailable())?
    }

    /// 删除指定数据库归属对象关联的所有 Pinned 错误现场并执行 CAS mark-and-sweep。
    pub async fn delete_by_owners(
        &self,
        interaction_ids: HashSet<String>,
        rejection_ids: HashSet<String>,
    ) -> io::Result<u64> {
        if !self.inner.available || (interaction_ids.is_empty() && rejection_ids.is_empty()) {
            return Ok(0);
        }
        let (response, rx) = oneshot::channel();
        self.inner
            .tx
            .send(WorkerMsg::DeleteByOwners {
                interaction_ids,
                rejection_ids,
                response,
            })
            .await
            .map_err(|_| writer_unavailable())?;
        rx.await.map_err(|_| writer_unavailable())?
    }

    /// 多实例孤儿回收：给定当前数据库中仍存活的 `interaction_ids` / `rejection_ids`，
    /// 自动回收归属对象已从共享数据库消失的本地 Pinned 固化文件。
    pub async fn sweep_orphans(
        &self,
        live_interaction_ids: HashSet<String>,
        live_rejection_ids: HashSet<String>,
    ) -> io::Result<u64> {
        if !self.inner.available {
            return Ok(0);
        }
        let (response, rx) = oneshot::channel();
        self.inner
            .tx
            .send(WorkerMsg::SweepOrphans {
                live_interaction_ids,
                live_rejection_ids,
                response,
            })
            .await
            .map_err(|_| writer_unavailable())?;
        rx.await.map_err(|_| writer_unavailable())?
    }

    pub async fn clear_all(&self) -> io::Result<()> {
        if !self.inner.available {
            self.inner.clear_generation.fetch_add(1, Ordering::AcqRel);
            self.inner.rolling_bytes.store(0, Ordering::Release);
            self.inner.pinned_bytes.store(0, Ordering::Release);
            return Ok(());
        }
        let (response, rx) = oneshot::channel();
        self.inner
            .tx
            .send(WorkerMsg::ClearAll { response })
            .await
            .map_err(|_| writer_unavailable())?;
        rx.await.map_err(|_| writer_unavailable())?
    }

    pub async fn shutdown(&self) {
        if !self.inner.available {
            return;
        }
        let (response, rx) = oneshot::channel();
        if self
            .inner
            .tx
            .send(WorkerMsg::Shutdown { response })
            .await
            .is_ok()
        {
            let _ = rx.await;
        }
    }
}

impl FlightTraceHandle {
    pub fn trace_id(&self) -> &str {
        &self.trace_id
    }

    pub fn protected_secrets(&self) -> crate::interaction_observation::ProtectedSecrets {
        self.state.protected.clone()
    }

    /// 向当前 Trace 登记已写入/已知的数据库 `Content Store` 正文摘要集合（零 DB 查询）。
    /// 未携带格式和长度的摘要必须尝试匹配任意大小的 JSON 子树。
    pub fn register_known_content_digests(&self, digests: impl IntoIterator<Item = ContentDigest>) {
        self.register_content_digests(digests, usize::MAX);
    }

    /// `max_json_bytes` 为本批紧凑 JSON 正文的最大字节数，纯文本批次传 0。
    pub(crate) fn register_content_digests(
        &self,
        digests: impl IntoIterator<Item = ContentDigest>,
        max_json_bytes: usize,
    ) {
        let mut guard = self.state.known_content_digests.write();
        self.max_json_bytes
            .fetch_max(max_json_bytes, Ordering::Relaxed);
        guard.extend(digests);
    }

    /// 向当前 Trace 登记已存在的 Artifact 引用（供大内联媒体/附件去重复用）。
    pub fn register_known_artifacts(
        &self,
        artifacts: impl IntoIterator<Item = ([u8; 32], String)>,
    ) {
        let mut guard = self.state.known_artifacts.write();
        guard.extend(artifacts);
    }

    /// 登记本次推理运行触发或等待的平台操作（用于详情跳转与错误级联固化）。
    pub fn link_platform_op(&self, link: LinkedPlatformOpRef) {
        {
            let mut guard = self.state.linked_ops.lock();
            if !guard.iter().any(|existing| existing.op_id == link.op_id) {
                guard.push(link.clone());
            }
        }
        self.record_checkpoint(None, None, DecisionCheckpoint::LinkedPlatformOp(link));
    }

    pub fn linked_ops(&self) -> Vec<LinkedPlatformOpRef> {
        self.state.linked_ops.lock().clone()
    }

    pub fn update_owner(&self, owner: TraceOwner) {
        if let TraceOwner::InferenceRun { run_id, .. } = &owner {
            *self.state.run_id.write() = Some(run_id.clone());
        }
        if self
            .engine
            .inner
            .tx
            .try_send(WorkerMsg::UpdateOwner {
                trace_id: self.trace_id.to_string(),
                owner,
            })
            .is_err()
        {
            self.mark_partial(REASON_WRITER_OVERFLOW, false);
            tracing::warn!(trace_id = %self.trace_id, "flight recorder channel full; dropped owner update");
        }
    }

    /// 热路径记录事件：原地凭据脱敏、快速大小校验、单一无锁有界通道 `try_send`。
    /// 队列满时立即原子标记 `partial: writer_overflow` 并丢弃，绝不阻塞推理协程。
    pub fn record_at(&self, mut event: RawTraceEvent, recorded_at: i64) -> bool {
        if self.state.stopped.load(Ordering::Acquire) || self.state.finished.load(Ordering::Acquire)
        {
            return false;
        }
        event.redact_before_queue(self.state.redaction_mode);

        #[cfg(feature = "test-support")]
        let limit = self.engine.inner.wire_capture_limit_bytes;
        #[cfg(not(feature = "test-support"))]
        let limit = WIRE_CAPTURE_LIMIT_BYTES;
        if event.fast_payload_len() > limit {
            #[cfg(feature = "test-support")]
            if limit != WIRE_CAPTURE_LIMIT_BYTES {
                println!("STRAVIA_TEST_TRACE_WIRE_CAPTURE_LIMIT");
            }
            self.mark_partial(REASON_WIRE_CAPTURE_LIMIT, false);
            return false;
        }

        // 无锁单调序号分配
        let requested = event.sequence();
        let seq = self
            .state
            .queued_sequence
            .try_update(Ordering::AcqRel, Ordering::Acquire, |prev| {
                Some(requested.max(prev))
            })
            .unwrap_or(requested)
            .max(requested);
        event.set_sequence(seq);

        if self
            .engine
            .inner
            .tx
            .try_send(WorkerMsg::Record {
                trace_id: Arc::clone(&self.trace_id),
                state: Arc::clone(&self.state),
                max_json_bytes: Arc::clone(&self.max_json_bytes),
                event: Box::new(event),
                recorded_at,
            })
            .is_err()
        {
            self.mark_partial(REASON_WRITER_OVERFLOW, false);
            return false;
        }
        true
    }

    pub(crate) fn record_runtime_snapshot(&self, sequence: i64) {
        self.record_checkpoint_at(
            sequence,
            None,
            None,
            DecisionCheckpoint::RuntimeSnapshot {
                runtime_snapshot: Box::new(self.runtime_snapshot()),
            },
        );
    }

    pub(crate) fn runtime_snapshot(&self) -> RuntimeSnapshot {
        self.state.runtime_snapshot.lock().clone()
    }

    pub(super) fn update_runtime(&self, update: impl FnOnce(&mut RuntimeSnapshot)) {
        update(&mut self.state.runtime_snapshot.lock());
    }

    pub fn record_checkpoint(
        &self,
        model_turn_id: Option<String>,
        attempt_id: Option<String>,
        checkpoint: DecisionCheckpoint,
    ) {
        self.record_checkpoint_at(0, model_turn_id, attempt_id, checkpoint);
    }

    pub(crate) fn record_checkpoint_at(
        &self,
        sequence: i64,
        model_turn_id: Option<String>,
        attempt_id: Option<String>,
        mut checkpoint: DecisionCheckpoint,
    ) {
        super::redaction::scrub_checkpoint(&mut checkpoint);
        let enqueue = |checkpoint| {
            let now = chrono::Utc::now().timestamp_millis();
            self.record_at(
                RawTraceEvent::Checkpoint {
                    sequence,
                    recorded_at: now,
                    run_id: self.state.run_id.read().clone(),
                    model_turn_id,
                    attempt_id,
                    checkpoint,
                },
                now,
            )
        };
        match checkpoint {
            DecisionCheckpoint::RuntimeSnapshot {
                mut runtime_snapshot,
            } if runtime_snapshot.plugin_id.is_some() => {
                // 只有快照之间需要排序。持锁到 try_send 返回，丢弃的帧不能更新固化上下文。
                let mut current = self.state.runtime_snapshot.lock();
                if runtime_snapshot.provider_id.is_none() {
                    runtime_snapshot
                        .provider_id
                        .clone_from(&current.provider_id);
                }
                if enqueue(DecisionCheckpoint::RuntimeSnapshot {
                    runtime_snapshot: runtime_snapshot.clone(),
                }) {
                    *current = *runtime_snapshot;
                }
            }
            other => {
                enqueue(other);
            }
        }
    }

    pub fn record_error_chain(&self, causes: Vec<ErrorCause>) {
        if causes.is_empty() {
            return;
        }
        let causes = causes
            .into_iter()
            .map(super::redaction::scrub_error_cause)
            .collect();
        let now = chrono::Utc::now().timestamp_millis();
        let run_id = self.state.run_id.read().clone();
        let _ = self.record_at(
            RawTraceEvent::ErrorChain {
                sequence: 0,
                recorded_at: now,
                run_id,
                causes,
            },
            now,
        );
    }

    pub fn mark_partial(&self, reason: &'static str, stop: bool) {
        if stop {
            self.state.stopped.store(true, Ordering::Release);
        }
        self.state.reasons.insert(reason.to_owned());
    }

    pub fn mark_observation_gap(&self) {
        self.mark_partial(REASON_STORAGE_ERROR, false);
    }

    pub async fn flush(&self) -> io::Result<()> {
        if !self.engine.inner.available {
            return Ok(());
        }
        let (response, rx) = oneshot::channel();
        self.engine
            .inner
            .tx
            .send(WorkerMsg::Flush {
                trace_id: Arc::clone(&self.trace_id),
                response,
            })
            .await
            .map_err(|_| writer_unavailable())?;
        rx.await.map_err(|_| writer_unavailable())?
    }

    pub async fn finish(&self) -> TraceManifest {
        self.finish_at(chrono::Utc::now().timestamp_millis()).await
    }

    pub async fn finish_at(&self, completed_at: i64) -> TraceManifest {
        if !self.state.finished.swap(true, Ordering::AcqRel) {
            let (response, rx) = oneshot::channel();
            let sent = self
                .engine
                .inner
                .tx
                .send(WorkerMsg::Finish {
                    trace_id: Arc::clone(&self.trace_id),
                    state: Arc::clone(&self.state),
                    completed_at,
                    response,
                })
                .await;
            let ok = sent.is_ok() && matches!(rx.await, Ok(Ok(())));
            if !ok {
                self.mark_partial(REASON_STORAGE_ERROR, true);
            }
        }
        self.manifest()
    }

    pub async fn snapshot(&self, through_sequence: i64) -> io::Result<FlightTraceSnapshot> {
        self.engine.snapshot(&self.trace_id, through_sequence).await
    }

    pub fn manifest(&self) -> TraceManifest {
        if self.state.clear_generation != self.engine.inner.clear_generation.load(Ordering::Acquire)
        {
            self.mark_partial(REASON_DEBUG_DATA_CLEARED, true);
        }
        let mut reasons: Vec<String> = self.state.reasons.iter().map(|r| r.key().clone()).collect();
        reasons.sort();
        TraceManifest {
            trace_id: self.trace_id.to_string(),
            enabled: true,
            status: if reasons.is_empty() && self.state.finished.load(Ordering::Acquire) {
                "complete"
            } else if reasons.is_empty() {
                "running"
            } else {
                "partial"
            }
            .to_owned(),
            bytes_written: self.state.bytes_written.load(Ordering::Acquire),
            event_count: self.state.event_count.load(Ordering::Acquire),
            reasons,
        }
    }
}

/// 后台独占 OS 线程状态机。
struct RecorderWorker {
    rolling_dir: PathBuf,
    pinned_dir: PathBuf,
    index: Arc<parking_lot::RwLock<SharedIndex>>,
    rolling_bytes: Arc<AtomicU64>,
    pinned_bytes: Arc<AtomicU64>,
    clear_generation: Arc<AtomicU64>,
    cas_index: BoundedCasIndex,
    coalescer: StreamCoalescer,
    active_bucket: Option<ActiveRollingBucket>,
    active_states: HashMap<String, Arc<FlightTraceState>>,
    /// 每个 rolling 桶的物理大小（字节），用于整桶淘汰时精准更新 `rolling_bytes`。
    bucket_sizes: HashMap<i64, u64>,
    /// 每个 trace_id 关联的当前已知内容摘要集合引用。
    trace_principals: HashMap<String, String>,
    /// 当前 PlatformOp 固化保留天数（受 `log_retention_days` 更新）。
    retention_days: u32,
}

impl RecorderWorker {
    fn new(
        root: PathBuf,
        index: Arc<parking_lot::RwLock<SharedIndex>>,
        rolling_bytes: Arc<AtomicU64>,
        pinned_bytes: Arc<AtomicU64>,
        clear_generation: Arc<AtomicU64>,
        retention_days: u32,
    ) -> Self {
        let rolling_dir = root.join(ROLLING_SUBDIR);
        let pinned_dir = root.join(PINNED_SUBDIR);
        let bucket_sizes = compute_bucket_sizes(&rolling_dir);
        Self {
            rolling_dir,
            pinned_dir,
            index,
            rolling_bytes,
            pinned_bytes,
            clear_generation,
            cas_index: BoundedCasIndex::default(),
            coalescer: StreamCoalescer::default(),
            active_bucket: None,
            active_states: HashMap::new(),
            bucket_sizes,
            trace_principals: HashMap::new(),
            retention_days: retention_days.max(1),
        }
    }

    fn run(&mut self, mut rx: mpsc::Receiver<WorkerMsg>) {
        while let Some(msg) = rx.blocking_recv() {
            match msg {
                WorkerMsg::Create {
                    trace_id,
                    owner,
                    principal,
                    created_at,
                    state,
                } => {
                    let storage_ok = if self.rolling_dir.is_dir() {
                        true
                    } else {
                        // 目录被外部移除或阻塞时丢弃旧 FD，避免继续写入孤立 inode 并静默丢失快照。
                        self.active_bucket = None;
                        match fs::create_dir_all(&self.rolling_dir) {
                            Ok(()) => true,
                            Err(error) => {
                                tracing::debug!(%error, "flight recorder rolling dir unavailable");
                                false
                            }
                        }
                    };
                    let (status, reasons) = if storage_ok {
                        ("running".to_owned(), Vec::new())
                    } else {
                        state.stopped.store(true, Ordering::Release);
                        state.reasons.insert(REASON_STORAGE_ERROR.to_owned());
                        ("partial".to_owned(), vec![REASON_STORAGE_ERROR.to_owned()])
                    };
                    self.active_states.insert(trace_id.clone(), state);
                    self.trace_principals
                        .insert(trace_id.clone(), principal.clone());
                    let meta = RollingTraceMeta {
                        trace_id,
                        owner,
                        principal,
                        created_at,
                        completed_at: None,
                        buckets: BTreeSet::new(),
                        bytes_written: 0,
                        event_count: 0,
                        status,
                        reasons,
                        content_refs: Vec::new(),
                    };
                    self.index.write().insert_rolling(meta);
                }
                WorkerMsg::UpdateOwner { trace_id, owner } => {
                    self.index.write().update_rolling_owner(&trace_id, owner);
                }
                WorkerMsg::Record {
                    trace_id,
                    state,
                    max_json_bytes,
                    event,
                    recorded_at,
                } => {
                    if state.stopped.load(Ordering::Acquire) {
                        continue;
                    }
                    if let Err(error) = self.handle_record(
                        trace_id.as_ref(),
                        &state,
                        &max_json_bytes,
                        *event,
                        recorded_at,
                    ) {
                        tracing::debug!(%error, "flight recorder write failed");
                        state.stopped.store(true, Ordering::Release);
                        state.reasons.insert(REASON_STORAGE_ERROR.to_owned());
                        self.sync_rolling_state(trace_id.as_ref(), &state, None);
                    }
                }
                WorkerMsg::Flush { trace_id, response } => {
                    let result = self.flush_trace(trace_id.as_ref());
                    let _ = response.send(result);
                }
                WorkerMsg::Finish {
                    trace_id,
                    state,
                    completed_at,
                    response,
                } => {
                    let result = self.flush_trace(trace_id.as_ref());
                    if result.is_err() {
                        state.stopped.store(true, Ordering::Release);
                        state.reasons.insert(REASON_STORAGE_ERROR.to_owned());
                    }
                    self.sync_rolling_state(trace_id.as_ref(), &state, Some(completed_at));
                    self.active_states.remove(trace_id.as_ref());
                    let _ = response.send(result);
                }
                WorkerMsg::Snapshot {
                    trace_id,
                    through_sequence,
                    response,
                } => {
                    if let Err(error) = self.flush_trace(&trace_id) {
                        tracing::warn!(%error, %trace_id, "failed to flush trace before snapshot");
                    }
                    let result = self.build_snapshot(&trace_id, through_sequence);
                    let _ = response.send(result);
                }
                WorkerMsg::ReadPrefixDiagnostics { trace_id, response } => {
                    if let Err(error) = self.flush_trace(&trace_id) {
                        tracing::debug!(
                            %error,
                            %trace_id,
                            "failed to flush trace before reading prefix diagnostics"
                        );
                    }
                    let checkpoints = self.read_prefix_diagnostics(&trace_id);
                    let _ = response.send(checkpoints);
                }
                WorkerMsg::Pin { request, response } => {
                    let result = self.handle_pin(*request);
                    let _ = response.send(result);
                }
                WorkerMsg::ContentRefsOf { trace_id, response } => {
                    if let Err(error) = self.flush_trace(&trace_id) {
                        tracing::warn!(%error, %trace_id, "failed to flush trace before reading content refs");
                    }
                    let refs = self
                        .index
                        .read()
                        .rolling_traces
                        .get(&trace_id)
                        .map(|m| m.content_refs.clone())
                        .unwrap_or_default();
                    let _ = response.send(refs);
                }
                WorkerMsg::SweepRolling { now_ms, response } => {
                    let result = self.handle_sweep_rolling(now_ms);
                    let _ = response.send(result);
                }
                WorkerMsg::SweepPlatformOps { now_ms, response } => {
                    let result = self.handle_sweep_platform_ops(now_ms);
                    let _ = response.send(result);
                }
                WorkerMsg::UpdatePlatformRetention {
                    retention_days,
                    response,
                } => {
                    let result = self.handle_update_platform_retention(retention_days);
                    let _ = response.send(result);
                }
                WorkerMsg::DeleteByOwners {
                    interaction_ids,
                    rejection_ids,
                    response,
                } => {
                    let result = self.handle_delete_by_owners(&interaction_ids, &rejection_ids);
                    let _ = response.send(result);
                }
                WorkerMsg::SweepOrphans {
                    live_interaction_ids,
                    live_rejection_ids,
                    response,
                } => {
                    let result =
                        self.handle_sweep_orphans(&live_interaction_ids, &live_rejection_ids);
                    let _ = response.send(result);
                }
                WorkerMsg::ClearAll { response } => {
                    let result = self.handle_clear_all();
                    let _ = response.send(result);
                }
                WorkerMsg::IngestCrash {
                    crash,
                    retention_days,
                    response,
                } => {
                    let result = self.handle_ingest_crash(crash, retention_days);
                    let _ = response.send(result);
                }
                WorkerMsg::Shutdown { response } => {
                    if let Err(error) = self.flush_all_coalesced() {
                        tracing::warn!(%error, "failed to flush coalesced frames during shutdown");
                    }
                    if let Some(bucket) = self.active_bucket.as_mut()
                        && let Err(error) = bucket.flush()
                    {
                        tracing::warn!(%error, bucket_id = bucket.bucket_id, "failed to flush active rolling bucket during shutdown");
                    }
                    let _ = response.send(());
                    break;
                }
            }
        }
    }

    fn ensure_bucket(&mut self, timestamp_ms: i64) -> io::Result<&mut ActiveRollingBucket> {
        let bucket_id = timestamp_ms.div_euclid(ROLLING_BUCKET_MS);
        let need_switch = self
            .active_bucket
            .as_ref()
            .is_none_or(|b| b.bucket_id != bucket_id);
        if need_switch {
            // 切换桶前刷出当前在途归并块，确保每个桶自包含。
            if let Err(error) = self.flush_all_coalesced() {
                tracing::warn!(%error, "failed to flush coalesced frames before rolling bucket switch");
            }
            if let Some(mut old) = self.active_bucket.take()
                && let Err(error) = old.flush()
            {
                tracing::warn!(%error, bucket_id = old.bucket_id, "failed to flush previous rolling bucket");
            }
            fs::create_dir_all(&self.rolling_dir)?;
            let bucket = ActiveRollingBucket::open(&self.rolling_dir, bucket_id)?;
            self.active_bucket = Some(bucket);
        }
        Ok(self.active_bucket.as_mut().expect("active bucket open"))
    }

    fn handle_record(
        &mut self,
        trace_id: &str,
        state: &Arc<FlightTraceState>,
        max_json_bytes: &AtomicUsize,
        event: RawTraceEvent,
        recorded_at: i64,
    ) -> io::Result<()> {
        if StreamCoalescer::is_coalesceable(&event) {
            if let Some(flushed) = self.coalescer.push(trace_id, event) {
                self.write_coalesced_block(flushed)?;
            }
            return Ok(());
        }
        // 非流式事件到达前，先刷出同 Trace 的在途归并块，保证严格时序。
        let pending = self.coalescer.drain_trace(trace_id);
        for block in pending {
            self.write_coalesced_block(block)?;
        }
        let frame = self.encode_event_to_frame(state, max_json_bytes, event, recorded_at)?;
        self.write_frame_to_rolling(trace_id, state, &frame, recorded_at)
    }

    fn write_coalesced_block(&mut self, block: PendingStreamBlock) -> io::Result<()> {
        let trace_id = block.key.trace_id.clone();
        let principal = self
            .trace_principals
            .get(&trace_id)
            .cloned()
            .unwrap_or_default();
        let timestamp_ms = block.last_byte_at;
        let payload = self.encode_bytes_to_stored_payload(
            &principal,
            ContentLookup {
                digests: &HashSet::new(),
                artifacts: &HashMap::new(),
                max_json_bytes: 0,
            },
            &block.buffer,
            "utf8",
            false,
            timestamp_ms,
        )?;
        let frame = StoredFrame::StreamBlock {
            first_sequence: block.first_sequence,
            last_sequence: block.last_sequence,
            first_byte_at: block.first_byte_at,
            last_byte_at: block.last_byte_at,
            run_id: block.run_id,
            rejection_id: block.rejection_id,
            model_turn_id: block.model_turn_id,
            attempt_id: block.key.attempt_id,
            direction: block.key.direction,
            transport: block.transport,
            protocol: block.protocol,
            message_type: block.key.message_type,
            total_bytes: block.buffer.len() as u64,
            chunks: block.chunks,
            payload,
            redactions: block.redactions.into_iter().collect(),
        };
        if let Some(state) = self.active_states.get(&trace_id).cloned() {
            self.write_frame_to_rolling(&trace_id, &state, &frame, timestamp_ms)?;
        }
        Ok(())
    }

    fn encode_event_to_frame(
        &mut self,
        state: &FlightTraceState,
        max_json_bytes: &AtomicUsize,
        event: RawTraceEvent,
        timestamp_ms: i64,
    ) -> io::Result<StoredFrame> {
        match event {
            RawTraceEvent::Wire {
                sequence,
                recorded_at,
                run_id,
                rejection_id,
                model_turn_id,
                attempt_id,
                direction,
                transport,
                protocol,
                message_type,
                status_code,
                url,
                headers,
                payload_encoding,
                payload,
                redactions,
            } => {
                let principal = &state.principal;
                let known_digests = state.known_content_digests.read().clone();
                let known_artifacts = state.known_artifacts.read().clone();
                // 上限只增不减，先获取摘要快照，再读取的上限必然覆盖该快照。
                let lookup = ContentLookup {
                    digests: &known_digests,
                    artifacts: &known_artifacts,
                    max_json_bytes: max_json_bytes.load(Ordering::Relaxed),
                };
                let stored_payload = match payload {
                    WirePayload::Json(value) => {
                        let raw = serde_json::to_vec(&value)
                            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                        if raw.len() < 256 && known_digests.is_empty() && known_artifacts.is_empty()
                        {
                            StoredPayload::InlineJson(value)
                        } else {
                            self.encode_bytes_to_stored_payload(
                                principal,
                                lookup,
                                &raw,
                                "json_bytes",
                                false,
                                timestamp_ms,
                            )?
                        }
                    }
                    WirePayload::Bytes(bytes) => {
                        let is_utf8 = std::str::from_utf8(&bytes).is_ok();
                        let encoding = if is_utf8 { "utf8" } else { "base64" };
                        self.encode_bytes_to_stored_payload(
                            principal,
                            lookup,
                            &bytes,
                            encoding,
                            !is_utf8,
                            timestamp_ms,
                        )?
                    }
                    WirePayload::Base64(bytes) => self.encode_bytes_to_stored_payload(
                        principal,
                        lookup,
                        &bytes,
                        "base64",
                        true,
                        timestamp_ms,
                    )?,
                };
                Ok(StoredFrame::Wire {
                    sequence,
                    recorded_at,
                    run_id,
                    rejection_id,
                    model_turn_id,
                    attempt_id,
                    direction,
                    transport,
                    protocol,
                    message_type,
                    status_code,
                    url,
                    headers: StoredHeaders::from(headers),
                    payload_encoding: payload_encoding.to_owned(),
                    payload: stored_payload,
                    redactions,
                })
            }
            RawTraceEvent::Checkpoint {
                sequence,
                recorded_at,
                run_id,
                model_turn_id,
                attempt_id,
                checkpoint,
            } => Ok(StoredFrame::Checkpoint {
                sequence,
                recorded_at,
                run_id,
                model_turn_id,
                attempt_id,
                checkpoint,
            }),
            RawTraceEvent::ErrorChain {
                sequence,
                recorded_at,
                run_id,
                causes,
            } => Ok(StoredFrame::ErrorChain {
                sequence,
                recorded_at,
                run_id,
                causes,
            }),
        }
    }

    fn write_single_cas_chunk_rolling(
        &mut self,
        principal: &str,
        slice: &[u8],
        force_skip_compression: bool,
        timestamp_ms: i64,
    ) -> io::Result<CasChunkRef> {
        let current_bucket_id = timestamp_ms.div_euclid(ROLLING_BUCKET_MS);
        let digest = cas_chunk_digest(principal, slice);
        let digest_hex = crate::interaction_observation::hex(&digest);
        // 同桶内复用已有 Rolling CAS 块（跨桶不跨引用，避免旧桶淘汰产生悬空）。
        if let Some((raw_len, codec)) = self.cas_index.get(&digest).and_then(|loc| match loc {
            CasLocation::RollingBucket {
                bucket_id,
                raw_len,
                codec,
                ..
            } if bucket_id == current_bucket_id => Some((raw_len, codec)),
            _ => None,
        }) {
            return Ok(CasChunkRef {
                digest_hex,
                raw_len,
                codec: codec as u8,
            });
        }
        let (codec, stored) = compress_chunk(slice, force_skip_compression);
        let bucket = self.ensure_bucket(timestamp_ms)?;
        let (offset, written) =
            bucket.write_cas_chunk(&digest, codec, slice.len() as u32, &stored)?;
        *self.bucket_sizes.entry(current_bucket_id).or_insert(0) += written;
        self.rolling_bytes.fetch_add(written, Ordering::AcqRel);
        self.cas_index.insert(
            digest,
            CasLocation::RollingBucket {
                bucket_id: current_bucket_id,
                offset,
                stored_len: stored.len() as u32,
                raw_len: slice.len() as u32,
                codec,
            },
        );
        Ok(CasChunkRef {
            digest_hex,
            raw_len: slice.len() as u32,
            codec: codec as u8,
        })
    }

    fn write_cas_chunks_rolling(
        &mut self,
        principal: &str,
        raw: &[u8],
        force_skip_compression: bool,
        timestamp_ms: i64,
    ) -> io::Result<Vec<CasChunkRef>> {
        let boundaries = if force_skip_compression {
            vec![(0, raw.len())]
        } else {
            chunk_boundaries(raw)
        };
        let mut chunks = Vec::with_capacity(boundaries.len());
        for (start, end) in boundaries {
            let chunk = self.write_single_cas_chunk_rolling(
                principal,
                &raw[start..end],
                force_skip_compression,
                timestamp_ms,
            )?;
            chunks.push(chunk);
        }
        Ok(chunks)
    }

    fn encode_bytes_to_stored_payload(
        &mut self,
        principal: &str,
        lookup: ContentLookup<'_>,
        raw: &[u8],
        encoding: &str,
        force_skip_compression: bool,
        timestamp_ms: i64,
    ) -> io::Result<StoredPayload> {
        // 1. 合法 JSON 中优先执行三类结构化去重：Content Store 摘要回指、已登记 Artifact 复用、
        // 内嵌高熵 Base64 媒体字段跳过 Zstd 直存本地 CAS；若替换后的骨架仍 >= 4 KiB，继续走 FastCDC/CAS。
        if !force_skip_compression
            && matches!(encoding, "utf8" | "json_bytes")
            && let Some(sub) = substitute_with_lookup(raw, lookup, &mut |media_slice| {
                self.write_single_cas_chunk_rolling(principal, media_slice, true, timestamp_ms)
            })?
            && sub.changed
        {
            let body = if sub.skeleton_bytes.len() < FASTCDC_MIN_INPUT {
                let (codec, compressed) = compress_chunk(&sub.skeleton_bytes, false);
                ContentRefBody::Inline {
                    codec: codec as u8,
                    raw_len: sub.skeleton_bytes.len() as u32,
                    data: compressed,
                }
            } else {
                let chunks = self.write_cas_chunks_rolling(
                    principal,
                    &sub.skeleton_bytes,
                    false,
                    timestamp_ms,
                )?;
                ContentRefBody::CasChunks {
                    raw_len: sub.skeleton_bytes.len() as u64,
                    chunks,
                }
            };
            return Ok(StoredPayload::ContentRefJson {
                body,
                encoding: encoding.to_owned(),
                refs: sub.content_refs,
                embedded_cas_chunks: sub.embedded_cas_chunks,
            });
        }

        // 2. 高熵 Base64 媒体快速路径：跳过无意义的 Zstd 压缩，仅做 CAS 去重直存。
        let high_entropy_media = force_skip_compression || is_high_entropy_base64(raw);

        // 3. 大于等于 4 KiB 走 FastCDC + 本地 CAS；小于 4 KiB 直接整块压缩内联。
        if raw.len() < FASTCDC_MIN_INPUT && !high_entropy_media {
            let (codec, stored) = compress_chunk(raw, false);
            return Ok(StoredPayload::InlineBytes {
                codec: codec as u8,
                raw_len: raw.len() as u32,
                encoding: encoding.to_owned(),
                data: stored,
            });
        }

        let chunks =
            self.write_cas_chunks_rolling(principal, raw, high_entropy_media, timestamp_ms)?;
        Ok(StoredPayload::CasChunks {
            raw_len: raw.len() as u64,
            encoding: encoding.to_owned(),
            chunks,
        })
    }

    fn write_frame_to_rolling(
        &mut self,
        trace_id: &str,
        state: &Arc<FlightTraceState>,
        frame: &StoredFrame,
        timestamp_ms: i64,
    ) -> io::Result<()> {
        let bucket_id = timestamp_ms.div_euclid(ROLLING_BUCKET_MS);
        let bucket = self.ensure_bucket(timestamp_ms)?;
        let (frame_bytes, total_disk_bytes) = bucket.write_frame(trace_id, frame)?;
        *self.bucket_sizes.entry(bucket_id).or_insert(0) += total_disk_bytes;
        self.rolling_bytes
            .fetch_add(total_disk_bytes, Ordering::AcqRel);

        let events_delta = match frame {
            StoredFrame::StreamBlock { chunks, .. } => chunks.len().max(1) as u64,
            _ => 1,
        };
        state.bytes_written.fetch_add(frame_bytes, Ordering::AcqRel);
        state.event_count.fetch_add(events_delta, Ordering::AcqRel);

        let mut idx = self.index.write();
        if let Some(meta) = idx.rolling_traces.get_mut(trace_id) {
            meta.buckets.insert(bucket_id);
            meta.bytes_written = state.bytes_written.load(Ordering::Acquire);
            meta.event_count = state.event_count.load(Ordering::Acquire);
            for content_ref in frame.content_refs() {
                if !meta
                    .content_refs
                    .iter()
                    .any(|r| r.digest_hex == content_ref.digest_hex)
                {
                    meta.content_refs.push(content_ref.clone());
                }
            }
        }
        Ok(())
    }

    fn sync_rolling_state(
        &self,
        trace_id: &str,
        state: &Arc<FlightTraceState>,
        completed_at: Option<i64>,
    ) {
        let mut reasons: Vec<String> = state.reasons.iter().map(|r| r.key().clone()).collect();
        reasons.sort();
        let finished = state.finished.load(Ordering::Acquire) || completed_at.is_some();
        let status = if reasons.is_empty() && finished {
            "complete"
        } else if reasons.is_empty() {
            "running"
        } else {
            "partial"
        }
        .to_owned();
        let mut idx = self.index.write();
        if let Some(meta) = idx.rolling_traces.get_mut(trace_id) {
            meta.status = status;
            meta.reasons = reasons;
            meta.bytes_written = state.bytes_written.load(Ordering::Acquire);
            meta.event_count = state.event_count.load(Ordering::Acquire);
            if completed_at.is_some() {
                meta.completed_at = completed_at;
            }
        }
    }

    fn flush_trace(&mut self, trace_id: &str) -> io::Result<()> {
        let pending = self.coalescer.drain_trace(trace_id);
        for block in pending {
            self.write_coalesced_block(block)?;
        }
        if let Some(bucket) = self.active_bucket.as_mut() {
            bucket.flush()?;
        }
        Ok(())
    }

    fn flush_all_coalesced(&mut self) -> io::Result<()> {
        let pending = self.coalescer.drain_all();
        for block in pending {
            self.write_coalesced_block(block)?;
        }
        Ok(())
    }

    fn build_snapshot(
        &mut self,
        trace_id: &str,
        through_sequence: i64,
    ) -> io::Result<FlightTraceSnapshot> {
        let pinned_path = self
            .pinned_dir
            .join(PINNED_TRACES_SUBDIR)
            .join(format!("{trace_id}.bin"));
        let prefer_rolling_over_pinned = self
            .index
            .read()
            .pinned_manifests
            .get(trace_id)
            .is_some_and(|m| {
                m.promotion_reason == PromotionReason::RecoveredRequest
                    || m.reasons
                        .iter()
                        .any(|reason| reason == REASON_RECOVERED_ATTEMPT_TRIMMED)
            });

        // 若 Pinned 副本因 RecoveredRequest 经过裁剪，而 Rolling 热池内仍保留完整帧，
        // 优先从 Rolling 导出完整快照；Rolling 过期淘汰后再回退到裁剪后的 Pinned 副本。
        if prefer_rolling_over_pinned
            && let Ok(rolling) = self.build_rolling_snapshot(trace_id, through_sequence)
            && !rolling.frames.is_empty()
        {
            return Ok(rolling);
        }

        if pinned_path.is_file() {
            return self.build_pinned_snapshot(&pinned_path, through_sequence);
        }

        self.build_rolling_snapshot(trace_id, through_sequence)
    }

    fn build_pinned_snapshot(
        &self,
        pinned_path: &Path,
        through_sequence: i64,
    ) -> io::Result<FlightTraceSnapshot> {
        let mut frames = Vec::new();
        let file = File::open(pinned_path)?;
        let bytes = file.metadata()?.len();
        let mut reader = BufReader::new(file);
        while let Some((_tid, frame)) = decode_binary_frame(&mut reader)? {
            if frame.sequence() <= through_sequence {
                frames.push(frame);
            }
        }
        let cas_locations = self.resolve_pinned_cas_sources(&frames);
        Ok(FlightTraceSnapshot {
            bytes,
            frames,
            cas_locations,
        })
    }

    fn build_rolling_snapshot(
        &self,
        trace_id: &str,
        through_sequence: i64,
    ) -> io::Result<FlightTraceSnapshot> {
        let buckets = self
            .index
            .read()
            .rolling_traces
            .get(trace_id)
            .map(|m| m.buckets.clone())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "trace is unavailable"))?;

        let mut frames = Vec::new();
        let mut total_bytes = 0u64;
        let mut cas_locations = HashMap::new();
        for bucket_id in buckets {
            let dat_path = self.rolling_dir.join(format!("bucket-{bucket_id}.dat"));
            let idx_path = self.rolling_dir.join(format!("bucket-{bucket_id}.idx"));
            if !dat_path.is_file() || !idx_path.is_file() {
                continue;
            }
            let mut dat_file = File::open(&dat_path)?;
            let idx_content = fs::read_to_string(&idx_path)?;
            let mut bucket_cas_map: Option<HashMap<String, SnapshotCasSource>> = None;
            for line in idx_content.lines() {
                let mut parts = line.split_whitespace();
                let Some(tid) = parts.next() else { continue };
                if tid != trace_id {
                    continue;
                }
                let Some(offset) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
                    continue;
                };
                let Some(len) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
                    continue;
                };
                let Some(min_seq) = parts.next().and_then(|s| s.parse::<i64>().ok()) else {
                    continue;
                };
                if min_seq > through_sequence {
                    continue;
                }
                dat_file.seek(SeekFrom::Start(offset))?;
                let mut buf = vec![0u8; len as usize];
                dat_file.read_exact(&mut buf)?;
                let mut cursor = io::Cursor::new(buf);
                if let Some((_tid, frame)) = decode_binary_frame(&mut cursor)? {
                    let mut needed = BTreeSet::new();
                    frame.cas_digests(&mut needed);
                    if !needed.is_empty() {
                        let map =
                            bucket_cas_map.get_or_insert_with(|| scan_bucket_cas_chunks(&dat_path));
                        for digest in needed {
                            if let Some(src) = map.get(&digest) {
                                cas_locations.insert(digest, src.clone());
                            }
                        }
                    }
                    total_bytes = total_bytes.saturating_add(len);
                    frames.push(frame);
                }
            }
        }
        Ok(FlightTraceSnapshot {
            bytes: total_bytes,
            frames,
            cas_locations,
        })
    }

    fn read_prefix_diagnostics(&self, trace_id: &str) -> Vec<DecisionCheckpoint> {
        let (buckets, pinned_fallback) = {
            let idx = self.index.read();
            let rolling_buckets = idx
                .rolling_traces
                .get(trace_id)
                .filter(|m| !m.buckets.is_empty())
                .map(|m| m.buckets.iter().copied().collect::<Vec<_>>());
            let pinned_cps = idx.pinned_manifests.get(trace_id).map(|m| {
                m.checkpoints
                    .iter()
                    .filter(|cp| matches!(cp, DecisionCheckpoint::PrefixDiagnostics { .. }))
                    .cloned()
                    .collect::<Vec<_>>()
            });
            (rolling_buckets, pinned_cps)
        };

        if let Some(buckets) = buckets {
            match self.scan_rolling_prefix_diagnostics(trace_id, &buckets) {
                Ok(found) if !found.is_empty() || pinned_fallback.is_none() => return found,
                Ok(_) => {}
                Err(error) => {
                    tracing::debug!(
                        %error,
                        %trace_id,
                        "fail-open while scanning rolling trace prefix diagnostics"
                    );
                }
            }
        }
        pinned_fallback.unwrap_or_default()
    }

    fn scan_rolling_prefix_diagnostics(
        &self,
        trace_id: &str,
        buckets: &[i64],
    ) -> io::Result<Vec<DecisionCheckpoint>> {
        let mut checkpoints = Vec::new();
        for bucket_id in buckets {
            let dat_path = self.rolling_dir.join(format!("bucket-{bucket_id}.dat"));
            let idx_path = self.rolling_dir.join(format!("bucket-{bucket_id}.idx"));
            if !dat_path.is_file() || !idx_path.is_file() {
                continue;
            }
            let mut dat_file = File::open(&dat_path)?;
            let idx_content = fs::read_to_string(&idx_path)?;
            for line in idx_content.lines() {
                let mut parts = line.split_whitespace();
                let Some(tid) = parts.next() else { continue };
                if tid != trace_id {
                    continue;
                }
                let Some(offset) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
                    continue;
                };
                let Some(len) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
                    continue;
                };
                dat_file.seek(SeekFrom::Start(offset))?;
                let mut buf = vec![0u8; len as usize];
                dat_file.read_exact(&mut buf)?;
                let mut cursor = io::Cursor::new(buf);
                if let Some((
                    _tid,
                    StoredFrame::Checkpoint {
                        checkpoint: cp @ DecisionCheckpoint::PrefixDiagnostics { .. },
                        ..
                    },
                )) = decode_binary_frame(&mut cursor)?
                {
                    checkpoints.push(cp);
                }
            }
        }
        Ok(checkpoints)
    }

    fn resolve_pinned_cas_sources(
        &self,
        frames: &[StoredFrame],
    ) -> HashMap<String, SnapshotCasSource> {
        let mut needed = BTreeSet::new();
        for frame in frames {
            frame.cas_digests(&mut needed);
        }
        let mut out = HashMap::new();
        for digest_hex in needed {
            let path = pinned_cas_path(&self.pinned_dir, &digest_hex);
            if let Ok(mut file) = File::open(&path) {
                let mut hdr = [0u8; 5];
                if file.read_exact(&mut hdr).is_ok()
                    && let Some(codec) = ChunkCodec::from_byte(hdr[0])
                {
                    let raw_len = u32::from_le_bytes(hdr[1..5].try_into().unwrap());
                    out.insert(
                        digest_hex,
                        SnapshotCasSource::PinnedFile {
                            path,
                            raw_len,
                            codec,
                        },
                    );
                }
            }
        }
        out
    }

    fn handle_pin(&mut self, request: PinRequest) -> io::Result<PinnedManifest> {
        let _ = self.flush_trace(&request.trace_id);

        // 先收集当前 Trace 的帧与 Rolling CAS 源；若已固化则直接返回既有清单。
        if let Some(existing) = self
            .index
            .read()
            .pinned_manifests
            .get(&request.trace_id)
            .cloned()
        {
            return Ok(existing);
        }

        let snapshot = self
            .build_snapshot(&request.trace_id, i64::MAX)
            .unwrap_or_else(|_| FlightTraceSnapshot {
                bytes: 0,
                frames: Vec::new(),
                cas_locations: HashMap::new(),
            });

        let rolling_meta = self
            .index
            .read()
            .rolling_traces
            .get(&request.trace_id)
            .cloned();

        // 与 Bundle 共用物理帧顺序；无快照帧的旧记录或平台操作才使用请求上下文。
        let runtime_snapshot = snapshot
            .runtime_snapshot()
            .cloned()
            .unwrap_or(request.runtime_snapshot);
        // 若为 RecoveredRequest，只固化失败尝试、决策检查点、错误因果链与请求骨架，不固化后续正常的长流式输出。
        let original_frame_count = snapshot.frames.len();
        let mut frames: Vec<StoredFrame> = if request.reason == PromotionReason::RecoveredRequest
            && let Some(failed_attempts) = &request.failed_attempt_ids
        {
            snapshot
                .frames
                .into_iter()
                .filter(|frame| match frame {
                    StoredFrame::Checkpoint { .. } | StoredFrame::ErrorChain { .. } => true,
                    StoredFrame::StreamBlock {
                        attempt_id,
                        direction,
                        ..
                    } => {
                        if direction == "client_to_platform" {
                            true
                        } else {
                            attempt_id
                                .as_deref()
                                .is_some_and(|id| failed_attempts.contains(id))
                        }
                    }
                    StoredFrame::Wire {
                        attempt_id,
                        direction,
                        message_type,
                        ..
                    } => {
                        if direction == "client_to_platform" || message_type == "request_head" {
                            true
                        } else if let Some(att) = attempt_id.as_deref() {
                            failed_attempts.contains(att)
                        } else {
                            message_type != "body_chunk" && message_type != "sse_chunk"
                        }
                    }
                })
                .collect()
        } else {
            snapshot.frames
        };
        let trimmed_for_recovery = frames.len() < original_frame_count;

        // 校验并补存未受当前 interaction_id 保护的 Content Store 正文到 `pinned/cas/`，防止固化引用悬空。
        let principal = rolling_meta
            .as_ref()
            .map(|m| m.principal.clone())
            .unwrap_or_default();
        let mut cas_digests = BTreeSet::new();
        let mut pinned_delta_bytes = 0u64;

        for frame in &mut frames {
            // 1. 搬运帧引用的 Rolling CAS 块到 `pinned/cas/`
            let mut frame_cas = BTreeSet::new();
            frame.cas_digests(&mut frame_cas);
            for digest_hex in frame_cas {
                if let Some(src) = snapshot.cas_locations.get(&digest_hex) {
                    pinned_delta_bytes += self.ensure_pinned_cas_from_source(&digest_hex, src)?;
                }
                cas_digests.insert(digest_hex);
            }

            // 2. 若帧内有未受 DB 引用保护的 Content Store 摘要，将未受保护的正文回填；
            // 若仍余受 DB 引用保护的 `$stravia_content_ref` 或内嵌 `$stravia_cas_ref`，
            // 保留 `ContentRefJson` 以便导出透明回填，否则落入本地 `pinned/cas/` 避免悬空。
            if !request.unprotected_contents.is_empty()
                && !frame.content_refs().is_empty()
                && let StoredFrame::Wire {
                    payload:
                        StoredPayload::ContentRefJson {
                            body,
                            encoding,
                            refs,
                            embedded_cas_chunks,
                        },
                    ..
                } = frame
            {
                let has_unprotected = refs
                    .iter()
                    .any(|r| request.unprotected_contents.contains_key(&r.digest_hex));
                let raw_json_opt = if has_unprotected {
                    decode_content_ref_body_bytes(body, &snapshot.cas_locations).ok()
                } else {
                    None
                };
                if let Some(raw_json) = raw_json_opt
                    && let Ok(mut parsed) = serde_json::from_slice::<Value>(&raw_json)
                {
                    if let Err(error) =
                        restore_content_refs(&mut parsed, &mut |digest_hex, _fmt| {
                            Ok(request.unprotected_contents.get(digest_hex).cloned())
                        })
                    {
                        tracing::warn!(%error, trace_id = %request.trace_id, "failed to backfill unprotected content refs during pin");
                    } else if let Ok(materialized) = serde_json::to_vec(&parsed) {
                        let remaining_refs: Vec<ContentRefMeta> = refs
                            .iter()
                            .filter(|r| !request.unprotected_contents.contains_key(&r.digest_hex))
                            .cloned()
                            .collect();
                        let original_encoding = encoding.clone();
                        let kept_embedded_cas = embedded_cas_chunks.clone();
                        if remaining_refs.is_empty() && kept_embedded_cas.is_empty() {
                            let (new_payload, added_digests, added_bytes) = self
                                .store_bytes_into_pinned_cas(
                                    &principal,
                                    &materialized,
                                    &original_encoding,
                                )?;
                            cas_digests.extend(added_digests);
                            pinned_delta_bytes += added_bytes;
                            if let StoredFrame::Wire { payload, .. } = frame {
                                *payload = new_payload;
                            }
                        } else {
                            let new_body = if materialized.len() < FASTCDC_MIN_INPUT {
                                let (new_codec, compressed) = compress_chunk(&materialized, false);
                                ContentRefBody::Inline {
                                    codec: new_codec as u8,
                                    raw_len: materialized.len() as u32,
                                    data: compressed,
                                }
                            } else {
                                let (cas_payload, added_digests, added_bytes) = self
                                    .store_bytes_into_pinned_cas(
                                        &principal,
                                        &materialized,
                                        &original_encoding,
                                    )?;
                                cas_digests.extend(added_digests);
                                pinned_delta_bytes += added_bytes;
                                match cas_payload {
                                    StoredPayload::CasChunks {
                                        raw_len, chunks, ..
                                    } => ContentRefBody::CasChunks { raw_len, chunks },
                                    StoredPayload::InlineBytes {
                                        codec,
                                        raw_len,
                                        data,
                                        ..
                                    } => ContentRefBody::Inline {
                                        codec,
                                        raw_len,
                                        data,
                                    },
                                    _ => {
                                        let (new_codec, compressed) =
                                            compress_chunk(&materialized, false);
                                        ContentRefBody::Inline {
                                            codec: new_codec as u8,
                                            raw_len: materialized.len() as u32,
                                            data: compressed,
                                        }
                                    }
                                }
                            };
                            if let StoredFrame::Wire { payload, .. } = frame {
                                *payload = StoredPayload::ContentRefJson {
                                    body: new_body,
                                    encoding: original_encoding,
                                    refs: remaining_refs,
                                    embedded_cas_chunks: kept_embedded_cas,
                                };
                            }
                        }
                    }
                }
            }
        }

        // 从帧中提取所有检查点与结构化错误因果链摘要，同时附加本次 Pin 请求提供的错误链。
        let mut checkpoints = Vec::new();
        let mut error_chain = request.error_chain;
        for frame in &frames {
            match frame {
                StoredFrame::Checkpoint { checkpoint, .. } => checkpoints.push(checkpoint.clone()),
                StoredFrame::ErrorChain { causes, .. } => {
                    for cause in causes {
                        if !error_chain.contains(cause) {
                            error_chain.push(cause.clone());
                        }
                    }
                }
                _ => {}
            }
        }

        // 写入固化后的紧凑二进制 Trace 文件（原子写入 + fsync）。
        let trace_path = self
            .pinned_dir
            .join(PINNED_TRACES_SUBDIR)
            .join(format!("{}.bin", request.trace_id));
        let trace_bytes = write_pinned_trace_file(&trace_path, &request.trace_id, &frames)?;
        pinned_delta_bytes += trace_bytes;

        // 截取内存 Ring Tracing 窗口。
        let (run_id_hint, op_id_hint) = match &request.owner {
            TraceOwner::InferenceRun { run_id, .. } => (Some(run_id.as_str()), None),
            TraceOwner::PlatformOp { op_id, .. } => (None, Some(op_id.as_str())),
            TraceOwner::RejectedRequest { .. } => (None, None),
        };
        let tracing_window = snapshot_for_error(
            run_id_hint,
            op_id_hint,
            request.provider_id_hint.as_deref(),
            request.pinned_at,
        );

        let event_count: u64 = frames
            .iter()
            .map(|f| match f {
                StoredFrame::StreamBlock { chunks, .. } => chunks.len().max(1) as u64,
                _ => 1,
            })
            .sum();

        let (mut reasons, created_at, completed_at) = match rolling_meta {
            Some(meta) => (meta.reasons, meta.created_at, meta.completed_at),
            None => (Vec::new(), request.pinned_at, Some(request.pinned_at)),
        };
        if trimmed_for_recovery
            && !reasons
                .iter()
                .any(|reason| reason == REASON_RECOVERED_ATTEMPT_TRIMMED)
        {
            reasons.push(REASON_RECOVERED_ATTEMPT_TRIMMED.to_owned());
            reasons.sort();
        }
        let status = if reasons.is_empty() {
            "complete".to_owned()
        } else {
            "partial".to_owned()
        };

        let manifest = PinnedManifest {
            schema_version: PINNED_MANIFEST_SCHEMA_VERSION,
            trace_id: request.trace_id.clone(),
            owner: request.owner.clone(),
            status,
            bytes_written: trace_bytes,
            event_count,
            reasons,
            created_at,
            completed_at,
            pinned_at: request.pinned_at,
            expires_at: request.expires_at,
            promotion_reason: request.reason,
            runtime_snapshot,
            error_fingerprint: request.error_fingerprint,
            error_chain,
            linked_ops: request.linked_ops.clone(),
            linked_run_id: request.linked_run_id,
            checkpoints,
            tracing_window,
            cas_digests: cas_digests.into_iter().collect(),
            subject_name: request.subject_name,
            summary_message: request.summary_message,
            http_status: request.http_status,
            error_code: request.error_code,
        };

        let manifest_path = self
            .pinned_dir
            .join(PINNED_MANIFESTS_SUBDIR)
            .join(format!("{}.json", manifest.trace_id));
        let manifest_bytes = write_pinned_manifest_atomic(&manifest_path, &manifest)?;
        pinned_delta_bytes += manifest_bytes;

        self.pinned_bytes
            .fetch_add(pinned_delta_bytes, Ordering::AcqRel);
        self.index.write().insert_pinned(manifest.clone());

        // PlatformOp 单主体条数封顶（默认保留最近 20 条）。
        if let TraceOwner::PlatformOp {
            domain, subject_id, ..
        } = &manifest.owner
        {
            self.enforce_platform_op_subject_cap(domain, subject_id.as_deref())?;
        }

        // 推理错误固化时：按需级联固化紧邻前序上下文 Run（最多 2 个）与关联平台操作 `linked_ops`。
        if let TraceOwner::InferenceRun {
            interaction_id: Some(iid),
            run_id: parent_run_id,
        } = &request.owner
        {
            for (pred_trace_id, pred_run_id) in request.predecessor_trace_ids {
                if !self
                    .index
                    .read()
                    .pinned_manifests
                    .contains_key(&pred_trace_id)
                    && let Err(error) = self.handle_pin(PinRequest {
                        trace_id: pred_trace_id.clone(),
                        owner: TraceOwner::InferenceRun {
                            interaction_id: Some(iid.clone()),
                            run_id: pred_run_id,
                        },
                        reason: PromotionReason::ContextPredecessor,
                        pinned_at: request.pinned_at,
                        expires_at: None,
                        runtime_snapshot: RuntimeSnapshot::current(),
                        error_fingerprint: None,
                        error_chain: Vec::new(),
                        linked_ops: Vec::new(),
                        linked_run_id: Some(parent_run_id.clone()),
                        subject_name: None,
                        summary_message: Some(
                            "Context predecessor pinned for interaction error".into(),
                        ),
                        http_status: None,
                        error_code: None,
                        failed_attempt_ids: None,
                        unprotected_contents: HashMap::new(),
                        predecessor_trace_ids: Vec::new(),
                        provider_id_hint: None,
                    })
                {
                    tracing::warn!(%error, trace_id = %pred_trace_id, "failed to cascade-pin predecessor trace");
                }
            }
            let platform_retention_ms = i64::from(self.retention_days.max(1)) * 24 * 60 * 60 * 1000;
            for linked in &request.linked_ops {
                // 若关联的 PlatformOp 仍在 rolling 池尚未固化，立即级联固化！
                let rolling_tid = self
                    .index
                    .read()
                    .rolling_traces
                    .values()
                    .find(|m| matches!(&m.owner, TraceOwner::PlatformOp { op_id, .. } if op_id == &linked.op_id))
                    .map(|m| m.trace_id.clone());
                if let Some(tid) = rolling_tid
                    && !self.index.read().pinned_manifests.contains_key(&tid)
                    && let Err(error) = self.handle_pin(PinRequest {
                        trace_id: tid.clone(),
                        owner: TraceOwner::PlatformOp {
                            domain: linked.domain.clone(),
                            subject_id: linked.subject_id.clone(),
                            op_id: linked.op_id.clone(),
                        },
                        reason: PromotionReason::LinkedCascade,
                        pinned_at: request.pinned_at,
                        expires_at: Some(request.pinned_at.saturating_add(platform_retention_ms)),
                        runtime_snapshot: RuntimeSnapshot::current(),
                        error_fingerprint: None,
                        error_chain: Vec::new(),
                        linked_ops: Vec::new(),
                        linked_run_id: Some(parent_run_id.clone()),
                        subject_name: None,
                        summary_message: Some(format!(
                            "Cascade pinned from failed run: {}",
                            linked.reason
                        )),
                        http_status: None,
                        error_code: None,
                        failed_attempt_ids: None,
                        unprotected_contents: HashMap::new(),
                        predecessor_trace_ids: Vec::new(),
                        provider_id_hint: linked.subject_id.clone(),
                    })
                {
                    tracing::warn!(%error, op_id = %linked.op_id, "failed to cascade-pin linked platform op");
                }
            }
        }

        Ok(manifest)
    }

    fn ensure_pinned_cas_from_source(
        &self,
        digest_hex: &str,
        src: &SnapshotCasSource,
    ) -> io::Result<u64> {
        let dest = pinned_cas_path(&self.pinned_dir, digest_hex);
        if dest.is_file() {
            return Ok(0);
        }
        let (codec, raw_len, stored_bytes) = match src {
            SnapshotCasSource::RollingBucket {
                path,
                offset,
                stored_len,
                raw_len,
                codec,
            } => {
                let mut file = File::open(path)?;
                file.seek(SeekFrom::Start(*offset))?;
                let mut buf = vec![0u8; *stored_len as usize];
                file.read_exact(&mut buf)?;
                (*codec, *raw_len, buf)
            }
            SnapshotCasSource::PinnedFile {
                path,
                raw_len,
                codec,
            } => {
                let bytes = fs::read(path)?;
                if bytes.len() < 5 {
                    return Ok(0);
                }
                (*codec, *raw_len, bytes[5..].to_vec())
            }
        };
        write_pinned_cas_blob(&dest, codec, raw_len, &stored_bytes)
    }

    fn store_bytes_into_pinned_cas(
        &self,
        principal: &str,
        raw: &[u8],
        encoding: &str,
    ) -> io::Result<(StoredPayload, Vec<String>, u64)> {
        let boundaries = chunk_boundaries(raw);
        let mut chunks = Vec::with_capacity(boundaries.len());
        let mut digests = Vec::with_capacity(boundaries.len());
        let mut added_bytes = 0u64;
        for (start, end) in boundaries {
            let slice = &raw[start..end];
            let digest = cas_chunk_digest(principal, slice);
            let digest_hex = crate::interaction_observation::hex(&digest);
            let dest = pinned_cas_path(&self.pinned_dir, &digest_hex);
            let (codec, stored) = compress_chunk(slice, false);
            if !dest.is_file() {
                added_bytes += write_pinned_cas_blob(&dest, codec, slice.len() as u32, &stored)?;
            }
            chunks.push(CasChunkRef {
                digest_hex: digest_hex.clone(),
                raw_len: slice.len() as u32,
                codec: codec as u8,
            });
            digests.push(digest_hex);
        }
        Ok((
            StoredPayload::CasChunks {
                raw_len: raw.len() as u64,
                encoding: encoding.to_owned(),
                chunks,
            },
            digests,
            added_bytes,
        ))
    }

    fn enforce_platform_op_subject_cap(
        &mut self,
        domain: &str,
        subject_id: Option<&str>,
    ) -> io::Result<()> {
        let mut matching: Vec<(i64, String)> = {
            let idx = self.index.read();
            idx.pinned_manifests
                .values()
                .filter(|m| matches!(&m.owner, TraceOwner::PlatformOp { domain: d, subject_id: sid, .. } if d == domain && sid.as_deref() == subject_id))
                .map(|m| (m.pinned_at, m.trace_id.clone()))
                .collect()
        };
        if matching.len() <= PLATFORM_OP_SUBJECT_CAP {
            return Ok(());
        }
        matching.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let to_evict = matching.len() - PLATFORM_OP_SUBJECT_CAP;
        for (_, tid) in matching.into_iter().take(to_evict) {
            self.remove_pinned_trace(&tid)?;
        }
        self.gc_pinned_cas()?;
        Ok(())
    }

    fn handle_ingest_crash(
        &mut self,
        crash: CrashRecord,
        retention_days: u32,
    ) -> io::Result<PinnedManifest> {
        let op_id = format!("crash-{}", crash.crash_id);
        let trace_id = stravia_runtime_contract::identifier::new_type_id(
            stravia_runtime_contract::identifier::prefix::TRC,
        );
        let expires_at = crash
            .occurred_at
            .saturating_add(i64::from(retention_days.max(1)) * 24 * 60 * 60 * 1000);
        let cause = crash.to_error_cause();
        let fingerprint = super::checkpoints::compute_error_fingerprint(
            &super::checkpoints::ErrorFingerprintInput {
                stage: "process",
                error_code: "process_panic",
                domain_or_vendor: "process_crash",
                protocol: "internal",
                http_status: None,
                upstream_error_type: crash.location.as_deref().unwrap_or("unknown"),
            },
        );
        let mut details = BTreeMap::new();
        if let Some(loc) = &crash.location {
            details.insert("location".into(), loc.clone());
        }
        if !crash.backtrace_summary.is_empty() {
            details.insert("backtrace".into(), crash.backtrace_summary.join("\n"));
        }
        let checkpoint = DecisionCheckpoint::PlatformStep {
            step: "process_panic".into(),
            outcome: "crashed".into(),
            details,
        };
        let frame = StoredFrame::Checkpoint {
            sequence: 1,
            recorded_at: crash.occurred_at,
            run_id: crash.active_run_id.clone(),
            model_turn_id: None,
            attempt_id: None,
            checkpoint: checkpoint.clone(),
        };
        let trace_path = self
            .pinned_dir
            .join(PINNED_TRACES_SUBDIR)
            .join(format!("{trace_id}.bin"));
        let trace_bytes = write_pinned_trace_file(&trace_path, &trace_id, &[frame])?;
        let manifest = PinnedManifest {
            schema_version: PINNED_MANIFEST_SCHEMA_VERSION,
            trace_id: trace_id.clone(),
            owner: TraceOwner::PlatformOp {
                domain: "process_crash".into(),
                subject_id: Some("stravia-process".into()),
                op_id,
            },
            status: "complete".into(),
            bytes_written: trace_bytes,
            event_count: 1,
            reasons: Vec::new(),
            created_at: crash.occurred_at,
            completed_at: Some(crash.occurred_at),
            pinned_at: crash.occurred_at,
            expires_at: Some(expires_at),
            promotion_reason: PromotionReason::PlatformError,
            runtime_snapshot: crash.to_runtime_snapshot(),
            error_fingerprint: Some(fingerprint),
            error_chain: vec![cause],
            linked_ops: Vec::new(),
            linked_run_id: crash.active_run_id,
            checkpoints: vec![checkpoint],
            tracing_window: Vec::new(),
            cas_digests: Vec::new(),
            subject_name: Some("Stravia Process".into()),
            summary_message: Some(crash.message),
            http_status: None,
            error_code: Some("process_panic".into()),
        };
        let manifest_path = self
            .pinned_dir
            .join(PINNED_MANIFESTS_SUBDIR)
            .join(format!("{trace_id}.json"));
        let manifest_bytes = write_pinned_manifest_atomic(&manifest_path, &manifest)?;
        self.pinned_bytes
            .fetch_add(trace_bytes + manifest_bytes, Ordering::AcqRel);
        self.index.write().insert_pinned(manifest.clone());
        self.enforce_platform_op_subject_cap("process_crash", Some("stravia-process"))?;
        Ok(manifest)
    }

    fn handle_sweep_rolling(&mut self, now_ms: i64) -> io::Result<u64> {
        let cutoff = now_ms.saturating_sub(ROLLING_RETENTION_MS);
        let mut expired_buckets = Vec::new();
        for &bucket_id in self.bucket_sizes.keys() {
            let bucket_end = (bucket_id + 1).saturating_mul(ROLLING_BUCKET_MS);
            if bucket_end < cutoff {
                expired_buckets.push(bucket_id);
            }
        }
        // 同时扫描磁盘以覆盖启动恢复后的残留桶。
        if let Ok(entries) = fs::read_dir(&self.rolling_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if let Some(bucket_id) = parse_bucket_id(&name) {
                    let bucket_end = (bucket_id + 1).saturating_mul(ROLLING_BUCKET_MS);
                    if bucket_end < cutoff && !expired_buckets.contains(&bucket_id) {
                        expired_buckets.push(bucket_id);
                    }
                }
            }
        }
        let mut removed_buckets = 0u64;
        for bucket_id in expired_buckets {
            if self
                .active_bucket
                .as_ref()
                .is_some_and(|b| b.bucket_id == bucket_id)
                && let Some(mut active) = self.active_bucket.take()
                && let Err(error) = active.flush()
            {
                tracing::warn!(%error, bucket_id, "failed to flush expired rolling bucket before removal");
            }
            let dat_path = self.rolling_dir.join(format!("bucket-{bucket_id}.dat"));
            let idx_path = self.rolling_dir.join(format!("bucket-{bucket_id}.idx"));
            let freed = remove_file_if_exists(&dat_path) + remove_file_if_exists(&idx_path);
            self.bucket_sizes.remove(&bucket_id);
            self.cas_index.remove_bucket(bucket_id);
            self.index.write().remove_rolling_bucket(bucket_id);
            subtract_saturating(&self.rolling_bytes, freed);
            removed_buckets += 1;
        }
        Ok(removed_buckets)
    }

    fn handle_sweep_platform_ops(&mut self, now_ms: i64) -> io::Result<u64> {
        let expired: Vec<String> = {
            let idx = self.index.read();
            idx.pinned_manifests
                .values()
                .filter(|m| {
                    matches!(m.owner, TraceOwner::PlatformOp { .. })
                        && m.expires_at.is_some_and(|exp| exp <= now_ms)
                })
                .map(|m| m.trace_id.clone())
                .collect()
        };
        let count = expired.len() as u64;
        for tid in expired {
            self.remove_pinned_trace(&tid)?;
        }
        if count > 0 {
            self.gc_pinned_cas()?;
        }
        Ok(count)
    }

    fn handle_update_platform_retention(&mut self, retention_days: u32) -> io::Result<()> {
        self.retention_days = retention_days.max(1);
        let window_ms = i64::from(self.retention_days) * 24 * 60 * 60 * 1000;
        let to_update: Vec<PinnedManifest> = {
            let mut idx = self.index.write();
            let mut updated = Vec::new();
            for manifest in idx.pinned_manifests.values_mut() {
                if matches!(manifest.owner, TraceOwner::PlatformOp { .. }) {
                    manifest.expires_at = Some(manifest.pinned_at.saturating_add(window_ms));
                    updated.push(manifest.clone());
                }
            }
            updated
        };
        for manifest in to_update {
            let path = self
                .pinned_dir
                .join(PINNED_MANIFESTS_SUBDIR)
                .join(format!("{}.json", manifest.trace_id));
            let _ = write_pinned_manifest_atomic(&path, &manifest)?;
        }
        Ok(())
    }

    fn handle_delete_by_owners(
        &mut self,
        interaction_ids: &HashSet<String>,
        rejection_ids: &HashSet<String>,
    ) -> io::Result<u64> {
        let (targets, rolling_targets): (Vec<String>, Vec<String>) = {
            let idx = self.index.read();
            let pinned = idx
                .pinned_manifests
                .values()
                .filter(|m| match &m.owner {
                    TraceOwner::InferenceRun {
                        interaction_id: Some(iid),
                        ..
                    } => interaction_ids.contains(iid),
                    TraceOwner::RejectedRequest { rejection_id } => {
                        rejection_ids.contains(rejection_id)
                    }
                    _ => false,
                })
                .map(|m| m.trace_id.clone())
                .collect();
            let rolling = idx
                .rolling_traces
                .values()
                .filter(|m| match &m.owner {
                    TraceOwner::InferenceRun {
                        interaction_id: Some(iid),
                        ..
                    } => interaction_ids.contains(iid),
                    TraceOwner::RejectedRequest { rejection_id } => {
                        rejection_ids.contains(rejection_id)
                    }
                    _ => false,
                })
                .map(|m| m.trace_id.clone())
                .collect();
            (pinned, rolling)
        };
        let count = targets.len() as u64;
        for tid in targets {
            self.remove_pinned_trace(&tid)?;
        }
        if !rolling_targets.is_empty() {
            let mut idx = self.index.write();
            for tid in rolling_targets {
                idx.remove_rolling(&tid);
            }
        }
        if count > 0 {
            self.gc_pinned_cas()?;
        }
        Ok(count)
    }

    fn handle_sweep_orphans(
        &mut self,
        live_interaction_ids: &HashSet<String>,
        live_rejection_ids: &HashSet<String>,
    ) -> io::Result<u64> {
        let (orphans, rolling_orphans): (Vec<String>, Vec<String>) = {
            let idx = self.index.read();
            let pinned = idx
                .pinned_manifests
                .values()
                .filter(|m| match &m.owner {
                    TraceOwner::InferenceRun {
                        interaction_id: Some(iid),
                        ..
                    } => !live_interaction_ids.contains(iid),
                    TraceOwner::RejectedRequest { rejection_id } => {
                        !live_rejection_ids.contains(rejection_id)
                    }
                    _ => false,
                })
                .map(|m| m.trace_id.clone())
                .collect();
            let rolling = idx
                .rolling_traces
                .values()
                .filter(|m| match &m.owner {
                    TraceOwner::InferenceRun {
                        interaction_id: Some(iid),
                        ..
                    } => !live_interaction_ids.contains(iid),
                    TraceOwner::RejectedRequest { rejection_id } => {
                        !live_rejection_ids.contains(rejection_id)
                    }
                    _ => false,
                })
                .map(|m| m.trace_id.clone())
                .collect();
            (pinned, rolling)
        };
        let count = orphans.len() as u64;
        for tid in orphans {
            self.remove_pinned_trace(&tid)?;
        }
        if !rolling_orphans.is_empty() {
            let mut idx = self.index.write();
            for tid in rolling_orphans {
                idx.remove_rolling(&tid);
            }
        }
        if count > 0 {
            self.gc_pinned_cas()?;
        }
        Ok(count)
    }

    fn remove_pinned_trace(&mut self, trace_id: &str) -> io::Result<()> {
        let manifest_path = self
            .pinned_dir
            .join(PINNED_MANIFESTS_SUBDIR)
            .join(format!("{trace_id}.json"));
        let trace_path = self
            .pinned_dir
            .join(PINNED_TRACES_SUBDIR)
            .join(format!("{trace_id}.bin"));
        let freed = remove_file_if_exists(&manifest_path) + remove_file_if_exists(&trace_path);
        self.index.write().remove_pinned(trace_id);
        subtract_saturating(&self.pinned_bytes, freed);
        Ok(())
    }

    /// 对 `pinned/cas/` 执行 mark-and-sweep，删除所有不再被任何 Pinned 清单引用的 CAS 块。
    fn gc_pinned_cas(&mut self) -> io::Result<()> {
        let live_digests: HashSet<String> = {
            let idx = self.index.read();
            idx.pinned_manifests
                .values()
                .flat_map(|m| m.cas_digests.iter().cloned())
                .collect()
        };
        let cas_root = self.pinned_dir.join(PINNED_CAS_SUBDIR);
        let Ok(shards) = fs::read_dir(&cas_root) else {
            return Ok(());
        };
        let mut freed = 0u64;
        for shard in shards.flatten() {
            if !shard.file_type().is_ok_and(|ft| ft.is_dir()) {
                continue;
            }
            let Ok(files) = fs::read_dir(shard.path()) else {
                continue;
            };
            for file in files.flatten() {
                let name = file.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    continue;
                }
                if !live_digests.contains(&name) {
                    freed += remove_file_if_exists(&file.path());
                }
            }
        }
        subtract_saturating(&self.pinned_bytes, freed);
        Ok(())
    }

    fn handle_clear_all(&mut self) -> io::Result<()> {
        self.clear_generation.fetch_add(1, Ordering::AcqRel);
        self.coalescer.drain_all();
        if let Some(mut bucket) = self.active_bucket.take()
            && let Err(error) = bucket.flush()
        {
            tracing::warn!(%error, bucket_id = bucket.bucket_id, "failed to flush active rolling bucket during clear_all");
        }
        for state in self.active_states.values() {
            state.stopped.store(true, Ordering::Release);
            state.reasons.insert(REASON_DEBUG_DATA_CLEARED.to_owned());
        }
        self.active_states.clear();
        self.cas_index.clear();
        self.bucket_sizes.clear();
        {
            let mut idx = self.index.write();
            *idx = SharedIndex::default();
        }
        clear_directory_contents(&self.rolling_dir)?;
        clear_directory_contents(&self.pinned_dir.join(PINNED_CAS_SUBDIR))?;
        clear_directory_contents(&self.pinned_dir.join(PINNED_TRACES_SUBDIR))?;
        clear_directory_contents(&self.pinned_dir.join(PINNED_MANIFESTS_SUBDIR))?;
        self.rolling_bytes.store(0, Ordering::Release);
        self.pinned_bytes.store(0, Ordering::Release);
        Ok(())
    }
}

/// 将快照中的所有帧（含流式 `StreamBlock`、本地 CAS 块、以及 `$stravia_content_ref` 数据库正文回指）
/// 100% 无损还原为面向 `events.jsonl` 导出的 JSON 记录流。
pub fn materialize_snapshot_records<F, G>(
    snapshot: &FlightTraceSnapshot,
    mut content_resolver: F,
    mut emit: G,
) -> io::Result<()>
where
    F: FnMut(&str, ContentFormat) -> io::Result<Option<Vec<u8>>>,
    G: FnMut(Value) -> io::Result<()>,
{
    for frame in &snapshot.frames {
        match frame {
            StoredFrame::Wire {
                sequence,
                recorded_at,
                run_id,
                rejection_id,
                model_turn_id,
                attempt_id,
                direction,
                transport,
                protocol,
                message_type,
                status_code,
                url,
                headers,
                payload_encoding,
                payload,
                redactions,
            } => {
                let export_payload = decode_stored_payload_to_export(
                    payload,
                    &snapshot.cas_locations,
                    &mut content_resolver,
                )?;
                let record = serde_json::json!({
                    "schema_version": 4,
                    "sequence": sequence,
                    "recorded_at": recorded_at,
                    "run_id": run_id,
                    "rejection_id": rejection_id,
                    "model_turn_id": model_turn_id,
                    "attempt_id": attempt_id,
                    "layer": "wire",
                    "direction": direction,
                    "transport": transport,
                    "protocol": protocol,
                    "message_type": message_type,
                    "representation": "json",
                    "status_code": status_code,
                    "url": url,
                    "headers": headers.to_export_value(),
                    "payload_encoding": payload_encoding,
                    "payload": export_payload,
                    "redactions": redactions,
                });
                emit(record)?;
            }
            StoredFrame::StreamBlock {
                first_sequence,
                first_byte_at,
                run_id,
                rejection_id,
                model_turn_id,
                attempt_id,
                direction,
                transport,
                protocol,
                message_type,
                chunks,
                payload,
                redactions,
                ..
            } => {
                let raw_bytes =
                    decode_stored_payload_to_raw_bytes(payload, &snapshot.cas_locations)?;
                let mut offset = 0usize;
                let mut cur_seq = *first_sequence;
                let mut cur_at = *first_byte_at;
                for chunk in chunks {
                    cur_seq = cur_seq.saturating_add(chunk.seq_delta);
                    cur_at = cur_at.saturating_add(chunk.dt_ms);
                    let end = offset
                        .saturating_add(chunk.byte_len as usize)
                        .min(raw_bytes.len());
                    let slice = &raw_bytes[offset..end];
                    offset = end;
                    let (encoding, payload_val) = match std::str::from_utf8(slice) {
                        Ok(text) => ("json", Value::String(text.to_owned())),
                        Err(_) => {
                            use base64::Engine as _;
                            (
                                "base64",
                                Value::String(
                                    base64::engine::general_purpose::STANDARD.encode(slice),
                                ),
                            )
                        }
                    };
                    let record = serde_json::json!({
                        "schema_version": 4,
                        "sequence": cur_seq,
                        "recorded_at": cur_at,
                        "run_id": run_id,
                        "rejection_id": rejection_id,
                        "model_turn_id": model_turn_id,
                        "attempt_id": attempt_id,
                        "layer": "wire",
                        "direction": direction,
                        "transport": transport,
                        "protocol": protocol,
                        "message_type": message_type,
                        "representation": "json",
                        "status_code": Value::Null,
                        "url": Value::Null,
                        "headers": {},
                        "payload_encoding": encoding,
                        "payload": payload_val,
                        "redactions": redactions,
                    });
                    emit(record)?;
                }
            }
            StoredFrame::Checkpoint {
                sequence,
                recorded_at,
                run_id,
                model_turn_id,
                attempt_id,
                checkpoint,
            } => {
                let record = serde_json::json!({
                    "schema_version": 4,
                    "sequence": sequence,
                    "recorded_at": recorded_at,
                    "run_id": run_id,
                    "model_turn_id": model_turn_id,
                    "attempt_id": attempt_id,
                    "layer": "checkpoint",
                    "payload": checkpoint,
                });
                emit(record)?;
            }
            StoredFrame::ErrorChain {
                sequence,
                recorded_at,
                run_id,
                causes,
            } => {
                let record = serde_json::json!({
                    "schema_version": 4,
                    "sequence": sequence,
                    "recorded_at": recorded_at,
                    "run_id": run_id,
                    "layer": "error_chain",
                    "payload": causes,
                });
                emit(record)?;
            }
        }
    }
    Ok(())
}

fn decode_content_ref_body_bytes(
    body: &ContentRefBody,
    cas_locations: &HashMap<String, SnapshotCasSource>,
) -> io::Result<Vec<u8>> {
    match body {
        ContentRefBody::Inline {
            codec,
            raw_len,
            data,
        } => {
            let chunk_codec = ChunkCodec::from_byte(*codec)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid codec"))?;
            Ok(decompress_chunk(chunk_codec, data, *raw_len as usize)?.into_owned())
        }
        ContentRefBody::CasChunks { chunks, .. } => {
            let mut out = Vec::new();
            for chunk in chunks {
                let src = cas_locations.get(&chunk.digest_hex).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "cas chunk missing from snapshot")
                })?;
                let bytes = read_cas_source(src)?;
                out.extend_from_slice(&bytes);
            }
            Ok(out)
        }
    }
}

fn decode_stored_payload_to_raw_bytes(
    payload: &StoredPayload,
    cas_locations: &HashMap<String, SnapshotCasSource>,
) -> io::Result<Vec<u8>> {
    match payload {
        StoredPayload::InlineJson(val) => {
            serde_json::to_vec(val).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
        }
        StoredPayload::InlineBytes {
            codec,
            raw_len,
            data,
            ..
        } => {
            let chunk_codec = ChunkCodec::from_byte(*codec)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid codec"))?;
            Ok(decompress_chunk(chunk_codec, data, *raw_len as usize)?.into_owned())
        }
        StoredPayload::CasChunks { chunks, .. } => {
            let mut out = Vec::new();
            for chunk in chunks {
                let src = cas_locations.get(&chunk.digest_hex).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "cas chunk missing from snapshot")
                })?;
                let bytes = read_cas_source(src)?;
                out.extend_from_slice(&bytes);
            }
            Ok(out)
        }
        StoredPayload::ContentRefJson { body, .. } => {
            decode_content_ref_body_bytes(body, cas_locations)
        }
    }
}

fn decode_stored_payload_to_export<F>(
    payload: &StoredPayload,
    cas_locations: &HashMap<String, SnapshotCasSource>,
    content_resolver: &mut F,
) -> io::Result<Value>
where
    F: FnMut(&str, ContentFormat) -> io::Result<Option<Vec<u8>>>,
{
    match payload {
        StoredPayload::InlineJson(val) => Ok(val.clone()),
        StoredPayload::ContentRefJson { body, encoding, .. } => {
            let raw = decode_content_ref_body_bytes(body, cas_locations)?;
            let mut value: Value = serde_json::from_slice(&raw)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            restore_content_refs_and_cas(&mut value, content_resolver, &mut |digest_hex| {
                let Some(src) = cas_locations.get(digest_hex) else {
                    return Ok(None);
                };
                read_cas_source(src).map(Some)
            })?;
            if encoding == "utf8" {
                let text = serde_json::to_string(&value)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                Ok(Value::String(text))
            } else {
                Ok(value)
            }
        }
        StoredPayload::InlineBytes { encoding, .. } | StoredPayload::CasChunks { encoding, .. } => {
            let raw = decode_stored_payload_to_raw_bytes(payload, cas_locations)?;
            match encoding.as_str() {
                "json_bytes" => serde_json::from_slice(&raw)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
                "utf8" => {
                    let text = String::from_utf8(raw)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    Ok(Value::String(text))
                }
                _ => {
                    use base64::Engine as _;
                    Ok(Value::String(
                        base64::engine::general_purpose::STANDARD.encode(&raw),
                    ))
                }
            }
        }
    }
}

fn read_cas_source(src: &SnapshotCasSource) -> io::Result<Vec<u8>> {
    match src {
        SnapshotCasSource::RollingBucket {
            path,
            offset,
            stored_len,
            raw_len,
            codec,
        } => {
            let mut file = File::open(path)?;
            file.seek(SeekFrom::Start(*offset))?;
            let mut buf = vec![0u8; *stored_len as usize];
            file.read_exact(&mut buf)?;
            Ok(decompress_chunk(*codec, &buf, *raw_len as usize)?.into_owned())
        }
        SnapshotCasSource::PinnedFile {
            path,
            raw_len,
            codec,
        } => {
            let bytes = fs::read(path)?;
            if bytes.len() < 5 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated pinned cas blob",
                ));
            }
            Ok(decompress_chunk(*codec, &bytes[5..], *raw_len as usize)?.into_owned())
        }
    }
}

fn pinned_cas_path(pinned_dir: &Path, digest_hex: &str) -> PathBuf {
    let shard = digest_hex.get(0..2).unwrap_or("00");
    pinned_dir
        .join(PINNED_CAS_SUBDIR)
        .join(shard)
        .join(digest_hex)
}

fn write_pinned_cas_blob(
    dest: &Path,
    codec: ChunkCodec,
    raw_len: u32,
    stored: &[u8],
) -> io::Result<u64> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = dest.with_file_name(format!(
        ".cas-{}.tmp",
        stravia_runtime_contract::identifier::new_id()
    ));
    let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    file.write_all(&[codec as u8])?;
    file.write_all(&raw_len.to_le_bytes())?;
    file.write_all(stored)?;
    file.flush()?;
    if let Err(error) = file.sync_all() {
        tracing::warn!(%error, path = %tmp.display(), "failed to fsync pinned CAS blob");
    }
    drop(file);
    fs::rename(&tmp, dest)?;
    Ok((5 + stored.len()) as u64)
}

fn write_pinned_trace_file(dest: &Path, trace_id: &str, frames: &[StoredFrame]) -> io::Result<u64> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = dest.with_file_name(format!(
        ".trace-{}.tmp",
        stravia_runtime_contract::identifier::new_id()
    ));
    let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    let mut total = 0u64;
    for frame in frames {
        let encoded = encode_binary_frame(trace_id, frame)?;
        file.write_all(&encoded)?;
        total += encoded.len() as u64;
    }
    file.flush()?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, dest)?;
    Ok(total)
}

fn write_pinned_manifest_atomic(dest: &Path, manifest: &PinnedManifest) -> io::Result<u64> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes =
        serde_json::to_vec(manifest).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let tmp = dest.with_file_name(format!(
        ".manifest-{}.tmp",
        stravia_runtime_contract::identifier::new_id()
    ));
    let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    file.write_all(&bytes)?;
    file.flush()?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, dest)?;
    Ok(bytes.len() as u64)
}

fn scan_bucket_cas_chunks(dat_path: &Path) -> HashMap<String, SnapshotCasSource> {
    let mut out = HashMap::new();
    let Ok(file) = File::open(dat_path) else {
        return out;
    };
    let Ok(file_len) = file.metadata().map(|m| m.len()) else {
        return out;
    };
    let mut reader = BufReader::new(file);
    let mut offset = 0u64;
    while offset < file_len {
        let mut magic = [0u8; 2];
        if reader.read_exact(&mut magic).is_err() {
            break;
        }
        if magic == ROLLING_CAS_MAGIC {
            let mut rest = [0u8; 41];
            if reader.read_exact(&mut rest).is_err() {
                break;
            }
            let Some(codec) = ChunkCodec::from_byte(rest[0]) else {
                break;
            };
            let raw_len = u32::from_le_bytes(rest[1..5].try_into().unwrap());
            let stored_len = u32::from_le_bytes(rest[5..9].try_into().unwrap());
            let digest_hex = crate::interaction_observation::hex(&rest[9..41]);
            let payload_offset = offset + 43;
            out.insert(
                digest_hex,
                SnapshotCasSource::RollingBucket {
                    path: dat_path.to_path_buf(),
                    offset: payload_offset,
                    stored_len,
                    raw_len,
                    codec,
                },
            );
            offset = payload_offset + u64::from(stored_len);
            if reader.seek(SeekFrom::Start(offset)).is_err() {
                break;
            }
        } else if magic == super::frame::FRAME_MAGIC {
            let mut rest = [0u8; 12];
            if reader.read_exact(&mut rest).is_err() {
                break;
            }
            let stored_len = u32::from_le_bytes(rest[6..10].try_into().unwrap()) as u64;
            let trace_len = u16::from_le_bytes(rest[10..12].try_into().unwrap()) as u64;
            offset += 14 + trace_len + stored_len;
            if reader.seek(SeekFrom::Start(offset)).is_err() {
                break;
            }
        } else {
            break;
        }
    }
    out
}

fn remove_file_if_exists(path: &Path) -> u64 {
    let bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    match fs::remove_file(path) {
        Ok(()) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "failed to remove flight recorder file");
            0
        }
    }
}

fn infer_owner_from_rolling_frame(
    dat_file: &mut Option<File>,
    offset: u64,
    len: u64,
) -> Option<TraceOwner> {
    let file = dat_file.as_mut()?;
    let len_usize = usize::try_from(len).ok()?;
    if len_usize == 0 || len_usize > 4 * 1024 * 1024 {
        return None;
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = vec![0u8; len_usize];
    file.read_exact(&mut buf).ok()?;
    let mut cursor = io::Cursor::new(buf);
    let (_tid, frame) = decode_binary_frame(&mut cursor).ok()??;
    match frame {
        StoredFrame::Wire {
            run_id,
            rejection_id,
            ..
        }
        | StoredFrame::StreamBlock {
            run_id,
            rejection_id,
            ..
        } => {
            if let Some(run_id) = run_id {
                Some(TraceOwner::InferenceRun {
                    interaction_id: None,
                    run_id,
                })
            } else {
                rejection_id.map(|rejection_id| TraceOwner::RejectedRequest { rejection_id })
            }
        }
        StoredFrame::Checkpoint { run_id, .. } | StoredFrame::ErrorChain { run_id, .. } => run_id
            .map(|run_id| TraceOwner::InferenceRun {
                interaction_id: None,
                run_id,
            }),
    }
}

fn scan_rolling_directory(rolling_dir: &Path, index: &mut SharedIndex) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = fs::read_dir(rolling_dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            total += meta.len();
        }
        if name.ends_with(".idx")
            && let Some(bucket_id) = parse_bucket_id(&name)
            && let Ok(content) = fs::read_to_string(entry.path())
        {
            let dat_path = rolling_dir.join(format!("bucket-{bucket_id}.dat"));
            let mut dat_file = File::open(&dat_path).ok();
            for line in content.lines() {
                let mut parts = line.split_whitespace();
                let Some(tid) = parts.next() else { continue };
                let Some(offset) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
                    continue;
                };
                let len = parts
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                let is_new = !index.rolling_traces.contains_key(tid);
                let needs_owner = is_new
                    || matches!(
                        index.rolling_traces.get(tid).map(|m| &m.owner),
                        Some(TraceOwner::PlatformOp { domain, .. }) if domain == "recovered_rolling"
                    );
                let inferred_owner = if needs_owner {
                    infer_owner_from_rolling_frame(&mut dat_file, offset, len)
                } else {
                    None
                };
                if is_new {
                    let owner = inferred_owner.unwrap_or_else(|| TraceOwner::PlatformOp {
                        domain: "recovered_rolling".into(),
                        subject_id: None,
                        op_id: tid.to_owned(),
                    });
                    let mut buckets = BTreeSet::new();
                    buckets.insert(bucket_id);
                    index.insert_rolling(RollingTraceMeta {
                        trace_id: tid.to_owned(),
                        owner,
                        principal: String::new(),
                        created_at: bucket_id.saturating_mul(ROLLING_BUCKET_MS),
                        completed_at: None,
                        buckets,
                        bytes_written: len,
                        event_count: 1,
                        status: "complete".into(),
                        reasons: Vec::new(),
                        content_refs: Vec::new(),
                    });
                } else {
                    if let Some(owner) = inferred_owner {
                        index.update_rolling_owner(tid, owner);
                    }
                    if let Some(meta) = index.rolling_traces.get_mut(tid) {
                        meta.buckets.insert(bucket_id);
                        meta.bytes_written = meta.bytes_written.saturating_add(len);
                        meta.event_count = meta.event_count.saturating_add(1);
                    }
                }
            }
        }
    }
    total
}

fn scan_pinned_directory(pinned_dir: &Path, index: &mut SharedIndex) -> u64 {
    let manifests_dir = pinned_dir.join(PINNED_MANIFESTS_SUBDIR);
    if let Ok(entries) = fs::read_dir(&manifests_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                let _ = remove_file_if_exists(&entry.path());
                continue;
            }
            if name.ends_with(".json")
                && let Ok(bytes) = fs::read(entry.path())
            {
                match serde_json::from_slice::<PinnedManifest>(&bytes) {
                    Ok(manifest) => index.insert_pinned(manifest),
                    Err(_) => {
                        tracing::warn!("Skipping corrupted pinned flight recorder manifest");
                    }
                }
            }
        }
    }
    recursive_dir_size(pinned_dir)
}

fn compute_bucket_sizes(rolling_dir: &Path) -> HashMap<i64, u64> {
    let mut map = HashMap::new();
    let Ok(entries) = fs::read_dir(rolling_dir) else {
        return map;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(bucket_id) = parse_bucket_id(&name)
            && let Ok(meta) = entry.metadata()
        {
            *map.entry(bucket_id).or_insert(0) += meta.len();
        }
    }
    map
}

fn parse_bucket_id(filename: &str) -> Option<i64> {
    let stem = filename
        .strip_prefix("bucket-")?
        .strip_suffix(".dat")
        .or_else(|| filename.strip_prefix("bucket-")?.strip_suffix(".idx"))?;
    stem.parse::<i64>().ok()
}

/// 升级过渡：异步退休旧版单目录 `<trace_id>/` Debug 格式，绝不阻塞启动就绪。
fn retire_legacy_trace_directories_async(root: PathBuf) {
    let Ok(entries) = fs::read_dir(&root) else {
        return;
    };
    let mut legacy_paths = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if matches!(
            name.as_str(),
            ROLLING_SUBDIR | PINNED_SUBDIR | CRASHES_SUBDIR
        ) {
            continue;
        }
        if name.starts_with(".deleting-")
            || stravia_runtime_contract::identifier::is_accepted_internal_id(&name)
        {
            let target = if name.starts_with(".deleting-") {
                entry.path()
            } else {
                let deleting = root.join(format!(
                    ".deleting-legacy-{}",
                    stravia_runtime_contract::identifier::new_type_id(
                        stravia_runtime_contract::identifier::prefix::TRC,
                    )
                ));
                if fs::rename(entry.path(), &deleting).is_ok() {
                    deleting
                } else {
                    entry.path()
                }
            };
            legacy_paths.push(target);
        }
    }
    if legacy_paths.is_empty() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("stravia-legacy-debug-retire".into())
        .spawn(move || {
            for path in legacy_paths {
                let res = if path.is_dir() {
                    fs::remove_dir_all(&path)
                } else {
                    fs::remove_file(&path)
                };
                if let Err(error) = res {
                    tracing::debug!(%error, "legacy debug directory retirement failed");
                }
            }
        });
}

fn clear_directory_contents(dir: &Path) -> io::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            fs::remove_dir_all(path)?;
        } else {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

fn recursive_dir_size(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            total = total.saturating_add(recursive_dir_size(&path));
        } else if let Ok(meta) = entry.metadata() {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

fn subtract_saturating(counter: &AtomicU64, amount: u64) {
    let _ = counter.try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
        Some(current.saturating_sub(amount))
    });
}

#[cfg(test)]
#[tokio::test]
async fn platform_error_ids_snapshot_is_unique_and_stable_across_removal() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let engine = FlightRecorderEngine::new(dir.path().to_owned(), 7)?;
    let op = super::PlatformOpHandle::start(engine.clone(), "mcp", None, None, 7);
    op.finish_error("failed", "failed", Some(500), false).await;
    let template = engine.for_platform_op(op.op_id()).expect("pinned failure");
    let mut expected = HashSet::from([op.op_id().to_owned()]);
    {
        let mut index = engine.inner.index.write();
        // 两条固化清单对应同一操作，重复项不能挤掉旧分页边界之后的合法候选。
        for i in 0..=201 {
            let mut manifest = template.clone();
            manifest.trace_id = format!("trace-{i}");
            let id = format!("op-{}", i % 201);
            expected.insert(id.clone());
            manifest.owner = TraceOwner::PlatformOp {
                domain: "mcp".into(),
                subject_id: None,
                op_id: id,
            };
            index.insert_pinned(manifest);
        }
    }
    let snapshot = engine.platform_error_ids();
    engine.inner.index.write().remove_pinned("trace-200");
    assert_eq!(snapshot.len(), expected.len());
    assert_eq!(snapshot.into_iter().collect::<HashSet<_>>(), expected);
    assert!(!engine.platform_error_ids().iter().any(|id| id == "op-200"));
    engine.shutdown().await;
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn concurrent_runtime_snapshots_follow_queue_order_and_ignore_overflow() -> anyhow::Result<()>
{
    use super::{OperationSink, PlatformOpHandle};
    let dir = tempfile::tempdir()?;
    let engine = FlightRecorderEngine::new(dir.path().to_owned(), 7)?;
    let op = PlatformOpHandle::start(
        engine.clone(),
        "oauth_session",
        Some("unsaved-session".into()),
        None,
        7,
    );
    let record = |id: &str| {
        op.record_checkpoint(
            None,
            None,
            DecisionCheckpoint::RuntimeSnapshot {
                runtime_snapshot: Box::new(RuntimeSnapshot {
                    plugin_id: Some(id.to_owned()),
                    plugin_version: Some("1.0.0".into()),
                    ..RuntimeSnapshot::current()
                }),
            },
        );
    };
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for id in ["primary", "fallback"] {
            let barrier = &barrier;
            let record = &record;
            scope.spawn(move || {
                barrier.wait();
                record(id);
            });
        }
    });
    op.trace.flush().await?;
    let frames = op.trace.snapshot(i64::MAX).await?;
    let last = frames.runtime_snapshot().expect("queued plugin checkpoint");
    assert_eq!(&op.trace.runtime_snapshot(), last);
    assert!(last.provider_id.is_none());
    let tx = &engine.inner.tx;
    let capacity = tx.reserve_many(tx.max_capacity()).await?;
    record("discarded");
    drop(capacity);
    assert_eq!(&op.trace.runtime_snapshot(), last);
    op.finish_error("failed", "operation failed", None, false)
        .await;
    let detail = engine.get_platform_error(op.op_id()).unwrap();
    assert!(
        detail
            .trace
            .reasons
            .iter()
            .any(|reason| reason == REASON_WRITER_OVERFLOW)
    );
    assert_eq!(&detail.runtime_snapshot, last);
    assert_eq!(detail.error_chain.last().unwrap().plugin_id, last.plugin_id);
    assert_eq!(
        detail.summary.subject_id.as_deref(),
        Some("unsaved-session")
    );
    assert!(detail.checkpoints.iter().all(|checkpoint| !matches!(checkpoint,
        DecisionCheckpoint::RuntimeSnapshot { runtime_snapshot } if runtime_snapshot.provider_id.is_some())));
    engine.shutdown().await;
    Ok(())
}

fn writer_unavailable() -> io::Error {
    io::Error::new(
        io::ErrorKind::BrokenPipe,
        "flight recorder writer unavailable",
    )
}

/// 离线优化 `observation-debug` 目录：清理孤立固化 CAS 块，返回当前固化 trace 统计。
pub fn optimize_trace_directory(root: &Path) -> io::Result<Vec<(String, u64)>> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let pinned_manifests_dir = root.join(PINNED_SUBDIR).join(PINNED_MANIFESTS_SUBDIR);
    let pinned_traces_dir = root.join(PINNED_SUBDIR).join(PINNED_TRACES_SUBDIR);
    let pinned_cas_dir = root.join(PINNED_SUBDIR).join(PINNED_CAS_SUBDIR);
    let mut reports = Vec::new();
    let mut live_digests: HashSet<String> = HashSet::new();
    if pinned_manifests_dir.is_dir() {
        for entry in fs::read_dir(&pinned_manifests_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(manifest) = serde_json::from_slice::<PinnedManifest>(&bytes) else {
                continue;
            };
            let trace_path = pinned_traces_dir.join(format!("{}.bin", manifest.trace_id));
            let file_bytes = fs::metadata(&trace_path).map(|m| m.len()).unwrap_or(0);
            for digest in &manifest.cas_digests {
                live_digests.insert(digest.clone());
            }
            reports.push((manifest.trace_id, file_bytes));
        }
    }
    if pinned_cas_dir.is_dir() {
        for shard in fs::read_dir(&pinned_cas_dir)?.flatten() {
            let shard_path = shard.path();
            if !shard_path.is_dir() {
                continue;
            }
            for item in fs::read_dir(&shard_path)?.flatten() {
                let path = item.path();
                let keep = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|stem| live_digests.contains(stem));
                if !keep {
                    let _ = remove_file_if_exists(&path);
                }
            }
        }
    }
    Ok(reports)
}
