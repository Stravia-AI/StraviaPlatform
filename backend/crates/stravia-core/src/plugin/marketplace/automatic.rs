use std::sync::Arc;

use semver::Version;
use serde::{Deserialize, Serialize};

use super::{MarketError, PluginMarketplace, PluginSourceSummary, PreviewInstallRequest};
use crate::{
    Gateway,
    plugin::{PluginSource, PluginSummary, store::InstalledPlugin, types::PluginInstallOrigin},
};

/// 自动更新授权代际：任一插件来源的「自动更新」开关写入都会推进，使准备中的任务失效。
const REVISION_KEY: &str = "vendor_plugin_auto_update_revision";
const STATUS_PREFIX: &str = "vendor_plugin_auto_update_status:";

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

    /// 写入来源开关并推进授权代际（值未变化也推进），再异步评估已有候选。
    /// 持久后端在同一事务内完成；内存存储在管理器锁内依次写入。失败不报告成功。
    pub(super) async fn set_source_auto_update(
        self: &Arc<Self>,
        gw: &Gateway,
        expected: &PluginSourceSummary,
        enabled: Option<bool>,
        include_prerelease: Option<bool>,
        auto_update: bool,
    ) -> Result<PluginSourceSummary, MarketError> {
        let source = {
            let _guard = self.policy_guard().await;
            let (source, persisted) = self
                .store
                .patch_source_settings(expected, enabled, include_prerelease, Some(auto_update))
                .await
                .map_err(super::storage_error)?;
            if !persisted {
                gw.storage
                    .settings()
                    .increment_u64(REVISION_KEY)
                    .await
                    .map_err(super::storage_error)?;
            }
            source
        };
        self.spawn_automatic_evaluation(gw);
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

    /// 一个运行任务加一个合并唤醒位；重复后台触发不积压下载和编译任务。
    pub(super) fn spawn_automatic_evaluation(self: &Arc<Self>, gw: &Gateway) {
        {
            let mut work = self.automatic_work.lock();
            work.1 = true;
            if work.0 {
                return;
            }
            work.0 = true;
        }
        let marketplace = Arc::clone(self);
        let gateway = gw.clone();
        gw.lifecycle.spawn(async move {
            loop {
                marketplace.automatic_work.lock().1 = false;
                tokio::select! {
                    _ = gateway.lifecycle.cancellation.cancelled() => {
                        *marketplace.automatic_work.lock() = (false, false);
                        return;
                    }
                    result = marketplace.evaluate_automatic(&gateway) => {
                        if let Err(error) = result { tracing::warn!(%error, "Automatic vendor plugin update evaluation failed"); }
                    }
                }
                let mut work = marketplace.automatic_work.lock();
                if !work.1 { work.0 = false; return; }
            }
        });
    }

    /// 只返回安装来源当前仍开启自动更新的状态，关闭开关即隐藏旧的失败与阻塞结果。
    /// 「准备中」另要求代际一致，授权变化后不留下过期的进行中标记。
    pub(super) async fn auto_update_statuses<'a>(
        &self,
        gw: &Gateway,
        sources: &[PluginSourceSummary],
        installed: impl Iterator<Item = &'a PluginSummary>,
    ) -> Result<Vec<AutoUpdateStatus>, MarketError> {
        let mut statuses = Vec::new();
        if !sources.iter().any(|source| source.auto_update) {
            return Ok(statuses);
        }
        let revision = self
            .authorization_snapshot(gw)
            .await
            .map_err(super::storage_error)?;
        for plugin in installed {
            let Some(origin) = plugin
                .origin
                .as_ref()
                .filter(|_| plugin.source == PluginSource::Marketplace)
            else {
                continue;
            };
            if !auto_update_enabled(sources, &origin.source_id) {
                continue;
            }
            let Some(raw) = gw
                .storage
                .settings()
                .get(&format!("{STATUS_PREFIX}{}", plugin.vendor_id))
                .await
                .map_err(super::storage_error)?
            else {
                continue;
            };
            let saved: SavedAutoUpdateStatus<String, AutoUpdateStatus> =
                serde_json::from_str(&raw).map_err(super::storage_error)?;
            if (saved.status.state != "preparing" || saved.revision == revision)
                && saved.status.installed_version == plugin.version
                && saved.status.source_id == origin.source_id
            {
                statuses.push(saved.status);
            }
        }
        statuses.sort_by(|a, b| a.vendor_id.cmp(&b.vendor_id));
        Ok(statuses)
    }

    async fn save_automatic_status(
        &self,
        gw: &Gateway,
        status: &AutoUpdateStatus,
        revision: &str,
    ) -> Result<(), MarketError> {
        gw.storage
            .settings()
            .set(
                &format!("{STATUS_PREFIX}{}", status.vendor_id),
                &serde_json::to_string(&SavedAutoUpdateStatus { revision, status })
                    .map_err(super::storage_error)?,
            )
            .await
            .map_err(super::storage_error)
    }

    /// 所有刷新入口使用同一串行协调器；每个候选重新检查，不缓存数据或权限授权。
    pub(super) async fn evaluate_automatic(&self, gw: &Gateway) -> Result<(), MarketError> {
        let _coordinator = self.automatic_coordinator.lock().await;
        let revision = self
            .authorization_snapshot(gw)
            .await
            .map_err(super::storage_error)?;
        if !self
            .store
            .list_sources()
            .await
            .map_err(super::storage_error)?
            .iter()
            .any(|source| source.auto_update)
        {
            return Ok(());
        }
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
        for plugin in installed {
            if !self.evaluation_current(gw, &revision).await? {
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
            let mut status = AutoUpdateStatus {
                vendor_id: plugin.vendor_id.clone(),
                source_id: origin.source_id.clone(),
                installed_version: plugin.version.clone(),
                target_version: None,
                state: "up_to_date".into(),
                reason: None,
            };
            let result = self
                .evaluate_plugin(gw, &view, &plugin, origin, &revision, &mut status)
                .await;
            if let Err(error) = result {
                if error.code == "policy_changed" {
                    return Ok(());
                }
                status.state = error.automatic_state().into();
                status.reason = Some(error);
            }
            // 一个来源或安装失败不冻结其他 Vendor 的维护。
            if let Err(error) = self.save_automatic_status(gw, &status, &revision).await {
                tracing::warn!(vendor_id = %plugin.vendor_id, %error, "Failed to save automatic plugin update status");
            }
        }
        Ok(())
    }

    async fn evaluate_plugin(
        &self,
        gw: &Gateway,
        view: &super::MarketplaceView,
        plugin: &PluginSummary,
        origin: &PluginInstallOrigin,
        revision: &str,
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
                self.save_automatic_status(gw, status, revision).await?;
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
