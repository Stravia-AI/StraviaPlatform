use super::*;
use crate::operations::OperationRegistry;
use axum::response::Response;
use stravia_admin::{
    GatewayAdminExt, RouteEdit, RouteSnapshot,
    identity::{AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef},
};
use stravia_api_contract::{
    Action, CandidateSource, ErrorEnvelope, Guard, Idempotency, OperationMeta, Permission,
};
use utoipa_axum::routes;
mod schema;
use schema::*;

pub(super) fn operations() -> OperationRegistry {
    const ROUTE: CandidateSource = CandidateSource {
        parameter: "route_id",
        operation_id: "route_list",
        pointer: "/data/items",
    };
    const TARGET: CandidateSource = CandidateSource {
        parameter: "target_id",
        operation_id: "route_get",
        pointer: "/data/targets",
    };
    const READ: &[Permission] = &[Permission {
        resource: "route",
        action: Action::Read,
    }];
    const WRITE: &[Permission] = &[Permission {
        resource: "route",
        action: Action::Write,
    }];
    const EDIT: &[Permission] = &[
        WRITE[0],
        Permission {
            resource: "provider_model",
            action: Action::Write,
        },
    ];
    const DELETE: &[Permission] = &[Permission {
        resource: "route",
        action: Action::Delete,
    }];
    const UNBIND: &[Permission] = &[WRITE[0], DELETE[0]];
    let mut registry = OperationRegistry::default()
        .routes(routes!(list_models_handler, create_model_handler))
        .and_then(|r| {
            r.routes(routes!(
                get_model_handler,
                update_model_handler,
                delete_model_handler
            ))
        })
        .and_then(|r| r.routes(routes!(get_model_target_statuses_handler)))
        .and_then(|r| r.routes(routes!(bind_route_handler)))
        .and_then(|r| r.routes(routes!(bind_routes_handler)))
        .and_then(|r| r.routes(routes!(unbind_route_handler)))
        .and_then(|r| r.routes(routes!(reset_target_thinking_mapping_handler)))
        .and_then(|r| r.routes(routes!(regenerate_target_thinking_map_handler)))
        .and_then(|r| r.routes(routes!(reset_target_group_thinking_mapping_handler)))
        .and_then(|r| r.routes(routes!(regenerate_target_group_thinking_map_handler)))
        .expect("invalid route operations");
    let operation =
        |operation_id, command, permissions, sources, guard, idempotency| OperationMeta {
            operation_id,
            command,
            permissions,
            sources,
            guard,
            idempotency,
            timeout_hint_secs: None,
            response_mode: None,
            dry_run: false,
            secret_output: false,
        };
    registry.operations = vec![
        operation(
            "route_list",
            &["route", "list"],
            READ,
            &[],
            Guard::Direct,
            Idempotency::Idempotent,
        ),
        operation(
            "route_create",
            &["route", "create"],
            EDIT,
            &[],
            Guard::Confirm,
            Idempotency::None,
        ),
        operation(
            "route_get",
            &["route", "get"],
            READ,
            &[ROUTE],
            Guard::Direct,
            Idempotency::Idempotent,
        ),
        operation(
            "route_target_statuses",
            &["route", "target-statuses"],
            READ,
            &[ROUTE],
            Guard::Direct,
            Idempotency::Idempotent,
        ),
        operation(
            "route_bind",
            &["route", "bind"],
            WRITE,
            &[],
            Guard::Confirm,
            Idempotency::None,
        ),
        operation(
            "route_bind_batch",
            &["route", "bind-batch"],
            WRITE,
            &[],
            Guard::Confirm,
            Idempotency::None,
        ),
        operation(
            "route_unbind",
            &["route", "unbind"],
            UNBIND,
            &[],
            Guard::Confirm,
            Idempotency::None,
        ),
        operation(
            "route_update",
            &["route", "update"],
            EDIT,
            &[ROUTE],
            Guard::Confirm,
            Idempotency::None,
        ),
        operation(
            "route_delete",
            &["route", "delete"],
            DELETE,
            &[ROUTE],
            Guard::Confirm,
            Idempotency::Idempotent,
        ),
        operation(
            "route_reset_target_thinking",
            &["route", "reset-target-thinking"],
            WRITE,
            &[ROUTE, TARGET],
            Guard::Confirm,
            Idempotency::None,
        ),
        operation(
            "route_regenerate_target_thinking",
            &["route", "regenerate-target-thinking"],
            WRITE,
            &[ROUTE, TARGET],
            Guard::Confirm,
            Idempotency::None,
        ),
        operation(
            "route_reset_group_thinking",
            &["route", "reset-group-thinking"],
            WRITE,
            &[ROUTE],
            Guard::Confirm,
            Idempotency::None,
        ),
        operation(
            "route_regenerate_group_thinking",
            &["route", "regenerate-group-thinking"],
            WRITE,
            &[ROUTE],
            Guard::Confirm,
            Idempotency::None,
        ),
    ];
    registry
}

type Access = (
    Extension<AdminPrincipal>,
    Extension<Arc<dyn AdminAuthorizer>>,
);
async fn authorize(
    (Extension(user), Extension(auth)): &Access,
    action: AdminAction,
    id: Option<&str>,
) -> anyhow::Result<()> {
    if user.project_scopes.is_some() {
        return Err(stravia_admin::identity::AuthorizationDenied::forbidden(
            "forbidden",
            "Global access required",
        )
        .into());
    }
    auth.authorize(user, action, &AdminResourceRef::new("route", id))
        .await?;
    Ok(())
}

async fn authorize_snapshots(
    (Extension(user), Extension(auth)): &Access,
    snapshots: &[RouteSnapshot],
) -> anyhow::Result<()> {
    let mut checked = std::collections::HashSet::new();
    for snapshot in snapshots {
        let id = snapshot.provider_id.as_str();
        if checked.insert(id) {
            auth.authorize(
                user,
                AdminAction::Write,
                &AdminResourceRef::new("provider_model", Some(id)),
            )
            .await?;
            let path = format!("/providers/{id}/models");
            auth.authorize(
                user,
                AdminAction::Write,
                &AdminResourceRef::new("http_route", Some(&path)),
            )
            .await?;
        }
    }
    Ok(())
}

fn page<T: serde::Serialize>(result: anyhow::Result<Vec<T>>) -> Response {
    match result {
        Ok(items) => {
            Json(serde_json::json!({"data":{"total":items.len(),"items":items}})).into_response()
        }
        Err(e) => err(e),
    }
}

fn written<T: serde::Serialize>(result: anyhow::Result<T>) -> Response {
    #[derive(serde::Serialize)]
    struct Data<T> {
        data: T,
    }
    match result {
        Ok(data) => match serde_json::to_vec(&Data { data }) {
            Ok(bytes) => ([(header::CONTENT_TYPE, "application/json")], bytes).into_response(),
            Err(e) => err(anyhow::Error::new(e).context(stravia_admin::OperationCommitted)),
        },
        Err(e) => err(e),
    }
}

fn enabled() -> bool {
    true
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CreateInput {
    #[serde(default = "enabled")]
    is_enabled: bool,
    #[serde(default)]
    snapshots: Vec<RouteSnapshot>,
    #[serde(flatten)]
    route: CreateRoute,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PatchInput {
    #[serde(default)]
    snapshots: Vec<RouteSnapshot>,
    #[serde(flatten)]
    route: UpdateRoute,
}
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ResetRouteLevel {
    #[schema(value_type = RouteLevel)]
    level: stravia_runtime_contract::thinking::ThinkingLevel,
}
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct RouteBindings {
    #[schema(value_type = Vec<RouteBindInput>, min_items = 1, max_items = 1024)]
    items: Vec<BindRouteInput>,
}

const ROUTE_BINDING_ERRORS: &[&str] = &[
    "ROUTE_BIND_FAILED",
    "ROUTE_PURPOSE_UNCONFIGURED",
    "ROUTE_PURPOSE_UNREGISTERED",
    "ROUTE_PURPOSE_MISMATCH",
    "ROUTE_SPACE_MISMATCH",
    "PROVIDER_MODEL_NOT_FOUND",
    "PROVIDER_MODEL_UNAVAILABLE",
    "WORKER_NOT_FOUND",
    "WORKER_MODEL_NOT_FOUND",
    "WORKER_MODEL_UNAVAILABLE",
];
const ROUTE_BIND_BATCH_ERRORS: &[&str] = &[
    "BATCH_BIND_INVALID_SIZE",
    "BATCH_BIND_REFRESH_FAILED",
    "ROUTE_BIND_FAILED",
    "PROVIDER_MODEL_NOT_FOUND",
    "PROVIDER_NOT_FOUND",
];

#[utoipa::path(get,path="/models",operation_id="route_list",tag="route",
responses((status=200,description="List routes",body=RoutesResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn list_models_handler(access: Access, State(gw): State<Gateway>) -> Response {
    if let Err(e) = authorize(&access, AdminAction::Read, None).await {
        return err(e);
    }
    page(gw.admin().list_models().await)
}

#[utoipa::path(post,path="/models",operation_id="route_create",
    extensions(("x-stravia-domain-errors" = json!(ROUTE_BINDING_ERRORS))),
    tag="route",
request_body=NewRoute,
responses((status=200,description="Create route",body=RouteResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn create_model_handler(
    access: Access,
    State(gw): State<Gateway>,
    Json(input): Json<CreateInput>,
) -> Response {
    if let Err(e) = authorize(
        &access,
        AdminAction::Write,
        Some(input.route.model_id.as_str()),
    )
    .await
    {
        return err(e);
    }
    if let Err(e) = authorize_snapshots(&access, &input.snapshots).await {
        return err(e);
    }
    written(
        gw.admin()
            .edit_route(
                RouteEdit::Create {
                    input: input.route,
                    is_enabled: input.is_enabled,
                },
                input.snapshots,
            )
            .await,
    )
}

#[utoipa::path(get,path="/models/{route_id}",operation_id="route_get",tag="route",
params(("route_id"=String,Path,description="Case-sensitive public model_id sent by clients, not the internal model_record_id.")),
responses((status=200,description="Get route",body=RouteResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn get_model_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(route_id): Path<String>,
) -> Response {
    if let Err(e) = authorize(&access, AdminAction::Read, Some(route_id.as_str())).await {
        return err(e);
    }
    match gw.admin().get_model(&route_id).await {
        Ok(route) => Json(serde_json::json!({"data":route})).into_response(),
        Err(e) => err(e),
    }
}

#[utoipa::path(get,path="/models/{route_id}/target-statuses",operation_id="route_target_statuses",tag="route",
params(("route_id"=String,Path,description="Case-sensitive public model_id sent by clients, not the internal model_record_id.")),
responses((status=200,description="Target statuses route",body=TargetStatuses),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn get_model_target_statuses_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(route_id): Path<String>,
) -> Response {
    if let Err(e) = authorize(&access, AdminAction::Read, Some(route_id.as_str())).await {
        return err(e);
    }
    page(gw.admin().get_model_target_statuses(&route_id).await)
}

#[utoipa::path(post,path="/models/actions/bind",operation_id="route_bind",
    extensions(("x-stravia-domain-errors" = json!(ROUTE_BINDING_ERRORS))),
    tag="route",
request_body=RouteBindInput,
responses((status=200,description="Bind route",body=RouteResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn bind_route_handler(
    access: Access,
    State(gw): State<Gateway>,
    Json(input): Json<BindRouteInput>,
) -> Response {
    if let Err(e) = authorize(&access, AdminAction::Write, None).await {
        return err(e);
    }
    written(gw.admin().bind_route(input).await)
}

#[utoipa::path(post,path="/models/actions/bind-batch",operation_id="route_bind_batch",
    extensions(("x-stravia-domain-errors" = json!(ROUTE_BIND_BATCH_ERRORS))),
    tag="route",
request_body=RouteBindings,
responses((status=204,description="Bind batch route"),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn bind_routes_handler(
    access: Access,
    State(gw): State<Gateway>,
    Json(input): Json<RouteBindings>,
) -> Response {
    if let Err(e) = authorize(&access, AdminAction::Write, None).await {
        return err(e);
    }
    match gw.admin().bind_routes(input.items).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => err(e),
    }
}

#[utoipa::path(post,path="/models/actions/unbind",operation_id="route_unbind",tag="route",
request_body=RouteUnbindInput,
responses((status=200,description="Unbind route",body=UnbindResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn unbind_route_handler(
    access: Access,
    State(gw): State<Gateway>,
    Json(input): Json<UnbindRouteInput>,
) -> Response {
    if let Err(e) = authorize(&access, AdminAction::Write, None).await {
        return err(e);
    }
    if let Err(e) = authorize(&access, AdminAction::Delete, None).await {
        return err(e);
    }
    written(gw.admin().unbind_route(input).await)
}

#[utoipa::path(patch,path="/models/{route_id}",operation_id="route_update",
    extensions(("x-stravia-domain-errors" = json!(ROUTE_BINDING_ERRORS))),
    tag="route",
params(("route_id"=String,Path,description="Case-sensitive public model_id sent by clients, not the internal model_record_id.")),
request_body=RoutePatch,
responses((status=200,description="Update route",body=RouteResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn update_model_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(route_id): Path<String>,
    Json(input): Json<PatchInput>,
) -> Response {
    if let Err(e) = authorize(&access, AdminAction::Write, Some(route_id.as_str())).await {
        return err(e);
    }
    if let Err(e) = authorize_snapshots(&access, &input.snapshots).await {
        return err(e);
    }
    written(
        gw.admin()
            .edit_route(
                RouteEdit::Update {
                    route_id,
                    input: input.route,
                },
                input.snapshots,
            )
            .await,
    )
}

#[utoipa::path(delete,path="/models/{route_id}",operation_id="route_delete",tag="route",
params(("route_id"=String,Path,description="Case-sensitive public model_id sent by clients, not the internal model_record_id.")),
responses((status=204,description="Delete route"),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn delete_model_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(route_id): Path<String>,
) -> Response {
    if let Err(e) = authorize(&access, AdminAction::Delete, Some(route_id.as_str())).await {
        return err(e);
    }
    match gw.admin().delete_model(&route_id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => err(e),
    }
}

#[utoipa::path(post,path="/models/{route_id}/targets/{target_id}/thinking-map/reset",operation_id="route_reset_target_thinking",tag="route",
params(("route_id"=String,Path,description="Case-sensitive public model_id sent by clients, not the internal model_record_id."),("target_id"=String,Path,description="Persisted target ID belonging to this route.")),
request_body=ResetRouteLevel,
responses((status=200,description="Reset target thinking route",body=RouteResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn reset_target_thinking_mapping_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path((route_id, target_id)): Path<(String, String)>,
    Json(input): Json<ResetRouteLevel>,
) -> Response {
    if let Err(e) = authorize(&access, AdminAction::Write, Some(route_id.as_str())).await {
        return err(e);
    }
    written(
        gw.admin()
            .reset_target_thinking_mapping(&route_id, &target_id, input.level)
            .await,
    )
}

#[utoipa::path(post,path="/models/{route_id}/targets/{target_id}/thinking-map/regenerate",operation_id="route_regenerate_target_thinking",tag="route",
params(("route_id"=String,Path,description="Case-sensitive public model_id sent by clients, not the internal model_record_id."),("target_id"=String,Path,description="Persisted target ID belonging to this route.")),
responses((status=200,description="Regenerate target thinking route",body=RouteResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn regenerate_target_thinking_map_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path((route_id, target_id)): Path<(String, String)>,
) -> Response {
    if let Err(e) = authorize(&access, AdminAction::Write, Some(route_id.as_str())).await {
        return err(e);
    }
    written(
        gw.admin()
            .regenerate_target_thinking_map(&route_id, &target_id)
            .await,
    )
}

#[utoipa::path(post,path="/models/{route_id}/target-groups/thinking-map/reset",operation_id="route_reset_group_thinking",tag="route",
params(("route_id"=String,Path,description="Case-sensitive public model_id sent by clients, not the internal model_record_id.")),
request_body=ResetGroupLevel,
responses((status=200,description="Reset group thinking route",body=RouteResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn reset_target_group_thinking_mapping_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(route_id): Path<String>,
    Json(input): Json<TargetGroupThinkingResetInput>,
) -> Response {
    if let Err(e) = authorize(&access, AdminAction::Write, Some(route_id.as_str())).await {
        return err(e);
    }
    written(
        gw.admin()
            .reset_target_group_thinking_mapping(&route_id, input)
            .await,
    )
}

#[utoipa::path(post,path="/models/{route_id}/target-groups/thinking-map/regenerate",operation_id="route_regenerate_group_thinking",tag="route",
params(("route_id"=String,Path,description="Case-sensitive public model_id sent by clients, not the internal model_record_id.")),
request_body=RegenerateGroup,
responses((status=200,description="Regenerate group thinking route",body=RouteResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn regenerate_target_group_thinking_map_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(route_id): Path<String>,
    Json(input): Json<TargetGroupThinkingRegenerateInput>,
) -> Response {
    if let Err(e) = authorize(&access, AdminAction::Write, Some(route_id.as_str())).await {
        return err(e);
    }
    written(
        gw.admin()
            .regenerate_target_group_thinking_map(&route_id, input)
            .await,
    )
}
