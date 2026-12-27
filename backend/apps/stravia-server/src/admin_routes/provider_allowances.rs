use super::providers::schema::*;
use super::providers::{Access, authorize};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde::Deserialize;
use stravia_admin::GatewayAdminExt;
use stravia_admin::identity::AdminAction;
use stravia_admin::provider_allowance::{
    ProviderAllowanceGuardError, ProviderAllowanceLookup, ProviderAllowanceResetError,
    ProviderAllowanceResetRequest,
};
use stravia_api_contract::ErrorEnvelope;
use stravia_core::Gateway;

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ReplaceProviderAllowanceGuards {
    keys: Vec<String>,
}

#[utoipa::path(put,path="/provider-allowances/{provider_id}/guards",operation_id="provider_allowance_guards",
    extensions(("x-stravia-domain-errors" = json!(["PROVIDER_ALLOWANCE_GUARDS_INVALID", "PROVIDER_ALLOWANCE_GUARDS_SAVE_FAILED"]))),
    tag="provider",
params(("provider_id"=String,Path)),request_body=ReplaceProviderAllowanceGuards,
responses((status=200,description="Provider allowance guards",body=GuardResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn replace_provider_allowance_guards(
    access: Access,
    State(gateway): State<Gateway>,
    Path(provider_id): Path<String>,
    Json(input): Json<ReplaceProviderAllowanceGuards>,
) -> impl IntoResponse {
    if let Err(error) = authorize(&access, AdminAction::Write, Some(&provider_id)).await {
        return super::err(error);
    }
    match gateway
        .admin()
        .replace_provider_allowance_guards(&provider_id, input.keys)
        .await
    {
        Ok(Some(update)) => Json(serde_json::json!({ "data": update })).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": "provider not found",
                "code": "PROVIDER_NOT_FOUND",
            })),
        )
            .into_response(),
        Err(error) if error.is::<stravia_admin::OperationCommitted>() => super::err(error),
        Err(error)
            if error
                .downcast_ref::<ProviderAllowanceGuardError>()
                .is_some() =>
        {
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": error.to_string(),
                    "code": "PROVIDER_ALLOWANCE_GUARDS_INVALID",
                })),
            )
                .into_response()
        }
        Err(error) => {
            tracing::error!(provider_id, %error, "Failed to replace provider allowance guards");
            internal_error(
                "PROVIDER_ALLOWANCE_GUARDS_SAVE_FAILED",
                "failed to save provider allowance guards",
            )
        }
    }
}

#[utoipa::path(get,path="/provider-allowances",operation_id="provider_allowance_list",tag="provider",

responses((status=200,description="Provider allowance list",body=AllowanceList),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn list_provider_allowances(
    access: Access,
    State(gateway): State<Gateway>,
) -> impl IntoResponse {
    if let Err(error) = authorize(&access, AdminAction::Read, None).await {
        return super::err(error);
    }
    match gateway.admin().list_provider_allowance_targets().await {
        Ok(targets) => Json(serde_json::json!({ "data": {"items":targets,"total":targets.len()} }))
            .into_response(),
        Err(error) => {
            tracing::error!(error = %error, "Failed to list provider allowances");
            internal_error(
                "PROVIDER_ALLOWANCE_LOAD_FAILED",
                "failed to load provider allowances",
            )
        }
    }
}

#[utoipa::path(get,path="/provider-allowances/{provider_id}",operation_id="provider_allowance_get",tag="provider",
params(("provider_id"=String,Path)),
responses((status=200,description="Provider allowance get",body=AllowanceRead),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn get_provider_allowance(
    access: Access,
    State(gateway): State<Gateway>,
    Path(provider_id): Path<String>,
) -> impl IntoResponse {
    if let Err(error) = authorize(&access, AdminAction::Read, Some(&provider_id)).await {
        return super::err(error);
    }
    match gateway
        .admin()
        .lookup_provider_allowance(&provider_id)
        .await
    {
        Ok(ProviderAllowanceLookup::Snapshot(snapshot)) => {
            Json(serde_json::json!({ "data": snapshot })).into_response()
        }
        Ok(ProviderAllowanceLookup::Uncached) => {
            Json(serde_json::json!({ "data": serde_json::Value::Null })).into_response()
        }
        Ok(ProviderAllowanceLookup::Unavailable) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": "provider allowance is unavailable",
                "code": "PROVIDER_ALLOWANCE_UNAVAILABLE",
            })),
        )
            .into_response(),
        Err(error) => {
            tracing::error!(
                provider_id,
                error = %error,
                "Failed to load provider allowance"
            );
            internal_error(
                "PROVIDER_ALLOWANCE_LOAD_FAILED",
                "failed to load provider allowance",
            )
        }
    }
}

#[utoipa::path(post,path="/provider-allowances/{provider_id}/refresh",operation_id="provider_allowance_refresh",
    extensions(("x-stravia-domain-errors" = json!(["PROVIDER_ALLOWANCE_REFRESH_FAILED"]))),
    tag="provider",
params(("provider_id"=String,Path)),
responses((status=200,description="Provider allowance refresh",body=AllowanceRefresh),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn refresh_provider_allowance(
    access: Access,
    State(gateway): State<Gateway>,
    Path(provider_id): Path<String>,
) -> impl IntoResponse {
    if let Err(error) = authorize(&access, AdminAction::Write, Some(&provider_id)).await {
        return super::err(error);
    }
    match gateway
        .admin()
        .manually_refresh_provider_allowance(&provider_id)
        .await
    {
        Ok(Some(snapshot)) => Json(serde_json::json!({ "data": snapshot })).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": "provider allowance is unavailable",
                "code": "PROVIDER_ALLOWANCE_UNAVAILABLE",
            })),
        )
            .into_response(),
        Err(error) if error.is::<stravia_admin::OperationCommitted>() => super::err(error),
        Err(error) => {
            tracing::error!(
                provider_id,
                error = %error,
                "Failed to refresh provider allowance"
            );
            internal_error(
                "PROVIDER_ALLOWANCE_REFRESH_FAILED",
                "failed to refresh provider allowance",
            )
        }
    }
}

#[utoipa::path(post,path="/provider-allowances/{provider_id}/reset",operation_id="provider_allowance_reset",
    extensions(("x-stravia-domain-errors" = json!(["PROVIDER_ALLOWANCE_RESET_UNKNOWN_REQUEST", "PROVIDER_ALLOWANCE_RESET_FAILED"]))),
    tag="provider",
params(("provider_id"=String,Path)),request_body=AllowanceReset,
responses((status=200,description="Provider allowance reset",body=AllowanceResetResult),(status=409,description="Previous reset outcome unknown",body=ErrorEnvelope),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn reset_provider_allowance(
    access: Access,
    State(gateway): State<Gateway>,
    Path(provider_id): Path<String>,
    Json(input): Json<ProviderAllowanceResetRequest>,
) -> impl IntoResponse {
    if let Err(error) = authorize(&access, AdminAction::Write, Some(&provider_id)).await {
        return super::err(error);
    }
    match gateway
        .admin()
        .reset_provider_allowance(&provider_id, input)
        .await
    {
        Ok(result) => Json(serde_json::json!({ "data": result })).into_response(),
        Err(error) => {
            if matches!(
                error.downcast_ref::<ProviderAllowanceResetError>(),
                Some(ProviderAllowanceResetError::UnknownRequest)
            ) {
                return (StatusCode::CONFLICT, Json(serde_json::json!({
                    "commit_state":"unknown","retryable":false,
                    "message": "This process cannot confirm the previous reset outcome. Review upstream Usage before taking further action.",
                    "code": "PROVIDER_ALLOWANCE_RESET_UNKNOWN_REQUEST",
                }))).into_response();
            }
            tracing::error!(provider_id, %error, "Failed to reset provider allowance");
            internal_error(
                "PROVIDER_ALLOWANCE_RESET_FAILED",
                "failed to reset provider allowance",
            )
        }
    }
}

fn internal_error(code: &'static str, message: &'static str) -> axum::response::Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(serde_json::json!({
            "error": message,
            "code": code,
        })),
    )
        .into_response()
}
