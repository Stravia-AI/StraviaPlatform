use super::*;
use crate::operations::OperationRegistry;
use stravia_admin::GatewayAdminExt;
use stravia_api_contract::{
    Action, ErrorEnvelope, ExecutableTask, Guard, Idempotency, OperationMeta, Permission, TaskSpec,
};
use stravia_core::runtime_resources::{ResourceRange, ResourceSnapshot};
mod schema;
use super::plugin_output::scrub_report;
use schema::StatsData;
use stravia_admin::{
    ApiKeyAccess,
    identity::{AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef},
};

pub(super) fn operations() -> OperationRegistry {
    let mut registry = OperationRegistry::default();
    macro_rules! read {
        ($handler:ident, $id:literal, $group:literal, $command:literal, $resource:literal) => {{
            registry = registry.routes(utoipa_axum::routes!($handler)).expect($id);
            registry.operations.push(OperationMeta {
                operation_id: $id,
                command: &[$group, $command],
                permissions: &[Permission {
                    resource: $resource,
                    action: Action::Read,
                }],
                guard: Guard::Direct,
                secret_output: false,
                idempotency: Idempotency::Idempotent,
                timeout_hint_secs: None,
                response_mode: None,
                dry_run: false,
                sources: &[],
            });
        }};
    }
    read!(
        stats_overview,
        "stats_overview",
        "stats",
        "overview",
        "stats"
    );
    read!(
        runtime_resources,
        "stats_runtime_resources",
        "stats",
        "runtime-resources",
        "stats"
    );
    read!(stats_series, "stats_series", "stats", "series", "stats");
    read!(stats_by_model, "stats_models", "stats", "models", "stats");
    read!(
        stats_by_provider,
        "stats_providers",
        "stats",
        "providers",
        "stats"
    );
    read!(
        stats_by_worker,
        "stats_workers",
        "stats",
        "workers",
        "stats"
    );
    read!(
        stats_by_api_key,
        "stats_api_keys",
        "stats",
        "api-keys",
        "stats"
    );
    read!(
        stats_by_source,
        "stats_sources",
        "stats",
        "sources",
        "stats"
    );
    read!(
        stats_by_project,
        "stats_projects",
        "stats",
        "projects",
        "stats"
    );
    read!(get_status, "system_status", "system", "status", "status");
    read!(
        capabilities,
        "system_capabilities",
        "system",
        "capabilities",
        "capabilities"
    );
    read!(
        instance_window,
        "system_instance_window",
        "system",
        "instance-window",
        "instance_window"
    );
    registry.tasks.extend([
        TaskSpec::Executable(ExecutableTask {
            command: &["stats", "inspect-usage"],
            operations: &[
                "stats_overview",
                "stats_series",
                "stats_models",
                "stats_api_keys",
                "stats_sources",
            ],
        }),
        TaskSpec::Executable(ExecutableTask {
            command: &["stats", "compare-global"],
            operations: &["stats_projects", "stats_providers", "stats_workers"],
        }),
        TaskSpec::Executable(ExecutableTask {
            command: &["system", "inspect-instance"],
            operations: &[
                "system_status",
                "system_capabilities",
                "system_instance_window",
                "stats_runtime_resources",
            ],
        }),
    ]);
    registry
}

#[derive(serde::Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct GatewayStatus {
    status: &'static str,
    version: &'static str,
}

#[utoipa::path(get, path="/status", operation_id="system_status", summary="Show runtime status and version",
    responses((status=200, description="Current snapshot", body=GatewayStatus), (status="default", description="Request failed", body=ErrorEnvelope)))]
async fn get_status() -> Json<GatewayStatus> {
    Json(GatewayStatus {
        status: "running",
        version: env!("CARGO_PKG_VERSION"),
    })
}

#[derive(Clone)]
pub(super) struct CapabilityContext(pub Arc<dyn CapabilityProvider>, pub &'static str);

#[derive(Deserialize)]
struct PermissionQuery {
    project_id: Option<String>,
}

#[utoipa::path(get, path="/capabilities", operation_id="system_capabilities", summary="Show edition and enabled features",
    params(("project_id"=Option<String>,Query)),
    responses((status=200, description="Current snapshot", body=schema::CapabilitiesResponse), (status="default", description="Request failed", body=ErrorEnvelope)))]
async fn capabilities(
    Extension(CapabilityContext(provider, auth_mode)): Extension<CapabilityContext>,
    Extension(user): Extension<AdminPrincipal>,
    Extension(authorizer): Extension<Arc<dyn AdminAuthorizer>>,
    Query(query): Query<PermissionQuery>,
) -> impl IntoResponse {
    let project_id = query.project_id.as_deref();
    if project_id.is_some_and(|id| id.trim().is_empty()) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    use stravia_api_contract::session_permission as hint;
    let mut permissions = Vec::new();
    // 仅作界面提示；各请求仍按实际目标重新授权。
    for (name, kind, action, scope) in [
        (hint::PLATFORM_MANAGE, "platform", AdminAction::Write, None),
        (hint::PROJECT_WRITE, "project", AdminAction::Write, None),
        (hint::PROVIDER_MANAGE, "provider", AdminAction::Write, None),
        (
            hint::OBSERVATION_READ,
            "observation",
            AdminAction::Read,
            project_id,
        ),
        (hint::API_KEY_READ, "api_key", AdminAction::Read, project_id),
        (
            hint::OWN_API_KEY_READ,
            "own_api_key",
            AdminAction::Read,
            project_id,
        ),
    ] {
        if (scope.is_some() || user.project_scopes.is_none())
            && cli::allows_resource(
                &user,
                authorizer.as_ref(),
                action,
                &AdminResourceRef {
                    kind,
                    project_id: scope,
                    id: None,
                },
            )
            .await
        {
            permissions.push(name.to_string());
        }
    }
    let mut snapshot = provider.capabilities();
    if let Some(reason) = &mut snapshot.degraded_reason {
        scrub_report(reason);
    }
    let mut capabilities = snapshot.capabilities;
    capabilities.iter_mut().for_each(scrub_report);
    capabilities.sort();
    capabilities.dedup();
    Json(CapabilitiesResponse {
        edition: snapshot.edition,
        license_tier: snapshot.license_tier,
        license_status: snapshot.license_status,
        capabilities,
        degraded_reason: snapshot.degraded_reason,
        auth_mode: auth_mode.to_string(),
        permissions,
    })
    .into_response()
}

#[utoipa::path(get, path="/instance-window", operation_id="system_instance_window",
    extensions(("x-stravia-domain-errors" = json!(["instance_clock_anomaly", "instance_window_unavailable"]))),
    summary="Show rolling instance request quota (administrator only)",
    responses((status=200, description="Current snapshot", body=schema::WindowStatus), (status=503, description="Quota unavailable", body=ErrorEnvelope), (status="default", description="Request failed", body=ErrorEnvelope)))]
async fn instance_window(
    State(gateway): State<Gateway>,
    Extension(principal): Extension<stravia_admin::identity::AdminPrincipal>,
) -> axum::response::Response {
    if !principal.is_instance_admin() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut response = match gateway.instance_window_status().await {
        Ok(status) => Json(status).into_response(),
        Err(error) => crate::operations::ServerFailure::new(error.code())
            .response(StatusCode::SERVICE_UNAVAILABLE),
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
struct ResourceParams {
    #[serde(default)]
    #[param(inline, value_type = schema::ResourceRange, required = false)]
    range: ResourceRange,
}

#[derive(serde::Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct ResourcesResponse {
    #[schema(required, value_type = Option<schema::ResourceSnapshot>)]
    data: Option<ResourceSnapshot>,
}

#[utoipa::path(get, path="/stats/runtime-resources", operation_id="stats_runtime_resources", summary="Show runtime resources statistics",
    params(ResourceParams), responses((status=200, description="Current snapshot", body=ResourcesResponse), (status="default", description="Request failed", body=ErrorEnvelope)))]
async fn runtime_resources(
    State(gw): State<Gateway>,
    Query(params): Query<ResourceParams>,
) -> impl IntoResponse {
    let mut data = gw.runtime_resources(params.range);
    if let Some(snapshot) = &mut data {
        for value in [&mut snapshot.info.hostname, &mut snapshot.info.os]
            .into_iter()
            .flatten()
        {
            scrub_report(value);
        }
    }
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(ResourcesResponse { data }),
    )
}

pub(super) fn resolve_project_filter_param<'a>(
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

fn window_and_filter(
    start_at: Option<i64>,
    end_at: Option<i64>,
    provider_ids: Option<&str>,
    api_key_ids: Option<&str>,
    worker_ids: Option<&str>,
    project_id: Option<&str>,
    project_ids: Option<&str>,
) -> Result<(StatsWindow, StatsFilter), StatsQueryError> {
    let projects = resolve_project_filter_param(project_id, project_ids)?;
    let filter = StatsFilter::from_query_params(provider_ids, api_key_ids, worker_ids, projects)?;
    Ok((StatsWindow { start_at, end_at }, filter))
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
struct OverviewParams {
    start_at: Option<i64>,
    end_at: Option<i64>,
    provider_ids: Option<String>,
    api_key_ids: Option<String>,
    worker_ids: Option<String>,
    project_ids: Option<String>,
    project_id: Option<String>,
}

#[utoipa::path(get, path="/stats/overview", operation_id="stats_overview", summary="Show overview statistics",
    params(OverviewParams), responses((status=200, description="Current snapshot", body=StatsData<schema::StatsOverview>), (status="default", description="Request failed", body=ErrorEnvelope)))]
async fn stats_overview(
    State(gw): State<Gateway>,
    Query(params): Query<OverviewParams>,
) -> impl IntoResponse {
    let (window, filter) = match window_and_filter(
        params.start_at,
        params.end_at,
        params.provider_ids.as_deref(),
        params.api_key_ids.as_deref(),
        params.worker_ids.as_deref(),
        params.project_id.as_deref(),
        params.project_ids.as_deref(),
    ) {
        Ok(query) => query,
        Err(error) => return stats_error(error.into()),
    };
    match gw.admin().get_stats_overview(window, filter).await {
        Ok(v) => Json(StatsData { data: v }).into_response(),
        Err(e) => stats_window_error(e, window),
    }
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
struct SeriesParams {
    start_at: Option<i64>,
    end_at: Option<i64>,
    bucket: Option<i64>,
    provider_ids: Option<String>,
    api_key_ids: Option<String>,
    worker_ids: Option<String>,
    project_ids: Option<String>,
    project_id: Option<String>,
}

#[utoipa::path(get, path="/stats/series", operation_id="stats_series", summary="Show series statistics",
    params(SeriesParams), responses((status=200, description="Current snapshot", body=StatsData<Vec<schema::StatsSeries>>), (status="default", description="Request failed", body=ErrorEnvelope)))]
async fn stats_series(
    State(gw): State<Gateway>,
    Query(params): Query<SeriesParams>,
) -> impl IntoResponse {
    let (window, filter) = match window_and_filter(
        params.start_at,
        params.end_at,
        params.provider_ids.as_deref(),
        params.api_key_ids.as_deref(),
        params.worker_ids.as_deref(),
        params.project_id.as_deref(),
        params.project_ids.as_deref(),
    ) {
        Ok(query) => query,
        Err(error) => return stats_error(error.into()),
    };
    match gw
        .admin()
        .get_stats_series(window, filter, params.bucket)
        .await
    {
        Ok(v) => Json(StatsData { data: v }).into_response(),
        Err(e) => {
            if params.bucket.is_some()
                && window.validate().is_ok()
                && let Some(reason) = e.downcast_ref::<StatsQueryError>()
            {
                return crate::operations::reject_with(
                    StatusCode::BAD_REQUEST,
                    "invalid_stats_query",
                    &reason.to_string(),
                    serde_json::json!({
                        "hint": super::STATS_BUCKET, "suggested": {"bucket":StatsWindow::BASE_BUCKET_MS / 1000}
                    }),
                );
            }
            stats_window_error(e, window)
        }
    }
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
struct ModelStatsParams {
    start_at: Option<i64>,
    end_at: Option<i64>,
    provider_ids: Option<String>,
    api_key_ids: Option<String>,
    worker_ids: Option<String>,
    project_ids: Option<String>,
    project_id: Option<String>,
    #[param(inline, value_type = Option<schema::StatsGroupBy>)]
    group_by: Option<String>,
}

#[utoipa::path(get, path="/stats/models", operation_id="stats_models", summary="Show models statistics",
    params(ModelStatsParams), responses((status=200, description="Current snapshot", body=StatsData<Vec<schema::ModelStats>>), (status="default", description="Request failed", body=ErrorEnvelope)))]
async fn stats_by_model(
    State(gw): State<Gateway>,
    Query(params): Query<ModelStatsParams>,
) -> impl IntoResponse {
    let (window, filter) = match window_and_filter(
        params.start_at,
        params.end_at,
        params.provider_ids.as_deref(),
        params.api_key_ids.as_deref(),
        params.worker_ids.as_deref(),
        params.project_id.as_deref(),
        params.project_ids.as_deref(),
    ) {
        Ok(query) => query,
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
        Ok(mut data) => {
            for row in &mut data {
                scrub_report(&mut row.model);
                if let Some(label) = &mut row.model_id {
                    scrub_report(label);
                }
                if let Some(label) = &mut row.canonical_id {
                    scrub_report(label);
                }
                for item in &mut row.variants {
                    scrub_report(&mut item.provider_id);
                    scrub_report(&mut item.provider);
                    scrub_report(&mut item.upstream_model);
                }
            }
            Json(StatsData { data }).into_response()
        }
        Err(e) => stats_window_error(e, window),
    }
}

#[utoipa::path(get, path="/stats/providers", operation_id="stats_providers", summary="Show providers statistics",
    params(("start_at"=Option<i64>, Query), ("end_at"=Option<i64>, Query)), responses((status=200, description="Current snapshot", body=StatsData<Vec<schema::ProviderStats>>), (status="default", description="Request failed", body=ErrorEnvelope)))]
async fn stats_by_provider(
    State(gw): State<Gateway>,
    Query(window): Query<StatsWindow>,
) -> impl IntoResponse {
    match gw.admin().get_stats_by_provider(window).await {
        Ok(mut data) => {
            for row in &mut data {
                scrub_report(&mut row.provider);
                if let Some(label) = &mut row.provider_id {
                    scrub_report(label);
                }
            }
            Json(StatsData { data }).into_response()
        }
        Err(e) => stats_window_error(e, window),
    }
}

#[utoipa::path(get, path="/stats/workers", operation_id="stats_workers", summary="Show workers statistics",
    params(("start_at"=Option<i64>, Query), ("end_at"=Option<i64>, Query)), responses((status=200, description="Current snapshot", body=StatsData<Vec<schema::WorkerStats>>), (status="default", description="Request failed", body=ErrorEnvelope)))]
async fn stats_by_worker(
    State(gw): State<Gateway>,
    Query(window): Query<StatsWindow>,
) -> impl IntoResponse {
    match gw.admin().get_stats_by_worker(window).await {
        Ok(mut data) => {
            for row in &mut data {
                scrub_report(&mut row.worker_name);
                if let Some(label) = &mut row.worker_id {
                    scrub_report(label);
                }
            }
            Json(StatsData { data }).into_response()
        }
        Err(e) => stats_window_error(e, window),
    }
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
struct SubjectStatsParams {
    start_at: Option<i64>,
    end_at: Option<i64>,
    project_id: Option<String>,
}

#[utoipa::path(get, path="/stats/api-keys", operation_id="stats_api_keys", summary="Show api keys statistics",
    params(SubjectStatsParams), responses((status=200, description="Current snapshot", body=StatsData<Vec<schema::ApiKeyStats>>), (status="default", description="Request failed", body=ErrorEnvelope)))]
async fn stats_by_api_key(
    State(gw): State<Gateway>,
    Extension(user): Extension<AdminPrincipal>,
    Extension(authorizer): Extension<Arc<dyn AdminAuthorizer>>,
    Query(params): Query<SubjectStatsParams>,
) -> impl IntoResponse {
    let (window, id, access) = match params.authorized_window(&user, authorizer.as_ref()).await {
        Ok(v) => v,
        Err(response) => return response,
    };
    match gw.admin().get_stats_by_api_key(window, id).await {
        Ok(mut data) => {
            data.retain(|row| access.includes(&user, row.owner_user_id.as_deref()));
            for row in &mut data {
                scrub_report(&mut row.api_key_id);
                scrub_report(&mut row.api_key_name);
                if let Some(label) = &mut row.owner_user_id {
                    scrub_report(label);
                }
            }
            Json(StatsData { data }).into_response()
        }
        Err(e) => stats_window_error(e, window),
    }
}

impl SubjectStatsParams {
    async fn authorized_window(
        &self,
        user: &AdminPrincipal,
        authorizer: &dyn AdminAuthorizer,
    ) -> Result<(StatsWindow, Option<&str>, ApiKeyAccess), axum::response::Response> {
        let id = self.project_id.as_deref();
        if id.is_some_and(|id| id.is_empty() || id.contains(',')) {
            return Err(stats_error(
                StatsQueryError("expected one project_id").into(),
            ));
        }
        let access = ApiKeyAccess::authorize(user, authorizer, AdminAction::Read, id, None)
            .await
            .map_err(|denied| err(denied.into()))?;
        Ok((
            StatsWindow {
                start_at: self.start_at,
                end_at: self.end_at,
            },
            id,
            access,
        ))
    }
}

#[utoipa::path(get, path="/stats/sources", operation_id="stats_sources", summary="Show sources statistics",
    params(SubjectStatsParams), responses((status=200, description="Current snapshot", body=StatsData<Vec<schema::UsageSourceStats>>), (status="default", description="Request failed", body=ErrorEnvelope)))]
async fn stats_by_source(
    State(gw): State<Gateway>,
    Extension(user): Extension<AdminPrincipal>,
    Extension(authorizer): Extension<Arc<dyn AdminAuthorizer>>,
    Query(params): Query<SubjectStatsParams>,
) -> impl IntoResponse {
    let (window, id, access) = match params.authorized_window(&user, authorizer.as_ref()).await {
        Ok(v) => v,
        Err(response) => return response,
    };
    match gw.admin().get_stats_by_source(window, id).await {
        Ok(mut data) => {
            data.retain(|row| {
                access.includes(&user, row.owner_user_id.as_deref())
                    && (access == ApiKeyAccess::All || row.usage_source != "shared_key")
            });
            for row in &mut data {
                scrub_report(&mut row.usage_source);
                if let Some(label) = &mut row.owner_user_id {
                    scrub_report(label);
                }
            }
            Json(StatsData { data }).into_response()
        }
        Err(e) => stats_window_error(e, window),
    }
}

#[utoipa::path(get, path="/stats/projects", operation_id="stats_projects", summary="Show projects statistics",
    params(("start_at"=Option<i64>, Query), ("end_at"=Option<i64>, Query)), responses((status=200, description="Current snapshot", body=StatsData<Vec<schema::ProjectStats>>), (status="default", description="Request failed", body=ErrorEnvelope)))]
async fn stats_by_project(
    State(gw): State<Gateway>,
    Query(window): Query<StatsWindow>,
) -> impl IntoResponse {
    match gw.admin().get_stats_by_project(window).await {
        Ok(mut data) => {
            for row in &mut data {
                scrub_report(&mut row.project_id);
                scrub_report(&mut row.project_name);
            }
            Json(StatsData { data }).into_response()
        }
        Err(e) => stats_window_error(e, window),
    }
}

fn stats_window_error(error: anyhow::Error, window: StatsWindow) -> axum::response::Response {
    if let Err(reason) = window.validate()
        && error.is::<StatsQueryError>()
    {
        const STEP: i64 = StatsWindow::BASE_BUCKET_MS;
        // 在桶编号上取最近边界，给缺失或逆序的另一端至少留一个完整桶。
        let nearest = |t: i64| t.saturating_add(STEP / 2) / STEP;
        let end = window.end_at.map(nearest);
        let start = window
            .start_at
            .map(nearest)
            .unwrap_or_else(|| end.unwrap_or(2) - 1)
            .clamp(1, i64::MAX / STEP - 1);
        let end = end.unwrap_or(start + 1).max(start + 1);
        return crate::operations::reject_with(
            StatusCode::BAD_REQUEST,
            "invalid_stats_query",
            &reason.to_string(),
            serde_json::json!({
                "hint": super::STATS_WINDOW, "alignment_ms": STEP,
                "suggested": {"start_at": start * STEP, "end_at": end * STEP}
            }),
        );
    }
    stats_error(error)
}

fn stats_error(error: anyhow::Error) -> axum::response::Response {
    if let Some(error) = error.downcast_ref::<StatsQueryError>() {
        return crate::operations::reject(
            StatusCode::BAD_REQUEST,
            "invalid_stats_query",
            &error.to_string(),
        );
    }
    tracing::warn!("usage statistics query failed");
    crate::operations::ServerFailure::new("stats_query_failed")
        .response(StatusCode::INTERNAL_SERVER_ERROR)
}
