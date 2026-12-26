use http::header::HeaderMap;
use serde_json::Value;

use crate::SseEvent;
use crate::registry::ProtocolRegistry;
use stravia_runtime_contract::protocol::ids::EndpointCapabilities;
use stravia_runtime_contract::protocol::ids::Protocol;
use stravia_runtime_contract::protocol::ids::ProtocolEndpoint;
use stravia_runtime_contract::protocol::ir::AiRequest;
use stravia_runtime_contract::protocol::ir::AiResponse;
use stravia_runtime_contract::protocol::ir::AiStreamDelta;

mod replay;
pub use replay::{prepare_thinking_replay, prepare_thinking_replay_with_removals};

pub trait ProtocolAdapter: Send + Sync + 'static {
    fn id(&self) -> ProtocolEndpoint;
    fn capabilities(&self) -> &'static EndpointCapabilities;
    fn decode_request(&self, body: Value) -> anyhow::Result<AiRequest>;
    fn encode_request(&self, request: AiRequest) -> anyhow::Result<(Value, HeaderMap)>;
    fn request_path(&self, model: &str, stream: bool) -> String;
    fn decode_response(&self, body: Value) -> anyhow::Result<AiResponse>;
    fn encode_response(&self, response: &AiResponse) -> Value;
    fn stream_decoder(&self) -> Result<WireStreamDecoder, TransformError>;
    fn stream_encoder(&self) -> Result<WireStreamEncoder, TransformError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransformDirection {
    ClientRequest,
    UpstreamResponse,
    UpstreamStream,
    ClientResponse,
}

impl TransformDirection {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClientRequest => "client_request",
            Self::UpstreamResponse => "upstream_response",
            Self::UpstreamStream => "upstream_stream",
            Self::ClientResponse => "client_response",
        }
    }
}

/// 标记确定性协议违约（区别于无效 UTF-8、半截 JSON、EOF 截断等瞬时传输故障）。
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct ProtocolViolation(#[source] pub(crate) anyhow::Error);

fn is_protocol_violation(source: &anyhow::Error) -> bool {
    source.chain().any(|cause| cause.is::<ProtocolViolation>())
}

pub(crate) fn protocol_violation(source: anyhow::Error) -> anyhow::Error {
    if is_protocol_violation(&source) {
        source
    } else {
        anyhow::Error::new(ProtocolViolation(source))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TransformError {
    #[error("protocol endpoint is not registered: {endpoint}")]
    Unsupported { endpoint: ProtocolEndpoint },
    #[error("{operation} is not supported for {endpoint}")]
    UnsupportedOperation {
        endpoint: ProtocolEndpoint,
        operation: &'static str,
    },
    #[error("invalid {direction} payload for {endpoint}: {source}")]
    Wire {
        endpoint: ProtocolEndpoint,
        direction: &'static str,
        #[source]
        source: anyhow::Error,
    },
    #[error("protocol violation in {direction} payload for {endpoint}: {source}")]
    Protocol {
        endpoint: ProtocolEndpoint,
        direction: &'static str,
        #[source]
        source: anyhow::Error,
    },
    #[error("{direction} for {endpoint} is already closed")]
    StreamClosed {
        endpoint: ProtocolEndpoint,
        direction: &'static str,
    },
}

#[derive(Debug)]
pub struct EncodedRequest {
    pub body: Value,
    pub headers: HeaderMap,
    pub path: String,
}

#[derive(Debug, Clone, Copy)]
pub struct ProtocolPair {
    ingress: ProtocolEndpoint,
    egress: ProtocolEndpoint,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThinkingCarrierFacts {
    pub indexed: bool,
    pub may_be_protected: bool,
    pub stream_unprotected_summaries: bool,
}

/// 受保护推理是否只能回放给签发它的同一模型。Anthropic 同一部署内跨模型的签名
/// 交由上游自行校验；Gemini thought signature 未承诺跨模型可用，保守按模型绑定。
pub fn protected_thinking_binds_model(protocol: Protocol) -> bool {
    matches!(protocol, Protocol::GoogleGemini)
}

pub struct ProtocolTransform;

impl ProtocolTransform {
    pub fn global() -> &'static Self {
        static TRANSFORM: ProtocolTransform = ProtocolTransform;
        &TRANSFORM
    }

    pub fn bind(
        &self,
        ingress: ProtocolEndpoint,
        egress: ProtocolEndpoint,
    ) -> Result<ProtocolPair, TransformError> {
        let registry = ProtocolRegistry::global();
        for endpoint in [ingress, egress] {
            if registry.adapter(&endpoint).is_none() {
                return Err(TransformError::Unsupported { endpoint });
            }
        }
        Ok(ProtocolPair { ingress, egress })
    }

    /// Build only the upstream decoding side for a registered protocol.
    ///
    /// This avoids requiring a client-side stream formatter when only upstream
    /// decoding is needed. Plugin-owned adapters use [`Self::decode_stream_with`].
    pub fn decode_stream(
        &self,
        endpoint: ProtocolEndpoint,
    ) -> Result<StreamDecodeStage, TransformError> {
        let adapter = adapter(endpoint)?;
        if !adapter.capabilities().streaming {
            return Err(TransformError::UnsupportedOperation {
                endpoint,
                operation: "stream",
            });
        }
        Ok(StreamDecodeStage {
            pair: ProtocolPair {
                ingress: endpoint,
                egress: endpoint,
            },
            decoder: adapter.stream_decoder()?,
            pending_utf8: Vec::new(),
            closed: false,
        })
    }

    /// Encode a canonical request with a plugin-owned adapter that is not in
    /// the host's standard protocol registry.
    pub fn encode_request_with(
        adapter: &dyn ProtocolAdapter,
        mut canonical: AiRequest,
    ) -> Result<EncodedRequest, TransformError> {
        let endpoint = adapter.id();
        prepare_request_before_pruning(endpoint, &mut canonical)?;
        Self::prune_request_for(endpoint, adapter.capabilities(), &mut canonical);
        let path = adapter.request_path(&canonical.model, canonical.stream.enabled);
        let (body, headers) =
            adapter
                .encode_request(canonical)
                .map_err(|source| TransformError::Wire {
                    endpoint,
                    direction: TransformDirection::ClientRequest.as_str(),
                    source,
                })?;
        Ok(EncodedRequest {
            body,
            headers,
            path,
        })
    }

    /// 在此次编码的 canonical 副本上省略目标无法承载的数据。
    pub fn prune_request_for(
        endpoint: ProtocolEndpoint,
        capabilities: &EndpointCapabilities,
        canonical: &mut AiRequest,
    ) {
        let pair = ProtocolPair {
            ingress: Self::inferred_ingress(canonical).unwrap_or(endpoint),
            egress: endpoint,
        };
        prune_request(pair, canonical, capabilities, None)
    }

    /// Prune a request and report sorted indices into its original item sequence.
    pub fn prune_request_for_with_removals(
        endpoint: ProtocolEndpoint,
        capabilities: &EndpointCapabilities,
        canonical: &mut AiRequest,
    ) -> Vec<usize> {
        let pair = ProtocolPair {
            ingress: Self::inferred_ingress(canonical).unwrap_or(endpoint),
            egress: endpoint,
        };
        let mut removed = Vec::new();
        prune_request(pair, canonical, capabilities, Some(&mut removed));
        removed
    }

    /// Decode a unary response with a plugin-owned adapter.
    pub fn decode_response_with(
        adapter: &dyn ProtocolAdapter,
        body: Value,
    ) -> Result<AiResponse, TransformError> {
        let endpoint = adapter.id();
        let mut response = adapter.decode_response(body).map_err(|source| {
            upstream_decode_error(endpoint, TransformDirection::UpstreamResponse, source)
        })?;
        crate::codec::reasoning::normalize_response_reasoning(&mut response);
        Ok(response)
    }

    /// Build a streaming response decoder with a plugin-owned adapter.
    pub fn decode_stream_with(
        adapter: &dyn ProtocolAdapter,
    ) -> Result<StreamDecodeStage, TransformError> {
        StreamDecodeStage::from_adapter(adapter)
    }

    pub fn inferred_ingress(request: &AiRequest) -> Option<ProtocolEndpoint> {
        request.meta.source_protocol
    }
}

/// Fast-path soundness witness for `OpenResponses20260424`: returns `true` only
/// when `prune_request` + `ResponsesEncoder::encode_request` are guaranteed to
/// emit at least one non-empty `input` item regardless of other items or ingress
/// protocol.
fn item_unconditionally_encodes_for_open_responses(
    item: &stravia_runtime_contract::protocol::ir::AiItem,
) -> bool {
    use stravia_runtime_contract::protocol::ir::{ContentBlock, MessageContent, Role};
    if item.is_compaction()
        || item.is_compaction_trigger()
        || item.is_configuration_update()
        || item.item_reference().is_some()
    {
        return true;
    }
    if !matches!(
        item.role,
        Role::System | Role::Developer | Role::User | Role::Assistant
    ) {
        return false;
    }
    match &item.content {
        MessageContent::Text(text) => !text.is_empty(),
        MessageContent::Blocks(blocks) => blocks.iter().any(|block| match block {
            ContentBlock::Text { text, .. } => !text.is_empty(),
            _ => false,
        }),
    }
}

impl ProtocolPair {
    pub fn thinking_carrier_facts(self) -> ThinkingCarrierFacts {
        let indexed = self.egress.protocol == Protocol::OpenResponses;
        let may_be_protected = matches!(
            self.egress.protocol,
            Protocol::OpenResponses | Protocol::AnthropicMessages | Protocol::GoogleGemini
        );
        ThinkingCarrierFacts {
            indexed,
            may_be_protected,
            // Open Responses summaries are the public display carrier.
            // Requesting `reasoning.encrypted_content` only asks for the
            // opaque replay blob; it must not delay those deltas until
            // item.done, where ciphertext may arrive.
            stream_unprotected_summaries: self.egress.protocol == Protocol::OpenResponses,
        }
    }

    pub fn decode_request(self, body: Value) -> Result<AiRequest, TransformError> {
        let mut request = adapter(self.ingress)?
            .decode_request(body)
            .map_err(|source| TransformError::Wire {
                endpoint: self.ingress,
                direction: TransformDirection::ClientRequest.as_str(),
                source,
            })?;
        // Response occurrence boundaries come from completed platform responses,
        // never from arbitrary extension fields supplied by a client.
        for item in &mut request.items {
            if let Some(meta) = item.meta.as_mut() {
                meta.remove_extension(
                    stravia_runtime_contract::protocol::ir::response::RESPONSE_HISTORY_GROUP_META,
                )
                .expect("response grouping is internal metadata");
            }
        }
        Ok(request)
    }

    pub fn encode_request(
        self,
        mut canonical: AiRequest,
    ) -> Result<EncodedRequest, TransformError> {
        prepare_request_before_pruning(self.egress, &mut canonical)?;
        let target = adapter(self.egress)?;
        if self.egress.protocol != Protocol::OpenResponses && target.capabilities().function_calling
        {
            crate::codec::namespace_tools::NamespaceToolProjection::flatten_request(&mut canonical)
                .map_err(|source| TransformError::Wire {
                    endpoint: self.egress,
                    direction: TransformDirection::ClientRequest.as_str(),
                    source: source.into(),
                })?;
        }
        prune_request(self, &mut canonical, target.capabilities(), None);
        let path = target.request_path(&canonical.model, canonical.stream.enabled);
        let (body, headers) =
            target
                .encode_request(canonical)
                .map_err(|source| TransformError::Wire {
                    endpoint: self.egress,
                    direction: TransformDirection::ClientRequest.as_str(),
                    source,
                })?;
        Ok(EncodedRequest {
            body,
            headers,
            path,
        })
    }

    /// Borrow-only check equivalent to `self.encode_request(canonical.clone()).is_ok()`.
    /// Avoids cloning large multi-turn requests and building throwaway wire JSON
    /// during protocol selection.
    pub fn can_encode_request(self, canonical: &AiRequest) -> bool {
        if canonical.has_sealed_agent_message() {
            return false;
        }
        if self.egress == stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24
            && ProtocolRegistry::global().adapter(&self.egress).is_some()
            && (canonical.parameters.continuation.is_some()
                || canonical
                    .items
                    .iter()
                    .any(item_unconditionally_encodes_for_open_responses))
        {
            return true;
        }
        self.encode_request(canonical.clone()).is_ok()
    }

    pub fn decode_response(self, body: Value) -> Result<AiResponse, TransformError> {
        let mut response = adapter(self.egress)?
            .decode_response(body)
            .map_err(|source| {
                upstream_decode_error(self.egress, TransformDirection::UpstreamResponse, source)
            })?;
        crate::codec::reasoning::normalize_response_reasoning(&mut response);
        Ok(response)
    }

    pub fn encode_response(self, canonical: &AiResponse) -> Result<Value, TransformError> {
        if self.ingress.protocol == Protocol::AnthropicMessages
            && (canonical.stop_reason.as_deref() == Some("compaction")
                || canonical.items.iter().any(has_compaction))
        {
            return Err(anthropic_compaction_error(
                self.ingress,
                TransformDirection::ClientResponse,
            ));
        }
        let target = adapter(self.ingress)?;
        let response = prune_response(self, canonical);
        Ok(target.encode_response(response.as_ref()))
    }

    pub fn stream(self) -> Result<StreamSession, TransformError> {
        if !adapter(self.egress)?.capabilities().streaming {
            return Err(TransformError::UnsupportedOperation {
                endpoint: self.egress,
                operation: "stream",
            });
        }
        let decoder = adapter(self.egress)?.stream_decoder()?;
        let encoder = adapter(self.ingress)?.stream_encoder()?;
        Ok(StreamSession {
            decoder: StreamDecodeStage {
                pair: self,
                decoder,
                pending_utf8: Vec::new(),
                closed: false,
            },
            encoder: StreamEncodeStage {
                pair: self,
                encoder,
                closed: false,
                anthropic_tools: std::collections::BTreeMap::new(),
            },
        })
    }
}
pub struct StreamSession {
    decoder: StreamDecodeStage,
    encoder: StreamEncodeStage,
}

impl StreamSession {
    pub fn into_parts(self) -> (StreamDecodeStage, StreamEncodeStage) {
        (self.decoder, self.encoder)
    }
}

pub struct StreamDecodeStage {
    pair: ProtocolPair,
    decoder: WireStreamDecoder,
    pending_utf8: Vec<u8>,
    closed: bool,
}

impl StreamDecodeStage {
    pub fn from_adapter(adapter: &dyn ProtocolAdapter) -> Result<Self, TransformError> {
        let endpoint = adapter.id();
        if !adapter.capabilities().streaming {
            return Err(TransformError::UnsupportedOperation {
                endpoint,
                operation: "stream",
            });
        }
        Ok(Self {
            pair: ProtocolPair {
                ingress: endpoint,
                egress: endpoint,
            },
            decoder: adapter.stream_decoder()?,
            pending_utf8: Vec::new(),
            closed: false,
        })
    }

    pub fn decode_chunk(&mut self, raw: &[u8]) -> Result<Vec<AiStreamDelta>, TransformError> {
        if self.closed {
            return Err(stream_closed(
                self.pair.egress,
                TransformDirection::UpstreamStream,
            ));
        }
        self.decoder
            .parse_chunk(raw, &mut self.pending_utf8)
            .map_err(|source| {
                upstream_decode_error(self.pair.egress, TransformDirection::UpstreamStream, source)
            })
    }

    pub fn finish(&mut self) -> Result<Vec<AiStreamDelta>, TransformError> {
        if self.closed {
            return Err(stream_closed(
                self.pair.egress,
                TransformDirection::UpstreamStream,
            ));
        }
        self.closed = true;
        if let Err(source) = std::str::from_utf8(&self.pending_utf8) {
            return Err(TransformError::Wire {
                endpoint: self.pair.egress,
                direction: TransformDirection::UpstreamStream.as_str(),
                source: source.into(),
            });
        }
        self.decoder.finish().map_err(|source| {
            upstream_decode_error(self.pair.egress, TransformDirection::UpstreamStream, source)
        })
    }
}

pub struct StreamEncodeStage {
    pair: ProtocolPair,
    encoder: WireStreamEncoder,
    closed: bool,
    // Cross-protocol Anthropic inputs must be complete objects before opening a
    // tool block. Keep identities separate while upstream fragments interleave.
    anthropic_tools: std::collections::BTreeMap<
        usize,
        (
            String,
            String,
            String,
            stravia_runtime_contract::protocol::ir::ToolArgumentsFormat,
        ),
    >,
}

impl StreamEncodeStage {
    /// Gemini 的并行事件顺序无法从完成项推断，仅在需要历史时保留交付的 parts。
    pub fn capture_gemini_history(&mut self) {
        if let WireStreamEncoder::Google(formatter) = &mut self.encoder {
            formatter.capture_history();
        }
    }

    pub fn take_gemini_history(
        &mut self,
    ) -> Option<Vec<stravia_runtime_contract::protocol::ir::AiItem>> {
        match &mut self.encoder {
            WireStreamEncoder::Google(formatter) => formatter.take_history(),
            _ => None,
        }
    }
    pub fn encode_deltas(
        &mut self,
        deltas: &[AiStreamDelta],
    ) -> Result<Vec<SseEvent>, TransformError> {
        if self.closed {
            return Err(stream_closed(
                self.pair.ingress,
                TransformDirection::ClientResponse,
            ));
        }
        if self.pair.ingress.protocol == Protocol::AnthropicMessages && deltas.iter().any(|delta| matches!(delta, AiStreamDelta::ItemDone { item, .. } if has_compaction(item)) || matches!(delta, AiStreamDelta::Done { stop_reason } if stop_reason == "compaction")) {
            return Err(anthropic_compaction_error(self.pair.ingress, TransformDirection::ClientResponse));
        }
        if self.pair.ingress == self.pair.egress {
            return Ok(self.encoder.format_deltas(deltas));
        }
        if self.pair.ingress.protocol == Protocol::AnthropicMessages {
            let mut events = Vec::new();
            for delta in deltas {
                match delta {
                    AiStreamDelta::ToolCallStart {
                        index,
                        id,
                        name,
                        format,
                    } => {
                        self.anthropic_tools
                            .insert(*index, (id.clone(), name.clone(), String::new(), *format));
                    }
                    AiStreamDelta::ToolCallDelta { index, arguments } => {
                        if let Some((_, _, buffered, _)) = self.anthropic_tools.get_mut(index) {
                            buffered.push_str(arguments);
                        }
                    }
                    AiStreamDelta::ToolCallComplete { index, tool_call } => {
                        self.anthropic_tools.remove(index);
                        self.emit_anthropic_tool(
                            *index,
                            &tool_call.id,
                            &tool_call.name,
                            &tool_call.arguments,
                            tool_call.format,
                            &mut events,
                        );
                    }
                    AiStreamDelta::Done { .. } => {
                        for (index, (id, name, arguments, format)) in
                            std::mem::take(&mut self.anthropic_tools)
                        {
                            self.emit_anthropic_tool(
                                index,
                                &id,
                                &name,
                                &arguments,
                                format,
                                &mut events,
                            );
                        }
                        events.extend(self.encoder.format_deltas(std::slice::from_ref(delta)));
                    }
                    AiStreamDelta::StreamError { .. } | AiStreamDelta::UnexpectedEof => {
                        // A failed/truncated stream cannot establish complete tool inputs.
                        self.anthropic_tools.clear();
                        events.extend(self.encoder.format_deltas(std::slice::from_ref(delta)));
                    }
                    _ => {
                        if let Some(projected) = prune_delta(self.pair, delta) {
                            events.extend(
                                self.encoder
                                    .format_deltas(std::slice::from_ref(projected.as_ref())),
                            );
                        }
                    }
                }
            }
            return Ok(events);
        }
        let mut events = Vec::new();
        let mut start = 0;
        for (index, delta) in deltas.iter().enumerate() {
            match prune_delta(self.pair, delta) {
                Some(std::borrow::Cow::Borrowed(_)) => continue,
                projected => {
                    if start < index {
                        events.extend(self.encoder.format_deltas(&deltas[start..index]));
                    }
                    if let Some(projected) = projected {
                        events.extend(
                            self.encoder
                                .format_deltas(std::slice::from_ref(projected.as_ref())),
                        );
                    }
                    start = index + 1;
                }
            }
        }
        if start == 0 {
            return Ok(self.encoder.format_deltas(deltas));
        }
        if start < deltas.len() {
            events.extend(self.encoder.format_deltas(&deltas[start..]));
        }
        Ok(events)
    }

    fn emit_anthropic_tool(
        &mut self,
        index: usize,
        id: &str,
        name: &str,
        arguments: &str,
        format: stravia_runtime_contract::protocol::ir::ToolArgumentsFormat,
        events: &mut Vec<SseEvent>,
    ) {
        let wire_arguments = if format.is_plain_text() {
            crate::codec::namespace_tools::wrap_custom_tool_input(arguments)
        } else {
            // partial_json is a string carrier, but its final value must be an
            // object. Preserve valid raw JSON rather than synthesizing empty input.
            if !matches!(
                serde_json::from_str::<Value>(arguments),
                Ok(Value::Object(_))
            ) {
                return;
            }
            arguments.to_owned()
        };
        events.extend(self.encoder.format_deltas(&[
            AiStreamDelta::ToolCallStart {
                index,
                id: id.into(),
                name: name.into(),
                format: stravia_runtime_contract::protocol::ir::ToolArgumentsFormat::Json,
            },
            AiStreamDelta::ToolCallDelta {
                index,
                arguments: wire_arguments,
            },
        ]));
    }

    /// 在同一客户端流中开始一个独立编号的上游响应。须在前一段结束后、
    /// 新段首个增量前调用；保留已交付项和序号，不发送新的响应头。
    pub fn begin_output_segment(&mut self) {
        if let WireStreamEncoder::Responses(formatter) = &mut self.encoder {
            formatter.begin_output_segment();
        }
    }

    pub fn set_response_profile(
        &mut self,
        request: &AiRequest,
        previous_response_id: Option<&str>,
    ) {
        if let WireStreamEncoder::Responses(formatter) = &mut self.encoder {
            formatter.set_response_profile_from_request(request, previous_response_id);
        }
    }

    pub fn fail(
        &mut self,
        error: stravia_runtime_contract::protocol::ir::AiError,
    ) -> Vec<SseEvent> {
        self.closed = true;
        let mut events = self.encoder.format_deltas(&[
            AiStreamDelta::StreamError { error },
            AiStreamDelta::Done {
                stop_reason: "failed".into(),
            },
        ]);
        events.extend(self.encoder.format_done());
        events
    }

    pub fn finish(&mut self) -> Result<Vec<SseEvent>, TransformError> {
        if self.closed {
            return Err(stream_closed(
                self.pair.ingress,
                TransformDirection::ClientResponse,
            ));
        }
        self.closed = true;
        Ok(self.encoder.format_done())
    }
}

/// Text-oriented upstream stream parser supplied by a vendor plugin.
///
/// The shared codec owns UTF-8 boundary handling while the plugin owns the
/// proprietary event grammar. This keeps vendor wire implementations out of
/// host builds without duplicating the common stream stage.
pub trait TextWireStreamParser: Send {
    fn parse_text_chunk(&mut self, raw: &str) -> anyhow::Result<Vec<AiStreamDelta>>;
    fn finish(&mut self) -> anyhow::Result<Vec<AiStreamDelta>>;
}

/// Byte-oriented upstream stream parser supplied by a vendor plugin.
///
/// Binary protocols receive transport chunks unchanged and must handle their
/// own frame and field boundaries.
pub trait BinaryWireStreamParser: Send {
    fn parse_binary_chunk(&mut self, raw: &[u8]) -> anyhow::Result<Vec<AiStreamDelta>>;
    fn finish(&mut self) -> anyhow::Result<Vec<AiStreamDelta>>;
}

pub enum WireStreamDecoder {
    OpenAi(crate::codec::openai::compatible::stream::OpenAIStreamParser),
    Responses(Box<crate::codec::open_responses::parser::ResponsesStreamParser>),
    Anthropic(crate::codec::anthropic::messages::stream::AnthropicStreamParser),
    Google(crate::codec::google::gemini::stream::GoogleStreamParser),
    CustomText(Box<dyn TextWireStreamParser>),
    CustomBinary(Box<dyn BinaryWireStreamParser>),
}

impl WireStreamDecoder {
    pub fn custom_text(parser: impl TextWireStreamParser + 'static) -> Self {
        Self::CustomText(Box::new(parser))
    }

    pub fn custom_binary(parser: impl BinaryWireStreamParser + 'static) -> Self {
        Self::CustomBinary(Box::new(parser))
    }

    fn parse_chunk(
        &mut self,
        raw: &[u8],
        pending_utf8: &mut Vec<u8>,
    ) -> anyhow::Result<Vec<AiStreamDelta>> {
        if let Self::CustomBinary(parser) = self {
            debug_assert!(pending_utf8.is_empty());
            return parser.parse_binary_chunk(raw);
        }

        let mut deltas = Vec::new();
        let mut remaining = raw;
        while !pending_utf8.is_empty() {
            let Some((&next, rest)) = remaining.split_first() else {
                return Ok(deltas);
            };
            pending_utf8.push(next);
            remaining = rest;
            match std::str::from_utf8(pending_utf8) {
                Ok(completed) => {
                    deltas.extend(self.parse_text_chunk(completed)?);
                    pending_utf8.clear();
                }
                Err(error) if error.error_len().is_none() => {}
                Err(error) => return Err(error.into()),
            }
        }

        match std::str::from_utf8(remaining) {
            Ok(text) => deltas.extend(self.parse_text_chunk(text)?),
            Err(error) if error.error_len().is_none() => {
                let (valid, incomplete) = remaining.split_at(error.valid_up_to());
                if !valid.is_empty() {
                    deltas.extend(
                        self.parse_text_chunk(
                            std::str::from_utf8(valid)
                                .expect("bytes before valid_up_to must be valid UTF-8"),
                        )?,
                    );
                }
                pending_utf8.extend_from_slice(incomplete);
            }
            Err(error) => return Err(error.into()),
        }
        Ok(deltas)
    }

    fn parse_text_chunk(&mut self, raw: &str) -> anyhow::Result<Vec<AiStreamDelta>> {
        match self {
            Self::OpenAi(parser) => parser.parse_chunk(raw),
            Self::Responses(parser) => parser.parse_chunk(raw),
            Self::Anthropic(parser) => parser.parse_chunk(raw),
            Self::Google(parser) => parser.parse_chunk(raw),
            Self::CustomText(parser) => parser.parse_text_chunk(raw),
            Self::CustomBinary(_) => {
                unreachable!("binary stream decoding bypasses UTF-8 framing")
            }
        }
    }

    fn finish(&mut self) -> anyhow::Result<Vec<AiStreamDelta>> {
        match self {
            Self::OpenAi(parser) => parser.finish(),
            Self::Responses(parser) => parser.finish(),
            Self::Anthropic(parser) => parser.finish(),
            Self::Google(parser) => parser.finish(),
            Self::CustomText(parser) => parser.finish(),
            Self::CustomBinary(parser) => parser.finish(),
        }
    }
}

pub enum WireStreamEncoder {
    OpenAi(crate::codec::openai::compatible::stream::OpenAIStreamFormatter),
    Responses(Box<crate::codec::open_responses::stream::ResponsesStreamFormatter>),
    Anthropic(crate::codec::anthropic::messages::stream::AnthropicStreamFormatter),
    Google(crate::codec::google::gemini::stream::GoogleStreamFormatter),
}

impl WireStreamEncoder {
    pub fn format_deltas(&mut self, deltas: &[AiStreamDelta]) -> Vec<SseEvent> {
        match self {
            Self::OpenAi(formatter) => formatter.format_deltas(deltas),
            Self::Responses(formatter) => formatter.format_deltas(deltas),
            Self::Anthropic(formatter) => formatter.format_deltas(deltas),
            Self::Google(formatter) => formatter.format_deltas(deltas),
        }
    }

    pub fn format_done(&mut self) -> Vec<SseEvent> {
        match self {
            Self::OpenAi(formatter) => formatter.format_done(),
            Self::Responses(formatter) => formatter.format_done(),
            Self::Anthropic(formatter) => formatter.format_done(),
            Self::Google(formatter) => formatter.format_done(),
        }
    }
}

fn adapter(endpoint: ProtocolEndpoint) -> Result<&'static dyn ProtocolAdapter, TransformError> {
    ProtocolRegistry::global()
        .adapter(&endpoint)
        .map(|adapter| adapter.as_ref())
        .ok_or(TransformError::Unsupported { endpoint })
}

fn upstream_decode_error(
    endpoint: ProtocolEndpoint,
    direction: TransformDirection,
    source: anyhow::Error,
) -> TransformError {
    if is_protocol_violation(&source) {
        TransformError::Protocol {
            endpoint,
            direction: direction.as_str(),
            source,
        }
    } else {
        TransformError::Wire {
            endpoint,
            direction: direction.as_str(),
            source,
        }
    }
}

fn stream_closed(endpoint: ProtocolEndpoint, direction: TransformDirection) -> TransformError {
    TransformError::StreamClosed {
        endpoint,
        direction: direction.as_str(),
    }
}

fn has_compaction(item: &stravia_runtime_contract::protocol::ir::AiItem) -> bool {
    use stravia_runtime_contract::protocol::ir::{ContentBlock, MessageContent};
    matches!(&item.content, MessageContent::Blocks(blocks) if blocks.iter().any(|block| matches!(block, ContentBlock::Compaction { .. } | ContentBlock::CompactionTrigger {})))
}

fn anthropic_compaction_error(
    endpoint: ProtocolEndpoint,
    direction: TransformDirection,
) -> TransformError {
    TransformError::Wire {
        endpoint,
        direction: direction.as_str(),
        source: anyhow::anyhow!("Anthropic compaction is unsupported"),
    }
}

fn prepare_request_before_pruning(
    endpoint: ProtocolEndpoint,
    request: &mut AiRequest,
) -> Result<(), TransformError> {
    if request.has_sealed_agent_message() {
        return Err(TransformError::Wire {
            endpoint,
            direction: TransformDirection::ClientRequest.as_str(),
            source: anyhow::anyhow!("sealed_agent_message_unsupported"),
        });
    }
    if endpoint.protocol == Protocol::AnthropicMessages
        && (request.parameters.compaction.is_some() || request.items.iter().any(has_compaction))
    {
        return Err(anthropic_compaction_error(
            endpoint,
            TransformDirection::ClientRequest,
        ));
    }
    // 裁剪可能丢弃受保护块、非法参数的调用及其结果，不能据此把非法指令变成合法文本。
    if matches!(
        endpoint.protocol,
        Protocol::AnthropicMessages | Protocol::GoogleGemini
    ) {
        use stravia_runtime_contract::protocol::ir::instructions::project_instructions;
        let (leading, projected) = project_instructions(&request.items);
        let mut reminders = Vec::new();
        let mut first_inline = None;
        for (index, item) in projected.enumerate() {
            let index = leading.len() + index;
            let source = &request.items[index];
            // configuration_update 借用 System 角色承载控制项，随后折叠，不是消息。
            if source.is_configuration_update() {
                continue;
            }
            let item = item.map_err(|error| TransformError::Wire {
                endpoint,
                direction: TransformDirection::ClientRequest.as_str(),
                source: anyhow::Error::msg(error),
            })?;
            // Gemini 裁掉空消息后不能再靠角色判断原始前导边界。先将内联指令落为用户消息。
            if item.role != source.role {
                if endpoint.protocol == Protocol::GoogleGemini {
                    reminders.push((index, item.role, item.content.into_owned()));
                } else {
                    first_inline.get_or_insert(index);
                }
            }
        }
        if let Some(index) = first_inline {
            stravia_runtime_contract::protocol::ir::instructions::preserve_inline_boundary(
                &mut request.items[index..],
            )
            .map_err(|error| TransformError::Wire {
                endpoint,
                direction: TransformDirection::ClientRequest.as_str(),
                source: anyhow::Error::msg(error),
            })?;
        }
        for (index, role, content) in reminders {
            request.items[index].role = role;
            request.items[index].content = content;
        }
    }
    Ok(())
}

fn prune_request(
    pair: ProtocolPair,
    request: &mut AiRequest,
    capabilities: &EndpointCapabilities,
    mut removed: Option<&mut Vec<usize>>,
) {
    use stravia_runtime_contract::protocol::ir::{ResponseFormat, ToolChoice};
    // Normalize before dropping foreign protocol fidelity state.
    request.normalize_parameters();
    if pair.egress.protocol != Protocol::OpenResponses {
        request.fold_configuration_updates_with_removals(|index| {
            if let Some(removed) = removed.as_deref_mut() {
                removed.push(index);
            }
        });
    } else if request.has_configuration_updates() {
        let mut index = 0;
        request.items.retain_mut(|item| {
            let original_index = index;
            index += 1;
            let Some(update) = item.configuration_update_mut() else {
                return true;
            };
            if let Some(reasoning) = update.reasoning.as_mut() {
                if !capabilities.reasoning {
                    update.reasoning = None;
                } else if reasoning.target_control.as_ref().is_some_and(|control| {
                    !thinking_control_representable(pair.egress.protocol, control)
                }) {
                    reasoning.target_control = None;
                }
            }
            if !capabilities.structured_output
                || matches!(update.response_format, Some(ResponseFormat::JsonObject))
            {
                update.response_format = None;
            }
            if update.is_empty() {
                if let Some(removed) = removed.as_deref_mut() {
                    removed.push(original_index);
                }
                false
            } else {
                true
            }
        });
    }
    if request
        .reasoning
        .target_control
        .as_ref()
        .is_some_and(|control| !thinking_control_representable(pair.egress.protocol, control))
    {
        request.reasoning.target_control = None;
    }
    if !capabilities.function_calling {
        request.tools = None;
        request.tool_choice = None;
    }
    if !capabilities.parallel_tool_calls {
        request.parallel_tool_calls = None;
    }
    if !capabilities.structured_output {
        request.response_format = None;
    }
    if !capabilities.deterministic_seed {
        request.generation.seed = None;
    }
    if pair.egress.protocol == Protocol::BedrockConverse {
        request.generation.frequency_penalty = None;
        request.generation.presence_penalty = None;
    }
    if !capabilities.reasoning {
        request.reasoning = Default::default();
    }
    if matches!(
        pair.egress.protocol,
        Protocol::OpenResponses | Protocol::AnthropicMessages
    ) && matches!(request.response_format, Some(ResponseFormat::JsonObject))
    {
        request.response_format = None;
    }
    if request
        .tool_choice
        .as_ref()
        .is_some_and(|choice| match pair.egress.protocol {
            Protocol::AnthropicMessages | Protocol::OpenAICompatible => {
                matches!(choice, ToolChoice::Allowed { .. } | ToolChoice::Native(_))
            }
            Protocol::BedrockConverse => matches!(
                choice,
                ToolChoice::None | ToolChoice::Allowed { .. } | ToolChoice::Native(_)
            ),
            Protocol::CohereChat => {
                matches!(choice, ToolChoice::Allowed { .. } | ToolChoice::Native(_))
            }
            Protocol::GoogleGemini => matches!(choice, ToolChoice::Native(_)),
            _ => false,
        })
    {
        request.tool_choice = None;
    }
    if pair.ingress != pair.egress {
        if !request.parameters.native_tools.is_empty()
            && !request.parameters.native_tools.iter().any(|tool| {
                use stravia_runtime_contract::protocol::ir::NativeTool;
                match pair.egress.protocol {
                    Protocol::OpenResponses => true,
                    Protocol::AnthropicMessages | Protocol::GoogleGemini => {
                        matches!(
                            tool,
                            NativeTool::WebSearch(_) | NativeTool::CodeExecution(_)
                        )
                    }
                    _ => false,
                }
            })
            && request.tools.as_ref().is_none_or(|tools| tools.is_empty())
        {
            request.tool_choice = None;
        }
        request.meta.vendor.passthrough_safe.clear();
        let mut index = 0;
        request.items.retain(|item| {
            let original_index = index;
            index += 1;
            let keep = item.unknown_ref().is_none()
                && (matches!(
                    pair.egress.protocol,
                    Protocol::OpenResponses | Protocol::AnthropicMessages
                ) || (!item.is_compaction_trigger() && !item.is_compaction()));
            if !keep && let Some(removed) = removed.as_deref_mut() {
                removed.push(original_index);
            }
            keep
        });
    }
    if let Some(removed) = removed {
        let original_count = request.items.len() + removed.len();
        let mut first_removed = removed.iter().copied().peekable();
        let survivors: Vec<usize> = (0..original_count)
            .filter(|index| {
                if first_removed.peek() == Some(index) {
                    first_removed.next();
                    false
                } else {
                    true
                }
            })
            .collect();
        prune_items_with_removals(
            pair.egress.protocol,
            &mut request.items,
            capabilities.function_calling,
            false,
            pair.ingress == pair.egress,
            |index| removed.push(survivors[index]),
        );
        removed.sort_unstable();
    } else {
        prune_items(
            pair.egress.protocol,
            &mut request.items,
            capabilities.function_calling,
            false,
            pair.ingress == pair.egress,
        );
    }
}

/// 对象入参无法表达的调用和它关联的结果必须一起省略；绝不补空对象。
fn prune_items(
    target: Protocol,
    items: &mut Vec<stravia_runtime_contract::protocol::ir::AiItem>,
    tools_supported: bool,
    output: bool,
    preserve_blocks: bool,
) {
    prune_items_with_removals(
        target,
        items,
        tools_supported,
        output,
        preserve_blocks,
        |_| {},
    );
}

fn prune_items_with_removals(
    target: Protocol,
    items: &mut Vec<stravia_runtime_contract::protocol::ir::AiItem>,
    tools_supported: bool,
    output: bool,
    preserve_blocks: bool,
    mut removed: impl FnMut(usize),
) {
    let mut dropped_calls = std::collections::HashSet::new();
    for item in items.iter_mut() {
        prune_item(
            target,
            item,
            tools_supported,
            output,
            preserve_blocks,
            &mut dropped_calls,
        );
    }
    let mut index = 0;
    items.retain_mut(|item| {
        let original_index = index;
        index += 1;
        let keep = retain_pruned_item(target, item, tools_supported, &dropped_calls);
        if !keep {
            removed(original_index);
        }
        keep
    });
}

fn prune_item(
    target: Protocol,
    item: &mut stravia_runtime_contract::protocol::ir::AiItem,
    tools_supported: bool,
    output: bool,
    preserve_blocks: bool,
    dropped_calls: &mut std::collections::HashSet<
        stravia_runtime_contract::protocol::ir::ToolCallId,
    >,
) {
    use stravia_runtime_contract::protocol::ir::{ContentBlock, MessageContent};
    {
        if !output && target != Protocol::OpenResponses {
            // 非校验型裁剪不能把密文变成可发送的空消息；留给编码边界拒绝。
            if item.project_agent_message().is_err() {
                return;
            }
            item.join_custom_tool_text();
        }
        if item.agent_message_ref().is_some()
            || (target == Protocol::AnthropicMessages && has_compaction(item))
            || target == Protocol::OpenResponses
                && (item.is_compaction()
                    || item.is_compaction_trigger()
                    || item.is_configuration_update()
                    || item.unknown_ref().is_some()
                    || item.function_call_output_ref().is_some())
        {
            return;
        }
        if !output && let Some(meta) = item.meta.as_mut() {
            meta.strip_foreign_protocol_native(target);
        }
        if let Some(calls) = &mut item.tool_calls {
            calls.retain(|call| {
                let keep = tool_call_representable(target, call, tools_supported);
                if !keep {
                    dropped_calls.insert(call.id.clone());
                }
                keep
            });
            if calls.is_empty() {
                item.tool_calls = None;
            }
        }
        if let MessageContent::Blocks(blocks) = &mut item.content {
            if output || target != Protocol::AnthropicMessages {
                flatten_document_blocks(blocks);
            }
            let mut removed_outer_result = false;
            blocks.retain_mut(|block| {
                if output && let ContentBlock::Document {
                    source: stravia_runtime_contract::protocol::ir::DocumentSource::PlainText { data }, ..
                } = block {
                    *block = ContentBlock::Text {
                        text: std::mem::take(data).into(), cache_control: None,
                    };
                }
                if !output && target == Protocol::OpenAICompatible
                    && item.role == stravia_runtime_contract::protocol::ir::Role::Tool
                {
                    let keep = tools_supported && crate::codec::openai::compatible::encoder::tool_block_supported(block);
                    removed_outer_result |= !keep && matches!(block,
                        ContentBlock::ToolResult { tool_use_id, .. } if item.tool_call_id.as_ref() == Some(tool_use_id));
                    return keep;
                }
                let keep = !(target == Protocol::BedrockConverse
                    && item.role != stravia_runtime_contract::protocol::ir::Role::User
                    && matches!(block, ContentBlock::Document { .. } | ContentBlock::File { .. }))
                    && item_block_representable(target, block, tools_supported, output, preserve_blocks);
                if !keep {
                    match block {
                        ContentBlock::ToolUse { id, .. } | ContentBlock::ServerToolUse { id, .. } => {
                            dropped_calls.insert(id.clone());
                        }
                        _ => {}
                    }
                }
                keep
            });
            // 独立的裸块仍属于外层调用；仅剩包装结果时不能继承已被剪掉的 ID。
            if removed_outer_result
                && blocks
                    .iter()
                    .all(|b| matches!(b, ContentBlock::ToolResult { .. }))
            {
                item.tool_call_id = None;
            }
        }
    }
}

fn flatten_document_blocks(blocks: &mut Vec<stravia_runtime_contract::protocol::ir::ContentBlock>) {
    use stravia_runtime_contract::protocol::ir::{ContentBlock, DocumentSource};
    if !blocks.iter().any(|block| {
        matches!(
            block,
            ContentBlock::Document {
                source: DocumentSource::Blocks { .. },
                ..
            }
        )
    }) {
        return;
    }
    fn append(parts: &mut Vec<ContentBlock>, block: ContentBlock) {
        match block {
            ContentBlock::Document {
                source: DocumentSource::Blocks { content },
                ..
            } => content.into_iter().for_each(|block| append(parts, block)),
            block => parts.push(block),
        }
    }
    let mut parts = Vec::with_capacity(blocks.len());
    for block in std::mem::take(blocks) {
        append(&mut parts, block);
    }
    *blocks = parts;
}

fn retain_pruned_item(
    target: Protocol,
    item: &mut stravia_runtime_contract::protocol::ir::AiItem,
    tools_supported: bool,
    dropped_calls: &std::collections::HashSet<stravia_runtime_contract::protocol::ir::ToolCallId>,
) -> bool {
    use stravia_runtime_contract::protocol::ir::{ContentBlock, MessageContent};
    if target == Protocol::OpenResponses
        && (item.is_compaction()
            || item.is_compaction_trigger()
            || item.is_configuration_update()
            || item.unknown_ref().is_some()
            || item.function_call_output_ref().is_some())
    {
        return true;
    }
    if item
        .tool_call_id
        .as_ref()
        .is_some_and(|id| !tools_supported || dropped_calls.contains(id))
    {
        return false;
    }
    if let MessageContent::Blocks(blocks) = &mut item.content {
        blocks.retain(|block| {
            !matches!(block,
                ContentBlock::ToolResult { tool_use_id, .. } |
                ContentBlock::ServerToolResult { tool_use_id, .. }
                if dropped_calls.contains(tool_use_id))
        });
        if blocks.is_empty() && item.tool_calls.is_none() {
            return false;
        }
    }
    true
}

fn tool_call_representable(
    target: Protocol,
    call: &stravia_runtime_contract::protocol::ir::ToolCall,
    tools_supported: bool,
) -> bool {
    if !tools_supported {
        return false;
    }
    // PlainText tool calls (e.g. Open Responses custom_tool_call / Devin custom tools)
    // are wrapped into `{"input": raw}` on object-valued carriers and carried verbatim
    // on native custom-tool carriers.
    if call.format.is_plain_text() {
        return true;
    }
    let object_arguments = matches!(
        target,
        Protocol::GoogleGemini | Protocol::AnthropicMessages | Protocol::BedrockConverse
    );
    // Only object-valued wire carriers (or the JSON-valued gateway carrier)
    // require parsing; string-valued carriers preserve the original arguments.
    !object_arguments && target != Protocol::GatewayLanguageModel
        || serde_json::from_str::<Value>(&call.arguments)
            .is_ok_and(|args| !object_arguments || args.is_object())
}

fn is_synthetic_stravia_server_block(
    block: &stravia_runtime_contract::protocol::ir::ContentBlock,
) -> bool {
    use stravia_runtime_contract::protocol::ir::{
        ContentBlock, STRAVIA_ANTHROPIC_WEB_SEARCH_TOOL_USE_ID_PREFIX,
    };
    match block {
        ContentBlock::ServerToolUse { id, .. } => id
            .as_str()
            .starts_with(STRAVIA_ANTHROPIC_WEB_SEARCH_TOOL_USE_ID_PREFIX),
        ContentBlock::ServerToolResult { tool_use_id, .. } => tool_use_id
            .as_str()
            .starts_with(STRAVIA_ANTHROPIC_WEB_SEARCH_TOOL_USE_ID_PREFIX),
        _ => false,
    }
}

fn item_block_representable(
    target: Protocol,
    block: &stravia_runtime_contract::protocol::ir::ContentBlock,
    tools_supported: bool,
    output: bool,
    preserve_blocks: bool,
) -> bool {
    use stravia_runtime_contract::protocol::ir::ContentBlock;
    // Stravia-synthesized Anthropic server tool blocks carry empty `encrypted_content`
    // and are client-facing projections only; multi-turn replay restores the real
    // tool context through Platform History Markers instead of forwarding these blocks.
    if !output && is_synthetic_stravia_server_block(block) {
        return false;
    }
    if output
        && target == Protocol::AnthropicMessages
        && tools_supported
        && matches!(
            block,
            ContentBlock::ServerToolUse { .. }
                | ContentBlock::ServerToolResult {
                    server_type: Some(_),
                    ..
                }
        )
    {
        return true;
    }
    let native = preserve_blocks
        && target == Protocol::AnthropicMessages
        && tools_supported
        && matches!(
            block,
            ContentBlock::ServerToolUse { .. } | ContentBlock::ServerToolResult { .. }
        );
    if native {
        return true;
    }
    let keep = match block {
        ContentBlock::ToolResult { .. } if target == Protocol::OpenAICompatible => {
            tools_supported
                && crate::codec::openai::compatible::encoder::tool_block_supported(block)
        }
        ContentBlock::ToolResult {
            content,
            content_kind,
            ..
        } if target == Protocol::GoogleGemini => {
            tools_supported
                && crate::codec::google::gemini::encoder::tool_result_content_is_supported(
                    content,
                    *content_kind,
                )
        }
        ContentBlock::ToolUse { input, .. } => {
            tools_supported
                && (!matches!(
                    target,
                    Protocol::GoogleGemini
                        | Protocol::AnthropicMessages
                        | Protocol::BedrockConverse
                ) || input.is_object())
        }
        ContentBlock::ServerToolUse { .. } | ContentBlock::ServerToolResult { .. }
            if target == Protocol::AnthropicMessages =>
        {
            false
        }
        ContentBlock::ToolResult { .. } | ContentBlock::ServerToolResult { .. } => {
            tools_supported && request_block_representable(target, block)
        }
        _ => {
            request_block_representable(target, block)
                || output
                    && matches!(
                        target,
                        Protocol::OpenResponses
                            | Protocol::OpenAICompatible
                            | Protocol::AnthropicMessages
                    )
                    && matches!(block, ContentBlock::Refusal { .. })
                || output
                    && matches!(
                        target,
                        Protocol::OpenResponses
                            | Protocol::OpenAICompatible
                            | Protocol::AnthropicMessages
                            | Protocol::GoogleGemini
                    )
                    && matches!(block, ContentBlock::PlatformToolActivity(_))
        }
    };
    keep && (!output
        || target != Protocol::OpenResponses
        || matches!(
            block,
            ContentBlock::Text { .. }
                | ContentBlock::Refusal { .. }
                | ContentBlock::ToolUse { .. }
                | ContentBlock::Reasoning { .. }
                | ContentBlock::Thinking { .. }
                | ContentBlock::PlatformToolActivity(_)
                | ContentBlock::Compaction { .. }
                | ContentBlock::CompactionTrigger { .. }
                | ContentBlock::ConfigurationUpdate(_)
        ))
}

fn item_needs_pruning(
    target: Protocol,
    item: &stravia_runtime_contract::protocol::ir::AiItem,
    tools_supported: bool,
    output: bool,
    preserve_blocks: bool,
) -> bool {
    use stravia_runtime_contract::protocol::ir::MessageContent;
    let passthrough = target == Protocol::OpenResponses
        && (item.agent_message_ref().is_some()
            || item.is_compaction()
            || item.is_compaction_trigger()
            || item.is_configuration_update()
            || item.unknown_ref().is_some()
            || item.function_call_output_ref().is_some());
    if !output
        && item
            .meta
            .as_ref()
            .is_some_and(|meta| meta.has_foreign_protocol_native(target))
    {
        return true;
    }
    if item.tool_call_id.is_some() && !tools_supported {
        return true;
    }
    if !passthrough
        && item.tool_calls.as_ref().is_some_and(|calls| {
            calls.is_empty()
                || calls
                    .iter()
                    .any(|call| !tool_call_representable(target, call, tools_supported))
        })
    {
        return true;
    }
    matches!(&item.content, MessageContent::Blocks(blocks)
    if blocks.is_empty() && item.tool_calls.is_none()
        || !passthrough && blocks.iter().any(|block| {
            !item_block_representable(target, block, tools_supported, output, preserve_blocks)
                || output && matches!(block,
                    stravia_runtime_contract::protocol::ir::ContentBlock::Document {
                        source: stravia_runtime_contract::protocol::ir::DocumentSource::PlainText { .. }
                            | stravia_runtime_contract::protocol::ir::DocumentSource::Blocks { .. },
                        ..
                    })
        }))
}

fn thinking_control_representable(
    protocol: Protocol,
    control: &stravia_runtime_contract::thinking::TargetThinkingControl,
) -> bool {
    !control.is_hidden() && protocol.represents_target_thinking_control(control)
}

fn request_block_representable(
    target: Protocol,
    block: &stravia_runtime_contract::protocol::ir::ContentBlock,
) -> bool {
    use crate::attachment::{
        AttachmentKind, attachment_block_supported, inline_media_type_supported,
    };
    use stravia_runtime_contract::protocol::ir::{ContentBlock, MediaSource};

    // 媒体块的种类级能力来自 `attachment` 的交付能力表；来源变体与 Bedrock/Anthropic
    // 的角色、MIME 限制仍按各 encoder 的实际载体在下面逐项判断。
    // 思考块由 thinking replay 按来源剥离受保护载荷，再由出口 codec 决定原生承载或
    // 降级为正文；无法承载的受保护载荷按契约忽略，不属于意外丢失。
    if matches!(block, ContentBlock::RedactedThinking { .. }) {
        return target == Protocol::AnthropicMessages;
    }
    if matches!(
        block,
        ContentBlock::Thinking { .. } | ContentBlock::Reasoning { .. }
    ) {
        return true;
    }
    // 供应商音频 ID 不是可跨协议使用的 Gemini 文件 URI，也不能当作 MP3 字节。
    if let ContentBlock::Audio { source } = block {
        return match source {
            MediaSource::FileId { .. } => target == Protocol::OpenResponses,
            MediaSource::Base64 { media_type, .. } => {
                crate::attachment::attachment_delivery(target, AttachmentKind::Audio).inline
                    && inline_media_type_supported(target, AttachmentKind::Audio, media_type)
            }
            MediaSource::Url(_) => {
                crate::attachment::attachment_delivery(target, AttachmentKind::Audio).url
            }
        };
    }
    match target {
        Protocol::AnthropicMessages => match block {
            ContentBlock::Text { .. }
            | ContentBlock::Document { .. }
            | ContentBlock::ToolUse { .. }
            | ContentBlock::ToolResult { .. } => true,
            ContentBlock::Image { source, .. } => match source {
                MediaSource::Url(_) | MediaSource::FileId { .. } => true,
                MediaSource::Base64 { media_type, .. } => {
                    inline_media_type_supported(target, AttachmentKind::Image, media_type)
                }
            },
            ContentBlock::File { source, media_type } => match source {
                MediaSource::FileId { .. } => true,
                MediaSource::Url(_) => media_type
                    .as_deref()
                    .is_none_or(|mime| mime == "application/pdf"),
                MediaSource::Base64 {
                    media_type: source_type,
                    ..
                } => {
                    inline_media_type_supported(target, AttachmentKind::File, source_type)
                        && media_type.as_ref().is_none_or(|mime| mime == source_type)
                }
            },
            _ => false,
        },
        Protocol::GoogleGemini => {
            matches!(
                block,
                ContentBlock::Text { .. }
                    | ContentBlock::ToolUse { .. }
                    | ContentBlock::ToolResult { .. }
                    | ContentBlock::ExecutableCode { .. }
                    | ContentBlock::CodeExecutionResult { .. }
            ) || attachment_block_supported(target, block)
        }
        Protocol::OpenAICompatible => {
            matches!(
                block,
                ContentBlock::Text { .. }
                    | ContentBlock::Refusal { .. }
                    | ContentBlock::ToolUse { .. }
                    | ContentBlock::ToolResult { .. }
            ) || attachment_block_supported(target, block)
        }
        Protocol::OpenResponses => {
            matches!(
                block,
                ContentBlock::Text { .. }
                    | ContentBlock::Refusal { .. }
                    | ContentBlock::ToolUse { .. }
                    | ContentBlock::ToolResult { .. }
            ) || match block {
                // file id 没有 input_video 载体，视频只能是 URL 或内联。
                ContentBlock::Video { source, .. } => !matches!(source, MediaSource::FileId { .. }),
                _ => attachment_block_supported(target, block),
            }
        }
        Protocol::BedrockConverse => {
            matches!(
                block,
                ContentBlock::Text { .. }
                    | ContentBlock::Image {
                        source: stravia_runtime_contract::protocol::ir::MediaSource::Base64 { .. },
                        ..
                    }
                    | ContentBlock::ToolUse { .. }
                    | ContentBlock::ToolResult { .. }
            ) || matches!(
                block,
                ContentBlock::Document {
                    source: stravia_runtime_contract::protocol::ir::DocumentSource::PlainText { .. },
                    ..
                }
            ) || matches!(block, ContentBlock::Document {
            source: stravia_runtime_contract::protocol::ir::DocumentSource::Base64Pdf { data }, ..
        } if !data.is_empty())
                || matches!(block, ContentBlock::File {
            source: stravia_runtime_contract::protocol::ir::MediaSource::Base64 { media_type: source_type, data },
            media_type,
        } if !data.is_empty() && inline_media_type_supported(
            target,
            AttachmentKind::File,
            media_type.as_deref().unwrap_or(source_type)))
        }
        Protocol::CohereChat | Protocol::WatsonxTextChat | Protocol::GatewayLanguageModel => {
            matches!(
                block,
                ContentBlock::Text { .. }
                    | ContentBlock::ToolUse { .. }
                    | ContentBlock::ToolResult { .. }
            ) || attachment_block_supported(target, block)
        }
    }
}

fn open_responses_output_item_representable(
    item: &stravia_runtime_contract::protocol::ir::AiItem,
) -> bool {
    if item.agent_message_ref().is_some()
        || item.is_compaction()
        || item.is_compaction_trigger()
        || item.is_configuration_update()
    {
        return true;
    }
    if let Some(raw) = item.unknown_ref() {
        return raw
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(crate::codec::open_responses::is_registered_extension_item);
    }
    if item.function_call_ref().is_some() {
        return true;
    }
    if let Some((_, content)) = item.function_call_output_ref() {
        return crate::codec::open_responses::encoder::tool_output_representable(content);
    }
    match &item.content {
        stravia_runtime_contract::protocol::ir::MessageContent::Text(_) => {
            item.role == stravia_runtime_contract::protocol::ir::Role::Assistant
        }
        stravia_runtime_contract::protocol::ir::MessageContent::Blocks(blocks) => item.role
            == stravia_runtime_contract::protocol::ir::Role::Assistant
            && (item
                .tool_calls
                .as_ref()
                .is_some_and(|calls| !calls.is_empty())
                || blocks.iter().any(|block| {
                    matches!(
                        block,
                        stravia_runtime_contract::protocol::ir::ContentBlock::Text { .. }
                            | stravia_runtime_contract::protocol::ir::ContentBlock::Refusal { .. }
                            | stravia_runtime_contract::protocol::ir::ContentBlock::ToolUse { .. }
                            | stravia_runtime_contract::protocol::ir::ContentBlock::Reasoning { .. }
                            | stravia_runtime_contract::protocol::ir::ContentBlock::Thinking { .. }
                            | stravia_runtime_contract::protocol::ir::ContentBlock::PlatformToolActivity(_)
                    )
                })),
    }
}

fn canonicalized_google_stream_metadata(raw: &str) -> bool {
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|value| value.get("__google_response_metadata").cloned())
        .and_then(|value| value.as_object().cloned())
        .is_some_and(|metadata| {
            metadata.keys().all(|key| {
                matches!(
                    key.as_str(),
                    "usageMetadata" | "modelVersion" | "responseId"
                )
            })
        })
}

fn prune_response(pair: ProtocolPair, response: &AiResponse) -> std::borrow::Cow<'_, AiResponse> {
    use std::borrow::Cow;
    let target = pair.ingress.protocol;
    let native = pair.ingress == pair.egress;
    let changed = response.items.iter().any(|item| {
        item_needs_pruning(target, item, true, true, native)
            || !native && !response_item_representable(target, item)
    }) || !native
        && (!response.vendor.passthrough_safe.is_empty()
            || response
                .vendor
                .egress
                .contains_key("__openai_native_choices")
            || response
                .vendor
                .egress
                .contains_key("__openai_native_choice_index")
            || response
                .vendor
                .egress
                .contains_key("__google_native_candidate_index")
            || response
                .vendor
                .egress
                .contains_key("__google_native_candidates"));
    if !changed {
        return Cow::Borrowed(response);
    }
    let mut response = response.clone();
    prune_items(target, &mut response.items, true, true, native);
    if !native {
        response.vendor.passthrough_safe.clear();
        response.vendor.egress.remove("__openai_native_choices");
        response
            .vendor
            .egress
            .remove("__openai_native_choice_index");
        response
            .vendor
            .egress
            .remove("__google_native_candidate_index");
        response.vendor.egress.remove("__google_native_candidates");
        response
            .items
            .retain(|item| response_item_representable(target, item));
    }
    Cow::Owned(response)
}

fn response_item_representable(
    target: Protocol,
    item: &stravia_runtime_contract::protocol::ir::AiItem,
) -> bool {
    if target == Protocol::OpenResponses {
        open_responses_output_item_representable(item)
    } else {
        item.agent_message_ref().is_none()
            && !item.is_compaction()
            && !item.is_compaction_trigger()
            && item.unknown_ref().is_none()
    }
}

fn prune_delta(
    pair: ProtocolPair,
    delta: &AiStreamDelta,
) -> Option<std::borrow::Cow<'_, AiStreamDelta>> {
    use std::borrow::Cow::{Borrowed, Owned};
    let target = pair.ingress.protocol;
    match delta {
        AiStreamDelta::ItemDone { index, item } => {
            if !response_item_representable(target, item) {
                return None;
            }
            if !item_needs_pruning(target, item, true, true, false) {
                return Some(Borrowed(delta));
            }
            let mut item = item.clone();
            let mut dropped_calls = std::collections::HashSet::new();
            prune_item(target, &mut item, true, true, false, &mut dropped_calls);
            if !retain_pruned_item(target, &mut item, true, &dropped_calls)
                || !response_item_representable(target, &item)
            {
                return None;
            }
            Some(Owned(AiStreamDelta::ItemDone {
                index: *index,
                item,
            }))
        }
        AiStreamDelta::ThinkingSignature(_)
            if !matches!(
                target,
                Protocol::AnthropicMessages
                    | Protocol::GoogleGemini
                    | Protocol::OpenAICompatible
                    | Protocol::OpenResponses
            ) =>
        {
            None
        }
        AiStreamDelta::RefusalDelta(_) | AiStreamDelta::RefusalDeltaWithIndex { .. }
            if !matches!(
                target,
                Protocol::OpenResponses | Protocol::OpenAICompatible | Protocol::AnthropicMessages
            ) =>
        {
            None
        }
        AiStreamDelta::TextDeltaWithMetadata { text, .. }
            if !matches!(target, Protocol::OpenResponses | Protocol::OpenAICompatible) =>
        {
            Some(Owned(AiStreamDelta::TextDelta(text.clone())))
        }
        AiStreamDelta::ThinkingDeltaWithMetadata { text, .. }
            if target != Protocol::OpenResponses =>
        {
            Some(Owned(AiStreamDelta::ThinkingDelta(text.clone())))
        }
        AiStreamDelta::Unknown { raw }
            if target == Protocol::OpenResponses
                && serde_json::from_str::<Value>(raw)
                    .ok()
                    .and_then(|value| {
                        value
                            .get("type")
                            .and_then(Value::as_str)
                            .map(crate::codec::open_responses::is_registered_extension_item)
                    })
                    .unwrap_or(false) =>
        {
            Some(Borrowed(delta))
        }
        AiStreamDelta::Unknown { raw }
            if pair.egress.protocol == Protocol::GoogleGemini
                && canonicalized_google_stream_metadata(raw) =>
        {
            Some(Borrowed(delta))
        }
        AiStreamDelta::Unknown { .. } => None,
        _ => Some(Borrowed(delta)),
    }
}

#[cfg(test)]
mod tests;
