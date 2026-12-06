use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use stravia_worker_contract::{
    OpenStream, RedactedSecret, RuntimeId, STREAM_TOKEN_TTL_MS, StreamId, TaskId,
    WORKER_STREAMS_PATH_PREFIX, redact_url,
};
use tokio::sync::oneshot;

use crate::worker::crypto::{generate_stream_token, new_uuid_v7, sha256_hex};
use crate::worker::registry::{
    WorkerConnectionRegistry, WorkerDispatchError, WorkerRuntimeConnectionState,
};
use crate::worker::seams::{WorkerExtensionRegistry, WorkerStream};

const MAX_STREAM_TOKEN_TTL_MS: u64 = 300_000;
const STREAM_TOMBSTONE_RETENTION_MS: i64 = 5 * 60 * 1000;

/// Metadata bound to a single-use `/worker/v1/streams/{stream_token}` grant.
///
/// Keyed by opaque IDs and hashed token only (no raw memory pointers),
/// keeping the binding shape HA-ready.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamTokenBinding {
    pub token_hash: String,
    pub stream_id: StreamId,
    pub worker_id: String,
    pub expected_runtime_id: Option<RuntimeId>,
    pub namespace: String,
    pub task_id: Option<TaskId>,
    pub metadata: Option<serde_json::Value>,
    pub expires_at_ms: i64,
    pub created_at_ms: i64,
}

#[derive(Clone)]
pub struct IssuedStreamToken {
    pub token: RedactedSecret,
    pub stream_path: String,
    pub binding: StreamTokenBinding,
}

impl fmt::Debug for IssuedStreamToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssuedStreamToken")
            .field("token", &self.token)
            .field("stream_path", &redact_url(&self.stream_path))
            .field("binding", &self.binding)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct OpenStreamRequest {
    pub stream_id: Option<StreamId>,
    pub namespace: String,
    pub task_id: Option<TaskId>,
    pub params: Option<serde_json::Value>,
    pub metadata: Option<serde_json::Value>,
    pub ttl_ms: Option<u64>,
}

pub struct OpenedCoreStream {
    pub stream_id: StreamId,
    pub binding: StreamTokenBinding,
    pub stream: WorkerStream,
}

impl fmt::Debug for OpenedCoreStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenedCoreStream")
            .field("stream_id", &self.stream_id)
            .field("binding", &self.binding)
            .finish_non_exhaustive()
    }
}

pub enum ConsumedStreamDelivery {
    Core {
        binding: StreamTokenBinding,
        sender: oneshot::Sender<WorkerStream>,
    },
    Extension {
        binding: StreamTokenBinding,
        registry: WorkerExtensionRegistry,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StreamTokenError {
    #[error("stream token is invalid: {0}")]
    InvalidInput(String),
    #[error("stream token not found")]
    NotFound,
    #[error("stream token belongs to a different worker")]
    WorkerMismatch,
    #[error("stream token was bound to an earlier worker runtime session")]
    RuntimeMismatch,
    #[error("stream token has already been consumed")]
    AlreadyConsumed,
    #[error("stream token has been revoked")]
    Revoked,
    #[error("stream token has expired")]
    Expired,
    #[error("stream namespace is not registered: {0}")]
    UnsupportedNamespace(String),
    #[error("stream consumer is no longer awaiting connection")]
    ConsumerClosed,
}

impl StreamTokenError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidInput(_) => "invalid_stream_request",
            Self::NotFound => "stream_token_not_found",
            Self::WorkerMismatch => "stream_worker_mismatch",
            Self::RuntimeMismatch => "stream_runtime_changed",
            Self::AlreadyConsumed => "stream_token_already_consumed",
            Self::Revoked => "stream_token_revoked",
            Self::Expired => "stream_token_expired",
            Self::UnsupportedNamespace(_) => "stream_namespace_not_registered",
            Self::ConsumerClosed => "stream_consumer_closed",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum WorkerStreamOpenError {
    #[error("invalid stream open request: {0}")]
    InvalidInput(String),
    #[error("stream namespace is not registered: {0}")]
    UnsupportedNamespace(String),
    #[error(transparent)]
    Dispatch(#[from] WorkerDispatchError),
    #[error("worker did not open binary stream {stream_id} within {timeout:?}")]
    StreamConnectTimeout {
        stream_id: StreamId,
        timeout: Duration,
    },
    #[error("stream {stream_id} closed before handoff completed")]
    ConsumerClosed { stream_id: StreamId },
}

enum StreamConsumer {
    Core(oneshot::Sender<WorkerStream>),
    Extension,
}

struct StreamTokenEntry {
    binding: StreamTokenBinding,
    consumed_at: Option<i64>,
    revoked: bool,
    consumer: Option<StreamConsumer>,
}

struct BrokerState {
    entries: HashMap<String, StreamTokenEntry>,
}

pub struct CoreStreamReceiver {
    broker: WorkerStreamBroker,
    token_hash: String,
    rx: Option<oneshot::Receiver<WorkerStream>>,
}

impl CoreStreamReceiver {
    pub async fn recv_timeout(
        mut self,
        stream_id: &StreamId,
        timeout: Duration,
    ) -> Result<WorkerStream, WorkerStreamOpenError> {
        let rx = self
            .rx
            .take()
            .ok_or_else(|| WorkerStreamOpenError::ConsumerClosed {
                stream_id: stream_id.clone(),
            })?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(stream)) => Ok(stream),
            Ok(Err(_)) => {
                self.broker.revoke_by_hash(&self.token_hash);
                Err(WorkerStreamOpenError::ConsumerClosed {
                    stream_id: stream_id.clone(),
                })
            }
            Err(_) => {
                self.broker.revoke_by_hash(&self.token_hash);
                Err(WorkerStreamOpenError::StreamConnectTimeout {
                    stream_id: stream_id.clone(),
                    timeout,
                })
            }
        }
    }
}

impl Drop for CoreStreamReceiver {
    fn drop(&mut self) {
        if self.rx.is_some() {
            self.broker.revoke_by_hash(&self.token_hash);
        }
    }
}

pub struct PreparedCoreStream {
    pub open_stream: OpenStream,
    pub binding: StreamTokenBinding,
    pub receiver: CoreStreamReceiver,
}

/// Manages single-use `30s` binary stream tokens for `/worker/v1/streams/{stream_token}`
/// and hands off zero-copy raw WebSocket streams by namespace.
#[derive(Clone)]
pub struct WorkerStreamBroker {
    state: Arc<Mutex<BrokerState>>,
    extension_registry: Arc<RwLock<WorkerExtensionRegistry>>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl fmt::Debug for WorkerStreamBroker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.state.lock().entries.len();
        f.debug_struct("WorkerStreamBroker")
            .field("tracked_tokens", &count)
            .finish()
    }
}

impl WorkerStreamBroker {
    pub fn new(extension_registry: Arc<RwLock<WorkerExtensionRegistry>>) -> Self {
        Self {
            state: Arc::new(Mutex::new(BrokerState {
                entries: HashMap::new(),
            })),
            extension_registry,
            clock: Arc::new(|| chrono::Utc::now().timestamp_millis()),
        }
    }

    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        self.clock = clock;
        self
    }

    pub fn now_ms(&self) -> i64 {
        (self.clock)()
    }

    fn validate_request(
        &self,
        worker_id: &str,
        request: &OpenStreamRequest,
    ) -> Result<(String, String, u64), WorkerStreamOpenError> {
        let worker_id = worker_id.trim();
        if worker_id.is_empty() {
            return Err(WorkerStreamOpenError::InvalidInput(
                "worker_id must not be empty".to_owned(),
            ));
        }
        let namespace = request.namespace.trim();
        if namespace.is_empty() {
            return Err(WorkerStreamOpenError::InvalidInput(
                "namespace must not be empty".to_owned(),
            ));
        }
        let ttl_ms = request.ttl_ms.unwrap_or(STREAM_TOKEN_TTL_MS);
        if ttl_ms == 0 || ttl_ms > MAX_STREAM_TOKEN_TTL_MS {
            return Err(WorkerStreamOpenError::InvalidInput(format!(
                "stream token ttl_ms must be between 1 and {MAX_STREAM_TOKEN_TTL_MS}"
            )));
        }
        Ok((worker_id.to_owned(), namespace.to_owned(), ttl_ms))
    }

    fn insert_entry(
        &self,
        worker_id: String,
        expected_runtime_id: Option<RuntimeId>,
        namespace: String,
        request: OpenStreamRequest,
        ttl_ms: u64,
        consumer: StreamConsumer,
    ) -> IssuedStreamToken {
        let now_ms = self.now_ms();
        let ttl_i64 = i64::try_from(ttl_ms).unwrap_or(i64::MAX);
        let expires_at_ms = now_ms.saturating_add(ttl_i64);
        let raw_token = generate_stream_token();
        let token_hash = sha256_hex(raw_token.as_bytes());
        let stream_id = request
            .stream_id
            .unwrap_or_else(|| StreamId::new(new_uuid_v7()));
        let stream_path = format!("{WORKER_STREAMS_PATH_PREFIX}{raw_token}");
        let binding = StreamTokenBinding {
            token_hash: token_hash.clone(),
            stream_id,
            worker_id,
            expected_runtime_id,
            namespace,
            task_id: request.task_id,
            metadata: request.metadata,
            expires_at_ms,
            created_at_ms: now_ms,
        };

        let mut guard = self.state.lock();
        Self::prune_locked(&mut guard.entries, now_ms);
        guard.entries.insert(
            token_hash,
            StreamTokenEntry {
                binding: binding.clone(),
                consumed_at: None,
                revoked: false,
                consumer: Some(consumer),
            },
        );

        IssuedStreamToken {
            token: RedactedSecret::new(raw_token),
            stream_path,
            binding,
        }
    }

    /// Registers a single-use `stream_token` for a core stream consumer (such as `core.tts`)
    /// and returns both the control-plane [`OpenStream`] directive and receiver handle.
    pub fn prepare_core_stream(
        &self,
        worker_id: &str,
        expected_runtime_id: Option<RuntimeId>,
        request: OpenStreamRequest,
    ) -> Result<PreparedCoreStream, WorkerStreamOpenError> {
        let (worker_id, namespace, ttl_ms) = self.validate_request(worker_id, &request)?;
        let (tx, rx) = oneshot::channel();
        let params = request.params.clone();
        let issued = self.insert_entry(
            worker_id,
            expected_runtime_id,
            namespace.clone(),
            request,
            ttl_ms,
            StreamConsumer::Core(tx),
        );
        let open_stream = OpenStream {
            stream_id: issued.binding.stream_id.clone(),
            namespace,
            stream_path: issued.stream_path,
            expires_in_ms: ttl_ms,
            task_id: issued.binding.task_id.clone(),
            params,
        };
        let token_hash = issued.binding.token_hash.clone();
        Ok(PreparedCoreStream {
            open_stream,
            binding: issued.binding,
            receiver: CoreStreamReceiver {
                broker: self.clone(),
                token_hash,
                rx: Some(rx),
            },
        })
    }

    /// Issues a single-use `stream_token` bound to an online worker, sends [`OpenStream`]
    /// over the control-plane WS, and awaits the incoming zero-copy [`WorkerStream`].
    pub async fn open_core_stream(
        &self,
        registry: &dyn WorkerConnectionRegistry,
        worker_id: &str,
        request: OpenStreamRequest,
        ack_timeout: Duration,
        connect_timeout: Duration,
    ) -> Result<OpenedCoreStream, WorkerStreamOpenError> {
        let runtime_id = Self::require_online_runtime(registry, worker_id).await?;
        let prepared = self.prepare_core_stream(worker_id, Some(runtime_id), request)?;
        let stream_id = prepared.binding.stream_id.clone();
        let binding = prepared.binding.clone();
        let receiver = prepared.receiver;

        registry
            .open_stream(worker_id, prepared.open_stream, ack_timeout)
            .await?;

        let stream = receiver.recv_timeout(&stream_id, connect_timeout).await?;
        Ok(OpenedCoreStream {
            stream_id,
            binding,
            stream,
        })
    }

    /// Issues a single-use `stream_token` whose incoming WS stream will be handed to the
    /// registered [`crate::worker::WorkerExtensionHandler`] for `request.namespace`.
    pub fn issue_extension_stream_token(
        &self,
        worker_id: &str,
        expected_runtime_id: Option<RuntimeId>,
        request: OpenStreamRequest,
    ) -> Result<IssuedStreamToken, WorkerStreamOpenError> {
        let (worker_id, namespace, ttl_ms) = self.validate_request(worker_id, &request)?;
        if self.extension_registry.read().get(&namespace).is_none() {
            return Err(WorkerStreamOpenError::UnsupportedNamespace(namespace));
        }
        Ok(self.insert_entry(
            worker_id,
            expected_runtime_id,
            namespace,
            request,
            ttl_ms,
            StreamConsumer::Extension,
        ))
    }

    /// Issues an extension stream token, sends [`OpenStream`] over the control-plane WS,
    /// and lets `/worker/v1/streams/{stream_token}` dispatch directly to [`WorkerExtensionRegistry`].
    pub async fn open_extension_stream(
        &self,
        registry: &dyn WorkerConnectionRegistry,
        worker_id: &str,
        request: OpenStreamRequest,
        ack_timeout: Duration,
    ) -> Result<OpenStream, WorkerStreamOpenError> {
        let runtime_id = Self::require_online_runtime(registry, worker_id).await?;
        let params = request.params.clone();
        let issued = self.issue_extension_stream_token(worker_id, Some(runtime_id), request)?;
        let open_stream = OpenStream {
            stream_id: issued.binding.stream_id.clone(),
            namespace: issued.binding.namespace.clone(),
            stream_path: issued.stream_path.clone(),
            expires_in_ms: (issued.binding.expires_at_ms - issued.binding.created_at_ms).max(1)
                as u64,
            task_id: issued.binding.task_id.clone(),
            params,
        };
        if let Err(err) = registry
            .open_stream(worker_id, open_stream.clone(), ack_timeout)
            .await
        {
            self.revoke_by_hash(&issued.binding.token_hash);
            return Err(WorkerStreamOpenError::Dispatch(err));
        }
        Ok(open_stream)
    }

    async fn require_online_runtime(
        registry: &dyn WorkerConnectionRegistry,
        worker_id: &str,
    ) -> Result<RuntimeId, WorkerStreamOpenError> {
        let Some(state) = registry.worker_runtime_state(worker_id).await else {
            return Err(WorkerStreamOpenError::Dispatch(
                WorkerDispatchError::WorkerOffline {
                    worker_id: worker_id.to_owned(),
                },
            ));
        };
        match state.connection_state {
            WorkerRuntimeConnectionState::Online => Ok(state
                .runtime_id
                .unwrap_or_else(|| RuntimeId::new("unknown"))),
            WorkerRuntimeConnectionState::Offline => Err(WorkerStreamOpenError::Dispatch(
                WorkerDispatchError::WorkerOffline {
                    worker_id: worker_id.to_owned(),
                },
            )),
            WorkerRuntimeConnectionState::ReconnectingGrace => Err(
                WorkerStreamOpenError::Dispatch(WorkerDispatchError::WorkerInReconnectGrace {
                    worker_id: worker_id.to_owned(),
                }),
            ),
        }
    }

    /// Atomically validates and consumes a single-use `stream_token` during WS upgrade.
    pub fn consume_stream_token(
        &self,
        raw_token: &str,
        authenticated_worker_id: &str,
        actual_runtime_id: Option<&RuntimeId>,
    ) -> Result<ConsumedStreamDelivery, StreamTokenError> {
        let raw_token = raw_token.trim();
        if raw_token.is_empty() {
            return Err(StreamTokenError::InvalidInput(
                "stream_token must not be empty".to_owned(),
            ));
        }
        let token_hash = sha256_hex(raw_token.as_bytes());
        let now_ms = self.now_ms();
        let mut guard = self.state.lock();
        let Some(entry) = guard.entries.get_mut(&token_hash) else {
            return Err(StreamTokenError::NotFound);
        };

        // Never allow one worker to consume or invalidate another worker's token.
        if entry.binding.worker_id != authenticated_worker_id {
            return Err(StreamTokenError::WorkerMismatch);
        }
        if entry.consumed_at.is_some() {
            return Err(StreamTokenError::AlreadyConsumed);
        }
        if entry.revoked {
            return Err(StreamTokenError::Revoked);
        }
        if now_ms >= entry.binding.expires_at_ms {
            entry.revoked = true;
            entry.consumer = None;
            return Err(StreamTokenError::Expired);
        }
        if let (Some(expected_rt), Some(actual_rt)) =
            (&entry.binding.expected_runtime_id, actual_runtime_id)
            && expected_rt != actual_rt
        {
            return Err(StreamTokenError::RuntimeMismatch);
        }

        match entry.consumer.as_ref() {
            Some(StreamConsumer::Core(sender)) if sender.is_closed() => {
                entry.revoked = true;
                entry.consumer = None;
                return Err(StreamTokenError::ConsumerClosed);
            }
            Some(StreamConsumer::Extension) => {
                let registry = self.extension_registry.read().clone();
                if registry.get(&entry.binding.namespace).is_none() {
                    return Err(StreamTokenError::UnsupportedNamespace(
                        entry.binding.namespace.clone(),
                    ));
                }
                entry.consumed_at = Some(now_ms);
                entry.consumer = None;
                return Ok(ConsumedStreamDelivery::Extension {
                    binding: entry.binding.clone(),
                    registry,
                });
            }
            Some(StreamConsumer::Core(_)) => {}
            None => {
                return Err(StreamTokenError::AlreadyConsumed);
            }
        }

        entry.consumed_at = Some(now_ms);
        let Some(StreamConsumer::Core(sender)) = entry.consumer.take() else {
            return Err(StreamTokenError::AlreadyConsumed);
        };
        Ok(ConsumedStreamDelivery::Core {
            binding: entry.binding.clone(),
            sender,
        })
    }

    pub fn revoke_by_hash(&self, token_hash: &str) -> bool {
        let mut guard = self.state.lock();
        let Some(entry) = guard.entries.get_mut(token_hash) else {
            return false;
        };
        if entry.consumed_at.is_some() || entry.revoked {
            return false;
        }
        entry.revoked = true;
        entry.consumer = None;
        true
    }

    pub fn revoke_worker_streams(&self, worker_id: &str) -> usize {
        let mut guard = self.state.lock();
        let mut revoked = 0usize;
        for entry in guard.entries.values_mut() {
            if entry.binding.worker_id == worker_id && entry.consumed_at.is_none() && !entry.revoked
            {
                entry.revoked = true;
                entry.consumer = None;
                revoked += 1;
            }
        }
        revoked
    }

    pub fn sweep_expired(&self, now_ms: i64) -> usize {
        let mut guard = self.state.lock();
        Self::prune_locked(&mut guard.entries, now_ms)
    }

    fn prune_locked(entries: &mut HashMap<String, StreamTokenEntry>, now_ms: i64) -> usize {
        let mut removed = 0usize;
        let tombstone_cutoff = now_ms.saturating_sub(STREAM_TOMBSTONE_RETENTION_MS);
        entries.retain(|_, entry| {
            if entry.consumed_at.is_none()
                && !entry.revoked
                && now_ms >= entry.binding.expires_at_ms
            {
                entry.revoked = true;
                entry.consumer = None;
            }
            let keep = if let Some(consumed_at) = entry.consumed_at {
                consumed_at > tombstone_cutoff
            } else if entry.revoked {
                entry.binding.expires_at_ms > tombstone_cutoff
            } else {
                true
            };
            if !keep {
                removed += 1;
            }
            keep
        });
        removed
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI64, Ordering};

    use async_trait::async_trait;

    use super::*;
    use crate::worker::seams::{
        WorkerExtensionContext, WorkerExtensionHandler, WorkerExtensionStreamInfo,
    };
    use stravia_worker_contract::{ExtEvent, STREAM_NAMESPACE_CORE_TTS};

    struct DummyExtHandler;

    #[async_trait]
    impl WorkerExtensionHandler for DummyExtHandler {
        fn namespace(&self) -> &str {
            "ext.test.v1"
        }

        async fn handle_event(
            &self,
            _ctx: &WorkerExtensionContext,
            _event: ExtEvent,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn handle_stream(
            &self,
            _info: WorkerExtensionStreamInfo,
            _stream: WorkerStream,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn stream_token_single_use_cross_worker_and_expiry_rules() {
        let now = Arc::new(AtomicI64::new(1_000_000));
        let clock = Arc::clone(&now);
        let reg = Arc::new(RwLock::new(
            WorkerExtensionRegistry::new(vec![Arc::new(DummyExtHandler)]).unwrap(),
        ));
        let broker =
            WorkerStreamBroker::new(reg).with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));

        let prepared = broker
            .prepare_core_stream(
                "worker-a",
                Some(RuntimeId::new("rt-1")),
                OpenStreamRequest {
                    stream_id: Some(StreamId::new("s-1")),
                    namespace: STREAM_NAMESPACE_CORE_TTS.to_owned(),
                    task_id: Some(TaskId::new("t-1")),
                    params: None,
                    metadata: None,
                    ttl_ms: Some(30_000),
                },
            )
            .unwrap();
        let raw_token = prepared
            .open_stream
            .stream_path
            .strip_prefix(WORKER_STREAMS_PATH_PREFIX)
            .unwrap()
            .to_owned();
        assert!(raw_token.starts_with("sws_"));

        // Cross-worker attempt must fail without consuming the token.
        assert_eq!(
            broker
                .consume_stream_token(&raw_token, "worker-b", None)
                .err(),
            Some(StreamTokenError::WorkerMismatch)
        );
        // Runtime mismatch must fail.
        assert_eq!(
            broker
                .consume_stream_token(&raw_token, "worker-a", Some(&RuntimeId::new("rt-other")))
                .err(),
            Some(StreamTokenError::RuntimeMismatch)
        );
        // Unknown token -> NotFound.
        assert_eq!(
            broker
                .consume_stream_token("sws_unknown", "worker-a", None)
                .err(),
            Some(StreamTokenError::NotFound)
        );

        // Correct worker consumes token atomically.
        let delivered = broker
            .consume_stream_token(&raw_token, "worker-a", Some(&RuntimeId::new("rt-1")))
            .unwrap();
        assert!(matches!(delivered, ConsumedStreamDelivery::Core { .. }));

        // Immediate replay fails with AlreadyConsumed.
        assert_eq!(
            broker
                .consume_stream_token(&raw_token, "worker-a", Some(&RuntimeId::new("rt-1")))
                .err(),
            Some(StreamTokenError::AlreadyConsumed)
        );

        // Expiry check.
        let ext_issued = broker
            .issue_extension_stream_token(
                "worker-a",
                None,
                OpenStreamRequest {
                    stream_id: None,
                    namespace: "ext.test.v1".to_owned(),
                    task_id: None,
                    params: None,
                    metadata: None,
                    ttl_ms: Some(5_000),
                },
            )
            .unwrap();
        now.fetch_add(5_000, Ordering::SeqCst);
        assert_eq!(
            broker
                .consume_stream_token(ext_issued.token.expose_secret(), "worker-a", None)
                .err(),
            Some(StreamTokenError::Expired)
        );

        // Unregistered namespace fails cleanly.
        assert!(matches!(
            broker.issue_extension_stream_token(
                "worker-a",
                None,
                OpenStreamRequest {
                    stream_id: None,
                    namespace: "ext.missing.v1".to_owned(),
                    task_id: None,
                    params: None,
                    metadata: None,
                    ttl_ms: None,
                },
            ),
            Err(WorkerStreamOpenError::UnsupportedNamespace(_))
        ));
    }
}
