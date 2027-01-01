//! Server 和 Desktop 共用 OAuth 与项目 Key 工具目录；不接受控制台会话。
use super::cli::{conditional_json, failure, success};
use crate::http_auth::bearer_token;
use axum::{
    Json, Router,
    extract::{FromRequest, Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use bytes::Bytes;
use futures::{StreamExt, stream};
use serde::Deserialize;
use serde_json::{Value, json};
use stravia_admin::identity::cli::{CliAuth, CliError};
use stravia_core::{
    Gateway,
    media_generation::MediaGenerationKind,
    proxy::security::ClientCredential,
    public_tools::{
        AuthorizedTools, ResolvedTool, ToolAccessError, ToolContext, ToolError, ToolFile,
    },
};
use stravia_runtime_contract::artifact::{ArtifactByteStream, ArtifactError};

mod commands;

/// 可通过请求头收窄的复合工具能力。不会接收本地配置的其他字段。
pub(super) const CAPABILITIES: &[&str] = &[
    "web_fetch",
    "search",
    "tasks",
    "history",
    "image_generation",
    "speech_generation",
    "StraviaRead",
];

#[derive(Clone)]
struct Tools {
    auth: CliAuth,
    gateway: Gateway,
}

pub(super) fn router(auth: CliAuth, gateway: Gateway) -> Router {
    Router::new()
        .route("/cli/projects/{project}/skills", get(skills))
        .route("/cli/projects/{project}/commands", get(project_commands))
        .route("/cli/projects/{project}/tools", get(list))
        .route(
            "/cli/projects/{project}/tools/{name}",
            get(describe).post(call).layer(axum::middleware::from_fn(
                |request: Request, next: axum::middleware::Next| {
                    use stravia_core::instance_window::{HttpSurface, deliver_http};
                    deliver_http(HttpSurface::Cli, next.run(request))
                },
            )),
        )
        .with_state(Tools { auth, gateway })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    scope: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Skills,
    Discover,
    Execute,
}

impl Tools {
    async fn authorize(
        &self,
        headers: &HeaderMap,
        project: &str,
        query: &Scope,
        operation: Operation,
    ) -> Result<AuthorizedTools, Response> {
        if headers.get_all(header::AUTHORIZATION).iter().count() != 1 {
            return Err(failure(CliError::Unauthorized));
        }
        let token = bearer_token(headers).ok_or_else(|| failure(CliError::Unauthorized))?;
        let (mut context, mut history, key) = match self.auth.authenticate(token).await {
            Ok(session) => {
                let access = self
                    .auth
                    .skill_access(&session.user, project)
                    .await
                    .map_err(failure)?;
                if operation != Operation::Skills && !access.has_execute_tools {
                    return Err(failure(CliError::Forbidden));
                }
                let history = operation != Operation::Skills
                    && self.auth.may_read_history(&session.user, project).await;
                (
                    ToolContext::cli(session.user.user_id, project.to_owned())
                        .with_oauth_skill_access(access),
                    history,
                    None,
                )
            }
            Err(CliError::Unauthorized) => {
                let credential = ClientCredential::from_secret(Some(token.to_owned()));
                let key = self
                    .gateway
                    .authenticate_tool_key(&credential)
                    .await
                    .map_err(|error| {
                        if error.http_status().is_server_error() {
                            return problem(
                                StatusCode::SERVICE_UNAVAILABLE,
                                "auth_unavailable",
                                "Authentication service unavailable.",
                                "Try again later.",
                            );
                        }
                        problem(
                            error.http_status(),
                            error.stable_code(),
                            &error.message(),
                            "Check the project API key and its status.",
                        )
                    })?;
                let context = key.context();
                if context.project_id != project {
                    return Err(problem(
                        StatusCode::FORBIDDEN,
                        "project_key_mismatch",
                        "The API key does not belong to the selected project.",
                        "Select the project that issued this key or use a key for the selected project.",
                    ));
                }
                (context, false, Some(key))
            }
            Err(error) => return Err(failure(error)),
        };
        for value in headers.get_all("x-stravia-disabled-capabilities") {
            let value = value
                .to_str()
                .map_err(|_| failure(CliError::InvalidRequest))?;
            for name in value.split(',').map(str::trim) {
                match name {
                    "web_fetch" => context = context.without_web_fetch(),
                    "search" => context = context.without_search(),
                    "tasks" => context = context.without_task_queries(),
                    "history" => history = false,
                    "image_generation" => {
                        context = context.without_generation(MediaGenerationKind::Image)
                    }
                    "speech_generation" => {
                        context = context.without_generation(MediaGenerationKind::Speech)
                    }
                    "StraviaRead" => context = context.without_read(),
                    _ => {}
                }
            }
        }
        if history {
            context = context.with_cli_history();
        }
        let tools = self
            .gateway
            .authorize_tools(context, query.scope.as_deref().unwrap_or("unified"))
            .await
            .map_err(access_error)?;
        if operation == Operation::Execute
            && let Some(key) = key
        {
            key.admit().await.map_err(tool_error)?;
        }
        Ok(tools)
    }
}

fn problem(status: StatusCode, code: &str, message: &str, hint: &str) -> Response {
    let retryable = status == StatusCode::SERVICE_UNAVAILABLE || code.ends_with("_rpm_limit");
    let body = json!({
        "error": code, "code": code, "message": message, "hint": hint,
        "retryable": retryable, "params": {}
    });
    (status, success(body)).into_response()
}

fn access_error(error: ToolAccessError) -> Response {
    match error {
        ToolAccessError::Forbidden { code, message } => problem(
            StatusCode::FORBIDDEN,
            code,
            &message,
            "Check the license, server status and permissions for this scope.",
        ),
        ToolAccessError::NotFound(message) => problem(
            StatusCode::NOT_FOUND,
            "scope_not_found",
            &message,
            "Check the tool scope or omit it for the unified catalog.",
        ),
        ToolAccessError::Internal(_) => problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "tool_catalog_unavailable",
            "Tool catalog unavailable.",
            "Try again later.",
        ),
    }
}

#[tokio::test]
async fn cli_forbidden_scope_keeps_host_code_and_message() {
    for code in [
        "license_required",
        "mcp_server_disabled",
        "mcp_scope_denied",
    ] {
        let response = access_error(ToolAccessError::Forbidden {
            code,
            message: "Scope unavailable".into(),
        });
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], code);
        assert_eq!(body["message"], "Scope unavailable");
        assert_eq!(body["retryable"], false);
        assert!(body["params"].is_object() && body["hint"].is_string());
    }
}

fn tool_error(error: ToolError) -> Response {
    let status = error.cli_status();
    if status.is_server_error() {
        problem(
            status,
            error.code,
            "Tool execution unavailable.",
            "Check the tool status before retrying.",
        )
    } else {
        problem(
            status,
            error.code,
            &error.message,
            "Check the tool description and project permissions.",
        )
    }
}

#[test]
fn cli_tool_timeout_is_scoped_to_the_resolved_name() {
    let tool = ResolvedTool {
        exposed_name: "example".into(),
        description: None,
        input_schema: json!({}),
        output_schema: None,
        timeout_hint_secs: Some(130),
    };
    assert_eq!(metadata(tool.clone())["timeout_hint_secs"], 130);
    let catalog = commands::catalog("example", vec![tool]);
    let entries = &catalog["commands"];
    assert_eq!(entries[0]["timeout_hint_secs"], 15);
    assert_eq!(entries[2]["timeout_hint_secs"], 75);
    assert_eq!(entries[2]["action"]["tool_timeouts"]["example"], 130);
}

fn metadata(tool: ResolvedTool) -> Value {
    let mut entry = json!({"name": tool.exposed_name, "description": tool.description,
        "input_schema": tool.input_schema, "output_schema": tool.output_schema});
    commands::delivery(&mut entry, Some(&tool));
    entry
}

// 与工具发现共用主体、项目权限和本次能力偏好，不能作为后续调用的授权证明。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SkillQuery {
    slug: Option<String>,
}

async fn skills(
    State(state): State<Tools>,
    Path(project): Path<String>,
    Query(query): Query<SkillQuery>,
    headers: HeaderMap,
) -> Response {
    let catalog = match state
        .authorize(
            &headers,
            &project,
            &Scope { scope: None },
            Operation::Skills,
        )
        .await
    {
        Ok(catalog) => catalog,
        Err(response) => return response,
    };
    match catalog.skills(query.slug.as_deref()).await {
        Ok(directory) => success(directory),
        Err(error) => tool_error(error),
    }
}

async fn project_commands(
    State(state): State<Tools>,
    Path(project): Path<String>,
    Query(scope): Query<Scope>,
    headers: HeaderMap,
) -> Response {
    let catalog = match state
        .authorize(&headers, &project, &scope, Operation::Discover)
        .await
    {
        Ok(catalog) => catalog,
        Err(response) => return response,
    };
    match catalog.list().await {
        Ok(tools) => conditional_json(&headers, commands::catalog(&project, tools)),
        Err(error) => tool_error(error),
    }
}

async fn list(
    State(state): State<Tools>,
    Path(project): Path<String>,
    Query(scope): Query<Scope>,
    headers: HeaderMap,
) -> Response {
    let catalog = match state
        .authorize(&headers, &project, &scope, Operation::Discover)
        .await
    {
        Ok(catalog) => catalog,
        Err(response) => return response,
    };
    match catalog.list().await {
        Ok(tools) => success(
            json!({"project_id": project, "tools": tools.into_iter().map(metadata).collect::<Vec<_>>() }),
        ),
        Err(error) => tool_error(error),
    }
}

async fn describe(
    State(state): State<Tools>,
    Path((project, name)): Path<(String, String)>,
    Query(scope): Query<Scope>,
    headers: HeaderMap,
) -> Response {
    let catalog = match state
        .authorize(&headers, &project, &scope, Operation::Discover)
        .await
    {
        Ok(catalog) => catalog,
        Err(response) => return response,
    };
    match catalog.list().await {
        Ok(tools) => match tools.into_iter().find(|tool| tool.exposed_name == name) {
            Some(tool) => success(json!({"project_id": project, "tool": metadata(tool)})),
            None => tool_error(ToolError::new("tool_not_found", "Unknown tool")),
        },
        Err(error) => tool_error(error),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    arguments: serde_json::Map<String, Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileCall {
    arguments: serde_json::Map<String, Value>,
    files: Vec<ToolFile>,
}

// 四字节大端长度 + 有界 JSON + 连续原始文件。即使首个 HTTP 块同时携带文件也只复制头部。
async fn file_call(body: axum::body::Body) -> Result<(FileCall, ArtifactByteStream), CliError> {
    let mut stream = body.into_data_stream();
    let mut pending = Bytes::new();
    let mut header = Vec::new();
    let mut needed = 4;
    loop {
        while header.len() < needed {
            if pending.is_empty() {
                pending = stream
                    .next()
                    .await
                    .ok_or(CliError::InvalidRequest)?
                    .map_err(|_| CliError::InvalidRequest)?;
            }
            header.extend_from_slice(&pending.split_to(pending.len().min(needed - header.len())));
        }
        if needed != 4 {
            break;
        }
        let length = u32::from_be_bytes(header[..4].try_into().expect("four-byte length")) as usize;
        if !(1..=2 * 1024 * 1024).contains(&length) {
            return Err(CliError::InvalidRequest);
        }
        needed += length;
    }
    let call = serde_json::from_slice(&header[4..]).map_err(|_| CliError::InvalidRequest)?;
    let data =
        stream::once(async move { Ok(pending) }).chain(stream.map(|chunk| {
            chunk.map_err(|_| ArtifactError::Invalid("Unreadable request body".into()))
        }));
    Ok((call, Box::pin(data)))
}

async fn call(
    State(state): State<Tools>,
    Path((project, name)): Path<(String, String)>,
    Query(scope): Query<Scope>,
    request: Request,
) -> Response {
    let catalog = match state
        .authorize(request.headers(), &project, &scope, Operation::Execute)
        .await
    {
        Ok(catalog) => catalog,
        Err(response) => return response,
    };
    let (arguments, files) = if request
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|value| {
            value
                .as_bytes()
                .eq_ignore_ascii_case(b"application/vnd.stravia.tool-files")
        }) {
        let (parts, body) = request.into_parts();
        let (input, bytes) = match file_call(body).await {
            Ok(input) => input,
            Err(error) => return failure(error),
        };
        // 慢上传期间可能撤销登录或项目权限。最后一个文件发布前重新验证。
        let target = project.clone();
        let verify = stream::once(async move {
            match state
                .authorize(&parts.headers, &target, &scope, Operation::Discover)
                .await
            {
                Ok(_) => Ok(Bytes::new()),
                Err(response) if response.status() == StatusCode::UNAUTHORIZED => {
                    Err(ArtifactError::Unauthorized)
                }
                Err(response) if response.status().is_server_error() => Err(
                    ArtifactError::Storage("Tool authorization unavailable".into()),
                ),
                Err(_) => Err(ArtifactError::Forbidden),
            }
        });
        (
            input.arguments,
            Some((
                input.files,
                Box::pin(bytes.chain(verify)) as ArtifactByteStream,
            )),
        )
    } else {
        let Ok(Json(input)) = Json::<Call>::from_request(request, &()).await else {
            return failure(CliError::InvalidRequest);
        };
        (input.arguments, None)
    };
    match catalog
        .call_with_files(&name, Value::Object(arguments), files, Default::default())
        .await
    {
        Ok((result, files)) => {
            let mut response = json!({"project_id":project, "name":name, "is_error":result.is_error,
                "structured_content":result.structured_content, "content":result.content});
            if !files.is_empty() {
                response["files"] = Value::Array(files.into_iter().map(|a| json!({"path":a.reference(), "size":a.size, "mime_type":a.mime_type})).collect());
            }
            success(response)
        }
        Err(error) => tool_error(error),
    }
}
