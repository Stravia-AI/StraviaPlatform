use super::account_preferences::schema::*;
use super::projects::schema::ResetSchedule;
use super::providers::schema::*;
use super::providers::{Access, authorize};
use super::*;
use stravia_admin::GatewayAdminExt;
use stravia_admin::identity::AdminAction;
use stravia_admin::identity::{AdminAuthorizer, AdminPrincipal};
use stravia_admin::{ProviderCostPlanInput, provider_cost_plan_value};
use stravia_api_contract::ErrorEnvelope;
use stravia_core::storage::traits::UserSpendChange;

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct CurrencyInput {
    pub symbol: String,
    pub usd_rate: String,
}

/// Preview the next UTC reset without saving the policy. Invalid policies return 4xx.
#[utoipa::path(post,path="/spend/preview",operation_id="spend_preview",tag="account",request_body=ResetSchedule,
responses((status=200,description="spend preview",body=SpendPreviewResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn preview_spend_reset(
    Json(policy): Json<stravia_core::spend_reset::SpendResetPolicy>,
) -> impl IntoResponse {
    match stravia_admin::AdminService::preview_spend_reset(&policy) {
        Ok(next) => Json(serde_json::json!({ "data": { "next_reset_at": next } })).into_response(),
        Err(e) => err(e),
    }
}

/// 返回当前用户额度、计划与可编辑状态；不接受外部用户 ID。
#[utoipa::path(get,path="/user-quota/spend",operation_id="user_quota_spend_get",tag="account",
responses((status=200,description="quota spend",body=UserSpendResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn get_user_spend(
    State(gw): State<Gateway>,
    Extension(principal): Extension<AdminPrincipal>,
    Extension(auth): Extension<Arc<dyn AdminAuthorizer>>,
) -> impl IntoResponse {
    user_spend(gw, principal, auth, None).await
}

/// 更新当前用户额度或计划，未授权返回 403，输入无效时不写入。
#[utoipa::path(put,path="/user-quota/spend",operation_id="user_quota_spend_update",tag="account",request_body=UserSpendPatch,
responses((status=200,description="quota set-spend",body=UserSpendResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn put_user_spend(
    State(gw): State<Gateway>,
    Extension(principal): Extension<AdminPrincipal>,
    Extension(auth): Extension<Arc<dyn AdminAuthorizer>>,
    Json(input): Json<UpdateUserSpend>,
) -> impl IntoResponse {
    user_spend(gw, principal, auth, Some(UserSpendChange::Update(input))).await
}

/// 仅清零当前用户的累计金额并返回最新额度；未授权返回 403。
#[utoipa::path(post,path="/user-quota/spend/reset",operation_id="user_quota_spend_reset",tag="account",
responses((status=200,description="quota reset-spend",body=UserSpendResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn reset_user_spend(
    State(gw): State<Gateway>,
    Extension(principal): Extension<AdminPrincipal>,
    Extension(auth): Extension<Arc<dyn AdminAuthorizer>>,
) -> impl IntoResponse {
    user_spend(gw, principal, auth, Some(UserSpendChange::Reset)).await
}

async fn user_spend(
    gw: Gateway,
    principal: AdminPrincipal,
    auth: Arc<dyn AdminAuthorizer>,
    change: Option<UserSpendChange>,
) -> impl IntoResponse {
    match gw
        .admin()
        .user_spend(&principal, auth.as_ref(), change)
        .await
    {
        Ok(data) => Json(serde_json::json!({"data": data})).into_response(),
        Err(e) => err(e),
    }
}

#[utoipa::path(get,path="/currency",operation_id="currency_get",tag="account",
responses((status=200,description="currency get",body=CurrencyResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn get_currency(State(gw): State<Gateway>) -> impl IntoResponse {
    match gw.admin().custom_currency().await {
        Ok(custom) => Json(serde_json::json!({ "data": { "custom": custom } })).into_response(),
        Err(e) => err(e),
    }
}

#[utoipa::path(put,path="/currency",operation_id="currency_set",tag="account",request_body=CurrencyInput,
responses((status=200,description="currency set",body=CurrencySaved),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn put_currency(
    State(gw): State<Gateway>,
    Json(input): Json<CurrencyInput>,
) -> impl IntoResponse {
    match gw
        .admin()
        .save_custom_currency(&input.symbol, &input.usd_rate)
        .await
    {
        Ok(custom) => Json(serde_json::json!({ "data": { "custom": custom } })).into_response(),
        Err(e) => err(e),
    }
}

#[utoipa::path(get,path="/providers/{provider_id}/cost-plans",operation_id="provider_cost_list",tag="provider",
params(("provider_id"=String,Path)),
responses((status=200,description="Provider cost list",body=CostPlans),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn list_cost_plans(
    access: Access,
    State(gw): State<Gateway>,
    Path(provider_id): Path<String>,
) -> impl IntoResponse {
    if let Err(error) = authorize(&access, AdminAction::Read, Some(&provider_id)).await {
        return super::err(error);
    }
    let plans = match gw.admin().provider_cost_plans(&provider_id).await {
        Ok(plans) => plans,
        Err(e) => return err(e),
    };
    let mut data = Vec::with_capacity(plans.len());
    for plan in &plans {
        match provider_cost_plan_value(plan) {
            Ok(value) => data.push(value),
            Err(e) => return err(e),
        }
    }
    Json(serde_json::json!({ "data": {"total":data.len(),"items":data} })).into_response()
}

#[utoipa::path(post,path="/providers/{provider_id}/cost-plans",operation_id="provider_cost_append",tag="provider",
params(("provider_id"=String,Path)),request_body=CostInput,
responses((status=200,description="Provider cost append",body=CostPlanResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn append_cost_plan(
    access: Access,
    State(gw): State<Gateway>,
    Path(provider_id): Path<String>,
    Json(input): Json<ProviderCostPlanInput>,
) -> impl IntoResponse {
    if let Err(error) = authorize(&access, AdminAction::Write, Some(&provider_id)).await {
        return super::err(error);
    }
    match gw
        .admin()
        .append_provider_cost_plan(&provider_id, input)
        .await
    {
        Ok(plan) => match provider_cost_plan_value(&plan) {
            Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
            Err(e) => err(e.context(stravia_admin::OperationCommitted)),
        },
        Err(e) => err(e),
    }
}
