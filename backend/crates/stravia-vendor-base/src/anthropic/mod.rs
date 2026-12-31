use stravia_vendor_common::common;
use stravia_vendor_common::connection_check as common_check;
use stravia_vendor_common::origin::ANTHROPIC;

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use stravia_protocol_contract::protocol::ids::ANTHROPIC_MESSAGES_2023_06_01;
use stravia_vendor_sdk::{
    Capability, ChannelDescriptor, ConfigField, ConfigFieldKind, ConfigGroup,
    ConfigValidationResponse, ConnectionCheckResponse, ConnectionCheckVerification,
    DataCompatibility, DiscoverRequest, DiscoverResponse, DiscoveredModel, ErrorKind, GuestHost,
    MODELS_SOURCE_CATALOG, NetworkDeclaration, Operation, OperationInput, OperationOutput,
    PluginError, ProviderDescriptor, ProviderSnapshot, ValidationIssue,
};

const VENDOR_ID: &str = "anthropic";
const DEFAULT_CHANNEL: &str = "default";
const MAX_ERROR_BODY: usize = 256 * 1024;
const MAX_MODELS_BODY: usize = 4 * 1024 * 1024;

pub(crate) fn descriptor(vendor_id: &str) -> Option<ProviderDescriptor> {
    (vendor_id == VENDOR_ID).then(anthropic_descriptor)
}

fn anthropic_descriptor() -> ProviderDescriptor {
    let capabilities = BTreeSet::from([
        Capability::Infer,
        Capability::ModelDiscovery,
        Capability::ConfigValidation,
    ]);
    ProviderDescriptor {
        provider_id: VENDOR_ID.into(),
        icon_svg: None,
        image_reference_limits: Default::default(),
        default_image_reference_limit: None,
        supports_transparent_image_background: false,
        catalog_id: Some(VENDOR_ID.into()),
        display_name: "Anthropic".into(),
        description: Some("Anthropic Messages API.".into()),
        channels: vec![ChannelDescriptor {
            id: DEFAULT_CHANNEL.into(),
            catalog_id: None,
            name: crate::messages::anthropic_api_channel(),
            description: Some(crate::messages::anthropic_api_channel_description()),
            auth: None,
            protocol: Some("anthropic-messages".into()),
            protocols: Vec::new(),
            static_protocol: Some(stravia_vendor_sdk::StaticProtocol::Configured),
            default_base_url: Some("https://api.anthropic.com".into()),
            default_models_source: None,
            consumes_catalog_models: false,
            capabilities: capabilities.clone(),
            client_header_names: BTreeSet::new(),
            inference_caps: stravia_vendor_sdk::ChannelInferenceCaps::new(
                [],
                stravia_vendor_sdk::CapabilitySupport::Unsupported,
            ),
            supports_native_agent_message: false,
            model_capabilities: BTreeSet::new(),
        }],
        capabilities,
        website: None,
        implementation: None,
        config_groups: vec![ConfigGroup {
            id: "authentication".into(),
            label: crate::messages::authentication_group(),
            generator: None,
        }],
        config_fields: vec![ConfigField {
            key: "apiKey".into(),
            label: crate::messages::api_key(),
            description: Some(crate::messages::anthropic_api_key_description()),
            kind: ConfigFieldKind::String { multiline: false },
            required: false,
            default_json: None,
            group: Some("authentication".into()),
            secret: true,
            min: None,
            max: None,
            max_length: Some(8192),
            pattern: None,
            visible_when: None,
        }],
        network: NetworkDeclaration {
            base_url_field: None,
            extra_origins: Vec::new(),
            field_origins: Vec::new(),
        },
        data_compat: DataCompatibility::default(),
    }
}

pub(crate) fn execute(
    vendor_id: &str,
    host: &GuestHost,
    operation: Operation,
    channel: &str,
    input: OperationInput,
) -> Result<OperationOutput, PluginError> {
    if vendor_id != VENDOR_ID {
        return Err(unsupported("vendor is not owned by the Anthropic module"));
    }
    if input.operation() != operation {
        return Err(invalid("operation input does not match operation"));
    }
    match (channel, input) {
        (DEFAULT_CHANNEL, OperationInput::Infer { provider, request }) => {
            infer(host, provider, request)
        }
        (DEFAULT_CHANNEL, OperationInput::Discover { provider, request }) => {
            discover(host, provider, request)
        }
        (
            DEFAULT_CHANNEL,
            OperationInput::ConfigValidation {
                provider: _,
                request,
            },
        ) => Ok(OperationOutput::ConfigValidation(
            ConfigValidationResponse {
                issues: validate_config(&request.options),
                proposed_base_url: None,
                normalized_options: None,
                fallback_options: None,
            },
        )),
        (DEFAULT_CHANNEL, _) => Err(unsupported(
            "operation is not supported by this Anthropic channel",
        )),
        _ => Err(unsupported("unknown Anthropic channel")),
    }
}

fn infer(
    host: &GuestHost,
    provider: ProviderSnapshot,
    mut request: stravia_protocol_contract::protocol::ir::AiRequest,
) -> Result<OperationOutput, PluginError> {
    let model = required_model(&provider)?;
    request.model = model.into();
    let selected_protocol = common::endpoint(&provider.protocol)
        .map_err(|_| unsupported("Anthropic provider protocol is not registered"))?;
    if selected_protocol != ANTHROPIC_MESSAGES_2023_06_01 {
        return Err(unsupported(
            "Anthropic requires the Anthropic Messages protocol",
        ));
    }
    // Only the confirmed Anthropic API adapter adds this display default.
    // Messages-compatible vendors retain their natural return behavior.
    if provider.provider_id == VENDOR_ID
        && request.reasoning.summary.is_none()
        && request.reasoning.level != Some(stravia_protocol_contract::thinking::ThinkingLevel::Off)
        && request
            .reasoning
            .target_control
            .as_ref()
            .is_some_and(|control| !control.is_hidden() && !control.is_off())
    {
        request.reasoning.summary =
            Some(stravia_protocol_contract::protocol::ir::ReasoningSummary::Auto);
    }
    let display = match request.reasoning.summary {
        Some(stravia_protocol_contract::protocol::ir::ReasoningSummary::None) => Some("omitted"),
        Some(_) => Some("summarized"),
        None => None,
    };
    let encoded = crate::parameters::encode(
        &provider,
        &ANTHROPIC_MESSAGES_2023_06_01.to_string(),
        request,
    )?;
    let mut body = encoded.body;
    if let Some(thinking) = body.get_mut("thinking").and_then(Value::as_object_mut)
        && !matches!(
            thinking.get("type").and_then(Value::as_str),
            Some("disabled" | "between_tools")
        )
        && let Some(display) = display
    {
        thinking.insert("display".into(), Value::String(display.into()));
    }
    let codec_headers = encoded.headers;
    let egress_path = encoded.path;
    let mut headers = common::header_pairs(&codec_headers);

    set_header(&mut headers, "content-type", "application/json".into());
    set_header(
        &mut headers,
        "accept",
        "text/event-stream, application/json".into(),
    );
    set_header(&mut headers, "anthropic-version", "2023-06-01".into());
    headers.remove("x-api-key");
    if let Some(api_key) = credential(&provider, "apiKey") {
        headers.append("x-api-key", api_key.as_bytes());
    }
    let url = common::endpoint_url(&provider.base_url, &egress_path)?;
    let body =
        serde_json::to_vec(&body).map_err(|_| invalid("Anthropic request could not be encoded"))?;
    host.emit_started()?;
    let response = host.http_start(
        stravia_vendor_sdk::net::Request {
            method: "POST".into(),
            url,
            headers,
            body,
        },
        &crate::net_options(),
    )?;
    ensure_success(
        &response,
        "Anthropic inference",
        ANTHROPIC.matches_base(&provider.base_url),
        Some(crate::generic::classify_anthropic_error),
    )?;
    common::decode_inference_with_error_classifier(
        host,
        &ANTHROPIC_MESSAGES_2023_06_01.to_string(),
        response,
        common::HttpResponseMode::HeaderDetected,
        crate::generic::classify_anthropic_error,
    )
}

fn discover(
    host: &GuestHost,
    provider: ProviderSnapshot,
    request: DiscoverRequest,
) -> Result<OperationOutput, PluginError> {
    let mut url = match provider
        .operation_metadata
        .get("models_source")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|source| !source.is_empty() && *source != MODELS_SOURCE_CATALOG)
    {
        Some(source) => source.to_owned(),
        None => common::endpoint_url(&provider.base_url, "/v1/models")?,
    };
    let official_models = ANTHROPIC.matches_models(&url);
    if let Some(cursor) = request
        .cursor
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        url.push(if url.contains('?') { '&' } else { '?' });
        url.push_str("after_id=");
        url.push_str(&percent_encode(cursor));
    }
    let mut headers = vec![
        ("accept".into(), "application/json".into()),
        ("anthropic-version".into(), "2023-06-01".into()),
    ];
    if let Some(api_key) = credential(&provider, "apiKey") {
        headers.push(("x-api-key".into(), api_key.into()));
    }
    let response = host.http_start(
        stravia_vendor_sdk::net::Request {
            method: "GET".into(),
            url,
            headers: crate::fields(headers),
            body: Vec::new(),
        },
        &crate::net_options(),
    )?;
    ensure_success(
        &response,
        "Anthropic model discovery",
        official_models,
        None,
    )?;
    let bytes = stravia_vendor_sdk::read_http_body(&response, MAX_MODELS_BODY)?;
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| retryable("Anthropic model discovery returned invalid JSON"))?;
    parse_discovery(&value, official_models)
}

fn parse_discovery(value: &Value, official_models: bool) -> Result<OperationOutput, PluginError> {
    let entries = value
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| retryable("Anthropic model discovery response has no model list"))?;
    let models = entries
        .iter()
        .filter_map(|entry| {
            let id = entry.get("id")?.as_str()?.trim();
            if id.is_empty() {
                return None;
            }
            let display_name = entry
                .get("display_name")
                .and_then(Value::as_str)
                .unwrap_or(id)
                .to_owned();
            let mut metadata = entry
                .as_object()
                .map(stravia_vendor_common::thinking::source_metadata)
                .unwrap_or_default();
            if official_models {
                metadata
                    .entry("operations".into())
                    .or_insert_with(|| serde_json::json!(["infer"]));
            }
            if let Some(caps_obj) = entry.get("capabilities").filter(|value| value.is_object()) {
                metadata.insert("anthropic_capabilities".into(), caps_obj.clone());
                if !metadata.contains_key("reasoning_efforts") {
                    stravia_vendor_common::ensure_native_platform();
                    if let Ok(profile) = stravia_vendor_sdk::platform::evaluate_anthropic_thinking(
                        &stravia_vendor_sdk::platform::EvaluateAnthropicThinkingInput {
                            model_id: id.to_owned(),
                            raw_capabilities: Some(caps_obj.clone()),
                            declared_efforts: None,
                            capabilities_override: None,
                        },
                    ) {
                        let efforts: Vec<Value> = profile
                            .discovery_efforts
                            .into_iter()
                            .map(Value::String)
                            .collect();
                        if !efforts.is_empty() {
                            metadata.insert("reasoning_efforts".into(), Value::Array(efforts));
                        }
                    }
                }
            }
            let capabilities = entry
                .get("capabilities")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            Some(DiscoveredModel {
                id: id.into(),
                display_name,
                family: entry
                    .get("family")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| Some("claude".into())),
                selector: entry
                    .get("selector")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                capabilities,
                metadata,
            })
        })
        .collect();
    let next_cursor = value
        .get("has_more")
        .and_then(Value::as_bool)
        .filter(|has_more| *has_more)
        .and_then(|_| value.get("last_id").and_then(Value::as_str))
        .map(str::to_owned);
    Ok(OperationOutput::Discover(DiscoverResponse {
        models,
        next_cursor,
    }))
}

#[test]
fn official_inventory_declares_dialogue_only_for_official_models() {
    let data = serde_json::json!({"data":[{"id":"new", "capabilities":{"thinking":{"supported":true}}}, {"id":"disabled", "operations":[]}]});
    for official in [true, false] {
        let OperationOutput::Discover(page) = parse_discovery(&data, official).unwrap() else {
            panic!("expected discovery")
        };
        assert_eq!(
            page.models[0].metadata.get("operations").cloned(),
            official.then(|| serde_json::json!(["infer"]))
        );
        assert_eq!(page.models[1].metadata["operations"], serde_json::json!([]));
    }
}

/// Read the standard models endpoint at the configured base URL, ignoring
/// catalog and static model overrides so the request reaches the actual
/// egress endpoint.
pub(crate) fn connection_check(
    host: &GuestHost,
    provider: &ProviderSnapshot,
) -> Result<ConnectionCheckResponse, PluginError> {
    let url = common::endpoint_url(&provider.base_url, "/v1/models")?;
    let api_key = credential(provider, "apiKey");
    let mut headers = vec![
        ("accept".into(), "application/json".into()),
        ("anthropic-version".into(), "2023-06-01".into()),
    ];
    if let Some(api_key) = api_key {
        headers.push(("x-api-key".into(), api_key.into()));
    }
    let response = host.http_start(
        stravia_vendor_sdk::net::Request {
            method: "GET".into(),
            url,
            headers: crate::fields(headers),
            body: Vec::new(),
        },
        &crate::net_options(),
    )?;
    let value = common_check::read_json(&response)?;
    crate::connection_check::validate_models(&value, &["data", "models"], &["id", "name"])?;
    Ok(ConnectionCheckResponse {
        verified: if api_key.is_some() && ANTHROPIC.matches_base(&provider.base_url) {
            ConnectionCheckVerification::EndpointAndCredentials
        } else {
            // A custom base URL may serve a public inventory that ignores the
            // attached credential, so the successful read only proves the
            // endpoint.
            ConnectionCheckVerification::Endpoint
        },
    })
}

fn validate_config(options: &BTreeMap<String, Value>) -> Vec<ValidationIssue> {
    if options.get("apiKey").is_none() {
        Vec::new()
    } else {
        vec![ValidationIssue {
            field: Some("apiKey".into()),
            code: "secret_in_options".into(),
            message: crate::messages::secret_in_options(),
        }]
    }
}

fn set_header(headers: &mut stravia_vendor_sdk::net::Fields, name: &str, value: String) {
    headers.remove(name);
    headers.append(name, value.into_bytes());
}

fn percent_encode(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn required_model(provider: &ProviderSnapshot) -> Result<&str, PluginError> {
    provider
        .model
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty() && *value != "*")
        .ok_or_else(|| invalid("Anthropic inference requires an upstream model"))
}

fn credential<'a>(provider: &'a ProviderSnapshot, key: &str) -> Option<&'a str> {
    provider
        .credentials
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn ensure_success(
    response: &stravia_vendor_sdk::net::HttpResponse,
    label: &str,
    official_anthropic: bool,
    classify: Option<fn(&Value, bool) -> Option<PluginError>>,
) -> Result<u16, PluginError> {
    let status = response.status()?;
    if (200..300).contains(&status) {
        return Ok(status);
    }
    let headers = response.headers()?;
    let bytes = stravia_vendor_sdk::read_http_body(response, MAX_ERROR_BODY)?;
    if official_anthropic
        && let Some(account_hold) =
            stravia_vendor_common::account_hold::classify_anthropic_account_hold(status, &bytes)
    {
        return Err(account_hold);
    }
    // 上游明确拒绝签名或密文时，按请求级 ProtectedReasoningRejected 结束。
    if let Some(classify) = classify
        && let Ok(value) = serde_json::from_slice::<Value>(&bytes)
        && let Some(mut error) = classify(&value, false)
    {
        error.upstream_status.get_or_insert(status);
        return Err(error);
    }
    let mut error = common::anthropic_upstream_error(status, &headers, &bytes);
    error.message = format!("{label} failed: {}", error.message);
    Err(error)
}

pub(super) fn invalid(message: impl Into<String>) -> PluginError {
    PluginError {
        kind: ErrorKind::Invalid,
        message: message.into(),
        upstream_status: None,
    }
}

fn retryable(message: impl Into<String>) -> PluginError {
    common::model_error(
        stravia_protocol_contract::protocol::ir::AiErrorKind::ServerError,
        message,
    )
}

pub(super) fn unsupported(message: impl Into<String>) -> PluginError {
    PluginError {
        kind: ErrorKind::Unsupported,
        message: message.into(),
        upstream_status: None,
    }
}
