use std::collections::{BTreeSet, HashMap, HashSet};

const RETRY_WINDOW_MS: i64 = 120_000;
pub(super) const TAIL_MERGE_WINDOW_MS: i64 = 300_000;
/// Terminal runs older than both the retry window (2 min) and rapid continuation
/// window (2 s) are no longer referenced in memory; sweeping them bounds
/// `GroupingIndex.runs` across long-running server uptimes.
const FINISHED_RUN_RETENTION_MS: i64 = TAIL_MERGE_WINDOW_MS;
/// 已完成（非 active / 非 waiting_client）Run 的内存保留上限，防止突发流量在 TTL 窗口内无界增长。
const MAX_TERMINAL_RUNS: usize = 16_384;

/// Kernel input: caller-confirmed facts plus evidence Run Attribution computed.
/// The decision table never reads request or store types directly.
#[derive(Debug, Clone)]
pub(super) struct AssignInput<'a> {
    pub run_id: &'a str,
    pub principal: &'a str,
    pub project_id: Option<&'a str>,
    pub canonical_fingerprint: &'a str,
    pub has_new_user: bool,
    pub has_matching_pending_tool_result: bool,
    pub generation_parent_id: Option<&'a str>,
    pub ingress_received_at: i64,
}

#[derive(Debug, Clone)]
pub(super) struct GroupAssignment {
    pub interaction_id: String,
    pub parent_run_id: Option<String>,
    pub inferred_retry: bool,
    pub grouping_reason: &'static str,
    pub parent_interaction_id: Option<String>,
    pub diagnostic_source_run_id: Option<String>,
    pub interrupt_parent: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DiagnosticKind {
    CurrentTool,
    ToolResultBranch,
    RetainedTail,
}

#[derive(Debug, Clone)]
pub(super) struct DiagnosticSource {
    pub partition_day: Option<chrono::NaiveDate>,
    pub run_id: String,
    pub interaction_id: String,
    pub delivery_completed_at: Option<i64>,
    pub kind: DiagnosticKind,
    pub user_after_match: bool,
}

impl DiagnosticSource {
    pub(super) fn tail_merge_eligible(&self, ingress_received_at: i64) -> bool {
        self.delivery_completed_at.is_some_and(|delivered_at| {
            ingress_received_at
                .checked_sub(delivered_at)
                .is_some_and(|elapsed| (0..=TAIL_MERGE_WINDOW_MS).contains(&elapsed))
        })
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub(super) struct ObservedParent {
    #[sqlx(default)]
    pub partition_day: Option<chrono::NaiveDate>,
    pub project_id: Option<String>,
    pub interaction_id: String,
    pub run_id: String,
    pub delivery_completed_at: Option<i64>,
}

#[derive(Debug, Clone)]
struct RetryCandidate {
    interaction_id: String,
    run_id: String,
    principal: String,
    project_id: Option<String>,
    fingerprint: String,
    failed_at: Option<i64>,
    finished_at: Option<i64>,
    terminal_key: Option<(i64, u64)>,
    client_output_committed: bool,
    active: bool,
    waiting_client: bool,
    has_new_user: bool,
    generation_parent_id: Option<String>,
}

fn remove_from_bucket(map: &mut HashMap<String, Vec<String>>, key: &str, run_id: &str) {
    if let Some(runs) = map.get_mut(key) {
        if let Some(pos) = runs.iter().position(|id| id == run_id) {
            runs.swap_remove(pos);
        }
        if runs.is_empty() {
            map.remove(key);
        }
    }
}

pub(super) struct GroupingIndex {
    runs: HashMap<String, RetryCandidate>,
    by_fingerprint: HashMap<String, Vec<String>>,
    by_parent_node: HashMap<String, Vec<String>>,
    by_interaction: HashMap<String, Vec<String>>,
    /// 仅追踪非 `active` 且非 `waiting_client` 的终态 run：`(finished_at, seq, run_id)`。
    /// 支持无过期时 O(1) `sweep` 以及按最早完成顺序淘汰超限终态 run。
    terminal_order: BTreeSet<(i64, u64, String)>,
    next_seq: u64,
    max_terminal_runs: usize,
}

impl Default for GroupingIndex {
    fn default() -> Self {
        Self {
            runs: HashMap::new(),
            by_fingerprint: HashMap::new(),
            by_parent_node: HashMap::new(),
            by_interaction: HashMap::new(),
            terminal_order: BTreeSet::new(),
            next_seq: 0,
            max_terminal_runs: MAX_TERMINAL_RUNS,
        }
    }
}

impl GroupingIndex {
    #[cfg(test)]
    fn with_max_terminal_runs(max_terminal_runs: usize) -> Self {
        Self {
            max_terminal_runs,
            ..Self::default()
        }
    }

    fn remove_run(&mut self, run_id: &str) {
        let Some(run) = self.runs.remove(run_id) else {
            return;
        };
        if let Some((finished_at, seq)) = run.terminal_key {
            self.terminal_order
                .remove(&(finished_at, seq, run.run_id.clone()));
        }
        remove_from_bucket(&mut self.by_fingerprint, &run.fingerprint, run_id);
        remove_from_bucket(&mut self.by_interaction, &run.interaction_id, run_id);
        if let Some(parent) = run.generation_parent_id.as_deref() {
            remove_from_bucket(&mut self.by_parent_node, parent, run_id);
        }
    }

    pub(super) fn forget_run(&mut self, run_id: &str) {
        self.remove_run(run_id);
    }

    pub fn forget_interactions(&mut self, interactions: &[String]) {
        for interaction_id in interactions {
            if let Some(run_ids) = self.by_interaction.remove(interaction_id) {
                for run_id in run_ids {
                    self.remove_run(&run_id);
                }
            }
        }
    }

    /// 快速续接只描述父响应的第一个后继；该 node 已被其他 Run 续接时，
    /// 后到的带 User 请求是并行分支。失败且未向客户端输出的尝试不算续接，
    /// 否则同一请求的重试会被误判成分支。窗口仅 2 秒，内存证据足够，无需持久化查询。
    fn node_has_continuation(&self, input: &AssignInput<'_>) -> bool {
        let Some(node) = input.generation_parent_id else {
            return false;
        };
        let Some(run_ids) = self.by_parent_node.get(node) else {
            return false;
        };
        run_ids.iter().any(|run_id| {
            self.runs.get(run_id).is_some_and(|run| {
                run.project_id.as_deref() == input.project_id
                    && !(run.failed_at.is_some() && !run.client_output_committed)
            })
        })
    }

    fn retry_candidate(&self, input: &AssignInput<'_>, now: i64) -> Option<&RetryCandidate> {
        let run_ids = self.by_fingerprint.get(input.canonical_fingerprint)?;
        let mut best: Option<&RetryCandidate> = None;
        for run_id in run_ids {
            let Some(candidate) = self.runs.get(run_id) else {
                continue;
            };
            if candidate.principal != input.principal
                || candidate.project_id.as_deref() != input.project_id
            {
                continue;
            }
            if candidate.active {
                return None;
            }
            if !candidate.client_output_committed
                && candidate.failed_at.is_some_and(|failed_at| {
                    now >= failed_at && now.saturating_sub(failed_at) < RETRY_WINDOW_MS
                })
                && best.is_none_or(|current| candidate.failed_at > current.failed_at)
            {
                best = Some(candidate);
            }
        }
        best
    }

    pub fn assign(
        &mut self,
        input: AssignInput<'_>,
        now: i64,
        parent: Option<&ObservedParent>,
        diagnostic: Option<&DiagnosticSource>,
    ) -> GroupAssignment {
        let retry_candidate = self.retry_candidate(&input, now);
        let mut grouping_reason = "new_root";
        let mut parent_interaction_id = None;
        let mut diagnostic_source_run_id = None;
        let mut interrupt_parent = false;
        let (interaction_id, parent_run_id, inferred_retry) = if let Some(source) =
            diagnostic.filter(|source| source.kind == DiagnosticKind::ToolResultBranch)
        {
            grouping_reason = "new_user";
            parent_interaction_id = Some(source.interaction_id.clone());
            diagnostic_source_run_id = Some(source.run_id.clone());
            interrupt_parent = true;
            (
                stravia_runtime_contract::identifier::new_llm_id(),
                Some(source.run_id.clone()),
                false,
            )
        } else if let Some(source) =
            diagnostic.filter(|source| source.kind == DiagnosticKind::CurrentTool)
        {
            grouping_reason = "current_tool_continuation";
            diagnostic_source_run_id = Some(source.run_id.clone());
            (
                source.interaction_id.clone(),
                Some(source.run_id.clone()),
                false,
            )
        } else if let Some(parent) = parent {
            let continuation = if !input.has_new_user {
                Some("exact_continuation")
            } else if input.has_matching_pending_tool_result {
                Some("pending_tool_result")
            } else if !self.node_has_continuation(&input)
                && parent.delivery_completed_at.is_some_and(|delivered_at| {
                    input
                        .ingress_received_at
                        .checked_sub(delivered_at)
                        .is_some_and(|elapsed| (0..=2000).contains(&elapsed))
                })
            {
                Some("rapid_exact_continuation")
            } else {
                None
            };
            if let Some(reason) = continuation {
                grouping_reason = reason;
                (
                    parent.interaction_id.clone(),
                    Some(parent.run_id.clone()),
                    false,
                )
            } else {
                grouping_reason = "new_user";
                parent_interaction_id = Some(parent.interaction_id.clone());
                interrupt_parent = true;
                (
                    stravia_runtime_contract::identifier::new_llm_id(),
                    Some(parent.run_id.clone()),
                    false,
                )
            }
        } else if input.generation_parent_id.is_some() {
            grouping_reason = "unmatched_parent";
            (
                stravia_runtime_contract::identifier::new_llm_id(),
                None,
                false,
            )
        } else if let Some(source) = diagnostic {
            diagnostic_source_run_id = Some(source.run_id.clone());
            if !source.user_after_match && source.tail_merge_eligible(input.ingress_received_at) {
                grouping_reason = "retained_tail_continuation";
                (
                    source.interaction_id.clone(),
                    Some(source.run_id.clone()),
                    false,
                )
            } else {
                grouping_reason = "retained_tail_linked";
                parent_interaction_id = Some(source.interaction_id.clone());
                interrupt_parent = source.user_after_match;
                (
                    stravia_runtime_contract::identifier::new_llm_id(),
                    Some(source.run_id.clone()),
                    false,
                )
            }
        } else if let Some(candidate) = retry_candidate {
            grouping_reason = "inferred_retry";
            (
                candidate.interaction_id.clone(),
                Some(candidate.run_id.clone()),
                true,
            )
        } else {
            (
                stravia_runtime_contract::identifier::new_llm_id(),
                None,
                false,
            )
        };
        // 工具续接等归属证据优先，但不应把同一交互内的完整请求重试再当作新输入。
        let inferred_retry = inferred_retry
            || retry_candidate.is_some_and(|candidate| candidate.interaction_id == interaction_id);
        if self.runs.contains_key(input.run_id) {
            self.remove_run(input.run_id);
        }
        let run_id = input.run_id.to_owned();
        let fingerprint = input.canonical_fingerprint.to_owned();
        let parent_node = input.generation_parent_id.map(str::to_owned);
        self.by_fingerprint
            .entry(fingerprint.clone())
            .or_default()
            .push(run_id.clone());
        self.by_interaction
            .entry(interaction_id.clone())
            .or_default()
            .push(run_id.clone());
        if let Some(parent) = parent_node.clone() {
            self.by_parent_node
                .entry(parent)
                .or_default()
                .push(run_id.clone());
        }
        self.runs.insert(
            run_id.clone(),
            RetryCandidate {
                interaction_id: interaction_id.clone(),
                run_id,
                principal: input.principal.to_owned(),
                project_id: input.project_id.map(str::to_owned),
                fingerprint,
                failed_at: None,
                finished_at: None,
                terminal_key: None,
                client_output_committed: false,
                active: true,
                waiting_client: false,
                has_new_user: input.has_new_user,
                generation_parent_id: parent_node,
            },
        );
        GroupAssignment {
            interaction_id,
            parent_run_id,
            inferred_retry,
            grouping_reason,
            parent_interaction_id,
            diagnostic_source_run_id,
            interrupt_parent,
        }
    }

    pub fn output_committed(&mut self, run_id: &str) {
        if let Some(run) = self.runs.get_mut(run_id) {
            run.client_output_committed = true;
        }
    }

    pub fn finish(&mut self, run_id: &str, status: &str, now: i64) {
        let mut old_key = None;
        let mut new_key = None;
        if let Some(run) = self.runs.get_mut(run_id) {
            run.active = false;
            run.waiting_client = status == "waiting_client";
            run.finished_at = Some(now);
            if status == "failed" || status == "delivery_failed" {
                run.failed_at = Some(now);
            }
            old_key = run.terminal_key.take();
            if !run.waiting_client {
                let seq = self.next_seq;
                self.next_seq = self.next_seq.wrapping_add(1);
                run.terminal_key = Some((now, seq));
                new_key = Some((now, seq));
            }
        }
        if let Some((finished_at, seq)) = old_key {
            self.terminal_order
                .remove(&(finished_at, seq, run_id.to_owned()));
        }
        if let Some((finished_at, seq)) = new_key {
            self.terminal_order
                .insert((finished_at, seq, run_id.to_owned()));
            while self.terminal_order.len() > self.max_terminal_runs {
                let Some((_, _, oldest_run_id)) = self.terminal_order.pop_first() else {
                    break;
                };
                self.remove_run(&oldest_run_id);
            }
        }
    }

    pub(super) fn sweep(&mut self, now: i64) {
        while let Some(&(finished_at, _, _)) = self.terminal_order.first() {
            if now < finished_at || now.saturating_sub(finished_at) <= FINISHED_RUN_RETENTION_MS {
                break;
            }
            let Some((_, _, run_id)) = self.terminal_order.pop_first() else {
                break;
            };
            self.remove_run(&run_id);
        }
    }

    pub(super) fn project_for_run(&self, run_id: &str) -> Option<&str> {
        self.runs.get(run_id)?.project_id.as_deref()
    }

    pub fn interaction_for_run(&self, run_id: &str) -> Option<&str> {
        self.runs.get(run_id).map(|run| run.interaction_id.as_str())
    }

    pub fn has_new_user(&self, run_id: &str) -> bool {
        self.runs.get(run_id).is_some_and(|run| run.has_new_user)
    }

    pub fn set_has_new_user(&mut self, run_id: &str, has_new_user: bool) {
        if let Some(run) = self.runs.get_mut(run_id) {
            run.has_new_user = has_new_user;
        }
    }
}

pub(super) fn rollup_status<'a>(
    statuses: impl IntoIterator<Item = (&'a str, bool)>,
) -> &'static str {
    let mut waiting = false;
    let mut completed = false;
    let mut disconnected = false;
    for (status, is_leaf) in statuses {
        if status == "running" {
            return "running";
        }
        waiting |= is_leaf && status == "waiting_client";
        completed |= status == "completed";
        disconnected |= is_leaf && status == "disconnected";
    }
    if waiting {
        "waiting_client"
    } else if completed {
        "completed"
    } else if disconnected {
        "disconnected"
    } else {
        "interrupted"
    }
}

pub(super) struct ClientToolEvidence<'a> {
    pub sequence: i64,
    pub run_id: &'a str,
    pub tool_id: Option<&'a str>,
    pub is_handoff: bool,
}

/// 输入为同一交互按 sequence 排序的证据；重复 handoff ID 不能证明分支归属。
pub(super) fn resolved_client_tool_runs<'a>(
    events: impl IntoIterator<Item = ClientToolEvidence<'a>>,
) -> HashSet<&'a str> {
    let mut runs = HashMap::new();
    let mut calls = HashMap::<&str, (&str, i64, bool)>::new();
    for event in events {
        if event.is_handoff {
            runs.entry(event.run_id).or_insert(true);
            let Some(id) = event.tool_id.filter(|id| !id.is_empty()) else {
                runs.insert(event.run_id, false);
                continue;
            };
            match calls.entry(id) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert((event.run_id, event.sequence, false));
                }
                std::collections::hash_map::Entry::Occupied(entry) => {
                    runs.insert(entry.get().0, false);
                    runs.insert(event.run_id, false);
                }
            }
        } else if let Some((owner, sequence, returned)) =
            event.tool_id.and_then(|id| calls.get_mut(id))
            && *owner != event.run_id
            && event.sequence > *sequence
        {
            *returned = true;
        }
    }
    for (run, _, returned) in calls.into_values() {
        if !returned {
            runs.insert(run, false);
        }
    }
    runs.into_iter()
        .filter_map(|(run, resolved)| resolved.then_some(run))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tool_evidence_requires_complete_unambiguous_later_returns() {
        let evidence = |sequence, run_id, tool_id, is_handoff| ClientToolEvidence {
            sequence,
            run_id,
            tool_id,
            is_handoff,
        };
        assert_eq!(
            resolved_client_tool_runs([
                evidence(1, "waiting", Some("a"), true),
                evidence(2, "waiting", Some("b"), true),
                evidence(3, "sibling", Some("a"), false),
                evidence(4, "sibling", Some("b"), false),
                evidence(5, "sibling", Some("b"), false),
            ]),
            HashSet::from(["waiting"])
        );
        for events in [
            vec![evidence(1, "w", Some("a"), true)],
            vec![evidence(1, "r", Some("a"), false)],
            vec![
                evidence(1, "r", Some("a"), false),
                evidence(2, "w", Some("a"), true),
            ],
            vec![evidence(1, "w", None, true), evidence(2, "r", None, false)],
            vec![
                evidence(1, "w", Some(""), true),
                evidence(2, "r", Some(""), false),
            ],
            vec![
                evidence(1, "w", Some("a"), true),
                evidence(2, "w", Some("a"), false),
            ],
            vec![
                evidence(1, "w", Some("a"), true),
                evidence(2, "r", Some("a"), false),
                evidence(3, "other", Some("a"), true),
                evidence(4, "r", Some("a"), false),
            ],
            vec![
                evidence(1, "w", Some("a"), true),
                evidence(2, "w", Some("b"), true),
                evidence(3, "r", Some("a"), false),
            ],
        ] {
            assert!(resolved_client_tool_runs(events).is_empty());
        }
    }

    fn input<'a>(id: &'a str, principal: &'a str, fingerprint: &'a str) -> AssignInput<'a> {
        AssignInput {
            run_id: id,
            principal,
            project_id: None,
            canonical_fingerprint: fingerprint,
            has_new_user: true,
            has_matching_pending_tool_result: false,
            generation_parent_id: None,
            ingress_received_at: 0,
        }
    }
    #[test]
    fn failed_root_retry_requires_every_exact_guard() {
        let mut index = GroupingIndex::default();
        let first = index.assign(input("one", "principal", "exact"), 1_000, None, None);
        index.finish("one", "failed", 2_000);
        let retry = index.assign(input("two", "principal", "exact"), 121_999, None, None);
        assert_eq!(retry.interaction_id, first.interaction_id);
        assert!(retry.inferred_retry);
        index.finish("two", "failed", 123_000);
        let late = index.assign(input("three", "principal", "exact"), 243_000, None, None);
        assert_ne!(late.interaction_id, first.interaction_id);
        let other = index.assign(input("four", "other", "exact"), 243_002, None, None);
        assert_ne!(other.interaction_id, first.interaction_id);
    }
    #[test]
    fn output_commit_and_concurrency_prevent_inferred_retry() {
        let mut committed = GroupingIndex::default();
        let first = committed.assign(input("one", "p", "f"), 0, None, None);
        committed.output_committed("one");
        committed.finish("one", "failed", 1);
        let retry = committed.assign(input("two", "p", "f"), 2, None, None);
        assert_ne!(retry.interaction_id, first.interaction_id);
        let mut concurrent = GroupingIndex::default();
        let active = concurrent.assign(input("active", "p", "f"), 0, None, None);
        let duplicate = concurrent.assign(input("duplicate", "p", "f"), 1, None, None);
        assert_ne!(duplicate.interaction_id, active.interaction_id);
    }
    #[test]
    fn failed_candidate_cannot_merge_while_an_exact_request_is_active() {
        let mut index = GroupingIndex::default();
        let failed = index.assign(input("failed", "p", "f"), 1_000, None, None);
        let active = index.assign(input("active", "p", "f"), 1_001, None, None);
        index.finish("failed", "failed", 2_000);
        let duplicate = index.assign(input("duplicate", "p", "f"), 3_000, None, None);
        assert_ne!(duplicate.interaction_id, failed.interaction_id);
        assert_ne!(duplicate.interaction_id, active.interaction_id);
        assert!(!duplicate.inferred_retry);
    }

    #[test]
    fn rebinding_does_not_retry_another_projects_failure() {
        let mut index = GroupingIndex::default();
        let mut first = input("first", "owner", "same");
        first.project_id = Some("a");
        let original = index.assign(first, 1_000, None, None);
        index.finish("first", "failed", 1_100);
        let mut next = input("second", "owner", "same");
        next.project_id = Some("b");
        let other = index.assign(next, 1_200, None, None);
        assert_ne!(other.interaction_id, original.interaction_id);
        assert_eq!(other.parent_run_id, None);
        assert!(!other.inferred_retry);

        let mut retry = input("retry", "owner", "same");
        retry.project_id = Some("a");
        let resumed = index.assign(retry, 1_300, None, None);
        assert_eq!(resumed.interaction_id, original.interaction_id);
        assert!(resumed.inferred_retry);
    }

    #[test]
    fn failed_retry_requires_exact_principal_payload_and_time_window() {
        for (principal, fingerprint, now) in [
            ("other-principal", "exact", 3_000),
            ("principal", "different-payload", 3_000),
            ("principal", "exact", 1_999),
            ("principal", "exact", 122_000),
        ] {
            let mut index = GroupingIndex::default();
            let first = index.assign(input("first", "principal", "exact"), 1_000, None, None);
            index.finish("first", "failed", 2_000);
            let next = index.assign(input("next", principal, fingerprint), now, None, None);
            assert_ne!(next.interaction_id, first.interaction_id);
            assert!(!next.inferred_retry);
        }
    }

    #[test]
    fn explicit_parent_never_uses_failed_root_inference() {
        let mut index = GroupingIndex::default();
        let failed = index.assign(input("failed", "p", "f"), 0, None, None);
        index.finish("failed", "failed", 1);
        let mut continuation = input("continuation", "p", "f");
        continuation.generation_parent_id = Some("unobserved-parent");
        continuation.has_new_user = false;
        let assigned = index.assign(continuation, 2, None, None);
        assert_ne!(assigned.interaction_id, failed.interaction_id);
        assert!(!assigned.inferred_retry);
        assert_eq!(assigned.parent_run_id, None);
    }

    fn source(
        kind: DiagnosticKind,
        user_after_match: bool,
        delivered_at: Option<i64>,
    ) -> DiagnosticSource {
        DiagnosticSource {
            partition_day: None,
            run_id: "source-run".into(),
            interaction_id: "source-interaction".into(),
            delivery_completed_at: delivered_at,
            kind,
            user_after_match,
        }
    }

    #[test]
    fn current_tool_continuation_merges_without_window_or_user_split() {
        let mut index = GroupingIndex::default();
        let mut input = input("child", "p", "f");
        input.has_new_user = true;
        input.ingress_received_at = 400_000;
        let assigned = index.assign(
            input,
            400_000,
            None,
            Some(&source(DiagnosticKind::CurrentTool, true, Some(1))),
        );
        assert_eq!(assigned.interaction_id, "source-interaction");
        assert_eq!(assigned.parent_run_id.as_deref(), Some("source-run"));
        assert_eq!(assigned.grouping_reason, "current_tool_continuation");
        assert_eq!(assigned.parent_interaction_id, None);
        assert!(!assigned.interrupt_parent);
        assert_eq!(
            assigned.diagnostic_source_run_id.as_deref(),
            Some("source-run")
        );
    }

    #[test]
    fn retained_tail_merges_on_inclusive_five_minute_window() {
        let mut index = GroupingIndex::default();
        for elapsed in [0_i64, TAIL_MERGE_WINDOW_MS] {
            let run_id = format!("child-{elapsed}");
            let mut input = input(&run_id, "p", "f");
            input.has_new_user = false;
            input.ingress_received_at = 10_000 + elapsed;
            let received_at = input.ingress_received_at;
            let assigned = index.assign(
                input,
                received_at,
                None,
                Some(&source(DiagnosticKind::RetainedTail, false, Some(10_000))),
            );
            assert_eq!(assigned.interaction_id, "source-interaction", "{elapsed}");
            assert_eq!(assigned.grouping_reason, "retained_tail_continuation");
            assert_eq!(assigned.parent_interaction_id, None);
            assert!(!assigned.interrupt_parent);
        }
    }

    #[test]
    fn retained_tail_links_new_interaction_outside_window_or_without_time() {
        let mut index = GroupingIndex::default();
        let cases = [
            (TAIL_MERGE_WINDOW_MS + 1, Some(10_000_i64)),
            (1, None),
            (-1, Some(10_000)),
        ];
        for (elapsed, delivered_at) in cases {
            let run_id = format!("child-{elapsed}-{delivered_at:?}");
            let mut input = input(&run_id, "p", "f");
            input.ingress_received_at = delivered_at.unwrap_or(10_000) + elapsed;
            let received_at = input.ingress_received_at;
            let assigned = index.assign(
                input,
                received_at,
                None,
                Some(&source(DiagnosticKind::RetainedTail, false, delivered_at)),
            );
            assert_ne!(assigned.interaction_id, "source-interaction");
            assert_eq!(
                assigned.parent_interaction_id.as_deref(),
                Some("source-interaction")
            );
            assert_eq!(assigned.grouping_reason, "retained_tail_linked");
            assert!(!assigned.interrupt_parent);
        }
    }

    #[test]
    fn new_user_after_retained_tail_creates_child_and_interrupts() {
        let mut index = GroupingIndex::default();
        let mut input = input("child", "p", "f");
        input.has_new_user = true;
        input.ingress_received_at = 10_001;
        let assigned = index.assign(
            input,
            10_001,
            None,
            Some(&source(DiagnosticKind::RetainedTail, true, Some(10_000))),
        );
        assert_ne!(assigned.interaction_id, "source-interaction");
        assert_eq!(
            assigned.parent_interaction_id.as_deref(),
            Some("source-interaction")
        );
        assert_eq!(assigned.grouping_reason, "retained_tail_linked");
        assert!(assigned.interrupt_parent);
    }

    #[test]
    fn confirmed_generation_parent_ignores_retained_tail_source() {
        let mut index = GroupingIndex::default();
        let mut input = input("child", "p", "f");
        input.has_new_user = false;
        input.generation_parent_id = Some("node");
        let parent = ObservedParent {
            partition_day: None,
            project_id: None,
            interaction_id: "exec-interaction".into(),
            run_id: "exec-run".into(),
            delivery_completed_at: Some(1),
        };
        let assigned = index.assign(
            input,
            2,
            Some(&parent),
            Some(&source(DiagnosticKind::RetainedTail, false, Some(1))),
        );
        assert_eq!(assigned.interaction_id, "exec-interaction");
        assert_eq!(assigned.grouping_reason, "exact_continuation");
        assert_eq!(assigned.diagnostic_source_run_id, None);
    }

    #[test]
    fn status_rollup_is_activity_first() {
        assert_eq!(
            rollup_status([("completed", true), ("running", true)]),
            "running"
        );
        assert_eq!(
            rollup_status([("completed", false), ("waiting_client", true)]),
            "waiting_client"
        );
        assert_eq!(
            rollup_status([("completed", true), ("failed", true)]),
            "completed"
        );
        assert_eq!(rollup_status([("failed", true)]), "interrupted");
    }

    #[test]
    fn grouping_index_sweep_prunes_only_expired_terminal_runs() {
        let mut index = GroupingIndex::default();
        let make_input = |run_id| AssignInput {
            run_id,
            principal: "p",
            project_id: None,
            canonical_fingerprint: "fp",
            has_new_user: true,
            has_matching_pending_tool_result: false,
            generation_parent_id: None,
            ingress_received_at: 1_000,
        };
        index.assign(make_input("active"), 1_000, None, None);
        index.assign(make_input("waiting"), 1_000, None, None);
        index.finish("waiting", "waiting_client", 2_000);
        index.assign(make_input("recent_done"), 1_000, None, None);
        index.finish("recent_done", "completed", 250_000);
        index.assign(make_input("old_done"), 1_000, None, None);
        index.finish("old_done", "completed", 2_000);
        index.assign(make_input("old_failed"), 1_000, None, None);
        index.finish("old_failed", "failed", 2_000);

        index.sweep(2_000 + FINISHED_RUN_RETENTION_MS + 1);
        assert!(index.interaction_for_run("active").is_some());
        assert!(index.interaction_for_run("waiting").is_some());
        assert!(index.interaction_for_run("recent_done").is_some());
        assert!(index.interaction_for_run("old_done").is_none());
        assert!(index.interaction_for_run("old_failed").is_none());
        assert!(
            index
                .by_fingerprint
                .get("fp")
                .is_some_and(|runs| runs.len() == 3)
        );
    }

    #[test]
    fn grouping_index_bounds_terminal_runs_without_evicting_active_or_waiting() {
        let mut index = GroupingIndex::with_max_terminal_runs(2);
        let make_input = |run_id, fp, parent| AssignInput {
            run_id,
            principal: "p",
            project_id: None,
            canonical_fingerprint: fp,
            has_new_user: true,
            has_matching_pending_tool_result: false,
            generation_parent_id: parent,
            ingress_received_at: 1_000,
        };
        index.assign(
            make_input("active", "fp-a", Some("node-a")),
            1_000,
            None,
            None,
        );
        index.assign(
            make_input("waiting", "fp-w", Some("node-w")),
            1_000,
            None,
            None,
        );
        index.finish("waiting", "waiting_client", 1_500);

        index.assign(
            make_input("done-1", "fp-1", Some("node-1")),
            1_000,
            None,
            None,
        );
        index.finish("done-1", "completed", 2_000);
        index.assign(
            make_input("done-2", "fp-2", Some("node-2")),
            1_000,
            None,
            None,
        );
        index.finish("done-2", "failed", 3_000);
        index.assign(
            make_input("done-3", "fp-3", Some("node-3")),
            1_000,
            None,
            None,
        );
        index.finish("done-3", "completed", 4_000);

        // 最老终态 done-1 已被淘汰且二级索引同步清理；active/waiting 与较新终态全部保留。
        assert!(index.interaction_for_run("done-1").is_none());
        assert!(!index.by_fingerprint.contains_key("fp-1"));
        assert!(!index.by_parent_node.contains_key("node-1"));
        assert!(index.interaction_for_run("active").is_some());
        assert!(index.interaction_for_run("waiting").is_some());
        assert!(index.interaction_for_run("done-2").is_some());
        assert!(index.interaction_for_run("done-3").is_some());

        // forget_interactions 精准移除关联 run 及二级索引。
        let done2_int = index.interaction_for_run("done-2").unwrap().to_owned();
        index.forget_interactions(&[done2_int]);
        assert!(index.interaction_for_run("done-2").is_none());
        assert!(!index.by_fingerprint.contains_key("fp-2"));
        assert!(!index.by_parent_node.contains_key("node-2"));
    }
}
