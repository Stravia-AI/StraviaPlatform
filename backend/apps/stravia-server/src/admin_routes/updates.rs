use axum::http::StatusCode;
use stravia_admin::GatewayAdminExt;
use stravia_admin::updates::{UpdateChannel, UpdateCheckMode};

use super::*;

pub(super) async fn get_updates(State(gw): State<Gateway>) -> impl IntoResponse {
    match gw.admin().get_update_status().await {
        Ok(status) => Json(serde_json::json!({ "data": status })).into_response(),
        Err(error) => update_error(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

#[derive(Deserialize)]
pub(super) struct UpdateNotesQuery {
    version: Option<String>,
}

pub(super) async fn get_update_notes(
    State(gw): State<Gateway>,
    Query(query): Query<UpdateNotesQuery>,
) -> impl IntoResponse {
    match gw
        .admin()
        .get_update_release_notes(query.version.as_deref())
        .await
    {
        Ok(notes) => Json(serde_json::json!({ "data": notes })).into_response(),
        Err(error) => {
            let status = match error.code {
                "UPDATE_VERSION_INVALID" => StatusCode::BAD_REQUEST,
                "UPDATE_NOTES_UNAVAILABLE" => StatusCode::NOT_FOUND,
                "UPDATE_CHECK_DISABLED" | "UPDATE_SOURCE_INVALID" => {
                    StatusCode::SERVICE_UNAVAILABLE
                }
                _ => StatusCode::BAD_GATEWAY,
            };
            (
                status,
                Json(serde_json::json!({
                    "code": error.code,
                    "error": error.message,
                })),
            )
                .into_response()
        }
    }
}

#[derive(Deserialize)]
pub(super) struct CheckUpdatesBody {
    mode: UpdateCheckMode,
}

pub(super) async fn check_updates(
    State(gw): State<Gateway>,
    Json(body): Json<CheckUpdatesBody>,
) -> impl IntoResponse {
    match gw.admin().check_for_updates(body.mode).await {
        Ok(status) => Json(serde_json::json!({ "data": status })).into_response(),
        Err(error) => update_error(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

#[derive(Deserialize)]
pub(super) struct UpdateChannelBody {
    channel: UpdateChannel,
}

pub(super) async fn set_update_channel(
    State(gw): State<Gateway>,
    Json(body): Json<UpdateChannelBody>,
) -> impl IntoResponse {
    match gw.admin().set_update_channel(body.channel).await {
        Ok(status) => Json(serde_json::json!({ "data": status })).into_response(),
        Err(error) => update_error(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

#[derive(Deserialize)]
pub(super) struct SkippedVersionBody {
    version: Option<String>,
}

pub(super) async fn set_skipped_update_version(
    State(gw): State<Gateway>,
    Json(body): Json<SkippedVersionBody>,
) -> impl IntoResponse {
    match gw
        .admin()
        .set_skipped_update_version(body.version.as_deref())
        .await
    {
        Ok(status) => Json(serde_json::json!({ "data": status })).into_response(),
        Err(error) => update_error(StatusCode::BAD_REQUEST, error),
    }
}

fn update_error(status: StatusCode, error: anyhow::Error) -> axum::response::Response {
    (
        status,
        Json(serde_json::json!({
            "code": "UPDATE_STATE_UNAVAILABLE",
            "error": error.to_string(),
        })),
    )
        .into_response()
}
