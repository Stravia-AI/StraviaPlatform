//! Seam between `stravia-core` and the downstream `stravia-admin` crate.
//!
//! `Gateway` holds a single `Arc<dyn AdminRuntimeSeam>`. Production binaries (`stravia-server`,
//! `stravia-desktop`) and admin integration tests attach `stravia_admin::AdminRuntime` via
//! `GatewayBuilder::admin_runtime(...)` (or `GatewayBuilderAdminExt::with_admin()`). Pure
//! `stravia-core` unit tests use [`NoopAdminRuntimeSeam`], which still serves read-only route
//! listings and media admin views directly over `Gateway`'s storage and cache.

use std::any::Any;
use std::sync::Arc;

use async_trait::async_trait;
use stravia_media::MediaKind;
use stravia_media::admin::{
    EligibleMediaModel, MediaAdmin, MediaAdminHost, MediaAdminModel, MediaWriteError,
};
use stravia_runtime_contract::agent::{AgentDefinitionConfig, AgentDefinitionId};
use stravia_runtime_contract::{CancellationToken, Deadline};

use crate::Gateway;
use crate::config::GatewayConfig;
use crate::db::models::{OAuthCredential, RouteConfig, RoutePurpose};
use crate::gateway::RuntimeStorageKind;
use crate::interaction_observation::RunObserver;
use crate::plugin::execution::PreparedVendorExecution;
use crate::provider_models::{ModelChangeSource, ProviderModelSyncSummary};
use crate::proxy::security::ModelCatalogAccess;
use crate::storage::DynStorage;

// 供独立的管理实现复用 Core 的原子快照类型。
#[doc(hidden)]
pub use arc_swap::ArcSwap;

pub struct AdminInitContext<'a> {
    pub storage: &'a DynStorage,
    pub storage_kind: RuntimeStorageKind,
    pub sqlite_pool: Option<&'a sqlx::SqlitePool>,
    pub postgres_pool: Option<&'a sqlx::Pool<sqlx::Postgres>>,
    pub config: &'a GatewayConfig,
}

#[async_trait]
pub trait AdminRuntimeSeam: Send + Sync + Any {
    fn as_any(&self) -> &(dyn Any + Send + Sync);

    /// Initializes admin runtime stores (`AllowanceSampleStore`, `UpdateService`,
    /// `ProviderAllowanceState`) before marketplace setup and returns whether the official
    /// plugin marketplace should include prereleases.
    async fn init_before_marketplace(&self, ctx: AdminInitContext<'_>) -> anyhow::Result<bool>;

    /// Upgrades installed provider configurations after bundled vendor plugins are reconciled.
    async fn upgrade_installed_provider_configurations(&self, gw: &Gateway) -> anyhow::Result<()>;

    /// Freezes startup recovery sets and spawns background admin maintenance loops.
    async fn start_background_tasks(
        &self,
        gw: &Gateway,
        maintenance_started_at: tokio::time::Instant,
    ) -> anyhow::Result<()>;

    /// Synchronizes a single provider's model inventory.
    async fn sync_provider_models(
        &self,
        gw: &Gateway,
        provider_id: &str,
        source: ModelChangeSource,
    ) -> anyhow::Result<ProviderModelSyncSummary>;

    /// Extracts a concise failure cause label for background provider model sync logging.
    fn sync_failure_cause(&self, error: &anyhow::Error) -> String;

    /// Returns whether the provider's OAuth credential needs pre-execution refresh and is not in
    /// refresh error backoff.
    fn should_refresh_provider_oauth(&self, provider_id: &str, oauth: &OAuthCredential) -> bool;

    /// Performs pre-execution OAuth refresh under the pinned lease.
    #[allow(clippy::too_many_arguments)]
    async fn refresh_provider_oauth_with_lease(
        &self,
        gw: &Gateway,
        provider_id: &str,
        pinned: &PreparedVendorExecution,
        cancellation: CancellationToken,
        deadline: Deadline,
        rejected: bool,
        linked_observer: Option<&RunObserver>,
    ) -> anyhow::Result<OAuthCredential>;

    /// Performs post-401 auth recovery under the pinned lease.
    async fn recover_provider_auth_with_lease(
        &self,
        gw: &Gateway,
        provider_id: &str,
        pinned: &PreparedVendorExecution,
        cancellation: CancellationToken,
        deadline: Deadline,
        linked_observer: Option<&RunObserver>,
    ) -> anyhow::Result<()>;

    /// Counts active vendor auth sessions affected by a vendor plugin operation.
    async fn affected_vendor_auth_sessions(&self, gw: &Gateway, vendor_id: &str) -> usize;

    /// Cancels active vendor auth sessions for a vendor plugin.
    async fn cancel_vendor_sessions(&self, gw: &Gateway, vendor_id: &str);

    /// Lists client-visible inference routes for `/v1/models`.
    async fn client_routes(
        &self,
        gw: &Gateway,
        access: &ModelCatalogAccess,
        with_compaction: bool,
    ) -> anyhow::Result<Vec<RouteConfig>>;

    /// 公开目录按可见目标批量读取规格；无管理运行时时不声明原生压缩能力。
    async fn project_public_catalog(
        &self,
        gw: &Gateway,
        routes: &mut [RouteConfig],
    ) -> anyhow::Result<RouteModelSpecs> {
        project_basic_route_targets(gw, routes).await
    }

    /// Lists all configured routes with target projections.
    async fn list_models(&self, gw: &Gateway) -> anyhow::Result<Vec<RouteConfig>>;

    /// Notifies background allowance watchers that provider suspension/account-hold state changed.
    fn notify_allowance_changed(&self);
}

const MAX_ACCOUNT_HOLD_URL_LEN: usize = 4096;

/// Validate an upstream-supplied verification/appeal/help URL before storing
/// or returning it to clients: absolute `http(s)` only, no embedded userinfo,
/// no ASCII control characters, and bounded length.
pub fn validate_account_hold_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_ACCOUNT_HOLD_URL_LEN
        || trimmed.bytes().any(|byte| byte <= 0x1f || byte == 0x7f)
    {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    Some(parsed.into())
}

/// Default seam used when `stravia-admin` is not attached (e.g. pure `stravia-core` unit tests).
#[derive(Debug, Default)]
pub struct NoopAdminRuntimeSeam;

#[async_trait]
impl AdminRuntimeSeam for NoopAdminRuntimeSeam {
    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }

    async fn init_before_marketplace(&self, _ctx: AdminInitContext<'_>) -> anyhow::Result<bool> {
        Ok(semver::Version::parse(env!("CARGO_PKG_VERSION"))
            .map(|v| !v.pre.is_empty())
            .unwrap_or(false))
    }

    async fn upgrade_installed_provider_configurations(&self, _gw: &Gateway) -> anyhow::Result<()> {
        Ok(())
    }

    async fn start_background_tasks(
        &self,
        _gw: &Gateway,
        _maintenance_started_at: tokio::time::Instant,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn sync_provider_models(
        &self,
        _gw: &Gateway,
        _provider_id: &str,
        _source: ModelChangeSource,
    ) -> anyhow::Result<ProviderModelSyncSummary> {
        anyhow::bail!("admin runtime is not attached; provider model sync unavailable")
    }

    fn sync_failure_cause(&self, error: &anyhow::Error) -> String {
        error.to_string()
    }

    fn should_refresh_provider_oauth(&self, _provider_id: &str, _oauth: &OAuthCredential) -> bool {
        false
    }

    async fn refresh_provider_oauth_with_lease(
        &self,
        _gw: &Gateway,
        _provider_id: &str,
        _pinned: &PreparedVendorExecution,
        _cancellation: CancellationToken,
        _deadline: Deadline,
        _rejected: bool,
        _linked_observer: Option<&RunObserver>,
    ) -> anyhow::Result<OAuthCredential> {
        anyhow::bail!("admin runtime is not attached; OAuth refresh unavailable")
    }

    async fn recover_provider_auth_with_lease(
        &self,
        _gw: &Gateway,
        _provider_id: &str,
        _pinned: &PreparedVendorExecution,
        _cancellation: CancellationToken,
        _deadline: Deadline,
        _linked_observer: Option<&RunObserver>,
    ) -> anyhow::Result<()> {
        anyhow::bail!("admin runtime is not attached; auth recovery unavailable")
    }

    async fn affected_vendor_auth_sessions(&self, _gw: &Gateway, _vendor_id: &str) -> usize {
        0
    }

    async fn cancel_vendor_sessions(&self, _gw: &Gateway, _vendor_id: &str) {}

    async fn client_routes(
        &self,
        gw: &Gateway,
        access: &ModelCatalogAccess,
        _with_compaction: bool,
    ) -> anyhow::Result<Vec<RouteConfig>> {
        let mut routes = gw
            .model_cache
            .load()
            .models()
            .iter()
            .filter(|route| {
                route.purpose == Some(RoutePurpose::Inference)
                    && !route.model_id.trim().is_empty()
                    && access.allows(&route.id)
            })
            .cloned()
            .collect::<Vec<_>>();
        project_basic_route_targets(gw, &mut routes).await?;
        routes.sort_by(|left, right| {
            left.effective_display_name()
                .cmp(right.effective_display_name())
                .then_with(|| left.model_id.cmp(&right.model_id))
        });
        Ok(routes)
    }

    async fn list_models(&self, gw: &Gateway) -> anyhow::Result<Vec<RouteConfig>> {
        let mut routes = gw.storage.routes().list().await?;
        project_basic_route_targets(gw, &mut routes).await?;
        Ok(routes)
    }

    fn notify_allowance_changed(&self) {}
}

pub type RouteModelSpecs =
    std::collections::HashMap<(String, String), crate::provider_models::ProviderModelRecord>;

pub async fn route_model_specs(
    gw: &Gateway,
    routes: &[RouteConfig],
) -> anyhow::Result<RouteModelSpecs> {
    let targets = routes
        .iter()
        .flat_map(|route| &route.targets)
        .filter_map(|target| target.destination.as_provider())
        .map(|(provider, model)| (provider.to_string(), model.trim().to_owned()))
        .collect::<std::collections::HashSet<_>>();
    if targets.is_empty() {
        return Ok(Default::default());
    }
    gw.storage
        .provider_models()
        .route_model_specs(&targets)
        .await
}

pub(crate) async fn project_basic_route_targets(
    gw: &Gateway,
    routes: &mut [RouteConfig],
) -> anyhow::Result<RouteModelSpecs> {
    let specs = route_model_specs(gw, routes).await?;
    let mut search_channels = std::collections::HashSet::new();
    if !specs.is_empty() {
        for provider in gw.storage.providers().list().await? {
            if let Some(vendor) = provider.vendor.as_deref()
                && let Ok(descriptor) = gw.vendor_plugins.descriptor(vendor.trim())
                && descriptor.channels.iter().any(|channel| {
                    channel.id == provider.channel.as_deref().unwrap_or("default")
                        && channel
                            .capabilities
                            .contains(&stravia_vendor_sdk::Capability::Search)
                })
            {
                search_channels.insert(provider.id);
            }
        }
    }
    project_with_channels(routes, &specs, |id| search_channels.contains(id));
    Ok(specs)
}

fn project_with_channels(
    routes: &mut [RouteConfig],
    specs: &RouteModelSpecs,
    search_channel: impl Fn(&str) -> bool,
) {
    use crate::db::identity::TargetDestination;
    use std::collections::BTreeMap;

    struct BasicProjection {
        name: Option<String>,
        context_window: Option<u64>,
        max_output_tokens: Option<u32>,
        supports_image_input: bool,
        route_purposes: Vec<RoutePurpose>,
    }

    let mut projections = BTreeMap::new();
    for route in &mut *routes {
        for target in &mut route.targets {
            target.purpose_mismatch = true;
            target.route_purposes.clear();
            if let TargetDestination::Model {
                provider_id,
                model_id,
            } = &target.destination
            {
                let key = (provider_id.to_string(), model_id.trim().to_owned());
                if !projections.contains_key(&key)
                    && let Some(spec) = specs.get(&key)
                {
                    let record = &spec.metadata;
                    let name = record
                        .name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let context_window = record.registered_context();
                    let supports_image_input = record
                        .modalities
                        .as_ref()
                        .is_some_and(|m| m.input.iter().any(|v| v == "image"));
                    let route_purposes = spec.route_purposes(search_channel(&key.0));
                    projections.insert(
                        key.clone(),
                        BasicProjection {
                            name,
                            context_window,
                            max_output_tokens: record.effective_output(),
                            supports_image_input,
                            route_purposes,
                        },
                    );
                }
                if let Some(proj) = projections.get(&key) {
                    target.model_name.clone_from(&proj.name);
                    target
                        .route_purposes
                        .extend(proj.route_purposes.iter().copied());
                }
                target.purpose_mismatch = route
                    .purpose
                    .is_none_or(|purpose| !target.route_purposes.contains(&purpose));
            }
        }
        let mut enabled_targets = route.targets.iter().filter(|t| t.enabled).peekable();
        let has_enabled = enabled_targets.peek().is_some();
        let mut raw_max_output: Option<u32> = None;
        let mut min_ctx: Option<u64> = None;
        let mut all_ctx = has_enabled;
        let mut all_img = has_enabled;
        for target in enabled_targets {
            let proj = match &target.destination {
                TargetDestination::Model {
                    provider_id,
                    model_id,
                } => projections.get(&(provider_id.to_string(), model_id.trim().to_owned())),
                _ => None,
            };
            raw_max_output = raw_max_output.max(proj.and_then(|p| p.max_output_tokens));
            match proj.and_then(|p| p.context_window).filter(|&v| v > 0) {
                Some(v) => min_ctx = Some(min_ctx.map_or(v, |cur| cur.min(v))),
                None => all_ctx = false,
            }
            if !proj.is_some_and(|p| p.supports_image_input) {
                all_img = false;
            }
        }
        route.context_window = if all_ctx { min_ctx } else { None };
        route.max_output_tokens = stravia_runtime_contract::protocol::ir::clamp_max_output_tokens(
            raw_max_output,
            route.context_window,
        );
        route.supports_image_input = all_img;
        route.refresh_supported_thinking_levels();
    }
}

struct GatewayMediaAdminHost(Gateway);

#[async_trait]
impl MediaAdminHost for GatewayMediaAdminHost {
    fn storage_available(&self) -> bool {
        self.0.media_derivatives.is_some()
    }

    async fn snapshot(&self, kind: MediaKind) -> Result<stravia_media::admin::MediaSnapshot, ()> {
        self.0.media_snapshot(kind, true).await.map_err(|_| ())
    }
    async fn patch_config(
        &self,
        kind: MediaKind,
        revision: i64,
        config: &AgentDefinitionConfig,
        audio: Option<&stravia_media::admin::AudioUnderstandingConfig>,
    ) -> Result<Option<i64>, MediaWriteError> {
        let audio = audio
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| MediaWriteError::Unavailable)?;
        let result = self
            .0
            .agent_definitions
            .replace_media(
                &AgentDefinitionId::new(kind.definition_id()),
                revision,
                config,
                audio
                    .as_deref()
                    .map(|value| (value, self.0.storage.settings())),
            )
            .await
            .map_err(|_| MediaWriteError::Unavailable)?;
        if result.is_some() {
            crate::storage::bump_config_epoch(self.0.storage.settings())
                .await
                .map_err(|_| MediaWriteError::Committed)?;
        }
        Ok(result)
    }

    async fn models(&self) -> Result<Vec<MediaAdminModel>, ()> {
        let mut result = Vec::new();
        for model in self.0.list_models().await.map_err(|_| ())? {
            let route = crate::media::route_metadata(&self.0, &model).await;
            let display_name = model.effective_display_name().to_string();
            result.push(MediaAdminModel {
                route,
                view: EligibleMediaModel {
                    id: model.id.into(),
                    model_id: model.model_id.into(),
                    display_name,
                    supported_thinking_levels: model.supported_thinking_levels,
                },
            });
        }
        Ok(result)
    }
}

impl Gateway {
    pub(crate) async fn media_snapshot(
        &self,
        kind: MediaKind,
        include_audio: bool,
    ) -> anyhow::Result<stravia_media::admin::MediaSnapshot> {
        let (config, revision, raw) = self
            .agent_definitions
            .media_snapshot(
                &AgentDefinitionId::new(kind.definition_id()),
                (include_audio && kind == MediaKind::Audio).then(|| self.storage.settings()),
            )
            .await?;
        let audio = raw
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .inspect_err(|error| {
                tracing::warn!(
                    line = error.line(),
                    column = error.column(),
                    "Invalid global audio configuration"
                )
            })?
            .unwrap_or_default();
        Ok(stravia_media::admin::MediaSnapshot {
            config,
            revision,
            audio,
        })
    }
    pub fn media_admin(&self) -> MediaAdmin {
        MediaAdmin::new(Arc::new(GatewayMediaAdminHost(self.clone())))
    }
    // SQLite 的运行时投影仅跟踪本实例写入；管理回读不能用它核实另一个实例的提交。
    pub(crate) async fn media_admin_setting(&self, key: &str) -> anyhow::Result<Option<String>> {
        if let Some(pool) = self.sqlite_pool() {
            return Ok(
                sqlx::query_scalar("SELECT value FROM settings WHERE name=?")
                    .bind(key)
                    .fetch_optional(pool)
                    .await?,
            );
        }
        self.storage.settings().get(key).await
    }
    pub async fn list_models(&self) -> anyhow::Result<Vec<RouteConfig>> {
        self.admin_runtime().list_models(self).await
    }

    pub async fn validate_provider_configuration_snapshot(
        &self,
        provider: stravia_vendor_sdk::ProviderSnapshot,
        mode: stravia_vendor_sdk::ConfigValidationMode,
        context: crate::plugin::VendorCallContext,
    ) -> anyhow::Result<stravia_vendor_sdk::ConfigValidationResponse> {
        let request = stravia_vendor_sdk::ConfigValidationRequest {
            options: provider.options.clone(),
            mode,
        };
        let vendor_id = provider.provider_id.clone();
        let scope = self.create_vendor_session_scope(&vendor_id, None, provider)?;
        let execution = self
            .execute_vendor_session(
                &scope,
                crate::plugin::VendorRequest::ConfigValidation(request),
                context,
            )
            .await?;
        let _publication = execution.publication.write_fence().await?;
        let stravia_vendor_sdk::OperationOutput::ConfigValidation(validation) = execution.output
        else {
            anyhow::bail!("vendor returned the wrong configuration validation result")
        };
        Ok(validation)
    }
}

/// 持久化已完成，后续通知、清理或响应构造失败。调用方只能刷新，不应重放写入。
#[derive(Debug)]
pub struct OperationCommitted;
impl std::fmt::Display for OperationCommitted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Change committed. Refresh before making another change.")
    }
}

#[cfg(test)]
mod tests {
    use super::project_basic_route_targets;
    use crate::Gateway;
    use crate::config::GatewayConfig;
    use crate::db::identity::TargetDestination;
    use crate::db::models::{RouteConfig, RoutePurpose, TargetConfig, TargetConfigMode};
    use crate::provider_models::{
        NewProviderModelRecord, ProviderModelMetadata, ProviderModelPresence,
        ProviderModelSelectionPolicy, ProviderModelSourceKind, SnapshotState,
    };
    use crate::storage::MemoryStorage;
    use serde_json::json;
    use std::sync::Arc;

    fn target(route_id: &str, provider_id: &str, model: &str, enabled: bool) -> TargetConfig {
        TargetConfig {
            id: format!("tgt-{route_id}-{model}").into(),
            model_id: route_id.into(),
            destination: TargetDestination::new(provider_id.into(), model.into()),
            priority: 1,
            enabled,
            first_token_timeout_ms: 0,
            target_retry_budget: 0,
            target_cooldown_ms: 0,
            max_queue_wait_ms: None,
            config_mode: TargetConfigMode::default(),
            created_at: String::new(),
            model_name: None,
            thinking_level_map: Vec::new(),
            route_purposes: Vec::new(),
            purpose_mismatch: false,
        }
    }

    fn engine_target(
        route_id: &str,
        worker_id: &str,
        engine_id: &str,
        enabled: bool,
    ) -> TargetConfig {
        TargetConfig {
            id: format!("tgt-{route_id}-{worker_id}-{engine_id}").into(),
            model_id: route_id.into(),
            destination: TargetDestination::WorkerEngine {
                worker_id: worker_id.into(),
                engine_id: engine_id.into(),
                model_id: "local-llm".into(),
            },
            priority: 2,
            enabled,
            first_token_timeout_ms: 0,
            target_retry_budget: 0,
            target_cooldown_ms: 0,
            max_queue_wait_ms: None,
            config_mode: TargetConfigMode::default(),
            created_at: String::new(),
            model_name: None,
            thinking_level_map: Vec::new(),
            route_purposes: Vec::new(),
            purpose_mismatch: false,
        }
    }

    fn route(id: &str, targets: Vec<TargetConfig>) -> RouteConfig {
        RouteConfig {
            id: id.into(),
            model_id: id.into(),
            display_name: None,
            purpose: Some(RoutePurpose::Inference),
            balance: "traffic_equalization".into(),
            targets,
            is_enabled: true,
            default_thinking_level: None,
            web_search_bound: false,
            billing: None,
            created_at: String::new(),
            supported_thinking_levels: Vec::new(),
            context_window: None,
            max_output_tokens: None,
            supports_image_input: false,
            supports_remote_compaction: false,
        }
    }

    #[tokio::test]
    async fn basic_route_projection_clamps_max_output_to_context_window() {
        let dir = tempfile::tempdir().unwrap();
        let gw = Gateway::from_storage(
            GatewayConfig {
                data_dir: dir.path().to_path_buf(),
                ..GatewayConfig::default()
            },
            Arc::new(MemoryStorage::new(Vec::new(), Vec::new(), Vec::new())),
        )
        .await
        .unwrap();

        for (model_id, limit) in [
            (
                "deepseek",
                json!({ "context": 1_000_000, "output": 393_216 }),
            ),
            ("astra", json!({ "context": 272_000, "output": 128_000 })),
            ("mid", json!({ "context": 512_000, "output": 262_144 })),
            ("kimi", json!({ "context": 262_000, "output": 262_144 })),
            ("no-ctx", json!({ "output": 128_000 })),
            (
                "disabled-tiny",
                json!({ "context": 8_192, "output": 500_000 }),
            ),
        ] {
            let metadata = ProviderModelMetadata::from_source_value(
                model_id,
                json!({
                    "id": model_id,
                    "limit": limit,
                    "modalities": { "input": ["text"], "output": ["text"] }
                }),
            )
            .unwrap();
            gw.storage
                .provider_models()
                .create(
                    NewProviderModelRecord {
                        provider_id: "p1".into(),
                        model_id: model_id.into(),
                        source_kind: ProviderModelSourceKind::Discovered,
                        snapshot_state: SnapshotState::Local,
                        source_metadata: Some(metadata.clone()),
                        metadata_source_provider_id: None,
                        presence: ProviderModelPresence::Present,
                        selection_policy: ProviderModelSelectionPolicy::Auto,
                        metadata,
                    },
                    None,
                )
                .await
                .unwrap();
        }

        let mut routes = vec![
            // lead 混配 + 禁用目标不参与
            route(
                "lead",
                vec![
                    target("lead", "p1", "deepseek", true),
                    target("lead", "p1", "astra", true),
                    target("lead", "p1", "mid", true),
                    target("lead", "p1", "disabled-tiny", false),
                ],
            ),
            // 单目标 output > context
            route(
                "kimi-single",
                vec![target("kimi-single", "p1", "kimi", true)],
            ),
            // 部分目标缺 context：各单目标已钳制后取 max，不捏造 route.context_window
            route(
                "partial-ctx",
                vec![
                    target("partial-ctx", "p1", "kimi", true),
                    target("partial-ctx", "p1", "no-ctx", true),
                ],
            ),
            // 启用 Worker 引擎目标混配：route.context_window 退回 None 且不污染已钳制的 max_output_tokens
            route(
                "mixed-worker-engine",
                vec![
                    target("mixed-worker-engine", "p1", "kimi", true),
                    engine_target("mixed-worker-engine", "w1", "vllm", true),
                ],
            ),
            // 禁用 Worker 引擎目标不拉低 route.context_window
            route(
                "disabled-worker-engine",
                vec![
                    target("disabled-worker-engine", "p1", "kimi", true),
                    engine_target("disabled-worker-engine", "w1", "vllm", false),
                ],
            ),
        ];

        let specs = project_basic_route_targets(&gw, &mut routes).await.unwrap();
        let mut search = [route("search", vec![target("search", "p1", "kimi", true)])];
        search[0].purpose = Some(RoutePurpose::WebSearch);
        super::project_with_channels(&mut search, &specs, |_| false);
        assert!(search[0].targets[0].purpose_mismatch);
        super::project_with_channels(&mut search, &specs, |id| id == "p1");
        assert!(!search[0].targets[0].purpose_mismatch);

        assert_eq!(routes[0].context_window, Some(272_000));
        assert_eq!(routes[0].max_output_tokens, Some(272_000));

        assert_eq!(routes[1].context_window, Some(262_000));
        assert_eq!(routes[1].max_output_tokens, Some(262_000));

        assert_eq!(routes[2].context_window, None);
        assert_eq!(routes[2].max_output_tokens, Some(262_000));

        assert_eq!(routes[3].context_window, None);
        assert_eq!(routes[3].max_output_tokens, Some(262_000));

        assert_eq!(routes[4].context_window, Some(262_000));
        assert_eq!(routes[4].max_output_tokens, Some(262_000));
    }
}
