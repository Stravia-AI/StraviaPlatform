use super::*;

#[derive(Clone)]
pub(super) struct ProjectedClientCommit {
    /// Canonical client instructions persisted beside the delta. The request
    /// itself is not retained: controls and session identity are already
    /// folded into `client_history`.
    pub(super) client_instructions: Option<String>,
    /// Immutable delta handles appended to the client window.
    pub(super) client_delta_items: Vec<FrozenItem>,
    /// Full client window including this node's output.
    pub(super) client_items: Vec<FrozenItem>,
    pub(super) client_output: Vec<FrozenItem>,
    /// Window length before the output was appended; the Replace mutation
    /// stores exactly this retained prefix.
    pub(super) client_history_end: usize,
    pub(super) replace_client_history: bool,
    pub(super) client_history: ClientHistoryState,
    pub(super) client_item_units: usize,
}

#[cfg(test)]
pub(super) fn project_client_commit(
    parent: &ActiveGenerationChain,
    request_delta: &AiRequest,
    response: &AiResponse,
) -> Result<ProjectedClientCommit, TurnCommitError> {
    project_client_commit_cached(parent, request_delta, response, None, None)
}

pub(super) fn project_client_commit_cached(
    parent: &ActiveGenerationChain,
    request_delta: &AiRequest,
    response: &AiResponse,
    cached_admission: Option<(&AiRequest, AdmissionHashCache)>,
    gemini_output: Option<Vec<AiItem>>,
) -> Result<ProjectedClientCommit, TurnCommitError> {
    let fresh_states = &parent.fresh_inline_states;
    let mut client_request_delta = canonical_client_history_request(request_delta);
    let mut client_items = parent
        .replacement_client_items
        .clone()
        .unwrap_or_else(|| parent.parent_client_items.clone());
    let parent_items = client_items.len();
    // Freeze the canonical delta once; the client window and the persisted
    // delta then share every item handle.
    let mut client_delta_items = match &mut client_request_delta {
        Cow::Borrowed(request) => freeze_slice(&request.items),
        Cow::Owned(request) => freeze_items(std::mem::take(&mut request.items)),
    };
    if parent.replacement_client_items.is_none() {
        client_items.extend(client_delta_items.iter().cloned());
    }
    let ingress = ProtocolTransform::inferred_ingress(request_delta);
    let rewrites_delta = ingress
        == Some(stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA)
        && has_gemini_tool_calls(&client_items);
    let mut client_output =
        project_client_output_shared(ingress, gemini_output, response, &mut client_items)?;
    let client_inline =
        if let Some(start) = shared_inline_compaction_boundary(&client_output, fresh_states) {
            client_items.clear();
            client_output.drain(..start);
            true
        } else if let Some(start) = shared_inline_compaction_boundary(&client_items, fresh_states) {
            client_items.drain(..start);
            true
        } else {
            false
        };
    let replace_client_history = client_inline || parent.replacement_client_items.is_some();
    if !replace_client_history && rewrites_delta {
        // Normalization may have detached delta items in the shared window;
        // persist those handles. The request copy itself is never needed.
        client_delta_items = client_items[parent_items..].to_vec();
    }
    let client_history_end = client_items.len();
    client_items.extend(client_output.iter().cloned());
    // 输出改写与压缩替换完成后才投影；计数只随这个不可变快照传递，不缓存可变请求。
    let (cached_controls, cached_prefix) = match cached_admission {
        Some((admission_input, cache)) => {
            let controls = (std::ptr::eq(request_delta, admission_input)
                && matches!(client_request_delta, Cow::Borrowed(_)))
            .then_some(cache.controls_hash);
            let prefix = (client_history_end == admission_input.items.len()
                && items_equal(&client_items[..client_history_end], &admission_input.items))
            .then_some((client_history_end, cache.hash, cache.units));
            (controls, prefix)
        }
        None => (None, None),
    };
    let (client_history, client_item_units) = ClientHistoryState::from_request_with_prefix_cache(
        &client_request_delta,
        &client_items,
        cached_controls,
        cached_prefix,
    );
    let client_instructions = match client_request_delta {
        Cow::Borrowed(request) => request.instructions.clone(),
        Cow::Owned(request) => request.instructions,
    };
    Ok(ProjectedClientCommit {
        client_instructions,
        client_delta_items,
        client_items,
        client_output,
        client_history_end,
        replace_client_history,
        client_history,
        client_item_units,
    })
}

/// Client output projection over a shared window. Gemini alias normalization
/// rewrites only the items that actually change; the rest keep their handles.
fn project_client_output_shared(
    ingress: Option<ProtocolId>,
    gemini_output: Option<Vec<AiItem>>,
    response: &AiResponse,
    prefix: &mut [FrozenItem],
) -> Result<Vec<FrozenItem>, TurnCommitError> {
    let Some(ingress) = ingress else {
        return Ok(freeze_items(generic_client_history_output(response)));
    };
    if ingress == stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA {
        let mut output = gemini_output.unwrap_or_else(|| {
            stravia_protocol_codec::codec::google::gemini::stream::client_history_output(response)
        });
        for item in &mut output {
            normalize_gemini_thoughts(item);
        }
        let mut output = freeze_items(output);
        normalize_gemini_client_tool_ids_shared(prefix.iter_mut().chain(output.iter_mut()));
        return Ok(output);
    }
    project_client_history(ingress, response, &mut [])
        .map(freeze_items)
        .map_err(TurnCommitError::Storage)
}

impl ClientHistoryState {
    pub(super) fn reusable_projection(
        &self,
    ) -> stravia_runtime_contract::turn_chain::ReusablePrefixProjection {
        stravia_runtime_contract::turn_chain::ReusablePrefixProjection {
            version: self.projection_version,
            controls_fingerprint: self.controls_fingerprint.clone(),
            // 仅由实际保留的客户端历史计算；有效历史或 Provider/脱敏证明不能替代它。
            context_fingerprint: self.context_fingerprint.clone(),
        }
    }
}

pub(crate) fn project_client_history(
    ingress: ProtocolId,
    response: &AiResponse,
    prefix: &mut [AiItem],
) -> Result<Vec<AiItem>, String> {
    use stravia_runtime_contract::protocol::ids::ANTHROPIC_MESSAGES_2023_06_01;
    use stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
    use stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24;
    use stravia_runtime_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1;
    if ingress == OPEN_RESPONSES_2026_04_24 {
        let _ = prefix;
        let mut output =
            stravia_protocol_codec::codec::open_responses::formatter::stamp_output_graph_ids(
                response,
            );
        // Client history follows Responses OUTPUT, not upstream REQUEST replay rules.
        // Thinking is readable reasoning content, but its signature is not a cipher.
        for item in &mut output {
            if let MessageContent::Blocks(blocks) = &mut item.content {
                match blocks.as_mut_slice() {
                    [ContentBlock::Thinking { thinking, .. }] => {
                        let content = if thinking.is_empty() {
                            Vec::new()
                        } else {
                            vec![std::mem::take(thinking)]
                        };
                        blocks[0] = ContentBlock::Reasoning {
                            summary: Vec::new(),
                            content,
                            encrypted_content: None,
                        };
                    }
                    [ContentBlock::PlatformToolActivity(activity)] => {
                        let summary_text =
                            stravia_runtime_contract::protocol::ir::format_activity_lines(activity);
                        let summary = if activity.hidden || summary_text.is_empty() {
                            Vec::new()
                        } else {
                            vec![summary_text]
                        };
                        let encrypted_content = activity.history_marker.take();
                        blocks[0] = ContentBlock::Reasoning {
                            summary,
                            content: Vec::new(),
                            encrypted_content,
                        };
                    }
                    _ => {}
                }
            }
        }
        return Ok(output);
    }
    if ingress == OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1 {
        let _ = prefix;
        return project_chat_history(response);
    }
    if ingress == ANTHROPIC_MESSAGES_2023_06_01 {
        let _ = prefix;
        return Ok(project_anthropic_history(response));
    }
    if ingress == GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA {
        let output =
            stravia_protocol_codec::codec::google::gemini::stream::client_history_output(response);
        return Ok(project_gemini_history(output, prefix));
    }
    let _ = prefix;
    Ok(generic_client_history_output(response))
}

pub(super) fn client_projection_is_valid(
    ingress: Option<ProtocolId>,
    response: &AiResponse,
) -> bool {
    ingress != Some(stravia_runtime_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1)
        || chat_history_is_projected(response)
}

fn chat_history_is_projected(response: &AiResponse) -> bool {
    let mut post_text = false;
    for item in &response.items {
        if item.role != Role::Assistant {
            continue;
        }
        match &item.content {
            MessageContent::Text(text) => {
                post_text |= !text.is_empty();
            }
            MessageContent::Blocks(blocks) => {
                for block in blocks {
                    match block {
                        ContentBlock::Text { text, .. } => post_text |= !text.is_empty(),
                        ContentBlock::Thinking { .. }
                        | ContentBlock::Reasoning { .. }
                        | ContentBlock::RedactedThinking { .. }
                            if post_text =>
                        {
                            return false;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    true
}

fn project_chat_history(response: &AiResponse) -> Result<Vec<AiItem>, String> {
    if !chat_history_is_projected(response) {
        return Err(
            "unprojected post-Text Thinking cannot be staged as Chat client history".into(),
        );
    }
    Ok(vec![
        stravia_protocol_codec::codec::openai::compatible::stream::client_history_output_item(
            response,
        ),
    ])
}

fn project_anthropic_history(response: &AiResponse) -> Vec<AiItem> {
    if response
        .items
        .iter()
        .any(|item| item.role == Role::Assistant)
    {
        let mut item = response.to_assistant_item();
        stravia_protocol_codec::codec::anthropic::messages::stream::normalize_client_history_item(
            &mut item,
        );
        vec![item]
    } else {
        response.items.clone()
    }
}

pub(crate) fn project_gemini_history(
    mut output: Vec<AiItem>,
    prefix: &mut [AiItem],
) -> Vec<AiItem> {
    for item in prefix.iter_mut().chain(output.iter_mut()) {
        normalize_gemini_thoughts(item);
    }
    normalize_gemini_client_tool_ids(prefix.iter_mut().chain(output.iter_mut()));
    output
}

// 仅生成链客户端视图消除同一原生签名内的 SSE 分片。活动、工具签名和其他
// 已签名块都是边界；不改写执行请求，也不把客户端签名作为签发证明。
fn gemini_thought_spans(
    blocks: &[ContentBlock],
) -> impl Iterator<Item = std::ops::RangeInclusive<usize>> + '_ {
    use stravia_runtime_contract::protocol::ir::{
        is_stravia_activity_line, is_stravia_signature_marker,
    };
    let mut start = None;
    blocks.iter().enumerate().filter_map(move |(index, block)| {
        let ContentBlock::Thinking {
            thinking,
            signature,
        } = block
        else {
            start = None;
            return None;
        };
        if is_stravia_activity_line(thinking) {
            start = None;
            return None;
        }
        match signature {
            None if !thinking.is_empty() => {
                start.get_or_insert(index);
                None
            }
            Some(sig)
                if !is_stravia_signature_marker(sig)
                    && !(thinking.is_empty()
                        && matches!(blocks.get(index + 1), Some(ContentBlock::ToolUse { .. }))) =>
            {
                start.take().map(|first| first..=index)
            }
            _ => {
                start = None;
                None
            }
        }
    })
}

fn has_split_gemini_thought(item: &AiItem) -> bool {
    item.role == Role::Assistant
        && matches!(&item.content, MessageContent::Blocks(blocks) if gemini_thought_spans(blocks).next().is_some())
}

fn normalize_gemini_thoughts(item: &mut AiItem) {
    if !has_split_gemini_thought(item) {
        return;
    }
    let MessageContent::Blocks(blocks) = &mut item.content else {
        unreachable!()
    };
    let spans = gemini_thought_spans(blocks).collect::<Vec<_>>();
    let mut source = std::mem::take(blocks).into_iter();
    let mut offset = 0;
    for span in spans {
        blocks.extend(source.by_ref().take(*span.start() - offset));
        offset = *span.end() + 1;
        let mut text = String::new();
        for _ in span {
            let Some(ContentBlock::Thinking {
                thinking,
                signature,
            }) = source.next()
            else {
                unreachable!()
            };
            if text.is_empty() {
                text = thinking;
            } else {
                text.push_str(&thinking);
            }
            if signature.is_some() {
                blocks.push(ContentBlock::Thinking {
                    thinking: std::mem::take(&mut text),
                    signature,
                });
            }
        }
    }
    blocks.extend(source);
}

pub(crate) fn has_gemini_tool_calls<I: HistoryItem>(items: &[I]) -> bool {
    items.iter().any(|item| {
        let item = item.history_item();
        item.tool_calls
            .as_ref()
            .is_some_and(|calls| !calls.is_empty())
            || matches!(&item.content, MessageContent::Blocks(blocks)
                if blocks.iter().any(|block| matches!(block, ContentBlock::ToolUse { .. })))
    })
}

pub(super) fn normalize_gemini_client_tool_ids<'a>(
    items: impl IntoIterator<Item = &'a mut AiItem>,
) {
    let mut aliases = GeminiToolAliases::default();
    for item in items {
        let rewrites = gemini_id_rewrites(item, &mut aliases);
        if !rewrites.is_empty() {
            apply_gemini_id_rewrites(item, rewrites);
        }
    }
}

/// Shared-window alias normalization: the read-only pass records both the
/// alias table and the exact ID substitutions, so an unchanged item keeps its
/// shared allocation while changed items are detached once.
fn normalize_gemini_client_tool_ids_shared<'a>(
    items: impl IntoIterator<Item = &'a mut FrozenItem>,
) {
    let mut aliases = GeminiToolAliases::default();
    for item in items {
        let rewrites = gemini_id_rewrites(item.as_ref(), &mut aliases);
        if !rewrites.is_empty() {
            apply_gemini_id_rewrites(item.make_mut(), rewrites);
        }
    }
}

#[derive(Default)]
struct GeminiToolAliases {
    ids: HashMap<
        stravia_runtime_contract::protocol::ir::ToolCallId,
        stravia_runtime_contract::protocol::ir::ToolCallId,
    >,
    names: HashMap<String, stravia_runtime_contract::protocol::ir::ToolCallId>,
}

/// Exact ID substitutions planned by the single read-only alias pass.
#[derive(Default)]
struct GeminiIdRewrites {
    blocks: Vec<(usize, stravia_runtime_contract::protocol::ir::ToolCallId)>,
    tool_calls: Vec<(usize, stravia_runtime_contract::protocol::ir::ToolCallId)>,
    tool_call_id: Option<stravia_runtime_contract::protocol::ir::ToolCallId>,
}

impl GeminiIdRewrites {
    fn is_empty(&self) -> bool {
        self.blocks.is_empty() && self.tool_calls.is_empty() && self.tool_call_id.is_none()
    }
}

fn gemini_id_rewrites(item: &AiItem, aliases: &mut GeminiToolAliases) -> GeminiIdRewrites {
    use stravia_runtime_contract::protocol::ir::ToolCallId;

    let mut rewrites = GeminiIdRewrites::default();
    if let MessageContent::Blocks(blocks) = &item.content {
        for (index, block) in blocks.iter().enumerate() {
            match block {
                ContentBlock::ToolUse {
                    id, name, input, ..
                } => {
                    let stable: ToolCallId = stable_gemini_tool_id(name, input).into();
                    if *id != stable {
                        rewrites.blocks.push((index, stable.clone()));
                    }
                    aliases.ids.insert(id.clone(), stable.clone());
                    aliases.names.insert(name.clone(), stable);
                }
                ContentBlock::ToolResult { tool_use_id, .. } => {
                    if let Some(stable) = aliases
                        .ids
                        .get(tool_use_id)
                        .or_else(|| aliases.names.get(tool_use_id.as_str()))
                        && *tool_use_id != *stable
                    {
                        rewrites.blocks.push((index, stable.clone()));
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(tool_calls) = item.tool_calls.as_ref() {
        for (index, call) in tool_calls.iter().enumerate() {
            let arguments = gemini_tool_arguments(call);
            let stable: ToolCallId = stable_gemini_tool_id(&call.name, &arguments).into();
            if call.id != stable {
                rewrites.tool_calls.push((index, stable.clone()));
            }
            aliases.ids.insert(call.id.clone(), stable.clone());
            aliases.names.insert(call.name.clone(), stable);
        }
    }
    if let Some(tool_call_id) = item.tool_call_id.as_ref()
        && let Some(stable) = aliases
            .ids
            .get(tool_call_id)
            .or_else(|| aliases.names.get(tool_call_id.as_str()))
        && *tool_call_id != *stable
    {
        rewrites.tool_call_id = Some(stable.clone());
    }
    rewrites
}

fn apply_gemini_id_rewrites(item: &mut AiItem, rewrites: GeminiIdRewrites) {
    let AiItem {
        content,
        tool_calls,
        tool_call_id,
        ..
    } = item;
    if let MessageContent::Blocks(blocks) = content {
        for (index, replacement) in rewrites.blocks {
            if let Some(
                ContentBlock::ToolUse { id, .. }
                | ContentBlock::ToolResult {
                    tool_use_id: id, ..
                },
            ) = blocks.get_mut(index)
            {
                *id = replacement;
            }
        }
    }
    if let Some(calls) = tool_calls.as_mut() {
        for (index, replacement) in rewrites.tool_calls {
            if let Some(call) = calls.get_mut(index) {
                call.id = replacement;
            }
        }
    }
    if let Some(replacement) = rewrites.tool_call_id
        && let Some(slot) = tool_call_id.as_mut()
    {
        *slot = replacement;
    }
}

fn gemini_tool_arguments(
    call: &stravia_runtime_contract::protocol::ir::ToolCall,
) -> serde_json::Value {
    serde_json::from_str(&call.arguments)
        .unwrap_or_else(|_| serde_json::Value::String(call.arguments.clone()))
}

fn stable_gemini_tool_id(name: &str, arguments: &serde_json::Value) -> String {
    let identity = serde_json::to_vec(&serde_json::json!({
        "name": name,
        "arguments": arguments,
    }))
    .expect("Gemini tool identity is JSON serializable");
    stravia_runtime_contract::identifier::encode_digest(
        &stravia_runtime_contract::protocol::ir::canonical::hash_bytes(&identity),
    )
}

pub(super) fn generic_client_history_output(response: &AiResponse) -> Vec<AiItem> {
    if response
        .items
        .iter()
        .any(|item| item.role == Role::Assistant)
    {
        vec![response.to_assistant_item()]
    } else {
        response.items.clone()
    }
}

pub(super) fn item_reference_id(item: &AiItem) -> Option<&str> {
    item.item_reference()
        .map(stravia_runtime_contract::protocol::ir::ItemReference::as_str)
}

pub(super) fn item_reference_node_ids(ingress: ProtocolId, items: &[AiItem]) -> Vec<String> {
    if ingress != stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24 {
        return Vec::new();
    }
    items
        .iter()
        .filter_map(item_reference_id)
        .filter_map(
            stravia_protocol_codec::codec::open_responses::formatter::response_id_from_gateway_item_id,
        )
        .collect()
}

pub(super) fn resolve_protocol_item_references(
    ingress: ProtocolId,
    items: &mut [AiItem],
    catalog: &[FrozenItem],
) -> Result<(), String> {
    if ingress == stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24 {
        let requested: std::collections::HashSet<&str> =
            items.iter().filter_map(item_reference_id).collect();
        let mut index = std::collections::HashMap::new();
        for item in catalog {
            let Some(id) = item.canonical_id() else {
                continue;
            };
            if !requested.contains(id.as_str()) {
                continue;
            }
            match index.entry(id.as_str()) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(item);
                }
                std::collections::hash_map::Entry::Occupied(entry) => {
                    let previous = *entry.get();
                    // phase 会回传给模型，但不属于已持久化的历史指纹；引用消歧必须额外比较它。
                    let same_phase = previous.meta.as_ref().and_then(|meta| meta.get("phase"))
                        == item.meta.as_ref().and_then(|meta| meta.get("phase"));
                    if !same_phase
                        || !stravia_runtime_contract::protocol::ir::canonical::history_items_equal(
                            std::slice::from_ref(previous.as_ref()),
                            std::slice::from_ref(item.as_ref()),
                        )
                    {
                        return Err("item_reference_ambiguous".into());
                    }
                }
            }
        }
        for item in items {
            let Some(reference) = item.item_reference() else {
                continue;
            };
            if let Some(resolved) = index.get(reference.as_str()) {
                *item = resolved.as_ref().clone();
            }
        }
        return Ok(());
    }
    if items.iter().any(|item| item_reference_id(item).is_some()) {
        return Err("item_reference_not_found".into());
    }
    Ok(())
}

pub(super) fn generation_node_is_legal(response: &AiResponse) -> bool {
    let status = response
        .vendor
        .egress
        .get("__open_responses_terminal")
        .and_then(serde_json::Value::as_object)
        .and_then(|terminal| terminal.get("status"))
        .and_then(serde_json::Value::as_str);
    status.map_or_else(
        || response.error.is_none(),
        |status| matches!(status, "completed" | "incomplete"),
    )
}

pub(crate) fn generation_node_is_completed(response: &AiResponse) -> bool {
    response
        .vendor
        .egress
        .get("__open_responses_terminal")
        .and_then(serde_json::Value::as_object)
        .and_then(|terminal| terminal.get("status"))
        .and_then(serde_json::Value::as_str)
        .map_or_else(|| response.error.is_none(), |status| status == "completed")
}

/// 响应资源展示上游实际执行的参数，但它只是展示数据：请求控制的唯一来源是
/// 调用方请求本身，这里不会把任何响应参数写回 `request`。
pub(super) fn attach_persisted_profile(
    response: &mut AiResponse,
    request: &AiRequest,
    previous_response_id: Option<&str>,
) {
    let mut profile =
        stravia_protocol_codec::codec::open_responses::encoder::response_profile_from_request(
            request,
        );
    if let Some(profile) = profile.as_object_mut() {
        let provider_effective = response
            .vendor
            .egress
            .get("__open_responses_provider_effective")
            .or_else(|| {
                response
                    .vendor
                    .ingress
                    .get("__open_responses_response_profile")
            })
            .and_then(serde_json::Value::as_object);
        if let Some(provider_effective) = provider_effective {
            profile.extend(provider_effective.clone());
        }
        profile.insert(
            "model".into(),
            serde_json::Value::String(request.model.clone()),
        );
        profile.insert(
            "previous_response_id".into(),
            previous_response_id
                .filter(|id| !id.is_empty())
                .map(|id| serde_json::Value::String(id.to_owned()))
                .unwrap_or(serde_json::Value::Null),
        );
    }
    response
        .vendor
        .ingress
        .insert("__open_responses_response_profile".into(), profile.clone());
    response
        .vendor
        .ingress
        .insert("__open_responses_effective_request".into(), profile);
}

pub(super) fn append_history_catalog_node(
    catalog: &mut Vec<FrozenItem>,
    node: &PersistedResponseNode<'_>,
    ingress: Option<ProtocolId>,
) -> Result<(), String> {
    catalog.extend(node.client_delta.messages.iter().cloned());
    if let Some(output) = &node.client_output {
        catalog.extend(output.iter().cloned());
    } else if let Some(ingress) = ingress {
        let response = node.effective_output.to_owned_response();
        catalog.extend(freeze_items(project_client_history(
            ingress,
            &response,
            &mut [],
        )?));
    } else {
        catalog.extend(freeze_items(generic_client_history_output(
            &node.effective_output.to_owned_response(),
        )));
    }
    Ok(())
}

fn history_catalog(
    persisted: &[(TurnNodeId, PersistedResponseNode<'_>)],
    ingress: Option<ProtocolId>,
) -> Result<Vec<FrozenItem>, String> {
    let mut catalog = Vec::new();
    for (_, node) in persisted {
        append_history_catalog_node(&mut catalog, node, ingress)?;
    }
    Ok(catalog)
}

pub(super) fn resolve_item_references(
    messages: &mut [AiItem],
    persisted: &[(TurnNodeId, PersistedResponseNode<'_>)],
    ingress: Option<ProtocolId>,
) -> Result<(), String> {
    let catalog = history_catalog(persisted, ingress)?;
    resolve_catalog_references(messages, &catalog, ingress)
}

pub(super) fn resolve_catalog_references(
    messages: &mut [AiItem],
    catalog: &[FrozenItem],
    ingress: Option<ProtocolId>,
) -> Result<(), String> {
    if let Some(ingress) = ingress {
        resolve_protocol_item_references(ingress, messages, catalog)?;
    } else if messages
        .iter()
        .any(|item| item_reference_id(item).is_some())
    {
        return Err("item_reference_not_found".into());
    }
    if item_reference_ids(messages).next().is_some() {
        return Err("item_reference_not_found".into());
    }
    Ok(())
}

/// 只认定单个无歧义的纯文本 developer 指令载体，不分配或改写请求。
pub(super) fn canonical_instructions(request: &AiRequest) -> Option<&str> {
    use stravia_runtime_contract::protocol::ir::Role;
    let first = request.items.first()?;
    if request.instructions.is_none()
        && first.role == Role::Developer
        && request
            .items
            .get(1)
            .is_none_or(|item| item.role != Role::Developer)
        && let MessageContent::Text(instructions) = &first.content
        && !instructions.is_empty()
        && first.tool_calls.is_none()
        && first.tool_call_id.is_none()
        && first.meta.is_none()
    {
        Some(instructions.as_str())
    } else {
        None
    }
}

pub(super) fn canonical_client_history_request(
    request: &AiRequest,
) -> std::borrow::Cow<'_, AiRequest> {
    let mut canonical = std::borrow::Cow::Borrowed(request);
    if let Some(instructions) = canonical_instructions(request) {
        let instructions = instructions.to_owned();
        let canonical = canonical.to_mut();
        canonical.instructions = Some(instructions);
        canonical.items.remove(0);
    }

    if ProtocolTransform::inferred_ingress(&canonical)
        == Some(stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA)
    {
        if canonical.items.iter().any(has_split_gemini_thought) {
            for item in &mut canonical.to_mut().items {
                normalize_gemini_thoughts(item);
            }
        }
        if has_gemini_tool_calls(&canonical.items) {
            normalize_gemini_client_tool_ids(&mut canonical.to_mut().items);
        }
    }
    canonical
}

pub(super) fn tool_result_id_mapping<'a, C: HistoryItem, E: HistoryItem>(
    client_history: &'a [C],
    effective_history: &'a [E],
) -> HashMap<&'a str, &'a str> {
    let client_calls = history_tool_calls(client_history);
    let effective_calls = history_tool_calls(effective_history);
    let mut ids = HashMap::new();
    for ((client_id, client_name), (effective_id, effective_name)) in
        client_calls.into_iter().zip(effective_calls)
    {
        if client_name.eq_ignore_ascii_case(effective_name) {
            ids.insert(client_id, effective_id);
            ids.insert(client_name, effective_id);
        }
    }
    ids
}

pub(super) fn remap_client_tool_result_ids<C: HistoryItem, E: HistoryItem>(
    delta: &mut [AiItem],
    client_history: &[C],
    effective_history: &[E],
) {
    let ids = tool_result_id_mapping(client_history, effective_history);
    for item in delta {
        if let Some(tool_call_id) = item.tool_call_id.as_mut()
            && let Some(effective_id) = ids.get(tool_call_id.as_str())
        {
            *tool_call_id = stravia_runtime_contract::protocol::ir::ToolCallId::new(*effective_id);
        }
        if let MessageContent::Blocks(blocks) = &mut item.content {
            for block in blocks {
                if let ContentBlock::ToolResult { tool_use_id, .. } = block
                    && let Some(effective_id) = ids.get(tool_use_id.as_str())
                {
                    *tool_use_id =
                        stravia_runtime_contract::protocol::ir::ToolCallId::new(*effective_id);
                }
            }
        }
    }
}

fn history_tool_calls<I: HistoryItem>(items: &[I]) -> Vec<(&str, &str)> {
    let mut calls = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in items {
        let item = item.history_item();
        if let Some(tool_calls) = item.tool_calls.as_ref() {
            for call in tool_calls {
                if seen.insert((call.id.as_str(), call.name.to_ascii_lowercase())) {
                    calls.push((call.id.as_str(), call.name.as_str()));
                }
            }
        } else if let MessageContent::Blocks(blocks) = &item.content {
            for (id, name) in blocks.iter().filter_map(|block| {
                if let ContentBlock::ToolUse { id, name, .. } = block {
                    Some((id.as_str(), name.as_str()))
                } else {
                    None
                }
            }) {
                if seen.insert((id, name.to_ascii_lowercase())) {
                    calls.push((id, name));
                }
            }
        }
    }
    calls
}

pub(super) fn history_context_fingerprint<I: HistoryItem>(messages: &[I]) -> String {
    // 与 canonical::history_context_hash 相同的逐 item 折叠；共享窗口无需物化。
    stravia_runtime_contract::protocol::ir::canonical::hash_hex(
        &history_context_hash_with_count(messages).0,
    )
}

pub(crate) fn generation_session_fingerprint(request: &AiRequest) -> Option<String> {
    let session_id = request.parameters.session.id.as_deref()?;
    Some(generation_session_id_fingerprint(session_id))
}

pub(crate) fn generation_session_id_fingerprint(session_id: &str) -> String {
    stravia_runtime_contract::protocol::ir::canonical::hash_hex(
        &crate::content_store::sha256_slices(&[
            b"stravia-generation-session-v1\0",
            session_id.as_bytes(),
        ]),
    )
}

pub(crate) fn set_generation_session_id(request: &mut AiRequest, session_id: impl Into<String>) {
    request.parameters.session.id = Some(session_id.into());
}

pub(super) fn append_history_context_fingerprint(previous: &str, message: &AiItem) -> String {
    let hash = context_hash_from_hex(previous).unwrap_or_else(|| {
        stravia_runtime_contract::protocol::ir::canonical::history_context_hash(&[])
    });
    stravia_runtime_contract::protocol::ir::canonical::hash_hex(
        &stravia_runtime_contract::protocol::ir::canonical::append_history_context_hash(
            &hash, message,
        ),
    )
}

pub(super) fn context_hash_from_hex(value: &str) -> Option<[u8; 32]> {
    if value.len() != 64 {
        return None;
    }
    let mut hash = [0; 32];
    for (index, byte) in hash.iter_mut().enumerate() {
        let offset = index * 2;
        *byte = u8::from_str_radix(&value[offset..offset + 2], 16).ok()?;
    }
    Some(hash)
}
