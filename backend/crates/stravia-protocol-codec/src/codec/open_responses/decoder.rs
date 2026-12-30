//! Open Responses 2026-04-24 ingress decoder — produces `AiRequest` directly.

use std::borrow::Cow;
use std::collections::HashMap;

use anyhow::Result;
use serde_json::Value;

use stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24;
use stravia_runtime_contract::protocol::ir::AiItem;
use stravia_runtime_contract::protocol::ir::AiItemAudience;
use stravia_runtime_contract::protocol::ir::AiItemProvenance;
use stravia_runtime_contract::protocol::ir::AiItemStatus;
use stravia_runtime_contract::protocol::ir::AiRequest;
use stravia_runtime_contract::protocol::ir::ContentBlock;
use stravia_runtime_contract::protocol::ir::GenerationConfig;
use stravia_runtime_contract::protocol::ir::MediaSource;
use stravia_runtime_contract::protocol::ir::MessageContent;
use stravia_runtime_contract::protocol::ir::ReasoningConfig;
use stravia_runtime_contract::protocol::ir::ResponseFormat;
use stravia_runtime_contract::protocol::ir::Role;
use stravia_runtime_contract::protocol::ir::StreamConfig;
use stravia_runtime_contract::protocol::ir::ToolCall;
use stravia_runtime_contract::protocol::ir::ToolChoice;
use stravia_runtime_contract::protocol::ir::ToolSpec;
use stravia_runtime_contract::protocol::ir::{
    CacheRetention, CompactionControl, Continuation, NamespaceMember, NativeTool, NativeToolKind,
    ParameterReset, ReasoningSummary, native_tool_from_responses,
};

const RESPONSES_LITE_FUNCTION_NAMESPACE: &str = "functions";

/// 解码、校验或显式重置时识别的顶层字段。
pub const KNOWN_TOP_LEVEL_KEYS: &[&str] = &[
    "model",
    "input",
    "instructions",
    "previous_response_id",
    "conversation",
    "stream",
    "stream_options",
    "temperature",
    "top_p",
    "presence_penalty",
    "frequency_penalty",
    "top_logprobs",
    "max_output_tokens",
    "max_tool_calls",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "reasoning",
    "text",
    "truncation",
    "store",
    "background",
    "metadata",
    "include",
    "user",
    "service_tier",
    "prompt_cache_key",
    "prompt_cache_retention",
    "safety_identifier",
    "context_management",
    "client_metadata",
    "generate",
];

pub struct ResponsesDecoder;

impl ResponsesDecoder {
    pub fn decode_request(&self, mut body: Value) -> Result<AiRequest> {
        let obj = body
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("request body must be a JSON object"))?;
        validate_field_types(obj)?;

        let previous_response_id = match obj.get("previous_response_id") {
            Some(Value::String(id)) if !id.is_empty() => Some(id.clone()),
            Some(Value::Null) | None => None,
            Some(_) => anyhow::bail!("'previous_response_id' must be a non-empty string or null"),
        };
        let model = match obj.get("model") {
            Some(Value::String(model)) if !model.is_empty() => model.clone(),
            Some(Value::Null) | None if previous_response_id.is_some() => String::new(),
            _ => anyhow::bail!("missing 'model' field"),
        };

        let stream = obj.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
        let temperature = obj.get("temperature").and_then(|v| v.as_f64());
        let max_tokens = optional_u32(obj, "max_output_tokens")?;
        let top_p = obj.get("top_p").and_then(|v| v.as_f64());
        let presence_penalty = obj.get("presence_penalty").and_then(Value::as_f64);
        let frequency_penalty = obj.get("frequency_penalty").and_then(Value::as_f64);
        let parallel_tool_calls = obj.get("parallel_tool_calls").and_then(|v| v.as_bool());

        let (instructions, reset_instructions) = match obj.remove("instructions") {
            Some(Value::String(text)) => {
                let reset = text.is_empty();
                (Some(text), reset)
            }
            Some(Value::Null) => (None, true),
            None => (None, false),
            Some(_) => anyhow::bail!("'instructions' must be a string or null"),
        };
        let warmup = obj.get("generate").and_then(Value::as_bool) == Some(false);
        let mut messages: Vec<AiItem> = Vec::new();
        let mut additional_tool_declarations: Vec<ParsedTools> = Vec::new();

        // ── Input items ───────────────────────────────────────────────────────
        let input = obj.remove("input").filter(|value| !value.is_null());
        if let Some(input) = input {
            match input {
                Value::String(text) => {
                    messages.push(AiItem {
                        role: Role::User,
                        content: MessageContent::Text(text.into()),
                        tool_calls: None,
                        tool_call_id: None,
                        meta: None,
                    });
                }
                Value::Array(items) => {
                    let drop_empty_companion_pages = items
                        .iter()
                        .any(|item| !is_empty_companion_page_context(item));
                    // Validate named items first (including forward targets). A repeated
                    // id resolves to the last decoded item, not every occurrence of it.
                    let mut current_items = HashMap::new();
                    for (index, item) in items.iter().enumerate() {
                        let Some(id) = item.get("id").and_then(Value::as_str) else {
                            continue;
                        };
                        if is_item_reference(item)
                            || is_additional_tools_item(item)
                            || (drop_empty_companion_pages && is_empty_companion_page_context(item))
                        {
                            continue;
                        }
                        if let Some(mut message) = decode_input_item(item)? {
                            if !is_standalone_unpaired_tool_output(item) {
                                set_input_graph_metadata(&mut message, item);
                            }
                            current_items.insert(id.to_owned(), (index, message));
                        }
                    }
                    for (index, ref mut item) in items.into_iter().enumerate() {
                        if drop_empty_companion_pages && is_empty_companion_page_context(item) {
                            continue;
                        }
                        if is_additional_tools_item(item) {
                            additional_tool_declarations.push(parse_additional_tools_item(item)?);
                            continue;
                        }
                        let is_reference = is_item_reference(item);
                        if !current_items.is_empty()
                            && let Some((source, message)) = item
                                .get("id")
                                .and_then(Value::as_str)
                                .and_then(|id| current_items.get(id))
                            && (is_reference || index == *source)
                        {
                            messages.push(message.clone());
                            continue;
                        }
                        let decoded = if item.is_object() && input_item_type(item) == "message" {
                            // Graph metadata excludes content. Transfer the text rather
                            // than keeping both wire and IR copies alive for the turn.
                            let content = item.get_mut("content").map(Value::take);
                            decode_message_item(item, content.map(Cow::Owned))?
                        } else {
                            decode_input_item(item)?
                        };
                        if let Some(mut message) = decoded {
                            if !is_reference && !is_standalone_unpaired_tool_output(item) {
                                set_input_graph_metadata(&mut message, item);
                            }
                            messages.push(message);
                        }
                    }
                }
                _ => anyhow::bail!("'input' must be a string or array"),
            }
            if messages.is_empty() && !warmup {
                anyhow::bail!("no messages found in input");
            }
        } else if previous_response_id.is_none() && !warmup {
            anyhow::bail!("missing 'input' field");
        }

        // ── Tools ─────────────────────────────────────────────────────────────
        let mut parsed_tools = parse_tools(obj.get("tools"))?;
        let top_has_callable_tools = parsed_tools
            .tools
            .as_ref()
            .is_some_and(|tools| !tools.is_empty())
            || parsed_tools
                .native_tools
                .iter()
                .any(|tool| !matches!(tool, NativeTool::WebSearch(_)));
        let merged_additional_tools =
            !top_has_callable_tools && !additional_tool_declarations.is_empty();
        if merged_additional_tools {
            merge_additional_tools(&mut parsed_tools, additional_tool_declarations);
        }
        let ParsedTools {
            tools,
            native_tools,
        } = parsed_tools;
        let tool_choice = obj.get("tool_choice").and_then(parse_tool_choice);

        // ── Reasoning ─────────────────────────────────────────────────────────
        let reasoning = if let Some(reasoning) = obj.get("reasoning") {
            let summary = reasoning
                .get("summary")
                .and_then(|value| serde_json::from_value(value.clone()).ok());
            ReasoningConfig {
                summary,
                level: reasoning
                    .get("effort")
                    .and_then(Value::as_str)
                    .map(stravia_runtime_contract::thinking::ThinkingLevel::from_wire)
                    .transpose()?,
                ..Default::default()
            }
        } else {
            ReasoningConfig::default()
        };
        let response_format = parse_response_format(obj.get("text"))?;

        // ── Build AiRequest ───────────────────────────────────────────────────
        let mut ai_req = AiRequest::new(model, messages);
        ai_req.instructions = instructions;
        ai_req.generation = GenerationConfig {
            temperature,
            max_tokens,
            top_p,
            presence_penalty,
            frequency_penalty,
            ..Default::default()
        };
        ai_req.stream = StreamConfig {
            enabled: stream,
            include_usage: stream,
        };
        ai_req.tools = tools;
        ai_req.tool_choice = tool_choice;
        ai_req.parallel_tool_calls = parallel_tool_calls;
        ai_req.reasoning = reasoning;
        ai_req.response_format = response_format;
        ai_req.meta.source_protocol = Some(OPEN_RESPONSES_2026_04_24);
        ai_req.meta.vendor.ingress = Default::default();
        ai_req.normalize_parameters();
        let parameters = &mut ai_req.parameters;
        parameters.background = obj.get("background").and_then(Value::as_bool);
        parameters.continuation = previous_response_id
            .map(Continuation::PreviousResponse)
            .or_else(|| {
                obj.get("conversation").and_then(|value| {
                    value
                        .as_str()
                        .or_else(|| value.get("id").and_then(Value::as_str))
                        .map(|id| Continuation::Conversation(id.to_owned()))
                })
            });
        parameters.max_tool_calls = optional_u32(obj, "max_tool_calls")?;
        parameters.logprobs = optional_u32(obj, "top_logprobs")?;
        parameters.store = obj.get("store").and_then(Value::as_bool);
        parameters.metadata = obj
            .get("metadata")
            .and_then(Value::as_object)
            .map(|metadata| {
                metadata
                    .iter()
                    .filter_map(|(key, value)| {
                        value.as_str().map(|value| (key.clone(), value.to_owned()))
                    })
                    .collect()
            });
        parameters.end_user_id = obj
            .get("safety_identifier")
            .and_then(Value::as_str)
            .or_else(|| obj.get("user").and_then(Value::as_str))
            .map(str::to_owned);
        parameters.cache.key = obj
            .get("prompt_cache_key")
            .and_then(Value::as_str)
            .map(str::to_owned);
        parameters.truncation = obj
            .get("truncation")
            .and_then(|value| serde_json::from_value(value.clone()).ok());
        parameters.service_tier = obj
            .get("service_tier")
            .and_then(|value| serde_json::from_value(value.clone()).ok());
        parameters.native_tools = native_tools;
        parameters.compaction = obj
            .get("context_management")
            .and_then(Value::as_array)
            .and_then(|controls| {
                controls
                    .iter()
                    .find(|control| control["type"] == "compaction")
            })
            .map(|control| CompactionControl {
                threshold_tokens: control
                    .get("compact_threshold")
                    .and_then(Value::as_u64)
                    .and_then(|value| u32::try_from(value).ok()),
            });
        if let Some(metadata) = obj.get("client_metadata") {
            parameters.import_client_metadata(metadata.clone());
        }
        parameters.generate = obj.get("generate").and_then(Value::as_bool);
        if ai_req.reasoning.summary.is_none() {
            ai_req.reasoning.summary = obj
                .get("stream_options")
                .and_then(|value| value.get("reasoning_summary_delivery"))
                .and_then(|value| serde_json::from_value::<ReasoningSummary>(value.clone()).ok());
        }
        parameters.verbosity = obj
            .get("text")
            .and_then(|text| text.get("verbosity"))
            .and_then(|value| serde_json::from_value(value.clone()).ok());
        parameters.cache.retention = obj
            .get("prompt_cache_retention")
            .and_then(Value::as_str)
            .and_then(|value| match value {
                "in_memory" => Some(CacheRetention::Default),
                "24h" => Some(CacheRetention::Extended),
                _ => None,
            });
        let has_merged_additional_tools = merged_additional_tools
            && (ai_req.tools.as_ref().is_some_and(|tools| !tools.is_empty())
                || !ai_req.parameters.native_tools.is_empty());
        let parameters = &mut ai_req.parameters;
        if reset_instructions {
            parameters.reset(ParameterReset::Instructions);
        }
        for (field, reset) in [
            ("tools", ParameterReset::NativeTools),
            ("temperature", ParameterReset::Temperature),
            ("top_p", ParameterReset::TopP),
            ("presence_penalty", ParameterReset::PresencePenalty),
            ("frequency_penalty", ParameterReset::FrequencyPenalty),
            ("max_output_tokens", ParameterReset::MaxTokens),
            ("parallel_tool_calls", ParameterReset::ParallelToolCalls),
            ("background", ParameterReset::Background),
            ("max_tool_calls", ParameterReset::MaxToolCalls),
            ("previous_response_id", ParameterReset::Continuation),
            ("conversation", ParameterReset::Continuation),
            ("prompt_cache_key", ParameterReset::CacheKey),
            ("prompt_cache_retention", ParameterReset::CacheRetention),
            ("top_logprobs", ParameterReset::Logprobs),
            ("truncation", ParameterReset::Truncation),
            ("store", ParameterReset::Store),
            ("service_tier", ParameterReset::ServiceTier),
            ("reasoning", ParameterReset::Reasoning),
            ("safety_identifier", ParameterReset::EndUser),
            ("user", ParameterReset::EndUser),
        ] {
            if field == "tools" && has_merged_additional_tools {
                continue;
            }
            if obj.get(field).is_some_and(|value| {
                value.is_null()
                    || value.as_str().is_some_and(str::is_empty)
                    || value.as_array().is_some_and(Vec::is_empty)
            }) {
                parameters.reset(reset);
            }
        }
        for (parent, field, reset) in [
            ("reasoning", "effort", ParameterReset::ReasoningLevel),
            ("reasoning", "summary", ParameterReset::ReasoningSummary),
            ("text", "format", ParameterReset::ResponseFormat),
            ("text", "verbosity", ParameterReset::Verbosity),
        ] {
            if obj.get(parent).is_some_and(Value::is_null)
                || obj
                    .get(parent)
                    .and_then(|value| value.get(field))
                    .is_some_and(Value::is_null)
            {
                parameters.reset(reset);
            }
        }
        if obj
            .get("text")
            .and_then(|value| value.pointer("/format/strict"))
            .is_some_and(Value::is_null)
        {
            parameters.reset(ParameterReset::ResponseFormatStrict);
        }

        Ok(ai_req)
    }
}

pub fn decode_effective_response_profile(
    model: &str,
    profile: &serde_json::Map<String, Value>,
) -> Result<AiRequest> {
    let mut body = profile.clone();
    // Response descriptions are nullable; request descriptions are not.
    if let Some(format) = body
        .get_mut("text")
        .and_then(|text| text.get_mut("format"))
        .and_then(Value::as_object_mut)
        && format.get("type").and_then(Value::as_str) == Some("json_schema")
        && format.get("description").is_some_and(Value::is_null)
    {
        format.remove("description");
    }
    body.insert("model".into(), Value::String(model.to_owned()));
    body.insert(
        "input".into(),
        Value::String("effective response profile".into()),
    );
    ResponsesDecoder.decode_request(Value::Object(body))
}

fn optional_u32(obj: &serde_json::Map<String, Value>, field: &str) -> Result<Option<u32>> {
    let Some(value) = obj.get(field) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    value
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
        .map(Some)
        .ok_or_else(|| anyhow::anyhow!("'{field}' must be an integer between 0 and {}", u32::MAX))
}

fn validate_field_types(obj: &serde_json::Map<String, Value>) -> Result<()> {
    if let Some(control) = obj
        .get("context_management")
        .filter(|value| !value.is_null())
    {
        let controls = control
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("context_management must be an array or null"))?;
        for control in controls {
            let object = control
                .as_object()
                .ok_or_else(|| anyhow::anyhow!("context_management entry must be an object"))?;
            if object
                .get("type")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            {
                anyhow::bail!("context_management entry requires a type");
            }
            if object.get("type").and_then(Value::as_str) == Some("compaction")
                && object
                    .get("compact_threshold")
                    .is_some_and(|value| value.as_i64().is_none_or(|threshold| threshold <= 0))
            {
                anyhow::bail!("compact_threshold must be a positive integer");
            }
        }
    }
    for field in ["stream", "background", "store", "parallel_tool_calls"] {
        if let Some(value) = obj.get(field)
            && !value.is_null()
            && !value.is_boolean()
        {
            anyhow::bail!("'{field}' must be a boolean or null");
        }
    }
    for field in [
        "temperature",
        "top_p",
        "presence_penalty",
        "frequency_penalty",
    ] {
        if let Some(value) = obj.get(field)
            && !value.is_null()
            && !value.is_number()
        {
            anyhow::bail!("'{field}' must be a number or null");
        }
    }
    for field in ["max_output_tokens", "max_tool_calls", "top_logprobs"] {
        if let Some(value) = obj.get(field)
            && !value.is_null()
            && value.as_u64().is_none()
        {
            anyhow::bail!("'{field}' must be a non-negative integer or null");
        }
    }
    for field in [
        "safety_identifier",
        "prompt_cache_key",
        "truncation",
        "service_tier",
    ] {
        if let Some(value) = obj.get(field)
            && !value.is_null()
            && !value.is_string()
        {
            anyhow::bail!("'{field}' must be a string or null");
        }
    }
    for field in ["reasoning", "stream_options", "metadata", "text"] {
        if let Some(value) = obj.get(field)
            && !value.is_null()
            && !value.is_object()
        {
            anyhow::bail!("'{field}' must be an object or null");
        }
    }
    if let Some(value) = obj.get("include")
        && !value.is_null()
        && !value
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_string))
    {
        anyhow::bail!("'include' must be an array of strings or null");
    }
    if let Some(value) = obj.get("tools")
        && !value.is_null()
        && !value.is_array()
    {
        anyhow::bail!("'tools' must be an array or null");
    }
    if let Some(value) = obj.get("tool_choice")
        && !value.is_null()
        && !value.is_string()
        && !value.is_object()
    {
        anyhow::bail!("'tool_choice' must be a string, object, or null");
    }
    if let Some(reasoning) = obj.get("reasoning").and_then(Value::as_object) {
        validate_reasoning_object(reasoning)?;
    }

    if let Some(text) = obj.get("text").and_then(Value::as_object) {
        validate_text_object(text)?;
    }
    Ok(())
}

fn validate_reasoning_object(reasoning: &serde_json::Map<String, Value>) -> Result<()> {
    if let Some(value) = reasoning.get("effort")
        && !value.is_null()
        && !value.as_str().is_some_and(|value| {
            matches!(
                value,
                "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
            )
        })
    {
        anyhow::bail!("unsupported 'reasoning.effort' value");
    }
    if let Some(value) = reasoning.get("summary")
        && !value.is_null()
        && !value.is_string()
    {
        anyhow::bail!("'reasoning.summary' must be a string or null");
    }
    Ok(())
}

fn validate_text_object(text: &serde_json::Map<String, Value>) -> Result<()> {
    if let Some(verbosity) = text.get("verbosity")
        && !verbosity.is_null()
        && !verbosity
            .as_str()
            .is_some_and(|value| matches!(value, "low" | "medium" | "high"))
    {
        anyhow::bail!("unsupported 'text.verbosity' value");
    }
    if let Some(format) = text.get("format") {
        validate_text_format(format)?;
    }
    Ok(())
}

fn validate_text_format(format: &Value) -> Result<()> {
    if format.is_null() {
        return Ok(());
    }
    let object = format
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("'text.format' must be an object or null"))?;
    match object.get("type").and_then(Value::as_str) {
        Some("text") => Ok(()),
        Some("json_schema") => {
            let name = object
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| {
                    (1..=64).contains(&name.len())
                        && name
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
                })
                .ok_or_else(|| {
                    anyhow::anyhow!("'text.format.name' must match ^[a-zA-Z0-9_-]{{1,64}}$")
                })?;
            let _ = name;
            if !object.get("schema").is_some_and(Value::is_object) {
                anyhow::bail!("'text.format.schema' must be an object");
            }
            if object
                .get("description")
                .is_some_and(|value| !value.is_string())
            {
                anyhow::bail!("'text.format.description' must be a string");
            }
            if object
                .get("strict")
                .is_some_and(|value| !value.is_null() && !value.is_boolean())
            {
                anyhow::bail!("'text.format.strict' must be a boolean or null");
            }
            Ok(())
        }
        _ => anyhow::bail!("unsupported 'text.format.type' value"),
    }
}

fn parse_response_format(text: Option<&Value>) -> Result<Option<ResponseFormat>> {
    let Some(format) = text
        .and_then(Value::as_object)
        .and_then(|text| text.get("format"))
        .filter(|format| !format.is_null())
    else {
        return Ok(None);
    };
    let object = format
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("'text.format' must be an object or null"))?;
    match object.get("type").and_then(Value::as_str) {
        Some("text") => Ok(Some(ResponseFormat::Text)),
        Some("json_schema") => Ok(Some(ResponseFormat::JsonSchema {
            name: object
                .get("name")
                .and_then(Value::as_str)
                .expect("validated text.format.name")
                .to_owned(),
            description: object
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_owned),
            schema: object
                .get("schema")
                .expect("validated text.format.schema")
                .clone(),
            strict: object.get("strict").and_then(Value::as_bool),
        })),
        _ => anyhow::bail!("unsupported 'text.format.type' value"),
    }
}

fn is_item_reference(item: &Value) -> bool {
    match item.get("type") {
        Some(Value::String(item_type)) => item_type == "item_reference",
        None => item
            .as_object()
            .is_some_and(|item| item.len() == 1 && item.contains_key("id")),
        _ => false,
    }
}

pub(super) fn set_input_graph_metadata(item: &mut AiItem, wire: &Value) {
    // Raw items already preserve every wire field. Copying their payload into
    // graph metadata duplicates media outside the content externalization path.
    if !crate::ir_semantics::item_kind(item).semantics().standalone {
        let extras: serde_json::Map<String, Value> = wire
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(key, _)| {
                !key.starts_with("__")
                    && !matches!(
                        key.as_str(),
                        "type"
                            | "id"
                            | "status"
                            | "role"
                            | "content"
                            | "summary"
                            | "encrypted_content"
                            | "call_id"
                            | "name"
                            | "arguments"
                            | "input"
                            | "output"
                            | "phase"
                            | "stravia_activity"
                    )
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if !extras.is_empty() {
            item.meta
                .get_or_insert_with(Default::default)
                .insert_extension("__open_responses_item_fields", Value::Object(extras))
                .expect("item fields is not reserved");
        }
    }
    let id = wire
        .get("id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let status = match wire.get("status").and_then(Value::as_str) {
        Some("in_progress") => Some(AiItemStatus::InProgress),
        Some("completed") => Some(AiItemStatus::Completed),
        Some("incomplete") => Some(AiItemStatus::Incomplete),
        Some("failed") => Some(AiItemStatus::Failed),
        _ => None,
    };
    item.set_graph_metadata(
        id,
        status,
        AiItemProvenance::Client,
        AiItemAudience::Provider,
    );
}

// ── Input item decoding ───────────────────────────────────────────────────────
fn input_item_type(item: &Value) -> &str {
    item.get("type")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| {
            if is_item_reference(item) {
                "item_reference"
            } else {
                "message"
            }
        })
}

pub(super) fn reasoning_texts(item: &Value) -> [Vec<String>; 2] {
    ["summary", "content"].map(|field| {
        item.get(field)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .map(str::to_owned)
            .collect()
    })
}

/// Decode a borrowed wire item without resolving references or consuming its fields.
pub fn decode_input_item(item: &Value) -> Result<Option<AiItem>> {
    let item_type = input_item_type(item);
    item.as_object()
        .ok_or_else(|| anyhow::anyhow!("input item must be an object"))?;

    use crate::ir_semantics::AiItemKind;
    if let Some(kind @ (AiItemKind::ToolSearchCall | AiItemKind::ToolSearchOutput)) =
        super::native_output_kind(item_type)
    {
        for key in ["id", "call_id", "execution", "status"] {
            anyhow::ensure!(
                item[key].is_null() || item[key].is_string(),
                "{item_type} {key} must be a string or null"
            );
        }
        let raw = item.clone();
        let block = if kind == AiItemKind::ToolSearchCall {
            ContentBlock::ToolSearchCall { raw }
        } else {
            ContentBlock::ToolSearchOutput { raw }
        };
        return Ok(Some(AiItem {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![block]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }));
    }
    match item_type {
        "agent_message" => {
            use stravia_runtime_contract::protocol::ir::{AgentMessageBlock, AgentMessagePart};
            let field = |key: &str| -> Result<Option<String>> {
                match item.get(key) {
                    None | Some(Value::Null) => Ok(None),
                    Some(Value::String(value)) => Ok(Some(value.clone())),
                    _ => anyhow::bail!("agent_message {key} must be a string or null"),
                }
            };
            let parts = item["content"]
                .as_array()
                .filter(|parts| !parts.is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!("agent_message requires a non-empty content array")
                })?;
            let mut content = Vec::with_capacity(parts.len());
            for part in parts {
                content.push(match part.get("type").and_then(Value::as_str) {
                    Some("input_text") => AgentMessagePart::Text(
                        part["text"]
                            .as_str()
                            .ok_or_else(|| {
                                anyhow::anyhow!("agent_message input_text requires text")
                            })?
                            .to_owned(),
                    ),
                    Some("encrypted_content") => AgentMessagePart::EncryptedContent(
                        part["encrypted_content"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                anyhow::anyhow!(
                                    "agent_message requires non-empty encrypted_content"
                                )
                            })?
                            .to_owned(),
                    ),
                    _ => anyhow::bail!("unsupported agent_message content part"),
                });
            }
            let message = AgentMessageBlock {
                id: field("id")?,
                author: field("author")?,
                recipient: field("recipient")?,
                content,
            };
            Ok(Some(AiItem {
                role: Role::User,
                content: MessageContent::Blocks(vec![ContentBlock::AgentMessage(Box::new(
                    message,
                ))]),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            }))
        }
        "compaction" | "compaction_trigger" => {
            let block = if item_type == "compaction" {
                let encrypted_content = item
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        anyhow::anyhow!("compaction requires non-empty encrypted_content")
                    })?;
                anyhow::ensure!(
                    !encrypted_content.starts_with("stravia.compaction.v1."),
                    "legacy Stravia compaction envelopes are unsupported"
                );
                ContentBlock::Compaction {
                    encrypted_content: encrypted_content.to_owned(),
                }
            } else {
                ContentBlock::CompactionTrigger {}
            };
            if item
                .get("id")
                .is_some_and(|id| !id.is_null() && id.as_str().is_none_or(str::is_empty))
            {
                anyhow::bail!("native compaction item id must be a non-empty string or null");
            }
            let meta = serde_json::json!({"__open_responses_item": item});
            let mut canonical = AiItem {
                role: Role::Assistant,
                content: MessageContent::Blocks(vec![block]),
                tool_calls: None,
                tool_call_id: None,
                meta: Some(stravia_runtime_contract::protocol::ir::AiItemMetadata::boxed(meta)),
            };
            set_input_graph_metadata(&mut canonical, item);
            Ok(Some(canonical))
        }
        "item_reference" => {
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| anyhow::anyhow!("item_reference missing 'id'"))?;
            Ok(Some(AiItem {
                role: Role::User,
                content: MessageContent::Text(String::new().into()),
                tool_calls: None,
                tool_call_id: None,
                meta: Some(
                    stravia_runtime_contract::protocol::ir::AiItemMetadata::boxed(
                        serde_json::json!({
                            "__open_responses_item_reference": id
                        }),
                    ),
                ),
            }))
        }
        "reasoning" => {
            let [summary, content] = reasoning_texts(item);
            let signature = item
                .get("encrypted_content")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            Ok(Some(AiItem::reasoning(summary, content, signature)))
        }
        "function_call_output" | "custom_tool_call_output"
            if is_standalone_unpaired_tool_output(item) =>
        {
            Ok(Some(decode_standalone_tool_output(item, item_type)?))
        }
        "function_call_output" | "custom_tool_call_output" => {
            let is_custom = item_type == "custom_tool_call_output";
            let call_id = item
                .get("call_id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| anyhow::anyhow!("{item_type} missing 'call_id'"))?
                .to_string();
            let output = item
                .get("output")
                .ok_or_else(|| anyhow::anyhow!("{item_type} missing 'output'"))?;
            let content = match output {
                Value::String(text) => MessageContent::Text(text.clone().into()),
                Value::Array(parts)
                    if is_custom
                        && parts.len() > 1
                        && parts.iter().all(|part| part["type"] == "input_text") =>
                {
                    let blocks = parts
                        .iter()
                        .map(|part| {
                            let text = part["text"].as_str().ok_or_else(|| {
                                anyhow::anyhow!("custom_tool_call_output input_text requires text")
                            })?;
                            Ok(ContentBlock::Text {
                                text: text.to_owned().into(),
                                cache_control: None,
                            })
                        })
                        .collect::<Result<Vec<_>>>()?;
                    MessageContent::Blocks(blocks)
                }
                Value::Array(_) => decode_message_content(Role::Tool, Cow::Borrowed(output), true)?
                    .ok_or_else(|| anyhow::anyhow!("{item_type} content array is empty"))?,
                _ => anyhow::bail!("{item_type} 'output' must be a string or array"),
            };
            let mut decoded = AiItem {
                role: Role::Tool,
                content,
                tool_calls: None,
                tool_call_id: Some((call_id).into()),
                meta: None,
            }
            .with_plain_tool_text_kind();
            if is_custom {
                decoded.set_custom_tool_output(true);
            }
            Ok(Some(decoded))
        }

        "custom_tool_call" => {
            let call_id = item
                .get("call_id")
                .or_else(|| item.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let name = item
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let input = item
                .get("input")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("custom_tool_call missing string 'input'"))?
                .to_string();
            if call_id.trim().is_empty() || name.trim().is_empty() {
                anyhow::bail!("custom_tool_call requires non-empty call_id and name");
            }
            Ok(Some(AiItem {
                role: Role::Assistant,
                content: MessageContent::Text(String::new().into()),
                tool_calls: Some(vec![ToolCall::plain_text(call_id, name, input)]),
                tool_call_id: None,
                meta: None,
            }))
        }

        "function_call" => {
            let call_id = item
                .get("call_id")
                .or_else(|| item.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let name = item
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            // 客户端入参回显必须是逐字字节：客户端可能原样回送平台已下发的
            // 字节，这里不做校验、不补全、不替换。
            let arguments = item
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}")
                .to_string();
            if call_id.trim().is_empty() || name.trim().is_empty() {
                anyhow::bail!("function_call requires non-empty call_id and name");
            }
            Ok(Some(AiItem {
                role: Role::Assistant,
                content: MessageContent::Text(String::new().into()),
                tool_calls: Some(vec![ToolCall::json(call_id, name, arguments)]),
                tool_call_id: None,
                meta: None,
            }))
        }

        "additional_tools" => {
            parse_additional_tools_item(item)?;
            Ok(None)
        }

        "configuration_update" => decode_configuration_update_item(item),

        "message" => decode_message_item(item, item.get("content").map(Cow::Borrowed)),
        other if super::is_registered_extension_item(other) => {
            super::validate_extension_item(item, true)?;
            Ok(Some(AiItem::unknown(item.clone())))
        }
        other if super::is_namespaced_extension(other) => {
            anyhow::bail!("unregistered input extension: {other}")
        }
        other => anyhow::bail!("unsupported Open Responses input item type: {other}"),
    }
}

fn is_standalone_unpaired_tool_output(item: &Value) -> bool {
    let Some(obj) = item.as_object() else {
        return false;
    };
    if !matches!(
        obj.get("type").and_then(Value::as_str),
        Some("function_call_output" | "custom_tool_call_output")
    ) {
        return false;
    }
    let missing_call_id = match obj.get("call_id") {
        None | Some(Value::Null) => true,
        Some(Value::String(call_id)) => call_id.trim().is_empty(),
        Some(_) => false,
    };
    let has_name = obj
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(|name| !name.trim().is_empty());
    missing_call_id && has_name
}

/// Codex Desktop / ChatGPT Desktop unconditionally attaches empty Companion Page
/// snapshots (`page_id: null`, `document_view: null`) on every turn even when no
/// page is open. Drop those empty snapshots when other input items exist.
fn is_empty_companion_page_context(item: &Value) -> bool {
    if !is_standalone_unpaired_tool_output(item) {
        return false;
    }
    let Some(name) = item.get("name").and_then(Value::as_str).map(str::trim) else {
        return false;
    };
    let is_open_page = name == "codex_apps_open_page";
    let is_selected_part = name.starts_with("codex_apps_selected_page_part_");
    if !is_open_page && !is_selected_part {
        return false;
    }
    let Some(output) = item.get("output") else {
        return false;
    };
    let Value::String(raw) = output else {
        return false;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return true;
    }
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) else {
        return false;
    };
    if is_open_page {
        return !map.is_empty() && map.values().all(Value::is_null);
    }
    let page_null = map.get("page_id").is_some_and(Value::is_null);
    let doc_null = map.get("document_view").is_none_or(Value::is_null);
    let selection_empty = map
        .get("selection")
        .is_none_or(|v| v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty()));
    page_null && doc_null && selection_empty
}

fn escape_xml_attr(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '"' => escaped.push_str("&quot;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn decode_standalone_tool_output(item: &Value, item_type: &str) -> Result<AiItem> {
    let name = item
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("{item_type} missing 'name'"))?;
    let namespace = item
        .get("namespace")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let output = item
        .get("output")
        .ok_or_else(|| anyhow::anyhow!("{item_type} missing 'output'"))?;

    let open_tag = match namespace {
        Some(ns) => format!(
            "<external_tool_context namespace=\"{}\" name=\"{}\">",
            escape_xml_attr(ns),
            escape_xml_attr(name)
        ),
        None => format!("<external_tool_context name=\"{}\">", escape_xml_attr(name)),
    };
    let close_tag = "</external_tool_context>";

    let content = match output {
        Value::String(text) => {
            MessageContent::Text(format!("{open_tag}\n{text}\n{close_tag}").into())
        }
        Value::Array(_) => match decode_message_content(Role::User, Cow::Borrowed(output), true)? {
            Some(content) => match content {
                MessageContent::Text(text) => {
                    MessageContent::Text(format!("{open_tag}\n{text}\n{close_tag}").into())
                }
                MessageContent::Blocks(mut blocks) => {
                    let mut wrapped = Vec::with_capacity(blocks.len() + 2);
                    wrapped.push(ContentBlock::Text {
                        text: open_tag.into(),
                        cache_control: None,
                    });
                    wrapped.append(&mut blocks);
                    wrapped.push(ContentBlock::Text {
                        text: close_tag.to_owned().into(),
                        cache_control: None,
                    });
                    MessageContent::Blocks(wrapped)
                }
            },
            None => MessageContent::Text(format!("{open_tag}\n{close_tag}").into()),
        },
        _ => anyhow::bail!("{item_type} 'output' must be a string or array"),
    };

    let mut message = AiItem {
        role: Role::User,
        content,
        tool_calls: None,
        tool_call_id: None,
        meta: None,
    };
    message.set_graph_metadata(
        None,
        None,
        AiItemProvenance::Client,
        AiItemAudience::Provider,
    );
    Ok(message)
}

fn decode_configuration_update_item(item: &Value) -> Result<Option<AiItem>> {
    let obj = item
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("configuration_update item must be an object"))?;
    if obj
        .get("id")
        .is_some_and(|id| !id.is_null() && id.as_str().is_none_or(str::is_empty))
    {
        anyhow::bail!("configuration_update item id must be a non-empty string or null");
    }

    let reasoning = match obj.get("reasoning") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let reasoning_obj = value.as_object().ok_or_else(|| {
                anyhow::anyhow!("configuration_update 'reasoning' must be an object or null")
            })?;
            validate_reasoning_object(reasoning_obj)?;
            let summary = reasoning_obj
                .get("summary")
                .and_then(|value| serde_json::from_value(value.clone()).ok());
            let level = reasoning_obj
                .get("effort")
                .and_then(Value::as_str)
                .map(stravia_runtime_contract::thinking::ThinkingLevel::from_wire)
                .transpose()?;
            if level.is_some() || summary.is_some() {
                Some(ReasoningConfig {
                    summary,
                    level,
                    target_control: None,
                })
            } else {
                None
            }
        }
    };

    let (response_format, verbosity) = match obj.get("text") {
        None | Some(Value::Null) => (None, None),
        Some(value) => {
            let text_obj = value.as_object().ok_or_else(|| {
                anyhow::anyhow!("configuration_update 'text' must be an object or null")
            })?;
            validate_text_object(text_obj)?;
            let format = parse_response_format(Some(value))?;
            let verbosity = text_obj
                .get("verbosity")
                .and_then(Value::as_str)
                .map(|value| match value {
                    "low" => stravia_runtime_contract::protocol::ir::Verbosity::Low,
                    "medium" => stravia_runtime_contract::protocol::ir::Verbosity::Medium,
                    "high" => stravia_runtime_contract::protocol::ir::Verbosity::High,
                    _ => unreachable!("validated text.verbosity"),
                });
            (format, verbosity)
        }
    };

    let update = stravia_runtime_contract::protocol::ir::ConfigurationUpdate {
        reasoning,
        response_format,
        verbosity,
    };
    anyhow::ensure!(
        !update.is_empty(),
        "configuration_update item requires at least one reasoning or text setting"
    );
    let mut canonical = AiItem::configuration_update(update);
    set_input_graph_metadata(&mut canonical, item);
    Ok(Some(canonical))
}

fn decode_message_item(item: &Value, content: Option<Cow<'_, Value>>) -> Result<Option<AiItem>> {
    let role_str = item.get("role").and_then(|v| v.as_str()).unwrap_or("user");
    let role = match role_str {
        "system" => Role::System,
        "developer" => Role::Developer,
        "user" => Role::User,
        "assistant" => Role::Assistant,
        "tool" => Role::Tool,
        other => anyhow::bail!("unsupported role in responses input: {other}"),
    };

    let Some(content) = content else {
        return Ok(None);
    };
    let Some(content) = decode_message_content(role, content, false)? else {
        return Ok(None);
    };
    let mut meta = serde_json::Map::new();
    if let Some(phase) = item.get("phase") {
        meta.insert("phase".into(), phase.clone());
    }
    Ok(Some(
        AiItem {
            role,
            content,
            tool_calls: None,
            tool_call_id: None,
            meta: (!meta.is_empty()).then(|| {
                Box::new(
                    stravia_runtime_contract::protocol::ir::AiItemMetadata::from_external_extensions(
                        meta,
                    ),
                )
            }),
        }
        .with_plain_tool_text_kind(),
    ))
}

fn decode_message_content(
    role: Role,
    content: Cow<'_, Value>,
    allow_video: bool,
) -> Result<Option<MessageContent>> {
    if let Cow::Owned(Value::String(text)) = content {
        return Ok(Some(MessageContent::Text(text.into())));
    }
    let content = match content.as_ref() {
        Value::String(text) => MessageContent::Text(text.clone().into()),
        Value::Array(blocks) => {
            let needs_blocks = blocks.iter().any(|block| {
                !matches!(
                    block.get("type").and_then(Value::as_str),
                    Some("input_text" | "output_text" | "text")
                )
            });
            let mut texts = Vec::new();
            let mut content_blocks = Vec::new();
            let mut has_media = false;
            for block in blocks {
                let block_type = block
                    .get("type")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("Responses content block type is required"))?;
                match block_type {
                    "input_text" | "output_text" | "text" => {
                        let object = block
                            .as_object()
                            .expect("content block with a type is an object");
                        let text = object.get("text").and_then(Value::as_str).ok_or_else(|| {
                            anyhow::anyhow!("Responses {block_type} content block text is required")
                        })?;
                        texts.push(text);
                        if needs_blocks {
                            content_blocks.push(ContentBlock::Text {
                                text: text.to_owned().into(),
                                cache_control: None,
                            });
                        }
                    }
                    "input_image" => {
                        let object = block
                            .as_object()
                            .expect("content block with a type is an object");
                        let image_url = object
                            .get("image_url")
                            .and_then(Value::as_str)
                            .filter(|value| !value.is_empty())
                            .ok_or_else(|| {
                                anyhow::anyhow!(
                                    "Responses input_image requires a non-empty image_url"
                                )
                            })?;
                        let detail = match object.get("detail") {
                            None | Some(Value::Null) => None,
                            Some(Value::String(detail))
                                if matches!(
                                    detail.as_str(),
                                    "low" | "high" | "auto" | "original"
                                ) =>
                            {
                                Some(detail.clone())
                            }
                            Some(Value::String(_)) => {
                                anyhow::bail!(
                                    "Responses input_image detail must be low, high, auto, or original"
                                )
                            }
                            Some(_) => {
                                anyhow::bail!(
                                    "Responses input_image detail must be a string or null"
                                )
                            }
                        };
                        let source = crate::codec::parse_data_url_source(image_url.to_owned());
                        content_blocks.push(ContentBlock::Image {
                            source,
                            detail,
                            cache_control: None,
                        });
                        has_media = true;
                    }
                    "refusal" if role == Role::Assistant => {
                        let refusal = block
                            .get("refusal")
                            .and_then(Value::as_str)
                            .ok_or_else(|| anyhow::anyhow!("refusal content requires refusal"))?;
                        content_blocks.push(ContentBlock::Refusal {
                            refusal: refusal.to_owned(),
                        });
                        has_media = true;
                    }
                    "input_file" => {
                        let source = if let Some(file_data) =
                            block.get("file_data").and_then(Value::as_str)
                        {
                            if file_data.starts_with("data:") {
                                crate::codec::parse_data_url_source(file_data.to_owned())
                            } else {
                                MediaSource::Base64 {
                                    media_type: "application/octet-stream".into(),
                                    data: file_data.to_owned(),
                                }
                            }
                        } else if let Some(file_url) = block.get("file_url").and_then(Value::as_str)
                        {
                            MediaSource::Url(file_url.to_owned())
                        } else {
                            anyhow::bail!("Responses input_file requires file_data or file_url");
                        };
                        content_blocks.push(ContentBlock::File {
                            source,
                            media_type: None,
                        });
                        has_media = true;
                    }
                    "input_audio" if role == Role::User || role == Role::Tool => {
                        let source = match super::input_audio(block) {
                            Some(super::InputAudio::Inline(mime, data)) => MediaSource::Base64 {
                                media_type: mime.to_owned(),
                                data: data.to_owned(),
                            },
                            Some(super::InputAudio::File(id)) => MediaSource::FileId {
                                file_id: id.to_owned(),
                                detail: None,
                            },
                            None => anyhow::bail!(
                                "Responses input_audio requires exactly one supported base64 audio_url or non-empty file_id"
                            ),
                        };
                        content_blocks.push(ContentBlock::Audio { source });
                        has_media = true;
                    }
                    "input_video" if allow_video => {
                        let video_url = block
                            .get("video_url")
                            .and_then(Value::as_str)
                            .filter(|value| !value.is_empty())
                            .ok_or_else(|| {
                                anyhow::anyhow!("Responses input_video requires video_url")
                            })?;
                        let source = crate::codec::parse_data_url_source(video_url.to_owned());
                        let media_type = match &source {
                            MediaSource::Base64 { media_type, .. } => Some(media_type.clone()),
                            MediaSource::Url(_) | MediaSource::FileId { .. } => None,
                        };
                        content_blocks.push(ContentBlock::Video { source, media_type });
                        has_media = true;
                    }
                    other => {
                        anyhow::bail!("unsupported Open Responses message content type: {other}")
                    }
                }
            }
            if has_media {
                MessageContent::Blocks(content_blocks)
            } else {
                let text = texts.join("");
                if text.is_empty() {
                    return Ok(None);
                }
                MessageContent::Text(text.into())
            }
        }
        _ => anyhow::bail!("unsupported content type in responses input item"),
    };
    Ok(Some(content))
}

// ── Helpers ───────────────────────────────────────────────────────────────────
#[derive(Debug)]
struct ParsedTools {
    tools: Option<Vec<ToolSpec>>,
    native_tools: Vec<NativeTool>,
}

fn is_additional_tools_item(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("additional_tools")
}

fn parse_additional_tools_item(item: &Value) -> Result<ParsedTools> {
    let object = item
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("additional_tools item must be an object"))?;
    let Some(tools) = object.get("tools").filter(|value| value.is_array()) else {
        anyhow::bail!("additional_tools requires a 'tools' array");
    };
    parse_tools(Some(tools))
}

fn upsert_tool_spec(tools: &mut Vec<ToolSpec>, incoming: ToolSpec) {
    if let Some(existing) = tools.iter_mut().find(|spec| spec.name == incoming.name) {
        *existing = incoming;
    } else {
        tools.push(incoming);
    }
}

fn namespace_member_name(member: &NamespaceMember) -> &str {
    match member {
        NamespaceMember::Function(spec) => &spec.name,
        NamespaceMember::Custom(custom) => &custom.name,
    }
}

fn upsert_native_tool(native_tools: &mut Vec<NativeTool>, incoming: NativeTool) {
    match incoming {
        NativeTool::Namespace(incoming_ns) => {
            if let Some(NativeTool::Namespace(existing_ns)) = native_tools.iter_mut().find(|tool| {
                matches!(tool, NativeTool::Namespace(ns) if ns.name == incoming_ns.name)
            }) {
                if incoming_ns.description.is_some() {
                    existing_ns.description = incoming_ns.description;
                }
                for member in incoming_ns.tools {
                    let member_name = namespace_member_name(&member);
                    if let Some(slot) = existing_ns
                        .tools
                        .iter_mut()
                        .find(|existing| namespace_member_name(existing) == member_name)
                    {
                        *slot = member;
                    } else {
                        existing_ns.tools.push(member);
                    }
                }
            } else {
                native_tools.push(NativeTool::Namespace(incoming_ns));
            }
        }
        NativeTool::Custom(incoming_custom) => {
            if let Some(NativeTool::Custom(existing)) = native_tools.iter_mut().find(|tool| {
                matches!(tool, NativeTool::Custom(custom) if custom.name == incoming_custom.name)
            }) {
                *existing = incoming_custom;
            } else {
                native_tools.push(NativeTool::Custom(incoming_custom));
            }
        }
        other => {
            let discriminant = std::mem::discriminant(&other);
            if let Some(slot) = native_tools
                .iter_mut()
                .find(|existing| std::mem::discriminant(*existing) == discriminant)
            {
                *slot = other;
            } else {
                native_tools.push(other);
            }
        }
    }
}

/// Responses Lite embeds incremental tool declarations in `input[]` as
/// `type: "additional_tools"` items, grouping plain function/custom tools under
/// the default `"functions"` namespace even though calls omit `"namespace"`.
/// When top-level `tools` has no callable declarations, fold these items in
/// order so later definitions override earlier ones and unpack `"functions"`
/// back into top-level tools.
fn merge_additional_tools(target: &mut ParsedTools, declarations: Vec<ParsedTools>) {
    let tools = target.tools.get_or_insert_with(Vec::new);
    for decl in declarations {
        if let Some(decl_tools) = decl.tools {
            for spec in decl_tools {
                upsert_tool_spec(tools, spec);
            }
        }
        for native in decl.native_tools {
            match native {
                NativeTool::Namespace(ns) if ns.name == RESPONSES_LITE_FUNCTION_NAMESPACE => {
                    for member in ns.tools {
                        match member {
                            NamespaceMember::Function(spec) => upsert_tool_spec(tools, spec),
                            NamespaceMember::Custom(custom) => {
                                upsert_native_tool(
                                    &mut target.native_tools,
                                    NativeTool::Custom(custom),
                                );
                            }
                        }
                    }
                }
                other => upsert_native_tool(&mut target.native_tools, other),
            }
        }
    }
}

fn parse_tools(raw_tools: Option<&Value>) -> Result<ParsedTools> {
    let Some(Value::Array(items)) = raw_tools else {
        return Ok(ParsedTools {
            tools: None,
            native_tools: Vec::new(),
        });
    };

    let mut tools = Vec::new();
    let mut native_tools = Vec::new();
    for item in items {
        let tool_type = item
            .get("type")
            .and_then(|value| value.as_str())
            .unwrap_or("function");

        match tool_type {
            "function" => {
                item.as_object()
                    .ok_or_else(|| anyhow::anyhow!("function tool must be an object"))?;
                let name = item
                    .get("name")
                    .and_then(|value| value.as_str())
                    .filter(|name| !name.is_empty())
                    .ok_or_else(|| anyhow::anyhow!("function tool missing 'name' field"))?
                    .to_string();
                if let Some(description) = item.get("description")
                    && !description.is_null()
                    && !description.is_string()
                {
                    anyhow::bail!("function tool 'description' must be a string or null");
                }
                if let Some(parameters) = item.get("parameters")
                    && !parameters.is_null()
                    && !parameters.is_object()
                {
                    anyhow::bail!("function tool 'parameters' must be an object or null");
                }
                let description = item
                    .get("description")
                    .and_then(|value| value.as_str())
                    .map(String::from);
                let parameters = item
                    .get("parameters")
                    .filter(|value| !value.is_null())
                    .cloned()
                    .unwrap_or(Value::Object(Default::default()));
                let strict = match item.get("strict") {
                    Some(Value::Bool(value)) => Some(*value),
                    Some(Value::Null) | None => None,
                    Some(_) => anyhow::bail!("function tool 'strict' must be a boolean or null"),
                };
                let defer_loading = match item.get("defer_loading") {
                    Some(Value::Bool(value)) => Some(*value),
                    Some(Value::Null) | None => None,
                    Some(_) => {
                        anyhow::bail!("function tool 'defer_loading' must be a boolean or null")
                    }
                };
                tools.push(ToolSpec {
                    name,
                    description,
                    parameters,
                    strict,
                    defer_loading,
                });
            }
            _ => {
                if let Some(tool) = native_tool_from_responses(item) {
                    native_tools.push(tool);
                }
            }
        }
    }

    Ok(ParsedTools {
        tools: Some(tools),
        native_tools,
    })
}

fn parse_tool_choice(v: &Value) -> Option<ToolChoice> {
    match v {
        Value::String(s) => match s.as_str() {
            "none" => Some(ToolChoice::None),
            "auto" => Some(ToolChoice::Auto),
            "required" => Some(ToolChoice::Required),
            _ => None,
        },
        Value::Object(obj) if obj.get("type").and_then(Value::as_str) == Some("function") => {
            let name = obj
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())?;
            Some(ToolChoice::Named {
                name: name.to_owned(),
            })
        }
        Value::Object(obj) => match obj.get("type").and_then(Value::as_str)? {
            "custom" => Some(ToolChoice::Named {
                name: obj.get("name")?.as_str()?.to_owned(),
            }),
            "allowed_tools" => Some(ToolChoice::Allowed {
                names: obj
                    .get("tools")?
                    .as_array()?
                    .iter()
                    .filter(|tool| {
                        matches!(
                            tool.get("type").and_then(Value::as_str),
                            Some("function" | "custom")
                        )
                    })
                    .filter_map(|tool| tool.get("name").and_then(Value::as_str).map(str::to_owned))
                    .collect(),
                required: obj.get("mode").and_then(Value::as_str) == Some("required"),
            }),
            "web_search"
            | "web_search_preview"
            | "web_search_2025_08_26"
            | "web_search_preview_2025_03_11" => {
                Some(ToolChoice::Native(NativeToolKind::WebSearch))
            }
            "code_interpreter" => Some(ToolChoice::Native(NativeToolKind::CodeExecution)),
            "image_generation" => Some(ToolChoice::Native(NativeToolKind::ImageGeneration)),
            "tool_search" => Some(ToolChoice::Native(NativeToolKind::ToolSearch)),
            _ => None,
        },
        _ => None,
    }
}

#[test]
fn known_top_level_keys_cover_responses_request() {
    let body = serde_json::json!({
        "model":"m", "input":"hello", "instructions":"brief", "previous_response_id":null,
        "conversation":null, "stream":true, "stream_options":{}, "temperature":0.1, "top_p":0.8,
        "presence_penalty":0.1, "frequency_penalty":0.2, "top_logprobs":1, "max_output_tokens":128,
        "max_tool_calls":2, "tools":[], "tool_choice":"auto", "parallel_tool_calls":true,
        "reasoning":{"effort":"low"}, "text":{"verbosity":"low"}, "truncation":"auto",
        "store":false, "background":false, "metadata":{}, "include":[], "user":"user",
        "service_tier":"auto", "prompt_cache_key":"k", "prompt_cache_retention":"24h",
        "safety_identifier":"id", "context_management":[], "client_metadata":{}, "generate":true
    });
    let request = ResponsesDecoder.decode_request(body.clone()).unwrap();
    assert_eq!(request.generation.presence_penalty, Some(0.1));
    assert_eq!(request.generation.frequency_penalty, Some(0.2));
    let fields = body.as_object().unwrap();
    assert_eq!(fields.len(), KNOWN_TOP_LEVEL_KEYS.len());
    for key in fields.keys() {
        assert!(KNOWN_TOP_LEVEL_KEYS.contains(&key.as_str()), "{key}");
    }
}

#[cfg(test)]
mod tests;
