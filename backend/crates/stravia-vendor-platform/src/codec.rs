//! Host-native implementation of `stravia:codec/transform@1.0.0` and
//! `stravia:codec/open-responses@1.0.0`.
//!
//! All standard protocol encoding, decoding, streaming wire parsing, response
//! accumulation, compaction parsing, and request pruning run natively in the
//! Stravia host process.

use serde_json::{Value, json};
use stravia_protocol_codec::accumulator::StreamResponseAccumulator;
use stravia_protocol_codec::codec::openai::compatible::chat_completions::OpenAIChatCompletionsV1;
use stravia_protocol_codec::registry::ProtocolRegistry;
pub use stravia_protocol_codec::transform::EncodedRequestDiagnostics;
use stravia_protocol_codec::transform::VendorRequestError;
use stravia_protocol_codec::transform::{ProtocolTransform, StreamDecodeStage, TransformError};
use stravia_protocol_contract::protocol::ids::{
    EndpointCapabilities, OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1, ProtocolEndpoint,
};
use stravia_protocol_contract::protocol::ir::{
    AiError, AiErrorKind, AiRequest, AiResponse, AiStreamDelta, NativeCompactionResponse,
};
use stravia_vendor_sdk::codec::{
    CodecError, DecodedDelta, EncodedRequest, NativeCodecBackend, NativeResponseAccumulator,
    NativeStreamDecoder, ProtocolEndpointInfo,
};

fn map_transform_error(error: TransformError) -> CodecError {
    let code = match &error {
        TransformError::Unsupported { .. } | TransformError::UnsupportedOperation { .. } => {
            "unsupported"
        }
        TransformError::Wire { .. } | TransformError::Protocol { .. } => "invalid",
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
    match &error {
        TransformError::Unsupported { .. } | TransformError::UnsupportedOperation { .. } => {
            CodecError {
                code: "unsupported".into(),
                message: error.to_string(),
                model_error_kind: None,
                raw_error: None,
            }
        }
        // 现有 Wasm SDK 通过 model-error-kind::other 透传，普通 Unknown 仍按目标故障处理。
        TransformError::Protocol { .. } => CodecError {
            code: "model-error".into(),
            message: error.to_string(),
            model_error_kind: Some(CodecError::PROTOCOL_VIOLATION.into()),
            raw_error: None,
        },
        TransformError::Wire { .. } => CodecError {
            code: "server-error".into(),
            message: error.to_string(),
            model_error_kind: None,
            raw_error: None,
        },
        TransformError::StreamClosed { .. } => CodecError {
            code: "trapped".into(),
            message: error.to_string(),
            model_error_kind: None,
            raw_error: None,
        },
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

pub fn can_encode_request(egress_protocol: &str, request: &AiRequest) -> bool {
    let Some(egress) = ProtocolRegistry::global().resolve_alias(egress_protocol) else {
        return false;
    };
    let ingress = ProtocolTransform::resolved_ingress(request, egress);
    let Ok(pair) = ProtocolTransform::global().bind(ingress, egress) else {
        return false;
    };
    pair.can_encode_request(request)
}

pub fn encode_request(
    egress_protocol: &str,
    request: AiRequest,
    options: Option<&Value>,
) -> Result<EncodedRequest, CodecError> {
    encode_request_with_diagnostics(egress_protocol, request, options).map(|(encoded, _)| encoded)
}

pub fn encode_request_with_diagnostics(
    egress_protocol: &str,
    request: AiRequest,
    options: Option<&Value>,
) -> Result<(EncodedRequest, EncodedRequestDiagnostics), CodecError> {
    let egress = resolve_endpoint(egress_protocol)?;
    let capability = options
        .and_then(|options| options.get("mid_conversation_system"))
        .map(serde::Deserialize::deserialize)
        .transpose()
        .map_err(|error| CodecError::invalid(format!("invalid mid_conversation_system: {error}")))?
        .unwrap_or_default();
    let result = ProtocolTransform::encode_vendor_request(
        egress,
        request,
        capability,
        include_input_gaps(options),
    )
    .map_err(|error| match error {
        VendorRequestError::Instruction(message) => CodecError::invalid(message),
        VendorRequestError::Transform(error) => map_transform_error(error),
    })?;
    let encoded = result.encoded;
    Ok((
        EncodedRequest {
            path: encoded.path,
            headers: headers_to_pairs(&encoded.headers),
            body: encoded.body,
            metadata: result.input_gaps.map(|gaps| json!({ "input_gaps": gaps })),
        },
        result.diagnostics,
    ))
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
            map_response_transform_error(stravia_protocol_codec::transform::upstream_decode_error(
                stravia_protocol_contract::protocol::ids::OPEN_RESPONSES_2026_04_24,
                stravia_protocol_codec::transform::TransformDirection::UpstreamStream,
                error,
            ))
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

pub fn prune_request(
    egress_protocol: &str,
    capabilities: &EndpointCapabilities,
    request: &mut AiRequest,
) -> Result<(), CodecError> {
    prune_request_with_diagnostics(egress_protocol, capabilities, request).map(|_| ())
}

pub fn prune_request_with_diagnostics(
    egress_protocol: &str,
    capabilities: &EndpointCapabilities,
    request: &mut AiRequest,
) -> Result<EncodedRequestDiagnostics, CodecError> {
    let endpoint = ProtocolEndpoint::from_identifier(egress_protocol)
        .or_else(|| ProtocolRegistry::global().resolve_alias(egress_protocol))
        .ok_or_else(|| CodecError {
            code: "unsupported".into(),
            message: format!("unsupported protocol endpoint `{egress_protocol}`"),
            model_error_kind: None,
            raw_error: None,
        })?;
    ProtocolTransform::prune_request_with_diagnostics(endpoint, capabilities, request)
        .map_err(CodecError::invalid)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use stravia_protocol_contract::protocol::ids::{
        ANTHROPIC_MESSAGES_2023_06_01, GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
        OPEN_RESPONSES_2026_04_24, OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
    };
    use stravia_protocol_contract::protocol::ir::{AiItem, MessageContent, Role};

    fn msg(role: Role, text: &str) -> AiItem {
        AiItem {
            role,
            content: MessageContent::Text(Arc::new(text.to_owned())),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }
    }

    #[test]
    fn encode_request_with_diagnostics_counts_mid_conv_downgrades_and_leaves_gemini_none() {
        let req = AiRequest::new(
            "gpt-5",
            vec![
                msg(Role::System, "leading system"),
                msg(Role::User, "hi"),
                msg(Role::System, "mid instruction 1"),
                msg(Role::Assistant, "ok"),
                msg(Role::Developer, "mid instruction 2"),
                msg(Role::User, "next"),
            ],
        );

        // OpenAI Chat 默认 UserReminder：两条对话内指令均降级。
        let (_, diag_downgraded) = encode_request_with_diagnostics(
            &OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1.to_string(),
            req.clone(),
            None,
        )
        .expect("openai chat encode");
        assert_eq!(diag_downgraded.mid_conv_system_downgraded_count, Some(2));

        // OpenAI Chat 显式 native：0 条降级。
        let (_, diag_native) = encode_request_with_diagnostics(
            &OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1.to_string(),
            req.clone(),
            Some(&json!({"mid_conversation_system": "native"})),
        )
        .expect("openai chat native encode");
        assert_eq!(diag_native.mid_conv_system_downgraded_count, Some(0));

        // Anthropic UserReminder：两条对话内指令降级；Native 仅降级 Developer（1 条）。
        let (_, diag_anth_down) = encode_request_with_diagnostics(
            &ANTHROPIC_MESSAGES_2023_06_01.to_string(),
            req.clone(),
            Some(&json!({"mid_conversation_system": "user_reminder"})),
        )
        .expect("anthropic user_reminder encode");
        assert_eq!(diag_anth_down.mid_conv_system_downgraded_count, Some(2));

        let (_, diag_anth_native) = encode_request_with_diagnostics(
            &ANTHROPIC_MESSAGES_2023_06_01.to_string(),
            req.clone(),
            Some(&json!({"mid_conversation_system": "native"})),
        )
        .expect("anthropic native encode");
        assert_eq!(diag_anth_native.mid_conv_system_downgraded_count, Some(1));

        // Gemini 在协议编码器内部延迟投影：此处不伪造 Some(0)，保持 None。
        let (_, diag_gemini) = encode_request_with_diagnostics(
            &GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA.to_string(),
            req,
            None,
        )
        .expect("gemini encode");
        assert_eq!(diag_gemini.mid_conv_system_downgraded_count, None);
    }

    #[test]
    fn input_gaps_follow_original_items_without_changing_wire_or_diagnostics() {
        let mut request = AiRequest::new(
            "gpt",
            vec![
                msg(Role::User, "first"),
                AiItem::configuration_update(Default::default()),
                msg(Role::System, "inline"),
                AiItem::unknown(json!({"type":"foreign"})),
                msg(Role::User, "last"),
            ],
        );
        request.meta.source_protocol = Some(OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1);
        let endpoint = OPEN_RESPONSES_2026_04_24.to_string();
        let (plain, diagnostics) =
            encode_request_with_diagnostics(&endpoint, request.clone(), None).unwrap();
        let (observed, observed_diagnostics) = encode_request_with_diagnostics(
            &endpoint,
            request,
            Some(&json!({"include_input_gaps":true})),
        )
        .unwrap();
        assert_eq!(plain.metadata, None);
        assert_eq!(observed.metadata, Some(json!({"input_gaps":[0,1,1,2,2,3]})));
        assert_eq!(plain.body.to_string(), observed.body.to_string());
        assert_eq!(plain.headers, observed.headers);
        assert_eq!(plain.path, observed.path);
        assert_eq!(diagnostics.mid_conv_system_downgraded_count, Some(1));
        assert_eq!(diagnostics, observed_diagnostics);
    }

    #[test]
    fn only_chat_projects_authorized_thinking_controls() {
        let mut request = AiRequest::new("gpt", vec![msg(Role::User, "hello")]);
        request
            .meta
            .vendor
            .egress
            .insert("enable_thinking".into(), json!(false));
        request
            .meta
            .vendor
            .egress
            .insert("other_control".into(), json!(true));
        let chat = encode_request(
            &OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1.to_string(),
            request.clone(),
            Some(&json!({"include_input_gaps":true})),
        )
        .unwrap();
        assert_eq!(chat.metadata, None);
        assert_eq!(chat.body["enable_thinking"], false);
        assert!(chat.body.get("other_control").is_none());
        let responses =
            encode_request(&OPEN_RESPONSES_2026_04_24.to_string(), request, None).unwrap();
        assert!(responses.body.get("enable_thinking").is_none());
        assert!(responses.body.get("other_control").is_none());
    }

    #[test]
    fn prune_request_with_diagnostics_reports_downgraded_count_before_subsequent_encode() {
        let mut req = AiRequest::new(
            "watsonx-model",
            vec![
                msg(Role::System, "leading system"),
                msg(Role::User, "hi"),
                msg(Role::System, "mid instruction 1"),
                msg(Role::Assistant, "ok"),
                msg(Role::Developer, "mid instruction 2"),
                msg(Role::User, "next"),
            ],
        );
        let caps = EndpointCapabilities::CHAT_STANDARD;
        let prune_diag = prune_request_with_diagnostics(
            &OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1.to_string(),
            &caps,
            &mut req,
        )
        .expect("prune request");
        assert_eq!(prune_diag.mid_conv_system_downgraded_count, Some(2));

        // 二次进入 encode_request_with_diagnostics 时对话内指令已降级完毕，返回 Some(0)；
        // 宿主发射器按累加口径合并后保留 2，不被后续 0 覆盖。
        let (_, encode_diag) = encode_request_with_diagnostics(
            &OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1.to_string(),
            req,
            None,
        )
        .expect("encode pruned request");
        assert_eq!(encode_diag.mid_conv_system_downgraded_count, Some(0));
    }

    #[test]
    fn compaction_protocol_failures_are_distinct_from_wire_damage() {
        for invalid in [
            &b"event: response.created\ndata: {\"type\":\"response.completed\"}\n\n"[..],
            b"event: response.created\ndata: {\"type\":\"response.created\",\"sequence_number\":0}\n\n",
        ] {
            let error = parse_responses_compaction_stream(invalid).unwrap_err();
            assert_eq!(error.code, "model-error");
            assert!(error.into_response_plugin_error().kind.is_protocol_violation());
        }
        for damaged in [
            &b"\xff"[..],
            b"event: response.created\ndata: {\n\n",
            b"",
            b"data: [DONE]\n\n",
        ] {
            let error = parse_responses_compaction_stream(damaged).unwrap_err();
            assert_eq!(error.code, "server-error");
            assert_eq!(
                error.into_response_plugin_error().kind.model_error_kind(),
                Some(AiErrorKind::ServerError)
            );
        }
    }

    #[test]
    fn host_decoder_distinguishes_protocol_violations_from_wire_server_errors() {
        let protocol = OPEN_RESPONSES_2026_04_24.to_string();

        // 确定性违约使用单独的结构化分类，不能与普通 Unknown 上游故障混淆。
        let mut decoder = HostStreamDecoder::open(&protocol, None).expect("open decoder");
        let mismatch = decoder
            .decode_chunk(
                br#"event: response.output_text.delta
data: {"type":"response.refusal.delta","sequence_number":0,"delta":"no"}

"#,
            )
            .expect_err("mismatched event type must fail");
        assert_eq!(mismatch.code, "model-error");
        assert_eq!(
            mismatch.model_error_kind.as_deref(),
            Some("protocol-violation")
        );

        // 瞬时故障：坏 JSON / 无效 UTF-8 / EOF 截断 -> server-error（可重试）
        let mut decoder = HostStreamDecoder::open(&protocol, None).expect("open decoder");
        let bad_json = decoder
            .decode_chunk(b"event: response.created\ndata: {\"broken\":\n\n")
            .expect_err("malformed JSON must fail");
        assert_eq!(bad_json.code, "server-error");
        assert_eq!(bad_json.model_error_kind, None);

        let mut decoder = HostStreamDecoder::open(&protocol, None).expect("open decoder");
        let bad_utf8 = decoder
            .decode_chunk(&[0xff, 0xfe])
            .expect_err("invalid UTF-8 must fail");
        assert_eq!(bad_utf8.code, "server-error");
        assert_eq!(bad_utf8.model_error_kind, None);

        let mut decoder = HostStreamDecoder::open(&protocol, None).expect("open decoder");
        let truncated = decoder
            .finish()
            .expect_err("EOF without terminal event must fail");
        assert_eq!(truncated.code, "server-error");
        assert_eq!(truncated.model_error_kind, None);

        // 非流式也必须保留违约与瞬时故障的区别。
        let unary_bad_json =
            decode_response(&protocol, b"{not json", None).expect_err("bad JSON unary");
        assert_eq!(unary_bad_json.code, "server-error");

        let unary_protocol = decode_response(
            &protocol,
            br#"{"id":"r1","object":"response","status":"unknown"}"#,
            None,
        )
        .expect_err("protocol violation unary");
        assert_eq!(unary_protocol.code, "model-error");
        assert_eq!(
            unary_protocol.model_error_kind.as_deref(),
            Some("protocol-violation")
        );
    }
}
