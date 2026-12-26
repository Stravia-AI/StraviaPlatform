use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Result;
use http::header::{HeaderMap, HeaderValue};
use serde_json::Value;

use stravia_runtime_contract::protocol::ir::AiRequest;
use stravia_runtime_contract::protocol::ir::request::AiItem;
use stravia_runtime_contract::protocol::ir::request::ContentBlock;
use stravia_runtime_contract::protocol::ir::request::MediaSource;
use stravia_runtime_contract::protocol::ir::request::MessageContent;
use stravia_runtime_contract::protocol::ir::request::Role;
use stravia_runtime_contract::protocol::ir::request::ToolChoice;
use stravia_runtime_contract::protocol::ir::request::ToolResultContentKind;
use stravia_runtime_contract::protocol::ir::{
    CacheControl, CacheRetention, CacheTtl, NativeTool, NativeToolKind, ParameterReset,
    ReasoningSummary, ServiceTier, native_tool_to_anthropic,
};

/// 先于工具裁剪和快照复用。Developer 是编码器已有的原位提醒标记，
/// 留到合并相邻轮次后才转成 user，避免指令混入前一条用户消息。
pub fn apply_instruction_capability(
    request: &mut AiRequest,
    capability: stravia_runtime_contract::protocol::ids::MidConversationSystem,
) -> Result<(), &'static str> {
    apply_instruction_capability_with_downgraded_count(request, capability).map(|_| ())
}

/// 与 [`apply_instruction_capability`] 等价，并返回实际会由 Anthropic 编码器原位降级为
/// `<system-reminder>` 用户消息的非前导对话内指令条数。
pub fn apply_instruction_capability_with_downgraded_count(
    request: &mut AiRequest,
    capability: stravia_runtime_contract::protocol::ids::MidConversationSystem,
) -> Result<usize, &'static str> {
    use stravia_runtime_contract::protocol::ids::MidConversationSystem;
    use stravia_runtime_contract::protocol::ir::instructions::{
        leading_count, project_instructions,
    };

    let leading = leading_count(&request.items);
    if capability == MidConversationSystem::NativeWithClearAt {
        let downgraded = request.items[leading..]
            .iter()
            .filter(|item| item.role == Role::Developer && !item.is_configuration_update())
            .count();
        return Ok(downgraded);
    }
    let downgrade = capability == MidConversationSystem::UserReminder;
    let mut downgraded = 0usize;
    for item in &mut request.items[leading..] {
        if item.is_configuration_update() {
            continue;
        }
        if item.role == Role::System {
            if downgrade {
                item.role = Role::Developer;
                downgraded += 1;
            }
            if let Some(meta) = &mut item.meta {
                meta.remove_extension("__stravia_anthropic_clear_at")?;
            }
        } else if item.role == Role::Developer {
            downgraded += 1;
        }
    }
    let ingress = &mut request.meta.vendor.ingress;
    if let Some(messages) = ingress
        .get_mut("__anthropic_raw_messages")
        .and_then(Value::as_array_mut)
    {
        // 一个 user 快照可能展开为多个工具结果，不能按消息下标配对。
        // 只按指令的出现顺序更新快照，保留其它块的 cache_control 和 is_error。
        let (_, projected) = project_instructions(&request.items);
        let mut instructions = projected.filter(|item| {
            !item
                .as_ref()
                .is_ok_and(|item| item.role == item.source.role)
        });
        for message in messages {
            if message["role"] != "system" {
                continue;
            }
            if downgrade {
                let item = instructions
                    .next()
                    .ok_or("Anthropic instruction snapshot mismatch")??;
                *message = serde_json::json!({"role":"user", "content":item.content.as_ref()});
            } else if let Some(object) = message.as_object_mut() {
                object.remove("clear_at");
            }
        }
        if downgrade && instructions.next().transpose()?.is_some() {
            return Err("Anthropic instruction snapshot mismatch");
        }
    }
    Ok(downgraded)
}

pub struct AnthropicEncoder;

impl AnthropicEncoder {
    pub(crate) fn encode_request(&self, mut req: AiRequest) -> Result<(Value, HeaderMap)> {
        req.normalize_parameters();
        anyhow::ensure!(req.parameters.compaction.is_none() && !req.items.iter().any(|item| item.is_compaction() || item.is_compaction_trigger() || matches!(&item.content, MessageContent::Blocks(blocks) if blocks.iter().any(|block| matches!(block, ContentBlock::Compaction { .. } | ContentBlock::CompactionTrigger {})))), "Anthropic compaction is unsupported");
        let strict_budget_exceeded = strict_budget_exceeded(&req);
        let leading = crate::codec::project_inline_text(&mut req.items, true)?;
        let ingress = &mut req.meta.vendor.ingress;
        let supplied_tool_ids = if ingress.contains_key("__anthropic_raw_messages") {
            HashSet::new()
        } else {
            supplied_anthropic_tool_ids(&req.items)
        };

        // ── System ────────────────────────────────────────────────────────────
        // Prefer __anthropic_raw_system (preserves cache_control) if present.
        let system_val: Option<Value> = if let Some(v) = ingress.remove("__anthropic_raw_system") {
            Some(v)
        } else {
            let mut system_text = req.instructions.take().unwrap_or_default();
            for msg in &mut req.items[..leading] {
                if !system_text.is_empty() {
                    system_text.push('\n');
                }
                append_system_content(
                    &mut system_text,
                    std::mem::replace(&mut msg.content, MessageContent::Blocks(Vec::new())),
                );
            }
            if system_text.is_empty() {
                None
            } else {
                Some(Value::String(system_text))
            }
        };

        // ── Messages ──────────────────────────────────────────────────────────
        // Prefer __anthropic_raw_messages (preserves cache_control / exotic
        // blocks) if present; otherwise reconstruct from Message.
        let messages_val: Value = if let Some(v) = ingress.remove("__anthropic_raw_messages") {
            project_native_anthropic_media(v)
        } else {
            let mut generated_tool_id_seq = 0;
            let mut raw_messages = Vec::new();
            for msg in req.items.into_iter().skip(leading) {
                raw_messages.push(encode_message(
                    msg,
                    &mut generated_tool_id_seq,
                    &supplied_tool_ids,
                )?);
            }
            Value::Array(normalize_anthropic_messages(raw_messages))
        };

        // Messages 必须携带 max_tokens；已知型号上限由目标适配层填入，
        // 未知时沿用 omp 的 64,000 回退，不把上下文窗口当作输出上限。
        let auto_output_limit = req.generation.max_tokens.is_none()
            || req
                .meta
                .vendor
                .egress
                .remove(crate::codec::thinking::ANTHROPIC_AUTO_OUTPUT_LIMIT_EGRESS_KEY)
                .and_then(|value| value.as_bool())
                == Some(true);
        let hard_output_limit = req
            .meta
            .vendor
            .egress
            .remove(crate::codec::thinking::ANTHROPIC_HARD_OUTPUT_LIMIT_EGRESS_KEY)
            .and_then(|value| u32::try_from(value.as_u64()?).ok());
        let model_name = req.model.clone();
        let anthropic_caps =
            extract_anthropic_capabilities(&model_name, &mut req.meta.vendor.egress);
        let mut max_tokens = req
            .generation
            .max_tokens
            .unwrap_or(stravia_runtime_contract::protocol::ir::DEFAULT_MAX_OUTPUT_TOKENS);

        let mut body = object([
            ("model", Value::String(req.model)),
            ("messages", messages_val),
            ("stream", Value::Bool(req.stream.enabled)),
            ("max_tokens", max_tokens.into()),
        ]);

        let obj = body.as_object_mut().unwrap();

        if let Some(sv) = system_val {
            obj.insert("system".into(), sv);
        }
        if let Some(t) = req.generation.temperature {
            obj.insert("temperature".into(), t.into());
        }
        if let Some(p) = req.generation.top_p {
            obj.insert("top_p".into(), p.into());
        }

        // ── Tools ─────────────────────────────────────────────────────────────
        let has_tools = req.tools.is_some();
        let container = req
            .parameters
            .native_tools
            .iter()
            .find_map(|tool| match tool {
                NativeTool::CodeExecution(tool) => tool.container.as_ref(),
                _ => None,
            });
        if let Some(container) = container {
            obj.insert("container".into(), container.clone().into());
        }
        let mut tools_val: Vec<Value> = req
            .tools
            .unwrap_or_default()
            .into_iter()
            .map(|t| {
                let strict = t
                    .strict
                    .filter(|strict| !*strict || !strict_budget_exceeded);
                let mut entry = object([
                    ("name", Value::String(t.name)),
                    ("input_schema", t.parameters),
                ]);
                if let Some(description) = t.description {
                    entry
                        .as_object_mut()
                        .unwrap()
                        .insert("description".into(), description.into());
                }
                if let Some(strict) = strict {
                    entry
                        .as_object_mut()
                        .unwrap()
                        .insert("strict".into(), strict.into());
                }
                if let Some(defer_loading) = t.defer_loading {
                    entry
                        .as_object_mut()
                        .unwrap()
                        .insert("defer_loading".into(), defer_loading.into());
                }
                entry
            })
            .collect();
        tools_val.extend(
            req.parameters
                .native_tools
                .iter()
                .filter_map(native_tool_to_anthropic),
        );
        if (has_tools && !req.parameters.resets(ParameterReset::NativeTools))
            || !tools_val.is_empty()
        {
            obj.insert("tools".into(), Value::Array(tools_val));
        }

        // ── Tool choice ───────────────────────────────────────────────────────
        if let Some(tc) = req.tool_choice
            && let Some(mapped) = tool_choice_for_anthropic(tc)
        {
            obj.insert("tool_choice".into(), mapped);
        }
        if let Some(parallel) = req.parallel_tool_calls {
            let choice = obj
                .entry("tool_choice")
                .or_insert_with(|| serde_json::json!({"type": "auto"}));
            if choice["type"] != "none" {
                choice
                    .as_object_mut()
                    .unwrap()
                    .insert("disable_parallel_tool_use".into(), (!parallel).into());
            }
        }
        if let Some(stop) = req.generation.stop {
            obj.insert("stop_sequences".into(), serde_json::to_value(stop)?);
        }

        let mut output_config = serde_json::Map::new();
        if let Some(stravia_runtime_contract::protocol::ir::ResponseFormat::JsonSchema {
            schema,
            ..
        }) = req.response_format
        {
            output_config.insert(
                "format".into(),
                serde_json::json!({"type": "json_schema", "schema": schema}),
            );
        }
        if let Some(mut thinking) = encode_thinking(
            &model_name,
            &req.reasoning,
            &anthropic_caps,
            auto_output_limit,
            hard_output_limit,
            &mut max_tokens,
            &mut output_config,
        )? {
            if !matches!(
                thinking.get("type").and_then(Value::as_str),
                Some("disabled" | "between_tools")
            ) && let Some(summary) = req.reasoning.summary
            {
                thinking["display"] = match summary {
                    ReasoningSummary::None => "omitted",
                    ReasoningSummary::Auto
                    | ReasoningSummary::Concise
                    | ReasoningSummary::Detailed => "summarized",
                }
                .into();
            }
            obj.insert("thinking".into(), thinking);
        }
        obj.insert("max_tokens".into(), max_tokens.into());

        if !output_config.is_empty() {
            obj.insert("output_config".into(), Value::Object(output_config));
        }

        // ── Extra fields ──────────────────────────────────────────────────────
        if let Some(retention) = req.parameters.cache.retention {
            let ttl = match retention {
                CacheRetention::Default => "5m",
                CacheRetention::Extended => "1h",
            };
            obj.insert(
                "cache_control".into(),
                serde_json::json!({"type": "ephemeral", "ttl": ttl}),
            );
        }
        if req.meta.source_protocol
            == Some(stravia_runtime_contract::protocol::ids::ANTHROPIC_MESSAGES_2023_06_01)
            && let Some(context) = req.meta.vendor.ingress.remove("__anthropic_context_edits")
        {
            anyhow::ensure!(
                !context
                    .get("edits")
                    .and_then(Value::as_array)
                    .is_some_and(|edits| edits.iter().any(|edit| edit
                        .get("type")
                        .and_then(Value::as_str)
                        .is_some_and(|kind| kind.starts_with("compact_")))),
                "Anthropic compaction edits are unsupported"
            );
            obj.insert("context_management".into(), context);
        }
        if let Some(tier) = req.parameters.service_tier.and_then(|tier| match tier {
            ServiceTier::Auto => Some("auto"),
            ServiceTier::Default => Some("standard_only"),
            ServiceTier::Flex | ServiceTier::Priority => None,
        }) {
            obj.insert("service_tier".into(), tier.into());
        }
        if let Some(v) = req.parameters.top_k {
            obj.insert("top_k".into(), v.into());
        }
        if let Some(user_id) = req.parameters.end_user_id {
            obj.insert("metadata".into(), serde_json::json!({"user_id": user_id}));
        }

        crate::codec::control_projection::project_request(
            &mut body,
            crate::codec::control_projection::Family::Anthropic,
        );
        let needs_clear_at = validate_anthropic_payload(&body)?;

        let mut headers = HeaderMap::new();
        if needs_clear_at {
            headers.insert(
                "anthropic-beta",
                HeaderValue::from_static("mid-conversation-system-clear-at-2026-08-21"),
            );
        }
        headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));

        Ok((body, headers))
    }

    pub(crate) fn egress_path(&self, _model: &str, _stream: bool) -> String {
        "/v1/messages".to_string()
    }
}

// ── tool_choice helpers ───────────────────────────────────────────────────────

fn object<const N: usize>(entries: [(&str, Value); N]) -> Value {
    Value::Object(
        entries
            .into_iter()
            .map(|(key, value)| (key.into(), value))
            .collect(),
    )
}

fn text_block(text: String) -> Value {
    object([
        ("type", Value::String("text".into())),
        ("text", Value::String(text)),
    ])
}

fn append_system_content(target: &mut String, content: MessageContent) {
    let mut append = |text| {
        let text = Arc::unwrap_or_clone(text);
        if target.is_empty() {
            *target = text;
        } else {
            target.push_str(&text);
        }
    };
    match content {
        MessageContent::Text(text) => append(text),
        MessageContent::Blocks(blocks) => {
            for block in blocks {
                if let ContentBlock::Text { text, .. } = block {
                    append(text);
                }
            }
        }
    }
}

/// Compilation limits are aggregate request limits. Relax strict mode, never
/// the user's schema, when a known limit is exceeded.
fn strict_budget_exceeded(request: &AiRequest) -> bool {
    let tools = request.tools.as_deref().unwrap_or_default();
    let native_count = request
        .parameters
        .native_tools
        .iter()
        .filter(|tool| {
            matches!(
                tool,
                NativeTool::WebSearch(_) | NativeTool::CodeExecution(_)
            )
        })
        .count();
    let tool_count = tools.len() + native_count;
    if tool_count > 20 {
        return true;
    }
    let mut optional = 0;
    let mut unions = 0;
    for tool in tools {
        count_schema_budget(&tool.parameters, &mut optional, &mut unions);
    }
    if let Some(stravia_runtime_contract::protocol::ir::ResponseFormat::JsonSchema {
        schema, ..
    }) = &request.response_format
    {
        count_schema_budget(schema, &mut optional, &mut unions);
    }
    optional > 24 || unions > 16
}

fn count_schema_budget(schema: &Value, optional: &mut usize, unions: &mut usize) {
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        let required = schema.get("required").and_then(Value::as_array);
        *optional += properties
            .keys()
            .filter(|name| {
                !required.is_some_and(|required| {
                    required
                        .iter()
                        .any(|value| value.as_str() == Some(name.as_str()))
                })
            })
            .count();
    }
    for key in ["anyOf", "oneOf"] {
        *unions += schema
            .get(key)
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
    }
    schema_children(schema, |child| count_schema_budget(child, optional, unions));
}

fn schema_children<'a>(schema: &'a Value, mut visit: impl FnMut(&'a Value)) {
    for key in [
        "properties",
        "$defs",
        "$def",
        "definitions",
        "patternProperties",
        "dependentSchemas",
    ] {
        if let Some(children) = schema.get(key).and_then(Value::as_object) {
            for child in children.values() {
                visit(child);
            }
        }
    }
    for key in [
        "items",
        "additionalProperties",
        "contains",
        "not",
        "if",
        "then",
        "else",
        "propertyNames",
        "unevaluatedProperties",
    ] {
        if let Some(child) = schema.get(key) {
            if let Some(items) = child.as_array() {
                for item in items {
                    visit(item);
                }
            } else {
                visit(child);
            }
        }
    }
    for key in ["anyOf", "allOf", "oneOf", "prefixItems"] {
        if let Some(children) = schema.get(key).and_then(Value::as_array) {
            for child in children {
                visit(child);
            }
        }
    }
}

fn extract_anthropic_capabilities(
    model: &str,
    egress: &mut std::collections::HashMap<String, Value>,
) -> crate::codec::thinking::AnthropicThinkingCapabilities {
    use crate::codec::thinking::{
        ANTHROPIC_CAPABILITIES_EGRESS_KEY, ANTHROPIC_EFFORTS_EGRESS_KEY,
        AnthropicThinkingCapabilities,
    };
    let declared_efforts: Option<Vec<String>> = egress
        .remove(ANTHROPIC_EFFORTS_EGRESS_KEY)
        .and_then(|value| value.as_array().cloned())
        .map(|values| {
            values
                .into_iter()
                .filter_map(|value| value.as_str().map(str::to_owned))
                .filter(|value| !stravia_runtime_contract::thinking::effort_is_off(value))
                .collect()
        });
    let raw = egress.remove(ANTHROPIC_CAPABILITIES_EGRESS_KEY);
    AnthropicThinkingCapabilities::from_wire_for_model(model, raw.as_ref(), declared_efforts)
}

fn encode_thinking(
    model: &str,
    reasoning: &stravia_runtime_contract::protocol::ir::ReasoningConfig,
    caps: &crate::codec::thinking::AnthropicThinkingCapabilities,
    auto_output_limit: bool,
    hard_output_limit: Option<u32>,
    max_tokens: &mut u32,
    output: &mut serde_json::Map<String, Value>,
) -> Result<Option<Value>> {
    use crate::codec::thinking::{
        AnthropicModelProfile, manual_thinking_limits, static_budget_for_effort,
    };
    use stravia_runtime_contract::thinking::{TargetThinkingControl, ThinkingLevel, effort_is_off};

    let (is_off, explicit_effort) = match reasoning.target_control.as_ref() {
        Some(TargetThinkingControl::Hidden) => return Ok(None),
        Some(TargetThinkingControl::Effort { value }) => {
            if effort_is_off(value) {
                (true, None)
            } else {
                (false, Some(value.as_str()))
            }
        }
        None => match reasoning.level {
            None => return Ok(None),
            Some(ThinkingLevel::Off) => (true, None),
            Some(_) => (false, None),
        },
    };

    if caps.thinking == Some(false) {
        return Ok(None);
    }

    let profile = AnthropicModelProfile::new(model, caps);

    if is_off {
        if profile.always_on() {
            output.insert("effort".into(), "low".into());
            return Ok(None);
        }
        if profile.between_tools() {
            return Ok(Some(serde_json::json!({"type": "between_tools"})));
        }
        return Ok(Some(serde_json::json!({"type": "disabled"})));
    }

    let requested_effort = explicit_effort.or_else(|| {
        reasoning.level.map(|level| match level {
            ThinkingLevel::Off | ThinkingLevel::Minimal | ThinkingLevel::Low => "low",
            ThinkingLevel::Medium => "medium",
            ThinkingLevel::High => "high",
            ThinkingLevel::Xhigh => "xhigh",
            ThinkingLevel::Max => "max",
        })
    });

    if !profile.supports_adaptive() {
        let (limit, budget) = manual_thinking_limits(
            *max_tokens,
            static_budget_for_effort(explicit_effort, reasoning.level),
            auto_output_limit,
            hard_output_limit,
        )
        .ok_or_else(|| {
            anyhow::anyhow!("Anthropic enabled thinking requires max_tokens greater than 1024")
        })?;
        *max_tokens = limit;
        if let Some(effort) = requested_effort.and_then(|value| profile.resolve_effort(value)) {
            output.insert("effort".into(), effort.into());
        }
        return Ok(Some(
            serde_json::json!({"type": "enabled", "budget_tokens": budget}),
        ));
    }

    if let Some(effort) = requested_effort.and_then(|value| profile.resolve_effort(value)) {
        output.insert("effort".into(), effort.into());
    }
    Ok(Some(serde_json::json!({"type": "adaptive"})))
}

fn tool_choice_for_anthropic(tc: ToolChoice) -> Option<Value> {
    match tc {
        ToolChoice::Auto => Some(serde_json::json!({"type": "auto"})),
        ToolChoice::None => Some(serde_json::json!({"type": "none"})),
        ToolChoice::Required => Some(serde_json::json!({"type": "any"})),
        ToolChoice::Named { name } => Some(object([
            ("type", Value::String("tool".into())),
            ("name", Value::String(name)),
        ])),
        ToolChoice::Allowed {
            names,
            required: true,
        } if names.len() == 1 => names
            .into_iter()
            .next()
            .map(|name| serde_json::json!({"type": "tool", "name": name})),
        ToolChoice::Native(kind) => {
            let name = match kind {
                NativeToolKind::WebSearch => "web_search",
                NativeToolKind::CodeExecution => "code_execution",
                NativeToolKind::ImageGeneration | NativeToolKind::ToolSearch => return None,
            };
            Some(serde_json::json!({"type": "tool", "name": name}))
        }
        ToolChoice::Allowed { .. } => None,
    }
}

// ── Payload validation ────────────────────────────────────────────────────────

const ALLOWED_BLOCK_TYPES: &[&str] = &[
    "text",
    "image",
    "thinking",
    "redacted_thinking",
    "tool_use",
    "tool_result",
    "document",
    "server_tool_use",
    "web_search_tool_result",
    "web_fetch_tool_result",
    "code_execution_tool_result",
    "bash_code_execution_tool_result",
    "text_editor_code_execution_tool_result",
    "tool_search_tool_result",
];

// 连续 system 作为一组校验：首条检查前驱，末条检查后继。
fn validate_system_position(messages: &[Value], index: usize) -> Result<()> {
    let previous = index.checked_sub(1).and_then(|i| messages.get(i));
    let follows_turn = previous.is_some_and(|message| match message["role"].as_str() {
        Some("user" | "system") => true,
        Some("assistant") => message["content"]
            .as_array()
            .and_then(|blocks| blocks.last())
            .and_then(|block| block["type"].as_str())
            .is_some_and(|kind| kind.ends_with("_tool_result")),
        _ => false,
    });
    let precedes_turn = messages
        .get(index + 1)
        .is_none_or(|message| matches!(message["role"].as_str(), Some("assistant" | "system")));
    anyhow::ensure!(
        follows_turn && precedes_turn,
        "Invalid Anthropic system message position at messages[{index}]"
    );
    Ok(())
}

/// 校验最终 wire（含缓存快照），并返回是否需要 clear_at beta。
fn validate_anthropic_payload(body: &Value) -> Result<bool> {
    let obj = body
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("anthropic payload must be object"))?;
    let _model = obj
        .get("model")
        .and_then(|v| v.as_str())
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("anthropic payload missing model"))?;
    obj.get("max_tokens")
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow::anyhow!("anthropic payload missing unsigned integer max_tokens"))?;
    let messages = obj
        .get("messages")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow::anyhow!("anthropic payload missing messages"))?;
    let check_calls = messages.iter().any(|message| message["role"] == "system");
    let mut pending = HashSet::new();
    let mut needs_clear_at = false;
    for (idx, msg) in messages.iter().enumerate() {
        let role = msg
            .get("role")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("anthropic payload message[{idx}] missing role"))?;
        match role {
            "system" => {
                anyhow::ensure!(
                    pending.is_empty(),
                    "Instructions cannot interrupt tool calls and results"
                );
                validate_system_position(messages, idx)?;
            }
            "user" | "assistant" => {}
            _ => anyhow::bail!("anthropic payload message[{idx}] invalid role: {role}"),
        }
        if let Some(clear_at) = msg.get("clear_at") {
            anyhow::ensure!(
                role == "system"
                    && matches!(clear_at.as_str(), Some("next_user_message" | "never")),
                "Invalid Anthropic system message clear_at"
            );
            needs_clear_at = true;
        }

        if let Some(content) = msg.get("content") {
            match content {
                Value::String(_) => {}
                Value::Array(blocks) => {
                    for (bidx, block) in blocks.iter().enumerate() {
                        let btype =
                            block.get("type").and_then(|v| v.as_str()).ok_or_else(|| {
                                anyhow::anyhow!(
                                    "anthropic payload message[{idx}] block[{bidx}] missing type"
                                )
                            })?;
                        if !ALLOWED_BLOCK_TYPES.contains(&btype)
                            || (role == "system" && btype != "text")
                        {
                            anyhow::bail!(
                                "anthropic payload message[{idx}] unsupported block type: {btype}"
                            );
                        }
                        if role == "system" {
                            anyhow::ensure!(
                                block["text"].is_string(),
                                "Inline instructions require plain text"
                            );
                            anyhow::ensure!(
                                msg["clear_at"] != "next_user_message"
                                    || block.get("cache_control").is_none(),
                                "Turn-scoped Anthropic system messages cannot carry cache_control"
                            );
                        }
                        match btype {
                            "tool_use" => {
                                let id = block.get("id").and_then(|v| v.as_str()).unwrap_or("");
                                let name = block.get("name").and_then(|v| v.as_str()).unwrap_or("");
                                if check_calls {
                                    pending.insert(id);
                                }
                                if id.is_empty() || name.is_empty() {
                                    anyhow::bail!(
                                        "anthropic payload message[{idx}] tool_use block[{bidx}] missing id/name"
                                    );
                                }
                            }
                            "tool_result" => {
                                let tool_use_id = block
                                    .get("tool_use_id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                if check_calls {
                                    pending.remove(tool_use_id);
                                }
                                if tool_use_id.is_empty() {
                                    anyhow::bail!(
                                        "anthropic payload message[{idx}] tool_result block[{bidx}] missing tool_use_id"
                                    );
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {
                    anyhow::bail!(
                        "anthropic payload message[{idx}] content must be string or array"
                    );
                }
            }
        } else {
            anyhow::bail!("anthropic payload message[{idx}] missing content");
        }
    }

    if let Some(tool_choice) = obj.get("tool_choice") {
        let tc = tool_choice
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("anthropic tool_choice must be object"))?;
        let t = tc.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if t != "auto" && t != "any" && t != "tool" && t != "none" {
            anyhow::bail!("anthropic tool_choice invalid type: {t}");
        }
        if t == "tool"
            && tc
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .is_empty()
        {
            anyhow::bail!("anthropic tool_choice=tool missing name");
        }
    }

    Ok(needs_clear_at)
}

// ── Message encoding helpers ──────────────────────────────────────────────────

fn encode_message(
    mut msg: AiItem,
    generated_tool_id_seq: &mut usize,
    supplied_tool_ids: &HashSet<String>,
) -> Result<Value> {
    if let MessageContent::Blocks(blocks) = &mut msg.content {
        prepare_anthropic_media(blocks)?;
    }
    let role = match msg.role {
        Role::User | Role::Tool => "user",
        Role::Assistant => "assistant",
        Role::System => "system",
        // 保留内部标记至轮次合并结束，避免提醒与相邻 user 合并。
        Role::Developer => "developer",
    };

    if msg.role == Role::Tool {
        let (tool_content, hinted_tool_use_id) =
            anthropic_tool_result_payload(msg.content, generated_tool_id_seq, supplied_tool_ids);
        let tool_use_id = msg
            .tool_call_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
            .or_else(|| {
                hinted_tool_use_id
                    .as_deref()
                    .filter(|id| !id.trim().is_empty())
            })
            .map(str::to_owned)
            .unwrap_or_else(|| {
                next_synthetic_anthropic_tool_id(generated_tool_id_seq, supplied_tool_ids)
            });
        return Ok(object([
            ("role", Value::String(role.into())),
            (
                "content",
                Value::Array(vec![object([
                    ("type", Value::String("tool_result".into())),
                    ("tool_use_id", Value::String(tool_use_id)),
                    ("content", tool_content),
                ])]),
            ),
        ]));
    }

    let content = match msg.content {
        MessageContent::Text(t) => {
            let mut take_meta_text = |key| {
                let meta = msg.meta.as_mut()?;
                meta.object_extensions()?;
                match meta.remove_extension(key).ok().flatten()? {
                    Value::String(text) if !text.trim().is_empty() => Some(text),
                    _ => None,
                }
            };
            let reasoning = take_meta_text("reasoning_content");
            let reasoning_signature = take_meta_text("reasoning_signature");

            if reasoning.is_some() || msg.tool_calls.is_some() {
                let mut blocks: Vec<Value> = vec![];
                if let Some(text) = reasoning {
                    // Anthropic 拒绝无签名的 thinking 块：只有携带签名的思考才能
                    // 原生回放，无签名明文只能降级为普通文本，否则上游直接 400。
                    match reasoning_signature {
                        Some(signature) => blocks.push(object([
                            ("type", Value::String("thinking".into())),
                            ("thinking", Value::String(text)),
                            ("signature", Value::String(signature)),
                        ])),
                        None => blocks.push(text_block(text)),
                    }
                }
                if !t.is_empty() {
                    blocks.push(text_block(Arc::unwrap_or_clone(t)));
                }
                if let Some(tcs) = msg.tool_calls.take() {
                    for tc in tcs {
                        let input: Value = if tc.format.is_plain_text() {
                            serde_json::json!({ "input": tc.arguments })
                        } else {
                            serde_json::from_str(&tc.arguments).map_err(|error| {
                                anyhow::anyhow!(
                                    "anthropic tool_use input cannot represent arguments for tool call {}: {error}",
                                    tc.id
                                )
                            })?
                        };
                        let id = normalized_anthropic_tool_id(
                            &tc.id,
                            generated_tool_id_seq,
                            supplied_tool_ids,
                        );
                        blocks.push(object([
                            ("type", Value::String("tool_use".into())),
                            ("id", Value::String(id)),
                            ("name", Value::String(tc.name)),
                            ("input", input),
                        ]));
                    }
                }
                Value::Array(blocks)
            } else {
                Value::String(Arc::unwrap_or_clone(t))
            }
        }
        MessageContent::Blocks(blocks) => {
            let represented_ids: HashSet<_> = blocks
                .iter()
                .filter_map(|block| {
                    if let ContentBlock::ToolUse { id, .. } = block {
                        Some(id.clone())
                    } else {
                        None
                    }
                })
                .collect();
            // 一个推理块可能展开为多个 text 块，也可能整块省略，这里用 flat_map 展开。
            let mut arr: Vec<Value> = blocks
                .into_iter()
                .flat_map(|block| {
                    encode_content_block_for_anthropic_with_ids(
                        block,
                        generated_tool_id_seq,
                        supplied_tool_ids,
                    )
                })
                .collect();
            // Blocks 形态同样可能携带 msg.tool_calls（如 chat 解码出的
            // thinking+tool_calls 条目）；未以 ToolUse 块表达的调用必须补发，
            // 否则回放时整条调用被静默丢掉。
            if let Some(tcs) = msg.tool_calls.take() {
                for tc in tcs {
                    if represented_ids.contains(&tc.id) {
                        continue;
                    }
                    let input: Value = if tc.format.is_plain_text() {
                        serde_json::json!({ "input": tc.arguments })
                    } else {
                        serde_json::from_str(&tc.arguments).map_err(|error| {
                            anyhow::anyhow!(
                                "anthropic tool_use input cannot represent arguments for tool call {}: {error}",
                                tc.id
                            )
                        })?
                    };
                    let id = normalized_anthropic_tool_id(
                        &tc.id,
                        generated_tool_id_seq,
                        supplied_tool_ids,
                    );
                    arr.push(object([
                        ("type", Value::String("tool_use".into())),
                        ("id", Value::String(id)),
                        ("name", Value::String(tc.name)),
                        ("input", input),
                    ]));
                }
            }
            Value::Array(arr)
        }
    };

    let mut message = object([("role", Value::String(role.into())), ("content", content)]);
    if msg.role == Role::System
        && let Some(clear_at) = msg
            .meta
            .as_ref()
            .and_then(|m| m.get("__stravia_anthropic_clear_at"))
    {
        message["clear_at"] = clear_at.clone();
    }
    Ok(message)
}

fn project_native_anthropic_media(mut messages: Value) -> Value {
    if let Some(messages) = messages.as_array_mut() {
        messages.retain_mut(|message| {
            let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) else {
                return true;
            };
            blocks.retain_mut(|block| {
                match block.get("type").and_then(Value::as_str) {
                    Some("input_audio") => return false,
                    Some("tool_result") => {
                        if let Some(content) =
                            block.get_mut("content").and_then(Value::as_array_mut)
                        {
                            content.retain_mut(|nested| {
                                if !matches!(
                                    nested.get("type").and_then(Value::as_str),
                                    Some(
                                        "text"
                                            | "image"
                                            | "document"
                                            | "search_result"
                                            | "tool_reference"
                                            | "browser_state"
                                    )
                                ) {
                                    return false;
                                }
                                if nested.get("type").and_then(Value::as_str) == Some("document")
                                    && nested.pointer("/source/type").and_then(Value::as_str)
                                        == Some("content")
                                    && let Some(parts) = nested
                                        .pointer_mut("/source/content")
                                        .and_then(Value::as_array_mut)
                                {
                                    parts.retain(|part| {
                                        matches!(
                                            part.get("type").and_then(Value::as_str),
                                            Some("text" | "image")
                                        )
                                    });
                                    return !parts.is_empty();
                                }
                                true
                            });
                        }
                    }
                    Some("document")
                        if block.pointer("/source/type").and_then(Value::as_str)
                            == Some("content") =>
                    {
                        if let Some(content) = block
                            .pointer_mut("/source/content")
                            .and_then(Value::as_array_mut)
                        {
                            content.retain(|nested| {
                                matches!(
                                    nested.get("type").and_then(Value::as_str),
                                    Some("text" | "image")
                                )
                            });
                            return !content.is_empty();
                        }
                    }
                    _ => {}
                }
                true
            });
            !blocks.is_empty()
        });
    }
    messages
}

fn prepare_anthropic_media(blocks: &mut [ContentBlock]) -> Result<()> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use stravia_runtime_contract::protocol::ir::DocumentSource;

    for block in blocks {
        match block {
            ContentBlock::File {
                source:
                    MediaSource::Base64 {
                        media_type: source_type,
                        data,
                    },
                media_type,
            } if source_type.as_str() == "text/plain"
                && media_type
                    .as_deref()
                    .is_none_or(|mime| mime == "text/plain") =>
            {
                let bytes = STANDARD.decode(data.as_bytes()).map_err(|error| {
                    anyhow::anyhow!("Invalid Anthropic text file base64: {error}")
                })?;
                let text = String::from_utf8(bytes).map_err(|error| {
                    anyhow::anyhow!("Anthropic text file must contain UTF-8: {error}")
                })?;
                *block = ContentBlock::Document {
                    source: DocumentSource::PlainText { data: text },
                    title: None,
                    context: None,
                    cache_control: None,
                };
            }
            ContentBlock::Document {
                source: DocumentSource::Blocks { content },
                ..
            } => {
                prepare_anthropic_media(content)?;
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
fn encode_content_block_for_anthropic(b: ContentBlock) -> Vec<Value> {
    let mut generated_tool_id_seq = 0;
    encode_content_block_for_anthropic_with_ids(b, &mut generated_tool_id_seq, &HashSet::new())
}

/// 一个 IR 块可能展开为多个 wire 块（无签名推理降级为逐段 text），
/// 也可能整块省略（空的无签名思考），因此返回 Vec。
fn encode_content_block_for_anthropic_with_ids(
    b: ContentBlock,
    generated_tool_id_seq: &mut usize,
    supplied_tool_ids: &HashSet<String>,
) -> Vec<Value> {
    match b {
        // Anthropic 拒绝无签名的 thinking 块：只有携带签名的思考才能原生回放；
        // 无签名明文降级为普通 text 块，否则上游直接 400。
        ContentBlock::Thinking {
            thinking,
            signature,
        } => match signature.filter(|sig| !sig.trim().is_empty()) {
            Some(signature) => vec![object([
                ("type", Value::String("thinking".into())),
                ("thinking", Value::String(thinking)),
                ("signature", Value::String(signature)),
            ])],
            None if thinking.is_empty() => Vec::new(),
            None => vec![text_block(thinking)],
        },
        // Responses ciphertext is not an Anthropic thinking signature.
        ContentBlock::Reasoning {
            summary, content, ..
        } => summary
            .into_iter()
            .chain(content)
            .filter(|text| !text.is_empty())
            .map(text_block)
            .collect(),
        ContentBlock::Image {
            source: MediaSource::Base64 { ref media_type, .. },
            ..
        } if !matches!(
            media_type.as_str(),
            "image/jpeg" | "image/png" | "image/gif" | "image/webp"
        ) =>
        {
            Vec::new()
        }
        ContentBlock::Audio { .. } | ContentBlock::Video { .. } => Vec::new(),
        ContentBlock::File { source, media_type } => {
            let source = match source {
                MediaSource::FileId { file_id, .. } => object([
                    ("type", Value::String("file".into())),
                    ("file_id", Value::String(file_id)),
                ]),
                MediaSource::Base64 {
                    media_type: source_type,
                    data,
                } if source_type == "application/pdf"
                    && media_type
                        .as_deref()
                        .is_none_or(|mime| mime == "application/pdf") =>
                {
                    object([
                        ("type", Value::String("base64".into())),
                        ("media_type", Value::String("application/pdf".into())),
                        ("data", Value::String(data)),
                    ])
                }
                MediaSource::Url(url)
                    if media_type
                        .as_deref()
                        .is_none_or(|mime| mime == "application/pdf") =>
                {
                    object([
                        ("type", Value::String("url".into())),
                        ("url", Value::String(url)),
                    ])
                }
                _ => return Vec::new(),
            };
            vec![object([
                ("type", Value::String("document".into())),
                ("source", source),
            ])]
        }
        ContentBlock::Document {
            source,
            title,
            context,
            cache_control,
        } => {
            use stravia_runtime_contract::protocol::ir::DocumentSource;
            let source = match source {
                DocumentSource::Base64Pdf { data } => object([
                    ("type", Value::String("base64".into())),
                    ("media_type", Value::String("application/pdf".into())),
                    ("data", Value::String(data)),
                ]),
                DocumentSource::PlainText { data } => object([
                    ("type", Value::String("text".into())),
                    ("media_type", Value::String("text/plain".into())),
                    ("data", Value::String(data)),
                ]),
                DocumentSource::Url(url) => object([
                    ("type", Value::String("url".into())),
                    ("url", Value::String(url)),
                ]),
                DocumentSource::Blocks { content } => {
                    let content: Vec<_> = content
                        .into_iter()
                        .filter(|block| {
                            matches!(
                                block,
                                ContentBlock::Text { .. } | ContentBlock::Image { .. }
                            )
                        })
                        .flat_map(|block| {
                            encode_content_block_for_anthropic_with_ids(
                                block,
                                generated_tool_id_seq,
                                supplied_tool_ids,
                            )
                        })
                        .collect();
                    if content.is_empty() {
                        return Vec::new();
                    }
                    object([
                        ("type", Value::String("content".into())),
                        ("content", Value::Array(content)),
                    ])
                }
            };
            let mut block = object([
                ("type", Value::String("document".into())),
                ("source", source),
            ]);
            if let Some(title) = title {
                block["title"] = Value::String(title);
            }
            if let Some(context) = context {
                block["context"] = Value::String(context);
            }
            if let Some(cache_control) = cache_control {
                block["cache_control"] = encode_anthropic_cache_control(cache_control);
            }
            vec![block]
        }
        other => vec![encode_single_anthropic_content_block(
            other,
            generated_tool_id_seq,
            supplied_tool_ids,
        )],
    }
}

fn encode_anthropic_cache_control(cc: CacheControl) -> Value {
    match cc.ttl {
        CacheTtl::Ephemeral5m => object([("type", Value::String("ephemeral".into()))]),
        CacheTtl::Ephemeral1h => object([
            ("type", Value::String("ephemeral".into())),
            ("ttl", Value::String("1h".into())),
        ]),
    }
}

fn encode_single_anthropic_content_block(
    b: ContentBlock,
    generated_tool_id_seq: &mut usize,
    supplied_tool_ids: &HashSet<String>,
) -> Value {
    match b {
        ContentBlock::Text {
            text,
            cache_control,
        } => {
            let mut block = text_block(Arc::unwrap_or_clone(text));
            if let Some(cc) = cache_control {
                block["cache_control"] = encode_anthropic_cache_control(cc);
            }
            block
        }
        ContentBlock::Image {
            source,
            cache_control,
            ..
        } => {
            let src = match source {
                MediaSource::Base64 { media_type, data } => object([
                    ("type", Value::String("base64".into())),
                    ("media_type", Value::String(media_type)),
                    ("data", Value::String(data)),
                ]),
                MediaSource::Url(url) => object([
                    ("type", Value::String("url".into())),
                    ("url", Value::String(url)),
                ]),
                MediaSource::FileId { file_id, .. } => object([
                    ("type", Value::String("file".into())),
                    ("file_id", Value::String(file_id)),
                ]),
            };
            let mut block = object([("type", Value::String("image".into())), ("source", src)]);
            if let Some(cc) = cache_control {
                block["cache_control"] = encode_anthropic_cache_control(cc);
            }
            block
        }
        // Thinking / Reasoning 由 `encode_content_block_for_anthropic_with_ids`
        // 统一处理（可能展开为多个块），不会走到这里。
        ContentBlock::RedactedThinking { data } => object([
            ("type", Value::String("redacted_thinking".into())),
            ("data", Value::String(data)),
        ]),
        ContentBlock::ToolUse {
            id,
            name,
            input,
            cache_control,
        } => {
            let id = normalized_anthropic_tool_id(&id, generated_tool_id_seq, supplied_tool_ids);
            let mut block = object([
                ("type", Value::String("tool_use".into())),
                ("id", Value::String(id)),
                ("name", Value::String(name)),
                ("input", input),
            ]);
            if let Some(cc) = cache_control {
                block["cache_control"] = encode_anthropic_cache_control(cc);
            }
            block
        }
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            content_kind,
            is_error,
            cache_control,
            ..
        } => {
            let tool_use_id = normalized_anthropic_tool_id(
                &tool_use_id,
                generated_tool_id_seq,
                supplied_tool_ids,
            );
            let mut block = object([
                ("type", Value::String("tool_result".into())),
                ("tool_use_id", Value::String(tool_use_id)),
                (
                    "content",
                    anthropic_tool_result_content(content, content_kind),
                ),
            ]);
            if let Some(err) = is_error {
                block["is_error"] = Value::Bool(err);
            }
            if let Some(cc) = cache_control {
                block["cache_control"] = encode_anthropic_cache_control(cc);
            }
            block
        }
        ContentBlock::ServerToolUse {
            id,
            name,
            input,
            server_type,
            cache_control,
        } => {
            let mut block = object([
                (
                    "type",
                    Value::String(server_type.unwrap_or_else(|| "server_tool_use".into())),
                ),
                ("id", Value::String(id.to_string())),
                ("name", Value::String(name)),
                ("input", input),
            ]);
            if let Some(cache_control) = cache_control {
                block["cache_control"] = encode_anthropic_cache_control(cache_control);
            }
            block
        }
        ContentBlock::ServerToolResult {
            tool_use_id,
            content,
            server_type,
            cache_control,
            ..
        } => {
            let mut block = object([
                (
                    "type",
                    Value::String(server_type.unwrap_or_else(|| "server_tool_result".into())),
                ),
                ("tool_use_id", Value::String(tool_use_id.to_string())),
                ("content", content),
            ]);
            if let Some(cache_control) = cache_control {
                block["cache_control"] = encode_anthropic_cache_control(cache_control);
            }
            block
        }
        ContentBlock::Unknown { raw } => raw,
        other => crate::codec::content_block_wire_value(&other),
    }
}

fn anthropic_tool_result_content(content: Value, kind: Option<ToolResultContentKind>) -> Value {
    // 原生 content 只接受文本或内容块；业务 JSON 数组不能冒充原生块数组。
    if kind == Some(ToolResultContentKind::Json) || !(content.is_string() || content.is_array()) {
        Value::String(content.to_string())
    } else if let Value::Array(blocks) = content {
        Value::Array(
            blocks
                .into_iter()
                .filter(|block| {
                    matches!(
                        block.get("type").and_then(Value::as_str),
                        Some(
                            "text"
                                | "image"
                                | "document"
                                | "search_result"
                                | "tool_reference"
                                | "browser_state"
                        )
                    )
                })
                .map(|mut part| {
                    if let Some(cache) = part.get_mut("cache_control")
                        && let Ok(cc) = serde_json::from_value::<CacheControl>(cache.clone())
                    {
                        *cache = encode_anthropic_cache_control(cc);
                    }
                    part
                })
                .collect(),
        )
    } else {
        content
    }
}

fn anthropic_tool_result_payload(
    content: MessageContent,
    generated_tool_id_seq: &mut usize,
    supplied_tool_ids: &HashSet<String>,
) -> (Value, Option<String>) {
    match content {
        MessageContent::Text(t) => (Value::String(Arc::unwrap_or_clone(t)), None),
        MessageContent::Blocks(blocks) => {
            let result_index = blocks.iter().position(|block| {
                matches!(
                    block,
                    ContentBlock::ToolResult { .. } | ContentBlock::ServerToolResult { .. }
                )
            });
            let mut blocks = blocks;
            if let Some(index) = result_index.filter(|_| blocks.len() == 1) {
                match blocks.swap_remove(index) {
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        content_kind,
                        ..
                    } => {
                        return (
                            anthropic_tool_result_content(content, content_kind),
                            Some(tool_use_id.to_string()),
                        );
                    }
                    ContentBlock::ServerToolResult {
                        tool_use_id,
                        content,
                        ..
                    } => return (content, Some(tool_use_id.to_string())),
                    _ => unreachable!("selected a tool result"),
                }
            }
            let mut hinted_tool_use_id = None;
            (
                Value::Array(
                    blocks
                        .into_iter()
                        .flat_map(|block| {
                            if let ContentBlock::ToolResult {
                                tool_use_id,
                                content,
                                content_kind,
                                ..
                            }
                            | ContentBlock::ServerToolResult {
                                tool_use_id,
                                content,
                                content_kind,
                                ..
                            } = block
                            {
                                hinted_tool_use_id.get_or_insert_with(|| tool_use_id.into_string());
                                return match anthropic_tool_result_content(content, content_kind) {
                                    Value::String(text) => vec![object([
                                        ("type", Value::String("text".into())),
                                        ("text", Value::String(text)),
                                    ])],
                                    Value::Array(blocks) => blocks,
                                    _ => Vec::new(),
                                };
                            }
                            encode_content_block_for_anthropic_with_ids(
                                block,
                                generated_tool_id_seq,
                                supplied_tool_ids,
                            )
                        })
                        .filter(|block| {
                            matches!(
                                block.get("type").and_then(Value::as_str),
                                Some(
                                    "text"
                                        | "image"
                                        | "document"
                                        | "search_result"
                                        | "tool_reference"
                                        | "browser_state"
                                )
                            )
                        })
                        .collect(),
                ),
                hinted_tool_use_id,
            )
        }
    }
}

fn supplied_anthropic_tool_ids(messages: &[AiItem]) -> HashSet<String> {
    let mut ids = HashSet::new();
    for msg in messages {
        if let Some(tool_calls) = &msg.tool_calls {
            ids.extend(
                tool_calls
                    .iter()
                    .map(|call| call.id.trim())
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned),
            );
        }
        if let Some(id) = msg
            .tool_call_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
        {
            ids.insert(id.to_owned());
        }
        if let MessageContent::Blocks(blocks) = &msg.content {
            for block in blocks {
                let id = match block {
                    ContentBlock::ToolUse { id, .. } | ContentBlock::ServerToolUse { id, .. } => {
                        Some(id.as_str())
                    }
                    ContentBlock::ToolResult { tool_use_id, .. }
                    | ContentBlock::ServerToolResult { tool_use_id, .. } => {
                        Some(tool_use_id.as_str())
                    }
                    _ => None,
                };
                if let Some(id) = id.filter(|id| !id.trim().is_empty()) {
                    ids.insert(id.to_owned());
                }
            }
        }
    }
    ids
}

fn next_synthetic_anthropic_tool_id(
    sequence: &mut usize,
    supplied_ids: &HashSet<String>,
) -> String {
    loop {
        *sequence += 1;
        let id = format!("tc_{}", *sequence);
        if !supplied_ids.contains(&id) {
            return id;
        }
    }
}

fn normalized_anthropic_tool_id(
    raw: &str,
    generated_tool_id_seq: &mut usize,
    supplied_tool_ids: &HashSet<String>,
) -> String {
    if raw.trim().is_empty() {
        next_synthetic_anthropic_tool_id(generated_tool_id_seq, supplied_tool_ids)
    } else {
        raw.to_owned()
    }
}

fn normalize_anthropic_messages(messages: Vec<Value>) -> Vec<Value> {
    let mut normalized: Vec<Value> = Vec::new();
    for mut msg in messages {
        if matches!(msg["role"].as_str(), Some("system" | "developer")) {
            normalized.push(msg);
            continue;
        }
        let Some(obj) = msg.as_object_mut() else {
            continue;
        };
        let Some(Value::String(role)) = obj.remove("role") else {
            continue;
        };
        let blocks = content_to_blocks(obj.remove("content").unwrap_or(Value::Null));
        if blocks.is_empty() {
            continue;
        }

        if let Some(last) = normalized.last_mut() {
            let same_role = last.get("role").and_then(|v| v.as_str()) == Some(role.as_str());
            if same_role {
                if let Some(merged) = last.get_mut("content").and_then(Value::as_array_mut) {
                    merged.extend(blocks);
                }
                continue;
            }
        }

        normalized.push(object([
            ("role", Value::String(role)),
            ("content", Value::Array(blocks)),
        ]));
    }

    // DeepSeek's Anthropic-compatible endpoint requires assistant tool_use
    // blocks to trail the assistant turn when the next user turn contains
    // matching tool_result blocks. Codex Responses input may place assistant
    // commentary after function_call items, which otherwise normalizes into
    // `[tool_use, tool_use, text]`.
    for msg in &mut normalized {
        if msg["role"] == "developer" {
            msg["role"] = "user".into();
            continue;
        }
        if msg.get("role").and_then(|v| v.as_str()) != Some("assistant") {
            continue;
        }
        let Some(arr) = msg.get_mut("content").and_then(|v| v.as_array_mut()) else {
            continue;
        };
        if !arr
            .iter()
            .any(|b| b.get("type").and_then(|v| v.as_str()) == Some("tool_use"))
        {
            continue;
        }
        let mut thinking: Vec<Value> = Vec::new();
        let mut others: Vec<Value> = Vec::new();
        let mut tool_uses: Vec<Value> = Vec::new();
        for b in arr.drain(..) {
            match b.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                // redacted_thinking 与 thinking 同属必须按原序回传的思考块。
                "thinking" | "redacted_thinking" => thinking.push(b),
                "tool_use" => tool_uses.push(b),
                _ => others.push(b),
            }
        }
        let mut reordered = thinking;
        reordered.extend(others);
        reordered.extend(tool_uses);
        if let Some(obj) = msg.as_object_mut() {
            obj.insert("content".into(), Value::Array(reordered));
        }
    }

    normalized
}

fn content_to_blocks(content: Value) -> Vec<Value> {
    match content {
        Value::String(s) => {
            if s.trim().is_empty() {
                Vec::new()
            } else {
                vec![text_block(s)]
            }
        }
        Value::Array(arr) => arr
            .into_iter()
            .filter(|v| {
                let t = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
                if t == "text" {
                    !v.get("text")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .trim()
                        .is_empty()
                } else {
                    true
                }
            })
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests;
