//! 非流式文本检索入口。Worker 任务随请求 future 一起取消。

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State, rejection::BytesRejection};
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Extension, Json, Router};
use stravia_core::Gateway;
use stravia_core::text_retrieval::TextEndpoint;
use stravia_worker_contract::MAX_INLINE_PAYLOAD_BYTES;

#[cfg(test)]
mod tests;

pub(crate) fn create_router(gateway: Gateway) -> Router {
    let mut router = Router::new();
    for endpoint in [TextEndpoint::Embeddings, TextEndpoint::Rerank] {
        router = router.route(endpoint.path(), post(handle).layer(Extension(endpoint)));
    }
    router
        .with_state(gateway)
        .layer(DefaultBodyLimit::max(MAX_INLINE_PAYLOAD_BYTES))
}

fn credential(headers: &HeaderMap) -> Option<&str> {
    let bearer = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let mut parts = bearer.split_whitespace();
    match (parts.next(), parts.next(), parts.next()) {
        (Some(scheme), Some(token), None) if scheme.eq_ignore_ascii_case("bearer") => Some(token),
        _ => None,
    }
}

async fn handle(
    State(gateway): State<Gateway>,
    Extension(endpoint): Extension<TextEndpoint>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let service = gateway.text_retrieval();
    let body = match body {
        Ok(body) => body,
        Err(err) => return service.reject_body(endpoint, err.status()).into_response(),
    };
    let key = credential(&headers).or_else(|| {
        headers
            .get("x-api-key")?
            .to_str()
            .ok()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    });
    match service.execute(endpoint, key, &body).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => error.into_response(),
    }
}
