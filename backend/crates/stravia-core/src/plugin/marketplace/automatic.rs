use std::sync::Arc;

use semver::Version;
use serde::{Deserialize, Serialize};

use super::{MarketError, PluginMarketplace, PluginSourceSummary, PreviewInstallRequest};
use crate::{
    Gateway,
    plugin::{
        PluginSource, PluginSummary,
        store::{EvaluationCommitUnknown, FAILED_BATCH, InstalledPlugin, batch_key, status_key},
        types::PluginInstallOrigin,
    },
};

/// 自动更新授权代际：任一插件来源的「自动更新」开关写入都会推进，使准备中的任务失效。
const REVISION_KEY: &str = "vendor_plugin_auto_update_revision";
const COMPLETE: &str = "done";
// 租约覆盖一次后台检查间隔。旧裸 UUID 没有可验证的租期，由升级后的首轮扫描接管。
pub(super) const BATCH_LEASE_SECS: i64 = 15 * 60;

fn new_batch(refresh: bool) -> String {
    batch_at(refresh, super::now())
}

fn batch_at(refresh: bool, started: i64) -> String {
    let phase = if refresh { "refresh" } else { "evaluate" };
    format!("{phase}:{started}:{}", uuid::Uuid::new_v4())
}

/// 扫描时间只用于复核目录是否到期。每个来源进入安装门锁后独立起租。
pub(in crate::plugin) struct PeriodicClaim {
    pub scanned_at: i64,
    pub clock: fn() -> i64,
    pub batch: Option<String>,
}

impl PeriodicClaim {
    pub(in crate::plugin) fn acquire(&mut self, leases: &[Option<String>]) -> anyhow::Result<()> {
        let current = (self.clock)();
        anyhow::ensure!(
            leases
                .iter()
                .flatten()
                .all(|value| !lease_active(value, current)),
            crate::plugin::store::PluginStorageError::Changed
        );
        self.batch = Some(batch_at(true, current));
        Ok(())
    }
}

pub(in crate::plugin) fn lease_active(batch: &str, now: i64) -> bool {
    const CLOCK_SKEW_SECS: i64 = 5 * 60;
    let mut parts = batch.split(':');
    let (Some("refresh" | "evaluate"), Some(timestamp), Some(id), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    timestamp.bytes().all(|b| b.is_ascii_digit())
        && timestamp.parse::<i64>().is_ok_and(|started| {
            (-CLOCK_SKEW_SECS..BATCH_LEASE_SECS).contains(&now.saturating_sub(started))
        })
        && id.len() == 36
        && uuid::Uuid::try_parse(id).is_ok()
}

/// 该来源的开关当前是否开启；未登记或已移除的来源不参与自动更新。
fn auto_update_enabled(sources: &[PluginSourceSummary], source_id: &str) -> bool {
    sources
        .iter()
        .any(|source| source.id == source_id && source.auto_update)
}

/// 可从安装版本与目标版本判断恢复动作的最近一次后台更新结果。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AutoUpdateStatus {
    pub vendor_id: String,
    pub source_id: String,
    pub installed_version: String,
    pub target_version: Option<String>,
    pub state: String,
    pub reason: Option<MarketError>,
}

#[derive(Serialize, Deserialize)]
struct SavedAutoUpdateStatus<Revision, Status> {
    revision: Revision,
    status: Status,
}

/// 准备前捕获的持续授权；提交时代际必须未变，安装来源仍启用且开关仍开启。
pub(crate) struct AutomaticAuthorization {
    pub revision: String,
    pub batch: String,
    pub include_prerelease: bool,
}

impl MarketError {
    pub(in crate::plugin) fn automatic_state(&self) -> &'static str {
        match self.code.as_str() {
            "retired_channel_in_use" | "data_reset_required" | "network_permission_expansion" => {
                "manual_required"
            }
            "host_incompatible" | "incompatible" => "host_incompatible",
            _ => "failed",
        }
    }
}

impl PluginMarketplace {
    pub(crate) async fn policy_guard(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.policy_updates.lock().await
    }

    /// 授权代次只跟随自动更新开关。评估批次独立标识，预发布渠道变动不授予新权限。
    pub(super) async fn save_source_settings(
        self: &Arc<Self>,
        gw: &Gateway,
        expected: &PluginSourceSummary,
        enabled: Option<bool>,
        include_prerelease: Option<bool>,
        auto_update: Option<bool>,
    ) -> Result<PluginSourceSummary, MarketError> {
        let refresh = gw.config.marketplace_background_refresh
            && enabled.unwrap_or(expected.enabled)
            && (expected.succeeded_at.is_none() || include_prerelease.is_some());
        let batch = (refresh || auto_update.is_some()).then(|| new_batch(refresh));
        let _guard = self.policy_guard().await;
        let result = self
            .store
            .patch_source_settings(
                expected,
                enabled,
                include_prerelease,
                auto_update,
                batch.as_deref(),
            )
            .await;
        let (source, persisted) = match result {
            Ok(result) => result,
            Err(error) if error.is::<EvaluationCommitUnknown>() => {
                if let Some(batch) = batch {
                    self.fail_batch(&batch).await;
                }
                return Err(super::source_write_error(error));
            }
            Err(error) if error.is::<crate::plugin::PluginStorageError>() => {
                return Err(super::source_write_error(error));
            }
            Err(error) => return Err(super::storage_error(error)),
        };
        if auto_update.is_some()
            && !persisted
            && gw
                .storage
                .settings()
                .increment_u64(REVISION_KEY)
                .await
                .is_err()
        {
            if let Some(batch) = batch {
                self.fail_batch(&batch).await;
            }
            return Err(super::committed());
        }
        if refresh {
            self.schedule_source_refresh(gw, source.id.clone(), batch);
        } else if let Some(batch) = batch {
            self.spawn_automatic_evaluation(gw, batch);
        }
        Ok(source)
    }

    /// 读取授权代际；调用方须已持有管理器锁，该锁不可重入。
    async fn authorization_revision(&self, gw: &Gateway) -> anyhow::Result<String> {
        Ok(match self.store.get_automatic_revision().await? {
            Some(revision) => revision,
            None => gw
                .storage
                .settings()
                .get(REVISION_KEY)
                .await?
                .unwrap_or_else(|| "0".into()),
        })
    }

    /// 在管理器锁内读取授权代际。
    async fn authorization_snapshot(&self, gw: &Gateway) -> anyhow::Result<String> {
        let _guard = self.policy_guard().await;
        self.authorization_revision(gw).await
    }

    async fn evaluation_current(&self, gw: &Gateway, revision: &str) -> Result<bool, MarketError> {
        let current = self
            .authorization_snapshot(gw)
            .await
            .map_err(super::storage_error)?;
        Ok(current == revision)
    }

    /// 调用方在整个提交期间持有管理器锁（`policy_guard`），此处只读代际。
    pub(crate) async fn validate_automatic(
        &self,
        gw: &Gateway,
        origin: &PluginInstallOrigin,
        authorization: &AutomaticAuthorization,
    ) -> Result<(), MarketError> {
        let revision = self
            .authorization_revision(gw)
            .await
            .map_err(super::storage_error)?;
        if revision != authorization.revision {
            return Err(MarketError::new(
                "policy_changed",
                "Automatic update authorization changed; prepare the update again",
            ));
        }
        self.validate_automatic_source(
            &origin.source_id,
            origin.repository_id,
            origin.trust_revision,
            &origin.public_key_fingerprint,
            authorization.include_prerelease,
        )
        .await
    }

    async fn validate_automatic_source(
        &self,
        source_id: &str,
        repository_id: u64,
        trust_revision: i64,
        fingerprint: &str,
        include_prerelease: bool,
    ) -> Result<(), MarketError> {
        let source = self
            .store
            .get_source(source_id)
            .await
            .map_err(super::storage_error)?
            .ok_or_else(|| MarketError::new("source_disabled", "Plugin source no longer exists"))?;
        if !source.enabled {
            return Err(MarketError::new(
                "source_disabled",
                "Plugin source is disabled",
            ));
        }
        if !source.auto_update {
            return Err(MarketError::new(
                "policy_changed",
                "Automatic update is off for this plugin source",
            ));
        }
        if source.repository_id != repository_id
            || source.trust_revision != trust_revision
            || source.fingerprint != fingerprint
            || source.include_prerelease != include_prerelease
        {
            return Err(MarketError::new(
                "source_changed",
                "Plugin source trust or release channel changed",
            ));
        }
        if let Some(error) = source.error {
            return Err(error);
        }
        Ok(())
    }

    /// 只合并无需等待目录刷新的授权重评；刷新中的安装由原刷新任务接管。
    fn spawn_automatic_evaluation(self: &Arc<Self>, gw: &Gateway, batch: String) {
        let mut work = self.automatic_work.lock();
        work.1 = Some(batch);
        if work.0 {
            return;
        }
        work.0 = true;
        drop(work);
        let marketplace = Arc::clone(self);
        let gateway = gw.clone();
        gw.lifecycle.spawn(async move {
            loop {
                let batch = {
                    let mut work = marketplace.automatic_work.lock();
                    let Some(batch) = work.1.take() else { work.0 = false; return; };
                    batch
                };
                tokio::select! {
                    _ = gateway.lifecycle.cancellation.cancelled() => {
                        *marketplace.automatic_work.lock() = (false, None);
                        return;
                    }
                    result = marketplace.evaluate_batch(&gateway, Some(batch)) => {
                        if result.is_err() { tracing::warn!( "Automatic vendor plugin update evaluation failed"); }
                    }
                }
            }
        });
    }

    /// 共享批次独立于上次可展示的终态。手动安装没有批次，不能从缺少状态推断有任务。
    pub(super) async fn auto_update_statuses(
        &self,
        gw: &Gateway,
        sources: &[PluginSourceSummary],
    ) -> Result<(Vec<AutoUpdateStatus>, Vec<String>), MarketError> {
        let mut statuses = Vec::new();
        let mut pending = Vec::new();
        if !sources.iter().any(|source| source.auto_update) {
            return Ok((statuses, pending));
        }
        let revision = self
            .authorization_snapshot(gw)
            .await
            .map_err(super::storage_error)?;
        for plugin in self
            .store
            .evaluation_snapshots()
            .await
            .map_err(super::storage_error)?
        {
            let origin: PluginInstallOrigin =
                serde_json::from_str(&plugin.origin).map_err(super::storage_error)?;
            if !auto_update_enabled(sources, &origin.source_id) {
                continue;
            }
            match plugin.batch.as_deref() {
                Some(FAILED_BATCH) => {
                    // 失败可能恰好发生在读取或写入状态时，不再依赖那条旧记录。
                    statuses.push(AutoUpdateStatus {
                        vendor_id: plugin.vendor_id,
                        installed_version: plugin.version,
                        source_id: origin.source_id,
                        target_version: None,
                        state: "failed".into(),
                        reason: Some(MarketError::new(
                            "network",
                            "Automatic evaluation failed. Refresh to try again.",
                        )),
                    });
                    continue;
                }
                Some(COMPLETE) | None => {}
                Some(_) => pending.push(plugin.vendor_id),
            }
            let saved = plugin
                .status
                .as_deref()
                .map(serde_json::from_str::<SavedAutoUpdateStatus<String, AutoUpdateStatus>>)
                .transpose()
                .map_err(super::storage_error)?
                .filter(|saved| {
                    saved.status.installed_version == plugin.version
                        && saved.status.source_id == origin.source_id
                });
            let Some(saved) = saved else {
                continue;
            };
            if saved.revision != revision && saved.status.state == "preparing" {
                continue;
            }
            statuses.push(saved.status);
        }
        statuses.sort_by(|a, b| a.vendor_id.cmp(&b.vendor_id));
        pending.sort_unstable();
        Ok((statuses, pending))
    }

    /// 同一事务核对安装所属批次并写结果。批次已被替代或被卸载清除时绝不插入。
    pub(super) async fn save_automatic_status(
        &self,
        gw: &Gateway,
        status: &AutoUpdateStatus,
        revision: &str,
        batch: &str,
    ) -> Result<bool, MarketError> {
        let value = serde_json::to_string(&SavedAutoUpdateStatus { revision, status })
            .map_err(super::storage_error)?;
        let next = if status.state == "preparing" {
            batch
        } else {
            COMPLETE
        };
        gw.storage
            .settings()
            .compare_and_set(
                &batch_key(&status.vendor_id),
                Some(batch),
                next,
                Some((&status_key(&status.vendor_id), Some(&value))),
            )
            .await
            .map_err(super::storage_error)
    }

    /// 刷新开始前确定成员，避免旧刷新晚返回时认领新安装或覆盖较新的来源设置批次。
    pub(super) async fn reserve_evaluation(
        &self,
        sources: &[PluginSourceSummary],
    ) -> Result<Option<String>, MarketError> {
        let targets: Vec<_> = sources
            .iter()
            .filter(|s| s.auto_update)
            .map(|s| s.id.as_str())
            .collect();
        if targets.is_empty() {
            return Ok(None);
        }
        let batch = new_batch(true);
        if let Err(error) = self.store.enqueue_evaluation(&batch, &targets).await {
            if error.is::<EvaluationCommitUnknown>() {
                self.fail_batch(&batch).await;
                return Err(MarketError::new(
                    "unknown",
                    "Automatic evaluation commit was not acknowledged.",
                ));
            }
            return Err(super::storage_error(error));
        }
        Ok(Some(batch))
    }

    /// 安装可能已被重装或另一实例接管。只对快照中的精确批次值做 CAS，不能按来源整批清除。
    pub(super) async fn recover_evaluations(
        &self,
        gw: &Gateway,
        scanned_at: i64,
    ) -> Result<Vec<PluginSourceSummary>, MarketError> {
        // 先读批次再读来源，不能拿旧的停用状态清理另一节点刚启用的批次。
        let snapshots = self
            .store
            .evaluation_snapshots()
            .await
            .map_err(super::storage_error)?;
        let sources = self
            .store
            .list_sources()
            .await
            .map_err(super::storage_error)?;
        let mut active = std::collections::HashSet::new();
        let mut orphans = Vec::new();
        for plugin in snapshots {
            let Some(old) = plugin
                .batch
                .filter(|b| !matches!(b.as_str(), COMPLETE | FAILED_BATCH))
            else {
                continue;
            };
            let origin: PluginInstallOrigin =
                serde_json::from_str(&plugin.origin).map_err(super::storage_error)?;
            let eligible = sources.iter().find(|s| {
                s.id == origin.source_id
                    && s.repository_id == origin.repository_id
                    && s.enabled
                    && s.auto_update
                    && !s.error.as_ref().is_some_and(|e| e.code == "key_changed")
            });
            if eligible.is_some() && lease_active(&old, super::now()) {
                active.insert(origin.source_id);
            } else {
                orphans.push((plugin.vendor_id, old, eligible));
            }
        }
        let mut recovered = None;
        for (vendor, old, source) in orphans {
            // 目录到期则直接交接刷新租约，中间不能暴露已解锁的终态。
            let next = match source {
                None => FAILED_BATCH,
                Some(s) if active.contains(&s.id) => continue,
                // 同一来源的全部到期成员由 begin_refresh_check 与检查代次原子认领。
                Some(s) if super::source_is_due(s, scanned_at) => continue,
                Some(_) => recovered.get_or_insert_with(|| new_batch(false)).as_str(),
            };
            if let Err(error) = gw
                .storage
                .settings()
                .compare_and_set(
                    &batch_key(&vendor),
                    Some(&old),
                    next,
                    Some((&status_key(&vendor), None)),
                )
                .await
            {
                if let Some(batch) = recovered {
                    self.fail_batch(&batch).await;
                }
                return Err(super::storage_error(error));
            }
        }
        self.evaluate_batch(gw, recovered).await?;
        let targets: Vec<_> = sources
            .into_iter()
            .filter(|s| super::source_is_due(s, scanned_at) && !active.contains(&s.id))
            .collect();
        Ok(targets)
    }

    /// 目录快照失效时，只撤销本次刷新仍持有的本源成员。其他来源继续评估。
    pub(super) async fn discard_stale_source(
        &self,
        gw: &Gateway,
        source_id: &str,
        batch: &str,
    ) -> Result<(), MarketError> {
        for plugin in self
            .store
            .evaluation_snapshots()
            .await
            .map_err(super::storage_error)?
        {
            if plugin.batch.as_deref() != Some(batch) {
                continue;
            }
            let origin: PluginInstallOrigin =
                serde_json::from_str(&plugin.origin).map_err(super::storage_error)?;
            if origin.source_id == source_id {
                gw.storage
                    .settings()
                    .compare_and_set(
                        &batch_key(&plugin.vendor_id),
                        Some(batch),
                        FAILED_BATCH,
                        Some((&status_key(&plugin.vendor_id), None)),
                    )
                    .await
                    .map_err(super::storage_error)?;
            }
        }
        Ok(())
    }

    pub(super) async fn fail_batch(&self, batch: &str) {
        if let Err(error) = self.store.fail_evaluation(batch).await {
            tracing::warn!(%error, "Failed to close automatic evaluation; refresh required");
        }
    }

    pub(super) async fn evaluate_batch(
        &self,
        gw: &Gateway,
        batch: Option<String>,
    ) -> Result<(), MarketError> {
        let Some(batch) = batch else {
            return Ok(());
        };
        let _coordinator = self.automatic_coordinator.lock().await;
        // 目录已落地后才解除刷新依赖。此后再取授权快照：若开关写入更晚，
        // 它可重新分派 evaluate 批次；若写入更早，本轮直接使用新代次。
        let batch = if batch.starts_with("refresh:") {
            let next = new_batch(false);
            if let Err(error) = self.store.begin_evaluation(&batch, &next).await {
                self.fail_batch(&batch).await;
                self.fail_batch(&next).await;
                return Err(super::storage_error(error));
            }
            next
        } else {
            batch
        };
        let result = self.run_batch(gw, &batch).await;
        if result.is_err() {
            self.fail_batch(&batch).await;
        }
        result
    }

    async fn run_batch(&self, gw: &Gateway, batch: &str) -> Result<(), MarketError> {
        let revision = self
            .authorization_snapshot(gw)
            .await
            .map_err(super::storage_error)?;
        gw.vendor_plugins
            .synchronize(gw)
            .await
            .map_err(super::storage_error)?;
        let view = self.view(gw).await?;
        let installed = gw
            .vendor_plugins
            .list(gw)
            .await
            .map_err(super::storage_error)?;
        let mut failure = None;
        for plugin in installed {
            if !self.evaluation_current(gw, &revision).await? {
                self.fail_batch(batch).await;
                return Ok(());
            }
            let Some(origin) = plugin
                .origin
                .as_ref()
                .filter(|_| plugin.source == PluginSource::Marketplace)
            else {
                continue;
            };
            // 只有安装来源的开关开启才参与：其余安装不写状态，也不触发下载。
            if !auto_update_enabled(&view.sources, &origin.source_id) {
                continue;
            }
            if gw
                .storage
                .settings()
                .get(&batch_key(&plugin.vendor_id))
                .await
                .map_err(super::storage_error)?
                .as_deref()
                != Some(batch)
            {
                continue;
            }
            let mut status = AutoUpdateStatus {
                vendor_id: plugin.vendor_id.clone(),
                source_id: origin.source_id.clone(),
                installed_version: plugin.version.clone(),
                target_version: None,
                state: "up_to_date".into(),
                reason: None,
            };
            let result = self
                .evaluate_plugin(gw, &view, &plugin, origin, (&revision, batch), &mut status)
                .await;
            if let Err(error) = result {
                if error.code == "policy_changed" {
                    self.fail_batch(batch).await;
                    return Ok(());
                }
                status.state = error.automatic_state().into();
                status.reason = Some(error);
            }
            // 一个来源或安装失败不冻结其他 Vendor 的维护。
            if let Err(error) = self
                .save_automatic_status(gw, &status, &revision, batch)
                .await
            {
                tracing::warn!(vendor_id = %plugin.vendor_id, code=%error.code, "Failed to save automatic plugin update status");
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }

    async fn evaluate_plugin(
        &self,
        gw: &Gateway,
        view: &super::MarketplaceView,
        plugin: &PluginSummary,
        origin: &PluginInstallOrigin,
        (revision, batch): (&str, &str),
        status: &mut AutoUpdateStatus,
    ) -> Result<(), MarketError> {
        let source = view
            .sources
            .iter()
            .find(|source| {
                source.id == origin.source_id && source.repository_id == origin.repository_id
            })
            .ok_or_else(|| {
                MarketError::new(
                    "source_disabled",
                    "Installed plugin source is no longer registered",
                )
            })?;
        if !source.enabled {
            return Err(MarketError::new(
                "source_disabled",
                "Installed plugin source is disabled",
            ));
        }
        if let Some(error) = &source.error {
            return Err(error.clone());
        }
        let Some(entry) = view
            .entries
            .iter()
            .find(|entry| entry.vendor_id == plugin.vendor_id && entry.source_id == source.id)
        else {
            return Ok(());
        };
        let installed = Version::parse(&plugin.version).map_err(super::storage_error)?;
        let authorization = AutomaticAuthorization {
            revision: revision.to_owned(),
            batch: batch.to_owned(),
            include_prerelease: source.include_prerelease,
        };
        let mut blocked = None;
        for release in entry.releases.iter().filter(|release| {
            Version::parse(&release.catalog.version)
                .is_ok_and(|version| version.cmp_precedence(&installed).is_gt())
        }) {
            if !self.evaluation_current(gw, revision).await? {
                return Err(MarketError::new(
                    "policy_changed",
                    "Automatic update authorization changed; prepare the update again",
                ));
            }
            self.validate_automatic_source(
                &source.id,
                source.repository_id,
                source.trust_revision,
                &source.fingerprint,
                source.include_prerelease,
            )
            .await?;
            status.target_version = Some(release.catalog.version.clone());
            let result = if release.conflict {
                Err(MarketError::new(
                    "version_conflict",
                    "This plugin version has conflicting content",
                ))
            } else if !release.compatible {
                Err(MarketError::new(
                    "host_incompatible",
                    release.incompatibility.clone().unwrap_or_default(),
                ))
            } else if let Some(error) = gw
                .vendor_plugins
                .runtime
                .cached_rejection(&release.catalog.component.sha256)
            {
                Err(super::admission_error(&error))
            } else {
                status.state = "preparing".into();
                if !self
                    .save_automatic_status(gw, status, revision, batch)
                    .await?
                {
                    return Err(MarketError::new(
                        "source_changed",
                        "Automatic evaluation was superseded",
                    ));
                }
                match self
                    .verified_install(
                        gw,
                        PreviewInstallRequest {
                            source_id: source.id.clone(),
                            release_id: release.release_id,
                            vendor_id: plugin.vendor_id.clone(),
                            version: release.catalog.version.clone(),
                            catalog_sha256: release.catalog_sha256.clone(),
                        },
                        None,
                    )
                    .await
                {
                    Ok(verified) => {
                        gw.vendor_plugins
                            .install_automatic(gw, verified, &authorization)
                            .await
                    }
                    Err(error) => Err(error),
                }
            };
            match result {
                Ok(installed) => {
                    status.installed_version = installed.version;
                    if let Some((version, error)) = blocked {
                        status.target_version = Some(version);
                        return Err(error);
                    }
                    status.target_version = None;
                    status.state = "up_to_date".into();
                    status.reason = None;
                    return Ok(());
                }
                Err(error)
                    if matches!(
                        error.code.as_str(),
                        "policy_changed" | "source_changed" | "source_disabled" | "key_changed"
                    ) =>
                {
                    return Err(error);
                }
                Err(error) => {
                    // ABI 或护栏阻塞不遮蔽较低但仍严格高于当前版本的合格候选。
                    if blocked.is_none() {
                        blocked = Some((release.catalog.version.clone(), error));
                    }
                }
            }
        }
        if let Some((version, error)) = blocked {
            status.target_version = Some(version);
            return Err(error);
        }
        Ok(())
    }

    /// 节点只补齐已提交安装的精确产物；不选择同名最新版，不改写安装记录。
    /// 来源移除、信任变化、完整性失败均返回明确失败，由调用方发布 unavailable。
    pub(crate) async fn recover_component(
        &self,
        _gw: &Gateway,
        record: &InstalledPlugin,
    ) -> Result<bytes::Bytes, MarketError> {
        if record.source != PluginSource::Marketplace.as_str() {
            return Err(MarketError::new(
                "artifact_unavailable",
                "Installed plugin artifact is not available on this node",
            ));
        }
        let origin = crate::plugin::store::parse_install_origin(record)
            .map_err(super::storage_error)?
            .ok_or_else(|| {
                MarketError::new("artifact_unavailable", "Installed plugin origin is missing")
            })?;
        let source = self
            .store
            .get_source(&origin.source_id)
            .await
            .map_err(super::storage_error)?
            .filter(|source| source.enabled && source.repository_id == origin.repository_id)
            .ok_or_else(|| {
                MarketError::new("source_disabled", "Installed plugin source is unavailable")
            })?;
        // 缺包节点也检查当前公钥；历史安装快照不能授权换钥。
        self.refresh_source(source.clone()).await?;
        let current = self
            .store
            .get_source(&origin.source_id)
            .await
            .map_err(super::storage_error)?
            .ok_or_else(|| {
                MarketError::new("source_disabled", "Installed plugin source was removed")
            })?;
        if let Some(error) = current.error {
            return Err(error);
        }
        if !current.enabled {
            return Err(MarketError::new(
                "source_disabled",
                "Installed plugin source was disabled",
            ));
        }
        if current.fingerprint != origin.public_key_fingerprint
            || current.trust_revision != source.trust_revision
        {
            return Err(MarketError::new(
                "key_changed",
                "Installed origin signing key is no longer trusted",
            ));
        }
        let permit = Arc::clone(&self.preparations)
            .acquire_owned()
            .await
            .map_err(super::storage_error)?;
        let http = self.client.open_session().await?;
        let repository = http
            .resolve_existing_repository(&source.url, origin.repository_id)
            .await?;
        let (catalog, signature) = tokio::try_join!(
            http.pinned_asset(
                &repository,
                &origin.release_tag,
                super::CATALOG,
                256 * 1024,
                None
            ),
            http.pinned_asset(
                &repository,
                &origin.release_tag,
                super::SIGNATURE,
                4096,
                None
            ),
        )?;
        if super::install::digest(&catalog) != origin.catalog_sha256 {
            return Err(MarketError::new(
                "artifact_corrupt",
                "Historical catalog digest does not match installed origin",
            ));
        }
        let signature = std::str::from_utf8(&signature).map_err(super::storage_error)?;
        let catalog =
            crate::plugin::distribution::verify_catalog(&catalog, signature, &current.public_key)
                .map_err(|error| MarketError::new("signature_invalid", error.to_string()))?;
        if catalog.repository_id != origin.repository_id
            || catalog.release_tag != origin.release_tag
        {
            return Err(MarketError::new(
                "source_identity_changed",
                "Historical catalog identity does not match installed origin",
            ));
        }
        let release = catalog
            .releases
            .into_iter()
            .find(|release| {
                release.vendor_id == record.vendor_id
                    && release.version == record.version
                    && release.component.sha256 == record.digest
                    && release.artifact.sha256 == origin.artifact_sha256
            })
            .ok_or_else(|| {
                MarketError::new(
                    "artifact_corrupt",
                    "Historical catalog does not contain the committed component",
                )
            })?;
        let artifact = http
            .pinned_asset(
                &repository,
                &origin.release_tag,
                &release.artifact.filename,
                usize::try_from(release.artifact.size).map_err(super::storage_error)?,
                None,
            )
            .await?;
        if artifact.len() as u64 != release.artifact.size
            || super::install::digest(&artifact) != origin.artifact_sha256
        {
            return Err(MarketError::new(
                "artifact_corrupt",
                "Recovered artifact does not match installed origin",
            ));
        }
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            crate::plugin::distribution::decode_component(&artifact, Some(&release.component))
                .map(bytes::Bytes::from)
        })
        .await
        .map_err(super::storage_error)?
        .map_err(|error| MarketError::new("artifact_corrupt", error.to_string()))
    }
}
