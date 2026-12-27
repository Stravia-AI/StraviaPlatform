use axum::Extension;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use stravia_admin::GatewayAdminExt;
use stravia_admin::identity::{AdminAction, AdminResourceRef, AuthorizationDenied};
use stravia_api_contract::ErrorEnvelope;
use stravia_core::Gateway;

use super::models::model_data;
use super::schema::*;
use super::{Access, authorize_worker, worker_err};
use crate::admin_routes::status::err;

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SwitchRemoteWorker {
    pub(super) current_worker_id: String,
    pub(super) target_worker_id: String,
}

pub(super) async fn authorize_switch(
    (Extension(user), Extension(auth)): &Access,
    request: &SwitchRemoteWorker,
) -> anyhow::Result<()> {
    if user.project_scopes.is_some() {
        return Err(AuthorizationDenied::forbidden("forbidden", "Global access required").into());
    }
    for id in [&request.current_worker_id, &request.target_worker_id] {
        auth.authorize(
            user,
            AdminAction::Write,
            &AdminResourceRef::new("worker", Some(id)),
        )
        .await?;
    }
    Ok(())
}

#[utoipa::path(post, path = "/workers/actions/switch-remote", operation_id = "worker_switch_remote",
    extensions(("x-stravia-domain-errors" = json!(["worker_switch_stale", "worker_switch_not_ready"]))),
    summary = "Switch the online slot between remote workers",
    description = "Atomically disable the current remote worker and activate an enrolled remote worker with a valid credential and an eligible admin state. This does not probe connectivity or guarantee reconnection. Local sidecar switching is ChannelOnly: use Desktop IPC.",
    request_body = SwitchRemoteWorker,
    responses(
        (status = 204, description = "Worker admin states switched"),
        (status = 400, description = "Invalid request", body = ErrorEnvelope),
        (status = 401, description = "Authentication required", body = ErrorEnvelope),
        (status = 403, description = "Global write access to both workers required", body = ErrorEnvelope),
        (status = 409, description = "Worker state changed or target not ready", body = ErrorEnvelope),
        (status = 415, description = "JSON required", body = ErrorEnvelope),
        (status = 422, description = "Invalid worker selection", body = ErrorEnvelope),
        (status = 500, description = "Check commit_state and reload both workers before retrying", body = ErrorEnvelope),
        (status = 503, description = "Authentication service unavailable", body = ErrorEnvelope),
        (status = "default", description = "Unexpected failure; check commit_state before retrying", body = ErrorEnvelope)
    )
)]
pub(super) async fn switch_remote_worker(
    access: Access,
    State(gw): State<Gateway>,
    Json(request): Json<SwitchRemoteWorker>,
) -> Response {
    if let Err(error) = authorize_switch(&access, &request).await {
        return err(error);
    }
    match gw
        .admin()
        .switch_remote_worker(&request.current_worker_id, &request.target_worker_id)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) if error.is::<stravia_admin::OperationCommitted>() => err(error),
        Err(error) => worker_err(error),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkerTasksQuery {
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

// ── Worker Node Governance ──

#[utoipa::path(get, path="/workers", operation_id="worker_list",summary="List registered workers",

responses((status=200,description="List registered workers", body = WorkerData<WorkerList<WorkerSummaryView>>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Global worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or token not found",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn list_workers_handler(access: Access, State(gw): State<Gateway>) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Read, None).await {
        return err(error);
    }
    match gw.admin().list_workers().await {
        Ok(workers) => Json(WorkerData {
            data: WorkerList {
                total: workers.len(),
                items: workers,
            },
        })
        .into_response(),
        Err(e) => worker_err(e),
    }
}

#[utoipa::path(post, path="/workers", operation_id="worker_create",summary="Register a remote worker and return its one-time enrollment token",
request_body = CreateWorkerRequest,
responses((status=201,description="Register a remote worker and return its one-time enrollment token", body = WorkerData<CreateWorkerResponse>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Global worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or token not found",body=ErrorEnvelope),
(status=409,description="Worker state or references prevent this operation",body=ErrorEnvelope),
(status=415,description="JSON required",body=ErrorEnvelope),
(status=422,description="Invalid JSON fields",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn create_worker_handler(
    access: Access,
    State(gw): State<Gateway>,
    Json(req): Json<CreateWorkerRequest>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Write, None).await {
        return err(error);
    }
    match gw.admin().create_worker(req.into()).await {
        Ok(created) => (
            StatusCode::CREATED,
            [(axum::http::header::CACHE_CONTROL, "no-store")],
            Json(serde_json::json!({ "data": created })),
        )
            .into_response(),
        Err(e) => worker_err(e),
    }
}

#[utoipa::path(get, path="/workers/{worker_id}", operation_id="worker_get",summary="Get worker state and inventory",
params(("worker_id"=String,Path)),
responses((status=200,description="Get worker state and inventory", body = WorkerData<WorkerDetailView>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Global worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or token not found",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn get_worker_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Read, Some(&id)).await {
        return err(error);
    }
    match gw.admin().get_worker(&id).await {
        Ok(worker) => Json(serde_json::json!({ "data": worker })).into_response(),
        Err(e) => worker_err(e),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkerTelemetryHistoryQuery {
    #[serde(default)]
    pub window: Option<String>,
}

#[utoipa::path(get, path="/workers/{worker_id}/telemetry/history", operation_id="worker_telemetry",summary="Read worker telemetry history",
params(("worker_id"=String,Path),("window"=Option<WorkerTelemetryHistoryWindow>,Query,nullable=false)),
responses((status=200,description="Read worker telemetry history", body = WorkerData<WorkerTelemetryHistoryView>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Global worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or token not found",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn get_worker_telemetry_history_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Query(query): Query<WorkerTelemetryHistoryQuery>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Read, Some(&id)).await {
        return err(error);
    }
    match gw
        .admin()
        .get_worker_telemetry_history(&id, query.window.as_deref())
        .await
    {
        Ok(history) => Json(serde_json::json!({ "data": history })).into_response(),
        Err(e) => worker_err(e),
    }
}

#[utoipa::path(patch, path="/workers/{worker_id}", operation_id="worker_update",summary="Update selected worker settings",
params(("worker_id"=String,Path)),request_body = UpdateWorkerRequest,
responses((status=200,description="Update selected worker settings", body = WorkerData<WorkerDetailView>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Global worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or token not found",body=ErrorEnvelope),
(status=409,description="Worker state or references prevent this operation",body=ErrorEnvelope),
(status=415,description="JSON required",body=ErrorEnvelope),
(status=422,description="Invalid JSON fields",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn update_worker_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(req): Json<UpdateWorkerRequest>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Write, Some(&id)).await {
        return err(error);
    }
    match gw.admin().update_worker(&id, req.into()).await {
        Ok(worker) => Json(serde_json::json!({ "data": worker })).into_response(),
        Err(e) => worker_err(e),
    }
}

#[utoipa::path(delete, path="/workers/{worker_id}", operation_id="worker_delete",
    extensions(("x-stravia-domain-errors" = json!(["worker_delete_disconnect_failed", "worker_delete_partial"]))),
    summary="Disconnect and delete an unreferenced worker",
params(("worker_id"=String,Path)),
responses((status=204,description="Disconnect and delete an unreferenced worker"),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Global worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or token not found",body=ErrorEnvelope),
(status=409,description="Worker state or references prevent this operation",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn delete_worker_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Delete, Some(&id)).await {
        return err(error);
    }
    match gw.admin().delete_worker(&id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => worker_err(e),
    }
}

// ── Admin State Transitions ──

#[utoipa::path(post, path="/workers/{worker_id}/drain", operation_id="worker_drain",summary="Stop dispatching new work",
params(("worker_id"=String,Path)),request_body = DrainWorkerRequest,
responses((status=200,description="Stop dispatching new work", body = WorkerData<WorkerDetailView>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Global worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or token not found",body=ErrorEnvelope),
(status=409,description="Worker state or references prevent this operation",body=ErrorEnvelope),
(status=415,description="JSON required",body=ErrorEnvelope),
(status=422,description="Invalid JSON fields",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn drain_worker_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    body: Option<Json<DrainWorkerRequest>>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Write, Some(&id)).await {
        return err(error);
    }
    let reason = body.and_then(|Json(req)| req.reason);
    match gw.admin().drain_worker(&id, reason).await {
        Ok(worker) => Json(serde_json::json!({ "data": worker })).into_response(),
        Err(e) => worker_err(e),
    }
}

#[utoipa::path(post, path="/workers/{worker_id}/activate", operation_id="worker_activate",
    extensions(("x-stravia-domain-errors" = json!(["worker_quota_exceeded"]))),
    summary="Activate a worker",
params(("worker_id"=String,Path)),
responses((status=200,description="Activate a worker", body = WorkerData<WorkerDetailView>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Global worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or token not found",body=ErrorEnvelope),
(status=409,description="Worker state or references prevent this operation",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn activate_worker_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Write, Some(&id)).await {
        return err(error);
    }
    match gw.admin().activate_worker(&id).await {
        Ok(worker) => Json(serde_json::json!({ "data": worker })).into_response(),
        Err(e) => worker_err(e),
    }
}

#[utoipa::path(post, path="/workers/{worker_id}/disable", operation_id="worker_disable",summary="Disable and disconnect a worker",
params(("worker_id"=String,Path)),
responses((status=200,description="Disable and disconnect a worker", body = WorkerData<WorkerDetailView>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Global worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or token not found",body=ErrorEnvelope),
(status=409,description="Worker state or references prevent this operation",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn disable_worker_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Write, Some(&id)).await {
        return err(error);
    }
    match gw.admin().disable_worker(&id).await {
        Ok(worker) => Json(serde_json::json!({ "data": worker })).into_response(),
        Err(e) => worker_err(e),
    }
}

#[utoipa::path(post, path="/workers/{worker_id}/revoke", operation_id="worker_revoke",summary="Permanently revoke a worker and its credentials",
params(("worker_id"=String,Path)),
responses((status=200,description="Permanently revoke a worker and its credentials", body = WorkerData<WorkerDetailView>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Global worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or token not found",body=ErrorEnvelope),
(status=409,description="Worker state or references prevent this operation",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn revoke_worker_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Write, Some(&id)).await {
        return err(error);
    }
    match gw.admin().revoke_worker(&id).await {
        Ok(worker) => Json(serde_json::json!({ "data": worker })).into_response(),
        Err(e) => worker_err(e),
    }
}

// ── Enrollment Tokens & Credential Rotation ──

#[utoipa::path(get, path="/workers/{worker_id}/enrollment-tokens", operation_id="worker_enrollment_list",summary="List enrollment token metadata",
params(("worker_id"=String,Path)),
responses((status=200,description="List enrollment token metadata", body = WorkerData<WorkerList<WorkerEnrollmentTokenView>>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Global worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or token not found",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn list_enrollment_tokens_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Read, Some(&id)).await {
        return err(error);
    }
    match gw.admin().list_enrollment_tokens(&id).await {
        Ok(tokens) => Json(WorkerData {
            data: WorkerList {
                total: tokens.len(),
                items: tokens,
            },
        })
        .into_response(),
        Err(e) => worker_err(e),
    }
}

#[utoipa::path(post, path="/workers/{worker_id}/enrollment-tokens", operation_id="worker_enrollment_issue",summary="Issue a one-time enrollment token",
params(("worker_id"=String,Path)),request_body = IssueEnrollmentTokenRequest,
responses((status=201,description="Issue a one-time enrollment token", body = WorkerData<IssuedEnrollmentTokenView>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Global worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or token not found",body=ErrorEnvelope),
(status=409,description="Worker state or references prevent this operation",body=ErrorEnvelope),
(status=415,description="JSON required",body=ErrorEnvelope),
(status=422,description="Invalid JSON fields",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn issue_enrollment_token_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    body: Option<Json<IssueEnrollmentTokenRequest>>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Write, Some(&id)).await {
        return err(error);
    }
    let req = body.map(|Json(req)| req).unwrap_or_default();
    match gw.admin().issue_enrollment_token(&id, req.into()).await {
        Ok(issued) => (
            StatusCode::CREATED,
            [(axum::http::header::CACHE_CONTROL, "no-store")],
            Json(serde_json::json!({ "data": issued })),
        )
            .into_response(),
        Err(e) => worker_err(e),
    }
}

#[utoipa::path(delete, path="/workers/{worker_id}/enrollment-tokens/{token_id}", operation_id="worker_enrollment_revoke",
    extensions(("x-stravia-domain-errors" = json!(["enrollment_token_not_found"]))),
    summary="Revoke an enrollment token",
params(("worker_id"=String,Path),("token_id"=String,Path)),
responses((status=204,description="Revoke an enrollment token"),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Global worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or token not found",body=ErrorEnvelope),
(status=409,description="Worker state or references prevent this operation",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn revoke_enrollment_token_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path((id, token_id)): Path<(String, String)>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Delete, Some(&id)).await {
        return err(error);
    }
    match gw.admin().revoke_enrollment_token(&id, &token_id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => worker_err(e),
    }
}

#[utoipa::path(post, path="/workers/{worker_id}/credentials/rotate", operation_id="worker_credentials_rotate",summary="Rotate a connected worker credential and return only metadata",
params(("worker_id"=String,Path)),
responses((status=200,description="Rotate a connected worker credential and return only metadata", body = WorkerData<RotateWorkerCredentialResponse>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Global worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or token not found",body=ErrorEnvelope),
(status=409,description="Worker state or references prevent this operation",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn rotate_worker_credentials_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Write, Some(&id)).await {
        return err(error);
    }
    match gw.admin().rotate_worker_credentials(&id).await {
        Ok(rotated) => Json(serde_json::json!({ "data": rotated })).into_response(),
        Err(e) => worker_err(e),
    }
}

// ── Instance Download Settings & Hub Credentials ──

#[utoipa::path(get, path="/workers/download-settings", operation_id="worker_download_settings_get", summary="Get global worker download settings",
responses((status=200, description="Get global worker download settings", body=WorkerData<DownloadSettingsView>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or component not found",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn get_worker_download_settings_handler(
    access: Access,
    State(gw): State<Gateway>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Read, None).await {
        return err(error);
    }
    match gw.admin().get_worker_download_settings().await {
        Ok(settings) => Json(serde_json::json!({ "data": settings })).into_response(),
        Err(e) => worker_err(e),
    }
}

#[utoipa::path(put, path="/workers/download-settings", operation_id="worker_download_settings_update", summary="Replace global worker download settings",
request_body=DownloadSettingsInput,
responses((status=200, description="Replace global worker download settings", body=WorkerData<DownloadSettingsView>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or component not found",body=ErrorEnvelope),
(status=415,description="JSON required",body=ErrorEnvelope),
(status=422,description="Invalid JSON fields",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn update_worker_download_settings_handler(
    access: Access,
    State(gw): State<Gateway>,
    Json(input): Json<DownloadSettingsInput>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Write, None).await {
        return err(error);
    }
    match gw
        .admin()
        .update_worker_download_settings(input.into())
        .await
    {
        Ok(settings) => Json(serde_json::json!({ "data": settings })).into_response(),
        Err(e) => worker_err(e),
    }
}

#[utoipa::path(get, path="/workers/hub-credentials", operation_id="worker_hub_credentials_get", summary="Get hub credential status without tokens",
responses((status=200, description="Get hub credential status without tokens", body=WorkerData<HubCredentialsView>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or component not found",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn get_worker_hub_credentials_handler(
    access: Access,
    State(gw): State<Gateway>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Read, None).await {
        return err(error);
    }
    match gw.admin().get_worker_hub_credentials().await {
        Ok(summary) => Json(serde_json::json!({ "data": summary })).into_response(),
        Err(e) => worker_err(e),
    }
}

#[utoipa::path(put, path="/workers/hub-credentials", operation_id="worker_hub_credentials_put", summary="Update a hub token. Omit token to preserve, send null to clear or a nonempty string to replace.",
request_body=HubCredentialInput,
responses((status=200, description="Update a hub token. Omit token to preserve, send null to clear or a nonempty string to replace.", body=WorkerData<HubCredentialView>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or component not found",body=ErrorEnvelope),
(status=415,description="JSON required",body=ErrorEnvelope),
(status=422,description="Invalid JSON fields",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn put_worker_hub_credential_handler(
    access: Access,
    State(gw): State<Gateway>,
    Json(req): Json<HubCredentialInput>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Write, None).await {
        return err(error);
    }
    match gw.admin().put_worker_hub_credential(req.into()).await {
        Ok(summary) => Json(serde_json::json!({ "data": summary })).into_response(),
        Err(e) => worker_err(e),
    }
}

#[utoipa::path(delete, path="/workers/hub-credentials/{hub}", operation_id="worker_hub_credentials_delete", summary="Clear a hub credential",
params(("hub"=CredentialHub,Path)),
responses((status=204, description="Clear a hub credential"),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or component not found",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn delete_worker_hub_credential_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(hub): Path<CredentialHub>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Delete, None).await {
        return err(error);
    }
    match gw.admin().delete_worker_hub_credential(hub.as_str()).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => worker_err(e),
    }
}

// ── Paginated Tasks ──

#[utoipa::path(get, path="/workers/{worker_id}/tasks", operation_id="worker_tasks",summary="List worker tasks by cursor",
params(("worker_id"=String,Path),("limit"=Option<usize>,Query,nullable=false),("cursor"=Option<String>,Query,nullable=false)),
responses((status=200,description="List worker tasks by cursor", body = WorkerData<WorkerTasksPage>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Global worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or token not found",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn list_worker_tasks_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Query(query): Query<WorkerTasksQuery>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Read, Some(&id)).await {
        return err(error);
    }
    match gw
        .admin()
        .list_worker_tasks(&id, query.cursor.as_deref(), query.limit)
        .await
    {
        Ok(page) => model_data(page).into_response(),
        Err(e) => worker_err(e),
    }
}
