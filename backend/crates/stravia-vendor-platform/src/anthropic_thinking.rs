//! Host-native Anthropic thinking profile evaluation, effort/budget math, and
//! Anthropic Messages egress metadata injection.

use serde_json::{Map, Value, json};
use stravia_protocol_codec::codec::thinking::{
    ANTHROPIC_AUTO_OUTPUT_LIMIT_EGRESS_KEY, ANTHROPIC_CAPABILITIES_EGRESS_KEY,
    ANTHROPIC_EFFORTS_EGRESS_KEY, AnthropicModelFamily, AnthropicModelProfile,
    AnthropicThinkingCapabilities as CodecCaps, cap_anthropic_effort_at_high,
    fit_budget_within_auto_limit, manual_thinking_limits, parse_anthropic_effort,
    raise_explicit_max_tokens, static_budget_for_effort, supports_anthropic_message_threads,
};
use stravia_protocol_contract::protocol::ir::AiRequest;
use stravia_protocol_contract::thinking::{ThinkingLevel, effort_is_off};
use stravia_vendor_sdk::platform::{
    AnthropicThinkingCapabilities, AnthropicThinkingMathRequest, AnthropicThinkingProfile,
    EvaluateAnthropicThinkingInput, NormalizeAnthropicThinkingInput,
};
use stravia_vendor_sdk::{ErrorKind, PluginError, ProviderSnapshot};

const MIN_ANTHROPIC_THINKING_BUDGET: u64 = 1024;
const CLEAR_THINKING_EDIT: &str = "clear_thinking_20251015";

fn to_codec_caps(caps: &AnthropicThinkingCapabilities) -> CodecCaps {
    CodecCaps {
        thinking: caps.thinking,
        adaptive: caps.adaptive,
        enabled: caps.enabled,
        efforts: caps.efforts.clone(),
    }
}

fn from_codec_caps(caps: &CodecCaps) -> AnthropicThinkingCapabilities {
    AnthropicThinkingCapabilities {
        thinking: caps.thinking,
        adaptive: caps.adaptive,
        enabled: caps.enabled,
        efforts: caps.efforts.clone(),
    }
}

fn family_name(family: AnthropicModelFamily) -> &'static str {
    match family {
        AnthropicModelFamily::Opus => "opus",
        AnthropicModelFamily::Sonnet => "sonnet",
        AnthropicModelFamily::Haiku => "haiku",
        AnthropicModelFamily::Fable => "fable",
        AnthropicModelFamily::Mythos => "mythos",
    }
}

pub fn apply_anthropic_egress_metadata(provider: &ProviderSnapshot, request: &mut AiRequest) {
    request.normalize_parameters();
    if let Some(metadata) = provider.model_metadata.as_ref() {
        if let Some(caps) = metadata
            .extensions
            .get("capabilities")
            .or_else(|| metadata.extensions.get("anthropic_capabilities"))
            .filter(|value| value.is_object())
        {
            request
                .meta
                .vendor
                .egress
                .insert(ANTHROPIC_CAPABILITIES_EGRESS_KEY.into(), caps.clone());
        }
        if let Some(efforts) = metadata
            .extensions
            .get("reasoning_efforts")
            .filter(|value| value.is_array())
        {
            request
                .meta
                .vendor
                .egress
                .insert(ANTHROPIC_EFFORTS_EGRESS_KEY.into(), efforts.clone());
        }
    }
    if let Some(limit) = provider.hard_output_limit() {
        request.meta.vendor.egress.insert(
            stravia_protocol_codec::codec::thinking::ANTHROPIC_HARD_OUTPUT_LIMIT_EGRESS_KEY.into(),
            limit.into(),
        );
    }
    if request.generation.max_tokens.is_some() {
        return;
    }
    request.generation.max_tokens = Some(provider.output_budget(None));
    request.meta.vendor.egress.insert(
        ANTHROPIC_AUTO_OUTPUT_LIMIT_EGRESS_KEY.into(),
        Value::Bool(true),
    );
}

pub fn evaluate_anthropic_thinking(
    input: &EvaluateAnthropicThinkingInput,
) -> Result<AnthropicThinkingProfile, PluginError> {
    let codec_caps = if let Some(override_caps) = &input.capabilities_override {
        to_codec_caps(override_caps)
    } else {
        CodecCaps::from_wire_for_model(
            &input.model_id,
            input.raw_capabilities.as_ref(),
            input.declared_efforts.clone(),
        )
    };
    let profile = AnthropicModelProfile::new(&input.model_id, &codec_caps);
    let known = profile.known();
    Ok(AnthropicThinkingProfile {
        capabilities: from_codec_caps(&codec_caps),
        known_family: known.map(|(f, _)| family_name(f).to_owned()),
        known_revision: known.map(|(_, rev)| rev),
        is_recognized: profile.is_recognized(),
        accepts_prefill: profile.accepts_prefill(),
        adaptive_only: profile.adaptive_only(),
        supports_adaptive: profile.supports_adaptive(),
        adaptive_by_default: profile.adaptive_by_default(),
        always_on: profile.always_on(),
        between_tools: profile.between_tools(),
        disabled_requires_effort_cap: profile.disabled_requires_effort_cap(),
        forced_tool_use: profile.forced_tool_use(),
        supports_message_threads: supports_anthropic_message_threads(&input.model_id),
        has_known_effort_constraints: profile.has_known_effort_constraints(),
        efforts: profile.efforts().map(str::to_owned).collect(),
        discovery_efforts: profile.discovery_efforts(),
    })
}

pub fn anthropic_thinking_math(input: &AnthropicThinkingMathRequest) -> Result<Value, PluginError> {
    Ok(match input {
        AnthropicThinkingMathRequest::ClampEffort {
            model_id,
            capabilities,
            requested,
        } => {
            let codec_caps = to_codec_caps(capabilities);
            let profile = AnthropicModelProfile::new(model_id, &codec_caps);
            match profile.clamp_effort(requested) {
                Some(effort) => Value::String(effort.to_owned()),
                None => Value::Null,
            }
        }
        AnthropicThinkingMathRequest::ResolveEffort {
            model_id,
            capabilities,
            requested,
        } => {
            let codec_caps = to_codec_caps(capabilities);
            let profile = AnthropicModelProfile::new(model_id, &codec_caps);
            match profile.resolve_effort(requested) {
                Some(effort) => Value::String(effort.to_owned()),
                None => Value::Null,
            }
        }
        AnthropicThinkingMathRequest::StaticBudget {
            effort,
            fallback_level,
        } => {
            let fallback = fallback_level
                .as_deref()
                .and_then(|s| ThinkingLevel::from_wire(s).ok());
            json!(static_budget_for_effort(effort.as_deref(), fallback))
        }
        AnthropicThinkingMathRequest::RaiseExplicitMaxTokens { current, budget } => {
            json!(raise_explicit_max_tokens(*current, *budget))
        }
        AnthropicThinkingMathRequest::FitBudgetWithinAutoLimit { limit, budget } => {
            match fit_budget_within_auto_limit(*limit, *budget) {
                Some(v) => json!(v),
                None => Value::Null,
            }
        }
        AnthropicThinkingMathRequest::CapEffortAtHigh { effort } => {
            let normalized = parse_anthropic_effort(effort)
                .map(cap_anthropic_effort_at_high)
                .unwrap_or(effort.as_str());
            Value::String(normalized.to_owned())
        }
    })
}

fn parse_normalized_effort(value: &str) -> Option<&'static str> {
    parse_anthropic_effort(&value.trim().to_ascii_lowercase())
}

fn is_forced_tool_choice(object: &Map<String, Value>) -> bool {
    object
        .get("tool_choice")
        .and_then(|choice| choice.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|kind| matches!(kind, "any" | "tool"))
}

fn set_effort(object: &mut Map<String, Value>, effort: Option<&str>) {
    match effort {
        Some(effort) => {
            let config = object.entry("output_config").or_insert_with(|| json!({}));
            if let Some(config) = config.as_object_mut() {
                config.insert("effort".into(), Value::String(effort.into()));
            }
        }
        None => {
            if let Some(config) = object
                .get_mut("output_config")
                .and_then(Value::as_object_mut)
            {
                config.remove("effort");
                if config.is_empty() {
                    object.remove("output_config");
                }
            }
        }
    }
}

fn drop_clear_thinking(object: &mut Map<String, Value>) {
    let Some(management) = object
        .get_mut("context_management")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    if let Some(edits) = management.get_mut("edits").and_then(Value::as_array_mut) {
        edits.retain(|edit| edit.get("type").and_then(Value::as_str) != Some(CLEAR_THINKING_EDIT));
        if edits.is_empty() {
            object.remove("context_management");
        }
    }
}

fn sanitize_display(object: &mut Map<String, Value>) {
    let Some(thinking) = object.get_mut("thinking").and_then(Value::as_object_mut) else {
        return;
    };
    let display = match thinking.get("display").and_then(Value::as_str) {
        None => return,
        Some("summarized" | "auto" | "concise" | "detailed") => Some("summarized"),
        Some("omitted" | "none" | "disabled" | "hidden") => Some("omitted"),
        Some("updates") => Some("updates"),
        Some(_) => None,
    };
    match display {
        Some(display) => {
            thinking.insert("display".into(), Value::String(display.into()));
        }
        None => {
            thinking.remove("display");
        }
    }
}

/// Atomically normalize an encoded Anthropic Messages request body's `thinking`,
/// `output_config.effort`, `max_tokens`, `tool_choice`, and `context_management`
/// fields using host-owned model capability rules.
pub fn normalize_anthropic_thinking(
    input: &NormalizeAnthropicThinkingInput,
) -> Result<Value, PluginError> {
    let mut body = input.body.clone();
    let Some(object) = body.as_object_mut() else {
        return Ok(body);
    };
    sanitize_display(object);
    let Some(model) = object
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return Ok(body);
    };
    let caps = input
        .capabilities_override
        .as_ref()
        .map(to_codec_caps)
        .unwrap_or_default();
    let profile = AnthropicModelProfile::new(&model, &caps);
    let caps_empty = caps.thinking.is_none()
        && caps.adaptive.is_none()
        && caps.enabled.is_none()
        && caps.efforts.is_none();
    if !profile.is_recognized() && caps_empty {
        return Ok(body);
    }
    if !profile.is_recognized()
        && caps.thinking != Some(false)
        && caps.adaptive.is_none()
        && caps.enabled.is_none()
    {
        if let Some(efforts) = &caps.efforts {
            let requested = object
                .get("output_config")
                .and_then(|config| config.get("effort"))
                .and_then(Value::as_str);
            if requested.is_none() {
                if input.allow_default_effort {
                    let clamped = profile.clamp_effort("medium");
                    set_effort(object, clamped);
                }
            } else if requested.is_some_and(|value| !efforts.iter().any(|effort| effort == value)) {
                set_effort(object, None);
            }
        }
        return Ok(body);
    }
    if caps.thinking == Some(false) {
        object.remove("thinking");
        drop_clear_thinking(object);
        set_effort(object, None);
        return Ok(body);
    }

    let thinking = object.get("thinking").and_then(Value::as_object);
    let kind = thinking
        .and_then(|thinking| thinking.get("type"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let budget = thinking
        .and_then(|thinking| thinking.get("budget_tokens"))
        .and_then(Value::as_u64);
    let display = thinking
        .and_then(|thinking| thinking.get("display"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let requested = object
        .get("output_config")
        .and_then(|config| config.get("effort"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let default_effort = (input.allow_default_effort && requested.is_none()).then_some("medium");

    let mut forced = is_forced_tool_choice(object);
    if forced && !profile.forced_tool_use() {
        if let Some(choice) = object.get_mut("tool_choice").and_then(Value::as_object_mut) {
            choice.insert("type".into(), Value::String("auto".into()));
            choice.remove("name");
        }
        forced = false;
    }

    let effort = requested.as_deref().and_then(|value| {
        caps.efforts
            .as_ref()
            .filter(|efforts| efforts.iter().any(|candidate| candidate == value))
            .map(|_| value)
            .or_else(|| parse_normalized_effort(value))
    });
    let off = input.explicit_off
        || matches!(kind.as_deref(), Some("disabled" | "between_tools"))
        || requested.as_deref().is_some_and(effort_is_off);
    let on = !off && matches!(kind.as_deref(), Some("adaptive" | "enabled"));

    if off {
        let effort = effort.or(default_effort);
        let effort: Option<String> = if profile.always_on() {
            object.remove("thinking");
            Some("low".to_owned())
        } else if profile.between_tools() {
            object.insert("thinking".into(), json!({ "type": "between_tools" }));
            effort
                .and_then(parse_normalized_effort)
                .map(|value| cap_anthropic_effort_at_high(value).to_owned())
        } else {
            object.insert("thinking".into(), json!({ "type": "disabled" }));
            if profile.disabled_requires_effort_cap() {
                effort
                    .and_then(parse_normalized_effort)
                    .map(|value| cap_anthropic_effort_at_high(value).to_owned())
            } else {
                effort.map(str::to_owned)
            }
        };
        drop_clear_thinking(object);
        let clamped = effort
            .as_deref()
            .and_then(|value| profile.clamp_effort(value))
            .map(str::to_owned);
        set_effort(object, clamped.as_deref());
        return Ok(body);
    }

    if !on {
        if profile.adaptive_by_default() && kind.is_none() {
            let thinking = json!({
                "type": "adaptive",
                "display": display.as_deref().unwrap_or("summarized")
            });
            object.insert("thinking".into(), thinking);
        }
        let clamped = effort
            .or(default_effort)
            .and_then(|value| profile.clamp_effort(value))
            .map(str::to_owned);
        set_effort(object, clamped.as_deref());
        return Ok(body);
    }

    let manual = if !profile.supports_adaptive() {
        true
    } else if profile.adaptive_only() {
        false
    } else {
        kind.as_deref() == Some("enabled") && budget.is_some() && !forced
    };
    if manual && forced {
        object.remove("thinking");
        drop_clear_thinking(object);
        let clamped = effort
            .or(default_effort)
            .and_then(|value| profile.clamp_effort(value))
            .map(str::to_owned);
        set_effort(object, clamped.as_deref());
        return Ok(body);
    }

    if manual {
        let mut budget = budget
            .unwrap_or_else(|| static_budget_for_effort(effort, None) as u64)
            .max(MIN_ANTHROPIC_THINKING_BUDGET);
        if let Some(current) = object.get("max_tokens").and_then(Value::as_u64) {
            let (limit, fitted) = manual_thinking_limits(
                u32::try_from(current).unwrap_or(u32::MAX),
                u32::try_from(budget).unwrap_or(u32::MAX),
                input.auto_output_limit,
                input.hard_output_limit,
            )
            .ok_or_else(|| PluginError {
                kind: ErrorKind::Invalid,
                message: "Anthropic enabled thinking requires max_tokens greater than 1024".into(),
                upstream_status: None,
            })?;
            budget = u64::from(fitted);
            object.insert("max_tokens".into(), json!(limit));
        }
        let mut thinking = json!({ "type": "enabled", "budget_tokens": budget });
        if let Some(display) = display {
            thinking["display"] = Value::String(display);
        }
        object.insert("thinking".into(), thinking);
        let clamped = effort
            .or(default_effort)
            .and_then(|value| profile.clamp_effort(value))
            .map(str::to_owned);
        set_effort(object, clamped.as_deref());
    } else {
        let mut thinking = json!({ "type": "adaptive" });
        let display = display.or_else(|| profile.adaptive_only().then(|| "summarized".to_owned()));
        if let Some(display) = display {
            thinking["display"] = Value::String(display);
        }
        object.insert("thinking".into(), thinking);
        let clamped = effort
            .or(default_effort)
            .and_then(|value| profile.clamp_effort(value))
            .map(str::to_owned);
        set_effort(object, clamped.as_deref());
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;
    use stravia_vendor_sdk::ModelMetadata;

    use super::*;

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

    #[test]
    fn anthropic_output_limit_only_fills_absent_limits_from_trusted_metadata() {
        for explicit in [2048, 200_000] {
            let mut request = AiRequest::new("claude", vec![]);
            request.generation.max_tokens = Some(explicit);
            apply_anthropic_egress_metadata(
                &anthropic_provider(Some(json!(128_000))),
                &mut request,
            );
            assert_eq!(request.generation.max_tokens, Some(explicit));
        }

        for max_tokens in [1, 128_000, u32::MAX] {
            let mut request = AiRequest::new("claude", vec![]);
            apply_anthropic_egress_metadata(
                &anthropic_provider(Some(json!(max_tokens))),
                &mut request,
            );
            assert_eq!(request.generation.max_tokens, Some(max_tokens));
        }

        for metadata in [
            json!(0),
            json!(-1),
            json!(u32::MAX as u64 + 1),
            json!("128000"),
            json!(1.5),
            json!(null),
        ] {
            let mut request = AiRequest::new("claude", vec![]);
            apply_anthropic_egress_metadata(
                &anthropic_provider(Some(metadata.clone())),
                &mut request,
            );
            assert_eq!(request.generation.max_tokens, Some(64_000), "{metadata}");
        }

        let mut request = AiRequest::new("claude", vec![]);
        apply_anthropic_egress_metadata(&anthropic_provider(None), &mut request);
        assert_eq!(request.generation.max_tokens, Some(64_000));

        let mut request = AiRequest::new("claude", vec![]);
        request
            .meta
            .vendor
            .ingress
            .insert("maxOutputTokens".into(), json!(4096));
        apply_anthropic_egress_metadata(&anthropic_provider(Some(json!(128_000))), &mut request);
        assert_eq!(request.generation.max_tokens, Some(4096));
    }

    #[test]
    fn anthropic_hard_output_limit_falls_back_to_context_window_for_manual_thinking() {
        let mut provider = anthropic_provider(None);
        provider.model_metadata = Some(ModelMetadata {
            extensions: BTreeMap::from([("limit".into(), json!({ "context": 8_192 }))]),
            ..Default::default()
        });

        let mut request = AiRequest::new("claude-sonnet-4-5", vec![]);
        request.generation.max_tokens = Some(4_096);
        apply_anthropic_egress_metadata(&provider, &mut request);

        assert_eq!(
            request.meta.vendor.egress.get(
                stravia_protocol_codec::codec::thinking::ANTHROPIC_HARD_OUTPUT_LIMIT_EGRESS_KEY
            ),
            Some(&json!(8_192))
        );
        assert_eq!(request.generation.max_tokens, Some(4_096));
    }
}
