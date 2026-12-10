//! Google AI Ultra connection check and OpenCode 2.5.1 model catalog discovery.
//!
//! - Connection check uses read-only `GET https://www.googleapis.com/oauth2/v3/userinfo`
//!   (since the Google AI Ultra OAuth token only has `openid email profile` and
//!   `generative-language.peruserquota` scopes, and `/v1beta/models` returns 403).
//! - Model discovery exposes OpenCode 2.5.1's exact `google-ai-plan` release model
//!   list (`packages/core/src/plugin/provider/google-ai-plan.ts`), ordered with
//!   Google's recommended default (`gemini-4-hydrogen`) first.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use stravia_vendor_common::common::plugin_error;
use stravia_vendor_sdk::net::{Fields, Request};
use stravia_vendor_sdk::{
    ConnectionCheckResponse, ConnectionCheckVerification, DiscoverResponse, DiscoveredModel,
    ErrorKind, GuestHost, PluginError, ProviderSnapshot, read_http_body,
};

const USERINFO_URL: &str = "https://www.googleapis.com/oauth2/v3/userinfo";
const MAX_BODY: usize = 2 * 1024 * 1024;
pub(crate) const THINKING_MAP_EXTENSION_KEY: &str = "google_ai_ultra_thinking_levels";

// Exact release models & display names from OpenCode 2.5.1
// (`packages/core/src/plugin/provider/google-ai-plan.ts`), Google's default first.
const STATIC_CATALOG_JSON: &str = r#"[
  {
    "id": "gemini-4-hydrogen",
    "name": "Gemini 4 Hydrogen",
    "reasoning": true,
    "input": ["text", "image"],
    "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
    "contextWindow": 1000000,
    "maxTokens": 65536,
    "thinkingLevelMap": { "off": null, "minimal": "low", "low": "low", "medium": "medium", "high": "high", "xhigh": "high" }
  },
  {
    "id": "gemini-4-neon",
    "name": "Gemini 4 Neon",
    "reasoning": true,
    "input": ["text", "image"],
    "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
    "contextWindow": 1000000,
    "maxTokens": 65536,
    "thinkingLevelMap": { "off": null, "minimal": "low", "low": "low", "medium": "medium", "high": "high", "xhigh": "high" }
  },
  {
    "id": "gemini-4-carbon",
    "name": "Gemini 4 Carbon",
    "reasoning": true,
    "input": ["text", "image"],
    "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
    "contextWindow": 1000000,
    "maxTokens": 65536,
    "thinkingLevelMap": { "off": null, "minimal": "low", "low": "low", "medium": "medium", "high": "high", "xhigh": "high" }
  },
  {
    "id": "gemini-3.5-flash-lite",
    "name": "Gemini 3.5 Flash-Lite",
    "reasoning": true,
    "input": ["text", "image"],
    "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
    "contextWindow": 1000000,
    "maxTokens": 65536,
    "thinkingLevelMap": { "off": null, "minimal": "minimal", "low": "low", "medium": "medium", "high": "high", "xhigh": "high" }
  },
  {
    "id": "gemini-flash-lite-latest",
    "name": "Gemini Flash-Lite Latest",
    "reasoning": true,
    "input": ["text", "image"],
    "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
    "contextWindow": 1000000,
    "maxTokens": 65536,
    "thinkingLevelMap": { "off": null, "minimal": "minimal", "low": "low", "medium": "medium", "high": "high", "xhigh": "high" }
  }
]"#;

pub(crate) fn check_connection(
    host: &GuestHost,
    provider: &ProviderSnapshot,
) -> Result<ConnectionCheckResponse, PluginError> {
    let token = access_token(provider)?;
    let mut headers = Fields::new();
    headers.append("Authorization", format!("Bearer {token}").into_bytes());
    headers.append(
        "User-Agent",
        crate::ultra_auth::OPENCODE_USER_AGENT.as_bytes(),
    );
    headers.append("Connection", b"keep-alive".as_slice());
    headers.append("Accept", b"application/json".as_slice());
    headers.slot("Host");
    headers.append("Accept-Encoding", b"gzip, deflate, br, zstd".as_slice());

    let response = crate::ultra_auth::http_start(
        host,
        Request {
            method: "GET".into(),
            url: USERINFO_URL.into(),
            headers,
            body: Vec::new(),
        },
    )?;
    let status = response.status()?;
    let bytes = read_http_body(&response, MAX_BODY)?;
    if status == 401 {
        return Err(plugin_error(
            ErrorKind::Auth,
            "Google AI Ultra access token was rejected; refresh or sign in again",
        ));
    }
    if !(200..300).contains(&status) {
        return Err(plugin_error(
            ErrorKind::upstream_unknown(),
            format!("Google userinfo check failed with HTTP {status}"),
        ));
    }
    let payload: Value = serde_json::from_slice(&bytes).map_err(|_| {
        plugin_error(
            ErrorKind::InvalidResponse,
            "Google userinfo returned invalid JSON",
        )
    })?;
    if payload
        .get("sub")
        .and_then(Value::as_str)
        .is_none_or(|value| value.trim().is_empty())
    {
        return Err(plugin_error(
            ErrorKind::Auth,
            "Google userinfo did not return a valid account identity",
        ));
    }
    Ok(ConnectionCheckResponse {
        verified: ConnectionCheckVerification::Credentials,
    })
}

pub(crate) fn discover(
    _host: &GuestHost,
    _provider: &ProviderSnapshot,
) -> Result<DiscoverResponse, PluginError> {
    Ok(DiscoverResponse {
        models: static_models(),
        next_cursor: None,
    })
}

pub(crate) fn access_token(provider: &ProviderSnapshot) -> Result<&str, PluginError> {
    let token = crate::client::credential(provider, "access_token")
        .or_else(|| crate::client::credential(provider, "access"))
        .ok_or_else(|| plugin_error(ErrorKind::Auth, "Google AI Ultra access token is missing"))?;
    if token.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(plugin_error(
            ErrorKind::Auth,
            "Google AI Ultra access token is malformed",
        ));
    }
    Ok(token)
}

pub(crate) fn static_models() -> Vec<DiscoveredModel> {
    let entries: Vec<Value> =
        serde_json::from_str(STATIC_CATALOG_JSON).expect("valid static Google AI Ultra catalog");
    entries.iter().filter_map(parse_model_entry).collect()
}

pub(crate) fn display_name_for_model(provider: &ProviderSnapshot, model_id: &str) -> String {
    if let Some(meta) = &provider.model_metadata
        && let Some(name) = meta
            .extensions
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    {
        return name.to_owned();
    }
    let entries: Vec<Value> =
        serde_json::from_str(STATIC_CATALOG_JSON).expect("valid static Google AI Ultra catalog");
    entries
        .iter()
        .find(|item| item.get("id").and_then(Value::as_str) == Some(model_id))
        .and_then(|item| item.get("name").and_then(Value::as_str))
        .unwrap_or(model_id)
        .to_owned()
}

pub(crate) fn static_thinking_map(model_id: &str) -> Option<BTreeMap<String, Option<String>>> {
    let entries: Vec<Value> =
        serde_json::from_str(STATIC_CATALOG_JSON).expect("valid static Google AI Ultra catalog");
    let entry = entries
        .iter()
        .find(|item| item.get("id").and_then(Value::as_str) == Some(model_id))?;
    parse_thinking_level_map(entry.get("thinkingLevelMap")?)
}

fn parse_model_entry(entry: &Value) -> Option<DiscoveredModel> {
    let id = entry.get("id")?.as_str()?.trim();
    if id.is_empty() {
        return None;
    }
    let name = entry
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(id);
    let reasoning = entry
        .get("reasoning")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let context_limit = entry.get("contextWindow").and_then(Value::as_u64);
    let output_limit = entry.get("maxTokens").and_then(Value::as_u64);

    let input_modalities: Vec<String> = entry
        .get("input")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .filter(|items: &Vec<String>| !items.is_empty())
        .unwrap_or_else(|| vec!["text".into(), "image".into()]);

    let mut metadata = BTreeMap::new();
    metadata.insert("name".into(), json!(name));
    metadata.insert("reasoning".into(), json!(reasoning));
    metadata.insert("tool_call".into(), json!(true));
    metadata.insert("temperature".into(), json!(false));
    metadata.insert(
        "attachment".into(),
        json!(input_modalities.iter().any(|m| m == "image")),
    );
    metadata.insert(
        "modalities".into(),
        json!({ "input": input_modalities, "output": ["text"] }),
    );

    let mut limit = serde_json::Map::new();
    if let Some(ctx) = context_limit {
        limit.insert("context".into(), json!(ctx));
    }
    if let Some(out) = output_limit {
        limit.insert("output".into(), json!(out));
    }
    if !limit.is_empty() {
        metadata.insert("limit".into(), Value::Object(limit));
    }

    if let Some(map) = entry
        .get("thinkingLevelMap")
        .and_then(parse_thinking_level_map)
    {
        let mut efforts = Vec::new();
        for key in ["minimal", "low", "medium", "high"] {
            if let Some(Some(level)) = map.get(key)
                && !efforts.contains(level)
            {
                efforts.push(level.clone());
            }
        }
        metadata.insert("reasoning_efforts".into(), json!(efforts));
        metadata.insert(THINKING_MAP_EXTENSION_KEY.into(), json!(map));
    }

    if let Some(c) = entry.get("cost").and_then(Value::as_object) {
        metadata.insert(
            "cost".into(),
            json!({
                "input": c.get("input").and_then(Value::as_f64).unwrap_or(0.0),
                "output": c.get("output").and_then(Value::as_f64).unwrap_or(0.0),
                "cache_read": c.get("cacheRead").and_then(Value::as_f64).unwrap_or(0.0),
                "cache_write": c.get("cacheWrite").and_then(Value::as_f64).unwrap_or(0.0),
            }),
        );
    }

    Some(DiscoveredModel {
        id: id.into(),
        display_name: name.into(),
        family: Some("gemini".into()),
        selector: Some(id.into()),
        capabilities: vec!["infer".into()],
        metadata,
    })
}

pub(crate) fn parse_thinking_level_map(value: &Value) -> Option<BTreeMap<String, Option<String>>> {
    let object = value.as_object()?;
    let mut out = BTreeMap::new();
    for (k, v) in object {
        match v {
            Value::Null => {
                out.insert(k.clone(), None);
            }
            Value::String(s) if !s.trim().is_empty() => {
                out.insert(k.clone(), Some(s.trim().to_ascii_lowercase()));
            }
            _ => {}
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_catalog_matches_opencode_google_ai_plan_models() {
        let models = static_models();
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "gemini-4-hydrogen",
                "gemini-4-neon",
                "gemini-4-carbon",
                "gemini-3.5-flash-lite",
                "gemini-flash-lite-latest",
            ]
        );
        assert_eq!(models[0].display_name, "Gemini 4 Hydrogen");
        assert_eq!(
            models[0].metadata["reasoning_efforts"],
            json!(["low", "medium", "high"])
        );
        assert_eq!(
            models[3].metadata["reasoning_efforts"],
            json!(["minimal", "low", "medium", "high"])
        );
        assert!(models[0].metadata.contains_key(THINKING_MAP_EXTENSION_KEY));
    }
}
