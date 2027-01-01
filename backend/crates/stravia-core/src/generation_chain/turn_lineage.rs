//! Deep lineage, atomic-lease admission, native compaction resolution, and
//! History Boundary projection for a Model Turn.
use std::collections::BTreeMap;
use std::sync::Arc;

use stravia_credential_protection::store::MappingStore;
use stravia_runtime_contract::model_turn::ModelTurnError;
use stravia_runtime_contract::protocol::ir::{AiRequest, CanonicalPrefixView, canonical};
use stravia_runtime_contract::{CancellationToken, Principal};

use crate::compaction::{Compaction, CompactionError, CompactionTarget, ResolvedCompaction};
use crate::plugin::PluginStore;
use crate::plugin::atomic_lease::{AtomicLeaseFailure, AtomicLeaseGuard};
use crate::plugin::execution::{AtomicConversationContext, ModelTurnRegistration};
use crate::router::GenerationParentTarget;
use crate::storage::PromptAdmissionStore;

use super::window::{
    history_boundary_candidate, project_history_boundaries, project_history_boundaries_with_prefix,
    source_history_proof_with_prefix,
};
use super::{
    GenerationChain, GenerationChainWrite, HistoryBoundaryCandidate, LogicalTurn,
    PreparedCompactionInput, SourceHistoryProof, UserPromptMetadata, VirtualWindow,
    apply_provider_reasoning,
};

/// Trusted coordinates into the exact canonical request, expressed as item gaps.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct HistoryBoundaryMap {
    pub(super) version: u32,
    pub(super) window_id: String,
    pub(super) coverage: String,
    pub(super) boundaries: Vec<HistoryBoundary>,
    pub(super) current_boundary_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct HistoryBoundary {
    pub(super) id: String,
    pub(super) item_index: usize,
}

impl HistoryBoundaryMap {
    /// Project original item gaps through a stable deletion of canonical items.
    fn remove_items(&mut self, removed: &[usize]) {
        for boundary in &mut self.boundaries {
            boundary.item_index -= removed.partition_point(|index| *index < boundary.item_index);
        }
    }

    /// A continuation exposes only its current boundary; full replay retains all.
    fn retain_suffix(&mut self, start: usize) {
        let current_boundary_id = &self.current_boundary_id;
        self.boundaries
            .retain(|boundary| &boundary.id == current_boundary_id);
        for boundary in &mut self.boundaries {
            // 原生续接已持有省略的前缀，前缀内的边界投影为后缀起点。
            boundary.item_index = boundary.item_index.saturating_sub(start);
        }
        if !self
            .boundaries
            .iter()
            .any(|boundary| boundary.id == self.current_boundary_id)
        {
            self.coverage = "incomplete".into();
        }
    }

    fn valid_for(&self, item_count: usize) -> bool {
        self.boundaries
            .iter()
            .all(|boundary| boundary.item_index <= item_count)
            && self
                .boundaries
                .windows(2)
                .all(|pair| pair[0].item_index <= pair[1].item_index)
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum TurnLineageError {
    #[error("{0}")]
    AtomicStateUnavailable(String),
    #[error(transparent)]
    Compaction(#[from] CompactionError),
    #[error("Native compaction state is not compatible with this Target binding")]
    CompactionTargetMismatch,
    #[error("{0}")]
    HistoryBoundaryUnavailable(String),
}

impl TurnLineageError {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::AtomicStateUnavailable(_) => "atomic_state_unavailable",
            Self::Compaction(error) => error.code(),
            Self::CompactionTargetMismatch => "compaction_target_mismatch",
            Self::HistoryBoundaryUnavailable(_) => "history_boundary_unavailable",
        }
    }

    pub(crate) fn into_model_turn_error(self) -> ModelTurnError {
        let code = self.code();
        ModelTurnError::new(code, self.to_string())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClientConversation {
    pub(crate) id: String,
    pub(crate) created_at_ms: i64,
}

#[derive(Clone)]
struct AtomicAdmission {
    context: AtomicConversationContext,
    lease: AtomicLeaseGuard,
}

#[derive(Clone, Debug)]
struct UserPromptFacts {
    user_prompt_index: u64,
    user_turn_index: Option<u64>,
    dialogue_prompt_index: Option<u64>,
    user_prompt_id: String,
    user_prompt_created_at_ms: i64,
}

#[derive(Clone)]
struct BoundaryProvenance {
    /// Source before hooks (or updated post-hook when hooks rewrote history).
    source: Arc<AiRequest>,
    /// Hook 可改写证明来源；最终持久化仍按原始 writer 的 marker 恢复。
    writer_source: Arc<AiRequest>,
    /// Marker 展开可将多个来源边界折叠到同一个 gap；Hook 改写后仍需原来的归属。
    writer_gap: usize,
    marker_projection: crate::history_marker::MarkerProjection,
    /// Proven source-gap to request-gap projection.
    gaps: Vec<usize>,
    /// Resolved Generation Chain parent, used only to recover legacy proofs.
    parent_id: Option<String>,
    exposed_tools: Vec<String>,
    /// Host-owned source proof; never reconstructed from guest metadata.
    candidate: HistoryBoundaryCandidate,
}

impl BoundaryProvenance {
    /// 隐藏轮的执行输入已展开 Marker，但同一次准入内的前轮证明绑定的是 writer。
    /// 先分别验证当前执行边界与持久化前缀，再把已验证的旧边界映回执行输入。
    fn project_writer_history(
        &self,
        retained: &[HistoryBoundaryCandidate],
    ) -> Option<HistoryBoundaryMap> {
        if Arc::ptr_eq(&self.source, &self.writer_source) {
            return None;
        }
        project_history_boundaries(&self.source, &self.candidate, &[])?;
        let current = usize::try_from(self.candidate.source_item_gap).ok()?;
        let (writer, gap, gaps) = self.marker_projection.writer_history(
            Arc::clone(&self.source),
            &self.writer_source,
            current,
            self.writer_gap,
        )?;
        let candidate = self.candidate.at_projected_gap(&writer, gap)?;
        let mut map = project_history_boundaries(&writer, &candidate, retained)?;
        for entry in &mut map.boundaries {
            entry.item_index = if entry.id == candidate.id {
                current
            } else {
                *gaps.get(entry.item_index)?
            };
        }
        Some(map)
    }
}

#[derive(Clone)]
struct SealedBoundaryProvenance {
    provenance: BoundaryProvenance,
    /// 持久化视图取自脱敏前的执行输入，不能复用发给 Provider 的副本。
    effective_source: Arc<AiRequest>,
}

#[derive(Clone)]
enum CompactionState {
    Unresolved,
    Resolved(Option<Arc<ResolvedCompaction>>),
}

enum EpochFence<'a> {
    Expected {
        epoch: i64,
        mismatch_message: &'a str,
    },
    CaptureConfirmed {
        mismatch_message: &'a str,
    },
}

/// Epoch-fenced atomic lease admission shared by all standalone fork paths.
async fn fork_lease_at_epoch(
    admissions: Option<&dyn PromptAdmissionStore>,
    plugin_store: &PluginStore,
    principal: &Principal,
    admission_id: String,
    parent_checkpoint_id: Option<&str>,
    epoch_fence: EpochFence<'_>,
    cancellation: &CancellationToken,
) -> Result<AtomicAdmission, TurnLineageError> {
    let memory_guard = match admissions.and_then(|store| store.memory_history_lock()) {
        Some(lock) => Some(lock.read_owned().await),
        None => None,
    };
    let epoch = match (epoch_fence, admissions) {
        (
            EpochFence::Expected {
                epoch: expected,
                mismatch_message,
            },
            Some(store),
        ) => {
            let current = store
                .history_epoch()
                .await
                .map_err(|error| TurnLineageError::AtomicStateUnavailable(error.to_string()))?;
            if current != expected {
                return Err(TurnLineageError::AtomicStateUnavailable(
                    mismatch_message.to_owned(),
                ));
            }
            expected
        }
        (
            EpochFence::Expected {
                epoch: expected, ..
            },
            None,
        ) => expected,
        (EpochFence::CaptureConfirmed { mismatch_message }, Some(store)) => {
            let captured = store
                .history_epoch()
                .await
                .map_err(|error| TurnLineageError::AtomicStateUnavailable(error.to_string()))?;
            let confirmed = store
                .history_epoch()
                .await
                .map_err(|error| TurnLineageError::AtomicStateUnavailable(error.to_string()))?;
            if confirmed != captured {
                return Err(TurnLineageError::AtomicStateUnavailable(
                    mismatch_message.to_owned(),
                ));
            }
            captured
        }
        (EpochFence::CaptureConfirmed { .. }, None) => {
            return Err(TurnLineageError::AtomicStateUnavailable(
                "history epoch unavailable".into(),
            ));
        }
    };
    let principal_key = principal.continuation_key();
    let lease = AtomicLeaseGuard::fork_at_epoch(
        plugin_store.clone(),
        principal_key.clone(),
        admission_id.clone(),
        parent_checkpoint_id,
        epoch,
    )
    .await
    .map_err(|error| TurnLineageError::AtomicStateUnavailable(error.to_string()))?;
    drop(memory_guard);
    cancellation.cancel_with(&lease.cancellation());
    let context = AtomicConversationContext {
        principal: principal_key,
        admission_id,
        atomic_lease_id: lease.lease_id().to_owned(),
    };
    Ok(AtomicAdmission { context, lease })
}

/// Model-Turn-scoped lineage, atomic lease, parent Target, and History Boundary provenance.
#[derive(Clone)]
pub(crate) struct TurnLineage {
    atomic: Option<AtomicAdmission>,
    logical_turn: Option<LogicalTurn>,
    virtual_window: Option<VirtualWindow>,
    user_prompt: Option<UserPromptFacts>,
    client_conversation: Option<ClientConversation>,
    generation_root_id: Option<String>,
    generation_parent_target: GenerationParentTarget,
    compaction_source_generation_id: Option<String>,
    compaction: CompactionState,
    boundary: Option<BoundaryProvenance>,
    prefix_view: Option<stravia_runtime_contract::protocol::ir::CanonicalPrefixView>,
}

impl TurnLineage {
    fn from_write_core(
        principal: &Principal,
        write: Option<&GenerationChainWrite>,
        compaction_source_generation_id: Option<String>,
        boundary: Option<BoundaryProvenance>,
        prefix_view: Option<stravia_runtime_contract::protocol::ir::CanonicalPrefixView>,
    ) -> Self {
        let atomic = write.and_then(|write| {
            Some(AtomicAdmission {
                context: write.atomic_conversation_context()?,
                lease: write.atomic_lease()?,
            })
        });
        let metadata = write.and_then(GenerationChainWrite::user_prompt_metadata);
        let virtual_window = write
            .and_then(GenerationChainWrite::virtual_window)
            .or_else(|| {
                metadata
                    .as_ref()
                    .and_then(|meta| meta.context_window_id.zip(meta.context_window_index))
                    .map(|(id, index)| VirtualWindow { id, index })
            });
        let client_conversation = write
            .and_then(GenerationChainWrite::client_conversation)
            .map(|(id, created_at_ms)| ClientConversation {
                id: id.to_owned(),
                created_at_ms,
            })
            .or_else(|| {
                metadata.as_ref().map(|meta| ClientConversation {
                    id: meta.client_conversation_id.clone(),
                    created_at_ms: meta.client_conversation_created_at_ms,
                })
            });
        let user_prompt = metadata.map(|meta| UserPromptFacts {
            user_prompt_index: meta.user_prompt_index,
            user_turn_index: meta.user_turn_index,
            dialogue_prompt_index: meta.dialogue_prompt_index,
            user_prompt_id: meta.user_prompt_id,
            user_prompt_created_at_ms: meta.user_prompt_created_at_ms,
        });
        Self {
            atomic,
            logical_turn: write.and_then(GenerationChainWrite::logical_turn),
            virtual_window,
            user_prompt,
            client_conversation,
            generation_root_id: write.map(|write| write.root_id().to_owned()),
            generation_parent_target: write.map_or_else(
                || GenerationParentTarget::absent(principal),
                GenerationChainWrite::parent_target,
            ),
            compaction_source_generation_id,
            compaction: CompactionState::Unresolved,
            boundary,
            prefix_view,
        }
    }

    /// Initial `Inference Run` leg built from `GenerationChainWrite` + resolved marker gaps.
    pub(crate) fn for_generation(
        principal: &Principal,
        write: Option<&GenerationChainWrite>,
        compaction_source_generation_id: Option<String>,
        history_boundary_gaps: Vec<usize>,
    ) -> Self {
        let boundary = write.and_then(|write| {
            let source = write.request_snapshot();
            Some(BoundaryProvenance {
                source: Arc::clone(&source),
                writer_source: source,
                writer_gap: write.history_delta_start?,
                marker_projection: Default::default(),
                gaps: history_boundary_gaps,
                parent_id: write.parent_id().map(str::to_owned),
                exposed_tools: Vec::new(),
                candidate: write.history_boundary_candidate()?,
            })
        });
        let prefix_view = write.and_then(|write| write.effective_prefix_view().cloned());
        Self::from_write_core(
            principal,
            write,
            compaction_source_generation_id,
            boundary,
            prefix_view,
        )
    }

    /// Followup leg after platform tool execution on an existing `GenerationChainWrite`.
    pub(crate) fn for_followup(
        principal: &Principal,
        write: Option<&GenerationChainWrite>,
        request: &Arc<AiRequest>,
        history_boundary_gap: usize,
        compaction_source_generation_id: Option<String>,
    ) -> Self {
        let boundary = write.and_then(|write| {
            let atomic = write.atomic_conversation_context()?;
            let window = write.virtual_window()?;
            let candidate = history_boundary_candidate(
                &atomic.admission_id,
                window,
                request,
                history_boundary_gap,
            )?;
            Some(BoundaryProvenance {
                source: Arc::clone(request),
                writer_source: write.request_snapshot(),
                // 隐藏轮次仅追加在已投影的输入之后。
                writer_gap: write.request().items.len(),
                marker_projection: Default::default(),
                gaps: (0..=request.items.len()).collect(),
                parent_id: write.parent_id().map(str::to_owned),
                exposed_tools: Vec::new(),
                candidate,
            })
        });
        // Followup 请求已追加平台工具结果，与首轮 `admission_input` 必然失配，
        // 不再持有无用的首轮 `prefix_view` 强引用。
        Self::from_write_core(
            principal,
            write,
            compaction_source_generation_id,
            boundary,
            None,
        )
    }

    /// Absorbs `HistoryBoundaryInput::after_hook`: projects the candidate across
    /// `gaps` after a `Hook` rewrite, clearing only boundary provenance if the
    /// rewrite cannot be projected while preserving lease and lineage identity.
    pub(crate) fn after_hook(
        &mut self,
        request: &Arc<AiRequest>,
        outcome: &crate::hook::RequestHookOutcome,
        markers: &mut crate::history_marker::MarkerProjection,
    ) {
        if !outcome.preserves_history() {
            markers.project_gaps(|span| outcome.project_marker_span(span));
        }
        let Some(mut boundary) = self.boundary.take() else {
            return;
        };
        boundary.marker_projection = markers.clone();
        if outcome.preserves_history() {
            self.boundary = Some(boundary);
            return;
        }
        let prefix = CanonicalPrefixView::for_request(self.prefix_view.as_ref(), request);
        let projected = usize::try_from(boundary.candidate.source_item_gap)
            .ok()
            .and_then(|index| boundary.gaps.get(index).copied())
            .and_then(|gap| outcome.project_boundary(&boundary.candidate, request, gap, &prefix));
        self.prefix_view = Some(prefix);
        if let Some(candidate) = projected {
            self.boundary = Some(BoundaryProvenance {
                source: Arc::clone(request),
                gaps: (0..=request.items.len()).collect(),
                candidate,
                ..boundary
            });
        }
    }

    pub(crate) fn set_exposed_tools(&mut self, exposed_tools: Vec<String>) {
        if let Some(boundary) = &mut self.boundary {
            boundary.exposed_tools = exposed_tools;
        }
    }

    /// 独立压缩准入：沿用已验证的来源与差量位置，按 Marker 展开后的 gap 投影边界。
    /// 无法证明差量位置时保留未知状态，不向供应商伪造完整历史边界。
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn for_compaction(
        admissions: &dyn PromptAdmissionStore,
        plugin_store: &PluginStore,
        principal: &Principal,
        cancellation: &CancellationToken,
        history_epoch: i64,
        prepared: &PreparedCompactionInput,
        history_boundary_gaps: Vec<usize>,
        marker_projection: crate::history_marker::MarkerProjection,
        parent_checkpoint_id: Option<&str>,
        compaction_source_generation_id: Option<String>,
        generation_root_id: Option<String>,
        parent_target: GenerationParentTarget,
    ) -> Result<Self, TurnLineageError> {
        let admission_id =
            stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
        let prompt_uuid = uuid::Uuid::new_v4();
        let created_at_ms = chrono::Utc::now().timestamp_millis();
        let atomic = fork_lease_at_epoch(
            Some(admissions),
            plugin_store,
            principal,
            admission_id,
            parent_checkpoint_id,
            EpochFence::Expected {
                epoch: history_epoch,
                mismatch_message: "History changed during compaction admission",
            },
            cancellation,
        )
        .await?;

        let metadata = prepared.user_prompt_metadata_for_admission(prompt_uuid, created_at_ms);
        let logical_turn = prepared.logical_turn_for_admission(prompt_uuid, created_at_ms);
        let window = prepared.source_window_for_admission(uuid::Uuid::new_v4());
        let virtual_window = Some(window);
        let (id, created_at_ms) =
            prepared.client_conversation_for_admission(prompt_uuid, created_at_ms);
        let client_conversation = Some(ClientConversation { id, created_at_ms });
        let boundary = prepared.history_delta_start.and_then(|gap| {
            Some(BoundaryProvenance {
                source: Arc::clone(&prepared.request),
                writer_source: Arc::clone(&prepared.request),
                writer_gap: gap,
                marker_projection,
                gaps: history_boundary_gaps,
                parent_id: prepared.parent_id.clone(),
                exposed_tools: Vec::new(),
                candidate: history_boundary_candidate(
                    &atomic.context.admission_id,
                    window,
                    &prepared.request,
                    gap,
                )?,
            })
        });
        let user_prompt = metadata.map(|meta| UserPromptFacts {
            user_prompt_index: meta.user_prompt_index,
            user_turn_index: meta.user_turn_index,
            dialogue_prompt_index: meta.dialogue_prompt_index,
            user_prompt_id: meta.user_prompt_id,
            user_prompt_created_at_ms: meta.user_prompt_created_at_ms,
        });

        Ok(Self {
            atomic: Some(atomic),
            logical_turn,
            virtual_window,
            user_prompt,
            client_conversation,
            generation_root_id,
            generation_parent_target: parent_target,
            compaction_source_generation_id,
            compaction: CompactionState::Unresolved,
            boundary,
            prefix_view: None,
        })
    }

    /// Independent capability route (`model_turn/capability.rs`, Search / MediaImage).
    /// Allocates an epoch-fenced atomic lease when `context.atomic_state` is absent,
    /// links `context.cancellation`, and populates missing `logical_turn_*` / `context_window_*`
    /// metadata keys.
    pub(crate) async fn bind_capability_context(
        admissions: &dyn PromptAdmissionStore,
        plugin_store: &PluginStore,
        principal: &Principal,
        context: &mut crate::plugin::execution::VendorCallContext,
    ) -> anyhow::Result<Option<AtomicLeaseGuard>> {
        let guard = if context.atomic_state.is_none() {
            let admission_id =
                stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
            let atomic = fork_lease_at_epoch(
                Some(admissions),
                plugin_store,
                principal,
                admission_id,
                None,
                EpochFence::CaptureConfirmed {
                    mismatch_message: "history changed during capability admission",
                },
                &context.cancellation,
            )
            .await?;
            context.atomic_state = Some(atomic.context);
            Some(atomic.lease)
        } else {
            None
        };
        context
            .metadata
            .entry("logical_turn_id".into())
            .or_insert_with(|| serde_json::Value::String(uuid::Uuid::new_v4().to_string()));
        context
            .metadata
            .entry("logical_turn_started_at_ms".into())
            .or_insert_with(|| serde_json::Value::from(chrono::Utc::now().timestamp_millis()));
        context
            .metadata
            .entry("context_window_id".into())
            .or_insert_with(|| serde_json::Value::String(uuid::Uuid::new_v4().to_string()));
        context
            .metadata
            .entry("context_window_index".into())
            .or_insert_with(|| serde_json::Value::from(0));
        Ok(guard)
    }

    /// Ensures the Model Turn has an atomic admission before `ModelTurnTerminal`
    /// starts. Independent callers (`None`, or a `GenerationChain`-absent lineage)
    /// resolve compaction once and fork an epoch-fenced lease; half-populated
    /// identity without a lease is rejected.
    pub(crate) async fn admit_for_execution(
        lineage: Option<Self>,
        admissions: &dyn PromptAdmissionStore,
        plugin_store: &PluginStore,
        compaction: &Compaction,
        principal: &Principal,
        request: &Arc<AiRequest>,
        cancellation: &CancellationToken,
    ) -> Result<Self, TurnLineageError> {
        if let Some(lineage) = lineage {
            if lineage.atomic.is_some() {
                lineage.link_cancellation(cancellation);
                return Ok(lineage);
            }
            if lineage.virtual_window.is_some()
                || lineage.logical_turn.is_some()
                || lineage.client_conversation.is_some()
                || lineage.boundary.is_some()
            {
                return Err(TurnLineageError::AtomicStateUnavailable(
                    "Model Turn identity lacks an admission".into(),
                ));
            }
            return Self::admit_independent_into(
                Some(lineage),
                admissions,
                plugin_store,
                compaction,
                principal,
                request,
                cancellation,
            )
            .await;
        }
        Self::admit_independent_into(
            None,
            admissions,
            plugin_store,
            compaction,
            principal,
            request,
            cancellation,
        )
        .await
    }

    async fn admit_independent_into(
        existing: Option<Self>,
        admissions: &dyn PromptAdmissionStore,
        plugin_store: &PluginStore,
        compaction: &Compaction,
        principal: &Principal,
        request: &Arc<AiRequest>,
        cancellation: &CancellationToken,
    ) -> Result<Self, TurnLineageError> {
        let memory_guard = match admissions.memory_history_lock() {
            Some(lock) => Some(lock.read_owned().await),
            None => None,
        };
        let epoch = admissions
            .history_epoch()
            .await
            .map_err(|error| TurnLineageError::AtomicStateUnavailable(error.to_string()))?;
        let resolved = compaction
            .resolve(principal, &request.items)
            .await?
            .map(Arc::new);
        let admission_id =
            stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
        let prompt_uuid = uuid::Uuid::new_v4();
        let principal_key = principal.continuation_key();
        let lease = AtomicLeaseGuard::fork_at_epoch(
            plugin_store.clone(),
            principal_key.clone(),
            admission_id.clone(),
            resolved
                .as_deref()
                .and_then(|source| source.atomic_checkpoint_id.as_deref()),
            epoch,
        )
        .await
        .map_err(|error| TurnLineageError::AtomicStateUnavailable(error.to_string()))?;
        drop(memory_guard);
        cancellation.cancel_with(&lease.cancellation());
        let atomic = AtomicAdmission {
            context: AtomicConversationContext {
                principal: principal_key,
                admission_id,
                atomic_lease_id: lease.lease_id().to_owned(),
            },
            lease,
        };
        let created_at_ms = chrono::Utc::now().timestamp_millis();
        let logical_turn = LogicalTurn {
            id: prompt_uuid,
            created_at_ms,
        };
        let virtual_window = VirtualWindow::root();
        let client_conversation = ClientConversation {
            id: prompt_uuid.to_string(),
            created_at_ms,
        };
        let mut lineage = existing.unwrap_or_else(|| Self {
            atomic: None,
            logical_turn: None,
            virtual_window: None,
            user_prompt: None,
            client_conversation: None,
            generation_root_id: None,
            generation_parent_target: GenerationParentTarget::absent(principal),
            compaction_source_generation_id: None,
            compaction: CompactionState::Unresolved,
            boundary: None,
            prefix_view: None,
        });
        lineage.atomic = Some(atomic);
        lineage.logical_turn = Some(logical_turn);
        lineage.virtual_window = Some(virtual_window);
        lineage
            .client_conversation
            .get_or_insert(client_conversation);
        lineage.compaction = CompactionState::Resolved(resolved);
        // 独立执行没有父历史，整个请求是本次准入的差量；同样提供真实根边界。
        let source = Arc::clone(request);
        lineage.boundary = Some(BoundaryProvenance {
            candidate: history_boundary_candidate(
                &lineage
                    .atomic
                    .as_ref()
                    .expect("independent admission")
                    .context
                    .admission_id,
                virtual_window,
                request,
                0,
            )
            .expect("root boundary at gap zero"),
            source: Arc::clone(&source),
            writer_source: source,
            writer_gap: 0,
            marker_projection: Default::default(),
            gaps: (0..=request.items.len()).collect(),
            parent_id: None,
            exposed_tools: Vec::new(),
        });
        Ok(lineage)
    }

    /// Captures pre-redaction `effective_source`, `SourceHistoryProof`, incoming
    /// compaction states, and resolves native compaction **at most once**, BEFORE
    /// running `protect` to mutate `request` in place.
    pub(crate) async fn seal_before_redaction<F, T, E>(
        self,
        request: &mut Arc<AiRequest>,
        compaction: &Compaction,
        principal: &Principal,
        protect: F,
    ) -> Result<(SealedTurnLineage, T), ModelTurnError>
    where
        F: AsyncFnOnce(&mut Arc<AiRequest>) -> Result<T, E>,
        E: Into<ModelTurnError>,
    {
        // 标记展开、附件水合或 Hook 均可能替换执行快照；脱敏前固定本次证明。
        let prefix = CanonicalPrefixView::for_request(self.prefix_view.as_ref(), request);
        let source_history = source_history_proof_with_prefix(request, Some(&prefix));
        let incoming_states = request
            .items
            .iter()
            .filter_map(canonical::native_compaction_item)
            .collect::<Vec<_>>();
        let resolved_compaction = match self.compaction {
            CompactionState::Resolved(resolved) => resolved,
            CompactionState::Unresolved => compaction
                .resolve(principal, &request.items)
                .await
                .map_err(|error| TurnLineageError::Compaction(error).into_model_turn_error())?
                .map(Arc::new),
        };
        let boundary = self.boundary.map(|provenance| SealedBoundaryProvenance {
            provenance,
            effective_source: Arc::clone(request),
        });
        let protected = protect(request).await.map_err(Into::into)?;
        let sealed = SealedTurnLineage {
            atomic: self.atomic,
            logical_turn: self.logical_turn,
            virtual_window: self.virtual_window,
            user_prompt: self.user_prompt,
            client_conversation: self.client_conversation,
            generation_root_id: self.generation_root_id,
            generation_parent_target: self.generation_parent_target,
            compaction_source_generation_id: self.compaction_source_generation_id,
            resolved_compaction,
            source_history,
            incoming_states,
            boundary,
            prefix_view: Some(prefix),
        };
        Ok((sealed, protected))
    }

    pub(crate) fn link_cancellation(&self, cancellation: &CancellationToken) {
        if let Some(atomic) = &self.atomic {
            cancellation.cancel_with(&atomic.lease.cancellation());
        }
    }

    pub(crate) fn atomic_lease(&self) -> Option<&AtomicLeaseGuard> {
        self.atomic.as_ref().map(|atomic| &atomic.lease)
    }

    #[cfg(test)]
    pub(crate) fn user_prompt_index(&self) -> Option<u64> {
        self.user_prompt
            .as_ref()
            .map(|facts| facts.user_prompt_index)
    }

    #[cfg(test)]
    pub(crate) fn user_turn_index(&self) -> Option<u64> {
        self.user_prompt
            .as_ref()
            .and_then(|facts| facts.user_turn_index)
    }

    #[cfg(test)]
    pub(crate) fn dialogue_prompt_index(&self) -> Option<u64> {
        self.user_prompt
            .as_ref()
            .and_then(|facts| facts.dialogue_prompt_index)
    }

    #[cfg(test)]
    pub(crate) fn user_prompt_id(&self) -> Option<&str> {
        self.user_prompt
            .as_ref()
            .map(|facts| facts.user_prompt_id.as_str())
    }

    #[cfg(test)]
    pub(crate) fn user_prompt_created_at_ms(&self) -> Option<i64> {
        self.user_prompt
            .as_ref()
            .map(|facts| facts.user_prompt_created_at_ms)
    }

    #[cfg(test)]
    pub(crate) fn virtual_window(&self) -> Option<VirtualWindow> {
        self.virtual_window
    }

    pub(crate) fn logical_turn(&self) -> Option<LogicalTurn> {
        self.logical_turn
    }

    #[cfg(test)]
    pub(crate) fn client_conversation(&self) -> Option<&ClientConversation> {
        self.client_conversation.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn history_boundary_candidate(&self) -> Option<&HistoryBoundaryCandidate> {
        self.boundary.as_ref().map(|boundary| &boundary.candidate)
    }

    #[cfg(test)]
    pub(crate) fn boundary_observation(
        &self,
    ) -> Option<(&HistoryBoundaryCandidate, &Arc<AiRequest>, &[usize])> {
        self.boundary.as_ref().map(|boundary| {
            (
                &boundary.candidate,
                &boundary.source,
                boundary.gaps.as_slice(),
            )
        })
    }
}

/// Configuration for admitting one `Agent Runner` loop's shared lineage.
pub(crate) struct AgentRunLineageConfig<'a> {
    pub(crate) principal: &'a Principal,
    pub(crate) admission_id: String,
    pub(crate) logical_turn_id: uuid::Uuid,
    pub(crate) created_at_ms: i64,
    pub(crate) generation_root_id: String,
    pub(crate) parent_checkpoint_id: Option<String>,
    pub(crate) history_epoch: Option<i64>,
    pub(crate) virtual_window: Option<VirtualWindow>,
    pub(crate) user_prompt_index: u64,
    pub(crate) user_turn_index: Option<u64>,
    pub(crate) user_prompt_id: String,
    pub(crate) client_conversation: Option<ClientConversation>,
}

/// Long-lived lineage held across all Model Turns in a single `Agent Runner` loop.
pub(crate) struct AgentRunLineage {
    principal: Principal,
    admission_id: String,
    atomic: Option<AtomicAdmission>,
    logical_turn: LogicalTurn,
    virtual_window: Option<VirtualWindow>,
    user_prompt: UserPromptFacts,
    client_conversation: Option<ClientConversation>,
    generation_root_id: String,
}

impl AgentRunLineage {
    /// Allocates one shared atomic lease (when `atomic_state_store` is configured)
    /// under the history-epoch fence and links `cancellation` to it.
    pub(crate) async fn admit(
        admissions: Option<&dyn PromptAdmissionStore>,
        atomic_state_store: Option<&PluginStore>,
        config: AgentRunLineageConfig<'_>,
        cancellation: &CancellationToken,
    ) -> Result<Self, TurnLineageError> {
        let atomic = if let Some(store) = atomic_state_store {
            let expected_epoch = config.history_epoch.ok_or_else(|| {
                TurnLineageError::AtomicStateUnavailable("Agent history epoch unavailable".into())
            })?;
            Some(
                fork_lease_at_epoch(
                    admissions,
                    store,
                    config.principal,
                    config.admission_id.clone(),
                    config.parent_checkpoint_id.as_deref(),
                    EpochFence::Expected {
                        epoch: expected_epoch,
                        mismatch_message: "Agent history was cleared",
                    },
                    cancellation,
                )
                .await?,
            )
        } else {
            None
        };
        Ok(Self {
            principal: config.principal.clone(),
            admission_id: config.admission_id,
            atomic,
            logical_turn: LogicalTurn {
                id: config.logical_turn_id,
                created_at_ms: config.created_at_ms,
            },
            virtual_window: config.virtual_window,
            user_prompt: UserPromptFacts {
                user_prompt_index: config.user_prompt_index,
                user_turn_index: config.user_turn_index,
                dialogue_prompt_index: Some(config.user_prompt_index),
                user_prompt_id: config.user_prompt_id,
                user_prompt_created_at_ms: config.created_at_ms,
            },
            client_conversation: config.client_conversation,
            generation_root_id: config.generation_root_id,
        })
    }

    pub(crate) fn advance_user_turn(&mut self, user_turn_index: Option<u64>) {
        self.user_prompt.user_turn_index = user_turn_index;
    }

    /// Mints a per-Model-Turn `TurnLineage` sharing the run's atomic lease and
    /// capturing this turn's normalized `source_request` and optional `input_gap`.
    pub(crate) fn next_model_turn(
        &self,
        source_request: &Arc<AiRequest>,
        input_gap: Option<usize>,
    ) -> TurnLineage {
        let boundary = input_gap.and_then(|gap| {
            let window = self.virtual_window?;
            let candidate =
                history_boundary_candidate(&self.admission_id, window, source_request, gap)?;
            Some(BoundaryProvenance {
                source: Arc::clone(source_request),
                writer_source: Arc::clone(source_request),
                writer_gap: gap,
                marker_projection: Default::default(),
                gaps: (0..=source_request.items.len()).collect(),
                parent_id: None,
                exposed_tools: Vec::new(),
                candidate,
            })
        });
        TurnLineage {
            atomic: self.atomic.clone(),
            logical_turn: Some(self.logical_turn),
            virtual_window: self.virtual_window,
            user_prompt: Some(self.user_prompt.clone()),
            client_conversation: self.client_conversation.clone(),
            generation_root_id: Some(self.generation_root_id.clone()),
            generation_parent_target: GenerationParentTarget::absent(&self.principal),
            compaction_source_generation_id: None,
            compaction: CompactionState::Unresolved,
            boundary,
            prefix_view: None,
        }
    }

    pub(crate) async fn checkpoint(&self) -> Result<Option<String>, TurnLineageError> {
        let Some(atomic) = &self.atomic else {
            return Ok(None);
        };
        let checkpoint =
            stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
        atomic
            .lease
            .checkpoint(&checkpoint)
            .await
            .map_err(|error| TurnLineageError::AtomicStateUnavailable(error.to_string()))?;
        Ok(Some(checkpoint))
    }

    pub(crate) fn lease_failure(&self) -> Option<AtomicLeaseFailure> {
        self.atomic
            .as_ref()
            .and_then(|atomic| atomic.lease.failure())
    }
}

/// Pre-redaction lineage facts supplied to `register_compaction_stream`.
pub(crate) struct CompactionStreamFacts {
    pub(crate) source_generation_id: Option<String>,
    pub(crate) source_record_ids: Vec<String>,
    pub(crate) atomic_lease: Option<AtomicLeaseGuard>,
    pub(crate) user_prompt_metadata: Option<UserPromptMetadata>,
    pub(crate) source_window: Option<VirtualWindow>,
    pub(crate) logical_turn: Option<LogicalTurn>,
    pub(crate) source_history: SourceHistoryProof,
    pub(crate) incoming_states: Vec<serde_json::Value>,
}

/// Pre-redaction sealed lineage with single-flight `ResolvedCompaction`, shared
/// across all Target failover attempts of a `Model Turn`.
#[derive(Clone)]
pub(crate) struct SealedTurnLineage {
    atomic: Option<AtomicAdmission>,
    logical_turn: Option<LogicalTurn>,
    virtual_window: Option<VirtualWindow>,
    user_prompt: Option<UserPromptFacts>,
    client_conversation: Option<ClientConversation>,
    generation_root_id: Option<String>,
    generation_parent_target: GenerationParentTarget,
    compaction_source_generation_id: Option<String>,
    resolved_compaction: Option<Arc<ResolvedCompaction>>,
    source_history: SourceHistoryProof,
    incoming_states: Vec<serde_json::Value>,
    boundary: Option<SealedBoundaryProvenance>,
    prefix_view: Option<stravia_runtime_contract::protocol::ir::CanonicalPrefixView>,
}

impl SealedTurnLineage {
    pub(crate) fn prefix_view(
        &self,
    ) -> Option<&stravia_runtime_contract::protocol::ir::CanonicalPrefixView> {
        self.prefix_view.as_ref()
    }
    pub(crate) fn atomic_conversation(&self) -> Option<&AtomicConversationContext> {
        self.atomic.as_ref().map(|atomic| &atomic.context)
    }

    pub(crate) fn atomic_lease(&self) -> Option<&AtomicLeaseGuard> {
        self.atomic.as_ref().map(|atomic| &atomic.lease)
    }

    pub(crate) fn model_turn_registration(
        &self,
        model_turn_id: String,
    ) -> Option<Arc<ModelTurnRegistration>> {
        self.atomic.as_ref().map(|atomic| {
            Arc::new(
                ModelTurnRegistration::new(model_turn_id, atomic.context.clone())
                    .with_atomic_lease(Some(atomic.lease.clone())),
            )
        })
    }

    pub(crate) fn generation_parent_target(&self) -> &GenerationParentTarget {
        &self.generation_parent_target
    }

    pub(crate) fn generation_root_id(&self) -> Option<&str> {
        self.generation_root_id.as_deref()
    }

    pub(crate) fn client_conversation(&self) -> Option<&ClientConversation> {
        self.client_conversation.as_ref()
    }

    pub(crate) fn user_prompt_metadata(&self) -> Option<UserPromptMetadata> {
        let facts = self.user_prompt.as_ref()?;
        let conversation = self.client_conversation.as_ref()?;
        Some(UserPromptMetadata {
            user_prompt_index: facts.user_prompt_index,
            user_turn_index: facts.user_turn_index,
            dialogue_prompt_index: facts.dialogue_prompt_index,
            context_window_id: self.virtual_window.map(|window| window.id),
            context_window_index: self.virtual_window.map(|window| window.index),
            user_prompt_id: facts.user_prompt_id.clone(),
            user_prompt_created_at_ms: facts.user_prompt_created_at_ms,
            client_conversation_id: conversation.id.clone(),
            client_conversation_created_at_ms: conversation.created_at_ms,
        })
    }

    pub(crate) fn compaction_stream_facts(&self) -> CompactionStreamFacts {
        CompactionStreamFacts {
            source_generation_id: self.compaction_source_generation_id.clone(),
            source_record_ids: self
                .resolved_compaction
                .as_deref()
                .map(|source| source.record_ids.clone())
                .unwrap_or_default(),
            atomic_lease: self.atomic_lease().cloned(),
            user_prompt_metadata: self.user_prompt_metadata(),
            source_window: self.virtual_window,
            logical_turn: self.logical_turn,
            source_history: self.source_history,
            incoming_states: self.incoming_states.clone(),
        }
    }

    /// Pure in-memory check against the already-resolved compaction (zero DB queries).
    pub(crate) fn verify_compaction_target(
        &self,
        binding: &CompactionTarget,
    ) -> Result<(), TurnLineageError> {
        if let Some(resolved) = self.resolved_compaction.as_deref()
            && resolved.target != *binding
        {
            return Err(TurnLineageError::CompactionTargetMismatch);
        }
        Ok(())
    }

    /// Writes all lineage-owned vendor metadata keys plus `"session_affinity"`
    /// (preferring `client_conversation_id`, falling back to `generation_root_id`).
    /// Transport-specific keys remain in `model_turn/live.rs`.
    pub(crate) fn project_vendor_metadata(
        &self,
        metadata: &mut BTreeMap<String, serde_json::Value>,
        principal: &Principal,
        target_key: &str,
    ) {
        if let Some(facts) = &self.user_prompt {
            if facts.user_prompt_index > 0 {
                metadata.insert(
                    "user_prompt_index".into(),
                    serde_json::Value::from(facts.user_prompt_index),
                );
            }
            if let Some(index) = facts.user_turn_index.filter(|index| *index > 0) {
                metadata.insert("user_turn_index".into(), serde_json::Value::from(index));
            }
            if let Some(index) = facts.dialogue_prompt_index {
                metadata.insert(
                    "dialogue_prompt_index".into(),
                    serde_json::Value::from(index),
                );
            }
            metadata.insert(
                "user_prompt_id".into(),
                serde_json::Value::String(facts.user_prompt_id.clone()),
            );
            metadata.insert(
                "user_prompt_created_at_ms".into(),
                serde_json::Value::from(facts.user_prompt_created_at_ms),
            );
        }
        if let Some(window) = self.virtual_window {
            metadata.insert(
                "context_window_id".into(),
                serde_json::Value::String(window.id.to_string()),
            );
            metadata.insert(
                "context_window_index".into(),
                serde_json::Value::from(window.index),
            );
        }
        if let Some(turn) = self.logical_turn {
            metadata.insert(
                "logical_turn_id".into(),
                serde_json::Value::String(turn.id.to_string()),
            );
            metadata.insert(
                "logical_turn_started_at_ms".into(),
                serde_json::Value::from(turn.created_at_ms),
            );
        }
        if let Some(conversation) = &self.client_conversation {
            metadata.insert(
                "client_conversation_id".into(),
                serde_json::Value::String(conversation.id.clone()),
            );
            metadata.insert(
                "client_conversation_created_at_ms".into(),
                serde_json::Value::from(conversation.created_at_ms),
            );
        }
        // 上游会话亲和键优先由跨压缩稳定的 client_conversation_id 派生，缺省时再回退
        // generation_root_id，不取客户端自报的 session：同一对话各轮与压缩共享同一键，
        // 上游据此把前缀缓存留在同一节点。与传输复用键分开；两者均按主体与 Target 隔离。
        if let Some(stable_key) = self
            .client_conversation
            .as_ref()
            .map(|conversation| conversation.id.as_str())
            .or(self.generation_root_id.as_deref())
        {
            metadata.insert(
                "session_affinity".into(),
                serde_json::Value::String(crate::model_turn::generation_session_affinity(
                    principal, target_key, stable_key,
                )),
            );
        }
    }

    /// Per-Target boundary projection and persisted candidate rebase.
    /// MUST be called AFTER `Thinking Level Map` updates `provider_request.reasoning`
    /// and BEFORE thinking-replay item removal or `Target Continuation` prefix trimming.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn prepare_attempt_boundaries(
        &self,
        plugin_store: &PluginStore,
        generation_chains: &GenerationChain,
        redaction_mappings: &dyn MappingStore,
        principal: &Principal,
        supplier_id: &str,
        provider_id: &str,
        provider_request: &AiRequest,
    ) -> Result<AttemptBoundaries, TurnLineageError> {
        let Some(sealed_boundary) = &self.boundary else {
            return Ok(AttemptBoundaries::empty());
        };
        let boundary = &sealed_boundary.provenance;
        let candidate = &boundary.candidate;

        let map = if let Some(atomic) = self.atomic.as_ref() {
            let retained = plugin_store
                .history_boundary_candidates(
                    supplier_id,
                    provider_id,
                    &atomic.context.principal,
                    &atomic.context.admission_id.to_string(),
                    &atomic.context.atomic_lease_id.to_string(),
                )
                .await
                .map_err(|error| TurnLineageError::HistoryBoundaryUnavailable(error.to_string()))?;

            if boundary.gaps.len() == boundary.source.items.len() + 1
                && boundary
                    .gaps
                    .iter()
                    .all(|gap| *gap <= provider_request.items.len())
                && boundary.gaps.windows(2).all(|pair| pair[0] <= pair[1])
            {
                let source_prefix = self
                    .prefix_view()
                    .filter(|view| view.matches_request(&boundary.source));
                let mut projected = project_history_boundaries_with_prefix(
                    &boundary.source,
                    candidate,
                    &retained,
                    source_prefix,
                );
                if projected.is_none() && !retained.is_empty() {
                    projected = boundary.project_writer_history(&retained);
                }
                if projected.is_none()
                    && !retained.is_empty()
                    && let Some(parent_id) = boundary.parent_id.as_deref()
                    && let Some(recovered) = generation_chains
                        .recover_legacy_history_boundaries(
                            principal,
                            parent_id,
                            &boundary.source,
                            &retained,
                            redaction_mappings,
                        )
                        .await
                {
                    projected = project_history_boundaries_with_prefix(
                        &boundary.source,
                        candidate,
                        &recovered,
                        source_prefix,
                    );
                }
                if projected.is_none() && !retained.is_empty() {
                    return Err(TurnLineageError::HistoryBoundaryUnavailable(
                        "Retained history boundary proof cannot be verified against the generation ancestry"
                            .into(),
                    ));
                }
                projected
                    .filter(|map| map.valid_for(boundary.source.items.len()))
                    .map(|mut map| {
                        for entry in &mut map.boundaries {
                            entry.item_index = boundary.gaps[entry.item_index];
                        }
                        map
                    })
                    .filter(|map| {
                        map.valid_for(provider_request.items.len())
                            && map.current_boundary_id == candidate.id
                            && map.window_id == candidate.window_id.to_string()
                    })
            } else {
                None
            }
        } else {
            None
        };

        let persisted_candidate = if let Some(map) = map.as_ref() {
            let current_id = candidate.id.to_string();
            let rebased = map
                .boundaries
                .iter()
                .find(|entry| entry.id == current_id)
                .and_then(|entry| {
                    let (full, gap) = boundary.marker_projection.client_shaped_request_with_boundary(
                        Arc::clone(&sealed_boundary.effective_source),
                        &boundary.writer_source,
                        entry.item_index,
                        boundary.writer_gap,
                    )?;
                    let tools_change = full.tools.as_ref().is_some_and(|tools| {
                        tools.iter().any(|tool| {
                            boundary
                                .exposed_tools
                                .iter()
                                .any(|name| name == &tool.name)
                        })
                    });
                    let reasoning_changes = full.reasoning.level != provider_request.reasoning.level
                        || full.reasoning.target_control != provider_request.reasoning.target_control;
                    let full_prefix = self.prefix_view().filter(|view| view.matches_request(&full));
                    if !tools_change && !reasoning_changes {
                        return candidate.at_projected_gap_with_controls_with_prefix(&full, gap, &full, full_prefix);
                    }
                    // Control fingerprints do not include history. Copy only the
                    // persisted control fields, never the potentially large items.
                    let mut controls = AiRequest::new(full.model.clone(), Vec::new());
                    controls.instructions.clone_from(&full.instructions);
                    controls.generation.clone_from(&full.generation);
                    controls.tools.clone_from(&full.tools);
                    controls.tool_choice.clone_from(&full.tool_choice);
                    controls.parallel_tool_calls = full.parallel_tool_calls;
                    controls.reasoning.clone_from(&full.reasoning);
                    controls.response_format.clone_from(&full.response_format);
                    controls.parameters.clone_from(&full.parameters);
                    if tools_change {
                        crate::hook::InferenceRun::restore_tool_controls(
                            &mut controls,
                            &boundary.writer_source,
                            |name| boundary.exposed_tools.iter().any(|exposed| exposed == name),
                        );
                    }
                    let mut controls = Arc::new(controls);
                    apply_provider_reasoning(&mut controls, &provider_request.reasoning);
                    candidate.at_projected_gap_with_controls_with_prefix(&full, gap, &controls, full_prefix)
                })
                .ok_or_else(|| {
                    TurnLineageError::HistoryBoundaryUnavailable(
                        "The current history boundary cannot be projected into the persisted writer view"
                            .into(),
                    )
                })?;
            Some(rebased)
        } else {
            Some(candidate.clone())
        };

        Ok(AttemptBoundaries {
            current: map,
            fallback: None,
            persisted_candidate,
        })
    }
}

/// Per-Target projected boundaries and rebased persisted candidate.
#[derive(Clone)]
pub(crate) struct AttemptBoundaries {
    current: Option<HistoryBoundaryMap>,
    fallback: Option<HistoryBoundaryMap>,
    persisted_candidate: Option<HistoryBoundaryCandidate>,
}

impl AttemptBoundaries {
    pub(crate) fn empty() -> Self {
        Self {
            current: None,
            fallback: None,
            persisted_candidate: None,
        }
    }

    pub(crate) fn has_map(&self) -> bool {
        self.current.is_some()
    }

    /// Adjust active boundary indices after thinking-replay removes canonical items.
    pub(crate) fn record_removed_items(&mut self, removed: &[usize]) {
        if let Some(map) = &mut self.current {
            map.remove_items(removed);
        }
    }

    /// Snapshot the full pre-continuation map into `fallback` and project the
    /// active map onto the `Target Continuation` suffix.
    pub(crate) fn trim_continuation_prefix(
        &mut self,
        full_items_len: usize,
        suffix_items_len: usize,
    ) {
        self.fallback = self.current.clone();
        if let Some(map) = &mut self.current {
            if let Some(start) = full_items_len.checked_sub(suffix_items_len) {
                map.retain_suffix(start);
            } else {
                self.current = None;
            }
        }
    }

    /// Restore the pre-continuation full map when upstream rejects continuation
    /// or triggers protected-reasoning recovery.
    pub(crate) fn restore_continuation_fallback(&mut self) {
        self.current = self.fallback.take();
    }

    /// Writes `"history_boundaries"` into `context.metadata` and binds
    /// `context.history_boundary_candidate`.
    pub(crate) fn apply_to_vendor_context(
        &self,
        context: &mut crate::plugin::execution::VendorCallContext,
    ) {
        if let Some(map) = &self.current {
            context.metadata.insert(
                "history_boundaries".into(),
                serde_json::to_value(map).expect("history boundary map is serializable"),
            );
        }
        context.history_boundary_candidate = self.persisted_candidate.clone();
    }

    #[cfg(test)]
    pub(crate) fn from_test_entries(
        window_id: &str,
        current_boundary_id: &str,
        entries: &[(&str, usize)],
    ) -> Self {
        Self {
            current: Some(HistoryBoundaryMap {
                version: 1,
                window_id: window_id.into(),
                coverage: "complete".into(),
                boundaries: entries
                    .iter()
                    .map(|(id, item_index)| HistoryBoundary {
                        id: (*id).into(),
                        item_index: *item_index,
                    })
                    .collect(),
                current_boundary_id: current_boundary_id.into(),
            }),
            fallback: None,
            persisted_candidate: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn persisted_candidate(&self) -> Option<&HistoryBoundaryCandidate> {
        self.persisted_candidate.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn active_entries(&self) -> Option<Vec<(String, usize)>> {
        self.current.as_ref().map(|map| {
            map.boundaries
                .iter()
                .map(|entry| (entry.id.clone(), entry.item_index))
                .collect()
        })
    }

    #[cfg(test)]
    pub(crate) fn active_coverage(&self) -> Option<&str> {
        self.current.as_ref().map(|map| map.coverage.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::traits::Storage;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use stravia_credential_protection::store::SqlMappingStore;
    use stravia_runtime_contract::protocol::ir::{AiItem, Role, ToolSpec};
    use stravia_runtime_contract::thinking::ThinkingLevel;

    async fn test_sqlite_pool() -> sqlx::SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::migrations::migrate_sqlite(&pool, None)
            .await
            .unwrap();
        pool
    }

    fn user_item(text: &str) -> AiItem {
        let mut item = AiItem::output_text(text);
        item.role = Role::User;
        item
    }

    #[tokio::test]
    async fn hidden_round_verifies_retained_writer_prefix_before_mapping_missing_markers() {
        let principal = Principal::new("hidden-round");
        let store = crate::history_marker::SqlHistoryMarkerStore::sqlite(test_sqlite_pool().await);
        let window = VirtualWindow::root();
        let writer = Arc::new(AiRequest::new(
            "model",
            vec![
                user_item("question"),
                AiItem::reasoning(
                    vec![],
                    vec![],
                    Some("<!--sh:abcdefghijklmnopqrstuvwxyzab-->".into()),
                ),
                AiItem::output_text("answer"),
                user_item("continue"),
            ],
        ));
        let mut model = writer.as_ref().clone();
        let (_, projection) =
            crate::history_marker::MarkerProjection::resolve(&store, &principal, &mut model)
                .await
                .unwrap();
        let mut retained = history_boundary_candidate("admission", window, &writer, 3).unwrap();
        let mut hidden = [
            AiItem::output_text("hidden call"),
            AiItem::output_text("hidden result"),
        ];
        crate::history_marker::mark_current_run_projected(&mut hidden);
        model.items.extend(hidden);
        let candidate = history_boundary_candidate("admission", window, &model, 4).unwrap();
        let boundary = BoundaryProvenance {
            writer_gap: writer.items.len(),
            writer_source: writer,
            marker_projection: projection,
            gaps: (0..=model.items.len()).collect(),
            source: Arc::new(model),
            candidate,
            parent_id: None,
            exposed_tools: vec![],
        };
        let map = boundary
            .project_writer_history(std::slice::from_ref(&retained))
            .unwrap();
        assert_eq!(map.boundaries[0].item_index, 2);
        assert_eq!(map.boundaries[1].item_index, 4);
        retained.source_prefix_hash[0] ^= 1;
        assert!(boundary.project_writer_history(&[retained]).is_none());
    }

    #[test]
    fn boundary_map_remove_items_preserves_distinct_ids_at_collapsed_gap() {
        let mut boundaries = AttemptBoundaries {
            current: Some(HistoryBoundaryMap {
                version: 1,
                window_id: "window".into(),
                coverage: "complete".into(),
                boundaries: [("before", 1), ("after", 2), ("end", 3)]
                    .into_iter()
                    .map(|(id, item_index)| HistoryBoundary {
                        id: id.into(),
                        item_index,
                    })
                    .collect(),
                current_boundary_id: "end".into(),
            }),
            fallback: None,
            persisted_candidate: None,
        };
        boundaries.record_removed_items(&[1]);
        assert_eq!(
            boundaries.active_entries(),
            Some(vec![
                ("before".into(), 1),
                ("after".into(), 1),
                ("end".into(), 2),
            ])
        );
    }

    #[test]
    fn continuation_prefix_trim_and_fallback_restore_preserve_full_boundaries() {
        let mut boundaries = AttemptBoundaries {
            current: Some(HistoryBoundaryMap {
                version: 1,
                window_id: "window".into(),
                coverage: "complete".into(),
                boundaries: [("first", 1), ("at_split", 2), ("current", 4)]
                    .into_iter()
                    .map(|(id, item_index)| HistoryBoundary {
                        id: id.into(),
                        item_index,
                    })
                    .collect(),
                current_boundary_id: "current".into(),
            }),
            fallback: None,
            persisted_candidate: None,
        };

        for (full_len, suffix_len, expected_index) in [(4, 2, 2), (4, 0, 0)] {
            let mut copy = boundaries.clone();
            copy.trim_continuation_prefix(full_len, suffix_len);
            assert_eq!(
                copy.active_entries(),
                Some(vec![("current".into(), expected_index)])
            );
            assert_eq!(copy.active_coverage(), Some("complete"));
            copy.restore_continuation_fallback();
            assert_eq!(
                copy.active_entries(),
                Some(vec![
                    ("first".into(), 1),
                    ("at_split".into(), 2),
                    ("current".into(), 4),
                ])
            );
        }

        // Prefix longer than full length clears current while keeping fallback recoverable.
        boundaries.trim_continuation_prefix(4, 5);
        assert!(!boundaries.has_map());
        boundaries.restore_continuation_fallback();
        assert_eq!(
            boundaries.active_entries(),
            Some(vec![
                ("first".into(), 1),
                ("at_split".into(), 2),
                ("current".into(), 4),
            ])
        );
    }

    #[test]
    fn stage_reasoning_change_preserves_boundary_identity_at_unchanged_gap() {
        let source = Arc::new(AiRequest::new("model", vec![AiItem::output_text("answer")]));
        let window = VirtualWindow::root();
        let original = history_boundary_candidate(
            stravia_runtime_contract::identifier::GenerationChainId::new().into_string(),
            window,
            &source,
            1,
        )
        .unwrap();
        let mut reasoning = source.reasoning.clone();
        reasoning.level = Some(ThinkingLevel::High);
        let mut effective = Arc::clone(&source);
        apply_provider_reasoning(&mut effective, &reasoning);
        assert_eq!(effective.items.len(), source.items.len());
        assert!(project_history_boundaries(&effective, &original, &[]).is_none());
        let projected = original.at_projected_gap(&effective, 1).unwrap();
        let map = project_history_boundaries(&effective, &projected, &[]).unwrap();
        assert_eq!(map.current_boundary_id, original.id.to_string());
        assert_eq!(map.window_id, original.window_id.to_string());
        assert_eq!(map.boundaries[0].item_index, 1);
        assert_eq!(projected.source_admission_id, original.source_admission_id);
    }

    #[tokio::test]
    async fn seal_before_redaction_captures_pre_redaction_source_and_rebases_controls() {
        let principal = Principal::new("key-lineage-test");
        let storage = crate::storage::MemoryStorage::new(Vec::new(), Vec::new(), Vec::new());
        let pool = test_sqlite_pool().await;
        let compaction = Compaction::sqlite(pool.clone());
        let chain = crate::generation_chain::test_chain().await;
        let mappings = SqlMappingStore::sqlite(pool);
        let plugin_store = storage.vendor_plugins().clone();
        plugin_store
            .install(
                &crate::plugin::store::InstalledPlugin {
                    vendor_id: "supplier-1".into(),
                    version: "test".into(),
                    source: "local".into(),
                    descriptor: "{}".into(),
                    component: bytes::Bytes::new(),
                    digest: "test".into(),
                    revision: 1,
                    data_epoch: 1,
                    installed_at: 1,
                    origin: None,
                },
                None,
                &[],
            )
            .await
            .expect("plugin installed");
        let provider = storage
            .providers()
            .create(crate::db::models::CreateProviderRecord {
                name: "provider-1".into(),
                vendor: Some("supplier-1".into()),
                protocol: "openai-compatible".into(),
                base_url: "http://127.0.0.1:9".into(),
                preset_key: None,
                channel: Some("default".into()),
                models_source: None,
                static_models: None,
                api_key: String::new(),
                adapter_credentials: "{}".into(),
                vendor_options: "{}".into(),
                auth_mode: "apikey".into(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            })
            .await
            .expect("provider created");
        let admissions = storage.prompt_admissions();
        let cancellation = CancellationToken::new();

        let admission_id =
            stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
        let window = VirtualWindow::root();
        let original_request = Arc::new(AiRequest::new(
            "route-1",
            vec![user_item("secret=sk-test-12345"), AiItem::output_text("ok")],
        ));
        let run_lineage = AgentRunLineage::admit(
            Some(admissions.as_ref()),
            Some(&plugin_store),
            AgentRunLineageConfig {
                principal: &principal,
                admission_id: admission_id.clone(),
                logical_turn_id: uuid::Uuid::new_v4(),
                created_at_ms: 1_000,
                generation_root_id: "root-lineage".into(),
                parent_checkpoint_id: None,
                history_epoch: Some(admissions.history_epoch().await.unwrap()),
                virtual_window: Some(window),
                user_prompt_index: 1,
                user_turn_index: Some(1),
                user_prompt_id: admission_id.to_string(),
                client_conversation: Some(ClientConversation {
                    id: "conv-1".into(),
                    created_at_ms: 1_000,
                }),
            },
            &cancellation,
        )
        .await
        .expect("agent lineage admitted");

        let mut turn_lineage = run_lineage.next_model_turn(&original_request, Some(1));
        turn_lineage.set_exposed_tools(vec!["stravia__hidden_tool".into()]);

        let mut effective_request = Arc::clone(&original_request);
        Arc::make_mut(&mut effective_request)
            .meta
            .system_blocks
            .insert("project".into(), (0, "transient".into()));
        Arc::make_mut(&mut effective_request).tools = Some(vec![ToolSpec {
            name: "stravia__hidden_tool".into(),
            description: None,
            parameters: serde_json::json!({"type": "object"}),
            strict: None,
            defer_loading: None,
        }]);

        let admitted = TurnLineage::admit_for_execution(
            Some(turn_lineage),
            admissions.as_ref(),
            &plugin_store,
            &compaction,
            &principal,
            &effective_request,
            &cancellation,
        )
        .await
        .expect("admitted");

        let protect_calls = Arc::new(AtomicUsize::new(0));
        let pre_redaction = Arc::clone(&effective_request);
        let protect_calls_clone = Arc::clone(&protect_calls);
        let (sealed, ()) = admitted
            .seal_before_redaction(
                &mut effective_request,
                &compaction,
                &principal,
                async |req| {
                    protect_calls_clone.fetch_add(1, Ordering::Relaxed);
                    // Simulate in-place redaction replacing the secret text.
                    Arc::make_mut(req).items[0] = user_item("secret=<REDACTED>");
                    Ok::<_, ModelTurnError>(())
                },
            )
            .await
            .expect("sealed");
        assert_eq!(protect_calls.load(Ordering::Relaxed), 1);
        let prefix = sealed.prefix_view().unwrap();
        assert!(prefix.matches_request(&pre_redaction));
        assert!(!prefix.matches_request(&effective_request));
        assert!(!prefix.matches_request(&original_request));
        assert_eq!(
            sealed.source_history,
            super::super::window::source_history_proof(&pre_redaction)
        );

        // Provider request has redacted text + target-resolved reasoning level.
        let mut provider_request = Arc::clone(&effective_request);
        Arc::make_mut(&mut provider_request).reasoning.level = Some(ThinkingLevel::High);

        let boundaries = sealed
            .prepare_attempt_boundaries(
                &plugin_store,
                &chain,
                &mappings,
                &principal,
                "supplier-1",
                &provider.id,
                &provider_request,
            )
            .await
            .expect("boundaries projected and rebased");

        // Persisted candidate MUST match the PRE-REDACTION request stripped of exposed_tools
        // and updated with target-resolved reasoning.
        let persisted = boundaries
            .persisted_candidate()
            .expect("persisted candidate");
        let mut expected_controls = AiRequest::new("route-1", Vec::new());
        expected_controls.reasoning.level = Some(ThinkingLevel::High);
        let expected_hash = canonical::history_request_controls_hash(&expected_controls);
        assert_eq!(persisted.source_controls_hash, expected_hash);

        let (expected_prefix_hash, _) =
            canonical::history_context_hash_with_count(&original_request.items[..1]);
        assert_eq!(persisted.source_prefix_hash, expected_prefix_hash);

        // Vendor metadata projection emits all lineage keys and session_affinity.
        let mut metadata = BTreeMap::new();
        sealed.project_vendor_metadata(&mut metadata, &principal, "provider-1:model-1");
        assert_eq!(
            metadata.get("user_prompt_index"),
            Some(&serde_json::json!(1))
        );
        assert_eq!(metadata.get("user_turn_index"), Some(&serde_json::json!(1)));
        assert_eq!(
            metadata.get("context_window_id"),
            Some(&serde_json::json!(window.id.to_string()))
        );
        assert_eq!(
            metadata.get("client_conversation_id"),
            Some(&serde_json::json!("conv-1"))
        );
        assert!(metadata.contains_key("session_affinity"));
    }

    #[tokio::test]
    async fn admit_for_execution_rejects_unleased_identity_and_admits_independent_none() {
        let principal = Principal::new("key-independent");
        let storage = crate::storage::MemoryStorage::new(Vec::new(), Vec::new(), Vec::new());
        let pool = test_sqlite_pool().await;
        let compaction = Compaction::sqlite(pool);
        let plugin_store = storage.vendor_plugins().clone();
        let admissions = storage.prompt_admissions();
        let request = Arc::new(AiRequest::new("route-1", vec![user_item("hi")]));
        let cancellation = CancellationToken::new();

        // Independent `None` path allocates lease + root window + logical turn + client conversation.
        let admitted = TurnLineage::admit_for_execution(
            None,
            admissions.as_ref(),
            &plugin_store,
            &compaction,
            &principal,
            &request,
            &cancellation,
        )
        .await
        .expect("independent admission");
        assert!(admitted.atomic_lease().is_some());
        let logical_turn = admitted.logical_turn().expect("independent logical turn");
        assert!(admitted.virtual_window().is_some());
        let conversation = admitted
            .client_conversation()
            .expect("independent client conversation");
        assert_eq!(conversation.id, logical_turn.id.to_string());
        assert_eq!(conversation.created_at_ms, logical_turn.created_at_ms);

        let mut sealed_request = Arc::clone(&request);
        let (sealed, ()) = admitted
            .seal_before_redaction(&mut sealed_request, &compaction, &principal, async |_| {
                Ok::<_, ModelTurnError>(())
            })
            .await
            .expect("independent seal");
        assert!(sealed.user_prompt_metadata().is_none());
        let mut metadata = BTreeMap::new();
        sealed.project_vendor_metadata(&mut metadata, &principal, "provider-1:model-1");
        assert_eq!(
            metadata.get("client_conversation_id"),
            Some(&serde_json::json!(logical_turn.id.to_string()))
        );
        assert_eq!(
            metadata.get("client_conversation_created_at_ms"),
            Some(&serde_json::json!(logical_turn.created_at_ms))
        );
        assert!(metadata.contains_key("context_window_id"));
        assert!(metadata.contains_key("logical_turn_id"));
        assert!(metadata.contains_key("session_affinity"));

        // Unleased lineage carrying only client_conversation must also be rejected.
        let unleased_conversation_only = TurnLineage {
            atomic: None,
            logical_turn: None,
            virtual_window: None,
            user_prompt: None,
            client_conversation: Some(ClientConversation {
                id: "conv-unleased".into(),
                created_at_ms: 10,
            }),
            generation_root_id: None,
            generation_parent_target: GenerationParentTarget::absent(&principal),
            compaction_source_generation_id: None,
            compaction: CompactionState::Unresolved,
            boundary: None,
            prefix_view: None,
        };
        let err = TurnLineage::admit_for_execution(
            Some(unleased_conversation_only),
            admissions.as_ref(),
            &plugin_store,
            &compaction,
            &principal,
            &request,
            &cancellation,
        )
        .await
        .err()
        .expect("unleased client_conversation rejected");
        assert_eq!(err.code(), "atomic_state_unavailable");

        // Agent lineage created without an atomic store (unit-test mode) must be rejected by LiveModelTurnExecutor.
        let unleased_run = AgentRunLineage::admit(
            None,
            None,
            AgentRunLineageConfig {
                principal: &principal,
                admission_id: stravia_runtime_contract::identifier::GenerationChainId::new()
                    .into_string(),
                logical_turn_id: uuid::Uuid::new_v4(),
                created_at_ms: 10,
                generation_root_id: "root".into(),
                parent_checkpoint_id: None,
                history_epoch: None,
                virtual_window: Some(VirtualWindow::root()),
                user_prompt_index: 1,
                user_turn_index: Some(1),
                user_prompt_id: "p1".into(),
                client_conversation: None,
            },
            &cancellation,
        )
        .await
        .expect("unleased agent run");
        let unleased_turn = unleased_run.next_model_turn(&request, Some(1));
        let err = TurnLineage::admit_for_execution(
            Some(unleased_turn),
            admissions.as_ref(),
            &plugin_store,
            &compaction,
            &principal,
            &request,
            &cancellation,
        )
        .await
        .err()
        .expect("unleased identity rejected");
        assert_eq!(err.code(), "atomic_state_unavailable");
    }

    #[tokio::test]
    async fn for_compaction_projects_history_boundaries_for_codex_lite_history() {
        let principal = Principal::new("key-compact-boundaries");
        let pool = test_sqlite_pool().await;
        let storage = crate::storage::SqliteStorage::from_pool(pool.clone());
        let compaction = Compaction::sqlite(pool.clone());
        let chain = GenerationChain::from_turn_chain(
            Arc::new(crate::turn_chain::SqlTurnChainStore::sqlite(
                pool.clone(),
                crate::history_retention::HistoryRetention::for_tests(),
            )),
            None,
            crate::runtime_cache::RuntimeCache::local(16 * 1024 * 1024),
            crate::history_retention::HistoryRetention::for_tests(),
        )
        .with_prompt_admissions(storage.prompt_admissions())
        .with_atomic_state(storage.vendor_plugins().clone());
        let plugin_store = storage.vendor_plugins().clone();
        let admissions = storage.prompt_admissions();
        let mappings = SqlMappingStore::sqlite(pool);

        plugin_store
            .install(
                &crate::plugin::store::InstalledPlugin {
                    vendor_id: "openai-codex".into(),
                    version: "test".into(),
                    source: "local".into(),
                    descriptor: "{}".into(),
                    component: bytes::Bytes::new(),
                    digest: "test".into(),
                    revision: 1,
                    data_epoch: 1,
                    installed_at: 1,
                    origin: None,
                },
                None,
                &[],
            )
            .await
            .expect("install test vendor");
        let provider = storage
            .providers()
            .create(crate::db::models::CreateProviderRecord {
                name: "Codex".into(),
                vendor: Some("openai-codex".into()),
                protocol: "open-responses".into(),
                base_url: "http://127.0.0.1:9".into(),
                preset_key: None,
                channel: Some("default".into()),
                models_source: None,
                static_models: None,
                api_key: String::new(),
                adapter_credentials: "{}".into(),
                vendor_options: "{}".into(),
                auth_mode: "apikey".into(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            })
            .await
            .expect("create test provider");

        // 模拟一条包含历史消息与 trailing compaction_trigger 的独立压缩请求。
        let compact_request = Arc::new(AiRequest::new(
            "gpt-6.2-sol",
            vec![
                user_item("inspect the repository"),
                AiItem {
                    role: stravia_runtime_contract::protocol::ir::Role::User,
                    content: stravia_runtime_contract::protocol::ir::MessageContent::Blocks(vec![
                        stravia_runtime_contract::protocol::ir::ContentBlock::CompactionTrigger {},
                    ]),
                    tool_calls: None,
                    tool_call_id: None,
                    meta: None,
                },
            ],
        ));
        let history_epoch = admissions.history_epoch().await.expect("history epoch");
        for case in 0..5 {
            let inherited = matches!(case, 1 | 2 | 4);
            let cancellation = CancellationToken::new();
            let mut compact_request = Arc::clone(&compact_request);
            let mut expected_gap = if inherited {
                let mut source_request =
                    AiRequest::new("gpt-6.2-sol", vec![user_item("inspect the repository")]);
                if case == 2 {
                    let mut control =
                        AiItem::output_text("Use the current compaction instructions");
                    control.role = Role::Developer;
                    source_request.items.insert(0, control);
                }
                let mut source = chain
                    .begin(principal.clone(), source_request)
                    .await
                    .expect("begin parent");
                source.admit_user_prompt().await.expect("admit parent");
                let mut response = stravia_runtime_contract::protocol::ir::AiResponse::new(
                    "parent",
                    "gpt-6.2-sol",
                );
                response
                    .items
                    .push(AiItem::output_text("inspection completed"));
                assert!(source.stage(
                    &mut response,
                    &super::super::GenerationSource::Hook {
                        protocol:
                            stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24,
                    },
                    None
                ));
                source.persist().await.expect("persist delivered parent");
                Arc::make_mut(&mut compact_request)
                    .items
                    .insert(1, response.items[0].clone());
                2
            } else {
                0
            };
            if matches!(case, 2..=4) {
                let mut control = AiItem::output_text("Use the current compaction instructions");
                control.role = Role::Developer;
                let items = &mut Arc::make_mut(&mut compact_request).items;
                if case == 4 {
                    items.insert(items.len() - 1, control);
                } else {
                    items.insert(0, control);
                    if inherited {
                        expected_gap += 1;
                    }
                }
            }
            let prepared = chain
                .prepare_compaction(principal.clone(), Arc::clone(&compact_request))
                .await
                .expect("prepare compaction");
            assert_eq!(
                prepared.parent_id.is_some(),
                inherited,
                "case {case}: source ancestry"
            );

            let lineage = TurnLineage::for_compaction(
                admissions.as_ref(),
                &plugin_store,
                &principal,
                &cancellation,
                history_epoch,
                &prepared,
                (0..=prepared.request.items.len()).collect(),
                Default::default(),
                prepared.atomic_parent_checkpoint_id.as_deref(),
                prepared.parent_id.clone(),
                prepared.root_id.clone(),
                prepared.parent_target.clone(),
            )
            .await
            .expect("for_compaction lineage");

            let mut sealed_request = Arc::clone(&prepared.request);
            let (sealed, ()) = lineage
                .seal_before_redaction(&mut sealed_request, &compaction, &principal, async |_| {
                    Ok::<_, ModelTurnError>(())
                })
                .await
                .expect("seal compaction lineage");

            let boundaries = sealed
                .prepare_attempt_boundaries(
                    &plugin_store,
                    &chain,
                    &mappings,
                    &principal,
                    "openai-codex",
                    &provider.id,
                    &sealed_request,
                )
                .await
                .expect("prepare compaction attempt boundaries");

            let mut metadata = BTreeMap::new();
            sealed.project_vendor_metadata(&mut metadata, &principal, "provider-codex:gpt-6.2-sol");
            let mut context = crate::plugin::execution::VendorCallContext::new(
                cancellation.clone(),
                stravia_runtime_contract::Deadline::never(),
            );
            context.metadata = metadata;
            boundaries.apply_to_vendor_context(&mut context);

            let raw = context.metadata.get("history_boundaries").expect(
                "standalone compaction must supply history_boundaries for Codex lite_history",
            );
            assert_eq!(raw["version"], 1);
            assert_eq!(raw["coverage"], "complete");
            assert_eq!(raw["window_id"], context.metadata["context_window_id"]);
            assert!(
                raw["boundaries"]
                    .as_array()
                    .is_some_and(|entries| !entries.is_empty()),
                "history_boundaries must contain at least current_boundary_id"
            );
            let current = raw["boundaries"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["id"] == raw["current_boundary_id"])
                .unwrap();
            assert_eq!(
                current["item_index"], expected_gap,
                "case {case}: current boundary gap"
            );
        }
    }

    #[tokio::test]
    async fn for_followup_does_not_retain_initial_prefix_view() {
        let dir = tempfile::tempdir().expect("tempdir");
        let gateway = crate::Gateway::new(crate::config::GatewayConfig {
            data_dir: dir.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .expect("gateway");
        let principal = Principal::new("followup-prefix-owner");
        let initial_request = Arc::new(AiRequest::new(
            "gpt-test",
            vec![
                AiItem {
                    role: stravia_runtime_contract::protocol::ir::Role::User,
                    content: stravia_runtime_contract::protocol::ir::MessageContent::Text(
                        Arc::new("turn 1".into()),
                    ),
                    tool_calls: None,
                    tool_call_id: None,
                    meta: None,
                },
                AiItem::output_text("reply 1"),
                AiItem {
                    role: stravia_runtime_contract::protocol::ir::Role::User,
                    content: stravia_runtime_contract::protocol::ir::MessageContent::Text(
                        Arc::new("turn 2".into()),
                    ),
                    tool_calls: None,
                    tool_call_id: None,
                    meta: None,
                },
            ],
        ));
        let write = gateway
            .generation_chains
            .begin(principal.clone(), Arc::clone(&initial_request))
            .await
            .expect("begin generation");
        assert!(write.prefix_view().is_some());

        let initial_lineage =
            TurnLineage::for_generation(&principal, Some(&write), None, Vec::new());
        assert!(initial_lineage.prefix_view.is_some());

        let mut projected = write.request_snapshot();
        Arc::make_mut(&mut projected).items[0] = user_item("projected");
        let (sealed, ()) = initial_lineage
            .seal_before_redaction(
                &mut projected,
                &gateway.compaction,
                &principal,
                async |_| Ok::<_, ModelTurnError>(()),
            )
            .await
            .unwrap();
        assert!(sealed.prefix_view().unwrap().matches_request(&projected));
        assert_eq!(
            sealed.source_history,
            super::super::window::source_history_proof(&projected)
        );
        assert_ne!(
            sealed.source_history,
            super::super::window::source_history_proof(&initial_request)
        );

        let mut followup_raw = initial_request.as_ref().clone();
        followup_raw.items.push(AiItem::function_call_output(
            "call_1",
            serde_json::json!({"ok": true}),
        ));
        let followup_request = Arc::new(followup_raw);
        let followup_lineage =
            TurnLineage::for_followup(&principal, Some(&write), &followup_request, 1, None);
        assert!(
            followup_lineage.prefix_view.is_none(),
            "followup lineage must not pin initial admission_input prefix_view"
        );

        gateway.shutdown().await;
    }
}
