//! Model discovery via Cursor `AiService/AvailableModels` for Grok Build 2.0.9.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::{Value, json};
use stravia_vendor_common::common;
use stravia_vendor_sdk::{
    DiscoverRequest, DiscoverResponse, DiscoveredModel, ErrorKind, GuestHost, PluginError,
    ProviderSnapshot, read_http_body,
};

use crate::{
    CURSOR_SHELL_CLIENT_VERSION, MAX_JSON_BODY, access_token, api_base_url, grok_shell_user_agent,
    net_fields, shell_net_options,
};

#[derive(Debug, Deserialize)]
struct AvailableModelsResponse {
    #[serde(default)]
    models: Vec<AvailableModel>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AvailableModel {
    name: String,
    #[serde(default)]
    client_display_name: Option<String>,
    #[serde(default)]
    server_model_name: Option<String>,
    #[serde(default)]
    context_token_limit: Option<i64>,
    #[serde(default)]
    supports_thinking: Option<bool>,
    #[serde(default)]
    supports_images: Option<bool>,
    #[serde(default)]
    is_hidden: Option<bool>,
}

pub(crate) fn available_models_request(
    provider: &ProviderSnapshot,
) -> Result<stravia_vendor_sdk::net::Request, PluginError> {
    let token = access_token(provider)?;
    let url = format!(
        "{}/aiserver.v1.AiService/AvailableModels",
        api_base_url(provider)
    );
    let headers = vec![
        ("authorization".into(), format!("Bearer {token}")),
        ("content-type".into(), "application/json".into()),
        ("x-cursor-client-type".into(), "cli".into()),
        (
            "x-cursor-client-version".into(),
            CURSOR_SHELL_CLIENT_VERSION.into(),
        ),
        (
            "x-cursor-host-app-name".into(),
            "grok-build-headless".into(),
        ),
        ("accept".into(), "*/*".into()),
        ("user-agent".into(), grok_shell_user_agent()),
        ("accept-encoding".into(), "gzip, br, zstd, deflate".into()),
    ];
    let body = br#"{"useModelParameters":true,"doNotUseMarkdown":true}"#.to_vec();
    Ok(stravia_vendor_sdk::net::Request {
        method: "POST".into(),
        url,
        headers: net_fields(headers),
        body,
    })
}

pub(crate) fn execute(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    _request: DiscoverRequest,
) -> Result<DiscoverResponse, PluginError> {
    let req = available_models_request(provider)?;
    let response = host.http_start(req, &shell_net_options())?;
    let status = response.status()?;
    let payload = read_http_body(&response, MAX_JSON_BODY)?;
    if !(200..300).contains(&status) {
        let kind = if matches!(status, 401 | 403) {
            ErrorKind::Auth
        } else {
            ErrorKind::upstream(None, None)
        };
        return Err(PluginError {
            kind,
            message: format!(
                "Cursor AvailableModels failed with status {status}: {}",
                String::from_utf8_lossy(&payload)
            ),
            upstream_status: Some(status),
        });
    }
    let parsed: AvailableModelsResponse = serde_json::from_slice(&payload).map_err(|e| {
        common::plugin_error(
            ErrorKind::InvalidResponse,
            format!("invalid Cursor AvailableModels JSON: {e}"),
        )
    })?;
    let mut seen = BTreeSet::new();
    let mut models = Vec::new();
    for model in parsed.models {
        if model.is_hidden == Some(true) {
            continue;
        }
        let id = model.name.trim();
        if id.is_empty() || !seen.insert(id.to_owned()) {
            continue;
        }
        let display_name = model
            .client_display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id)
            .to_owned();
        let mut input_modalities = vec!["text"];
        let mut capabilities = Vec::new();
        if model.supports_images == Some(true) {
            input_modalities.push("image");
            capabilities.push("vision".into());
        }
        if model.supports_thinking == Some(true) {
            capabilities.push("reasoning".into());
        }
        let mut metadata = BTreeMap::new();
        metadata.insert("id".into(), Value::String(id.to_owned()));
        metadata.insert("name".into(), Value::String(display_name.clone()));
        if let Some(server_name) = model
            .server_model_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            metadata.insert(
                "server_model_name".into(),
                Value::String(server_name.into()),
            );
        }
        metadata.insert(
            "modalities".into(),
            json!({
                "input": input_modalities,
                "output": ["text"],
            }),
        );
        if let Some(limit) = model.context_token_limit.filter(|v| *v > 0) {
            metadata.insert("limit".into(), json!({ "context": limit }));
        }
        if let Some(thinking) = model.supports_thinking {
            metadata.insert("reasoning".into(), Value::Bool(thinking));
        }
        models.push(DiscoveredModel {
            id: id.to_owned(),
            display_name,
            family: None,
            selector: None,
            capabilities,
            metadata,
        });
    }
    Ok(DiscoverResponse {
        models,
        next_cursor: None,
    })
}
