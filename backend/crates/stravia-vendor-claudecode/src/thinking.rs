//! 把 codec 编码出的思考控制改写为目标 Claude 型号接受的形态。
//!
//! 思考规则评估与整段请求体归一化均原子委托给宿主
//! `stravia:platform/anthropic-thinking@2.0.0`，避免宿主更新型号规则后与旧插件产生
//! 半新半旧行为分裂；本模块仅保留 Claude Code 专有的 `per_turn_effort`、
//! `mid_conversation_tools` 与摘要意图保留入口。

use serde_json::{Map, Value, json};
#[cfg(test)]
use stravia_vendor_sdk::platform::cap_anthropic_effort_at_high;
use stravia_vendor_sdk::platform::{
    AnthropicThinkingCapabilities, AnthropicThinkingProfile, EvaluateAnthropicThinkingInput,
    NormalizeAnthropicThinkingInput, evaluate_anthropic_thinking, normalize_anthropic_thinking,
};

use crate::capabilities::ModelCapabilities;

#[cfg(test)]
const MIN_BUDGET: u64 = 1024;
#[cfg(test)]
const CLEAR_THINKING_EDIT: &str = "clear_thinking_20251015";

#[derive(Clone, Copy, Debug)]
pub(crate) struct NormalizeOptions {
    pub auto_output_limit: bool,
    pub hard_output_limit: Option<u32>,
    pub allow_default_effort: bool,
    pub explicit_off: bool,
}

impl Default for NormalizeOptions {
    fn default() -> Self {
        Self {
            auto_output_limit: false,
            hard_output_limit: None,
            allow_default_effort: true,
            explicit_off: false,
        }
    }
}

/// 目标型号的线上能力。共享规则统一委托给宿主 [`AnthropicThinkingProfile`]；
/// 本结构只补充 Claude Code 专有的 `per_turn_effort` 与 `mid_conversation_tools`。
pub(crate) struct ModelProfile<'a> {
    profile: AnthropicThinkingProfile,
    caps: &'a ModelCapabilities,
}

impl<'a> ModelProfile<'a> {
    /// 型号 ID 与发现数据都无法识别时返回 `None`，调用方应原样透传。
    pub(crate) fn new(model: &str, caps: &'a ModelCapabilities) -> Option<Self> {
        stravia_vendor_common::ensure_native_platform();
        let shared_caps = AnthropicThinkingCapabilities {
            thinking: caps.thinking,
            adaptive: caps.adaptive,
            enabled: caps.enabled,
            efforts: caps.efforts.clone(),
        };
        let profile = evaluate_anthropic_thinking(&EvaluateAnthropicThinkingInput {
            model_id: model.to_owned(),
            raw_capabilities: None,
            declared_efforts: None,
            capabilities_override: Some(shared_caps),
        })
        .ok()?;
        if !profile.is_recognized && caps.is_empty() {
            return None;
        }
        Some(Self { profile, caps })
    }

    pub(crate) fn of_request(
        object: &Map<String, Value>,
        caps: &'a ModelCapabilities,
    ) -> Option<Self> {
        Self::new(object.get("model").and_then(Value::as_str)?, caps)
    }

    pub(crate) fn accepts_prefill(&self) -> bool {
        self.profile.accepts_prefill
    }

    pub(crate) fn adaptive_only(&self) -> bool {
        self.profile.adaptive_only
    }

    fn adaptive_by_default(&self) -> bool {
        self.profile.adaptive_by_default
            || (self.profile.supports_adaptive
                && matches!(
                    (
                        self.profile.known_family.as_deref(),
                        self.profile.known_revision
                    ),
                    (Some("opus"), Some([4, 7..=8, 0])) | (Some("sonnet"), Some([4, 6, 0]))
                ))
    }

    pub(crate) fn per_turn_effort(&self) -> bool {
        self.caps.per_turn_effort.unwrap_or(matches!(
            (
                self.profile.known_family.as_deref(),
                self.profile.known_revision
            ),
            (Some("opus" | "sonnet" | "haiku"), Some([5, 5, 0]))
                | (Some("opus" | "sonnet"), Some([5, 6, 0]))
                | (Some("fable"), Some([5, 1, 0]))
                | (Some("fable" | "mythos"), Some([5, 2, 0]))
        ))
    }

    // 2.1.358 的 Sonnet 5 发送 system-clear-at，但不发送 tool-changes。
    // 两项能力允许目录独立覆盖；明确禁用 mid_conv_system 时两者都不发送。
    pub(crate) fn mid_conversation_system(&self) -> bool {
        self.caps.mid_conversation_system.unwrap_or_else(|| {
            self.mid_conversation_tools()
                || (self.profile.known_family.as_deref() == Some("sonnet")
                    && self.profile.known_revision == Some([5, 0, 0]))
        })
    }

    pub(crate) fn mid_conversation_tools(&self) -> bool {
        self.caps.mid_conversation_system != Some(false)
            && self.caps.mid_conversation_tools.unwrap_or(matches!(
                (
                    self.profile.known_family.as_deref(),
                    self.profile.known_revision
                ),
                (Some("opus"), Some([4, 8, 0] | [5, 0, 0] | [5, 5..=6, 0]))
                    | (Some("sonnet"), Some([5, 1, 0] | [5, 5..=6, 0]))
                    | (Some("haiku"), Some([5, 0, 0] | [5, 5, 0]))
                    | (Some("fable" | "mythos"), Some([5, 0..=2, 0]))
                    | (Some("fable"), Some([5, 3..=4, 0]))
            ))
    }

    // 只补充实测与共享默认值不同的 CLI 档位，不改变显式预算、关闭或目录限制。
    fn cli_effort(&self) -> Option<&'static str> {
        let value = match (
            self.profile.known_family.as_deref(),
            self.profile.known_revision,
        ) {
            (Some("opus"), Some([4, 7, 0])) => "xhigh",
            (Some("opus"), Some([4, 5, 0] | [4, 8, 0] | [5, 0, 0]))
            | (Some("sonnet"), Some([4, 6, 0] | [5, 0..=1, 0]))
            | (Some("haiku"), Some([5, 0, 0]))
            | (Some("fable" | "mythos"), Some([5, 0..=1, 0]))
            | (Some("fable"), Some([5, 3..=4, 0])) => "high",
            _ => return None,
        };
        self.caps
            .efforts
            .as_ref()
            .is_none_or(|efforts| efforts.iter().any(|e| e == value))
            .then_some(value)
    }
}

/// 发现阶段发布模型支持的规范 effort 列表（含可关闭型号的 `none` 及旧手动预算型号的规范阶梯）。
pub(crate) fn reasoning_efforts(model_id: &str, caps: &ModelCapabilities) -> Option<Vec<Value>> {
    if caps.thinking == Some(false) || caps.efforts.is_none() {
        return None;
    }
    stravia_vendor_common::ensure_native_platform();
    let shared_caps = AnthropicThinkingCapabilities {
        thinking: caps.thinking,
        adaptive: caps.adaptive,
        enabled: caps.enabled,
        efforts: caps.efforts.clone(),
    };
    let profile = evaluate_anthropic_thinking(&EvaluateAnthropicThinkingInput {
        model_id: model_id.to_owned(),
        raw_capabilities: None,
        declared_efforts: None,
        capabilities_override: Some(shared_caps),
    })
    .ok()?;
    Some(
        profile
            .discovery_efforts
            .into_iter()
            .map(Value::String)
            .collect(),
    )
}

/// The CLI accepts an omitted or summarized thinking transcript, not canonical
/// summary verbosity names.
pub(crate) fn summary_display(
    summary: &stravia_protocol_contract::protocol::ir::ReasoningSummary,
) -> &'static str {
    use stravia_protocol_contract::protocol::ir::ReasoningSummary;
    match summary {
        ReasoningSummary::None => "omitted",
        ReasoningSummary::Auto | ReasoningSummary::Concise | ReasoningSummary::Detailed => {
            "summarized"
        }
    }
}

/// Preserve explicit summary-only intent when reasoning is on by default.
pub(crate) fn preserve_implicit_summary_intent(
    body: &mut Value,
    caps: &ModelCapabilities,
    display: Option<&str>,
) {
    let Some(display) = display else { return };
    let Some(object) = body.as_object_mut() else {
        return;
    };
    if !object.contains_key("thinking")
        && ModelProfile::of_request(object, caps)
            .is_some_and(|profile| profile.adaptive_by_default())
        && caps.thinking != Some(false)
    {
        object.insert(
            "thinking".into(),
            json!({"type": "adaptive", "display": display}),
        );
    }
}

/// 原子委托宿主归一化 `thinking`、`output_config.effort`、显式 `max_tokens` 与
/// 强制 `tool_choice`，使请求落在目标型号的接受范围内。
pub(crate) fn normalize(
    object: &mut Map<String, Value>,
    caps: &ModelCapabilities,
    options: NormalizeOptions,
) -> Result<(), String> {
    stravia_vendor_common::ensure_native_platform();
    let shared_caps = AnthropicThinkingCapabilities {
        thinking: caps.thinking,
        adaptive: caps.adaptive,
        enabled: caps.enabled,
        efforts: caps.efforts.clone(),
    };
    if options.allow_default_effort
        && !options.explicit_off
        && caps.thinking != Some(false)
        && object.get("thinking").is_none_or(|t| {
            t.get("type").and_then(Value::as_str) == Some("adaptive")
                && t.get("budget_tokens").is_none()
        })
        && object
            .get("output_config")
            .is_none_or(|config| config.get("effort").is_none())
        && let Some(profile) = ModelProfile::of_request(object, caps)
    {
        if profile.adaptive_by_default() && !profile.profile.adaptive_by_default {
            object
                .entry("thinking")
                .or_insert_with(|| json!({"type":"adaptive"}));
        }
        if let Some(effort) = profile.cli_effort()
            && let Some(config) = object
                .entry("output_config")
                .or_insert_with(|| json!({}))
                .as_object_mut()
        {
            config.insert("effort".into(), effort.into());
        }
    }
    let body = Value::Object(std::mem::take(object));
    let normalized = normalize_anthropic_thinking(&NormalizeAnthropicThinkingInput {
        body,
        capabilities_override: Some(shared_caps),
        auto_output_limit: options.auto_output_limit,
        hard_output_limit: options.hard_output_limit,
        allow_default_effort: options.allow_default_effort,
        explicit_off: options.explicit_off,
    })
    .map_err(|err| err.message)?;
    if let Value::Object(map) = normalized {
        *object = map;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use stravia_protocol_codec::codec::thinking::ANTHROPIC_OUTPUT_BUFFER;

    const OUTPUT_BUFFER: u64 = ANTHROPIC_OUTPUT_BUFFER as u64;

    #[test]
    fn canonical_summary_maps_to_official_display_and_preserves_implicit_intent() {
        use stravia_protocol_contract::protocol::ir::ReasoningSummary;
        for (summary, expected) in [
            (ReasoningSummary::None, "omitted"),
            (ReasoningSummary::Auto, "summarized"),
            (ReasoningSummary::Concise, "summarized"),
            (ReasoningSummary::Detailed, "summarized"),
        ] {
            let display = summary_display(&summary);
            assert_eq!(display, expected);
            let mut body = json!({"model":"claude-opus-5-5","max_tokens":1024});
            preserve_implicit_summary_intent(
                &mut body,
                &ModelCapabilities::default(),
                Some(display),
            );
            normalize(
                body.as_object_mut().unwrap(),
                &ModelCapabilities::default(),
                NormalizeOptions::default(),
            )
            .unwrap();
            assert_eq!(
                body["thinking"],
                json!({"type":"adaptive","display":expected})
            );
        }
        let mut body = json!({"model":"claude-opus-5-5","thinking":{"type":"disabled"}});
        preserve_implicit_summary_intent(&mut body, &ModelCapabilities::default(), Some("omitted"));
        assert_eq!(body["thinking"], json!({"type":"disabled"}));
    }

    fn run(model: &str, extra: Value) -> Value {
        run_with(model, extra, &ModelCapabilities::default())
    }

    /// 未配置输出上限的请求体：`max_tokens` 缺省。
    fn run_with(model: &str, extra: Value, caps: &ModelCapabilities) -> Value {
        let mut body = json!({
            "model": model,
            "messages": [{"role": "user", "content": "hi"}],
        });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        normalize(
            body.as_object_mut().unwrap(),
            caps,
            NormalizeOptions::default(),
        )
        .unwrap();
        body
    }

    fn run_with_limit(
        model: &str,
        max_tokens: u64,
        extra: Value,
        caps: &ModelCapabilities,
    ) -> Value {
        let mut extra = extra;
        extra["max_tokens"] = json!(max_tokens);
        run_with(model, extra, caps)
    }

    fn adaptive(effort: &str) -> Value {
        json!({"thinking": {"type": "adaptive"}, "output_config": {"effort": effort}})
    }

    #[test]
    fn haiku_five_five_preserves_adaptive_effort_and_limits_disabled_effort() {
        stravia_vendor_common::ensure_native_platform();
        for effort in crate::capabilities::EFFORTS {
            let body = run_with_limit(
                "claude-haiku-5-5",
                128_000,
                adaptive(effort),
                &ModelCapabilities::default(),
            );
            assert_eq!(body["thinking"]["type"], "adaptive");
            assert!(body["thinking"].get("budget_tokens").is_none());
            assert_eq!(body["output_config"]["effort"], effort);
            assert_eq!(body["max_tokens"], 128_000);
            let off = run(
                "claude-haiku-5-5",
                json!({
                    "thinking":{"type":"disabled"}, "output_config":{"effort":effort}
                }),
            );
            assert_eq!(off["thinking"]["type"], "disabled");
            assert_eq!(
                off["output_config"]["effort"],
                cap_anthropic_effort_at_high(effort)
            );
        }
        let old = run("claude-haiku-4-5", adaptive("medium"));
        assert_eq!(old["thinking"]["type"], "enabled");
        assert!(old.get("output_config").is_none());
        let mut implicit = json!({"model":"claude-haiku-5-5"});
        preserve_implicit_summary_intent(
            &mut implicit,
            &ModelCapabilities::default(),
            Some("omitted"),
        );
        normalize(
            implicit.as_object_mut().unwrap(),
            &ModelCapabilities::default(),
            NormalizeOptions {
                auto_output_limit: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            implicit["thinking"],
            json!({"type":"adaptive","display":"omitted"})
        );
    }

    #[test]
    fn revision_parsing_ignores_date_suffixes() {
        let parse = |model: &str| {
            let empty = ModelCapabilities::default();
            let profile = ModelProfile::new(model, &empty)?;
            Some((
                profile.profile.known_family?,
                profile.profile.known_revision?,
            ))
        };
        assert_eq!(parse("claude-opus-5-5"), Some(("opus".into(), [5, 5, 0])));
        assert_eq!(parse("claude-opus-4.8"), Some(("opus".into(), [4, 8, 0])));
        assert_eq!(
            parse("claude-opus-4-1-20250805"),
            Some(("opus".into(), [4, 1, 0]))
        );
        assert_eq!(
            parse("claude-3-opus-20240229"),
            Some(("opus".into(), [0, 0, 0]))
        );
        assert!(parse("claude-mythos-preview").is_none());
        assert!(parse("gpt-5").is_none());
    }

    #[test]
    fn adaptive_only_models_turn_budgets_into_effort_and_summarized_display() {
        let body = run(
            "claude-opus-4-7",
            json!({"thinking": {"type": "enabled", "budget_tokens": 8192}}),
        );
        assert_eq!(
            body["thinking"],
            json!({"type": "adaptive", "display": "summarized"})
        );
        assert_eq!(body["output_config"]["effort"], "medium");

        let body = run(
            "claude-sonnet-5",
            json!({"thinking": {"type": "adaptive", "display": "omitted"}, "output_config": {"effort": "xhigh"}}),
        );
        assert_eq!(
            body["thinking"],
            json!({"type": "adaptive", "display": "omitted"})
        );
        assert_eq!(body["output_config"]["effort"], "xhigh");

        // 4.6 不默认请求摘要，且客户端明确的预算原样保留。
        let body = run("claude-opus-4-6", adaptive("low"));
        assert_eq!(body["thinking"], json!({"type": "adaptive"}));
        let body = run(
            "claude-opus-4-6",
            json!({"thinking": {"type": "enabled", "budget_tokens": 3000}}),
        );
        assert_eq!(body["thinking"]["budget_tokens"], 3000);
    }

    #[test]
    fn manual_only_models_turn_effort_into_budget() {
        let body = run("claude-sonnet-4-5", adaptive("high"));
        assert_eq!(
            body["thinking"],
            json!({"type": "enabled", "budget_tokens": 16384})
        );
        assert!(
            body.get("max_tokens").is_none(),
            "thinking budget must not become an output limit"
        );
        assert!(
            body.get("output_config").is_none(),
            "no effort on Sonnet 4.5"
        );

        // Opus 4.5 的 effort 与预算并存，超出其档位的取最高受支持档。
        let body = run("claude-opus-4-5-20251101", adaptive("max"));
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["output_config"]["effort"], "high");

        // `Enabled` 没有预算时补最小预算。
        let body = run("claude-haiku-4-5", json!({"thinking": {"type": "enabled"}}));
        assert_eq!(body["thinking"]["budget_tokens"], 1024);
    }

    #[test]
    fn normalize_does_not_invent_an_output_limit() {
        // 客户端给出预算但没有输出上限：预算原样发送，不补 max_tokens。
        // 必填回退属于编码器，normalize 不重新发明默认值。
        let body = run_with(
            "claude-sonnet-4-5",
            json!({"thinking":{"type":"enabled","budget_tokens":16000}}),
            &caps(false, true, &[]),
        );
        assert_eq!(body["thinking"]["budget_tokens"], 16000);
        assert!(body.get("max_tokens").is_none());
    }

    #[test]
    fn explicit_output_limit_keeps_room_above_the_thinking_budget() {
        let mut body = json!({"model":"claude-sonnet-4-5", "max_tokens":32000,
            "thinking":{"type":"enabled","budget_tokens":32768}});
        normalize(
            body.as_object_mut().unwrap(),
            &caps(false, true, &[]),
            NormalizeOptions {
                hard_output_limit: Some(32_000),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(body["max_tokens"], 32_000);
        assert_eq!(body["thinking"]["budget_tokens"], 28_000);

        // 显式上限低于预算加正文缓冲时抬高到下限。
        let body = run_with_limit(
            "claude-sonnet-4-5",
            2048,
            json!({"thinking":{"type":"enabled","budget_tokens":16000}}),
            &caps(false, true, &[]),
        );
        assert_eq!(body["thinking"]["budget_tokens"], 16000);
        assert_eq!(body["max_tokens"], 16000 + OUTPUT_BUFFER);

        // 已足够的显式上限不改动。
        let body = run_with_limit(
            "claude-haiku-4-5",
            64000,
            json!({"thinking": {"type": "enabled"}}),
            &ModelCapabilities::default(),
        );
        assert_eq!(body["thinking"]["budget_tokens"], 1024);
        assert_eq!(body["max_tokens"], 64000);

        // 恰好等于下限时保持原值。
        let body = run_with_limit(
            "claude-sonnet-4-5",
            16000 + OUTPUT_BUFFER,
            json!({"thinking":{"type":"enabled","budget_tokens":16000}}),
            &caps(false, true, &[]),
        );
        assert_eq!(body["max_tokens"], 16000 + OUTPUT_BUFFER);
    }

    #[test]
    fn automatic_output_limit_is_kept_and_the_budget_fits_below_it() {
        let auto_opts = NormalizeOptions {
            auto_output_limit: true,
            ..Default::default()
        };
        // 发现到的型号上限：预算超出时压到上限内，并保留正文缓冲。
        let mut body = json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 32000,
            "thinking": {"type": "enabled", "budget_tokens": 63000},
        });
        normalize(
            body.as_object_mut().unwrap(),
            &caps(false, true, &[]),
            auto_opts,
        )
        .unwrap();
        assert_eq!(body["max_tokens"], 32000);
        assert_eq!(body["thinking"]["budget_tokens"], 32000 - OUTPUT_BUFFER);

        // 预算已能放下时原样保留。
        let mut body = json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 32000,
            "thinking": {"type": "enabled", "budget_tokens": 16000},
        });
        normalize(
            body.as_object_mut().unwrap(),
            &caps(false, true, &[]),
            auto_opts,
        )
        .unwrap();
        assert_eq!(body["max_tokens"], 32000);
        assert_eq!(body["thinking"]["budget_tokens"], 16000);

        // 上限放不下缓冲加最小预算时保留最小合法预算，而不是抬高上限。
        let mut body = json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 3000,
            "thinking": {"type": "enabled", "budget_tokens": 16000},
        });
        normalize(
            body.as_object_mut().unwrap(),
            &caps(false, true, &[]),
            auto_opts,
        )
        .unwrap();
        assert_eq!(body["max_tokens"], 3000);
        assert_eq!(body["thinking"]["budget_tokens"], MIN_BUDGET);

        // 上限无法容纳最小预算时明确失败，不能静默关闭思考或抬高上限。
        let mut body = json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": MIN_BUDGET,
            "thinking": {"type": "adaptive"},
        });
        assert!(
            normalize(
                body.as_object_mut().unwrap(),
                &caps(false, true, &[]),
                auto_opts,
            )
            .is_err()
        );
    }

    #[test]
    fn switching_thinking_off_follows_each_model_generation() {
        let off = json!({"thinking": {"type": "disabled"}});
        for model in [
            "claude-opus-5-5",
            "claude-fable-5",
            "claude-fable-5-2",
            "claude-mythos-5-1",
        ] {
            let body = run(model, off.clone());
            assert!(body.get("thinking").is_none(), "{model} cannot be disabled");
            assert_eq!(body["output_config"]["effort"], "low");
        }
        let body = run(
            "claude-sonnet-5-5",
            json!({"thinking": {"type": "disabled"}, "output_config": {"effort": "max"}}),
        );
        assert_eq!(body["thinking"], json!({"type": "between_tools"}));
        assert_eq!(body["output_config"]["effort"], "high");
        let body = run(
            "claude-opus-5",
            json!({"thinking": {"type": "disabled"}, "output_config": {"effort": "xhigh"}}),
        );
        assert_eq!(body["thinking"], json!({"type": "disabled"}));
        assert_eq!(body["output_config"]["effort"], "high");
        for model in ["claude-opus-4-8", "claude-sonnet-5", "claude-haiku-4-5"] {
            assert_eq!(
                run(model, off.clone())["thinking"],
                json!({"type": "disabled"})
            );
        }
    }

    #[test]
    fn effort_none_means_off_and_is_never_sent() {
        let body = run("claude-opus-4-7", adaptive("none"));
        assert_eq!(body["thinking"], json!({"type": "disabled"}));
        assert!(body.get("output_config").is_none());
    }

    #[test]
    fn effort_is_clamped_to_the_model_ladder() {
        assert_eq!(
            run("claude-opus-4-6", adaptive("xhigh"))["output_config"]["effort"],
            "high"
        );
        assert_eq!(
            run("claude-opus-4-6", adaptive("max"))["output_config"]["effort"],
            "max"
        );
        assert_eq!(
            run("claude-opus-5", adaptive("minimal"))["output_config"]["effort"],
            "low"
        );
        assert!(
            run("claude-opus-5", adaptive("adaptive"))
                .get("output_config")
                .is_none()
        );
        // 未设置思考、只有 effort 时同样按档位处理。
        let body = run(
            "claude-haiku-4-5",
            json!({"output_config": {"effort": "low"}}),
        );
        assert!(body.get("output_config").is_none());
    }

    #[test]
    fn forced_tool_choice_never_meets_incompatible_thinking() {
        let forced = |extra: Value| {
            let mut extra = extra;
            extra["tool_choice"] = json!({"type": "tool", "name": "read"});
            extra
        };
        // 不支持强制工具调用的型号降级为 auto，思考保持。
        let body = run("claude-opus-5-5", forced(adaptive("high")));
        assert_eq!(body["tool_choice"], json!({"type": "auto"}));
        assert_eq!(body["thinking"]["type"], "adaptive");
        // 手动预算与强制工具互斥：能换自适应就换，否则去掉思考。
        let manual = json!({"thinking": {"type": "enabled", "budget_tokens": 2048}});
        let body = run("claude-opus-4-6", forced(manual.clone()));
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["tool_choice"]["type"], "tool");
        let body = run(
            "claude-sonnet-4-5",
            forced(json!({
                "thinking": {"type": "enabled", "budget_tokens": 2048},
                "context_management": {"edits": [{"type": CLEAR_THINKING_EDIT, "keep": "all"}]}
            })),
        );
        assert!(body.get("thinking").is_none());
        assert!(body.get("context_management").is_none());
        // 自适应思考允许强制工具调用。
        let body = run("claude-opus-5", forced(adaptive("high")));
        assert_eq!(body["tool_choice"]["type"], "tool");
        assert_eq!(body["thinking"]["type"], "adaptive");
    }

    #[test]
    fn display_only_carries_values_anthropic_accepts() {
        // 回归：open-responses 的 `reasoning.summary: "auto"` 被当作 display 发出，上游 400。
        let with = |model: &str, display: &str| {
            run(
                model,
                json!({"thinking": {"type": "adaptive", "display": display}, "output_config": {"effort": "low"}}),
            )["thinking"]
                .clone()
        };
        for summary in ["auto", "concise", "detailed", "summarized"] {
            assert_eq!(
                with("claude-opus-5-5", summary),
                json!({"type": "adaptive", "display": "summarized"})
            );
        }
        assert_eq!(
            with("claude-opus-5-5", "omitted"),
            json!({"type": "adaptive", "display": "omitted"})
        );
        // 无法表示的取值被丢弃，Opus 4.6 没有默认摘要，因此不带 display。
        assert_eq!(
            with("claude-opus-4-6", "updates"),
            json!({"type": "adaptive", "display":"updates"})
        );
        // 型号未识别时同样清洗，display 属于协议层约束。
        assert_eq!(
            with("some-proxy-model", "auto"),
            json!({"type": "adaptive", "display": "summarized"})
        );
    }

    fn caps(adaptive: bool, enabled: bool, efforts: &[&'static str]) -> ModelCapabilities {
        ModelCapabilities {
            thinking: Some(adaptive || enabled),
            adaptive: Some(adaptive),
            enabled: Some(enabled),
            efforts: Some(efforts.iter().map(|effort| (*effort).to_owned()).collect()),
            ..ModelCapabilities::default()
        }
    }

    #[test]
    fn discovered_capabilities_cover_models_the_static_table_does_not_know() {
        // 型号 ID 无法识别，仅凭 /v1/models 数据即可正确改写。
        let body = run_with(
            "claude-nova-1",
            json!({"thinking": {"type": "enabled", "budget_tokens": 8192}, "temperature": 0}),
            &caps(true, false, &["low", "high"]),
        );
        assert_eq!(body["thinking"]["type"], "adaptive");
        // 预算 8192 对应 medium，钳到型号最高不超过它的档位 low。
        assert_eq!(body["output_config"]["effort"], "low");
        let body = run_with(
            "claude-nova-1",
            adaptive("max"),
            &caps(true, false, &["low", "high"]),
        );
        assert_eq!(body["output_config"]["effort"], "high");
    }

    #[test]
    fn discovered_capabilities_override_the_static_table() {
        // 静态表认为 Opus 4.6 两种模式都支持；发现数据说只剩 adaptive，则预算改成 effort。
        let body = run_with(
            "claude-opus-4-6",
            json!({"thinking": {"type": "enabled", "budget_tokens": 8192}}),
            &caps(true, false, &["low", "medium", "high"]),
        );
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"]["effort"], "medium");

        // 发现数据里没有 xhigh，即使静态表认为该型号有。
        let body = run_with(
            "claude-opus-4-7",
            adaptive("xhigh"),
            &caps(true, false, &["low", "medium", "high", "max"]),
        );
        assert_eq!(body["output_config"]["effort"], "high");
    }

    #[test]
    fn models_without_thinking_lose_every_thinking_control() {
        let no_thinking = ModelCapabilities {
            thinking: Some(false),
            adaptive: Some(false),
            enabled: Some(false),
            efforts: Some(Vec::new()),
            ..ModelCapabilities::default()
        };
        let body = run_with(
            "claude-haiku-3",
            json!({
                "thinking": {"type": "adaptive"},
                "output_config": {"effort": "high"},
                "context_management": {"edits": [{"type": "clear_thinking_20251015"}]},
            }),
            &no_thinking,
        );
        for field in ["thinking", "output_config", "context_management"] {
            assert!(body.get(field).is_none(), "{field} must be removed");
        }
    }

    #[test]
    fn unrecognised_models_are_left_alone() {
        let extra = json!({"thinking": {"type": "enabled"}, "output_config": {"effort": "none"}});
        let body = run("some-proxy-model", extra.clone());
        assert_eq!(body["thinking"], extra["thinking"]);
        assert_eq!(body["output_config"], extra["output_config"]);
    }
}
