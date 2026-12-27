//! Thin ingress shell: POST /v1/chat/completions

use crate::proxy::ingress::ProtocolJson;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use serde_json::Value;

use crate::Gateway;
use crate::proxy::context::RequestContext;
use crate::proxy::dispatcher::dispatch_pipeline;
use crate::proxy::ingress::observation;
use stravia_protocol_codec::transform::ProtocolTransform;
use stravia_runtime_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1;
use stravia_runtime_contract::protocol::ir::RawEnvelope;

pub async fn handler(
    State(gw): State<Gateway>,
    mut ctx: axum::extract::Extension<RequestContext>,
    headers: HeaderMap,
    body: ProtocolJson<Value>,
) -> Response {
    ctx.ingress_protocol = OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1;
    let observer = observation::begin(
        &gw,
        &ctx,
        "POST",
        "/v1/chat/completions",
        OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
    );
    let (body, mut observer) = match body.observed(&ctx, observer) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    observation::record_unknown_fields(&mut observer, OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1, &body);
    let flat_headers: std::collections::HashMap<String, String> = headers
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|vs| (k.as_str().to_lowercase(), vs.to_string()))
        })
        .collect();
    let envelope = RawEnvelope::new(None, flat_headers, "POST", "/v1/chat/completions");
    let pair = ProtocolTransform::global()
        .bind(
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        )
        .expect("registered ingress adapter");
    let request = match pair.decode_request(body) {
        Ok(request) => request,
        Err(error) => {
            return observation::reject(
                observer,
                "decode",
                "invalid_request",
                crate::proxy::ingress::decode_error_response(
                    ctx.ingress_protocol.protocol,
                    "Invalid Chat Completions request.",
                    error,
                ),
            );
        }
    };
    dispatch_pipeline(
        gw,
        observer,
        headers,
        envelope,
        request,
        OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        ctx.0,
    )
    .await
}
