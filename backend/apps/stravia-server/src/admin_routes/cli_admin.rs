//! CLI 日常管理的显式白名单。仅复用选中的控制台处理器，不挂载控制台或宿主扩展路由。
use super::*;
use crate::http_auth::{admin_action, bearer_token};
use axum::{extract::Request, middleware::Next, response::Response, routing::MethodRouter};
use stravia_admin::identity::{
    AdminAuthorizer, AdminResourceRef,
    cli::{CliAuth, CliError},
};

mod commands;

#[derive(Clone, Copy)]
enum Scope {
    Global,
    Project,
    Query,
    CurrentUser,
}

// v1 客户端拒绝未知字段。只向声明支持作用域选择的客户端提供这个工具目录选项。
#[derive(serde::Serialize)]
struct ScopedCatalog<'a> {
    #[serde(flatten)]
    catalog: &'a serde_json::Value,
    tool_scope_help: &'static str,
}

/// Server 和 Desktop 共用此入口，只接受独立 CLI 授权，不读取 Cookie 或原生管理会话。
pub(super) fn router(gateway: Gateway, state: &AdminHttpState) -> Router {
    let auth = CliAuth::new(
        gateway.storage.clone(),
        state.auth_provider.clone(),
        state.authorizer.clone(),
    );
    let (routes, catalog) = commands::register();
    let routes = routes
        .layer(Extension(state.authorizer.clone()))
        .layer(Extension(auth.clone()))
        .with_state(gateway);
    // 兼容只认识原始四种 scope 的 v1 客户端；不能改变注册处理器的授权范围。
    let mut legacy = catalog.clone();
    for command in legacy["commands"]
        .as_array_mut()
        .expect("registered commands")
    {
        if command["action"]["scope"] == "current_user" {
            command["action"]["scope"] = "global".into();
        }
    }
    let catalogs = Arc::new((legacy, catalog));
    Router::new().nest("/cli/admin", routes).route(
        "/cli/commands",
        get(move |headers: HeaderMap, Query(selection): Query<Selection>| async move {
            let Some(token) = bearer_token(&headers) else {
                return cli::failure(CliError::Unauthorized);
            };
            let supports = |feature: &str| headers.get_all("x-stravia-cli-features").iter()
                .filter_map(|v|v.to_str().ok()).flat_map(|v|v.split(',')).any(|v|v.trim()==feature);
            let catalog = if supports("current-user") { &catalogs.1 } else { &catalogs.0 };
            match auth.authenticate(token).await {
                Ok(_) if selection.scope.is_some() => cli::failure(CliError::InvalidRequest),
                Ok(_) if supports("tool-scope") => {
                    cli::success(ScopedCatalog {
                        catalog,
                        tool_scope_help: "Select the host tool scope for discovery and calls (default: unified).",
                    })
                }
                Ok(_) => cli::success(catalog),
                Err(error) => cli::failure(error),
            }
        }),
    )
}

fn resource(
    kind: &'static str,
    scope: Scope,
    methods: MethodRouter<Gateway>,
) -> MethodRouter<Gateway> {
    methods.route_layer(middleware::from_fn_with_state((kind, scope), authorize))
}

#[derive(Deserialize)]
struct Target {
    id: Option<String>,
}

#[derive(Deserialize)]
struct Selection {
    project_id: Option<String>,
    project_ids: Option<String>,
    project: Option<String>,
    scope: Option<String>,
}

async fn authorize(
    State((kind, scope)): State<(&'static str, Scope)>,
    Extension(auth): Extension<CliAuth>,
    Extension(authorizer): Extension<Arc<dyn AdminAuthorizer>>,
    Path(target): Path<Target>,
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
    let id = match scope {
        Scope::CurrentUser => Some(user.user_id.as_str()),
        _ => target.id.as_deref(),
    };
    // 只接受一种项目选择；不能让下游的别名、多项目或空筛选改变已授权的范围。
    if selection.scope.is_some()
        || selection.project_ids.is_some()
        || selection.project.is_some()
        || selection.project_id.is_some() != matches!(scope, Scope::Query)
    {
        return cli::failure(CliError::InvalidRequest);
    }
    let project_id = match scope {
        Scope::Global if user.project_scopes.is_some() => return cli::failure(CliError::Forbidden),
        Scope::Global | Scope::CurrentUser => None,
        Scope::Project => id,
        Scope::Query => selection.project_id.as_deref(),
    };
    if let Some(project) = project_id {
        if project.trim().is_empty() || project.trim() != project || project.contains(',') {
            return cli::failure(CliError::InvalidRequest);
        }
        if let Err(error) = auth.require_project(&user, project).await {
            return cli::failure(error);
        }
    } else if matches!(scope, Scope::Project | Scope::Query) {
        return cli::failure(CliError::InvalidRequest);
    }
    // nest 已剥离 CLI 前缀：沿用控制台路径策略，再独立校验资源和项目范围。
    let action = admin_action(request.method());
    let route = AdminResourceRef::new("http_route", Some(request.uri().path()));
    let resource = AdminResourceRef {
        kind,
        id,
        project_id,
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
