use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use stravia_protocol_contract::thinking::TargetThinkingControl;
use stravia_vendor_common::common::plugin_error;
use stravia_vendor_sdk::{ErrorKind, PluginError};

pub(crate) const EXTENSION_KEY: &str = "antigravity";
pub(crate) const EFFORTS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];
pub(crate) const PLAN_EXECUTE_CONFIG_EXPERIMENT: &str = "plan-execute-config";

#[derive(Serialize)]
pub(crate) struct Variant {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_enum: Option<String>,
    pub slug: String,
    pub effort: Option<String>,
    pub metadata: BTreeMap<String, Value>,
}

#[derive(Serialize)]
pub(crate) struct SelectorTable {
    pub default: String,
    pub variants: Vec<Variant>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ThinkingControl {
    Level(i32),
    Budget(i32),
}

pub(crate) struct Selection<'a> {
    pub id: &'a str,
    pub model_enum: Option<&'a str>,
    pub api_provider: Option<&'a Value>,
    pub model_provider: Option<&'a Value>,
    pub thinking: Option<ThinkingControl>,
    pub supports_thinking: Option<bool>,
    pub min_thinking_budget: Option<i32>,
    pub prefers_thinking_level: bool,
    pub prefers_thinking_budget: bool,
    pub max_output_tokens: Option<i32>,
    pub input_modalities: &'a [Value],
}

// Business 的 ModelProvider 使用短枚举名；个人目录还会返回数字或带前缀的名字。
pub(super) fn anthropic(model: &Value) -> bool {
    model.as_i64() == Some(3)
        || matches!(
            model.as_str(),
            Some("MODEL_PROVIDER_ANTHROPIC" | "ANTHROPIC")
        )
}

pub(super) fn google(model: &Value) -> bool {
    model.as_i64() == Some(4) || matches!(model.as_str(), Some("MODEL_PROVIDER_GOOGLE" | "GOOGLE"))
}

pub(crate) fn user_facing_slug(id: &str) -> &str {
    // 官方 CLI 1.5.20 cli/backend/backend.map.init.0 的 5 条显示别名；显示别名不能替换请求身份。
    match id {
        "gemini-3.5-flash-extra-low" => "gemini-3.5-flash-low",
        "gemini-3.5-flash-low" => "gemini-3.5-flash-medium",
        "gemini-3-flash-agent" => "gemini-3.5-flash-high",
        "gemini-3.1-pro-low" => "gemini-3.1-pro-low",
        "gemini-pro-agent" => "gemini-3.1-pro-high",
        _ => id,
    }
}

pub(crate) fn family_and_effort(slug: &str) -> (&str, Option<&str>) {
    // 官方 CLI 1.5.20 parseModelSlug 先剥离可选尾部 "-effort" 后缀，再按已知 effort 拆分。
    let normalized = slug.strip_suffix("-effort").unwrap_or(slug);
    if let Some((family, effort)) = normalized.rsplit_once('-')
        && EFFORTS.contains(&effort)
    {
        return (family, Some(effort));
    }
    (slug, None)
}

fn has_orchestrator_token(text: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|segment| {
            segment.eq_ignore_ascii_case("orch")
                || segment.eq_ignore_ascii_case("orchestrator")
                || segment.eq_ignore_ascii_case("coordinator")
        })
}

/// 官方 CLI 1.5.21（`isNonOrchestratorModel` / `appendSelectorRows` /
/// `synthesizeOrchestratorModels`）将 orchestrator / coordinator 与配对 worker 归类为
/// CLI 侧 plan-execute 编排入口，而非普通单模型推理目标。
pub(crate) fn is_orchestrator_id(id: &str) -> bool {
    let trimmed = id.trim();
    trimmed.eq_ignore_ascii_case("gemini-flash-worker-agy") || has_orchestrator_token(trimmed)
}

pub(crate) fn is_orchestrator_display_name(display_name: &str) -> bool {
    has_orchestrator_token(display_name.trim())
}

/// 官方 CLI 1.5.21 `config.PlanExecuteEnabled` 通过 `plan-execute-config` 实验项中的
/// 非空 `executionModel` 判定模型是否为 plan-execute 编排器。
pub(crate) fn is_plan_execute_experiment(value: &Value) -> bool {
    if let Some(enabled) = value.get("boolValue").and_then(Value::as_bool) {
        return enabled;
    }
    let raw = value
        .get("stringValue")
        .and_then(Value::as_str)
        .or_else(|| value.as_str());
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let Ok(parsed) = serde_json::from_str::<Value>(raw) else {
        return false;
    };
    let Some(exec) = parsed
        .get("executionModel")
        .or_else(|| parsed.get("execution_model"))
    else {
        return false;
    };
    match exec {
        Value::String(s) => {
            let s = s.trim();
            !s.is_empty() && !s.eq_ignore_ascii_case("MODEL_UNSPECIFIED")
        }
        Value::Number(n) => n.as_i64().is_some_and(|v| v != 0),
        _ => false,
    }
}

pub(crate) fn resolve<'a>(
    extension: &'a Value,
    control: Option<&TargetThinkingControl>,
) -> Result<Selection<'a>, PluginError> {
    let invalid_table = || {
        plugin_error(
            ErrorKind::Invalid,
            "Antigravity model selector metadata is invalid; sync models again",
        )
    };
    let default = extension
        .get("default")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(invalid_table)?;
    let variants = extension
        .get("variants")
        .and_then(Value::as_array)
        .ok_or_else(invalid_table)?;
    let mut has_default = false;
    let mut selected = None;
    let mut default_variant = None;
    for variant in variants {
        let id = variant
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(invalid_table)?;
        has_default |= id == default;
        if id == default {
            default_variant = Some(variant);
        }
        if let Some(TargetThinkingControl::Effort { value }) = control
            && variant.get("effort").and_then(Value::as_str) == Some(value.as_str())
        {
            selected = Some((id, variant));
        }
    }
    if !has_default {
        return Err(invalid_table());
    }
    let (id, variant) = if let Some(TargetThinkingControl::Effort { .. }) = control {
        selected.ok_or_else(|| {
            plugin_error(
                ErrorKind::Invalid,
                "The selected Antigravity model does not provide this reasoning effort",
            )
        })?
    } else {
        (default, default_variant.ok_or_else(invalid_table)?)
    };
    // 显式非 Effort 控制优先于目录强度；不能让陈旧元数据覆盖它。
    let use_metadata =
        control.is_none() || matches!(control, Some(TargetThinkingControl::Effort { .. }));
    let metadata = variant.get("metadata");
    let prefers_thinking_level = metadata
        .and_then(|metadata| metadata.get("thinkingLevel"))
        .is_some();
    let prefers_thinking_budget = !prefers_thinking_level
        && metadata
            .and_then(|metadata| metadata.get("thinkingBudget"))
            .is_some();
    let supports_thinking = metadata
        .and_then(|metadata| metadata.get("supportsThinking"))
        .and_then(Value::as_bool);
    let min_thinking_budget = metadata
        .and_then(|metadata| metadata.get("minThinkingBudget"))
        .and_then(Value::as_i64)
        .and_then(|value| i32::try_from(value).ok())
        .filter(|value| *value >= 0);
    let thinking = if use_metadata {
        // 新目录以 level 表达档位；不能同时发送预算，也不能用预算掩盖非法 level。
        if let Some(level) = metadata.and_then(|metadata| metadata.get("thinkingLevel")) {
            Some(ThinkingControl::Level(
                level
                    .as_i64()
                    .and_then(|level| i32::try_from(level).ok())
                    .ok_or_else(invalid_table)?,
            ))
        } else if let Some(budget) = metadata.and_then(|metadata| metadata.get("thinkingBudget")) {
            Some(ThinkingControl::Budget(
                budget
                    .as_i64()
                    .and_then(|budget| i32::try_from(budget).ok())
                    .filter(|budget| *budget >= -1)
                    .ok_or_else(invalid_table)?,
            ))
        } else if control.is_some() {
            return Err(plugin_error(
                ErrorKind::Invalid,
                "The selected Antigravity reasoning effort has no thinking level or budget; sync models again",
            ));
        } else {
            None
        }
    } else {
        None
    };
    let max_output_tokens = metadata
        .and_then(|metadata| metadata.get("maxOutputTokens"))
        .map(|value| {
            value
                .as_i64()
                .and_then(|value| i32::try_from(value).ok())
                .filter(|value| *value > 0)
                .ok_or_else(invalid_table)
        })
        .transpose()?;
    Ok(Selection {
        id,
        input_modalities: metadata
            .and_then(|m| m.pointer("/modalities/input"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default(),
        model_enum: variant
            .get("model_enum")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty()),
        api_provider: metadata.and_then(|metadata| metadata.get("apiProvider")),
        model_provider: metadata.and_then(|metadata| metadata.get("modelProvider")),
        thinking,
        supports_thinking,
        min_thinking_budget,
        prefers_thinking_level,
        prefers_thinking_budget,
        max_output_tokens,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn effort_retains_variant_budget_and_explicit_controls_override_metadata() {
        let table = json!({"default":"opaque-high","variants":[
            {"id":"opaque-high","effort":"high","metadata":{"thinkingBudget":-1,"apiProvider":26,"modelProvider":4}},
            {"id":"opaque-medium","effort":"medium","metadata":{"thinkingBudget":4000,"apiProvider":"API_PROVIDER_ANTHROPIC_VERTEX","modelProvider":"MODEL_PROVIDER_GOOGLE"}}
        ]});
        for (effort, id, budget, api_provider, model_provider) in [
            (
                "medium",
                "opaque-medium",
                4000,
                json!("API_PROVIDER_ANTHROPIC_VERTEX"),
                json!("MODEL_PROVIDER_GOOGLE"),
            ),
            ("high", "opaque-high", -1, json!(26), json!(4)),
        ] {
            let selection = resolve(
                &table,
                Some(&TargetThinkingControl::Effort {
                    value: effort.into(),
                }),
            )
            .unwrap();
            assert_eq!(selection.id, id);
            assert_eq!(selection.thinking, Some(ThinkingControl::Budget(budget)));
            assert_eq!(selection.api_provider, Some(&api_provider));
            assert_eq!(selection.model_provider, Some(&model_provider));
        }
        for budget in [json!(null), json!("4000"), json!(-2), json!(2147483648_i64)] {
            let mut invalid_table = table.clone();
            invalid_table["variants"][1]["metadata"]["thinkingBudget"] = budget;
            assert!(
                resolve(
                    &invalid_table,
                    Some(&TargetThinkingControl::Effort {
                        value: "medium".into()
                    })
                )
                .is_err()
            );
        }
        let missing = json!({"default":"flash","variants":[{"id":"flash","effort":"medium"}]});
        assert!(
            resolve(
                &missing,
                Some(&TargetThinkingControl::Effort {
                    value: "medium".into()
                })
            )
            .is_err()
        );
        let legacy = resolve(&missing, None).unwrap();
        assert_eq!(legacy.thinking, None);
        assert_eq!(legacy.api_provider, None);
        assert_eq!(legacy.model_provider, None);
        assert_eq!(
            resolve(&table, Some(&TargetThinkingControl::Hidden))
                .unwrap()
                .thinking,
            None
        );
    }

    #[test]
    fn selects_only_registered_request_ids_and_preserves_default() {
        let table = json!({
            "default": "gemini-pro-agent",
            "variants": [
                {"id": "gemini-pro-agent", "effort": "high", "metadata":{"thinkingBudget":-1}},
                {"id": "gemini-3.1-pro-low", "effort": "low", "metadata":{"thinkingBudget":1024}}
            ]
        });
        assert_eq!(resolve(&table, None).unwrap().id, "gemini-pro-agent");
        assert_eq!(
            resolve(
                &table,
                Some(&TargetThinkingControl::Effort {
                    value: "low".into()
                })
            )
            .unwrap()
            .id,
            "gemini-3.1-pro-low"
        );
        assert!(
            resolve(
                &table,
                Some(&TargetThinkingControl::Effort {
                    value: "medium".into()
                })
            )
            .is_err()
        );
        assert!(
            resolve(
                &json!({"default": "removed", "variants": [{"id": "live"}]}),
                None
            )
            .is_err()
        );
    }

    #[test]
    fn maps_cli_1_5_20_user_facing_slugs_and_strips_effort_suffix() {
        for (raw, expected_slug, expected_family, expected_effort) in [
            (
                "gemini-3.5-flash-extra-low",
                "gemini-3.5-flash-low",
                "gemini-3.5-flash",
                Some("low"),
            ),
            (
                "gemini-3.5-flash-low",
                "gemini-3.5-flash-medium",
                "gemini-3.5-flash",
                Some("medium"),
            ),
            (
                "gemini-3-flash-agent",
                "gemini-3.5-flash-high",
                "gemini-3.5-flash",
                Some("high"),
            ),
            (
                "gemini-3.1-pro-low",
                "gemini-3.1-pro-low",
                "gemini-3.1-pro",
                Some("low"),
            ),
            (
                "gemini-pro-agent",
                "gemini-3.1-pro-high",
                "gemini-3.1-pro",
                Some("high"),
            ),
            (
                "gemini-4-hydrogen-medium-effort",
                "gemini-4-hydrogen-medium-effort",
                "gemini-4-hydrogen",
                Some("medium"),
            ),
            (
                "gemini-4-hydrogen-unknown-effort",
                "gemini-4-hydrogen-unknown-effort",
                "gemini-4-hydrogen-unknown-effort",
                None,
            ),
        ] {
            let slug = user_facing_slug(raw);
            assert_eq!(slug, expected_slug, "{raw}");
            assert_eq!(
                family_and_effort(slug),
                (expected_family, expected_effort),
                "{raw}"
            );
        }
    }

    #[test]
    fn classifies_orchestrator_models_without_false_positives() {
        for orch_id in [
            "gemini-pro-orchestrator",
            "gemini-pro-orchestrator-neon",
            "gemini-pro-orchestrator-argon",
            "gemini-pro-orchestrator-g1-pro",
            "gemini-pro-coordinator",
            "gemini-flash-worker-agy",
            "gemini-4-orch",
            "gemini-4-orch-high",
            "custom_orch_v1",
        ] {
            assert!(is_orchestrator_id(orch_id), "should classify {orch_id}");
        }
        for regular_id in [
            "gemini-pro-agent",
            "gemini-3.8-flash-high",
            "gemini-4-neon-high",
            "gemini-4-carbon-high",
            "gemini-4-hydrogen-xhigh",
            "claude-opus-5-5-max",
            "pytorch-v1",
            "orchid-pro",
            "porch-mini",
            "",
        ] {
            assert!(
                !is_orchestrator_id(regular_id),
                "should not classify {regular_id}"
            );
        }

        for orch_name in [
            "Orchestrator",
            "Orchestrator (Neon)",
            "Gemini 4 Hydrogen (Orchestrator)",
            "Gemini 4 (Orch)",
            "Coordinator",
        ] {
            assert!(
                is_orchestrator_display_name(orch_name),
                "should classify display name {orch_name}"
            );
        }
        for regular_name in [
            "Gemini 3.8 Flash (High)",
            "Claude Sonnet 5.5 (High)",
            "Torch Pro",
            "Orchid Preview",
            "",
        ] {
            assert!(
                !is_orchestrator_display_name(regular_name),
                "should not classify display name {regular_name}"
            );
        }

        assert!(is_plan_execute_experiment(&json!({
            "stringValue": "{\"executionModel\": \"MODEL_PLACEHOLDER_M669\"}"
        })));
        assert!(is_plan_execute_experiment(&json!({
            "stringValue": "{\"execution_model\": 1669}"
        })));
        assert!(is_plan_execute_experiment(&json!({"boolValue": true})));
        for inactive in [
            json!({"stringValue": ""}),
            json!({"stringValue": "{}"}),
            json!({"stringValue": "{\"executionModel\": \"MODEL_UNSPECIFIED\"}"}),
            json!({"stringValue": "{\"executionModel\": 0}"}),
            json!({"stringValue": "not-json"}),
            json!({"boolValue": false}),
            json!({}),
        ] {
            assert!(
                !is_plan_execute_experiment(&inactive),
                "should not treat {inactive} as active plan-execute config"
            );
        }
    }
}
