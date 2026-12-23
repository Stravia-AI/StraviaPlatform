//! CLI 日常管理的显式白名单。仅复用选中的控制台处理器，不挂载控制台或宿主扩展路由。
use super::*;
use crate::http_auth::{admin_action, bearer_token};
use axum::{extract::Request, middleware::Next, response::Response, routing::MethodRouter};
use stravia_admin::identity::{
    AdminAuthorizer, AdminResourceRef,
    cli::{CliAuth, CliError},
};

mod commands;

/// Server 和 Desktop 共用此入口，只接受独立 CLI 授权，不读取 Cookie 或原生管理会话。
pub(super) fn router(gateway: Gateway, state: &AdminHttpState) -> (Router, Vec<serde_json::Value>) {
    let auth = CliAuth::new(
        gateway.storage.clone(),
        state.auth_provider.clone(),
        state.authorizer.clone(),
    );
    let (routes, catalog) = commands::register();
    let routes = routes
        .layer(Extension(state.authorizer.clone()))
        .layer(Extension(auth))
        .with_state(gateway);
    (Router::new().nest("/cli/admin", routes), catalog)
}

fn resource(kind: &'static str, methods: MethodRouter<Gateway>) -> MethodRouter<Gateway> {
    methods.route_layer(middleware::from_fn_with_state(kind, authorize))
}

#[derive(Deserialize)]
struct Selection {
    project_id: Option<String>,
    project_ids: Option<String>,
    project: Option<String>,
    scope: Option<String>,
}

async fn authorize(
    State(kind): State<&'static str>,
    Extension(auth): Extension<CliAuth>,
    Extension(authorizer): Extension<Arc<dyn AdminAuthorizer>>,
    Query(selection): Query<Selection>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(token) = bearer_token(request.headers()) else {
        return cli::failure(CliError::Unauthorized);
    };
    let user = match auth.authenticate(token).await {
        Ok(session) => session.user,
        Err(error) => return cli::failure(error),
    };
    // 用户额度仅指向认证用户；管理服务负责区分本人查询与全局 ManageSecurity 写权限。
    if selection.scope.is_some()
        || selection.project_ids.is_some()
        || selection.project.is_some()
        || selection.project_id.is_some()
    {
        return cli::failure(CliError::InvalidRequest);
    }
    // nest 已剥离 CLI 前缀：沿用控制台路径策略，再独立校验本人额度资源。
    let action = admin_action(request.method());
    let route = AdminResourceRef::new("http_route", Some(request.uri().path()));
    let resource = AdminResourceRef {
        kind,
        id: Some(user.user_id.as_str()),
        project_id: None,
    };
    if authorizer
        .authorize(&user, action.clone(), &route)
        .await
        .is_err()
        || !super::cli::allows_resource(&user, authorizer.as_ref(), action, &resource).await
    {
        return cli::failure(CliError::Forbidden);
    }
    request.extensions_mut().insert(user);
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}
