//! 请求、正文依次占用同一 Store 的单槽；只有实际导入 inference 的组件才接收句柄。
use super::{
    HttpResponseResource, NetOptionsResource, RuntimeError, StoreState, WebSocketResource,
    convert_input,
    host_platform::{MAX_CODEC_REQUEST_PAYLOAD_BYTES, codec_err},
    net_http, net_types, net_ws,
    phase_stats::{STATS, Stats},
    to_net_failure, wit_codec, wit_types,
};
use crate::bindings::stravia::inference::http;
use serde_json::Value;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering::Relaxed},
};
use stravia_protocol_contract::protocol::{
    ids::{
        ANTHROPIC_MESSAGES_2023_06_01, GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
        OPEN_RESPONSES_2026_04_24, OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1, ProtocolEndpoint,
    },
    ir::compaction::native_compaction_requested,
};
use stravia_vendor_common::{
    parameters::{self, TargetControls},
    thinking,
};
use stravia_vendor_sdk::{
    AiRequest, Operation, ProviderSnapshot,
    codec::{EncodePatch, ReasoningField, RequestAdjustment},
    wit::types,
};
use wasmtime::component::Resource;

pub enum ExecutionInput {
    Encoded(types::OperationInput),
    Inference {
        provider: types::ProviderSnapshot,
        request: Arc<AiRequest>,
    },
}
impl From<types::OperationInput> for ExecutionInput {
    fn from(value: types::OperationInput) -> Self {
        Self::Encoded(value)
    }
}
impl ExecutionInput {
    pub(super) fn provider(
        &self,
        operation: Operation,
    ) -> Result<&types::ProviderSnapshot, RuntimeError> {
        match self {
            Self::Encoded(input) => Ok(&input.provider),
            Self::Inference { provider, .. } if operation == Operation::Infer => Ok(provider),
            _ => Err(RuntimeError::InvalidOutput),
        }
    }
    pub(super) fn prepare(
        self,
        handles: bool,
    ) -> Result<(wit_types::OperationInput, Option<Handles>), RuntimeError> {
        let (mut provider, request) = match self {
            Self::Encoded(input) => return Ok((convert_input(input), None)),
            Self::Inference { provider, request } => (provider, request),
        };
        let (input, slot) = if handles
            && let Some(protocol) = ProtocolEndpoint::from_identifier(&provider.protocol)
        {
            // 只保留目标规格，绝不复制凭据、原始请求头或私有选项。
            let target = ProviderSnapshot {
                provider_id: provider.provider_id.clone(),
                channel: provider.channel.clone(),
                base_url: provider.base_url.clone(),
                protocol: provider.protocol.clone(),
                model: provider.model.clone(),
                model_metadata: provider
                    .model_metadata
                    .as_deref()
                    .map(serde_json::from_slice)
                    .transpose()
                    .map_err(|_| RuntimeError::InvalidOutput)?,
                options: Default::default(),
                credentials: Default::default(),
                client_headers: Vec::new(),
                operation_metadata: Default::default(),
            };
            // 这两个路由在编码前必须决定是否探测工具能力、选择哪个 Vertex 动作。
            // 只投影布尔事实，不让 guest 为此读取整份历史，也不信任预填值。
            let hint = match provider.provider_id.as_str() {
                "ollama" => Some((
                    "inference_has_tools",
                    request
                        .tools
                        .as_ref()
                        .is_some_and(|tools| !tools.is_empty())
                        || request.tool_choice.is_some(),
                )),
                "google-vertex-anthropic" => Some(("inference_stream", request.stream.enabled)),
                _ => None,
            };
            if let Some((key, value)) = hint {
                let mut metadata = if provider.operation_metadata.is_empty() {
                    serde_json::Map::new()
                } else {
                    serde_json::from_slice(&provider.operation_metadata)
                        .map_err(|_| RuntimeError::InvalidOutput)?
                };
                metadata.insert(key.into(), value.into());
                provider.operation_metadata =
                    serde_json::to_vec(&metadata).map_err(|_| RuntimeError::InvalidOutput)?;
            }
            let slot =
                Handles::new(request, protocol, target).ok_or(RuntimeError::InvalidOutput)?;
            (stravia_vendor_sdk::encode_payload(&slot.id), Some(slot))
        } else {
            (
                crate::encode_request_payload(&request, &provider.protocol),
                None,
            )
        };
        Ok((
            convert_input(types::OperationInput { provider, input }),
            slot,
        ))
    }
}
#[cfg(test)]
mod tests;

pub(super) struct Handles {
    id: u64,
    protocol: ProtocolEndpoint,
    target: ProviderSnapshot,
    request: Option<Arc<AiRequest>>,
    body: Option<Body>,
}
struct Body {
    bytes: Vec<u8>,
    continuation: Option<http::Continuation>,
    metadata: Option<Vec<u8>>,
}
impl Handles {
    fn new(
        request: Arc<AiRequest>,
        protocol: ProtocolEndpoint,
        target: ProviderSnapshot,
    ) -> Option<Self> {
        // 只共享序号，不共享对象。两个连续编号分别标识 request 和 body，耗尽时拒绝复用。
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT
            .try_update(Relaxed, Relaxed, |n| n.checked_add(2))
            .ok()?;
        Some(Self {
            id,
            protocol,
            target,
            request: Some(request),
            body: None,
        })
    }
    fn take_request(&mut self, handle: u64) -> wasmtime::Result<Arc<AiRequest>> {
        self.request
            .take_if(|_| handle == self.id)
            .ok_or_else(|| wasmtime::Error::msg("invalid inference request handle"))
    }
    fn body(&self, handle: u64) -> wasmtime::Result<&Body> {
        self.body
            .as_ref()
            .filter(|_| handle == self.id + 1)
            .ok_or_else(|| wasmtime::Error::msg("invalid inference body handle"))
    }
    fn take_body(&mut self, handle: u64) -> wasmtime::Result<Vec<u8>> {
        self.body
            .take_if(|_| handle == self.id + 1)
            .map(|b| b.bytes)
            .ok_or_else(|| wasmtime::Error::msg("invalid inference body handle"))
    }
}
impl StoreState {
    fn inference_handles(&mut self) -> wasmtime::Result<&mut Handles> {
        self.operation_active()
            .map_err(|err| wasmtime::Error::msg(err.message))?;
        self.handles
            .as_mut()
            .ok_or_else(|| wasmtime::Error::msg("inference handles unavailable"))
    }
}
fn prepare_request(
    source: Arc<AiRequest>,
    protocol: ProtocolEndpoint,
    model: String,
    limit: Option<u32>,
) -> Result<AiRequest, wit_codec::CodecError> {
    let mut request = crate::request_compat::projected_head(&source, protocol.protocol)
        .map_err(|_| codec_err("invalid", "invalid canonical inference request"))?;
    request.items = match Arc::try_unwrap(source) {
        Ok(owned) => owned.items,
        Err(shared) => shared.items.clone(),
    };
    request.normalize_parameters();
    request.model = model;
    if let Some(limit) = limit {
        request.generation.max_tokens = request.generation.max_tokens.map(|n| n.min(limit));
    }
    Ok(request)
}

impl StoreState {
    fn encode_inference(
        &self,
        slot: &Handles,
        mut request: AiRequest,
        patch: EncodePatch,
    ) -> Result<(wit_codec::EncodedRequest, Option<http::Continuation>), wit_codec::CodecError>
    {
        let endpoint = slot.protocol;
        let protocol = endpoint.to_string();
        let target = &slot.target;
        let invalid = |err: stravia_vendor_sdk::PluginError| codec_err("invalid", err.message);
        if patch.project_agent_messages {
            for item in &mut request.items {
                item.project_agent_message()
                    .map_err(|message| codec_err("unsupported", message))?;
            }
        }
        if let Some(session) = patch.session {
            request.parameters.session = session;
        }
        request.meta.vendor.egress.extend(patch.egress);
        let display = match patch.adjustment {
            Some(RequestAdjustment::AnthropicDisplay)
                if endpoint == ANTHROPIC_MESSAGES_2023_06_01 =>
            {
                parameters::anthropic_display(target, &mut request)
            }
            Some(RequestAdjustment::OmitTools) => {
                request.tools = None;
                request.tool_choice = None;
                None
            }
            Some(_) => return Err(codec_err("invalid", "invalid adjustment for protocol")),
            None => None,
        };
        if patch.compatible_thinking {
            thinking::apply(&target.provider_id, target, &protocol, &mut request)
                .map_err(invalid)?;
        }
        parameters::remove_controls(
            &mut request,
            patch.remove_sampling_params,
            patch.remove_penalty_and_stop_params,
        );
        let controls = patch
            .target_controls
            .then(|| TargetControls::prepare(target, Some(endpoint), &mut request));
        if patch.anthropic_metadata && endpoint == ANTHROPIC_MESSAGES_2023_06_01 {
            stravia_vendor_platform::anthropic_thinking::apply_anthropic_egress_metadata(
                target,
                &mut request,
            );
        }
        // 保留旧 encode-request 完成规范化之后的精确输入上限。
        if stravia_protocol_contract::json::serialized_len(&request)
            .map_err(|_| codec_err("invalid", "invalid canonical inference request"))?
            > MAX_CODEC_REQUEST_PAYLOAD_BYTES
        {
            return Err(codec_err(
                "resource-exhausted",
                "request JSON exceeds host codec request size limit",
            ));
        }
        let options = serde_json::json!({
            "mid_conversation_system": patch.mid_conversation_system,
            "include_input_gaps": patch.include_input_gaps,
        });
        let model = request.model.clone();
        let mut continuation = None;
        let wire =
            self.encode_wire_with(&protocol, request, Some(&options), Vec::new(), |wire| {
                let value = &mut wire.body;
                if let Some(controls) = controls
                    && let Some(body) = value.as_object_mut()
                {
                    controls.apply(body);
                }
                parameters::apply_anthropic_display(value, display);
                if endpoint == OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1
                    && (patch.ensure_reasoning_field
                        || matches!(patch.reasoning_field, Some(ReasoningField::Reasoning)))
                {
                    let field = match patch.reasoning_field {
                        Some(ReasoningField::Reasoning) => "reasoning",
                        _ => "reasoning_content",
                    };
                    parameters::prepare_custom_reasoning_history(
                        field,
                        patch.ensure_reasoning_field,
                        value,
                    );
                }
                if patch.imported_tool_history && endpoint == GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA
                {
                    let url =
                        stravia_vendor_platform::urls::endpoint_url(&target.base_url, &wire.path)
                            .map_err(invalid)?;
                    parameters::prepare_gemini_imported_tool_history(
                        &protocol, &model, &url, value,
                    );
                }
                let object = value
                    .as_object_mut()
                    .ok_or_else(|| codec_err("invalid", "expected object body"))?;
                for key in patch.remove {
                    object.remove(&key);
                }
                object.extend(patch.set);
                let store = object.get("store").and_then(Value::as_bool);
                if endpoint == OPEN_RESPONSES_2026_04_24
                    && store == Some(false)
                    && let Some(key) = patch.unstored_prompt_cache_key
                {
                    object
                        .entry("prompt_cache_key")
                        .or_insert(Value::String(key));
                }
                if patch.responses_websocket {
                    if endpoint != OPEN_RESPONSES_2026_04_24 {
                        return Err(codec_err(
                            "invalid",
                            "Responses WebSocket requires Open Responses",
                        ));
                    }
                    continuation = object
                        .get("previous_response_id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.trim().is_empty())
                        .map(|id| http::Continuation {
                            previous_response_id: id.to_owned(),
                            store,
                        });
                    object.remove("stream");
                    object.remove("background");
                    object.insert("type".into(), "response.create".into());
                }
                Ok(())
            })?;
        Ok((wire, continuation))
    }
}
impl http::Host for StoreState {
    async fn read(&mut self, handle: u64) -> wasmtime::Result<Vec<u8>> {
        let slot = self.inference_handles()?;
        let source = slot.take_request(handle)?;
        Ok(crate::encode_request_payload(&source, &slot.protocol.to_string()).body)
    }
    async fn encode_from_handle(
        &mut self,
        handle: u64,
        model: String,
        output_limit: Option<u32>,
        options_json: Vec<u8>,
    ) -> wasmtime::Result<Result<http::Encoded, wit_codec::CodecError>> {
        let slot = self.inference_handles()?;
        let source = slot.take_request(handle)?;
        let timer = STATS.as_ref().map(|stats| {
            stats
                .hostcall_encode_input_bytes
                .fetch_add((model.len() + options_json.len()) as u64, Relaxed);
            Stats::time(&stats.hostcall_encode_de_us)
        });
        if model.len() > MAX_CODEC_REQUEST_PAYLOAD_BYTES || options_json.len() > 2048 {
            return Ok(Err(codec_err(
                "resource-exhausted",
                "inference overrides too large",
            )));
        }
        let Ok(patch) = serde_json::from_slice(&options_json) else {
            return Ok(Err(codec_err("invalid", "invalid encoder options JSON")));
        };
        let request = match prepare_request(source, slot.protocol, model, output_limit) {
            Ok(request) => request,
            Err(err) => return Ok(Err(err)),
        };
        let native_compaction = native_compaction_requested(&request);
        drop(timer);
        let slot = self
            .handles
            .as_ref()
            .ok_or_else(|| wasmtime::Error::msg("inference handles unavailable"))?;
        let (wire, continuation) = match self.encode_inference(slot, request, patch) {
            Ok(encoded) => encoded,
            Err(err) => return Ok(Err(err)),
        };
        let slot = self.inference_handles()?;
        slot.body = Some(Body {
            bytes: wire.body,
            continuation,
            metadata: wire.metadata_json,
        });
        Ok(Ok(http::Encoded {
            path: wire.path,
            headers: wire.headers,
            native_compaction,
            body: slot.id + 1,
        }))
    }
    async fn metadata_json(&mut self, body: u64) -> wasmtime::Result<Option<Vec<u8>>> {
        Ok(self.inference_handles()?.body(body)?.metadata.clone())
    }
    async fn response_continuation(
        &mut self,
        body: u64,
    ) -> wasmtime::Result<Option<http::Continuation>> {
        Ok(self.inference_handles()?.body(body)?.continuation.clone())
    }
    async fn ws_send(
        &mut self,
        socket: Resource<WebSocketResource>,
        body: u64,
    ) -> wasmtime::Result<Result<(), net_types::NetError>> {
        if let Err(err) = self.operation_active() {
            return Ok(Err(to_net_failure(err)));
        }
        let bytes = self.inference_handles()?.take_body(body)?;
        let frame =
            String::from_utf8(bytes).map_err(|_| wasmtime::Error::msg("invalid UTF-8 frame"))?;
        net_ws::HostConnection::send(self, socket, net_ws::Message::Text(frame)).await
    }
    async fn start(
        &mut self,
        method: String,
        url: String,
        headers: Vec<net_types::Field>,
        body: u64,
        opts: Resource<NetOptionsResource>,
    ) -> wasmtime::Result<Result<Resource<HttpResponseResource>, net_types::NetError>> {
        let body = self.inference_handles()?.take_body(body)?;
        net_http::Host::start(
            self,
            net_http::Request {
                method,
                url,
                headers,
                body,
            },
            opts,
        )
        .await
    }
}
