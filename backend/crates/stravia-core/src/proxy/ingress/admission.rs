//! 客户端根准入。认证和授权不占额度；只有受理点才能提交 Root RPM。
//! 推理在 Hook 后确认最终模型，文本检索在选定首派目标后确认，其余入口立即确认。
use std::sync::Arc;

use stravia_runtime_contract::protocol::ir::AiRequest;

use crate::Gateway;
use crate::admission::{RootReservation, UserRpm};
use crate::db::models::{RouteConfig, RoutePurpose};
use crate::error::GatewayError;
use crate::instance_window::WindowError;
use crate::interaction_observation::{AdmissionFacts, IngressObserver, RunObserver, RunStart};
use crate::policy::{ExecutionPolicy, PolicyDenial, PolicyRequestContext};
use crate::proxy::security::{AuthenticatedPrincipal, ClientCredential, Security};
use crate::rpm::RootRequest;

pub(crate) async fn authenticate(
    gw: &Gateway,
    ingress: &mut IngressObserver,
    credential: &ClientCredential,
) -> Result<AuthenticatedPrincipal, GatewayError> {
    let auth = Security::new(gw.storage.auth())
        .authenticated_principal(credential)
        .await?;
    ingress.set_authenticated_source(
        auth.principal.api_key_id().expect("authenticated API key"),
        &auth.api_key_name,
    );
    ingress.set_authenticated_key_owner(auth.owner_user_id.as_deref());
    ingress.set_authenticated_project(&auth.project_id, &auth.project_name);
    Ok(auth)
}

pub(crate) async fn model_policy(
    gw: &Gateway,
    auth: &AuthenticatedPrincipal,
    model: &str,
) -> Result<ExecutionPolicy, PolicyDenial> {
    let key = auth.principal.api_key_id().expect("authenticated API key");
    let policy = gw
        .policy_resolver
        .resolve(&PolicyRequestContext::inference(
            key,
            &auth.project_id,
            model,
        ))
        .await?;
    if !policy.allows_route(model) {
        return Err(PolicyDenial::forbidden(
            "policy_route_denied",
            "Requested route is denied by execution policy",
        ));
    }
    Ok(policy)
}

pub(crate) enum RouteError {
    Access(GatewayError),
    Policy {
        denial: PolicyDenial,
        code: &'static str,
    },
    Missing,
    Purpose(Box<RouteConfig>),
}

impl RouteError {
    pub(crate) fn stage(&self) -> &'static str {
        match self {
            Self::Access(_) => "authentication",
            Self::Policy { .. } => "policy",
            Self::Missing => "routing",
            Self::Purpose(_) => "validation",
        }
    }
}

pub(crate) enum QuotaError {
    Access(GatewayError),
    Window(WindowError),
}

impl From<GatewayError> for QuotaError {
    fn from(error: GatewayError) -> Self {
        Self::Access(error)
    }
}

pub(crate) struct Admission {
    pub auth: AuthenticatedPrincipal,
    pub root: RootRequest,
    policy: ExecutionPolicy,
}

impl Admission {
    pub(crate) fn new(
        auth: AuthenticatedPrincipal,
        policy: ExecutionPolicy,
        root: RootRequest,
    ) -> Self {
        root.bind_key_project(
            auth.principal.api_key_id().expect("authenticated API key"),
            &auth.project_id,
        );
        Self { auth, root, policy }
    }

    pub(crate) async fn route(
        gw: &Gateway,
        ingress: &mut IngressObserver,
        credential: &ClientCredential,
        model: &str,
        purpose: RoutePurpose,
    ) -> Result<(Self, RouteConfig), RouteError> {
        let auth = authenticate(gw, ingress, credential)
            .await
            .map_err(RouteError::Access)?;
        let policy = model_policy(gw, &auth, model).await.map_err(|denial| {
            // 这些能力端点使用固定客户端错误码；推理则按协议透传策略码。
            let code = if denial.code == "policy_route_denied" {
                "policy_route_denied"
            } else {
                "policy_denied"
            };
            RouteError::Policy { denial, code }
        })?;
        let route = gw
            .model_cache
            .load()
            .match_model_indexed(model)
            .filter(|route| route.is_enabled)
            .cloned()
            .ok_or(RouteError::Missing)?;
        Security::new(gw.storage.auth())
            .authorize_principal_model(&auth.principal, &route)
            .await
            .map_err(RouteError::Access)?;
        if route.purpose != Some(purpose) {
            return Err(RouteError::Purpose(Box::new(route)));
        }
        Ok((Self::new(auth, policy, RootRequest::default()), route))
    }

    pub(crate) async fn check_spend(&self, gw: &Gateway) -> Result<(), GatewayError> {
        let auth = &self.auth;
        gw.check_spend_limits(
            auth.owner_user_id.as_deref(),
            &auth.project_id,
            auth.project_spend_limit_nanos,
            auth.principal.api_key_id().expect("authenticated API key"),
            self.policy.tighten_spend_limit(auth.spend_limit_nanos),
        )
        .await
    }

    pub(crate) fn reserve(&self, gw: &Gateway) -> Result<RootReservation, GatewayError> {
        let auth = &self.auth;
        gw.principal_admission.reserve_with_project(
            &gw.project_admission,
            &auth.project_id,
            auth.project_rpm_limit,
            &auth.principal,
            self.policy.tighten_rpm_limit(auth.rpm_limit),
            auth.owner_user_id
                .as_deref()
                .zip(auth.user_rpm_limit)
                .map(|(id, limit)| UserRpm { id, limit }),
        )
    }

    pub(crate) async fn admit_http(&self, gw: &Gateway) -> Result<(), QuotaError> {
        self.check_spend(gw).await?;
        let rpm = self.reserve(gw)?;
        gw.instance_window
            .admit_http()
            .await
            .map_err(QuotaError::Window)?;
        rpm.commit();
        Ok(())
    }

    pub(crate) async fn admit_first_dispatch(
        &self,
        gw: &Gateway,
        confirm: impl FnOnce() -> bool,
    ) -> Result<bool, QuotaError> {
        let rpm = self.reserve(gw)?;
        let admitted = gw
            .instance_window
            .admit_if(confirm)
            .await
            .map_err(QuotaError::Window)?;
        if admitted {
            rpm.commit();
        }
        Ok(admitted)
    }

    pub(crate) fn start(
        &self,
        ingress: IngressObserver,
        id: String,
        route: &RouteConfig,
        protocol: &str,
        has_new_user: bool,
    ) -> RunObserver {
        let key = self
            .auth
            .principal
            .api_key_id()
            .expect("authenticated API key");
        ingress.admit(
            RunStart {
                id,
                principal: key.to_owned(),
                api_key_id: Some(key.to_owned()),
                api_key_name: Some(self.auth.api_key_name.clone()),
                route_id: route.id.to_string(),
                model_display_name: route.display_name.clone(),
                ingress_protocol: protocol.to_owned(),
            },
            AdmissionFacts {
                client_request: Arc::new(AiRequest::new(route.id.to_string(), Vec::new())),
                has_new_user,
                has_matching_pending_tool_result: false,
                generation_root_id: None,
                generation_parent_id: None,
            },
        )
    }
}
