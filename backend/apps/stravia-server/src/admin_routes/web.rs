use super::media_schema::*;
media_operations! { "media-understanding";
    get_media_understanding_handler, "media_understanding_get", "media_understanding", "media-understanding", "get", Read, Direct, false;
    update_media_understanding_handler, "media_understanding_update", "media_understanding", "media-understanding", "update", Write + Read, Confirm, false;
}
use super::*;
use stravia_admin::GatewayAdminExt;

// ── Media Understanding ──
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UnderstandingRequest {
    revision: u64,
    #[serde(flatten)]
    config: MediaUnderstandingConfigUpdate,
}

const UNDERSTANDING_ERRORS: &[&str] = &[
    "CONFIG_CONFLICT",
    "invalid_input",
    "MEDIA_UNDERSTANDING_MODE_UNSUPPORTED",
    "MEDIA_UNDERSTANDING_STT_ROUTE_REQUIRED",
    "MEDIA_UNDERSTANDING_STT_ROUTE_UNAVAILABLE",
    "MEDIA_UNDERSTANDING_MODEL_REQUIRED",
    "MEDIA_UNDERSTANDING_MODEL_UNAVAILABLE",
    "MEDIA_UNDERSTANDING_THINKING_LEVEL_REQUIRED",
    "MEDIA_UNDERSTANDING_THINKING_LEVEL_UNAVAILABLE",
];

#[utoipa::path(get,path="/media-understanding",operation_id="media_understanding_get",
    extensions(("x-stravia-domain-errors" = json!(crate::operations::media_errors(crate::operations::UNDERSTANDING_FAILURES, &[])))),
    summary="media understanding get",tag="media-understanding",
responses((status=200,description="media understanding get",body=MediaData<UnderstandingView>),
(status="default",description="Request failed",body=stravia_api_contract::ErrorEnvelope)))]
async fn get_media_understanding_handler(State(gw): State<Gateway>) -> impl IntoResponse {
    match gw.admin().get_media_understanding_config().await {
        Ok(value) => media_response(value),
        Err(error) => media_understanding_config_error(error),
    }
}

#[utoipa::path(put,path="/media-understanding/{kind}",operation_id="media_understanding_update",
    extensions(("x-stravia-domain-errors" = json!(crate::operations::media_errors(crate::operations::UNDERSTANDING_FAILURES, UNDERSTANDING_ERRORS)))),
    summary="media understanding update",tag="media-understanding",
params(("kind"=UnderstandingKind,Path)),request_body=UnderstandingUpdate,responses((status=200,description="media understanding update",body=MediaData<UnderstandingView>),
(status="default",description="Request failed",body=stravia_api_contract::ErrorEnvelope)))]
async fn update_media_understanding_handler(
    State(gw): State<Gateway>,
    Path(kind): Path<stravia_media::MediaKind>,
    Json(input): Json<UnderstandingRequest>,
) -> impl IntoResponse {
    match gw
        .admin()
        .compare_media_understanding(
            kind,
            input.config,
            i64::try_from(input.revision).unwrap_or(i64::MAX),
        )
        .await
    {
        Ok(value) => media_response(value),
        Err(error) => media_understanding_config_error(error),
    }
}

pub(super) fn media_understanding_config_error(
    error: stravia_media::admin::MediaUnderstandingConfigError,
) -> axum::response::Response {
    if let Some(response) = media_write_error(error.code) {
        return response;
    }
    let status = if error.code == "MEDIA_UNDERSTANDING_CONFIG_UNAVAILABLE" {
        StatusCode::INTERNAL_SERVER_ERROR
    } else {
        StatusCode::BAD_REQUEST
    };
    (
        status,
        Json(serde_json::json!({
            "code": error.code,
            "error": "Media understanding request failed.",
        })),
    )
        .into_response()
}

mod schema;
use schema::WebProviderView;
use schema::*;

use stravia_worker_contract::redact_url;
fn public_view(view: &mut stravia_core::db::models::WebProviderView) {
    for field in [
        &mut view.name,
        &mut view.id,
        &mut view.kind,
        &mut view.proxy_mode,
    ] {
        web_output::text(field, redact_url);
    }
    if let Some(config) = &mut view.config {
        web_output::scrub(config, redact_url);
    }
}
fn public_settings(mut data: WebAccessSettings) -> Response {
    for id in data
        .search_provider_ids
        .iter_mut()
        .chain(&mut data.fetch_provider_ids)
        .chain(std::iter::once(&mut data.fetch_proxy_mode))
    {
        web_output::text(id, redact_url);
    }
    Json(WebData { data }).into_response()
}
fn public_search(mut data: stravia_web_search::WebSearchConfig) -> Response {
    if let Some(stravia_web_search::WebSearchBackendDraft::External { route_id: Some(id) }) =
        &mut data.backend
    {
        web_output::text(id, redact_url);
    }
    Json(WebData { data }).into_response()
}
use crate::operations::OperationRegistry;
use axum::response::Response;
use stravia_api_contract::{
    Action, ErrorEnvelope, ExecutableTask, Guard, Idempotency, OperationMeta, Permission, TaskSpec,
};

use stravia_admin::identity::{AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef};

type WebAccess = (
    Extension<AdminPrincipal>,
    Extension<Arc<dyn AdminAuthorizer>>,
);
async fn authorize_provider(
    (Extension(user), Extension(auth)): WebAccess,
    action: AdminAction,
    id: &str,
) -> Result<(), StatusCode> {
    if user.project_scopes.is_some()
        || !super::cli::allows_resource(
            &user,
            auth.as_ref(),
            action,
            &AdminResourceRef::new("web_provider", Some(id)),
        )
        .await
    {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(())
}

pub(super) fn operations() -> OperationRegistry {
    let mut registry = OperationRegistry::default();
    macro_rules! register {
        ($handler:ident, $resource:literal, $group:literal, $cmd:literal, $action:ident, $guard:ident) => {{
            registry = registry
                .routes(utoipa_axum::routes!($handler))
                .expect(stringify!($handler));
            registry.operations.push(OperationMeta {
                operation_id: stringify!($handler),
                command: &["web", $group, $cmd],
                permissions: &[Permission {
                    resource: $resource,
                    action: Action::$action,
                }],
                guard: Guard::$guard,
                secret_output: false,
                idempotency: Idempotency::None,
                dry_run: false,
                sources: &[],
            });
        }};
    }
    register!(
        web_provider_kind_list,
        "web_provider",
        "provider",
        "kind-list",
        Read,
        Direct
    );
    register!(
        web_provider_list,
        "web_provider",
        "provider",
        "list",
        Read,
        Direct
    );
    register!(
        web_provider_create,
        "web_provider",
        "provider",
        "create",
        Write,
        Confirm
    );
    register!(
        web_provider_get,
        "web_provider",
        "provider",
        "get",
        Read,
        Direct
    );
    register!(
        web_provider_update,
        "web_provider",
        "provider",
        "update",
        Write,
        Confirm
    );
    register!(
        web_provider_delete,
        "web_provider",
        "provider",
        "delete",
        Delete,
        Confirm
    );
    register!(
        web_provider_test,
        "web_provider",
        "provider",
        "test",
        Write,
        Confirm
    );
    register!(web_access_get, "web_access", "access", "get", Read, Direct);
    register!(
        web_access_update,
        "web_access",
        "access",
        "update",
        Write,
        Confirm
    );
    register!(web_search_get, "web_search", "search", "get", Read, Direct);
    register!(
        web_search_update,
        "web_search",
        "search",
        "update",
        Write,
        Confirm
    );
    register!(
        web_search_external_routes,
        "web_search",
        "search",
        "external-routes",
        Read,
        Direct
    );
    registry.tasks.push(TaskSpec::Executable(ExecutableTask {
        command: &["web", "manage-provider"],
        operations: &[
            "web_provider_kind_list",
            "web_provider_list",
            "web_provider_create",
            "web_provider_get",
            "web_provider_update",
            "web_provider_delete",
            "web_provider_test",
        ],
    }));
    registry.tasks.push(TaskSpec::Executable(ExecutableTask {
        command: &["web", "manage-access"],
        operations: &["web_access_get", "web_access_update"],
    }));
    registry.tasks.push(TaskSpec::Executable(ExecutableTask {
        command: &["web", "manage-search"],
        operations: &[
            "web_search_get",
            "web_search_update",
            "web_search_external_routes",
        ],
    }));
    registry
}

#[derive(serde::Serialize, utoipa::ToSchema)]
struct WebData<T> {
    data: T,
}

#[utoipa::path(get,path="/web-provider-kinds",operation_id="web_provider_kind_list",summary="web provider kind list",tag="web",

responses((status=200,description="web provider kind list",body=WebData<Vec<WebProviderKind>>),

(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn web_provider_kind_list(State(gw): State<Gateway>) -> Response {
    let mut data = gw.admin().list_web_provider_kinds();
    for provider in &mut data {
        web_output::text(&mut provider.kind, redact_url);
    }
    Json(WebData { data }).into_response()
}

#[utoipa::path(get,path="/web-providers",operation_id="web_provider_list",summary="web provider list",tag="web",

responses((status=200,description="web provider list",body=WebData<Vec<WebProviderView>>),

(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn web_provider_list(State(gw): State<Gateway>) -> Response {
    match gw.admin().list_web_provider_views().await {
        Ok(mut data) => {
            data.iter_mut().for_each(public_view);
            Json(WebData { data }).into_response()
        }
        Err(error) => provider_error(error),
    }
}

#[utoipa::path(post,path="/web-providers",operation_id="web_provider_create",
    extensions(("x-stravia-domain-errors" = json!([stravia_api_contract::public_errors::web::CREATE, &["HTTP_413", "HTTP_415"]].concat()))),
    summary="web provider create",tag="web",
request_body=WebProviderCreate,
responses((status=201,description="web provider create",body=WebData<WebProviderView>),
(status=409,description="Configuration conflict",body=ErrorEnvelope),(status=422,description="Invalid request body",body=ErrorEnvelope),
(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn web_provider_create(
    State(gw): State<Gateway>,
    Json(input): Json<CreateWebProvider>,
) -> Response {
    match gw.admin().create_web_provider(input).await {
        Ok(data) => {
            let mut data = gw.admin().web_provider_view(data).await;
            public_view(&mut data);
            (StatusCode::CREATED, Json(WebData { data })).into_response()
        }
        Err(error) => provider_error(error),
    }
}

#[utoipa::path(get,path="/web-providers/{id}",operation_id="web_provider_get",
    extensions(("x-stravia-domain-errors" = json!(stravia_api_contract::public_errors::web::GET))),
    summary="web provider get",tag="web",
params(("id"=String,Path)),
responses((status=200,description="web provider get",body=WebData<WebProviderView>),

(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn web_provider_get(
    State(gw): State<Gateway>,
    access: WebAccess,
    Path(id): Path<String>,
) -> Response {
    if let Err(status) = authorize_provider(access, AdminAction::Read, &id).await {
        return status.into_response();
    }
    match gw.admin().get_web_provider_view(&id).await {
        Ok(mut data) => {
            public_view(&mut data);
            Json(WebData { data }).into_response()
        }
        Err(error) => provider_error(error),
    }
}

#[utoipa::path(put,path="/web-providers/{id}",operation_id="web_provider_update",
    extensions(("x-stravia-domain-errors" = json!([stravia_api_contract::public_errors::web::UPDATE, &["HTTP_413", "HTTP_415"]].concat()))),
    summary="web provider update",tag="web",
params(("id"=String,Path)),request_body=WebProviderUpdate,
responses((status=200,description="web provider update",body=WebData<WebProviderView>),
(status=409,description="Configuration conflict",body=ErrorEnvelope),(status=422,description="Invalid request body",body=ErrorEnvelope),
(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn web_provider_update(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    access: WebAccess,
    Json(input): Json<UpdateWebProvider>,
) -> Response {
    if let Err(status) = authorize_provider(access, AdminAction::Write, &id).await {
        return status.into_response();
    }
    match gw.admin().update_web_provider(&id, input).await {
        Ok(data) => {
            let mut data = gw.admin().web_provider_view(data).await;
            public_view(&mut data);
            Json(WebData { data }).into_response()
        }
        Err(error) => provider_error(error),
    }
}

#[utoipa::path(delete,path="/web-providers/{id}",operation_id="web_provider_delete",
    extensions(("x-stravia-domain-errors" = json!(stravia_api_contract::public_errors::web::DELETE))),
    summary="web provider delete",tag="web",
params(("id"=String,Path)),
responses((status=204,description="web provider delete"),

(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn web_provider_delete(
    State(gw): State<Gateway>,
    access: WebAccess,
    Path(id): Path<String>,
) -> Response {
    if let Err(status) = authorize_provider(access, AdminAction::Delete, &id).await {
        return status.into_response();
    }
    match gw.admin().delete_web_provider(&id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => provider_error(error),
    }
}

#[utoipa::path(post,path="/web-providers/{id}/test",operation_id="web_provider_test",
    extensions(("x-stravia-domain-errors" = json!(stravia_api_contract::public_errors::web::GET))),
    summary="web provider test",tag="web",
params(("id"=String,Path)),
responses((status=200,description="web provider test",body=WebData<WebProviderTest>),

(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn web_provider_test(
    State(gw): State<Gateway>,
    access: WebAccess,
    Path(id): Path<String>,
) -> Response {
    if let Err(status) = authorize_provider(access, AdminAction::Write, &id).await {
        return status.into_response();
    }
    match gw.admin().test_web_provider(&id).await {
        Ok(data) => Json(WebData { data }).into_response(),
        Err(error) => provider_error(error),
    }
}

#[utoipa::path(get,path="/web-access/settings",operation_id="web_access_get",summary="web access get",tag="web",

responses((status=200,description="web access get",body=WebData<WebSettings>),

(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn web_access_get(State(gw): State<Gateway>) -> Response {
    match gw.admin().get_web_access_settings().await {
        Ok(data) => public_settings(data),
        Err(error) => provider_error(error),
    }
}

#[utoipa::path(put,path="/web-access/settings",operation_id="web_access_update",
    extensions(("x-stravia-domain-errors" = json!([stravia_api_contract::public_errors::web::ACCESS, &["HTTP_413", "HTTP_415"]].concat()))),
    summary="web access update",tag="web",
request_body=WebSettingsInput,
responses((status=200,description="web access update",body=WebData<WebSettings>),
(status=422,description="Invalid request body",body=ErrorEnvelope),
(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn web_access_update(
    State(gw): State<Gateway>,
    Json(input): Json<WebSettingsInput>,
) -> Response {
    match gw.admin().update_web_access_settings(input.into()).await {
        Ok(data) => public_settings(data),
        Err(error) => provider_error(error),
    }
}

#[utoipa::path(get,path="/web-search/config",operation_id="web_search_get",summary="web search get",tag="web",

responses((status=200,description="web search get",body=WebData<WebSearchSettings>),

(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn web_search_get(State(gw): State<Gateway>) -> Response {
    match gw.admin().get_web_search_config().await {
        Ok(data) => public_search(data),
        Err(error) => search_error(error, true),
    }
}

#[utoipa::path(put,path="/web-search/config",operation_id="web_search_update",
    extensions(("x-stravia-domain-errors" = json!([stravia_api_contract::public_errors::web::SEARCH, &["HTTP_413", "HTTP_415"]].concat()))),
    summary="web search update",tag="web",
request_body=WebSearchSettings,
responses((status=200,description="web search update",body=WebData<WebSearchSettings>),
(status=409,description="Configuration conflict",body=ErrorEnvelope),(status=422,description="Invalid request body",body=ErrorEnvelope),
(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn web_search_update(
    State(gw): State<Gateway>,
    Json(input): Json<WebSearchSettings>,
) -> Response {
    match gw.admin().update_web_search_config(input.into()).await {
        Ok(data) => public_search(data),
        Err(error) => search_error(error, false),
    }
}

#[utoipa::path(get,path="/web-search/external-routes",operation_id="web_search_external_routes",summary="web search external routes",tag="web",

responses((status=200,description="web search external routes",body=WebData<Vec<ExternalWebRoute>>),

(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn web_search_external_routes(State(gw): State<Gateway>) -> Response {
    match gw.admin().list_external_search_routes().await {
        Ok(mut data) => {
            for route in &mut data {
                for value in [&mut route.id, &mut route.model_id, &mut route.display_name] {
                    web_output::text(value, redact_url);
                }
            }
            Json(WebData { data }).into_response()
        }
        Err(error) => search_error(error, true),
    }
}
fn upstream_unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({
            "code":"upstream_unavailable", "source":"web", "commit_state":"none", "retryable":true
        })),
    )
        .into_response()
}
fn rejected(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(serde_json::json!({"code":code,"error":message})),
    )
        .into_response()
}
fn provider_error(error: anyhow::Error) -> Response {
    use stravia_core::storage::traits::WebProviderConflict;
    if error.is::<stravia_admin::OperationCommitted>() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"commit_state":"committed"})),
        )
            .into_response();
    }
    if let Some(conflict) = error.downcast_ref::<WebProviderConflict>() {
        return rejected(
            StatusCode::CONFLICT,
            &conflict.to_string(),
            "Web provider already exists.",
        );
    }
    if error.is::<stravia_admin::WebWriteUnknown>() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    use stravia_admin::WebProviderError;
    let code = match error.downcast_ref::<WebProviderError>() {
        Some(WebProviderError::Storage) => return upstream_unavailable(),
        Some(WebProviderError::NotFound) => {
            return rejected(
                StatusCode::NOT_FOUND,
                "WEB_PROVIDER_NOT_FOUND",
                "Web provider not found.",
            );
        }
        Some(WebProviderError::DeleteForbidden) => "WEB_PROVIDER_DELETE_FORBIDDEN",
        Some(WebProviderError::Unavailable) => "WEB_PROVIDER_UNAVAILABLE",
        None if error.is::<sqlx::Error>() => return upstream_unavailable(),
        None => "HTTP_400",
    };
    rejected(
        StatusCode::BAD_REQUEST,
        code,
        "Invalid web provider or access settings.",
    )
}
fn search_error(error: stravia_web_search::admin::WebSearchConfigError, read: bool) -> Response {
    match error.code {
        "WEB_SEARCH_CONFIG_SAVE_FAILED" => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        "WEB_SEARCH_CONFIG_CONFLICT" => rejected(
            StatusCode::CONFLICT,
            error.code,
            "Web Search configuration changed. Reload before saving.",
        ),
        "WEB_SEARCH_CONFIG_UNAVAILABLE" => upstream_unavailable(),
        _ if read => upstream_unavailable(),
        _ => rejected(
            StatusCode::BAD_REQUEST,
            error.code,
            "Invalid Web Search configuration.",
        ),
    }
}

#[cfg(test)]
#[path = "media_understanding_tests.rs"]
mod media_understanding_tests;
