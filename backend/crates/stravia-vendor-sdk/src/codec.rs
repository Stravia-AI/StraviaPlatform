//! Host-native canonical protocol codec, streaming decoder, and response accumulator.
//!
//! On `wasm32`, core protocol-agnostic calls invoke `stravia:codec/transform@1.0.0`
//! and Open Responses compaction helpers invoke `stravia:codec/open-responses@1.0.0`.
//! On native targets (unit tests), calls dispatch to a registered
//! [`NativeCodecBackend`] supplied by `stravia-vendor-platform`.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use stravia_protocol_contract::protocol::ids::{
    EndpointCapabilities, MidConversationSystem, OPEN_RESPONSES_2026_04_24, StreamCaps,
    VendorFieldPolicy,
};
use stravia_protocol_contract::protocol::ir::{
    AiError, AiErrorKind, AiRequest, AiResponse, AiStreamDelta, NativeCompactionResponse,
};

use crate::guest::{ErrorKind, ModelErrorKind, PluginError};

mod bindings {
    wit_bindgen::generate!({
        world: "codec-imports",
        path: "wit",
        with: {
            "stravia:net/types@1.1.0": crate::bindings::stravia::net::types,
            "stravia:net/http@1.1.0": crate::bindings::stravia::net::http,
            "stravia:net/websocket@1.1.0": crate::bindings::stravia::net::websocket,
        },
        generate_all,
    });
}

// 直接取生成 world 的元数据，保持 WIT 为唯一来源；由最终 guest 在编译期嵌入。
#[cfg(target_arch = "wasm32")]
pub(crate) const IMPORT_COMPONENT_TYPE: [u8; bindings::__WIT_BINDGEN_COMPONENT_TYPE.len()] =
    bindings::__WIT_BINDGEN_COMPONENT_TYPE;

/// Encoded upstream HTTP request returned by the host protocol codec.
#[derive(Debug, Clone)]
pub struct EncodedRequest<B = Value> {
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: B,
    /// Optional JSON object carrying protocol- or option-specific metadata
    /// (e.g. `{"input_gaps": [...]}` when requested via `encode_request_with_options`).
    pub metadata: Option<Value>,
}

/// Keep the host codec's serialized body until a guest actually needs to edit it.
pub enum EncodedBody {
    Wire(Vec<u8>),
    Json(Value),
}

impl EncodedBody {
    pub fn into_json(self) -> Result<Value, CodecError> {
        match self {
            Self::Json(value) => Ok(value),
            Self::Wire(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| CodecError::invalid(format!("invalid encoded request body: {e}"))),
        }
    }
}

impl<B> EncodedRequest<B> {
    pub fn map_body<T>(self, map: impl FnOnce(B) -> T) -> EncodedRequest<T> {
        EncodedRequest {
            path: self.path,
            headers: self.headers,
            body: map(self.body),
            metadata: self.metadata,
        }
    }
}

impl EncodedRequest<EncodedBody> {
    pub fn into_json(self) -> Result<EncodedRequest, CodecError> {
        let EncodedRequest {
            path,
            headers,
            metadata,
            body,
        } = self;
        let body = body.into_json()?;
        Ok(EncodedRequest {
            path,
            headers,
            metadata,
            body,
        })
    }
}

/// Framed canonical stream delta returned by the host wire decoder.
///
/// Guests that do not inspect a delta can forward `payload` opaquely to
/// [`ResponseAccumulator::push_raw_deltas`] and [`crate::GuestHost::emit_raw_delta`]
/// without deserializing future `AiStreamDelta` variants.
#[derive(Debug, Clone)]
pub struct DecodedDelta {
    /// Canonical `snake_case` `AiStreamDelta` discriminant tag (e.g. `"text_delta"`).
    pub kind: String,
    /// Serialized `AiStreamDelta` JSON bytes projected for the guest's canonical format.
    pub payload: Vec<u8>,
}

impl DecodedDelta {
    /// Deserialize this framed delta into a typed [`AiStreamDelta`].
    pub fn decode(&self) -> Result<AiStreamDelta, CodecError> {
        serde_json::from_slice(&self.payload)
            .map_err(|e| CodecError::invalid(format!("invalid stream delta JSON: {e}")))
    }
}

/// Protocol endpoint metadata resolved by the host protocol registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolEndpointInfo {
    pub protocol: String,
    pub default_path: String,
}

/// Structured codec failure returned by host protocol operations.
#[derive(Debug, Clone)]
pub struct CodecError {
    pub code: String,
    pub message: String,
    pub model_error_kind: Option<String>,
    pub raw_error: Option<Value>,
}

impl std::fmt::Display for CodecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CodecError {}

impl CodecError {
    /// Stable model-error classification carried by the existing WIT Other variant.
    pub const PROTOCOL_VIOLATION: &'static str = "protocol-violation";
    pub fn invalid(message: impl Into<String>) -> Self {
        Self {
            code: "invalid".into(),
            message: message.into(),
            model_error_kind: None,
            raw_error: None,
        }
    }

    /// Map a request-encoding codec failure to a canonical [`PluginError`].
    pub fn into_request_plugin_error(self) -> PluginError {
        let kind = match self.code.as_str() {
            "unsupported" => ErrorKind::Unsupported,
            "invalid" => ErrorKind::Invalid,
            "resource-exhausted" => ErrorKind::ResourceExhausted,
            _ => ErrorKind::Trapped,
        };
        PluginError {
            kind,
            message: self.message,
            upstream_status: None,
        }
    }

    /// Map a response-decoding codec failure to a canonical [`PluginError`].
    pub fn into_response_plugin_error(self) -> PluginError {
        let kind = match self.code.as_str() {
            "unsupported" => ErrorKind::Unsupported,
            "resource-exhausted" => ErrorKind::ResourceExhausted,
            "invalid" | "invalid-response" | "server-error" => {
                ErrorKind::upstream(Some(AiErrorKind::ServerError), None)
            }
            "model-error" => {
                let model_kind = self
                    .model_error_kind
                    .as_deref()
                    .map(parse_model_error_kind)
                    .unwrap_or(ModelErrorKind::ServerError);
                ErrorKind::Upstream(crate::UpstreamFailure {
                    model_error_kind: Some(model_kind),
                    retry_after_milliseconds: None,
                    transport_failure: None,
                })
            }
            _ => ErrorKind::Trapped,
        };
        PluginError {
            kind,
            message: self.message,
            upstream_status: None,
        }
    }

    pub fn is_protocol_violation(&self) -> bool {
        self.code == "model-error"
            && self.model_error_kind.as_deref() == Some(Self::PROTOCOL_VIOLATION)
    }

    /// Reconstruct a typed [`AiError`] when the codec reported an upstream model error.
    pub fn as_upstream_ai_error(&self) -> Option<AiError> {
        if self.code != "model-error" {
            return None;
        }
        let kind = self
            .model_error_kind
            .as_deref()
            .map(parse_ai_error_kind)
            .unwrap_or(AiErrorKind::ServerError);
        let mut error = AiError::new(kind, self.message.clone());
        if let Some(raw) = &self.raw_error {
            error = error.with_raw(raw.clone());
        }
        Some(error)
    }
}

pub(crate) fn parse_model_error_kind(s: &str) -> ModelErrorKind {
    match s {
        "authentication-error" | "authentication_error" => ModelErrorKind::AuthenticationError,
        "authorization-error" | "authorization_error" => ModelErrorKind::AuthorizationError,
        "not-found-error" | "not_found_error" => ModelErrorKind::NotFoundError,
        "rate-limit-error" | "rate_limit_error" => ModelErrorKind::RateLimitError,
        "quota-exceeded" | "quota_exceeded" => ModelErrorKind::QuotaExceeded,
        "invalid-request" | "invalid_request" => ModelErrorKind::InvalidRequest,
        "server-error" | "server_error" => ModelErrorKind::ServerError,
        "service-unavailable" | "service_unavailable" => ModelErrorKind::ServiceUnavailable,
        "timeout" => ModelErrorKind::Timeout,
        "content-filtered" | "content_filtered" => ModelErrorKind::ContentFiltered,
        "context-length-exceeded" | "context_length_exceeded" => {
            ModelErrorKind::ContextLengthExceeded
        }
        "model-not-available" | "model_not_available" => ModelErrorKind::ModelNotAvailable,
        "stream-mid-error" | "stream_mid_error" => ModelErrorKind::StreamMidError,
        "unexpected-eof" | "unexpected_eof" => ModelErrorKind::UnexpectedEof,
        "unknown" => ModelErrorKind::Unknown,
        other => ModelErrorKind::Other(other.into()),
    }
}

fn parse_ai_error_kind(s: &str) -> AiErrorKind {
    match s {
        "authentication-error" | "authentication_error" => AiErrorKind::AuthenticationError,
        "authorization-error" | "authorization_error" => AiErrorKind::AuthorizationError,
        "not-found-error" | "not_found_error" => AiErrorKind::NotFoundError,
        "rate-limit-error" | "rate_limit_error" => AiErrorKind::RateLimitError,
        "quota-exceeded" | "quota_exceeded" => AiErrorKind::QuotaExceeded,
        "invalid-request" | "invalid_request" => AiErrorKind::InvalidRequest,
        "server-error" | "server_error" => AiErrorKind::ServerError,
        "service-unavailable" | "service_unavailable" => AiErrorKind::ServiceUnavailable,
        "timeout" => AiErrorKind::Timeout,
        "content-filtered" | "content_filtered" => AiErrorKind::ContentFiltered,
        "context-length-exceeded" | "context_length_exceeded" => AiErrorKind::ContextLengthExceeded,
        "model-not-available" | "model_not_available" => AiErrorKind::ModelNotAvailable,
        "stream-mid-error" | "stream_mid_error" => AiErrorKind::StreamMidError,
        "unexpected-eof" | "unexpected_eof" => AiErrorKind::UnexpectedEof,
        _ => AiErrorKind::Unknown,
    }
}

/// Serializable representation of [`EndpointCapabilities`] for host-side `prune_request`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EndpointCapabilitiesSpec {
    #[serde(default)]
    pub streaming: bool,
    #[serde(default)]
    pub tools: bool,
    #[serde(default)]
    pub reasoning: bool,
    #[serde(default)]
    pub override_model_in_body: bool,
    #[serde(default)]
    pub multimodal: bool,
    #[serde(default)]
    pub structured_output: bool,
    #[serde(default)]
    pub function_calling: bool,
    #[serde(default)]
    pub parallel_tool_calls: bool,
    #[serde(default)]
    pub extended_reasoning: bool,
    #[serde(default)]
    pub deterministic_seed: bool,
    #[serde(default)]
    pub server_sent_events: bool,
    #[serde(default)]
    pub usage_in_stream: bool,
    #[serde(default)]
    pub requires_stream_flag: bool,
    #[serde(default)]
    pub unknown_field_policy: String,
    #[serde(default)]
    pub mid_conversation_system: MidConversationSystem,
}

impl From<&EndpointCapabilities> for EndpointCapabilitiesSpec {
    fn from(caps: &EndpointCapabilities) -> Self {
        let policy = match caps.unknown_field_policy {
            VendorFieldPolicy::Supported => "supported",
            VendorFieldPolicy::Drop => "drop",
            VendorFieldPolicy::Unknown => "unknown",
        };
        Self {
            streaming: caps.streaming,
            tools: caps.tools,
            reasoning: caps.reasoning,
            override_model_in_body: caps.override_model_in_body,
            multimodal: caps.multimodal,
            structured_output: caps.structured_output,
            function_calling: caps.function_calling,
            parallel_tool_calls: caps.parallel_tool_calls,
            extended_reasoning: caps.extended_reasoning,
            deterministic_seed: caps.deterministic_seed,
            server_sent_events: caps.stream.server_sent_events,
            usage_in_stream: caps.stream.usage_in_stream,
            requires_stream_flag: caps.stream.requires_stream_flag,
            unknown_field_policy: policy.into(),
            mid_conversation_system: caps.mid_conversation_system,
        }
    }
}

impl EndpointCapabilitiesSpec {
    pub fn to_endpoint_capabilities(&self) -> EndpointCapabilities {
        let unknown_field_policy = match self.unknown_field_policy.as_str() {
            "supported" => VendorFieldPolicy::Supported,
            "unknown" => VendorFieldPolicy::Unknown,
            _ => VendorFieldPolicy::Drop,
        };
        EndpointCapabilities {
            streaming: self.streaming,
            tools: self.tools,
            reasoning: self.reasoning,
            override_model_in_body: self.override_model_in_body,
            ingress_routes: &[],
            multimodal: self.multimodal,
            structured_output: self.structured_output,
            function_calling: self.function_calling,
            parallel_tool_calls: self.parallel_tool_calls,
            extended_reasoning: self.extended_reasoning,
            deterministic_seed: self.deterministic_seed,
            stream: StreamCaps {
                server_sent_events: self.server_sent_events,
                usage_in_stream: self.usage_in_stream,
                requires_stream_flag: self.requires_stream_flag,
            },
            unknown_field_policy,
            mid_conversation_system: self.mid_conversation_system,
        }
    }
}

pub(crate) use bindings::stravia::inference::http as inference_http;
pub use inference_http::Continuation as ResponseContinuation;

#[derive(Debug, Clone)]
pub struct RequestHandle(pub(crate) u64);

pub struct BodyHandle(pub(crate) u64);

/// Bounded instructions only. Target capabilities and session metadata stay in the
/// operation's provider snapshot, never in a second guest copy of the history.
#[derive(Default, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EncodePatch {
    pub mid_conversation_system: MidConversationSystem,
    /// Replace the canonical session when the route has an explicit identity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<stravia_protocol_contract::protocol::ir::SessionParameters>,
    /// Merge route-resolved vendor settings before target legalization.
    #[serde(skip_serializing_if = "serde_json::Map::is_empty")]
    pub egress: serde_json::Map<String, Value>,
    /// Apply the provider snapshot's hard output limit, compatibility gates,
    /// advertised sampling extensions and official-origin wire rules.
    pub target_controls: bool,
    pub project_agent_messages: bool,
    /// Fill an absent prompt_cache_key only when store is explicitly false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unstored_prompt_cache_key: Option<String>,
    pub compatible_thinking: bool,
    pub anthropic_metadata: bool,
    /// Pre-codec adjustment selected by the guest adapter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adjustment: Option<RequestAdjustment>,
    pub remove_sampling_params: bool,
    pub remove_penalty_and_stop_params: bool,
    pub reasoning_field: Option<ReasoningField>,
    pub ensure_reasoning_field: bool,
    pub imported_tool_history: bool,
    /// Frame response.create without stream or background, retaining the
    /// continuation id for the connection's tip check.
    pub responses_websocket: bool,
    pub include_input_gaps: bool,
    /// Small top-level wire edits, applied before framing.
    pub remove: Vec<String>,
    pub set: serde_json::Map<String, Value>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestAdjustment {
    AnthropicDisplay,
    OmitTools,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningField {
    Reasoning,
    ReasoningContent,
}

pub struct PreparedInference {
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: BodyHandle,
    pub native_compaction: bool,
}

impl RequestHandle {
    pub fn read(self) -> Result<AiRequest, PluginError> {
        crate::guest::decode_request(&crate::envelope::raw_payload(inference_http::read(self.0)))
    }

    pub fn encode_from_handle(
        self,
        model: &str,
        output_limit: Option<u32>,
        patch: &EncodePatch,
    ) -> Result<PreparedInference, PluginError> {
        let options = serde_json::to_vec(patch).map_err(|_| {
            CodecError::invalid("invalid inference patch").into_request_plugin_error()
        })?;
        let raw = inference_http::encode_from_handle(self.0, model, output_limit, &options)
            .map_err(|err| map_err(err).into_request_plugin_error())?;
        Ok(PreparedInference {
            path: raw.path,
            headers: raw.headers,
            body: BodyHandle(raw.body),
            native_compaction: raw.native_compaction,
        })
    }
}

fn map_err(err: bindings::stravia::codec::transform::CodecError) -> CodecError {
    let raw_error = err
        .raw_error
        .as_deref()
        .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok());
    CodecError {
        code: err.code,
        message: err.message,
        model_error_kind: err.model_error_kind,
        raw_error,
    }
}

// ── Wasm32 implementation (direct WIT imports) ───────────────────────────────

#[cfg(target_arch = "wasm32")]
mod imp {
    use super::*;
    use bindings::stravia::codec::{open_responses, transform};

    fn decode_encoded_request(
        raw: transform::EncodedRequest,
    ) -> Result<EncodedRequest<EncodedBody>, CodecError> {
        let body = EncodedBody::Wire(raw.body);
        let metadata = raw
            .metadata_json
            .as_deref()
            .map(serde_json::from_slice::<Value>)
            .transpose()
            .map_err(|e| CodecError::invalid(format!("invalid encoded request metadata: {e}")))?;
        Ok(EncodedRequest {
            path: raw.path,
            headers: raw.headers,
            body,
            metadata,
        })
    }

    fn map_deltas(raw: Vec<transform::DecodedDelta>) -> Vec<DecodedDelta> {
        raw.into_iter()
            .map(|delta| DecodedDelta {
                kind: delta.kind,
                payload: delta.payload,
            })
            .collect()
    }

    pub struct StreamDecoder(transform::StreamDecoder);

    impl StreamDecoder {
        pub fn decode_chunk_raw(&mut self, chunk: &[u8]) -> Result<Vec<DecodedDelta>, CodecError> {
            self.0.decode_chunk(chunk).map(map_deltas).map_err(map_err)
        }

        pub fn finish_raw(&mut self) -> Result<Vec<DecodedDelta>, CodecError> {
            self.0.finish().map(map_deltas).map_err(map_err)
        }

        pub fn decode_chunk(&mut self, chunk: &[u8]) -> Result<Vec<AiStreamDelta>, CodecError> {
            self.decode_chunk_raw(chunk)?
                .into_iter()
                .map(|delta| delta.decode())
                .collect()
        }

        pub fn finish(&mut self) -> Result<Vec<AiStreamDelta>, CodecError> {
            self.finish_raw()?
                .into_iter()
                .map(|delta| delta.decode())
                .collect()
        }
    }

    pub struct ResponseAccumulator(transform::ResponseAccumulator);

    impl ResponseAccumulator {
        pub fn open() -> Result<Self, CodecError> {
            transform::open_accumulator().map(Self).map_err(map_err)
        }

        pub fn push_raw_deltas(&mut self, deltas: &[Vec<u8>]) -> Result<(), CodecError> {
            if deltas.is_empty() {
                return Ok(());
            }
            self.0.push_raw_deltas(deltas).map_err(map_err)
        }

        pub fn push_deltas(&mut self, deltas: &[AiStreamDelta]) -> Result<(), CodecError> {
            if deltas.is_empty() {
                return Ok(());
            }
            let encoded = deltas
                .iter()
                .map(|delta| {
                    serde_json::to_vec(delta)
                        .map_err(|e| CodecError::invalid(format!("failed to serialize delta: {e}")))
                })
                .collect::<Result<Vec<_>, _>>()?;
            self.0.push_raw_deltas(&encoded).map_err(map_err)
        }

        pub fn apply(&mut self, delta: &AiStreamDelta) -> Result<(), CodecError> {
            self.push_deltas(std::slice::from_ref(delta))
        }

        pub fn finish_raw(self) -> Result<Vec<u8>, CodecError> {
            self.0.finish().map_err(map_err)
        }

        pub fn finish(self) -> Result<AiResponse, CodecError> {
            let bytes = self.finish_raw()?;
            serde_json::from_slice(&bytes)
                .map_err(|e| CodecError::invalid(format!("invalid accumulated AiResponse: {e}")))
        }
    }

    pub fn resolve_protocol(protocol: &str) -> Option<ProtocolEndpointInfo> {
        transform::resolve_protocol(protocol).map(|info| ProtocolEndpointInfo {
            protocol: info.protocol,
            default_path: info.default_path,
        })
    }

    pub fn can_encode_request(egress_protocol: &str, request: &AiRequest) -> bool {
        let Ok(bytes) = stravia_protocol_contract::json::to_vec(request) else {
            return false;
        };
        transform::can_encode_request(egress_protocol, &bytes)
    }

    pub fn encode_request_with_options(
        egress_protocol: &str,
        request: &AiRequest,
        options: Option<&Value>,
    ) -> Result<EncodedRequest, CodecError> {
        encode_deferred(egress_protocol, request, options)?.into_json()
    }

    pub(super) fn encode_deferred(
        egress_protocol: &str,
        request: &AiRequest,
        options: Option<&Value>,
    ) -> Result<EncodedRequest<EncodedBody>, CodecError> {
        let bytes = stravia_protocol_contract::json::to_vec(request)
            .map_err(|e| CodecError::invalid(format!("failed to serialize AiRequest: {e}")))?;
        let opts_bytes = options.map(serde_json::to_vec).transpose().map_err(|e| {
            CodecError::invalid(format!("failed to serialize encoder options: {e}"))
        })?;
        let raw = transform::encode_request(egress_protocol, &bytes, opts_bytes.as_deref())
            .map_err(map_err)?;
        decode_encoded_request(raw)
    }

    pub fn decode_response_raw(
        egress_protocol: &str,
        body: &[u8],
        options: Option<&Value>,
    ) -> Result<Vec<u8>, CodecError> {
        let opts_bytes = options.map(serde_json::to_vec).transpose().map_err(|e| {
            CodecError::invalid(format!("failed to serialize decoder options: {e}"))
        })?;
        transform::decode_response(egress_protocol, body, opts_bytes.as_deref()).map_err(map_err)
    }

    pub fn open_stream_decoder(
        egress_protocol: &str,
        options: Option<&Value>,
    ) -> Result<StreamDecoder, CodecError> {
        let opts_bytes = options.map(serde_json::to_vec).transpose().map_err(|e| {
            CodecError::invalid(format!("failed to serialize decoder options: {e}"))
        })?;
        transform::open_stream_decoder(egress_protocol, opts_bytes.as_deref())
            .map(StreamDecoder)
            .map_err(map_err)
    }

    pub fn parse_responses_compaction_stream(
        body: &[u8],
    ) -> Result<NativeCompactionResponse, CodecError> {
        let bytes = open_responses::parse_compaction_stream(body).map_err(map_err)?;
        serde_json::from_slice(&bytes)
            .map_err(|e| CodecError::invalid(format!("invalid compaction response JSON: {e}")))
    }

    pub fn prepare_responses_compaction_request(request: &mut AiRequest) -> Result<(), CodecError> {
        let bytes = stravia_protocol_contract::json::to_vec(request)
            .map_err(|e| CodecError::invalid(format!("failed to serialize AiRequest: {e}")))?;
        let updated = open_responses::prepare_compaction_request(&bytes).map_err(map_err)?;
        *request = serde_json::from_slice(&updated)
            .map_err(|e| CodecError::invalid(format!("invalid updated AiRequest JSON: {e}")))?;
        Ok(())
    }

    pub fn native_compaction_requested(request: &AiRequest) -> bool {
        let Ok(bytes) = stravia_protocol_contract::json::to_vec(request) else {
            return false;
        };
        open_responses::compaction_requested(&bytes)
    }

    pub fn normalize_request_tool_results(request: &mut AiRequest) -> Result<(), CodecError> {
        let bytes = stravia_protocol_contract::json::to_vec(request)
            .map_err(|e| CodecError::invalid(format!("failed to serialize AiRequest: {e}")))?;
        let updated = transform::normalize_request_tool_results(&bytes).map_err(map_err)?;
        *request = serde_json::from_slice(&updated)
            .map_err(|e| CodecError::invalid(format!("invalid normalized AiRequest JSON: {e}")))?;
        Ok(())
    }

    pub fn prune_request(
        egress_protocol: &str,
        capabilities: &EndpointCapabilities,
        request: &mut AiRequest,
    ) -> Result<(), CodecError> {
        let caps_bytes = serde_json::to_vec(&EndpointCapabilitiesSpec::from(capabilities))
            .map_err(|e| CodecError::invalid(format!("failed to serialize capabilities: {e}")))?;
        let req_bytes = stravia_protocol_contract::json::to_vec(request)
            .map_err(|e| CodecError::invalid(format!("failed to serialize AiRequest: {e}")))?;
        let updated =
            transform::prune_request(egress_protocol, &caps_bytes, &req_bytes).map_err(map_err)?;
        *request = serde_json::from_slice(&updated)
            .map_err(|e| CodecError::invalid(format!("invalid pruned AiRequest JSON: {e}")))?;
        Ok(())
    }

    pub fn normalize_response_reasoning(response: &mut AiResponse) -> Result<(), CodecError> {
        let bytes = serde_json::to_vec(response)
            .map_err(|e| CodecError::invalid(format!("failed to serialize AiResponse: {e}")))?;
        let updated = transform::normalize_response_reasoning(&bytes).map_err(map_err)?;
        *response = serde_json::from_slice(&updated)
            .map_err(|e| CodecError::invalid(format!("invalid normalized AiResponse JSON: {e}")))?;
        Ok(())
    }
}

// ── Native host implementation (for unit tests outside wasm32) ───────────────

#[cfg(not(target_arch = "wasm32"))]
mod imp {
    use std::sync::OnceLock;

    use super::*;

    pub trait NativeStreamDecoder: Send {
        fn decode_chunk_raw(&mut self, chunk: &[u8]) -> Result<Vec<DecodedDelta>, CodecError>;
        fn finish_raw(&mut self) -> Result<Vec<DecodedDelta>, CodecError>;
    }

    pub trait NativeResponseAccumulator: Send {
        fn push_raw_deltas(&mut self, deltas: &[Vec<u8>]) -> Result<(), CodecError>;
        fn finish_raw(self: Box<Self>) -> Result<Vec<u8>, CodecError>;
    }

    pub trait NativeCodecBackend: Send + Sync {
        fn resolve_protocol(&self, protocol: &str) -> Option<ProtocolEndpointInfo>;
        fn can_encode_request(&self, egress_protocol: &str, request: &AiRequest) -> bool;
        fn encode_request_with_options(
            &self,
            egress_protocol: &str,
            request: &AiRequest,
            options: Option<&Value>,
        ) -> Result<EncodedRequest, CodecError>;
        fn decode_response_raw(
            &self,
            egress_protocol: &str,
            body: &[u8],
            options: Option<&Value>,
        ) -> Result<Vec<u8>, CodecError>;
        fn open_stream_decoder(
            &self,
            egress_protocol: &str,
            options: Option<&Value>,
        ) -> Result<Box<dyn NativeStreamDecoder>, CodecError>;
        fn open_accumulator(&self) -> Result<Box<dyn NativeResponseAccumulator>, CodecError>;
        fn parse_responses_compaction_stream(
            &self,
            body: &[u8],
        ) -> Result<NativeCompactionResponse, CodecError>;
        fn prepare_responses_compaction_request(
            &self,
            request: &mut AiRequest,
        ) -> Result<(), CodecError>;
        fn native_compaction_requested(&self, request: &AiRequest) -> bool;
        fn normalize_request_tool_results(&self, request: &mut AiRequest)
        -> Result<(), CodecError>;
        fn prune_request(
            &self,
            egress_protocol: &str,
            capabilities: &EndpointCapabilities,
            request: &mut AiRequest,
        ) -> Result<(), CodecError>;
        fn normalize_response_reasoning(&self, response: &mut AiResponse)
        -> Result<(), CodecError>;
    }

    static BACKEND: OnceLock<&'static dyn NativeCodecBackend> = OnceLock::new();

    pub fn register_native_codec_backend(backend: &'static dyn NativeCodecBackend) {
        let _ = BACKEND.set(backend);
    }

    fn backend() -> &'static dyn NativeCodecBackend {
        *BACKEND.get().expect(
            "stravia-vendor-sdk native codec backend not registered; \
             call via stravia_vendor_common or register stravia_vendor_platform in native tests",
        )
    }

    pub struct StreamDecoder(Box<dyn NativeStreamDecoder>);

    impl StreamDecoder {
        pub fn decode_chunk_raw(&mut self, chunk: &[u8]) -> Result<Vec<DecodedDelta>, CodecError> {
            self.0.decode_chunk_raw(chunk)
        }

        pub fn finish_raw(&mut self) -> Result<Vec<DecodedDelta>, CodecError> {
            self.0.finish_raw()
        }

        pub fn decode_chunk(&mut self, chunk: &[u8]) -> Result<Vec<AiStreamDelta>, CodecError> {
            self.decode_chunk_raw(chunk)?
                .into_iter()
                .map(|delta| delta.decode())
                .collect()
        }

        pub fn finish(&mut self) -> Result<Vec<AiStreamDelta>, CodecError> {
            self.finish_raw()?
                .into_iter()
                .map(|delta| delta.decode())
                .collect()
        }
    }

    pub struct ResponseAccumulator(Box<dyn NativeResponseAccumulator>);

    impl ResponseAccumulator {
        pub fn open() -> Result<Self, CodecError> {
            backend().open_accumulator().map(Self)
        }

        pub fn push_raw_deltas(&mut self, deltas: &[Vec<u8>]) -> Result<(), CodecError> {
            if deltas.is_empty() {
                return Ok(());
            }
            self.0.push_raw_deltas(deltas)
        }

        pub fn push_deltas(&mut self, deltas: &[AiStreamDelta]) -> Result<(), CodecError> {
            if deltas.is_empty() {
                return Ok(());
            }
            let encoded = deltas
                .iter()
                .map(|delta| {
                    serde_json::to_vec(delta)
                        .map_err(|e| CodecError::invalid(format!("failed to serialize delta: {e}")))
                })
                .collect::<Result<Vec<_>, _>>()?;
            self.0.push_raw_deltas(&encoded)
        }

        pub fn apply(&mut self, delta: &AiStreamDelta) -> Result<(), CodecError> {
            self.push_deltas(std::slice::from_ref(delta))
        }

        pub fn finish_raw(self) -> Result<Vec<u8>, CodecError> {
            self.0.finish_raw()
        }

        pub fn finish(self) -> Result<AiResponse, CodecError> {
            let bytes = self.finish_raw()?;
            serde_json::from_slice(&bytes)
                .map_err(|e| CodecError::invalid(format!("invalid accumulated AiResponse: {e}")))
        }
    }

    pub fn resolve_protocol(protocol: &str) -> Option<ProtocolEndpointInfo> {
        backend().resolve_protocol(protocol)
    }

    pub fn can_encode_request(egress_protocol: &str, request: &AiRequest) -> bool {
        backend().can_encode_request(egress_protocol, request)
    }

    pub fn encode_request_with_options(
        egress_protocol: &str,
        request: &AiRequest,
        options: Option<&Value>,
    ) -> Result<EncodedRequest, CodecError> {
        backend().encode_request_with_options(egress_protocol, request, options)
    }

    pub fn decode_response_raw(
        egress_protocol: &str,
        body: &[u8],
        options: Option<&Value>,
    ) -> Result<Vec<u8>, CodecError> {
        backend().decode_response_raw(egress_protocol, body, options)
    }

    pub fn open_stream_decoder(
        egress_protocol: &str,
        options: Option<&Value>,
    ) -> Result<StreamDecoder, CodecError> {
        backend()
            .open_stream_decoder(egress_protocol, options)
            .map(StreamDecoder)
    }

    pub fn parse_responses_compaction_stream(
        body: &[u8],
    ) -> Result<NativeCompactionResponse, CodecError> {
        backend().parse_responses_compaction_stream(body)
    }

    pub fn prepare_responses_compaction_request(request: &mut AiRequest) -> Result<(), CodecError> {
        backend().prepare_responses_compaction_request(request)
    }

    pub fn native_compaction_requested(request: &AiRequest) -> bool {
        backend().native_compaction_requested(request)
    }

    pub fn normalize_request_tool_results(request: &mut AiRequest) -> Result<(), CodecError> {
        backend().normalize_request_tool_results(request)
    }

    pub fn prune_request(
        egress_protocol: &str,
        capabilities: &EndpointCapabilities,
        request: &mut AiRequest,
    ) -> Result<(), CodecError> {
        backend().prune_request(egress_protocol, capabilities, request)
    }

    pub fn normalize_response_reasoning(response: &mut AiResponse) -> Result<(), CodecError> {
        backend().normalize_response_reasoning(response)
    }
}

pub use imp::*;

pub fn open_accumulator() -> Result<ResponseAccumulator, CodecError> {
    ResponseAccumulator::open()
}

pub fn encode_request(
    egress_protocol: &str,
    request: &AiRequest,
) -> Result<EncodedRequest, CodecError> {
    encode_request_with_options(egress_protocol, request, None)
}

pub fn encode_with_instruction_capability(
    protocol: &str,
    request: &AiRequest,
    capability: MidConversationSystem,
) -> Result<EncodedRequest, CodecError> {
    encode_deferred_with_instruction_capability(protocol, request, capability)?.into_json()
}

/// Like `encode_with_instruction_capability`, but allows forwarding unmodified HTTP bodies.
pub fn encode_deferred_with_instruction_capability(
    protocol: &str,
    request: &AiRequest,
    capability: MidConversationSystem,
) -> Result<EncodedRequest<EncodedBody>, CodecError> {
    let options = json!({ "mid_conversation_system": capability });
    #[cfg(target_arch = "wasm32")]
    return imp::encode_deferred(protocol, request, Some(&options));
    #[cfg(not(target_arch = "wasm32"))]
    encode_request_with_options(protocol, request, Some(&options))
        .map(|r| r.map_body(EncodedBody::Json))
}

pub fn encode_open_responses_with_gaps(
    request: &AiRequest,
    capability: MidConversationSystem,
) -> Result<(EncodedRequest, Vec<usize>), CodecError> {
    let options = json!({ "include_input_gaps": true, "mid_conversation_system": capability });
    let encoded = encode_request_with_options(
        &OPEN_RESPONSES_2026_04_24.to_string(),
        request,
        Some(&options),
    )?;
    let gaps = encoded
        .metadata
        .as_ref()
        .and_then(|meta| meta.get("input_gaps"))
        .map(|value| {
            serde_json::from_value::<Vec<usize>>(value.clone())
                .map_err(|e| CodecError::invalid(format!("invalid input_gaps metadata: {e}")))
        })
        .transpose()?
        .unwrap_or_default();
    Ok((encoded, gaps))
}

pub fn decode_response(
    egress_protocol: &str,
    body: &[u8],
    options: Option<&Value>,
) -> Result<AiResponse, CodecError> {
    let bytes = decode_response_raw(egress_protocol, body, options)?;
    serde_json::from_slice(&bytes)
        .map_err(|e| CodecError::invalid(format!("invalid decoded AiResponse JSON: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deferred_body_preserves_transport_fields_and_rejects_invalid_json_on_edit() {
        let encoded = EncodedRequest {
            path: "/messages".into(),
            headers: vec![("x-adapter".into(), "example".into())],
            body: json!({"text":"a\n\"b", "count":9007199254740993u64}),
            metadata: Some(json!({"input_gaps":[1]})),
        };
        let wire = encoded
            .clone()
            .map_body(|body| EncodedBody::Wire(serde_json::to_vec(&body).unwrap()));
        let decoded = wire.into_json().unwrap();
        assert_eq!(decoded.path, encoded.path);
        assert_eq!(decoded.headers, encoded.headers);
        assert_eq!(decoded.metadata, encoded.metadata);
        assert_eq!(decoded.body, encoded.body);
        assert_eq!(
            encoded
                .clone()
                .map_body(EncodedBody::Json)
                .into_json()
                .unwrap()
                .body,
            decoded.body
        );
        let invalid = encoded.map_body(|_| EncodedBody::Wire(b"{\"text\":".to_vec()));
        assert!(invalid.into_json().is_err());
    }

    #[test]
    fn response_codec_error_distinguishes_protocol_violation_from_retryable_server_error() {
        let protocol_err = CodecError {
            code: "model-error".into(),
            message: "protocol violation".into(),
            model_error_kind: Some(CodecError::PROTOCOL_VIOLATION.into()),
            raw_error: None,
        }
        .into_response_plugin_error();
        assert!(protocol_err.kind.is_protocol_violation());
        assert!(!ErrorKind::upstream(Some(AiErrorKind::Unknown), None).is_protocol_violation());
        assert_eq!(
            protocol_err.kind.model_error_kind(),
            Some(AiErrorKind::Unknown)
        );

        let server_err = CodecError {
            code: "server-error".into(),
            message: "invalid UTF-8".into(),
            model_error_kind: None,
            raw_error: None,
        }
        .into_response_plugin_error();
        assert_eq!(
            server_err.kind.model_error_kind(),
            Some(AiErrorKind::ServerError)
        );
    }
}
