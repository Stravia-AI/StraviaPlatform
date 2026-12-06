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
    Event, Level, Metadata, Subscriber,
    field::{Field, Visit},
    level_filters::LevelFilter,
    span::{Attributes, Id, Record},
    subscriber::Interest,
};
use tracing_subscriber::{
    Layer,
    filter::Filtered,
    layer::{Context, Filter},
    registry::LookupSpan,
};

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

fn is_excluded_target(target: &str) -> bool {
    target == "stravia::perf" || target == "stravia::sql" || target == "sqlx::query"
}

fn is_stravia_target(target: &str) -> bool {
    target == "stravia" || target.starts_with("stravia::") || target.starts_with("stravia_")
}

fn has_context_id_field(meta: &Metadata<'_>) -> bool {
    let fields = meta.fields();
    fields.field("run_id").is_some()
        || fields.field("op_id").is_some()
        || fields.field("provider_id").is_some()
}

fn span_scope_has_context_ids<S>(ctx: &Context<'_, S>) -> bool
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    ctx.lookup_current().is_some_and(|current| {
        current
            .scope()
            .any(|span| span.extensions().get::<SpanContextIds>().is_some())
    })
}

/// 挂载到 `tracing_subscriber::Registry` 的非阻塞内存环形日志层。
pub struct RingTracingLayer;

/// `RingTracingLayer` 的逐层过滤器（per-layer `Filter`）。
///
/// 必须通过 `.with_filter(RingTracingFilter)`（或 [`RingTracingLayer::filtered`]）挂载，
/// 而不能写成 `Layer::enabled`：在 `tracing_subscriber` 中未包装 `Filter` 的 `Layer::enabled`
/// 会对同栈的 `stdout` / 文件日志层生效（按 AND 短路），反而屏蔽无 `run_id` 的普通业务日志；
/// 逐层 `Filter` 按 OR 合并兴趣，既保留全部 `stdout`/文件输出，又防止全局退化为 `TRACE`
/// 激活 `cranelift_codegen` 等第三方依赖的逐条 `log::trace!`。
pub struct RingTracingFilter;

impl RingTracingLayer {
    /// 返回绑定逐层过滤器的 `RingTracingLayer`，可直接 `.with(...)` 挂载到 `Registry`。
    pub fn filtered<S>() -> Filtered<Self, RingTracingFilter, S>
    where
        S: Subscriber + for<'lookup> LookupSpan<'lookup>,
    {
        Self.with_filter(RingTracingFilter)
    }
}

impl<S> Filter<S> for RingTracingFilter
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn callsite_enabled(&self, metadata: &'static Metadata<'static>) -> Interest {
        let target = metadata.target();
        if is_excluded_target(target) {
            return Interest::never();
        }
        let level = *metadata.level();
        if level == Level::TRACE {
            return Interest::never();
        }
        if metadata.is_span() {
            if is_stravia_target(target) && has_context_id_field(metadata) {
                return Interest::always();
            }
            return Interest::never();
        }
        if level <= Level::WARN {
            return Interest::always();
        }
        if !is_stravia_target(target) {
            return Interest::never();
        }
        if has_context_id_field(metadata) {
            Interest::always()
        } else {
            Interest::sometimes()
        }
    }

    fn enabled(&self, metadata: &Metadata<'_>, ctx: &Context<'_, S>) -> bool {
        let target = metadata.target();
        if is_excluded_target(target) {
            return false;
        }
        let level = *metadata.level();
        if level == Level::TRACE {
            return false;
        }
        if metadata.is_span() {
            return is_stravia_target(target) && has_context_id_field(metadata);
        }
        if level <= Level::WARN {
            return true;
        }
        if !is_stravia_target(target) {
            return false;
        }
        has_context_id_field(metadata) || span_scope_has_context_ids(ctx)
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(LevelFilter::DEBUG)
    }
}

impl<S> Layer<S> for RingTracingLayer
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let meta = attrs.metadata();
        let target = meta.target();
        if is_excluded_target(target)
            || !is_stravia_target(target)
            || *meta.level() == Level::TRACE
            || !has_context_id_field(meta)
        {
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
        let Some(span) = ctx.span(id) else {
            return;
        };
        let meta = span.metadata();
        if !is_stravia_target(meta.target()) || !has_context_id_field(meta) {
            return;
        }
        let mut visitor = ContextVisitor::default();
        values.record(&mut visitor);
        if visitor.run_id.is_none() && visitor.op_id.is_none() && visitor.provider_id.is_none() {
            return;
        }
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

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let meta = event.metadata();
        let target = meta.target();
        if is_excluded_target(target) {
            return;
        }
        let level = *meta.level();
        if level == Level::TRACE {
            return;
        }
        let is_warn_or_error = level <= Level::WARN;
        if !is_warn_or_error && !is_stravia_target(target) {
            return;
        }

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

        if !is_warn_or_error
            && span_run_id.is_none()
            && span_op_id.is_none()
            && span_provider_id.is_none()
            && !has_context_id_field(meta)
        {
            return;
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

    #[test]
    fn ring_tracing_layer_filters_external_low_level_events_and_preserves_sibling_layers() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tracing::Subscriber as _;
        use tracing_subscriber::{EnvFilter, layer::SubscriberExt};

        struct CountingLayer {
            stravia_server_info: Arc<AtomicUsize>,
        }
        impl<S: Subscriber> Layer<S> for CountingLayer {
            fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
                if event.metadata().target() == "stravia_server"
                    && *event.metadata().level() == Level::INFO
                {
                    self.stravia_server_info.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        let stravia_server_info = Arc::new(AtomicUsize::new(0));
        let sibling = CountingLayer {
            stravia_server_info: Arc::clone(&stravia_server_info),
        }
        .with_filter(EnvFilter::new("stravia=info,tower_http=info"));
        let subscriber = tracing_subscriber::registry()
            .with(RingTracingLayer::filtered())
            .with(sibling);
        assert_eq!(subscriber.max_level_hint(), Some(LevelFilter::DEBUG));
        let dispatch = tracing::Dispatch::new(subscriber);
        let run_id = format!(
            "ring-filter-test-{}",
            stravia_runtime_contract::identifier::new_id()
        );

        tracing::dispatcher::with_default(&dispatch, || {
            tracing::trace!(target: "cranelift_codegen::ir", "trace noise");
            tracing::debug!(target: "cranelift_codegen::ir", "debug noise");
            tracing::info!(target: "cranelift_codegen::ir", "info noise");
            tracing::warn!(target: "cranelift_codegen::ir", "external warning {}", run_id);
            tracing::info!(target: "stravia_server", "Stravia Server listening address=127.0.0.1:0");

            let span = tracing::info_span!(
                target: "stravia_core::test",
                "scoped_run",
                run_id = %run_id
            );
            let _enter = span.enter();
            tracing::info!(target: "stravia_core::test", "inside context span");
            tracing::debug!(target: "cranelift_codegen::ir", "external debug inside span");
        });

        assert_eq!(
            stravia_server_info.load(Ordering::Relaxed),
            1,
            "RingTracingLayer per-layer filter must not suppress sibling EnvFilter layers"
        );
        let snap = snapshot_for_error(
            Some(&run_id),
            None,
            None,
            chrono::Utc::now().timestamp_millis(),
        );
        assert!(
            snap.iter()
                .any(|e| e.message == "inside context span" && e.run_id.as_deref() == Some(&run_id)),
            "expected stravia event inside context span to be captured: {snap:?}"
        );
        assert!(
            snap.iter().any(|e| e.target == "cranelift_codegen::ir"
                && e.level == "WARN"
                && e.message.contains(&run_id)),
            "expected external WARN event in error window to be captured: {snap:?}"
        );
        assert!(
            !snap.iter().any(|e| e.target == "cranelift_codegen::ir"
                && e.level != "WARN"
                && e.level != "ERROR"),
            "external TRACE/DEBUG/INFO events must never enter ring buffer: {snap:?}"
        );
    }
}
