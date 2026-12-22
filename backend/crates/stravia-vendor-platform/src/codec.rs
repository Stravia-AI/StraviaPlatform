//! Host-native implementation of `stravia:codec/transform@1.0.0` and
//! `stravia:codec/open-responses@1.0.0`.
//!
//! All standard protocol encoding, decoding, streaming wire parsing, response
//! accumulation, compaction parsing, and request pruning run natively in the
//! Stravia host process.

use serde_json::{Value, json};
use stravia_protocol_codec::accumulator::StreamResponseAccumulator;
use stravia_protocol_codec::codec::open_responses::adapter::OpenResponses20260424;
use stravia_protocol_codec::codec::openai::compatible::chat_completions::OpenAIChatCompletionsV1;
use stravia_protocol_codec::registry::ProtocolRegistry;
use stravia_protocol_codec::transform::{ProtocolTransform, StreamDecodeStage, TransformError};
use stravia_protocol_contract::protocol::ids::{
    EndpointCapabilities, MidConversationSystem, OPEN_RESPONSES_2026_04_24,
    OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1, Protocol, ProtocolEndpoint,
};
use stravia_protocol_contract::protocol::ir::{
    AiError, AiErrorKind, AiRequest, AiResponse, AiStreamDelta, NativeCompactionResponse,
};
use stravia_vendor_sdk::codec::{
    CodecError, DecodedDelta, EncodedRequest, NativeCodecBackend, NativeResponseAccumulator,
    NativeStreamDecoder, ProtocolEndpointInfo,
};

/// OpenAI-compatible egress vendor thinking control keys lifted from
/// `request.meta.vendor.egress` into the encoded body.
const OPENAI_COMPATIBLE_THINKING_EGRESS_KEYS: &[&str] = &[
    "thinking",
    "enable_thinking",
    "chat_template_args",
    "chat_template_kwargs",
];

fn map_transform_error(error: TransformError) -> CodecError {
    let code = match &error {
        TransformError::Unsupported { .. } | TransformError::UnsupportedOperation { .. } => {
            "unsupported"
        }
        TransformError::Wire { .. } => "invalid",
        TransformError::StreamClosed { .. } => "trapped",
    };
    CodecError {
        code: code.into(),
        message: error.to_string(),
        model_error_kind: None,
        raw_error: None,
    }
}

fn map_response_transform_error(error: TransformError) -> CodecError {
    let code = match &error {
        TransformError::Unsupported { .. } | TransformError::UnsupportedOperation { .. } => {
            "unsupported"
        }
        TransformError::Wire { .. } => "server-error",
        TransformError::StreamClosed { .. } => "trapped",
    };
    CodecError {
        code: code.into(),
        message: error.to_string(),
        model_error_kind: None,
        raw_error: None,
    }
}

pub(crate) fn ai_error_kind_wire(kind: &AiErrorKind) -> &'static str {
    match kind {
        AiErrorKind::AuthenticationError => "authentication-error",
        AiErrorKind::AuthorizationError => "authorization-error",
        AiErrorKind::NotFoundError => "not-found-error",
        AiErrorKind::RateLimitError => "rate-limit-error",
        AiErrorKind::QuotaExceeded => "quota-exceeded",
        AiErrorKind::InvalidRequest => "invalid-request",
        AiErrorKind::ServerError => "server-error",
        AiErrorKind::ServiceUnavailable => "service-unavailable",
        AiErrorKind::Timeout => "timeout",
        AiErrorKind::ContentFiltered => "content-filtered",
        AiErrorKind::ContextLengthExceeded => "context-length-exceeded",
        AiErrorKind::ModelNotAvailable => "model-not-available",
        AiErrorKind::StreamMidError => "stream-mid-error",
        AiErrorKind::UnexpectedEof => "unexpected-eof",
        AiErrorKind::Unknown => "unknown",
    }
}

fn headers_to_pairs(headers: &http::HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect()
}

fn resolve_endpoint(protocol: &str) -> Result<ProtocolEndpoint, CodecError> {
    ProtocolRegistry::global()
        .resolve_alias(protocol)
        .ok_or_else(|| CodecError {
            code: "unsupported".into(),
            message: format!("unsupported protocol endpoint `{protocol}`"),
            model_error_kind: None,
            raw_error: None,
        })
}

fn response_reasoning_field(options: Option<&Value>) -> Option<&str> {
    options
        .and_then(|value| value.get("response_reasoning_field"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn include_input_gaps(options: Option<&Value>) -> bool {
    options
        .and_then(|value| value.get("include_input_gaps"))
        .and_then(Value::as_bool)
        == Some(true)
}

pub fn frame_deltas(deltas: Vec<AiStreamDelta>) -> Result<Vec<DecodedDelta>, CodecError> {
    deltas
        .into_iter()
        .map(|delta| {
            let kind = delta.wire_kind().to_owned();
            let payload = serde_json::to_vec(&delta).map_err(|err| CodecError {
                code: "trapped".into(),
                message: format!("failed to serialize stream delta: {err}"),
                model_error_kind: None,
                raw_error: None,
            })?;
            Ok(DecodedDelta { kind, payload })
        })
        .collect()
}

pub fn resolve_protocol(protocol: &str) -> Option<ProtocolEndpointInfo> {
    let endpoint = ProtocolRegistry::global().resolve_alias(protocol)?;
    let default_path = ProtocolRegistry::global()
        .adapter(&endpoint)
        .map(|adapter| adapter.request_path("", false))
        .unwrap_or_default();
    Some(ProtocolEndpointInfo {
        protocol: endpoint.to_string(),
        default_path,
    })
}

fn resolved_ingress(request: &AiRequest, egress: ProtocolEndpoint) -> ProtocolEndpoint {
    ProtocolTransform::inferred_ingress(request)
        .filter(|endpoint| ProtocolRegistry::global().contains(endpoint))
        .unwrap_or(egress)
}

pub fn can_encode_request(egress_protocol: &str, request: &AiRequest) -> bool {
    let Some(egress) = ProtocolRegistry::global().resolve_alias(egress_protocol) else {
        return false;
    };
    let ingress = resolved_ingress(request, egress);
    let Ok(pair) = ProtocolTransform::global().bind(ingress, egress) else {
        return false;
    };
    pair.can_encode_request(request)
}

pub fn encode_request(
    egress_protocol: &str,
    mut request: AiRequest,
    options: Option<&Value>,
) -> Result<EncodedRequest, CodecError> {
    let egress = resolve_endpoint(egress_protocol)?;
    request.normalize_parameters();
    let capability = options
        .and_then(|options| options.get("mid_conversation_system"))
        .map(serde::Deserialize::deserialize)
        .transpose()
        .map_err(|error| CodecError::invalid(format!("invalid mid_conversation_system: {error}")))?
        .unwrap_or_default();
    match egress.protocol {
        Protocol::AnthropicMessages => {
            stravia_protocol_codec::codec::anthropic::messages::encoder::apply_instruction_capability(
                &mut request, capability,
            ).map_err(CodecError::invalid)?;
        }
        // Gemini 自行恢复重放边界后再投影，不能提前改变角色。
        Protocol::GoogleGemini => {}
        _ => project_instructions(&mut request, capability)?,
    }
    if include_input_gaps(options) && egress == OPEN_RESPONSES_2026_04_24 {
        let (encoded, gaps) = OpenResponses20260424
            .encode_request_with_input_gaps(request)
            .map_err(map_transform_error)?;
        return Ok(EncodedRequest {
            path: encoded.path,
            headers: headers_to_pairs(&encoded.headers),
            body: encoded.body,
            metadata: Some(json!({ "input_gaps": gaps })),
        });
    }
    let ingress = resolved_ingress(&request, egress);
    // 已授权目标 profile 的临时投影，不把供应商开关放回入口参数。
    let controls: Vec<(&str, Value)> = if egress.protocol == Protocol::OpenAICompatible {
        OPENAI_COMPATIBLE_THINKING_EGRESS_KEYS
            .iter()
            .filter_map(|key| {
                request
                    .meta
                    .vendor
                    .egress
                    .remove(*key)
                    .map(|value| (*key, value))
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut encoded = ProtocolTransform::global()
        .bind(ingress, egress)
        .and_then(|pair| pair.encode_request(request))
        .map_err(map_transform_error)?;
    if let Some(body) = encoded.body.as_object_mut() {
        for (key, value) in controls {
            body.insert(key.into(), value);
        }
    }
    Ok(EncodedRequest {
        path: encoded.path,
        headers: headers_to_pairs(&encoded.headers),
        body: encoded.body,
        metadata: None,
    })
}

pub fn decode_response(
    egress_protocol: &str,
    body: &[u8],
    options: Option<&Value>,
) -> Result<AiResponse, CodecError> {
    let endpoint = resolve_endpoint(egress_protocol)?;
    let value: Value = serde_json::from_slice(body).map_err(|error| CodecError {
        code: "server-error".into(),
        message: format!("upstream returned invalid JSON: {error}"),
        model_error_kind: None,
        raw_error: None,
    })?;
    if endpoint == OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1
        && let Some(field) = response_reasoning_field(options)
    {
        let adapter = OpenAIChatCompletionsV1::with_response_reasoning_field(field);
        return ProtocolTransform::decode_response_with(&adapter, value)
            .map_err(map_response_transform_error);
    }
    let pair = ProtocolTransform::global()
        .bind(endpoint, endpoint)
        .map_err(map_response_transform_error)?;
    pair.decode_response(value)
        .map_err(map_response_transform_error)
}

pub struct HostStreamDecoder {
    stage: StreamDecodeStage,
}

impl HostStreamDecoder {
    pub fn open(egress_protocol: &str, options: Option<&Value>) -> Result<Self, CodecError> {
        let endpoint = resolve_endpoint(egress_protocol)?;
        let stage = if endpoint == OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1
            && let Some(field) = response_reasoning_field(options)
        {
            let adapter = OpenAIChatCompletionsV1::with_response_reasoning_field(field);
            ProtocolTransform::decode_stream_with(&adapter).map_err(map_response_transform_error)?
        } else {
            ProtocolTransform::global()
                .decode_stream(endpoint)
                .map_err(map_response_transform_error)?
        };
        Ok(Self { stage })
    }

    pub fn decode_chunk(&mut self, chunk: &[u8]) -> Result<Vec<AiStreamDelta>, CodecError> {
        self.stage
            .decode_chunk(chunk)
            .map_err(map_response_transform_error)
    }

    pub fn finish(&mut self) -> Result<Vec<AiStreamDelta>, CodecError> {
        self.stage.finish().map_err(map_response_transform_error)
    }
}

impl NativeStreamDecoder for HostStreamDecoder {
    fn decode_chunk_raw(&mut self, chunk: &[u8]) -> Result<Vec<DecodedDelta>, CodecError> {
        frame_deltas(HostStreamDecoder::decode_chunk(self, chunk)?)
    }

    fn finish_raw(&mut self) -> Result<Vec<DecodedDelta>, CodecError> {
        frame_deltas(HostStreamDecoder::finish(self)?)
    }
}

pub struct HostResponseAccumulator {
    inner: Option<StreamResponseAccumulator>,
}

impl HostResponseAccumulator {
    pub fn new() -> Self {
        Self {
            inner: Some(StreamResponseAccumulator::default()),
        }
    }

    pub fn push_deltas(&mut self, deltas: &[AiStreamDelta]) -> Result<(), CodecError> {
        let acc = self.inner.as_mut().ok_or_else(|| CodecError {
            code: "trapped".into(),
            message: "response accumulator already finished".into(),
            model_error_kind: None,
            raw_error: None,
        })?;
        for delta in deltas {
            acc.apply(delta);
        }
        Ok(())
    }

    pub fn push_raw_deltas(&mut self, deltas: &[Vec<u8>]) -> Result<(), CodecError> {
        let acc = self.inner.as_mut().ok_or_else(|| CodecError {
            code: "trapped".into(),
            message: "response accumulator already finished".into(),
            model_error_kind: None,
            raw_error: None,
        })?;
        for bytes in deltas {
            let delta: AiStreamDelta = serde_json::from_slice(bytes).map_err(|err| CodecError {
                code: "invalid".into(),
                message: format!("invalid stream delta JSON: {err}"),
                model_error_kind: None,
                raw_error: None,
            })?;
            acc.apply(&delta);
        }
        Ok(())
    }

    pub fn finish(&mut self) -> Result<AiResponse, CodecError> {
        let acc = self.inner.take().ok_or_else(|| CodecError {
            code: "trapped".into(),
            message: "response accumulator already finished".into(),
            model_error_kind: None,
            raw_error: None,
        })?;
        Ok(acc.into_ai_response())
    }
}

impl Default for HostResponseAccumulator {
    fn default() -> Self {
        Self::new()
    }
}

impl NativeResponseAccumulator for HostResponseAccumulator {
    fn push_raw_deltas(&mut self, deltas: &[Vec<u8>]) -> Result<(), CodecError> {
        HostResponseAccumulator::push_raw_deltas(self, deltas)
    }

    fn finish_raw(mut self: Box<Self>) -> Result<Vec<u8>, CodecError> {
        let response = HostResponseAccumulator::finish(&mut self)?;
        serde_json::to_vec(&response).map_err(|err| CodecError {
            code: "trapped".into(),
            message: format!("failed to serialize AiResponse: {err}"),
            model_error_kind: None,
            raw_error: None,
        })
    }
}

pub fn parse_responses_compaction_stream(
    body: &[u8],
) -> Result<NativeCompactionResponse, CodecError> {
    stravia_protocol_codec::codec::compaction::parse_responses_compaction_stream(body).map_err(
        |error| {
            if let Some(upstream) = error.downcast_ref::<AiError>() {
                return CodecError {
                    code: "model-error".into(),
                    message: upstream.message.clone(),
                    model_error_kind: Some(ai_error_kind_wire(&upstream.kind).into()),
                    raw_error: upstream.raw.clone(),
                };
            }
            CodecError {
                code: "server-error".into(),
                message: error.to_string(),
                model_error_kind: None,
                raw_error: None,
            }
        },
    )
}

pub fn prepare_responses_compaction_request(request: &mut AiRequest) {
    stravia_protocol_codec::codec::compaction::prepare_responses_compaction_request(request);
}

pub fn native_compaction_requested(request: &AiRequest) -> bool {
    stravia_protocol_codec::codec::compaction::native_compaction_requested(request)
}

pub fn normalize_request_tool_results(request: &mut AiRequest) {
    stravia_protocol_codec::codec::tool_correlation::normalize_request_tool_results(request);
}

fn project_instructions(
    request: &mut AiRequest,
    capability: MidConversationSystem,
) -> Result<(), CodecError> {
    stravia_protocol_contract::protocol::ir::instructions::apply_instruction_capability(
        &mut request.items,
        capability,
    )
    .map_err(CodecError::invalid)?;
    Ok(())
}

pub fn prune_request(
    egress_protocol: &str,
    capabilities: &EndpointCapabilities,
    request: &mut AiRequest,
) -> Result<(), CodecError> {
    let endpoint = ProtocolEndpoint::from_identifier(egress_protocol)
        .or_else(|| ProtocolRegistry::global().resolve_alias(egress_protocol))
        .ok_or_else(|| CodecError {
            code: "unsupported".into(),
            message: format!("unsupported protocol endpoint `{egress_protocol}`"),
            model_error_kind: None,
            raw_error: None,
        })?;
    project_instructions(request, capabilities.mid_conversation_system)?;
    ProtocolTransform::prune_request_for(endpoint, capabilities, request);
    Ok(())
}

pub fn normalize_response_reasoning(response: &mut AiResponse) {
    stravia_protocol_codec::codec::reasoning::normalize_response_reasoning(response);
}

pub(crate) struct HostCodecBackend;

impl NativeCodecBackend for HostCodecBackend {
    fn resolve_protocol(&self, protocol: &str) -> Option<ProtocolEndpointInfo> {
        resolve_protocol(protocol)
    }

    fn can_encode_request(&self, egress_protocol: &str, request: &AiRequest) -> bool {
        can_encode_request(egress_protocol, request)
    }

    fn encode_request_with_options(
        &self,
        egress_protocol: &str,
        request: &AiRequest,
        options: Option<&Value>,
    ) -> Result<EncodedRequest, CodecError> {
        encode_request(egress_protocol, request.clone(), options)
    }

    fn decode_response_raw(
        &self,
        egress_protocol: &str,
        body: &[u8],
        options: Option<&Value>,
    ) -> Result<Vec<u8>, CodecError> {
        let response = decode_response(egress_protocol, body, options)?;
        serde_json::to_vec(&response).map_err(|err| CodecError {
            code: "trapped".into(),
            message: format!("failed to serialize AiResponse: {err}"),
            model_error_kind: None,
            raw_error: None,
        })
    }

    fn open_stream_decoder(
        &self,
        egress_protocol: &str,
        options: Option<&Value>,
    ) -> Result<Box<dyn NativeStreamDecoder>, CodecError> {
        HostStreamDecoder::open(egress_protocol, options).map(|d| Box::new(d) as _)
    }

    fn open_accumulator(&self) -> Result<Box<dyn NativeResponseAccumulator>, CodecError> {
        Ok(Box::new(HostResponseAccumulator::new()))
    }

    fn parse_responses_compaction_stream(
        &self,
        body: &[u8],
    ) -> Result<NativeCompactionResponse, CodecError> {
        parse_responses_compaction_stream(body)
    }

    fn prepare_responses_compaction_request(
        &self,
        request: &mut AiRequest,
    ) -> Result<(), CodecError> {
        prepare_responses_compaction_request(request);
        Ok(())
    }

    fn native_compaction_requested(&self, request: &AiRequest) -> bool {
        native_compaction_requested(request)
    }

    fn normalize_request_tool_results(&self, request: &mut AiRequest) -> Result<(), CodecError> {
        normalize_request_tool_results(request);
        Ok(())
    }

    fn prune_request(
        &self,
        egress_protocol: &str,
        capabilities: &EndpointCapabilities,
        request: &mut AiRequest,
    ) -> Result<(), CodecError> {
        prune_request(egress_protocol, capabilities, request)
    }

    fn normalize_response_reasoning(&self, response: &mut AiResponse) -> Result<(), CodecError> {
        normalize_response_reasoning(response);
        Ok(())
    }
}
