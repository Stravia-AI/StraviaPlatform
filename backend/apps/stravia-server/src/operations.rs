//! 只注册固定的管理操作。宿主注入的路由与内置操作经过同一授权层。
use anyhow::{Result, ensure};
use axum::{
    Json, Router,
    body::to_bytes,
    extract::Request,
    http::{Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde_json::Value;
use stravia_api_contract::{CommitState, ErrorEnvelope};
use stravia_api_contract::{OperationMeta, StraviaExtensionModifier, TaskSpec};
use stravia_core::Gateway;
use utoipa::openapi::{
    OpenApi, Server,
    info::{InfoBuilder, LicenseBuilder},
    path::PathItem,
    security::{ApiKey, ApiKeyValue, Http, HttpAuthScheme, SecurityRequirement, SecurityScheme},
};
use utoipa_axum::router::{OpenApiRouter, UtoipaMethodRouter};

fn valid_error_envelope(body: &ErrorEnvelope) -> bool {
    !body.code.trim().is_empty()
        && !body.message.trim().is_empty()
        && body.params.as_ref().is_none_or(Value::is_object)
}

/// 扩展不在静态操作目录中。只信任完整的契约错误，不透传提取器或内部错误文本。
pub(crate) async fn normalize_extension_failure(request: Request, next: Next) -> Response {
    let response = next.run(request).await;
    let status = response.status();
    if !status.is_client_error() && !status.is_server_error() {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let mut types = parts.headers.get_all(header::CONTENT_TYPE).iter();
    let json = types
        .next()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
        && types.next().is_none();
    let envelope = if json {
        match to_bytes(body, 1024 * 1024).await {
            Ok(bytes) => serde_json::from_slice::<ErrorEnvelope>(&bytes)
                .ok()
                .filter(valid_error_envelope),
            Err(error) => {
                tracing::warn!(%error, "failed to read extension error");
                None
            }
        }
    } else {
        None
    }
    .unwrap_or_else(|| {
        if status.is_server_error() {
            ErrorEnvelope::internal_error(CommitState::Unknown)
        } else {
            let reason = status.canonical_reason().unwrap_or("Request rejected");
            ErrorEnvelope::new(reason.replace(' ', "_").to_ascii_uppercase(), reason)
        }
    });
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.remove(header::CONTENT_ENCODING);
    parts.headers.remove(header::TRANSFER_ENCODING);
    parts.headers.insert(
        header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );
    Response::from_parts(parts, Json(envelope).into_response().into_body())
}

// HTTP 过滤和 OpenAPI 共享固定错误表，禁止把上游消息或内部上下文拼进响应。
type PublicFailure = (u16, &'static str, &'static str);
const NOTES_FAILURES: &[PublicFailure] = &[
    (503, "UPDATE_CHECK_DISABLED", "Update checks are disabled."),
    (
        503,
        "UPDATE_SOURCE_INVALID",
        "The update source is invalid.",
    ),
    (
        502,
        "UPDATE_SETTINGS_UNAVAILABLE",
        "Update settings are unavailable.",
    ),
    (
        502,
        "UPDATE_STATE_UNAVAILABLE",
        "Update status is unavailable.",
    ),
    (
        502,
        "UPDATE_PROXY_INVALID",
        "The update proxy configuration is invalid.",
    ),
    (
        502,
        "UPDATE_CLIENT_FAILED",
        "The update client could not be initialized.",
    ),
    (
        502,
        "UPDATE_UPSTREAM_FAILED",
        "The update service returned an error.",
    ),
    (502, "UPDATE_REQUEST_FAILED", "The update request failed."),
    (
        502,
        "UPDATE_RESPONSE_TOO_LARGE",
        "The update response is too large.",
    ),
    (
        502,
        "UPDATE_RESPONSE_INVALID",
        "The update response is invalid.",
    ),
    (
        502,
        "UPDATE_URL_INVALID",
        "The release notes URL is invalid.",
    ),
];
pub(crate) const GENERATION_FAILURES: &[PublicFailure] = &[
    (
        500,
        "media_generation_config_invalid",
        "The media generation configuration is invalid.",
    ),
    (
        500,
        "media_generation_unavailable",
        "Media generation is unavailable.",
    ),
];
pub(crate) const UNDERSTANDING_FAILURES: &[PublicFailure] = &[(
    500,
    "MEDIA_UNDERSTANDING_CONFIG_UNAVAILABLE",
    "Media understanding configuration is unavailable.",
)];
pub(crate) const PLATFORM_FAILURES: &[PublicFailure] = &[(
    502,
    "platform_llm_execution_failed",
    "The platform model request failed.",
)];

/// 仅转换静态操作的错误，覆盖授权、提取器拒绝及既有业务错误。成功响应不缓冲。
pub(crate) async fn normalize_failure(request: Request, next: Next) -> Response {
    let read = request
        .extensions()
        .get::<std::sync::Arc<crate::admin_routes::cli::catalog::Catalog>>()
        .zip(request.extensions().get::<axum::extract::MatchedPath>())
        .and_then(|(catalog, path)| catalog.read_only(request.method(), path.as_str()))
        .unwrap_or_else(|| matches!(*request.method(), Method::GET | Method::HEAD));
    let response = next.run(request).await;
    let status = response.status();
    if !status.is_client_error() && !status.is_server_error() {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let envelope = match parts.extensions.remove::<Normalized>() {
        Some(Normalized::Client(original)) if status == original => {
            return Response::from_parts(parts, body);
        }
        Some(Normalized::Server(original, _)) if status == original && !read => {
            return Response::from_parts(parts, body);
        }
        Some(Normalized::Server(_, failure)) if status.is_server_error() => {
            failure.envelope(status, read)
        }
        _ => legacy_failure(status, body, read).await,
    };
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    Response::from_parts(parts, Json(envelope).into_response().into_body())
}

// 只有经过下方白名单处理的内置响应才能跳过读包。扩展和提取器不能声明此标记。
#[derive(Clone)]
enum Normalized {
    Client(StatusCode),
    Server(StatusCode, ServerFailure),
}

pub(crate) fn http_failure(status: StatusCode, message: &str) -> Response {
    reject(status, &format!("HTTP_{}", status.as_u16()), message)
}

pub(crate) fn reject(status: StatusCode, code: &str, message: &str) -> Response {
    reject_with(status, code, message, Value::Null)
}

pub(crate) fn reject_with(
    status: StatusCode,
    code: &str,
    message: &str,
    params: Value,
) -> Response {
    if status.is_server_error() {
        return ServerFailure::new(code).response(status);
    }
    let mut envelope = ErrorEnvelope::new(code, message);
    envelope.params = Some(params);
    let mut response = (status, Json(sanitize(envelope))).into_response();
    response.extensions_mut().insert(Normalized::Client(status));
    response
}

/// 不携带诊断文本。操作目录决定是否只读，不能由处理器根据 HTTP 动词推断。
#[derive(Clone, Default)]
pub(crate) struct ServerFailure {
    code: String,
    source: Option<String>,
    commit_state: Option<CommitState>,
    retryable: Option<bool>,
}

impl ServerFailure {
    pub(crate) fn new(code: &str) -> Self {
        Self {
            code: code.into(),
            ..Default::default()
        }
    }

    pub(crate) fn upstream(source: &'static str, retryable: Option<bool>) -> Response {
        Self {
            source: Some(source.into()),
            retryable,
            commit_state: Some(CommitState::None),
            ..Self::new("upstream_unavailable")
        }
        .response(StatusCode::SERVICE_UNAVAILABLE)
    }

    pub(crate) fn with_state(mut self, state: CommitState) -> Self {
        self.commit_state = Some(state);
        self
    }

    pub(crate) fn response(self, status: StatusCode) -> Response {
        // 未经过操作目录时采用写操作的保守语义。
        let mut response = (status, Json(self.envelope(status, false))).into_response();
        response
            .extensions_mut()
            .insert(Normalized::Server(status, self));
        response
    }

    fn envelope(&self, status: StatusCode, read: bool) -> ErrorEnvelope {
        use CommitState::{Committed, Partial};
        let code = self.code.as_str();
        let auth = status == StatusCode::SERVICE_UNAVAILABLE && code == "auth_unavailable";
        let commit_state = if read || auth {
            CommitState::None
        } else {
            self.commit_state.unwrap_or(CommitState::Unknown)
        };
        let (code, message) = match (status.as_u16(), code, commit_state) {
            (502, "fingerprint_bank_refresh_failed", CommitState::None) => {
                (code, "Fingerprint bank refresh failed.")
            }
            (503, "auth_unavailable", _) => (code, "Authentication service unavailable."),
            (503, "upstream_unavailable", CommitState::None) => (
                code,
                match self.source.as_deref() {
                    Some("web") => "Web service is unavailable.",
                    Some("plugin") => "Plugin repository is unavailable.",
                    Some("model") => "Model repository is unavailable.",
                    _ => "Component release information is unavailable.",
                },
            ),
            (503, "instance_clock_anomaly", _) if read => (code, "Check the system clock."),
            (503, "instance_window_unavailable", _) if read => {
                (code, "Instance request quota unavailable.")
            }
            (500, "stats_query_failed", _) if read => {
                (code, "Usage statistics could not be loaded.")
            }
            (_, "PROJECT_COMMITTED", Committed) => (
                code,
                "Project change committed. Reload the project before making changes.",
            ),
            (_, "BATCH_BIND_REFRESH_FAILED", Committed) => (
                code,
                "Bindings saved, but route refresh failed. Reload before making changes.",
            ),
            (_, "PROVIDER_ALLOWANCE_REFRESH_FAILED", Committed) => (
                code,
                "Provider saved, but allowance refresh failed. Refresh before making changes.",
            ),
            (_, _, Committed) => (
                "OPERATION_COMMITTED",
                "Change committed. Refresh before making another change.",
            ),
            (_, "worker_delete_disconnect_failed", Partial) => (
                code,
                "Worker disconnected but cleanup failed. Refresh before continuing.",
            ),
            (_, "worker_delete_partial", Partial) => (
                code,
                "Worker disconnected, but deletion was not confirmed. Refresh before continuing.",
            ),
            (_, "observation_unavailable", _) if read => (code, "Observations are unavailable."),
            (503, "custom_credential_rule_unavailable", _) => {
                (code, "Custom credential rules are temporarily unavailable.")
            }
            (
                _,
                "credential_rules_unavailable"
                | "credential_disabled_rules_unavailable"
                | "credential_test_failed"
                | "observation_unavailable",
                _,
            ) => (code, "Redaction service unavailable."),
            (502, "CATALOG_SCOPE_REFRESH_FAILED", _) => {
                (code, "Provider Catalog scope refresh failed.")
            }
            (502, "CATALOG_REFRESH_FAILED", _) => (code, "Provider Catalog refresh failed."),
            (
                _,
                "PROVIDER_ALLOWANCE_REFRESH_FAILED"
                | "PROVIDER_ALLOWANCE_LOAD_FAILED"
                | "PROVIDER_ALLOWANCE_GUARDS_SAVE_FAILED"
                | "PROVIDER_ALLOWANCE_RESET_FAILED",
                _,
            ) => (code, "Provider allowance operation failed."),
            (_, "STORAGE_ERROR", _) => (code, "Storage operation failed."),
            (http, _, _) => NOTES_FAILURES
                .iter()
                .chain(GENERATION_FAILURES)
                .chain(UNDERSTANDING_FAILURES)
                .chain(PLATFORM_FAILURES)
                .find(|&&(s, c, _)| s == http && c == code)
                .map(|&(_, c, message)| (c, message))
                .unwrap_or(("INTERNAL_ERROR", "The operation could not be completed.")),
        };
        ErrorEnvelope {
            commit_state,
            retryable: matches!(commit_state, CommitState::None) && self.retryable.unwrap_or(read),
            ..ErrorEnvelope::new(code, message)
        }
    }
}

async fn legacy_failure(status: StatusCode, body: axum::body::Body, read: bool) -> ErrorEnvelope {
    let mut payload = match to_bytes(body, 1024 * 1024).await {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
        Err(error) => {
            tracing::warn!(%error, "failed to read operation error");
            Value::Null
        }
    };
    if status.is_server_error() {
        return ServerFailure {
            code: payload["code"].as_str().unwrap_or_default().into(),
            source: payload["source"].as_str().map(str::to_owned),
            commit_state: serde_json::from_value(payload["commit_state"].clone()).ok(),
            retryable: payload["retryable"].as_bool(),
        }
        .envelope(status, read);
    }
    let default_code = format!("HTTP_{}", status.as_u16());
    let default_message = status.canonical_reason().unwrap_or("Request failed");
    if payload.get("commit_state").is_some() || payload.get("retryable").is_some() {
        return serde_json::from_value(payload)
            .ok()
            .filter(valid_error_envelope)
            .map(sanitize)
            .unwrap_or_else(|| ErrorEnvelope::new(default_code, default_message));
    }
    let error = &payload["error"];
    let code = payload["code"]
        .as_str()
        .or_else(|| error["code"].as_str())
        .unwrap_or(&default_code);
    let message = error
        .as_str()
        .or_else(|| error["message"].as_str())
        .unwrap_or(default_message);
    let mut envelope = ErrorEnvelope::new(code, message);
    envelope.params = payload.get_mut("params").map(Value::take);
    sanitize(envelope)
}

fn sanitize(mut envelope: ErrorEnvelope) -> ErrorEnvelope {
    let mut params = envelope.params.take();
    let allowed: &[&str] = match envelope.code.as_str() {
        "CATALOG_CHANNEL_NOT_FOUND" | "CATALOG_FINGERPRINT_STALE" => &["provider_id", "channel_id"],
        "CATALOG_PROVIDER_NOT_FOUND" => &["provider_id"],
        "CATALOG_MODEL_NOT_FOUND" => &["model_id"],
        "license_acceptance_required" => &[
            "model_source_key",
            "license_id",
            "license_class",
            "license_url",
            "gated",
            "gated_token_configured",
        ],
        "invalid_stats_query" => &["hint", "alignment_ms", "suggested"],
        "invalid_observation_window" => &["hint", "suggested"],
        "component_preflight_failed" => &["passed", "available_disk_bytes"],
        "worker_quota_exceeded" => &["max_online_workers", "current_online_worker"],
        "PROVIDER_NAME_CONFLICT" => &["name"],
        "ROUTE_ID_CONFLICT" => &["route_id"],
        "BATCH_BIND_INVALID_SIZE" => &["min", "max"],

        "ROUTE_BIND_FAILED"
        | "ROUTE_PURPOSE_UNCONFIGURED"
        | "ROUTE_PURPOSE_UNREGISTERED"
        | "ROUTE_PURPOSE_MISMATCH"
        | "ROUTE_NOT_FOUND"
        | "ROUTE_SPACE_MISMATCH"
        | "PROVIDER_MODEL_NOT_FOUND"
        | "PROVIDER_MODEL_CONFLICT"
        | "PROVIDER_MODEL_SOURCE_UNAVAILABLE"
        | "PROVIDER_MODEL_UNAVAILABLE"
        | "PROVIDER_NOT_FOUND"
        | "WORKER_NOT_FOUND"
        | "WORKER_MODEL_NOT_FOUND"
        | "WORKER_MODEL_UNAVAILABLE"
        | "TARGET_GROUP_CONFIG_CONFLICT"
        | "THINKING_MAP_NOT_SUPPORTED" => &[
            "item_index",
            "provider_id",
            "worker_id",
            "worker_engine_id",
            "model_id",
            "route_id",
            "purpose",
            "requested_purpose",
            "action",
        ],
        "THINKING_CONTROL_UNREPRESENTABLE" => &[
            "item_index",
            "provider_id",
            "model_id",
            "level",
            "levels",
            "control",
            "supported_controls",
            "protocol",
        ],
        "custom_credential_rule_invalid" => &["field", "reason"],
        "credential_rule_unknown" | "custom_credential_rule_not_found" => &["rule_id"],
        "API_KEY_NAME_CONFLICT" | "PROJECT_NAME_CONFLICT" => &["name"],
        "STEP_UP_REQUIRED" | "STEP_UP_DENIED" => &["operation_id", "approval_path"],
        "PROJECT_NOT_FOUND" | "PROJECT_DEFAULT_PROTECTED_CONFLICT" => &["project_id"],
        _ => &[],
    };
    if let Some(object) = params.as_mut().and_then(Value::as_object_mut) {
        let mut safe = serde_json::Map::new();
        for key in allowed {
            let Some(value) = object.remove(*key) else {
                continue;
            };
            let valid = match *key {
                "current_online_worker" => {
                    if let Ok(worker) =
                        serde_json::from_value::<stravia_admin::workers::OnlineWorkerRef>(value)
                    {
                        safe.insert((*key).into(), serde_json::json!(worker));
                    }
                    continue;
                }
                "hint" => matches!(
                    value.as_str(),
                    Some(
                        crate::admin_routes::STATS_WINDOW
                            | crate::admin_routes::STATS_BUCKET
                            | crate::admin_routes::LOG_WINDOW
                    )
                ),
                "alignment_ms" => value == stravia_core::db::models::StatsWindow::BASE_BUCKET_MS,
                "suggested" => value.as_object().is_some_and(|fields| {
                    (fields.len() == 2 && value["start_at"].is_i64() && value["end_at"].is_i64())
                        || (fields.len() == 1 && value["bucket"].is_u64())
                }),
                "passed" | "gated" | "gated_token_configured" => value.is_boolean(),
                "available_disk_bytes" | "item_index" | "min" | "max" | "max_online_workers" => {
                    value.is_u64()
                }
                "supported_controls" => {
                    value
                        .as_array()
                        .is_some_and(|kinds| match kinds.as_slice() {
                            [hidden] => hidden == "hidden",
                            [effort, hidden] => effort == "effort" && hidden == "hidden",
                            _ => false,
                        })
                }
                "levels" => value
                    .as_array()
                    .is_some_and(|levels| levels.iter().all(Value::is_string)),
                _ => value.is_string(),
            };
            if valid {
                safe.insert((*key).into(), value);
            }
        }
        if !safe.is_empty() {
            envelope.params = Some(Value::Object(safe));
        }
    }
    let blockers = envelope
        .blockers
        .take()
        .map(Value::Array)
        .or_else(|| params.as_mut()?.as_object_mut()?.remove("blockers"));
    if let Some(value) = blockers
        && let Ok(items) = serde_json::from_value::<Vec<stravia_core::ResourceBlocker>>(value)
    {
        envelope.blockers = Some(
            items
                .into_iter()
                .map(|item| serde_json::json!(item))
                .collect(),
        );
    }
    envelope
}

#[derive(Clone, Default)]
pub struct OperationRegistry {
    router: OpenApiRouter<Gateway>,
    pub operations: Vec<OperationMeta>,
    pub tasks: Vec<TaskSpec>,
}

fn set_identity(doc: &mut OpenApi, title: &str) {
    let license = env!("CARGO_PKG_LICENSE");
    doc.info = InfoBuilder::new()
        .title(title)
        .version(env!("CARGO_PKG_VERSION"))
        .description(Some(format!(
            "{title} HTTP API for self-hosted Stravia instances."
        )))
        .license(Some(
            LicenseBuilder::new()
                .name(license)
                .identifier(Some(license))
                .build(),
        ))
        .build();
    doc.servers = Some(vec![Server::new("/api/v1")]);
}

/// 与 normalize_failure 的公开业务码一致；HTTP 认证和存储失败由所有操作共享。
pub(crate) fn notes_errors() -> Vec<&'static str> {
    let mut codes = vec!["UPDATE_VERSION_INVALID", "UPDATE_NOTES_UNAVAILABLE"];
    codes.extend(NOTES_FAILURES.iter().map(|&(_, code, _)| code));
    codes
}

pub(crate) fn media_errors(
    failures: &[PublicFailure],
    extra: &[&'static str],
) -> Vec<&'static str> {
    let mut codes: Vec<_> = failures.iter().map(|&(_, code, _)| code).collect();
    codes.extend([
        "forbidden",
        "admin_entry_forbidden",
        "unauthorized",
        "origin_mismatch",
        "origin_required",
        "csrf_required",
        "HTTP_415",
        "HTTP_413",
    ]);
    codes.extend_from_slice(extra);
    codes
}

// 保留宿主扩展也可使用的域默认值。具体操作的附加错误由处理器声明。
fn error_codes<'a>(id: &str, non_get: bool, write: bool, domain: &'a [String]) -> Vec<&'a str> {
    let mut codes = vec![
        "admin_entry_forbidden",
        "unauthorized",
        "forbidden",
        "invalid_request",
        "HTTP_400",
        "HTTP_401",
        "HTTP_403",
        "HTTP_404",
        "auth_unavailable",
        "STORAGE_ERROR",
        "INTERNAL_ERROR",
    ];
    if non_get {
        codes.extend([
            "HTTP_409",
            "HTTP_422",
            "HTTP_413",
            "HTTP_415",
            "origin_required",
            "origin_mismatch",
            "csrf_required",
        ]);
    }
    if id.starts_with("stats_") || id.starts_with("system_") {
        codes.extend(["HTTP_422", "admin_entry_forbidden", "unauthorized"]);
        if id.starts_with("stats_") && id != "stats_runtime_resources" {
            codes.extend(["invalid_stats_query", "stats_query_failed"]);
        }
    }
    if write {
        codes.push("OPERATION_COMMITTED");
    }
    if id.starts_with("plugin_") && non_get {
        codes.extend([
            "upstream_unavailable",
            "preview_expired",
            "source_changed",
            "key_changed",
            "source_identity_changed",
            "version_conflict",
            "source_disabled",
            "source_not_configured",
            "not_cataloged",
            "resource_limit",
            "signature_invalid",
            "invalid_request",
            "host_incompatible",
            "artifact_corrupt",
            "incompatible",
            "install_failed",
            "rate_limited",
            "policy_changed",
            "retired_channel_in_use",
        ]);
    }
    if crate::admin_routes::is_system_setting(id) {
        if !non_get {
            codes.extend([
                "HTTP_422",
                "HTTP_409",
                "origin_mismatch",
                "origin_required",
                "csrf_required",
            ]);
        }
        if write || matches!(id, "settings_get" | "updates_get") {
            codes.push("CONFIG_CONFLICT");
        }
        codes.push("invalid_input");
    }
    if id.starts_with("web_") && id != "web_provider_kind_list" {
        codes.push("upstream_unavailable");
    }
    if id.starts_with("project_") {
        codes.push("PROJECT_NOT_FOUND");
        if write {
            codes.push("PROJECT_COMMITTED");
        }
    }
    if id.starts_with("project_redaction_") {
        codes.extend([
            "custom_credential_rule_invalid",
            "custom_credential_rule_not_found",
            "custom_credential_rule_unavailable",
            "credential_rule_unknown",
        ]);
    }
    if id.starts_with("worker_") {
        codes.extend(["worker_not_found", "invalid_input"]);
        if non_get {
            codes.extend([
                "worker_revoked",
                "worker_not_active",
                "worker_offline",
                "worker_in_reconnect_grace",
            ]);
        }
    }
    if matches!(id, "route_create" | "route_update") {
        codes.push("ROUTE_ID_CONFLICT");
    }
    if id.starts_with("route_") {
        codes.push("ROUTE_NOT_FOUND");
    }
    if id.starts_with("provider_fingerprint_") {
        codes.push("provider_not_found");
    } else if id.starts_with("provider_") {
        codes.push("PROVIDER_NOT_FOUND");
    }
    if id.starts_with("provider_allowance_") {
        codes.extend([
            "PROVIDER_ALLOWANCE_UNAVAILABLE",
            "PROVIDER_ALLOWANCE_LOAD_FAILED",
        ]);
    }
    // 保留公开目录中 Web 域错误在通用删除错误之前的顺序。
    let web = id.starts_with("web_");
    if web {
        codes.extend(domain.iter().map(String::as_str));
    }
    if id.ends_with("_delete") && id != "redaction_custom_delete" {
        codes.push(stravia_core::ResourceInUseError::CODE);
    }
    if !web {
        codes.extend(domain.iter().map(String::as_str));
    }
    codes
}

fn admin_security(doc: &mut OpenApi) -> Result<()> {
    let components = doc.components.get_or_insert_default();
    components.add_security_scheme(
        "adminCookie",
        SecurityScheme::ApiKey(ApiKey::Cookie(ApiKeyValue::new(
            crate::http_auth::ACCESS_COOKIE,
        ))),
    );
    components.add_security_scheme(
        "csrf",
        SecurityScheme::ApiKey(ApiKey::Header(ApiKeyValue::with_description(
            crate::http_auth::CSRF_HEADER,
            "Set to 1 for browser writes. The Origin must match the management origin.",
        ))),
    );
    components.add_security_scheme(
        "desktopBearer",
        SecurityScheme::Http(Http::new(HttpAuthScheme::Bearer)),
    );
    components.add_security_scheme(
        "cliOAuth",
        SecurityScheme::Http(Http::new(HttpAuthScheme::Bearer)),
    );
    components.add_security_scheme(
        "stepUpApproval",
        SecurityScheme::ApiKey(ApiKey::Header(ApiKeyValue::new(
            crate::admin_routes::cli::step_up::HEADER,
        ))),
    );
    for (path, item) in &mut doc.paths.paths {
        for (write, op) in [
            (false, &mut item.get),
            (true, &mut item.post),
            (true, &mut item.put),
            (true, &mut item.patch),
            (true, &mut item.delete),
            (true, &mut item.head),
            (true, &mut item.options),
            (true, &mut item.trace),
        ] {
            if let Some(op) = op {
                if path.starts_with("/cli/v2/") && op.security.is_some() {
                    continue;
                }
                if !path.starts_with("/cli/v2/") {
                    let extensions = op.extensions.get_or_insert_default();
                    if !extensions.contains_key("x-stravia-error-codes") {
                        // 浏览器 POST 始终校验 CSRF，错误状态则与目录及执行时的权限语义一致。
                        let read_only = extensions
                            .get("x-stravia-permissions")
                            .and_then(Value::as_array)
                            .is_some_and(|permissions| {
                                !permissions.is_empty()
                                    && permissions.iter().all(|p| p["action"] == "read")
                            });
                        let id = op.operation_id.as_deref().unwrap_or_default();
                        // 内部声明仅用于装配；不信任类型错误的扩展，也不改变公开字段。
                        let domain = extensions
                            .remove("x-stravia-domain-errors")
                            .map(serde_json::from_value::<Vec<String>>)
                            .transpose()?
                            .unwrap_or_default();
                        let codes =
                            serde_json::json!(error_codes(id, write, write && !read_only, &domain));
                        extensions.insert("x-stravia-error-codes".into(), codes);
                    }
                }
                let mut browser = SecurityRequirement::new("adminCookie", Vec::<String>::new());
                if write {
                    browser = browser.add("csrf", Vec::<String>::new());
                }
                let mut security = vec![
                    browser,
                    SecurityRequirement::new("desktopBearer", Vec::<String>::new()),
                ];
                let guard = op
                    .extensions
                    .as_ref()
                    .and_then(|e| e.get("x-stravia-guard"))
                    .and_then(serde_json::Value::as_str);
                let oauth = SecurityRequirement::new("cliOAuth", Vec::<String>::new());
                match guard {
                    Some("direct" | "confirm") => security.push(oauth),
                    Some("step_up_approval")
                        if op.operation_id.as_deref()
                            == Some(stravia_api_contract::API_KEY_REVEAL.operation_id) =>
                    {
                        security.push(oauth.add("stepUpApproval", Vec::<String>::new()))
                    }
                    _ => {}
                }
                op.security = Some(security);
            }
        }
    }
    Ok(())
}

fn methods(item: &PathItem) -> [bool; 8] {
    [
        item.get.is_some(),
        item.post.is_some(),
        item.put.is_some(),
        item.patch.is_some(),
        item.delete.is_some(),
        item.head.is_some(),
        item.options.is_some(),
        item.trace.is_some(),
    ]
}

fn check_paths(left: &OpenApi, right: &utoipa::openapi::path::Paths) -> Result<()> {
    let mut paths = matchit::Router::new();
    for path in left.paths.paths.keys() {
        paths.insert(path, ())?;
    }
    for (path, item) in &right.paths {
        ensure!(
            path.starts_with('/') && !path.split('/').any(|part| part.starts_with([':', '*'])),
            "invalid operation route: {path}"
        );
        if let Some(previous) = left.paths.paths.get(path) {
            for ((a, b), method) in methods(previous).into_iter().zip(methods(item)).zip([
                "GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS", "TRACE",
            ]) {
                ensure!(!(a && b), "duplicate operation route: {method} {path}");
            }
        } else {
            paths
                .insert(path, ())
                .map_err(|err| anyhow::anyhow!("conflicting operation route {path}: {err}"))?;
        }
    }
    Ok(())
}

/// 业务域与控制面都必须先验证再合并；OpenApi::merge 本身不拒绝同名覆盖。
fn check_merge(left: &OpenApi, right: &OpenApi) -> Result<()> {
    check_paths(left, &right.paths)?;
    if let (Some(a), Some(b)) = (&left.components, &right.components) {
        for (name, schema) in &b.schemas {
            ensure!(
                a.schemas
                    .get(name)
                    .is_none_or(|existing| existing == schema),
                "conflicting OpenAPI schema: {name}"
            );
        }
    }
    let mut ids = std::collections::HashSet::new();
    for item in left.paths.paths.values().chain(right.paths.paths.values()) {
        for operation in [
            &item.get,
            &item.post,
            &item.put,
            &item.patch,
            &item.delete,
            &item.head,
            &item.options,
            &item.trace,
        ]
        .into_iter()
        .flatten()
        {
            if let Some(id) = operation.operation_id.as_deref() {
                ensure!(ids.insert(id), "duplicate operation_id: {id}");
            }
        }
    }
    Ok(())
}

impl OperationRegistry {
    /// 每次只接受同一路径的 `utoipa_axum::routes!` 原始结果。方法路由由该宏构造，
    /// 不接受独立的 Axum Router；调用者不得拆改元组内的方法与文档映射。
    pub fn routes(mut self, routes: UtoipaMethodRouter<Gateway>) -> Result<Self> {
        let (schemas, paths, _) = &routes;
        ensure!(
            paths.paths.len() == 1
                && paths
                    .paths
                    .values()
                    .all(|item| methods(item).contains(&true)),
            "expected one documented operation path"
        );
        let doc = self.router.get_openapi();
        check_paths(doc, paths)?;
        let mut seen = std::collections::HashMap::new();
        for (name, schema) in schemas {
            let existing = seen
                .insert(name, schema)
                .or_else(|| doc.components.as_ref()?.schemas.get(name));
            ensure!(
                existing.is_none_or(|previous| previous == schema),
                "conflicting OpenAPI schema: {name}"
            );
        }
        self.router = self.router.routes(routes);
        Ok(self)
    }

    fn with_core(self) -> Result<Self> {
        let mut paths = matchit::Router::new();
        // 同一路径可在固定表中分次挂载不同方法，扩展不得复用这些路径。
        let mut fixed = std::collections::HashSet::new();
        for path in crate::admin_routes::fixed_paths() {
            if fixed.insert(path) {
                paths.insert(path, ())?;
            }
        }
        for path in self.router.get_openapi().paths.paths.keys() {
            ensure!(
                !matches!(path.split('/').nth(1), Some("cli" | "auth")),
                "reserved operation namespace: {path}"
            );
            paths
                .insert(path, ())
                .map_err(|err| anyhow::anyhow!("conflicting core route {path}: {err}"))?;
        }
        crate::admin_routes::operations().merge(self)
    }

    pub fn merge(mut self, other: Self) -> Result<Self> {
        let left = self.router.get_openapi();
        let right = other.router.get_openapi();
        check_merge(left, right)?;
        self.router = self.router.merge(other.router);
        self.operations.extend(other.operations);
        self.tasks.extend(other.tasks);
        Ok(self)
    }

    /// 在宿主装配阶段拒绝冲突，不把未校验的扩展传给 Axum。
    pub fn register(self) -> Result<RegisteredOperations> {
        self.with_core()?.into_registered()
    }

    pub(crate) fn into_registered(self) -> Result<RegisteredOperations> {
        let operations = self.operations.clone();
        let tasks = self
            .tasks
            .iter()
            .filter_map(TaskSpec::executable)
            .copied()
            .collect();
        let (router, doc) = self.build()?;
        let admin_openapi_json = bytes::Bytes::from(serde_json::to_vec(&doc)?);
        let catalog = crate::admin_routes::cli::catalog::Catalog::new(doc, operations, tasks)?;
        Ok(RegisteredOperations(
            router,
            std::sync::Arc::new(catalog),
            std::sync::Arc::new(admin_openapi_json),
        ))
    }

    pub(crate) fn build(self) -> Result<(Router<Gateway>, OpenApi)> {
        let (router, mut doc) = self.router.split_for_parts();
        if doc
            .paths
            .paths
            .contains_key("/media-generation/eligible-routes")
        {
            let parameters = crate::admin_routes::MediaParameters::openapi();
            check_merge(&doc, &parameters)?;
            doc.merge(parameters);
        }
        crate::admin_routes::complete_provider_schemas(&mut doc)?;
        if doc.paths.paths.contains_key("/settings/{key}")
            && let Some(components) = &mut doc.components
        {
            use utoipa::openapi::{
                RefOr,
                schema::{AdditionalProperties, Schema},
            };
            // utoipa 对枚举的内联对象不会继承 deny_unknown_fields。
            fn close(schema: &mut RefOr<Schema>) {
                match schema {
                    RefOr::T(Schema::OneOf(variants)) => {
                        for variant in &mut variants.items {
                            close(variant)
                        }
                    }
                    RefOr::T(Schema::Object(object)) => {
                        if !object.properties.is_empty() {
                            object.additional_properties =
                                Some(Box::new(AdditionalProperties::FreeForm(false)));
                        }
                        for child in object.properties.values_mut() {
                            close(child)
                        }
                    }
                    _ => {}
                }
            }
            for (name, schema) in &mut components.schemas {
                if name.starts_with("SettingValue_")
                    || matches!(
                        name.as_str(),
                        "LoadedExtension" | "SettingSnapshot" | "SettingChange"
                    )
                {
                    close(schema)
                }
            }
        }
        if let Some(utoipa::openapi::RefOr::T(utoipa::openapi::schema::Schema::OneOf(schedule))) =
            doc.components
                .as_mut()
                .and_then(|c| c.schemas.get_mut("ResetSchedule"))
        {
            for variant in &mut schedule.items {
                if let utoipa::openapi::RefOr::T(utoipa::openapi::schema::Schema::Object(obj)) =
                    variant
                {
                    obj.additional_properties = Some(Box::new(
                        utoipa::openapi::schema::AdditionalProperties::FreeForm(false),
                    ));
                }
            }
        }
        for (path, names) in [
            ("/web-search/config", &["WebSearchBinding"][..]),
            (
                "/observations/platform-errors/{id}",
                &["DecisionCheckpoint"][..],
            ),
            (
                "/workers/{worker_id}",
                &[
                    "OutboundProxyPolicy",
                    "ComponentInstallSource",
                    "FileChecksum",
                ][..],
            ),
            (
                "/reversible-redaction/custom-rules",
                &[
                    "RedactionSpec",
                    "CredentialDiscoveryHitDetail",
                    "RedactionData_CredentialDiscoveryHitDetail",
                ][..],
            ),
        ] {
            if !doc.paths.paths.contains_key(path) {
                continue;
            }
            use utoipa::openapi::{
                RefOr,
                schema::{AdditionalProperties, Schema},
            };
            for &name in names {
                let schema = doc
                    .components
                    .as_mut()
                    .and_then(|components| components.schemas.get_mut(name));
                let schema = match schema {
                    Some(RefOr::T(Schema::Object(wrapper)))
                        if name == "RedactionData_CredentialDiscoveryHitDetail" =>
                    {
                        wrapper.properties.get_mut("data")
                    }
                    other => other,
                };
                let Some(RefOr::T(Schema::OneOf(variants))) = schema else {
                    anyhow::bail!("expected {name} variants")
                };
                for variant in &mut variants.items {
                    let RefOr::T(Schema::Object(object)) = variant else {
                        anyhow::bail!("expected {name} object")
                    };
                    object.additional_properties =
                        Some(Box::new(AdditionalProperties::FreeForm(false)));
                }
            }
        }
        // Option<Json<T>> 允许省略正文，但显式 JSON null 不会通过 T 的反序列化。
        for (path, item) in &mut doc.paths.paths {
            if let Some(params) = item.get.as_mut().and_then(|op| op.parameters.as_mut()) {
                for param in params {
                    if let utoipa::openapi::RefOr::T(param) = param
                        && let Some(description) =
                            crate::admin_routes::time_parameter(path, &param.name)
                    {
                        param
                            .description
                            .get_or_insert_with(|| description.to_owned());
                    }
                }
            }
            if let Some(op) = &mut item.post
                && matches!(
                    op.operation_id.as_deref(),
                    Some(
                        "worker_drain"
                            | "worker_enrollment_issue"
                            | "worker_component_install"
                            | "worker_component_preflight"
                            | "worker_storage_gc"
                    )
                )
                && let Some(utoipa::openapi::RefOr::T(body)) = &mut op.request_body
            {
                body.required = None;
            }
        }
        set_identity(&mut doc, "Stravia Admin");
        StraviaExtensionModifier {
            operations: &self.operations,
            tasks: &self.tasks,
        }
        .apply(&mut doc)?;
        // 控制面不是业务命令，不能反向进入管理目录。
        use utoipa::OpenApi as _;
        let control = crate::admin_routes::cli::step_up::ControlApi::openapi();
        check_merge(&doc, &control)?;
        doc.merge(control);
        admin_security(&mut doc)?;
        Ok((router, doc))
    }
}

#[derive(Clone)]
pub struct RegisteredOperations(
    pub(crate) Router<Gateway>,
    pub(crate) std::sync::Arc<crate::admin_routes::cli::catalog::Catalog>,
    pub(crate) std::sync::Arc<bytes::Bytes>,
);

/// 尚未迁入静态契约的用户和公开操作不从管理文档推导，避免跨授权面发布。
pub fn documents(extra: Option<OperationRegistry>) -> Result<[(&'static str, OpenApi); 3]> {
    let registry = match extra {
        Some(extra) => extra.with_core()?,
        None => crate::admin_routes::operations(),
    };
    let (_, admin) = registry.build()?;
    let empty = |title: &str| {
        let mut doc = OpenApi::default();
        set_identity(&mut doc, title);
        doc
    };
    Ok([
        ("admin", admin),
        ("user", empty("Stravia User")),
        ("public", {
            let mut doc = crate::admin_routes::public_document();
            set_identity(&mut doc, "Stravia Public");
            doc
        }),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use utoipa::openapi::schema::{Object, Type};

    #[tokio::test]
    async fn typed_failures_apply_the_same_public_policy_as_raw_responses() -> Result<()> {
        use axum::{body::Body, http::Request, middleware, routing::get};
        use tower::ServiceExt;
        let app = Router::new()
            .route(
                "/invalid",
                get(|| async {
                    reject_with(
                        StatusCode::CONFLICT,
                        "PROJECT_NAME_CONFLICT",
                        "duplicate",
                        serde_json::json!({"name":"project", "diagnostic":"private"}),
                    )
                }),
            )
            .route(
                "/unavailable",
                get(|| async {
                    ServerFailure::new("stats_query_failed")
                        .response(StatusCode::INTERNAL_SERVER_ERROR)
                }),
            )
            .layer(middleware::from_fn(normalize_failure));
        for (path, status, code, retryable) in [
            ("/invalid", 409, "PROJECT_NAME_CONFLICT", false),
            ("/unavailable", 500, "stats_query_failed", true),
        ] {
            let response = app
                .clone()
                .oneshot(Request::get(path).body(Body::empty())?)
                .await?;
            assert_eq!(response.status().as_u16(), status);
            let envelope: ErrorEnvelope =
                serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
            assert_eq!(envelope.code, code);
            assert_eq!(envelope.retryable, retryable);
            assert!(matches!(envelope.commit_state, CommitState::None));
            if status == 409 {
                assert_eq!(envelope.params, Some(serde_json::json!({"name":"project"})));
            }
        }
        Ok(())
    }

    #[test]
    fn route_conflict_only_exposes_the_public_id() {
        for id in ["route_create", "route_update"] {
            assert!(error_codes(id, true, true, &[]).contains(&"ROUTE_ID_CONFLICT"));
        }
        let mut envelope = ErrorEnvelope::new("ROUTE_ID_CONFLICT", "Conflict");
        envelope.params = Some(serde_json::json!({"route_id":"public-model", "internal":"hidden"}));
        assert_eq!(
            sanitize(envelope).params,
            Some(serde_json::json!({"route_id":"public-model"}))
        );
    }

    #[test]
    fn window_hints_reject_raw_messages_and_nested_fields() {
        let mut error = ErrorEnvelope::new("invalid_stats_query", "Invalid window");
        error.params = Some(
            serde_json::json!({"hint":"untrusted", "alignment_ms":"wrong type", "suggested":{"start_at":900000,"end_at":1800000,"other":"untrusted"}}),
        );
        assert!(sanitize(error).params.is_none());
    }

    #[test]
    fn diagnostic_error_codes_do_not_cross_domains() -> Result<()> {
        for id in ["performance_host", "observation_host"] {
            assert_eq!(
                error_codes(id, false, false, &[]),
                error_codes("host", false, false, &[])
            );
        }
        let [(_, admin), ..] = documents(None)?;
        let doc = serde_json::to_value(admin)?;
        for (path, method) in [
            ("/performance/export", "get"),
            ("/performance/recording", "put"),
            ("/observations/debug", "get"),
        ] {
            let op = &doc["paths"][path][method];
            assert!(op.get("x-stravia-domain-errors").is_none());
            let codes = op["x-stravia-error-codes"].as_array().unwrap();
            assert!(codes.iter().any(|code| code == "forbidden"));
            assert!(!codes.iter().any(|code| matches!(
                code.as_str(),
                Some(
                    "bundle_unavailable"
                        | "platform_error_not_found"
                        | "invalid_observation_ids"
                        | "upstream_unavailable"
                )
            )));
        }
        Ok(())
    }

    #[tokio::test]
    async fn statistics_read_errors_never_expose_diagnostics_or_report_commits() -> Result<()> {
        for id in ["stats_overview", "system_status"] {
            let codes = error_codes(id, false, false, &[]);
            assert!(codes.contains(&"admin_entry_forbidden") && codes.contains(&"unauthorized"));
        }
        use axum::{body::Body, middleware, routing::get};
        use tower::ServiceExt;
        for (status, code) in [
            (422, "HTTP_422"),
            (503, "instance_clock_anomaly"),
            (503, "instance_window_unavailable"),
            (500, "stats_query_failed"),
        ] {
            let route = Router::new()
                .route(
                    "/",
                    get(move || async move {
                        let payload = if status == 422 {
                            Value::Null
                        } else {
                            serde_json::json!({"code":code,"error":"private"})
                        };
                        (
                            axum::http::StatusCode::from_u16(status).unwrap(),
                            Json(payload),
                        )
                    }),
                )
                .layer(middleware::from_fn(normalize_failure));
            let response = route
                .oneshot(Request::get("/").body(Body::empty())?)
                .await?;
            let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
            assert_eq!(body["code"], code);
            assert_eq!(body["commit_state"], "none");
            assert!(!body.to_string().contains("private"));
        }
        Ok(())
    }

    #[test]
    fn media_contract_separates_public_tickets_and_billable_tasks() -> Result<()> {
        let [(_, admin), (_, _), (_, public)] = documents(None)?;
        let admin = serde_json::to_value(admin)?;
        let public = serde_json::to_value(public)?;
        assert_eq!(
            admin["paths"]["/media-understanding/{kind}"]["put"]["x-stravia-permissions"],
            serde_json::json!([{"resource":"media_understanding","action":"write"},{"resource":"media_understanding","action":"read"}])
        );
        for (path, item) in public["paths"].as_object().unwrap() {
            assert!(admin["paths"].get(path).is_none());
            if path.starts_with("/connect-clients/") {
                for op in item.as_object().unwrap().values() {
                    assert!(op.get("security").is_none());
                    assert!(op["responses"]["200"]["content"]["text/plain"].is_object());
                }
            }
        }
        for (path, write) in [
            ("platform-llm/conversation-title", true),
            ("platform-llm/provider-config-group", true),
            ("connect-clients/preview", false),
            ("connect-clients/omp-options", false),
            ("connect-clients/prompts", true),
        ] {
            let op = &admin["paths"][format!("/{path}")]["post"];
            assert_eq!(
                op["x-stravia-permissions"][0]["action"],
                if write { "write" } else { "read" }
            );
            assert_eq!(
                op["x-stravia-guard"],
                if write { "confirm" } else { "direct" }
            );
            assert_eq!(
                op["x-stravia-error-codes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|code| code == "OPERATION_COMMITTED"),
                write
            );
            assert!(op["security"][0]["csrf"].is_array());
            assert!(op["security"][2]["cliOAuth"].is_array());
        }
        Ok(())
    }
    #[test]
    fn web_contract_matches_read_and_write_projections() -> Result<()> {
        let doc = serde_json::to_value(&documents(None)?[0].1)?;
        let schemas = &doc["components"]["schemas"];
        assert_eq!(
            schemas["WebSearchBinding"]["oneOf"][0]["additionalProperties"],
            false
        );
        assert_eq!(
            schemas["WebProviderCreate"]["properties"]["api_key"]["writeOnly"],
            true
        );
        assert!(
            schemas["WebProviderView"]["properties"]
                .get("api_key")
                .is_none()
        );
        for (path, item) in doc["paths"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(p, _)| p.starts_with("/web-"))
        {
            for (method, op) in item.as_object().unwrap() {
                let codes = op["x-stravia-error-codes"].as_array().unwrap();
                assert_eq!(
                    codes.iter().any(|c| c == "upstream_unavailable"),
                    path != "/web-provider-kinds"
                );
                assert_eq!(codes.iter().any(|c| c == "HTTP_422"), method != "get");
            }
        }
        Ok(())
    }

    #[test]
    fn redaction_permissions_errors_and_variants_match_execution() -> Result<()> {
        let doc = serde_json::to_value(&documents(None)?[0].1)?;
        let test = &doc["paths"]["/reversible-redaction/test"]["post"];
        assert_eq!(test["x-stravia-permissions"][0]["action"], "read");
        assert!(test["security"][0].get("csrf").is_some());
        let errors = test["x-stravia-error-codes"].as_array().unwrap();
        for code in [
            "HTTP_422",
            "credential_test_failed",
            "origin_required",
            "origin_mismatch",
            "csrf_required",
        ] {
            assert!(errors.iter().any(|e| e == code));
        }
        assert!(!errors.iter().any(|e| e == "OPERATION_COMMITTED"));
        assert_eq!(
            doc["paths"]["/reversible-redaction/custom-rules/{id}"]["delete"]["x-stravia-permissions"]
                [0]["action"],
            "delete"
        );
        let delete = &doc["paths"]["/reversible-redaction/custom-rules/{id}"]["delete"]["x-stravia-error-codes"];
        assert!(
            !delete
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == stravia_core::ResourceInUseError::CODE)
        );
        let response = &doc["paths"]["/reversible-redaction/discoveries/{id}/hits/{index}"]["get"]
            ["responses"]["200"]["content"]["application/json"]["schema"];
        let wrapper = doc
            .pointer(
                response["$ref"]
                    .as_str()
                    .unwrap()
                    .strip_prefix('#')
                    .unwrap(),
            )
            .unwrap();
        let variants = wrapper["properties"]["data"]["oneOf"].as_array().unwrap();
        assert_eq!(variants.len(), 2);
        assert!(
            variants
                .iter()
                .all(|variant| variant["additionalProperties"] == false)
        );
        for name in ["RedactionSpec", "CredentialDiscoveryHitDetail"] {
            for variant in doc["components"]["schemas"][name]["oneOf"]
                .as_array()
                .unwrap()
            {
                assert_eq!(variant["additionalProperties"], false);
            }
        }
        Ok(())
    }
    #[test]
    fn worker_model_requests_and_read_errors_match_execution() -> Result<()> {
        let doc = serde_json::to_value(&documents(None)?[0].1)?;
        for (schema, field) in [
            ("ProbeLocalModelsApiRequest", "engine_id"),
            ("ImportLocalModelsApiRequest", "source_paths"),
            ("HubResolveApiRequest", "engine_id"),
            ("ModelCardApiRequest", "engine_id"),
            ("EnqueueModelDownloadRequest", "files"),
        ] {
            assert!(
                doc["components"]["schemas"][schema]["required"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|item| item == field),
                "{schema}.{field}"
            );
        }
        for suffix in [
            "models/probe-local",
            "models/hub-resolve",
            "models/card",
            "models/{engine_id}/{model_id}/check-update",
            "components/{component_id}/preflight",
        ] {
            let op = &doc["paths"][format!("/workers/{{worker_id}}/{suffix}")]["post"];
            let errors = op["x-stravia-error-codes"].as_array().unwrap();
            assert!(errors.iter().any(|e| e == "HTTP_422"));
            assert_eq!(errors.iter().filter(|e| *e == "worker_offline").count(), 1);
            assert!(!errors.iter().any(|e| e == "OPERATION_COMMITTED"));
            assert!(op["security"][0].get("csrf").is_some());
        }
        Ok(())
    }

    #[test]
    fn provider_model_output_limits_are_discoverable_from_cli_schemas() -> Result<()> {
        let doc = serde_json::to_value(&documents(None)?[0].1)?;
        let schemas = &doc["components"]["schemas"];
        for (name, field) in [
            ("ProviderModelSummary", "specification"),
            ("ProviderModelDetail", "metadata"),
            ("CreateProviderModelRequest", "metadata"),
        ] {
            assert_eq!(
                schemas[name]["properties"][field]["$ref"],
                "#/components/schemas/ProviderModelSpecification"
            );
        }
        assert!(schemas["ProviderModelLimit"]["properties"]["output"].is_object());
        assert_eq!(
            schemas["UpdateProviderModelRequest"]["properties"]["changes"]["$ref"],
            "#/components/schemas/ProviderModelChanges"
        );
        assert!(schemas["ProviderModelChanges"]["properties"]["limit.output"].is_object());
        for key in ["schema_version", "operations", "features", "modalities"] {
            assert!(
                schemas["ProviderModelSpecification"]["properties"][key].is_object(),
                "{key}"
            );
        }
        for key in ["operations", "modalities.input", "modalities.output"] {
            assert!(
                schemas["ProviderModelChanges"]["properties"][key].is_object(),
                "{key}"
            );
        }
        assert_eq!(
            schemas["ProviderModelOperation"]["enum"],
            serde_json::json!([
                "infer",
                "image_generation",
                "web_search",
                "audio_speech",
                "audio_transcription"
            ])
        );
        Ok(())
    }

    #[test]
    fn provider_body_is_optional_but_not_nullable_and_variants_are_closed() -> Result<()> {
        let doc = serde_json::to_value(&documents(None)?[0].1)?;
        let body = &doc["paths"]["/providers/{provider_id}/test"]["post"]["requestBody"];
        assert_ne!(body["required"], true);
        assert_eq!(
            body["content"]["application/json"]["schema"],
            serde_json::json!({"$ref":"#/components/schemas/CheckInput"})
        );
        for name in [
            "OutboundProxyPolicy",
            "ConnectionSource",
            "ConnectionCredential",
            "CompletionValue",
        ] {
            for variant in doc["components"]["schemas"][name]["oneOf"]
                .as_array()
                .unwrap()
            {
                assert_eq!(variant["additionalProperties"], false);
            }
        }
        Ok(())
    }

    #[test]
    fn provider_resume_body_is_optional_without_provider_test() -> Result<()> {
        use utoipa::openapi::{RefOr, Required};
        let mut doc = documents(None)?[0].1.clone();
        doc.paths.paths.remove("/providers/{provider_id}/test");
        let path = "/providers/{provider_id}/account-hold/resume";
        let Some(RefOr::T(body)) = doc
            .paths
            .paths
            .get_mut(path)
            .and_then(|item| item.post.as_mut())
            .and_then(|op| op.request_body.as_mut())
        else {
            anyhow::bail!("missing resume request");
        };
        body.required = Some(Required::True);
        crate::admin_routes::complete_provider_schemas(&mut doc)?;

        assert_ne!(
            serde_json::to_value(doc)?["paths"][path]["post"]["requestBody"]["required"],
            true
        );
        Ok(())
    }

    #[tokio::test]
    async fn rule_unavailability_preserves_safe_code_and_write_uncertainty() -> Result<()> {
        use tower::ServiceExt;
        let app=Router::new().route("/rules",axum::routing::any(||async {
            (axum::http::StatusCode::SERVICE_UNAVAILABLE,Json(serde_json::json!({"code":"custom_credential_rule_unavailable","error":"private diagnostic","params":{"debug":"private"}})))
        })).layer(axum::middleware::from_fn(normalize_failure));
        for (method, state, retry) in [
            (Method::GET, "none", true),
            (Method::POST, "unknown", false),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri("/rules")
                        .body(axum::body::Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), 503);
            let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
            assert_eq!(
                body.get("code").and_then(Value::as_str),
                Some("custom_credential_rule_unavailable")
            );
            assert_eq!(
                body.get("commit_state").and_then(Value::as_str),
                Some(state)
            );
            assert_eq!(body.get("retryable").and_then(Value::as_bool), Some(retry));
            assert!(!body.to_string().contains("private"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn domain_failures_preserve_only_documented_codes_and_safe_messages() -> Result<()> {
        use axum::http::StatusCode;
        use tower::ServiceExt;
        let catalog = crate::admin_routes::operations().into_registered()?.1;
        let [(_, admin), _, _] = documents(None)?;
        let doc = serde_json::to_value(admin)?;
        for (path, status, code) in [
            ("updates/notes", 503, "UPDATE_CHECK_DISABLED"),
            ("updates/notes", 503, "UPDATE_SOURCE_INVALID"),
            ("updates/notes", 502, "UPDATE_SETTINGS_UNAVAILABLE"),
            ("updates/notes", 502, "UPDATE_STATE_UNAVAILABLE"),
            ("updates/notes", 502, "UPDATE_PROXY_INVALID"),
            ("updates/notes", 502, "UPDATE_CLIENT_FAILED"),
            ("updates/notes", 502, "UPDATE_RESPONSE_TOO_LARGE"),
            ("updates/notes", 502, "UPDATE_REQUEST_FAILED"),
            ("updates/notes", 502, "UPDATE_RESPONSE_INVALID"),
            ("updates/notes", 502, "UPDATE_UPSTREAM_FAILED"),
            ("updates/notes", 502, "UPDATE_URL_INVALID"),
            ("updates/notes", 502, "UPDATE_UNKNOWN"),
            (
                "platform-llm/conversation-title",
                502,
                "platform_llm_execution_failed",
            ),
            (
                "media-generation/config",
                500,
                "media_generation_unavailable",
            ),
            (
                "media-generation/config",
                500,
                "media_generation_config_invalid",
            ),
            (
                "media-understanding",
                500,
                "MEDIA_UNDERSTANDING_CONFIG_UNAVAILABLE",
            ),
            ("web-providers", 503, "upstream_unavailable"),
        ] {
            let uri = format!("/api/v1/{path}");
            let method = if path.starts_with("platform-") {
                Method::POST
            } else {
                Method::GET
            };
            let operation = &doc["paths"][format!("/{path}")][method.as_str().to_ascii_lowercase()];
            let advertised = operation["x-stravia-error-codes"].as_array().unwrap();
            assert_eq!(
                advertised.iter().any(|v| v == code),
                code != "UPDATE_UNKNOWN",
                "{path}: {code}"
            );
            let status = StatusCode::from_u16(status)?;
            let app = Router::new()
                .route(
                    &uri,
                    axum::routing::any(move || async move {
                        let payload = serde_json::json!({
                            "code":code, "source":"web", "error":"private",
                            "message":"private", "params":{"trace":"private"}
                        });
                        (status, Json(payload))
                    }),
                )
                .layer(axum::middleware::from_fn(normalize_failure))
                .layer(axum::Extension(catalog.clone()));
            let response = app
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .body(axum::body::Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), status);
            let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
            assert!(!body.to_string().contains("private"));
            if code == "UPDATE_UNKNOWN" {
                assert_eq!(body["code"], "INTERNAL_ERROR");
                assert_eq!(body["message"], "The operation could not be completed.");
            } else {
                assert_eq!(body["code"], code);
                assert!(
                    body["message"]
                        .as_str()
                        .is_some_and(|message| !message.is_empty())
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn unexpected_server_errors_never_expose_internal_diagnostics() -> Result<()> {
        use tower::ServiceExt;
        let app = Router::new().route("/read", axum::routing::get(|| async {
            (axum::http::StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"error":"private diagnostic", "params":{"path":"private path"}})))
        })).layer(axum::middleware::from_fn(normalize_failure));
        let response = app
            .oneshot(Request::get("/read").body(axum::body::Body::empty())?)
            .await?;
        let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
        assert_eq!(body["code"], "INTERNAL_ERROR");
        assert_eq!(body["commit_state"], "none");
        assert_eq!(body["retryable"], true);
        assert!(!body.to_string().contains("private"));
        Ok(())
    }

    #[tokio::test]
    async fn post_failure_tracks_operation_permissions_not_verb() -> Result<()> {
        use tower::ServiceExt;
        let catalog = crate::admin_routes::operations().into_registered()?.1;
        let mut app = Router::new();
        let cases = [
            ("model/prepare", "none"),
            ("account-hold/links", "none"),
            ("account-hold/resume", "unknown"),
        ];
        for (suffix, _) in cases {
            app = app.route(
                &format!("/api/v1/providers/{{provider_id}}/{suffix}"),
                axum::routing::post(|| async { axum::http::StatusCode::INTERNAL_SERVER_ERROR }),
            );
        }
        let app = app
            .layer(axum::middleware::from_fn(normalize_failure))
            .layer(axum::Extension(catalog));
        for (suffix, expected) in cases {
            let response = app
                .clone()
                .oneshot(
                    Request::post(format!("/api/v1/providers/id/{suffix}"))
                        .body(axum::body::Body::empty())?,
                )
                .await?;
            let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
            assert_eq!(body["commit_state"], expected, "{suffix}");
            assert_eq!(body["retryable"], expected == "none");
        }
        Ok(())
    }

    #[tokio::test]
    async fn web_preflight_unavailable_is_safe_and_not_committed() -> Result<()> {
        use tower::ServiceExt;
        let app=Router::new().route("/web",axum::routing::post(||async{(axum::http::StatusCode::SERVICE_UNAVAILABLE,Json(serde_json::json!({"code":"upstream_unavailable","source":"web","message":"private","commit_state":"none"})))})).layer(axum::middleware::from_fn(normalize_failure));
        let response = app
            .oneshot(Request::post("/web").body(axum::body::Body::empty())?)
            .await?;
        let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
        assert_eq!(body["message"], "Web service is unavailable.");
        assert_eq!(body["commit_state"], "none");
        Ok(())
    }
    #[tokio::test]
    async fn upstream_diagnostics_cannot_downgrade_a_dispatched_write() -> Result<()> {
        use tower::ServiceExt;
        for state in ["committed", "partial", "unknown"] {
            let app=Router::new().route("/install",axum::routing::post(move ||async move {
                (axum::http::StatusCode::SERVICE_UNAVAILABLE,Json(serde_json::json!({"code":"upstream_unavailable","message":"private","commit_state":state})))
            })).layer(axum::middleware::from_fn(normalize_failure));
            let response = app
                .oneshot(Request::post("/install").body(axum::body::Body::empty())?)
                .await?;
            let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
            assert_eq!(body["commit_state"], state);
            assert_eq!(body["retryable"], false);
            assert!(!body.to_string().contains("private"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn non_object_write_failures_have_unknown_commit_state() -> Result<()> {
        use tower::ServiceExt;
        let app = Router::new()
            .route(
                "/write",
                axum::routing::post(|body: Json<Value>| async {
                    (axum::http::StatusCode::INTERNAL_SERVER_ERROR, body)
                }),
            )
            .layer(axum::middleware::from_fn(normalize_failure));
        for payload in [r#"["private"]"#, r#""private""#, "123"] {
            let response = app
                .clone()
                .oneshot(
                    Request::post("/write")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(axum::body::Body::from(payload))?,
                )
                .await?;
            assert_eq!(response.status(), 500);
            let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
            assert_eq!(
                body,
                serde_json::json!({"code":"INTERNAL_ERROR", "message":"The operation could not be completed.", "commit_state":"unknown", "retryable":false})
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn authentication_and_explicit_failure_semantics_survive_normalization() -> Result<()> {
        use axum::http::StatusCode;
        use tower::ServiceExt;
        let app = Router::new()
            .route("/auth", axum::routing::post(|| async {crate::http_auth::auth_error(StatusCode::SERVICE_UNAVAILABLE, "auth_unavailable")}))
            .route("/failure", axum::routing::any(|| async {(StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"code":"STORAGE_ERROR","message":"private", "commit_state":"none", "retryable":false})))}))
            .layer(axum::middleware::from_fn(normalize_failure));
        for (method, path, code, status) in [
            (Method::POST, "/auth", "auth_unavailable", 503),
            (Method::POST, "/failure", "STORAGE_ERROR", 500),
            (Method::GET, "/failure", "STORAGE_ERROR", 500),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .body(axum::body::Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), status);
            let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
            assert_eq!(body["code"], code);
            assert_eq!(body["commit_state"], "none");
            assert_eq!(body["retryable"], false);
            assert!(!body.to_string().contains("private"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn client_failures_are_rebuilt_and_entry_denials_are_not_cached() -> Result<()> {
        use tower::ServiceExt;
        let app = Router::new()
            .route(
                "/api/v1/test",
                axum::routing::post(|body: Json<Value>| async {
                    (axum::http::StatusCode::CONFLICT, body)
                }),
            )
            .layer(axum::middleware::from_fn(normalize_failure));
        let protected = crate::AdminEntryPolicy::new(&["https://allowed.example".into()], &[])?
            .protect(app.clone());
        let denied = protected
            .oneshot(Request::post("/api/v1/test").body(axum::body::Body::empty())?)
            .await?;
        assert_eq!(denied.status(), 403);
        assert_eq!(denied.headers()[header::CACHE_CONTROL], "no-store");
        for controls in [
            serde_json::json!(["hidden"]),
            serde_json::json!(["effort", "hidden"]),
            serde_json::json!(["hidden", {"debug":"private"}]),
            serde_json::json!(["private"]),
        ] {
            let input = serde_json::json!({"code":"THINKING_CONTROL_UNREPRESENTABLE","error":"Invalid","params":{"supported_controls":controls,"debug":"private"}});
            let response = app
                .clone()
                .oneshot(
                    Request::post("/api/v1/test")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(axum::body::Body::from(input.to_string()))?,
                )
                .await?;
            let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
            if controls.to_string().contains("private") {
                assert!(body.get("params").is_none());
            } else {
                assert_eq!(
                    body["params"],
                    serde_json::json!({"supported_controls":controls})
                );
            }
        }
        for (payload, code) in [
            (
                serde_json::json!({"code":"custom_credential_rule_invalid","error":"Invalid","params":{"field":"spec","reason":"required","debug":"private"}}),
                "custom_credential_rule_invalid",
            ),
            (
                serde_json::json!({"code":"unknown","error":"Invalid","params":{"field":"private"}}),
                "unknown",
            ),
            (
                serde_json::json!({"code":"conflict","message":"Invalid", "commit_state":"none", "retryable":false,"diagnostic":"private", "blockers":[{"kind":"key","id":"k","label":"Assigned","debug":"private"}]}),
                "conflict",
            ),
            (
                serde_json::json!({"code":"resource_in_use","message":"Assigned","commit_state":"none","retryable":false,"params":{"debug":"private","blockers":[{"kind":"key","id":"k","label":"Assigned","debug":"private"}]}}),
                "resource_in_use",
            ),
            (
                serde_json::json!({"commit_state":"none", "message":"private"}),
                "HTTP_409",
            ),
            (
                serde_json::json!({"code":"invalid", "message":"private", "commit_state":"bad", "retryable":false}),
                "HTTP_409",
            ),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::post("/api/v1/test")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(axum::body::Body::from(payload.to_string()))?,
                )
                .await?;
            let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
            assert_eq!(body["code"], code);
            assert_eq!(body["retryable"], false);
            assert_eq!(body["commit_state"], "none");
            assert!(!body.to_string().contains("private"));
            if code == "custom_credential_rule_invalid" {
                assert_eq!(
                    body.get("params"),
                    Some(&serde_json::json!({"field":"spec","reason":"required"}))
                );
            } else {
                assert!(body.get("params").is_none());
            }
            if matches!(code, "conflict" | "resource_in_use") {
                assert_eq!(
                    body["blockers"],
                    serde_json::json!([{"kind":"key","id":"k","label":"Assigned"}])
                );
            }
        }
        Ok(())
    }

    fn route(path: &str) -> UtoipaMethodRouter<Gateway> {
        use utoipa::openapi::path::{HttpMethod, OperationBuilder, Paths};
        let mut paths = Paths::new();
        paths.paths.insert(
            path.into(),
            PathItem::new(
                HttpMethod::Get,
                OperationBuilder::new().operation_id(Some("extra")).build(),
            ),
        );
        (Vec::new(), paths, axum::routing::get(|| async { "ok" }))
    }

    #[test]
    fn control_api_rejects_duplicate_ids_and_schema_or_path_conflicts() -> Result<()> {
        use stravia_api_contract::{API_KEY_REVEAL, Guard};
        for (path, id, schema, expected) in [
            (
                "/extra",
                "cli_management_catalog",
                false,
                "duplicate operation_id: cli_management_catalog",
            ),
            ("/extra", "extra", true, "schema: ApprovalPrompt"),
            (
                "/cli/v2/approvals/{other}",
                "extra",
                false,
                "conflicting operation route",
            ),
        ] {
            let mut extra = route(path);
            extra
                .1
                .paths
                .get_mut(path)
                .unwrap()
                .get
                .as_mut()
                .unwrap()
                .operation_id = Some(id.into());
            if schema {
                extra.0.push((
                    "ApprovalPrompt".into(),
                    Object::with_type(Type::Integer).into(),
                ));
            }
            let mut registry = OperationRegistry::default().routes(extra)?;
            registry.operations.push(OperationMeta {
                operation_id: id,
                command: &["extra"],
                guard: Guard::Direct,
                secret_output: false,
                ..API_KEY_REVEAL
            });
            let error = registry.build().err().unwrap().to_string();
            assert!(error.contains(expected), "{error}");
        }
        Ok(())
    }

    #[test]
    fn control_responses_are_typed() -> Result<()> {
        let doc = serde_json::to_value(&documents(None)?[0].1)?;
        for (path, method, schema) in [
            ("/cli/v2/approvals", "post", "ApprovalIssued"),
            ("/cli/v2/approvals/{id}", "get", "ApprovalPrompt"),
            ("/cli/v2/approvals/{id}/status", "get", "ApprovalState"),
            ("/cli/v2/approvals/pending", "get", "PendingApproval"),
            ("/cli/v2/catalog", "get", "ManagementCatalog"),
        ] {
            assert_eq!(
                doc["paths"][path][method]["responses"]["200"]["content"]["application/json"]["schema"]
                    ["$ref"],
                format!("#/components/schemas/{schema}")
            );
            assert!(doc["components"]["schemas"][schema]["properties"].is_object());
        }
        assert_eq!(
            doc["components"]["schemas"]["ApprovalStatus"]["enum"],
            serde_json::json!(["pending", "approved", "denied", "consumed"])
        );
        Ok(())
    }

    #[test]
    fn extensions_reject_matchit_and_fixed_route_conflicts() -> Result<()> {
        for (first, second) in [
            ("/user_{name}", "/user_{bar}"),
            ("/files/{*path}", "/files/{*rest}"),
        ] {
            let left = OperationRegistry::default().routes(route(first))?;
            let right = OperationRegistry::default().routes(route(second))?;
            assert!(
                left.clone()
                    .merge(right)
                    .err()
                    .unwrap()
                    .to_string()
                    .contains(second)
            );
            assert!(
                left.routes(route(second))
                    .err()
                    .unwrap()
                    .to_string()
                    .contains(second)
            );
        }
        for path in [
            "/status",
            "/capabilities",
            "/catalog/providers/{vendor}/logo",
            "/auth/login",
            "/cli/commands",
            "/account/preferences",
            "/vendor-plugins",
        ] {
            let extra = OperationRegistry::default().routes(route(path))?;
            assert!(
                extra
                    .clone()
                    .register()
                    .err()
                    .unwrap()
                    .to_string()
                    .contains(path)
            );
            assert!(
                documents(Some(extra))
                    .err()
                    .unwrap()
                    .to_string()
                    .contains(path)
            );
        }
        Ok(())
    }

    #[test]
    fn extension_rejects_undocumented_paths_and_schema_overwrites() -> Result<()> {
        let mut undocumented = route("/missing");
        undocumented.1.paths.clear();
        assert!(OperationRegistry::default().routes(undocumented).is_err());
        let schema = |kind| ("Shared".to_string(), Object::with_type(kind).into());
        let mut first = route("/first");
        first.0.push(schema(Type::String));
        let registry = OperationRegistry::default().routes(first)?;
        let mut other = route("/second");
        other.0.push(schema(Type::Integer));
        assert!(
            registry
                .routes(other.clone())
                .err()
                .unwrap()
                .to_string()
                .contains("schema: Shared")
        );
        other.0.push(schema(Type::String));
        assert!(
            OperationRegistry::default()
                .routes(other)
                .err()
                .unwrap()
                .to_string()
                .contains("schema: Shared")
        );
        Ok(())
    }

    #[test]
    fn conflicting_schema_or_route_is_rejected_before_axum_merge() {
        let registry = |kind| {
            let mut domain = OperationRegistry::default();
            domain
                .router
                .get_openapi_mut()
                .components
                .get_or_insert_default()
                .schemas
                .insert("Shared".into(), Object::with_type(kind).into());
            domain
        };
        assert!(registry(Type::String).merge(registry(Type::String)).is_ok());
        let conflict = registry(Type::String)
            .merge(registry(Type::Integer))
            .err()
            .unwrap();
        assert!(conflict.to_string().contains("schema: Shared"));
        let duplicate = crate::admin_routes::operations().register().err().unwrap();
        assert!(duplicate.to_string().contains("duplicate operation route"));
    }
}
