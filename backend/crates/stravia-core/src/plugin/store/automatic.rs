use std::collections::BTreeSet;

use super::{InstalledPlugin, PluginStorageError, parse_install_origin};
use crate::plugin::marketplace::PluginSourceSummary;
use crate::plugin::types::PluginSource;

/// Continuous authorization captured before preparing an automatic update.
/// Any write to a plugin source's automatic-update switch advances the revision.
/// Persistent backends compare it inside the installation transaction; the
/// manager owns the equivalent settings lock for the memory backend.
pub(crate) struct AutomaticInstall<'a> {
    pub revision: &'a str,
    pub include_prerelease: bool,
    pub scope_ids: &'a BTreeSet<String>,
    /// 按 ID 排序的连接行代际；与最终配置指纹来自同一快照。
    pub providers: &'a [(&'a str, i64)],
}

impl AutomaticInstall<'_> {
    /// 安装事务锁住配置写入后复检；同时拒绝新增、删除和跨 Vendor 改绑。
    pub(super) fn validate_providers<'a>(
        &self,
        providers: impl Iterator<Item = (&'a str, Option<&'a str>, i64)>,
    ) -> Result<(), PluginStorageError> {
        let mut count = 0;
        for (id, vendor, revision) in providers {
            if !vendor.is_some_and(|vendor| self.scope_ids.contains(vendor)) {
                continue;
            }
            count += 1;
            let index = self
                .providers
                .binary_search_by_key(&id, |(id, _)| *id)
                .map_err(|_| PluginStorageError::Changed)?;
            if self.providers[index].1 != revision {
                return Err(PluginStorageError::Changed);
            }
        }
        if count != self.providers.len() {
            return Err(PluginStorageError::Changed);
        }
        Ok(())
    }

    pub(super) fn validate_settings(
        &self,
        settings: &[(String, String)],
    ) -> Result<(), PluginStorageError> {
        let revision = settings
            .iter()
            .find(|(key, _)| key == "vendor_plugin_auto_update_revision")
            .map(|(_, value)| value.as_str());
        if revision.unwrap_or("0") != self.revision {
            return Err(PluginStorageError::Changed);
        }
        Ok(())
    }

    pub(super) fn validate_install(
        &self,
        next: &InstalledPlugin,
        previous: Option<&InstalledPlugin>,
        source: &PluginSourceSummary,
    ) -> Result<(), PluginStorageError> {
        let previous = previous.ok_or(PluginStorageError::Changed)?;
        let old_origin = parse_install_origin(previous)?.ok_or(PluginStorageError::Changed)?;
        let origin = parse_install_origin(next)?.ok_or(PluginStorageError::Changed)?;
        let old_version =
            semver::Version::parse(&previous.version).map_err(|_| PluginStorageError::Storage)?;
        let new_version =
            semver::Version::parse(&next.version).map_err(|_| PluginStorageError::Storage)?;
        if let Some(error) = &source.error {
            return Err(if error.code == "key_changed" {
                PluginStorageError::KeyChanged
            } else {
                PluginStorageError::Changed
            });
        }
        if !source.auto_update
            || source.public_key.is_empty()
            || source.fingerprint.is_empty()
            || previous.source != PluginSource::Marketplace.as_str()
            || next.source != PluginSource::Marketplace.as_str()
            || previous.vendor_id != next.vendor_id
            || old_origin.source_id != origin.source_id
            || old_origin.repository_id != origin.repository_id
            || source.include_prerelease != self.include_prerelease
            || (!self.include_prerelease && !new_version.pre.is_empty())
            || new_version.cmp_precedence(&old_version) != std::cmp::Ordering::Greater
            || next.data_epoch != previous.data_epoch
        {
            return Err(PluginStorageError::Changed);
        }
        Ok(())
    }
}
