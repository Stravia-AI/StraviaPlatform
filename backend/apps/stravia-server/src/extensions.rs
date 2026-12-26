//! Composition extensions for embedding and extending `stravia-server`.
//!
//! Community Edition runs with [`HttpAppExtensions::default()`], installing
//! single-admin authentication/authorization and reporting `edition: "ce"`.
//! External shells (such as `ee/`) inject custom capability snapshots,
//! authentication/authorization providers, migration hooks, and extra routes
//! through [`HttpAppExtensions`] without duplicating server bootstrap or middleware.

use std::sync::Arc;

use axum::Router;
use serde::{Deserialize, Serialize};
use stravia_admin::identity::{AdminAuthProvider, AdminAuthorizer};
use stravia_core::{Gateway, GatewayExtensionFactory, PreparedGateway};

/// Distribution edition reported by `GET /api/v1/capabilities`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Edition {
    Ce,
    Commercial,
}

/// Licensed commercial tier when running a commercial build.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LicenseTier {
    Pro,
    Enterprise,
}

/// Offline license verification status when running a commercial build.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LicenseStatus {
    Valid,
    Missing,
    Expired,
    Invalid,
}

/// Capability snapshot supplied by a [`CapabilityProvider`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapabilitiesSnapshot {
    pub edition: Edition,
    pub license_tier: Option<LicenseTier>,
    pub license_status: Option<LicenseStatus>,
    pub capabilities: Vec<String>,
    pub degraded_reason: Option<String>,
}

/// Wire JSON payload returned by authenticated `GET /api/v1/capabilities`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilitiesResponse {
    pub edition: Edition,
    pub license_tier: Option<LicenseTier>,
    pub license_status: Option<LicenseStatus>,
    pub capabilities: Vec<String>,
    pub degraded_reason: Option<String>,
    pub auth_mode: String,
}

/// Supplies edition, license status, and active capability keys to `/api/v1/capabilities`.
pub trait CapabilityProvider: Send + Sync {
    fn capabilities(&self) -> CapabilitiesSnapshot;

    /// 每次业务准入或读取额度时，在实例锁内按账本时点判定是否适用免费上限。不限时仍计数。
    /// `at_ms` 是已校验的 Unix 毫秒。宿主须按该时刻及实例核验本地授权，不能再取墙钟或做 I/O。
    /// 旧宿主只提供状态快照，无授权起止时间；保留有效商业等级豁免，不根据功能列表推断。
    fn instance_window_applies(&self, _instance_id: &str, _at_ms: i64) -> bool {
        let snapshot = self.capabilities();
        !(snapshot.edition == Edition::Commercial
            && snapshot.license_status == Some(LicenseStatus::Valid)
            && snapshot.license_tier.is_some())
    }
}

/// Default Community Edition capability provider reporting zero commercial capabilities.
#[derive(Clone, Copy, Debug, Default)]
pub struct CeCapabilityProvider;

impl CapabilityProvider for CeCapabilityProvider {
    fn capabilities(&self) -> CapabilitiesSnapshot {
        CapabilitiesSnapshot {
            edition: Edition::Ce,
            license_tier: None,
            license_status: None,
            capabilities: Vec::new(),
            degraded_reason: None,
        }
    }
}

/// 宿主的唯一存储准备入口；启动、完成设置与管理员恢复共用。
#[async_trait::async_trait]
pub trait PostPrepareHook: Send + Sync {
    /// 以已验证的配置调用 Gateway::prepare_with_migrations，在同一互斥区内
    /// 预检两账后再升级。返回未启动后台任务的网关；历史冲突或执行失败时返回错误。
    async fn prepare_gateway(
        &self,
        config: stravia_core::config::GatewayConfig,
    ) -> anyhow::Result<PreparedGateway>;
}

/// Optional composition extensions injected into `HttpAppConfig` and `ServerStartupConfig`.
#[derive(Clone, Default)]
pub struct HttpAppExtensions {
    pub admin_auth_provider: Option<Arc<dyn AdminAuthProvider>>,
    pub admin_authorizer: Option<Arc<dyn AdminAuthorizer>>,
    pub capability_provider: Option<Arc<dyn CapabilityProvider>>,
    pub operations: Option<crate::operations::RegisteredOperations>,
    pub extra_admin_routes: Option<Router<Gateway>>,
    pub extra_public_routes: Option<Router>,
    pub post_prepare_hook: Option<Arc<dyn PostPrepareHook>>,
    pub gateway_extensions: Option<Arc<dyn GatewayExtensionFactory>>,
}

impl HttpAppExtensions {
    pub fn with_admin_auth_provider(mut self, provider: Arc<dyn AdminAuthProvider>) -> Self {
        self.admin_auth_provider = Some(provider);
        self
    }

    pub fn with_admin_authorizer(mut self, authorizer: Arc<dyn AdminAuthorizer>) -> Self {
        self.admin_authorizer = Some(authorizer);
        self
    }

    pub fn with_capability_provider(mut self, provider: Arc<dyn CapabilityProvider>) -> Self {
        self.capability_provider = Some(provider);
        self
    }

    /// Mounts extra routes under `/api/v1` with access to `State<Gateway>`, protected by
    /// `require_admin`, `AdminAuthorizer`, `AdminEntryPolicy`, and Origin/CSRF validation.
    pub fn with_extra_admin_routes(mut self, routes: Router<Gateway>) -> Self {
        self.extra_admin_routes = Some(routes);
        self
    }

    /// Mounts extra unauthenticated routes under `/api/v1` protected by `AdminEntryPolicy` and CORS.
    pub fn with_extra_public_routes(mut self, routes: Router) -> Self {
        self.extra_public_routes = Some(routes);
        self
    }

    /// Replace the storage preparation path for startup and setup with the host's locked migration path.
    pub fn with_post_prepare_hook(mut self, hook: Arc<dyn PostPrepareHook>) -> Self {
        self.post_prepare_hook = Some(hook);
        self
    }

    /// Registers a [`GatewayExtensionFactory`] invoked when starting `Gateway` during
    /// server startup and `/setup` completion.
    pub fn with_gateway_extensions(mut self, factory: Arc<dyn GatewayExtensionFactory>) -> Self {
        self.gateway_extensions = Some(factory);
        self
    }
}
