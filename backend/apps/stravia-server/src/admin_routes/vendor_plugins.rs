use super::plugin_output;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use futures::stream;
use std::{convert::Infallible, sync::Arc};
use stravia_admin::GatewayAdminExt;
use stravia_admin::identity::AdminPrincipal;
use stravia_core::Gateway;
use stravia_core::plugin::ConfirmPluginUpdate;
use stravia_core::plugin::marketplace::{MarketError, PreviewInstallRequest};

const MAX_COMPONENT_BYTES: usize = 64 * 1024 * 1024;

mod schema;
use crate::operations::OperationRegistry;
use schema::{
    InstallEvent, MarketplaceView, PluginData, PluginPreview, PluginSourceSummary, PluginSummary,
    SourcePreview,
};
use stravia_api_contract::{
    Action, ErrorEnvelope, ExecutableTask, Guard, Idempotency, OperationMeta, Permission, TaskSpec,
};

macro_rules! register {
    ($registry:ident, $handler:ident, $id:literal, [$($cmd:literal),+], $resource:literal, $action:ident, $guard:ident) => {{
        let mut route = utoipa_axum::routes!($handler);
        if $id == "plugin_import" {
            route.2 = route.2.layer(DefaultBodyLimit::max(MAX_COMPONENT_BYTES));
        }
        route.2 = route.2.layer(middleware::from_fn(no_store));
        $registry = $registry.routes(route).expect($id);
        $registry.operations.push(OperationMeta {
            operation_id: $id,
            command: &["plugin", $($cmd),+],
            permissions: &[Permission {resource: $resource, action: Action::$action}],
            guard: Guard::$guard,
            secret_output: false,
            idempotency: Idempotency::None,
            timeout_hint_secs: None, response_mode: None,
            dry_run: false,
            sources: &[],
        });
    }};
}

pub(super) fn operations() -> OperationRegistry {
    let mut registry = OperationRegistry::default();
    register!(
        registry,
        list_sources,
        "plugin_source_list",
        ["source", "list"],
        "plugin_source",
        Read,
        Direct
    );
    register!(
        registry,
        preview_source,
        "plugin_source_preview",
        ["source", "preview"],
        "plugin_source",
        Read,
        Direct
    );
    register!(
        registry,
        confirm_source,
        "plugin_source_confirm",
        ["source", "confirm"],
        "plugin_source",
        Write,
        Confirm
    );
    register!(
        registry,
        patch_source,
        "plugin_source_update",
        ["source", "update"],
        "plugin_source",
        Write,
        Confirm
    );
    register!(
        registry,
        delete_source,
        "plugin_source_delete",
        ["source", "delete"],
        "plugin_source",
        Delete,
        Confirm
    );
    register!(
        registry,
        trust_preview,
        "plugin_source_trust_preview",
        ["source", "trust-preview"],
        "plugin_source",
        Read,
        Direct
    );
    register!(
        registry,
        trust_confirm,
        "plugin_source_trust_confirm",
        ["source", "trust-confirm"],
        "plugin_source",
        Write,
        Confirm
    );
    register!(
        registry,
        marketplace_view,
        "plugin_marketplace_get",
        ["marketplace", "get"],
        "plugin_marketplace",
        Read,
        Direct
    );
    register!(
        registry,
        refresh_marketplace,
        "plugin_marketplace_refresh",
        ["marketplace", "refresh"],
        "plugin_marketplace",
        Write,
        Confirm
    );
    register!(
        registry,
        preview_install,
        "plugin_marketplace_preview_install",
        ["marketplace", "preview-install"],
        "plugin_marketplace",
        Read,
        Direct
    );
    register!(
        registry,
        list_vendor_plugins,
        "plugin_list",
        ["list"],
        "vendor_plugin",
        Read,
        Direct
    );
    register!(
        registry,
        import_vendor_plugin,
        "plugin_import",
        ["import"],
        "vendor_plugin",
        Read,
        Direct
    );
    register!(
        registry,
        confirm_vendor_plugin,
        "plugin_confirm",
        ["confirm"],
        "vendor_plugin",
        Write,
        Confirm
    );
    register!(
        registry,
        uninstall_vendor_plugin,
        "plugin_uninstall",
        ["uninstall"],
        "vendor_plugin",
        Delete,
        Confirm
    );
    register!(
        registry,
        restore_vendor_plugin,
        "plugin_restore",
        ["restore"],
        "vendor_plugin",
        Read,
        Direct
    );
    registry.tasks.push(TaskSpec::Executable(ExecutableTask {
        command: &["plugin", "manage-source"],
        operations: &[
            "plugin_source_list",
            "plugin_source_preview",
            "plugin_source_confirm",
            "plugin_source_update",
            "plugin_source_delete",
            "plugin_source_trust_preview",
            "plugin_source_trust_confirm",
        ],
    }));
    registry.tasks.push(TaskSpec::Executable(ExecutableTask {
        command: &["plugin", "manage-marketplace"],
        operations: &[
            "plugin_marketplace_get",
            "plugin_marketplace_refresh",
            "plugin_marketplace_preview_install",
        ],
    }));
    registry.tasks.push(TaskSpec::Executable(ExecutableTask {
        command: &["plugin", "manage-installation"],
        operations: &[
            "plugin_list",
            "plugin_import",
            "plugin_confirm",
            "plugin_uninstall",
            "plugin_restore",
        ],
    }));

    registry
}

#[derive(serde::Serialize, utoipa::ToSchema)]
struct PluginDeleted {
    data: (),
}

#[derive(serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct SourcePreviewInput {
    url: String,
    fingerprint: Option<String>,
}
#[derive(serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct PreviewIdInput {
    preview_id: String,
}
#[derive(serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct SourcePatchInput {
    enabled: Option<bool>,
    include_prerelease: Option<bool>,
    auto_update: Option<bool>,
}
#[derive(serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as=PluginRefreshInput)]
struct RefreshInput {
    source_id: Option<String>,
}

fn market_result<T: serde::Serialize>(result: Result<T, MarketError>) -> Response {
    match result {
        Ok(data) => plugin_json(data),
        Err(error) => market_error(error),
    }
}
fn market_error(error: MarketError) -> Response {
    let status = match error.code.as_str() {
        "committed" => return write_failure(stravia_api_contract::CommitState::Committed),
        "unknown" => return write_failure(stravia_api_contract::CommitState::Unknown),
        "preview_expired" => StatusCode::GONE,
        "rate_limited" => StatusCode::TOO_MANY_REQUESTS,
        "source_changed"
        | "source_identity_changed"
        | "key_changed"
        | "version_conflict"
        | "policy_changed"
        | "retired_channel_in_use" => StatusCode::CONFLICT,
        "network" | "artifact_unavailable" => {
            return crate::operations::ServerFailure::upstream("plugin", Some(true));
        }
        "resource_limit" => StatusCode::PAYLOAD_TOO_LARGE,
        _ => StatusCode::BAD_REQUEST,
    };
    crate::operations::reject(status, public_code(&error), "Plugin operation failed.")
}
fn public_code(error: &MarketError) -> &str {
    match error.code.as_str() {
        "network" | "artifact_unavailable" => "upstream_unavailable",
        code if plugin_output::PUBLIC_CODES.contains(&code) => code,
        _ => "install_failed",
    }
}
fn public_error(error: &MarketError) -> serde_json::Value {
    serde_json::json!({"code":public_code(error),"message":"Plugin operation failed."})
}
fn write_failure(state: stravia_api_contract::CommitState) -> Response {
    crate::operations::ServerFailure::new("INTERNAL_ERROR")
        .with_state(state)
        .response(StatusCode::INTERNAL_SERVER_ERROR)
}
fn write_error(error: anyhow::Error) -> Response {
    use stravia_core::plugin::{PluginStorageError, manager::PluginCommitted};
    if error.is::<PluginCommitted>() {
        return write_failure(stravia_api_contract::CommitState::Committed);
    }
    let trust = stravia_core::plugin::marketplace::confirm_error(&error);
    let changed = matches!(
        error.downcast_ref::<PluginStorageError>(),
        Some(PluginStorageError::Changed | PluginStorageError::StaleOperation)
    ) || error
        .downcast_ref::<stravia_core::plugin::manager::PluginRejected>()
        .is_some_and(|rejection| rejection.conflict);
    if error.is::<stravia_core::plugin::manager::PluginCancellationStarted>() {
        if changed || trust.is_some() {
            return (
                StatusCode::CONFLICT,
                Json(ErrorEnvelope {
                    code: trust.map_or_else(|| "HTTP_409".into(), |e| e.code),
                    message: "Plugin changed after cancellation started. Reload before retrying."
                        .into(),
                    field: None,
                    params: None,
                    blockers: None,
                    commit_state: stravia_api_contract::CommitState::Unknown,
                    retryable: false,
                }),
            )
                .into_response();
        }
        return write_failure(stravia_api_contract::CommitState::Unknown);
    }
    if let Some(error) = trust {
        return market_error(error);
    }
    if changed {
        return error_response(
            StatusCode::CONFLICT,
            "Plugin changed. Review the current installation.",
        );
    }
    if let Some(error) = error.downcast_ref::<MarketError>() {
        return market_error(error.clone());
    }
    if let Some(rejection) = error.downcast_ref::<stravia_core::plugin::manager::PluginRejected>() {
        return error_response(
            if rejection.conflict {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_REQUEST
            },
            rejection.to_string(),
        );
    }
    write_failure(stravia_api_contract::CommitState::Unknown)
}
#[utoipa::path(get,path="/plugin-sources",operation_id="plugin_source_list",
    extensions(("x-stravia-domain-errors" = json!(["upstream_unavailable"]))),
    summary="Source list (plugin source)",
responses((status=200,description="Source list (plugin source)",body=PluginData<Vec<PluginSourceSummary>>),
(status=409,description="Plugin or source changed; review again",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Operation failed",body=ErrorEnvelope)))]
async fn list_sources(State(gw): State<Gateway>) -> Response {
    market_result(gw.marketplace.list_sources().await)
}
#[utoipa::path(post,path="/plugin-sources/preview",operation_id="plugin_source_preview",summary="Source preview (plugin source)",
request_body=SourcePreviewInput,
responses((status=200,description="Source preview (plugin source)",body=PluginData<SourcePreview>),
(status=409,description="Plugin or source changed; review again",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Operation failed",body=ErrorEnvelope)))]
async fn preview_source(
    State(gw): State<Gateway>,
    Extension(session): Extension<AdminPrincipal>,
    Json(input): Json<SourcePreviewInput>,
) -> Response {
    market_result(
        gw.marketplace
            .source_preview(
                &session.session_id,
                &input.url,
                input.fingerprint.as_deref(),
            )
            .await,
    )
}
#[utoipa::path(post,path="/plugin-sources",operation_id="plugin_source_confirm",summary="Source confirm (plugin source)",
request_body=PreviewIdInput,
responses((status=200,description="Source confirm (plugin source)",body=PluginData<PluginSourceSummary>),
(status=409,description="Plugin or source changed; review again",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Operation failed",body=ErrorEnvelope)))]
async fn confirm_source(
    State(gw): State<Gateway>,
    Extension(session): Extension<AdminPrincipal>,
    Json(input): Json<PreviewIdInput>,
) -> Response {
    let result = gw
        .marketplace
        .source_confirm(&session.session_id, &input.preview_id)
        .await;
    if let Ok(source) = &result
        && source.enabled
    {
        gw.marketplace.spawn_source_refresh(&gw, source.id.clone());
    }
    market_result(result)
}
#[utoipa::path(patch,path="/plugin-sources/{source_id}",operation_id="plugin_source_update",summary="Source update (plugin source)",
params(("source_id"=String,Path)),
request_body=SourcePatchInput,
responses((status=200,description="Source update (plugin source)",body=PluginData<PluginSourceSummary>),
(status=409,description="Plugin or source changed; review again",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Operation failed",body=ErrorEnvelope)))]
async fn patch_source(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<SourcePatchInput>,
) -> Response {
    let result = gw
        .marketplace
        .patch_source(
            &gw,
            &id,
            input.enabled,
            input.include_prerelease,
            input.auto_update,
        )
        .await;
    market_result(result)
}
#[utoipa::path(delete,path="/plugin-sources/{source_id}",operation_id="plugin_source_delete",summary="Source delete (plugin source)",
params(("source_id"=String,Path)),
responses((status=200,description="Source delete (plugin source)",body=PluginDeleted),
(status=409,description="Plugin or source changed; review again",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Operation failed",body=ErrorEnvelope)))]
async fn delete_source(State(gw): State<Gateway>, Path(id): Path<String>) -> Response {
    match gw.marketplace.delete_source(&id).await {
        Ok(()) => Json(PluginDeleted { data: () }).into_response(),
        Err(error) => market_error(error),
    }
}
#[utoipa::path(post,path="/plugin-sources/{source_id}/trust-preview",operation_id="plugin_source_trust_preview",summary="Source trust-preview (plugin source)",
params(("source_id"=String,Path)),
responses((status=200,description="Source trust-preview (plugin source)",body=PluginData<SourcePreview>),
(status=409,description="Plugin or source changed; review again",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Operation failed",body=ErrorEnvelope)))]
async fn trust_preview(
    State(gw): State<Gateway>,
    Extension(session): Extension<AdminPrincipal>,
    Path(id): Path<String>,
) -> Response {
    market_result(gw.marketplace.trust_preview(&session.session_id, &id).await)
}
#[utoipa::path(post,path="/plugin-sources/{source_id}/trust-confirm",operation_id="plugin_source_trust_confirm",summary="Source trust-confirm (plugin source)",
params(("source_id"=String,Path)),
request_body=PreviewIdInput,
responses((status=200,description="Source trust-confirm (plugin source)",body=PluginData<PluginSourceSummary>),
(status=409,description="Plugin or source changed; review again",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Operation failed",body=ErrorEnvelope)))]
async fn trust_confirm(
    State(gw): State<Gateway>,
    Extension(session): Extension<AdminPrincipal>,
    Path(id): Path<String>,
    Json(input): Json<PreviewIdInput>,
) -> Response {
    market_result(
        gw.marketplace
            .trust_confirm(&session.session_id, &id, &input.preview_id)
            .await,
    )
}
#[utoipa::path(get,path="/plugin-marketplace",operation_id="plugin_marketplace_get",
    extensions(("x-stravia-domain-errors" = json!(["upstream_unavailable"]))),
    summary="Marketplace get (plugin marketplace)",
responses((status=200,description="Marketplace get (plugin marketplace)",body=PluginData<MarketplaceView>),
(status=409,description="Plugin or source changed; review again",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Operation failed",body=ErrorEnvelope)))]
async fn marketplace_view(State(gw): State<Gateway>) -> Response {
    market_result(gw.marketplace.view(&gw).await)
}
#[utoipa::path(post,path="/plugin-marketplace/refresh",operation_id="plugin_marketplace_refresh",summary="Refresh catalogs and evaluate automatic updates",
request_body=RefreshInput,
responses((status=200,description="Refresh catalogs and evaluate automatic updates",body=PluginData<MarketplaceView>),
(status=409,description="Plugin or source changed; review again",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Operation failed",body=ErrorEnvelope)))]
async fn refresh_marketplace(
    State(gw): State<Gateway>,
    Json(input): Json<RefreshInput>,
) -> Response {
    market_result(
        gw.marketplace
            .refresh(&gw, input.source_id.as_deref())
            .await,
    )
}
#[utoipa::path(post,path="/plugin-marketplace/preview-install",operation_id="plugin_marketplace_preview_install",summary="Preview a marketplace installation without installing it",
description="Verification records observed artifact digests and blocks signing key changes. This read-only preview does not install a plugin or approve a new signing key.",
request_body=schema::PreviewInstallRequest,
responses((status=200,description="Marketplace preview-install (plugin marketplace)",content((PluginData<PluginPreview>="application/json"),(InstallEvent="text/event-stream"))),
(status=409,description="Plugin or source changed; review again",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Operation failed",body=ErrorEnvelope)))]
async fn preview_install(
    State(gw): State<Gateway>,
    Extension(session): Extension<AdminPrincipal>,
    headers: HeaderMap,
    Json(input): Json<PreviewInstallRequest>,
) -> Response {
    let wants_stream = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .any(|v| v.trim().split(';').next() == Some("text/event-stream"))
        });
    if !wants_stream {
        return market_result(
            gw.marketplace
                .preview_install(&gw, &session.session_id, input, None)
                .await,
        );
    }
    let (tx, rx) = tokio::sync::mpsc::channel(32);
    let progress = Arc::new(move |progress| {
        let _ = tx.try_send(progress);
    });
    let future = Box::pin(async move {
        gw.marketplace
            .preview_install(&gw, &session.session_id, input, Some(progress))
            .await
    });
    // The preparation future belongs to the response stream, so dropping the stream cancels it.
    let events = stream::unfold((Some(future), rx), |(future, mut rx)| async move {
        let mut future = future?;
        tokio::select! {
            result = &mut future => {
                let (name, data) = match result {
                    Ok(preview) => ("preview", public_data(preview)),
                    Err(error) => ("error", public_error(&error)),
                };
                Some((Ok::<_, Infallible>(Event::default().event(name).json_data(data).expect("JSON value")), (None, rx)))
            }
            Some(progress) = rx.recv() => {
                Some((Ok(Event::default().event("progress").json_data(progress).expect("progress")), (Some(future), rx)))
            }
        }
    });
    Sse::new(events).into_response()
}

#[utoipa::path(get,path="/vendor-plugins",operation_id="plugin_list",summary="List (vendor plugin)",
responses((status=200,description="List (vendor plugin)",body=PluginData<Vec<PluginSummary>>),
(status=409,description="Plugin or source changed; review again",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Operation failed",body=ErrorEnvelope)))]
async fn list_vendor_plugins(State(gateway): State<Gateway>) -> Response {
    match gateway.admin().list_vendor_plugins().await {
        Ok(plugins) => plugin_json(plugins),
        Err(error) => plugin_error(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

#[utoipa::path(post,path="/vendor-plugins/import",operation_id="plugin_import",
    extensions(("x-stravia-domain-errors" = json!(["HTTP_415", "HTTP_413", "VENDOR_PLUGIN_INCOMPATIBLE_ABI", "VENDOR_PLUGIN_REQUIRES_NEWER_HOST"]))),
    summary="Preview a Wasm plugin from a .wasm or .wasm.zst file",
request_body(content((inline(super::BinaryBody)="application/wasm"),(inline(super::BinaryBody)="application/zstd"))),
responses((status=200,description="Preview a Wasm plugin from a .wasm or .wasm.zst file",body=PluginData<PluginPreview>),
(status=409,description="Plugin or source changed; review again",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Operation failed",body=ErrorEnvelope)))]
async fn import_vendor_plugin(
    State(gateway): State<Gateway>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    let compressed = match content_type {
        Some(value) if value.eq_ignore_ascii_case("application/wasm") => false,
        Some(value) if value.eq_ignore_ascii_case("application/zstd") => true,
        _ => {
            return error_response(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Content-Type must be application/wasm or application/zstd",
            );
        }
    };
    let body = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    if body.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "plugin component body must not be empty",
        );
    }

    let zstd_magic = body.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]);
    if compressed != zstd_magic {
        return error_response(
            StatusCode::BAD_REQUEST,
            "Content-Type does not match component format",
        );
    }
    match gateway
        .admin()
        .preview_vendor_plugin_import(body.to_vec(), compressed)
        .await
    {
        Ok(preview) => plugin_json(preview),
        Err(error) => plugin_error(StatusCode::BAD_REQUEST, error),
    }
}

#[utoipa::path(post,path="/vendor-plugins/confirm",operation_id="plugin_confirm",summary="Install the reviewed plugin and apply explicitly authorized data resets",
request_body=schema::ConfirmPluginUpdate,
responses((status=200,description="Install the reviewed plugin and apply explicitly authorized data resets",body=PluginData<PluginSummary>),
(status=409,description="Plugin or source changed; review again",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Operation failed",body=ErrorEnvelope)))]
async fn confirm_vendor_plugin(
    State(gateway): State<Gateway>,
    Extension(session): Extension<AdminPrincipal>,
    Json(input): Json<ConfirmPluginUpdate>,
) -> Response {
    if let Err(error) = gateway
        .marketplace
        .authorize_install_preview(&session.session_id, &input.preview_id)
    {
        return market_error(error);
    }
    match gateway.admin().confirm_vendor_plugin(input).await {
        Ok(plugin) => plugin_json(plugin),
        Err(error) => write_error(error),
    }
}

#[utoipa::path(delete,path="/vendor-plugins/{vendor_id}",operation_id="plugin_uninstall",summary="Uninstall a plugin and cancel running operations",
params(("vendor_id"=String,Path)),
responses((status=200,description="Uninstall a plugin and cancel running operations",body=PluginDeleted),
(status=409,description="Plugin or source changed; review again",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Operation failed",body=ErrorEnvelope)))]
async fn uninstall_vendor_plugin(
    State(gateway): State<Gateway>,
    Path(vendor_id): Path<String>,
) -> Response {
    match gateway.admin().uninstall_vendor_plugin(&vendor_id).await {
        Ok(()) => Json(PluginDeleted { data: () }).into_response(),
        Err(error) => write_error(error),
    }
}

#[utoipa::path(post,path="/vendor-plugins/{vendor_id}/restore",operation_id="plugin_restore",summary="Preview restoring the bundled vendor plugin",
params(("vendor_id"=String,Path)),
responses((status=200,description="Preview restoring the bundled vendor plugin",body=PluginData<PluginPreview>),
(status=409,description="Plugin or source changed; review again",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Operation failed",body=ErrorEnvelope)))]
async fn restore_vendor_plugin(
    State(gateway): State<Gateway>,
    Path(vendor_id): Path<String>,
) -> Response {
    match gateway
        .admin()
        .preview_builtin_vendor_plugin(&vendor_id)
        .await
    {
        Ok(preview) => plugin_json(preview),
        Err(error) => plugin_error(StatusCode::BAD_REQUEST, error),
    }
}

fn plugin_json<T>(value: T) -> Response
where
    T: serde::Serialize,
{
    Json(PluginData {
        data: public_data(value),
    })
    .into_response()
}
fn public_data(value: impl serde::Serialize) -> serde_json::Value {
    let mut value = serde_json::json!(value);
    plugin_output::scrub(&mut value, stravia_worker_contract::redact_url);
    value
}

fn plugin_error(status: StatusCode, error: anyhow::Error) -> Response {
    if let Some(code @ ("VENDOR_PLUGIN_INCOMPATIBLE_ABI" | "VENDOR_PLUGIN_REQUIRES_NEWER_HOST")) =
        error
            .downcast_ref::<stravia_admin::AdminError>()
            .and_then(|e| e.code)
    {
        return crate::operations::reject(status, code, "Incompatible vendor plugin.");
    }
    error_response(status, "Plugin operation failed.")
}

fn error_response(status: StatusCode, message: impl Into<String>) -> Response {
    crate::operations::http_failure(status, &message.into())
}

async fn no_store(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    if response.status().is_client_error() || response.status().is_server_error() {
        let is_json = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("application/json"));
        if !is_json {
            let status = response.status();
            let message = status.canonical_reason().unwrap_or("Request failed");
            response = (
                status,
                Json(serde_json::json!({
                    "error": { "code": format!("HTTP_{}", status.as_u16()), "message": message }
                })),
            )
                .into_response();
        }
    }
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    #[test]
    fn plugin_output_masks_diagnostics_and_keeps_ordinary_identifiers() {
        let data = public_data(
            json!({"vendor_id":"vendor-42","name":"Model release notes","url":"https://test:private@example.invalid/path?token=private","error":{"code":"network","message":"private"},"description":"Bearer private"}),
        );
        assert_eq!(data["vendor_id"], "vendor-42");
        assert_eq!(data["name"], "Model release notes");
        assert!(!data.to_string().contains("private"));
        assert!(
            !public_error(&MarketError::new("private", "private"))
                .to_string()
                .contains("private")
        );
    }

    #[tokio::test]
    async fn plugin_cas_conflict_preserves_cancellation_state() -> anyhow::Result<()> {
        for (cancelled, state) in [(false, "none"), (true, "unknown")] {
            let app = axum::Router::new()
                .route(
                    "/plugin",
                    axum::routing::delete(move || async move {
                        let error =
                            anyhow::Error::from(stravia_core::plugin::PluginStorageError::Changed);
                        write_error(if cancelled {
                            error.context(stravia_core::plugin::manager::PluginCancellationStarted)
                        } else {
                            error
                        })
                    }),
                )
                .layer(middleware::from_fn(crate::operations::normalize_failure));
            let response = app
                .oneshot(Request::delete("/plugin").body(axum::body::Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let data: Value =
                serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 4096).await?)?;
            assert_eq!(data["commit_state"], state);
            assert_eq!(data["retryable"], false);
        }
        Ok(())
    }

    #[tokio::test]
    async fn plugin_errors_keep_safe_state_and_real_http_code() -> anyhow::Result<()> {
        let catalog = crate::admin_routes::operations().into_registered()?.1;
        for (code, status, state, public) in [
            ("network", 503, "none", "upstream_unavailable"),
            ("source_changed", 409, "none", "source_changed"),
            ("unknown", 500, "unknown", "INTERNAL_ERROR"),
            ("committed", 500, "committed", "OPERATION_COMMITTED"),
        ] {
            let app = axum::Router::new()
                .route(
                    "/api/v1/plugin-sources",
                    axum::routing::post(move || async move {
                        market_error(MarketError::new(code, "private"))
                    }),
                )
                .layer(middleware::from_fn(crate::operations::normalize_failure))
                .layer(Extension(catalog.clone()));
            let response = app
                .oneshot(Request::post("/api/v1/plugin-sources").body(axum::body::Body::empty())?)
                .await?;
            assert_eq!(response.status().as_u16(), status);
            let data: Value =
                serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 4096).await?)?;
            assert_eq!(data["commit_state"], state);
            assert_eq!(data["code"], public);
            assert!(!data.to_string().contains("private"));
        }
        Ok(())
    }
    #[test]
    fn plugin_preview_contract_is_read_only() -> anyhow::Result<()> {
        let doc = serde_json::to_value(&crate::operations::documents(None)?[0].1)?;
        let market = &doc["components"]["schemas"]["MarketplaceView"];
        assert!(
            market["required"]
                .as_array()
                .unwrap()
                .contains(&json!("pending_auto_updates"))
        );
        assert_eq!(
            market["properties"]["pending_auto_updates"]["items"]["type"],
            "string"
        );
        for (path, expected) in [
            ("/plugin-marketplace", true),
            ("/plugin-sources", true),
            ("/vendor-plugins", false),
        ] {
            let codes = doc["paths"][path]["get"]["x-stravia-error-codes"]
                .as_array()
                .unwrap();
            assert_eq!(codes.contains(&json!("upstream_unavailable")), expected);
        }
        for path in [
            "/plugin-sources/preview",
            "/plugin-sources/{source_id}/trust-preview",
            "/plugin-marketplace/preview-install",
            "/vendor-plugins/import",
            "/vendor-plugins/{vendor_id}/restore",
        ] {
            let op = &doc["paths"][path]["post"];
            let errors = op["x-stravia-error-codes"].as_array().unwrap();
            assert!(
                errors.contains(&json!("HTTP_422"))
                    && !errors.contains(&json!("OPERATION_COMMITTED"))
            );
            assert!(
                op["security"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|auth| auth.get("cliOAuth").is_some())
            );
        }
        assert_eq!(
            doc["paths"]["/vendor-plugins/import"]["post"]["requestBody"]["required"],
            true
        );
        Ok(())
    }
}
