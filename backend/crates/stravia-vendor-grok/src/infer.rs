//! Cursor ConnectRPC `InferenceService` inference for Grok Build unified.
//!
//! Uses Cursor's official HTTP/2 `BidiSSETransport` (`BidiService/BidiAppend` +
//! `InferenceService/RunInferenceSSE`) so the full bidirectional handshake
//! (`run_request` -> `run_ready` -> `invoke_model` -> `invocation_response`* ->
//! `invocation_end` -> `finish_run`) runs over standard Wasm `http_start` streams
//! using the Node.js agent-host OpenSSL TLS/H2 shape.

use std::collections::HashMap;

use base64::Engine as _;
use serde_json::{Map, Value};
use stravia_protocol_contract::protocol::ir::{
    AiError, AiErrorKind, AiItem, AiRequest, AiStreamDelta, ContentBlock, MediaSource,
    MessageContent, Role, ToolCall, ToolCallId, Usage,
};
use stravia_vendor_common::common;
use stravia_vendor_sdk::{
    ErrorKind, GuestHost, OperationOutput, PluginError, ProviderSnapshot, read_http_body,
};

use crate::discovery::{
    DEFAULT_REASONING_PARAMETER_ID, EFFORT_PARAMETER_IDS, META_DEFAULT_PARAMETERS,
    META_MAX_MODE_ONLY, META_PARAMETERS_KNOWN, META_REASONING_PARAMETER_ID, META_VARIANTS,
    StoredModelVariant, default_variant,
};
use crate::proto::{
    self, ConnectFrameDecoder, CursorErrorDetails, InferenceStreamResponse, ModelParameter,
    ProtoWriter, RoutingMessage, RunInferenceServerMessage,
};
use crate::{
    GROK_CLIENT_VERSION, GROK_TUI_APP, MAX_JSON_BODY, access_token, api_base_url,
    cursor_client_key, grok_net_options, net_fields,
};

const CONNECT_USER_AGENT: &str = "connect-es/1.6.1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedRequestedModel {
    pub(crate) max_mode: bool,
    pub(crate) parameters: Vec<ModelParameter>,
}

fn requested_effort_of(request: &AiRequest) -> (Option<&str>, bool) {
    use stravia_protocol_contract::thinking::{TargetThinkingControl, ThinkingLevel};

    match &request.reasoning.target_control {
        Some(TargetThinkingControl::Hidden) => (None, false),
        Some(TargetThinkingControl::Effort { value }) => {
            let trimmed = value.trim();
            ((!trimmed.is_empty()).then_some(trimmed), true)
        }
        None => match request.reasoning.level {
            Some(ThinkingLevel::Off) => (Some("none"), false),
            Some(level) => (Some(level.as_str()), false),
            None => (None, false),
        },
    }
}

pub(crate) fn resolve_requested_model(
    request: &AiRequest,
    metadata: Option<&stravia_vendor_sdk::ModelMetadata>,
) -> Result<ResolvedRequestedModel, PluginError> {
    let (requested_effort, explicit_target_control) = requested_effort_of(request);

    let extensions = metadata.map(|m| &m.extensions);
    let max_mode_only = extensions
        .and_then(|ext| ext.get(META_MAX_MODE_ONLY))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let parameters_known = extensions
        .and_then(|ext| ext.get(META_PARAMETERS_KNOWN))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let reasoning_param_id = extensions
        .and_then(|ext| ext.get(META_REASONING_PARAMETER_ID))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let declared_efforts: Option<Vec<&str>> = extensions
        .and_then(|ext| ext.get("reasoning_efforts"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect()
        });
    let variants: Vec<StoredModelVariant> = extensions
        .and_then(|ext| ext.get(META_VARIANTS))
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let default_params: Vec<ModelParameter> = extensions
        .and_then(|ext| ext.get(META_DEFAULT_PARAMETERS))
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();

    let starting_variant = default_variant(&variants, max_mode_only);
    let starting_params = starting_variant
        .map(|v| v.parameters.as_slice())
        .unwrap_or(&default_params);
    let starting_max_mode = max_mode_only || starting_variant.is_some_and(|v| v.is_max_mode);

    let Some(requested_effort) = requested_effort else {
        return Ok(ResolvedRequestedModel {
            max_mode: starting_max_mode,
            parameters: starting_params.to_vec(),
        });
    };

    // Resolve and validate against declared `reasoning_efforts` when present.
    let resolved_effort = if let Some(efforts) = declared_efforts.as_deref() {
        match efforts
            .iter()
            .find(|candidate| candidate.eq_ignore_ascii_case(requested_effort))
        {
            Some(exact) => *exact,
            None => {
                return Err(common::plugin_error(
                    ErrorKind::Invalid,
                    format!(
                        "Grok model does not declare requested reasoning effort `{requested_effort}`"
                    ),
                ));
            }
        }
    } else {
        requested_effort
    };

    // Discovered model explicitly has no reasoning effort parameter: do not invent
    // unknown parameters that upstream rejects with BAD_MODEL_NAME.
    let param_id = match reasoning_param_id {
        Some(id) => id,
        None if parameters_known && declared_efforts.is_none() => {
            if explicit_target_control {
                return Err(common::plugin_error(
                    ErrorKind::Invalid,
                    "Grok model does not declare a reasoning effort parameter",
                ));
            }
            return Ok(ResolvedRequestedModel {
                max_mode: starting_max_mode,
                parameters: starting_params.to_vec(),
            });
        }
        None => DEFAULT_REASONING_PARAMETER_ID,
    };

    if let Some(solved) = solve_parameter_change(
        &variants,
        starting_params,
        param_id,
        resolved_effort,
        max_mode_only,
    ) {
        return Ok(ResolvedRequestedModel {
            max_mode: max_mode_only || solved.is_max_mode,
            parameters: solved.parameters.clone(),
        });
    }

    let merged = merge_param(
        starting_params,
        ModelParameter {
            id: param_id.to_owned(),
            value: resolved_effort.to_owned(),
        },
    );
    Ok(ResolvedRequestedModel {
        max_mode: starting_max_mode,
        parameters: merged,
    })
}

fn merge_param(params: &[ModelParameter], change: ModelParameter) -> Vec<ModelParameter> {
    let mut next = params.to_vec();
    if let Some(existing) = next.iter_mut().find(|p| p.id == change.id) {
        existing.value = change.value;
    } else {
        next.push(change);
    }
    next
}

fn params_match_exactly(variant: &StoredModelVariant, params: &[ModelParameter]) -> bool {
    variant.parameters.len() == params.len()
        && variant
            .parameters
            .iter()
            .all(|vp| params.iter().any(|p| p.id == vp.id && p.value == vp.value))
}

fn count_matching_params(variant: &StoredModelVariant, params: &[ModelParameter]) -> usize {
    variant
        .parameters
        .iter()
        .filter(|vp| params.iter().any(|p| p.id == vp.id && p.value == vp.value))
        .count()
}

/// Port of `solveParameterChange` from `xai-grok-agent-host.cjs`.
fn solve_parameter_change<'a>(
    variants: &'a [StoredModelVariant],
    current_params: &[ModelParameter],
    param_id: &str,
    param_value: &str,
    want_max: bool,
) -> Option<&'a StoredModelVariant> {
    if variants.is_empty() {
        return None;
    }
    let merged = merge_param(
        current_params,
        ModelParameter {
            id: param_id.to_owned(),
            value: param_value.to_owned(),
        },
    );
    if let Some(exact) = variants.iter().find(|v| params_match_exactly(v, &merged)) {
        return Some(exact);
    }
    let tiebreak_params = default_variant(variants, want_max)
        .map(|v| v.parameters.as_slice())
        .unwrap_or(&[]);
    variants
        .iter()
        .filter(|v| {
            v.parameters
                .iter()
                .any(|p| p.id == param_id && p.value == param_value)
        })
        .max_by_key(|v| {
            (
                count_matching_params(v, &merged),
                count_matching_params(v, tiebreak_params),
            )
        })
}

/// When a Cursor Free account rejects the catalog's default `isDefaultNonMaxConfig`
/// variant (e.g. `reasoning_effort=high, fast=true`) with "Model unavailable on Free"
/// before `RunReady`, select the model's fixed Free-tier variant (`medium` effort +
/// `fast=false`/`speed=default`, non-max mode) without changing models or overriding
/// an explicit non-medium effort choice.
pub(crate) fn resolve_free_tier_fallback(
    request: &AiRequest,
    metadata: Option<&stravia_vendor_sdk::ModelMetadata>,
    attempted: &ResolvedRequestedModel,
) -> Option<ResolvedRequestedModel> {
    let (requested_effort, _) = requested_effort_of(request);
    if let Some(effort) = requested_effort
        && !effort.eq_ignore_ascii_case("medium")
    {
        return None;
    }

    let extensions = metadata.map(|m| &m.extensions);
    let reasoning_param_id = extensions
        .and_then(|ext| ext.get(META_REASONING_PARAMETER_ID))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            attempted
                .parameters
                .iter()
                .find(|p| EFFORT_PARAMETER_IDS.contains(&p.id.as_str()))
                .map(|p| p.id.as_str())
        });
    let variants: Vec<StoredModelVariant> = extensions
        .and_then(|ext| ext.get(META_VARIANTS))
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();

    let is_non_fast = |params: &[ModelParameter]| {
        params.iter().all(|p| match p.id.as_str() {
            "fast" => p.value.eq_ignore_ascii_case("false"),
            "speed" => p.value.eq_ignore_ascii_case("default"),
            _ => true,
        })
    };

    let candidate = if !variants.is_empty() {
        let non_max: Vec<&StoredModelVariant> = variants
            .iter()
            .filter(|v| !v.is_max_mode && is_non_fast(&v.parameters))
            .collect();
        let chosen = if let Some(effort_id) = reasoning_param_id {
            non_max
                .iter()
                .copied()
                .find(|v| {
                    v.parameters
                        .iter()
                        .any(|p| p.id == effort_id && p.value.eq_ignore_ascii_case("medium"))
                })
                .or_else(|| non_max.first().copied())
        } else {
            non_max.first().copied()
        }?;
        ResolvedRequestedModel {
            max_mode: false,
            parameters: chosen.parameters.clone(),
        }
    } else {
        let mut params = attempted.parameters.clone();
        for p in &mut params {
            match p.id.as_str() {
                "fast" => p.value = "false".into(),
                "speed" => p.value = "default".into(),
                id if Some(id) == reasoning_param_id => p.value = "medium".into(),
                _ => {}
            }
        }
        ResolvedRequestedModel {
            max_mode: false,
            parameters: params,
        }
    };

    (candidate != *attempted).then_some(candidate)
}

enum RunOnceError {
    BeforeRunReady {
        error: PluginError,
        free_tier_gating: bool,
    },
    Failed(PluginError),
}

pub(crate) fn execute(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    mut request: AiRequest,
) -> Result<OperationOutput, PluginError> {
    let model = provider
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .or_else(|| (!request.model.trim().is_empty()).then_some(request.model.trim()))
        .ok_or_else(|| common::plugin_error(ErrorKind::Invalid, "inference requires a model"))?
        .to_owned();

    let token = access_token(provider)?;
    let client_key = cursor_client_key(provider);
    let conversation = run_conversation(provider);
    let base = api_base_url(provider);
    use stravia_protocol_contract::protocol::{ids::MidConversationSystem, ir::instructions};
    let capability = if base == crate::DEFAULT_CURSOR_BASE_URL {
        MidConversationSystem::Native
    } else {
        MidConversationSystem::UserReminder
    };
    instructions::apply_instruction_capability(&mut request.items, capability)
        .map_err(|error| common::plugin_error(ErrorKind::Invalid, error))?;

    let resolved_model = resolve_requested_model(&request, provider.model_metadata.as_ref())?;
    let stream_request_bytes = encode_inference_stream_request(&request)?;

    host.emit_started()?;

    match execute_attempt(
        host,
        &base,
        token,
        &client_key,
        &conversation,
        &model,
        &resolved_model,
        &request,
        &stream_request_bytes,
    ) {
        Ok(out) => Ok(out),
        Err(RunOnceError::BeforeRunReady {
            error,
            free_tier_gating: true,
        }) => {
            if let Some(fallback) = resolve_free_tier_fallback(
                &request,
                provider.model_metadata.as_ref(),
                &resolved_model,
            ) {
                execute_attempt(
                    host,
                    &base,
                    token,
                    &client_key,
                    &conversation,
                    &model,
                    &fallback,
                    &request,
                    &stream_request_bytes,
                )
                .map_err(|err| match err {
                    RunOnceError::BeforeRunReady { error, .. } | RunOnceError::Failed(error) => {
                        error
                    }
                })
            } else {
                Err(error)
            }
        }
        Err(RunOnceError::BeforeRunReady { error, .. } | RunOnceError::Failed(error)) => Err(error),
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_attempt(
    host: &GuestHost,
    base: &str,
    token: &str,
    client_key: &str,
    conversation: &proto::RunConversation,
    model: &str,
    resolved_model: &ResolvedRequestedModel,
    request: &AiRequest,
    stream_request_bytes: &[u8],
) -> Result<OperationOutput, RunOnceError> {
    let request_id = uuid::Uuid::new_v4().to_string();
    let invocation_id = uuid::Uuid::new_v4().to_string();
    let run_request_msg = encode_run_request_for(conversation, model, resolved_model, request);

    // 1) Queue seqno=0 (RunInferenceRunRequest) before opening RunInferenceSSE so the
    //    server never blocks waiting for the initial client frame before flushing headers.
    bidi_append(
        host,
        base,
        token,
        client_key,
        &request_id,
        0,
        &run_request_msg,
    )
    .map_err(RunOnceError::Failed)?;

    // 2) Open the server-streaming RunInferenceSSE response channel.
    let sse_req = stravia_vendor_sdk::net::Request {
        method: "POST".into(),
        url: format!("{base}/aiserver.v1.InferenceService/RunInferenceSSE"),
        headers: net_fields(streaming_headers(token, client_key, &request_id)),
        body: proto::encode_connect_frame(&proto::encode_bidi_request_id(&request_id)),
    };
    let sse_resp = host
        .http_start(sse_req, &grok_net_options())
        .map_err(RunOnceError::Failed)?;
    let status = sse_resp.status().map_err(RunOnceError::Failed)?;
    if !(200..300).contains(&status) {
        let body = read_http_body(&sse_resp, MAX_JSON_BODY).map_err(RunOnceError::Failed)?;
        return Err(RunOnceError::Failed(http_status_error(
            "RunInferenceSSE",
            status,
            &body,
        )));
    }

    let mut decoder = ConnectFrameDecoder::new();
    let mut parser = RunInferenceStream::new(&invocation_id, model);
    let mut output = stravia_vendor_sdk::codec::open_accumulator()
        .map_err(|err| RunOnceError::Failed(err.into_response_plugin_error()))?;

    let mut emit = |delta: AiStreamDelta| -> Result<(), PluginError> {
        host.emit_delta(&delta)?;
        if let AiStreamDelta::StreamError { error } = delta {
            return Err(PluginError {
                kind: ErrorKind::upstream(Some(error.kind), None),
                message: error.message,
                upstream_status: error.status_code,
            });
        }
        output
            .push_deltas(std::slice::from_ref(&delta))
            .map_err(|err| err.into_response_plugin_error())?;
        Ok(())
    };

    let mut invoked = false;
    while let Some(chunk) = sse_resp.read_body().map_err(RunOnceError::Failed)? {
        decoder.push(&chunk);
        while let Some(frame) = decoder.next_frame().map_err(|e| {
            RunOnceError::Failed(common::plugin_error(ErrorKind::InvalidResponse, e))
        })? {
            if frame.is_end_stream() {
                if let Err(end_err) = check_end_stream_error(&frame.payload) {
                    return if !invoked {
                        Err(RunOnceError::BeforeRunReady {
                            error: end_err.error,
                            free_tier_gating: end_err.free_tier_gating,
                        })
                    } else {
                        Err(RunOnceError::Failed(end_err.error))
                    };
                }
                continue;
            }
            let server_msg = proto::decode_server_message(&frame.payload).map_err(|e| {
                RunOnceError::Failed(common::plugin_error(ErrorKind::InvalidResponse, e))
            })?;
            match server_msg {
                RunInferenceServerMessage::RunReady {
                    resolved_model,
                    config_fingerprint,
                } => {
                    if let Some(m) = resolved_model {
                        parser.set_resolved_model(m);
                    }
                    if !invoked {
                        let invoke_msg = proto::encode_client_invoke_model(
                            &invocation_id,
                            stream_request_bytes,
                            &config_fingerprint,
                        );
                        bidi_append(host, base, token, client_key, &request_id, 1, &invoke_msg)
                            .map_err(RunOnceError::Failed)?;
                        invoked = true;
                    }
                }
                RunInferenceServerMessage::InvocationResponse { stream_response } => {
                    parser
                        .handle_response(*stream_response, &mut emit)
                        .map_err(RunOnceError::Failed)?;
                }
                RunInferenceServerMessage::InvocationEnd { error } => {
                    parser
                        .handle_end(error, &mut emit)
                        .map_err(RunOnceError::Failed)?;
                    break;
                }
                RunInferenceServerMessage::Heartbeat | RunInferenceServerMessage::Other => {}
            }
            if parser.is_finished() {
                break;
            }
        }
        if parser.is_finished() {
            break;
        }
    }

    if !invoked {
        return Err(RunOnceError::Failed(common::plugin_error(
            ErrorKind::InvalidResponse,
            "Cursor RunInference stream closed before RunReady handshake",
        )));
    }
    if decoder.has_trailing_bytes() && !parser.is_finished() {
        return Err(RunOnceError::Failed(common::plugin_error(
            ErrorKind::InvalidResponse,
            "truncated ConnectRPC frame on RunInferenceSSE stream",
        )));
    }

    parser.finish(&mut emit).map_err(RunOnceError::Failed)?;

    // Best-effort FinishRun (seqno=2); ignore transport errors after invocation already completed.
    let finish_msg = proto::encode_client_finish_run(false, true);
    let _ = bidi_append(host, base, token, client_key, &request_id, 2, &finish_msg);

    let mut complete = output
        .finish()
        .map_err(|err| RunOnceError::Failed(err.into_response_plugin_error()))?;
    if complete.model.is_empty() {
        complete.model = model.to_owned();
    }
    host.emit_completed(&complete)
        .map_err(RunOnceError::Failed)?;
    Ok(OperationOutput::Infer(Box::new(complete)))
}

fn bidi_append(
    host: &GuestHost,
    base: &str,
    token: &str,
    client_key: &str,
    request_id: &str,
    seqno: i64,
    payload: &[u8],
) -> Result<(), PluginError> {
    let body = proto::encode_bidi_append_request(request_id, seqno, payload);
    let req = stravia_vendor_sdk::net::Request {
        method: "POST".into(),
        url: format!("{base}/aiserver.v1.BidiService/BidiAppend"),
        headers: net_fields(unary_headers(token, client_key, request_id)),
        body,
    };
    let resp = host.http_start(req, &grok_net_options())?;
    let status = resp.status()?;
    let resp_body = read_http_body(&resp, MAX_JSON_BODY)?;
    if !(200..300).contains(&status) {
        return Err(http_status_error("BidiAppend", status, &resp_body));
    }
    Ok(())
}

/// Headers matching the captured `connect-es/1.6.1` H2 `RunInference` stream in exact wire order.
pub(crate) fn streaming_headers(
    token: &str,
    client_key: &str,
    request_id: &str,
) -> Vec<(String, String)> {
    connect_headers(token, client_key, request_id, true)
}

fn unary_headers(token: &str, client_key: &str, request_id: &str) -> Vec<(String, String)> {
    connect_headers(token, client_key, request_id, false)
}

fn connect_headers(
    token: &str,
    client_key: &str,
    request_id: &str,
    streaming: bool,
) -> Vec<(String, String)> {
    let trace = traceparent();
    let mut headers = vec![
        ("authorization".into(), format!("Bearer {token}")),
        ("backend-traceparent".into(), trace.clone()),
    ];
    let content_type = if streaming {
        headers.push(("connect-accept-encoding".into(), "gzip".into()));
        headers.push(("connect-content-encoding".into(), "gzip".into()));
        "application/connect+proto"
    } else {
        "application/proto"
    };
    headers.extend([
        ("connect-protocol-version".into(), "1".into()),
        ("content-type".into(), content_type.into()),
        ("traceparent".into(), trace),
        ("user-agent".into(), CONNECT_USER_AGENT.into()),
        ("x-cursor-app-domain".into(), "agent".into()),
        ("x-cursor-client-app".into(), "cli".into()),
        ("x-cursor-client-arch".into(), "x64".into()),
        ("x-cursor-client-key".into(), client_key.into()),
        ("x-cursor-client-os".into(), "linux".into()),
        ("x-cursor-client-type".into(), "cli".into()),
        (
            "x-cursor-client-version".into(),
            agent_host_client_version(),
        ),
        ("x-cursor-host-app-name".into(), GROK_TUI_APP.into()),
        (
            "x-cursor-host-app-version".into(),
            GROK_CLIENT_VERSION.into(),
        ),
    ]);
    if streaming {
        headers.push(("x-cursor-streaming".into(), "true".into()));
    }
    headers.extend([
        ("x-original-request-id".into(), request_id.into()),
        ("x-request-id".into(), request_id.into()),
        ("cookie".into(), String::new()),
    ]);
    headers
}

// The unified agent-host builds this label from the current UTC day, not the release date.
fn agent_host_client_version() -> String {
    format!("cli-{}-agent-host", chrono::Utc::now().format("%Y.%m.%d"))
}

fn traceparent() -> String {
    let trace = uuid::Uuid::new_v4().simple().to_string();
    let span = uuid::Uuid::new_v4().simple().to_string();
    format!("00-{trace}-{}-01", &span[..16])
}

fn run_conversation(provider: &ProviderSnapshot) -> proto::RunConversation {
    let label = |key: &str| {
        provider
            .operation_metadata
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let parse_or_v5 = |raw: &str| {
        uuid::Uuid::parse_str(raw.trim())
            .unwrap_or_else(|_| uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, raw.as_bytes()))
    };
    let epoch = common::trajectory_epoch(provider);
    let provider_changed = common::model_turn_provider_changed(provider);
    // epoch == 0 严格维持原 client_conversation_id / session_affinity 派生结果（零回归）；
    // epoch >= 1 以 execution_session_id（或 epoch）经 Uuid::new_v5 派生轮换后的 root，
    // 绝不直出宿主裸 UUIDv4；且跨世代切换屏蔽旧 fork_source 防止生成幽灵父 UUID。
    let base_root = label("client_conversation_id")
        .or_else(|| common::session_affinity(provider))
        .map(parse_or_v5);
    let root = if epoch == 0 {
        base_root.or_else(|| {
            common::execution_session_id(provider)
                .map(|seed| uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, seed.as_bytes()))
        })
    } else if let Some(seed) = common::execution_session_id(provider) {
        let namespace = base_root.unwrap_or(uuid::Uuid::NAMESPACE_OID);
        Some(uuid::Uuid::new_v5(&namespace, seed.as_bytes()))
    } else {
        base_root.map(|base| uuid::Uuid::new_v5(&base, &epoch.to_be_bytes()))
    };
    let (id, fork_source) = match (root, label("transport_affinity")) {
        (Some(root), Some(current)) => {
            let branch = |key: &str| uuid::Uuid::new_v5(&root, key.as_bytes());
            let source = if epoch >= 1 || provider_changed {
                None
            } else {
                label("forked_from_thread_transport_affinity")
                    .filter(|&parent| parent != current)
                    .map(|parent| branch(parent).to_string())
            };
            (branch(current), source)
        }
        (Some(root), None) => (root, None),
        (None, _) => (uuid::Uuid::new_v4(), None),
    };
    proto::RunConversation {
        id: id.to_string(),
        fork_source,
    }
}

pub(crate) fn encode_run_request_for(
    conversation: &proto::RunConversation,
    model: &str,
    resolved: &ResolvedRequestedModel,
    request: &AiRequest,
) -> Vec<u8> {
    let mut routing_texts: Vec<(i32, String)> = Vec::new();
    for item in &request.items {
        let role = match item.role {
            Role::User => 1,
            Role::Assistant => 2,
            _ => continue,
        };
        let text = collect_plain_text(&item.content);
        if !text.is_empty() {
            routing_texts.push((role, text));
        }
    }
    let refs: Vec<RoutingMessage<'_>> = routing_texts
        .iter()
        .map(|(role, text)| RoutingMessage {
            role: *role,
            text: text.as_str(),
        })
        .collect();
    let run_req = proto::encode_run_request(
        conversation,
        model,
        resolved.max_mode,
        &resolved.parameters,
        &refs,
    );
    proto::encode_client_run_request(&run_req)
}

const ROLE_USER: i32 = 1;
const ROLE_ASSISTANT: i32 = 2;
const ROLE_TOOL: i32 = 3;
const ROLE_SYSTEM: i32 = 4;

pub(crate) fn encode_inference_stream_request(request: &AiRequest) -> Result<Vec<u8>, PluginError> {
    let mut w = ProtoWriter::new();

    // field 1: messages (repeated InferenceCoreMessage)
    if let Some(instructions) = request
        .instructions
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        w.write_message(1, &encode_text_message(ROLE_SYSTEM, instructions));
    }
    // 工具名只来自本次历史中已出现的调用，分支和回退不共享映射。
    let mut tool_names = HashMap::new();
    for item in &request.items {
        let msg = encode_item_message(item, &mut tool_names)?;
        w.write_message(1, &msg);
    }

    // field 2: tools (repeated InferenceAgentTool)
    // Official `xai-grok-agent-host.cjs` wraps every tool JSON schema with Vercel AI SDK's
    // `jsonSchema(schema)` before `Struct.fromJsonString(JSON.stringify(tool.parameters))`,
    // encoding `{ "jsonSchema": { "type": "object", ... } }` on the wire. Sending a bare
    // schema causes api2.cursor.sh / xAI to reject the invocation with providerStatusCode=422.
    if let Some(tools) = &request.tools {
        for tool in tools {
            let mut tw = ProtoWriter::new();
            tw.write_string(1, &tool.name);
            if let Some(desc) = &tool.description {
                tw.write_string(2, desc);
            }
            let schema = match &tool.parameters {
                Value::Object(map) => Value::Object(map.clone()),
                _ => serde_json::json!({ "type": "object", "properties": {} }),
            };
            let mut wrapped = Map::new();
            wrapped.insert("jsonSchema".into(), schema);
            tw.write_message(3, &proto::encode_struct(&wrapped));
            w.write_message(2, &tw.into_bytes());
        }
    }

    // field 4: model_config (InferenceModelConfig: 1 max_tokens, 2 temperature, 3 top_p, 4 stop_sequences)
    let mut cfg = ProtoWriter::new();
    if let Some(max_tokens) = request.generation.max_tokens {
        cfg.write_i32(1, max_tokens as i32);
    }
    if let Some(temp) = request.generation.temperature {
        cfg.write_f32(2, temp as f32);
    }
    if let Some(top_p) = request.generation.top_p {
        cfg.write_f32(3, top_p as f32);
    }
    if let Some(stops) = &request.generation.stop {
        for stop in stops {
            cfg.write_string(4, stop);
        }
    }
    let cfg_bytes = cfg.into_bytes();
    if !cfg_bytes.is_empty() {
        w.write_message(4, &cfg_bytes);
    }

    // Run-scoped fields 5 (model_id), 6 (invocation_id), 7 (requested_model), and
    // 8 (conversation_id) must NOT be set here: api2.cursor.sh rejects them on
    // `invoke_model.request` with `invalid_argument` because they are fixed by
    // `run_request` for the whole attempt (verified against live Grok Build 2.0.13).

    Ok(w.into_bytes())
}

fn encode_text_message(role: i32, text: &str) -> Vec<u8> {
    let mut w = ProtoWriter::new();
    w.write_enum(1, role);
    w.write_string(2, text);
    w.into_bytes()
}

fn encode_item_message<'a>(
    item: &'a AiItem,
    tool_names: &mut HashMap<&'a str, &'a str>,
) -> Result<Vec<u8>, PluginError> {
    let role = match item.role {
        Role::System | Role::Developer => ROLE_SYSTEM,
        Role::User => ROLE_USER,
        Role::Assistant => ROLE_ASSISTANT,
        Role::Tool => ROLE_TOOL,
    };

    if matches!(item.role, Role::System | Role::Developer) {
        return Ok(encode_text_message(
            role,
            &collect_plain_text(&item.content),
        ));
    }

    if item.role == Role::Tool {
        let call_id = item
            .tool_call_id
            .as_ref()
            .map(ToolCallId::as_str)
            .unwrap_or("");
        let mut tool_content = ProtoWriter::new();
        match &item.content {
            MessageContent::Blocks(blocks)
                if blocks
                    .iter()
                    .any(|b| matches!(b, ContentBlock::ToolResult { .. })) =>
            {
                for block in blocks {
                    if let ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                        ..
                    } = block
                    {
                        let part = encode_tool_result_part(
                            tool_use_id.as_str(),
                            tool_names,
                            content,
                            is_error.unwrap_or(false),
                        );
                        tool_content.write_message(1, &part);
                    }
                }
            }
            other => {
                let text = collect_plain_text(other);
                let part =
                    encode_tool_result_part(call_id, tool_names, &Value::String(text), false);
                tool_content.write_message(1, &part);
            }
        }
        let mut w = ProtoWriter::new();
        w.write_enum(1, role);
        w.write_message(6, &tool_content.into_bytes());
        return Ok(w.into_bytes());
    }

    let has_tool_calls = item
        .tool_calls
        .as_ref()
        .is_some_and(|calls| !calls.is_empty());
    if let MessageContent::Text(text) = &item.content
        && !has_tool_calls
    {
        return Ok(encode_text_message(role, text));
    }

    let mut content_parts = ProtoWriter::new();
    let mut has_content_parts = false;
    let mut tool_calls_encoded: Vec<Vec<u8>> = Vec::new();
    let mut tool_results_encoded: Vec<Vec<u8>> = Vec::new();
    let mut reasoning_encoded: Vec<Vec<u8>> = Vec::new();

    match &item.content {
        MessageContent::Text(text) => {
            if !text.is_empty() {
                content_parts.write_message(1, &encode_text_part(text));
                has_content_parts = true;
            }
        }
        MessageContent::Blocks(blocks) => {
            for block in blocks {
                match block {
                    ContentBlock::Text { text, .. } => {
                        content_parts.write_message(1, &encode_text_part(text));
                        has_content_parts = true;
                    }
                    ContentBlock::Image { source, .. } => {
                        if let Some(img_part) = encode_image_part(source) {
                            content_parts.write_message(1, &img_part);
                            has_content_parts = true;
                        }
                    }
                    ContentBlock::Thinking {
                        thinking,
                        signature,
                    } => {
                        reasoning_encoded.push(encode_reasoning_part(
                            thinking,
                            signature.as_deref(),
                            None,
                        ));
                    }
                    ContentBlock::RedactedThinking { data } => {
                        reasoning_encoded.push(encode_reasoning_part("", None, Some(data)));
                    }
                    ContentBlock::Reasoning {
                        summary, content, ..
                    } => {
                        let mut text = String::new();
                        for paragraph in summary.iter().chain(content).filter(|s| !s.is_empty()) {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(paragraph);
                        }
                        if !text.is_empty() {
                            reasoning_encoded.push(encode_reasoning_part(&text, None, None));
                        }
                    }
                    ContentBlock::ToolUse {
                        id, name, input, ..
                    } => {
                        tool_names.insert(id.as_str(), name);
                        tool_calls_encoded.push(encode_tool_call(id.as_str(), name, input));
                    }
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                        ..
                    } => {
                        tool_results_encoded.push(encode_tool_result_part(
                            tool_use_id.as_str(),
                            tool_names,
                            content,
                            is_error.unwrap_or(false),
                        ));
                    }
                    _ => {}
                }
            }
        }
    }
    if let Some(calls) = &item.tool_calls {
        for call in calls {
            let args: Value = if call.format.is_plain_text() {
                serde_json::json!({ "input": call.arguments })
            } else {
                serde_json::from_str(&call.arguments).unwrap_or_else(|_| Value::Object(Map::new()))
            };
            tool_names.insert(call.id.as_str(), &call.name);
            tool_calls_encoded.push(encode_tool_call(call.id.as_str(), &call.name, &args));
        }
    }

    let mut w = ProtoWriter::new();
    w.write_enum(1, role);
    if !tool_results_encoded.is_empty() && !has_content_parts {
        let mut tc = ProtoWriter::new();
        for tr in &tool_results_encoded {
            tc.write_message(1, tr);
        }
        w.write_message(6, &tc.into_bytes());
    } else if has_content_parts {
        w.write_message(3, &content_parts.into_bytes());
    }
    for call in &tool_calls_encoded {
        w.write_message(4, call);
    }
    for reasoning in &reasoning_encoded {
        w.write_message(7, reasoning);
    }
    Ok(w.into_bytes())
}

fn encode_text_part(text: &str) -> Vec<u8> {
    let mut inner = ProtoWriter::new();
    inner.write_string(1, text);
    let mut part = ProtoWriter::new();
    part.write_message(1, &inner.into_bytes());
    part.into_bytes()
}

fn encode_image_part(source: &MediaSource) -> Option<Vec<u8>> {
    let mut inner = ProtoWriter::new();
    match source {
        MediaSource::Base64 { media_type, data } => {
            inner.write_string(1, &format!("data:{media_type};base64,{data}"));
            inner.write_string(2, media_type);
        }
        MediaSource::Url(url) => {
            inner.write_string(1, url);
        }
        MediaSource::FileId { .. } => return None,
    }
    let mut part = ProtoWriter::new();
    part.write_message(2, &inner.into_bytes());
    part.into_bytes().into()
}

fn encode_tool_call(id: &str, name: &str, args: &Value) -> Vec<u8> {
    let mut inner = ProtoWriter::new();
    inner.write_string(1, id);
    inner.write_string(2, name);
    let obj = match args {
        Value::Object(map) => map.clone(),
        other => {
            let mut m = Map::new();
            m.insert("input".into(), other.clone());
            m
        }
    };
    inner.write_message(3, &proto::encode_struct(&obj));
    inner.into_bytes()
}

fn encode_tool_result_part(
    id: &str,
    tool_names: &HashMap<&str, &str>,
    result: &Value,
    is_error: bool,
) -> Vec<u8> {
    let name = tool_names.get(id).copied().unwrap_or_default();
    let mut inner = ProtoWriter::new();
    inner.write_string(1, id);
    inner.write_string(2, name);
    inner.write_message(3, &proto::encode_proto_value(result));
    inner.write_bool(4, is_error);
    inner.into_bytes()
}

fn encode_reasoning_part(text: &str, signature: Option<&str>, redacted: Option<&str>) -> Vec<u8> {
    let mut inner = ProtoWriter::new();
    inner.write_bool(1, redacted.is_some());
    inner.write_string(2, text);
    if let Some(sig) = signature {
        inner.write_string(3, sig);
    }
    if let Some(red) = redacted {
        inner.write_string(4, red);
    }
    inner.into_bytes()
}

fn collect_plain_text(content: &MessageContent) -> String {
    match content {
        MessageContent::Text(t) => t.as_str().to_owned(),
        MessageContent::Blocks(blocks) => {
            let mut out = String::new();
            for block in blocks {
                if let ContentBlock::Text { text, .. } = block {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(text);
                }
            }
            out
        }
    }
}

// ── Streaming decoder ─────────────────────────────────────────────────────────

struct ActiveTool {
    index: usize,
    id: String,
    name: String,
    arguments: String,
    completed: bool,
}

pub(crate) struct RunInferenceStream {
    response_id: String,
    model: String,
    started: bool,
    tools: Vec<ActiveTool>,
    tool_by_id: HashMap<String, usize>,
    finished: bool,
}

impl RunInferenceStream {
    pub(crate) fn new(invocation_id: &str, model: &str) -> Self {
        Self {
            response_id: format!("resp_{invocation_id}"),
            model: model.to_owned(),
            started: false,
            tools: Vec::new(),
            tool_by_id: HashMap::new(),
            finished: false,
        }
    }

    pub(crate) fn set_resolved_model(&mut self, model: String) {
        if !model.is_empty() {
            self.model = model;
        }
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.finished
    }

    fn ensure_started(
        &mut self,
        emit: &mut impl FnMut(AiStreamDelta) -> Result<(), PluginError>,
    ) -> Result<(), PluginError> {
        if !self.started {
            self.started = true;
            emit(AiStreamDelta::MessageStart {
                id: self.response_id.clone(),
                model: self.model.clone(),
            })?;
        }
        Ok(())
    }

    pub(crate) fn handle_response(
        &mut self,
        resp: InferenceStreamResponse,
        emit: &mut impl FnMut(AiStreamDelta) -> Result<(), PluginError>,
    ) -> Result<(), PluginError> {
        if let Some(id) = resp.response_id {
            self.response_id = id;
        }
        if let Some(model) = resp.response_model {
            self.model = model;
        }
        if let Some(err) = resp.error {
            self.finished = true;
            let kind = classify_error_code(&err.code);
            let msg = if err.message.is_empty() {
                err.code
            } else {
                err.message
            };
            emit(AiStreamDelta::StreamError {
                error: AiError::new(kind, msg),
            })?;
            return Ok(());
        }
        if let Some(text) = resp.text_delta
            && !text.is_empty()
        {
            self.ensure_started(emit)?;
            emit(AiStreamDelta::TextDelta(text))?;
        }
        if let Some(thinking) = resp.thinking {
            self.ensure_started(emit)?;
            if !thinking.text.is_empty() {
                emit(AiStreamDelta::ThinkingDelta(thinking.text))?;
            }
            if let Some(sig) = thinking.signature {
                emit(AiStreamDelta::ThinkingSignature(sig))?;
            }
            if let Some(redacted) = thinking.redacted_thinking {
                emit(AiStreamDelta::ItemDone {
                    index: 0,
                    item: AiItem {
                        role: Role::Assistant,
                        content: MessageContent::Blocks(vec![ContentBlock::RedactedThinking {
                            data: redacted,
                        }]),
                        tool_calls: None,
                        tool_call_id: None,
                        meta: None,
                    },
                })?;
            }
        }
        if let Some(tc) = resp.tool_call {
            self.ensure_started(emit)?;
            let idx = if let Some(&existing) = self.tool_by_id.get(&tc.tool_call_id) {
                existing
            } else {
                let id = if tc.tool_call_id.is_empty() {
                    format!("call_{}", self.tools.len())
                } else {
                    tc.tool_call_id.clone()
                };
                let index = self.tools.len();
                self.tools.push(ActiveTool {
                    index,
                    id: id.clone(),
                    name: tc.tool_name.clone(),
                    arguments: String::new(),
                    completed: false,
                });
                self.tool_by_id.insert(id.clone(), index);
                emit(AiStreamDelta::ToolCallStart {
                    index,
                    id,
                    name: tc.tool_name.clone(),
                    format: stravia_protocol_contract::protocol::ir::ToolArgumentsFormat::Json,
                })?;
                index
            };
            if tc.is_complete {
                if let Some(args) = tc.args_delta
                    && !args.is_empty()
                {
                    if self.tools[idx].arguments.is_empty() {
                        self.tools[idx].arguments.push_str(&args);
                        emit(AiStreamDelta::ToolCallDelta {
                            index: idx,
                            arguments: args,
                        })?;
                    } else if self.tools[idx].arguments != args {
                        // Cursor's final `is_complete=true` frame normally repeats the full
                        // JSON object; only append when it is an incremental trailing fragment.
                        if serde_json::from_str::<Value>(&args).is_ok() {
                            self.tools[idx].arguments = args;
                        } else {
                            self.tools[idx].arguments.push_str(&args);
                            emit(AiStreamDelta::ToolCallDelta {
                                index: idx,
                                arguments: args,
                            })?;
                        }
                    }
                }
                if !self.tools[idx].completed {
                    self.tools[idx].completed = true;
                    let tool = &self.tools[idx];
                    emit(AiStreamDelta::ToolCallComplete {
                        index: tool.index,
                        tool_call: ToolCall::json(
                            tool.id.clone(),
                            tool.name.clone(),
                            if tool.arguments.is_empty() {
                                "{}".into()
                            } else {
                                tool.arguments.clone()
                            },
                        ),
                    })?;
                }
            } else if let Some(delta) = tc.args_delta
                && !delta.is_empty()
            {
                self.tools[idx].arguments.push_str(&delta);
                emit(AiStreamDelta::ToolCallDelta {
                    index: idx,
                    arguments: delta,
                })?;
            }
        }
        if let Some(u) = resp.usage {
            self.ensure_started(emit)?;
            let total = u.input_tokens.saturating_add(u.output_tokens);
            emit(AiStreamDelta::Usage(Usage {
                prompt_tokens: u.input_tokens,
                completion_tokens: u.output_tokens,
                total_tokens: total,
                required_components_known: true,
                cache_read_tokens: u.cache_read_tokens,
                reasoning_tokens: u.reasoning_tokens,
                cache_creation_tokens: u.cache_write_tokens,
                server_tool_use: None,
            }))?;
        }
        Ok(())
    }

    pub(crate) fn handle_end(
        &mut self,
        error: Option<proto::RunInferenceError>,
        emit: &mut impl FnMut(AiStreamDelta) -> Result<(), PluginError>,
    ) -> Result<(), PluginError> {
        if let Some(err) = error
            && (!err.message.is_empty() || !err.code.is_empty() || err.details.is_some())
        {
            self.finished = true;
            let error_name = err
                .details
                .as_ref()
                .and_then(|d| d.error_code)
                .and_then(proto::error_details_enum_name);
            let (kind, status_code) =
                classify_cursor_error(&err.code, error_name, err.details.as_ref());
            let fallback_msg = if err.message.is_empty() {
                err.code.as_str()
            } else {
                err.message.as_str()
            };
            let msg = format_cursor_error_message(fallback_msg, err.details.as_ref());
            let mut ai_err = AiError::new(kind, msg);
            if let Some(status) = status_code {
                ai_err = ai_err.with_status(status);
            }
            emit(AiStreamDelta::StreamError { error: ai_err })?;
            return Ok(());
        }
        self.emit_completion(emit)
    }

    pub(crate) fn finish(
        &mut self,
        emit: &mut impl FnMut(AiStreamDelta) -> Result<(), PluginError>,
    ) -> Result<(), PluginError> {
        if self.finished {
            return Ok(());
        }
        if !self.started {
            return Err(common::plugin_error(
                ErrorKind::InvalidResponse,
                "Cursor RunInference stream ended without any model output",
            ));
        }
        self.emit_completion(emit)
    }

    fn emit_completion(
        &mut self,
        emit: &mut impl FnMut(AiStreamDelta) -> Result<(), PluginError>,
    ) -> Result<(), PluginError> {
        self.ensure_started(emit)?;
        for tool in &mut self.tools {
            if !tool.completed {
                tool.completed = true;
                emit(AiStreamDelta::ToolCallComplete {
                    index: tool.index,
                    tool_call: ToolCall::json(
                        tool.id.clone(),
                        tool.name.clone(),
                        if tool.arguments.is_empty() {
                            "{}".into()
                        } else {
                            tool.arguments.clone()
                        },
                    ),
                })?;
            }
        }
        let reason = if self.tools.is_empty() {
            "stop".into()
        } else {
            "tool_calls".into()
        };
        emit(AiStreamDelta::Done {
            stop_reason: reason,
        })?;
        self.finished = true;
        Ok(())
    }
}

fn classify_error_code(code: &str) -> AiErrorKind {
    match code.to_ascii_lowercase().as_str() {
        "unauthenticated" | "permission_denied" => AiErrorKind::AuthorizationError,
        "resource_exhausted" | "rate_limited" => AiErrorKind::RateLimitError,
        "invalid_argument" | "failed_precondition" => AiErrorKind::InvalidRequest,
        "unavailable" => AiErrorKind::ServiceUnavailable,
        "internal" => AiErrorKind::ServerError,
        _ => AiErrorKind::StreamMidError,
    }
}

fn is_free_tier_model_gating(
    error_name: Option<&str>,
    details: Option<&CursorErrorDetails>,
) -> bool {
    let title = details
        .and_then(|d| d.title.as_deref())
        .unwrap_or("")
        .to_ascii_lowercase();
    let detail = details
        .and_then(|d| d.detail.as_deref())
        .unwrap_or("")
        .to_ascii_lowercase();
    let matches_text = title.contains("unavailable on free")
        || detail.contains("free includes")
        || (detail.contains("fixed settings") && detail.contains("included model"));
    if matches_text {
        return true;
    }
    matches!(error_name, Some("ERROR_RATE_LIMITED_CHANGEABLE"))
        && (title.contains("free") || detail.contains("free"))
}

fn classify_cursor_error(
    connect_code: &str,
    error_name: Option<&str>,
    details: Option<&CursorErrorDetails>,
) -> (AiErrorKind, Option<u16>) {
    let status = details.and_then(|d| d.provider_status_code);
    if let Some(code) = status {
        let kind = match code {
            400 | 422 => AiErrorKind::InvalidRequest,
            401 => AiErrorKind::AuthenticationError,
            403 => AiErrorKind::AuthorizationError,
            429 => AiErrorKind::RateLimitError,
            408 | 504 => AiErrorKind::Timeout,
            500 => AiErrorKind::ServerError,
            501..=599 => AiErrorKind::ServiceUnavailable,
            _ => classify_error_code(connect_code),
        };
        return (kind, Some(code));
    }

    if is_free_tier_model_gating(error_name, details) {
        return (AiErrorKind::AuthorizationError, None);
    }

    let title_lower = details
        .and_then(|d| d.title.as_deref())
        .unwrap_or("")
        .to_ascii_lowercase();
    let detail_lower = details
        .and_then(|d| d.detail.as_deref())
        .unwrap_or("")
        .to_ascii_lowercase();
    if title_lower.contains("high load") || detail_lower.contains("high demand") {
        return (AiErrorKind::ServiceUnavailable, None);
    }

    if let Some(name) = error_name {
        let kind = match name {
            "ERROR_BAD_API_KEY"
            | "ERROR_NOT_LOGGED_IN"
            | "ERROR_INVALID_AUTH_ID"
            | "ERROR_AUTH_TOKEN_NOT_FOUND"
            | "ERROR_AUTH_TOKEN_EXPIRED" => AiErrorKind::AuthenticationError,
            "ERROR_NOT_HIGH_ENOUGH_PERMISSIONS"
            | "ERROR_PRO_USER_ONLY"
            | "ERROR_MODEL_BLOCKED"
            | "ERROR_MODEL_NO_LONGER_SUPPORTED" => AiErrorKind::AuthorizationError,
            "ERROR_BAD_MODEL_NAME" | "ERROR_BAD_REQUEST" | "ERROR_MAX_MODE_REQUIRED" => {
                AiErrorKind::InvalidRequest
            }
            "ERROR_FREE_USER_USAGE_LIMIT" | "ERROR_PRO_USER_USAGE_LIMIT" => {
                AiErrorKind::QuotaExceeded
            }
            "ERROR_FREE_USER_RATE_LIMIT_EXCEEDED"
            | "ERROR_PRO_USER_RATE_LIMIT_EXCEEDED"
            | "ERROR_RATE_LIMITED"
            | "ERROR_RATE_LIMITED_CHANGEABLE" => AiErrorKind::RateLimitError,
            "ERROR_TIMEOUT" => AiErrorKind::Timeout,
            "ERROR_PROVIDER_ERROR" | "ERROR_INTERNAL" => AiErrorKind::ServerError,
            _ => classify_error_code(connect_code),
        };
        return (kind, None);
    }

    (classify_error_code(connect_code), None)
}

fn format_cursor_error_message(fallback: &str, details: Option<&CursorErrorDetails>) -> String {
    let base = match (
        details.and_then(|d| d.title.as_deref()),
        details.and_then(|d| d.detail.as_deref()),
    ) {
        (Some(title), Some(detail)) => format!("{title}: {detail}"),
        (Some(title), None) => title.to_owned(),
        (None, Some(detail)) => detail.to_owned(),
        (None, None) => fallback.to_owned(),
    };
    if let Some(code) = details.and_then(|d| d.provider_status_code) {
        format!("{base} (provider status {code})")
    } else {
        base
    }
}

#[derive(Debug)]
pub(crate) struct EndStreamError {
    pub(crate) error: PluginError,
    pub(crate) free_tier_gating: bool,
}

fn extract_json_error_details(err: &Value) -> (Option<String>, Option<CursorErrorDetails>) {
    let Some(items) = err.get("details").and_then(Value::as_array) else {
        return (None, None);
    };
    for item in items {
        let is_error_details = item
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| t.ends_with("ErrorDetails"));
        if !is_error_details {
            continue;
        }
        if let Some(debug) = item.get("debug").filter(|v| v.is_object()) {
            let error_name = debug
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let inner = debug.get("details");
            let title = inner
                .and_then(|d| d.get("title"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let detail = inner
                .and_then(|d| d.get("detail"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let is_retryable = inner
                .and_then(|d| d.get("isRetryable"))
                .and_then(Value::as_bool);
            let provider_status_code = inner
                .and_then(|d| d.get("additionalInfo"))
                .and_then(|m| m.get("providerStatusCode"))
                .and_then(Value::as_str)
                .and_then(|s| s.trim().parse().ok());
            return (
                error_name,
                Some(CursorErrorDetails {
                    error_code: None,
                    title,
                    detail,
                    is_retryable,
                    provider_status_code,
                }),
            );
        }
        if let Some(b64) = item.get("value").and_then(Value::as_str)
            && let Ok(raw) = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(b64))
            && let Ok(parsed) = proto::decode_error_details(&raw)
        {
            let error_name = parsed
                .error_code
                .and_then(proto::error_details_enum_name)
                .map(str::to_owned);
            return (error_name, Some(parsed));
        }
    }
    (None, None)
}

pub(crate) fn check_end_stream_error(payload: &[u8]) -> Result<(), EndStreamError> {
    if payload.is_empty() {
        return Ok(());
    }
    let Ok(val) = serde_json::from_slice::<Value>(payload) else {
        return Ok(());
    };
    if let Some(err) = val.get("error").filter(|v| !v.is_null()) {
        let code = err.get("code").and_then(Value::as_str).unwrap_or("unknown");
        let message = err.get("message").and_then(Value::as_str).unwrap_or(code);
        let (error_name, details) = extract_json_error_details(err);
        let free_tier_gating = is_free_tier_model_gating(error_name.as_deref(), details.as_ref());
        let (ai_kind, status_code) =
            classify_cursor_error(code, error_name.as_deref(), details.as_ref());
        let kind = match code {
            "unauthenticated" => ErrorKind::Auth,
            "invalid_argument" | "failed_precondition" => ErrorKind::Invalid,
            _ if matches!(ai_kind, AiErrorKind::AuthenticationError) => ErrorKind::Auth,
            _ => ErrorKind::upstream(Some(ai_kind), None),
        };
        let detail_msg = format_cursor_error_message(message, details.as_ref());
        return Err(EndStreamError {
            error: PluginError {
                kind,
                message: format!("Cursor ConnectRPC error ({code}): {detail_msg}"),
                upstream_status: status_code,
            },
            free_tier_gating,
        });
    }
    Ok(())
}

fn http_status_error(endpoint: &str, status: u16, body: &[u8]) -> PluginError {
    let text = String::from_utf8_lossy(body);
    let parsed_json = serde_json::from_slice::<Value>(body).ok();
    let connect_code = parsed_json
        .as_ref()
        .and_then(|v| v.get("code").or_else(|| v.get("error")?.get("code")))
        .and_then(Value::as_str);
    let kind = match connect_code {
        Some("unauthenticated" | "permission_denied") => ErrorKind::Auth,
        Some("resource_exhausted") => ErrorKind::upstream(Some(AiErrorKind::RateLimitError), None),
        Some("invalid_argument" | "failed_precondition" | "out_of_range") => {
            ErrorKind::upstream(Some(AiErrorKind::InvalidRequest), None)
        }
        Some(code) => ErrorKind::upstream(Some(classify_error_code(code)), None),
        None => match status {
            400 => ErrorKind::upstream(Some(AiErrorKind::InvalidRequest), None),
            401 | 403 => ErrorKind::Auth,
            429 => ErrorKind::upstream(Some(AiErrorKind::RateLimitError), None),
            _ => ErrorKind::upstream(None, None),
        },
    };
    let message = if parsed_json.is_some() {
        text.trim().to_owned()
    } else {
        format!("Cursor {endpoint} failed with status {status}: {text}")
    };
    PluginError {
        kind,
        message,
        upstream_status: Some(status),
    }
}

#[cfg(test)]
mod trajectory_tests {
    use super::*;
    use std::collections::BTreeMap;

    fn snapshot(metadata: BTreeMap<String, Value>) -> ProviderSnapshot {
        ProviderSnapshot {
            provider_id: "grok".into(),
            channel: "default".into(),
            base_url: "https://api2.cursor.sh".into(),
            protocol: "cursor/connect/v1".into(),
            options: Default::default(),
            credentials: Default::default(),
            model: Some("grok-code".into()),
            model_metadata: None,
            client_headers: Vec::new(),
            operation_metadata: metadata,
        }
    }

    #[test]
    fn run_conversation_rotates_on_execution_session_id_and_falls_back_for_legacy_host() {
        let conv = "00000000-0000-7000-8000-000000000061";
        let conv_uuid = uuid::Uuid::parse_str(conv).unwrap();
        let legacy = run_conversation(&snapshot(BTreeMap::from([
            ("client_conversation_id".into(), Value::String(conv.into())),
            ("transport_affinity".into(), Value::String("trans-a".into())),
            (
                "forked_from_thread_transport_affinity".into(),
                Value::String("trans-parent".into()),
            ),
        ])));
        // 首次 A (epoch == 0) 且同时携带 execution_session_id：字节级维持原 UUIDv5 与 fork_source。
        let seed_epoch0 = "0195c8a0-0000-4000-8000-000000000060";
        let first_a = run_conversation(&snapshot(BTreeMap::from([
            ("client_conversation_id".into(), Value::String(conv.into())),
            ("trajectory_epoch".into(), Value::from(0)),
            (
                "execution_session_id".into(),
                Value::String(seed_epoch0.into()),
            ),
            ("transport_affinity".into(), Value::String("trans-a".into())),
            (
                "forked_from_thread_transport_affinity".into(),
                Value::String("trans-parent".into()),
            ),
        ])));
        assert_eq!(first_a.id, legacy.id);
        let wire = |conversation: &proto::RunConversation| {
            proto::encode_run_request(conversation, "grok-4.6", false, &[], &[])
        };
        assert_eq!(wire(&first_a), wire(&legacy));
        let seed_epoch1 = uuid::Uuid::new_v4().to_string();
        let switched = run_conversation(&snapshot(BTreeMap::from([
            ("client_conversation_id".into(), Value::from(conv)),
            ("transport_affinity".into(), Value::from("trans-a")),
            (
                "forked_from_thread_transport_affinity".into(),
                Value::from("trans-parent"),
            ),
            ("trajectory_epoch".into(), Value::from(1)),
            (
                "execution_session_id".into(),
                Value::from(seed_epoch1.clone()),
            ),
        ])));
        let rotated = uuid::Uuid::new_v5(&conv_uuid, seed_epoch1.as_bytes());
        assert_eq!(
            switched.id,
            uuid::Uuid::new_v5(&rotated, b"trans-a").to_string()
        );
        assert_ne!(switched.id, first_a.id);
        assert_eq!(switched.fork_source, None);
        assert_eq!(
            first_a.id,
            uuid::Uuid::new_v5(&conv_uuid, b"trans-a").to_string()
        );
        assert_eq!(
            first_a.fork_source,
            Some(uuid::Uuid::new_v5(&conv_uuid, b"trans-parent").to_string())
        );
        assert_eq!(
            uuid::Uuid::parse_str(&first_a.id)
                .unwrap()
                .get_version_num(),
            5
        );

        // A -> B -> A 切回 (epoch == 2)：轮换 root 并保持 UUIDv5，且跨世代置 fork_source = None（防幽灵 UUID）。
        let seed_epoch2 = "0195c8a0-0000-4000-8000-000000000062";
        let return_a = run_conversation(&snapshot(BTreeMap::from([
            ("client_conversation_id".into(), Value::String(conv.into())),
            ("trajectory_epoch".into(), Value::from(2)),
            (
                "execution_session_id".into(),
                Value::String(seed_epoch2.into()),
            ),
            (
                "transport_affinity".into(),
                Value::String("trans-a-epoch-2".into()),
            ),
            (
                "forked_from_thread_transport_affinity".into(),
                Value::String("trans-parent".into()),
            ),
        ])));
        let expected_root2 = uuid::Uuid::new_v5(&conv_uuid, seed_epoch2.as_bytes());
        assert_eq!(
            return_a.id,
            uuid::Uuid::new_v5(&expected_root2, b"trans-a-epoch-2").to_string()
        );
        assert_ne!(return_a.id, first_a.id);
        assert_ne!(return_a.id, seed_epoch2);
        assert_eq!(return_a.fork_source, None);
        assert_eq!(
            uuid::Uuid::parse_str(&return_a.id)
                .unwrap()
                .get_version_num(),
            5
        );

        // 兜底无 transport_affinity 时：epoch == 0 维持原 conv，epoch == 2 经 Uuid::new_v5 轮换，绝不直出裸 UUIDv4。
        let no_transport_0 = run_conversation(&snapshot(BTreeMap::from([
            ("client_conversation_id".into(), Value::String(conv.into())),
            ("trajectory_epoch".into(), Value::from(0)),
            (
                "execution_session_id".into(),
                Value::String(seed_epoch0.into()),
            ),
        ])));
        let no_transport_2 = run_conversation(&snapshot(BTreeMap::from([
            ("client_conversation_id".into(), Value::String(conv.into())),
            ("trajectory_epoch".into(), Value::from(2)),
            (
                "execution_session_id".into(),
                Value::String(seed_epoch2.into()),
            ),
        ])));
        assert_eq!(no_transport_0.id, conv);
        assert_eq!(no_transport_2.id, expected_root2.to_string());
        assert_ne!(no_transport_2.id, seed_epoch2);
        assert_eq!(
            uuid::Uuid::parse_str(&no_transport_2.id)
                .unwrap()
                .get_version_num(),
            5
        );
    }
}

#[cfg(test)]
mod plain_text_and_meta_tests {
    use super::*;
    use stravia_protocol_contract::protocol::ir::AiItemMetadata;

    #[test]
    fn parallel_and_sequential_reads_keep_call_ids_names_and_thinking() {
        fn fields(bytes: &[u8], tag: u32) -> Vec<&[u8]> {
            let mut reader = proto::ProtoReader::new(bytes);
            let mut out = Vec::new();
            while let Some((number, value)) = reader.next_field().unwrap() {
                if number == tag {
                    out.push(value.as_bytes().unwrap());
                }
            }
            out
        }
        let captures: Vec<Value> =
            serde_json::from_str(include_str!("../tests/fixtures/grok-tools.json")).unwrap();
        let mut request = AiRequest::new("grok-4.6", vec![]);
        let batches = [vec![], vec!["call-1", "call-2"], vec!["call-3"]];
        assert_eq!(captures.len(), batches.len());
        for (batch, sample) in batches.into_iter().zip(&captures) {
            if !batch.is_empty() {
                request.items.push(AiItem::reasoning(
                    vec![],
                    vec!["thinking-tools".into()],
                    None,
                ));
            }
            for &id in &batch {
                request
                    .items
                    .push(AiItem::function_call(ToolCall::json(id, "Read", "{}")));
            }
            for id in batch {
                request
                    .items
                    .push(AiItem::function_call_output(id, Value::from("readback")));
            }
            let bytes = encode_inference_stream_request(&request).unwrap();
            let mut calls = Vec::new();
            let mut results = Vec::new();
            let mut thinking = 0;
            for message in fields(&bytes, 1) {
                for call in fields(message, 4) {
                    calls.push(std::str::from_utf8(fields(call, 1)[0]).unwrap());
                }
                for result in fields(message, 6)
                    .into_iter()
                    .flat_map(|part| fields(part, 1))
                {
                    results.push(std::str::from_utf8(fields(result, 1)[0]).unwrap());
                    assert_eq!(fields(result, 2), [b"Read"]);
                }
                thinking += fields(message, 7).len();
            }
            assert_eq!(serde_json::json!(calls), sample["tool_calls"]);
            assert_eq!(serde_json::json!(results), sample["tool_results"]);
            assert_eq!(thinking, sample["thinking_parts"]);
        }
    }

    #[test]
    fn grok_egress_wraps_plain_text_tool_calls_and_never_leaks_private_meta() {
        let mut item = AiItem::function_call(ToolCall::plain_text(
            "call_grok_1",
            "exec",
            "node \"\\${p}view.cjs\" --tok <!--sr:synthetic-->",
        ));
        let mut meta = AiItemMetadata::default();
        meta.insert_extension("__stravia_verified_history_replay", serde_json::json!(true))
            .unwrap();
        meta.insert_extension(
            "__stravia_thinking_source",
            serde_json::json!({"protocol": "open_responses"}),
        )
        .unwrap();
        meta.insert_extension(
            "__open_responses_item_fields",
            serde_json::json!({"note": "private"}),
        )
        .unwrap();
        item.meta = Some(Box::new(meta));

        let bytes = encode_item_message(&item, &mut HashMap::new()).expect("encode grok item");
        let lossy = String::from_utf8_lossy(&bytes);
        assert!(lossy.contains("view.cjs"), "PlainText input preserved");
        assert!(
            !lossy.contains("__stravia_") && !lossy.contains("__open_responses_"),
            "I3-NoPrivateMetaLeak violated in Grok protobuf egress"
        );
    }
}
