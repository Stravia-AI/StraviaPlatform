mod auth;
mod family;
mod selector;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use crate::codec::devin_connect::request::{SessionShape, encode_prepared_request};
use crate::codec::devin_connect::stream::is_model_output;
use crate::codec::devin_connect::{
    ASSIGN_MODEL_PATH, DevinClientPlatform, GET_CHAT_MESSAGE_PATH, ModelAssignment,
    decode_assign_model_response, decode_cli_model_configs,
    encode_assign_model_request_with_platform, encode_client_metadata_request_with_platform,
    session_shape, wrap_request,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use stravia_protocol_contract::protocol::ir::{AiErrorKind, AiStreamDelta};
use stravia_vendor_common::{ResponseAccumulator, common};
use stravia_vendor_sdk::{
    AuthCallback, AuthCallbackPort, AuthDescriptor, AuthFlow, AuthManualInput, AuthManualInputType,
    CANONICAL_FORMAT_VERSION, Capability, ChannelDescriptor, DataCompatibility, DiscoverResponse,
    ErrorKind, GuestHost, NetworkDeclaration, Operation, OperationInput, OperationOutput,
    OriginDeclaration, PluginError, ProviderDescriptor, ProviderSnapshot, VendorDescriptor,
    VendorKind, read_http_body,
};

const DEFAULT_BASE_URL: &str = "https://server.codeium.com";
const CATALOG_PATH: &str = "/exa.api_server_pb.ApiServerService/GetCliModelConfigs";
const MAX_UNARY_BODY: usize = 16 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
struct SessionBinding {
    epoch: u64,
    // 显式 fork 后用子分支的原生映射识别后续轮次，线上仍发送检查点的两个 ID。
    base_trajectory: String,
    trajectory_id: String,
    cascade_id: String,
    rotated_admission_id: Option<String>,
    last_turn: Option<(String, u64)>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PrivateState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binding: Option<SessionBinding>,
    // These are live upstream bindings, not disposable cache entries. No
    // lifecycle signal proves a scoped affinity dead, so capacity exhaustion
    // must reject a new write rather than silently reset another session.
    #[serde(default)]
    assignments: BTreeMap<String, ModelAssignmentState>,
    #[serde(default)]
    next_steps: BTreeMap<String, u64>,
}

impl PrivateState {
    fn prepare_session(&mut self, provider: &ProviderSnapshot, seed: &str) -> SessionShape {
        let meta = &provider.operation_metadata;
        let epoch = common::trajectory_epoch(provider);
        let base = session_shape(Some(seed));
        let branched = meta.get("atomic_lineage_branched").and_then(Value::as_bool) == Some(true);
        let has_fork_source = meta
            .get("forked_from_thread_transport_affinity")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty());
        let admission = admission_id(provider);
        let mut revert = None;
        if let Some(binding) = &mut self.binding
            && binding.epoch == epoch
        {
            let same_thread = binding.base_trajectory == base.trajectory_id;
            let fork = has_fork_source && !same_thread;
            let rewind =
                branched && same_thread && binding.rotated_admission_id.as_deref() != admission;
            if fork {
                binding.base_trajectory = base.trajectory_id.clone();
                binding.rotated_admission_id = admission.map(str::to_owned);
            }
            if fork || (same_thread && !rewind) {
                return SessionShape {
                    trajectory_id: binding.trajectory_id.clone(),
                    cascade_id: binding.cascade_id.clone(),
                    step_index: 0,
                };
            }
            if rewind {
                revert = admission;
            }
        }
        let base_trajectory = base.trajectory_id.clone();
        let shape = match revert {
            Some(id) => session_shape(Some(&format!("{seed}\0revert\0{id}"))),
            None => base,
        };
        self.next_steps.clear();
        self.assignments.clear();
        self.binding = Some(SessionBinding {
            epoch,
            base_trajectory,
            trajectory_id: shape.trajectory_id.clone(),
            cascade_id: shape.cascade_id.clone(),
            rotated_admission_id: revert.map(str::to_owned),
            last_turn: None,
        });
        shape
    }

    fn record_assignment(&mut self, key: &str, assignment: &ModelAssignmentState) {
        self.assignments.insert(key.to_owned(), assignment.clone());
    }

    /// 首步省略 #15.2；下一次请求（包括工具回传）直接使用 1。
    fn advance_session(&mut self, mut shape: SessionShape) -> SessionShape {
        shape.step_index = match self.next_steps.get_mut(&shape.trajectory_id) {
            None => {
                self.next_steps.insert(shape.trajectory_id.clone(), 1);
                0
            }
            Some(next) => {
                let value = *next;
                *next = next.saturating_add(1);
                value
            }
        };
        shape
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ModelAssignmentState {
    jwt: String,
    model_uid: String,
}

pub(crate) fn descriptor() -> VendorDescriptor {
    let capabilities = BTreeSet::from([
        Capability::Infer,
        Capability::AuthOauth,
        Capability::ModelDiscovery,
        Capability::Allowance,
    ]);
    VendorDescriptor {
        supports_tool_feedback: false,
        native_custom_tool: true,
        forwards_responses_image_generation: Some(false),
        egress_shapes: vec![
            serde_json::from_str(include_str!("../egress-shape.json"))
                .expect("valid Devin egress shape"),
        ],
        vendor_id: "devin".into(),
        version: semver::Version::parse(env!("CARGO_PKG_VERSION"))
            .expect("package version must be valid semver"),
        display_name: "Devin".into(),
        description: Some("Devin Connect inference, OAuth, and live model discovery".into()),
        icon_svg: None,
        authors: vec!["Stravia".into()],
        canonical_format_version: CANONICAL_FORMAT_VERSION,
        kind: VendorKind::Dedicated,
        providers: vec![ProviderDescriptor {
            provider_id: "devin".into(),
            catalog_id: Some("devin".into()),
            icon_svg: Some(include_str!("assets/devin.svg").into()),
            display_name: "Devin".into(),
            description: Some("Devin CLI OAuth and Connect-RPC API".into()),
            channels: vec![ChannelDescriptor {
                id: "devin".into(),
                catalog_id: None,
                name: crate::messages::channel_devin(),
                description: Some(crate::messages::channel_description()),
                auth: Some(AuthDescriptor {
                    flow: AuthFlow::AuthorizationCode,
                    callback: Some(AuthCallback {
                        bind_host: "127.0.0.1".into(),
                        redirect_host: "127.0.0.1".into(),
                        path: "/callback".into(),
                        port: AuthCallbackPort::Dynamic,
                        manual_redirect_uri: Some("chisel-show-auth-token".into()),
                        cancel_path: None,
                    }),
                    manual_input: Some(AuthManualInput {
                        input_type: AuthManualInputType::Text,
                        label: crate::messages::manual_code(),
                        description: Some(crate::messages::manual_code_description()),
                        secret: true,
                    }),
                    supports_refresh_token: true,
                }),
                protocol: Some("devin-connect".into()),
                protocols: Vec::new(),
                static_protocol: Some(stravia_vendor_sdk::StaticProtocol::Fixed(
                    "devin-connect".into(),
                )),
                default_base_url: Some(DEFAULT_BASE_URL.into()),
                default_models_source: None,
                consumes_catalog_models: false,
                capabilities: capabilities.clone(),
                client_header_names: BTreeSet::new(),
                inference_caps: stravia_vendor_sdk::ChannelInferenceCaps::new(
                    [stravia_vendor_sdk::ChannelFeature::NativeCustomTool],
                    stravia_vendor_sdk::CapabilitySupport::Unsupported,
                ),
                supports_native_agent_message: false,
                model_capabilities: BTreeSet::new(),
            }],
            capabilities,
            website: None,
            implementation: None,
            image_reference_limits: Default::default(),
            default_image_reference_limit: None,
            supports_transparent_image_background: false,
            config_groups: Vec::new(),
            config_fields: Vec::new(),
            network: NetworkDeclaration {
                base_url_field: None,
                extra_origins: vec![
                    OriginDeclaration {
                        scheme: "https".into(),
                        host: "server.codeium.com".into(),
                        port: None,
                    },
                    OriginDeclaration {
                        scheme: "https".into(),
                        host: "app.devin.ai".into(),
                        port: None,
                    },
                ],
                field_origins: Vec::new(),
            },
            data_compat: DataCompatibility {
                config_fields_format: 1,
                private_state_format: 1,
                credentials_format: 1,
                model_metadata_format: 1,
            },
        }],
    }
}

pub(crate) fn execute(
    host: &GuestHost,
    operation: Operation,
    channel: &str,
    input: OperationInput,
) -> Result<OperationOutput, PluginError> {
    if channel != "devin"
        || input.provider().provider_id != "devin"
        || input.provider().channel != channel
    {
        return Err(error(
            ErrorKind::Unsupported,
            "unsupported Devin provider or channel",
        ));
    }
    match (operation, input) {
        (Operation::Infer, OperationInput::Infer { provider, request }) => {
            infer(host, provider, request)
        }
        (Operation::Auth, OperationInput::Auth { provider, request }) => {
            auth::execute(host, &provider, request).map(OperationOutput::Auth)
        }
        (Operation::Discover, OperationInput::Discover { provider, .. }) => {
            discover(host, &provider).map(OperationOutput::Discover)
        }
        (Operation::Allowance, OperationInput::Allowance { provider, request }) => {
            crate::allowance::execute(host, provider, request).map(OperationOutput::Allowance)
        }
        (kind, input) if kind == input.operation() => Err(error(
            ErrorKind::Unsupported,
            format!("Devin does not implement {}", kind.as_str()),
        )),
        _ => Err(error(
            ErrorKind::Invalid,
            "operation and input do not match",
        )),
    }
}

fn admission_id(provider: &ProviderSnapshot) -> Option<&str> {
    provider
        .operation_metadata
        .get("atomic_admission_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
}

fn turn_id(provider: &ProviderSnapshot) -> Option<&str> {
    provider
        .operation_metadata
        .get("model_turn_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .or_else(|| admission_id(provider))
}

fn session_seed(provider: &ProviderSnapshot) -> Option<Cow<'_, str>> {
    let affinity = provider
        .operation_metadata
        .get("transport_affinity")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let epoch = common::trajectory_epoch(provider);
    if epoch == 0 {
        return affinity.map(Cow::Borrowed);
    }
    // 同一执行世代内的检查点分叉也必须隔离步数和分配凭据。
    match (common::execution_session_id(provider), affinity) {
        (Some(seed), Some(key)) => Some(Cow::Owned(format!("{seed}\0{key}"))),
        (Some(seed), None) => Some(Cow::Borrowed(seed)),
        (None, Some(key))
            if !provider
                .operation_metadata
                .contains_key("execution_session_id") =>
        {
            Some(Cow::Owned(format!("{key}:epoch:{epoch}")))
        }
        _ => None,
    }
}

fn infer(
    host: &GuestHost,
    provider: ProviderSnapshot,
    mut request: stravia_protocol_contract::protocol::ir::AiRequest,
) -> Result<OperationOutput, PluginError> {
    let token = session_token(&provider)?;
    let platform = client_platform(&provider)?;
    request.generation.max_tokens = Some(provider.output_budget(request.generation.max_tokens));
    crate::codec::devin_connect::prepare_request(&mut request);
    let configured_model = provider
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .unwrap_or(request.model.as_str());
    request.model = selector::selector_from_alias(configured_model);
    let table = provider
        .model_metadata
        .as_ref()
        .and_then(|metadata| selector::table_from_extensions(&metadata.extensions));
    if let Some(table) = &table {
        request.model =
            selector::resolve_selector(table, request.reasoning.target_control.as_ref());
    } else if let Some(selector) = provider
        .model_metadata
        .as_ref()
        .and_then(|metadata| metadata.selector.as_deref())
        .map(str::trim)
        .filter(|selector| !selector.is_empty())
    {
        request.model = selector.to_string();
        if let Some(stravia_protocol_contract::thinking::TargetThinkingControl::Effort { value }) =
            &request.reasoning.target_control
        {
            request.model = selector::selector_with_level(&request.model, value);
        }
    } else if let Some(stravia_protocol_contract::thinking::TargetThinkingControl::Effort {
        value,
    }) = &request.reasoning.target_control
    {
        request.model = selector::selector_with_level(&request.model, value);
    }
    normalize_tool_results(&mut request)?;
    request.stream.enabled = true;

    let affinity = session_seed(&provider);
    // Random, request-local identities can never be resumed. Persisting their
    // counters or cascade assignments only consumes capacity for dead records.
    let (state, shape) = match (affinity.as_deref(), admission_id(&provider)) {
        (Some(seed), Some(_)) => {
            let cell = read_state()?;
            let (shape, cached) = prepare_session(&cell, &provider, seed, &request.model)?;
            (Some((cell, cached)), shape)
        }
        _ => (None, session_shape(affinity.as_deref())),
    };

    let router_known = table
        .as_ref()
        .and_then(|table| table.routers.as_ref())
        .map(|routers| routers.iter().any(|router| router == &request.model));
    let assignment = if router_known == Some(false) {
        None
    } else if let Some((_, Some(cached))) = &state {
        Some(cached.clone())
    } else {
        resolve_assignment(
            host,
            &provider,
            token,
            (&request.model, &shape.cascade_id),
            platform,
            state.as_ref().map(|(cell, _)| cell),
            router_known == Some(true),
        )?
    };
    if let Some(assignment) = &assignment {
        request.model = assignment.model_uid.clone();
    }
    let shape = match &state {
        Some((cell, _)) => advance_session(cell, shape, turn_id(&provider))?,
        None => shape,
    };

    let proto = encode_prepared_request(
        &request,
        token,
        &shape,
        assignment
            .as_ref()
            .map(|assignment| assignment.jwt.as_str()),
        platform,
        &crate::fingerprint(&provider, token)?,
    )
    .map_err(|err| {
        error(
            ErrorKind::Invalid,
            format!("Devin request is not representable: {err}"),
        )
    })?;
    let framed = wrap_request(&proto).map_err(|err| {
        error(
            ErrorKind::Trapped,
            format!("frame Devin Connect request: {err}"),
        )
    })?;
    host.emit_started()?;
    let response = host.http_start(
        stravia_vendor_sdk::net::Request {
            method: "POST".into(),
            url: endpoint(&provider, GET_CHAT_MESSAGE_PATH),
            headers: crate::inference_fields(connect_headers(token, true, framed.compressed)),
            body: framed.body,
        },
        &crate::inference_options(),
    )?;
    let status = response.status()?;
    if !(200..300).contains(&status) {
        return Err(http_error(&response, status, "Devin Connect"));
    }
    decode_inference(host, response)
}

fn decode_inference(
    host: &GuestHost,
    response: stravia_vendor_sdk::HttpResponse,
) -> Result<OperationOutput, PluginError> {
    stravia_vendor_common::ensure_native_platform();
    let mut parser = crate::codec::devin_connect::DevinConnectStreamParser::new();
    let mut accumulator = stravia_vendor_sdk::codec::open_accumulator()
        .map_err(|err| err.into_response_plugin_error())?;
    let mut produced_output = false;
    while let Some(chunk) = response.read_body()? {
        let deltas = parser.parse_chunk(&chunk).map_err(|err| {
            common::model_error(
                AiErrorKind::ServerError,
                format!("invalid Devin Connect stream: {err}"),
            )
        })?;
        emit_deltas(host, &mut accumulator, &deltas, &mut produced_output)?;
    }
    let deltas = parser.finish().map_err(|err| {
        common::model_error(
            AiErrorKind::ServerError,
            format!("incomplete Devin Connect stream: {err}"),
        )
    })?;
    emit_deltas(host, &mut accumulator, &deltas, &mut produced_output)?;
    let complete = accumulator
        .finish()
        .map_err(|err| err.into_response_plugin_error())?;
    host.emit_completed(&complete)?;
    Ok(OperationOutput::Infer(Box::new(complete)))
}

fn emit_deltas(
    host: &GuestHost,
    accumulator: &mut ResponseAccumulator,
    deltas: &[AiStreamDelta],
    produced_output: &mut bool,
) -> Result<(), PluginError> {
    // 首个终止错误不能先提交成流事件，否则宿主已提交输出，无法恢复请求。
    // 同批的模型标识与用量仍先交给宿主暂存，失败尝试保留已报告用量。
    if let Some(error) = uncommitted_stream_error(deltas, *produced_output) {
        let non_terminal: Vec<AiStreamDelta> = deltas
            .iter()
            .filter(|delta| !is_terminal(delta))
            .cloned()
            .collect();
        for delta in &non_terminal {
            host.emit_delta(delta)?;
        }
        if !non_terminal.is_empty() {
            accumulator
                .push_deltas(&non_terminal)
                .map_err(|err| err.into_response_plugin_error())?;
        }
        return Err(error);
    }
    let terminal = deltas.iter().find_map(|delta| match delta {
        AiStreamDelta::StreamError { error } => Some((error.kind.clone(), error.status_code)),
        AiStreamDelta::UnexpectedEof => Some((AiErrorKind::UnexpectedEof, None)),
        _ => None,
    });
    for delta in deltas {
        host.emit_delta(delta)?;
        *produced_output |= is_model_output(delta);
    }
    if !deltas.is_empty() {
        accumulator
            .push_deltas(deltas)
            .map_err(|err| err.into_response_plugin_error())?;
    }
    if let Some((kind, status)) = terminal {
        let failure = PluginError {
            kind: ErrorKind::upstream(Some(kind), None),
            message: "upstream inference stream ended with an error".into(),
            upstream_status: status,
        };
        host.emit_failed(PluginError {
            kind: failure.kind.clone(),
            message: failure.message.clone(),
            upstream_status: failure.upstream_status,
        })?;
        return Err(failure);
    }
    Ok(())
}

fn is_terminal(delta: &AiStreamDelta) -> bool {
    matches!(
        delta,
        AiStreamDelta::StreamError { .. } | AiStreamDelta::UnexpectedEof
    )
}

fn uncommitted_stream_error(
    deltas: &[AiStreamDelta],
    produced_output: bool,
) -> Option<PluginError> {
    if produced_output || deltas.iter().any(is_model_output) {
        return None;
    }
    deltas.iter().find_map(|delta| {
        let (kind, status) = match delta {
            AiStreamDelta::StreamError { error } => (error.kind.clone(), error.status_code),
            AiStreamDelta::UnexpectedEof => (AiErrorKind::UnexpectedEof, None),
            _ => return None,
        };
        Some(PluginError {
            kind: ErrorKind::upstream(Some(kind), None),
            message: "upstream inference stream ended with an error".into(),
            upstream_status: status,
        })
    })
}

fn resolve_assignment(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    token: &str,
    (router_uid, cascade_id): (&str, &str),
    platform: DevinClientPlatform,
    cell: Option<&stravia_vendor_sdk::state::Cell>,
    required: bool,
) -> Result<Option<ModelAssignmentState>, PluginError> {
    let response = host.http_start(
        stravia_vendor_sdk::net::Request {
            method: "POST".into(),
            url: endpoint(provider, ASSIGN_MODEL_PATH),
            headers: crate::net_fields(connect_headers(token, false, false)),
            body: encode_assign_model_request_with_platform(
                token,
                router_uid,
                cascade_id,
                platform,
                &crate::fingerprint(provider, token)?,
            ),
        },
        &crate::net_options(),
    );
    let response = match response {
        Ok(response) => response,
        Err(_) if !required => return Ok(None),
        Err(err) => return Err(err),
    };
    let status = match response.status() {
        Ok(status) => status,
        Err(_) if !required => return Ok(None),
        Err(err) => return Err(err),
    };
    if !(200..300).contains(&status) {
        if required {
            return Err(http_error(&response, status, "Devin AssignModel"));
        }
        return Ok(None);
    }
    let bytes = match read_http_body(&response, MAX_UNARY_BODY) {
        Ok(bytes) => bytes,
        Err(_) if !required => return Ok(None),
        Err(err) => return Err(err),
    };
    let assignment = decode_assign_model_response(&bytes).map(|assignment: ModelAssignment| {
        ModelAssignmentState {
            jwt: assignment.jwt,
            model_uid: assignment.model_uid,
        }
    });
    if required && assignment.is_none() {
        return Err(common::model_error(
            stravia_protocol_contract::protocol::ir::AiErrorKind::ServerError,
            format!("Devin AssignModel({router_uid}) returned an empty assignment"),
        ));
    }
    if let (Some(assignment), Some(cell)) = (&assignment, cell) {
        let key = format!("{router_uid}|{cascade_id}");
        update_state(cell, |state| {
            state.record_assignment(&key, assignment);
        })?;
    }
    Ok(assignment)
}

fn discover(
    host: &GuestHost,
    provider: &ProviderSnapshot,
) -> Result<DiscoverResponse, PluginError> {
    let token = session_token(provider)?;
    let platform = client_platform(provider)?;
    let response = host.http_start(
        stravia_vendor_sdk::net::Request {
            method: "POST".into(),
            url: endpoint(provider, CATALOG_PATH),
            headers: crate::net_fields(catalog_headers(token)),
            body: encode_client_metadata_request_with_platform(
                token,
                true,
                platform,
                &crate::fingerprint(provider, token)?,
            ),
        },
        &crate::net_options(),
    )?;
    let status = response.status()?;
    if !(200..300).contains(&status) {
        return Err(http_error(&response, status, "Devin model discovery"));
    }
    let bytes = read_http_body(&response, MAX_UNARY_BODY)?;
    let entries = decode_cli_model_configs(&bytes).map_err(|err| {
        error(
            ErrorKind::upstream_unknown(),
            format!("Devin model discovery returned invalid protobuf: {err}"),
        )
    })?;

    let selectors: Vec<String> = entries.iter().map(|entry| entry.selector.clone()).collect();
    let models = family::group_families(&selectors, &entries)
        .iter()
        .map(family::discovered_model)
        .collect();
    Ok(DiscoverResponse {
        models,
        next_cursor: None,
    })
}

fn client_platform(provider: &ProviderSnapshot) -> Result<DevinClientPlatform, PluginError> {
    match provider
        .operation_metadata
        .get("host_platform")
        .and_then(Value::as_str)
    {
        Some("windows") => Ok(DevinClientPlatform::Windows),
        Some("macos") => Ok(DevinClientPlatform::Mac),
        Some("linux") => Ok(DevinClientPlatform::Linux),
        Some(other) => Err(error(
            ErrorKind::Invalid,
            format!("unsupported host_platform `{other}` for Devin"),
        )),
        None => Err(error(
            ErrorKind::Invalid,
            "Devin requires operation_metadata.host_platform",
        )),
    }
}

fn session_token(provider: &ProviderSnapshot) -> Result<&str, PluginError> {
    [
        "session_token",
        "sessionToken",
        "access_token",
        "accessToken",
        "apiKey",
        "api_key",
        "windsurf_api_key",
        "windsurfApiKey",
        "token",
    ]
    .into_iter()
    .find_map(|key| provider.credentials.get(key).and_then(Value::as_str))
    .map(str::trim)
    .filter(|token| !token.is_empty())
    .ok_or_else(|| error(ErrorKind::Auth, "Devin session token is missing"))
}

fn connect_headers(token: &str, streaming: bool, compressed: bool) -> Vec<(String, String)> {
    if streaming {
        let trace = uuid::Uuid::new_v4().simple().to_string();
        let span = uuid::Uuid::new_v4().simple().to_string();
        let mut headers = vec![
            ("authorization".into(), format!("Basic {token}-{token}")),
            ("sentry-trace".into(), format!("{trace}-{}-1", &span[..16])),
        ];
        if compressed {
            headers.push(("connect-content-encoding".into(), "gzip".into()));
        }
        headers.extend([
            ("content-type".into(), "application/connect+proto".into()),
            ("connect-protocol-version".into(), "1".into()),
            ("accept".into(), "*/*".into()),
            ("accept-encoding".into(), "gzip".into()),
            ("host".into(), String::new()),
            ("content-length".into(), String::new()),
        ]);
        return headers;
    }
    vec![
        ("authorization".into(), format!("Basic {token}-{token}")),
        ("content-type".into(), "application/proto".into()),
        ("connect-protocol-version".into(), "1".into()),
        ("accept".into(), "*/*".into()),
        ("accept-encoding".into(), "gzip".into()),
    ]
}

fn catalog_headers(token: &str) -> Vec<(String, String)> {
    vec![
        ("authorization".into(), format!("Basic {token}-{token}")),
        ("content-type".into(), "application/proto".into()),
        ("connect-protocol-version".into(), "1".into()),
        ("accept".into(), "*/*".into()),
        ("accept-encoding".into(), "gzip".into()),
    ]
}

fn endpoint(provider: &ProviderSnapshot, path: &str) -> String {
    let base = provider.base_url.trim();
    let base = if base.is_empty() {
        DEFAULT_BASE_URL
    } else {
        base
    };
    format!("{}{path}", base.trim_end_matches('/'))
}

fn decode_state(bytes: Option<&[u8]>) -> Result<PrivateState, PluginError> {
    match bytes {
        None => Ok(PrivateState::default()),
        Some(bytes) => serde_json::from_slice(bytes)
            .map_err(|_| error(ErrorKind::Invalid, "invalid Devin business state")),
    }
}

fn encode_state(state: &PrivateState) -> Result<Vec<u8>, PluginError> {
    serde_json::to_vec(state).map_err(|err| {
        error(
            ErrorKind::Trapped,
            format!("encode Devin business state: {err}"),
        )
    })
}

trait BusinessCell {
    fn load(&self)
    -> Result<stravia_vendor_sdk::state::Snapshot, stravia_vendor_sdk::state::Error>;
    fn compare_exchange(
        &self,
        revision: u64,
        bytes: &[u8],
    ) -> Result<(), stravia_vendor_sdk::state::Error>;
}

impl BusinessCell for stravia_vendor_sdk::state::Cell {
    fn load(
        &self,
    ) -> Result<stravia_vendor_sdk::state::Snapshot, stravia_vendor_sdk::state::Error> {
        stravia_vendor_sdk::state::Cell::load(self)
    }

    fn compare_exchange(
        &self,
        revision: u64,
        bytes: &[u8],
    ) -> Result<(), stravia_vendor_sdk::state::Error> {
        stravia_vendor_sdk::state::Cell::compare_exchange(self, revision, Some(bytes))
    }
}

fn read_state() -> Result<stravia_vendor_sdk::state::Cell, PluginError> {
    use stravia_vendor_sdk::state::{self, Scope};

    // devin-business-v1 和旧 OAuth 私有状态没有检查点归属，不能把最新步数或 JWT
    // 注入任意历史分支。独立 cell 从首次准入开始计步，不读写旧状态或更改其格式。
    state::open(Scope::Conversation, "devin-session-v1").map_err(PluginError::from)
}

fn prepare_session(
    cell: &impl BusinessCell,
    provider: &ProviderSnapshot,
    seed: &str,
    router: &str,
) -> Result<(SessionShape, Option<ModelAssignmentState>), PluginError> {
    update_state(cell, |state| {
        let shape = state.prepare_session(provider, seed);
        let key = format!("{router}|{}", shape.cascade_id);
        (shape, state.assignments.get(&key).cloned())
    })
}

fn update_state<T>(
    cell: &impl BusinessCell,
    mut update: impl FnMut(&mut PrivateState) -> T,
) -> Result<T, PluginError> {
    loop {
        let snapshot = cell.load().map_err(PluginError::from)?;
        let mut state = decode_state(snapshot.payload.as_deref())?;
        let result = update(&mut state);
        let bytes = encode_state(&state)?;
        if snapshot.payload.as_deref() == Some(bytes.as_slice()) {
            return Ok(result);
        }
        match cell.compare_exchange(snapshot.revision, &bytes) {
            Ok(()) => return Ok(result),
            Err(stravia_vendor_sdk::state::Error::Conflict) => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

fn advance_session(
    cell: &impl BusinessCell,
    shape: SessionShape,
    turn: Option<&str>,
) -> Result<SessionShape, PluginError> {
    update_state(cell, |state| {
        let mut current = SessionShape {
            trajectory_id: shape.trajectory_id.clone(),
            cascade_id: shape.cascade_id.clone(),
            step_index: shape.step_index,
        };
        if let Some((last, step)) = state.binding.as_ref().and_then(|b| b.last_turn.as_ref())
            && Some(last.as_str()) == turn
        {
            current.step_index = *step;
            return current;
        }
        let current = state.advance_session(current);
        if let Some(binding) = &mut state.binding {
            binding.last_turn = turn.map(|id| (id.to_owned(), current.step_index));
        }
        current
    })
}

fn http_error(
    response: &stravia_vendor_sdk::HttpResponse,
    status: u16,
    label: &str,
) -> PluginError {
    let headers = match response.headers() {
        Ok(headers) => headers,
        Err(error) => return error,
    };
    let bytes = match read_http_body(response, MAX_UNARY_BODY) {
        Ok(bytes) => bytes,
        Err(error) => return error,
    };
    let mut error = common::upstream_error(status, &headers, &bytes);
    if let Some(kind) = connect_http_error_kind(&bytes) {
        error.kind = kind;
    }
    error.message = format!("{label} returned HTTP {status}: {}", error.message);
    error
}

fn connect_http_error_kind(bytes: &[u8]) -> Option<ErrorKind> {
    let body: Value = serde_json::from_slice(bytes).ok()?;
    let code = body.get("code").and_then(Value::as_str)?;
    (code == "invalid_argument")
        .then(|| ErrorKind::upstream(Some(AiErrorKind::InvalidRequest), None))
}

fn normalize_tool_results(
    request: &mut stravia_protocol_contract::protocol::ir::AiRequest,
) -> Result<(), PluginError> {
    // FIFO 会为重复结果分配其他未完成的调用 ID。先按原始 ID 校验指令边界。
    let (_, projected) =
        stravia_protocol_contract::protocol::ir::instructions::project_instructions(&request.items);
    for item in projected {
        item.map_err(|message| error(ErrorKind::Invalid, message))?;
    }
    stravia_vendor_common::ensure_native_platform();
    stravia_vendor_sdk::codec::normalize_request_tool_results(request)
        .map_err(|err| err.into_request_plugin_error())
}

fn error(kind: ErrorKind, message: impl Into<String>) -> PluginError {
    PluginError {
        kind,
        message: message.into(),
        upstream_status: None,
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;

    #[test]
    fn repeated_result_cannot_complete_a_different_call_before_a_reminder() {
        use stravia_protocol_contract::protocol::ir::{AiItem, AiRequest, Role, ToolCall};
        let call = |id: &str| AiItem::function_call(ToolCall::json(id, "read", "{}"));
        let mut reminder = AiItem::output_text("review");
        reminder.role = Role::Developer;
        let mut req = AiRequest::new(
            "model",
            vec![
                call("a"),
                call("b"),
                AiItem::function_call_output("a", serde_json::json!("first")),
                AiItem::function_call_output("a", serde_json::json!("again")),
                reminder,
            ],
        );
        let error = normalize_tool_results(&mut req).unwrap_err();
        assert!(matches!(error.kind, ErrorKind::Invalid));
        assert_eq!(req.items[3].tool_call_id.as_deref(), Some("a"));
        req.items[3].tool_call_id = Some("b".into());
        normalize_tool_results(&mut req).unwrap();
        assert_eq!(req.items[3].tool_call_id.as_deref(), Some("b"));
    }

    struct TestCell {
        snapshot: std::cell::RefCell<stravia_vendor_sdk::state::Snapshot>,
        concurrent_payload: std::cell::RefCell<Option<Vec<u8>>>,
    }

    impl TestCell {
        fn new(revision: u64, payload: Option<Vec<u8>>) -> Self {
            Self {
                snapshot: std::cell::RefCell::new(stravia_vendor_sdk::state::Snapshot {
                    revision,
                    payload,
                }),
                concurrent_payload: std::cell::RefCell::new(None),
            }
        }
    }

    impl BusinessCell for TestCell {
        fn load(
            &self,
        ) -> Result<stravia_vendor_sdk::state::Snapshot, stravia_vendor_sdk::state::Error> {
            Ok(self.snapshot.borrow().clone())
        }

        fn compare_exchange(
            &self,
            revision: u64,
            bytes: &[u8],
        ) -> Result<(), stravia_vendor_sdk::state::Error> {
            let mut snapshot = self.snapshot.borrow_mut();
            if let Some(payload) = self.concurrent_payload.borrow_mut().take() {
                snapshot.revision += 1;
                snapshot.payload = Some(payload);
            }
            if snapshot.revision != revision {
                return Err(stravia_vendor_sdk::state::Error::Conflict);
            }
            snapshot.revision += 1;
            snapshot.payload = Some(bytes.to_vec());
            Ok(())
        }
    }

    #[test]
    fn checkpoint_revert_is_distinct_per_admission_and_survives_cas_conflict() {
        let parent = TestCell::new(0, None);
        checkpoint_turn(&parent, "a", "first", None);
        let checkpoint = parent.load().unwrap();
        let sibling = TestCell::new(checkpoint.revision, checkpoint.payload.clone());
        let (left, _) = checkpoint_turn(&parent, "left", "edit", Some("revert"));
        let (right, _) = checkpoint_turn(&sibling, "right", "edit", Some("revert"));
        assert_ne!(left.trajectory_id, right.trajectory_id);
        assert_ne!(left.cascade_id, right.cascade_id);
        let retry = TestCell::new(checkpoint.revision, checkpoint.payload);
        *retry.concurrent_payload.borrow_mut() = sibling.load().unwrap().payload;
        let (retried, assigned) = checkpoint_turn(&retry, "right", "edit", Some("revert"));
        assert_eq!(retried.trajectory_id, right.trajectory_id);
        assert_eq!(wire_step(&retried), None);
        assert!(!assigned);
        let (tool, assigned) = checkpoint_turn(&retry, "right", "tool", Some("revert"));
        assert_eq!(tool.cascade_id, right.cascade_id);
        assert_eq!(wire_step(&tool), Some(1));
        assert!(!assigned);
    }

    #[test]
    fn concurrent_affinity_update_preserves_other_steps_and_assignments() {
        let cell = TestCell::new(1, Some(encode_state(&PrivateState::default()).unwrap()));
        let mut other = PrivateState::default();
        let other_shape = other.advance_session(session_shape(Some("other")));
        let key = format!("router|{}", other_shape.cascade_id);
        other.record_assignment(
            &key,
            &ModelAssignmentState {
                jwt: "other-jwt".into(),
                model_uid: "other-model".into(),
            },
        );
        *cell.concurrent_payload.borrow_mut() = Some(encode_state(&other).unwrap());
        let current = advance_session(&cell, session_shape(Some("current")), None).unwrap();
        assert_eq!(current.step_index, 0);
        let mut state = decode_state(cell.load().unwrap().payload.as_deref()).unwrap();
        assert_eq!(state.assignments[&key].jwt, "other-jwt");
        assert_eq!(
            state
                .advance_session(session_shape(Some("other")))
                .step_index,
            1
        );
        assert_eq!(
            state
                .advance_session(session_shape(Some("current")))
                .step_index,
            1
        );
    }

    #[test]
    fn unary_headers_and_tool_steps_match_independent_captures() {
        for sample in [
            include_str!("../tests/fixtures/devin-rpc.json"),
            include_str!("../tests/fixtures/devin-rpc.repeat.json"),
        ] {
            let sample: Value = serde_json::from_str(sample).unwrap();
            for (operation, headers) in [
                ("assign", connect_headers("placeholder", false, false)),
                ("catalog", catalog_headers("placeholder")),
            ] {
                let expected = sample[operation]["headers"].as_array().unwrap();
                // H2 伪头和最终 content-length 由宿主添加。
                assert_eq!(expected.len(), headers.len() + 5);
                for ((name, value), captured) in headers.iter().zip(&expected[4..]) {
                    assert_eq!(name, captured["name"].as_str().unwrap());
                    if name != "authorization" {
                        assert_eq!(value, captured["value"].as_str().unwrap());
                    }
                }
            }
            let mut state = PrivateState::default();
            let rounds = sample["tool_rounds"].as_array().unwrap();
            assert_eq!(rounds.len(), 2);
            assert_eq!(rounds[1]["tool_result_matches"], true);
            for round in rounds {
                let shape = state.advance_session(session_shape(Some("tool-round")));
                assert_eq!(round["step_index"], shape.step_index);
            }
        }
    }

    #[test]
    fn interactive_inference_headers_match_cli_order() {
        let plain = connect_headers("token", true, false);
        let plain_names: Vec<&str> = plain.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            plain_names,
            [
                "authorization",
                "sentry-trace",
                "content-type",
                "connect-protocol-version",
                "accept",
                "accept-encoding",
                "host",
                "content-length",
            ]
        );
        assert_eq!(plain[0].1, "Basic token-token");
        assert_eq!(plain[2].1, "application/connect+proto");
        assert_eq!(plain[5].1, "gzip");
        assert!(plain[6].1.is_empty());
        assert!(plain[7].1.is_empty());

        let compressed = connect_headers("token", true, true);
        let compressed_names: Vec<&str> =
            compressed.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            compressed_names,
            [
                "authorization",
                "sentry-trace",
                "connect-content-encoding",
                "content-type",
                "connect-protocol-version",
                "accept",
                "accept-encoding",
                "host",
                "content-length",
            ]
        );
        assert_eq!(compressed[2].1, "gzip");
    }

    #[test]
    fn connect_invalid_argument_is_an_ordinary_request_error() {
        let body = br#"{"code":"invalid_argument","message":"invalid request"}"#;
        assert_eq!(
            connect_http_error_kind(body).unwrap().model_error_kind(),
            Some(AiErrorKind::InvalidRequest)
        );
        assert!(connect_http_error_kind(br#"{"code":"permission_denied"}"#).is_none());
    }

    #[test]
    fn errors_before_stream_output_return_without_committing_terminal_events() {
        use stravia_protocol_contract::protocol::ir::AiError;
        assert!(uncommitted_stream_error(&[AiStreamDelta::UnexpectedEof], false).is_some());
        assert!(uncommitted_stream_error(&[], false).is_none());
        let error = AiStreamDelta::StreamError {
            error: AiError::new(AiErrorKind::InvalidRequest, "rejected"),
        };
        let metadata = AiStreamDelta::MessageStart {
            id: String::new(),
            model: "resolved".into(),
        };
        let failure = uncommitted_stream_error(&[metadata, error.clone()], false).unwrap();
        assert_eq!(
            failure.kind.model_error_kind(),
            Some(AiErrorKind::InvalidRequest)
        );
        assert!(uncommitted_stream_error(std::slice::from_ref(&error), true).is_none());
        let partial = [AiStreamDelta::TextDelta("partial".into()), error];
        assert!(uncommitted_stream_error(&partial, false).is_none());
    }

    fn checkpoint_turn(
        cell: &TestCell,
        admission: &str,
        turn: &str,
        branch: Option<&str>,
    ) -> (SessionShape, bool) {
        let child = matches!(branch, Some("fork" | "first-fork"));
        let mut provider: ProviderSnapshot = serde_json::from_value(serde_json::json!({
            "provider_id":"devin", "channel":"devin", "base_url":"", "protocol":"devin",
            "operation_metadata": {"transport_affinity": if child {"child"} else {"parent"},
                "atomic_lineage_branched": matches!(branch, Some("fork" | "revert")), "atomic_admission_id": admission, "model_turn_id": turn}
        })).unwrap();
        if child {
            provider.operation_metadata.insert(
                "forked_from_thread_transport_affinity".into(),
                "parent".into(),
            );
        }
        let seed = session_seed(&provider).unwrap();
        let (shape, cached) = prepare_session(cell, &provider, &seed, "router").unwrap();
        let key = format!("router|{}", shape.cascade_id);
        let assigned = update_state(cell, |state| {
            if cached.is_some() {
                return false;
            }
            state.record_assignment(
                &key,
                &ModelAssignmentState {
                    jwt: String::new(),
                    model_uid: turn.into(),
                },
            );
            true
        })
        .unwrap();
        (
            advance_session(cell, shape, turn_id(&provider)).unwrap(),
            assigned,
        )
    }

    #[test]
    fn checkpoint_revert_rotates_once_and_refreshes_assignment() {
        let cell = TestCell::new(0, None);
        let (first, _) = checkpoint_turn(&cell, "a", "one", None);
        let checkpoint = cell.load().unwrap();
        let (second, assigned) = checkpoint_turn(&cell, "b", "two", None);
        assert_eq!(wire_step(&second), Some(1));
        assert!(!assigned);
        let reverted = TestCell::new(checkpoint.revision, checkpoint.payload);
        let (new, assigned) = checkpoint_turn(&reverted, "c", "edit", Some("revert"));
        assert_ne!(new.trajectory_id, first.trajectory_id);
        assert_ne!(new.cascade_id, first.cascade_id);
        assert_eq!(wire_step(&new), None);
        assert!(assigned);
        let (retry, assigned) = checkpoint_turn(&reverted, "c", "edit", Some("revert"));
        assert_eq!(retry.trajectory_id, new.trajectory_id);
        assert_eq!(retry.cascade_id, new.cascade_id);
        assert_eq!(wire_step(&retry), None);
        assert!(!assigned);
        let (next, assigned) = checkpoint_turn(&reverted, "d", "next", None);
        assert_eq!(next.trajectory_id, new.trajectory_id);
        assert_eq!(wire_step(&next), Some(1));
        assert!(!assigned);
    }

    #[test]
    fn first_fork_inherits_parent_even_without_prior_sibling() {
        let cell = TestCell::new(0, None);
        let (parent, _) = checkpoint_turn(&cell, "a", "one", None);
        let (child, assigned) = checkpoint_turn(&cell, "b", "two", Some("first-fork"));
        assert_eq!(child.trajectory_id, parent.trajectory_id);
        assert_eq!(child.cascade_id, parent.cascade_id);
        assert_eq!(wire_step(&child), Some(1));
        assert!(!assigned);
    }

    #[test]
    fn sticky_fork_source_does_not_prevent_child_rewind() {
        let cell = TestCell::new(0, None);
        checkpoint_turn(&cell, "a", "one", None);
        let (child, _) = checkpoint_turn(&cell, "b", "two", Some("fork"));
        let (retry, assigned) = checkpoint_turn(&cell, "b", "two", Some("fork"));
        assert_eq!(retry.trajectory_id, child.trajectory_id);
        assert!(!assigned);
        let (edited, assigned) = checkpoint_turn(&cell, "c", "edit", Some("fork"));
        assert_ne!(edited.trajectory_id, child.trajectory_id);
        assert_ne!(edited.cascade_id, child.cascade_id);
        assert_eq!(wire_step(&edited), None);
        assert!(assigned);
    }

    #[test]
    fn checkpoint_fork_keeps_parent_ids_step_and_assignment() {
        let cell = TestCell::new(0, None);
        let (first, _) = checkpoint_turn(&cell, "a", "one", None);
        let checkpoint = cell.load().unwrap();
        checkpoint_turn(&cell, "b", "two", None);
        let fork = TestCell::new(checkpoint.revision, checkpoint.payload);
        let (child, assigned) = checkpoint_turn(&fork, "c", "fork", Some("fork"));
        assert_eq!(child.trajectory_id, first.trajectory_id);
        assert_eq!(child.cascade_id, first.cascade_id);
        assert_eq!(wire_step(&child), Some(1));
        assert!(!assigned);
    }

    #[test]
    fn execution_epochs_rotate_native_ids_and_reset_steps_on_a_b_a() {
        let mut state = PrivateState::default();
        let legacy = session_shape(Some("scoped-a"));
        let mut previous = Vec::new();
        for (epoch, affinity, seed) in [
            (0, "scoped-a", "00000000-0000-4000-8000-000000000000"),
            (1, "scoped-b", "00000000-0000-4000-8000-000000000001"),
            (2, "scoped-a", "00000000-0000-4000-8000-000000000002"),
        ] {
            let mut provider: ProviderSnapshot = serde_json::from_value(serde_json::json!({
                "provider_id":"devin", "channel":"devin", "base_url":"", "protocol":"devin",
                "operation_metadata": {"transport_affinity":affinity, "trajectory_epoch":epoch,
                                       "execution_session_id":seed}
            }))
            .unwrap();
            let mut send = |provider: &ProviderSnapshot| {
                let shape = state.prepare_session(provider, &session_seed(provider).unwrap());
                state.advance_session(shape)
            };
            let first = send(&provider);
            let next = send(&provider);
            assert_eq!(wire_step(&first), None);
            assert_eq!(wire_step(&next), Some(1));
            assert_eq!(first.trajectory_id, next.trajectory_id);
            assert_eq!(first.cascade_id, next.cascade_id);
            if epoch == 0 {
                assert_eq!(first.trajectory_id, legacy.trajectory_id);
                assert_eq!(first.cascade_id, legacy.cascade_id);
            } else {
                let expected = session_shape(Some(&format!("{seed}\0{affinity}")));
                assert_eq!(first.trajectory_id, expected.trajectory_id);
                assert_eq!(first.cascade_id, expected.cascade_id);
                provider
                    .operation_metadata
                    .insert("transport_affinity".into(), "fork".into());
                let fork = send(&provider);
                assert_ne!(fork.trajectory_id, first.trajectory_id);
                assert_ne!(fork.cascade_id, first.cascade_id);
                assert_eq!(wire_step(&fork), None);
                provider.operation_metadata.remove("transport_affinity");
                assert_eq!(session_seed(&provider).as_deref(), Some(seed));
                provider
                    .operation_metadata
                    .insert("transport_affinity".into(), affinity.into());
                provider.operation_metadata.remove("execution_session_id");
                let rotated = format!("{affinity}:epoch:{epoch}");
                assert_eq!(session_seed(&provider).as_deref(), Some(rotated.as_str()));
                for invalid in ["0195C8A0-0000-4000-8000-000000000022", "malformed"] {
                    provider
                        .operation_metadata
                        .insert("execution_session_id".into(), invalid.into());
                    assert!(session_seed(&provider).is_none());
                }
            }
            for id in [first.trajectory_id, first.cascade_id] {
                assert_ne!(id, seed);
                assert!(!previous.contains(&id));
                previous.push(id);
            }
        }
    }

    #[test]
    fn persisted_state_preserves_native_steps_across_restart_and_principal_boundaries() {
        let affinity = Some("principal-a/target-a/session");
        let mut state = PrivateState::default();
        let first = state.advance_session(session_shape(affinity));
        assert_eq!(first.step_index, 0);
        assert_eq!(wire_step(&first), None);
        // These are the same serde bytes written/read by production private state.
        let bytes = serde_json::to_vec(&state).unwrap();
        let mut restored: PrivateState = serde_json::from_slice(&bytes).unwrap();
        let second = restored.advance_session(session_shape(affinity));
        assert_eq!(second.step_index, 1);
        assert_eq!(wire_step(&second), Some(1));
        assert_eq!(second.cascade_id, first.cascade_id);
        let bytes = serde_json::to_vec(&restored).unwrap();
        let mut restored: PrivateState = serde_json::from_slice(&bytes).unwrap();
        let third = restored.advance_session(session_shape(affinity));
        assert_eq!(third.step_index, 2);
        assert_eq!(wire_step(&third), Some(2));
        assert_eq!(third.trajectory_id, first.trajectory_id);
        assert_eq!(
            restored
                .advance_session(session_shape(Some("principal-b/target-a/session")))
                .step_index,
            0
        );
        assert_eq!(restored.advance_session(session_shape(None)).step_index, 0);
        assert_eq!(restored.advance_session(session_shape(None)).step_index, 0);
    }

    fn wire_step(shape: &SessionShape) -> Option<u64> {
        use crate::codec::devin_connect::proto::parse_fields;
        let request = stravia_protocol_contract::protocol::ir::AiRequest::new("swe-2", Vec::new());
        let body = encode_prepared_request(
            &request,
            "test-credential",
            shape,
            None,
            DevinClientPlatform::Linux,
            "test-fingerprint",
        )
        .unwrap();
        let fields = parse_fields(&body).unwrap();
        let trajectory = fields.iter().find(|field| field.number == 15).unwrap();
        parse_fields(trajectory.bytes)
            .unwrap()
            .iter()
            .find(|field| field.number == 2)
            .map(|field| field.scalar)
    }

    #[test]
    fn new_sessions_do_not_reset_existing_native_steps() {
        let mut state = PrivateState::default();
        for index in 0..256 {
            let affinity = format!("scoped/{index}");
            assert_eq!(
                state
                    .advance_session(session_shape(Some(&affinity)))
                    .step_index,
                0
            );
        }
        let resumed = state.advance_session(session_shape(Some("scoped/0")));
        assert_eq!(resumed.step_index, 1);
        let fresh = state.advance_session(session_shape(Some("scoped/new")));
        assert_eq!(fresh.step_index, 0);
        assert_eq!(
            state
                .advance_session(session_shape(Some("scoped/0")))
                .step_index,
            2
        );
        assert_eq!(
            state
                .advance_session(session_shape(Some("scoped/new")))
                .step_index,
            1
        );
    }

    #[test]
    fn assignment_growth_preserves_cascade_bindings_and_native_steps() {
        let mut state = PrivateState::default();
        let first = state.advance_session(session_shape(Some("active-session")));
        let first_key = format!("router|{}", first.cascade_id);
        state.record_assignment(
            &first_key,
            &ModelAssignmentState {
                jwt: "active-jwt".into(),
                model_uid: "active-model".into(),
            },
        );
        for index in 0..80 {
            state.record_assignment(
                &format!("router|cascade-{index}"),
                &ModelAssignmentState {
                    jwt: format!("jwt-{index}"),
                    model_uid: format!("model-{index}"),
                },
            );
        }
        let mut restored = decode_state(Some(&encode_state(&state).unwrap())).unwrap();
        assert_eq!(restored.assignments[&first_key].jwt, "active-jwt");
        assert_eq!(restored.assignments[&first_key].model_uid, "active-model");
        let resumed = restored.advance_session(session_shape(Some("active-session")));
        assert_eq!(resumed.cascade_id, first.cascade_id);
        assert_eq!(resumed.step_index, 1);
    }

    #[test]
    fn legacy_auth_fields_are_not_imported_into_business_state() {
        let legacy = br#"{
            "state":"pending-auth",
            "redirect_uri":"http://localhost/callback",
            "code_verifier":"pending-verifier",
            "manual":false,
            "assignments":{"router|cascade":{"jwt":"bound-jwt","model_uid":"resolved"}},
            "next_steps":{"trajectory":7}
        }"#;
        let state = decode_state(Some(legacy)).unwrap();
        let migrated: Value = serde_json::from_slice(&encode_state(&state).unwrap()).unwrap();
        assert_eq!(
            migrated["assignments"]["router|cascade"]["jwt"],
            "bound-jwt"
        );
        assert_eq!(migrated["next_steps"]["trajectory"], 7);
        assert!(migrated.get("code_verifier").is_none());
        assert!(migrated.get("state").is_none());
    }
}
