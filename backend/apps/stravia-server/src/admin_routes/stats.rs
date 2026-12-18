use super::*;
use stravia_admin::GatewayAdminExt;
use stravia_core::runtime_resources::{ResourceRange, ResourceSnapshot};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ResourceParams {
    #[serde(default)]
    range: ResourceRange,
}

#[derive(serde::Serialize)]
struct ResourcesResponse {
    data: Option<ResourceSnapshot>,
}

pub(super) async fn runtime_resources(
    State(gw): State<Gateway>,
    Query(params): Query<ResourceParams>,
) -> impl IntoResponse {
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(ResourcesResponse {
            data: gw.runtime_resources(params.range),
        }),
    )
}

fn resolve_project_filter_param<'a>(
    project_id: Option<&'a str>,
    project_ids: Option<&'a str>,
) -> Result<Option<&'a str>, StatsQueryError> {
    match (project_id, project_ids) {
        (Some(_), Some(_)) => Err(StatsQueryError(
            "project_id and project_ids cannot be combined",
        )),
        (Some(single), None) => Ok(Some(single)),
        (None, Some(many)) => Ok(Some(many)),
        (None, None) => Ok(None),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OverviewParams {
    start_at: Option<i64>,
    end_at: Option<i64>,
    provider_ids: Option<String>,
    api_key_ids: Option<String>,
    worker_ids: Option<String>,
    project_ids: Option<String>,
    project_id: Option<String>,
}

pub(super) async fn stats_overview(
    State(gw): State<Gateway>,
    Query(params): Query<OverviewParams>,
) -> impl IntoResponse {
    let window = StatsWindow {
        start_at: params.start_at,
        end_at: params.end_at,
    };
    let project_param = match resolve_project_filter_param(
        params.project_id.as_deref(),
        params.project_ids.as_deref(),
    ) {
        Ok(value) => value,
        Err(error) => return stats_error(error.into()),
    };
    let filter = match StatsFilter::from_query_params(
        params.provider_ids.as_deref(),
        params.api_key_ids.as_deref(),
        params.worker_ids.as_deref(),
        project_param,
    ) {
        Ok(filter) => filter,
        Err(error) => return stats_error(error.into()),
    };
    match gw.admin().get_stats_overview(window, filter).await {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => stats_error(e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SeriesParams {
    start_at: Option<i64>,
    end_at: Option<i64>,
    bucket: Option<i64>,
    provider_ids: Option<String>,
    api_key_ids: Option<String>,
    worker_ids: Option<String>,
    project_ids: Option<String>,
    project_id: Option<String>,
}

pub(super) async fn stats_series(
    State(gw): State<Gateway>,
    Query(params): Query<SeriesParams>,
) -> impl IntoResponse {
    let window = StatsWindow {
        start_at: params.start_at,
        end_at: params.end_at,
    };
    let project_param = match resolve_project_filter_param(
        params.project_id.as_deref(),
        params.project_ids.as_deref(),
    ) {
        Ok(value) => value,
        Err(error) => return stats_error(error.into()),
    };
    let filter = match StatsFilter::from_query_params(
        params.provider_ids.as_deref(),
        params.api_key_ids.as_deref(),
        params.worker_ids.as_deref(),
        project_param,
    ) {
        Ok(filter) => filter,
        Err(error) => return stats_error(error.into()),
    };
    match gw
        .admin()
        .get_stats_series(window, filter, params.bucket)
        .await
    {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => stats_error(e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ModelStatsParams {
    start_at: Option<i64>,
    end_at: Option<i64>,
    provider_ids: Option<String>,
    api_key_ids: Option<String>,
    worker_ids: Option<String>,
    project_ids: Option<String>,
    project_id: Option<String>,
    group_by: Option<String>,
}

pub(super) async fn stats_by_model(
    State(gw): State<Gateway>,
    Query(params): Query<ModelStatsParams>,
) -> impl IntoResponse {
    let window = StatsWindow {
        start_at: params.start_at,
        end_at: params.end_at,
    };
    let project_param = match resolve_project_filter_param(
        params.project_id.as_deref(),
        params.project_ids.as_deref(),
    ) {
        Ok(value) => value,
        Err(error) => return stats_error(error.into()),
    };
    let filter = match StatsFilter::from_query_params(
        params.provider_ids.as_deref(),
        params.api_key_ids.as_deref(),
        params.worker_ids.as_deref(),
        project_param,
    ) {
        Ok(filter) => filter,
        Err(error) => return stats_error(error.into()),
    };
    let group_by = match StatsModelGroupBy::from_query_param(params.group_by.as_deref()) {
        Ok(group_by) => group_by,
        Err(error) => return stats_error(error.into()),
    };
    match gw
        .admin()
        .get_stats_by_model(window, filter, group_by)
        .await
    {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => stats_error(e),
    }
}

pub(super) async fn stats_by_provider(
    State(gw): State<Gateway>,
    Query(window): Query<StatsWindow>,
) -> impl IntoResponse {
    match gw.admin().get_stats_by_provider(window).await {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => stats_error(e),
    }
}

pub(super) async fn stats_by_worker(
    State(gw): State<Gateway>,
    Query(window): Query<StatsWindow>,
) -> impl IntoResponse {
    match gw.admin().get_stats_by_worker(window).await {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => stats_error(e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SubjectStatsParams {
    start_at: Option<i64>,
    end_at: Option<i64>,
    project_id: Option<String>,
}

pub(super) async fn stats_by_api_key(
    State(gw): State<Gateway>,
    Query(params): Query<SubjectStatsParams>,
) -> impl IntoResponse {
    let (window, id) = match params.window_and_project() {
        Ok(v) => v,
        Err(e) => return stats_error(e.into()),
    };
    match gw.admin().get_stats_by_api_key(window, id).await {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => stats_error(e),
    }
}

impl SubjectStatsParams {
    fn window_and_project(&self) -> Result<(StatsWindow, Option<&str>), StatsQueryError> {
        let id = self.project_id.as_deref();
        if id.is_some_and(|id| id.is_empty() || id.contains(',')) {
            return Err(StatsQueryError("expected one project_id"));
        }
        Ok((
            StatsWindow {
                start_at: self.start_at,
                end_at: self.end_at,
            },
            id,
        ))
    }
}

pub(super) async fn stats_by_source(
    State(gw): State<Gateway>,
    Query(params): Query<SubjectStatsParams>,
) -> impl IntoResponse {
    let (window, id) = match params.window_and_project() {
        Ok(v) => v,
        Err(e) => return stats_error(e.into()),
    };
    match gw.admin().get_stats_by_source(window, id).await {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => stats_error(e),
    }
}

pub(super) async fn stats_by_project(
    State(gw): State<Gateway>,
    Query(window): Query<StatsWindow>,
) -> impl IntoResponse {
    match gw.admin().get_stats_by_project(window).await {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => stats_error(e),
    }
}

fn stats_error(error: anyhow::Error) -> axum::response::Response {
    if let Some(error) = error.downcast_ref::<StatsQueryError>() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": error.to_string(),
                "code": "invalid_stats_query",
            })),
        )
            .into_response();
    }
    tracing::warn!("usage statistics query failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(serde_json::json!({
            "error": "Usage statistics could not be loaded",
            "code": "stats_query_failed",
        })),
    )
        .into_response()
}
