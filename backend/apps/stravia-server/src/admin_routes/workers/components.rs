use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use stravia_admin::GatewayAdminExt;
use stravia_admin::identity::AdminAction;
use stravia_admin::worker_components::ComponentUninstallApiRequest;
use stravia_api_contract::ErrorEnvelope;
use stravia_core::Gateway;

use super::schema::*;
use super::{Access, authorize_worker, worker_err};
use crate::admin_routes::status::err;

// ── Online Component Management & Preflight Doctor ──

#[utoipa::path(get, path="/workers/{worker_id}/components", operation_id="worker_component_list", summary="List worker components and active jobs",
params(("worker_id"=String,Path)),
responses((status=200, description="List worker components and active jobs", body=WorkerData<WorkerComponentsView>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or component not found",body=ErrorEnvelope),
(status=409,description="Conflict or resource in use",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn list_worker_components_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Read, Some(&id)).await {
        return err(error);
    }
    match gw.admin().list_worker_components(&id).await {
        Ok(view) => Json(serde_json::json!({ "data": view })).into_response(),
        Err(e) => worker_err(e),
    }
}

#[utoipa::path(post, path="/workers/{worker_id}/components/{component_id}/preflight", operation_id="worker_component_preflight",
    extensions(("x-stravia-domain-errors" = json!(["component_not_found", "worker_feature_unavailable", "upstream_unavailable"]))),
    summary="Check component compatibility without installing",
params(("worker_id"=String,Path),("component_id"=String,Path)),
request_body=ComponentPreflightApiRequest,
responses((status=200, description="Check component compatibility without installing", body=WorkerData<ComponentPreflightResult>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or component not found",body=ErrorEnvelope),
(status=409,description="Conflict or resource in use",body=ErrorEnvelope),
(status=415,description="JSON required",body=ErrorEnvelope),
(status=422,description="Invalid JSON fields",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn preflight_worker_component_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path((id, component_id)): Path<(String, String)>,
    body: Option<Json<ComponentPreflightApiRequest>>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Read, Some(&id)).await {
        return err(error);
    }
    let req = body.map(|Json(v)| v.into()).unwrap_or_default();
    match gw
        .admin()
        .preflight_worker_component(&id, &component_id, req)
        .await
    {
        Ok(result) => Json(serde_json::json!({ "data": result })).into_response(),
        Err(e) => worker_err(e),
    }
}

#[utoipa::path(post, path="/workers/{worker_id}/components/{component_id}/install", operation_id="worker_component_install",
    extensions(("x-stravia-domain-errors" = json!(["component_not_found", "worker_feature_unavailable", "upstream_unavailable", "component_preflight_failed"]))),
    summary="Queue component installation",
params(("worker_id"=String,Path),("component_id"=String,Path)),
request_body=ComponentInstallApiRequest,
responses((status=202, description="Accepted, not completed. Monitor live component_job events by job_id or list components for active_job_id. No durable job lookup or replay.", body=WorkerData<ComponentJobAccepted>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or component not found",body=ErrorEnvelope),
(status=409,description="Conflict or resource in use",body=ErrorEnvelope),
(status=412,description="Component preflight failed",body=ErrorEnvelope),
(status=415,description="JSON required",body=ErrorEnvelope),
(status=422,description="Invalid JSON fields",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn install_worker_component_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path((id, component_id)): Path<(String, String)>,
    body: Option<Json<ComponentInstallApiRequest>>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Write, Some(&id)).await {
        return err(error);
    }
    let req = body.map(|Json(v)| v.into()).unwrap_or_default();
    match gw
        .admin()
        .install_worker_component(&id, &component_id, req)
        .await
    {
        Ok(accepted) => (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "data": accepted })),
        )
            .into_response(),
        Err(e) => worker_err(e),
    }
}

#[utoipa::path(delete, path="/workers/{worker_id}/components/{component_id}", operation_id="worker_component_uninstall",
    extensions(("x-stravia-domain-errors" = json!(["component_not_found", "worker_feature_unavailable", stravia_core::ResourceInUseError::CODE]))),
    summary="Queue component removal",
params(("worker_id"=String,Path),("component_id"=String,Path),("force"=Option<bool>,Query),("drain_mode"=Option<ComponentDrainMode>,Query)),
responses((status=202, description="Accepted, not completed. Monitor live component_job events by job_id or list components for active_job_id. No durable job lookup or replay.", body=WorkerData<ComponentJobAccepted>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or component not found",body=ErrorEnvelope),
(status=409,description="Conflict or resource in use",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn uninstall_worker_component_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path((id, component_id)): Path<(String, String)>,
    Query(req): Query<ComponentUninstallApiRequest>,
    body: axum::body::Bytes,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Delete, Some(&id)).await {
        return err(error);
    }
    if !body.is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    match gw
        .admin()
        .uninstall_worker_component(&id, &component_id, req)
        .await
    {
        Ok(accepted) => (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "data": accepted })),
        )
            .into_response(),
        Err(e) => worker_err(e),
    }
}
