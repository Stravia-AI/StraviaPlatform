//! Operation-scoped ownership of a durable conversation-state lease.
//!
//! The guard keeps the lease alive; it is not itself authority to access state.
//! Every state operation and checkpoint must still be fenced by the lease ID in
//! storage. Dropping the last clone stops renewal and lets the lease expire.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::Mutex;

use stravia_runtime_contract::CancellationToken;
use stravia_runtime_contract::identifier::GenerationChainId;

use super::store::{PluginStorageError, PluginStore};

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// Safe, payload-free classification of the first lease operation failure.
#[derive(Clone, Copy, Debug, thiserror::Error)]
pub(crate) enum AtomicLeaseFailure {
    #[error("plugin or provider changed")]
    Changed,
    #[error("plugin operation is no longer current")]
    StaleOperation,
    #[error("plugin state lineage is unavailable")]
    MissingLineage,
    #[error("plugin state limit exceeded")]
    Limit,
    #[error("plugin storage operation failed")]
    Storage,
}

impl From<&PluginStorageError> for AtomicLeaseFailure {
    fn from(error: &PluginStorageError) -> Self {
        match error {
            PluginStorageError::Changed
            | PluginStorageError::KeyChanged
            | PluginStorageError::VersionConflict => Self::Changed,
            PluginStorageError::StaleOperation => Self::StaleOperation,
            PluginStorageError::MissingLineage => Self::MissingLineage,
            PluginStorageError::Limit => Self::Limit,
            PluginStorageError::Storage => Self::Storage,
        }
    }
}

impl From<AtomicLeaseFailure> for PluginStorageError {
    fn from(failure: AtomicLeaseFailure) -> Self {
        match failure {
            AtomicLeaseFailure::Changed => Self::Changed,
            AtomicLeaseFailure::StaleOperation => Self::StaleOperation,
            AtomicLeaseFailure::MissingLineage => Self::MissingLineage,
            AtomicLeaseFailure::Limit => Self::Limit,
            AtomicLeaseFailure::Storage => Self::Storage,
        }
    }
}

fn record_failure(
    failure: &Mutex<Option<AtomicLeaseFailure>>,
    cancellation: &CancellationToken,
    error: &PluginStorageError,
) {
    let mut saved = failure.lock();
    if saved.is_none() {
        let classified = AtomicLeaseFailure::from(error);
        tracing::warn!(failure = %classified, "atomic state lease failed");
        *saved = Some(classified);
    }
    drop(saved);
    cancellation.cancel();
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PendingModelTurn {
    Register {
        model_turn_id: String,
        provider_id: String,
    },
    Completed(super::store::EffectiveProvider),
}

#[derive(Clone)]
pub(crate) struct AtomicLeaseGuard {
    inner: Arc<AtomicLeaseInner>,
}

struct AtomicLeaseInner {
    store: PluginStore,
    principal: String,
    admission: String,
    lease_id: String,
    parent_checkpoint: Option<String>,
    fork_tainted: AtomicBool,
    fork_released: AtomicBool,
    failure: Arc<Mutex<Option<AtomicLeaseFailure>>>,
    pending_model_turns: Mutex<Vec<PendingModelTurn>>,
    cancellation: CancellationToken,
    heartbeat: tokio::task::JoinHandle<()>,
}

impl std::fmt::Debug for AtomicLeaseGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AtomicLeaseGuard")
            .field("lease_id", &self.inner.lease_id)
            .field("failed", &self.is_failed())
            .finish_non_exhaustive()
    }
}

impl Drop for AtomicLeaseInner {
    fn drop(&mut self) {
        self.heartbeat.abort();
    }
}

impl AtomicLeaseGuard {
    /// Fork only if the principal's history epoch is still the one observed
    /// before admission began. Clear and fork are serialized by the backend.
    pub(crate) async fn fork_at_epoch(
        store: PluginStore,
        principal: String,
        admission_id: impl Into<String>,
        parent_checkpoint_id: Option<&str>,
        epoch: i64,
    ) -> Result<Self, PluginStorageError> {
        let lease_id = GenerationChainId::new().into_string();
        let admission = admission_id.into();
        let forked_parent = store
            .fork_atomic_state_at_epoch(
                &principal,
                &admission,
                parent_checkpoint_id,
                &lease_id,
                epoch,
            )
            .await?;
        Ok(Self::from_established(
            store,
            principal,
            admission,
            lease_id,
            parent_checkpoint_id
                .filter(|_| forked_parent)
                .map(str::to_owned),
        ))
    }

    /// Reopen a lineage only while the captured history epoch remains current.
    pub(crate) async fn acquire_at_epoch(
        store: PluginStore,
        principal: String,
        admission_id: impl Into<String>,
        epoch: i64,
    ) -> Result<Self, PluginStorageError> {
        let lease_id = GenerationChainId::new().into_string();
        let admission = admission_id.into();
        store
            .acquire_atomic_state_lease_at_epoch(&principal, &admission, &lease_id, epoch)
            .await?;
        Ok(Self::from_established(
            store, principal, admission, lease_id, None,
        ))
    }

    /// Wrap an atomic lease whose lineage and lease row were already committed
    /// inside an atomic multi-table transaction.
    pub(crate) fn from_established(
        store: PluginStore,
        principal: String,
        admission: String,
        lease_id: String,
        parent_checkpoint: Option<String>,
    ) -> Self {
        let failure = Arc::new(Mutex::new(None));
        let cancellation = CancellationToken::new();
        let heartbeat_store = store.clone();
        let heartbeat_principal = principal.clone();
        let heartbeat_admission = admission.clone();
        let heartbeat_lease = lease_id.clone();
        let heartbeat_failure = Arc::clone(&failure);
        let heartbeat_cancellation = cancellation.clone();
        let heartbeat = tokio::spawn(async move {
            loop {
                tokio::time::sleep(HEARTBEAT_INTERVAL).await;
                if let Err(error) = heartbeat_store
                    .renew_atomic_state_lease(
                        &heartbeat_principal,
                        &heartbeat_admission,
                        &heartbeat_lease,
                    )
                    .await
                {
                    record_failure(&heartbeat_failure, &heartbeat_cancellation, &error);
                    break;
                }
            }
        });
        Self {
            inner: Arc::new(AtomicLeaseInner {
                store,
                principal,
                admission,
                lease_id,
                parent_checkpoint,
                fork_tainted: AtomicBool::new(false),
                fork_released: AtomicBool::new(false),
                failure,
                pending_model_turns: Mutex::new(Vec::new()),
                cancellation,
                heartbeat,
            }),
        }
    }

    pub(crate) fn lease_id(&self) -> &str {
        &self.inner.lease_id
    }

    pub(crate) fn store(&self) -> &PluginStore {
        &self.inner.store
    }

    pub(crate) fn admission_id(&self) -> &str {
        &self.inner.admission
    }

    pub(crate) fn defer_model_turn(&self, model_turn_id: String, provider_id: String) {
        let mut pending = self.inner.pending_model_turns.lock();
        let entry = PendingModelTurn::Register {
            model_turn_id,
            provider_id,
        };
        if pending.last() != Some(&entry) {
            pending.push(entry);
        }
    }

    /// 结合持久化游标与当前租约内存待刷盘队列，只读投影生效连接与轨迹世代（不触发落盘）。
    pub(crate) fn project_effective_state(
        &self,
        persisted: Option<&super::store::ModelTurnCursor>,
    ) -> (Option<super::store::EffectiveProvider>, u64) {
        let pending = self.inner.pending_model_turns.lock();
        super::store::ModelTurnCursor::project_effective_state(persisted, &pending)
    }

    /// 与延迟登记按顺序写入同一游标；下次派发或 checkpoint 前统一落盘。
    pub(crate) fn complete_model_turn(&self, provider: super::store::EffectiveProvider) {
        self.inner
            .pending_model_turns
            .lock()
            .push(PendingModelTurn::Completed(provider));
    }

    pub(crate) fn take_pending_model_turns(&self) -> Vec<PendingModelTurn> {
        std::mem::take(&mut *self.inner.pending_model_turns.lock())
    }

    pub(crate) fn restore_pending_model_turns(&self, mut turns: Vec<PendingModelTurn>) {
        if turns.is_empty() {
            return;
        }
        let mut pending = self.inner.pending_model_turns.lock();
        turns.append(&mut *pending);
        *pending = turns;
    }

    pub(crate) async fn flush_pending_model_turns(&self) -> Result<(), PluginStorageError> {
        if let Some(failure) = self.failure() {
            return Err(failure.into());
        }
        let turns = self.take_pending_model_turns();
        if turns.is_empty() {
            return Ok(());
        }
        let context = crate::plugin::execution::AtomicConversationContext {
            principal: self.inner.principal.clone(),
            admission_id: self.inner.admission.clone(),
            atomic_lease_id: self.inner.lease_id.clone(),
        };
        if let Err(error) = self
            .inner
            .store
            .register_model_turns_batch(&context, &turns)
            .await
        {
            self.restore_pending_model_turns(turns);
            record_failure(&self.inner.failure, &self.inner.cancellation, &error);
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn record_external_failure(&self, error: &PluginStorageError) {
        record_failure(&self.inner.failure, &self.inner.cancellation, error);
    }

    /// Signals when renewal or checkpointing fails. Link the operation's own
    /// cancellation token with this token to interrupt in-flight work.
    pub(crate) fn cancellation(&self) -> CancellationToken {
        self.inner.cancellation.clone()
    }

    /// The first renewal or checkpoint failure, recorded before cancellation.
    pub(crate) fn failure(&self) -> Option<AtomicLeaseFailure> {
        *self.inner.failure.lock()
    }

    pub(crate) fn is_failed(&self) -> bool {
        self.failure().is_some()
    }

    /// 所有共享此租约的 Model Turn 都必须保留已使用或结果不确定的分支。
    pub(crate) fn mark_fork_tainted(&self) {
        self.inner.fork_tainted.store(true, Ordering::Release);
    }

    pub(crate) fn is_fork_tainted(&self) -> bool {
        self.inner.fork_tainted.load(Ordering::Acquire)
    }

    pub(crate) async fn release_uncommitted_fork(&self) {
        let inner = &self.inner;
        let Some(parent) = &inner.parent_checkpoint else {
            return;
        };
        if self.is_fork_tainted() || inner.fork_released.swap(true, Ordering::AcqRel) {
            return;
        }
        inner.heartbeat.abort();
        if let Err(error) = inner
            .store
            .release_uncommitted_fork(&inner.principal, &inner.admission, parent, &inner.lease_id)
            .await
        {
            tracing::warn!(%error, "failed to release uncommitted atomic fork");
        }
    }

    /// The backend checks the durable lease in the same transaction as the
    /// snapshot, even if the last heartbeat succeeded locally.
    pub(crate) async fn checkpoint(&self, checkpoint_id: &str) -> Result<(), PluginStorageError> {
        self.mark_fork_tainted();
        self.flush_pending_model_turns().await?;
        if let Some(failure) = self.failure() {
            return Err(failure.into());
        }
        let result = self
            .inner
            .store
            .checkpoint_atomic_state(
                &self.inner.principal,
                &self.inner.admission,
                checkpoint_id,
                &self.inner.lease_id,
            )
            .await;
        if let Err(error) = &result {
            record_failure(&self.inner.failure, &self.inner.cancellation, error);
        }
        result
    }
}
