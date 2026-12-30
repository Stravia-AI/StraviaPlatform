use super::media_schema::*;
media_operations! { "connect-clients";
    preview_connect_client_handler, "connect_clients_preview", "connect_clients", "connect-clients", "preview", Read, Direct, false;
    omp_options_handler, "connect_clients_omp_options", "connect_clients", "connect-clients", "omp-options", Read, Direct, false;
    issue_prompt, "connect_clients_prompts", "connect_clients", "connect-clients", "prompts", Write, Confirm, true;
}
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
use stravia_api_contract::RequestOrigin;

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PromptRequest {
    project_id: String,
    key_id: String,
    input: ConnectClientApplyInput,
}

/// 管理端确认复制时签发；只允许当前入口，桌面端使用本机服务地址。
#[utoipa::path(post,path="/connect-clients/prompts",operation_id="connect_clients_prompts",
    extensions(("x-stravia-domain-errors" = json!(crate::operations::media_errors(&[], &["invalid_input"])))),
    summary="connect clients prompts",tag="connect-clients",
request_body=ClientPrompt,responses((status=200,description="connect clients prompts",body=MediaData<ClientLink>),
(status="default",description="Request failed",body=stravia_api_contract::ErrorEnvelope)))]
async fn issue_prompt(
    State(gw): State<Gateway>,
    origin: Option<Extension<RequestOrigin>>,
    Extension(user): Extension<stravia_admin::identity::AdminPrincipal>,
    Extension(auth): Extension<std::sync::Arc<dyn stravia_admin::identity::AdminAuthorizer>>,
    Json(request): Json<PromptRequest>,
) -> Response {
    use stravia_admin::identity::{AdminAction, AdminResourceRef};
    let project = Some(request.project_id.as_str());
    for (kind, id, action) in [
        ("project", project, AdminAction::Read),
        (
            "api_key",
            Some(request.key_id.as_str()),
            AdminAction::ManageSecurity,
        ),
    ] {
        if !super::cli::allows_resource(
            &user,
            auth.as_ref(),
            action,
            &AdminResourceRef {
                kind,
                id,
                project_id: project,
            },
        )
        .await
        {
            return StatusCode::FORBIDDEN.into_response();
        }
    }
    let host = &request.input.host;
    // 入口还要嵌入单引号包裹的 Bash / PowerShell URL，限制为常规主机、IPv4 或 IPv6。
    if !host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-._:/[]".contains(&b))
        || !RequestOrigin::parse(host).is_ok_and(|origin| origin.matches_header(host))
        || origin.is_some_and(|origin| origin.as_str() != host)
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let mut response = match gw
        .admin()
        .issue_connect_prompt(request.project_id, request.key_id, request.input)
        .await
    {
        Ok(url) => Json(MediaData {
            data: ClientLink { url },
        })
        .into_response(),
        Err(error) => (
            if error.code == "options_unavailable" {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::BAD_REQUEST
            },
            Json(serde_json::json!({"code": error.code, "error": "Could not issue setup link."})),
        )
            .into_response(),
    };
    apply_download_safety_headers(response.headers_mut());
    response
}

pub(super) const PUBLIC_PATHS: [&str; 3] = [
    "/connect-clients/prompts/{ticket}",
    "/connect-clients/prompts/{ticket}/files/{index}",
    "/connect-clients/prompts/{ticket}/key",
];
pub(super) fn public() -> utoipa_axum::router::OpenApiRouter<Gateway> {
    utoipa_axum::router::OpenApiRouter::new()
        .routes(utoipa_axum::routes!(read_prompt))
        .routes(utoipa_axum::routes!(download_file))
        .routes(utoipa_axum::routes!(claim_key))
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
#[utoipa::path(get,path="/connect-clients/prompts/{ticket}",operation_id="connect_read_prompt",tag="connect-clients",
params(("ticket"=String,Path)), responses((status=200,description="Plain text",body=String,content_type="text/plain"),(status=404,description="Invalid or expired ticket"),(status="default",description="Request failed")))]
async fn read_prompt(State(gw): State<Gateway>, Path(ticket): Path<String>) -> Response {
    prompt_response(gw.admin().connect_prompt(&ticket))
}

/// 下载按序号绑定的便携文件，不接受客户端路径，文件票据不能换取密钥。
#[utoipa::path(get,path="/connect-clients/prompts/{ticket}/files/{index}",operation_id="connect_download_file",tag="connect-clients",
params(("ticket"=String,Path),("index"=usize,Path)), responses((status=200,description="Plain text",body=String,content_type="text/plain"),(status=404,description="Invalid or expired ticket"),(status="default",description="Request failed")))]
async fn download_file(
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
#[utoipa::path(post,path="/connect-clients/prompts/{ticket}/key",operation_id="connect_claim_key",tag="connect-clients",
params(("ticket"=String,Path)), responses((status=200,description="Plain text",body=String,content_type="text/plain"),(status=404,description="Invalid or expired ticket"),(status="default",description="Request failed")))]
async fn claim_key(State(gw): State<Gateway>, Path(ticket): Path<String>) -> Response {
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
#[utoipa::path(post,path="/connect-clients/omp-options",operation_id="connect_clients_omp_options",
    extensions(("x-stravia-domain-errors" = json!(crate::operations::media_errors(&[], &["STRAVIA_AUTH_ERROR"])))),
    summary="connect clients omp options",tag="connect-clients",
request_body=ClientKey,responses((status=200,description="connect clients omp options",body=MediaData<ClientOptions>),
(status="default",description="Request failed",body=stravia_api_contract::ErrorEnvelope)))]
async fn omp_options_handler(
    State(gw): State<Gateway>,
    Json(input): Json<OmpOptionsRequest>,
) -> axum::response::Response {
    match gw.admin().omp_options(input.api_key).await {
        Ok(options) => super::media_response(options),
        Err(error) => {
            // 401 专用于管理会话失效；不能因所选客户端 Key 过期而登出管理员。
            let status = if error.http_status().is_client_error() {
                StatusCode::BAD_REQUEST
            } else {
                error.http_status()
            };
            (
                status,
                Json(serde_json::json!({"code":error.stable_code(),"error":"Could not load client options."})),
            )
                .into_response()
        }
    }
}

#[utoipa::path(post,path="/connect-clients/preview",operation_id="connect_clients_preview",
    extensions(("x-stravia-domain-errors" = json!(crate::operations::media_errors(&[], &["invalid_input"])))),
    summary="connect clients preview",tag="connect-clients",
request_body=ClientInput,responses((status=200,description="connect clients preview",body=MediaData<ClientPlan>),
(status="default",description="Request failed",body=stravia_api_contract::ErrorEnvelope)))]
async fn preview_connect_client_handler(
    State(gw): State<Gateway>,
    cli: Option<axum::Extension<super::cli::CliRequest>>,
    Json(mut input): Json<ConnectClientApplyInput>,
) -> axum::response::Response {
    match gw
        .admin()
        .prepare_connect_client(&mut input, false)
        .await
        .and_then(|()| {
            // 扩展选项必须先用真实 Key 校验，再从占位符生成所有文件，避免遗漏转义后的凭据。
            if cli.is_some() {
                input.host = super::cli::public_url(&input.host).ok_or_else(|| {
                    stravia_core::connect_client_apply::ConnectClientApplyError {
                        code: "invalid_input",
                        message: "Invalid host URL.".into(),
                        path: None,
                    }
                })?;
                stravia_core::connect_client_apply::AGENT_KEY_PLACEHOLDER
                    .clone_into(&mut input.api_key);
            }
            preview_connect_client_apply(&input)
        }) {
        Ok(plan) => (
            [(axum::http::header::CACHE_CONTROL, "no-store")],
            Json(MediaData { data: plan }),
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
                "error": "Invalid client configuration.",
                "message": "Invalid client configuration.",
            })),
        )
            .into_response(),
    }
}
