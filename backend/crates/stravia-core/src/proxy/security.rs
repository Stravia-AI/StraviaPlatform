//! Canonical client credential policy for inference, model visibility, and advanced capabilities.
//!
//! The module normalizes transport credentials, establishes a Principal, and
//! authorizes the post-Hook Model. It returns typed outcomes and leaves
//! lifecycle ordering, context mutation, logging, and transport rendering to
//! its callers.

use std::collections::HashSet;

use axum::http::{HeaderMap, header};
use chrono::{NaiveDateTime, Utc};

use crate::db::models::RouteConfig;
use crate::error::{AccessDenial, AuthFailure, GatewayError};
use crate::storage::traits::{ApiKeyAccessRecord, AuthAccessStore, ProjectAccessRecord};

/// A normalized client credential. Its secret is intentionally opaque and is
/// never exposed through formatting traits or typed outcomes.
pub struct ClientCredential {
    secret: Option<String>,
}

impl ClientCredential {
    pub fn from_secret(secret: Option<String>) -> Self {
        Self {
            secret: secret.and_then(|s| {
                let trimmed = s.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            }),
        }
    }

    pub(crate) fn from_inference_headers(headers: &HeaderMap) -> Self {
        Self {
            secret: extract_api_key(headers),
        }
    }

    pub(crate) fn from_bearer_headers(headers: &HeaderMap) -> Self {
        let secret = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| {
                let mut parts = value.split_whitespace();
                let scheme = parts.next()?;
                let token = parts.next()?;
                (scheme.eq_ignore_ascii_case("Bearer") && parts.next().is_none())
                    .then(|| token.to_owned())
            });
        Self { secret }
    }

    pub(super) fn secret(&self) -> Option<&str> {
        self.secret.as_deref()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelAccessGrant {
    pub(crate) api_key_id: Option<String>,
    pub(crate) api_key_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AuthenticatedPrincipal {
    pub(crate) injections: EffectiveInjections,
    pub(crate) principal: stravia_runtime_contract::Principal,
    pub(crate) api_key_name: String,
    pub(crate) owner_user_id: Option<String>,
    pub(crate) project_id: String,
    pub(crate) project_name: String,
    pub(crate) rpm_limit: Option<i32>,
    /// Display-currency nanos; `None` means unlimited.
    pub(crate) spend_limit_nanos: Option<i64>,
    pub(crate) project_rpm_limit: Option<i32>,
    pub(crate) user_rpm_limit: Option<i32>,
    /// Display-currency nanos; `None` means unlimited.
    pub(crate) project_spend_limit_nanos: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EffectiveInjections {
    pub(crate) enabled: bool,
    history_recall: bool,
}

impl From<&ApiKeyAccessRecord> for EffectiveInjections {
    fn from(key: &ApiKeyAccessRecord) -> Self {
        Self {
            enabled: key.transparent_injection_enabled,
            history_recall: key.history_recall_enabled,
        }
    }
}

impl From<EffectiveInjections> for stravia_runtime_contract::hook::TransparentInjectionSnapshot {
    fn from(value: EffectiveInjections) -> Self {
        if value.enabled {
            Self::enabled(value.history_recall)
        } else {
            Self::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VisibleModels {
    All,
    Restricted(HashSet<String>),
}

impl VisibleModels {
    pub fn allows(&self, route_id: &str) -> bool {
        match self {
            Self::All => true,
            Self::Restricted(bound_route_ids) => bound_route_ids.contains(route_id),
        }
    }
}

/// 一个 Key 的客户端模型目录视图：可见 Route 范围与透明注入授权。
pub struct ModelCatalogAccess {
    pub project_id: String,
    visible_models: VisibleModels,
    injections: EffectiveInjections,
}

impl ModelCatalogAccess {
    pub fn allows(&self, route_id: &str) -> bool {
        self.visible_models.allows(route_id)
    }

    pub fn media_understanding(&self) -> bool {
        self.injections.enabled
    }
}

pub struct Security<'a> {
    auth: Option<&'a dyn AuthAccessStore>,
}

impl<'a> Security<'a> {
    pub fn new(auth: Option<&'a dyn AuthAccessStore>) -> Self {
        Self { auth }
    }

    pub(crate) async fn required_principal(
        &self,
        credential: &ClientCredential,
    ) -> Result<stravia_runtime_contract::Principal, GatewayError> {
        Ok(self.authenticated_principal(credential).await?.principal)
    }

    pub(crate) async fn authenticated_principal(
        &self,
        credential: &ClientCredential,
    ) -> Result<AuthenticatedPrincipal, GatewayError> {
        let (_, key, project) = self.authenticated_key(credential).await?;
        Ok(AuthenticatedPrincipal {
            injections: (&key).into(),
            principal: stravia_runtime_contract::Principal::new(key.id),
            api_key_name: key.name,
            owner_user_id: key.owner_user_id,
            project_id: key.project_id,
            project_name: project.name,
            rpm_limit: key.rpm_limit,
            spend_limit_nanos: key.spend_limit_nanos,
            project_rpm_limit: project.rpm_limit,
            user_rpm_limit: key.user_rpm_limit,
            project_spend_limit_nanos: project.spend_limit_nanos,
        })
    }

    pub(crate) async fn visible_models(
        &self,
        credential: &ClientCredential,
    ) -> Result<VisibleModels, GatewayError> {
        let (auth, key, project) = self.authenticated_key(credential).await?;
        Self::visible_models_for_key(auth, &key, &project).await
    }

    pub(crate) async fn cli_project(&self, id: &str) -> Result<ProjectAccessRecord, GatewayError> {
        let project = self.find_cli_project(id).await?;
        validate_project_state(&project)?;
        Ok(project)
    }

    async fn find_cli_project(&self, id: &str) -> Result<ProjectAccessRecord, GatewayError> {
        self.auth
            .ok_or(GatewayError::Unauthorized {
                reason: AuthFailure::Invalid,
            })?
            .find_project_by_id(id)
            .await
            .map_err(auth_storage_error)?
            .ok_or(GatewayError::Unauthorized {
                reason: AuthFailure::Invalid,
            })
    }

    /// 只供已交接结果复验路由范围；停用项目不再允许执行，但不会撤销既有结果。
    pub(crate) async fn cli_result_models(&self, id: &str) -> Result<VisibleModels, GatewayError> {
        let project = self.find_cli_project(id).await?;
        self.cli_models(&project).await
    }

    async fn cli_models(
        &self,
        project: &ProjectAccessRecord,
    ) -> Result<VisibleModels, GatewayError> {
        if project.allow_all_models {
            return Ok(VisibleModels::All);
        }
        let auth = self.auth.ok_or(GatewayError::Unauthorized {
            reason: AuthFailure::Invalid,
        })?;
        Ok(VisibleModels::Restricted(
            auth.project_model_ids(&project.id)
                .await
                .map_err(auth_storage_error)?
                .into_iter()
                .collect(),
        ))
    }

    /// Resolves the principal's Route scope once for a dynamically generated tool catalog.
    pub(crate) async fn visible_models_for_principal(
        &self,
        principal: &stravia_runtime_contract::Principal,
    ) -> Result<VisibleModels, GatewayError> {
        if let Some((_, id)) = principal.cli_identity() {
            let project = self.cli_project(id).await?;
            return self.cli_models(&project).await;
        }
        let (key, project) = self.principal_key_and_project(principal).await?;
        validate_project_state(&project)?;
        validate_key_state(&key)?;
        let auth = self.auth.ok_or_else(|| {
            GatewayError::internal(anyhow::anyhow!("API key authentication is unavailable"))
        })?;
        Self::visible_models_for_key(auth, &key, &project).await
    }

    async fn visible_models_for_key(
        auth: &dyn AuthAccessStore,
        key: &ApiKeyAccessRecord,
        project: &ProjectAccessRecord,
    ) -> Result<VisibleModels, GatewayError> {
        if project.allow_all_models {
            return Ok(VisibleModels::All);
        }
        Ok(VisibleModels::Restricted(
            auth.list_bound_model_ids(&key.id)
                .await
                .map_err(auth_storage_error)?
                .into_iter()
                .collect(),
        ))
    }

    /// 一次 Key 查询同时给出模型可见范围与透明注入授权，供客户端模型目录使用。
    pub async fn model_catalog_access(
        &self,
        credential: &ClientCredential,
    ) -> Result<ModelCatalogAccess, GatewayError> {
        let (auth, key, project) = self.authenticated_key(credential).await?;
        let visible_models = Self::visible_models_for_key(auth, &key, &project).await?;
        Ok(ModelCatalogAccess {
            injections: (&key).into(),
            project_id: key.project_id,
            visible_models,
        })
    }

    async fn authenticated_key(
        &self,
        credential: &ClientCredential,
    ) -> Result<
        (
            &'a dyn AuthAccessStore,
            ApiKeyAccessRecord,
            ProjectAccessRecord,
        ),
        GatewayError,
    > {
        let raw_key = credential.secret().ok_or(GatewayError::Unauthorized {
            reason: AuthFailure::Missing,
        })?;
        let auth = self.auth.ok_or_else(|| {
            GatewayError::internal(anyhow::anyhow!("API key authentication is unavailable"))
        })?;
        let key = auth
            .find_api_key(raw_key)
            .await
            .map_err(auth_storage_error)?
            .ok_or(GatewayError::Unauthorized {
                reason: AuthFailure::Invalid,
            })?;
        let project = auth
            .find_project_by_id(&key.project_id)
            .await
            .map_err(auth_storage_error)?
            .ok_or(GatewayError::Unauthorized {
                reason: AuthFailure::Invalid,
            })?;
        validate_project_state(&project)?;
        validate_key_state(&key)?;
        Ok((auth, key, project))
    }

    pub(crate) async fn authorize_principal_model(
        &self,
        principal: &stravia_runtime_contract::Principal,
        model: &RouteConfig,
    ) -> Result<ModelAccessGrant, GatewayError> {
        if principal.cli_identity().is_some() {
            if !self
                .visible_models_for_principal(principal)
                .await?
                .allows(&model.id)
            {
                return Err(GatewayError::Forbidden {
                    reason: AccessDenial::ModelNotAllowed,
                });
            }
            return Ok(ModelAccessGrant {
                api_key_id: None,
                api_key_name: None,
            });
        }
        let (key, project) = self.principal_key_and_project(principal).await?;
        self.authorize_key_model(&key, &project, model).await
    }

    async fn validated_principal_key(
        &self,
        principal: &stravia_runtime_contract::Principal,
    ) -> Result<ApiKeyAccessRecord, GatewayError> {
        let (key, project) = self.principal_key_and_project(principal).await?;
        validate_project_state(&project)?;
        validate_key_state(&key)?;
        Ok(key)
    }

    /// 每次子调用派发前重读同一组权限和限额；不重复获取根请求 RPM。
    pub(crate) async fn authorize_child(
        &self,
        gateway: &crate::Gateway,
        principal: &stravia_runtime_contract::Principal,
        project_id: &str,
    ) -> Result<(), GatewayError> {
        let (key, project) = self.principal_key_and_project(principal).await?;
        validate_project_state(&project)?;
        validate_key_state(&key)?;
        if key.project_id != project_id {
            return Err(GatewayError::Unauthorized {
                reason: AuthFailure::Invalid,
            });
        }
        gateway
            .check_spend_limits(
                key.owner_user_id.as_deref(),
                &key.project_id,
                project.spend_limit_nanos,
                &key.id,
                key.spend_limit_nanos,
            )
            .await
    }

    /// 返回当前仍有效的 Key 所属项目；用于在工具发现和执行时拒绝已失效或改绑的授权。
    pub(crate) async fn authorized_tool_project(
        &self,
        principal: &stravia_runtime_contract::Principal,
    ) -> Result<String, GatewayError> {
        Ok(self.validated_principal_key(principal).await?.project_id)
    }

    pub(crate) async fn authorize_principal_capability(
        &self,
        principal: &stravia_runtime_contract::Principal,
    ) -> Result<ModelAccessGrant, GatewayError> {
        if let Some((_, id)) = principal.cli_identity() {
            self.cli_project(id).await?;
            return Ok(ModelAccessGrant {
                api_key_id: None,
                api_key_name: None,
            });
        }
        let key = self.validated_principal_key(principal).await?;
        Ok(ModelAccessGrant {
            api_key_id: Some(key.id),
            api_key_name: Some(key.name),
        })
    }

    /// 从同一条有效 Key 记录取得回看权限与项目，避免改绑时套用另一项目的授权。
    pub(crate) async fn authorize_history_recall(
        &self,
        principal: &stravia_runtime_contract::Principal,
    ) -> Result<String, GatewayError> {
        let (key, project) = self.principal_key_and_project(principal).await?;
        validate_project_state(&project)?;
        validate_key_state(&key)?;
        if !key.history_recall_enabled {
            return Err(GatewayError::Forbidden {
                reason: AccessDenial::Custom("History Recall is disabled for this API key.".into()),
            });
        }
        Ok(key.project_id)
    }

    /// Authorizes the principal’s Key and returns its effective injection selections.
    pub(crate) async fn authorize_transparent_injections(
        &self,
        principal: &stravia_runtime_contract::Principal,
    ) -> Result<EffectiveInjections, GatewayError> {
        let (key, project) = self.principal_key_and_project(principal).await?;
        validate_project_state(&project)?;
        validate_key_state(&key)?;
        Ok((&key).into())
    }

    async fn principal_key_and_project(
        &self,
        principal: &stravia_runtime_contract::Principal,
    ) -> Result<(ApiKeyAccessRecord, ProjectAccessRecord), GatewayError> {
        let id = principal.api_key_id().ok_or(GatewayError::Unauthorized {
            reason: AuthFailure::Invalid,
        })?;
        let Some(auth) = self.auth else {
            return Err(GatewayError::Unauthorized {
                reason: AuthFailure::Invalid,
            });
        };
        let key = auth
            .find_api_key_by_id(id)
            .await
            .map_err(auth_storage_error)?
            .ok_or(GatewayError::Unauthorized {
                reason: AuthFailure::Invalid,
            })?;
        let project = auth
            .find_project_by_id(&key.project_id)
            .await
            .map_err(auth_storage_error)?
            .ok_or(GatewayError::Unauthorized {
                reason: AuthFailure::Invalid,
            })?;
        Ok((key, project))
    }

    async fn authorize_key_model(
        &self,
        key: &ApiKeyAccessRecord,
        project: &ProjectAccessRecord,
        model: &RouteConfig,
    ) -> Result<ModelAccessGrant, GatewayError> {
        validate_project_state(project)?;
        validate_key_state(key)?;
        let Some(auth) = self.auth else {
            return Err(GatewayError::Unauthorized {
                reason: AuthFailure::Invalid,
            });
        };
        if !auth
            .model_access_allowed(&key.id, &model.id)
            .await
            .map_err(auth_storage_error)?
        {
            return Err(GatewayError::Forbidden {
                reason: AccessDenial::ModelNotAllowed,
            });
        }
        Ok(ModelAccessGrant {
            api_key_id: Some(key.id.clone()),
            api_key_name: Some(key.name.clone()),
        })
    }
}

fn validate_project_state(project: &ProjectAccessRecord) -> Result<(), GatewayError> {
    if !project.is_enabled {
        return Err(GatewayError::Forbidden {
            reason: AccessDenial::ProjectDisabled,
        });
    }
    Ok(())
}

fn validate_key_state(key: &ApiKeyAccessRecord) -> Result<(), GatewayError> {
    if !key.is_enabled {
        return Err(GatewayError::Forbidden {
            reason: AccessDenial::Custom("api key disabled".into()),
        });
    }
    if let Some(expires_at) = key.expires_at.as_deref() {
        match is_key_expired(expires_at) {
            Ok(true) => {
                return Err(GatewayError::Unauthorized {
                    reason: AuthFailure::Expired,
                });
            }
            Ok(false) => {}
            Err(_) => {
                return Err(GatewayError::Unauthorized {
                    reason: AuthFailure::Invalid,
                });
            }
        }
    }
    Ok(())
}

fn auth_storage_error(error: anyhow::Error) -> GatewayError {
    GatewayError::internal(anyhow::anyhow!("auth db error: {error}"))
}

/// Extract a client API key using the Inference credential profile.
fn extract_api_key(headers: &HeaderMap) -> Option<String> {
    if let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    {
        let mut parts = value.splitn(2, char::is_whitespace);
        let scheme = parts.next().unwrap_or_default();
        let token = parts.next().unwrap_or_default().trim();
        if scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() {
            return Some(token.to_string());
        }
    }

    for header_name in ["x-api-key", "x-goog-api-key"] {
        if let Some(key) = headers
            .get(header_name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return Some(key.to_string());
        }
    }

    None
}

pub fn is_key_expired(expires_at: &str) -> Result<bool, chrono::ParseError> {
    if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(expires_at) {
        return Ok(parsed.with_timezone(&Utc) <= Utc::now());
    }
    NaiveDateTime::parse_from_str(expires_at, "%Y-%m-%d %H:%M:%S")
        .map(|parsed| parsed.and_utc() <= Utc::now())
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use axum::http::{HeaderMap, HeaderValue, header};

    use super::{ClientCredential, Security, validate_key_state};
    use crate::db::models::RouteConfig;
    use crate::error::{AccessDenial, AuthFailure, GatewayError};
    use crate::storage::traits::{ApiKeyAccessRecord, AuthAccessStore};
    use stravia_runtime_contract::Principal;

    #[test]
    fn inference_profile_accepts_bearer_and_trims_token() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer   sk-openai"),
        );

        assert_eq!(
            ClientCredential::from_inference_headers(&headers).secret(),
            Some("sk-openai")
        );
    }

    #[test]
    fn inference_profile_accepts_anthropic_header() {
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", HeaderValue::from_static(" sk-anthropic "));

        assert_eq!(
            ClientCredential::from_inference_headers(&headers).secret(),
            Some("sk-anthropic")
        );
    }

    #[test]
    fn inference_profile_accepts_google_genai_header() {
        let mut headers = HeaderMap::new();
        headers.insert("x-goog-api-key", HeaderValue::from_static(" sk-google "));

        assert_eq!(
            ClientCredential::from_inference_headers(&headers).secret(),
            Some("sk-google")
        );
    }

    #[test]
    fn malformed_api_key_expiration_fails_closed() {
        let mut store = TestStore::valid();
        let key = store.key.as_mut().expect("test key");
        key.expires_at = Some("not-a-date".into());
        assert!(matches!(
            validate_key_state(key),
            Err(GatewayError::Unauthorized {
                reason: AuthFailure::Invalid
            })
        ));
    }

    #[tokio::test]
    async fn transparent_injection_authorization_returns_enabled_flag() {
        let store = TestStore::valid();
        let grant = Security::new(Some(&store))
            .authorize_transparent_injections(&Principal::new("key-id"))
            .await
            .expect("transparent injection access");

        assert!(grant.enabled);
    }

    #[tokio::test]
    async fn transparent_injection_authorization_respects_disabled_flag() {
        let mut store = TestStore::valid();
        store
            .key
            .as_mut()
            .expect("test key")
            .transparent_injection_enabled = false;

        let grant = Security::new(Some(&store))
            .authorize_transparent_injections(&Principal::new("key-id"))
            .await
            .expect("valid principal");
        assert!(!grant.enabled);
    }

    #[tokio::test]
    async fn capability_model_authorization_uses_platform_gate_not_direct_binding() {
        let mut store = TestStore::valid();
        store.binding = false;

        let grant = Security::new(Some(&store))
            .authorize_principal_capability(&Principal::new("key-id"))
            .await
            .expect("capability-owned hidden Model");

        assert_eq!(grant.api_key_id.as_deref(), Some("key-id"));
    }

    struct TestStore {
        key: Option<ApiKeyAccessRecord>,
        project: Option<crate::storage::traits::ProjectAccessRecord>,
        binding: bool,
        visible_model_ids: Vec<String>,
        fail_lookup: bool,
        fail_visibility: bool,
    }

    impl TestStore {
        fn valid() -> Self {
            Self {
                key: Some(ApiKeyAccessRecord {
                    id: "key-id".into(),
                    name: "Test key".into(),
                    owner_user_id: None,
                    user_rpm_limit: None,
                    project_id: crate::db::models::DEFAULT_PROJECT_ID.into(),
                    is_enabled: true,
                    expires_at: None,
                    rpm_limit: None,
                    spend_limit_nanos: None,
                    history_recall_enabled: false,
                    transparent_injection_enabled: true,
                }),
                project: Some(crate::storage::traits::ProjectAccessRecord {
                    id: crate::db::models::DEFAULT_PROJECT_ID.into(),
                    name: "Default".into(),
                    is_default: true,
                    is_enabled: true,
                    rpm_limit: None,
                    spend_limit_nanos: None,
                    allow_all_models: false,
                    feature_overrides_json: serde_json::json!({}),
                }),
                binding: true,
                visible_model_ids: vec!["protected-model-id".into()],
                fail_lookup: false,
                fail_visibility: false,
            }
        }

        fn expired() -> Self {
            let mut store = Self::valid();
            store.key.as_mut().expect("test key").expires_at = Some("2000-01-01T00:00:00Z".into());
            store
        }
    }

    #[async_trait]
    impl AuthAccessStore for TestStore {
        async fn find_api_key(&self, _raw_key: &str) -> anyhow::Result<Option<ApiKeyAccessRecord>> {
            if self.fail_lookup {
                anyhow::bail!("lookup unavailable");
            }
            Ok(self.key.clone())
        }

        async fn find_api_key_by_id(&self, id: &str) -> anyhow::Result<Option<ApiKeyAccessRecord>> {
            if self.fail_lookup {
                anyhow::bail!("lookup unavailable");
            }
            Ok(self.key.clone().filter(|key| key.id == id))
        }

        async fn find_project_by_id(
            &self,
            id: &str,
        ) -> anyhow::Result<Option<crate::storage::traits::ProjectAccessRecord>> {
            if self.fail_lookup {
                anyhow::bail!("lookup unavailable");
            }
            Ok(self.project.clone().filter(|project| project.id == id))
        }

        async fn model_access_allowed(
            &self,
            _api_key_id: &str,
            _model_id: &str,
        ) -> anyhow::Result<bool> {
            Ok(self.project.as_ref().is_some_and(|p| p.allow_all_models) || self.binding)
        }

        async fn list_bound_model_ids(&self, _api_key_id: &str) -> anyhow::Result<Vec<String>> {
            if self.fail_visibility {
                anyhow::bail!("visibility unavailable");
            }
            Ok(self.visible_model_ids.clone())
        }
    }

    fn protected_model() -> RouteConfig {
        RouteConfig {
            purpose: Some(crate::db::models::RoutePurpose::Inference),
            web_search_bound: false,
            id: "protected-model-id".into(),
            model_id: "protected-model".into(),
            display_name: None,
            balance: "traffic_equalization".into(),
            is_enabled: true,
            created_at: "2000-01-01T00:00:00Z".into(),
            targets: Vec::new(),
            supported_thinking_levels: Vec::new(),
            max_output_tokens: None,
            context_window: None,
            supports_image_input: false,
            supports_remote_compaction: false,
            default_thinking_level: None,
            billing: None,
        }
    }

    fn credential() -> ClientCredential {
        ClientCredential {
            secret: Some("client-secret".into()),
        }
    }

    #[tokio::test]
    async fn model_visibility_requires_a_valid_key() {
        let credential = credential();
        let valid = TestStore::valid();
        assert_eq!(
            Security::new(Some(&valid))
                .visible_models(&credential)
                .await
                .expect("valid key visibility"),
            super::VisibleModels::Restricted(["protected-model-id".into()].into_iter().collect())
        );

        let mut restricted_empty = TestStore::valid();
        restricted_empty.visible_model_ids.clear();
        assert_eq!(
            Security::new(Some(&restricted_empty))
                .visible_models(&credential)
                .await
                .expect("restricted empty visibility"),
            super::VisibleModels::Restricted(Default::default())
        );

        let mut allow_all = TestStore::valid();
        allow_all
            .project
            .as_mut()
            .expect("test project")
            .allow_all_models = true;
        allow_all.visible_model_ids.clear();
        assert_eq!(
            Security::new(Some(&allow_all))
                .visible_models(&credential)
                .await
                .expect("unrestricted visibility"),
            super::VisibleModels::All
        );

        let mut invalid = TestStore::valid();
        invalid.key = None;
        assert!(matches!(
            Security::new(Some(&invalid))
                .visible_models(&credential)
                .await,
            Err(GatewayError::Unauthorized {
                reason: AuthFailure::Invalid
            })
        ));

        let mut disabled = TestStore::valid();
        disabled.key.as_mut().expect("test key").is_enabled = false;
        assert!(matches!(
            Security::new(Some(&disabled))
                .visible_models(&credential)
                .await,
            Err(GatewayError::Forbidden { .. })
        ));

        let expired = TestStore::expired();
        assert!(matches!(
            Security::new(Some(&expired))
                .visible_models(&credential)
                .await,
            Err(GatewayError::Unauthorized {
                reason: AuthFailure::Expired
            })
        ));

        assert!(matches!(
            Security::new(Some(&valid))
                .visible_models(&ClientCredential { secret: None })
                .await,
            Err(GatewayError::Unauthorized {
                reason: AuthFailure::Missing
            })
        ));
        assert!(
            Security::new(None)
                .visible_models(&credential)
                .await
                .is_err()
        );

        let mut lookup_unavailable = TestStore::valid();
        lookup_unavailable.fail_lookup = true;
        assert!(
            Security::new(Some(&lookup_unavailable))
                .visible_models(&credential)
                .await
                .is_err()
        );
        let mut visibility_unavailable = TestStore::valid();
        visibility_unavailable.fail_visibility = true;
        assert!(
            Security::new(Some(&visibility_unavailable))
                .visible_models(&credential)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn principal_model_authorization_requires_a_live_bound_principal() {
        let mut invalid = TestStore::valid();
        invalid.key = None;
        let mut disabled = TestStore::valid();
        disabled.key.as_mut().expect("test key").is_enabled = false;
        let expired = TestStore::expired();
        let principal = Principal::new("key-id");

        assert!(matches!(
            Security::new(Some(&invalid))
                .authorize_principal_model(&principal, &protected_model())
                .await,
            Err(GatewayError::Unauthorized {
                reason: AuthFailure::Invalid
            })
        ));
        assert!(matches!(
            Security::new(Some(&disabled))
                .authorize_principal_model(&principal, &protected_model())
                .await,
            Err(GatewayError::Forbidden { .. })
        ));
        assert!(matches!(
            Security::new(Some(&expired))
                .authorize_principal_model(&principal, &protected_model())
                .await,
            Err(GatewayError::Unauthorized {
                reason: AuthFailure::Expired
            })
        ));

        let mut unbound = TestStore::valid();
        unbound.binding = false;
        assert!(matches!(
            Security::new(Some(&unbound))
                .authorize_principal_model(&principal, &protected_model())
                .await,
            Err(GatewayError::Forbidden {
                reason: AccessDenial::ModelNotAllowed
            })
        ));

        let valid = TestStore::valid();
        let grant = Security::new(Some(&valid))
            .authorize_principal_model(&principal, &protected_model())
            .await
            .expect("bound credential is authorized");
        assert_eq!(grant.api_key_id.as_deref(), Some("key-id"));
        assert_eq!(grant.api_key_name.as_deref(), Some("Test key"));
    }

    #[tokio::test]
    async fn principal_model_authorization_allows_every_model_when_unrestricted() {
        let mut unrestricted = TestStore::valid();
        unrestricted
            .project
            .as_mut()
            .expect("test project")
            .allow_all_models = true;
        unrestricted.binding = false;
        unrestricted.visible_model_ids.clear();

        let grant = Security::new(Some(&unrestricted))
            .authorize_principal_model(&Principal::new("key-id"), &protected_model())
            .await
            .expect("allow_all_models authorizes every model");

        assert_eq!(grant.api_key_id.as_deref(), Some("key-id"));
        assert_eq!(grant.api_key_name.as_deref(), Some("Test key"));

        let mut empty_restricted = TestStore::valid();
        empty_restricted.binding = false;
        empty_restricted.visible_model_ids.clear();
        assert!(matches!(
            Security::new(Some(&empty_restricted))
                .authorize_principal_model(&Principal::new("key-id"), &protected_model())
                .await,
            Err(GatewayError::Forbidden {
                reason: AccessDenial::ModelNotAllowed
            })
        ));
    }

    #[test]
    fn inference_header_precedence_is_bearer_then_anthropic_then_google() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer bearer-secret"),
        );
        headers.insert("x-api-key", HeaderValue::from_static("anthropic-secret"));
        headers.insert("x-goog-api-key", HeaderValue::from_static("google-secret"));
        assert_eq!(
            ClientCredential::from_inference_headers(&headers).secret(),
            Some("bearer-secret")
        );

        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer   "));
        assert_eq!(
            ClientCredential::from_inference_headers(&headers).secret(),
            Some("anthropic-secret")
        );
    }

    #[test]
    fn inference_header_profile_rejects_empty_and_illegal_values() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_bytes(&[0xff]).expect("opaque invalid UTF-8 header"),
        );
        headers.insert("x-api-key", HeaderValue::from_static(""));
        headers.insert("x-goog-api-key", HeaderValue::from_static("   "));

        assert!(
            ClientCredential::from_inference_headers(&headers)
                .secret()
                .is_none()
        );
    }

    #[tokio::test]
    async fn storage_failure_is_typed_without_exposing_the_credential() {
        let mut unavailable = TestStore::valid();
        unavailable.fail_lookup = true;
        let error = Security::new(Some(&unavailable))
            .authorize_principal_model(&Principal::new("key-id"), &protected_model())
            .await
            .expect_err("storage failure must reject");

        assert!(matches!(error, GatewayError::Internal { .. }));
        assert!(!format!("{error:?}").contains("key-id"));
        assert!(!error.message().contains("key-id"));
    }

    #[test]
    fn bearer_header_profile_accepts_only_a_single_bearer_credential() {
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", HeaderValue::from_static("anthropic-secret"));
        headers.insert("x-goog-api-key", HeaderValue::from_static("google-secret"));
        assert!(
            ClientCredential::from_bearer_headers(&headers)
                .secret()
                .is_none()
        );

        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("bearer search-secret"),
        );
        assert_eq!(
            ClientCredential::from_bearer_headers(&headers).secret(),
            Some("search-secret")
        );

        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer search-secret extra"),
        );
        assert!(
            ClientCredential::from_bearer_headers(&headers)
                .secret()
                .is_none()
        );

        headers.clear();
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer"));
        assert!(
            ClientCredential::from_bearer_headers(&headers)
                .secret()
                .is_none()
        );
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Basic search-secret"),
        );
        assert!(
            ClientCredential::from_bearer_headers(&headers)
                .secret()
                .is_none()
        );
    }

    #[tokio::test]
    async fn required_principal_covers_transport_authentication_states() {
        assert!(matches!(
            Security::new(Some(&TestStore::valid()))
                .required_principal(&ClientCredential { secret: None })
                .await,
            Err(GatewayError::Unauthorized {
                reason: AuthFailure::Missing
            })
        ));

        let mut invalid = TestStore::valid();
        invalid.key = None;
        assert!(matches!(
            Security::new(Some(&invalid))
                .required_principal(&credential())
                .await,
            Err(GatewayError::Unauthorized {
                reason: AuthFailure::Invalid
            })
        ));

        let mut disabled = TestStore::valid();
        disabled.key.as_mut().expect("test key").is_enabled = false;
        assert!(matches!(
            Security::new(Some(&disabled))
                .required_principal(&credential())
                .await,
            Err(GatewayError::Forbidden { .. })
        ));

        let expired = TestStore::expired();
        assert!(matches!(
            Security::new(Some(&expired))
                .required_principal(&credential())
                .await,
            Err(GatewayError::Unauthorized {
                reason: AuthFailure::Expired
            })
        ));

        assert!(matches!(
            Security::new(None).required_principal(&credential()).await,
            Err(GatewayError::Internal { .. })
        ));

        let valid = TestStore::valid();
        assert_eq!(
            Security::new(Some(&valid))
                .required_principal(&credential())
                .await
                .expect("valid required Principal"),
            Principal::new("key-id")
        );

        let mut project_disabled = TestStore::valid();
        project_disabled
            .project
            .as_mut()
            .expect("test project")
            .is_enabled = false;
        assert!(matches!(
            Security::new(Some(&project_disabled))
                .required_principal(&credential())
                .await,
            Err(GatewayError::Forbidden {
                reason: AccessDenial::ProjectDisabled
            })
        ));
    }
}
