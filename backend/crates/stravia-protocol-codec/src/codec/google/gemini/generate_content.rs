//! Google Generative AI (`POST /v1beta/models/:model:generateContent`).
//!
//! Wire version `v1beta` matches Google's URL versioning.
//!
//! `override_model_in_body` is true: the encoder embeds the actual model name
//! in the request body / URL path rather than a top-level `model` field.

use crate::registry::EndpointRegistration;
use stravia_runtime_contract::protocol::ids::EndpointCapabilities;
use stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
use stravia_runtime_contract::protocol::ids::ProtocolEndpoint;

use crate::transform::{ProtocolAdapter, TransformError, WireStreamDecoder, WireStreamEncoder};
use http::header::HeaderMap;
use serde_json::Value;
use stravia_runtime_contract::protocol::ir::AiRequest;
use stravia_runtime_contract::protocol::ir::AiResponse;

pub struct GoogleGenerateContentV1Beta;

const CAPS: EndpointCapabilities = EndpointCapabilities {
    streaming: true,
    tools: true,
    reasoning: true,
    override_model_in_body: true,
    ingress_routes: &[("POST", "/v1beta/models/:model_action")],
    ..EndpointCapabilities::CHAT_STANDARD
};

impl ProtocolAdapter for GoogleGenerateContentV1Beta {
    fn id(&self) -> ProtocolEndpoint {
        GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA
    }

    fn capabilities(&self) -> &'static EndpointCapabilities {
        &CAPS
    }

    fn decode_request(&self, body: Value) -> anyhow::Result<AiRequest> {
        super::decoder::GoogleDecoder.decode_request(body)
    }

    fn project_vendor_instructions(
        &self,
        _request: &mut AiRequest,
        _capability: stravia_runtime_contract::protocol::ids::MidConversationSystem,
    ) -> Result<crate::transform::EncodedRequestDiagnostics, &'static str> {
        // Gemini 恢复重放边界后才投影，不提前改角色，也不伪造降级数。
        Ok(Default::default())
    }

    fn prepare_request(&self, request: &mut AiRequest) -> anyhow::Result<()> {
        stravia_runtime_contract::protocol::ir::instructions::materialize_inline_instructions(
            &mut request.items,
        )
        .map_err(anyhow::Error::msg)?;
        Ok(())
    }

    fn encode_request(&self, request: AiRequest) -> anyhow::Result<(Value, HeaderMap)> {
        super::encoder::GoogleEncoder.encode_request(request)
    }

    fn request_path(&self, model: &str, stream: bool) -> String {
        super::encoder::GoogleEncoder.egress_path(model, stream)
    }

    fn decode_response(&self, body: Value) -> anyhow::Result<AiResponse> {
        super::stream::GoogleResponseParser.parse_response(body)
    }

    fn encode_response(&self, response: &AiResponse) -> Value {
        super::stream::GoogleResponseFormatter.format_response(response)
    }

    fn stream_decoder(&self) -> Result<WireStreamDecoder, TransformError> {
        Ok(WireStreamDecoder::Google(
            super::stream::GoogleStreamParser::new(),
        ))
    }

    fn stream_encoder(&self) -> Result<WireStreamEncoder, TransformError> {
        Ok(WireStreamEncoder::Google(
            super::stream::GoogleStreamFormatter::new(),
        ))
    }
}

inventory::submit! {
    EndpointRegistration { make: || Box::new(GoogleGenerateContentV1Beta) }
}
