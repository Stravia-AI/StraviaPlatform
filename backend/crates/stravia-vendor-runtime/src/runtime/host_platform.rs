//! Host implementations of `stravia:codec/{transform,open-responses}@1.0.0` and
//! `stravia:platform/{helpers,vendor-compat}@1.0.0` for `StoreState`.
//!
//! Every call is pure CPU computation bounded by payload limits, per-store
//! resource caps, and the operation's cooperative cancellation/deadline.
//! Host→guest canonical responses and stream deltas pass through
//! `request_compat` projection keyed by the loaded component's declared
//! `canonical_format_version`.

use serde_json::{Map, Value};
use stravia_protocol_contract::protocol::ir::{AiRequest, AiResponse};
use stravia_vendor_platform::{
    account, anthropic_thinking, catalog, codec, errors, gemini, plan, thinking, urls,
};
use stravia_vendor_sdk::codec::{CodecError, EndpointCapabilitiesSpec};
use stravia_vendor_sdk::net::Fields;
use stravia_vendor_sdk::platform::{
    AnthropicThinkingMathRequest, EvaluateAnthropicThinkingInput, NormalizeAnthropicThinkingInput,
};
use stravia_vendor_sdk::{
    DiscoveredModel, ErrorKind, ModelErrorKind, PluginError, ProviderSnapshot,
};
use wasmtime::component::Resource;

use crate::bindings::stravia::codec::{
    open_responses as wit_open_responses, transform as wit_codec,
};
use crate::bindings::stravia::platform::{
    helpers as wit_platform, vendor_compat as wit_vendor_compat,
};
use crate::host::{ResponseAccumulatorResource, StreamDecoderResource};
use crate::request_compat::{serialize_delta_for_guest, serialize_response_for_guest};
use crate::runtime::StoreState;

const MAX_CODEC_RESOURCES: usize = 16;
// 请求侧对齐 HTTP 入口（140 MiB）并留出 AiRequest 包装余量，避免 Bedrock 等
// 必须在 guest 内签名 body 的 eager 路径撞上更低的宿主 Codec 门禁。
const MAX_CODEC_REQUEST_PAYLOAD_BYTES: usize = 144 * 1024 * 1024;
const MAX_CODEC_RESPONSE_PAYLOAD_BYTES: usize = 32 * 1024 * 1024;
const MAX_PLATFORM_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;

fn codec_err(code: &str, message: impl Into<String>) -> wit_codec::CodecError {
    wit_codec::CodecError {
        code: code.into(),
        message: message.into(),
        model_error_kind: None,
        raw_error: None,
    }
}

fn to_wit_codec_error(err: CodecError) -> wit_codec::CodecError {
    let raw_error = err
        .raw_error
        .as_ref()
        .and_then(|value| serde_json::to_vec(value).ok());
    wit_codec::CodecError {
        code: err.code,
        message: err.message,
        model_error_kind: err.model_error_kind,
        raw_error,
    }
}

fn to_wit_encoded_request(
    encoded: stravia_vendor_sdk::codec::EncodedRequest,
) -> Result<wit_codec::EncodedRequest, wit_codec::CodecError> {
    let body = stravia_protocol_contract::json::to_vec(&encoded.body)
        .map_err(|e| codec_err("trapped", format!("failed to serialize encoded body: {e}")))?;
    let metadata_json = encoded
        .metadata
        .as_ref()
        .map(serde_json::to_vec)
        .transpose()
        .map_err(|e| {
            codec_err(
                "trapped",
                format!("failed to serialize encoded metadata: {e}"),
            )
        })?;
    Ok(wit_codec::EncodedRequest {
        path: encoded.path,
        headers: encoded.headers,
        body,
        metadata_json,
    })
}

fn to_wit_decoded_deltas(
    format_version: u32,
    deltas: Vec<stravia_protocol_contract::protocol::ir::AiStreamDelta>,
) -> Result<Vec<wit_codec::DecodedDelta>, wit_codec::CodecError> {
    deltas
        .into_iter()
        .map(|delta| {
            let kind = delta.wire_kind().to_owned();
            let payload = serialize_delta_for_guest(format_version, &delta)
                .map_err(|err| codec_err("trapped", err))?;
            Ok(wit_codec::DecodedDelta { kind, payload })
        })
        .collect()
}

fn check_codec_request_size(bytes: &[u8], label: &str) -> Result<(), wit_codec::CodecError> {
    if bytes.len() > MAX_CODEC_REQUEST_PAYLOAD_BYTES {
        return Err(codec_err(
            "resource-exhausted",
            format!(
                "{label} exceeds host codec request size limit ({} > {} bytes)",
                bytes.len(),
                MAX_CODEC_REQUEST_PAYLOAD_BYTES
            ),
        ));
    }
    Ok(())
}

fn check_codec_response_size(bytes: &[u8], label: &str) -> Result<(), wit_codec::CodecError> {
    if bytes.len() > MAX_CODEC_RESPONSE_PAYLOAD_BYTES {
        return Err(codec_err(
            "resource-exhausted",
            format!(
                "{label} exceeds host codec response size limit ({} > {} bytes)",
                bytes.len(),
                MAX_CODEC_RESPONSE_PAYLOAD_BYTES
            ),
        ));
    }
    Ok(())
}

fn check_platform_size(bytes: &[u8], label: &str) -> Result<(), wit_platform::PlatformError> {
    if bytes.len() > MAX_PLATFORM_PAYLOAD_BYTES {
        return Err(platform_err(
            "resource-exhausted",
            format!("{label} exceeds host platform size limit"),
        ));
    }
    Ok(())
}

fn platform_err(code: &str, message: impl Into<String>) -> wit_platform::PlatformError {
    wit_platform::PlatformError {
        code: code.into(),
        message: message.into(),
        upstream_status: None,
        model_error_kind: None,
        retry_after_millis: None,
        transport_failure: None,
    }
}

fn model_error_kind_wire(kind: &ModelErrorKind) -> String {
    match kind {
        ModelErrorKind::AuthenticationError => "authentication-error".into(),
        ModelErrorKind::AuthorizationError => "authorization-error".into(),
        ModelErrorKind::NotFoundError => "not-found-error".into(),
        ModelErrorKind::RateLimitError => "rate-limit-error".into(),
        ModelErrorKind::QuotaExceeded => "quota-exceeded".into(),
        ModelErrorKind::InvalidRequest => "invalid-request".into(),
        ModelErrorKind::ServerError => "server-error".into(),
        ModelErrorKind::ServiceUnavailable => "service-unavailable".into(),
        ModelErrorKind::Timeout => "timeout".into(),
        ModelErrorKind::ContentFiltered => "content-filtered".into(),
        ModelErrorKind::ContextLengthExceeded => "context-length-exceeded".into(),
        ModelErrorKind::ModelNotAvailable => "model-not-available".into(),
        ModelErrorKind::StreamMidError => "stream-mid-error".into(),
        ModelErrorKind::UnexpectedEof => "unexpected-eof".into(),
        ModelErrorKind::Unknown => "unknown".into(),
        ModelErrorKind::Other(other) => other.clone(),
    }
}

fn to_wit_platform_error(error: PluginError) -> wit_platform::PlatformError {
    let (code, model_error_kind, retry_after_millis, transport_failure) = match &error.kind {
        ErrorKind::Unsupported => ("unsupported", None, None, None),
        ErrorKind::Invalid => ("invalid", None, None, None),
        ErrorKind::InvalidResponse => ("invalid-response", None, None, None),
        ErrorKind::Auth => ("auth", None, None, None),
        ErrorKind::ContinuationNotFound => ("continuation-not-found", None, None, None),
        ErrorKind::ContinuationUnavailable => ("continuation-unavailable", None, None, None),
        ErrorKind::ProtectedReasoningRejected => ("protected-reasoning-rejected", None, None, None),
        ErrorKind::ResourceExhausted => ("resource-exhausted", None, None, None),
        ErrorKind::ProviderNotFound => ("provider-not-found", None, None, None),
        ErrorKind::Upstream(failure) => (
            "upstream",
            failure.model_error_kind.as_ref().map(model_error_kind_wire),
            failure.retry_after_milliseconds,
            failure.transport_failure.clone(),
        ),
        ErrorKind::Trapped | ErrorKind::Cancelled | ErrorKind::DeadlineExceeded => {
            ("trapped", None, None, None)
        }
    };
    wit_platform::PlatformError {
        code: code.into(),
        message: error.message,
        upstream_status: error.upstream_status,
        model_error_kind,
        retry_after_millis,
        transport_failure,
    }
}

fn fields_from_wit(headers: Vec<wit_platform::HeaderField>) -> Fields {
    let mut fields = Fields::new();
    for field in headers {
        fields.append(field.name, field.value);
    }
    fields
}

// ── stravia:codec/transform@1.0.0 ────────────────────────────────────────────

impl wit_codec::HostStreamDecoder for StoreState {
    async fn decode_chunk(
        &mut self,
        self_: Resource<StreamDecoderResource>,
        chunk: Vec<u8>,
    ) -> wasmtime::Result<Result<Vec<wit_codec::DecodedDelta>, wit_codec::CodecError>> {
        if let Err(err) = check_codec_response_size(&chunk, "stream chunk") {
            return Ok(Err(err));
        }
        let format_version = self.canonical_format_version;
        let Ok(decoder) = self.table.get_mut(&self_) else {
            return Ok(Err(codec_err("trapped", "invalid stream decoder handle")));
        };
        let deltas = match decoder.0.decode_chunk(&chunk) {
            Ok(deltas) => deltas,
            Err(err) => return Ok(Err(to_wit_codec_error(err))),
        };
        Ok(to_wit_decoded_deltas(format_version, deltas))
    }

    async fn finish(
        &mut self,
        self_: Resource<StreamDecoderResource>,
    ) -> wasmtime::Result<Result<Vec<wit_codec::DecodedDelta>, wit_codec::CodecError>> {
        let format_version = self.canonical_format_version;
        let Ok(decoder) = self.table.get_mut(&self_) else {
            return Ok(Err(codec_err("trapped", "invalid stream decoder handle")));
        };
        let deltas = match decoder.0.finish() {
            Ok(deltas) => deltas,
            Err(err) => return Ok(Err(to_wit_codec_error(err))),
        };
        Ok(to_wit_decoded_deltas(format_version, deltas))
    }

    async fn drop(&mut self, rep: Resource<StreamDecoderResource>) -> wasmtime::Result<()> {
        if self.table.delete(rep).is_ok() {
            self.codec_resources = self.codec_resources.saturating_sub(1);
        }
        Ok(())
    }
}

impl wit_codec::HostResponseAccumulator for StoreState {
    async fn push_raw_deltas(
        &mut self,
        self_: Resource<ResponseAccumulatorResource>,
        deltas: Vec<Vec<u8>>,
    ) -> wasmtime::Result<Result<(), wit_codec::CodecError>> {
        let total: usize = deltas.iter().map(Vec::len).sum();
        if total > MAX_CODEC_RESPONSE_PAYLOAD_BYTES {
            return Ok(Err(codec_err(
                "resource-exhausted",
                format!(
                    "deltas payload exceeds host codec response size limit ({total} > {MAX_CODEC_RESPONSE_PAYLOAD_BYTES} bytes)"
                ),
            )));
        }
        let Ok(acc) = self.table.get_mut(&self_) else {
            return Ok(Err(codec_err("trapped", "invalid accumulator handle")));
        };
        Ok(acc.0.push_raw_deltas(&deltas).map_err(to_wit_codec_error))
    }

    async fn finish(
        &mut self,
        self_: Resource<ResponseAccumulatorResource>,
    ) -> wasmtime::Result<Result<Vec<u8>, wit_codec::CodecError>> {
        let format_version = self.canonical_format_version;
        let Ok(acc) = self.table.get_mut(&self_) else {
            return Ok(Err(codec_err("trapped", "invalid accumulator handle")));
        };
        let response = match acc.0.finish() {
            Ok(response) => response,
            Err(err) => return Ok(Err(to_wit_codec_error(err))),
        };
        Ok(serialize_response_for_guest(format_version, &response)
            .map_err(|err| codec_err("trapped", err)))
    }

    async fn drop(&mut self, rep: Resource<ResponseAccumulatorResource>) -> wasmtime::Result<()> {
        if self.table.delete(rep).is_ok() {
            self.codec_resources = self.codec_resources.saturating_sub(1);
        }
        Ok(())
    }
}

impl wit_codec::Host for StoreState {
    async fn resolve_protocol(
        &mut self,
        protocol: String,
    ) -> wasmtime::Result<Option<wit_codec::ProtocolEndpoint>> {
        Ok(
            codec::resolve_protocol(&protocol).map(|info| wit_codec::ProtocolEndpoint {
                protocol: info.protocol,
                default_path: info.default_path,
            }),
        )
    }

    async fn can_encode_request(
        &mut self,
        egress_protocol: String,
        request_json: Vec<u8>,
    ) -> wasmtime::Result<bool> {
        if request_json.len() > MAX_CODEC_REQUEST_PAYLOAD_BYTES {
            return Ok(false);
        }
        let Ok(request) = serde_json::from_slice::<AiRequest>(&request_json) else {
            return Ok(false);
        };
        Ok(codec::can_encode_request(&egress_protocol, &request))
    }

    async fn encode_request(
        &mut self,
        egress_protocol: String,
        request_json: Vec<u8>,
        options_json: Option<Vec<u8>>,
    ) -> wasmtime::Result<Result<wit_codec::EncodedRequest, wit_codec::CodecError>> {
        if let Err(err) = check_codec_request_size(&request_json, "request JSON") {
            return Ok(Err(err));
        }
        let request: AiRequest = match serde_json::from_slice(&request_json) {
            Ok(req) => req,
            Err(err) => {
                return Ok(Err(codec_err(
                    "invalid",
                    format!("invalid AiRequest JSON: {err}"),
                )));
            }
        };
        let options: Option<Value> = match options_json {
            Some(bytes) => {
                if let Err(err) = check_codec_response_size(&bytes, "encoder options JSON") {
                    return Ok(Err(err));
                }
                match serde_json::from_slice(&bytes) {
                    Ok(val) => Some(val),
                    Err(err) => {
                        return Ok(Err(codec_err(
                            "invalid",
                            format!("invalid encoder options JSON: {err}"),
                        )));
                    }
                }
            }
            None => None,
        };
        match codec::encode_request(&egress_protocol, request, options.as_ref()) {
            Ok(encoded) => Ok(to_wit_encoded_request(encoded)),
            Err(err) => Ok(Err(to_wit_codec_error(err))),
        }
    }

    async fn decode_response(
        &mut self,
        egress_protocol: String,
        body: Vec<u8>,
        options_json: Option<Vec<u8>>,
    ) -> wasmtime::Result<Result<Vec<u8>, wit_codec::CodecError>> {
        if let Err(err) = check_codec_response_size(&body, "response body") {
            return Ok(Err(err));
        }
        let options: Option<Value> = match options_json {
            Some(bytes) => match serde_json::from_slice(&bytes) {
                Ok(val) => Some(val),
                Err(err) => {
                    return Ok(Err(codec_err(
                        "invalid",
                        format!("invalid decoder options JSON: {err}"),
                    )));
                }
            },
            None => None,
        };
        let response = match codec::decode_response(&egress_protocol, &body, options.as_ref()) {
            Ok(resp) => resp,
            Err(err) => return Ok(Err(to_wit_codec_error(err))),
        };
        Ok(
            serialize_response_for_guest(self.canonical_format_version, &response)
                .map_err(|err| codec_err("trapped", err)),
        )
    }

    async fn open_stream_decoder(
        &mut self,
        egress_protocol: String,
        options_json: Option<Vec<u8>>,
    ) -> wasmtime::Result<Result<Resource<StreamDecoderResource>, wit_codec::CodecError>> {
        if self.codec_resources >= MAX_CODEC_RESOURCES {
            return Ok(Err(codec_err(
                "resource-exhausted",
                "too many active codec resources in operation",
            )));
        }
        let options: Option<Value> = match options_json {
            Some(bytes) => match serde_json::from_slice(&bytes) {
                Ok(val) => Some(val),
                Err(err) => {
                    return Ok(Err(codec_err(
                        "invalid",
                        format!("invalid decoder options JSON: {err}"),
                    )));
                }
            },
            None => None,
        };
        let decoder = match codec::HostStreamDecoder::open(&egress_protocol, options.as_ref()) {
            Ok(decoder) => decoder,
            Err(err) => return Ok(Err(to_wit_codec_error(err))),
        };
        match self.table.push(StreamDecoderResource(decoder)) {
            Ok(handle) => {
                self.codec_resources += 1;
                Ok(Ok(handle))
            }
            Err(_) => Ok(Err(codec_err(
                "resource-exhausted",
                "resource table exhausted",
            ))),
        }
    }

    async fn open_accumulator(
        &mut self,
    ) -> wasmtime::Result<Result<Resource<ResponseAccumulatorResource>, wit_codec::CodecError>>
    {
        if self.codec_resources >= MAX_CODEC_RESOURCES {
            return Ok(Err(codec_err(
                "resource-exhausted",
                "too many active codec resources in operation",
            )));
        }
        let acc = codec::HostResponseAccumulator::new();
        match self.table.push(ResponseAccumulatorResource(acc)) {
            Ok(handle) => {
                self.codec_resources += 1;
                Ok(Ok(handle))
            }
            Err(_) => Ok(Err(codec_err(
                "resource-exhausted",
                "resource table exhausted",
            ))),
        }
    }

    async fn normalize_request_tool_results(
        &mut self,
        request_json: Vec<u8>,
    ) -> wasmtime::Result<Result<Vec<u8>, wit_codec::CodecError>> {
        if let Err(err) = check_codec_request_size(&request_json, "request JSON") {
            return Ok(Err(err));
        }
        let mut request: AiRequest = match serde_json::from_slice(&request_json) {
            Ok(req) => req,
            Err(err) => {
                return Ok(Err(codec_err(
                    "invalid",
                    format!("invalid AiRequest JSON: {err}"),
                )));
            }
        };
        codec::normalize_request_tool_results(&mut request);
        match stravia_protocol_contract::json::to_vec(&request) {
            Ok(bytes) => Ok(Ok(bytes)),
            Err(err) => Ok(Err(codec_err(
                "trapped",
                format!("failed to serialize AiRequest: {err}"),
            ))),
        }
    }

    async fn prune_request(
        &mut self,
        egress_protocol: String,
        capabilities_json: Vec<u8>,
        request_json: Vec<u8>,
    ) -> wasmtime::Result<Result<Vec<u8>, wit_codec::CodecError>> {
        if let Err(err) = check_codec_request_size(&request_json, "request JSON") {
            return Ok(Err(err));
        }
        let spec: EndpointCapabilitiesSpec = match serde_json::from_slice(&capabilities_json) {
            Ok(spec) => spec,
            Err(err) => {
                return Ok(Err(codec_err(
                    "invalid",
                    format!("invalid capabilities JSON: {err}"),
                )));
            }
        };
        let mut request: AiRequest = match serde_json::from_slice(&request_json) {
            Ok(req) => req,
            Err(err) => {
                return Ok(Err(codec_err(
                    "invalid",
                    format!("invalid AiRequest JSON: {err}"),
                )));
            }
        };
        let caps = spec.to_endpoint_capabilities();
        if let Err(err) = codec::prune_request(&egress_protocol, &caps, &mut request) {
            return Ok(Err(to_wit_codec_error(err)));
        }
        match stravia_protocol_contract::json::to_vec(&request) {
            Ok(bytes) => Ok(Ok(bytes)),
            Err(err) => Ok(Err(codec_err(
                "trapped",
                format!("failed to serialize pruned AiRequest: {err}"),
            ))),
        }
    }

    async fn normalize_response_reasoning(
        &mut self,
        response_json: Vec<u8>,
    ) -> wasmtime::Result<Result<Vec<u8>, wit_codec::CodecError>> {
        if let Err(err) = check_codec_response_size(&response_json, "response JSON") {
            return Ok(Err(err));
        }
        let mut response: AiResponse = match serde_json::from_slice(&response_json) {
            Ok(resp) => resp,
            Err(err) => {
                return Ok(Err(codec_err(
                    "invalid",
                    format!("invalid AiResponse JSON: {err}"),
                )));
            }
        };
        codec::normalize_response_reasoning(&mut response);
        Ok(
            serialize_response_for_guest(self.canonical_format_version, &response)
                .map_err(|err| codec_err("trapped", err)),
        )
    }
}

// ── stravia:codec/open-responses@1.0.0 ───────────────────────────────────────

impl wit_open_responses::Host for StoreState {
    async fn parse_compaction_stream(
        &mut self,
        body: Vec<u8>,
    ) -> wasmtime::Result<Result<Vec<u8>, wit_codec::CodecError>> {
        if let Err(err) = check_codec_response_size(&body, "compaction stream body") {
            return Ok(Err(err));
        }
        let response = match codec::parse_responses_compaction_stream(&body) {
            Ok(resp) => resp,
            Err(err) => return Ok(Err(to_wit_codec_error(err))),
        };
        match serde_json::to_vec(&response) {
            Ok(bytes) => Ok(Ok(bytes)),
            Err(err) => Ok(Err(codec_err(
                "trapped",
                format!("failed to serialize compaction response: {err}"),
            ))),
        }
    }

    async fn prepare_compaction_request(
        &mut self,
        request_json: Vec<u8>,
    ) -> wasmtime::Result<Result<Vec<u8>, wit_codec::CodecError>> {
        if let Err(err) = check_codec_request_size(&request_json, "request JSON") {
            return Ok(Err(err));
        }
        let mut request: AiRequest = match serde_json::from_slice(&request_json) {
            Ok(req) => req,
            Err(err) => {
                return Ok(Err(codec_err(
                    "invalid",
                    format!("invalid AiRequest JSON: {err}"),
                )));
            }
        };
        codec::prepare_responses_compaction_request(&mut request);
        match stravia_protocol_contract::json::to_vec(&request) {
            Ok(bytes) => Ok(Ok(bytes)),
            Err(err) => Ok(Err(codec_err(
                "trapped",
                format!("failed to serialize AiRequest: {err}"),
            ))),
        }
    }

    async fn compaction_requested(&mut self, request_json: Vec<u8>) -> wasmtime::Result<bool> {
        if request_json.len() > MAX_CODEC_REQUEST_PAYLOAD_BYTES {
            return Ok(false);
        }
        let Ok(request) = serde_json::from_slice::<AiRequest>(&request_json) else {
            return Ok(false);
        };
        Ok(codec::native_compaction_requested(&request))
    }
}

// ── stravia:platform/helpers@1.0.0 ───────────────────────────────────────────

impl wit_platform::Host for StoreState {
    async fn classify_upstream_error(
        &mut self,
        status: u16,
        headers: Vec<wit_platform::HeaderField>,
        body: Vec<u8>,
    ) -> wasmtime::Result<wit_platform::PlatformError> {
        let fields = fields_from_wit(headers);
        Ok(to_wit_platform_error(errors::upstream_error(
            status, &fields, &body,
        )))
    }

    async fn classify_oauth_token_error(
        &mut self,
        status: u16,
        headers: Vec<wit_platform::HeaderField>,
        body: Vec<u8>,
    ) -> wasmtime::Result<wit_platform::PlatformError> {
        let fields = fields_from_wit(headers);
        Ok(to_wit_platform_error(errors::oauth_token_error(
            status, &fields, &body,
        )))
    }

    async fn endpoint_url(
        &mut self,
        base_url: String,
        path: String,
    ) -> wasmtime::Result<Result<String, wit_platform::PlatformError>> {
        Ok(urls::endpoint_url(&base_url, &path).map_err(to_wit_platform_error))
    }

    async fn model_discovery_url(
        &mut self,
        base_url: String,
    ) -> wasmtime::Result<Result<String, wit_platform::PlatformError>> {
        Ok(urls::model_discovery_url(&base_url).map_err(to_wit_platform_error))
    }

    async fn normalize_source_metadata(
        &mut self,
        object_json: Vec<u8>,
    ) -> wasmtime::Result<Result<Vec<u8>, wit_platform::PlatformError>> {
        if let Err(err) = check_platform_size(&object_json, "source metadata JSON") {
            return Ok(Err(err));
        }
        let object: Map<String, Value> = match serde_json::from_slice(&object_json) {
            Ok(map) => map,
            Err(err) => {
                return Ok(Err(platform_err(
                    "invalid",
                    format!("invalid metadata object JSON: {err}"),
                )));
            }
        };
        let normalized = thinking::source_metadata(&object);
        match serde_json::to_vec(&normalized) {
            Ok(bytes) => Ok(Ok(bytes)),
            Err(err) => Ok(Err(platform_err(
                "trapped",
                format!("failed to serialize metadata: {err}"),
            ))),
        }
    }

    async fn format_plan_display_name(&mut self, raw: String) -> wasmtime::Result<Option<String>> {
        Ok(plan::display_name(&raw))
    }

    async fn first_account_label(
        &mut self,
        candidates: Vec<Option<String>>,
    ) -> wasmtime::Result<Option<String>> {
        Ok(account::first_account_label(
            candidates.iter().map(Option::as_deref),
        ))
    }
}

// ── stravia:platform/vendor-compat@1.0.0 ─────────────────────────────────────

impl wit_vendor_compat::Host for StoreState {
    async fn classify_anthropic_error(
        &mut self,
        body_json: Vec<u8>,
        saw_response_event: bool,
    ) -> wasmtime::Result<Option<wit_platform::PlatformError>> {
        if body_json.len() > MAX_PLATFORM_PAYLOAD_BYTES {
            return Ok(None);
        }
        let Ok(value) = serde_json::from_slice::<Value>(&body_json) else {
            return Ok(None);
        };
        Ok(errors::classify_anthropic_error(&value, saw_response_event).map(to_wit_platform_error))
    }

    async fn is_anthropic_protected_reasoning_message(
        &mut self,
        message: String,
    ) -> wasmtime::Result<bool> {
        Ok(errors::anthropic_protected_reasoning_message(&message))
    }

    async fn apply_anthropic_egress_metadata(
        &mut self,
        provider_json: Vec<u8>,
        request_json: Vec<u8>,
    ) -> wasmtime::Result<Result<Vec<u8>, wit_platform::PlatformError>> {
        if let Err(err) = check_platform_size(&provider_json, "provider JSON") {
            return Ok(Err(err));
        }
        if request_json.len() > MAX_CODEC_REQUEST_PAYLOAD_BYTES {
            return Ok(Err(platform_err(
                "resource-exhausted",
                format!(
                    "request JSON exceeds host request size limit ({} > {} bytes)",
                    request_json.len(),
                    MAX_CODEC_REQUEST_PAYLOAD_BYTES
                ),
            )));
        }
        let provider: ProviderSnapshot = match serde_json::from_slice(&provider_json) {
            Ok(p) => p,
            Err(err) => {
                return Ok(Err(platform_err(
                    "invalid",
                    format!("invalid provider JSON: {err}"),
                )));
            }
        };
        let mut request: AiRequest = match serde_json::from_slice(&request_json) {
            Ok(r) => r,
            Err(err) => {
                return Ok(Err(platform_err(
                    "invalid",
                    format!("invalid AiRequest JSON: {err}"),
                )));
            }
        };
        anthropic_thinking::apply_anthropic_egress_metadata(&provider, &mut request);
        match stravia_protocol_contract::json::to_vec(&request) {
            Ok(bytes) => Ok(Ok(bytes)),
            Err(err) => Ok(Err(platform_err(
                "trapped",
                format!("failed to serialize AiRequest: {err}"),
            ))),
        }
    }

    async fn evaluate_anthropic_thinking(
        &mut self,
        input_json: Vec<u8>,
    ) -> wasmtime::Result<Result<Vec<u8>, wit_platform::PlatformError>> {
        if let Err(err) = check_platform_size(&input_json, "thinking input JSON") {
            return Ok(Err(err));
        }
        let input: EvaluateAnthropicThinkingInput = match serde_json::from_slice(&input_json) {
            Ok(i) => i,
            Err(err) => {
                return Ok(Err(platform_err(
                    "invalid",
                    format!("invalid EvaluateAnthropicThinkingInput JSON: {err}"),
                )));
            }
        };
        let profile = match anthropic_thinking::evaluate_anthropic_thinking(&input) {
            Ok(p) => p,
            Err(err) => return Ok(Err(to_wit_platform_error(err))),
        };
        match serde_json::to_vec(&profile) {
            Ok(bytes) => Ok(Ok(bytes)),
            Err(err) => Ok(Err(platform_err(
                "trapped",
                format!("failed to serialize thinking profile: {err}"),
            ))),
        }
    }

    async fn normalize_anthropic_thinking(
        &mut self,
        input_json: Vec<u8>,
    ) -> wasmtime::Result<Result<Vec<u8>, wit_platform::PlatformError>> {
        if input_json.len() > MAX_CODEC_REQUEST_PAYLOAD_BYTES {
            return Ok(Err(platform_err(
                "resource-exhausted",
                format!(
                    "Anthropic thinking normalize input exceeds host request size limit ({} > {} bytes)",
                    input_json.len(),
                    MAX_CODEC_REQUEST_PAYLOAD_BYTES
                ),
            )));
        }
        let input: NormalizeAnthropicThinkingInput = match serde_json::from_slice(&input_json) {
            Ok(i) => i,
            Err(err) => {
                return Ok(Err(platform_err(
                    "invalid",
                    format!("invalid NormalizeAnthropicThinkingInput JSON: {err}"),
                )));
            }
        };
        let normalized = match anthropic_thinking::normalize_anthropic_thinking(&input) {
            Ok(body) => body,
            Err(err) => return Ok(Err(to_wit_platform_error(err))),
        };
        match stravia_protocol_contract::json::to_vec(&normalized) {
            Ok(bytes) => Ok(Ok(bytes)),
            Err(err) => Ok(Err(platform_err(
                "trapped",
                format!("failed to serialize normalized Anthropic body: {err}"),
            ))),
        }
    }

    async fn anthropic_thinking_math(
        &mut self,
        input_json: Vec<u8>,
    ) -> wasmtime::Result<Result<Vec<u8>, wit_platform::PlatformError>> {
        if let Err(err) = check_platform_size(&input_json, "thinking math JSON") {
            return Ok(Err(err));
        }
        let input: AnthropicThinkingMathRequest = match serde_json::from_slice(&input_json) {
            Ok(i) => i,
            Err(err) => {
                return Ok(Err(platform_err(
                    "invalid",
                    format!("invalid AnthropicThinkingMathRequest JSON: {err}"),
                )));
            }
        };
        let value = match anthropic_thinking::anthropic_thinking_math(&input) {
            Ok(v) => v,
            Err(err) => return Ok(Err(to_wit_platform_error(err))),
        };
        match serde_json::to_vec(&value) {
            Ok(bytes) => Ok(Ok(bytes)),
            Err(err) => Ok(Err(platform_err(
                "trapped",
                format!("failed to serialize thinking math result: {err}"),
            ))),
        }
    }

    async fn apply_vendor_thinking(
        &mut self,
        vendor_id: String,
        provider_json: Vec<u8>,
        protocol: String,
        request_json: Vec<u8>,
    ) -> wasmtime::Result<Result<Vec<u8>, wit_platform::PlatformError>> {
        if let Err(err) = check_platform_size(&provider_json, "provider JSON") {
            return Ok(Err(err));
        }
        if request_json.len() > MAX_CODEC_REQUEST_PAYLOAD_BYTES {
            return Ok(Err(platform_err(
                "resource-exhausted",
                format!(
                    "request JSON exceeds host request size limit ({} > {} bytes)",
                    request_json.len(),
                    MAX_CODEC_REQUEST_PAYLOAD_BYTES
                ),
            )));
        }
        let provider: ProviderSnapshot = match serde_json::from_slice(&provider_json) {
            Ok(p) => p,
            Err(err) => {
                return Ok(Err(platform_err(
                    "invalid",
                    format!("invalid provider JSON: {err}"),
                )));
            }
        };
        let mut request: AiRequest = match serde_json::from_slice(&request_json) {
            Ok(r) => r,
            Err(err) => {
                return Ok(Err(platform_err(
                    "invalid",
                    format!("invalid AiRequest JSON: {err}"),
                )));
            }
        };
        if let Err(err) = thinking::apply(&vendor_id, &provider, &protocol, &mut request) {
            return Ok(Err(to_wit_platform_error(err)));
        }
        match stravia_protocol_contract::json::to_vec(&request) {
            Ok(bytes) => Ok(Ok(bytes)),
            Err(err) => Ok(Err(platform_err(
                "trapped",
                format!("failed to serialize AiRequest: {err}"),
            ))),
        }
    }

    async fn vendor_thinking_supports_all_models(
        &mut self,
        vendor_id: String,
    ) -> wasmtime::Result<bool> {
        Ok(thinking::supports_all_models(&vendor_id))
    }

    async fn decorate_discovered_model(
        &mut self,
        vendor_id: String,
        model_json: Vec<u8>,
    ) -> wasmtime::Result<Result<Vec<u8>, wit_platform::PlatformError>> {
        if let Err(err) = check_platform_size(&model_json, "discovered model JSON") {
            return Ok(Err(err));
        }
        let mut model: DiscoveredModel = match serde_json::from_slice(&model_json) {
            Ok(m) => m,
            Err(err) => {
                return Ok(Err(platform_err(
                    "invalid",
                    format!("invalid DiscoveredModel JSON: {err}"),
                )));
            }
        };
        thinking::decorate_discovered_model(&vendor_id, &mut model);
        match serde_json::to_vec(&model) {
            Ok(bytes) => Ok(Ok(bytes)),
            Err(err) => Ok(Err(platform_err(
                "trapped",
                format!("failed to serialize DiscoveredModel: {err}"),
            ))),
        }
    }

    async fn gemini_supports_imported_tool_history(
        &mut self,
        model: String,
    ) -> wasmtime::Result<bool> {
        Ok(gemini::supports_imported_tool_history(&model))
    }

    async fn gemini_prepare_imported_tool_history(
        &mut self,
        body_json: Vec<u8>,
    ) -> wasmtime::Result<Result<Vec<u8>, wit_platform::PlatformError>> {
        if body_json.len() > MAX_CODEC_REQUEST_PAYLOAD_BYTES {
            return Ok(Err(platform_err(
                "resource-exhausted",
                format!(
                    "Gemini body exceeds host request size limit ({} > {} bytes)",
                    body_json.len(),
                    MAX_CODEC_REQUEST_PAYLOAD_BYTES
                ),
            )));
        }
        let mut body: Value = match serde_json::from_slice(&body_json) {
            Ok(v) => v,
            Err(err) => {
                return Ok(Err(platform_err(
                    "invalid",
                    format!("invalid Gemini request JSON: {err}"),
                )));
            }
        };
        gemini::prepare_imported_tool_history(&mut body);
        match stravia_protocol_contract::json::to_vec(&body) {
            Ok(bytes) => Ok(Ok(bytes)),
            Err(err) => Ok(Err(platform_err(
                "trapped",
                format!("failed to serialize Gemini body: {err}"),
            ))),
        }
    }

    async fn catalog_adapter_id_for_package(
        &mut self,
        npm_package: String,
    ) -> wasmtime::Result<Option<String>> {
        Ok(catalog::adapter_id_for_package(&npm_package).map(str::to_owned))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_and_response_codec_limits_are_split() {
        let over_response = vec![0u8; MAX_CODEC_RESPONSE_PAYLOAD_BYTES + 1];
        assert!(check_codec_request_size(&over_response, "request JSON").is_ok());
        let resp_err = check_codec_response_size(&over_response, "response body")
            .expect_err("response >32 MiB must fail");
        assert_eq!(resp_err.code, "resource-exhausted");
        assert!(resp_err.message.contains("response body"));

        let at_request_limit = vec![0u8; MAX_CODEC_REQUEST_PAYLOAD_BYTES];
        assert!(check_codec_request_size(&at_request_limit, "request JSON").is_ok());

        let over_request = vec![0u8; MAX_CODEC_REQUEST_PAYLOAD_BYTES + 1];
        let req_err = check_codec_request_size(&over_request, "request JSON")
            .expect_err("request >144 MiB must fail");
        assert_eq!(req_err.code, "resource-exhausted");
        assert!(req_err.message.contains("request JSON"));
    }
}
