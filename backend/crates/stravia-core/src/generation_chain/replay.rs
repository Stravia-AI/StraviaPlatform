//! 客户端有损回传上一轮回答时，核对它是否就是某个已提交节点的输出。
//!
//! 严格历史只认逐项一致的内容。这里仅额外容忍推理的丢失，用来决定会话身份与原子状态从
//! 哪个节点继承；历史图父节点、规范化摘要与严格匹配规则都不变。证据不全一律不采用。
use super::*;
use stravia_runtime_contract::protocol::ir::canonical::{
    history_item_values, history_unit_count, is_thinking_block,
};

/// 单次读取正文核对的子节点数。每轮都有损的长工具链都挂在同一个父节点下，但从长到短核对时，
/// 最近一轮在最前面，匹配之后整段历史不比它的输入长的节点都不必再读。
/// 核对不完就沿用严格父节点，只损失缓存。
const MAX_COMPARED: usize = 64;

/// 会话状态已改由更近的节点提供，历史图父节点不变。
#[derive(Clone)]
pub(super) struct ReplayedParent {
    /// 与严格父节点相同，仅会话身份与原子状态取自实际收到回答的节点。
    pub(super) parent: Arc<ActiveGenerationChain>,
    /// `request_delta` 中紧跟该节点输出的位置。
    pub(super) delta_start: usize,
}

/// 节点输入与本次历史严格一致；回答也对得上时还有它的结束位置。
pub(super) struct Replay {
    pub(super) output_end: Option<usize>,
}

pub(super) fn log_fallback(reason: &'static str) {
    tracing::debug!(
        event = "lossy_replay_fallback",
        reason,
        "using strict parent"
    );
}

/// 核对严格父节点的一个子节点，待提交与已提交的节点共用。`delivered` 是它的完整客户端历史，
/// `input_end` 之后是输出；`delta` 是本次请求中 `parent_items` 之后的部分。
pub(super) fn replay_of(
    delivered: &[FrozenItem],
    input_end: usize,
    parent_items: &[FrozenItem],
    delta: &[AiItem],
) -> Option<Replay> {
    let input = delivered.get(parent_items.len()..input_end)?;
    let start = input_boundary(input, delta)?;
    if !items_equal(&delivered[..parent_items.len()], parent_items) {
        return None;
    }
    // 占位项与空消息的规范化内容相同，输入看似一致也不能当作证明。
    let referenced = delivered
        .iter()
        .any(|item| item_reference_id(item).is_some());
    Some(Replay {
        output_end: replayed_output_end(&delivered[input_end..], delta, start)
            .filter(|_| !referenced),
    })
}

/// 节点输入在请求中的结束位置；输入必须严格一致，且只是请求的一部分，原样重发不算续聊。
fn input_boundary(input: &[FrozenItem], request: &[AiItem]) -> Option<usize> {
    let mut matcher = StreamingPrefixMatcher::new(request);
    // 匹配器遇到第一处差异就停，无关的历史不会被整段投影。
    for item in input {
        matcher.push(item);
    }
    matcher
        .boundary()
        .filter(|end| (1..request.len()).contains(end))
}

/// 从 `start` 起逐项核对节点输出，返回紧跟其后的位置。除推理外必须完整、按序一致，
/// 且其后还有新输入；多出来的模型输出说明回答被改写过。
fn replayed_output_end(output: &[FrozenItem], request: &[AiItem], start: usize) -> Option<usize> {
    let expected: Vec<_> = output.iter().flat_map(|item| visible_units(item)).collect();
    // 空消息的规范化单元不携带任何内容，不足以证明归属。
    let blank = history_item_values(&AiItem::output_text(""));
    if expected.iter().all(|unit| blank.contains(unit)) {
        return None;
    }
    let mut expected = expected.into_iter().peekable();
    let mut end = start;
    for item in &request[start..] {
        let units = visible_units(item);
        if expected.peek().is_none() && !units.is_empty() {
            if item.role == Role::Assistant {
                return None;
            }
            break;
        }
        for unit in units {
            if expected.next() != Some(unit) {
                return None;
            }
        }
        end += 1;
    }
    (expected.next().is_none()
        && end < request.len()
        && reasoning_is_retained(output, &request[start..end]))
    .then_some(end)
}

fn reasoning_blocks(item: &AiItem) -> impl Iterator<Item = &ContentBlock> {
    let blocks = match &item.content {
        MessageContent::Blocks(blocks) => blocks.as_slice(),
        MessageContent::Text(_) => &[],
    };
    blocks.iter().filter(|block| is_thinking_block(block))
}

/// 核对时要比较的规范化单元。只有助手项可以去掉推理；去掉后不带任何别的语义才整项略过，
/// 扩展字段、附件等仍要一致。
fn visible_units(item: &AiItem) -> Vec<serde_json::Value> {
    let MessageContent::Blocks(blocks) = &item.content else {
        return history_item_values(item);
    };
    if item.role != Role::Assistant || !blocks.iter().any(is_thinking_block) {
        return history_item_values(item);
    }
    let visible: Vec<_> = blocks
        .iter()
        .filter(|block| !is_thinking_block(block))
        .cloned()
        .collect();
    let only_reasoning = visible.is_empty();
    let units = history_item_values(&AiItem {
        role: item.role,
        content: MessageContent::Blocks(visible),
        tool_calls: item.tool_calls.clone(),
        tool_call_id: item.tool_call_id.clone(),
        meta: item.meta.clone(),
    });
    if only_reasoning && units == history_item_values(&AiItem::output_text("")) {
        return Vec::new();
    }
    units
}

/// 推理可以缺失、丢密文或改写摘要，但不能多出来，仍带着的密文也必须是这份输出自己的。
fn reasoning_is_retained(output: &[FrozenItem], replay: &[AiItem]) -> bool {
    fn cipher(block: &ContentBlock) -> Option<&str> {
        match block {
            ContentBlock::Thinking { signature, .. } => signature.as_deref(),
            ContentBlock::Reasoning {
                encrypted_content, ..
            } => encrypted_content.as_deref(),
            ContentBlock::RedactedThinking { data } => Some(data.as_str()),
            _ => None,
        }
        .filter(|cipher| !cipher.is_empty())
    }
    let mut delivered = output.iter().flat_map(|item| reasoning_blocks(item));
    replay
        .iter()
        .flat_map(reasoning_blocks)
        .all(|block| match cipher(block) {
            Some(kept) => delivered.any(|block| cipher(block) == Some(kept)),
            None => delivered.next().is_some(),
        })
}

impl ActiveGenerationChain {
    /// 节点自带可继承的会话身份；启用原子状态时还必须有它自己的 checkpoint。
    fn carries_conversation(&self, atomic: bool) -> bool {
        (self.parent_prompt_metadata.is_some() || self.parent_logical_turn.is_some())
            && (!atomic || self.parent_atomic_checkpoint_id.is_some())
    }
}

impl GenerationChain {
    /// 有损回传使严格匹配停在更早的父节点，但客户端实际收到的是它某个子节点的回答。
    /// 输入最长的子节点里恰好有一个的输出与回传一致时，会话状态改由它提供。
    pub(super) async fn replayed_parent(
        &self,
        write: &GenerationChainWrite,
        workspace: &mut DiscoveryWorkspace,
    ) -> Option<ReplayedParent> {
        self.prompt_admissions.as_ref()?;
        let atomic = self.atomic_state.is_some();
        let principal = &write.principal;
        let request = write.admission_input.as_ref();
        let parent = write.parent.as_ref();
        let parent_id = parent.parent_id.as_deref()?;
        let delta = write.request_delta.items.as_slice();
        // 普通续聊的差量只有新输入；其中夹着模型输出，才可能有更近的节点。
        if !delta
            .iter()
            .skip(1)
            .any(|item| item.role == Role::Assistant)
        {
            return None;
        }
        let fallback = |reason| {
            log_fallback(reason);
            None
        };
        if crate::router::parent_id_from_request(request).is_some() {
            return fallback("explicit_parent");
        }
        if stravia_protocol_codec::codec::compaction::native_compaction_requested(request)
            || request.items.iter().any(AiItem::is_compaction)
        {
            return fallback("compaction");
        }
        if store::request_has_item_references(request) {
            return fallback("item_reference");
        }
        if !parent.carries_conversation(atomic) {
            return fallback("strict_state_missing");
        }
        let controls = stravia_runtime_contract::protocol::ir::canonical::hash_hex(
            &stravia_runtime_contract::protocol::ir::canonical::history_request_controls_hash(
                &canonical_client_history_request(request),
            ),
        );
        self.pending_commits
            .wait_for_replayed_child(
                principal,
                parent_id,
                &parent.parent_client_items,
                &controls,
                delta,
            )
            .await;
        let unavailable = |_: &dyn std::fmt::Display| log_fallback("lookup_failed");
        // 多列一个：核对满上限后，凭它就能判断剩下的里还有没有可能更近的。
        let children = self
            .store
            .turn_chain
            .list_child_prefixes(
                principal,
                TurnNodeKind::Response,
                &TurnNodeId::new(parent_id),
                &controls,
                MAX_COMPARED + 1,
            )
            .await
            .inspect_err(|error| unavailable(error))
            .ok()?;

        let mut nearest = 0;
        let mut replayed = None;
        let mut ambiguous = false;
        for (compared, child) in children.iter().enumerate() {
            let total = child.item_count as usize;
            // 整段历史还没有已匹配的输入长，不可能更近；排在后面的和没列出的更不可能。
            if total <= nearest {
                break;
            }
            if compared == MAX_COMPARED {
                return fallback("comparison_limit");
            }
            let node = self
                .store
                .materialize_discovery_generation(principal, &child.node_id, workspace)
                .await
                .inspect_err(|error| unavailable(error))
                .ok()?;
            // 采用前以节点自身的内容为准。
            if node
                .client_history
                .as_ref()
                .is_none_or(|history| history.controls_fingerprint != controls)
            {
                continue;
            }
            let input_end = node
                .client_items
                .len()
                .saturating_sub(node.last_client_output_len);
            let Some(replay) = replay_of(
                &node.client_items,
                input_end,
                &parent.parent_client_items,
                delta,
            ) else {
                continue;
            };
            let output_units: usize = node.client_items[input_end..]
                .iter()
                .map(|item| history_unit_count(std::slice::from_ref(item.as_ref())))
                .sum();
            let Some(units) = total
                .checked_sub(output_units)
                .filter(|units| *units >= nearest)
            else {
                continue;
            };
            if units > nearest {
                (nearest, replayed, ambiguous) = (units, None, false);
            }
            if let Some(end) = replay.output_end {
                ambiguous |= replayed.replace((end, node)).is_some();
            }
        }
        if ambiguous {
            return fallback("ambiguous");
        }
        let Some((delta_start, node)) = replayed else {
            return fallback(if nearest == 0 {
                "no_matching_input"
            } else {
                "output_mismatch"
            });
        };
        let state = &node.effective_state;
        let parent = ActiveGenerationChain {
            parent_prompt_admission_id: state.prompt_admission_id.clone(),
            parent_prompt_metadata: state.prompt_metadata.clone(),
            parent_prompt_zero_proven: state.prompt_zero_proven(),
            parent_atomic_checkpoint_id: state.atomic_checkpoint_id.clone(),
            parent_virtual_window: state.virtual_window,
            parent_logical_turn: state.logical_turn,
            ..parent.clone()
        };
        if !parent.carries_conversation(atomic) {
            return fallback("child_state_missing");
        }
        Some(ReplayedParent {
            parent: Arc::new(parent),
            delta_start,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> AiItem {
        AiItem {
            role: Role::User,
            ..AiItem::output_text(text)
        }
    }

    fn assistant(blocks: Vec<ContentBlock>) -> AiItem {
        AiItem {
            content: MessageContent::Blocks(blocks),
            ..AiItem::output_text("")
        }
    }

    fn text(text: &str) -> ContentBlock {
        ContentBlock::Text {
            text: text.to_owned().into(),
            cache_control: None,
        }
    }

    fn call(id: &str) -> ContentBlock {
        ContentBlock::ToolUse {
            id: id.into(),
            name: "read".into(),
            input: serde_json::json!({}),
            cache_control: None,
        }
    }

    fn thinking(signature: Option<&str>) -> ContentBlock {
        ContentBlock::Thinking {
            thinking: "plan".into(),
            signature: signature.map(Into::into),
        }
    }

    fn replayed(output: AiItem, tail: Vec<AiItem>) -> bool {
        let delivered = freeze_items([user("question"), output]);
        let mut request = vec![user("question")];
        request.extend(tail);
        replay_of(&delivered, 1, &[], &request).is_some_and(|replay| replay.output_end.is_some())
    }

    #[test]
    fn input_boundary_ignores_item_grouping_but_not_content() {
        let input = freeze_items([
            user("question"),
            assistant(vec![text("reading")]),
            assistant(vec![call("a")]),
        ]);
        let grouped = |id: &str| {
            [
                user("question"),
                assistant(vec![text("reading"), call(id)]),
                user("next"),
            ]
        };
        assert_eq!(input_boundary(&input, &grouped("a")), Some(2));
        assert_eq!(input_boundary(&input, &grouped("b")), None);
        // 停在客户端某一项的中间，或之后没有新内容。
        assert_eq!(input_boundary(&input[..2], &grouped("a")), None);
        assert_eq!(input_boundary(&input, &grouped("a")[..2]), None);
        assert_eq!(input_boundary(&[], &grouped("a")), None);
    }

    #[test]
    fn answer_must_end_where_the_client_item_ends() {
        let output = || assistant(vec![thinking(Some("sig")), text("reading"), call("a")]);
        for (name, blocks, expected) in [
            ("without thinking", vec![text("reading"), call("a")], true),
            (
                "unsigned thinking",
                vec![thinking(None), text("reading"), call("a")],
                true,
            ),
            (
                "foreign signature",
                vec![thinking(Some("other")), text("reading"), call("a")],
                false,
            ),
            (
                "extra call in the same item",
                vec![text("reading"), call("a"), call("b")],
                false,
            ),
            ("cut short", vec![text("reading")], false),
        ] {
            assert_eq!(
                replayed(output(), vec![assistant(blocks), user("next")]),
                expected,
                "{name}"
            );
        }
    }

    #[test]
    fn non_assistant_thinking_is_never_omitted() {
        let mut item = assistant(vec![thinking(None)]);
        item.role = Role::User;
        assert_eq!(visible_units(&item), history_item_values(&item));
        assert!(!visible_units(&item).is_empty());
    }

    #[test]
    fn blank_answers_and_pure_replays_prove_nothing() {
        let blank = || assistant(vec![thinking(Some("sig")), text("")]);
        assert!(!replayed(
            blank(),
            vec![AiItem::output_text(""), user("next")]
        ));
        assert!(!replayed(blank(), vec![user("next")]));
        // 只有推理的回答同样没有可核对的内容。
        let reasoning = || assistant(vec![thinking(Some("sig"))]);
        assert!(!replayed(
            reasoning(),
            vec![assistant(vec![thinking(None)]), user("next")]
        ));
        // 没有新输入就不是续聊。
        assert!(!replayed(
            AiItem::output_text("done"),
            vec![AiItem::output_text("done")]
        ));
        assert!(replayed(
            AiItem::output_text("done"),
            vec![AiItem::output_text("done"), user("next")]
        ));
    }
}
