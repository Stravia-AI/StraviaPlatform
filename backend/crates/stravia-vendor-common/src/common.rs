//! Thin guest-side request/response/stream/error/URL helpers delegating codec
//! and classification logic to host WIT imports (`stravia:codec@1.0.0` and
//! `stravia:platform@2.0.0`).
//!
//! Standard streaming and unary inference forward host-decoded canonical JSON
//! bytes opaquely via `emit_raw_delta` / `push_raw_deltas` / `emit_raw_completed`
//! / `OperationOutput::InferRaw` so installed plugins never deserialize unknown
//! future `AiStreamDelta` or `AiResponse` variants they do not inspect.

use std::collections::BTreeSet;
use std::time::Duration;

use serde_json::Value;
use stravia_protocol_contract::protocol::ids::{Protocol, ProtocolEndpoint};
use stravia_protocol_contract::protocol::ir::{
    AiError, AiErrorKind, AiItem, AiRequest, AiResponse, AiStreamDelta, NativeCompactionResponse,
};
use stravia_vendor_sdk::codec::{
    DecodedDelta, EncodedRequest, ResponseAccumulator, StreamDecoder,
    decode_response as host_decode_response, decode_response_raw as host_decode_response_raw,
    encode_request as host_encode_request, open_accumulator, open_stream_decoder,
    parse_responses_compaction_stream as host_parse_compaction, resolve_protocol,
};
use stravia_vendor_sdk::net::{Fields, WebSocket};
use stravia_vendor_sdk::{
    ErrorKind, GuestHost, HttpResponse, OperationOutput, PluginError, ProviderSnapshot,
    read_http_body,
};

use crate::ensure_native_platform;

const MAX_ERROR_BODY: usize = 256 * 1024;
const MAX_UNARY_BODY: usize = 32 * 1024 * 1024;

enum DecodedInference {
    Raw(Vec<u8>),
    Typed(Box<AiResponse>),
}

impl DecodedInference {
    fn into_output(self) -> OperationOutput {
        match self {
            Self::Raw(bytes) => OperationOutput::InferRaw(bytes),
            Self::Typed(response) => OperationOutput::Infer(response),
        }
    }

    fn into_ai_response(self) -> Result<AiResponse, PluginError> {
        match self {
            Self::Typed(response) => Ok(*response),
            Self::Raw(bytes) => serde_json::from_slice(&bytes).map_err(|err| {
                model_error(
                    AiErrorKind::ServerError,
                    format!("invalid host decoded AiResponse JSON: {err}"),
                )
            }),
        }
    }
}

pub fn plugin_error(kind: ErrorKind, message: impl Into<String>) -> PluginError {
    PluginError {
        kind,
        message: message.into(),
        upstream_status: None,
    }
}

pub fn model_error(kind: AiErrorKind, message: impl Into<String>) -> PluginError {
    model_error_with_facts(kind, None, None, message)
}

pub fn unsupported(operation: &str, vendor_id: &str, channel: &str) -> PluginError {
    plugin_error(
        ErrorKind::Unsupported,
        format!("{vendor_id}:{channel} does not support {operation}"),
    )
}

pub fn endpoint(protocol: &str) -> Result<ProtocolEndpoint, PluginError> {
    ensure_native_platform();
    let info = resolve_protocol(protocol).ok_or_else(|| {
        plugin_error(
            ErrorKind::Unsupported,
            format!("unsupported protocol endpoint `{protocol}`"),
        )
    })?;
    ProtocolEndpoint::from_identifier(&info.protocol).ok_or_else(|| {
        plugin_error(
            ErrorKind::Unsupported,
            format!("unrecognized protocol endpoint `{}`", info.protocol),
        )
    })
}

pub fn encode_inference_request(
    protocol: &str,
    request: AiRequest,
) -> Result<EncodedRequest, PluginError> {
    ensure_native_platform();
    host_encode_request(protocol, &request).map_err(|err| err.into_request_plugin_error())
}

pub fn apply_anthropic_egress_metadata(provider: &ProviderSnapshot, request: &mut AiRequest) {
    ensure_native_platform();
    let _ = stravia_vendor_sdk::platform::apply_anthropic_egress_metadata(provider, request);
}

pub fn header_pairs(headers: &[(String, String)]) -> Fields {
    let mut fields = Fields::new();
    for (name, value) in headers {
        fields.append(name.as_str(), value.as_bytes());
    }
    fields
}

pub fn session_affinity(provider: &ProviderSnapshot) -> Option<&str> {
    provider
        .operation_metadata
        .get("session_affinity")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

/// 读取宿主注入的轨迹世代号（未切换为 `0`，每次生效连接切换或切回单调递增）。
/// 缺省或非法非负整数（含负数、浮点、字符串）时保守返回 `0` 以兼容旧宿主。
pub fn trajectory_epoch(provider: &ProviderSnapshot) -> u64 {
    provider
        .operation_metadata
        .get("trajectory_epoch")
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// 读取宿主派生的规范小写 UUID 执行会话轮换种子（含 `trajectory_epoch` 隔离）。
/// 仅用于 `trajectory_epoch >= 1` 轮换种子或主亲和键缺省回退，插件必须经自身原生编码器映射，
/// 绝不绕过原生格式；旧宿主未注入或字段非法时返回 `None`。
pub fn execution_session_id(provider: &ProviderSnapshot) -> Option<&str> {
    let raw = provider
        .operation_metadata
        .get("execution_session_id")
        .and_then(Value::as_str)?;
    is_canonical_lowercase_uuid(raw).then_some(raw)
}

fn is_canonical_lowercase_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(idx, &b)| match idx {
        8 | 13 | 18 | 23 => b == b'-',
        _ => matches!(b, b'0'..=b'9' | b'a'..=b'f'),
    })
}

/// 宿主标识本轮是否发生了跨供应商或跨账号/跨 OAuth 生效连接切换。
pub fn model_turn_provider_changed(provider: &ProviderSnapshot) -> bool {
    provider
        .operation_metadata
        .get("model_turn_provider_changed")
        .and_then(Value::as_bool)
        == Some(true)
}

pub fn endpoint_url(base_url: &str, path: &str) -> Result<String, PluginError> {
    ensure_native_platform();
    stravia_vendor_sdk::platform::endpoint_url(base_url, path)
}

pub fn model_discovery_url(base_url: &str) -> Result<String, PluginError> {
    ensure_native_platform();
    stravia_vendor_sdk::platform::model_discovery_url(base_url)
}

pub fn decode_inference(
    host: &GuestHost,
    protocol: &str,
    response: HttpResponse,
) -> Result<OperationOutput, PluginError> {
    decode_inference_with_error_classifier(
        host,
        protocol,
        response,
        HttpResponseMode::HeaderDetected,
        no_http_stream_error,
    )
}

pub fn decode_inference_with_options(
    host: &GuestHost,
    protocol: &str,
    response: HttpResponse,
    options: Option<&Value>,
) -> Result<OperationOutput, PluginError> {
    decode_inference_with_error_policy(
        host,
        protocol,
        response,
        HttpResponseMode::HeaderDetected,
        no_http_stream_error,
        false,
        ResponseToolHooks::default(),
        options,
    )
    .map(DecodedInference::into_output)
}

pub fn decode_inference_with_error_classifier(
    host: &GuestHost,
    protocol: &str,
    response: HttpResponse,
    mode: HttpResponseMode,
    classify_error: fn(&Value, bool) -> Option<PluginError>,
) -> Result<OperationOutput, PluginError> {
    decode_inference_with_error_policy(
        host,
        protocol,
        response,
        mode,
        classify_error,
        false,
        ResponseToolHooks::default(),
        None,
    )
    .map(DecodedInference::into_output)
}

pub fn decode_inference_preserving_upstream_errors(
    host: &GuestHost,
    protocol: &str,
    response: HttpResponse,
    mode: HttpResponseMode,
    classify_error: fn(&Value, bool) -> Option<PluginError>,
) -> Result<OperationOutput, PluginError> {
    decode_inference_with_error_policy(
        host,
        protocol,
        response,
        mode,
        classify_error,
        true,
        ResponseToolHooks::default(),
        None,
    )
    .map(DecodedInference::into_output)
}

/// preserve 模式不采用分类器结果替换上游错误体，只把它携带的上游事实并入
/// 终止错误：HTTP 状态仅在缺失时补齐，插件给出的重置延迟优先于通用 `Retry-After`。
fn merge_upstream_facts(mut error: PluginError, classified: Option<PluginError>) -> PluginError {
    if let Some(classified) = classified
        && let (ErrorKind::Upstream(original), ErrorKind::Upstream(refined)) =
            (&mut error.kind, classified.kind)
    {
        error.upstream_status = error.upstream_status.or(classified.upstream_status);
        original.retry_after_milliseconds = refined
            .retry_after_milliseconds
            .or(original.retry_after_milliseconds);
    }
    error
}

pub fn decode_compaction_preserving_upstream_errors(
    host: &GuestHost,
    response: HttpResponse,
) -> Result<NativeCompactionResponse, PluginError> {
    preserve_compaction_upstream_errors(host, response, no_http_stream_error, |response| {
        decode_compaction(host, response)
    })
}

pub fn preserve_compaction_upstream_errors(
    host: &GuestHost,
    response: HttpResponse,
    classify_error: fn(&Value, bool) -> Option<PluginError>,
    decode: impl FnOnce(HttpResponse) -> Result<NativeCompactionResponse, PluginError>,
) -> Result<NativeCompactionResponse, PluginError> {
    let status = response.status()?;
    if (200..300).contains(&status) {
        return decode(response);
    }
    let headers = response.headers()?;
    let body = read_http_body(&response, MAX_ERROR_BODY)?;
    let mut failure = upstream_error(status, &headers, &body);
    if let Ok(raw) = serde_json::from_slice::<Value>(&body) {
        failure = merge_upstream_facts(failure, classify_error(&raw, false));
        let error = AiError::new(
            AiError::kind_from_status(status, Some(&raw)),
            failure.message.clone(),
        )
        .with_status(status)
        .with_raw(raw);
        host.emit_delta(&AiStreamDelta::StreamError { error })?;
    }
    Err(failure)
}

pub fn decode_compaction(
    host: &GuestHost,
    response: HttpResponse,
) -> Result<NativeCompactionResponse, PluginError> {
    ensure_native_platform();
    let status = response.status()?;
    let headers = response.headers()?;
    if !(200..300).contains(&status) {
        let body = read_http_body(&response, MAX_ERROR_BODY)?;
        return Err(upstream_error(status, &headers, &body));
    }
    let body = read_http_body(&response, MAX_UNARY_BODY)?;
    host_parse_compaction(&body).map_err(|error| {
        // 协议分类只在 PluginError 上无损；不能先降为 Unknown StreamError。
        if error.is_protocol_violation() {
            return error.into_response_plugin_error();
        }
        if let Some(upstream) = error.as_upstream_ai_error() {
            return match host.emit_delta(&AiStreamDelta::StreamError { error: upstream }) {
                Ok(()) => model_error(AiErrorKind::ServerError, error.message),
                Err(error) => error,
            };
        }
        model_error(
            AiErrorKind::ServerError,
            format!("invalid Responses compaction stream: {}", error.message),
        )
    })
}

pub fn decode_ai_response(
    host: &GuestHost,
    protocol: &str,
    response: HttpResponse,
) -> Result<AiResponse, PluginError> {
    decode_ai_response_with_error_classifier(
        host,
        protocol,
        response,
        HttpResponseMode::HeaderDetected,
        no_http_stream_error,
    )
}

pub fn decode_ai_response_with_options(
    host: &GuestHost,
    protocol: &str,
    response: HttpResponse,
    options: Option<&Value>,
) -> Result<AiResponse, PluginError> {
    decode_inference_with_error_policy(
        host,
        protocol,
        response,
        HttpResponseMode::HeaderDetected,
        no_http_stream_error,
        false,
        ResponseToolHooks::default(),
        options,
    )?
    .into_ai_response()
}

/// 上游端点的响应分帧契约；未显式约定流式响应时保留响应头检测。
#[derive(Clone, Copy)]
pub enum HttpResponseMode {
    HeaderDetected,
    Streaming,
}

type ToolCallback<'a> = &'a mut dyn FnMut(&str) -> Result<(), PluginError>;
type EventObserver<'a> = &'a mut dyn FnMut(&Value) -> Result<(), PluginError>;

#[derive(Default)]
struct ResponseToolHooks<'a> {
    rename_tool: Option<fn(&str) -> Option<String>>,
    callback: Option<ToolCallback<'a>>,
}

pub fn decode_ai_response_with_error_classifier(
    host: &GuestHost,
    protocol: &str,
    response: HttpResponse,
    mode: HttpResponseMode,
    classify_error: fn(&Value, bool) -> Option<PluginError>,
) -> Result<AiResponse, PluginError> {
    decode_inference_with_error_policy(
        host,
        protocol,
        response,
        mode,
        classify_error,
        false,
        ResponseToolHooks::default(),
        None,
    )?
    .into_ai_response()
}

pub fn decode_ai_response_renaming_tools(
    host: &GuestHost,
    protocol: &str,
    response: HttpResponse,
    classify_error: fn(&Value, bool) -> Option<PluginError>,
    rename_tool: fn(&str) -> Option<String>,
) -> Result<AiResponse, PluginError> {
    decode_inference_with_error_policy(
        host,
        protocol,
        response,
        HttpResponseMode::HeaderDetected,
        classify_error,
        false,
        ResponseToolHooks {
            rename_tool: Some(rename_tool),
            callback: None,
        },
        None,
    )?
    .into_ai_response()
}

pub fn decode_ai_response_renaming_tools_with_callback(
    host: &GuestHost,
    protocol: &str,
    response: HttpResponse,
    classify_error: fn(&Value, bool) -> Option<PluginError>,
    rename_tool: fn(&str) -> Option<String>,
    callback: &mut dyn FnMut(&str) -> Result<(), PluginError>,
) -> Result<AiResponse, PluginError> {
    decode_inference_with_error_policy(
        host,
        protocol,
        response,
        HttpResponseMode::HeaderDetected,
        classify_error,
        false,
        ResponseToolHooks {
            rename_tool: Some(rename_tool),
            callback: Some(callback),
        },
        None,
    )?
    .into_ai_response()
}

fn rename_tool_name(name: &mut String, rename: fn(&str) -> Option<String>) {
    if let Some(renamed) = rename(name) {
        *name = renamed;
    }
}

fn rename_item_tools(item: &mut AiItem, rename: fn(&str) -> Option<String>) {
    for call in item.tool_calls.iter_mut().flatten() {
        rename_tool_name(&mut call.name, rename);
    }
}

fn rename_delta_tools(delta: &mut AiStreamDelta, rename: fn(&str) -> Option<String>) {
    match delta {
        AiStreamDelta::ToolCallStart { name, .. } => rename_tool_name(name, rename),
        AiStreamDelta::ToolCallComplete { tool_call, .. } => {
            rename_tool_name(&mut tool_call.name, rename);
        }
        AiStreamDelta::ItemDone { item, .. } => rename_item_tools(item, rename),
        _ => {}
    }
}

pub fn decode_ai_response_preserving_upstream_errors(
    host: &GuestHost,
    protocol: &str,
    response: HttpResponse,
    mode: HttpResponseMode,
    classify_error: fn(&Value, bool) -> Option<PluginError>,
) -> Result<AiResponse, PluginError> {
    decode_inference_with_error_policy(
        host,
        protocol,
        response,
        mode,
        classify_error,
        true,
        ResponseToolHooks::default(),
        None,
    )?
    .into_ai_response()
}

#[allow(clippy::too_many_arguments)]
fn decode_inference_with_error_policy(
    host: &GuestHost,
    protocol: &str,
    response: HttpResponse,
    mode: HttpResponseMode,
    classify_error: fn(&Value, bool) -> Option<PluginError>,
    preserve_upstream_errors: bool,
    tool_hooks: ResponseToolHooks<'_>,
    options: Option<&Value>,
) -> Result<DecodedInference, PluginError> {
    ensure_native_platform();
    let ResponseToolHooks {
        rename_tool,
        mut callback,
    } = tool_hooks;
    let status = response.status()?;
    let headers = response.headers()?;
    if !(200..300).contains(&status) {
        let body = read_http_body(&response, MAX_ERROR_BODY)?;
        if let Ok(value) = serde_json::from_slice::<Value>(&body) {
            if preserve_upstream_errors {
                let upstream = merge_upstream_facts(
                    upstream_error(status, &headers, &body),
                    classify_error(&value, false),
                );
                let error = AiError::new(
                    AiError::kind_from_status(status, Some(&value)),
                    upstream.message.clone(),
                )
                .with_status(status)
                .with_raw(value);
                host.emit_delta(&AiStreamDelta::StreamError { error })?;
                return Err(upstream);
            }
            if let Some(mut error) = classify_error(&value, false) {
                error.upstream_status.get_or_insert(status);
                return Err(error);
            }
        }
        return Err(upstream_error(status, &headers, &body));
    }

    let resolved = endpoint(protocol)?;
    let protocol_id = resolved.to_string();
    let streaming = matches!(mode, HttpResponseMode::Streaming)
        || headers.iter().any(|field| {
            if !field.name.eq_ignore_ascii_case("content-type") {
                return false;
            }
            let Ok(value) = std::str::from_utf8(&field.bytes) else {
                return false;
            };
            let value = value.to_ascii_lowercase();
            value.contains("text/event-stream")
                || value.contains("application/x-ndjson")
                || value.contains("application/connect+proto")
                || value.contains("application/vnd.amazon.eventstream")
        });

    if !streaming {
        let body = read_http_body(&response, MAX_UNARY_BODY)?;
        if rename_tool.is_none() && callback.is_none() {
            let raw = host_decode_response_raw(&protocol_id, &body, options)
                .map_err(|err| err.into_response_plugin_error())?;
            return Ok(DecodedInference::Raw(raw));
        }
        let mut decoded = host_decode_response(&protocol_id, &body, options)
            .map_err(|err| err.into_response_plugin_error())?;
        if let Some(rename) = rename_tool {
            for item in &mut decoded.items {
                rename_item_tools(item, rename);
            }
        }
        notify_item_tools(&decoded.items, &mut callback)?;
        return Ok(DecodedInference::Typed(Box::new(decoded)));
    }

    let mut decoder: StreamDecoder = open_stream_decoder(&protocol_id, options)
        .map_err(|err| err.into_response_plugin_error())?;
    let mut accumulator = open_accumulator().map_err(|err| err.into_response_plugin_error())?;
    let mut saw_response_event = false;
    let mut observed_tool_starts = BTreeSet::new();
    let mut emit = |mut deltas: Vec<DecodedDelta>| {
        let classified = classify_raw_stream_error(
            resolved.protocol,
            &mut saw_response_event,
            &deltas,
            classify_error,
            preserve_upstream_errors,
        );
        let (classified, terminal) = match classified {
            Some((index, error)) if !preserve_upstream_errors => {
                // 分类只替换错误终态，不能丢弃同批已产生的正文与用量。
                deltas.truncate(index);
                (None, Some(error))
            }
            classified => (classified.map(|(_, error)| error), None),
        };
        emit_raw_deltas_with_hooks(
            host,
            &mut accumulator,
            deltas,
            preserve_upstream_errors,
            rename_tool,
            &mut callback,
            &mut observed_tool_starts,
        )
        .map_err(|error| merge_upstream_facts(error, classified))?;
        terminal.map_or(Ok(()), Err)
    };
    while let Some(chunk) = response.read_body()? {
        emit(
            decoder
                .decode_chunk_raw(&chunk)
                .map_err(|err| err.into_response_plugin_error())?,
        )?;
    }
    emit(
        decoder
            .finish_raw()
            .map_err(|err| err.into_response_plugin_error())?,
    )?;
    let raw_complete = accumulator
        .finish_raw()
        .map_err(|err| err.into_response_plugin_error())?;
    if callback.is_none() {
        host.emit_raw_completed(&raw_complete)?;
        return Ok(DecodedInference::Raw(raw_complete));
    }
    let complete: AiResponse = serde_json::from_slice(&raw_complete).map_err(|err| {
        model_error(
            AiErrorKind::ServerError,
            format!("invalid accumulated AiResponse JSON: {err}"),
        )
    })?;
    notify_item_tools(&complete.items, &mut callback)?;
    host.emit_raw_completed(&raw_complete)?;
    Ok(DecodedInference::Typed(Box::new(complete)))
}

pub fn decode_inference_websocket_with_error_classifier(
    host: &GuestHost,
    protocol: &str,
    connection: WebSocket,
    preserve_upstream_errors: bool,
    continuation_requested: bool,
    classify_error: impl Fn(&Value, bool) -> Option<PluginError>,
    observe_event: Option<EventObserver<'_>>,
) -> Result<(OperationOutput, Option<String>), PluginError> {
    let raw = decode_normalized_websocket_raw(
        host,
        protocol,
        connection,
        preserve_upstream_errors,
        continuation_requested,
        classify_error,
        observe_event,
    )?;
    let id = serde_json::from_slice::<Value>(&raw)
        .ok()
        .and_then(|value| value.get("id").and_then(Value::as_str).map(str::to_owned))
        .filter(|id| !id.is_empty());
    Ok((OperationOutput::InferRaw(raw), id))
}

pub fn decode_ai_response_websocket_with_error_classifier(
    host: &GuestHost,
    protocol: &str,
    connection: WebSocket,
    preserve_upstream_errors: bool,
    continuation_requested: bool,
    classify_error: impl Fn(&Value, bool) -> Option<PluginError>,
    observe_event: Option<EventObserver<'_>>,
) -> Result<AiResponse, PluginError> {
    let raw = decode_normalized_websocket_raw(
        host,
        protocol,
        connection,
        preserve_upstream_errors,
        continuation_requested,
        classify_error,
        observe_event,
    )?;
    serde_json::from_slice(&raw).map_err(|err| {
        model_error(
            AiErrorKind::ServerError,
            format!("invalid accumulated AiResponse JSON: {err}"),
        )
    })
}

trait StreamHostSink {
    fn emit_raw_delta(&self, payload: &[u8]) -> Result<(), PluginError>;
    fn emit_raw_completed(&self, payload: &[u8]) -> Result<(), PluginError>;
    fn emit_failed(&self, error: PluginError) -> Result<(), PluginError>;
    fn log(&self, level: stravia_vendor_sdk::LogLevel, message: &str);
}

impl StreamHostSink for GuestHost {
    fn emit_raw_delta(&self, payload: &[u8]) -> Result<(), PluginError> {
        GuestHost::emit_raw_delta(self, payload)
    }

    fn emit_raw_completed(&self, payload: &[u8]) -> Result<(), PluginError> {
        GuestHost::emit_raw_completed(self, payload)
    }

    fn emit_failed(&self, error: PluginError) -> Result<(), PluginError> {
        GuestHost::emit_failed(self, error)
    }

    fn log(&self, level: stravia_vendor_sdk::LogLevel, message: &str) {
        GuestHost::log(self, level, message)
    }
}

trait WsConnection {
    fn next(&self) -> Result<Option<stravia_vendor_sdk::WsMessage>, PluginError>;
    fn send(&self, message: &stravia_vendor_sdk::WsMessage) -> Result<(), PluginError>;
    fn close(&self, continuation_id: Option<&str>) -> Result<(), PluginError>;
}

impl WsConnection for WebSocket {
    fn next(&self) -> Result<Option<stravia_vendor_sdk::WsMessage>, PluginError> {
        WebSocket::next(self)
    }

    fn send(&self, message: &stravia_vendor_sdk::WsMessage) -> Result<(), PluginError> {
        WebSocket::send(self, message)
    }

    fn close(&self, continuation_id: Option<&str>) -> Result<(), PluginError> {
        WebSocket::close(self, continuation_id)
    }
}

/// 仅当私有扩展事件不含有效 `sequence_number`（缺失或为 `null`）时走 WebSocket 快路径跳过；
/// 一旦携带 `sequence_number`，交由标准 `ResponsesStreamParser` 统一校验、消费序号并忽略。
fn should_fast_skip_websocket_event(event_type: &str, value: &Value) -> bool {
    (event_type.starts_with("codex.") || event_type.starts_with("responsesapi."))
        && value.get("sequence_number").is_none_or(Value::is_null)
}

fn decode_normalized_websocket_raw(
    host: &GuestHost,
    protocol: &str,
    connection: WebSocket,
    preserve_upstream_errors: bool,
    continuation_requested: bool,
    classify_error: impl Fn(&Value, bool) -> Option<PluginError>,
    observe_event: Option<EventObserver<'_>>,
) -> Result<Vec<u8>, PluginError> {
    decode_normalized_websocket_raw_with(
        host,
        protocol,
        &connection,
        preserve_upstream_errors,
        continuation_requested,
        classify_error,
        observe_event,
    )
}

#[allow(clippy::too_many_arguments)]
fn decode_normalized_websocket_raw_with(
    host: &impl StreamHostSink,
    protocol: &str,
    connection: &impl WsConnection,
    preserve_upstream_errors: bool,
    continuation_requested: bool,
    classify_error: impl Fn(&Value, bool) -> Option<PluginError>,
    mut observe_event: Option<EventObserver<'_>>,
) -> Result<Vec<u8>, PluginError> {
    ensure_native_platform();
    let mut reusable = false;
    let result = (|| {
        let resolved = endpoint(protocol)?;
        let mut decoder = open_stream_decoder(&resolved.to_string(), None)
            .map_err(|err| err.into_response_plugin_error())?;
        let mut accumulator = open_accumulator().map_err(|err| err.into_response_plugin_error())?;
        let mut terminal = false;
        let mut completed_id = None;
        let mut saw_response_event = false;
        while !terminal {
            let Some(message) = connection.next()? else {
                break;
            };
            let text = match message {
                stravia_vendor_sdk::WsMessage::Text(text) => text,
                stravia_vendor_sdk::WsMessage::Ping(payload) => {
                    connection.send(&stravia_vendor_sdk::WsMessage::Pong(payload))?;
                    continue;
                }
                stravia_vendor_sdk::WsMessage::Pong(_) => continue,
                stravia_vendor_sdk::WsMessage::Close(_) => break,
                stravia_vendor_sdk::WsMessage::Binary(_) => {
                    return Err(model_error(
                        AiErrorKind::StreamMidError,
                        "inference WebSocket returned an unexpected binary event",
                    ));
                }
            };
            let mut value: Value = serde_json::from_str(&text).map_err(|error| {
                model_error(
                    AiErrorKind::StreamMidError,
                    format!("inference WebSocket returned invalid JSON: {error}"),
                )
            })?;
            if let Some(observer) = observe_event.as_deref_mut() {
                observer(&value)?;
            }
            let original_type = value
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("message");
            if !preserve_upstream_errors
                && continuation_requested
                && original_type == "error"
                && !saw_response_event
                && previous_response_not_found(&value)
            {
                reusable = true;
                return Err(PluginError {
                    kind: ErrorKind::ContinuationNotFound,
                    message: "upstream continuation is no longer available".into(),
                    upstream_status: value
                        .get("status")
                        .and_then(Value::as_u64)
                        .and_then(|status| u16::try_from(status).ok()),
                });
            }
            let classified = match classify_error(&value, saw_response_event) {
                Some(error)
                    if continuation_requested
                        && !saw_response_event
                        && matches!(error.kind, ErrorKind::ContinuationNotFound) =>
                {
                    reusable = true;
                    return Err(error);
                }
                classified => classified,
            };
            if !preserve_upstream_errors
                && original_type == "error"
                && value
                    .pointer("/error/code")
                    .or_else(|| value.get("code"))
                    .and_then(Value::as_str)
                    == Some("websocket_connection_limit_reached")
            {
                return Err(plugin_error(
                    ErrorKind::upstream_transport(
                        Some(AiErrorKind::ServiceUnavailable),
                        None,
                        stravia_vendor_sdk::TransportFailure::Websocket,
                    ),
                    "inference WebSocket connection limit reached",
                ));
            }
            if should_fast_skip_websocket_event(original_type, &value) {
                continue;
            }
            if original_type == "response.done" {
                let normalized = match value.pointer("/response/status").and_then(Value::as_str) {
                    Some("completed") => "response.completed",
                    Some("incomplete") => "response.incomplete",
                    Some("failed") => "response.failed",
                    status => {
                        return Err(model_error(
                            AiErrorKind::StreamMidError,
                            format!(
                                "Responses WebSocket response.done has invalid terminal status: {status:?}"
                            ),
                        ));
                    }
                };
                value["type"] = Value::String(normalized.to_owned());
            }
            let event_type = value
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("message");
            let text = serde_json::to_string(&value).map_err(|error| {
                plugin_error(
                    ErrorKind::Trapped,
                    format!("failed to normalize WebSocket event: {error}"),
                )
            })?;
            terminal = matches!(
                event_type,
                "response.completed" | "response.failed" | "response.incomplete"
            ) || (event_type == "response.done"
                && value
                    .pointer("/response/status")
                    .and_then(Value::as_str)
                    .is_some());
            let frame = format!("event: {event_type}\ndata: {text}\n\n");
            let mut deltas = decoder
                .decode_chunk_raw(frame.as_bytes())
                .map_err(|err| err.into_response_plugin_error())?;
            // 与 HTTP SSE 路径保持单一事实源：仅当解码产出真实非错误响应事件时才置位，
            // 避免前置未知 response.* 扩展事件误抑制后续 continuation/error 恢复。
            saw_response_event |= deltas.iter().any(is_raw_response_event);
            if !preserve_upstream_errors && let Some(error) = classified {
                // WebSocket 的失败帧同样可能先生成已计费的用量，必须先交付。
                if let Some(index) = deltas.iter().position(|delta| delta.kind == "stream_error") {
                    deltas.truncate(index);
                }
                emit_raw_deltas_with_hooks(
                    host,
                    &mut accumulator,
                    deltas,
                    false,
                    None,
                    &mut None,
                    &mut BTreeSet::new(),
                )?;
                reusable = true;
                return Err(error);
            }
            if terminal
                && event_type == "response.completed"
                && value.pointer("/response/status").and_then(Value::as_str) == Some("completed")
            {
                completed_id = value
                    .pointer("/response/id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.trim().is_empty())
                    .map(str::to_owned);
            }
            emit_raw_deltas_with_hooks(
                host,
                &mut accumulator,
                deltas,
                preserve_upstream_errors,
                None,
                &mut None,
                &mut BTreeSet::new(),
            )
            .map_err(|error| merge_upstream_facts(error, classified))?;
        }
        let deltas = decoder
            .finish_raw()
            .map_err(|err| err.into_response_plugin_error())?;
        emit_raw_deltas_with_hooks(
            host,
            &mut accumulator,
            deltas,
            preserve_upstream_errors,
            None,
            &mut None,
            &mut BTreeSet::new(),
        )?;
        reusable = terminal;
        let raw_complete = accumulator
            .finish_raw()
            .map_err(|err| err.into_response_plugin_error())?;
        Ok((raw_complete, completed_id))
    })();
    match result {
        Ok((raw_complete, completed_id)) => {
            if reusable {
                connection.close(completed_id.as_deref())?;
            }
            host.emit_raw_completed(&raw_complete)?;
            Ok(raw_complete)
        }
        Err(error) => {
            if reusable && let Err(close_error) = connection.close(None) {
                host.log(
                    stravia_vendor_sdk::LogLevel::Warn,
                    &format!("WebSocket release after upstream rejection failed: {close_error}"),
                );
            }
            Err(error)
        }
    }
}

fn no_http_stream_error(_: &Value, _: bool) -> Option<PluginError> {
    None
}

fn classify_raw_stream_error(
    protocol: Protocol,
    saw_response_event: &mut bool,
    deltas: &[DecodedDelta],
    classify_error: fn(&Value, bool) -> Option<PluginError>,
    preserve_upstream_errors: bool,
) -> Option<(usize, PluginError)> {
    for (index, delta) in deltas.iter().enumerate() {
        if delta.kind == "stream_error"
            && let Ok(AiStreamDelta::StreamError { mut error }) = delta.decode()
            && let Some(mut raw) = error.raw.take()
        {
            if !preserve_upstream_errors
                && protocol == Protocol::OpenResponses
                && !*saw_response_event
                && previous_response_not_found(&raw)
            {
                return Some((
                    index,
                    PluginError {
                        kind: ErrorKind::ContinuationNotFound,
                        message: "upstream continuation is no longer available".into(),
                        upstream_status: error.status_code,
                    },
                ));
            }
            // 为分类器还原控制事实；只修改已解码副本，原 delta 的错误体不变。
            if let Some(envelope) = raw.as_object_mut() {
                if let Some(status) = error.status_code {
                    envelope.insert("status_code".into(), Value::from(status));
                }
                if let Some(retry_after) = error.retry_after {
                    envelope.insert(
                        "headers".into(),
                        serde_json::json!({"Retry-After": retry_after}),
                    );
                }
            }
            if let Some(mut classified) = classify_error(&raw, *saw_response_event) {
                classified.upstream_status = error.status_code.or(classified.upstream_status);
                return Some((index, classified));
            }
        }
        *saw_response_event |= is_raw_response_event(delta);
    }
    None
}

pub fn previous_response_not_found(value: &Value) -> bool {
    value
        .pointer("/error/code")
        .or_else(|| value.pointer("/response/error/code"))
        .or_else(|| value.get("code"))
        .and_then(Value::as_str)
        == Some("previous_response_not_found")
}

fn is_raw_response_event(delta: &DecodedDelta) -> bool {
    !matches!(delta.kind.as_str(), "stream_error" | "unexpected_eof")
}

pub fn emit_deltas(
    host: &GuestHost,
    accumulator: &mut ResponseAccumulator,
    deltas: &[AiStreamDelta],
) -> Result<(), PluginError> {
    let raw = deltas
        .iter()
        .map(|delta| {
            let payload = serde_json::to_vec(delta).map_err(|err| {
                plugin_error(
                    ErrorKind::Trapped,
                    format!("failed to serialize stream delta: {err}"),
                )
            })?;
            Ok(DecodedDelta {
                kind: delta.wire_kind().to_owned(),
                payload,
            })
        })
        .collect::<Result<Vec<_>, PluginError>>()?;
    emit_raw_deltas_with_hooks(
        host,
        accumulator,
        raw,
        false,
        None,
        &mut None,
        &mut BTreeSet::new(),
    )
}

fn notify_item_tools(
    items: &[AiItem],
    callback: &mut Option<ToolCallback<'_>>,
) -> Result<(), PluginError> {
    if let Some(callback) = callback.as_mut() {
        for call in items
            .iter()
            .flat_map(|item| item.tool_calls.iter().flatten())
        {
            callback(&call.name)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_raw_deltas_with_hooks(
    host: &impl StreamHostSink,
    accumulator: &mut ResponseAccumulator,
    deltas: Vec<DecodedDelta>,
    preserve_upstream_errors: bool,
    rename_tool: Option<fn(&str) -> Option<String>>,
    callback: &mut Option<ToolCallback<'_>>,
    observed_tool_starts: &mut BTreeSet<usize>,
) -> Result<(), PluginError> {
    const MESSAGE: &str = "upstream inference stream ended with an error";
    let mut terminal: Option<(AiErrorKind, Option<u16>, String)> = None;
    let mut to_accumulate: Vec<Vec<u8>> = Vec::with_capacity(deltas.len());
    let inspect_tools = rename_tool.is_some() || callback.is_some();

    for delta in deltas {
        match delta.kind.as_str() {
            "unexpected_eof" => {
                if terminal.is_none() {
                    terminal = Some((AiErrorKind::UnexpectedEof, None, MESSAGE.to_owned()));
                }
                host.emit_raw_delta(&delta.payload)?;
                to_accumulate.push(delta.payload);
            }
            "stream_error" => {
                let typed = delta
                    .decode()
                    .map_err(|err| err.into_response_plugin_error())?;
                if let AiStreamDelta::StreamError { error } = typed {
                    if terminal.is_none() {
                        terminal =
                            Some((error.kind.clone(), error.status_code, error.message.clone()));
                    }
                    if preserve_upstream_errors {
                        host.emit_raw_delta(&delta.payload)?;
                        to_accumulate.push(delta.payload);
                    } else {
                        let mut canonical = AiError::new(error.kind, error.message);
                        canonical.status_code = error.status_code;
                        let canonical_bytes =
                            serde_json::to_vec(&AiStreamDelta::StreamError { error: canonical })
                                .map_err(|err| {
                                    plugin_error(
                                        ErrorKind::Trapped,
                                        format!("failed to serialize stream error: {err}"),
                                    )
                                })?;
                        host.emit_raw_delta(&canonical_bytes)?;
                        to_accumulate.push(canonical_bytes);
                    }
                } else {
                    host.emit_raw_delta(&delta.payload)?;
                    to_accumulate.push(delta.payload);
                }
            }
            "tool_call_start" | "tool_call_delta" | "tool_call_complete" | "item_done"
                if inspect_tools =>
            {
                let mut typed = delta
                    .decode()
                    .map_err(|err| err.into_response_plugin_error())?;
                if let Some(rename) = rename_tool {
                    rename_delta_tools(&mut typed, rename);
                }
                match &typed {
                    AiStreamDelta::ToolCallStart { index, name, .. } => {
                        if let Some(callback) = callback.as_mut() {
                            if name.is_empty() {
                                return Err(model_error(
                                    AiErrorKind::ServerError,
                                    "upstream tool call started without a name",
                                ));
                            }
                            callback(name)?;
                            observed_tool_starts.insert(*index);
                        }
                    }
                    AiStreamDelta::ToolCallDelta { index, .. }
                        if callback.is_some() && !observed_tool_starts.contains(index) =>
                    {
                        return Err(model_error(
                            AiErrorKind::ServerError,
                            "upstream tool arguments preceded their named start",
                        ));
                    }
                    AiStreamDelta::ToolCallComplete { tool_call, .. } => {
                        if let Some(callback) = callback.as_mut() {
                            callback(&tool_call.name)?;
                        }
                    }
                    AiStreamDelta::ItemDone { item, .. } => {
                        notify_item_tools(std::slice::from_ref(item), callback)?;
                    }
                    _ => {}
                }
                let payload = if rename_tool.is_some() {
                    serde_json::to_vec(&typed).map_err(|err| {
                        plugin_error(
                            ErrorKind::Trapped,
                            format!("failed to serialize renamed stream delta: {err}"),
                        )
                    })?
                } else {
                    delta.payload
                };
                host.emit_raw_delta(&payload)?;
                to_accumulate.push(payload);
            }
            // All other deltas (including future unknown AiStreamDelta variants)
            // are forwarded opaquely without guest deserialization.
            _ => {
                host.emit_raw_delta(&delta.payload)?;
                to_accumulate.push(delta.payload);
            }
        }
    }

    if !to_accumulate.is_empty() {
        accumulator
            .push_raw_deltas(&to_accumulate)
            .map_err(|err| err.into_response_plugin_error())?;
    }
    if let Some((kind, status, message)) = terminal {
        if !preserve_upstream_errors {
            host.emit_failed(model_error_with_facts(
                kind.clone(),
                status,
                None,
                message.clone(),
            ))?;
        }
        return Err(model_error_with_facts(kind, status, None, message));
    }
    Ok(())
}

pub fn classify_anthropic_error(value: &Value, saw_response_event: bool) -> Option<PluginError> {
    if saw_response_event {
        return None;
    }
    if value.pointer("/error/type").and_then(Value::as_str) != Some("invalid_request_error") {
        return None;
    }
    let message = value
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    anthropic_protected_reasoning_message(message).then(|| {
        plugin_error(
            ErrorKind::ProtectedReasoningRejected,
            "Anthropic rejected protected reasoning replay",
        )
    })
}

pub fn anthropic_protected_reasoning_message(message: &str) -> bool {
    message.contains("Invalid `signature` in `thinking` block")
        || (message.contains("redacted_thinking") && message.to_lowercase().contains("invalid"))
}

pub fn oauth_token_error(status: u16, headers: &Fields, body: &[u8]) -> PluginError {
    ensure_native_platform();
    stravia_vendor_sdk::platform::classify_oauth_token_error(status, headers, body)
}

pub fn upstream_error(status: u16, headers: &Fields, body: &[u8]) -> PluginError {
    ensure_native_platform();
    stravia_vendor_sdk::platform::classify_upstream_error(status, headers, body)
}

/// Anthropic-specific upstream error classification that elevates exhausted
/// Claude subscription rate-limit headers (`429` with rejected 5h/7d unified
/// claim and org-disabled overage) to `AiErrorKind::QuotaExceeded` before
/// delegating to the vendor-agnostic host classifier.
pub fn anthropic_upstream_error(status: u16, headers: &Fields, body: &[u8]) -> PluginError {
    let mut error = upstream_error(status, headers, body);
    if status == 429 && anthropic_subscription_exhausted(headers) {
        let retry_after = error.kind.retry_after();
        error.kind = ErrorKind::upstream(Some(AiErrorKind::QuotaExceeded), retry_after);
    }
    error
}

fn anthropic_subscription_exhausted(headers: &Fields) -> bool {
    let header = |name: &str| {
        headers
            .iter()
            .find(|field| field.name.eq_ignore_ascii_case(name))
            .and_then(|field| std::str::from_utf8(&field.bytes).ok())
            .map(str::trim)
    };
    let (status_header, utilization_header) =
        match header("anthropic-ratelimit-unified-representative-claim") {
            Some("five_hour") => (
                "anthropic-ratelimit-unified-5h-status",
                "anthropic-ratelimit-unified-5h-utilization",
            ),
            Some("seven_day") => (
                "anthropic-ratelimit-unified-7d-status",
                "anthropic-ratelimit-unified-7d-utilization",
            ),
            _ => return false,
        };
    header(status_header) == Some("rejected")
        && header(utilization_header)
            .and_then(|value| value.parse::<f64>().ok())
            .is_some_and(|value| value.is_finite() && value >= 1.0)
        && header("anthropic-ratelimit-unified-overage-status") == Some("rejected")
        && header("anthropic-ratelimit-unified-overage-disabled-reason")
            == Some("org_level_disabled")
}

fn model_error_with_facts(
    kind: AiErrorKind,
    status: Option<u16>,
    retry_after: Option<Duration>,
    message: impl Into<String>,
) -> PluginError {
    PluginError {
        kind: ErrorKind::upstream(Some(kind), retry_after),
        message: message.into(),
        upstream_status: status,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(headers: &[(String, String)]) -> Fields {
        let mut fields = Fields::new();
        for (name, value) in headers {
            fields.append(name.as_str(), value.as_bytes());
        }
        fields
    }

    #[test]
    fn claude_subscription_allowance_exhaustion_is_quota() {
        let body =
            br#"{"type":"error","error":{"type":"rate_limit_error","message":"Usage limit reached"}}"#;
        let headers = vec![
            (
                "anthropic-ratelimit-unified-5h-status".into(),
                "rejected".into(),
            ),
            (
                "anthropic-ratelimit-unified-5h-utilization".into(),
                "1.0".into(),
            ),
            (
                "anthropic-ratelimit-unified-representative-claim".into(),
                "five_hour".into(),
            ),
            (
                "anthropic-ratelimit-unified-reset".into(),
                "1790768400".into(),
            ),
            (
                "anthropic-ratelimit-unified-overage-status".into(),
                "rejected".into(),
            ),
            (
                "anthropic-ratelimit-unified-overage-disabled-reason".into(),
                "org_level_disabled".into(),
            ),
            ("retry-after".into(), "11450".into()),
        ];
        let error = anthropic_upstream_error(429, &fields(&headers), body);
        assert_eq!(
            error.kind.model_error_kind(),
            Some(AiErrorKind::QuotaExceeded)
        );
        assert_eq!(error.upstream_status, Some(429));
        assert_eq!(error.kind.retry_after(), Some(Duration::from_secs(11450)));

        let mut weekly = headers.clone();
        weekly[0].0 = "anthropic-ratelimit-unified-7d-status".into();
        weekly[1].0 = "anthropic-ratelimit-unified-7d-utilization".into();
        weekly[2].1 = "seven_day".into();
        assert_eq!(
            anthropic_upstream_error(429, &fields(&weekly), body)
                .kind
                .model_error_kind(),
            Some(AiErrorKind::QuotaExceeded)
        );
        weekly[1].1 = "0.9".into();
        assert_eq!(
            anthropic_upstream_error(429, &fields(&weekly), body)
                .kind
                .model_error_kind(),
            Some(AiErrorKind::RateLimitError)
        );

        let normalized = headers
            .iter()
            .map(|(name, value)| (name.to_ascii_uppercase(), format!(" {value} ")))
            .collect::<Vec<_>>();
        assert_eq!(
            anthropic_upstream_error(429, &fields(&normalized), body)
                .kind
                .model_error_kind(),
            Some(AiErrorKind::QuotaExceeded)
        );
        for status in [400, 403, 503] {
            let error = anthropic_upstream_error(status, &fields(&headers), body);
            assert_ne!(
                error.kind.model_error_kind(),
                Some(AiErrorKind::QuotaExceeded)
            );
        }
        for omitted in [0, 1, 2, 4, 5] {
            let mut ambiguous = headers.clone();
            ambiguous.remove(omitted);
            assert_eq!(
                anthropic_upstream_error(429, &fields(&ambiguous), body)
                    .kind
                    .model_error_kind(),
                Some(AiErrorKind::RateLimitError)
            );
        }
    }

    #[test]
    fn classified_upstream_facts_refine_preserved_errors() {
        let body =
            br#"{"error":{"type":"usage_limit_reached","message":"The usage limit has been reached"}}"#;
        let classified = PluginError {
            kind: ErrorKind::upstream(
                Some(AiErrorKind::QuotaExceeded),
                Some(Duration::from_secs(3600)),
            ),
            message: "The usage limit has been reached".into(),
            upstream_status: Some(429),
        };
        // 通用分类已有 HTTP 状态与 Retry-After：状态保留，插件给出的重置延迟优先。
        let preserved = upstream_error(429, &fields(&[("retry-after".into(), "60".into())]), body);
        let generic_kind = preserved.kind.model_error_kind();
        let merged = merge_upstream_facts(preserved, Some(classified));
        assert_eq!(merged.upstream_status, Some(429));
        assert_eq!(merged.kind.retry_after(), Some(Duration::from_secs(3600)));
        assert_eq!(merged.kind.model_error_kind(), generic_kind);

        // 终止错误缺少上游事实时补齐，传输故障标记不被丢弃。
        let merged = merge_upstream_facts(
            model_error_with_facts(
                AiErrorKind::Unknown,
                None,
                None,
                "upstream inference stream ended with an error",
            ),
            Some(upstream_error(429, &Fields::new(), body)),
        );
        assert_eq!(merged.upstream_status, Some(429));
        assert_eq!(merged.kind.model_error_kind(), Some(AiErrorKind::Unknown));
        let transport = plugin_error(
            ErrorKind::upstream_transport(
                Some(AiErrorKind::ServiceUnavailable),
                None,
                stravia_vendor_sdk::TransportFailure::Websocket,
            ),
            "inference WebSocket connection limit reached",
        );
        let merged = merge_upstream_facts(
            transport,
            Some(upstream_error(503, &Fields::new(), b"service unavailable")),
        );
        assert_eq!(merged.upstream_status, Some(503));
        assert!(merged.kind.transport_failure().is_some());

        // 没有分类结果，或分类结果不是上游失败时，终止错误原样保留。
        let bare = model_error_with_facts(
            AiErrorKind::Unknown,
            None,
            None,
            "upstream inference stream ended with an error",
        );
        let merged = merge_upstream_facts(
            bare,
            Some(plugin_error(
                ErrorKind::ProtectedReasoningRejected,
                "Codex rejected protected reasoning replay",
            )),
        );
        assert_eq!(merged.upstream_status, None);
        assert_eq!(merged.kind.retry_after(), None);
        let unchanged = merge_upstream_facts(
            model_error(
                AiErrorKind::Unknown,
                "upstream inference stream ended with an error",
            ),
            None,
        );
        assert_eq!(unchanged.upstream_status, None);
    }

    #[test]
    fn execution_session_id_requires_canonical_lowercase_uuid() {
        let mut provider = ProviderSnapshot {
            provider_id: "test".into(),
            channel: "default".into(),
            base_url: "https://example.invalid".into(),
            protocol: "openai-compatible".into(),
            options: Default::default(),
            credentials: Default::default(),
            model: None,
            model_metadata: None,
            client_headers: Vec::new(),
            operation_metadata: Default::default(),
        };
        assert!(execution_session_id(&provider).is_none());
        assert!(!model_turn_provider_changed(&provider));

        for invalid in [
            "",
            "not-a-uuid",
            "0195C8A0-0000-4000-8000-000000000001",
            "0195c8a0000040008000000000000001",
        ] {
            provider
                .operation_metadata
                .insert("execution_session_id".into(), Value::String(invalid.into()));
            assert!(execution_session_id(&provider).is_none(), "{invalid}");
        }

        let valid = "0195c8a0-0000-4000-8000-000000000001";
        provider
            .operation_metadata
            .insert("execution_session_id".into(), Value::String(valid.into()));
        assert_eq!(execution_session_id(&provider), Some(valid));

        provider
            .operation_metadata
            .insert("model_turn_provider_changed".into(), Value::Bool(true));
        assert!(model_turn_provider_changed(&provider));

        assert_eq!(trajectory_epoch(&provider), 0);
        for invalid in [
            Value::Null,
            Value::Bool(true),
            Value::String("2".into()),
            serde_json::json!(-1),
            serde_json::json!(1.5),
        ] {
            provider
                .operation_metadata
                .insert("trajectory_epoch".into(), invalid);
            assert_eq!(trajectory_epoch(&provider), 0);
        }
        provider
            .operation_metadata
            .insert("trajectory_epoch".into(), serde_json::json!(2));
        assert_eq!(trajectory_epoch(&provider), 2);
    }

    struct FakeWsHost {
        deltas: std::cell::RefCell<Vec<Vec<u8>>>,
        completed: std::cell::RefCell<Option<Vec<u8>>>,
    }

    impl FakeWsHost {
        fn new() -> Self {
            Self {
                deltas: std::cell::RefCell::new(Vec::new()),
                completed: std::cell::RefCell::new(None),
            }
        }
    }

    impl StreamHostSink for FakeWsHost {
        fn emit_raw_delta(&self, payload: &[u8]) -> Result<(), PluginError> {
            self.deltas.borrow_mut().push(payload.to_vec());
            Ok(())
        }

        fn emit_raw_completed(&self, payload: &[u8]) -> Result<(), PluginError> {
            *self.completed.borrow_mut() = Some(payload.to_vec());
            Ok(())
        }

        fn emit_failed(&self, _error: PluginError) -> Result<(), PluginError> {
            Ok(())
        }

        fn log(&self, _level: stravia_vendor_sdk::LogLevel, _message: &str) {}
    }

    struct FakeWsConnection {
        frames: std::cell::RefCell<std::collections::VecDeque<stravia_vendor_sdk::WsMessage>>,
        closed_with: std::cell::RefCell<Option<Option<String>>>,
    }

    impl FakeWsConnection {
        fn from_json_frames(frames: &[Value]) -> Self {
            Self {
                frames: std::cell::RefCell::new(
                    frames
                        .iter()
                        .map(|frame| stravia_vendor_sdk::WsMessage::Text(frame.to_string()))
                        .collect(),
                ),
                closed_with: std::cell::RefCell::new(None),
            }
        }
    }

    impl WsConnection for FakeWsConnection {
        fn next(&self) -> Result<Option<stravia_vendor_sdk::WsMessage>, PluginError> {
            Ok(self.frames.borrow_mut().pop_front())
        }

        fn send(&self, _message: &stravia_vendor_sdk::WsMessage) -> Result<(), PluginError> {
            Ok(())
        }

        fn close(&self, continuation_id: Option<&str>) -> Result<(), PluginError> {
            *self.closed_with.borrow_mut() = Some(continuation_id.map(str::to_owned));
            Ok(())
        }
    }

    fn ws_response_resource(id: &str, status: &str, output: Value) -> Value {
        serde_json::json!({
            "id": id,
            "object": "response",
            "created_at": 1790129800,
            "completed_at": if status == "completed" { Value::from(1790129801) } else { Value::Null },
            "status": status,
            "incomplete_details": null,
            "model": "gpt-5.4",
            "previous_response_id": null,
            "instructions": null,
            "output": output,
            "error": null,
            "tools": [],
            "tool_choice": "auto",
            "truncation": "disabled",
            "parallel_tool_calls": true,
            "text": {"format": {"type": "text"}},
            "top_p": null,
            "presence_penalty": null,
            "frequency_penalty": null,
            "top_logprobs": null,
            "temperature": null,
            "reasoning": null,
            "usage": null,
            "max_output_tokens": null,
            "max_tool_calls": null,
            "store": false,
            "background": false,
            "service_tier": "default",
            "metadata": {},
            "safety_identifier": null,
            "prompt_cache_key": null
        })
    }

    #[test]
    fn websocket_skips_unnumbered_codex_events_and_consumes_numbered_codex_sequence() {
        let protocol =
            stravia_protocol_contract::protocol::ids::OPEN_RESPONSES_2026_04_24.to_string();

        // 场景 1：不带 sequence_number（及 null）的 codex.*/responsesapi.* 走快路径跳过，不递增序号。
        let host = FakeWsHost::new();
        let conn = FakeWsConnection::from_json_frames(&[
            serde_json::json!({"type": "codex.response.metadata", "turn": "t0"}),
            serde_json::json!({"type": "responsesapi.ping", "sequence_number": null}),
            serde_json::json!({
                "type": "response.created",
                "sequence_number": 0,
                "response": ws_response_resource("resp_ws_1", "in_progress", serde_json::json!([]))
            }),
            serde_json::json!({"type": "codex.response.metadata", "turn": "t1"}),
            serde_json::json!({
                "type": "response.completed",
                "sequence_number": 1,
                "response": ws_response_resource("resp_ws_1", "completed", serde_json::json!([]))
            }),
        ]);
        let raw = decode_normalized_websocket_raw_with(
            &host,
            &protocol,
            &conn,
            false,
            false,
            no_http_stream_error,
            None,
        )
        .expect("unnumbered codex events must skip without sequence gap");
        let resp: AiResponse = serde_json::from_slice(&raw).expect("valid AiResponse");
        assert_eq!(resp.id, "resp_ws_1");
        assert_eq!(resp.stop_reason.as_deref(), Some("stop"));
        assert_eq!(*conn.closed_with.borrow(), Some(Some("resp_ws_1".into())));

        // 场景 2：携带 sequence_number 的 codex.*/responsesapi.* 交给标准解码器消费序号，不留空洞。
        let host = FakeWsHost::new();
        let conn = FakeWsConnection::from_json_frames(&[
            serde_json::json!({"type": "codex.response.metadata", "sequence_number": 0}),
            serde_json::json!({
                "type": "response.created",
                "sequence_number": 1,
                "response": ws_response_resource("resp_ws_2", "in_progress", serde_json::json!([]))
            }),
            serde_json::json!({"type": "responsesapi.metadata", "sequence_number": 2}),
            serde_json::json!({
                "type": "response.completed",
                "sequence_number": 3,
                "response": ws_response_resource("resp_ws_2", "completed", serde_json::json!([]))
            }),
        ]);
        let raw = decode_normalized_websocket_raw_with(
            &host,
            &protocol,
            &conn,
            false,
            false,
            no_http_stream_error,
            None,
        )
        .expect("numbered codex events must consume sequence_number through decoder");
        let resp: AiResponse = serde_json::from_slice(&raw).expect("valid AiResponse");
        assert_eq!(resp.id, "resp_ws_2");
        assert_eq!(resp.stop_reason.as_deref(), Some("stop"));
    }

    #[test]
    fn websocket_unknown_response_prefix_event_does_not_suppress_continuation_or_error_classification()
     {
        let protocol =
            stravia_protocol_contract::protocol::ids::OPEN_RESPONSES_2026_04_24.to_string();

        // 场景 1：在 response.created 之前收到未知 response.future.telemetry，紧接
        // previous_response_not_found 错误时，saw_response_event 必须保持 false，
        // 续接回退（ContinuationNotFound）不得被误抑制。
        let host = FakeWsHost::new();
        let conn = FakeWsConnection::from_json_frames(&[
            serde_json::json!({
                "type": "response.future.telemetry",
                "sequence_number": 0,
                "note": "unknown pre-start event"
            }),
            serde_json::json!({
                "type": "error",
                "status": 400,
                "error": {
                    "type": "invalid_request_error",
                    "code": "previous_response_not_found",
                    "message": "Previous response not found"
                }
            }),
        ]);
        let err = decode_normalized_websocket_raw_with(
            &host,
            &protocol,
            &conn,
            false,
            true,
            no_http_stream_error,
            None,
        )
        .expect_err("previous_response_not_found must trigger ContinuationNotFound");
        assert!(
            matches!(err.kind, ErrorKind::ContinuationNotFound),
            "expected ContinuationNotFound, got {:?}",
            err.kind
        );
        assert_eq!(*conn.closed_with.borrow(), Some(None));

        // 场景 2：在 response.created 之前收到未知 response.future.telemetry，紧接
        // invalid_encrypted_content 错误时，classify_error 收到的 saw_response_event 必须为 false。
        fn classify_encrypted_before_response(
            value: &Value,
            saw_response_event: bool,
        ) -> Option<PluginError> {
            let is_invalid_encrypted = value.pointer("/error/code").and_then(Value::as_str)
                == Some("invalid_encrypted_content");
            if is_invalid_encrypted && !saw_response_event {
                Some(PluginError {
                    kind: ErrorKind::ContinuationNotFound,
                    message: "encrypted content rejected before response started".into(),
                    upstream_status: Some(400),
                })
            } else {
                None
            }
        }

        let host = FakeWsHost::new();
        let conn = FakeWsConnection::from_json_frames(&[
            serde_json::json!({
                "type": "response.future.telemetry",
                "note": "unknown pre-start event without sequence"
            }),
            serde_json::json!({
                "type": "error",
                "status": 400,
                "error": {
                    "type": "invalid_request_error",
                    "code": "invalid_encrypted_content",
                    "message": "Encrypted content could not be verified"
                }
            }),
        ]);
        let err = decode_normalized_websocket_raw_with(
            &host,
            &protocol,
            &conn,
            false,
            true,
            classify_encrypted_before_response,
            None,
        )
        .expect_err("invalid_encrypted_content before response start must stay classified");
        assert!(
            matches!(err.kind, ErrorKind::ContinuationNotFound),
            "classify_error must see saw_response_event == false, got {:?}",
            err.kind
        );
    }

    #[test]
    fn websocket_numbered_codex_event_rejects_invalid_or_out_of_order_sequence() {
        let protocol =
            stravia_protocol_contract::protocol::ids::OPEN_RESPONSES_2026_04_24.to_string();

        for bad_frame in [
            serde_json::json!({"type": "codex.response.metadata", "sequence_number": "bad"}),
            serde_json::json!({"type": "codex.response.metadata", "sequence_number": 5}),
        ] {
            let host = FakeWsHost::new();
            let conn = FakeWsConnection::from_json_frames(std::slice::from_ref(&bad_frame));
            let err = decode_normalized_websocket_raw_with(
                &host,
                &protocol,
                &conn,
                false,
                false,
                no_http_stream_error,
                None,
            )
            .expect_err("invalid or out-of-order numbered codex event must fail");
            assert_eq!(
                err.kind.model_error_kind(),
                Some(AiErrorKind::Unknown),
                "numbered codex protocol violation must map to non-retryable Unknown for {bad_frame}: {:?}",
                err.kind
            );
        }
    }
}
