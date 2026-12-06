//! 进程内轻量级 `tracing` 内存环形缓冲层（预算 <= 2 MiB，最多 2,000 条）。
//!
//! 捕获所有 `WARN`/`ERROR` 级事件，以及携带 `run_id`/`op_id`/`provider_id` 上下文的诊断事件；
//! 当任意 `InferenceRun`、`RejectedRequest` 或 `PlatformOp` 触发 Error Promotion 时，
//! 自动截取关联标识事件与错误前后 `[-2s, +0.5s]` 窗口内的进程级 `WARN`/`ERROR` 一并固化。

use std::collections::{BTreeMap, VecDeque};
use std::sync::LazyLock;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tracing::{
    Event, Level, Subscriber,
    field::{Field, Visit},
    span::{Attributes, Id, Record},
};
use tracing_subscriber::{Layer, layer::Context, registry::LookupSpan};

use super::redaction::scrub_diagnostic_text;

const MAX_RING_ENTRIES: usize = 2_000;
const MAX_RING_BYTES: usize = 2 * 1024 * 1024;
const MAX_MESSAGE_CHARS: usize = 512;
const MAX_FIELD_VALUE_CHARS: usize = 160;
const MAX_FIELDS_PER_ENTRY: usize = 12;

/// 错误窗口截取范围：`[-2s, +0.5s]`。
pub(crate) const WINDOW_BEFORE_MS: i64 = 2_000;
pub(crate) const WINDOW_AFTER_MS: i64 = 500;

/// 内存环形缓冲中的单条诊断日志。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RingLogEntry {
    pub timestamp_ms: i64,
    pub level: String,
    pub target: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, String>,
}

impl RingLogEntry {
    fn estimated_bytes(&self) -> usize {
        let mut bytes = std::mem::size_of::<Self>()
            + self.level.len()
            + self.target.len()
            + self.message.len()
            + self.run_id.as_ref().map_or(0, String::len)
            + self.op_id.as_ref().map_or(0, String::len)
            + self.provider_id.as_ref().map_or(0, String::len);
        for (k, v) in &self.fields {
            bytes += k.len() + v.len() + 32;
        }
        bytes
    }
}

#[derive(Default)]
struct RingBuffer {
    entries: VecDeque<(RingLogEntry, usize)>,
    total_bytes: usize,
}

impl RingBuffer {
    fn push(&mut self, entry: RingLogEntry) {
        let cost = entry.estimated_bytes();
        while self.entries.len() >= MAX_RING_ENTRIES
            || (self.total_bytes.saturating_add(cost) > MAX_RING_BYTES && !self.entries.is_empty())
        {
            if let Some((_, evicted)) = self.entries.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(evicted);
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(cost);
        self.entries.push_back((entry, cost));
    }

    fn snapshot_for_error(
        &self,
        run_id: Option<&str>,
        op_id: Option<&str>,
        provider_id: Option<&str>,
        error_at_ms: i64,
    ) -> Vec<RingLogEntry> {
        let start_ms = error_at_ms.saturating_sub(WINDOW_BEFORE_MS);
        let end_ms = error_at_ms.saturating_add(WINDOW_AFTER_MS);
        let mut out = Vec::new();
        for (entry, _) in &self.entries {
            let matched_id = (run_id.is_some() && entry.run_id.as_deref() == run_id)
                || (op_id.is_some() && entry.op_id.as_deref() == op_id)
                || (provider_id.is_some()
                    && entry.provider_id.as_deref() == provider_id
                    && entry.timestamp_ms >= start_ms.saturating_sub(30_000)
                    && entry.timestamp_ms <= end_ms);
            let in_error_window = matches!(entry.level.as_str(), "WARN" | "ERROR")
                && entry.timestamp_ms >= start_ms
                && entry.timestamp_ms <= end_ms;
            if matched_id || in_error_window {
                out.push(entry.clone());
            }
        }
        out
    }

    #[cfg(test)]
    fn stats(&self) -> (usize, usize) {
        (self.entries.len(), self.total_bytes)
    }
}

static GLOBAL_RING: LazyLock<Mutex<RingBuffer>> =
    LazyLock::new(|| Mutex::new(RingBuffer::default()));

/// 截取与指定错误上下文绑定的环形日志条目。
pub(crate) fn snapshot_for_error(
    run_id: Option<&str>,
    op_id: Option<&str>,
    provider_id: Option<&str>,
    error_at_ms: i64,
) -> Vec<RingLogEntry> {
    GLOBAL_RING
        .lock()
        .snapshot_for_error(run_id, op_id, provider_id, error_at_ms)
}

#[derive(Default, Clone)]
struct SpanContextIds {
    run_id: Option<String>,
    op_id: Option<String>,
    provider_id: Option<String>,
}

#[derive(Default)]
struct ContextVisitor {
    message: String,
    run_id: Option<String>,
    op_id: Option<String>,
    provider_id: Option<String>,
    fields: BTreeMap<String, String>,
}

impl ContextVisitor {
    fn record_pair(&mut self, name: &str, raw: String) {
        let value = truncate_scrubbed(&raw, MAX_FIELD_VALUE_CHARS);
        match name {
            "message" => {
                self.message = truncate_scrubbed(&raw, MAX_MESSAGE_CHARS);
            }
            "run_id" => self.run_id = Some(value),
            "op_id" => self.op_id = Some(value),
            "provider_id" => self.provider_id = Some(value),
            _ => {
                if self.fields.len() < MAX_FIELDS_PER_ENTRY {
                    self.fields.insert(name.to_owned(), value);
                }
            }
        }
    }
}

impl Visit for ContextVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.record_pair(field.name(), value.to_owned());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.record_pair(field.name(), format!("{value:?}"));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.record_pair(field.name(), value.to_string());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.record_pair(field.name(), value.to_string());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.record_pair(field.name(), value.to_string());
    }
}

fn truncate_scrubbed(raw: &str, max_chars: usize) -> String {
    let scrubbed = scrub_diagnostic_text(raw);
    if scrubbed.chars().count() <= max_chars {
        scrubbed
    } else {
        let mut out: String = scrubbed.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

/// 挂载到 `tracing_subscriber::Registry` 的非阻塞内存环形日志层。
pub struct RingTracingLayer;

impl<S> Layer<S> for RingTracingLayer
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let target = attrs.metadata().target();
        if target == "stravia::perf" || target == "stravia::sql" {
            return;
        }
        let mut visitor = ContextVisitor::default();
        attrs.record(&mut visitor);
        if visitor.run_id.is_none() && visitor.op_id.is_none() && visitor.provider_id.is_none() {
            return;
        }
        if let Some(span) = ctx.span(id) {
            span.extensions_mut().insert(SpanContextIds {
                run_id: visitor.run_id,
                op_id: visitor.op_id,
                provider_id: visitor.provider_id,
            });
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        let mut visitor = ContextVisitor::default();
        values.record(&mut visitor);
        if visitor.run_id.is_none() && visitor.op_id.is_none() && visitor.provider_id.is_none() {
            return;
        }
        if let Some(span) = ctx.span(id) {
            let mut ext = span.extensions_mut();
            let entry = ext.get_mut::<SpanContextIds>();
            if let Some(existing) = entry {
                if visitor.run_id.is_some() {
                    existing.run_id = visitor.run_id;
                }
                if visitor.op_id.is_some() {
                    existing.op_id = visitor.op_id;
                }
                if visitor.provider_id.is_some() {
                    existing.provider_id = visitor.provider_id;
                }
            } else {
                ext.insert(SpanContextIds {
                    run_id: visitor.run_id,
                    op_id: visitor.op_id,
                    provider_id: visitor.provider_id,
                });
            }
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let meta = event.metadata();
        let target = meta.target();
        if target == "stravia::perf" || target == "stravia::sql" || target == "sqlx::query" {
            return;
        }
        let level = *meta.level();
        let is_warn_or_error = level <= Level::WARN;

        let mut span_run_id = None;
        let mut span_op_id = None;
        let mut span_provider_id = None;
        if let Some(scope) = ctx.event_scope(event) {
            for span in scope {
                if let Some(ids) = span.extensions().get::<SpanContextIds>() {
                    if span_run_id.is_none() {
                        span_run_id = ids.run_id.clone();
                    }
                    if span_op_id.is_none() {
                        span_op_id = ids.op_id.clone();
                    }
                    if span_provider_id.is_none() {
                        span_provider_id = ids.provider_id.clone();
                    }
                }
            }
        }

        let mut visitor = ContextVisitor::default();
        event.record(&mut visitor);
        let run_id = visitor.run_id.or(span_run_id);
        let op_id = visitor.op_id.or(span_op_id);
        let provider_id = visitor.provider_id.or(span_provider_id);

        if !is_warn_or_error && run_id.is_none() && op_id.is_none() && provider_id.is_none() {
            return;
        }

        let entry = RingLogEntry {
            timestamp_ms: chrono::Utc::now().timestamp_millis(),
            level: level.as_str().to_owned(),
            target: target.to_owned(),
            message: visitor.message,
            run_id,
            op_id,
            provider_id,
            fields: visitor.fields,
        };
        GLOBAL_RING.lock().push(entry);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_enforces_budget_and_extracts_id_and_window_entries() {
        let mut ring = RingBuffer::default();
        // Outside window, unrelated ID
        ring.push(RingLogEntry {
            timestamp_ms: 1000,
            level: "WARN".into(),
            target: "stravia::db".into(),
            message: "old warning".into(),
            run_id: None,
            op_id: None,
            provider_id: None,
            fields: BTreeMap::new(),
        });
        // Matching run_id even at INFO level and earlier than -2s
        ring.push(RingLogEntry {
            timestamp_ms: 5000,
            level: "INFO".into(),
            target: "stravia::router".into(),
            message: "selected target".into(),
            run_id: Some("run-42".into()),
            op_id: None,
            provider_id: None,
            fields: BTreeMap::new(),
        });
        // Process-wide WARN within [-2s, +0.5s] of error_at=10000
        ring.push(RingLogEntry {
            timestamp_ms: 8500,
            level: "ERROR".into(),
            target: "stravia::sqlite".into(),
            message: "database is locked".into(),
            run_id: None,
            op_id: None,
            provider_id: None,
            fields: BTreeMap::new(),
        });
        // Process-wide INFO within window (must NOT be included without matching ID)
        ring.push(RingLogEntry {
            timestamp_ms: 9500,
            level: "INFO".into(),
            target: "stravia::http".into(),
            message: "unrelated info".into(),
            run_id: None,
            op_id: None,
            provider_id: None,
            fields: BTreeMap::new(),
        });

        let snap = ring.snapshot_for_error(Some("run-42"), None, None, 10_000);
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].message, "selected target");
        assert_eq!(snap[1].message, "database is locked");
    }

    #[test]
    fn ring_buffer_caps_at_2000_entries_and_2_mib() {
        let mut ring = RingBuffer::default();
        for i in 0..2500 {
            ring.push(RingLogEntry {
                timestamp_ms: i,
                level: "WARN".into(),
                target: "stravia::test".into(),
                message: format!("warning #{i}"),
                run_id: None,
                op_id: None,
                provider_id: None,
                fields: BTreeMap::new(),
            });
        }
        let (len, bytes) = ring.stats();
        assert!(len <= MAX_RING_ENTRIES);
        assert!(bytes <= MAX_RING_BYTES);
    }
}
