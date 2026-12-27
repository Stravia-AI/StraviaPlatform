use std::collections::{BTreeMap, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use stravia_worker_contract::{
    ActiveExtSessionSummary, DeploymentMode, EffectiveEntitlementBundle, ExtEvent, ExtResponse,
    ExtSessionId, HelloRejectCode, OfficialGrantEnvelope, RuntimeId, StreamId, WorkerAdminState,
};
use tokio::sync::mpsc;
use tokio_tungstenite_deflate::WebSocketStream;
use tungstenite_deflate::{Message, Utf8Bytes};

use crate::types::WorkerRecord;
use stravia_runtime_contract::ResourceBlocker;

pub const CE_MAX_ONLINE_WORKERS: usize = 1;

// ---------------------------------------------------------------------------
// 1. WorkerDeleteGuard
// ---------------------------------------------------------------------------

/// CE-neutral extension seam evaluated before deleting a Worker node.
#[async_trait]
pub trait WorkerDeleteGuard: Send + Sync {
    async fn check_delete(&self, worker_id: &str) -> anyhow::Result<Vec<ResourceBlocker>>;
}

/// Community Edition default delete guard imposing no extra external blockers.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopWorkerDeleteGuard;

#[async_trait]
impl WorkerDeleteGuard for NoopWorkerDeleteGuard {
    async fn check_delete(&self, _worker_id: &str) -> anyhow::Result<Vec<ResourceBlocker>> {
        Ok(Vec::new())
    }
}

// ---------------------------------------------------------------------------
// 2. MaintenanceSweepHook
// ---------------------------------------------------------------------------

/// CE-neutral extension seam invoked inside Gateway's 5-minute short-lived sweep
/// and 1-hour retention sweep cycles.
#[async_trait]
pub trait MaintenanceSweepHook: Send + Sync {
    async fn sweep_short_lived(&self, now_ms: i64) -> anyhow::Result<()>;

    async fn sweep_retention(&self, now_ms: i64, retention: Duration) -> anyhow::Result<()>;
}

/// Community Edition default maintenance hook performing no extra sweeps.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopMaintenanceSweepHook;

#[async_trait]
impl MaintenanceSweepHook for NoopMaintenanceSweepHook {
    async fn sweep_short_lived(&self, _now_ms: i64) -> anyhow::Result<()> {
        Ok(())
    }

    async fn sweep_retention(&self, _now_ms: i64, _retention: Duration) -> anyhow::Result<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// 3. WorkerEntitlementProvider
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct WorkerEntitlementContext<'a> {
    pub worker: &'a WorkerRecord,
    pub instance_id: &'a str,
}

/// CE-neutral extension seam providing optional signed official grant payloads
/// carried inside [`EffectiveEntitlementBundle`].
#[async_trait]
pub trait WorkerEntitlementProvider: Send + Sync {
    async fn official_grant(
        &self,
        ctx: &WorkerEntitlementContext<'_>,
    ) -> anyhow::Result<Option<OfficialGrantEnvelope>>;

    async fn build_effective_bundle(
        &self,
        ctx: &WorkerEntitlementContext<'_>,
        generation: u64,
    ) -> anyhow::Result<EffectiveEntitlementBundle> {
        let official_grant = self.official_grant(ctx).await?;
        Ok(EffectiveEntitlementBundle {
            generation,
            node_policy: ctx.worker.node_policy.clone(),
            official_grant,
        })
    }
}

/// Community Edition default entitlement provider emitting no commercial grant.
#[derive(Clone, Copy, Debug, Default)]
pub struct CeWorkerEntitlementProvider;

#[async_trait]
impl WorkerEntitlementProvider for CeWorkerEntitlementProvider {
    async fn official_grant(
        &self,
        _ctx: &WorkerEntitlementContext<'_>,
    ) -> anyhow::Result<Option<OfficialGrantEnvelope>> {
        Ok(None)
    }
}

// ---------------------------------------------------------------------------
// 4. WorkerAdmissionPolicy
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerAdmissionRequest {
    pub worker_id: String,
    pub deployment_mode: DeploymentMode,
    pub admin_state: WorkerAdminState,
    /// Number of OTHER distinct workers currently online (excluding `worker_id`
    /// itself so reconnect / last-connect-wins replacement is allowed).
    pub other_online_worker_count: usize,
    pub runtime_id: RuntimeId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerAdmissionRejection {
    pub code: HelloRejectCode,
    pub message: String,
    pub retryable: bool,
}

/// CE-neutral extension seam evaluating whether an authenticated Worker connection
/// may come online during `Hello` admission.
#[async_trait]
pub trait WorkerAdmissionPolicy: Send + Sync {
    async fn evaluate_connect(
        &self,
        request: &WorkerAdmissionRequest,
    ) -> Result<(), WorkerAdmissionRejection>;

    /// `evaluate_connect` 通过后预留连接，返回由宿主分配的唯一代次。拒绝或取消时
    /// 实现自行撤销未返回的预留。默认 None 仅沿用内存准入，不调用后续钩子。
    async fn reserve(
        &self,
        _request: &WorkerAdmissionRequest,
    ) -> Result<Option<u64>, WorkerAdmissionRejection> {
        Ok(None)
    }

    /// 在替换旧连接、允许派发之前提交预留。拒绝时保留旧连接并调用 `abort`。
    async fn commit(
        &self,
        _request: &WorkerAdmissionRequest,
        _connection_epoch: u64,
    ) -> Result<(), WorkerAdmissionRejection> {
        Ok(())
    }

    /// 幂等撤销未完成握手的代次，包括提交中断或已提交但 HelloAck 写失败的预留。
    /// 不得影响后继代次；失败记录日志，由宿主对账。
    async fn abort(
        &self,
        _request: &WorkerAdmissionRequest,
        _connection_epoch: u64,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    /// 替换、下线或重连宽限到期后幂等释放指定代次。清理中断后可能重复调用，
    /// 已释放或已被后继连接替换时须返回成功，不得释放后继连接；失败由宿主对账。
    async fn disconnect(
        &self,
        _request: &WorkerAdmissionRequest,
        _connection_epoch: u64,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn max_online_workers(&self) -> Option<usize> {
        None
    }
}

/// Community Edition admission policy enforcing at most one concurrent online Worker.
#[derive(Clone, Copy, Debug, Default)]
pub struct CeSingleWorkerAdmissionPolicy;

#[async_trait]
impl WorkerAdmissionPolicy for CeSingleWorkerAdmissionPolicy {
    fn max_online_workers(&self) -> Option<usize> {
        Some(CE_MAX_ONLINE_WORKERS)
    }

    async fn evaluate_connect(
        &self,
        request: &WorkerAdmissionRequest,
    ) -> Result<(), WorkerAdmissionRejection> {
        match request.admin_state {
            WorkerAdminState::Revoked => {
                return Err(WorkerAdmissionRejection {
                    code: HelloRejectCode::WorkerRevoked,
                    message: "Worker credentials have been revoked".to_owned(),
                    retryable: false,
                });
            }
            WorkerAdminState::Disabled => {
                return Err(WorkerAdmissionRejection {
                    code: HelloRejectCode::WorkerDisabled,
                    message: "Worker is disabled by administrator".to_owned(),
                    retryable: false,
                });
            }
            WorkerAdminState::Pending | WorkerAdminState::Active | WorkerAdminState::Draining => {}
        }
        if request.other_online_worker_count >= CE_MAX_ONLINE_WORKERS {
            return Err(WorkerAdmissionRejection {
                code: HelloRejectCode::WorkerQuotaExceeded,
                message: format!(
                    "Community Edition permits at most {CE_MAX_ONLINE_WORKERS} online worker"
                ),
                retryable: false,
            });
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// 5. WorkerExtensionHandler & WorkerExtensionRegistry
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerExtensionContext {
    pub worker_id: String,
    pub runtime_id: RuntimeId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerExtensionStreamInfo {
    pub stream_id: StreamId,
    pub namespace: String,
    pub worker_id: String,
    pub runtime_id: RuntimeId,
    pub metadata: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkerExtensionReconcileDecision {
    pub retain_session_ids: Vec<ExtSessionId>,
    pub terminate_session_ids: Vec<ExtSessionId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerStreamFrame {
    Text(String),
    Binary(Bytes),
}

#[async_trait]
pub trait WorkerStreamSink: Send + Sync {
    async fn send(&mut self, frame: WorkerStreamFrame) -> anyhow::Result<()>;
    async fn close(&mut self) -> anyhow::Result<()>;
}

#[async_trait]
pub trait WorkerStreamSource: Send + Sync {
    async fn recv(&mut self) -> anyhow::Result<Option<WorkerStreamFrame>>;
}

/// Split bidirectional text/binary stream handed off to a [`WorkerExtensionHandler`].
pub struct WorkerStream {
    pub sink: Box<dyn WorkerStreamSink>,
    pub source: Box<dyn WorkerStreamSource>,
}

impl WorkerStream {
    pub fn from_websocket(ws: WebSocketStream<TokioIo<Upgraded>>) -> Self {
        let (sink, stream) = ws.split();
        Self {
            sink: Box::new(WsStreamSink(sink)),
            source: Box::new(WsStreamSource(stream)),
        }
    }

    /// Create a connected in-memory bidirectional pair for unit/integration tests.
    pub fn duplex(capacity: usize) -> (Self, Self) {
        let (tx_a, rx_a) = mpsc::channel(capacity);
        let (tx_b, rx_b) = mpsc::channel(capacity);
        let left = Self {
            sink: Box::new(ChannelStreamSink(tx_a)),
            source: Box::new(ChannelStreamSource(rx_b)),
        };
        let right = Self {
            sink: Box::new(ChannelStreamSink(tx_b)),
            source: Box::new(ChannelStreamSource(rx_a)),
        };
        (left, right)
    }
}

struct WsStreamSink(futures::stream::SplitSink<WebSocketStream<TokioIo<Upgraded>>, Message>);

#[async_trait]
impl WorkerStreamSink for WsStreamSink {
    async fn send(&mut self, frame: WorkerStreamFrame) -> anyhow::Result<()> {
        let msg = match frame {
            WorkerStreamFrame::Text(text) => Message::Text(Utf8Bytes::from(text)),
            WorkerStreamFrame::Binary(bytes) => Message::Binary(bytes),
        };
        self.0.send(msg).await?;
        Ok(())
    }

    async fn close(&mut self) -> anyhow::Result<()> {
        self.0.close().await?;
        Ok(())
    }
}

struct WsStreamSource(futures::stream::SplitStream<WebSocketStream<TokioIo<Upgraded>>>);

#[async_trait]
impl WorkerStreamSource for WsStreamSource {
    async fn recv(&mut self) -> anyhow::Result<Option<WorkerStreamFrame>> {
        while let Some(item) = self.0.next().await {
            match item? {
                Message::Text(text) => {
                    return Ok(Some(WorkerStreamFrame::Text(text.to_string())));
                }
                Message::Binary(bytes) => {
                    return Ok(Some(WorkerStreamFrame::Binary(bytes)));
                }
                Message::Close(_) => return Ok(None),
                Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
            }
        }
        Ok(None)
    }
}

struct ChannelStreamSink(mpsc::Sender<WorkerStreamFrame>);

#[async_trait]
impl WorkerStreamSink for ChannelStreamSink {
    async fn send(&mut self, frame: WorkerStreamFrame) -> anyhow::Result<()> {
        self.0
            .send(frame)
            .await
            .map_err(|_| anyhow::anyhow!("worker stream closed"))
    }

    async fn close(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
}

struct ChannelStreamSource(mpsc::Receiver<WorkerStreamFrame>);

#[async_trait]
impl WorkerStreamSource for ChannelStreamSource {
    async fn recv(&mut self) -> anyhow::Result<Option<WorkerStreamFrame>> {
        Ok(self.0.recv().await)
    }
}

/// Namespace-scoped extension seam handling control-plane `Ext*` events/responses
/// and on-demand binary data streams (`/worker/v1/streams/{stream_token}`).
#[async_trait]
pub trait WorkerExtensionHandler: Send + Sync {
    fn namespace(&self) -> &str;

    /// Report live work, including reservations, before the host retires a drained worker.
    /// Errors defer retirement. Extensions must fence new sessions at admission;
    /// the control channel stays open for existing sessions and cleanup.
    async fn worker_busy(&self, _ctx: &WorkerExtensionContext) -> anyhow::Result<bool> {
        Ok(false)
    }

    async fn handle_event(
        &self,
        ctx: &WorkerExtensionContext,
        event: ExtEvent,
    ) -> anyhow::Result<()>;

    async fn handle_response(
        &self,
        _ctx: &WorkerExtensionContext,
        _response: ExtResponse,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn handle_stream(
        &self,
        info: WorkerExtensionStreamInfo,
        stream: WorkerStream,
    ) -> anyhow::Result<()>;

    async fn reconcile_sessions(
        &self,
        _ctx: &WorkerExtensionContext,
        sessions: &[ActiveExtSessionSummary],
    ) -> anyhow::Result<WorkerExtensionReconcileDecision> {
        Ok(WorkerExtensionReconcileDecision {
            retain_session_ids: Vec::new(),
            terminate_session_ids: sessions
                .iter()
                .map(|session| session.session_id.clone())
                .collect(),
        })
    }

    async fn on_worker_disconnected(
        &self,
        _worker_id: &str,
        _runtime_id: Option<&RuntimeId>,
        _connection_epoch: Option<u64>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Registry dispatching namespaced `Ext*` messages and binary streams to registered
/// [`WorkerExtensionHandler`]s. Empty by default in Community Edition.
#[derive(Clone, Default)]
pub struct WorkerExtensionRegistry {
    handlers: Arc<HashMap<String, Arc<dyn WorkerExtensionHandler>>>,
}

impl WorkerExtensionRegistry {
    pub fn new(handlers: Vec<Arc<dyn WorkerExtensionHandler>>) -> anyhow::Result<Self> {
        let mut map = HashMap::with_capacity(handlers.len());
        for handler in handlers {
            let namespace = handler.namespace().trim();
            anyhow::ensure!(
                !namespace.is_empty(),
                "worker extension handler namespace must not be empty"
            );
            anyhow::ensure!(
                !map.contains_key(namespace),
                "duplicate worker extension handler namespace: {namespace}"
            );
            map.insert(namespace.to_owned(), handler);
        }
        Ok(Self {
            handlers: Arc::new(map),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.handlers.is_empty()
    }

    pub fn get(&self, namespace: &str) -> Option<&Arc<dyn WorkerExtensionHandler>> {
        self.handlers.get(namespace)
    }

    pub fn namespaces(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.handlers.keys().map(String::as_str).collect();
        names.sort_unstable();
        names
    }

    pub async fn handle_event(
        &self,
        ctx: &WorkerExtensionContext,
        event: ExtEvent,
    ) -> anyhow::Result<()> {
        let handler = self.handlers.get(&event.namespace).ok_or_else(|| {
            anyhow::anyhow!("unknown worker extension namespace: {}", event.namespace)
        })?;
        handler.handle_event(ctx, event).await
    }

    pub async fn handle_response(
        &self,
        ctx: &WorkerExtensionContext,
        response: ExtResponse,
    ) -> anyhow::Result<()> {
        let handler = self.handlers.get(&response.namespace).ok_or_else(|| {
            anyhow::anyhow!("unknown worker extension namespace: {}", response.namespace)
        })?;
        handler.handle_response(ctx, response).await
    }

    pub async fn handle_stream(
        &self,
        info: WorkerExtensionStreamInfo,
        stream: WorkerStream,
    ) -> anyhow::Result<()> {
        let handler = self.handlers.get(&info.namespace).ok_or_else(|| {
            anyhow::anyhow!("unknown worker extension namespace: {}", info.namespace)
        })?;
        handler.handle_stream(info, stream).await
    }

    pub async fn reconcile_sessions(
        &self,
        ctx: &WorkerExtensionContext,
        sessions: &[ActiveExtSessionSummary],
    ) -> anyhow::Result<WorkerExtensionReconcileDecision> {
        let mut grouped: BTreeMap<&str, Vec<ActiveExtSessionSummary>> = BTreeMap::new();
        // 空清单也有意义：通知已注册扩展清除仅在本端还存在的旧等待者。
        for namespace in self.handlers.keys() {
            grouped.entry(namespace).or_default();
        }
        for session in sessions {
            grouped
                .entry(session.namespace.as_str())
                .or_default()
                .push(session.clone());
        }
        let mut combined = WorkerExtensionReconcileDecision::default();
        for (namespace, group) in grouped {
            if let Some(handler) = self.handlers.get(namespace) {
                let decision = handler.reconcile_sessions(ctx, &group).await?;
                combined
                    .retain_session_ids
                    .extend(decision.retain_session_ids);
                combined
                    .terminate_session_ids
                    .extend(decision.terminate_session_ids);
            } else {
                combined
                    .terminate_session_ids
                    .extend(group.into_iter().map(|session| session.session_id));
            }
        }
        Ok(combined)
    }

    pub(crate) fn same_handlers(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.handlers, &other.handlers)
    }

    pub async fn worker_busy(&self, ctx: &WorkerExtensionContext) -> anyhow::Result<bool> {
        for handler in self.handlers.values() {
            if handler.worker_busy(ctx).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub async fn on_worker_disconnected(
        &self,
        worker_id: &str,
        runtime_id: Option<&RuntimeId>,
        connection_epoch: Option<u64>,
    ) -> anyhow::Result<()> {
        let mut result = Ok(());
        for handler in self.handlers.values() {
            if let Err(error) = handler
                .on_worker_disconnected(worker_id, runtime_id, connection_epoch)
                .await
            {
                tracing::warn!(worker_id, connection_epoch, namespace = handler.namespace(), %error, "worker disconnect handler failed");
                result = result.and(Err(error));
            }
        }
        result
    }
}

// ---------------------------------------------------------------------------
// Ephemeral Transfer Grant Orphan File Cleaner Callback Seam
// ---------------------------------------------------------------------------

/// Callback invoked when sweeping expired or orphaned `ephemeral_file` transfer grants.
#[async_trait]
pub trait OrphanEphemeralFileCleaner: Send + Sync {
    async fn delete_ephemeral_file(&self, ephemeral_key: &str) -> anyhow::Result<()>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NoopEphemeralTransferCleaner;

#[async_trait]
impl OrphanEphemeralFileCleaner for NoopEphemeralTransferCleaner {
    async fn delete_ephemeral_file(&self, _ephemeral_key: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Default local filesystem cleaner deleting ephemeral transfer staging files under `root`.
#[derive(Clone, Debug)]
pub struct LocalEphemeralTransferCleaner {
    root: PathBuf,
}

impl LocalEphemeralTransferCleaner {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn resolve_key_path(&self, ephemeral_key: &str) -> anyhow::Result<PathBuf> {
        anyhow::ensure!(!ephemeral_key.is_empty(), "ephemeral_key must not be empty");
        let rel = Path::new(ephemeral_key);
        let mut components = rel.components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(single)), None) => Ok(self.root.join(single)),
            _ => anyhow::bail!("invalid ephemeral_key path component: {ephemeral_key}"),
        }
    }
}

#[async_trait]
impl OrphanEphemeralFileCleaner for LocalEphemeralTransferCleaner {
    async fn delete_ephemeral_file(&self, ephemeral_key: &str) -> anyhow::Result<()> {
        let path = self.resolve_key_path(ephemeral_key)?;
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }
}
