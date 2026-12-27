//! Anthropic Messages API (`POST /v1/messages`).
//!
//! Wire version is the schema date `2023-06-01` (the `anthropic-version` header
//! the API requires), not the URL prefix `v1`.

use crate::registry::EndpointRegistration;
use stravia_runtime_contract::protocol::ids::ANTHROPIC_MESSAGES_2023_06_01;
use stravia_runtime_contract::protocol::ids::EndpointCapabilities;
use stravia_runtime_contract::protocol::ids::ProtocolEndpoint;

use crate::transform::{ProtocolAdapter, TransformError, WireStreamDecoder, WireStreamEncoder};
use http::header::HeaderMap;
use serde_json::Value;
use stravia_runtime_contract::protocol::ir::AiRequest;
use stravia_runtime_contract::protocol::ir::AiResponse;

pub struct AnthropicMessages2023;

const CAPS: EndpointCapabilities = EndpointCapabilities {
    streaming: true,
    tools: true,
    structured_output: true,
    deterministic_seed: false,
    reasoning: true,
    override_model_in_body: false,
    ingress_routes: &[("POST", "/v1/messages")],
    extended_reasoning: true,
    ..EndpointCapabilities::CHAT_STANDARD
};

impl ProtocolAdapter for AnthropicMessages2023 {
    fn id(&self) -> ProtocolEndpoint {
        ANTHROPIC_MESSAGES_2023_06_01
    }

    fn capabilities(&self) -> &'static EndpointCapabilities {
        &CAPS
    }

    fn decode_request(&self, body: Value) -> anyhow::Result<AiRequest> {
        super::decoder::AnthropicDecoder.decode_request(body)
    }

    fn project_vendor_instructions(
        &self,
        request: &mut AiRequest,
        capability: stravia_runtime_contract::protocol::ids::MidConversationSystem,
    ) -> Result<crate::transform::EncodedRequestDiagnostics, &'static str> {
        super::encoder::apply_instruction_capability_with_downgraded_count(request, capability)
            .map(crate::transform::EncodedRequestDiagnostics::counted)
    }

    fn prepare_request(&self, request: &mut AiRequest) -> anyhow::Result<()> {
        use stravia_runtime_contract::protocol::ir::instructions::{
            preserve_inline_boundary, validate_before_split,
        };
        anyhow::ensure!(
            request.parameters.compaction.is_none()
                && !request
                    .items
                    .iter()
                    .any(crate::ir_semantics::has_compaction),
            "Anthropic compaction is unsupported"
        );
        let leading = validate_before_split(&request.items).map_err(anyhow::Error::msg)?;
        preserve_inline_boundary(&mut request.items[leading..]).map_err(anyhow::Error::msg)
    }

    fn encode_request(&self, request: AiRequest) -> anyhow::Result<(Value, HeaderMap)> {
        super::encoder::AnthropicEncoder.encode_request(request)
    }

    fn request_path(&self, model: &str, stream: bool) -> String {
        super::encoder::AnthropicEncoder.egress_path(model, stream)
    }

    fn decode_response(&self, body: Value) -> anyhow::Result<AiResponse> {
        super::stream::AnthropicResponseParser.parse_response(body)
    }

    fn encode_response(&self, response: &AiResponse) -> Value {
        super::stream::AnthropicResponseFormatter.format_response(response)
    }

    fn stream_decoder(&self) -> Result<WireStreamDecoder, TransformError> {
        Ok(WireStreamDecoder::Anthropic(
            super::stream::AnthropicStreamParser::new(),
        ))
    }

    fn stream_encoder(&self) -> Result<WireStreamEncoder, TransformError> {
        Ok(WireStreamEncoder::Anthropic(
            super::stream::AnthropicStreamFormatter::new(),
        ))
    }
}

inventory::submit! {
    EndpointRegistration { make: || Box::new(AnthropicMessages2023) }
}
