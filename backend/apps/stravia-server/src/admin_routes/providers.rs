use super::*;
use crate::operations::OperationRegistry;
use stravia_admin::{
    GatewayAdminExt, OperationCommitted,
    identity::{AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef},
};
use stravia_api_contract::{
    Action, CandidateSource, ErrorEnvelope, Guard, Idempotency, OperationMeta, Permission,
};
use utoipa_axum::routes;
pub(super) mod schema;
pub(crate) use schema::complete_provider_schemas;
use schema::*;

pub(super) fn operations() -> OperationRegistry {
    const READ: &[Permission] = &[Permission {
        resource: "provider",
        action: Action::Read,
    }];
    const WRITE: &[Permission] = &[Permission {
        resource: "provider",
        action: Action::Write,
    }];
    const DELETE: &[Permission] = &[Permission {
        resource: "provider",
        action: Action::Delete,
    }];
    const PROVIDER: CandidateSource = CandidateSource {
        parameter: "provider_id",
        operation_id: "provider_list",
        pointer: "/data/items",
    };
    let mut registry = OperationRegistry::default()
        .routes(routes!(list_providers, create_provider_handler))
        .and_then(|r| {
            r.routes(routes!(
                get_provider_handler,
                update_provider_handler,
                delete_provider_handler
            ))
        })
        .and_then(|r| r.routes(routes!(preview_provider_configuration_handler)))
        .and_then(|r| r.routes(routes!(publish_provider_bindings_handler)))
        .and_then(|r| r.routes(routes!(create_oauth_provider_handler)))
        .and_then(|r| r.routes(routes!(connect_provider_copy_handler)))
        .and_then(|r| r.routes(routes!(provider_copy_status_handler)))
        .and_then(|r| r.routes(routes!(test_provider_handler)))
        .and_then(|r| r.routes(routes!(test_provider_models_handler)))
        .and_then(|r| r.routes(routes!(list_vendor_metadata)))
        .and_then(|r| r.routes(routes!(catalog_providers_handler)))
        .and_then(|r| r.routes(routes!(canonical_models_handler)))
        .and_then(|r| r.routes(routes!(catalog_models_handler)))
        .and_then(|r| r.routes(routes!(catalog_refresh_handler)))
        .and_then(|r| r.routes(routes!(list_model_changes_handler)))
        .and_then(|r| r.routes(routes!(get_model_change_handler)))
        .and_then(|r| r.routes(routes!(get_provider_oauth_status_handler)))
        .and_then(|r| r.routes(routes!(reconnect_provider_oauth_handler)))
        .and_then(|r| r.routes(routes!(logout_provider_oauth_handler)))
        .and_then(|r| r.routes(routes!(bind_provider_oauth_handler)))
        .and_then(|r| r.routes(routes!(update_oauth_provider_handler)))
        .and_then(|r| r.routes(routes!(init_oauth_session_handler)))
        .and_then(|r| r.routes(routes!(refresh_token_oauth_session_handler)))
        .and_then(|r| r.routes(routes!(get_oauth_session_status_handler)))
        .and_then(|r| r.routes(routes!(cancel_oauth_session_handler)))
        .and_then(|r| r.routes(routes!(complete_oauth_session_handler)))
        .and_then(|r| r.routes(routes!(update_oauth_session_proxy_handler)))
        .and_then(|r| {
            r.routes(routes!(
                provider_models_handler,
                create_provider_model_handler
            ))
        })
        .and_then(|r| r.routes(routes!(sync_provider_models_handler)))
        .and_then(|r| {
            r.routes(routes!(
                provider_model_sync_state_handler,
                update_provider_model_sync_state_handler
            ))
        })
        .and_then(|r| {
            r.routes(routes!(
                get_provider_model_handler,
                update_provider_model_handler,
                delete_provider_model_handler
            ))
        })
        .and_then(|r| r.routes(routes!(prepare_provider_model_handler)))
        .and_then(|r| r.routes(routes!(update_provider_model_selection_handler)))
        .and_then(|r| r.routes(routes!(restore_provider_model_sync_handler)))
        .and_then(|r| r.routes(routes!(provider_model_capabilities_handler)))
        .and_then(|r| r.routes(routes!(clear_provider_model_allowance_suspensions_handler)))
        .and_then(|r| r.routes(routes!(unpause_all_handler)))
        .and_then(|r| r.routes(routes!(provider_account_hold_links_handler)))
        .and_then(|r| r.routes(routes!(resume_provider_account_hold_handler)))
        .and_then(|r| r.routes(routes!(money::list_cost_plans, money::append_cost_plan)))
        .and_then(|r| r.routes(routes!(provider_allowances::list_provider_allowances)))
        .and_then(|r| r.routes(routes!(provider_allowances::get_provider_allowance)))
        .and_then(|r| r.routes(routes!(provider_allowances::refresh_provider_allowance)))
        .and_then(|r| r.routes(routes!(provider_allowances::reset_provider_allowance)))
        .and_then(|r| {
            r.routes(routes!(
                provider_allowances::replace_provider_allowance_guards
            ))
        })
        .expect("invalid provider operations");
    let operation =
        |operation_id, command, permissions, sources, guard, idempotency, secret_output| {
            OperationMeta {
                operation_id,
                command,
                permissions,
                sources,
                guard,
                idempotency,
                secret_output,
                timeout_hint_secs: None,
                response_mode: None,
                dry_run: false,
            }
        };
    registry.operations = vec![
        operation(
            "provider_model_list",
            &["provider", "model-list"],
            READ,
            &[PROVIDER],
            Guard::Direct,
            Idempotency::Idempotent,
            false,
        ),
        operation(
            "provider_model_create",
            &["provider", "model-create"],
            WRITE,
            &[PROVIDER],
            Guard::Confirm,
            Idempotency::None,
            false,
        ),
        operation(
            "provider_model_sync",
            &["provider", "model-sync"],
            WRITE,
            &[PROVIDER],
            Guard::Confirm,
            Idempotency::None,
            false,
        ),
        operation(
            "provider_model_sync_state",
            &["provider", "model-sync-state"],
            READ,
            &[PROVIDER],
            Guard::Direct,
            Idempotency::Idempotent,
            false,
        ),
        operation(
            "provider_model_update_sync_state",
            &["provider", "model-update-sync-state"],
            WRITE,
            &[PROVIDER],
            Guard::Confirm,
            Idempotency::None,
            false,
        ),
        operation(
            "provider_model_get",
            &["provider", "model-get"],
            READ,
            &[PROVIDER],
            Guard::Direct,
            Idempotency::Idempotent,
            false,
        ),
        operation(
            "provider_model_update",
            &["provider", "model-update"],
            WRITE,
            &[PROVIDER],
            Guard::Confirm,
            Idempotency::None,
            false,
        ),
        operation(
            "provider_model_delete",
            &["provider", "model-delete"],
            DELETE,
            &[PROVIDER],
            Guard::Confirm,
            Idempotency::Idempotent,
            false,
        ),
        operation(
            "provider_model_prepare",
            &["provider", "model-prepare"],
            READ,
            &[PROVIDER],
            Guard::Direct,
            Idempotency::None,
            false,
        ),
        operation(
            "provider_model_select",
            &["provider", "model-select"],
            WRITE,
            &[PROVIDER],
            Guard::Confirm,
            Idempotency::None,
            false,
        ),
        operation(
            "provider_model_restore_sync",
            &["provider", "model-restore-sync"],
            WRITE,
            &[PROVIDER],
            Guard::Confirm,
            Idempotency::None,
            false,
        ),
        operation(
            "provider_model_capabilities",
            &["provider", "model-capabilities"],
            READ,
            &[PROVIDER],
            Guard::Direct,
            Idempotency::Idempotent,
            false,
        ),
        operation(
            "provider_model_unpause",
            &["provider", "model-unpause"],
            WRITE,
            &[PROVIDER],
            Guard::Confirm,
            Idempotency::Idempotent,
            false,
        ),
        operation(
            "provider_model_unpause_all",
            &["provider", "model-unpause-all"],
            WRITE,
            &[PROVIDER],
            Guard::Confirm,
            Idempotency::None,
            false,
        ),
        operation(
            "provider_account_links",
            &["provider", "account-links"],
            READ,
            &[PROVIDER],
            Guard::Direct,
            Idempotency::None,
            false,
        ),
        operation(
            "provider_account_resume",
            &["provider", "account-resume"],
            WRITE,
            &[PROVIDER],
            Guard::Confirm,
            Idempotency::None,
            false,
        ),
        operation(
            "provider_cost_list",
            &["provider", "cost-list"],
            READ,
            &[PROVIDER],
            Guard::Direct,
            Idempotency::Idempotent,
            false,
        ),
        operation(
            "provider_cost_append",
            &["provider", "cost-append"],
            WRITE,
            &[PROVIDER],
            Guard::Confirm,
            Idempotency::None,
            false,
        ),
        operation(
            "provider_allowance_list",
            &["provider", "allowance-list"],
            READ,
            &[],
            Guard::Direct,
            Idempotency::Idempotent,
            false,
        ),
        operation(
            "provider_allowance_get",
            &["provider", "allowance-get"],
            READ,
            &[PROVIDER],
            Guard::Direct,
            Idempotency::Idempotent,
            false,
        ),
        operation(
            "provider_allowance_refresh",
            &["provider", "allowance-refresh"],
            WRITE,
            &[PROVIDER],
            Guard::Direct,
            Idempotency::None,
            false,
        ),
        operation(
            "provider_allowance_reset",
            &["provider", "allowance-reset"],
            WRITE,
            &[PROVIDER],
            Guard::Confirm,
            Idempotency::RequestKey,
            false,
        ),
        operation(
            "provider_allowance_guards",
            &["provider", "allowance-guards"],
            WRITE,
            &[PROVIDER],
            Guard::Confirm,
            Idempotency::Idempotent,
            false,
        ),
        operation(
            "provider_list",
            &["provider", "list"],
            READ,
            &[],
            Guard::Direct,
            Idempotency::Idempotent,
            false,
        ),
        operation(
            "provider_create",
            &["provider", "create"],
            WRITE,
            &[],
            Guard::Confirm,
            Idempotency::None,
            false,
        ),
        operation(
            "provider_get",
            &["provider", "get"],
            READ,
            &[PROVIDER],
            Guard::Direct,
            Idempotency::Idempotent,
            false,
        ),
        operation(
            "provider_update",
            &["provider", "update"],
            WRITE,
            &[PROVIDER],
            Guard::Confirm,
            Idempotency::None,
            false,
        ),
        operation(
            "provider_delete",
            &["provider", "delete"],
            DELETE,
            &[PROVIDER],
            Guard::Confirm,
            Idempotency::Idempotent,
            false,
        ),
        operation(
            "provider_preview",
            &["provider", "preview"],
            READ,
            &[],
            Guard::Direct,
            Idempotency::Idempotent,
            false,
        ),
        operation(
            "provider_publish_bindings",
            &["provider", "publish-bindings"],
            WRITE,
            &[],
            Guard::Confirm,
            Idempotency::None,
            false,
        ),
        operation(
            "provider_create_oauth",
            &["provider", "create-oauth"],
            WRITE,
            &[],
            Guard::Confirm,
            Idempotency::None,
            false,
        ),
        operation(
            "provider_copy",
            &["provider", "copy"],
            WRITE,
            &[PROVIDER],
            Guard::Confirm,
            Idempotency::RequestKey,
            false,
        ),
        operation(
            "provider_copy_status",
            &["provider", "copy-status"],
            READ,
            &[PROVIDER],
            Guard::Direct,
            Idempotency::Idempotent,
            false,
        ),
        operation(
            "provider_test",
            &["provider", "test"],
            WRITE,
            &[PROVIDER],
            Guard::Confirm,
            Idempotency::None,
            false,
        ),
        operation(
            "provider_test_models",
            &["provider", "test-models"],
            READ,
            &[PROVIDER],
            Guard::Direct,
            Idempotency::Idempotent,
            false,
        ),
        operation(
            "vendor_list",
            &["vendor", "list"],
            READ,
            &[],
            Guard::Direct,
            Idempotency::Idempotent,
            false,
        ),
        operation(
            "catalog_providers",
            &["catalog", "providers"],
            READ,
            &[],
            Guard::Direct,
            Idempotency::Idempotent,
            false,
        ),
        operation(
            "catalog_models",
            &["catalog", "models"],
            READ,
            &[],
            Guard::Direct,
            Idempotency::Idempotent,
            false,
        ),
        operation(
            "catalog_channel_models",
            &["catalog", "channel-models"],
            READ,
            &[],
            Guard::Direct,
            Idempotency::Idempotent,
            false,
        ),
        operation(
            "catalog_refresh",
            &["catalog", "refresh"],
            WRITE,
            &[],
            Guard::Confirm,
            Idempotency::None,
            false,
        ),
        operation(
            "model_change_list",
            &["model-change", "list"],
            READ,
            &[],
            Guard::Direct,
            Idempotency::Idempotent,
            false,
        ),
        operation(
            "model_change_get",
            &["model-change", "get"],
            READ,
            &[],
            Guard::Direct,
            Idempotency::Idempotent,
            false,
        ),
        operation(
            "provider_oauth_status",
            &["provider", "oauth-status"],
            READ,
            &[PROVIDER],
            Guard::Direct,
            Idempotency::Idempotent,
            false,
        ),
        operation(
            "provider_oauth_reconnect",
            &["provider", "oauth-reconnect"],
            WRITE,
            &[PROVIDER],
            Guard::Confirm,
            Idempotency::None,
            false,
        ),
        operation(
            "provider_oauth_logout",
            &["provider", "oauth-logout"],
            WRITE,
            &[PROVIDER],
            Guard::Confirm,
            Idempotency::None,
            false,
        ),
        operation(
            "provider_oauth_bind",
            &["provider", "oauth-bind"],
            WRITE,
            &[PROVIDER],
            Guard::Confirm,
            Idempotency::None,
            false,
        ),
        operation(
            "provider_update_oauth",
            &["provider", "update-oauth"],
            WRITE,
            &[PROVIDER],
            Guard::Confirm,
            Idempotency::None,
            false,
        ),
        operation(
            "oauth_init",
            &["oauth", "init"],
            WRITE,
            &[],
            Guard::Confirm,
            Idempotency::None,
            true,
        ),
        operation(
            "oauth_refresh_token",
            &["oauth", "refresh-token"],
            WRITE,
            &[],
            Guard::Confirm,
            Idempotency::None,
            false,
        ),
        operation(
            "oauth_status",
            &["oauth", "status"],
            READ,
            &[],
            Guard::Direct,
            Idempotency::Idempotent,
            false,
        ),
        operation(
            "oauth_cancel",
            &["oauth", "cancel"],
            WRITE,
            &[],
            Guard::Confirm,
            Idempotency::None,
            false,
        ),
        operation(
            "oauth_complete",
            &["oauth", "complete"],
            WRITE,
            &[],
            Guard::Confirm,
            Idempotency::None,
            true,
        ),
        operation(
            "oauth_proxy",
            &["oauth", "proxy"],
            WRITE,
            &[],
            Guard::Confirm,
            Idempotency::Idempotent,
            true,
        ),
    ];
    registry
}
pub(super) type Access = (
    Extension<AdminPrincipal>,
    Extension<Arc<dyn AdminAuthorizer>>,
);
pub(super) async fn authorize(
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
    auth.authorize(user, action, &AdminResourceRef::new("provider", id))
        .await?;
    Ok(())
}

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

const PROVIDER_SAVE_ERRORS: &[&str] = &[
    "PROVIDER_NAME_CONFLICT",
    "CATALOG_MODEL_NOT_FOUND",
    "CATALOG_CHANNEL_NOT_FOUND",
    "CATALOG_PROVIDER_NOT_FOUND",
    "CATALOG_FINGERPRINT_STALE",
    "CATALOG_SCOPE_REFRESH_FAILED",
];

#[utoipa::path(get,path="/providers",operation_id="provider_list",tag="provider",
responses((status=200,description="Provider list",body=ProvidersResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn list_providers(access: Access, State(gw): State<Gateway>) -> impl IntoResponse {
    if let Err(e) = authorize(&access, AdminAction::Read, None).await {
        return err(e);
    }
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
            page(data)
        }
        Err(e) => err(e),
    }
}

#[utoipa::path(get,path="/catalog/providers",operation_id="catalog_providers",tag="catalog",
responses((status=200,description="Catalog providers",body=CatalogProvidersResult),(status=304,description="Catalog unchanged"),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn catalog_providers_handler(
    access: Access,
    State(gw): State<Gateway>,
    headers: HeaderMap,
) -> axum::response::Response {
    if let Err(e) = authorize(&access, AdminAction::Read, None).await {
        return err(e);
    }
    let catalog = gw.admin().catalog_choices().await;
    catalog_json_response(
        &headers,
        &catalog.revision,
        &serde_json::json!({"data":{"revision":catalog.revision,"total":catalog.providers.len(),"items":catalog.providers,"generated_at":catalog.generated_at}}),
    )
}

#[utoipa::path(get,path="/catalog/models",operation_id="catalog_models",tag="catalog",
responses((status=200,description="Catalog models",body=CanonicalModelsResult),(status=304,description="Catalog unchanged"),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn canonical_models_handler(
    access: Access,
    State(gw): State<Gateway>,
    headers: HeaderMap,
) -> axum::response::Response {
    if let Err(e) = authorize(&access, AdminAction::Read, None).await {
        return err(e);
    }
    let catalog = gw.provider_catalog.canonical_models().await;
    catalog_json_response(
        &headers,
        &catalog.revision,
        &serde_json::json!({"data":{"revision":catalog.revision,"total":catalog.models.len(),"items":catalog.models,"generated_at":catalog.generated_at}}),
    )
}

#[utoipa::path(get,path="/catalog/providers/{vendor_id}/channels/{channel_id}/models",operation_id="catalog_channel_models",
    extensions(("x-stravia-domain-errors" = json!(["CATALOG_PROVIDER_NOT_FOUND", "CATALOG_CHANNEL_NOT_FOUND", "CATALOG_SCOPE_REFRESH_FAILED"]))),
    tag="catalog",
params(("vendor_id"=String, Path),("channel_id"=String, Path)),
responses((status=200,description="Catalog channel models",body=ChannelModelsResult),(status=304,description="Catalog unchanged"),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn catalog_models_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path((provider_id, channel_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> axum::response::Response {
    if let Err(e) = authorize(&access, AdminAction::Read, None).await {
        return err(e);
    }
    match gw.catalog_sync.catalog_models(&provider_id, &channel_id).await {
        Ok(catalog) => catalog_json_response(&headers, &catalog.revision, &serde_json::json!({"data":{"revision":catalog.revision,"total":catalog.models.len(),"items":catalog.models}})),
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

#[utoipa::path(post,path="/catalog/refresh",operation_id="catalog_refresh",
    extensions(("x-stravia-domain-errors" = json!(["CATALOG_REFRESH_FAILED"]))),
    tag="catalog",
responses((status=200,description="Catalog refresh",body=CatalogRefreshResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn catalog_refresh_handler(
    access: Access,
    State(gw): State<Gateway>,
) -> axum::response::Response {
    if let Err(e) = authorize(&access, AdminAction::Write, None).await {
        return err(e);
    }
    match gw.catalog_sync.refresh().await {
        Ok(summary) => Json(serde_json::json!({"data":summary})).into_response(),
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

#[utoipa::path(get,path="/catalog/providers/{provider_id}/logo",operation_id="catalog_provider_logo",tag="catalog",params(("provider_id"=String,Path)),responses((status=200,description="Provider icon",content((inline(BinaryBody)="image/png"),(inline(BinaryBody)="image/svg+xml"),(inline(BinaryBody)="image/jpeg"),(inline(BinaryBody)="image/webp"),(inline(BinaryBody)="image/gif"),(inline(BinaryBody)="image/x-icon"))),(status=404,description="Provider logo unavailable"),(status=400,description="Invalid provider ID")))]
pub(super) async fn catalog_logo_handler(
    State(gw): State<Gateway>,
    Path(provider_id): Path<String>,
    uri: axum::extract::OriginalUri,
) -> axum::response::Response {
    if !uri.path().ends_with(&format!("/{provider_id}/logo"))
        || stravia_core::provider_catalog::validate_provider_id(&provider_id).is_err()
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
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

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct VendorMetadataQuery {
    #[serde(default)]
    selectable: bool,
}

#[utoipa::path(get,path="/vendors",operation_id="vendor_list",tag="vendor",
params(("selectable"=Option<bool>,Query)),
responses((status=200,description="Vendor list",body=VendorsResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn list_vendor_metadata(
    access: Access,
    State(gw): State<Gateway>,
    Query(query): Query<VendorMetadataQuery>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&access, AdminAction::Read, None).await {
        return err(e);
    }
    let result = if query.selectable {
        gw.admin().list_selectable_vendor_metadata().await
    } else {
        gw.admin().list_vendor_metadata().await
    };
    match result {
        Ok(vendors) => page(vendors),
        Err(e) => err(e),
    }
}

#[utoipa::path(get,path="/providers/{provider_id}",operation_id="provider_get",tag="provider",
params(("provider_id"=String, Path)),
responses((status=200,description="Provider get",body=ManagedProviderResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn get_provider_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&access, AdminAction::Read, Some(&id)).await {
        return err(e);
    }
    match gw.admin().get_provider(&id).await {
        Ok(v) => match provider_value(&gw, v).await {
            Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
            Err(error) => err(error),
        },
        Err(e) => err(e),
    }
}

#[utoipa::path(post,path="/providers",operation_id="provider_create",
    extensions(("x-stravia-domain-errors" = json!(PROVIDER_SAVE_ERRORS))),
    tag="provider",
request_body=NewProvider,
responses((status=200,description="Provider create",body=ManagedProviderResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn create_provider_handler(
    access: Access,
    State(gw): State<Gateway>,
    Json(input): Json<CreateProvider>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&access, AdminAction::Write, None).await {
        return err(e);
    }
    match gw.admin().create_provider(input).await {
        Ok(v) => match provider_value(&gw, v).await {
            Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
            Err(error) => err(error.context(OperationCommitted)),
        },
        // Catalog 选择过期(服务或渠道被目录新 revision 移除/变更)由 err() 里的
        // 类型化 CatalogError 映射为 404/409 + code,前端据此提示重新选择。
        Err(e) => err(e),
    }
}

#[utoipa::path(post,path="/providers/actions/configuration-preview",operation_id="provider_preview",tag="provider",
request_body=PreviewInput,
responses((status=200,description="Provider preview",body=ConfigurationPreviewResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn preview_provider_configuration_handler(
    access: Access,
    State(gw): State<Gateway>,
    Json(input): Json<stravia_admin::ProviderConfigurationPreviewInput>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&access, AdminAction::Read, None).await {
        return err(e);
    }
    match gw.admin().preview_provider_configuration(input).await {
        Ok(preview) => Json(serde_json::json!({ "data": preview })).into_response(),
        Err(error) => err(error),
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct CopyInput {
    #[schema(value_type = String, format = "uuid")]
    request_id: uuid::Uuid,
    copy_targets: bool,
    session_id: Option<String>,
    #[schema(value_type = NewProvider)]
    input: CreateProvider,
}

#[utoipa::path(post,path="/providers/{provider_id}/connect-copy",operation_id="provider_copy",tag="provider",
params(("provider_id"=String, Path)),
request_body=CopyInput,
responses((status=200,description="Use a fresh UUID v4. On uncertain outcome, query copies by source and request_id; never resubmit automatically.",body=CopyReceiptResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn connect_provider_copy_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(source): Path<String>,
    Json(request): Json<CopyInput>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&access, AdminAction::Write, Some(&source)).await {
        return err(e);
    }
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
    if !published {
        return err(anyhow::Error::msg("copy publication failed").context(OperationCommitted));
    }
    Json(serde_json::json!({"data":{"provider":provider,"published":published,"commit_state":"committed","request_id":request.request_id}})).into_response()
}
#[utoipa::path(get,path="/providers/{provider_id}/copies/{request_id}",operation_id="provider_copy_status",tag="provider",
params(("provider_id"=String, Path),("request_id"=String, Path,format="uuid")),
responses((status=200,description="Committed copy. Receipts are instance-local for 30 minutes; a missing receipt does not prove failure.",body=CopyStatusResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn provider_copy_status_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path((source, request_id)): Path<(String, uuid::Uuid)>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&access, AdminAction::Read, Some(&source)).await {
        return err(e);
    }
    match gw.admin().provider_copy_status(&source, request_id).await {
        Ok(provider) => Json(serde_json::json!({"data":{"provider":provider,"commit_state":"committed","request_id":request_id}})).into_response(),
        Err(error) => err(error),
    }
}

#[utoipa::path(post,path="/providers/actions/publish-bindings",operation_id="provider_publish_bindings",tag="provider",
responses((status=204,description="Provider publish bindings"),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn publish_provider_bindings_handler(
    access: Access,
    State(gw): State<Gateway>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&access, AdminAction::Write, None).await {
        return err(e);
    }
    match gw.admin().publish_provider_bindings().await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => err(error),
    }
}

#[utoipa::path(patch,path="/providers/{provider_id}",operation_id="provider_update",
    extensions(("x-stravia-domain-errors" = json!(PROVIDER_SAVE_ERRORS))),
    tag="provider",
params(("provider_id"=String, Path)),
request_body=ProviderPatch,
responses((status=200,description="Provider update",body=ManagedProviderResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn update_provider_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<UpdateProvider>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&access, AdminAction::Write, Some(&id)).await {
        return err(e);
    }
    match gw.admin().update_provider(&id, input).await {
        Ok(v) => match provider_value(&gw, v).await {
            Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
            Err(error) => err(error.context(OperationCommitted)),
        },
        Err(e) => err(e),
    }
}

#[utoipa::path(delete,path="/providers/{provider_id}",operation_id="provider_delete",tag="provider",
params(("provider_id"=String, Path)),
responses((status=204,description="Provider delete"),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn delete_provider_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&access, AdminAction::Delete, Some(&id)).await {
        return err(e);
    }
    match gw.admin().delete_provider(&id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => err(e),
    }
}

#[utoipa::path(post,path="/providers/{provider_id}/test",operation_id="provider_test",tag="provider",
params(("provider_id"=String, Path)),
request_body=CheckInput,
responses((status=200,description="Provider test",body=ConnectionTestResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn test_provider_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    body: Option<Json<ProviderConnectionCheckInput>>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&access, AdminAction::Write, Some(&id)).await {
        return err(e);
    }
    let input = body.map(|Json(input)| input).unwrap_or_default();
    match gw.admin().test_provider(&id, input).await {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => err(e),
    }
}

/// POST /providers/{id}/account-hold/links: probe without resuming. Missing
/// providers return 404; an empty object means no safe links are available.
/// Only active appeals can supply missing links from storage.
#[utoipa::path(post,path="/providers/{provider_id}/account-hold/links",operation_id="provider_account_links",tag="provider",
params(("provider_id"=String,Path)),
responses((status=200,description="Provider account links",body=HoldLinks),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn provider_account_hold_links_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(error) = authorize(&access, AdminAction::Read, Some(&id)).await {
        return super::err(error);
    }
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
#[utoipa::path(post,path="/providers/{provider_id}/account-hold/resume",operation_id="provider_account_resume",tag="provider",
params(("provider_id"=String,Path)),request_body=HoldResume,
responses((status=200,description="Provider account resume",body=HoldStatus),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn resume_provider_account_hold_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    body: Option<Json<stravia_admin::provider_account_hold::ProviderAccountHoldResumeInput>>,
) -> impl IntoResponse {
    if let Err(error) = authorize(&access, AdminAction::Write, Some(&id)).await {
        return super::err(error);
    }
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

#[utoipa::path(get,path="/providers/{provider_id}/test-models",operation_id="provider_test_models",tag="provider",
params(("provider_id"=String, Path)),
responses((status=200,description="Provider test models",body=TestModelsResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn test_provider_models_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&access, AdminAction::Read, Some(&id)).await {
        return err(e);
    }
    match gw.admin().test_provider_models(&id).await {
        Ok(v) => page(v),
        Err(e) => err(e),
    }
}

#[utoipa::path(get,path="/providers/{provider_id}/models",operation_id="provider_model_list",tag="provider",
params(("provider_id"=String,Path)),
responses((status=200,description="Provider model list",body=Inventory),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn provider_models_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> axum::response::Response {
    if let Err(error) = authorize(&access, AdminAction::Read, Some(&id)).await {
        return super::err(error);
    }
    match gw.admin().list_provider_models(&id).await {
        Ok(models) => {
            let mut data = serde_json::json!({"items":models.models,"total":models.models.len(),"allowance_suspensions":models.allowance_suspensions});
            if !models.fingerprint_statuses.is_empty() {
                data["fingerprint_statuses"] = serde_json::json!(models.fingerprint_statuses);
            }
            if !models.model_routing_holds.is_empty() {
                data["model_routing_holds"] = serde_json::json!(models.model_routing_holds);
            }
            Json(serde_json::json!({"data":data})).into_response()
        }
        Err(error) => provider_model_err(error),
    }
}

#[utoipa::path(delete,path="/providers/{provider_id}/model-allowance-suspension",operation_id="provider_model_unpause",tag="provider",
params(("provider_id"=String,Path),ProviderModelQuery),
responses((status=204,description="Completed"),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn clear_provider_model_allowance_suspensions_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Query(query): Query<ProviderModelQuery>,
) -> axum::response::Response {
    if let Err(error) = authorize(&access, AdminAction::Write, Some(&id)).await {
        return super::err(error);
    }
    match gw
        .admin()
        .clear_provider_model_allowance_suspensions(&id, Some(&query.model_id))
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => err(error),
    }
}

#[utoipa::path(post,path="/providers/{provider_id}/models/actions/unpause-all",operation_id="provider_model_unpause_all",tag="provider",
params(("provider_id"=String,Path)),
responses((status=204,description="Completed"),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn unpause_all_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> axum::response::Response {
    if let Err(error) = authorize(&access, AdminAction::Write, Some(&id)).await {
        return super::err(error);
    }
    match gw
        .admin()
        .clear_provider_model_allowance_suspensions(&id, None)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => err(error),
    }
}

#[utoipa::path(post,path="/providers/{provider_id}/models/sync",operation_id="provider_model_sync",tag="provider",
params(("provider_id"=String,Path)),
responses((status=200,description="Provider model sync",body=SyncReport),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn sync_provider_models_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> axum::response::Response {
    if let Err(error) = authorize(&access, AdminAction::Write, Some(&id)).await {
        return super::err(error);
    }
    match gw.admin().sync_provider_models(&id).await {
        Ok(summary) => Json(serde_json::json!({ "data": summary })).into_response(),
        Err(error) => provider_model_err(error),
    }
}

#[utoipa::path(get,path="/providers/{provider_id}/models/sync-state",operation_id="provider_model_sync_state",tag="provider",
params(("provider_id"=String,Path)),
responses((status=200,description="Provider model sync state",body=SyncState),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn provider_model_sync_state_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> axum::response::Response {
    if let Err(error) = authorize(&access, AdminAction::Read, Some(&id)).await {
        return super::err(error);
    }
    match gw.admin().provider_model_sync_state(&id).await {
        Ok(state) => Json(serde_json::json!({ "data": state })).into_response(),
        Err(error) => provider_model_err(error),
    }
}

#[utoipa::path(patch,path="/providers/{provider_id}/models/sync-state",operation_id="provider_model_update_sync_state",tag="provider",
params(("provider_id"=String,Path)),request_body=SyncPatch,
responses((status=200,description="Provider model update sync state",body=SyncState),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn update_provider_model_sync_state_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<UpdateProviderModelSyncState>,
) -> axum::response::Response {
    if let Err(error) = authorize(&access, AdminAction::Write, Some(&id)).await {
        return super::err(error);
    }
    match gw
        .admin()
        .update_provider_model_sync_state(&id, input)
        .await
    {
        Ok(state) => Json(serde_json::json!({ "data": state })).into_response(),
        Err(error) => provider_model_err(error),
    }
}

#[utoipa::path(get,path="/model-changes",operation_id="model_change_list",tag="model-change",
params(("provider_id"=Option<String>,Query),("type"=Option<String>,Query),("source"=Option<String>,Query),("q"=Option<String>,Query),("cursor"=Option<String>,Query),("limit"=Option<usize>,Query)),
responses((status=200,description="Change history; total counts this cursor page.",body=ModelChangesResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn list_model_changes_handler(
    access: Access,
    State(gw): State<Gateway>,
    Query(query): Query<ModelChangeQuery>,
) -> axum::response::Response {
    if let Err(e) = authorize(&access, AdminAction::Read, None).await {
        return err(e);
    }
    match gw.admin().list_model_changes(query).await {
        Ok(page) => Json(serde_json::json!({"data":{"total":page.records.len(),"items":page.records,"next_cursor":page.next_cursor}})).into_response(),
        Err(error) => provider_model_err(error),
    }
}

#[utoipa::path(get,path="/model-changes/{change_id}",operation_id="model_change_get",tag="model-change",
params(("change_id"=String, Path)),
responses((status=200,description="Model change get",body=ChangeRecordResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn get_model_change_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> axum::response::Response {
    if let Err(e) = authorize(&access, AdminAction::Read, None).await {
        return err(e);
    }
    match gw.admin().get_model_change(&id).await {
        Ok(record) => Json(serde_json::json!({ "data": record })).into_response(),
        Err(error) => provider_model_err(error),
    }
}

#[utoipa::path(post,path="/providers/{provider_id}/model/prepare",operation_id="provider_model_prepare",tag="provider",
params(("provider_id"=String,Path)),request_body=PrepareProviderModelRequest,
responses((status=200,description="Provider model prepare",body=Prepared),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn prepare_provider_model_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<PrepareProviderModelRequest>,
) -> axum::response::Response {
    if let Err(error) = authorize(&access, AdminAction::Read, Some(&id)).await {
        return super::err(error);
    }
    match gw
        .admin()
        .prepare_provider_model(&id, &input.model_id, input.template_id.as_deref())
        .await
    {
        Ok(model) => Json(serde_json::json!({ "data": model })).into_response(),
        Err(error) => provider_model_err(error),
    }
}

#[utoipa::path(get,path="/providers/{provider_id}/model",operation_id="provider_model_get",tag="provider",
params(("provider_id"=String,Path),ProviderModelQuery),
responses((status=200,description="Provider model get",body=Detail),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn get_provider_model_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Query(query): Query<ProviderModelQuery>,
) -> axum::response::Response {
    if let Err(error) = authorize(&access, AdminAction::Read, Some(&id)).await {
        return super::err(error);
    }
    match gw.admin().get_provider_model(&id, &query.model_id).await {
        Ok(model) => Json(serde_json::json!({ "data": model })).into_response(),
        Err(error) => provider_model_err(error),
    }
}

#[utoipa::path(post,path="/providers/{provider_id}/models",operation_id="provider_model_create",tag="provider",
params(("provider_id"=String,Path)),request_body=CreateProviderModelRequest,
responses((status=201,description="Provider model create",body=Detail),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn create_provider_model_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<CreateProviderModelRequest>,
) -> axum::response::Response {
    if let Err(error) = authorize(&access, AdminAction::Write, Some(&id)).await {
        return super::err(error);
    }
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

#[utoipa::path(patch,path="/providers/{provider_id}/model",operation_id="provider_model_update",tag="provider",
params(("provider_id"=String,Path)),request_body=UpdateProviderModelRequest,
responses((status=200,description="Provider model update",body=Detail),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn update_provider_model_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<UpdateProviderModelRequest>,
) -> axum::response::Response {
    if let Err(error) = authorize(&access, AdminAction::Write, Some(&id)).await {
        return super::err(error);
    }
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

#[utoipa::path(patch,path="/providers/{provider_id}/model/selection",operation_id="provider_model_select",tag="provider",
params(("provider_id"=String,Path)),request_body=UpdateProviderModelSelectionRequest,
responses((status=200,description="Provider model select",body=Detail),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn update_provider_model_selection_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<UpdateProviderModelSelectionRequest>,
) -> axum::response::Response {
    if let Err(error) = authorize(&access, AdminAction::Write, Some(&id)).await {
        return super::err(error);
    }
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

#[utoipa::path(post,path="/providers/{provider_id}/model/restore-sync",operation_id="provider_model_restore_sync",
    extensions(("x-stravia-domain-errors" = json!(["PROVIDER_MODEL_FIELD_NOT_PINNED"]))),
    tag="provider",
params(("provider_id"=String,Path)),request_body=RestoreProviderModelSyncRequest,
responses((status=200,description="Provider model restore sync",body=Detail),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn restore_provider_model_sync_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<RestoreProviderModelSyncRequest>,
) -> axum::response::Response {
    if let Err(error) = authorize(&access, AdminAction::Write, Some(&id)).await {
        return super::err(error);
    }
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

#[utoipa::path(delete,path="/providers/{provider_id}/model",operation_id="provider_model_delete",tag="provider",
params(("provider_id"=String,Path),ProviderModelQuery),
responses((status=204,description="Completed"),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn delete_provider_model_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Query(query): Query<ProviderModelQuery>,
) -> axum::response::Response {
    if let Err(error) = authorize(&access, AdminAction::Delete, Some(&id)).await {
        return super::err(error);
    }
    match gw
        .admin()
        .delete_manual_provider_model(&id, &query.model_id)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => provider_model_err(error),
    }
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub(super) struct ProviderModelQuery {
    model_id: String,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct PrepareProviderModelRequest {
    model_id: String,
    template_id: Option<String>,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct CreateProviderModelRequest {
    model_id: String,
    #[schema(value_type = ProviderModelSpecification)]
    metadata: serde_json::Value,
    #[serde(default)]
    template_id: Option<String>,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct UpdateProviderModelRequest {
    model_id: String,
    revision: i64,
    #[schema(value_type = ProviderModelChanges)]
    changes: std::collections::BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct UpdateProviderModelSelectionRequest {
    model_id: String,
    #[schema(value_type=SelectionPolicy)]
    policy: ProviderModelSelectionPolicy,
    revision: i64,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct RestoreProviderModelSyncRequest {
    model_id: String,
    revision: i64,
    #[serde(default)]
    /// Pinned field paths to restore, including `limit.context` and `limit.output`.
    fields: Vec<String>,
}

#[utoipa::path(get,path="/providers/{provider_id}/model-capabilities",operation_id="provider_model_capabilities",tag="provider",
params(("provider_id"=String,Path),ProviderModelQuery),
responses((status=200,description="Provider model capabilities",body=Capabilities),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn provider_model_capabilities_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Query(query): Query<ProviderModelQuery>,
) -> impl IntoResponse {
    if let Err(error) = authorize(&access, AdminAction::Read, Some(&id)).await {
        return super::err(error);
    }
    match gw
        .admin()
        .get_model_capabilities(&id, &query.model_id)
        .await
    {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => err(e),
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SessionInput {
    vendor_id: String,
    channel: String,
    #[serde(default = "stravia_core::outbound_proxy::default_proxy_mode")]
    proxy_mode: String,
    base_url: String,
    #[schema(value_type = CallbackMode)]
    callback_mode: OAuthCallbackMode,
    locale: Option<String>,
    provider_id: Option<String>,
    protocol: Option<String>,
    #[serde(default)]
    options: std::collections::BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    credentials: std::collections::BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct RefreshInput {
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

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct NewOAuthProvider {
    session_id: String,
    #[schema(value_type = NewProvider)]
    input: CreateProvider,
}

#[utoipa::path(post,path="/oauth/sessions/init",operation_id="oauth_init",tag="oauth",
request_body=SessionInput,
responses((status=200,description="OAuth init",body=OAuthInitResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn init_oauth_session_handler(
    access: Access,
    Extension(callbacks): Extension<OAuthCallbackManager>,
    Json(input): Json<SessionInput>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&access, AdminAction::Write, None).await {
        return err(e);
    }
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
        Err(e) => err(e),
    }
}

#[utoipa::path(post,path="/oauth/sessions/refresh-token",operation_id="oauth_refresh_token",
    extensions(("x-stravia-domain-errors" = json!(["AUTH_REFRESH_TOKEN_REQUIRED", "AUTH_REFRESH_TOKEN_NOT_SUPPORTED"]))),
    tag="oauth",
request_body=RefreshInput,
responses((status=200,description="OAuth refresh token",body=OAuthReadyResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn refresh_token_oauth_session_handler(
    access: Access,
    State(gw): State<Gateway>,
    Json(input): Json<RefreshInput>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&access, AdminAction::Write, None).await {
        return err(e);
    }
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
        Err(e) => err(e),
    }
}

// CLI 轮询只返回状态。完整授权链接可能嵌入设备码，原始上游错误也可能回显凭据。
fn cli_oauth_status(mut status: AuthSessionStatusData) -> serde_json::Value {
    use super::cli::public_url;
    match &mut status {
        AuthSessionStatusData::Pending {
            redirect_uri,
            last_error,
            ..
        } => {
            if last_error
                .as_deref()
                .is_some_and(observation_output::sensitive)
            {
                *last_error = None;
            }
            *redirect_uri = public_url(redirect_uri).unwrap_or_default();
        }
        AuthSessionStatusData::Ready { resource_url, .. } => {
            *resource_url = resource_url.as_deref().and_then(public_url);
        }
        AuthSessionStatusData::Error { message, .. } => {
            if observation_output::sensitive(message) {
                "OAuth session failed.".clone_into(message);
            }
        }
        AuthSessionStatusData::Exchanging { .. } => {}
    }
    let mut data = serde_json::json!(status);
    if let Some(fields) = data.as_object_mut() {
        fields.remove("user_code");
        fields.remove("auth_url");
    }
    data
}

#[test]
fn cli_oauth_status_does_not_repeat_grant_or_credentials() {
    let pending = serde_json::from_value(serde_json::json!({
        "status":"pending", "vendor_id":"test", "channel":"oauth", "flow":"device_code",
        "auth_url":"https://example.invalid/device?user_code=sentinel", "user_code":"sentinel",
        "callback_mode":"manual", "listener_state":"pending", "redirect_uri":"http://localhost/callback",
        "last_error":"refresh_token=sentinel", "expires_in":123, "interval":5
    })).unwrap();
    let data = cli_oauth_status(pending);
    assert_eq!(data["expires_in"], 123);
    assert_eq!(data["redirect_uri"], "http://localhost/callback");
    assert!(data.get("user_code").is_none() && data.get("auth_url").is_none());
    assert!(!data.to_string().contains("sentinel"));
    let ready = cli_oauth_status(AuthSessionStatusData::Ready {
        expires_in: 123,
        resource_url: Some("https://example.invalid/base?access_token=sentinel".into()),
    });
    assert_eq!(ready["resource_url"], "https://example.invalid/base");
}

#[utoipa::path(get,path="/oauth/sessions/{session_id}/status",operation_id="oauth_status",tag="oauth",
params(("session_id"=String, Path)),
responses((status=200,description="OAuth status",body=OAuthStatusResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn get_oauth_session_status_handler(
    access: Access,
    cli: Option<Extension<cli::CliRequest>>,
    State(gw): State<Gateway>,
    Extension(callbacks): Extension<OAuthCallbackManager>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&access, AdminAction::Read, None).await {
        return err(e);
    }
    match gw.admin().get_oauth_session_status(&id).await {
        Ok(v) => {
            if matches!(
                &v,
                AuthSessionStatusData::Ready { .. } | AuthSessionStatusData::Error { .. }
            ) {
                callbacks.release_if_terminal(&id).await;
            }
            let data = if cli.is_some() {
                cli_oauth_status(v)
            } else {
                serde_json::json!(v)
            };
            Json(serde_json::json!({ "data": data })).into_response()
        }
        Err(e) => err(e),
    }
}

#[utoipa::path(post,path="/oauth/sessions/{session_id}/cancel",operation_id="oauth_cancel",tag="oauth",
params(("session_id"=String, Path)),
responses((status=204,description="OAuth cancel"),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn cancel_oauth_session_handler(
    access: Access,
    Extension(callbacks): Extension<OAuthCallbackManager>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&access, AdminAction::Write, None).await {
        return err(e);
    }
    match callbacks.cancel_session(&id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => err(e),
    }
}

#[utoipa::path(post,path="/oauth/sessions/{session_id}/complete",operation_id="oauth_complete",tag="oauth",
params(("session_id"=String, Path)),
request_body=CompletionInput,
responses((status=200,description="OAuth complete",body=OAuthStatusResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn complete_oauth_session_handler(
    access: Access,
    State(gw): State<Gateway>,
    Extension(callbacks): Extension<OAuthCallbackManager>,
    Path(id): Path<String>,
    Json(input): Json<AuthCompletionInput>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&access, AdminAction::Write, None).await {
        return err(e);
    }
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
            err(e)
        }
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct UpdateOAuthSessionRequest {
    proxy_mode: String,
}

#[utoipa::path(put,path="/oauth/sessions/{session_id}/proxy",operation_id="oauth_proxy",tag="oauth",
params(("session_id"=String, Path)),
request_body=UpdateOAuthSessionRequest,
responses((status=200,description="OAuth proxy",body=OAuthStatusResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn update_oauth_session_proxy_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<UpdateOAuthSessionRequest>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&access, AdminAction::Write, None).await {
        return err(e);
    }
    match gw
        .admin()
        .update_oauth_session_proxy(&id, &input.proxy_mode)
        .await
    {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => err(e),
    }
}

#[utoipa::path(post,path="/providers/actions/create-oauth",operation_id="provider_create_oauth",
    extensions(("x-stravia-domain-errors" = json!(PROVIDER_SAVE_ERRORS))),
    tag="provider",
request_body=NewOAuthProvider,
responses((status=200,description="Consumes a ready session and creates the connection atomically. Reconcile an uncertain result via provider list; do not replay.",body=CreatedOAuthResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn create_oauth_provider_handler(
    access: Access,
    State(gw): State<Gateway>,
    Json(input): Json<NewOAuthProvider>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&access, AdminAction::Write, None).await {
        return err(e);
    }
    match gw
        .admin()
        .create_provider_with_oauth_session(&input.session_id, input.input)
        .await
    {
        Ok(v) => saved_connection(&gw, v, input.session_id, ConnectionCommit::Committed).await,
        Err(e) => err(e),
    }
}

#[utoipa::path(get,path="/providers/{provider_id}/oauth/status",operation_id="provider_oauth_status",tag="provider",
params(("provider_id"=String, Path)),
responses((status=200,description="Provider OAuth status",body=OAuthConnectionResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn get_provider_oauth_status_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&access, AdminAction::Read, Some(&id)).await {
        return err(e);
    }
    match gw.admin().get_provider_oauth_status(&id).await {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => err(e),
    }
}

#[utoipa::path(post,path="/providers/{provider_id}/oauth/reconnect",operation_id="provider_oauth_reconnect",tag="provider",
params(("provider_id"=String, Path)),
responses((status=200,description="Provider OAuth reconnect",body=OAuthConnectionResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn reconnect_provider_oauth_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&access, AdminAction::Write, Some(&id)).await {
        return err(e);
    }
    match gw.admin().reconnect_provider_oauth(&id).await {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => err(e),
    }
}

#[utoipa::path(post,path="/providers/{provider_id}/oauth/logout",operation_id="provider_oauth_logout",tag="provider",
params(("provider_id"=String, Path)),
responses((status=200,description="Provider OAuth logout",body=OAuthConnectionResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn logout_provider_oauth_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&access, AdminAction::Write, Some(&id)).await {
        return err(e);
    }
    match gw.admin().logout_provider_oauth(&id).await {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => err(e),
    }
}

#[derive(serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct BindProviderOAuthRequest {
    session_id: String,
}

#[utoipa::path(post,path="/providers/{provider_id}/oauth/bind",operation_id="provider_oauth_bind",tag="provider",
params(("provider_id"=String, Path)),
request_body=BindProviderOAuthRequest,
responses((status=200,description="Provider OAuth bind",body=ManagedProviderResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn bind_provider_oauth_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<BindProviderOAuthRequest>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&access, AdminAction::Write, Some(&id)).await {
        return err(e);
    }
    match gw
        .admin()
        .bind_provider_with_oauth_session(&id, &input.session_id)
        .await
    {
        Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
        Err(e) => err(e),
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct OAuthProviderPatch {
    session_id: String,
    #[schema(value_type = ProviderPatch)]
    input: UpdateProvider,
}

#[utoipa::path(patch,path="/providers/{provider_id}/oauth",operation_id="provider_update_oauth",
    extensions(("x-stravia-domain-errors" = json!(PROVIDER_SAVE_ERRORS))),
    tag="provider",
params(("provider_id"=String, Path)),
request_body=OAuthProviderPatch,
responses((status=200,description="Partial means configuration saved but binding incomplete. Check provider OAuth status and session status with the returned IDs; do not repeat the patch.",body=SavedConnectionResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn update_oauth_provider_handler(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<OAuthProviderPatch>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&access, AdminAction::Write, Some(&id)).await {
        return err(e);
    }
    let (provider, state) = match gw
        .admin()
        .update_provider_with_oauth_session(&id, input.input, &input.session_id)
        .await
    {
        Ok(stravia_admin::ProviderOAuthSave::Committed(provider)) => {
            (provider, ConnectionCommit::Committed)
        }
        Ok(stravia_admin::ProviderOAuthSave::Partial(provider)) => {
            (provider, ConnectionCommit::Partial)
        }
        Err(e) => return err(e),
    };
    saved_connection(&gw, provider, input.session_id, state).await
}

async fn saved_connection(
    gw: &Gateway,
    provider: Provider,
    session_id: String,
    state: ConnectionCommit,
) -> axum::response::Response {
    match provider_value(gw, provider).await {
        Ok(value) => Json(serde_json::json!({"data":{
            "provider_id":value.get("id"),"provider":value,"commit_state":state,"session_id":session_id
        }})).into_response(),
        Err(e) => err(e.context(OperationCommitted)),
    }
}
fn page<T: serde::Serialize>(items: Vec<T>) -> axum::response::Response {
    Json(serde_json::json!({"data":{"total":items.len(),"items":items}})).into_response()
}
