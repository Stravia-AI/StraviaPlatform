//! Anthropic Messages ingress decoder — produces `AiRequest` directly.
//!
//! Cache-control and exotic blocks (Document, InputAudio) are now carried
//! natively in `ContentBlock`. Raw snapshots retain cache and exotic block
//! metadata; request controls have canonical typed ownership.

use anyhow::Result;
use serde_json::Value;

use stravia_runtime_contract::protocol::ids::ANTHROPIC_MESSAGES_2023_06_01;
use stravia_runtime_contract::protocol::ir::AiItem;
use stravia_runtime_contract::protocol::ir::AiRequest;
use stravia_runtime_contract::protocol::ir::CacheTtl;
use stravia_runtime_contract::protocol::ir::ContentBlock;
use stravia_runtime_contract::protocol::ir::DocumentSource as IrDocumentSource;
use stravia_runtime_contract::protocol::ir::GenerationConfig;
use stravia_runtime_contract::protocol::ir::MediaSource;
use stravia_runtime_contract::protocol::ir::MessageContent;
use stravia_runtime_contract::protocol::ir::ReasoningConfig;
use stravia_runtime_contract::protocol::ir::Role;
use stravia_runtime_contract::protocol::ir::StreamConfig;
use stravia_runtime_contract::protocol::ir::ToolCall;
use stravia_runtime_contract::protocol::ir::ToolChoice;
use stravia_runtime_contract::protocol::ir::ToolSpec;
use stravia_runtime_contract::protocol::ir::vendor_ext::IngressCarrier;
use stravia_runtime_contract::protocol::ir::{
    CacheRetention, NativeTool, NativeToolKind, ParameterReset, ReasoningSummary, ServiceTier,
    native_tool_from_anthropic,
};

use super::types::{
    AnthropicContent, AnthropicContentBlock, AnthropicImageSource, AnthropicMessage,
    AnthropicRequest, AnthropicSystem, CacheControl as WireCacheControl,
    DocumentSource as WireDocumentSource,
};

/// 包括解码前明确拒绝的 compaction，识别不代表支持。
pub const KNOWN_TOP_LEVEL_KEYS: &[&str] = &[
    "model",
    "messages",
    "system",
    "max_tokens",
    "stream",
    "temperature",
    "top_p",
    "top_k",
    "stop_sequences",
    "tools",
    "tool_choice",
    "thinking",
    "metadata",
    "service_tier",
    "output_config",
    "context_management",
    "container",
    "cache_control",
    "compaction",
];

pub struct AnthropicDecoder;

#[test]
fn known_top_level_keys_cover_messages_wire_and_explicit_rejections() {
    let request: AnthropicRequest =
        serde_json::from_value(serde_json::json!({"model":"m", "messages":[]})).unwrap();
    let mut wire = serde_json::to_value(request).unwrap();
    wire["compaction"] = serde_json::json!({});
    let fields = wire.as_object().unwrap();
    assert_eq!(fields.len(), KNOWN_TOP_LEVEL_KEYS.len());
    for key in fields.keys() {
        assert!(KNOWN_TOP_LEVEL_KEYS.contains(&key.as_str()), "{key}");
    }
    assert!(
        AnthropicDecoder
            .decode_request(wire)
            .unwrap_err()
            .to_string()
            .contains("compaction")
    );
}

#[test]
fn context_edits_round_trip_without_ingress_alias() {
    let context = serde_json::json!({"edits":[{"type":"clear_thinking_20251015","keep":"all"}]});
    let request = AnthropicDecoder
        .decode_request(serde_json::json!({
            "model":"model", "messages":[{"role":"user","content":"hello"}],
            "context_management":context
        }))
        .unwrap();
    assert!(
        !request
            .meta
            .vendor
            .ingress
            .contains_key(IngressCarrier::AnthropicContextEdits.key())
    );
    assert_eq!(
        request
            .provider_options
            .anthropic
            .as_ref()
            .unwrap()
            .context_edits
            .as_ref(),
        Some(&context)
    );
    let (body, _) = super::encoder::AnthropicEncoder
        .encode_request(request)
        .unwrap();
    assert_eq!(body["context_management"], context);
}

impl AnthropicDecoder {
    pub(crate) fn decode_request(&self, body: Value) -> Result<AiRequest> {
        let mut resets = Vec::new();
        for (field, reset) in [
            ("system", ParameterReset::Instructions),
            ("tools", ParameterReset::NativeTools),
            ("temperature", ParameterReset::Temperature),
            ("top_p", ParameterReset::TopP),
            ("max_tokens", ParameterReset::MaxTokens),
            ("thinking", ParameterReset::Reasoning),
            ("service_tier", ParameterReset::ServiceTier),
            ("cache_control", ParameterReset::CacheRetention),
        ] {
            if body.get(field).is_some_and(Value::is_null) {
                resets.push(reset);
            }
        }
        if body
            .get("system")
            .is_some_and(|v| v == "" || v.as_array().is_some_and(Vec::is_empty))
        {
            resets.push(ParameterReset::Instructions);
        }
        if body
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
        {
            resets.push(ParameterReset::NativeTools);
        }
        if body
            .pointer("/thinking/display")
            .is_some_and(Value::is_null)
        {
            resets.push(ParameterReset::ReasoningSummary);
        }
        if body
            .pointer("/cache_control/ttl")
            .is_some_and(Value::is_null)
        {
            resets.push(ParameterReset::CacheRetention);
        }
        if body
            .pointer("/output_config/effort")
            .is_some_and(Value::is_null)
        {
            resets.push(ParameterReset::ReasoningLevel);
        }
        if body.get("output_config").is_some_and(Value::is_null)
            || body
                .pointer("/output_config/format")
                .is_some_and(Value::is_null)
        {
            resets.push(ParameterReset::ResponseFormat);
        }
        if body.get("metadata").is_some_and(Value::is_null)
            || body
                .pointer("/metadata/user_id")
                .is_some_and(|v| v.is_null() || v == "")
        {
            resets.push(ParameterReset::EndUser);
        }
        if body
            .pointer("/tool_choice/disable_parallel_tool_use")
            .is_some_and(Value::is_null)
        {
            resets.push(ParameterReset::ParallelToolCalls);
        }
        anyhow::ensure!(
            body.get("compaction").is_none(),
            "Anthropic compaction is unsupported"
        );
        anyhow::ensure!(
            !body
                .pointer("/context_management/edits")
                .and_then(Value::as_array)
                .is_some_and(|edits| edits.iter().any(|edit| edit
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kind.starts_with("compact_")))),
            "Anthropic compaction edits are unsupported"
        );
        anyhow::ensure!(
            !body
                .get("messages")
                .and_then(Value::as_array)
                .is_some_and(|messages| messages.iter().any(|message| message
                    .get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|blocks| blocks
                        .iter()
                        .any(
                            |block| block.get("type").and_then(Value::as_str) == Some("compaction")
                        )))),
            "Anthropic compaction blocks are unsupported"
        );
        let req: AnthropicRequest = serde_json::from_value(body)?;
        anyhow::ensure!(
            !req.messages.first().is_some_and(|m| m.role == "system"),
            "Anthropic messages[0] cannot be a system message"
        );

        // ── Cache-control / exotic-block detection (for raw preservation) ──────
        let has_synthetic_stravia_server_block = req.messages.iter().any(|m| {
            if let AnthropicContent::Blocks(blocks) = &m.content {
                blocks
                    .iter()
                    .any(AnthropicContentBlock::is_stravia_synthetic_server_block)
            } else {
                false
            }
        });
        let needs_raw_msgs = !has_synthetic_stravia_server_block
            && req.messages.iter().any(|m| {
                if let AnthropicContent::Blocks(blocks) = &m.content {
                    blocks.iter().any(|b| {
                        b.cache_control().is_some()
                            || b.is_exotic()
                            || matches!(
                                b,
                                AnthropicContentBlock::ToolResult {
                                    is_error: Some(_),
                                    ..
                                }
                            )
                    })
                } else {
                    false
                }
            });

        let needs_raw_system = match &req.system {
            Some(AnthropicSystem::Blocks(blocks)) => {
                blocks.iter().any(|b| b.cache_control.is_some())
            }
            _ => false,
        };

        // Snapshot raw wire values before consuming req.
        let raw_messages: Option<Value> = if needs_raw_msgs {
            Some(serde_json::to_value(&req.messages)?)
        } else {
            None
        };
        let raw_system: Option<Value> = if needs_raw_system {
            req.system
                .as_ref()
                .and_then(|s| serde_json::to_value(s).ok())
        } else {
            None
        };
        // ── System prompt ─────────────────────────────────────────────────────
        let instructions = req
            .system
            .as_ref()
            .map(|system| match system {
                AnthropicSystem::Text(t) => t.clone(),
                AnthropicSystem::Blocks(blocks) => blocks
                    .iter()
                    .filter_map(|b| {
                        if b.kind == "text" {
                            Some(b.text.as_str())
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            })
            .filter(|text| !text.is_empty());

        let mut messages: Vec<AiItem> = Vec::new();

        for msg in req.messages {
            messages.extend(decode_message(msg)?);
        }

        // ── Tools ─────────────────────────────────────────────────────────────
        let mut user_tools: Vec<ToolSpec> = Vec::new();
        let mut native_tools = Vec::new();

        if let Some(tools) = req.tools {
            for t in tools {
                if t.tool_type.as_deref().is_some_and(|kind| kind != "custom") {
                    if let Some(tool) = native_tool_from_anthropic(&serde_json::to_value(t)?) {
                        native_tools.push(tool);
                    }
                } else if let Some(schema) = t.input_schema {
                    user_tools.push(ToolSpec {
                        name: t.name,
                        description: t.description,
                        parameters: schema,
                        strict: t.strict,
                        defer_loading: t.defer_loading,
                    });
                }
            }
        }

        // ── tool_choice ───────────────────────────────────────────────────────
        let disable_parallel_tool_calls = req
            .tool_choice
            .as_ref()
            .and_then(|choice| choice.get("disable_parallel_tool_use"))
            .filter(|value| !value.is_null())
            .map(|value| {
                value.as_bool().ok_or_else(|| {
                    anyhow::anyhow!("Anthropic disable_parallel_tool_use must be a boolean")
                })
            })
            .transpose()?;
        let tool_choice = req
            .tool_choice
            .and_then(parse_tool_choice)
            .map(|choice| match choice {
                ToolChoice::Named { ref name }
                    if name == "web_search"
                        && native_tools
                            .iter()
                            .any(|tool| matches!(tool, NativeTool::WebSearch(_))) =>
                {
                    ToolChoice::Native(NativeToolKind::WebSearch)
                }
                ToolChoice::Named { ref name }
                    if name == "code_execution"
                        && native_tools
                            .iter()
                            .any(|tool| matches!(tool, NativeTool::CodeExecution(_))) =>
                {
                    ToolChoice::Native(NativeToolKind::CodeExecution)
                }
                choice => choice,
            });
        let output_effort = parse_output_effort(req.output_config.as_ref())?;
        let response_format = parse_output_format(req.output_config)?;

        // ── Reasoning config ──────────────────────────────────────────────────
        let reasoning = match req.thinking.as_ref() {
            Some(thinking) => {
                if thinking.kind == "enabled"
                    || thinking
                        .budget_tokens
                        .as_ref()
                        .is_some_and(|value| !value.is_null())
                {
                    anyhow::bail!(
                        "Anthropic thinking.type = \"enabled\" and thinking.budget_tokens are no longer supported; use thinking: {{\"type\": \"adaptive\"}} with output_config.effort (e.g. \"low\", \"medium\", \"high\", \"xhigh\", \"max\"), or thinking: {{\"type\": \"disabled\"}}"
                    );
                }
                match thinking.kind.as_str() {
                    "adaptive" => {
                        let summary = parse_summary(thinking.display.as_deref());
                        if let Some(effort) = output_effort.as_deref() {
                            reasoning_from_effort(effort, summary)?
                        } else {
                            ReasoningConfig {
                                summary,
                                level: Some(
                                    stravia_runtime_contract::thinking::ThinkingLevel::High,
                                ),
                                target_control: None,
                            }
                        }
                    }
                    "disabled" => {
                        // Explicit `thinking.type = "disabled"` takes precedence over
                        // concurrent `output_config.effort` (e.g. Claude Code's WebSearch
                        // side-query inherits the session effort while disabling thinking).
                        let _ = output_effort;
                        ReasoningConfig {
                            summary: Some(ReasoningSummary::None),
                            level: Some(stravia_runtime_contract::thinking::ThinkingLevel::Off),
                            target_control: None,
                        }
                    }
                    value => anyhow::bail!("unsupported Anthropic thinking type: {value}"),
                }
            }
            None => output_effort
                .as_deref()
                .map(|effort| reasoning_from_effort(effort, None))
                .transpose()?
                .unwrap_or_default(),
        };

        // ── Raw snapshots, never request-control aliases ─────────────────────
        let mut ingress = std::collections::HashMap::new();
        if let Some(v) = raw_messages {
            IngressCarrier::AnthropicMessages.insert(&mut ingress, v);
        }
        if let Some(v) = raw_system {
            IngressCarrier::AnthropicSystem.insert(&mut ingress, v);
        }
        // ── Build AiRequest ───────────────────────────────────────────────────
        let tools_opt = if user_tools.is_empty() {
            None
        } else {
            Some(user_tools)
        };

        let mut ai_req = AiRequest::new(req.model, messages);
        ai_req.instructions = instructions;
        ai_req.generation = GenerationConfig {
            temperature: req.temperature,
            max_tokens: req.max_tokens,
            top_p: req.top_p,
            stop: req.stop_sequences,
            ..Default::default()
        };
        ai_req.stream = StreamConfig {
            enabled: req.stream,
            include_usage: req.stream,
        };
        ai_req.tools = tools_opt;
        ai_req.tool_choice = tool_choice;
        ai_req.parallel_tool_calls = disable_parallel_tool_calls.map(|disabled| !disabled);
        ai_req.response_format = response_format;
        ai_req.reasoning = reasoning;
        if let Some(context) = req.context_management.filter(|value| !value.is_null()) {
            ai_req
                .provider_options
                .anthropic
                .get_or_insert_default()
                .context_edits = Some(context);
        }
        ai_req.parameters.top_k = req.top_k;
        let container = req.container.as_ref().and_then(|value| {
            value
                .as_str()
                .or_else(|| value.get("id").and_then(Value::as_str))
        });
        for tool in &mut native_tools {
            if let NativeTool::CodeExecution(tool) = tool {
                tool.container = container.map(str::to_owned);
            }
        }
        ai_req.parameters.cache.retention = req
            .cache_control
            .as_ref()
            .filter(|control| control.get("type").and_then(Value::as_str) == Some("ephemeral"))
            .and_then(|control| match control.get("ttl").and_then(Value::as_str) {
                Some("1h") => Some(CacheRetention::Extended),
                Some("5m") => Some(CacheRetention::Default),
                None if control.get("ttl").is_none() => Some(CacheRetention::Default),
                _ => None,
            });
        ai_req.parameters.end_user_id = req
            .metadata
            .and_then(|mut metadata| metadata.as_object_mut()?.remove("user_id"))
            .and_then(|user_id| match user_id {
                Value::String(user_id) if !user_id.is_empty() => Some(user_id),
                _ => None,
            });
        ai_req.parameters.service_tier = req.service_tier.and_then(|tier| match tier.as_str() {
            "auto" => Some(ServiceTier::Auto),
            "standard_only" => Some(ServiceTier::Default),
            _ => None,
        });
        ai_req.parameters.native_tools = native_tools;
        ai_req.parameters.resets = resets;
        ai_req.meta.source_protocol = Some(ANTHROPIC_MESSAGES_2023_06_01);
        ai_req.meta.vendor.ingress = ingress;
        ai_req.normalize_parameters();

        Ok(ai_req)
    }
}

// ── Message decoding helpers ──────────────────────────────────────────────────

fn decode_message(msg: AnthropicMessage) -> Result<Vec<AiItem>> {
    let role = match msg.role.as_str() {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        // Claude Code >=2.1.154 uses the official mid-conversation system messages feature,
        // embedding {"role":"system"} inside the messages array for skill/hook context.
        // See: https://platform.claude.com/docs/en/build-with-claude/mid-conversation-system-messages
        "system" => Role::System,
        other => anyhow::bail!("unknown Anthropic role: {other}"),
    };

    anyhow::ensure!(
        msg.clear_at.is_none()
            || (role == Role::System
                && matches!(msg.clear_at.as_deref(), Some("never" | "next_user_message"))),
        "Invalid Anthropic system message clear_at"
    );
    anyhow::ensure!(
        msg.clear_at.as_deref() != Some("next_user_message")
            || !matches!(&msg.content, AnthropicContent::Blocks(blocks)
                if blocks.iter().any(|block| block.cache_control().is_some())),
        "Turn-scoped Anthropic system messages cannot carry cache_control"
    );
    let clear_meta = msg.clear_at.map(|clear_at| {
        stravia_runtime_contract::protocol::ir::AiItemMetadata::boxed(
            serde_json::json!({"__stravia_anthropic_clear_at": clear_at}),
        )
    });

    if role == Role::User
        && let AnthropicContent::Blocks(blocks) = msg.content
    {
        return decode_user_blocks(blocks);
    }

    let (content, tool_calls, tool_call_id) = match msg.content {
        AnthropicContent::Text(t) => (MessageContent::Text(t.into()), None, None),
        AnthropicContent::Blocks(blocks) => {
            let mut content_blocks = Vec::with_capacity(blocks.len());
            let mut tcs: Vec<ToolCall> = Vec::new();
            let mut tc_id: Option<String> = None;
            let mut thinking_texts: Vec<String> = Vec::new();

            for block in blocks {
                match block {
                    AnthropicContentBlock::Text {
                        text,
                        cache_control,
                        ..
                    } => {
                        content_blocks.push(ContentBlock::Text {
                            text: text.into(),
                            cache_control: cache_control.as_ref().map(map_cache_control),
                        });
                    }
                    AnthropicContentBlock::Thinking {
                        thinking,
                        signature,
                        ..
                    } => {
                        let is_synthetic_marker = signature.as_deref().is_some_and(
                            stravia_runtime_contract::protocol::ir::is_stravia_signature_marker,
                        );
                        if role == Role::Assistant && !is_synthetic_marker && !thinking.is_empty() {
                            let cleaned =
                                stravia_runtime_contract::protocol::ir::strip_stravia_activity_lines(
                                    &thinking,
                                );
                            let effective = cleaned.as_deref().unwrap_or(thinking.as_str());
                            if !effective.is_empty() {
                                thinking_texts.push(effective.to_owned());
                            }
                        }
                        content_blocks.push(ContentBlock::Thinking {
                            thinking,
                            signature,
                        });
                    }
                    AnthropicContentBlock::RedactedThinking { data } => {
                        content_blocks.push(ContentBlock::RedactedThinking { data });
                    }
                    AnthropicContentBlock::Image {
                        source,
                        cache_control,
                        ..
                    } => {
                        content_blocks.push(ContentBlock::Image {
                            source: map_image_source(source)?,
                            detail: None,
                            cache_control: cache_control.as_ref().map(map_cache_control),
                        });
                    }
                    AnthropicContentBlock::ToolUse {
                        id,
                        name,
                        input,
                        cache_control,
                        ..
                    } => {
                        tcs.push(ToolCall::json(id.clone(), name.clone(), input.to_string()));
                        content_blocks.push(ContentBlock::ToolUse {
                            id: id.into(),
                            name,
                            input,
                            cache_control: cache_control.as_ref().map(map_cache_control),
                        });
                    }
                    AnthropicContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        cache_control,
                        ..
                    } => {
                        tc_id = Some(tool_use_id.clone());
                        let mut content = content.unwrap_or(Value::Null);
                        normalize_result_cache(&mut content)?;
                        let content_kind = if content.is_string() || content.is_array() {
                            stravia_runtime_contract::protocol::ir::ToolResultContentKind::ContentBlocks
                        } else {
                            stravia_runtime_contract::protocol::ir::ToolResultContentKind::Json
                        };
                        content_blocks.push(ContentBlock::ToolResult {
                            tool_use_id: tool_use_id.into(),
                            content,
                            content_kind: Some(content_kind),
                            is_error: None,
                            cache_control: cache_control.as_ref().map(map_cache_control),
                        });
                    }
                    AnthropicContentBlock::ServerToolUse { .. }
                    | AnthropicContentBlock::WebSearchToolResult { .. }
                    | AnthropicContentBlock::WebFetchToolResult { .. }
                    | AnthropicContentBlock::CodeExecutionToolResult { .. }
                    | AnthropicContentBlock::BashCodeExecutionToolResult { .. }
                    | AnthropicContentBlock::TextEditorCodeExecutionToolResult { .. }
                    | AnthropicContentBlock::ToolSearchToolResult { .. } => {
                        content_blocks.push(decode_server_tool_block(block));
                    }
                    AnthropicContentBlock::Document {
                        source,
                        title,
                        context,
                        cache_control,
                        ..
                    } => {
                        content_blocks.push(map_document_block(
                            source,
                            title,
                            context,
                            cache_control,
                        )?);
                    }
                    AnthropicContentBlock::InputAudio { source, .. } => {
                        content_blocks.push(ContentBlock::Audio {
                            source: MediaSource::Base64 {
                                media_type: source.media_type,
                                data: source.data,
                            },
                        });
                    }
                }
            }

            let tool_calls_opt = if tcs.is_empty() { None } else { Some(tcs) };

            let meta = clear_meta.or_else(|| build_reasoning_meta(&thinking_texts));

            if role != Role::System
                && content_blocks.len() == 1
                && let ContentBlock::Text {
                    text,
                    cache_control: None,
                } = &content_blocks[0]
            {
                return Ok(vec![AiItem {
                    role,
                    content: MessageContent::Text(text.clone()),
                    tool_calls: tool_calls_opt,
                    tool_call_id: (tc_id).map(Into::into),
                    meta,
                }]);
            }

            return Ok(vec![AiItem {
                role,
                content: MessageContent::Blocks(content_blocks),
                tool_calls: tool_calls_opt,
                tool_call_id: (tc_id).map(Into::into),
                meta,
            }]);
        }
    };

    Ok(vec![AiItem {
        role,
        content,
        tool_calls,
        tool_call_id,
        meta: clear_meta,
    }])
}

/// Build `meta = {"reasoning_content": ...}` so the OpenAI-compat encoder can
/// re-emit thinking text as a top-level `reasoning_content` field on assistant
/// messages (required by providers like Xiaomi Mimo / DeepSeek thinking mode).
fn build_reasoning_meta(
    thinking_texts: &[String],
) -> Option<Box<stravia_runtime_contract::protocol::ir::AiItemMetadata>> {
    if thinking_texts.is_empty() {
        return None;
    }
    let joined = thinking_texts.join("\n\n");
    if joined.is_empty() {
        return None;
    }
    Some(
        stravia_runtime_contract::protocol::ir::AiItemMetadata::boxed(
            serde_json::json!({ "reasoning_content": joined }),
        ),
    )
}

fn decode_user_blocks(blocks: Vec<AnthropicContentBlock>) -> Result<Vec<AiItem>> {
    let mut messages: Vec<AiItem> = Vec::new();
    let mut user_blocks: Vec<ContentBlock> = Vec::new();

    for block in blocks {
        match block {
            AnthropicContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                cache_control,
                ..
            } => {
                flush_user_blocks(&mut messages, std::mem::take(&mut user_blocks));
                let mut content = content.unwrap_or_else(|| Value::String(String::new()));
                normalize_result_cache(&mut content)?;
                let content_kind = if content.is_array() {
                    "content_blocks"
                } else {
                    "json"
                };
                let meta = Some(
                    stravia_runtime_contract::protocol::ir::AiItemMetadata::boxed(
                        serde_json::json!({
                            (stravia_runtime_contract::protocol::ir::TOOL_RESULT_CONTENT_KIND_META): content_kind
                        }),
                    ),
                );
                let content = match content {
                    Value::String(text) if is_error.is_none() && cache_control.is_none() => {
                        MessageContent::Text(text.into())
                    }
                    content => MessageContent::Blocks(vec![ContentBlock::ToolResult {
                        tool_use_id: tool_use_id.clone().into(),
                        content,
                        content_kind: Some(if content_kind == "content_blocks" {
                            stravia_runtime_contract::protocol::ir::ToolResultContentKind::ContentBlocks
                        } else {
                            stravia_runtime_contract::protocol::ir::ToolResultContentKind::Json
                        }),
                        is_error,
                        cache_control: cache_control.as_ref().map(map_cache_control),
                    }]),
                };
                messages.push(AiItem {
                    role: Role::Tool,
                    content,
                    tool_calls: None,
                    tool_call_id: Some((tool_use_id).into()),
                    meta,
                });
            }
            AnthropicContentBlock::Text {
                text,
                cache_control,
                ..
            } => {
                user_blocks.push(ContentBlock::Text {
                    text: text.into(),
                    cache_control: cache_control.as_ref().map(map_cache_control),
                });
            }
            AnthropicContentBlock::Thinking {
                thinking,
                signature,
                ..
            } => {
                user_blocks.push(ContentBlock::Thinking {
                    thinking,
                    signature,
                });
            }
            AnthropicContentBlock::RedactedThinking { data } => {
                user_blocks.push(ContentBlock::RedactedThinking { data });
            }
            AnthropicContentBlock::Image {
                source,
                cache_control,
                ..
            } => {
                user_blocks.push(ContentBlock::Image {
                    source: map_image_source(source)?,
                    detail: None,
                    cache_control: cache_control.as_ref().map(map_cache_control),
                });
            }
            AnthropicContentBlock::ToolUse {
                id,
                name,
                input,
                cache_control,
                ..
            } => {
                user_blocks.push(ContentBlock::ToolUse {
                    id: id.into(),
                    name,
                    input,
                    cache_control: cache_control.as_ref().map(map_cache_control),
                });
            }
            AnthropicContentBlock::ServerToolUse { .. }
            | AnthropicContentBlock::WebSearchToolResult { .. }
            | AnthropicContentBlock::WebFetchToolResult { .. }
            | AnthropicContentBlock::CodeExecutionToolResult { .. }
            | AnthropicContentBlock::BashCodeExecutionToolResult { .. }
            | AnthropicContentBlock::TextEditorCodeExecutionToolResult { .. }
            | AnthropicContentBlock::ToolSearchToolResult { .. } => {
                user_blocks.push(decode_server_tool_block(block));
            }
            AnthropicContentBlock::Document {
                source,
                title,
                context,
                cache_control,
                ..
            } => {
                user_blocks.push(map_document_block(source, title, context, cache_control)?);
            }
            AnthropicContentBlock::InputAudio { source, .. } => {
                user_blocks.push(ContentBlock::Audio {
                    source: MediaSource::Base64 {
                        media_type: source.media_type,
                        data: source.data,
                    },
                });
            }
        }
    }

    flush_user_blocks(&mut messages, user_blocks);
    Ok(messages)
}

fn flush_user_blocks(messages: &mut Vec<AiItem>, user_blocks: Vec<ContentBlock>) {
    if !user_blocks.is_empty() {
        let content = if user_blocks.len() == 1
            && let ContentBlock::Text {
                text,
                cache_control: None,
            } = &user_blocks[0]
        {
            MessageContent::Text(text.clone())
        } else {
            MessageContent::Blocks(user_blocks)
        };
        messages.push(AiItem {
            role: Role::User,
            content,
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        });
    }
}

fn decode_server_tool_block(block: AnthropicContentBlock) -> ContentBlock {
    match block {
        AnthropicContentBlock::ServerToolUse {
            id,
            name,
            input,
            cache_control,
        } => ContentBlock::ServerToolUse {
            id: id.into(),
            name,
            input,
            server_type: Some("server_tool_use".into()),
            cache_control: cache_control.as_ref().map(map_cache_control),
        },
        AnthropicContentBlock::WebSearchToolResult {
            tool_use_id,
            content,
            cache_control,
        } => ContentBlock::ServerToolResult {
            tool_use_id: tool_use_id.into(),
            content,
            content_kind: None,
            server_type: Some("web_search_tool_result".into()),
            cache_control: cache_control.as_ref().map(map_cache_control),
        },
        AnthropicContentBlock::WebFetchToolResult {
            tool_use_id,
            content,
            cache_control,
        } => ContentBlock::ServerToolResult {
            tool_use_id: tool_use_id.into(),
            content,
            content_kind: None,
            server_type: Some("web_fetch_tool_result".into()),
            cache_control: cache_control.as_ref().map(map_cache_control),
        },
        AnthropicContentBlock::CodeExecutionToolResult {
            tool_use_id,
            content,
            cache_control,
        } => ContentBlock::ServerToolResult {
            tool_use_id: tool_use_id.into(),
            content,
            content_kind: None,
            server_type: Some("code_execution_tool_result".into()),
            cache_control: cache_control.as_ref().map(map_cache_control),
        },
        AnthropicContentBlock::BashCodeExecutionToolResult {
            tool_use_id,
            content,
            cache_control,
        } => ContentBlock::ServerToolResult {
            tool_use_id: tool_use_id.into(),
            content,
            content_kind: None,
            server_type: Some("bash_code_execution_tool_result".into()),
            cache_control: cache_control.as_ref().map(map_cache_control),
        },
        AnthropicContentBlock::TextEditorCodeExecutionToolResult {
            tool_use_id,
            content,
            cache_control,
        } => ContentBlock::ServerToolResult {
            tool_use_id: tool_use_id.into(),
            content,
            content_kind: None,
            server_type: Some("text_editor_code_execution_tool_result".into()),
            cache_control: cache_control.as_ref().map(map_cache_control),
        },
        AnthropicContentBlock::ToolSearchToolResult {
            tool_use_id,
            content,
            cache_control,
        } => ContentBlock::ServerToolResult {
            tool_use_id: tool_use_id.into(),
            content,
            content_kind: None,
            server_type: Some("tool_search_tool_result".into()),
            cache_control: cache_control.as_ref().map(map_cache_control),
        },
        _ => unreachable!("decode_server_tool_block only accepts server tool blocks"),
    }
}

// ── Type-mapping helpers ──────────────────────────────────────────────────────

// 原生工具结果在媒体入库时按 ContentBlock 读取，嵌套断点也须使用 IR 格式。
fn normalize_result_cache(content: &mut Value) -> Result<()> {
    if let Value::Array(parts) = content {
        for part in parts {
            if matches!(
                part["type"].as_str(),
                Some("text" | "image" | "document" | "search_result")
            ) && let Some(cache) = part.get_mut("cache_control").filter(|cc| !cc.is_null())
            {
                let wire = serde_json::from_value::<WireCacheControl>(cache.take())?;
                *cache = serde_json::to_value(map_cache_control(&wire))?;
            }
        }
    }
    Ok(())
}

fn map_cache_control(
    cc: &WireCacheControl,
) -> stravia_runtime_contract::protocol::ir::CacheControl {
    stravia_runtime_contract::protocol::ir::CacheControl {
        ttl: if cc.ttl.as_deref() == Some("1h") {
            CacheTtl::Ephemeral1h
        } else {
            CacheTtl::Ephemeral5m
        },
        breakpoint_priority: 0,
    }
}

fn map_image_source(src: AnthropicImageSource) -> Result<MediaSource> {
    Ok(match src.source_type.as_str() {
        "base64" => {
            let media_type = src
                .media_type
                .ok_or_else(|| anyhow::anyhow!("Anthropic base64 image requires media_type"))?;
            anyhow::ensure!(
                matches!(
                    media_type.as_str(),
                    "image/jpeg" | "image/png" | "image/gif" | "image/webp"
                ),
                "Unsupported Anthropic image MIME type: {media_type}"
            );
            MediaSource::Base64 {
                media_type,
                data: src
                    .data
                    .ok_or_else(|| anyhow::anyhow!("Anthropic base64 image requires data"))?,
            }
        }
        "url" => MediaSource::Url(
            src.url
                .ok_or_else(|| anyhow::anyhow!("Anthropic URL image requires url"))?,
        ),
        "file" => MediaSource::FileId {
            file_id: src
                .file_id
                .ok_or_else(|| anyhow::anyhow!("Anthropic file image requires file_id"))?,
            detail: None,
        },
        kind => anyhow::bail!("Unsupported Anthropic image source type: {kind}"),
    })
}

fn map_document_block(
    source: WireDocumentSource,
    title: Option<String>,
    context: Option<String>,
    cache_control: Option<WireCacheControl>,
) -> Result<ContentBlock> {
    if source.kind == "file" {
        return Ok(ContentBlock::File {
            source: MediaSource::FileId {
                file_id: source
                    .file_id
                    .ok_or_else(|| anyhow::anyhow!("Anthropic file document requires file_id"))?,
                detail: None,
            },
            media_type: None,
        });
    }
    Ok(ContentBlock::Document {
        source: map_doc_source(source)?,
        title,
        context,
        cache_control: cache_control.as_ref().map(map_cache_control),
    })
}

fn map_doc_source(src: WireDocumentSource) -> Result<IrDocumentSource> {
    Ok(match src.kind.as_str() {
        "base64" => {
            anyhow::ensure!(
                src.media_type.as_deref() == Some("application/pdf"),
                "Anthropic base64 document requires application/pdf MIME type"
            );
            IrDocumentSource::Base64Pdf {
                data: src
                    .data
                    .ok_or_else(|| anyhow::anyhow!("Anthropic base64 document requires data"))?,
            }
        }
        "text" => {
            anyhow::ensure!(
                src.media_type.as_deref() == Some("text/plain"),
                "Anthropic text document requires text/plain MIME type"
            );
            IrDocumentSource::PlainText {
                data: src
                    .data
                    .ok_or_else(|| anyhow::anyhow!("Anthropic text document requires data"))?,
            }
        }
        "url" => IrDocumentSource::Url(
            src.url
                .ok_or_else(|| anyhow::anyhow!("Anthropic URL document requires url"))?,
        ),
        "content" => {
            let content = match src.content {
                Some(Value::String(text)) => vec![ContentBlock::Text {
                    text: text.into(),
                    cache_control: None,
                }],
                Some(Value::Array(values)) => {
                    let mut content = Vec::with_capacity(values.len());
                    for value in values {
                        if !matches!(
                            value.get("type").and_then(Value::as_str),
                            Some("text" | "image")
                        ) {
                            continue;
                        }
                        match serde_json::from_value::<AnthropicContentBlock>(value)? {
                            AnthropicContentBlock::Text {
                                text,
                                cache_control,
                            } => {
                                content.push(ContentBlock::Text {
                                    text: text.into(),
                                    cache_control: cache_control.as_ref().map(map_cache_control),
                                });
                            }
                            AnthropicContentBlock::Image {
                                source,
                                cache_control,
                            } => {
                                content.push(ContentBlock::Image {
                                    source: map_image_source(source)?,
                                    detail: None,
                                    cache_control: cache_control.as_ref().map(map_cache_control),
                                });
                            }
                            _ => unreachable!("document content was filtered to text and image"),
                        }
                    }
                    content
                }
                _ => anyhow::bail!("Anthropic document content must be a string or block array"),
            };
            IrDocumentSource::Blocks { content }
        }
        kind => anyhow::bail!("Unsupported Anthropic document source type: {kind}"),
    })
}

fn parse_tool_choice(v: Value) -> Option<ToolChoice> {
    match v.get("type").and_then(|t| t.as_str()) {
        Some("auto") => Some(ToolChoice::Auto),
        Some("any") => Some(ToolChoice::Required),
        Some("none") => Some(ToolChoice::None),
        Some("tool") => v
            .get("name")
            .and_then(Value::as_str)
            .map(|name| ToolChoice::Named {
                name: name.to_string(),
            }),
        _ => None,
    }
}

fn parse_output_format(
    output_config: Option<Value>,
) -> Result<Option<stravia_runtime_contract::protocol::ir::ResponseFormat>> {
    let Some(mut format) = output_config
        .and_then(|mut config| config.as_object_mut()?.remove("format"))
        .filter(|format| !format.is_null())
    else {
        return Ok(None);
    };
    if format.get("type").and_then(Value::as_str) != Some("json_schema") {
        anyhow::bail!("unsupported Anthropic output_config.format type");
    }
    let schema = format
        .as_object_mut()
        .and_then(|format| format.remove("schema"))
        .filter(|schema| schema.is_object())
        .ok_or_else(|| {
            anyhow::anyhow!("Anthropic output_config.format.schema must be an object")
        })?;
    Ok(Some(
        stravia_runtime_contract::protocol::ir::ResponseFormat::JsonSchema {
            name: "response".into(),
            description: None,
            schema,
            strict: Some(true),
        },
    ))
}

fn parse_output_effort(output_config: Option<&Value>) -> Result<Option<String>> {
    let Some(output_config) = output_config else {
        return Ok(None);
    };
    let output_config = output_config
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("Anthropic output_config must be an object"))?;
    output_config
        .get("effort")
        .filter(|effort| !effort.is_null())
        .map(|effort| {
            effort
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| anyhow::anyhow!("Anthropic output_config.effort must be a string"))
        })
        .transpose()
}

fn parse_summary(display: Option<&str>) -> Option<ReasoningSummary> {
    match display {
        Some("summarized") => Some(ReasoningSummary::Auto),
        Some("omitted") => Some(ReasoningSummary::None),
        _ => None,
    }
}

fn reasoning_from_effort(
    effort: &str,
    summary: Option<ReasoningSummary>,
) -> Result<ReasoningConfig> {
    let level = stravia_runtime_contract::thinking::ThinkingLevel::from_wire(effort)?;
    Ok(ReasoningConfig {
        summary,
        level: Some(level),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests;
