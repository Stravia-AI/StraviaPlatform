//! Model discovery via Cursor `AiService/AvailableModels` for Grok Build unified.
//!
//! Filtering, parameter definitions, variants, and context-window selection
//! follow `AvailableModelsResponse.AvailableModel` and `isRunnableAgentModel`
//! from the official Grok Build unified CLI (`xai-grok-agent-host.cjs` 2.0.13).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use stravia_vendor_common::common;
use stravia_vendor_sdk::{
    DiscoverRequest, DiscoverResponse, DiscoveredModel, ErrorKind, GuestHost, PluginError,
    ProviderSnapshot, read_http_body,
};

use crate::proto::ModelParameter;
use crate::{
    CURSOR_SHELL_CLIENT_VERSION, GROK_CLIENT_VERSION, GROK_TUI_APP, MAX_JSON_BODY, access_token,
    api_base_url, grok_shell_user_agent, net_fields, shell_net_options,
};

/// Parameter IDs used by Grok Build / Cursor for reasoning effort tiers
/// (union of `EFFORT_PARAMETER_IDS` and `REASONING_PARAMETER_IDS` in `xai-grok-agent-host.cjs`).
pub(crate) const EFFORT_PARAMETER_IDS: &[&str] =
    &["reasoning", "effort", "reasoning_effort", "thought_level"];

pub(crate) const DEFAULT_REASONING_PARAMETER_ID: &str = "reasoning";
const CONTEXT_PARAMETER_ID: &str = "context";

pub(crate) const META_PARAMETERS_KNOWN: &str = "grok_parameters_known";
pub(crate) const META_REASONING_PARAMETER_ID: &str = "grok_reasoning_parameter_id";
pub(crate) const META_DEFAULT_PARAMETERS: &str = "grok_default_parameters";
pub(crate) const META_MAX_MODE_ONLY: &str = "grok_max_mode_only";
pub(crate) const META_VARIANTS: &str = "grok_variants";
pub(crate) const META_CONTEXT_LIMIT_FOR_MAX_MODE: &str = "grok_context_token_limit_for_max_mode";

/// Compact persisted representation of `AvailableModelsResponse.ModelVariantConfig`
/// used during inference to resolve parameter combinations and `max_mode`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StoredModelVariant {
    #[serde(default)]
    pub(crate) parameters: Vec<ModelParameter>,
    #[serde(default)]
    pub(crate) is_max_mode: bool,
    #[serde(default)]
    pub(crate) is_default_non_max: bool,
    #[serde(default)]
    pub(crate) is_default_max: bool,
}

/// Port of `getDefaultVariant` from `xai-grok-agent-host.cjs`.
pub(crate) fn default_variant(
    variants: &[StoredModelVariant],
    want_max: bool,
) -> Option<&StoredModelVariant> {
    if variants.is_empty() {
        return None;
    }
    variants
        .iter()
        .find(|v| {
            if want_max {
                v.is_default_max
            } else {
                v.is_default_non_max
            }
        })
        .or_else(|| variants.iter().find(|v| v.is_max_mode == want_max))
        .or_else(|| variants.first())
}

#[derive(Debug, Deserialize)]
struct AvailableModelsResponse {
    #[serde(default)]
    models: Vec<AvailableModel>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DegradationStatus {
    Unspecified,
    Degraded,
    Disabled,
}

impl DegradationStatus {
    fn is_disabled(self) -> bool {
        matches!(self, Self::Disabled)
    }
}

impl<'de> Deserialize<'de> for DegradationStatus {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        let status = match &value {
            Value::Number(num) => match num.as_i64() {
                Some(2) => Self::Disabled,
                Some(1) => Self::Degraded,
                _ => Self::Unspecified,
            },
            Value::String(text) => match text.trim().to_ascii_uppercase().as_str() {
                "DISABLED" | "DEGRADATION_STATUS_DISABLED" => Self::Disabled,
                "DEGRADED" | "DEGRADATION_STATUS_DEGRADED" => Self::Degraded,
                _ => Self::Unspecified,
            },
            _ => Self::Unspecified,
        };
        Ok(status)
    }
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
    supports_agent: Option<bool>,
    #[serde(default)]
    only_supports_cmd_k: Option<bool>,
    #[serde(default)]
    degradation_status: Option<DegradationStatus>,
    #[serde(default)]
    requires_data_retention: Option<bool>,
    #[serde(default)]
    reason_for_zdr_consent_block: Option<String>,
    #[serde(default)]
    supports_non_max_mode: Option<bool>,
    #[serde(default)]
    context_token_limit: Option<i64>,
    #[serde(default)]
    context_token_limit_for_max_mode: Option<i64>,
    #[serde(default)]
    supports_thinking: Option<bool>,
    #[serde(default)]
    supports_images: Option<bool>,
    #[serde(default)]
    tagline: Option<String>,
    #[serde(default)]
    parameter_definitions: Vec<ModelParameterDefinition>,
    #[serde(default)]
    variants: Vec<ModelVariantConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelParameterDefinition {
    id: String,
    #[serde(default)]
    parameter_type: Option<ModelParameterType>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelParameterType {
    #[serde(default)]
    enum_parameter: Option<EnumParameterDefinition>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EnumParameterDefinition {
    #[serde(default)]
    values: Vec<ParameterOptionValue>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ParameterOptionValue {
    value: String,
    #[serde(default)]
    blocked_by_admin_allowlist: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelVariantConfig {
    #[serde(default)]
    parameter_values: Vec<WireParameterValue>,
    #[serde(default)]
    is_max_mode: bool,
    #[serde(default)]
    is_default_max_config: Option<bool>,
    #[serde(default)]
    is_default_non_max_config: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireParameterValue {
    id: String,
    value: String,
}

/// Exact port of `isRunnableAgentModel` + `isModelBlockedByZdrConsent` from
/// `xai-grok-agent-host.cjs` (Grok Build unified 2.0.13), which defines the
/// model set exposed in the official CLI `/model` picker and `Available models`.
fn is_runnable_agent_model(model: &AvailableModel) -> bool {
    if model.name.trim().is_empty() {
        return false;
    }
    if model.supports_agent == Some(false) || model.only_supports_cmd_k == Some(true) {
        return false;
    }
    if model
        .degradation_status
        .is_some_and(DegradationStatus::is_disabled)
    {
        return false;
    }
    if model.requires_data_retention == Some(true) && model.reason_for_zdr_consent_block.is_some() {
        return false;
    }
    true
}

fn is_valid_effort_value(value: &str) -> bool {
    !value.is_empty()
        && !value.chars().any(char::is_control)
        && !value.eq_ignore_ascii_case("default")
        && !value.eq_ignore_ascii_case("null")
}

fn extract_effort_parameter(
    definitions: &[ModelParameterDefinition],
    variants: &[StoredModelVariant],
) -> Option<(String, Vec<String>)> {
    for &candidate_id in EFFORT_PARAMETER_IDS {
        if let Some(def) = definitions.iter().find(|def| def.id.trim() == candidate_id)
            && let Some(enum_param) = def
                .parameter_type
                .as_ref()
                .and_then(|pt| pt.enum_parameter.as_ref())
        {
            let has_blocked = enum_param
                .values
                .iter()
                .any(|v| v.blocked_by_admin_allowlist == Some(true));
            let mut seen = BTreeSet::new();
            let mut efforts = Vec::new();
            for option in &enum_param.values {
                if has_blocked && option.blocked_by_admin_allowlist == Some(true) {
                    continue;
                }
                let trimmed = option.value.trim();
                if is_valid_effort_value(trimmed) && seen.insert(trimmed.to_ascii_lowercase()) {
                    efforts.push(trimmed.to_owned());
                }
            }
            if !efforts.is_empty() {
                return Some((candidate_id.to_owned(), efforts));
            }
        }
    }

    // Fallback when `parameterDefinitions` is omitted/empty but `variants` carry effort values.
    for &candidate_id in EFFORT_PARAMETER_IDS {
        let mut seen = BTreeSet::new();
        let mut efforts = Vec::new();
        for variant in variants {
            for param in &variant.parameters {
                if param.id == candidate_id {
                    let trimmed = param.value.trim();
                    if is_valid_effort_value(trimmed) && seen.insert(trimmed.to_ascii_lowercase()) {
                        efforts.push(trimmed.to_owned());
                    }
                }
            }
        }
        if !efforts.is_empty() {
            return Some((candidate_id.to_owned(), efforts));
        }
    }

    None
}

fn parse_positive_tokens(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(n) = trimmed.parse::<i64>() {
        return (n > 0).then_some(n);
    }
    let (num_part, multiplier) = match trimmed.as_bytes().last().copied() {
        Some(b'k' | b'K') => (&trimmed[..trimmed.len() - 1], 1_000i64),
        Some(b'm' | b'M') => (&trimmed[..trimmed.len() - 1], 1_000_000i64),
        _ => return None,
    };
    let base = num_part.trim().parse::<i64>().ok()?;
    base.checked_mul(multiplier).filter(|v| *v > 0)
}

fn context_limit_from_parameters(
    definitions: &[ModelParameterDefinition],
    default: Option<&StoredModelVariant>,
) -> Option<i64> {
    if let Some(limit) = default.and_then(|variant| {
        variant
            .parameters
            .iter()
            .find(|param| param.id == CONTEXT_PARAMETER_ID)
            .and_then(|param| parse_positive_tokens(&param.value))
    }) {
        return Some(limit);
    }
    definitions
        .iter()
        .find(|def| def.id.trim() == CONTEXT_PARAMETER_ID)
        .and_then(|def| def.parameter_type.as_ref()?.enum_parameter.as_ref())
        .and_then(|enum_param| {
            enum_param
                .values
                .iter()
                .filter(|v| v.blocked_by_admin_allowlist != Some(true))
                .find_map(|v| parse_positive_tokens(&v.value))
        })
}

fn resolve_context_limit(
    model: &AvailableModel,
    effective_max_mode: bool,
    default: Option<&StoredModelVariant>,
) -> Option<i64> {
    let base = model.context_token_limit.filter(|v| *v > 0);
    let max_mode = model.context_token_limit_for_max_mode.filter(|v| *v > 0);
    if effective_max_mode {
        max_mode
            .or(base)
            .or_else(|| context_limit_from_parameters(&model.parameter_definitions, default))
    } else {
        base.or(max_mode)
            .or_else(|| context_limit_from_parameters(&model.parameter_definitions, default))
    }
}

fn normalize_variants(raw_variants: &[ModelVariantConfig]) -> Vec<StoredModelVariant> {
    raw_variants
        .iter()
        .map(|variant| {
            let parameters = variant
                .parameter_values
                .iter()
                .filter_map(|pv| {
                    let id = pv.id.trim();
                    let value = pv.value.trim();
                    if id.is_empty() || value.is_empty() {
                        return None;
                    }
                    Some(ModelParameter {
                        id: id.to_owned(),
                        value: value.to_owned(),
                    })
                })
                .collect();
            StoredModelVariant {
                parameters,
                is_max_mode: variant.is_max_mode,
                is_default_non_max: variant.is_default_non_max_config == Some(true),
                is_default_max: variant.is_default_max_config == Some(true),
            }
        })
        .collect()
}

fn sanitize_description(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 || trimmed.chars().any(char::is_control) {
        return None;
    }
    Some(trimmed.to_owned())
}

pub(crate) fn parse_available_models(payload: &[u8]) -> Result<DiscoverResponse, PluginError> {
    let parsed: AvailableModelsResponse = serde_json::from_slice(payload).map_err(|e| {
        common::plugin_error(
            ErrorKind::InvalidResponse,
            format!("invalid Cursor AvailableModels JSON: {e}"),
        )
    })?;
    let mut seen = BTreeSet::new();
    let mut models = Vec::new();
    for model in parsed.models {
        if !is_runnable_agent_model(&model) {
            continue;
        }
        let id = model.name.trim().to_owned();
        if !seen.insert(id.clone()) {
            continue;
        }
        let display_name = model
            .client_display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&id)
            .to_owned();

        let max_mode_only = model.supports_non_max_mode == Some(false);
        let variants = normalize_variants(&model.variants);
        let default = default_variant(&variants, max_mode_only).cloned();
        let effective_max_mode = max_mode_only || default.as_ref().is_some_and(|v| v.is_max_mode);
        let effort_param = extract_effort_parameter(&model.parameter_definitions, &variants);
        let context_limit = resolve_context_limit(&model, effective_max_mode, default.as_ref());

        let mut input_modalities = vec!["text"];
        let mut capabilities = Vec::new();
        if model.supports_images == Some(true) {
            input_modalities.push("image");
            capabilities.push("vision".into());
        }
        let has_thinking_param = model
            .parameter_definitions
            .iter()
            .any(|def| def.id.trim() == "thinking")
            || variants
                .iter()
                .any(|v| v.parameters.iter().any(|p| p.id == "thinking"));
        if model.supports_thinking == Some(true) || effort_param.is_some() || has_thinking_param {
            capabilities.push("reasoning".into());
        }

        let mut metadata = BTreeMap::new();
        metadata.insert("operations".into(), json!(["infer"]));
        metadata.insert("id".into(), Value::String(id.clone()));
        metadata.insert("name".into(), Value::String(display_name.clone()));
        if let Some(description) = sanitize_description(model.tagline.as_deref()) {
            metadata.insert("description".into(), Value::String(description));
        }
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
        if let Some(limit) = context_limit {
            metadata.insert("limit".into(), json!({ "context": limit }));
        }
        if let Some(max_limit) = model.context_token_limit_for_max_mode.filter(|v| *v > 0)
            && Some(max_limit) != context_limit
        {
            metadata.insert(META_CONTEXT_LIMIT_FOR_MAX_MODE.into(), json!(max_limit));
        }
        metadata.insert(META_PARAMETERS_KNOWN.into(), Value::Bool(true));
        if max_mode_only {
            metadata.insert(META_MAX_MODE_ONLY.into(), Value::Bool(true));
        }
        if let Some((param_id, efforts)) = effort_param {
            metadata.insert("reasoning_efforts".into(), json!(efforts));
            metadata.insert(META_REASONING_PARAMETER_ID.into(), Value::String(param_id));
        }
        if let Some(default_variant) = default
            && !default_variant.parameters.is_empty()
        {
            metadata.insert(
                META_DEFAULT_PARAMETERS.into(),
                serde_json::to_value(&default_variant.parameters).expect("serialize parameters"),
            );
        }
        if !variants.is_empty() {
            metadata.insert(
                META_VARIANTS.into(),
                serde_json::to_value(&variants).expect("serialize variants"),
            );
        }
        models.push(DiscoveredModel {
            id,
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
        ("x-cursor-host-app-name".into(), GROK_TUI_APP.into()),
        ("accept".into(), "*/*".into()),
        (
            "user-agent".into(),
            format!(
                "grok-pager/{GROK_CLIENT_VERSION} {}",
                grok_shell_user_agent()
            ),
        ),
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
    parse_available_models(&payload)
}
