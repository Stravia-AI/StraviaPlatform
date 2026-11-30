//! IBM watsonx.ai Text Chat wire adapter.
//!
//! watsonx preserves the OpenAI-compatible message and response shapes but
//! names the model field `model_id` and routes streaming requests separately.
//! Authentication and `project_id` injection remain vendor concerns.

use serde_json::Value;
use stravia_protocol_contract::protocol::ids::{
    EndpointCapabilities, OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1, ProtocolEndpoint,
    WATSONX_TEXT_CHAT_V1,
};
use stravia_protocol_contract::protocol::ir::{AiRequest, AiResponse};

use crate::codec::{PrivateAdapter, PrivateStreamDecoder};

pub struct WatsonxTextChatV1;

const CAPS: EndpointCapabilities = EndpointCapabilities {
    streaming: true,
    tools: true,
    reasoning: true,
    override_model_in_body: false,
    ingress_routes: &[],
    ..EndpointCapabilities::CHAT_STANDARD
};

impl PrivateAdapter for WatsonxTextChatV1 {
    fn id(&self) -> ProtocolEndpoint {
        WATSONX_TEXT_CHAT_V1
    }
    fn capabilities(&self) -> &'static EndpointCapabilities {
        &CAPS
    }

    #[cfg(test)]
    fn decode_request(&self, mut body: Value) -> anyhow::Result<AiRequest> {
        use stravia_protocol_codec::codec::openai::compatible::chat_completions::OpenAIChatCompletionsV1;
        use stravia_protocol_codec::transform::ProtocolAdapter as _;

        let object = body
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("watsonx request body must be an object"))?;
        if let Some(model) = object.remove("model_id") {
            object.insert("model".into(), model);
        }
        if !object.contains_key("tool_choice")
            && let Some(choice) = object.remove("tool_choice_option")
        {
            object.insert("tool_choice".into(), choice);
        }
        let mut request = OpenAIChatCompletionsV1.decode_request(body)?;
        request.normalize_parameters();
        request.meta.source_protocol = Some(WATSONX_TEXT_CHAT_V1);
        Ok(request)
    }

    fn encode_request(
        &self,
        mut request: AiRequest,
    ) -> anyhow::Result<(Value, Vec<(String, String)>)> {
        stravia_vendor_common::ensure_native_platform();
        request.normalize_parameters();
        let encoded = stravia_vendor_sdk::codec::encode_request(
            &OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1.to_string(),
            &request,
        )
        .map_err(|err| anyhow::anyhow!(err.message))?;
        let mut body = encoded.body;
        let object = body
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("OpenAI encoder returned a non-object"))?;
        if let Some(model) = object.remove("model") {
            object.insert("model_id".into(), model);
        }
        // IBM's text/chat contract is not the complete OpenAI request contract.
        // https://ibm.github.io/watsonx-ai-node-sdk/interfaces/1_4_x.WatsonXAI.TextChatParams.html
        object.retain(|name, _| {
            matches!(
                name.as_str(),
                "model_id"
                    | "messages"
                    | "temperature"
                    | "top_p"
                    | "max_tokens"
                    | "frequency_penalty"
                    | "presence_penalty"
                    | "n"
                    | "logprobs"
                    | "top_logprobs"
                    | "response_format"
                    | "tools"
                    | "tool_choice"
            )
        });
        if object.get("tool_choice").is_some_and(Value::is_string)
            && let Some(choice) = object.remove("tool_choice")
        {
            object.insert("tool_choice_option".into(), choice);
        }
        Ok((body, encoded.headers))
    }

    fn request_path(&self, _model: &str, stream: bool) -> String {
        if stream {
            "/ml/v1/text/chat_stream".into()
        } else {
            "/ml/v1/text/chat".into()
        }
    }

    fn decode_response(&self, mut body: Value) -> anyhow::Result<AiResponse> {
        stravia_vendor_common::ensure_native_platform();
        if body.get("model").is_none()
            && let Some(model) = body.get("model_id").cloned()
            && let Some(object) = body.as_object_mut()
        {
            object.insert("model".into(), model);
        }
        let bytes = serde_json::to_vec(&body)?;
        stravia_vendor_sdk::codec::decode_response(
            &OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1.to_string(),
            &bytes,
            None,
        )
        .map_err(|err| anyhow::anyhow!(err.message))
    }

    #[cfg(test)]
    fn encode_response(&self, response: &AiResponse) -> Value {
        use stravia_protocol_codec::codec::openai::compatible::chat_completions::OpenAIChatCompletionsV1;
        use stravia_protocol_codec::transform::ProtocolAdapter as _;

        let mut body = OpenAIChatCompletionsV1.encode_response(response);
        if let Some(object) = body.as_object_mut()
            && let Some(model) = object.remove("model")
        {
            object.insert("model_id".into(), model);
        }
        body
    }

    fn open_stream_decoder(&self) -> Result<PrivateStreamDecoder, stravia_vendor_sdk::PluginError> {
        stravia_vendor_common::ensure_native_platform();
        stravia_vendor_sdk::codec::open_stream_decoder(
            &OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1.to_string(),
            None,
        )
        .map(PrivateStreamDecoder::Host)
        .map_err(|err| err.into_response_plugin_error())
    }
}

#[cfg(test)]
mod tests;
