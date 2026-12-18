//! Server 和 Desktop 共用 OAuth 工具目录；既不接受控制台会话，也不接受模型 API Key。
use super::cli::{failure, success};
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
        .route("/cli/projects/{project}/commands", get(project_commands))
        .route("/cli/projects/{project}/tools", get(list))
        .route(
            "/cli/projects/{project}/tools/{name}",
            get(describe).post(call),
        )
        .with_state(Tools { auth, gateway })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    scope: Option<String>,
}

impl Tools {
    async fn authorize(
        &self,
        headers: &HeaderMap,
        project: &str,
        query: &Scope,
    ) -> Result<AuthorizedTools, CliError> {
        let token = bearer_token(headers).ok_or(CliError::Unauthorized)?;
        let session = self.auth.authenticate(token).await?;
        self.auth.require_tools(&session.user, project).await?;
        let mut history = self.auth.may_read_history(&session.user, project).await;
        let mut context = ToolContext::cli(session.user.user_id, project.to_owned());
        for value in headers.get_all("x-stravia-disabled-capabilities") {
            let value = value.to_str().map_err(|_| CliError::InvalidRequest)?;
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
        self.gateway
            .authorize_tools(context, query.scope.as_deref().unwrap_or("unified"))
            .await
            .map_err(|error| match error {
                ToolAccessError::Internal(message) => {
                    CliError::Unavailable(anyhow::anyhow!(message))
                }
                ToolAccessError::NotFound(_) | ToolAccessError::Forbidden { .. } => {
                    CliError::Forbidden
                }
            })
    }
}

fn tool_error(error: ToolError) -> Response {
    let status = match error.code {
        "unauthorized" => StatusCode::UNAUTHORIZED,
        "authorization_failed" | "tool_unavailable" => StatusCode::FORBIDDEN,
        "tool_not_found" => StatusCode::NOT_FOUND,
        "invalid_input" => StatusCode::BAD_REQUEST,
        "user_spend_limit" | "project_spend_limit" | "user_rpm_limit" | "project_rpm_limit" => {
            StatusCode::TOO_MANY_REQUESTS
        }
        "timeout" => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    };
    (status, success(json!({"error":error.code}))).into_response()
}

fn metadata(tool: ResolvedTool) -> Value {
    json!({"name": tool.exposed_name, "description": tool.description,
        "input_schema": tool.input_schema, "output_schema": tool.output_schema})
}

// 与工具发现共用 OAuth、项目权限和本次能力偏好，不能作为后续调用的授权证明。
async fn project_commands(
    State(state): State<Tools>,
    Path(project): Path<String>,
    Query(scope): Query<Scope>,
    headers: HeaderMap,
) -> Response {
    let catalog = match state.authorize(&headers, &project, &scope).await {
        Ok(catalog) => catalog,
        Err(error) => return failure(error),
    };
    match catalog.list().await {
        Ok(tools) => success(commands::catalog(&project, tools)),
        Err(error) => tool_error(error),
    }
}

async fn list(
    State(state): State<Tools>,
    Path(project): Path<String>,
    Query(scope): Query<Scope>,
    headers: HeaderMap,
) -> Response {
    let catalog = match state.authorize(&headers, &project, &scope).await {
        Ok(catalog) => catalog,
        Err(error) => return failure(error),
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
    let catalog = match state.authorize(&headers, &project, &scope).await {
        Ok(catalog) => catalog,
        Err(error) => return failure(error),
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
    let catalog = match state.authorize(request.headers(), &project, &scope).await {
        Ok(catalog) => catalog,
        Err(error) => return failure(error),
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
            match state.authorize(&parts.headers, &target, &scope).await {
                Ok(_) => Ok(Bytes::new()),
                Err(CliError::Unauthorized) => Err(ArtifactError::Unauthorized),
                Err(CliError::Unavailable(error)) => Err(ArtifactError::Storage(error.to_string())),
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
