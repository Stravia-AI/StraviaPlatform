//! Google AI Ultra connection check and OpenCode 2.6.7 model roster discovery.
//!
//! - Connection check uses read-only `GET https://www.googleapis.com/oauth2/v3/userinfo`
//!   (since the Google AI Ultra OAuth token only has `openid email profile` and
//!   `generative-language.peruserquota` scopes, and `/v1beta/models` returns 403).
//! - Model discovery exposes OpenCode 2.6.7's exact `google-ai-plan` release model
//!   IDs (`packages/core/src/plugin/provider/google-ai-plan.ts`), ordered with
//!   Google's recommended default (`gemini-helium`) first. Modalities,
//!   reasoning efforts, token limits, and official API reference pricing are
//!   intentionally omitted here so the host enriches them from the channel's
//!   `google` Provider Catalog scope (`https://models.stravia.cn/providers/google/models.json`).

use std::collections::BTreeMap;

use serde_json::Value;
use stravia_vendor_common::common::plugin_error;
use stravia_vendor_sdk::net::{Fields, Request};
use stravia_vendor_sdk::{
    ConnectionCheckResponse, ConnectionCheckVerification, DiscoverResponse, DiscoveredModel,
    ErrorKind, GuestHost, PluginError, ProviderSnapshot, read_http_body,
};

const USERINFO_URL: &str = "https://www.googleapis.com/oauth2/v3/userinfo";
const MAX_BODY: usize = 2 * 1024 * 1024;

// Exact release models & fallback display names from OpenCode 2.6.7
// (`packages/core/src/plugin/provider/google-ai-plan.ts`), Google's default first.
const STATIC_MODELS: &[(&str, &str)] = &[
    ("gemini-helium", "Gemini Helium"),
    ("gemini-4-hydrogen", "Gemini 4 Hydrogen"),
    ("gemini-4-neon", "Gemini 4 Neon"),
    ("gemini-4-carbon", "Gemini 4 Carbon"),
    ("gemini-3.5-flash-lite", "Gemini 3.5 Flash-Lite"),
    ("gemini-flash-lite-latest", "Gemini Flash-Lite Latest"),
];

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
    STATIC_MODELS
        .iter()
        .map(|(id, name)| DiscoveredModel {
            id: (*id).into(),
            display_name: (*name).into(),
            family: None,
            selector: Some((*id).into()),
            capabilities: vec!["infer".into()],
            metadata: BTreeMap::new(),
        })
        .collect()
}

/// OpenCode 为订阅目录指定独立的显示名，不使用公共 API 目录中的别名。
pub(crate) fn display_name_for_model<'a>(
    provider: &'a ProviderSnapshot,
    model_id: &'a str,
) -> &'a str {
    STATIC_MODELS
        .iter()
        .find(|(id, _)| *id == model_id)
        .map(|(_, name)| *name)
        .or_else(|| {
            provider
                .model_metadata
                .as_ref()?
                .extensions
                .get("name")?
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .unwrap_or(model_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_catalog_matches_opencode_google_ai_plan_models_without_fabricating_metadata() {
        let models = static_models();
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "gemini-helium",
                "gemini-4-hydrogen",
                "gemini-4-neon",
                "gemini-4-carbon",
                "gemini-3.5-flash-lite",
                "gemini-flash-lite-latest",
            ]
        );
        assert_eq!(models[0].display_name, "Gemini Helium");
        for model in &models {
            assert!(
                model.metadata.is_empty(),
                "model `{}` must not override host catalog modalities/efforts/limits/cost",
                model.id
            );
        }
    }
}
