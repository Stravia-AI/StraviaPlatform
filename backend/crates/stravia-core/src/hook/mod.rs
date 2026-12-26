pub(crate) mod activity;
mod runtime;
pub mod tool;

pub use runtime::{DynamicPlatformToolLoader, HookRuntime};
pub(crate) use runtime::{InferenceRun, RequestHookOutcome};
pub use tool::PlatformToolRegistry;

#[test]
fn hook_vendor_view_preserves_token_metadata_but_not_credentials() {
    use serde_json::json;
    let metadata = json!({"token_budget":1,"token_count":2,"token_limit":3,"token_usage":{},"eos_token":"end","bos_token":"begin","pad_token":"pad","stop_token":"stop","max_output_token":4,"authorization_mode":"auto","password_policy":"required"});
    let mut combined = metadata.clone();
    for name in [
        "access_token",
        "refresh_token",
        "id_token",
        "auth_token",
        "session_token",
        "csrf_token",
        "bearer_token",
        "api_token",
        "oauth_token",
        "client_token",
        "X-Auth-Token",
        "api_key",
        "client_secret",
        "password",
        "authorization",
        "Cookie",
        "Set-Cookie",
        "accessToken",
    ] {
        combined[name] = json!("fixture");
    }
    assert_eq!(redact_vendor_value(&json!([combined])), json!([metadata]));
}

pub(crate) fn is_secret_key(key: &str) -> bool {
    let normalized = key.to_ascii_lowercase().replace(['-', '.'], "_");
    // 扩展字段没有统一 schema，只放行明确的推理、分词及策略元数据，未知凭据仍默认隐藏。
    if matches!(
        normalized.as_str(),
        "token_budget"
            | "token_count"
            | "token_limit"
            | "token_usage"
            | "eos_token"
            | "bos_token"
            | "pad_token"
            | "stop_token"
            | "max_output_token"
            | "authorization_mode"
            | "password_policy"
    ) {
        return false;
    }
    normalized.contains("authorization")
        || normalized.ends_with("api_key")
        || normalized.ends_with("apikey")
        || normalized.ends_with("cookie")
        || normalized.ends_with("cookies")
        || normalized.ends_with("token")
        || normalized.starts_with("token_")
        || normalized.contains("secret")
        || normalized.contains("password")
        || normalized.ends_with("credential")
        || normalized.ends_with("credentials")
}

pub(crate) fn redact_vendor_value(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(object) => {
            let mut redacted = serde_json::Map::new();
            for (key, value) in object {
                if !is_secret_key(key) {
                    redacted.insert(key.clone(), redact_vendor_value(value));
                }
            }
            serde_json::Value::Object(redacted)
        }
        serde_json::Value::Array(values) => {
            serde_json::Value::Array(values.iter().map(redact_vendor_value).collect())
        }
        _ => value.clone(),
    }
}
