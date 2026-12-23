//! Anthropic `GET /v1/models` 返回的型号能力：发现阶段翻译成 Stravia 的模型元数据，
//! 推理阶段按同一份数据约束请求。接口覆盖模态、思考类型、effort 档位与
//! 上下文管理策略；其余型号规则见 `thinking.rs` 的静态回退。

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};
use stravia_vendor_sdk::{DiscoveredModel, ProviderSnapshot};

use crate::thinking;

/// 原样保存在 Provider Model 元数据扩展里的 `capabilities` 对象。推理时从
/// `ProviderSnapshot.model_metadata` 读回，避免每次请求再访问上游。
pub(crate) const METADATA_KEY: &str = "anthropic_capabilities";

pub(crate) const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
const CONTEXT_EDIT_KEYS: [&str; 2] = ["clear_thinking_20251015", "clear_tool_uses_20250919"];

/// 已知字段为 `None` 表示上游没有给出，调用方回退到静态规则。
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ModelCapabilities {
    pub thinking: Option<bool>,
    pub adaptive: Option<bool>,
    pub enabled: Option<bool>,
    /// 受支持的 effort 原生值；仅已知词表有顺序，`Some(空)` 表示不支持 effort。
    pub efforts: Option<Vec<String>>,
    /// `context_management.supported`。
    pub context_management: Option<bool>,
    pub per_turn_effort: Option<bool>,
    pub mid_conversation_system: Option<bool>,
    pub mid_conversation_tools: Option<bool>,
    /// 各上下文编辑策略是否受支持，键为编辑类型。
    pub context_edits: BTreeMap<&'static str, bool>,
}

impl ModelCapabilities {
    pub(crate) fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// 解析 `/v1/models` 条目里的原生 `capabilities` 对象。
    pub(crate) fn from_wire(capabilities: &Value) -> Self {
        Self::from_wire_with_efforts(capabilities, None)
    }

    fn from_wire_with_efforts(capabilities: &Value, efforts: Option<Vec<String>>) -> Self {
        let supported = |path: &str| {
            capabilities
                .pointer(&format!("{path}/supported"))
                .and_then(Value::as_bool)
        };
        let efforts = match supported("/effort") {
            Some(false) => Some(Vec::new()),
            Some(true) => efforts.or_else(|| {
                let levels = EFFORTS
                    .into_iter()
                    .filter(|level| supported(&format!("/effort/{level}")) == Some(true))
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                (!levels.is_empty()).then_some(levels)
            }),
            None => efforts,
        };
        Self {
            thinking: supported("/thinking"),
            adaptive: supported("/thinking/types/adaptive"),
            enabled: supported("/thinking/types/enabled"),
            efforts,
            context_management: supported("/context_management"),
            per_turn_effort: supported("/per_turn_effort"),
            mid_conversation_system: supported("/mid_conv_system"),
            mid_conversation_tools: supported("/mid_conv_tool_change"),
            context_edits: CONTEXT_EDIT_KEYS
                .into_iter()
                .filter_map(|key| Some((key, supported(&format!("/context_management/{key}"))?)))
                .collect(),
        }
    }

    /// 读取宿主在推理时传入的型号元数据；没有同步过发现数据时返回空能力。
    pub(crate) fn from_snapshot(provider: &ProviderSnapshot) -> Self {
        let Some(extensions) = provider
            .model_metadata
            .as_ref()
            .map(|metadata| &metadata.extensions)
        else {
            return Self::default();
        };
        // 标准模型声明是推理时的授权来源；显式空列表同样覆盖发现时的原生能力。
        // 旧手动预算型号和显式声明仅手动思考的未知型号在未声明 /effort/supported=true 时
        // 不把用于档位表暴露的 reasoning_efforts 泄漏为线上 output_config.effort。
        let declared_efforts = extensions
            .get("reasoning_efforts")
            .and_then(Value::as_array)
            .map(|efforts| {
                efforts
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|value| !stravia_protocol_contract::thinking::effort_is_off(value))
                    .map(str::to_owned)
                    .collect()
            });
        let raw = extensions.get(METADATA_KEY);
        stravia_vendor_common::ensure_native_platform();
        let shared = stravia_vendor_sdk::platform::evaluate_anthropic_thinking(
            &stravia_vendor_sdk::platform::EvaluateAnthropicThinkingInput {
                model_id: provider.model.as_deref().unwrap_or_default().to_owned(),
                raw_capabilities: raw.cloned(),
                declared_efforts,
                capabilities_override: None,
            },
        )
        .map(|profile| profile.capabilities)
        .unwrap_or_default();
        match raw {
            Some(capabilities) => {
                let mut caps = Self::from_wire_with_efforts(capabilities, shared.efforts);
                caps.thinking = shared.thinking;
                caps.adaptive = shared.adaptive;
                caps.enabled = shared.enabled;
                caps
            }
            None => Self {
                thinking: shared.thinking,
                adaptive: shared.adaptive,
                enabled: shared.enabled,
                efforts: shared.efforts,
                ..Self::default()
            },
        }
    }

    /// 型号声明不支持的上下文编辑（或整个上下文管理）必须从请求中移除，否则上游 400。
    fn rejects_context_edit(&self, kind: &str) -> bool {
        self.context_management == Some(false)
            || self
                .context_edits
                .iter()
                .any(|(key, supported)| *key == kind && !supported)
    }
}

/// 把发现到的能力翻译成 Stravia 元数据：思考类型与 effort 决定档位表，
/// `max_input_tokens` 提供 context，输入与结构化输出能力进入原生能力列表。
pub(crate) fn discovered_model(entry: &Value) -> Option<DiscoveredModel> {
    let id = entry.get("id").and_then(Value::as_str)?.trim();
    if id.is_empty() {
        return None;
    }
    // Messages 模型的文本输出不依赖共享目录是否已经收录新型号；可选输入只认原生能力。
    let image = entry
        .pointer("/capabilities/image_input/supported")
        .and_then(Value::as_bool)
        == Some(true);
    let pdf = entry
        .pointer("/capabilities/pdf_input/supported")
        .and_then(Value::as_bool)
        == Some(true);
    let mut input = Vec::with_capacity(1 + usize::from(image) + usize::from(pdf));
    input.push("text");
    if image {
        input.push("image");
    }
    if pdf {
        input.push("pdf");
    }
    let mut model = DiscoveredModel {
        id: id.to_owned(),
        display_name: entry
            .get("display_name")
            .and_then(Value::as_str)
            .unwrap_or(id)
            .to_owned(),
        family: None,
        selector: None,
        capabilities: vec!["infer".to_owned()],
        metadata: BTreeMap::from([(
            "modalities".into(),
            json!({"input": input, "output": ["text"]}),
        )]),
    };
    let max_input = entry.get("max_input_tokens").and_then(Value::as_u64);
    if max_input.is_some() {
        let mut limit = Map::new();
        if let Some(context) = max_input {
            limit.insert("context".into(), json!(context));
        }
        model.metadata.insert("limit".into(), Value::Object(limit));
    }
    // 原生 `max_tokens` 是该型号 `max_tokens` 参数的上限。Anthropic Messages
    // 必填该字段，推理时优先使用这里的型号上限；只接受正整数，未知型号由
    // 同时保留原生字段，运行时只消费有效规格 limit.output。
    if let Some(max_tokens) = entry
        .get("max_tokens")
        .and_then(Value::as_u64)
        .filter(|value| (1..=u64::from(u32::MAX)).contains(value))
    {
        model
            .metadata
            .entry("limit".to_owned())
            .or_insert(Value::Null)["output"] = max_tokens.into();
        model
            .metadata
            .insert("max_tokens".into(), json!(max_tokens));
    }
    let Some(capabilities) = entry.get("capabilities").filter(|value| value.is_object()) else {
        return Some(model);
    };
    let caps = ModelCapabilities::from_wire(capabilities);
    let flag = |path: &str| {
        capabilities
            .pointer(&format!("{path}/supported"))
            .and_then(Value::as_bool)
    };
    for (name, path) in [
        ("image_input", "/image_input"),
        ("structured_output", "/structured_outputs"),
        ("reasoning", "/thinking"),
    ] {
        if flag(path) == Some(true) {
            model.capabilities.push(name.to_owned());
        }
    }
    if let Some(efforts) = thinking::reasoning_efforts(id, &caps) {
        model
            .metadata
            .insert("reasoning_efforts".into(), Value::Array(efforts));
    }
    model
        .metadata
        .insert(METADATA_KEY.into(), capabilities.clone());
    Some(model)
}

/// 移除原生协议明确不支持的上下文编辑；不从模型元数据钳制输出预算。
pub(crate) fn constrain(object: &mut Map<String, Value>, caps: &ModelCapabilities) {
    let Some(management) = object
        .get_mut("context_management")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    if let Some(edits) = management.get_mut("edits").and_then(Value::as_array_mut) {
        edits.retain(|edit| {
            edit.get("type")
                .and_then(Value::as_str)
                .is_none_or(|kind| !caps.rejects_context_edit(kind))
        });
        if edits.is_empty() {
            object.remove("context_management");
        }
    } else if caps.context_management == Some(false) {
        object.remove("context_management");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opus_5_5() -> Value {
        json!({
            "thinking": {"supported": true, "types": {
                "adaptive": {"supported": true}, "enabled": {"supported": false}}},
            "effort": {
                "supported": true,
                "low": {"supported": true}, "medium": {"supported": true},
                "high": {"supported": true}, "xhigh": {"supported": true},
                "max": {"supported": true}},
            "image_input": {"supported": true},
            "structured_outputs": {"supported": true},
            "context_management": {
                "supported": true,
                "clear_thinking_20251015": {"supported": true},
                "clear_tool_uses_20250919": {"supported": false},
                "compact_20260112": null},
        })
    }

    #[test]
    fn wire_capabilities_are_parsed_and_unlisted_effort_levels_are_dropped() {
        let mut wire = opus_5_5();
        wire["effort"]["xhigh"] = json!(null);
        let caps = ModelCapabilities::from_wire(&wire);
        assert_eq!(caps.adaptive, Some(true));
        assert_eq!(caps.enabled, Some(false));
        assert_eq!(
            caps.efforts,
            Some(vec![
                "low".into(),
                "medium".into(),
                "high".into(),
                "max".into()
            ])
        );
        assert_eq!(
            caps.context_edits.get("clear_tool_uses_20250919"),
            Some(&false)
        );
        assert!(!caps.context_edits.contains_key("compact_20260112"));

        let unsupported = json!({"effort": {"supported": false}});
        assert_eq!(
            ModelCapabilities::from_wire(&unsupported).efforts,
            Some(Vec::new())
        );
        assert!(ModelCapabilities::from_wire(&json!({})).is_empty());
    }

    #[test]
    fn discovery_publishes_limits_effort_levels_and_raw_capabilities() {
        let model = discovered_model(&json!({
            "id": "claude-opus-5-5",
            "display_name": "Claude Opus 5.5",
            "max_input_tokens": 1_000_000,
            "max_tokens": 128_000,
            "capabilities": opus_5_5(),
        }))
        .unwrap();
        assert_eq!(
            model.metadata["limit"],
            json!({"context": 1_000_000, "output":128_000})
        );
        assert_eq!(model.metadata["max_tokens"], 128_000);
        // 思考常开的型号不提供 `none`（关闭）档。
        assert_eq!(
            model.metadata["reasoning_efforts"],
            json!(["low", "medium", "high", "xhigh", "max"])
        );
        assert_eq!(model.metadata[METADATA_KEY], opus_5_5());
        assert_eq!(
            model.capabilities,
            ["infer", "image_input", "structured_output", "reasoning"]
        );
    }

    #[test]
    fn discovery_declares_message_modalities_without_a_shared_catalog_entry() {
        for (capabilities, expected_input) in [
            (Value::Null, json!(["text"])),
            (
                json!({"image_input":{"supported":false},"pdf_input":{"supported":false}}),
                json!(["text"]),
            ),
            (
                json!({"image_input":{"supported":true},"pdf_input":{"supported":true}}),
                json!(["text", "image", "pdf"]),
            ),
        ] {
            let model = discovered_model(&json!({
                "id":"new-message-model", "capabilities": capabilities,
            }))
            .unwrap();
            assert_eq!(
                model.metadata.get("modalities"),
                Some(&json!({
                    "input": expected_input, "output": ["text"],
                }))
            );
        }
    }

    #[test]
    fn discovery_keeps_only_positive_native_output_limits() {
        for (wire, expected) in [
            (json!(64_000), Some(64_000)),
            (json!(1), Some(1)),
            (json!(u32::MAX), Some(u64::from(u32::MAX))),
            (json!(0), None),
            (json!(-1), None),
            (json!(64_000.5), None),
            (json!("64000"), None),
            (json!(u64::from(u32::MAX) + 1), None),
        ] {
            // 无 `capabilities` 的对象也走早退路径，输出上限仍必须保留。
            let model = discovered_model(&json!({"id": "m", "max_tokens": wire})).unwrap();
            assert_eq!(
                model.metadata.get("max_tokens").and_then(Value::as_u64),
                expected,
                "wire max_tokens {wire}"
            );
            assert_eq!(
                model
                    .metadata
                    .get("limit")
                    .and_then(|v| v["output"].as_u64()),
                expected
            );
        }
    }

    #[test]
    fn discovery_publishes_canonical_efforts_for_legacy_manual_budget_models() {
        let model = discovered_model(&json!({
            "id": "claude-sonnet-4-5",
            "display_name": "Claude Sonnet 4.5",
            "capabilities": {
                "thinking": {"supported": true, "types": {
                    "adaptive": {"supported": false}, "enabled": {"supported": true}}},
                "effort": {"supported": false},
            },
        }))
        .unwrap();
        assert_eq!(
            model.metadata["reasoning_efforts"],
            json!(["none", "minimal", "low", "medium", "high", "xhigh", "max"])
        );

        let opus_4_6 = discovered_model(&json!({
            "id": "claude-opus-4-6",
            "display_name": "Claude Opus 4.6",
            "capabilities": {
                "thinking": {"supported": true, "types": {
                    "adaptive": {"supported": true}, "enabled": {"supported": true}}},
                "effort": {
                    "supported": true,
                    "low": {"supported": true},
                    "medium": {"supported": true},
                    "high": {"supported": true},
                    "max": {"supported": true}
                },
            },
        }))
        .unwrap();
        assert_eq!(
            opus_4_6.metadata["reasoning_efforts"],
            json!(["none", "low", "medium", "high", "max"])
        );

        let plain = discovered_model(&json!({
            "id": "claude-haiku-3",
            "display_name": "Claude Haiku 3",
            "capabilities": {"thinking": {"supported": false, "types": {
                "adaptive": {"supported": false}, "enabled": {"supported": false}}}},
        }))
        .unwrap();
        assert!(!plain.metadata.contains_key("reasoning_efforts"));
    }

    #[test]
    fn requests_preserve_explicit_output_budget_and_constrain_native_context_strategies() {
        let caps = ModelCapabilities::from_wire(&opus_5_5());
        let mut body = json!({
            "max_tokens": 200_000,
            "context_management": {"edits": [
                {"type": "clear_thinking_20251015"},
                {"type": "clear_tool_uses_20250919"},
            ]},
        });
        constrain(body.as_object_mut().unwrap(), &caps);
        assert_eq!(body["max_tokens"], 200_000);
        assert_eq!(
            body["context_management"],
            json!({"edits": [{"type": "clear_thinking_20251015"}]})
        );

        let no_management =
            ModelCapabilities::from_wire(&json!({"context_management": {"supported": false}}));
        constrain(body.as_object_mut().unwrap(), &no_management);
        assert!(body.get("context_management").is_none());
        assert_eq!(body["max_tokens"], 200_000, "未知上限时不改动 max_tokens");
    }

    #[test]
    fn legacy_manual_model_snapshot_without_wire_capabilities_suppresses_effort_leak() {
        let mut extensions = std::collections::BTreeMap::new();
        extensions.insert(
            "reasoning_efforts".into(),
            json!(["none", "minimal", "low", "medium", "high", "xhigh", "max"]),
        );
        let provider = ProviderSnapshot {
            provider_id: "p1".into(),
            channel: "default".into(),
            base_url: "https://api.anthropic.com".into(),
            protocol: "anthropic-messages".into(),
            options: Default::default(),
            credentials: Default::default(),
            model: Some("claude-sonnet-4-5".into()),
            model_metadata: Some(stravia_vendor_sdk::ModelMetadata {
                extensions,
                ..Default::default()
            }),
            client_headers: Vec::new(),
            operation_metadata: Default::default(),
        };
        let caps = ModelCapabilities::from_snapshot(&provider);
        assert!(
            caps.efforts.is_none(),
            "legacy claude-sonnet-4-5 without /effort/supported=true must not inherit reasoning_efforts as wire efforts"
        );
    }
}
