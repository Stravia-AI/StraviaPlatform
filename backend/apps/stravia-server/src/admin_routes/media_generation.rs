use super::media_schema::*;
media_operations! { "media-generation";
    get_media_generation_config, "media_generation_get", "media_generation", "media-generation", "get", Read, Direct, false;
    update_media_generation_config, "media_generation_update", "media_generation", "media-generation", "update", Write, Confirm, false;
    eligible_media_generation_routes, "media_generation_eligible_routes", "media_generation", "media-generation", "eligible-routes", Read, Direct, false;
}
use super::*;
use axum::extract::Query;
use serde::Deserialize;
use stravia_admin::GatewayAdminExt;
use stravia_core::media_generation::{GenerationError, MediaGenerationConfig, MediaGenerationKind};

#[derive(Deserialize)]
pub(super) struct EligibleRoutesQuery {
    #[serde(default = "default_media_generation_kind")]
    kind: MediaGenerationKind,
}

fn default_media_generation_kind() -> MediaGenerationKind {
    MediaGenerationKind::Image
}

#[utoipa::path(get,path="/media-generation/config",operation_id="media_generation_get",
    extensions(("x-stravia-domain-errors" = json!(crate::operations::media_errors(crate::operations::GENERATION_FAILURES, &[])))),
    summary="media generation get",tag="media-generation",
responses((status=200,description="media generation get",body=MediaData<GenerationView>),
(status="default",description="Request failed",body=stravia_api_contract::ErrorEnvelope)))]
async fn get_media_generation_config(State(gw): State<Gateway>) -> impl IntoResponse {
    match gw.admin().get_media_generation_config().await {
        Ok(value) => media_response(value),
        Err(error) => generation_error(error),
    }
}

#[utoipa::path(put,path="/media-generation/config",operation_id="media_generation_update",
    extensions(("x-stravia-domain-errors" = json!(crate::operations::media_errors(crate::operations::GENERATION_FAILURES, &["CONFIG_CONFLICT"])))),
    summary="media generation update",tag="media-generation",
request_body=GenerationUpdate,responses((status=200,description="media generation update",body=MediaData<GenerationView>),
(status="default",description="Request failed",body=stravia_api_contract::ErrorEnvelope)))]
async fn update_media_generation_config(
    State(gw): State<Gateway>,
    Json(input): Json<GenerationUpdate>,
) -> impl IntoResponse {
    let config = MediaGenerationConfig {
        image: input.image,
        speech: input.speech,
    };
    match stravia_core::media_generation::config::compare_and_save(&gw, config, input.revision)
        .await
    {
        Ok(value) => media_response(value),
        Err(error) => generation_error(error),
    }
}

#[utoipa::path(get,path="/media-generation/eligible-routes",operation_id="media_generation_eligible_routes",
    extensions(("x-stravia-domain-errors" = json!(crate::operations::media_errors(crate::operations::GENERATION_FAILURES, &[])))),
    summary="media generation eligible routes",tag="media-generation",
params(("kind"=Option<GenerationKind>,Query)),responses((status=200,description="media generation eligible routes",body=MediaData<Vec<GenerationRoute>>),
(status="default",description="Request failed",body=stravia_api_contract::ErrorEnvelope)))]
async fn eligible_media_generation_routes(
    State(gw): State<Gateway>,
    Query(query): Query<EligibleRoutesQuery>,
) -> impl IntoResponse {
    match gw
        .admin()
        .list_eligible_media_generation_routes(query.kind)
        .await
    {
        Ok(value) => media_response(value),
        Err(error) => generation_error(error),
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct GenerationUpdate {
    revision: u64,
    #[schema(value_type = GenerationSwitch)]
    image: stravia_core::media_generation::ImageGenerationConfig,
    #[schema(value_type = GenerationSwitch)]
    speech: stravia_core::media_generation::SpeechGenerationConfig,
}
fn generation_error(error: GenerationError) -> axum::response::Response {
    if let Some(response) = media_write_error(error.code) {
        return response;
    }
    let status = if matches!(
        error.code,
        "media_generation_unavailable" | "media_generation_config_invalid"
    ) {
        StatusCode::INTERNAL_SERVER_ERROR
    } else {
        StatusCode::BAD_REQUEST
    };
    (
        status,
        Json(serde_json::json!({"code":error.code,"error":"Media generation request failed."})),
    )
        .into_response()
}
