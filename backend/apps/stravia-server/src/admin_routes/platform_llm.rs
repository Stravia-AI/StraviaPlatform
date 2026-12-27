use super::media_schema::*;
media_operations! { "platform-llm";
    get_platform_llm_config, "platform_llm_get", "platform_llm", "platform-llm", "get", Read, Direct, false;
    update_platform_llm_config, "platform_llm_update", "platform_llm", "platform-llm", "update", Write, Confirm, false;
    generate_conversation_title, "platform_llm_conversation_title", "platform_llm", "platform-llm", "conversation-title", Write, Confirm, false;
    generate_provider_config_group, "platform_llm_provider_config_group", "platform_llm", "platform-llm", "provider-config-group", Write, Confirm, false;
}
use super::*;
use stravia_admin::GatewayAdminExt;
use stravia_core::platform_llm::{
    ConversationTitleInput, GenerateProviderConfigGroupInput, PlatformLlmError,
    UpdatePlatformLlmConfig,
};

const EXECUTION_ERRORS: &[&str] = &[
    "platform_llm_input_invalid",
    "platform_llm_unauthorized",
    "platform_llm_not_configured",
    "platform_llm_route_unavailable",
];

#[utoipa::path(get,path="/platform-llm",operation_id="platform_llm_get",
    extensions(("x-stravia-domain-errors" = json!(crate::operations::media_errors(&[], &[])))),
    summary="platform llm get",tag="platform-llm",
responses((status=200,description="platform llm get",body=MediaData<TaskModelView>),
(status="default",description="Request failed",body=stravia_api_contract::ErrorEnvelope)))]
async fn get_platform_llm_config(State(gw): State<Gateway>) -> impl IntoResponse {
    match gw.admin().get_platform_llm_config().await {
        Ok(value) => media_response(value),
        Err(error) => platform_llm_error(error),
    }
}

#[utoipa::path(put,path="/platform-llm",operation_id="platform_llm_update",
    extensions(("x-stravia-domain-errors" = json!(crate::operations::media_errors(&[], &["CONFIG_CONFLICT", "platform_llm_route_invalid"])))),
    summary="platform llm update",tag="platform-llm",
request_body=TaskModelUpdate,responses((status=200,description="platform llm update",body=MediaData<TaskModelView>),
(status="default",description="Request failed",body=stravia_api_contract::ErrorEnvelope)))]
async fn update_platform_llm_config(
    State(gw): State<Gateway>,
    Json(input): Json<TaskModelUpdate>,
) -> impl IntoResponse {
    match stravia_core::platform_llm::config::compare_and_save(
        &gw,
        UpdatePlatformLlmConfig {
            route_id: input.route_id,
        },
        input.revision,
    )
    .await
    {
        Ok(value) => media_response(value),
        Err(error) => platform_llm_error(error),
    }
}

#[utoipa::path(post,path="/platform-llm/conversation-title",operation_id="platform_llm_conversation_title",
    extensions(("x-stravia-domain-errors" = json!(crate::operations::media_errors(crate::operations::PLATFORM_FAILURES, EXECUTION_ERRORS)))),
    summary="Execute a potentially billable model task: platform llm conversation title",tag="platform-llm",
request_body=TitleInput,responses((status=200,description="Execute a potentially billable model task: platform llm conversation title",body=MediaData<TitleView>),
(status="default",description="Request failed",body=stravia_api_contract::ErrorEnvelope)))]
async fn generate_conversation_title(
    State(gw): State<Gateway>,
    Extension(user): Extension<stravia_admin::identity::AdminPrincipal>,
    Extension(auth): Extension<Arc<dyn stravia_admin::identity::AdminAuthorizer>>,
    Json(input): Json<ConversationTitleInput>,
) -> impl IntoResponse {
    use stravia_admin::identity::{AdminAction, AdminResourceRef};
    if !super::cli::allows_resource(
        &user,
        auth.as_ref(),
        AdminAction::Read,
        &AdminResourceRef::new("api_key", Some(input.api_key_id.trim())),
    )
    .await
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    match gw.admin().generate_conversation_title(input).await {
        Ok(value) => media_response(value),
        Err(error) => platform_llm_error(error),
    }
}

#[utoipa::path(post,path="/platform-llm/provider-config-group",operation_id="platform_llm_provider_config_group",
    extensions(("x-stravia-domain-errors" = json!(crate::operations::media_errors(crate::operations::PLATFORM_FAILURES, EXECUTION_ERRORS)))),
    summary="Execute a potentially billable model task: platform llm provider config group",tag="platform-llm",
request_body=GroupInput,responses((status=200,description="Execute a potentially billable model task: platform llm provider config group",body=MediaData<GroupView>),
(status="default",description="Request failed",body=stravia_api_contract::ErrorEnvelope)))]
async fn generate_provider_config_group(
    State(gw): State<Gateway>,
    Json(input): Json<GenerateProviderConfigGroupInput>,
) -> impl IntoResponse {
    match gw.admin().generate_provider_config_group(input).await {
        Ok(value) => media_response(value),
        Err(error) => platform_llm_error(error),
    }
}

fn platform_llm_error(error: PlatformLlmError) -> axum::response::Response {
    if let Some(response) = media_write_error(error.code) {
        return response;
    }
    let status = match error.code {
        "platform_llm_route_invalid" | "platform_llm_input_invalid" => StatusCode::BAD_REQUEST,
        "platform_llm_unauthorized" => StatusCode::UNAUTHORIZED,
        "platform_llm_not_configured" | "platform_llm_route_unavailable" => StatusCode::CONFLICT,
        "platform_llm_execution_failed" => StatusCode::BAD_GATEWAY,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (
        status,
        Json(serde_json::json!({ "code": error.code, "error": "Platform model request failed." })),
    )
        .into_response()
}
