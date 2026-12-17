use axum::{
    Extension, Json,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use stravia_admin::GatewayAdminExt;
use stravia_core::Gateway;
use stravia_core::connect_client_apply::{ConnectClientApplyInput, preview_connect_client_apply};

use super::observations::apply_download_safety_headers;
use crate::admin_entry::{RequestOrigin, canonical_origin};

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PromptRequest {
    project_id: String,
    key_id: String,
    input: ConnectClientApplyInput,
}

/// 管理端确认复制时签发；只允许当前入口，桌面端使用本机服务地址。
pub(super) async fn issue_prompt(
    State(gw): State<Gateway>,
    origin: Option<Extension<RequestOrigin>>,
    Json(request): Json<PromptRequest>,
) -> Response {
    let host = &request.input.host;
    // 入口还要嵌入单引号包裹的 Bash / PowerShell URL，限制为常规主机、IPv4 或 IPv6。
    if !host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-._:/[]".contains(&b))
        || canonical_origin(host).as_ref().ok() != Some(host)
        || origin.is_some_and(|origin| origin.as_str() != host)
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let mut response = match gw
        .admin()
        .issue_connect_prompt(request.project_id, request.key_id, request.input)
        .await
    {
        Ok(url) => Json(serde_json::json!({"data": {"url": url}})).into_response(),
        Err(error) => (
            if error.code == "options_unavailable" {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::BAD_REQUEST
            },
            Json(serde_json::json!({"code": error.code, "error": error.message})),
        )
            .into_response(),
    };
    apply_download_safety_headers(response.headers_mut());
    response
}

fn prompt_response(content: Option<String>) -> Response {
    let mut response = match content {
        Some(text) => text.into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    };
    apply_download_safety_headers(response.headers_mut());
    response
}

/// 持链接读取纯文本说明，不消耗领取机会。
pub(super) async fn read_prompt(State(gw): State<Gateway>, Path(ticket): Path<String>) -> Response {
    prompt_response(gw.admin().connect_prompt(&ticket))
}

/// 下载按序号绑定的便携文件，不接受客户端路径，文件票据不能换取密钥。
pub(super) async fn download_file(
    State(gw): State<Gateway>,
    Path((ticket, index)): Path<(String, usize)>,
) -> Response {
    let mut response = prompt_response(gw.admin().connect_prompt_file(&ticket, index));
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        axum::http::HeaderValue::from_static("attachment"),
    );
    response
}

/// 仅 POST 可在有效期内领取，避免预取触发计时；成功返回无换行密钥，失败不回显凭据。
pub(super) async fn claim_key(State(gw): State<Gateway>, Path(ticket): Path<String>) -> Response {
    match gw.admin().claim_connect_key(&ticket).await {
        Ok(content) => prompt_response(content),
        Err(_) => {
            let mut response = StatusCode::SERVICE_UNAVAILABLE.into_response();
            apply_download_safety_headers(response.headers_mut());
            response
        }
    }
}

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
