use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use parking_lot::Mutex;
use stravia_runtime_contract::protocol::ir::AiItem;

use super::{LogicalTurn, VirtualWindow};
use crate::history_tail::{MAX_CANDIDATES, TailIndex, Window};

pub(super) const SOFT_LINEAGE_TTL_MS: i64 = 24 * 60 * 60 * 1000;
const MAX_WARMED_PRINCIPALS: usize = 1024;

#[derive(Clone, Debug)]
pub(super) struct SoftLineageEntry {
    pub(super) history_epoch: i64,
    pub(super) conversation_id: String,
    pub(super) conversation_created_at_ms: i64,
    pub(super) atomic_checkpoint_id: Option<String>,
    pub(super) virtual_window: Option<VirtualWindow>,
    pub(super) logical_turn: Option<LogicalTurn>,
}

#[derive(Clone, Debug)]
pub(super) struct SoftLineageMatch {
    pub(super) entry: SoftLineageEntry,
    pub(super) via_tool_continuation: bool,
    pub(super) user_after_match: bool,
}

#[derive(Default)]
struct SoftLineageState {
    tail: TailIndex,
    entries: HashMap<String, SoftLineageEntry>,
    warmed_principals: HashSet<(String, i64)>,
}

/// 同 Principal、同 `history_epoch` 内的有界软血缘索引，复用 `history_tail` 的
/// 尾部匹配内核。只在严格前缀发现失败时用于恢复原子会话状态、
/// `conversation_id` 与新 `VirtualWindow`，不修改严格 `turn_nodes` 父边。
#[derive(Clone, Default)]
pub(super) struct SoftLineageIndex {
    inner: Arc<Mutex<SoftLineageState>>,
}

impl SoftLineageIndex {
    pub(super) fn capture_delivered<I, O>(input: &[I], output: &[O]) -> Option<Window>
    where
        I: Borrow<AiItem>,
        O: Borrow<AiItem>,
    {
        if output.is_empty() {
            return None;
        }
        Window::capture_delivered(input, output)
    }

    pub(super) fn has_run(&self, generation_id: &str) -> bool {
        self.inner.lock().tail.has_run(generation_id)
    }

    pub(super) fn needs_cold_warm(&self, principal: &str, history_epoch: i64) -> bool {
        let guard = self.inner.lock();
        !guard
            .warmed_principals
            .iter()
            .any(|(p, epoch)| *epoch == history_epoch && p == principal)
    }

    pub(super) fn mark_cold_warmed(&self, principal: &str, history_epoch: i64) {
        let mut guard = self.inner.lock();
        if guard.warmed_principals.len() >= MAX_WARMED_PRINCIPALS {
            guard.warmed_principals.clear();
        }
        guard
            .warmed_principals
            .insert((principal.to_owned(), history_epoch));
    }

    pub(super) fn insert_delivered(
        &self,
        principal: &str,
        generation_id: String,
        window: Window,
        entry: SoftLineageEntry,
        now_ms: i64,
    ) {
        let mut guard = self.inner.lock();
        let state = &mut *guard;
        state.tail.sweep(now_ms);
        state.tail.insert(
            generation_id.clone(),
            window,
            now_ms.saturating_add(SOFT_LINEAGE_TTL_MS),
            principal,
            &generation_id,
        );
        state.entries.insert(generation_id, entry);
        let tail = &state.tail;
        state.entries.retain(|id, _| tail.has_run(id));
    }

    pub(super) fn match_request(
        &self,
        principal: &str,
        items: &[AiItem],
        history_epoch: i64,
        now_ms: i64,
        require_atomic: bool,
    ) -> Option<SoftLineageMatch> {
        let input = Window::capture(items)?;
        let mut guard = self.inner.lock();
        let state = &mut *guard;
        state.tail.sweep(now_ms);
        let tail = &state.tail;
        state.entries.retain(|id, _| tail.has_run(id));
        let eligible = |entry: &SoftLineageEntry| {
            entry.history_epoch == history_epoch
                && (!require_atomic || entry.atomic_checkpoint_id.is_some())
        };

        // 1. 当前末尾未完成工具调用续接：每个工具调用 ID 必须唯一收敛到同一源节点。
        if let Some(tool_ids) = input.current_tail_tool_ids() {
            let mut resolved_run: Option<String> = None;
            let mut valid = true;
            for tool_id in &tool_ids {
                let mut matches = state
                    .tail
                    .pending_runs(tool_id, principal, now_ms)
                    .into_iter()
                    .filter(|(run, _)| state.entries.get(run).is_some_and(eligible));
                let Some((run, _)) = matches.next() else {
                    valid = false;
                    break;
                };
                if matches.next().is_some() {
                    valid = false;
                    break;
                }
                match &resolved_run {
                    Some(existing) if existing != &run => {
                        valid = false;
                        break;
                    }
                    None => resolved_run = Some(run),
                    _ => {}
                }
            }
            if valid
                && let Some(run_id) = resolved_run
                && let Some(entry) = state.entries.get(&run_id).cloned()
            {
                return Some(SoftLineageMatch {
                    entry,
                    via_tool_continuation: true,
                    user_after_match: input.user_in_tail(),
                });
            }
        }

        // 2. 保留尾段最长后缀强匹配（如客户端压缩保留最近对话，或前段被改写/删图）。
        let mut candidates = Vec::new();
        for run_id in state.tail.fingerprint_runs(&input, principal) {
            if !state.entries.get(&run_id).is_some_and(eligible) {
                continue;
            }
            if let Some(window) = state.tail.window(&run_id) {
                candidates.push((run_id.clone(), run_id, window));
                if candidates.len() > MAX_CANDIDATES {
                    break;
                }
            }
        }
        if !candidates.is_empty() {
            let associated = TailIndex::associate_tail(Some(&input), &candidates);
            if associated.status == "inferred"
                && let Some(source_id) = associated.source_run_id
                && let Some(start) = associated.input_start
            {
                // 纯重复旧交付尾段且无任何新增后缀不视为软续接。
                if !input.has_suffix_after(start, associated.matched_units) {
                    return None;
                }
                let user_after_match = input.user_after_match(start, associated.matched_units);
                let entry = state.entries.get(&source_id)?.clone();
                return Some(SoftLineageMatch {
                    entry,
                    via_tool_continuation: false,
                    user_after_match,
                });
            }
            if associated.status != "no_match" {
                return None;
            }
        }

        // 3. 末尾 Assistant 携带的已交付高熵 History Marker 锚点（应对客户端剥离旧 user
        //    上下文块且回复较短的场景）；要求全部 marker 唯一收敛且可见正文一致。
        let markers = input.last_assistant_markers()?;
        if !markers.has_suffix_after {
            return None;
        }
        let mut resolved_run: Option<String> = None;
        for reference in &markers.references {
            let mut matches = state
                .tail
                .marker_runs(reference, principal, now_ms)
                .into_iter()
                .filter(|(run, _)| state.entries.get(run).is_some_and(eligible));
            let (run, _) = matches.next()?;
            if matches.next().is_some() {
                return None;
            }
            match &resolved_run {
                Some(existing) if existing != &run => return None,
                None => resolved_run = Some(run),
                _ => {}
            }
        }
        let source_id = resolved_run?;
        let source_window = state.tail.window(&source_id)?;
        if source_window.delivered_visible_text_hash() != Some(markers.visible_text_hash) {
            return None;
        }
        let entry = state.entries.get(&source_id)?.clone();
        Some(SoftLineageMatch {
            entry,
            via_tool_continuation: false,
            user_after_match: markers.has_user_after,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use stravia_runtime_contract::protocol::ir::{ContentBlock, MessageContent, Role, ToolCall};

    fn text(role: Role, s: &str) -> AiItem {
        AiItem {
            role,
            content: MessageContent::Text(Arc::new(s.into())),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }
    }

    fn assistant_tool_call(id: &str, name: &str) -> AiItem {
        AiItem {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![ContentBlock::ToolUse {
                id: id.into(),
                name: name.into(),
                input: serde_json::json!({"path": "Cargo.toml"}),
                cache_control: None,
            }]),
            tool_calls: Some(vec![ToolCall {
                id: id.into(),
                name: name.into(),
                arguments: "{\"path\":\"Cargo.toml\"}".into(),
                format: Default::default(),
            }]),
            tool_call_id: None,
            meta: None,
        }
    }

    fn tool_result(id: &str, out: &str) -> AiItem {
        AiItem {
            role: Role::Tool,
            content: MessageContent::Text(Arc::new(out.into())),
            tool_calls: None,
            tool_call_id: Some(id.into()),
            meta: None,
        }
    }

    fn sample_entry(epoch: i64, ckpt: Option<String>) -> SoftLineageEntry {
        SoftLineageEntry {
            conversation_id: "conv-1".into(),
            conversation_created_at_ms: 1_000,
            virtual_window: Some(VirtualWindow {
                id: uuid::Uuid::from_u128(0x1001),
                index: 0,
            }),
            logical_turn: Some(LogicalTurn {
                id: uuid::Uuid::from_u128(0x2001),
                created_at_ms: 1_500,
            }),
            atomic_checkpoint_id: ckpt,
            history_epoch: epoch,
        }
    }

    #[test]
    fn soft_lineage_recovers_after_prefix_compaction_and_isolates_principal_and_epoch() {
        let index = SoftLineageIndex::default();
        let ckpt = stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
        let delivered_in = vec![
            text(
                Role::User,
                "Please inspect the whole repository structure in detail.",
            ),
            text(
                Role::Assistant,
                "Sure, I checked backend crates and found core, server, desktop, and vendor plugins.",
            ),
            text(
                Role::User,
                "Now explain the exact migration startup contract and lock behavior.",
            ),
        ];
        let delivered_out = vec![text(
            Role::Assistant,
            "Every schema migration updates both SQLite and PostgreSQL and exports docs/database/*.sql with dump-schema.",
        )];
        let window = SoftLineageIndex::capture_delivered(&delivered_in, &delivered_out).unwrap();
        index.insert_delivered(
            "principal-a",
            "gen-1".into(),
            window,
            sample_entry(1, Some(ckpt.clone())),
            10_000,
        );

        // Client compacts away early messages (strict prefix broken) and adds a new user turn.
        let compacted_next = vec![
            text(
                Role::User,
                "[Summary of earlier turns about repository crates]",
            ),
            text(
                Role::User,
                "Now explain the exact migration startup contract and lock behavior.",
            ),
            text(
                Role::Assistant,
                "Every schema migration updates both SQLite and PostgreSQL and exports docs/database/*.sql with dump-schema.",
            ),
            text(
                Role::User,
                "Great, now check how rollback handles fork_count.",
            ),
        ];
        let matched = index
            .match_request("principal-a", &compacted_next, 1, 12_000, true)
            .expect("compacted continuation must soft-match same principal & epoch");
        assert_eq!(matched.entry.conversation_id, "conv-1");
        assert_eq!(matched.entry.atomic_checkpoint_id, Some(ckpt));
        assert!(!matched.via_tool_continuation);
        assert!(matched.user_after_match);

        // Cross-principal must NEVER match.
        assert!(
            index
                .match_request("principal-b", &compacted_next, 1, 12_000, true)
                .is_none()
        );

        // Stale history_epoch must NEVER match.
        assert!(
            index
                .match_request("principal-a", &compacted_next, 2, 12_000, true)
                .is_none()
        );

        // Pure replay with no new suffix after matched delivered tail must NOT soft-match.
        let pure_replay = compacted_next[..compacted_next.len() - 1].to_vec();
        assert!(
            index
                .match_request("principal-a", &pure_replay, 1, 12_000, true)
                .is_none()
        );
    }

    #[test]
    fn soft_lineage_tool_continuation_tracks_trailing_user_presence() {
        let index = SoftLineageIndex::default();
        let ckpt = stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
        let delivered_in = vec![text(Role::User, "Read Cargo.toml for me.")];
        let delivered_out = vec![assistant_tool_call("call-abc-1", "read_file")];
        let window = SoftLineageIndex::capture_delivered(&delivered_in, &delivered_out).unwrap();
        index.insert_delivered(
            "principal-a",
            "gen-tool".into(),
            window,
            sample_entry(1, Some(ckpt.clone())),
            20_000,
        );

        // Tool result only after edited earlier prefix -> via_tool_continuation=true, user_after_match=false.
        let tool_only = vec![
            text(Role::User, "Compacted summary before tool call."),
            assistant_tool_call("call-abc-1", "read_file"),
            tool_result("call-abc-1", "[package]\nname = \"stravia-core\""),
        ];
        let m1 = index
            .match_request("principal-a", &tool_only, 1, 21_000, true)
            .expect("tool continuation must match");
        assert!(m1.via_tool_continuation);
        assert!(!m1.user_after_match);
        assert_eq!(m1.entry.atomic_checkpoint_id, Some(ckpt));

        // Tool result + trailing user turn -> user_after_match=true (admission starts new logical turn).
        let mut with_user = tool_only;
        with_user.push(text(Role::User, "Also check workspace members."));
        let m2 = index
            .match_request("principal-a", &with_user, 1, 22_000, true)
            .expect("tool continuation with trailing user must still recover lineage");
        assert!(m2.via_tool_continuation);
        assert!(m2.user_after_match);
    }

    #[test]
    fn soft_lineage_recovers_short_turn_via_delivered_history_marker_with_guards() {
        let index = SoftLineageIndex::default();
        let ckpt = stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
        let reference = "hbhhegswprvwdkzlnhfcvfczuegu";
        let delivered_in = vec![text(
            Role::User,
            "你好\n\n<studio_task_plan_context>\nCurrent turn context_id=\"ctx-1\"\n</studio_task_plan_context>",
        )];
        let delivered_out = vec![text(
            Role::Assistant,
            &format!("你好，有什么需要帮忙的？<!--sh:{reference}-->\n"),
        )];
        let window = SoftLineageIndex::capture_delivered(&delivered_in, &delivered_out).unwrap();
        index.insert_delivered(
            "principal-a",
            "gen-marker".into(),
            window,
            sample_entry(1, Some(ckpt.clone())),
            30_000,
        );

        let next = vec![
            text(Role::User, "你好"),
            text(
                Role::Assistant,
                &format!("你好，有什么需要帮忙的？<!--sh:{reference}-->"),
            ),
            text(Role::User, "hello\n\n<studio_task_plan_context>"),
        ];
        let matched = index
            .match_request("principal-a", &next, 1, 31_000, true)
            .expect("delivered marker must recover soft lineage");
        assert!(!matched.via_tool_continuation);
        assert!(matched.user_after_match);
        assert_eq!(matched.entry.atomic_checkpoint_id, Some(ckpt));

        // Tampered assistant text with copied marker must fail closed.
        let tampered = vec![
            text(Role::User, "你好"),
            text(
                Role::Assistant,
                &format!("完全无关的篡改正文<!--sh:{reference}-->"),
            ),
            text(Role::User, "hello"),
        ];
        assert!(
            index
                .match_request("principal-a", &tampered, 1, 31_000, true)
                .is_none()
        );

        // Principal, epoch, and pure-replay guards still hold.
        assert!(
            index
                .match_request("principal-b", &next, 1, 31_000, true)
                .is_none()
        );
        assert!(
            index
                .match_request("principal-a", &next, 2, 31_000, true)
                .is_none()
        );
        assert!(
            index
                .match_request("principal-a", &next[..2], 1, 31_000, true)
                .is_none()
        );
    }

    #[test]
    fn soft_lineage_evicts_oldest_entries_when_full_and_matches_recent_compacted_tail() {
        let index = SoftLineageIndex::default();
        let start_ms: i64 = 1_700_000_000_000;
        let heavy_payload = "h".repeat(420 * 1024);

        // 紧凑索引下，12 小时内写入 45 笔 420 KiB 重度长请求应全部留在 16 MiB 预算内，不再触发早期挤兑。
        for i in 0..45usize {
            let gen_id = format!("gen-heavy-{i}");
            let delivered_in = vec![text(
                Role::User,
                &format!("turn-{i}-payload-{heavy_payload}"),
            )];
            let delivered_out = vec![text(
                Role::Assistant,
                &format!("turn-{i}-reply-{}", "r".repeat(256)),
            )];
            let window =
                SoftLineageIndex::capture_delivered(&delivered_in, &delivered_out).unwrap();
            let now_ms = start_ms + (i as i64) * 60_000;
            index.insert_delivered(
                "principal-a",
                gen_id,
                window,
                sample_entry(
                    1,
                    Some(uuid::Uuid::from_u128(0x4000 + i as u128).to_string()),
                ),
                now_ms,
            );
        }
        assert!(index.has_run("gen-heavy-0"));
        assert!(index.has_run("gen-heavy-44"));

        // 继续写入数百笔满 500-unit 窗口，真正撑满 16 MiB 后，确认仍会淘汰最老条目而非静默丢弃新交付。
        let many_units_in: Vec<AiItem> = (0..499usize)
            .map(|k| text(Role::User, &format!("unit-padding-{k}")))
            .collect();
        let many_units_out = vec![text(Role::Assistant, "many-units-reply")];
        let many_units_template =
            SoftLineageIndex::capture_delivered(&many_units_in, &many_units_out).unwrap();
        for i in 0..400usize {
            let now_ms = start_ms + (60 + i as i64) * 60_000;
            index.insert_delivered(
                "principal-a",
                format!("gen-wide-{i}"),
                many_units_template.clone(),
                sample_entry(
                    1,
                    Some(uuid::Uuid::from_u128(0x5000 + i as u128).to_string()),
                ),
                now_ms,
            );
        }
        assert!(!index.has_run("gen-heavy-0"));
        assert!(index.has_run("gen-wide-399"));

        // 12 小时后（仍在 24h TTL 内）写入一笔满窗级长上下文轮次，随后客户端压缩前段历史保留热尾续接。
        let twelve_hours_later = start_ms + 12 * 60 * 60 * 1000;
        let ckpt_latest = uuid::Uuid::from_u128(0x9999).to_string();
        let retained_tail_user = text(
            Role::User,
            &format!(
                "Retained hot tail user context after compaction: {}",
                "u".repeat(26 * 1024)
            ),
        );
        let retained_tail_assistant = text(
            Role::Assistant,
            &format!(
                "Retained hot tail assistant reply after compaction: {}",
                "a".repeat(26 * 1024)
            ),
        );
        let latest_in = vec![
            text(
                Role::User,
                &format!(
                    "Early context that will be compacted away by the client: {}",
                    "e".repeat(380 * 1024)
                ),
            ),
            text(
                Role::Assistant,
                "Acknowledged early context before compaction.",
            ),
            retained_tail_user.clone(),
        ];
        let latest_out = vec![retained_tail_assistant.clone()];
        let latest_window = SoftLineageIndex::capture_delivered(&latest_in, &latest_out).unwrap();
        let mut latest_entry = sample_entry(1, Some(ckpt_latest.clone()));
        latest_entry.conversation_id = "conv-active".into();
        index.insert_delivered(
            "principal-a",
            "gen-latest".into(),
            latest_window,
            latest_entry,
            twelve_hours_later,
        );

        assert!(index.has_run("gen-latest"));

        let compacted_next = vec![
            text(Role::User, "[Compacted summary of earlier turns]"),
            retained_tail_user,
            retained_tail_assistant,
            text(Role::User, "Follow-up question after compaction."),
        ];
        let matched = index
            .match_request(
                "principal-a",
                &compacted_next,
                1,
                twelve_hours_later + 5_000,
                true,
            )
            .expect("compacted hot tail must soft-match recent delivered turn after eviction");
        assert_eq!(matched.entry.conversation_id, "conv-active");
        assert_eq!(matched.entry.atomic_checkpoint_id, Some(ckpt_latest));
        assert!(!matched.via_tool_continuation);
        assert!(matched.user_after_match);
    }
}
