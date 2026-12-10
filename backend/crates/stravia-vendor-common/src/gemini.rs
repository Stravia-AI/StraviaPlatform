//! Request-only adaptation of imported Gemini tool history and shared Gemini
//! error classification (guest-side).

use serde_json::Value;
use stravia_vendor_sdk::{ErrorKind, PluginError};

/// Gemini generateContent / Vertex：400 错误体
/// `{"error":{"code":400,"status":"INVALID_ARGUMENT","message":..}}`。
/// 官方文档（ai.google.dev/gemini-api/docs/thought-signatures）与社区实录的
/// 拒绝文案为 "Invalid thought signature" / "Corrupted thought signature" /
/// "Thought signature is not valid"；大小写不敏感地匹配 thought signature
/// （含 thought_signature / thoughtSignature）+ invalid/not valid/corrupt/
/// malformed/mismatch。缺失签名（missing_thought_signature / missing a
/// thought_signature）不是回放载荷被拒，不在此列。
pub fn classify_gemini_error(value: &Value, saw_response_event: bool) -> Option<PluginError> {
    if saw_response_event {
        return None;
    }
    let error = value.get("error")?;
    let status = error.get("status").and_then(Value::as_str);
    let code = error.get("code").and_then(Value::as_u64);
    let invalid_argument =
        status == Some("INVALID_ARGUMENT") || (status.is_none() && code == Some(400));
    if !invalid_argument {
        return None;
    }
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mentions_signature = message.contains("thought signature")
        || message.contains("thought_signature")
        || message.contains("thoughtsignature");
    let rejected = message.contains("invalid")
        || message.contains("not valid")
        || message.contains("corrupt")
        || message.contains("malformed")
        || message.contains("mismatch");
    (mentions_signature && rejected).then(|| {
        crate::common::plugin_error(
            ErrorKind::ProtectedReasoningRejected,
            "Gemini rejected protected reasoning replay",
        )
    })
}

/// Recognizes Gemini 3+ versioned model names (`gemini-<major>-<name>` and
/// `gemini-<major>.<minor>-<name>` with `major >= 3`), excluding older
/// generations and unversioned aliases. The caller must additionally authorize
/// the endpoint's import-marker support.
pub fn supports_imported_tool_history(model: &str) -> bool {
    let Some(rest) = model
        .strip_prefix("models/")
        .unwrap_or(model)
        .strip_prefix("gemini-")
    else {
        return false;
    };
    let Some((version, name)) = rest.split_once('-') else {
        return false;
    };
    if name.trim().is_empty() {
        return false;
    }
    let (major, minor) = match version.split_once('.') {
        Some((major, minor)) => (major, Some(minor)),
        None => (version, None),
    };
    if major.is_empty()
        || major.starts_with('0')
        || !major.bytes().all(|byte| byte.is_ascii_digit())
    {
        return false;
    }
    let Ok(major) = major.parse::<u32>() else {
        return false;
    };
    if major < 3 {
        return false;
    }
    minor.is_none_or(|minor| !minor.is_empty() && minor.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Adds Google's import control to the first unsigned call of each current-turn
/// model step. Existing signatures and parallel-call associations are preserved.
/// The caller must authorize the model and endpoint; this mutates only wire data,
/// never canonical history, and does not claim to recover a native signature.
pub fn prepare_imported_tool_history(body: &mut Value) {
    let Some(contents) = body.get_mut("contents").and_then(Value::as_array_mut) else {
        return;
    };
    // Tool results use the user role too, but do not start a new user turn.
    let start = contents
        .iter()
        .rposition(|content| {
            content.get("role").and_then(Value::as_str) == Some("user")
                && content
                    .get("parts")
                    .and_then(Value::as_array)
                    .is_some_and(|parts| {
                        parts.iter().any(|part| {
                            part.as_object().is_some_and(|fields| {
                                fields.keys().any(|key| {
                                    matches!(
                                        key.as_str(),
                                        "text" | "inlineData" | "fileData" | "videoMetadata"
                                    )
                                })
                            })
                        })
                    })
        })
        .map_or(0, |index| index + 1);
    for content in &mut contents[start..] {
        if content.get("role").and_then(Value::as_str) != Some("model") {
            continue;
        }
        let Some(parts) = content.get_mut("parts").and_then(Value::as_array_mut) else {
            continue;
        };
        let Some(first_call) = parts
            .iter_mut()
            .find(|part| part.get("functionCall").is_some())
        else {
            continue;
        };
        let missing = match first_call.get("thoughtSignature") {
            None | Some(Value::Null) => true,
            Some(Value::String(signature)) => signature.is_empty(),
            _ => false,
        };
        if missing && let Some(fields) = first_call.as_object_mut() {
            fields.insert(
                "thoughtSignature".into(),
                Value::String("skip_thought_signature_validator".into()),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn recognizes_gemini_3_and_newer_versioned_models_only() {
        for model in [
            "gemini-3-pro",
            "gemini-3-flash-preview",
            "gemini-3.1-pro-preview",
            "models/gemini-3-pro-preview",
            "gemini-4.0-pro",
        ] {
            assert!(supports_imported_tool_history(model), "{model}");
        }
        for model in [
            "gemini-2.5-pro",
            "gemini-pro",
            "claude-sonnet-4-6",
            "gemini-03-pro",
        ] {
            assert!(!supports_imported_tool_history(model), "{model}");
        }
    }

    #[test]
    fn marks_first_unsigned_call_in_current_turn() {
        let mut body = json!({
            "contents": [
                {"role": "user", "parts": [{"text": "hi"}]},
                {"role": "model", "parts": [{"functionCall": {"name": "a", "args": {}}}]}
            ]
        });
        prepare_imported_tool_history(&mut body);
        assert_eq!(
            body["contents"][1]["parts"][0]["thoughtSignature"],
            json!("skip_thought_signature_validator")
        );
    }
}
