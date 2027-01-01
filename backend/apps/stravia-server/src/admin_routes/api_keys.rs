use super::account_preferences::schema::UserRpmResult;
use super::*;
use stravia_admin::GatewayAdminExt;
use stravia_admin::identity::{
    AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef, cli::CliError,
};

use super::projects::schema::SpendResult;
use crate::operations::OperationRegistry;
use stravia_api_contract::{
    API_KEY_REVEAL, Action, CandidateSource, ErrorEnvelope, Guard, Idempotency, OperationMeta,
    Permission,
};
use utoipa_axum::routes;
mod schema;
use schema::*;

pub(super) fn operations() -> OperationRegistry {
    const PROJECT: CandidateSource = CandidateSource {
        parameter: "project_id",
        operation_id: "project_list",
        pointer: "/data/items",
    };
    const KEY: CandidateSource = CandidateSource {
        parameter: "api_key_id",
        operation_id: "api_key_list",
        pointer: "/data/items",
    };
    let mut registry = OperationRegistry::default()
        .routes(routes!(list_api_keys_handler, create_api_key_handler))
        .and_then(|r| {
            r.routes(routes!(
                get_api_key_handler,
                update_api_key_handler,
                delete_api_key_handler
            ))
        })
        .and_then(|r| r.routes(routes!(rotate_api_key_handler)))
        .and_then(|r| r.routes(routes!(rebind_api_key_handler)))
        .and_then(|r| r.routes(routes!(reveal_api_key_handler)))
        .and_then(|r| r.routes(routes!(reset_api_key_spend_handler)))
        .expect("invalid API key routes");
    registry.operations = vec![
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "api_key_list",
            command: &["api-key", "list"],
            permissions: &[Permission {
                resource: "api_key",
                action: Action::Read,
            }],
            guard: Guard::Direct,
            secret_output: false,
            idempotency: Idempotency::Idempotent,
            dry_run: false,
            sources: &[PROJECT],
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "api_key_create",
            command: &["api-key", "create"],
            permissions: &[
                Permission {
                    resource: "api_key",
                    action: Action::Write,
                },
                Permission {
                    resource: "shared_api_key",
                    action: Action::ManageSecurity,
                },
            ],
            guard: Guard::Confirm,
            secret_output: true,
            idempotency: Idempotency::None,
            dry_run: false,
            sources: &[PROJECT],
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "api_key_get",
            command: &["api-key", "get"],
            permissions: &[Permission {
                resource: "api_key",
                action: Action::Read,
            }],
            guard: Guard::Direct,
            secret_output: false,
            idempotency: Idempotency::Idempotent,
            dry_run: false,
            sources: &[PROJECT, KEY],
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "api_key_update",
            command: &["api-key", "update"],
            permissions: &[
                Permission {
                    resource: "api_key",
                    action: Action::Write,
                },
                Permission {
                    resource: "shared_api_key",
                    action: Action::ManageSecurity,
                },
            ],
            guard: Guard::Confirm,
            secret_output: false,
            idempotency: Idempotency::Idempotent,
            dry_run: false,
            sources: &[PROJECT, KEY],
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "api_key_delete",
            command: &["api-key", "delete"],
            permissions: &[
                Permission {
                    resource: "api_key",
                    action: Action::Delete,
                },
                Permission {
                    resource: "shared_api_key",
                    action: Action::ManageSecurity,
                },
            ],
            guard: Guard::Confirm,
            secret_output: false,
            idempotency: Idempotency::Idempotent,
            dry_run: false,
            sources: &[PROJECT, KEY],
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "api_key_rotate",
            command: &["api-key", "rotate"],
            permissions: &[
                Permission {
                    resource: "api_key",
                    action: Action::Write,
                },
                Permission {
                    resource: "shared_api_key",
                    action: Action::ManageSecurity,
                },
            ],
            guard: Guard::Confirm,
            secret_output: true,
            idempotency: Idempotency::None,
            dry_run: false,
            sources: &[PROJECT, KEY],
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "api_key_rebind",
            command: &["api-key", "rebind"],
            permissions: &[
                Permission {
                    resource: "api_key",
                    action: Action::Write,
                },
                Permission {
                    resource: "shared_api_key",
                    action: Action::ManageSecurity,
                },
            ],
            guard: Guard::Confirm,
            secret_output: false,
            idempotency: Idempotency::None,
            dry_run: false,
            sources: &[KEY],
        },
        OperationMeta {
            sources: &[PROJECT, KEY],
            ..API_KEY_REVEAL
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "api_key_reset_spend",
            command: &["api-key", "reset-spend"],
            permissions: &[
                Permission {
                    resource: "api_key",
                    action: Action::Write,
                },
                Permission {
                    resource: "shared_api_key",
                    action: Action::ManageSecurity,
                },
            ],
            guard: Guard::Confirm,
            secret_output: false,
            idempotency: Idempotency::None,
            dry_run: false,
            sources: &[PROJECT, KEY],
        },
    ];
    registry
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct ListApiKeysQuery {
    pub project_id: Option<String>,
    pub search: Option<String>,
    pub limit: Option<u32>,
    #[serde(default)]
    pub offset: u32,
}

/// GET /user-quota/rpm 只读取登录用户的上限，不接受目标用户参数。
#[utoipa::path(get,path="/user-quota/rpm",operation_id="user_quota_rpm_get",tag="account",
responses((status=200,description="quota rpm",body=UserRpmResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn get_user_rpm(
    State(gw): State<Gateway>,
    Extension(principal): Extension<AdminPrincipal>,
) -> impl IntoResponse {
    match gw.admin().user_rpm_limit(&principal).await {
        Ok(limit) => Json(serde_json::json!({"data": {"rpm_limit": limit}})).into_response(),
        Err(e) => err(e),
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct UserRpmInput {
    #[schema(required, minimum = 1)]
    // 缺字段不能等价于显式 null（解除上限）。
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    rpm_limit: Option<i32>,
}

/// PUT /user-quota/rpm 接收正整数或显式 null，缺少全局安全管理权限时返回 403。
#[utoipa::path(put,path="/user-quota/rpm",operation_id="user_quota_rpm_update",tag="account",request_body=UserRpmInput,
responses((status=200,description="quota set-rpm",body=UserRpmResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn put_user_rpm(
    State(gw): State<Gateway>,
    Extension(principal): Extension<AdminPrincipal>,
    Extension(authorizer): Extension<Arc<dyn AdminAuthorizer>>,
    Json(input): Json<UserRpmInput>,
) -> impl IntoResponse {
    match gw
        .admin()
        .set_user_rpm_limit(&principal, authorizer.as_ref(), input.rpm_limit)
        .await
    {
        Ok(()) => Json(serde_json::json!({"data": {"rpm_limit": input.rpm_limit}})).into_response(),
        Err(e) => err(e),
    }
}

use stravia_admin::ApiKeyAccess;

async fn key_read_access(
    principal: &AdminPrincipal,
    authorizer: &dyn AdminAuthorizer,
    project: &str,
    key: Option<&str>,
) -> Option<ApiKeyAccess> {
    if !cli::allows_resource(
        principal,
        authorizer,
        AdminAction::Read,
        &AdminResourceRef::project_scoped("project", Some(project), project),
    )
    .await
    {
        return None;
    }
    ApiKeyAccess::authorize(principal, authorizer, AdminAction::Read, Some(project), key)
        .await
        .ok()
}

// ── API Keys ──

#[utoipa::path(get,path="/api-keys",operation_id="api_key_list",tag="api-key",params(("project_id"=Option<String>,Query),("search"=Option<String>,Query),("limit"=Option<u32>,Query),("offset"=Option<u32>,Query)),responses((status=200,description="List API keys",body=KeyListResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn list_api_keys_handler(
    State(gw): State<Gateway>,
    Extension(principal): Extension<AdminPrincipal>,
    Extension(authorizer): Extension<Arc<dyn AdminAuthorizer>>,
    Query(query): Query<ListApiKeysQuery>,
) -> impl IntoResponse {
    let project = query.project_id.as_deref().map(str::trim);
    let mut allowed = std::collections::HashMap::new();
    if let Some(id) = project {
        let access = key_read_access(&principal, authorizer.as_ref(), id, None).await;
        if access.is_none() {
            return cli::failure(CliError::Forbidden);
        }
        allowed.insert(id.to_owned(), access);
    }
    if project.is_none() && principal.project_scopes.as_ref().is_some_and(Vec::is_empty) {
        return Json(serde_json::json!({"data":{"items":[], "total":0}})).into_response();
    }
    // 全局搜索先按实际归属过滤，再计算总数和分页，不能泄露被拒项目的匹配数。
    let filter = !allowed
        .values()
        .any(|access| *access == Some(ApiKeyAccess::All))
        && query.limit != Some(0);
    match gw
        .admin()
        .query_api_keys(
            project,
            query.search.as_deref(),
            if filter { None } else { query.limit },
            if filter { 0 } else { query.offset },
        )
        .await
    {
        Ok((mut v, mut total)) => {
            if filter {
                for key in &v {
                    if let std::collections::hash_map::Entry::Vacant(entry) =
                        allowed.entry(key.project_id.clone())
                    {
                        entry.insert(
                            key_read_access(&principal, authorizer.as_ref(), &key.project_id, None)
                                .await,
                        );
                    }
                }
                v.retain(|key| {
                    allowed[&key.project_id].is_some_and(|access| {
                        access.includes(&principal, key.owner_user_id.as_deref())
                    })
                });
                total = v.len() as i64;
                v = v
                    .into_iter()
                    .skip(query.offset as usize)
                    .take(query.limit.unwrap_or(u32::MAX) as usize)
                    .collect();
            }
            let admin = gw.admin();
            let custom = match admin.custom_currency().await {
                Ok(custom) => custom,
                Err(e) => return err(e),
            };
            let mut items = Vec::with_capacity(v.len());
            for key in &v {
                match admin.api_key_json_with_currency(key, custom.as_ref()) {
                    Ok(value) => items.push(value),
                    Err(e) => return err(e),
                }
            }
            Json(serde_json::json!({ "data": {"items": items, "total": total} })).into_response()
        }
        Err(e) => err(e),
    }
}

#[utoipa::path(get,path="/api-keys/{api_key_id}",operation_id="api_key_get",tag="api-key",params(("api_key_id"=String,Path),("project_id"=Option<String>,Query)),responses((status=200,description="Get API key",body=KeyResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn get_api_key_handler(
    State(gw): State<Gateway>,
    Extension(principal): Extension<AdminPrincipal>,
    Extension(authorizer): Extension<Arc<dyn AdminAuthorizer>>,
    Query(query): Query<ListApiKeysQuery>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let project = query.project_id.as_deref();
    let access = if let Some(scope) = project {
        if scope.is_empty() || scope.trim() != scope {
            return cli::failure(CliError::InvalidRequest);
        }
        let Some(access) = key_read_access(&principal, authorizer.as_ref(), scope, Some(&id)).await
        else {
            return cli::failure(CliError::Forbidden);
        };
        Some(access)
    } else {
        None
    };
    let v = match gw.admin().scoped_api_key(&id, project).await {
        Ok(v) => v,
        Err(e) => return err(e),
    };
    let access = match access {
        Some(access) => Some(access),
        None => key_read_access(&principal, authorizer.as_ref(), &v.project_id, Some(&id)).await,
    };
    if !access.is_some_and(|a| a.includes(&principal, v.owner_user_id.as_deref())) {
        return err(stravia_admin::AdminError::missing_api_key().into());
    }
    match gw.admin().api_key_json(&v).await {
        Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
        Err(e) => err(e),
    }
}

#[utoipa::path(post,path="/api-keys",operation_id="api_key_create",
    extensions(("x-stravia-domain-errors" = json!(["API_KEY_NAME_CONFLICT"]))),
    tag="api-key",params(("project_id"=Option<String>,Query)),request_body=NewApiKey,responses((status=200,description="Create API key (shared keys also require ManageSecurity)",body=IssuedKeyResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn create_api_key_handler(
    State(gw): State<Gateway>,
    Extension(principal): Extension<AdminPrincipal>,
    Extension(authorizer): Extension<Arc<dyn AdminAuthorizer>>,
    Query(query): Query<ListApiKeysQuery>,
    Json(input): Json<stravia_admin::CreateManagedApiKey>,
) -> impl IntoResponse {
    match gw
        .admin()
        .create_scoped_api_key(
            &principal,
            authorizer.as_ref(),
            query.project_id.as_deref(),
            input,
        )
        .await
    {
        Ok(v) => match gw.admin().api_key_json(&v).await {
            Ok(serde_json::Value::Object(mut fields)) => {
                fields.insert("key".into(), v.token.into());
                secret_response(fields.into())
            }
            Ok(_) => err(anyhow::anyhow!("unexpected API key projection")
                .context(stravia_admin::OperationCommitted)),
            Err(e) => err(e.context(stravia_admin::OperationCommitted)),
        },
        Err(e) => err(e),
    }
}

async fn apply_api_key_update(
    State(gw): State<Gateway>,
    Extension(principal): Extension<AdminPrincipal>,
    Extension(authorizer): Extension<Arc<dyn AdminAuthorizer>>,
    Query(query): Query<ListApiKeysQuery>,
    Path(id): Path<String>,
    Json(input): Json<UpdateApiKey>,
) -> impl IntoResponse {
    match gw
        .admin()
        .update_scoped_api_key(
            &principal,
            authorizer.as_ref(),
            &id,
            query.project_id.as_deref(),
            input,
        )
        .await
    {
        Ok(v) => match gw.admin().api_key_json(&v).await {
            Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
            Err(e) => err(e.context(stravia_admin::OperationCommitted)),
        },
        Err(e) => err(e),
    }
}

#[utoipa::path(patch,path="/api-keys/{api_key_id}",operation_id="api_key_update",
    extensions(("x-stravia-domain-errors" = json!(["API_KEY_NAME_CONFLICT", "INVALID_KEY_PATCH"]))),
    tag="api-key",params(("api_key_id"=String,Path),("project_id"=Option<String>,Query)),request_body=KeyPatch,responses((status=200,description="Update API key (shared keys also require ManageSecurity)",body=KeyResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn update_api_key_handler(
    State(gw): State<Gateway>,
    Extension(principal): Extension<AdminPrincipal>,
    Extension(authorizer): Extension<Arc<dyn AdminAuthorizer>>,
    Query(query): Query<ListApiKeysQuery>,
    Path(id): Path<String>,
    Json(input): Json<serde_json::Value>,
) -> impl IntoResponse {
    // 不回显 serde 的原始错误，它可能包含敏感输入。不可清空字段拒绝显式 null。
    let invalid = || {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(ErrorEnvelope {
                code: "INVALID_KEY_PATCH".into(),
                message:
                    "Invalid API key settings. Use rotate or rebind for key or project changes."
                        .into(),
                field: None,
                params: None,
                blockers: None,
                commit_state: stravia_api_contract::CommitState::None,
                retryable: false,
            }),
        )
            .into_response()
    };
    if !input.is_object()
        || input.get("key").is_some()
        || input.get("project_id").is_some()
        || [
            "name",
            "is_enabled",
            "transparent_injection_enabled",
            "history_recall_enabled",
        ]
        .iter()
        .any(|field| input.get(*field).is_some_and(serde_json::Value::is_null))
    {
        return invalid();
    }
    let Ok(input) = serde_json::from_value::<UpdateApiKey>(input) else {
        return invalid();
    };
    apply_api_key_update(
        State(gw),
        Extension(principal),
        Extension(authorizer),
        Query(query),
        Path(id),
        Json(input),
    )
    .await
    .into_response()
}

#[utoipa::path(post,path="/api-keys/{api_key_id}/rebind",operation_id="api_key_rebind",
    extensions(("x-stravia-domain-errors" = json!(["API_KEY_NAME_CONFLICT"]))),
    tag="api-key",params(("api_key_id"=String,Path)),request_body=RebindKey,responses((status=200,description="Rebind API key (shared keys also require ManageSecurity)",body=KeyResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn rebind_api_key_handler(
    State(gw): State<Gateway>,
    Extension(principal): Extension<AdminPrincipal>,
    Extension(authorizer): Extension<Arc<dyn AdminAuthorizer>>,
    Query(query): Query<ListApiKeysQuery>,
    Path(id): Path<String>,
    Json(input): Json<RebindKey>,
) -> impl IntoResponse {
    if query.project_id.is_some() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    apply_api_key_update(
        State(gw),
        Extension(principal),
        Extension(authorizer),
        Query(query),
        Path(id),
        Json(UpdateApiKey {
            project_id: Some(input.project_id),
            ..Default::default()
        }),
    )
    .await
    .into_response()
}

#[utoipa::path(post,path="/api-keys/{api_key_id}/rotate",operation_id="api_key_rotate",tag="api-key",params(("api_key_id"=String,Path),("project_id"=Option<String>,Query)),request_body=RotateKey,responses((status=200,description="Rotate API key (shared keys also require ManageSecurity)",body=SecretResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn rotate_api_key_handler(
    State(gw): State<Gateway>,
    Extension(principal): Extension<AdminPrincipal>,
    Extension(authorizer): Extension<Arc<dyn AdminAuthorizer>>,
    Query(query): Query<ListApiKeysQuery>,
    Path(id): Path<String>,
    Json(input): Json<RotateKey>,
) -> impl IntoResponse {
    let update = UpdateApiKey {
        key: Some(input.key),
        ..Default::default()
    };
    match gw
        .admin()
        .update_scoped_api_key(
            &principal,
            authorizer.as_ref(),
            &id,
            query.project_id.as_deref(),
            update,
        )
        .await
    {
        Ok(v) => secret_response(serde_json::json!({"key":v.token})),
        Err(e) => err(e),
    }
}

fn secret_response(data: serde_json::Value) -> axum::response::Response {
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({"data":data})),
    )
        .into_response()
}

#[utoipa::path(post,path="/api-keys/{api_key_id}/reveal",operation_id="api_key_reveal",
    extensions(("x-stravia-domain-errors" = json!(["STEP_UP_REQUIRED", "STEP_UP_DENIED"]))),
    tag="api-key",params(("api_key_id"=String,Path),("project_id"=Option<String>,Query),("x-stravia-approval"=Option<String>,Header,description="Required for CLI OAuth only. Single use.")),responses((status=200,description="Reveal API key",body=SecretResult),(status=403,description="Access denied or one-time approval required",body=ErrorEnvelope),(status=503,description="Storage or authentication unavailable",body=ErrorEnvelope),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn reveal_api_key_handler(
    State(gw): State<Gateway>,
    Extension(principal): Extension<AdminPrincipal>,
    Extension(authorizer): Extension<Arc<dyn AdminAuthorizer>>,
    Query(query): Query<ListApiKeysQuery>,
    Path(id): Path<String>,
    session: Option<Extension<stravia_admin::identity::AdminSession>>,
    approved: Option<Extension<cli::step_up::ApprovedProject>>,
) -> impl IntoResponse {
    let project = match (session, approved) {
        (Some(_), None) => query.project_id,
        (None, Some(Extension(project))) => Some(project.0),
        _ => return StatusCode::FORBIDDEN.into_response(),
    };
    match gw
        .admin()
        .reveal_api_key(&principal, authorizer.as_ref(), &id, project.as_deref())
        .await
    {
        Ok(key) => secret_response(serde_json::json!({"key":key})),
        Err(e) if stravia_admin::is_storage_error(&e) => cli::step_up::storage_unavailable(),
        Err(e) => err(e),
    }
}

#[utoipa::path(post,path="/api-keys/{api_key_id}/spend/reset",operation_id="api_key_reset_spend",tag="api-key",params(("api_key_id"=String,Path),("project_id"=Option<String>,Query)),responses((status=200,description="Reset spend API key (shared keys also require ManageSecurity)",body=SpendResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn reset_api_key_spend_handler(
    State(gw): State<Gateway>,
    Extension(principal): Extension<AdminPrincipal>,
    Extension(authorizer): Extension<Arc<dyn AdminAuthorizer>>,
    Query(query): Query<ListApiKeysQuery>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match gw
        .admin()
        .reset_scoped_api_key_spend(
            &id,
            query.project_id.as_deref(),
            Some((&principal, authorizer.as_ref())),
        )
        .await
    {
        Ok(v) => match gw.admin().api_key_spend_json(&v).await {
            Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
            Err(e) => err(e.context(stravia_admin::OperationCommitted)),
        },
        Err(e) => err(e),
    }
}

#[utoipa::path(delete,path="/api-keys/{api_key_id}",operation_id="api_key_delete",tag="api-key",params(("api_key_id"=String,Path),("project_id"=Option<String>,Query)),responses((status=200,description="Delete API key (shared keys also require ManageSecurity; missing keys return 404)",body=KeyDeleted),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn delete_api_key_handler(
    State(gw): State<Gateway>,
    Extension(principal): Extension<AdminPrincipal>,
    Extension(authorizer): Extension<Arc<dyn AdminAuthorizer>>,
    Query(query): Query<ListApiKeysQuery>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match gw
        .admin()
        .delete_scoped_api_key(
            &id,
            query.project_id.as_deref(),
            Some((&principal, authorizer.as_ref())),
        )
        .await
    {
        Ok(()) => Json(KeyDeleted { ok: true }).into_response(),
        Err(e) => err(e),
    }
}
