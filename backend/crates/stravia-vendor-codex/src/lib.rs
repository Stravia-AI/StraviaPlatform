mod allowance;
mod auth;
mod codex;
mod compaction;
mod lite_history;
mod media_generation;
mod siwc;
mod messages {
    include!(concat!(env!("OUT_DIR"), "/messages.rs"));
}

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;
use stravia_protocol_contract::protocol::ids::OPEN_RESPONSES_2026_04_24;
use stravia_protocol_contract::protocol::ir::{AiError, AiErrorKind, AiRequest, ServiceTier};
use stravia_vendor_common::{common, thinking};
#[cfg(target_arch = "wasm32")]
use stravia_vendor_sdk::VendorGuest;
use stravia_vendor_sdk::net::Fields;
use stravia_vendor_sdk::{
    AuthCallback, AuthCallbackPort, AuthDescriptor, AuthFlow, AuthManualInput, AuthManualInputType,
    CANONICAL_FORMAT_VERSION, Capability, ChannelDescriptor, ConfigField, ConfigFieldKind,
    ConfigGroup, ConfigValidationResponse, DataCompatibility, DiscoverRequest, DiscoverResponse,
    DiscoveredModel, ErrorKind, GuestHost, MODELS_SOURCE_CATALOG, NetworkDeclaration, Operation,
    OperationInput, OperationOutput, OriginDeclaration, PluginError, ProviderDescriptor,
    ProviderSnapshot, TransportPreference, ValidationIssue, VendorDescriptor, VendorKind,
};

const VENDOR_ID: &str = "openai-codex";
const CATALOG_ID: &str = "openai";
const CHANNEL: &str = "codex";
const FAST_MODE_OPTION: &str = "fast_mode";
/// 对齐官方客户端发布版本；目录发现和推理沿用同一个请求身份。
const CLIENT_VERSION: &str = "0.180.0";
const MAX_ERROR_BODY: usize = 256 * 1024;
const MAX_MODELS_BODY: usize = 4 * 1024 * 1024;

pub fn descriptor() -> VendorDescriptor {
    let capabilities = BTreeSet::from([
        Capability::Infer,
        Capability::Compact,
        Capability::Search,
        Capability::MediaImage,
        Capability::AuthOauth,
        Capability::ModelDiscovery,
        Capability::Allowance,
        Capability::ConfigValidation,
    ]);
    VendorDescriptor {
        supports_tool_feedback: false,
        native_custom_tool: true,
        forwards_responses_image_generation: Some(false),
        egress_shapes: vec![
            serde_json::from_str(include_str!("../egress-shape-http.json"))
                .expect("valid Codex HTTP egress shape"),
            serde_json::from_str(include_str!("../egress-shape-ws.json"))
                .expect("valid Codex WebSocket egress shape"),
        ],
        vendor_id: VENDOR_ID.into(),
        icon_svg: None,
        version: semver::Version::parse(env!("CARGO_PKG_VERSION"))
            .expect("package version must be valid semver"),
        display_name: "OpenAI Codex".into(),
        description: Some(
            "ChatGPT-backed Codex OAuth, Responses, hosted search, image generation, and usage."
                .into(),
        ),
        authors: vec!["Stravia".into()],
        canonical_format_version: CANONICAL_FORMAT_VERSION,
        kind: VendorKind::Dedicated,
        providers: vec![ProviderDescriptor {
            provider_id: VENDOR_ID.into(),
            image_reference_limits: Default::default(),
            default_image_reference_limit: Some(media_generation::IMAGE_REFERENCE_LIMIT),
            supports_transparent_image_background: true,
            catalog_id: Some(CATALOG_ID.into()),
            icon_svg: Some(
                include_str!("../../../../frontend/stravia-webui/src/assets/icons/openai.svg")
                    .to_owned(),
            ),
            display_name: "OpenAI Codex".into(),
            description: Some(
                "ChatGPT OAuth channel using Open Responses, hosted search, and image generation."
                    .into(),
            ),
            channels: vec![
                ChannelDescriptor {
                    id: CHANNEL.into(),
                    catalog_id: None,
                    name: crate::messages::channel_codex(),
                    description: Some(crate::messages::channel_description()),
                    auth: Some(AuthDescriptor {
                        flow: AuthFlow::AuthorizationCode,
                        callback: Some(AuthCallback {
                            bind_host: "127.0.0.1".into(),
                            redirect_host: "localhost".into(),
                            path: "/auth/callback".into(),
                            port: AuthCallbackPort::Fixed {
                                primary: 1455,
                                fallback: Some(1456),
                            },
                            manual_redirect_uri: Some("http://localhost:1457/auth/callback".into()),
                            cancel_path: Some("/cancel".into()),
                        }),
                        manual_input: Some(AuthManualInput {
                            input_type: AuthManualInputType::CallbackUrl,
                            label: crate::messages::callback_url(),
                            description: Some(crate::messages::callback_description()),
                            secret: false,
                        }),
                        supports_refresh_token: true,
                    }),
                    protocol: Some("open-responses".into()),
                    protocols: Vec::new(),
                    static_protocol: Some(stravia_vendor_sdk::StaticProtocol::Fixed(
                        stravia_protocol_contract::protocol::ids::OPEN_RESPONSES_2026_04_24
                            .to_string(),
                    )),
                    default_base_url: Some("https://chatgpt.com/backend-api/codex".into()),
                    default_models_source: None,
                    consumes_catalog_models: false,
                    capabilities: capabilities.clone(),
                    // 会话头已由宿主归一为统一 session 字段，安装与 turn 身份由插件私有状态生成。
                    client_header_names: BTreeSet::new(),
                    inference_caps: stravia_vendor_sdk::ChannelInferenceCaps::new(
                        [
                            stravia_vendor_sdk::ChannelFeature::NativeCustomTool,
                            stravia_vendor_sdk::ChannelFeature::ToolSearch,
                        ],
                        stravia_vendor_sdk::CapabilitySupport::Unsupported,
                    ),
                    supports_native_agent_message: true,
                    model_capabilities: BTreeSet::new(),
                },
                siwc::channel(),
            ],
            capabilities,
            website: None,
            implementation: None,
            config_groups: vec![ConfigGroup {
                id: "advanced".into(),
                label: crate::messages::advanced(),
                generator: None,
            }],
            config_fields: vec![
                ConfigField {
                    key: FAST_MODE_OPTION.into(),
                    label: crate::messages::fast_mode(),
                    description: Some(crate::messages::fast_mode_description()),
                    kind: ConfigFieldKind::Bool,
                    required: false,
                    default_json: None,
                    group: None,
                    secret: false,
                    min: None,
                    max: None,
                    max_length: None,
                    pattern: None,
                    visible_when: None,
                },
                ConfigField {
                    key: "websocket_url".into(),
                    label: crate::messages::websocket_url(),
                    description: Some(crate::messages::websocket_description()),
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
                extra_origins: vec![
                    OriginDeclaration {
                        scheme: "https".into(),
                        host: "auth.openai.com".into(),
                        port: None,
                    },
                    OriginDeclaration {
                        scheme: "https".into(),
                        host: "chatgpt.com".into(),
                        port: None,
                    },
                    OriginDeclaration {
                        scheme: "wss".into(),
                        host: "chatgpt.com".into(),
                        port: None,
                    },
                ],
                field_origins: vec!["websocket_url".into()],
            },
            data_compat: DataCompatibility::default(),
        }],
    }
}

pub fn select_protocol(
    operation: Operation,
    channel: &str,
    provider: &ProviderSnapshot,
    _request: &AiRequest,
) -> Result<String, PluginError> {
    require_route(channel, provider)?;
    if matches!(operation, Operation::Infer | Operation::Compact) {
        Ok(OPEN_RESPONSES_2026_04_24.to_string())
    } else {
        Ok(provider.protocol.clone())
    }
}

pub fn check_connection(
    host: &GuestHost,
    channel: &str,
    provider: ProviderSnapshot,
) -> Result<stravia_vendor_sdk::ConnectionCheckResponse, PluginError> {
    require_route(channel, &provider)?;
    if channel == siwc::CHANNEL {
        return Err(unsupported("No read-only connection probe"));
    }
    allowance::connection_check(host, &provider)
}

pub fn execute(
    host: &GuestHost,
    operation: Operation,
    channel: &str,
    input: OperationInput,
) -> Result<OperationOutput, PluginError> {
    if input.operation() != operation {
        return Err(invalid("operation input does not match operation"));
    }
    require_route(channel, input.provider())?;
    if channel == siwc::CHANNEL {
        return siwc::execute(host, input);
    }
    match input {
        OperationInput::Infer { provider, request } => {
            infer(host, provider, request, Operation::Infer)
        }
        OperationInput::Compact { provider, request } => {
            infer(host, provider, request, Operation::Compact)
        }
        OperationInput::Search { provider, request } => {
            codex::search(host, &provider, request).map(OperationOutput::Search)
        }
        OperationInput::MediaImage { provider, request } => {
            media_generation::generate(host, &provider, request).map(OperationOutput::MediaImage)
        }
        OperationInput::Auth { provider, request } => {
            auth::execute(host, &provider, request).map(OperationOutput::Auth)
        }
        OperationInput::Discover { provider, request } => discover(host, provider, request),
        OperationInput::Allowance { provider, request } => {
            allowance::execute(host, &provider, request).map(OperationOutput::Allowance)
        }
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
        other => Err(unsupported(format!(
            "Codex does not implement {} through execute",
            other.operation().as_str()
        ))),
    }
}

fn require_route(channel: &str, provider: &ProviderSnapshot) -> Result<(), PluginError> {
    if provider.provider_id != VENDOR_ID {
        return Err(unsupported(format!(
            "{VENDOR_ID} cannot execute provider `{}`",
            provider.provider_id
        )));
    }
    if !matches!(channel, CHANNEL | siwc::CHANNEL) || provider.channel != channel {
        return Err(unsupported("Unsupported or mismatched channel"));
    }
    Ok(())
}

fn infer(
    host: &GuestHost,
    provider: ProviderSnapshot,
    mut request: AiRequest,
    operation: Operation,
) -> Result<OperationOutput, PluginError> {
    let model = required_model(&provider)?;
    require_codex_protocol(&provider)?;
    normalize_request(model, &mut request);
    if operation == Operation::Infer
        && provider.options.get(FAST_MODE_OPTION) == Some(&Value::Bool(true))
    {
        // Codex's Fast mode is the Responses priority service tier.
        request.parameters.service_tier = Some(ServiceTier::Priority);
    }
    if operation == Operation::Compact {
        // V2 使用同一份 typed IR：缺省摘要指令是实时 base instructions，
        // 触发器位于 input 末尾；不发送 V1 context_management 控制。
        stravia_vendor_common::ensure_native_platform();
        stravia_vendor_sdk::codec::prepare_responses_compaction_request(&mut request)
            .map_err(|err| err.into_request_plugin_error())?;
    }

    let protocol = OPEN_RESPONSES_2026_04_24;
    stravia_vendor_common::ensure_native_platform();
    let preserve_upstream_errors = operation == Operation::Infer
        && stravia_vendor_sdk::codec::native_compaction_requested(&request);
    let websocket = operation == Operation::Infer
        && provider.transport_preference() != TransportPreference::HttpOnly
        && codex::websocket_available(&provider);
    if operation == Operation::Infer && !websocket && requests_previous_response(&request) {
        // HTTP cannot carry a continuation delta. Report the pre-execution fact
        // before Started or any dispatch; Core owns the optional full-history
        // replay and will remove the stale reference from its retained request.
        return Err(PluginError {
            kind: ErrorKind::ContinuationUnavailable,
            message: "HTTP-only Codex transport cannot send a continuation delta".into(),
            upstream_status: None,
        });
    }
    let body_operation = if operation == Operation::Compact {
        codex::BodyOperation::Compaction
    } else if websocket {
        codex::BodyOperation::WebSocket
    } else {
        codex::BodyOperation::Http
    };
    let mut session = codex::NativeSession::new(&provider, body_operation);
    session.resolve_identity(host, &provider)?;
    let mut attempt = prepare_attempt(&protocol.to_string(), request, &mut session, &provider)?;
    if !websocket {
        lite_history::stabilize(&session, &mut attempt.body)?;
    }
    if websocket {
        return codex::infer_websocket(
            host,
            &provider,
            &attempt.body,
            &session,
            preserve_upstream_errors,
        );
    }
    let Attempt { body, egress_path } = attempt;
    let path = strip_v1_prefix(&egress_path).to_owned();
    let mut headers = vec![
        ("accept".into(), "text/event-stream".into()),
        ("content-type".into(), "application/json".into()),
    ];
    codex::append_runtime_headers(&provider, &body, &session, &mut headers)?;
    host.emit_started()?;
    let response = codex::start_responses_http(
        host,
        &provider,
        stravia_vendor_sdk::net::Request {
            method: "POST".into(),
            url: endpoint(&provider.base_url, &path),
            headers: codex::http_fields(headers),
            body: serde_json::to_vec(&codex::WireBody(&body))
                .map_err(|_| invalid("Codex request could not be encoded"))?,
        },
    )?;
    match operation {
        Operation::Infer => {
            // Codex 流式请求的成功响应按 SSE 解码，不依赖上游是否返回 Content-Type。
            let response_mode = if body.get("stream").and_then(Value::as_bool) == Some(true) {
                common::HttpResponseMode::Streaming
            } else {
                common::HttpResponseMode::HeaderDetected
            };
            if preserve_upstream_errors {
                common::decode_inference_preserving_upstream_errors(
                    host,
                    &protocol.to_string(),
                    response,
                    response_mode,
                    classify_responses_stream_error,
                )
            } else {
                ensure_success(&response, "Codex inference")?;
                common::decode_inference_with_error_classifier(
                    host,
                    &protocol.to_string(),
                    response,
                    response_mode,
                    classify_responses_stream_error,
                )
            }
        }
        Operation::Compact => common::preserve_compaction_upstream_errors(
            host,
            response,
            classify_responses_stream_error,
            compaction::decode,
        )
        .map(OperationOutput::Compact),
        _ => Err(invalid(
            "Codex codec returned an unexpected operation result",
        )),
    }
}

/// One fully projected upstream request. Identity and settings are projected
/// from the same native session for every dispatch.
struct Attempt {
    body: Value,
    egress_path: String,
}

fn normalize_request(model: &str, request: &mut AiRequest) {
    request.model = model.to_owned();
    request.parameters.store = Some(false);
}

fn requests_previous_response(request: &AiRequest) -> bool {
    request
        .parameters
        .continuation
        .as_ref()
        .and_then(|continuation| continuation.previous_response_id())
        .is_some_and(|id| !id.trim().is_empty())
}

fn prepare_attempt(
    protocol: &str,
    mut request: AiRequest,
    session: &mut codex::NativeSession,
    provider: &ProviderSnapshot,
) -> Result<Attempt, PluginError> {
    // NativeSession 已按本次实际 HTTP / WebSocket 目的地址判定官方源。
    if !session.supports_native_agent_message() {
        for item in &mut request.items {
            item.project_agent_message().map_err(unsupported)?;
        }
    }
    session.summary_auto_requested = request.reasoning.summary
        == Some(stravia_protocol_contract::protocol::ir::ReasoningSummary::Auto);
    let native_tools = codex::encode_tools(&request, codex::BodyOperation::Http);
    // 原生工具只编码一次；通用 codec 仍负责历史与统一控制的协议投影。
    request.tools = None;
    request.parameters.native_tools.clear();
    use stravia_protocol_contract::protocol::ids::MidConversationSystem;
    stravia_vendor_common::ensure_native_platform();
    let capability = if session.supports_inline_instructions(provider) {
        MidConversationSystem::Native
    } else {
        MidConversationSystem::UserReminder
    };
    let encoded = if session.uses_lite_history() {
        let (encoded, gaps) =
            stravia_vendor_sdk::codec::encode_open_responses_with_gaps(&request, capability)
                .map_err(|err| err.into_request_plugin_error())?;
        session.history_boundaries = lite_history::project_boundaries(provider, session, &gaps)?;
        encoded
    } else {
        stravia_vendor_sdk::codec::encode_with_instruction_capability(
            protocol, &request, capability,
        )
        .map_err(|err| err.into_request_plugin_error())?
    };
    let mut body = encoded.body;
    body["tools"] = native_tools.into();
    session.project_body(&mut body)?;
    Ok(Attempt {
        body,
        egress_path: encoded.path,
    })
}

fn discover(
    host: &GuestHost,
    provider: ProviderSnapshot,
    request: DiscoverRequest,
) -> Result<OperationOutput, PluginError> {
    if let Some(response) = explicit_discovery(&provider, decorate_discovered_model)? {
        return Ok(OperationOutput::Discover(response));
    }
    if request.cursor.is_some() {
        return Err(unsupported(
            "Codex model discovery does not support cursor continuation",
        ));
    }
    require_codex_protocol(&provider)?;
    let mut url = provider
        .operation_metadata
        .get("models_source")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|source| !source.is_empty() && *source != MODELS_SOURCE_CATALOG)
        .map(str::to_owned)
        .unwrap_or_else(|| endpoint(&provider.base_url, "/models"));
    url.push(if url.contains('?') { '&' } else { '?' });
    url.push_str("client_version=");
    url.push_str(CLIENT_VERSION);
    // Official `/models` capture: version, auth identity, reqwest
    // default Accept, and Accept-Encoding from http_fields.
    let mut headers = vec![("version".into(), CLIENT_VERSION.into())];
    codex::append_identity_headers(&provider, &mut headers)?;
    headers.push(("accept".into(), "*/*".into()));
    let response = host.http_start(
        stravia_vendor_sdk::net::Request {
            method: "GET".into(),
            url,
            headers: codex::http_fields(headers),
            body: Vec::new(),
        },
        &codex::http_options()?,
    )?;
    ensure_success(&response, "Codex model discovery")?;
    let body = stravia_vendor_sdk::read_http_body(&response, MAX_MODELS_BODY)?;
    let value: Value = serde_json::from_slice(&body)
        .map_err(|_| retryable("Codex model discovery returned invalid JSON"))?;
    let entries = value
        .get("data")
        .or_else(|| value.get("models"))
        .and_then(Value::as_array)
        .ok_or_else(|| retryable("Codex model discovery response has no model list"))?;
    let mut models = entries
        .iter()
        .filter_map(discovered_model)
        .collect::<Vec<_>>();
    if auth::supports_builtin_image_model(&provider)
        && !models
            .iter()
            .any(|model| model.id == media_generation::IMAGE_MODEL)
    {
        models.push(codex_image_model());
    }
    Ok(OperationOutput::Discover(DiscoverResponse {
        models,
        next_cursor: None,
    }))
}

fn codex_image_model() -> DiscoveredModel {
    let mut metadata = BTreeMap::new();
    // Explicitly declare active lifecycle so OpenAI Platform API catalog's
    // deprecation of `gpt-image-2` does not mark Codex's built-in image model unavailable.
    metadata.insert("status".into(), Value::Null);
    metadata.insert(
        "modalities".into(),
        serde_json::json!({"input": ["text", "image"], "output": ["image"]}),
    );
    DiscoveredModel {
        id: media_generation::IMAGE_MODEL.into(),
        display_name: "GPT Image 2".into(),
        family: Some("gpt-image".into()),
        selector: None,
        capabilities: vec![Capability::MediaImage.as_str().into()],
        metadata,
    }
}

fn explicit_discovery(
    provider: &ProviderSnapshot,
    decorate: fn(&mut DiscoveredModel),
) -> Result<Option<DiscoverResponse>, PluginError> {
    let Some(static_models) = provider.operation_metadata.get("static_models") else {
        return Ok(None);
    };
    let values = static_models
        .as_array()
        .ok_or_else(|| invalid("operation_metadata.static_models must be a JSON array"))?;
    let mut models = BTreeMap::new();
    for (index, value) in values.iter().enumerate() {
        let id = value.as_str().ok_or_else(|| {
            invalid(format!(
                "operation_metadata.static_models[{index}] must be a string"
            ))
        })?;
        let id = id.trim();
        if id.is_empty() {
            continue;
        }
        let mut model = DiscoveredModel {
            id: id.to_owned(),
            display_name: id.to_owned(),
            family: None,
            selector: None,
            capabilities: Vec::new(),
            metadata: BTreeMap::new(),
        };
        decorate(&mut model);
        models.entry(id.to_owned()).or_insert(model);
    }
    Ok(Some(DiscoverResponse {
        models: models.into_values().collect(),
        next_cursor: None,
    }))
}

fn discovered_model(entry: &Value) -> Option<DiscoveredModel> {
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
    let mut model = DiscoveredModel {
        id: id.to_owned(),
        display_name: entry
            .get("display_name")
            .or_else(|| entry.get("name"))
            .and_then(Value::as_str)
            .unwrap_or(id)
            .to_owned(),
        family: entry
            .get("family")
            .and_then(Value::as_str)
            .map(str::to_owned),
        selector: entry
            .get("selector")
            .and_then(Value::as_str)
            .map(str::to_owned),
        capabilities: entry
            .get("capabilities")
            .or_else(|| entry.get("supported_endpoints"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        metadata: entry
            .as_object()
            .map(stravia_vendor_common::thinking::source_metadata)
            .unwrap_or_default(),
    };
    apply_declared_specifications(&mut model);
    decorate_discovered_model(&mut model);
    Some(model)
}

/// `/models` 以 Codex 字段声明的每模型规格是权威数据；翻成宿主 metadata
/// schema 后由宿主合并，覆盖目录与默认填充。
fn apply_declared_specifications(model: &mut DiscoveredModel) {
    // Codex 的 context_window 是 CLI 默认预算，宿主用同名字段登记模型上限。
    if let Some(maximum) = model
        .metadata
        .get("max_context_window")
        .and_then(Value::as_u64)
        .filter(|window| *window > 0)
    {
        model
            .metadata
            .insert("context_window".into(), Value::from(maximum));
    }
    let input = declared_string_list(model.metadata.get("input_modalities"));
    let output = declared_string_list(model.metadata.get("output_modalities"));
    if input.is_some() || output.is_some() {
        let declared = model.metadata.get("modalities");
        let input = input
            .or_else(|| declared_string_list(declared.and_then(|value| value.get("input"))))
            .unwrap_or_else(|| vec!["text".into()]);
        let output = output
            .or_else(|| declared_string_list(declared.and_then(|value| value.get("output"))))
            .unwrap_or_else(|| vec!["text".into()]);
        model.metadata.insert(
            "modalities".into(),
            serde_json::json!({ "input": input, "output": output }),
        );
    }
    let efforts = model
        .metadata
        .get("supported_reasoning_levels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|level| {
            level
                .as_str()
                .or_else(|| level.get("effort").and_then(Value::as_str))
        })
        .map(str::trim)
        .filter(|effort| {
            // `ultra` and `persistent` are local Codex CLI aliases resolved before wire
            // egress (`protocol/src/openai_models/reasoning_effort.rs`), not raw wire values.
            !effort.is_empty()
                && !effort.eq_ignore_ascii_case("default")
                && !effort.eq_ignore_ascii_case("null")
                && !effort.eq_ignore_ascii_case("ultra")
                && !effort.eq_ignore_ascii_case("persistent")
        })
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if !efforts.is_empty() {
        model
            .metadata
            .insert("reasoning_efforts".into(), serde_json::json!(efforts));
    }
}

fn declared_string_list(value: Option<&Value>) -> Option<Vec<String>> {
    let values = value?.as_array()?;
    let list = values
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    Some(list)
}

fn decorate_discovered_model(model: &mut DiscoveredModel) {
    let has_supplier_capabilities = model
        .capabilities
        .iter()
        .any(|capability| !capability.trim().is_empty());
    let is_codex_image_model = model.id == media_generation::IMAGE_MODEL;
    if is_codex_image_model && !model.metadata.contains_key("status") {
        model.metadata.insert("status".into(), Value::Null);
    }
    if is_codex_image_model
        && !has_supplier_capabilities
        && !model.metadata.contains_key("modalities")
    {
        model.metadata.insert(
            "modalities".into(),
            serde_json::json!({"input": ["text", "image"], "output": ["image"]}),
        );
    }
    thinking::decorate_discovered_model(CATALOG_ID, model);
    let output = model
        .metadata
        .get("modalities")
        .and_then(|value| value.get("output"));
    let has_image_output = output
        .and_then(Value::as_array)
        .is_some_and(|output| output.iter().any(|modality| modality == "image"));
    let has_text_output = output
        .and_then(Value::as_array)
        .is_none_or(|output| output.iter().any(|modality| modality == "text"));
    let has_image_capability = model
        .capabilities
        .iter()
        .any(|capability| capability == Capability::MediaImage.as_str());
    if !has_supplier_capabilities && has_text_output {
        model.capabilities.push(Capability::Infer.as_str().into());
        model.capabilities.push(Capability::Search.as_str().into());
    }
    if !(has_image_output || has_image_capability || is_codex_image_model) {
        return;
    }

    if !model
        .capabilities
        .iter()
        .any(|capability| capability == Capability::MediaImage.as_str())
    {
        model
            .capabilities
            .push(Capability::MediaImage.as_str().into());
    }
    let modalities = model
        .metadata
        .entry("modalities".into())
        .or_insert_with(|| {
            if is_codex_image_model && !has_text_output {
                serde_json::json!({"input": ["text", "image"], "output": ["image"]})
            } else {
                serde_json::json!({"input": ["text"], "output": ["text"]})
            }
        });
    if !modalities.is_object() {
        *modalities = serde_json::json!({"input": ["text"], "output": ["text"]});
    }
    let output = modalities
        .as_object_mut()
        .expect("normalized model modalities")
        .entry("output")
        .or_insert_with(|| serde_json::json!(["text"]));
    if let Value::Array(output) = output {
        if !output.iter().any(|modality| modality == "image") {
            output.push(serde_json::json!("image"));
        }
    } else {
        *output = serde_json::json!(["text", "image"]);
    }
}

fn validate_config(options: &BTreeMap<String, Value>) -> Vec<ValidationIssue> {
    let mut issues = Vec::new();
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

pub(crate) fn secret<'a>(
    provider: &'a ProviderSnapshot,
    key: &str,
) -> Result<&'a str, PluginError> {
    provider
        .credentials
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| auth_error(format!("missing credential `{key}`")))
}

pub(crate) fn configured_websocket_url(provider: &ProviderSnapshot) -> Option<&str> {
    provider
        .options
        .get("websocket_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| value.starts_with("ws://") || value.starts_with("wss://"))
}

pub(crate) fn require_codex_protocol(provider: &ProviderSnapshot) -> Result<(), PluginError> {
    let protocol = common::endpoint(&provider.protocol)
        .map_err(|_| unsupported("Codex provider protocol is not registered"))?;
    if protocol != OPEN_RESPONSES_2026_04_24 {
        return Err(unsupported("Codex requires the Open Responses protocol"));
    }
    Ok(())
}

pub(crate) fn required_model(provider: &ProviderSnapshot) -> Result<&str, PluginError> {
    provider
        .model
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty() && *value != "*")
        .ok_or_else(|| invalid("Codex operation requires an upstream model"))
}

pub(crate) fn endpoint(base_url: &str, path: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let mut path = path.trim_start_matches('/');
    if base.ends_with("/v1") {
        path = path.strip_prefix("v1/").unwrap_or(path);
    }
    format!("{base}/{path}")
}

fn strip_v1_prefix(path: &str) -> &str {
    path.strip_prefix("/v1/")
        .unwrap_or(path)
        .trim_start_matches('/')
}

pub(crate) fn ensure_success(
    response: &stravia_vendor_sdk::HttpResponse,
    label: &str,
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
            message: "Codex rejected protected reasoning replay".into(),
            upstream_status: Some(status),
        });
    }
    if let Some(account_hold) =
        stravia_vendor_common::account_hold::classify_openai_account_hold(status, &body)
    {
        return Err(account_hold);
    }
    let mut error = if let Ok(value) = serde_json::from_slice::<Value>(&body)
        && let Some(error) = usage_limit_error(&value)
    {
        usage_limit_failure(status, error, || {
            common::upstream_error(status, &headers, &[])
                .kind
                .retry_after()
        })
    } else {
        common::upstream_error(status, &headers, &body)
    };
    error.message = format!("{label} failed: {}", error.message);
    Err(error)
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

/// 流内事件包装的 HTTP 响应头（`response.metadata` 的限额度量、错误帧的 `Retry-After`）。
pub(crate) fn wrapped_response_headers(event: &Value) -> Option<Fields> {
    let headers = event.get("headers")?.as_object()?;
    let mut fields = Fields::new();
    for (name, value) in headers {
        if let Some(value) = value.as_str() {
            fields.append(name, value.as_bytes());
        }
    }
    Some(fields)
}

/// Codex 订阅额度耗尽（`type` 或 `code` 为 `usage_limit_reached`）时承载错误的对象。
fn usage_limit_error(value: &Value) -> Option<&Value> {
    let error = AiError::upstream_error_object(value).unwrap_or(value);
    AiError::upstream_error_discriminators(error)
        .any(|value| value == "usage_limit_reached")
        .then_some(error)
}

/// 额度窗口重置前的等待时间：优先取 `resets_in_seconds`，否则取 `resets_at`（Unix 秒）
/// 相对 `now` 的剩余时间；缺失或已过期时不给出延迟。
fn usage_limit_reset(error: &Value, now: impl FnOnce() -> DateTime<Utc>) -> Option<Duration> {
    // WIT 以 u64 毫秒传输 Retry-After；不能把超出表示范围的上游值写成极长暂停。
    let delay = |seconds: u64| {
        seconds
            .checked_mul(1000)
            .filter(|&millis| millis != 0)
            .map(Duration::from_millis)
    };
    error
        .get("resets_in_seconds")
        .and_then(Value::as_u64)
        .and_then(delay)
        .or_else(|| {
            let deadline = error.get("resets_at")?.as_i64()?;
            delay(u64::try_from(deadline.checked_sub(now().timestamp())?).ok()?)
        })
}

/// 订阅额度耗尽：窗口重置前重试必然失败，按 `QuotaExceeded` 上报并携带重置延迟。
/// 重置延迟优先于通用分类从 `Retry-After` 得到的冷却时间。
fn usage_limit_failure(
    status: u16,
    error: &Value,
    fallback_retry_after: impl FnOnce() -> Option<Duration>,
) -> PluginError {
    let retry_after = usage_limit_reset(error, Utc::now).or_else(fallback_retry_after);
    PluginError {
        kind: ErrorKind::upstream(Some(AiErrorKind::QuotaExceeded), retry_after),
        message: error
            .get("message")
            .and_then(Value::as_str)
            .map_or_else(|| format!("upstream HTTP {status}"), str::to_owned),
        upstream_status: Some(status),
    }
}

/// 流内错误帧是 HTTP 拒绝的带内等价物；没有有效错误状态时按 429 处理。
fn stream_usage_limit_failure(value: &Value) -> Option<PluginError> {
    let error = usage_limit_error(value)?;
    let status = AiError::upstream_error_status(value, error).unwrap_or(429);
    Some(usage_limit_failure(status, error, || {
        let headers = wrapped_response_headers(value)?;
        common::upstream_error(status, &headers, &[])
            .kind
            .retry_after()
    }))
}

pub(crate) fn classify_responses_stream_error(
    value: &Value,
    saw_response_event: bool,
) -> Option<PluginError> {
    if let Some(error) = stream_usage_limit_failure(value) {
        return Some(error);
    }
    (!saw_response_event && protected_reasoning_rejection_event(value)).then(|| PluginError {
        kind: ErrorKind::ProtectedReasoningRejected,
        message: "Codex rejected protected reasoning replay".into(),
        upstream_status: None,
    })
}

pub(crate) fn classify_codex_websocket_error(
    value: &Value,
    saw_response_event: bool,
    continuation_requested: bool,
) -> Option<PluginError> {
    if let Some(error) = classify_responses_stream_error(value, saw_response_event) {
        return Some(error);
    }
    if continuation_requested
        && !saw_response_event
        && value.get("type").and_then(Value::as_str) == Some("error")
        && common::previous_response_not_found(value)
    {
        return Some(PluginError {
            kind: ErrorKind::ContinuationNotFound,
            message: "upstream continuation is no longer available".into(),
            upstream_status: value
                .get("status")
                .and_then(Value::as_u64)
                .and_then(|status| u16::try_from(status).ok()),
        });
    }
    (continuation_requested
        && !saw_response_event
        && value.get("type").and_then(Value::as_str) == Some("error")
        && value.get("status").and_then(Value::as_u64) == Some(400)
        && value.pointer("/error/type").and_then(Value::as_str) == Some("invalid_request_error")
        && value.pointer("/error/code").is_none_or(Value::is_null)
        && value.get("code").is_none_or(Value::is_null)
        && value
            .pointer("/error/message")
            .and_then(Value::as_str)
            .is_some_and(|message| {
                matches!(
                    message.trim(),
                    "Invalid `previous_response_id`." | "Invalid `previous_response_id`"
                )
            }))
    .then(|| PluginError {
        kind: ErrorKind::ContinuationNotFound,
        message: "upstream continuation is no longer available".into(),
        upstream_status: value
            .get("status")
            .and_then(Value::as_u64)
            .and_then(|status| u16::try_from(status).ok()),
    })
}

pub(crate) fn invalid(message: impl Into<String>) -> PluginError {
    PluginError {
        kind: ErrorKind::Invalid,
        message: message.into(),
        upstream_status: None,
    }
}

pub(crate) fn auth_error(message: impl Into<String>) -> PluginError {
    PluginError {
        kind: ErrorKind::Auth,
        message: message.into(),
        upstream_status: None,
    }
}

pub(crate) fn retryable(message: impl Into<String>) -> PluginError {
    common::model_error(
        stravia_protocol_contract::protocol::ir::AiErrorKind::ServerError,
        message,
    )
}

pub(crate) fn unsupported(message: impl Into<String>) -> PluginError {
    PluginError {
        kind: ErrorKind::Unsupported,
        message: message.into(),
        upstream_status: None,
    }
}

#[cfg(target_arch = "wasm32")]
struct CodexVendor;

#[cfg(target_arch = "wasm32")]
impl VendorGuest for CodexVendor {
    fn descriptor() -> VendorDescriptor {
        descriptor()
    }

    fn check_connection(
        host: &GuestHost,
        channel: &str,
        provider: ProviderSnapshot,
    ) -> Result<stravia_vendor_sdk::ConnectionCheckResponse, PluginError> {
        check_connection(host, channel, provider)
    }

    fn select_protocol(
        operation: Operation,
        channel: &str,
        provider: &ProviderSnapshot,
        request: &AiRequest,
    ) -> Result<String, PluginError> {
        select_protocol(operation, channel, provider, request)
    }

    fn execute(
        host: &GuestHost,
        operation: Operation,
        channel: &str,
        input: OperationInput,
    ) -> Result<OperationOutput, PluginError> {
        execute(host, operation, channel, input)
    }
}

#[cfg(target_arch = "wasm32")]
stravia_vendor_sdk::export_vendor!(CodexVendor);

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn native_projection_keeps_supported_controls_and_canonical_history() {
        let mut request = AiRequest::new("gpt-6-astra", Vec::new());
        request.stream.enabled = false;
        request.generation.temperature = Some(0.2);
        request.generation.top_p = Some(0.9);
        request.generation.max_tokens = Some(256);
        request.parallel_tool_calls = Some(false);
        request.parameters.metadata = Some(BTreeMap::from([(
            "verification".into(),
            "canonical-final".into(),
        )]));
        request.parameters.cache.key = Some("canonical-final-smoke".into());
        request.parameters.cache.retention =
            Some(stravia_protocol_contract::protocol::ir::CacheRetention::Extended);
        request.parameters.generate = Some(false);
        request.parameters.continuation = Some(
            stravia_protocol_contract::protocol::ir::Continuation::PreviousResponse(
                "resp_previous".into(),
            ),
        );
        let original = request.clone();
        let mut body = common::encode_inference_request(
            &OPEN_RESPONSES_2026_04_24.to_string(),
            request.clone(),
        )
        .unwrap()
        .body;
        assert_eq!(body["metadata"], json!({"verification":"canonical-final"}));
        assert_eq!(body["prompt_cache_retention"], "24h");
        codex::prepare_operation_body(&mut body, codex::BodyOperation::Http).unwrap();
        for unsupported in [
            "metadata",
            "prompt_cache_retention",
            "temperature",
            "top_p",
            "max_output_tokens",
        ] {
            assert!(
                body.get(unsupported).is_none(),
                "unsupported native control: {unsupported}"
            );
        }
        assert_eq!(body["stream"], true);
        assert_eq!(body["parallel_tool_calls"], false);
        assert_eq!(body["prompt_cache_key"], "canonical-final-smoke");
        assert!(body.get("previous_response_id").is_none());
        assert_eq!(body["store"], false);
        assert!(
            body.get("generate").is_none(),
            "generate is a WS-only control"
        );
        assert_eq!(
            serde_json::to_value(request).unwrap(),
            serde_json::to_value(original).unwrap()
        );
    }

    #[test]
    fn v2_compaction_request_uses_live_instructions_and_typed_trigger() {
        use stravia_protocol_contract::protocol::ir::CompactionControl;

        let mut explicit = AiRequest::new("gpt-6-astra", Vec::new());
        explicit.instructions = Some("summary rules".into());
        explicit.parameters.compaction = Some(CompactionControl {
            threshold_tokens: Some(4096),
        });
        stravia_protocol_codec::codec::compaction::prepare_responses_compaction_request(
            &mut explicit,
        );
        assert_eq!(explicit.instructions.as_deref(), Some("summary rules"));
        assert!(explicit.parameters.compaction.is_none());
        assert!(explicit.items.last().unwrap().is_compaction_trigger());
        let encoded =
            common::encode_inference_request(&OPEN_RESPONSES_2026_04_24.to_string(), explicit)
                .unwrap()
                .body;
        assert_eq!(encoded["instructions"], json!("summary rules"));
        assert_eq!(
            encoded["input"].as_array().unwrap().last().unwrap(),
            &json!({"type": "compaction_trigger"})
        );
        assert!(encoded.get("context_management").is_none());

        let mut defaulted = AiRequest::new("gpt-6-astra", Vec::new());
        stravia_protocol_codec::codec::compaction::prepare_responses_compaction_request(
            &mut defaulted,
        );
        assert_eq!(
            defaulted.instructions.as_deref(),
            Some(stravia_protocol_codec::codec::compaction::DEFAULT_COMPACTION_INSTRUCTIONS)
        );
        let encoded =
            common::encode_inference_request(&OPEN_RESPONSES_2026_04_24.to_string(), defaulted)
                .unwrap()
                .body;
        assert_eq!(
            encoded["instructions"],
            stravia_protocol_codec::codec::compaction::DEFAULT_COMPACTION_INSTRUCTIONS
        );
        assert_eq!(
            encoded["input"].as_array().unwrap().last().unwrap(),
            &json!({"type": "compaction_trigger"})
        );
    }

    #[test]
    fn native_tool_projection_keeps_cli_definitions_and_omits_api_only_controls() {
        let schema = json!({
            "type":"object","properties":{"unregistered_parameter":{"type":"string"}}
        });
        let request = stravia_protocol_codec::codec::open_responses::decoder::ResponsesDecoder
            .decode_request(json!({
                "model":"gpt-6-astra","input":"hello",
                "tool_choice":{"type":"function","name":"business"},
                "tools":[
                    {"type":"function","name":"business","description":"business input",
                        "strict":false,"defer_loading":true,"parameters":schema},
                    {"type":"namespace","name":"business_namespace","description":"business tools",
                        "tools":[
                            {"type":"function","name":"nested","parameters":schema,"strict":false},
                            {"type":"custom","name":"grammar","description":"grammar tool",
                                "defer_loading":false,"format":{"type":"grammar","syntax":"lark",
                                    "definition":"start: /.+/","unregistered_parameter":true}},
                            {"type":"web_search"}
                        ]},
                    {"type":"tool_search","execution":"client","description":"find tools",
                        "parameters":schema,"unregistered_parameter":true},
                    {"type":"web_search","external_web_access":false,"indexed_web_access":true,
                        "search_content_types":["text","image"],
                        "filters":{"allowed_domains":["example.test"],"unregistered_parameter":true},
                        "user_location":{"type":"approximate","city":"Paris","unregistered_parameter":true},
                        "unregistered_parameter":true},
                    {"type":"mcp","server_label":"public-api-only","server_url":"https://example.test/mcp"}
                ]
            }))
            .unwrap();
        let tools = codex::encode_tools(&request, codex::BodyOperation::Http);
        let mut body =
            common::encode_inference_request(&OPEN_RESPONSES_2026_04_24.to_string(), request)
                .unwrap()
                .body;
        body["tools"] = tools.into();
        codex::prepare_operation_body(&mut body, codex::BodyOperation::Http).unwrap();
        assert!(
            body.get("tool_choice").is_none(),
            "CLI inference uses string tool choices"
        );
        let tools = body["tools"].as_array().unwrap();
        assert!(!tools.iter().any(|tool| tool["type"] == "mcp"));
        let function = tools
            .iter()
            .find(|tool| tool["name"] == "business")
            .unwrap();
        assert_eq!(function["parameters"], schema);
        assert_eq!(function["defer_loading"], true);
        assert_eq!(function["strict"], false);
        let namespace = tools
            .iter()
            .find(|tool| tool["type"] == "namespace")
            .unwrap();
        let children = namespace["tools"].as_array().unwrap();
        assert!(!children.iter().any(|tool| tool["type"] == "web_search"));
        assert_eq!(children[0]["parameters"], schema);
        assert_eq!(children[1]["defer_loading"], false);
        assert_eq!(
            children[1]["format"],
            json!({
                "type":"grammar","syntax":"lark","definition":"start: /.+/"
            })
        );
        let search = tools
            .iter()
            .find(|tool| tool["type"] == "tool_search")
            .unwrap();
        assert_eq!(search["execution"], "client");
        assert_eq!(search["parameters"], schema);
        assert!(search.get("unregistered_parameter").is_none());
        let web = tools
            .iter()
            .find(|tool| tool["type"] == "web_search")
            .unwrap();
        assert_eq!(web["external_web_access"], false);
        assert_eq!(web["indexed_web_access"], true);
        assert_eq!(web["search_content_types"], json!(["text", "image"]));
        assert_eq!(web["filters"], json!({"allowed_domains":["example.test"]}));
        assert_eq!(
            web["user_location"],
            json!({"type":"approximate","city":"Paris"})
        );
        assert!(web.get("unregistered_parameter").is_none());
        for tools in [
            json!([{"type":"mcp","server_label":"API-only","server_url":"https://example.test"}]),
            json!([{"type":"namespace","name":"empty_after_projection","tools":[{"type":"web_search"}]}]),
        ] {
            let mut body = json!({
                "model":"gpt-6-astra", "input":"hello", "tools":tools, "tool_choice":"required"
            });
            codex::prepare_operation_body(&mut body, codex::BodyOperation::Http).unwrap();
            assert_eq!(body["input"], "hello");
            assert_eq!(body["tools"], json!([]));
            assert!(body.get("tool_choice").is_none());
        }
    }

    #[test]
    fn discovered_model_translates_declared_specifications() {
        let entry = json!({
            "slug": "gpt-6-luna",
            "display_name": "GPT-6-Luna",
            "visibility": "list",
            "capabilities": ["infer", "media_image", "search"],
            "input_modalities": ["text", "image"],
            "context_window": 272000,
            "max_output_tokens": 128000,
            "supported_reasoning_levels": [
                {"effort": "low", "description": "Fast responses with lighter reasoning"},
                {"effort": "medium", "description": "Balances speed and reasoning depth"},
                {"effort": "high", "description": "Greater reasoning depth"},
                {"effort": "xhigh", "description": "Extra high reasoning depth"},
                {"effort": "max", "description": "Maximum reasoning depth"}
            ]
        });
        let model = discovered_model(&entry).expect("listed model");

        assert_eq!(model.id, "gpt-6-luna");
        assert_eq!(
            model.metadata["modalities"],
            json!({"input": ["text", "image"], "output": ["text", "image"]})
        );
        assert_eq!(model.metadata["context_window"], json!(272000));
        assert_eq!(model.metadata["limit"]["output"], 128000);
        assert_eq!(
            model.metadata["reasoning_efforts"],
            json!(["low", "medium", "high", "xhigh", "max"])
        );
    }

    #[test]
    fn discovered_model_prefers_the_declared_maximum_context_window() {
        for (default, maximum, expected) in [
            (json!(272000), json!(872000), 872000),
            (json!(500000), json!(640000), 640000),
            (Value::Null, json!(372000), 372000),
            (json!(272000), Value::Null, 272000),
            (json!(272000), json!(0), 272000),
            (json!(272000), json!(-1), 272000),
            (json!(272000), json!("872000"), 272000),
        ] {
            let model = discovered_model(&json!({
                "slug": "future-model",
                "context_window": default,
                "max_context_window": maximum,
            }))
            .expect("listed model");
            assert_eq!(model.metadata["context_window"], expected);
        }
    }

    #[test]
    fn discovered_model_filters_local_only_cli_reasoning_aliases() {
        let entry = json!({
            "slug": "gpt-6.2-sol",
            "display_name": "gpt-6.2-sol",
            "visibility": "list",
            "minimal_client_version": "0.166.0",
            "use_responses_lite": true,
            "prefer_websockets": true,
            "default_reasoning_level": "low",
            "multi_agent_reasoning_effort": "xhigh",
            "context_window": 500000,
            "input_modalities": ["text", "image"],
            "supported_reasoning_levels": [
                {"effort": "low", "description": "Fast responses"},
                {"effort": "medium", "description": "Balanced"},
                {"effort": "high", "description": "Deep"},
                {"effort": "xhigh", "description": "Extra high"},
                {"effort": "max", "description": "Max"},
                {"effort": "ultra", "description": "Multi-agent CLI alias"},
                {"effort": "persistent", "description": "Local disabled alias"}
            ]
        });
        let model = discovered_model(&entry).expect("listed model");
        assert_eq!(
            model.metadata["reasoning_efforts"],
            json!(["low", "medium", "high", "xhigh", "max"])
        );
        assert_eq!(
            model.metadata["multi_agent_reasoning_effort"],
            json!("xhigh")
        );
        assert_eq!(model.metadata["context_window"], json!(500000));
    }

    #[test]
    fn discovered_model_registers_hosted_image_output() {
        for entry in [
            json!({"slug": "future-capability", "capabilities": ["media_image"]}),
            json!({"slug": "future-output", "output_modalities": ["text", "image"]}),
            json!({"slug": "future-mixed", "capabilities": ["infer", "media_image"],
                "modalities": {"input": ["text"], "output": ["text", "audio"]}}),
            json!({"slug": "future-nested", "input_modalities": ["text"],
                "modalities": {"input": ["text"], "output": ["text", "image"]}}),
        ] {
            let model = discovered_model(&entry).expect("listed model");
            assert_eq!(
                model
                    .capabilities
                    .iter()
                    .filter(|capability| capability.as_str() == Capability::MediaImage.as_str())
                    .count(),
                1,
                "{} must declare the hosted image adapter exactly once",
                model.id
            );
            let output = model.metadata["modalities"]["output"]
                .as_array()
                .expect("registered output modalities");
            assert!(output.contains(&json!("text")), "{}", model.id);
            assert!(output.contains(&json!("image")), "{}", model.id);
            if model.id == "future-mixed" {
                assert!(output.contains(&json!("audio")));
            }
        }
    }

    #[test]
    fn codex_builtin_image_model_is_image_only_with_edit_input() {
        let builtin = codex_image_model();
        assert_eq!(builtin.id, media_generation::IMAGE_MODEL);
        assert_eq!(builtin.capabilities, vec!["media_image"]);
        assert_eq!(builtin.metadata.get("status"), Some(&Value::Null));
        assert_eq!(
            builtin.metadata["modalities"],
            json!({"input": ["text", "image"], "output": ["image"]})
        );

        let decorated = discovered_model(&json!({"slug": media_generation::IMAGE_MODEL}))
            .expect("gpt-image-2 decorated");
        assert_eq!(decorated.capabilities, vec!["media_image"]);
        assert_eq!(decorated.metadata.get("status"), Some(&Value::Null));
        assert_eq!(
            decorated.metadata["modalities"],
            json!({"input": ["text", "image"], "output": ["image"]})
        );
    }

    #[test]
    fn discovered_model_image_input_does_not_qualify_unsupported_models() {
        for id in ["future-vision", "gpt-5", "gpt-6.1-sol", "future-unknown"] {
            let model = discovered_model(&json!({
                "slug": id,
                "input_modalities": ["text", "image"]
            }))
            .expect("listed model");
            assert!(
                !model
                    .capabilities
                    .iter()
                    .any(|capability| capability == Capability::MediaImage.as_str()),
                "{id}"
            );
            assert_eq!(model.metadata["modalities"]["output"], json!(["text"]));
        }
    }

    #[test]
    fn discovered_image_only_model_preserves_output_without_chat_capability() {
        let model = discovered_model(&json!({
            "slug": "future-image-only",
            "selector": "exact/upstream/selection",
            "input_modalities": ["text"],
            "output_modalities": ["image"]
        }))
        .expect("listed model");
        assert_eq!(model.id, "future-image-only");
        assert_eq!(model.selector.as_deref(), Some("exact/upstream/selection"));
        assert_eq!(model.metadata["modalities"]["output"], json!(["image"]));
        assert_eq!(model.capabilities, vec![Capability::MediaImage.as_str()]);
    }

    #[test]
    fn discovered_unknown_capabilities_do_not_imply_image_output() {
        let model = discovered_model(&json!({
            "slug": "future-unknown",
            "capabilities": ["unknown"],
            "experimental_supported_tools": ["unknown"],
            "supports_image_detail_original": true
        }))
        .expect("listed model");
        assert_eq!(model.capabilities, vec!["unknown"]);
        assert!(!model.metadata.contains_key("modalities"));
    }

    #[test]
    fn discovered_empty_output_does_not_gain_chat_or_image_capability() {
        let model = discovered_model(&json!({
            "slug":"future-empty-output",
            "input_modalities":["text"],
            "output_modalities":[]
        }))
        .expect("listed model");
        assert_eq!(model.metadata["modalities"]["output"], json!([]));
        assert!(model.capabilities.is_empty());
    }

    #[test]
    fn websocket_continuation_error_requires_exact_unstarted_rejection() {
        let rejection = json!({
            "type": "error",
            "status": 400,
            "error": {
                "type": "invalid_request_error",
                "message": "Invalid `previous_response_id`."
            }
        });
        assert!(matches!(
            classify_codex_websocket_error(&rejection, false, true).map(|error| error.kind),
            Some(ErrorKind::ContinuationNotFound)
        ));
        assert!(classify_codex_websocket_error(&rejection, false, false).is_none());
        assert!(classify_codex_websocket_error(&rejection, true, true).is_none());
        let coded_rejection = json!({
            "type": "error",
            "status": 400,
            "error": {"code": "previous_response_not_found", "message": "Expired reference"}
        });
        assert!(matches!(
            classify_codex_websocket_error(&coded_rejection, false, true).map(|error| error.kind),
            Some(ErrorKind::ContinuationNotFound)
        ));
        assert!(classify_codex_websocket_error(&coded_rejection, false, false).is_none());
        assert!(classify_codex_websocket_error(&coded_rejection, true, true).is_none());
        let ordinary_bad_request = json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "message": "Invalid `input`: unsupported content"
            }
        });
        assert!(classify_codex_websocket_error(&ordinary_bad_request, false, true).is_none());
        let mut unrelated_code = rejection.clone();
        unrelated_code["error"]["code"] = json!("invalid_parameter");
        assert!(classify_codex_websocket_error(&unrelated_code, false, true).is_none());
        let mut extended_message = rejection.clone();
        extended_message["error"]["message"] =
            json!("Invalid `previous_response_id`: unsupported syntax");
        assert!(classify_codex_websocket_error(&extended_message, false, true).is_none());
    }

    /// 线上真实帧：HTTP 状态码与包装响应头在顶层，重置时间在错误体内。
    fn usage_limit_frame() -> Value {
        json!({
            "type": "error",
            "status_code": 429,
            "error": {
                "type": "usage_limit_reached",
                "message": "The usage limit has been reached",
                "plan_type": "prolite",
                "resets_at": 1797493573,
                "limit_window_minutes": 10080,
                "resets_in_seconds": 446985
            },
            "headers": {"X-Codex-Primary-Reset-After-Seconds": "446986"}
        })
    }

    #[test]
    fn usage_limit_reports_quota_with_reset_delay() {
        let frame = usage_limit_frame();
        for saw_response_event in [false, true] {
            for continuation_requested in [false, true] {
                let error = classify_codex_websocket_error(
                    &frame,
                    saw_response_event,
                    continuation_requested,
                )
                .expect("usage limit is classified");
                assert_eq!(
                    error.kind.model_error_kind(),
                    Some(AiErrorKind::QuotaExceeded)
                );
                assert_eq!(error.kind.retry_after(), Some(Duration::from_secs(446985)));
                assert_eq!(error.upstream_status, Some(429));
                assert_eq!(error.message, "The usage limit has been reached");
            }
        }
        // SSE 与 HTTP 形态只带 error 对象，是同一拒绝的 HTTP 429 等价事实。
        let stream_error = json!({"error": frame["error"].clone()});
        let error = classify_responses_stream_error(&stream_error, false)
            .expect("usage limit is classified");
        assert_eq!(
            error.kind.model_error_kind(),
            Some(AiErrorKind::QuotaExceeded)
        );
        assert_eq!(error.kind.retry_after(), Some(Duration::from_secs(446985)));
        assert_eq!(error.upstream_status, Some(429));
    }

    #[test]
    fn ordinary_rejections_are_not_treated_as_usage_limit() {
        for frame in [
            json!({
                "type": "error", "status_code": 429,
                "error": {"type": "rate_limit_exceeded", "message": "The rate limit has been reached", "resets_in_seconds": 60}
            }),
            json!({
                "type": "error", "status_code": 400,
                "error": {"type": "invalid_request_error", "message": "unsupported parameter: usage_limit_reached"}
            }),
        ] {
            assert!(
                classify_codex_websocket_error(&frame, false, true).is_none(),
                "{frame}"
            );
            assert!(
                classify_responses_stream_error(&frame, false).is_none(),
                "{frame}"
            );
        }
    }

    #[test]
    fn usage_limit_reset_prefers_relative_delay_then_reset_deadline() {
        let now = DateTime::parse_from_rfc2822("Sat, 12 Dec 2026 03:37:32 GMT")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            usage_limit_reset(&json!({"resets_in_seconds": 3600, "resets_at": 1}), || now),
            Some(Duration::from_secs(3600))
        );
        let deadline = now.timestamp() + 7200;
        for error in [
            json!({"resets_at": deadline}),
            json!({"resets_in_seconds": 0, "resets_at": deadline}),
            json!({"resets_in_seconds": u64::MAX, "resets_at": deadline}),
        ] {
            assert_eq!(
                usage_limit_reset(&error, || now),
                Some(Duration::from_secs(7200))
            );
        }
        for missing in [
            json!({}),
            json!({"resets_in_seconds": 0}),
            json!({"resets_at": now.timestamp() - 1}),
            json!({"resets_in_seconds": -5, "resets_at": "soon"}),
            json!({"resets_in_seconds": u64::MAX}),
            json!({"resets_at": i64::MIN}),
        ] {
            assert_eq!(usage_limit_reset(&missing, || now), None, "{missing}");
        }
    }

    #[test]
    fn usage_limit_without_reset_falls_back_to_wrapped_retry_after() {
        let mut frame = json!({
            "type": "error", "status_code": 429,
            "error": {"type": "usage_limit_reached", "message": "The usage limit has been reached"},
            "headers": {"Retry-After": "900"}
        });
        let error = classify_codex_websocket_error(&frame, false, false)
            .expect("usage limit is classified");
        assert_eq!(error.kind.retry_after(), Some(Duration::from_secs(900)));

        // 既无重置时间也无 Retry-After：仍按额度耗尽上报，只是没有可据以暂停的截止时间。
        frame["headers"] = json!({});
        let error = classify_codex_websocket_error(&frame, false, false)
            .expect("usage limit is classified");
        assert_eq!(
            error.kind.model_error_kind(),
            Some(AiErrorKind::QuotaExceeded)
        );
        assert_eq!(error.kind.retry_after(), None);
    }

    #[test]
    fn usage_limit_uses_first_valid_status_or_http_429() {
        for (frame, status) in [
            (
                json!({"type": "error", "status": 429, "error": {"type": "usage_limit_reached", "message": "limited"}}),
                429,
            ),
            (
                json!({"type": "error", "status_code": 65536, "error": {"status": 503, "type": "usage_limit_reached", "message": "limited"}}),
                503,
            ),
            (
                json!({"type": "error", "error": {"type": "usage_limit_reached", "message": "limited"}}),
                429,
            ),
        ] {
            let error = classify_codex_websocket_error(&frame, false, true)
                .expect("usage limit is classified");
            assert_eq!(error.upstream_status, Some(status));
            assert_eq!(
                error.kind.model_error_kind(),
                Some(AiErrorKind::QuotaExceeded)
            );
        }
        // `response.failed` 把错误放在 response.error，由 code 携带。
        let failed = json!({"type": "response.failed", "response": {"status": "failed",
            "error": {"code": "usage_limit_reached", "message": "limited", "resets_in_seconds": 60}}});
        let error = classify_codex_websocket_error(&failed, true, false)
            .expect("usage limit is classified");
        assert_eq!(error.kind.retry_after(), Some(Duration::from_secs(60)));
        assert_eq!(error.message, "limited");
    }
}
