//! Shared OpenAI-compatible vendor thinking controls for Wasm vendor plugins.
//!
//! Effort is represented by the shared codec. Toggle-only and companion-toggle
//! vendors translate `TargetThinkingControl::Effort` (or canonical level) into
//! their upstream wire shapes at egress here on the guest side.

use serde_json::{Value, json};
use stravia_protocol_contract::protocol::ids::{
    OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1, ProtocolEndpoint,
};
use stravia_protocol_contract::protocol::ir::{AiRequest, Role};
use stravia_protocol_contract::thinking::{TargetThinkingControl, ThinkingLevel, effort_is_off};
use stravia_vendor_sdk::{DiscoveredModel, PluginError, ProviderSnapshot};

use crate::ensure_native_platform;

pub fn supports_all_models(vendor_id: &str) -> bool {
    vendor_is(
        vendor_id,
        &[
            "baseten",
            "deepseek",
            "xiaomi",
            "xiaomi-token-plan-sgp",
            "xiaomi-token-plan-cn",
            "xiaomi-token-plan-ams",
            "zai",
            "zai-coding-plan",
            "zhipuai",
            "zhipuai-coding-plan",
            "alibaba",
            "alibaba-cn",
            "alibaba-coding-plan",
            "alibaba-coding-plan-cn",
            "alibaba-token-plan",
            "alibaba-token-plan-cn",
        ],
    )
}

pub fn apply(
    vendor_id: &str,
    provider: &ProviderSnapshot,
    protocol: &str,
    request: &mut AiRequest,
) -> Result<(), PluginError> {
    let is_openai_compatible = matches!(protocol.trim(), "openai-compatible" | "openai")
        || ProtocolEndpoint::from_identifier(protocol)
            == Some(OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1);
    if !is_openai_compatible {
        return Ok(());
    }

    let model = provider.model.as_deref().unwrap_or_default();
    apply_compatible_control(vendor_id, model, request);
    prepare_reasoning_history(vendor_id, model, request);
    Ok(())
}

pub fn decorate_discovered_model(vendor_id: &str, model: &mut DiscoveredModel) {
    let cohere_reasoning = vendor_is(vendor_id, &["cohere"])
        && (contains_ascii_case_insensitive(&model.id, "reasoning")
            || model
                .capabilities
                .iter()
                .any(|capability| capability.eq_ignore_ascii_case("reasoning")));
    if (supports_all_models(vendor_id)
        || cohere_reasoning
        || toggle_profile(vendor_id, &model.id).is_some())
        && !model.metadata.contains_key("reasoning_efforts")
    {
        model
            .metadata
            .insert("reasoning_efforts".into(), json!(["none", "high"]));
        model
            .metadata
            .insert("reasoning_efforts_fallback".into(), json!(true));
    }
}

/// Normalize upstream discovery rows before publishing the persistent model contract.
pub fn source_metadata(
    object: &serde_json::Map<String, Value>,
) -> std::collections::BTreeMap<String, Value> {
    ensure_native_platform();
    stravia_vendor_sdk::platform::normalize_source_metadata(object).unwrap_or_default()
}

fn prepare_reasoning_history(vendor_id: &str, model: &str, request: &mut AiRequest) {
    if !(vendor_is(vendor_id, &["deepseek"]) || contains_ascii_case_insensitive(model, "deepseek"))
        || request.tools.as_ref().is_none_or(Vec::is_empty)
    {
        return;
    }

    // DeepSeek accepts empty reasoning, but rejects null from streamed terminal
    // deltas when it is replayed as a complete assistant message.
    for item in &mut request.items {
        if item.role != Role::Assistant {
            continue;
        }
        let meta = item.meta.get_or_insert_with(Default::default);
        if meta.object_extensions().is_some()
            && meta.get("reasoning_content").is_none_or(Value::is_null)
        {
            meta.insert_extension("reasoning_content", Value::String(String::new()))
                .expect("reasoning content is not reserved");
        }
    }
}

fn apply_compatible_control(vendor_id: &str, model: &str, request: &mut AiRequest) -> bool {
    let Some(profile) = toggle_profile(vendor_id, model) else {
        return false;
    };
    let enabled = match request.reasoning.target_control.as_ref() {
        Some(TargetThinkingControl::Hidden) => return false,
        Some(TargetThinkingControl::Effort { value }) => !effort_is_off(value),
        None => match request.reasoning.level {
            None => return false,
            Some(ThinkingLevel::Off) => false,
            Some(_) => true,
        },
    };
    let (key, value) = encode_toggle(profile, enabled);
    // Route-resolved control is authoritative over raw client extensions.
    request.meta.vendor.egress.insert(key.to_owned(), value);
    if !enabled || !profile.needs_effort_companion() {
        request.reasoning.target_control = None;
        request.reasoning.level = None;
    }
    true
}

fn encode_toggle(profile: ToggleProfile, enabled: bool) -> (&'static str, Value) {
    match profile {
        ToggleProfile::Thinking | ToggleProfile::ThinkingWithEffort => (
            "thinking",
            json!({"type": if enabled { "enabled" } else { "disabled" }}),
        ),
        ToggleProfile::PreservedThinking => (
            "thinking",
            if enabled {
                json!({"type": "enabled", "clear_thinking": false})
            } else {
                json!({"type": "disabled"})
            },
        ),
        ToggleProfile::EnableThinking => ("enable_thinking", Value::Bool(enabled)),
        ToggleProfile::ChatTemplateArgs => {
            ("chat_template_args", json!({"enable_thinking": enabled}))
        }
        ToggleProfile::ChatTemplateThinkingMode => (
            "chat_template_kwargs",
            json!({"thinking_mode": if enabled { "enabled" } else { "disabled" }}),
        ),
        ToggleProfile::AdaptiveThinking => (
            "thinking",
            json!({"type": if enabled { "adaptive" } else { "disabled" }}),
        ),
    }
}

#[derive(Clone, Copy)]
enum ToggleProfile {
    Thinking,
    ThinkingWithEffort,
    PreservedThinking,
    EnableThinking,
    ChatTemplateArgs,
    ChatTemplateThinkingMode,
    AdaptiveThinking,
}

impl ToggleProfile {
    fn needs_effort_companion(self) -> bool {
        matches!(
            self,
            Self::ThinkingWithEffort
                | Self::PreservedThinking
                | Self::EnableThinking
                | Self::ChatTemplateArgs
        )
    }
}

fn toggle_profile(vendor_id: &str, model: &str) -> Option<ToggleProfile> {
    // M3.1 Flash（含 M3-1 别名）使用 effort，不继承 M3 的纯开关协议。
    let name = model.rsplit('/').next().unwrap_or(model);
    if [
        "minimax-m3",
        "minimax-m3-free",
        "minimax-m3-preview",
        "minimax-m3@eu",
    ]
    .iter()
    .any(|id| name.eq_ignore_ascii_case(id))
    {
        // 这些分销商的 M3 用 reasoning_effort 表达档位，不可用纯开关替代。
        if vendor_is(
            vendor_id,
            &[
                "abliteratedllm",
                "fireworks-ai",
                "frogbot",
                "greenpt",
                "hyper",
                "kenari",
                "kilo",
                "llmgateway",
                "llmgateway-providers",
                "ollama-cloud",
                "requesty",
            ],
        ) {
            return None;
        }
        return if vendor_is(vendor_id, &["nvidia", "lilac"]) {
            Some(ToggleProfile::ChatTemplateThinkingMode)
        } else {
            Some(ToggleProfile::AdaptiveThinking)
        };
    }

    if vendor_is(vendor_id, &["baseten"])
        || (vendor_is(vendor_id, &["opencode", "opencode-go"])
            && (contains_ascii_case_insensitive(model, "kimi-k2-thinking")
                || contains_ascii_case_insensitive(model, "glm-4.6")))
    {
        return Some(ToggleProfile::ChatTemplateArgs);
    }

    if vendor_is(vendor_id, &["deepseek"]) {
        return Some(ToggleProfile::ThinkingWithEffort);
    }
    if vendor_is(
        vendor_id,
        &[
            "xiaomi",
            "xiaomi-token-plan-sgp",
            "xiaomi-token-plan-cn",
            "xiaomi-token-plan-ams",
        ],
    ) {
        return Some(ToggleProfile::Thinking);
    }

    if vendor_is(
        vendor_id,
        &["zai", "zai-coding-plan", "zhipuai", "zhipuai-coding-plan"],
    ) {
        return Some(ToggleProfile::PreservedThinking);
    }

    if vendor_is(
        vendor_id,
        &[
            "alibaba",
            "alibaba-cn",
            "alibaba-coding-plan",
            "alibaba-coding-plan-cn",
            "alibaba-token-plan",
            "alibaba-token-plan-cn",
        ],
    ) {
        return Some(ToggleProfile::EnableThinking);
    }

    None
}

fn vendor_is(vendor_id: &str, candidates: &[&str]) -> bool {
    candidates
        .iter()
        .any(|candidate| vendor_id.eq_ignore_ascii_case(candidate))
}

fn contains_ascii_case_insensitive(value: &str, needle: &str) -> bool {
    value
        .as_bytes()
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle.as_bytes()))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use stravia_protocol_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1;

    use super::*;

    fn provider(model: &str) -> ProviderSnapshot {
        ProviderSnapshot {
            provider_id: "test-provider".into(),
            channel: "default".into(),
            base_url: "https://upstream.test/v1".into(),
            protocol: OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1.to_string(),
            options: BTreeMap::new(),
            credentials: BTreeMap::new(),
            model: Some(model.into()),
            model_metadata: None,
            client_headers: Vec::new(),
            operation_metadata: BTreeMap::new(),
        }
    }

    #[test]
    fn deepseek_keeps_enabled_effort_and_clears_disabled_controls() {
        let p = provider("deepseek-v4-pro");
        for effort in ["low", "high", "max", "none", "off"] {
            let mut req = AiRequest::new("deepseek-v4-pro", Vec::new());
            let control = TargetThinkingControl::Effort {
                value: effort.into(),
            };
            let enabled = !matches!(effort, "none" | "off");
            let level = if enabled {
                ThinkingLevel::from_wire(effort).unwrap()
            } else {
                ThinkingLevel::Off
            };
            req.reasoning.level = Some(level);
            req.reasoning.target_control = Some(control.clone());
            apply("deepseek", &p, &p.protocol, &mut req).unwrap();
            assert_eq!(
                req.meta.vendor.egress["thinking"],
                json!({"type": if enabled { "enabled" } else { "disabled" }})
            );
            assert_eq!(req.reasoning.target_control, enabled.then_some(control));
            assert_eq!(req.reasoning.level, enabled.then_some(level));
        }
    }

    #[test]
    fn minimax_m3_distributors_preserve_declared_efforts() {
        for (vendor, model, effort) in [
            ("abliteratedllm", "minimax-m3", "low"),
            ("frogbot", "minimax-m3", "medium"),
            ("hyper", "minimax-m3", "high"),
            ("kenari", "minimax-m3", "none"),
            ("requesty", "minimax-m3", "max"),
            ("requesty", "minimax-m3@eu", "medium"),
            ("greenpt", "minimax-m3", "minimal"),
            ("llmgateway", "minimax-m3", "xhigh"),
            ("llmgateway-providers", "tencent/minimax-m3", "xhigh"),
            (
                "fireworks-ai",
                "accounts/fireworks/models/minimax-m3",
                "medium",
            ),
            ("kilo", "minimax/minimax-m3", "none"),
            ("ollama-cloud", "minimax-m3", "none"),
        ] {
            let p = provider(model);
            let mut req = AiRequest::new(model, Vec::new());
            let level = ThinkingLevel::from_wire(effort).unwrap();
            let control = TargetThinkingControl::Effort {
                value: effort.into(),
            };
            req.reasoning.level = Some(level);
            req.reasoning.target_control = Some(control.clone());
            apply(vendor, &p, &p.protocol, &mut req).unwrap();
            assert_eq!(
                req.reasoning.target_control,
                Some(control),
                "{vendor}/{model}"
            );
            assert_eq!(req.reasoning.level, Some(level));
            assert!(req.meta.vendor.egress.is_empty());
        }
    }

    #[test]
    fn minimax_m3_toggle_does_not_consume_flash_effort() {
        for vendor in ["minimax", "opencode", "nvidia", "lilac", "ollama-cloud"] {
            for model in [
                "MiniMax-M3",
                "minimax-m3-free",
                "minimax-m3-preview",
                "MiniMax-M3.1-Flash",
                "minimax-m3.1-flash-free",
                "minimax-m3-1-flash",
                "MiniMax-M3.1-Flash-Preview",
                "minimaxai/minimax-m3.1-flash",
            ] {
                let p = provider(model);
                let mut req = AiRequest::new(model, Vec::new());
                let control = TargetThinkingControl::Effort {
                    value: "max".into(),
                };
                req.reasoning.target_control = Some(control.clone());
                req.reasoning.level = Some(ThinkingLevel::Max);
                apply(vendor, &p, &p.protocol, &mut req).unwrap();
                if model.to_ascii_lowercase().contains("flash") || vendor == "ollama-cloud" {
                    assert!(req.meta.vendor.egress.is_empty(), "{vendor}/{model}");
                    assert_eq!(req.reasoning.target_control, Some(control));
                    assert_eq!(req.reasoning.level, Some(ThinkingLevel::Max));
                } else {
                    assert!(req.reasoning.target_control.is_none());
                    assert!(req.reasoning.level.is_none());
                    if matches!(vendor, "nvidia" | "lilac") {
                        assert_eq!(
                            req.meta.vendor.egress["chat_template_kwargs"]["thinking_mode"],
                            "enabled"
                        );
                    } else {
                        assert_eq!(req.meta.vendor.egress["thinking"]["type"], "adaptive");
                    }
                }
            }
        }
    }

    #[test]
    fn toggle_profiles_populate_egress_extensions() {
        let cases = [
            (
                "xiaomi",
                "mimo-v2-pro",
                "high",
                "thinking",
                json!({"type": "enabled"}),
                false,
            ),
            (
                "deepseek",
                "deepseek-v4",
                "none",
                "thinking",
                json!({"type": "disabled"}),
                false,
            ),
            (
                "zai",
                "glm-4.7",
                "high",
                "thinking",
                json!({"type": "enabled", "clear_thinking": false}),
                true,
            ),
            (
                "alibaba-cn",
                "qwen3.5-plus",
                "none",
                "enable_thinking",
                json!(false),
                false,
            ),
            (
                "baseten",
                "moonshotai/Kimi-K2.5",
                "high",
                "chat_template_args",
                json!({"enable_thinking": true}),
                true,
            ),
            (
                "opencode",
                "zai-coding-plan/glm-4.6",
                "off",
                "chat_template_args",
                json!({"enable_thinking": false}),
                false,
            ),
            (
                "nvidia",
                "minimax-m3",
                "high",
                "chat_template_kwargs",
                json!({"thinking_mode": "enabled"}),
                false,
            ),
            (
                "minimax",
                "MiniMax-M3",
                "high",
                "thinking",
                json!({"type": "adaptive"}),
                false,
            ),
        ];

        for (vendor_id, model, effort, key, expected, keeps_effort) in cases {
            let p = provider(model);
            let mut req = AiRequest::new(model, Vec::new());
            req.reasoning.target_control = Some(TargetThinkingControl::Effort {
                value: effort.into(),
            });
            apply(vendor_id, &p, &p.protocol, &mut req).unwrap();
            assert_eq!(
                req.meta.vendor.egress.get(key),
                Some(&expected),
                "{vendor_id}/{model}"
            );
            assert_eq!(
                req.reasoning.target_control.is_some(),
                keeps_effort,
                "{vendor_id}/{model}"
            );
        }
    }
}
