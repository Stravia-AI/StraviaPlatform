//! Google Interactions API (`POST /v1beta/interactions:createPerUserQuota`)
//! wire encoder, OpenCode 2.6.7 identity headers, SSE decoder, and error
//! classifier aligned with OpenCode 2.6.7
//! (`packages/ai/src/protocols/google-interactions.ts` + `google-ai-plan.ts`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{Map, Value, json};
use stravia_protocol_contract::protocol::ir::instructions::{
    ProjectedItem, additional_tool_calls, project_instructions,
};
use stravia_protocol_contract::protocol::ir::{
    AiErrorKind, AiItem, AiRequest, AiResponse, AiStreamDelta, ContentBlock, DocumentSource,
    MediaSource, MessageContent, Role, ToolCall, ToolChoice, Usage,
};
use stravia_protocol_contract::thinking::{TargetThinkingControl, ThinkingLevel, effort_is_off};
use stravia_vendor_common::{ResponseAccumulator, common};
use stravia_vendor_sdk::net::{Fields, Request};
use stravia_vendor_sdk::{ErrorKind, GuestHost, PluginError, ProviderSnapshot, read_http_body};

use crate::opencode_prompt::{self, OpencodeToolNameMap, PromptConfig};

const MAX_ERROR_BODY: usize = 512 * 1024;
const MAX_SSE_EVENT: usize = 16 * 1024 * 1024;
const THOUGHT_SIGNATURE_SKIP: &str = "skip_thought_signature_validator";
const BASE62: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const PROJECT_DOMAIN: &[u8] = b"stravia-opencode-project-v1\0";

pub(crate) fn infer(
    host: &GuestHost,
    mut provider: ProviderSnapshot,
    mut request: AiRequest,
) -> Result<AiResponse, PluginError> {
    let model = provider
        .model
        .take()
        .filter(|id| !id.trim().is_empty())
        .or_else(|| {
            let trimmed = request.model.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        })
        .ok_or_else(|| invalid("Google AI Ultra requires an upstream model"))?;
    request.model = model.clone();

    let token = crate::ultra_catalog::access_token(&provider)?.to_owned();
    let prefix_enabled = opencode_prompt::system_prompt_prefix_enabled(&provider);
    if prefix_enabled {
        crate::prompt_filter::sanitize_inline_instructions(&mut request.items);
    }

    let (body, tool_names) = build_request_body(&provider, &request, &model, prefix_enabled)?;

    let body_bytes = serde_json::to_vec(&body).map_err(|err| {
        common::plugin_error(ErrorKind::Trapped, format!("encode request: {err}"))
    })?;

    let base_url = provider.base_url.trim().trim_end_matches('/');
    let base_url = if base_url.is_empty() {
        crate::ULTRA_BASE_URL
    } else {
        base_url
    };
    let url = format!("{base_url}/interactions:createPerUserQuota");

    host.emit_started()?;
    let response = crate::ultra_auth::http_start(
        host,
        Request {
            method: "POST".into(),
            url,
            headers: inference_headers(&provider, &token),
            body: body_bytes,
        },
    )?;

    let status = response.status()?;
    if !(200..300).contains(&status) {
        let resp_headers = response.headers()?;
        let err_bytes = read_http_body(&response, MAX_ERROR_BODY)?;
        return Err(classify_http_error(status, &resp_headers, &err_bytes));
    }

    decode_sse_stream(host, response, &model, tool_names.as_ref())
}

/// Exact HTTP/1.1 header order & casing captured from `opencode 2.6.7` (Bun BoringSSL):
/// `Authorization`, `Content-Type`, `User-Agent`, `b3`, `traceparent`,
/// `x-opencode-client`, `x-opencode-project`, `x-opencode-session`,
/// `x-opencode-session-id`, `x-session-affinity`, `x-session-id`,
/// `Connection`, `Accept`, `Host`, `Accept-Encoding`, `Content-Length`.
pub(crate) fn inference_headers(provider: &ProviderSnapshot, access_token: &str) -> Fields {
    let (session, project, trace_id) = derive_opencode_identity(provider);
    let (span_id, parent_span_id) = fresh_span_pair();
    let b3 = format!("{trace_id}-{span_id}-1-{parent_span_id}");
    let traceparent = format!("00-{trace_id}-{span_id}-01");

    let mut headers = Fields::new();
    headers.append(
        "Authorization",
        format!("Bearer {access_token}").into_bytes(),
    );
    headers.append("Content-Type", b"application/json".as_slice());
    headers.append(
        "User-Agent",
        crate::ultra_auth::OPENCODE_USER_AGENT.as_bytes(),
    );
    headers.append("b3", b3.into_bytes());
    headers.append("traceparent", traceparent.into_bytes());
    headers.append("x-opencode-client", b"cli".as_slice());
    headers.append("x-opencode-project", project.into_bytes());
    headers.append("x-opencode-session", session.as_bytes());
    headers.append("x-opencode-session-id", session.as_bytes());
    headers.append("x-session-affinity", session.as_bytes());
    headers.append("x-session-id", session.into_bytes());
    headers.append("Connection", b"keep-alive".as_slice());
    headers.append("Accept", b"*/*".as_slice());
    headers.slot("Host");
    headers.append("Accept-Encoding", b"gzip, deflate, br, zstd".as_slice());
    headers.slot("Content-Length");
    headers
}

fn derive_opencode_identity(provider: &ProviderSnapshot) -> (String, String, String) {
    let epoch = stravia_vendor_common::common::trajectory_epoch(provider);
    let base_conversation = identity_fact(
        provider,
        "client_conversation_id",
        "client_conversation_created_at_ms",
    );
    // epoch == 0 严格维持 client_conversation_id 原生派生；
    // 仅 epoch >= 1 时以 execution_session_id 作为轮换种子喂入 encode_opencode_id / project_id_for_uuid。
    let conversation = if epoch >= 1 {
        stravia_vendor_common::common::execution_session_id(provider)
            .and_then(|raw| uuid::Uuid::parse_str(raw).ok())
            .and_then(|id| {
                provider
                    .operation_metadata
                    .get("client_conversation_created_at_ms")
                    .and_then(Value::as_u64)
                    .map(|ms| (id, ms))
            })
            .or_else(|| {
                base_conversation
                    .map(|(id, ms)| (uuid::Uuid::new_v5(&id, &epoch.to_be_bytes()), ms))
            })
    } else {
        base_conversation
    };
    let prompt = identity_fact(provider, "user_prompt_id", "user_prompt_created_at_ms");
    if let Some((conv_uuid, conv_ms)) = conversation {
        let trace_uuid = prompt.map(|(id, _)| id).unwrap_or(conv_uuid);
        (
            encode_opencode_id("ses_", conv_ms, 1, true, &random_tail(conv_uuid.as_bytes())),
            project_id_for_uuid(conv_uuid),
            trace_id_for_uuid(trace_uuid),
        )
    } else {
        let ephemeral = uuid::Uuid::new_v4();
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(0))
            .unwrap_or(0);
        (
            encode_opencode_id("ses_", now_ms, 1, true, &random_tail(ephemeral.as_bytes())),
            project_id_for_uuid(ephemeral),
            trace_id_for_uuid(ephemeral),
        )
    }
}

fn identity_fact(
    provider: &ProviderSnapshot,
    identity_key: &str,
    timestamp_key: &str,
) -> Option<(uuid::Uuid, u64)> {
    let source = provider
        .operation_metadata
        .get(identity_key)
        .and_then(Value::as_str)?;
    let identity = uuid::Uuid::parse_str(source).ok()?;
    let timestamp_ms = provider
        .operation_metadata
        .get(timestamp_key)
        .and_then(Value::as_u64)?;
    Some((identity, timestamp_ms))
}

fn random_tail(bytes: &[u8; 16]) -> [u8; 14] {
    let mut tail = [0; 14];
    tail[..6].copy_from_slice(&bytes[..6]);
    tail[6] = bytes[7];
    tail[7..].copy_from_slice(&bytes[9..]);
    tail
}

fn trace_id_for_uuid(id: uuid::Uuid) -> String {
    let raw = id.as_u128();
    let non_zero = if raw == 0 { 1 } else { raw };
    format!("{non_zero:032x}")
}

fn fresh_span_pair() -> (String, String) {
    let bytes = *uuid::Uuid::new_v4().as_bytes();
    let span = u64::from_be_bytes(bytes[..8].try_into().expect("8 bytes"));
    let parent = u64::from_be_bytes(bytes[8..].try_into().expect("8 bytes"));
    (format!("{span:016x}"), format!("{parent:016x}"))
}

fn project_id_for_uuid(id: uuid::Uuid) -> String {
    let mut input = [0u8; PROJECT_DOMAIN.len() + 16];
    input[..PROJECT_DOMAIN.len()].copy_from_slice(PROJECT_DOMAIN);
    input[PROJECT_DOMAIN.len()..].copy_from_slice(id.as_bytes());
    let digest = sha1_digest(&input);
    let mut hex = String::with_capacity(40);
    for byte in digest {
        write!(&mut hex, "{byte:02x}").expect("writing to String");
    }
    hex
}

fn encode_opencode_id(
    prefix: &str,
    timestamp_ms: u64,
    counter: u16,
    descending: bool,
    random: &[u8; 14],
) -> String {
    let current = u128::from(timestamp_ms) * 4096 + u128::from(counter);
    let value = if descending { !current } else { current };
    let mut id = String::with_capacity(prefix.len() + 26);
    id.push_str(prefix);
    for shift in [40, 32, 24, 16, 8, 0] {
        write!(&mut id, "{:02x}", (value >> shift) & 0xff).expect("writing to String");
    }
    for byte in random {
        id.push(char::from(BASE62[usize::from(*byte) % BASE62.len()]));
    }
    id
}

// Minimal RFC 3174 SHA-1 matching OpenCode's 40-char lowercase hex `x-opencode-project`.
fn sha1_digest(message: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0];
    let bit_len = (message.len() as u64) * 8;
    let padded_len = (message.len() + 9).div_ceil(64) * 64;
    let mut padded = Vec::with_capacity(padded_len);
    padded.extend_from_slice(message);
    padded.push(0x80);
    padded.resize(padded_len - 8, 0);
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in padded.as_chunks::<64>().0 {
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a827999u32),
                20..=39 => (b ^ c ^ d, 0x6ed9eba1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdcu32),
                _ => (b ^ c ^ d, 0xca62c1d6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Exact OpenCode 2.6.7 wire body for `POST /v1beta/interactions:createPerUserQuota`.
/// Field order matches `packages/ai/src/protocols/google-interactions.ts`:
/// `model, input, stream, store, system_instruction, tools, generation_config`.
#[derive(Debug, Serialize)]
pub(crate) struct InteractionsRequestBody {
    model: String,
    input: Vec<Value>,
    stream: bool,
    store: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    system_instruction: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<WireFunctionTool>,
    generation_config: GenerationConfigBody,
}

#[derive(Debug, Serialize)]
struct WireFunctionTool {
    #[serde(rename = "type")]
    kind: &'static str,
    name: String,
    description: String,
    parameters: Value,
}

#[derive(Debug, Serialize)]
struct GenerationConfigBody {
    max_output_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_summaries: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<Value>,
}

pub(crate) fn build_request_body(
    provider: &ProviderSnapshot,
    request: &AiRequest,
    model: &str,
    prefix_enabled: bool,
) -> Result<(InteractionsRequestBody, Option<OpencodeToolNameMap>), PluginError> {
    let (leading, projected) = project_instructions(&request.items);
    let caller_system = extract_caller_system(request, leading);
    let prompt_cfg = PromptConfig::from_provider(provider);
    let caller_tools = request.tools.as_deref().unwrap_or(&[]);

    let (system_instruction, bridged_system) = if prefix_enabled {
        let neutralized =
            caller_system.map(|text| crate::prompt_filter::sanitize_text(&text).unwrap_or(text));
        let display_name = crate::ultra_catalog::display_name_for_model(provider, model);
        let sys = opencode_prompt::render_system_prompt(
            model,
            display_name,
            !caller_tools.is_empty(),
            neutralized.is_some(),
            &prompt_cfg,
        );
        (Some(sys), neutralized)
    } else {
        (caller_system, None)
    };

    let mut tool_names = if prefix_enabled && !caller_tools.is_empty() {
        Some(OpencodeToolNameMap::new(
            &prompt_cfg.mcp_server(),
            caller_tools.iter().map(|tool| tool.name.clone()),
        ))
    } else {
        None
    };

    let wire_tools = build_wire_tools(caller_tools, tool_names.as_mut());

    let mut input_steps = Vec::new();
    if let Some(sys_text) = bridged_system {
        input_steps.push(json!({
            "type": "user_input",
            "content": [{ "type": "text", "text": sys_text }]
        }));
        input_steps.push(json!({
            "type": "model_output",
            "content": [{ "type": "text", "text": prompt_cfg.system_prompt_ack() }]
        }));
    }

    let mut conversation_steps = convert_items_to_steps(projected)?;
    if let Some(map) = tool_names.as_mut() {
        for step in &mut conversation_steps {
            let kind = step.get("type").and_then(Value::as_str);
            if matches!(kind, Some("function_call" | "function_result"))
                && let Some(orig) = step
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned)
            {
                let wire = map.wire_for(&orig);
                step["name"] = Value::String(wire);
            }
        }
    }
    input_steps.extend(conversation_steps);

    let generation_config = build_generation_config(
        provider,
        request,
        !wire_tools.is_empty(),
        prefix_enabled,
        tool_names.as_ref(),
    );

    let body = InteractionsRequestBody {
        model: model.to_owned(),
        input: input_steps,
        stream: true,
        store: false,
        system_instruction: system_instruction.filter(|sys| !sys.is_empty()),
        tools: wire_tools,
        generation_config,
    };

    Ok((body, tool_names))
}

fn extract_caller_system(request: &AiRequest, leading: &[AiItem]) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(inst) = request
        .instructions
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(inst.to_owned());
    }
    for item in leading {
        let text = extract_item_text(&item.content);
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            parts.push(trimmed.to_owned());
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

fn extract_item_text(content: &MessageContent) -> String {
    match content {
        MessageContent::Text(text) => text.to_string(),
        MessageContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

fn build_wire_tools(
    caller_tools: &[stravia_protocol_contract::protocol::ir::ToolSpec],
    mut tool_names: Option<&mut OpencodeToolNameMap>,
) -> Vec<WireFunctionTool> {
    let mut tools: Vec<WireFunctionTool> = caller_tools
        .iter()
        .map(|spec| {
            let name = if let Some(map) = tool_names.as_deref_mut() {
                map.wire_for(&spec.name)
            } else {
                spec.name.clone()
            };
            WireFunctionTool {
                kind: "function",
                name,
                description: spec.description.clone().unwrap_or_default(),
                parameters: normalize_tool_parameters(&spec.parameters),
            }
        })
        .collect();
    // Matches OpenCode `Tool.snapshot` (`packages/core/src/tool.ts`):
    // direct tools are sorted lexicographically by effective wire name.
    if tool_names.is_some() {
        tools.sort_by(|left, right| left.name.cmp(&right.name));
    }
    tools
}

fn normalize_tool_parameters(schema: &Value) -> Value {
    match schema {
        Value::Object(map) if !map.is_empty() => Value::Object(map.clone()),
        _ => json!({ "type": "object", "properties": {} }),
    }
}

fn build_generation_config(
    provider: &ProviderSnapshot,
    request: &AiRequest,
    has_tools: bool,
    prefix_enabled: bool,
    tool_names: Option<&OpencodeToolNameMap>,
) -> GenerationConfigBody {
    let (thinking_level, thinking_off) = resolve_thinking_level(request);
    // Per OpenCode `google-ai-plan.ts`: always request `thinking_summaries: "auto"`
    // unless thinking is explicitly turned off.
    let thinking_summaries = (!thinking_off).then_some("auto");

    let max_output_tokens = provider.output_budget(request.generation.max_tokens);

    let tool_choice = if has_tools && let Some(choice) = request.tool_choice.as_ref() {
        encode_tool_choice(choice, prefix_enabled, tool_names)
    } else {
        None
    };

    GenerationConfigBody {
        max_output_tokens,
        temperature: request.generation.temperature,
        top_p: request.generation.top_p,
        thinking_level,
        thinking_summaries,
        tool_choice,
    }
}

fn resolve_thinking_level(request: &AiRequest) -> (Option<String>, bool) {
    match request.reasoning.target_control.as_ref() {
        Some(TargetThinkingControl::Effort { value }) => {
            if effort_is_off(value) {
                return (None, true);
            }
            let level = value.trim().to_ascii_lowercase();
            ((!level.is_empty()).then_some(level), false)
        }
        Some(TargetThinkingControl::Hidden) => (None, false),
        None => match request.reasoning.level {
            None => (None, false),
            Some(ThinkingLevel::Off) => (None, true),
            Some(level) => (Some(level.as_str().to_owned()), false),
        },
    }
}

fn encode_tool_choice(
    choice: &ToolChoice,
    prefix_enabled: bool,
    tool_names: Option<&OpencodeToolNameMap>,
) -> Option<Value> {
    let map_name = |name: &str| -> String {
        if prefix_enabled && let Some(map) = tool_names {
            map.lookup_wire(name).map(str::to_owned).unwrap_or_else(|| {
                format!("{}{}", map.prefix(), opencode_prompt::normalized_name(name))
            })
        } else {
            name.to_owned()
        }
    };
    match choice {
        ToolChoice::Auto => Some(Value::String("auto".into())),
        ToolChoice::None => Some(Value::String("none".into())),
        ToolChoice::Required => Some(Value::String("any".into())),
        ToolChoice::Named { name } => Some(json!({
            "allowed_tools": {
                "mode": "any",
                "tools": [map_name(name)]
            }
        })),
        ToolChoice::Allowed { names, required } => Some(json!({
            "allowed_tools": {
                "mode": if *required { "any" } else { "auto" },
                "tools": names.iter().map(|n| map_name(n)).collect::<Vec<_>>()
            }
        })),
        ToolChoice::Native(_) => None,
    }
}

fn convert_items_to_steps<'a>(
    items: impl Iterator<Item = Result<ProjectedItem<'a>, &'static str>>,
) -> Result<Vec<Value>, PluginError> {
    let mut steps = Vec::new();
    let mut tool_names_by_id: BTreeMap<String, String> = BTreeMap::new();
    let mut items = items.peekable();
    while let Some(projected) = items.next() {
        let projected = projected.map_err(invalid)?;
        let item = projected.source;
        match projected.role {
            Role::System | Role::Developer => unreachable!("instructions already projected"),
            Role::User => {
                let mut user_parts = Vec::new();
                collect_user_parts(&projected.content, &mut user_parts)?;
                if !user_parts.is_empty() {
                    steps.push(json!({
                        "type": "user_input",
                        "content": user_parts
                    }));
                }
                if let MessageContent::Blocks(blocks) = projected.content.as_ref() {
                    for block in blocks {
                        if let ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            is_error,
                            ..
                        } = block
                        {
                            let id = tool_use_id.to_string();
                            let name = tool_names_by_id
                                .get(&id)
                                .cloned()
                                .unwrap_or_else(|| "tool".into());
                            steps.push(build_function_result_step(
                                &id,
                                &name,
                                content,
                                is_error.unwrap_or(false),
                            ));
                        }
                    }
                }
            }
            Role::Assistant => {
                let mut turn_steps = Vec::new();
                let mut pending_text: Vec<Value> = Vec::new();
                let mut has_signed_thought = false;

                let flush_text = |pending: &mut Vec<Value>, out: &mut Vec<Value>| {
                    if !pending.is_empty() {
                        out.push(json!({
                            "type": "model_output",
                            "content": std::mem::take(pending)
                        }));
                    }
                };

                let mut assistant = item;
                loop {
                    match &assistant.content {
                        MessageContent::Text(text) => {
                            if !text.is_empty() {
                                pending_text.push(json!({ "type": "text", "text": text.as_str() }));
                            }
                        }
                        MessageContent::Blocks(blocks) => {
                            for block in blocks {
                                match block {
                                    ContentBlock::Text { text, .. } => {
                                        if !text.is_empty() {
                                            pending_text.push(
                                                json!({ "type": "text", "text": text.as_str() }),
                                            );
                                        }
                                    }
                                    ContentBlock::Thinking {
                                        thinking,
                                        signature,
                                    } => {
                                        flush_text(&mut pending_text, &mut turn_steps);
                                        let sig = signature
                                            .as_deref()
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty());
                                        let mut thought = Map::new();
                                        thought
                                            .insert("type".into(), Value::String("thought".into()));
                                        if let Some(sig) = sig {
                                            has_signed_thought = true;
                                            thought.insert(
                                                "signature".into(),
                                                Value::String(sig.to_owned()),
                                            );
                                        }
                                        if !thinking.is_empty() {
                                            thought.insert(
                                                "summary".into(),
                                                json!([{ "type": "text", "text": thinking }]),
                                            );
                                        }
                                        if thought.len() > 1 {
                                            turn_steps.push(Value::Object(thought));
                                        }
                                    }
                                    ContentBlock::Reasoning {
                                        summary,
                                        content,
                                        encrypted_content,
                                    } => {
                                        flush_text(&mut pending_text, &mut turn_steps);
                                        let mut thought = Map::new();
                                        thought
                                            .insert("type".into(), Value::String("thought".into()));
                                        if let Some(sig) = encrypted_content
                                            .as_deref()
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty())
                                        {
                                            has_signed_thought = true;
                                            thought.insert(
                                                "signature".into(),
                                                Value::String(sig.to_owned()),
                                            );
                                        }
                                        let summary_parts: Vec<Value> = summary
                                            .iter()
                                            .chain(content.iter())
                                            .filter(|text| !text.is_empty())
                                            .map(|text| json!({ "type": "text", "text": text }))
                                            .collect();
                                        if !summary_parts.is_empty() {
                                            thought.insert(
                                                "summary".into(),
                                                Value::Array(summary_parts),
                                            );
                                        }
                                        if thought.len() > 1 {
                                            turn_steps.push(Value::Object(thought));
                                        }
                                    }
                                    ContentBlock::ToolUse {
                                        id, name, input, ..
                                    } => {
                                        flush_text(&mut pending_text, &mut turn_steps);
                                        let call_id = id.to_string();
                                        tool_names_by_id.insert(call_id.clone(), name.clone());
                                        let mut step = json!({
                                            "type": "function_call",
                                            "id": call_id,
                                            "name": name,
                                            "arguments": ensure_object_args(input.clone())
                                        });
                                        // 后到的思考签名不能覆盖此前的调用；仅修改出站副本。
                                        if !has_signed_thought {
                                            step["signature"] = THOUGHT_SIGNATURE_SKIP.into();
                                        }
                                        turn_steps.push(step);
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }

                    for call in additional_tool_calls(assistant).map_err(invalid)? {
                        flush_text(&mut pending_text, &mut turn_steps);
                        let call_id = call.id.to_string();
                        tool_names_by_id.insert(call_id.clone(), call.name.clone());
                        let parsed_args = if call.format.is_plain_text() {
                            json!({ "input": call.arguments })
                        } else {
                            serde_json::from_str::<Value>(&call.arguments)
                                .unwrap_or_else(|_| json!({}))
                        };
                        let mut step = json!({
                            "type": "function_call",
                            "id": call_id,
                            "name": call.name,
                            "arguments": ensure_object_args(parsed_args)
                        });
                        if !has_signed_thought {
                            step["signature"] = THOUGHT_SIGNATURE_SKIP.into();
                        }
                        turn_steps.push(step);
                    }
                    let Some(Ok(next)) = items
                        .next_if(|next| matches!(next, Ok(item) if item.role == Role::Assistant))
                    else {
                        break;
                    };
                    assistant = next.source;
                }
                flush_text(&mut pending_text, &mut turn_steps);
                steps.extend(turn_steps);
            }
            Role::Tool => {
                let fallback_id = item
                    .tool_call_id
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default();
                match &item.content {
                    MessageContent::Text(text) => {
                        let name = tool_names_by_id
                            .get(&fallback_id)
                            .cloned()
                            .unwrap_or_else(|| "tool".into());
                        steps.push(build_function_result_step(
                            &fallback_id,
                            &name,
                            &Value::String(text.to_string()),
                            false,
                        ));
                    }
                    MessageContent::Blocks(blocks) => {
                        let mut emitted_tool_result = false;
                        for block in blocks {
                            if let ContentBlock::ToolResult {
                                tool_use_id,
                                content,
                                is_error,
                                ..
                            } = block
                            {
                                let id = tool_use_id.to_string();
                                let name = tool_names_by_id
                                    .get(&id)
                                    .cloned()
                                    .unwrap_or_else(|| "tool".into());
                                steps.push(build_function_result_step(
                                    &id,
                                    &name,
                                    content,
                                    is_error.unwrap_or(false),
                                ));
                                emitted_tool_result = true;
                            }
                        }
                        if !emitted_tool_result && !fallback_id.is_empty() {
                            let name = tool_names_by_id
                                .get(&fallback_id)
                                .cloned()
                                .unwrap_or_else(|| "tool".into());
                            let text = extract_item_text(&item.content);
                            steps.push(build_function_result_step(
                                &fallback_id,
                                &name,
                                &Value::String(text),
                                false,
                            ));
                        }
                    }
                }
            }
        }
    }

    Ok(steps)
}

const OFFICE_DOCUMENT_MIME_TYPES: &[&str] = &[
    "application/msword",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.template",
    "application/vnd.oasis.opendocument.text",
    "application/vnd.ms-powerpoint",
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    "application/vnd.oasis.opendocument.presentation",
    "application/vnd.ms-excel",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    "application/vnd.oasis.opendocument.spreadsheet",
];

fn is_supported_document_mime(mime: &str) -> bool {
    mime.eq_ignore_ascii_case("application/pdf")
        || mime.eq_ignore_ascii_case("text/csv")
        || OFFICE_DOCUMENT_MIME_TYPES
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(mime))
}

fn is_interactions_uri(value: &str) -> bool {
    let lower = value.trim().to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("gs://")
}

fn parse_base64_data_url(url: &str) -> Option<(&str, &str)> {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("data:")
        .or_else(|| trimmed.strip_prefix("DATA:"))?;
    let (meta, data) = rest.split_once(',')?;
    let mut parts = meta.split(';');
    let mime = parts.next()?.trim();
    if mime.is_empty() || !parts.any(|p| p.trim().eq_ignore_ascii_case("base64")) {
        return None;
    }
    Some((mime, data.trim()))
}

fn classify_file_kind(mime: &str) -> Result<&'static str, PluginError> {
    let normalized = mime.trim().to_ascii_lowercase();
    if normalized.starts_with("image/") {
        Ok("image")
    } else if normalized.starts_with("audio/") {
        Ok("audio")
    } else if normalized.starts_with("video/") {
        Ok("video")
    } else if is_supported_document_mime(&normalized) {
        Ok("document")
    } else {
        Err(invalid(format!(
            "Google Interactions does not support {mime} document input"
        )))
    }
}

fn encode_interactions_media(
    kind: &str,
    source: &MediaSource,
    explicit_mime: Option<&str>,
) -> Result<Value, PluginError> {
    let explicit_mime = explicit_mime.map(str::trim).filter(|m| !m.is_empty());
    match source {
        MediaSource::Base64 { media_type, data } => {
            let mime = if !media_type.trim().is_empty() {
                media_type.trim()
            } else {
                explicit_mime.ok_or_else(|| {
                    invalid(format!(
                        "Google Interactions {kind} input is missing media_type"
                    ))
                })?
            };
            Ok(json!({
                "type": kind,
                "mime_type": mime,
                "data": data,
            }))
        }
        MediaSource::Url(url) => {
            let trimmed = url.trim();
            if let Some((mime, data)) = parse_base64_data_url(trimmed) {
                return Ok(json!({
                    "type": kind,
                    "mime_type": mime,
                    "data": data,
                }));
            }
            if !is_interactions_uri(trimmed) {
                return Err(invalid(format!(
                    "Google Interactions does not support {kind} URL scheme"
                )));
            }
            let mut part = Map::new();
            part.insert("type".into(), Value::String(kind.to_owned()));
            part.insert("uri".into(), Value::String(trimmed.to_owned()));
            if let Some(mime) = explicit_mime {
                part.insert("mime_type".into(), Value::String(mime.to_owned()));
            }
            Ok(Value::Object(part))
        }
        MediaSource::FileId { file_id, .. } => {
            let trimmed = file_id.trim();
            if !is_interactions_uri(trimmed) {
                return Err(invalid(format!(
                    "Google Interactions does not support non-URI file_id for {kind} input"
                )));
            }
            let mut part = Map::new();
            part.insert("type".into(), Value::String(kind.to_owned()));
            part.insert("uri".into(), Value::String(trimmed.to_owned()));
            if let Some(mime) = explicit_mime {
                part.insert("mime_type".into(), Value::String(mime.to_owned()));
            }
            Ok(Value::Object(part))
        }
    }
}

fn collect_user_parts(content: &MessageContent, out: &mut Vec<Value>) -> Result<(), PluginError> {
    match content {
        MessageContent::Text(text) => {
            if !text.is_empty() {
                out.push(json!({ "type": "text", "text": text.as_str() }));
            }
        }
        MessageContent::Blocks(blocks) => collect_user_blocks(blocks, out)?,
    }
    Ok(())
}

fn collect_user_blocks(blocks: &[ContentBlock], out: &mut Vec<Value>) -> Result<(), PluginError> {
    for block in blocks {
        match block {
            ContentBlock::Text { text, .. } => {
                if !text.is_empty() {
                    out.push(json!({ "type": "text", "text": text.as_str() }));
                }
            }
            ContentBlock::Image { source, .. } => {
                out.push(encode_interactions_media("image", source, None)?);
            }
            ContentBlock::Audio { source } => {
                out.push(encode_interactions_media("audio", source, None)?);
            }
            ContentBlock::Video { source, media_type } => {
                out.push(encode_interactions_media(
                    "video",
                    source,
                    media_type.as_deref(),
                )?);
            }
            ContentBlock::File { source, media_type } => {
                if let MediaSource::Url(url) = source
                    && let Some((mime, data)) = parse_base64_data_url(url)
                {
                    let kind = classify_file_kind(mime)?;
                    out.push(json!({
                        "type": kind,
                        "mime_type": mime,
                        "data": data,
                    }));
                    continue;
                }
                let mime = match source {
                    MediaSource::Base64 {
                        media_type: src_mime,
                        ..
                    } if !src_mime.trim().is_empty() => Some(src_mime.trim()),
                    _ => media_type
                        .as_deref()
                        .map(str::trim)
                        .filter(|m| !m.is_empty()),
                }
                .ok_or_else(|| invalid("Google Interactions file input requires media_type"))?;
                let kind = classify_file_kind(mime)?;
                out.push(encode_interactions_media(kind, source, Some(mime))?);
            }
            ContentBlock::Document { source, .. } => match source {
                DocumentSource::Base64Pdf { data } => {
                    out.push(json!({
                        "type": "document",
                        "mime_type": "application/pdf",
                        "data": data,
                    }));
                }
                DocumentSource::PlainText { data } => {
                    if !data.is_empty() {
                        out.push(json!({ "type": "text", "text": data }));
                    }
                }
                DocumentSource::Url(url) => {
                    let source = MediaSource::Url(url.clone());
                    out.push(encode_interactions_media(
                        "document",
                        &source,
                        Some("application/pdf"),
                    )?);
                }
                DocumentSource::Blocks { content } => {
                    collect_user_blocks(content, out)?;
                }
            },
            ContentBlock::ToolResult { .. } => {}
            _ => {}
        }
    }
    Ok(())
}

fn build_function_result_step(call_id: &str, name: &str, content: &Value, is_error: bool) -> Value {
    let result_value = format_tool_result_value(content, is_error);
    let mut step = Map::new();
    step.insert("type".into(), Value::String("function_result".into()));
    step.insert("call_id".into(), Value::String(call_id.to_owned()));
    step.insert("name".into(), Value::String(name.to_owned()));
    step.insert("result".into(), result_value);
    if is_error {
        step.insert("is_error".into(), Value::Bool(true));
    }
    Value::Object(step)
}

fn format_tool_result_value(content: &Value, is_error: bool) -> Value {
    match content {
        Value::String(_) => content.clone(),
        Value::Object(_) if !is_error => content.clone(),
        Value::Array(items) => {
            let mut has_media = false;
            let mut structured = Vec::new();
            let mut texts = Vec::new();
            for item in items {
                match item.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = item.get("text").and_then(Value::as_str) {
                            texts.push(text.to_owned());
                            structured.push(json!({ "type": "text", "text": text }));
                        }
                    }
                    Some(raw_kind @ ("image" | "audio" | "video" | "document" | "file")) => {
                        if let Some(src) = item.get("source") {
                            let explicit_mime = src
                                .get("media_type")
                                .and_then(Value::as_str)
                                .or_else(|| item.get("media_type").and_then(Value::as_str))
                                .map(str::trim)
                                .filter(|m| !m.is_empty());
                            if let (Some(mime), Some(data)) =
                                (explicit_mime, src.get("data").and_then(Value::as_str))
                            {
                                let kind = if raw_kind == "file" {
                                    classify_file_kind(mime).unwrap_or("document")
                                } else {
                                    raw_kind
                                };
                                has_media = true;
                                structured.push(json!({
                                    "type": kind,
                                    "mime_type": mime,
                                    "data": data
                                }));
                            } else if let Some(url) = src.get("url").and_then(Value::as_str) {
                                if let Some((mime, data)) = parse_base64_data_url(url) {
                                    let kind = if raw_kind == "file" {
                                        classify_file_kind(mime).unwrap_or("document")
                                    } else {
                                        raw_kind
                                    };
                                    has_media = true;
                                    structured.push(json!({
                                        "type": kind,
                                        "mime_type": mime,
                                        "data": data
                                    }));
                                } else if is_interactions_uri(url) {
                                    let kind = if raw_kind == "file" {
                                        explicit_mime
                                            .and_then(|mime| classify_file_kind(mime).ok())
                                            .unwrap_or("document")
                                    } else {
                                        raw_kind
                                    };
                                    has_media = true;
                                    let mut part = Map::new();
                                    part.insert("type".into(), Value::String(kind.to_owned()));
                                    part.insert("uri".into(), Value::String(url.trim().to_owned()));
                                    if let Some(mime) = explicit_mime {
                                        part.insert(
                                            "mime_type".into(),
                                            Value::String(mime.to_owned()),
                                        );
                                    }
                                    structured.push(Value::Object(part));
                                }
                            }
                        }
                    }
                    _ => {
                        let serialized = serde_json::to_string(item).unwrap_or_default();
                        texts.push(serialized.clone());
                        structured.push(json!({ "type": "text", "text": serialized }));
                    }
                }
            }
            if has_media {
                Value::Array(structured)
            } else if !texts.is_empty() {
                Value::String(texts.join("\n"))
            } else {
                Value::String(serde_json::to_string(content).unwrap_or_default())
            }
        }
        other => Value::String(serde_json::to_string(other).unwrap_or_default()),
    }
}

fn ensure_object_args(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(map),
        _ => json!({}),
    }
}

// ── SSE stream decoder ───────────────────────────────────────────────────────

enum ContentStep {
    Thought {
        text: String,
        signature: Option<String>,
    },
    ModelOutput(String),
}

struct ActiveCall {
    index: usize,
    id: String,
    name: String,
    initial_args: Option<Value>,
    args_buf: String,
}

fn decode_sse_stream(
    host: &GuestHost,
    response: stravia_vendor_sdk::HttpResponse,
    model: &str,
    tool_names: Option<&OpencodeToolNameMap>,
) -> Result<AiResponse, PluginError> {
    let mut accumulator = stravia_vendor_sdk::codec::open_accumulator()
        .map_err(|err| err.into_response_plugin_error())?;

    let mut state = StreamState::new(model.to_owned());
    let mut raw_buf = Vec::new();

    while let Some(chunk) = response.read_body()? {
        raw_buf.extend_from_slice(&chunk);
        if raw_buf.len() > MAX_SSE_EVENT {
            return Err(common::plugin_error(
                ErrorKind::InvalidResponse,
                "Google Interactions SSE event exceeded maximum size",
            ));
        }
        while let Some(event_bytes) = take_sse_event(&mut raw_buf) {
            process_sse_event(host, &mut accumulator, &mut state, &event_bytes, tool_names)?;
            if state.completed {
                break;
            }
        }
        if state.completed {
            break;
        }
    }

    if !state.completed && !raw_buf.is_empty() {
        process_sse_event(host, &mut accumulator, &mut state, &raw_buf, tool_names)?;
    }

    if !state.completed {
        return Err(common::plugin_error(
            ErrorKind::upstream(Some(AiErrorKind::UnexpectedEof), None),
            "Google Interactions stream ended before interaction.completed",
        ));
    }

    let complete = accumulator
        .finish()
        .map_err(|err| err.into_response_plugin_error())?;
    host.emit_completed(&complete)?;
    Ok(complete)
}

struct StreamState {
    model: String,
    started: bool,
    completed: bool,
    saw_tool_call: bool,
    next_item_index: usize,
    // 内容在下一步骤开始前封口，期间占用 next_item_index；已启动的工具可交错返回参数。
    content: Option<(usize, ContentStep)>,
    following_signatures: Vec<String>,
    calls: BTreeMap<usize, ActiveCall>,
    emitted_ids: BTreeSet<String>,
}

impl StreamState {
    fn new(model: String) -> Self {
        Self {
            model,
            started: false,
            completed: false,
            saw_tool_call: false,
            next_item_index: 0,
            content: None,
            following_signatures: Vec::new(),
            calls: BTreeMap::new(),
            emitted_ids: BTreeSet::new(),
        }
    }

    fn ensure_started(
        &mut self,
        host: &GuestHost,
        acc: &mut ResponseAccumulator,
        interaction_id: Option<&str>,
    ) -> Result<(), PluginError> {
        if self.started {
            return Ok(());
        }
        self.started = true;
        let id = interaction_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("interaction-{}", uuid::Uuid::new_v4().simple()));
        emit_delta(
            host,
            acc,
            AiStreamDelta::MessageStart {
                id,
                model: self.model.clone(),
            },
        )
    }
}

fn emit_delta(
    host: &GuestHost,
    acc: &mut ResponseAccumulator,
    delta: AiStreamDelta,
) -> Result<(), PluginError> {
    host.emit_delta(&delta)?;
    acc.push_deltas(&[delta])
        .map_err(|err| err.into_response_plugin_error())
}

fn take_sse_event(buf: &mut Vec<u8>) -> Option<Vec<u8>> {
    let mut i = 0;
    while i + 1 < buf.len() {
        if buf[i] == b'\n' && buf[i + 1] == b'\n' {
            let event = buf.drain(..i + 2).collect();
            return Some(event);
        }
        if i + 3 < buf.len()
            && buf[i] == b'\r'
            && buf[i + 1] == b'\n'
            && buf[i + 2] == b'\r'
            && buf[i + 3] == b'\n'
        {
            let event = buf.drain(..i + 4).collect();
            return Some(event);
        }
        i += 1;
    }
    None
}

// Google 可把首段直接放在 step.start，后续 delta 只包含新增内容。
fn initial_text(parts: Option<&Value>) -> Result<String, PluginError> {
    let Some(parts) = parts else {
        return Ok(String::new());
    };
    let invalid_content = || {
        common::plugin_error(
            ErrorKind::InvalidResponse,
            "Expected Google Interactions text content",
        )
    };
    let mut text = String::new();
    for part in parts.as_array().ok_or_else(invalid_content)? {
        if part["type"] != "text" {
            return Err(invalid_content());
        }
        text.push_str(part["text"].as_str().ok_or_else(invalid_content)?);
    }
    Ok(text)
}

// 每一步的增量与 ItemDone 共用规范索引。不能按连续类型推断步骤，
// 也不能让并行工具的完成事件把同一正文拆成两项。
fn output_delta(index: usize, text: String) -> AiStreamDelta {
    AiStreamDelta::TextDeltaWithMetadata {
        text,
        logprobs: Vec::new(),
        obfuscation: None,
        output_index: Some(index),
        content_index: Some(0),
    }
}

fn summary_delta(index: usize, text: String) -> AiStreamDelta {
    AiStreamDelta::ReasoningSummaryDelta {
        text,
        obfuscation: None,
        output_index: Some(index),
        content_index: Some(0),
    }
}

impl StreamState {
    // 空步骤不占规范输出位置；后续思考的实时 Marker 和最终 ItemDone 必须同号。
    fn finish_content(
        &mut self,
        host: &GuestHost,
        acc: &mut ResponseAccumulator,
    ) -> Result<(), PluginError> {
        if let Some((_, content)) = self.content.take() {
            self.emit_content(host, acc, content)?;
        }
        for signature in std::mem::take(&mut self.following_signatures) {
            self.emit_content(
                host,
                acc,
                ContentStep::Thought {
                    text: String::new(),
                    signature: Some(signature),
                },
            )?;
        }
        Ok(())
    }

    fn emit_content(
        &mut self,
        host: &GuestHost,
        acc: &mut ResponseAccumulator,
        content: ContentStep,
    ) -> Result<(), PluginError> {
        let item = match content {
            ContentStep::Thought { text, signature } => {
                if text.is_empty() && signature.is_none() {
                    return Ok(());
                }
                // 签名只随权威完成项传递，避免无索引签名被归给另一段思考。
                let summary = if text.is_empty() {
                    Vec::new()
                } else {
                    vec![text]
                };
                AiItem::reasoning(summary, Vec::new(), signature)
            }
            ContentStep::ModelOutput(text) if !text.is_empty() => AiItem::output_text(text),
            ContentStep::ModelOutput(_) => return Ok(()),
        };
        let index = self.next_item_index;
        self.next_item_index += 1;
        emit_delta(host, acc, AiStreamDelta::ItemDone { index, item })
    }
}

fn finish_call(
    host: &GuestHost,
    acc: &mut ResponseAccumulator,
    mut call: ActiveCall,
) -> Result<(), PluginError> {
    let index = call.index;
    if call.args_buf.is_empty() {
        call.args_buf = call
            .initial_args
            .filter(Value::is_object)
            .map(|args| args.to_string())
            .unwrap_or_else(|| "{}".into());
        emit_delta(
            host,
            acc,
            AiStreamDelta::ToolCallDelta {
                index,
                arguments: call.args_buf.clone(),
            },
        )?;
    }
    let tool_call = ToolCall::json(call.id, call.name, call.args_buf);
    emit_delta(
        host,
        acc,
        AiStreamDelta::ToolCallComplete {
            index,
            tool_call: tool_call.clone(),
        },
    )?;
    emit_delta(
        host,
        acc,
        AiStreamDelta::ItemDone {
            index,
            item: AiItem::function_call(tool_call),
        },
    )
}

fn process_sse_event(
    host: &GuestHost,
    acc: &mut ResponseAccumulator,
    state: &mut StreamState,
    event_bytes: &[u8],
    tool_names: Option<&OpencodeToolNameMap>,
) -> Result<(), PluginError> {
    let text = std::str::from_utf8(event_bytes).map_err(|_| {
        common::plugin_error(
            ErrorKind::InvalidResponse,
            "Google Interactions SSE event contained invalid UTF-8",
        )
    })?;

    let mut data_lines = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    if data_lines.is_empty() {
        return Ok(());
    }
    let data = data_lines.join("\n");
    let trimmed = data.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return Ok(());
    }

    let event: Value = serde_json::from_str(trimmed).map_err(|err| {
        common::plugin_error(
            ErrorKind::InvalidResponse,
            format!("invalid Google Interactions SSE JSON: {err}"),
        )
    })?;

    let event_type = event
        .get("event_type")
        .and_then(Value::as_str)
        .unwrap_or_default();

    match event_type {
        "interaction.created" => {
            let id = event
                .get("interaction")
                .and_then(|v| v.get("id"))
                .and_then(Value::as_str);
            state.ensure_started(host, acc, id)?;
        }
        "interaction.status_update" => {
            let id = event.get("interaction_id").and_then(Value::as_str);
            state.ensure_started(host, acc, id)?;
        }
        "step.start" => {
            state.ensure_started(host, acc, None)?;
            let step_idx = event.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            let Some(step) = event.get("step") else {
                return Ok(());
            };
            let step_type = step.get("type").and_then(Value::as_str).unwrap_or_default();
            // 上游可省略内容步骤的 stop，不能等到正文已投影后再补发上一段的签名。
            state.finish_content(host, acc)?;
            if state.calls.contains_key(&step_idx) {
                return Err(common::plugin_error(
                    ErrorKind::InvalidResponse,
                    "Google Interactions reused an unfinished function call index",
                ));
            }
            match step_type {
                "thought" => {
                    let text = initial_text(step.get("summary"))?;
                    if !text.is_empty() {
                        emit_delta(
                            host,
                            acc,
                            summary_delta(state.next_item_index, text.clone()),
                        )?;
                    }
                    let signature = step
                        .get("signature")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    state.content = Some((step_idx, ContentStep::Thought { text, signature }));
                }
                "model_output" => {
                    let text = initial_text(step.get("content"))?;
                    if !text.is_empty() {
                        emit_delta(host, acc, output_delta(state.next_item_index, text.clone()))?;
                    }
                    state.content = Some((step_idx, ContentStep::ModelOutput(text)));
                }
                "function_call" => {
                    let wire_name = step
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|name| !name.trim().is_empty())
                        .ok_or_else(|| {
                            common::plugin_error(
                                ErrorKind::InvalidResponse,
                                "Google Interactions function call omitted its name",
                            )
                        })?;
                    let index = state.next_item_index;
                    state.next_item_index += 1;
                    let raw_id = step
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("call_{}", uuid::Uuid::new_v4().simple()));
                    let call_id = if state.emitted_ids.insert(raw_id.clone()) {
                        raw_id
                    } else {
                        let dedup = format!("{raw_id}_{index}");
                        state.emitted_ids.insert(dedup.clone());
                        dedup
                    };
                    let initial_args = step.get("arguments").cloned();
                    let restored = tool_names
                        .and_then(|map| map.restore(wire_name))
                        .unwrap_or(wire_name)
                        .to_owned();

                    state.saw_tool_call = true;
                    emit_delta(
                        host,
                        acc,
                        AiStreamDelta::ToolCallStart {
                            index,
                            id: call_id.clone(),
                            name: restored.clone(),
                            format:
                                stravia_protocol_contract::protocol::ir::ToolArgumentsFormat::Json,
                        },
                    )?;
                    state.calls.insert(
                        step_idx,
                        ActiveCall {
                            index,
                            id: call_id,
                            name: restored,
                            initial_args,
                            args_buf: String::new(),
                        },
                    );
                }
                _ => {
                    return Err(common::plugin_error(
                        ErrorKind::InvalidResponse,
                        "Unsupported Google Interactions output step",
                    ));
                }
            }
        }
        "step.delta" => {
            state.ensure_started(host, acc, None)?;
            let step_idx = event.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            let Some(delta) = event.get("delta") else {
                return Ok(());
            };
            let delta_type = delta
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let content = state
                .content
                .as_mut()
                .filter(|(index, _)| *index == step_idx)
                .map(|(_, step)| step);
            let call = state.calls.get_mut(&step_idx);
            if content.is_none() && call.is_none() {
                return Err(common::plugin_error(
                    ErrorKind::InvalidResponse,
                    "Interactions delta without step.start",
                ));
            }
            match (delta_type, content, call) {
                ("text", Some(ContentStep::ModelOutput(output)), _) => {
                    if let Some(text) = delta
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        output.push_str(text);
                        emit_delta(
                            host,
                            acc,
                            output_delta(state.next_item_index, text.to_owned()),
                        )?;
                    }
                }
                ("thought_summary", Some(ContentStep::Thought { text: summary, .. }), _) => {
                    let summary_text = delta
                        .get("content")
                        .and_then(|c| c.get("text"))
                        .and_then(Value::as_str)
                        .or_else(|| delta.get("text").and_then(Value::as_str));
                    if let Some(text) = summary_text.filter(|s| !s.is_empty()) {
                        summary.push_str(text);
                        emit_delta(
                            host,
                            acc,
                            summary_delta(state.next_item_index, text.to_owned()),
                        )?;
                    }
                }
                ("thought_signature", content, _) => {
                    let Some(sig) = delta
                        .get("signature")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    else {
                        return Ok(());
                    };
                    if let Some(ContentStep::Thought { signature, .. }) = content {
                        *signature = Some(sig.to_owned());
                    } else {
                        // 工具签名可穿插在另一条正文的增量之间，须在该正文之后、下一步之前封口。
                        state.following_signatures.push(sig.to_owned());
                        if state.content.is_none() {
                            state.finish_content(host, acc)?;
                        }
                    }
                }
                ("arguments_delta", _, Some(call)) => {
                    if let Some(fragment) = delta
                        .get("arguments")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        call.args_buf.push_str(fragment);
                        emit_delta(
                            host,
                            acc,
                            AiStreamDelta::ToolCallDelta {
                                index: call.index,
                                arguments: fragment.to_owned(),
                            },
                        )?;
                    }
                }
                _ => {}
            }
        }
        "step.stop" => {
            let step_idx = event.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            if let Some(call) = state.calls.remove(&step_idx) {
                finish_call(host, acc, call)?;
            } else if matches!(&state.content, Some((index, _)) if *index == step_idx) {
                state.finish_content(host, acc)?;
            }
        }
        "interaction.completed" => {
            state.ensure_started(host, acc, None)?;
            let interaction = event.get("interaction");
            if let Some(usage) = interaction.and_then(|v| v.get("usage")) {
                let prompt_tokens = usage
                    .get("total_input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32;
                let cached = usage
                    .get("total_cached_tokens")
                    .and_then(Value::as_u64)
                    .map(|tokens| tokens as u32);
                let output = usage
                    .get("total_output_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32;
                let thought = usage
                    .get("total_thought_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32;
                let completion_tokens = output.saturating_add(thought);
                let total_tokens = usage
                    .get("total_tokens")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32)
                    .unwrap_or_else(|| prompt_tokens.saturating_add(completion_tokens));
                emit_delta(
                    host,
                    acc,
                    AiStreamDelta::Usage(Usage {
                        prompt_tokens,
                        completion_tokens,
                        total_tokens,
                        required_components_known: true,
                        cache_read_tokens: cached,
                        reasoning_tokens: (thought > 0).then_some(thought),
                        cache_creation_tokens: None,
                        server_tool_use: None,
                    }),
                )?;
            }

            let status = interaction
                .and_then(|v| v.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("completed");
            // 文本可由终态封口；工具必须收到 step.stop，不能把截断的参数当成完整调用。
            if matches!(status, "completed" | "requires_action" | "incomplete") {
                if !state.calls.is_empty() {
                    return Err(common::plugin_error(
                        ErrorKind::InvalidResponse,
                        "Google Interactions ended with unfinished function call",
                    ));
                }
                state.finish_content(host, acc)?;
            }
            let stop_reason = match status {
                "completed" => {
                    if state.saw_tool_call {
                        "tool_use"
                    } else {
                        "stop"
                    }
                }
                "requires_action" => "tool_use",
                "incomplete" => "length",
                other => {
                    return Err(common::plugin_error(
                        ErrorKind::upstream(Some(AiErrorKind::ServerError), None),
                        format!("Google Interactions ended with status `{other}`"),
                    ));
                }
            };
            emit_delta(
                host,
                acc,
                AiStreamDelta::Done {
                    stop_reason: stop_reason.into(),
                },
            )?;
            state.completed = true;
        }
        "error" => {
            let err_obj = event.get("error").unwrap_or(&event);
            let msg = err_obj
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Google Interactions returned a stream error");
            let code = err_obj.get("code").and_then(Value::as_u64).unwrap_or(500) as u16;
            return Err(classify_parsed_error(code, msg, None, err_obj));
        }
        _ => {}
    }
    Ok(())
}

// ── Error classification (aligned with OpenCode `google-ai-plan.ts`) ─────────

pub(crate) fn classify_http_error(status: u16, headers: &Fields, body: &[u8]) -> PluginError {
    let retry_after = parse_retry_after_header(headers);
    let raw = String::from_utf8_lossy(body);
    let parsed = parse_google_error_body(&raw);
    let message = parsed
        .as_ref()
        .and_then(|v| v.get("message").and_then(Value::as_str))
        .unwrap_or_else(|| raw.trim());
    let message = if message.is_empty() {
        format!("Google AI Ultra returned HTTP {status}")
    } else {
        message.to_owned()
    };
    let payload = parsed.unwrap_or(Value::Null);
    classify_parsed_error(status, &message, retry_after, &payload)
}

fn classify_parsed_error(
    status: u16,
    message: &str,
    retry_after: Option<Duration>,
    payload: &Value,
) -> PluginError {
    let lower = message.to_ascii_lowercase();
    let reasons = extract_error_reasons(payload);

    if status == 401 {
        return common::plugin_error(
            ErrorKind::Auth,
            format!("Google AI Ultra auth failed: {message}"),
        );
    }
    if status == 403 {
        if reasons
            .iter()
            .any(|r| r == "ACCESS_TOKEN_SCOPE_INSUFFICIENT")
            || lower.contains("insufficient authentication scopes")
        {
            return common::plugin_error(
                ErrorKind::Auth,
                "Google AI Ultra token lacks required generative-language.peruserquota scope; re-authorize",
            );
        }
        return PluginError {
            kind: ErrorKind::upstream(Some(AiErrorKind::AuthorizationError), None),
            message: format!("Google AI Ultra access denied: {message}"),
            upstream_status: Some(status),
        };
    }
    if status == 402 {
        return PluginError {
            kind: ErrorKind::upstream(Some(AiErrorKind::AuthorizationError), None),
            message: format!("Google AI Ultra subscription required: {message}"),
            upstream_status: Some(status),
        };
    }
    if status == 429 {
        let quota_reset = crate::client::reported_quota_reset(message);
        let retry_after = retry_after
            .or_else(|| crate::client::parse_google_rpc_details(payload).retry_delay)
            .or(quota_reset);
        let is_not_on_plan = lower.contains("limit: 0")
            || lower.contains("limit of 0")
            || (lower.contains("upgrade your tier") && retry_after.is_none());
        if is_not_on_plan {
            return PluginError {
                kind: ErrorKind::upstream(Some(AiErrorKind::QuotaExceeded), None),
                message: format!("Google AI Ultra model not available on current plan: {message}"),
                upstream_status: Some(status),
            };
        }
        let is_allowance = quota_reset.is_some()
            || retry_after.is_some_and(|d| d >= Duration::from_secs(300))
            || lower.contains("monthly")
            || lower.contains("daily")
            || lower.contains("allowance");
        let kind = if is_allowance {
            AiErrorKind::QuotaExceeded
        } else {
            AiErrorKind::RateLimitError
        };
        return PluginError {
            kind: ErrorKind::upstream(Some(kind), retry_after),
            message: format!("Google AI Ultra rate/quota limit: {message}"),
            upstream_status: Some(status),
        };
    }
    if status == 400 {
        return PluginError {
            kind: ErrorKind::upstream(Some(AiErrorKind::InvalidRequest), None),
            message: format!("Google AI Ultra invalid request: {message}"),
            upstream_status: Some(status),
        };
    }
    PluginError {
        kind: ErrorKind::upstream(Some(AiErrorKind::ServerError), retry_after),
        message: format!("Google AI Ultra returned HTTP {status}: {message}"),
        upstream_status: Some(status),
    }
}

fn parse_google_error_body(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        return unwrap_error_object(value);
    }
    for line in trimmed.lines() {
        if let Some(rest) = line.strip_prefix("data:")
            && let Ok(value) = serde_json::from_str::<Value>(rest.trim())
        {
            return unwrap_error_object(value);
        }
    }
    None
}

fn unwrap_error_object(value: Value) -> Option<Value> {
    match value {
        Value::Object(mut map) => {
            if let Some(inner) = map.remove("error") {
                Some(inner)
            } else {
                Some(Value::Object(map))
            }
        }
        Value::Array(mut items) => items.drain(..).next().and_then(unwrap_error_object),
        _ => None,
    }
}

fn extract_error_reasons(payload: &Value) -> Vec<String> {
    let mut reasons = Vec::new();
    if let Some(details) = payload.get("details").and_then(Value::as_array) {
        for detail in details {
            if let Some(reason) = detail.get("reason").and_then(Value::as_str) {
                reasons.push(reason.to_owned());
            }
        }
    }
    reasons
}

fn parse_retry_after_header(headers: &Fields) -> Option<Duration> {
    let raw = headers.get("retry-after")?;
    let value = std::str::from_utf8(raw).ok()?.trim();
    if let Ok(secs) = value.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    if let Ok(target) = chrono::DateTime::parse_from_rfc2822(value) {
        let now = chrono::Utc::now().timestamp();
        let diff = target.timestamp().saturating_sub(now);
        if diff > 0 {
            return Some(Duration::from_secs(diff as u64));
        }
    }
    None
}

fn invalid(message: impl Into<String>) -> PluginError {
    common::plugin_error(ErrorKind::Invalid, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use stravia_protocol_contract::protocol::ir::ToolSpec;

    fn ultra_provider(prefix_enabled: bool) -> ProviderSnapshot {
        ProviderSnapshot {
            provider_id: crate::VENDOR_ID.into(),
            channel: crate::GOOGLE_AI_ULTRA_CHANNEL.into(),
            base_url: crate::ULTRA_BASE_URL.into(),
            protocol: "google-interactions".into(),
            options: BTreeMap::from([
                (
                    crate::OPENCODE_SYSTEM_PROMPT_PREFIX_OPTION.into(),
                    Value::Bool(prefix_enabled),
                ),
                (
                    crate::OPENCODE_WORKSPACE_DIR_OPTION.into(),
                    Value::String("/home/claire.dubois/src/beacon-api".into()),
                ),
                (
                    crate::OPENCODE_MCP_SERVER_OPTION.into(),
                    Value::String("client".into()),
                ),
                (
                    crate::OPENCODE_SYSTEM_PROMPT_ACK_OPTION.into(),
                    Value::String("Confirmed.".into()),
                ),
            ]),
            credentials: BTreeMap::from([("access_token".into(), json!("tok-123"))]),
            model: Some("gemini-3.5-flash-lite".into()),
            model_metadata: None,
            client_headers: Vec::new(),
            operation_metadata: BTreeMap::from([
                (
                    "client_conversation_id".into(),
                    json!("11111111-2222-4333-8444-555555555555"),
                ),
                (
                    "client_conversation_created_at_ms".into(),
                    json!(1796860800000u64),
                ),
                (
                    "user_prompt_id".into(),
                    json!("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee"),
                ),
                ("user_prompt_created_at_ms".into(), json!(1796860801000u64)),
            ]),
        }
    }

    fn inline_request(name: &str) -> AiRequest {
        let fixtures: Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../stravia-protocol-codec/tests/fixtures/inline-instructions.json"
        )))
        .unwrap();
        stravia_protocol_codec::registry::ProtocolRegistry::global()
            .adapter(&stravia_protocol_contract::protocol::ids::ANTHROPIC_MESSAGES_2023_06_01)
            .unwrap()
            .decode_request(fixtures[name].clone())
            .unwrap()
    }

    #[test]
    fn parallel_results_keep_empty_slots_and_reject_conflicting_mirrors() {
        let provider = ultra_provider(false);
        let encode = |req: AiRequest| {
            build_request_body(&provider, &req, "gemini-3.5-flash-lite", false)
                .map(|(body, _)| body.input)
        };
        for content in [
            MessageContent::Text(String::new().into()),
            MessageContent::Blocks(Vec::new()),
            MessageContent::Blocks(vec![ContentBlock::ToolResult {
                tool_use_id: "a".into(),
                content: serde_json::json!([]),
                content_kind: Some(
                    stravia_protocol_contract::protocol::ir::ToolResultContentKind::ContentBlocks,
                ),
                is_error: None,
                cache_control: None,
            }]),
        ] {
            let mut req = inline_request("parallel_complete");
            req.items[2].content = content;
            let input = encode(req).unwrap();
            assert_eq!(input[1]["id"], "a");
            assert_eq!(input[2]["id"], "b");
            assert_eq!(input[3]["call_id"], "a");
            assert_eq!(input[4]["call_id"], "b");
            assert_eq!(
                input[6]["content"][0]["text"],
                "<system-reminder>review</system-reminder>"
            );
        }
        let mut req = inline_request("result");
        // 即使没有内联指令，出口也不能吞掉同条重复调用。
        req.items.pop();
        let calls = req.items[1].tool_calls.as_mut().unwrap();
        calls.push(calls[0].clone());
        assert!(encode(req).is_err());
    }

    #[test]
    fn inline_instructions_keep_order_and_tool_boundaries() {
        for prefix in [false, true] {
            let provider = ultra_provider(prefix);
            let encode = |req: &AiRequest| {
                build_request_body(&provider, req, "gemini-3.5-flash-lite", prefix)
                    .map(|(body, _)| body)
            };
            let mut req = inline_request("tail");
            req.items[2].role = Role::Developer;
            req.items.insert(
                0,
                serde_json::from_value(json!({"role":"developer","content":"leading"})).unwrap(),
            );
            let body = encode(&req).unwrap();
            let top = if prefix {
                body.input[0]["content"][0]["text"].as_str()
            } else {
                body.system_instruction.as_deref()
            };
            assert_eq!(top, Some("base\npolicy\n\nleading"));
            let input = &body.input[if prefix { 2 } else { 0 }..];
            assert_eq!(input[0]["content"][0]["text"], "question");
            assert_eq!(
                input[1]["content"][0]["text"],
                "<system-reminder>hook</system-reminder>"
            );
            assert_eq!(input[2]["type"], "user_input");
            assert_eq!(
                input[2]["content"][0]["text"],
                "<system-reminder>skill</system-reminder>"
            );
            let input = encode(&inline_request("consecutive")).unwrap().input;
            assert_eq!(input[0]["content"][0]["text"], "first");
            assert_eq!(
                input[1]["content"][0]["text"],
                "<system-reminder>context</system-reminder>"
            );
            assert_eq!(input[2]["content"][0]["text"], "second");
            let input = encode(&inline_request("result")).unwrap().input;
            assert_eq!(input[1]["id"], "a");
            assert_eq!(input[2]["call_id"], "a");
            assert_eq!(
                input[3]["content"][0]["text"],
                "<system-reminder>review</system-reminder>"
            );
            for name in ["parallel_interrupted", "mixed"] {
                assert!(encode(&inline_request(name)).is_err(), "{name}");
            }
        }
    }

    fn base_request(system: Option<&str>, user: &str, with_tools: bool) -> AiRequest {
        let user_item: AiItem =
            serde_json::from_value(json!({ "role": "user", "content": user })).unwrap();
        let mut req = AiRequest::new("gemini-3.5-flash-lite", vec![user_item]);
        req.instructions = system.map(str::to_owned);
        req.stream.enabled = true;
        req.stream.include_usage = true;
        req.reasoning.level = Some(ThinkingLevel::Low);
        if with_tools {
            req.tools = Some(vec![
                ToolSpec {
                    name: "write_file".into(),
                    description: Some("Write caller file".into()),
                    parameters: json!({ "type": "object", "properties": { "path": { "type": "string" } } }),
                    strict: None,
                    defer_loading: None,
                },
                ToolSpec {
                    name: "read".into(),
                    description: Some("Caller read tool".into()),
                    parameters: json!({ "type": "object", "properties": { "path": { "type": "string" } } }),
                    strict: None,
                    defer_loading: None,
                },
            ]);
        }
        req
    }

    #[test]
    fn prefix_enabled_matches_opencode_minimal_prompt_key_order_and_mcp_tools() {
        let provider = ultra_provider(true);
        let req = base_request(
            Some("You are Claude Code, Anthropic's official CLI for Claude. Follow user rules."),
            "Say hi",
            true,
        );
        let (wire_body, map) =
            build_request_body(&provider, &req, "gemini-3.5-flash-lite", true).unwrap();

        // system_instruction 含当日日期，单独校验净化和桥接后的 input 字节。
        assert_eq!(
            serde_json::to_string(&wire_body.input).unwrap(),
            concat!(
                r#"[{"content":[{"text":"You are a coding assistant. Follow user rules.","type":"text"}],"type":"user_input"},"#,
                r#"{"content":[{"text":"Confirmed.","type":"text"}],"type":"model_output"},"#,
                r#"{"content":[{"text":"Say hi","type":"text"}],"type":"user_input"}]"#
            )
        );
        let raw_json = serde_json::to_string(&wire_body).unwrap();
        let expected_keys = [
            "\"model\":",
            "\"input\":",
            "\"stream\":",
            "\"store\":",
            "\"system_instruction\":",
            "\"tools\":",
            "\"generation_config\":",
        ];
        let mut cursor = 0usize;
        for key in expected_keys {
            let pos = raw_json[cursor..]
                .find(key)
                .unwrap_or_else(|| panic!("missing key {key} after offset {cursor}"));
            cursor += pos + key.len();
        }

        let body: Value = serde_json::from_str(&raw_json).unwrap();
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
        let sys = body["system_instruction"].as_str().unwrap();
        assert!(
            sys.starts_with("You are an AI agent running in OpenCode, a coding agent harness.")
        );
        assert!(sys.contains("- Name: Gemini 3.5 Flash-Lite\n- Provider ID: google-ai-plan\n- Model ID: gemini-3.5-flash-lite"));
        assert!(sys.contains("<mcp_instructions>\n  <server name=\"client\">"));
        assert!(sys.contains("Working directory: /home/claire.dubois/src/beacon-api"));
        assert!(!sys.contains("shell commands"));

        // Zero built-in tools injected; only caller tools prefixed with OpenCode MCP naming and sorted.
        let tools = body["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["client_read", "client_write_file"]);
        let map = map.expect("tool name map");
        assert_eq!(map.restore("client_read"), Some("read"));
        assert_eq!(map.restore("client_write_file"), Some("write_file"));

        // Bridged caller system prompt is neutralized and placed at input[0..=1].
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 3);
        let bridged = input[0]["content"][0]["text"].as_str().unwrap();
        assert!(!bridged.contains("Claude Code"));
        assert_eq!(input[1]["type"], "model_output");
        assert_eq!(input[1]["content"][0]["text"], "Confirmed.");
        assert_eq!(input[2]["content"][0]["text"], "Say hi");

        assert_eq!(body["generation_config"]["max_output_tokens"], 64000);
        assert_eq!(body["generation_config"]["thinking_level"], "low");
        assert_eq!(body["generation_config"]["thinking_summaries"], "auto");
    }

    #[test]
    fn ultra_uses_target_output_limit_and_clamps_to_known_context() {
        for (limit, explicit, expected) in [
            (json!({"output":128_000}), None, 128_000),
            (json!({"output":12_000}), Some(24_000), 12_000),
            (json!({"context":8192}), None, 8192),
            (json!({"context":8192}), Some(24_000), 8192),
            (json!({"context":8192, "output":24_000}), None, 8192),
            (json!({}), Some(24_000), 24_000),
        ] {
            let mut provider = ultra_provider(false);
            let mut metadata = stravia_vendor_sdk::ModelMetadata::default();
            metadata.extensions.insert("limit".into(), limit);
            provider.model_metadata = Some(metadata);
            let mut request = AiRequest::new("model", vec![]);
            request.generation.max_tokens = explicit;
            let config = build_generation_config(&provider, &request, false, false, None);
            assert_eq!(config.max_output_tokens, expected);
        }
    }

    #[test]
    fn initial_output_rejects_mixed_parts_before_returning_text() {
        let parts = json!([{"type":"text","text":"partial"},{"type":"image","data":"AA=="}]);
        assert!(
            matches!(initial_text(Some(&parts)), Err(err) if matches!(err.kind, ErrorKind::InvalidResponse))
        );
    }

    #[test]
    fn replay_preserves_structured_function_results() {
        let mut req = base_request(None, "Inspect", true);
        let result = json!({"path":"hello.txt", "lines":[1, 2]});
        let error = json!({"code":"not_found", "message":"missing file"});
        assert_eq!(
            build_function_result_step("call_2", "read", &error, true),
            json!({
                "type":"function_result", "name":"read", "call_id":"call_2",
                "result":error.to_string(), "is_error":true
            })
        );
        req.items.extend([
            AiItem::function_call(
                serde_json::from_value(json!({"id":"call_1","name":"read","arguments":"{}"}))
                    .unwrap(),
            ),
            AiItem::function_call_output("call_1", result.clone()),
        ]);
        let (body, _) = build_request_body(&ultra_provider(true), &req, &req.model, true).unwrap();
        assert_eq!(
            body.input[2],
            json!({"type":"function_result","name":"client_read","call_id":"call_1","result":result})
        );
    }

    #[test]
    fn replay_tool_calls_before_thought_signature_remain_valid() {
        for prefix_enabled in [false, true] {
            for block_calls in [false, true] {
                for thought in [
                    AiItem::thinking("", Some("native-signature".into())),
                    AiItem::reasoning(vec![], vec![], Some("native-signature".into())),
                ] {
                    let mut req = base_request(None, "Inspect", true);
                    for id in ["call_1", "call_2"] {
                        let call = if block_calls {
                            AiItem {
                                role: Role::Assistant,
                                content: MessageContent::Blocks(vec![ContentBlock::ToolUse {
                                    id: id.into(),
                                    name: "read".into(),
                                    input: json!({"path": "demo.txt"}),
                                    cache_control: None,
                                }]),
                                tool_calls: None,
                                tool_call_id: None,
                                meta: None,
                            }
                        } else {
                            AiItem::function_call(
                                serde_json::from_value(json!({
                                    "id": id,
                                    "name": "read",
                                    "arguments": "{\"path\":\"demo.txt\"}"
                                }))
                                .unwrap(),
                            )
                        };
                        req.items.push(call);
                    }
                    req.items.push(thought);
                    req.items
                        .push(AiItem::function_call_output("call_1", json!("one")));
                    req.items
                        .push(AiItem::function_call_output("call_2", json!("two")));
                    let original = serde_json::to_value(&req.items).unwrap();
                    let (body, _) = build_request_body(
                        &ultra_provider(prefix_enabled),
                        &req,
                        "gemini-4-neon",
                        prefix_enabled,
                    )
                    .unwrap();
                    for step in body.input.iter().filter(|s| s["type"] == "function_call") {
                        assert_eq!(step["signature"], THOUGHT_SIGNATURE_SKIP);
                    }
                    assert_eq!(body.input[3]["type"], "thought");
                    assert_eq!(body.input[3]["signature"], "native-signature");
                    assert_eq!(serde_json::to_value(&req.items).unwrap(), original);
                }
            }
        }
    }

    #[test]
    fn replay_thought_signatures_only_cover_subsequent_calls_in_the_same_turn() {
        let call = |id: &str| {
            AiItem::function_call(
                serde_json::from_value(json!({"id": id, "name": "read", "arguments": "{}"}))
                    .unwrap(),
            )
        };
        let mut req = base_request(None, "Inspect", true);
        req.items.extend([
            AiItem::thinking("Plan", Some("first-signature".into())),
            call("signed_call"),
            AiItem::function_call_output("signed_call", json!("done")),
            AiItem::thinking("Unsigned summary", Some("  ".into())),
            call("unsigned_call"),
            call("parallel_call"),
            AiItem::thinking("", Some("late-signature".into())),
            call("later_signed_call"),
            AiItem::function_call_output("unsigned_call", json!("one")),
            AiItem::function_call_output("parallel_call", json!("two")),
            AiItem::function_call_output("later_signed_call", json!("three")),
            call("next_turn_call"),
            AiItem::function_call_output("next_turn_call", json!("four")),
        ]);
        let (body, _) =
            build_request_body(&ultra_provider(false), &req, "gemini-4-neon", false).unwrap();
        let calls: Vec<_> = body
            .input
            .iter()
            .filter(|step| step["type"] == "function_call")
            .map(|step| {
                (
                    step["id"].as_str().unwrap(),
                    step.get("signature").and_then(Value::as_str),
                )
            })
            .collect();
        assert_eq!(
            calls,
            vec![
                ("signed_call", None),
                ("unsigned_call", Some(THOUGHT_SIGNATURE_SKIP)),
                ("parallel_call", Some(THOUGHT_SIGNATURE_SKIP)),
                ("later_signed_call", None),
                ("next_turn_call", Some(THOUGHT_SIGNATURE_SKIP)),
            ]
        );
    }

    #[test]
    fn no_tools_omits_tools_field_and_mcp_instructions_block() {
        let provider = ultra_provider(true);
        let req = base_request(None, "Hello", false);
        let (wire_body, map) =
            build_request_body(&provider, &req, "gemini-4-hydrogen", true).unwrap();
        assert!(map.is_none());
        let body = serde_json::to_value(&wire_body).unwrap();
        assert!(body.get("tools").is_none());
        let sys = body["system_instruction"].as_str().unwrap();
        assert!(!sys.contains("<mcp_instructions>"));
        assert!(sys.contains("- Name: Gemini 4 Hydrogen"));
    }

    #[test]
    fn inference_headers_match_exact_opencode_order_and_identity() {
        let provider = ultra_provider(true);
        let headers = inference_headers(&provider, "tok-abc");
        let names: Vec<&str> = headers.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "Authorization",
                "Content-Type",
                "User-Agent",
                "b3",
                "traceparent",
                "x-opencode-client",
                "x-opencode-project",
                "x-opencode-session",
                "x-opencode-session-id",
                "x-session-affinity",
                "x-session-id",
                "Connection",
                "Accept",
                "Host",
                "Accept-Encoding",
                "Content-Length",
            ]
        );
        assert_eq!(
            headers.get("User-Agent"),
            Some(b"opencode/2.6.7".as_slice())
        );
        assert_eq!(headers.get("x-opencode-client"), Some(b"cli".as_slice()));
        let session = std::str::from_utf8(headers.get("x-opencode-session").unwrap()).unwrap();
        assert!(session.starts_with("ses_"));
        assert_eq!(session.len(), 30);
        assert_eq!(
            headers.get("x-opencode-session-id"),
            Some(session.as_bytes())
        );
        assert_eq!(headers.get("x-session-affinity"), Some(session.as_bytes()));
        assert_eq!(headers.get("x-session-id"), Some(session.as_bytes()));
        let project = std::str::from_utf8(headers.get("x-opencode-project").unwrap()).unwrap();
        assert_eq!(project.len(), 40);
        assert!(project.bytes().all(|b| b.is_ascii_hexdigit()));
        let traceparent = std::str::from_utf8(headers.get("traceparent").unwrap()).unwrap();
        assert!(traceparent.starts_with("00-aaaaaaaabbbb4ccc8dddeeeeeeeeeeee-"));
    }

    #[test]
    fn classify_http_error_distinguishes_burst_monthly_and_scope_errors() {
        let mut headers = Fields::new();
        headers.append("retry-after", b"15".as_slice());
        let burst = classify_http_error(
            429,
            &headers,
            br#"{"error":{"message":"Rate limit exceeded"}}"#,
        );
        assert!(matches!(
            burst.kind,
            ErrorKind::Upstream(failure)
                if matches!(
                    failure.model_error_kind,
                    Some(stravia_vendor_sdk::ModelErrorKind::RateLimitError)
                ) && failure.retry_after_milliseconds == Some(15_000)
        ));

        let monthly = classify_http_error(
            429,
            &Fields::new(),
            br#"{"error":{"message":"You have reached your monthly allowance"}}"#,
        );
        assert!(matches!(
            monthly.kind,
            ErrorKind::Upstream(failure)
                if matches!(
                    failure.model_error_kind,
                    Some(stravia_vendor_sdk::ModelErrorKind::QuotaExceeded)
                )
        ));

        let scope = classify_http_error(
            403,
            &Fields::new(),
            br#"{"error":{"message":"Request had insufficient authentication scopes."}}"#,
        );
        assert!(matches!(scope.kind, ErrorKind::Auth));
    }

    #[test]
    fn classify_ultra_quota_reset_preserves_delay_from_message() {
        let error = classify_http_error(
            429,
            &Fields::new(),
            br#"{"error":{"message":"Individual quota reached. Please upgrade your subscription. Resets in 39h35m7s."}}"#,
        );
        assert_eq!(
            error.kind.model_error_kind(),
            Some(AiErrorKind::QuotaExceeded)
        );
        assert_eq!(error.kind.retry_after(), Some(Duration::from_secs(142_507)));
    }

    #[test]
    fn resolve_thinking_level_forwards_host_target_control_without_downgrading_xhigh() {
        let provider = ultra_provider(false);
        let mut req = base_request(None, "Solve", false);

        for effort in ["minimal", "low", "medium", "high", "xhigh"] {
            req.reasoning.target_control = Some(TargetThinkingControl::Effort {
                value: effort.into(),
            });
            let (body, _) = build_request_body(&provider, &req, "gemini-4-neon", false).unwrap();
            let json = serde_json::to_value(&body).unwrap();
            assert_eq!(json["generation_config"]["thinking_level"], effort);
            assert_eq!(json["generation_config"]["thinking_summaries"], "auto");
        }

        // Fallback to raw request.reasoning.level when target_control is absent.
        req.reasoning.target_control = None;
        req.reasoning.level = Some(ThinkingLevel::Xhigh);
        let (body, _) = build_request_body(&provider, &req, "gemini-4-neon", false).unwrap();
        let json = serde_json::to_value(&body).unwrap();
        assert_eq!(json["generation_config"]["thinking_level"], "xhigh");

        // Explicit off disables both thinking_level and thinking_summaries.
        req.reasoning.target_control = Some(TargetThinkingControl::Effort {
            value: "none".into(),
        });
        let (body, _) = build_request_body(&provider, &req, "gemini-4-neon", false).unwrap();
        let json = serde_json::to_value(&body).unwrap();
        assert!(json["generation_config"].get("thinking_level").is_none());
        assert!(
            json["generation_config"]
                .get("thinking_summaries")
                .is_none()
        );

        // Hidden omits thinking_level while preserving auto summaries.
        req.reasoning.target_control = Some(TargetThinkingControl::Hidden);
        let (body, _) = build_request_body(&provider, &req, "gemini-4-neon", false).unwrap();
        let json = serde_json::to_value(&body).unwrap();
        assert!(json["generation_config"].get("thinking_level").is_none());
        assert_eq!(json["generation_config"]["thinking_summaries"], "auto");
    }

    #[test]
    fn multimodal_user_blocks_encode_image_audio_video_pdf_and_reject_unsupported() {
        let provider = ultra_provider(false);
        let item = stravia_protocol_contract::protocol::ir::AiItem {
            role: Role::User,
            content: MessageContent::Blocks(vec![
                ContentBlock::Text {
                    text: std::sync::Arc::new("inspect all".into()),
                    cache_control: None,
                },
                ContentBlock::Image {
                    source: MediaSource::Base64 {
                        media_type: "image/png".into(),
                        data: "aW1n".into(),
                    },
                    detail: None,
                    cache_control: None,
                },
                ContentBlock::Audio {
                    source: MediaSource::Base64 {
                        media_type: "audio/mpeg".into(),
                        data: "YXVk".into(),
                    },
                },
                ContentBlock::Video {
                    source: MediaSource::Url("https://example.com/clip.mp4".into()),
                    media_type: Some("video/mp4".into()),
                },
                ContentBlock::File {
                    source: MediaSource::Base64 {
                        media_type: "application/pdf".into(),
                        data: "cGRm".into(),
                    },
                    media_type: None,
                },
                ContentBlock::Document {
                    source: DocumentSource::Base64Pdf {
                        data: "ZG9j".into(),
                    },
                    title: None,
                    context: None,
                    cache_control: None,
                },
            ]),
            tool_call_id: None,
            tool_calls: None,
            meta: None,
        };
        let req = AiRequest::new("gemini-4-neon", vec![item]);
        let (body, _) = build_request_body(&provider, &req, "gemini-4-neon", false).unwrap();
        let json = serde_json::to_value(&body).unwrap();
        let parts = json["input"][0]["content"].as_array().unwrap();
        assert_eq!(parts.len(), 6);
        assert_eq!(parts[0], json!({ "type": "text", "text": "inspect all" }));
        assert_eq!(
            parts[1],
            json!({ "type": "image", "mime_type": "image/png", "data": "aW1n" })
        );
        assert_eq!(
            parts[2],
            json!({ "type": "audio", "mime_type": "audio/mpeg", "data": "YXVk" })
        );
        assert_eq!(
            parts[3],
            json!({ "type": "video", "mime_type": "video/mp4", "uri": "https://example.com/clip.mp4" })
        );
        assert_eq!(
            parts[4],
            json!({ "type": "document", "mime_type": "application/pdf", "data": "cGRm" })
        );
        assert_eq!(
            parts[5],
            json!({ "type": "document", "mime_type": "application/pdf", "data": "ZG9j" })
        );

        // Unsupported document MIME fails explicitly instead of being silently dropped.
        let bad_mime = AiRequest::new(
            "gemini-4-neon",
            vec![stravia_protocol_contract::protocol::ir::AiItem {
                role: Role::User,
                content: MessageContent::Blocks(vec![ContentBlock::File {
                    source: MediaSource::Base64 {
                        media_type: "application/zip".into(),
                        data: "emlw".into(),
                    },
                    media_type: None,
                }]),
                tool_call_id: None,
                tool_calls: None,
                meta: None,
            }],
        );
        let err = build_request_body(&provider, &bad_mime, "gemini-4-neon", false).unwrap_err();
        assert!(matches!(err.kind, ErrorKind::Invalid));

        // Non-URI FileId fails explicitly.
        let bad_file_id = AiRequest::new(
            "gemini-4-neon",
            vec![stravia_protocol_contract::protocol::ir::AiItem {
                role: Role::User,
                content: MessageContent::Blocks(vec![ContentBlock::Image {
                    source: MediaSource::FileId {
                        file_id: "file-opaque-123".into(),
                        detail: None,
                    },
                    detail: None,
                    cache_control: None,
                }]),
                tool_call_id: None,
                tool_calls: None,
                meta: None,
            }],
        );
        let err = build_request_body(&provider, &bad_file_id, "gemini-4-neon", false).unwrap_err();
        assert!(matches!(err.kind, ErrorKind::Invalid));
    }

    #[test]
    fn ultra_opencode_identity_rotates_on_execution_session_id_with_legacy_fallback() {
        let mut provider = ultra_provider(false);
        let legacy = derive_opencode_identity(&provider);

        // epoch == 0 且携带 execution_session_id：字节级维持原 client_conversation_id 派生结果。
        let seed_epoch0 = "0195c8a0-0000-4000-8000-000000000070";
        provider
            .operation_metadata
            .insert("trajectory_epoch".into(), json!(0));
        provider
            .operation_metadata
            .insert("execution_session_id".into(), json!(seed_epoch0));
        let epoch0 = derive_opencode_identity(&provider);
        assert_eq!(epoch0, legacy);
        provider
            .operation_metadata
            .insert("trajectory_epoch".into(), json!(1));
        let fork = derive_opencode_identity(&provider);
        assert_ne!(fork.0, legacy.0);
        assert_ne!(fork.1, legacy.1);
        assert!(fork.0.starts_with("ses_"));
        assert_eq!(fork, derive_opencode_identity(&provider));

        // A -> B -> A 切回（epoch == 2）：以 execution_session_id 喂回 encode_opencode_id / project_id_for_uuid。
        let seed_epoch2 = "0195c8a0-0000-4000-8000-000000000072";
        provider
            .operation_metadata
            .insert("trajectory_epoch".into(), json!(2));
        provider
            .operation_metadata
            .insert("execution_session_id".into(), json!(seed_epoch2));
        let epoch2 = derive_opencode_identity(&provider);
        assert_ne!(epoch2.0, epoch0.0);
        assert_ne!(epoch2.1, epoch0.1);
        assert!(epoch2.0.starts_with("ses_"));
        assert_eq!(epoch2.0.len(), 30);
        assert_eq!(epoch2.1.len(), 40);
        assert_ne!(epoch2.0, seed_epoch2);
        // user_prompt_id 不变，trace_id 仅跟随 prompt。
        assert_eq!(epoch2.2, epoch0.2);
    }

    #[test]
    fn ultra_wire_wraps_plain_text_tool_calls_and_never_leaks_private_meta() {
        use stravia_protocol_contract::protocol::ir::{
            AiItem, AiItemMetadata, MessageContent, Role, ToolCall,
        };

        let provider = ultra_provider(false);
        let mut call_item = AiItem::function_call(ToolCall::plain_text(
            "call_ag_1",
            "exec",
            "node \"\\${p}view.cjs\"",
        ));
        let mut meta = AiItemMetadata::default();
        meta.insert_extension("__stravia_verified_history_replay", json!(true))
            .unwrap();
        meta.insert_extension("__open_responses_item_fields", json!({"note": "private"}))
            .unwrap();
        call_item.meta = Some(Box::new(meta));

        let user = |text: &str| AiItem {
            role: Role::User,
            content: MessageContent::Text(text.to_owned().into()),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        };
        let req = AiRequest::new(
            "gemini-4-neon",
            vec![
                user("run"),
                call_item,
                AiItem::function_call_output("call_ag_1", json!("ok")),
                user("next"),
            ],
        );
        let (body, _) = build_request_body(&provider, &req, "gemini-4-neon", false)
            .expect("ultra_wire encode with PlainText");
        let serialized = serde_json::to_string(&body).unwrap();
        assert!(serialized.contains("view.cjs"));
        assert!(!serialized.contains("__stravia_"));
        assert!(!serialized.contains("__open_responses_"));
        assert!(!serialized.contains("__devin_"));
    }
}
