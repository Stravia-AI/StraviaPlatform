use super::*;
use stravia_admin::GatewayAdminExt;

// ── Providers ──

pub(super) async fn provider_value(
    gw: &Gateway,
    provider: Provider,
) -> anyhow::Result<serde_json::Value> {
    let cost_plan = gw
        .admin()
        .current_provider_cost_plan(&provider.id)
        .await?
        .map(|plan| stravia_admin::provider_cost_plan_value(&plan))
        .transpose()?;
    provider_value_with_plan(gw, provider, cost_plan).await
}

fn provider_value_from_parts(
    provider: Provider,
    cost_plan: Option<serde_json::Value>,
    configured_credential_fields: Vec<String>,
    allowance_suspension: Option<stravia_core::db::models::AllowanceSuspension>,
    account_hold: Option<stravia_core::db::models::ProviderAccountHold>,
    model_allowance_suspension: Option<&str>,
) -> anyhow::Result<serde_json::Value> {
    let mut value = serde_json::to_value(provider)?;
    let fields = value
        .as_object_mut()
        .expect("Provider serialization must produce an object");
    fields.insert(
        "configured_credential_fields".into(),
        serde_json::to_value(configured_credential_fields)?,
    );
    fields.insert(
        "allowance_suspension".into(),
        serde_json::to_value(allowance_suspension)?,
    );
    fields.insert("account_hold".into(), serde_json::to_value(account_hold)?);
    fields.insert(
        "model_allowance_suspension".into(),
        serde_json::to_value(model_allowance_suspension)?,
    );
    fields.insert(
        "cost_plan".into(),
        cost_plan.unwrap_or(serde_json::Value::Null),
    );
    Ok(value)
}

async fn provider_value_with_plan(
    gw: &Gateway,
    provider: Provider,
    cost_plan: Option<serde_json::Value>,
) -> anyhow::Result<serde_json::Value> {
    let configured_credential_fields = gw
        .admin()
        .configured_provider_credential_fields(&provider)
        .await?;
    let allowance_suspension = gw
        .admin()
        .get_provider_allowance_suspension(&provider.id)
        .await?;
    let account_hold = gw.admin().get_provider_account_hold(&provider.id).await?;
    let model_allowance_suspension = gw
        .admin()
        .provider_model_allowance_suspension_summaries()
        .await?
        .remove(&provider.id);
    provider_value_from_parts(
        provider,
        cost_plan,
        configured_credential_fields,
        allowance_suspension,
        account_hold,
        model_allowance_suspension,
    )
}

pub(super) async fn list_providers(State(gw): State<Gateway>) -> impl IntoResponse {
    match gw.admin().list_providers().await {
        Ok(providers) => {
            let provider_ids: Vec<String> = providers.iter().map(|p| p.id.clone()).collect();
            let admin = gw.admin();
            let mut current_plans = match admin.current_provider_cost_plans().await {
                Ok(plans) => plans,
                Err(error) => return err(error),
            };
            let mut inventories = match admin.provider_model_inventories(&providers).await {
                Ok(inventories) => inventories,
                Err(error) => return err(error),
            };
            let mut credential_fields = match admin
                .configured_provider_credential_fields_batch(&providers)
                .await
            {
                Ok(fields) => fields,
                Err(error) => return err(error),
            };
            let mut suspensions = match admin
                .list_provider_allowance_suspensions(&provider_ids)
                .await
            {
                Ok(suspensions) => suspensions,
                Err(error) => return err(error),
            };
            let mut account_holds = match admin.list_provider_account_holds(&provider_ids).await {
                Ok(holds) => holds,
                Err(error) => return err(error),
            };
            let mut model_suspensions =
                match admin.provider_model_allowance_suspension_summaries().await {
                    Ok(suspensions) => suspensions,
                    Err(error) => return err(error),
                };
            let mut data = Vec::with_capacity(providers.len());
            for provider in providers {
                let provider_id = provider.id.clone();
                let cost_plan = match current_plans.remove(&provider_id) {
                    Some(plan) => match stravia_admin::provider_cost_plan_value(&plan) {
                        Ok(value) => Some(value),
                        Err(error) => return err(error),
                    },
                    None => None,
                };
                let fields = credential_fields.remove(&provider_id).unwrap_or_default();
                let suspension = suspensions.remove(&provider_id);
                let hold = account_holds.remove(&provider_id);
                let mut provider = match provider_value_from_parts(
                    provider,
                    cost_plan,
                    fields,
                    suspension,
                    hold,
                    model_suspensions.remove(&provider_id),
                ) {
                    Ok(provider) => provider,
                    Err(error) => return err(error),
                };
                let inventory = match inventories.remove(&provider_id) {
                    Some(inventory) => match serde_json::to_value(inventory) {
                        Ok(value) => value,
                        Err(error) => return err(error.into()),
                    },
                    None => serde_json::Value::Null,
                };
                provider
                    .as_object_mut()
                    .expect("Provider serialization must produce an object")
                    .insert("model_inventory".into(), inventory);
                data.push(provider);
            }
            Json(serde_json::json!({ "data": data })).into_response()
        }
        Err(e) => err(e),
    }
}

pub(super) async fn catalog_providers_handler(
    State(gw): State<Gateway>,
    headers: HeaderMap,
) -> axum::response::Response {
    let catalog = gw.admin().catalog_choices().await;
    catalog_json_response(&headers, &catalog.revision, &catalog)
}

pub(super) async fn canonical_models_handler(
    State(gw): State<Gateway>,
    headers: HeaderMap,
) -> axum::response::Response {
    let catalog = gw.provider_catalog.canonical_models().await;
    catalog_json_response(&headers, &catalog.revision, &catalog)
}

pub(super) async fn catalog_models_handler(
    State(gw): State<Gateway>,
    Path((provider_id, channel_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> axum::response::Response {
    match gw.catalog_sync.catalog_models(&provider_id, &channel_id).await {
        Ok(catalog) => catalog_json_response(&headers, &catalog.revision, &catalog),
        Err(error)
            if matches!(
                error.downcast_ref::<CatalogError>(),
                Some(CatalogError::ScopeRefresh { .. })
            ) =>
        {
            (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({
                    "code": "CATALOG_SCOPE_REFRESH_FAILED",
                    "error": "Provider Catalog scope refresh failed. Provider Models were not changed; retry the operation."
                })),
            )
                .into_response()
        }
        Err(error) => match error.downcast_ref::<CatalogError>() {
            Some(error) => catalog_error_response(error),
            None => (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "code": "CATALOG_PROVIDER_NOT_FOUND",
                    "error": "Catalog provider or channel was not found."
                })),
            )
                .into_response(),
        },
    }
}

pub(super) async fn catalog_refresh_handler(State(gw): State<Gateway>) -> axum::response::Response {
    match gw.catalog_sync.refresh().await {
        Ok(summary) => Json(summary).into_response(),
        Err(error) => {
            tracing::warn!(error = %error, "manual provider catalog refresh failed");
            (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({
                    "code": "CATALOG_REFRESH_FAILED",
                    "error": "Provider Catalog refresh failed. The last known good catalog remains active."
                })),
            )
                .into_response()
        }
    }
}

pub(super) async fn catalog_logo_handler(
    State(gw): State<Gateway>,
    Path(provider_id): Path<String>,
) -> axum::response::Response {
    match gw.provider_icon(&provider_id).await {
        Ok(icon) => {
            let mut headers = HeaderMap::new();
            if let Ok(value) = HeaderValue::from_str(icon.content_type) {
                headers.insert(header::CONTENT_TYPE, value);
            }
            headers.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=86400"),
            );
            headers.insert(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'"),
            );
            (headers, icon.body).into_response()
        }
        Err(_) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "code": "CATALOG_LOGO_UNAVAILABLE",
                "error": "Provider logo is unavailable."
            })),
        )
            .into_response(),
    }
}

pub(super) fn catalog_json_response<T: serde::Serialize>(
    request_headers: &HeaderMap,
    revision: &str,
    body: &T,
) -> axum::response::Response {
    let etag = format!("\"{revision}\"");
    if super::request_matches_etag(request_headers, &etag) {
        return StatusCode::NOT_MODIFIED.into_response();
    }
    let mut response = Json(body).into_response();
    if let Ok(value) = HeaderValue::from_str(&etag) {
        response.headers_mut().insert(header::ETAG, value);
    }
    response
}

pub(super) async fn list_loaded_extensions(State(gw): State<Gateway>) -> impl IntoResponse {
    match gw.admin().list_loaded_extensions().await {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => err(e),
    }
}

#[derive(Default, Deserialize)]
pub(super) struct VendorMetadataQuery {
    #[serde(default)]
    selectable: bool,
}

pub(super) async fn list_vendor_metadata(
    State(gw): State<Gateway>,
    Query(query): Query<VendorMetadataQuery>,
) -> impl IntoResponse {
    let result = if query.selectable {
        gw.admin().list_selectable_vendor_metadata().await
    } else {
        gw.admin().list_vendor_metadata().await
    };
    match result {
        Ok(vendors) => Json(serde_json::json!({ "data": vendors })).into_response(),
        Err(e) => err(e),
    }
}

pub(super) async fn get_provider_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match gw.admin().get_provider(&id).await {
        Ok(v) => match provider_value(&gw, v).await {
            Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
            Err(error) => err(error),
        },
        Err(e) => err(e),
    }
}

pub(super) async fn create_provider_handler(
    State(gw): State<Gateway>,
    Json(input): Json<CreateProvider>,
) -> impl IntoResponse {
    match gw.admin().create_provider(input).await {
        Ok(v) => match provider_value(&gw, v).await {
            Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
            Err(error) => err(error),
        },
        Err(e) if e.to_string().contains("AUTH_SESSION_REQUIRED") => oauth_err(e),
        // Catalog 选择过期(服务或渠道被目录新 revision 移除/变更)由 err() 里的
        // 类型化 CatalogError 映射为 404/409 + code,前端据此提示重新选择。
        Err(e) => err(e),
    }
}

pub(super) async fn preview_provider_configuration_handler(
    State(gw): State<Gateway>,
    Json(input): Json<stravia_admin::ProviderConfigurationPreviewInput>,
) -> impl IntoResponse {
    match gw.admin().preview_provider_configuration(input).await {
        Ok(preview) => Json(serde_json::json!({ "data": preview })).into_response(),
        Err(error) => err(error),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ConnectCopyRequest {
    request_id: uuid::Uuid,
    copy_targets: bool,
    session_id: Option<String>,
    input: CreateProvider,
}

pub(super) async fn connect_provider_copy_handler(
    State(gw): State<Gateway>,
    Path(source): Path<String>,
    Json(request): Json<ConnectCopyRequest>,
) -> impl IntoResponse {
    let admin = gw.admin();
    let (provider, published) = match admin
        .connect_provider_copy(
            &source,
            request.request_id,
            request.copy_targets,
            request.input,
            request.session_id.as_deref(),
        )
        .await
    {
        Ok(provider) => provider,
        Err(error) => return err(error),
    };
    Json(serde_json::json!({"data":{"provider":provider,"published":published}})).into_response()
}
pub(super) async fn provider_copy_status_handler(
    State(gw): State<Gateway>,
    Path((source, request_id)): Path<(String, uuid::Uuid)>,
) -> impl IntoResponse {
    match gw.admin().provider_copy_status(&source, request_id).await {
        Ok(provider) => Json(serde_json::json!({"data":provider})).into_response(),
        Err(error) => err(error),
    }
}

pub(super) async fn publish_provider_bindings_handler(
    State(gw): State<Gateway>,
) -> impl IntoResponse {
    match gw.admin().publish_provider_bindings().await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => err(error),
    }
}

pub(super) async fn update_provider_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<UpdateProvider>,
) -> impl IntoResponse {
    match gw.admin().update_provider(&id, input).await {
        Ok(v) => match provider_value(&gw, v).await {
            Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
            Err(error) => err(error),
        },
        Err(e) => err(e),
    }
}

pub(super) async fn delete_provider_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match gw.admin().delete_provider(&id).await {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => err(e),
    }
}

pub(super) async fn test_provider_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    body: Option<Json<ProviderConnectionCheckInput>>,
) -> impl IntoResponse {
    let input = body.map(|Json(input)| input).unwrap_or_default();
    match gw.admin().test_provider(&id, input).await {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => err(e),
    }
}

/// POST /providers/{id}/account-hold/links: probe without resuming. Missing
/// providers return 404; an empty object means no safe links are available.
/// Only active appeals can supply missing links from storage.
pub(super) async fn provider_account_hold_links_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match gw.admin().provider_account_hold_links(&id).await {
        Ok(Some(result)) => Json(serde_json::json!({ "data": result })).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "provider not found" })),
        )
            .into_response(),
        Err(e) => err(e),
    }
}
pub(super) async fn resume_provider_account_hold_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    body: Option<Json<stravia_admin::provider_account_hold::ProviderAccountHoldResumeInput>>,
) -> impl IntoResponse {
    let input = body.map(|Json(input)| input).unwrap_or_default();
    match gw
        .admin()
        .resume_provider_account_hold(&id, input.force)
        .await
    {
        Ok(Some(result)) => Json(serde_json::json!({ "data": result })).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "provider not found" })),
        )
            .into_response(),
        Err(e) => err(e),
    }
}

pub(super) async fn test_provider_models_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match gw.admin().test_provider_models(&id).await {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => err(e),
    }
}

pub(super) async fn provider_models_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> axum::response::Response {
    match gw.admin().list_provider_models(&id).await {
        Ok(models) => Json(serde_json::json!({ "data": models })).into_response(),
        Err(error) => provider_model_err(error),
    }
}

/// DELETE /providers/{id}/model-allowance-suspension[?model_id=...].
/// An omitted model ID resumes all models; IDs are URL-decoded exactly, never normalized.
/// Success is idempotent (204); Core preserves newer evidence and unrelated gates.
pub(super) async fn clear_provider_model_allowance_suspensions_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Query(query): Query<ModelAllowanceSuspensionQuery>,
) -> axum::response::Response {
    match gw
        .admin()
        .clear_provider_model_allowance_suspensions(&id, query.model_id.as_deref())
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => err(error),
    }
}

#[derive(Deserialize)]
pub(super) struct ModelAllowanceSuspensionQuery {
    model_id: Option<String>,
}

pub(super) async fn sync_provider_models_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> axum::response::Response {
    match gw.admin().sync_provider_models(&id).await {
        Ok(summary) => Json(serde_json::json!({ "data": summary })).into_response(),
        Err(error) => provider_model_err(error),
    }
}

pub(super) async fn provider_model_sync_state_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> axum::response::Response {
    match gw.admin().provider_model_sync_state(&id).await {
        Ok(state) => Json(serde_json::json!({ "data": state })).into_response(),
        Err(error) => provider_model_err(error),
    }
}

pub(super) async fn update_provider_model_sync_state_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<UpdateProviderModelSyncState>,
) -> axum::response::Response {
    match gw
        .admin()
        .update_provider_model_sync_state(&id, input)
        .await
    {
        Ok(state) => Json(serde_json::json!({ "data": state })).into_response(),
        Err(error) => provider_model_err(error),
    }
}

pub(super) async fn list_model_changes_handler(
    State(gw): State<Gateway>,
    Query(query): Query<ModelChangeQuery>,
) -> axum::response::Response {
    match gw.admin().list_model_changes(query).await {
        Ok(page) => Json(serde_json::json!({ "data": page })).into_response(),
        Err(error) => provider_model_err(error),
    }
}

pub(super) async fn get_model_change_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> axum::response::Response {
    match gw.admin().get_model_change(&id).await {
        Ok(record) => Json(serde_json::json!({ "data": record })).into_response(),
        Err(error) => provider_model_err(error),
    }
}

pub(super) async fn prepare_provider_model_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<PrepareProviderModelRequest>,
) -> axum::response::Response {
    match gw
        .admin()
        .prepare_provider_model(&id, &input.model_id, input.template_id.as_deref())
        .await
    {
        Ok(model) => Json(serde_json::json!({ "data": model })).into_response(),
        Err(error) => provider_model_err(error),
    }
}

pub(super) async fn get_provider_model_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Query(query): Query<ProviderModelQuery>,
) -> axum::response::Response {
    match gw.admin().get_provider_model(&id, &query.model).await {
        Ok(model) => Json(serde_json::json!({ "data": model })).into_response(),
        Err(error) => provider_model_err(error),
    }
}

pub(super) async fn create_provider_model_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<CreateProviderModelRequest>,
) -> axum::response::Response {
    match gw
        .admin()
        .create_manual_provider_model(
            &id,
            &input.model_id,
            CreateManualProviderModel {
                metadata: input.metadata,
                template_id: input.template_id,
            },
        )
        .await
    {
        Ok(model) => (
            StatusCode::CREATED,
            Json(serde_json::json!({ "data": model })),
        )
            .into_response(),
        Err(error) => provider_model_err(error),
    }
}

pub(super) async fn update_provider_model_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<UpdateProviderModelRequest>,
) -> axum::response::Response {
    match gw
        .admin()
        .update_provider_model(
            &id,
            &input.model_id,
            UpdateProviderModel {
                revision: input.revision,
                changes: input.changes,
            },
        )
        .await
    {
        Ok(model) => Json(serde_json::json!({ "data": model })).into_response(),
        Err(error) => provider_model_err(error),
    }
}

pub(super) async fn update_provider_model_selection_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<UpdateProviderModelSelectionRequest>,
) -> axum::response::Response {
    match gw
        .admin()
        .update_provider_model_selection(
            &id,
            &input.model_id,
            UpdateProviderModelSelection {
                policy: input.policy,
                revision: input.revision,
            },
        )
        .await
    {
        Ok(model) => Json(serde_json::json!({ "data": model })).into_response(),
        Err(error) => provider_model_err(error),
    }
}

pub(super) async fn restore_provider_model_sync_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<RestoreProviderModelSyncRequest>,
) -> axum::response::Response {
    match gw
        .admin()
        .restore_provider_model_sync(
            &id,
            &input.model_id,
            RestoreProviderModelSync {
                revision: input.revision,
                fields: input.fields,
            },
        )
        .await
    {
        Ok(model) => Json(serde_json::json!({ "data": model })).into_response(),
        Err(error) => provider_model_err(error),
    }
}

pub(super) async fn delete_provider_model_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Query(query): Query<ProviderModelQuery>,
) -> axum::response::Response {
    match gw
        .admin()
        .delete_manual_provider_model(&id, &query.model)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => provider_model_err(error),
    }
}

#[derive(Deserialize)]
pub(super) struct ProviderModelQuery {
    model: String,
}

#[derive(Deserialize)]
pub(super) struct PrepareProviderModelRequest {
    model_id: String,
    template_id: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct CreateProviderModelRequest {
    model_id: String,
    metadata: serde_json::Value,
    #[serde(default)]
    template_id: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct UpdateProviderModelRequest {
    model_id: String,
    revision: i64,
    #[serde(default)]
    changes: std::collections::BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
pub(super) struct UpdateProviderModelSelectionRequest {
    model_id: String,
    policy: ProviderModelSelectionPolicy,
    revision: i64,
}

#[derive(Deserialize)]
pub(super) struct RestoreProviderModelSyncRequest {
    model_id: String,
    revision: i64,
    #[serde(default)]
    fields: Vec<String>,
}

pub(super) async fn provider_model_capabilities_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Query(query): Query<ModelCapabilitiesQuery>,
) -> impl IntoResponse {
    match gw.admin().get_model_capabilities(&id, &query.model).await {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => err(e),
    }
}

#[derive(Deserialize)]
pub(super) struct ModelCapabilitiesQuery {
    model: String,
}

#[derive(Deserialize)]
pub(super) struct InitOAuthSessionRequest {
    vendor_id: String,
    channel: String,
    #[serde(default = "stravia_core::outbound_proxy::default_proxy_mode")]
    proxy_mode: String,
    callback_mode: OAuthCallbackMode,
    locale: Option<String>,
    provider_id: Option<String>,
    base_url: String,
    protocol: Option<String>,
    #[serde(default)]
    options: std::collections::BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    credentials: std::collections::BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
pub(super) struct RefreshTokenOAuthSessionRequest {
    vendor_id: String,
    channel: String,
    #[serde(default = "stravia_core::outbound_proxy::default_proxy_mode")]
    proxy_mode: String,
    provider_id: Option<String>,
    base_url: String,
    protocol: Option<String>,
    #[serde(default)]
    options: std::collections::BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    credentials: std::collections::BTreeMap<String, serde_json::Value>,
    refresh_token: String,
}

#[derive(Deserialize)]
pub(super) struct CreateOAuthProviderRequest {
    session_id: String,
    input: CreateProvider,
}

pub(super) async fn init_oauth_session_handler(
    Extension(callbacks): Extension<OAuthCallbackManager>,
    Json(input): Json<InitOAuthSessionRequest>,
) -> impl IntoResponse {
    match callbacks
        .init_session(
            AuthSessionCandidate {
                vendor_id: input.vendor_id,
                channel: input.channel,
                provider_id: input.provider_id,
                base_url: input.base_url,
                protocol: input.protocol,
                options: input.options,
                credentials: input.credentials,
                proxy_mode: input.proxy_mode,
            },
            input.callback_mode,
            input.locale.as_deref(),
        )
        .await
    {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => oauth_err(e),
    }
}

pub(super) async fn refresh_token_oauth_session_handler(
    State(gw): State<Gateway>,
    Json(input): Json<RefreshTokenOAuthSessionRequest>,
) -> impl IntoResponse {
    match gw
        .admin()
        .init_oauth_session_with_refresh_token(
            AuthSessionCandidate {
                vendor_id: input.vendor_id,
                channel: input.channel,
                provider_id: input.provider_id,
                base_url: input.base_url,
                protocol: input.protocol,
                options: input.options,
                credentials: input.credentials,
                proxy_mode: input.proxy_mode,
            },
            input.refresh_token,
        )
        .await
    {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => oauth_err(e),
    }
}

pub(super) async fn get_oauth_session_status_handler(
    State(gw): State<Gateway>,
    Extension(callbacks): Extension<OAuthCallbackManager>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match gw.admin().get_oauth_session_status(&id).await {
        Ok(v) => {
            if matches!(
                &v,
                AuthSessionStatusData::Ready { .. } | AuthSessionStatusData::Error { .. }
            ) {
                callbacks.release_if_terminal(&id).await;
            }
            Json(serde_json::json!({ "data": v })).into_response()
        }
        Err(e) => oauth_err(e),
    }
}

pub(super) async fn cancel_oauth_session_handler(
    Extension(callbacks): Extension<OAuthCallbackManager>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match callbacks.cancel_session(&id).await {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => oauth_err(e),
    }
}

pub(super) async fn complete_oauth_session_handler(
    State(gw): State<Gateway>,
    Extension(callbacks): Extension<OAuthCallbackManager>,
    Path(id): Path<String>,
    Json(input): Json<AuthCompletionInput>,
) -> impl IntoResponse {
    match gw.admin().complete_oauth_session(&id, input).await {
        Ok(v) => {
            callbacks.release_if_terminal(&id).await;
            Json(serde_json::json!({ "data": v })).into_response()
        }
        Err(e) => {
            if matches!(
                gw.admin().get_oauth_session_status(&id).await,
                Ok(AuthSessionStatusData::Error { .. })
            ) {
                callbacks.release_if_terminal(&id).await;
            }
            oauth_err(e)
        }
    }
}

#[derive(Deserialize)]
pub(super) struct UpdateOAuthSessionRequest {
    proxy_mode: String,
}

pub(super) async fn update_oauth_session_proxy_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<UpdateOAuthSessionRequest>,
) -> impl IntoResponse {
    match gw
        .admin()
        .update_oauth_session_proxy(&id, &input.proxy_mode)
        .await
    {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => oauth_err(e),
    }
}

pub(super) async fn create_oauth_provider_handler(
    State(gw): State<Gateway>,
    Json(input): Json<CreateOAuthProviderRequest>,
) -> impl IntoResponse {
    match gw
        .admin()
        .create_provider_with_oauth_session(&input.session_id, input.input)
        .await
    {
        Ok(v) => match provider_value(&gw, v).await {
            Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
            Err(error) => err(error),
        },
        Err(e) => err(e),
    }
}

pub(super) async fn get_provider_oauth_status_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match gw.admin().get_provider_oauth_status(&id).await {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => err(e),
    }
}

pub(super) async fn reconnect_provider_oauth_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match gw.admin().reconnect_provider_oauth(&id).await {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => err(e),
    }
}

pub(super) async fn logout_provider_oauth_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match gw.admin().logout_provider_oauth(&id).await {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => err(e),
    }
}

#[derive(serde::Deserialize)]
pub(super) struct BindProviderOAuthRequest {
    session_id: String,
}

pub(super) async fn bind_provider_oauth_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<BindProviderOAuthRequest>,
) -> impl IntoResponse {
    match gw
        .admin()
        .bind_provider_with_oauth_session(&id, &input.session_id)
        .await
    {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => err(e),
    }
}
