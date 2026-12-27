use axum::response::Response;
use stravia_admin::GatewayAdminExt;
use stravia_admin::identity::{
    AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef, AdminSession,
};
use stravia_admin::{
    CredentialDiscoveryError, CredentialDiscoveryQuery, CredentialDiscoveryReuseQuery,
    CredentialVisibility,
};
use stravia_credential_protection::{CustomRuleError, CustomRuleInput, DisabledRulesError};

use super::*;

mod schema;
use crate::operations::OperationRegistry;
use schema::*;
use serde::Serialize;
use stravia_api_contract::{
    Action, ErrorEnvelope, ExecutableTask, Guard, Idempotency, OperationMeta, Permission, TaskSpec,
};
use utoipa::ToSchema;

const RESOURCE: &str = "reversible_redaction";
// 保留完整主体；投影后的 AdminSession 没有项目范围，不能单独作为全局授权依据。
async fn authorize_resource(
    State((action, discovery)): State<(AdminAction, bool)>,
    Extension(user): Extension<AdminPrincipal>,
    Extension(authorizer): Extension<Arc<dyn AdminAuthorizer>>,
    Path(params): Path<Vec<(String, String)>>,
    request: axum::extract::Request,
    next: middleware::Next,
) -> Response {
    let id = params
        .iter()
        .find(|(name, _)| name == "id")
        .map(|(_, id)| id.as_str());
    if discovery && let Some(id) = id {
        let index = params
            .iter()
            .find(|(name, _)| name == "index")
            .map(|(_, v)| v.as_str());
        if let Err(error) = stravia_admin::AdminService::validate_discovery_reference(id, index) {
            return discovery_error(error);
        }
    }
    if user.project_scopes.is_some()
        || !cli::allows_resource(
            &user,
            authorizer.as_ref(),
            action,
            &AdminResourceRef::new(RESOURCE, id),
        )
        .await
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub(super) fn operations() -> OperationRegistry {
    let mut registry = OperationRegistry::default();
    macro_rules! register {
 ($handler:ident,$id:literal,[$($cmd:literal),+],$action:ident,$guard:ident)=>{{
 let mut route=utoipa_axum::routes!($handler);
 route.2=route.2.layer(middleware::from_fn_with_state((AdminAction::$action,$id.starts_with("redaction_discovery_")),authorize_resource));
 registry=registry.routes(route).expect($id);
 registry.operations.push(OperationMeta{operation_id:$id,command:&["redaction",$($cmd),+],permissions:&[Permission{resource:RESOURCE,action:Action::$action}],guard:Guard::$guard,secret_output:false,idempotency:Idempotency::None,dry_run:false,sources:&[]});
 }};}
    register!(credential_rules, "redaction_rules", ["rules"], Read, Direct);
    register!(
        set_disabled_credential_rules,
        "redaction_disable",
        ["disable"],
        Write,
        Confirm
    );
    register!(test_credentials, "redaction_test", ["test"], Read, Direct);
    register!(
        list_custom_credential_rules,
        "redaction_custom_list",
        ["custom", "list"],
        Read,
        Direct
    );
    register!(
        create_custom_credential_rule,
        "redaction_custom_create",
        ["custom", "create"],
        Write,
        Confirm
    );
    register!(
        update_custom_credential_rule,
        "redaction_custom_update",
        ["custom", "update"],
        Write,
        Confirm
    );
    register!(
        delete_custom_credential_rule,
        "redaction_custom_delete",
        ["custom", "delete"],
        Delete,
        Confirm
    );
    register!(
        credential_discoveries,
        "redaction_discovery_list",
        ["discovery", "list"],
        Read,
        Direct
    );
    register!(
        credential_discovery_hit,
        "redaction_discovery_hit",
        ["discovery", "hit"],
        Read,
        Direct
    );
    register!(
        credential_discovery_reuses,
        "redaction_discovery_reuses",
        ["discovery", "reuses"],
        Read,
        Direct
    );
    registry.tasks.push(TaskSpec::Executable(ExecutableTask {
        command: &["redaction", "manage-rules"],
        operations: &[
            "redaction_rules",
            "redaction_disable",
            "redaction_test",
            "redaction_custom_list",
            "redaction_custom_create",
            "redaction_custom_update",
            "redaction_custom_delete",
        ],
    }));
    registry.tasks.push(TaskSpec::Executable(ExecutableTask {
        command: &["redaction", "inspect-discoveries"],
        operations: &[
            "redaction_discovery_list",
            "redaction_discovery_hit",
            "redaction_discovery_reuses",
        ],
    }));
    registry
}
fn data<T: Serialize>(data: T) -> Response {
    Json(RedactionData { data }).into_response()
}

// 不实现 Debug：提交文本不得进入请求诊断或错误日志。
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct CredentialTestInput {
    pub(super) text: String,
}

#[utoipa::path(get,path="/reversible-redaction/rules",operation_id="redaction_rules",
    extensions(("x-stravia-domain-errors" = json!(stravia_api_contract::public_errors::redaction::RULES))),
    tag="redaction",responses((status=200,description="Redaction rules",body=RedactionData<CredentialRuleCatalog>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn credential_rules(State(gateway): State<Gateway>) -> Response {
    match gateway.admin().credential_protection_rules().await {
        Ok(value) => data(value),
        Err(_) => unavailable("credential_rules_unavailable"),
    }
}

#[derive(Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct DisabledRulesInput {
    rule_ids: Vec<String>,
}

#[utoipa::path(put,path="/reversible-redaction/disabled-rules",operation_id="redaction_disable",
    extensions(("x-stravia-domain-errors" = json!(stravia_api_contract::public_errors::redaction::DISABLE))),
    tag="redaction",request_body=DisabledRulesInput,responses((status=200,description="Redaction disable",body=RedactionData<DisabledRulesInput>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn set_disabled_credential_rules(
    State(gateway): State<Gateway>,
    Json(input): Json<DisabledRulesInput>,
) -> Response {
    match gateway
        .admin()
        .set_credential_disabled_rules(input.rule_ids)
        .await
    {
        Ok(rule_ids)=>data(DisabledRulesInput{rule_ids}),
 Err(DisabledRulesError::Unknown(_))=>(StatusCode::BAD_REQUEST,Json(serde_json::json!({"code":"credential_rule_unknown","error":"Unknown built-in rule."}))).into_response(),
 Err(DisabledRulesError::Storage) => unavailable("credential_disabled_rules_unavailable"),
    }
}

#[derive(Serialize, ToSchema)]
struct RedactionMatches {
    #[schema(value_type = Vec<CredentialMatch>)]
    matches: Vec<stravia_credential_protection::CredentialMatch>,
}

#[utoipa::path(post,path="/reversible-redaction/test",operation_id="redaction_test",
    extensions(("x-stravia-domain-errors" = json!(stravia_api_contract::public_errors::redaction::TEST))),
    tag="redaction",request_body=CredentialTestInput,responses((status=200,description="Redaction test",body=RedactionData<RedactionMatches>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn test_credentials(
    State(gateway): State<Gateway>,
    Json(input): Json<CredentialTestInput>,
) -> Response {
    match gateway.admin().test_credential_protection(input.text).await {
        Ok(matches) => data(RedactionMatches { matches }),
        Err(_) => unavailable("credential_test_failed"),
    }
}

#[utoipa::path(get,path="/reversible-redaction/discoveries",operation_id="redaction_discovery_list",
    extensions(("x-stravia-domain-errors" = json!(stravia_api_contract::public_errors::redaction::DISCOVERY_LIST))),
    tag="redaction",params(("start_at"=Option<i64>,Query),("end_at"=Option<i64>,Query),("cursor"=Option<String>,Query),("limit"=Option<u32>,Query)),responses((status=200,description="Redaction discovery list",body=RedactionData<CredentialDiscoveryPage>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn credential_discoveries(
    State(gateway): State<Gateway>,
    Query(query): Query<CredentialDiscoveryQuery>,
) -> Response {
    discovery_response(
        gateway
            .admin()
            .credential_protection_discoveries(query)
            .await,
    )
}

// 不实现 Debug：请求参数不进入诊断。
#[derive(Deserialize)]
pub(super) struct CredentialHitQuery {
    #[serde(default)]
    reveal: bool,
}

#[utoipa::path(get,path="/reversible-redaction/discoveries/{id}/hits/{index}",operation_id="redaction_discovery_hit",
    extensions(("x-stravia-domain-errors" = json!(stravia_api_contract::public_errors::redaction::DISCOVERY_HIT))),
    tag="redaction",params(("id"=String,Path),("index"=String,Path),("reveal"=Option<bool>,Query,description="Only an administrator browser or desktop session can reveal plaintext. CLI OAuth receives metadata only, never text.")),responses((status=200,description="Redaction discovery hit",body=RedactionData<CredentialDiscoveryHitDetail>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn credential_discovery_hit(
    State(gateway): State<Gateway>,
    Extension(user): Extension<AdminPrincipal>,
    Extension(authorizer): Extension<Arc<dyn AdminAuthorizer>>,
    session: Option<Extension<AdminSession>>,
    Path((id, index)): Path<(String, String)>,
    Query(query): Query<CredentialHitQuery>,
) -> Response {
    let Some(visibility) = credential_visibility(query.reveal, session.as_ref().map(|s| &s.0))
        .filter(|v| *v != CredentialVisibility::Revealed || user.is_instance_admin())
    else {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "credential_reveal_forbidden",
                "code": "credential_reveal_forbidden",
            })),
        )
            .into_response();
    };
    if visibility == CredentialVisibility::Revealed
        && !cli::allows_resource(
            &user,
            authorizer.as_ref(),
            AdminAction::RevealCredentials,
            &AdminResourceRef::new(RESOURCE, Some(&id)),
        )
        .await
    {
        return crate::http_auth::auth_error(StatusCode::FORBIDDEN, "credential_reveal_forbidden");
    }
    discovery_response(
        gateway
            .admin()
            .credential_protection_discovery_hit(&id, &index, visibility)
            .await,
    )
}

/// 只有显式 `reveal=true` 且会话允许时才返回明文；其余一律遮蔽。
fn credential_visibility(
    reveal: bool,
    session: Option<&AdminSession>,
) -> Option<CredentialVisibility> {
    match reveal {
        false if session.is_none() => Some(CredentialVisibility::Metadata),
        false => Some(CredentialVisibility::Masked),
        true => session?
            .may_reveal_credentials()
            .then_some(CredentialVisibility::Revealed),
    }
}

#[utoipa::path(get,path="/reversible-redaction/discoveries/{id}/reuses",operation_id="redaction_discovery_reuses",
    extensions(("x-stravia-domain-errors" = json!(stravia_api_contract::public_errors::redaction::DISCOVERY_REUSES))),
    tag="redaction",params(("id"=String,Path),("cursor"=Option<String>,Query),("limit"=Option<u32>,Query)),responses((status=200,description="Redaction discovery reuses",body=RedactionData<CredentialDiscoveryReuses>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn credential_discovery_reuses(
    State(gateway): State<Gateway>,
    Path(id): Path<String>,
    Query(query): Query<CredentialDiscoveryReuseQuery>,
) -> Response {
    discovery_response(
        gateway
            .admin()
            .credential_protection_discovery_reuses(&id, query)
            .await,
    )
}

#[utoipa::path(get,path="/reversible-redaction/custom-rules",operation_id="redaction_custom_list",
    extensions(("x-stravia-domain-errors" = json!(stravia_api_contract::public_errors::redaction::CUSTOM_LIST))),
    tag="redaction",responses((status=200,description="Redaction custom list",body=RedactionData<Vec<RedactionRule>>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn list_custom_credential_rules(State(gateway): State<Gateway>) -> Response {
    custom_rule_response(
        gateway
            .admin()
            .credential_custom_rules()
            .await
            .map(|rules| {
                rules
                    .into_iter()
                    .map(RedactionRule::from)
                    .collect::<Vec<_>>()
            }),
    )
}

// 不实现 Debug：规则文本即用户要保护的秘密，不得进入请求诊断。
#[utoipa::path(post,path="/reversible-redaction/custom-rules",operation_id="redaction_custom_create",
    extensions(("x-stravia-domain-errors" = json!(stravia_api_contract::public_errors::redaction::CUSTOM_CREATE))),
    tag="redaction",request_body=RedactionCreate,responses((status=200,description="Redaction custom create",body=RedactionData<RedactionRule>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn create_custom_credential_rule(
    State(gateway): State<Gateway>,
    Json(input): Json<CustomRuleInput>,
) -> Response {
    custom_rule_response(
        gateway
            .admin()
            .create_credential_custom_rule(input)
            .await
            .map(RedactionRule::from),
    )
}

#[utoipa::path(put,path="/reversible-redaction/custom-rules/{id}",operation_id="redaction_custom_update",
    extensions(("x-stravia-domain-errors" = json!(stravia_api_contract::public_errors::redaction::CUSTOM_UPDATE))),
    tag="redaction",params(("id"=String,Path)),request_body=RedactionUpdate,responses((status=200,description="Redaction custom update",body=RedactionData<RedactionRule>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn update_custom_credential_rule(
    State(gateway): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<RedactionUpdate>,
) -> Response {
    custom_rule_response(
        gateway
            .admin()
            .edit_credential_custom_rule(
                &id,
                input.name,
                input.description,
                input.enabled,
                input.spec,
            )
            .await
            .map(RedactionRule::from),
    )
}

#[utoipa::path(delete,path="/reversible-redaction/custom-rules/{id}",operation_id="redaction_custom_delete",
    extensions(("x-stravia-domain-errors" = json!(stravia_api_contract::public_errors::redaction::CUSTOM_DELETE))),
    tag="redaction",params(("id"=String,Path)),responses((status=200,description="Redaction custom delete",body=RedactionDeleted),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn delete_custom_credential_rule(
    State(gateway): State<Gateway>,
    Path(id): Path<String>,
) -> Response {
    match gateway.admin().delete_credential_custom_rule(&id).await {
        Ok(()) => Json(RedactionDeleted { ok: true }).into_response(),
        Err(error) => custom_rule_error(error),
    }
}

fn discovery_response<T: serde::Serialize>(result: anyhow::Result<T>) -> Response {
    match result {
        Ok(value) => data(value),
        Err(error) => match error.downcast::<CredentialDiscoveryError>() {
            Ok(error) => discovery_error(error),
            Err(_) => unavailable("observation_unavailable"),
        },
    }
}

fn discovery_error(error: CredentialDiscoveryError) -> Response {
    let (status, code) = match error {
        CredentialDiscoveryError::InvalidCursor => (
            StatusCode::BAD_REQUEST,
            "credential_discovery_cursor_invalid",
        ),
        CredentialDiscoveryError::InvalidReference => (
            StatusCode::BAD_REQUEST,
            "credential_discovery_reference_invalid",
        ),
        CredentialDiscoveryError::NotFound => {
            (StatusCode::NOT_FOUND, "credential_discovery_not_found")
        }
    };
    (
        status,
        Json(serde_json::json!({ "code": code, "error": error.to_string() })),
    )
        .into_response()
}

pub(super) fn custom_rule_response<T: serde::Serialize>(
    result: Result<T, CustomRuleError>,
) -> Response {
    match result {
        Ok(value) => data(value),
        Err(error) => custom_rule_error(error),
    }
}

pub(super) fn custom_rule_error(error: CustomRuleError) -> Response {
    let (status, code, params) = match error {
        CustomRuleError::Invalid { field, reason } => (
            StatusCode::BAD_REQUEST,
            "custom_credential_rule_invalid",
            serde_json::json!({ "field": field, "reason": reason }),
        ),
        CustomRuleError::NotFound => (
            StatusCode::NOT_FOUND,
            "custom_credential_rule_not_found",
            serde_json::Value::Null,
        ),
        CustomRuleError::Conflict => (
            StatusCode::CONFLICT,
            "custom_credential_rule_conflict",
            serde_json::Value::Null,
        ),
        CustomRuleError::Committed => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"commit_state":"committed"})),
            )
                .into_response();
        }
        CustomRuleError::Storage => (
            StatusCode::SERVICE_UNAVAILABLE,
            "custom_credential_rule_unavailable",
            serde_json::Value::Null,
        ),
    };
    (
        status,
        Json(serde_json::json!({ "code": code, "error": error.to_string(), "params": params })),
    )
        .into_response()
}

fn unavailable(code: &'static str) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({ "error": code, "code": code })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use stravia_admin::identity::AdminSession;
    use stravia_core::config::GatewayConfig;
    use tower::ServiceExt;

    fn session(role: &str) -> AdminSession {
        AdminSession {
            session_id: "test-session".into(),
            username: None,
            role: role.into(),
        }
    }

    #[test]
    fn only_administrators_may_reveal_while_everyone_can_read_the_masked_view() {
        assert_eq!(
            credential_visibility(false, Some(&session("admin"))),
            Some(CredentialVisibility::Masked)
        );
        assert_eq!(
            credential_visibility(true, Some(&session("admin"))),
            Some(CredentialVisibility::Revealed)
        );
        assert_eq!(
            credential_visibility(false, Some(&session("viewer"))),
            Some(CredentialVisibility::Masked)
        );
        assert_eq!(credential_visibility(true, None), None);
        assert_eq!(
            credential_visibility(false, None),
            Some(CredentialVisibility::Metadata)
        );
        assert_eq!(credential_visibility(true, Some(&session("viewer"))), None);
    }

    #[tokio::test]
    async fn redaction_rejects_scoped_admins_and_checks_object_and_reveal_grants()
    -> anyhow::Result<()> {
        struct Restricted;
        #[async_trait::async_trait]
        impl AdminAuthorizer for Restricted {
            async fn authorize(
                &self,
                _: &AdminPrincipal,
                action: AdminAction,
                resource: &AdminResourceRef<'_>,
            ) -> Result<(), stravia_admin::identity::AuthorizationDenied> {
                if resource.kind == RESOURCE
                    && (resource.id == Some("1.0") || action == AdminAction::RevealCredentials)
                {
                    return Err(stravia_admin::identity::AuthorizationDenied::forbidden(
                        "denied", "denied",
                    ));
                }
                Ok(())
            }
        }
        stravia_core::test_support::enable_shared_test_cache();
        let directory = tempfile::tempdir()?;
        let gateway = Gateway::new(GatewayConfig {
            data_dir: directory.path().into(),
            ..Default::default()
        })
        .await?;
        let app = super::super::create_router_inner(
            gateway,
            None,
            Arc::new(super::super::CeCapabilityProvider),
            None,
            None,
            None,
        )
        .layer(Extension(Arc::new(Restricted) as Arc<dyn AdminAuthorizer>));
        for (scoped, path, expected) in [
            (false, "2.0/hits/0", 404),
            (false, "1.0/hits/0", 403),
            (false, "001.0/hits/0", 400),
            (false, "1.00/reuses", 400),
            (false, "2.0/hits/001", 400),
            (false, "2.0/hits/0?reveal=true", 403),
            (true, "2.0/hits/0", 403),
            (true, "2.0/hits/0?reveal=true", 403),
        ] {
            let mut user = AdminPrincipal::from_single_admin_session(session("admin"));
            user.project_scopes = scoped.then(Vec::new);
            let response = app
                .clone()
                .layer(Extension(user.to_session()))
                .layer(Extension(user))
                .oneshot(
                    Request::get(format!("/api/v1/reversible-redaction/discoveries/{path}"))
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status().as_u16(), expected);
        }
        Ok(())
    }

    #[tokio::test]
    async fn reveal_from_a_non_privileged_session_is_forbidden() -> anyhow::Result<()> {
        stravia_core::test_support::enable_shared_test_cache();
        let directory = tempfile::tempdir()?;
        let gateway = Gateway::new(GatewayConfig {
            data_dir: directory.path().to_path_buf(),
            ..Default::default()
        })
        .await?;
        let app =
            super::super::create_unprotected_router(gateway).layer(Extension(session("viewer")));
        let response = app
            .oneshot(
                Request::get("/api/v1/reversible-redaction/discoveries/1.0/hits/0?reveal=true")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
        assert_eq!(body["commit_state"], "none");
        assert_eq!(body["code"], "credential_reveal_forbidden");
        Ok(())
    }
}
