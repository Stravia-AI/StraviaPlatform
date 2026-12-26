use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{self, Write};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_stream::wrappers::ReceiverStream;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use super::store::ObservationStore;
use super::types::{
    BundleRequest, BundleResourceKind, BundleStream, ConfirmedUsage, DownloadTicket,
    ObservationEvent, TraceManifest,
};
use super::writer::{WriterCommand, WriterSender};
use crate::flight_recorder::{
    FlightRecorderEngine, FlightTraceHandle, FlightTraceSnapshot, RuntimeSnapshot,
    materialize_snapshot_records,
};

const BUNDLE_SCHEMA_VERSION: u32 = 1;
const TICKET_TTL: Duration = Duration::from_secs(60);
const STREAM_CHANNEL_CAPACITY: usize = 8;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const TICKET_UNAVAILABLE: &str = "download ticket unavailable";

struct BundleSnapshot {
    kind: BundleResourceKind,
    resource_id: String,
    exported_at: i64,
    through_sequence: i64,
    resource_status: String,
    summary: Value,
    runs: Vec<BundleRunSnapshot>,
    resolved_contents: HashMap<String, Vec<u8>>,
}

impl BundleSnapshot {
    fn runtime_snapshot(&self) -> Option<&RuntimeSnapshot> {
        self.runs.last()?.runtime_snapshot.as_ref()
    }
}

struct BundleRunSnapshot {
    run_id: String,
    runtime_snapshot: Option<RuntimeSnapshot>,
    debug_enabled: bool,
    trace_status: String,
    bytes_written: u64,
    reasons: Vec<String>,
    trace: Option<FlightTraceSnapshot>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TicketUnavailable;

impl std::fmt::Display for TicketUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(TICKET_UNAVAILABLE)
    }
}

impl std::error::Error for TicketUnavailable {}

#[derive(Clone)]
pub(super) struct BundleExport {
    store: ObservationStore,
    writer: WriterSender,
    flight_recorder: FlightRecorderEngine,
    active_traces: Arc<Mutex<HashMap<String, FlightTraceHandle>>>,
    tickets: Arc<Mutex<HashMap<String, TicketEntry>>>,
}

struct TicketEntry {
    expires: Instant,
    snapshot: BundleSnapshot,
}

impl BundleExport {
    pub(super) fn new(
        store: ObservationStore,
        writer: WriterSender,
        flight_recorder: FlightRecorderEngine,
        active_traces: Arc<Mutex<HashMap<String, FlightTraceHandle>>>,
    ) -> Self {
        Self {
            store,
            writer,
            flight_recorder,
            active_traces,
            tickets: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub(super) async fn issue(&self, request: BundleRequest) -> anyhow::Result<DownloadTicket> {
        if matches!(request.kind, BundleResourceKind::Interaction) {
            let (done, receive) = oneshot::channel();
            self.writer
                .send(WriterCommand::FlushInteraction {
                    interaction_id: request.resource_id.clone(),
                    done,
                })
                .await
                .map_err(|_| anyhow::anyhow!("observation writer unavailable"))?;
            receive
                .await
                .map_err(|_| anyhow::anyhow!("observation writer unavailable"))?;
        }
        // 固定水位在 writer 屏障之后；票据保存物理前缀，下载不再读取当前状态。
        let max = self.store.max_sequence().await?;
        let through = request.through_sequence.unwrap_or(max).min(max);
        let exported_at = chrono::Utc::now().timestamp_millis();
        let mut snapshot = match request.kind {
            BundleResourceKind::Interaction => {
                let records = self
                    .store
                    .bundle_interaction_records(&request.resource_id, through)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("interaction not found"))?;
                if !records
                    .events
                    .iter()
                    .any(|event| event.kind == "run_admitted")
                {
                    anyhow::bail!("bundle snapshot unavailable");
                }
                let mut projection = BundleProjection::replay(&records.events);
                projection.latest_output_text = self
                    .store
                    .latest_visible_block_text(&request.resource_id, through)
                    .await?;
                let mut runs = Vec::with_capacity(records.runs.len());
                for run in records.runs {
                    runs.push(
                        self.capture(run.id, run.debug_enabled, run.trace, through, true)
                            .await,
                    );
                }
                let summary = projection.summary(
                    &request.resource_id,
                    &records.header,
                    through,
                    records.events,
                );
                BundleSnapshot {
                    kind: BundleResourceKind::Interaction,
                    resource_id: request.resource_id,
                    exported_at,
                    through_sequence: through,
                    resource_status: projection.status,
                    summary,
                    runs,
                    resolved_contents: HashMap::new(),
                }
            }
            BundleResourceKind::RejectedRequest => {
                let records = self
                    .store
                    .bundle_rejection_records(&request.resource_id, through)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("rejected request not found"))?;
                if records.events.is_empty() {
                    anyhow::bail!("bundle snapshot unavailable");
                }
                let capture = self
                    .capture(
                        records.id,
                        records.debug_enabled,
                        records.trace,
                        through,
                        false,
                    )
                    .await;
                let summary = serde_json::json!({
                    "schema_version": 1,
                    "rejection_id": request.resource_id,
                    "through_event_sequence": through,
                    "events": records.events,
                });
                BundleSnapshot {
                    kind: BundleResourceKind::RejectedRequest,
                    resource_id: request.resource_id,
                    exported_at,
                    through_sequence: through,
                    resource_status: "rejected".into(),
                    summary,
                    runs: vec![capture],
                    resolved_contents: HashMap::new(),
                }
            }
            BundleResourceKind::PlatformOp => {
                let manifest = self
                    .flight_recorder
                    .for_platform_op(&request.resource_id)
                    .ok_or_else(|| anyhow::anyhow!("platform error not found"))?;
                let trace = match self
                    .flight_recorder
                    .snapshot(&manifest.trace_id, i64::MAX)
                    .await
                {
                    Ok(snapshot) => Some(snapshot),
                    Err(error) => {
                        tracing::warn!(%error, op_id = %request.resource_id, trace_id = %manifest.trace_id, "failed to load platform op trace snapshot for bundle export");
                        None
                    }
                };
                let detail = manifest
                    .to_platform_error_detail()
                    .ok_or_else(|| anyhow::anyhow!("platform error detail unavailable"))?;
                let summary = serde_json::to_value(&detail)?;
                let capture = BundleRunSnapshot {
                    run_id: request.resource_id.clone(),
                    runtime_snapshot: Some(manifest.runtime_snapshot),
                    debug_enabled: true,
                    trace_status: manifest.status.clone(),
                    bytes_written: trace.as_ref().map_or(manifest.bytes_written, |t| t.bytes),
                    reasons: manifest.reasons.clone(),
                    trace,
                };
                BundleSnapshot {
                    kind: BundleResourceKind::PlatformOp,
                    resource_id: request.resource_id,
                    exported_at,
                    through_sequence: through,
                    resource_status: "failed".into(),
                    summary,
                    runs: vec![capture],
                    resolved_contents: HashMap::new(),
                }
            }
        };
        // 顶层表示最后一个 Run，完整的逐次执行版本保留在各 Run 的检查点中。
        if !matches!(snapshot.kind, BundleResourceKind::PlatformOp) {
            snapshot.summary["runtime_snapshot"] =
                serde_json::to_value(snapshot.runtime_snapshot())?;
        }
        // 批量无损回填所有 `$stravia_content_ref` 对应的数据库正文内容。
        snapshot.resolved_contents = self.resolve_snapshot_content_refs(&snapshot).await?;
        self.describe_legacy_media(&mut snapshot).await?;
        self.remove_expired();
        let expires_at = snapshot
            .exported_at
            .saturating_add(TICKET_TTL.as_millis() as i64);
        let through_sequence = snapshot.through_sequence;
        let mut tickets = self.tickets.lock();
        let ticket = loop {
            let mut token_bytes = [0u8; 32];
            rand::fill(&mut token_bytes);
            let candidate = hex(&token_bytes);
            if !tickets.contains_key(&candidate) {
                break candidate;
            }
        };
        tickets.insert(
            ticket.clone(),
            TicketEntry {
                expires: Instant::now() + TICKET_TTL,
                snapshot,
            },
        );
        drop(tickets);
        Ok(DownloadTicket {
            download_url: format!("/api/v1/observations/debug-bundles/{ticket}"),
            expires_at,
            through_sequence,
        })
    }

    async fn resolve_snapshot_content_refs(
        &self,
        snapshot: &BundleSnapshot,
    ) -> anyhow::Result<HashMap<String, Vec<u8>>> {
        let mut raw_digests = Vec::new();
        let mut seen = HashSet::new();
        for run in &snapshot.runs {
            let Some(trace) = &run.trace else { continue };
            for frame in &trace.frames {
                for content_ref in frame.content_refs() {
                    if seen.insert(content_ref.digest_hex.clone())
                        && let Some(bytes) = decode_hex_32(&content_ref.digest_hex)
                    {
                        raw_digests.push(bytes);
                    }
                }
            }
        }
        if raw_digests.is_empty() {
            return Ok(HashMap::new());
        }
        self.store.resolve_contents_by_digests(&raw_digests).await
    }

    pub(super) fn consume(&self, ticket: &str) -> Result<BundleStream, TicketUnavailable> {
        if ticket.len() != 64 || !ticket.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(TicketUnavailable);
        }
        let entry = self
            .tickets
            .lock()
            .remove(ticket)
            .filter(|entry| Instant::now() < entry.expires)
            .ok_or(TicketUnavailable)?;
        Ok(stream_bundle(entry.snapshot))
    }

    async fn capture(
        &self,
        run_id: String,
        debug_enabled: bool,
        manifest: Option<TraceManifest>,
        through: i64,
        active_run: bool,
    ) -> BundleRunSnapshot {
        let active = if active_run {
            self.active_traces.lock().get(&run_id).cloned()
        } else {
            None
        };
        let (manifest, trace) = if let Some(handle) = active {
            let manifest = handle.manifest();
            let trace = handle.snapshot(through).await;
            (Some(manifest), Some(trace))
        } else if let Some(manifest) = manifest {
            let trace = self
                .flight_recorder
                .snapshot(&manifest.trace_id, through)
                .await;
            (Some(manifest), Some(trace))
        } else {
            (None, None)
        };
        let trace = trace.and_then(|result| match result {
            Ok(snapshot) => Some(snapshot),
            Err(_) => {
                tracing::debug!("bundle trace snapshot unavailable");
                None
            }
        });
        let (trace_status, reasons) = manifest.map_or_else(
            || ("none".into(), Vec::new()),
            |manifest| (manifest.status, manifest.reasons),
        );
        BundleRunSnapshot {
            run_id,
            runtime_snapshot: trace
                .as_ref()
                .and_then(FlightTraceSnapshot::runtime_snapshot)
                .cloned(),
            debug_enabled,
            trace_status,
            bytes_written: trace.as_ref().map_or(0, |snapshot| snapshot.bytes),
            reasons,
            trace,
        }
    }

    async fn describe_legacy_media(&self, snapshot: &mut BundleSnapshot) -> anyhow::Result<()> {
        let traces: Vec<_> = snapshot
            .runs
            .iter()
            .filter_map(|run| run.trace.clone())
            .collect();
        if traces.is_empty() {
            return Ok(());
        }
        let resolved_contents = snapshot.resolved_contents.clone();
        let references = tokio::task::spawn_blocking(move || {
            let mut references = BTreeSet::new();
            for trace in traces {
                materialize_snapshot_records(
                    &trace,
                    |digest, _| Ok(resolved_contents.get(digest).cloned()),
                    |record| {
                        collect_captured_artifacts(&record, &mut references);
                        Ok(())
                    },
                )?;
            }
            Ok::<_, io::Error>(references)
        })
        .await??;
        if !references.is_empty() {
            let mut media = Vec::with_capacity(references.len());
            for reference in references {
                let id = stravia_runtime_contract::artifact::ArtifactId::from_reference(&reference)
                    .map_err(anyhow::Error::new)?;
                let available = self
                    .store
                    .artifact_available(id.as_str(), snapshot.exported_at)
                    .await?;
                media.push(serde_json::json!({
                    "artifact_reference": reference,
                    "media_externalized": true,
                    "content_capture": if available { "reference_only" } else { "unrecoverable" },
                    "reason": if available { "media_not_embedded_in_bundle" } else { "artifact_expired_or_unavailable" },
                    "checked_at": snapshot.exported_at,
                }));
            }
            snapshot.summary["externalized_media"] = Value::Array(media);
        }
        Ok(())
    }

    fn remove_expired(&self) {
        let now = Instant::now();
        self.tickets.lock().retain(|_, entry| entry.expires > now);
    }
}

struct BundleProjection {
    status: String,
    usage: ConfirmedUsage,
    latest_output_text: String,
    observation_gap: bool,
}

/// 用量修订只覆盖新报告的字段；未知负载记为观察缺口，不撤销已确认值。
fn record_usage<'a>(
    attempts: &mut HashMap<&'a str, Option<ConfirmedUsage>>,
    attempt_id: &'a str,
    usage: Option<&Value>,
    observation_gap: &mut bool,
) {
    let Some(usage) = usage.filter(|value| !value.is_null()) else {
        return;
    };
    let recorded = attempts.entry(attempt_id).or_default();
    match ConfirmedUsage::deserialize(usage) {
        Ok(usage) => super::store::coalesce_usage(recorded, &usage),
        Err(_) => {
            *observation_gap = true;
        }
    }
}

impl BundleProjection {
    fn replay(events: &[ObservationEvent]) -> Self {
        let mut runs = HashMap::new();
        let mut parents = HashSet::new();
        let mut active = HashSet::new();
        let mut attempts = HashMap::<&str, Option<ConfirmedUsage>>::new();
        let mut observation_gap = false;
        let mut evidence = Vec::new();
        for event in events {
            match event.kind.as_str() {
                "target_attempt_started" => {
                    if let Some(id) = event.payload["attempt_id"].as_str() {
                        attempts.entry(id).or_default();
                    }
                }
                "target_attempt_finished" => {
                    if let Some(id) = event.payload["attempt_id"].as_str() {
                        record_usage(
                            &mut attempts,
                            id,
                            event.payload.get("usage"),
                            &mut observation_gap,
                        );
                    }
                }
                "model_turn_finished" => {
                    if let Some(attempt) = event.payload.get("attempt")
                        && let Some(id) = attempt["attempt_id"].as_str()
                    {
                        record_usage(
                            &mut attempts,
                            id,
                            attempt.get("usage"),
                            &mut observation_gap,
                        );
                    }
                }
                "observation_gap" => observation_gap = true,
                _ => {}
            }
            let Some(run) = event.run_id.as_deref() else {
                continue;
            };
            match event.kind.as_str() {
                "run_admitted" => {
                    runs.insert(run, "running");
                    if let Some(parent) = event.payload["parent_run_id"].as_str() {
                        parents.insert(parent);
                    }
                }
                "client_tool_handoff" => {
                    runs.insert(run, "waiting_client");
                }
                "run_finished" | "run_state_changed" => {
                    runs.insert(
                        run,
                        event.payload["status"].as_str().unwrap_or("interrupted"),
                    );
                    if event.kind == "run_state_changed"
                        && event.payload["status"].as_str() == Some("interrupted")
                    {
                        active.retain(|(owner, _, _)| *owner != run);
                    }
                }
                "model_turn_started" | "target_attempt_started" | "platform_tool_started" => {
                    let (kind, field) = match event.kind.as_str() {
                        "model_turn_started" => ("turn", "model_turn_id"),
                        "target_attempt_started" => ("attempt", "attempt_id"),
                        _ => ("tool", "tool_id"),
                    };
                    if let Some(id) = event.payload[field].as_str() {
                        active.insert((run, kind, id));
                    }
                }
                "model_turn_finished" | "target_attempt_finished" | "platform_tool_finished" => {
                    let (kind, field) = match event.kind.as_str() {
                        "model_turn_finished" => ("turn", "model_turn_id"),
                        "target_attempt_finished" => ("attempt", "attempt_id"),
                        _ => ("tool", "tool_id"),
                    };
                    if let Some(id) = event.payload[field].as_str() {
                        active.remove(&(run, kind, id));
                    }
                    // ADR-0077 将重试后的最终尝试折叠在 model_turn_finished 内，不再发独立
                    // target_attempt_finished；必须一并清除对应的活动 attempt。
                    if event.kind == "model_turn_finished"
                        && let Some(id) = event
                            .payload
                            .get("attempt")
                            .and_then(|attempt| attempt["attempt_id"].as_str())
                    {
                        active.remove(&(run, "attempt", id));
                    }
                }
                _ => {}
            }
            match event.kind.as_str() {
                "client_tool_handoff" => evidence.push(super::grouping::ClientToolEvidence {
                    sequence: event.sequence,
                    run_id: run,
                    tool_id: event.payload["tool_id"].as_str(),
                    is_handoff: true,
                }),
                "client_tool_result" => {
                    for result in event.payload["results"].as_array().into_iter().flatten() {
                        evidence.push(super::grouping::ClientToolEvidence {
                            sequence: event.sequence,
                            run_id: run,
                            tool_id: result["tool_id"].as_str(),
                            is_handoff: false,
                        });
                    }
                }
                _ => {}
            }
        }
        let resolved = super::grouping::resolved_client_tool_runs(evidence);
        let status = if active.is_empty() {
            super::grouping::rollup_status(runs.into_iter().map(|(run, status)| {
                (
                    status,
                    !parents.contains(run)
                        && !(status == "waiting_client" && resolved.contains(run)),
                )
            }))
        } else {
            "running"
        };
        let unknown = ConfirmedUsage::default();
        Self {
            status: status.into(),
            usage: ConfirmedUsage::aggregate_management(
                attempts
                    .values()
                    .map(|usage| usage.as_ref().unwrap_or(&unknown)),
            ),
            latest_output_text: String::new(),
            observation_gap,
        }
    }

    fn summary(
        &self,
        interaction_id: &str,
        header: &super::query::BundleInteractionHeader,
        through: i64,
        events: Vec<ObservationEvent>,
    ) -> Value {
        let admission = events.iter().find(|event| event.kind == "run_admitted");
        let run_ids: Vec<_> = events
            .iter()
            .filter(|event| event.kind == "run_admitted")
            .filter_map(|event| event.run_id.as_deref())
            .collect();
        serde_json::json!({
            "schema_version": 1,
            "interaction_id": interaction_id,
            "root_id": header.root_id,
            "parent_interaction_id": header.parent_interaction_id,
            "first_route_id": header.first_route_id,
            "first_model_display_name": header.first_model_display_name,
            "started_at": admission.map(|event| event.occurred_at),
            "last_active_at": events.last().map(|event| event.occurred_at),
            "through_event_sequence": through,
            "status": self.status,
            "usage": self.usage,
            "latest_output_text": self.latest_output_text,
            "observation_gap": self.observation_gap,
            "run_ids": run_ids,
            "events": events,
        })
    }
}

fn collect_captured_artifacts(value: &Value, references: &mut BTreeSet<String>) {
    match value {
        Value::Object(object) => {
            if object.get("media_externalized").and_then(Value::as_bool) == Some(true)
                && let Some(reference) = object.get("artifact_reference").and_then(Value::as_str)
            {
                references.insert(reference.to_owned());
            }
            for value in object.values() {
                collect_captured_artifacts(value, references);
            }
        }
        Value::Array(values) => {
            for value in values {
                collect_captured_artifacts(value, references);
            }
        }
        Value::String(text) => {
            if let Ok(value) = serde_json::from_str::<Value>(text)
                && !value.is_string()
            {
                collect_captured_artifacts(&value, references);
            }
        }
        _ => {}
    }
}

fn stream_bundle(snapshot: BundleSnapshot) -> BundleStream {
    let (sender, receiver) = mpsc::channel(STREAM_CHANNEL_CAPACITY);
    tokio::task::spawn_blocking(move || {
        let error_sender = sender.clone();
        let writer = ChunkWriter::new(sender);
        if write_bundle(writer, snapshot).is_err() {
            // The error is deliberately generic: paths, ticket values, and payloads never enter it.
            let _ = error_sender.blocking_send(Err(io::Error::other("bundle stream failed")));
        }
    });
    Box::pin(ReceiverStream::new(receiver))
}

fn write_bundle(writer: ChunkWriter, snapshot: BundleSnapshot) -> io::Result<()> {
    let completeness = bundle_completeness(&snapshot);
    let manifest = BundleManifest::from_snapshot(&snapshot, completeness);
    let mut zip = ZipWriter::new_stream(writer);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    write_json_entry(&mut zip, "manifest.json", &manifest, options)?;
    let summary_name = match &snapshot.kind {
        BundleResourceKind::Interaction => "interaction.json",
        BundleResourceKind::RejectedRequest => "rejected-request.json",
        BundleResourceKind::PlatformOp => "platform-error.json",
    };
    write_json_entry(&mut zip, summary_name, &snapshot.summary, options)?;
    write_bytes_entry(&mut zip, "README.txt", README.as_bytes(), options)?;

    for (index, run) in snapshot.runs.iter().enumerate() {
        let Some(trace) = &run.trace else {
            continue;
        };
        let path = match &snapshot.kind {
            BundleResourceKind::Interaction => format!(
                "runs/{:03}-{}/events.jsonl",
                index + 1,
                safe_archive_component(&run.run_id)
            ),
            BundleResourceKind::RejectedRequest | BundleResourceKind::PlatformOp => {
                "trace/events.jsonl".to_owned()
            }
        };
        zip.start_file(path, options).map_err(zip_error)?;
        write_trace(&mut zip, trace, &snapshot.resolved_contents)?;
    }

    let mut writer = zip.finish().map_err(zip_error)?.into_inner();
    writer.finish()
}

fn write_json_entry<W: Write>(
    zip: &mut ZipWriter<zip::write::StreamWriter<W>>,
    name: &str,
    value: &impl Serialize,
    options: SimpleFileOptions,
) -> io::Result<()> {
    zip.start_file(name, options).map_err(zip_error)?;
    serde_json::to_writer_pretty(&mut *zip, value).map_err(io::Error::other)?;
    zip.write_all(b"\n")
}

fn write_bytes_entry<W: Write>(
    zip: &mut ZipWriter<zip::write::StreamWriter<W>>,
    name: &str,
    bytes: &[u8],
    options: SimpleFileOptions,
) -> io::Result<()> {
    zip.start_file(name, options).map_err(zip_error)?;
    zip.write_all(bytes)
}

fn write_trace<W: Write>(
    zip: &mut ZipWriter<zip::write::StreamWriter<W>>,
    snapshot: &FlightTraceSnapshot,
    resolved_contents: &HashMap<String, Vec<u8>>,
) -> io::Result<()> {
    // 存储引用与流式归并块只属于磁盘表示；导出时 100% 无损还原为完整记录流。
    materialize_snapshot_records(
        snapshot,
        |digest, _| Ok(resolved_contents.get(digest).cloned()),
        |record| {
            serde_json::to_writer(&mut *zip, &record).map_err(io::Error::other)?;
            zip.write_all(b"\n")
        },
    )
}

pub fn decode_hex_32(hex_str: &str) -> Option<[u8; 32]> {
    if hex_str.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, chunk) in hex_str.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let hi = hex_nibble(chunk[0])?;
        let lo = hex_nibble(chunk[1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[derive(Serialize)]
struct BundleManifest<'a> {
    schema_version: u32,
    stravia_version: &'static str,
    runtime_snapshot: Option<&'a RuntimeSnapshot>,
    kind: &'static str,
    resource_id: &'a str,
    exported_at: i64,
    through_event_sequence: i64,
    status: &'a str,
    completeness: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    runs: Vec<CaptureManifest<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rejected_request: Option<CaptureManifest<'a>>,
    redaction: RedactionDeclaration,
    capture_policy: &'static str,
    historical_records: &'static str,
    fidelity: &'static str,
    media_content_policy: &'static str,
}

#[derive(Serialize)]
struct CaptureManifest<'a> {
    runtime_snapshot: Option<&'a RuntimeSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    run_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rejection_id: Option<&'a str>,
    debug_enabled: bool,
    capture_status: &'a str,
    bytes_written: u64,
    snapshot_bytes: u64,
    reasons: &'a [String],
}

#[derive(Serialize)]
struct RedactionDeclaration {
    permanent: bool,
    replacement: &'static str,
    categories: [&'static str; 3],
    binary_payloads: &'static str,
}

impl<'a> BundleManifest<'a> {
    fn from_snapshot(snapshot: &'a BundleSnapshot, completeness: &'static str) -> Self {
        let interaction = matches!(&snapshot.kind, BundleResourceKind::Interaction);
        let capture = |run: &'a BundleRunSnapshot| CaptureManifest {
            runtime_snapshot: run.runtime_snapshot.as_ref(),
            run_id: interaction.then_some(run.run_id.as_str()),
            rejection_id: (!interaction).then_some(run.run_id.as_str()),
            debug_enabled: run.debug_enabled,
            capture_status: capture_status(run),
            bytes_written: run.bytes_written,
            snapshot_bytes: run.trace.as_ref().map_or(0, |trace| trace.bytes),
            reasons: &run.reasons,
        };
        Self {
            schema_version: BUNDLE_SCHEMA_VERSION,
            stravia_version: env!("CARGO_PKG_VERSION"),
            runtime_snapshot: snapshot.runtime_snapshot(),
            kind: match &snapshot.kind {
                BundleResourceKind::Interaction => "interaction",
                BundleResourceKind::RejectedRequest => "rejected_request",
                BundleResourceKind::PlatformOp => "platform_op",
            },
            resource_id: &snapshot.resource_id,
            exported_at: snapshot.exported_at,
            through_event_sequence: snapshot.through_sequence,
            status: &snapshot.resource_status,
            completeness,
            runs: if interaction {
                snapshot.runs.iter().map(capture).collect()
            } else {
                Vec::new()
            },
            rejected_request: if interaction {
                None
            } else {
                snapshot.runs.first().map(capture)
            },
            redaction: RedactionDeclaration {
                permanent: true,
                replacement: "<REDACTED:{kind}:len={len}:fp={fp}>",
                categories: [
                    "http_authorization_header_values",
                    "http_x_api_key_header_values",
                    "http_x_goog_api_key_header_values",
                ],
                binary_payloads: "captured_as_observed_bytes_without_decoding_or_externalization",
            },
            capture_policy: "current_capture_credential_header_values_only",
            historical_records: "per_record_metadata_authoritative_legacy_records_exported_unchanged",
            fidelity: "application_protocol_capture_not_packet_capture",
            media_content_policy: "current_capture_raw_wire_bytes_embedded_without_artifact_externalization",
        }
    }
}

fn capture_status(run: &BundleRunSnapshot) -> &str {
    if !run.debug_enabled {
        "not_enabled"
    } else if run.trace.as_ref().is_none_or(|trace| trace.bytes == 0) {
        "missing"
    } else if run.trace_status == "complete" && run.reasons.is_empty() {
        "complete"
    } else if run.trace_status == "running" && run.reasons.is_empty() {
        "captured"
    } else {
        "partial"
    }
}

fn bundle_completeness(snapshot: &BundleSnapshot) -> &'static str {
    let statuses: Vec<&str> = snapshot.runs.iter().map(capture_status).collect();
    if statuses.is_empty()
        || statuses
            .iter()
            .all(|status| *status == "not_enabled" || *status == "missing")
    {
        return "none";
    }
    let terminal = !matches!(
        snapshot.resource_status.as_str(),
        "running" | "waiting_client"
    );
    if terminal && statuses.iter().all(|status| *status == "complete") {
        "complete"
    } else {
        "partial"
    }
}

fn safe_archive_component(value: &str) -> String {
    let sanitized: String = value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .take(96)
        .collect();
    if sanitized.is_empty() {
        "unknown".to_owned()
    } else {
        sanitized
    }
}

/// 小写十六进制；管理端 ETag 与映射版本共用这一份实现。
pub fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn zip_error(error: zip::result::ZipError) -> io::Error {
    io::Error::other(error)
}

struct ChunkWriter {
    sender: mpsc::Sender<Result<Bytes, io::Error>>,
    buffer: Vec<u8>,
}

impl ChunkWriter {
    fn new(sender: mpsc::Sender<Result<Bytes, io::Error>>) -> Self {
        Self {
            sender,
            buffer: Vec::with_capacity(STREAM_CHUNK_BYTES),
        }
    }

    fn emit(&mut self) -> io::Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let bytes = Bytes::from(std::mem::replace(
            &mut self.buffer,
            Vec::with_capacity(STREAM_CHUNK_BYTES),
        ));
        self.sender
            .blocking_send(Ok(bytes))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "bundle receiver closed"))
    }

    fn finish(&mut self) -> io::Result<()> {
        self.emit()
    }
}

impl Write for ChunkWriter {
    fn write(&mut self, mut bytes: &[u8]) -> io::Result<usize> {
        let original = bytes.len();
        while !bytes.is_empty() {
            let available = STREAM_CHUNK_BYTES - self.buffer.len();
            let count = available.min(bytes.len());
            self.buffer.extend_from_slice(&bytes[..count]);
            bytes = &bytes[count..];
            if self.buffer.len() == STREAM_CHUNK_BYTES {
                self.emit()?;
            }
        }
        Ok(original)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.emit()
    }
}

const README: &str = "Stravia Interaction Debug Bundle\n\nSchema version: 1\n\nThis archive contains application-protocol observations captured at Stravia transport boundaries. It is not a packet capture and does not preserve TLS records, TCP packets, HTTP/2 frames, or operating-system network framing. HTTP headers, body chunks, SSE bytes, WebSocket handshake metadata, and application messages reflect observed application boundaries.\n\nOnly HTTP Authorization, X-API-Key, and X-Goog-API-Key header values (case-insensitive header names) are permanently replaced with deterministic placeholders (<REDACTED:{kind}:len={len}:fp={fp}>) before any queue or storage. Other headers, URL and query values, prompts, tool content, credentials in other locations, and media remain as captured. For current captures, binary and media payloads remain raw wire bytes; they are not decoded, scanned, reassembled, or externalized as Artifact references. Ping and Pong payloads are metadata-only. Legacy records are exported unchanged: their per-record redaction and media metadata remain authoritative, and prior redaction or externalization cannot be reversed. Credential-protection hit events also carry the opaque placeholder markers that appear in upstream wire text, so a hit can be matched back to the wire; a marker is a reference, not the secret, but is as sensitive as the rest of the bundle. Treat this bundle as sensitive diagnostic data that may contain credentials.\n\nCompleteness is declared in manifest.json. complete means every applicable Debug trace for a terminal resource is present. partial includes running point-in-time snapshots, mixed Debug enablement, writer/capacity/storage gaps, trimmed recovered-request pins (recovered_attempt_trimmed) after the rolling window expires, and missing applicable records. none means no applicable Debug trace is available. Each run entry gives its own capture status, byte counts, and stable reasons. The export is fixed through through_event_sequence; later activity is not included.\n";

#[cfg(test)]
mod tests;
