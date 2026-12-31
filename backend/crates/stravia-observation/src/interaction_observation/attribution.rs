//! Run Attribution owns the single decision "这次 Inference Run 归入哪个 Connect
//! Client Interaction". It consumes caller-confirmed `AdmissionFacts`, merges
//! in-memory tail evidence with persisted evidence through the
//! `AttributionEvidence` seam, and produces an `Attribution` the writer only
//! persists and publishes. ADR-0053 fixes the decision semantics; this module
//! owns where they are computed.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::protocol::ir::AiRequest;
use stravia_runtime_contract::protocol::ir::canonical;

use crate::seam::{AncestorHistorySource, AncestorVisitWorkspace};

use super::{
    grouping::{AssignInput, DiagnosticKind, DiagnosticSource, GroupingIndex, ObservedParent},
    store::{ObservationStore, ReferenceRow, SourceRow},
    tail::{MAX_CANDIDATES, TailIndex, Window},
    types::{RunEvent, RunStart},
};

// TailIndex keys are process-local. Length-prefix the principal so even an
// absent snapshot is distinct from every (principal, project) pair.
fn tail_key(principal: &str, project_id: Option<&str>) -> String {
    match project_id {
        Some(project) => format!("{}:{principal}{project}", principal.len()),
        None => format!(":{principal}"),
    }
}

/// Inputs for the tail-diagnostic pass: the admitted run identity plus the
/// captured request window (or its overflow marker) and timing facts.
struct DiscoverInput<'a> {
    run_id: &'a str,
    principal: &'a str,
    project_id: Option<&'a str>,
    generation_parent_id: Option<&'a str>,
    input: Option<&'a Window>,
    input_overflow: bool,
    ingress_received_at: i64,
    now: i64,
    tool_result_relation: ToolResultRelation,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToolResultRelation {
    Unproven,
    UserOnlyReplay,
    EditedUserBranch,
}

/// Caller-confirmed admission inputs: the received client items plus the facts
/// Generation Chain already confirmed (ADR-0040/0020 keep those caller-side).
/// Grouping evidence — tail window, canonical fingerprint, ingress receipt — is
/// computed inside this module and never trusted from callers.
#[derive(Debug, Clone)]
pub struct AdmissionFacts {
    /// The received canonical client request; never restored or effective
    /// history. Tail evidence reads `client_request.items`; the retry
    /// fingerprint covers the whole semantic request, excluding only its
    /// per-attempt correlation ID, per the documented contract.
    pub client_request: Arc<AiRequest>,
    pub has_new_user: bool,
    pub has_matching_pending_tool_result: bool,
    pub generation_root_id: Option<String>,
    pub generation_parent_id: Option<String>,
}

/// Bounded, locally derived admission evidence. The writer never retains the
/// full request while waiting for SQL; attribution still owns both projections.
pub(super) struct PreparedAdmission {
    pub(super) has_new_user: bool,
    pub(super) has_matching_pending_tool_result: bool,
    pub(super) generation_root_id: Option<String>,
    pub(super) generation_parent_id: Option<String>,
    received_input: Option<Window>,
    input_overflow: bool,
    canonical_fingerprint: String,
    fingerprint_gap: bool,
}

impl PreparedAdmission {
    pub(super) fn logical_bytes(&self) -> usize {
        self.received_input
            .as_ref()
            .map_or(0, Window::logical_bytes)
            + self.canonical_fingerprint.len()
            + self.generation_root_id.as_ref().map_or(0, String::len)
            + self.generation_parent_id.as_ref().map_or(0, String::len)
    }
}

impl AdmissionFacts {
    #[cfg(test)]
    pub(super) fn prepare(self, run_id: &str) -> PreparedAdmission {
        self.prepare_with_prefix(run_id, None)
    }

    pub(super) fn prepare_with_prefix(
        self,
        run_id: &str,
        prefix: Option<&stravia_runtime_contract::protocol::ir::CanonicalPrefixView>,
    ) -> PreparedAdmission {
        let items = &self.client_request.items;
        let received_input = Window::capture_received_input(items);
        let input_overflow = received_input.is_none() && !items.is_empty();
        let (canonical_fingerprint, fingerprint_gap) =
            request_fingerprint(&self.client_request, run_id, prefix);
        PreparedAdmission {
            has_new_user: self.has_new_user,
            has_matching_pending_tool_result: self.has_matching_pending_tool_result,
            generation_root_id: self.generation_root_id,
            generation_parent_id: self.generation_parent_id,
            received_input,
            input_overflow,
            canonical_fingerprint,
            fingerprint_gap,
        }
    }
}

/// One admission's resolved placement plus the diagnostic event to persist.
/// The writer persists placement and moves the already captured received window
/// into the bounded cache; it never recaptures or interprets request history.
pub(super) struct Attribution {
    /// Admission's caller fact, refined only by strict received-history proof.
    pub has_new_user: bool,
    pub interaction_id: String,
    pub parent_run_id: Option<String>,
    pub parent_interaction_id: Option<String>,
    pub inferred_retry: bool,
    pub grouping_reason: &'static str,
    pub diagnostic_source_run_id: Option<String>,
    pub interrupt_parent: bool,
    pub diagnostic_event: Option<RunEvent>,
    /// Ingress receipt captured at admission; persisted as the run's start.
    pub ingress_received_at: i64,
    /// The persisted generation-parent lookup failed; the admission proceeds
    /// unparented and the writer records the observation gap.
    pub parent_evidence_error: Option<anyhow::Error>,
    /// The canonical request failed to serialize for fingerprinting; the
    /// writer marks the run's trace partial as `observation_gap`.
    pub fingerprint_gap: bool,
    pub received_input: Option<Window>,
    pub replayed_client_tool_results: bool,
}

/// Materialized tail evidence for one requested source.
#[derive(Clone)]
pub(super) enum SourceWindow {
    Captured(Box<Window>),
    Unavailable,
    ResourceLimit,
}

pub(super) struct WindowSource<'a> {
    run: &'a str,
    interaction: &'a str,
    day: Option<chrono::NaiveDate>,
    node: Option<&'a str>,
}

fn reference_day(rows: &[ReferenceRow], run: &str, interaction: &str) -> Option<chrono::NaiveDate> {
    rows.iter()
        .find(|(_, r, i, _)| r == run && i == interaction)
        .and_then(|row| row.3)
}

/// Persisted attribution evidence. `ObservationEvidence` is backed by the
/// observation tables plus Generation Chain ancestor items; tests drive the
/// same production merge path through an in-memory adapter.
#[async_trait]
pub(super) trait AttributionEvidence {
    /// Persisted receipts only: a cached admission alone is not receipt evidence.
    async fn client_tool_result_sources(
        &self,
        principal: &str,
        project_id: Option<&str>,
        tool_ids: &[String],
        now: i64,
    ) -> anyhow::Result<Vec<SourceRow>>;

    async fn pending_tool_sources(
        &self,
        principal: &str,
        project_id: Option<&str>,
        tool_ids: &[String],
        now: i64,
    ) -> anyhow::Result<Vec<ReferenceRow>>;

    async fn delivered_marker_sources(
        &self,
        principal: &str,
        project_id: Option<&str>,
        excluding: &str,
        marker_references: &[String],
        now: i64,
    ) -> anyhow::Result<Vec<ReferenceRow>>;

    /// `(run_id, interaction_id, generation_node_id, partition_day)` rows whose retained
    /// last-unit hash appears in the admitted window.
    async fn tail_sources_by_hashes(
        &self,
        principal: &str,
        project_id: Option<&str>,
        excluding: &str,
        hashes: &[String],
        now: i64,
    ) -> anyhow::Result<Vec<SourceRow>>;

    /// Windows behind persisted sources, in exactly the requested order.
    /// `received_input_only` captures the client-input boundary before that
    /// source's output, so restart recovery cannot mistake output for a receipt.
    /// Missing node ids are resolved from their source runs. Generation Chain
    /// reuses validated ancestor deltas within this admission, while this seam
    /// retains only windows belonging to the requested candidates.
    async fn source_windows(
        &self,
        principal: &str,
        sources: &[WindowSource<'_>],
        preferred_head: Option<&str>,
        received_input_only: bool,
        workspace: &mut Option<AncestorVisitWorkspace>,
    ) -> anyhow::Result<Vec<SourceWindow>>;

    async fn delivery_completed_at(&self, run_id: &str) -> anyhow::Result<Option<i64>>;

    async fn observed_generation_parent(
        &self,
        generation_node_id: &str,
        principal: &str,
    ) -> anyhow::Result<Option<ObservedParent>>;
}

/// Production evidence adapter. Ancestor items come from Generation Chain, which
/// owns the turn-chain schema; observation never touches those tables.
#[derive(Clone)]
pub(super) struct ObservationEvidence {
    store: ObservationStore,
    generations: Arc<dyn AncestorHistorySource>,
}

impl ObservationEvidence {
    pub(super) fn new(
        store: ObservationStore,
        generations: Arc<dyn AncestorHistorySource>,
    ) -> Self {
        Self { store, generations }
    }
}

#[async_trait]
impl AttributionEvidence for ObservationEvidence {
    async fn client_tool_result_sources(
        &self,
        principal: &str,
        project_id: Option<&str>,
        tool_ids: &[String],
        _now: i64,
    ) -> anyhow::Result<Vec<SourceRow>> {
        self.store
            .client_tool_result_sources(principal, project_id, tool_ids)
            .await
    }

    async fn pending_tool_sources(
        &self,
        principal: &str,
        project_id: Option<&str>,
        tool_ids: &[String],
        now: i64,
    ) -> anyhow::Result<Vec<ReferenceRow>> {
        self.store
            .pending_tool_sources(principal, project_id, tool_ids, now)
            .await
    }

    async fn delivered_marker_sources(
        &self,
        principal: &str,
        project_id: Option<&str>,
        excluding: &str,
        marker_references: &[String],
        now: i64,
    ) -> anyhow::Result<Vec<ReferenceRow>> {
        self.store
            .delivered_marker_sources(principal, project_id, excluding, marker_references, now)
            .await
    }

    async fn tail_sources_by_hashes(
        &self,
        principal: &str,
        project_id: Option<&str>,
        excluding: &str,
        hashes: &[String],
        now: i64,
    ) -> anyhow::Result<Vec<SourceRow>> {
        self.store
            .tail_sources_by_hashes(principal, project_id, excluding, hashes, now)
            .await
    }

    async fn source_windows(
        &self,
        principal: &str,
        sources: &[WindowSource<'_>],
        preferred_head: Option<&str>,
        received_input_only: bool,
        workspace: &mut Option<AncestorVisitWorkspace>,
    ) -> anyhow::Result<Vec<SourceWindow>> {
        let mut resolved_nodes = Vec::with_capacity(sources.len());
        for source in sources {
            resolved_nodes.push(match source.node {
                Some(node) => Some(Cow::Borrowed(node)),
                None => self
                    .store
                    .tail_generation_node(source.run, principal, source.interaction, source.day)
                    .await?
                    .map(Cow::Owned),
            });
        }

        let mut windows: Vec<Option<SourceWindow>> = resolved_nodes
            .iter()
            .map(|node| node.is_none().then_some(SourceWindow::Unavailable))
            .collect();
        // Principal::new asserts an authenticated key identity; a principal that
        // cannot form one declines every candidate instead of panicking the writer.
        if principal.is_empty() || principal == "anonymous" {
            return Ok(windows
                .into_iter()
                .map(|window| window.unwrap_or(SourceWindow::Unavailable))
                .collect());
        }

        let mut candidate_positions: HashMap<&str, Vec<usize>> = HashMap::new();
        let mut visit_order = Vec::new();
        for (index, node) in resolved_nodes.iter().enumerate() {
            let Some(node) = node.as_deref() else {
                continue;
            };
            candidate_positions
                .entry(node)
                .or_insert_with(|| {
                    visit_order.push(node);
                    Vec::new()
                })
                .push(index);
        }
        if let Some(preferred_head) = preferred_head
            && let Some(index) = visit_order.iter().position(|node| *node == preferred_head)
        {
            let preferred = visit_order.remove(index);
            visit_order.insert(0, preferred);
        }

        let principal = Principal::new(principal);
        for node in visit_order {
            let Some(positions) = candidate_positions.get(node) else {
                continue;
            };
            if positions.iter().all(|index| windows[*index].is_some()) {
                continue;
            }
            let available = self
                .generations
                .visit_ancestor_client_items(
                    &principal,
                    node,
                    workspace,
                    &mut |visited_node, items, input_end| {
                        let Some(positions) = candidate_positions.get(visited_node) else {
                            return;
                        };
                        let Some((&last, duplicates)) = positions.split_last() else {
                            return;
                        };
                        if windows[last].is_some() {
                            return;
                        }
                        let captured = if received_input_only {
                            Window::capture_received_input(&items[..input_end])
                        } else {
                            Window::capture_delivered(&items[..input_end], &items[input_end..])
                        }
                        .map(Box::new)
                        .map(SourceWindow::Captured)
                        .unwrap_or(SourceWindow::ResourceLimit);
                        for index in duplicates {
                            windows[*index] = Some(captured.clone());
                        }
                        windows[last] = Some(captured);
                    },
                )
                .await?;
            if !available || positions.iter().any(|index| windows[*index].is_none()) {
                for index in positions {
                    windows[*index] = Some(SourceWindow::Unavailable);
                }
            }
        }

        Ok(windows
            .into_iter()
            .map(|window| window.unwrap_or(SourceWindow::Unavailable))
            .collect())
    }

    async fn delivery_completed_at(&self, run_id: &str) -> anyhow::Result<Option<i64>> {
        self.store.delivery_completed_at(run_id).await
    }

    async fn observed_generation_parent(
        &self,
        generation_node_id: &str,
        principal: &str,
    ) -> anyhow::Result<Option<ObservedParent>> {
        self.store
            .observed_generation_parent(generation_node_id, principal)
            .await
    }
}

/// The deep module: the only place tail evidence, persisted evidence, and the
/// ADR-0053 decision table meet. `TailIndex` and `GroupingIndex` are internal
/// kernels; callers interact only through `admit` and the lifecycle methods.
pub(super) struct RunAttribution<E> {
    evidence: E,
    tail: TailIndex,
    grouping: GroupingIndex,
}

impl<E: AttributionEvidence> RunAttribution<E> {
    pub(super) fn new(evidence: E) -> Self {
        Self {
            evidence,
            tail: TailIndex::default(),
            grouping: GroupingIndex::default(),
        }
    }

    /// 精确父链、缺失或逐出的尾窗口仍先落收据。其余情况只排除尾指纹、
    /// 待回传工具和已交付 Marker 均无交集的来源；命中后仍按持久证据裁决。
    pub(super) fn receipt_dependency<'a>(
        &'a self,
        project_id: Option<&str>,
        start: &RunStart,
        facts: &'a PreparedAdmission,
    ) -> impl Fn(&str, Option<super::store::TailSource<'_>>) -> bool + 'a {
        let candidates = facts
            .received_input
            .as_ref()
            .filter(|_| facts.generation_parent_id.is_none())
            .map(|input| {
                (
                    self.tail
                        .fingerprint_runs(input, &tail_key(&start.principal, project_id)),
                    input.current_tail_tool_ids(),
                    input.last_assistant_markers(),
                )
            });
        move |run, tail| {
            let (Some((runs, tools, markers)), Some(tail)) = (&candidates, tail) else {
                return true;
            };
            !self.tail.has_run(run)
                || runs.iter().any(|candidate| candidate == run)
                || tools
                    .as_ref()
                    .is_some_and(|ids| tail.pending_tool_ids.iter().any(|id| ids.contains(id)))
                || markers.is_some_and(|m| {
                    tail.delivered_markers
                        .iter()
                        .any(|id| m.references.contains(id))
                })
        }
    }

    /// Resolves one admission. `ingress_received_at` is the receipt captured at
    /// ingress; the module stamps it onto the attribution — callers ship no
    /// placeholder.
    #[tracing::instrument(
        target = "stravia::perf",
        name = "observation.attribution.admit",
        skip_all
    )]
    pub(super) async fn admit(
        &mut self,
        project_id: Option<&str>,
        start: &RunStart,
        facts: &mut PreparedAdmission,
        ingress_received_at: i64,
        now: i64,
    ) -> Attribution {
        let input = facts.received_input.take();
        let input_overflow = facts.input_overflow;
        let canonical_fingerprint = &facts.canonical_fingerprint;
        let fingerprint_gap = facts.fingerprint_gap;
        // 只在本次准入中复用有界祖先证据，不把诊断缓存变成历史事实源。
        let mut history = None;
        let mut parent_evidence_error = None;
        let tool_result_relation = match input.as_ref() {
            Some(input) => {
                self.received_tool_result_relation(
                    &start.principal,
                    project_id,
                    input,
                    now,
                    &mut history,
                )
                .await
            }
            None => ToolResultRelation::Unproven,
        };
        let replayed_client_tool_results = tool_result_relation != ToolResultRelation::Unproven;
        let parent = match facts.generation_parent_id.as_deref() {
            Some(node) => match self
                .evidence
                .observed_generation_parent(node, &start.principal)
                .await
            {
                Ok(parent) => parent,
                Err(error) => {
                    parent_evidence_error = Some(error);
                    None
                }
            },
            None => None,
        };
        let project_boundary = parent
            .as_ref()
            .is_some_and(|parent| parent.project_id.as_deref() != project_id);
        let parent = parent.filter(|_| !project_boundary);
        // The tail diagnostic also runs with a confirmed Generation parent: the
        // persisted event separates a model-switched continuation (input carries
        // the intermediate turn) from a real fork of the original chain.
        let (diagnostic, diagnostic_event) = self
            .discover(
                DiscoverInput {
                    run_id: &start.id,
                    principal: &start.principal,
                    project_id,
                    generation_parent_id: facts.generation_parent_id.as_deref(),
                    input: input.as_ref(),
                    input_overflow,
                    ingress_received_at,
                    now,
                    tool_result_relation,
                },
                &mut history,
            )
            .await;
        let historical_user = if facts.has_new_user
            && let Some(input) = input.as_ref()
        {
            let source = diagnostic
                .as_ref()
                .map(|s| WindowSource {
                    run: &s.run_id,
                    interaction: &s.interaction_id,
                    day: s.partition_day,
                    node: None,
                })
                .or_else(|| {
                    parent.as_ref().map(|p| WindowSource {
                        run: &p.run_id,
                        interaction: &p.interaction_id,
                        day: p.partition_day,
                        node: None,
                    })
                });
            match source {
                Some(source) => {
                    self.historical_user(&start.principal, source, input, now, &mut history)
                        .await
                }
                None => false,
            }
        } else {
            false
        };
        let has_new_user = facts.has_new_user && !historical_user;
        let assignment = self.grouping.assign(
            AssignInput {
                run_id: &start.id,
                principal: &start.principal,
                project_id,
                canonical_fingerprint,
                has_new_user: facts.has_new_user,
                has_matching_pending_tool_result: facts.has_matching_pending_tool_result
                    && !replayed_client_tool_results,
                generation_parent_id: facts.generation_parent_id.as_deref(),
                ingress_received_at,
            },
            now,
            parent.as_ref(),
            diagnostic.as_ref(),
        );
        // Placement remains governed by ADR-0053. The stricter input-origin
        // decision only controls observation metadata and user input publication.
        let has_new_user = has_new_user && !assignment.inferred_retry;
        self.grouping.set_has_new_user(&start.id, has_new_user);
        Attribution {
            has_new_user,
            interaction_id: assignment.interaction_id,
            parent_run_id: assignment.parent_run_id,
            parent_interaction_id: assignment.parent_interaction_id,
            inferred_retry: assignment.inferred_retry,
            grouping_reason: if project_boundary && assignment.grouping_reason == "unmatched_parent"
            {
                "new_root"
            } else {
                assignment.grouping_reason
            },
            diagnostic_source_run_id: assignment.diagnostic_source_run_id,
            interrupt_parent: assignment.interrupt_parent,
            diagnostic_event,
            ingress_received_at,
            parent_evidence_error,
            fingerprint_gap,
            received_input: input,
            replayed_client_tool_results,
        }
    }

    /// A completed delivery contributes its input+output window as tail evidence.
    pub(super) fn insert_tail_source(
        &mut self,
        run_id: String,
        window: Window,
        expires_at: i64,
        principal: String,
        interaction_id: String,
    ) {
        let key = tail_key(&principal, self.grouping.project_for_run(&run_id));
        self.tail
            .insert(run_id, window, expires_at, key, interaction_id);
    }

    pub(super) fn cache_received_input(&mut self, run_id: String, window: Window, expires_at: i64) {
        self.tail.cache_received_input(run_id, window, expires_at);
    }

    async fn received_tool_result_relation(
        &self,
        principal: &str,
        project_id: Option<&str>,
        input: &Window,
        now: i64,
        workspace: &mut Option<AncestorVisitWorkspace>,
    ) -> ToolResultRelation {
        if !input.has_received_items() {
            return ToolResultRelation::Unproven;
        }
        let Some(ids) = input.current_tail_tool_ids() else {
            return ToolResultRelation::Unproven;
        };
        let sources = match self
            .evidence
            .client_tool_result_sources(principal, project_id, &ids, now)
            .await
        {
            Ok(sources) => sources,
            Err(error) => {
                tracing::debug!(
                    cause = %super::writer::redacted_persist_cause(&error),
                    "received tool-result evidence lookup failed"
                );
                return ToolResultRelation::Unproven;
            }
        };
        if sources.len() > MAX_CANDIDATES {
            return ToolResultRelation::Unproven;
        }
        let mut relation = ToolResultRelation::Unproven;
        let mut unloaded = Vec::new();
        for (run, interaction, node, day) in &sources {
            if let Some(old) = self.tail.received_input(run, now) {
                if old.is_received_prefix_with_only_new_users(input) {
                    return ToolResultRelation::UserOnlyReplay;
                }
                if old.is_received_input_with_edited_user_tail(input) {
                    relation = ToolResultRelation::EditedUserBranch;
                }
            } else {
                unloaded.push(WindowSource {
                    run,
                    interaction,
                    node: node.as_deref(),
                    day: *day,
                });
            }
        }
        if unloaded.is_empty() {
            return relation;
        }
        let windows = match self
            .evidence
            .source_windows(principal, &unloaded, None, true, workspace)
            .await
        {
            Ok(windows) => windows,
            Err(error) => {
                tracing::debug!(
                    cause = %super::writer::redacted_persist_cause(&error),
                    "received client-input evidence materialization failed"
                );
                return relation;
            }
        };
        if windows.len() == unloaded.len() {
            for window in windows {
                if let SourceWindow::Captured(old) = window {
                    if old.is_received_prefix_with_only_new_users(input) {
                        return ToolResultRelation::UserOnlyReplay;
                    }
                    if old.is_received_input_with_edited_user_tail(input) {
                        relation = ToolResultRelation::EditedUserBranch;
                    }
                }
            }
        }
        relation
    }

    pub(super) fn sweep(&mut self, now: i64) {
        self.tail.sweep(now);
        self.grouping.sweep(now);
    }

    /// Tail evidence follows the retention setting; grouping assignments are
    /// dropped separately through `forget_interactions` after an actual purge.
    pub(super) fn clear_tail(&mut self) {
        self.tail = TailIndex::default();
    }

    pub(super) fn forget_interactions(&mut self, removed: &[String]) {
        self.grouping.forget_interactions(removed);
    }

    pub(super) fn abandon_admission(&mut self, run_id: &str) {
        // SQL 准入失败后不能继续把内存分组当作已经存在的外键父项。
        self.grouping.forget_run(run_id);
    }

    pub(super) fn interaction_for_run(&self, run_id: &str) -> Option<&str> {
        self.grouping.interaction_for_run(run_id)
    }

    pub(super) fn has_new_user(&self, run_id: &str) -> bool {
        self.grouping.has_new_user(run_id)
    }

    async fn historical_user(
        &self,
        principal: &str,
        source: WindowSource<'_>,
        input: &Window,
        now: i64,
        workspace: &mut Option<AncestorVisitWorkspace>,
    ) -> bool {
        if !input.has_received_items() {
            return false;
        }
        if let Some(old) = self.tail.received_input(source.run, now) {
            return old.is_received_prefix_with_tool_continuation(input);
        }
        let sources = [source];
        match self
            .evidence
            .source_windows(principal, &sources, None, true, workspace)
            .await
        {
            Ok(windows) if windows.len() == 1 => {
                matches!(&windows[0], SourceWindow::Captured(old)
                    if old.is_received_prefix_with_tool_continuation(input))
            }
            Ok(_) => false,
            Err(error) => {
                tracing::debug!(
                    cause = %super::writer::redacted_persist_cause(&error),
                    "historical user input evidence materialization failed"
                );
                false
            }
        }
    }

    pub(super) fn output_committed(&mut self, run_id: &str) {
        self.grouping.output_committed(run_id);
    }

    pub(super) fn finish(&mut self, run_id: &str, status: &str, now: i64) {
        self.grouping.finish(run_id, status, now);
    }

    /// Confirmed current-tool continuation: the request tail submits results for
    /// the source run's pending client tool calls. A unique, unexpired pending
    /// source is required; that index is authoritative, so attribution never
    /// re-materializes the source window to prove the same IDs again.
    async fn current_tool_source(
        &self,
        principal: &str,
        project_id: Option<&str>,
        key: &str,
        input: &Window,
        ingress_received_at: i64,
        now: i64,
    ) -> Option<DiagnosticSource> {
        let ids = input.current_tail_tool_ids()?;
        let rows = self
            .evidence
            .pending_tool_sources(principal, project_id, &ids, now)
            .await
            .ok()?;
        let mut source = None;
        for id in &ids {
            let mut matches: Vec<(String, String)> = self.tail.pending_runs(id, key, now);
            for (tool_id, run, interaction, _) in &rows {
                if tool_id == id && !matches.iter().any(|(existing, _)| existing == run) {
                    matches.push((run.clone(), interaction.clone()));
                }
            }
            if matches.len() != 1 {
                return None;
            }
            match &source {
                None => source = Some(matches[0].clone()),
                Some(existing) if existing.0 != matches[0].0 => return None,
                Some(_) => {}
            }
        }
        let (run_id, interaction_id) = source?;
        let delivery_completed_at = self.evidence.delivery_completed_at(&run_id).await.ok()??;
        if delivery_completed_at > ingress_received_at {
            return None;
        }
        Some(DiagnosticSource {
            partition_day: reference_day(&rows, &run_id, &interaction_id),
            run_id,
            interaction_id,
            delivery_completed_at: Some(delivery_completed_at),
            kind: DiagnosticKind::CurrentTool,
            user_after_match: false,
        })
    }

    async fn discover(
        &self,
        discovery: DiscoverInput<'_>,
        workspace: &mut Option<AncestorVisitWorkspace>,
    ) -> (Option<DiagnosticSource>, Option<RunEvent>) {
        let DiscoverInput {
            run_id,
            principal,
            project_id,
            generation_parent_id,
            input,
            input_overflow,
            ingress_received_at,
            now,
            tool_result_relation,
        } = discovery;
        if input_overflow {
            return (None, Some(tail_status_event("resource_limit")));
        }
        let Some(input) = input else {
            return (None, None);
        };
        let key = tail_key(principal, project_id);
        // 历史编辑可能只保留较早的生成前缀；当前工具结果仍能确认实际续接来源。
        if tool_result_relation != ToolResultRelation::UserOnlyReplay
            && let Some(mut source) = self
                .current_tool_source(principal, project_id, &key, input, ingress_received_at, now)
                .await
        {
            if tool_result_relation == ToolResultRelation::EditedUserBranch {
                source.kind = DiagnosticKind::ToolResultBranch;
            }
            return (Some(source), None);
        }
        let mut loaded = Vec::new();
        let mut unloaded = Vec::new();
        let mut seen = HashSet::new();
        for run in self.tail.fingerprint_runs(input, &key) {
            if !seen.insert(run.clone()) {
                continue;
            }
            let Some(window) = self.tail.window(&run) else {
                continue;
            };
            let Some(interaction) = self.tail.interaction(&run) else {
                continue;
            };
            loaded.push((run, interaction.to_owned(), window));
        }
        let Ok(rows) = self
            .evidence
            .tail_sources_by_hashes(principal, project_id, run_id, &input.unit_hash_hexes(), now)
            .await
        else {
            if generation_parent_id.is_some() {
                return (None, None);
            }
            return (None, Some(tail_status_event("index_unavailable")));
        };
        for (run, interaction, node, day) in &rows {
            if !seen.insert(run.clone()) {
                continue;
            }
            if let Some(window) = self.tail.window(run) {
                loaded.push((run.clone(), interaction.clone(), window));
            } else {
                unloaded.push(WindowSource {
                    run,
                    interaction,
                    node: node.as_deref(),
                    day: *day,
                });
            }
        }
        if loaded.len() + unloaded.len() > MAX_CANDIDATES {
            return (None, Some(tail_status_event("resource_limit")));
        }
        // 缓存窗口直接借用；冷路径只保留证据层已经捕获的窗口。
        let windows;
        if !unloaded.is_empty() {
            windows = match self
                .evidence
                .source_windows(principal, &unloaded, generation_parent_id, false, workspace)
                .await
            {
                Ok(windows) if windows.len() == unloaded.len() => windows,
                _ => return (None, Some(tail_status_event("index_unavailable"))),
            };
            for (source, window) in unloaded.into_iter().zip(&windows) {
                match window {
                    SourceWindow::Captured(window) => loaded.push((
                        source.run.to_owned(),
                        source.interaction.to_owned(),
                        window.as_ref(),
                    )),
                    SourceWindow::Unavailable => {
                        return (None, Some(tail_status_event("index_unavailable")));
                    }
                    SourceWindow::ResourceLimit => {
                        return (None, Some(tail_status_event("resource_limit")));
                    }
                }
            }
        }
        let event = TailIndex::associate_loaded(Some(input), &loaded);
        if matches!(&event, RunEvent::RetainedTailAssociated { status, .. } if status == "no_match")
            && let Some((diagnostic, marker_event)) = self
                .delivered_marker_source(
                    run_id,
                    principal,
                    project_id,
                    &key,
                    generation_parent_id,
                    input,
                    ingress_received_at,
                    now,
                    workspace,
                )
                .await
        {
            return (diagnostic, Some(marker_event));
        }
        let diagnostic = if generation_parent_id.is_none() {
            match &event {
                RunEvent::RetainedTailAssociated {
                    status,
                    source_run_id: Some(source_run_id),
                    source_interaction_id: Some(source_interaction_id),
                    input_start: Some(start_idx),
                    matched_units,
                    ..
                } if status == "inferred" => {
                    let delivery_completed_at = self
                        .evidence
                        .delivery_completed_at(source_run_id)
                        .await
                        .ok()
                        .flatten();
                    Some(DiagnosticSource {
                        partition_day: rows
                            .iter()
                            .find(|row| &row.0 == source_run_id && &row.1 == source_interaction_id)
                            .and_then(|row| row.3),
                        run_id: source_run_id.clone(),
                        interaction_id: source_interaction_id.clone(),
                        delivery_completed_at,
                        kind: DiagnosticKind::RetainedTail,
                        user_after_match: input.user_after_match(*start_idx, *matched_units),
                    })
                }
                _ => None,
            }
        } else {
            None
        };
        (diagnostic, Some(event))
    }

    /// 末尾连续 Assistant 轮次携带的已交付高熵 History Marker 归属。
    /// 仅在常规 `RetainedTail` 返回 `no_match` 时触发：要求同 Principal、全部 Marker
    /// 唯一收敛到同一已交付来源、交付不晚于本次入口、且剥离 Marker 后的可见正文一致。
    #[allow(clippy::too_many_arguments)]
    async fn delivered_marker_source(
        &self,
        run_id: &str,
        principal: &str,
        project_id: Option<&str>,
        key: &str,
        generation_parent_id: Option<&str>,
        input: &Window,
        ingress_received_at: i64,
        now: i64,
        workspace: &mut Option<AncestorVisitWorkspace>,
    ) -> Option<(Option<DiagnosticSource>, RunEvent)> {
        let markers = input.last_assistant_markers()?;
        let rows = match self
            .evidence
            .delivered_marker_sources(principal, project_id, run_id, &markers.references, now)
            .await
        {
            Ok(rows) => rows,
            Err(_) => {
                return if generation_parent_id.is_some() {
                    None
                } else {
                    Some((None, tail_status_event("index_unavailable")))
                };
            }
        };
        let mut resolved: Option<(String, String)> = None;
        let mut distinct_candidates = HashSet::new();
        for reference in &markers.references {
            let mut matches = self.tail.marker_runs(reference, key, now);
            matches.retain(|(candidate, _)| candidate != run_id);
            for (marker_ref, candidate_run, interaction, _) in &rows {
                if marker_ref == reference
                    && candidate_run != run_id
                    && !matches
                        .iter()
                        .any(|(existing, _)| existing == candidate_run)
                {
                    matches.push((candidate_run.clone(), interaction.clone()));
                }
            }
            for (candidate_run, _) in &matches {
                distinct_candidates.insert(candidate_run.clone());
            }
            match matches.as_slice() {
                [] => return None,
                [single] => match &resolved {
                    None => resolved = Some(single.clone()),
                    Some(existing) if existing.0 == single.0 => {}
                    Some(_) => {
                        return Some((
                            None,
                            RunEvent::RetainedTailAssociated {
                                source_run_id: None,
                                source_interaction_id: None,
                                status: "ambiguous".into(),
                                candidate_count: distinct_candidates.len(),
                                matched_units: 0,
                                matched_bytes: 0,
                                input_start: None,
                            },
                        ));
                    }
                },
                _ => {
                    return Some((
                        None,
                        RunEvent::RetainedTailAssociated {
                            source_run_id: None,
                            source_interaction_id: None,
                            status: "ambiguous".into(),
                            candidate_count: distinct_candidates.len(),
                            matched_units: 0,
                            matched_bytes: 0,
                            input_start: None,
                        },
                    ));
                }
            }
        }
        let (source_run_id, source_interaction_id) = resolved?;
        let partition_day = reference_day(&rows, &source_run_id, &source_interaction_id);
        let delivery_completed_at = match self.evidence.delivery_completed_at(&source_run_id).await
        {
            Ok(Some(delivered_at)) if delivered_at <= ingress_received_at => delivered_at,
            Ok(_) => return None,
            Err(_) => {
                return if generation_parent_id.is_some() {
                    None
                } else {
                    Some((None, tail_status_event("index_unavailable")))
                };
            }
        };
        let visible_hash = if let Some(window) = self.tail.window(&source_run_id) {
            window.delivered_visible_text_hash()
        } else {
            let sources = [WindowSource {
                run: &source_run_id,
                interaction: &source_interaction_id,
                day: partition_day,
                node: None,
            }];
            match self
                .evidence
                .source_windows(principal, &sources, generation_parent_id, false, workspace)
                .await
            {
                Ok(mut windows) if windows.len() == 1 => match windows.pop().unwrap() {
                    SourceWindow::Captured(window) => window.delivered_visible_text_hash(),
                    SourceWindow::Unavailable => {
                        return Some((None, tail_status_event("index_unavailable")));
                    }
                    SourceWindow::ResourceLimit => {
                        return Some((None, tail_status_event("resource_limit")));
                    }
                },
                _ => return Some((None, tail_status_event("index_unavailable"))),
            }
        };
        if visible_hash != Some(markers.visible_text_hash) {
            return None;
        }
        let event = RunEvent::RetainedTailAssociated {
            source_run_id: Some(source_run_id.clone()),
            source_interaction_id: Some(source_interaction_id.clone()),
            status: "inferred".into(),
            candidate_count: 1,
            matched_units: markers.matched_units,
            matched_bytes: markers.visible_text_bytes,
            input_start: Some(markers.input_start),
        };
        let diagnostic = generation_parent_id.is_none().then_some(DiagnosticSource {
            partition_day,
            run_id: source_run_id,
            interaction_id: source_interaction_id,
            delivery_completed_at: Some(delivery_completed_at),
            kind: DiagnosticKind::RetainedTail,
            user_after_match: markers.has_user_after,
        });
        Some((diagnostic, event))
    }
}

/// Fingerprint over the complete received request except per-attempt request
/// correlation. Session isolation and every payload/control field remain
/// significant, including history beyond the diagnostic tail window. A request
/// that cannot serialize falls back to a unique value so it never merges.
/// Process-local only; never persisted or serialized.
fn request_fingerprint(
    request: &Arc<AiRequest>,
    run_id: &str,
    prefix: Option<&stravia_runtime_contract::protocol::ir::CanonicalPrefixView>,
) -> (String, bool) {
    let digest = match prefix.filter(|view| view.matches_request(request)) {
        Some(view) => view.retry_request_hash(),
        None => canonical::retry_request_hash(request),
    };
    match digest {
        Ok(hash) => (canonical::hash_hex(&hash), false),
        Err(_) => (format!("unavailable:{run_id}"), true),
    }
}

fn tail_status_event(status: &str) -> RunEvent {
    RunEvent::RetainedTailAssociated {
        source_run_id: None,
        source_interaction_id: None,
        status: status.into(),
        candidate_count: 0,
        matched_units: 0,
        matched_bytes: 0,
        input_start: None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use stravia_runtime_contract::protocol::ir::{AiItem, MessageContent, Role};

    use super::*;

    /// `(principal, interaction_id, last_unit_hash, ancestor items)`; `None`
    /// items model a row whose history cannot be rematerialized.
    type TailSource = (String, String, String, Option<Vec<AiItem>>);

    /// In-memory evidence adapter: tests declare the persisted evidence and the
    /// production merge path reads it through the same seam the store uses.
    #[derive(Default)]
    struct MemoryEvidence {
        /// Persisted result receipts: principal, IDs, input snapshot, expiry.
        received_results: HashMap<String, (String, Vec<String>, Vec<AiItem>, i64)>,
        /// `(tool_id, run_id, interaction_id, principal)` pending-tool rows.
        pending_tools: Vec<(String, String, String, String)>,
        /// `(marker_reference, run_id, interaction_id, principal)` delivered-marker rows.
        delivered_markers: Vec<(String, String, String, String)>,
        /// `run_id -> tail source`.
        tail_sources: HashMap<String, TailSource>,
        delivered: HashMap<String, i64>,
        /// `generation_node_id -> (principal, observed parent)`.
        parents: HashMap<String, (String, ObservedParent)>,
        fail_tail_sources: bool,
        fail_parent_lookup: bool,
        receipt_queries: std::sync::atomic::AtomicUsize,
        receipt_windows: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl AttributionEvidence for MemoryEvidence {
        async fn client_tool_result_sources(
            &self,
            principal: &str,
            _project_id: Option<&str>,
            tool_ids: &[String],
            now: i64,
        ) -> anyhow::Result<Vec<SourceRow>> {
            self.receipt_queries
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(self
                .received_results
                .iter()
                .filter(|(_, (owner, ids, _, expiry))| {
                    owner == principal
                        && *expiry > now
                        && ids.iter().any(|id| tool_ids.contains(id))
                })
                .take(MAX_CANDIDATES + 1)
                .map(|(run, _)| (run.clone(), run.clone(), Some(run.clone()), None))
                .collect())
        }

        async fn pending_tool_sources(
            &self,
            principal: &str,
            _project_id: Option<&str>,
            tool_ids: &[String],
            _now: i64,
        ) -> anyhow::Result<Vec<ReferenceRow>> {
            Ok(self
                .pending_tools
                .iter()
                .filter(|(_, _, _, owner)| owner == principal)
                .filter(|(tool_id, _, _, _)| tool_ids.contains(tool_id))
                .map(|(tool_id, run, interaction, _)| {
                    (tool_id.clone(), run.clone(), interaction.clone(), None)
                })
                .collect())
        }

        async fn delivered_marker_sources(
            &self,
            principal: &str,
            _project_id: Option<&str>,
            excluding: &str,
            marker_references: &[String],
            _now: i64,
        ) -> anyhow::Result<Vec<ReferenceRow>> {
            if self.fail_tail_sources {
                anyhow::bail!("delivered marker query failed");
            }
            Ok(self
                .delivered_markers
                .iter()
                .filter(|(_, run, _, owner)| owner == principal && run.as_str() != excluding)
                .filter(|(reference, _, _, _)| marker_references.contains(reference))
                .map(|(reference, run, interaction, _)| {
                    (reference.clone(), run.clone(), interaction.clone(), None)
                })
                .collect())
        }

        async fn tail_sources_by_hashes(
            &self,
            principal: &str,
            _project_id: Option<&str>,
            excluding: &str,
            hashes: &[String],
            _now: i64,
        ) -> anyhow::Result<Vec<SourceRow>> {
            if self.fail_tail_sources {
                anyhow::bail!("tail source query failed");
            }
            if hashes.is_empty() {
                return Ok(Vec::new());
            }
            Ok(self
                .tail_sources
                .iter()
                .filter(|(run, (owner, _, hash, _))| {
                    owner == principal && run.as_str() != excluding && hashes.contains(hash)
                })
                .map(|(run, (_, interaction, _, _))| {
                    (run.clone(), interaction.clone(), Some(run.clone()), None)
                })
                .collect())
        }

        async fn source_windows(
            &self,
            principal: &str,
            sources: &[WindowSource<'_>],
            _preferred_head: Option<&str>,
            received_input_only: bool,
            _workspace: &mut Option<AncestorVisitWorkspace>,
        ) -> anyhow::Result<Vec<SourceWindow>> {
            if received_input_only {
                self.receipt_windows
                    .fetch_add(sources.len(), std::sync::atomic::Ordering::Relaxed);
            }
            Ok(sources
                .iter()
                .map(
                    |WindowSource {
                         run: source_run_id, ..
                     }| {
                        let items = if received_input_only {
                            self.received_results
                                .get(*source_run_id)
                                .filter(|(owner, _, _, _)| owner == principal)
                                .map(|(_, _, items, _)| items.as_slice())
                        } else {
                            self.tail_sources
                                .get(*source_run_id)
                                .filter(|(owner, _, _, _)| owner == principal)
                                .and_then(|(_, _, _, items)| items.as_deref())
                        };
                        match items {
                            Some(items) => if received_input_only {
                                Window::capture_received_input(items)
                            } else {
                                Window::capture(items)
                            }
                            .map(Box::new)
                            .map(SourceWindow::Captured)
                            .unwrap_or(SourceWindow::ResourceLimit),
                            None => SourceWindow::Unavailable,
                        }
                    },
                )
                .collect())
        }

        async fn delivery_completed_at(&self, run_id: &str) -> anyhow::Result<Option<i64>> {
            Ok(self.delivered.get(run_id).copied())
        }

        async fn observed_generation_parent(
            &self,
            generation_node_id: &str,
            principal: &str,
        ) -> anyhow::Result<Option<ObservedParent>> {
            if self.fail_parent_lookup {
                anyhow::bail!("parent lookup failed");
            }
            Ok(self
                .parents
                .get(generation_node_id)
                .filter(|(owner, _)| owner == principal)
                .map(|(_, parent)| parent.clone()))
        }
    }

    impl MemoryEvidence {
        /// Registers a persisted tail source whose retained hash derives from
        /// the window over `items`, exactly like the store's `persist_tail_source`.
        fn add_tail_source(
            &mut self,
            principal: &str,
            run_id: &str,
            interaction_id: &str,
            items: &[AiItem],
            ancestor_items: Option<Vec<AiItem>>,
        ) {
            let hash = Window::capture(items)
                .and_then(|window| window.last_hash_hex())
                .expect("persisted tail source requires a capturable window");
            self.tail_sources.insert(
                run_id.to_owned(),
                (
                    principal.to_owned(),
                    interaction_id.to_owned(),
                    hash,
                    ancestor_items,
                ),
            );
        }
    }

    fn user(text: &str) -> AiItem {
        AiItem {
            role: Role::User,
            content: MessageContent::Text(std::sync::Arc::new(text.into())),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }
    }

    fn long_user(tag: &str) -> AiItem {
        user(&format!("{tag} {}", "用户问题内容。".repeat(8)))
    }

    fn long_answer(tag: &str) -> AiItem {
        AiItem::output_text(format!("{tag} {}", "助手回答内容。".repeat(8)))
    }

    fn tool_call(id: &str) -> AiItem {
        AiItem::function_call(stravia_runtime_contract::protocol::ir::ToolCall {
            id: id.into(),
            name: "probe".into(),
            arguments: "{}".into(),
            format: Default::default(),
        })
    }

    fn tool_result(id: &str) -> AiItem {
        AiItem::function_call_output(id, serde_json::json!("result"))
    }

    fn start(id: &str) -> RunStart {
        RunStart {
            id: id.into(),
            principal: "owner".into(),
            api_key_id: None,
            api_key_name: None,
            route_id: "route".into(),
            model_display_name: None,
            ingress_protocol: "responses".into(),
        }
    }

    fn facts(items: Vec<AiItem>) -> AdmissionFacts {
        AdmissionFacts {
            client_request: Arc::new(AiRequest::new("model", items)),
            has_new_user: false,
            has_matching_pending_tool_result: false,
            generation_root_id: None,
            generation_parent_id: None,
        }
    }

    fn observed_parent(interaction: &str, run: &str, delivered_at: Option<i64>) -> ObservedParent {
        ObservedParent {
            partition_day: None,
            project_id: None,
            interaction_id: interaction.into(),
            run_id: run.into(),
            delivery_completed_at: delivered_at,
        }
    }

    /// Seeds the module's in-memory tail evidence the way a completed delivery
    /// does: `insert_tail_source` is the only writer entry point for it.
    fn completed_tail_source(
        attribution: &mut RunAttribution<MemoryEvidence>,
        run_id: &str,
        interaction_id: &str,
        principal: &str,
        items: &[AiItem],
    ) {
        attribution.insert_tail_source(
            run_id.to_owned(),
            Window::capture(items).expect("tail source window"),
            i64::MAX,
            principal.to_owned(),
            interaction_id.to_owned(),
        );
    }

    #[tokio::test]
    async fn incomplete_input_skips_only_receipt_proofs() {
        use std::sync::atomic::Ordering::Relaxed;
        for (mut items, complete) in [
            (vec![user("task"); 510], true),
            (vec![user("task"); 511], false),
            (vec![user(&"x".repeat(1 << 20)), user("task")], false),
        ] {
            items.extend([tool_call("call"), tool_result("call")]);
            let input = Window::capture_received_input(&items).unwrap();
            assert_eq!(input.has_received_items(), complete);
            assert!(input.current_tail_tool_ids().is_some());
            for hot in [false, true] {
                let mut evidence = MemoryEvidence::default();
                evidence.parents.insert(
                    "node".into(),
                    (
                        "owner".into(),
                        observed_parent("interaction", "source", Some(1)),
                    ),
                );
                // 旧输入有同样的用户消息，但尚未收到此工具结果。
                let previous = items[..items.len() - 2].to_vec();
                evidence.received_results.insert(
                    "source".into(),
                    ("owner".into(), vec![], previous.clone(), i64::MAX),
                );
                let mut attribution = RunAttribution::new(evidence);
                if hot {
                    attribution.cache_received_input(
                        "source".into(),
                        Window::capture_received_input(&previous).unwrap(),
                        i64::MAX,
                    );
                }
                let mut request = facts(items.clone());
                request.generation_parent_id = Some("node".into());
                request.has_new_user = true;
                let assigned = attribution
                    .admit(
                        None,
                        &start("child"),
                        &mut request.prepare("child"),
                        10_000,
                        10_000,
                    )
                    .await;
                assert_eq!(assigned.parent_run_id.as_deref(), Some("source"));
                assert!(assigned.diagnostic_event.is_some());
                assert_eq!(assigned.has_new_user, !complete);
                assert_eq!(
                    attribution.evidence.receipt_queries.load(Relaxed),
                    usize::from(complete)
                );
                assert_eq!(
                    attribution.evidence.receipt_windows.load(Relaxed),
                    usize::from(complete && !hot)
                );
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_historical_user_only_loads_complete_receipts() -> anyhow::Result<()> {
        use super::super::content_refs;
        use crate::flight_recorder::FlightRecorderEngine;
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

        // 用单个祖先替代宿主的 Generation Chain；尾源查找和正文读取仍走实际 PG 路径。
        struct History(ObservationStore, AtomicUsize);
        #[async_trait]
        impl AncestorHistorySource for History {
            async fn visit_ancestor_client_items(
                &self,
                _: &Principal,
                node: &str,
                _: &mut Option<AncestorVisitWorkspace>,
                visit: &mut (dyn for<'a> FnMut(&'a str, &'a [Cow<'a, AiItem>], usize) + Send),
            ) -> anyhow::Result<bool> {
                self.1.fetch_add(1, Relaxed);
                let id = node.parse()?;
                let bodies = content_refs::read_scoped(&self.0, "owner", &[id]).await?;
                let items = [Cow::Owned(user(bodies.get(id).unwrap().text()?))];
                visit(node, &items, items.len());
                Ok(true)
            }
        }
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = sqlx::PgPool::from_native(db.pool().primary().clone());
        let store = ObservationStore::Postgres(pool.clone(), FlightRecorderEngine::degraded());
        let history = Arc::new(History(store.clone(), AtomicUsize::new(0)));
        let attribution = RunAttribution::new(ObservationEvidence::new(store, history.clone()));
        let mut tx = pool.begin_write().await?;
        let ids = content_refs::intern_postgres(
            &mut tx,
            "owner",
            &mut [crate::content_store::Content::text("task")],
        )
        .await?;
        sqlx::query("INSERT INTO observation_tail_source_index(partition_day,run_id,interaction_id,principal,last_unit_hash,expires_at,generation_node_id)
            VALUES('1970-01-01','source','interaction','owner','hash','epoch',$1)")
            .bind(ids[0].to_string()).execute(&mut *tx).await?;
        tx.commit().await?;
        for (padding, expected) in [(510, false), (509, true)] {
            let mut items = vec![AiItem::output_text("answer"); padding];
            items.extend([user("task"), tool_call("call"), tool_result("call")]);
            let input = Window::capture_received_input(&items).unwrap();
            let source = WindowSource {
                run: "source",
                interaction: "interaction",
                day: Some(chrono::DateTime::UNIX_EPOCH.date_naive()),
                node: None,
            };
            assert_eq!(
                attribution
                    .historical_user("owner", source, &input, 1, &mut None)
                    .await,
                expected
            );
            assert_eq!(history.1.swap(0, Relaxed), usize::from(expected));
        }
        db.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    async fn no_evidence_admits_a_new_root_and_stamps_receipt() {
        let mut attribution = RunAttribution::new(MemoryEvidence::default());
        let assigned = attribution
            .admit(
                None,
                &start("run"),
                &mut facts(vec![user("hi")]).prepare("run"),
                1_000,
                1_000,
            )
            .await;
        assert_eq!(assigned.grouping_reason, "new_root");
        assert_eq!(assigned.parent_run_id, None);
        assert_eq!(assigned.parent_interaction_id, None);
        assert_eq!(assigned.ingress_received_at, 1_000);
        assert!(matches!(
            assigned.diagnostic_event,
            Some(RunEvent::RetainedTailAssociated { ref status, .. }) if status == "no_match"
        ));
    }

    #[tokio::test]
    async fn confirmed_parent_without_new_user_continues_exactly() {
        let mut evidence = MemoryEvidence::default();
        evidence.parents.insert(
            "node".into(),
            (
                "owner".into(),
                observed_parent("interaction", "parent-run", Some(100)),
            ),
        );
        let mut attribution = RunAttribution::new(evidence);
        let mut facts = facts(vec![user("follow up")]);
        facts.generation_parent_id = Some("node".into());
        let assigned = attribution
            .admit(
                None,
                &start("run"),
                &mut facts.clone().prepare("run"),
                5_000,
                5_000,
            )
            .await;
        assert_eq!(assigned.interaction_id, "interaction");
        assert_eq!(assigned.parent_run_id.as_deref(), Some("parent-run"));
        assert_eq!(assigned.grouping_reason, "exact_continuation");
        assert!(!assigned.interrupt_parent);
    }

    #[tokio::test]
    async fn new_user_with_matching_pending_tool_result_continues() {
        let mut evidence = MemoryEvidence::default();
        evidence.parents.insert(
            "node".into(),
            (
                "owner".into(),
                observed_parent("interaction", "parent-run", Some(100)),
            ),
        );
        let mut attribution = RunAttribution::new(evidence);
        let mut facts = facts(vec![user("follow up"), tool_result("call-1")]);
        facts.generation_parent_id = Some("node".into());
        facts.has_new_user = true;
        facts.has_matching_pending_tool_result = true;
        let assigned = attribution
            .admit(
                None,
                &start("run"),
                &mut facts.clone().prepare("run"),
                100_000,
                100_000,
            )
            .await;
        assert_eq!(assigned.interaction_id, "interaction");
        assert_eq!(assigned.grouping_reason, "pending_tool_result");
        assert!(!assigned.interrupt_parent);
    }

    #[tokio::test]
    async fn rapid_new_user_within_two_seconds_still_continues() {
        for delay in [0_i64, 2_000] {
            let mut evidence = MemoryEvidence::default();
            evidence.parents.insert(
                "node".into(),
                (
                    "owner".into(),
                    observed_parent("interaction", "parent-run", Some(10_000)),
                ),
            );
            let mut attribution = RunAttribution::new(evidence);
            let mut facts = facts(vec![user("again")]);
            facts.generation_parent_id = Some("node".into());
            facts.has_new_user = true;
            let received_at = 10_000 + delay;
            let assigned = attribution
                .admit(
                    None,
                    &start("run"),
                    &mut facts.clone().prepare("run"),
                    received_at,
                    received_at,
                )
                .await;
            assert_eq!(
                assigned.grouping_reason, "rapid_exact_continuation",
                "{delay}"
            );
            assert_eq!(assigned.interaction_id, "interaction");
        }
    }

    #[tokio::test]
    async fn rapid_window_does_not_apply_to_a_node_already_continued() {
        for (first_failed_without_output, expected) in
            [(false, "new_user"), (true, "rapid_exact_continuation")]
        {
            let mut evidence = MemoryEvidence::default();
            evidence.parents.insert(
                "node".into(),
                (
                    "owner".into(),
                    observed_parent("interaction", "parent-run", Some(10_000)),
                ),
            );
            let mut attribution = RunAttribution::new(evidence);
            let mut first = facts(vec![user("tool result")]);
            first.generation_parent_id = Some("node".into());
            first.has_new_user = false;
            let first_assigned = attribution
                .admit(
                    None,
                    &start("first"),
                    &mut first.prepare("first"),
                    10_050,
                    10_050,
                )
                .await;
            assert_eq!(first_assigned.grouping_reason, "exact_continuation");
            if first_failed_without_output {
                attribution.grouping.finish("first", "failed", 10_060);
            }
            let mut side = facts(vec![user("side question")]);
            side.generation_parent_id = Some("node".into());
            side.has_new_user = true;
            let assigned = attribution
                .admit(
                    None,
                    &start("side"),
                    &mut side.prepare("side"),
                    11_750,
                    11_750,
                )
                .await;
            assert_eq!(assigned.grouping_reason, expected);
            if expected == "new_user" {
                assert_ne!(assigned.interaction_id, "interaction");
                assert_eq!(
                    assigned.parent_interaction_id.as_deref(),
                    Some("interaction")
                );
            } else {
                assert_eq!(assigned.interaction_id, "interaction");
            }
        }
    }

    #[tokio::test]
    async fn new_user_after_delivery_window_creates_interrupted_child() {
        for (delay, delivered) in [(2_001_i64, Some(10_000_i64)), (1, None), (-1, Some(10_000))] {
            let mut evidence = MemoryEvidence::default();
            evidence.parents.insert(
                "node".into(),
                (
                    "owner".into(),
                    observed_parent("interaction", "parent-run", delivered),
                ),
            );
            let mut attribution = RunAttribution::new(evidence);
            let mut facts = facts(vec![user("new topic")]);
            facts.generation_parent_id = Some("node".into());
            facts.has_new_user = true;
            let received_at = 10_000 + delay;
            let assigned = attribution
                .admit(
                    None,
                    &start("run"),
                    &mut facts.clone().prepare("run"),
                    received_at,
                    received_at,
                )
                .await;
            assert_eq!(
                assigned.grouping_reason, "new_user",
                "{delay} {delivered:?}"
            );
            assert_ne!(assigned.interaction_id, "interaction");
            assert_eq!(
                assigned.parent_interaction_id.as_deref(),
                Some("interaction")
            );
            assert!(assigned.interrupt_parent);
        }
    }

    #[tokio::test]
    async fn unmatched_generation_parent_without_tool_evidence_stays_unparented() {
        let mut attribution = RunAttribution::new(MemoryEvidence::default());
        let mut facts = facts(vec![user("hi")]);
        facts.generation_parent_id = Some("unobserved".into());
        let assigned = attribution
            .admit(None, &start("run"), &mut facts.clone().prepare("run"), 1, 1)
            .await;
        assert_eq!(assigned.grouping_reason, "unmatched_parent");
        assert_eq!(assigned.parent_run_id, None);
        assert_eq!(assigned.parent_interaction_id, None);
    }

    #[tokio::test]
    async fn failed_parent_lookup_still_admits_unparented() {
        let evidence = MemoryEvidence {
            fail_parent_lookup: true,
            ..Default::default()
        };
        let mut attribution = RunAttribution::new(evidence);
        let mut facts = facts(vec![user("hi")]);
        facts.generation_parent_id = Some("node".into());
        let assigned = attribution
            .admit(None, &start("run"), &mut facts.clone().prepare("run"), 1, 1)
            .await;
        assert_eq!(assigned.grouping_reason, "unmatched_parent");
        assert!(assigned.parent_evidence_error.is_some());
    }

    #[tokio::test]
    async fn received_input_replay_declines_current_tool_priority_in_memory_and_after_restart() {
        for cached in [false, true] {
            let received = vec![user("task"), tool_call("call-1"), tool_result("call-1")];
            let mut evidence = MemoryEvidence::default();
            evidence.received_results.insert(
                "thinking-run".into(),
                (
                    "owner".into(),
                    vec!["call-1".into()],
                    received.clone(),
                    i64::MAX,
                ),
            );
            evidence.delivered.insert("source-run".into(), 1);
            evidence.parents.insert(
                "source-node".into(),
                (
                    "owner".into(),
                    observed_parent("source-interaction", "source-run", Some(1)),
                ),
            );
            let mut attribution = RunAttribution::new(evidence);
            completed_tail_source(
                &mut attribution,
                "source-run",
                "source-interaction",
                "owner",
                &received[..2],
            );
            if cached {
                // Deliberately differ from Generation's snapshot: cache must win.
                attribution
                    .evidence
                    .received_results
                    .get_mut("thinking-run")
                    .unwrap()
                    .2 = vec![user("unavailable cached history")];
                attribution.cache_received_input(
                    "thinking-run".into(),
                    Window::capture_received_input(&received).unwrap(),
                    i64::MAX,
                );
            }
            let mut replay = received;
            replay.push(user("reminder"));
            let mut request = facts(replay);
            request.generation_parent_id = Some("source-node".into());
            request.has_new_user = true;
            request.has_matching_pending_tool_result = true;
            let assigned = attribution
                .admit(
                    None,
                    &start("reminder-run"),
                    &mut request.clone().prepare("reminder-run"),
                    5_000,
                    5_000,
                )
                .await;
            assert!(assigned.replayed_client_tool_results);
            assert!(assigned.received_input.is_some());
            assert_eq!(assigned.grouping_reason, "new_user");
            assert_ne!(assigned.interaction_id, "source-interaction");
            assert_eq!(
                assigned.parent_interaction_id.as_deref(),
                Some("source-interaction")
            );
        }
    }

    #[tokio::test]
    async fn received_input_proof_does_not_hide_a_new_user_block_tool_result() {
        let received = vec![
            user("task"),
            tool_call("call-1"),
            tool_call("call-2"),
            tool_result("call-1"),
        ];
        let mut evidence = MemoryEvidence::default();
        evidence.received_results.insert(
            "received-run".into(),
            (
                "owner".into(),
                vec!["call-1".into()],
                received.clone(),
                i64::MAX,
            ),
        );
        evidence.delivered.insert("source-run".into(), 1);
        let mut attribution = RunAttribution::new(evidence);
        completed_tail_source(
            &mut attribution,
            "source-run",
            "source-interaction",
            "owner",
            &received[..3],
        );
        let mut next_result = user("");
        next_result.content = stravia_runtime_contract::protocol::ir::MessageContent::Blocks(vec![
            stravia_runtime_contract::protocol::ir::ContentBlock::ToolResult {
                tool_use_id: "call-2".into(),
                content: serde_json::json!("second tool result"),
                content_kind: None,
                is_error: Some(false),
                cache_control: None,
            },
        ]);
        let mut incoming = received;
        incoming.push(next_result);
        let assigned = attribution
            .admit(
                None,
                &start("next-result-run"),
                &mut facts(incoming).prepare("next-result-run"),
                10,
                10,
            )
            .await;
        assert!(!assigned.replayed_client_tool_results);
        assert_eq!(assigned.grouping_reason, "current_tool_continuation");
        assert_eq!(assigned.parent_run_id.as_deref(), Some("source-run"));
    }

    #[tokio::test]
    async fn receipt_proof_preserves_siblings_and_changed_result_branches() {
        let received = vec![
            user("task"),
            tool_call("call-1"),
            tool_result("call-1"),
            user("original branch"),
        ];
        let mut changed_result = received.clone();
        changed_result[2] =
            AiItem::function_call_output("call-1", serde_json::json!("other result"));
        changed_result.push(user("reminder"));
        let mut new_assistant = received.clone();
        new_assistant.push(AiItem::output_text("new answer"));
        new_assistant.push(tool_result("call-1"));
        for items in [received.clone(), changed_result, new_assistant] {
            let mut evidence = MemoryEvidence::default();
            evidence.received_results.insert(
                "received-run".into(),
                (
                    "owner".into(),
                    vec!["call-1".into()],
                    received.clone(),
                    i64::MAX,
                ),
            );
            evidence.delivered.insert("source-run".into(), 1);
            let mut attribution = RunAttribution::new(evidence);
            completed_tail_source(
                &mut attribution,
                "source-run",
                "source-interaction",
                "owner",
                &received[..2],
            );
            let assigned = attribution
                .admit(
                    None,
                    &start("branch"),
                    &mut facts(items).prepare("branch"),
                    10,
                    10,
                )
                .await;
            assert!(!assigned.replayed_client_tool_results);
            assert_eq!(assigned.grouping_reason, "current_tool_continuation");
            assert_eq!(assigned.interaction_id, "source-interaction");
        }
    }

    #[tokio::test]
    async fn cached_admission_without_persisted_receipt_is_not_replay_evidence() {
        let received = vec![user("task"), tool_call("call-1"), tool_result("call-1")];
        let mut evidence = MemoryEvidence::default();
        evidence.delivered.insert("source-run".into(), 1);
        let mut attribution = RunAttribution::new(evidence);
        completed_tail_source(
            &mut attribution,
            "source-run",
            "source-interaction",
            "owner",
            &received[..2],
        );
        attribution.cache_received_input(
            "unreceived-run".into(),
            Window::capture_received_input(&received).unwrap(),
            i64::MAX,
        );
        let mut replay = received;
        replay.push(user("reminder"));
        let assigned = attribution
            .admit(
                None,
                &start("branch"),
                &mut facts(replay).prepare("branch"),
                10,
                10,
            )
            .await;
        assert!(!assigned.replayed_client_tool_results);
        assert_eq!(assigned.grouping_reason, "current_tool_continuation");
    }

    #[tokio::test]
    async fn expired_or_other_principal_receipts_do_not_authorize_cached_replay() {
        let received = vec![user("task"), tool_call("call-1"), tool_result("call-1")];
        for (principal, expiry) in [("other-owner", i64::MAX), ("owner", 10)] {
            let mut evidence = MemoryEvidence::default();
            evidence.received_results.insert(
                "received-run".into(),
                (
                    principal.into(),
                    vec!["call-1".into()],
                    received.clone(),
                    expiry,
                ),
            );
            evidence.delivered.insert("source-run".into(), 1);
            let mut attribution = RunAttribution::new(evidence);
            completed_tail_source(
                &mut attribution,
                "source-run",
                "source-interaction",
                "owner",
                &received[..2],
            );
            attribution.cache_received_input(
                "received-run".into(),
                Window::capture_received_input(&received).unwrap(),
                i64::MAX,
            );
            let mut replay = received.clone();
            replay.push(user("reminder"));
            let assigned = attribution
                .admit(
                    None,
                    &start("branch"),
                    &mut facts(replay).prepare("branch"),
                    10,
                    10,
                )
                .await;
            assert!(!assigned.replayed_client_tool_results);
            assert_eq!(assigned.grouping_reason, "current_tool_continuation");
        }
    }

    #[tokio::test]
    async fn current_tool_continuation_merges_onto_the_pending_source() {
        let mut evidence = MemoryEvidence::default();
        evidence.delivered.insert("source-run".into(), 1_000);
        let mut attribution = RunAttribution::new(evidence);
        completed_tail_source(
            &mut attribution,
            "source-run",
            "source-interaction",
            "owner",
            &[long_user("task"), tool_call("call-1")],
        );
        let assigned = attribution
            .admit(
                None,
                &start("run"),
                &mut facts(vec![long_user("task"), tool_result("call-1")]).prepare("run"),
                5_000,
                5_000,
            )
            .await;
        assert_eq!(assigned.interaction_id, "source-interaction");
        assert_eq!(assigned.grouping_reason, "current_tool_continuation");
        assert_eq!(
            assigned.diagnostic_source_run_id.as_deref(),
            Some("source-run")
        );
        // Current Tool Continuation wins before Retained Tail emits an event.
        assert!(assigned.diagnostic_event.is_none());
    }

    #[tokio::test]
    async fn current_tool_continuation_uses_persisted_window() {
        let source_items = vec![long_user("task"), tool_call("call-1")];
        let mut evidence = MemoryEvidence::default();
        evidence.pending_tools.push((
            "call-1".into(),
            "source-run".into(),
            "source-interaction".into(),
            "owner".into(),
        ));
        evidence.delivered.insert("source-run".into(), 1_000);
        evidence.add_tail_source(
            "owner",
            "source-run",
            "source-interaction",
            &source_items,
            Some(source_items.clone()),
        );
        let mut attribution = RunAttribution::new(evidence);
        let mut request = facts(vec![long_user("task"), tool_result("call-1")]);
        request.generation_parent_id = Some("unobserved-node".into());
        let assigned = attribution
            .admit(
                None,
                &start("run"),
                &mut request.clone().prepare("run"),
                5_000,
                5_000,
            )
            .await;
        assert_eq!(assigned.interaction_id, "source-interaction");
        assert_eq!(assigned.parent_run_id.as_deref(), Some("source-run"));
        assert_eq!(assigned.grouping_reason, "current_tool_continuation");
        assert!(assigned.diagnostic_event.is_none());
    }

    #[tokio::test]
    async fn current_tool_continuation_needs_no_cached_or_generation_source_window() {
        // The unexpired pending index plus the completed delivery is the whole
        // proof: no cached window and no Generation node may rebuild one.
        let mut evidence = MemoryEvidence::default();
        evidence.pending_tools.push((
            "call-1".into(),
            "source-run".into(),
            "source-interaction".into(),
            "owner".into(),
        ));
        evidence.delivered.insert("source-run".into(), 1_000);
        let mut attribution = RunAttribution::new(evidence);
        let assigned = attribution
            .admit(
                None,
                &start("run"),
                &mut facts(vec![long_user("task"), tool_result("call-1")]).prepare("run"),
                5_000,
                5_000,
            )
            .await;
        assert_eq!(assigned.grouping_reason, "current_tool_continuation");
        assert_eq!(assigned.interaction_id, "source-interaction");
        assert_eq!(assigned.parent_run_id.as_deref(), Some("source-run"));
        assert_eq!(assigned.parent_interaction_id, None);
        assert!(!assigned.interrupt_parent);
        assert_eq!(
            assigned.diagnostic_source_run_id.as_deref(),
            Some("source-run")
        );
        assert!(assigned.diagnostic_event.is_none());
    }

    #[tokio::test]
    async fn current_tool_continuation_needs_no_source_window_under_stale_parent_and_new_user() {
        let mut evidence = MemoryEvidence::default();
        evidence.parents.insert(
            "early-node".into(),
            (
                "owner".into(),
                observed_parent("early-interaction", "early-run", Some(100)),
            ),
        );
        evidence.pending_tools.push((
            "call-1".into(),
            "source-run".into(),
            "source-interaction".into(),
            "owner".into(),
        ));
        evidence.delivered.insert("source-run".into(), 1_000);
        let mut attribution = RunAttribution::new(evidence);
        let mut request = facts(vec![long_user("task"), tool_result("call-1")]);
        request.generation_parent_id = Some("early-node".into());
        request.has_new_user = true;
        let assigned = attribution
            .admit(
                None,
                &start("run"),
                &mut request.prepare("run"),
                5_000,
                5_000,
            )
            .await;
        assert_eq!(assigned.grouping_reason, "current_tool_continuation");
        assert_eq!(assigned.interaction_id, "source-interaction");
        assert_eq!(assigned.parent_run_id.as_deref(), Some("source-run"));
        assert_eq!(assigned.parent_interaction_id, None);
        assert!(!assigned.interrupt_parent);
        assert_eq!(
            assigned.diagnostic_source_run_id.as_deref(),
            Some("source-run")
        );
    }

    #[tokio::test]
    async fn current_tool_requires_one_source_for_every_pending_id() {
        for (rows, one_source) in [
            (
                vec![
                    ("call-1", "run-a", "interaction-a"),
                    ("call-2", "run-b", "interaction-b"),
                ],
                false,
            ),
            (
                vec![
                    ("call-1", "run-a", "interaction-a"),
                    ("call-2", "run-a", "interaction-a"),
                ],
                true,
            ),
        ] {
            let mut evidence = MemoryEvidence::default();
            for (tool_id, run, interaction) in rows {
                evidence.pending_tools.push((
                    tool_id.into(),
                    run.into(),
                    interaction.into(),
                    "owner".into(),
                ));
                evidence.delivered.insert(run.into(), 1_000);
            }
            let mut attribution = RunAttribution::new(evidence);
            let assigned = attribution
                .admit(
                    None,
                    &start("run"),
                    &mut facts(vec![
                        long_user("task"),
                        tool_result("call-1"),
                        tool_result("call-2"),
                    ])
                    .prepare("run"),
                    5_000,
                    5_000,
                )
                .await;
            if one_source {
                assert_eq!(assigned.grouping_reason, "current_tool_continuation");
                assert_eq!(assigned.interaction_id, "interaction-a");
                assert_eq!(assigned.parent_run_id.as_deref(), Some("run-a"));
            } else {
                assert_eq!(assigned.grouping_reason, "new_root");
                assert_eq!(assigned.diagnostic_source_run_id, None);
                assert_ne!(assigned.interaction_id, "interaction-a");
                assert_ne!(assigned.interaction_id, "interaction-b");
            }
        }
    }

    #[tokio::test]
    async fn current_tool_ignores_other_principal_pending_sources() {
        // Persisted pending row owned by another principal.
        let mut evidence = MemoryEvidence::default();
        evidence.pending_tools.push((
            "call-1".into(),
            "source-run".into(),
            "source-interaction".into(),
            "other".into(),
        ));
        evidence.delivered.insert("source-run".into(), 1_000);
        let mut attribution = RunAttribution::new(evidence);
        let assigned = attribution
            .admit(
                None,
                &start("run"),
                &mut facts(vec![long_user("task"), tool_result("call-1")]).prepare("run"),
                5_000,
                5_000,
            )
            .await;
        assert_eq!(assigned.grouping_reason, "new_root");
        assert_eq!(assigned.diagnostic_source_run_id, None);

        // In-memory tail source owned by another principal.
        let mut attribution = RunAttribution::new(MemoryEvidence::default());
        completed_tail_source(
            &mut attribution,
            "source-run",
            "source-interaction",
            "other",
            &[long_user("task"), tool_call("call-1")],
        );
        attribution
            .evidence
            .delivered
            .insert("source-run".into(), 1_000);
        let assigned = attribution
            .admit(
                None,
                &start("run"),
                &mut facts(vec![long_user("task"), tool_result("call-1")]).prepare("run"),
                5_000,
                5_000,
            )
            .await;
        assert_eq!(assigned.grouping_reason, "new_root");
        assert_eq!(assigned.diagnostic_source_run_id, None);
    }

    #[tokio::test]
    async fn expired_memory_pending_source_does_not_authorize_current_tool() {
        let mut attribution = RunAttribution::new(MemoryEvidence::default());
        attribution.insert_tail_source(
            "source-run".into(),
            Window::capture(&[long_user("task"), tool_call("call-1")]).unwrap(),
            1_000,
            "owner".into(),
            "source-interaction".into(),
        );
        attribution
            .evidence
            .delivered
            .insert("source-run".into(), 1_000);
        let assigned = attribution
            .admit(
                None,
                &start("run"),
                &mut facts(vec![long_user("task"), tool_result("call-1")]).prepare("run"),
                5_000,
                5_000,
            )
            .await;
        assert_eq!(assigned.grouping_reason, "new_root");
        assert_eq!(assigned.diagnostic_source_run_id, None);
        assert_ne!(assigned.interaction_id, "source-interaction");
    }

    #[tokio::test]
    async fn current_tool_continuation_advances_beyond_stale_generation_parent() {
        let mut evidence = MemoryEvidence::default();
        evidence.parents.insert(
            "early-node".into(),
            (
                "owner".into(),
                observed_parent("early-interaction", "early-run", Some(100)),
            ),
        );
        let mut attribution = RunAttribution::new(evidence);
        let mut source_run = "recent-run".to_owned();
        let mut source_items = vec![
            user("task"),
            tool_call("early-call"),
            tool_result("early-call"),
            user("keep working"),
        ];
        for step in 0..3 {
            let call_id = format!("current-call-{step}");
            source_items.push(tool_call(&call_id));
            attribution.evidence.pending_tools.push((
                call_id.clone(),
                source_run.clone(),
                "task-interaction".into(),
                "owner".into(),
            ));
            let delivered_at = 1_000 + step * 400_000;
            attribution
                .evidence
                .delivered
                .insert(source_run.clone(), delivered_at);
            attribution.evidence.add_tail_source(
                "owner",
                &source_run,
                "task-interaction",
                &source_items,
                Some(source_items.clone()),
            );
            source_items.push(tool_result(&call_id));
            source_items.push(user("additional task constraint"));
            let mut request = facts(source_items.clone());
            request.generation_parent_id = Some("early-node".into());
            request.has_new_user = true;
            let run_id = format!("continued-run-{step}");
            let received_at = delivered_at + 400_000;
            let assigned = attribution
                .admit(
                    None,
                    &start(&run_id),
                    &mut request.clone().prepare(&run_id),
                    received_at,
                    received_at,
                )
                .await;

            assert_eq!(assigned.interaction_id, "task-interaction");
            assert_eq!(assigned.parent_run_id.as_deref(), Some(source_run.as_str()));
            assert_eq!(assigned.parent_interaction_id, None);
            assert!(!assigned.interrupt_parent);
            assert_eq!(assigned.grouping_reason, "current_tool_continuation");
            assert_eq!(
                assigned.diagnostic_source_run_id.as_deref(),
                Some(source_run.as_str())
            );
            source_run = run_id;
        }
    }

    #[tokio::test]
    async fn historical_tool_result_does_not_override_generation_parent() {
        let mut evidence = MemoryEvidence::default();
        evidence.delivered.insert("source-run".into(), 1_000);
        evidence.parents.insert(
            "node".into(),
            (
                "owner".into(),
                observed_parent("interaction", "source-run", Some(1_000)),
            ),
        );
        let mut attribution = RunAttribution::new(evidence);
        completed_tail_source(
            &mut attribution,
            "source-run",
            "interaction",
            "owner",
            &[user("original task"), tool_call("old-call")],
        );
        let mut request = facts(vec![
            user("original task"),
            tool_call("old-call"),
            tool_result("old-call"),
            AiItem::output_text("finished"),
            user("a new task"),
        ]);
        request.generation_parent_id = Some("node".into());
        request.has_new_user = true;
        let assigned = attribution
            .admit(
                None,
                &start("new-run"),
                &mut request.clone().prepare("new-run"),
                10_000,
                10_000,
            )
            .await;
        assert_ne!(assigned.interaction_id, "interaction");
        assert_eq!(
            assigned.parent_interaction_id.as_deref(),
            Some("interaction")
        );
        assert_eq!(assigned.grouping_reason, "new_user");
        assert!(assigned.interrupt_parent);
    }

    #[tokio::test]
    async fn current_tool_wins_over_a_retained_tail_match() {
        let mut evidence = MemoryEvidence::default();
        evidence.delivered.insert("tool-run".into(), 1_000);
        let mut attribution = RunAttribution::new(evidence);
        completed_tail_source(
            &mut attribution,
            "tool-run",
            "tool-interaction",
            "owner",
            &[long_user("tool task"), tool_call("call-1")],
        );
        completed_tail_source(
            &mut attribution,
            "tail-run",
            "tail-interaction",
            "owner",
            &[long_user("kept"), long_answer("kept")],
        );
        // The input matches the retained tail of `tail-run` AND submits a result
        // for `tool-run`'s pending call; Current Tool precedence must win.
        let assigned = attribution
            .admit(
                None,
                &start("run"),
                &mut facts(vec![
                    long_user("kept"),
                    long_answer("kept"),
                    tool_result("call-1"),
                ])
                .prepare("run"),
                5_000,
                5_000,
            )
            .await;
        assert_eq!(assigned.interaction_id, "tool-interaction");
        assert_eq!(assigned.grouping_reason, "current_tool_continuation");
        assert!(assigned.diagnostic_event.is_none());
    }

    #[tokio::test]
    async fn current_tool_requires_unique_source_and_prior_delivery() {
        let mut evidence = MemoryEvidence::default();
        evidence.parents.insert(
            "node".into(),
            (
                "owner".into(),
                observed_parent("parent-interaction", "parent-run", Some(1_000)),
            ),
        );
        // Two persisted rows claim the same pending tool id: not unique.
        for run in ["run-a", "run-b"] {
            evidence.pending_tools.push((
                "call-1".into(),
                run.into(),
                format!("{run}-interaction"),
                "owner".into(),
            ));
            evidence.delivered.insert(run.into(), 1_000);
        }
        let mut attribution = RunAttribution::new(evidence);
        let input = vec![long_user("task"), tool_result("call-1")];
        let mut request = facts(input);
        request.generation_parent_id = Some("node".into());
        request.has_new_user = true;
        let assigned = attribution
            .admit(
                None,
                &start("run"),
                &mut request.clone().prepare("run"),
                5_000,
                5_000,
            )
            .await;
        assert_eq!(assigned.grouping_reason, "new_user");
        assert_eq!(
            assigned.parent_interaction_id.as_deref(),
            Some("parent-interaction")
        );

        // A unique source whose delivery postdates ingress declines too.
        let mut evidence = MemoryEvidence::default();
        evidence.parents.insert(
            "node".into(),
            (
                "owner".into(),
                observed_parent("parent-interaction", "parent-run", Some(1_000)),
            ),
        );
        evidence.delivered.insert("source-run".into(), 9_000);
        let mut attribution = RunAttribution::new(evidence);
        completed_tail_source(
            &mut attribution,
            "source-run",
            "source-interaction",
            "owner",
            &[long_user("task"), tool_call("call-1")],
        );
        let assigned = attribution
            .admit(
                None,
                &start("run"),
                &mut request.clone().prepare("run"),
                5_000,
                5_000,
            )
            .await;
        assert_ne!(assigned.interaction_id, "source-interaction");
        assert_eq!(assigned.grouping_reason, "new_user");
        assert_eq!(
            assigned.parent_interaction_id.as_deref(),
            Some("parent-interaction")
        );

        // A unique source that has not completed delivery declines too.
        let mut evidence = MemoryEvidence::default();
        evidence.parents.insert(
            "node".into(),
            (
                "owner".into(),
                observed_parent("parent-interaction", "parent-run", Some(1_000)),
            ),
        );
        evidence.pending_tools.push((
            "call-1".into(),
            "source-run".into(),
            "source-interaction".into(),
            "owner".into(),
        ));
        let mut attribution = RunAttribution::new(evidence);
        let assigned = attribution
            .admit(
                None,
                &start("run"),
                &mut request.clone().prepare("run"),
                5_000,
                5_000,
            )
            .await;
        assert_ne!(assigned.interaction_id, "source-interaction");
        assert_eq!(assigned.grouping_reason, "new_user");
        assert_eq!(
            assigned.parent_interaction_id.as_deref(),
            Some("parent-interaction")
        );
    }

    #[tokio::test]
    async fn retained_tail_merges_within_window_and_links_beyond() {
        let source_items = vec![long_user("task"), long_answer("done")];
        for (elapsed, merged, reason) in [
            (0_i64, true, "retained_tail_continuation"),
            (300_000, true, "retained_tail_continuation"),
            (300_001, false, "retained_tail_linked"),
        ] {
            let mut evidence = MemoryEvidence::default();
            evidence.delivered.insert("source-run".into(), 10_000);
            let mut attribution = RunAttribution::new(evidence);
            completed_tail_source(
                &mut attribution,
                "source-run",
                "source-interaction",
                "owner",
                &source_items,
            );
            let received_at = 10_000 + elapsed;
            let assigned = attribution
                .admit(
                    None,
                    &start("run"),
                    &mut facts(source_items.clone()).prepare("run"),
                    received_at,
                    received_at,
                )
                .await;
            assert_eq!(assigned.grouping_reason, reason, "{elapsed}");
            assert_eq!(assigned.interaction_id == "source-interaction", merged);
            assert_eq!(assigned.parent_run_id.as_deref(), Some("source-run"));
            assert_eq!(
                assigned.parent_interaction_id.is_some(),
                !merged,
                "{elapsed}"
            );
            assert!(matches!(
                assigned.diagnostic_event,
                Some(RunEvent::RetainedTailAssociated { ref status, .. }) if status == "inferred"
            ));
        }
    }

    #[tokio::test]
    async fn retained_tail_uses_persisted_evidence_beyond_memory() {
        let source_items = vec![long_user("task"), long_answer("done")];
        let mut evidence = MemoryEvidence::default();
        evidence.delivered.insert("source-run".into(), 10_000);
        evidence.add_tail_source(
            "owner",
            "source-run",
            "source-interaction",
            &source_items,
            Some(source_items.clone()),
        );
        let mut attribution = RunAttribution::new(evidence);
        let assigned = attribution
            .admit(
                None,
                &start("run"),
                &mut facts(source_items).prepare("run"),
                20_000,
                20_000,
            )
            .await;
        assert_eq!(assigned.interaction_id, "source-interaction");
        assert_eq!(assigned.grouping_reason, "retained_tail_continuation");
    }

    #[tokio::test]
    async fn shared_ancestor_candidates_select_the_stronger_source() {
        let shared = vec![long_user("task"), long_answer("first")];
        let mut head = shared.clone();
        head.extend([long_user("follow up"), long_answer("final")]);
        let mut evidence = MemoryEvidence::default();
        evidence.add_tail_source(
            "owner",
            "ancestor-run",
            "ancestor-interaction",
            &shared,
            Some(shared.clone()),
        );
        evidence.add_tail_source(
            "owner",
            "head-run",
            "head-interaction",
            &head,
            Some(head.clone()),
        );
        evidence.parents.insert(
            "head-run".into(),
            (
                "owner".into(),
                observed_parent("confirmed-interaction", "confirmed-run", Some(100)),
            ),
        );
        let mut attribution = RunAttribution::new(evidence);
        let mut admitted = facts(head);
        admitted.generation_parent_id = Some("head-run".into());
        let assigned = attribution
            .admit(
                None,
                &start("run"),
                &mut admitted.clone().prepare("run"),
                20_000,
                20_000,
            )
            .await;
        assert_eq!(assigned.interaction_id, "confirmed-interaction");
        assert!(matches!(
            &assigned.diagnostic_event,
            Some(RunEvent::RetainedTailAssociated {
                status,
                source_run_id: Some(run),
                candidate_count: 1,
                ..
            }) if status == "inferred" && run == "head-run"
        ));
    }

    #[tokio::test]
    async fn tied_persisted_sources_remain_ambiguous() {
        let source_items = vec![long_user("task"), long_answer("done")];
        let mut evidence = MemoryEvidence::default();
        for (run, interaction) in [("source-a", "interaction-a"), ("source-b", "interaction-b")] {
            evidence.add_tail_source(
                "owner",
                run,
                interaction,
                &source_items,
                Some(source_items.clone()),
            );
        }
        let mut attribution = RunAttribution::new(evidence);
        let assigned = attribution
            .admit(
                None,
                &start("run"),
                &mut facts(source_items).prepare("run"),
                20_000,
                20_000,
            )
            .await;
        assert_eq!(assigned.grouping_reason, "new_root");
        assert!(matches!(
            &assigned.diagnostic_event,
            Some(RunEvent::RetainedTailAssociated {
                status,
                source_run_id: None,
                candidate_count: 2,
                ..
            }) if status == "ambiguous"
        ));
    }

    #[tokio::test]
    async fn new_user_after_the_match_links_and_interrupts() {
        let source_items = vec![long_user("task"), long_answer("done")];
        let mut evidence = MemoryEvidence::default();
        evidence.delivered.insert("source-run".into(), 10_000);
        let mut attribution = RunAttribution::new(evidence);
        completed_tail_source(
            &mut attribution,
            "source-run",
            "source-interaction",
            "owner",
            &source_items,
        );
        let mut facts = facts(vec![
            long_user("task"),
            long_answer("done"),
            long_user("new direction"),
        ]);
        facts.has_new_user = true;
        let assigned = attribution
            .admit(
                None,
                &start("run"),
                &mut facts.clone().prepare("run"),
                20_000,
                20_000,
            )
            .await;
        assert_eq!(assigned.grouping_reason, "retained_tail_linked");
        assert_ne!(assigned.interaction_id, "source-interaction");
        assert_eq!(
            assigned.parent_interaction_id.as_deref(),
            Some("source-interaction")
        );
        assert!(assigned.interrupt_parent);
        assert_eq!(
            assigned.diagnostic_source_run_id.as_deref(),
            Some("source-run")
        );
    }

    #[tokio::test]
    async fn confirmed_parent_records_tail_evidence_without_using_it() {
        let source_items = vec![long_user("task"), long_answer("done")];
        let mut evidence = MemoryEvidence::default();
        evidence.delivered.insert("source-run".into(), 10_000);
        evidence.parents.insert(
            "node".into(),
            (
                "owner".into(),
                observed_parent("parent-interaction", "parent-run", Some(100)),
            ),
        );
        let mut attribution = RunAttribution::new(evidence);
        completed_tail_source(
            &mut attribution,
            "source-run",
            "source-interaction",
            "owner",
            &source_items,
        );
        let mut facts = facts(source_items);
        facts.generation_parent_id = Some("node".into());
        let assigned = attribution
            .admit(
                None,
                &start("run"),
                &mut facts.clone().prepare("run"),
                20_000,
                20_000,
            )
            .await;
        // The confirmed parent decides; the association is persisted as a
        // diagnostic event only, never as a grouping input.
        assert_eq!(assigned.interaction_id, "parent-interaction");
        assert_eq!(assigned.grouping_reason, "exact_continuation");
        assert_eq!(assigned.diagnostic_source_run_id, None);
        assert!(matches!(
            assigned.diagnostic_event,
            Some(RunEvent::RetainedTailAssociated {
                ref status,
                source_run_id: Some(ref run),
                ..
            }) if status == "inferred" && run == "source-run"
        ));
    }

    #[tokio::test]
    async fn failed_tail_query_marks_index_unavailable_unless_parented() {
        for parented in [false, true] {
            let mut evidence = MemoryEvidence {
                fail_tail_sources: true,
                ..Default::default()
            };
            if parented {
                evidence.parents.insert(
                    "node".into(),
                    (
                        "owner".into(),
                        observed_parent("interaction", "parent-run", None),
                    ),
                );
            }
            let mut attribution = RunAttribution::new(evidence);
            let mut facts = facts(vec![user("hi")]);
            if parented {
                facts.generation_parent_id = Some("node".into());
            }
            let assigned = attribution
                .admit(None, &start("run"), &mut facts.clone().prepare("run"), 1, 1)
                .await;
            if parented {
                assert!(assigned.diagnostic_event.is_none());
                assert_eq!(assigned.interaction_id, "interaction");
            } else {
                assert!(matches!(
                    assigned.diagnostic_event,
                    Some(RunEvent::RetainedTailAssociated { ref status, .. })
                        if status == "index_unavailable"
                ));
            }
        }
    }

    #[tokio::test]
    async fn unrematerializable_source_marks_index_unavailable() {
        let source_items = vec![long_user("task"), long_answer("done")];
        let mut evidence = MemoryEvidence::default();
        // Row matches by hash but carries no materializable history.
        evidence.add_tail_source(
            "owner",
            "source-run",
            "source-interaction",
            &source_items,
            None,
        );
        let mut attribution = RunAttribution::new(evidence);
        let assigned = attribution
            .admit(
                None,
                &start("run"),
                &mut facts(source_items).prepare("run"),
                20_000,
                20_000,
            )
            .await;
        assert!(matches!(
            assigned.diagnostic_event,
            Some(RunEvent::RetainedTailAssociated { ref status, .. })
                if status == "index_unavailable"
        ));
        assert_eq!(assigned.grouping_reason, "new_root");
    }

    #[tokio::test]
    async fn oversized_persisted_evidence_is_a_resource_limit() {
        let source_items = vec![long_user("task"), long_answer("done")];
        let mut evidence = MemoryEvidence::default();
        evidence.add_tail_source(
            "owner",
            "source-run",
            "source-interaction",
            &source_items,
            Some(vec![user(&"a".repeat(600 * 1024))]),
        );
        let mut attribution = RunAttribution::new(evidence);
        let assigned = attribution
            .admit(
                None,
                &start("run"),
                &mut facts(source_items).prepare("run"),
                20_000,
                20_000,
            )
            .await;
        assert!(matches!(
            &assigned.diagnostic_event,
            Some(RunEvent::RetainedTailAssociated { status, .. })
                if status == "resource_limit"
        ));
        assert_eq!(assigned.grouping_reason, "new_root");
    }

    #[tokio::test]
    async fn candidate_overflow_is_a_resource_limit() {
        let source_items = vec![long_user("task"), long_answer("done")];
        let mut evidence = MemoryEvidence::default();
        for index in 0..(MAX_CANDIDATES + 1) {
            let run = format!("source-{index}");
            evidence.add_tail_source(
                "owner",
                &run,
                &format!("interaction-{index}"),
                &source_items,
                Some(source_items.clone()),
            );
        }
        let mut attribution = RunAttribution::new(evidence);
        let assigned = attribution
            .admit(
                None,
                &start("run"),
                &mut facts(source_items).prepare("run"),
                20_000,
                20_000,
            )
            .await;
        assert!(matches!(
            assigned.diagnostic_event,
            Some(RunEvent::RetainedTailAssociated { ref status, .. })
                if status == "resource_limit"
        ));
        assert_eq!(assigned.grouping_reason, "new_root");
    }

    #[tokio::test]
    async fn oversized_input_window_is_a_resource_limit() {
        let mut attribution = RunAttribution::new(MemoryEvidence::default());
        let oversized = user(&"a".repeat(600 * 1024));
        let assigned = attribution
            .admit(
                None,
                &start("run"),
                &mut facts(vec![oversized]).prepare("run"),
                1,
                1,
            )
            .await;
        assert!(matches!(
            assigned.diagnostic_event,
            Some(RunEvent::RetainedTailAssociated { ref status, .. })
                if status == "resource_limit"
        ));
    }

    #[tokio::test]
    async fn evidence_from_other_principals_never_matches() {
        let source_items = vec![long_user("task"), long_answer("done")];
        let mut evidence = MemoryEvidence::default();
        evidence.delivered.insert("source-run".into(), 10_000);
        evidence.add_tail_source(
            "other",
            "source-run",
            "source-interaction",
            &source_items,
            Some(source_items.clone()),
        );
        let mut attribution = RunAttribution::new(evidence);
        completed_tail_source(
            &mut attribution,
            "memory-run",
            "memory-interaction",
            "other",
            &source_items,
        );
        let assigned = attribution
            .admit(
                None,
                &start("run"),
                &mut facts(source_items).prepare("run"),
                20_000,
                20_000,
            )
            .await;
        assert_eq!(assigned.grouping_reason, "new_root");
        assert!(matches!(
            assigned.diagnostic_event,
            Some(RunEvent::RetainedTailAssociated { ref status, .. }) if status == "no_match"
        ));
    }

    #[tokio::test]
    async fn identical_failed_input_retries_within_window() {
        for text in ["same request".to_owned(), "x".repeat(600_000)] {
            let mut request = facts(vec![user(&text)]);
            request.has_new_user = true;
            let mut attribution = RunAttribution::new(MemoryEvidence::default());
            let first = attribution
                .admit(
                    None,
                    &start("first"),
                    &mut request.clone().prepare("first"),
                    1_000,
                    1_000,
                )
                .await;
            assert!(first.has_new_user);
            attribution.finish("first", "failed", 2_000);
            let retry = attribution
                .admit(
                    None,
                    &start("retry"),
                    &mut request.prepare("retry"),
                    3_000,
                    3_000,
                )
                .await;
            assert_eq!(retry.interaction_id, first.interaction_id);
            assert_eq!(retry.grouping_reason, "inferred_retry");
            assert!(retry.inferred_retry);
            assert!(!retry.has_new_user);
            assert!(!attribution.has_new_user("retry"));
        }
    }

    #[tokio::test]
    async fn failed_input_with_new_correlation_id_is_one_interaction() {
        for (text, session, first_id) in [
            ("same request".to_owned(), None, None),
            (
                "same request".to_owned(),
                None,
                Some("first-failed-attempt"),
            ),
            ("same request".to_owned(), Some("same-session"), None),
            (
                "same request".to_owned(),
                Some("same-session"),
                Some("first-failed-attempt"),
            ),
            (
                "x".repeat(600_000),
                Some("same-session"),
                Some("first-failed-attempt"),
            ),
        ] {
            let mut first_facts = facts(vec![user(&text)]);
            first_facts.has_new_user = true;
            let first_request = Arc::make_mut(&mut first_facts.client_request);
            first_request.parameters.session.id = session.map(str::to_owned);
            first_request.parameters.session.request_id = first_id.map(str::to_owned);
            let mut retry_facts = first_facts.clone();
            Arc::make_mut(&mut retry_facts.client_request)
                .parameters
                .session
                .request_id = Some("second-exact-client-retry".into());

            let mut attribution = RunAttribution::new(MemoryEvidence::default());
            let first = attribution
                .admit(
                    None,
                    &start("first"),
                    &mut first_facts.prepare("first"),
                    1_000,
                    1_000,
                )
                .await;
            attribution.finish("first", "failed", 2_000);
            let retry = attribution
                .admit(
                    None,
                    &start("retry"),
                    &mut retry_facts.prepare("retry"),
                    3_000,
                    3_000,
                )
                .await;

            assert!(first.has_new_user);
            assert_eq!(retry.interaction_id, first.interaction_id);
            assert_eq!(retry.parent_run_id.as_deref(), Some("first"));
            assert_eq!(retry.grouping_reason, "inferred_retry");
            assert!(retry.inferred_retry);
            assert!(!retry.has_new_user);
            assert!(!attribution.has_new_user("retry"));
        }
    }

    #[tokio::test]
    async fn changed_correlation_id_does_not_weaken_retry_admission_guards() {
        for guard in ["principal", "expired", "committed", "active"] {
            let mut first_facts = facts(vec![user("same request")]);
            first_facts.has_new_user = true;
            Arc::make_mut(&mut first_facts.client_request)
                .parameters
                .session
                .request_id = Some("first".into());
            let mut retry_facts = first_facts.clone();
            Arc::make_mut(&mut retry_facts.client_request)
                .parameters
                .session
                .request_id = Some("retry".into());
            let mut attribution = RunAttribution::new(MemoryEvidence::default());
            let first = attribution
                .admit(
                    None,
                    &start("first"),
                    &mut first_facts.prepare("first"),
                    1_000,
                    1_000,
                )
                .await;
            if guard == "committed" {
                attribution.output_committed("first");
            }
            if guard != "active" {
                attribution.finish("first", "failed", 2_000);
            }
            let mut retry_start = start("retry");
            if guard == "principal" {
                retry_start.principal = "other-owner".into();
            }
            let now = if guard == "expired" { 122_000 } else { 3_000 };
            let retry = attribution
                .admit(
                    None,
                    &retry_start,
                    &mut retry_facts.prepare("retry"),
                    now,
                    now,
                )
                .await;
            assert_ne!(retry.interaction_id, first.interaction_id, "{guard}");
            assert!(!retry.inferred_retry, "{guard}");
            assert!(retry.has_new_user, "{guard}");
        }
    }

    #[tokio::test]
    async fn correlation_id_exclusion_preserves_full_payload_and_session_identity() {
        for difference in [
            "model",
            "sampling",
            "cache",
            "session",
            "turn",
            "parent",
            "metadata",
            "older_history",
            "new_user",
        ] {
            // The diagnostic tail cannot contain this history. Identity must
            // still include the oldest input, not only the captured window.
            let mut first_facts = facts(vec![user("old history"), user(&"x".repeat(600_000))]);
            first_facts.has_new_user = true;
            let request = Arc::make_mut(&mut first_facts.client_request);
            request.parameters.session.id = Some("session".into());
            request.parameters.session.request_id = Some("first".into());
            let mut next_facts = first_facts.clone();
            let next = Arc::make_mut(&mut next_facts.client_request);
            next.parameters.session.request_id = Some("retry".into());
            match difference {
                "model" => next.model = "other-model".into(),
                "sampling" => next.parameters.top_k = Some(7),
                "cache" => next.parameters.cache.key = Some("other-cache".into()),
                "session" => next.parameters.session.id = Some("other-session".into()),
                "turn" => next.parameters.session.turn_id = Some("other-turn".into()),
                "parent" => next.parameters.session.parent_id = Some("other-parent".into()),
                "metadata" => {
                    next.parameters.metadata = Some(std::collections::BTreeMap::from([(
                        "request_id".into(),
                        "payload".into(),
                    )]));
                }
                "older_history" => next.items[0] = user("different old history"),
                "new_user" => next.items.push(user("genuinely new input")),
                _ => unreachable!(),
            }

            let mut attribution = RunAttribution::new(MemoryEvidence::default());
            let first = attribution
                .admit(
                    None,
                    &start("first"),
                    &mut first_facts.prepare("first"),
                    1_000,
                    1_000,
                )
                .await;
            attribution.finish("first", "failed", 2_000);
            let next = attribution
                .admit(
                    None,
                    &start("next"),
                    &mut next_facts.prepare("next"),
                    3_000,
                    3_000,
                )
                .await;
            assert_ne!(next.interaction_id, first.interaction_id, "{difference}");
            assert!(!next.inferred_retry, "{difference}");
            assert!(next.has_new_user, "{difference}");
            assert!(attribution.has_new_user("next"), "{difference}");
        }
    }

    #[tokio::test]
    async fn committed_output_blocks_retry_inference() {
        let items = vec![user("same request")];
        let mut attribution = RunAttribution::new(MemoryEvidence::default());
        let first = attribution
            .admit(
                None,
                &start("first"),
                &mut facts(items.clone()).prepare("first"),
                1_000,
                1_000,
            )
            .await;
        attribution.output_committed("first");
        attribution.finish("first", "failed", 2_000);
        let retry = attribution
            .admit(
                None,
                &start("retry"),
                &mut facts(items).prepare("retry"),
                3_000,
                3_000,
            )
            .await;
        assert_ne!(retry.interaction_id, first.interaction_id);
        assert!(!retry.inferred_retry);
    }

    #[tokio::test]
    async fn delivered_history_marker_links_short_reply_after_stripped_user_context() {
        let reference = "hbhhegswprvwdkzlnhfcvfczuegu";
        let turn1_input = vec![user(
            "你好\n\n<studio_task_plan_context>\nCurrent turn context_id=\"c1\"\n</studio_task_plan_context>",
        )];
        let turn1_output = vec![AiItem::output_text(format!(
            "你好，有什么需要帮忙的？<!--sh:{reference}-->\n"
        ))];
        let turn2_input = vec![
            user("你好"),
            AiItem::output_text(format!("你好，有什么需要帮忙的？<!--sh:{reference}-->")),
            user(
                "hello\n\n<studio_task_plan_context>\nCurrent turn context_id=\"c2\"\n</studio_task_plan_context>",
            ),
        ];

        // 1. Live in-memory path (same process).
        let mut evidence = MemoryEvidence::default();
        evidence.delivered.insert("run-1".into(), 10_000);
        let mut attribution = RunAttribution::new(evidence);
        let first = attribution
            .admit(
                None,
                &start("run-1"),
                &mut facts(turn1_input.clone()).prepare("run-1"),
                9_000,
                9_000,
            )
            .await;
        let delivered = Window::capture_delivered(&turn1_input, &turn1_output).unwrap();
        attribution.insert_tail_source(
            "run-1".into(),
            delivered,
            100_000,
            "owner".into(),
            first.interaction_id.clone(),
        );
        let mut second_facts = facts(turn2_input.clone());
        second_facts.has_new_user = true;
        let second = attribution
            .admit(
                None,
                &start("run-2"),
                &mut second_facts.prepare("run-2"),
                15_000,
                15_000,
            )
            .await;
        assert_ne!(second.interaction_id, first.interaction_id);
        assert_eq!(
            second.parent_interaction_id.as_deref(),
            Some(first.interaction_id.as_str())
        );
        assert_eq!(second.parent_run_id.as_deref(), Some("run-1"));
        assert_eq!(second.grouping_reason, "retained_tail_linked");
        assert!(matches!(
            &second.diagnostic_event,
            Some(RunEvent::RetainedTailAssociated {
                status,
                source_run_id: Some(source_run),
                source_interaction_id: Some(source_interaction),
                ..
            }) if status == "inferred"
                && source_run == "run-1"
                && source_interaction == &first.interaction_id
        ));

        // 2. Cold-restart persisted path (empty in-memory tail, DB marker + ancestor window).
        let mut cold_evidence = MemoryEvidence::default();
        cold_evidence.delivered.insert("run-1".into(), 10_000);
        cold_evidence.delivered_markers.push((
            reference.into(),
            "run-1".into(),
            "int-1".into(),
            "owner".into(),
        ));
        let mut full_turn1 = turn1_input.clone();
        full_turn1.extend(turn1_output.clone());
        cold_evidence.add_tail_source(
            "owner",
            "run-1",
            "int-1",
            &full_turn1,
            Some(full_turn1.clone()),
        );
        let mut cold_attribution = RunAttribution::new(cold_evidence);
        let mut cold_facts = facts(turn2_input);
        cold_facts.has_new_user = true;
        let cold = cold_attribution
            .admit(
                None,
                &start("run-cold"),
                &mut cold_facts.prepare("run-cold"),
                16_000,
                16_000,
            )
            .await;
        assert_eq!(cold.parent_interaction_id.as_deref(), Some("int-1"));
        assert_eq!(cold.parent_run_id.as_deref(), Some("run-1"));
        assert_eq!(cold.grouping_reason, "retained_tail_linked");
    }

    #[tokio::test]
    async fn delivered_history_marker_enforces_text_principal_ambiguity_and_last_turn_guards() {
        let ref_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let ref_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let mut evidence = MemoryEvidence::default();
        evidence.delivered.insert("run-a".into(), 10_000);
        evidence.delivered.insert("run-b".into(), 11_000);
        let mut attribution = RunAttribution::new(evidence);
        let win_a = Window::capture_delivered(
            &[user("u1\n\n<ctx>")],
            &[AiItem::output_text(format!("回复A<!--sh:{ref_a}-->"))],
        )
        .unwrap();
        let win_b = Window::capture_delivered(
            &[user("u2\n\n<ctx>")],
            &[
                AiItem::reasoning(Vec::new(), Vec::new(), Some(format!("<!--sh:{ref_b}-->"))),
                AiItem::output_text("回复B"),
            ],
        )
        .unwrap();
        attribution.insert_tail_source(
            "run-a".into(),
            win_a,
            100_000,
            "owner".into(),
            "int-a".into(),
        );
        attribution.insert_tail_source(
            "run-b".into(),
            win_b,
            100_000,
            "owner".into(),
            "int-b".into(),
        );

        // Tampered visible text with stolen marker must be rejected.
        let tampered = attribution
            .admit(
                None,
                &start("tampered"),
                &mut facts(vec![
                    user("u1"),
                    AiItem::output_text(format!("被篡改的正文<!--sh:{ref_a}-->")),
                    user("next"),
                ])
                .prepare("tampered"),
                15_000,
                15_000,
            )
            .await;
        assert_eq!(tampered.parent_interaction_id, None);
        assert_eq!(tampered.grouping_reason, "new_root");

        // Foreign principal must not link.
        let mut foreign_start = start("foreign");
        foreign_start.principal = "other-owner".into();
        let foreign = attribution
            .admit(
                None,
                &foreign_start,
                &mut facts(vec![
                    user("u1"),
                    AiItem::output_text(format!("回复A<!--sh:{ref_a}-->")),
                    user("next"),
                ])
                .prepare("foreign"),
                15_000,
                15_000,
            )
            .await;
        assert_eq!(foreign.parent_interaction_id, None);

        // Two markers from distinct runs mixed into last assistant turn -> ambiguous.
        let mixed = attribution
            .admit(
                None,
                &start("mixed"),
                &mut facts(vec![
                    user("u1"),
                    AiItem::output_text(format!("回复A<!--sh:{ref_a}--><!--sh:{ref_b}-->")),
                    user("next"),
                ])
                .prepare("mixed"),
                15_000,
                15_000,
            )
            .await;
        assert_eq!(mixed.parent_interaction_id, None);
        assert!(matches!(
            &mixed.diagnostic_event,
            Some(RunEvent::RetainedTailAssociated { status, candidate_count: 2, .. })
                if status == "ambiguous"
        ));

        // Multi-item Responses assistant turn (encrypted_content marker + text) matches ONLY last turn,
        // ignoring earlier turn's marker.
        let mut responses_facts = facts(vec![
            user("u1"),
            AiItem::output_text(format!("回复A<!--sh:{ref_a}-->")),
            user("u2"),
            AiItem::reasoning(Vec::new(), Vec::new(), Some(format!("<!--sh:{ref_b}-->"))),
            AiItem::output_text("回复B"),
            user("u3"),
        ]);
        responses_facts.has_new_user = true;
        let responses = attribution
            .admit(
                None,
                &start("responses"),
                &mut responses_facts.prepare("responses"),
                15_000,
                15_000,
            )
            .await;
        assert_eq!(responses.parent_interaction_id.as_deref(), Some("int-b"));
        assert_eq!(responses.parent_run_id.as_deref(), Some("run-b"));
        assert_eq!(responses.grouping_reason, "retained_tail_linked");
    }
}
