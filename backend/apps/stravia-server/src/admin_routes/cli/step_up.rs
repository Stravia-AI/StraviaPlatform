//! 批准面只经 require_admin；CLI OAuth 只可发起、查询自己的状态和消费。
use super::catalog::{Catalog, ManagementCatalog};
use super::{
    AdminPrincipal, CliAuth, CliError, Extension, HeaderMap, Json, Path, Query, Response, Router,
    State, StatusCode, bearer_token, failure, get, header, json, post, success,
};
use crate::http_auth::{AdminHttpState, require_admin};
use axum::{
    extract::{MatchedPath, Request},
    middleware::Next,
    response::IntoResponse,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use stravia_admin::{
    GatewayAdminExt,
    identity::{
        AdminAction, AdminResourceRef,
        cli::step_up::{Binding, Prompt, Status, StepUpApproval},
    },
};
use stravia_api_contract::{API_KEY_REVEAL, ErrorEnvelope, Guard};
use stravia_core::Gateway;
use utoipa::ToSchema;

pub(crate) const HEADER: &str = "x-stravia-approval";
#[derive(Clone)]
pub(in crate::admin_routes) struct Flow {
    auth: CliAuth,
    gateway: Gateway,
    state: AdminHttpState,
    approvals: StepUpApproval,
}

impl Flow {
    pub(in crate::admin_routes) fn new(
        auth: CliAuth,
        gateway: Gateway,
        state: AdminHttpState,
    ) -> Self {
        Self {
            auth,
            gateway,
            state,
            approvals: StepUpApproval::default(),
        }
    }
    pub(in crate::admin_routes) fn client(&self, catalog: Arc<Catalog>) -> Router {
        Router::new()
            .route("/cli/v2/approvals", post(start))
            .route("/cli/v2/approvals/{id}/status", get(status))
            .route(
                "/cli/v2/catalog",
                get(management_catalog).layer(Extension(catalog)),
            )
            .with_state(self.clone())
    }
    pub(in crate::admin_routes) fn console(&self) -> Router {
        Router::new()
            .route("/cli/v2/approvals/{id}", get(inspect).post(decide))
            .route("/cli/v2/approvals/pending", get(pending))
            .with_state(self.clone())
    }
    async fn user(&self, headers: &HeaderMap) -> Result<AdminPrincipal, CliError> {
        let token = bearer_token(headers).ok_or(CliError::Unauthorized)?;
        Ok(self.auth.authenticate(token).await?.user)
    }
    async fn binding(
        &self,
        user: &AdminPrincipal,
        target: String,
        project: Option<&str>,
    ) -> Result<(Binding, String), CliError> {
        if API_KEY_REVEAL.guard != Guard::StepUpApproval
            || project.is_some_and(|p| p.trim() != p || p.is_empty())
        {
            return Err(CliError::InvalidRequest);
        }
        let actual = self
            .gateway
            .admin()
            .reveal_project(user, self.state.authorizer.as_ref(), &target, project)
            .await
            .map_err(|error| {
                if stravia_admin::is_storage_error(&error) {
                    CliError::Unavailable(error)
                } else {
                    CliError::Forbidden
                }
            })?;
        self.auth.require_project(user, &actual).await?;
        Ok((
            Binding::new(
                API_KEY_REVEAL.operation_id,
                target,
                actual.clone(),
                json!({"project_id":project,"body":null}),
            ),
            actual,
        ))
    }
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct StartApproval {
    operation_id: String,
    target_key: String,
    project_id: Option<String>,
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct ApprovalDecision {
    approved: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    project_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogSelection {
    project_id: Option<String>,
    #[serde(default)]
    global: bool,
    schemas: Option<String>,
    command: Option<String>,
    operation: Option<String>,
    view: Option<String>,
    group: Option<String>,
    search: Option<String>,
    section: Option<String>,
    schema: Option<String>,
}

#[derive(Serialize, ToSchema)]
struct ApprovalIssued {
    id: String,
    credential: String,
    expires_at: i64,
    verification_uri: String,
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum ApprovalStatus {
    Pending,
    Approved,
    Denied,
    Consumed,
}

impl From<Status> for ApprovalStatus {
    fn from(status: Status) -> Self {
        match status {
            Status::Pending => Self::Pending,
            Status::Approved => Self::Approved,
            Status::Denied => Self::Denied,
            Status::Consumed => Self::Consumed,
        }
    }
}

#[derive(Serialize, ToSchema)]
struct ApprovalState {
    status: ApprovalStatus,
}

#[derive(Serialize, ToSchema)]
struct ApprovalPrompt {
    id: String,
    requester: String,
    operation_id: &'static str,
    target_key: String,
    project_id: String,
    expires_at: i64,
    status: ApprovalStatus,
}

impl From<Prompt> for ApprovalPrompt {
    fn from(prompt: Prompt) -> Self {
        Self {
            id: prompt.id,
            requester: prompt.requester,
            operation_id: prompt.operation_id,
            target_key: prompt.target_key,
            project_id: prompt.project_id,
            expires_at: prompt.expires_at,
            status: prompt.status.into(),
        }
    }
}

#[derive(Serialize, ToSchema)]
struct PendingApproval {
    #[schema(required)]
    pending: Option<ApprovalPrompt>,
}

#[derive(utoipa::OpenApi)]
#[openapi(
    paths(start, status, inspect, decide, pending, management_catalog),
    components(schemas(
        StartApproval,
        ApprovalDecision,
        ApprovalIssued,
        ApprovalState,
        ApprovalStatus,
        ApprovalPrompt,
        PendingApproval,
        ManagementCatalog
    ))
)]
pub(crate) struct ControlApi;

#[utoipa::path(post,path="/cli/v2/approvals",operation_id="cli_start_approval",request_body=StartApproval,responses((status=200,description="One-time credential and confirmation URL. Never log the credential.",body=ApprovalIssued),(status=503,description="Approval service unavailable",body=ErrorEnvelope)),security(("cliOAuth"=[])))]
async fn start(
    State(flow): State<Flow>,
    headers: HeaderMap,
    input: Result<Json<StartApproval>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let user = match flow.user(&headers).await {
        Ok(user) => user,
        Err(CliError::Unavailable(_)) => {
            return unavailable("auth_unavailable", "Authentication service unavailable.");
        }
        Err(e) => return failure(e),
    };
    let Ok(Json(input)) = input else {
        return failure(CliError::InvalidRequest);
    };
    if input.operation_id != API_KEY_REVEAL.operation_id {
        return failure(CliError::InvalidRequest);
    }
    let (binding, _) = match flow
        .binding(&user, input.target_key, input.project_id.as_deref())
        .await
    {
        Ok(value) => value,
        Err(CliError::Unavailable(_)) => return storage_unavailable(),
        Err(e) => return failure(e),
    };
    match flow.approvals.start(&user, binding) {
        Ok(issue) => success(ApprovalIssued {
            verification_uri: format!("/cli/authorize?approval={}", issue.id),
            id: issue.id,
            credential: issue.credential,
            expires_at: issue.expires_at,
        }),
        Err(CliError::Unavailable(_)) => {
            unavailable("temporarily_unavailable", "Approval service unavailable.")
        }
        Err(e) => failure(e),
    }
}

#[utoipa::path(get,path="/cli/v2/approvals/{id}/status",operation_id="cli_approval_status",params(("id"=String,Path)),responses((status=200,description="Current approval status",body=ApprovalState)),security(("cliOAuth"=[])))]
async fn status(State(flow): State<Flow>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let user = match flow.user(&headers).await {
        Ok(user) => user,
        Err(e) => return failure(e),
    };
    match flow.approvals.status(&user, &id) {
        Ok(status) => success(ApprovalState {
            status: status.into(),
        }),
        Err(e) => failure(e),
    }
}

#[utoipa::path(get,path="/cli/v2/approvals/{id}",operation_id="cli_inspect_approval",params(("id"=String,Path)),responses((status=200,description="Review a request without its credential",body=ApprovalPrompt)))]
async fn inspect(
    State(flow): State<Flow>,
    Extension(user): Extension<AdminPrincipal>,
    Path(id): Path<String>,
) -> Response {
    match flow.approvals.prompt(&user, Some(&id)) {
        Some(prompt) => success(ApprovalPrompt::from(prompt)),
        None => failure(CliError::Forbidden),
    }
}

#[utoipa::path(get,path="/cli/v2/approvals/pending",operation_id="cli_pending_approval",responses((status=200,description="Oldest pending request",body=PendingApproval)))]
async fn pending(State(flow): State<Flow>, Extension(user): Extension<AdminPrincipal>) -> Response {
    success(PendingApproval {
        pending: flow.approvals.prompt(&user, None).map(ApprovalPrompt::from),
    })
}

#[utoipa::path(post,path="/cli/v2/approvals/{id}",operation_id="cli_decide_approval",params(("id"=String,Path)),request_body=ApprovalDecision,responses((status=204,description="Decision recorded")))]
async fn decide(
    State(flow): State<Flow>,
    Extension(user): Extension<AdminPrincipal>,
    Path(id): Path<String>,
    input: Result<Json<ApprovalDecision>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(Json(input)) = input else {
        return failure(CliError::InvalidRequest);
    };
    match flow.approvals.decide(&user, &id, input.approved) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => failure(e),
    }
}

#[utoipa::path(get,path="/cli/v2/catalog",operation_id="cli_management_catalog",params(("project_id"=Option<String>,Query),("global"=Option<bool>,Query),("schemas"=Option<String>,Query,description="Use none to omit component schemas."),("operation"=Option<String>,Query,description="Select by operation_id or space-separated command path."),("command"=Option<String>,Query,description="Execution metadata under a space-separated command path; view=paths lists matching paths only."),("view"=Option<String>,Query,description="groups, commands or paths"),("group"=Option<String>,Query),("search"=Option<String>,Query),("section"=Option<String>,Query,description="skeleton, request, response or all"),("schema"=Option<String>,Query,description="Select a reachable schema by name.")),responses((status=304,description="Catalog unchanged"),(status=200,description="Static management commands and tasks",body=ManagementCatalog)),security(("cliOAuth"=[])))]
async fn management_catalog(
    State(flow): State<Flow>,
    Extension(catalog): Extension<Arc<Catalog>>,
    headers: HeaderMap,
    Query(selection): Query<CatalogSelection>,
) -> Response {
    let Some(token) = bearer_token(&headers) else {
        return failure(CliError::Unauthorized);
    };
    let session = match flow.auth.authenticate(token).await {
        Ok(session) => session,
        Err(e) => return failure(e),
    };
    let explicit = selection.project_id.is_some();
    let project = selection.project_id.unwrap_or(session.default_project_id);
    let selected = if selection.global {
        if explicit {
            return failure(CliError::InvalidRequest);
        }
        None
    } else {
        match flow.auth.require_project(&session.user, &project).await {
            Ok(()) => Some(project.as_str()),
            Err(CliError::Forbidden) if !explicit => None,
            Err(e) => return failure(e),
        }
    };
    let execution = selection.command.is_some();
    let discovery =
        selection.view.is_some() || selection.group.is_some() || selection.search.is_some();
    let project_section = selection.section.is_some() || selection.schema.is_some();
    if !matches!(selection.schemas.as_deref(), None | Some("none"))
        || if execution {
            selection.operation.is_some()
                || selection.group.is_some()
                || selection.search.is_some()
                || !matches!(selection.view.as_deref(), None | Some("paths"))
        } else {
            !matches!(
                selection.view.as_deref(),
                None | Some("groups" | "commands")
            )
        }
        || !matches!(
            selection.section.as_deref(),
            None | Some("skeleton" | "request" | "response" | "all")
        )
        || discovery && selection.operation.is_some()
        || project_section && (selection.operation.is_none() || selection.schemas.is_some())
        || selection.schema.is_some() && selection.section.as_deref() == Some("skeleton")
    {
        return failure(CliError::InvalidRequest);
    }
    let Ok(view) = catalog
        .selected_view(
            &session.user,
            flow.state.authorizer.as_ref(),
            selected,
            &flow.gateway.admin(),
            selection.operation.as_deref(),
            selection.schemas.is_none() && !discovery && !execution,
        )
        .await
    else {
        return storage_unavailable();
    };
    if let Some(prefix) = selection.command {
        return super::conditional_json(&headers, view.execution(&prefix, discovery));
    }
    if selection.operation.is_some() && view.commands.is_empty() {
        let mut error = ErrorEnvelope::new("operation_not_found", "Operation not found.");
        error.params = view
            .suggestion
            .map(|id| serde_json::json!({"did_you_mean":id}));
        return (StatusCode::NOT_FOUND, success(error)).into_response();
    }
    if discovery {
        return super::conditional_json(
            &headers,
            view.discovery(
                selection.view.as_deref() == Some("groups"),
                selection.group.as_deref(),
                selection.search.as_deref(),
            ),
        );
    }
    if project_section {
        let Some(description) = view.description(
            selection.section.as_deref().unwrap_or("all"),
            selection.schema.as_deref(),
        ) else {
            return (
                StatusCode::NOT_FOUND,
                success(ErrorEnvelope::new(
                    "schema_not_found",
                    "Schema not found for this operation.",
                )),
            )
                .into_response();
        };
        return super::conditional_json(
            &headers,
            serde_json::json!({"version":2,"commands":[],"description":description}),
        );
    }
    super::conditional_json(&headers, view)
}

#[derive(Clone)]
pub(in crate::admin_routes) struct ApprovedProject(pub String);

pub(in crate::admin_routes) fn storage_unavailable() -> Response {
    unavailable("STORAGE_ERROR", "Storage operation failed.")
}

fn unavailable(code: &'static str, message: &'static str) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        success(ErrorEnvelope {
            code: code.into(),
            message: message.into(),
            field: None,
            params: None,
            blockers: None,
            commit_state: stravia_api_contract::CommitState::None,
            retryable: false,
        }),
    )
        .into_response()
}

fn denied(user: &AdminPrincipal, missing: bool) -> Response {
    tracing::info!(target:"stravia::audit",principal_user_id=%user.user_id,operation_id=API_KEY_REVEAL.operation_id,outcome="rejected","CLI reveal");
    (StatusCode::FORBIDDEN,success(json!({"code":if missing {"STEP_UP_REQUIRED"} else {"STEP_UP_DENIED"},"error":"Request a new one-time approval.","params":{"approval_path":"/api/v1/cli/v2/approvals","operation_id":API_KEY_REVEAL.operation_id}}))).into_response()
}

pub(crate) fn is_project_filter(name: &str) -> bool {
    matches!(name, "project_id" | "project" | "project_ids" | "scope")
}
/// 仅匹配已注册且显式支持 CLI 的方法和路径。绝不为 CLI 构造管理会话。
pub(in crate::admin_routes) async fn authorize(
    State((flow, catalog)): State<(Flow, Arc<Catalog>)>,
    mut request: Request,
    next: Next,
) -> Response {
    if !request.headers().contains_key(header::AUTHORIZATION) {
        return require_admin(State(flow.state), request, next).await;
    }
    let user = match flow.user(request.headers()).await {
        Ok(user) => user,
        Err(CliError::Unauthorized)
            if flow.state.mode == crate::AdminMode::Desktop
                && !request.headers().contains_key(HEADER) =>
        {
            return require_admin(State(flow.state), request, next).await;
        }
        Err(CliError::Unavailable(_)) => {
            return unavailable("auth_unavailable", "Authentication service unavailable.");
        }
        Err(error) => return failure(error),
    };
    if request.headers().get_all(HEADER).iter().count() > 1
        || request
            .headers()
            .get_all(header::AUTHORIZATION)
            .iter()
            .count()
            != 1
    {
        return denied(&user, false);
    }
    let Some(operation) = request
        .extensions()
        .get::<MatchedPath>()
        .and_then(|path| catalog.lookup(request.method(), path.as_str()))
    else {
        return failure(CliError::Forbidden);
    };
    use axum::RequestExt;
    if operation.guard() != Guard::StepUpApproval {
        if request.headers().contains_key(HEADER) {
            return failure(CliError::InvalidRequest);
        }
        if let Some(action) = operation.deferred_action() {
            let project = match operation.read_project(request.uri()) {
                Ok(project) => project,
                Err(error) => return failure(error),
            };
            let mut route = AdminResourceRef::new("http_route", Some(request.uri().path()));
            route.project_id = project.as_deref();
            if request.method() == axum::http::Method::POST && operation.observation() {
                crate::http_auth::bind_project_route(
                    &mut request,
                    flow.state.authorizer.clone(),
                    action,
                );
            } else if flow
                .state
                .authorizer
                .authorize(&user, action, &route)
                .await
                .is_err()
            {
                return failure(CliError::Forbidden);
            }
            request.extensions_mut().insert(user);
            let mut response = next.run(request).await;
            response
                .headers_mut()
                .entry(header::CACHE_CONTROL)
                .or_insert(axum::http::HeaderValue::from_static("no-store"));
            return response;
        }
        let Ok(Path(params)) = request.extract_parts::<Path<Vec<(String, String)>>>().await else {
            return failure(CliError::InvalidRequest);
        };
        let mut project = params
            .iter()
            .find(|(k, _)| k == "project_id")
            .map(|(_, v)| v.clone());
        for (name, value) in
            url::form_urlencoded::parse(request.uri().query().unwrap_or_default().as_bytes())
        {
            match name.as_ref() {
                "project_id" if operation.project_scoped() && project.is_none() => {
                    project = Some(value.into_owned())
                }
                key if is_project_filter(key) => {
                    return failure(CliError::InvalidRequest);
                }
                _ => {}
            }
        }
        if operation.project_scoped() && (project.is_some() || !operation.global_report()) {
            let Some(id) = project
                .as_deref()
                .filter(|p| !p.is_empty() && p.trim() == *p && !p.contains(','))
            else {
                return failure(CliError::InvalidRequest);
            };
            if let Err(error) = flow.auth.require_project(&user, id).await {
                return failure(error);
            }
        }
        let id = params.first().map(|(_, v)| v.as_str());
        if operation
            .allowed(
                &user,
                flow.state.authorizer.as_ref(),
                request.uri().path(),
                project.as_deref(),
                super::catalog::PermissionTarget::Request(id),
            )
            .await
            .is_none()
        {
            return failure(CliError::Forbidden);
        }
        request.extensions_mut().insert(user);
        request.extensions_mut().insert(super::CliRequest);
        let mut response = next.run(request).await;
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store"),
        );
        return response;
    }
    let Some(value) = request.headers_mut().remove(HEADER) else {
        return denied(&user, true);
    };
    let Ok(credential) = value.to_str() else {
        return denied(&user, false);
    };
    let route = AdminResourceRef::new("http_route", Some(request.uri().path()));
    if flow
        .state
        .authorizer
        .authorize(&user, AdminAction::Write, &route)
        .await
        .is_err()
    {
        return denied(&user, false);
    }
    let Ok(Query(selection)) = Query::<Selection>::try_from_uri(request.uri()) else {
        return denied(&user, false);
    };
    let Ok(Path(target)) = request.extract_parts::<Path<String>>().await else {
        return denied(&user, false);
    };
    // reveal 的契约没有请求体，包括分块传输在内的任何额外字节都不能被忽略。
    if axum::body::to_bytes(std::mem::take(request.body_mut()), 0)
        .await
        .is_err()
    {
        return denied(&user, false);
    }
    let (binding, project) = match flow
        .binding(&user, target, selection.project_id.as_deref())
        .await
    {
        Ok(value) => value,
        Err(CliError::Unavailable(_)) => {
            tracing::info!(target:"stravia::audit",principal_user_id=%user.user_id,operation_id=API_KEY_REVEAL.operation_id,outcome="unavailable","CLI reveal");
            return storage_unavailable();
        }
        Err(_) => return denied(&user, false),
    };
    if !flow.approvals.consume(&user, &binding, credential) {
        return denied(&user, false);
    }
    request.extensions_mut().insert(ApprovedProject(project));
    let principal = user.user_id.clone();
    request.extensions_mut().insert(user);
    let response = next.run(request).await;
    tracing::info!(target:"stravia::audit",principal_user_id=%principal,operation_id=API_KEY_REVEAL.operation_id,status=response.status().as_u16(),"CLI reveal");
    response
}
