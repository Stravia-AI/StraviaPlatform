mod schema;
#[path = "../../../worker_redaction.rs"]
mod worker_redaction;
use schema::*;
use std::collections::HashMap;
use std::convert::Infallible;
use std::time::{Duration, Instant};
use stravia_admin::GatewayAdminExt;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures::stream;
use serde::Deserialize;
use stravia_admin::worker_components::ComponentUninstallApiRequest;
mod model_schema;
use model_schema::*;
use stravia_admin::workers::WorkerAdminError;
use stravia_core::Gateway;
use stravia_worker::WorkerEvent;
use stravia_worker_contract::ModelDownloadStage;
use tokio::sync::broadcast;

use super::status::{err, resource_in_use_response};
use crate::operations::OperationRegistry;
use axum::Extension;
use stravia_admin::identity::{
    AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef, AuthorizationDenied,
};
use stravia_api_contract::{
    Action, ErrorEnvelope, ExecutableTask, Guard, Idempotency, OperationMeta, Permission, TaskSpec,
};

macro_rules! worker_meta {
 ($id:literal,[$($cmd:literal),+],$action:ident,$guard:ident,$secret:literal)=>{ OperationMeta{operation_id:$id,command:&[$($cmd),+],permissions:&[Permission{resource:"worker",action:Action::$action}],guard:Guard::$guard,secret_output:$secret,idempotency:Idempotency::None,dry_run:false,sources:&[]}};
}

pub(super) fn operations() -> OperationRegistry {
    let mut registry = OperationRegistry::default()
        .routes(utoipa_axum::routes!(list_worker_models_handler))
        .expect("invalid worker_model_list route")
        .routes(utoipa_axum::routes!(discover_worker_models_handler))
        .expect("invalid worker_model_discover route")
        .routes(utoipa_axum::routes!(hub_resolve_worker_models_handler))
        .expect("invalid worker_model_hub_resolve route")
        .routes(utoipa_axum::routes!(fetch_worker_model_card_handler))
        .expect("invalid worker_model_card route")
        .routes(utoipa_axum::routes!(
            record_worker_model_license_acceptance_handler
        ))
        .expect("invalid worker_model_accept_license route")
        .routes(utoipa_axum::routes!(probe_local_worker_models_handler))
        .expect("invalid worker_model_probe_local route")
        .routes(utoipa_axum::routes!(import_local_worker_models_handler))
        .expect("invalid worker_model_import_local route")
        .routes(utoipa_axum::routes!(update_worker_model_handler))
        .expect("invalid worker_model_update route")
        .routes(utoipa_axum::routes!(delete_worker_model_handler))
        .expect("invalid worker_model_delete route")
        .routes(utoipa_axum::routes!(check_worker_model_update_handler))
        .expect("invalid worker_model_check_update route")
        .routes(utoipa_axum::routes!(list_worker_model_downloads_handler))
        .expect("invalid worker_download_list route")
        .routes(utoipa_axum::routes!(enqueue_worker_model_download_handler))
        .expect("invalid worker_download_enqueue route")
        .routes(utoipa_axum::routes!(pause_worker_model_download_handler))
        .expect("invalid worker_download_pause route")
        .routes(utoipa_axum::routes!(resume_worker_model_download_handler))
        .expect("invalid worker_download_resume route")
        .routes(utoipa_axum::routes!(retry_worker_model_download_handler))
        .expect("invalid worker_download_retry route")
        .routes(utoipa_axum::routes!(cancel_worker_model_download_handler))
        .expect("invalid worker_download_cancel route")
        .routes(utoipa_axum::routes!(gc_worker_storage_handler))
        .expect("invalid worker_storage_gc route")
        .routes(utoipa_axum::routes!(worker_events_handler))
        .expect("invalid worker_events route")
        .routes(utoipa_axum::routes!(get_worker_download_settings_handler))
        .expect("invalid worker_download_settings_get route")
        .routes(utoipa_axum::routes!(
            update_worker_download_settings_handler
        ))
        .expect("invalid worker_download_settings_update route")
        .routes(utoipa_axum::routes!(get_worker_hub_credentials_handler))
        .expect("invalid worker_hub_credentials_get route")
        .routes(utoipa_axum::routes!(put_worker_hub_credential_handler))
        .expect("invalid worker_hub_credentials_put route")
        .routes(utoipa_axum::routes!(delete_worker_hub_credential_handler))
        .expect("invalid worker_hub_credentials_delete route")
        .routes(utoipa_axum::routes!(list_worker_components_handler))
        .expect("invalid worker_component_list route")
        .routes(utoipa_axum::routes!(uninstall_worker_component_handler))
        .expect("invalid worker_component_uninstall route")
        .routes(utoipa_axum::routes!(preflight_worker_component_handler))
        .expect("invalid worker_component_preflight route")
        .routes(utoipa_axum::routes!(install_worker_component_handler))
        .expect("invalid worker_component_install route")
        .routes(utoipa_axum::routes!(list_workers_handler))
        .expect("invalid worker_list route")
        .routes(utoipa_axum::routes!(create_worker_handler))
        .expect("invalid worker_create route")
        .routes(utoipa_axum::routes!(get_worker_handler))
        .expect("invalid worker_get route")
        .routes(utoipa_axum::routes!(update_worker_handler))
        .expect("invalid worker_update route")
        .routes(utoipa_axum::routes!(delete_worker_handler))
        .expect("invalid worker_delete route")
        .routes(utoipa_axum::routes!(drain_worker_handler))
        .expect("invalid worker_drain route")
        .routes(utoipa_axum::routes!(activate_worker_handler))
        .expect("invalid worker_activate route")
        .routes(utoipa_axum::routes!(disable_worker_handler))
        .expect("invalid worker_disable route")
        .routes(utoipa_axum::routes!(revoke_worker_handler))
        .expect("invalid worker_revoke route")
        .routes(utoipa_axum::routes!(list_enrollment_tokens_handler))
        .expect("invalid worker_enrollment_list route")
        .routes(utoipa_axum::routes!(issue_enrollment_token_handler))
        .expect("invalid worker_enrollment_issue route")
        .routes(utoipa_axum::routes!(revoke_enrollment_token_handler))
        .expect("invalid worker_enrollment_revoke route")
        .routes(utoipa_axum::routes!(rotate_worker_credentials_handler))
        .expect("invalid worker_credentials_rotate route")
        .routes(utoipa_axum::routes!(list_worker_tasks_handler))
        .expect("invalid worker_tasks route")
        .routes(utoipa_axum::routes!(get_worker_telemetry_history_handler))
        .expect("invalid worker_telemetry route")
        .routes(utoipa_axum::routes!(switch_remote_worker))
        .expect("invalid remote worker switch route");
    registry.operations.extend([
        worker_meta!(
            "worker_model_list",
            ["worker", "model", "list"],
            Read,
            Direct,
            false
        ),
        worker_meta!(
            "worker_model_discover",
            ["worker", "model", "discover"],
            Read,
            Direct,
            false
        ),
        worker_meta!(
            "worker_model_hub_resolve",
            ["worker", "model", "hub-resolve"],
            Read,
            Direct,
            false
        ),
        worker_meta!(
            "worker_model_card",
            ["worker", "model", "card"],
            Read,
            Direct,
            false
        ),
        worker_meta!(
            "worker_model_accept_license",
            ["worker", "model", "accept-license"],
            Write,
            Confirm,
            false
        ),
        worker_meta!(
            "worker_model_probe_local",
            ["worker", "model", "probe-local"],
            Read,
            Direct,
            false
        ),
        worker_meta!(
            "worker_model_import_local",
            ["worker", "model", "import-local"],
            Write,
            Confirm,
            false
        ),
        worker_meta!(
            "worker_model_update",
            ["worker", "model", "update"],
            Write,
            Confirm,
            false
        ),
        worker_meta!(
            "worker_model_delete",
            ["worker", "model", "delete"],
            Delete,
            Confirm,
            false
        ),
        worker_meta!(
            "worker_model_check_update",
            ["worker", "model", "check-update"],
            Read,
            Direct,
            false
        ),
        worker_meta!(
            "worker_download_list",
            ["worker", "download", "list"],
            Read,
            Direct,
            false
        ),
        worker_meta!(
            "worker_download_enqueue",
            ["worker", "download", "enqueue"],
            Write,
            Confirm,
            false
        ),
        worker_meta!(
            "worker_download_pause",
            ["worker", "download", "pause"],
            Write,
            Confirm,
            false
        ),
        worker_meta!(
            "worker_download_resume",
            ["worker", "download", "resume"],
            Write,
            Confirm,
            false
        ),
        worker_meta!(
            "worker_download_retry",
            ["worker", "download", "retry"],
            Write,
            Confirm,
            false
        ),
        worker_meta!(
            "worker_download_cancel",
            ["worker", "download", "cancel"],
            Write,
            Confirm,
            false
        ),
        worker_meta!(
            "worker_storage_gc",
            ["worker", "storage", "gc"],
            Write,
            Confirm,
            false
        ),
        worker_meta!("worker_events", ["worker", "events"], Read, Direct, false),
        worker_meta!(
            "worker_download_settings_get",
            ["worker", "download-settings", "get"],
            Read,
            Direct,
            false
        ),
        worker_meta!(
            "worker_download_settings_update",
            ["worker", "download-settings", "update"],
            Write,
            Confirm,
            false
        ),
        worker_meta!(
            "worker_hub_credentials_get",
            ["worker", "hub-credentials", "get"],
            Read,
            Direct,
            false
        ),
        worker_meta!(
            "worker_hub_credentials_put",
            ["worker", "hub-credentials", "put"],
            Write,
            Confirm,
            false
        ),
        worker_meta!(
            "worker_hub_credentials_delete",
            ["worker", "hub-credentials", "delete"],
            Delete,
            Confirm,
            false
        ),
        worker_meta!(
            "worker_component_list",
            ["worker", "component", "list"],
            Read,
            Direct,
            false
        ),
        worker_meta!(
            "worker_component_uninstall",
            ["worker", "component", "uninstall"],
            Delete,
            Confirm,
            false
        ),
        worker_meta!(
            "worker_component_preflight",
            ["worker", "component", "preflight"],
            Read,
            Direct,
            false
        ),
        worker_meta!(
            "worker_component_install",
            ["worker", "component", "install"],
            Write,
            Confirm,
            false
        ),
        worker_meta!("worker_list", ["worker", "list"], Read, Direct, false),
        worker_meta!("worker_create", ["worker", "create"], Write, Confirm, true),
        worker_meta!("worker_get", ["worker", "get"], Read, Direct, false),
        worker_meta!("worker_update", ["worker", "update"], Write, Confirm, false),
        worker_meta!(
            "worker_delete",
            ["worker", "delete"],
            Delete,
            Confirm,
            false
        ),
        worker_meta!("worker_drain", ["worker", "drain"], Write, Confirm, false),
        worker_meta!(
            "worker_activate",
            ["worker", "activate"],
            Write,
            Confirm,
            false
        ),
        worker_meta!(
            "worker_disable",
            ["worker", "disable"],
            Write,
            Confirm,
            false
        ),
        worker_meta!("worker_revoke", ["worker", "revoke"], Write, Confirm, false),
        worker_meta!(
            "worker_enrollment_list",
            ["worker", "enrollment", "list"],
            Read,
            Direct,
            false
        ),
        worker_meta!(
            "worker_enrollment_issue",
            ["worker", "enrollment", "issue"],
            Write,
            Confirm,
            true
        ),
        worker_meta!(
            "worker_enrollment_revoke",
            ["worker", "enrollment", "revoke"],
            Delete,
            Confirm,
            false
        ),
        worker_meta!(
            "worker_credentials_rotate",
            ["worker", "credentials", "rotate"],
            Write,
            Confirm,
            false
        ),
        worker_meta!("worker_tasks", ["worker", "tasks"], Read, Direct, false),
        worker_meta!(
            "worker_telemetry",
            ["worker", "telemetry"],
            Read,
            Direct,
            false
        ),
    ]);
    registry.tasks.push(TaskSpec::Executable(ExecutableTask {
        command: &["worker", "inspect"],
        operations: &[
            "worker_get",
            "worker_tasks",
            "worker_telemetry",
            "worker_enrollment_list",
        ],
    }));
    registry.operations.push(OperationMeta {
        operation_id: "worker_switch_remote",
        command: &["worker", "switch-remote"],
        permissions: &[Permission {
            resource: "worker",
            action: Action::Write,
        }],
        guard: Guard::Confirm,
        secret_output: false,
        idempotency: Idempotency::None,
        dry_run: false,
        sources: &[],
    });
    registry.tasks.push(TaskSpec::Executable(ExecutableTask {
        command: &["worker", "transfer-slot"],
        operations: &["worker_switch_remote"],
    }));
    registry.tasks.extend([
        TaskSpec::Executable(ExecutableTask {
            command: &["worker", "manage-models"],
            operations: &[
                "worker_model_list",
                "worker_model_discover",
                "worker_model_hub_resolve",
                "worker_model_card",
                "worker_model_accept_license",
                "worker_model_probe_local",
                "worker_model_import_local",
                "worker_model_update",
                "worker_model_delete",
                "worker_model_check_update",
            ],
        }),
        TaskSpec::Executable(ExecutableTask {
            command: &["worker", "manage-downloads"],
            operations: &[
                "worker_download_list",
                "worker_download_enqueue",
                "worker_download_pause",
                "worker_download_resume",
                "worker_download_retry",
                "worker_download_cancel",
            ],
        }),
        TaskSpec::Executable(ExecutableTask {
            command: &["worker", "clean-storage"],
            operations: &["worker_storage_gc"],
        }),
        TaskSpec::Executable(ExecutableTask {
            command: &["worker", "configure-downloads"],
            operations: &[
                "worker_download_settings_get",
                "worker_download_settings_update",
                "worker_hub_credentials_get",
                "worker_hub_credentials_put",
                "worker_hub_credentials_delete",
            ],
        }),
        TaskSpec::Executable(ExecutableTask {
            command: &["worker", "manage-components"],
            operations: &[
                "worker_events",
                "worker_component_list",
                "worker_component_uninstall",
                "worker_component_preflight",
                "worker_component_install",
            ],
        }),
    ]);
    registry
}

type Access = (
    Extension<AdminPrincipal>,
    Extension<std::sync::Arc<dyn AdminAuthorizer>>,
);

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct SwitchRemoteWorker {
    current_worker_id: String,
    target_worker_id: String,
}

async fn authorize_switch(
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
async fn switch_remote_worker(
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

const TELEMETRY_THROTTLE_INTERVAL: Duration = Duration::from_secs(2);
const MODEL_DOWNLOAD_THROTTLE_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerTasksQuery {
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerEventsQuery {
    #[serde(default)]
    worker_id: Option<String>,
}

async fn authorize_worker(
    (Extension(user), Extension(auth)): &Access,
    action: AdminAction,
    id: Option<&str>,
) -> anyhow::Result<()> {
    if user.project_scopes.is_some() {
        return Err(AuthorizationDenied::forbidden("forbidden", "Global access required").into());
    }
    auth.authorize(user, action, &AdminResourceRef::new("worker", id))
        .await?;
    Ok(())
}

fn worker_err(error: anyhow::Error) -> Response {
    if error.is::<stravia_admin::OperationCommitted>() {
        return err(error);
    }

    if let Some(admin_err) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<WorkerAdminError>())
    {
        return match admin_err {
            WorkerAdminError::NotFound { code, message } => (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "code": code,
                    "error": message,
                })),
            )
                .into_response(),
            WorkerAdminError::QuotaExceeded {
                message,
                current_online_worker,
                max_online_workers,
            } => (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "code": admin_err.code(),
                    "error": message,
                    "params": {
                        "current_online_worker": current_online_worker,
                        "max_online_workers": max_online_workers,
                    },
                })),
            )
                .into_response(),
            WorkerAdminError::Conflict { code, message } => (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "code": code,
                    "error": message,
                })),
            )
                .into_response(),
            WorkerAdminError::PreconditionRequired {
                code,
                message,
                params,
            } => (
                StatusCode::PRECONDITION_FAILED,
                Json(serde_json::json!({
                    "code": code,
                    "error": message,
                    "params": params,
                })),
            )
                .into_response(),
            // 组件发行包在入队前解析；入队后错误由上方 OperationCommitted 优先处理。
            WorkerAdminError::UpstreamUnavailable {
                code: "upstream_unavailable",
                ..
            } => (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"code":admin_err.code(),"commit_state":"none"})),
            )
                .into_response(),
            WorkerAdminError::UpstreamUnavailable { code, message } => (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({
                    "code": code,
                    "error": message,
                })),
            )
                .into_response(),
            // 节点记录未删除，但连接已摘除，在途任务也已取消，不能盲目重试。
            WorkerAdminError::DeleteDisconnectFailed(_)
            | WorkerAdminError::DeleteAfterDisconnect(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorEnvelope {
                    code: admin_err.code().into(),
                    message: admin_err.to_string(),
                    field: None,
                    params: None,
                    blockers: None,
                    commit_state: stravia_api_contract::CommitState::Partial,
                    retryable: false,
                }),
            )
                .into_response(),
            WorkerAdminError::InvalidInput(message) => (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "code": admin_err.code(),
                    "error": message,
                })),
            )
                .into_response(),
        };
    }
    if let Some(in_use) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<stravia_core::ResourceInUseError>())
    {
        return resource_in_use_response(in_use);
    }
    err(error)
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
async fn list_workers_handler(access: Access, State(gw): State<Gateway>) -> Response {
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
async fn create_worker_handler(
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
async fn get_worker_handler(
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
struct WorkerTelemetryHistoryQuery {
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
async fn get_worker_telemetry_history_handler(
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
async fn update_worker_handler(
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

#[utoipa::path(delete, path="/workers/{worker_id}", operation_id="worker_delete",summary="Disconnect and delete an unreferenced worker",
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
async fn delete_worker_handler(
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
async fn drain_worker_handler(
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

#[utoipa::path(post, path="/workers/{worker_id}/activate", operation_id="worker_activate",summary="Activate a worker",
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
async fn activate_worker_handler(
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
async fn disable_worker_handler(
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
async fn revoke_worker_handler(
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
async fn list_enrollment_tokens_handler(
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
async fn issue_enrollment_token_handler(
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

#[utoipa::path(delete, path="/workers/{worker_id}/enrollment-tokens/{token_id}", operation_id="worker_enrollment_revoke",summary="Revoke an enrollment token",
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
async fn revoke_enrollment_token_handler(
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
async fn rotate_worker_credentials_handler(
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
async fn get_worker_download_settings_handler(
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
async fn update_worker_download_settings_handler(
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
async fn get_worker_hub_credentials_handler(access: Access, State(gw): State<Gateway>) -> Response {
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
async fn put_worker_hub_credential_handler(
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
async fn delete_worker_hub_credential_handler(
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

// ── Read-Only Model Inventory & Paginated Tasks ──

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
async fn list_worker_models_handler(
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
async fn list_worker_tasks_handler(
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
async fn list_worker_components_handler(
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

#[utoipa::path(post, path="/workers/{worker_id}/components/{component_id}/preflight", operation_id="worker_component_preflight", summary="Check component compatibility without installing",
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
async fn preflight_worker_component_handler(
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

#[utoipa::path(post, path="/workers/{worker_id}/components/{component_id}/install", operation_id="worker_component_install", summary="Queue component installation",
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
async fn install_worker_component_handler(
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

#[utoipa::path(delete, path="/workers/{worker_id}/components/{component_id}", operation_id="worker_component_uninstall", summary="Queue component removal",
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
async fn uninstall_worker_component_handler(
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

fn model_event(name: &'static str, mut payload: serde_json::Value) -> Event {
    scrub_model(&mut payload);
    Event::default().event(name).data(payload.to_string())
}

fn model_data(data: impl serde::Serialize) -> Json<serde_json::Value> {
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

// ── Installed Model Operations, Local Import & Storage GC ──

#[utoipa::path(put, path="/workers/{worker_id}/models/{engine_id}/{model_id}",operation_id="worker_model_update",summary="Update model settings",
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
async fn update_worker_model_handler(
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

#[utoipa::path(delete, path="/workers/{worker_id}/models/{engine_id}/{model_id}",operation_id="worker_model_delete",summary="Delete an installed model",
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
async fn delete_worker_model_handler(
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

#[utoipa::path(post, path="/workers/{worker_id}/models/{engine_id}/{model_id}/check-update",operation_id="worker_model_check_update",summary="Check for remote model updates",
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
async fn check_worker_model_update_handler(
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

#[utoipa::path(post, path="/workers/{worker_id}/models/probe-local",operation_id="worker_model_probe_local",summary="Inspect local model files without importing",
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
async fn probe_local_worker_models_handler(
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

#[utoipa::path(post, path="/workers/{worker_id}/models/import-local",operation_id="worker_model_import_local",summary="Import local model files",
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
async fn import_local_worker_models_handler(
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
async fn gc_worker_storage_handler(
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
async fn discover_worker_models_handler(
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

#[utoipa::path(post, path="/workers/{worker_id}/models/hub-resolve",operation_id="worker_model_hub_resolve",summary="Resolve hub files and variants",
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
async fn hub_resolve_worker_models_handler(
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

#[utoipa::path(post, path="/workers/{worker_id}/models/card",operation_id="worker_model_card",summary="Read sanitized model card",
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
async fn fetch_worker_model_card_handler(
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
async fn record_worker_model_license_acceptance_handler(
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
async fn list_worker_model_downloads_handler(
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

#[utoipa::path(post, path="/workers/{worker_id}/model-downloads",operation_id="worker_download_enqueue",summary="Create a persistent download job",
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
async fn enqueue_worker_model_download_handler(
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

#[utoipa::path(post, path="/workers/{worker_id}/model-downloads/{job_id}/pause",operation_id="worker_download_pause",summary="Pause a download",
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
async fn pause_worker_model_download_handler(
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

#[utoipa::path(post, path="/workers/{worker_id}/model-downloads/{job_id}/resume",operation_id="worker_download_resume",summary="Resume a download",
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
async fn resume_worker_model_download_handler(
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

#[utoipa::path(post, path="/workers/{worker_id}/model-downloads/{job_id}/retry",operation_id="worker_download_retry",summary="Retry a failed download",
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
async fn retry_worker_model_download_handler(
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

#[utoipa::path(post, path="/workers/{worker_id}/model-downloads/{job_id}/cancel",operation_id="worker_download_cancel",summary="Cancel a download",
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
async fn cancel_worker_model_download_handler(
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

// ── Single Admin SSE Stream (`GET /api/v1/workers/events`) ──

#[derive(Debug, Clone)]
struct DownloadThrottleEntry {
    at: Instant,
    downloaded_bytes: u64,
    total_bytes: u64,
    stage: ModelDownloadStage,
}

#[derive(Debug)]
struct WorkerEventThrottleState {
    telemetry_interval: Duration,
    download_interval: Duration,
    last_telemetry_emitted: HashMap<String, Instant>,
    last_download_emitted: HashMap<(String, String), DownloadThrottleEntry>,
}

impl Default for WorkerEventThrottleState {
    fn default() -> Self {
        Self::new(
            TELEMETRY_THROTTLE_INTERVAL,
            MODEL_DOWNLOAD_THROTTLE_INTERVAL,
        )
    }
}

impl WorkerEventThrottleState {
    fn new(telemetry_interval: Duration, download_interval: Duration) -> Self {
        Self {
            telemetry_interval,
            download_interval,
            last_telemetry_emitted: HashMap::new(),
            last_download_emitted: HashMap::new(),
        }
    }

    fn should_emit(&mut self, event: &WorkerEvent, now: Instant) -> bool {
        match event {
            WorkerEvent::WorkerState { .. }
            | WorkerEvent::ComponentJob { .. }
            | WorkerEvent::WorkerModelsChanged { .. }
            | WorkerEvent::WorkerTasksChanged { .. } => true,
            WorkerEvent::WorkerTelemetry { worker_id, .. } => {
                if let Some(last) = self.last_telemetry_emitted.get(worker_id)
                    && now.duration_since(*last) < self.telemetry_interval
                {
                    return false;
                }
                self.last_telemetry_emitted.insert(worker_id.clone(), now);
                true
            }
            WorkerEvent::ModelDownload {
                worker_id,
                job_id,
                progress,
                finished,
                ..
            } => {
                let key = (worker_id.clone(), job_id.as_str().to_owned());
                if finished.is_some() {
                    // Always emit terminal states immediately and clear per-job throttle state.
                    self.last_download_emitted.remove(&key);
                    return true;
                }
                let Some(prog) = progress else {
                    return true;
                };
                if let Some(prev) = self.last_download_emitted.get(&key) {
                    let stage_changed = prog.stage != prev.stage;
                    let interval_elapsed = now.duration_since(prev.at) >= self.download_interval;
                    let percent_delta_met = prog.total_bytes > 0
                        && (prog
                            .downloaded_bytes
                            .saturating_sub(prev.downloaded_bytes)
                            .saturating_mul(100)
                            >= prog.total_bytes
                            || (prog.downloaded_bytes >= prog.total_bytes
                                && prev.downloaded_bytes < prev.total_bytes));
                    if !stage_changed && !interval_elapsed && !percent_delta_met {
                        return false;
                    }
                }
                self.last_download_emitted.insert(
                    key,
                    DownloadThrottleEntry {
                        at: now,
                        downloaded_bytes: prog.downloaded_bytes,
                        total_bytes: prog.total_bytes,
                        stage: prog.stage,
                    },
                );
                true
            }
        }
    }
}

fn event_worker_id(event: &WorkerEvent) -> &str {
    match event {
        WorkerEvent::WorkerState { worker_id, .. }
        | WorkerEvent::WorkerTelemetry { worker_id, .. }
        | WorkerEvent::ComponentJob { worker_id, .. }
        | WorkerEvent::ModelDownload { worker_id, .. }
        | WorkerEvent::WorkerModelsChanged { worker_id, .. }
        | WorkerEvent::WorkerTasksChanged { worker_id, .. } => worker_id,
    }
}

fn encode_worker_sse_event(event: WorkerEvent) -> Event {
    match event {
        WorkerEvent::WorkerState {
            worker_id,
            connection_state,
            admin_state,
            runtime_id,
            timestamp_ms,
        } => Event::default().event("worker_state").data(
            serde_json::json!({
                "worker_id": worker_id,
                "connection_state": connection_state,
                "admin_state": admin_state,
                "runtime_id": runtime_id,
                "timestamp_ms": timestamp_ms,
            })
            .to_string(),
        ),
        WorkerEvent::WorkerTelemetry {
            worker_id,
            telemetry,
            capability_slots,
            timestamp_ms,
        } => Event::default().event("worker_telemetry").data(
            serde_json::json!({
                "worker_id": worker_id,
                "telemetry": telemetry,
                "capability_slots": capability_slots,
                "timestamp_ms": timestamp_ms,
            })
            .to_string(),
        ),
        WorkerEvent::ComponentJob {
            worker_id,
            job_id,
            component_id,
            progress,
            finished,
            timestamp_ms,
        } => Event::default().event("component_job").data(
            serde_json::json!({
                "worker_id": worker_id,
                "job_id": job_id,
                "component_id": component_id,
                "progress": progress,
                "finished": finished,
                "timestamp_ms": timestamp_ms,
            })
            .to_string(),
        ),
        WorkerEvent::ModelDownload {
            worker_id,
            job_id,
            progress,
            finished,
            timestamp_ms,
        } => model_event(
            "model_download",
            serde_json::json!({
                "worker_id": worker_id,
                "job_id": job_id,
                "progress": progress,
                "finished": finished,
                "timestamp_ms": timestamp_ms,
            }),
        ),
        WorkerEvent::WorkerModelsChanged {
            worker_id,
            models,
            timestamp_ms,
        } => model_event(
            "worker_models_changed",
            serde_json::json!({
                "worker_id": worker_id,
                "models": models,
                "timestamp_ms": timestamp_ms,
            }),
        ),
        WorkerEvent::WorkerTasksChanged {
            worker_id,
            active_task_ids,
            timestamp_ms,
        } => Event::default().event("worker_tasks_changed").data(
            serde_json::json!({
                "worker_id": worker_id,
                "active_task_ids": active_task_ids,
                "timestamp_ms": timestamp_ms,
            })
            .to_string(),
        ),
    }
}

#[utoipa::path(get, path="/workers/events", operation_id="worker_events", summary="Stream live worker events (CLI: use --wait for the next event). No replay.",
params(("worker_id"=Option<String>,Query)),
responses((status=200, description="Stream live worker events (CLI: use --wait for the next event). No replay.", body=String, content_type="text/event-stream"),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or component not found",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
async fn worker_events_handler(
    access: Access,
    State(gw): State<Gateway>,
    Query(query): Query<WorkerEventsQuery>,
) -> Response {
    let filter_worker_id = query
        .worker_id
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    if let Err(error) =
        authorize_worker(&access, AdminAction::Read, filter_worker_id.as_deref()).await
    {
        return err(error);
    }
    let rx = gw.worker_connection_registry().subscribe_events();
    let shutdown = gw.shutdown_token();
    let throttle = WorkerEventThrottleState::default();

    let sse_stream = stream::unfold(
        (rx, shutdown, filter_worker_id, throttle),
        |(mut rx, shutdown, filter_worker_id, mut throttle)| async move {
            loop {
                if shutdown.is_cancelled() {
                    return None;
                }
                let recv = tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return None,
                    recv = rx.recv() => recv,
                };
                match recv {
                    Ok(event) => {
                        if let Some(target_id) = &filter_worker_id
                            && event_worker_id(&event) != target_id.as_str()
                        {
                            continue;
                        }
                        if !throttle.should_emit(&event, Instant::now()) {
                            continue;
                        }
                        let sse_event = encode_worker_sse_event(event);
                        return Some((
                            Ok::<Event, Infallible>(sse_event),
                            (rx, shutdown, filter_worker_id, throttle),
                        ));
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(
                            skipped,
                            "worker events SSE subscriber lagged; continuing stream"
                        );
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        return None;
                    }
                }
            }
        },
    );

    Sse::new(sse_stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use async_trait::async_trait;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use futures::StreamExt;
    use stravia_admin::{identity::AdminAuth, workers::CreateWorkerRequest};
    use stravia_core::Gateway;
    use stravia_core::config::GatewayConfig;
    use stravia_core::db::identity::RouteId;
    use stravia_core::db::models::{CreateTarget, PutRoute, RoutePurpose, TargetConfigMode};
    use stravia_core::error::ResourceBlocker;
    use stravia_worker::{
        ControlFrame, CreateWorkerModelDownloadJob, WorkerControlStream, WorkerDeleteGuard,
        WorkerEvent, WorkerRuntimeConnectionState,
    };
    use stravia_worker_contract::{
        AcceleratorBackend, CapabilitySlot, ComponentId, DeviceId, GpuDeviceSnapshot,
        HardwareSnapshot, Hello, InstalledComponentSnapshot, JobId, ModelCapabilityMetadata,
        ModelDownloadFinished, ModelDownloadOutcome, ModelDownloadProgress, ModelDownloadStage,
        ModelInstallState, ModelLicenseClass, ModelSourceKind, ModelSourceMetadata, NodeSnapshot,
        PlatformToWorkerMessage, ProtocolVersion, RuntimeId, RuntimeSnapshot, StorageSnapshot,
        WorkerAdminState, WorkerCapability, WorkerEngineId, WorkerModelId, WorkerModelSnapshot,
        WorkerToPlatformMessage,
    };
    use tower::ServiceExt;

    use super::*;
    use crate::AdminMode;
    use crate::admin_routes::{AdminHttpState, create_router};

    struct MockDeleteGuard {
        blockers: Vec<ResourceBlocker>,
    }

    #[async_trait]
    impl WorkerDeleteGuard for MockDeleteGuard {
        async fn check_delete(&self, _worker_id: &str) -> anyhow::Result<Vec<ResourceBlocker>> {
            Ok(self.blockers.clone())
        }
    }

    async fn http_fixture(
        dir: &std::path::Path,
        guard: Option<Arc<dyn WorkerDeleteGuard>>,
    ) -> anyhow::Result<(Gateway, axum::Router, String)> {
        stravia_core::test_support::enable_shared_test_cache();
        let mut builder = Gateway::builder(GatewayConfig {
            data_dir: dir.to_path_buf(),
            ..Default::default()
        });
        if let Some(g) = guard {
            builder = builder.worker_delete_guard(g);
        }
        router_fixture(builder.build().await?).await
    }

    async fn router_fixture(gateway: Gateway) -> anyhow::Result<(Gateway, axum::Router, String)> {
        let auth = AdminAuth::new(gateway.storage.clone());
        auth.ensure_native_admin().await?;
        let tokens = auth.login_native().await?;
        let app = create_router(
            gateway.clone(),
            AdminHttpState::single_admin(auth, AdminMode::Desktop),
            Arc::new(crate::CeCapabilityProvider),
            None,
            None,
            None,
        );
        Ok((gateway, app, tokens.access_token))
    }

    async fn send_json(
        app: &axum::Router,
        token: &str,
        method: &str,
        uri: &str,
        payload: Option<serde_json::Value>,
    ) -> anyhow::Result<(StatusCode, serde_json::Value)> {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"));
        let body = if let Some(val) = payload {
            req = req.header("content-type", "application/json");
            Body::from(serde_json::to_vec(&val)?)
        } else {
            Body::empty()
        };
        let resp = app.clone().oneshot(req.body(body)?).await?;
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await?;
        let json = if bytes.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&bytes)?
        };
        Ok((status, json))
    }

    async fn enroll_and_connect(
        gw: &Gateway,
        raw_enrollment_token: &str,
        runtime_id: &str,
    ) -> anyhow::Result<(
        WorkerControlStream,
        tokio::task::JoinHandle<anyhow::Result<()>>,
    )> {
        let enrolled = gw
            .worker_auth()
            .enroll_worker(raw_enrollment_token, None)
            .await?;
        let auth = gw
            .worker_auth()
            .authenticate_worker_bearer(enrolled.worker_credential.expose_secret())
            .await?;

        connect_legacy_worker(gw, auth, runtime_id, Vec::new()).await
    }

    async fn connect_legacy_worker(
        gw: &Gateway,
        auth: stravia_worker::AuthenticatedWorker,
        runtime_id: &str,
        active_download_jobs: Vec<stravia_worker_contract::ActiveDownloadJobSnapshot>,
    ) -> anyhow::Result<(
        WorkerControlStream,
        tokio::task::JoinHandle<anyhow::Result<()>>,
    )> {
        let (mut client_stream, server_stream) = WorkerControlStream::duplex(32);
        let registry = gw.worker_connection_registry().clone();
        let handle =
            tokio::spawn(async move { registry.serve_connection(auth, server_stream).await });

        let hello = WorkerToPlatformMessage::Hello(Box::new(Hello {
            runtime_id: RuntimeId::new(runtime_id),
            protocol_version: ProtocolVersion::new(1, 0),
            worker_software_version: "0.2.0-test".to_owned(),
            supported_features: vec![],
            snapshot: NodeSnapshot {
                hardware: HardwareSnapshot {
                    os: "linux".to_owned(),
                    arch: "x86_64".to_owned(),
                    hostname: Some("node-http".to_owned()),
                    cpu_model: "Ryzen".to_owned(),
                    cpu_cores: 8,
                    total_memory_bytes: 32 * 1024 * 1024 * 1024,
                    available_memory_bytes: 24 * 1024 * 1024 * 1024,
                    gpu_devices: vec![GpuDeviceSnapshot {
                        device_id: DeviceId::new("gpu-0"),
                        vendor: "NVIDIA".to_owned(),
                        name: "RTX 4080".to_owned(),
                        backend: AcceleratorBackend::Cuda,
                        total_vram_bytes: 16 * 1024 * 1024 * 1024,
                        free_vram_bytes: 12 * 1024 * 1024 * 1024,
                        driver_version: Some("550.1".to_owned()),
                        unified_memory: false,
                    }],
                    storage: StorageSnapshot {
                        runtime_root_total_bytes: 500_000_000_000,
                        runtime_root_available_bytes: 400_000_000_000,
                        state_dir_available_bytes: None,
                    },
                },
                runtime: RuntimeSnapshot {
                    worker_software_version: "0.2.0-test".to_owned(),
                    protocol_version: ProtocolVersion::new(1, 0),
                    supported_features: vec![],
                    installed_components: vec![InstalledComponentSnapshot {
                        component_id: ComponentId::new("engine-audio"),
                        version: "1.0.0".to_owned(),
                        variant: Some("cuda".to_owned()),
                        active: true,
                        disk_bytes: Some(40_000_000),
                    }],
                    installed_engines: vec![],
                },
                models: vec![WorkerModelSnapshot {
                    engine_id: WorkerEngineId::new("audio.cpp"),
                    model_id: WorkerModelId::new("kokoro-82m"),
                    install_state: ModelInstallState::Ready,
                    capabilities: ModelCapabilityMetadata::default(),
                    disk_bytes: 320_000_000,
                    shared_blob_bytes: Some(32_000_000),
                    source: Some(ModelSourceMetadata {
                        source_kind: ModelSourceKind::HuggingFace,
                        source_repo: Some("hexgrad/Kokoro-82M".to_owned()),
                        source_revision: Some("main".to_owned()),
                        license_id: Some("Apache-2.0".to_owned()),
                        license_class: Some(ModelLicenseClass::CommercialAllowed),
                        gated: false,
                        manifest_digest: None,
                    }),
                }],
                capability_slots: vec![CapabilitySlot {
                    capability: WorkerCapability::Tts,
                    engine_id: Some(WorkerEngineId::new("audio.cpp")),
                    total_slots: 2,
                    used_slots: 0,
                    available_slots: 2,
                    loaded_models: vec![WorkerModelId::new("kokoro-82m")],
                }],
                available_capabilities: vec![WorkerCapability::Tts],
            },
            active_task_ids: vec![],
            completed_unacked_task_ids: vec![],
            active_ext_sessions: vec![],
            active_download_jobs,
        }));

        client_stream
            .sink
            .send(ControlFrame::Text(serde_json::to_string(&hello)?))
            .await?;
        let ack = tokio::time::timeout(Duration::from_secs(3), client_stream.source.recv())
            .await??
            .expect("expected HelloAck");
        let ControlFrame::Text(ack_txt) = ack else {
            panic!("expected HelloAck text frame");
        };
        let msg: PlatformToWorkerMessage = serde_json::from_str(&ack_txt)?;
        let PlatformToWorkerMessage::HelloAck(ack) = msg else {
            anyhow::bail!("expected HelloAck");
        };
        let stravia_worker_contract::HelloAck::Accepted { reconcile, .. } = *ack else {
            anyhow::bail!("legacy worker was rejected");
        };
        assert!(reconcile.resume_download_job_ids.is_empty());

        Ok((client_stream, handle))
    }

    #[derive(Default)]
    struct SwitchHooks {
        reconnect: tokio::sync::Notify,
        resume: tokio::sync::Notify,
        fail_lease: bool,
        fail_extension: bool,
    }

    #[async_trait]
    impl stravia_worker::WorkerAdmissionPolicy for SwitchHooks {
        async fn evaluate_connect(
            &self,
            request: &stravia_worker::WorkerAdmissionRequest,
        ) -> Result<(), stravia_worker::WorkerAdmissionRejection> {
            stravia_worker::CeSingleWorkerAdmissionPolicy
                .evaluate_connect(request)
                .await?;
            if request.runtime_id.as_str() == "reconnecting" {
                self.reconnect.notify_one();
                self.resume.notified().await;
            }
            Ok(())
        }

        async fn reserve(
            &self,
            _: &stravia_worker::WorkerAdmissionRequest,
        ) -> Result<Option<u64>, stravia_worker::WorkerAdmissionRejection> {
            Ok(self.fail_lease.then_some(1))
        }

        async fn disconnect(
            &self,
            _: &stravia_worker::WorkerAdmissionRequest,
            _: u64,
        ) -> anyhow::Result<()> {
            anyhow::bail!("private lease failure")
        }
    }

    #[async_trait]
    impl stravia_worker::WorkerExtensionHandler for SwitchHooks {
        fn namespace(&self) -> &str {
            "ext.switch"
        }
        async fn handle_event(
            &self,
            _: &stravia_worker::WorkerExtensionContext,
            _: stravia_worker_contract::ExtEvent,
        ) -> anyhow::Result<()> {
            anyhow::bail!("unexpected event")
        }
        async fn handle_stream(
            &self,
            _: stravia_worker::WorkerExtensionStreamInfo,
            _: stravia_worker::WorkerStream,
        ) -> anyhow::Result<()> {
            anyhow::bail!("unexpected stream")
        }
        async fn on_worker_disconnected(
            &self,
            _: &str,
            _: Option<&RuntimeId>,
        ) -> anyhow::Result<()> {
            anyhow::ensure!(!self.fail_extension, "private extension failure");
            Ok(())
        }
    }

    async fn bound_worker(
        gw: &Gateway,
        name: &str,
    ) -> anyhow::Result<stravia_worker::AuthenticatedWorker> {
        let worker = gw
            .admin()
            .create_worker(CreateWorkerRequest {
                name: name.into(),
                ..Default::default()
            })
            .await?;
        let enrolled = gw
            .worker_auth()
            .enroll_worker(&worker.enrollment_token.token, None)
            .await?;
        gw.worker_auth()
            .authenticate_worker_bearer(enrolled.worker_credential.expose_secret())
            .await
            .map_err(Into::into)
    }

    #[tokio::test]
    async fn remote_switch_serializes_reconnect_competing_targets_and_reverse_switch()
    -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let hooks = Arc::new(SwitchHooks::default());
        let gw = Gateway::builder(GatewayConfig {
            data_dir: dir.path().into(),
            ..Default::default()
        })
        .storage(Arc::new(stravia_core::storage::MemoryStorage::new(
            vec![],
            vec![],
            vec![],
        )))
        .worker_admission_policy(hooks.clone())
        .build()
        .await?;
        let admin = gw.admin();
        let a = bound_worker(&gw, "A").await?;
        let b = bound_worker(&gw, "B").await?;
        let c = bound_worker(&gw, "C").await?;
        let (aid, bid, cid) = (&a.worker.id, &b.worker.id, &c.worker.id);
        admin.disable_worker(bid).await?;
        admin.disable_worker(cid).await?;
        let _first = connect_legacy_worker(&gw, a.clone(), "original", vec![]).await?;
        // 重连已读到旧 active，但尚未发布。内存后端没有数据库等待，原实现会直接完成切换。
        let reconnect = connect_legacy_worker(&gw, a.clone(), "reconnecting", vec![]);
        tokio::pin!(reconnect);
        tokio::select! {
            result = &mut reconnect => panic!("reconnect completed before admission gate: {}", result.is_ok()),
            () = hooks.reconnect.notified() => {}
        }
        let forward = admin.switch_remote_worker(aid, bid);
        tokio::pin!(forward);
        assert!(futures::poll!(&mut forward).is_pending());
        hooks.resume.notify_one();
        let (_replacement, switched, competing, reverse) = tokio::join!(
            reconnect,
            forward,
            admin.switch_remote_worker(aid, cid),
            admin.switch_remote_worker(bid, aid)
        );
        _replacement?;
        switched?;
        for result in [competing, reverse] {
            assert!(matches!(
                result.unwrap_err().downcast_ref::<WorkerAdminError>(),
                Some(WorkerAdminError::Conflict {
                    code: "worker_switch_stale",
                    ..
                })
            ));
        }
        assert_eq!(
            admin.get_worker(aid).await?.admin_state,
            WorkerAdminState::Disabled
        );
        assert_eq!(
            admin.get_worker(cid).await?.admin_state,
            WorkerAdminState::Disabled
        );
        assert!(
            gw.worker_connection_registry()
                .online_worker_ids()
                .await
                .is_empty()
        );
        // 已经完成第一阶段认证的旧凭据仍须在 Hello 时重新读取持久化状态。
        assert!(
            connect_legacy_worker(&gw, a.clone(), "late", vec![])
                .await
                .is_err()
        );
        let _second = connect_legacy_worker(&gw, b.clone(), "winner", vec![]).await?;
        admin.switch_remote_worker(bid, aid).await?;
        let _back = connect_legacy_worker(&gw, a.clone(), "back", vec![]).await?;
        assert_eq!(
            gw.worker_connection_registry().online_worker_ids().await,
            [aid.clone()]
        );
        Ok(())
    }

    async fn cleanup_failure_fixture(
        dir: &std::path::Path,
        fail_lease: bool,
    ) -> anyhow::Result<(Gateway, axum::Router, String)> {
        let hooks = Arc::new(SwitchHooks {
            fail_lease,
            fail_extension: !fail_lease,
            ..Default::default()
        });
        let gateway = Gateway::builder(GatewayConfig {
            data_dir: dir.into(),
            ..Default::default()
        })
        .worker_admission_policy(hooks.clone())
        .worker_extension_handler(hooks)
        .build()
        .await?;
        router_fixture(gateway).await
    }

    #[tokio::test]
    async fn http_delete_worker_cleanup_failure_keeps_record_and_reports_partial_disconnect()
    -> anyhow::Result<()> {
        for fail_lease in [true, false] {
            let dir = tempfile::tempdir()?;
            let (gw, app, token) = cleanup_failure_fixture(dir.path(), fail_lease).await?;
            let worker = bound_worker(&gw, "source").await?;
            let path = format!("/api/v1/workers/{}", worker.worker.id);
            let _peer = connect_legacy_worker(&gw, worker, "source", vec![]).await?;
            let (status, error) = send_json(&app, &token, "DELETE", &path, None).await?;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(error["code"], "worker_delete_disconnect_failed");
            assert_eq!(error["commit_state"], "partial");
            assert_eq!(error["retryable"], false);
            assert!(!error.to_string().contains("private"));
            assert!(!error.to_string().contains("internal worker control plane"));
            let (status, detail) = send_json(&app, &token, "GET", &path, None).await?;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(detail["data"]["admin_state"], "active");
            assert_eq!(detail["data"]["connection_state"], "offline");
            assert_eq!(detail["data"]["credentials"][0]["status"], "active");
        }
        Ok(())
    }

    #[tokio::test]
    async fn remote_switch_cleanup_failures_are_committed_and_not_retryable() -> anyhow::Result<()>
    {
        for fail_lease in [true, false] {
            let dir = tempfile::tempdir()?;
            let (gw, app, token) = cleanup_failure_fixture(dir.path(), fail_lease).await?;
            let a = bound_worker(&gw, "A").await?;
            let b = bound_worker(&gw, "B").await?;
            gw.admin().disable_worker(&b.worker.id).await?;
            let _peer = connect_legacy_worker(&gw, a.clone(), "source", vec![]).await?;
            let body = serde_json::json!({"current_worker_id": a.worker.id, "target_worker_id": b.worker.id});
            let (status, error) = send_json(
                &app,
                &token,
                "POST",
                "/api/v1/workers/actions/switch-remote",
                Some(body),
            )
            .await?;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(error["code"], "OPERATION_COMMITTED");
            assert_eq!(error["commit_state"], "committed");
            assert_eq!(error["retryable"], false);
            assert!(!error.to_string().contains("private"));
            let source = gw.admin().get_worker(&a.worker.id).await?;
            assert_eq!(source.admin_state, WorkerAdminState::Disabled);
            assert_eq!(
                source.connection_state,
                WorkerRuntimeConnectionState::Offline
            );
            assert_eq!(
                gw.admin().get_worker(&b.worker.id).await?.admin_state,
                WorkerAdminState::Active
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn remote_switch_cli_and_session_use_both_body_ids_without_collection_write()
    -> anyhow::Result<()> {
        struct Pair(String, String);
        #[async_trait]
        impl AdminAuthorizer for Pair {
            async fn authorize(
                &self,
                _: &AdminPrincipal,
                action: AdminAction,
                resource: &AdminResourceRef<'_>,
            ) -> Result<(), AuthorizationDenied> {
                if resource.kind != "worker"
                    || (action == AdminAction::Write
                        && resource.id.is_some_and(|id| id == self.0 || id == self.1))
                {
                    Ok(())
                } else {
                    Err(AuthorizationDenied::forbidden(
                        "forbidden",
                        "Pair access only",
                    ))
                }
            }
        }
        let dir = tempfile::tempdir()?;
        let (gw, _, native) = http_fixture(dir.path(), None).await?;
        let cli = crate::admin_routes::tests::desktop_cli_token(&gw, &native).await?;
        let a = bound_worker(&gw, "A").await?;
        let b = bound_worker(&gw, "B").await?;
        let (aid, bid) = (&a.worker.id, &b.worker.id);
        let mut state =
            AdminHttpState::single_admin(AdminAuth::new(gw.storage.clone()), AdminMode::Desktop);
        state.authorizer = Arc::new(Pair(aid.clone(), bid.clone()));
        let app = create_router(
            gw.clone(),
            state,
            Arc::new(crate::CeCapabilityProvider),
            None,
            None,
            None,
        );
        let path = "/api/v1/workers/actions/switch-remote";
        let (status, catalog) =
            send_json(&app, &cli, "GET", "/api/v1/cli/v2/catalog", None).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(
            catalog["commands"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["operation_id"] == "worker_switch_remote")
        );
        let _source = connect_legacy_worker(&gw, a.clone(), "A", vec![]).await?;
        let body = |source: &str, target: &str| {
            Some(serde_json::json!({"current_worker_id":source, "target_worker_id":target}))
        };
        for token in [&native, &cli] {
            for denied in [body(aid, "actions"), body("actions", bid)] {
                assert_eq!(
                    send_json(&app, token, "POST", path, denied).await?.0,
                    StatusCode::FORBIDDEN
                );
            }
        }
        for suffix in ["activate", "disable"] {
            let uri = format!("/api/v1/workers/actions/{suffix}");
            for token in [&native, &cli] {
                assert_eq!(
                    send_json(&app, token, "POST", &uri, None).await?.0,
                    StatusCode::FORBIDDEN
                );
            }
        }
        assert_eq!(
            send_json(&app, &cli, "POST", path, body(aid, bid)).await?.0,
            StatusCode::NO_CONTENT
        );
        let _target = connect_legacy_worker(&gw, b.clone(), "B", vec![]).await?;
        assert_eq!(
            send_json(&app, &native, "POST", path, body(bid, aid))
                .await?
                .0,
            StatusCode::NO_CONTENT
        );
        Ok(())
    }

    #[tokio::test]
    async fn remote_switch_checks_both_workers_before_disabling_and_accepts_cli_oauth()
    -> anyhow::Result<()> {
        use serde_json::json;
        let dir = tempfile::tempdir()?;
        let (gw, app, native) = http_fixture(dir.path(), None).await?;
        let cli = crate::admin_routes::tests::desktop_cli_token(&gw, &native).await?;
        let create = |name: &str| CreateWorkerRequest {
            name: name.into(),
            ..Default::default()
        };
        let current = gw.admin().create_worker(create("current")).await?;
        let (_stream, _session) =
            enroll_and_connect(&gw, &current.enrollment_token.token, "rt-current").await?;
        let target = gw.admin().create_worker(create("target")).await?;
        let path = "/api/v1/workers/actions/switch-remote";
        let body =
            json!({"current_worker_id":current.worker.id, "target_worker_id":target.worker.id});
        let mut extra = body.clone();
        extra["force"] = json!(true);
        assert_eq!(
            send_json(&app, &native, "POST", path, Some(extra)).await?.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let (status, error) = send_json(&app, &native, "POST", path, Some(body.clone())).await?;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error["code"], "worker_switch_not_ready");
        assert_eq!(error["commit_state"], "none");
        let source = gw.admin().get_worker(&current.worker.id).await?;
        assert_eq!(source.admin_state, WorkerAdminState::Active);
        assert_eq!(
            source.connection_state,
            WorkerRuntimeConnectionState::Online
        );
        gw.worker_auth()
            .enroll_worker(&target.enrollment_token.token, None)
            .await?;
        gw.admin().disable_worker(&target.worker.id).await?;
        let (status, response) = send_json(&app, &cli, "POST", path, Some(body.clone())).await?;
        assert_eq!(status, StatusCode::NO_CONTENT, "{response}");
        assert!(response.is_null());
        let source = gw.admin().get_worker(&current.worker.id).await?;
        assert_eq!(source.admin_state, WorkerAdminState::Disabled);
        assert_eq!(
            source.connection_state,
            WorkerRuntimeConnectionState::Offline
        );
        assert_eq!(
            gw.admin().get_worker(&target.worker.id).await?.admin_state,
            WorkerAdminState::Active
        );
        let (status, error) = send_json(&app, &cli, "POST", path, Some(body)).await?;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error["code"], "worker_switch_stale");
        Ok(())
    }

    #[tokio::test]
    async fn remote_switch_rejects_project_scope_and_partial_worker_permissions() {
        struct AllowOnly(&'static str);
        #[async_trait]
        impl AdminAuthorizer for AllowOnly {
            async fn authorize(
                &self,
                _: &AdminPrincipal,
                action: AdminAction,
                resource: &AdminResourceRef<'_>,
            ) -> Result<(), AuthorizationDenied> {
                if resource.kind == "worker"
                    && action == AdminAction::Write
                    && resource.id == Some(self.0)
                {
                    Ok(())
                } else {
                    Err(AuthorizationDenied::forbidden(
                        "forbidden",
                        "Permission denied",
                    ))
                }
            }
        }
        let mut user =
            AdminPrincipal::from_single_admin_session(stravia_admin::identity::AdminSession {
                session_id: "test".into(),
                username: None,
                role: "admin".into(),
            });
        let request = SwitchRemoteWorker {
            current_worker_id: "current".into(),
            target_worker_id: "target".into(),
        };
        for id in ["current", "target"] {
            let access: Access = (Extension(user.clone()), Extension(Arc::new(AllowOnly(id))));
            assert!(authorize_switch(&access, &request).await.is_err());
        }
        user.project_scopes = Some(vec!["default".into()]);
        let access: Access = (
            Extension(user),
            Extension(Arc::new(stravia_admin::identity::SingleAdminAuthorizer)),
        );
        assert!(authorize_switch(&access, &request).await.is_err());
    }

    #[tokio::test]
    async fn worker_proxy_never_echoes_credentials_and_supports_preserve_replace_clear()
    -> anyhow::Result<()> {
        use serde_json::json;
        let dir = tempfile::tempdir()?;
        let (gw, app, token) = http_fixture(dir.path(), None).await?;
        let proxy = |label: &str| json!({"mode":"explicit","url":format!("https://test:{label}@example.invalid/?private={label}")});
        let (status, created) = send_json(
            &app,
            &token,
            "POST",
            "/api/v1/workers",
            Some(json!({"name":"proxy","node_policy":{"proxy_override":proxy("fixture-a")}})),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED);
        assert!(!created.to_string().contains("fixture-a"));
        let id = created["data"]["worker"]["id"].as_str().unwrap();
        let path = format!("/api/v1/workers/{id}");
        for (method, suffix, body, expected) in [
            ("GET", "", None, "fixture-a"),
            (
                "PATCH",
                "",
                Some(json!({"node_policy":{"keep_warm":true}})),
                "fixture-a",
            ),
            (
                "PATCH",
                "",
                Some(json!({"node_policy":{"keep_warm":true,"proxy_override":proxy("fixture-b")}})),
                "fixture-b",
            ),
            ("POST", "/activate", None, "fixture-b"),
        ] {
            let (status, res) =
                send_json(&app, &token, method, &format!("{path}{suffix}"), body).await?;
            assert_eq!(status, StatusCode::OK);
            assert!(!res.to_string().contains("fixture-"));
            for policy in [
                &res["data"]["node_policy"],
                &res["data"]["entitlement_summary"]["node_policy"],
            ] {
                assert_eq!(policy["proxy_override"]["url"], "[REDACTED]");
            }
            let stored = gw.storage.workers().get_worker(id).await?.unwrap();
            assert!(
                matches!(stored.node_policy.proxy_override,Some(stravia_worker_contract::OutboundProxyPolicy::Explicit{url,..}) if url.expose_secret().contains(expected))
            );
        }
        for mode in ["none", "system", "explicit"] {
            let (status,_)=send_json(&app,&token,"PATCH",&path,Some(json!({"node_policy":{"proxy_override":{"mode":mode,"url":"ignored","extra":true}}}))).await?;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        }
        let (status, cleared) = send_json(
            &app,
            &token,
            "PATCH",
            &path,
            Some(json!({"clear_proxy_override":true})),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert!(
            cleared["data"]["node_policy"]
                .get("proxy_override")
                .is_none()
        );
        assert_eq!(cleared["data"]["node_policy"]["keep_warm"], true);
        Ok(())
    }

    #[tokio::test]
    async fn worker_delete_second_guard_failure_is_partial() -> anyhow::Result<()> {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct LateGuard(AtomicBool);
        #[async_trait]
        impl WorkerDeleteGuard for LateGuard {
            async fn check_delete(&self, _: &str) -> anyhow::Result<Vec<ResourceBlocker>> {
                if self.0.swap(true, Ordering::SeqCst) {
                    anyhow::bail!("private guard diagnostic");
                }
                Ok(vec![])
            }
        }
        let dir = tempfile::tempdir()?;
        let (gw, app, token) = http_fixture(
            dir.path(),
            Some(Arc::new(LateGuard(AtomicBool::new(false)))),
        )
        .await?;
        let source = bound_worker(&gw, "source").await?;
        let path = format!("/api/v1/workers/{}", source.worker.id);
        let _peer = connect_legacy_worker(&gw, source, "source", vec![]).await?;
        let (status, error) = send_json(&app, &token, "DELETE", &path, None).await?;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(error["commit_state"], "partial");
        assert_eq!(error["retryable"], false);
        assert!(!error.to_string().contains("private"));
        let (_, detail) = send_json(&app, &token, "GET", &path, None).await?;
        assert_eq!(detail["data"]["connection_state"], "offline");
        Ok(())
    }

    #[tokio::test]
    async fn worker_storage_failure_preserves_cause_and_hides_diagnostics() -> anyhow::Result<()> {
        let error = anyhow::Error::new(stravia_worker::WorkerDispatchError::storage(
            std::io::Error::other("private storage diagnostic").into(),
        ));
        assert!(stravia_admin::is_storage_error(&error));
        let response = worker_err(error);
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = to_bytes(response.into_body(), 4096).await?;
        assert!(!String::from_utf8_lossy(&bytes).contains("private"));
        Ok(())
    }

    #[tokio::test]
    async fn worker_actions_id_and_strict_requests_work_with_oauth() -> anyhow::Result<()> {
        use serde_json::json;
        let dir = tempfile::tempdir()?;
        let (gw, app, native) = http_fixture(dir.path(), None).await?;
        let cli = crate::admin_routes::tests::desktop_cli_token(&gw, &native).await?;
        for token in [&native, &cli] {
            for method in ["GET", "PATCH", "DELETE"] {
                let (status, body) = send_json(
                    &app,
                    token,
                    method,
                    "/api/v1/workers/actions",
                    (method == "PATCH").then(|| json!({"name":"changed"})),
                )
                .await?;
                assert_eq!(status, StatusCode::NOT_FOUND);
                assert_eq!(body["code"], "worker_not_found");
            }
            for input in [
                json!({"name":"bad","extra":true}),
                json!({"name":"bad","node_policy":{"extra":true}}),
            ] {
                assert_eq!(
                    send_json(&app, token, "POST", "/api/v1/workers", Some(input))
                        .await?
                        .0,
                    StatusCode::UNPROCESSABLE_ENTITY
                );
            }
            let (status, list) = send_json(&app, token, "GET", "/api/v1/workers", None).await?;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(list["data"], json!({"items":[],"total":0}));
        }
        Ok(())
    }

    #[tokio::test]
    async fn http_full_worker_lifecycle_and_ce_quota_conflict() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (gw, app, token) = http_fixture(dir.path(), None).await?;

        // 1. Pre-register worker 1
        let (status, created1) = send_json(
            &app,
            &token,
            "POST",
            "/api/v1/workers",
            Some(serde_json::json!({
                "name": "worker-alpha",
                "notes": "primary gpu",
                "tags": ["gpu", "tts"]
            })),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED);
        let worker1_id = created1["data"]["worker"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let raw_token = created1["data"]["enrollment_token"]["token"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(raw_token.starts_with("swe_"));
        assert_eq!(created1["data"]["worker"]["admin_state"], "pending");

        // Enrollment token listing MUST NEVER leak plaintext token
        let (status, tokens_resp) = send_json(
            &app,
            &token,
            "GET",
            &format!("/api/v1/workers/{worker1_id}/enrollment-tokens"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert!(!tokens_resp.to_string().contains(&raw_token));
        assert_eq!(tokens_resp["data"]["items"].as_array().unwrap().len(), 1);
        assert_eq!(tokens_resp["data"]["items"][0]["status"], "active");

        // 2. Enroll & connect WS
        let (_stream1, _h1) = enroll_and_connect(&gw, &raw_token, "rt-alpha").await?;

        // 3. GET /api/v1/workers merged view & GET /api/v1/workers/{id} detail
        let (status, list_resp) = send_json(&app, &token, "GET", "/api/v1/workers", None).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list_resp["data"]["items"].as_array().unwrap().len(), 1);
        assert_eq!(list_resp["data"]["items"][0]["connection_state"], "online");
        assert_eq!(list_resp["data"]["items"][0]["installed_model_count"], 1);
        assert_eq!(
            list_resp["data"]["items"][0]["gpu_summary"]["primary_name"],
            "RTX 4080"
        );

        let (status, detail_resp) = send_json(
            &app,
            &token,
            "GET",
            &format!("/api/v1/workers/{worker1_id}"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(detail_resp["data"]["connection_state"], "online");
        assert!(
            detail_resp["data"]["credentials"][0]
                .get("secret_hash")
                .is_none()
        );

        // 4. CE quota conflict on activate of worker 2
        let (status, created2) = send_json(
            &app,
            &token,
            "POST",
            "/api/v1/workers",
            Some(serde_json::json!({ "name": "worker-beta" })),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(
            created2["data"]["quota_warning"]["active_online_worker"]["id"],
            worker1_id
        );
        let worker2_id = created2["data"]["worker"]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        let (status, conflict_resp) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{worker2_id}/activate"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(conflict_resp["code"], "worker_quota_exceeded");
        assert_eq!(
            conflict_resp["params"]["current_online_worker"]["id"],
            worker1_id
        );
        assert_eq!(conflict_resp["params"]["max_online_workers"], 1);

        // 5. Rotate credentials -> Drain -> Activate -> Disable -> Revoke
        let (status, rot_resp) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{worker1_id}/credentials/rotate"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(rot_resp["data"]["credential"]["status"], "active");
        assert!(rot_resp["data"]["credential"].get("secret_hash").is_none());

        let (status, drain_resp) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{worker1_id}/drain"),
            Some(serde_json::json!({ "reason": "upgrade" })),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(drain_resp["data"]["admin_state"], "draining");

        let (status, act_resp) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{worker1_id}/activate"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(act_resp["data"]["admin_state"], "active");

        let (status, dis_resp) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{worker1_id}/disable"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(dis_resp["data"]["admin_state"], "disabled");
        assert_eq!(dis_resp["data"]["connection_state"], "offline");

        let (status, rev_resp) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{worker1_id}/revoke"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(rev_resp["data"]["admin_state"], "revoked");
        assert!(
            rev_resp["data"]["credentials"]
                .as_array()
                .unwrap()
                .iter()
                .all(|c| c["status"] == "revoked")
        );

        Ok(())
    }

    #[tokio::test]
    async fn http_delete_worker_returns_409_merged_blockers_then_204() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let guard = Arc::new(MockDeleteGuard {
            blockers: vec![ResourceBlocker {
                kind: "extension_profile".to_owned(),
                id: "prof-99".to_owned(),
                label: "named-profile".to_owned(),
                detail: Some("Pinned to worker".to_owned()),
            }],
        });
        let (gw, app, token) = http_fixture(dir.path(), Some(guard)).await?;

        let (status, created) = send_json(
            &app,
            &token,
            "POST",
            "/api/v1/workers",
            Some(serde_json::json!({ "name": "guarded-worker" })),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED);
        let worker_id = created["data"]["worker"]["id"].as_str().unwrap().to_owned();

        let (_, other_created) = send_json(
            &app,
            &token,
            "POST",
            "/api/v1/workers",
            Some(serde_json::json!({ "name": "backup-worker" })),
        )
        .await?;
        let other_worker_id = other_created["data"]["worker"]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        // Bind a DISABLED worker target to this worker (alongside an enabled target on backup-worker)
        gw.storage
            .routes()
            .put(PutRoute {
                id: None,
                model_id: RouteId::from("tts-route"),
                display_name: None,
                purpose: Some(RoutePurpose::AudioSpeech),
                default_thinking_level: None,
                billing: None,
                selection_strategy: "traffic_equalization".to_owned(),
                is_enabled: true,
                targets: Some(vec![
                    CreateTarget {
                        provider_id: String::new(),
                        worker_id: Some(other_worker_id),
                        worker_engine_id: Some("audio.cpp".to_owned()),
                        model: "kokoro-82m".to_owned(),
                        enabled: true,
                        priority: Some(2),
                        first_token_timeout_ms: Some(30_000),
                        target_retry_budget: Some(0),
                        target_cooldown_ms: Some(0),
                        max_queue_wait_ms: None,
                        config_mode: Some(TargetConfigMode::Shared),
                        thinking_level_map: vec![],
                    },
                    CreateTarget {
                        provider_id: String::new(),
                        worker_id: Some(worker_id.clone()),
                        worker_engine_id: Some("audio.cpp".to_owned()),
                        model: "kokoro-82m".to_owned(),
                        enabled: false,
                        priority: Some(1),
                        first_token_timeout_ms: Some(30_000),
                        target_retry_budget: Some(0),
                        target_cooldown_ms: Some(0),
                        max_queue_wait_ms: None,
                        config_mode: Some(TargetConfigMode::Shared),
                        thinking_level_map: vec![],
                    },
                ]),
            })
            .await?;

        let (status, conflict) = send_json(
            &app,
            &token,
            "DELETE",
            &format!("/api/v1/workers/{worker_id}"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(conflict["code"], "resource_in_use");
        let blockers = conflict["blockers"].as_array().unwrap();
        assert_eq!(blockers.len(), 2);
        assert!(blockers.iter().any(|b| b["kind"] == "route"));
        assert!(
            blockers
                .iter()
                .any(|b| b["kind"] == "extension_profile" && b["id"] == "prof-99")
        );

        // Now test deletion on a clean gateway without blockers -> 204
        let dir2 = tempfile::tempdir()?;
        let (_gw2, app2, token2) = http_fixture(dir2.path(), None).await?;
        let (_, created2) = send_json(
            &app2,
            &token2,
            "POST",
            "/api/v1/workers",
            Some(serde_json::json!({ "name": "clean-worker" })),
        )
        .await?;
        let wid2 = created2["data"]["worker"]["id"].as_str().unwrap();
        let (status, _) = send_json(
            &app2,
            &token2,
            "DELETE",
            &format!("/api/v1/workers/{wid2}"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::NO_CONTENT);

        Ok(())
    }

    #[tokio::test]
    async fn worker_component_permission_matches_concrete_route_and_read_preflight()
    -> anyhow::Result<()> {
        struct Policy(String);
        #[async_trait]
        impl AdminAuthorizer for Policy {
            async fn authorize(
                &self,
                _: &AdminPrincipal,
                action: AdminAction,
                r: &AdminResourceRef<'_>,
            ) -> Result<(), AuthorizationDenied> {
                let allowed = match r.kind {
                    "worker" => action == AdminAction::Read && r.id == Some(self.0.as_str()),
                    "http_route" if r.id.is_some_and(|p| p.contains("/components/")) => {
                        action == AdminAction::Read
                            && r.id
                                == Some(
                                    format!(
                                        "/workers/{}/components/engine-audio/preflight",
                                        self.0
                                    )
                                    .as_str(),
                                )
                    }
                    _ => true,
                };
                if allowed {
                    Ok(())
                } else {
                    Err(AuthorizationDenied::forbidden("forbidden", "Read only"))
                }
            }
        }
        let dir = tempfile::tempdir()?;
        let (gw, _, native) = http_fixture(dir.path(), None).await?;
        let cli = crate::admin_routes::tests::desktop_cli_token(&gw, &native).await?;
        let id = bound_worker(&gw, "reader").await?.worker.id;
        let mut state =
            AdminHttpState::single_admin(AdminAuth::new(gw.storage.clone()), AdminMode::Desktop);
        state.authorizer = Arc::new(Policy(id.clone()));
        let app = create_router(
            gw,
            state,
            Arc::new(crate::CeCapabilityProvider),
            None,
            None,
            None,
        );
        let (_, catalog) = send_json(&app, &cli, "GET", "/api/v1/cli/v2/catalog", None).await?;
        let visible = |op: &str| {
            catalog["commands"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["operation_id"] == op)
        };
        assert!(visible("worker_component_preflight") && visible("worker_events"));
        assert!(visible("worker_model_probe_local") && visible("worker_model_card"));
        assert!(!visible("worker_download_enqueue") && !visible("worker_storage_gc"));
        for token in [&native, &cli] {
            let (status, error) = send_json(
                &app,
                token,
                "POST",
                &format!("/api/v1/workers/{id}/models/probe-local"),
                Some(serde_json::json!({"path":"/mnt","engine_id":"audio.cpp"})),
            )
            .await?;
            assert_eq!(status, StatusCode::CONFLICT, "{error}");
            assert_eq!(error["commit_state"], "none");
            for path in [
                format!("/api/v1/workers/{id}/storage/gc"),
                "/api/v1/workers/other/models/probe-local".into(),
            ] {
                let body = if path.ends_with("/gc") {
                    serde_json::json!({})
                } else {
                    serde_json::json!({"path":"/mnt","engine_id":"audio.cpp"})
                };
                let (status, _) = send_json(&app, token, "POST", &path, Some(body)).await?;
                assert_eq!(status, StatusCode::FORBIDDEN);
            }
        }
        assert!(!visible("worker_component_install") && !visible("worker_hub_credentials_get"));
        for token in [&native, &cli] {
            let base = format!("/api/v1/workers/{id}/components");
            let (status, error) = send_json(
                &app,
                token,
                "POST",
                &format!("{base}/engine-audio/preflight"),
                None,
            )
            .await?;
            assert_eq!(status, StatusCode::CONFLICT, "{error}");
            assert_eq!(error["code"], "worker_offline");
            for (method, path) in [
                ("POST", format!("{base}/engine-llama/preflight")),
                ("POST", format!("{base}/engine-audio/install")),
                ("GET", "/api/v1/workers/events".into()),
                ("GET", "/api/v1/workers/events?worker_id=other".into()),
                ("GET", "/api/v1/workers/other/components".into()),
                ("GET", "/api/v1/workers/hub-credentials".into()),
                (
                    "DELETE",
                    "/api/v1/workers/hub-credentials/huggingface".into(),
                ),
            ] {
                assert_eq!(
                    send_json(&app, token, method, &path, None).await?.0,
                    StatusCode::FORBIDDEN,
                    "{path}"
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn oauth_worker_hub_preserves_clears_and_rejects_unknown_fields() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (gw, app, native) = http_fixture(dir.path(), None).await?;
        let cli = crate::admin_routes::tests::desktop_cli_token(&gw, &native).await?;
        let path = "/api/v1/workers/hub-credentials";
        for (input, expected) in [
            (
                serde_json::json!({"hub":"huggingface","token":"fixture-value"}),
                true,
            ),
            (serde_json::json!({"hub":"huggingface"}), true),
            (serde_json::json!({"hub":"huggingface","token":null}), false),
        ] {
            let (status, body) = send_json(&app, &cli, "PUT", path, Some(input)).await?;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["data"]["configured"], expected);
            assert!(!body.to_string().contains("fixture-value"));
            assert_eq!(
                stravia_worker::get_hub_credential_secret(
                    gw.storage.settings(),
                    stravia_worker_contract::HubKind::HuggingFace
                )
                .await?
                .is_some(),
                expected
            );
        }
        for (method, path, body) in [
            (
                "PUT",
                path,
                serde_json::json!({"hub":"huggingface","token":"fixture-value","extra":1}),
            ),
            (
                "PUT",
                "/api/v1/workers/download-settings",
                serde_json::json!({"extra":1}),
            ),
            (
                "POST",
                "/api/v1/workers/x/components/engine-audio/install",
                serde_json::json!({"source":{"kind":"local_offline_path","path":"x","extra":1}}),
            ),
            (
                "DELETE",
                "/api/v1/workers/x/components/engine-audio?force=true",
                serde_json::json!({"force":false}),
            ),
        ] {
            let (status, body) = send_json(&app, &cli, method, path, Some(body)).await?;
            assert!(
                matches!(
                    status,
                    StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
                ),
                "{path}: {status}"
            );
            assert!(!body.to_string().contains("fixture-value"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn http_hub_credentials_models_and_tasks_pagination() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (gw, app, token) = http_fixture(dir.path(), None).await?;

        // Hub credentials write-only redaction
        let (status, put_resp) = send_json(
            &app,
            &token,
            "PUT",
            "/api/v1/workers/hub-credentials",
            Some(serde_json::json!({
                "hub": "huggingface",
                "token": "hf_secret_never_leak_999"
            })),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(put_resp["data"]["configured"], true);
        assert!(!put_resp.to_string().contains("hf_secret_never_leak_999"));

        let (status, get_resp) =
            send_json(&app, &token, "GET", "/api/v1/workers/hub-credentials", None).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(get_resp["data"]["huggingface"]["configured"], true);
        assert!(!get_resp.to_string().contains("hf_secret_never_leak_999"));

        let (status, _) = send_json(
            &app,
            &token,
            "DELETE",
            "/api/v1/workers/hub-credentials/huggingface",
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (_, after_del) =
            send_json(&app, &token, "GET", "/api/v1/workers/hub-credentials", None).await?;
        assert_eq!(after_del["data"]["huggingface"]["configured"], false);

        // Models + route_count + loaded/idle & Tasks pagination
        let (_, created) = send_json(
            &app,
            &token,
            "POST",
            "/api/v1/workers",
            Some(serde_json::json!({ "name": "models-worker" })),
        )
        .await?;
        let wid = created["data"]["worker"]["id"].as_str().unwrap().to_owned();
        let raw_tok = created["data"]["enrollment_token"]["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let (_stream, _h) = enroll_and_connect(&gw, &raw_tok, "rt-models").await?;

        gw.storage
            .routes()
            .put(PutRoute {
                id: None,
                model_id: RouteId::from("tts-kokoro"),
                display_name: None,
                purpose: Some(RoutePurpose::AudioSpeech),
                default_thinking_level: None,
                billing: None,
                selection_strategy: "traffic_equalization".to_owned(),
                is_enabled: true,
                targets: Some(vec![CreateTarget {
                    provider_id: String::new(),
                    worker_id: Some(wid.clone()),
                    worker_engine_id: Some("audio.cpp".to_owned()),
                    model: "kokoro-82m".to_owned(),
                    enabled: true,
                    priority: Some(1),
                    first_token_timeout_ms: Some(30_000),
                    target_retry_budget: Some(0),
                    target_cooldown_ms: Some(0),
                    max_queue_wait_ms: None,
                    config_mode: Some(TargetConfigMode::Shared),
                    thinking_level_map: vec![],
                }]),
            })
            .await?;

        let (status, models_resp) = send_json(
            &app,
            &token,
            "GET",
            &format!("/api/v1/workers/{wid}/models"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(models_resp["data"][0]["model_id"], "kokoro-82m");
        assert_eq!(models_resp["data"][0]["vram_state"], "loaded");
        assert_eq!(models_resp["data"][0]["route_count"], 1);

        // Seed 3 download jobs and paginate with limit=2
        for idx in 0..3 {
            gw.storage
                .workers()
                .create_download_job(
                    CreateWorkerModelDownloadJob {
                        worker_id: wid.clone(),
                        engine_id: "audio.cpp".to_owned(),
                        worker_model_id: format!("m-{idx}"),
                        request_spec_json: serde_json::json!({ "repo": format!("org/m-{idx}") }),
                        total_bytes: 1000,
                        selected_mirror: None,
                    },
                    20_000 + idx,
                )
                .await?;
        }
        let (status, page1) = send_json(
            &app,
            &token,
            "GET",
            &format!("/api/v1/workers/{wid}/tasks?limit=2"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page1["data"]["items"].as_array().unwrap().len(), 2);
        assert_eq!(page1["data"]["has_more"], true);
        assert_eq!(page1["data"]["total"], 3);
        let cursor = page1["data"]["next_cursor"].as_str().unwrap();

        let (status, page2) = send_json(
            &app,
            &token,
            "GET",
            &format!("/api/v1/workers/{wid}/tasks?limit=2&cursor={cursor}"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page2["data"]["total"], 3);
        assert_eq!(page2["data"]["items"].as_array().unwrap().len(), 1);
        assert_eq!(page2["data"]["has_more"], false);

        Ok(())
    }
    #[cfg(feature = "test-harness")]
    #[tokio::test]
    async fn updater_fallback_does_not_log_the_request_url() -> anyhow::Result<()> {
        use stravia_worker::WorkerEngineUpstreamSource;
        use tracing::instrument::WithSubscriber;
        let log = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let sink = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(move || LogWriter(sink.clone()))
            .finish();
        struct LogWriter(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for LogWriter {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let base = "http://127.0.0.1:0";
        let client = reqwest::Client::builder().no_proxy().build()?;
        let source =
            stravia_worker::GitHubAudioCppSource::with_base_urls(client, base, base, base, base)
                .with_updater_url(format!("{base}/private-diagnostic"));
        assert!(
            source
                .fetch_engine_specs("audio.cpp", "test", None)
                .with_subscriber(subscriber)
                .await
                .is_err()
        );
        let captured = String::from_utf8(log.lock().unwrap().clone())?;
        assert!(captured.contains("worker catalog unavailable"));
        assert!(!captured.contains("private-diagnostic"));
        Ok(())
    }

    #[tokio::test]
    async fn model_data_and_sse_hide_credentials_and_worker_diagnostics() -> anyhow::Result<()> {
        let payload = model_data(serde_json::json!({
            "model_id":"org/public-model", "extra": {"hf_api_key":"private"},
            "urls":["https://user:private@repo.invalid/x", "https://repo.invalid/x?key=private", "https://repo.invalid/x#private", "/worker/v1/transfers/private", "/worker/v1/streams/private", format!("hf_{}", "private".repeat(5)),
                "[https://private@repo.invalid/] <https://private@repo.invalid/> 'https://private@repo.invalid/'",
                r#"<a href="https://name:p(r)ivateprivate@repo.invalid/x?private#private">docs</a>"#],
            "name":"hf_hub_download", "id":"org/repo@main"
        })).0;
        assert_eq!(payload["data"]["model_id"], "org/public-model");
        assert_eq!(payload["data"]["name"], "hf_hub_download");
        assert_eq!(payload["data"]["id"], "org/repo@main");
        assert!(!payload.to_string().contains("private"));
        let mut error = stravia_worker_contract::TaskError::new(
            stravia_worker_contract::TaskErrorCode::ExecutionFailed,
            "private diagnostic",
        );
        error.details = Some(serde_json::json!({"raw":"private"}));
        let event = encode_worker_sse_event(WorkerEvent::ModelDownload {
            worker_id: "worker".into(),
            job_id: JobId::new("job"),
            progress: None,
            timestamp_ms: 1,
            finished: Some(ModelDownloadFinished {
                job_id: JobId::new("job"),
                outcome: ModelDownloadOutcome::Failed {
                    error,
                    staging_retained: true,
                },
            }),
        });
        let body = Sse::new(stream::iter([Ok::<_, Infallible>(event)]))
            .into_response()
            .into_body();
        let data = String::from_utf8(to_bytes(body, 4096).await?.to_vec())?;
        assert!(data.contains("execution_failed") && data.contains("Worker operation failed."));
        assert!(!data.contains("private"));
        Ok(())
    }

    #[test]
    fn sse_throttle_rules_for_telemetry_and_model_download() {
        let mut state = WorkerEventThrottleState::default();
        let t0 = Instant::now();

        // Telemetry: first passes, <2s dropped, >=2s passes, other worker passes independently
        let tel_a = WorkerEvent::WorkerTelemetry {
            worker_id: "w1".to_owned(),
            telemetry: None,
            capability_slots: vec![],
            timestamp_ms: 1,
        };
        let tel_b = WorkerEvent::WorkerTelemetry {
            worker_id: "w2".to_owned(),
            telemetry: None,
            capability_slots: vec![],
            timestamp_ms: 1,
        };
        assert!(state.should_emit(&tel_a, t0));
        assert!(!state.should_emit(&tel_a, t0 + Duration::from_millis(1500)));
        assert!(state.should_emit(&tel_b, t0 + Duration::from_millis(100)));
        assert!(state.should_emit(&tel_a, t0 + Duration::from_secs(2)));

        // Model download: 500ms OR >=1% delta; terminal always passes immediately
        let dl_event =
            |downloaded: u64, total: u64, stage: ModelDownloadStage| WorkerEvent::ModelDownload {
                worker_id: "w1".to_owned(),
                job_id: JobId::new("job-1"),
                progress: Some(ModelDownloadProgress {
                    job_id: JobId::new("job-1"),
                    stage,
                    downloaded_bytes: downloaded,
                    total_bytes: total,
                    bytes_per_sec: None,
                    selected_mirror: None,
                    completed_files: None,
                    total_files: None,
                    current_file: None,
                }),
                finished: None,
                timestamp_ms: 10,
            };
        // First progress passes
        assert!(state.should_emit(&dl_event(0, 1000, ModelDownloadStage::Downloading), t0));
        // +0.5% after 100ms -> throttled
        assert!(!state.should_emit(
            &dl_event(5, 1000, ModelDownloadStage::Downloading),
            t0 + Duration::from_millis(100)
        ));
        // +1% after 150ms -> passes immediately!
        assert!(state.should_emit(
            &dl_event(10, 1000, ModelDownloadStage::Downloading),
            t0 + Duration::from_millis(150)
        ));
        // +0% after 500ms -> passes!
        assert!(state.should_emit(
            &dl_event(10, 1000, ModelDownloadStage::Downloading),
            t0 + Duration::from_millis(650)
        ));
        // Terminal event after 10ms -> ALWAYS passes immediately!
        let terminal = WorkerEvent::ModelDownload {
            worker_id: "w1".to_owned(),
            job_id: JobId::new("job-1"),
            progress: None,
            finished: Some(ModelDownloadFinished {
                job_id: JobId::new("job-1"),
                outcome: ModelDownloadOutcome::Cancelled,
            }),
            timestamp_ms: 20,
        };
        assert!(state.should_emit(&terminal, t0 + Duration::from_millis(660)));

        // Non-throttled events always pass immediately
        let state_ev = WorkerEvent::WorkerState {
            worker_id: "w1".to_owned(),
            connection_state: WorkerRuntimeConnectionState::Online,
            admin_state: Some(WorkerAdminState::Active),
            runtime_id: None,
            timestamp_ms: 30,
        };
        assert!(state.should_emit(&state_ev, t0));
    }

    #[tokio::test]
    async fn http_worker_events_sse_filters_by_worker_id() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (gw, app, token) = http_fixture(dir.path(), None).await?;

        // Create two workers
        let (_, c1) = send_json(
            &app,
            &token,
            "POST",
            "/api/v1/workers",
            Some(serde_json::json!({ "name": "sse-w1" })),
        )
        .await?;
        let (_, c2) = send_json(
            &app,
            &token,
            "POST",
            "/api/v1/workers",
            Some(serde_json::json!({ "name": "sse-w2" })),
        )
        .await?;
        let w1_id = c1["data"]["worker"]["id"].as_str().unwrap().to_owned();
        let w2_id = c2["data"]["worker"]["id"].as_str().unwrap().to_owned();

        // Open SSE stream filtered to w1_id
        let token = crate::admin_routes::tests::desktop_cli_token(&gw, &token).await?;
        let resp = app
            .clone()
            .oneshot(
                Request::get(format!("/api/v1/workers/events?worker_id={w1_id}"))
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            resp.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.contains("text/event-stream"))
        );

        let mut body_stream = resp.into_body().into_data_stream();

        // Trigger state change on w2 (should be filtered out) then w1 (should be received)
        let _ = gw.admin().disable_worker(&w2_id).await?;
        let _ = gw.admin().disable_worker(&w1_id).await?;

        let chunk = tokio::time::timeout(Duration::from_secs(3), body_stream.next())
            .await?
            .expect("expected SSE chunk")?;
        let text = String::from_utf8_lossy(&chunk);
        assert!(text.contains("event: worker_state"), "chunk was: {text}");
        assert!(text.contains(&w1_id), "expected w1_id in chunk: {text}");
        assert!(
            !text.contains(&w2_id),
            "w2_id should be filtered out: {text}"
        );

        Ok(())
    }

    // ── Ticket 13 Integration Tests (Mock Upstream + Real Axum HTTP + Mock WS Worker) ──

    struct StubUpstreamSource {
        fail_upstream: std::sync::atomic::AtomicBool,
        release: stravia_worker::UpstreamEngineRelease,
        specs_bundle: stravia_worker::UpstreamEngineSpecsBundle,
        hub_repos: Vec<stravia_worker_contract::HubRepoSummary>,
    }

    impl StubUpstreamSource {
        fn sample() -> Self {
            use stravia_worker::{
                EngineSpecSourceKind, UpstreamEngineRelease, UpstreamEngineSpecsBundle,
                UpstreamReleaseAsset,
            };
            use stravia_worker_contract::{FileChecksum, HubFileEntry, HubRepoSummary};

            Self {
                fail_upstream: std::sync::atomic::AtomicBool::new(false),
                release: UpstreamEngineRelease {
                    engine_id: "audio.cpp".to_owned(),
                    tag: "v0.9.8".to_owned(),
                    published_at: Some("2026-11-01T00:00:00Z".to_owned()),
                    html_url: Some("https://github.com/0xShug0/audio.cpp/releases/tag/v0.9.8".to_owned()),
                    source_kind: EngineSpecSourceKind::GithubUpstream,
                    assets: vec![
                        UpstreamReleaseAsset {
                            name: "audio-v0.9.8-lib-linux-x86_64-cuda.tar.gz".to_owned(),
                            download_url: "https://github.com/0xShug0/audio.cpp/releases/download/v0.9.8/audio-v0.9.8-lib-linux-x86_64-cuda.tar.gz".to_owned(),
                            sha256: Some("aaaa1111".to_owned()),
                            size_bytes: Some(50_000_000),
                            os: Some("linux".to_owned()),
                            arch: Some("x86_64".to_owned()),
                            variant: Some("cuda".to_owned()),
                            is_companion: false,
                        },
                        UpstreamReleaseAsset {
                            name: "audio-v0.9.8-cudart-linux-x86_64.tar.gz".to_owned(),
                            download_url: "https://github.com/0xShug0/audio.cpp/releases/download/v0.9.8/audio-v0.9.8-cudart-linux-x86_64.tar.gz".to_owned(),
                            sha256: Some("bbbb2222".to_owned()),
                            size_bytes: Some(600_000_000),
                            os: Some("linux".to_owned()),
                            arch: Some("x86_64".to_owned()),
                            variant: Some("cuda".to_owned()),
                            is_companion: true,
                        },
                        UpstreamReleaseAsset {
                            name: "audio-v0.9.8-lib-linux-x86_64-cpu.tar.gz".to_owned(),
                            download_url: "https://github.com/0xShug0/audio.cpp/releases/download/v0.9.8/audio-v0.9.8-lib-linux-x86_64-cpu.tar.gz".to_owned(),
                            sha256: Some("cccc3333".to_owned()),
                            size_bytes: Some(25_000_000),
                            os: Some("linux".to_owned()),
                            arch: Some("x86_64".to_owned()),
                            variant: Some("cpu".to_owned()),
                            is_companion: false,
                        },
                    ],
                },
                specs_bundle: UpstreamEngineSpecsBundle {
                    engine_id: "audio.cpp".to_owned(),
                    engine_tag: "v0.9.8".to_owned(),
                    specs_json: serde_json::json!([
                        {
                            "family": "kokoro",
                            "display_name": "Kokoro 82M",
                            "description": "Fast open TTS",
                            "tasks": ["tts"],
                            "languages": ["en", "zh"],
                            "modes": ["streaming"],
                            "ui": {
                                "builtin_voices": ["af_heart", "zm_yunjian"],
                                "default_voice": "af_heart"
                            },
                            "source_repo": "audio-cpp/audio.cpp-gguf",
                            "graph_arena_mb": 256,
                            "packages": [
                                {
                                    "id": "kokoro_82m_q8_0",
                                    "label": "Q8_0",
                                    "quant": "q8_0",
                                    "weight_bytes": 100_000_000
                                }
                            ]
                        },
                        {
                            "family": "whisper_large_v3",
                            "display_name": "Whisper Large v3",
                            "description": "Multilingual ASR",
                            "tasks": ["asr"],
                            "languages": ["en", "zh", "ja"],
                            "modes": ["batch"],
                            "source_repo": "openai/whisper-large-v3",
                            "graph_arena_mb": 512,
                            "packages": [
                                {
                                    "id": "whisper_large_v3_f16",
                                    "label": "F16",
                                    "quant": "f16",
                                    "weight_bytes": 30_000_000_000u64
                                }
                            ]
                        }
                    ]),
                    licenses_json: serde_json::json!({
                        "kokoro": {
                            "license_id": "Apache-2.0",
                            "commercial_use": "Yes",
                            "license_url": "https://www.apache.org/licenses/LICENSE-2.0"
                        },
                        "whisper_large_v3": {
                            "license_id": "CC-BY-NC-4.0",
                            "commercial_use": "No",
                            "license_url": "https://creativecommons.org/licenses/by-nc/4.0/"
                        }
                    }),
                    etag: Some("\"etag-v0.9.8\"".to_owned()),
                    source_kind: EngineSpecSourceKind::GithubUpstream,
                },
                hub_repos: vec![HubRepoSummary {
                    repo_id: "audio-cpp/audio.cpp-gguf".to_owned(),
                    revision: Some("rev-2".to_owned()),
                    license_id: Some("Apache-2.0".to_owned()),
                    gated: false,
                    tags: vec!["tts".to_owned()],
                    downloads: Some(1000),
                    likes: Some(42),
                    files: vec![
                        HubFileEntry {
                            path: "kokoro-q8_0.gguf".to_owned(),
                            size_bytes: 100_000_000,
                            checksum: Some(FileChecksum::Sha256 {
                                sha256: "same-blob-hash".to_owned(),
                            }),
                            lfs: true,
                        },
                        HubFileEntry {
                            path: "tokenizer.json".to_owned(),
                            size_bytes: 2048,
                            checksum: Some(FileChecksum::GitBlobSha1 {
                                oid: "new-tokenizer-oid".to_owned(),
                                size: 2048,
                            }),
                            lfs: false,
                        },
                    ],
                    readme_markdown: Some(
                        concat!(
                            "# Kokoro Card\n\n<script>alert('xss')</script>\n<img src=x onerror=alert(1)>\n![tracker](https://evil.example/track.png)\n[bad](javascript:alert(2))\n[ok](https://huggingface.co/audio-cpp/audio.cpp-gguf)\n[docs](https://private@repo.invalid/path)\n[more](https://repo.invalid/page?private#private)\n`<a href=\"https://private@repo.invalid/x\">` hf_hub_download\n",
                            "[download]:\n  weights.gguf?token=PRIVATE\n",
                            "[angle]:\n  <weights.gguf?token=PRIVATE> \"title\"\n",
                            "[same]: weights.gguf?token=PRIVATE\n",
                            "[encoded]: weights.gguf&#63;token=PRIVATE\n",
                            "[next-encoded]:\n  weights.gguf&#63;token=PRIVATE\n",
                            "[x]:\n  javascript:alert(1)\n",
                            "[empty]:\nNote: why?\n",
                            "[variant]:\n  (fp16)weights.gguf?token=PRIVATE\n",
                            "[double]:\n  weights.gguf?token=PRIVATE \"first\nsecond\"\n",
                            "[single]:\n  weights.gguf?token=PRIVATE 'first\nsecond'\n",
                            "[parens]:\n  weights.gguf?token=PRIVATE (first\nsecond)\n",
                            "[next-title]:\n  weights.gguf?token=PRIVATE\n  \"next line\"\n",
                            "[prose]:\n  Note: \"why?\"\n",
                            "[preview]: https://repo.invalid/file?preview=![p](thumb)&token=PRIVATE\n",
                            "[preview-next]:\n  https://repo.invalid/file?preview=![p](thumb)&token=PRIVATE\n",
                            "[empty]:\nSee \"[bad](javascript:alert(1))\" for details.\n",
                            "[empty]:\nSee \"![pixel](https://repo.invalid/p)\" for details.\n",
                            "[title]:\n  weights.gguf?token=PRIVATE \"[bad](javascript:alert(1)) ![badge](https://repo.invalid/b) first\nsecond\"\n",
                        ).to_owned(),
                    ),
                }],
            }
        }
    }

    #[async_trait]
    impl stravia_worker::WorkerEngineUpstreamSource for StubUpstreamSource {
        async fn fetch_release(
            &self,
            engine_id: &str,
            version: Option<&str>,
        ) -> anyhow::Result<stravia_worker::UpstreamEngineRelease> {
            if engine_id == "llama.cpp" {
                return stravia_worker::WorkerEngineUpstreamSource::fetch_release(
                    &stravia_worker::GitHubAudioCppSource::new(reqwest::Client::new()),
                    engine_id,
                    version,
                )
                .await;
            }
            if self.fail_upstream.load(std::sync::atomic::Ordering::SeqCst) {
                anyhow::bail!("simulated GitHub outage");
            }
            Ok(self.release.clone())
        }

        async fn fetch_engine_specs(
            &self,
            _engine_id: &str,
            _engine_tag: &str,
            _if_none_match: Option<&str>,
        ) -> anyhow::Result<Option<stravia_worker::UpstreamEngineSpecsBundle>> {
            if self.fail_upstream.load(std::sync::atomic::Ordering::SeqCst) {
                anyhow::bail!("simulated GitHub outage");
            }
            Ok(Some(self.specs_bundle.clone()))
        }

        async fn resolve_hub(
            &self,
            _hub: stravia_worker_contract::HubKind,
            _endpoint_base_url: Option<&str>,
            _query: &stravia_worker_contract::HubResolveQuery,
            _gated_token: Option<&str>,
        ) -> anyhow::Result<Vec<stravia_worker_contract::HubRepoSummary>> {
            if self.fail_upstream.load(std::sync::atomic::Ordering::SeqCst) {
                anyhow::bail!("private hub diagnostic");
            }
            Ok(self.hub_repos.clone())
        }
    }

    async fn http_fixture_with_upstream(
        dir: &std::path::Path,
        upstream: Arc<dyn stravia_worker::WorkerEngineUpstreamSource>,
    ) -> anyhow::Result<(Gateway, axum::Router, String)> {
        stravia_core::test_support::enable_shared_test_cache();
        let gateway = Gateway::builder(GatewayConfig {
            data_dir: dir.to_path_buf(),
            catalog_background_refresh: false,
            catalog_base_url: None,
            ..Default::default()
        })
        .worker_engine_upstream_source(upstream)
        .build()
        .await?;
        let auth = AdminAuth::new(gateway.storage.clone());
        auth.ensure_native_admin().await?;
        let tokens = auth.login_native().await?;
        let app = crate::build_http_app(
            gateway.clone(),
            crate::HttpAppConfig {
                admin_auth: auth,
                admin_mode: AdminMode::Desktop,
                admin_entry: Default::default(),
                desktop_cors_origins: Vec::new(),
                proxy_cors_origins: Vec::new(),
                serve_embedded_webui: false,
                extensions: Default::default(),
            },
        );
        Ok((gateway, app, tokens.access_token))
    }

    async fn connect_mock_worker_session(
        gw: &Gateway,
        auth: stravia_worker::AuthenticatedWorker,
        name: &str,
        with_audio_engine: bool,
        runtime_id: &str,
    ) -> anyhow::Result<WorkerControlStream> {
        let (mut client_stream, server_stream) = WorkerControlStream::duplex(64);
        let reg = Arc::clone(gw.worker_connection_registry());
        tokio::spawn(async move {
            let _ = reg.serve_connection(auth, server_stream).await;
        });

        let installed_engines = if with_audio_engine {
            vec![stravia_worker_contract::InstalledEngineRuntimeSnapshot {
                engine_id: WorkerEngineId::new("audio.cpp"),
                version: "v0.9.8".to_owned(),
                variant: "cuda".to_owned(),
                abi_version: Some("1.0".to_owned()),
                source_sha256: None,
                supported_backends: vec![AcceleratorBackend::Cuda],
                disk_bytes: Some(50_000_000),
            }]
        } else {
            Vec::new()
        };
        let installed_components = if with_audio_engine {
            vec![InstalledComponentSnapshot {
                component_id: ComponentId::new("engine-audio"),
                version: "v0.9.8".to_owned(),
                variant: Some("cuda".to_owned()),
                active: true,
                disk_bytes: Some(50_000_000),
            }]
        } else {
            Vec::new()
        };

        let hello = WorkerToPlatformMessage::Hello(Box::new(Hello {
            runtime_id: RuntimeId::new(runtime_id),
            protocol_version: ProtocolVersion::new(1, 0),
            worker_software_version: "0.1.0".to_owned(),
            supported_features: vec!["text_retrieval".to_owned()],
            snapshot: NodeSnapshot {
                hardware: HardwareSnapshot {
                    os: "linux".to_owned(),
                    arch: "x86_64".to_owned(),
                    hostname: Some(format!("host-{name}")),
                    cpu_model: "EPYC".to_owned(),
                    cpu_cores: 8,
                    total_memory_bytes: 32 * 1024 * 1024 * 1024,
                    available_memory_bytes: 28 * 1024 * 1024 * 1024,
                    gpu_devices: vec![GpuDeviceSnapshot {
                        device_id: DeviceId::new("cuda:0"),
                        name: "RTX 4090".to_owned(),
                        vendor: "nvidia".to_owned(),
                        backend: AcceleratorBackend::Cuda,
                        total_vram_bytes: 24 * 1024 * 1024 * 1024,
                        free_vram_bytes: 22 * 1024 * 1024 * 1024,
                        unified_memory: false,
                        driver_version: Some("550.0".to_owned()),
                    }],
                    storage: StorageSnapshot {
                        runtime_root_total_bytes: 500 * 1024 * 1024 * 1024,
                        runtime_root_available_bytes: 200 * 1024 * 1024 * 1024,
                        state_dir_available_bytes: None,
                    },
                },
                runtime: RuntimeSnapshot {
                    worker_software_version: "0.1.0".to_owned(),
                    protocol_version: ProtocolVersion::new(1, 0),
                    supported_features: vec!["text_retrieval".to_owned()],
                    installed_components,
                    installed_engines,
                },
                models: vec![WorkerModelSnapshot {
                    engine_id: WorkerEngineId::new("audio.cpp"),
                    model_id: WorkerModelId::new("kokoro_82m_q8_0"),
                    install_state: ModelInstallState::Ready,
                    capabilities: ModelCapabilityMetadata {
                        extra: Some(serde_json::json!({
                            "installed_files": [
                                { "path": "kokoro-q8_0.gguf", "sha256": "same-blob-hash" }
                            ]
                        })),
                        ..Default::default()
                    },
                    disk_bytes: 100_000_000,
                    shared_blob_bytes: Some(10_000_000),
                    source: Some(ModelSourceMetadata {
                        source_kind: ModelSourceKind::HuggingFace,
                        source_repo: Some("audio-cpp/audio.cpp-gguf".to_owned()),
                        source_revision: Some("rev-1".to_owned()),
                        license_id: Some("Apache-2.0".to_owned()),
                        license_class: Some(ModelLicenseClass::CommercialAllowed),
                        gated: false,
                        manifest_digest: Some("same-blob-hash".to_owned()),
                    }),
                }],
                capability_slots: vec![CapabilitySlot {
                    capability: WorkerCapability::Tts,
                    engine_id: Some(WorkerEngineId::new("audio.cpp")),
                    total_slots: 2,
                    used_slots: 0,
                    available_slots: 2,
                    loaded_models: Vec::new(),
                }],
                available_capabilities: vec![WorkerCapability::Tts],
            },
            active_task_ids: Vec::new(),
            completed_unacked_task_ids: Vec::new(),
            active_download_jobs: Vec::new(),
            active_ext_sessions: Vec::new(),
        }));
        client_stream
            .sink
            .send(ControlFrame::Text(serde_json::to_string(&hello)?))
            .await?;

        // Drain HelloAck
        let ack_frame = tokio::time::timeout(Duration::from_secs(3), client_stream.source.recv())
            .await??
            .expect("expected HelloAck");
        let ControlFrame::Text(ack_txt) = ack_frame else {
            anyhow::bail!("expected text HelloAck");
        };
        let ack_msg: PlatformToWorkerMessage = serde_json::from_str(&ack_txt)?;
        assert!(matches!(ack_msg, PlatformToWorkerMessage::HelloAck(_)));

        Ok(client_stream)
    }

    async fn enroll_and_connect_mock_worker_with_auth(
        gw: &Gateway,
        name: &str,
        with_audio_engine: bool,
    ) -> anyhow::Result<(
        String,
        stravia_worker::AuthenticatedWorker,
        WorkerControlStream,
    )> {
        let created = gw
            .admin()
            .create_worker(CreateWorkerRequest {
                name: name.to_owned(),
                notes: None,
                tags: Some(Vec::new()),
                node_policy: None,
            })
            .await?;
        let worker_id = created.worker.id.clone();
        let enrolled = gw
            .worker_auth()
            .enroll_worker(&created.enrollment_token.token, None)
            .await?;
        let auth = gw
            .worker_auth()
            .authenticate_worker_bearer(enrolled.worker_credential.expose_secret())
            .await?;
        let client_stream = connect_mock_worker_session(
            gw,
            auth.clone(),
            name,
            with_audio_engine,
            &format!("rt-{name}"),
        )
        .await?;
        Ok((worker_id, auth, client_stream))
    }

    async fn enroll_and_connect_mock_worker(
        gw: &Gateway,
        name: &str,
        with_audio_engine: bool,
    ) -> anyhow::Result<(String, WorkerControlStream)> {
        let (worker_id, _auth, client_stream) =
            enroll_and_connect_mock_worker_with_auth(gw, name, with_audio_engine).await?;
        Ok((worker_id, client_stream))
    }

    #[tokio::test]
    async fn http_ce_components_preflight_install_uninstall_and_degraded_mode() -> anyhow::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let upstream = Arc::new(StubUpstreamSource::sample());
        let (gw, app, token) = http_fixture_with_upstream(dir.path(), upstream.clone()).await?;
        let (worker_id, mut client_stream) =
            enroll_and_connect_mock_worker(&gw, "comp-w1", true).await?;

        // 1. CE exposes both upstream engines, not signed application components.
        let (status, body) = send_json(
            &app,
            &token,
            "GET",
            &format!("/api/v1/workers/{worker_id}/components"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        let comps = body["data"]["components"].as_array().unwrap();
        assert_eq!(comps[0]["component_id"], "engine-audio");
        let llama = comps
            .iter()
            .find(|c| c["component_id"] == "engine-llama")
            .unwrap();
        assert_eq!(llama["engine_id"], "llama.cpp");
        assert_eq!(llama["installed"], false);
        assert_eq!(llama["latest_version"], "b13368");
        let variants = llama["available_variants"].as_array().unwrap();
        assert_eq!(variants.len(), 1);
        assert_eq!(variants[0]["variant"], "cpu");
        assert_eq!(variants[0]["download_available"], true);
        assert!(variants[0]["size_bytes"].as_u64().unwrap() > 0);
        assert!(!comps.iter().any(|c| c["component_id"] == "iris-bundle"));
        assert_eq!(comps[0]["installed"], true);
        assert_eq!(comps[0]["latest_version"], "v0.9.8");
        assert_eq!(body["data"]["upstream_degraded"], false);

        // 2. Requesting iris-bundle in CE returns 404
        let (status, _) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{worker_id}/components/iris-bundle/preflight"),
            Some(serde_json::json!({})),
        )
        .await?;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // 3. Preflight round-trip
        let responder = tokio::spawn(async move {
            while let Ok(Some(ControlFrame::Text(txt))) = client_stream.source.recv().await {
                let msg: PlatformToWorkerMessage = serde_json::from_str(&txt).unwrap();
                match msg {
                    PlatformToWorkerMessage::ComponentPreflight(req) => {
                        let resp = WorkerToPlatformMessage::ComponentPreflightResult(Box::new(
                            stravia_worker_contract::ComponentPreflightResult {
                                request_id: req.request_id,
                                component_id: req.component_id,
                                passed: true,
                                os: "linux".to_owned(),
                                arch: "x86_64".to_owned(),
                                available_disk_bytes: 100_000_000_000,
                                detected_backends: vec![AcceleratorBackend::Cuda],
                                recommended_variant: Some("cuda".to_owned()),
                                checks: vec![stravia_worker_contract::PreflightCheck {
                                    code: "cuda_driver".to_owned(),
                                    severity: stravia_worker_contract::PreflightSeverity::Ok,
                                    message: "CUDA 12 ready".to_owned(),
                                    remediation: None,
                                }],
                            },
                        ));
                        let _ = client_stream
                            .sink
                            .send(ControlFrame::Text(serde_json::to_string(&resp).unwrap()))
                            .await;
                    }
                    PlatformToWorkerMessage::ComponentInstall(inst) => {
                        assert_eq!(inst.component_id.as_str(), "engine-audio");
                        assert_eq!(inst.variant.as_deref(), Some("cuda"));
                        match inst.source {
                            stravia_worker_contract::ComponentInstallSource::UpstreamRelease {
                                companion,
                                ..
                            } => {
                                assert!(
                                    companion.is_some(),
                                    "CUDA variant must include cudart companion"
                                );
                            }
                            other => panic!("unexpected install source: {other:?}"),
                        }
                    }
                    PlatformToWorkerMessage::ComponentUninstall(uninst) => {
                        assert_eq!(uninst.component_id.as_str(), "engine-audio");
                        break;
                    }
                    _ => {}
                }
            }
        });

        let (status, pf_body) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{worker_id}/components/engine-audio/preflight"),
            Some(serde_json::json!({ "variant": "cuda" })),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(pf_body["data"]["passed"], true);
        assert_eq!(pf_body["data"]["recommended_variant"], "cuda");

        let token = crate::admin_routes::tests::desktop_cli_token(&gw, &token).await?;
        // 4. Install returns 202 Accepted
        let (status, inst_body) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{worker_id}/components/engine-audio/install"),
            Some(serde_json::json!({ "variant": "cuda", "drain_mode": "graceful" })),
        )
        .await?;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(inst_body["data"]["component_id"], "engine-audio");

        // 5. Uninstall returns 202 Accepted when unblocked
        let (status, removed) = send_json(
            &app,
            &token,
            "DELETE",
            &format!("/api/v1/workers/{worker_id}/components/engine-audio"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::ACCEPTED);

        assert_eq!(removed["data"]["worker_id"], worker_id);
        assert!(removed["data"]["job_id"].is_string());
        assert_ne!(removed["data"]["job_id"], inst_body["data"]["job_id"]);
        // 6. Graceful degradation when GitHub is unreachable
        upstream
            .fail_upstream
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let (status, failure) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{worker_id}/components/engine-audio/install"),
            Some(serde_json::json!({"variant":"cpu"})),
        )
        .await?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(failure["code"], "upstream_unavailable");
        assert_eq!(failure["commit_state"], "none");
        assert!(!failure.to_string().contains("simulated GitHub outage"));
        let (status, deg_body) = send_json(
            &app,
            &token,
            "GET",
            &format!("/api/v1/workers/{worker_id}/components"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(deg_body["data"]["upstream_degraded"], true);
        assert_eq!(deg_body["data"]["upstream_error"], failure["message"]);
        assert!(!deg_body.to_string().contains("simulated GitHub outage"));
        assert_eq!(
            deg_body["data"]["components"][0]["component_id"],
            "engine-audio"
        );

        assert_eq!(
            deg_body["data"]["components"][1]["latest_version"],
            "b13368"
        );
        tokio::time::timeout(Duration::from_secs(2), responder).await??;
        Ok(())
    }

    #[tokio::test]
    async fn http_llama_requires_negotiated_worker_support() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (gw, app, token) =
            http_fixture_with_upstream(dir.path(), Arc::new(StubUpstreamSource::sample())).await?;
        let (status, created) = send_json(
            &app,
            &token,
            "POST",
            "/api/v1/workers",
            Some(serde_json::json!({"name": "audio-only"})),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED);
        let id = created["data"]["worker"]["id"].as_str().unwrap();
        let enrollment = created["data"]["enrollment_token"]["token"]
            .as_str()
            .unwrap();
        let (_stream, _handle) = enroll_and_connect(&gw, enrollment, "old-node").await?;
        let components = format!("/api/v1/workers/{id}/components");
        let (status, list) = send_json(&app, &token, "GET", &components, None).await?;
        assert_eq!(status, StatusCode::OK);
        let list = list["data"]["components"].as_array().unwrap();
        let llama = list
            .iter()
            .find(|c| c["component_id"] == "engine-llama")
            .unwrap();
        assert_eq!(llama["available_variants"], serde_json::json!([]));
        let (status, err) = send_json(
            &app,
            &token,
            "POST",
            &format!("{components}/engine-llama/install"),
            Some(serde_json::json!({})),
        )
        .await?;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(err["code"], "worker_feature_unavailable");
        Ok(())
    }

    #[tokio::test]
    async fn http_llama_install_requires_certified_build_and_preflight() -> anyhow::Result<()> {
        use stravia_worker_contract::llama_builds::LLAMA_ASSETS;
        use stravia_worker_contract::{ComponentInstallSource, ComponentPreflightResult};

        let dir = tempfile::tempdir()?;
        let (gw, app, token) =
            http_fixture_with_upstream(dir.path(), Arc::new(StubUpstreamSource::sample())).await?;
        let (id, mut peer) = enroll_and_connect_mock_worker(&gw, "llama-install", true).await?;
        let component = format!("/api/v1/workers/{id}/components/engine-llama");
        let install = format!("{component}/install");
        let asset = LLAMA_ASSETS
            .iter()
            .find(|a| a.name == "llama-b13368-bin-ubuntu-x64.tar.gz")
            .unwrap();
        let offline =
            serde_json::json!({"kind":"local_offline_path", "path":"/mnt/runtime.tar.gz"});
        for body in [
            serde_json::json!({"version":"latest"}),
            serde_json::json!({"variant":"cuda"}),
            serde_json::json!({"version":"b12345", "source":offline}),
            serde_json::json!({"source":{"kind":"local_offline_path", "path":"/mnt/runtime.tar.gz", "expected_sha256":"bad"}}),
            serde_json::json!({"source":{"kind":"upstream_release", "download_urls":["https://example.invalid/lib.tar.gz"], "expected_sha256":"bad"}}),
            serde_json::json!({"source":{"kind":"upstream_release", "expected_sha256":asset.sha256, "companion":{"expected_sha256":"bad"}}}),
        ] {
            let (status, _) = send_json(&app, &token, "POST", &install, Some(body)).await?;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
        let responder = tokio::spawn(async move {
            let mut probes = 0;
            let mut installs = 0;
            while let Some(ControlFrame::Text(txt)) = peer.source.recv().await? {
                match serde_json::from_str::<PlatformToWorkerMessage>(&txt)? {
                    PlatformToWorkerMessage::ComponentPreflight(req) => {
                        assert_eq!(req.component_id.as_str(), "engine-llama");
                        assert_eq!(req.variant.as_deref(), Some("cpu"));
                        assert_eq!(req.version.as_deref(), Some("b13368"));
                        assert!(req.required_disk_bytes.unwrap() >= 2 * asset.size_bytes);
                        probes += 1;
                        let report = WorkerToPlatformMessage::ComponentPreflightResult(Box::new(
                            ComponentPreflightResult {
                                request_id: req.request_id,
                                component_id: req.component_id,
                                passed: probes != 2,
                                os: "linux".into(),
                                arch: "x86_64".into(),
                                available_disk_bytes: if probes == 2 { 0 } else { 1 << 40 },
                                detected_backends: vec![AcceleratorBackend::Cpu],
                                recommended_variant: Some("cpu".into()),
                                checks: Vec::new(),
                            },
                        ));
                        peer.sink
                            .send(ControlFrame::Text(serde_json::to_string(&report)?))
                            .await?;
                    }
                    PlatformToWorkerMessage::ComponentInstall(req) => {
                        assert_eq!(req.component_id.as_str(), "engine-llama");
                        assert_eq!(req.version, "b13368");
                        match req.source {
                            ComponentInstallSource::UpstreamRelease {
                                download_urls,
                                expected_sha256,
                                companion,
                                ..
                            } => {
                                assert_eq!(expected_sha256, asset.sha256);
                                assert_eq!(
                                    download_urls,
                                    [format!(
                                        "https://github.com/ggml-org/llama.cpp/releases/download/b13368/{}",
                                        asset.name
                                    )]
                                );
                                assert!(companion.is_none());
                            }
                            ComponentInstallSource::LocalOfflinePath {
                                expected_sha256, ..
                            } => {
                                assert_eq!(installs, 1);
                                assert_eq!(expected_sha256.as_deref(), Some(asset.sha256));
                                return Ok::<_, anyhow::Error>(());
                            }
                            other => anyhow::bail!("unexpected source: {other:?}"),
                        }
                        installs += 1;
                    }
                    _ => {}
                }
            }
            anyhow::bail!("missing llama.cpp installation")
        });
        let (status, _) = send_json(
            &app,
            &token,
            "POST",
            &format!("{component}/preflight"),
            Some(serde_json::json!({"required_disk_bytes":1})),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        let (status, _) =
            send_json(&app, &token, "POST", &install, Some(serde_json::json!({}))).await?;
        assert_eq!(status, StatusCode::PRECONDITION_FAILED);
        for body in [
            serde_json::json!({"version":"v1.2.0"}),
            serde_json::json!({"source":offline}),
        ] {
            let (status, accepted) = send_json(&app, &token, "POST", &install, Some(body)).await?;
            assert_eq!(status, StatusCode::ACCEPTED);
            assert_eq!(accepted["data"]["version"], "b13368");
            assert_eq!(accepted["data"]["variant"], "cpu");
        }
        tokio::time::timeout(Duration::from_secs(2), responder).await???;
        Ok(())
    }

    #[tokio::test]
    async fn model_hub_failure_is_safe_and_strict_before_dispatch() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let upstream = StubUpstreamSource::sample();
        upstream
            .fail_upstream
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let (gw, app, token) = http_fixture_with_upstream(dir.path(), Arc::new(upstream)).await?;
        let id = bound_worker(&gw, "reader").await?.worker.id;
        let cli = crate::admin_routes::tests::desktop_cli_token(&gw, &token).await?;
        for auth in [&token, &cli] {
            let (status, failure) = send_json(
                &app,
                auth,
                "POST",
                &format!("/api/v1/workers/{id}/models/hub-resolve"),
                Some(serde_json::json!({"engine_id":"audio.cpp","repo_id":"org/model"})),
            )
            .await?;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{failure}");
            assert_eq!(failure["code"], "upstream_unavailable");
            assert_eq!(failure["commit_state"], "none");
            assert_eq!(failure["message"], "Model repository is unavailable.");
            let mut input = gguf_download("audio.cpp");
            input["files"][0]["checksum"]["unexpected"] = serde_json::json!("private");
            let (status, error) = send_json(
                &app,
                auth,
                "POST",
                &format!("/api/v1/workers/{id}/model-downloads"),
                Some(input),
            )
            .await?;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert!(!error.to_string().contains("private"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn http_discover_hub_resolve_and_sanitized_model_card() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let upstream = Arc::new(StubUpstreamSource::sample());
        let (gw, app, token) = http_fixture_with_upstream(dir.path(), upstream.clone()).await?;
        let (worker_id, _client_stream) =
            enroll_and_connect_mock_worker(&gw, "disc-w1", true).await?;

        // 1. Discover fetches & caches specs, returns 4-tier hardware fit
        let (status, disc) = send_json(
            &app,
            &token,
            "GET",
            &format!("/api/v1/workers/{worker_id}/models/discover"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(disc["data"]["source_degraded"], false);
        let items = disc["data"]["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        let kokoro = items.iter().find(|i| i["family"] == "kokoro").unwrap();
        assert_eq!(kokoro["hardware_fit"]["tier"], "recommended");
        let whisper = items
            .iter()
            .find(|i| i["family"] == "whisper_large_v3")
            .unwrap();
        assert_eq!(whisper["hardware_fit"]["tier"], "insufficient_memory");
        assert_eq!(whisper["license_accepted"], false);

        // Filter by task=tts&streaming=true
        let (status, filtered) = send_json(
            &app,
            &token,
            "GET",
            &format!("/api/v1/workers/{worker_id}/models/discover?task=tts&streaming=true"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(filtered["data"]["items"].as_array().unwrap().len(), 1);

        // 2. Hub resolve
        let (status, hub_res) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{worker_id}/models/hub-resolve"),
            Some(serde_json::json!({
                "engine_id": "audio.cpp",
                "query": "https://huggingface.co/audio-cpp/audio.cpp-gguf"
            })),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            hub_res["data"]["repos"][0]["repo_id"],
            "audio-cpp/audio.cpp-gguf"
        );
        assert_eq!(
            hub_res["data"]["repos"][0]["variants"][0]["filename"],
            "kokoro-q8_0.gguf"
        );

        // 3. Sanitized Model Card strips XSS/raw HTML and blocks external images
        let (status, card) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{worker_id}/models/card"),
            Some(serde_json::json!({
                "engine_id": "audio.cpp",
                "repo_id": "audio-cpp/audio.cpp-gguf",
                "engine_family": "kokoro"
            })),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        let md = card["data"]["sanitized_markdown"].as_str().unwrap();
        assert!(!md.contains("<script"));
        assert!(!md.contains("<img"));
        assert!(!md.contains("onerror"));
        assert!(!md.contains("javascript:"));
        assert!(!md.contains("https://evil.example/track.png"));
        assert!(md.contains("[External image blocked: tracker]"));
        assert!(md.contains("[ok](https://huggingface.co/audio-cpp/audio.cpp-gguf)"));
        assert!(md.contains("[docs](https://[REDACTED]@repo.invalid/path)"));
        assert!(md.contains("hf_hub_download") && !md.contains("private"));
        assert!(md.contains("[download]:\n  weights.gguf?[redacted]"));
        assert!(md.contains("[angle]:\n  <weights.gguf?[redacted]> \"title\""));
        assert!(md.contains("[same]: weights.gguf?[redacted]"));
        assert!(md.contains("Note: why?"));
        assert!(md.contains("[variant]:\n  (fp16)weights.gguf?[redacted]"));
        assert!(md.contains("[double]:\n  weights.gguf?[redacted] \"first\nsecond\""));
        assert!(md.contains("[single]:\n  weights.gguf?[redacted] 'first\nsecond'"));
        assert!(md.contains("[parens]:\n  weights.gguf?[redacted] (first\nsecond)"));
        assert!(md.contains("[next-title]:\n  weights.gguf?[redacted]\n  \"next line\""));
        assert!(md.contains("Note: \"why?\""));
        assert!(md.contains("[preview]: https://repo.invalid/file?[redacted]\n"));
        assert!(md.contains("[preview-next]:\n  https://repo.invalid/file?[redacted]\n"));
        assert!(!md.contains("[External image blocked: p]"));
        assert!(md.contains("See \"bad\" for details."));
        assert!(md.contains("See \"[External image blocked: pixel]\" for details."));
        assert!(md.contains("[title]:\n  weights.gguf?[redacted] \"bad [External image blocked: badge] first\nsecond\""));
        assert!(!md.contains("https://repo.invalid/p)") && !md.contains("https://repo.invalid/b)"));
        assert!(
            !md.contains("[encoded]:") && !md.contains("[next-encoded]:") && !md.contains("[x]:")
        );
        assert!(!card.to_string().contains("PRIVATE"));
        assert_eq!(card["data"]["blocked_external_images"], 3);
        assert!(card["data"]["stripped_html_tags"].as_u64().unwrap() >= 2);
        assert_eq!(card["data"]["default_voice"], "af_heart");

        // A cached audio family must not enrich the same repository in the text engine.
        let models = format!("/api/v1/workers/{worker_id}/models");
        let (status, card) = send_json(&app, &token, "POST", &format!("{models}/card"), Some(serde_json::json!({
            "engine_id":"llama.cpp", "repo_id":"audio-cpp/audio.cpp-gguf", "engine_family":"kokoro"
        }))).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(card["data"]["tasks"], serde_json::json!([]));
        assert!(card["data"]["default_voice"].is_null());
        assert_eq!(card["data"]["hardware_fit"]["tier"], "engine_unavailable");
        let (status, hub) = send_json(
            &app,
            &token,
            "POST",
            &format!("{models}/hub-resolve"),
            Some(serde_json::json!({
                "engine_id":"llama.cpp", "repo_id":"audio-cpp/audio.cpp-gguf"
            })),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            hub["data"]["repos"][0]["variants"][0]["hardware_fit"]["tier"],
            "engine_unavailable"
        );
        let (status, discover) = send_json(
            &app,
            &token,
            "GET",
            &format!("{models}/discover?engine=llama.cpp"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(discover["data"]["engine_id"], "llama.cpp");
        assert_eq!(discover["data"]["items"], serde_json::json!([]));
        assert_eq!(discover["data"]["source_degraded"], false);
        for (endpoint, body) in [
            ("probe-local", serde_json::json!({"path":"/mnt/x.gguf"})),
            ("hub-resolve", serde_json::json!({"query":"bge"})),
            (
                "import-local",
                serde_json::json!({"engine_id":"other", "worker_model_id":"x", "source_paths":["/mnt/x.gguf"]}),
            ),
        ] {
            let (status, _) = send_json(
                &app,
                &token,
                "POST",
                &format!("{models}/{endpoint}"),
                Some(body),
            )
            .await?;
            assert_eq!(
                status,
                if endpoint == "import-local" {
                    StatusCode::BAD_REQUEST
                } else {
                    StatusCode::UNPROCESSABLE_ENTITY
                }
            );
        }

        Ok(())
    }

    #[tokio::test]
    async fn http_model_ops_delete_blockers_check_update_local_import_and_gc() -> anyhow::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let upstream = Arc::new(StubUpstreamSource::sample());
        let (gw, app, token) = http_fixture_with_upstream(dir.path(), upstream).await?;
        let (worker_id, mut client_stream) =
            enroll_and_connect_mock_worker(&gw, "ops-w1", true).await?;

        // 1. PUT rejects force_enabled with 400
        let (status, bad_body) = send_json(
            &app,
            &token,
            "PUT",
            &format!("/api/v1/workers/{worker_id}/models/audio.cpp/kokoro_82m_q8_0"),
            Some(serde_json::json!({ "selection_policy": "force_enabled" })),
        )
        .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(bad_body["code"], "invalid_input");

        // 2. PUT accepts force_disabled + voice aliases defaults_json
        let (status, ok_body) = send_json(
            &app,
            &token,
            "PUT",
            &format!("/api/v1/workers/{worker_id}/models/audio.cpp/kokoro_82m_q8_0"),
            Some(serde_json::json!({
                "selection_policy": "force_disabled",
                "display_name": "Kokoro Local",
                "defaults_json": {
                    "default_voice": "af_heart",
                    "voice_aliases": { "alloy": "af_heart" },
                    "fallback_unknown_voice_to_default": true
                }
            })),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ok_body["data"]["selection_policy"], "force_disabled");
        assert_eq!(ok_body["data"]["display_name"], "Kokoro Local");
        assert_eq!(
            ok_body["data"]["defaults_json"]["default_voice"],
            "af_heart"
        );

        // 3. Check-update deducts already-present local blob (`same-blob-hash`) -> only tokenizer.json (2048 bytes)
        let (status, upd_body) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{worker_id}/models/audio.cpp/kokoro_82m_q8_0/check-update"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(upd_body["data"]["has_update"], true);
        assert_eq!(upd_body["data"]["net_download_bytes"], 2048);
        assert_eq!(
            upd_body["data"]["changed_files"].as_array().unwrap().len(),
            1
        );
        assert_eq!(
            upd_body["data"]["changed_files"][0]["path"],
            "tokenizer.json"
        );

        // 4. DELETE blocked by a DISABLED route target -> 409 resource_in_use with blockers[]
        gw.storage
            .routes()
            .put(PutRoute {
                id: None,
                model_id: RouteId::from("tts-local"),
                display_name: Some("TTS Local".to_owned()),
                purpose: Some(RoutePurpose::AudioSpeech),
                default_thinking_level: None,
                billing: None,
                selection_strategy: "traffic_equalization".to_owned(),
                is_enabled: true,
                targets: Some(vec![
                    CreateTarget {
                        provider_id: String::new(),
                        worker_id: Some(worker_id.clone()),
                        worker_engine_id: Some("audio.cpp".to_owned()),
                        model: "kokoro_82m_q8_0".to_owned(),
                        enabled: false, // DISABLED target must STILL block uninstall!
                        priority: Some(1),
                        first_token_timeout_ms: Some(30_000),
                        target_retry_budget: Some(0),
                        target_cooldown_ms: Some(0),
                        max_queue_wait_ms: None,
                        config_mode: Some(TargetConfigMode::Shared),
                        thinking_level_map: vec![],
                    },
                    CreateTarget {
                        provider_id: String::new(),
                        worker_id: Some(worker_id.clone()),
                        worker_engine_id: Some("audio.cpp".to_owned()),
                        model: "fallback_model".to_owned(),
                        enabled: true,
                        priority: Some(2),
                        first_token_timeout_ms: Some(30_000),
                        target_retry_budget: Some(0),
                        target_cooldown_ms: Some(0),
                        max_queue_wait_ms: None,
                        config_mode: Some(TargetConfigMode::Shared),
                        thinking_level_map: vec![],
                    },
                ]),
            })
            .await?;
        let (status, conflict) = send_json(
            &app,
            &token,
            "DELETE",
            &format!("/api/v1/workers/{worker_id}/models/audio.cpp/kokoro_82m_q8_0"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(conflict["code"], "resource_in_use");
        assert!(!conflict["blockers"].as_array().unwrap().is_empty());

        let components = format!("/api/v1/workers/{worker_id}/components");
        let (status, conflict) = send_json(
            &app,
            &token,
            "DELETE",
            &format!("{components}/engine-audio"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(conflict["code"], "resource_in_use");
        assert_eq!(conflict["blockers"][0]["id"], "tts-local");
        let (status, accepted) = send_json(
            &app,
            &token,
            "DELETE",
            &format!("{components}/engine-llama"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(accepted["data"]["component_id"], "engine-llama");

        // Remove route so DELETE can proceed; spawn mock worker responder for delete/probe/import/gc
        gw.storage.routes().delete("tts-local").await?;
        let responder = tokio::spawn(async move {
            while let Ok(Some(ControlFrame::Text(txt))) = client_stream.source.recv().await {
                let msg: PlatformToWorkerMessage = serde_json::from_str(&txt).unwrap();
                match msg {
                    PlatformToWorkerMessage::ModelDeleteRequest(req) => {
                        let resp = WorkerToPlatformMessage::ModelDeleteResponse(
                            stravia_worker_contract::ModelDeleteResponse {
                                request_id: req.request_id,
                                deleted: true,
                                reclaimed_bytes: 100_000_000,
                                error: None,
                            },
                        );
                        let _ = client_stream
                            .sink
                            .send(ControlFrame::Text(serde_json::to_string(&resp).unwrap()))
                            .await;
                    }
                    PlatformToWorkerMessage::ModelProbeLocalRequest(req) => {
                        let engine_id = req.engine_id.expect("explicit probe engine");
                        let resp = WorkerToPlatformMessage::ModelProbeLocalResponse(
                            stravia_worker_contract::ModelProbeLocalResponse {
                                request_id: req.request_id,
                                candidates: vec![stravia_worker_contract::LocalModelCandidate {
                                    engine_id,
                                    suggested_model_id: WorkerModelId::new("local/custom_tts"),
                                    files: vec!["/tmp/custom.gguf".to_owned()],
                                    total_bytes: 42_000_000,
                                    capabilities: None,
                                    warnings: Vec::new(),
                                }],
                                error: None,
                            },
                        );
                        let _ = client_stream
                            .sink
                            .send(ControlFrame::Text(serde_json::to_string(&resp).unwrap()))
                            .await;
                    }
                    PlatformToWorkerMessage::ModelImportLocalRequest(req) => {
                        let capabilities = if req.engine_id.as_str() == "llama.cpp" {
                            ModelCapabilityMetadata {
                                supported_purposes: vec![
                                    stravia_worker_contract::ModelPurposeKind::Embedding,
                                ],
                                extra: Some(serde_json::json!({
                                    "space_id":"embedding-variant-1", "dimensions":1024,
                                    "pooling":"cls", "max_input_tokens":512
                                })),
                                ..Default::default()
                            }
                        } else {
                            ModelCapabilityMetadata::default()
                        };
                        let resp = WorkerToPlatformMessage::ModelImportLocalResponse(
                            stravia_worker_contract::ModelImportLocalResponse {
                                request_id: req.request_id,
                                model: Some(Box::new(WorkerModelSnapshot {
                                    engine_id: req.engine_id,
                                    model_id: if req.worker_model_id.as_str() == "inconsistent" {
                                        WorkerModelId::new("unexpected")
                                    } else {
                                        req.worker_model_id
                                    },
                                    install_state: ModelInstallState::Ready,
                                    capabilities,
                                    disk_bytes: 42_000_000,
                                    shared_blob_bytes: Some(0),
                                    source: Some(ModelSourceMetadata {
                                        source_kind: ModelSourceKind::Local,
                                        source_repo: None,
                                        source_revision: None,
                                        license_id: None,
                                        license_class: None,
                                        gated: false,
                                        manifest_digest: None,
                                    }),
                                })),
                                error: None,
                            },
                        );
                        let _ = client_stream
                            .sink
                            .send(ControlFrame::Text(serde_json::to_string(&resp).unwrap()))
                            .await;
                    }
                    PlatformToWorkerMessage::StorageGcRequest(req) => {
                        let resp = WorkerToPlatformMessage::StorageGcResponse(
                            stravia_worker_contract::StorageGcResponse {
                                request_id: req.request_id,
                                reclaimed_bytes: 55_000_000,
                                removed_blob_count: 3,
                                removed_staging_dirs: 1,
                                error: None,
                            },
                        );
                        let _ = client_stream
                            .sink
                            .send(ControlFrame::Text(serde_json::to_string(&resp).unwrap()))
                            .await;
                        break;
                    }
                    _ => {}
                }
            }
        });

        let (status, del_body) = send_json(
            &app,
            &token,
            "DELETE",
            &format!("/api/v1/workers/{worker_id}/models/audio.cpp/kokoro_82m_q8_0?run_gc=true"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(del_body["data"]["deleted"], true);
        assert_eq!(del_body["data"]["reclaimed_bytes"], 100_000_000);
        // Operational overrides preserved while install_state becomes unavailable
        let after_del = gw
            .storage
            .workers()
            .get_worker_model(&worker_id, "audio.cpp", "kokoro_82m_q8_0")
            .await?
            .unwrap();
        assert_eq!(after_del.install_state, ModelInstallState::Unavailable);
        assert_eq!(
            after_del.selection_policy,
            stravia_worker::WorkerModelSelectionPolicy::ForceDisabled
        );

        // 5. Probe-local, import-local, storage/gc round-trips
        let (status, probe_body) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{worker_id}/models/probe-local"),
            Some(serde_json::json!({ "path": "/tmp/custom.gguf", "engine_id": "audio.cpp" })),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            probe_body["data"]["candidates"][0]["suggested_model_id"],
            "local/custom_tts"
        );

        let (status, import_body) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{worker_id}/models/import-local"),
            Some(serde_json::json!({
                "engine_id": "audio.cpp",
                "worker_model_id": "local/custom_tts",
                "source_paths": ["/tmp/custom.gguf"]
            })),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(import_body["data"]["model"]["model_id"], "local/custom_tts");

        let (status, probe) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{worker_id}/models/probe-local"),
            Some(serde_json::json!({
                "path":"/tmp/embedding.gguf", "engine_id":"llama.cpp"
            })),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(probe["data"]["candidates"][0]["engine_id"], "llama.cpp");
        let (status, imported) = send_json(&app, &token, "POST", &format!("/api/v1/workers/{worker_id}/models/import-local"), Some(serde_json::json!({
            "engine_id":"llama.cpp", "worker_model_id":"local/embedding", "source_paths":["/tmp/embedding.gguf"]
        }))).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(imported["data"]["model"]["engine_id"], "llama.cpp");
        assert_eq!(
            imported["data"]["model"]["capabilities"]["extra"]["dimensions"],
            1024
        );

        let (status, mismatch) = send_json(&app,&token,"POST",&format!("/api/v1/workers/{worker_id}/models/import-local"),
            Some(serde_json::json!({"engine_id":"audio.cpp","worker_model_id":"inconsistent","source_paths":["/tmp/custom.gguf"]}))).await?;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(mismatch["commit_state"], "committed");
        assert_eq!(mismatch["retryable"], false);

        // 停用路由仍需至少一个启用的目标；另装同空间副本，单独验证被禁用目标的引用保护。
        let (status, _) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{worker_id}/models/import-local"),
            Some(serde_json::json!({
                "engine_id":"llama.cpp", "worker_model_id":"replica", "source_paths":["/tmp/embedding.gguf"]
            })),
        ).await?;
        assert_eq!(status, StatusCode::OK);
        let target = |model: &str, enabled| CreateTarget {
            provider_id: String::new(),
            worker_id: Some(worker_id.clone()),
            worker_engine_id: Some("llama.cpp".to_owned()),
            model: model.to_owned(),
            enabled,
            priority: Some(1),
            first_token_timeout_ms: Some(30_000),
            target_retry_budget: Some(0),
            target_cooldown_ms: Some(0),
            max_queue_wait_ms: None,
            config_mode: Some(TargetConfigMode::Shared),
            thinking_level_map: vec![],
        };
        gw.storage
            .routes()
            .put(PutRoute {
                id: None,
                model_id: RouteId::from("local-search"),
                display_name: None,
                purpose: Some(RoutePurpose::Embedding),
                default_thinking_level: None,
                billing: None,
                selection_strategy: "traffic_equalization".to_owned(),
                is_enabled: false,
                targets: Some(vec![
                    target("local/embedding", false),
                    target("replica", true),
                ]),
            })
            .await?;
        for path in [
            "components/engine-llama",
            "models/llama.cpp/local%2Fembedding",
        ] {
            let (status, conflict) = send_json(
                &app,
                &token,
                "DELETE",
                &format!("/api/v1/workers/{worker_id}/{path}"),
                None,
            )
            .await?;
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(conflict["code"], "resource_in_use");
            assert_eq!(conflict["blockers"][0]["id"], "local-search");
        }

        let (status, gc_body) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{worker_id}/storage/gc"),
            Some(serde_json::json!({ "prune_stale_staging": true })),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(gc_body["data"]["reclaimed_bytes"], 55_000_000);

        tokio::time::timeout(Duration::from_secs(2), responder).await??;
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_enqueues_reveal_only_the_active_job_as_blocker() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        check_concurrent_enqueues(http_fixture(dir.path(), None).await?).await
    }

    #[tokio::test]
    #[ignore = "requires isolated STRAVIA_TEST_POSTGRES_URL and STRAVIA_TEST_REDIS_URL"]
    async fn postgres_concurrent_enqueues_return_resource_in_use() -> anyhow::Result<()> {
        use futures::FutureExt;
        use std::panic::{AssertUnwindSafe, resume_unwind};
        use stravia_core::{config::StorageBackendKind, test_support::IsolatedPostgresSchema};

        let dir = tempfile::tempdir()?;
        let mut config = GatewayConfig {
            data_dir: dir.path().into(),
            ..Default::default()
        };
        config.storage.backend = StorageBackendKind::Postgres;
        config.cache.redis_url = Some(std::env::var("STRAVIA_TEST_REDIS_URL")?);
        let schema = IsolatedPostgresSchema::connect_latest(
            &std::env::var("STRAVIA_TEST_POSTGRES_URL")?,
            "worker_download_race",
            6,
        )
        .await?;
        let mut gateway = None;
        let result = AssertUnwindSafe(async {
            config.storage.postgres.url = Some(schema.isolated_url()?);
            let gw = gateway.insert(Gateway::new(config).await?);
            check_concurrent_enqueues(router_fixture(gw.clone()).await?).await
        })
        .catch_unwind()
        .await;
        if let Some(gw) = gateway {
            gw.shutdown().await;
        }
        schema.close().await?;
        result.unwrap_or_else(|panic| resume_unwind(panic))
    }

    async fn check_concurrent_enqueues(
        (gw, app, token): (Gateway, axum::Router, String),
    ) -> anyhow::Result<()> {
        let id = bound_worker(&gw, "queue").await?.worker.id;
        let cli = crate::admin_routes::tests::desktop_cli_token(&gw, &token).await?;
        let path = format!("/api/v1/workers/{id}/model-downloads");
        let mut input = gguf_download("audio.cpp");
        input["files"][0]["candidate_urls"] =
            serde_json::json!(["https://example.invalid/file?signature=private"]);
        let (one, two) = tokio::join!(
            send_json(&app, &token, "POST", &path, Some(input.clone())),
            send_json(&app, &cli, "POST", &path, Some(input))
        );
        let mut results = [one?, two?];
        results.sort_by_key(|(status, _)| *status);
        let [(created, job), (conflict, failure)] = results;
        assert_eq!(created, StatusCode::CREATED, "{job}");
        assert_eq!(conflict, StatusCode::CONFLICT, "{failure}");
        assert_eq!(failure["code"], "resource_in_use");
        assert_eq!(failure["blockers"][0]["id"], job["data"]["id"]);
        assert!(!job.to_string().contains("signature=private"));
        assert!(!failure.to_string().contains("signature=private"));

        use stravia_worker::{TransitionDownloadJob, WorkerDownloadJobStatus as Status};
        let failed = job["data"]["id"].as_str().unwrap();
        gw.storage
            .workers()
            .transition_download_job(
                failed,
                TransitionDownloadJob {
                    expected_statuses: vec![Status::Queued, Status::Running],
                    next_status: Status::Failed,
                    stage: None,
                    downloaded_bytes: None,
                    total_bytes: None,
                    selected_mirror: None,
                    increment_retry_count: false,
                    error_code: None,
                    error_message: None,
                },
                chrono::Utc::now().timestamp_millis(),
            )
            .await?
            .unwrap();
        let (status, active) = send_json(
            &app,
            &token,
            "POST",
            &path,
            Some(gguf_download("audio.cpp")),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED, "{active}");
        let (status, failure) =
            send_json(&app, &cli, "POST", &format!("{path}/{failed}/retry"), None).await?;
        assert_eq!(status, StatusCode::CONFLICT, "{failure}");
        assert_eq!(failure["code"], "resource_in_use");
        assert_eq!(failure["blockers"][0]["id"], active["data"]["id"]);
        assert_eq!(
            gw.storage
                .workers()
                .get_download_job(failed)
                .await?
                .unwrap()
                .status,
            Status::Failed
        );
        Ok(())
    }

    fn gguf_download(engine: &str) -> serde_json::Value {
        serde_json::json!({
            "engine_id": engine,
            "worker_model_id": "q8",
            "license_id": "MIT",
            "license_class": "commercial_allowed",
            "files": [{
                "file_key": "model-q8.gguf",
                "size_bytes": 4096,
                "checksum": { "kind": "sha256", "sha256": "a".repeat(64) },
                "candidate_urls": ["https://example.invalid/model-q8.gguf"]
            }]
        })
    }

    async fn next_download_engine(
        peer: &mut WorkerControlStream,
    ) -> anyhow::Result<WorkerEngineId> {
        let Some(ControlFrame::Text(frame)) =
            tokio::time::timeout(Duration::from_secs(3), peer.source.recv()).await??
        else {
            anyhow::bail!("expected a download start frame");
        };
        let PlatformToWorkerMessage::ModelDownloadStart(start) = serde_json::from_str(&frame)?
        else {
            anyhow::bail!("expected ModelDownloadStart");
        };
        Ok(start.engine_id)
    }

    #[tokio::test]
    async fn http_llama_rejects_multiple_gguf_variants_before_enqueue_or_import()
    -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (gw, app, token) =
            http_fixture_with_upstream(dir.path(), Arc::new(StubUpstreamSource::sample())).await?;
        let (id, _peer) = enroll_and_connect_mock_worker(&gw, "single-gguf", true).await?;
        let base = format!("/api/v1/workers/{id}");
        let mut request = gguf_download("llama.cpp");
        request["files"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "file_key": "model-q4.gguf",
                "size_bytes": 2048,
                "checksum": { "kind": "sha256", "sha256": "b".repeat(64) },
                "candidate_urls": ["https://example.invalid/model-q4.gguf"]
            }));
        let downloads = format!("{base}/model-downloads");
        let (status, err) =
            send_json(&app, &token, "POST", &downloads, Some(request.clone())).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(err["code"], "invalid_input");
        let (status, jobs) = send_json(&app, &token, "GET", &downloads, None).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(jobs["data"], serde_json::json!([]));
        let (status, err) = send_json(&app, &token, "POST", &format!("{base}/models/import-local"), Some(serde_json::json!({
            "engine_id":"llama.cpp", "worker_model_id":"multi", "source_paths":["/mnt/model-q4.gguf", "/mnt/model-q8.gguf"]
        }))).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(err["code"], "invalid_input");
        request["engine_id"] = serde_json::json!("audio.cpp");
        let (status, audio) = send_json(&app, &token, "POST", &downloads, Some(request)).await?;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(audio["data"]["status"], "running");
        Ok(())
    }

    #[tokio::test]
    async fn http_offline_text_download_waits_for_compatible_worker_and_yields_to_audio()
    -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (gw, app, token) =
            http_fixture_with_upstream(dir.path(), Arc::new(StubUpstreamSource::sample())).await?;
        let (status, created) = send_json(
            &app,
            &token,
            "POST",
            "/api/v1/workers",
            Some(serde_json::json!({"name": "offline-download"})),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED);
        let id = created["data"]["worker"]["id"].as_str().unwrap();
        let downloads = format!("/api/v1/workers/{id}/model-downloads");
        let (status, text) = send_json(
            &app,
            &token,
            "POST",
            &downloads,
            Some(gguf_download("llama.cpp")),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(text["data"]["status"], "queued");
        let enrollment = created["data"]["enrollment_token"]["token"]
            .as_str()
            .unwrap();
        let (mut old, _handle) = enroll_and_connect(&gw, enrollment, "legacy-no-text").await?;
        let (status, audio) = send_json(
            &app,
            &token,
            "POST",
            &downloads,
            Some(gguf_download("audio.cpp")),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(audio["data"]["status"], "running");
        assert_eq!(next_download_engine(&mut old).await?.as_str(), "audio.cpp");
        let (status, jobs) = send_json(&app, &token, "GET", &downloads, None).await?;
        assert_eq!(status, StatusCode::OK);
        let text = jobs["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["id"] == text["data"]["id"])
            .unwrap();
        assert_eq!(text["status"], "queued");
        assert_eq!(text["retry_count"], 0);
        Ok(())
    }

    #[tokio::test]
    async fn http_reconnecting_legacy_worker_pauses_text_download_without_retrying_and_starts_audio()
    -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (gw, app, token) =
            http_fixture_with_upstream(dir.path(), Arc::new(StubUpstreamSource::sample())).await?;
        let (id, auth, mut modern) =
            enroll_and_connect_mock_worker_with_auth(&gw, "download-downgrade", true).await?;
        let downloads = format!("/api/v1/workers/{id}/model-downloads");
        let (status, text) = send_json(
            &app,
            &token,
            "POST",
            &downloads,
            Some(gguf_download("llama.cpp")),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(text["data"]["status"], "running");
        assert_eq!(
            next_download_engine(&mut modern).await?.as_str(),
            "llama.cpp"
        );
        let (status, audio) = send_json(
            &app,
            &token,
            "POST",
            &downloads,
            Some(gguf_download("audio.cpp")),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(audio["data"]["status"], "queued");
        let job_id = JobId::new(text["data"]["id"].as_str().unwrap());
        let mut events = gw.worker_connection_registry().subscribe_events();
        let progress = WorkerToPlatformMessage::ModelDownloadProgress(ModelDownloadProgress {
            job_id: job_id.clone(),
            stage: ModelDownloadStage::Downloading,
            downloaded_bytes: 1024,
            total_bytes: 4096,
            bytes_per_sec: None,
            selected_mirror: None,
            completed_files: None,
            total_files: None,
            current_file: None,
        });
        modern
            .sink
            .send(ControlFrame::Text(serde_json::to_string(&progress)?))
            .await?;
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let WorkerEvent::ModelDownload {
                    job_id: event_id,
                    progress: Some(_),
                    ..
                } = events.recv().await?
                    && event_id == job_id
                {
                    return Ok::<_, anyhow::Error>(());
                }
            }
        })
        .await??;
        drop(modern);
        let active = stravia_worker_contract::ActiveDownloadJobSnapshot {
            job_id: job_id.clone(),
            engine_id: WorkerEngineId::new("llama.cpp"),
            worker_model_id: WorkerModelId::new("q8"),
            state: stravia_worker_contract::DownloadJobState::Running,
            stage: Some(ModelDownloadStage::Downloading),
            downloaded_bytes: 1024,
            total_bytes: 4096,
            selected_mirror: None,
        };
        let (mut old, _handle) =
            connect_legacy_worker(&gw, auth, "downgraded", vec![active]).await?;
        let Some(ControlFrame::Text(frame)) =
            tokio::time::timeout(Duration::from_secs(3), old.source.recv()).await??
        else {
            anyhow::bail!("expected a pause frame for the incompatible download");
        };
        let PlatformToWorkerMessage::ModelDownloadPause(pause) = serde_json::from_str(&frame)?
        else {
            anyhow::bail!("expected ModelDownloadPause");
        };
        assert_eq!(pause.job_id, job_id);
        assert_eq!(next_download_engine(&mut old).await?.as_str(), "audio.cpp");
        let (status, jobs) = send_json(&app, &token, "GET", &downloads, None).await?;
        assert_eq!(status, StatusCode::OK);
        let text = jobs["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["id"] == text["data"]["id"])
            .unwrap();
        assert_eq!(text["status"], "paused");
        assert_eq!(text["error_code"], "worker_feature_unavailable");
        assert_eq!(text["retry_count"], 0);
        assert_eq!(text["downloaded_bytes"], 1024);
        let (status, resumed) = send_json(
            &app,
            &token,
            "POST",
            &format!("{downloads}/{}/resume", job_id.as_str()),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(resumed["data"]["status"], "queued");
        assert_eq!(resumed["data"]["downloaded_bytes"], 1024);
        Ok(())
    }

    #[tokio::test]
    async fn http_license_gate_secret_hygiene_serial_queue_and_reconnect_retry_cap()
    -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let upstream = Arc::new(StubUpstreamSource::sample());
        let (gw, app, token) = http_fixture_with_upstream(dir.path(), upstream).await?;

        // Store a gated HF token in encrypted hub credentials
        let secret_hf_token = "hf_super_secret_do_not_persist_998877";
        let (status, _) = send_json(
            &app,
            &token,
            "PUT",
            "/api/v1/workers/hub-credentials",
            Some(serde_json::json!({
                "hub": "huggingface",
                "token": secret_hf_token
            })),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);

        // Create two workers (w1 online, w2 pending) to verify cross-worker license sharing
        let (w1_id, w1_auth, mut w1_stream) =
            enroll_and_connect_mock_worker_with_auth(&gw, "dl-w1", true).await?;
        let (_, c2) = send_json(
            &app,
            &token,
            "POST",
            "/api/v1/workers",
            Some(serde_json::json!({ "name": "dl-w2" })),
        )
        .await?;
        let w2_id = c2["data"]["worker"]["id"].as_str().unwrap().to_owned();

        let gated_download_payload = serde_json::json!({
            "engine_id": "audio.cpp",
            "worker_model_id": "audiocpp/gated_nc_model",
            "model_source_key": "huggingface:org/gated-nc-model",
            "license_id": "CC-BY-NC-4.0",
            "license_class": "non_commercial",
            "license_url": "https://creativecommons.org/licenses/by-nc/4.0/",
            "gated": true,
            "hub": "huggingface",
            "files": [
                {
                    "file_key": "model.gguf",
                    "size_bytes": 5000000,
                    "checksum": { "kind": "sha256", "sha256": "deadbeef" },
                    "candidate_urls": ["https://huggingface.co/org/gated-nc-model/resolve/main/model.gguf"]
                }
            ]
        });

        // 1. Blocked by license gate -> 412 license_acceptance_required
        let (status, gate_err) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{w1_id}/model-downloads"),
            Some(gated_download_payload.clone()),
        )
        .await?;
        assert_eq!(status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(gate_err["code"], "license_acceptance_required");
        assert_eq!(gate_err["params"]["gated_token_configured"], true);

        let mut text_download = gated_download_payload.clone();
        text_download["engine_id"] = serde_json::json!("llama.cpp");
        let (status, gate_err) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{w1_id}/model-downloads"),
            Some(text_download.clone()),
        )
        .await?;
        assert_eq!(status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(gate_err["code"], "license_acceptance_required");

        // 2. Accept license on w1 -> unlocks BOTH w1 and w2 (instance-wide!)
        let (status, _) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{w1_id}/models/license-acceptances"),
            Some(serde_json::json!({
                "model_source_key": "huggingface:org/gated-nc-model",
                "license_id": "CC-BY-NC-4.0"
            })),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED);

        // w2 (different worker, offline) can enqueue immediately -> queued
        let (status, w2_job) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{w2_id}/model-downloads"),
            Some(gated_download_payload.clone()),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(w2_job["data"]["status"], "queued");
        let (status, text_job) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{w2_id}/model-downloads"),
            Some(text_download),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(text_job["data"]["engine_id"], "llama.cpp");
        assert_eq!(text_job["data"]["status"], "queued");

        // 3. w1 (online) enqueues Job 1 -> immediately transitions to `running` & dispatches ModelDownloadStart with transient gated token!
        let (status, job1) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{w1_id}/model-downloads"),
            Some(gated_download_payload.clone()),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED);
        let job1_id = job1["data"]["id"].as_str().unwrap().to_owned();
        assert_eq!(job1["data"]["status"], "running");

        // CRITICAL SECRET HYGIENE: inspect DB row `request_spec_json` -> ZERO secret token!
        let db_job1 = gw
            .storage
            .workers()
            .get_download_job(&job1_id)
            .await?
            .unwrap();
        let spec_str = serde_json::to_string(&db_job1.request_spec_json)?;
        assert!(!spec_str.contains(secret_hf_token));
        assert!(!spec_str.contains("gated_credential"));
        assert!(!spec_str.contains("hf_token"));

        // Verify WS frame received by w1 HAS transient gated_credential!
        let frame1 = tokio::time::timeout(Duration::from_secs(3), w1_stream.source.recv())
            .await??
            .expect("expected ModelDownloadStart frame");
        let ControlFrame::Text(txt1) = frame1 else {
            anyhow::bail!("expected text frame");
        };
        let msg1: PlatformToWorkerMessage = serde_json::from_str(&txt1)?;
        match msg1 {
            PlatformToWorkerMessage::ModelDownloadStart(start) => {
                assert_eq!(start.job_id.as_str(), job1_id);
                let cred = start
                    .gated_credential
                    .expect("gated repo must receive transient gated_credential");
                assert_eq!(cred.token.expose_secret(), secret_hf_token);
                assert_eq!(cred.allowed_official_hosts, vec!["huggingface.co"]);
            }
            other => anyhow::bail!("expected ModelDownloadStart, got {other:?}"),
        }

        // 4. Active download deduplication -> 409 resource_in_use
        let (status, dup_err) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{w1_id}/model-downloads"),
            Some(gated_download_payload),
        )
        .await?;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(dup_err["code"], "resource_in_use");

        // 5. Enqueue Job 2 (commercial model) on w1 -> stays `queued` while Job 1 is `running`!
        let (status, job2) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{w1_id}/model-downloads"),
            Some(serde_json::json!({
                "engine_id": "audio.cpp",
                "worker_model_id": "audiocpp/kokoro_second",
                "license_id": "Apache-2.0",
                "license_class": "commercial_allowed",
                "files": [
                    {
                        "file_key": "kokoro.gguf",
                        "size_bytes": 1000000,
                        "checksum": { "kind": "sha256", "sha256": "cafebabe" }
                    }
                ]
            })),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED);
        let job2_id = job2["data"]["id"].as_str().unwrap().to_owned();
        assert_eq!(job2["data"]["status"], "queued");

        // 6. Pause Job 1 -> Job 1 becomes `paused` AND Job 2 auto-starts (`running`)!
        let (status, paused1) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{w1_id}/model-downloads/{job1_id}/pause"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(paused1["data"]["status"], "paused");

        let db_job2 = gw
            .storage
            .workers()
            .get_download_job(&job2_id)
            .await?
            .unwrap();
        assert_eq!(
            db_job2.status,
            stravia_worker::WorkerDownloadJobStatus::Running
        );

        // Drain ModelDownloadPause(job1) and ModelDownloadStart(job2)
        let _ = tokio::time::timeout(Duration::from_secs(2), w1_stream.source.recv()).await??;
        let frame2 = tokio::time::timeout(Duration::from_secs(2), w1_stream.source.recv())
            .await??
            .expect("expected ModelDownloadStart for job2");
        if let ControlFrame::Text(txt2) = frame2 {
            let msg2: PlatformToWorkerMessage = serde_json::from_str(&txt2)?;
            match msg2 {
                PlatformToWorkerMessage::ModelDownloadStart(start) => {
                    assert_eq!(start.job_id.as_str(), job2_id);
                    assert!(
                        start.gated_credential.is_none(),
                        "non-gated repo must NOT receive gated_credential"
                    );
                }
                other => anyhow::bail!("expected ModelDownloadStart(job2), got {other:?}"),
            }
        }

        // 7. Reconnect deduplication + crash-restart auto-resume + 5-failure retry cap on Job 2
        // While Worker still reports job2 active, online reconciliation must NOT burn a retry.
        gw.worker_download_scheduler()
            .handle_worker_online(&w1_id)
            .await?;
        let unchanged = gw
            .storage
            .workers()
            .get_download_job(&job2_id)
            .await?
            .unwrap();
        assert_eq!(unchanged.retry_count, 0);

        // Now simulate 4 real Worker restarts where `Hello.active_download_jobs` is empty.
        for expected_retry in 1..=4u32 {
            drop(w1_stream);
            w1_stream = connect_mock_worker_session(
                &gw,
                w1_auth.clone(),
                "dl-w1",
                true,
                &format!("rt-dl-w1-restart-{expected_retry}"),
            )
            .await?;
            // Worker receives auto-resume ModelDownloadStart from the scheduler event loop
            let resumed_frame =
                tokio::time::timeout(Duration::from_secs(3), w1_stream.source.recv())
                    .await??
                    .expect("expected auto-resume ModelDownloadStart for job2");
            let ControlFrame::Text(resumed_txt) = resumed_frame else {
                anyhow::bail!("expected text ModelDownloadStart on reconnect {expected_retry}");
            };
            let resumed_msg: PlatformToWorkerMessage = serde_json::from_str(&resumed_txt)?;
            match resumed_msg {
                PlatformToWorkerMessage::ModelDownloadStart(start) => {
                    assert_eq!(start.job_id.as_str(), job2_id);
                }
                other => anyhow::bail!("expected ModelDownloadStart(job2), got {other:?}"),
            }
            let j = gw
                .storage
                .workers()
                .get_download_job(&job2_id)
                .await?
                .unwrap();
            assert_eq!(j.status, stravia_worker::WorkerDownloadJobStatus::Running);
            assert_eq!(j.retry_count, expected_retry);
        }

        // 5th consecutive crash-restart -> transitions to `failed` (preserving .part for manual retry)
        drop(w1_stream);
        let _w1_stream_final =
            connect_mock_worker_session(&gw, w1_auth.clone(), "dl-w1", true, "rt-dl-w1-restart-5")
                .await?;
        let failed_j2 = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let job = gw
                    .storage
                    .workers()
                    .get_download_job(&job2_id)
                    .await?
                    .unwrap();
                if job.status == stravia_worker::WorkerDownloadJobStatus::Failed {
                    return anyhow::Ok(job);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        assert_eq!(
            failed_j2.status,
            stravia_worker::WorkerDownloadJobStatus::Failed
        );
        assert_eq!(failed_j2.retry_count, 5);
        assert_eq!(
            failed_j2.error_code.as_deref(),
            Some("max_retries_exceeded")
        );

        // 8. Manual retry re-enqueues & starts Job 2 again!
        let (status, retried) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{w1_id}/model-downloads/{job2_id}/retry"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(retried["data"]["status"], "running");

        // 9. Cancel Job 2 -> cancelled, then Resume Job 1 -> running
        let (status, cancelled2) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{w1_id}/model-downloads/{job2_id}/cancel"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cancelled2["data"]["status"], "cancelled");

        let (status, resumed1) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{w1_id}/model-downloads/{job1_id}/resume"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(resumed1["data"]["status"], "running");

        Ok(())
    }

    #[tokio::test]
    async fn http_worker_telemetry_history_windows_stitching_and_retention() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (gw, app, token) = http_fixture(dir.path(), None).await?;

        // Create worker and enroll + connect (Hello records an initial sample into memory ring & pending bucket).
        let (status, created) = send_json(
            &app,
            &token,
            "POST",
            "/api/v1/workers",
            Some(serde_json::json!({ "name": "gpu-telemetry-node" })),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED);
        let worker_id = created["data"]["worker"]["id"]
            .as_str()
            .expect("worker id")
            .to_owned();
        let enroll_token = created["data"]["enrollment_token"]["token"]
            .as_str()
            .expect("enrollment token")
            .to_owned();

        let (mut client_stream, server_handle) =
            enroll_and_connect(&gw, &enroll_token, "rt-telemetry-1").await?;

        let gib = 1024 * 1024 * 1024_u64;
        // Send a Heartbeat with concrete GPU telemetry and a subsequent CapacityUpdate burst peak.
        let hb = WorkerToPlatformMessage::Heartbeat(stravia_worker_contract::Heartbeat {
            seq: 1,
            telemetry: Some(stravia_worker_contract::TelemetrySnapshot {
                gpu_devices: vec![stravia_worker_contract::GpuDeviceTelemetry {
                    device_id: DeviceId::new("gpu-0"),
                    used_vram_bytes: 10 * gib,
                    free_vram_bytes: 6 * gib,
                    utilization_percent: Some(72),
                    temperature_celsius: Some(68),
                }],
                available_memory_bytes: Some(12 * gib),
                runtime_root_available_bytes: Some(200 * gib),
                active_tasks: 1,
                queued_tasks: 0,
                active_downloads: 0,
            }),
        });
        client_stream
            .sink
            .send(ControlFrame::Text(serde_json::to_string(&hb)?))
            .await?;

        let cap =
            WorkerToPlatformMessage::CapacityUpdate(stravia_worker_contract::CapacityUpdate {
                seq: 1,
                capability_slots: vec![CapabilitySlot {
                    capability: WorkerCapability::Tts,
                    engine_id: None,
                    total_slots: 4,
                    used_slots: 4,
                    available_slots: 0,
                    loaded_models: vec![],
                }],
            });
        client_stream
            .sink
            .send(ControlFrame::Text(serde_json::to_string(&cap)?))
            .await?;

        // Wait until registry observes both heartbeat and capacity peak.
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let mem = gw
                    .worker_connection_registry()
                    .worker_telemetry_memory_state(&worker_id);
                if mem
                    .pending_bucket
                    .as_ref()
                    .is_some_and(|b| b.gpu_utilization_sample_count >= 1 && b.slots_used_max == 4)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;

        // Seed older persisted DB buckets:
        // - 20m ago (inside 1h window, before ring)
        // - 3h ago (outside 1h, inside 6h)
        // - 8d ago (older than 7d + 1h grace -> swept by retention)
        let now_ms = chrono::Utc::now().timestamp_millis();
        let current_min_ms =
            stravia_worker::floor_bucket_start_ms(now_ms, stravia_worker::TELEMETRY_BUCKET_MS);
        let b_20m = stravia_worker::WorkerTelemetryBucketRecord {
            worker_id: worker_id.clone(),
            bucket_start_ms: current_min_ms - 20 * 60_000,
            sample_count: 4,
            vram_total_bytes: Some(16 * gib),
            vram_used_bytes_sum: Some(32 * gib),
            vram_used_bytes_max: Some(9 * gib),
            vram_sample_count: 4,
            gpu_utilization_percent_sum: Some(200.0),
            gpu_utilization_percent_max: Some(65.0),
            gpu_utilization_sample_count: 4,
            gpu_temperature_celsius_sum: Some(240.0),
            gpu_temperature_celsius_max: Some(63.0),
            gpu_temperature_sample_count: 4,
            ram_total_bytes: Some(32 * gib),
            ram_used_bytes_sum: Some(48 * gib),
            ram_used_bytes_max: Some(14 * gib),
            ram_sample_count: 4,
            cpu_utilization_percent_sum: None,
            cpu_utilization_percent_max: None,
            cpu_utilization_sample_count: 0,
            disk_total_bytes: Some(500 * gib),
            disk_available_bytes_min: Some(250 * gib),
            slots_total_max: 4,
            slots_used_sum: 4,
            slots_used_max: 2,
            active_tasks_sum: 4,
            active_tasks_max: 2,
            queued_tasks_sum: 0,
            queued_tasks_max: 0,
            active_downloads_max: 0,
            updated_at: current_min_ms - 20 * 60_000 + 45_000,
            gpu_devices: Vec::new(),
        };
        let b_3h = stravia_worker::WorkerTelemetryBucketRecord {
            bucket_start_ms: current_min_ms - 180 * 60_000,
            updated_at: current_min_ms - 180 * 60_000 + 45_000,
            ..b_20m.clone()
        };
        let b_8d = stravia_worker::WorkerTelemetryBucketRecord {
            bucket_start_ms: current_min_ms - 8 * 24 * 3_600_000,
            updated_at: current_min_ms - 8 * 24 * 3_600_000 + 45_000,
            ..b_20m.clone()
        };
        for bucket in [&b_20m, &b_3h, &b_8d] {
            gw.storage
                .workers()
                .upsert_worker_telemetry_bucket(bucket)
                .await?;
        }

        // Default window = 1h -> stitches DB 20m-ago bucket + live ring samples; excludes 3h-ago bucket.
        let (status, h1) = send_json(
            &app,
            &token,
            "GET",
            &format!("/api/v1/workers/{worker_id}/telemetry/history"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        let d1 = &h1["data"];
        assert_eq!(d1["window"], "1h");
        assert_eq!(d1["has_gpu"], true);
        assert_eq!(d1["gpu_count"], 1);
        assert_eq!(d1["has_cpu_utilization"], false);
        assert_eq!(d1["retention_days"], 7);
        let p1 = d1["points"].as_array().expect("1h points array");
        assert!(
            p1.len() >= 3,
            "expected stitched DB + Hello + Heartbeat points, got {p1:?}"
        );
        assert_eq!(p1[0]["resolution"], "1m");
        assert_eq!(p1[0]["timestamp_ms"], b_20m.bucket_start_ms);
        assert_eq!(p1.last().unwrap()["resolution"], "15s");
        assert_eq!(p1.last().unwrap()["gpu_utilization_percent_avg"], 72.0);
        assert_eq!(p1.last().unwrap()["slots_used_max"], 4);

        // 6h window -> includes 3h-ago bucket + 20m-ago bucket + live pending minute rolled into 5m buckets.
        let (status, h6) = send_json(
            &app,
            &token,
            "GET",
            &format!("/api/v1/workers/{worker_id}/telemetry/history?window=6h"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        let p6 = h6["data"]["points"].as_array().expect("6h points");
        assert_eq!(p6.len(), 3);
        assert!(p6.iter().all(|p| p["resolution"] == "5m"));
        // Latest bucket preserved CapacityUpdate peak (slots_used_max = 4) without skewing GPU avg (72%).
        let latest6 = p6.last().unwrap();
        assert_eq!(latest6["slots_used_max"], 4);
        assert_eq!(latest6["gpu_utilization_percent_avg"], 72.0);

        // Invalid window -> 400; missing worker -> 404.
        let (status, _) = send_json(
            &app,
            &token,
            "GET",
            &format!("/api/v1/workers/{worker_id}/telemetry/history?window=90d"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _) = send_json(
            &app,
            &token,
            "GET",
            "/api/v1/workers/wrk_missing/telemetry/history?window=1h",
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Retention sweep removes the 8-day-old bucket while preserving 3h and 20m buckets.
        gw.run_retention_worker_sweep_at(now_ms).await?;
        let remaining = gw
            .storage
            .workers()
            .list_worker_telemetry_buckets(&worker_id, 0, i64::MAX)
            .await?;
        assert!(
            remaining
                .iter()
                .all(|b| b.bucket_start_ms != b_8d.bucket_start_ms)
        );
        assert!(
            remaining
                .iter()
                .any(|b| b.bucket_start_ms == b_3h.bucket_start_ms)
        );

        // Clean disconnect flushes pending bucket to DB.
        drop(client_stream);
        let _ = server_handle.await;
        let after_disconnect = gw
            .storage
            .workers()
            .list_worker_telemetry_buckets(
                &worker_id,
                current_min_ms - 60_000,
                current_min_ms + 60_000,
            )
            .await?;
        assert!(
            !after_disconnect.is_empty(),
            "disconnect must flush active pending telemetry bucket to storage"
        );

        Ok(())
    }
}
