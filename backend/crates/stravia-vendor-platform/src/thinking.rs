//! Vendor-agnostic source metadata normalization for model discovery rows.

use serde_json::{Value, json};

/// Normalize upstream discovery rows before publishing the persistent model contract.
pub fn source_metadata(
    object: &serde_json::Map<String, Value>,
) -> std::collections::BTreeMap<String, Value> {
    let mut metadata = object
        .iter()
        .filter(|(key, _)| {
            !matches!(
                key.as_str(),
                "attachment"
                    | "operations"
                    | "modalities"
                    | "input_modalities"
                    | "output_modalities"
                    | "features"
                    | "supported_endpoints"
                    | "endpoints"
                    | "supportedGenerationMethods"
                    | "api_supported"
                    | "capabilities"
                    | "reasoning"
                    | "tool_call"
                    | "structured_output"
                    | "temperature"
                    | "interleaved"
                    | "reasoning_options"
                    | "reasoning_levels"
                    | "thinking_toggle"
                    | "reasoning_efforts_fallback"
            )
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<std::collections::BTreeMap<_, _>>();
    crate::declarations::normalize(object, &mut metadata);
    let output = stravia_vendor_sdk::discovered_output(&metadata);
    if let Some(limit) = metadata.get_mut("limit").and_then(Value::as_object_mut) {
        // 上游明确撤销 output 时保留“有声明”这一事实，不能退化为仅发现 ID。
        let declared = limit.contains_key("output");
        limit.retain(|key, _| key == "context");
        if declared && output.is_none() {
            limit.insert("output".into(), Value::Null);
        }
    }
    if let Some(output) = output {
        let limit = metadata.entry("limit".into()).or_insert(Value::Null);
        if limit.is_null() || limit.is_object() {
            limit["output"] = output.into();
        }
    }
    let efforts = object
        .get("reasoning_efforts")
        .map(std::borrow::Cow::Borrowed)
        // 宿主平台的 normalize-source-metadata 只接收上游 JSON，没有可信目录作用域。
        .or_else(|| stravia_vendor_sdk::guest::legacy_reasoning_efforts(None, object));
    if let Some(values) = efforts.as_deref().and_then(Value::as_array) {
        let values = values
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|value| {
                !value.is_empty()
                    && !value.eq_ignore_ascii_case("default")
                    && !value.eq_ignore_ascii_case("null")
            })
            .map(|value| json!(value))
            .collect();
        metadata.insert("reasoning_efforts".into(), Value::Array(values));
    }
    metadata
}

#[test]
fn discovery_without_provider_does_not_infer_off_from_a_model_id() {
    let mut row = json!({"id":"deepseek-v4-pro", "provider_id":"deepseek", "reasoning_options":[
        {"type":"toggle"}, {"type":"effort", "values":["low", "high", "max"]}
    ]});
    let normalized = source_metadata(row.as_object().unwrap());
    assert_eq!(
        normalized["reasoning_efforts"],
        json!(["low", "high", "max"])
    );
    assert!(!normalized.contains_key("reasoning_efforts_fallback"));
    row["reasoning_efforts"] = json!(["high"]);
    assert_eq!(
        source_metadata(row.as_object().unwrap())["reasoning_efforts"],
        json!(["high"])
    );
}

#[test]
fn normalizes_known_output_fields_without_fabricating_limits() {
    for row in [
        json!({"limit":{"output":128000}}),
        json!({"outputTokenLimit":128000}),
        json!({"top_provider":{"max_completion_tokens":128000}}),
        json!({"max_output_tokens":128000}),
        json!({"max_completion_tokens":128000}),
        json!({"max_tokens":128000}),
    ] {
        assert_eq!(
            source_metadata(row.as_object().unwrap())["limit"]["output"],
            128000
        );
    }
    for n in [json!(0), json!(-1), json!(1.5), json!(4294967296_u64)] {
        let row = json!({"limit":{"context":10,"output":n},"max_tokens":n});
        assert_eq!(
            source_metadata(row.as_object().unwrap())["limit"],
            json!({"context":10,"output":null})
        );
    }
}
