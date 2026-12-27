use super::*;
use axum::extract::DefaultBodyLimit;
use axum::response::Response;
use stravia_admin::GatewayAdminExt;
use stravia_admin::account_preferences::{PreferenceError, PreferenceUpdate, REQUEST_LIMIT};
use stravia_admin::identity::AdminPrincipal;

use crate::operations::OperationRegistry;
use stravia_api_contract::{
    Action, ErrorEnvelope, ExecutableTask, Guard, Idempotency, OperationMeta, Permission, TaskSpec,
};
use utoipa_axum::routes;
pub(super) mod schema;
use schema::*;

pub(super) fn operations() -> OperationRegistry {
    let mut preferences = routes!(preferences, update);
    preferences.2 = preferences.2.layer(DefaultBodyLimit::max(REQUEST_LIMIT));
    let mut registry = OperationRegistry::default()
        .routes(preferences)
        .and_then(|r| r.routes(routes!(background)))
        .and_then(|r| r.routes(routes!(money::get_currency, money::put_currency)))
        .and_then(|r| r.routes(routes!(money::preview_spend_reset)))
        .and_then(|r| r.routes(routes!(money::get_user_spend, money::put_user_spend)))
        .and_then(|r| r.routes(routes!(money::reset_user_spend)))
        .and_then(|r| r.routes(routes!(api_keys::get_user_rpm, api_keys::put_user_rpm)))
        .expect("invalid account operations");
    let operation = |operation_id, command, permissions, guard| OperationMeta {
        operation_id,
        command,
        permissions,
        guard,
        sources: &[],
        secret_output: false,
        dry_run: false,
        idempotency: if guard == Guard::Direct {
            Idempotency::Idempotent
        } else {
            Idempotency::None
        },
    };
    registry.operations = vec![
        operation(
            "currency_get",
            &["currency", "get"],
            &[Permission {
                resource: "currency",
                action: Action::Read,
            }],
            Guard::Direct,
        ),
        operation(
            "currency_set",
            &["currency", "set"],
            &[Permission {
                resource: "currency",
                action: Action::Write,
            }],
            Guard::Confirm,
        ),
        operation(
            "account_preferences_get",
            &["account", "preferences"],
            &[Permission {
                resource: "account_preferences",
                action: Action::Read,
            }],
            Guard::Direct,
        ),
        operation(
            "account_preferences_update",
            &["account", "set-preferences"],
            &[Permission {
                resource: "account_preferences",
                action: Action::Write,
            }],
            Guard::Confirm,
        ),
        operation(
            "account_background_get",
            &["account", "background"],
            &[Permission {
                resource: "account_preferences",
                action: Action::Read,
            }],
            Guard::Direct,
        ),
        operation(
            "spend_preview",
            &["spend", "preview"],
            &[Permission {
                resource: "spend",
                action: Action::Read,
            }],
            Guard::Direct,
        ),
        operation(
            "user_quota_spend_get",
            &["quota", "spend"],
            &[Permission {
                resource: "user_quota",
                action: Action::Read,
            }],
            Guard::Direct,
        ),
        operation(
            "user_quota_spend_update",
            &["quota", "set-spend"],
            &[
                Permission {
                    resource: "user_quota",
                    action: Action::Write,
                },
                Permission {
                    resource: "user_quota",
                    action: Action::ManageSecurity,
                },
            ],
            Guard::Confirm,
        ),
        operation(
            "user_quota_spend_reset",
            &["quota", "reset-spend"],
            &[
                Permission {
                    resource: "user_quota",
                    action: Action::Write,
                },
                Permission {
                    resource: "user_quota",
                    action: Action::ManageSecurity,
                },
            ],
            Guard::Confirm,
        ),
        operation(
            "user_quota_rpm_get",
            &["quota", "rpm"],
            &[Permission {
                resource: "user_quota",
                action: Action::Read,
            }],
            Guard::Direct,
        ),
        operation(
            "user_quota_rpm_update",
            &["quota", "set-rpm"],
            &[
                Permission {
                    resource: "user_quota",
                    action: Action::Write,
                },
                Permission {
                    resource: "user_quota",
                    action: Action::ManageSecurity,
                },
            ],
            Guard::Confirm,
        ),
    ];
    registry.tasks.extend([
        TaskSpec::Executable(ExecutableTask {
            command: &["currency", "configure"],
            operations: &["currency_get", "currency_set"],
        }),
        TaskSpec::Executable(ExecutableTask {
            command: &["account", "appearance"],
            operations: &[
                "account_preferences_get",
                "account_preferences_update",
                "account_background_get",
            ],
        }),
        TaskSpec::Executable(ExecutableTask {
            command: &["quota", "manage-spend"],
            operations: &[
                "spend_preview",
                "user_quota_spend_get",
                "user_quota_spend_update",
                "user_quota_spend_reset",
            ],
        }),
        TaskSpec::Executable(ExecutableTask {
            command: &["quota", "manage-rpm"],
            operations: &["user_quota_rpm_get", "user_quota_rpm_update"],
        }),
    ]);
    registry
}

#[derive(serde::Serialize)]
struct Data<T> {
    data: T,
}

fn response<T: serde::Serialize>(result: Result<T, PreferenceError>) -> Response {
    match result {
        Ok(payload) => (
            [(header::CACHE_CONTROL, "private, no-store")],
            Json(payload),
        )
            .into_response(),
        Err(error) => {
            let status = match &error {
                PreferenceError::Owner => StatusCode::FORBIDDEN,
                PreferenceError::Conflict => StatusCode::CONFLICT,
                PreferenceError::Invalid(_) => StatusCode::BAD_REQUEST,
                PreferenceError::Internal(_) => {
                    tracing::error!("account preferences operation failed");
                    StatusCode::INTERNAL_SERVER_ERROR
                }
            };
            (
                status,
                Json(serde_json::json!({ "error": error.to_string() })),
            )
                .into_response()
        }
    }
}

#[utoipa::path(get,path="/account/preferences",operation_id="account_preferences_get",tag="account",
responses((status=200,description="account preferences",body=PreferencesResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn preferences(
    State(gw): State<Gateway>,
    Extension(principal): Extension<AdminPrincipal>,
) -> Response {
    response(
        gw.admin()
            .account_preferences(&principal)
            .await
            .map(|data| Data { data }),
    )
}

#[utoipa::path(get,path="/account/preferences/background",operation_id="account_background_get",
    extensions(("x-stravia-domain-errors" = json!(["HTTP_409"]))),
    tag="account",
responses((status=200,description="account background",body=BackgroundResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn background(
    State(gw): State<Gateway>,
    Extension(principal): Extension<AdminPrincipal>,
) -> Response {
    response(
        gw.admin()
            .account_background(&principal)
            .await
            .map(|data| Data { data }),
    )
}

#[utoipa::path(put,path="/account/preferences",operation_id="account_preferences_update",tag="account",request_body=PreferencesPatch,
responses((status=200,description="account set-preferences",body=PreferencesSaved),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn update(
    State(gw): State<Gateway>,
    Extension(principal): Extension<AdminPrincipal>,
    Json(patch): Json<PreferenceUpdate>,
) -> Response {
    response(
        gw.admin()
            .update_account_preferences(&principal, patch)
            .await
            .map(|()| serde_json::json!({ "ok": true })),
    )
}
