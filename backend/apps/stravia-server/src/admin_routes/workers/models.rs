use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::Event;
use axum::response::{IntoResponse, Response};
use stravia_admin::GatewayAdminExt;
use stravia_admin::identity::AdminAction;
use stravia_admin::workers::WorkerAdminError;
use stravia_api_contract::ErrorEnvelope;
use stravia_core::Gateway;

use super::model_schema::*;
use super::schema::WorkerData;
use super::{Access, authorize_worker, worker_err, worker_redaction};
use crate::admin_routes::status::err;

// 不把节点诊断、签名下载地址或嵌套扩展中的凭据带入管理响应。
fn sensitive_model_field(key: &str) -> bool {
    // 支持带前缀的密钥名，如 hf_api_key、gated_credential；保留 gated_token_configured 这类状态。
    let mut suffix = key;
    loop {
        if [
            "password",
            "token",
            "secret",
            "api_key",
            "api-key",
            "authorization",
            "credentials",
            "credential",
            "cookie",
            "headers",
        ]
        .iter()
        .any(|name| suffix.eq_ignore_ascii_case(name))
        {
            return true;
        }
        let Some((_, tail)) = suffix.split_once(['_', '-']) else {
            return false;
        };
        suffix = tail;
    }
}

fn scrub_model(value: &mut serde_json::Value) {
    use serde_json::Value;
    match value {
        Value::Array(items) => items.iter_mut().for_each(scrub_model),
        Value::Object(fields) => {
            if let Some(Value::Object(spec)) = fields.get_mut("request_spec_json") {
                spec.retain(|key, _| key == "source_metadata");
            }
            if let Some(Value::Object(error)) = fields.get_mut("error") {
                error.remove("details");
                error.insert("message".into(), Value::from("Worker operation failed."));
            }
            for (key, field) in fields {
                if field.is_null() {
                    continue;
                }
                if key == "error_message" {
                    *field = Value::from("Worker operation failed.");
                } else if sensitive_model_field(key) {
                    *field = Value::from("[redacted]");
                } else {
                    scrub_model(field);
                }
            }
        }
        Value::String(text) => worker_redaction::scrub(text, stravia_worker_contract::redact_url),
        _ => {}
    }
}

pub(super) fn model_event(name: &'static str, mut payload: serde_json::Value) -> Event {
    scrub_model(&mut payload);
    Event::default().event(name).data(payload.to_string())
}

pub(super) fn model_data(data: impl serde::Serialize) -> Json<serde_json::Value> {
    let mut response = serde_json::json!({"data":data});
    scrub_model(&mut response);
    Json(response)
}

fn model_err(error: anyhow::Error) -> Response {
    if error.is::<stravia_admin::OperationCommitted>() || stravia_admin::is_storage_error(&error) {
        return err(error);
    }
    if let Some(conflict) = error.downcast_ref::<stravia_core::ResourceInUseError>() {
        let mut blockers = serde_json::json!(conflict.blockers);
        scrub_model(&mut blockers);
        return (StatusCode::CONFLICT, Json(serde_json::json!({
            "code": conflict.code(), "error": "Worker model is in use.", "params": {"blockers": blockers}
        }))).into_response();
    }
    let Some(cause) = error.downcast_ref::<WorkerAdminError>() else {
        // 包括 RPC 超时与断连：不能推断节点尚未执行写入。
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let status = match cause {
        WorkerAdminError::UpstreamUnavailable { .. } => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({
                    "code":"upstream_unavailable", "commit_state":"none", "source":"model"
                })),
            )
                .into_response();
        }
        WorkerAdminError::PreconditionRequired { code, params, .. } => {
            let mut params = params.clone();
            scrub_model(&mut params);
            return (
                StatusCode::PRECONDITION_FAILED,
                Json(serde_json::json!({
                    "code":code, "error":"Model license acceptance required.", "params":params
                })),
            )
                .into_response();
        }
        WorkerAdminError::InvalidInput(_) => StatusCode::BAD_REQUEST,
        WorkerAdminError::NotFound { .. } => StatusCode::NOT_FOUND,
        WorkerAdminError::Conflict { .. } => StatusCode::CONFLICT,
        _ => return worker_err(error),
    };
    (
        status,
        Json(serde_json::json!({"code":cause.code(),"error":"Worker model operation rejected."})),
    )
        .into_response()
}

// ── Read-Only Model Inventory ──

const DOWNLOAD_STATE_ERRORS: &[&str] = &["download_job_not_found", "invalid_download_state"];

#[utoipa::path(get, path="/workers/{worker_id}/models",operation_id="worker_model_list",summary="List installed models",
params(("worker_id"=String,Path)),
responses((status=200,description="List installed models",body=WorkerData<Vec<WorkerModelInventoryItem>>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or resource not found",body=ErrorEnvelope),
(status=409,description="Conflict or resource in use",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn list_worker_models_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Read, Some(&id)).await {
        return err(error);
    }
    match gw.admin().list_worker_models(&id).await {
        Ok(models) => model_data(models).into_response(),
        Err(e) => model_err(e),
    }
}

// ── Installed Model Operations, Local Import & Storage GC ──

#[utoipa::path(put, path="/workers/{worker_id}/models/{engine_id}/{model_id}",operation_id="worker_model_update",
    extensions(("x-stravia-domain-errors" = json!(["worker_model_not_found"]))),
    summary="Update model settings",
params(("worker_id"=String,Path),("engine_id"=String,Path),("model_id"=String,Path)),
request_body=UpdateWorkerModelRequest,
responses((status=200,description="Update model settings",body=WorkerData<WorkerModelInventoryItem>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or resource not found",body=ErrorEnvelope),
(status=409,description="Conflict or resource in use",body=ErrorEnvelope),
(status=415,description="JSON required",body=ErrorEnvelope),
(status=422,description="Invalid JSON fields",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn update_worker_model_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path((id, engine_id, model_id)): Path<(String, String, String)>,
    Json(req): Json<UpdateWorkerModelRequest>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Write, Some(&id)).await {
        return err(error);
    }
    match gw
        .admin()
        .update_worker_model(&id, &engine_id, &model_id, req.into())
        .await
    {
        Ok(item) => model_data(item).into_response(),
        Err(e) => model_err(e),
    }
}

#[utoipa::path(delete, path="/workers/{worker_id}/models/{engine_id}/{model_id}",operation_id="worker_model_delete",
    extensions(("x-stravia-domain-errors" = json!(["worker_model_not_found", "model_delete_failed"]))),
    summary="Delete an installed model",
params(("worker_id"=String,Path),("engine_id"=String,Path),("model_id"=String,Path),DeleteWorkerModelQuery),
responses((status=200,description="Delete an installed model",body=WorkerData<WorkerModelDeleteResult>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or resource not found",body=ErrorEnvelope),
(status=409,description="Conflict or resource in use",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn delete_worker_model_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path((id, engine_id, model_id)): Path<(String, String, String)>,
    Query(query): Query<DeleteWorkerModelQuery>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Delete, Some(&id)).await {
        return err(error);
    }
    match gw
        .admin()
        .delete_worker_model(&id, &engine_id, &model_id, query.run_gc)
        .await
    {
        Ok(result) => model_data(result).into_response(),
        Err(e) => model_err(e),
    }
}

#[utoipa::path(post, path="/workers/{worker_id}/models/{engine_id}/{model_id}/check-update",operation_id="worker_model_check_update",
    extensions(("x-stravia-domain-errors" = json!(["worker_model_not_found", "model_variant_unavailable", "upstream_unavailable"]))),
    summary="Check for remote model updates",
params(("worker_id"=String,Path),("engine_id"=String,Path),("model_id"=String,Path)),
responses((status=200,description="Check for remote model updates",body=WorkerData<ModelCheckUpdateResponse>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or resource not found",body=ErrorEnvelope),
(status=409,description="Conflict or resource in use",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn check_worker_model_update_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path((id, engine_id, model_id)): Path<(String, String, String)>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Read, Some(&id)).await {
        return err(error);
    }
    match gw
        .admin()
        .check_worker_model_update(&id, &engine_id, &model_id)
        .await
    {
        Ok(result) => model_data(result).into_response(),
        Err(e) => model_err(e),
    }
}

#[utoipa::path(post, path="/workers/{worker_id}/models/probe-local",operation_id="worker_model_probe_local",
    extensions(("x-stravia-domain-errors" = json!(["model_engine_mismatch", "worker_feature_unavailable"]))),
    summary="Inspect local model files without importing",
params(("worker_id"=String,Path)),
request_body=ProbeLocalModelsApiRequest,
responses((status=200,description="Inspect local model files without importing",body=WorkerData<ModelProbeLocalResponse>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or resource not found",body=ErrorEnvelope),
(status=409,description="Conflict or resource in use",body=ErrorEnvelope),
(status=415,description="JSON required",body=ErrorEnvelope),
(status=422,description="Invalid JSON fields",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn probe_local_worker_models_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(req): Json<ProbeLocalModelsApiRequest>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Read, Some(&id)).await {
        return err(error);
    }
    match gw.admin().probe_local_worker_models(&id, req.into()).await {
        Ok(result) => model_data(result).into_response(),
        Err(e) => model_err(e),
    }
}

#[utoipa::path(post, path="/workers/{worker_id}/models/import-local",operation_id="worker_model_import_local",
    extensions(("x-stravia-domain-errors" = json!(["worker_feature_unavailable"]))),
    summary="Import local model files",
params(("worker_id"=String,Path)),
request_body=ImportLocalModelsApiRequest,
responses((status=200,description="Import local model files",body=WorkerData<ModelImportLocalResponse>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or resource not found",body=ErrorEnvelope),
(status=409,description="Conflict or resource in use",body=ErrorEnvelope),
(status=415,description="JSON required",body=ErrorEnvelope),
(status=422,description="Invalid JSON fields",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn import_local_worker_models_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(req): Json<ImportLocalModelsApiRequest>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Write, Some(&id)).await {
        return err(error);
    }
    match gw.admin().import_local_worker_models(&id, req.into()).await {
        Ok(result) => model_data(result).into_response(),
        Err(e) => model_err(e),
    }
}

#[utoipa::path(post, path="/workers/{worker_id}/storage/gc",operation_id="worker_storage_gc",summary="Collect unused storage. Set dry_run=true to preview; omission executes cleanup.",
params(("worker_id"=String,Path)),
request_body=StorageGcApiRequest,
responses((status=200,description="Collect unused storage. Set dry_run=true to preview; omission executes cleanup.",body=WorkerData<StorageGcResponse>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or resource not found",body=ErrorEnvelope),
(status=409,description="Conflict or resource in use",body=ErrorEnvelope),
(status=415,description="JSON required",body=ErrorEnvelope),
(status=422,description="Invalid JSON fields",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn gc_worker_storage_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    body: Option<Json<StorageGcApiRequest>>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Write, Some(&id)).await {
        return err(error);
    }
    let req = body.map(|Json(v)| v).unwrap_or_default();
    match gw.admin().gc_worker_storage(&id, req.into()).await {
        Ok(result) => model_data(result).into_response(),
        Err(e) => model_err(e),
    }
}

// ── Zero-Catalog Model Discovery, Hub Resolve, Model Card & License Gate ──

#[utoipa::path(get, path="/workers/{worker_id}/models/discover",operation_id="worker_model_discover",summary="Discover compatible models",
params(("worker_id"=String,Path),WorkerModelDiscoverQuery),
responses((status=200,description="Discover compatible models",body=WorkerData<WorkerModelDiscoverResponse>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or resource not found",body=ErrorEnvelope),
(status=409,description="Conflict or resource in use",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn discover_worker_models_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Query(query): Query<WorkerModelDiscoverQuery>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Read, Some(&id)).await {
        return err(error);
    }
    match gw.admin().discover_worker_models(&id, query.into()).await {
        Ok(result) => model_data(result).into_response(),
        Err(e) => model_err(e),
    }
}

#[utoipa::path(post, path="/workers/{worker_id}/models/hub-resolve",operation_id="worker_model_hub_resolve",
    extensions(("x-stravia-domain-errors" = json!(["upstream_unavailable"]))),
    summary="Resolve hub files and variants",
params(("worker_id"=String,Path)),
request_body=HubResolveApiRequest,
responses((status=200,description="Resolve hub files and variants",body=WorkerData<HubResolveApiResponse>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or resource not found",body=ErrorEnvelope),
(status=409,description="Conflict or resource in use",body=ErrorEnvelope),
(status=415,description="JSON required",body=ErrorEnvelope),
(status=422,description="Invalid JSON fields",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn hub_resolve_worker_models_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(req): Json<HubResolveApiRequest>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Read, Some(&id)).await {
        return err(error);
    }
    match gw.admin().hub_resolve_worker_models(&id, req.into()).await {
        Ok(result) => model_data(result).into_response(),
        Err(e) => model_err(e),
    }
}

#[utoipa::path(post, path="/workers/{worker_id}/models/card",operation_id="worker_model_card",
    extensions(("x-stravia-domain-errors" = json!(["model_card_not_found", "upstream_unavailable"]))),
    summary="Read sanitized model card",
params(("worker_id"=String,Path)),
request_body=ModelCardApiRequest,
responses((status=200,description="Read sanitized model card",body=WorkerData<ModelCardApiResponse>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or resource not found",body=ErrorEnvelope),
(status=409,description="Conflict or resource in use",body=ErrorEnvelope),
(status=415,description="JSON required",body=ErrorEnvelope),
(status=422,description="Invalid JSON fields",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn fetch_worker_model_card_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(req): Json<ModelCardApiRequest>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Read, Some(&id)).await {
        return err(error);
    }
    match gw.admin().fetch_worker_model_card(&id, req.into()).await {
        Ok(result) => model_data(result).into_response(),
        Err(e) => model_err(e),
    }
}

#[utoipa::path(post, path="/workers/{worker_id}/models/license-acceptances",operation_id="worker_model_accept_license",summary="Record instance-wide model license acceptance",
params(("worker_id"=String,Path)),
request_body=RecordLicenseAcceptanceRequest,
responses((status=201,description="Record instance-wide model license acceptance",body=WorkerData<WorkerModelLicenseAcceptanceRecord>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or resource not found",body=ErrorEnvelope),
(status=409,description="Conflict or resource in use",body=ErrorEnvelope),
(status=415,description="JSON required",body=ErrorEnvelope),
(status=422,description="Invalid JSON fields",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn record_worker_model_license_acceptance_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(req): Json<RecordLicenseAcceptanceRequest>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Write, Some(&id)).await {
        return err(error);
    }
    match gw
        .admin()
        .record_worker_model_license_acceptance(&id, req.into())
        .await
    {
        Ok(record) => (StatusCode::CREATED, model_data(record)).into_response(),
        Err(e) => model_err(e),
    }
}

// ── Persistent Model Download Queue ──

#[utoipa::path(get, path="/workers/{worker_id}/model-downloads",operation_id="worker_download_list",summary="List persisted download jobs",
params(("worker_id"=String,Path)),
responses((status=200,description="List persisted download jobs",body=WorkerData<Vec<WorkerModelDownloadJobRecord>>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or resource not found",body=ErrorEnvelope),
(status=409,description="Conflict or resource in use",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn list_worker_model_downloads_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Read, Some(&id)).await {
        return err(error);
    }
    match gw.admin().list_worker_model_downloads(&id).await {
        Ok(jobs) => model_data(jobs).into_response(),
        Err(e) => model_err(e),
    }
}

#[utoipa::path(post, path="/workers/{worker_id}/model-downloads",operation_id="worker_download_enqueue",
    extensions(("x-stravia-domain-errors" = json!(["license_acceptance_required", "resource_in_use", "worker_feature_unavailable"]))),
    summary="Create a persistent download job",
params(("worker_id"=String,Path)),
request_body=EnqueueModelDownloadRequest,
responses((status=201,description="Persisted, not necessarily completed. Track data.id via GET model-downloads or live model_download events by job_id (no replay).",body=WorkerData<WorkerModelDownloadJobRecord>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or resource not found",body=ErrorEnvelope),
(status=409,description="Conflict or resource in use",body=ErrorEnvelope),
(status=412,description="License acceptance required",body=ErrorEnvelope),
(status=415,description="JSON required",body=ErrorEnvelope),
(status=422,description="Invalid JSON fields",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn enqueue_worker_model_download_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(req): Json<EnqueueModelDownloadRequest>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Write, Some(&id)).await {
        return err(error);
    }
    match gw
        .admin()
        .enqueue_worker_model_download(&id, req.into())
        .await
    {
        Ok(job) => (StatusCode::CREATED, model_data(job)).into_response(),
        Err(e) => model_err(e),
    }
}

#[utoipa::path(post, path="/workers/{worker_id}/model-downloads/{job_id}/pause",operation_id="worker_download_pause",
    extensions(("x-stravia-domain-errors" = json!(DOWNLOAD_STATE_ERRORS))),
    summary="Pause a download",
params(("worker_id"=String,Path),("job_id"=String,Path)),
responses((status=200,description="Persisted, not necessarily completed. Track data.id via GET model-downloads or live model_download events by job_id (no replay).",body=WorkerData<WorkerModelDownloadJobRecord>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or resource not found",body=ErrorEnvelope),
(status=409,description="Conflict or resource in use",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn pause_worker_model_download_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path((id, job_id)): Path<(String, String)>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Write, Some(&id)).await {
        return err(error);
    }
    match gw.admin().pause_worker_model_download(&id, &job_id).await {
        Ok(job) => model_data(job).into_response(),
        Err(e) => model_err(e),
    }
}

#[utoipa::path(post, path="/workers/{worker_id}/model-downloads/{job_id}/resume",operation_id="worker_download_resume",
    extensions(("x-stravia-domain-errors" = json!(DOWNLOAD_STATE_ERRORS))),
    summary="Resume a download",
params(("worker_id"=String,Path),("job_id"=String,Path)),
responses((status=200,description="Persisted, not necessarily completed. Track data.id via GET model-downloads or live model_download events by job_id (no replay).",body=WorkerData<WorkerModelDownloadJobRecord>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or resource not found",body=ErrorEnvelope),
(status=409,description="Conflict or resource in use",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn resume_worker_model_download_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path((id, job_id)): Path<(String, String)>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Write, Some(&id)).await {
        return err(error);
    }
    match gw.admin().resume_worker_model_download(&id, &job_id).await {
        Ok(job) => model_data(job).into_response(),
        Err(e) => model_err(e),
    }
}

#[utoipa::path(post, path="/workers/{worker_id}/model-downloads/{job_id}/retry",operation_id="worker_download_retry",
    extensions(("x-stravia-domain-errors" = json!(["download_job_not_found", "invalid_download_state", "resource_in_use"]))),
    summary="Retry a failed download",
params(("worker_id"=String,Path),("job_id"=String,Path)),
responses((status=200,description="Persisted, not necessarily completed. Track data.id via GET model-downloads or live model_download events by job_id (no replay).",body=WorkerData<WorkerModelDownloadJobRecord>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or resource not found",body=ErrorEnvelope),
(status=409,description="Conflict or resource in use",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn retry_worker_model_download_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path((id, job_id)): Path<(String, String)>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Write, Some(&id)).await {
        return err(error);
    }
    match gw.admin().retry_worker_model_download(&id, &job_id).await {
        Ok(job) => model_data(job).into_response(),
        Err(e) => model_err(e),
    }
}

#[utoipa::path(post, path="/workers/{worker_id}/model-downloads/{job_id}/cancel",operation_id="worker_download_cancel",
    extensions(("x-stravia-domain-errors" = json!(DOWNLOAD_STATE_ERRORS))),
    summary="Cancel a download",
params(("worker_id"=String,Path),("job_id"=String,Path)),
responses((status=200,description="Persisted, not necessarily completed. Track data.id via GET model-downloads or live model_download events by job_id (no replay).",body=WorkerData<WorkerModelDownloadJobRecord>),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or resource not found",body=ErrorEnvelope),
(status=409,description="Conflict or resource in use",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn cancel_worker_model_download_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path((id, job_id)): Path<(String, String)>,
) -> Response {
    if let Err(error) = authorize_worker(&access, AdminAction::Write, Some(&id)).await {
        return err(error);
    }
    match gw.admin().cancel_worker_model_download(&id, &job_id).await {
        Ok(job) => model_data(job).into_response(),
        Err(e) => model_err(e),
    }
}
