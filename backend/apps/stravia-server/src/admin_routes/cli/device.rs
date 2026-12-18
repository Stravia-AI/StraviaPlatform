//! 两组路由只挂在 Server；verify 和 authorize 必须经过 require_admin。
use super::{failure, success};
use crate::admin_entry::RequestOrigin;
use axum::{
    Extension, Form, Json, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use serde::Deserialize;
use serde_json::json;
use stravia_admin::identity::{
    AdminPrincipal,
    cli::device::{DeviceError, DeviceFlow},
};

pub(in crate::admin_routes) fn browser_router(flow: DeviceFlow) -> Router {
    Router::new()
        .route("/cli/device/verify", post(verify))
        .route("/cli/device/authorize", post(decide))
        .with_state(flow)
}

pub(in crate::admin_routes) fn client_router(flow: DeviceFlow) -> Router {
    Router::new()
        .route("/cli/device/code", post(start))
        .route("/cli/device/token", post(poll))
        .with_state(flow)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    client_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Poll {
    client_id: String,
    grant_type: String,
    device_code: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Verify {
    user_code: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    user_code: String,
    request_id: String,
    approved: bool,
    project_id: Option<String>,
}

async fn start(
    State(flow): State<DeviceFlow>,
    Extension(origin): Extension<RequestOrigin>,
    Form(input): Form<Start>,
) -> Response {
    match flow.start(&input.client_id, origin.as_str()) {
        Ok(code) => success(code),
        Err(error) => device_error(error),
    }
}

async fn verify(
    State(flow): State<DeviceFlow>,
    Extension(user): Extension<AdminPrincipal>,
    Json(input): Json<Verify>,
) -> Response {
    match flow.verify(&user, &input.user_code).await {
        Ok(consent) => success(consent),
        Err(error) => failure(error),
    }
}

async fn decide(
    State(flow): State<DeviceFlow>,
    Extension(user): Extension<AdminPrincipal>,
    Json(input): Json<Decision>,
) -> Response {
    match flow
        .decide(
            &user,
            &input.user_code,
            &input.request_id,
            input.approved,
            input.project_id,
        )
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => failure(error),
    }
}

async fn poll(State(flow): State<DeviceFlow>, Form(input): Form<Poll>) -> Response {
    match flow
        .poll(&input.client_id, &input.grant_type, &input.device_code)
        .await
    {
        Ok(token) => success(token),
        Err(error) => device_error(error),
    }
}

fn device_error(error: DeviceError) -> Response {
    let status = match error {
        DeviceError::Auth(error) => return failure(error),
        DeviceError::Full => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::BAD_REQUEST,
    };
    (status, success(json!({"error": error.to_string()}))).into_response()
}
