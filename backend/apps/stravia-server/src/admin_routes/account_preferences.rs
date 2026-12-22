use super::*;
use axum::extract::DefaultBodyLimit;
use axum::response::Response;
use stravia_admin::GatewayAdminExt;
use stravia_admin::account_preferences::{PreferenceError, PreferenceUpdate, REQUEST_LIMIT};
use stravia_admin::identity::AdminPrincipal;

/// Authenticated account routes. Only the write endpoint accepts base64 uploads.
pub(super) fn routes() -> super::FixedRoutes {
    super::FixedRoutes::default()
        .route("/account/preferences", get(preferences))
        .route(
            "/account/preferences",
            put(update).layer(DefaultBodyLimit::max(REQUEST_LIMIT)),
        )
        .route("/account/preferences/background", get(background))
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
                PreferenceError::Internal(cause) => {
                    tracing::error!(?cause, "account preferences operation failed");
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
