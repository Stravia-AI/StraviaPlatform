use super::*;
use stravia_admin::GatewayAdminExt;

#[derive(Debug, Default, Deserialize)]
pub(super) struct ListApiKeysQuery {
    pub project_id: Option<String>,
    pub search: Option<String>,
    pub limit: Option<u32>,
    #[serde(default)]
    pub offset: u32,
}

// ── API Keys ──

pub(super) async fn list_api_keys_handler(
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
                    Ok(value) => items.push(value),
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
            Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
            Err(e) => err(e),
        },
        Err(e) => err(e),
    }
}

pub(super) async fn create_api_key_handler(
    State(gw): State<Gateway>,
    Query(query): Query<ListApiKeysQuery>,
    Json(input): Json<CreateApiKey>,
) -> impl IntoResponse {
    match gw
        .admin()
        .create_scoped_api_key(query.project_id.as_deref(), input)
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
    State(gw): State<Gateway>,
    Query(query): Query<ListApiKeysQuery>,
    Path(id): Path<String>,
    Json(input): Json<UpdateApiKey>,
) -> impl IntoResponse {
    match gw
        .admin()
        .update_scoped_api_key(&id, query.project_id.as_deref(), input)
        .await
    {
        Ok(v) => match gw.admin().api_key_json(&v).await {
            Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
            Err(e) => err(e),
        },
        Err(e) => err(e),
    }
}

pub(super) async fn reset_api_key_spend_handler(
    State(gw): State<Gateway>,
    Query(query): Query<ListApiKeysQuery>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match gw
        .admin()
        .reset_scoped_api_key_spend(&id, query.project_id.as_deref())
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
    Query(query): Query<ListApiKeysQuery>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match gw
        .admin()
        .delete_scoped_api_key(&id, query.project_id.as_deref())
        .await
    {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => err(e),
    }
}
