//! 每次 execute 只有一个请求槽；编码后原地变成一次性 body 槽。
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering::Relaxed},
};

use stravia_protocol_contract::protocol::{
    ids::{OPEN_RESPONSES_2026_04_24, ProtocolEndpoint},
    ir::compaction::native_compaction_requested,
};
use stravia_vendor_sdk::{AiRequest, Operation, wit::types};
use wasmtime::component::Resource;

use super::{
    HttpResponseResource, NetOptionsResource, RuntimeError, StoreState, convert_input,
    host_platform::{MAX_CODEC_REQUEST_PAYLOAD_BYTES, codec_err},
    net_http, net_types,
    phase_stats::{STATS, Stats},
    wit_codec, wit_types,
};
use crate::bindings::stravia::inference::http;

/// 推迟编码直到实际驻留组件（包括从准入记录恢复的组件）确认导入能力。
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
        let (provider, request) = match self {
            Self::Encoded(input) => return Ok((convert_input(input), None)),
            Self::Inference { provider, request } => (provider, request),
        };
        let (input, slot) = if handles
            && provider.provider_id == "custom"
            && ProtocolEndpoint::from_identifier(&provider.protocol)
                == Some(OPEN_RESPONSES_2026_04_24)
        {
            let slot = Handles::new(request).ok_or(RuntimeError::InvalidOutput)?;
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
    request: Option<Arc<AiRequest>>,
    body: Option<Vec<u8>>,
}

impl Handles {
    fn new(request: Arc<AiRequest>) -> Option<Self> {
        // 只共享序号，不共享对象。两个连续编号分别标识 request 和 body，耗尽时拒绝复用。
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT
            .try_update(Relaxed, Relaxed, |n| n.checked_add(2))
            .ok()?;
        Some(Self {
            id,
            request: Some(request),
            body: None,
        })
    }

    fn take_request(&mut self, handle: u64) -> wasmtime::Result<Arc<AiRequest>> {
        self.request
            .take_if(|_| handle == self.id)
            .ok_or_else(|| wasmtime::Error::msg("invalid inference request handle"))
    }

    fn take_body(&mut self, handle: u64) -> wasmtime::Result<Vec<u8>> {
        self.body
            .take_if(|_| handle == self.id + 1)
            .ok_or_else(|| wasmtime::Error::msg("invalid inference body handle"))
    }
}

impl StoreState {
    fn inference_handles(&mut self) -> wasmtime::Result<&mut Handles> {
        self.handles
            .as_mut()
            .ok_or_else(|| wasmtime::Error::msg("inference handles unavailable"))
    }
}

fn prepare_request(
    source: Arc<AiRequest>,
    model: String,
    limit: Option<u32>,
) -> Result<AiRequest, wit_codec::CodecError> {
    let invalid = |_| codec_err("invalid", "invalid canonical inference request");
    let mut request =
        crate::request_compat::projected_head(&source, OPEN_RESPONSES_2026_04_24.protocol)
            .map_err(invalid)?;
    request.items = match Arc::try_unwrap(source) {
        Ok(owned) => owned.items,
        Err(shared) => shared.items.clone(),
    };
    request.normalize_parameters();
    request.model = model;
    if let Some(limit) = limit {
        request.generation.max_tokens = request.generation.max_tokens.map(|n| n.min(limit));
    }
    // 沿用旧 encode-request 的精确输入上限，不分配整份 JSON。
    if stravia_protocol_contract::json::serialized_len(&request).map_err(invalid)?
        > MAX_CODEC_REQUEST_PAYLOAD_BYTES
    {
        return Err(codec_err(
            "resource-exhausted",
            "request JSON exceeds host codec request size limit",
        ));
    }
    Ok(request)
}

impl http::Host for StoreState {
    async fn read(&mut self, handle: u64) -> wasmtime::Result<Vec<u8>> {
        let source = self.inference_handles()?.take_request(handle)?;
        Ok(crate::encode_request_payload(&source, &OPEN_RESPONSES_2026_04_24.to_string()).body)
    }

    async fn encode_from_handle(
        &mut self,
        handle: u64,
        model: String,
        output_limit: Option<u32>,
        options_json: Vec<u8>,
    ) -> wasmtime::Result<Result<http::Encoded, wit_codec::CodecError>> {
        let source = self.inference_handles()?.take_request(handle)?;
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
        let Ok(options) = serde_json::from_slice(&options_json) else {
            return Ok(Err(codec_err("invalid", "invalid encoder options JSON")));
        };
        let request = match prepare_request(source, model, output_limit) {
            Ok(request) => request,
            Err(err) => return Ok(Err(err)),
        };
        let native_compaction = native_compaction_requested(&request);
        drop(timer);
        let encoded = match self.encode_wire(
            &OPEN_RESPONSES_2026_04_24.to_string(),
            request,
            Some(&options),
            Vec::new(),
        ) {
            Ok(encoded) => encoded,
            Err(err) => return Ok(Err(err)),
        };
        let slot = self.inference_handles()?;
        slot.body = Some(encoded.body);
        Ok(Ok(http::Encoded {
            path: encoded.path,
            headers: encoded.headers,
            native_compaction,
            body: slot.id + 1,
        }))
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
