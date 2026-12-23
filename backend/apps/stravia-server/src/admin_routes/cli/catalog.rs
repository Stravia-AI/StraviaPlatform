//! 只投影装配时已校验的静态操作，不读取动态工具或 v1 命令。
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use stravia_admin::identity::{AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef};
use stravia_api_contract::{
    Action, CandidateSource, Guard, Idempotency, OperationMeta, Permission, TaskSpec,
};
use utoipa::{ToSchema, openapi::OpenApi};

pub(crate) struct Catalog {
    commands: Vec<Registered>,
    tasks: Vec<TaskSpec>,
    schemas: Value,
}

struct Registered {
    meta: OperationMeta,
    project_scoped: bool,
    method: axum::http::Method,
    path: String,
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
    commands: Vec<ManagementCommand<'a>>,
    tasks: Vec<&'a TaskSpec>,
    components: CatalogComponents<'a>,
}

#[derive(Serialize, ToSchema)]
struct CatalogComponents<'a> {
    schemas: BTreeMap<&'a str, &'a Value>,
}

#[derive(Serialize, ToSchema)]
struct ManagementCommand<'a> {
    operation_id: &'static str,
    command_path: &'static [&'static str],
    method: &'a str,
    path_template: &'a str,
    params: &'a [Value],
    request_body_required: bool,
    request_schema: &'a Value,
    response_schema: &'a Value,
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

impl Catalog {
    pub(crate) fn new(
        doc: OpenApi,
        operations: Vec<OperationMeta>,
        tasks: Vec<TaskSpec>,
    ) -> Result<Self> {
        let mut document = serde_json::to_value(doc)?;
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
            let mut params: Vec<Value> = Vec::new();
            for source in [item, op] {
                for param in source["parameters"].as_array().into_iter().flatten() {
                    let resolved = resolve(param).unwrap_or(param);
                    params.retain(|old| {
                        old["in"] != resolved["in"] || old["name"] != resolved["name"]
                    });
                    params.push(resolved.clone());
                }
            }
            let body = resolve(&op["requestBody"]).unwrap_or(&op["requestBody"]);
            let request_schema = &body["content"]["application/json"]["schema"];
            let response_schema = op["responses"]
                .as_object()
                .and_then(|responses| responses.iter().find(|(s, _)| s.starts_with('2')))
                .map(|(_, response)| {
                    &resolve(response).unwrap_or(response)["content"]["application/json"]["schema"]
                })
                .unwrap_or(&Value::Null);
            let mut schemas = BTreeSet::new();
            for value in params.iter().chain([request_schema, response_schema]) {
                collect_schemas(value, &document["components"]["schemas"], &mut schemas)?;
            }
            commands.push(Registered {
                meta,
                method: method.to_ascii_uppercase().parse()?,
                path: path.clone(),
                project_scoped: params.iter().any(|p| {
                    p["name"] == "project_id" && (p["in"] == "path" || p["in"] == "query")
                }),
                params,
                request_body_required: body["required"] == true,
                request_schema: request_schema.clone(),
                response_schema: response_schema.clone(),
                schemas,
                cli_auth_supported: op["security"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|mode| mode.get("cliOAuth").is_some()),
                error_codes: serde_json::from_value(op["x-stravia-error-codes"].clone())?,
            });
        }
        Ok(Self {
            commands,
            tasks,
            schemas: document["components"]["schemas"].take(),
        })
    }

    pub(super) async fn view(
        &self,
        user: &AdminPrincipal,
        authorizer: &dyn AdminAuthorizer,
        project: &str,
    ) -> ManagementCatalog<'_> {
        let mut commands = Vec::new();
        let mut visible = HashSet::new();
        let mut schemas = BTreeMap::new();
        'command: for command in &self.commands {
            let meta = command.meta;
            let project_id = command.project_scoped.then_some(project);
            if meta.guard == Guard::ChannelOnly
                || (project_id.is_none() && user.project_scopes.is_some())
            {
                continue;
            }
            let route = command.path.replace("{project_id}", project);
            if authorizer
                .authorize(
                    user,
                    crate::http_auth::admin_action(&command.method),
                    &AdminResourceRef::new("http_route", Some(&route)),
                )
                .await
                .is_err()
            {
                continue;
            }
            let mut shared_key_allowed = None;
            for permission in meta.permissions {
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
                    id: if command.path.contains("{project_id}") {
                        project_id
                    } else {
                        None
                    },
                    project_id,
                };
                let allowed = super::allows_resource(user, authorizer, action, &resource).await;
                if shared {
                    shared_key_allowed = Some(allowed);
                } else if !allowed {
                    continue 'command;
                }
            }
            visible.insert(meta.operation_id);
            for name in &command.schemas {
                schemas.insert(name.as_str(), &self.schemas[name]);
            }
            commands.push(ManagementCommand {
                operation_id: meta.operation_id,
                command_path: meta.command,
                method: command.method.as_str(),
                path_template: &command.path,
                params: &command.params,
                request_body_required: command.request_body_required,
                request_schema: &command.request_schema,
                response_schema: &command.response_schema,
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
            .filter(|t| t.operations.iter().all(|id| visible.contains(id)))
            .collect();
        ManagementCatalog {
            version: 2,
            commands,
            tasks,
            components: CatalogComponents { schemas },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stravia_admin::identity::SingleAdminAuthorizer;

    #[tokio::test]
    async fn project_scoped_catalog_excludes_global_operations_even_under_permissive_policy()
    -> Result<()> {
        let user = AdminPrincipal {
            user_id: "member".into(),
            session_id: "grant".into(),
            username: None,
            roles: vec!["admin".into()],
            project_scopes: Some(vec!["team".into()]),
        };
        let registry = crate::admin_routes::operations().into_registered()?;
        let catalog = registry.1.view(&user, &SingleAdminAuthorizer, "team").await;
        let visible = |id: &str| {
            catalog
                .commands
                .iter()
                .any(|command| command.operation_id == id)
        };
        for id in [
            "project_list",
            "project_update",
            "project_reset_spend",
            "provider_list",
            "route_list",
            "api_key_rebind",
        ] {
            assert!(!visible(id), "{id}");
        }
        for id in [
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
