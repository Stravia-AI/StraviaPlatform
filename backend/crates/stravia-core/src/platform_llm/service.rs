use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use serde_json::{Map, Value, json};
use stravia_runtime_contract::model_turn::{CanonicalEvent, ModelTurnError};
use stravia_runtime_contract::protocol::ir::{AiItem, AiRequest, MessageContent, Role};
use stravia_runtime_contract::{Deadline, Principal};
use stravia_vendor_sdk::{ConfigField, ConfigFieldKind, ConfigGroupGeneratorPlaceholder};

use super::config::resolve_active_route;
use super::{
    ConversationTitleInput, ConversationTitleResult, GenerateProviderConfigGroupInput,
    GenerateProviderConfigGroupResult, PlatformLlmError, PlatformLlmTask, PlatformLlmTaskSpec,
};
use crate::Gateway;
use crate::model_turn::{ModelTurnAuthorization, TurnInput};

const TITLE_TIMEOUT: Duration = Duration::from_secs(30);
const CONFIG_GROUP_TIMEOUT: Duration = Duration::from_secs(45);
const TITLE_INPUT_CHAR_LIMIT: usize = 1500;
const TITLE_OUTPUT_CHAR_LIMIT: usize = 80;
const TITLE_OUTPUT_WORD_LIMIT: usize = 12;
const CURRENT_VALUE_CHAR_LIMIT: usize = 512;

fn title_language_instruction(locale: Option<&str>) -> String {
    let Some(locale) = locale.map(str::trim).filter(|value| !value.is_empty()) else {
        return "Use the same language as the user's message.".to_owned();
    };
    let lower = locale.to_ascii_lowercase();
    if lower == "zh-tw" || lower == "zh-hk" || lower.starts_with("zh-hant") {
        "Write the title in Traditional Chinese.".to_owned()
    } else if lower == "zh" || lower.starts_with("zh-") {
        "Write the title in Simplified Chinese.".to_owned()
    } else if lower == "en" || lower.starts_with("en-") {
        "Write the title in English.".to_owned()
    } else {
        format!("Write the title in the language for locale `{locale}`.")
    }
}

fn conversation_title_instructions(locale: Option<&str>) -> String {
    format!(
        "Generate a concise, specific title for the conversation below, wrapped in <title>...</title>. \
{} \
Keep it brief (under 10 words or 24 Chinese characters), single line, with no quotes, markdown, or trailing punctuation. \
Output <title/> only if the user message is purely a bare greeting or connectivity check with no actual question or request; if the user asks anything concrete even after a greeting, generate a title.",
        title_language_instruction(locale)
    )
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    trimmed.chars().take(max_chars).collect()
}

fn extract_tagged_or_json_title(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("<title/>") || lower.contains("<title />") {
        return None;
    }
    if let Some(start) = lower.find("<title>") {
        let content_start = start + "<title>".len();
        let rest = &trimmed[content_start..];
        let rest_lower = &lower[content_start..];
        let extracted = match rest_lower.find("</title>") {
            Some(end) => &rest[..end],
            None => rest,
        };
        return Some(extracted.to_owned());
    }
    if trimmed.starts_with('{')
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed)
        && let Some(title) = value.get("title").and_then(serde_json::Value::as_str)
    {
        return Some(title.to_owned());
    }
    Some(trimmed.to_owned())
}

pub fn sanitize_title(raw: &str) -> Option<String> {
    let candidate = extract_tagged_or_json_title(raw)?;
    let first_line = candidate
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let without_heading = first_line.trim_start_matches('#').trim();
    let without_label = without_heading
        .strip_prefix("Title:")
        .or_else(|| without_heading.strip_prefix("标题："))
        .or_else(|| without_heading.strip_prefix("标题:"))
        .map(str::trim)
        .unwrap_or(without_heading);
    let is_wrapper = |ch: char| {
        matches!(
            ch,
            '"' | '\'' | '`' | '“' | '”' | '‘' | '’' | '《' | '》' | '「' | '」' | '*' | '_'
        )
    };
    let is_trailing_punct =
        |ch: char| matches!(ch, '.' | '。' | '!' | '！' | ':' | '：' | ';' | '；');
    let stripped = without_label
        .trim_end_matches(is_trailing_punct)
        .trim()
        .trim_matches(is_wrapper)
        .trim_end_matches(is_trailing_punct)
        .trim_matches(is_wrapper);
    let collapsed = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    let cleaned = collapsed.trim();
    if cleaned.is_empty() || cleaned.eq_ignore_ascii_case("none") {
        return None;
    }
    if cleaned.chars().count() > TITLE_OUTPUT_CHAR_LIMIT
        || cleaned.split_whitespace().count() > TITLE_OUTPUT_WORD_LIMIT
    {
        return None;
    }
    Some(cleaned.to_owned())
}

impl PlatformLlmTask {
    pub fn to_spec(&self) -> Result<PlatformLlmTaskSpec, PlatformLlmError> {
        match self {
            PlatformLlmTask::ConversationTitle {
                user_message,
                assistant_message,
                locale,
                thinking_level,
            } => {
                let user = truncate_chars(user_message, TITLE_INPUT_CHAR_LIMIT);
                if user.is_empty() {
                    return Err(PlatformLlmError::new(
                        "platform_llm_input_invalid",
                        "user_message cannot be empty",
                    ));
                }
                let assistant = assistant_message
                    .as_deref()
                    .map(|text| truncate_chars(text, TITLE_INPUT_CHAR_LIMIT))
                    .filter(|text| !text.is_empty());
                let input = match assistant {
                    Some(reply) => format!("User:\n{user}\n\nAssistant:\n{reply}"),
                    None => format!("User:\n{user}"),
                };
                Ok(PlatformLlmTaskSpec {
                    instructions: conversation_title_instructions(locale.as_deref()),
                    input,
                    // Do not cap max_tokens tightly: reasoning models count thinking tokens
                    // toward max_tokens/max_output_tokens and can return empty text when capped.
                    max_tokens: None,
                    thinking_level: *thinking_level,
                    timeout: TITLE_TIMEOUT,
                })
            }
            PlatformLlmTask::GenerateProviderConfigGroup {
                prompt,
                field_schema_json,
                current_values_json,
                entropy_seed,
                locale,
                thinking_level,
            } => {
                let prompt = prompt.trim();
                if prompt.is_empty() {
                    return Err(PlatformLlmError::new(
                        "platform_llm_input_invalid",
                        "generator prompt cannot be empty",
                    ));
                }
                let locale_hint = locale
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|tag| format!("\nAdmin UI locale: {tag}"))
                    .unwrap_or_default();
                let placeholder_rule = if field_schema_json.contains("\"required_placeholders\"") {
                    "\nInclude every literal in the field's required_placeholders verbatim (even if existing values already show expanded text)."
                } else {
                    ""
                };
                let instructions = format!(
                    "You generate unique, rule-compliant configuration JSON for a Stravia provider plugin.\n\
Output ONLY a single valid JSON object (no markdown fences, no commentary, no extra keys) containing every required key from the target field schema.\n\
Strictly satisfy every field's single-line/multiline rule, max_length, and regex pattern.{placeholder_rule}\n\n\
Plugin generator instructions:\n{prompt}"
                );
                let mut input = format!(
                    "Uniqueness seed (use this to invent a brand-new, non-repeating identity/profile): {entropy_seed}{locale_hint}\n\nTarget field schema:\n{field_schema_json}"
                );
                if let Some(current) = current_values_json.as_deref() {
                    input.push_str("\n\nExisting values (generate meaningfully different values from these):\n");
                    input.push_str(current);
                }
                Ok(PlatformLlmTaskSpec {
                    instructions,
                    input,
                    max_tokens: None,
                    thinking_level: *thinking_level,
                    timeout: CONFIG_GROUP_TIMEOUT,
                })
            }
        }
    }
}

fn map_model_turn_error(error: ModelTurnError) -> PlatformLlmError {
    let code = match error.code.as_str() {
        "unauthorized" | "invalid_api_key" | "authentication_error" | "forbidden" => {
            "platform_llm_unauthorized"
        }
        "model_not_found" => "platform_llm_route_unavailable",
        _ => "platform_llm_execution_failed",
    };
    PlatformLlmError::new(code, "Platform model request failed.")
}

/// Execute a platform-internal text task using the configured platform model.
pub async fn execute_text_task(
    gateway: &Gateway,
    principal: Principal,
    spec: PlatformLlmTaskSpec,
) -> Result<String, PlatformLlmError> {
    execute_text_task_with_authorization(
        gateway,
        principal,
        ModelTurnAuthorization::CapabilityGrant,
        spec,
    )
    .await
}

async fn execute_text_task_with_authorization(
    gateway: &Gateway,
    principal: Principal,
    authorization: ModelTurnAuthorization,
    spec: PlatformLlmTaskSpec,
) -> Result<String, PlatformLlmError> {
    let route = resolve_active_route(gateway).await?;

    let user_item = AiItem {
        role: Role::User,
        content: MessageContent::Text(Arc::new(spec.input)),
        tool_calls: None,
        tool_call_id: None,
        meta: None,
    };
    let mut request = AiRequest::new(route.id.as_str(), vec![user_item]);
    request.instructions = Some(spec.instructions);
    request.generation.max_tokens = spec.max_tokens;
    request.stream.enabled = true;
    request.stream.include_usage = true;
    request.tools = None;
    request.parallel_tool_calls = None;
    // Only override reasoning.level when the task specifies one; `None` lets the
    // bound Route's `default_thinking_level` apply unchanged.
    if let Some(level) = spec.thinking_level {
        request.reasoning.level = Some(level);
    }

    let mut turn_input = TurnInput::new(principal, request);
    turn_input.authorization = authorization;
    let deadline = Deadline::from_now(spec.timeout);
    turn_input.deadline = deadline.clone();

    let turn = gateway
        .model_turn
        .execute(turn_input)
        .await
        .map_err(map_model_turn_error)?;

    let mut stream = turn.output;
    let mut final_text = None;
    loop {
        let next_event = tokio::select! {
            () = deadline.wait() => {
                return Err(PlatformLlmError::new(
                    "platform_llm_execution_failed",
                    "Platform LLM task timed out",
                ));
            }
            event = stream.next() => event,
        };
        let Some(event) = next_event else {
            break;
        };
        // 流已派发，不能再按认证失败重试，且不能携带原始上游诊断。
        match event.map_err(|_| {
            PlatformLlmError::new(
                "platform_llm_execution_failed",
                "Platform model stream failed.",
            )
        })? {
            CanonicalEvent::Delta(_) => {}
            CanonicalEvent::Compacted(_) => {
                return Err(PlatformLlmError::new(
                    "platform_llm_execution_failed",
                    "Unexpected compaction result from platform LLM task",
                ));
            }
            CanonicalEvent::Completed(response) => {
                final_text = Some(response.output_text());
            }
        }
    }

    final_text.ok_or_else(|| {
        PlatformLlmError::new(
            "platform_llm_execution_failed",
            "Platform LLM task ended without a completed response",
        )
    })
}

pub async fn generate_conversation_title(
    gateway: &Gateway,
    input: ConversationTitleInput,
) -> Result<ConversationTitleResult, PlatformLlmError> {
    let api_key_id = input.api_key_id.trim();
    if api_key_id.is_empty() {
        return Err(PlatformLlmError::new(
            "platform_llm_input_invalid",
            "api_key_id cannot be empty",
        ));
    }
    let task = PlatformLlmTask::ConversationTitle {
        user_message: input.user_message,
        assistant_message: input.assistant_message,
        locale: input.locale,
        thinking_level: input.thinking_level,
    };
    let spec = task.to_spec()?;
    let raw = execute_text_task(gateway, Principal::new(api_key_id.to_owned()), spec)
        .await
        .inspect_err(|error| {
            tracing::warn!(
                code = error.code,
                "platform LLM conversation title generation failed"
            );
        })?;
    let title = sanitize_title(&raw);
    if title.is_none() {
        tracing::debug!(
            raw_len = raw.len(),
            "platform LLM conversation title deferred or rejected by sanitization"
        );
    }
    Ok(ConversationTitleResult { title })
}

fn strip_code_fences(raw: &str) -> &str {
    let trimmed = raw.trim();
    let Some(rest) = trimmed.strip_prefix("```") else {
        return trimmed;
    };
    let after_lang = rest.find('\n').map(|idx| &rest[idx + 1..]).unwrap_or(rest);
    after_lang
        .trim_end()
        .strip_suffix("```")
        .map(str::trim)
        .unwrap_or_else(|| after_lang.trim())
}

fn extract_json_object(raw: &str) -> Option<Map<String, Value>> {
    let candidate = strip_code_fences(raw);
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(candidate) {
        return Some(map);
    }
    let mut search_from = 0usize;
    while let Some(rel_start) = candidate[search_from..].find('{') {
        let start = search_from + rel_start;
        let mut depth = 0usize;
        let mut in_string = false;
        let mut escaped = false;
        for (offset, ch) in candidate[start..].char_indices() {
            if in_string {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_string = false;
                }
                continue;
            }
            match ch {
                '"' => in_string = true,
                '{' => depth += 1,
                '}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        let slice = &candidate[start..=start + offset];
                        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(slice) {
                            return Some(map);
                        }
                        break;
                    }
                }
                _ => {}
            }
        }
        search_from = start + 1;
    }
    None
}

fn next_placeholder_entropy() -> u64 {
    let (hi, lo) = uuid::Uuid::new_v4().as_u64_pair();
    hi ^ lo
}

fn write_randomized_placeholder_list(
    out: &mut String,
    items: &[String],
    separators: &[String],
    entropy: &mut impl FnMut() -> u64,
) {
    let separator = &separators[(entropy() % separators.len() as u64) as usize];
    let mut order: Vec<&str> = items.iter().map(String::as_str).collect();
    for end in (1..order.len()).rev() {
        let swap_idx = (entropy() % (end as u64 + 1)) as usize;
        order.swap(end, swap_idx);
    }
    for (index, item) in order.into_iter().enumerate() {
        if index != 0 {
            out.push_str(separator);
        }
        out.push_str(item);
    }
}

fn expand_field_placeholders(
    field_key: &str,
    cleaned: &str,
    placeholders: &[&ConfigGroupGeneratorPlaceholder],
    entropy: &mut impl FnMut() -> u64,
) -> Result<String, PlatformLlmError> {
    for placeholder in placeholders {
        if placeholder.token.is_empty()
            || placeholder.items.is_empty()
            || placeholder.separators.is_empty()
        {
            return Err(PlatformLlmError::new(
                "platform_llm_input_invalid",
                format!("invalid generator placeholder configuration on `{field_key}`"),
            ));
        }
        if !cleaned.contains(placeholder.token.as_str()) {
            return Err(PlatformLlmError::new(
                "platform_llm_execution_failed",
                format!(
                    "Platform LLM value for `{field_key}` is missing required placeholder `{}`",
                    placeholder.token
                ),
            ));
        }
    }
    let mut current = cleaned.to_owned();
    for placeholder in placeholders {
        let mut expanded = String::with_capacity(current.len());
        let mut parts = current.split(placeholder.token.as_str());
        if let Some(prefix) = parts.next() {
            expanded.push_str(prefix);
        }
        for part in parts {
            write_randomized_placeholder_list(
                &mut expanded,
                &placeholder.items,
                &placeholder.separators,
                entropy,
            );
            expanded.push_str(part);
        }
        current = expanded;
    }
    Ok(current)
}

pub fn validate_generated_group_values(
    fields: &[&ConfigField],
    placeholders: &[ConfigGroupGeneratorPlaceholder],
    raw: &str,
) -> Result<BTreeMap<String, Value>, PlatformLlmError> {
    validate_generated_group_values_with_entropy(
        fields,
        placeholders,
        raw,
        next_placeholder_entropy,
    )
}

pub fn validate_generated_group_values_with_entropy(
    fields: &[&ConfigField],
    placeholders: &[ConfigGroupGeneratorPlaceholder],
    raw: &str,
    mut entropy: impl FnMut() -> u64,
) -> Result<BTreeMap<String, Value>, PlatformLlmError> {
    let object = extract_json_object(raw).ok_or_else(|| {
        PlatformLlmError::new(
            "platform_llm_execution_failed",
            "Platform LLM did not return a valid JSON object",
        )
    })?;
    let mut values = BTreeMap::new();
    for field in fields {
        let ConfigFieldKind::String { multiline } = field.kind else {
            continue;
        };
        let Some(raw_val) = object.get(&field.key).and_then(Value::as_str) else {
            return Err(PlatformLlmError::new(
                "platform_llm_execution_failed",
                format!(
                    "Platform LLM response is missing string field `{}`",
                    field.key
                ),
            ));
        };
        let cleaned = raw_val.trim();
        if cleaned.is_empty() {
            return Err(PlatformLlmError::new(
                "platform_llm_execution_failed",
                format!("Platform LLM returned empty value for `{}`", field.key),
            ));
        }
        if cleaned.contains('\0') || (!multiline && cleaned.contains(['\r', '\n'])) {
            return Err(PlatformLlmError::new(
                "platform_llm_execution_failed",
                format!(
                    "Platform LLM returned invalid line breaks for `{}`",
                    field.key
                ),
            ));
        }
        let field_placeholders: Vec<&ConfigGroupGeneratorPlaceholder> = placeholders
            .iter()
            .filter(|placeholder| placeholder.field == field.key)
            .collect();
        let expanded =
            expand_field_placeholders(&field.key, cleaned, &field_placeholders, &mut entropy)?;
        if expanded.contains('\0') || (!multiline && expanded.contains(['\r', '\n'])) {
            return Err(PlatformLlmError::new(
                "platform_llm_execution_failed",
                format!(
                    "Platform LLM returned invalid line breaks for `{}`",
                    field.key
                ),
            ));
        }
        if let Some(max_length) = field.max_length
            && expanded.chars().count() > max_length as usize
        {
            return Err(PlatformLlmError::new(
                "platform_llm_execution_failed",
                format!(
                    "Platform LLM value for `{}` exceeds max length {max_length}",
                    field.key
                ),
            ));
        }
        if let Some(pattern) = &field.pattern {
            let regex = regex::Regex::new(pattern).map_err(|error| {
                PlatformLlmError::new(
                    "platform_llm_input_invalid",
                    format!("invalid pattern on `{}`: {error}", field.key),
                )
            })?;
            if !regex.is_match(&expanded) {
                return Err(PlatformLlmError::new(
                    "platform_llm_execution_failed",
                    format!(
                        "Platform LLM value for `{}` does not match required format",
                        field.key
                    ),
                ));
            }
        }
        values.insert(field.key.clone(), Value::String(expanded));
    }
    Ok(values)
}

pub async fn generate_provider_config_group(
    gateway: &Gateway,
    input: GenerateProviderConfigGroupInput,
) -> Result<GenerateProviderConfigGroupResult, PlatformLlmError> {
    let vendor_id = input.vendor_id.trim();
    let group_id = input.group_id.trim();
    if vendor_id.is_empty() || group_id.is_empty() {
        return Err(PlatformLlmError::new(
            "platform_llm_input_invalid",
            "vendor_id and group_id cannot be empty",
        ));
    }

    let descriptor = gateway.vendor_plugins.descriptor(vendor_id).map_err(|_| {
        PlatformLlmError::new(
            "platform_llm_input_invalid",
            format!("unknown vendor `{vendor_id}`"),
        )
    })?;
    let group = descriptor
        .config_groups
        .iter()
        .find(|candidate| candidate.id == group_id)
        .ok_or_else(|| {
            PlatformLlmError::new(
                "platform_llm_input_invalid",
                format!("unknown config group `{group_id}` for vendor `{vendor_id}`"),
            )
        })?;
    let generator = group.generator.as_ref().ok_or_else(|| {
        PlatformLlmError::new(
            "platform_llm_input_invalid",
            format!("config group `{group_id}` does not support auto-generation"),
        )
    })?;

    let target_fields: Vec<&ConfigField> = descriptor
        .config_fields
        .iter()
        .filter(|field| {
            field.group.as_deref() == Some(group_id)
                && !field.secret
                && matches!(field.kind, ConfigFieldKind::String { .. })
        })
        .collect();
    if target_fields.is_empty() {
        return Err(PlatformLlmError::new(
            "platform_llm_input_invalid",
            format!("config group `{group_id}` has no generatable fields"),
        ));
    }

    let schema_items: Vec<Value> = target_fields
        .iter()
        .map(|field| {
            let multiline = matches!(field.kind, ConfigFieldKind::String { multiline: true });
            let required_placeholders: Vec<&str> = generator
                .placeholders
                .iter()
                .filter(|placeholder| placeholder.field == field.key)
                .map(|placeholder| placeholder.token.as_str())
                .collect();
            let mut item = json!({
                "key": field.key,
                "label": field.label.english_text(),
                "description": field.description.as_ref().map(|d| d.english_text()),
                "multiline": multiline,
                "max_length": field.max_length,
                "pattern": field.pattern,
            });
            if !required_placeholders.is_empty() {
                item.as_object_mut()
                    .expect("schema item is an object")
                    .insert("required_placeholders".into(), json!(required_placeholders));
            }
            item
        })
        .collect();
    let field_schema_json = serde_json::to_string_pretty(&schema_items).map_err(|error| {
        PlatformLlmError::new(
            "platform_llm_execution_failed",
            format!("failed to serialize field schema: {error}"),
        )
    })?;

    let filtered_current: BTreeMap<&str, String> = target_fields
        .iter()
        .filter_map(|field| {
            let text = input
                .current_values
                .get(&field.key)
                .and_then(Value::as_str)
                .map(|value| truncate_chars(value, CURRENT_VALUE_CHAR_LIMIT))
                .filter(|value| !value.is_empty())?;
            Some((field.key.as_str(), text))
        })
        .collect();
    let current_values_json = if filtered_current.is_empty() {
        None
    } else {
        serde_json::to_string_pretty(&filtered_current).ok()
    };

    let validation_channel = descriptor
        .channels
        .iter()
        .find(|channel| {
            channel
                .capabilities
                .contains(&stravia_vendor_sdk::Capability::ConfigValidation)
        })
        .map(|channel| {
            let protocol = channel
                .protocol
                .clone()
                .or_else(|| channel.protocols.first().map(|option| option.value.clone()))
                .unwrap_or_default();
            let base_url = channel.default_base_url.clone().unwrap_or_default();
            (channel.id.clone(), protocol, base_url)
        });

    let max_attempts = if !generator.style_hints.is_empty() || validation_channel.is_some() {
        2
    } else {
        1
    };
    let mut last_style_hint: Option<&str> = None;
    let mut last_error: Option<PlatformLlmError> = None;
    let mut fallback_values: Option<BTreeMap<String, Value>> = None;

    for attempt in 1..=max_attempts {
        let prompt =
            if let Some(style_hint) = pick_style_hint(&generator.style_hints, last_style_hint) {
                last_style_hint = Some(style_hint);
                render_style_hint_prompt(&generator.prompt, style_hint)
            } else {
                generator.prompt.clone()
            };
        let task = PlatformLlmTask::GenerateProviderConfigGroup {
            prompt,
            field_schema_json: field_schema_json.clone(),
            current_values_json: current_values_json.clone(),
            entropy_seed: uuid::Uuid::new_v4().to_string(),
            locale: if generator.ignore_ui_locale {
                None
            } else {
                input.locale.clone()
            },
            thinking_level: input.thinking_level,
        };
        let spec = task.to_spec().map_err(|e| attempt_error(attempt, e))?;
        let raw = match execute_text_task_with_authorization(
            gateway,
            Principal::new("platform-admin"),
            ModelTurnAuthorization::AdminInternal,
            spec,
        )
        .await
        {
            Ok(raw) => raw,
            Err(error) if error.code == "platform_llm_execution_failed" && max_attempts > 1 => {
                tracing::warn!(
                    vendor_id,
                    group_id,
                    attempt,
                    "platform LLM provider config group generation attempt failed"
                );
                last_error = Some(error);
                continue;
            }
            Err(error) => {
                tracing::warn!(
                    vendor_id,
                    group_id,
                    code = error.code,
                    "platform LLM provider config group generation failed"
                );
                return Err(attempt_error(attempt, error));
            }
        };

        let values =
            match validate_generated_group_values(&target_fields, &generator.placeholders, &raw) {
                Ok(values) => values,
                Err(error) => {
                    tracing::warn!(
                        vendor_id,
                        group_id,
                        attempt,
                        "platform LLM provider config group output rejected by schema validator"
                    );
                    last_error = Some(error);
                    continue;
                }
            };

        if let Some((channel_id, protocol, base_url)) = &validation_channel {
            let provider = stravia_vendor_sdk::ProviderSnapshot {
                provider_id: descriptor.provider_id.clone(),
                channel: channel_id.clone(),
                base_url: base_url.clone(),
                protocol: protocol.clone(),
                options: values.clone(),
                credentials: BTreeMap::new(),
                model: None,
                model_metadata: None,
                client_headers: Vec::new(),
                operation_metadata: BTreeMap::new(),
            };
            match gateway
                .validate_provider_configuration_snapshot(
                    provider,
                    stravia_vendor_sdk::ConfigValidationMode::GeneratedGroup {
                        group_id: group_id.to_owned(),
                    },
                    crate::plugin::VendorCallContext::new(
                        stravia_runtime_contract::CancellationToken::new(),
                        stravia_runtime_contract::Deadline::fixed(
                            std::time::Instant::now() + std::time::Duration::from_secs(30),
                        ),
                    ),
                )
                .await
            {
                Ok(validation) => {
                    if let Some(fallback) = validation.fallback_options
                        && !fallback.is_empty()
                    {
                        fallback_values = Some(fallback);
                    }
                    if !validation.issues.is_empty() {
                        let reason = validation
                            .issues
                            .iter()
                            .map(|issue| issue.message.english_text())
                            .collect::<Vec<_>>()
                            .join("; ");
                        tracing::warn!(
                            vendor_id,
                            group_id,
                            attempt,
                            "platform LLM provider config group output rejected by vendor plugin validator"
                        );
                        last_error = Some(PlatformLlmError::new(
                            "platform_llm_execution_failed",
                            reason,
                        ));
                        continue;
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        vendor_id,
                        group_id,
                        attempt,
                        "vendor plugin config group validator failed"
                    );
                    last_error = Some(PlatformLlmError::new(
                        "platform_llm_execution_failed",
                        error.to_string(),
                    ));
                    continue;
                }
            }
        }

        return Ok(GenerateProviderConfigGroupResult {
            values,
            fallback_applied: false,
        });
    }

    if fallback_values.is_none()
        && let Some((channel_id, protocol, base_url)) = &validation_channel
    {
        let provider = stravia_vendor_sdk::ProviderSnapshot {
            provider_id: descriptor.provider_id.clone(),
            channel: channel_id.clone(),
            base_url: base_url.clone(),
            protocol: protocol.clone(),
            options: BTreeMap::new(),
            credentials: BTreeMap::new(),
            model: None,
            model_metadata: None,
            client_headers: Vec::new(),
            operation_metadata: BTreeMap::new(),
        };
        if let Ok(validation) = gateway
            .validate_provider_configuration_snapshot(
                provider,
                stravia_vendor_sdk::ConfigValidationMode::FallbackGroup {
                    group_id: group_id.to_owned(),
                },
                crate::plugin::VendorCallContext::new(
                    stravia_runtime_contract::CancellationToken::new(),
                    stravia_runtime_contract::Deadline::fixed(
                        std::time::Instant::now() + std::time::Duration::from_secs(30),
                    ),
                ),
            )
            .await
            && let Some(fallback) = validation.fallback_options
            && !fallback.is_empty()
        {
            fallback_values = Some(fallback);
        }
    }

    if let Some(values) = fallback_values {
        tracing::warn!(
            vendor_id,
            group_id,
            "platform LLM provider config group generation failed after retry; applying vendor plugin fallback"
        );
        return Ok(GenerateProviderConfigGroupResult {
            values,
            fallback_applied: true,
        });
    }

    Err(last_error.unwrap_or_else(|| {
        PlatformLlmError::new(
            "platform_llm_execution_failed",
            "provider config group generation failed",
        )
    }))
}

// 第二次尝试之前已有计费风险；后续路由或鉴权失败也不能声称未派发。
fn attempt_error(attempt: usize, error: PlatformLlmError) -> PlatformLlmError {
    if attempt == 1 {
        error
    } else {
        PlatformLlmError::new(
            "platform_llm_execution_failed",
            "A previous attempt may have used the model.",
        )
    }
}
#[test]
fn platform_llm_retry_never_reports_an_unsubmitted_request() {
    for code in [
        "platform_llm_route_unavailable",
        "platform_llm_not_configured",
        "platform_llm_unauthorized",
    ] {
        assert_eq!(
            attempt_error(1, PlatformLlmError::new(code, "before")).code,
            code
        );
        assert_eq!(
            attempt_error(2, PlatformLlmError::new(code, "after")).code,
            "platform_llm_execution_failed"
        );
    }
}
fn pick_style_hint<'a>(hints: &'a [String], previous: Option<&str>) -> Option<&'a str> {
    if hints.is_empty() {
        return None;
    }
    let seed = uuid::Uuid::new_v4().as_u128();
    let idx = (seed % hints.len() as u128) as usize;
    let candidate = hints[idx].as_str();
    if previous == Some(candidate) && hints.len() > 1 {
        Some(hints[(idx + 1) % hints.len()].as_str())
    } else {
        Some(candidate)
    }
}

fn render_style_hint_prompt(template: &str, style_hint: &str) -> String {
    const PLACEHOLDER: &str = "{{style_hint}}";
    if template.contains(PLACEHOLDER) {
        template.replace(PLACEHOLDER, style_hint)
    } else {
        format!("{template}\n\nPreferred formatting style for this attempt: {style_hint}.")
    }
}
