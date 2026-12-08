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
    if let Some(limit) = metadata.get_mut("limit").and_then(Value::as_object_mut) {
        limit.retain(|key, _| key == "context");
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
