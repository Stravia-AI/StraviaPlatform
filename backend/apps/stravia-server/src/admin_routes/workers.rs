mod components;
mod events;
mod model_schema;
mod models;
mod nodes;
mod schema;
#[cfg(test)]
mod tests;
#[path = "../../../worker_redaction.rs"]
mod worker_redaction;

use axum::Extension;
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use stravia_admin::identity::{
    AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef, AuthorizationDenied,
};
use stravia_admin::workers::WorkerAdminError;
use stravia_api_contract::{
    Action, ErrorEnvelope, ExecutableTask, Guard, Idempotency, OperationMeta, Permission, TaskSpec,
};

use super::status::{err, resource_in_use_response};
use crate::operations::OperationRegistry;
use components::*;
use events::*;
use models::*;
use nodes::*;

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
