mod dominance;
mod recovery;
mod refresh_gate;

use crate::GatewayAdminExt;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::Instrument as _;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use futures::future::{BoxFuture, FutureExt, Shared};
use futures::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::AdminService;
use stravia_core::db::models::{OAuthCredential, Provider, ProviderCredentialVersion};
use stravia_core::plugin::{VendorCallContext, VendorRequest};
use stravia_core::runtime_cache::RuntimeCache;

use super::samples::{
    AllowanceSample, AllowanceSampleStore, SAMPLE_RETENTION_MILLIS, sample_key, scoped_items,
};
use super::{
    Allowance, AllowanceAmount, AllowanceCondition, AllowanceKind, ExhaustionForecast,
    ExhaustionForecastStatus, ModelAllowance, ProviderAllowanceBilling,
    ProviderAllowanceBillingKind, ProviderAllowanceBillingPeriod, ProviderAllowanceBillingPrice,
    ProviderAllowanceError, ProviderAllowanceErrorCategory, ProviderAllowanceLookup,
    ProviderAllowanceSnapshot, ProviderAllowanceStatus, ProviderAllowanceTarget,
    ProviderAllowanceVerification, ProviderAllowanceVerificationKind,
};

// 后台周期采样时跳过近 5 分钟内刚成功采样过的 Provider，避免与手动刷新或刚完成的事件刷新重复打上游。
const BACKGROUND_RESAMPLE_DEDUP_AGE: Duration = Duration::from_secs(5 * 60);
const SNAPSHOT_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const CACHE_DOMAIN: &str = "provider_allowance";
pub(crate) const SAMPLE_INTERVAL: Duration = Duration::from_secs(30 * 60);
const MIN_FORECAST_SPAN_MILLIS: i64 = 24 * 60 * 60 * 1000;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_PARALLEL_REFRESHES: usize = 4;
// 9999-12-31T00:00:00Z and later are upstream "never resets" placeholders.
const NO_RESET_SENTINEL_MILLIS: i64 = 253_402_214_400_000;

#[derive(Clone)]
pub(crate) struct AllowanceProbeOutcome {
    pub snapshot: ProviderAllowanceSnapshot,
    pub fresh_links: Option<stravia_vendor_sdk::AccountHoldSignal>,
}

type SharedFetch =
    Shared<BoxFuture<'static, Result<Option<AllowanceProbeOutcome>, Arc<anyhow::Error>>>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum AllowanceFetchPurpose {
    Sample,
    Refresh,
    ManualRefresh,
    GuardSave,
    AccountVerification,
    AccountLinks,
}

struct InflightAllowanceFetch {
    fetch: SharedFetch,
    identity: Arc<()>,
    // A guard save may join only before this read starts observing guard keys.
    accepts_guard_changes: bool,
}

#[derive(Clone)]
pub(crate) struct ProviderAllowanceState {
    inner: Arc<ProviderAllowanceStateInner>,
}

impl ProviderAllowanceState {
    pub(crate) fn new(runtime_cache: RuntimeCache) -> Self {
        Self {
            inner: Arc::new(ProviderAllowanceStateInner {
                changed: tokio::sync::Notify::new(),
                cache: runtime_cache,
                started_at: Instant::now(),
                gate: refresh_gate::RefreshGate::new(),
                inflight: Mutex::new(HashMap::new()),
                operations: Mutex::new(HashMap::new()),
                reset_baselines: recovery::ResetBaselines::default(),
                reset_requests: Mutex::new(HashMap::new()),
            }),
        }
    }

    async fn operation_lock(&self, provider_id: &str) -> Arc<Mutex<()>> {
        self.inner
            .operations
            .lock()
            .await
            .entry(provider_id.to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    async fn evict(&self, identity: &str) {
        self.inner.cache.remove(CACHE_DOMAIN, identity).await;
    }

    async fn cached(&self, identity: &str) -> Option<Arc<CacheEntry>> {
        let entry: Arc<CacheEntry> = self.inner.cache.get(CACHE_DOMAIN, identity).await?;
        if entry
            .last_good_expires_at_millis
            .is_some_and(|expires_at| self.elapsed_millis() >= expires_at)
        {
            return None;
        }
        Some(entry)
    }

    fn elapsed_millis(&self) -> u64 {
        u64::try_from(self.inner.started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn is_recently_sampled(&self, entry: &CacheEntry) -> bool {
        entry.successful_at_millis.is_some_and(|successful_at| {
            self.elapsed_millis()
                .checked_sub(successful_at)
                .is_some_and(|elapsed| elapsed < BACKGROUND_RESAMPLE_DEDUP_AGE.as_millis() as u64)
        })
    }

    async fn cache_snapshot(
        &self,
        identity: &str,
        snapshot: ProviderAllowanceSnapshot,
    ) -> ProviderAllowanceSnapshot {
        self.publish_snapshot(identity, snapshot, false).await
    }

    async fn publish_snapshot(
        &self,
        identity: &str,
        mut snapshot: ProviderAllowanceSnapshot,
        manual: bool,
    ) -> ProviderAllowanceSnapshot {
        let now = self.elapsed_millis();
        let successful_at_millis =
            (snapshot.status == ProviderAllowanceStatus::Fresh).then_some(now);
        let last_good_expires_at_millis = if successful_at_millis.is_some() {
            Some(now.saturating_add(SNAPSHOT_RETENTION.as_millis() as u64))
        } else if snapshot.status == ProviderAllowanceStatus::Stale {
            // Read the raw entry, not `cached`: a refresh may have held the
            // previous snapshot while its absolute retention deadline elapsed.
            // 同一账号续期不会改变键；身份变化后不得继承旧读数。
            let previous: Option<Arc<CacheEntry>> =
                self.inner.cache.get(CACHE_DOMAIN, identity).await;
            let expires_at = previous
                .as_ref()
                .and_then(|entry| entry.last_good_expires_at_millis);
            if !expires_at.is_some_and(|expires_at| self.elapsed_millis() < expires_at) {
                // A missing/evicted entry cannot establish a new last-good
                // lifetime from the stale snapshot's old values.
                self.inner.cache.remove(CACHE_DOMAIN, identity).await;
                snapshot.status = ProviderAllowanceStatus::Error;
                snapshot.plan_label = None;
                snapshot.account_label = None;
                snapshot.billing = None;
                snapshot.resets = None;
                snapshot.fetched_at = None;
                snapshot.allowances.clear();
                snapshot.models.clear();
                return snapshot;
            }
            expires_at
        } else {
            None
        };
        let ttl = last_good_expires_at_millis
            .map(|expires_at| {
                Duration::from_millis(expires_at.saturating_sub(self.elapsed_millis()))
            })
            .unwrap_or(SNAPSHOT_RETENTION);
        let entry = CacheEntry {
            snapshot: snapshot.clone(),
            manual_at_millis: manual.then_some(now),
            successful_at_millis,
            last_good_expires_at_millis,
        };
        let estimated_bytes = entry.estimated_bytes();
        self.inner
            .cache
            .put(
                CACHE_DOMAIN,
                identity,
                Arc::new(entry),
                estimated_bytes,
                ttl,
            )
            .await;
        snapshot
    }

    pub(crate) async fn changed(&self) {
        self.inner.changed.notified().await;
    }
    pub(crate) async fn forget_recovery(&self, provider_id: &str) {
        self.inner.reset_baselines.forget(provider_id).await;
    }

    pub(crate) fn notify_changed(&self) {
        self.inner.changed.notify_one();
    }
}

struct ProviderAllowanceStateInner {
    changed: tokio::sync::Notify,
    cache: RuntimeCache,
    started_at: Instant,
    gate: refresh_gate::RefreshGate,
    inflight: Mutex<HashMap<String, InflightAllowanceFetch>>,
    operations: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    reset_baselines: recovery::ResetBaselines,
    reset_requests: Mutex<HashMap<(String, String), ResetSubmission>>,
}

#[derive(Clone)]
struct ResetSubmission {
    identity: String,
    component: String,
    grant_id: String,
    result: Option<super::ProviderAllowanceResetResult>,
}

#[derive(Serialize, Deserialize)]
struct CacheEntry {
    snapshot: ProviderAllowanceSnapshot,
    // Process-local monotonic offset; RuntimeCache namespaces never cross restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    manual_at_millis: Option<u64>,
    successful_at_millis: Option<u64>,
    // Unlike freshness, failed refreshes retain this absolute last-good deadline.
    last_good_expires_at_millis: Option<u64>,
}

impl CacheEntry {
    fn manual_refresh_is_recent(&self, now: u64) -> bool {
        self.manual_at_millis
            .and_then(|at| now.checked_sub(at))
            .is_some_and(|age| age < 1000)
    }

    fn estimated_bytes(&self) -> usize {
        fn allowance_bytes(item: &Allowance) -> usize {
            std::mem::size_of::<Allowance>()
                + item.key.len()
                + item.label.len()
                + item.blocked_by.as_ref().map_or(0, String::len)
                + [&item.used, &item.remaining, &item.limit]
                    .into_iter()
                    .flatten()
                    .map(|amount| {
                        amount.unit.len() + amount.currency.as_ref().map_or(0, String::len)
                    })
                    .sum::<usize>()
        }
        let snapshot = &self.snapshot;
        std::mem::size_of::<Self>()
            + snapshot.provider_id.len()
            + snapshot.provider_name.len()
            + snapshot.catalog_provider_id.len()
            + snapshot.channel.len()
            + snapshot.plan_label.as_ref().map_or(0, String::len)
            + snapshot.account_label.as_ref().map_or(0, String::len)
            + snapshot.billing.as_ref().map_or(0, |billing| {
                billing
                    .price
                    .as_ref()
                    .map_or(0, |price| price.amount.len() + price.currency.len())
            })
            + snapshot.resets.as_ref().map_or(0, |resets| {
                resets
                    .grants
                    .iter()
                    .map(|grant| {
                        std::mem::size_of::<super::ProviderAllowanceResetGrant>()
                            + grant.id.len()
                            + grant.label.as_ref().map_or(0, String::len)
                    })
                    .sum::<usize>()
            })
            + snapshot.fetched_at.as_ref().map_or(0, String::len)
            + snapshot.error.as_ref().map_or(0, |error| {
                error.message.len()
                    + error.verification.as_ref().map_or(0, |verification| {
                        verification.url.as_ref().map_or(0, String::len)
                            + verification.learn_more_url.as_ref().map_or(0, String::len)
                    })
            })
            + snapshot
                .allowances
                .iter()
                .map(allowance_bytes)
                .sum::<usize>()
            + snapshot
                .models
                .iter()
                .map(|model| {
                    std::mem::size_of::<ModelAllowance>()
                        + model.model.len()
                        + model.allowances.iter().map(allowance_bytes).sum::<usize>()
                })
                .sum::<usize>()
    }
}

impl AdminService {
    /// Redeem exactly one explicitly selected grant. Reads and redemption use
    /// the same pinned component and credential generation, without auth replay.
    pub async fn reset_provider_allowance(
        &self,
        provider_id: &str,
        request: super::ProviderAllowanceResetRequest,
    ) -> anyhow::Result<super::ProviderAllowanceResetResult> {
        anyhow::ensure!(
            !request.grant_id.trim().is_empty() && request.grant_id.trim() == request.grant_id,
            "invalid reset grant id"
        );
        uuid::Uuid::parse_str(&request.request_id)
            .map_err(|_| anyhow::anyhow!("invalid reset request id"))?;
        let state = &self.provider_allowance_state();
        let operation_lock = state.operation_lock(provider_id).await;
        let _operation_guard = operation_lock.lock().await;
        if request.retry
            && !state
                .inner
                .reset_requests
                .lock()
                .await
                .contains_key(&(provider_id.to_owned(), request.request_id.clone()))
        {
            return Err(super::ProviderAllowanceResetError::UnknownRequest.into());
        }
        let provider = self
            .gw
            .storage
            .providers()
            .get(provider_id)
            .await?
            .ok_or_else(|| {
                anyhow::Error::new(crate::AdminErrorKind::NotFound.plain("provider not found"))
            })?;
        anyhow::ensure!(
            provider.is_enabled
                && !provider.credential_invalid()
                && eligible_allowance_provider(self, &provider),
            "provider allowance is unavailable"
        );
        let fingerprint = provider_configuration_digest(self, &provider)?.finalize();
        let context = VendorCallContext::new(
            stravia_runtime_contract::CancellationToken::new(),
            stravia_runtime_contract::Deadline::fixed(Instant::now() + REQUEST_TIMEOUT),
        );
        let prepared = self
            .gw
            .prepare_vendor_execution(
                provider_id,
                None,
                stravia_vendor_sdk::Operation::Allowance,
                &context,
            )
            .await?;
        let key = (provider_id.to_owned(), request.request_id.clone());
        let submission = state.inner.reset_requests.lock().await.get(&key).cloned();
        if let Some(submission) = submission
            && let Some(result) = &submission.result
        {
            let latest = self
                .gw
                .storage
                .providers()
                .get(provider_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("provider changed during reset"))?;
            let identity = successful_execution_identity(
                self,
                &latest,
                fingerprint.as_slice(),
                prepared.credential_version(),
                prepared.oauth_connection_id(),
            )
            .await?;
            anyhow::ensure!(
                identity
                    .as_ref()
                    .is_some_and(|(cache, _)| cache == &submission.identity)
                    && submission.component == prepared.pinned_component().identity()
                    && submission.grant_id == request.grant_id,
                "reset request identity changed"
            );
            tracing::info!(%provider_id, outcome = ?result.outcome, replay = true, "provider allowance reset");
            return Ok(result.clone());
        }
        let reset_generation = state.inner.reset_baselines.begin(provider_id).await;
        let read = self
            .gw
            .execute_prepared_vendor_once(
                prepared.clone(),
                VendorRequest::Allowance(stravia_vendor_sdk::AllowanceRequest::default()),
                &context,
            )
            .await?;
        let version = read
            .credential_version
            .ok_or_else(|| anyhow::anyhow!("allowance credential version missing"))?;
        let _publication_guard = read.publication.write_fence().await?;
        let latest = self
            .gw
            .storage
            .providers()
            .get(provider_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("provider changed during allowance read"))?;
        anyhow::ensure!(
            latest.is_enabled
                && !latest.credential_invalid()
                && eligible_allowance_provider(self, &latest),
            "provider changed during allowance read"
        );
        let (identity, sample_identity) = successful_execution_identity(
            self,
            &latest,
            fingerprint.as_slice(),
            version,
            read.oauth_connection_id.as_deref(),
        )
        .await?
        .ok_or_else(|| anyhow::anyhow!("provider identity changed during allowance read"))?;
        let response = match read.output {
            stravia_vendor_sdk::OperationOutput::Allowance(response) => response,
            _ => anyhow::bail!("vendor returned a non-allowance result"),
        };
        // Apply the same response validation as an ordinary fresh snapshot.
        let snapshot = map_allowance_response(&latest, None, response.clone())?;
        anyhow::ensure!(
            snapshot.status == ProviderAllowanceStatus::Fresh,
            "provider allowance is unavailable for reset"
        );
        let resets = response
            .resets
            .ok_or_else(|| anyhow::anyhow!("provider does not support allowance resets"))?;
        let key = (provider_id.to_owned(), request.request_id.clone());
        let component = prepared.pinned_component().identity().to_owned();
        let submissions = state.inner.reset_requests.lock().await;
        let retry = if let Some(submission) = submissions.get(&key) {
            anyhow::ensure!(
                submission.identity == identity
                    && submission.component == component
                    && submission.grant_id == request.grant_id,
                "reset request identity changed"
            );
            if let Some(result) = &submission.result {
                return Ok(result.clone());
            }
            true
        } else {
            if request.retry {
                return Err(super::ProviderAllowanceResetError::UnknownRequest.into());
            }
            anyhow::ensure!(
                !submissions
                    .iter()
                    .any(|((provider, _), submission)| provider == provider_id
                        && submission.identity == identity
                        && submission.component == component
                        && submission.result.is_none()),
                "another reset request has an unknown outcome"
            );
            false
        };
        drop(submissions);
        if !retry {
            let grant = resets
                .grants
                .iter()
                .find(|grant| grant.id == request.grant_id)
                .ok_or_else(|| anyhow::anyhow!("reset grant is unavailable"))?;
            anyhow::ensure!(
                resets.remaining > 0
                    && grant.remaining > 0
                    && grant.usable
                    && grant
                        .expires_at_unix_ms
                        .is_none_or(|expires| expires > chrono::Utc::now().timestamp_millis()),
                "reset grant is unavailable"
            );
            // 只保留首次提交前的读数。未决请求重试时，预读可能已经是恢复后的值。
            // 采样不可用时保留进程内证据，不能把未提交误报为上游结果未知。
            state
                .inner
                .reset_baselines
                .preflight(
                    &reset_generation,
                    &self.allowance_samples(),
                    &sample_identity,
                    &snapshot,
                )
                .await;
        }
        // 缓存失效也可能等待 I/O；先移除旧展示读数，避免身份复核与提交之间再次等待。
        state.inner.cache.remove(CACHE_DOMAIN, &identity).await;
        state.notify_changed();
        // 同 Provider 由 operation_lock 串行化；全局请求表只在登记时短暂持锁。
        // 最后一次存储读取在同一快照中复核启用状态、凭据状态及两种代际。
        let current = self
            .gw
            .storage
            .providers()
            .allowance_credentials_current(
                provider_id,
                version,
                read.oauth_connection_id.as_deref(),
            )
            .await;
        if !matches!(current, Ok(true)) || read.publication.ensure_current().is_err() {
            tracing::warn!(%provider_id, retry, outcome = "not_submitted", "provider allowance reset");
            if retry {
                return Err(super::ProviderAllowanceResetError::UnknownRequest.into());
            }
            return Ok(super::ProviderAllowanceResetResult {
                outcome: super::ProviderAllowanceResetOutcome::Unavailable,
            });
        }
        drop(_publication_guard);
        state
            .inner
            .reset_requests
            .lock()
            .await
            .entry(key.clone())
            .or_insert_with(|| ResetSubmission {
                identity: identity.clone(),
                component,
                grant_id: request.grant_id.clone(),
                result: None,
            });
        let result = self
            .gw
            .execute_prepared_vendor_once(
                prepared,
                VendorRequest::Allowance(stravia_vendor_sdk::AllowanceRequest {
                    model: None,
                    reset: Some(stravia_vendor_sdk::AllowanceResetRequest {
                        grant_id: request.grant_id,
                        request_id: request.request_id.clone(),
                    }),
                }),
                &context,
            )
            .await;
        state.inner.cache.remove(CACHE_DOMAIN, &identity).await;
        state.notify_changed();
        let result = result.and_then(|execution| {
            let stravia_vendor_sdk::OperationOutput::Allowance(response) = execution.output else {
                anyhow::bail!("vendor returned a non-allowance result");
            };
            response.reset_result.filter(|result| result.request_id == request.request_id)
                .ok_or_else(|| anyhow::anyhow!("vendor did not acknowledge the reset request"))
        }).inspect_err(|_| {
            tracing::warn!(%provider_id, outcome = "unknown", retry, "provider allowance reset");
        }).map_err(|_| super::ProviderAllowanceResetError::UnknownRequest)?;
        use super::ProviderAllowanceResetOutcome as D;
        use stravia_vendor_sdk::AllowanceResetOutcome as S;
        let outcome = match result.outcome {
            S::Reset => D::Reset,
            S::AlreadyUsed => D::AlreadyUsed,
            S::NotLimited => D::NotLimited,
            S::Cooldown => D::Cooldown,
            S::Ineligible => D::Ineligible,
            S::Unavailable => D::Unavailable,
        };
        tracing::info!(%provider_id, ?outcome, retry, "provider allowance reset");
        let result = super::ProviderAllowanceResetResult { outcome };
        if let Some(submission) = state.inner.reset_requests.lock().await.get_mut(&key) {
            submission.result = Some(result.clone());
        }
        Ok(result)
    }

    pub async fn get_provider_allowance_suspension(
        &self,
        provider_id: &str,
    ) -> anyhow::Result<Option<stravia_core::db::models::AllowanceSuspension>> {
        Ok(self
            .gw
            .storage
            .providers()
            .allowance_suspension(provider_id)
            .await?
            .and_then(|state| state.suspension()))
    }

    pub async fn list_provider_allowance_suspensions(
        &self,
        provider_ids: &[String],
    ) -> anyhow::Result<
        std::collections::HashMap<String, stravia_core::db::models::AllowanceSuspension>,
    > {
        Ok(self
            .gw
            .storage
            .providers()
            .list_allowance_suspensions(provider_ids)
            .await?
            .into_iter()
            .filter_map(|(id, state)| state.suspension().map(|s| (id, s)))
            .collect())
    }

    /// Commits guard keys locally and registers a coalesced forced background
    /// read before returning; never waits for upstream allowance evidence.
    pub async fn replace_provider_allowance_guards(
        &self,
        provider_id: &str,
        mut keys: Vec<String>,
    ) -> anyhow::Result<Option<super::ProviderAllowanceGuardUpdate>> {
        let Some(provider) = self.gw.storage.providers().get(provider_id).await? else {
            return Ok(None);
        };
        if !eligible_allowance_provider(self, &provider) {
            return Err(super::ProviderAllowanceGuardError::Unsupported.into());
        }
        if keys.iter().any(|key| key.is_empty() || key.trim() != key) {
            return Err(super::ProviderAllowanceGuardError::InvalidKey.into());
        }
        keys.sort();
        keys.dedup();
        let identity = provider_identity(self, &provider).await?;
        let previous = self
            .provider_allowance_state()
            .inner
            .cache
            .get::<CacheEntry>(CACHE_DOMAIN, &identity)
            .await
            .map(|entry| entry.snapshot.clone());
        if previous.as_ref().is_some_and(|snapshot| {
            keys.iter().any(|key| {
                !snapshot.allowances.iter().any(|item| &item.key == key)
                    && snapshot
                        .models
                        .iter()
                        .any(|model| model.allowances.iter().any(|item| &item.key == key))
            })
        }) {
            return Err(super::ProviderAllowanceGuardError::ModelLevelKey.into());
        }
        let was_suspended = self
            .get_provider_allowance_suspension(provider_id)
            .await?
            .is_some();
        self.gw
            .storage
            .providers()
            .replace_guarded_allowance_keys(provider_id, &keys)
            .await?;
        self.gw
            .notify_allowance_suspension_changed(provider_id, None);
        self.provider_allowance_state().notify_changed();
        if was_suspended
            && self
                .get_provider_allowance_suspension(provider_id)
                .await
                .map_err(|error| error.context(crate::OperationCommitted))?
                .is_none()
        {
            tracing::info!(
                provider_id,
                suspended = false,
                "provider allowance suspension changed"
            );
            let op = self.gw.start_platform_op(
                "provider_allowance",
                Some(provider_id.to_owned()),
                Some(provider.name.clone()),
            );
            let mut details = std::collections::BTreeMap::new();
            details.insert("guarded_keys".into(), keys.join(","));
            details.insert("suspended".into(), "false".into());
            op.record_step("allowance_guard_updated", "suspension_cleared", details);
            op.finish_ok().await;
        }
        let state = &self.provider_allowance_state();
        let previous = state.cached(&identity).await;
        let mut snapshot = previous.as_ref().map(|entry| entry.snapshot.clone());
        let refreshing = provider.is_enabled && !provider.credential_invalid();
        if refreshing {
            let fetch = register_allowance_fetch(
                self,
                &provider,
                identity,
                AllowanceFetchPurpose::GuardSave,
            )
            .await;
            spawn_registered_allowance_fetch(self, &provider.id, fetch);
        } else if provider.credential_invalid() {
            snapshot = Some(invalid_credential_snapshot(self, &provider, &identity).await);
        }
        if let Some(snapshot) = snapshot.as_mut() {
            super::suspension::decorate(self, snapshot)
                .await
                .map_err(|error| error.context(crate::OperationCommitted))?;
        }
        let target = allowance_target(self, &provider, snapshot, refreshing)
            .await
            .map_err(|error| error.context(crate::OperationCommitted))?;
        Ok(Some(super::ProviderAllowanceGuardUpdate { keys, target }))
    }
    pub async fn list_provider_allowances(&self) -> anyhow::Result<Vec<ProviderAllowanceSnapshot>> {
        list_provider_allowances(self).await
    }

    /// 供后台定时采样器使用：对尚未缓存或上次成功采样超过 5 分钟的有效 Provider 并发拉取额度。
    pub async fn sample_provider_allowances_due(&self) -> anyhow::Result<()> {
        let _ = list_provider_allowances(self).await?;
        Ok(())
    }

    /// 非阻塞纯读列表：返回每个支持额度的已启用 Provider 的缓存快照及当前是否有后台刷新在进行，
    /// 绝不因列表读取主动发起上游请求。
    pub async fn list_provider_allowance_targets(
        &self,
    ) -> anyhow::Result<Vec<ProviderAllowanceTarget>> {
        Ok(self
            .allowance_listing()
            .await?
            .into_iter()
            .map(|row| row.target)
            .collect())
    }

    async fn allowance_listing(&self) -> anyhow::Result<Vec<AllowanceListing>> {
        let providers = eligible_allowance_providers(self).await?;
        let ids = providers.iter().map(|p| p.id.clone()).collect::<Vec<_>>();
        let oauth_ids = providers
            .iter()
            .filter(|p| p.auth_mode.trim() == "oauth")
            .map(|p| p.id.clone())
            .collect::<Vec<_>>();
        let store = self.gw.storage.providers();
        let credentials = self
            .gw
            .storage
            .oauth_credentials()
            .list_for_providers(&oauth_ids)
            .await?;
        let guards = store.list_guarded_allowance_keys(&ids).await?;
        let mut suspensions = self.list_provider_allowance_suspensions(&ids).await?;
        let mut holds = self.list_provider_account_holds(&ids).await?;
        let state = self.provider_allowance_state();
        let mut targets = Vec::with_capacity(providers.len());
        for provider in providers {
            let identity = provider_identity_with_oauth(
                provider_configuration_digest(self, &provider)?,
                credentials.get(&provider.id),
            );
            let suspension = suspensions.remove(&provider.id);
            let account_hold = holds.remove(&provider.id);
            let inflight_key = format!("{}:{identity}", provider.id);
            let pending = !provider.credential_invalid()
                && state
                    .inner
                    .inflight
                    .lock()
                    .await
                    .contains_key(&inflight_key);
            let cached = state.cached(&identity).await;
            let recently_sampled = cached
                .as_ref()
                .is_some_and(|entry| state.is_recently_sampled(entry));
            let mut snapshot = if provider.credential_invalid() {
                Some(cache_invalid_snapshot(self, &provider, &identity).await)
            } else {
                cached.map(|entry| entry.snapshot.clone())
            };
            if snapshot.is_none()
                && !pending
                && let Some(hold) = account_hold.as_ref()
            {
                snapshot = Some(held_snapshot(&provider, None, hold));
            }
            if let Some(snapshot) = snapshot.as_mut() {
                super::suspension::apply_guards(
                    snapshot,
                    guards
                        .get(&provider.id)
                        .map(Vec::as_slice)
                        .unwrap_or_default(),
                );
                snapshot.suspension = suspension.clone();
                snapshot.account_hold = account_hold.clone();
            }
            let target = make_target(&provider, snapshot, pending, suspension, account_hold);
            targets.push(AllowanceListing {
                provider,
                target,
                recently_sampled,
            });
        }
        Ok(targets)
    }

    /// 纯读查询单个 Provider 额度：
    /// - 若已有进行中的刷新（如启动检测、后台采样、护栏保存或手动刷新），复用并等待该次结果；
    /// - 否则若缓存中有快照（7 天保留期内），直接返回并附带最新护栏/暂停状态；
    /// - 若无缓存且无进行中刷新，返回 `Uncached`，绝不主动发起新的上游请求。
    pub async fn lookup_provider_allowance(
        &self,
        provider_id: &str,
    ) -> anyhow::Result<ProviderAllowanceLookup> {
        let Some(provider) = self.gw.storage.providers().get(provider_id).await? else {
            return Ok(ProviderAllowanceLookup::Unavailable);
        };
        if !eligible_allowance_provider(self, &provider) {
            return Ok(ProviderAllowanceLookup::Unavailable);
        }
        let identity = provider_identity(self, &provider).await?;
        if !provider.is_enabled {
            let mut snapshot = self
                .provider_allowance_state()
                .cached(&identity)
                .await
                .map(|entry| {
                    let mut snapshot = entry.snapshot.clone();
                    snapshot.status = ProviderAllowanceStatus::Stale;
                    snapshot
                })
                .unwrap_or_else(|| {
                    error_snapshot(
                        &provider,
                        ProviderAllowanceError {
                            category: ProviderAllowanceErrorCategory::UpstreamUnavailable,
                            message: "Provider disabled; allowance fetching is paused.".into(),
                            verification: None,
                        },
                    )
                });
            super::suspension::decorate(self, &mut snapshot).await?;
            return Ok(ProviderAllowanceLookup::Snapshot(Box::new(snapshot)));
        }
        if provider.credential_invalid() {
            return Ok(ProviderAllowanceLookup::Snapshot(Box::new(
                invalid_credential_snapshot(self, &provider, &identity).await,
            )));
        }
        let state = &self.provider_allowance_state();
        let inflight_key = format!("{}:{identity}", provider.id);
        let pending = state
            .inner
            .inflight
            .lock()
            .await
            .get(&inflight_key)
            .map(|entry| entry.fetch.clone());
        if let Some(shared_fetch) = pending {
            let result = shared_fetch.await.map_err(|error| {
                anyhow::anyhow!("provider allowance revalidation failed: {error:#}")
            })?;
            if let Some(current) = self.gw.storage.providers().get(&provider.id).await?
                && eligible_allowance_provider(self, &current)
                && current.credential_invalid()
            {
                let identity = provider_identity(self, &current).await?;
                return Ok(ProviderAllowanceLookup::Snapshot(Box::new(
                    invalid_credential_snapshot(self, &current, &identity).await,
                )));
            }
            return match result {
                Some(mut outcome) => {
                    super::suspension::decorate(self, &mut outcome.snapshot).await?;
                    Ok(ProviderAllowanceLookup::Snapshot(Box::new(
                        outcome.snapshot,
                    )))
                }
                None => Ok(ProviderAllowanceLookup::Unavailable),
            };
        }
        let Some(entry) = state.cached(&identity).await else {
            if let Some(hold) = self.get_provider_account_hold(&provider.id).await? {
                return Ok(ProviderAllowanceLookup::Snapshot(Box::new(
                    account_held_snapshot(self, &provider, &identity, hold).await,
                )));
            }
            return Ok(ProviderAllowanceLookup::Uncached);
        };
        let mut snapshot = entry.snapshot.clone();
        super::suspension::decorate(self, &mut snapshot).await?;
        Ok(ProviderAllowanceLookup::Snapshot(Box::new(snapshot)))
    }

    pub(crate) fn supports_provider_allowance(&self, provider: &Provider) -> bool {
        eligible_allowance_provider(self, provider)
    }

    pub(crate) async fn clear_cached_provider_allowance(&self, provider_id: &str) {
        let Ok(Some(provider)) = self.gw.storage.providers().get(provider_id).await else {
            return;
        };
        let Ok(identity) = provider_identity(self, &provider).await else {
            return;
        };
        self.provider_allowance_state().evict(&identity).await;
    }

    /// 便捷封装：等待进行中的刷新或返回缓存快照；不支持额度或尚未缓存时返回 `Ok(None)`。
    pub async fn get_provider_allowance(
        &self,
        provider_id: &str,
    ) -> anyhow::Result<Option<ProviderAllowanceSnapshot>> {
        match self.lookup_provider_allowance(provider_id).await? {
            ProviderAllowanceLookup::Snapshot(snapshot) => Ok(Some(*snapshot)),
            ProviderAllowanceLookup::Unavailable | ProviderAllowanceLookup::Uncached => Ok(None),
        }
    }

    pub async fn refresh_provider_allowance(
        &self,
        provider_id: &str,
    ) -> anyhow::Result<Option<ProviderAllowanceSnapshot>> {
        fetch_provider_allowance(self, provider_id, AllowanceFetchPurpose::Refresh).await
    }

    /// 仅用户点击复用刚完成的手动读数。定时恢复、绑定变更和守护提交仍要求新证据。
    pub async fn manually_refresh_provider_allowance(
        &self,
        provider_id: &str,
    ) -> anyhow::Result<Option<ProviderAllowanceSnapshot>> {
        fetch_provider_allowance(self, provider_id, AllowanceFetchPurpose::ManualRefresh).await
    }

    /// A link lookup never joins a previous fetch, publishes a snapshot, or resumes routing.
    pub(crate) async fn probe_provider_allowance(
        &self,
        provider_id: &str,
        links_only: bool,
    ) -> anyhow::Result<Option<AllowanceProbeOutcome>> {
        let purpose = if links_only {
            AllowanceFetchPurpose::AccountLinks
        } else {
            AllowanceFetchPurpose::AccountVerification
        };
        fetch_provider_allowance_outcome(self, provider_id, purpose).await
    }

    /// 在开启 `allowance_background_refresh` 时，为单个支持额度的已启用 Provider 异步触发一次后台采样。
    pub(crate) async fn trigger_provider_allowance_refresh_background(&self, provider_id: &str) {
        if !self.gw.config.allowance_background_refresh {
            return;
        }
        let Ok(Some(provider)) = self.gw.storage.providers().get(provider_id).await else {
            return;
        };
        if !provider.is_enabled
            || provider.credential_invalid()
            || !eligible_allowance_provider(self, &provider)
            || self
                .get_provider_account_hold(&provider.id)
                .await
                .ok()
                .flatten()
                .is_some()
        {
            return;
        }
        let Ok(identity) = provider_identity(self, &provider).await else {
            return;
        };
        let state = &self.provider_allowance_state();
        let inflight_key = format!("{}:{identity}", provider.id);
        if state
            .inner
            .inflight
            .lock()
            .await
            .contains_key(&inflight_key)
        {
            return;
        }
        let fetch =
            register_allowance_fetch(self, &provider, identity, AllowanceFetchPurpose::Sample)
                .await;
        spawn_registered_allowance_fetch(self, &provider.id, fetch);
    }

    /// 插件安装或升级后，为该 Vendor 下支持额度的已启用 Provider 异步触发后台采样。
    pub(crate) async fn trigger_vendor_allowance_refreshes_background(&self, vendor_id: &str) {
        if !self.gw.config.allowance_background_refresh {
            return;
        }
        let Ok(providers) = eligible_allowance_providers(self).await else {
            return;
        };
        for provider in providers {
            if provider.vendor.as_deref().map(str::trim) == Some(vendor_id) {
                self.trigger_provider_allowance_refresh_background(&provider.id)
                    .await;
            }
        }
    }
}

async fn eligible_allowance_providers(admin: &AdminService) -> anyhow::Result<Vec<Provider>> {
    let mut providers = admin.gw.storage.providers().list().await?;
    providers
        .retain(|provider| provider.is_enabled && eligible_allowance_provider(admin, provider));
    providers.sort_by(|left, right| {
        left.name
            .cmp(&right.name)
            .then_with(|| left.id.cmp(&right.id))
    });

    Ok(providers)
}

fn eligible_allowance_provider(admin: &AdminService, provider: &Provider) -> bool {
    let Some(vendor_id) = provider
        .vendor
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return false;
    };
    let Ok(descriptor) = admin.gw.vendor_plugins.descriptor(vendor_id) else {
        return false;
    };
    let channel_id = provider
        .channel
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("default");
    descriptor.channels.iter().any(|channel| {
        channel.id == channel_id
            && channel
                .capabilities
                .contains(&stravia_vendor_sdk::Capability::Allowance)
    })
}

async fn allowance_target(
    admin: &AdminService,
    provider: &Provider,
    snapshot: Option<ProviderAllowanceSnapshot>,
    refreshing: bool,
) -> anyhow::Result<ProviderAllowanceTarget> {
    let suspension = admin
        .get_provider_allowance_suspension(&provider.id)
        .await?;
    let account_hold = admin.get_provider_account_hold(&provider.id).await?;
    Ok(make_target(
        provider,
        snapshot,
        refreshing,
        suspension,
        account_hold,
    ))
}

fn make_target(
    provider: &Provider,
    snapshot: Option<ProviderAllowanceSnapshot>,
    refreshing: bool,
    suspension: Option<stravia_core::db::models::AllowanceSuspension>,
    account_hold: Option<stravia_core::db::models::ProviderAccountHold>,
) -> ProviderAllowanceTarget {
    ProviderAllowanceTarget {
        guard_supported: true,
        suspension,
        account_hold,
        provider_id: provider.id.clone(),
        provider_name: provider.name.clone(),
        catalog_provider_id: provider_type_id(provider),
        channel: provider.channel.clone().unwrap_or_else(|| "default".into()),
        snapshot,
        refreshing,
    }
}

struct AllowanceListing {
    provider: Provider,
    target: ProviderAllowanceTarget,
    recently_sampled: bool,
}

async fn list_provider_allowances(
    admin: &AdminService,
) -> anyhow::Result<Vec<ProviderAllowanceSnapshot>> {
    let rows = admin.allowance_listing().await?;
    let mut results = stream::iter(rows.into_iter().map(|row| {
        let admin = admin.clone();
        async move {
            let AllowanceListing{provider,target,recently_sampled} = row;
            // 已有可复用快照时不再逐项查询；实际联网前仍须重新验证连接与健康状态。
            if provider.credential_invalid() || (recently_sampled && !target.refreshing && target.account_hold.is_none()) {
                return target.snapshot;
            }
            match fetch_provider_allowance(&admin, &provider.id, AllowanceFetchPurpose::Sample)
                .await
            {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    tracing::error!(
                        provider_id = %provider.id,
                        error = %error,
                        "failed to revalidate provider allowance state"
                    );
                    let mut snapshot = error_snapshot(
                        &provider,
                        safe_error(error_category(&error)),
                    );
                    if let Err(error) = super::suspension::decorate(&admin, &mut snapshot).await {
                        tracing::warn!(provider_id = %provider.id, error = ?error, "provider allowance suspension decoration failed");
                    }
                    Some(snapshot)
                }
            }
        }
    }))
    .buffer_unordered(MAX_PARALLEL_REFRESHES)
    .flat_map(stream::iter)
    .collect::<Vec<_>>()
    .await;
    results.sort_by(|left, right| {
        left.provider_name
            .cmp(&right.provider_name)
            .then_with(|| left.provider_id.cmp(&right.provider_id))
    });
    Ok(results)
}

async fn fetch_provider_allowance(
    admin: &AdminService,
    provider_id: &str,
    purpose: AllowanceFetchPurpose,
) -> anyhow::Result<Option<ProviderAllowanceSnapshot>> {
    Ok(
        fetch_provider_allowance_outcome(admin, provider_id, purpose)
            .await?
            .map(|outcome| outcome.snapshot),
    )
}

async fn fetch_provider_allowance_outcome(
    admin: &AdminService,
    provider_id: &str,
    purpose: AllowanceFetchPurpose,
) -> anyhow::Result<Option<AllowanceProbeOutcome>> {
    // Always consult persisted health before cache or in-flight reuse.
    let Some(provider) = admin.gw.storage.providers().get(provider_id).await? else {
        return Ok(None);
    };
    if !eligible_allowance_provider(admin, &provider) {
        return Ok(None);
    }
    let identity = provider_identity(admin, &provider).await?;
    if !provider.is_enabled {
        let mut snapshot = admin
            .provider_allowance_state()
            .cached(&identity)
            .await
            .map(|entry| {
                let mut snapshot = entry.snapshot.clone();
                snapshot.status = ProviderAllowanceStatus::Stale;
                snapshot
            })
            .unwrap_or_else(|| {
                error_snapshot(
                    &provider,
                    ProviderAllowanceError {
                        category: ProviderAllowanceErrorCategory::UpstreamUnavailable,
                        message: "Provider disabled; allowance fetching is paused.".into(),
                        verification: None,
                    },
                )
            });
        super::suspension::decorate(admin, &mut snapshot).await?;
        if purpose != AllowanceFetchPurpose::Sample {
            // A disabled Provider did not perform an upstream read. Keep cached
            // allowance data but do not offer cached verification links as fresh.
            if let Some(verification) = snapshot
                .error
                .as_mut()
                .and_then(|error| error.verification.as_mut())
            {
                verification.url = None;
                verification.learn_more_url = None;
            }
            if let Some(hold) = &mut snapshot.account_hold {
                hold.action_url = None;
                hold.learn_more_url = None;
            }
        }
        return Ok(Some(AllowanceProbeOutcome {
            snapshot,
            fresh_links: None,
        }));
    }
    if provider.credential_invalid() {
        return Ok(Some(AllowanceProbeOutcome {
            snapshot: invalid_credential_snapshot(admin, &provider, &identity).await,
            fresh_links: None,
        }));
    }
    let persisted_hold = admin.get_provider_account_hold(&provider.id).await?;
    if purpose == AllowanceFetchPurpose::Sample
        && let Some(hold) = persisted_hold
    {
        return Ok(Some(AllowanceProbeOutcome {
            snapshot: account_held_snapshot(admin, &provider, &identity, hold).await,
            fresh_links: None,
        }));
    }
    let state = &admin.provider_allowance_state();
    let pending = if purpose == AllowanceFetchPurpose::Sample {
        let inflight_key = format!("{}:{identity}", provider.id);
        state
            .inner
            .inflight
            .lock()
            .await
            .get(&inflight_key)
            .map(|entry| entry.fetch.clone())
    } else {
        None
    };
    let shared_fetch = if let Some(fetch) = pending {
        fetch
    } else {
        let previous = state.cached(&identity).await;
        if purpose == AllowanceFetchPurpose::Sample
            && let Some(entry) = previous.as_ref()
            && state.is_recently_sampled(entry)
        {
            let mut snapshot = entry.snapshot.clone();
            super::suspension::decorate(admin, &mut snapshot).await?;
            return Ok(Some(AllowanceProbeOutcome {
                snapshot,
                fresh_links: None,
            }));
        }
        // The allowance page uses explicit refresh to request a replacement
        // verification link as well as for ordinary quota reads. Upgrade even
        // when no snapshot is cached yet if the provider already has an active
        // account hold in storage.
        let purpose = if matches!(
            purpose,
            AllowanceFetchPurpose::Refresh | AllowanceFetchPurpose::ManualRefresh
        ) && (persisted_hold.is_some()
            || previous
                .as_ref()
                .and_then(|entry| entry.snapshot.error.as_ref())
                .is_some_and(|error| error.verification.is_some()))
        {
            AllowanceFetchPurpose::AccountVerification
        } else {
            purpose
        };
        // 缓存命中不能注册成共享读取，否则守护保存可能加入一个没有新证据的任务。
        if purpose == AllowanceFetchPurpose::ManualRefresh
            && let Some(entry) = previous.as_ref()
            && entry.manual_refresh_is_recent(state.elapsed_millis())
            && !state
                .inner
                .inflight
                .lock()
                .await
                .contains_key(&format!("{}:{identity}", provider.id))
        {
            let mut snapshot = entry.snapshot.clone();
            super::suspension::decorate(admin, &mut snapshot).await?;
            return Ok(Some(AllowanceProbeOutcome {
                snapshot,
                fresh_links: None,
            }));
        }
        register_allowance_fetch(admin, &provider, identity, purpose).await
    };

    let result = shared_fetch.await.map_err(|error| {
        let shared = anyhow::anyhow!("provider allowance revalidation failed: {error:#}");
        if error.is::<crate::OperationCommitted>() {
            shared.context(crate::OperationCommitted)
        } else {
            shared
        }
    });
    if result
        .as_ref()
        .is_err_and(|e| e.is::<crate::OperationCommitted>())
    {
        return result;
    }
    let published = matches!(result, Ok(Some(_))) && purpose != AllowanceFetchPurpose::AccountLinks;
    async {
        if let Some(current) = admin.gw.storage.providers().get(&provider.id).await?
            && eligible_allowance_provider(admin, &current)
            && current.credential_invalid()
        {
            let identity = provider_identity(admin, &current).await?;
            return Ok(Some(AllowanceProbeOutcome {
                snapshot: invalid_credential_snapshot(admin, &current, &identity).await,
                fresh_links: None,
            }));
        }
        match result {
            Ok(Some(mut outcome)) => {
                super::suspension::decorate(admin, &mut outcome.snapshot).await?;
                Ok(Some(outcome))
            }
            other => other,
        }
    }
    .await
    .map_err(|error: anyhow::Error| after_allowance_fetch(error, published))
}

fn after_allowance_fetch(error: anyhow::Error, published: bool) -> anyhow::Error {
    if published {
        error.context(crate::OperationCommitted)
    } else {
        error
    }
}

#[test]
fn allowance_follow_up_preserves_commit_only_after_publication() {
    for published in [true, false] {
        let error = after_allowance_fetch(
            anyhow::Error::new(std::io::Error::other("readback failed")),
            published,
        );
        assert_eq!(error.is::<crate::OperationCommitted>(), published);
    }
}

async fn register_allowance_fetch(
    admin: &AdminService,
    provider: &Provider,
    identity: String,
    purpose: AllowanceFetchPurpose,
) -> SharedFetch {
    let inflight_key = format!("{}:{identity}", provider.id);
    {
        let allowance_state = admin.provider_allowance_state();
        let mut inflight = allowance_state.inner.inflight.lock().await;
        if let Some(entry) = inflight.get(&inflight_key).filter(|entry| match purpose {
            AllowanceFetchPurpose::GuardSave => entry.accepts_guard_changes,
            // An in-flight read may already have obtained its verification link.
            AllowanceFetchPurpose::AccountVerification | AllowanceFetchPurpose::AccountLinks => {
                false
            }
            AllowanceFetchPurpose::Sample
            | AllowanceFetchPurpose::Refresh
            | AllowanceFetchPurpose::ManualRefresh => true,
        }) {
            entry.fetch.clone()
        } else {
            // Serialize a new read behind older publication so the old cache
            // tail cannot overwrite the evidence from this request.
            let publication_barrier = inflight.get(&inflight_key).map(|entry| entry.fetch.clone());
            let fetch_identity = Arc::new(());
            let identity_for_cleanup = fetch_identity.clone();
            let admin = admin.gw.background_clone().admin();
            let state = admin.provider_allowance_state();
            let identity_for_future = identity.clone();
            let provider_id = provider.id.clone();
            let channel = (
                provider
                    .vendor
                    .as_deref()
                    .unwrap_or_default()
                    .trim()
                    .to_owned(),
                provider
                    .channel
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("default")
                    .to_owned(),
            );
            let inflight_key_for_future = inflight_key.clone();
            let fetch = async move {
                if let Some(barrier) = publication_barrier {
                    let _ = barrier.await;
                }
                let operation_lock = state.operation_lock(&provider_id).await;
                let _operation_guard = operation_lock.lock().await;
                let previous = state.cached(&identity_for_future).await;
                let result: anyhow::Result<Option<AllowanceProbeOutcome>> = async {
                    let _permits = state.inner.gate.enter(channel).await?;
                    let Some(current) = admin.gw.storage.providers().get(&provider_id).await?
                    else {
                        return Ok(None);
                    };
                    if eligible_allowance_provider(&admin, &current) && current.credential_invalid()
                    {
                        let identity = provider_identity(&admin, &current).await?;
                        return Ok(Some(AllowanceProbeOutcome {
                            snapshot: invalid_credential_snapshot(&admin, &current, &identity)
                                .await,
                            fresh_links: None,
                        }));
                    }
                    let current_oauth = if current.auth_mode.trim() == "oauth" {
                        admin
                            .gw
                            .storage
                            .oauth_credentials()
                            .get(&provider_id)
                            .await?
                    } else {
                        None
                    };
                    let configuration_digest = provider_configuration_digest(&admin, &current)?;
                    let current_identity = provider_identity_with_oauth(
                        configuration_digest.clone(),
                        current_oauth.as_ref(),
                    );
                    if !current.is_enabled
                        || !eligible_allowance_provider(&admin, &current)
                        || current_identity != identity_for_future
                    {
                        return Ok(None);
                    }

                    // Refresh may change OAuth secrets, but never the provider
                    // configuration or the admitted plugin descriptor.
                    let configuration_fingerprint = configuration_digest.finalize();
                    let initial_provider_revision = current.revision;
                    let initial_oauth_connection_id = current_oauth
                        .as_ref()
                        .map(|credential| credential.connection_id.clone());
                    let op = admin.gw.start_platform_op(
                        "provider_allowance",
                        Some(provider_id.clone()),
                        Some(current.name.clone()),
                    );
                    op.set_vendor_context(current.vendor.clone(), None, None);
                    let span = crate::provider_probe::span(&op, &provider_id);
                    let mut context = VendorCallContext::new(
                        admin.gw.lifecycle.cancellation.child_token(),
                        stravia_runtime_contract::Deadline::fixed(Instant::now() + REQUEST_TIMEOUT),
                    );
                    context.operation_sink = Some(std::sync::Arc::new(op.clone()));
                    let links_only = purpose == AllowanceFetchPurpose::AccountLinks;
                    if links_only {
                        context.metadata.insert(stravia_vendor_sdk::guest::ACCOUNT_HOLD_LINKS_METADATA_KEY.into(), true.into());
                    }
                    let fetch_started_at = chrono::Utc::now().timestamp_micros();
                    let prepared = admin
                        .gw
                        .prepare_vendor_execution(
                            &provider_id,
                            None,
                            stravia_vendor_sdk::Operation::Allowance,
                            &context,
                        )
                        .instrument(span.clone())
                        .await;
                    let execution = match prepared {
                        Ok(prepared) => {
                            let Some(latest) =
                                admin.gw.storage.providers().get(&provider_id).await?
                            else {
                                return Ok(None);
                            };
                            if latest.credential_invalid() {
                                let identity = provider_identity(&admin, &latest).await?;
                                return Ok(Some(AllowanceProbeOutcome {
                                    snapshot: invalid_credential_snapshot(
                                        &admin, &latest, &identity,
                                    )
                                    .await,
                                    fresh_links: None,
                                }));
                            }
                            let request = VendorRequest::Allowance(stravia_vendor_sdk::AllowanceRequest::default());
                            async {
                                if links_only {
                                    // Skip automatic hold/credential writes on guest errors too.
                                    admin.gw.execute_prepared_vendor_once(prepared, request, &context).await
                                } else {
                                    let mut retry = stravia_core::plugin::execution::ProbeRetry::new(purpose == AllowanceFetchPurpose::Sample);
                                    admin.gw.execute_prepared_vendor_with_retry(prepared, request, &context, &mut retry).await
                                }
                            }.instrument(span).await
                        }
                        Err(error) => Err(error),
                    };

                    let completed_at = chrono::Utc::now().timestamp_micros();
                    let (
                        mut snapshot,
                        publication,
                        evidence_version,
                        oauth_connection_id,
                        fresh_links,
                        op_already_finished,
                    ) = match execution {
                        Ok(execution) => {
                            let version = execution.credential_version.ok_or_else(|| {
                                anyhow::anyhow!(
                                    "persisted allowance execution has no credential version"
                                )
                            })?;
                            let response = match execution.output {
                                stravia_vendor_sdk::OperationOutput::Allowance(response) => {
                                    response
                                }
                                _ => anyhow::bail!("vendor returned a non-allowance result"),
                            };
                            let (mapped, parse_error) = match map_allowance_response(
                                &current,
                                previous.as_ref().map(|entry| &entry.snapshot),
                                response,
                            ) {
                                Ok(snapshot) => (snapshot, None),
                                Err(error) => {
                                    tracing::warn!(
                                        provider_id = %provider_id,
                                        error = %error,
                                        "vendor allowance result was invalid"
                                    );
                                    let message = error.to_string();
                                    (
                                        stale_or_error_snapshot(
                                            &current,
                                            previous.as_ref().map(|entry| &entry.snapshot),
                                            safe_error(
                                                ProviderAllowanceErrorCategory::InvalidResponse,
                                            ),
                                        ),
                                        Some(message),
                                    )
                                }
                            };
                            let op_already_finished = if let Some(message) = parse_error {
                                op.finish_error("InvalidResponse".to_owned(), message, None, true)
                                    .await;
                                true
                            } else {
                                false
                            };
                            let fresh_links = mapped
                                .error
                                .as_ref()
                                .filter(|error| {
                                    error.category
                                        == ProviderAllowanceErrorCategory::VerificationRequired
                                })
                                .and_then(|error| error.verification.as_ref())
                                .map(|verification| stravia_vendor_sdk::AccountHoldSignal {
                                    reason: verification.hold_reason(),
                                    action_url: verification.url.clone(),
                                    learn_more_url: verification.learn_more_url.clone(),
                                });
                            (
                                mapped,
                                Some(execution.publication),
                                Some(version),
                                execution.oauth_connection_id,
                                fresh_links,
                                op_already_finished,
                            )
                        }
                        Err(error) => {
                            if matches!(
                                error.downcast_ref::<stravia_vendor_runtime::RuntimeError>(),
                                Some(stravia_vendor_runtime::RuntimeError::Cancelled)
                            ) || error.to_string().contains("vendor operation was cancelled")
                            {
                                op.finish_ok().await;
                                return Err(error);
                            }
                            let category = error_category(&error);
                            let account_hold_signal = error
                                .downcast_ref::<stravia_vendor_runtime::RuntimeError>()
                                .and_then(
                                    stravia_vendor_runtime::RuntimeError::account_hold_signal,
                                );
                            let upstream_status = crate::provider_probe::record_failure(&op, &error);
                            op.finish_error(
                                format!("{category:?}"),
                                error.to_string(),
                                upstream_status,
                                true,
                            )
                            .await;
                            tracing::warn!(
                                provider_id = %provider_id,
                                category = ?category,
                                upstream_status = ?upstream_status,
                                error = %error,
                                "provider allowance fetch failed"
                            );
                            let allowance_error = account_hold_signal
                                .as_ref()
                                .map(account_hold_allowance_error)
                                .unwrap_or_else(|| safe_error(category));
                            (
                                stale_or_error_snapshot(
                                    &current,
                                    previous.as_ref().map(|entry| &entry.snapshot),
                                    allowance_error,
                                ),
                                None,
                                None,
                                None,
                                account_hold_signal,
                                true,
                            )
                        }
                    };

                    let Some(latest) = admin.gw.storage.providers().get(&provider_id).await? else {
                        return Ok(None);
                    };
                    if eligible_allowance_provider(&admin, &latest) && latest.credential_invalid() {
                        let identity = provider_identity(&admin, &latest).await?;
                        return Ok(Some(AllowanceProbeOutcome {
                            snapshot: invalid_credential_snapshot(&admin, &latest, &identity).await,
                            fresh_links: None,
                        }));
                    }
                    if !latest.is_enabled || !eligible_allowance_provider(&admin, &latest) {
                        return Ok(None);
                    }
                    let (publication_identity, sample_identity) = if let Some(version) = evidence_version {
                        let Some((identity, samples)) = successful_execution_identity(
                            &admin,
                            &latest,
                            configuration_fingerprint.as_slice(),
                            version,
                            oauth_connection_id.as_deref(),
                        )
                        .await?
                        else {
                            return Ok(None);
                        };
                        (identity, Some(samples))
                    } else {
                        let Some(identity) = failed_execution_identity(
                            &admin,
                            &latest,
                            configuration_fingerprint.as_slice(),
                            initial_provider_revision,
                            initial_oauth_connection_id.as_deref(),
                            &identity_for_future,
                        )
                        .await?
                        else {
                            return Ok(None);
                        };
                        (identity, None)
                    };
                    if publication_identity != identity_for_future {
                        tracing::debug!(%provider_id, reason = "identity_changed", "discarded allowance result");
                        return Ok(None);
                    }

                    // Successful guest results remain fenced until the final
                    // sample, forecast and cache publication has completed.
                    let _publication_guard = match publication {
                        Some(publication) => Some(publication.write_fence().await?),
                        None => None,
                    };
                    let Some(latest) = admin.gw.storage.providers().get(&provider_id).await? else {
                        return Ok(None);
                    };
                    if latest.credential_invalid() {
                        return Ok(None);
                    }

                    if !latest.is_enabled || !eligible_allowance_provider(&admin, &latest) {
                        return Ok(None);
                    }
                    if snapshot.status != ProviderAllowanceStatus::Fresh {
                        tracing::debug!(%provider_id, reason = "not_fresh", "skipped model allowance recovery");
                    }
                    let fenced_identity = if let Some(version) = evidence_version {
                        successful_execution_identity(
                            &admin,
                            &latest,
                            configuration_fingerprint.as_slice(),
                            version,
                            oauth_connection_id.as_deref(),
                        )
                        .await?.map(|(cache, _)| cache)
                    } else {
                        failed_execution_identity(
                            &admin,
                            &latest,
                            configuration_fingerprint.as_slice(),
                            initial_provider_revision,
                            initial_oauth_connection_id.as_deref(),
                            &identity_for_future,
                        )
                        .await?
                    };
                    if fenced_identity.as_deref() != Some(publication_identity.as_str()) {
                        return Ok(None);
                    }
                    if links_only {
                        tracing::debug!(%provider_id, reason = "links_only", "skipped model allowance recovery");
                        if !op_already_finished {
                            op.finish_ok().await;
                        }
                        return Ok(Some(AllowanceProbeOutcome { snapshot, fresh_links }));
                    }
                    if snapshot.status == ProviderAllowanceStatus::Fresh {
                        let (Some(version), Some(sample_identity)) =
                            (evidence_version, sample_identity.as_deref())
                        else {
                            return Ok(None);
                        };
                        if purpose == AllowanceFetchPurpose::AccountVerification
                            && admin
                                .gw
                                .storage
                                .providers()
                                .resolve_verified_account_hold(&provider_id, fetch_started_at)
                                .await?
                        {
                            state.notify_changed();
                        }
                        {
                            // Close admission before submit reads persisted keys.
                            // A later save must receive its own evidence, while
                            // ordinary GETs can still join this publication.
                            let mut inflight = state.inner.inflight.lock().await;
                            if let Some(entry) = inflight.get_mut(&inflight_key_for_future)
                                && Arc::ptr_eq(&entry.identity, &identity_for_cleanup)
                            {
                                entry.accepts_guard_changes = false;
                            }
                            drop(inflight);
                            super::suspension::submit(
                                &admin,
                                &snapshot,
                                version,
                                completed_at,
                                (!op_already_finished).then_some(&op),
                            )
                            .await;
                            state.notify_changed();
                        }
                        let samples = admin.allowance_samples();
                        let recovery = recovery::ModelRecovery {
                            gateway:Some(&admin.gw),
                            providers: admin.gw.storage.providers(),
                            samples: &samples,
                            identity: sample_identity,
                            version,
                            connection_id: oauth_connection_id.as_deref(),
                        };
                        recovery
                            .apply(
                                &state.inner.reset_baselines,
                                previous.as_ref().map(|entry| &entry.snapshot),
                                &snapshot,
                                fetch_started_at,
                            )
                            .await;
                        if let Err(error) = apply_forecasts(
                            &mut snapshot,
                            sample_identity,
                            &samples,
                            chrono::Utc::now().timestamp_millis(),
                        )
                        .await
                        {
                            tracing::warn!(
                                provider_id = %provider_id,
                                error = ?error,
                                "provider allowance forecast load failed"
                            );
                        }
                    } else if let Some(verification) = snapshot
                        .error
                        .as_ref()
                        .filter(|error| {
                            error.category == ProviderAllowanceErrorCategory::VerificationRequired
                        })
                        .and_then(|error| error.verification.as_ref())
                        && let Some(version) = evidence_version
                    {
                        let reason = verification.hold_reason();
                        admin
                            .gw
                            .record_provider_account_hold(
                                &provider_id,
                                stravia_core::db::models::ProviderAccountHoldEvidence {
                                    provider_revision: version.provider_revision,
                                    oauth_connection_id: oauth_connection_id.clone(),
                                    started_at_micros: fetch_started_at,
                                    reason,
                                    source_operation: "allowance".into(),
                                    account_label: snapshot.account_label.clone(),
                                    action_url: verification.url.clone(),
                                    learn_more_url: verification.learn_more_url.clone(),
                                },
                            )
                            .await;
                    }
                    if !op_already_finished {
                        op.finish_ok().await;
                    }

                    snapshot = state.publish_snapshot(
                        &publication_identity,
                        snapshot,
                        purpose == AllowanceFetchPurpose::ManualRefresh,
                    ).await;
                    Ok(Some(AllowanceProbeOutcome {
                        snapshot,
                        fresh_links,
                    }))
                }
                .await;
                let mut inflight = state.inner.inflight.lock().await;
                if inflight
                    .get(&inflight_key_for_future)
                    .is_some_and(|entry| Arc::ptr_eq(&entry.identity, &identity_for_cleanup))
                {
                    inflight.remove(&inflight_key_for_future);
                }
                result.map_err(Arc::new)
            }
            .boxed()
            .shared();
            // A private read is serialized by operation_lock but never shared with cache readers.
            if purpose == AllowanceFetchPurpose::AccountLinks {
                return fetch;
            }
            inflight.insert(
                inflight_key.clone(),
                InflightAllowanceFetch {
                    fetch: fetch.clone(),
                    identity: fetch_identity,
                    accepts_guard_changes: true,
                },
            );
            fetch
        }
    }
}

fn spawn_registered_allowance_fetch(admin: &AdminService, provider_id: &str, fetch: SharedFetch) {
    let provider_id = provider_id.to_owned();
    admin.gw.lifecycle.spawn(async move {
        if let Err(error) = fetch.await {
            tracing::warn!(
                provider_id = %provider_id,
                error = %error,
                "background provider allowance fetch failed"
            );
        }
    });
}

async fn cache_invalid_snapshot(
    admin: &AdminService,
    provider: &Provider,
    identity: &str,
) -> ProviderAllowanceSnapshot {
    let state = &admin.provider_allowance_state();
    let previous = state.cached(identity).await;
    let snapshot = stale_or_error_snapshot(
        provider,
        previous.as_ref().map(|entry| &entry.snapshot),
        ProviderAllowanceError {
            category: ProviderAllowanceErrorCategory::Authentication,
            message:
                "Credential invalid; allowance fetching is paused until the credential is updated."
                    .into(),
            verification: None,
        },
    );
    state.cache_snapshot(identity, snapshot).await
}

async fn invalid_credential_snapshot(
    admin: &AdminService,
    provider: &Provider,
    identity: &str,
) -> ProviderAllowanceSnapshot {
    let mut snapshot = cache_invalid_snapshot(admin, provider, identity).await;
    if let Err(error) = super::suspension::decorate(admin, &mut snapshot).await {
        tracing::warn!(provider_id = %provider.id, error = ?error, "provider allowance suspension decoration failed");
    }
    snapshot
}

fn account_hold_allowance_error(
    signal: &stravia_vendor_sdk::AccountHoldSignal,
) -> ProviderAllowanceError {
    match signal.reason {
        stravia_vendor_sdk::AccountHoldReason::VerificationRequired => ProviderAllowanceError {
            category: ProviderAllowanceErrorCategory::VerificationRequired,
            message: verification_error_message(ProviderAllowanceVerificationKind::Verify).into(),
            verification: Some(ProviderAllowanceVerification {
                kind: ProviderAllowanceVerificationKind::Verify,
                url: signal
                    .action_url
                    .as_deref()
                    .and_then(|url| validate_verification_url(url).ok()),
                learn_more_url: signal
                    .learn_more_url
                    .as_deref()
                    .and_then(|url| validate_verification_url(url).ok()),
            }),
        },
        stravia_vendor_sdk::AccountHoldReason::AppealRequired => ProviderAllowanceError {
            category: ProviderAllowanceErrorCategory::VerificationRequired,
            message: verification_error_message(ProviderAllowanceVerificationKind::Appeal).into(),
            verification: Some(ProviderAllowanceVerification {
                kind: ProviderAllowanceVerificationKind::Appeal,
                url: signal
                    .action_url
                    .as_deref()
                    .and_then(|url| validate_verification_url(url).ok()),
                learn_more_url: signal
                    .learn_more_url
                    .as_deref()
                    .and_then(|url| validate_verification_url(url).ok()),
            }),
        },
        stravia_vendor_sdk::AccountHoldReason::AccountSuspended => ProviderAllowanceError {
            category: ProviderAllowanceErrorCategory::UpstreamUnavailable,
            message:
                "Account is suspended; routing and allowance polling are paused until resolved or manually reset."
                    .into(),
            verification: None,
        },
    }
}

async fn account_held_snapshot(
    admin: &AdminService,
    provider: &Provider,
    identity: &str,
    hold: stravia_core::db::models::ProviderAccountHold,
) -> ProviderAllowanceSnapshot {
    let state = &admin.provider_allowance_state();
    let previous = state.cached(identity).await;
    let mut snapshot = held_snapshot(
        provider,
        previous.as_ref().map(|entry| &entry.snapshot),
        &hold,
    );
    if let Err(error) = super::suspension::decorate(admin, &mut snapshot).await {
        tracing::warn!(provider_id = %provider.id, error = ?error, "provider allowance hold decoration failed");
    }
    snapshot
}

fn held_snapshot(
    provider: &Provider,
    previous: Option<&ProviderAllowanceSnapshot>,
    hold: &stravia_core::db::models::ProviderAccountHold,
) -> ProviderAllowanceSnapshot {
    let signal = stravia_vendor_sdk::AccountHoldSignal::with_urls(
        hold.reason,
        hold.action_url.clone(),
        hold.learn_more_url.clone(),
    );
    let mut snapshot =
        stale_or_error_snapshot(provider, previous, account_hold_allowance_error(&signal));
    if snapshot.account_label.is_none() {
        snapshot.account_label = hold.account_label.clone();
    }
    snapshot
}

// 持久样本按连接与上游范围隔离，改名、原样保存及插件文案变化不切断时间序列。
pub(crate) fn sample_scope(provider: &Provider) -> [u8; 32] {
    sample_configuration_digest(provider).finalize().into()
}

fn sample_configuration_digest(provider: &Provider) -> Sha256 {
    let mut digest = Sha256::new();
    for value in [
        provider.id.as_str(),
        provider.vendor.as_deref().unwrap_or_default(),
        provider.preset_key.as_deref().unwrap_or_default(),
        provider.channel.as_deref().unwrap_or("default"),
        provider.base_url.as_str(),
        provider.protocol.as_str(),
        provider.api_key.as_str(),
        provider.adapter_credentials.as_str(),
        provider.vendor_options.as_str(),
        provider.auth_mode.as_str(),
    ] {
        digest.update(value.as_bytes());
        digest.update([0]);
    }
    digest
}

fn provider_configuration_digest(
    admin: &AdminService,
    provider: &Provider,
) -> anyhow::Result<Sha256> {
    let mut digest = sample_configuration_digest(provider);
    for value in [
        provider.name.as_str(),
        provider.proxy_mode.as_str(),
        provider.updated_at.as_str(),
    ] {
        digest.update(value.as_bytes());
        digest.update([0]);
    }
    if let Some(vendor_id) = provider.vendor.as_deref()
        && let Ok(descriptor) = admin.gw.vendor_plugins.descriptor(vendor_id)
    {
        digest.update(serde_json::to_vec(&descriptor)?);
        digest.update([0]);
    }
    Ok(digest)
}

/// OAuth 额度缓存键绑定到稳定连接身份（`connection_id` 等，重新授权会生成新 `connection_id`），
/// 不包含会周期性轮换的 `access_token`、`refresh_token`、`expires_at` 及含原始令牌的 `meta`，
/// 避免后台或推理路径自动续期令现有额度缓存失效并把页面打回「尚未检测」。
fn provider_identity_with_oauth(
    mut digest: Sha256,
    credential: Option<&OAuthCredential>,
) -> String {
    if let Some(credential) = credential {
        for value in [
            credential.connection_id.as_str(),
            credential.driver_key.as_str(),
            credential.scheme.as_str(),
            credential.resource_url.as_deref().unwrap_or_default(),
            credential.subject_id.as_deref().unwrap_or_default(),
        ] {
            digest.update(value.as_bytes());
            digest.update([0]);
        }
        // 同一次续期可能切换工作区。仅选取稳定范围字段，不使用邮箱、令牌或整份 meta。
        let meta = match serde_json::from_str::<serde_json::Value>(&credential.meta) {
            Ok(meta) if meta.is_object() => meta,
            _ => {
                // 无法确认工作区的异常元数据不能跨凭据代际复用。
                digest.update(b"invalid-meta");
                digest.update(credential.status_version.to_be_bytes());
                return URL_SAFE_NO_PAD.encode(digest.finalize());
            }
        };
        for key in [
            "account_id",
            "chatgpt_account_id",
            "chatgpt-account-id",
            "account_uuid",
            "organization_uuid",
            "organization_id",
            "workspace_id",
            "project_id",
        ] {
            if let Some(value) = meta.get(key).filter(|v| !v.is_null()) {
                digest.update(key.as_bytes());
                digest.update(value.to_string().as_bytes());
                digest.update([0]);
            }
        }
    }
    URL_SAFE_NO_PAD.encode(digest.finalize())
}

async fn provider_identity(admin: &AdminService, provider: &Provider) -> anyhow::Result<String> {
    let digest = provider_configuration_digest(admin, provider)?;
    let credential = if provider.auth_mode.trim() == "oauth" {
        admin
            .gw
            .storage
            .oauth_credentials()
            .get(&provider.id)
            .await?
    } else {
        None
    };
    Ok(provider_identity_with_oauth(digest, credential.as_ref()))
}

/// Accept refreshed credentials only when the successful attempt still owns
/// this exact connection and generation. Identity and version use the same
/// OAuth row read, including across delete/reinsert where versions can repeat.
async fn successful_execution_identity(
    admin: &AdminService,
    provider: &Provider,
    configuration_fingerprint: &[u8],
    version: ProviderCredentialVersion,
    oauth_connection_id: Option<&str>,
) -> anyhow::Result<Option<(String, String)>> {
    let digest = provider_configuration_digest(admin, provider)?;
    if digest.clone().finalize().as_slice() != configuration_fingerprint
        || provider.revision != version.provider_revision
    {
        return Ok(None);
    }
    let credential = admin
        .gw
        .storage
        .oauth_credentials()
        .get(&provider.id)
        .await?;
    if credential
        .as_ref()
        .map(|credential| credential.status_version)
        != version.oauth_status_version
        || credential
            .as_ref()
            .filter(|_| provider.auth_mode.trim() == "oauth")
            .map(|credential| credential.connection_id.as_str())
            != oauth_connection_id
    {
        return Ok(None);
    }
    let credential = credential
        .as_ref()
        .filter(|_| provider.auth_mode.trim() == "oauth");
    Ok(Some((
        provider_identity_with_oauth(digest, credential),
        provider_identity_with_oauth(sample_configuration_digest(provider), credential),
    )))
}

/// 在额度请求失败时校验 Provider 配置、版本与 OAuth 连接身份是否仍一致：
/// 允许同一连接在本次刷新期间完成 OAuth 令牌续期，避免因 access token 变化
/// 误把失败结果丢弃为 `Ok(None)`（404）；但若连接被重新授权或配置已变更则仍丢弃。
async fn failed_execution_identity(
    admin: &AdminService,
    provider: &Provider,
    configuration_fingerprint: &[u8],
    expected_revision: i64,
    expected_oauth_connection_id: Option<&str>,
    expected_identity: &str,
) -> anyhow::Result<Option<String>> {
    let digest = provider_configuration_digest(admin, provider)?;
    if digest.clone().finalize().as_slice() != configuration_fingerprint
        || provider.revision != expected_revision
    {
        return Ok(None);
    }
    if provider.auth_mode.trim() == "oauth" {
        let credential = admin
            .gw
            .storage
            .oauth_credentials()
            .get(&provider.id)
            .await?;
        if credential
            .as_ref()
            .map(|credential| credential.connection_id.as_str())
            != expected_oauth_connection_id
        {
            return Ok(None);
        }
        return Ok(Some(provider_identity_with_oauth(
            digest,
            credential.as_ref(),
        )));
    }
    let identity = provider_identity_with_oauth(digest, None);
    if identity != expected_identity {
        return Ok(None);
    }
    Ok(Some(identity))
}

fn validate_verification_url(raw: &str) -> anyhow::Result<String> {
    crate::provider_account_hold::validate_account_hold_url(raw).ok_or_else(|| {
        anyhow::anyhow!(
            "vendor verification URL must be an absolute HTTP(S) URL without credentials"
        )
    })
}

fn verification_error_message(kind: ProviderAllowanceVerificationKind) -> &'static str {
    match kind {
        ProviderAllowanceVerificationKind::Verify => {
            "Account verification is required before allowances can be fetched."
        }
        ProviderAllowanceVerificationKind::Appeal => {
            "Account review or appeal is required before allowances can be fetched."
        }
    }
}

fn map_allowance_response(
    provider: &Provider,
    previous: Option<&ProviderAllowanceSnapshot>,
    response: stravia_vendor_sdk::AllowanceResponse,
) -> anyhow::Result<ProviderAllowanceSnapshot> {
    if let Some(verification) = response.verification {
        anyhow::ensure!(
            response.allowances.is_empty() && response.models.is_empty(),
            "verification allowance response cannot include allowance items"
        );
        let kind = match verification.kind {
            stravia_vendor_sdk::AllowanceVerificationKind::Verify => {
                ProviderAllowanceVerificationKind::Verify
            }
            stravia_vendor_sdk::AllowanceVerificationKind::Appeal => {
                ProviderAllowanceVerificationKind::Appeal
            }
        };
        let url = verification
            .url
            .as_deref()
            .map(validate_verification_url)
            .transpose()?;
        let learn_more_url = verification
            .learn_more_url
            .as_deref()
            .map(validate_verification_url)
            .transpose()?;
        let error = ProviderAllowanceError {
            category: ProviderAllowanceErrorCategory::VerificationRequired,
            message: verification_error_message(kind).into(),
            verification: Some(ProviderAllowanceVerification {
                kind,
                url,
                learn_more_url,
            }),
        };
        let mut snapshot = stale_or_error_snapshot(provider, previous, error);
        if snapshot.account_label.is_none() {
            snapshot.account_label = trimmed_label(response.account_label);
        }
        if snapshot.plan_label.is_none() {
            snapshot.plan_label = trimmed_label(response.plan_label);
        }
        return Ok(snapshot);
    }
    let allowances = dominance::map_group(response.allowances)?;
    let models = response
        .models
        .into_iter()
        .map(|model| {
            let model_id = model.model.trim();
            anyhow::ensure!(
                !model_id.is_empty(),
                "model allowance has an empty model id"
            );
            Ok(ModelAllowance {
                model: model_id.to_owned(),
                allowances: dominance::map_group(model.allowances)?,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    anyhow::ensure!(
        !allowances.is_empty() || models.iter().any(|model| !model.allowances.is_empty()),
        "allowance result is empty"
    );
    let billing = response.billing.map(map_billing).transpose()?;
    let resets = response
        .resets
        .map(|resets| super::ProviderAllowanceResets {
            remaining: resets.remaining,
            grants: resets
                .grants
                .into_iter()
                .map(|grant| super::ProviderAllowanceResetGrant {
                    id: grant.id,
                    label: grant.label,
                    remaining: grant.remaining,
                    expires_at: grant.expires_at_unix_ms,
                    usable: grant.usable,
                    unavailable_reason: grant.unavailable_reason.map(|reason| {
                        use super::ProviderAllowanceResetUnavailableReason as D;
                        use stravia_vendor_sdk::AllowanceResetUnavailableReason as S;
                        match reason {
                            S::Expired => D::Expired,
                            S::NotStarted => D::NotStarted,
                            S::Paused => D::Paused,
                            S::NotLimited => D::NotLimited,
                            S::Cooldown => D::Cooldown,
                            S::Ineligible => D::Ineligible,
                            S::Exhausted => D::Exhausted,
                            S::Unavailable => D::Unavailable,
                        }
                    }),
                })
                .collect(),
        });
    Ok(ProviderAllowanceSnapshot {
        guard_supported: true,
        missing_guarded_keys: Vec::new(),
        suspension: None,
        account_hold: None,
        provider_id: provider.id.clone(),
        provider_name: provider.name.clone(),
        catalog_provider_id: provider_type_id(provider),
        channel: provider.channel.clone().unwrap_or_else(|| "default".into()),
        plan_label: trimmed_label(response.plan_label),
        account_label: trimmed_label(response.account_label),
        billing,
        resets,
        status: ProviderAllowanceStatus::Fresh,
        allowances,
        models,
        fetched_at: Some(chrono::Utc::now().to_rfc3339()),
        error: None,
    })
}

/// 计费建议与 Provider 成本方式同规则：按量不带周期与价格，价格必须带周期，
/// 金额为正的十进制数，币种为 ISO 4217 字母代码。插件违约时整条额度结果无效，
/// 不静默丢弃，避免把错误价格当作“未知”。
fn map_billing(
    billing: stravia_vendor_sdk::AllowanceBilling,
) -> anyhow::Result<ProviderAllowanceBilling> {
    use stravia_vendor_sdk::{AllowanceBillingKind, AllowanceBillingPeriod};
    let kind = match billing.kind {
        AllowanceBillingKind::Usage => {
            anyhow::ensure!(
                billing.period.is_none() && billing.price.is_none(),
                "usage billing cannot carry a period or price"
            );
            ProviderAllowanceBillingKind::Usage
        }
        AllowanceBillingKind::Subscription => ProviderAllowanceBillingKind::Subscription,
    };
    anyhow::ensure!(
        billing.price.is_none() || billing.period.is_some(),
        "billing price requires a period"
    );
    let period = billing.period.map(|period| match period {
        AllowanceBillingPeriod::Month => ProviderAllowanceBillingPeriod::Month,
        AllowanceBillingPeriod::Year => ProviderAllowanceBillingPeriod::Year,
    });
    let price = billing
        .price
        .map(|price| {
            let amount = price
                .amount
                .trim()
                .parse::<rust_decimal::Decimal>()
                .map_err(|_| anyhow::anyhow!("billing price is not a decimal"))?;
            anyhow::ensure!(
                amount > rust_decimal::Decimal::ZERO,
                "billing price must be positive"
            );
            let currency = price.currency.trim().to_ascii_uppercase();
            anyhow::ensure!(
                currency.len() == 3 && currency.bytes().all(|byte| byte.is_ascii_uppercase()),
                "billing currency must be an ISO 4217 code"
            );
            Ok(ProviderAllowanceBillingPrice {
                amount: amount.normalize().to_string(),
                currency,
            })
        })
        .transpose()?;
    Ok(ProviderAllowanceBilling {
        kind,
        period,
        price,
    })
}

fn trimmed_label(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// 额度页以它归类“供应商类型”：优先目录 preset；没有目录条目的 Vendor（如
/// Antigravity）退回 vendor id，避免列表出现空前缀的 ` / oauth`。
fn provider_type_id(provider: &Provider) -> String {
    [provider.preset_key.as_deref(), provider.vendor.as_deref()]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|value| !value.is_empty())
        .unwrap_or_default()
        .to_owned()
}

fn map_allowance(item: stravia_vendor_sdk::AllowanceItem) -> anyhow::Result<Allowance> {
    let key = item.key.trim();
    let label = item.label.trim();
    anyhow::ensure!(!key.is_empty(), "allowance key is empty");
    anyhow::ensure!(!label.is_empty(), "allowance label is empty");
    let kind = match item.kind.as_str() {
        "quota_window" => AllowanceKind::QuotaWindow,
        "request_allowance" => AllowanceKind::RequestAllowance,
        "balance" => AllowanceKind::Balance,
        other => anyhow::bail!("unsupported allowance kind `{other}`"),
    };
    let used = item.used.map(map_amount).transpose()?;
    let remaining = item.remaining.map(map_amount).transpose()?;
    let limit = item.limit.map(map_amount).transpose()?;
    ensure_compatible_amounts([used.as_ref(), remaining.as_ref(), limit.as_ref()])?;
    let used_percent = item
        .used_percent
        .map(|value| parse_decimal(&value, "used percent"))
        .transpose()?;
    let derive_condition = item.condition.is_none();
    let condition = match item.condition.as_deref() {
        None | Some("unknown") => None,
        Some("normal") => Some(AllowanceCondition::Normal),
        Some("tight") => Some(AllowanceCondition::Tight),
        Some("exhausted") => Some(AllowanceCondition::Exhausted),
        Some(other) => anyhow::bail!("unsupported allowance condition `{other}`"),
    };
    let mut allowance = Allowance {
        guarded: false,
        key: key.to_owned(),
        label: label.to_owned(),
        kind,
        used,
        remaining,
        limit,
        used_percent,
        upstream_allowed: item.upstream_allowed,
        blocked_by: None,
        window_seconds: item.window_seconds,
        // Keep placeholder dates out of both the UI and reset-window forecast filtering.
        reset_at: item
            .resets_at_unix_ms
            .filter(|millis| *millis > 0 && *millis < NO_RESET_SENTINEL_MILLIS),
        condition,
        forecast: ExhaustionForecast::default(),
    };
    if derive_condition {
        allowance.condition = allowance_condition(&allowance);
    }
    Ok(allowance)
}

fn map_amount(amount: stravia_vendor_sdk::AllowanceAmount) -> anyhow::Result<AllowanceAmount> {
    let unit = amount.unit.trim();
    anyhow::ensure!(!unit.is_empty(), "allowance amount unit is empty");
    let currency = amount
        .currency
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    Ok(AllowanceAmount {
        value: parse_decimal(&amount.value, "allowance amount")?,
        unit: unit.to_owned(),
        currency,
    })
}

fn parse_decimal(value: &str, label: &str) -> anyhow::Result<f64> {
    let parsed = value
        .parse::<f64>()
        .map_err(|_| anyhow::anyhow!("{label} is not a decimal"))?;
    anyhow::ensure!(parsed.is_finite(), "{label} must be finite");
    Ok(parsed)
}

fn ensure_compatible_amounts(amounts: [Option<&AllowanceAmount>; 3]) -> anyhow::Result<()> {
    let mut identity: Option<(&str, Option<&str>)> = None;
    for amount in amounts.into_iter().flatten() {
        let current = (amount.unit.as_str(), amount.currency.as_deref());
        if let Some(identity) = identity {
            anyhow::ensure!(
                identity == current,
                "allowance amounts use incompatible units"
            );
        } else {
            identity = Some(current);
        }
    }
    Ok(())
}

fn error_category(error: &anyhow::Error) -> ProviderAllowanceErrorCategory {
    use stravia_vendor_sdk::ErrorKind;
    use stravia_vendor_sdk::guest::allowance_failure as code;
    let runtime = error.downcast_ref::<stravia_vendor_runtime::RuntimeError>();
    if let Some(stravia_vendor_runtime::RuntimeError::Plugin {
        kind,
        diagnostic_message,
        upstream_status,
        ..
    }) = runtime
    {
        // 只投影与错误类型、HTTP 事实一致的闭集诊断，其他插件继续使用原分类。
        match (kind, *upstream_status, diagnostic_message.as_str()) {
            (ErrorKind::Unsupported, None, code::VISIBILITY_DISABLED) => {
                return ProviderAllowanceErrorCategory::VisibilityDisabled;
            }
            (ErrorKind::Unsupported, None, code::NO_DATA) => {
                return ProviderAllowanceErrorCategory::NoData;
            }
            (ErrorKind::Upstream(_), Some(403), code::PERMISSION_DENIED) => {
                return ProviderAllowanceErrorCategory::PermissionDenied;
            }
            (ErrorKind::Upstream(_), Some(401), code::UNAUTHENTICATED) => {
                return ProviderAllowanceErrorCategory::Authentication;
            }
            (ErrorKind::InvalidResponse, None, code::INVALID_RESPONSE) => {
                return ProviderAllowanceErrorCategory::InvalidResponse;
            }
            _ => {}
        }
    }
    match runtime {
        Some(stravia_vendor_runtime::RuntimeError::Plugin {
            kind: stravia_vendor_sdk::ErrorKind::Auth,
            ..
        }) => ProviderAllowanceErrorCategory::Authentication,
        Some(stravia_vendor_runtime::RuntimeError::Plugin {
            upstream_status: Some(429),
            ..
        }) => ProviderAllowanceErrorCategory::RateLimited,
        Some(stravia_vendor_runtime::RuntimeError::DeadlineExceeded) => {
            ProviderAllowanceErrorCategory::Timeout
        }
        Some(stravia_vendor_runtime::RuntimeError::Plugin {
            kind:
                stravia_vendor_sdk::ErrorKind::Invalid | stravia_vendor_sdk::ErrorKind::Unsupported,
            ..
        })
        | Some(stravia_vendor_runtime::RuntimeError::InvalidOutput) => {
            ProviderAllowanceErrorCategory::InvalidResponse
        }
        _ => ProviderAllowanceErrorCategory::UpstreamUnavailable,
    }
}

fn allowance_condition(allowance: &Allowance) -> Option<AllowanceCondition> {
    if allowance
        .used_percent
        .is_some_and(|used| used.is_finite() && used >= 100.0)
        || allowance
            .remaining
            .as_ref()
            .is_some_and(|remaining| remaining.value.is_finite() && remaining.value <= 0.0)
    {
        return Some(AllowanceCondition::Exhausted);
    }
    Some(if allowance_remaining_percent(allowance)? < 20.0 {
        AllowanceCondition::Tight
    } else {
        AllowanceCondition::Normal
    })
}

fn allowance_remaining_percent(allowance: &Allowance) -> Option<f64> {
    allowance
        .used_percent
        .filter(|used| used.is_finite())
        .map(|used| 100.0 - used)
        .or_else(|| {
            allowance
                .remaining
                .as_ref()
                .zip(allowance.limit.as_ref())
                .filter(|(remaining, limit)| {
                    remaining.value.is_finite() && limit.value.is_finite() && limit.value > 0.0
                })
                .map(|(remaining, limit)| remaining.value / limit.value * 100.0)
        })
        .filter(|value| value.is_finite())
}

// reset_at 即使推进一个周期也不等于恢复；只认当前未耗尽且实际增加的可比读数。
fn item_increased(
    new: &Allowance,
    old_percent: Option<f64>,
    old_remaining: Option<&AllowanceAmount>,
) -> bool {
    if !item_available(new) {
        return false;
    }
    allowance_remaining_percent(new)
        .zip(old_percent)
        .is_some_and(|(new, old)| new > old)
        || new.kind == AllowanceKind::Balance
            && new
                .remaining
                .as_ref()
                .zip(old_remaining)
                .is_some_and(|(new, old)| {
                    new.unit == old.unit && new.currency == old.currency && new.value > old.value
                })
}

// 插件的有效比例优先于不透明单位的剩余值，但不能覆盖明确的耗尽状态。
fn item_available(item: &Allowance) -> bool {
    item.blocked_by.is_none()
        && item.upstream_allowed != Some(false)
        && item.condition != Some(AllowanceCondition::Exhausted)
        && allowance_remaining_percent(item)
            .or_else(|| item.remaining.as_ref().map(|amount| amount.value))
            .is_some_and(|value| value.is_finite() && value > 0.0)
}

fn allowance_increased(
    previous: &ProviderAllowanceSnapshot,
    current: &ProviderAllowanceSnapshot,
) -> bool {
    fn any_increased(previous: &[Allowance], current: &[Allowance]) -> bool {
        current.iter().any(|new| {
            previous.iter().any(|old| {
                old.key == new.key
                    && old.kind == new.kind
                    && item_increased(
                        new,
                        allowance_remaining_percent(old),
                        old.remaining.as_ref(),
                    )
            })
        })
    }

    // 失败刷新可能保留上次成功的数值；没有成功读数的缓存不能作基线。
    previous.fetched_at.is_some()
        && current.status == ProviderAllowanceStatus::Fresh
        && (any_increased(&previous.allowances, &current.allowances)
            || current.models.iter().any(|model| {
                previous.models.iter().any(|old| {
                    old.model == model.model && any_increased(&old.allowances, &model.allowances)
                })
            }))
}

fn increased_since_samples(
    identity: &str,
    current: &ProviderAllowanceSnapshot,
    samples: &[AllowanceSample],
) -> bool {
    let mut by_key = HashMap::new();
    for sample in samples {
        // 同一毫秒有重复键时，无法确认哪条是最后一次读取。
        by_key
            .entry(sample.allowance_key.as_str())
            .and_modify(|row| *row = None)
            .or_insert(Some(sample));
    }
    scoped_items(current).any(|(model, item)| {
        let key = sample_key(identity, model, item);
        let Some(Some(old)) = by_key.get(key.as_str()) else {
            return false;
        };
        let remaining = old
            .remaining_value
            .zip(old.amount_unit.as_ref())
            .map(|(value, unit)| AllowanceAmount {
                value,
                unit: unit.clone(),
                currency: old.currency.clone(),
            });
        item_increased(item, sample_remaining_percent(old), remaining.as_ref())
    })
}

async fn apply_forecasts(
    snapshot: &mut ProviderAllowanceSnapshot,
    identity: &str,
    store: &AllowanceSampleStore,
    now: i64,
) -> anyhow::Result<()> {
    for allowance in &mut snapshot.allowances {
        if allowance.blocked_by.is_some()
            || allowance.upstream_allowed == Some(false)
            || allowance.condition == Some(AllowanceCondition::Exhausted)
            || allowance_remaining_percent(allowance).is_some_and(|v| v <= 0.0)
            || allowance
                .remaining
                .as_ref()
                .is_some_and(|amount| amount.value <= 0.0 && amount.unit != "unknown")
        {
            allowance.forecast = ExhaustionForecast::default();
            continue;
        }
        let since = allowance
            .reset_at
            .zip(allowance.window_seconds)
            .map(|(reset_at, window_seconds)| {
                reset_at.saturating_sub(
                    i64::try_from(window_seconds)
                        .unwrap_or(i64::MAX)
                        .saturating_mul(1000),
                )
            })
            .unwrap_or_else(|| now.saturating_sub(SAMPLE_RETENTION_MILLIS));
        let samples = store
            .list_for_item(
                &snapshot.provider_id,
                &sample_key(identity, None, allowance),
                since,
            )
            .await?;
        allowance.forecast = forecast_allowance(allowance, &samples, now);
    }
    Ok(())
}

fn forecast_allowance(
    allowance: &Allowance,
    samples: &[AllowanceSample],
    now: i64,
) -> ExhaustionForecast {
    if let Some(reset_at) = allowance.reset_at {
        let Some(window_seconds) = allowance.window_seconds else {
            return ExhaustionForecast::default();
        };
        let window_start = reset_at.saturating_sub(
            i64::try_from(window_seconds)
                .unwrap_or(i64::MAX)
                .saturating_mul(1000),
        );
        let points = samples
            .iter()
            .filter(|sample| sample.sampled_at >= window_start)
            .filter_map(|sample| {
                sample_remaining_percent(sample).map(|remaining| (sample.sampled_at, remaining))
            })
            .collect::<Vec<_>>();
        let Some(line) = LinearTrend::from_points(&points) else {
            return ExhaustionForecast::default();
        };
        let projected = line.value_at(reset_at);
        if line.slope < 0.0 && projected <= 0.0 {
            let exhausts_at = line.zero_at().map(|value| value.round() as i64);
            if !exhausts_at.is_some_and(|t| t > now && t <= reset_at) {
                return ExhaustionForecast::default();
            }
            return ExhaustionForecast {
                status: ExhaustionForecastStatus::WillExhaust,
                projected_remaining_percent: Some(0.0),
                exhausts_at,
            };
        }
        return ExhaustionForecast {
            status: ExhaustionForecastStatus::NoRisk,
            projected_remaining_percent: Some(projected.clamp(0.0, 100.0)),
            exhausts_at: None,
        };
    }

    let Some(current_amount) = allowance.remaining.as_ref() else {
        return ExhaustionForecast::default();
    };
    let points = samples
        .iter()
        .filter(|sample| {
            sample.amount_unit.as_deref() == Some(current_amount.unit.as_str())
                && sample.currency.as_deref() == current_amount.currency.as_deref()
        })
        .filter_map(|sample| {
            sample
                .remaining_value
                .filter(|value| value.is_finite())
                .map(|remaining| (sample.sampled_at, remaining))
        })
        .collect::<Vec<_>>();
    let Some(line) = LinearTrend::from_points(&points) else {
        return ExhaustionForecast::default();
    };
    if current_amount.value <= 0.0 {
        return ExhaustionForecast::default();
    }
    if let Some(exhausts_at) = line.zero_at().map(|value| value.round() as i64) {
        if exhausts_at <= now {
            return ExhaustionForecast::default();
        }
        if exhausts_at <= now.saturating_add(7 * 86_400_000) {
            return ExhaustionForecast {
                status: ExhaustionForecastStatus::WillExhaust,
                projected_remaining_percent: None,
                exhausts_at: Some(exhausts_at),
            };
        }
    }
    ExhaustionForecast {
        status: ExhaustionForecastStatus::NoRisk,
        projected_remaining_percent: None,
        exhausts_at: None,
    }
}

fn sample_remaining_percent(sample: &AllowanceSample) -> Option<f64> {
    sample
        .used_percent
        .filter(|value| value.is_finite())
        .map(|used| 100.0 - used)
        .or_else(|| {
            sample
                .remaining_value
                .zip(sample.limit_value)
                .filter(|(remaining, limit)| {
                    remaining.is_finite() && limit.is_finite() && *limit > 0.0
                })
                .map(|(remaining, limit)| remaining / limit * 100.0)
        })
}

struct LinearTrend {
    origin: f64,
    intercept: f64,
    slope: f64,
}

impl LinearTrend {
    fn from_points(points: &[(i64, f64)]) -> Option<Self> {
        // 样本按时间升序；最后一次充值或窗口滚动之前的斜率不再适用。
        let start = points
            .windows(2)
            .rposition(|pair| pair[1].1 > pair[0].1)
            .map_or(0, |i| i + 1);
        let points = &points[start..];
        if points.len() < 2 {
            return None;
        }
        let first = points.iter().map(|(time, _)| *time).min()?;
        let last = points.iter().map(|(time, _)| *time).max()?;
        if last.saturating_sub(first) < MIN_FORECAST_SPAN_MILLIS {
            return None;
        }
        let origin = first as f64;
        let count = points.len() as f64;
        let mean_x = points
            .iter()
            .map(|(time, _)| *time as f64 - origin)
            .sum::<f64>()
            / count;
        let mean_y = points.iter().map(|(_, value)| *value).sum::<f64>() / count;
        let (numerator, denominator) =
            points
                .iter()
                .fold((0.0, 0.0), |(numerator, denominator), (time, value)| {
                    let centered_x = (*time as f64 - origin) - mean_x;
                    (
                        numerator + centered_x * (*value - mean_y),
                        denominator + centered_x * centered_x,
                    )
                });
        if denominator <= f64::EPSILON {
            return None;
        }
        let slope = numerator / denominator;
        Some(Self {
            origin,
            intercept: mean_y - slope * mean_x,
            slope,
        })
    }

    fn value_at(&self, timestamp: i64) -> f64 {
        self.intercept + self.slope * (timestamp as f64 - self.origin)
    }

    fn zero_at(&self) -> Option<f64> {
        (self.slope < 0.0).then_some(self.origin - self.intercept / self.slope)
    }
}

fn safe_error(category: ProviderAllowanceErrorCategory) -> ProviderAllowanceError {
    let message = match category {
        ProviderAllowanceErrorCategory::VisibilityDisabled => {
            "Quota visibility is not enabled upstream. This does not mean quota is exhausted or access is denied."
        }
        ProviderAllowanceErrorCategory::NoData => {
            "Upstream returned no displayable quota data. This does not mean quota is exhausted."
        }
        ProviderAllowanceErrorCategory::PermissionDenied => {
            "Upstream denied this allowance check; this does not mean the allowance is exhausted."
        }
        ProviderAllowanceErrorCategory::Authentication => {
            "Authentication failed. Reconnect this provider or update its credential."
        }
        ProviderAllowanceErrorCategory::VerificationRequired => {
            "Account verification is required before allowances can be fetched."
        }
        ProviderAllowanceErrorCategory::RateLimited => {
            "The allowance service is rate limited. Try again later."
        }
        ProviderAllowanceErrorCategory::Timeout => {
            "The allowance service timed out. Try again later."
        }
        ProviderAllowanceErrorCategory::UpstreamUnavailable => {
            "The allowance service is unavailable. Try again later."
        }
        ProviderAllowanceErrorCategory::InvalidResponse => {
            "The allowance service returned an unsupported response."
        }
    };
    ProviderAllowanceError {
        category,
        message: message.into(),
        verification: None,
    }
}

fn error_snapshot(provider: &Provider, error: ProviderAllowanceError) -> ProviderAllowanceSnapshot {
    ProviderAllowanceSnapshot {
        guard_supported: true,
        missing_guarded_keys: Vec::new(),
        suspension: None,
        account_hold: None,
        provider_id: provider.id.clone(),
        provider_name: provider.name.clone(),
        catalog_provider_id: provider_type_id(provider),
        channel: provider.channel.clone().unwrap_or_else(|| "default".into()),
        plan_label: None,
        account_label: None,
        billing: None,
        resets: None,
        status: ProviderAllowanceStatus::Error,
        fetched_at: None,
        allowances: Vec::new(),
        models: Vec::new(),
        error: Some(error),
    }
}

fn stale_or_error_snapshot(
    provider: &Provider,
    previous: Option<&ProviderAllowanceSnapshot>,
    error: ProviderAllowanceError,
) -> ProviderAllowanceSnapshot {
    let Some(previous) = previous.filter(|snapshot| snapshot.fetched_at.is_some()) else {
        return error_snapshot(provider, error);
    };
    ProviderAllowanceSnapshot {
        guard_supported: true,
        missing_guarded_keys: Vec::new(),
        suspension: None,
        account_hold: None,
        provider_id: provider.id.clone(),
        provider_name: provider.name.clone(),
        catalog_provider_id: provider_type_id(provider),
        channel: provider.channel.clone().unwrap_or_else(|| "default".into()),
        plan_label: previous.plan_label.clone(),
        account_label: previous.account_label.clone(),
        billing: previous.billing.clone(),
        resets: previous.resets.clone(),
        status: ProviderAllowanceStatus::Stale,
        fetched_at: previous.fetched_at.clone(),
        allowances: previous.allowances.clone(),
        models: previous.models.clone(),
        error: Some(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider_with(preset_key: Option<&str>, vendor: Option<&str>) -> Provider {
        Provider {
            id: "provider".into(),
            name: "Provider".into(),
            vendor: vendor.map(str::to_owned),
            protocol: "openai-compatible".into(),
            base_url: "http://localhost".into(),
            preset_key: preset_key.map(str::to_owned),
            channel: None,
            models_source: None,
            static_models: None,
            api_key: String::new(),
            adapter_credentials: "{}".into(),
            vendor_options: "{}".into(),
            auth_mode: "apikey".into(),
            proxy_mode: "none".into(),
            cost_basis: stravia_core::pricing::CostBasis::Usage,
            last_test_success: None,
            last_test_at: None,
            is_enabled: true,
            credential_status: "ok".into(),
            credential_invalid_at: None,
            revision: 0,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn allowance_diagnostics_require_exact_codes_and_consistent_facts() {
        use stravia_vendor_sdk::{ErrorKind, guest::allowance_failure as code};
        let classify = |kind, message: &str, status| {
            error_category(
                &stravia_vendor_runtime::RuntimeError::from_guest(kind, message.into(), status)
                    .into(),
            )
        };
        for message in [
            "unsupported",
            "ALLOWANCE_VISIBILITY_DISABLED: private",
            code::PERMISSION_DENIED,
        ] {
            assert_eq!(
                classify(ErrorKind::Unsupported, message, None),
                ProviderAllowanceErrorCategory::InvalidResponse
            );
        }
        assert_eq!(
            classify(
                ErrorKind::upstream_unknown(),
                code::PERMISSION_DENIED,
                Some(429)
            ),
            ProviderAllowanceErrorCategory::RateLimited
        );
        assert_eq!(
            classify(
                ErrorKind::upstream_unknown(),
                code::UNAUTHENTICATED,
                Some(401)
            ),
            ProviderAllowanceErrorCategory::Authentication
        );
        assert_eq!(
            classify(ErrorKind::Auth, code::VISIBILITY_DISABLED, None),
            ProviderAllowanceErrorCategory::Authentication
        );
    }

    #[test]
    fn provider_type_prefers_preset_then_vendor_and_never_blank() {
        let type_id = |preset, vendor| provider_type_id(&provider_with(preset, vendor));
        assert_eq!(type_id(Some("openai"), Some("openai-codex")), "openai");
        assert_eq!(type_id(None, Some("antigravity")), "antigravity");
        assert_eq!(type_id(Some("  "), Some(" antigravity ")), "antigravity");
        assert_eq!(type_id(None, None), "");
    }

    pub(super) fn cached_snapshot(status: ProviderAllowanceStatus) -> ProviderAllowanceSnapshot {
        ProviderAllowanceSnapshot {
            provider_id: "provider".into(),
            provider_name: "Provider".into(),
            catalog_provider_id: "catalog".into(),
            channel: "default".into(),
            plan_label: None,
            account_label: None,
            billing: None,
            resets: None,
            status,
            allowances: vec![map_allowance(sdk_item("USD")).expect("allowance")],
            models: Vec::new(),
            fetched_at: Some("2026-10-09T00:00:00Z".into()),
            error: None,
            guard_supported: true,
            missing_guarded_keys: Vec::new(),
            suspension: None,
            account_hold: None,
        }
    }

    #[tokio::test]
    async fn sample_recovery_requires_same_connection_scope_kind_and_balance_unit()
    -> anyhow::Result<()> {
        let store = AllowanceSampleStore::memory();
        let mut current = cached_snapshot(ProviderAllowanceStatus::Fresh);
        store.record_snapshot_at("first", &current, 100).await?;
        let samples = store.latest_snapshot("provider", 0).await?;
        current.allowances[0].remaining.as_mut().unwrap().value += 1.0;
        assert!(increased_since_samples("first", &current, &samples));
        assert!(!increased_since_samples("second", &current, &samples));
        let mut different = current.clone();
        different.allowances[0].remaining.as_mut().unwrap().unit = "other".into();
        assert!(!increased_since_samples("first", &different, &samples));
        let mut legacy = samples.clone();
        legacy[0].allowance_key = current.allowances[0].key.clone();
        assert!(!increased_since_samples("first", &current, &legacy));

        current.models.push(ModelAllowance {
            model: "model".into(),
            allowances: std::mem::take(&mut current.allowances),
        });
        assert!(!increased_since_samples("first", &current, &samples));
        current.models[0].allowances[0].used_percent = Some(100.0);
        store.record_snapshot_at("first", &current, 200).await?;
        let samples = store.latest_snapshot("provider", 0).await?;
        current.models[0].allowances[0].used_percent = Some(0.0);
        assert!(increased_since_samples("first", &current, &samples));
        current.models[0].allowances[0].kind = AllowanceKind::QuotaWindow;
        assert!(!increased_since_samples("first", &current, &samples));
        Ok(())
    }

    #[tokio::test]
    async fn rebind_while_reading_samples_cannot_resume_another_connection() -> anyhow::Result<()> {
        use stravia_core::db::models::UpsertOAuthCredential;
        use stravia_core::provider_models::{
            NewProviderModelRecord, ProviderModelMetadata, ProviderModelPresence,
            ProviderModelSelectionPolicy, ProviderModelSourceKind, SnapshotState,
        };
        use stravia_core::storage::{MemoryStorage, Storage};
        let storage = MemoryStorage::new(vec![provider_with(None, None)], vec![], vec![]);
        let providers = storage.providers();
        let bound = providers
            .bind_oauth("provider", 0, UpsertOAuthCredential::default())
            .await?;
        let oauth = storage.oauth_credentials().get("provider").await?.unwrap();
        storage
            .provider_models()
            .create(
                NewProviderModelRecord {
                    provider_id: "provider".into(),
                    model_id: "model".into(),
                    source_kind: ProviderModelSourceKind::Manual,
                    snapshot_state: SnapshotState::Unregistered,
                    source_metadata: None,
                    metadata_source_provider_id: None,
                    presence: ProviderModelPresence::Present,
                    selection_policy: ProviderModelSelectionPolicy::Auto,
                    metadata: ProviderModelMetadata::bare("model"),
                },
                None,
            )
            .await?;
        let now = chrono::Utc::now().timestamp_millis();
        providers
            .record_model_allowance_suspension("provider", "model", 1, now + 60000)
            .await?;
        let samples = AllowanceSampleStore::memory();
        let mut current = cached_snapshot(ProviderAllowanceStatus::Fresh);
        samples.record_snapshot_at("first", &current, now).await?;
        current.allowances[0].remaining.as_mut().unwrap().value += 1.0;
        let recovery = recovery::ModelRecovery {
            gateway: None,
            providers,
            samples: &samples,
            identity: "first",
            version: ProviderCredentialVersion {
                provider_revision: bound.revision,
                oauth_status_version: Some(oauth.status_version),
            },
            connection_id: Some(&oauth.connection_id),
        };
        let baselines = recovery::ResetBaselines::default();
        let AllowanceSampleStore::Memory(rows) = &samples else {
            unreachable!()
        };
        let gate = rows.write().await;
        let apply = recovery.apply(&baselines, None, &current, 2);
        tokio::pin!(apply);
        assert!(futures::poll!(&mut apply).is_pending());
        providers
            .bind_oauth("provider", bound.revision, UpsertOAuthCredential::default())
            .await?;
        drop(gate);
        apply.await;
        assert!(providers.model_allowance_suspensions().await?["provider"].contains_key("model"));
        Ok(())
    }

    #[test]
    fn sample_scope_ignores_name_and_save_timestamp_but_tracks_connection_configuration() {
        let mut provider = provider_with(None, None);
        let identity =
            |p: &Provider| provider_identity_with_oauth(sample_configuration_digest(p), None);
        let initial = identity(&provider);
        provider.updated_at = "2026-12-24T00:00:00Z".into();
        provider.revision += 1;
        assert_eq!(initial, identity(&provider));
        provider.name = "renamed".into();
        assert_eq!(initial, identity(&provider));
        provider.base_url = "https://other.example".into();
        assert_ne!(initial, identity(&provider));
    }

    #[tokio::test]
    async fn opaque_zero_does_not_override_a_recovered_fraction() -> anyhow::Result<()> {
        let mut item = sdk_item("USD");
        item.kind = "quota_window".into();
        item.remaining = Some(stravia_vendor_sdk::AllowanceAmount {
            value: "0".into(),
            unit: "unknown".into(),
            currency: None,
        });
        item.used_percent = Some("100".into());
        item.condition = Some("exhausted".into());
        let mut previous = cached_snapshot(ProviderAllowanceStatus::Fresh);
        previous.allowances = vec![map_allowance(item.clone())?];
        let store = AllowanceSampleStore::memory();
        store.record_snapshot_at("workspace", &previous, 1).await?;
        let rows = store.latest_snapshot("provider", 0).await?;
        let mut current = previous.clone();
        for (used, condition, expected) in [
            ("50", "normal", true),
            ("50", "exhausted", false),
            ("100", "normal", false),
        ] {
            item.used_percent = Some(used.into());
            item.condition = Some(condition.into());
            current.allowances = vec![map_allowance(item.clone())?];
            assert_eq!(allowance_increased(&previous, &current), expected);
            assert_eq!(
                increased_since_samples("workspace", &current, &rows),
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn weekly_exhaustion_vetoes_short_window_recovery() {
        let read = |used: &str, allowed: Option<bool>| {
            let response = serde_json::from_value(serde_json::json!({"allowances":[
                {"key":"5h","kind":"quota_window","label":"Session","used_percent":used,"upstream_allowed":allowed},
                {"key":"weekly","kind":"quota_window","label":"Week","used_percent":"100","upstream_allowed":allowed}
            ]})).unwrap();
            map_allowance_response(&provider_with(None, None), None, response).unwrap()
        };
        let previous = read("99", None);
        assert!(!allowance_increased(&previous, &read("0", None)));
        assert!(allowance_increased(&previous, &read("0", Some(true))));
    }

    #[test]
    fn reset_clock_drift_is_not_recovery_and_exhaustion_vetoes_an_increase() {
        let mut previous = cached_snapshot(ProviderAllowanceStatus::Fresh);
        let item = &mut previous.allowances[0];
        item.kind = AllowanceKind::QuotaWindow;
        item.remaining = None;
        item.used_percent = Some(0.0);
        let reset = 1_798_703_369_000;
        item.reset_at = Some(reset);
        let mut current = previous.clone();
        for drift in [1_000, 41 * 60_000, 7 * 86_400_000] {
            current.allowances[0].reset_at = Some(reset + drift);
            for used in [0.0, 1.0] {
                current.allowances[0].used_percent = Some(used);
                assert!(!allowance_increased(&previous, &current));
            }
        }
        previous.allowances[0].used_percent = Some(100.0);
        current.allowances[0].used_percent = Some(0.0);
        assert!(allowance_increased(&previous, &current));
        current.allowances[0].condition = Some(AllowanceCondition::Exhausted);
        assert!(!allowance_increased(&previous, &current));
    }

    #[test]
    fn allowance_increase_requires_a_comparable_last_good_reading() {
        let mut previous = cached_snapshot(ProviderAllowanceStatus::Stale);
        previous.allowances[0].kind = AllowanceKind::Balance;
        previous.allowances[0].remaining = Some(AllowanceAmount {
            value: 2.0,
            unit: "currency".into(),
            currency: Some("USD".into()),
        });
        previous.allowances[0].used_percent = None;
        previous.allowances[0].limit = None;
        let mut current = previous.clone();
        current.status = ProviderAllowanceStatus::Fresh;
        assert!(!allowance_increased(&previous, &current));
        let balance = current.allowances[0].remaining.as_mut().unwrap();
        balance.value = 1.0;
        assert!(!allowance_increased(&previous, &current));
        let balance = current.allowances[0].remaining.as_mut().unwrap();
        balance.value = 3.0;
        balance.currency = Some("EUR".into());
        assert!(!allowance_increased(&previous, &current));
        current.allowances[0].remaining.as_mut().unwrap().currency = Some("USD".into());
        assert!(allowance_increased(&previous, &current));
        current.status = ProviderAllowanceStatus::Stale;
        assert!(!allowance_increased(&previous, &current));

        current.status = ProviderAllowanceStatus::Fresh;
        current.allowances.clear();
        let mut quota = previous.allowances[0].clone();
        quota.kind = AllowanceKind::QuotaWindow;
        quota.used_percent = Some(80.0);
        previous.models = vec![ModelAllowance {
            model: "model".into(),
            allowances: vec![quota.clone()],
        }];
        quota.used_percent = Some(60.0);
        current.models = vec![ModelAllowance {
            model: "new-model".into(),
            allowances: vec![quota],
        }];
        assert!(!allowance_increased(&previous, &current));
        current.models[0].model = "model".into();
        assert!(allowance_increased(&previous, &current));
        previous.fetched_at = None;
        assert!(!allowance_increased(&previous, &current));
    }

    #[tokio::test]
    async fn only_manual_publication_debounces_repeated_clicks() {
        let state = ProviderAllowanceState::new(RuntimeCache::tinyufo(1024 * 1024));
        let snapshot = cached_snapshot(ProviderAllowanceStatus::Fresh);
        state
            .publish_snapshot("scope", snapshot.clone(), true)
            .await;
        let entry = state.cached("scope").await.unwrap();
        let published = entry.manual_at_millis.unwrap();
        assert!(entry.manual_refresh_is_recent(published + 999));
        assert!(!entry.manual_refresh_is_recent(published + 1000));
        state.cache_snapshot("scope", snapshot).await;
        assert!(
            !state
                .cached("scope")
                .await
                .unwrap()
                .manual_refresh_is_recent(published)
        );
    }

    #[tokio::test]
    async fn cached_snapshots_are_shared_and_isolated_by_provider_identity() {
        let state = ProviderAllowanceState::new(RuntimeCache::tinyufo(1024 * 1024));
        let clone = state.clone();
        let snapshot = cached_snapshot(ProviderAllowanceStatus::Fresh);
        state
            .cache_snapshot("old-identity-hash", snapshot.clone())
            .await;

        let cached = clone
            .cached("old-identity-hash")
            .await
            .expect("shared snapshot");
        assert_eq!(cached.snapshot, snapshot);
        assert!(clone.is_recently_sampled(&cached));
        assert!(clone.cached("new-credential-identity-hash").await.is_none());
        assert!(clone.cached("new-channel-identity-hash").await.is_none());
    }

    #[tokio::test]
    async fn failed_refresh_does_not_extend_last_good_retention() {
        let mut state = ProviderAllowanceState::new(RuntimeCache::tinyufo(1024 * 1024));
        let mut stale = cached_snapshot(ProviderAllowanceStatus::Fresh);
        state.cache_snapshot("identity-hash", stale.clone()).await;
        Arc::get_mut(&mut state.inner)
            .expect("sole state owner")
            .started_at = Instant::now() - SNAPSHOT_RETENTION - Duration::from_secs(1);
        stale.status = ProviderAllowanceStatus::Stale;
        stale.error = Some(safe_error(
            ProviderAllowanceErrorCategory::UpstreamUnavailable,
        ));
        state.cache_snapshot("identity-hash", stale).await;

        assert!(state.cached("identity-hash").await.is_none());
    }

    #[tokio::test]
    async fn repeated_failures_retain_values_only_until_original_success_expires() {
        let mut state = ProviderAllowanceState::new(RuntimeCache::tinyufo(1024 * 1024));
        let fresh = cached_snapshot(ProviderAllowanceStatus::Fresh);
        state.cache_snapshot("identity-hash", fresh.clone()).await;
        Arc::get_mut(&mut state.inner)
            .expect("sole state owner")
            .started_at = Instant::now() - SNAPSHOT_RETENTION / 2;
        let mut stale = fresh.clone();
        stale.status = ProviderAllowanceStatus::Stale;
        stale.error = Some(safe_error(
            ProviderAllowanceErrorCategory::UpstreamUnavailable,
        ));
        let first_failure = state.cache_snapshot("identity-hash", stale).await;
        assert_eq!(first_failure.allowances, fresh.allowances);
        assert_eq!(first_failure.fetched_at, fresh.fetched_at);
        assert!(state.cached("identity-hash").await.is_some());

        Arc::get_mut(&mut state.inner)
            .expect("sole state owner")
            .started_at = Instant::now() - SNAPSHOT_RETENTION - Duration::from_secs(1);
        assert!(state.cached("identity-hash").await.is_none());
        let expired = state
            .cache_snapshot("identity-hash", first_failure.clone())
            .await;
        assert_eq!(expired.status, ProviderAllowanceStatus::Error);
        assert!(expired.allowances.is_empty());
        assert!(expired.models.is_empty());
        assert!(expired.fetched_at.is_none());
        assert!(state.cached("identity-hash").await.is_none());

        // The previous read already expired, and the cache entry is now gone.
        // An in-flight failure holding that snapshot must not resurrect it.
        let later_failure = state.cache_snapshot("identity-hash", first_failure).await;
        assert_eq!(later_failure, expired);
        assert!(state.cached("identity-hash").await.is_none());

        state.cache_snapshot("identity-hash", fresh.clone()).await;
        let recovered = state.cached("identity-hash").await.expect("new success");
        assert_eq!(recovered.snapshot, fresh);
        assert!(state.is_recently_sampled(&recovered));
    }

    #[tokio::test]
    async fn stale_retention_cannot_cross_workspaces() {
        let state = ProviderAllowanceState::new(RuntimeCache::tinyufo(1024 * 1024));
        let fresh = cached_snapshot(ProviderAllowanceStatus::Fresh);
        state.cache_snapshot("first-workspace", fresh.clone()).await;
        let mut stale = fresh;
        stale.status = ProviderAllowanceStatus::Stale;
        let discarded = state.cache_snapshot("other-workspace", stale).await;
        assert_eq!(discarded.status, ProviderAllowanceStatus::Error);
        assert!(discarded.allowances.is_empty());
        assert!(state.cached("other-workspace").await.is_none());
    }

    #[test]
    fn oauth_identity_is_stable_across_token_refresh_and_changes_on_reauthorization() {
        let base_digest = || {
            let mut digest = Sha256::new();
            digest.update(b"provider-config");
            digest
        };
        let initial = OAuthCredential {
            provider_id: "provider-1".into(),
            connection_id: "conn-1".into(),
            driver_key: "antigravity".into(),
            scheme: "oauth_auth_code_pkce".into(),
            access_token: "access-1".into(),
            refresh_token: Some("refresh-1".into()),
            expires_at: Some("2026-12-05T10:00:00Z".into()),
            resource_url: Some("https://api.example.test".into()),
            subject_id: Some("sub-1".into()),
            scopes: r#"["openid"]"#.into(),
            meta: r#"{"access_token":"access-1","expires_in":3600}"#.into(),
            status: "connected".into(),
            status_version: 1,
            last_error: None,
            last_refresh_at: None,
            created_at: "2026-12-05T09:00:00Z".into(),
            updated_at: "2026-12-05T09:00:00Z".into(),
        };
        let refreshed = OAuthCredential {
            access_token: "access-2".into(),
            refresh_token: Some("refresh-2".into()),
            expires_at: Some("2026-12-05T11:00:00Z".into()),
            meta: r#"{"access_token":"access-2","refresh_token":"refresh-2","expires_in":3600}"#
                .into(),
            status_version: 3,
            last_refresh_at: Some("2026-12-05T10:00:00Z".into()),
            updated_at: "2026-12-05T10:00:00Z".into(),
            ..initial.clone()
        };
        let reauthorized = OAuthCredential {
            connection_id: "conn-2".into(),
            ..refreshed.clone()
        };
        let different_subject = OAuthCredential {
            subject_id: Some("sub-2".into()),
            ..initial.clone()
        };

        let initial_id = provider_identity_with_oauth(base_digest(), Some(&initial));
        let refreshed_id = provider_identity_with_oauth(base_digest(), Some(&refreshed));
        let reauthorized_id = provider_identity_with_oauth(base_digest(), Some(&reauthorized));
        let different_subject_id =
            provider_identity_with_oauth(base_digest(), Some(&different_subject));
        let disconnected_id = provider_identity_with_oauth(base_digest(), None);

        assert_eq!(
            initial_id, refreshed_id,
            "OAuth token/meta rotation on the same connection must keep the cache identity"
        );
        assert_ne!(initial_id, reauthorized_id);
        assert_ne!(initial_id, different_subject_id);
        assert_ne!(initial_id, disconnected_id);
    }

    #[tokio::test]
    async fn failed_refresh_keeps_last_good_values_but_is_not_recently_sampled() {
        let state = ProviderAllowanceState::new(RuntimeCache::tinyufo(1024 * 1024));
        let fresh = cached_snapshot(ProviderAllowanceStatus::Fresh);
        state.cache_snapshot("identity-hash", fresh.clone()).await;
        let mut stale = fresh.clone();
        stale.status = ProviderAllowanceStatus::Stale;
        stale.error = Some(safe_error(
            ProviderAllowanceErrorCategory::UpstreamUnavailable,
        ));
        state.cache_snapshot("identity-hash", stale.clone()).await;

        let cached = state
            .cached("identity-hash")
            .await
            .expect("stale snapshot retained");
        assert_eq!(cached.snapshot, stale);
        assert_eq!(cached.snapshot.allowances, fresh.allowances);
        assert_eq!(cached.snapshot.fetched_at, fresh.fetched_at);
        assert!(!state.is_recently_sampled(&cached));
        let encoded = serde_json::to_vec(cached.as_ref()).expect("cache wire value");
        let decoded: CacheEntry = serde_json::from_slice(&encoded).expect("cache wire round trip");
        assert_eq!(decoded.snapshot, stale);
        assert!(!state.is_recently_sampled(&decoded));
    }

    fn sdk_amount(value: &str, currency: Option<&str>) -> stravia_vendor_sdk::AllowanceAmount {
        stravia_vendor_sdk::AllowanceAmount {
            value: value.into(),
            unit: "currency".into(),
            currency: currency.map(str::to_owned),
        }
    }

    fn sdk_item(currency: &str) -> stravia_vendor_sdk::AllowanceItem {
        stravia_vendor_sdk::AllowanceItem {
            key: format!("balance_{}", currency.to_ascii_lowercase()),
            label: "Balance".into(),
            kind: "balance".into(),
            used: None,
            remaining: Some(sdk_amount("12.25", Some(currency))),
            limit: None,
            used_percent: None,
            window_seconds: None,
            upstream_allowed: None,
            resets_at_unix_ms: None,
            condition: Some("unknown".into()),
        }
    }

    #[test]
    fn sdk_allowances_keep_currency_and_unknown_state_distinct() {
        let cny = map_allowance(sdk_item("CNY")).expect("CNY allowance");
        let usd = map_allowance(sdk_item("USD")).expect("USD allowance");
        assert_eq!(
            cny.remaining
                .as_ref()
                .and_then(|amount| amount.currency.as_deref()),
            Some("CNY")
        );
        assert_eq!(
            usd.remaining
                .as_ref()
                .and_then(|amount| amount.currency.as_deref()),
            Some("USD")
        );
        assert_eq!(cny.condition, None);
        assert_eq!(usd.condition, None);
    }

    #[test]
    fn reset_timestamps_keep_only_real_positive_dates() {
        // Plugins have already normalized seconds/date strings to milliseconds at this seam.
        let sentinel_seconds = 253_402_214_400_i64;
        for raw in [
            0,
            -1,
            sentinel_seconds * 1000,
            253_402_214_400_000,
            253_402_300_799_999,
            i64::MAX,
        ] {
            let mut item = sdk_item("USD");
            item.resets_at_unix_ms = Some(raw);
            item.condition = Some("exhausted".into());
            item.remaining = Some(sdk_amount("0", Some("USD")));
            let allowance = map_allowance(item).expect("allowance");
            assert_eq!(allowance.reset_at, None, "raw timestamp: {raw}");
            assert_eq!(allowance.remaining.as_ref().expect("remaining").value, 0.0);
            assert_eq!(allowance.condition, Some(AllowanceCondition::Exhausted));
        }
        for raw in [1, 1_790_000_000_000, 253_402_214_399_999] {
            let mut item = sdk_item("USD");
            item.resets_at_unix_ms = Some(raw);
            assert_eq!(map_allowance(item).expect("allowance").reset_at, Some(raw));
        }
        assert_eq!(
            map_allowance(sdk_item("USD")).expect("allowance").reset_at,
            None
        );
    }

    #[tokio::test]
    async fn sentinel_reset_uses_non_reset_forecast_and_records_no_reset_timeline() {
        let first_at = 1_790_000_000_000;
        let second_at = first_at + MIN_FORECAST_SPAN_MILLIS;
        let mut item = sdk_item("USD");
        item.resets_at_unix_ms = Some(253_402_214_400_000);
        item.window_seconds = Some(24 * 60 * 60);
        item.remaining = Some(sdk_amount("20", Some("USD")));
        let mut snapshot = ProviderAllowanceSnapshot {
            guard_supported: true,
            missing_guarded_keys: Vec::new(),
            suspension: None,
            account_hold: None,
            provider_id: "provider".into(),
            provider_name: "Provider".into(),
            catalog_provider_id: "vendor".into(),
            channel: "default".into(),
            plan_label: None,
            account_label: None,
            billing: None,
            resets: None,
            status: ProviderAllowanceStatus::Fresh,
            allowances: vec![map_allowance(item).expect("allowance")],
            models: Vec::new(),
            fetched_at: None,
            error: None,
        };
        let store = AllowanceSampleStore::memory();
        store
            .record_snapshot_at("identity", &snapshot, first_at)
            .await
            .expect("first sample");
        snapshot.allowances[0]
            .remaining
            .as_mut()
            .expect("remaining")
            .value = 10.0;
        store
            .record_snapshot_at("identity", &snapshot, second_at)
            .await
            .expect("second sample");

        let samples = store
            .list_for_item(
                "provider",
                &sample_key("identity", None, &snapshot.allowances[0]),
                first_at,
            )
            .await
            .expect("samples");
        assert_eq!(samples.len(), 2);
        assert!(samples.iter().all(|sample| sample.reset_at.is_none()));

        apply_forecasts(&mut snapshot, "identity", &store, second_at)
            .await
            .expect("forecast");
        let forecast = &snapshot.allowances[0].forecast;
        assert_eq!(forecast.status, ExhaustionForecastStatus::WillExhaust);
        assert_eq!(forecast.projected_remaining_percent, None);
        assert_eq!(
            forecast.exhausts_at,
            Some(second_at + MIN_FORECAST_SPAN_MILLIS)
        );
        let mut slow = samples.clone();
        slow[0].remaining_value = Some(11.0);
        assert_eq!(
            forecast_allowance(&snapshot.allowances[0], &slow, second_at).status,
            ExhaustionForecastStatus::NoRisk
        );
        assert_eq!(
            forecast_allowance(
                &snapshot.allowances[0],
                &samples,
                second_at + MIN_FORECAST_SPAN_MILLIS
            )
            .status,
            ExhaustionForecastStatus::Unknown
        );
        for (offset, value) in [(1, -0.75), (2, 0.0), (3, 110.0)] {
            snapshot.allowances[0].remaining.as_mut().unwrap().value = value;
            store
                .record_snapshot_at("identity", &snapshot, second_at + offset)
                .await
                .unwrap();
            apply_forecasts(&mut snapshot, "identity", &store, second_at + offset)
                .await
                .unwrap();
            assert_eq!(
                snapshot.allowances[0].forecast,
                ExhaustionForecast::default()
            );
        }
    }

    #[test]
    fn one_allowance_cannot_merge_different_currencies() {
        let mut item = sdk_item("USD");
        item.used = Some(sdk_amount("1", Some("CNY")));
        assert!(map_allowance(item).is_err());
    }

    fn sdk_billing(
        kind: stravia_vendor_sdk::AllowanceBillingKind,
        period: Option<stravia_vendor_sdk::AllowanceBillingPeriod>,
        price: Option<(&str, &str)>,
    ) -> stravia_vendor_sdk::AllowanceBilling {
        stravia_vendor_sdk::AllowanceBilling {
            kind,
            period,
            price: price.map(
                |(amount, currency)| stravia_vendor_sdk::AllowanceBillingPrice {
                    amount: amount.into(),
                    currency: currency.into(),
                },
            ),
        }
    }

    #[test]
    fn subscription_billing_normalizes_amount_and_currency() {
        use stravia_vendor_sdk::{AllowanceBillingKind, AllowanceBillingPeriod};
        let billing = map_billing(sdk_billing(
            AllowanceBillingKind::Subscription,
            Some(AllowanceBillingPeriod::Month),
            Some((" 100.00 ", "usd")),
        ))
        .expect("billing");
        assert_eq!(billing.kind, ProviderAllowanceBillingKind::Subscription);
        assert_eq!(billing.period, Some(ProviderAllowanceBillingPeriod::Month));
        assert_eq!(
            billing.price,
            Some(ProviderAllowanceBillingPrice {
                amount: "100".into(),
                currency: "USD".into(),
            })
        );
    }

    #[test]
    fn subscription_billing_may_omit_the_price() {
        use stravia_vendor_sdk::{AllowanceBillingKind, AllowanceBillingPeriod};
        for period in [None, Some(AllowanceBillingPeriod::Year)] {
            let billing = map_billing(sdk_billing(
                AllowanceBillingKind::Subscription,
                period,
                None,
            ))
            .expect("billing");
            assert!(billing.price.is_none());
        }
    }

    #[test]
    fn billing_violating_cost_plan_rules_is_rejected() {
        use stravia_vendor_sdk::{AllowanceBillingKind, AllowanceBillingPeriod};
        let month = Some(AllowanceBillingPeriod::Month);
        for billing in [
            // 按量不带周期或价格
            sdk_billing(AllowanceBillingKind::Usage, month, None),
            sdk_billing(AllowanceBillingKind::Usage, None, Some(("1", "USD"))),
            // 价格必须带周期
            sdk_billing(
                AllowanceBillingKind::Subscription,
                None,
                Some(("20", "USD")),
            ),
            // 金额必须是正的十进制数
            sdk_billing(
                AllowanceBillingKind::Subscription,
                month,
                Some(("0", "USD")),
            ),
            sdk_billing(
                AllowanceBillingKind::Subscription,
                month,
                Some(("-5", "USD")),
            ),
            sdk_billing(
                AllowanceBillingKind::Subscription,
                month,
                Some(("free", "USD")),
            ),
            // 币种必须是三位字母代码
            sdk_billing(AllowanceBillingKind::Subscription, month, Some(("20", "$"))),
            sdk_billing(
                AllowanceBillingKind::Subscription,
                month,
                Some(("20", "US1")),
            ),
        ] {
            assert!(map_billing(billing.clone()).is_err(), "{billing:?}");
        }
    }

    #[test]
    fn usage_billing_maps_without_price() {
        use stravia_vendor_sdk::AllowanceBillingKind;
        let billing =
            map_billing(sdk_billing(AllowanceBillingKind::Usage, None, None)).expect("billing");
        assert_eq!(billing.kind, ProviderAllowanceBillingKind::Usage);
        assert!(billing.period.is_none() && billing.price.is_none());
    }

    #[test]
    fn verification_allowance_response_maps_to_error_or_stale_with_validated_urls() {
        use stravia_vendor_sdk::{
            AllowanceResponse, AllowanceVerification, AllowanceVerificationKind,
        };
        let provider = provider_with(None, Some("antigravity"));
        let response = AllowanceResponse {
            resets: None,
            reset_result: None,
            allowances: Vec::new(),
            models: Vec::new(),
            plan_label: Some("  Google AI Pro ".into()),
            account_label: Some(" user@example.test ".into()),
            billing: None,
            verification: Some(AllowanceVerification {
                kind: AllowanceVerificationKind::Verify,
                url: Some(" https://accounts.google.com/v3/signin/continue?plt=abc ".into()),
                learn_more_url: Some("https://support.google.com/accounts?p=al_alert".into()),
            }),
        };

        let snapshot = map_allowance_response(&provider, None, response.clone()).expect("mapped");
        assert_eq!(snapshot.status, ProviderAllowanceStatus::Error);
        assert_eq!(snapshot.account_label.as_deref(), Some("user@example.test"));
        assert_eq!(snapshot.plan_label.as_deref(), Some("Google AI Pro"));
        let error = snapshot.error.as_ref().expect("verification error");
        assert_eq!(
            error.category,
            ProviderAllowanceErrorCategory::VerificationRequired
        );
        assert_eq!(
            error.verification,
            Some(ProviderAllowanceVerification {
                kind: ProviderAllowanceVerificationKind::Verify,
                url: Some("https://accounts.google.com/v3/signin/continue?plt=abc".into()),
                learn_more_url: Some("https://support.google.com/accounts?p=al_alert".into()),
            })
        );

        // When a previous fresh snapshot exists, keep stale allowances alongside the verification error.
        let previous = cached_snapshot(ProviderAllowanceStatus::Fresh);
        let stale = map_allowance_response(&provider, Some(&previous), response).expect("stale");
        assert_eq!(stale.status, ProviderAllowanceStatus::Stale);
        assert_eq!(stale.allowances, previous.allowances);
        assert_eq!(stale.account_label.as_deref(), Some("user@example.test"));
        assert_eq!(
            stale.error.as_ref().map(|e| e.category),
            Some(ProviderAllowanceErrorCategory::VerificationRequired)
        );
    }

    #[test]
    fn verification_allowance_response_allows_missing_url_and_rejects_unsafe_urls() {
        use stravia_vendor_sdk::{
            AllowanceResponse, AllowanceVerification, AllowanceVerificationKind,
        };
        let provider = provider_with(None, Some("antigravity"));

        let missing_url = AllowanceResponse {
            resets: None,
            reset_result: None,
            allowances: Vec::new(),
            models: Vec::new(),
            plan_label: None,
            account_label: None,
            billing: None,
            verification: Some(AllowanceVerification {
                kind: AllowanceVerificationKind::Appeal,
                url: None,
                learn_more_url: None,
            }),
        };
        let mapped = map_allowance_response(&provider, None, missing_url).expect("appeal");
        assert_eq!(
            mapped
                .error
                .as_ref()
                .and_then(|e| e.verification.as_ref())
                .map(|v| (v.kind, v.url.as_deref())),
            Some((ProviderAllowanceVerificationKind::Appeal, None))
        );

        for bad_url in [
            "javascript:alert(1)",
            "ftp://accounts.google.com/verify",
            "https://user:pass@accounts.google.com/verify",
            "   ",
            "/relative/path",
        ] {
            let bad = AllowanceResponse {
                resets: None,
                reset_result: None,
                allowances: Vec::new(),
                models: Vec::new(),
                plan_label: None,
                account_label: None,
                billing: None,
                verification: Some(AllowanceVerification {
                    kind: AllowanceVerificationKind::Verify,
                    url: Some(bad_url.into()),
                    learn_more_url: None,
                }),
            };
            assert!(
                map_allowance_response(&provider, None, bad).is_err(),
                "expected rejection for {bad_url}"
            );
        }

        // Reject verification responses that also try to smuggle allowance items.
        let mixed = AllowanceResponse {
            resets: None,
            reset_result: None,
            allowances: vec![sdk_item("USD")],
            models: Vec::new(),
            plan_label: None,
            account_label: None,
            billing: None,
            verification: Some(AllowanceVerification {
                kind: AllowanceVerificationKind::Verify,
                url: Some("https://accounts.google.com/verify".into()),
                learn_more_url: None,
            }),
        };
        assert!(map_allowance_response(&provider, None, mixed).is_err());
    }
}
