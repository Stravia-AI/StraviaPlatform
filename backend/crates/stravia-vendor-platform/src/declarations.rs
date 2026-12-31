//! 共享发现入口：只翻译上游字段，不用模型名、模态或特性推断操作。

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

fn operation(label: &str) -> Option<&'static str> {
    let normalized = label.to_ascii_lowercase().replace('-', "_");
    let path = normalized.trim_matches('/');
    Some(match path.strip_prefix("v1/").unwrap_or(path) {
        "infer"
        | "chat"
        | "chat/completions"
        | "completions"
        | "responses"
        | "messages"
        | "text_generation"
        | "generatecontent"
        | "streamgeneratecontent" => "infer",
        "image_generation" | "imagegeneration" | "media_image" | "image_output"
        | "images/generations" | "text_to_image" => "image_generation",
        "search" | "web_search" => "web_search",
        "tts" | "text_to_speech" | "audio_speech" | "audio/speech" => "audio_speech",
        "asr"
        | "stt"
        | "speech_to_text"
        | "audio_transcription"
        | "automatic_speech_recognition"
        | "audio/transcriptions" => "audio_transcription",
        _ => return None,
    })
}

fn valid_labels(value: &Value) -> bool {
    value.as_array().is_some_and(|items| {
        items
            .iter()
            .all(|item| item.as_str().is_some_and(|label| !label.trim().is_empty()))
    })
}

pub(super) fn normalize(row: &Map<String, Value>, metadata: &mut BTreeMap<String, Value>) {
    metadata.insert("schema_version".into(), json!(2));
    let nested = row.get("modalities").and_then(Value::as_object);
    let architecture = row.get("architecture").and_then(Value::as_object);
    let mut modalities = Map::new();
    for (direction, key) in [
        ("input", "input_modalities"),
        ("output", "output_modalities"),
    ] {
        if let Some(values) = nested
            .and_then(|m| m.get(direction))
            .or_else(|| row.get(key))
            .or_else(|| nested.and_then(|m| m.get(key)))
            .or_else(|| architecture.and_then(|m| m.get(key)))
            .filter(|v| valid_labels(v))
        {
            modalities.insert(direction.into(), values.clone());
        }
    }
    if !modalities.is_empty() {
        metadata.insert("modalities".into(), Value::Object(modalities));
    }

    let explicit_operations = row.get("operations").is_some_and(valid_labels);
    let mut features = BTreeSet::new();
    let mut operations = BTreeSet::new();
    let mut declared = false;
    for key in [
        "features",
        "operations",
        "capabilities",
        "supported_endpoints",
        "endpoints",
        "supportedGenerationMethods",
        "api_supported",
        "task_type",
        "task",
        "domain",
        "type",
    ] {
        let Some(value) = row.get(key) else { continue };
        let labels: Vec<&str> = match value {
            Value::Array(items) if valid_labels(value) => {
                items.iter().filter_map(Value::as_str).collect()
            }
            Value::String(label) if !matches!(key, "operations" | "features") => vec![label],
            Value::Object(flags) if matches!(key, "capabilities" | "api_supported") => flags
                .iter()
                .filter_map(|(name, flag)| {
                    let supported = flag
                        .as_bool()
                        .or_else(|| flag.get("supported").and_then(Value::as_bool))?;
                    declared |= operation(name).is_some();
                    supported.then_some(name.as_str())
                })
                .collect(),
            _ => continue,
        };
        declared |= matches!(
            key,
            "operations" | "supported_endpoints" | "endpoints" | "supportedGenerationMethods"
        ) || (key == "capabilities" && value.as_array().is_some_and(Vec::is_empty));
        for label in labels.into_iter().map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(op) = operation(label) {
                if key == "operations" || (key != "features" && !explicit_operations) {
                    declared = true;
                    operations.insert(op);
                }
            } else if matches!(key, "features" | "capabilities") {
                features.insert(label);
            }
        }
    }
    if declared {
        metadata.insert("operations".into(), json!(operations));
    }
    if !features.is_empty()
        || row
            .get("features")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
    {
        metadata.insert("features".into(), json!(features));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thinking::source_metadata;

    #[test]
    fn discards_invalid_declarations_without_clearing_catalog_values() {
        for invalid in [
            json!(null),
            json!(42),
            json!("infer"),
            json!([null]),
            json!({}),
        ] {
            let row = json!({"operations":invalid, "features":invalid, "modalities":invalid,
                "input_modalities":[false], "output_modalities":"text"});
            let metadata = source_metadata(row.as_object().unwrap());
            for key in [
                "operations",
                "features",
                "modalities",
                "input_modalities",
                "output_modalities",
            ] {
                assert!(!metadata.contains_key(key), "{key}: {invalid}");
            }
        }
        let row = json!({"operations":["/v1/embeddings"], "features":[], "modalities":{"input":[null], "output":[]}});
        let metadata = source_metadata(row.as_object().unwrap());
        assert_eq!(metadata["operations"], json!([]));
        assert_eq!(metadata["features"], json!([]));
        assert_eq!(metadata["modalities"], json!({"output":[]}));
        for modalities in [json!(["text"]), json!("text->text")] {
            let row = json!({"modalities":modalities, "operations":null, "features":null,
                "supported_endpoints":["/v1/embeddings", "/v1/messages"], "endpoints":["custom"],
                "supportedGenerationMethods":["countTokens"]});
            let metadata = source_metadata(row.as_object().unwrap());
            assert_eq!(metadata["operations"], json!(["infer"]));
            assert!(!metadata.contains_key("features"));
            assert!(!metadata.contains_key("modalities"));
        }
    }

    #[test]
    fn translates_explicit_labels_only() {
        let row = json!({"id":"flash-zy", "task":"automatic-speech-recognition", "type":"TTS",
            "capabilities":["media_image", "web_search", "new.Feature"], "features":["infer"],
            "supported_endpoints":["/v1/audio/speech", "/custom"],
            "architecture":{"input_modalities":["text","audio"],"output_modalities":[]}});
        let metadata = source_metadata(row.as_object().unwrap());
        assert_eq!(metadata["schema_version"], 2);
        assert_eq!(metadata["id"], "flash-zy");
        assert_eq!(
            metadata["modalities"],
            json!({"input":["text","audio"],"output":[]})
        );
        assert_eq!(
            metadata["operations"],
            json!([
                "audio_speech",
                "audio_transcription",
                "image_generation",
                "web_search"
            ])
        );
        assert_eq!(metadata["features"], json!(["new.Feature"]));
        assert!(!metadata.contains_key("capabilities"));
    }

    #[test]
    fn preserves_absence_empty_and_nested_flags() {
        let row = json!({"type":"model", "capabilities":{"vision":{"supported":true}, "search":{"supported":false}}});
        let metadata = source_metadata(row.as_object().unwrap());
        assert_eq!(metadata["features"], json!(["vision"]));
        assert!(!metadata.contains_key("modalities"));
        assert_eq!(metadata["operations"], json!([]));
        let row = json!({"id":"unknown-zy", "capabilities":["vision"]});
        assert!(!source_metadata(row.as_object().unwrap()).contains_key("operations"));
        let row = json!({"api_supported":{"chat/completions":true,"images/generations":true}, "modalities":{"input_modalities":["audio"]}});
        let metadata = source_metadata(row.as_object().unwrap());
        assert_eq!(metadata["operations"], json!(["image_generation", "infer"]));
        assert_eq!(metadata["modalities"], json!({"input":["audio"]}));
        for row in [
            json!({"operations":[], "capabilities":["infer"]}),
            json!({"capabilities":[]}),
        ] {
            assert_eq!(
                source_metadata(row.as_object().unwrap())["operations"],
                json!([])
            );
        }
    }
}
