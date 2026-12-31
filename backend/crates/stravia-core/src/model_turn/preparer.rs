//! 单次出站 Model Turn Attempt 的严格有序准备流水线。
//!
//! 将原本散落在 `model_turn/live.rs::prepare_attempt` 中的 6 步出站改写收口为单一深模块：
//! 1. 目标 Thinking 档位与 `configuration_update` 生效解析；
//! 2. `AttemptBoundaries` 构造与非 OpenResponses 场景下的 `configuration_update` 剥离；
//! 3. 受保护推理回放（inline 指令校验 -> Gemini Chat 明文投影 -> 逐载荷签发域剥签 ->
//!    `boundaries` 索引同步 -> `preserve_inline_boundary` 锚定 `__stravia_inline_instruction`）；
//! 4. Compaction 目标一致性核验与可逆脱敏出口校验；
//! 5. 原生 `previous_response_id` 续接裁剪与 `boundaries.trim_continuation_prefix` 同步；
//! 6. 传输亲和（`transport_affinity`）与 vendor metadata 装配，以及自指分叉标签剥离
//!    （注：`ExecutionTrajectory::derive` 发生在下游 `plugin/execution/dispatch.rs`）。
//!
//! 调用方只能通过 `AttemptRequestPreparer::prepare` 一次性执行全部 6 步，无法错序调用，
//! 并产出结构化 `PreparationMetrics` 供 ADR-0119 Phase 3 `PrefixDiagnostics` Layer 2 直接复用：
//! - `thinking_replayed`：是否因异域/未知剥签 **或** Gemini Chat 无签名明文投影而改写了推理块（用于决定是否跳过原生续接）；
//! - `thinking_blocks_stripped`：仅统计被剥离的受保护推理块数量（不含 Gemini Chat 明文投影）；
//! - `inline_boundary_preserved`：仅在剥签后对非前导区实际锚定了至少一条对话内指令的 `INLINE_BOUNDARY` 时为 `true`。

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::Arc;

use stravia_runtime_contract::Principal;
use stravia_runtime_contract::protocol::ids::{
    Protocol, ProtocolEndpoint, ProtocolId, ProtocolIdentity,
};
use stravia_runtime_contract::protocol::ir::instructions::{
    preserve_inline_boundary_count, project_instructions,
};
use stravia_runtime_contract::protocol::ir::vendor_ext::STRIPPED_THINKING_ORDINALS;
use stravia_runtime_contract::protocol::ir::{
    AiItem, AiRequest, ContentBlock, MessageContent, Role,
};
use stravia_runtime_contract::thinking::ThinkingLevel;
use stravia_runtime_contract::thinking_provenance::{ThinkingProvenance, ThinkingSource};
use stravia_vendor_sdk::{TRANSPORT_PREFERENCE_METADATA_KEY, TransportPreference};

use crate::Gateway;
use crate::generation_chain::{AttemptBoundaries, SealedTurnLineage};
use crate::provider_models::ProviderModelMetadata;
use crate::router::{ContinuationLookup, ContinuationTarget};

use super::live::{
    namespace_fingerprint, request_requires_affinity, scoped_session_transport_affinity,
};

/// 单次出站准备流水线的结构化度量（供 Phase 3 `PrefixDiagnostics` Layer 2 零额外扫描消费）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PreparationMetrics {
    pub(crate) config_updates_applied: bool,
    pub(crate) config_updates_removed: usize,
    pub(crate) chat_reasoning_projected_for_gemini: bool,
    pub(crate) thinking_blocks_stripped: usize,
    pub(crate) thinking_items_removed: usize,
    /// 是否因受保护推理剥签或 Gemini Chat 明文投影而改写推理块（决定是否跳过原生续接）。
    pub(crate) thinking_replayed: bool,
    /// 剥签后是否实际为至少一条非前导对话内指令锚定了 `INLINE_BOUNDARY`。
    pub(crate) inline_boundary_preserved: bool,
    pub(crate) continuation_used: bool,
    pub(crate) continuation_trimmed_items: usize,
    pub(crate) self_reference_fork_stripped: bool,
}

/// 完成严格 6 步出站准备后的不可变交付结果。
pub(crate) struct PreparedAttemptRequest {
    pub(crate) request: Arc<AiRequest>,
    pub(crate) continuation_fallback: Option<Arc<AiRequest>>,
    pub(crate) boundaries: AttemptBoundaries,
    pub(crate) metadata: BTreeMap<String, serde_json::Value>,
    pub(crate) websocket_affinity: String,
    pub(crate) native_compaction_requested: bool,
    pub(crate) metrics: PreparationMetrics,
}

/// 准备阶段的 typed 失败分类，供 `live.rs` 精确映射为 `AttemptFailure::terminal` / `reroutable`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PreparationFailure {
    Terminal { code: String, message: String },
    Reroutable { code: String, message: String },
}

/// 执行 6 步出站准备所需的全部输入。
pub(crate) struct AttemptPreparationInput<'a> {
    pub(crate) gateway: &'a Gateway,
    pub(crate) continuation: &'a dyn ContinuationLookup,
    pub(crate) principal: &'a Principal,
    pub(crate) canonical_request: &'a Arc<AiRequest>,
    pub(crate) provider_request: Arc<AiRequest>,
    pub(crate) lineage: &'a SealedTurnLineage,
    pub(crate) model_turn_id: &'a str,
    pub(crate) target_key: &'a str,
    pub(crate) target_provider_id: &'a str,
    pub(crate) supplier_id: &'a str,
    pub(crate) actual_model: &'a str,
    pub(crate) target_namespace: &'a str,
    pub(crate) thinking_source: &'a ThinkingSource,
    pub(crate) thinking_level_map: &'a [crate::thinking::ThinkingLevelMapping],
    pub(crate) canonical_model_metadata: &'a ProviderModelMetadata,
    pub(crate) requested_thinking_level: Option<ThinkingLevel>,
    pub(crate) has_configuration_updates: bool,
    pub(crate) ingress: Option<ProtocolId>,
    pub(crate) egress: Option<ProtocolEndpoint>,
    pub(crate) protocol_identity: Option<&'a ProtocolIdentity>,
    pub(crate) protocol_hint: &'a str,
    pub(crate) egress_base_url: &'a str,
    pub(crate) compact: bool,
    pub(crate) use_previous_response_id: bool,
    pub(crate) allow_responses_websocket: bool,
    pub(crate) transport_preference: TransportPreference,
    pub(crate) supports_tool_feedback: bool,
    pub(crate) tool_feedback_alias: Option<&'a str>,
}

/// 固化 6 步出站准备顺序的深模块。
pub(crate) struct AttemptRequestPreparer<'a> {
    input: AttemptPreparationInput<'a>,
}

impl<'a> AttemptRequestPreparer<'a> {
    pub(crate) fn new(input: AttemptPreparationInput<'a>) -> Self {
        Self { input }
    }

    /// 严格按 6 步顺序准备单次出站请求，返回完整交付物与 `PreparationMetrics`。
    pub(crate) async fn prepare(self) -> Result<PreparedAttemptRequest, PreparationFailure> {
        let input = self.input;
        let mut provider_request = input.provider_request;
        let mut metrics = PreparationMetrics::default();
        let preserve_configuration_updates = input
            .egress
            .is_some_and(|endpoint| endpoint.protocol == Protocol::OpenResponses);

        // Plain text requests need no replay mutation or private history copy.
        let has_thinking = provider_request.items.iter().any(item_has_thinking);

        // Step 1: 目标 Thinking 档位与 configuration_update 生效解析（持久化证明必须绑定最终 Target controls）。
        resolve_thinking_and_configuration_updates(
            &mut provider_request,
            input.has_configuration_updates,
            preserve_configuration_updates,
            input.requested_thinking_level,
            input.thinking_level_map,
            input.canonical_model_metadata,
            input.protocol_hint,
            &mut metrics,
        );

        // Step 2: 基于最终 Target controls 构造 AttemptBoundaries，并在非 OpenResponses 下剥离 configuration_update。
        let mut boundaries = input
            .lineage
            .prepare_attempt_boundaries(
                &input.gateway.vendor_plugins.store,
                &input.gateway.generation_chains,
                input.gateway.redaction.mappings.as_ref(),
                input.principal,
                input.supplier_id,
                input.target_provider_id,
                &provider_request,
            )
            .await
            .map_err(|error| PreparationFailure::Terminal {
                code: error.code().to_owned(),
                message: error.to_string(),
            })?;
        if input.has_configuration_updates && !preserve_configuration_updates {
            strip_configuration_updates(&mut provider_request, &mut boundaries, &mut metrics);
        }

        // Step 3: 受保护推理回放（inline 指令检查 -> Gemini 投影 -> 剥签 -> 边界映射 -> inline boundary 锚定）。
        if has_thinking {
            let thinking_replayed = prepare_protected_reasoning_with_metrics(
                Arc::make_mut(&mut provider_request),
                input.thinking_source,
                Some(&mut boundaries),
                &mut metrics,
            )
            .map_err(|error| PreparationFailure::Terminal {
                code: "invalid_request".to_owned(),
                message: error.to_owned(),
            })?;
            metrics.thinking_replayed = thinking_replayed;
        }

        // Step 4: Compaction 目标绑定校验与可逆脱敏出口校验。
        let native_compaction_requested =
            stravia_protocol_codec::codec::compaction::native_compaction_requested(
                &provider_request,
            );
        verify_compaction_and_redaction(
            input.lineage,
            input.canonical_request,
            &provider_request,
            input.target_key,
            input.target_namespace,
            input.actual_model,
            input.protocol_identity,
        )?;

        // Step 5: 原生 previous_response_id 续接裁剪与 boundaries 前缀同步。
        let continuation_fallback = prepare_continuation(
            input.continuation,
            input.principal,
            input.lineage,
            input.target_namespace,
            input.egress,
            input.actual_model,
            input.compact,
            metrics.thinking_replayed,
            input.use_previous_response_id,
            input.allow_responses_websocket,
            input.transport_preference,
            &mut provider_request,
            &mut boundaries,
            &mut metrics,
        )
        .await;

        // Step 6: 轨迹与传输亲和元数据装配（含自指分叉标签剥离）。
        let (websocket_affinity, metadata) = assemble_transport_and_vendor_metadata(
            input.principal,
            input.canonical_request,
            &provider_request,
            continuation_fallback.as_ref(),
            input.lineage,
            input.model_turn_id,
            input.target_key,
            input.compact,
            input.supports_tool_feedback,
            input.tool_feedback_alias,
            input.transport_preference,
            input.ingress,
            input.protocol_hint,
            input.egress_base_url,
            &mut metrics,
        );

        Ok(PreparedAttemptRequest {
            request: provider_request,
            continuation_fallback,
            boundaries,
            metadata,
            websocket_affinity,
            native_compaction_requested,
            metrics,
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_thinking_and_configuration_updates(
    provider_request: &mut Arc<AiRequest>,
    has_configuration_updates: bool,
    preserve_configuration_updates: bool,
    requested_thinking_level: Option<ThinkingLevel>,
    thinking_level_map: &[crate::thinking::ThinkingLevelMapping],
    canonical_model_metadata: &ProviderModelMetadata,
    protocol_hint: &str,
    metrics: &mut PreparationMetrics,
) {
    if has_configuration_updates && !preserve_configuration_updates {
        if let Some(effective) = provider_request.effective_configuration_update() {
            let effective_requested_level = effective
                .reasoning
                .as_ref()
                .and_then(|reasoning| reasoning.level)
                .or(requested_thinking_level);
            let request_mut = Arc::make_mut(provider_request);
            request_mut.apply_configuration_update(&effective);
            let resolved_thinking = effective_requested_level.and_then(|requested| {
                crate::thinking::resolve_runtime_thinking_level(
                    thinking_level_map,
                    requested,
                    canonical_model_metadata,
                    Some(protocol_hint),
                )
            });
            let resolved_level = resolved_thinking.map(|(level, _)| level);
            request_mut.reasoning.level = resolved_level;
            request_mut.reasoning.target_control =
                resolved_thinking.map(|(_, control)| control.clone());
            metrics.config_updates_applied = true;
        }
        return;
    }

    let resolved_thinking = requested_thinking_level.and_then(|requested| {
        crate::thinking::resolve_runtime_thinking_level(
            thinking_level_map,
            requested,
            canonical_model_metadata,
            Some(protocol_hint),
        )
    });
    let resolved_level = resolved_thinking.map(|(level, _)| level);
    if resolved_level != provider_request.reasoning.level || resolved_thinking.is_some() {
        let reasoning = &mut Arc::make_mut(provider_request).reasoning;
        reasoning.level = resolved_level;
        reasoning.target_control = resolved_thinking.map(|(_, control)| control.clone());
    }
    if has_configuration_updates && preserve_configuration_updates {
        for item in &mut Arc::make_mut(provider_request).items {
            if let Some(update) = item.configuration_update_mut()
                && let Some(reasoning) = update.reasoning.as_mut()
                && let Some(requested) = reasoning.level
            {
                let resolved = crate::thinking::resolve_runtime_thinking_level(
                    thinking_level_map,
                    requested,
                    canonical_model_metadata,
                    Some(protocol_hint),
                );
                reasoning.level = resolved.map(|(level, _)| level);
                reasoning.target_control = resolved.map(|(_, control)| control.clone());
            }
        }
    }
}

fn strip_configuration_updates(
    provider_request: &mut Arc<AiRequest>,
    boundaries: &mut AttemptBoundaries,
    metrics: &mut PreparationMetrics,
) {
    let mut config_removed_items = Vec::new();
    let mut removed_count = 0usize;
    let mut index = 0;
    Arc::make_mut(provider_request).items.retain(|item| {
        let original_index = index;
        index += 1;
        if item.is_configuration_update() {
            removed_count += 1;
            if boundaries.has_map() {
                config_removed_items.push(original_index);
            }
            false
        } else {
            true
        }
    });
    boundaries.record_removed_items(&config_removed_items);
    metrics.config_updates_removed = removed_count;
}

fn verify_compaction_and_redaction(
    lineage: &SealedTurnLineage,
    canonical_request: &AiRequest,
    provider_request: &AiRequest,
    target_key: &str,
    target_namespace: &str,
    actual_model: &str,
    protocol_identity: Option<&ProtocolIdentity>,
) -> Result<(), PreparationFailure> {
    let binding = crate::compaction::CompactionTarget {
        target_key: target_key.to_owned(),
        namespace: target_namespace.to_owned(),
        model: actual_model.to_owned(),
        protocol: protocol_identity
            .map(ToString::to_string)
            .unwrap_or_default(),
    };
    lineage
        .verify_compaction_target(&binding)
        .map_err(|error| PreparationFailure::Reroutable {
            code: error.code().to_owned(),
            message: error.to_string(),
        })?;
    // 准备期间保留逻辑模型；仅在交给 guest 的请求副本上改写派发模型。
    stravia_runtime_contract::redaction::observe_provider_request(
        &canonical_request.meta.redaction,
        provider_request,
    )
    .map_err(|_| PreparationFailure::Terminal {
        code: "reversible_redaction_failed".to_owned(),
        message: "Provider request redaction validation failed".to_owned(),
    })?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn prepare_continuation(
    continuation: &dyn ContinuationLookup,
    principal: &Principal,
    lineage: &SealedTurnLineage,
    target_namespace: &str,
    egress: Option<ProtocolEndpoint>,
    actual_model: &str,
    compact: bool,
    thinking_replayed: bool,
    use_previous_response_id: bool,
    allow_responses_websocket: bool,
    transport_preference: TransportPreference,
    provider_request: &mut Arc<AiRequest>,
    boundaries: &mut AttemptBoundaries,
    metrics: &mut PreparationMetrics,
) -> Option<Arc<AiRequest>> {
    let require_affinity = request_requires_affinity(provider_request);
    let mut continuation_fallback = None;
    // 完整历史已恢复；关闭原生续接只跳过上游优化，不影响本地父链与缓存。
    if compact || thinking_replayed || !use_previous_response_id {
        if crate::router::parent_id_from_request(provider_request).is_some() {
            crate::router::clear_previous_response_id(Arc::make_mut(provider_request));
        }
    } else {
        continuation
            .prepare(
                principal,
                ContinuationTarget {
                    namespace: target_namespace,
                    prefix: lineage
                        .prefix_view()
                        .filter(|view| view.matches_request(provider_request)),
                    protocol: egress,
                    actual_model,
                    allow_ephemeral_response: allow_responses_websocket
                        && transport_preference != TransportPreference::HttpOnly
                        && require_affinity,
                },
                lineage.generation_parent_target(),
                provider_request,
                &mut continuation_fallback,
            )
            .await;
        if let Some(full) = &continuation_fallback {
            let trimmed = full
                .items
                .len()
                .saturating_sub(provider_request.items.len());
            boundaries.trim_continuation_prefix(full.items.len(), provider_request.items.len());
            metrics.continuation_used = true;
            metrics.continuation_trimmed_items = trimmed;
        }
    }
    continuation_fallback
}

pub(crate) fn project_session_metadata(
    metadata: &mut BTreeMap<String, serde_json::Value>,
    principal: &Principal,
    canonical_request: &AiRequest,
    lineage: &SealedTurnLineage,
    model_turn_id: &str,
    target_key: &str,
) -> String {
    let session_affinity =
        crate::generation_chain::generation_session_fingerprint(canonical_request);
    // A client session can span independent Generation Chain roots. Prefer its
    // canonical fingerprint for transport reuse; a new root or request
    // correlation must not discard an otherwise matching socket. This key is
    // still namespaced by Principal and Target, and the pool separately checks
    // credentials, plugin identity, effective proxy, and handshake identity.
    let affinity = namespace_fingerprint(&(
        principal.continuation_key(),
        target_key,
        session_affinity
            .as_deref()
            .or_else(|| lineage.client_conversation().map(|c| c.id.as_str()))
            .or(lineage.generation_root_id())
            .unwrap_or(model_turn_id),
    ));
    lineage.project_vendor_metadata(metadata, principal, target_key);
    metadata.insert(
        "transport_affinity".into(),
        serde_json::Value::String(affinity.clone()),
    );
    affinity
}

#[allow(clippy::too_many_arguments)]
fn assemble_transport_and_vendor_metadata(
    principal: &Principal,
    canonical_request: &AiRequest,
    provider_request: &AiRequest,
    continuation_fallback: Option<&Arc<AiRequest>>,
    lineage: &SealedTurnLineage,
    model_turn_id: &str,
    target_key: &str,
    compact: bool,
    supports_tool_feedback: bool,
    tool_feedback_alias: Option<&str>,
    transport_preference: TransportPreference,
    ingress: Option<ProtocolId>,
    protocol_hint: &str,
    egress_base_url: &str,
    metrics: &mut PreparationMetrics,
) -> (String, BTreeMap<String, serde_json::Value>) {
    let mut metadata = BTreeMap::new();
    if let Some(alias) = tool_feedback_alias
        && !compact
        && supports_tool_feedback
        && !provider_request
            .tools
            .iter()
            .flatten()
            .any(|tool| tool.name == alias)
        && !continuation_fallback
            .iter()
            .flat_map(|r| r.tools.iter().flatten())
            .any(|tool| tool.name == alias)
    {
        metadata.insert(
            stravia_vendor_sdk::tool_feedback::OPTION.into(),
            alias.into(),
        );
    }
    let websocket_affinity = project_session_metadata(
        &mut metadata,
        principal,
        canonical_request,
        lineage,
        model_turn_id,
        target_key,
    );
    for (key, identifier) in [
        (
            "parent_transport_affinity",
            canonical_request.parameters.session.parent_id.as_deref(),
        ),
        (
            "parent_thread_transport_affinity",
            canonical_request.parameters.session.parent_id.as_deref(),
        ),
        (
            "forked_from_thread_transport_affinity",
            canonical_request
                .parameters
                .session
                .forked_from_id
                .as_deref(),
        ),
        (
            "context_window_transport_affinity",
            canonical_request
                .parameters
                .session
                .context_window_id
                .as_deref(),
        ),
    ] {
        if let Some(identifier) = identifier.filter(|value| !value.is_empty()) {
            let scoped = scoped_session_transport_affinity(principal, target_key, identifier);
            // 非分叉自指（forked_from_id 与当前线程同源）不写入，避免轨迹轮换 transport_affinity 后误判为显式分叉。
            if key == "forked_from_thread_transport_affinity" && scoped == websocket_affinity {
                metrics.self_reference_fork_stripped = true;
                continue;
            }
            metadata.insert(key.into(), serde_json::Value::String(scoped));
        }
    }
    metadata.insert(
        TRANSPORT_PREFERENCE_METADATA_KEY.into(),
        serde_json::Value::String(transport_preference.as_metadata_value().into()),
    );
    if let Some(ingress) = ingress {
        metadata.insert(
            "ingress_protocol".into(),
            serde_json::Value::String(ingress.to_string()),
        );
    }
    if !protocol_hint.is_empty() {
        metadata.insert(
            "egress_protocol".into(),
            serde_json::Value::String(protocol_hint.to_owned()),
        );
    }
    if !egress_base_url.is_empty() {
        metadata.insert(
            "egress_base_url".into(),
            serde_json::Value::String(egress_base_url.to_owned()),
        );
    }
    (websocket_affinity, metadata)
}

// Chat 的 reasoning_content 与 Gemini 延迟签名之前的思考都解为无签名 Thinking。
// 在出站副本上区分两者；恢复的历史以条目实际来源为准，不能用本次入口覆盖。
fn project_chat_reasoning_for_gemini(request: &mut AiRequest) -> bool {
    let ingress = request
        .meta
        .source_protocol
        .map(|endpoint| endpoint.protocol);
    let mut changed = false;
    for item in &mut request.items {
        if item.role != Role::Assistant || !matches!(&item.content, MessageContent::Blocks(_)) {
            continue;
        }
        let origin = ThinkingSource::from_item(item)
            .map(|source| source.protocol.and_then(|id| id.protocol()))
            .unwrap_or(ingress);
        if origin != Some(Protocol::OpenAICompatible) {
            continue;
        }
        let MessageContent::Blocks(blocks) = &mut item.content else {
            unreachable!()
        };
        for block in blocks {
            if let ContentBlock::Thinking {
                thinking,
                signature: None,
            } = block
                && !thinking.is_empty()
            {
                *block = ContentBlock::Reasoning {
                    summary: Vec::new(),
                    content: vec![std::mem::take(thinking)],
                    encrypted_content: None,
                };
                changed = true;
            }
        }
    }
    changed
}

fn item_has_thinking(item: &AiItem) -> bool {
    matches!(&item.content, MessageContent::Blocks(blocks) if blocks.iter().any(|block| {
        matches!(
            block,
            ContentBlock::Thinking { .. }
                | ContentBlock::Reasoning { .. }
                | ContentBlock::RedactedThinking { .. }
        )
    }))
}

/// 只改出站副本；在续接、压缩和插件派发前逐载荷核验签发域，并收集结构化度量。
fn prepare_protected_reasoning_with_metrics(
    request: &mut AiRequest,
    source: &ThinkingSource,
    boundaries: Option<&mut AttemptBoundaries>,
    metrics: &mut PreparationMetrics,
) -> Result<bool, &'static str> {
    let gemini =
        source.protocol.as_ref().and_then(|id| id.protocol()) == Some(Protocol::GoogleGemini);
    let (leading, projected) = project_instructions(&request.items);
    let leading = leading.len();
    for (original, item) in request.items[leading..].iter().zip(projected) {
        // 只拦截回放会转成正文或移除的指令块；原生多模态能力由出口判断。
        if matches!(original.role, Role::System | Role::Developer)
            && !original.is_configuration_update()
            && item_has_thinking(original)
        {
            item?;
        }
    }
    // 必须先于剥签：不要将上次已剥签的块误认作原本无签名的 Chat 明文，也不改变其序号。
    let projected = gemini
        && !request
            .meta
            .vendor
            .egress
            .contains_key(STRIPPED_THINKING_ORDINALS)
        && project_chat_reasoning_for_gemini(request);
    metrics.chat_reasoning_projected_for_gemini = projected;
    let track_removals = boundaries
        .as_deref()
        .is_some_and(AttemptBoundaries::has_map);
    let mut removed = Vec::new();
    let mut removed_items = 0usize;
    let stripped_blocks = Cell::new(0usize);
    let changed = stravia_protocol_codec::transform::prepare_thinking_replay_with_removals(
        request,
        |item, block| {
            let keep = source.provenance(item, block) == ThinkingProvenance::Own;
            if !keep {
                stripped_blocks.set(stripped_blocks.get() + 1);
            }
            keep
        },
        |index| {
            removed_items += 1;
            if track_removals {
                removed.push(index);
            }
        },
    );
    metrics.thinking_blocks_stripped = stripped_blocks.get();
    metrics.thinking_items_removed = removed_items;
    if let Some(boundaries) = boundaries {
        boundaries.record_removed_items(&removed);
    }
    // 插件仍按原角色计步；把边界系在幸存条目上，后续切片或裁剪不依赖绝对索引。
    if changed {
        let anchored = preserve_inline_boundary_count(&mut request.items[leading..])?;
        metrics.inline_boundary_preserved = anchored > 0;
    }
    Ok(changed || projected)
}

#[cfg(test)]
pub(super) fn prepare_protected_reasoning(
    request: &mut AiRequest,
    source: &ThinkingSource,
    boundaries: Option<&mut AttemptBoundaries>,
) -> Result<bool, &'static str> {
    let mut metrics = PreparationMetrics::default();
    prepare_protected_reasoning_with_metrics(request, source, boundaries, &mut metrics)
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use stravia_runtime_contract::protocol::ids::{
        ANTHROPIC_MESSAGES_2023_06_01, GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
        OPEN_RESPONSES_2026_04_24, OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
    };
    use stravia_runtime_contract::protocol::ir::instructions::INLINE_BOUNDARY;
    use stravia_runtime_contract::protocol::ir::{ConfigurationUpdate, ReasoningConfig, Verbosity};

    struct StubContinuation {
        trim_to_tail: Option<usize>,
    }

    #[async_trait]
    impl ContinuationLookup for StubContinuation {
        async fn preferred_target(
            &self,
            _principal: &Principal,
            _request: &AiRequest,
        ) -> Option<String> {
            None
        }

        async fn prepare(
            &self,
            _principal: &Principal,
            _target: ContinuationTarget<'_>,
            _parent_target: &crate::router::GenerationParentTarget,
            request: &mut Arc<AiRequest>,
            fallback: &mut Option<Arc<AiRequest>>,
        ) -> Option<String> {
            if let Some(keep_tail) = self.trim_to_tail
                && request.items.len() > keep_tail
            {
                *fallback = Some(Arc::clone(request));
                let start = request.items.len() - keep_tail;
                let request_mut = Arc::make_mut(request);
                request_mut.items = request_mut.items.split_off(start);
                crate::router::stamp_previous_response_id(request_mut, "upstream_prev_1");
                return Some("upstream_prev_1".to_owned());
            }
            None
        }
    }

    async fn test_gateway() -> (tempfile::TempDir, crate::Gateway) {
        let dir = tempfile::tempdir().expect("tempdir");
        let gateway = crate::Gateway::new(crate::config::GatewayConfig {
            data_dir: dir.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .expect("gateway");
        (dir, gateway)
    }

    async fn seal_test_lineage(
        gateway: &crate::Gateway,
        principal: &Principal,
        request: &mut Arc<AiRequest>,
    ) -> SealedTurnLineage {
        let (sealed, ()) =
            crate::generation_chain::TurnLineage::for_generation(principal, None, None, Vec::new())
                .seal_before_redaction(request, &gateway.compaction, principal, async |_| {
                    Ok::<(), crate::model_turn::ModelTurnError>(())
                })
                .await
                .expect("seal lineage");
        sealed
    }

    fn user_item(text: &str) -> AiItem {
        AiItem {
            role: Role::User,
            content: MessageContent::Text(Arc::new(text.into())),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }
    }

    fn system_item(text: &str) -> AiItem {
        AiItem {
            role: Role::System,
            content: MessageContent::Text(Arc::new(text.into())),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }
    }

    #[tokio::test]
    async fn ordered_pipeline_applies_config_updates_projects_gemini_strips_foreign_thinking_and_preserves_inline_boundary()
     {
        let (_dir, gateway) = test_gateway().await;
        let principal = Principal::new("owner");
        let foreign_source = ThinkingSource {
            namespace: "other-provider:claude".into(),
            protocol: Some(ANTHROPIC_MESSAGES_2023_06_01.into()),
            actual_model: "claude".into(),
            target_id: "other-provider:claude".into(),
            authority: Some("authority-claude".into()),
            issued: Vec::new(),
        };
        let target_source = ThinkingSource {
            namespace: "gemini-provider:gemini-2.5-pro".into(),
            protocol: Some(GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA.into()),
            actual_model: "gemini-2.5-pro".into(),
            target_id: "gemini-provider:gemini-2.5-pro".into(),
            authority: Some("authority-gemini".into()),
            issued: Vec::new(),
        };

        // 构造包含：
        // 0: 仅含异域 redacted thinking（剥签后整条移除）
        // 1: 紧随其后的对话内 system 指令（必须被锚定 __stravia_inline_instruction）
        // 2: Chat 明文无签名 Thinking（在 Gemini 下必须先于剥签投影为 Reasoning）
        // 3: 异域签名 Thinking（剥签并记录 STRIPPED_THINKING_ORDINALS）
        // 4: configuration_update（非 OpenResponses 必须生效并从 items 剥离）
        let mut redacted = AiItem {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![ContentBlock::RedactedThinking {
                data: "cipher-foreign".into(),
            }]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        };
        foreign_source.stamp_item(&mut redacted);

        let chat_plaintext = AiItem {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![ContentBlock::Thinking {
                thinking: "chat-plain".into(),
                signature: None,
            }]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        };

        let mut signed_foreign = AiItem {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![ContentBlock::Thinking {
                thinking: "foreign-thought".into(),
                signature: Some("sig-foreign".into()),
            }]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        };
        foreign_source.stamp_item(&mut signed_foreign);

        let config_update = AiItem::configuration_update(ConfigurationUpdate {
            verbosity: Some(Verbosity::High),
            reasoning: Some(ReasoningConfig {
                level: Some(ThinkingLevel::High),
                ..Default::default()
            }),
            ..Default::default()
        });

        let mut request = AiRequest::new(
            "route-model",
            vec![
                redacted,
                system_item("mid-conversation instruction"),
                chat_plaintext,
                signed_foreign,
                config_update,
                user_item("continue"),
            ],
        );
        request.meta.source_protocol = Some(OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1);
        crate::router::stamp_previous_response_id(&mut request, "stale_parent");
        let mut canonical = Arc::new(request);

        let lineage = seal_test_lineage(&gateway, &principal, &mut canonical).await;
        let continuation = StubContinuation {
            trim_to_tail: Some(1),
        };
        let protocol_identity: ProtocolIdentity = GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA.into();
        let metadata_model = ProviderModelMetadata::default();
        let thinking_map = Vec::new();

        let prepared = AttemptRequestPreparer::new(AttemptPreparationInput {
            gateway: &gateway,
            continuation: &continuation,
            principal: &principal,
            canonical_request: &canonical,
            provider_request: Arc::clone(&canonical),
            lineage: &lineage,
            model_turn_id: "turn-1",
            target_key: "gemini-provider:gemini-2.5-pro",
            target_provider_id: "gemini-provider",
            supplier_id: "google",
            actual_model: "gemini-2.5-pro",
            target_namespace: "gemini-provider:gemini-2.5-pro",
            thinking_source: &target_source,
            thinking_level_map: &thinking_map,
            canonical_model_metadata: &metadata_model,
            requested_thinking_level: Some(ThinkingLevel::Low),
            has_configuration_updates: true,
            ingress: Some(OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1),
            egress: Some(GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA),
            protocol_identity: Some(&protocol_identity),
            protocol_hint: GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA.protocol.as_str(),
            egress_base_url: "https://generativelanguage.googleapis.com",
            compact: false,
            use_previous_response_id: true,
            allow_responses_websocket: true,
            transport_preference: TransportPreference::Automatic,
            supports_tool_feedback: false,
            tool_feedback_alias: None,
        })
        .prepare()
        .await
        .expect("prepare succeeds");

        // Step 1 & 2: configuration_update 已生效并被剥离。
        assert_eq!(prepared.request.parameters.verbosity, Some(Verbosity::High));
        assert!(prepared.metrics.config_updates_applied);
        assert_eq!(prepared.metrics.config_updates_removed, 1);
        assert!(
            prepared
                .request
                .items
                .iter()
                .all(|item| !item.is_configuration_update())
        );

        // Step 3: Gemini 投影先于剥签，异域块剥离并锚定 __stravia_inline_instruction 与 STRIPPED_THINKING_ORDINALS。
        assert!(prepared.metrics.chat_reasoning_projected_for_gemini);
        assert_eq!(prepared.metrics.thinking_blocks_stripped, 2);
        assert_eq!(prepared.metrics.thinking_items_removed, 1);
        assert!(prepared.metrics.thinking_replayed);
        assert!(prepared.metrics.inline_boundary_preserved);
        assert_eq!(
            prepared
                .request
                .meta
                .vendor
                .egress
                .get(STRIPPED_THINKING_ORDINALS),
            Some(&serde_json::json!([0]))
        );
        // 第 0 条 redacted 被删，新的第 0 条是对话内 system 指令，必须带 INLINE_BOUNDARY 标记。
        assert_eq!(prepared.request.items[0].role, Role::System);
        assert_eq!(
            prepared.request.items[0]
                .meta
                .as_ref()
                .and_then(|meta| meta.get(INLINE_BOUNDARY)),
            Some(&serde_json::Value::Bool(true))
        );
        // Chat 明文已投影为 Reasoning，未被误计入 STRIPPED_THINKING_ORDINALS。
        assert!(matches!(
            &prepared.request.items[1].content,
            MessageContent::Blocks(blocks)
                if matches!(blocks.as_slice(), [ContentBlock::Reasoning { content, encrypted_content: None, .. }] if content == &vec!["chat-plain".to_owned()])
        ));

        // Step 5: thinking_replayed == true 必须跳过原生续接并清空 previous_response_id。
        assert!(prepared.continuation_fallback.is_none());
        assert!(!prepared.metrics.continuation_used);
        assert_eq!(
            crate::router::parent_id_from_request(&prepared.request),
            None
        );

        gateway.shutdown().await;
    }

    #[tokio::test]
    async fn open_responses_preserves_config_updates_and_continuation_trims_with_fallback() {
        let (_dir, gateway) = test_gateway().await;
        let principal = Principal::new("owner");
        let source = ThinkingSource {
            namespace: "openai:gpt-5".into(),
            protocol: Some(OPEN_RESPONSES_2026_04_24.into()),
            actual_model: "gpt-5".into(),
            target_id: "openai:gpt-5".into(),
            authority: Some("authority-openai".into()),
            issued: Vec::new(),
        };
        let mut own_thinking = AiItem {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![ContentBlock::Reasoning {
                summary: vec!["s".into()],
                content: Vec::new(),
                encrypted_content: Some("enc-own".into()),
            }]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        };
        source.stamp_item(&mut own_thinking);

        let config_update = AiItem::configuration_update(ConfigurationUpdate {
            reasoning: Some(ReasoningConfig {
                level: Some(ThinkingLevel::Medium),
                ..Default::default()
            }),
            ..Default::default()
        });
        let request = AiRequest::new(
            "route-model",
            vec![
                user_item("turn 1"),
                own_thinking,
                config_update,
                user_item("turn 2"),
            ],
        );
        let mut canonical = Arc::new(request);
        let lineage = seal_test_lineage(&gateway, &principal, &mut canonical).await;
        let continuation = StubContinuation {
            trim_to_tail: Some(1),
        };
        let protocol_identity: ProtocolIdentity = OPEN_RESPONSES_2026_04_24.into();
        let metadata_model = ProviderModelMetadata::default();
        let thinking_map = Vec::new();

        let prepared = AttemptRequestPreparer::new(AttemptPreparationInput {
            gateway: &gateway,
            continuation: &continuation,
            principal: &principal,
            canonical_request: &canonical,
            provider_request: Arc::clone(&canonical),
            lineage: &lineage,
            model_turn_id: "turn-2",
            target_key: "openai:gpt-5",
            target_provider_id: "openai",
            supplier_id: "openai",
            actual_model: "gpt-5",
            target_namespace: "openai:gpt-5",
            thinking_source: &source,
            thinking_level_map: &thinking_map,
            canonical_model_metadata: &metadata_model,
            requested_thinking_level: None,
            has_configuration_updates: true,
            ingress: Some(OPEN_RESPONSES_2026_04_24),
            egress: Some(OPEN_RESPONSES_2026_04_24),
            protocol_identity: Some(&protocol_identity),
            protocol_hint: OPEN_RESPONSES_2026_04_24.protocol.as_str(),
            egress_base_url: "https://api.openai.com/v1",
            compact: false,
            use_previous_response_id: true,
            allow_responses_websocket: true,
            transport_preference: TransportPreference::Automatic,
            supports_tool_feedback: false,
            tool_feedback_alias: None,
        })
        .prepare()
        .await
        .expect("prepare succeeds");

        // OpenResponses 保留 configuration_update，不触发剥离；同域受保护推理也不触发 thinking_replayed。
        assert!(!prepared.metrics.config_updates_applied);
        assert_eq!(prepared.metrics.config_updates_removed, 0);
        assert!(!prepared.metrics.thinking_replayed);
        assert_eq!(prepared.metrics.thinking_blocks_stripped, 0);

        // Step 5: 原生续接裁剪前缀并保留完整 fallback。
        assert!(prepared.metrics.continuation_used);
        assert_eq!(prepared.metrics.continuation_trimmed_items, 3);
        assert_eq!(prepared.request.items.len(), 1);
        let fallback = prepared
            .continuation_fallback
            .as_ref()
            .expect("full fallback preserved");
        assert_eq!(fallback.items.len(), 4);
        assert!(fallback.items[2].is_configuration_update());
        assert_eq!(
            crate::router::parent_id_from_request(&prepared.request).as_deref(),
            Some("upstream_prev_1")
        );

        gateway.shutdown().await;
    }

    #[tokio::test]
    async fn self_reference_fork_is_stripped_while_distinct_fork_is_preserved() {
        let (_dir, gateway) = test_gateway().await;
        let principal = Principal::new("owner");
        let source = ThinkingSource {
            namespace: "p:m".into(),
            protocol: Some(OPEN_RESPONSES_2026_04_24.into()),
            actual_model: "m".into(),
            target_id: "p:m".into(),
            authority: Some("auth".into()),
            issued: Vec::new(),
        };
        let protocol_identity: ProtocolIdentity = OPEN_RESPONSES_2026_04_24.into();
        let metadata_model = ProviderModelMetadata::default();
        let thinking_map = Vec::new();
        let continuation = StubContinuation { trim_to_tail: None };

        // 自指分叉：forked_from_id 与 session.id 相同，必须剥离。
        let mut self_fork_req = AiRequest::new("route-model", vec![user_item("hi")]);
        self_fork_req.parameters.session.id = Some("thread-same".into());
        self_fork_req.parameters.session.forked_from_id = Some("thread-same".into());
        self_fork_req.parameters.session.parent_id = Some("parent-1".into());
        let mut self_fork_canonical = Arc::new(self_fork_req);
        let self_lineage = seal_test_lineage(&gateway, &principal, &mut self_fork_canonical).await;

        let self_prepared = AttemptRequestPreparer::new(AttemptPreparationInput {
            gateway: &gateway,
            continuation: &continuation,
            principal: &principal,
            canonical_request: &self_fork_canonical,
            provider_request: Arc::clone(&self_fork_canonical),
            lineage: &self_lineage,
            model_turn_id: "turn-self",
            target_key: "p:m",
            target_provider_id: "p",
            supplier_id: "openai",
            actual_model: "m",
            target_namespace: "p:m",
            thinking_source: &source,
            thinking_level_map: &thinking_map,
            canonical_model_metadata: &metadata_model,
            requested_thinking_level: None,
            has_configuration_updates: false,
            ingress: Some(OPEN_RESPONSES_2026_04_24),
            egress: Some(OPEN_RESPONSES_2026_04_24),
            protocol_identity: Some(&protocol_identity),
            protocol_hint: OPEN_RESPONSES_2026_04_24.protocol.as_str(),
            egress_base_url: "https://api.example.com",
            compact: false,
            use_previous_response_id: false,
            allow_responses_websocket: false,
            transport_preference: TransportPreference::HttpOnly,
            supports_tool_feedback: false,
            tool_feedback_alias: None,
        })
        .prepare()
        .await
        .expect("self fork prepare");

        assert!(self_prepared.metrics.self_reference_fork_stripped);
        assert!(
            !self_prepared
                .metadata
                .contains_key("forked_from_thread_transport_affinity")
        );
        assert!(
            self_prepared
                .metadata
                .contains_key("parent_transport_affinity")
        );
        assert_eq!(
            self_prepared.metadata.get("transport_affinity"),
            Some(&serde_json::Value::String(
                self_prepared.websocket_affinity.clone()
            ))
        );

        // 真正分叉：forked_from_id 与 session.id 不同，必须保留。
        let mut real_fork_req = AiRequest::new("route-model", vec![user_item("hi")]);
        real_fork_req.parameters.session.id = Some("thread-child".into());
        real_fork_req.parameters.session.forked_from_id = Some("thread-origin".into());
        let mut real_fork_canonical = Arc::new(real_fork_req);
        let real_lineage = seal_test_lineage(&gateway, &principal, &mut real_fork_canonical).await;

        let real_prepared = AttemptRequestPreparer::new(AttemptPreparationInput {
            gateway: &gateway,
            continuation: &continuation,
            principal: &principal,
            canonical_request: &real_fork_canonical,
            provider_request: Arc::clone(&real_fork_canonical),
            lineage: &real_lineage,
            model_turn_id: "turn-real",
            target_key: "p:m",
            target_provider_id: "p",
            supplier_id: "openai",
            actual_model: "m",
            target_namespace: "p:m",
            thinking_source: &source,
            thinking_level_map: &thinking_map,
            canonical_model_metadata: &metadata_model,
            requested_thinking_level: None,
            has_configuration_updates: false,
            ingress: Some(OPEN_RESPONSES_2026_04_24),
            egress: Some(OPEN_RESPONSES_2026_04_24),
            protocol_identity: Some(&protocol_identity),
            protocol_hint: OPEN_RESPONSES_2026_04_24.protocol.as_str(),
            egress_base_url: "https://api.example.com",
            compact: false,
            use_previous_response_id: false,
            allow_responses_websocket: false,
            transport_preference: TransportPreference::Automatic,
            supports_tool_feedback: false,
            tool_feedback_alias: None,
        })
        .prepare()
        .await
        .expect("real fork prepare");

        assert!(!real_prepared.metrics.self_reference_fork_stripped);
        assert_eq!(
            real_prepared
                .metadata
                .get("forked_from_thread_transport_affinity"),
            Some(&serde_json::Value::String(
                scoped_session_transport_affinity(&principal, "p:m", "thread-origin")
            ))
        );

        gateway.shutdown().await;
    }

    #[tokio::test]
    async fn inline_boundary_preserved_is_false_when_stripping_without_mid_conversation_instructions()
     {
        let (_dir, gateway) = test_gateway().await;
        let principal = Principal::new("owner");
        let foreign_source = ThinkingSource {
            namespace: "other:claude".into(),
            protocol: Some(ANTHROPIC_MESSAGES_2023_06_01.into()),
            actual_model: "claude".into(),
            target_id: "other:claude".into(),
            authority: Some("authority-claude".into()),
            issued: Vec::new(),
        };
        let target_source = ThinkingSource {
            namespace: "openai:gpt-5".into(),
            protocol: Some(OPEN_RESPONSES_2026_04_24.into()),
            actual_model: "gpt-5".into(),
            target_id: "openai:gpt-5".into(),
            authority: Some("authority-openai".into()),
            issued: Vec::new(),
        };
        let mut signed_foreign = AiItem {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![ContentBlock::Thinking {
                thinking: "foreign-thought".into(),
                signature: Some("sig-foreign".into()),
            }]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        };
        foreign_source.stamp_item(&mut signed_foreign);
        // 仅含前导 system 指令，无任何对话内 system/developer 指令。
        let request = AiRequest::new(
            "route-model",
            vec![
                system_item("leading system prompt"),
                user_item("q1"),
                signed_foreign,
                user_item("q2"),
            ],
        );
        let mut canonical = Arc::new(request);
        let lineage = seal_test_lineage(&gateway, &principal, &mut canonical).await;
        let continuation = StubContinuation { trim_to_tail: None };
        let protocol_identity: ProtocolIdentity = OPEN_RESPONSES_2026_04_24.into();
        let metadata_model = ProviderModelMetadata::default();
        let thinking_map = Vec::new();

        let prepared = AttemptRequestPreparer::new(AttemptPreparationInput {
            gateway: &gateway,
            continuation: &continuation,
            principal: &principal,
            canonical_request: &canonical,
            provider_request: Arc::clone(&canonical),
            lineage: &lineage,
            model_turn_id: "turn-no-inline",
            target_key: "openai:gpt-5",
            target_provider_id: "openai",
            supplier_id: "openai",
            actual_model: "gpt-5",
            target_namespace: "openai:gpt-5",
            thinking_source: &target_source,
            thinking_level_map: &thinking_map,
            canonical_model_metadata: &metadata_model,
            requested_thinking_level: None,
            has_configuration_updates: false,
            ingress: Some(OPEN_RESPONSES_2026_04_24),
            egress: Some(OPEN_RESPONSES_2026_04_24),
            protocol_identity: Some(&protocol_identity),
            protocol_hint: OPEN_RESPONSES_2026_04_24.protocol.as_str(),
            egress_base_url: "https://api.openai.com/v1",
            compact: false,
            use_previous_response_id: false,
            allow_responses_websocket: false,
            transport_preference: TransportPreference::HttpOnly,
            supports_tool_feedback: false,
            tool_feedback_alias: None,
        })
        .prepare()
        .await
        .expect("prepare succeeds");

        assert!(prepared.metrics.thinking_replayed);
        assert_eq!(prepared.metrics.thinking_blocks_stripped, 1);
        assert!(!prepared.metrics.inline_boundary_preserved);

        gateway.shutdown().await;
    }
}
