pub(crate) mod bedrock;
pub(crate) mod cohere;
pub(crate) mod gateway;
pub(crate) mod watsonx;

use serde_json::Value;
use stravia_protocol_contract::protocol::ids::{EndpointCapabilities, ProtocolEndpoint};
use stravia_protocol_contract::protocol::ir::{AiErrorKind, AiRequest, AiResponse, AiStreamDelta};
use stravia_vendor_common::common;
use stravia_vendor_sdk::PluginError;

pub(crate) use bedrock::BedrockConverseV1;
pub(crate) use cohere::CohereChatV2;
pub(crate) use gateway::GatewayLanguageModelV4;
pub(crate) use watsonx::WatsonxTextChatV1;

/// Outbound-only wire adapter interface for base-private protocols (`bedrock`,
/// `cohere`, `gateway`, `watsonx`). Standard protocols run natively in the host
/// via `stravia:codec/transform@1.0.0`.
pub(crate) trait PrivateAdapter: Sync {
    fn id(&self) -> ProtocolEndpoint;
    fn capabilities(&self) -> &'static EndpointCapabilities;
    fn encode_request(&self, request: AiRequest) -> anyhow::Result<(Value, Vec<(String, String)>)>;
    fn encode_request_with_metadata(
        &self,
        request: AiRequest,
        _metadata: Option<&stravia_vendor_sdk::ModelMetadata>,
    ) -> anyhow::Result<(Value, Vec<(String, String)>)> {
        self.encode_request(request)
    }
    fn request_path(&self, model: &str, stream: bool) -> String;
    fn decode_response(&self, body: Value) -> anyhow::Result<AiResponse>;
    fn open_stream_decoder(&self) -> Result<PrivateStreamDecoder, PluginError>;

    #[cfg(test)]
    fn decode_request(&self, body: Value) -> anyhow::Result<AiRequest>;

    #[cfg(test)]
    fn encode_response(&self, response: &AiResponse) -> Value;
}

pub(crate) enum PrivateStreamDecoder {
    Bedrock(bedrock::BedrockStreamParser),
    Cohere {
        parser: cohere::CohereStreamParser,
        pending_utf8: Vec<u8>,
    },
    Gateway {
        parser: gateway::GatewayStreamParser,
        pending_utf8: Vec<u8>,
    },
    Host(stravia_vendor_sdk::codec::StreamDecoder),
}

impl PrivateStreamDecoder {
    pub(crate) fn decode_chunk(&mut self, chunk: &[u8]) -> Result<Vec<AiStreamDelta>, PluginError> {
        match self {
            Self::Bedrock(parser) => parser.parse_chunk(chunk).map_err(|err| {
                common::model_error(
                    AiErrorKind::ServerError,
                    format!("invalid Bedrock Converse stream: {err}"),
                )
            }),
            Self::Cohere {
                parser,
                pending_utf8,
            } => decode_utf8_chunk(pending_utf8, |text| parser.parse_chunk(text)),
            Self::Gateway {
                parser,
                pending_utf8,
            } => decode_utf8_chunk(pending_utf8, |text| parser.parse_chunk(text)),
            Self::Host(decoder) => decoder
                .decode_chunk(chunk)
                .map_err(|err| err.into_response_plugin_error()),
        }
    }

    pub(crate) fn finish(&mut self) -> Result<Vec<AiStreamDelta>, PluginError> {
        match self {
            Self::Bedrock(parser) => parser.finish().map_err(|err| {
                common::model_error(
                    AiErrorKind::ServerError,
                    format!("incomplete Bedrock Converse stream: {err}"),
                )
            }),
            Self::Cohere {
                parser,
                pending_utf8,
            } => {
                if !pending_utf8.is_empty() {
                    return Err(common::model_error(
                        AiErrorKind::ServerError,
                        "Cohere stream ended in the middle of a UTF-8 sequence",
                    ));
                }
                parser.finish().map_err(|err| {
                    common::model_error(
                        AiErrorKind::ServerError,
                        format!("incomplete Cohere stream: {err}"),
                    )
                })
            }
            Self::Gateway {
                parser,
                pending_utf8,
            } => {
                if !pending_utf8.is_empty() {
                    return Err(common::model_error(
                        AiErrorKind::ServerError,
                        "Gateway stream ended in the middle of a UTF-8 sequence",
                    ));
                }
                parser.finish().map_err(|err| {
                    common::model_error(
                        AiErrorKind::ServerError,
                        format!("incomplete Gateway stream: {err}"),
                    )
                })
            }
            Self::Host(decoder) => decoder
                .finish()
                .map_err(|err| err.into_response_plugin_error()),
        }
    }
}

fn decode_utf8_chunk(
    pending: &mut Vec<u8>,
    mut parse: impl FnMut(&str) -> anyhow::Result<Vec<AiStreamDelta>>,
) -> Result<Vec<AiStreamDelta>, PluginError> {
    match std::str::from_utf8(pending) {
        Ok(text) => {
            let deltas = parse(text).map_err(|err| {
                common::model_error(AiErrorKind::ServerError, format!("invalid stream: {err}"))
            })?;
            pending.clear();
            Ok(deltas)
        }
        Err(err) if err.error_len().is_none() => {
            let valid_up_to = err.valid_up_to();
            if valid_up_to == 0 {
                return Ok(Vec::new());
            }
            let deltas = parse(
                std::str::from_utf8(&pending[..valid_up_to])
                    .expect("bytes before valid_up_to are valid UTF-8"),
            )
            .map_err(|err| {
                common::model_error(AiErrorKind::ServerError, format!("invalid stream: {err}"))
            })?;
            pending.drain(..valid_up_to);
            Ok(deltas)
        }
        Err(err) => Err(common::model_error(
            AiErrorKind::ServerError,
            format!("stream contained invalid UTF-8: {err}"),
        )),
    }
}

/// Project only text carriers from a content-block array, never business JSON.
fn tool_result_block_text(block: &Value) -> Option<&str> {
    match block.get("type").and_then(Value::as_str) {
        Some("text" | "input_text" | "output_text") | None => {
            block.get("text").and_then(Value::as_str)
        }
        _ => None,
    }
}

fn tool_result_text_value(
    content: &Value,
    kind: Option<stravia_protocol_contract::protocol::ir::ToolResultContentKind>,
) -> anyhow::Result<String> {
    use stravia_protocol_contract::protocol::ir::ToolResultContentKind;
    if let Some(text) = content.as_str() {
        return Ok(text.to_owned());
    }
    if kind == Some(ToolResultContentKind::ContentBlocks) {
        return Ok(content
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(tool_result_block_text)
            .collect());
    }
    Ok(serde_json::to_string(content)?)
}

pub(crate) fn adapter(protocol: &str) -> Option<&'static dyn PrivateAdapter> {
    match protocol.trim().to_ascii_lowercase().as_str() {
        "bedrock" | "bedrock-converse" | "bedrock-converse/converse/v1" => Some(&BedrockConverseV1),
        "cohere" | "cohere-chat" | "cohere-chat/chat/v2" => Some(&CohereChatV2),
        "gateway" | "gateway-language-model" | "gateway-language-model/language-model/v4" => {
            Some(&GatewayLanguageModelV4)
        }
        "watsonx" | "watsonx-text-chat" | "watsonx-text-chat/chat/v1" => Some(&WatsonxTextChatV1),
        _ => None,
    }
}
