//! Per-request lifecycle context.
//!
//! `RequestContext` is created once per inbound request (in an axum middleware)
//! and propagated through all layers via `axum::Extension`.  It carries:
//!
//! - **Identity** – a stable platform `request_id` for log correlation.
//! - **Deadline** – a shared, renewable `Deadline`; vendor activity renews it
//!   so an operation dies only after `ttl` of cross-boundary silence.
//! - **Cancellation** – a shared flag; set when the client disconnects or the
//!   deadline fires.
//! - **Outcome** – a write-once cell recording the final `RequestOutcome`;
//!   `StreamBridge`'s `Drop` impl uses this to detect partial-success.
//! - **Trace** – an append-only in-memory event log for debugging; replaced
//!   by OpenTelemetry spans in P2-F.
//! - **Protocol / routing fields** – filled in progressively as the request
//!   moves through `intake → security → planner → dispatcher`.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};

use futures::Stream;
use parking_lot::Mutex;
use stravia_runtime_contract::protocol::ids::ProtocolId;

// ── Deadline / Cancellation ───────────────────────────────────────────────────

pub use stravia_runtime_contract::{CancellationToken, Deadline};

// ── Outcome ───────────────────────────────────────────────────────────────────

/// The final disposition of a request.  Written exactly once; readers wait via
/// `OnceLock::get`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestOutcome {
    /// The response was fully delivered to the client.
    Success,
    /// The response was started but not completed (stream partial).
    PartialSuccess { chunks_sent: usize },
    /// A `GatewayError` caused the request to fail.
    Failed { stable_code: &'static str },
    /// The client disconnected before we finished.
    ClientCancelled,
    /// The upstream / deadline timed out.
    Timeout,
}

impl RequestOutcome {
    /// Returns `true` for the two success variants.
    pub fn is_success(&self) -> bool {
        matches!(
            self,
            RequestOutcome::Success | RequestOutcome::PartialSuccess { .. }
        )
    }

    /// Best-effort HTTP status code for quota/health accounting.
    pub fn status_code(&self) -> u16 {
        match self {
            RequestOutcome::Success => 200,
            RequestOutcome::PartialSuccess { .. } => 200,
            RequestOutcome::Failed { .. } => 500,
            RequestOutcome::ClientCancelled => 499,
            RequestOutcome::Timeout => 504,
        }
    }
}

// ── Auth subject ─────────────────────────────────────────────────────────────

/// Identifies the authenticated caller after the security layer.
#[derive(Debug, Clone)]
pub struct AuthSubject {
    /// The API-key row ID from the database (None for unauthenticated / bypass).
    pub api_key_id: Option<String>,
    /// Display / log name for the key, if available.
    pub label: Option<String>,
}

// ── Trace event ───────────────────────────────────────────────────────────────

/// A lightweight trace entry.  Replaces ad-hoc string annotations in handler.rs.
/// P2-F will replace this with proper OpenTelemetry spans.
#[derive(Debug, Clone)]
pub struct TraceEvent {
    pub elapsed_ms: u64,
    pub tag: &'static str,
    pub detail: String,
}

/// In-memory sink for `TraceEvent`s.
#[derive(Clone, Debug)]
pub struct TraceSink(Arc<Mutex<Vec<TraceEvent>>>);

impl TraceSink {
    pub fn new() -> Self {
        Self(Arc::new(Mutex::new(Vec::new())))
    }

    /// Append a trace event.
    pub fn push(&self, started_at: Instant, tag: &'static str, detail: impl Into<String>) {
        let elapsed_ms = started_at.elapsed().as_millis() as u64;
        self.0.lock().push(TraceEvent {
            elapsed_ms,
            tag,
            detail: detail.into(),
        });
    }

    /// Snapshot all events (for logging / debugging).
    pub fn snapshot(&self) -> Vec<TraceEvent> {
        self.0.lock().clone()
    }
}

impl Default for TraceSink {
    fn default() -> Self {
        Self::new()
    }
}

// ── ContextBag ──────────────────────────────────────────────────────────────────

/// Type-keyed, request-scoped scratch space shared across all phases (Stravia's
/// equivalent of OpenResty `ngx.ctx`). Values are keyed by their concrete type,
/// so producers and consumers agree by type rather than stringly-typed keys.
///
/// The bag is shared across `RequestContext` clones (like `outcome` / `trace`)
/// so a value inserted in one phase is visible to later phases.  `get` returns a
/// clone to avoid borrowing through the internal lock.
#[derive(Clone, Default)]
pub struct ContextBag(Arc<Mutex<HashMap<TypeId, Box<dyn Any + Send + Sync>>>>);

impl ContextBag {
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert (or replace) the value stored for type `T`.
    pub fn insert<T: Any + Send + Sync>(&self, value: T) {
        self.0.lock().insert(TypeId::of::<T>(), Box::new(value));
    }

    /// Fetch a clone of the value stored for type `T`, if present.
    pub fn get<T: Any + Send + Sync + Clone>(&self) -> Option<T> {
        self.0
            .lock()
            .get(&TypeId::of::<T>())?
            .downcast_ref::<T>()
            .cloned()
    }

    /// Remove and return the value stored for type `T`, if present.
    pub fn take<T: Any + Send + Sync>(&self) -> Option<T> {
        self.0
            .lock()
            .remove(&TypeId::of::<T>())?
            .downcast::<T>()
            .ok()
            .map(|value| *value)
    }

    /// Returns `true` if a value of type `T` is present.
    pub fn contains<T: Any + Send + Sync>(&self) -> bool {
        self.0.lock().contains_key(&TypeId::of::<T>())
    }
}

impl std::fmt::Debug for ContextBag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let len = self.0.lock().len();
        f.debug_struct("ContextBag").field("len", &len).finish()
    }
}

// ── RequestContext ────────────────────────────────────────────────────────────

/// Unified per-request context.  Stored in `axum::Extension` and cloned into
/// every handler that needs it.
///
/// Fields are filled in progressively:
/// - `request_id / started_at / deadline / cancellation` — set at middleware
/// - `ingress_protocol` — set at ingress decode
/// - `route_id / auth_subject` — set by `security`
/// - `provider_id / target_id / egress_protocol` — set by `planner`
/// - `outcome` — written once by `dispatcher` or `StreamBridge::Drop`
#[derive(Clone, Debug)]
pub struct RequestContext {
    /// Stable platform ID for log correlation.
    pub request_id: String,
    /// When this request entered the gateway.
    pub started_at: Instant,
    /// Idle cut-off; vendor boundary activity renews it, so an operation dies
    /// only after the TTL elapses with no traffic.
    pub deadline: Deadline,
    /// Shared cancellation flag; set on client disconnect or deadline.
    pub cancellation: CancellationToken,
    /// The protocol the client spoke on the ingress side.
    pub ingress_protocol: ProtocolId,
    /// Matched model ID (after `security` layer).
    pub model_id: Option<String>,
    /// Resolved provider ID (after `planner` layer).
    pub provider_id: Option<String>,
    /// Selected target ID (after `planner` layer).
    pub target_id: Option<String>,
    /// The protocol used on the egress (upstream) side.
    pub egress_protocol: Option<ProtocolId>,
    /// Authenticated caller, if any.
    pub auth_subject: Option<AuthSubject>,
    /// Final outcome — written exactly once.
    pub outcome: Arc<OnceLock<RequestOutcome>>,
    /// Lightweight trace log.
    pub trace: TraceSink,
    /// Type-keyed request-scoped scratch space (Stravia's `ngx.ctx`), shared
    /// across clones and visible to every pipeline phase.
    pub extensions: ContextBag,
}

impl RequestContext {
    /// Create a fresh context for an inbound request.
    pub fn new(ingress_protocol: ProtocolId, timeout: Duration) -> Self {
        Self {
            request_id: stravia_runtime_contract::identifier::new_type_id(
                stravia_runtime_contract::identifier::prefix::REQ,
            ),
            started_at: Instant::now(),
            deadline: Deadline::from_now(timeout),
            cancellation: CancellationToken::new(),
            ingress_protocol,
            model_id: None,
            provider_id: None,
            target_id: None,
            egress_protocol: None,
            auth_subject: None,
            outcome: Arc::new(OnceLock::new()),
            trace: TraceSink::new(),
            extensions: ContextBag::new(),
        }
    }

    /// Elapsed milliseconds since request entry.
    pub fn elapsed_ms(&self) -> f64 {
        self.started_at.elapsed().as_secs_f64() * 1000.0
    }

    /// Record the final outcome.  Silently ignores duplicate writes (only the
    /// first write wins, per `OnceLock` semantics).
    pub fn set_outcome(&self, outcome: RequestOutcome) {
        let _ = self.outcome.set(outcome);
    }

    /// Read the current outcome (None if not yet written).
    pub fn get_outcome(&self) -> Option<&RequestOutcome> {
        self.outcome.get()
    }

    /// Emit a trace event anchored to `self.started_at`.
    pub fn trace(&self, tag: &'static str, detail: impl Into<String>) {
        self.trace.push(self.started_at, tag, detail);
    }
}

// ── Axum middleware ───────────────────────────────────────────────────────────

use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;

struct RequestCancellationGuard {
    cancellation: CancellationToken,
    armed: bool,
}

impl Drop for RequestCancellationGuard {
    fn drop(&mut self) {
        if self.armed {
            self.cancellation.cancel();
        }
    }
}

struct CancellationBodyStream {
    inner: Pin<Box<dyn Stream<Item = Result<bytes::Bytes, axum::Error>> + Send>>,
    cancellation: CancellationToken,
    finished: bool,
}

impl Stream for CancellationBodyStream {
    type Item = Result<bytes::Bytes, axum::Error>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        context: &mut TaskContext<'_>,
    ) -> Poll<Option<Self::Item>> {
        match self.inner.as_mut().poll_next(context) {
            Poll::Ready(None) => {
                self.finished = true;
                Poll::Ready(None)
            }
            Poll::Ready(Some(Err(error))) => {
                self.cancellation.cancel();
                self.finished = true;
                Poll::Ready(Some(Err(error)))
            }
            other => other,
        }
    }
}

impl Drop for CancellationBodyStream {
    fn drop(&mut self) {
        if !self.finished {
            self.cancellation.cancel();
        }
    }
}

/// Axum middleware that creates a `RequestContext` and stores it as an
/// `Extension`.  Mount this as the outermost layer on the proxy router.
///
/// The shared deadline expires after 300 s without vendor boundary activity;
/// activity renews it, so it does not cap the total duration of a live stream.
pub async fn inject_context(mut request: Request, next: Next) -> Response {
    // We don't know the ingress protocol at middleware time; it will be
    // overwritten by the ingress handler via `inject_context_with_protocol`.
    // Use a sentinel until then.
    use stravia_runtime_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1;
    let ctx = RequestContext::new(
        OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        Duration::from_secs(300),
    );
    let cancellation = ctx.cancellation.clone();
    let mut cancellation_guard = RequestCancellationGuard {
        cancellation: cancellation.clone(),
        armed: true,
    };
    request.extensions_mut().insert(ctx);
    let response = next.run(request).await;
    cancellation_guard.armed = false;
    let (parts, body) = response.into_parts();
    let stream = CancellationBodyStream {
        inner: Box::pin(body.into_data_stream()),
        cancellation,
        finished: false,
    };
    Response::from_parts(parts, axum::body::Body::from_stream(stream))
}

/// Helper called by each ingress handler to stamp the correct ingress protocol
/// onto the context that was injected by the middleware.
pub fn stamp_ingress_protocol(ctx: &mut RequestContext, protocol: ProtocolId) {
    ctx.ingress_protocol = protocol;
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use stravia_runtime_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1;

    #[test]
    fn request_id_is_unique() {
        let a = RequestContext::new(
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            Duration::from_secs(30),
        );
        let b = RequestContext::new(
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            Duration::from_secs(30),
        );
        assert_ne!(a.request_id, b.request_id);
        assert!(stravia_runtime_contract::identifier::PlatformRequestId::is_valid(&a.request_id));
        assert!(stravia_runtime_contract::identifier::PlatformRequestId::is_valid(&b.request_id));
    }

    #[test]
    fn outcome_write_once() {
        let ctx = RequestContext::new(
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            Duration::from_secs(30),
        );
        ctx.set_outcome(RequestOutcome::Success);
        ctx.set_outcome(RequestOutcome::ClientCancelled); // second write ignored
        assert_eq!(ctx.get_outcome(), Some(&RequestOutcome::Success));
    }

    #[test]
    fn cancellation_token_shared() {
        let ctx = RequestContext::new(
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            Duration::from_secs(30),
        );
        let token = ctx.cancellation.clone();
        assert!(!token.is_cancelled());
        ctx.cancellation.cancel();
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn cancellation_waiter_wakes_without_polling() {
        let token = CancellationToken::new();
        let waiter_token = token.clone();
        let waiter = tokio::spawn(async move {
            waiter_token.cancelled().await;
        });
        tokio::task::yield_now().await;
        token.cancel();
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("cancellation waiter should wake")
            .expect("waiter task should complete");
    }

    #[test]
    fn dropping_unfinished_response_body_signals_cancellation() {
        let cancellation = CancellationToken::new();
        let stream = CancellationBodyStream {
            inner: Box::pin(axum::body::Body::empty().into_data_stream()),
            cancellation: cancellation.clone(),
            finished: false,
        };
        drop(stream);
        assert!(cancellation.is_cancelled());
    }

    #[tokio::test]
    async fn consuming_response_body_does_not_signal_cancellation() {
        let cancellation = CancellationToken::new();
        let stream = CancellationBodyStream {
            inner: Box::pin(axum::body::Body::from("ok").into_data_stream()),
            cancellation: cancellation.clone(),
            finished: false,
        };
        let body = axum::body::Body::from_stream(stream);
        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        assert_eq!(bytes.as_ref(), b"ok");
        assert!(!cancellation.is_cancelled());
    }

    #[test]
    fn deadline_remaining() {
        let d = Deadline::from_now(Duration::from_secs(60));
        assert!(!d.is_exceeded());
        assert!(d.remaining() > Duration::from_secs(50));
    }

    #[test]
    fn trace_sink_push_snapshot() {
        let ctx = RequestContext::new(
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            Duration::from_secs(30),
        );
        ctx.trace("intake", "body parsed");
        ctx.trace("security", "api_key validated");
        let events = ctx.trace.snapshot();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].tag, "intake");
        assert_eq!(events[1].tag, "security");
    }
}
