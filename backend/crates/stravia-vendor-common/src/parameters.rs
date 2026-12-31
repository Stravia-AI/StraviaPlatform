//! Pure target legalization shared by the guest encoder and native handle path.
mod wire;
use crate::{
    gemini,
    origin::{GOOGLE, official_openai_origin},
};
use serde_json::{Map, Value};
use stravia_protocol_contract::protocol::{ids::ProtocolEndpoint, ir::AiRequest};
use stravia_vendor_sdk::{
    PluginError, ProviderSnapshot,
    codec::{EncodedBody, EncodedRequest},
};

/// Only the confirmed Anthropic profile supplies a default. Catalog adapters
/// sharing the API still honor an explicit summary selection.
pub fn anthropic_display(
    provider: &ProviderSnapshot,
    request: &mut AiRequest,
) -> Option<&'static str> {
    use stravia_protocol_contract::{protocol::ir::ReasoningSummary, thinking::ThinkingLevel};
    if provider.provider_id == "anthropic"
        && request.reasoning.summary.is_none()
        && request.reasoning.level != Some(ThinkingLevel::Off)
        && request
            .reasoning
            .target_control
            .as_ref()
            .is_some_and(|control| !control.is_hidden() && !control.is_off())
    {
        request.reasoning.summary = Some(ReasoningSummary::Auto);
    }
    match request.reasoning.summary {
        Some(ReasoningSummary::None) => Some("omitted"),
        Some(_) => Some("summarized"),
        None => None,
    }
}

pub fn apply_anthropic_display(body: &mut Value, display: Option<&str>) {
    if let Some(display) = display
        && let Some(thinking) = body.get_mut("thinking").and_then(Value::as_object_mut)
        && !matches!(
            thinking.get("type").and_then(Value::as_str),
            Some("disabled" | "between_tools")
        )
    {
        thinking.insert("display".into(), Value::String(display.into()));
    }
}

pub struct TargetControls {
    endpoint: Option<ProtocolEndpoint>,
    sampling: Map<String, Value>,
    deepseek_chat: bool,
    official_responses: bool,
    reasoning_model: bool,
    sampling_authorized: bool,
}

impl TargetControls {
    pub fn prepare(
        provider: &ProviderSnapshot,
        endpoint: Option<ProtocolEndpoint>,
        request: &mut AiRequest,
    ) -> Self {
        legalize_model_controls(provider, request);
        let sampling = compatible_sampling(provider, endpoint, request);
        let official = matches!(
            provider.provider_id.as_str(),
            "openai" | "azure" | "azure-cognitive-services"
        ) || official_openai_origin(&provider.base_url);
        let reasoning_model = official && official_reasoning_model(&request.model);
        let sampling_authorized = provider
            .model_metadata
            .as_ref()
            .and_then(|metadata| metadata.extensions.get("compat"))
            .and_then(|compat| compat.get("supportsSamplingParams"))
            .and_then(Value::as_bool)
            == Some(true);
        let deepseek_chat = provider.provider_id == "deepseek"
            && endpoint
                == Some(
                    stravia_protocol_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
                );
        let official_responses = official
            && endpoint
                == Some(stravia_protocol_contract::protocol::ids::OPEN_RESPONSES_2026_04_24);
        Self {
            endpoint,
            sampling,
            deepseek_chat,
            official_responses,
            reasoning_model,
            sampling_authorized,
        }
    }

    pub fn apply(&self, body: &mut Map<String, Value>) {
        body.extend(self.sampling.clone());
        if self.deepseek_chat
            && body.get("tool_choice").is_some_and(|choice| {
                choice == "required"
                    || choice.get("type").and_then(Value::as_str) == Some("function")
            })
        {
            // DeepSeek defaults to thinking even without an effort. Forced tools
            // take precedence after codec and vendor overrides have been applied.
            body.remove("reasoning_effort");
            body.insert("thinking".into(), serde_json::json!({"type": "disabled"}));
        }
        if self.official_responses {
            body.remove("frequency_penalty");
            body.remove("presence_penalty");
        }
        if self.reasoning_model {
            if !self.sampling_authorized {
                body.remove("temperature");
                body.remove("top_p");
            }
            if self.endpoint
                == Some(
                    stravia_protocol_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
                )
                && let Some(cap) = body.remove("max_tokens")
            {
                body.insert("max_completion_tokens".into(), cap);
            }
        }
    }

    pub fn finish(
        self,
        mut encoded: EncodedRequest<EncodedBody>,
        keep_wire: bool,
    ) -> Result<EncodedRequest<EncodedBody>, PluginError> {
        if self.sampling.is_empty()
            && !self.deepseek_chat
            && !self.official_responses
            && !self.reasoning_model
        {
            return Ok(encoded);
        }
        if keep_wire
            && let EncodedBody::Wire(bytes) = &mut encoded.body
            && wire::rewrite(bytes, &|body| self.apply(body)).is_some()
        {
            return Ok(encoded);
        }
        let mut encoded = encoded
            .into_json()
            .map_err(|err| err.into_request_plugin_error())?;
        if let Some(body) = encoded.body.as_object_mut() {
            self.apply(body);
        }
        Ok(encoded.map_body(EncodedBody::Json))
    }
}

fn compatible_sampling(
    provider: &ProviderSnapshot,
    endpoint: Option<ProtocolEndpoint>,
    request: &mut AiRequest,
) -> Map<String, Value> {
    let mut projected = Map::new();
    // Compatibility is not authority: only advertised, known wire controls qualify.
    // In particular, the official OpenAI and Azure contracts do not define these.
    if endpoint
        != Some(stravia_protocol_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1)
        || matches!(
            provider.provider_id.as_str(),
            "openai" | "azure" | "azure-cognitive-services"
        )
        || official_openai_origin(&provider.base_url)
    {
        return projected;
    }
    let supported = provider
        .model_metadata
        .as_ref()
        .and_then(|metadata| metadata.extensions.get("supported_parameters"))
        .and_then(Value::as_array);
    let accepts = |name: &str| {
        supported.is_some_and(|values| values.iter().any(|value| value.as_str() == Some(name)))
    };
    if !accepts("logprobs") {
        request.parameters.logprobs = None;
    }
    if accepts("top_k")
        && let Some(value) = request.parameters.top_k
    {
        projected.insert("top_k".into(), value.into());
    }
    if accepts("min_p")
        && let Some(value) = request.parameters.min_p
    {
        projected.insert("min_p".into(), value.into());
    }
    if accepts("repetition_penalty")
        && let Some(value) = request.parameters.repetition_penalty
    {
        projected.insert("repetition_penalty".into(), value.into());
    }
    projected
}

fn official_reasoning_model(model: &str) -> bool {
    ["o1", "o3", "o4", "gpt-5"].iter().any(|prefix| {
        model == *prefix
            || model
                .strip_prefix(prefix)
                .is_some_and(|suffix| suffix.starts_with('-') || suffix.starts_with('.'))
    })
}

pub(crate) fn model_control_removals(provider: &ProviderSnapshot) -> (bool, bool) {
    let metadata = provider
        .model_metadata
        .as_ref()
        .map(|metadata| &metadata.extensions);
    let compat = metadata.and_then(|metadata| metadata.get("compat"));
    let disabled = |key: &str| {
        compat
            .and_then(|compat| compat.get(key))
            .and_then(Value::as_bool)
            == Some(false)
    };
    (
        disabled("supportsSamplingParams"),
        disabled("supportsPenaltyAndStopParams"),
    )
}

fn legalize_model_controls(provider: &ProviderSnapshot, request: &mut AiRequest) {
    let (remove_sampling, remove_penalty_stop) = model_control_removals(provider);
    remove_controls(request, remove_sampling, remove_penalty_stop);
    if let Some(limit) = provider.hard_output_limit() {
        request.generation.max_tokens = request.generation.max_tokens.map(|value| value.min(limit));
    }
}

pub fn remove_controls(request: &mut AiRequest, remove_sampling: bool, remove_penalty_stop: bool) {
    if remove_sampling {
        request.generation.temperature = None;
        request.generation.top_p = None;
        request.parameters.top_k = None;
        request.parameters.min_p = None;
    }
    if remove_penalty_stop {
        request.generation.frequency_penalty = None;
        request.generation.presence_penalty = None;
        request.parameters.repetition_penalty = None;
        request.generation.stop = None;
    }
}

pub fn prepare_custom_reasoning_history(field: &str, ensure: bool, body: &mut Value) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for message in messages {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(fields) = message.as_object_mut() else {
            continue;
        };
        if field != "reasoning_content"
            && let Some(reasoning) = fields.remove("reasoning_content")
        {
            // canonical 思考是权威来源，只在出站边界换成上游选择的载体。
            fields.insert(field.into(), reasoning);
        }
        if ensure && fields.get(field).is_none_or(Value::is_null) {
            // 只补齐上游模板要求的字段，不伪造推理，也不改写权威历史。
            fields.insert(field.into(), Value::String(String::new()));
        }
    }
}

/// Google's documented imported-history validator control, not a native signature.
/// This is request-only and deliberately excludes Vertex and unverified proxies.
pub fn prepare_gemini_imported_tool_history(
    protocol: &str,
    model: &str,
    url: &str,
    body: &mut Value,
) {
    if protocol != "google-gemini/generate-content/v1beta"
        || !gemini::supports_imported_tool_history(model)
    {
        return;
    }
    // Ordinary text requests need no endpoint parsing or allocations here.
    if !body
        .get("contents")
        .and_then(Value::as_array)
        .is_some_and(|contents| {
            contents.iter().any(|content| {
                content.get("role").and_then(Value::as_str) == Some("model")
                    && content
                        .get("parts")
                        .and_then(Value::as_array)
                        .is_some_and(|parts| {
                            parts.iter().any(|part| part.get("functionCall").is_some())
                        })
            })
        })
    {
        return;
    }
    let Ok(endpoint) = url::Url::parse(url) else {
        return;
    };
    if !GOOGLE.matches_https(&endpoint)
        || !endpoint
            .path()
            .strip_prefix("/v1beta/models/")
            .is_some_and(|path| {
                !path.contains('/')
                    && (path.ends_with(":generateContent")
                        || path.ends_with(":streamGenerateContent"))
            })
    {
        return;
    }
    gemini::prepare_imported_tool_history(body);
}
