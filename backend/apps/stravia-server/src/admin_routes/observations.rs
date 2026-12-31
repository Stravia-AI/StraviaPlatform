use std::convert::Infallible;
use stravia_admin::GatewayAdminExt;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use serde::Deserialize;
use stravia_admin::{
    BundleRequest, BundleResourceKind, ClientErrorGroupQuery, ClientErrorQuery, ForestQuery,
    InteractionEventsQuery, ObservationQueryError, ObservationUpdate, PlatformErrorQuery,
    RejectionQuery, RootChangesQuery, UpstreamErrorQuery,
};
use stravia_core::Gateway;
pub(super) mod schema;
use super::cli::catalog::DiagnosticAccess;
use crate::operations::OperationRegistry;
use stravia_api_contract::{
    Action, ErrorEnvelope, ExecutableTask, Guard, Idempotency, OperationMeta, Permission, TaskSpec,
};
use utoipa_axum::routes;

pub(super) fn operations() -> OperationRegistry {
    let mut registry = OperationRegistry::default();
    macro_rules! register {
        ($handler:ident, $id:literal, $command:literal) => {{
            registry = registry
                .routes(routes!($handler))
                .expect("invalid observation route");
            registry.operations.push(OperationMeta {
                operation_id: $id,
                command: &["logs", $command],
                permissions: &[Permission {
                    resource: "observation",
                    action: Action::Read,
                }],
                guard: Guard::Direct,
                secret_output: false,
                idempotency: Idempotency::Idempotent,
                timeout_hint_secs: None,
                response_mode: None,
                dry_run: false,
                sources: &[],
            });
        }};
    }
    register!(
        interaction_forest,
        "observation_interaction_forest",
        "interactions"
    );
    register!(observation_contents, "observation_contents", "contents");
    register!(
        interaction_detail,
        "observation_interaction_detail",
        "interaction"
    );
    register!(
        interaction_events,
        "observation_interaction_events",
        "events"
    );
    register!(
        interaction_changes,
        "observation_interaction_changes",
        "changes"
    );
    register!(rejection_list, "observation_rejection_list", "rejections");
    register!(
        rejection_detail,
        "observation_rejection_detail",
        "rejection"
    );
    register!(
        client_error_list,
        "observation_client_error_list",
        "client-errors"
    );
    register!(
        client_error_groups,
        "observation_client_error_groups",
        "client-error-groups"
    );
    register!(
        client_error_detail,
        "observation_client_error_detail",
        "client-error"
    );
    register!(
        upstream_error_list,
        "observation_upstream_error_list",
        "upstream-errors"
    );
    register!(
        upstream_error_detail,
        "observation_upstream_error_detail",
        "upstream-error"
    );
    register!(observation_events, "observation_events", "watch");
    register!(interaction_live, "observation_interaction_live", "live");
    macro_rules! diagnostic {
        ($handler:ident,$id:literal,$command:literal,$action:ident,$guard:ident,$idem:ident,$secret:literal) => {{
            registry = registry
                .routes(routes!($handler))
                .expect("invalid diagnostic route");
            registry.operations.push(OperationMeta {
                operation_id: $id,
                command: &["logs", $command],
                permissions: &[Permission {
                    resource: "observation",
                    action: Action::$action,
                }],
                guard: Guard::$guard,
                secret_output: $secret,
                idempotency: Idempotency::$idem,
                timeout_hint_secs: None,
                response_mode: None,
                dry_run: false,
                sources: &[],
            });
        }};
    }
    diagnostic!(
        observation_debug,
        "observation_debug",
        "debug",
        Read,
        Direct,
        Idempotent,
        false
    );
    diagnostic!(
        clear_observation_debug,
        "observation_debug_clear",
        "clear-debug",
        Delete,
        Confirm,
        None,
        false
    );
    diagnostic!(
        platform_error_list,
        "observation_platform_error_list",
        "platform-errors",
        Read,
        Direct,
        Idempotent,
        false
    );
    diagnostic!(
        platform_error_detail,
        "observation_platform_error_detail",
        "platform-error",
        Read,
        Direct,
        Idempotent,
        false
    );
    diagnostic!(
        issue_platform_error_bundle_ticket,
        "observation_platform_error_bundle",
        "platform-error-bundle",
        ManageSecurity,
        Confirm,
        None,
        true
    );
    diagnostic!(
        clear_observation_history,
        "observation_history_clear",
        "clear-history",
        Delete,
        Confirm,
        None,
        false
    );
    diagnostic!(
        issue_interaction_bundle_ticket,
        "observation_interaction_bundle",
        "interaction-bundle",
        ManageSecurity,
        Confirm,
        None,
        true
    );
    diagnostic!(
        issue_rejection_bundle_ticket,
        "observation_rejection_bundle",
        "rejection-bundle",
        ManageSecurity,
        Confirm,
        None,
        true
    );

    registry.tasks.extend([
        TaskSpec::Executable(ExecutableTask {
            command: &["logs", "inspect"],
            operations: &[
                "observation_interaction_detail",
                "observation_interaction_events",
                "observation_contents",
            ],
        }),
        TaskSpec::Executable(ExecutableTask {
            command: &["logs", "follow"],
            operations: &[
                "observation_interaction_forest",
                "observation_events",
                "observation_interaction_changes",
                "observation_interaction_live",
            ],
        }),
        TaskSpec::Executable(ExecutableTask {
            command: &["logs", "diagnose"],
            operations: &[
                "observation_rejection_list",
                "observation_rejection_detail",
                "observation_client_error_list",
                "observation_client_error_groups",
                "observation_client_error_detail",
                "observation_upstream_error_list",
                "observation_upstream_error_detail",
            ],
        }),
    ]);
    registry
}

use axum::{
    RequestPartsExt,
    extract::FromRequestParts,
    http::{Method, request::Parts},
};
use std::sync::Arc;
use stravia_admin::identity::{
    AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef,
    cli::{CliAuth, CliError},
};

// 两种登录入口在认证后合流。GET 按实际路径和查询授权，POST 必须等嵌套 filters 解码后再授权。
struct ObservationAccess {
    user: AdminPrincipal,
    auth: CliAuth,
    authorizer: Arc<dyn AdminAuthorizer>,
}

impl ObservationAccess {
    async fn check(&self, project_id: Option<&str>, id: Option<&str>) -> Result<(), Response> {
        if let Some(project) = project_id {
            if project.is_empty() || project.trim() != project || project.contains(',') {
                return Err(observation_query_error(
                    ObservationQueryError::InvalidFilter.into(),
                ));
            }
            self.auth
                .require_project(&self.user, project)
                .await
                .map_err(super::cli::failure)?;
        } else if self.user.project_scopes.is_some() {
            return Err(super::cli::failure(CliError::Forbidden));
        }
        let resource = AdminResourceRef {
            kind: "observation",
            id,
            project_id,
        };
        if !super::cli::allows_resource(
            &self.user,
            self.authorizer.as_ref(),
            AdminAction::Read,
            &resource,
        )
        .await
        {
            return Err(super::cli::failure(CliError::Forbidden));
        }
        Ok(())
    }
}

struct ObservationRead(Option<ObservationAccess>);

impl FromRequestParts<Gateway> for ObservationRead {
    type Rejection = Response;
    async fn from_request_parts(parts: &mut Parts, _: &Gateway) -> Result<Self, Response> {
        let denied = || super::cli::failure(CliError::Forbidden);
        #[cfg(test)]
        if parts.extensions.get::<CliAuth>().is_none()
            && parts.extensions.get::<AdminPrincipal>().is_none()
        {
            return Ok(Self(None));
        }
        let access = ObservationAccess {
            user: parts.extensions.get().cloned().ok_or_else(denied)?,
            auth: parts.extensions.get().cloned().ok_or_else(denied)?,
            authorizer: parts.extensions.get().cloned().ok_or_else(denied)?,
        };
        let post = parts.method == Method::POST;
        for (key, _) in
            url::form_urlencoded::parse(parts.uri.query().unwrap_or_default().as_bytes())
        {
            if matches!(key.as_ref(), "scope" | "project_ids")
                || (post && matches!(key.as_ref(), "project" | "project_id"))
            {
                return Err(super::cli::failure(CliError::InvalidRequest));
            }
        }
        if !post {
            let Query(scope) = parts
                .extract::<Query<ProjectQuery>>()
                .await
                .map_err(IntoResponse::into_response)?;
            let Path(params) = parts
                .extract::<Path<Vec<(String, String)>>>()
                .await
                .map_err(IntoResponse::into_response)?;
            let id = params
                .iter()
                .find(|(name, _)| name == "id")
                .map(|(_, value)| value.as_str());
            access.check(scope.project_id.as_deref(), id).await?;
        }
        Ok(Self(Some(access)))
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct ProjectQuery {
    #[serde(alias = "project")]
    project_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct EventQuery {
    #[serde(default)]
    after: i64,
}

#[derive(Debug, Deserialize)]
pub(super) struct ContentQuery {
    ids: Option<String>,
    interaction_ids: Option<String>,
    interaction_id: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct BundleTicketInput {
    through_sequence: Option<i64>,
}

fn observation_json(data: impl serde::Serialize) -> Response {
    Json(schema::ObservationResult { data }).into_response()
}

/// 平台级错误（OAuth、插件网络、节点诊断等）不走 ADR-0088 用户正文脱敏链路，
/// HTTP 出口保留诊断脱敏防线，避免 flight_recorder 原始诊断文本直出。
fn platform_error_json(data: impl serde::Serialize) -> Response {
    let mut value = serde_json::json!(schema::ObservationResult { data });
    super::observation_output::scrub(&mut value);
    Json(value).into_response()
}

fn frame(value: serde_json::Value) -> String {
    value.to_string()
}

/// 传输层解析：`ids` 缺失按空列表处理，任何无法解析成整数的片段都判为非法 id；
/// 数量上限与正数约束由 Core 校验。
fn parse_content_ids(raw: Option<&str>) -> Result<Vec<i64>, ObservationQueryError> {
    let Some(raw) = raw.filter(|raw| !raw.is_empty()) else {
        return Ok(Vec::new());
    };
    raw.split(',')
        .map(|part| {
            if part.starts_with('0') || !part.bytes().all(|b| b.is_ascii_digit()) {
                return Err(ObservationQueryError::InvalidContentIds);
            }
            part.parse()
                .map_err(|_| ObservationQueryError::InvalidContentIds)
        })
        .collect()
}

/// 正文按当前凭据映射遮蔽，同一 id 的响应会随映射变化：浏览器可以缓存，
/// 但每次使用前必须带 `If-None-Match` 重新验证（`no-cache`），不得直接复用。
fn revalidated_headers(response: &mut Response, etag: &str) {
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(etag) {
        headers.insert(header::ETAG, value);
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
}

const WINDOW_ERRORS: &[&str] = &[
    "invalid_observation_filter",
    "invalid_observation_window",
    "observation_unavailable",
];
const DETAIL_ERRORS: &[&str] = &[
    "invalid_observation_filter",
    "not_found",
    "observation_unavailable",
];

#[utoipa::path(get,path="/observations/contents",operation_id="observation_contents",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::GET, &["invalid_observation_ids", "invalid_observation_filter", "observation_unavailable"])))),
    tag="observation",
params(("ids"=String,Query), ("interaction_ids"=String,Query,description="Comma-separated interaction IDs (1–64); interaction_id is accepted as an alias"), ("project_id"=Option<String>,Query), ("If-None-Match"=Option<String>,Header)),
responses((status=200,description="Contents",body=schema::ObservationResult<schema::ContentPage>, headers(("ETag"=String,description="Quoted representation validator"),("Cache-Control"=String,description="private, no-cache"))),(status=304,description="Not modified", headers(("ETag"=String,description="Quoted representation validator"),("Cache-Control"=String,description="private, no-cache"))),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn observation_contents(
    access: ObservationRead,
    State(gateway): State<Gateway>,
    Query(scope): Query<ProjectQuery>,
    request_headers: HeaderMap,
    query: Result<Query<ContentQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let Ok(Query(query)) = query else {
        return observation_query_error(ObservationQueryError::InvalidFilter.into());
    };
    let raw = match (query.interaction_ids, query.interaction_id) {
        (Some(a), Some(b)) if a != b => {
            return observation_query_error(ObservationQueryError::InvalidFilter.into());
        }
        (Some(a), _) | (_, Some(a)) => a,
        _ => String::new(),
    };
    let interactions: Vec<_> = raw.split(',').map(str::to_owned).collect();
    let ids = match parse_content_ids(query.ids.as_deref()) {
        Ok(ids) => ids,
        Err(error) => return observation_query_error(error.into()),
    };
    match gateway
        .admin()
        .observation_contents(&ids, &interactions, scope.project_id.as_deref())
        .await
    {
        Ok(batch) => {
            // 共享正文只需存在一个已授权引用。整个批次先授权，条件请求也不能绕过。
            if let Some(access) = access.0 {
                let mut decisions = std::collections::HashMap::new();
                for content in &batch.contents {
                    let mut allowed = false;
                    for id in batch.owners.get(&content.content_id).into_iter().flatten() {
                        allowed = match decisions.get(id) {
                            Some(grant) => *grant,
                            None => {
                                let grant = super::cli::allows_resource(
                                    &access.user,
                                    access.authorizer.as_ref(),
                                    AdminAction::Read,
                                    &AdminResourceRef {
                                        kind: "observation",
                                        id: Some(id),
                                        project_id: scope.project_id.as_deref(),
                                    },
                                )
                                .await;
                                decisions.insert(id, grant);
                                grant
                            }
                        };
                        if allowed {
                            break;
                        }
                    }
                    if !allowed {
                        return super::cli::failure(CliError::Forbidden);
                    }
                }
            }
            // HTTP 响应边界改变时递增版本；使沿用旧版本（obs-v4）的客户端缓存失效并重取。
            let etag = format!("\"obs-v5-{}\"", batch.etag);
            let mut response = if super::request_matches_etag(&request_headers, &etag) {
                StatusCode::NOT_MODIFIED.into_response()
            } else {
                observation_json(serde_json::json!({ "contents": batch.contents }))
            };
            revalidated_headers(&mut response, &etag);
            response
        }
        Err(error) => observation_query_error(error),
    }
}

#[utoipa::path(get,path="/observations/interactions",operation_id="observation_interaction_forest",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::GET, WINDOW_ERRORS)))),
    tag="observation",
params(("start_at"=Option<i64>,Query), ("end_at"=Option<i64>,Query), ("live_window"=Option<bool>,Query), ("anchor_at"=Option<i64>,Query), ("window_index"=Option<u32>,Query), ("cursor"=Option<String>,Query), ("limit"=Option<u32>,Query), ("provider"=Option<String>,Query), ("worker"=Option<String>,Query), ("model"=Option<String>,Query), ("api_key"=Option<String>,Query), ("project_id"=Option<String>,Query), ("status"=Option<String>,Query), ("min_runs"=Option<i64>,Query)),
responses((status=200,description="Interactions",body=schema::ObservationResult<schema::ForestPage>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn interaction_forest(
    _access: ObservationRead,
    State(gateway): State<Gateway>,
    Query(query): Query<ForestQuery>,
) -> Response {
    match gateway.admin().observation_forest(query).await {
        Ok(data) => observation_json(data),
        Err(error) => observation_query_error(error),
    }
}

#[utoipa::path(post,path="/observations/interactions/changes",operation_id="observation_interaction_changes",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::POST, WINDOW_ERRORS)))),
    tag="observation",
request_body=schema::RootChangesQuery,
responses((status=200,description="Changes",body=schema::ObservationResult<schema::RootChangesPage>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn interaction_changes(
    access: ObservationRead,
    State(gateway): State<Gateway>,
    Json(query): Json<RootChangesQuery>,
) -> Response {
    if let Some(access) = access.0
        && let Err(response) = access
            .check(query.filters.project_id.as_deref(), None)
            .await
    {
        return response;
    }
    match gateway.admin().observation_root_changes(query).await {
        Ok(data) => observation_json(data),
        Err(error) => observation_query_error(error),
    }
}

#[utoipa::path(get,path="/observations/interactions/{id}",operation_id="observation_interaction_detail",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::GET, DETAIL_ERRORS)))),
    tag="observation",
params(("id"=String,Path), ("start_at"=Option<i64>,Query), ("end_at"=Option<i64>,Query), ("live_window"=Option<bool>,Query), ("anchor_at"=Option<i64>,Query), ("window_index"=Option<u32>,Query), ("cursor"=Option<String>,Query), ("limit"=Option<u32>,Query), ("provider"=Option<String>,Query), ("worker"=Option<String>,Query), ("model"=Option<String>,Query), ("api_key"=Option<String>,Query), ("project_id"=Option<String>,Query), ("status"=Option<String>,Query), ("min_runs"=Option<i64>,Query)),
responses((status=200,description="Interaction",body=schema::ObservationResult<schema::InteractionDetail>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn interaction_detail(
    _access: ObservationRead,
    State(gateway): State<Gateway>,
    Path(id): Path<String>,
    Query(filters): Query<ForestQuery>,
) -> Response {
    match gateway.admin().observation_interaction(&id, filters).await {
        Ok(Some(data)) => observation_json(data),
        Ok(None) => not_found(),
        Err(error) => observation_query_error(error),
    }
}

#[utoipa::path(get,path="/observations/interactions/{id}/events",operation_id="observation_interaction_events",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::GET, &["invalid_observation_event_page", "invalid_observation_filter", "not_found", "observation_unavailable"])))),
    tag="observation",
params(("id"=String,Path), ("after_sequence"=Option<i64>,Query), ("before_sequence"=Option<i64>,Query), ("through_sequence"=Option<i64>,Query), ("limit"=Option<u32>,Query), ("project_id"=Option<String>,Query)),
responses((status=200,description="Events",body=schema::ObservationResult<schema::InteractionEventsPage>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn interaction_events(
    _access: ObservationRead,
    State(gateway): State<Gateway>,
    Query(scope): Query<ProjectQuery>,
    Path(id): Path<String>,
    Query(query): Query<InteractionEventsQuery>,
) -> Response {
    match gateway
        .admin()
        .observation_interaction_events(&id, query, scope.project_id.as_deref())
        .await
    {
        Ok(Some(data)) => observation_json(data),
        Ok(None) => not_found(),
        Err(error) => observation_query_error(error),
    }
}

#[utoipa::path(get,path="/observations/rejections",operation_id="observation_rejection_list",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::GET, WINDOW_ERRORS)))),
    tag="observation",
params(("start_at"=Option<i64>,Query), ("end_at"=Option<i64>,Query), ("anchor_at"=Option<i64>,Query), ("window_index"=Option<u32>,Query), ("cursor"=Option<String>,Query), ("limit"=Option<u32>,Query), ("project_id"=Option<String>,Query)),
responses((status=200,description="Rejections",body=schema::ObservationResult<schema::RejectionPage>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn rejection_list(
    _access: ObservationRead,
    State(gateway): State<Gateway>,
    Query(query): Query<RejectionQuery>,
) -> Response {
    match gateway.admin().observation_rejections(query).await {
        Ok(data) => observation_json(data),
        Err(error) => observation_query_error(error),
    }
}

#[utoipa::path(get,path="/observations/client-errors",operation_id="observation_client_error_list",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::GET, WINDOW_ERRORS)))),
    tag="observation",
params(("start_at"=Option<i64>,Query), ("end_at"=Option<i64>,Query), ("live_window"=Option<bool>,Query), ("anchor_at"=Option<i64>,Query), ("window_index"=Option<u32>,Query), ("cursor"=Option<String>,Query), ("limit"=Option<u32>,Query), ("provider"=Option<String>,Query), ("worker"=Option<String>,Query), ("model"=Option<String>,Query), ("api_key"=Option<String>,Query), ("project_id"=Option<String>,Query), ("type"=Option<String>,Query)),
responses((status=200,description="Client errors",body=schema::ObservationResult<schema::ClientErrorPage>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn client_error_list(
    _access: ObservationRead,
    State(gateway): State<Gateway>,
    Query(query): Query<ClientErrorQuery>,
) -> Response {
    match gateway.admin().client_errors(query).await {
        Ok(data) => observation_json(data),
        Err(error) => observation_query_error(error),
    }
}

#[utoipa::path(get,path="/observations/client-error-groups",operation_id="observation_client_error_groups",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::GET, WINDOW_ERRORS)))),
    tag="observation",
params(("start_at"=Option<i64>,Query), ("end_at"=Option<i64>,Query), ("live_window"=Option<bool>,Query), ("anchor_at"=Option<i64>,Query), ("window_index"=Option<u32>,Query), ("limit"=Option<u32>,Query), ("provider"=Option<String>,Query), ("worker"=Option<String>,Query), ("model"=Option<String>,Query), ("api_key"=Option<String>,Query), ("project_id"=String,Query), ("type"=Option<String>,Query)),
responses((status=200,description="Client error groups",body=schema::ObservationResult<schema::ClientErrorGroupPage>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn client_error_groups(
    _access: ObservationRead,
    State(gateway): State<Gateway>,
    Query(query): Query<ClientErrorGroupQuery>,
) -> Response {
    match gateway.admin().client_error_groups(query).await {
        Ok(data) => observation_json(data),
        Err(error) => observation_query_error(error),
    }
}

#[utoipa::path(get,path="/observations/client-errors/{kind}/{id}",operation_id="observation_client_error_detail",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::GET, DETAIL_ERRORS)))),
    tag="observation",
params(("kind"=String,Path), ("id"=String,Path), ("project_id"=Option<String>,Query)),
responses((status=200,description="Client error",body=schema::ObservationResult<schema::ClientErrorDetail>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn client_error_detail(
    _access: ObservationRead,
    State(gateway): State<Gateway>,
    Query(scope): Query<ProjectQuery>,
    Path((kind, id)): Path<(String, String)>,
) -> Response {
    match gateway
        .admin()
        .client_error_detail(&kind, &id, scope.project_id)
        .await
    {
        Ok(Some(data)) => observation_json(data),
        Ok(None) => not_found(),
        Err(error) => observation_query_error(error),
    }
}

#[utoipa::path(get,path="/observations/upstream-errors",operation_id="observation_upstream_error_list",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::GET, WINDOW_ERRORS)))),
    tag="observation",
params(("start_at"=Option<i64>,Query), ("end_at"=Option<i64>,Query), ("live_window"=Option<bool>,Query), ("anchor_at"=Option<i64>,Query), ("window_index"=Option<u32>,Query), ("cursor"=Option<String>,Query), ("limit"=Option<u32>,Query), ("provider"=Option<String>,Query), ("worker"=Option<String>,Query), ("model"=Option<String>,Query), ("api_key"=Option<String>,Query), ("project_id"=Option<String>,Query), ("outcome"=Option<String>,Query)),
responses((status=200,description="Upstream errors",body=schema::ObservationResult<schema::UpstreamErrorPage>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn upstream_error_list(
    _access: ObservationRead,
    State(gateway): State<Gateway>,
    Query(query): Query<UpstreamErrorQuery>,
) -> Response {
    match gateway.admin().upstream_errors(query).await {
        Ok(data) => observation_json(data),
        Err(error) => observation_query_error(error),
    }
}

#[utoipa::path(get,path="/observations/upstream-errors/{id}",operation_id="observation_upstream_error_detail",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::GET, DETAIL_ERRORS)))),
    tag="observation",
params(("id"=String,Path), ("project_id"=Option<String>,Query)),
responses((status=200,description="Upstream error",body=schema::ObservationResult<schema::UpstreamErrorDetail>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn upstream_error_detail(
    _access: ObservationRead,
    State(gateway): State<Gateway>,
    Query(scope): Query<ProjectQuery>,
    Path(id): Path<String>,
) -> Response {
    match gateway
        .admin()
        .upstream_error_detail(&id, scope.project_id)
        .await
    {
        Ok(Some(data)) => observation_json(data),
        Ok(None) => not_found(),
        Err(error) => observation_query_error(error),
    }
}

#[utoipa::path(get,path="/observations/rejections/{id}",operation_id="observation_rejection_detail",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::GET, DETAIL_ERRORS)))),
    tag="observation",
params(("id"=String,Path), ("project_id"=Option<String>,Query)),
responses((status=200,description="Rejection",body=schema::ObservationResult<schema::RejectionDetail>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn rejection_detail(
    _access: ObservationRead,
    State(gateway): State<Gateway>,
    Query(scope): Query<ProjectQuery>,
    Path(id): Path<String>,
) -> Response {
    match gateway
        .admin()
        .observation_rejection(&id, scope.project_id.as_deref())
        .await
    {
        Ok(Some(data)) => observation_json(data),
        Ok(None) => not_found(),
        Err(_) => observation_unavailable(),
    }
}

#[utoipa::path(get,path="/observations/events",operation_id="observation_events",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::GET, &["invalid_observation_filter"])))),
    tag="observation",
params(("after"=Option<i64>,Query), ("project_id"=Option<String>,Query)),
responses((status=200,description="Watch",body=schema::ObservationFrame,content_type="text/event-stream"),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn observation_events(
    _access: ObservationRead,
    State(gateway): State<Gateway>,
    Query(scope): Query<ProjectQuery>,
    Query(query): Query<EventQuery>,
) -> Response {
    let stream = match scope.project_id {
        Some(project) => gateway
            .admin()
            .project_observation_subscribe(query.after, project),
        None => gateway.admin().observation_subscribe(query.after),
    }
    .filter_map(|update| async move {
        let event = match update {
            ObservationUpdate::Change(observation) => Event::default()
                .event("observation")
                .id(observation.sequence.to_string())
                .data(frame(serde_json::json!(observation))),
            ObservationUpdate::ResetRequired { snapshot_sequence } => {
                Event::default().event("reset_required").data(
                    serde_json::json!({
                        "reset_required": true,
                        "snapshot_sequence": snapshot_sequence,
                    })
                    .to_string(),
                )
            }
            ObservationUpdate::Event(_)
            | ObservationUpdate::LiveContent(_)
            | ObservationUpdate::LiveSnapshot { .. }
            | ObservationUpdate::LiveGap { .. }
            | ObservationUpdate::LiveFinished { .. } => return None,
        };
        Some(Ok::<_, Infallible>(event))
    });

    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

#[utoipa::path(get,path="/observations/interactions/{id}/live",operation_id="observation_interaction_live",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::GET, DETAIL_ERRORS)))),
    tag="observation",
params(("id"=String,Path), ("project_id"=Option<String>,Query)),
responses((status=200,description="Live",body=schema::LiveFrame,content_type="text/event-stream"),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn interaction_live(
    _access: ObservationRead,
    State(gateway): State<Gateway>,
    Query(scope): Query<ProjectQuery>,
    Path(id): Path<String>,
) -> Response {
    let stream = match gateway
        .admin()
        .observation_subscribe_live(id, scope.project_id.as_deref())
        .await
    {
        Ok(Some(stream)) => stream,
        Ok(None) => return not_found(),
        Err(_) => {
            tracing::warn!("live observation subscription failed");
            return observation_unavailable();
        }
    };
    let stream = stream.filter_map(|update| async move {
        let event = match update {
                ObservationUpdate::LiveContent(block) => Event::default()
                    .event("live_content")
                    .data(frame(serde_json::json!(block))),
                ObservationUpdate::LiveSnapshot { blocks } => Event::default()
                    .event("live_snapshot")
                    .data(frame(serde_json::json!({ "blocks": blocks }))),
                ObservationUpdate::LiveGap { interaction_id, run_id, reason } => Event::default()
                    .event("live_gap")
                    .data(frame(serde_json::json!({ "interaction_id": interaction_id, "run_id": run_id, "reason": reason }))),
                ObservationUpdate::LiveFinished { interaction_id, run_id } => Event::default()
                    .event("live_finished")
                    .data(frame(serde_json::json!({ "interaction_id": interaction_id, "run_id": run_id }))),
                ObservationUpdate::Event(_)
                | ObservationUpdate::Change(_)
                | ObservationUpdate::ResetRequired { .. } => return None,
            };
            Some(Ok::<_, Infallible>(event))
        });

    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

#[utoipa::path(get,path="/observations/debug",operation_id="observation_debug",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::GET, &[])))),
    tag="observation",
responses((status=200,description="debug",body=schema::ObservationResult<schema::DebugState>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn observation_debug(_access: DiagnosticAccess, State(gateway): State<Gateway>) -> Response {
    observation_json(gateway.admin().observation_debug())
}

#[utoipa::path(delete,path="/observations/debug",operation_id="observation_debug_clear",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::DELETE, &["observation_unavailable"])))),
    tag="observation",
responses((status=200,description="clear-debug",body=schema::ObservationResult<schema::DebugState>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn clear_observation_debug(
    _access: DiagnosticAccess,
    State(gateway): State<Gateway>,
) -> Response {
    match gateway.admin().clear_observation_debug().await {
        Ok(data) => observation_json(data),
        Err(_) => observation_unavailable(),
    }
}

#[utoipa::path(get,path="/observations/platform-errors",operation_id="observation_platform_error_list",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::GET, &[])))),
    tag="observation",
params(("domain"=Option<String>,Query),("subject_id"=Option<String>,Query),("start_at"=Option<i64>,Query),("end_at"=Option<i64>,Query),("limit"=Option<u32>,Query),("cursor"=Option<String>,Query)),
responses((status=200,description="platform-errors",body=schema::ObservationResult<schema::PlatformErrorPage>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn platform_error_list(
    _access: DiagnosticAccess,
    State(gateway): State<Gateway>,
    Query(query): Query<PlatformErrorQuery>,
) -> Response {
    platform_error_json(gateway.admin().observation_platform_errors(query))
}

#[utoipa::path(get,path="/observations/platform-errors/{id}",operation_id="observation_platform_error_detail",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::GET, &["platform_error_not_found"])))),
    tag="observation",
params(("id"=String,Path)),
responses((status=200,description="platform-error",body=schema::ObservationResult<schema::PlatformErrorDetail>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn platform_error_detail(
    _access: DiagnosticAccess,
    State(gateway): State<Gateway>,
    Path(id): Path<String>,
) -> Response {
    match gateway.admin().observation_platform_error(&id) {
        Some(detail) => platform_error_json(detail),
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": "platform_error_not_found",
                "code": "platform_error_not_found",
            })),
        )
            .into_response(),
    }
}

#[utoipa::path(post,path="/observations/platform-errors/{id}/debug-bundle-tickets",operation_id="observation_platform_error_bundle",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::POST, &["bundle_unavailable"])))),
    tag="observation",
params(("id"=String,Path)),
request_body=BundleTicketInput,
responses((status=200,description="platform-error-bundle",body=schema::ObservationResult<schema::DownloadTicket>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn issue_platform_error_bundle_ticket(
    _access: DiagnosticAccess,
    State(gateway): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<BundleTicketInput>,
) -> Response {
    issue_bundle_ticket(
        gateway,
        BundleResourceKind::PlatformOp,
        id,
        input.through_sequence,
        None,
    )
    .await
}

#[utoipa::path(delete,path="/observations/history",operation_id="observation_history_clear",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::DELETE, &["observation_unavailable"])))),
    tag="observation",
responses((status=200,description="clear-history",body=schema::ObservationResult<schema::ClearHistoryResult>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn clear_observation_history(
    _access: DiagnosticAccess,
    State(gateway): State<Gateway>,
) -> Response {
    match gateway.admin().clear_observation_history().await {
        Ok(data) => observation_json(data),
        Err(_) => observation_unavailable(),
    }
}

#[utoipa::path(post,path="/observations/interactions/{id}/debug-bundle-tickets",operation_id="observation_interaction_bundle",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::POST, &["not_found", "bundle_unavailable"])))),
    tag="observation",
params(("id"=String,Path),("project_id"=Option<String>,Query)),
request_body=BundleTicketInput,
responses((status=200,description="interaction-bundle",body=schema::ObservationResult<schema::DownloadTicket>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn issue_interaction_bundle_ticket(
    _access: DiagnosticAccess,
    State(gateway): State<Gateway>,
    Query(scope): Query<ProjectQuery>,
    Path(id): Path<String>,
    Json(input): Json<BundleTicketInput>,
) -> Response {
    issue_bundle_ticket(
        gateway,
        BundleResourceKind::Interaction,
        id,
        input.through_sequence,
        scope.project_id,
    )
    .await
}

#[utoipa::path(post,path="/observations/rejections/{id}/debug-bundle-tickets",operation_id="observation_rejection_bundle",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::POST, &["not_found", "bundle_unavailable"])))),
    tag="observation",
params(("id"=String,Path),("project_id"=Option<String>,Query)),
request_body=BundleTicketInput,
responses((status=200,description="rejection-bundle",body=schema::ObservationResult<schema::DownloadTicket>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn issue_rejection_bundle_ticket(
    _access: DiagnosticAccess,
    State(gateway): State<Gateway>,
    Query(scope): Query<ProjectQuery>,
    Path(id): Path<String>,
    Json(input): Json<BundleTicketInput>,
) -> Response {
    issue_bundle_ticket(
        gateway,
        BundleResourceKind::RejectedRequest,
        id,
        input.through_sequence,
        scope.project_id,
    )
    .await
}

async fn issue_bundle_ticket(
    gateway: Gateway,
    kind: BundleResourceKind,
    resource_id: String,
    through_sequence: Option<i64>,
    project: Option<String>,
) -> Response {
    let admin = gateway.admin();
    let request = BundleRequest {
        kind,
        resource_id,
        through_sequence,
    };
    let ticket = match project {
        Some(project) => {
            admin
                .issue_project_observation_bundle_ticket(request, &project)
                .await
        }
        None => admin
            .issue_observation_bundle_ticket(request)
            .await
            .map(Some),
    };
    let mut response = match ticket {
        Ok(Some(data)) => observation_json(data),
        Ok(None) => not_found(),
        Err(_) => bundle_unavailable(),
    };
    apply_download_safety_headers(response.headers_mut());
    response
}

pub(crate) fn public_download() -> utoipa_axum::router::UtoipaMethodRouter<Gateway> {
    routes!(consume_bundle_ticket)
}

#[derive(serde::Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct BundleUnavailable {
    error: String,
    code: String,
}

#[utoipa::path(get,path="/observations/debug-bundles/{ticket}",operation_id="download_observation_bundle",tag="observation",params(("ticket"=String,Path)),responses((status=200,description="One-time diagnostic archive",body=inline(super::BinaryBody),content_type="application/zip"),(status=404,description="Ticket unavailable",body=BundleUnavailable)))]
async fn consume_bundle_ticket(
    State(gateway): State<Gateway>,
    Query(scope): Query<ProjectQuery>,
    Path(ticket): Path<String>,
) -> Response {
    // The one-time URL identifies an immutable snapshot; it cannot be retargeted.
    if scope.project_id.is_some() {
        return bundle_unavailable();
    }
    let mut response = match gateway
        .admin()
        .consume_observation_bundle_ticket(&ticket)
        .await
    {
        Ok(stream) => {
            let mut response = Response::new(Body::from_stream(stream));
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/zip"),
            );
            response.headers_mut().insert(
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static(
                    "attachment; filename=\"stravia-observation-debug-bundle.zip\"",
                ),
            );
            response
        }
        Err(_) => bundle_unavailable(),
    };
    apply_download_safety_headers(response.headers_mut());
    response
}

pub(super) fn apply_download_safety_headers(headers: &mut HeaderMap) {
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
}

fn bundle_unavailable() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(BundleUnavailable {
            error: "bundle_unavailable".into(),
            code: "bundle_unavailable".into(),
        }),
    )
        .into_response()
}

fn observation_query_error(error: anyhow::Error) -> Response {
    if let Some(error) = error.downcast_ref::<ObservationQueryError>() {
        let code = match error {
            ObservationQueryError::InvalidEventPage => "invalid_observation_event_page",
            ObservationQueryError::InvalidFilter => "invalid_observation_filter",
            ObservationQueryError::InvalidContentIds => "invalid_observation_ids",
            ObservationQueryError::IncompleteWindow | ObservationQueryError::InvalidWindow => {
                return crate::operations::reject_with(
                    StatusCode::BAD_REQUEST,
                    "invalid_observation_window",
                    &error.to_string(),
                    serde_json::json!({"hint":super::LOG_WINDOW,"suggested":{"start_at":1735689600000_i64,"end_at":1735690500000_i64}}),
                );
            }
        };
        return crate::operations::reject(StatusCode::BAD_REQUEST, code, &error.to_string());
    }
    observation_unavailable()
}

fn observation_unavailable() -> Response {
    crate::operations::ServerFailure::new("observation_unavailable")
        .response(StatusCode::SERVICE_UNAVAILABLE)
}

fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({ "error": "not_found", "code": "not_found" })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[tokio::test]
    async fn platform_error_json_scrubs_secrets_while_preserving_benign_diagnostics() {
        let payload = serde_json::json!({
            "items": [
                {
                    "id": "op_1",
                    "domain": "oauth_refresh",
                    "error_code": "oauth_refresh_failed",
                    "message": "refresh_token=rt_secret_123&client_secret=cs_secret_456"
                },
                {
                    "id": "op_2",
                    "domain": "plugin_network",
                    "error_code": "upstream_error",
                    "message": "Invalid key sk-ant-api03-REALKEY1234567890"
                },
                {
                    "id": "op_3",
                    "domain": "provider_allowance",
                    "error_code": "allowance_exhausted",
                    "message": "daily quota reached"
                }
            ]
        });
        let response = platform_error_json(payload);
        let bytes = to_bytes(response.into_body(), 1024 * 64).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let raw = body.to_string();
        assert!(!raw.contains("rt_secret_123"), "{raw}");
        assert!(!raw.contains("cs_secret_456"), "{raw}");
        assert!(!raw.contains("sk-ant-api03-REALKEY1234567890"), "{raw}");
        assert_eq!(body["data"]["items"][0]["message"], "[redacted]");
        assert_eq!(body["data"]["items"][1]["message"], "[redacted]");
        assert_eq!(body["data"]["items"][2]["message"], "daily quota reached");
    }
}
