//! `stravia-admin` runtime state & [`AdminRuntimeSeam`] implementation.

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use stravia_core::admin_seam::{AdminInitContext, AdminRuntimeSeam, ArcSwap};
use stravia_core::db::models::{OAuthCredential, RouteConfig};
use stravia_core::interaction_observation::RunObserver;
use stravia_core::plugin::execution::PreparedVendorExecution;
use stravia_core::provider_models::{ModelChangeSource, ProviderModelSyncSummary};
use stravia_core::proxy::security::ModelCatalogAccess;
use stravia_core::{Gateway, GatewayBuilder, PreparedGateway, RuntimeStorageKind};
use stravia_runtime_contract::{CancellationToken, Deadline};

use crate::AdminService;
use crate::oauth::runtime::{OAuthRefreshRuntime, provider_oauth_needs_refresh};
use crate::provider_allowance::{AllowanceSampleStore, ProviderAllowanceState, SAMPLE_INTERVAL};
use crate::routes::{RouteModule, sync_failure_cause};
use crate::updates::{UpdateChannel, UpdateCheckMode, UpdateService};

// 以共享维护起点为准，与每小时第 15 秒触发的模型批次错峰；新建 Provider 仍立即刷新。
const FIRST_ALLOWANCE_SAMPLE_DELAY: Duration = Duration::from_secs(5 * 60);
const BACKGROUND_UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(15 * 60);

pub(crate) fn insert_snapshot<V, T: Ord>(
    entries: &mut HashMap<String, V>,
    key: String,
    value: V,
    limit: usize,
    now: T,
    deadline: impl Fn(&V) -> T,
) {
    entries.retain(|_, value| deadline(value) > now);
    if entries.len() >= limit
        && !entries.contains_key(&key)
        && let Some(oldest) = entries
            .iter()
            .min_by_key(|(_, value)| deadline(value))
            .map(|(key, _)| key.clone())
    {
        entries.remove(&oldest);
    }
    entries.insert(key, value);
}

const MAX_COMPACTION_ENTRIES: usize = 2048;

#[derive(Default)]
pub(crate) struct RemoteCompactionCache(ArcSwap<HashMap<String, (Instant, bool)>>);

impl RemoteCompactionCache {
    pub(crate) fn get(&self, key: &str) -> Option<bool> {
        let &(expires_at, supported) = self.0.load().get(key)?;
        (Instant::now() < expires_at).then_some(supported)
    }

    pub(crate) fn put(&self, key: String, supported: bool) {
        self.0.rcu(|entries| {
            let now = Instant::now();
            let mut next = (**entries).clone();
            insert_snapshot(
                &mut next,
                key.clone(),
                (now + Duration::from_secs(300), supported),
                MAX_COMPACTION_ENTRIES,
                now,
                |entry| entry.0,
            );
            next
        });
    }
}

#[test]
fn remote_compaction_discards_expired_and_oldest_versions() {
    let cache = RemoteCompactionCache::default();
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut entries: HashMap<_, _> = (0..MAX_COMPACTION_ENTRIES - 1)
        .map(|i| (i.to_string(), (deadline, true)))
        .collect();
    entries.insert("expired".into(), (Instant::now(), false));
    cache.0.store(Arc::new(entries));
    assert_eq!(cache.get("expired"), None);
    cache.put("first".into(), false);
    assert!(!cache.0.load().contains_key("expired"));
    cache.put("second".into(), true);
    assert_eq!(cache.0.load().len(), MAX_COMPACTION_ENTRIES);
    assert_eq!(cache.get("first"), Some(false));
    assert_eq!(cache.get("second"), Some(true));
}

pub(crate) struct AdminRuntimeState {
    pub(crate) remote_compaction: RemoteCompactionCache,
    pub(crate) copies: Arc<parking_lot::Mutex<crate::provider_connection::CopyLedger>>,
    pub(crate) connect_prompts: crate::connect_prompts::PromptStore,
    pub(crate) provider_allowance_state: ProviderAllowanceState,
    pub(crate) allowance_samples: AllowanceSampleStore,
    pub(crate) update_service: Arc<UpdateService>,
    pub(crate) oauth_refresh: Arc<OAuthRefreshRuntime>,
}

pub struct AdminRuntime {
    state: OnceLock<AdminRuntimeState>,
    #[cfg(test)]
    force_memory_samples: bool,
}

impl Default for AdminRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl AdminRuntime {
    pub fn new() -> Self {
        Self {
            state: OnceLock::new(),
            #[cfg(test)]
            force_memory_samples: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_memory_samples() -> Self {
        Self {
            state: OnceLock::new(),
            force_memory_samples: true,
        }
    }

    pub fn shared() -> Arc<Self> {
        Arc::new(Self::new())
    }

    fn build_state_from_gateway(&self, gw: &Gateway) -> anyhow::Result<AdminRuntimeState> {
        #[cfg(test)]
        let force_memory = self.force_memory_samples;
        #[cfg(not(test))]
        let force_memory = false;
        let allowance_samples = if force_memory {
            AllowanceSampleStore::memory()
        } else {
            match gw.storage_kind {
                RuntimeStorageKind::Memory => AllowanceSampleStore::memory(),
                RuntimeStorageKind::Sqlite => AllowanceSampleStore::sqlite(
                    gw._sqlite_pool
                        .as_ref()
                        .expect("SQLite Gateway requires a SQLite pool")
                        .clone(),
                ),
                RuntimeStorageKind::Postgres => AllowanceSampleStore::postgres(
                    gw._postgres_pool
                        .as_ref()
                        .expect("PostgreSQL Gateway requires a PostgreSQL pool")
                        .clone(),
                ),
            }
        };
        let update_service = Arc::new(UpdateService::updater(Arc::clone(&gw.storage), &gw.config)?);
        Ok(AdminRuntimeState {
            copies: Default::default(),
            connect_prompts: Default::default(),
            remote_compaction: Default::default(),
            provider_allowance_state: ProviderAllowanceState::new(),
            allowance_samples,
            update_service,
            oauth_refresh: Arc::new(OAuthRefreshRuntime::default()),
        })
    }

    fn build_state_from_ctx(
        &self,
        ctx: &AdminInitContext<'_>,
    ) -> anyhow::Result<AdminRuntimeState> {
        #[cfg(test)]
        let force_memory = self.force_memory_samples;
        #[cfg(not(test))]
        let force_memory = false;
        let allowance_samples = if force_memory {
            AllowanceSampleStore::memory()
        } else {
            match ctx.storage_kind {
                RuntimeStorageKind::Memory => AllowanceSampleStore::memory(),
                RuntimeStorageKind::Sqlite => AllowanceSampleStore::sqlite(
                    ctx.sqlite_pool
                        .expect("SQLite Gateway requires a SQLite pool")
                        .clone(),
                ),
                RuntimeStorageKind::Postgres => AllowanceSampleStore::postgres(
                    ctx.postgres_pool
                        .expect("PostgreSQL Gateway requires a PostgreSQL pool")
                        .clone(),
                ),
            }
        };
        let update_service = Arc::new(UpdateService::updater(Arc::clone(ctx.storage), ctx.config)?);
        Ok(AdminRuntimeState {
            copies: Default::default(),
            connect_prompts: Default::default(),
            remote_compaction: Default::default(),
            provider_allowance_state: ProviderAllowanceState::new(),
            allowance_samples,
            update_service,
            oauth_refresh: Arc::new(OAuthRefreshRuntime::default()),
        })
    }

    pub(crate) fn state_for(&self, gw: &Gateway) -> &AdminRuntimeState {
        self.state.get_or_init(|| {
            self.build_state_from_gateway(gw)
                .expect("admin runtime initialization failed")
        })
    }

    pub(crate) fn ensure_installed(gw: &Gateway) {
        gw.install_admin_runtime_if_absent::<AdminRuntime>(|| {
            let rt = Arc::new(AdminRuntime::new());
            let _ = rt.state_for(gw);
            rt
        });
    }
}

pub(crate) fn runtime_state_from_gateway<R>(
    gw: &Gateway,
    f: impl FnOnce(&AdminRuntimeState) -> R,
) -> R {
    AdminRuntime::ensure_installed(gw);
    let seam = gw.admin_runtime();
    let rt = seam
        .as_any()
        .downcast_ref::<AdminRuntime>()
        .expect("AdminRuntime was just installed");
    f(rt.state_for(gw))
}

/// Extension trait attaching `AdminService` directly to [`Gateway`].
pub trait GatewayAdminExt {
    fn admin(&self) -> AdminService;
}

impl GatewayAdminExt for Gateway {
    fn admin(&self) -> AdminService {
        AdminRuntime::ensure_installed(self);
        AdminService::new(self.clone())
    }
}

/// Extension trait wiring [`AdminRuntime`] onto [`GatewayBuilder`].
pub trait GatewayBuilderAdminExt {
    fn with_admin(self) -> Self;
}

impl GatewayBuilderAdminExt for GatewayBuilder {
    fn with_admin(self) -> Self {
        self.admin_runtime(AdminRuntime::shared())
    }
}

/// Extension trait wiring [`AdminRuntime`] onto [`PreparedGateway`].
pub trait PreparedGatewayAdminExt {
    fn with_admin(self) -> Self;
}

impl PreparedGatewayAdminExt for PreparedGateway {
    fn with_admin(self) -> Self {
        self.admin_runtime(AdminRuntime::shared())
    }
}

#[async_trait]
impl AdminRuntimeSeam for AdminRuntime {
    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }

    async fn init_before_marketplace(&self, ctx: AdminInitContext<'_>) -> anyhow::Result<bool> {
        let state = if let Some(existing) = self.state.get() {
            existing
        } else {
            let built = self.build_state_from_ctx(&ctx)?;
            let _ = self.state.set(built);
            self.state.get().expect("AdminRuntime state just set")
        };
        state
            .allowance_samples
            .cleanup_at(chrono::Utc::now().timestamp_millis())
            .await?;
        let official_include_prerelease = match state.update_service.current_channel().await {
            Ok(channel) => channel == UpdateChannel::Beta,
            Err(error) => {
                tracing::warn!(
                    error = ?error,
                    "failed to load product update channel for official plugin source"
                );
                UpdateChannel::default_for_version(
                    &semver::Version::parse(env!("CARGO_PKG_VERSION"))
                        .expect("package version must be valid semver"),
                ) == UpdateChannel::Beta
            }
        };
        Ok(official_include_prerelease)
    }

    async fn upgrade_installed_provider_configurations(&self, gw: &Gateway) -> anyhow::Result<()> {
        AdminService::new(gw.clone())
            .upgrade_installed_provider_configurations()
            .await
            .map(|_| ())
    }

    async fn start_background_tasks(
        &self,
        gw: &Gateway,
        maintenance_started_at: tokio::time::Instant,
    ) -> anyhow::Result<()> {
        let state = self.state_for(gw);
        if gw.config.product_updates_enabled {
            let update_service = Arc::clone(&state.update_service);
            let cancellation = gw.lifecycle.cancellation.clone();
            gw.lifecycle.spawn(async move {
                let mut interval = tokio::time::interval(BACKGROUND_UPDATE_CHECK_INTERVAL);
                loop {
                    tokio::select! {
                        _ = cancellation.cancelled() => return,
                        _ = interval.tick() => {}
                    }
                    let check = tokio::select! {
                        _ = cancellation.cancelled() => return,
                        result = update_service.check(UpdateCheckMode::Automatic) => result,
                    };
                    if let Err(error) = check {
                        tracing::warn!(error = ?error, "background product update check failed");
                    }
                }
            });
        }

        {
            let gw_refresh = gw.background_clone();
            let cancellation = gw.lifecycle.cancellation.clone();
            gw.lifecycle.spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_secs(120));
                loop {
                    tokio::select! {
                        _ = cancellation.cancelled() => return,
                        _ = interval.tick() => {}
                    }
                    let refresh = {
                        let admin = gw_refresh.admin();
                        tokio::select! {
                            _ = cancellation.cancelled() => return,
                            result = admin.refresh_oauth_providers() => result,
                        }
                    };
                    if let Err(error) = refresh {
                        tracing::warn!("background oauth refresh skipped: {error}");
                    }
                    let cleanup = {
                        let admin = gw_refresh.admin();
                        tokio::select! {
                            _ = cancellation.cancelled() => return,
                            result = admin.cleanup_auth_sessions() => result,
                        }
                    };
                    if let Err(error) = cleanup {
                        tracing::warn!("auth session cleanup skipped: {error}");
                    }
                }
            });
        }

        if gw.config.allowance_background_refresh {
            let gw_sample = gw.background_clone();
            let samples = state.allowance_samples.clone();
            let cancellation = gw.lifecycle.cancellation.clone();
            gw.lifecycle.spawn(async move {
                run_provider_allowance_sampler(
                    cancellation,
                    maintenance_started_at + FIRST_ALLOWANCE_SAMPLE_DELAY,
                    SAMPLE_INTERVAL,
                    move || {
                        let admin = gw_sample.admin();
                        let samples = samples.clone();
                        async move {
                            let refresh = admin.sample_provider_allowances_due().await;
                            samples
                                .cleanup_at(chrono::Utc::now().timestamp_millis())
                                .await?;
                            refresh
                        }
                    },
                )
                .await;
            });
        }

        {
            // 在发布 Gateway 前冻结启动恢复集合，后台首次轮询不能纳入后来新增的暂停。
            let startup = suspended_allowance_providers(gw).await?;
            let gw_suspension = gw.background_clone();
            let allowance_state = state.provider_allowance_state.clone();
            gw.lifecycle.spawn(async move {
                run_allowance_suspension_lifecycle(gw_suspension, allowance_state, startup).await;
            });
        }

        Ok(())
    }

    async fn sync_provider_models(
        &self,
        gw: &Gateway,
        provider_id: &str,
        source: ModelChangeSource,
    ) -> anyhow::Result<ProviderModelSyncSummary> {
        RouteModule::new(gw).sync(provider_id, source).await
    }

    fn sync_failure_cause(&self, error: &anyhow::Error) -> String {
        sync_failure_cause(error)
    }

    fn should_refresh_provider_oauth(&self, provider_id: &str, oauth: &OAuthCredential) -> bool {
        let in_backoff = self.state.get().is_some_and(|s| {
            s.oauth_refresh
                .is_in_backoff(provider_id, &oauth.connection_id)
        });
        provider_oauth_needs_refresh(oauth) && !in_backoff
    }

    async fn refresh_provider_oauth_with_lease(
        &self,
        gw: &Gateway,
        provider_id: &str,
        pinned: &PreparedVendorExecution,
        cancellation: CancellationToken,
        deadline: Deadline,
        rejected: bool,
        linked_observer: Option<&RunObserver>,
    ) -> anyhow::Result<OAuthCredential> {
        AdminService::new(gw.clone())
            .refresh_provider_oauth_with_lease(
                provider_id,
                pinned,
                cancellation,
                deadline,
                rejected,
                linked_observer,
            )
            .await
    }

    async fn recover_provider_auth_with_lease(
        &self,
        gw: &Gateway,
        provider_id: &str,
        pinned: &PreparedVendorExecution,
        cancellation: CancellationToken,
        deadline: Deadline,
        linked_observer: Option<&RunObserver>,
    ) -> anyhow::Result<()> {
        AdminService::new(gw.clone())
            .recover_provider_auth_with_lease(
                provider_id,
                pinned,
                cancellation,
                deadline,
                linked_observer,
            )
            .await
    }

    async fn affected_vendor_auth_sessions(&self, gw: &Gateway, vendor_id: &str) -> usize {
        AdminService::new(gw.clone())
            .affected_vendor_auth_sessions(vendor_id)
            .await
    }

    async fn cancel_vendor_sessions(&self, gw: &Gateway, vendor_id: &str) {
        let _ = AdminService::new(gw.clone())
            .cancel_vendor_sessions(vendor_id)
            .await;
    }

    async fn project_public_catalog(
        &self,
        gw: &Gateway,
        routes: &mut [RouteConfig],
    ) -> anyhow::Result<stravia_core::admin_seam::RouteModelSpecs> {
        RouteModule::new(gw).project_public_catalog(routes).await
    }

    async fn client_routes(
        &self,
        gw: &Gateway,
        access: &ModelCatalogAccess,
        with_compaction: bool,
    ) -> anyhow::Result<Vec<RouteConfig>> {
        AdminService::new(gw.clone())
            .client_routes(access, with_compaction)
            .await
    }

    async fn list_models(&self, gw: &Gateway) -> anyhow::Result<Vec<RouteConfig>> {
        AdminService::new(gw.clone()).list_models().await
    }

    fn notify_allowance_changed(&self) {
        if let Some(state) = self.state.get() {
            state.provider_allowance_state.notify_changed();
        }
    }
}

struct SuspendedAllowanceProviders {
    ids: std::collections::HashSet<String>,
    refreshable: Vec<(String, Option<i64>)>,
}

async fn suspended_allowance_providers(
    gw: &Gateway,
) -> anyhow::Result<SuspendedAllowanceProviders> {
    let (ids, account_held) = tokio::try_join!(
        gw.storage.providers().allowance_suspended_provider_ids(),
        gw.storage.providers().account_held_provider_ids(),
    )?;
    let mut refreshable = Vec::with_capacity(ids.len());
    for id in &ids {
        if account_held.contains(id) {
            continue;
        }
        let Some(provider) = gw.storage.providers().get(id).await? else {
            continue;
        };
        if !provider.is_enabled || provider.credential_invalid() {
            continue;
        }
        let reset_at = gw
            .storage
            .providers()
            .allowance_suspension(id)
            .await?
            .and_then(|state| state.earliest_reset_at);
        refreshable.push((id.clone(), reset_at));
    }
    Ok(SuspendedAllowanceProviders { ids, refreshable })
}

async fn run_allowance_suspension_lifecycle(
    gw: Gateway,
    allowance_state: ProviderAllowanceState,
    startup: SuspendedAllowanceProviders,
) {
    let cancellation = gw.lifecycle.cancellation.clone();
    let admin = gw.admin();
    let mut fired = std::collections::HashMap::<String, i64>::new();
    for (id, reset_at) in startup.refreshable {
        if let Some(reset_at) = reset_at
            && reset_at <= chrono::Utc::now().timestamp_millis()
        {
            fired.insert(id.clone(), reset_at);
        }
        tokio::select! {
            _ = cancellation.cancelled() => return,
            result = admin.refresh_provider_allowance(&id) => {
                if let Err(error) = result { tracing::warn!(provider_id = %id, error = ?error, "startup allowance refresh failed"); }
            }
        }
    }
    loop {
        let suspended = match suspended_allowance_providers(&gw).await {
            Ok(suspended) => suspended,
            Err(error) => {
                tracing::warn!(error = ?error, "allowance suspension schedule load failed");
                tokio::select! {
                    _ = cancellation.cancelled() => return,
                    _ = allowance_state.changed() => {},
                    _ = tokio::time::sleep(SAMPLE_INTERVAL) => {},
                }
                continue;
            }
        };
        fired.retain(|id, _| suspended.ids.contains(id));
        let mut next = None::<(String, i64)>;
        for (id, reset_at) in suspended.refreshable {
            let Some(reset_at) = reset_at else { continue };
            if fired.get(&id) == Some(&reset_at) {
                continue;
            }
            if next.as_ref().is_none_or(|(_, time)| reset_at < *time) {
                next = Some((id, reset_at));
            }
        }
        let timer = async {
            if let Some((_, reset_at)) = &next {
                tokio::time::sleep(Duration::from_millis(
                    reset_at
                        .saturating_sub(chrono::Utc::now().timestamp_millis())
                        .max(0) as u64,
                ))
                .await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            _ = cancellation.cancelled() => return,
            _ = allowance_state.changed() => continue,
            _ = timer => {}
        }
        if let Some((id, reset_at)) = next {
            fired.insert(id.clone(), reset_at);
            tokio::select! {
                _ = cancellation.cancelled() => return,
                result = admin.refresh_provider_allowance(&id) => {
                    if let Err(error) = result { tracing::warn!(provider_id = %id, error = ?error, "reset-time allowance refresh failed"); }
                }
            }
        }
    }
}

pub(crate) async fn run_provider_allowance_sampler<F, Fut>(
    cancellation: CancellationToken,
    first_tick: tokio::time::Instant,
    period: Duration,
    mut sample: F,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    let mut interval = tokio::time::interval_at(first_tick, period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = cancellation.cancelled() => return,
            _ = interval.tick() => {}
        }
        let result = tokio::select! {
            _ = cancellation.cancelled() => return,
            result = sample() => result,
        };
        if let Err(error) = result {
            tracing::warn!(error = ?error, "provider allowance background sample failed");
        }
    }
}
