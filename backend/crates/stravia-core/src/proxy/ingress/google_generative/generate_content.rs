//! Thin ingress shell: POST /v1beta/models/:model_action

use axum::Json;
use axum::extract::{Path, Query, State, rejection::JsonRejection};
use axum::http::{HeaderMap, HeaderValue};
use axum::response::IntoResponse;
use axum::response::Response;
use serde_json::Value;
use std::collections::HashMap;

use crate::Gateway;
use crate::db::models::RoutePurpose;
use crate::proxy::context::RequestContext;
use crate::proxy::dispatcher::dispatch_pipeline;
use crate::proxy::ingress::observation;
use stravia_protocol_codec::codec::google::gemini::decoder::GoogleDecoder;
use stravia_runtime_contract::CancellationToken;
use stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
use stravia_runtime_contract::protocol::ir::RawEnvelope;

struct CancelOnDrop {
    token: CancellationToken,
    armed: bool,
}

impl CancelOnDrop {
    fn new(token: CancellationToken) -> Self {
        Self { token, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.token.cancel();
        }
    }
}

pub async fn handler(
    State(gw): State<Gateway>,
    mut ctx: axum::extract::Extension<RequestContext>,
    headers: HeaderMap,
    Path(model_action): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    ctx.ingress_protocol = GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
    let path = format!("/v1beta/models/{model_action}");
    let body = match body {
        Ok(Json(body)) => body,
        Err(rejection) => {
            let observer = observation::begin(
                &gw,
                &ctx,
                "POST",
                &path,
                GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
            );
            return observation::reject(
                observer,
                "decode",
                "invalid_json",
                rejection.into_response(),
            );
        }
    };
    let mut observer = observation::begin(
        &gw,
        &ctx,
        "POST",
        &path,
        GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
    );
    observation::record_unknown_fields(&mut observer, GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA, &body);
    let (model, action) = match model_action.rsplit_once(':') {
        Some((m, a)) => (m.to_string(), a.to_string()),
        None => (model_action.clone(), "generateContent".to_string()),
    };
    let is_stream = match action.as_str() {
        "generateContent" => false,
        "streamGenerateContent" => true,
        _ => {
            return observation::reject(
                observer,
                "decode",
                "unsupported_action",
                crate::proxy::dispatcher::decode_error_response(format!(
                    "unsupported Gemini action: :{action}; expected :generateContent or :streamGenerateContent"
                )),
            );
        }
    };
    let flat_headers: std::collections::HashMap<String, String> = headers
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|vs| (k.as_str().to_lowercase(), vs.to_string()))
        })
        .collect();
    let envelope = RawEnvelope::new(None, flat_headers, "POST", &path);
    let mut auth_headers = headers.clone();
    inject_query_key_for_auth(&mut auth_headers, &query);

    let is_image_route = {
        let guard = gw.model_cache.read().await;
        guard.models.iter().any(|route| {
            route.model_id == model
                && route.is_enabled
                && route.purpose == Some(RoutePurpose::ImageGeneration)
        })
    };
    if is_image_route {
        let cancellation = CancellationToken::new();
        let mut cancel_guard = CancelOnDrop::new(cancellation.clone());
        let response = Box::pin(crate::instance_window::deliver_http(
            crate::instance_window::HttpSurface::Gemini,
            Box::pin(gw.image_generation().execute_gemini_http(
                ctx.request_id.clone(),
                observer,
                &auth_headers,
                &model,
                is_stream,
                body,
                cancellation,
            )),
        ))
        .await;
        cancel_guard.disarm();
        return response;
    }

    let request = match GoogleDecoder.decode_with_model(body, &model, is_stream) {
        Ok(r) => r,
        Err(error) => {
            return observation::reject(
                observer,
                "decode",
                "invalid_request",
                crate::proxy::dispatcher::decode_error_response(format!(
                    "invalid request: Gemini decode error: {error}"
                )),
            );
        }
    };
    Box::pin(dispatch_pipeline(
        gw,
        observer,
        auth_headers,
        envelope,
        request,
        GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
        ctx.0,
    ))
    .await
}

fn inject_query_key_for_auth(headers: &mut HeaderMap, query: &HashMap<String, String>) {
    if headers.contains_key("x-goog-api-key") {
        return;
    }

    let Some(key) = query.get("key").map(|v| v.trim()).filter(|v| !v.is_empty()) else {
        return;
    };

    if let Ok(value) = HeaderValue::from_str(key) {
        headers.insert("x-goog-api-key", value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_key_is_available_for_local_auth() {
        let mut headers = HeaderMap::new();
        let query = HashMap::from([("key".to_string(), " sk-client ".to_string())]);

        inject_query_key_for_auth(&mut headers, &query);

        assert_eq!(
            headers
                .get("x-goog-api-key")
                .and_then(|value| value.to_str().ok()),
            Some("sk-client")
        );
    }
}
