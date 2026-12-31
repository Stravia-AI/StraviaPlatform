//! Target-only legalization; protocol encoding remains owned by the shared codecs.
//! Only explicit canonical controls receive wire authority.
//! Cohere native allowlists follow https://docs.cohere.com/v2/reference/chat .
//! Bedrock cache TTL follows
//! https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_CachePointBlock.html .
//! Model `compat` gates follow omp's resolved model contract, not protocol identity:
//! https://github.com/can1357/oh-my-pi/blob/v18.10.4/packages/ai/src/providers/openai-shared.ts .
mod wire;

use serde_json::{Map, Value};
use stravia_protocol_contract::protocol::ids::{MidConversationSystem, Protocol, ProtocolEndpoint};
use stravia_protocol_contract::protocol::ir::AiRequest;
use stravia_vendor_common::EncodedRequest;
use stravia_vendor_common::origin::{ANTHROPIC, official_openai_origin, official_openai_transport};
use stravia_vendor_sdk::codec::EncodedBody;
use stravia_vendor_sdk::{PluginError, ProviderSnapshot};

pub(crate) fn instruction_capability(
    provider: &ProviderSnapshot,
    endpoint: ProtocolEndpoint,
    websocket_url: Option<&str>,
) -> MidConversationSystem {
    use MidConversationSystem::{Native, NativeWithClearAt, UserReminder};
    let base = &provider.base_url;
    match (provider.provider_id.as_str(), endpoint.protocol) {
        ("openai", Protocol::OpenAICompatible | Protocol::OpenResponses)
            if official_openai_transport(base, websocket_url) =>
        {
            Native
        }
        ("anthropic", Protocol::AnthropicMessages) if ANTHROPIC.matches_base(base) => {
            match provider
                .model_metadata
                .as_ref()
                .and_then(|metadata| metadata.extensions.get("anthropic_capabilities"))
                .and_then(|caps| caps.pointer("/mid_conv_system/supported"))
                .and_then(Value::as_bool)
            {
                Some(false) => UserReminder,
                Some(true) => NativeWithClearAt,
                None => Native,
            }
        }
        (
            "custom",
            Protocol::OpenAICompatible | Protocol::OpenResponses | Protocol::AnthropicMessages,
        ) if provider
            .options
            .get("mid_conversation_system")
            .and_then(Value::as_str)
            == Some("native") =>
        {
            Native
        }
        _ => UserReminder,
    }
}

pub(crate) fn encode(
    provider: &ProviderSnapshot,
    protocol: &str,
    request: AiRequest,
) -> Result<EncodedRequest, PluginError> {
    encode_for_transport(provider, protocol, request, None)
}

pub(crate) fn encode_for_transport(
    provider: &ProviderSnapshot,
    protocol: &str,
    request: AiRequest,
    websocket_url: Option<&str>,
) -> Result<EncodedRequest, PluginError> {
    encode_deferred(provider, protocol, request, websocket_url, false)?
        .into_json()
        .map_err(|err| err.into_request_plugin_error())
}

pub(crate) fn encode_deferred(
    provider: &ProviderSnapshot,
    protocol: &str,
    mut request: AiRequest,
    websocket_url: Option<&str>,
    keep_wire: bool,
) -> Result<EncodedRequest<EncodedBody>, PluginError> {
    request.normalize_parameters();
    legalize_model_controls(provider, &mut request);
    let endpoint = stravia_vendor_common::common::endpoint(protocol).ok();
    let sampling = compatible_sampling(provider, endpoint, &mut request);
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
    if endpoint == Some(stravia_protocol_contract::protocol::ids::ANTHROPIC_MESSAGES_2023_06_01) {
        stravia_vendor_common::common::apply_anthropic_egress_metadata(provider, &mut request);
    }
    let mut encoded = match endpoint {
        Some(id)
            if matches!(
                id.protocol,
                Protocol::OpenAICompatible | Protocol::OpenResponses | Protocol::AnthropicMessages
            ) =>
        {
            stravia_vendor_sdk::codec::encode_deferred_with_instruction_capability(
                protocol,
                &request,
                instruction_capability(provider, id, websocket_url),
            )
            .map_err(|err| err.into_request_plugin_error())?
        }
        _ => crate::encode_inference_request(protocol, request, provider.model_metadata.as_ref())?
            .map_body(EncodedBody::Json),
    };
    let deepseek_chat = provider.provider_id == "deepseek"
        && endpoint
            == Some(
                stravia_protocol_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            );
    let official_responses = official
        && endpoint == Some(stravia_protocol_contract::protocol::ids::OPEN_RESPONSES_2026_04_24);
    if sampling.is_empty() && !deepseek_chat && !official_responses && !reasoning_model {
        return Ok(encoded);
    }
    let apply = |body: &mut Map<String, Value>| {
        body.extend(sampling.clone());
        if deepseek_chat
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
        if official_responses {
            body.remove("frequency_penalty");
            body.remove("presence_penalty");
        }
        if reasoning_model {
            if !sampling_authorized {
                body.remove("temperature");
                body.remove("top_p");
            }
            if endpoint
                == Some(
                    stravia_protocol_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
                )
                && let Some(cap) = body.remove("max_tokens")
            {
                body.insert("max_completion_tokens".into(), cap);
            }
        }
    };
    if keep_wire
        && let EncodedBody::Wire(bytes) = &mut encoded.body
        && wire::rewrite(bytes, &apply).is_some()
    {
        return Ok(encoded);
    }
    let mut encoded = encoded
        .into_json()
        .map_err(|err| err.into_request_plugin_error())?;
    if let Some(body) = encoded.body.as_object_mut() {
        apply(body);
    }
    Ok(encoded.map_body(EncodedBody::Json))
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
    // 过去仅 compat.clampOutputToModelMax 启用钳制；已知上限（含仅登记 context）对所有支持的协议生效。
    if let Some(limit) = provider.hard_output_limit() {
        request.generation.max_tokens = request.generation.max_tokens.map(|value| value.min(limit));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;
    use stravia_vendor_sdk::ModelMetadata;

    fn provider() -> ProviderSnapshot {
        ProviderSnapshot {
            provider_id: "custom".into(),
            channel: "default".into(),
            base_url: "https://compatible.example/v1".into(),
            protocol: "openai-chat-completions".into(),
            options: BTreeMap::new(),
            credentials: BTreeMap::new(),
            model: Some("model".into()),
            model_metadata: Some(ModelMetadata {
                extensions: BTreeMap::from([(
                    "supported_parameters".into(),
                    json!(["top_k", "min_p", "repetition_penalty", "future_control"]),
                )]),
                ..Default::default()
            }),
            client_headers: Vec::new(),
            operation_metadata: BTreeMap::new(),
        }
    }

    fn anthropic_provider(max_tokens: Option<Value>) -> ProviderSnapshot {
        ProviderSnapshot {
            provider_id: "anthropic".into(),
            channel: "default".into(),
            base_url: "https://api.anthropic.com".into(),
            protocol: "anthropic-messages".into(),
            options: BTreeMap::new(),
            credentials: BTreeMap::new(),
            model: Some("claude-sonnet-4-5".into()),
            model_metadata: Some(ModelMetadata {
                extensions: max_tokens
                    .map(|value| BTreeMap::from([("limit".into(), json!({"output":value}))]))
                    .unwrap_or_default(),
                ..Default::default()
            }),
            client_headers: Vec::new(),
            operation_metadata: BTreeMap::new(),
        }
    }

    fn inline_request(name: &str) -> AiRequest {
        let mut fixtures: Value = serde_json::from_str(include_str!(
            "../../stravia-protocol-codec/tests/fixtures/inline-instructions.json"
        ))
        .unwrap();
        stravia_protocol_codec::registry::ProtocolRegistry::global()
            .adapter(&stravia_protocol_contract::protocol::ids::ANTHROPIC_MESSAGES_2023_06_01)
            .unwrap()
            .decode_request(fixtures[name].take())
            .unwrap()
    }

    #[test]
    fn official_openai_base_requires_a_secure_versioned_origin() {
        for (base, expected) in [
            ("https://api.openai.com", true),
            ("https://API.OPENAI.COM.:443/v1/", true),
            ("https://api.openai.com/v1", true),
            ("http://api.openai.com", false),
            ("https://api.openai.com:8443", false),
            ("https://user@api.openai.com", false),
            ("https://api.openai.com.evil.com", false),
            ("https://api.openai.com/v1beta", false),
            ("https://api.openai.com/v1?proxy=1", false),
        ] {
            assert_eq!(official_openai_origin(base), expected, "{base}");
        }
    }

    #[test]
    fn mid_conversation_system_requires_an_official_endpoint_or_custom_opt_in() {
        for (vendor, base, setting, native) in [
            ("openai", "https://api.openai.com/v1", None, true),
            ("openai", "https://proxy.example/v1", Some("native"), false),
            ("openai", "https://api.openai.com:8443/v1", None, false),
            (
                "openrouter",
                "https://api.openai.com/v1",
                Some("native"),
                false,
            ),
            ("custom", "https://api.openai.com/v1", None, false),
            ("custom", "https://proxy.example", Some("auto"), false),
            ("custom", "https://proxy.example", Some("native"), true),
            (
                "custom",
                "https://proxy.example",
                Some("user_reminder"),
                false,
            ),
        ] {
            let mut target = provider();
            target.provider_id = vendor.into();
            target.base_url = base.into();
            if let Some(setting) = setting {
                target
                    .options
                    .insert("mid_conversation_system".into(), json!(setting));
            }
            for (protocol, key) in [
                ("openai-chat-completions", "messages"),
                ("open-responses", "input"),
            ] {
                let body = encode(&target, protocol, inline_request("consecutive"))
                    .unwrap()
                    .body;
                let message = &body[key][1];
                assert_eq!(
                    message["role"],
                    if native {
                        if key == "input" {
                            "developer"
                        } else {
                            "system"
                        }
                    } else {
                        "user"
                    },
                    "{vendor} {base} {setting:?}: {body}"
                );
                assert_eq!(
                    message
                        .to_string()
                        .contains("<system-reminder>context</system-reminder>"),
                    !native
                );
            }
        }
    }

    #[test]
    fn mid_conversation_system_private_adapters_and_invalid_history() {
        use stravia_protocol_contract::protocol::ir::{ContentBlock, MessageContent, Role};
        for (protocol, key) in [
            ("cohere", "messages"),
            ("gateway", "prompt"),
            ("watsonx", "messages"),
            ("openai-chat-completions", "messages"),
        ] {
            let mut request = inline_request("consecutive");
            request.items[1].role = Role::Developer;
            let body = crate::encode_inference_request(protocol, request, None)
                .unwrap()
                .body;
            assert_eq!(body[key][1]["role"], "user", "{body}");
            assert!(
                body[key][1]
                    .to_string()
                    .contains("<system-reminder>context</system-reminder>")
            );
        }
        for setting in ["native", "user_reminder"] {
            let mut target = provider();
            target
                .options
                .insert("mid_conversation_system".into(), json!(setting));
            for protocol in [
                "openai-chat-completions",
                "anthropic-messages",
                "open-responses",
            ] {
                assert!(encode(&target, protocol, inline_request("interrupted")).is_err());
                let mut request = inline_request("consecutive");
                request.items[1].content =
                    MessageContent::Blocks(vec![ContentBlock::CompactionTrigger {}]);
                assert!(encode(&target, protocol, request).is_err());
            }
        }
    }

    #[test]
    fn mid_conversation_system_anthropic_keeps_hook_inline_after_pruning_empty_user() {
        use stravia_protocol_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1;
        let request = stravia_protocol_codec::registry::ProtocolRegistry::global()
            .adapter(&OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1).unwrap()
            .decode_request(json!({"model":"source", "messages":[
                {"role":"user", "content":[]}, {"role":"system", "content":"hook"}, {"role":"user", "content":"next"}
            ]})).unwrap();
        let body = encode(&provider(), "anthropic-messages", request)
            .unwrap()
            .body;
        assert!(body.get("system").is_none(), "{body}");
        assert_eq!(body["messages"][0]["role"], "user");
        assert!(
            body["messages"][0]
                .to_string()
                .contains("<system-reminder>hook</system-reminder>")
        );
        assert!(body["messages"][1].to_string().contains("next"));
    }

    #[test]
    fn mid_conversation_system_preserves_cached_error_results_in_raw_messages() {
        use stravia_protocol_contract::protocol::ids::ANTHROPIC_MESSAGES_2023_06_01;
        let request = stravia_protocol_codec::registry::ProtocolRegistry::global()
            .adapter(&ANTHROPIC_MESSAGES_2023_06_01).unwrap()
            .decode_request(json!({"model":"source", "max_tokens":256, "messages":[
                {"role":"user", "content":"read"},
                {"role":"assistant", "content":[{"type":"tool_use", "name":"read", "id":"a", "input":{}}]},
                {"role":"user", "content":[{"type":"tool_result", "tool_use_id":"a", "content":"failed", "is_error":true, "cache_control":{"type":"ephemeral"}}]},
                {"role":"system", "content":"hook", "clear_at":"next_user_message"}
            ]})).unwrap();
        let body = encode(&provider(), "anthropic-messages", request)
            .unwrap()
            .body;
        assert_eq!(body["messages"][2]["content"][0]["is_error"], true);
        assert_eq!(
            body["messages"][2]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert_eq!(
            body["messages"][3],
            json!({"role":"user", "content":"<system-reminder>hook</system-reminder>"})
        );
    }

    #[test]
    fn mid_conversation_system_openai_uses_selected_transport_only() {
        let mut target = provider();
        target.provider_id = "openai".into();
        target.base_url = "https://api.openai.com/v1".into();
        target.options.insert(
            "websocket_url".into(),
            json!("wss://proxy.example/v1/responses"),
        );
        target
            .operation_metadata
            .insert("transport_preference".into(), json!("http-only"));
        for (url, native) in [
            (None, true),
            (Some("wss://api.openai.com/v1/responses"), true),
            (Some("wss://proxy.example/v1/responses"), false),
            (Some("wss://api.openai.com/v1/responses?proxy=1"), false),
            (Some("wss://api.openai.com/other"), false),
        ] {
            let body = encode_for_transport(
                &target,
                "open-responses",
                inline_request("consecutive"),
                url,
            )
            .unwrap()
            .body;
            assert_eq!(
                body["input"][1]["role"],
                if native { "developer" } else { "user" },
                "{url:?}: {body}"
            );
        }
    }

    #[test]
    fn mid_conversation_system_anthropic_snapshot_and_clear_at_require_support() {
        for (base, supported, native, clear) in [
            ("https://api.anthropic.com", None, true, false),
            ("https://api.anthropic.com", Some(true), true, true),
            ("https://api.anthropic.com", Some(false), false, false),
            ("https://proxy.example", Some(true), false, false),
        ] {
            let mut target = anthropic_provider(None);
            target.base_url = base.into();
            if let Some(supported) = supported {
                target.model_metadata.as_mut().unwrap().extensions.insert(
                    "anthropic_capabilities".into(),
                    json!({"mid_conv_system":{"supported":supported}}),
                );
            }
            for snapshot in [false, true] {
                let mut request = inline_request("turn_scoped");
                if snapshot {
                    request.meta.vendor.ingress.insert(
                        "__anthropic_raw_messages".into(),
                        json!([
                            {"role":"user","content":"question"},
                            {"role":"system","content":"hook","clear_at":"next_user_message"}
                        ]),
                    );
                }
                let encoded = encode(&target, "anthropic-messages", request).unwrap();
                let message = &encoded.body["messages"][1];
                assert_eq!(
                    message["role"],
                    if native { "system" } else { "user" },
                    "{}",
                    encoded.body
                );
                assert_eq!(
                    message
                        .to_string()
                        .contains("<system-reminder>hook</system-reminder>"),
                    !native
                );
                assert_eq!(message.get("clear_at").is_some(), clear);
                assert_eq!(
                    encoded
                        .headers
                        .iter()
                        .any(|(_, value)| value
                            .contains("mid-conversation-system-clear-at-2026-08-21")),
                    clear
                );
                assert_eq!(encoded.body["system"][0]["text"], "base");
            }
        }
    }

    fn thinking_tool_request(choice: Value) -> AiRequest {
        use stravia_protocol_codec::transform::ProtocolTransform;
        use stravia_protocol_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1;

        ProtocolTransform::global()
            .bind(
                OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
                OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            )
            .unwrap()
            .decode_request(json!({
                "model": "deepseek-flash",
                "messages": [{"role": "user", "content": "Return the result using respond."}],
                "tools": [{"type": "function", "function": {"name": "respond", "parameters": {"type": "object"}}}],
                "tool_choice": choice,
                "reasoning_effort": "high",
                "thinking": {"type": "enabled"}
            }))
            .unwrap()
    }

    #[test]
    fn bedrock_claude_respects_declared_efforts() {
        use stravia_protocol_contract::thinking::TargetThinkingControl;
        let mut target = provider();
        let model = "anthropic.claude-opus-4-6-v1";
        target.provider_id = "amazon-bedrock".into();
        target.model = Some(model.into());
        for (declared, requested, expected) in [
            (json!(["low", "medium"]), "max", "medium"),
            (json!(["low", "HIGH"]), "high", "high"),
            (json!(["low", " HIGH ", "", "High", "none"]), "HIGH", "high"),
        ] {
            target
                .model_metadata
                .as_mut()
                .unwrap()
                .extensions
                .insert("reasoning_efforts".into(), declared);
            let mut request = AiRequest::new(model, vec![]);
            request.reasoning.target_control = Some(TargetThinkingControl::Effort {
                value: requested.into(),
            });
            let body = encode(&target, "bedrock-converse", request).unwrap().body;
            let native = &body["additionalModelRequestFields"];
            assert_eq!(native["thinking"]["type"], "adaptive");
            assert_eq!(native["output_config"]["effort"], expected);
        }
    }

    #[test]
    fn bedrock_claude_unsupported_thinking_never_allocates_a_manual_budget() {
        use stravia_protocol_contract::thinking::TargetThinkingControl;
        let mut target = provider();
        let model = "anthropic.claude-opus-4-6-v1";
        target.provider_id = "amazon-bedrock".into();
        target.model = Some(model.into());
        target.model_metadata.as_mut().unwrap().extensions.insert("capabilities".into(), json!({
            "thinking":{"supported":false,"types":{"adaptive":{"supported":false},"enabled":{"supported":false}}}
        }));
        for effort in ["high", "none"] {
            let mut request = AiRequest::new(model, vec![]);
            request.reasoning.target_control = Some(TargetThinkingControl::Effort {
                value: effort.into(),
            });
            request.generation.max_tokens = Some(1024);
            request.generation.temperature = Some(0.5);
            let body = encode(&target, "bedrock-converse", request).unwrap().body;
            assert!(
                body["additionalModelRequestFields"]
                    .get("thinking")
                    .is_none()
            );
            assert!(
                body["additionalModelRequestFields"]
                    .get("output_config")
                    .is_none()
            );
            assert_eq!(body["inferenceConfig"]["temperature"], 0.5);
            assert_eq!(body["inferenceConfig"]["maxTokens"], 1024);
        }
    }

    #[test]
    fn bedrock_nova_lite_emits_effort_and_omits_high_conflicts() {
        use stravia_protocol_contract::thinking::TargetThinkingControl;
        let mut target = provider();
        target.provider_id = "amazon-bedrock".into();
        for prefix in ["", "eu.", "global.", "jp.", "us."] {
            let model = format!("{prefix}amazon.nova-2-lite-v1:0");
            target.model = Some(model.clone());
            for effort in ["off", "none", "low", "medium", "high"] {
                let mut request = AiRequest::new(model.clone(), vec![]);
                request.reasoning.target_control = Some(TargetThinkingControl::Effort {
                    value: effort.into(),
                });
                request.generation.temperature = Some(0.5);
                request.generation.top_p = Some(0.9);
                request.parameters.top_k = Some(20);
                request.generation.max_tokens = Some(4096);
                let body = encode(&target, "bedrock-converse", request).unwrap().body;
                let native = &body["additionalModelRequestFields"];
                let expected = if matches!(effort, "none" | "off") {
                    json!({"type":"disabled"})
                } else {
                    json!({"type":"enabled","maxReasoningEffort":effort})
                };
                assert_eq!(native["reasoningConfig"], expected, "{model}/{effort}");
                let config = &body["inferenceConfig"];
                if effort == "high" {
                    for field in ["temperature", "topP", "topK", "top_k", "maxTokens"] {
                        for object in [config, native, &native["inferenceConfig"], &body] {
                            assert!(object.get(field).is_none(), "{model}/{field}");
                        }
                    }
                } else {
                    assert_eq!(config["temperature"], 0.5);
                    assert_eq!(config["topP"], 0.9);
                    assert_eq!(config["maxTokens"], 4096);
                }
            }
        }
    }

    #[test]
    fn deepseek_forced_tool_choice_disables_thinking_without_relaxing_choice() {
        let mut target = provider();
        target.provider_id = "deepseek".into();
        target.model = Some("deepseek-flash".into());
        for choice in [
            json!({"type": "function", "function": {"name": "respond"}}),
            json!("required"),
        ] {
            let mut request = thinking_tool_request(choice.clone());
            // Target and raw wire overrides must not re-enable thinking at egress.
            request
                .meta
                .vendor
                .egress
                .insert("thinking".into(), json!({"type": "enabled"}));
            request
                .meta
                .vendor
                .egress
                .insert("reasoning_effort".into(), json!("max"));
            let body = encode(&target, "openai-chat-completions", request)
                .unwrap()
                .body;
            assert_eq!(body["tool_choice"], choice);
            assert_eq!(body["tools"][0]["function"]["name"], "respond");
            assert_eq!(body["thinking"], json!({"type": "disabled"}));
            assert!(body.get("reasoning_effort").is_none(), "{body}");
        }
    }

    #[test]
    fn forced_tool_thinking_override_is_limited_to_deepseek_chat() {
        for (provider_id, protocol, choice, effort_pointer) in [
            (
                "deepseek",
                "openai-chat-completions",
                json!("auto"),
                "/reasoning_effort",
            ),
            (
                "deepseek",
                "openai-chat-completions",
                json!("none"),
                "/reasoning_effort",
            ),
            (
                "custom",
                "openai-chat-completions",
                json!("required"),
                "/reasoning_effort",
            ),
            (
                "deepseek",
                "open-responses",
                json!("required"),
                "/reasoning/effort",
            ),
        ] {
            let mut target = provider();
            target.provider_id = provider_id.into();
            let body = encode(&target, protocol, thinking_tool_request(choice.clone()))
                .unwrap()
                .body;
            assert_eq!(body["tool_choice"], choice);
            assert_eq!(body.pointer(effort_pointer), Some(&json!("high")), "{body}");
            assert_ne!(
                body.pointer("/thinking/type"),
                Some(&json!("disabled")),
                "{body}"
            );
        }
    }

    #[test]
    fn anthropic_omitted_limit_uses_native_model_metadata() {
        for max_tokens in [json!(128_000), json!(8192), json!(u32::MAX)] {
            let body = encode(
                &anthropic_provider(Some(max_tokens.clone())),
                "anthropic-messages",
                AiRequest::new("claude-sonnet-4-5", vec![]),
            )
            .unwrap()
            .body;
            assert_eq!(body["max_tokens"], max_tokens);
        }
    }

    #[test]
    fn anthropic_untrusted_model_metadata_falls_back_to_codec_default() {
        for metadata in [
            json!(0),
            json!(-1),
            json!(u32::MAX as u64 + 1),
            json!("128000"),
            json!(1.5),
            json!(null),
        ] {
            let body = encode(
                &anthropic_provider(Some(metadata.clone())),
                "anthropic-messages",
                AiRequest::new("claude-sonnet-4-5", vec![]),
            )
            .unwrap()
            .body;
            assert_eq!(body["max_tokens"], 64_000, "{metadata}");
        }
        let body = encode(
            &anthropic_provider(None),
            "anthropic-messages",
            AiRequest::new("claude-sonnet-4-5", vec![]),
        )
        .unwrap()
        .body;
        assert_eq!(body["max_tokens"], 64_000);

        let mut target = anthropic_provider(None);
        target.model_metadata = None;
        let body = encode(
            &target,
            "anthropic-messages",
            AiRequest::new("claude-sonnet-4-5", vec![]),
        )
        .unwrap()
        .body;
        assert_eq!(body["max_tokens"], 64_000);
    }

    #[test]
    fn anthropic_explicit_limit_is_capped_by_model_metadata() {
        for explicit in [2048, 200_000] {
            let mut request = AiRequest::new("claude-sonnet-4-5", vec![]);
            request.generation.max_tokens = Some(explicit);
            let body = encode(
                &anthropic_provider(Some(json!(128_000))),
                "anthropic-messages",
                request,
            )
            .unwrap()
            .body;
            assert_eq!(body["max_tokens"], explicit.min(128_000));
        }

        // 仅登记 context=8192（无 output）：显式大上限被钳制，且手动思考抬高同样不超过 8192
        let mut context_only = anthropic_provider(None);
        context_only.model_metadata = Some(ModelMetadata {
            extensions: BTreeMap::from([("limit".into(), json!({ "context": 8_192 }))]),
            ..Default::default()
        });

        let mut oversized = AiRequest::new("claude-sonnet-4-5", vec![]);
        oversized.generation.max_tokens = Some(24_000);
        let body = encode(&context_only, "anthropic-messages", oversized)
            .unwrap()
            .body;
        assert_eq!(body["max_tokens"], 8_192);

        let mut manual_thinking = AiRequest::new("claude-sonnet-4-5", vec![]);
        manual_thinking.generation.max_tokens = Some(4_096);
        manual_thinking.reasoning.target_control = Some(
            stravia_protocol_contract::thinking::TargetThinkingControl::Effort {
                value: "high".into(),
            },
        );
        let body = encode(&context_only, "anthropic-messages", manual_thinking)
            .unwrap()
            .body;
        let max_tokens = body["max_tokens"].as_u64().expect("max_tokens");
        assert!(
            max_tokens <= 8_192,
            "manual thinking must not exceed context_window: {body}"
        );
        let budget = body["thinking"]["budget_tokens"]
            .as_u64()
            .expect("thinking.budget_tokens");
        assert!(budget < max_tokens, "{body}");
    }

    #[test]
    fn native_model_output_limit_is_not_injected_into_other_protocols() {
        let mut target = provider();
        target
            .model_metadata
            .as_mut()
            .unwrap()
            .extensions
            .insert("max_tokens".into(), json!(128_000));
        let request = AiRequest::new(
            "model",
            vec![stravia_protocol_contract::protocol::ir::AiItem {
                role: stravia_protocol_contract::protocol::ir::Role::User,
                content: stravia_protocol_contract::protocol::ir::MessageContent::Text(
                    std::sync::Arc::new("hello".into()),
                ),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            }],
        );
        for (protocol, limit_pointer) in [
            ("openai-chat-completions", "/max_tokens"),
            ("open-responses", "/max_output_tokens"),
            ("google-gemini", "/generationConfig/maxOutputTokens"),
        ] {
            let body = encode(&target, protocol, request.clone()).unwrap().body;
            assert!(body.pointer(limit_pointer).is_none(), "{protocol}");
        }
    }

    #[test]
    fn compatible_sampling_requires_explicit_known_target_contract() {
        let mut target = provider();
        let mut request = AiRequest::new("model", vec![]);
        request.parameters.top_k = Some(0);
        request.parameters.min_p = Some(0.0);
        request.parameters.repetition_penalty = Some(0.0);

        let encoded = encode(&target, "openai-chat-completions", request.clone()).unwrap();
        assert_eq!(encoded.body["top_k"], 0);
        assert_eq!(encoded.body["min_p"], 0.0);
        assert_eq!(encoded.body["repetition_penalty"], 0.0);
        assert!(encoded.body.get("future_control").is_none());
        for provider_id in ["openai", "azure", "azure-cognitive-services"] {
            target.provider_id = provider_id.into();
            let body = encode(&target, "openai-chat-completions", request.clone())
                .unwrap()
                .body;
            assert!(body.get("top_k").is_none());
            assert!(body.get("min_p").is_none());
            assert!(body.get("repetition_penalty").is_none());
        }
        target.provider_id = "custom".into();
        target.base_url = "https://api.openai.com/v1".into();
        assert!(
            encode(&target, "openai-chat-completions", request.clone())
                .unwrap()
                .body
                .get("top_k")
                .is_none()
        );
        target.base_url = "https://compatible.example/v1".into();
        target.model_metadata = None;
        assert!(
            encode(&target, "openai-chat-completions", request)
                .unwrap()
                .body
                .get("top_k")
                .is_none()
        );
    }

    #[test]
    fn explicit_model_gates_do_not_enable_unknown_future_controls() {
        let mut target = provider();
        target.model_metadata.as_mut().unwrap().extensions.extend([
            ("compat".into(), json!({"supportsSamplingParams": false, "supportsPenaltyAndStopParams": false, "clampOutputToModelMax": true, "futureOptional": false})),
            ("limit".into(), json!({"output": 64})),
        ]);
        let mut request = AiRequest::new("model", vec![]);
        request.generation.temperature = Some(0.0);
        request.generation.top_p = Some(0.0);
        request.generation.presence_penalty = Some(0.0);
        request.generation.max_tokens = Some(100);
        request.parameters.top_k = Some(0);
        let body = encode(&target, "openai-chat-completions", request.clone())
            .unwrap()
            .body;
        assert!(body.get("temperature").is_none());
        assert!(body.get("top_p").is_none());
        assert!(body.get("top_k").is_none());
        assert!(body.get("presence_penalty").is_none());
        assert_eq!(body["max_tokens"], 64);
        request.generation.max_tokens = Some(0);
        assert_eq!(
            encode(&target, "openai-chat-completions", request)
                .unwrap()
                .body["max_tokens"],
            0
        );
    }

    #[test]
    fn compatible_logprobs_require_target_support_and_keep_zero_candidates() {
        let mut target = provider();
        let mut request = AiRequest::new("model", vec![]);
        request.parameters.logprobs = Some(0);
        let body = encode(&target, "openai-chat-completions", request.clone())
            .unwrap()
            .body;
        assert!(body.get("logprobs").is_none());
        assert!(body.get("top_logprobs").is_none());
        target
            .model_metadata
            .as_mut()
            .unwrap()
            .extensions
            .insert("supported_parameters".into(), json!(["logprobs"]));
        let body = encode(&target, "openai-chat-completions", request.clone())
            .unwrap()
            .body;
        assert_eq!(body["logprobs"], true);
        assert_eq!(body["top_logprobs"], 0);
        target.provider_id = "openai".into();
        target.model_metadata = None;
        let body = encode(&target, "openai-chat-completions", request)
            .unwrap()
            .body;
        assert_eq!(body["logprobs"], true);
        assert_eq!(body["top_logprobs"], 0);
    }

    #[test]
    fn official_reasoning_models_use_completion_cap_without_sampling() {
        let mut target = provider();
        target.provider_id = "openai".into();
        let mut request = AiRequest::new(
            "o3",
            vec![stravia_protocol_contract::protocol::ir::AiItem {
                role: stravia_protocol_contract::protocol::ir::Role::User,
                content: stravia_protocol_contract::protocol::ir::MessageContent::Text(
                    std::sync::Arc::new("hello".into()),
                ),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            }],
        );
        request.generation.max_tokens = Some(0);
        request.generation.temperature = Some(0.0);
        request.generation.top_p = Some(0.0);
        let body = encode(&target, "openai-chat-completions", request.clone())
            .unwrap()
            .body;
        assert_eq!(body["max_completion_tokens"], 0);
        assert!(body.get("max_tokens").is_none());
        assert!(body.get("temperature").is_none());
        assert!(body.get("top_p").is_none());
        request.generation.frequency_penalty = Some(0.0);
        request.generation.presence_penalty = Some(0.0);
        let body = encode(
            &target,
            &stravia_protocol_contract::protocol::ids::OPEN_RESPONSES_2026_04_24.to_string(),
            request,
        )
        .unwrap()
        .body;
        assert!(body.get("frequency_penalty").is_none());
        assert!(body.get("presence_penalty").is_none());
    }
}
