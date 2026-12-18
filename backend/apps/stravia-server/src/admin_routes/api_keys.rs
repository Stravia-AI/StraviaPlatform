use super::*;
use stravia_admin::GatewayAdminExt;
use stravia_admin::identity::{AdminAuthorizer, AdminPrincipal, cli::CliAuth};

#[derive(Debug, Default, Deserialize)]
pub(super) struct ListApiKeysQuery {
    pub project_id: Option<String>,
    pub search: Option<String>,
    pub limit: Option<u32>,
    #[serde(default)]
    pub offset: u32,
}

/// GET /user-quota/rpm 只读取登录用户的上限，不接受目标用户参数。
pub(super) async fn get_user_rpm(
    State(gw): State<Gateway>,
    Extension(principal): Extension<AdminPrincipal>,
) -> impl IntoResponse {
    match gw.admin().user_rpm_limit(&principal).await {
        Ok(limit) => Json(serde_json::json!({"data": {"rpm_limit": limit}})).into_response(),
        Err(e) => err(e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UserRpmInput {
    // 缺字段不能等价于显式 null（解除上限）。
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    rpm_limit: Option<i32>,
}

/// PUT /user-quota/rpm 接收正整数或显式 null，缺少全局安全管理权限时返回 403。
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

// ── API Keys ──

/// CLI 只在创建时交付密钥，不从查询或普通编辑响应取回已有明文。
#[derive(Clone, Copy)]
pub(super) struct OmitExistingKey;

fn key_view(
    mut value: serde_json::Value,
    omit: Option<Extension<OmitExistingKey>>,
) -> serde_json::Value {
    if omit.is_some()
        && let Some(fields) = value.as_object_mut()
    {
        fields.remove("key");
    }
    value
}

pub(super) async fn list_api_keys_handler(
    omit: Option<Extension<OmitExistingKey>>,
    State(gw): State<Gateway>,
    Query(query): Query<ListApiKeysQuery>,
) -> impl IntoResponse {
    match gw
        .admin()
        .query_api_keys(
            query.project_id.as_deref(),
            query.search.as_deref(),
            query.limit,
            query.offset,
        )
        .await
    {
        Ok((v, total)) => {
            let admin = gw.admin();
            let custom = match admin.custom_currency().await {
                Ok(custom) => custom,
                Err(e) => return err(e),
            };
            let mut items = Vec::with_capacity(v.len());
            for key in &v {
                match admin.api_key_json_with_currency(key, custom.as_ref()) {
                    Ok(value) => items.push(key_view(value, omit)),
                    Err(e) => return err(e),
                }
            }
            // Keep the unpaged array contract for selectors and global consumers.
            if query.limit.is_some() {
                Json(serde_json::json!({ "data": {"items": items, "total": total} }))
                    .into_response()
            } else {
                Json(serde_json::json!({ "data": items })).into_response()
            }
        }
        Err(e) => err(e),
    }
}

pub(super) async fn get_api_key_handler(
    omit: Option<Extension<OmitExistingKey>>,
    State(gw): State<Gateway>,
    Query(query): Query<ListApiKeysQuery>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match gw
        .admin()
        .scoped_api_key(&id, query.project_id.as_deref())
        .await
    {
        Ok(v) => match gw.admin().api_key_json(&v).await {
            Ok(value) => Json(serde_json::json!({ "data": key_view(value, omit) })).into_response(),
            Err(e) => err(e),
        },
        Err(e) => err(e),
    }
}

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
            Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
            Err(e) => err(e),
        },
        Err(e) => err(e),
    }
}

pub(super) async fn update_api_key_handler(
    omit: Option<Extension<OmitExistingKey>>,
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
            Ok(value) => Json(serde_json::json!({ "data": key_view(value, omit) })).into_response(),
            Err(e) => err(e),
        },
        Err(e) => err(e),
    }
}

pub(super) async fn reset_api_key_spend_handler(
    State(gw): State<Gateway>,
    cli: Option<Extension<CliAuth>>,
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
            cli.map(|_| (&principal, authorizer.as_ref())),
        )
        .await
    {
        Ok(v) => match gw.admin().api_key_spend_json(&v).await {
            Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
            Err(e) => err(e),
        },
        Err(e) => err(e),
    }
}

pub(super) async fn delete_api_key_handler(
    State(gw): State<Gateway>,
    cli: Option<Extension<CliAuth>>,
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
            cli.map(|_| (&principal, authorizer.as_ref())),
        )
        .await
    {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => err(e),
    }
}
