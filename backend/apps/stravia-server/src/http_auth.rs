use std::sync::Arc;

use axum::extract::{RawPathParams, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Extension, Json, RequestExt, Router};
use serde::{Deserialize, Serialize};
use stravia_admin::identity::{
    AdminAction, AdminAuthProvider, AdminAuthorizer, AdminPrincipal, AdminResourceRef, AuthError,
    SessionTokens,
};
use stravia_api_contract::{AdminOriginContext, ErrorEnvelope, RequestOrigin};

use crate::AdminMode;
use crate::extensions::AdminRouteScope;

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
    async fn authenticate(&self, headers: &HeaderMap) -> Result<AdminPrincipal, AuthError> {
        if self.mode == AdminMode::Desktop {
            let token = bearer_token(headers).ok_or(AuthError::Unauthorized)?;
            return self.auth_provider.authenticate(token).await;
        }
        for name in self
            .auth_provider
            .session_cookie_names()
            .iter()
            .copied()
            .chain([ACCESS_COOKIE])
        {
            if let Some(token) = cookie(headers, name) {
                match self.auth_provider.authenticate(token).await {
                    Err(AuthError::Unauthorized) => continue,
                    result => return result,
                }
            }
        }
        Err(AuthError::Unauthorized)
    }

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

fn origin_header(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(header::ORIGIN).iter();
    let origin = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(origin)
}

fn ws_origin_rejection(request: &Request) -> Option<Response> {
    // HTTP/2 扩展 CONNECT 不携带 Upgrade 头。管理面没有其他隧道用途。
    let upgrade = request.method() == Method::GET
        && request
            .headers()
            .get_all(header::UPGRADE)
            .iter()
            .any(|value| {
                value
                    .as_bytes()
                    .split(|b| *b == b',')
                    .any(|token| token.trim_ascii().eq_ignore_ascii_case(b"websocket"))
            });
    if !upgrade && request.method() != Method::CONNECT {
        return None;
    }
    if request
        .extensions()
        .get::<AdminOriginContext>()
        .is_some_and(|context| context.allows_origin_header(origin_header(request.headers())))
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

// 与处理器使用相同的 Axum 解码结果。重复参数名也不能安全地确定目标。
fn route_param<'a>(params: &'a RawPathParams, name: &str) -> Option<&'a str> {
    let mut values = params.iter().filter(|(key, _)| *key == name);
    let (_, value) = values.next()?;
    (!value.trim().is_empty() && values.next().is_none()).then_some(value)
}

/// 在资源授权处绑定真实项目，避免预读密钥和写入之间发生改绑，跨项目操作逐端检查。
struct ProjectRoutePolicy {
    inner: Arc<dyn AdminAuthorizer>,
    action: AdminAction,
    path: String,
}

#[async_trait::async_trait]
impl AdminAuthorizer for ProjectRoutePolicy {
    fn allows_unfiltered_reports(&self, principal: &AdminPrincipal) -> bool {
        self.inner.allows_unfiltered_reports(principal)
    }

    async fn authorize(
        &self,
        principal: &AdminPrincipal,
        action: AdminAction,
        resource: &AdminResourceRef<'_>,
    ) -> Result<(), stravia_admin::identity::AuthorizationDenied> {
        self.inner
            .authorize(
                principal,
                self.action.clone(),
                &AdminResourceRef {
                    kind: "http_route",
                    id: Some(&self.path),
                    project_id: resource.project_id,
                },
            )
            .await?;
        self.inner.authorize(principal, action, resource).await
    }
}

pub(crate) fn bind_project_route(
    request: &mut Request,
    inner: Arc<dyn AdminAuthorizer>,
    action: AdminAction,
) {
    let policy = ProjectRoutePolicy {
        inner,
        action,
        path: request.uri().path().to_owned(),
    };
    request
        .extensions_mut()
        .insert(Arc::new(policy) as Arc<dyn AdminAuthorizer>);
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
            request.extensions().get::<RequestOrigin>(),
            request.headers(),
            false,
        )
    {
        return *response;
    }

    let principal = match state.authenticate(request.headers()).await {
        Ok(principal) => principal,
        Err(error) => return map_auth_error(error),
    };

    let forbidden = || {
        (
            StatusCode::FORBIDDEN,
            Json(ErrorEnvelope::new("forbidden", "Access denied.")),
        )
            .into_response()
    };
    let resource_scope = match request.extensions().get::<AdminRouteScope>().copied() {
        Some(AdminRouteScope::Instance) if !principal.is_instance_admin() => return forbidden(),
        Some(AdminRouteScope::Resource {
            kind,
            id_param,
            project_param,
        }) => {
            if project_param.is_none() && !principal.is_instance_admin() {
                return forbidden();
            }
            Some((kind, id_param, project_param))
        }
        Some(AdminRouteScope::ResourcePolicy { kind, id_param }) => Some((kind, id_param, None)),
        Some(AdminRouteScope::Instance) | None => None,
    };
    if let Some((kind, id_param, project_param)) = resource_scope {
        let params = request.extract_parts::<RawPathParams>().await.ok();
        let param = |name| params.as_ref().and_then(|params| route_param(params, name));
        let mut resource = AdminResourceRef::new(kind, None);
        if let Some(name) = project_param {
            let Some(project) = param(name) else {
                return forbidden();
            };
            if principal
                .project_scopes
                .as_ref()
                .is_some_and(|scopes| !scopes.iter().any(|id| id == project))
            {
                return forbidden();
            }
            resource.project_id = Some(project);
        }
        if let Some(name) = id_param {
            let Some(id) = param(name) else {
                return forbidden();
            };
            resource.id = Some(id);
        }
        if let Err(denied) = state
            .authorizer
            .authorize(&principal, admin_action(request.method()), &resource)
            .await
        {
            return (
                StatusCode::FORBIDDEN,
                Json(ErrorEnvelope::new(denied.code, denied.message)),
            )
                .into_response();
        }
        request.extensions_mut().insert(principal.to_session());
        request.extensions_mut().insert(principal);
        return next.run(request).await;
    }

    use crate::admin_routes::cli::catalog::{Catalog, SessionAccess};
    let catalog = request.extensions().get::<Arc<Catalog>>().cloned();
    let access = catalog
        .as_deref()
        .zip(request.extensions().get::<axum::extract::MatchedPath>())
        .map_or_else(
            || SessionAccess::Route(admin_action(request.method())),
            |(catalog, template)| catalog.session(request.method(), template.as_str()),
        );
    let params = if matches!(access, SessionAccess::Project(_)) {
        request.extract_parts::<RawPathParams>().await.ok()
    } else {
        None
    };
    let project = params
        .as_ref()
        .and_then(|params| route_param(params, "project_id"));
    if let Err(response) = access
        .authorize(
            request.uri(),
            &principal,
            state.authorizer.as_ref(),
            project,
        )
        .await
    {
        return response;
    }
    if let SessionAccess::ProjectWrite(_, action) = access {
        bind_project_route(&mut request, state.authorizer.clone(), action);
    }
    request.extensions_mut().insert(principal.to_session());
    request.extensions_mut().insert(principal);
    next.run(request).await
}

async fn auth_state(State(state): State<AdminHttpState>, headers: HeaderMap) -> Response {
    let principal = match state.authenticate(&headers).await {
        Ok(principal) => Some(principal),
        Err(AuthError::Unauthorized) => None,
        Err(error) => return map_auth_error(error),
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
    if let Err(response) = validate_web_request(origin.as_deref(), &headers, true) {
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
                origin.as_deref().is_some_and(RequestOrigin::is_secure),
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
    if let Err(response) = validate_web_request(origin.as_deref(), &headers, false) {
        return *response;
    }
    let Some(token) = cookie(&headers, REFRESH_COOKIE) else {
        return auth_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    match state.auth_provider.refresh(token).await {
        Ok(tokens) => {
            session_response(
                &state,
                origin.as_deref().is_some_and(RequestOrigin::is_secure),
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
    if let Err(response) = validate_web_request(origin.as_deref(), &headers, false) {
        return *response;
    }
    let session_id = match state.authenticate(&headers).await {
        Ok(principal) => Some(principal.session_id),
        Err(AuthError::Unauthorized) => match cookie(&headers, REFRESH_COOKIE) {
            Some(token) => match state.auth_provider.refresh(token).await {
                Ok(tokens) => Some(tokens.session_id),
                Err(AuthError::Unauthorized) => None,
                Err(error) => return map_auth_error(error),
            },
            None => None,
        },
        Err(error) => return map_auth_error(error),
    };
    if let Some(session_id) = session_id
        && let Err(error) = state.auth_provider.logout(&session_id).await
    {
        return map_auth_error(error);
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    clear_session_cookies(
        state.auth_provider.session_cookie_names(),
        origin.as_deref().is_some_and(RequestOrigin::is_secure),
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
    if let Err(response) = validate_web_request(origin.as_deref(), &headers, true) {
        return *response;
    }
    let principal = match state.authenticate(&headers).await {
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
                state.auth_provider.session_cookie_names(),
                origin.as_deref().is_some_and(RequestOrigin::is_secure),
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
    expected_origin: Option<&RequestOrigin>,
    headers: &HeaderMap,
    json_body: bool,
) -> Result<(), Box<Response>> {
    let Some(expected_origin) = expected_origin else {
        return Err(Box::new(auth_error(
            StatusCode::FORBIDDEN,
            "origin_required",
        )));
    };
    if !origin_header(headers).is_some_and(|raw| expected_origin.matches_header(raw)) {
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
    if name.is_empty() || name.contains(['=', ';']) {
        return None;
    }
    let mut values = headers
        .get_all(header::COOKIE)
        .iter()
        .flat_map(|field| field.as_bytes().split(|b| *b == b';'))
        .filter_map(|part| {
            part.trim_ascii()
                .strip_prefix(name.as_bytes())?
                .strip_prefix(b"=")
        })
        .map(<[u8]>::trim_ascii)
        .filter(|value| !value.is_empty());
    let value = values.next()?;
    if values.next().is_some() || !value.iter().all(u8::is_ascii_graphic) {
        return None;
    }
    std::str::from_utf8(value).ok()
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

fn clear_session_cookies(extra_names: &[&str], secure: bool, headers: &mut HeaderMap) {
    for name in extra_names {
        if axum::http::HeaderName::try_from(*name).is_ok() {
            append_cookie(headers, name, "", "/", secure, 0);
        }
    }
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
