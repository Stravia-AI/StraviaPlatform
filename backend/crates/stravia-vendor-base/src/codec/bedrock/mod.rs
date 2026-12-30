//! Amazon Bedrock Converse API egress codec.
//!
//! Converse is JSON for unary calls and AWS Event Stream frames for streaming.
//! The frame decoder keeps bytes intact until it has validated one complete AWS
//! message; converting chunks to UTF-8 first corrupts the length-prefixed wire.

use std::collections::BTreeMap;

use anyhow::{Context, bail};
use serde_json::{Map, Value, json};

use crate::codec::{PrivateAdapter, PrivateStreamDecoder};
use stravia_protocol_contract::protocol::ids::BEDROCK_CONVERSE_V1;
use stravia_protocol_contract::protocol::ids::EndpointCapabilities;
use stravia_protocol_contract::protocol::ids::ProtocolEndpoint;
use stravia_protocol_contract::protocol::ids::StreamCaps;
use stravia_protocol_contract::protocol::ids::VendorFieldPolicy;
use stravia_protocol_contract::protocol::ir::AiError;
use stravia_protocol_contract::protocol::ir::AiErrorKind;
use stravia_protocol_contract::protocol::ir::AiItem;
use stravia_protocol_contract::protocol::ir::AiRequest;
use stravia_protocol_contract::protocol::ir::AiResponse;
use stravia_protocol_contract::protocol::ir::AiStreamDelta;
use stravia_protocol_contract::protocol::ir::ContentBlock;
use stravia_protocol_contract::protocol::ir::DocumentSource;
use stravia_protocol_contract::protocol::ir::MediaSource;
use stravia_protocol_contract::protocol::ir::MessageContent;
#[cfg(test)]
use stravia_protocol_contract::protocol::ir::ParameterReset;
use stravia_protocol_contract::protocol::ir::ResponseFormat;
use stravia_protocol_contract::protocol::ir::Role;
use stravia_protocol_contract::protocol::ir::ServiceTier;
use stravia_protocol_contract::protocol::ir::ToolCall;
use stravia_protocol_contract::protocol::ir::ToolChoice;
use stravia_protocol_contract::protocol::ir::ToolSpec;
use stravia_protocol_contract::protocol::ir::Usage;
use stravia_protocol_contract::protocol::ir::instructions::additional_tool_calls;

pub struct BedrockConverseV1;

#[cfg(test)]
fn decode_output_config(request: &mut AiRequest, value: &Value) -> anyhow::Result<()> {
    let Some(format) = value.get("textFormat") else {
        return Ok(());
    };
    if format.get("type").and_then(Value::as_str) != Some("json_schema") {
        return Ok(());
    }
    let definition = format
        .pointer("/structure/jsonSchema")
        .context("Bedrock JSON schema output is missing its definition")?;
    let schema = definition
        .get("schema")
        .and_then(Value::as_str)
        .context("Bedrock JSON schema output is missing its schema string")?;
    request.response_format = Some(ResponseFormat::JsonSchema {
        name: definition
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("response")
            .into(),
        description: definition
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_owned),
        schema: serde_json::from_str(schema).context("Bedrock output schema is not valid JSON")?,
        strict: None,
    });
    Ok(())
}

fn encode_output_config(request: &AiRequest) -> anyhow::Result<Option<Value>> {
    let Some(format) = &request.response_format else {
        return Ok(None);
    };
    let (name, description, schema) = match format {
        ResponseFormat::Text | ResponseFormat::JsonObject => return Ok(None),
        ResponseFormat::JsonSchema {
            name,
            description,
            schema,
            ..
        } => (name, description, schema),
    };
    let mut definition = Map::from_iter([
        ("schema".into(), serde_json::to_string(schema)?.into()),
        ("name".into(), name.clone().into()),
    ]);
    if let Some(description) = description {
        definition.insert("description".into(), description.clone().into());
    }
    Ok(Some(json!({"textFormat": {
        "type": "json_schema", "structure": {"jsonSchema": definition}
    }})))
}

const CAPS: EndpointCapabilities = EndpointCapabilities {
    streaming: true,
    tools: true,
    reasoning: true,
    override_model_in_body: false,
    ingress_routes: &[],
    multimodal: true,
    structured_output: true,
    function_calling: true,
    parallel_tool_calls: false,
    extended_reasoning: true,
    deterministic_seed: false,
    stream: StreamCaps {
        server_sent_events: false,
        usage_in_stream: true,
        requires_stream_flag: false,
    },
    unknown_field_policy: VendorFieldPolicy::Drop,
    mid_conversation_system: EndpointCapabilities::EMPTY.mid_conversation_system,
};

impl PrivateAdapter for BedrockConverseV1 {
    fn id(&self) -> ProtocolEndpoint {
        BEDROCK_CONVERSE_V1
    }

    fn capabilities(&self) -> &'static EndpointCapabilities {
        &CAPS
    }

    #[cfg(test)]
    fn decode_request(&self, body: Value) -> anyhow::Result<AiRequest> {
        let mut request = AiRequest::new(
            body.get("modelId")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            decode_messages(&body)?,
        );
        if let Some(system) = body.get("system").filter(|value| !value.is_null()) {
            request.items.insert(
                0,
                AiItem {
                    role: Role::System,
                    content: MessageContent::Blocks(decode_cached_blocks(system)?),
                    tool_calls: None,
                    tool_call_id: None,
                    meta: None,
                },
            );
        }
        request.parameters.metadata =
            body.get("requestMetadata")
                .and_then(Value::as_object)
                .map(|metadata| {
                    metadata
                        .iter()
                        .filter_map(|(key, value)| {
                            value.as_str().map(|value| (key.clone(), value.to_owned()))
                        })
                        .collect()
                });
        request.parameters.service_tier =
            match body.pointer("/serviceTier/type").and_then(Value::as_str) {
                Some("default") => Some(ServiceTier::Default),
                Some("flex") => Some(ServiceTier::Flex),
                Some("priority") => Some(ServiceTier::Priority),
                _ => None,
            };
        if let Some(value) = body.get("outputConfig") {
            decode_output_config(&mut request, value)?;
        }
        if let Some(native) = body.get("additionalModelRequestFields") {
            request.parameters.top_k = native
                .get("top_k")
                .and_then(Value::as_u64)
                .and_then(|value| u32::try_from(value).ok());
            if let Some(effort) = native
                .pointer("/output_config/effort")
                .and_then(Value::as_str)
            {
                request.reasoning.level =
                    Some(stravia_protocol_contract::thinking::ThinkingLevel::from_wire(effort)?);
            }
            if let Some(thinking) = native.get("thinking").filter(|value| !value.is_null()) {
                let kind = thinking
                    .get("type")
                    .and_then(Value::as_str)
                    .context("Bedrock thinking is missing type")?;
                if kind == "enabled"
                    || thinking
                        .get("budget_tokens")
                        .is_some_and(|value| !value.is_null())
                {
                    bail!(
                        "Bedrock thinking.type = \"enabled\" and thinking.budget_tokens are no longer supported; use thinking: {{\"type\": \"adaptive\"}} with output_config.effort or thinking: {{\"type\": \"disabled\"}}"
                    );
                }
                match kind {
                    "disabled" => {
                        if let Some(level) = request.reasoning.level
                            && level != stravia_protocol_contract::thinking::ThinkingLevel::Off
                        {
                            bail!(
                                "Bedrock thinking.type = \"disabled\" cannot be combined with non-off output_config.effort"
                            );
                        }
                        request.reasoning.level =
                            Some(stravia_protocol_contract::thinking::ThinkingLevel::Off);
                    }
                    "adaptive" => {
                        if request.reasoning.level.is_none() {
                            request.reasoning.level =
                                Some(stravia_protocol_contract::thinking::ThinkingLevel::High);
                        }
                    }
                    _ => bail!("unsupported Bedrock thinking type"),
                }
            }
        }
        if let Some(config) = body.get("inferenceConfig") {
            request.generation.temperature = config.get("temperature").and_then(Value::as_f64);
            request.generation.top_p = config.get("topP").and_then(Value::as_f64);
            request.generation.max_tokens = config
                .get("maxTokens")
                .and_then(Value::as_u64)
                .and_then(|value| u32::try_from(value).ok());
            request.generation.stop = config.get("stopSequences").and_then(string_array);
        }
        if let Some(tool_config) = body.get("toolConfig") {
            request.tools = tool_config
                .get("tools")
                .filter(|value| !value.is_null())
                .map(decode_tools)
                .transpose()?;
            request.tool_choice = tool_config
                .get("toolChoice")
                .filter(|value| !value.is_null())
                .map(decode_tool_choice)
                .transpose()?;
        }
        for (pointer, reset) in [
            ("/outputConfig", ParameterReset::ResponseFormat),
            ("/serviceTier", ParameterReset::ServiceTier),
            ("/inferenceConfig/temperature", ParameterReset::Temperature),
            ("/inferenceConfig/topP", ParameterReset::TopP),
            ("/inferenceConfig/maxTokens", ParameterReset::MaxTokens),
            (
                "/additionalModelRequestFields/thinking",
                ParameterReset::Reasoning,
            ),
        ] {
            if body.pointer(pointer).is_some_and(Value::is_null) {
                request.parameters.reset(reset);
            }
        }
        Ok(request)
    }

    fn encode_request(&self, request: AiRequest) -> anyhow::Result<(Value, Vec<(String, String)>)> {
        self.encode_request_with_metadata(request, None)
    }

    fn encode_request_with_metadata(
        &self,
        mut request: AiRequest,
        metadata: Option<&stravia_vendor_sdk::ModelMetadata>,
    ) -> anyhow::Result<(Value, Vec<(String, String)>)> {
        use stravia_protocol_contract::thinking::{
            TargetThinkingControl, ThinkingLevel, effort_is_off,
        };
        use stravia_vendor_sdk::platform::{
            EvaluateAnthropicThinkingInput, evaluate_anthropic_thinking,
            fit_budget_within_auto_limit, resolve_anthropic_effort, static_budget_for_effort,
        };

        for item in &mut request.items {
            item.project_agent_message().map_err(anyhow::Error::msg)?;
            item.join_custom_tool_text();
        }
        request.normalize_parameters();
        let claude = request.model.contains("anthropic.claude");
        let (is_off, explicit_effort, requested_thinking) =
            match request.reasoning.target_control.as_ref() {
                Some(TargetThinkingControl::Hidden) => (false, None, false),
                Some(TargetThinkingControl::Effort { value }) => {
                    if effort_is_off(value) {
                        (true, None, true)
                    } else {
                        (false, Some(value.trim().to_ascii_lowercase()), true)
                    }
                }
                None => match request.reasoning.level {
                    None => (false, None, false),
                    Some(ThinkingLevel::Off) => (true, None, true),
                    Some(_) => (false, None, true),
                },
            };
        let profile = if claude {
            stravia_vendor_common::ensure_native_platform();
            let extensions = metadata.map(|metadata| &metadata.extensions);
            let raw_capabilities = extensions
                .and_then(|fields| {
                    fields
                        .get("capabilities")
                        .filter(|value| value.is_object())
                        .or_else(|| {
                            fields
                                .get("anthropic_capabilities")
                                .filter(|value| value.is_object())
                        })
                })
                .cloned();
            let declared_efforts = extensions
                .and_then(|fields| fields.get("reasoning_efforts"))
                .and_then(Value::as_array)
                .map(|values| {
                    let mut efforts = Vec::new();
                    for value in values.iter().filter_map(Value::as_str) {
                        let effort = value.trim().to_ascii_lowercase();
                        if !effort.is_empty()
                            && !effort_is_off(&effort)
                            && !efforts.contains(&effort)
                        {
                            efforts.push(effort);
                        }
                    }
                    efforts
                });
            Some(
                evaluate_anthropic_thinking(&EvaluateAnthropicThinkingInput {
                    model_id: request.model.clone(),
                    raw_capabilities,
                    declared_efforts,
                    capabilities_override: None,
                })
                .map_err(|err| anyhow::anyhow!(err.message))?,
            )
        } else {
            None
        };
        let nova_level = if requested_thinking
            && matches!(
                request.model.strip_suffix("amazon.nova-2-lite-v1:0"),
                Some("" | "eu." | "global." | "jp." | "us.")
            ) {
            if is_off {
                Some(ThinkingLevel::Off)
            } else {
                explicit_effort
                    .as_deref()
                    .map(ThinkingLevel::from_wire)
                    .transpose()?
                    .or(request.reasoning.level)
                    .and_then(|level| {
                        level.clamp(&[
                            ThinkingLevel::Low,
                            ThinkingLevel::Medium,
                            ThinkingLevel::High,
                        ])
                    })
            }
        } else {
            None
        };
        let nova_high = nova_level == Some(ThinkingLevel::High);
        if nova_high {
            request.generation.max_tokens = None;
            request.parameters.top_k = None;
        }
        let requested_thinking = requested_thinking
            && !profile
                .as_ref()
                .is_some_and(|p| p.capabilities.thinking == Some(false));
        let thinking = claude && requested_thinking && !is_off;
        let strip_sampling = nova_high
            || thinking
            || (requested_thinking
                && is_off
                && profile
                    .as_ref()
                    .is_some_and(|p| p.always_on || p.between_tools));
        if strip_sampling {
            request.generation.temperature = None;
            request.generation.top_p = None;
        }
        let (leading, messages) = encode_messages(&request.items)?;
        let mut body = Map::from_iter([("messages".into(), Value::Array(messages))]);
        let mut system = Vec::new();
        if let Some(instructions) = &request.instructions
            && !instructions.trim().is_empty()
        {
            system.push(json!({"text": instructions}));
        }
        for item in leading {
            match &item.content {
                MessageContent::Text(text) if !text.trim().is_empty() => {
                    system.push(json!({"text": text}));
                }
                MessageContent::Blocks(blocks) => {
                    for block in blocks {
                        if let ContentBlock::Text {
                            text,
                            cache_control,
                        } = block
                            && !text.trim().is_empty()
                        {
                            system.push(json!({"text": text}));
                            append_cache_point(&mut system, cache_control.as_ref());
                        }
                    }
                }
                _ => {}
            }
        }
        if !system.is_empty() {
            body.insert("system".into(), Value::Array(system));
        }
        let inference_config = encode_inference_config(&request);
        if !inference_config.is_empty() {
            body.insert("inferenceConfig".into(), Value::Object(inference_config));
        }
        if let Some(tool_config) = encode_tool_config(&request)? {
            body.insert("toolConfig".into(), tool_config);
        }
        if let Some(value) = &request.parameters.metadata {
            body.insert("requestMetadata".into(), json!(value));
        }
        if let Some(value) = request
            .parameters
            .service_tier
            .as_ref()
            .and_then(|tier| match tier {
                ServiceTier::Default => Some("default"),
                ServiceTier::Flex => Some("flex"),
                ServiceTier::Priority => Some("priority"),
                ServiceTier::Auto => None,
            })
        {
            body.insert("serviceTier".into(), json!({"type": value}));
        }
        if let Some(value) = encode_output_config(&request)? {
            body.insert("outputConfig".into(), value);
        }
        if let Some(level) = nova_level {
            let config = if level == ThinkingLevel::Off {
                json!({"type": "disabled"})
            } else {
                json!({"type": "enabled", "maxReasoningEffort": level.as_str()})
            };
            body.insert(
                "additionalModelRequestFields".into(),
                json!({"reasoningConfig": config}),
            );
        } else if let Some(profile) = profile {
            let mut native = Map::new();
            if let Some(top_k) = request.parameters.top_k.filter(|_| !strip_sampling) {
                native.insert("top_k".into(), top_k.into());
            }
            if thinking {
                let requested_effort = explicit_effort.as_deref().or_else(|| {
                    request.reasoning.level.map(|level| match level {
                        ThinkingLevel::Off | ThinkingLevel::Minimal | ThinkingLevel::Low => "low",
                        ThinkingLevel::Medium => "medium",
                        ThinkingLevel::High => "high",
                        ThinkingLevel::Xhigh => "xhigh",
                        ThinkingLevel::Max => "max",
                    })
                });
                let config = if profile.supports_adaptive {
                    json!({"type": "adaptive"})
                } else {
                    let mut budget = static_budget_for_effort(
                        explicit_effort.as_deref(),
                        request.reasoning.level,
                    );
                    if let Some(cap) = request.generation.max_tokens
                        && budget >= cap
                    {
                        budget = fit_budget_within_auto_limit(cap, budget).ok_or_else(|| {
                            anyhow::anyhow!(
                                "Bedrock Claude thinking budget must be below the output token limit"
                            )
                        })?;
                    }
                    json!({"type": "enabled", "budget_tokens": budget})
                };
                native.insert("thinking".into(), config);
                if let Some(effort) = requested_effort.and_then(|value| {
                    resolve_anthropic_effort(&request.model, &profile.capabilities, value)
                }) {
                    native.insert("output_config".into(), json!({"effort": effort}));
                }
            } else if requested_thinking && is_off {
                if profile.always_on {
                    native.insert("output_config".into(), json!({"effort": "low"}));
                } else if profile.between_tools {
                    native.insert("thinking".into(), json!({"type": "between_tools"}));
                } else {
                    native.insert("thinking".into(), json!({"type": "disabled"}));
                }
            }
            if !native.is_empty() {
                body.insert("additionalModelRequestFields".into(), Value::Object(native));
            }
        }
        Ok((Value::Object(body), Vec::new()))
    }

    fn request_path(&self, model: &str, stream: bool) -> String {
        let action = if stream {
            "converse-stream"
        } else {
            "converse"
        };
        format!("/model/{model}/{action}")
    }

    fn decode_response(&self, body: Value) -> anyhow::Result<AiResponse> {
        let mut response = AiResponse::new("", "");
        let message = body
            .pointer("/output/message")
            .context("Bedrock response is missing output.message")?;
        for block in message
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            match decode_content_block(block)? {
                ContentBlock::Text { text, .. } => {
                    response.push_output_text(std::sync::Arc::unwrap_or_clone(text))
                }
                ContentBlock::Thinking {
                    thinking,
                    signature,
                } => response.push_reasoning(thinking, signature),
                // 密文块没有明文可读，作为独立 assistant 条目保留以便回放。
                ContentBlock::RedactedThinking { data } => response.items.push(AiItem {
                    role: Role::Assistant,
                    content: MessageContent::Blocks(vec![ContentBlock::RedactedThinking { data }]),
                    tool_calls: None,
                    tool_call_id: None,
                    meta: None,
                }),
                ContentBlock::ToolUse {
                    id, name, input, ..
                } => response.push_tool_call(ToolCall::json(
                    id,
                    name,
                    serde_json::to_string(&input)?,
                )),
                other => bail!(
                    "unsupported Bedrock output block `{}`",
                    content_block_name(&other)
                ),
            }
        }
        response.stop_reason = body
            .get("stopReason")
            .and_then(Value::as_str)
            .map(map_finish_reason)
            .map(str::to_string);
        response.usage = bedrock_usage(body.get("usage"));
        Ok(response)
    }

    #[cfg(test)]
    fn encode_response(&self, response: &AiResponse) -> Value {
        let mut content = Vec::new();
        for item in &response.items {
            match &item.content {
                MessageContent::Text(text) if item.role == Role::Assistant && !text.is_empty() => {
                    content.push(json!({"text": text}));
                }
                MessageContent::Blocks(blocks) if item.role == Role::Assistant => {
                    for block in blocks {
                        match block {
                            ContentBlock::Text { text, .. } if !text.is_empty() => {
                                content.push(json!({"text": text}));
                            }
                            ContentBlock::Thinking {
                                thinking,
                                signature,
                            } => {
                                content.push(reasoning_text_block(thinking, signature.as_deref()));
                            }
                            ContentBlock::Reasoning {
                                summary,
                                content: segments,
                                encrypted_content,
                            } => {
                                content.push(reasoning_text_block(
                                    &reasoning_plaintext(summary, segments),
                                    encrypted_content.as_deref(),
                                ));
                            }
                            ContentBlock::RedactedThinking { data } => {
                                content.push(json!({
                                    "reasoningContent": {"redactedContent": data}
                                }));
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            for call in item.tool_calls.as_deref().unwrap_or_default() {
                let input = if call.format.is_plain_text() {
                    Some(json!({ "input": call.arguments }))
                } else {
                    serde_json::from_str::<Value>(&call.arguments)
                        .ok()
                        .filter(Value::is_object)
                };
                if let Some(input) = input {
                    content.push(json!({"toolUse": {
                        "toolUseId": call.id, "name": call.name, "input": input,
                    }}));
                }
            }
        }
        json!({
            "output": {"message": {"role": "assistant", "content": content}},
            "stopReason": response.stop_reason.as_deref().unwrap_or("end_turn"),
            "usage": {
                "inputTokens": response.usage.prompt_tokens,
                "outputTokens": response.usage.completion_tokens,
                "totalTokens": response.usage.total_tokens,
            },
        })
    }

    fn open_stream_decoder(&self) -> Result<PrivateStreamDecoder, stravia_vendor_sdk::PluginError> {
        Ok(PrivateStreamDecoder::Bedrock(BedrockStreamParser::new()))
    }
}

pub struct BedrockStreamParser {
    buffer: Vec<u8>,
    done: bool,
    started: bool,
    tools: BTreeMap<usize, ToolCall>,
}

impl BedrockStreamParser {
    pub fn new() -> Self {
        Self {
            buffer: Vec::new(),
            done: false,
            started: false,
            tools: BTreeMap::new(),
        }
    }

    pub fn parse_chunk(&mut self, raw: &[u8]) -> anyhow::Result<Vec<AiStreamDelta>> {
        self.buffer.extend_from_slice(raw);
        let mut deltas = Vec::new();
        loop {
            let Some(frame) = take_event_frame(&mut self.buffer)? else {
                break;
            };
            self.parse_event(&frame, &mut deltas)?;
        }
        Ok(deltas)
    }

    pub fn finish(&mut self) -> anyhow::Result<Vec<AiStreamDelta>> {
        if !self.buffer.is_empty() {
            bail!("incomplete Bedrock Event Stream frame at end of response");
        }
        Ok((!self.done)
            .then_some(AiStreamDelta::UnexpectedEof)
            .into_iter()
            .collect())
    }

    fn parse_event(
        &mut self,
        payload: &Value,
        deltas: &mut Vec<AiStreamDelta>,
    ) -> anyhow::Result<()> {
        if !self.started && payload.get("messageStart").is_some() {
            self.started = true;
            deltas.push(AiStreamDelta::MessageStart {
                id: String::new(),
                model: String::new(),
            });
            return Ok(());
        }
        if let Some(start) = payload.get("contentBlockStart") {
            let index = required_usize(start, "contentBlockIndex")?;
            if let Some(tool_use) = start.pointer("/start/toolUse") {
                let call = ToolCall::json(
                    required_string(tool_use, "toolUseId")?,
                    required_string(tool_use, "name")?,
                    String::new(),
                );
                deltas.push(AiStreamDelta::ToolCallStart {
                    index,
                    id: call.id.to_string(),
                    name: call.name.clone(),
                    format: call.format,
                });
                self.tools.insert(index, call);
            }
            return Ok(());
        }
        if let Some(delta) = payload.get("contentBlockDelta") {
            let index = required_usize(delta, "contentBlockIndex")?;
            let content = delta
                .get("delta")
                .context("Bedrock content delta is missing delta")?;
            if let Some(text) = content.get("text").and_then(Value::as_str) {
                deltas.push(AiStreamDelta::TextDelta(text.into()));
            } else if let Some(reasoning) = content
                .pointer("/reasoningContent/text")
                .and_then(Value::as_str)
            {
                deltas.push(AiStreamDelta::ThinkingDelta(reasoning.into()));
            } else if let Some(signature) = content
                .pointer("/reasoningContent/signature")
                .and_then(Value::as_str)
            {
                // 签名是回放必需的受保护载荷，丢了它下一轮只能剥离思考。
                deltas.push(AiStreamDelta::ThinkingSignature(signature.into()));
            } else if let Some(input) = content.pointer("/toolUse/input").and_then(Value::as_str) {
                let call = self
                    .tools
                    .get_mut(&index)
                    .context("Bedrock sent tool input before tool start")?;
                call.arguments.push_str(input);
                deltas.push(AiStreamDelta::ToolCallDelta {
                    index,
                    arguments: input.into(),
                });
            } else {
                bail!("unsupported Bedrock content delta");
            }
            return Ok(());
        }
        if let Some(stop) = payload.get("contentBlockStop") {
            let index = required_usize(stop, "contentBlockIndex")?;
            if let Some(call) = self.tools.remove(&index) {
                deltas.push(AiStreamDelta::ToolCallComplete {
                    index,
                    tool_call: call,
                });
            }
            return Ok(());
        }
        if let Some(stop) = payload.get("messageStop") {
            self.done = true;
            deltas.push(AiStreamDelta::Done {
                stop_reason: stop
                    .get("stopReason")
                    .and_then(Value::as_str)
                    .map(map_finish_reason)
                    .unwrap_or("stop")
                    .into(),
            });
            return Ok(());
        }
        if let Some(metadata) = payload.get("metadata") {
            let usage = bedrock_usage(metadata.get("usage"));
            if usage.required_components_known {
                deltas.push(AiStreamDelta::Usage(usage));
            }
            return Ok(());
        }
        // 异常帧保留原始 payload 在 StreamError.raw 里：validationException
        // 可能携带 Claude 的 thinking 签名拒绝文案，出口侧据此识别为
        // 受保护推理回放失败（仅限任何输出之前），其余仍是普通流内错误。
        if let Some(exception) = [
            "internalServerException",
            "modelStreamErrorException",
            "validationException",
            "throttlingException",
        ]
        .iter()
        .find_map(|key| payload.get(*key))
        {
            self.done = true;
            let message = exception
                .get("message")
                .or_else(|| exception.get("Message"))
                .and_then(Value::as_str)
                .unwrap_or("Bedrock streaming error");
            deltas.push(AiStreamDelta::StreamError {
                error: AiError::new(AiErrorKind::StreamMidError, message).with_raw(payload.clone()),
            });
            return Ok(());
        }
        deltas.push(AiStreamDelta::Unknown {
            raw: payload.to_string(),
        });
        Ok(())
    }
}

impl Default for BedrockStreamParser {
    fn default() -> Self {
        Self::new()
    }
}

fn take_event_frame(buffer: &mut Vec<u8>) -> anyhow::Result<Option<Value>> {
    const PRELUDE_SIZE: usize = 12;
    const MESSAGE_CRC_SIZE: usize = 4;
    const MAX_FRAME_SIZE: usize = 16 * 1024 * 1024;
    if buffer.len() < PRELUDE_SIZE {
        return Ok(None);
    }
    let total_length =
        u32::from_be_bytes(buffer[0..4].try_into().expect("four-byte frame length")) as usize;
    let header_length =
        u32::from_be_bytes(buffer[4..8].try_into().expect("four-byte header length")) as usize;
    if !(PRELUDE_SIZE + MESSAGE_CRC_SIZE..=MAX_FRAME_SIZE).contains(&total_length) {
        bail!("invalid Bedrock Event Stream frame length {total_length}");
    }
    if header_length > total_length.saturating_sub(PRELUDE_SIZE + MESSAGE_CRC_SIZE) {
        bail!("invalid Bedrock Event Stream header length {header_length}");
    }
    if buffer.len() < total_length {
        return Ok(None);
    }
    let frame: Vec<u8> = buffer.drain(..total_length).collect();
    let payload_start = PRELUDE_SIZE + header_length;
    let payload_end = total_length - MESSAGE_CRC_SIZE;
    let payload: Value = serde_json::from_slice(&frame[payload_start..payload_end])
        .context("parse Bedrock Event Stream JSON payload")?;
    Ok(Some(payload))
}

/// 裁剪可能删除首条对话、非文本指令块或未配齐的调用。先在出站副本固化原始边界，
/// 防止裁剪后内联指令变成前导指令。配置更新是控制项，不是消息。
pub(crate) fn prepare_history(request: &mut AiRequest) -> Result<(), &'static str> {
    request.fold_configuration_updates();
    stravia_protocol_contract::protocol::ir::instructions::materialize_inline_instructions(
        &mut request.items,
    )?;
    // 裸空块列表会被宿主按无内容消息裁掉；空结果仍须占用对应的工具槽位。
    for item in &mut request.items {
        if item.role == Role::Assistant {
            additional_tool_calls(item)?;
        }
        if item.role == Role::Tool
            && matches!(&item.content, MessageContent::Blocks(blocks) if blocks.is_empty())
        {
            item.content = MessageContent::Text(String::new().into());
        }
    }
    Ok(())
}

fn encode_messages(items: &[AiItem]) -> anyhow::Result<(&[AiItem], Vec<Value>)> {
    let (leading, projected) =
        stravia_protocol_contract::protocol::ir::instructions::project_instructions(items);
    let mut messages = Vec::new();
    for item in projected {
        let item = item.map_err(anyhow::Error::msg)?;
        match item.role {
            Role::System | Role::Developer => unreachable!("instructions already projected"),
            Role::User => {
                let content = encode_user_content(&item.content)?;
                if !content.is_empty() {
                    messages.push(json!({"role": "user", "content": content}));
                }
            }
            Role::Assistant => {
                let content = encode_assistant_content(item.source)?;
                // 只含无法承载的受保护推理载荷（且无 tool call）的条目编码为空；
                // 空 assistant 消息会被上游拒绝，整条跳过。tool 结果只依赖其它
                // 条目的 tool call，跳过不会破坏配对。
                if !content.is_empty() {
                    messages.push(json!({"role": "assistant", "content": content}));
                }
            }
            Role::Tool => {
                let content = encode_tool_result(item.source)?;
                if !content.is_empty() {
                    messages.push(json!({"role": "user", "content": content}));
                } else if let Some(id) = item.source.tool_call_id.as_deref()
                    && messages.iter().rev().any(|message| {
                        message["content"].as_array().is_some_and(|parts| {
                            parts.iter().any(|part| part["toolUse"]["toolUseId"] == id)
                        })
                    })
                {
                    bail!("Bedrock cannot represent the result of a retained tool call");
                }
            }
        }
    }
    Ok((leading, messages))
}

fn encode_user_content(content: &MessageContent) -> anyhow::Result<Vec<Value>> {
    match content {
        MessageContent::Text(text) => Ok(vec![json!({"text": text})]),
        MessageContent::Blocks(blocks) => {
            let mut parts = Vec::new();
            for block in blocks {
                match block {
                    ContentBlock::Text {
                        text,
                        cache_control,
                    } => {
                        parts.push(json!({"text": text}));
                        append_cache_point(&mut parts, cache_control.as_ref());
                    }
                    ContentBlock::Image {
                        source: MediaSource::Base64 { media_type, data },
                        ..
                    } => {
                        if let Ok(format) = bedrock_image_format(media_type) {
                            parts.push(
                                json!({"image": {"format": format, "source": {"bytes": data}}}),
                            );
                        }
                    }
                    ContentBlock::Document {
                        source,
                        title,
                        context,
                        ..
                    } => {
                        let document = match source {
                            DocumentSource::Base64Pdf { data } if !data.is_empty() => {
                                Some(bedrock_document(
                                    "pdf",
                                    json!({"bytes": data}),
                                    title.as_deref(),
                                    context.as_deref(),
                                ))
                            }
                            DocumentSource::PlainText { data } => Some(bedrock_document(
                                "txt",
                                json!({"text": data}),
                                title.as_deref(),
                                context.as_deref(),
                            )),
                            // URLs require fetching or S3 access; Blocks are flattened upstream.
                            _ => None,
                        };
                        if let Some(document) = document {
                            parts.push(document);
                        }
                    }
                    ContentBlock::File {
                        source:
                            MediaSource::Base64 {
                                media_type: source_type,
                                data,
                            },
                        media_type,
                    } if !data.is_empty() => {
                        if let Some(format) =
                            bedrock_document_format(media_type.as_deref().unwrap_or(source_type))
                        {
                            parts.push(bedrock_document(
                                format,
                                json!({"bytes": data}),
                                None,
                                None,
                            ));
                        }
                    }
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        content_kind,
                        is_error,
                        ..
                    } => {
                        let content = bedrock_tool_result_content(content, *content_kind);
                        if !content.is_empty() {
                            parts.push(json!({"toolResult": {
                                "toolUseId": tool_use_id,
                                "content": content,
                                "status": is_error.is_some_and(|error| error).then_some("error"),
                            }}));
                        }
                    }
                    _ => {}
                }
            }
            // Converse requires a text sibling for documents. Its ContentBlock.text
            // shape is unconstrained String (unlike SystemContentBlock's NonEmptyString).
            // An empty carrier adds no instructions or third-party title/context text.
            if parts.iter().any(|part| part.get("document").is_some())
                && !parts.iter().any(|part| part.get("text").is_some())
            {
                parts.push(json!({"text": ""}));
            }
            Ok(parts)
        }
    }
}

// DocumentBlock: https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_DocumentBlock.html
// DocumentSource bytes are already base64 on the JSON wire; text is a native source.
fn bedrock_document(
    format: &str,
    source: Value,
    title: Option<&str>,
    context: Option<&str>,
) -> Value {
    let name = title
        .filter(|name| bedrock_document_name_valid(name))
        .unwrap_or("document");
    let mut document = json!({"format": format, "name": name, "source": source});
    if let Some(context) = context {
        document["context"] = json!(context);
    }
    json!({"document": document})
}

fn bedrock_document_name_valid(name: &str) -> bool {
    let mut previous_whitespace = false;
    let mut length = 0;
    for character in name.chars() {
        length += 1;
        if length > 200 {
            return false;
        }
        let whitespace = character.is_whitespace();
        if (whitespace && previous_whitespace)
            || !(character.is_alphanumeric()
                || whitespace
                || matches!(character, '-' | '(' | ')' | '[' | ']'))
        {
            return false;
        }
        previous_whitespace = whitespace;
    }
    length > 0
}

fn bedrock_document_format(media_type: &str) -> Option<&'static str> {
    match media_type {
        "application/pdf" => Some("pdf"),
        "text/csv" | "application/csv" => Some("csv"),
        "application/msword" => Some("doc"),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => Some("docx"),
        "application/vnd.ms-excel" => Some("xls"),
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => Some("xlsx"),
        "text/html" => Some("html"),
        "text/plain" => Some("txt"),
        "text/markdown" | "text/x-markdown" => Some("md"),
        _ => None,
    }
}

fn encode_assistant_content(item: &AiItem) -> anyhow::Result<Vec<Value>> {
    let mut content = match &item.content {
        MessageContent::Text(text) => vec![json!({"text": text})],
        MessageContent::Blocks(blocks) => {
            let mut parts = Vec::new();
            for block in blocks {
                match block {
                    ContentBlock::Text {
                        text,
                        cache_control,
                    } => {
                        parts.push(json!({"text": text}));
                        append_cache_point(&mut parts, cache_control.as_ref());
                    }
                    ContentBlock::Thinking {
                        thinking,
                        signature,
                    } => match signature
                        .as_deref()
                        .filter(|value| !value.trim().is_empty())
                    {
                        // 有签名的思考走原生 reasoningText 载体，签名原样透传。
                        Some(signature) => {
                            parts.push(reasoning_text_block(thinking, Some(signature)))
                        }
                        // Claude on Bedrock 拒绝无签名 reasoningContent；
                        // 无签名明文只能降级为普通 text 块，否则整个请求被拒。
                        None if !thinking.is_empty() => parts.push(json!({"text": thinking})),
                        None => {}
                    },
                    ContentBlock::Reasoning {
                        summary,
                        content: segments,
                        encrypted_content,
                    } => match encrypted_content
                        .as_deref()
                        .filter(|value| !value.trim().is_empty())
                    {
                        // encrypted_content 是来源上游的不透明载荷；Converse 的
                        // reasoningText.signature 能原生承载这类密文，仅回放已验证来源的载荷。
                        Some(encrypted) => parts.push(reasoning_text_block(
                            &reasoning_plaintext(summary, segments),
                            Some(encrypted),
                        )),
                        // 与无签名 Thinking 同理降级：每段非空文本一个 text 块，
                        // 保持在原位置顺序。
                        None => {
                            for text in summary
                                .iter()
                                .chain(segments)
                                .filter(|text| !text.is_empty())
                            {
                                parts.push(json!({"text": text}));
                            }
                        }
                    },
                    // redactedContent 是 Converse 原生载体（blob，JSON 中为 base64
                    // 字符串）；IR 的 data 已是 base64，原样透传。
                    ContentBlock::RedactedThinking { data } if !data.is_empty() => {
                        parts.push(json!({"reasoningContent": {"redactedContent": data}}))
                    }
                    ContentBlock::RedactedThinking { .. } => {}
                    ContentBlock::ToolUse {
                        id,
                        name,
                        input,
                        cache_control,
                    } if input.is_object() => {
                        parts.push(
                            json!({"toolUse": {"toolUseId": id, "name": name, "input": input}}),
                        );
                        append_cache_point(&mut parts, cache_control.as_ref());
                    }
                    _ => {}
                }
            }
            parts
        }
    };
    for call in additional_tool_calls(item).map_err(anyhow::Error::msg)? {
        let input = if call.format.is_plain_text() {
            Some(json!({ "input": call.arguments }))
        } else {
            serde_json::from_str::<Value>(&call.arguments)
                .ok()
                .filter(Value::is_object)
        };
        if let Some(input) = input {
            content.push(json!({"toolUse": {
                "toolUseId": call.id, "name": call.name, "input": input,
            }}));
        }
    }
    Ok(content)
}

/// 一个 `reasoningContent.reasoningText` 块；signature 仅在调用方确认非空时给出。
fn reasoning_text_block(text: &str, signature: Option<&str>) -> Value {
    let mut reasoning = Map::from_iter([("text".into(), Value::String(text.to_owned()))]);
    if let Some(signature) = signature {
        reasoning.insert("signature".into(), Value::String(signature.to_owned()));
    }
    json!({"reasoningContent": {"reasoningText": Value::Object(reasoning)}})
}

/// Reasoning 的明文按 summary → content 顺序、跳过空串后拼接为单段文本。
fn reasoning_plaintext(summary: &[String], content: &[String]) -> String {
    summary
        .iter()
        .chain(content)
        .filter(|text| !text.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n")
}

fn bedrock_tool_result_content(
    content: &Value,
    kind: Option<stravia_protocol_contract::protocol::ir::ToolResultContentKind>,
) -> Vec<Value> {
    use stravia_protocol_contract::protocol::ir::ToolResultContentKind;
    if kind != Some(ToolResultContentKind::ContentBlocks) {
        return vec![json!({"json": content})];
    }
    if let Some(text) = content.as_str() {
        return vec![json!({"text": text})];
    }
    if content.as_array().is_some_and(Vec::is_empty) {
        return vec![json!({"text": ""})];
    }
    let mut parts = Vec::new();
    for block in content.as_array().into_iter().flatten() {
        if let Some(text) = super::tool_result_block_text(block) {
            parts.push(json!({"text": text}));
            continue;
        }
        match block.get("type").and_then(Value::as_str) {
            None => {
                if let Some(value) = block.get("json") {
                    parts.push(json!({"json": value}));
                } else if let Some(image) = block.get("image")
                    && matches!(
                        image.get("format").and_then(Value::as_str),
                        Some("png" | "jpeg" | "gif" | "webp")
                    )
                    && image
                        .pointer("/source/bytes")
                        .and_then(Value::as_str)
                        .is_some()
                {
                    parts.push(json!({"image": image}));
                }
            }
            Some("image") => {
                if let Some(source) = block.get("source")
                    && source.get("type").and_then(Value::as_str) == Some("base64")
                    && let (Some(media_type), Some(data)) = (
                        source.get("media_type").and_then(Value::as_str),
                        source.get("data").and_then(Value::as_str),
                    )
                    && let Ok(format) = bedrock_image_format(media_type)
                {
                    parts.push(json!({"image": {"format": format, "source": {"bytes": data}}}));
                }
            }
            _ => {}
        }
    }
    parts
}

fn encode_tool_result(item: &AiItem) -> anyhow::Result<Vec<Value>> {
    let Some(tool_use_id) = item.tool_call_id.as_deref() else {
        return Ok(Vec::new());
    };
    let mut is_error = false;
    let content = match &item.content {
        MessageContent::Text(text) => vec![json!({"text": text})],
        MessageContent::Blocks(blocks) if blocks.is_empty() => vec![json!({"text": ""})],
        MessageContent::Blocks(blocks) => {
            let mut parts = Vec::new();
            for block in blocks {
                match block {
                    ContentBlock::Text { text, .. } => parts.push(json!({"text": text})),
                    ContentBlock::ToolResult {
                        content,
                        content_kind,
                        is_error: error,
                        ..
                    } => {
                        let projected = bedrock_tool_result_content(content, *content_kind);
                        if !projected.is_empty() {
                            is_error |= *error == Some(true);
                            parts.extend(projected);
                        }
                    }
                    _ => {}
                }
            }
            parts
        }
    };
    if content.is_empty() {
        return Ok(Vec::new());
    }
    let mut result = json!({"toolUseId": tool_use_id, "content": content});
    if is_error {
        result["status"] = json!("error");
    }
    Ok(vec![json!({"toolResult": result})])
}

fn encode_inference_config(request: &AiRequest) -> Map<String, Value> {
    let mut config = Map::new();
    if let Some(value) = request.generation.max_tokens {
        config.insert("maxTokens".into(), Value::from(value));
    }
    if let Some(value) = request.generation.temperature {
        config.insert("temperature".into(), Value::from(value));
    }
    if let Some(value) = request.generation.top_p {
        config.insert("topP".into(), Value::from(value));
    }
    if let Some(value) = &request.generation.stop {
        config.insert(
            "stopSequences".into(),
            Value::Array(value.iter().cloned().map(Value::String).collect()),
        );
    }
    config
}

fn encode_tool_config(request: &AiRequest) -> anyhow::Result<Option<Value>> {
    let Some(tools) = request.tools.as_deref().filter(|tools| !tools.is_empty()) else {
        return Ok(None);
    };
    let mut definitions = Vec::with_capacity(tools.len());
    for tool in tools {
        definitions.push(encode_tool(tool));
    }
    let mut tool_config = Map::from_iter([("tools".into(), Value::Array(definitions))]);
    if let Some(choice) = &request.tool_choice {
        let choice = match choice {
            ToolChoice::Auto => json!({"auto": {}}),
            ToolChoice::Required => json!({"any": {}}),
            ToolChoice::Named { name } => json!({"tool": {"name": name}}),
            ToolChoice::None | ToolChoice::Allowed { .. } | ToolChoice::Native(_) => {
                return Ok(Some(Value::Object(tool_config)));
            }
        };
        tool_config.insert("toolChoice".into(), choice);
    }
    Ok(Some(Value::Object(tool_config)))
}

fn encode_tool(tool: &ToolSpec) -> Value {
    json!({"toolSpec": {
        "name": tool.name,
        "description": tool.description,
        "inputSchema": {"json": tool.parameters},
    }})
}

#[cfg(test)]
fn decode_messages(body: &Value) -> anyhow::Result<Vec<AiItem>> {
    body.get("messages")
        .and_then(Value::as_array)
        .context("Bedrock request is missing messages")?
        .iter()
        .map(|message| {
            let role = match required_string(message, "role")?.as_str() {
                "user" => Role::User,
                "assistant" => Role::Assistant,
                other => bail!("unsupported Bedrock message role `{other}`"),
            };
            let blocks = decode_cached_blocks(
                message
                    .get("content")
                    .context("Bedrock message is missing content")?,
            )?;
            Ok(AiItem {
                role,
                content: MessageContent::Blocks(blocks),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            })
        })
        .collect()
}

fn append_cache_point(
    parts: &mut Vec<Value>,
    cache: Option<&stravia_protocol_contract::protocol::ir::CacheControl>,
) {
    if let Some(cache) = cache {
        let ttl = match cache.ttl {
            stravia_protocol_contract::protocol::ir::CacheTtl::Ephemeral5m => "5m",
            stravia_protocol_contract::protocol::ir::CacheTtl::Ephemeral1h => "1h",
        };
        parts.push(json!({"cachePoint": {"type": "default", "ttl": ttl}}));
    }
}

#[cfg(test)]
fn decode_cached_blocks(value: &Value) -> anyhow::Result<Vec<ContentBlock>> {
    let mut blocks = Vec::new();
    for part in value
        .as_array()
        .context("Bedrock content must be an array")?
    {
        if let Some(point) = part.get("cachePoint") {
            let cache = decode_cache_point(point)?;
            match blocks.last_mut() {
                Some(
                    ContentBlock::Text { cache_control, .. }
                    | ContentBlock::ToolUse { cache_control, .. },
                ) => *cache_control = Some(cache),
                _ => bail!("Bedrock cache point must follow a supported cacheable block"),
            }
        } else {
            blocks.push(decode_content_block(part)?);
        }
    }
    Ok(blocks)
}

#[cfg(test)]
fn decode_cache_point(
    point: &Value,
) -> anyhow::Result<stravia_protocol_contract::protocol::ir::CacheControl> {
    anyhow::ensure!(
        point.get("type").and_then(Value::as_str) == Some("default"),
        "unsupported Bedrock cache point type"
    );
    Ok(match point.get("ttl").and_then(Value::as_str) {
        None | Some("5m") => stravia_protocol_contract::protocol::ir::CacheControl::ephemeral(),
        Some("1h") => stravia_protocol_contract::protocol::ir::CacheControl::ephemeral_1h(),
        Some(_) => bail!("unsupported Bedrock cache point TTL"),
    })
}

fn decode_content_block(block: &Value) -> anyhow::Result<ContentBlock> {
    if let Some(text) = block.get("text").and_then(Value::as_str) {
        return Ok(ContentBlock::Text {
            text: text.to_owned().into(),
            cache_control: None,
        });
    }
    if let Some(tool) = block.get("toolUse") {
        return Ok(ContentBlock::ToolUse {
            id: (required_string(tool, "toolUseId")?).into(),
            name: required_string(tool, "name")?,
            input: tool.get("input").cloned().unwrap_or_else(|| json!({})),
            cache_control: None,
        });
    }
    if let Some(result) = block.get("toolResult") {
        return Ok(ContentBlock::ToolResult {
            tool_use_id: (required_string(result, "toolUseId")?).into(),
            content_kind: Some(
                stravia_protocol_contract::protocol::ir::ToolResultContentKind::ContentBlocks,
            ),
            content: result
                .get("content")
                .cloned()
                .unwrap_or_else(|| Value::Array(Vec::new())),
            is_error: result
                .get("status")
                .and_then(Value::as_str)
                .map(|status| status == "error"),
            cache_control: None,
        });
    }
    if let Some(reasoning) = block.pointer("/reasoningContent/reasoningText") {
        return Ok(ContentBlock::Thinking {
            thinking: required_string(reasoning, "text")?,
            signature: reasoning
                .get("signature")
                .and_then(Value::as_str)
                .map(str::to_string),
        });
    }
    // redactedContent 是 blob：JSON 线上即 base64 字符串，与 IR 的 data 字段对应。
    if let Some(data) = block
        .pointer("/reasoningContent/redactedContent")
        .and_then(Value::as_str)
    {
        return Ok(ContentBlock::RedactedThinking {
            data: data.to_string(),
        });
    }
    bail!("unsupported Bedrock content block")
}

#[cfg(test)]
fn decode_tools(value: &Value) -> anyhow::Result<Vec<ToolSpec>> {
    let mut tools: Vec<ToolSpec> = Vec::new();
    for tool in value.as_array().context("Bedrock tools must be an array")? {
        if tool.get("cachePoint").is_none() {
            let spec = tool
                .get("toolSpec")
                .context("Bedrock tool is missing toolSpec")?;
            tools.push(ToolSpec {
                name: required_string(spec, "name")?,
                description: spec
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                parameters: spec
                    .pointer("/inputSchema/json")
                    .cloned()
                    .unwrap_or_else(|| json!({})),
                strict: None,
                defer_loading: None,
            });
        }
    }
    Ok(tools)
}

#[cfg(test)]
fn decode_tool_choice(value: &Value) -> anyhow::Result<ToolChoice> {
    if value.get("auto").is_some() {
        return Ok(ToolChoice::Auto);
    }
    if value.get("any").is_some() {
        return Ok(ToolChoice::Required);
    }
    if let Some(name) = value.pointer("/tool/name").and_then(Value::as_str) {
        return Ok(ToolChoice::Named { name: name.into() });
    }
    bail!("unsupported Bedrock toolChoice")
}

fn bedrock_usage(value: Option<&Value>) -> Usage {
    let prompt_tokens = value
        .and_then(|usage| usage.get("inputTokens"))
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .unwrap_or_default();
    let completion_tokens = value
        .and_then(|usage| usage.get("outputTokens"))
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .unwrap_or_default();
    let total_tokens = value
        .and_then(|usage| usage.get("totalTokens"))
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .unwrap_or_else(|| prompt_tokens.saturating_add(completion_tokens));
    Usage {
        prompt_tokens,
        completion_tokens,
        total_tokens,
        required_components_known: value.is_some(),
        ..Usage::default()
    }
}

fn map_finish_reason(reason: &str) -> &str {
    match reason {
        "end_turn" | "stop_sequence" => "stop",
        "max_tokens" => "length",
        "tool_use" => "tool_calls",
        "content_filtered" | "guardrail_intervened" => "content_filter",
        _ => "other",
    }
}

fn bedrock_image_format(media_type: &str) -> anyhow::Result<&'static str> {
    match media_type {
        "image/jpeg" => Ok("jpeg"),
        "image/png" => Ok("png"),
        "image/gif" => Ok("gif"),
        "image/webp" => Ok("webp"),
        other => bail!("unsupported Bedrock image MIME type `{other}`"),
    }
}

fn required_string(value: &Value, key: &str) -> anyhow::Result<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .with_context(|| format!("missing string `{key}`"))
}

fn required_usize(value: &Value, key: &str) -> anyhow::Result<usize> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .with_context(|| format!("missing unsigned integer `{key}`"))
}

#[cfg(test)]
fn string_array(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|value| value.as_str().map(str::to_string))
        .collect()
}

fn content_block_name(block: &ContentBlock) -> &'static str {
    match block {
        ContentBlock::Text { .. } => "text",
        ContentBlock::Image { .. } => "image",
        ContentBlock::Audio { .. } => "audio",
        ContentBlock::File { .. } => "file",
        ContentBlock::Video { .. } => "video",
        ContentBlock::Thinking { .. } => "thinking",
        ContentBlock::Reasoning { .. } => "reasoning",
        ContentBlock::Compaction { .. } => "compaction",
        ContentBlock::CompactionTrigger {} => "compaction_trigger",
        ContentBlock::AgentMessage(_) => "agent_message",
        ContentBlock::ToolSearchCall { .. } => "tool_search_call",
        ContentBlock::ToolSearchOutput { .. } => "tool_search_output",
        ContentBlock::ConfigurationUpdate(_) => "configuration_update",
        ContentBlock::RedactedThinking { .. } => "redacted_thinking",
        ContentBlock::ToolUse { .. } => "tool_use",
        ContentBlock::ToolResult { .. } => "tool_result",
        ContentBlock::ServerToolUse { .. } => "server_tool_use",
        ContentBlock::ServerToolResult { .. } => "server_tool_result",
        ContentBlock::Document { .. } => "document",
        ContentBlock::SearchResult { .. } => "search_result",
        ContentBlock::Citation { .. } => "citation",
        ContentBlock::ExecutableCode { .. } => "executable_code",
        ContentBlock::CodeExecutionResult { .. } => "code_execution_result",
        ContentBlock::ContainerUpload { .. } => "container_upload",
        ContentBlock::Refusal { .. } => "refusal",
        ContentBlock::PlatformToolActivity(_) => "platform_tool_activity",
        ContentBlock::Unknown { .. } => "unknown",
    }
}

#[cfg(test)]
mod tests;
