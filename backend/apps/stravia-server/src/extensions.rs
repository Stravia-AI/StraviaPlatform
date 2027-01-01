//! Composition extensions for embedding and extending `stravia-server`.
//!
//! 启动配置只持有可重复使用的扩展；HTTP 路由属于本次启动的网关。

use std::sync::Arc;

use axum::Router;
use serde::{Deserialize, Serialize};
use stravia_admin::identity::{AdminAuthProvider, AdminAuthorizer};
use stravia_core::{Gateway, GatewayBuilder, GatewayExtension, GatewayExtensions, PreparedGateway};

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
    #[serde(default)]
    pub permissions: Vec<String>,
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

/// 宿主作为独立的网关扩展安装。不要在扩展内持有 Gateway；路由通过 State 获取它。
#[async_trait::async_trait]
pub trait ServerHostExtension: Send + Sync {
    async fn mount_gateway(
        &self,
        gateway: &Gateway,
        extensions: &mut GatewayExtensions,
    ) -> anyhow::Result<MountedHttpRoutes>;
}

/// `/api/v1` 下同一组管理路由的授权声明。动作由 HTTP 方法决定。
#[derive(Clone, Copy, Debug)]
pub enum AdminRouteScope {
    /// 兼容旧路由：仅实例管理员，且继续按 `http_route` 和请求路径授权。
    Instance,
    /// 按资源授权。参数名对应 Axum 路径捕获，不含花括号；缺失时拒绝。
    /// 未声明 `project_param` 时仅限实例管理员。声明后必须以该路径参数为准，
    /// 处理器不得用查询或请求体覆盖它。
    Resource {
        kind: &'static str,
        id_param: Option<&'static str>,
        project_param: Option<&'static str>,
    },
    /// 无项目路径参数，显式委托授权器判断资源权限，包括受限主体的访问。
    ResourcePolicy {
        kind: &'static str,
        id_param: Option<&'static str>,
    },
}

/// 只接受已验证的站内静态路径，不提供任意根路由或跨站跳转。
#[derive(Clone, Default)]
pub struct SiteRedirects(std::collections::BTreeMap<String, String>);

impl SiteRedirects {
    pub(crate) fn mount(self, mut app: Router) -> Router {
        use axum::{
            http::{StatusCode, Uri, header},
            routing::get,
        };
        for (from, to) in self.0 {
            app = app.route(
                &from,
                get(move |uri: Uri| async move {
                    let location = match uri.query() {
                        Some(query) => format!("{to}?{query}"),
                        None => to,
                    };
                    (
                        StatusCode::FOUND,
                        [
                            (header::LOCATION, location),
                            (header::CACHE_CONTROL, "no-store".to_owned()),
                        ],
                    )
                }),
            );
        }
        app
    }
}

/// 本次启动的 HTTP 装配结果。自定义验证器必须接受本地签发的原生管理会话。
#[derive(Clone, Default)]
pub struct MountedHttpRoutes {
    pub admin_auth_provider: Option<Arc<dyn AdminAuthProvider>>,
    pub admin_authorizer: Option<Arc<dyn AdminAuthorizer>>,
    pub capability_provider: Option<Arc<dyn CapabilityProvider>>,
    pub operations: Option<crate::operations::RegisteredOperations>,
    pub extra_admin_routes: Option<Router<Gateway>>,
    pub scoped_admin_routes: Vec<(AdminRouteScope, Router<Gateway>)>,
    pub extra_public_routes: Option<Router<Gateway>>,
    pub site_redirects: SiteRedirects,
}

impl MountedHttpRoutes {
    /// GET/HEAD 使用 302 跳转并原样保留查询串。来源不能覆盖协议或管理接口。
    pub fn with_site_redirect(mut self, from_path: &str, to_path: &str) -> anyhow::Result<Self> {
        for path in [from_path, to_path] {
            anyhow::ensure!(
                path.starts_with('/')
                    && !path.contains("//")
                    && path
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"/-._~".contains(&b))
                    && !path.split('/').any(|segment| matches!(segment, "." | "..")),
                "expected a static site path"
            );
        }
        anyhow::ensure!(
            !crate::is_reserved_api_namespace(from_path) && from_path != to_path,
            "invalid site redirect source"
        );
        anyhow::ensure!(
            self.site_redirects
                .0
                .insert(from_path.into(), to_path.into())
                .is_none(),
            "duplicate site redirect"
        );
        Ok(self)
    }
    /// 在挂载前校验扩展与内置操作的冲突，共用管理鉴权、CLI 目录和 OpenAPI。
    pub fn with_extra_operations(
        mut self,
        extra: crate::operations::OperationRegistry,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            self.operations.is_none(),
            "operations already registered; merge registries before mounting"
        );
        self.operations = Some(extra.register()?);
        Ok(self)
    }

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

    /// 兼容原有挂载方式，仅允许实例管理员。项目路由请用 [`Self::with_scoped_admin_routes`]。
    pub fn with_extra_admin_routes(mut self, routes: Router<Gateway>) -> Self {
        self.extra_admin_routes = Some(routes);
        self
    }

    /// 追加一组受统一管理认证、来源校验及 `AdminAuthorizer` 保护的路由。
    pub fn with_scoped_admin_routes(
        mut self,
        scope: AdminRouteScope,
        routes: Router<Gateway>,
    ) -> Self {
        self.scoped_admin_routes.push((scope, routes));
        self
    }

    /// Mounts extra unauthenticated routes under `/api/v1` protected by `AdminEntryPolicy` and CORS.
    pub fn with_extra_public_routes(mut self, routes: Router<Gateway>) -> Self {
        self.extra_public_routes = Some(routes);
        self
    }
}

#[derive(Clone, Default)]
pub struct HttpAppExtensions {
    pub post_prepare_hook: Option<Arc<dyn PostPrepareHook>>,
    pub gateway_extensions: Vec<Arc<dyn GatewayExtension>>,
    host_extension: Option<Arc<dyn ServerHostExtension>>,
    host_conflict: bool,
}

impl HttpAppExtensions {
    /// 只允许注册一个 HTTP 宿主。不同于可累加的 [`Self::with_gateway_extensions`]，
    /// 重复调用不会替换首个宿主；启动时在挂载前返回 `SlotConflict("host_extension")`。
    pub fn with_host_extension(mut self, host: Arc<dyn ServerHostExtension>) -> Self {
        if self.host_extension.is_some() {
            self.host_conflict = true;
        } else {
            self.host_extension = Some(host);
        }
        self
    }

    /// Replace the storage preparation path for startup and setup with the host's locked migration path.
    pub fn with_post_prepare_hook(mut self, hook: Arc<dyn PostPrepareHook>) -> Self {
        self.post_prepare_hook = Some(hook);
        self
    }

    /// Registers a [`GatewayExtension`] invoked when starting `Gateway` during
    /// server startup and `/setup` completion.
    pub fn with_gateway_extensions(mut self, extension: Arc<dyn GatewayExtension>) -> Self {
        self.gateway_extensions.push(extension);
        self
    }

    pub(crate) async fn start_gateway(
        &self,
        prepared: PreparedGateway,
    ) -> anyhow::Result<(Gateway, MountedHttpRoutes)> {
        if self.host_conflict {
            return Err(stravia_core::SlotConflict("host_extension").into());
        }
        let mut extensions = self.gateway_extensions.clone();
        start_with_host(self.host_extension.clone(), |host| {
            extensions.extend(host);
            prepared
                .with_pg18_availability()
                .start_with_extensions(extensions)
        })
        .await
    }
}

/// 在已有 Builder 扩展之后安装宿主，与预备网关启动路径共用同一装配顺序。
pub async fn build_host_gateway(
    builder: GatewayBuilder,
    host: Option<Arc<dyn ServerHostExtension>>,
) -> anyhow::Result<(Gateway, MountedHttpRoutes)> {
    start_with_host(host, |host| {
        match host {
            Some(extension) => builder.extension(extension),
            None => builder,
        }
        .build()
    })
    .await
}

struct HostMount {
    host: Arc<dyn ServerHostExtension>,
    routes: tokio::sync::mpsc::Sender<MountedHttpRoutes>,
}

#[async_trait::async_trait]
impl GatewayExtension for HostMount {
    async fn install(
        &self,
        gateway: &Gateway,
        extensions: &mut GatewayExtensions,
    ) -> anyhow::Result<()> {
        let routes = self.host.mount_gateway(gateway, extensions).await?;
        self.routes
            .try_send(routes)
            .map_err(|_| anyhow::anyhow!("host routes already mounted or startup cancelled"))
    }
}

async fn start_with_host<F>(
    host: Option<Arc<dyn ServerHostExtension>>,
    start: impl FnOnce(Option<Arc<dyn GatewayExtension>>) -> F,
) -> anyhow::Result<(Gateway, MountedHttpRoutes)>
where
    F: Future<Output = anyhow::Result<Gateway>>,
{
    let Some(host) = host else {
        return Ok((start(None).await?, MountedHttpRoutes::default()));
    };
    // 通道只在本次启动期间传递一次结果。安装同步于启动，不等待迟到的路由。
    let (routes, mut mounted) = tokio::sync::mpsc::channel(1);
    let gateway = start(Some(Arc::new(HostMount { host, routes }))).await?;
    match mounted.try_recv() {
        Ok(routes) => Ok((gateway, routes)),
        Err(error) => {
            gateway.shutdown().await;
            Err(anyhow::Error::new(error).context("host did not mount HTTP routes"))
        }
    }
}
