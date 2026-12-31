//! 浏览器批准受 require_admin（会话、Origin、CSRF 和权限）保护；CLI 请求不读取 Cookie。
use crate::{
    admin_entry::RequestOrigin,
    http_auth::{bearer_token, clear_root_access_cookie},
};
use axum::{
    Extension, Form, Json, Router,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{delete, post},
};
use axum::{extract::Query, http::HeaderMap, routing::get};
use serde::Deserialize;
use serde_json::json;
use stravia_admin::identity::{
    AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef,
    cli::{AuthorizationRequest, CliAuth, CliError, TokenRequest},
};

pub(crate) mod catalog;
pub(super) mod device;
pub(crate) mod step_up;

/// 项目自身的变更同时要求项目内与全局授权；项目能力编辑使用独立的资源种类。
pub(super) async fn allows_resource(
    user: &AdminPrincipal,
    authorizer: &dyn AdminAuthorizer,
    action: AdminAction,
    resource: &AdminResourceRef<'_>,
) -> bool {
    if let Some(project) = resource.project_id {
        if user
            .project_scopes
            .as_ref()
            .is_some_and(|ids| !ids.iter().any(|id| id == project))
        {
            return false;
        }
    } else if matches!(resource.kind, "stats" | "observation")
        && (user.project_scopes.is_some() || !authorizer.allows_unfiltered_reports(user))
    {
        return false;
    }
    if authorizer
        .authorize(user, action.clone(), resource)
        .await
        .is_err()
    {
        return false;
    }
    if resource.kind == "project" && resource.project_id.is_some() && action != AdminAction::Read {
        return user.project_scopes.is_none()
            && authorizer
                .authorize(
                    user,
                    action,
                    &AdminResourceRef::new(resource.kind, resource.id),
                )
                .await
                .is_ok();
    }
    true
}

pub(super) fn browser_router(auth: CliAuth) -> Router {
    Router::new()
        .route("/cli/authorize", get(consent).post(decide))
        .with_state(auth)
}

pub(super) fn devices_router(auth: CliAuth) -> Router {
    Router::new()
        .route("/cli/devices", get(devices))
        .route("/cli/devices/{id}", delete(revoke_device))
        .with_state(auth)
}

async fn devices(
    State(auth): State<CliAuth>,
    Extension(user): Extension<AdminPrincipal>,
) -> Response {
    match auth.devices(&user).await {
        Ok(devices) => success(devices),
        Err(error) => failure(error),
    }
}

async fn revoke_device(
    State(auth): State<CliAuth>,
    Extension(user): Extension<AdminPrincipal>,
    Path(id): Path<String>,
) -> Response {
    match auth.revoke_device(&user, &id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => failure(error),
    }
}

pub(super) fn client_router(auth: CliAuth) -> Router {
    Router::new()
        .route("/cli/token", post(exchange))
        .route("/cli/me", get(identity))
        .route("/cli/logout", post(logout))
        .with_state(auth)
}

#[derive(Deserialize)]
struct Decision {
    #[serde(flatten)]
    request: AuthorizationRequest,
    approved: bool,
    project_id: Option<String>,
}

async fn consent(
    State(auth): State<CliAuth>,
    Extension(user): Extension<AdminPrincipal>,
    Query(request): Query<AuthorizationRequest>,
) -> Response {
    match auth.consent_projects(&user, &request).await {
        Ok(projects) => success(json!({"username": user.username, "projects": projects})),
        Err(error) => failure(error),
    }
}

async fn decide(
    Extension(origin): Extension<RequestOrigin>,
    State(auth): State<CliAuth>,
    Extension(user): Extension<AdminPrincipal>,
    Json(input): Json<Decision>,
) -> Response {
    match auth
        .decide(&user, input.request, input.approved, input.project_id)
        .await
    {
        Ok(uri) => {
            let mut response = success(json!({"redirect_uri": uri.as_str()}));
            clear_root_access_cookie(origin.is_secure(), response.headers_mut());
            response
        }
        Err(error) => failure(error),
    }
}

async fn exchange(
    State(auth): State<CliAuth>,
    input: Result<Form<TokenRequest>, axum::extract::rejection::FormRejection>,
) -> Response {
    let Ok(Form(input)) = input else {
        return failure(CliError::InvalidRequest);
    };
    match auth.token(input).await {
        Ok(token) => success(token),
        Err(error) => failure(error),
    }
}

async fn identity(
    State(auth): State<CliAuth>,
    Extension(origin): Extension<RequestOrigin>,
    headers: HeaderMap,
) -> Response {
    let Some(token) = bearer_token(&headers) else {
        return failure(CliError::Unauthorized);
    };
    let session = match auth.authenticate(token).await {
        Ok(session) => session,
        Err(error) => return failure(error),
    };
    match auth.accessible_projects(&session.user).await {
        Ok(projects) => success(json!({
            "instance": origin.as_str(),
            "user": {"id": session.user.user_id, "username": session.user.username},
            "default_project_id": session.default_project_id,
            "projects": projects,
        })),
        Err(error) => failure(error),
    }
}

async fn logout(State(auth): State<CliAuth>, headers: HeaderMap) -> Response {
    let Some(token) = bearer_token(&headers) else {
        return failure(CliError::Unauthorized);
    };
    match auth.logout(token).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => failure(error),
    }
}

/// 管理与工具共用的纯数据参数声明；额外约束由注册点添加。
pub(super) fn parameter(name: &str, kind: &str, help: &str, required: bool) -> serde_json::Value {
    json!({"name":name,"kind":kind,"help":help,"required":required})
}

/// 仅在 CLI OAuth 管理操作鉴权成功后标记，避免混淆桌面会话与 CLI 输出。
#[derive(Clone)]
pub(super) struct CliRequest;

/// 保留服务地址与普通查询参数，不把 URL 中的登录凭据带入 CLI 状态或配置模板。
pub(super) fn public_url(raw: &str) -> Option<String> {
    let mut url = url::Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    url.set_username("").ok()?;
    url.set_password(None).ok()?;
    if url.query_pairs().any(|(name, _)| {
        stravia_api_contract::credential_text::secret_name(&name)
            || matches!(name.as_ref(), "code" | "state" | "user_code")
    }) {
        url.set_query(None);
    }
    url.set_fragment(None);
    Some(url.into())
}

pub(super) fn conditional_json(headers: &HeaderMap, value: impl serde::Serialize) -> Response {
    let bytes = match serde_json::to_vec(&value) {
        Ok(bytes) => bytes,
        Err(error) => return failure(CliError::Unavailable(error.into())),
    };
    let etag = format!("\"{}\"", stravia_worker::crypto::sha256_hex(&bytes));
    let response = if super::request_matches_etag(headers, &etag) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        ([(header::CONTENT_TYPE, "application/json")], bytes).into_response()
    };
    (
        [
            (header::ETAG, etag.as_str()),
            (header::CACHE_CONTROL, "private, no-cache"),
            (
                header::VARY,
                "Authorization, X-Stravia-Disabled-Capabilities",
            ),
        ],
        response,
    )
        .into_response()
}

pub(super) fn success(value: impl serde::Serialize) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(value)).into_response()
}

pub(super) fn failure(error: CliError) -> Response {
    let status = match error {
        CliError::InvalidRequest | CliError::InvalidGrant => StatusCode::BAD_REQUEST,
        CliError::Unauthorized => StatusCode::UNAUTHORIZED,
        CliError::Forbidden => StatusCode::FORBIDDEN,
        CliError::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
    };
    (status, success(json!({"error": error.to_string()}))).into_response()
}
