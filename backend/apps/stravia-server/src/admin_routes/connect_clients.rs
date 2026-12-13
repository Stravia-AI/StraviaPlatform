use axum::{Json, extract::State, http::StatusCode, response::IntoResponse};
use stravia_admin::GatewayAdminExt;
use stravia_core::Gateway;
use stravia_core::connect_client_apply::{ConnectClientApplyInput, preview_connect_client_apply};

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct OmpOptionsRequest {
    api_key: String,
}

/// 只读查询所选 Key 的候选，不使用管理员本人的模型范围。
pub(super) async fn omp_options_handler(
    State(gw): State<Gateway>,
    Json(input): Json<OmpOptionsRequest>,
) -> axum::response::Response {
    match gw.admin().omp_options(input.api_key).await {
        Ok(options) => Json(serde_json::json!({"data":options})).into_response(),
        Err(error) => {
            // 401 专用于管理会话失效；不能因所选客户端 Key 过期而登出管理员。
            let status = if error.http_status().is_client_error() {
                StatusCode::BAD_REQUEST
            } else {
                error.http_status()
            };
            (
                status,
                Json(serde_json::json!({"code":error.stable_code(),"error":error.message()})),
            )
                .into_response()
        }
    }
}

pub(super) async fn preview_connect_client_handler(
    State(gw): State<Gateway>,
    Json(mut input): Json<ConnectClientApplyInput>,
) -> axum::response::Response {
    match gw
        .admin()
        .prepare_connect_client(&mut input, false)
        .await
        .and_then(|()| preview_connect_client_apply(&input))
    {
        Ok(plan) => (
            [(axum::http::header::CACHE_CONTROL, "no-store")],
            Json(serde_json::json!({ "data": plan })),
        )
            .into_response(),
        Err(error) => (
            if error.code == "options_unavailable" {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::BAD_REQUEST
            },
            Json(serde_json::json!({
                "code": error.code,
                "error": error.message,
                "params": { "path": error.path },
            })),
        )
            .into_response(),
    }
}
