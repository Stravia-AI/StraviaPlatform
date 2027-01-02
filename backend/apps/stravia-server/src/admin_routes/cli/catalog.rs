//! 只投影装配时已校验的静态操作，不读取动态工具或 v1 命令。
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use stravia_admin::AdminService;
use stravia_admin::identity::{AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef};
use stravia_api_contract::{
    Action, CandidateSource, ExecutableTask, Guard, Idempotency, OperationMeta, Permission,
};
use utoipa::{
    ToSchema,
    openapi::{
        OpenApi,
        path::{Parameter, ParameterIn},
    },
};

mod policy;
use policy::{Candidate, Target};

// Cookie、桌面回退和 CLI 在完成路由授权之后按相同对象检查。只有本模块登记的诊断操作使用此提取器。
pub(in crate::admin_routes) struct DiagnosticAccess;
impl axum::extract::FromRequestParts<stravia_core::Gateway> for DiagnosticAccess {
    type Rejection = axum::response::Response;
    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _: &stravia_core::Gateway,
    ) -> Result<Self, Self::Rejection> {
        use axum::{
            RequestPartsExt,
            extract::{MatchedPath, Path},
        };
        use std::sync::Arc;
        use stravia_admin::identity::cli::{CliAuth, CliError};
        let denied = || super::failure(CliError::Forbidden);
        let invalid = || super::failure(CliError::InvalidRequest);
        let Path(params) = parts
            .extract::<Path<Vec<(String, String)>>>()
            .await
            .map_err(|_| invalid())?;
        let id = params.first().map(|(_, v)| v.as_str());
        if id.is_some_and(|v| {
            v.len() > 1 && v.starts_with('0') && v.bytes().all(|b| b.is_ascii_digit())
        }) {
            return Err(invalid());
        }
        let catalog = parts.extensions.get::<Arc<Catalog>>().ok_or_else(denied)?;
        let path = parts.extensions.get::<MatchedPath>().ok_or_else(denied)?;
        let op = catalog
            .lookup(&parts.method, path.as_str())
            .filter(|op| op.diagnostic())
            .ok_or_else(denied)?;
        let mut project = None;
        for (key, value) in
            url::form_urlencoded::parse(parts.uri.query().unwrap_or_default().as_bytes())
        {
            match key.as_ref() {
                "project_id"
                    if op.project_scoped
                        && project.is_none()
                        && !value.is_empty()
                        && value.trim() == value
                        && !value.contains(',') =>
                {
                    project = Some(value)
                }
                "project_id" | "project" | "project_ids" | "scope" => return Err(invalid()),
                _ => {}
            }
        }
        #[cfg(test)]
        if parts.extensions.get::<CliAuth>().is_none() {
            return Ok(Self);
        }
        let user = parts
            .extensions
            .get::<AdminPrincipal>()
            .ok_or_else(denied)?;
        let authorizer = parts
            .extensions
            .get::<Arc<dyn AdminAuthorizer>>()
            .ok_or_else(denied)?;
        if let Some(project) = project.as_deref() {
            parts
                .extensions
                .get::<CliAuth>()
                .ok_or_else(denied)?
                .require_project(user, project)
                .await
                .map_err(super::failure)?;
        }
        op.allowed(
            user,
            authorizer.as_ref(),
            parts.uri.path(),
            project.as_deref(),
            PermissionTarget::SessionObject(id),
        )
        .await
        .ok_or_else(denied)?;
        Ok(Self)
    }
}

pub(crate) struct Catalog {
    commands: Vec<Registered>,
    tasks: Vec<ExecutableTask>,
    schemas: Value,
}

pub(super) enum PermissionTarget<'a> {
    Request(Option<&'a str>),
    // 会话账户接口仍须同时检查 http_route 和资源。
    SessionAccount,
    // Cookie/Desktop 已由 require_admin 验过 http_route。
    Session,
    SessionObject(Option<&'a str>),
    Catalog(Option<&'a str>),
}

pub(crate) struct Registered {
    meta: OperationMeta,
    target: Target,
    project_scoped: bool,
    method: axum::http::Method,
    path: String,
    summary: String,
    params: Vec<Value>,
    request_body_required: bool,
    request_schema: Value,
    response_schema: Value,
    schemas: BTreeSet<String>,
    cli_auth_supported: bool,
    error_codes: Vec<String>,
}

#[derive(Serialize, ToSchema)]
pub(super) struct ManagementCatalog<'a> {
    version: u8,
    capabilities: &'static [&'static str],
    pub(super) commands: Vec<ManagementCommand<'a>>,
    #[serde(skip)]
    pub(super) suggestion: Option<String>,
    tasks: Vec<&'a ExecutableTask>,
    components: CatalogComponents<'a>,
}

#[derive(Serialize, ToSchema)]
struct CatalogComponents<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    schemas: Option<BTreeMap<&'a str, &'a Value>>,
}

#[derive(Serialize, ToSchema)]
pub(super) struct ManagementCommand<'a> {
    operation_id: &'static str,
    command_path: &'static [&'static str],
    method: &'a str,
    path_template: &'a str,
    summary: &'a str,
    params: &'a [Value],
    request_body_required: bool,
    request_schema: &'a Value,
    response_schema: &'a Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_hint_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_mode: Option<&'static str>,
    guard: Guard,
    secret_output: bool,
    idempotency: Idempotency,
    dry_run: bool,
    candidate_sources: Vec<&'static CandidateSource>,
    error_codes: &'a [String],
    auth_required: bool,
    /// Whether this exact HTTP operation accepts CLI OAuth, not a v1 bridge.
    cli_auth_supported: bool,
    permissions: &'static [Permission],
    /// Present only for operations with a separate shared-key permission.
    #[serde(skip_serializing_if = "Option::is_none")]
    shared_key_allowed: Option<bool>,
}

impl ManagementCatalog<'_> {
    pub(super) fn execution(mut self, prefix: &str, paths_only: bool) -> Value {
        let words: Vec<_> = prefix.split(' ').collect();
        let visible = |cmd: &ManagementCommand<'_>| {
            cmd.cli_auth_supported
                && cmd.guard != Guard::ChannelOnly
                && cmd.command_path.starts_with(&words)
        };
        if paths_only && !self.commands.iter().any(visible) {
            return self.discovery(true, None, None);
        }
        self.commands.retain(visible);
        if paths_only {
            let paths: Vec<_> = self
                .commands
                .iter()
                .map(|cmd| cmd.command_path.join(" "))
                .collect();
            serde_json::json!({"version":self.version,"capabilities":self.capabilities,"commands":[],"paths":paths})
        } else {
            serde_json::json!({"version":self.version,"capabilities":self.capabilities,"commands":self.commands})
        }
    }

    pub(super) fn discovery(
        &self,
        groups_only: bool,
        group: Option<&str>,
        search: Option<&str>,
    ) -> Value {
        use stravia_api_contract::cli_schema::{Groups, add_group};
        let mut groups = Groups::new();
        let mut items = Vec::new();
        let search = search.map(str::to_lowercase);
        for command in &self.commands {
            let Some(&root) = command.command_path.first() else {
                continue;
            };
            if !command.cli_auth_supported
                || command.guard == Guard::ChannelOnly
                || group.is_some_and(|g| g != root)
            {
                continue;
            }
            if groups_only {
                add_group(
                    &mut groups,
                    root,
                    command
                        .command_path
                        .get(1)
                        .copied()
                        .unwrap_or(command.summary),
                );
                continue;
            }
            let path = command.command_path.join(" ");
            if search.as_ref().is_some_and(|q| {
                !format!("{path} {} {}", command.operation_id, command.summary)
                    .to_lowercase()
                    .contains(q)
            }) {
                continue;
            }
            let mut item = serde_json::json!({"path":path,"operation_id":command.operation_id,"summary":command.summary.chars().take(128).collect::<String>(),"method":command.method,"guard":command.guard});
            if let Some(seconds) = command.timeout_hint_secs {
                item["timeout_hint_secs"] = seconds.into();
            }
            if let Some(mode) = command.response_mode {
                item["response_mode"] = mode.into();
            }
            items.push(item);
        }
        serde_json::json!({"version":self.version,"capabilities":self.capabilities,"commands":[],"groups":groups,"items":items})
    }

    pub(super) fn description(&self, section: &str, name: Option<&str>) -> Option<Value> {
        let mut op = serde_json::to_value(self.commands.first()?).ok()?;
        op["components"] = serde_json::to_value(&self.components).ok()?;
        stravia_api_contract::cli_schema::section(op, section, name)
    }
}

fn describe_parameter(path: &str, param: &mut Value, report: bool) {
    if param["description"].as_str().is_some_and(|s| !s.is_empty()) {
        return;
    }
    let description = match param["name"].as_str().unwrap_or_default() {
        "group_by" if path == "/stats/models" => "Group by route (default) or upstream.",
        "limit" => "Maximum number of items to return.",
        "offset" => "Number of items to skip.",
        "cursor" => "Opaque cursor from the previous page. Omit for the first page.",
        "project_id" if report && param["in"] == "query" => "Current project; --global = all.",
        "project_id" => "Project ID, not the display name.",
        _ => return,
    };
    param["description"] = description.into();
}

// 在装配期计算每个命令的引用闭包，按名称去重也允许自引用 schema。
fn collect_schemas(value: &Value, schemas: &Value, seen: &mut BTreeSet<String>) -> Result<()> {
    match value {
        Value::Object(fields) => {
            if let Some(reference) = fields.get("$ref").and_then(Value::as_str)
                && let Some(path) = reference.strip_prefix("#/components/schemas/")
            {
                let name = path
                    .split('/')
                    .next()
                    .unwrap_or_default()
                    .replace("~1", "/")
                    .replace("~0", "~");
                if seen.insert(name.clone()) {
                    collect_schemas(
                        schemas
                            .get(&name)
                            .with_context(|| format!("missing schema: {name}"))?,
                        schemas,
                        seen,
                    )?;
                }
            }
            for field in fields.values() {
                collect_schemas(field, schemas, seen)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_schemas(item, schemas, seen)?;
            }
        }
        _ => {}
    }
    Ok(())
}

impl Registered {
    fn read_only(&self) -> bool {
        self.meta.read_only()
    }

    fn scoped_allowed(&self) -> bool {
        self.personal()
            && !self
                .meta
                .permissions
                .iter()
                .any(|p| matches!(p.action, Action::ManageSecurity))
    }
    fn explicit_project(&self) -> bool {
        self.meta
            .permissions
            .iter()
            .any(|p| p.resource == "project" && !matches!(p.action, Action::Read))
    }

    pub(super) fn guard(&self) -> Guard {
        self.meta.guard
    }
    pub(super) fn project_scoped(&self) -> bool {
        self.project_scoped
    }

    // 只有实际消费项目筛选的读取操作才允许把查询参数作为路由授权范围。
    pub(super) fn read_project(
        &self,
        uri: &axum::http::Uri,
    ) -> Result<Option<String>, stravia_admin::identity::cli::CliError> {
        if !self.project_scoped {
            return Ok(None);
        }
        let mut project = None;
        for (key, value) in url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
        {
            if !super::step_up::is_project_filter(&key) {
                continue;
            }
            if !(key == "project_id" || (self.observation() && key == "project"))
                || project.is_some()
                || value.is_empty()
                || value.trim() != value
                || value.contains(',')
            {
                return Err(stravia_admin::identity::cli::CliError::InvalidRequest);
            }
            project = Some(value.into_owned());
        }
        Ok(project)
    }

    // 仅统计视图允许省略项目以查询全局；API Key 等操作仍须绑定项目。
    pub(super) fn global_report(&self) -> bool {
        self.project_scoped && self.meta.permissions.iter().any(|p| p.resource == "stats")
    }

    // 目录和实际请求共用同一套权限；共享密钥的附加校验由业务层按实际归属执行。
    pub(super) async fn allowed(
        &self,
        user: &AdminPrincipal,
        authorizer: &dyn AdminAuthorizer,
        route: &str,
        project_id: Option<&str>,
        target: PermissionTarget<'_>,
    ) -> Option<Option<bool>> {
        let meta = self.meta;
        // 仅会话可读取启动信息、币种和只读预览，不影响 CLI 目录与执行。
        let session_bootstrap = self.read_only()
            && match target {
                PermissionTarget::Session => {
                    self.method == axum::http::Method::GET
                        && matches!(meta.operation_id, "system_status" | "system_capabilities")
                }
                PermissionTarget::SessionAccount => matches!(
                    (self.method.as_str(), meta.operation_id),
                    ("GET", "currency_get") | ("POST", "spend_preview")
                ),
                _ => false,
            };
        if meta.guard == Guard::ChannelOnly
            || (self.target == Target::InstanceWindow && !user.is_instance_admin())
            || (project_id.is_none()
                && user.project_scopes.is_some()
                && !self.scoped_allowed()
                && !session_bootstrap)
            || (self.personal() && user.user_id.trim().is_empty())
        {
            return None;
        }
        if self.target == Target::Discovery
            && let PermissionTarget::Request(Some(id)) = target
        {
            AdminService::validate_discovery_reference(id, None).ok()?;
        }
        let route_action = if self.read_only() {
            AdminAction::Read
        } else {
            crate::http_auth::admin_action(&self.method)
        };
        if !matches!(
            target,
            PermissionTarget::Session | PermissionTarget::SessionObject(_)
        ) {
            let mut resource = AdminResourceRef::new("http_route", Some(route));
            if self.read_only() || self.path.contains("{project_id}") {
                resource.project_id = project_id;
            }
            authorizer
                .authorize(user, route_action, &resource)
                .await
                .ok()?;
        }
        let id = match target {
            PermissionTarget::Request(id) | PermissionTarget::Catalog(id) => id,
            PermissionTarget::SessionObject(id) => id,
            PermissionTarget::Session | PermissionTarget::SessionAccount => None,
        };
        // PUT 返回完整双模态快照，必须同时具备等价 GET 的路由与集合读取权。
        if self.target == Target::MediaKind {
            authorizer
                .authorize(
                    user,
                    AdminAction::Read,
                    &AdminResourceRef::new("http_route", Some("/api/v1/media-understanding")),
                )
                .await
                .ok()?;
        }
        let mut shared_key_allowed = None;
        for permission in meta.permissions {
            // 查询过滤条件和切换正文都由 handler 解码并对实际节点授权。
            if matches!(self.target, Target::RemoteSwitch | Target::WorkerFilter)
                && permission.resource == "worker"
                && matches!(target, PermissionTarget::Request(_))
            {
                continue;
            }
            let action = match permission.action {
                Action::Read => AdminAction::Read,
                Action::Write => AdminAction::Write,
                Action::Delete => AdminAction::Delete,
                Action::ManageSecurity => AdminAction::ManageSecurity,
            };
            let shared = permission.resource == "shared_api_key"
                && meta.permissions.iter().any(|p| p.resource == "api_key");
            let resource = AdminResourceRef {
                kind: if shared {
                    "api_key"
                } else {
                    permission.resource
                },
                id: if self.personal() {
                    Some(&user.user_id)
                } else if crate::admin_routes::is_system_setting(meta.operation_id)
                    || self.target == Target::HubCredentials
                    || (self.target == Target::MediaKind && action == AdminAction::Read)
                {
                    None
                } else {
                    id
                },
                project_id,
            };
            let allowed = super::allows_resource(user, authorizer, action, &resource).await;
            if shared {
                shared_key_allowed = Some(allowed);
            } else if !allowed {
                return None;
            }
        }
        Some(shared_key_allowed)
    }
}

// 对象授权含路由检查；报表先验路由，再逐个检查筛选项目。两者不能相互替代。
pub(crate) enum SessionAccess<'a> {
    Object(&'a Registered),
    Report(&'a Registered),
    Project(&'a Registered),
    ProjectRead(&'a Registered),
    ProjectWrite(&'a Registered, AdminAction),
    Route(AdminAction),
}

impl SessionAccess<'_> {
    /// 会话可选择多个历史项目；每个项目都须有项目读取权和对应统计读取权。
    async fn authorize_report(
        &self,
        uri: &axum::http::Uri,
        user: &AdminPrincipal,
        authorizer: &dyn AdminAuthorizer,
    ) -> Result<(), axum::http::StatusCode> {
        use axum::{extract::Query, http::StatusCode};
        #[derive(serde::Deserialize)]
        struct Selection {
            project_id: Option<String>,
            project_ids: Option<String>,
        }
        let Self::Report(op) = self else {
            return Ok(());
        };
        if op.global_report() {
            let Query(selection) =
                Query::<Selection>::try_from_uri(uri).map_err(|_| StatusCode::BAD_REQUEST)?;
            let ids = crate::admin_routes::stats::resolve_project_filter_param(
                selection.project_id.as_deref(),
                selection.project_ids.as_deref(),
            )
            .map_err(|_| StatusCode::BAD_REQUEST)?;
            if let Some(ids) = ids {
                for (index, id) in ids.split(',').enumerate() {
                    if id.is_empty() || index >= stravia_core::db::models::StatsFilter::MAX_IDS {
                        return Err(StatusCode::BAD_REQUEST);
                    }
                    let project = AdminResourceRef::project_scoped("project", Some(id), id);
                    if !super::allows_resource(user, authorizer, AdminAction::Read, &project).await
                        || op
                            .allowed(
                                user,
                                authorizer,
                                uri.path(),
                                Some(id),
                                PermissionTarget::Request(None),
                            )
                            .await
                            .is_none()
                    {
                        return Err(StatusCode::FORBIDDEN);
                    }
                }
                return Ok(());
            }
        }
        op.allowed(
            user,
            authorizer,
            uri.path(),
            None,
            if op.global_report() {
                PermissionTarget::Request(None)
            } else {
                PermissionTarget::Session
            },
        )
        .await
        .ok_or(StatusCode::FORBIDDEN)?;
        Ok(())
    }

    async fn object_allowed(
        &self,
        uri: &axum::http::Uri,
        user: &AdminPrincipal,
        authorizer: &dyn AdminAuthorizer,
    ) -> Result<Option<bool>, axum::http::StatusCode> {
        use axum::http::StatusCode;
        let Self::Object(op) = self else {
            return Ok(None);
        };
        let account = op.profile().account();
        let path = uri.path();
        let id = if op.path.ends_with("/{kind}") {
            // 只允许两种枚举值；按与 axum Path 一致的百分号解码后授权。
            let raw = path.rsplit('/').next().unwrap_or_default();
            let Some((kind, _)) = url::form_urlencoded::parse(raw.as_bytes()).next() else {
                return Ok(Some(false));
            };
            if raw.contains(['&', '=']) || !matches!(kind.as_ref(), "image" | "audio") {
                return Ok(Some(false));
            }
            Some(kind)
        } else {
            None
        };
        let allowed = op
            .allowed(
                user,
                authorizer,
                path,
                None,
                if account {
                    PermissionTarget::SessionAccount
                } else {
                    PermissionTarget::Request(id.as_deref())
                },
            )
            .await
            .is_some();
        if account
            && url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
                .any(|(name, _)| super::step_up::is_project_filter(&name))
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        Ok(Some(allowed))
    }
    pub(crate) async fn authorize(
        &self,
        uri: &axum::http::Uri,
        user: &AdminPrincipal,
        authorizer: &dyn AdminAuthorizer,
        path_project: Option<&str>,
    ) -> Result<(), axum::response::Response> {
        use crate::http_auth::auth_error;
        use axum::{Json, http::StatusCode, response::IntoResponse};
        let action = match self {
            Self::Project(op) => {
                let denied = || auth_error(StatusCode::FORBIDDEN, "forbidden");
                if op.path.contains("{project_id}") {
                    let id = path_project.ok_or_else(denied)?;
                    if !super::allows_resource(
                        user,
                        authorizer,
                        AdminAction::Read,
                        &AdminResourceRef::project_scoped("project", Some(id), id),
                    )
                    .await
                    {
                        return Err(denied());
                    }
                }
                return op
                    .allowed(
                        user,
                        authorizer,
                        uri.path(),
                        path_project,
                        PermissionTarget::Request(path_project),
                    )
                    .await
                    .map(|_| ())
                    .ok_or_else(denied);
            }
            Self::Object(_) => {
                return match self.object_allowed(uri, user, authorizer).await {
                    Ok(Some(true)) => Ok(()),
                    Ok(_) => Err(auth_error(StatusCode::FORBIDDEN, "forbidden")),
                    Err(status) => Err(auth_error(status, "invalid_request")),
                };
            }
            Self::Report(_) | Self::ProjectRead(_) => AdminAction::Read,
            // 真实项目取自已解码的请求或写锁内的记录，由请求级授权器检查路由。
            Self::ProjectWrite(op, action) => {
                if let Some(project) = op.read_project(uri).map_err(super::failure)? {
                    let route =
                        AdminResourceRef::project_scoped("http_route", Some(uri.path()), &project);
                    if !super::allows_resource(user, authorizer, action.clone(), &route).await {
                        return Err(auth_error(StatusCode::FORBIDDEN, "forbidden"));
                    }
                }
                return Ok(());
            }
            Self::Route(action) => action.clone(),
        };
        let project = match self {
            Self::ProjectRead(op) => op.read_project(uri).map_err(|error| {
                if op.observation() {
                    crate::admin_routes::observations::invalid_filter()
                } else {
                    super::failure(error)
                }
            })?,
            _ => None,
        };
        let mut resource = AdminResourceRef::new("http_route", Some(uri.path()));
        resource.project_id = project.as_deref();
        // 可筛选统计在 authorize_report 内逐项目验路由，不能先要求无项目范围的全局权限。
        if !matches!(self, Self::Report(op) if op.global_report()) {
            authorizer
                .authorize(user, action, &resource)
                .await
                .map_err(|denied| {
                    let error =
                        serde_json::json!({"error":{"code":denied.code,"message":denied.message}});
                    (StatusCode::FORBIDDEN, Json(error)).into_response()
                })?;
        }
        self.authorize_report(uri, user, authorizer)
            .await
            .map_err(|status| {
                if status == StatusCode::BAD_REQUEST {
                    auth_error(status, "invalid_stats_query")
                } else {
                    status.into_response()
                }
            })
    }
}

impl Catalog {
    pub(crate) fn session(&self, method: &axum::http::Method, template: &str) -> SessionAccess<'_> {
        use axum::http::Method;
        let head = method == Method::HEAD;
        let fallback = SessionAccess::Route(crate::http_auth::admin_action(method));
        let Some(path) = template.strip_prefix("/api/v1") else {
            return fallback;
        };
        let effective = if head { &Method::GET } else { method };
        let Some(op) = self
            .commands
            .iter()
            .find(|c| c.path == path && c.method == *effective)
        else {
            return fallback;
        };
        // GET /projects 没有单个目标，仍由处理器逐项目过滤，不能要求全局读取权。
        if op.path.contains("{project_id}") || (op.path == "/projects" && !op.read_only()) {
            SessionAccess::Project(op)
        } else if matches!(
            op.meta.operation_id,
            "api_key_create"
                | "api_key_update"
                | "api_key_delete"
                | "api_key_rotate"
                | "api_key_rebind"
                | "api_key_reveal"
                | "api_key_reset_spend"
                | "observation_interaction_changes"
        ) {
            SessionAccess::ProjectWrite(
                op,
                if op.observation() {
                    AdminAction::Read
                } else {
                    crate::http_auth::admin_action(method)
                },
            )
        } else if op.cli_auth_supported
            && ((!head && op.profile().account())
                || crate::admin_routes::is_media_operation(op.meta.operation_id)
                || crate::admin_routes::is_system_setting(op.meta.operation_id))
        {
            SessionAccess::Object(op)
        } else if op.method == Method::GET
            && matches!(
                op.meta.permissions,
                [Permission {
                    resource: "stats" | "capabilities" | "status" | "instance_window",
                    action: Action::Read
                }]
            )
        {
            SessionAccess::Report(op)
        } else if op.method == Method::GET
            && (op.observation() || matches!(op.meta.operation_id, "api_key_list" | "api_key_get"))
        {
            SessionAccess::ProjectRead(op)
        } else if op.read_only() {
            SessionAccess::Route(AdminAction::Read)
        } else {
            fallback
        }
    }

    pub(crate) fn read_only(&self, method: &axum::http::Method, path: &str) -> Option<bool> {
        let path = path.strip_prefix("/api/v1")?;
        self.commands
            .iter()
            .find(|c| c.method == *method && c.path == path)
            .map(Registered::read_only)
    }

    pub(super) fn lookup(&self, method: &axum::http::Method, path: &str) -> Option<&Registered> {
        let path = path.strip_prefix("/api/v1")?;
        self.commands
            .iter()
            .find(|c| c.cli_auth_supported && c.method == *method && c.path == path)
    }

    pub(crate) fn new(
        doc: OpenApi,
        operations: Vec<OperationMeta>,
        tasks: Vec<ExecutableTask>,
    ) -> Result<Self> {
        let mut document = serde_json::to_value(doc)?;
        // RunDetail 只投影前缀诊断。复用已经封闭的变体，避免引入平台错误的所有检查点。
        let schemas = &mut document["components"]["schemas"];
        if schemas["RunDetail"]["properties"]["prefix_diagnostics"]["items"]["$ref"]
            == "#/components/schemas/DecisionCheckpoint"
        {
            let prefix = schemas["DecisionCheckpoint"]["oneOf"]
                .as_array()
                .and_then(|items| {
                    items
                        .iter()
                        .find(|v| v["properties"]["checkpoint"]["enum"][0] == "prefix_diagnostics")
                })
                .context("missing prefix diagnostics checkpoint")?
                .clone();
            schemas["RunDetail"]["properties"]["prefix_diagnostics"]["items"] = prefix;
        }
        let resolve = |value: &Value| {
            value["$ref"]
                .as_str()
                .and_then(|reference| reference.strip_prefix('#'))
                .and_then(|path| document.pointer(path))
        };
        let mut index = HashMap::new();
        for (path, item) in document["paths"].as_object().context("missing paths")? {
            for (method, op) in item.as_object().context("invalid path item")? {
                if let Some(id) = op["operationId"].as_str() {
                    ensure!(
                        index.insert(id, (path, method, item, op)).is_none(),
                        "duplicate operation_id: {id}"
                    );
                }
            }
        }
        let mut commands = Vec::with_capacity(operations.len());
        for meta in operations {
            let (path, method, item, op) = index
                .remove(meta.operation_id)
                .context("missing registered operation")?;
            // 用 OpenAPI 类型校验，投影仍保留原始说明、扩展和 schema 引用。
            let mut params: Vec<(Parameter, &Value)> = Vec::new();
            for source in [item, op] {
                for param in source["parameters"].as_array().into_iter().flatten() {
                    let resolved = resolve(param).unwrap_or(param);
                    let parameter = Parameter::deserialize(resolved)?;
                    params.retain(|(old, _)| {
                        old.parameter_in != parameter.parameter_in || old.name != parameter.name
                    });
                    params.push((parameter, resolved));
                }
            }
            let body = resolve(&op["requestBody"]).unwrap_or(&op["requestBody"]);
            let request_schema = &body["content"][if meta.operation_id == "plugin_import" {
                "application/wasm"
            } else {
                "application/json"
            }]["schema"];
            let response_schema = op["responses"]
                .as_object()
                .and_then(|responses| responses.iter().find(|(s, _)| s.starts_with('2')))
                .map(|(_, response)| {
                    let content = &resolve(response).unwrap_or(response)["content"];
                    &content
                        .get("application/json")
                        .or_else(|| content.get("text/plain"))
                        .or_else(|| content.get("application/zip"))
                        .unwrap_or(&content["text/event-stream"])["schema"]
                })
                .unwrap_or(&Value::Null);
            // Web 可传多项目筛选，CLI 只允许单项目或全局，不能发布不可执行的参数。
            if meta.permissions.iter().any(|p| p.resource == "stats") {
                params.retain(|(p, _)| p.name != "project_ids");
            }
            // 项目参数仅供 Web 会话查询权限提示，CLI 的系统能力报告始终是实例级。
            if meta.operation_id == "system_capabilities" {
                params.retain(|(p, _)| p.name != "project_id");
            }
            let mut schemas = BTreeSet::new();
            for value in params
                .iter()
                .map(|(_, v)| *v)
                .chain([request_schema, response_schema])
            {
                collect_schemas(value, &document["components"]["schemas"], &mut schemas)?;
            }
            let mut command = Registered {
                target: Target::bind(meta, path),
                meta,
                method: method.to_ascii_uppercase().parse()?,
                path: path.clone(),
                project_scoped: meta.operation_id == "observation_interaction_changes"
                    || params.iter().any(|(p, _)| {
                        p.name == "project_id"
                            && matches!(p.parameter_in, ParameterIn::Path | ParameterIn::Query)
                    }),
                summary: ["summary", "description"]
                    .iter()
                    .find_map(|field| {
                        op[*field]
                            .as_str()?
                            .lines()
                            .map(str::trim)
                            .find(|s| !s.is_empty())
                    })
                    .map(str::to_owned)
                    .unwrap_or_else(|| meta.operation_id.replace('_', " ")),
                params: params.into_iter().map(|(_, v)| v.clone()).collect(),
                request_body_required: body
                    .get("required")
                    .map(bool::deserialize)
                    .transpose()?
                    .unwrap_or_default(),
                request_schema: request_schema.clone(),
                response_schema: response_schema.clone(),
                schemas,
                cli_auth_supported: op["security"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|mode| mode.get("cliOAuth").is_some()),
                error_codes: serde_json::from_value(op["x-stravia-error-codes"].clone())?,
            };
            let report = command.global_report() || command.observation_report();
            for param in &mut command.params {
                describe_parameter(path, param, report);
            }
            commands.push(command);
        }
        Ok(Self {
            commands,
            tasks,
            schemas: document["components"]["schemas"].take(),
        })
    }

    // 命中与复用共享记录流；先验集合权限，仅未决命令参与逐页探测，不缓存历史 ID。
    async fn discovery_grants(
        &self,
        user: &AdminPrincipal,
        authorizer: &dyn AdminAuthorizer,
        admin: &AdminService,
    ) -> Result<HashSet<&'static str>> {
        let mut granted = HashSet::new();
        if user.project_scopes.is_some() {
            return Ok(granted);
        }
        let mut pending = Vec::new();
        for command in self
            .commands
            .iter()
            .filter(|c| c.target == Target::Discovery && c.meta.guard != Guard::ChannelOnly)
        {
            if command
                .allowed(
                    user,
                    authorizer,
                    &command.path,
                    None,
                    PermissionTarget::Catalog(None),
                )
                .await
                .is_some()
            {
                granted.insert(command.meta.operation_id);
            } else {
                pending.push(command)
            }
        }
        let mut cursor = None;
        while !pending.is_empty() {
            let page = admin
                .credential_protection_discoveries(stravia_admin::CredentialDiscoveryQuery {
                    limit: Some(100),
                    cursor,
                    ..Default::default()
                })
                .await?;
            for item in page.items {
                for slot in (0..pending.len()).rev() {
                    let command = pending[slot];
                    let path = command.path.replace("{id}", &item.id);
                    let count = if path.contains("{index}") {
                        item.hits.len()
                    } else {
                        1
                    };
                    for index in 0..count {
                        let concrete = if count == 1 && !path.contains("{index}") {
                            std::borrow::Cow::Borrowed(path.as_str())
                        } else {
                            std::borrow::Cow::Owned(path.replace("{index}", &index.to_string()))
                        };
                        if command
                            .allowed(
                                user,
                                authorizer,
                                &concrete,
                                None,
                                PermissionTarget::Catalog(Some(&item.id)),
                            )
                            .await
                            .is_some()
                        {
                            granted.insert(command.meta.operation_id);
                            pending.swap_remove(slot);
                            break;
                        }
                    }
                }
                if pending.is_empty() {
                    return Ok(granted);
                }
            }
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        Ok(granted)
    }

    // 一次目录请求按资源类型分页，同一交互的详情、事件和实时流复用对象授权。
    // 全局候选自带归属，无需先遍历项目再扫描同一批全局记录。
    async fn visible_observations(
        &self,
        user: &AdminPrincipal,
        authorizer: &dyn AdminAuthorizer,
        project: Option<&str>,
        admin: &AdminService,
    ) -> Result<HashSet<&'static str>> {
        use stravia_core::interaction_observation::ObservationTarget;
        let global = user.project_scopes.is_none();
        let mut visible = HashSet::new();
        let mut pending = Vec::new();
        for command in self
            .commands
            .iter()
            .filter(|c| c.observation() || (c.diagnostic() && c.project_scoped))
        {
            let id = command.meta.operation_id;
            let report = command.observation_report();
            for scope in project
                .into_iter()
                .map(Some)
                .chain((global && report).then_some(None))
            {
                if command
                    .allowed(
                        user,
                        authorizer,
                        &command.path,
                        scope,
                        PermissionTarget::Catalog(None),
                    )
                    .await
                    .is_some()
                {
                    visible.insert(id);
                    break;
                }
            }
            if !visible.contains(id)
                && command.path.contains("{id}")
                && (project.is_some() || global)
            {
                pending.push(command);
            }
        }
        for (target, prefix) in [
            (
                ObservationTarget::Interaction,
                "/observations/interactions/",
            ),
            (ObservationTarget::Rejection, "/observations/rejections/"),
            (
                ObservationTarget::ClientError,
                "/observations/client-errors/",
            ),
            (
                ObservationTarget::UpstreamError,
                "/observations/upstream-errors/",
            ),
        ] {
            let mut group: Vec<_> = pending
                .iter()
                .copied()
                .filter(|c| c.path.starts_with(prefix))
                .collect();
            let filter = if global { None } else { project };
            let mut cursor = None::<(String, String)>;
            while !group.is_empty() {
                let mut page = admin
                    .observation_target_ids(
                        target,
                        filter,
                        cursor
                            .as_ref()
                            .map(|(id, kind)| (id.as_str(), kind.as_str())),
                    )
                    .await?;
                for (id, kind, owner) in &page {
                    let scoped = project.filter(|p| Some(*p) == owner.as_deref());
                    for command in group.iter().filter(|op| op.diagnostic()) {
                        let route = command.path.replace("{id}", id);
                        for scope in scoped.into_iter().map(Some).chain(global.then_some(None)) {
                            if command
                                .allowed(
                                    user,
                                    authorizer,
                                    &route,
                                    scope,
                                    PermissionTarget::Catalog(Some(id)),
                                )
                                .await
                                .is_some()
                            {
                                visible.insert(command.meta.operation_id);
                                break;
                            }
                        }
                    }
                    group.retain(|c| !visible.contains(c.meta.operation_id));
                    if group.is_empty() {
                        break;
                    }
                    if group.iter().all(|c| c.diagnostic()) {
                        continue;
                    }
                    let mut allowed = false;
                    for scope in scoped.into_iter().map(Some).chain(global.then_some(None)) {
                        if super::allows_resource(
                            user,
                            authorizer,
                            AdminAction::Read,
                            &AdminResourceRef {
                                kind: "observation",
                                id: Some(id),
                                project_id: scope,
                            },
                        )
                        .await
                        {
                            allowed = true;
                            break;
                        }
                    }
                    if !allowed {
                        continue;
                    }
                    for command in group.iter().filter(|op| !op.diagnostic()) {
                        let route = command.path.replace("{kind}", kind).replace("{id}", id);
                        if authorizer
                            .authorize(
                                user,
                                AdminAction::Read,
                                &AdminResourceRef::new("http_route", Some(&route)),
                            )
                            .await
                            .is_ok()
                        {
                            visible.insert(command.meta.operation_id);
                        }
                    }
                    group.retain(|c| !visible.contains(c.meta.operation_id));
                    if group.is_empty() {
                        break;
                    }
                }
                let Some((id, kind, _)) = page.pop() else {
                    break;
                };
                cursor = Some((id, kind));
            }
        }
        Ok(visible)
    }

    #[cfg(test)]
    async fn view(
        &self,
        user: &AdminPrincipal,
        authorizer: &dyn AdminAuthorizer,
        project: Option<&str>,
        admin: &AdminService,
    ) -> Result<ManagementCatalog<'_>> {
        self.selected_view(user, authorizer, project, admin, None, true)
            .await
    }

    pub(super) async fn selected_view(
        &self,
        user: &AdminPrincipal,
        authorizer: &dyn AdminAuthorizer,
        project: Option<&str>,
        admin: &AdminService,
        operation: Option<&str>,
        include_schemas: bool,
    ) -> Result<ManagementCatalog<'_>> {
        let discovery_grants = self.discovery_grants(user, authorizer, admin).await?;
        let observations = self
            .visible_observations(user, authorizer, project, admin)
            .await?;
        // 同一个占位符可能指当前项目的资源，也可能指跨项目操作的全局目标。
        let mut targets = HashMap::new();
        let mut commands = Vec::new();
        let mut visible = HashSet::new();
        let mut schemas = include_schemas.then(BTreeMap::new);
        for command in &self.commands {
            let meta = command.meta;
            // 显式项目写入不能使用目录项目，也不能把创建项目的集合权限当作目标权限。
            let explicit_target =
                command.path.contains("{project_id}") && command.explicit_project();
            let report = command.observation_report();
            let project_id = if report {
                project
            } else if command.project_scoped && !explicit_target {
                if project.is_none() && !command.global_report() {
                    continue;
                }
                project
            } else {
                None
            };
            let route = match project_id {
                Some(project) => {
                    std::borrow::Cow::Owned(command.path.replace("{project_id}", project))
                }
                None => std::borrow::Cow::Borrowed(command.path.as_str()),
            };
            let id = project_id.filter(|_| command.path.contains("{project_id}"));
            if meta.guard == Guard::ChannelOnly
                || (user.project_scopes.is_some()
                    && project_id.is_none()
                    && !command.scoped_allowed())
            {
                continue;
            }
            let mut allowed = if command.target == Target::Discovery {
                discovery_grants.contains(meta.operation_id).then_some(None)
            } else if command.observation() || (command.diagnostic() && command.project_scoped) {
                observations.contains(meta.operation_id).then_some(None)
            } else if explicit_target || command.concrete_only() {
                None
            } else {
                command
                    .allowed(
                        user,
                        authorizer,
                        &route,
                        project_id,
                        PermissionTarget::Catalog(id),
                    )
                    .await
            };
            // 集合访问被拒绝不能推断所有具体资源都被拒绝。按需取一次目标 ID，只投影授权通过的操作，不公开 ID。
            if allowed.is_none() && command.target == Target::RemoteSwitch {
                let mut writable = 0;
                for id in admin
                    .worker_ids(Some(stravia_worker_contract::DeploymentMode::Remote))
                    .await?
                {
                    if command
                        .allowed(
                            user,
                            authorizer,
                            &route,
                            None,
                            PermissionTarget::Catalog(Some(&id)),
                        )
                        .await
                        .is_some()
                    {
                        writable += 1;
                        if writable == 2 {
                            allowed = Some(None);
                            break;
                        }
                    }
                }
            }
            if command.target == Target::MediaKind {
                for kind in ["image", "audio"] {
                    allowed = command
                        .allowed(
                            user,
                            authorizer,
                            &route.replace("{kind}", kind),
                            None,
                            PermissionTarget::Catalog(Some(kind)),
                        )
                        .await;
                    if allowed.is_some() {
                        break;
                    }
                }
            } else if route.contains("{hub}") {
                for hub in ["huggingface", "modelscope"] {
                    allowed = command
                        .allowed(
                            user,
                            authorizer,
                            &route.replace("{hub}", hub),
                            None,
                            PermissionTarget::Catalog(None),
                        )
                        .await;
                    if allowed.is_some() {
                        break;
                    }
                }
            } else if route.contains("{token_id}") {
                // 只用一份快照中的实际路径授权；节点被删除不应使整个目录不可用。
                for (worker_id, token_id) in admin.worker_enrollment_targets().await? {
                    let concrete = route
                        .replace("{worker_id}", &worker_id)
                        .replace("{token_id}", &token_id);
                    allowed = command
                        .allowed(
                            user,
                            authorizer,
                            &concrete,
                            None,
                            PermissionTarget::Catalog(Some(&worker_id)),
                        )
                        .await;
                    if allowed.is_some() {
                        break;
                    }
                }
            } else if allowed.is_none()
                && let Some((slot, candidate)) = command.candidate(&route)
            {
                let ids = match targets.entry((candidate, project_id)) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert(match candidate {
                            Candidate::Project => {
                                // 显式项目写入已排除 project_scopes 受限主体。执行前还要求目标可读。
                                let mut readable = Vec::new();
                                for project in admin.list_projects().await? {
                                    let resource = AdminResourceRef {
                                        kind: "project",
                                        id: Some(&project.id),
                                        project_id: Some(&project.id),
                                    };
                                    if super::allows_resource(
                                        user,
                                        authorizer,
                                        AdminAction::Read,
                                        &resource,
                                    )
                                    .await
                                    {
                                        readable.push(project.id);
                                    }
                                }
                                readable
                            }
                            Candidate::PlatformError => admin.observation_platform_error_ids(),
                            Candidate::CustomRule => admin.credential_custom_rule_ids().await?,
                            Candidate::Source => admin.plugin_source_ids().await?,
                            Candidate::Vendor => admin.vendor_plugin_ids().await?,
                            Candidate::WebProvider => admin
                                .list_web_providers()
                                .await?
                                .into_iter()
                                .map(|p| p.id)
                                .collect(),
                            Candidate::Worker => admin.worker_ids(None).await?,
                            Candidate::Provider => admin
                                .list_providers()
                                .await?
                                .into_iter()
                                .map(|p| p.id)
                                .collect(),
                            Candidate::Route => admin
                                .list_models()
                                .await?
                                .into_iter()
                                .map(|r| r.model_id.to_string())
                                .collect(),
                            Candidate::ApiKey => admin
                                .query_api_keys(project_id, None, None, 0)
                                .await?
                                .0
                                .into_iter()
                                .map(|k| k.id)
                                .collect(),
                        })
                    }
                };
                for id in ids.iter() {
                    let path = route.replace(slot, id);
                    if path.contains("{component_id}") {
                        for component in admin.worker_component_ids() {
                            allowed = command
                                .allowed(
                                    user,
                                    authorizer,
                                    &path.replace("{component_id}", component),
                                    None,
                                    PermissionTarget::Catalog(Some(id)),
                                )
                                .await;
                            if allowed.is_some() {
                                break;
                            }
                        }
                        if allowed.is_some() {
                            break;
                        }
                        continue;
                    }
                    let scope = if candidate == Candidate::Project {
                        Some(id.as_str())
                    } else {
                        project_id
                    };
                    allowed = command
                        .allowed(
                            user,
                            authorizer,
                            &path,
                            scope,
                            PermissionTarget::Catalog(Some(id)),
                        )
                        .await;
                    if allowed.is_some() {
                        break;
                    }
                }
            }

            let Some(shared_key_allowed) = allowed else {
                continue;
            };
            visible.insert(meta.operation_id);
            if operation.is_some_and(|id| {
                id != meta.operation_id && !meta.command.iter().copied().eq(id.split_whitespace())
            }) {
                continue;
            }
            if let Some(schemas) = &mut schemas {
                for name in &command.schemas {
                    schemas.insert(name.as_str(), &self.schemas[name]);
                }
            }
            commands.push(ManagementCommand {
                summary: &command.summary,
                operation_id: meta.operation_id,
                command_path: meta.command,
                method: command.method.as_str(),
                path_template: &command.path,
                params: &command.params,
                request_body_required: command.request_body_required,
                request_schema: &command.request_schema,
                response_schema: &command.response_schema,
                timeout_hint_secs: meta.timeout_hint_secs,
                response_mode: meta.response_mode,
                guard: meta.guard,
                secret_output: meta.secret_output,
                idempotency: meta.idempotency,
                dry_run: meta.dry_run,
                candidate_sources: meta.sources.iter().collect(),
                error_codes: &command.error_codes,
                auth_required: true,
                cli_auth_supported: command.cli_auth_supported,
                permissions: meta.permissions,
                shared_key_allowed,
            });
        }
        for command in &mut commands {
            command
                .candidate_sources
                .retain(|source| visible.contains(source.operation_id));
        }
        let tasks = self
            .tasks
            .iter()
            .filter(|t| operation.is_none() && t.operations.iter().all(|id| visible.contains(id)))
            .collect();
        // 复用本次授权得到的可见 ID，不为纠错再生成或传输整份目录。
        let suggestion = operation
            .filter(|s| commands.is_empty() && s.len() <= 128)
            .and_then(|input| {
                use clap::error::{ContextKind, ContextValue};
                let error = clap::Command::new("describe")
                    .disable_help_subcommand(true)
                    .subcommands(visible.into_iter().map(clap::Command::new))
                    .try_get_matches_from(["describe", &input.replace([' ', '-'], "_")])
                    .err()?;
                match error.get(ContextKind::SuggestedSubcommand) {
                    Some(ContextValue::Strings(names)) => names.last().cloned(),
                    _ => None,
                }
            });
        Ok(ManagementCatalog {
            suggestion,
            version: 2,
            capabilities: super::super::cli_tools::CAPABILITIES,
            commands,
            tasks,
            components: CatalogComponents { schemas },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stravia_admin::{
        GatewayAdminExt,
        identity::{AuthorizationDenied, SingleAdminAuthorizer},
    };
    use stravia_admin_test_support::seed_observation_input;

    async fn gateway_fixture() -> Result<(tempfile::TempDir, stravia_core::Gateway, AdminPrincipal)>
    {
        let dir = tempfile::tempdir()?;
        let gw = stravia_core::Gateway::new(stravia_core::config::GatewayConfig {
            data_dir: dir.path().into(),
            ..Default::default()
        })
        .await?;
        let user = AdminPrincipal {
            user_id: "member".into(),
            session_id: "grant".into(),
            username: None,
            roles: vec!["admin".into()],
            project_scopes: None,
        };
        Ok((dir, gw, user))
    }

    async fn fixture() -> Result<(tempfile::TempDir, AdminService, AdminPrincipal)> {
        let (dir, gw, user) = gateway_fixture().await?;
        Ok((dir, gw.admin(), user))
    }

    #[tokio::test]
    async fn cli_extension_uses_builtin_discovery_and_resource_permissions() -> Result<()> {
        #[utoipa::path(get, path="/example/{id}", operation_id="example_get", params(("id"=String,Path)), responses((status=200,body=String)))]
        async fn example() -> &'static str {
            "ok"
        }
        let mut extra = crate::operations::OperationRegistry::default()
            .routes(utoipa_axum::routes!(example))?;
        extra.operations.push(OperationMeta {
            operation_id: "example_get",
            timeout_hint_secs: Some(130),
            response_mode: Some("binary"),
            command: &["example", "get"],
            permissions: &[Permission {
                resource: "example",
                action: Action::Read,
            }],
            guard: Guard::Direct,
            secret_output: false,
            idempotency: Idempotency::Idempotent,
            dry_run: false,
            sources: &[],
        });
        let mounted = crate::MountedHttpRoutes::default().with_extra_operations(extra)?;
        let catalog = mounted.operations.unwrap().1;
        let op = catalog
            .commands
            .iter()
            .find(|op| op.meta.operation_id == "example_get")
            .unwrap();
        assert!(op.candidate(&op.path).is_none());
        let web = catalog
            .commands
            .iter()
            .find(|op| op.meta.operation_id == "web_provider_get")
            .unwrap();
        assert!(matches!(
            web.candidate(&web.path),
            Some(("{id}", Candidate::WebProvider))
        ));
        let (_dir, admin, user) = fixture().await?;
        let all = catalog
            .view(&user, &SingleAdminAuthorizer, None, &admin)
            .await?;
        let groups = all.discovery(true, None, None);
        assert!(groups["groups"]["project"].is_object());
        assert_eq!(groups["groups"]["example"]["count"], 1);
        let selected = catalog
            .selected_view(
                &user,
                &SingleAdminAuthorizer,
                None,
                &admin,
                Some("example_get"),
                true,
            )
            .await?;
        assert_eq!(
            selected.description("skeleton", None).unwrap()["operation_id"],
            "example_get"
        );
        assert_eq!(
            selected.description("all", None).unwrap()["response_schema"]["type"],
            "string"
        );
        let index = all.discovery(false, Some("example"), None);
        for entry in [
            &index["items"][0],
            &selected.description("skeleton", None).unwrap(),
            &selected.description("all", None).unwrap(),
        ] {
            assert_eq!(entry["timeout_hint_secs"], 130);
            assert_eq!(entry["response_mode"], "binary");
        }
        struct DenyExample;
        #[async_trait::async_trait]
        impl AdminAuthorizer for DenyExample {
            async fn authorize(
                &self,
                _: &AdminPrincipal,
                _: AdminAction,
                resource: &AdminResourceRef<'_>,
            ) -> Result<(), AuthorizationDenied> {
                if resource.kind == "example" {
                    Err(AuthorizationDenied::forbidden("denied", "Access denied"))
                } else {
                    Ok(())
                }
            }
        }
        let filtered = catalog.view(&user, &DenyExample, None, &admin).await?;
        assert!(
            filtered.discovery(true, None, None)["groups"]
                .get("example")
                .is_none()
        );
        Ok(())
    }

    // --nocapture 输出可与 WebUI SDK 按方法和路径对账；空实例未披露不等于未注册。
    #[tokio::test]
    async fn cli_management_parity_inventory() -> Result<()> {
        let (_dir, admin, user) = fixture().await?;
        let catalog = crate::admin_routes::operations().into_registered()?.1;
        let global = catalog
            .view(&user, &SingleAdminAuthorizer, None, &admin)
            .await?;
        let projects = admin.list_projects().await?;
        let scope = Some(projects[0].id.as_str());
        let project = catalog
            .view(&user, &SingleAdminAuthorizer, scope, &admin)
            .await?;
        admin
            .create_worker(stravia_admin::workers::CreateWorkerRequest {
                name: "parity".into(),
                ..Default::default()
            })
            .await?;
        let populated = catalog
            .view(&user, &SingleAdminAuthorizer, scope, &admin)
            .await?;
        for op in &catalog.commands {
            let id = op.meta.operation_id;
            if op.meta.guard != Guard::ChannelOnly {
                assert!(
                    op.cli_auth_supported
                        && populated.commands.iter().any(|c| c.operation_id == id),
                    "{id}"
                );
            }
            println!(
                "PARITY\t{id}\t{}\t{}\t{}\t{:?}\t{}\t{}",
                op.method,
                op.path,
                op.meta.command.join(" "),
                op.meta.guard,
                global.commands.iter().any(|c| c.operation_id == id),
                project.commands.iter().any(|c| c.operation_id == id)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn cli_execution_and_stats_skeleton_are_bounded() -> Result<()> {
        let (_dir, admin, user) = fixture().await?;
        let catalog = crate::admin_routes::operations().into_registered()?.1;
        let view = async || {
            catalog
                .selected_view(
                    &user,
                    &SingleAdminAuthorizer,
                    Some("default"),
                    &admin,
                    None,
                    false,
                )
                .await
        };
        for path in [
            "stats overview",
            "project list",
            "provider list",
            "project capabilities get",
        ] {
            let paths = view()
                .await?
                .execution(path.split_once(' ').unwrap().0, true);
            let op = view().await?.execution(path, false);
            assert!(paths["paths"].as_array().unwrap().iter().any(|v| v == path));
            assert_eq!(op["commands"].as_array().unwrap().len(), 1);
            let bytes = paths.to_string().len() + op.to_string().len();
            println!("{path}: {bytes} B");
            assert!(bytes <= 5000);
        }
        for (path, global) in [
            ("stats overview", true),
            ("logs interactions", true),
            ("logs client-error-groups", false),
        ] {
            let skeleton = catalog
                .selected_view(
                    &user,
                    &SingleAdminAuthorizer,
                    Some("default"),
                    &admin,
                    Some(path),
                    true,
                )
                .await?
                .description("skeleton", None)
                .unwrap();
            let project = skeleton["params"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["name"] == "project_id")
                .unwrap();
            assert_eq!(
                project["description"]
                    .as_str()
                    .unwrap()
                    .contains("--global"),
                global,
                "{path}"
            );
        }
        let mut checked = 0;
        for command in view().await?.commands {
            if command.path_template.starts_with("/stats/")
                && command.path_template != "/stats/runtime-resources"
            {
                let skeleton = catalog
                    .selected_view(
                        &user,
                        &SingleAdminAuthorizer,
                        Some("default"),
                        &admin,
                        Some(command.operation_id),
                        true,
                    )
                    .await?
                    .description("skeleton", None)
                    .unwrap();
                for name in ["start_at", "end_at"] {
                    let p = skeleton["params"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|p| p["name"] == name)
                        .unwrap();
                    let desc = p["description"].as_str().unwrap();
                    for rule in ["Unix ms", "900000", "[start_at,end_at)", "Example:"] {
                        assert!(desc.contains(rule), "{desc}");
                    }
                }
                checked += 1;
            }
        }
        assert!(checked >= 8);
        Ok(())
    }

    #[tokio::test]
    async fn progressive_discovery_limits_catalog_and_schema_closure() -> Result<()> {
        let (_dir, admin, user) = fixture().await?;
        let catalog = crate::admin_routes::operations().into_registered()?.1;
        let all = catalog
            .view(&user, &SingleAdminAuthorizer, None, &admin)
            .await?;
        let groups = all.discovery(true, None, None);
        assert!(groups["groups"]["project"]["count"].as_u64().unwrap() > 0);
        assert!(groups.to_string().len() <= 3000);
        let filtered = all.discovery(false, Some("project"), Some("create"));
        assert!(
            filtered["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v["operation_id"] == "project_create")
        );
        assert!(filtered.get("components").is_none());
        for (input, expected) in [
            ("projet list", "project_list"),
            ("project lsit", "project_list"),
            ("project_creat", "project_create"),
            ("project creat", "project_create"),
        ] {
            let miss = catalog
                .selected_view(
                    &user,
                    &SingleAdminAuthorizer,
                    None,
                    &admin,
                    Some(input),
                    true,
                )
                .await?;
            assert!(miss.commands.is_empty());
            assert_eq!(miss.suggestion.as_deref(), Some(expected), "{input}");
        }
        let selected = catalog
            .selected_view(
                &user,
                &SingleAdminAuthorizer,
                None,
                &admin,
                Some("logs interaction"),
                true,
            )
            .await?;
        let skeleton = selected.description("skeleton", None).unwrap();
        assert_eq!(skeleton["operation_id"], "observation_interaction_detail");
        assert!(skeleton.to_string().len() < 2000 && skeleton.get("components").is_none());
        for section in ["request", "response", "all"] {
            let op = selected.description(section, None).unwrap();
            assert!(op.to_string().len() < 15000);
            assert!(
                op["components"]["schemas"]
                    .get("DecisionCheckpoint")
                    .is_none()
            );
            if section == "request" {
                assert!(op.get("response_schema").is_none());
            } else {
                assert!(op["components"]["schemas"].get("RunDetail").is_some());
            }
        }
        assert!(
            selected
                .description("all", Some("DecisionCheckpoint"))
                .is_none()
        );
        assert!(selected.description("all", Some("RunDetail")).is_some());
        Ok(())
    }

    #[test]
    fn builtin_output_profiles_match_registered_routes() -> Result<()> {
        use stravia_api_contract::operation::{Profile, plugin_upload};
        let registry = crate::admin_routes::operations().into_registered()?;
        for op in &registry.1.commands {
            let id = op.meta.operation_id;
            let profile = op.profile();
            assert_eq!(
                profile.system(),
                crate::admin_routes::is_system_setting(id),
                "{id}"
            );
            if let Profile::System(expected, _) = profile {
                assert_eq!(id, expected);
            }
            assert_eq!(
                matches!(profile, Profile::Media(_)),
                crate::admin_routes::is_media_operation(id),
                "{id}"
            );
            assert_eq!(
                plugin_upload(op.path.trim_start_matches('/')),
                id == "plugin_import"
            );
        }
        Ok(())
    }

    #[test]
    fn host_observation_prefix_does_not_bypass_object_authorization() -> Result<()> {
        let mut registry = crate::admin_routes::operations().into_registered()?;
        let catalog = std::sync::Arc::get_mut(&mut registry.1).unwrap();
        assert_eq!(
            catalog.commands.iter().filter(|c| c.observation()).count(),
            14
        );
        let command = catalog
            .commands
            .iter_mut()
            .find(|c| c.meta.operation_id == "observation_interaction_detail")
            .unwrap();
        assert!(command.observation());
        command.meta.operation_id = "observation_host";
        assert!(!command.observation());
        Ok(())
    }

    #[tokio::test]
    async fn observation_denial_checks_each_action_once_per_scope() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Denied(AtomicUsize, AtomicUsize);
        #[async_trait::async_trait]
        impl AdminAuthorizer for Denied {
            fn allows_unfiltered_reports(&self, _: &AdminPrincipal) -> bool {
                true
            }
            async fn authorize(
                &self,
                _: &AdminPrincipal,
                action: AdminAction,
                r: &AdminResourceRef<'_>,
            ) -> Result<(), AuthorizationDenied> {
                if r.kind == "observation" {
                    if r.id.is_some() {
                        match action {
                            AdminAction::Read => self.0.fetch_add(1, Ordering::Relaxed),
                            AdminAction::ManageSecurity => self.1.fetch_add(1, Ordering::Relaxed),
                            _ => panic!("unexpected observation action"),
                        };
                    }
                    return Err(AuthorizationDenied::forbidden("denied", "Access denied"));
                }
                Ok(())
            }
        }
        let (_dir, gateway, user) = gateway_fixture().await?;
        let admin = gateway.admin();
        seed_observation_input(&gateway, "owner", "hello").await?;
        let denied = Denied(AtomicUsize::new(0), AtomicUsize::new(0));
        let registry = crate::admin_routes::operations().into_registered()?;
        let commands = registry
            .1
            .visible_observations(&user, &denied, Some("default"), &admin)
            .await?;
        assert!(commands.is_empty());
        // 无项目归属的交互只核对全局授权；读取与签发票据分别检查一次。
        assert_eq!(denied.0.load(Ordering::Relaxed), 1);
        assert_eq!(denied.1.load(Ordering::Relaxed), 1);
        Ok(())
    }

    #[tokio::test]
    async fn observation_catalog_checks_concrete_targets_without_disclosing_ids() -> Result<()> {
        struct Only(String);
        #[async_trait::async_trait]
        impl AdminAuthorizer for Only {
            fn allows_unfiltered_reports(&self, _: &AdminPrincipal) -> bool {
                true
            }
            async fn authorize(
                &self,
                _: &AdminPrincipal,
                action: AdminAction,
                resource: &AdminResourceRef<'_>,
            ) -> Result<(), AuthorizationDenied> {
                if action == AdminAction::Read
                    && resource.project_id.is_none()
                    && match resource.kind {
                        "http_route" => resource.id.is_some_and(|path| path.contains(&self.0)),
                        "observation" => resource.id == Some(&self.0),
                        _ => false,
                    }
                {
                    Ok(())
                } else {
                    Err(AuthorizationDenied::forbidden("denied", "Access denied"))
                }
            }
        }
        let (_dir, gateway, user) = gateway_fixture().await?;
        let admin = gateway.admin();
        let op = gateway.start_platform_op("mcp", None, None);
        op.finish_error("failed", "failed", Some(500), false).await;
        let seed = seed_observation_input(&gateway, "owner", "hello").await?;
        let policy = Only(seed.interaction_id);
        let registry = crate::admin_routes::operations().into_registered()?;
        let view = registry
            .1
            .view(&user, &policy, Some("default"), &admin)
            .await?;
        let ids = view
            .commands
            .iter()
            .map(|command| command.operation_id)
            .collect::<Vec<_>>();
        assert!(
            ids.contains(&"observation_interaction_detail")
                && ids.contains(&"observation_interaction_events")
                && ids.contains(&"observation_interaction_live")
        );
        assert!(!ids.contains(&"observation_interaction_forest"));
        assert!(!ids.contains(&"observation_platform_error_detail"));
        let platform = registry
            .1
            .view(&user, &Only(op.op_id().to_owned()), None, &admin)
            .await?;
        assert!(
            platform
                .commands
                .iter()
                .any(|cmd| cmd.operation_id == "observation_platform_error_detail")
        );
        assert!(!serde_json::to_string(&platform)?.contains(op.op_id()));
        assert!(!serde_json::to_string(&view)?.contains(&policy.0));
        Ok(())
    }

    #[test]
    fn host_patch_cannot_inherit_personal_scope() -> Result<()> {
        let mut catalog = crate::admin_routes::operations().into_registered()?.1;
        let op = std::sync::Arc::get_mut(&mut catalog)
            .unwrap()
            .commands
            .iter_mut()
            .find(|c| c.path == "/account/preferences" && c.method == axum::http::Method::GET)
            .unwrap();
        assert!(op.scoped_allowed());
        op.method = axum::http::Method::PATCH;
        assert!(!op.personal() && !op.scoped_allowed());
        Ok(())
    }
    #[tokio::test]
    async fn channel_only_guides_leave_the_executable_catalog_unchanged() -> Result<()> {
        let (_dir, admin, user) = fixture().await?;
        let registry = crate::admin_routes::operations();
        let mut executable = crate::admin_routes::operations();
        executable.tasks.retain(|task| task.executable().is_some());
        assert!(registry.tasks.len() > executable.tasks.len());
        let with_guides = registry.into_registered()?;
        let without_guides = executable.into_registered()?;
        let view = with_guides
            .1
            .view(&user, &SingleAdminAuthorizer, None, &admin)
            .await?;
        let expected = without_guides
            .1
            .view(&user, &SingleAdminAuthorizer, None, &admin)
            .await?;
        assert!(
            view.tasks
                .iter()
                .any(|task| task.command == ["worker", "inspect"])
        );
        assert_eq!(serde_json::to_value(view)?, serde_json::to_value(expected)?);
        Ok(())
    }

    #[tokio::test]
    async fn system_settings_permissions_match_catalog_and_exclude_host_routes() -> Result<()> {
        struct DenySecurity;
        #[async_trait::async_trait]
        impl AdminAuthorizer for DenySecurity {
            async fn authorize(
                &self,
                _: &AdminPrincipal,
                action: AdminAction,
                resource: &AdminResourceRef<'_>,
            ) -> Result<(), AuthorizationDenied> {
                if resource.kind == "system_settings" && action == AdminAction::ManageSecurity {
                    return Err(AuthorizationDenied::forbidden("denied", "Access denied"));
                }
                Ok(())
            }
        }
        let (_dir, admin, user) = fixture().await?;
        let registry = crate::admin_routes::operations().into_registered()?;
        let catalog = &registry.1;
        let allowed = catalog.view(&user, &DenySecurity, None, &admin).await?;
        let visible = |id: &str| allowed.commands.iter().any(|cmd| cmd.operation_id == id);
        let mut ids = std::collections::HashSet::new();
        for operation in &catalog.commands {
            let id = operation.meta.operation_id;
            if !crate::admin_routes::is_system_setting(id) {
                continue;
            }
            assert!(ids.insert(id));
            let template = format!("/api/v1{}", operation.path);
            let target = template.replace("{key}", "outbound_proxy");
            assert_eq!(visible(id), operation.read_only(), "{id}");
            assert_eq!(
                catalog
                    .session(&operation.method, &template)
                    .object_allowed(&target.parse()?, &user, &DenySecurity)
                    .await
                    .unwrap(),
                Some(operation.read_only()),
                "{id}"
            );
            assert_eq!(
                catalog
                    .session(&axum::http::Method::PATCH, &template)
                    .object_allowed(&target.parse()?, &user, &DenySecurity)
                    .await
                    .unwrap(),
                None
            );
            let extension = format!("{template}/host");
            assert_eq!(
                catalog
                    .session(&operation.method, &extension)
                    .object_allowed(&extension.parse()?, &user, &DenySecurity)
                    .await
                    .unwrap(),
                None
            );
        }
        assert_eq!(ids.len(), 10);
        assert!(visible("settings_probe") && !visible("updates_check"));
        assert!(!visible("catalog_provider_logo"));
        Ok(())
    }
    #[tokio::test]
    async fn media_permissions_match_side_effects_and_kind() -> Result<()> {
        struct Policy;
        #[async_trait::async_trait]
        impl AdminAuthorizer for Policy {
            async fn authorize(
                &self,
                _: &AdminPrincipal,
                action: AdminAction,
                resource: &AdminResourceRef<'_>,
            ) -> Result<(), AuthorizationDenied> {
                if resource.kind == "http_route"
                    || (resource.kind == "media_understanding"
                        && (resource.id == Some("audio") || action == AdminAction::Read))
                    || (matches!(resource.kind, "platform_llm" | "connect_clients")
                        && action == AdminAction::Read)
                {
                    Ok(())
                } else {
                    Err(AuthorizationDenied::forbidden("denied", "Access denied"))
                }
            }
        }
        let (_dir, admin, user) = fixture().await?;
        let registry = crate::admin_routes::operations().into_registered()?;
        let catalog = &registry.1;
        let view = catalog.view(&user, &Policy, None, &admin).await?;
        let visible = |id| view.commands.iter().any(|c| c.operation_id == id);
        assert!(visible("media_understanding_update"));
        assert!(visible("connect_clients_preview") && visible("connect_clients_omp_options"));
        assert!(
            !visible("connect_clients_prompts")
                && !visible("platform_llm_conversation_title")
                && !visible("platform_llm_provider_config_group")
        );
        for (kind, allowed) in [
            ("image", false),
            ("audio", true),
            ("%61udio", true),
            ("%69mage", false),
        ] {
            assert_eq!(
                catalog
                    .session(
                        &axum::http::Method::PUT,
                        "/api/v1/media-understanding/{kind}"
                    )
                    .object_allowed(
                        &format!("/api/v1/media-understanding/{kind}").parse()?,
                        &user,
                        &Policy
                    )
                    .await
                    .unwrap(),
                Some(allowed)
            );
        }
        Ok(())
    }
    #[tokio::test]
    async fn web_permissions_match_side_effects() -> Result<()> {
        struct Web(AdminAction);
        #[async_trait::async_trait]
        impl AdminAuthorizer for Web {
            async fn authorize(
                &self,
                _: &AdminPrincipal,
                action: AdminAction,
                resource: &AdminResourceRef<'_>,
            ) -> Result<(), AuthorizationDenied> {
                if matches!(
                    resource.kind,
                    "http_route" | "web_provider" | "web_access" | "web_search"
                ) && action == self.0
                {
                    Ok(())
                } else {
                    Err(AuthorizationDenied::forbidden("denied", "Access denied"))
                }
            }
        }
        let (_dir, admin, user) = fixture().await?;
        let registry = crate::admin_routes::operations().into_registered()?;
        for action in [AdminAction::Read, AdminAction::Write, AdminAction::Delete] {
            let view = registry
                .1
                .view(&user, &Web(action.clone()), None, &admin)
                .await?;
            let visible = |id| view.commands.iter().any(|c| c.operation_id == id);
            assert_eq!(visible("web_provider_test"), action == AdminAction::Write);
            assert_eq!(
                visible("web_provider_delete"),
                action == AdminAction::Delete
            );
            assert_eq!(visible("web_provider_get"), action == AdminAction::Read);
            for command in view
                .commands
                .iter()
                .filter(|c| c.operation_id.starts_with("web_"))
            {
                assert!(command.cli_auth_supported);
                assert_eq!(command.guard == Guard::Confirm, action != AdminAction::Read);
                assert_eq!(
                    command
                        .error_codes
                        .iter()
                        .any(|s| s == "OPERATION_COMMITTED"),
                    action != AdminAction::Read
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn redaction_catalog_finds_independent_hit_and_reuse_targets() -> Result<()> {
        struct Targets;
        #[async_trait::async_trait]
        impl AdminAuthorizer for Targets {
            async fn authorize(
                &self,
                _: &AdminPrincipal,
                action: AdminAction,
                resource: &AdminResourceRef<'_>,
            ) -> Result<(), AuthorizationDenied> {
                if action == AdminAction::Read
                    && match resource.kind {
                        "http_route" => matches!(
                            resource.id,
                            Some(
                                "/reversible-redaction/discoveries/120.0/hits/1"
                                    | "/reversible-redaction/discoveries/1.0/reuses"
                            )
                        ),
                        "reversible_redaction" => matches!(resource.id, Some("120.0" | "1.0")),
                        _ => false,
                    }
                {
                    Ok(())
                } else {
                    Err(AuthorizationDenied::forbidden("denied", "denied"))
                }
            }
        }
        let (_dir, gateway, user) = gateway_fixture().await?;
        let mut tx = gateway._sqlite_pool.as_ref().unwrap().begin_write().await?;
        // 网关启动时会并行清理过期历史；两页记录必须都在保留窗口内。
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query("INSERT INTO interaction_observations(id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at,observation_gap) VALUES ('i','p','i','r','route','completed',?,?,0)").bind(now - 119).bind(now).execute(&mut *tx).await?;
        let attrs=stravia_core::storage_codec::encode(serde_json::to_vec(&serde_json::json!({"discoveries":[{"rule_ids":["a","b"],"source_types":["user_message"]}]}))?.into())?;
        sqlx::query("WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<120) INSERT INTO observation_events(sequence,occurred_at,interaction_id,kind,attrs) SELECT n,?+n,'i','credential_mappings_created',? FROM seq").bind(now - 120).bind(attrs).execute(&mut *tx).await?;
        tx.commit().await?;
        let registry = crate::admin_routes::operations().into_registered()?;
        let grants = registry
            .1
            .discovery_grants(&user, &Targets, &gateway.admin())
            .await?;
        assert_eq!(
            grants,
            HashSet::from(["redaction_discovery_hit", "redaction_discovery_reuses"])
        );
        Ok(())
    }

    #[tokio::test]
    async fn redaction_catalog_checks_granted_rule_id_without_projecting_it() -> Result<()> {
        struct Only(String);
        #[async_trait::async_trait]
        impl AdminAuthorizer for Only {
            async fn authorize(
                &self,
                _: &AdminPrincipal,
                action: AdminAction,
                resource: &AdminResourceRef<'_>,
            ) -> Result<(), AuthorizationDenied> {
                if action == AdminAction::Delete
                    && match resource.kind {
                        "http_route" => resource.id.is_some_and(|path| path.ends_with(&self.0)),
                        "reversible_redaction" | "web_provider" => {
                            resource.id == Some(self.0.as_str())
                        }
                        _ => false,
                    }
                {
                    Ok(())
                } else {
                    Err(AuthorizationDenied::forbidden("denied", "denied"))
                }
            }
        }
        let (_dir, admin, user) = fixture().await?;
        let rule=admin.create_credential_custom_rule(serde_json::from_value(serde_json::json!({"name":"private","spec":{"mode":"simple","text":"fixture-value"}}))?).await?;
        let registry = crate::admin_routes::operations().into_registered()?;
        let view = registry
            .1
            .view(&user, &Only(rule.id.clone()), None, &admin)
            .await?;
        assert!(
            view.commands
                .iter()
                .any(|command| command.operation_id == "redaction_custom_delete")
        );
        assert!(
            !view
                .commands
                .iter()
                .any(|command| command.operation_id == "web_provider_delete")
        );
        assert!(!serde_json::to_string(&view)?.contains(&rule.id));
        Ok(())
    }
    #[tokio::test]
    async fn plugin_catalog_projects_only_allowed_read_operations() -> Result<()> {
        struct Sources;
        #[async_trait::async_trait]
        impl AdminAuthorizer for Sources {
            async fn authorize(
                &self,
                _: &AdminPrincipal,
                action: AdminAction,
                resource: &AdminResourceRef<'_>,
            ) -> Result<(), AuthorizationDenied> {
                if matches!(resource.kind, "http_route" | "plugin_source")
                    && action == AdminAction::Read
                {
                    Ok(())
                } else {
                    Err(AuthorizationDenied::forbidden("denied", "Access denied"))
                }
            }
        }
        let (_dir, admin, user) = fixture().await?;
        let registry = crate::admin_routes::operations().into_registered()?;
        let view = registry.1.view(&user, &Sources, None, &admin).await?;
        let visible = |id| view.commands.iter().any(|c| c.operation_id == id);
        assert!(visible("plugin_source_preview") && visible("plugin_source_list"));
        assert!(
            !visible("plugin_source_confirm")
                && !visible("plugin_import")
                && !visible("plugin_marketplace_get")
        );
        assert!(
            !view
                .tasks
                .iter()
                .any(|t| t.command.first() == Some(&"plugin"))
        );
        Ok(())
    }

    #[tokio::test]
    async fn plugin_catalog_checks_concrete_source_and_vendor_grants() -> Result<()> {
        struct Only<'a>(&'a str);
        #[async_trait::async_trait]
        impl AdminAuthorizer for Only<'_> {
            async fn authorize(
                &self,
                _: &AdminPrincipal,
                action: AdminAction,
                resource: &AdminResourceRef<'_>,
            ) -> Result<(), AuthorizationDenied> {
                let allowed = match resource.kind {
                    "http_route" => resource.id.is_some_and(|path| path.contains(self.0)),
                    "plugin_source" => action == AdminAction::Write && resource.id == Some(self.0),
                    "vendor_plugin" => action == AdminAction::Delete && resource.id == Some(self.0),
                    _ => false,
                };
                if allowed {
                    Ok(())
                } else {
                    Err(AuthorizationDenied::forbidden("denied", "Access denied"))
                }
            }
        }
        let (dir, _, user) = fixture().await?;
        let gw = stravia_core::Gateway::new(stravia_core::config::GatewayConfig {
            data_dir: dir.path().join("targets"),
            ..Default::default()
        })
        .await?;
        let vendor =
            stravia_core::plugin::test_support::install_test_fixture_vendor(&gw, "lifecycle-v1")
                .await?;
        let admin = gw.admin();
        let registry = crate::admin_routes::operations().into_registered()?;
        for (id, update, uninstall) in [
            (
                stravia_core::plugin::marketplace::OFFICIAL_SOURCE_ID,
                true,
                false,
            ),
            (vendor.as_str(), false, true),
            ("absent", false, false),
        ] {
            let view = registry.1.view(&user, &Only(id), None, &admin).await?;
            let visible = |op| view.commands.iter().any(|c| c.operation_id == op);
            assert_eq!(visible("plugin_source_update"), update);
            assert_eq!(visible("plugin_uninstall"), uninstall);
            assert!(!visible("plugin_list") && !visible("plugin_source_list"));
        }
        Ok(())
    }

    struct TargetOnly<'a> {
        project: &'a str,
        key: Option<&'a str>,
        readable: bool,
    }

    #[async_trait::async_trait]
    impl AdminAuthorizer for TargetOnly<'_> {
        async fn authorize(
            &self,
            _: &AdminPrincipal,
            action: AdminAction,
            resource: &AdminResourceRef<'_>,
        ) -> Result<(), AuthorizationDenied> {
            let allowed = match resource.kind {
                "http_route" => resource.id.is_some_and(|path| !path.contains('{')),
                "project" if action == AdminAction::Read => self.readable,
                "project" => {
                    resource.id == Some(self.project)
                        && resource.project_id.is_none_or(|id| id == self.project)
                }
                "api_key" => resource.id.is_some() && resource.id == self.key,
                _ => true,
            };
            if allowed {
                Ok(())
            } else {
                Err(AuthorizationDenied::forbidden("denied", "Access denied"))
            }
        }
    }

    #[tokio::test]
    async fn worker_enrollment_revoke_requires_a_concrete_authorized_token_path() -> Result<()> {
        struct TokenPath(String);
        #[async_trait::async_trait]
        impl AdminAuthorizer for TokenPath {
            async fn authorize(
                &self,
                _: &AdminPrincipal,
                _: AdminAction,
                resource: &AdminResourceRef<'_>,
            ) -> Result<(), AuthorizationDenied> {
                if resource.kind == "http_route" && resource.id != Some(self.0.as_str()) {
                    return Err(AuthorizationDenied::forbidden("forbidden", "Access denied"));
                }
                Ok(())
            }
        }
        let (_dir, admin, user) = fixture().await?;
        let worker = admin
            .create_worker(stravia_admin::workers::CreateWorkerRequest {
                name: "worker".into(),
                ..Default::default()
            })
            .await?;
        let registry = crate::admin_routes::operations().into_registered()?;
        for (id, visible) in [
            (worker.enrollment_token.id.as_str(), true),
            ("other", false),
            ("{token_id}", false),
        ] {
            let policy = TokenPath(format!(
                "/workers/{}/enrollment-tokens/{id}",
                worker.worker.id
            ));
            let view = registry.1.view(&user, &policy, None, &admin).await?;
            assert_eq!(
                view.commands
                    .iter()
                    .any(|c| c.operation_id == "worker_enrollment_revoke"),
                visible
            );
        }
        let remaining = admin
            .create_worker(stravia_admin::workers::CreateWorkerRequest {
                name: "remaining".into(),
                ..Default::default()
            })
            .await?;
        admin.delete_worker(&worker.worker.id).await?;
        for (target, visible) in [(&worker, false), (&remaining, true)] {
            let policy = TokenPath(format!(
                "/workers/{}/enrollment-tokens/{}",
                target.worker.id, target.enrollment_token.id
            ));
            let view = registry.1.view(&user, &policy, None, &admin).await?;
            assert_eq!(
                view.commands
                    .iter()
                    .any(|c| c.operation_id == "worker_enrollment_revoke"),
                visible
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn explicit_project_writes_require_a_readable_target_with_id_permissions() -> Result<()> {
        let (_dir, admin, user) = fixture().await?;
        let project = admin
            .create_project(serde_json::from_value(
                serde_json::json!({"name":"allowed"}),
            )?)
            .await?;
        let registry = crate::admin_routes::operations().into_registered()?;
        for readable in [true, false] {
            let policy = TargetOnly {
                project: &project.id,
                key: None,
                readable,
            };
            let catalog = registry.1.view(&user, &policy, None, &admin).await?;
            for id in ["project_update", "project_reset_spend", "project_delete"] {
                assert_eq!(
                    catalog.commands.iter().any(|c| c.operation_id == id),
                    readable,
                    "{id}"
                );
            }
            assert!(
                !catalog
                    .commands
                    .iter()
                    .any(|c| c.operation_id == "project_create")
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn project_creation_does_not_grant_explicit_project_writes() -> Result<()> {
        struct CreateOnly;
        #[async_trait::async_trait]
        impl AdminAuthorizer for CreateOnly {
            async fn authorize(
                &self,
                _: &AdminPrincipal,
                action: AdminAction,
                resource: &AdminResourceRef<'_>,
            ) -> Result<(), AuthorizationDenied> {
                if resource.kind != "project"
                    || action == AdminAction::Read
                    || (action == AdminAction::Write && resource.id.is_none())
                {
                    Ok(())
                } else {
                    Err(AuthorizationDenied::forbidden("denied", "Access denied"))
                }
            }
        }
        let (_dir, admin, user) = fixture().await?;
        let registry = crate::admin_routes::operations().into_registered()?;
        let view = registry
            .1
            .view(&user, &CreateOnly, Some("default"), &admin)
            .await?;
        let visible = |id: &str| view.commands.iter().any(|c| c.operation_id == id);
        assert!(visible("project_create"));
        assert!(visible("project_get"));
        for id in ["project_update", "project_reset_spend", "project_delete"] {
            assert!(!visible(id), "{id}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn global_key_targets_do_not_depend_on_scoped_cache_or_command_order() -> Result<()> {
        let (_dir, admin, user) = fixture().await?;
        let other = admin
            .create_project(serde_json::from_value(serde_json::json!({"name":"other"}))?)
            .await?;
        let key = admin
            .create_api_key(serde_json::from_value(
                serde_json::json!({"name":"source","project_id":other.id}),
            )?)
            .await?;
        let policy = TargetOnly {
            project: &other.id,
            key: Some(&key.id),
            readable: true,
        };
        let mut registry = crate::admin_routes::operations().into_registered()?;
        let catalog = std::sync::Arc::get_mut(&mut registry.1).unwrap();
        for _ in 0..2 {
            for project in [Some("default"), None, Some(other.id.as_str())] {
                let view = catalog.view(&user, &policy, project, &admin).await?;
                let visible = |id: &str| view.commands.iter().any(|c| c.operation_id == id);
                assert!(visible("api_key_rebind"));
                assert_eq!(visible("api_key_get"), project == Some(other.id.as_str()));
            }
            catalog.commands.reverse();
        }
        Ok(())
    }

    #[tokio::test]
    async fn read_preflight_uses_only_project_filters_consumed_by_the_handler() -> Result<()> {
        struct ProjectRoute;
        #[async_trait::async_trait]
        impl AdminAuthorizer for ProjectRoute {
            async fn authorize(
                &self,
                _: &AdminPrincipal,
                _: AdminAction,
                resource: &AdminResourceRef<'_>,
            ) -> Result<(), AuthorizationDenied> {
                if resource.project_id == Some("team") {
                    Ok(())
                } else {
                    Err(AuthorizationDenied::forbidden("denied", "Access denied"))
                }
            }
        }
        let (_dir, _admin, user) = fixture().await?;
        let catalog = crate::admin_routes::operations().into_registered()?.1;
        let mut scoped = user.clone();
        scoped.project_scopes = Some(vec!["team".into()]);
        for (method, suffix) in [
            (axum::http::Method::GET, "/models"),
            (axum::http::Method::PUT, "/features/web-fetch"),
        ] {
            let template = format!("/api/v1/projects/{{project_id}}{suffix}");
            let uri = template.replace("{project_id}", "team").parse()?;
            catalog
                .session(&method, &template)
                .authorize(&uri, &scoped, &ProjectRoute, Some("team"))
                .await
                .expect("authorized project path");
        }
        for (path, query) in [
            ("/api-keys", "project_id=team&project_id=other"),
            ("/api-keys", "project_id=team&scope=other"),
            ("/api-keys", "project_id=%20team"),
            (
                "/observations/interactions",
                "project=team&project_id=other",
            ),
            (
                "/observations/interactions",
                "project_id=team&project_ids=other",
            ),
        ] {
            let access = catalog.session(&axum::http::Method::GET, &format!("/api/v1{path}"));
            let uri = format!("{path}?{query}").parse()?;
            assert_eq!(
                access
                    .authorize(&uri, &user, &ProjectRoute, None)
                    .await
                    .unwrap_err()
                    .status(),
                axum::http::StatusCode::BAD_REQUEST,
                "{query}"
            );
        }
        for (path, allowed) in [
            ("/api-keys", true),
            ("/api-keys/{api_key_id}", true),
            ("/observations/interactions", true),
            ("/stats/overview", true),
            ("/projects", false),
            ("/stats/projects", false),
        ] {
            let access = catalog.session(&axum::http::Method::GET, &format!("/api/v1{path}"));
            let uri =
                format!("{}?project_id=te%61m", path.replace("{api_key_id}", "key")).parse()?;
            assert_eq!(
                access
                    .authorize(&uri, &user, &ProjectRoute, None)
                    .await
                    .is_ok(),
                allowed,
                "{path}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn project_scoped_catalog_excludes_global_operations_even_under_permissive_policy()
    -> Result<()> {
        struct Permissive;
        #[async_trait::async_trait]
        impl AdminAuthorizer for Permissive {
            async fn authorize(
                &self,
                _: &AdminPrincipal,
                _: AdminAction,
                _: &AdminResourceRef<'_>,
            ) -> Result<(), AuthorizationDenied> {
                Ok(())
            }
        }
        let (_dir, admin, mut user) = fixture().await?;
        user.project_scopes = Some(vec!["team".into()]);
        let registry = crate::admin_routes::operations().into_registered()?;
        for (method, path) in [
            (axum::http::Method::GET, "/api/v1/status"),
            (axum::http::Method::GET, "/api/v1/capabilities"),
            (axum::http::Method::GET, "/api/v1/currency"),
            (axum::http::Method::POST, "/api/v1/spend/preview"),
            (axum::http::Method::GET, "/api/v1/user-quota/spend"),
            (axum::http::Method::GET, "/api/v1/user-quota/rpm"),
            (
                axum::http::Method::GET,
                "/api/v1/account/preferences/background",
            ),
            (axum::http::Method::GET, "/api/v1/cli/devices"),
            (axum::http::Method::DELETE, "/api/v1/cli/devices/{id}"),
        ] {
            let session = registry.1.session(&method, path);
            assert!(
                session
                    .authorize(&path.parse()?, &user, &Permissive, None)
                    .await
                    .is_ok()
            );
            assert!(
                session
                    .authorize(&path.parse()?, &user, &SingleAdminAuthorizer, None)
                    .await
                    .is_err()
            );
        }
        for (method, path) in [
            (axum::http::Method::PUT, "/api/v1/currency"),
            (axum::http::Method::PUT, "/api/v1/user-quota/spend"),
            (axum::http::Method::PUT, "/api/v1/user-quota/rpm"),
            (axum::http::Method::POST, "/api/v1/user-quota/spend/reset"),
        ] {
            assert!(
                registry
                    .1
                    .session(&method, path)
                    .authorize(&path.parse()?, &user, &Permissive, None)
                    .await
                    .is_err(),
                "{path}"
            );
        }
        for op in registry
            .1
            .commands
            .iter()
            .filter(|op| matches!(op.meta.operation_id, "currency_get" | "spend_preview"))
        {
            assert!(
                op.allowed(
                    &user,
                    &Permissive,
                    &op.path,
                    None,
                    PermissionTarget::Request(None)
                )
                .await
                .is_none()
            );
        }
        for (path, query) in [
            ("/stats/projects", "?project_id=team"),
            ("/instance-window", ""),
            ("/stats/overview", ""),
            ("/stats/models", "?project_ids=team,other"),
            ("/stats/series", "?project_id=other"),
        ] {
            let path = format!("/api/v1{path}");
            assert_eq!(
                registry
                    .1
                    .session(&axum::http::Method::GET, &path)
                    .authorize_report(&format!("{path}{query}").parse()?, &user, &Permissive)
                    .await,
                Err(axum::http::StatusCode::FORBIDDEN)
            );
        }
        user.project_scopes.as_mut().unwrap().push("second".into());
        assert_eq!(
            registry
                .1
                .session(&axum::http::Method::GET, "/api/v1/stats/overview")
                .authorize_report(
                    &"/stats/overview?project_ids=team,second".parse()?,
                    &user,
                    &Permissive
                )
                .await,
            Ok(())
        );
        let catalog = registry
            .1
            .view(&user, &Permissive, Some("team"), &admin)
            .await?;
        let visible = |id: &str| {
            catalog
                .commands
                .iter()
                .any(|command| command.operation_id == id)
        };
        for id in [
            "stats_runtime_resources",
            "stats_providers",
            "stats_workers",
            "stats_projects",
            "system_status",
            "system_capabilities",
            "system_instance_window",
            "project_list",
            "project_update",
            "project_reset_spend",
            "plugin_list",
            "plugin_source_preview",
            "provider_list",
            "route_list",
            "api_key_rebind",
        ] {
            assert!(!visible(id), "{id}");
        }
        for id in [
            "stats_overview",
            "stats_series",
            "stats_models",
            "stats_api_keys",
            "stats_sources",
            "project_get",
            "project_models",
            "project_set_web_fetch",
            "api_key_create",
        ] {
            assert!(visible(id), "{id}");
        }
        assert!(
            catalog
                .commands
                .iter()
                .flat_map(|command| &command.candidate_sources)
                .all(|source| visible(source.operation_id))
        );
        Ok(())
    }
}
