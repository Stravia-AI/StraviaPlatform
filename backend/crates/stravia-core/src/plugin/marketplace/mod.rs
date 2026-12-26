//! Signed, administrator-trusted vendor plugin sources and marketplace.
mod automatic;
#[cfg(test)]
mod automatic_tests;
pub mod client;
mod install;
#[cfg(test)]
mod tests;
mod view;

pub use automatic::AutoUpdateStatus;
pub(crate) use automatic::AutomaticAuthorization;
pub(in crate::plugin) use automatic::PeriodicClaim;
pub(crate) use install::VerifiedInstall;
pub use install::{PreviewInstallRequest, Progress};
pub use view::{MarketplaceEntry, MarketplaceRelease, MarketplaceView};

use crate::{
    gateway::Gateway,
    plugin::{
        PluginStore,
        distribution::{self, CatalogRelease},
    },
};
use client::{MarketClient, MarketSession, Release, ReleaseAsset, Repository};
use futures::{StreamExt, stream};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::Semaphore;

const CATALOG: &str = "stravia-plugin-catalog.json";
const SIGNATURE: &str = "stravia-plugin-catalog.json.minisig";
const PUBLIC_KEY: &str = "stravia-plugin-catalog.pub";
pub const OFFICIAL_SOURCE_ID: &str = "1350654373";
const OFFICIAL_ID: u64 = 1350654373;
const PREVIEW_TTL: i64 = 15 * 60;
const MAX_CACHED_CATALOGS: usize = 100;
const MAX_CONCURRENT_CATALOG_FETCHES: usize = 8;
const MAX_CONCURRENT_SOURCE_REFRESHES: usize = 4;
pub(crate) const SUCCESS_CACHE_TTL_SECS: i64 = 60 * 60;
pub(crate) const FAILURE_RETRY_DELAY_SECS: i64 = 15 * 60;

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MarketError {
    pub code: String,
    pub message: String,
}
impl MarketError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}
impl std::fmt::Display for MarketError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for MarketError {}

pub(crate) fn admission_error(error: &stravia_vendor_runtime::LoadError) -> MarketError {
    use stravia_vendor_runtime::LoadError;
    let code = match error {
        LoadError::CompilationCache(_) | LoadError::DescriptorExecution(_) => "install_failed",
        _ => "host_incompatible",
    };
    MarketError::new(code, error.to_string())
}

/// Preserve actionable marketplace trust failures from the atomic install transaction.
pub fn confirm_error(error: &anyhow::Error) -> Option<MarketError> {
    use crate::plugin::store::PluginStorageError;
    match error.downcast_ref::<PluginStorageError>()? {
        PluginStorageError::KeyChanged => Some(MarketError::new(
            "key_changed",
            "Plugin source signing key has changed; re-trust is required",
        )),
        PluginStorageError::VersionConflict => Some(MarketError::new(
            "version_conflict",
            "This plugin version has conflicting content",
        )),
        _ => None,
    }
}
fn storage_error(error: impl std::fmt::Display) -> MarketError {
    MarketError::new("network", error.to_string())
}
fn source_write_error(error: anyhow::Error) -> MarketError {
    if error
        .downcast_ref::<crate::plugin::PluginStorageError>()
        .is_some_and(|e| matches!(e, crate::plugin::PluginStorageError::Changed))
    {
        MarketError::new("source_changed", "Plugin source changed.")
    } else {
        MarketError::new("unknown", "Source write failed.")
    }
}
fn committed() -> MarketError {
    MarketError::new("committed", "Source saved. Reload plugin sources.")
}
fn refresh_storage_error(error: anyhow::Error) -> MarketError {
    if matches!(
        error.downcast_ref::<crate::plugin::store::PluginStorageError>(),
        Some(crate::plugin::store::PluginStorageError::Changed)
    ) {
        MarketError::new("source_changed", "Plugin source changed during refresh")
    } else {
        storage_error(error)
    }
}
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PluginSourceSummary {
    pub id: String,
    pub repository_id: u64,
    pub repository: String,
    pub url: String,
    pub official: bool,
    pub public_key: String,
    pub fingerprint: String,
    pub trust_revision: i64,
    pub enabled: bool,
    pub include_prerelease: bool,
    /// 来源级自动更新开关，默认关闭；随 `source_json` 持久化，缺失即关闭。
    #[serde(default, skip_serializing_if = "is_false")]
    pub auto_update: bool,
    pub mirrored: Option<bool>,
    pub checked_at: Option<i64>,
    pub succeeded_at: Option<i64>,
    pub error: Option<MarketError>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub refreshing: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CachedCatalog {
    pub source_id: String,
    pub release_id: u64,
    pub release_tag: String,
    pub release_url: String,
    pub prerelease: bool,
    pub catalog: Vec<u8>,
    pub signature: String,
    #[serde(default)]
    pub catalog_asset_id: Option<u64>,
    #[serde(default)]
    pub signature_asset_id: Option<u64>,
    #[serde(default)]
    pub public_key_asset_id: Option<u64>,
    #[serde(default)]
    pub public_key_size: Option<u64>,
    #[serde(default)]
    pub catalog_updated_at: Option<String>,
    #[serde(default)]
    pub signature_updated_at: Option<String>,
    #[serde(default)]
    pub public_key_updated_at: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SourcePreview {
    pub preview_id: String,
    pub id: String,
    pub repository_id: u64,
    pub repository: String,
    pub url: String,
    pub public_key: String,
    pub fingerprint: String,
    pub mirrored: bool,
    pub releases: Vec<CatalogRelease>,
    pub previous_fingerprint: Option<String>,
}
struct PendingSource {
    session: String,
    expires: i64,
    preview: SourcePreview,
    target: Option<String>,
    trust_snapshot: Option<(i64, Option<String>)>,
}

pub struct PluginMarketplace {
    store: Arc<PluginStore>,
    client: MarketClient,
    preparations: Arc<Semaphore>,
    install_sessions: Mutex<HashMap<String, (String, i64)>>,
    previews: Mutex<HashMap<String, PendingSource>>,
    refresh_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    active_refreshes: Arc<Mutex<HashMap<String, usize>>>,
    automatic_work: Mutex<(bool, Option<String>)>,
    automatic_coordinator: tokio::sync::Mutex<()>,
    policy_updates: tokio::sync::Mutex<()>,
}

struct ActiveRefreshGuard {
    active: Arc<Mutex<HashMap<String, usize>>>,
    source_id: String,
}

impl ActiveRefreshGuard {
    fn acquire(active: &Arc<Mutex<HashMap<String, usize>>>, source_id: &str) -> Self {
        let mut guard = active.lock();
        *guard.entry(source_id.to_owned()).or_insert(0) += 1;
        Self {
            active: Arc::clone(active),
            source_id: source_id.to_owned(),
        }
    }
}

impl Drop for ActiveRefreshGuard {
    fn drop(&mut self) {
        let mut guard = self.active.lock();
        if let Some(count) = guard.get_mut(&self.source_id) {
            if *count <= 1 {
                guard.remove(&self.source_id);
            } else {
                *count -= 1;
            }
        }
    }
}

impl PluginMarketplace {
    pub fn new(store: Arc<PluginStore>, client: MarketClient) -> Self {
        Self {
            store,
            client,
            preparations: Arc::new(Semaphore::new(2)),
            install_sessions: Mutex::new(HashMap::new()),
            previews: Mutex::new(HashMap::new()),
            refresh_locks: Mutex::new(HashMap::new()),
            active_refreshes: Arc::new(Mutex::new(HashMap::new())),
            automatic_work: Mutex::new((false, None)),
            automatic_coordinator: tokio::sync::Mutex::new(()),
            policy_updates: tokio::sync::Mutex::new(()),
        }
    }

    pub fn is_source_refreshing(&self, source_id: &str) -> bool {
        self.active_refreshes
            .lock()
            .get(source_id)
            .copied()
            .unwrap_or(0)
            > 0
    }

    /// 异步触发单个源的后台刷新（遵循 `marketplace_background_refresh` 开关），不阻塞调用方。
    pub fn spawn_source_refresh(self: &Arc<Self>, gw: &Gateway, source_id: String) {
        if gw.config.marketplace_background_refresh {
            self.schedule_source_refresh(gw, source_id, None);
        }
    }

    fn schedule_source_refresh(
        self: &Arc<Self>,
        gw: &Gateway,
        source_id: String,
        batch: Option<String>,
    ) {
        let marketplace = Arc::clone(self);
        let cancel = gw.lifecycle.cancellation.clone();
        let gateway = gw.clone();
        gw.lifecycle.spawn(async move {
            tokio::select! {
                _ = cancel.cancelled() => {}
                result = marketplace.refresh_and_evaluate(&gateway, &source_id, batch) => {
                    if let Err(error) = result {
                        tracing::warn!(%source_id, code=%error.code, "Background plugin source refresh failed");
                    }
                }
            }
        });
    }

    async fn refresh_and_evaluate(
        &self,
        gw: &Gateway,
        id: &str,
        batch: Option<String>,
    ) -> Result<(), MarketError> {
        let source = match self.store.get_source(id).await {
            Ok(source) => source.filter(|s| s.enabled),
            Err(error) => {
                if let Some(batch) = batch {
                    self.fail_batch(&batch).await;
                }
                return Err(storage_error(error));
            }
        };
        let batch = match batch {
            Some(batch) => Some(batch),
            None => self.reserve_evaluation(source.as_slice()).await?,
        };
        let targets = source.into_iter().collect();
        self.refresh_sources(gw, targets, batch, None).await
    }

    pub async fn initialize_official(&self, include_prerelease: bool) -> Result<(), MarketError> {
        let id = OFFICIAL_ID.to_string();
        let existing = self.store.get_source(&id).await.map_err(storage_error)?;
        let expected = existing.clone();
        let key = include_str!("../../../assets/stravia-plugin-catalog.pub").trim();
        let fingerprint = distribution::public_key_fingerprint(key)
            .map_err(|e| MarketError::new("signature_invalid", e.to_string()))?;
        let mut source = existing.unwrap_or(PluginSourceSummary {
            id,
            repository_id: OFFICIAL_ID,
            repository: "Stravia-AI/StraviaPlatform".into(),
            url: "https://github.com/Stravia-AI/StraviaPlatform".into(),
            official: true,
            public_key: String::new(),
            fingerprint: String::new(),
            trust_revision: 1,
            enabled: true,
            include_prerelease,
            auto_update: false,
            mirrored: None,
            checked_at: None,
            succeeded_at: None,
            error: None,
            refreshing: false,
        });
        if expected.is_some() && source.fingerprint != fingerprint {
            source.trust_revision += 1;
            if source
                .error
                .as_ref()
                .is_some_and(|error| error.code == "key_changed")
            {
                source.error = None;
            }
        }
        if source.include_prerelease != include_prerelease {
            source.include_prerelease = include_prerelease;
            source.succeeded_at = None;
        }
        source.official = true;
        source.public_key = key.to_string();
        source.fingerprint = fingerprint;
        if source
            .error
            .as_ref()
            .is_some_and(|e| e.code == "source_not_configured")
        {
            source.error = None;
            source.enabled = true;
        }
        self.store
            .put_source(&source, expected.as_ref())
            .await
            .map_err(storage_error)
    }
    pub async fn sync_official_prerelease(
        &self,
        include_prerelease: bool,
    ) -> Result<(), MarketError> {
        let id = OFFICIAL_ID.to_string();
        for attempt in 0..3 {
            let Some(mut source) = self.store.get_source(&id).await.map_err(storage_error)? else {
                return Ok(());
            };
            if source.include_prerelease == include_prerelease {
                return Ok(());
            }
            let expected = source.clone();
            source.include_prerelease = include_prerelease;
            source.succeeded_at = None;
            match self.store.put_source(&source, Some(&expected)).await {
                Ok(()) => return Ok(()),
                Err(error) => {
                    let market_error = storage_error(error);
                    if market_error.code == "source_changed" && attempt < 2 {
                        continue;
                    }
                    return Err(market_error);
                }
            }
        }
        Ok(())
    }
    pub async fn list_sources(&self) -> Result<Vec<PluginSourceSummary>, MarketError> {
        let mut sources = self.store.list_sources().await.map_err(storage_error)?;
        for source in &mut sources {
            source.refreshing = self.is_source_refreshing(&source.id);
        }
        Ok(sources)
    }

    async fn fetch_preview(
        &self,
        url: &str,
        expected: Option<&str>,
        previous: Option<String>,
    ) -> Result<SourcePreview, MarketError> {
        let session = self.client.open_session().await?;
        let repo = session.resolve_repository(url).await?;
        let mut candidates = Vec::new();
        for page in 1..=10 {
            let releases = session.releases(&repo, page).await?;
            let last = releases.len() < 100;
            for release in releases.into_iter().filter(|r| !r.draft) {
                if release.assets.iter().any(|a| a.name == CATALOG) {
                    candidates.push(release);
                }
            }
            if last {
                break;
            }
        }
        let Some(first) = candidates.first() else {
            return Err(MarketError::new(
                "not_cataloged",
                format!(
                    "This repository has not published a plugin catalog: {}/releases",
                    repo.url
                ),
            ));
        };
        let first_key = session.asset(&repo, first, PUBLIC_KEY, 4096, None).await?;
        let first_key = String::from_utf8(first_key)
            .map_err(|e| MarketError::new("signature_invalid", e.to_string()))?;
        let fingerprint = distribution::public_key_fingerprint(&first_key)
            .map_err(|e| MarketError::new("signature_invalid", e.to_string()))?;
        if expected.is_some_and(|s| !s.trim().eq_ignore_ascii_case(&fingerprint)) {
            return Err(MarketError::new(
                "signature_invalid",
                "Public key fingerprint does not match the supplied fingerprint",
            ));
        }

        let (first_bytes, first_sig) = tokio::try_join!(
            session.asset(&repo, first, CATALOG, 256 * 1024, None),
            session.asset(&repo, first, SIGNATURE, 4096, None),
        )?;
        let first_sig = String::from_utf8(first_sig)
            .map_err(|e| MarketError::new("signature_invalid", e.to_string()))?;
        let first_catalog = distribution::verify_catalog(&first_bytes, &first_sig, &first_key)
            .map_err(|e| MarketError::new("signature_invalid", e.to_string()))?;
        if first_catalog.repository_id != repo.id || first_catalog.release_tag != first.tag {
            return Err(MarketError::new(
                "source_identity_changed",
                "Catalog repository or release does not match",
            ));
        }
        let mut all_releases = first_catalog.releases;
        let tail = candidates.into_iter().skip(1).collect::<Vec<_>>();
        let session_ref = &session;
        let repo_ref = &repo;
        let fingerprint_ref = &fingerprint;
        let mut fetched = stream::iter(tail)
            .map(|release| async move {
                fetch_preview_release(session_ref, repo_ref, release, fingerprint_ref).await
            })
            .buffered(MAX_CONCURRENT_CATALOG_FETCHES);
        while let Some(result) = fetched.next().await {
            if let Some(catalog_releases) = result? {
                if all_releases.len() + catalog_releases.len() > 1000 {
                    return Err(MarketError::new(
                        "resource_limit",
                        "Source preview contains too many releases",
                    ));
                }
                all_releases.extend(catalog_releases);
            }
        }
        drop(fetched);
        Ok(SourcePreview {
            preview_id: stravia_runtime_contract::identifier::new_type_id(
                stravia_runtime_contract::identifier::prefix::PLG,
            ),
            id: repo.id.to_string(),
            repository_id: repo.id,
            repository: repo.name,
            url: repo.url,
            public_key: first_key,
            fingerprint,
            mirrored: repo.mirrored,
            releases: all_releases,
            previous_fingerprint: previous,
        })
    }
    fn save_preview(
        &self,
        session: &str,
        target: Option<String>,
        trust_snapshot: Option<(i64, Option<String>)>,
        preview: SourcePreview,
    ) -> Result<SourcePreview, MarketError> {
        let mut pending = self.previews.lock();
        pending.retain(|_, p| p.expires > now());
        if pending.len() >= 16
            || serde_json::to_vec(&preview).map_err(storage_error)?.len() > 1024 * 1024
        {
            return Err(MarketError::new(
                "resource_limit",
                "Source preview capacity exceeded",
            ));
        }
        pending.insert(
            preview.preview_id.clone(),
            PendingSource {
                session: session.into(),
                expires: now() + PREVIEW_TTL,
                preview: preview.clone(),
                target,
                trust_snapshot,
            },
        );
        Ok(preview)
    }
    pub async fn source_preview(
        &self,
        session: &str,
        url: &str,
        fingerprint: Option<&str>,
    ) -> Result<SourcePreview, MarketError> {
        let preview = self.fetch_preview(url, fingerprint, None).await?;
        if self
            .store
            .get_source(&preview.id)
            .await
            .map_err(storage_error)?
            .is_some()
        {
            return Err(MarketError::new(
                "source_identity_changed",
                "Source already exists",
            ));
        }
        self.save_preview(session, None, None, preview)
    }
    pub async fn trust_preview(
        &self,
        session: &str,
        id: &str,
    ) -> Result<SourcePreview, MarketError> {
        let source = self
            .store
            .get_source(id)
            .await
            .map_err(storage_error)?
            .ok_or_else(|| MarketError::new("source_identity_changed", "Source not found"))?;
        if source.official {
            return Err(MarketError::new(
                "source_identity_changed",
                "Official source key can only change with the host",
            ));
        }
        let repo = self
            .client
            .resolve_existing_repository(&source.url, source.repository_id)
            .await?;
        let preview = self
            .fetch_preview(&repo.url, None, Some(source.fingerprint.clone()))
            .await?;
        if preview.repository_id != source.repository_id {
            return Err(MarketError::new(
                "source_identity_changed",
                "Repository identity changed",
            ));
        }
        let blocked = source
            .error
            .as_ref()
            .filter(|error| error.code == "key_changed")
            .map(|error| error.message.clone());
        self.save_preview(
            session,
            Some(id.into()),
            Some((source.trust_revision, blocked)),
            preview,
        )
    }
    async fn confirm_source(
        &self,
        session: &str,
        id: &str,
        target: Option<&str>,
    ) -> Result<PluginSourceSummary, MarketError> {
        let pending = {
            let mut previews = self.previews.lock();
            let p = previews
                .get(id)
                .ok_or_else(|| MarketError::new("preview_expired", "Source preview expired"))?;
            if p.session != session || p.expires <= now() || p.target.as_deref() != target {
                return Err(MarketError::new(
                    "preview_expired",
                    "Source preview expired or belongs to another session",
                ));
            }
            previews.remove(id).expect("preview exists")
        };
        let p = pending.preview;
        let verified = self
            .fetch_preview(&p.url, Some(&p.fingerprint), None)
            .await?;
        if verified.repository_id != p.repository_id {
            return Err(MarketError::new(
                "source_identity_changed",
                "Repository identity changed",
            ));
        }
        let existing = self.store.get_source(&p.id).await.map_err(storage_error)?;
        let expected = existing.clone();
        let source = if target.is_some() {
            let mut source = existing
                .ok_or_else(|| MarketError::new("source_identity_changed", "Source was removed"))?;
            let blocked = source
                .error
                .as_ref()
                .filter(|error| error.code == "key_changed")
                .map(|error| error.message.clone());
            if source.official
                || Some(source.fingerprint.as_str()) != p.previous_fingerprint.as_deref()
                || pending.trust_snapshot != Some((source.trust_revision, blocked))
            {
                return Err(MarketError::new(
                    "source_identity_changed",
                    "Source trust changed since preview",
                ));
            }
            source.public_key = p.public_key;
            source.fingerprint = p.fingerprint;
            source.trust_revision += 1;
            source.succeeded_at = None;
            source.error = None;
            source
        } else {
            if existing.is_some() {
                return Err(MarketError::new(
                    "source_identity_changed",
                    "Source already exists",
                ));
            }
            PluginSourceSummary {
                id: p.id,
                repository_id: p.repository_id,
                repository: p.repository,
                url: p.url,
                official: false,
                public_key: p.public_key,
                fingerprint: p.fingerprint,
                trust_revision: 1,
                enabled: true,
                include_prerelease: false,
                auto_update: false,
                mirrored: Some(p.mirrored),
                checked_at: None,
                succeeded_at: None,
                error: None,
                refreshing: false,
            }
        };
        self.store
            .put_source(&source, expected.as_ref())
            .await
            .map_err(source_write_error)?;
        if target.is_some() && source.enabled {
            if let Err(error) = self.refresh_source(source.clone()).await {
                tracing::warn!(source_id = %source.id, code=%error.code, "Failed to refresh re-trusted plugin source");
            }
            return self
                .store
                .get_source(&source.id)
                .await
                .map_err(|_| committed())?
                .ok_or_else(committed);
        }
        Ok(source)
    }
    pub async fn source_confirm(
        &self,
        session: &str,
        preview_id: &str,
    ) -> Result<PluginSourceSummary, MarketError> {
        self.confirm_source(session, preview_id, None).await
    }
    pub async fn trust_confirm(
        &self,
        session: &str,
        id: &str,
        preview_id: &str,
    ) -> Result<PluginSourceSummary, MarketError> {
        self.confirm_source(session, preview_id, Some(id)).await
    }
    /// 更新来源开关。写入「自动更新」时同一事务推进授权代际，再异步评估已有候选；
    /// 保留并发刷新结果；来源配置或信任已变则拒绝写入，此操作不添加来源或信任公钥。
    pub async fn patch_source(
        self: &Arc<Self>,
        gw: &Gateway,
        id: &str,
        enabled: Option<bool>,
        include_prerelease: Option<bool>,
        auto_update: Option<bool>,
    ) -> Result<PluginSourceSummary, MarketError> {
        let source = self
            .store
            .get_source(id)
            .await
            .map_err(storage_error)?
            .ok_or_else(|| MarketError::new("source_identity_changed", "Source not found"))?;
        if enabled == Some(true) && source.public_key.is_empty() {
            return Err(MarketError::new(
                "source_not_configured",
                "Official public key is not configured",
            ));
        }
        if source.official && include_prerelease.is_some() {
            return Err(MarketError::new(
                "invalid_request",
                "Official source prerelease setting follows the product update channel",
            ));
        }
        self.save_source_settings(gw, &source, enabled, include_prerelease, auto_update)
            .await
    }
    pub async fn delete_source(&self, id: &str) -> Result<(), MarketError> {
        let source = self
            .store
            .get_source(id)
            .await
            .map_err(storage_error)?
            .ok_or_else(|| MarketError::new("source_identity_changed", "Source not found"))?;
        if source.official {
            return Err(MarketError::new(
                "source_identity_changed",
                "Official source cannot be removed",
            ));
        }
        self.store
            .delete_source(id, &source)
            .await
            .map_err(source_write_error)
    }
    pub async fn refresh(
        &self,
        gw: &Gateway,
        id: Option<&str>,
    ) -> Result<MarketplaceView, MarketError> {
        let sources = self.store.list_sources().await.map_err(storage_error)?;
        if let Some(id) = id {
            let source = sources
                .iter()
                .find(|s| s.id == id)
                .ok_or_else(|| MarketError::new("source_identity_changed", "Source not found"))?;
            if !source.enabled {
                return Err(source
                    .error
                    .clone()
                    .unwrap_or_else(|| MarketError::new("source_disabled", "Source is disabled")));
            }
        }
        let targets = sources
            .into_iter()
            .filter(|s| s.enabled && id.is_none_or(|id| id == s.id))
            .collect::<Vec<_>>();
        let batch = self.reserve_evaluation(&targets).await?;
        self.refresh_sources(gw, targets, batch, None)
            .await
            .map_err(|_| MarketError::new("unknown", "Refresh failed."))?;
        self.view(gw).await.map_err(|_| committed())
    }

    pub async fn refresh_due(&self, gw: &Gateway) -> Result<(), MarketError> {
        let current = now();
        let targets = self.recover_evaluations(gw, current).await?;
        self.refresh_sources(gw, targets, None, Some(current)).await
    }

    async fn refresh_sources(
        &self,
        gw: &Gateway,
        targets: Vec<PluginSourceSummary>,
        batch: Option<String>,
        periodic: Option<i64>,
    ) -> Result<(), MarketError> {
        let mut failure = None;
        let mut claimed = Vec::new();
        let mut cleanup_error = None;
        let lease = batch.as_deref();
        let mut stream = stream::iter(targets)
            .map(|source| async move {
                let source_id = source.id.clone();
                let mut claim = periodic.map(|scanned_at| PeriodicClaim {
                    scanned_at,
                    clock: now,
                    batch: None,
                });
                let result = self
                    .refresh_source_with_batch(source, lease, claim.as_mut())
                    .await;
                (source_id, result, claim.and_then(|c| c.batch))
            })
            .buffered(MAX_CONCURRENT_SOURCE_REFRESHES);
        while let Some((source_id, result, owned)) = stream.next().await {
            if let Some(owned) = owned {
                if result.as_ref().is_err_and(|e| e.code == "source_changed") {
                    self.fail_batch(&owned).await;
                } else {
                    claimed.push(owned);
                }
            }
            if result.as_ref().is_err_and(|e| e.code == "source_changed") {
                if let Some(batch) = lease
                    && let Err(error) = self.discard_stale_source(gw, &source_id, batch).await
                {
                    cleanup_error.get_or_insert(error);
                }
                continue;
            }
            gw.vendor_plugins.clear_recovery_failures(&source_id);
            if let Err(error) = result {
                tracing::warn!(%source_id, code=%error.code, "Failed to refresh plugin source");
                failure.get_or_insert(error);
            }
        }
        drop(stream);
        if let Some(error) = cleanup_error {
            if let Some(batch) = lease {
                self.fail_batch(batch).await;
            }
            return Err(error);
        }
        self.evaluate_batch(gw, batch).await?;
        for owned in claimed {
            if let Err(error) = self.evaluate_batch(gw, Some(owned)).await {
                failure.get_or_insert(error);
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(())
    }

    async fn refresh_source(&self, source: PluginSourceSummary) -> Result<(), MarketError> {
        self.refresh_source_with_batch(source, None, None).await
    }

    async fn refresh_source_with_batch(
        &self,
        source: PluginSourceSummary,
        batch: Option<&str>,
        periodic: Option<&mut PeriodicClaim>,
    ) -> Result<(), MarketError> {
        let _active_guard = ActiveRefreshGuard::acquire(&self.active_refreshes, &source.id);
        let lock = {
            self.refresh_locks
                .lock()
                .entry(source.id.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;
        let token = self
            .store
            .begin_refresh_check(&source, batch, periodic)
            .await
            .map_err(refresh_storage_error)?;
        let checked = now();
        let result = self.fetch_catalogs(&source).await;
        match result {
            Ok((repo, catalogs, incomplete)) => {
                if let Err(e) = self
                    .store
                    .replace_catalogs(
                        &source.id,
                        &source,
                        token,
                        checked,
                        &catalogs,
                        incomplete,
                        repo.mirrored,
                    )
                    .await
                {
                    let error = refresh_storage_error(e);
                    if error.code == "source_changed" {
                        return Err(error);
                    }
                    self.store
                        .record_source_check(
                            &source.id,
                            source.trust_revision,
                            token,
                            checked,
                            Some(repo.mirrored),
                            Some(&error),
                        )
                        .await
                        .map_err(refresh_storage_error)?;
                    return Err(error);
                } else if let Some(current) = self
                    .store
                    .get_source(&source.id)
                    .await
                    .map_err(refresh_storage_error)?
                    && current.trust_revision == source.trust_revision
                    && (current.repository != repo.name || current.url != repo.url)
                {
                    let mut renamed = current.clone();
                    renamed.repository = repo.name;
                    renamed.url = repo.url;
                    self.store
                        .put_source(&renamed, Some(&current))
                        .await
                        .map_err(refresh_storage_error)?;
                }
            }
            Err(error) => {
                if error.code == "source_changed" {
                    return Err(error);
                }
                tracing::warn!(source_id = %source.id, code=%error.code, "Plugin source refresh failed");
                self.store
                    .record_source_check(
                        &source.id,
                        source.trust_revision,
                        token,
                        checked,
                        None,
                        Some(&error),
                    )
                    .await
                    .map_err(refresh_storage_error)?;
            }
        }
        Ok(())
    }
    async fn fetch_catalogs(
        &self,
        source: &PluginSourceSummary,
    ) -> Result<(Repository, Vec<CachedCatalog>, bool), MarketError> {
        let session = self.client.open_session().await?;
        let repo = session
            .resolve_existing_repository(&source.url, source.repository_id)
            .await?;
        if repo.id != source.repository_id {
            return Err(MarketError::new(
                "source_identity_changed",
                "Repository identity changed",
            ));
        }

        let existing_by_id: HashMap<u64, CachedCatalog> = self
            .store
            .list_catalogs(&source.id)
            .await
            .map_err(storage_error)?
            .into_iter()
            .map(|catalog| (catalog.release_id, catalog))
            .collect();

        let mut candidates = Vec::new();
        let mut incomplete = false;
        'pages: for page in 1..=10 {
            let releases = session.releases(&repo, page).await?;
            let count = releases.len();
            for release in releases
                .into_iter()
                .filter(|r| !r.draft && (source.include_prerelease || !r.prerelease))
            {
                if !release.assets.iter().any(|a| a.name == CATALOG) {
                    continue;
                }
                if candidates.len() >= MAX_CACHED_CATALOGS {
                    incomplete = true;
                    break 'pages;
                }
                candidates.push(release);
            }
            if count < 100 {
                break;
            }
            if page == 10 {
                incomplete = true;
            }
        }

        let Some(first_release) = candidates.first() else {
            return Err(MarketError::new(
                "not_cataloged",
                format!("No plugin catalogs published: {}/releases", repo.url),
            ));
        };

        // 始终向网络校验最新一个 catalog release 的公钥，确保密钥轮换不会被增量缓存掩盖。
        let first_key = session
            .asset(&repo, first_release, PUBLIC_KEY, 4096, None)
            .await?;
        let first_key = String::from_utf8(first_key)
            .map_err(|e| MarketError::new("signature_invalid", e.to_string()))?;
        let first_fingerprint = distribution::public_key_fingerprint(&first_key)
            .map_err(|e| MarketError::new("signature_invalid", e.to_string()))?;
        if first_fingerprint != source.fingerprint {
            self.store
                .mark_source_key_changed(
                    &source.id,
                    source.trust_revision,
                    &source.fingerprint,
                    &first_fingerprint,
                )
                .await
                .map_err(refresh_storage_error)?;
            return Err(MarketError::new(
                "key_changed",
                format!(
                    "Publisher key changed: {} -> {}",
                    source.fingerprint, first_fingerprint
                ),
            ));
        }

        enum CandidateWork {
            Reused(ResolvedCatalog),
            Fetch {
                release: Release,
                key_verified: bool,
            },
        }

        let work = candidates
            .into_iter()
            .enumerate()
            .map(|(index, release)| {
                if let Some(resolved) = try_reuse_cached_catalog(source, &release, &existing_by_id)
                {
                    CandidateWork::Reused(resolved)
                } else {
                    CandidateWork::Fetch {
                        release,
                        key_verified: index == 0,
                    }
                }
            })
            .collect::<Vec<_>>();

        let session_ref = &session;
        let repo_ref = &repo;
        let mut results = stream::iter(work)
            .map(|item| async move {
                match item {
                    CandidateWork::Reused(resolved) => Ok(Some(resolved)),
                    CandidateWork::Fetch {
                        release,
                        key_verified,
                    } => {
                        fetch_catalog_release(session_ref, repo_ref, source, release, key_verified)
                            .await
                    }
                }
            })
            .buffered(MAX_CONCURRENT_CATALOG_FETCHES);

        let mut catalogs = Vec::new();
        let mut seen_digests = Vec::new();
        let mut seen_tuples = HashSet::new();
        while let Some(item) = results.next().await {
            if let Some((cached, digests)) = item? {
                for tuple in digests {
                    if seen_tuples.insert(tuple.clone()) {
                        seen_digests.push(tuple);
                    }
                }
                catalogs.push(*cached);
            }
        }
        drop(results);

        self.store
            .record_seen_digests(&source.id, &seen_digests)
            .await
            .map_err(storage_error)?;

        Ok((repo, catalogs, incomplete))
    }
}

pub(crate) fn source_is_due(source: &PluginSourceSummary, current_ts: i64) -> bool {
    if !source.enabled {
        return false;
    }
    if source
        .error
        .as_ref()
        .is_some_and(|error| error.code == "key_changed")
    {
        return false;
    }
    let stale_success = source
        .succeeded_at
        .is_none_or(|t| current_ts.saturating_sub(t) >= SUCCESS_CACHE_TTL_SECS);
    let past_failure_backoff = source.error.is_none()
        || source
            .checked_at
            .is_none_or(|t| current_ts.saturating_sub(t) >= FAILURE_RETRY_DELAY_SECS);
    stale_success && past_failure_backoff
}

fn unique_asset<'a>(release: &'a Release, name: &str) -> Option<&'a ReleaseAsset> {
    let mut matching = release.assets.iter().filter(|a| a.name == name);
    let asset = matching.next()?;
    if matching.next().is_some() {
        return None;
    }
    Some(asset)
}

fn asset_within_limit(release: &Release, name: &str, limit: usize) -> bool {
    unique_asset(release, name).is_some_and(|asset| asset.size <= limit as u64)
}

type SeenDigest = (String, String, String);
type ResolvedCatalog = (Box<CachedCatalog>, Vec<SeenDigest>);

fn try_reuse_cached_catalog(
    source: &PluginSourceSummary,
    release: &Release,
    existing_by_id: &HashMap<u64, CachedCatalog>,
) -> Option<ResolvedCatalog> {
    let cached = existing_by_id.get(&release.id)?;
    if cached.release_tag != release.tag || cached.prerelease != release.prerelease {
        return None;
    }
    let catalog_asset = unique_asset(release, CATALOG)?;
    let sig_asset = unique_asset(release, SIGNATURE)?;
    let key_asset = unique_asset(release, PUBLIC_KEY)?;
    if catalog_asset.id == 0 || sig_asset.id == 0 || key_asset.id == 0 {
        return None;
    }
    if catalog_asset.size > 256 * 1024 || sig_asset.size > 4096 || key_asset.size > 4096 {
        return None;
    }
    if cached.catalog_asset_id != Some(catalog_asset.id)
        || cached.signature_asset_id != Some(sig_asset.id)
        || cached.public_key_asset_id != Some(key_asset.id)
        || cached.catalog.len() as u64 != catalog_asset.size
        || cached.signature.len() as u64 != sig_asset.size
        || cached.public_key_size != Some(key_asset.size)
        || cached.catalog_updated_at != catalog_asset.updated_at
        || cached.signature_updated_at != sig_asset.updated_at
        || cached.public_key_updated_at != key_asset.updated_at
    {
        return None;
    }
    let verified =
        distribution::verify_catalog(&cached.catalog, &cached.signature, &source.public_key)
            .ok()?;
    if verified.repository_id != source.repository_id || verified.release_tag != release.tag {
        return None;
    }
    let digests = verified
        .releases
        .iter()
        .map(|item| {
            (
                item.vendor_id.clone(),
                item.version.clone(),
                item.component.sha256.clone(),
            )
        })
        .collect();
    let mut reused = cached.clone();
    reused.release_url = release.url.clone();
    Some((Box::new(reused), digests))
}

async fn fetch_catalog_release(
    session: &MarketSession<'_>,
    repo: &Repository,
    source: &PluginSourceSummary,
    release: Release,
    key_verified: bool,
) -> Result<Option<ResolvedCatalog>, MarketError> {
    let (bytes, sig_bytes) = if key_verified {
        tokio::try_join!(
            session.asset(repo, &release, CATALOG, 256 * 1024, None),
            session.asset(repo, &release, SIGNATURE, 4096, None),
        )?
    } else if asset_within_limit(&release, PUBLIC_KEY, 4096)
        && asset_within_limit(&release, CATALOG, 256 * 1024)
        && asset_within_limit(&release, SIGNATURE, 4096)
    {
        let (key_bytes, catalog_bytes, sig_bytes) = tokio::try_join!(
            session.asset(repo, &release, PUBLIC_KEY, 4096, None),
            session.asset(repo, &release, CATALOG, 256 * 1024, None),
            session.asset(repo, &release, SIGNATURE, 4096, None),
        )?;
        let key = String::from_utf8(key_bytes)
            .map_err(|e| MarketError::new("signature_invalid", e.to_string()))?;
        let fingerprint = distribution::public_key_fingerprint(&key)
            .map_err(|e| MarketError::new("signature_invalid", e.to_string()))?;
        if fingerprint != source.fingerprint {
            return Ok(None);
        }
        (catalog_bytes, sig_bytes)
    } else {
        let key_bytes = session
            .asset(repo, &release, PUBLIC_KEY, 4096, None)
            .await?;
        let key = String::from_utf8(key_bytes)
            .map_err(|e| MarketError::new("signature_invalid", e.to_string()))?;
        let fingerprint = distribution::public_key_fingerprint(&key)
            .map_err(|e| MarketError::new("signature_invalid", e.to_string()))?;
        if fingerprint != source.fingerprint {
            return Ok(None);
        }
        tokio::try_join!(
            session.asset(repo, &release, CATALOG, 256 * 1024, None),
            session.asset(repo, &release, SIGNATURE, 4096, None),
        )?
    };

    let sig = String::from_utf8(sig_bytes)
        .map_err(|e| MarketError::new("signature_invalid", e.to_string()))?;
    let catalog = distribution::verify_catalog(&bytes, &sig, &source.public_key)
        .map_err(|e| MarketError::new("signature_invalid", e.to_string()))?;
    if catalog.repository_id != source.repository_id || catalog.release_tag != release.tag {
        return Err(MarketError::new(
            "source_identity_changed",
            "Catalog identity mismatch",
        ));
    }

    let digests = catalog
        .releases
        .iter()
        .map(|item| {
            (
                item.vendor_id.clone(),
                item.version.clone(),
                item.component.sha256.clone(),
            )
        })
        .collect();
    let catalog_asset_id = unique_asset(&release, CATALOG).map(|a| a.id);
    let catalog_updated_at = unique_asset(&release, CATALOG).and_then(|a| a.updated_at.clone());
    let signature_asset_id = unique_asset(&release, SIGNATURE).map(|a| a.id);
    let signature_updated_at = unique_asset(&release, SIGNATURE).and_then(|a| a.updated_at.clone());
    let public_key_asset_id = unique_asset(&release, PUBLIC_KEY).map(|a| a.id);
    let public_key_size = unique_asset(&release, PUBLIC_KEY).map(|a| a.size);
    let public_key_updated_at =
        unique_asset(&release, PUBLIC_KEY).and_then(|a| a.updated_at.clone());

    Ok(Some((
        Box::new(CachedCatalog {
            source_id: source.id.clone(),
            release_id: release.id,
            release_tag: release.tag,
            release_url: release.url,
            prerelease: release.prerelease,
            catalog: bytes,
            signature: sig,
            catalog_asset_id,
            signature_asset_id,
            public_key_asset_id,
            public_key_size,
            catalog_updated_at,
            signature_updated_at,
            public_key_updated_at,
        }),
        digests,
    )))
}

async fn fetch_preview_release(
    session: &MarketSession<'_>,
    repo: &Repository,
    release: Release,
    expected_fingerprint: &str,
) -> Result<Option<Vec<CatalogRelease>>, MarketError> {
    let (key, bytes, sig_bytes) = if asset_within_limit(&release, PUBLIC_KEY, 4096)
        && asset_within_limit(&release, CATALOG, 256 * 1024)
        && asset_within_limit(&release, SIGNATURE, 4096)
    {
        let (key_bytes, catalog_bytes, sig_bytes) = tokio::try_join!(
            session.asset(repo, &release, PUBLIC_KEY, 4096, None),
            session.asset(repo, &release, CATALOG, 256 * 1024, None),
            session.asset(repo, &release, SIGNATURE, 4096, None),
        )?;
        let key = String::from_utf8(key_bytes)
            .map_err(|e| MarketError::new("signature_invalid", e.to_string()))?;
        let fingerprint = distribution::public_key_fingerprint(&key)
            .map_err(|e| MarketError::new("signature_invalid", e.to_string()))?;
        if fingerprint != expected_fingerprint {
            return Ok(None);
        }
        (key, catalog_bytes, sig_bytes)
    } else {
        let key_bytes = session
            .asset(repo, &release, PUBLIC_KEY, 4096, None)
            .await?;
        let key = String::from_utf8(key_bytes)
            .map_err(|e| MarketError::new("signature_invalid", e.to_string()))?;
        let fingerprint = distribution::public_key_fingerprint(&key)
            .map_err(|e| MarketError::new("signature_invalid", e.to_string()))?;
        if fingerprint != expected_fingerprint {
            return Ok(None);
        }
        let (catalog_bytes, sig_bytes) = tokio::try_join!(
            session.asset(repo, &release, CATALOG, 256 * 1024, None),
            session.asset(repo, &release, SIGNATURE, 4096, None),
        )?;
        (key, catalog_bytes, sig_bytes)
    };
    let sig = String::from_utf8(sig_bytes)
        .map_err(|e| MarketError::new("signature_invalid", e.to_string()))?;
    let catalog = distribution::verify_catalog(&bytes, &sig, &key)
        .map_err(|e| MarketError::new("signature_invalid", e.to_string()))?;
    if catalog.repository_id != repo.id || catalog.release_tag != release.tag {
        return Err(MarketError::new(
            "source_identity_changed",
            "Catalog repository or release does not match",
        ));
    }
    Ok(Some(catalog.releases))
}
