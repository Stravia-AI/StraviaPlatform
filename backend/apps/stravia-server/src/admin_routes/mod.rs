use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware;
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use axum::{Extension, Json, Router};

#[cfg(test)]
use crate::extensions::CeCapabilityProvider;
use crate::extensions::{CapabilitiesResponse, CapabilityProvider};
use crate::http_auth::{AdminHttpState, auth_router, require_admin};
use serde::Deserialize;
use stravia_admin::{
    BindRouteInput, ProviderConnectionCheckInput, TargetGroupThinkingRegenerateInput,
    TargetGroupThinkingResetInput, UnbindRouteInput,
};
use stravia_core::Gateway;
use stravia_core::auth::{
    AuthCompletionInput, AuthSessionCandidate, AuthSessionStatusData, OAuthCallbackMode,
};
use stravia_core::provider_catalog::CatalogError;
use stravia_core::provider_models::{
    CreateManualProviderModel, ModelChangeQuery, ProviderModelSelectionPolicy,
    ProviderModelSyncFailure, RestoreProviderModelSync, UpdateProviderModel,
    UpdateProviderModelSelection, UpdateProviderModelSyncState,
};
use stravia_media::admin::MediaUnderstandingConfigUpdate;

use crate::oauth_callback::OAuthCallbackManager;
use stravia_core::db::models::*;

/// 为 Desktop 装配与 Server 相同的 CLI 令牌和身份接口，不挂载 Web 批准入口。
/// 挂在 `/api/v1` 下；仅从直连 Host 恢复实例地址，不信任转发头。
pub fn desktop_cli_router(auth: stravia_admin::identity::cli::CliAuth) -> Router {
    crate::AdminEntryPolicy::default().protect(cli::client_router(auth))
}

mod account_preferences;
mod channel_only;
pub(crate) mod cli;
mod cli_admin;
mod cli_tools;
mod media_schema;
#[path = "../../../web_output.rs"]
mod web_output;
// utoipa-axum 不会从路径和查询参数收集引用的枚举。
#[derive(utoipa::OpenApi)]
#[openapi(components(schemas(media_schema::GenerationKind, media_schema::UnderstandingKind)))]
pub(crate) struct MediaParameters;
fn media_response(data: impl serde::Serialize) -> axum::response::Response {
    let mut body = serde_json::json!({"data":data});
    web_output::scrub_media(&mut body);
    Json(body).into_response()
}
fn media_write_error(code: &str) -> Option<axum::response::Response> {
    match code {
        "CONFIG_CONFLICT"=>Some((StatusCode::CONFLICT,Json(serde_json::json!({"code":code,"error":"Configuration changed. Reload before saving."}))).into_response()),
        "OPERATION_COMMITTED"=>Some((StatusCode::INTERNAL_SERVER_ERROR,Json(serde_json::json!({"commit_state":"committed"}))).into_response()),
        _=>None,
    }
}
macro_rules! media_operations {
    ($domain:literal; $($handler:ident, $id:literal, $resource:literal, $group:literal, $cmd:literal, $action:ident $(+ $extra:ident)?, $guard:ident, $secret:literal;)*) => {
        pub(super) const MEDIA_IDS:&[&str]=&[$($id),*];
        pub(super) fn media_registry() -> crate::operations::OperationRegistry {
            use stravia_api_contract::{Action, ExecutableTask, Guard, Idempotency, OperationMeta, Permission, TaskSpec};
            let mut registry = crate::operations::OperationRegistry::default();
            $(registry = registry.routes(utoipa_axum::routes!($handler)).expect($id);
            registry.operations.push(OperationMeta {
                operation_id: $id, command: &[$group, $cmd],
                permissions: &[Permission { resource: $resource, action: Action::$action } $(, Permission {resource:$resource,action:Action::$extra})?],
                guard: Guard::$guard, secret_output: $secret,
                idempotency: Idempotency::None, dry_run: false, sources: &[],
            });)*
            registry.tasks.push(TaskSpec::Executable(ExecutableTask {
                command: &[$domain, "manage"], operations: &[$($id),*],
            }));
            registry
        }
    };
}
pub(crate) fn is_media_operation(id: &str) -> bool {
    [
        media_generation::MEDIA_IDS,
        web::MEDIA_IDS,
        platform_llm::MEDIA_IDS,
        connect_clients::MEDIA_IDS,
    ]
    .iter()
    .any(|group| group.contains(&id))
}
mod connect_clients;
pub(crate) fn public_document() -> utoipa::openapi::OpenApi {
    connect_clients::public().split_for_parts().1
}
mod money;
mod performance;
mod platform_llm;
mod provider_allowances;

#[cfg(test)]
pub(crate) fn create_unprotected_router(gateway: Gateway) -> Router {
    create_router_inner(
        gateway,
        None,
        Arc::new(CeCapabilityProvider),
        None,
        None,
        None,
    )
    .layer(Extension(
        stravia_admin::identity::AdminPrincipal::from_single_admin_session(
            stravia_admin::identity::AdminSession {
                session_id: "test".into(),
                username: None,
                role: "admin".into(),
            },
        ),
    ))
    .layer(Extension(
        Arc::new(stravia_admin::identity::SingleAdminAuthorizer)
            as Arc<dyn stravia_admin::identity::AdminAuthorizer>,
    ))
}

pub(crate) fn operations() -> crate::operations::OperationRegistry {
    let mut registry = projects::operations()
        .merge(observations::operations())
        .expect("invalid observation operations")
        .merge(account_preferences::operations())
        .expect("invalid account operations")
        .merge(api_keys::operations())
        .expect("invalid API key operations")
        .merge(models::operations())
        .expect("invalid route operations")
        .merge(providers::operations())
        .expect("invalid provider operations")
        .merge(workers::operations())
        .expect("invalid worker operations")
        .merge(vendor_plugins::operations())
        .expect("invalid plugin operations")
        .merge(credential_protection::operations())
        .expect("invalid redaction operations")
        .merge(web::operations())
        .expect("invalid web operations")
        .merge(stats::operations())
        .expect("invalid statistics and system operations")
        .merge(media_generation::media_registry())
        .expect("invalid media_generation registry")
        .merge(web::media_registry())
        .expect("invalid web registry")
        .merge(platform_llm::media_registry())
        .expect("invalid platform_llm registry")
        .merge(connect_clients::media_registry())
        .expect("invalid connect_clients registry");
    registry.tasks.extend_from_slice(channel_only::TASKS);
    registry
}

pub(crate) fn create_router(
    gateway: Gateway,
    auth: AdminHttpState,
    capability_provider: Arc<dyn CapabilityProvider>,
    registry: Option<crate::operations::RegisteredOperations>,
    extra_admin_routes: Option<Router<Gateway>>,
    extra_public_routes: Option<Router>,
) -> Router {
    create_router_inner(
        gateway,
        Some(auth),
        capability_provider,
        registry,
        extra_admin_routes,
        extra_public_routes,
    )
}

// Axum 不公开路由表。让预检与宿主装配使用同一组声明，避免另维护路径白名单。
#[derive(Default)]
struct FixedRoutes {
    router: Router<Gateway>,
    paths: Vec<&'static str>,
}

impl FixedRoutes {
    fn route(mut self, path: &'static str, methods: axum::routing::MethodRouter<Gateway>) -> Self {
        self.paths.push(path);
        self.router = self.router.route(path, methods);
        self
    }
}

pub(crate) fn fixed_paths() -> impl Iterator<Item = &'static str> {
    fixed_admin()
        .paths
        .into_iter()
        .chain(fixed_public().paths)
        .chain(connect_clients::PUBLIC_PATHS)
}

fn fixed_admin() -> FixedRoutes {
    FixedRoutes::default()
        .route("/system/extensions", get(list_loaded_extensions))
        .route(
            "/observations/debug",
            get(observation_debug).delete(clear_observation_debug),
        )
        .route("/observations/platform-errors", get(platform_error_list))
        .route(
            "/observations/platform-errors/{id}",
            get(platform_error_detail),
        )
        .route(
            "/observations/platform-errors/{id}/debug-bundle-tickets",
            post(issue_platform_error_bundle_ticket),
        )
        .route(
            "/observations/history",
            axum::routing::delete(clear_observation_history),
        )
        .route(
            "/observations/interactions/{id}/debug-bundle-tickets",
            post(issue_interaction_bundle_ticket),
        )
        .route(
            "/observations/rejections/{id}/debug-bundle-tickets",
            post(issue_rejection_bundle_ticket),
        )
        .route(
            "/performance/recording",
            get(performance::recording_state).put(performance::update_recording_state),
        )
        .route("/performance/snapshot", get(performance::metrics))
        .route("/performance/timeline", get(performance::timeline))
        .route("/performance/export", get(performance::export))
        .route("/updates", get(get_updates))
        .route("/updates/notes", get(get_update_notes))
        .route("/updates/check", post(check_updates))
        .route("/updates/channel", put(set_update_channel))
        .route("/updates/skipped-version", put(set_skipped_update_version))
        .route("/settings/outbound-proxy/system", get(get_system_proxy))
        .route("/settings/outbound-proxy/probe", post(probe_outbound_proxy))
        .route("/settings/{key}", get(get_setting).put(set_setting))
}

fn fixed_public() -> FixedRoutes {
    FixedRoutes::default()
        .route(
            "/catalog/providers/{provider_id}/logo",
            get(catalog_logo_handler),
        )
        .route(
            "/observations/debug-bundles/{ticket}",
            get(consume_bundle_ticket),
        )
}

fn create_router_inner(
    gateway: Gateway,
    auth: Option<AdminHttpState>,
    capability_provider: Arc<dyn CapabilityProvider>,
    registry: Option<crate::operations::RegisteredOperations>,
    extra_admin_routes: Option<Router<Gateway>>,
    extra_public_routes: Option<Router>,
) -> Router {
    let oauth_callbacks = OAuthCallbackManager::new(gateway.clone());
    let crate::operations::RegisteredOperations(static_routes, catalog) =
        registry.unwrap_or_else(|| {
            operations()
                .into_registered()
                .expect("invalid built-in operations")
        });
    let mut static_routes = static_routes
        .layer(Extension(oauth_callbacks))
        .with_state(gateway.clone());
    let mut api = fixed_admin().router;
    // 静态注册器不与旧 extra_admin_routes / extra_public_routes 交叉预检。
    // 专业版迁移时同一路径只能挂载一次，否则 Axum 合并时会 panic。
    if let Some(extra_admin) = extra_admin_routes {
        api = api.merge(extra_admin);
    }
    let mut api = api.with_state(gateway.clone());
    let auth_mode = auth
        .as_ref()
        .map(|state| state.auth_provider.auth_mode())
        .unwrap_or("single_admin");
    static_routes = static_routes.layer(Extension(stats::CapabilityContext(
        capability_provider,
        auth_mode,
    )));
    // Catalog logos are public assets. Debug bundle downloads are separately authorized
    // by a single-use opaque ticket so browser navigation never exposes Admin credentials.
    let mut public_api = fixed_public()
        .router
        .merge(connect_clients::public().split_for_parts().0)
        .with_state(gateway.clone());
    if let Some(auth_state) = auth.clone() {
        let grants = stravia_admin::identity::cli::CliAuth::new(
            gateway.storage.clone(),
            auth_state.auth_provider.clone(),
            auth_state.authorizer.clone(),
        );
        let flow = cli::step_up::Flow::new(grants.clone(), gateway.clone(), auth_state.clone());
        api = api
            .merge(cli::devices_router(grants.clone()))
            .merge(flow.console());
        let (transition, entries) = cli_admin::router(gateway.clone(), &auth_state);
        public_api = public_api.merge(transition).merge(
            flow.client(catalog.clone())
                .layer(Extension(Arc::new(entries))),
        );
        static_routes = static_routes
            .layer(Extension(grants.clone()))
            .layer(Extension(auth_state.authorizer.clone()))
            .layer(middleware::from_fn_with_state(
                (flow, catalog.clone()),
                cli::step_up::authorize,
            ));
        public_api = public_api.merge(cli_tools::router(grants.clone(), gateway.clone()));
        if auth_state.mode == crate::AdminMode::Server {
            let flow = stravia_admin::identity::cli::device::DeviceFlow::new(grants.clone());
            api = api
                .merge(cli::browser_router(grants.clone()))
                .merge(cli::device::browser_router(flow.clone()));
            public_api = public_api
                .merge(cli::client_router(grants))
                .merge(cli::device::client_router(flow));
        }
    }
    let protect = |routes: Router| match &auth {
        Some(state) => routes
            .layer(Extension(state.authorizer.clone()))
            .layer(middleware::from_fn_with_state(state.clone(), require_admin)),
        None => routes,
    };
    let api = protect(api).merge(
        static_routes
            .layer(middleware::from_fn(crate::operations::normalize_failure))
            .layer(Extension(catalog)),
    );
    if let Some(extra_public) = extra_public_routes {
        public_api = public_api.merge(extra_public);
    }

    // Health probes are unauthenticated so K8s/load-balancers can reach them
    // without an admin token.
    let health_routes = Router::new()
        .route("/healthz", get(healthz_handler))
        .route("/readyz", get(readyz_handler))
        .with_state(gateway);

    let mut router = Router::new()
        .merge(health_routes)
        .nest("/api/v1", public_api.merge(api));
    if let Some(auth) = auth {
        router = router.merge(auth_router(auth));
    }
    router
}

async fn healthz_handler() -> impl IntoResponse {
    (StatusCode::OK, r#"{"status":"ok"}"#)
}

fn strip_weak_etag_prefix(tag: &str) -> &str {
    tag.strip_prefix("W/").unwrap_or(tag)
}

/// `If-None-Match` 是否命中给定的（带引号的）ETag；按 RFC 9110 §13.1.2 做弱比较，
/// 兼容反向代理在压缩响应时自动将强 ETag 改写为弱 ETag（`W/"..."`）；目录与观测正文端点共用。
fn request_matches_etag(request_headers: &HeaderMap, etag: &str) -> bool {
    let target = strip_weak_etag_prefix(etag.trim());
    request_headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value.split(',').any(|candidate| {
                let trimmed = candidate.trim();
                trimmed == "*" || strip_weak_etag_prefix(trimmed) == target
            })
        })
}

async fn readyz_handler(State(gw): State<Gateway>) -> impl IntoResponse {
    match gw.storage.bootstrap().health().await {
        Ok(h) if h.can_connect && h.schema_compatible => (StatusCode::OK, r#"{"status":"ok"}"#),
        Ok(h) if h.can_connect => (
            StatusCode::SERVICE_UNAVAILABLE,
            r#"{"status":"schema_pending"}"#,
        ),
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            r#"{"status":"unavailable"}"#,
        ),
    }
}

mod api_keys;
mod credential_protection;
mod media_generation;
mod models;
mod observations;
mod projects;
mod providers;
pub(crate) use providers::complete_provider_schemas;
#[path = "../../../plugin_output.rs"]
mod plugin_output;
mod settings;
mod stats;
mod status;
mod updates;
mod vendor_plugins;
mod web;
mod workers;

use observations::*;
use providers::*;
use settings::*;

use status::*;
use updates::*;

#[cfg(test)]
mod history_recall_catalog_tests;
#[cfg(test)]
mod project_features_tests;
#[cfg(test)]
mod project_observability_tests;
#[cfg(test)]
mod project_redaction_tests;
#[cfg(test)]
mod projects_tests;
#[cfg(test)]
mod tests;
