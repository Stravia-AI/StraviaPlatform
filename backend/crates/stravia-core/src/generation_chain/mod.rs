use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Deref;
use std::sync::Arc;

use crate::runtime_cache::RuntimeCache;
use async_trait::async_trait;
use parking_lot::Mutex;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use stravia_protocol_codec::transform::ProtocolTransform;
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::protocol::ids::{ProtocolId, ProtocolIdentity};
use stravia_runtime_contract::protocol::ir::AiItem;
use stravia_runtime_contract::protocol::ir::AiRequest;
use stravia_runtime_contract::protocol::ir::AiResponse;
use stravia_runtime_contract::protocol::ir::ContentBlock;
use stravia_runtime_contract::protocol::ir::MediaSource;
use stravia_runtime_contract::protocol::ir::MessageContent;
use stravia_runtime_contract::protocol::ir::ParameterReset;
use stravia_runtime_contract::protocol::ir::Role;
use stravia_runtime_contract::protocol::ir::request::VERIFIED_HISTORY_REPLAY_META;
use stravia_runtime_contract::turn_chain::ReusablePrefixMetadata;
use stravia_runtime_contract::turn_chain::ReusablePrefixQuery;
use stravia_runtime_contract::turn_chain::TurnChainStore;
use stravia_runtime_contract::turn_chain::TurnCommit;
use stravia_runtime_contract::turn_chain::TurnCommitError;
use stravia_runtime_contract::turn_chain::TurnNodeId;
use stravia_runtime_contract::turn_chain::TurnNodeKind;
use stravia_runtime_contract::turn_chain::TurnUnavailable;

mod admission;
mod continuation;
pub(crate) use continuation::GenerationParentTarget;
mod materialize;
pub(crate) use materialize::PrefixRebuild;
mod pending;
mod project;
mod replay;
mod soft_lineage;
mod store;
mod turn_lineage;
mod window;
mod write;
pub(crate) use turn_lineage::{
    AgentRunLineage, AgentRunLineageConfig, AttemptBoundaries, ClientConversation,
    SealedTurnLineage, TurnLineage, TurnLineageError,
};
pub(crate) use window::{SourceHistoryProof, VirtualWindow};

impl stravia_observation::seam::GenerationCommitFenceHandle for GenerationCommitFence {
    fn resolve(self: Box<Self>) {
        (*self).resolve();
    }
}

#[async_trait]
impl stravia_observation::seam::AncestorHistorySource for GenerationChain {
    async fn visit_ancestor_client_items(
        &self,
        principal: &Principal,
        node: &str,
        workspace: &mut Option<stravia_observation::seam::AncestorVisitWorkspace>,
        visit: &mut (dyn for<'a> FnMut(&'a str, &'a [Cow<'a, AiItem>], usize) + Send),
    ) -> anyhow::Result<bool> {
        let mut typed = workspace
            .take()
            .and_then(|boxed| boxed.downcast::<GenerationDiscoveryWorkspace>().ok())
            .map(|boxed| *boxed);
        let result = self
            .visit_ancestor_client_items(principal, node, &mut typed, |n, items, end| {
                visit(n, items, end);
            })
            .await;
        *workspace =
            typed.map(|ws| Box::new(ws) as stravia_observation::seam::AncestorVisitWorkspace);
        result
    }
}
#[cfg(not(test))]
use window::{history_boundary_candidate, project_history_boundaries};
#[cfg(test)]
pub(crate) use window::{
    history_boundary_candidate, project_history_boundaries, source_history_proof,
};
pub(crate) use write::apply_provider_reasoning;

use materialize::*;
pub(crate) use pending::GenerationCommitFence;
use pending::PendingGenerationCommits;
use project::*;
use store::*;

pub(crate) use project::{
    generation_node_is_completed, generation_session_fingerprint,
    generation_session_id_fingerprint, has_gemini_tool_calls, project_client_history,
    project_gemini_history, set_generation_session_id,
};
pub(crate) use store::{
    GenerationDiscoveryWorkspace, hydrate_response_artifact_references,
    request_has_item_references, request_preserves_upstream_response,
};

// Persisted payloads must match this version exactly; older encodings are rejected.
const RESPONSE_PAYLOAD_VERSION: u32 = 6;

/// Immutable history item shared by decoded nodes, parent windows, materialized
/// snapshots and their caches. A window only stores handles, so propagating a
/// history prefix copies pointers, never Thinking/Base64/ToolUse bodies. The
/// newtype serializes exactly like [`AiItem`], keeping the persisted and cached
/// payload shape unchanged.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct FrozenItem(Arc<FrozenData>);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(transparent)]
struct FrozenData {
    item: AiItem,
    // 每个不可变分配只记一条边；重排、分叉或改写不能沿用另一条前缀。
    #[serde(skip)]
    edge: std::sync::OnceLock<HistoryEdge>,
}

#[derive(Clone, Debug)]
struct HistoryEdge {
    previous: [u8; 32],
    result: ([u8; 32], usize),
}

impl std::borrow::Borrow<AiItem> for FrozenItem {
    fn borrow(&self) -> &AiItem {
        &self.0.item
    }
}

impl FrozenItem {
    pub(super) fn new(item: AiItem) -> Self {
        Self(Arc::new(FrozenData {
            item,
            edge: Default::default(),
        }))
    }

    /// Copy-on-write access for projections that must rewrite one item.
    pub(super) fn make_mut(&mut self) -> &mut AiItem {
        let data = Arc::make_mut(&mut self.0);
        data.edge.take();
        &mut data.item
    }

    pub(super) fn into_owned(self) -> AiItem {
        Arc::unwrap_or_clone(self.0).item
    }

    fn allocation(&self) -> *const AiItem {
        &self.0.item
    }

    #[cfg(test)]
    pub(super) fn shares_allocation(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Deref for FrozenItem {
    type Target = AiItem;

    fn deref(&self) -> &AiItem {
        &self.0.item
    }
}

impl AsRef<AiItem> for FrozenItem {
    fn as_ref(&self) -> &AiItem {
        &self.0.item
    }
}

impl From<AiItem> for FrozenItem {
    fn from(item: AiItem) -> Self {
        Self::new(item)
    }
}

impl crate::model_turn::support::ChatReasoningItem for FrozenItem {
    fn item_mut(&mut self) -> &mut AiItem {
        self.make_mut()
    }
}

/// Borrowed view over owned or shared history items.
pub(crate) trait HistoryItem {
    fn history_item(&self) -> &AiItem;

    fn append_history(&self, previous: &[u8; 32]) -> ([u8; 32], usize) {
        stravia_runtime_contract::protocol::ir::canonical::append_history_context_hash_with_count(
            previous,
            self.history_item(),
        )
    }
}

impl HistoryItem for AiItem {
    fn history_item(&self) -> &AiItem {
        self
    }
}

impl HistoryItem for FrozenItem {
    fn append_history(&self, previous: &[u8; 32]) -> ([u8; 32], usize) {
        let edge = self.0.edge.get_or_init(|| HistoryEdge {
            previous: *previous,
            result: self.history_item().append_history(previous),
        });
        if &edge.previous == previous {
            edge.result
        } else {
            self.history_item().append_history(previous)
        }
    }

    fn history_item(&self) -> &AiItem {
        self
    }
}

pub(super) fn freeze_items(items: impl IntoIterator<Item = AiItem>) -> Vec<FrozenItem> {
    items.into_iter().map(FrozenItem::new).collect()
}

pub(super) fn freeze_slice(items: &[AiItem]) -> Vec<FrozenItem> {
    items.iter().cloned().map(FrozenItem::new).collect()
}

pub(super) fn owned_items(items: &[FrozenItem]) -> Vec<AiItem> {
    items.iter().map(|item| item.as_ref().clone()).collect()
}

/// Context digest over owned or shared items. Folding the canonical per-item
/// units keeps the exact persisted fingerprint contract.
pub(super) fn history_context_hash_with_count<I: HistoryItem>(items: &[I]) -> ([u8; 32], usize) {
    history_context_hash_from_prefix(items, None)
}

fn history_context_hash_from_prefix<I: HistoryItem>(
    items: &[I],
    prefix: Option<(usize, [u8; 32], usize)>,
) -> ([u8; 32], usize) {
    let (start, mut digest, mut count) = prefix
        .filter(|(len, _, _)| *len <= items.len())
        .unwrap_or_else(|| {
            (
                0,
                stravia_runtime_contract::protocol::ir::canonical::history_context_hash(&[]),
                0,
            )
        });
    for item in &items[start..] {
        let (next, units) = item.append_history(&digest);
        digest = next;
        count += units;
    }
    (digest, count)
}

/// 窗口分组不是历史语义：共享句柄沿用 canonical 单元比较，不深拷贝正文。
pub(super) fn items_equal<L: HistoryItem, R: HistoryItem>(left: &[L], right: &[R]) -> bool {
    stravia_runtime_contract::protocol::ir::canonical::history_item_refs_equal(
        left.iter().map(HistoryItem::history_item),
        right.iter().map(HistoryItem::history_item),
    )
}

/// Inline compaction boundary for shared windows. The codec owns the predicate;
/// testing one candidate at a time avoids materializing owned history.
pub(super) fn shared_inline_compaction_boundary(
    items: &[FrozenItem],
    fresh_states: &[AiItem],
) -> Option<usize> {
    if fresh_states.is_empty() {
        return None;
    }
    let boundary = stravia_protocol_codec::codec::open_responses::inline_compaction_boundary;
    items
        .iter()
        .rposition(|item| boundary(std::slice::from_ref(item.as_ref()), fresh_states).is_some())
}

/// Test-only chain on a fresh migrated SQLite store; used by tests outside this
/// module that need to construct a `GenerationChain` (e.g. Interaction
/// Observation).
#[cfg(any(test, feature = "test-support"))]
pub async fn test_chain() -> GenerationChain {
    GenerationChain::from_turn_chain(
        std::sync::Arc::new(crate::turn_chain::test_store().await),
        None,
        RuntimeCache::local(16 * 1024 * 1024),
        crate::history_retention::HistoryRetention::for_tests(),
    )
}

#[derive(Clone)]
pub struct GenerationChain {
    store: GenerationChainStore,
    pending_commits: PendingGenerationCommits,
    artifacts: Option<Arc<dyn stravia_runtime_contract::artifact::ArtifactStore>>,
    history_markers: Option<Arc<dyn crate::history_marker::HistoryMarkerStore>>,
    /// 提交时是否登记节点引用的映射占位符；只在装配了可逆脱敏的网关里开启。
    records_redaction_references: bool,
    compaction: Option<crate::compaction::Compaction>,
    prompt_admissions: Option<Arc<dyn crate::storage::PromptAdmissionStore>>,
    atomic_state: Option<crate::plugin::PluginStore>,
    soft_lineage: soft_lineage::SoftLineageIndex,
}

/// 发现、准入和路由共享同一不可变快照，不再另存一份逐条摘要。
pub(super) type DiscoveryHashCache = stravia_runtime_contract::protocol::ir::CanonicalPrefixView;

/// 准入阶段对不可变 `admission_input` 全量 `items` 算出的 canonical 摘要，供
/// `observe_provider_response`、`stage` 和 `project_client_commit` 复核后直接续接。
#[derive(Clone, Copy)]
pub(super) struct AdmissionHashCache {
    pub(super) controls_hash: [u8; 32],
    pub(super) hash: [u8; 32],
    pub(super) units: usize,
}

pub(crate) struct GenerationChainWrite {
    chain: GenerationChain,
    principal: Principal,
    // Legs share immutable ancestry and input snapshots; execution edits detach
    // only their effective request, never the client delta or another leg.
    parent: Arc<ActiveGenerationChain>,
    /// 客户端有损回传时，会话状态改由更近的节点提供；准入时取用。
    replayed: Option<replay::ReplayedParent>,
    request_delta: Arc<AiRequest>,
    admission_input: Arc<AiRequest>,
    prefix_view: Option<stravia_runtime_contract::protocol::ir::CanonicalPrefixView>,
    admission_hash_cache: Option<AdmissionHashCache>,
    verified_prefix: Option<VerifiedParentPrefix>,
    prompt_admission: Option<crate::storage::PromptAdmission>,
    admitted_history_epoch: Option<i64>,
    atomic_context: Option<crate::plugin::execution::AtomicConversationContext>,
    atomic_guard: Option<crate::plugin::atomic_lease::AtomicLeaseGuard>,
    virtual_window: Option<VirtualWindow>,
    logical_turn: Option<LogicalTurn>,
    history_delta_start: Option<usize>,
    pending_window_boundary: Option<Arc<crate::compaction::ResolvedCompaction>>,
    window_proof_missing: bool,
    request: Arc<AiRequest>,
    provider_context: Option<ProviderHistoryContext>,
    id: String,
    discovery_workspace: Option<GenerationDiscoveryWorkspace>,
    staged: Option<StagedGeneration>,
    commit_fence: Option<GenerationCommitFence>,
}

#[derive(Clone)]
struct ProviderHistoryContext {
    hash: [u8; 32],
    controls: [u8; 32],
    items: usize,
    reasoning: stravia_runtime_contract::protocol::ir::ReasoningConfig,
}

impl Clone for GenerationChainWrite {
    fn clone(&self) -> Self {
        Self {
            chain: self.chain.clone(),
            principal: self.principal.clone(),
            parent: Arc::clone(&self.parent),
            replayed: self.replayed.clone(),
            request_delta: Arc::clone(&self.request_delta),
            admission_input: Arc::clone(&self.admission_input),
            prefix_view: self.prefix_view.clone(),
            admission_hash_cache: self.admission_hash_cache,
            verified_prefix: self.verified_prefix.clone(),
            prompt_admission: self.prompt_admission.clone(),
            admitted_history_epoch: self.admitted_history_epoch,
            atomic_context: self.atomic_context.clone(),
            atomic_guard: self.atomic_guard.clone(),
            virtual_window: self.virtual_window,
            logical_turn: self.logical_turn,
            history_delta_start: self.history_delta_start,
            pending_window_boundary: self.pending_window_boundary.clone(),
            window_proof_missing: self.window_proof_missing,
            request: Arc::clone(&self.request),
            provider_context: self.provider_context.clone(),
            id: self.id.clone(),
            // Execution legs never retain the preparation-only workspace.
            discovery_workspace: None,
            staged: self.staged.clone(),
            commit_fence: self.commit_fence.clone(),
        }
    }
}

const RESPONSES_WARMUP_NAMESPACE: &str = "responses:warmup";

#[derive(Clone)]
pub(crate) enum GenerationSource {
    Target(stravia_runtime_contract::thinking_provenance::ThinkingSource),
    Hook { protocol: ProtocolId },
    Warmup,
}

impl GenerationSource {
    pub(crate) fn thinking_source(
        &self,
    ) -> Option<stravia_runtime_contract::thinking_provenance::ThinkingSource> {
        match self {
            Self::Target(source) => Some(source.clone()),
            Self::Hook { .. } | Self::Warmup => None,
        }
    }
}

#[derive(Clone)]
struct StagedGeneration {
    child_marker: Option<String>,
    response: AiResponse,
    upstream_response_id: Option<String>,
    effective_state: GenerationChainState,
    /// Client projection captured at stage. Declared empty by
    /// `record_inline_publications` if the parent window changes afterwards.
    projection: Option<ProjectedClientCommit>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BeginError {
    PreviousResponseNotFound,
    ItemReferenceNotFound,
    ItemReferenceAmbiguous,
    CompactionConflict,
    CompactionUnavailable,
    CompactionStorageFailed,
}

impl std::fmt::Display for BeginError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::PreviousResponseNotFound => "previous_response_not_found",
            Self::ItemReferenceNotFound => "item_reference_not_found",
            Self::ItemReferenceAmbiguous => "item_reference_ambiguous",
            Self::CompactionConflict => "compaction_conflict",
            Self::CompactionUnavailable => "compaction_unavailable",
            Self::CompactionStorageFailed => "compaction_storage_failed",
        })
    }
}

impl BeginError {
    fn compaction_read(error: TurnUnavailable) -> Self {
        match error {
            TurnUnavailable::Storage(_) => Self::CompactionStorageFailed,
            TurnUnavailable::Decode(_) | TurnUnavailable::Unavailable => {
                Self::CompactionUnavailable
            }
        }
    }
}

impl std::error::Error for BeginError {}

#[derive(Debug)]
pub(crate) enum PersistError {
    NotStaged,
    Store(TurnCommitError),
    HistoryMarker(crate::history_marker::HistoryMarkerError),
    Redaction(stravia_runtime_contract::redaction::RedactionError),
}

impl std::fmt::Display for PersistError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotStaged => formatter.write_str("generation chain write was not staged"),
            Self::Store(error) => write!(formatter, "{error}"),
            Self::HistoryMarker(error) => write!(formatter, "{error}"),
            Self::Redaction(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for PersistError {}

/// Original canonical gap provenance, created before request transformations.
/// The identifier is reused for all transport attempts of one ModelTurn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HistoryBoundaryCandidate {
    pub id: String,
    pub window_id: uuid::Uuid,
    pub source_admission_id: String,
    pub source_item_gap: u64,
    pub source_unit_gap: u64,
    pub source_prefix_hash: [u8; 32],
    pub source_controls_hash: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LogicalTurn {
    pub id: uuid::Uuid,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UserPromptMetadata {
    pub user_prompt_index: u64,
    pub user_turn_index: Option<u64>,
    #[serde(default)]
    pub dialogue_prompt_index: Option<u64>,
    #[serde(default)]
    pub context_window_id: Option<uuid::Uuid>,
    #[serde(default)]
    pub context_window_index: Option<u64>,
    pub user_prompt_id: String,
    pub user_prompt_created_at_ms: i64,
    pub client_conversation_id: String,
    pub client_conversation_created_at_ms: i64,
}

pub(crate) struct PreparedCompactionInput {
    pub request: Arc<AiRequest>,
    history_delta_start: Option<usize>,
    pub parent_id: Option<String>,
    pub root_id: Option<String>,
    pub has_new_user: bool,
    pub user_prompt_metadata: Option<UserPromptMetadata>,
    compact_prompt_counts: Option<(u64, u64)>,
    prompt_count_proven: bool,
    pub atomic_parent_checkpoint_id: Option<String>,
    source_window: Option<VirtualWindow>,
    source_logical_turn: Option<LogicalTurn>,
    pub has_matching_pending_tool_result: bool,
    pub parent_target: crate::router::GenerationParentTarget,
    pub discovery_workspace: Option<GenerationDiscoveryWorkspace>,
}

impl PreparedCompactionInput {
    pub(crate) fn logical_turn_for_admission(
        &self,
        admission_id: uuid::Uuid,
        created_at_ms: i64,
    ) -> Option<LogicalTurn> {
        let (prompts, _) = self.compact_prompt_counts?;
        if prompts == 0
            && let Some(turn) = self.source_logical_turn
        {
            return Some(turn);
        }
        Some(LogicalTurn {
            id: admission_id,
            created_at_ms,
        })
    }
    /// An unproved legacy or standalone source is an isolated virtual root.
    pub(crate) fn source_window_for_admission(&self, root_window_id: uuid::Uuid) -> VirtualWindow {
        self.source_window.unwrap_or(VirtualWindow {
            id: root_window_id,
            index: 0,
        })
    }
    pub(crate) fn client_conversation_for_admission(
        &self,
        admission_id: uuid::Uuid,
        created_at_ms: i64,
    ) -> (String, i64) {
        self.user_prompt_metadata
            .as_ref()
            .map(|metadata| {
                (
                    metadata.client_conversation_id.clone(),
                    metadata.client_conversation_created_at_ms,
                )
            })
            .or_else(|| {
                self.source_logical_turn
                    .map(|turn| (turn.id.to_string(), turn.created_at_ms))
            })
            .unwrap_or_else(|| (admission_id.to_string(), created_at_ms))
    }

    /// Bind standalone compaction to its actual admitted execution identity.
    /// Pure compaction retains exact source metadata; a newly admitted
    /// client prompt advances it only when the source ordinal is proven.
    pub(crate) fn user_prompt_metadata_for_admission(
        &self,
        admission_id: uuid::Uuid,
        created_at_ms: i64,
    ) -> Option<UserPromptMetadata> {
        if !self.prompt_count_proven {
            return None;
        }
        let (prompts, turns) = self.compact_prompt_counts?;
        if let Some(mut metadata) = self.user_prompt_metadata.clone() {
            metadata.user_prompt_index = metadata.user_prompt_index.checked_add(prompts)?;
            metadata.user_turn_index = match metadata.user_turn_index {
                Some(index) => Some(index.checked_add(turns)?),
                None => None,
            };
            metadata.dialogue_prompt_index = match metadata.dialogue_prompt_index {
                Some(index) => Some(index.checked_add(turns)?),
                None => None,
            };
            if prompts != 0 {
                metadata.user_prompt_id = admission_id.to_string();
                metadata.user_prompt_created_at_ms = created_at_ms;
            }
            Some(metadata)
        } else if prompts != 0 {
            let id = admission_id.to_string();
            let (conversation_id, conversation_created_at_ms) = self
                .source_logical_turn
                .map(|turn| (turn.id.to_string(), turn.created_at_ms))
                .unwrap_or_else(|| (id.clone(), created_at_ms));
            Some(UserPromptMetadata {
                user_prompt_index: prompts,
                user_turn_index: Some(turns),
                dialogue_prompt_index: Some(turns),
                context_window_id: None,
                context_window_index: None,
                user_prompt_id: id.clone(),
                user_prompt_created_at_ms: created_at_ms,
                client_conversation_id: conversation_id,
                client_conversation_created_at_ms: conversation_created_at_ms,
            })
        } else {
            None
        }
    }
}

impl GenerationChain {
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn from_turn_chain(
        turn_chain: Arc<dyn TurnChainStore>,
        artifacts: Option<Arc<dyn stravia_runtime_contract::artifact::ArtifactStore>>,
        runtime_cache: RuntimeCache,
        retention: crate::history_retention::HistoryRetention,
    ) -> Self {
        crate::content_store::install_native_sha256();
        Self {
            store: GenerationChainStore::from_turn_chain(turn_chain, runtime_cache, retention),
            pending_commits: PendingGenerationCommits::default(),
            artifacts,
            history_markers: None,
            records_redaction_references: false,
            compaction: None,
            prompt_admissions: None,
            atomic_state: None,
            soft_lineage: soft_lineage::SoftLineageIndex::default(),
        }
    }

    pub(crate) fn from_sql_turn_chain(
        sql_turn_chain: Arc<crate::turn_chain::SqlTurnChainStore>,
        artifacts: Option<Arc<dyn stravia_runtime_contract::artifact::ArtifactStore>>,
        runtime_cache: RuntimeCache,
        retention: crate::history_retention::HistoryRetention,
    ) -> Self {
        Self {
            store: GenerationChainStore::from_sql_turn_chain(
                sql_turn_chain,
                runtime_cache,
                retention,
            ),
            pending_commits: PendingGenerationCommits::default(),
            artifacts,
            history_markers: None,
            records_redaction_references: false,
            compaction: None,
            prompt_admissions: None,
            atomic_state: None,
            soft_lineage: soft_lineage::SoftLineageIndex::default(),
        }
    }

    pub(crate) fn with_prompt_admissions(
        mut self,
        store: Arc<dyn crate::storage::PromptAdmissionStore>,
    ) -> Self {
        self.prompt_admissions = Some(store);
        self
    }

    pub(crate) fn with_atomic_state(mut self, store: crate::plugin::PluginStore) -> Self {
        self.atomic_state = Some(store);
        self
    }

    /// Rebuild derived Generation prefix indexes before accepting requests.
    /// Runs once at startup through the generic TurnChainStore capability.
    pub(crate) async fn rebuild_prefixes(&self) -> Result<(), TurnUnavailable> {
        self.store.rebuild_prefixes().await
    }

    pub(crate) fn with_history_markers(
        mut self,
        history_markers: Arc<dyn crate::history_marker::HistoryMarkerStore>,
    ) -> Self {
        self.history_markers = Some(history_markers);
        self
    }

    pub(crate) fn with_redaction_references(mut self) -> Self {
        self.records_redaction_references = true;
        self
    }

    pub(crate) fn with_compaction(mut self, compaction: crate::compaction::Compaction) -> Self {
        self.compaction = Some(compaction);
        self
    }

    pub(crate) async fn prepare_compaction(
        &self,
        principal: Principal,
        request: impl Into<Arc<AiRequest>>,
    ) -> Result<PreparedCompactionInput, BeginError> {
        // 只复用引用和来源准备，不 stage/persist，也不公开临时 Generation identity。
        let mut write = self.begin_native_compaction(principal, request).await?;
        let has_new_user = write
            .request_delta
            .items
            .iter()
            .any(|item| item.role == stravia_runtime_contract::protocol::ir::Role::User);
        let has_matching_pending_tool_result =
            has_new_user && write.has_matching_pending_tool_result();
        let delta_counts = admission::compaction_prompt_counts(&write.request_delta.items, None);
        let source_proven = (write.parent.parent_prompt_metadata.is_some()
            || write.parent.parent_prompt_zero_proven)
            && (!write.parent.ordinal_delta_unproven
                || delta_counts.is_some_and(|counts| counts.0 == 0));
        let user_prompt_metadata = if source_proven {
            write.parent.parent_prompt_metadata.clone()
        } else {
            None
        };
        let source_logical_turn = if write.parent.parent_logical_turn.is_some()
            && (!write.parent.ordinal_delta_unproven
                || delta_counts.is_some_and(|counts| counts.0 == 0))
            && (write.chain.atomic_state.is_none()
                || write.parent.parent_atomic_checkpoint_id.is_some())
        {
            write.parent.parent_logical_turn
        } else {
            None
        };
        let prompt_count_proven = source_proven
            || (write.parent.parent_id.is_none()
                && write.parent.compaction_input_range.is_none()
                && !write.parent.ordinal_delta_unproven
                && write.parent.parent_logical_turn.is_none()
                && !write
                    .admission_input
                    .items
                    .iter()
                    .any(AiItem::is_compaction));
        let compact_prompt_counts = if source_proven || source_logical_turn.is_some() {
            delta_counts
        } else {
            admission::compaction_prompt_counts(
                &write.admission_input.items,
                write.parent.compaction_input_range.as_ref(),
            )
        };
        let atomic_parent_checkpoint_id = write.parent.parent_atomic_checkpoint_id.clone();
        let source_window = if write.window_proof_missing {
            None
        } else if let Some(boundary) = write.pending_window_boundary.as_ref() {
            match boundary.source_window {
                Some(source) => {
                    if write
                        .parent
                        .parent_virtual_window
                        .is_some_and(|parent| parent != source)
                    {
                        return Err(BeginError::CompactionConflict);
                    }
                    Some(
                        source
                            .install(&write.principal, boundary)
                            .map_err(|_| BeginError::CompactionConflict)?,
                    )
                }
                None => None,
            }
        } else {
            write.parent.parent_virtual_window
        };
        let parent_id = write.parent.parent_id.clone();
        let root_id = if parent_id.is_some() {
            write.parent.root_id.clone()
        } else {
            None
        };
        let parent_target = write.parent_target();
        let discovery_workspace = write.take_discovery_workspace();
        let suffix_start = |delta: &[AiItem]| {
            write
                .request
                .items
                .len()
                .checked_sub(delta.len())
                .filter(|start| {
                    admission::same_item_positions(&write.request.items[*start..], delta)
                })
        };
        let history_delta_start = suffix_start(&write.request_delta.items).or_else(|| {
            // 过滤旧历史后可能仍有原始 leading control；只有双方确为同一载体
            // 才可跳过它。新根或新加入的 developer 历史仍由原始后缀覆盖。
            let control = project::canonical_instructions(&write.request)?;
            if project::canonical_instructions(&write.request_delta) != Some(control) {
                return None;
            }
            suffix_start(&write.request_delta.items[1..])
        });
        Ok(PreparedCompactionInput {
            request: write.request,
            history_delta_start,
            parent_id,
            root_id,
            has_new_user,
            user_prompt_metadata,
            compact_prompt_counts,
            prompt_count_proven,
            atomic_parent_checkpoint_id,
            source_window,
            source_logical_turn,
            has_matching_pending_tool_result,
            parent_target,
            discovery_workspace,
        })
    }

    async fn compaction_source_prefix(
        &self,
        principal: &Principal,
        request: &Arc<AiRequest>,
        only_complete_window: bool,
        workspace: &mut DiscoveryWorkspace,
    ) -> Result<Option<(usize, String)>, BeginError> {
        let canonical = canonical_client_history_request(request);
        let identity = self
            .store
            .compaction_source_from_items(principal, request, workspace)
            .await?;
        if identity
            .as_ref()
            .is_some_and(|(count, _)| *count == canonical.items.len())
        {
            return Ok(identity);
        }
        let leading_controls = request.items.len() - canonical.items.len();
        let min_len = if only_complete_window {
            canonical.items.len()
        } else {
            identity.as_ref().map_or(1, |(count, _)| count + 1)
        };
        let mut probe = Arc::clone(request);
        let strict = self
            .store
            .discover_prefix_from(principal, &mut probe, min_len, true, workspace)
            .await
            .map_err(BeginError::compaction_read)?
            .and_then(|prefix| {
                prefix
                    .active
                    .parent_id
                    .map(|id| (prefix.matched_items - leading_controls, id))
            });
        Ok(match (identity, strict) {
            (Some(identity), Some(strict)) if strict.0 > identity.0 => Some(strict),
            (Some(identity), _) => Some(identity),
            (None, strict) => strict,
        })
    }

    pub(crate) async fn compaction_source(
        &self,
        principal: &Principal,
        request: &AiRequest,
        discovery_workspace: Option<&mut GenerationDiscoveryWorkspace>,
    ) -> Result<Option<String>, BeginError> {
        let request = Arc::new(request.clone());
        self.compaction_source_inner(principal, &request, false, discovery_workspace)
            .await
    }

    /// 紧随 `begin()` 未命中父节点后调用：严格前缀 `1..N-1` 已由 `begin()` 验证无命中，
    /// 仅复核完整窗口 `N` 并复用 `Arc<AiRequest>` 与 `DiscoveryHashCache`，避免整段克隆与重算哈希。
    pub(crate) async fn compaction_source_after_begin(
        &self,
        principal: &Principal,
        request: &Arc<AiRequest>,
        discovery_workspace: Option<&mut GenerationDiscoveryWorkspace>,
    ) -> Result<Option<String>, BeginError> {
        self.compaction_source_inner(principal, request, true, discovery_workspace)
            .await
    }

    async fn compaction_source_inner(
        &self,
        principal: &Principal,
        request: &Arc<AiRequest>,
        only_complete_window: bool,
        discovery_workspace: Option<&mut GenerationDiscoveryWorkspace>,
    ) -> Result<Option<String>, BeginError> {
        self.pending_commits
            .wait_for_relevant(principal, request)
            .await;
        let has_trigger = request.items.iter().any(AiItem::is_compaction_trigger);
        let request = if has_trigger {
            let mut stripped = request.as_ref().clone();
            stripped.items.retain(|item| !item.is_compaction_trigger());
            Arc::new(stripped)
        } else {
            Arc::clone(request)
        };
        let native = self.resolve_compaction(principal, &request).await?;
        let explicit = crate::router::parent_id_from_request(&request);
        let mut owned_workspace = DiscoveryWorkspace::new(principal, discovery_workspace.is_none());
        let workspace = discovery_workspace
            .map(|workspace| workspace.workspace())
            .unwrap_or(&mut owned_workspace);
        let source_prefix = self
            .compaction_source_prefix(
                principal,
                &request,
                only_complete_window && !has_trigger,
                workspace,
            )
            .await?;
        let parent_from_prefix = explicit.is_none() && source_prefix.is_some();
        let parent = explicit
            .or_else(|| source_prefix.map(|(_, id)| id))
            .or_else(|| {
                native
                    .as_ref()
                    .and_then(|native| native.source_generation_id.clone())
            });
        if let Some(parent) = parent.as_deref() {
            if !parent_from_prefix {
                self.store
                    .source_parent(principal, parent, workspace)
                    .await
                    .map_err(|error| match error {
                        TurnUnavailable::Storage(_) => BeginError::CompactionStorageFailed,
                        _ => BeginError::PreviousResponseNotFound,
                    })?;
            }
            if let Some(source) = native
                .as_ref()
                .and_then(|native| native.source_generation_id.as_deref())
            {
                self.require_ancestor(principal, parent, source).await?;
            }
        }
        Ok(parent)
    }

    async fn resolve_compaction(
        &self,
        principal: &Principal,
        request: &AiRequest,
    ) -> Result<Option<crate::compaction::ResolvedCompaction>, BeginError> {
        let Some(compaction) = &self.compaction else {
            return Ok(None);
        };
        compaction
            .resolve(principal, &request.items)
            .await
            .map_err(|error| match error {
                crate::compaction::CompactionError::Conflict
                | crate::compaction::CompactionError::Invalid => BeginError::CompactionConflict,
                crate::compaction::CompactionError::Unavailable => {
                    BeginError::CompactionUnavailable
                }
                crate::compaction::CompactionError::Storage => BeginError::CompactionStorageFailed,
            })
    }

    #[tracing::instrument(
        target = "stravia::perf",
        name = "generation_chain.ancestor.require",
        skip_all,
        fields(node_count)
    )]
    async fn require_ancestor(
        &self,
        principal: &Principal,
        parent: &str,
        source: &str,
    ) -> Result<(), BeginError> {
        let nodes = self
            .store
            .turn_chain
            .materialize(principal, TurnNodeKind::Response, &TurnNodeId::new(parent))
            .await
            .map_err(BeginError::compaction_read)?;
        tracing::Span::current().record("node_count", nodes.len() as u64);
        if nodes.iter().any(|node| node.id.as_str() == source) {
            Ok(())
        } else {
            Err(BeginError::CompactionConflict)
        }
    }

    /// Visits cumulative ancestor client items of a completed response node.
    /// Generation Chain owns its schema; callers borrow each root-to-head snapshot,
    /// never node payloads. An incomplete or expired chain declines without visiting.
    /// `input_end` separates this node's received client input from its output,
    /// borrowing the same cumulative buffer without allocating another history.
    #[tracing::instrument(
        target = "stravia::perf",
        name = "generation_chain.ancestor.visit_client_items",
        skip_all,
        fields(node_count)
    )]
    pub(crate) async fn visit_ancestor_client_items(
        &self,
        principal: &Principal,
        node: &str,
        workspace: &mut Option<GenerationDiscoveryWorkspace>,
        visit: impl FnMut(&str, &[Cow<'_, AiItem>], usize) + Send,
    ) -> anyhow::Result<bool> {
        let workspace = workspace
            .get_or_insert_with(|| GenerationDiscoveryWorkspace::new(principal))
            .workspace();
        self.store
            .visit_ancestor_client_items(principal, &TurnNodeId::new(node), workspace, visit)
            .await
    }

    pub(crate) async fn begin(
        &self,
        principal: Principal,
        request: impl Into<Arc<AiRequest>>,
    ) -> Result<GenerationChainWrite, BeginError> {
        let mut request = request.into();
        Arc::make_mut(&mut request).normalize_parameters();
        self.pending_commits
            .wait_for_relevant(&principal, &request)
            .await;
        let mut workspace = DiscoveryWorkspace::new(&principal, false);
        let mut write = self.begin_ready(principal, request, &mut workspace).await?;
        write.replayed = self.replayed_parent(&write, &mut workspace).await;
        write.finish_discovery(workspace);
        Ok(write)
    }

    async fn begin_ready(
        &self,
        principal: Principal,
        mut request: Arc<AiRequest>,
        workspace: &mut DiscoveryWorkspace,
    ) -> Result<GenerationChainWrite, BeginError> {
        // The client delta and execution request start as one immutable snapshot.
        // History/control preparation detaches only the side it actually edits.
        let admission_input = Arc::clone(&request);
        let mut request_delta = Arc::clone(&request);
        // 续片坐标属于完整入口窗口，裁剪前只在客户端历史副本消费。
        if !request_delta.meta.gemini_thought_joins.is_empty() {
            stravia_protocol_codec::codec::google::gemini::decoder::project_client_thoughts(
                Arc::make_mut(&mut request_delta),
            );
        }
        if ProtocolTransform::inferred_ingress(&request_delta)
            == Some(stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA)
            && has_gemini_tool_calls(&request_delta.items)
        {
            // Build Gemini call/result aliases while the full client prefix is
            // present. After discovery slices the delta, its raw result ID can
            // no longer be associated with the normalized parent call ID.
            normalize_gemini_client_tool_ids(&mut Arc::make_mut(&mut request_delta).items);
        }
        let native = self.resolve_compaction(&principal, &request).await?;
        let has_explicit_parent = request
            .parameters
            .continuation
            .as_ref()
            .and_then(|continuation| continuation.previous_response_id())
            .is_some();

        // Explicit continuation resolves only against its authorized parent lineage.
        if !has_explicit_parent && request_has_item_references(&request) {
            let ingress = ProtocolTransform::inferred_ingress(&request)
                .ok_or(BeginError::ItemReferenceNotFound)?;
            self.store
                .resolve_available_item_references(
                    &principal,
                    &mut Arc::make_mut(&mut request).items,
                    ingress,
                )
                .await
                .map_err(|error| match error.as_str() {
                    "item_reference_ambiguous" => BeginError::ItemReferenceAmbiguous,
                    _ => BeginError::ItemReferenceNotFound,
                })?;
        }

        let mut verified_prefix = None;
        let mut install_window_boundary = false;
        let mut window_proof_missing = false;
        let mut parent = if let Some(native) = native.as_ref() {
            let matched_start = request
                .items
                .windows(native.window.len())
                .position(|window| items_equal(window, &native.window))
                .ok_or(BeginError::CompactionConflict)?;
            let native_range = matched_start..matched_start + native.window.len();
            let explicit = crate::router::parent_id_from_request(&request);
            let mut discovered_request = Arc::clone(&request);
            crate::router::clear_previous_response_id(Arc::make_mut(&mut discovered_request));
            let discovered = self
                .store
                .discover_parent(&principal, &mut discovered_request, workspace)
                .await
                .map_err(BeginError::compaction_read)?;
            let retained_discovered_source = discovered.as_ref().is_some_and(|prefix| {
                prefix.matched_items <= native_range.start
                    && prefix.active.parent_id.as_deref() == native.source_generation_id.as_deref()
                    && native.source_generation_id.is_some()
            });
            let discovered = discovered.filter(|prefix| prefix.matched_items >= native_range.end);
            if let Some(discovered) = discovered {
                let parent_id = discovered
                    .active
                    .parent_id
                    .as_deref()
                    .ok_or(BeginError::CompactionConflict)?;
                if explicit.as_deref().is_some_and(|id| id != parent_id) {
                    return Err(BeginError::CompactionConflict);
                }
                if let Some(source) = native.source_generation_id.as_deref() {
                    self.require_ancestor(&principal, parent_id, source).await?;
                }
                project::retain_discovered_delta(&mut request_delta, discovered.matched_items);
                request = discovered_request;
                let mut active = discovered.active;
                active.compaction_input_range = Some(native_range);
                active
            } else {
                // 原生窗口允许本轮更改控制；完整交付前缀仍能证明后代身份，
                // 但只能继承祖先关系，不能恢复旧控制或已替换的执行窗口。
                let leading_controls =
                    request.items.len() - canonical_client_history_request(&request).items.len();
                let observed_source_prefix = self
                    .store
                    .compaction_source_from_items(&principal, &request, workspace)
                    .await?;
                let source_prefix_range = native.source_history.and_then(|proof| {
                    window::source_prefix_before_boundary(&request, native_range.start, proof)
                });
                let retained_source = source_prefix_range.is_some()
                    || retained_discovered_source
                    || observed_source_prefix.as_ref().is_some_and(|(count, id)| {
                        leading_controls + *count <= native_range.start
                            && native.source_generation_id.as_deref() == Some(id.as_str())
                    });
                let source_prefix = observed_source_prefix
                    .filter(|(count, _)| leading_controls + *count >= native_range.end);
                if source_prefix.is_none() && !retained_source {
                    if native.source_generation_id.is_some()
                        && native.source_history.is_some()
                        && native.source_window.is_some()
                    {
                        install_window_boundary = true;
                    } else {
                        window_proof_missing = true;
                    }
                }
                let parent_id = source_prefix
                    .as_ref()
                    .map(|(_, id)| id.as_str())
                    .or(native.source_generation_id.as_deref());
                if explicit.as_deref().is_some_and(|id| Some(id) != parent_id) {
                    return Err(BeginError::CompactionConflict);
                }
                if let (Some((_, id)), Some(source)) =
                    (&source_prefix, native.source_generation_id.as_deref())
                {
                    self.require_ancestor(&principal, id, source).await?;
                }
                let mut parent = match parent_id {
                    Some(id) => self
                        .store
                        .source_parent(&principal, id, workspace)
                        .await
                        .map_err(BeginError::compaction_read)?,
                    None => ActiveGenerationChain::default(),
                };
                parent.replace_effective_history = true;
                // Canonicalization may already own the request; move its items
                // instead of copying them. The request itself stays live below.
                let replacement_client_items = match canonical_client_history_request(&request) {
                    Cow::Owned(canonical) => freeze_items(canonical.items),
                    Cow::Borrowed(canonical) => freeze_slice(&canonical.items),
                };
                parent.replacement_client_items = Some(replacement_client_items);
                parent.compaction_input_range = Some(native_range.clone());
                if let Some((count, _)) = source_prefix {
                    project::retain_discovered_delta(&mut request_delta, leading_controls + count);
                } else if native.user_prompt_metadata.is_some() || native.logical_turn.is_some() {
                    // Only a proved source prefix before the native window is
                    // old. A matching suffix remains newly admitted input.
                    if let Some(source_range) = source_prefix_range.as_ref() {
                        let mut position = 0;
                        Arc::make_mut(&mut request_delta).items.retain(|_| {
                            let keep = !source_range.contains(&position)
                                && !native_range.contains(&position);
                            position += 1;
                            keep
                        });
                    } else if native.source_history.is_some() {
                        Arc::make_mut(&mut request_delta)
                            .items
                            .drain(native_range.clone());
                    } else {
                        if native_range.start > leading_controls {
                            parent.ordinal_delta_unproven = true;
                        }
                        project::retain_discovered_delta(&mut request_delta, native_range.end);
                    }
                } else {
                    parent.ordinal_delta_unproven = true;
                    Arc::make_mut(&mut request_delta).items.drain(native_range);
                }
                crate::router::clear_previous_response_id(Arc::make_mut(&mut request));
                parent
            }
        } else if has_explicit_parent {
            self.store
                .materialize_parent(&principal, Arc::make_mut(&mut request))
                .await
                .map_err(|error| match error.as_str() {
                    "item_reference_ambiguous" => BeginError::ItemReferenceAmbiguous,
                    "item_reference_not_found" => BeginError::ItemReferenceNotFound,
                    _ => BeginError::PreviousResponseNotFound,
                })?
        } else if request_has_item_references(&request) {
            return Err(BeginError::ItemReferenceNotFound);
        } else {
            match self
                .store
                .discover_parent(&principal, &mut request, workspace)
                .await
            {
                Ok(Some(discovered)) => {
                    verified_prefix = discovered.verified;
                    project::retain_discovered_delta(&mut request_delta, discovered.matched_items);
                    discovered.active
                }
                Ok(None) | Err(_) => ActiveGenerationChain::default(),
            }
        };
        let mut pending_window_boundary = None;
        if let Some(mut native) = native {
            // The compaction checkpoint replaces its exact source state, but
            // never a separately proved later Generation descendant.
            if parent.parent_id.as_deref() == native.source_generation_id.as_deref() {
                if parent.parent_virtual_window.is_none() && native.source_history.is_some() {
                    parent.parent_virtual_window = native.source_window;
                }
                if let Some(checkpoint) = native.atomic_checkpoint_id.clone() {
                    parent.parent_atomic_checkpoint_id = Some(checkpoint);
                }
                if let Some(turn) = native.logical_turn {
                    parent.parent_logical_turn = Some(turn);
                }
                if let Some(metadata) = native.user_prompt_metadata.clone() {
                    parent.parent_prompt_metadata = Some(metadata);
                    // Compaction has its own admission, not the source node's
                    // admission row. The immutable record is its proof.
                    parent.parent_prompt_admission_id = None;
                }
            }
            parent
                .compaction_record_ids
                .extend(std::mem::take(&mut native.record_ids));
            parent.compaction_record_ids.sort();
            parent.compaction_record_ids.dedup();
            if install_window_boundary {
                pending_window_boundary = Some(Arc::new(native));
            }
        }

        let hydrate = store::request_has_response_artifact_references(&request);
        if hydrate {
            hydrate_response_artifact_references(
                &principal,
                Arc::make_mut(&mut request),
                self.artifacts.as_deref(),
            )
            .await
            .map_err(|_| BeginError::ItemReferenceNotFound)?;
        }
        if let Some(parent_id) = parent.parent_id.as_deref() {
            crate::router::stamp_previous_response_id(Arc::make_mut(&mut request), parent_id);
        }

        let prefix_view = workspace.clone_hash_cache_for(&admission_input);
        // 父代采用后只写了 previous_response_id；附件水合可能改写历史，不签发执行快照证明。
        if !hydrate && let Some(verified) = &mut verified_prefix {
            verified.effective = Some(DiscoveryHashCache::new(Arc::clone(&request)));
        }

        Ok(GenerationChainWrite {
            chain: self.clone(),
            principal,
            parent: Arc::new(parent),
            replayed: None,
            request_delta,
            admission_input,
            prefix_view,
            admission_hash_cache: None,
            verified_prefix,
            prompt_admission: None,
            admitted_history_epoch: None,
            atomic_context: None,
            atomic_guard: None,
            virtual_window: None,
            logical_turn: None,
            history_delta_start: None,
            pending_window_boundary,
            window_proof_missing,
            request,
            provider_context: None,
            id: self.store.allocate_id(),
            discovery_workspace: None,
            staged: None,
            commit_fence: None,
        })
    }

    pub(crate) async fn begin_native_compaction(
        &self,
        principal: Principal,
        request: impl Into<Arc<AiRequest>>,
    ) -> Result<GenerationChainWrite, BeginError> {
        let mut request = request.into();
        Arc::make_mut(&mut request).normalize_parameters();
        self.pending_commits
            .wait_for_relevant(&principal, &request)
            .await;
        let mut workspace = DiscoveryWorkspace::new(
            &principal,
            crate::router::parent_id_from_request(&request).is_none(),
        );
        let mut write = self
            .begin_native_compaction_ready(principal, request, &mut workspace)
            .await?;
        write.finish_discovery(workspace);
        Ok(write)
    }

    async fn begin_native_compaction_ready(
        &self,
        principal: Principal,
        request: Arc<AiRequest>,
        workspace: &mut DiscoveryWorkspace,
    ) -> Result<GenerationChainWrite, BeginError> {
        if crate::router::parent_id_from_request(&request).is_some() {
            return self.begin_ready(principal, request, workspace).await;
        }

        // Native controls authorize a new operation, not replay of the source's effective
        // history or settings. Independently verified client history supplies only ancestry.
        let triggers = request
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| item.is_compaction_trigger())
            .map(|(index, item)| (index, item.clone()))
            .collect::<Vec<_>>();
        let mut source_request = request.as_ref().clone();
        source_request
            .items
            .retain(|item| !item.is_compaction_trigger());
        let client_request = canonical_client_history_request(&source_request).into_owned();
        let leading_controls = source_request.items.len() - client_request.items.len();
        let source_request_arc = Arc::new(source_request);
        let source_prefix = self
            .compaction_source_prefix(&principal, &source_request_arc, false, workspace)
            .await?;
        // 释放 discovery 在 workspace 中对临时 `source_request_arc` 持有的哈希缓存强引用，
        // 使下方 `Arc::unwrap_or_clone` 恢复零拷贝解包，且不影响随后 `begin_ready` 对原始 `request` 的探索。
        workspace.clear_hash_cache_for(&source_request_arc);
        let mut source_request = Arc::unwrap_or_clone(source_request_arc);
        let mut write = self.begin_ready(principal, request, workspace).await?;
        let Some((matched_items, source_id)) = source_prefix else {
            return Ok(write);
        };
        if let Some(boundary_source) = write.parent.parent_id.as_deref() {
            if boundary_source == source_id && write.parent.replacement_client_items.is_none() {
                return Ok(write);
            }
            if boundary_source != source_id {
                self.require_ancestor(&write.principal, &source_id, boundary_source)
                    .await?;
            }
        }
        for (index, item) in triggers {
            source_request.items.insert(index, item);
        }
        write.request = Arc::new(source_request);
        let mut parent = self
            .store
            .source_parent(&write.principal, &source_id, workspace)
            .await
            .map_err(BeginError::compaction_read)?;
        if write.parent.parent_id.as_deref() == Some(source_id.as_str()) {
            if write.parent.parent_atomic_checkpoint_id.is_some() {
                parent.parent_atomic_checkpoint_id =
                    write.parent.parent_atomic_checkpoint_id.clone();
            }
            if write.parent.parent_logical_turn.is_some() {
                parent.parent_logical_turn = write.parent.parent_logical_turn;
            }
            if write.parent.parent_prompt_metadata.is_some() {
                parent.parent_prompt_metadata = write.parent.parent_prompt_metadata.clone();
                parent.parent_prompt_admission_id = write.parent.parent_prompt_admission_id.clone();
            }
        }
        parent.replace_effective_history = true;
        // `client_request` is owned and never read again; move its items into
        // shared handles instead of freezing a borrowed copy.
        parent.replacement_client_items = Some(freeze_items(client_request.items));
        if write
            .parent
            .compaction_input_range
            .as_ref()
            .is_some_and(|range| leading_controls + matched_items >= range.end)
        {
            write.pending_window_boundary = None;
            write.window_proof_missing = false;
        }
        parent.compaction_input_range = write.parent.compaction_input_range.clone();
        parent.compaction_record_ids.extend(std::mem::take(
            &mut Arc::make_mut(&mut write.parent).compaction_record_ids,
        ));
        parent.compaction_record_ids.sort();
        parent.compaction_record_ids.dedup();

        // Count only non-trigger items: the trigger and every unproven input remain new.
        let mut position = 0;
        let delta_items = write
            .request
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                let old_source = if item.is_compaction_trigger() {
                    false
                } else {
                    let old =
                        (leading_controls..leading_controls + matched_items).contains(&position);
                    position += 1;
                    old
                };
                let old_window = parent
                    .compaction_input_range
                    .as_ref()
                    .is_some_and(|range| range.contains(&index));
                (!old_source && !old_window).then(|| item.clone())
            })
            .collect();
        Arc::make_mut(&mut write.request_delta).items = delta_items;
        if request_has_item_references(&write.request) {
            let ingress = ProtocolTransform::inferred_ingress(&write.request)
                .ok_or(BeginError::ItemReferenceNotFound)?;
            self.store
                .resolve_available_item_references(
                    &write.principal,
                    &mut Arc::make_mut(&mut write.request).items,
                    ingress,
                )
                .await
                .map_err(|error| match error.as_str() {
                    "item_reference_ambiguous" => BeginError::ItemReferenceAmbiguous,
                    _ => BeginError::ItemReferenceNotFound,
                })?;
        }
        hydrate_response_artifact_references(
            &write.principal,
            Arc::make_mut(&mut write.request),
            self.artifacts.as_deref(),
        )
        .await
        .map_err(|_| BeginError::ItemReferenceNotFound)?;
        crate::router::stamp_previous_response_id(Arc::make_mut(&mut write.request), &source_id);
        write.parent = Arc::new(parent);
        Ok(write)
    }
}

impl GenerationChainWrite {
    fn finish_discovery(&mut self, workspace: DiscoveryWorkspace) {
        self.discovery_workspace = workspace.into_request();
        // 续片坐标只属于原始客户端窗口。保留 admission_input 供后续匹配，
        // 不让恢复父链、展开标记或 Hook 改写后的执行历史按旧坐标计算来源证明。
        if !self.request.meta.gemini_thought_joins.is_empty() {
            self.request_mut().meta.gemini_thought_joins = Vec::new();
        }
    }

    /// Move the preparation workspace out before model execution or leg cloning.
    pub(crate) fn take_discovery_workspace(&mut self) -> Option<GenerationDiscoveryWorkspace> {
        self.discovery_workspace.take()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct GenerationChainState {
    pub context_fingerprint: String,
    pub context_messages: usize,
    pub model: String,
    pub provider_model: String,
    pub selected_target_key: String,
    canonical_controls_fingerprint: String,
    pub target_namespace: String,
    pub protocol: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt_admission_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt_metadata: Option<UserPromptMetadata>,
    #[serde(default)]
    prompt_zero_proven: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    atomic_checkpoint_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    virtual_window: Option<VirtualWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    logical_turn: Option<LogicalTurn>,
}

impl GenerationChainState {
    fn prompt_zero_proven(&self) -> bool {
        self.prompt_admission_id.is_some()
            && self.prompt_metadata.is_none()
            && self.prompt_zero_proven
    }

    fn heap_bytes(&self) -> usize {
        let Self {
            context_fingerprint,
            context_messages: _,
            model,
            provider_model,
            selected_target_key,
            canonical_controls_fingerprint,
            target_namespace,
            protocol,
            prompt_admission_id,
            prompt_metadata,
            prompt_zero_proven: _,
            atomic_checkpoint_id: _,
            virtual_window: _,
            logical_turn: _,
        } = self;
        [
            context_fingerprint,
            model,
            provider_model,
            selected_target_key,
            canonical_controls_fingerprint,
            target_namespace,
            protocol,
        ]
        .into_iter()
        .fold(
            prompt_admission_id.as_ref().map_or(0, String::capacity)
                + prompt_metadata.as_ref().map_or(0, |metadata| {
                    metadata.user_prompt_id.capacity() + metadata.client_conversation_id.capacity()
                }),
            |bytes, value| bytes.saturating_add(value.capacity()),
        )
    }

    pub(crate) fn from_request(
        request: &AiRequest,
        target_namespace: &str,
        egress: impl Into<Option<ProtocolId>>,
    ) -> Self {
        Self::from_request_with_prefix(request, target_namespace, egress, None)
    }

    pub(crate) fn from_request_with_prefix(
        request: &AiRequest,
        target_namespace: &str,
        egress: impl Into<Option<ProtocolId>>,
        prefix: Option<&DiscoveryHashCache>,
    ) -> Self {
        let hash = window::matching_prefix(request, prefix).map_or_else(
            || {
                stravia_runtime_contract::protocol::ir::canonical::history_context_hash(
                    &request.items,
                )
            },
            |view| view.history_prefixes()[request.items.len()].0,
        );
        Self::from_request_with_context(
            request,
            target_namespace,
            egress,
            (hash, request.items.len()),
        )
    }

    fn from_request_with_context(
        request: &AiRequest,
        target_namespace: &str,
        egress: impl Into<Option<ProtocolId>>,
        context: ([u8; 32], usize),
    ) -> Self {
        let egress = egress.into();
        let mut state = Self {
            context_fingerprint: stravia_runtime_contract::protocol::ir::canonical::hash_hex(
                &context.0,
            ),
            context_messages: context.1,
            provider_model: request.model.clone(),
            target_namespace: target_namespace.to_owned(),
            protocol: egress
                .map(|protocol| protocol.to_string())
                .unwrap_or_default(),
            ..Default::default()
        };
        state.refresh_request_semantics(request);
        state
    }

    pub(crate) fn refresh_request_semantics(&mut self, request: &AiRequest) {
        self.model.clone_from(&request.model);
        self.canonical_controls_fingerprint =
            stravia_runtime_contract::protocol::ir::canonical::hash_hex(
                &stravia_runtime_contract::protocol::ir::canonical::history_request_controls_hash(
                    request,
                ),
            );
    }
    pub(crate) fn with_provider_model(mut self, provider_model: &str) -> Self {
        self.provider_model = provider_model.to_owned();
        self
    }

    pub(crate) fn with_protocol_identity(mut self, protocol: Option<&ProtocolIdentity>) -> Self {
        self.protocol = protocol.map(ToString::to_string).unwrap_or_default();
        self
    }

    pub(crate) fn with_selected_target_key(mut self, target_key: &str) -> Self {
        self.selected_target_key = target_key.to_owned();
        self
    }

    fn compatible_continuation(&self, candidate: &Self) -> bool {
        self.same_target(candidate)
            && self.canonical_controls_fingerprint == candidate.canonical_controls_fingerprint
    }

    fn same_target(&self, candidate: &Self) -> bool {
        self.model == candidate.model
            && self.provider_model == candidate.provider_model
            && self.target_namespace == candidate.target_namespace
            && self.protocol == candidate.protocol
    }

    pub(crate) fn supports_open_responses_continuation(&self) -> bool {
        self.protocol
            == stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24.to_string()
    }

    fn append_output(&mut self, response: &AiResponse) {
        for item in &response.items {
            self.context_fingerprint =
                append_history_context_fingerprint(&self.context_fingerprint, item);
        }
        self.context_messages += response.items.len();
    }
}

#[derive(Clone, Debug, Default)]
struct ActiveGenerationChain {
    pub root_id: Option<String>,
    pub parent_id: Option<String>,
    pub parent_upstream_response_id: Option<String>,
    pub parent_state: Option<GenerationChainState>,
    parent_prompt_admission_id: Option<String>,
    parent_prompt_metadata: Option<UserPromptMetadata>,
    parent_prompt_zero_proven: bool,
    parent_atomic_checkpoint_id: Option<String>,
    parent_virtual_window: Option<VirtualWindow>,
    parent_logical_turn: Option<LogicalTurn>,
    ordinal_delta_unproven: bool,
    // Ancestry-only parents retain affinity without restoring execution state.
    parent_target_key: Option<String>,
    parent_expires_at: Option<std::time::Instant>,
    pub media_turn_messages: Vec<(usize, Vec<String>)>,
    parent_effective_items: Arc<Vec<FrozenItem>>,
    processed_input_items: usize,
    parent_client_items: Arc<Vec<FrozenItem>>,
    // 仅来自物化后按实际客户端窗口重算的摘要，不使用 Provider 的状态指纹。
    parent_client_context: Option<([u8; 32], usize)>,
    replace_effective_history: bool,
    replacement_client_items: Option<Vec<FrozenItem>>,
    compaction_input_range: Option<std::ops::Range<usize>>,
    fresh_inline_states: Vec<AiItem>,
    compaction_record_ids: Vec<String>,
}

impl ActiveGenerationChain {
    /// Hook、工具 ID 映射或脱敏都可能改写执行请求。只有完整规范前缀相等才续算。
    fn request_context_hash(&self, items: &[AiItem]) -> [u8; 32] {
        let prefix = self.parent_client_context.and_then(|(hash, units)| {
            let len = self.parent_client_items.len();
            items_equal(items.get(..len)?, &self.parent_client_items).then_some((len, hash, units))
        });
        history_context_hash_from_prefix(items, prefix).0
    }
}

/// 只在当前主体的一次发现中产生，绑定已逐项核验的两个不可变窗口；
/// 客户端前缀与采用后的执行前缀不一定相同，不能互换证明。
#[derive(Clone, Debug)]
struct VerifiedParentPrefix {
    admission: DiscoveryHashCache,
    matched_items: usize,
    client_parent: Arc<Vec<FrozenItem>>,
    effective_parent: Arc<Vec<FrozenItem>>,
    effective: Option<DiscoveryHashCache>,
}

#[derive(Clone, Debug)]
struct DiscoveredGenerationPrefix {
    pub active: ActiveGenerationChain,
    verified: Option<VerifiedParentPrefix>,
    pub matched_items: usize,
}

#[derive(Clone, Serialize, Deserialize)]
struct RequestDelta<'a> {
    messages: Cow<'a, [FrozenItem]>,
    system: Option<String>,
}

/// Persisted item sequence. Decoding keeps shared [`FrozenItem`] handles so
/// replay can reuse allocations; writing can borrow an owned IR slice directly
/// so persisting a large effective request never freezes (copies) its bodies.
/// Both representations serialize as the same JSON array of items.
#[derive(Clone)]
enum HistoryItems<'a> {
    Frozen(Cow<'a, [FrozenItem]>),
    Borrowed(&'a [AiItem]),
}

impl<'a> HistoryItems<'a> {
    fn shared(items: &'a [FrozenItem]) -> Self {
        Self::Frozen(Cow::Borrowed(items))
    }

    fn borrowed(items: &'a [AiItem]) -> Self {
        Self::Borrowed(items)
    }

    fn as_shared(&self) -> Cow<'_, [FrozenItem]> {
        match self {
            Self::Frozen(items) => Cow::Borrowed(items.as_ref()),
            Self::Borrowed(items) => Cow::Owned(freeze_slice(items)),
        }
    }

    fn into_shared(self) -> Cow<'a, [FrozenItem]> {
        match self {
            Self::Frozen(items) => items,
            Self::Borrowed(items) => Cow::Owned(freeze_slice(items)),
        }
    }
}

impl<'a> From<Vec<FrozenItem>> for HistoryItems<'a> {
    fn from(items: Vec<FrozenItem>) -> Self {
        Self::Frozen(Cow::Owned(items))
    }
}

impl<'a> Serialize for HistoryItems<'a> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Frozen(items) => items.serialize(serializer),
            Self::Borrowed(items) => items.serialize(serializer),
        }
    }
}

impl<'de, 'a> Deserialize<'de> for HistoryItems<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self::Frozen(Cow::Owned(freeze_items(
            Vec::<AiItem>::deserialize(deserializer)?,
        ))))
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum EffectiveHistoryMutation<'a> {
    Append { items: HistoryItems<'a> },
    Replace { items: HistoryItems<'a> },
}

#[derive(Clone, Serialize, Deserialize)]
struct ClientHistoryState {
    #[serde(default)]
    projection_version: u32,
    controls_fingerprint: String,
    context_fingerprint: String,
    context_messages: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_fingerprint: Option<String>,
}

/// Namespace generation stamped on stored reusable prefixes. Bumping the
/// version makes every older index stale at startup rebuild.
// v6 已在 0018 使用，记录的是 SHA-256 消息上下文。v7 必须从载荷重建 BLAKE3。
const GENERATION_PREFIX_NAMESPACE: &str = "stravia-generation-history-v7:";

impl ClientHistoryState {
    fn heap_bytes(&self) -> usize {
        let Self {
            projection_version: _,
            controls_fingerprint,
            context_fingerprint,
            context_messages: _,
            session_fingerprint,
        } = self;
        controls_fingerprint
            .capacity()
            .saturating_add(context_fingerprint.capacity())
            .saturating_add(session_fingerprint.as_ref().map_or(0, String::capacity))
    }

    #[cfg(test)]
    fn from_request_with_count<I: HistoryItem>(request: &AiRequest, items: &[I]) -> (Self, usize) {
        Self::from_request_with_prefix_cache(request, items, None, None)
    }

    fn from_request_with_prefix_cache<I: HistoryItem>(
        request: &AiRequest,
        items: &[I],
        cached_controls: Option<[u8; 32]>,
        cached_prefix: Option<(usize, [u8; 32], usize)>,
    ) -> (Self, usize) {
        let (context, units) = history_context_hash_from_prefix(items, cached_prefix);
        let controls_hash = cached_controls.unwrap_or_else(|| {
            stravia_runtime_contract::protocol::ir::canonical::history_request_controls_hash(
                request,
            )
        });
        (
            Self {
                projection_version:
                    stravia_runtime_contract::turn_chain::REUSABLE_PREFIX_PROJECTION_VERSION,
                controls_fingerprint: stravia_runtime_contract::protocol::ir::canonical::hash_hex(
                    &controls_hash,
                ),
                context_fingerprint: stravia_runtime_contract::protocol::ir::canonical::hash_hex(
                    &context,
                ),
                context_messages: items.len(),
                session_fingerprint: generation_session_fingerprint(request),
            },
            units,
        )
    }

    fn reusable_namespace(&self) -> String {
        if self.session_fingerprint.is_some() {
            format!("{GENERATION_PREFIX_NAMESPACE}session")
        } else {
            format!(
                "{}{}",
                GENERATION_PREFIX_NAMESPACE, self.controls_fingerprint
            )
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(try_from = "EffectiveRequestConfigWire")]
struct EffectiveRequestConfig {
    model: String,
    instructions: Option<String>,
    generation: stravia_runtime_contract::protocol::ir::GenerationConfig,
    tools: Option<Vec<stravia_runtime_contract::protocol::ir::ToolSpec>>,
    tool_choice: Option<stravia_runtime_contract::protocol::ir::ToolChoice>,
    parallel_tool_calls: Option<bool>,
    reasoning: stravia_runtime_contract::protocol::ir::ReasoningConfig,
    response_format: Option<stravia_runtime_contract::protocol::ir::ResponseFormat>,
    #[serde(default)]
    parameters: stravia_runtime_contract::protocol::ir::RequestParameters,
}

/// Read-only v6 persistence adapter. New snapshots serialize only canonical
/// controls; historical extension fields are imported once without any history.
#[derive(Deserialize)]
struct EffectiveRequestConfigWire {
    model: String,
    instructions: Option<String>,
    generation: stravia_runtime_contract::protocol::ir::GenerationConfig,
    tools: Option<Vec<stravia_runtime_contract::protocol::ir::ToolSpec>>,
    tool_choice: Option<stravia_runtime_contract::protocol::ir::ToolChoice>,
    parallel_tool_calls: Option<bool>,
    #[serde(default)]
    disable_parallel_tool_calls: Option<bool>,
    reasoning: stravia_runtime_contract::protocol::ir::ReasoningConfig,
    response_format: Option<stravia_runtime_contract::protocol::ir::ResponseFormat>,
    #[serde(default)]
    parameters: stravia_runtime_contract::protocol::ir::RequestParameters,
    #[serde(default)]
    ext: Option<serde_json::Value>,
}

impl TryFrom<EffectiveRequestConfigWire> for EffectiveRequestConfig {
    type Error = serde_json::Error;

    fn try_from(wire: EffectiveRequestConfigWire) -> Result<Self, Self::Error> {
        let mut request = AiRequest::new(wire.model, Vec::new());
        request.instructions = wire.instructions;
        request.generation = wire.generation;
        request.tools = wire.tools;
        request.tool_choice = wire.tool_choice;
        request.parallel_tool_calls = wire
            .parallel_tool_calls
            .or(wire.disable_parallel_tool_calls.map(|disabled| !disabled));
        request.reasoning = wire.reasoning;
        request.response_format = wire.response_format;
        request.parameters = wire.parameters;
        if let Some(extension) = wire.ext {
            request.import_legacy_responses_extension(extension);
        }
        Ok(Self {
            model: request.model,
            instructions: request.instructions,
            generation: request.generation,
            tools: request.tools,
            tool_choice: request.tool_choice,
            parallel_tool_calls: request.parallel_tool_calls,
            reasoning: request.reasoning,
            response_format: request.response_format,
            parameters: request.parameters,
        })
    }
}

impl EffectiveRequestConfig {
    /// Logical retained size of the request controls carried by a cached
    /// materialization. Exhaustive destructuring guards this snapshot's fields,
    /// not every nested type. Nested control weights are maintained separately;
    /// JSON schemas and native tools are walked without building another DOM.
    fn retained_bytes(&self) -> usize {
        let Self {
            model,
            instructions,
            generation,
            tools,
            tool_choice,
            parallel_tool_calls: _,
            reasoning,
            response_format,
            parameters,
        } = self;
        std::mem::size_of::<Self>()
            .saturating_add(model.len())
            .saturating_add(instructions.as_ref().map_or(0, String::len))
            .saturating_add(generation_config_retained_bytes(generation))
            .saturating_add(
                tools
                    .as_ref()
                    .map_or(0, |tools| tool_specs_retained_bytes(tools)),
            )
            .saturating_add(tool_choice.as_ref().map_or(0, tool_choice_retained_bytes))
            .saturating_add(reasoning_config_retained_bytes(reasoning))
            .saturating_add(
                response_format
                    .as_ref()
                    .map_or(0, response_format_retained_bytes),
            )
            .saturating_add(request_parameters_retained_bytes(parameters))
    }

    fn from_request(request: &AiRequest) -> Self {
        Self {
            model: request.model.clone(),
            instructions: request.instructions.clone(),
            generation: request.generation.clone(),
            tools: request.tools.clone(),
            tool_choice: request.tool_choice.clone(),
            parallel_tool_calls: request.parallel_tool_calls,
            reasoning: request.reasoning.clone(),
            response_format: request.response_format.clone(),
            parameters: request.parameters.clone(),
        }
    }

    fn apply_missing_to(&self, request: &mut AiRequest) {
        if request.model.is_empty() {
            request.model.clone_from(&self.model);
        }
        if request.instructions.is_none()
            && !request.parameters.resets(ParameterReset::Instructions)
        {
            request.instructions.clone_from(&self.instructions);
        }
        macro_rules! inherit_generation {
            ($($field:ident => $reset:ident),* $(,)?) => {
                $(if !request.parameters.resets(ParameterReset::$reset) {
                    inherit_option(&mut request.generation.$field, &self.generation.$field);
                })*
            };
        }
        inherit_generation!(temperature => Temperature, max_tokens => MaxTokens,
            top_p => TopP, presence_penalty => PresencePenalty,
            frequency_penalty => FrequencyPenalty);
        inherit_option(&mut request.generation.seed, &self.generation.seed);
        inherit_option(&mut request.generation.stop, &self.generation.stop);
        // 协议的 tools 是一份声明，解码后才分为普通工具和原生工具。替换其中
        // 任一类时，另一类和父轮强制选择都不能从旧列表复活。
        if request.tools.is_none()
            && request.parameters.native_tools.is_empty()
            && !request.parameters.resets(ParameterReset::NativeTools)
        {
            request.tools.clone_from(&self.tools);
            request
                .parameters
                .native_tools
                .clone_from(&self.parameters.native_tools);
            inherit_option(&mut request.tool_choice, &self.tool_choice);
        }
        if !request.parameters.resets(ParameterReset::ParallelToolCalls) {
            inherit_option(&mut request.parallel_tool_calls, &self.parallel_tool_calls);
        }
        if request.reasoning.level.is_none()
            && request.reasoning.summary.is_none()
            && request.reasoning.target_control.is_none()
            && !request.parameters.resets(ParameterReset::Reasoning)
        {
            request.reasoning = self.reasoning.clone();
            if request.parameters.resets(ParameterReset::ReasoningLevel) {
                request.reasoning.level = None;
                request.reasoning.target_control = None;
            }
            if request.parameters.resets(ParameterReset::ReasoningSummary) {
                request.reasoning.summary = None;
            }
        }
        if !request.parameters.resets(ParameterReset::ResponseFormat) {
            inherit_option(&mut request.response_format, &self.response_format);
            if request
                .parameters
                .resets(ParameterReset::ResponseFormatStrict)
                && let Some(stravia_runtime_contract::protocol::ir::ResponseFormat::JsonSchema {
                    strict,
                    ..
                }) = &mut request.response_format
            {
                *strict = None;
            }
        }
        inherit_parameters(&mut request.parameters, &self.parameters);
    }
}

fn inherit_option<T: Clone>(current: &mut Option<T>, parent: &Option<T>) {
    if current.is_none() {
        current.clone_from(parent);
    }
}
fn inherit_parameters(
    current: &mut stravia_runtime_contract::protocol::ir::RequestParameters,
    parent: &stravia_runtime_contract::protocol::ir::RequestParameters,
) {
    macro_rules! inherit {
        ($($field:ident),* $(,)?) => {
            $(inherit_option(&mut current.$field, &parent.$field);)*
        };
    }
    inherit!(
        top_k,
        min_p,
        repetition_penalty,
        candidate_count,
        logit_bias,
        modalities,
        audio,
        metadata,
        compaction
    );
    macro_rules! inherit_resettable {
        ($($field:ident => $reset:ident),* $(,)?) => {
            $(if !current.resets(ParameterReset::$reset) {
                inherit_option(&mut current.$field, &parent.$field);
            })*
        };
    }
    inherit_resettable!(
        logprobs => Logprobs,
        verbosity => Verbosity,
        max_tool_calls => MaxToolCalls,
        background => Background,
        truncation => Truncation,
        end_user_id => EndUser,
        service_tier => ServiceTier,
    );
    if !current.resets(ParameterReset::CacheKey) {
        inherit_option(&mut current.cache.key, &parent.cache.key);
    }
    if !current.resets(ParameterReset::CacheRetention) {
        inherit_option(&mut current.cache.retention, &parent.cache.retention);
    }
    // 留存、预热与续接身份只属于本轮请求，不能作为父请求的生成默认值继承。
    // 重置只阻止本轮继承，不能成为后续请求的默认值。
}

/// Persisted upstream response whose item vector is shared as immutable
/// handles. Serialization emits exactly the [`AiResponse`] object, so payloads
/// and cache entries keep their established shape.
#[derive(Clone, Debug)]
struct FrozenResponse {
    response: AiResponse,
    items: Vec<FrozenItem>,
}

impl FrozenResponse {
    fn new(mut response: AiResponse) -> Self {
        let items = std::mem::take(&mut response.items)
            .into_iter()
            .map(FrozenItem::new)
            .collect();
        Self { response, items }
    }

    fn items(&self) -> &[FrozenItem] {
        &self.items
    }

    fn vendor(&self) -> &stravia_runtime_contract::protocol::ir::vendor_ext::VendorExtensions {
        &self.response.vendor
    }

    fn take_items(&mut self) -> Vec<FrozenItem> {
        std::mem::take(&mut self.items)
    }

    /// Boundary conversion for legacy fallbacks that still need an owned view.
    fn to_owned_response(&self) -> AiResponse {
        let mut response = self.response.clone();
        response.items = owned_items(&self.items);
        response
    }
}

impl Serialize for FrozenResponse {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        // Exhaustive destructuring mirrors AiResponse's fields: a new field must
        // be classified here before this compiles. Trusted media turn IDs are
        // skipped by AiResponse and persisted separately by the node.
        let AiResponse {
            id,
            model,
            items: _,
            stop_reason,
            usage,
            error,
            vendor,
            trusted_media_turn_ids: _,
        } = &self.response;
        let mut state = serializer.serialize_struct("AiResponse", 7)?;
        state.serialize_field("id", id)?;
        state.serialize_field("model", model)?;
        state.serialize_field("items", &self.items)?;
        state.serialize_field("stop_reason", stop_reason)?;
        state.serialize_field("usage", usage)?;
        state.serialize_field("error", error)?;
        state.serialize_field("vendor", vendor)?;
        state.end()
    }
}

impl<'de> Deserialize<'de> for FrozenResponse {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self::new(AiResponse::deserialize(deserializer)?))
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct PersistedResponseNode<'a> {
    client_delta: RequestDelta<'a>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_output: Option<Vec<FrozenItem>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_history_mutation: Option<EffectiveHistoryMutation<'a>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    compaction_record_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effective_history_mutation: Option<EffectiveHistoryMutation<'a>>,
    effective_system: Option<String>,
    effective_output: FrozenResponse,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_history: Option<ClientHistoryState>,
    trusted_media_turn_ids: Vec<String>,
    upstream_response_id: Option<String>,
    effective_state: GenerationChainState,
    effective_request: Option<EffectiveRequestConfig>,
}

#[cfg(test)]
mod tests;
