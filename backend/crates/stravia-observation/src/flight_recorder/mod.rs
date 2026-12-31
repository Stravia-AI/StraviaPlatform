//! 常驻飞行记录器（Always-On Flight Recorder）与全平台白盒诊断模块。
//!
//! 统一管理：
//! - 推理运行（`InferenceRun`）、被拒请求（`RejectedRequest`）与全平台操作（`PlatformOp`）的调试追踪
//! - 1 小时 10 分钟分桶 Rolling 热池与 Error Pinned 固化区
//! - 流归并、数据库 `Content Store` 摘要回指、FastCDC + Zstd CAS 与 Base64 高熵快速路径
//! - 白盒推理检查点、跨操作 `linked_op_id` 级联固化、OAuth 入队前确定性强脱敏
//! - 内存 `tracing` 环形缓冲层与进程 Panic 遗言捕获。

pub mod checkpoints;
pub mod crash;
pub mod fastcdc;
pub mod frame;
pub mod redaction;
pub mod ring_tracing;
pub mod sink;
pub mod storage;

use std::collections::HashMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

pub use checkpoints::{
    CandidateRejection, DecisionCheckpoint, ErrorCause, HookCheckpoint, LinkedPlatformOpRef,
    LossyWarning, RedactionRuleHit, RoutingCandidateDecision, RuntimeSnapshot, StageMilestone,
    StreamEventReconciliation,
};
pub use crash::{CrashRecord, install_panic_hook};
pub use ring_tracing::{RingLogEntry, RingTracingFilter, RingTracingLayer};
pub use storage::{PinnedManifest, PromotionReason, TraceOwner};

pub use checkpoints::{
    ErrorFingerprintInput, compute_error_fingerprint, diff_json_pointer_paths,
    extract_troubleshooting_headers,
};
pub use crash::ActiveOpGuard;
pub use frame::{RawTraceEvent, WireHeaders};
pub use redaction::RedactionMode;
pub use sink::{OperationSink, OperationWireEvent};
pub use storage::{
    FlightRecorderEngine, FlightTraceHandle, FlightTraceSnapshot, PinRequest,
    materialize_snapshot_records, optimize_trace_directory,
};

/// 平台操作错误列表查询参数。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlatformErrorQuery {
    pub domain: Option<String>,
    pub subject_id: Option<String>,
    pub start_at: Option<i64>,
    pub end_at: Option<i64>,
    pub cursor: Option<String>,
    pub limit: Option<u32>,
}

/// 平台操作错误摘要（用于 `/logs` 平台错误列表）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlatformErrorSummary {
    pub id: String,
    pub trace_id: String,
    pub domain: String,
    pub subject_id: Option<String>,
    pub subject_name: Option<String>,
    pub occurred_at: i64,
    pub pinned_at: i64,
    pub promotion_reason: PromotionReason,
    pub error_fingerprint: Option<String>,
    pub error_code: Option<String>,
    pub http_status: Option<u16>,
    pub message: Option<String>,
    pub linked_run_id: Option<String>,
    pub debug_status: String,
    pub bytes_written: u64,
}

/// 平台操作错误分页结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlatformErrorPage {
    pub items: Vec<PlatformErrorSummary>,
    pub total: usize,
    pub next_cursor: Option<String>,
}

/// 平台操作错误详情（含冻结快照、结构化因果链、检查点、环形日志窗口与 Trace 状态）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlatformErrorDetail {
    pub summary: PlatformErrorSummary,
    pub runtime_snapshot: RuntimeSnapshot,
    pub error_fingerprint: Option<String>,
    pub error_chain: Vec<ErrorCause>,
    pub checkpoints: Vec<DecisionCheckpoint>,
    pub tracing_window: Vec<RingLogEntry>,
    pub linked_run_id: Option<String>,
    pub trace: crate::interaction_observation::TraceManifest,
}

impl PinnedManifest {
    pub fn to_platform_error_summary(&self) -> Option<PlatformErrorSummary> {
        let TraceOwner::PlatformOp {
            domain,
            subject_id,
            op_id,
        } = &self.owner
        else {
            return None;
        };
        Some(PlatformErrorSummary {
            id: op_id.clone(),
            trace_id: self.trace_id.clone(),
            domain: domain.clone(),
            subject_id: subject_id.clone(),
            subject_name: self.subject_name.clone(),
            occurred_at: self.created_at,
            pinned_at: self.pinned_at,
            promotion_reason: self.promotion_reason,
            error_fingerprint: self.error_fingerprint.clone(),
            error_code: self
                .error_code
                .clone()
                .or_else(|| self.error_chain.first().map(|c| c.code.clone())),
            http_status: self
                .http_status
                .or_else(|| self.error_chain.first().and_then(|c| c.http_status)),
            message: self
                .summary_message
                .clone()
                .or_else(|| self.error_chain.first().map(|c| c.message.clone())),
            linked_run_id: self.linked_run_id.clone(),
            debug_status: self.status.clone(),
            bytes_written: self.bytes_written,
        })
    }

    pub fn to_platform_error_detail(&self) -> Option<PlatformErrorDetail> {
        let summary = self.to_platform_error_summary()?;
        Some(PlatformErrorDetail {
            summary,
            runtime_snapshot: self.runtime_snapshot.clone(),
            error_fingerprint: self.error_fingerprint.clone(),
            error_chain: self.error_chain.clone(),
            checkpoints: self.checkpoints.clone(),
            tracing_window: self.tracing_window.clone(),
            linked_run_id: self.linked_run_id.clone(),
            trace: self.to_trace_manifest(),
        })
    }
}

/// 平台级操作（OAuth、模型同步、连接检查、额度读取、插件生命周期、MCP）的统一追踪句柄。
///
/// 正常结束只留在 1 小时滚动池自动淘汰；错误终结自动固化至 Pinned 区（受 `log_retention_days` 与单主体 20 条上限约束）。
#[derive(Clone)]
pub struct PlatformOpHandle {
    op_id: String,
    domain: String,
    subject_id: Option<String>,
    subject_name: Option<String>,
    retention_days: u32,
    trace: FlightTraceHandle,
    engine: FlightRecorderEngine,
    error_causes: Arc<parking_lot::Mutex<Vec<ErrorCause>>>,
}

impl PlatformOpHandle {
    pub fn start(
        engine: FlightRecorderEngine,
        domain: impl Into<String>,
        subject_id: Option<String>,
        subject_name: Option<String>,
        retention_days: u32,
    ) -> Self {
        let domain = domain.into();
        let op_id = stravia_runtime_contract::identifier::new_type_id(
            stravia_runtime_contract::identifier::prefix::OP,
        );
        let redaction_mode = if matches!(domain.as_str(), "oauth_refresh" | "oauth_session") {
            RedactionMode::OAuthAuth
        } else {
            RedactionMode::Standard
        };
        let owner = TraceOwner::PlatformOp {
            domain: domain.clone(),
            subject_id: subject_id.clone(),
            op_id: op_id.clone(),
        };
        let created_at = chrono::Utc::now().timestamp_millis();
        let trace = engine.create_trace(owner, String::new(), redaction_mode, created_at);
        // oauth_session 的主体也可能是未保存的会话 ID，连接身份仅由执行租约提供。
        if matches!(
            domain.as_str(),
            "oauth_refresh"
                | "provider_connection_check"
                | "provider_model_sync"
                | "provider_allowance"
        ) {
            trace.update_runtime(|snapshot| snapshot.provider_id = subject_id.clone());
        }
        Self {
            op_id,
            domain,
            subject_id,
            subject_name,
            retention_days,
            trace,
            engine,
            error_causes: Arc::new(parking_lot::Mutex::new(Vec::new())),
        }
    }

    pub fn op_id(&self) -> &str {
        &self.op_id
    }

    pub fn domain(&self) -> &str {
        &self.domain
    }

    pub fn to_linked_ref(&self, reason: impl Into<String>) -> LinkedPlatformOpRef {
        LinkedPlatformOpRef {
            op_id: self.op_id.clone(),
            domain: self.domain.clone(),
            subject_id: self.subject_id.clone(),
            reason: reason.into(),
        }
    }

    pub fn record_step(
        &self,
        step: impl Into<String>,
        outcome: impl Into<String>,
        details: std::collections::BTreeMap<String, String>,
    ) {
        self.trace.record_checkpoint(
            None,
            None,
            DecisionCheckpoint::PlatformStep {
                step: step.into(),
                outcome: outcome.into(),
                details,
            },
        );
    }

    pub fn set_vendor_context(
        &self,
        vendor_id: Option<String>,
        plugin_id: Option<String>,
        plugin_digest: Option<String>,
    ) {
        self.trace.update_runtime(|snap| {
            if vendor_id.is_some() {
                snap.vendor_id = vendor_id;
            }
            if plugin_id.is_some() {
                snap.plugin_id = plugin_id;
            }
            if plugin_digest.is_some() {
                snap.plugin_digest = plugin_digest;
            }
        });
    }

    /// 正常完成：关闭 Trace，仅保留在 1 小时滚动池，不固化。
    pub async fn finish_ok(&self) {
        let _ = self.trace.finish().await;
    }

    /// 错误终结：关闭 Trace 并自动触发 Error Promotion 固化至 Pinned 区。
    pub async fn finish_error(
        &self,
        code: impl Into<String>,
        message: impl Into<String>,
        http_status: Option<u16>,
        retryable: bool,
    ) {
        let code = code.into();
        let message = message.into();
        let scrubbed_message = redaction::scrub_diagnostic_text(&message);
        let snapshot = self.trace.runtime_snapshot();
        let cause = ErrorCause {
            layer: "platform".into(),
            component: self.domain.clone(),
            plugin_id: snapshot.plugin_id.clone(),
            plugin_digest: snapshot.plugin_digest.clone(),
            code: code.clone(),
            kind: self.domain.clone(),
            retryable,
            http_status,
            upstream_code: None,
            message: scrubbed_message.clone(),
        };
        let mut causes = self.error_causes.lock().clone();
        if !causes.contains(&cause) {
            causes.push(cause);
        }
        self.trace.record_error_chain(causes.clone());
        let _ = self.trace.finish().await;

        let now = chrono::Utc::now().timestamp_millis();
        let expires_at =
            now.saturating_add(i64::from(self.retention_days.max(1)) * 24 * 60 * 60 * 1000);
        let fingerprint = compute_error_fingerprint(&ErrorFingerprintInput {
            stage: &self.domain,
            error_code: &code,
            domain_or_vendor: snapshot
                .vendor_id
                .as_deref()
                .unwrap_or(self.domain.as_str()),
            protocol: "platform",
            http_status,
            upstream_error_type: "",
        });
        if let Err(error) = self
            .engine
            .pin_trace(PinRequest {
                trace_id: self.trace.trace_id().to_owned(),
                owner: TraceOwner::PlatformOp {
                    domain: self.domain.clone(),
                    subject_id: self.subject_id.clone(),
                    op_id: self.op_id.clone(),
                },
                reason: PromotionReason::PlatformError,
                pinned_at: now,
                expires_at: Some(expires_at),
                runtime_snapshot: snapshot,
                error_fingerprint: Some(fingerprint),
                error_chain: causes,
                linked_ops: Vec::new(),
                linked_run_id: None,
                subject_name: self.subject_name.clone(),
                summary_message: Some(scrubbed_message),
                http_status,
                error_code: Some(code),
                failed_attempt_ids: None,
                unprotected_contents: HashMap::new(),
                predecessor_trace_ids: Vec::new(),
                provider_id_hint: self.subject_id.clone(),
            })
            .await
        {
            tracing::warn!(%error, op_id = %self.op_id, domain = %self.domain, "failed to pin platform op error trace");
        }
    }
}

impl OperationSink for PlatformOpHandle {
    fn record_wire(&self, event: OperationWireEvent) {
        let _active = ActiveOpGuard::enter(None, Some(self.op_id.clone()));
        let now = chrono::Utc::now().timestamp_millis();
        let _ = self
            .trace
            .record_at(event.into_raw(0, now, None, None), now);
    }

    fn record_checkpoint(
        &self,
        model_turn_id: Option<String>,
        attempt_id: Option<String>,
        checkpoint: DecisionCheckpoint,
    ) {
        self.trace
            .record_checkpoint(model_turn_id, attempt_id, checkpoint);
    }

    fn record_error_cause(&self, cause: ErrorCause) {
        let cause = redaction::scrub_error_cause(cause);
        self.error_causes.lock().push(cause.clone());
        self.trace.record_error_chain(vec![cause]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flight_recorder::storage::{ROLLING_BUCKET_MS, ROLLING_RETENTION_MS};
    use crate::interaction_observation::WirePayload;
    use bytes::Bytes;
    use std::collections::HashSet;
    use stravia_runtime_contract::protocol::ir::content::ContentFormat;

    #[tokio::test]
    #[ignore = "dev microbenchmark"]
    async fn wire_writer_dev_benchmark_media_only() {
        bench_wire_writer(false).await;
    }

    #[tokio::test]
    #[ignore = "dev microbenchmark"]
    async fn wire_writer_dev_benchmark_text_refs() {
        bench_wire_writer(true).await;
    }

    async fn bench_wire_writer(registered: bool) {
        let dir = tempfile::tempdir().unwrap();
        let engine = FlightRecorderEngine::new(dir.path().to_path_buf(), 7).unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        let trace = engine.create_trace(
            TraceOwner::InferenceRun {
                interaction_id: None,
                run_id: "bench".into(),
            },
            "bench".into(),
            RedactionMode::Standard,
            now,
        );
        use std::fmt::Write;
        let text = "x".repeat(960);
        let mut raw = String::from(r#"{"model":"bench","messages":["#);
        for i in 0..999 {
            let answer = if matches!(i, 989 | 998) { &text } else { "ok" };
            write!(raw, concat!(
                r#"{{"role":"user","content":"s1000-00 turn {0}"}},"#,
                r#"{{"role":"assistant","tool_calls":[{{"id":"call_{0}","type":"function","function":{{"name":"lookup","arguments":"{{}}"}}}}]}},"#,
                r#"{{"role":"tool","tool_call_id":"call_{0}","content":"s1000-00 lookup {0}"}},"#,
                r#"{{"role":"assistant","content":"{1}"}},"#,
            ), i, answer).unwrap();
        }
        raw.push_str(r#"{"role":"user","content":"S-full"}]}"#);
        let raw = Bytes::from(raw);
        trace.flush().await.unwrap();
        if registered {
            let digest = crate::content_store::content_digest(ContentFormat::Text, text.as_bytes());
            trace.register_content_digests([digest], 0);
        }
        let start = std::time::Instant::now();
        for sequence in 1..=128 {
            let event = OperationWireEvent {
                model_turn_id: None,
                attempt_id: None,
                direction: "client_to_platform".into(),
                transport: "http".into(),
                protocol: "openai_compatible".into(),
                message_type: "request_body".into(),
                status_code: None,
                url: None,
                headers: WireHeaders::Pairs(vec![("authorization".into(), vec![0; 32])]),
                payload_encoding: "json",
                payload: WirePayload::Bytes(raw.clone()),
            };
            assert!(trace.record_at(event.into_raw(sequence, now, None, None), now));
        }
        let hot = start.elapsed();
        trace.flush().await.unwrap();
        eprintln!(
            "{} B × 128 registered={registered} hot={hot:?} flushed={:?}",
            raw.len(),
            start.elapsed()
        );
        assert_eq!(
            engine.content_refs_of(trace.trace_id()).await.len(),
            usize::from(registered)
        );
        assert_eq!(trace.finish().await.status, "complete");
    }

    #[tokio::test]
    async fn rolling_bucket_rotates_and_expires_after_one_hour_while_pinned_survives() {
        let dir = tempfile::tempdir().unwrap();
        let engine = FlightRecorderEngine::new(dir.path().to_path_buf(), 7).unwrap();

        let t0: i64 = 1_700_000_000_000;
        // 1. Ordinary successful run at t0
        let ok_trace = engine.create_trace(
            TraceOwner::InferenceRun {
                interaction_id: Some("int-ok".into()),
                run_id: "run-ok".into(),
            },
            "principal-a".into(),
            RedactionMode::Standard,
            t0,
        );
        ok_trace.record_at(
            RawTraceEvent::Wire {
                sequence: 1,
                recorded_at: t0,
                run_id: Some("run-ok".into()),
                rejection_id: None,
                model_turn_id: None,
                attempt_id: None,
                direction: "client_to_platform".into(),
                transport: "http".into(),
                protocol: "openai_compatible".into(),
                message_type: "body_chunk".into(),
                status_code: None,
                url: None,
                headers: WireHeaders::Empty,
                payload_encoding: "json",
                payload: WirePayload::Bytes(Bytes::from("{\"hello\":\"world\"}")),
                redactions: Vec::new(),
            },
            t0,
        );
        let ok_manifest = ok_trace.finish_at(t0 + 100).await;
        assert_eq!(ok_manifest.status, "complete");
        assert!(engine.rolling_bytes() > 0);
        assert_eq!(engine.pinned_bytes(), 0);

        // 2. Failed run at t0 -> pinned
        let fail_trace = engine.create_trace(
            TraceOwner::InferenceRun {
                interaction_id: Some("int-fail".into()),
                run_id: "run-fail".into(),
            },
            "principal-a".into(),
            RedactionMode::Standard,
            t0,
        );
        fail_trace.record_at(
            RawTraceEvent::Wire {
                sequence: 1,
                recorded_at: t0,
                run_id: Some("run-fail".into()),
                rejection_id: None,
                model_turn_id: None,
                attempt_id: Some("att-1".into()),
                direction: "upstream_to_platform".into(),
                transport: "http".into(),
                protocol: "openai_compatible".into(),
                message_type: "body_chunk".into(),
                status_code: None,
                url: None,
                headers: WireHeaders::Empty,
                payload_encoding: "json",
                payload: WirePayload::Bytes(Bytes::from("{\"error\":\"boom\"}")),
                redactions: Vec::new(),
            },
            t0,
        );
        let _ = fail_trace.finish_at(t0 + 200).await;
        engine
            .pin_trace(PinRequest {
                trace_id: fail_trace.trace_id().to_owned(),
                owner: TraceOwner::InferenceRun {
                    interaction_id: Some("int-fail".into()),
                    run_id: "run-fail".into(),
                },
                reason: PromotionReason::FailedRequest,
                pinned_at: t0 + 200,
                expires_at: None,
                runtime_snapshot: RuntimeSnapshot::current(),
                error_fingerprint: Some("fp-1".into()),
                error_chain: Vec::new(),
                linked_ops: Vec::new(),
                linked_run_id: None,
                subject_name: None,
                summary_message: Some("boom".into()),
                http_status: Some(502),
                error_code: Some("upstream_status".into()),
                failed_attempt_ids: None,
                unprotected_contents: HashMap::new(),
                predecessor_trace_ids: Vec::new(),
                provider_id_hint: None,
            })
            .await
            .unwrap();
        assert!(engine.pinned_bytes() > 0);

        // 3. Advance virtual clock past 1h + 10m bucket end -> rolling bucket evicted, bytes drop to 0
        let after_1h = t0 + ROLLING_RETENTION_MS + ROLLING_BUCKET_MS + 1;
        let removed_buckets = engine.sweep_rolling(after_1h).await.unwrap();
        assert!(removed_buckets >= 1);
        assert_eq!(engine.rolling_bytes(), 0);
        assert!(engine.for_run("run-ok").is_none());

        // 4. Pinned trace still exists and materializes losslessly!
        assert!(engine.for_run("run-fail").is_some());
        let snap = engine
            .snapshot(fail_trace.trace_id(), i64::MAX)
            .await
            .unwrap();
        let mut records = Vec::new();
        materialize_snapshot_records(
            &snap,
            |_, _| Ok(None),
            |val| {
                records.push(val);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["payload"], "{\"error\":\"boom\"}");

        // 5. Deleting interaction removes pinned trace and reclaims CAS/pinned bytes
        let deleted = engine
            .delete_by_owners(HashSet::from(["int-fail".to_owned()]), HashSet::new())
            .await
            .unwrap();
        assert_eq!(deleted, 1);
        assert!(engine.for_run("run-fail").is_none());
        assert_eq!(engine.pinned_bytes(), 0);

        engine.shutdown().await;
    }

    #[tokio::test]
    async fn multi_turn_dedup_and_content_store_ref_substitution_reduces_disk_and_restores_losslessly()
     {
        let dir = tempfile::tempdir().unwrap();
        let engine = FlightRecorderEngine::new(dir.path().to_path_buf(), 7).unwrap();

        let system_prompt = "Stravia system instructions block for coding agent. ".repeat(80); // ~4 KiB
        let prompt_digest =
            crate::content_store::content_digest(ContentFormat::Text, system_prompt.as_bytes());
        let prompt_digest_hex = crate::interaction_observation::hex(&prompt_digest);
        let tools_blob = "tool_definition_schema_payload_for_testing_dedup_".repeat(120); // ~6 KiB

        let t0: i64 = 1_700_000_000_000;
        let mut raw_total = 0usize;
        let mut last_trace_id = String::new();
        let mut last_expected_body = serde_json::Value::Null;

        for turn in 0..8 {
            let trace = engine.create_trace(
                TraceOwner::InferenceRun {
                    interaction_id: Some("int-long".into()),
                    run_id: format!("run-{turn}"),
                },
                "principal-dedup".into(),
                RedactionMode::Standard,
                t0 + turn * 1000,
            );
            trace.register_known_content_digests([prompt_digest]);
            let body = serde_json::json!({
                "model": "gpt-5",
                "system": system_prompt,
                "tools_blob": tools_blob,
                "turn": turn,
            });
            let raw = serde_json::to_vec(&body).unwrap();
            raw_total += raw.len();
            trace.record_at(
                RawTraceEvent::Wire {
                    sequence: 1,
                    recorded_at: t0 + turn * 1000,
                    run_id: Some(format!("run-{turn}")),
                    rejection_id: None,
                    model_turn_id: None,
                    attempt_id: None,
                    direction: "client_to_platform".into(),
                    transport: "http".into(),
                    protocol: "openai_compatible".into(),
                    message_type: "body".into(),
                    status_code: None,
                    url: None,
                    headers: WireHeaders::Empty,
                    payload_encoding: "json",
                    payload: WirePayload::Json(body.clone()),
                    redactions: Vec::new(),
                },
                t0 + turn * 1000,
            );
            let _ = trace.finish_at(t0 + turn * 1000 + 50).await;
            last_trace_id = trace.trace_id().to_owned();
            last_expected_body = body;
        }

        // 8 turns of ~10 KiB each (~80 KiB raw) should occupy far less on disk!
        let disk_bytes = engine.rolling_bytes();
        assert!(
            disk_bytes < (raw_total as u64) / 4,
            "expected heavy compression/dedup: disk={disk_bytes} vs raw={raw_total}"
        );

        // Lossless backfill via content resolver
        let snap = engine.snapshot(&last_trace_id, i64::MAX).await.unwrap();
        let mut restored = Vec::new();
        materialize_snapshot_records(
            &snap,
            |digest, fmt| {
                if digest == prompt_digest_hex && fmt == ContentFormat::Text {
                    Ok(Some(system_prompt.as_bytes().to_vec()))
                } else {
                    Ok(None)
                }
            },
            |val| {
                restored.push(val);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0]["payload"], last_expected_body);

        engine.shutdown().await;
    }

    #[tokio::test]
    async fn recovered_request_pins_failed_attempt_and_drops_successful_streaming_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let engine = FlightRecorderEngine::new(dir.path().to_path_buf(), 7).unwrap();
        let t0: i64 = 1_700_000_000_000;

        let trace = engine.create_trace(
            TraceOwner::InferenceRun {
                interaction_id: Some("int-rec".into()),
                run_id: "run-rec".into(),
            },
            "principal-a".into(),
            RedactionMode::Standard,
            t0,
        );
        // Attempt 1 fails
        trace.record_at(
            RawTraceEvent::Wire {
                sequence: 1,
                recorded_at: t0,
                run_id: Some("run-rec".into()),
                rejection_id: None,
                model_turn_id: Some("turn-1".into()),
                attempt_id: Some("att-fail".into()),
                direction: "upstream_to_platform".into(),
                transport: "http".into(),
                protocol: "openai_compatible".into(),
                message_type: "body_chunk".into(),
                status_code: None,
                url: None,
                headers: WireHeaders::Empty,
                payload_encoding: "json",
                payload: WirePayload::Bytes(Bytes::from("{\"error\":\"overloaded\"}")),
                redactions: Vec::new(),
            },
            t0,
        );
        // Attempt 2 succeeds with long streaming output
        for i in 0..20 {
            trace.record_at(
                RawTraceEvent::Wire {
                    sequence: 2 + i,
                    recorded_at: t0 + 100 + i,
                    run_id: Some("run-rec".into()),
                    rejection_id: None,
                    model_turn_id: Some("turn-1".into()),
                    attempt_id: Some("att-ok".into()),
                    direction: "upstream_to_platform".into(),
                    transport: "http".into(),
                    protocol: "openai_compatible".into(),
                    message_type: "body_chunk".into(),
                    status_code: None,
                    url: None,
                    headers: WireHeaders::Empty,
                    payload_encoding: "json",
                    payload: WirePayload::Bytes(Bytes::from(format!(
                        "data: {{\"delta\":\"token-{i}\"}}\n\n"
                    ))),
                    redactions: Vec::new(),
                },
                t0 + 100 + i,
            );
        }
        let _ = trace.finish_at(t0 + 500).await;

        let pinned_manifest = engine
            .pin_trace(PinRequest {
                trace_id: trace.trace_id().to_owned(),
                owner: TraceOwner::InferenceRun {
                    interaction_id: Some("int-rec".into()),
                    run_id: "run-rec".into(),
                },
                reason: PromotionReason::RecoveredRequest,
                pinned_at: t0 + 500,
                expires_at: None,
                runtime_snapshot: RuntimeSnapshot::current(),
                error_fingerprint: None,
                error_chain: Vec::new(),
                linked_ops: Vec::new(),
                linked_run_id: None,
                subject_name: None,
                summary_message: None,
                http_status: None,
                error_code: None,
                failed_attempt_ids: Some(HashSet::from(["att-fail".to_owned()])),
                unprotected_contents: HashMap::new(),
                predecessor_trace_ids: Vec::new(),
                provider_id_hint: None,
            })
            .await
            .unwrap();
        assert_eq!(pinned_manifest.status, "partial");
        assert_eq!(
            pinned_manifest.reasons,
            vec![crate::flight_recorder::storage::REASON_RECOVERED_ATTEMPT_TRIMMED]
        );

        // Rolling 热池尚未过期时：优先返回完整未裁剪的 Rolling 快照与清单。
        let live_manifest = engine.for_run("run-rec").expect("live rolling manifest");
        assert_eq!(live_manifest.status, "complete");
        assert!(live_manifest.reasons.is_empty());
        assert_eq!(engine.debug_state(7).partial_trace_count, 0);

        let live_snap = engine.snapshot(trace.trace_id(), i64::MAX).await.unwrap();
        let mut live_records = Vec::new();
        materialize_snapshot_records(
            &live_snap,
            |_, _| Ok(None),
            |val| {
                live_records.push(val);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(live_records.len(), 21);
        assert!(live_records.iter().any(|r| r["attempt_id"] == "att-ok"));

        // Rolling 热池淘汰后：回退到裁剪后的 Pinned 副本，并如实标记 partial + recovered_attempt_trimmed。
        let removed = engine
            .sweep_rolling(t0 + ROLLING_RETENTION_MS + ROLLING_BUCKET_MS + 1)
            .await
            .unwrap();
        assert!(removed >= 1);
        let trimmed_manifest = engine.for_run("run-rec").expect("trimmed pinned manifest");
        assert_eq!(trimmed_manifest.status, "partial");
        assert_eq!(
            trimmed_manifest.reasons,
            vec![crate::flight_recorder::storage::REASON_RECOVERED_ATTEMPT_TRIMMED]
        );
        assert_eq!(engine.debug_state(7).partial_trace_count, 1);

        let snap = engine.snapshot(trace.trace_id(), i64::MAX).await.unwrap();
        let mut records = Vec::new();
        materialize_snapshot_records(
            &snap,
            |_, _| Ok(None),
            |val| {
                records.push(val);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["attempt_id"], "att-fail");
        assert_eq!(records[0]["payload"], "{\"error\":\"overloaded\"}");

        engine.shutdown().await;
    }

    #[tokio::test]
    async fn platform_op_caps_at_20_per_subject_and_expires_by_retention_days() {
        let dir = tempfile::tempdir().unwrap();
        let engine = FlightRecorderEngine::new(dir.path().to_path_buf(), 7).unwrap();

        for i in 0..25 {
            let op = PlatformOpHandle::start(
                engine.clone(),
                "oauth_refresh",
                Some("prov-1".into()),
                Some("OpenAI Prod".into()),
                7,
            );
            op.finish_error("oauth_400", format!("invalid_grant #{i}"), Some(400), false)
                .await;
        }
        let items = engine.list_platform_errors(Some("oauth_refresh"), Some("prov-1"), None, None);
        assert_eq!(items.len(), 20);

        let far_future = chrono::Utc::now().timestamp_millis() + 10 * 24 * 60 * 60 * 1000;
        let removed = engine.sweep_platform_ops(far_future).await.unwrap();
        assert_eq!(removed, 20);
        assert!(
            engine
                .list_platform_errors(Some("oauth_refresh"), Some("prov-1"), None, None)
                .is_empty()
        );

        engine.shutdown().await;
    }

    #[tokio::test]
    async fn orphan_sweep_removes_pinned_traces_deleted_by_another_instance() {
        let dir = tempfile::tempdir().unwrap();
        let engine = FlightRecorderEngine::new(dir.path().to_path_buf(), 7).unwrap();
        let t0: i64 = 1_700_000_000_000;

        for id in ["int-keep", "int-deleted"] {
            let trace = engine.create_trace(
                TraceOwner::InferenceRun {
                    interaction_id: Some(id.into()),
                    run_id: format!("run-{id}"),
                },
                "p".into(),
                RedactionMode::Standard,
                t0,
            );
            let _ = trace.finish_at(t0 + 10).await;
            engine
                .pin_trace(PinRequest {
                    trace_id: trace.trace_id().to_owned(),
                    owner: TraceOwner::InferenceRun {
                        interaction_id: Some(id.into()),
                        run_id: format!("run-{id}"),
                    },
                    reason: PromotionReason::FailedRequest,
                    pinned_at: t0 + 10,
                    expires_at: None,
                    runtime_snapshot: RuntimeSnapshot::current(),
                    error_fingerprint: None,
                    error_chain: Vec::new(),
                    linked_ops: Vec::new(),
                    linked_run_id: None,
                    subject_name: None,
                    summary_message: None,
                    http_status: None,
                    error_code: None,
                    failed_attempt_ids: None,
                    unprotected_contents: HashMap::new(),
                    predecessor_trace_ids: Vec::new(),
                    provider_id_hint: None,
                })
                .await
                .unwrap();
        }

        let removed = engine
            .sweep_orphans(HashSet::from(["int-keep".to_owned()]), HashSet::new())
            .await
            .unwrap();
        assert_eq!(removed, 1);
        assert!(engine.for_run("run-int-keep").is_some());
        assert!(engine.for_run("run-int-deleted").is_none());

        engine.shutdown().await;
    }

    #[tokio::test]
    async fn embedded_base64_and_large_content_ref_skeleton_fastcdc_round_trip_after_pin() {
        use base64::Engine as _;

        let dir = tempfile::tempdir().unwrap();
        let engine = FlightRecorderEngine::new(dir.path().to_path_buf(), 7).unwrap();
        let t0: i64 = 1_700_000_000_000;

        let system_prompt = "Shared coding system prompt block for FastCDC+ContentRef. ".repeat(30);
        let prompt_digest =
            crate::content_store::content_digest(ContentFormat::Text, system_prompt.as_bytes());
        let prompt_digest_hex = crate::interaction_observation::hex(&prompt_digest);

        let mut img_bytes = vec![0u8; 8 * 1024];
        for (i, b) in img_bytes.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(197) ^ (i >> 2).wrapping_mul(131)) & 0xff) as u8;
        }
        let data_uri = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&img_bytes)
        );
        // 超过 FASTCDC_MIN_INPUT (4 KiB) 的非共享骨架载荷，确保触发 ContentRefBody::CasChunks + embedded_cas_chunks 组合路径。
        let large_skeleton_field = "skeleton_chunk_text_".repeat(320);
        let expected_body = serde_json::json!({
            "model": "gpt-5",
            "system": system_prompt,
            "image": data_uri,
            "extra_context": large_skeleton_field,
        });

        let trace = engine.create_trace(
            TraceOwner::InferenceRun {
                interaction_id: Some("int-media".into()),
                run_id: "run-media".into(),
            },
            "principal-media".into(),
            RedactionMode::Standard,
            t0,
        );
        trace.register_known_content_digests([prompt_digest]);
        trace.record_at(
            RawTraceEvent::Wire {
                sequence: 1,
                recorded_at: t0 + 10,
                run_id: Some("run-media".into()),
                rejection_id: None,
                model_turn_id: None,
                attempt_id: None,
                direction: "client_to_platform".into(),
                transport: "http".into(),
                protocol: "openai_compatible".into(),
                message_type: "body".into(),
                status_code: None,
                url: None,
                headers: WireHeaders::Pairs(vec![
                    (
                        "authorization".into(),
                        b"Bearer top-secret-token-12345".to_vec(),
                    ),
                    ("x-custom".into(), b"keep-me".to_vec()),
                ]),
                payload_encoding: "json",
                payload: crate::interaction_observation::WirePayload::Json(expected_body.clone()),
                redactions: Vec::new(),
            },
            t0 + 10,
        );
        let _ = trace.finish_at(t0 + 20).await;

        // 固化并淘汰 Rolling 桶，确认 embedded_cas_chunks 与 CasChunks 骨架全部迁移至 pinned/cas/ 并无损还原！
        engine
            .pin_trace(PinRequest {
                trace_id: trace.trace_id().to_owned(),
                owner: TraceOwner::InferenceRun {
                    interaction_id: Some("int-media".into()),
                    run_id: "run-media".into(),
                },
                reason: PromotionReason::FailedRequest,
                pinned_at: t0 + 30,
                expires_at: None,
                runtime_snapshot: RuntimeSnapshot::current(),
                error_fingerprint: None,
                error_chain: Vec::new(),
                linked_ops: Vec::new(),
                linked_run_id: None,
                subject_name: None,
                summary_message: Some("media pin test".into()),
                http_status: Some(500),
                error_code: Some("upstream_500".into()),
                failed_attempt_ids: None,
                unprotected_contents: HashMap::new(),
                predecessor_trace_ids: Vec::new(),
                provider_id_hint: None,
            })
            .await
            .unwrap();
        let _ = engine.sweep_rolling(t0 + 2 * 60 * 60 * 1000).await.unwrap();

        let snap = engine.snapshot(trace.trace_id(), i64::MAX).await.unwrap();
        let mut records = Vec::new();
        materialize_snapshot_records(
            &snap,
            |digest, format| {
                if digest == prompt_digest_hex && format == ContentFormat::Text {
                    Ok(Some(system_prompt.as_bytes().to_vec()))
                } else {
                    Ok(None)
                }
            },
            |record| {
                records.push(record);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["payload"], expected_body);
        let auth = records[0]["headers"]["authorization"].as_str().unwrap();
        assert!(auth.starts_with("<REDACTED:authorization:len="), "{auth}");
        assert!(!auth.contains("top-secret-token-12345"));
        assert_eq!(records[0]["headers"]["x-custom"], "keep-me");

        engine.shutdown().await;
    }

    #[tokio::test]
    async fn platform_op_record_step_persists_in_pinned_detail() {
        let dir = tempfile::tempdir().unwrap();
        let engine = FlightRecorderEngine::new(dir.path().to_path_buf(), 7).unwrap();
        let op = PlatformOpHandle::start(
            engine.clone(),
            "provider_allowance",
            Some("prov-guard".into()),
            Some("Provider Guard".into()),
            7,
        );
        let mut details = std::collections::BTreeMap::new();
        details.insert("suspended".into(), "true".into());
        details.insert("guarded_keys".into(), "daily_tokens".into());
        op.record_step("allowance_suspension", "suspended", details);
        let linked = op.to_linked_ref("allowance_check");
        assert_eq!(linked.domain, "provider_allowance");
        assert_eq!(linked.subject_id.as_deref(), Some("prov-guard"));
        op.finish_error(
            "allowance_exhausted",
            "daily quota reached",
            Some(429),
            true,
        )
        .await;

        let detail = engine
            .get_platform_error(op.op_id())
            .expect("pinned platform error detail");
        assert!(detail.checkpoints.iter().any(|cp| matches!(
            cp,
            DecisionCheckpoint::PlatformStep { step, outcome, .. }
                if step == "allowance_suspension" && outcome == "suspended"
        )));

        // B2 回归：PlatformOpHandle::record_error_cause 与 record_step 必须同步脱敏，不直出凭据。
        let oauth_op = PlatformOpHandle::start(
            engine.clone(),
            "oauth_refresh",
            Some("prov-oauth".into()),
            Some("Provider OAuth".into()),
            7,
        );
        let mut step_details = std::collections::BTreeMap::new();
        step_details.insert("refresh_token".into(), "rt_secret_step_111".into());
        step_details.insert(
            "url".into(),
            "https://alice:hunter2@auth.example.com/token?code=step_code_222&client_secret=cs_333"
                .into(),
        );
        oauth_op.record_step(
            "token_exchange",
            "failed with Bearer step_bearer_444 and sk-ant-api03-REALKEY1234567890",
            step_details,
        );
        oauth_op.record_error_cause(ErrorCause {
            layer: "platform".into(),
            component: "oauth_refresh".into(),
            plugin_id: None,
            plugin_digest: None,
            code: "oauth_refresh_failed".into(),
            kind: "oauth_refresh".into(),
            retryable: false,
            http_status: Some(401),
            upstream_code: Some("invalid_grant".into()),
            message: "refresh_token=rt_cause_555&client_secret=cs_cause_666 Basic dXNlcjpwYXNz"
                .into(),
        });
        oauth_op
            .finish_error(
                "oauth_refresh_failed",
                "x-api-key: raw_finish_777 https://auth.example.com/token?code=finish_code_888",
                Some(401),
                false,
            )
            .await;

        let oauth_detail = engine
            .get_platform_error(oauth_op.op_id())
            .expect("pinned oauth error detail");
        let serialized = serde_json::to_string(&oauth_detail).unwrap();
        for secret in [
            "rt_secret_step_111",
            "alice",
            "hunter2",
            "step_code_222",
            "cs_333",
            "step_bearer_444",
            "sk-ant-api03-REALKEY1234567890",
            "rt_cause_555",
            "cs_cause_666",
            "dXNlcjpwYXNz",
            "raw_finish_777",
            "finish_code_888",
        ] {
            assert!(
                !serialized.contains(secret),
                "leaked {secret} in platform error detail: {serialized}"
            );
        }

        engine.shutdown().await;
    }
}
