use super::*;
use crate::memory::json_retained_bytes;
use stravia_runtime_contract::protocol::ir::{
    AudioOutput, CacheParameters, CodeExecutionTool, CompactionControl, Continuation, CustomTool,
    GenerationConfig, ImageGenerationTool, NamespaceMember, NativeTool, ReasoningConfig,
    RequestParameters, ResponseFormat, SessionParameters, ToolChoice, ToolNamespace,
    ToolSearchTool, ToolSpec, UserLocation, WebSearchTool,
};
use stravia_runtime_contract::thinking::TargetThinkingControl;

pub(super) fn decode_response_node(
    node: stravia_runtime_contract::turn_chain::TurnNode,
) -> Result<(TurnNodeId, PersistedResponseNode<'static>), String> {
    if node.payload_version != RESPONSE_PAYLOAD_VERSION {
        return Err("unsupported generation payload version".into());
    }
    let persisted = serde_json::from_value::<PersistedResponseNode<'static>>(node.payload)
        .map_err(|_| "invalid generation payload".to_string())?;
    Ok((node.id, persisted))
}

fn apply_history_input(items: &mut Vec<FrozenItem>, replace: bool, input: Cow<'_, [FrozenItem]>) {
    if replace {
        *items = input.into_owned();
    } else {
        match input {
            Cow::Owned(input) => items.extend(input),
            Cow::Borrowed(input) => items.extend_from_slice(input),
        }
    }
}

fn borrowed_mutation<'a>(
    mutation: &'a Option<EffectiveHistoryMutation<'static>>,
) -> Option<(bool, Cow<'a, [FrozenItem]>)> {
    mutation.as_ref().map(|mutation| match mutation {
        EffectiveHistoryMutation::Append { items } => (false, items.as_shared()),
        EffectiveHistoryMutation::Replace { items } => (true, items.as_shared()),
    })
}

fn owned_mutation<'a>(
    mutation: Option<EffectiveHistoryMutation<'static>>,
) -> Option<(bool, Cow<'a, [FrozenItem]>)> {
    mutation.map(|mutation| match mutation {
        EffectiveHistoryMutation::Append { items } => (false, items.into_shared()),
        EffectiveHistoryMutation::Replace { items } => (true, items.into_shared()),
    })
}

/// Legacy nodes without a stored client output still need the projected
/// fallback; that cold path materializes one response at the boundary.
fn client_output_fallback(response: &FrozenResponse) -> Vec<FrozenItem> {
    freeze_items(generic_client_history_output(&response.to_owned_response()))
}

// Owned and borrowed folds select the same persisted client input and output.
pub(super) fn client_history_parts<'a>(
    persisted: &mut Cow<'a, PersistedResponseNode<'static>>,
) -> (bool, Cow<'a, [FrozenItem]>, Cow<'a, [FrozenItem]>) {
    let (mutation, fallback, output) = match persisted {
        Cow::Owned(node) => {
            let mutation = owned_mutation(node.client_history_mutation.take());
            let fallback = Cow::Owned(std::mem::take(&mut node.client_delta.messages).into_owned());
            let output = node
                .client_output
                .take()
                .map(Cow::Owned)
                .unwrap_or_else(|| Cow::Owned(client_output_fallback(&node.effective_output)));
            (mutation, fallback, output)
        }
        Cow::Borrowed(node) => {
            let node = *node;
            let output = node
                .client_output
                .as_ref()
                .map(|items| Cow::Borrowed(items.as_slice()))
                .unwrap_or_else(|| Cow::Owned(client_output_fallback(&node.effective_output)));
            (
                borrowed_mutation(&node.client_history_mutation),
                Cow::Borrowed(node.client_delta.messages.as_ref()),
                output,
            )
        }
    };
    let (replace, input) = mutation.unwrap_or((false, fallback));
    (replace, input, output)
}

fn fold_client_history_view(
    client_items: &mut Vec<FrozenItem>,
    persisted: &mut Cow<'_, PersistedResponseNode<'static>>,
) -> usize {
    let (replace, input, output) = client_history_parts(persisted);
    apply_history_input(client_items, replace, input);
    let input_end = client_items.len();
    apply_history_input(client_items, false, output);
    input_end
}

fn exact_legacy_items_equal<L: serde::Serialize, R: serde::Serialize>(
    left: &[L],
    right: &[R],
) -> bool {
    use sha2::{Digest, Sha256};
    struct HashWriter(Sha256);
    impl std::io::Write for HashWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    if left.len() != right.len() {
        return false;
    }
    let mut a = HashWriter(Sha256::new());
    let mut b = HashWriter(Sha256::new());
    serde_json::to_writer(&mut a, left).is_ok()
        && serde_json::to_writer(&mut b, right).is_ok()
        && a.0.finalize() == b.0.finalize()
}

async fn replay_legacy_boundary_source(
    chain: &GenerationChain,
    principal: &Principal,
    source: &AiRequest,
    preserved: &std::collections::HashSet<[u8; 32]>,
) -> Option<AiRequest> {
    let mut replay = source.clone();
    if crate::history_marker::request_needs_marker_resolution(&replay) {
        let markers = chain.history_markers.as_ref()?;
        crate::history_marker::resolve_request_markers(markers.as_ref(), principal, &mut replay)
            .await
            .ok()?;
    }
    stravia_protocol_codec::transform::prepare_thinking_replay(&mut replay, |_, block| {
        stravia_runtime_contract::thinking_provenance::protected_payload_digest(block)
            .is_some_and(|digest| preserved.contains(&digest))
    });
    Some(Arc::unwrap_or_clone(
        crate::history_marker::client_shaped_request(Arc::new(replay), source),
    ))
}

pub(super) fn request_with_items(
    config: EffectiveRequestConfig,
    items: Vec<AiItem>,
    current: &AiRequest,
) -> AiRequest {
    AiRequest {
        model: config.model,
        items,
        instructions: config.instructions,
        generation: config.generation,
        stream: current.stream.clone(),
        tools: config.tools,
        tool_choice: config.tool_choice,
        parallel_tool_calls: config.parallel_tool_calls,
        reasoning: config.reasoning,
        response_format: config.response_format,
        parameters: config.parameters,
        provider_options: current.provider_options.clone(),
        meta: current.meta.clone(),
    }
}

impl GenerationChain {
    /// Recover old checkpoint facts only from the admitted generation ancestry.
    /// Neither a matching admission ID nor an equal item count proves a gap:
    /// the original controls and prefix must match, and replay must reproduce
    /// the exact persisted effective input and a stable transformed prefix.
    pub(crate) async fn recover_legacy_history_boundaries(
        &self,
        principal: &Principal,
        parent_id: &str,
        current: &AiRequest,
        retained: &[HistoryBoundaryCandidate],
        mappings: &dyn stravia_credential_protection::store::MappingStore,
    ) -> Option<Vec<HistoryBoundaryCandidate>> {
        let chain = self
            .store
            .load_generation_chain(principal, &TurnNodeId::new(parent_id))
            .await
            .ok()?;
        let current_controls_hash =
            stravia_runtime_contract::protocol::ir::canonical::history_request_controls_hash(
                current,
            );
        let mut history = Vec::new();
        let mut recovered = retained.to_vec();
        for node in chain.nodes {
            let (id, mut node) = decode_response_node(node).ok()?;
            let persisted_config = node.effective_request.as_ref()?;
            let admission = node.effective_state.prompt_admission_id.as_deref();
            let source_history = recovered
                .iter()
                .any(|fact| admission == Some(fact.source_admission_id.as_str()))
                .then(|| history.clone());
            let (replace, input) = owned_mutation(node.effective_history_mutation.take())
                .unwrap_or_else(|| (false, Cow::Borrowed(node.client_delta.messages.as_ref())));
            apply_history_input(&mut history, replace, input);
            let input_end = history.len();
            for fact in &mut recovered {
                if admission != Some(fact.source_admission_id.as_str()) {
                    continue;
                }
                // 旧版 stage 保存已解析的 Target controls；仅完整指纹相同的当前
                // controls 才能还原原证明，不能把最终配置当作原始来源。
                let config = if current_controls_hash == fact.source_controls_hash {
                    EffectiveRequestConfig::from_request(current)
                } else {
                    persisted_config.clone()
                };
                let mut items = owned_items(source_history.as_ref()?);
                items.extend(owned_items(node.client_delta.messages.as_ref()));
                let original = request_with_items(config, items, current);
                if project_history_boundaries(&original, fact, &[]).is_none() {
                    if current.items.len() < input_end
                        || !exact_legacy_items_equal(&history, &current.items[..input_end])
                    {
                        continue;
                    }
                    let references = self.store.redaction_references(principal, &id).await.ok()?;
                    if references.is_empty() {
                        continue;
                    }
                    let snapshot = mappings.active(principal).await.ok()?;
                    if references.iter().any(|reference| {
                        snapshot
                            .iter()
                            .filter(|mapping| &mapping.reference == reference)
                            .count()
                            != 1
                    }) {
                        return None;
                    }
                    // Repair only proofs bound to the protected copy of this
                    // ancestor's exact persisted input, without rerunning hooks.
                    let mut protected = request_with_items(
                        persisted_config.clone(),
                        owned_items(&history),
                        current,
                    );
                    stravia_credential_protection::replay_request_redaction(
                        &mut protected,
                        &snapshot,
                        |mapping| references.contains(&mapping.reference),
                    )
                    .ok()?;
                    if project_history_boundaries(&protected, fact, &[]).is_none() {
                        continue;
                    }
                    *fact = fact
                        .at_projected_gap(current, usize::try_from(fact.source_item_gap).ok()?)?;
                    continue;
                }
                let preserved = history
                    .iter()
                    .flat_map(|item| match &item.content {
                        MessageContent::Blocks(blocks) => blocks.as_slice(),
                        _ => &[],
                    })
                    .filter_map(
                        stravia_runtime_contract::thinking_provenance::protected_payload_digest,
                    )
                    .collect::<std::collections::HashSet<_>>();
                let replay =
                    replay_legacy_boundary_source(self, principal, &original, &preserved).await?;
                if !exact_legacy_items_equal(&history, &replay.items)
                    || current.items.len() < input_end
                    || !exact_legacy_items_equal(&history, &current.items[..input_end])
                {
                    continue;
                }
                let gap = usize::try_from(fact.source_item_gap).ok()?;
                let mut prefix = original;
                prefix.items.truncate(gap);
                let prefix =
                    replay_legacy_boundary_source(self, principal, &prefix, &preserved).await?;
                if prefix.items.len() > replay.items.len()
                    || !exact_legacy_items_equal(&prefix.items, &replay.items[..prefix.items.len()])
                {
                    continue;
                }
                *fact = fact.at_projected_gap(current, prefix.items.len())?;
            }
            history.extend(node.effective_output.take_items());
            crate::model_turn::support::restore_response_history(
                &mut history,
                input_end,
                &id.to_string(),
                node.effective_output.vendor().ingress.get(
                    stravia_runtime_contract::protocol::ir::vendor_ext::CHAT_REASONING_FIELD_META,
                ),
            );
        }
        Some(recovered)
    }
}

pub(super) fn materialize_generation_nodes(
    nodes: Vec<stravia_runtime_contract::turn_chain::TurnNode>,
    expires_at: std::time::Instant,
    retention_days: u32,
) -> Result<MaterializedGeneration, String> {
    materialize_generation_nodes_inner(nodes, expires_at, retention_days, |_| {})
}

pub(super) fn materialize_generation_nodes_with_catalog(
    nodes: Vec<stravia_runtime_contract::turn_chain::TurnNode>,
    expires_at: std::time::Instant,
    retention_days: u32,
    ingress: Option<ProtocolId>,
) -> Result<(MaterializedGeneration, Result<Vec<FrozenItem>, String>), String> {
    let mut catalog = Ok(Vec::new());
    // 保留原有错误优先级：完整验证历史后再报告引用目录的协议投影错误。
    // 目录按 (materialized, ingress) 缓存；此处仅负责本次构建，缓存归调用方。
    let materialized =
        materialize_generation_nodes_inner(nodes, expires_at, retention_days, |node| {
            if let Ok(items) = catalog.as_mut()
                && let Err(error) = append_history_catalog_node(items, node, ingress)
            {
                catalog = Err(error);
            }
        })?;
    Ok((materialized, catalog))
}

fn materialize_generation_nodes_inner(
    nodes: Vec<stravia_runtime_contract::turn_chain::TurnNode>,
    expires_at: std::time::Instant,
    retention_days: u32,
    visit_node: impl FnMut(&PersistedResponseNode<'static>),
) -> Result<MaterializedGeneration, String> {
    materialize_generation_replay(
        nodes.into_iter().map(|node| {
            decode_response_node(node).map(|(id, node)| (Cow::Owned(id), Cow::Owned(node)))
        }),
        expires_at,
        retention_days,
        visit_node,
    )
}

fn materialize_generation_replay<'a>(
    nodes: impl IntoIterator<
        Item = Result<(Cow<'a, TurnNodeId>, Cow<'a, PersistedResponseNode<'static>>), String>,
    >,
    expires_at: std::time::Instant,
    retention_days: u32,
    mut visit_node: impl FnMut(&PersistedResponseNode<'static>),
) -> Result<MaterializedGeneration, String> {
    let mut root_id = None;
    let mut compaction_record_ids = Vec::new();
    let mut effective_items = Vec::new();
    let mut processed_input_items = 0;
    let mut client_items = Vec::new();
    let mut last_client_output_len = 0;
    let mut media_turn_messages = Vec::new();
    let mut node_client_lens: Vec<(String, usize)> = Vec::new();
    let mut last = None;
    for node in nodes {
        let (id, mut persisted) = node?;
        if root_id.is_none() {
            root_id = Some(id.to_string());
        }
        visit_node(&persisted);
        let (mutation, fallback) = match &mut persisted {
            Cow::Owned(node) => (
                owned_mutation(node.effective_history_mutation.take()),
                Cow::Borrowed(node.client_delta.messages.as_ref()),
            ),
            Cow::Borrowed(node) => (
                borrowed_mutation(&node.effective_history_mutation),
                Cow::Borrowed(node.client_delta.messages.as_ref()),
            ),
        };
        let (replace, input) = mutation.unwrap_or((false, fallback));
        apply_history_input(&mut effective_items, replace, input);
        match &mut persisted {
            Cow::Owned(node) => {
                compaction_record_ids.append(&mut node.compaction_record_ids);
                if !node.trusted_media_turn_ids.is_empty() {
                    media_turn_messages.push((
                        effective_items.len(),
                        std::mem::take(&mut node.trusted_media_turn_ids),
                    ));
                }
            }
            Cow::Borrowed(node) => {
                compaction_record_ids.extend_from_slice(&node.compaction_record_ids);
                if !node.trusted_media_turn_ids.is_empty() {
                    media_turn_messages
                        .push((effective_items.len(), node.trusted_media_turn_ids.clone()));
                }
            }
        }
        let input_end = fold_client_history_view(&mut client_items, &mut persisted);
        last_client_output_len = client_items.len().saturating_sub(input_end);
        node_client_lens.push((id.to_string(), client_items.len()));
        let output_start = effective_items.len();
        // 预热只保存输入；首次真实生成仍须执行这些输入的 Request Hook。
        if persisted.effective_state.target_namespace == RESPONSES_WARMUP_NAMESPACE {
            if replace {
                processed_input_items = 0;
            }
        } else {
            // 已执行的输入可直接复用；最后一个模型响应尚未经过下一轮 Request Hook。
            processed_input_items = output_start;
        }
        match &mut persisted {
            Cow::Owned(node) => effective_items.extend(node.effective_output.take_items()),
            Cow::Borrowed(node) => {
                effective_items.extend(node.effective_output.items().iter().cloned());
            }
        }
        crate::model_turn::support::restore_response_history(
            &mut effective_items,
            output_start,
            &id.to_string(),
            persisted
                .effective_output
                .vendor()
                .ingress
                .get(stravia_runtime_contract::protocol::ir::vendor_ext::CHAT_REASONING_FIELD_META),
        );
        last = Some(persisted);
    }
    let root_id = root_id.ok_or_else(|| "generation chain was empty".to_string())?;
    let last = last.expect("a nonempty chain has a final node");
    let head_client_len = client_items.len();
    let ancestor_count = node_client_lens.len().saturating_sub(1);
    let shorter_ancestor_ids = node_client_lens
        .into_iter()
        .take(ancestor_count)
        .filter_map(|(id, len)| (len < head_client_len).then_some(id))
        .collect();
    // 客户端投影可能已将 developer 提取为指令，但执行历史仍保留该消息。
    // 执行指令缺省不代表缺失；回退到客户端指令会把同一提示恢复两次。
    let (
        mut client_history,
        effective_request,
        effective_system,
        upstream_response_id,
        effective_state,
    ) = match last {
        Cow::Owned(node) => (
            node.client_history,
            node.effective_request,
            node.effective_system,
            node.upstream_response_id,
            node.effective_state,
        ),
        Cow::Borrowed(node) => (
            node.client_history.clone(),
            node.effective_request.clone(),
            node.effective_system.clone(),
            node.upstream_response_id.clone(),
            node.effective_state.clone(),
        ),
    };
    compaction_record_ids.sort();
    compaction_record_ids.dedup();
    // Retained client history determines local discovery identity, not the
    // upstream proof: that proof may describe a reversible-redaction view.
    let mut client_item_units = 0usize;
    if let Some(history) = client_history.as_mut() {
        let (context, units) = history_context_hash_with_count(&client_items);
        client_item_units = units;
        history.context_fingerprint =
            stravia_runtime_contract::protocol::ir::canonical::hash_hex(&context);
        history.context_messages = client_items.len();
    }
    Ok(MaterializedGeneration {
        root_id,
        compaction_record_ids,
        effective_items: Arc::new(effective_items),
        processed_input_items,
        client_items: Arc::new(client_items),
        window_bytes: Default::default(),
        client_item_units,
        last_client_output_len,
        shorter_ancestor_ids,
        effective_request: effective_request.map(Arc::new),
        memo: Default::default(),
        client_ranges: None,
        effective_system,
        upstream_response_id,
        effective_state,
        media_turn_messages,
        client_history,
        payload_version: RESPONSE_PAYLOAD_VERSION,
        expires_at,
        retention_days,
    })
}

fn replay_prune_boundaries(descriptors: &[&serde_json::Value]) -> (usize, usize) {
    let has_trusted_media = descriptors.iter().any(|data| {
        data.get("trusted_media_turn_ids")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|items| !items.is_empty())
    });
    let eff_keep_from = if has_trusted_media {
        0
    } else {
        descriptors
            .iter()
            .rposition(|data| {
                data.pointer("/effective_history_mutation/type")
                    .and_then(serde_json::Value::as_str)
                    == Some("replace")
            })
            .unwrap_or(0)
    };
    let client_keep_from = descriptors
        .iter()
        .rposition(|data| {
            data.pointer("/client_history_mutation/type")
                .and_then(serde_json::Value::as_str)
                == Some("replace")
        })
        .unwrap_or(0);
    (eff_keep_from, client_keep_from)
}

#[derive(Clone, Copy)]
struct ReplayNodeSlotMask {
    keep_eff_mutation: bool,
    keep_eff_output: bool,
    keep_client_mutation: bool,
    keep_client_output: bool,
    keep_client_delta_messages: bool,
    keep_head_config: bool,
}

/// 完整物化的链级槽位裁剪计划：
/// - 跳过最后一次 `effective_history_mutation = replace` 之前所有会被清空的 `effective_*` 正文槽
///   （若链中存在 `trusted_media_turn_ids` 则保守不裁剪，保证媒体消息偏移精确）；
/// - 跳过最后一次 `client_history_mutation = replace` 之前所有会被清空的 `client_*` 正文槽；
/// - 跳过所有非头节点的 `effective_request` / `effective_system`，以及全链从未被物化读取的
///   `client_delta/tools|instructions|system`。
pub(super) fn generation_replay_slot_plan(
    descriptors: &[&serde_json::Value],
) -> crate::turn_chain::content::ChainSlotFilter {
    let (eff_keep_from, client_keep_from) = replay_prune_boundaries(descriptors);
    let last_idx = descriptors.len().saturating_sub(1);
    let masks: Vec<ReplayNodeSlotMask> = descriptors
        .iter()
        .enumerate()
        .map(|(index, data)| {
            let keep_eff = index >= eff_keep_from;
            let keep_client = index >= client_keep_from;
            let has_eff_mutation = data
                .get("effective_history_mutation")
                .is_some_and(|value| !value.is_null());
            let has_client_mutation = data
                .get("client_history_mutation")
                .is_some_and(|value| !value.is_null());
            let has_client_output = data
                .get("client_output")
                .is_some_and(|value| !value.is_null());
            ReplayNodeSlotMask {
                keep_eff_mutation: keep_eff && has_eff_mutation,
                keep_eff_output: keep_eff || (keep_client && !has_client_output),
                keep_client_mutation: keep_client && has_client_mutation,
                keep_client_output: keep_client && has_client_output,
                keep_client_delta_messages: (keep_eff && !has_eff_mutation)
                    || (keep_client && !has_client_mutation),
                keep_head_config: index == last_idx,
            }
        })
        .collect();
    Box::new(move |index, slot| {
        let Some(mask) = masks.get(index) else {
            return true;
        };
        let path = slot.pointer.as_str();
        if mask.keep_eff_mutation
            && (path == "/effective_history_mutation"
                || path.starts_with("/effective_history_mutation/"))
        {
            return true;
        }
        if mask.keep_eff_output
            && (path == "/effective_output" || path.starts_with("/effective_output/"))
        {
            return true;
        }
        if mask.keep_client_mutation
            && (path == "/client_history_mutation" || path.starts_with("/client_history_mutation/"))
        {
            return true;
        }
        if mask.keep_client_output
            && (path == "/client_output" || path.starts_with("/client_output/"))
        {
            return true;
        }
        if mask.keep_client_delta_messages
            && (path == "/client_delta/messages" || path.starts_with("/client_delta/messages/"))
        {
            return true;
        }
        if mask.keep_head_config
            && (path == "/effective_request"
                || path.starts_with("/effective_request/")
                || path == "/effective_system"
                || path.starts_with("/effective_system/"))
        {
            return true;
        }
        false
    })
}

fn take_non_null(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Option<serde_json::Value> {
    obj.remove(key).filter(|value| !value.is_null())
}

/// 对经 `generation_replay_slot_plan` 裁剪恢复的祖先链执行等价物化：
/// 直接从 `Value::Object` 零拷贝移出最后一次 `Replace` 之后实际参与状态折叠的字段，
/// 避免反序列化或重建已被覆盖的祖先大载荷。
pub(super) fn materialize_replay_nodes(
    nodes: Vec<stravia_runtime_contract::turn_chain::TurnNode>,
    parent: Option<&MaterializedGeneration>,
    expires_at: std::time::Instant,
    retention_days: u32,
) -> Result<MaterializedGeneration, String> {
    if nodes.is_empty() {
        return Err("generation chain was empty".to_string());
    }
    let payload_refs: Vec<&serde_json::Value> = nodes.iter().map(|node| &node.payload).collect();
    let (eff_keep_from, client_keep_from) = replay_prune_boundaries(&payload_refs);
    let last_idx = nodes.len() - 1;

    struct ReplayedHeadMetadata {
        client_history: Option<ClientHistoryState>,
        effective_request: Option<Arc<EffectiveRequestConfig>>,
        effective_system: Option<String>,
        upstream_response_id: Option<String>,
        effective_state: GenerationChainState,
    }

    // 命中时 SQL 只交付头节点；两个视图独立 Replace，不能沿用被替换视图的指纹或窗口。
    debug_assert!(parent.is_none() || nodes.len() == 1);
    let root_id = parent.map_or_else(|| nodes[0].id.to_string(), |p| p.root_id.clone());
    let mut compaction_record_ids = parent
        .map(|p| p.compaction_record_ids.clone())
        .unwrap_or_default();
    let mut effective_items = Vec::new();
    let mut processed_input_items = parent.map_or(0, |p| p.processed_input_items);
    let mut client_items = Vec::new();
    let mut last_client_output_len = 0;
    let mut media_turn_messages = parent
        .map(|p| p.media_turn_messages.clone())
        .unwrap_or_default();
    let mut client_prefix = None;
    let mut inherited_effective = false;
    let mut shorter_ancestor_ids = Vec::new();
    let mut node_client_lens: Vec<(String, usize)> = Vec::new();
    let mut client_ranges = match parent {
        Some(parent) => parent.client_ranges.clone(),
        None if client_keep_from == 0 => Some(Vec::new()),
        None => None,
    };
    let mut last_head: Option<ReplayedHeadMetadata> = None;

    for (index, node) in nodes.into_iter().enumerate() {
        if node.payload_version != RESPONSE_PAYLOAD_VERSION {
            return Err("unsupported generation payload version".into());
        }
        let id = node.id;
        let serde_json::Value::Object(mut obj) = node.payload else {
            return Err("invalid generation payload".to_string());
        };

        if let Some(records) = take_non_null(&mut obj, "compaction_record_ids") {
            let mut records = serde_json::from_value::<Vec<String>>(records)
                .map_err(|_| "invalid generation payload".to_string())?;
            compaction_record_ids.append(&mut records);
        }

        let keep_eff = index >= eff_keep_from;
        let keep_client = index >= client_keep_from;

        let mut eff_mutation_raw = if keep_eff {
            take_non_null(&mut obj, "effective_history_mutation")
        } else {
            None
        };
        let mut client_mutation_raw = if keep_client {
            take_non_null(&mut obj, "client_history_mutation")
        } else {
            None
        };
        let mut client_output_raw = if keep_client {
            take_non_null(&mut obj, "client_output")
        } else {
            None
        };

        let need_eff_delta = keep_eff && eff_mutation_raw.is_none();
        let need_client_delta = keep_client && client_mutation_raw.is_none();
        let mut delta_messages_cache = None;
        let mut share_input = false;
        if need_eff_delta || need_client_delta {
            let messages = take_non_null(&mut obj, "client_delta")
                .and_then(|mut value| value.get_mut("messages").map(serde_json::Value::take))
                .ok_or_else(|| "invalid generation payload".to_string())?;
            // 只共享完整 JSON 相同的输入。规范历史相等不足以证明元数据也相同。
            share_input = eff_mutation_raw.as_ref().and_then(|m| m.get("items")) == Some(&messages);
            if !share_input {
                delta_messages_cache = Some(
                    serde_json::from_value::<Vec<FrozenItem>>(messages)
                        .map_err(|_| "invalid generation payload".to_string())?,
                );
            }
        }

        let mut effective_output_cache: Option<FrozenResponse> = None;
        let need_client_output_fallback = keep_client && client_output_raw.is_none();
        if keep_eff || need_client_output_fallback {
            let raw = take_non_null(&mut obj, "effective_output")
                .ok_or_else(|| "invalid generation payload".to_string())?;
            effective_output_cache = Some(
                serde_json::from_value::<FrozenResponse>(raw)
                    .map_err(|_| "invalid generation payload".to_string())?,
            );
        }

        let effective_state_raw = obj
            .remove("effective_state")
            .ok_or_else(|| "invalid generation payload".to_string())?;
        let effective_state = if keep_eff || index == last_idx {
            Some(
                serde_json::from_value::<GenerationChainState>(effective_state_raw)
                    .map_err(|_| "invalid generation payload".to_string())?,
            )
        } else {
            None
        };

        if keep_eff {
            let (replace, input) = match eff_mutation_raw.take() {
                Some(raw) => {
                    let mutation = serde_json::from_value::<EffectiveHistoryMutation<'static>>(raw)
                        .map_err(|_| "invalid generation payload".to_string())?;
                    let (replace, input) = owned_mutation(Some(mutation)).expect("some mutation");
                    if share_input {
                        delta_messages_cache = Some(input.to_vec());
                    }
                    (replace, input)
                }
                None => {
                    let messages = if need_client_delta {
                        Cow::Borrowed(delta_messages_cache.as_deref().expect("cached delta"))
                    } else {
                        Cow::Owned(delta_messages_cache.take().expect("cached delta"))
                    };
                    (false, messages)
                }
            };
            if let Some(parent) = parent.filter(|_| !replace) {
                effective_items.reserve(
                    parent.effective_items.len()
                        + input.len()
                        + effective_output_cache
                            .as_ref()
                            .expect("effective output")
                            .items()
                            .len(),
                );
                inherited_effective = true;
                effective_items.extend_from_slice(&parent.effective_items);
            }
            apply_history_input(&mut effective_items, replace, input);
            if let Some(raw_media) = take_non_null(&mut obj, "trusted_media_turn_ids") {
                let media_ids = serde_json::from_value::<Vec<String>>(raw_media)
                    .map_err(|_| "invalid generation payload".to_string())?;
                if !media_ids.is_empty() {
                    media_turn_messages.push((effective_items.len(), media_ids));
                }
            }
            let output_start = effective_items.len();
            if effective_state
                .as_ref()
                .expect("effective state")
                .target_namespace
                == RESPONSES_WARMUP_NAMESPACE
            {
                if replace {
                    processed_input_items = 0;
                }
            } else {
                processed_input_items = output_start;
            }
            if need_client_output_fallback {
                let output = effective_output_cache.as_ref().expect("effective output");
                effective_items.extend(output.items().iter().cloned());
                crate::model_turn::support::restore_response_history(
                    &mut effective_items,
                    output_start,
                    &id.to_string(),
                    output.vendor().ingress.get(
                        stravia_runtime_contract::protocol::ir::vendor_ext::CHAT_REASONING_FIELD_META,
                    ),
                );
            } else {
                let mut output = effective_output_cache.take().expect("effective output");
                let reasoning_field = output
                    .vendor()
                    .ingress
                    .get(
                        stravia_runtime_contract::protocol::ir::vendor_ext::CHAT_REASONING_FIELD_META,
                    )
                    .cloned();
                effective_items.extend(output.take_items());
                crate::model_turn::support::restore_response_history(
                    &mut effective_items,
                    output_start,
                    &id.to_string(),
                    reasoning_field.as_ref(),
                );
            }
        }

        if keep_client {
            let (replace, input) = match client_mutation_raw.take() {
                Some(raw) => {
                    let mutation = serde_json::from_value::<EffectiveHistoryMutation<'static>>(raw)
                        .map_err(|_| "invalid generation payload".to_string())?;
                    owned_mutation(Some(mutation)).expect("some mutation")
                }
                None => (
                    false,
                    Cow::Owned(delta_messages_cache.take().expect("cached delta")),
                ),
            };
            let output = match client_output_raw.take() {
                Some(raw) => serde_json::from_value::<Vec<FrozenItem>>(raw)
                    .map_err(|_| "invalid generation payload".to_string())?,
                None => {
                    let effective = effective_output_cache.as_ref().expect("effective output");
                    client_output_fallback(effective)
                }
            };
            if let Some(parent) = parent.filter(|_| !replace) {
                client_items.reserve(parent.client_items.len() + input.len() + output.len());
                client_items.extend_from_slice(&parent.client_items);
                // 只沿用本地物化时从实际消息重算的摘要，不信任节点中上游写入的摘要。
                client_prefix = parent
                    .client_context()
                    .map(|(hash, units)| (parent.client_items.len(), hash, units));
                // 等长祖先不能排除冲突；未被父节点证明严格更短的仍由压缩匹配器检查。
                shorter_ancestor_ids.reserve(parent.shorter_ancestor_ids.len() + 1);
                shorter_ancestor_ids.extend_from_slice(&parent.shorter_ancestor_ids);
                if !input.is_empty() || !output.is_empty() {
                    shorter_ancestor_ids.push(node.parent_id.expect("cached parent").to_string());
                }
            }
            apply_history_input(&mut client_items, replace, input);
            last_client_output_len = output.len();
            apply_history_input(&mut client_items, false, Cow::Owned(output));
            if replace && (parent.is_some() || index > 0) {
                client_ranges = None;
            }
            if let Some(ranges) = &mut client_ranges {
                ranges.push((
                    id.to_string(),
                    client_items.len() - last_client_output_len,
                    client_items.len(),
                ));
            }
            if index != last_idx {
                node_client_lens.push((id.to_string(), client_items.len()));
            }
        }

        if index == last_idx {
            let client_history = match take_non_null(&mut obj, "client_history") {
                Some(raw) => Some(
                    serde_json::from_value::<ClientHistoryState>(raw)
                        .map_err(|_| "invalid generation payload".to_string())?,
                ),
                None => None,
            };
            let effective_request = match take_non_null(&mut obj, "effective_request") {
                Some(raw) => {
                    let previous = parent.and_then(|p| p.effective_request.as_ref());
                    if let Some(config) = previous
                        && serde_json::to_value(config).is_ok_and(|old| old == raw)
                    {
                        Some(Arc::clone(config))
                    } else {
                        Some(Arc::new(
                            serde_json::from_value::<EffectiveRequestConfig>(raw)
                                .map_err(|_| "invalid generation payload".to_string())?,
                        ))
                    }
                }
                None => None,
            };
            let effective_system = match take_non_null(&mut obj, "effective_system") {
                Some(raw) => Some(
                    serde_json::from_value::<String>(raw)
                        .map_err(|_| "invalid generation payload".to_string())?,
                ),
                None => None,
            };
            let upstream_response_id = match take_non_null(&mut obj, "upstream_response_id") {
                Some(raw) => Some(
                    serde_json::from_value::<String>(raw)
                        .map_err(|_| "invalid generation payload".to_string())?,
                ),
                None => None,
            };
            last_head = Some(ReplayedHeadMetadata {
                client_history,
                effective_request,
                effective_system,
                upstream_response_id,
                effective_state: effective_state.expect("head effective state"),
            });
        }
    }

    let ReplayedHeadMetadata {
        mut client_history,
        effective_request,
        effective_system,
        upstream_response_id,
        effective_state,
    } = last_head.expect("a nonempty chain has a final node");
    let head_client_len = client_items.len();
    shorter_ancestor_ids.extend(
        node_client_lens
            .into_iter()
            .filter_map(|(id, len)| (len < head_client_len).then_some(id)),
    );
    compaction_record_ids.sort();
    compaction_record_ids.dedup();
    let mut client_item_units = 0usize;
    if let Some(history) = client_history.as_mut() {
        let (context, units) = history_context_hash_from_prefix(&client_items, client_prefix);
        client_item_units = units;
        history.context_fingerprint =
            stravia_runtime_contract::protocol::ir::canonical::hash_hex(&context);
        history.context_messages = client_items.len();
    }
    // 两边均 Append 时，新解码的句柄只可能在本次增量之间共享，不与父窗口重叠。
    // 任一视图 Replace、冷读或父项没有本地记账时，准入再按完整窗口去重。
    let window_bytes = std::sync::OnceLock::new();
    if inherited_effective
        && client_prefix.is_some()
        && let Some(parent) = parent
        && let Some(bytes) = parent.window_bytes.get()
    {
        window_bytes.get_or_init(|| {
            bytes.saturating_add(window_item_bytes(&[
                &effective_items[parent.effective_items.len()..],
                &client_items[parent.client_items.len()..],
            ]))
        });
    }
    Ok(MaterializedGeneration {
        root_id,
        compaction_record_ids,
        effective_items: Arc::new(effective_items),
        processed_input_items,
        client_items: Arc::new(client_items),
        window_bytes,
        client_item_units,
        last_client_output_len,
        memo: Default::default(),
        client_ranges,
        shorter_ancestor_ids,
        effective_request,
        effective_system,
        upstream_response_id,
        effective_state,
        media_turn_messages,
        client_history,
        payload_version: RESPONSE_PAYLOAD_VERSION,
        expires_at,
        retention_days,
    })
}

pub(super) fn materialize_discovery_nodes(
    nodes: &[Arc<DecodedDiscoveryNode>],
    expires_at: std::time::Instant,
    retention_days: u32,
) -> Result<MaterializedGeneration, String> {
    materialize_generation_replay(
        nodes
            .iter()
            .map(|node| Ok((Cow::Borrowed(&node.id), Cow::Borrowed(&node.persisted)))),
        expires_at,
        retention_days,
        |_| {},
    )
}

#[derive(Clone, Copy)]
struct RebuiltClientContext {
    hash: [u8; 32],
    units: u32,
}

pub(crate) struct PrefixRebuild {
    contexts: HashMap<TurnNodeId, RebuiltClientContext>,
    empty: RebuiltClientContext,
}

impl Default for PrefixRebuild {
    fn default() -> Self {
        Self {
            contexts: HashMap::new(),
            empty: RebuiltClientContext {
                hash: stravia_runtime_contract::protocol::ir::canonical::history_context_hash(&[]),
                units: 0,
            },
        }
    }
}

/// 前缀重建只读取客户端输入/输出增量与历史元数据，跳过 system / tools / effective_request
/// 等大槽位；历史节点缺失 client_output 时再回退恢复 effective_output。
pub(super) fn prefix_rebuild_slot_filter(
    data: &serde_json::Value,
    slot: &crate::content_store::Slot,
) -> bool {
    let path = slot.pointer.as_str();
    let has_mutation = data
        .get("client_history_mutation")
        .is_some_and(|value| !value.is_null());
    if has_mutation {
        if path == "/client_history_mutation" || path.starts_with("/client_history_mutation/") {
            return true;
        }
    } else if path == "/client_delta/messages" || path.starts_with("/client_delta/messages/") {
        return true;
    }
    let has_client_output = data
        .get("client_output")
        .is_some_and(|value| !value.is_null());
    if has_client_output {
        path == "/client_output" || path.starts_with("/client_output/")
    } else {
        path == "/effective_output" || path.starts_with("/effective_output/")
    }
}

#[derive(Deserialize)]
struct PrefixRebuildPayload {
    #[serde(default)]
    client_delta: Option<serde_json::Value>,
    #[serde(default)]
    client_output: Option<Vec<FrozenItem>>,
    #[serde(default)]
    client_history_mutation: Option<EffectiveHistoryMutation<'static>>,
    #[serde(default)]
    effective_output: Option<serde_json::Value>,
    #[serde(default)]
    client_history: Option<ClientHistoryState>,
}

impl PrefixRebuild {
    pub(crate) fn decode(
        &mut self,
        node: stravia_runtime_contract::turn_chain::TurnNode,
        completed_at: Option<i64>,
    ) -> Result<Option<ReusablePrefixMetadata>, String> {
        let mut context = match node.parent_id.as_ref() {
            Some(parent) => *self
                .contexts
                .get(parent)
                .ok_or_else(|| "generation parent was not rebuilt".to_string())?,
            None => self.empty,
        };
        if node.payload_version != RESPONSE_PAYLOAD_VERSION {
            return Err("unsupported generation payload version".into());
        }
        let id = node.id;
        let mut persisted = serde_json::from_value::<PrefixRebuildPayload>(node.payload)
            .map_err(|_| "invalid generation payload".to_string())?;
        let (replace, input) = match owned_mutation(persisted.client_history_mutation.take()) {
            Some(mutation) => mutation,
            None => {
                let messages = persisted
                    .client_delta
                    .and_then(|mut delta| delta.get_mut("messages").map(serde_json::Value::take))
                    .ok_or_else(|| "invalid generation payload".to_string())?;
                let messages = serde_json::from_value::<Vec<FrozenItem>>(messages)
                    .map_err(|_| "invalid generation payload".to_string())?;
                (false, Cow::Owned(messages))
            }
        };
        if replace {
            context = self.empty;
        }
        let output = match persisted.client_output.take() {
            Some(items) => items,
            None => {
                let effective = persisted
                    .effective_output
                    .ok_or_else(|| "invalid generation payload".to_string())?;
                let effective = serde_json::from_value::<FrozenResponse>(effective)
                    .map_err(|_| "invalid generation payload".to_string())?;
                client_output_fallback(&effective)
            }
        };
        // 只折叠此节点的客户端增量；分支复制固定大小的父摘要，不物化或保留祖先正文。
        for item in input.iter().chain(&output) {
            let (hash, units) =
                stravia_runtime_contract::protocol::ir::canonical::append_history_context_hash_with_count(
                    &context.hash, item,
                );
            context.units = context
                .units
                .checked_add(u32::try_from(units).map_err(|error| error.to_string())?)
                .ok_or_else(|| "generation history exceeds prefix item count".to_string())?;
            context.hash = hash;
        }
        self.contexts.insert(id, context);
        let (Some(mut history), Some(completed_at)) = (persisted.client_history, completed_at)
        else {
            return Ok(None);
        };
        history.context_fingerprint =
            stravia_runtime_contract::protocol::ir::canonical::hash_hex(&context.hash);
        Ok(Some(ReusablePrefixMetadata {
            namespace: history.reusable_namespace(),
            fingerprint: history
                .session_fingerprint
                .clone()
                .unwrap_or_else(|| history.context_fingerprint.clone()),
            item_count: context.units,
            completed_at,
            projection: Some(history.reusable_projection()),
        }))
    }
}

/// Logical size retained by shared history windows: one handle slot per item
/// plus each distinct item allocation, deduplicated across the windows of the
/// same cache entry. Bodies are shared, so they are counted once per identity
/// instead of once per reference. This is a cache admission estimate, neither
/// a serialized byte count nor an allocator/RSS measurement.
pub(super) fn shared_window_bytes(windows: &[&[FrozenItem]]) -> usize {
    window_item_bytes(windows).saturating_add(
        windows
            .len()
            .saturating_mul(std::mem::size_of::<Vec<FrozenItem>>()),
    )
}

fn window_item_bytes(windows: &[&[FrozenItem]]) -> usize {
    let mut seen = std::collections::HashSet::new();
    let mut bytes = 0usize;
    for window in windows {
        bytes = bytes.saturating_add(std::mem::size_of_val(*window));
        for item in *window {
            if seen.insert(item.allocation()) {
                bytes = bytes
                    .saturating_add(item_retained_bytes(item.as_ref()))
                    .saturating_add(
                        std::mem::size_of::<FrozenData>() - std::mem::size_of::<AiItem>(),
                    );
            }
        }
    }
    bytes
}

fn item_retained_bytes(item: &AiItem) -> usize {
    let mut bytes = std::mem::size_of::<AiItem>()
        .saturating_add(2 * std::mem::size_of::<usize>())
        .saturating_add(content_retained_bytes(&item.content))
        .saturating_add(item.tool_call_id.as_ref().map_or(0, |id| id.as_str().len()));
    if let Some(calls) = item.tool_calls.as_ref() {
        bytes = bytes
            .saturating_add(std::mem::size_of_val(calls.as_slice()))
            .saturating_add(
                calls
                    .iter()
                    .map(|call| call.id.as_str().len() + call.name.len() + call.arguments.len())
                    .sum::<usize>(),
            );
    }
    if let Some(meta) = item.meta.as_ref() {
        bytes = bytes.saturating_add(metadata_retained_bytes(meta.as_ref()));
    }
    bytes
}

/// Metadata weight includes the JSON actually retained by extensions/opaque
/// values, so a large `reasoning_content` or unknown extension affects cache
/// admission instead of looking like a fixed-size box.
fn metadata_retained_bytes(meta: &stravia_runtime_contract::protocol::ir::AiItemMetadata) -> usize {
    let fixed = std::mem::size_of_val(meta);
    let Some(extensions) = meta.object_extensions() else {
        return fixed.saturating_add(meta.opaque_value().map_or(0, json_retained_bytes));
    };
    let mut bytes = fixed
        .saturating_add(meta.id().map_or(0, |id| id.as_str().len()))
        .saturating_add(
            meta.reference()
                .map_or(0, |reference| reference.as_str().len()),
        )
        .saturating_add(crate::memory::json_object_heap_bytes(extensions.iter()));
    for (key, value) in meta.internal().iter_values() {
        bytes = bytes
            .saturating_add(key.len())
            .saturating_add(json_retained_bytes(value));
    }
    if let Some(native) = meta.protocol_native() {
        bytes = bytes.saturating_add(crate::memory::json_object_heap_bytes(native.fields.iter()));
    }
    bytes
}

fn content_retained_bytes(content: &MessageContent) -> usize {
    match content {
        MessageContent::Text(text) => text.len(),
        MessageContent::Blocks(blocks) => blocks.iter().map(block_retained_bytes).fold(
            std::mem::size_of_val(blocks.as_slice()),
            usize::saturating_add,
        ),
    }
}

fn media_source_retained_bytes(source: &MediaSource) -> usize {
    match source {
        MediaSource::Base64 { media_type, data } => media_type.len() + data.len(),
        MediaSource::Url(url) => url.len(),
        MediaSource::FileId { file_id, detail } => {
            file_id.len() + detail.as_ref().map_or(0, String::len)
        }
    }
}

fn document_source_retained_bytes(
    source: &stravia_runtime_contract::protocol::ir::DocumentSource,
) -> usize {
    use stravia_runtime_contract::protocol::ir::DocumentSource;
    match source {
        DocumentSource::Base64Pdf { data } | DocumentSource::PlainText { data } => data.len(),
        DocumentSource::Url(url) => url.len(),
        DocumentSource::Blocks { content } => content.iter().map(block_retained_bytes).fold(
            std::mem::size_of_val(content.as_slice()),
            usize::saturating_add,
        ),
    }
}

fn block_retained_bytes(block: &ContentBlock) -> usize {
    let bytes = std::mem::size_of::<ContentBlock>();
    match block {
        ContentBlock::Text { text, .. } => bytes.saturating_add(text.len()),
        ContentBlock::Image { source, detail, .. } => bytes
            .saturating_add(media_source_retained_bytes(source))
            .saturating_add(detail.as_ref().map_or(0, String::len)),
        ContentBlock::Audio { source } => bytes.saturating_add(media_source_retained_bytes(source)),
        ContentBlock::File {
            source, media_type, ..
        }
        | ContentBlock::Video {
            source, media_type, ..
        } => bytes
            .saturating_add(media_source_retained_bytes(source))
            .saturating_add(media_type.as_ref().map_or(0, String::len)),
        ContentBlock::Thinking {
            thinking,
            signature,
        } => bytes
            .saturating_add(thinking.len())
            .saturating_add(signature.as_ref().map_or(0, String::len)),
        ContentBlock::Reasoning {
            summary,
            content,
            encrypted_content,
        } => bytes
            .saturating_add(
                summary
                    .iter()
                    .chain(content)
                    .map(String::len)
                    .sum::<usize>(),
            )
            .saturating_add(encrypted_content.as_ref().map_or(0, String::len)),
        ContentBlock::Compaction { encrypted_content } => {
            bytes.saturating_add(encrypted_content.len())
        }
        ContentBlock::CompactionTrigger {} => bytes,
        ContentBlock::AgentMessage(message) => {
            use stravia_runtime_contract::protocol::ir::AgentMessagePart;
            let total = [&message.id, &message.author, &message.recipient]
                .into_iter()
                .flatten()
                .fold(
                    bytes.saturating_add(size_of_val(message.as_ref())),
                    |sum, field| sum.saturating_add(field.capacity()),
                );
            message.content.iter().fold(total, |sum, part| {
                let (AgentMessagePart::Text(value) | AgentMessagePart::EncryptedContent(value)) =
                    part;
                sum.saturating_add(size_of_val(part))
                    .saturating_add(value.capacity())
            })
        }
        ContentBlock::ConfigurationUpdate(update) => {
            let mut total = bytes;
            if let Some(format) = &update.response_format
                && let Ok(value) = serde_json::to_value(format)
            {
                total = total.saturating_add(json_retained_bytes(&value));
            }
            total
        }
        ContentBlock::RedactedThinking { data } => bytes.saturating_add(data.len()),
        ContentBlock::PlatformToolActivity(activity) => bytes
            .saturating_add(activity.activity_id.len())
            .saturating_add(activity.tool_name.len())
            .saturating_add(activity.title.len())
            .saturating_add(activity.query.as_ref().map_or(0, String::len))
            .saturating_add(activity.url.as_ref().map_or(0, String::len))
            .saturating_add(activity.history_marker.as_ref().map_or(0, String::len))
            .saturating_add(
                activity
                    .steps
                    .iter()
                    .map(|step| {
                        step.phase
                            .len()
                            .saturating_add(step.message.as_ref().map_or(0, String::len))
                    })
                    .sum::<usize>(),
            ),
        ContentBlock::ToolUse {
            id, name, input, ..
        } => bytes
            .saturating_add(id.as_str().len())
            .saturating_add(name.len())
            .saturating_add(json_retained_bytes(input)),
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            ..
        } => bytes
            .saturating_add(tool_use_id.as_str().len())
            .saturating_add(json_retained_bytes(content)),
        ContentBlock::ServerToolUse {
            id,
            name,
            input,
            server_type,
            ..
        } => bytes
            .saturating_add(id.as_str().len())
            .saturating_add(name.len())
            .saturating_add(server_type.as_ref().map_or(0, String::len))
            .saturating_add(json_retained_bytes(input)),
        ContentBlock::ServerToolResult {
            tool_use_id,
            content,
            server_type,
            ..
        } => bytes
            .saturating_add(tool_use_id.as_str().len())
            .saturating_add(server_type.as_ref().map_or(0, String::len))
            .saturating_add(json_retained_bytes(content)),
        ContentBlock::Document {
            source,
            title,
            context,
            ..
        } => bytes
            .saturating_add(document_source_retained_bytes(source))
            .saturating_add(title.as_ref().map_or(0, String::len))
            .saturating_add(context.as_ref().map_or(0, String::len)),
        ContentBlock::SearchResult {
            content,
            source,
            title,
            ..
        } => bytes
            .saturating_add(content.iter().map(block_retained_bytes).fold(
                std::mem::size_of_val(content.as_slice()),
                usize::saturating_add,
            ))
            .saturating_add(source.len())
            .saturating_add(title.len()),
        ContentBlock::Citation { cited_text, source } => bytes
            .saturating_add(cited_text.len())
            .saturating_add(json_retained_bytes(source)),
        ContentBlock::ExecutableCode { code, language, id } => bytes
            .saturating_add(code.len())
            .saturating_add(language.as_ref().map_or(0, String::len))
            .saturating_add(id.as_ref().map_or(0, String::len)),
        ContentBlock::CodeExecutionResult {
            stdout, stderr, id, ..
        } => bytes
            .saturating_add(stdout.len())
            .saturating_add(stderr.len())
            .saturating_add(id.as_ref().map_or(0, String::len)),
        ContentBlock::ContainerUpload { file_id, .. } => bytes.saturating_add(file_id.len()),
        ContentBlock::Refusal { refusal } => bytes.saturating_add(refusal.len()),
        ContentBlock::ToolSearchCall { raw }
        | ContentBlock::ToolSearchOutput { raw }
        | ContentBlock::Unknown { raw } => bytes.saturating_add(json_retained_bytes(raw)),
    }
}

fn option_string_bytes(value: &Option<String>) -> usize {
    value.as_ref().map_or(0, String::len)
}

pub(super) fn string_vec_bytes(values: &[String]) -> usize {
    values
        .iter()
        .fold(std::mem::size_of_val(values), |bytes, value| {
            bytes.saturating_add(value.len())
        })
}

fn mutation_window<'a>(
    mutation: &'a Option<EffectiveHistoryMutation<'_>>,
) -> (&'a [FrozenItem], usize) {
    match mutation {
        Some(
            EffectiveHistoryMutation::Append { items }
            | EffectiveHistoryMutation::Replace { items },
        ) => match items {
            HistoryItems::Frozen(items) => (items.as_ref(), 0),
            HistoryItems::Borrowed(items) => (
                &[],
                items.iter().fold(0usize, |bytes, item| {
                    bytes.saturating_add(item_retained_bytes(item))
                }),
            ),
        },
        None => (&[], 0),
    }
}

/// Decoded discovery deltas retain response metadata as well as the windows
/// used by the domain fold. Count borrowed fields directly, without serializing
/// every candidate again just to decide whether to keep it in the workspace.
pub(super) fn persisted_node_retained_bytes(node: &PersistedResponseNode<'_>) -> usize {
    let PersistedResponseNode {
        client_delta,
        client_output,
        client_history_mutation,
        compaction_record_ids,
        effective_history_mutation,
        effective_system,
        effective_output,
        client_history,
        trusted_media_turn_ids,
        upstream_response_id,
        effective_state,
        effective_request,
    } = node;
    let (client_mutation, client_borrowed) = mutation_window(client_history_mutation);
    let (effective_mutation, effective_borrowed) = mutation_window(effective_history_mutation);
    std::mem::size_of_val(node)
        .saturating_add(shared_window_bytes(&[
            client_delta.messages.as_ref(),
            client_output.as_deref().unwrap_or_default(),
            client_mutation,
            effective_mutation,
            effective_output.items(),
        ]))
        .saturating_add(client_borrowed)
        .saturating_add(effective_borrowed)
        .saturating_add(option_string_bytes(&client_delta.system))
        .saturating_add(option_string_bytes(effective_system))
        .saturating_add(option_string_bytes(upstream_response_id))
        .saturating_add(string_vec_bytes(compaction_record_ids))
        .saturating_add(string_vec_bytes(trusted_media_turn_ids))
        .saturating_add(
            client_history
                .as_ref()
                .map_or(0, ClientHistoryState::heap_bytes),
        )
        .saturating_add(effective_state.heap_bytes())
        .saturating_add(
            effective_request
                .as_ref()
                .map_or(0, EffectiveRequestConfig::retained_bytes),
        )
        .saturating_add(response_metadata_heap_bytes(&effective_output.response))
}

fn response_metadata_heap_bytes(response: &AiResponse) -> usize {
    use crate::memory::{json_heap_bytes, json_object_heap_bytes};
    use stravia_runtime_contract::protocol::ir::{error::AiError, vendor_ext::VendorExtensions};
    let AiResponse {
        id,
        model,
        items: _,
        stop_reason,
        usage: _,
        error,
        vendor,
        trusted_media_turn_ids,
    } = response;
    let VendorExtensions {
        ingress,
        egress,
        passthrough_safe,
    } = vendor;
    let mut bytes = id
        .capacity()
        .saturating_add(model.capacity())
        .saturating_add(option_string_bytes(stop_reason))
        .saturating_add(string_vec_bytes(trusted_media_turn_ids));
    for fields in [ingress, egress, passthrough_safe] {
        bytes = bytes.saturating_add(json_object_heap_bytes(fields.iter()));
    }
    if let Some(AiError {
        kind: _,
        message,
        status_code: _,
        raw,
        retry_after,
    }) = error
    {
        bytes = bytes
            .saturating_add(message.capacity())
            .saturating_add(option_string_bytes(retry_after))
            .saturating_add(raw.as_ref().map_or(0, json_heap_bytes));
    }
    bytes
}

pub(super) fn tool_specs_retained_bytes(tools: &[ToolSpec]) -> usize {
    tools
        .iter()
        .fold(std::mem::size_of_val(tools), |bytes, tool| {
            bytes.saturating_add(tool_spec_retained_bytes(tool))
        })
}

fn tool_spec_retained_bytes(tool: &ToolSpec) -> usize {
    let ToolSpec {
        name,
        description,
        parameters,
        strict: _,
        defer_loading: _,
    } = tool;
    std::mem::size_of::<ToolSpec>()
        .saturating_add(name.len())
        .saturating_add(option_string_bytes(description))
        .saturating_add(json_retained_bytes(parameters))
}

pub(super) fn tool_choice_retained_bytes(choice: &ToolChoice) -> usize {
    let fixed = std::mem::size_of::<ToolChoice>();
    match choice {
        ToolChoice::Auto | ToolChoice::None | ToolChoice::Required | ToolChoice::Native(_) => fixed,
        ToolChoice::Named { name } => fixed.saturating_add(name.len()),
        ToolChoice::Allowed { names, required: _ } => fixed.saturating_add(string_vec_bytes(names)),
    }
}

pub(super) fn generation_config_retained_bytes(config: &GenerationConfig) -> usize {
    let GenerationConfig {
        temperature: _,
        max_tokens: _,
        top_p: _,
        seed: _,
        stop,
        presence_penalty: _,
        frequency_penalty: _,
    } = config;
    std::mem::size_of::<GenerationConfig>()
        .saturating_add(stop.as_ref().map_or(0, |stop| string_vec_bytes(stop)))
}

pub(super) fn reasoning_config_retained_bytes(config: &ReasoningConfig) -> usize {
    let ReasoningConfig {
        summary: _,
        level: _,
        target_control,
    } = config;
    std::mem::size_of::<ReasoningConfig>().saturating_add(target_control.as_ref().map_or(
        0,
        |control| match control {
            TargetThinkingControl::Effort { value } => value.len(),
            TargetThinkingControl::Hidden => 0,
        },
    ))
}

pub(super) fn response_format_retained_bytes(format: &ResponseFormat) -> usize {
    let fixed = std::mem::size_of::<ResponseFormat>();
    match format {
        ResponseFormat::Text | ResponseFormat::JsonObject => fixed,
        ResponseFormat::JsonSchema {
            name,
            description,
            schema,
            strict: _,
        } => fixed
            .saturating_add(name.len())
            .saturating_add(option_string_bytes(description))
            .saturating_add(json_retained_bytes(schema)),
    }
}

fn custom_tool_retained_bytes(tool: &CustomTool) -> usize {
    let CustomTool {
        name,
        description,
        defer_loading: _,
        grammar,
    } = tool;
    std::mem::size_of::<CustomTool>()
        .saturating_add(name.len())
        .saturating_add(option_string_bytes(description))
        .saturating_add(grammar.as_ref().map_or(0, |grammar| {
            grammar
                .syntax
                .len()
                .saturating_add(grammar.definition.len())
        }))
}

fn namespace_member_retained_bytes(member: &NamespaceMember) -> usize {
    let fixed = std::mem::size_of::<NamespaceMember>();
    match member {
        NamespaceMember::Function(tool) => fixed.saturating_add(tool_spec_retained_bytes(tool)),
        NamespaceMember::Custom(tool) => fixed.saturating_add(custom_tool_retained_bytes(tool)),
    }
}

fn native_tool_retained_bytes(tool: &NativeTool) -> usize {
    let fixed = std::mem::size_of::<NativeTool>();
    match tool {
        NativeTool::WebSearch(tool) => {
            let WebSearchTool {
                external_web_access: _,
                indexed_web_access: _,
                search_content_types,
                max_uses: _,
                allowed_domains,
                blocked_domains,
                user_location,
                context_size: _,
            } = tool;
            fixed
                .saturating_add(std::mem::size_of::<WebSearchTool>())
                .saturating_add(search_content_types.as_deref().map_or(0, string_vec_bytes))
                .saturating_add(string_vec_bytes(allowed_domains))
                .saturating_add(string_vec_bytes(blocked_domains))
                .saturating_add(user_location.as_ref().map_or(0, |location| {
                    let UserLocation {
                        country,
                        region,
                        city,
                        timezone,
                    } = location;
                    std::mem::size_of::<UserLocation>()
                        .saturating_add(option_string_bytes(country))
                        .saturating_add(option_string_bytes(region))
                        .saturating_add(option_string_bytes(city))
                        .saturating_add(option_string_bytes(timezone))
                }))
        }
        NativeTool::CodeExecution(tool) => {
            let CodeExecutionTool { container } = tool;
            fixed
                .saturating_add(std::mem::size_of::<CodeExecutionTool>())
                .saturating_add(option_string_bytes(container))
        }
        NativeTool::ImageGeneration(tool) => {
            let ImageGenerationTool {
                action,
                output_format,
                size,
                quality,
            } = tool;
            fixed
                .saturating_add(std::mem::size_of::<ImageGenerationTool>())
                .saturating_add(option_string_bytes(action))
                .saturating_add(option_string_bytes(output_format))
                .saturating_add(option_string_bytes(size))
                .saturating_add(option_string_bytes(quality))
        }
        NativeTool::ToolSearch(tool) => {
            let ToolSearchTool {
                execution,
                description,
                parameters,
            } = tool;
            fixed
                .saturating_add(std::mem::size_of::<ToolSearchTool>())
                .saturating_add(option_string_bytes(execution))
                .saturating_add(option_string_bytes(description))
                .saturating_add(parameters.as_ref().map_or(0, json_retained_bytes))
        }
        NativeTool::Custom(tool) => fixed.saturating_add(custom_tool_retained_bytes(tool)),
        NativeTool::Namespace(tool) => {
            let ToolNamespace {
                name,
                description,
                tools,
            } = tool;
            fixed
                .saturating_add(std::mem::size_of::<ToolNamespace>())
                .saturating_add(name.len())
                .saturating_add(option_string_bytes(description))
                .saturating_add(
                    tools
                        .iter()
                        .fold(std::mem::size_of_val(tools.as_slice()), |bytes, member| {
                            bytes.saturating_add(namespace_member_retained_bytes(member))
                        }),
                )
        }
    }
}

/// `RequestParameters::legacy` is `#[serde(skip)]`, so every cached config was
/// rebuilt from the persisted payload with an empty legacy bag; unknown
/// historical controls are normalized into these public fields by
/// `normalize_parameters`. Counting the public fields is therefore complete.
pub(super) fn request_parameters_retained_bytes(parameters: &RequestParameters) -> usize {
    let mut bytes = std::mem::size_of::<RequestParameters>()
        .saturating_add(option_string_bytes(&parameters.end_user_id));
    if let Some(bias) = parameters.logit_bias.as_ref() {
        bytes = bytes.saturating_add(bias.iter().fold(0usize, |bytes, (key, _)| {
            bytes
                .saturating_add(std::mem::size_of::<(String, f64)>())
                .saturating_add(key.len())
        }));
    }
    if let Some(modalities) = parameters.modalities.as_ref() {
        bytes = bytes.saturating_add(std::mem::size_of_val(modalities.as_slice()));
    }
    if let Some(audio) = parameters.audio.as_ref() {
        let AudioOutput { voice, format } = audio;
        bytes = bytes
            .saturating_add(std::mem::size_of::<AudioOutput>())
            .saturating_add(option_string_bytes(voice))
            .saturating_add(option_string_bytes(format));
    }
    if let Some(compaction) = parameters.compaction.as_ref() {
        let CompactionControl {
            threshold_tokens: _,
        } = compaction;
        bytes = bytes.saturating_add(std::mem::size_of::<CompactionControl>());
    }
    if let Some(metadata) = parameters.metadata.as_ref() {
        bytes = bytes.saturating_add(metadata.iter().fold(0usize, |bytes, (key, value)| {
            bytes
                .saturating_add(2 * std::mem::size_of::<String>())
                .saturating_add(key.len())
                .saturating_add(value.len())
        }));
    }
    if let Some(continuation) = parameters.continuation.as_ref() {
        bytes = bytes.saturating_add(match continuation {
            Continuation::PreviousResponse(id) | Continuation::Conversation(id) => id.len(),
        });
    }
    let CacheParameters { key, retention: _ } = &parameters.cache;
    let SessionParameters {
        id,
        request_id,
        parent_id,
        forked_from_id,
        context_window_id,
        turn_id,
        parent_turn_id,
        root_turn_id,
    } = &parameters.session;
    bytes
        .saturating_add(parameters.native_tools.iter().fold(
            std::mem::size_of_val(parameters.native_tools.as_slice()),
            |bytes, tool| bytes.saturating_add(native_tool_retained_bytes(tool)),
        ))
        .saturating_add(std::mem::size_of::<CacheParameters>())
        .saturating_add(option_string_bytes(key))
        .saturating_add(std::mem::size_of::<SessionParameters>())
        .saturating_add(option_string_bytes(id))
        .saturating_add(option_string_bytes(request_id))
        .saturating_add(option_string_bytes(parent_id))
        .saturating_add(option_string_bytes(forked_from_id))
        .saturating_add(option_string_bytes(context_window_id))
        .saturating_add(option_string_bytes(turn_id))
        .saturating_add(option_string_bytes(parent_turn_id))
        .saturating_add(option_string_bytes(root_turn_id))
        .saturating_add(std::mem::size_of_val(parameters.resets.as_slice()))
}

pub(super) struct DecodedClientNode {
    pub(super) id: TurnNodeId,
    pub(super) replace: bool,
    pub(super) input: Vec<FrozenItem>,
    pub(super) output: Vec<FrozenItem>,
}

pub(super) fn decode_client_node(
    node: stravia_runtime_contract::turn_chain::TurnNode,
) -> Result<DecodedClientNode, String> {
    if node.payload_version != RESPONSE_PAYLOAD_VERSION {
        return Err("unsupported generation payload version".into());
    }
    let id = node.id;
    let mut persisted = serde_json::from_value::<PrefixRebuildPayload>(node.payload)
        .map_err(|_| "invalid generation payload".to_string())?;
    let (replace, input) = match owned_mutation(persisted.client_history_mutation.take()) {
        Some(mutation) => mutation,
        None => {
            let messages = persisted
                .client_delta
                .and_then(|mut delta| delta.get_mut("messages").map(serde_json::Value::take))
                .ok_or_else(|| "invalid generation payload".to_string())?;
            let messages = serde_json::from_value::<Vec<FrozenItem>>(messages)
                .map_err(|_| "invalid generation payload".to_string())?;
            (false, Cow::Owned(messages))
        }
    };
    let output = match persisted.client_output.take() {
        Some(items) => items,
        None => {
            let effective = persisted
                .effective_output
                .ok_or_else(|| "invalid generation payload".to_string())?;
            let effective = serde_json::from_value::<FrozenResponse>(effective)
                .map_err(|_| "invalid generation payload".to_string())?;
            client_output_fallback(&effective)
        }
    };
    Ok(DecodedClientNode {
        id,
        replace,
        input: input.into_owned(),
        output,
    })
}

pub(super) fn client_node_retained_bytes(node: &DecodedClientNode) -> usize {
    shared_window_bytes(&[&node.input, &node.output])
        .saturating_add(node.id.as_str().len())
        .saturating_add(64)
}

pub(super) fn visit_client_items_from_client_nodes(
    nodes: &[Arc<DecodedClientNode>],
    mut visit: impl FnMut(&str, &[Cow<'_, AiItem>], usize),
) {
    let mut client_items = Vec::new();
    for node in nodes {
        if node.replace {
            client_items.clear();
        }
        client_items.extend(node.input.iter().map(|item| Cow::Borrowed(item.as_ref())));
        let input_end = client_items.len();
        client_items.extend(node.output.iter().map(|item| Cow::Borrowed(item.as_ref())));
        visit(node.id.as_str(), &client_items, input_end);
    }
}

pub(super) fn visit_client_items_from_nodes(
    nodes: &[Arc<DecodedDiscoveryNode>],
    mut visit: impl FnMut(&str, &[Cow<'_, AiItem>], usize),
) {
    fn extend<'a>(view: &mut Vec<Cow<'a, AiItem>>, items: Cow<'a, [FrozenItem]>) {
        match items {
            Cow::Borrowed(items) => {
                view.extend(items.iter().map(|item| Cow::Borrowed(item.as_ref())))
            }
            Cow::Owned(items) => {
                view.extend(items.into_iter().map(|item| Cow::Owned(item.into_owned())))
            }
        }
    }

    let mut client_items = Vec::new();
    for node in nodes {
        let mut persisted = Cow::Borrowed(&node.persisted);
        let (replace, input, output) = client_history_parts(&mut persisted);
        if replace {
            client_items.clear();
        }
        extend(&mut client_items, input);
        let input_end = client_items.len();
        extend(&mut client_items, output);
        visit(node.id.as_str(), &client_items, input_end);
    }
}
