use std::collections::BTreeSet;

use serde_json::Value;
use stravia_vendor_sdk::ProviderSnapshot;

use crate::interaction_observation::ProtectedSecrets;

use super::snapshot::is_public_client_header;

const MAX_EMBEDDED_SECRET_JSON_DEPTH: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SecretKeyKind {
    /// 明确的凭据/认证秘密字段，值本身（或其嵌套秘密字段）直接注册。
    Direct,
    /// 过于泛化的键名（如 `key`/`sig`），仅在值满足强秘密判定时注册，避免误伤 `"default"` 等普通词。
    StrongOnly,
    /// HTTP 头集合（对象或 `[name, value]` 数组），只提取敏感头的值。
    Headers,
    /// 非秘密字段；若外层已在秘密容器内，仅递归或提取强秘密叶子，否则只继续向下查找嵌套秘密键。
    None,
}

/// 复用 `interaction_observation::is_credential_key` 并补充插件状态/OAuth 专有秘密字段，
/// 同时排除明确非秘密的 `*_key` 元数据键（例如 `extend_oauth_credentials` 写入的 `driver_key`）。
fn classify_plugin_secret_key(key: &str) -> SecretKeyKind {
    let lower = key.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "driver_key" | "prompt_cache_key" | "key_id" | "public_key" | "publickey"
    ) {
        return SecretKeyKind::None;
    }
    if lower == "headers" || lower.ends_with("_headers") || lower.ends_with("-headers") {
        return SecretKeyKind::Headers;
    }
    if matches!(lower.as_str(), "key" | "sig") {
        return SecretKeyKind::StrongOnly;
    }
    if crate::interaction_observation::is_credential_key(key)
        || matches!(
            lower.as_str(),
            "jwt"
                | "dpopkey"
                | "tokens"
                | "code_verifier"
                | "codeverifier"
                | "verifier"
                | "device_code"
                | "devicecode"
                | "authorization_code"
                | "auth_code"
        )
    {
        SecretKeyKind::Direct
    } else {
        SecretKeyKind::None
    }
}

fn strip_auth_scheme(value: &str) -> Option<&str> {
    for scheme in ["bearer ", "basic "] {
        if let Some((prefix, rest)) = value.split_at_checked(scheme.len())
            && prefix.eq_ignore_ascii_case(scheme)
        {
            let token = rest.trim();
            return (!token.is_empty()).then_some(token);
        }
    }
    None
}

fn register_secret_string(secrets: &ProtectedSecrets, text: &str, depth: usize) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    if depth < MAX_EMBEDDED_SECRET_JSON_DEPTH
        && trimmed.starts_with('{')
        && let Ok(parsed @ Value::Object(_)) = serde_json::from_str::<Value>(trimmed)
    {
        secrets.register([trimmed]);
        register_json_secrets(secrets, &parsed, false, depth + 1);
        return;
    }
    secrets.register([trimmed]);
    if let Some(token) = strip_auth_scheme(trimmed) {
        secrets.register([token]);
    }
}

fn register_strong_secret_string(secrets: &ProtectedSecrets, text: &str) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    if !stravia_credential_protection::strength::is_weak(trimmed) {
        secrets.register([trimmed]);
    }
    if let Some(token) = strip_auth_scheme(trimmed)
        && !stravia_credential_protection::strength::is_weak(token)
    {
        secrets.register([token]);
    }
}

fn register_headers_value(secrets: &ProtectedSecrets, value: &Value, depth: usize) {
    match value {
        Value::Object(entries) => {
            for (name, val) in entries {
                if crate::plugin::network::is_sensitive_header_name(name)
                    && let Value::String(text) = val
                {
                    register_secret_string(secrets, text, depth);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                if let Value::Array(pair) = item
                    && let [Value::String(name), Value::String(val)] = pair.as_slice()
                    && crate::plugin::network::is_sensitive_header_name(name)
                {
                    register_secret_string(secrets, val, depth);
                }
            }
        }
        _ => {}
    }
}

fn register_secret_value(secrets: &ProtectedSecrets, value: &Value, depth: usize) {
    match value {
        Value::String(text) => register_secret_string(secrets, text, depth),
        // 秘密键指向结构化容器时（如 `dpop_key` JWK 或 `tokens` 缓存表），
        // 嵌套的秘密键直接注册，其余叶子仅在满足强秘密判定时注册，避免把 `"EC"`、`"P-256"` 当作秘密。
        Value::Array(_) | Value::Object(_) => register_json_secrets(secrets, value, true, depth),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn register_json_field_secrets(
    secrets: &ProtectedSecrets,
    key: &str,
    value: &Value,
    in_secret_container: bool,
    depth: usize,
) {
    match classify_plugin_secret_key(key) {
        SecretKeyKind::Direct => register_secret_value(secrets, value, depth),
        SecretKeyKind::StrongOnly => match value {
            Value::String(text) => register_strong_secret_string(secrets, text),
            Value::Array(_) | Value::Object(_) => {
                register_json_secrets(secrets, value, true, depth);
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        },
        SecretKeyKind::Headers => register_headers_value(secrets, value, depth),
        SecretKeyKind::None => register_json_secrets(secrets, value, in_secret_container, depth),
    }
}

fn register_json_secrets(
    secrets: &ProtectedSecrets,
    value: &Value,
    in_secret_container: bool,
    depth: usize,
) {
    match value {
        Value::String(text) if in_secret_container => register_strong_secret_string(secrets, text),
        Value::Array(values) => {
            for item in values {
                register_json_secrets(secrets, item, in_secret_container, depth);
            }
        }
        Value::Object(values) => {
            // 令牌缓存条目的 `value` 是凭据，即使较短也必须注册。
            let cached_credential =
                in_secret_container && values.get("expires_at_unix").is_some_and(Value::is_u64);
            for (key, item) in values {
                if cached_credential && key == "value" {
                    register_secret_value(secrets, item, depth);
                } else {
                    register_json_field_secrets(secrets, key, item, in_secret_container, depth);
                }
            }
        }
        Value::String(_) | Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

pub(super) fn register_snapshot_secrets(
    secrets: &ProtectedSecrets,
    provider: &ProviderSnapshot,
    descriptor: Option<&stravia_vendor_sdk::ProviderDescriptor>,
) {
    let declared_secrets: BTreeSet<&str> = descriptor
        .into_iter()
        .flat_map(|descriptor| descriptor.config_fields.iter())
        .filter(|field| field.secret)
        .map(|field| field.key.as_str())
        .collect();
    for (key, value) in &provider.credentials {
        if declared_secrets.contains(key.as_str()) {
            register_secret_value(secrets, value, 0);
        } else {
            register_json_field_secrets(secrets, key, value, false, 0);
        }
    }
    for (name, value) in &provider.client_headers {
        if !is_public_client_header(name) && crate::plugin::network::is_sensitive_header_name(name)
        {
            register_secret_string(secrets, value, 0);
        }
    }
}

/// 从 `private_state` 提取需要保护的秘密。
///
/// JSON 载荷只按秘密字段规则提取，避免把 `redirect_uri`、`region`、`kty: "EC"`、`crv: "P-256"`
/// 等普通元数据注册进全局字面替换表；非 JSON 原始载荷仅在满足强秘密判定时注册。
pub(super) fn register_private_state_secrets(secrets: &ProtectedSecrets, bytes: &[u8]) {
    if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
        match &value {
            Value::Object(_) | Value::Array(_) => register_json_secrets(secrets, &value, false, 0),
            Value::String(text) => register_strong_secret_string(secrets, text),
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
        return;
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        register_strong_secret_string(secrets, text);
    }
}

/// 从 Provider 级 atomic/volatile state 提取需要保护的秘密（如 Devin 的 `jwt`）。
///
/// 仅检查结构化 JSON 中的凭据字段，跳过普通路由/握手元数据（如 `prod`、`daily`、`turn_metadata`）。
pub(super) fn register_provider_state_secrets(secrets: &ProtectedSecrets, bytes: &[u8]) {
    if let Ok(value @ (Value::Object(_) | Value::Array(_))) = serde_json::from_slice::<Value>(bytes)
    {
        register_json_secrets(secrets, &value, false, 0);
    }
}
