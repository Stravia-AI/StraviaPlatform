use crate::inference::{Body, Inference};
use std::collections::{BTreeMap, BTreeSet};
use stravia_vendor_common::common;
use stravia_vendor_common::connection_check as common_check;
use stravia_vendor_common::origin::{OPENAI, official_openai_origin, official_openai_transport};
use stravia_vendor_sdk::codec::EncodePatch;

use serde_json::Value;
use stravia_protocol_contract::protocol::ids::{
    OPEN_RESPONSES_2026_04_24, OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
};
use stravia_protocol_contract::protocol::ir::{
    AiRequest, ContentBlock, MediaSource, MessageContent, Role,
};
use stravia_vendor_sdk::{
    Capability, ChannelDescriptor, ConfigField, ConfigFieldKind, ConfigGroup,
    ConfigValidationResponse, ConnectionCheckResponse, ConnectionCheckVerification,
    DataCompatibility, DiscoverRequest, DiscoverResponse, DiscoveredModel, ErrorKind, GuestHost,
    MODELS_SOURCE_CATALOG, NetworkDeclaration, Operation, OperationInput, OperationOutput,
    OriginDeclaration, PluginError, ProviderDescriptor, ProviderSnapshot, TransportPreference,
    ValidationIssue,
};

const VENDOR_ID: &str = "openai";
const DEFAULT_CHANNEL: &str = "default";
const MAX_ERROR_BODY: usize = 256 * 1024;
const MAX_MODELS_BODY: usize = 4 * 1024 * 1024;

pub(crate) fn descriptor(vendor_id: &str) -> Option<ProviderDescriptor> {
    (vendor_id == VENDOR_ID).then(openai_descriptor)
}

fn openai_descriptor() -> ProviderDescriptor {
    let capabilities = BTreeSet::from([
        Capability::Infer,
        Capability::Compact,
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
        display_name: "OpenAI".into(),
        description: Some("OpenAI API-key integration for ordinary API endpoints.".into()),
        channels: vec![ChannelDescriptor {
            id: DEFAULT_CHANNEL.into(),
            catalog_id: None,
            name: crate::messages::openai_api_channel(),
            description: Some(crate::messages::openai_api_channel_description()),
            auth: None,
            protocol: Some("openai-compatible".into()),
            protocols: Vec::new(),
            static_protocol: None,
            default_base_url: Some("https://api.openai.com/v1".into()),
            default_models_source: None,
            consumes_catalog_models: false,
            capabilities: capabilities.clone(),
            client_header_names: BTreeSet::new(),
            inference_caps: stravia_vendor_sdk::ChannelInferenceCaps::new(
                [stravia_vendor_sdk::ChannelFeature::ToolSearch],
                stravia_vendor_sdk::CapabilitySupport::Supported,
            ),
            supports_native_agent_message: true,
            model_capabilities: BTreeSet::new(),
        }],
        capabilities,
        website: None,
        implementation: None,
        config_groups: vec![
            ConfigGroup {
                id: "authentication".into(),
                label: crate::messages::authentication_group(),
                generator: None,
            },
            ConfigGroup {
                id: "advanced".into(),
                label: crate::messages::advanced_group(),
                generator: None,
            },
        ],
        config_fields: vec![
            ConfigField {
                key: "apiKey".into(),
                label: crate::messages::api_key(),
                description: Some(crate::messages::openai_api_key_description()),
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
            },
            ConfigField {
                key: "websocket_url".into(),
                label: crate::messages::responses_websocket_url(),
                description: Some(crate::messages::responses_websocket_url_description()),
                kind: ConfigFieldKind::String { multiline: false },
                required: false,
                default_json: None,
                group: Some("advanced".into()),
                secret: false,
                min: None,
                max: None,
                max_length: Some(4096),
                pattern: Some(r"^wss?://.+".into()),
                visible_when: None,
            },
        ],
        network: NetworkDeclaration {
            base_url_field: None,
            extra_origins: vec![OriginDeclaration {
                scheme: "wss".into(),
                host: "api.openai.com".into(),
                port: None,
            }],
            field_origins: vec!["websocket_url".into()],
        },
        data_compat: DataCompatibility::default(),
    }
}

pub(crate) fn select_protocol(
    operation: Operation,
    channel: &str,
    provider: &ProviderSnapshot,
    request: &AiRequest,
) -> Result<String, PluginError> {
    if !matches!(operation, Operation::Infer | Operation::Compact) || channel != DEFAULT_CHANNEL {
        return Ok(provider.protocol.clone());
    }
    stravia_vendor_common::ensure_native_platform();
    // 选协议时宿主尚未把录音资产物化为内联数据。纯音频请求不能因当前
    // 载体尚不可编码而退回只接收 WAV/MP3 的 Chat Completions。
    let pending_audio = || {
        request.items.iter().any(|item| {
        matches!(item.role, Role::User | Role::Tool)
            && matches!(&item.content, MessageContent::Blocks(parts) if parts.iter().any(|part| {
                matches!(part, ContentBlock::Audio { source: MediaSource::Url(url) }
                    if url.starts_with("stravia://artifacts/"))
            }))
    })
    };
    if stravia_vendor_sdk::codec::can_encode_request(
        &OPEN_RESPONSES_2026_04_24.to_string(),
        request,
    ) || pending_audio()
    {
        return Ok(OPEN_RESPONSES_2026_04_24.to_string());
    }

    Ok(provider.protocol.clone())
}

pub(crate) fn execute(
    vendor_id: &str,
    host: &GuestHost,
    operation: Operation,
    channel: &str,
    input: OperationInput,
) -> Result<OperationOutput, PluginError> {
    if vendor_id != VENDOR_ID || channel != DEFAULT_CHANNEL {
        return Err(unsupported(
            "provider channel is not owned by the OpenAI API profile",
        ));
    }
    if input.operation() != operation {
        return Err(invalid("operation input does not match operation"));
    }
    match input {
        OperationInput::Infer { provider, request } => infer(
            host,
            provider,
            Inference::Request(Box::new(request)),
            Operation::Infer,
        ),
        OperationInput::InferHandle { provider, handle } => {
            infer(host, provider, Inference::Handle(handle), Operation::Infer)
        }
        OperationInput::Compact { provider, request } => execute_compact(host, provider, request),
        OperationInput::Discover { provider, request } => discover(host, provider, request),
        OperationInput::ConfigValidation {
            provider: _,
            request,
        } => Ok(OperationOutput::ConfigValidation(
            ConfigValidationResponse {
                issues: validate_config(&request.options),
                proposed_base_url: None,
                normalized_options: None,
                fallback_options: None,
            },
        )),
        _ => Err(unsupported(
            "operation is not supported by the OpenAI API channel",
        )),
    }
}

pub(crate) fn execute_compact(
    host: &GuestHost,
    provider: ProviderSnapshot,
    request: AiRequest,
) -> Result<OperationOutput, PluginError> {
    infer(
        host,
        provider,
        Inference::Request(Box::new(request)),
        Operation::Compact,
    )
}

fn infer(
    host: &GuestHost,
    provider: ProviderSnapshot,
    request: Inference,
    operation: Operation,
) -> Result<OperationOutput, PluginError> {
    let model = required_model(&provider)?;
    let protocol = common::endpoint(&provider.protocol)
        .map_err(|_| unsupported("OpenAI provider protocol is not registered"))?;
    if protocol != OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1 && protocol != OPEN_RESPONSES_2026_04_24 {
        return Err(unsupported(
            "protocol is not supported by the OpenAI vendor",
        ));
    }
    if operation == Operation::Compact && protocol != OPEN_RESPONSES_2026_04_24 {
        return Err(unsupported(
            "native compaction requires the Open Responses protocol",
        ));
    }
    stravia_vendor_common::ensure_native_platform();
    let websocket = operation == Operation::Infer
        && provider.transport_preference() != TransportPreference::HttpOnly
        && protocol == OPEN_RESPONSES_2026_04_24
        && (official_openai_origin(&provider.base_url)
            || configured_websocket_url(&provider).is_some());
    let websocket_url = websocket
        .then(|| responses_websocket_url(&provider))
        .transpose()?;
    let project_agent_messages = protocol != OPEN_RESPONSES_2026_04_24
        || !native_agent_origin(&provider, websocket_url.as_deref());
    let patch = EncodePatch {
        project_agent_messages,
        unstored_prompt_cache_key: (protocol == OPEN_RESPONSES_2026_04_24)
            .then(|| transport_affinity(&provider).map(str::to_owned))
            .flatten(),
        ..Default::default()
    };
    let (encoded, preserve_upstream_errors) = request.encode(
        &provider,
        &protocol.to_string(),
        model,
        websocket_url.as_deref(),
        patch,
        |mut request| {
            let preserve = operation == Operation::Infer
                && protocol == OPEN_RESPONSES_2026_04_24
                && stravia_protocol_contract::protocol::ir::compaction::native_compaction_requested(
                    &request,
                );
            if operation == Operation::Compact {
                stravia_vendor_sdk::codec::prepare_responses_compaction_request(&mut request)
                    .map_err(|err| err.into_request_plugin_error())?;
            }
            if project_agent_messages {
                for item in &mut request.items {
                    item.project_agent_message().map_err(unsupported)?;
                }
            }
            let mut encoded = crate::parameters::encode_for_transport(
                &provider,
                &protocol.to_string(),
                request,
                websocket_url.as_deref(),
            )?;
            if protocol == OPEN_RESPONSES_2026_04_24 {
                prepare_responses_body(&provider, &mut encoded.body)?;
            }
            Ok((encoded, preserve))
        },
    )?;
    let body = encoded.body;
    if let Some(url) = websocket_url {
        return infer_responses_websocket(
            host,
            &provider,
            url,
            body,
            &encoded.headers,
            preserve_upstream_errors,
        );
    }
    let url = endpoint(&provider.base_url, &encoded.path);
    let mut headers = common::header_pairs(&encoded.headers);
    headers.remove("content-type");
    headers.append("content-type", "application/json");
    if headers.get("accept").is_none() {
        headers.append("accept", "text/event-stream, application/json");
    }
    headers.remove("authorization");
    if let Some(api_key) = credential(&provider, "apiKey") {
        headers.append("authorization", format!("Bearer {api_key}"));
    }
    let response = body.post(host, &url, headers)?;
    let official_openai = official_openai_origin(&provider.base_url);
    match operation {
        Operation::Infer => {
            if preserve_upstream_errors {
                common::decode_inference_preserving_upstream_errors(
                    host,
                    &protocol.to_string(),
                    response,
                    common::HttpResponseMode::HeaderDetected,
                    if official_openai {
                        classify_official_openai_responses_error
                    } else {
                        classify_responses_stream_error
                    },
                )
            } else {
                ensure_success(&response, "OpenAI inference", official_openai)?;
                common::decode_inference_with_error_classifier(
                    host,
                    &protocol.to_string(),
                    response,
                    common::HttpResponseMode::HeaderDetected,
                    if official_openai {
                        classify_official_openai_responses_error
                    } else {
                        classify_responses_stream_error
                    },
                )
            }
        }
        Operation::Compact => common::decode_compaction_preserving_upstream_errors(host, response)
            .map(OperationOutput::Compact),
        _ => Err(invalid(
            "OpenAI codec returned an unexpected operation result",
        )),
    }
}

fn transport_affinity(provider: &ProviderSnapshot) -> Option<&str> {
    provider
        .operation_metadata
        .get("transport_affinity")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn prepare_responses_body(
    provider: &ProviderSnapshot,
    body: &mut Value,
) -> Result<(), PluginError> {
    let object = body
        .as_object_mut()
        .ok_or_else(|| invalid("OpenAI Responses request body must be an object"))?;

    if object.get("store").and_then(Value::as_bool) == Some(false)
        && !object.contains_key("prompt_cache_key")
        && let Some(affinity) = transport_affinity(provider)
    {
        object.insert(
            "prompt_cache_key".into(),
            Value::String(affinity.to_owned()),
        );
    }
    Ok(())
}

fn responses_websocket_url(provider: &ProviderSnapshot) -> Result<String, PluginError> {
    if let Some(url) = configured_websocket_url(provider) {
        return Ok(url.to_owned());
    }
    let url = endpoint(provider.base_url.as_str(), "/v1/responses");
    let mut url = url::Url::parse(&url).map_err(|_| invalid("invalid OpenAI Responses URL"))?;
    if url.scheme() != "https" || url.set_scheme("wss").is_err() {
        return Err(invalid(
            "official OpenAI Responses WebSocket requires an https base URL",
        ));
    }
    Ok(url.into())
}

fn infer_responses_websocket(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    url: String,
    body: Body,
    codec_headers: &[(String, String)],
    preserve_upstream_errors: bool,
) -> Result<OperationOutput, PluginError> {
    let mut headers = common::header_pairs(codec_headers);

    headers.remove("authorization");
    if let Some(api_key) = credential(provider, "apiKey") {
        headers.append("authorization", format!("Bearer {api_key}"));
    }
    let connect = stravia_vendor_sdk::net::ConnectRequest { url, headers };
    let body = match body {
        Body::Handle(handle) => {
            let hint = handle.response_continuation();
            return send_responses_websocket(
                host,
                connect,
                hint.as_ref()
                    .filter(|hint| hint.store == Some(false))
                    .map(|hint| hint.previous_response_id.as_str()),
                hint.is_some(),
                preserve_upstream_errors,
                classify_responses_stream_error,
                |socket| handle.ws_send(socket),
            );
        }
        Body::Local(body) => body,
    };
    let previous_response_id = body
        .get("previous_response_id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty());
    let continuation_id = (body.get("store").and_then(Value::as_bool) == Some(false))
        .then(|| previous_response_id.map(str::to_owned))
        .flatten();
    execute_responses_websocket(
        host,
        connect,
        continuation_id,
        body,
        preserve_upstream_errors,
        classify_responses_stream_error,
    )
}

pub(crate) fn execute_responses_websocket(
    host: &GuestHost,
    request: stravia_vendor_sdk::net::ConnectRequest,
    continuation_id: Option<String>,
    mut body: Value,
    preserve_upstream_errors: bool,
    classify_error: fn(&Value, bool) -> Option<PluginError>,
) -> Result<OperationOutput, PluginError> {
    let continuation_requested = body
        .get("previous_response_id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.trim().is_empty());
    let object = body
        .as_object_mut()
        .ok_or_else(|| invalid("Responses request body must be an object"))?;
    object.remove("stream");
    object.remove("background");
    object.insert("type".into(), Value::String("response.create".into()));
    send_responses_websocket(
        host,
        request,
        continuation_id.as_deref(),
        continuation_requested,
        preserve_upstream_errors,
        classify_error,
        |connection| {
            connection.send(&stravia_vendor_sdk::net::WsMessage::Text(
                serde_json::to_string(&body)
                    .map_err(|_| invalid("Responses WebSocket request could not be encoded"))?,
            ))
        },
    )
}

pub(crate) fn send_responses_websocket(
    host: &GuestHost,
    request: stravia_vendor_sdk::net::ConnectRequest,
    continuation_id: Option<&str>,
    continuation_requested: bool,
    preserve_upstream_errors: bool,
    classify_error: fn(&Value, bool) -> Option<PluginError>,
    send: impl FnOnce(&stravia_vendor_sdk::net::WebSocket) -> Result<(), PluginError>,
) -> Result<OperationOutput, PluginError> {
    let mut options = crate::net_options();
    if let Some(id) = continuation_id {
        options
            .continuation(id)
            .map_err(|error| invalid(error.to_string()))?;
    }
    let connection = host.ws_connect(request, &options)?;
    host.emit_started()?;
    send(&connection)?;
    common::decode_inference_websocket_with_error_classifier(
        host,
        &OPEN_RESPONSES_2026_04_24.to_string(),
        connection,
        preserve_upstream_errors,
        continuation_requested,
        classify_error,
        None,
    )
    .map(|(output, _)| output)
}

fn classify_responses_stream_error(value: &Value, saw_response_event: bool) -> Option<PluginError> {
    (!saw_response_event && protected_reasoning_rejection_event(value)).then(|| PluginError {
        kind: ErrorKind::ProtectedReasoningRejected,
        message: "OpenAI rejected protected reasoning replay".into(),
        upstream_status: None,
    })
}

fn discover(
    host: &GuestHost,
    provider: ProviderSnapshot,
    request: DiscoverRequest,
) -> Result<OperationOutput, PluginError> {
    if request.cursor.is_some() {
        return Err(unsupported(
            "OpenAI model discovery does not support cursor continuation",
        ));
    }
    let url = provider
        .operation_metadata
        .get("models_source")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|source| !source.is_empty() && *source != MODELS_SOURCE_CATALOG)
        .map(str::to_owned)
        .map_or_else(|| common::model_discovery_url(&provider.base_url), Ok)?;
    let official_models = OPENAI.matches_models(&url);
    let mut headers = stravia_vendor_sdk::net::Fields::new();
    headers.append("accept", "application/json");
    if let Some(api_key) = credential(&provider, "apiKey") {
        headers.append("authorization", format!("Bearer {api_key}"));
    }
    let response = host.http_start(
        stravia_vendor_sdk::net::Request {
            method: "GET".into(),
            url,
            headers,
            body: Vec::new(),
        },
        &crate::net_options(),
    )?;
    ensure_success(&response, "OpenAI model discovery", official_models)?;
    let body = stravia_vendor_sdk::read_http_body(&response, MAX_MODELS_BODY)?;
    let value: Value = serde_json::from_slice(&body)
        .map_err(|_| retryable("OpenAI model discovery returned invalid JSON"))?;
    let entries = value
        .get("data")
        .or_else(|| value.get("models"))
        .and_then(Value::as_array)
        .ok_or_else(|| retryable("OpenAI model discovery response has no model list"))?;
    let models = entries
        .iter()
        .filter_map(|entry| {
            if entry
                .get("visibility")
                .and_then(Value::as_str)
                .is_some_and(|visibility| !visibility.eq_ignore_ascii_case("list"))
            {
                return None;
            }
            let id = entry
                .get("id")
                .or_else(|| entry.get("slug"))
                .or_else(|| entry.get("name"))
                .and_then(Value::as_str)?
                .trim();
            if id.is_empty() {
                return None;
            }
            let display_name = entry
                .get("display_name")
                .or_else(|| entry.get("name"))
                .and_then(Value::as_str)
                .unwrap_or(id)
                .to_owned();
            let metadata = entry
                .as_object()
                .map(stravia_vendor_common::thinking::source_metadata)
                .unwrap_or_default();
            let capabilities = entry
                .get("capabilities")
                .or_else(|| entry.get("supported_endpoints"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>();
            Some(DiscoveredModel {
                id: id.to_owned(),
                display_name,
                family: entry
                    .get("family")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                selector: entry
                    .get("selector")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                capabilities,
                metadata,
            })
        })
        .collect();
    Ok(OperationOutput::Discover(DiscoverResponse {
        models,
        next_cursor: None,
    }))
}

/// Read the standard models endpoint at the configured base URL. Catalog and
/// static model overrides are deliberately ignored: this request must hit the
/// egress endpoint the connection actually uses.
pub(crate) fn connection_check(
    host: &GuestHost,
    provider: &ProviderSnapshot,
) -> Result<ConnectionCheckResponse, PluginError> {
    let url = common::model_discovery_url(&provider.base_url)?;
    let api_key = credential(provider, "apiKey");
    let mut headers = stravia_vendor_sdk::net::Fields::new();
    headers.append("accept", "application/json");
    if let Some(api_key) = api_key {
        headers.append("authorization", format!("Bearer {api_key}"));
    }
    let response = host.http_start(
        stravia_vendor_sdk::net::Request {
            method: "GET".into(),
            url,
            headers,
            body: Vec::new(),
        },
        &crate::net_options(),
    )?;
    let value = common_check::read_json(&response)?;
    crate::connection_check::validate_models(&value, &["data", "models"], &["id", "slug", "name"])?;
    Ok(ConnectionCheckResponse {
        verified: if api_key.is_some() && official_openai_origin(&provider.base_url) {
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
    let mut issues = Vec::new();
    if options.get("apiKey").is_some() {
        issues.push(ValidationIssue {
            field: Some("apiKey".into()),
            code: "secret_in_options".into(),
            message: crate::messages::secret_in_options(),
        });
    }
    if let Some(value) = options.get("websocket_url")
        && !value.as_str().is_some_and(|value| {
            value.trim().is_empty()
                || url::Url::parse(value).is_ok_and(|url| matches!(url.scheme(), "ws" | "wss"))
        })
    {
        issues.push(ValidationIssue {
            field: Some("websocket_url".into()),
            code: "invalid_websocket_url".into(),
            message: crate::messages::invalid_websocket_url(),
        });
    }
    issues
}

fn credential<'a>(provider: &'a ProviderSnapshot, key: &str) -> Option<&'a str> {
    provider
        .credentials
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

pub(super) fn configured_websocket_url(provider: &ProviderSnapshot) -> Option<&str> {
    provider
        .options
        .get("websocket_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| value.starts_with("ws://") || value.starts_with("wss://"))
}

fn native_agent_origin(provider: &ProviderSnapshot, websocket_url: Option<&str>) -> bool {
    official_openai_transport(&provider.base_url, websocket_url)
}

pub(super) fn required_model(provider: &ProviderSnapshot) -> Result<&str, PluginError> {
    provider
        .model
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty() && *value != "*")
        .ok_or_else(|| invalid("OpenAI operation requires an upstream model"))
}

pub(super) fn endpoint(base_url: &str, path: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let mut path = path.trim_start_matches('/');
    if base.ends_with("/v1") {
        path = path.strip_prefix("v1/").unwrap_or(path);
    }
    format!("{base}/{path}")
}

pub(super) fn ensure_success(
    response: &stravia_vendor_sdk::net::HttpResponse,
    label: &str,
    official_openai: bool,
) -> Result<u16, PluginError> {
    let status = response.status()?;
    if (200..300).contains(&status) {
        return Ok(status);
    }
    let headers = response.headers()?;
    let body = stravia_vendor_sdk::read_http_body(response, MAX_ERROR_BODY)?;
    if protected_reasoning_rejected(&body) {
        return Err(PluginError {
            kind: ErrorKind::ProtectedReasoningRejected,
            message: "OpenAI rejected protected reasoning replay".into(),
            upstream_status: Some(status),
        });
    }
    if official_openai
        && let Some(account_hold) =
            stravia_vendor_common::account_hold::classify_openai_account_hold(status, &body)
    {
        return Err(account_hold);
    }
    let mut error = common::upstream_error(status, &headers, &body);
    error.message = format!("{label} failed: {}", error.message);
    Err(error)
}

fn classify_official_openai_responses_error(
    value: &Value,
    saw_response_event: bool,
) -> Option<PluginError> {
    if let Some(error) = classify_responses_stream_error(value, saw_response_event) {
        return Some(error);
    }
    if saw_response_event {
        return None;
    }
    let bytes = serde_json::to_vec(value).ok()?;
    stravia_vendor_common::account_hold::classify_openai_account_hold(401, &bytes)
}

fn protected_reasoning_rejected(body: &[u8]) -> bool {
    serde_json::from_slice::<Value>(body)
        .ok()
        .as_ref()
        .is_some_and(protected_reasoning_rejection_event)
}

fn protected_reasoning_rejection_event(value: &Value) -> bool {
    value
        .pointer("/error/code")
        .or_else(|| value.pointer("/response/error/code"))
        .or_else(|| value.get("code"))
        .and_then(Value::as_str)
        == Some("invalid_encrypted_content")
}

pub(super) fn invalid(message: impl Into<String>) -> PluginError {
    PluginError {
        kind: ErrorKind::Invalid,
        message: message.into(),
        upstream_status: None,
    }
}

pub(super) fn retryable(message: impl Into<String>) -> PluginError {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(protocol: &str) -> ProviderSnapshot {
        ProviderSnapshot {
            provider_id: "openai".into(),
            channel: "default".into(),
            base_url: "https://api.openai.com/v1".into(),
            protocol: protocol.into(),
            options: Default::default(),
            credentials: Default::default(),
            model: Some("model".into()),
            model_metadata: None,
            client_headers: Vec::new(),
            operation_metadata: Default::default(),
        }
    }

    #[test]
    fn selection_requires_request_content_or_continuation() {
        use stravia_protocol_contract::protocol::ir::{AiItem, Continuation};

        let provider = provider("openai-compatible");
        let request = AiRequest::new(
            "model",
            vec![AiItem {
                role: Role::User,
                content: MessageContent::Text("same prompt".to_owned().into()),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            }],
        );
        let responses = OPEN_RESPONSES_2026_04_24.to_string();
        for operation in [Operation::Infer, Operation::Compact] {
            assert_eq!(
                select_protocol(operation, DEFAULT_CHANNEL, &provider, &request).unwrap(),
                responses
            );
            let mut empty = request.clone();
            empty.items.clear();
            assert_eq!(
                select_protocol(operation, DEFAULT_CHANNEL, &provider, &empty).unwrap(),
                provider.protocol
            );
            empty.parameters.continuation = Some(Continuation::PreviousResponse("response".into()));
            assert_eq!(
                select_protocol(operation, DEFAULT_CHANNEL, &provider, &empty).unwrap(),
                responses
            );
        }
    }

    #[test]
    fn selection_keeps_configured_protocol_outside_default_inference() {
        let provider = provider("openai-compatible");
        let request = AiRequest::new("model", Vec::new());
        assert_eq!(
            select_protocol(Operation::Discover, DEFAULT_CHANNEL, &provider, &request).unwrap(),
            provider.protocol
        );
        assert_eq!(
            select_protocol(Operation::Infer, "other", &provider, &request).unwrap(),
            provider.protocol
        );
    }

    #[test]
    fn agent_message_requires_an_official_http_and_websocket_origin() {
        let mut provider = provider("openai-responses");
        assert!(native_agent_origin(&provider, None));
        assert!(native_agent_origin(
            &provider,
            Some("wss://api.openai.com/v1/responses")
        ));
        assert!(!native_agent_origin(
            &provider,
            Some("wss://example.invalid/v1/responses")
        ));
        for endpoint in [
            "wss://user@api.openai.com/v1/responses",
            "wss://api.openai.com/v1/responses-extra",
            "wss://api.openai.com/v1/responses?proxy=1",
            "ws://api.openai.com/v1/responses",
        ] {
            assert!(
                !native_agent_origin(&provider, Some(endpoint)),
                "{endpoint}"
            );
        }
        provider.base_url = "https://example.invalid/v1".into();
        assert!(!native_agent_origin(&provider, None));
    }

    #[test]
    fn official_preparation_preserves_codec_derived_includes() {
        let provider = provider("openai-responses");
        for include in [
            None,
            Some(serde_json::json!(["message.output_text.logprobs"])),
            Some(serde_json::json!(["reasoning.encrypted_content"])),
        ] {
            let mut body = serde_json::json!({"model": "model", "input": []});
            if let Some(include) = &include {
                body["include"] = include.clone();
            }
            prepare_responses_body(&provider, &mut body).unwrap();
            assert_eq!(body.get("include"), include.as_ref());
        }
    }
}
