use std::collections::{BTreeMap, HashMap};

use semver::{BuildMetadata, Comparator, Op, Version, VersionReq};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::{MarketError, PluginMarketplace, PluginSourceSummary};
use crate::{
    gateway::Gateway,
    plugin::{
        BundledPluginSummary,
        distribution::{CatalogRelease, verify_catalog},
    },
};

#[derive(Clone, Debug, Serialize)]
pub struct MarketplaceView {
    pub sources: Vec<PluginSourceSummary>,
    pub entries: Vec<MarketplaceEntry>,
    pub bundled: Vec<BundledPluginSummary>,
    pub update_count: usize,
    pub refreshing: bool,
    pub auto_updates: Vec<super::AutoUpdateStatus>,
    pub pending_auto_updates: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct MarketplaceEntry {
    pub source_id: String,
    pub vendor_id: String,
    pub releases: Vec<MarketplaceRelease>,
    pub incomplete: bool,
    pub conflict: bool,
    pub latest: Option<MarketplaceRelease>,
    pub update: Option<MarketplaceRelease>,
}

#[derive(Clone, Debug, Serialize)]
pub struct MarketplaceRelease {
    #[serde(flatten)]
    pub catalog: CatalogRelease,
    pub release_id: u64,
    pub release_tag: String,
    pub release_url: String,
    pub catalog_sha256: String,
    pub compatible: bool,
    pub incompatibility: Option<String>,
    pub prerelease: bool,
    pub conflict: bool,
}

fn storage_error(error: impl std::fmt::Display) -> MarketError {
    MarketError::new("network", error.to_string())
}

/// 比较宿主版本与插件 `host_version_req`；预发布宿主（如 `0.7.9-beta.1`）按 SemVer 顺序
/// 满足已达到的版本下界（如 `>=0.7.8`、`>=0.6.0`），不套用 Cargo 依赖解析的预发布 opt-in 限制。
pub(super) fn host_matches_req(req: &VersionReq, host: &Version) -> bool {
    if host.pre.is_empty() {
        return req.matches(host);
    }
    let host_cmp = Version {
        major: host.major,
        minor: host.minor,
        patch: host.patch,
        pre: host.pre.clone(),
        build: BuildMetadata::EMPTY,
    };
    req.comparators
        .iter()
        .all(|cmp| comparator_matches_prerelease_host(cmp, &host_cmp))
}

fn comparator_matches_prerelease_host(cmp: &Comparator, host: &Version) -> bool {
    let floor = Version {
        major: cmp.major,
        minor: cmp.minor.unwrap_or(0),
        patch: cmp.patch.unwrap_or(0),
        pre: cmp.pre.clone(),
        build: BuildMetadata::EMPTY,
    };
    match cmp.op {
        Op::Exact => match (cmp.minor, cmp.patch) {
            (None, _) => host.major == cmp.major && host >= &floor,
            (Some(minor), None) => host.major == cmp.major && host.minor == minor && host >= &floor,
            (Some(_), Some(_)) => host == &floor,
        },
        Op::Wildcard => {
            host.major == cmp.major
                && cmp.minor.is_none_or(|minor| host.minor == minor)
                && cmp.patch.is_none_or(|patch| host.patch == patch)
                && (cmp.patch.is_none() || host.pre == cmp.pre)
        }
        Op::Greater => match (cmp.minor, cmp.patch) {
            (None, _) => host.major > cmp.major,
            (Some(minor), None) => (host.major, host.minor) > (cmp.major, minor),
            (Some(_), Some(_)) => host > &floor,
        },
        Op::GreaterEq => host >= &floor,
        Op::Less => match (cmp.minor, cmp.patch) {
            (None, _) => host.major < cmp.major,
            (Some(minor), None) => (host.major, host.minor) < (cmp.major, minor),
            (Some(minor), Some(patch)) if cmp.pre.is_empty() => {
                (host.major, host.minor, host.patch) < (cmp.major, minor, patch)
            }
            (Some(_), Some(_)) => host < &floor,
        },
        Op::LessEq => match (cmp.minor, cmp.patch) {
            (None, _) => host.major <= cmp.major,
            (Some(minor), None) => (host.major, host.minor) <= (cmp.major, minor),
            (Some(_), Some(_)) => host <= &floor,
        },
        Op::Tilde => {
            host >= &floor
                && host.major == cmp.major
                && cmp.minor.is_none_or(|minor| host.minor == minor)
        }
        Op::Caret => {
            host >= &floor
                && if cmp.major > 0 {
                    host.major == cmp.major
                } else {
                    match cmp.minor {
                        None => host.major == 0,
                        Some(0) => {
                            host.major == 0
                                && host.minor == 0
                                && cmp.patch.is_none_or(|patch| host.patch == patch)
                        }
                        Some(minor) => host.major == 0 && host.minor == minor,
                    }
                }
        }
        _ => cmp.matches(host),
    }
}

pub(super) fn compatibility(release: &CatalogRelease) -> Option<String> {
    let host = Version::parse(env!("CARGO_PKG_VERSION"));
    let requirement = VersionReq::parse(&release.compatibility.host_version_req);
    if !matches!((host, requirement), (Ok(host), Ok(req)) if host_matches_req(&req, &host)) {
        return Some(format!(
            "Requires host {}",
            release.compatibility.host_version_req
        ));
    }
    None
}

impl PluginMarketplace {
    pub async fn view(&self, gw: &Gateway) -> Result<MarketplaceView, MarketError> {
        let mut sources = self.store.list_sources().await.map_err(storage_error)?;
        for source in &mut sources {
            source.refreshing = self.is_source_refreshing(&source.id);
        }
        let refreshing = sources.iter().any(|source| source.refreshing);
        let installed = gw.vendor_plugins.list(gw).await.map_err(storage_error)?;
        let installed: HashMap<_, _> = installed
            .into_iter()
            .map(|p| (p.vendor_id.clone(), p))
            .collect();
        let mut entries = Vec::new();
        let mut update_count = 0;

        for source in &mut sources {
            let incomplete = self
                .store
                .source_incomplete(&source.id)
                .await
                .map_err(storage_error)?;
            let catalogs = self
                .store
                .list_catalogs(&source.id)
                .await
                .map_err(storage_error)?;
            let ledger = self
                .store
                .list_seen_digests(&source.id)
                .await
                .map_err(storage_error)?;
            let mut by_vendor: BTreeMap<String, MarketplaceEntry> = BTreeMap::new();
            let mut seen_artifacts: HashMap<(String, String), String> = HashMap::new();
            let mut seen_components: HashMap<(String, String), String> = HashMap::new();
            let mut conflicts = std::collections::HashSet::new();
            for cached in catalogs {
                let catalog =
                    match verify_catalog(&cached.catalog, &cached.signature, &source.public_key) {
                        Ok(catalog)
                            if catalog.repository_id == source.repository_id
                                && catalog.release_tag == cached.release_tag =>
                        {
                            catalog
                        }
                        _ => {
                            if !source
                                .error
                                .as_ref()
                                .is_some_and(|error| error.code == "key_changed")
                            {
                                source.error = Some(MarketError::new(
                                    "signature_invalid",
                                    "Cached catalog signature or identity is invalid",
                                ));
                            }
                            continue;
                        }
                    };
                let digest = stravia_runtime_contract::protocol::ir::canonical::hash_hex(
                    &Sha256::digest(&cached.catalog).into(),
                );
                for release in catalog.releases {
                    if gw.vendor_plugins.is_fallback_package(&release.vendor_id) {
                        continue;
                    }
                    let conflict = ledger
                        .get(&(release.vendor_id.clone(), release.version.clone()))
                        .is_some_and(|(digest, conflict)| {
                            *conflict || digest != &release.component.sha256
                        });
                    let artifact_conflict = match seen_artifacts
                        .entry((release.vendor_id.clone(), release.version.clone()))
                    {
                        std::collections::hash_map::Entry::Occupied(previous) => {
                            previous.get() != &release.artifact.sha256
                        }
                        std::collections::hash_map::Entry::Vacant(slot) => {
                            slot.insert(release.artifact.sha256.clone());
                            false
                        }
                    };
                    let component_conflict = match seen_components
                        .entry((release.vendor_id.clone(), release.version.clone()))
                    {
                        std::collections::hash_map::Entry::Occupied(previous) => {
                            previous.get() != &release.component.sha256
                        }
                        std::collections::hash_map::Entry::Vacant(slot) => {
                            slot.insert(release.component.sha256.clone());
                            false
                        }
                    };
                    if conflict || artifact_conflict || component_conflict {
                        conflicts.insert((release.vendor_id.clone(), release.version.clone()));
                    }
                    let version = match Version::parse(&release.version) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    let prerelease = cached.prerelease || !version.pre.is_empty();
                    let entry = by_vendor
                        .entry(release.vendor_id.clone())
                        .or_insert_with(|| MarketplaceEntry {
                            source_id: source.id.clone(),
                            vendor_id: release.vendor_id.clone(),
                            releases: Vec::new(),
                            incomplete,
                            conflict: false,
                            latest: None,
                            update: None,
                        });
                    entry.conflict |= conflict || artifact_conflict || component_conflict;
                    if prerelease && !source.include_prerelease {
                        continue;
                    }
                    let incompatibility = compatibility(&release);
                    entry.releases.push(MarketplaceRelease {
                        catalog: release,
                        release_id: cached.release_id,
                        release_tag: cached.release_tag.clone(),
                        release_url: cached.release_url.clone(),
                        catalog_sha256: digest.clone(),
                        compatible: incompatibility.is_none(),
                        incompatibility,
                        prerelease,
                        conflict: false,
                    });
                }
            }
            for mut entry in by_vendor.into_values() {
                for release in &mut entry.releases {
                    release.conflict = conflicts
                        .contains(&(entry.vendor_id.clone(), release.catalog.version.clone()));
                }
                entry.releases.sort_by(|a, b| {
                    Version::parse(&b.catalog.version)
                        .ok()
                        .cmp(&Version::parse(&a.catalog.version).ok())
                        .then_with(|| b.release_id.cmp(&a.release_id))
                });
                entry.releases.dedup_by(|a, b| {
                    a.catalog.version == b.catalog.version
                        && a.catalog.component.sha256 == b.catalog.component.sha256
                        && a.catalog.artifact.sha256 == b.catalog.artifact.sha256
                });
                entry.latest = entry
                    .releases
                    .iter()
                    .find(|r| r.compatible && !r.conflict)
                    .cloned();
                if source.enabled
                    && !matches!(
                        source.error.as_ref().map(|e| e.code.as_str()),
                        Some("key_changed" | "signature_invalid" | "source_identity_changed")
                    )
                    && let Some(plugin) = installed.get(&entry.vendor_id)
                    && plugin.origin.as_ref().is_some_and(|origin| {
                        origin.source_id == source.id
                            && origin.repository_id == source.repository_id
                    })
                    && let Ok(version) = Version::parse(&plugin.version)
                {
                    entry.update = entry
                        .releases
                        .iter()
                        .find(|r| {
                            r.compatible
                                && !r.conflict
                                && Version::parse(&r.catalog.version)
                                    .is_ok_and(|v| v.cmp_precedence(&version).is_gt())
                        })
                        .cloned();
                }
                if entry.update.is_some() {
                    update_count += 1;
                }
                if !entry.releases.is_empty() {
                    entries.push(entry);
                }
            }
        }
        let (auto_updates, pending_auto_updates) = self.auto_update_statuses(gw, &sources).await?;
        let bundled = gw.vendor_plugins.missing_bundled().await;
        Ok(MarketplaceView {
            auto_updates,
            pending_auto_updates,
            sources,
            entries,
            bundled,
            update_count,
            refreshing,
        })
    }
}
