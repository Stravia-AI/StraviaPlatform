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
    let legacy_effort = object
        .get("reasoning_options")
        .and_then(|options| match options {
            Value::Array(options) => options
                .iter()
                .find(|option| option.get("type").and_then(Value::as_str) == Some("effort")),
            Value::Object(_) if options.get("type").and_then(Value::as_str) == Some("effort") => {
                Some(options)
            }
            _ => None,
        })
        .and_then(|option| option.get("values"));
    let efforts = object.get("reasoning_efforts").or(legacy_effort);
    if let Some(values) = efforts.and_then(Value::as_array) {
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
