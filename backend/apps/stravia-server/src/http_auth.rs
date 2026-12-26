use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use stravia_admin::identity::{
    AdminAction, AdminAuthProvider, AdminAuthorizer, AdminResourceRef, AuthError, SessionTokens,
};
use stravia_api_contract::{AdminOriginContext, ErrorEnvelope, RequestOrigin};

use crate::AdminMode;

pub(crate) const ACCESS_COOKIE: &str = "stravia_access";
const REFRESH_COOKIE: &str = "stravia_refresh";
pub(crate) const CSRF_HEADER: &str = "x-stravia-csrf";

#[derive(Clone)]
pub(crate) struct AdminHttpState {
    pub auth_provider: Arc<dyn AdminAuthProvider>,
    pub authorizer: Arc<dyn AdminAuthorizer>,
    pub mode: AdminMode,
}

impl AdminHttpState {
    #[cfg(test)]
    pub(crate) fn single_admin(auth: stravia_admin::identity::AdminAuth, mode: AdminMode) -> Self {
        Self {
            auth_provider: Arc::new(stravia_admin::identity::SingleAdminAuthProvider::new(auth)),
            authorizer: Arc::new(stravia_admin::identity::SingleAdminAuthorizer),
            mode,
        }
    }
}

#[derive(Serialize)]
struct AuthStateResponse {
    mode: &'static str,
    auth_mode: &'static str,
    authenticated: bool,
    setup_authorized: bool,
    username: Option<String>,
}

#[derive(Deserialize)]
struct LoginInput {
    username: String,
    password: String,
}

#[derive(Deserialize)]
struct CredentialsInput {
    current_password: String,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
}

#[derive(Serialize)]
struct SessionResponse {
    username: Option<String>,
    access_expires_at: i64,
    session_expires_at: i64,
}

pub(crate) fn auth_router(state: AdminHttpState) -> Router {
    Router::new()
        .route("/api/v1/auth/state", get(auth_state))
        .route("/api/v1/auth/login", post(login))
        .route("/api/v1/auth/refresh", post(refresh))
        .route("/api/v1/auth/logout", post(logout))
        .route("/api/v1/auth/credentials", put(change_credentials))
        .with_state(state)
}

/// 两种管理凭据对同一 HTTP 方法使用相同的粗粒度动作；资源可另加更严格的权限要求。
pub(crate) fn admin_action(method: &Method) -> AdminAction {
    match *method {
        Method::GET | Method::HEAD | Method::OPTIONS => AdminAction::Read,
        Method::DELETE => AdminAction::Delete,
        _ => AdminAction::Write,
    }
}

fn ws_origin_rejection(request: &Request) -> Option<Response> {
    if request.method() != Method::GET
        || !request
            .headers()
            .get_all(header::UPGRADE)
            .iter()
            .any(|value| {
                value
                    .as_bytes()
                    .split(|b| *b == b',')
                    .any(|token| token.trim_ascii().eq_ignore_ascii_case(b"websocket"))
            })
    {
        return None;
    }
    let mut values = request.headers().get_all(header::ORIGIN).iter();
    let origin = values.next().and_then(|value| value.to_str().ok());
    if values.next().is_none()
        && request
            .extensions()
            .get::<AdminOriginContext>()
            .is_some_and(|context| context.allows_origin_header(origin))
    {
        return None;
    }
    Some(
        (
            StatusCode::FORBIDDEN,
            [(header::CACHE_CONTROL, "no-store")],
            Json(ErrorEnvelope::new(
                "origin_mismatch",
                "WebSocket origin is not allowed.",
            )),
        )
            .into_response(),
    )
}

pub(crate) async fn protect_public_ws_origin(request: Request, next: Next) -> Response {
    if let Some(response) = ws_origin_rejection(&request) {
        return response;
    }
    next.run(request).await
}

pub(crate) async fn require_admin(
    State(state): State<AdminHttpState>,
    mut request: Request,
    next: Next,
) -> Response {
    if let Some(response) = ws_origin_rejection(&request) {
        return response;
    }
    if state.mode == AdminMode::Server
        && request.method() != Method::GET
        && let Err(response) = validate_web_request(
            request
                .extensions()
                .get::<RequestOrigin>()
                .map(RequestOrigin::as_str),
            request.headers(),
            false,
        )
    {
        return *response;
    }

    let token = match state.mode {
        AdminMode::Desktop => bearer_token(request.headers()),
        AdminMode::Server => cookie(request.headers(), ACCESS_COOKIE),
    };
    let Some(token) = token else {
        return auth_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };

    let principal = match state.auth_provider.authenticate(token).await {
        Ok(principal) => principal,
        Err(error) => return map_auth_error(error),
    };

    if let Some(catalog) = request
        .extensions()
        .get::<Arc<crate::admin_routes::cli::catalog::Catalog>>()
        && let Some(template) = request.extensions().get::<axum::extract::MatchedPath>()
        && let Some(allowed) = catalog
            .media_allowed(
                request.method(),
                template.as_str(),
                request.uri().path(),
                &principal,
                state.authorizer.as_ref(),
            )
            .await
    {
        if !allowed {
            return auth_error(StatusCode::FORBIDDEN, "forbidden");
        }
        request.extensions_mut().insert(principal.to_session());
        request.extensions_mut().insert(principal);
        return next.run(request).await;
    }
    if let Some((catalog, path)) = request
        .extensions()
        .get::<Arc<crate::admin_routes::cli::catalog::Catalog>>()
        .zip(request.extensions().get::<axum::extract::MatchedPath>())
        && let Some(allowed) = catalog
            .account_allowed(
                request.method(),
                path.as_str(),
                request.uri().path(),
                &principal,
                state.authorizer.as_ref(),
            )
            .await
    {
        if url::form_urlencoded::parse(request.uri().query().unwrap_or_default().as_bytes())
            .any(|(name, _)| crate::admin_routes::cli::step_up::is_project_filter(&name))
        {
            return auth_error(StatusCode::BAD_REQUEST, "invalid_request");
        }
        if !allowed {
            return auth_error(StatusCode::FORBIDDEN, "forbidden");
        }
        request.extensions_mut().insert(principal.to_session());
        request.extensions_mut().insert(principal);
        return next.run(request).await;
    }
    let operation = request
        .extensions()
        .get::<Arc<crate::admin_routes::cli::catalog::Catalog>>()
        .zip(request.extensions().get::<axum::extract::MatchedPath>());
    let read_only =
        operation.and_then(|(catalog, path)| catalog.read_only(request.method(), path.as_str()));
    let action = if read_only == Some(true) {
        AdminAction::Read
    } else {
        admin_action(request.method())
    };
    let path = request.uri().path().to_owned();
    let resource = AdminResourceRef::new("http_route", Some(path.as_str()));
    if let Err(denied) = state
        .authorizer
        .authorize(&principal, action, &resource)
        .await
    {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": {
                    "code": denied.code,
                    "message": denied.message
                }
            })),
        )
            .into_response();
    }

    if matches!(*request.method(), Method::GET | Method::HEAD)
        && let Some((catalog, matched)) = operation
        && let Err(status) = catalog
            .authorize_session_report(
                matched.as_str(),
                request.uri(),
                &principal,
                state.authorizer.as_ref(),
            )
            .await
    {
        // 统计筛选在授权阶段解析时，仍沿用处理器的公开查询错误码。
        if status == StatusCode::BAD_REQUEST {
            return auth_error(status, "invalid_stats_query");
        }
        return status.into_response();
    }
    request.extensions_mut().insert(principal.to_session());
    request.extensions_mut().insert(principal);
    next.run(request).await
}

async fn auth_state(State(state): State<AdminHttpState>, headers: HeaderMap) -> Response {
    let token = match state.mode {
        AdminMode::Desktop => bearer_token(&headers),
        AdminMode::Server => cookie(&headers, ACCESS_COOKIE),
    };
    let principal = match token {
        Some(token) => match state.auth_provider.authenticate(token).await {
            Ok(principal) => Some(principal),
            Err(AuthError::Unauthorized) => None,
            Err(error) => return map_auth_error(error),
        },
        None => None,
    };
    Json(AuthStateResponse {
        mode: match state.mode {
            AdminMode::Server => "server",
            AdminMode::Desktop => "desktop",
        },
        auth_mode: state.auth_provider.auth_mode(),
        authenticated: principal.is_some(),
        setup_authorized: false,
        username: principal.and_then(|value| value.username),
    })
    .into_response()
}

async fn login(
    State(state): State<AdminHttpState>,
    origin: Option<Extension<RequestOrigin>>,
    headers: HeaderMap,
    Json(input): Json<LoginInput>,
) -> Response {
    if state.mode != AdminMode::Server {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Err(response) = validate_web_request(
        origin.as_ref().map(|origin| origin.as_str()),
        &headers,
        true,
    ) {
        return *response;
    }
    match state
        .auth_provider
        .login(&input.username, &input.password)
        .await
    {
        Ok(tokens) => {
            session_response(
                &state,
                origin.as_ref().is_some_and(|origin| origin.secure()),
                tokens,
            )
            .await
        }
        Err(AuthError::InvalidCredentials) => {
            auth_error(StatusCode::UNAUTHORIZED, "invalid_credentials")
        }
        Err(error) => map_auth_error(error),
    }
}

async fn refresh(
    State(state): State<AdminHttpState>,
    origin: Option<Extension<RequestOrigin>>,
    headers: HeaderMap,
) -> Response {
    if state.mode != AdminMode::Server {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Err(response) = validate_web_request(
        origin.as_ref().map(|origin| origin.as_str()),
        &headers,
        false,
    ) {
        return *response;
    }
    let Some(token) = cookie(&headers, REFRESH_COOKIE) else {
        return auth_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    match state.auth_provider.refresh(token).await {
        Ok(tokens) => {
            session_response(
                &state,
                origin.as_ref().is_some_and(|origin| origin.secure()),
                tokens,
            )
            .await
        }
        Err(error) => map_auth_error(error),
    }
}

async fn logout(
    State(state): State<AdminHttpState>,
    origin: Option<Extension<RequestOrigin>>,
    headers: HeaderMap,
) -> Response {
    if state.mode != AdminMode::Server {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Err(response) = validate_web_request(
        origin.as_ref().map(|origin| origin.as_str()),
        &headers,
        false,
    ) {
        return *response;
    }
    let session_id = if let Some(token) = cookie(&headers, ACCESS_COOKIE) {
        match state.auth_provider.authenticate(token).await {
            Ok(principal) => Some(principal.session_id),
            Err(AuthError::Unauthorized) => None,
            Err(error) => return map_auth_error(error),
        }
    } else {
        None
    };
    let session_id = match session_id {
        Some(session_id) => Some(session_id),
        None => match cookie(&headers, REFRESH_COOKIE) {
            Some(token) => match state.auth_provider.refresh(token).await {
                Ok(tokens) => Some(tokens.session_id),
                Err(AuthError::Unauthorized) => None,
                Err(error) => return map_auth_error(error),
            },
            None => None,
        },
    };
    if let Some(session_id) = session_id
        && let Err(error) = state.auth_provider.logout(&session_id).await
    {
        return map_auth_error(error);
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    clear_session_cookies(
        origin.as_ref().is_some_and(|origin| origin.secure()),
        response.headers_mut(),
    );
    response
}

async fn change_credentials(
    State(state): State<AdminHttpState>,
    origin: Option<Extension<RequestOrigin>>,
    headers: HeaderMap,
    Json(input): Json<CredentialsInput>,
) -> Response {
    if state.mode != AdminMode::Server {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Err(response) = validate_web_request(
        origin.as_ref().map(|origin| origin.as_str()),
        &headers,
        true,
    ) {
        return *response;
    }
    let Some(token) = cookie(&headers, ACCESS_COOKIE) else {
        return auth_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let principal = match state.auth_provider.authenticate(token).await {
        Ok(principal) => principal,
        Err(error) => return map_auth_error(error),
    };
    match state
        .auth_provider
        .change_credentials(
            &principal,
            &input.current_password,
            input.username.as_deref(),
            input.password.as_deref(),
        )
        .await
    {
        Ok(result) if result.sessions_revoked => {
            let mut response = StatusCode::NO_CONTENT.into_response();
            clear_session_cookies(
                origin.as_ref().is_some_and(|origin| origin.secure()),
                response.headers_mut(),
            );
            response
        }
        Ok(result) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(result),
        )
            .into_response(),
        Err(AuthError::InvalidCredentials) => {
            auth_error(StatusCode::UNAUTHORIZED, "invalid_credentials")
        }
        Err(error) => map_auth_error(error),
    }
}

async fn session_response(state: &AdminHttpState, secure: bool, tokens: SessionTokens) -> Response {
    let username = state
        .auth_provider
        .authenticate(&tokens.access_token)
        .await
        .ok()
        .and_then(|principal| principal.username);
    let body = SessionResponse {
        username,
        access_expires_at: tokens.access_expires_at,
        session_expires_at: tokens.session_expires_at,
    };
    let mut response = Json(body).into_response();
    append_cookie(
        response.headers_mut(),
        ACCESS_COOKIE,
        &tokens.access_token,
        "/api/v1",
        secure,
        (tokens.access_expires_at - chrono::Utc::now().timestamp()).max(0),
    );
    append_cookie(
        response.headers_mut(),
        REFRESH_COOKIE,
        &tokens.refresh_token,
        "/api/v1/auth",
        secure,
        (tokens.session_expires_at - chrono::Utc::now().timestamp()).max(0),
    );
    response
}

pub(crate) fn validate_web_request(
    expected_origin: Option<&str>,
    headers: &HeaderMap,
    json_body: bool,
) -> Result<(), Box<Response>> {
    let Some(expected_origin) = expected_origin else {
        return Err(Box::new(auth_error(
            StatusCode::FORBIDDEN,
            "origin_required",
        )));
    };
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let origin = origins
        .next()
        .and_then(|v| v.to_str().ok())
        .and_then(|value| RequestOrigin::parse(value).ok());
    if origins.next().is_some()
        || origin.as_ref().map(RequestOrigin::as_str) != Some(expected_origin)
    {
        return Err(Box::new(auth_error(
            StatusCode::FORBIDDEN,
            "origin_mismatch",
        )));
    }
    if headers.get(CSRF_HEADER).and_then(|v| v.to_str().ok()) != Some("1") {
        return Err(Box::new(auth_error(StatusCode::FORBIDDEN, "csrf_required")));
    }
    if json_body
        && !headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|value| {
                value.eq_ignore_ascii_case("application/json")
                    || value.to_ascii_lowercase().starts_with("application/json;")
            })
    {
        return Err(Box::new(auth_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "json_required",
        )));
    }
    Ok(())
}

pub(crate) fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .filter(|value| !value.is_empty())
}

pub(crate) fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .map(str::trim)
        .find_map(|part| part.strip_prefix(name)?.strip_prefix('='))
        .filter(|value| !value.is_empty())
}

fn append_cookie(
    headers: &mut HeaderMap,
    name: &str,
    value: &str,
    path: &str,
    secure: bool,
    max_age: i64,
) {
    let secure = if secure { "; Secure" } else { "" };
    let value = format!(
        "{name}={value}; Path={path}; HttpOnly; SameSite=Strict; Max-Age={max_age}{secure}"
    );
    if let Ok(value) = HeaderValue::from_str(&value) {
        headers.append(header::SET_COOKIE, value);
    }
}

// Cookie 不按端口隔离。回跳前必须清除升级前签发的根路径 Cookie。
pub(crate) fn clear_root_access_cookie(secure: bool, headers: &mut HeaderMap) {
    append_cookie(headers, ACCESS_COOKIE, "", "/", secure, 0);
}

fn clear_session_cookies(secure: bool, headers: &mut HeaderMap) {
    clear_root_access_cookie(secure, headers);
    for (name, path) in [(ACCESS_COOKIE, "/api/v1"), (REFRESH_COOKIE, "/api/v1/auth")] {
        let secure = if secure { "; Secure" } else { "" };
        let value = format!("{name}=; Path={path}; HttpOnly; SameSite=Strict; Max-Age=0{secure}");
        if let Ok(value) = HeaderValue::from_str(&value) {
            headers.append(header::SET_COOKIE, value);
        }
    }
}

fn map_auth_error(error: AuthError) -> Response {
    match error {
        AuthError::InvalidCredentials => {
            auth_error(StatusCode::UNAUTHORIZED, "invalid_credentials")
        }
        AuthError::Unauthorized => auth_error(StatusCode::UNAUTHORIZED, "unauthorized"),
        AuthError::Conflict => auth_error(StatusCode::CONFLICT, "conflict"),
        AuthError::InvalidInput(_) => auth_error(StatusCode::BAD_REQUEST, "invalid_input"),
        AuthError::Storage(_) => auth_error(StatusCode::SERVICE_UNAVAILABLE, "auth_unavailable"),
    }
}

pub(crate) fn auth_error(status: StatusCode, code: &'static str) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(serde_json::json!({ "error": code, "code": code })),
    )
        .into_response()
}
