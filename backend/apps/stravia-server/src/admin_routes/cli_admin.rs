//! CLI 日常管理的显式白名单。仅复用选中的控制台处理器，不挂载控制台或宿主扩展路由。
use super::*;
use crate::http_auth::{admin_action, bearer_token};
use axum::{extract::Request, middleware::Next, response::Response, routing::MethodRouter};
use stravia_admin::identity::{
    AdminAction, AdminAuthorizer, AdminResourceRef,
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
        .layer(Extension(OmitExistingKey))
        .layer(Extension(state.authorizer.clone()))
        .layer(Extension(auth.clone()))
        .with_state(gateway);
    let catalog = Arc::new(catalog);
    Router::new().nest("/cli/admin", routes).route(
        "/cli/commands",
        get(move |headers: HeaderMap, Query(selection): Query<Selection>| async move {
            let Some(token) = bearer_token(&headers) else {
                return cli::failure(CliError::Unauthorized);
            };
            match auth.authenticate(token).await {
                Ok(_) if selection.scope.is_some() => cli::failure(CliError::InvalidRequest),
                Ok(_) if headers.get("x-stravia-cli-features").is_some_and(|v| v == "tool-scope") => {
                    cli::success(ScopedCatalog {
                        catalog: catalog.as_ref(),
                        tool_scope_help: "Select the host tool scope for discovery and calls (default: unified).",
                    })
                }
                Ok(_) => cli::success(catalog.as_ref()),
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
    for permission in [&route, &resource] {
        if authorizer
            .authorize(&user, action.clone(), permission)
            .await
            .is_err()
        {
            return cli::failure(CliError::Forbidden);
        }
    }
    // 项目本身的启停、资源分配、重置及删除只属于全局管理，不是项目内的能力编辑。
    if kind == "project"
        && project_id.is_some()
        && action != AdminAction::Read
        && (user.project_scopes.is_some()
            || authorizer
                .authorize(&user, action, &AdminResourceRef::new(kind, id))
                .await
                .is_err())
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
