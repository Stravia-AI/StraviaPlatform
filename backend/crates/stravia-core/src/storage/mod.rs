pub mod cli_grants;
pub mod fingerprints;
pub mod maintenance;
#[cfg(any(test, feature = "test-support"))]
pub mod memory;
#[cfg(any(test, feature = "test-support"))]
mod memory_workers;
mod model_changes;
pub mod money;
mod persistence;
pub use persistence::PersistenceBackend;
pub(crate) use persistence::PersistenceRuntime;
#[cfg(test)]
pub(crate) mod legacy_usage_tests;
pub mod pg18;
#[cfg(test)]
mod prompt_admission_tests;
mod spend;
pub mod sql;
pub mod sqlite;
pub use fingerprints::FingerprintStore;
pub mod traits;
#[cfg(test)]
mod worker_tests;

pub use money::CUSTOM_CURRENCY_SETTING_KEY;
pub use traits::WorkerStorage;

// 老配置没有版本号，按第 0 版读取。版本与配置在同一 CAS 中替换，相同内容重存也推进版本。
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct VersionedSetting<T> {
    #[serde(default)]
    pub revision: u64,
    #[serde(flatten)]
    pub value: T,
}
impl<T: Default + serde::de::DeserializeOwned> VersionedSetting<T> {
    pub fn read(raw: Option<&str>) -> serde_json::Result<Self> {
        raw.map(serde_json::from_str)
            .transpose()
            .map(Option::unwrap_or_default)
    }
}

fn active_download_conflict(
    model: &str,
    id: String,
    status: String,
) -> crate::error::ResourceInUseError {
    crate::error::ResourceInUseError::new(
        "download job already active for model",
        vec![crate::error::ResourceBlocker {
            kind: "model_download_job".to_owned(),
            id,
            label: model.to_owned(),
            detail: Some(status),
        }],
    )
}

/// 文本路由不能使用未确认的模型，或改绑到不同空间的权重。
#[derive(Debug, thiserror::Error)]
#[error("Select a replica in the same model space, or create a new Route for a different space")]
pub struct RouteSpaceMismatch;

/// 所有目标必须匹配，包括禁用目标和未找到的库存项。仅首次绑定返回待插入的身份。
fn checked_text_space<'a>(
    purpose: crate::db::models::RoutePurpose,
    frozen: Option<&str>,
    targets: impl Iterator<
        Item = Option<(
            &'a str,
            &'a stravia_worker_contract::ModelCapabilityMetadata,
        )>,
    >,
) -> Result<Option<String>, RouteSpaceMismatch> {
    let mut first = None;
    for target in targets {
        let (engine, capabilities) = target.ok_or(RouteSpaceMismatch)?;
        let (actual, meta) =
            crate::db::models::worker_text_model(engine, capabilities).ok_or(RouteSpaceMismatch)?;
        if actual != purpose
            || frozen
                .or(first.as_deref())
                .is_some_and(|id| id != meta.space_id)
        {
            return Err(RouteSpaceMismatch);
        }
        if first.is_none() {
            first = Some(meta.space_id);
        }
    }
    let space = first.ok_or(RouteSpaceMismatch)?;
    Ok(frozen.is_none().then_some(space))
}

fn validate_admission(admission: &PromptAdmission) -> anyhow::Result<Option<i64>> {
    anyhow::ensure!(
        (admission.ordinal == 0
            && admission.user_prompt_id.is_none()
            && admission.user_prompt_created_at_ms.is_none())
            || (admission.ordinal > 0
                && admission.user_prompt_id.is_some()
                && admission.user_prompt_created_at_ms.is_some()),
        "admission prompt identity does not match ordinal"
    );
    anyhow::ensure!(
        admission.ordinal == 0
            || (admission.user_prompt_id.as_deref() == Some(admission.logical_turn_id.as_str())
                && admission.user_prompt_created_at_ms
                    == Some(admission.logical_turn_created_at_ms)),
        "logical turn does not match user prompt"
    );
    anyhow::ensure!(
        admission.context_window_id.is_some() == admission.context_window_index.is_some(),
        "incomplete context window position"
    );
    admission
        .context_window_index
        .map(i64::try_from)
        .transpose()
        .map_err(Into::into)
}

pub(crate) struct MergedApiKeyUpdate {
    pub(crate) token: String,
    pub(crate) name: String,
    pub(crate) project_id: String,
    pub(crate) rpm_limit: Option<i32>,
    pub(crate) spend_limit_nanos: Option<i64>,
    pub(crate) spend_change: Option<spend::SpendChange>,
    pub(crate) is_enabled: bool,
    pub(crate) transparent_injection_enabled: bool,
    pub(crate) history_recall_enabled: bool,
    pub(crate) expires_at: Option<String>,
}

pub(crate) struct MergedProjectUpdate {
    pub(crate) icon: crate::db::models::ProjectIcon,
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) is_enabled: bool,
    pub(crate) rpm_limit: Option<i32>,
    pub(crate) spend_limit_nanos: Option<i64>,
    pub(crate) spend_change: Option<spend::SpendChange>,
    pub(crate) allow_all_models: bool,
    pub(crate) model_ids: Option<Vec<String>>,
}

pub(crate) fn merge_project_update(
    current: crate::db::models::Project,
    input: crate::db::models::UpdateProject,
) -> anyhow::Result<MergedProjectUpdate> {
    let (spend_limit_nanos, spend_change) = spend::merge_limit(
        current.spend_limit_nanos,
        input.spend_limit,
        input.spend_reset_policy,
    )?;
    let (allow_all_models, model_ids) = resolve_update_model_scope(
        current.allow_all_models,
        input.allow_all_models,
        input.model_ids.as_deref(),
    )?;
    Ok(MergedProjectUpdate {
        icon: input.icon.unwrap_or(current.icon),
        name: input.name.unwrap_or(current.name),
        description: input.description.unwrap_or(current.description),
        is_enabled: input.is_enabled.unwrap_or(current.is_enabled),
        rpm_limit: input.rpm_limit.unwrap_or(current.rpm_limit),
        spend_limit_nanos,
        spend_change,
        allow_all_models,
        model_ids,
    })
}

pub fn resolve_create_model_scope(
    allow_all_models: Option<bool>,
    model_ids: &[String],
) -> anyhow::Result<(bool, Vec<String>)> {
    let normalized: Vec<String> = normalized_api_key_model_ids(model_ids)
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();
    match allow_all_models {
        Some(true) => {
            if !normalized.is_empty() {
                anyhow::bail!("allow_all_models cannot be combined with model_ids");
            }
            Ok((true, Vec::new()))
        }
        Some(false) => Ok((false, normalized)),
        None => {
            if normalized.is_empty() {
                Ok((true, Vec::new()))
            } else {
                Ok((false, normalized))
            }
        }
    }
}

pub fn resolve_update_model_scope(
    current_allow_all: bool,
    allow_all_models: Option<bool>,
    model_ids: Option<&[String]>,
) -> anyhow::Result<(bool, Option<Vec<String>>)> {
    let normalized = model_ids.map(|ids| {
        normalized_api_key_model_ids(ids)
            .into_iter()
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>()
    });
    match (allow_all_models, normalized) {
        (None, None) => Ok((current_allow_all, None)),
        (Some(true), None) => Ok((true, Some(Vec::new()))),
        (Some(true), Some(ids)) => {
            if !ids.is_empty() {
                anyhow::bail!("allow_all_models cannot be combined with model_ids");
            }
            Ok((true, Some(Vec::new())))
        }
        (Some(false), None) => Ok((false, None)),
        (Some(false), Some(ids)) => Ok((false, Some(ids))),
        (None, Some(ids)) => {
            if ids.is_empty() {
                Ok((current_allow_all, Some(Vec::new())))
            } else {
                Ok((false, Some(ids)))
            }
        }
    }
}

pub(crate) fn merge_api_key_update(
    current: crate::db::models::ApiKey,
    input: crate::db::models::UpdateApiKey,
) -> anyhow::Result<MergedApiKeyUpdate> {
    let (spend_limit_nanos, spend_change) = spend::merge_limit(
        current.spend_limit_nanos,
        input.spend_limit,
        input.spend_reset_policy,
    )?;
    // Compare against the locked row: an earlier admin read may predate a rebind.
    let same_project = input
        .project_id
        .as_deref()
        .is_none_or(|id| id.trim() == current.project_id);
    let history_recall_enabled = same_project
        && input
            .history_recall_enabled
            .unwrap_or(current.history_recall_enabled);
    Ok(MergedApiKeyUpdate {
        token: input.key.unwrap_or(current.token),
        name: input.name.unwrap_or(current.name),
        project_id: input.project_id.unwrap_or(current.project_id),
        rpm_limit: input.rpm_limit.unwrap_or(current.rpm_limit),
        spend_limit_nanos,
        spend_change,
        is_enabled: input.is_enabled.unwrap_or(current.is_enabled),
        transparent_injection_enabled: input
            .transparent_injection_enabled
            .unwrap_or(current.transparent_injection_enabled),
        history_recall_enabled,
        expires_at: input.expires_at.unwrap_or(current.expires_at),
    })
}

pub(crate) fn normalized_api_key_model_ids(model_ids: &[String]) -> Vec<&str> {
    let mut seen = std::collections::HashSet::new();
    let mut normalized = Vec::new();
    for id in model_ids {
        let trimmed = id.trim();
        if !trimmed.is_empty() && seen.insert(trimmed) {
            normalized.push(trimmed);
        }
    }
    normalized
}

/// 供运行实例发现已提交配置变化的存储键。
pub const CONFIG_EPOCH_KEY: &str = "config_epoch";

/// 普通配置写入后的刷新通知；原子操作应在自身事务中更新。
pub async fn bump_config_epoch(store: &dyn SettingsStore) -> anyhow::Result<()> {
    let _ = store.increment_u64(CONFIG_EPOCH_KEY).await?;
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
pub use memory::MemoryStorage;
pub use sqlite::SqliteStorage;

const ROUTE_SNAPSHOT_TTL: std::time::Duration = std::time::Duration::from_secs(1);

const ROUTE_SNAPSHOT_MAX_STALE: std::time::Duration = std::time::Duration::from_secs(15);
const ROUTE_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(200);
const ROUTE_QUERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

async fn bounded_route_refresh<T>(
    request: impl Future<Output = Result<T, sqlx::Error>>,
) -> Result<T, sqlx::Error> {
    tokio::time::timeout(ROUTE_QUERY_TIMEOUT, request)
        .await
        .map_err(|_| {
            sqlx::Error::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "route snapshot refresh timed out",
            ))
        })?
}

struct CachedRouteSnapshot {
    consecutive_failures: u32,
    retry_after: Option<std::time::Instant>,
    fetched_at: Option<std::time::Instant>,
    targets: Vec<crate::router::TargetSchedulingSnapshot>,
}

/// 路由 1 小时统计快照的单飞短 TTL 缓存：避免高并发下每个请求全表扫描并排序最近一小时的
/// `target_attempt_observations`，刷新失败时仍回退到最近一次确认快照并标记 `stale: true`。
#[derive(Clone)]
pub(crate) struct RouteSnapshotCache {
    state: std::sync::Arc<parking_lot::RwLock<CachedRouteSnapshot>>,
    refresh_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
    refreshed: std::sync::Arc<tokio::sync::Notify>,
}

impl CachedRouteSnapshot {
    fn fresh_or_backing_off(&self, now: std::time::Instant, ttl: std::time::Duration) -> bool {
        self.fetched_at
            .is_some_and(|at| now.saturating_duration_since(at) < ttl)
            || self.retry_after.is_some_and(|at| now < at)
    }

    fn usage(&self, now: std::time::Instant) -> RouteSchedulingUsage {
        // 正常单飞刷新期间，未超过最大年龄的快照仍可信。
        RouteSchedulingUsage {
            targets: self.targets.clone(),
            stale: self.retry_after.is_some()
                || self
                    .fetched_at
                    .is_none_or(|at| now.saturating_duration_since(at) > ROUTE_SNAPSHOT_MAX_STALE),
        }
    }
}

// 构造 Future 之前就持有守卫，任务未被轮询即取消也先写入退避，再释放单飞锁。
struct BackgroundRefresh {
    cache: RouteSnapshotCache,
    published: bool,
    _lock: tokio::sync::OwnedMutexGuard<()>,
}

impl BackgroundRefresh {
    fn finish(mut self, result: Result<Vec<crate::router::TargetSchedulingSnapshot>, sqlx::Error>) {
        self.cache.publish(result);
        self.published = true;
    }
}

impl Drop for BackgroundRefresh {
    fn drop(&mut self) {
        if !self.published {
            self.cache.record_failure(None);
        }
        self.cache.refreshed.notify_waiters();
    }
}

impl Default for RouteSnapshotCache {
    fn default() -> Self {
        Self {
            state: std::sync::Arc::new(parking_lot::RwLock::new(CachedRouteSnapshot {
                consecutive_failures: 0,
                retry_after: None,
                fetched_at: None,
                targets: Vec::new(),
            })),
            refresh_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            refreshed: Default::default(),
        }
    }
}

impl RouteSnapshotCache {
    pub(crate) async fn get_or_refresh<F, Fut>(&self, fetch: F) -> RouteSchedulingUsage
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Vec<crate::router::TargetSchedulingSnapshot>, sqlx::Error>>
            + Send
            + 'static,
    {
        self.get_or_refresh_with_ttl(ROUTE_SNAPSHOT_TTL, fetch)
            .await
    }

    async fn get_or_refresh_with_ttl<F, Fut>(
        &self,
        ttl: std::time::Duration,
        fetch: F,
    ) -> RouteSchedulingUsage
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Vec<crate::router::TargetSchedulingSnapshot>, sqlx::Error>>
            + Send
            + 'static,
    {
        {
            let guard = self.state.read();
            let now = std::time::Instant::now();
            if guard.fresh_or_backing_off(now, ttl) {
                return guard.usage(now);
            }
        }
        // 仅慢路径注册等待者，再重检两次读锁之间可能发布的快照。
        let refreshed = self.refreshed.notified();
        tokio::pin!(refreshed);
        refreshed.as_mut().enable();
        {
            let guard = self.state.read();
            let now = std::time::Instant::now();
            let usage = guard.usage(now);
            if guard.fresh_or_backing_off(now, ttl) {
                return usage;
            }
            let wait = guard.fetched_at.is_none() || (usage.stale && guard.retry_after.is_none());
            // 读锁下抢单飞令牌，避免在另一刷新刚发布后再次启动。
            if let Ok(refresh) = self.refresh_lock.clone().try_lock_owned() {
                drop(guard);
                let background = BackgroundRefresh {
                    cache: self.clone(),
                    published: false,
                    _lock: refresh,
                };
                let request = fetch();
                tokio::spawn(
                    async move { background.finish(bounded_route_refresh(request).await) },
                );
            }
            if !wait {
                return usage;
            }
        }
        // 冷启动和空闲超龄只限制调用方等待时长，不取消共用的后台查询。
        if tokio::time::timeout(ROUTE_WAIT_TIMEOUT, refreshed)
            .await
            .is_err()
        {
            tracing::debug!("route snapshot refresh wait timed out");
        }
        self.state.read().usage(std::time::Instant::now())
    }

    fn record_failure(&self, error: Option<sqlx::Error>) {
        let now = std::time::Instant::now();
        let mut guard = self.state.write();
        guard.retry_after = Some(now + ROUTE_SNAPSHOT_TTL);
        guard.consecutive_failures = guard.consecutive_failures.saturating_add(1);
        let failures = guard.consecutive_failures;
        let age_secs = guard
            .fetched_at
            .map(|at| now.saturating_duration_since(at).as_secs());
        drop(guard);
        match error {
            None => tracing::error!(
                failures,
                age_secs,
                "route snapshot refresh aborted before publication"
            ),
            Some(error) if failures >= 10 => {
                tracing::error!(%error, failures, age_secs, "repeated route snapshot refresh failures")
            }
            Some(error) => {
                tracing::warn!(%error, failures, age_secs, "failed to refresh confirmed route scheduling usage")
            }
        }
    }

    fn publish(&self, result: Result<Vec<crate::router::TargetSchedulingSnapshot>, sqlx::Error>) {
        match result {
            Ok(targets) => {
                let mut guard = self.state.write();
                guard.consecutive_failures = 0;
                guard.retry_after = None;
                guard.fetched_at = Some(std::time::Instant::now());
                guard.targets = targets;
            }
            Err(error) => self.record_failure(Some(error)),
        }
    }
}

pub use traits::{
    AdminIdentityRecord, AdminIdentityStore, AdminSessionRecord, ApiKeyAccessRecord, ApiKeySpend,
    ApiKeyStore, AudioTranscriptDerivativeStore, AuthAccessStore, DynStorage, MoneyStore,
    NewAdminIdentity, NewAdminSession, NewProviderCostPlan, PromptAdmission, PromptAdmissionStore,
    ProviderCostPlan, ProviderModelStore, ProviderStore, RouteSchedulingUsage, RouteStore,
    SettingsStore, Storage, StorageBootstrap, UsageStatsStore, WorkerStore,
};

#[cfg(test)]
async fn assert_project_readback_rollback(store: &dyn traits::ProjectStore) -> anyhow::Result<()> {
    use crate::db::models::{CreateProject, UpdateProject};
    let original = store.get_default().await?.expect("default project");
    let result = store
        .create(CreateProject {
            name: "reject-readback".into(),
            ..Default::default()
        })
        .await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "project missing after create"
    );
    assert_eq!(
        store.get_default().await?.unwrap().description,
        original.description
    );
    let saved = store
        .create(CreateProject {
            name: "unchanged".into(),
            ..Default::default()
        })
        .await?;
    let result = store
        .update(
            &saved.id,
            UpdateProject {
                name: Some("reject-readback".into()),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "project missing after update"
    );
    assert_eq!(store.get(&saved.id).await?.unwrap().name, saved.name);
    Ok(())
}

#[cfg(test)]
mod route_snapshot_cache_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn expired_snapshot_returns_before_single_background_refresh_finishes() {
        use futures::FutureExt;

        let cache = RouteSnapshotCache::default();
        cache.get_or_refresh(|| async { Ok(vec![]) }).await;
        let (release, wait) = tokio::sync::oneshot::channel::<()>();
        let expired = cache
            .get_or_refresh_with_ttl(std::time::Duration::ZERO, || async move {
                wait.await.unwrap();
                Ok(vec![crate::router::TargetSchedulingSnapshot::default()])
            })
            .now_or_never()
            .expect("expired snapshots do not block on I/O");
        assert!(!expired.stale && expired.targets.is_empty());
        let concurrent = cache
            .get_or_refresh_with_ttl(std::time::Duration::ZERO, || {
                std::future::ready(Err(sqlx::Error::PoolTimedOut))
            })
            .now_or_never()
            .expect("readers do not queue behind a refresh");
        assert!(!concurrent.stale && concurrent.targets.is_empty());
        release.send(()).unwrap();
        drop(cache.refresh_lock.lock().await);
        let updated = cache.get_or_refresh(|| async { unreachable!() }).await;
        assert!(!updated.stale);
        assert_eq!(updated.targets.len(), 1);
    }

    #[tokio::test]
    async fn refresh_broadcast_before_first_wait_poll_returns_immediately() {
        use futures::FutureExt;

        let cache = RouteSnapshotCache::default();
        let usage = cache
            .get_or_refresh(|| {
                // 在读锁释放之后、首次轮询等待 Future 之前同步模拟发布和广播。
                let targets = vec![crate::router::TargetSchedulingSnapshot::default()];
                cache.publish(Ok(targets.clone()));
                cache.refreshed.notify_waiters();
                std::future::ready(Ok(targets))
            })
            .now_or_never()
            .expect("an already published refresh must not wait for the timeout");
        drop(cache.refresh_lock.lock().await);
        assert!(!usage.stale);
        assert_eq!(usage.targets.len(), 1);
    }

    #[tokio::test]
    async fn idle_snapshot_burst_waits_for_one_refresh() {
        let cache = RouteSnapshotCache::default();
        cache.get_or_refresh(|| async { Ok(vec![]) }).await;
        cache.state.write().fetched_at =
            Some(std::time::Instant::now() - ROUTE_SNAPSHOT_MAX_STALE - ROUTE_SNAPSHOT_TTL);
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let burst = futures::future::join_all((0..128).map(|_| {
            let calls = calls.clone();
            cache.get_or_refresh(move || async move {
                calls.fetch_add(1, Ordering::SeqCst);
                tokio::task::yield_now().await;
                Ok(vec![crate::router::TargetSchedulingSnapshot::default()])
            })
        }))
        .await;
        assert!(burst.iter().all(|u| !u.stale && u.targets.len() == 1));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn slow_healthy_refresh_outlives_cold_and_idle_waiters() {
        use tokio::time::{Duration, Instant};
        let cache = RouteSnapshotCache::default();
        for expected in 1..=2 {
            if expected == 2 {
                cache.state.write().fetched_at =
                    Some(std::time::Instant::now() - ROUTE_SNAPSHOT_MAX_STALE - ROUTE_SNAPSHOT_TTL);
            }
            let start = Instant::now();
            let fallback = cache
                .get_or_refresh(|| async move {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    Ok(vec![
                        crate::router::TargetSchedulingSnapshot::default();
                        expected
                    ])
                })
                .await;
            assert_eq!(start.elapsed(), Duration::from_millis(200));
            assert!(fallback.stale);
            assert_eq!(fallback.targets.len(), expected - 1);
            let fresh = cache
                .get_or_refresh(|| async { unreachable!("already refreshing") })
                .await;
            assert!(!fresh.stale);
            assert_eq!(fresh.targets.len(), expected);
            assert_eq!(cache.state.read().consecutive_failures, 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn idle_refresh_timeout_keeps_snapshot_and_backs_off() {
        let cache = RouteSnapshotCache::default();
        cache
            .get_or_refresh(|| async {
                Ok(vec![crate::router::TargetSchedulingSnapshot::default()])
            })
            .await;
        cache.state.write().fetched_at =
            Some(std::time::Instant::now() - ROUTE_SNAPSHOT_MAX_STALE - ROUTE_SNAPSHOT_TTL);
        let fallback = cache.get_or_refresh(std::future::pending).await;
        assert!(fallback.stale && fallback.targets.len() == 1);
        drop(cache.refresh_lock.lock().await);
        assert_eq!(cache.state.read().consecutive_failures, 1);
        assert!(
            cache
                .get_or_refresh(|| async { unreachable!() })
                .await
                .stale
        );
    }

    #[tokio::test]
    async fn panic_backs_off_and_success_resets_failures() {
        let cache = RouteSnapshotCache::default();
        cache.get_or_refresh(|| async { Ok(vec![]) }).await;
        cache.state.write().fetched_at =
            Some(std::time::Instant::now() - ROUTE_SNAPSHOT_MAX_STALE - ROUTE_SNAPSHOT_TTL);
        let expired = cache
            .get_or_refresh(|| async { panic!("refresh failed") })
            .await;
        assert!(expired.stale);
        drop(cache.refresh_lock.lock().await);
        assert_eq!(cache.state.read().consecutive_failures, 1);
        assert!(
            cache
                .get_or_refresh(|| async { unreachable!() })
                .await
                .stale
        );
        for _ in 1..10 {
            cache.publish(Err(sqlx::Error::PoolTimedOut));
        }
        assert_eq!(cache.state.read().consecutive_failures, 10);
        cache.state.write().retry_after = Some(std::time::Instant::now());
        assert!(cache.get_or_refresh(|| async { Ok(vec![]) }).await.stale);
        drop(cache.refresh_lock.lock().await);
        assert_eq!(cache.state.read().consecutive_failures, 0);
        assert!(
            !cache
                .get_or_refresh(|| async { unreachable!() })
                .await
                .stale
        );
    }

    #[tokio::test]
    async fn cold_failure_backs_off_without_a_snapshot() {
        let cache = RouteSnapshotCache::default();
        let first = cache
            .get_or_refresh(|| async { Err(sqlx::Error::PoolTimedOut) })
            .await;
        assert!(first.stale && first.targets.is_empty());
        assert!(
            cache
                .get_or_refresh(|| async { unreachable!() })
                .await
                .stale
        );
    }

    #[tokio::test]
    async fn single_flight_reuses_fresh_snapshot_and_falls_back_stale_on_error() {
        let cache = RouteSnapshotCache::default();
        let fetches = std::sync::Arc::new(AtomicUsize::new(0));
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(4));

        let mut handles = Vec::new();
        for _ in 0..4 {
            let cache = cache.clone();
            let fetches = std::sync::Arc::clone(&fetches);
            let barrier = std::sync::Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                cache
                    .get_or_refresh_with_ttl(std::time::Duration::from_secs(60), || {
                        let fetches = std::sync::Arc::clone(&fetches);
                        async move {
                            fetches.fetch_add(1, Ordering::SeqCst);
                            tokio::task::yield_now().await;
                            Ok(vec![
                                crate::router::TargetSchedulingSnapshot::default(),
                                crate::router::TargetSchedulingSnapshot::default(),
                            ])
                        }
                    })
                    .await
            }));
        }
        for handle in handles {
            let usage = handle.await.unwrap();
            assert!(!usage.stale);
            assert_eq!(usage.targets.len(), 2);
        }
        assert_eq!(
            fetches.load(Ordering::SeqCst),
            1,
            "concurrent misses must coalesce into one single-flight refresh"
        );

        let fallback = cache
            .get_or_refresh_with_ttl(std::time::Duration::ZERO, || async {
                Err(sqlx::Error::PoolTimedOut)
            })
            .await;
        assert!(!fallback.stale);
        assert_eq!(fallback.targets.len(), 2);
        let _done = cache.refresh_lock.lock().await;
        assert!(cache.state.read().retry_after.is_some());
        assert!(
            cache
                .get_or_refresh(|| async { unreachable!() })
                .await
                .stale
        );
    }
}
