use std::convert::Infallible;
use stravia_admin::GatewayAdminExt;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use serde::Deserialize;
use stravia_admin::{
    BundleRequest, BundleResourceKind, ClientErrorGroupQuery, ClientErrorQuery, ForestQuery,
    InteractionEventsQuery, ObservationQueryError, ObservationUpdate, PlatformErrorQuery,
    RejectionQuery, RootChangesQuery, UpstreamErrorQuery,
};
use stravia_core::Gateway;

#[derive(Debug, Deserialize)]
pub(super) struct ProjectQuery {
    #[serde(alias = "project")]
    project_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct EventQuery {
    #[serde(default)]
    after: i64,
}

#[derive(Debug, Deserialize)]
pub(super) struct ContentQuery {
    ids: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct BundleTicketInput {
    through_sequence: Option<i64>,
}

/// 传输层解析：`ids` 缺失按空列表处理，任何无法解析成整数的片段都判为非法 id；
/// 数量上限与正数约束由 Core 校验。
fn parse_content_ids(raw: Option<&str>) -> Result<Vec<i64>, ObservationQueryError> {
    let Some(raw) = raw.filter(|raw| !raw.is_empty()) else {
        return Ok(Vec::new());
    };
    raw.split(',')
        .map(|part| {
            part.trim()
                .parse()
                .map_err(|_| ObservationQueryError::InvalidContentIds)
        })
        .collect()
}

/// 正文按当前凭据映射遮蔽，同一 id 的响应会随映射变化：浏览器可以缓存，
/// 但每次使用前必须带 `If-None-Match` 重新验证（`no-cache`），不得直接复用。
fn revalidated_headers(response: &mut Response, etag: &str) {
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(etag) {
        headers.insert(header::ETAG, value);
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
}

pub(super) async fn observation_contents(
    State(gateway): State<Gateway>,
    Query(scope): Query<ProjectQuery>,
    request_headers: HeaderMap,
    Query(query): Query<ContentQuery>,
) -> Response {
    let ids = match parse_content_ids(query.ids.as_deref()) {
        Ok(ids) => ids,
        Err(error) => return observation_query_error(error.into()),
    };
    match gateway
        .admin()
        .observation_contents(&ids, scope.project_id.as_deref())
        .await
    {
        Ok(batch) => {
            let etag = format!("\"{}\"", batch.etag);
            let mut response = if super::request_matches_etag(&request_headers, &etag) {
                StatusCode::NOT_MODIFIED.into_response()
            } else {
                Json(serde_json::json!({ "data": { "contents": batch.contents } })).into_response()
            };
            revalidated_headers(&mut response, &etag);
            response
        }
        Err(error) => observation_query_error(error),
    }
}

pub(super) async fn interaction_forest(
    State(gateway): State<Gateway>,
    Query(query): Query<ForestQuery>,
) -> Response {
    match gateway.admin().observation_forest(query).await {
        Ok(data) => Json(serde_json::json!({ "data": data })).into_response(),
        Err(error) => observation_query_error(error),
    }
}

pub(super) async fn interaction_changes(
    State(gateway): State<Gateway>,
    Json(query): Json<RootChangesQuery>,
) -> Response {
    match gateway.admin().observation_root_changes(query).await {
        Ok(data) => Json(serde_json::json!({ "data": data })).into_response(),
        Err(error) => observation_query_error(error),
    }
}

pub(super) async fn interaction_detail(
    State(gateway): State<Gateway>,
    Path(id): Path<String>,
    Query(filters): Query<ForestQuery>,
) -> Response {
    match gateway.admin().observation_interaction(&id, filters).await {
        Ok(Some(data)) => Json(serde_json::json!({ "data": data })).into_response(),
        Ok(None) => not_found(),
        Err(error) => observation_query_error(error),
    }
}

pub(super) async fn interaction_events(
    State(gateway): State<Gateway>,
    Query(scope): Query<ProjectQuery>,
    Path(id): Path<String>,
    Query(query): Query<InteractionEventsQuery>,
) -> Response {
    match gateway
        .admin()
        .observation_interaction_events(&id, query, scope.project_id.as_deref())
        .await
    {
        Ok(Some(data)) => Json(serde_json::json!({ "data": data })).into_response(),
        Ok(None) => not_found(),
        Err(error) => observation_query_error(error),
    }
}

pub(super) async fn rejection_list(
    State(gateway): State<Gateway>,
    Query(query): Query<RejectionQuery>,
) -> Response {
    match gateway.admin().observation_rejections(query).await {
        Ok(data) => Json(serde_json::json!({ "data": data })).into_response(),
        Err(error) => observation_query_error(error),
    }
}

pub(super) async fn client_error_list(
    State(gateway): State<Gateway>,
    Query(query): Query<ClientErrorQuery>,
) -> Response {
    match gateway.admin().client_errors(query).await {
        Ok(data) => Json(serde_json::json!({ "data": data })).into_response(),
        Err(error) => observation_query_error(error),
    }
}

pub(super) async fn client_error_groups(
    State(gateway): State<Gateway>,
    Query(query): Query<ClientErrorGroupQuery>,
) -> Response {
    match gateway.admin().client_error_groups(query).await {
        Ok(data) => Json(serde_json::json!({ "data": data })).into_response(),
        Err(error) => observation_query_error(error),
    }
}

pub(super) async fn client_error_detail(
    State(gateway): State<Gateway>,
    Query(scope): Query<ProjectQuery>,
    Path((kind, id)): Path<(String, String)>,
) -> Response {
    match gateway
        .admin()
        .client_error_detail(&kind, &id, scope.project_id)
        .await
    {
        Ok(Some(data)) => Json(serde_json::json!({ "data": data })).into_response(),
        Ok(None) => not_found(),
        Err(error) => observation_query_error(error),
    }
}

pub(super) async fn upstream_error_list(
    State(gateway): State<Gateway>,
    Query(query): Query<UpstreamErrorQuery>,
) -> Response {
    match gateway.admin().upstream_errors(query).await {
        Ok(data) => Json(serde_json::json!({ "data": data })).into_response(),
        Err(error) => observation_query_error(error),
    }
}

pub(super) async fn upstream_error_detail(
    State(gateway): State<Gateway>,
    Query(scope): Query<ProjectQuery>,
    Path(id): Path<String>,
) -> Response {
    match gateway
        .admin()
        .upstream_error_detail(&id, scope.project_id)
        .await
    {
        Ok(Some(data)) => Json(serde_json::json!({ "data": data })).into_response(),
        Ok(None) => not_found(),
        Err(error) => observation_query_error(error),
    }
}

pub(super) async fn rejection_detail(
    State(gateway): State<Gateway>,
    Query(scope): Query<ProjectQuery>,
    Path(id): Path<String>,
) -> Response {
    match gateway
        .admin()
        .observation_rejection(&id, scope.project_id.as_deref())
        .await
    {
        Ok(Some(data)) => Json(serde_json::json!({ "data": data })).into_response(),
        Ok(None) => not_found(),
        Err(_) => observation_unavailable(),
    }
}

pub(super) async fn observation_events(
    State(gateway): State<Gateway>,
    Query(scope): Query<ProjectQuery>,
    Query(query): Query<EventQuery>,
) -> Response {
    let stream = match scope.project_id {
        Some(project) => gateway
            .admin()
            .project_observation_subscribe(query.after, project),
        None => gateway.admin().observation_subscribe(query.after),
    }
    .filter_map(|update| async move {
        let event = match update {
            ObservationUpdate::Change(observation) => Event::default()
                .event("observation")
                .id(observation.sequence.to_string())
                .data(serde_json::to_string(&observation).expect("ObservationEvent serializes")),
            ObservationUpdate::ResetRequired { snapshot_sequence } => {
                Event::default().event("reset_required").data(
                    serde_json::json!({
                        "reset_required": true,
                        "snapshot_sequence": snapshot_sequence,
                    })
                    .to_string(),
                )
            }
            ObservationUpdate::Event(_)
            | ObservationUpdate::LiveContent(_)
            | ObservationUpdate::LiveSnapshot { .. }
            | ObservationUpdate::LiveGap { .. }
            | ObservationUpdate::LiveFinished { .. } => return None,
        };
        Some(Ok::<_, Infallible>(event))
    });

    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

pub(super) async fn interaction_live(
    State(gateway): State<Gateway>,
    Query(scope): Query<ProjectQuery>,
    Path(id): Path<String>,
) -> Response {
    let stream = match gateway
        .admin()
        .observation_subscribe_live(id, scope.project_id.as_deref())
        .await
    {
        Ok(Some(stream)) => stream,
        Ok(None) => return not_found(),
        Err(error) => {
            tracing::warn!(%error, "live observation subscription failed");
            return observation_unavailable();
        }
    };
    let stream = stream.filter_map(|update| async move {
        let event = match update {
                ObservationUpdate::LiveContent(block) => Event::default()
                    .event("live_content")
                    .data(serde_json::to_string(&block).expect("LiveContentBlock serializes")),
                ObservationUpdate::LiveSnapshot { blocks } => Event::default()
                    .event("live_snapshot")
                    .data(serde_json::json!({ "blocks": blocks }).to_string()),
                ObservationUpdate::LiveGap { interaction_id, run_id, reason } => Event::default()
                    .event("live_gap")
                    .data(serde_json::json!({ "interaction_id": interaction_id, "run_id": run_id, "reason": reason }).to_string()),
                ObservationUpdate::LiveFinished { interaction_id, run_id } => Event::default()
                    .event("live_finished")
                    .data(serde_json::json!({ "interaction_id": interaction_id, "run_id": run_id }).to_string()),
                ObservationUpdate::Event(_)
                | ObservationUpdate::Change(_)
                | ObservationUpdate::ResetRequired { .. } => return None,
            };
            Some(Ok::<_, Infallible>(event))
        });

    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

pub(super) async fn observation_debug(State(gateway): State<Gateway>) -> Response {
    Json(serde_json::json!({ "data": gateway.admin().observation_debug() })).into_response()
}

pub(super) async fn clear_observation_debug(
    State(gateway): State<Gateway>,
    Query(scope): Query<ProjectQuery>,
) -> Response {
    if scope.project_id.is_some() {
        return observation_query_error(ObservationQueryError::InvalidFilter.into());
    }
    match gateway.admin().clear_observation_debug().await {
        Ok(data) => Json(serde_json::json!({ "data": data })).into_response(),
        Err(_) => observation_unavailable(),
    }
}

pub(super) async fn platform_error_list(
    State(gateway): State<Gateway>,
    Query(query): Query<PlatformErrorQuery>,
) -> Response {
    Json(serde_json::json!({ "data": gateway.admin().observation_platform_errors(query) }))
        .into_response()
}

pub(super) async fn platform_error_detail(
    State(gateway): State<Gateway>,
    Path(id): Path<String>,
) -> Response {
    match gateway.admin().observation_platform_error(&id) {
        Some(detail) => Json(serde_json::json!({ "data": detail })).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": "platform_error_not_found",
                "code": "platform_error_not_found",
            })),
        )
            .into_response(),
    }
}

pub(super) async fn issue_platform_error_bundle_ticket(
    State(gateway): State<Gateway>,
    Query(scope): Query<ProjectQuery>,
    Path(id): Path<String>,
    Json(input): Json<BundleTicketInput>,
) -> Response {
    issue_bundle_ticket(
        gateway,
        BundleResourceKind::PlatformOp,
        id,
        input.through_sequence,
        scope.project_id,
    )
    .await
}

pub(super) async fn clear_observation_history(
    State(gateway): State<Gateway>,
    Query(scope): Query<ProjectQuery>,
) -> Response {
    if scope.project_id.is_some() {
        return observation_query_error(ObservationQueryError::InvalidFilter.into());
    }
    match gateway.admin().clear_observation_history().await {
        Ok(data) => Json(serde_json::json!({ "data": data })).into_response(),
        Err(_) => observation_unavailable(),
    }
}

pub(super) async fn issue_interaction_bundle_ticket(
    State(gateway): State<Gateway>,
    Query(scope): Query<ProjectQuery>,
    Path(id): Path<String>,
    Json(input): Json<BundleTicketInput>,
) -> Response {
    issue_bundle_ticket(
        gateway,
        BundleResourceKind::Interaction,
        id,
        input.through_sequence,
        scope.project_id,
    )
    .await
}

pub(super) async fn issue_rejection_bundle_ticket(
    State(gateway): State<Gateway>,
    Query(scope): Query<ProjectQuery>,
    Path(id): Path<String>,
    Json(input): Json<BundleTicketInput>,
) -> Response {
    issue_bundle_ticket(
        gateway,
        BundleResourceKind::RejectedRequest,
        id,
        input.through_sequence,
        scope.project_id,
    )
    .await
}

async fn issue_bundle_ticket(
    gateway: Gateway,
    kind: BundleResourceKind,
    resource_id: String,
    through_sequence: Option<i64>,
    project: Option<String>,
) -> Response {
    let admin = gateway.admin();
    let request = BundleRequest {
        kind,
        resource_id,
        through_sequence,
    };
    let ticket = match project {
        Some(project) => {
            admin
                .issue_project_observation_bundle_ticket(request, &project)
                .await
        }
        None => admin
            .issue_observation_bundle_ticket(request)
            .await
            .map(Some),
    };
    let mut response = match ticket {
        Ok(Some(data)) => Json(serde_json::json!({ "data": data })).into_response(),
        Ok(None) => not_found(),
        Err(_) => bundle_unavailable(),
    };
    apply_download_safety_headers(response.headers_mut());
    response
}

pub(super) async fn consume_bundle_ticket(
    State(gateway): State<Gateway>,
    Query(scope): Query<ProjectQuery>,
    Path(ticket): Path<String>,
) -> Response {
    // The one-time URL identifies an immutable snapshot; it cannot be retargeted.
    if scope.project_id.is_some() {
        return bundle_unavailable();
    }
    let mut response = match gateway
        .admin()
        .consume_observation_bundle_ticket(&ticket)
        .await
    {
        Ok(stream) => {
            let mut response = Response::new(Body::from_stream(stream));
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/zip"),
            );
            response.headers_mut().insert(
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static(
                    "attachment; filename=\"stravia-observation-debug-bundle.zip\"",
                ),
            );
            response
        }
        Err(_) => bundle_unavailable(),
    };
    apply_download_safety_headers(response.headers_mut());
    response
}

pub(super) fn apply_download_safety_headers(headers: &mut HeaderMap) {
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
}

fn bundle_unavailable() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({
            "error": "bundle_unavailable",
            "code": "bundle_unavailable",
        })),
    )
        .into_response()
}

fn observation_query_error(error: anyhow::Error) -> Response {
    if let Some(error) = error.downcast_ref::<ObservationQueryError>() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": error.to_string(),
                "code": match error {
                    ObservationQueryError::InvalidEventPage => "invalid_observation_event_page",
                    ObservationQueryError::InvalidFilter => "invalid_observation_filter",
                    ObservationQueryError::InvalidContentIds => "invalid_observation_ids",
                    ObservationQueryError::IncompleteWindow | ObservationQueryError::InvalidWindow => {
                        "invalid_observation_window"
                    }
                },
            })),
        )
            .into_response();
    }
    observation_unavailable()
}

fn observation_unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({
            "error": "observation_unavailable",
            "code": "observation_unavailable",
        })),
    )
        .into_response()
}

fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({ "error": "not_found", "code": "not_found" })),
    )
        .into_response()
}
