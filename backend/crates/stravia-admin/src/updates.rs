use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::StreamExt;
use reqwest::Url;
use semver::Version;
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use super::AdminService;
use crate::settings::{PublishError, publish, revision};
const REVISION: &str = "product_update_revision";
use sha2::{Digest, Sha256};
use stravia_core::config::{GatewayConfig, ProductUpdateFeedConfig, SystemProxySource};
use stravia_core::outbound_proxy::{ResolvedOutboundProxy, update_proxy_mode};
use stravia_core::storage::DynStorage;

const UPDATE_STATE_KEY: &str = "product_update_state";
const SKIPPED_VERSION_KEY: &str = "product_update_skipped_version";
pub const UPDATE_CHANNEL_KEY: &str = "product_update_channel";

#[cfg(test)]
pub(crate) fn is_product_update_cache_key(key: &str) -> bool {
    matches!(key, UPDATE_STATE_KEY | SKIPPED_VERSION_KEY)
        || key.starts_with("product_update_channel_latest:")
}

const UPDATE_SOURCE_ENV: &str = "STRAVIA_UPDATER_URL";
const DEFAULT_UPDATE_SOURCE_URL: &str = "https://updater.stravia.cn";
const MANIFEST_ASSET_NAME: &str = "stravia-updater.json";
const SUCCESS_CACHE_TTL: chrono::Duration = chrono::Duration::hours(1);
// 待安装的候选版本会被后续发布取代；更短的候选缓存可及时感知新发布版本。
const AVAILABLE_UPDATE_CACHE_TTL: chrono::Duration = chrono::Duration::minutes(30);
const FAILURE_RETRY_DELAY: chrono::Duration = chrono::Duration::minutes(15);
const MAX_RELEASE_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_MANIFEST_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_NOTES_RESPONSE_BYTES: usize = 512 * 1024;
const RELEASE_NOTES_CACHE_TTL: Duration = Duration::from_secs(300);
const MAX_NOTES_CACHE_ENTRIES: usize = 8;
const MAX_RELEASE_PAGES: usize = 10;
const RELEASE_PAGE_SIZE: usize = 100;
const REQUIRED_PLATFORMS: [&str; 6] = [
    "darwin-aarch64",
    "darwin-x86_64",
    "linux-aarch64",
    "linux-x86_64",
    "windows-aarch64",
    "windows-x86_64",
];

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateChannel {
    Release,
    Beta,
}

impl UpdateChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Beta => "beta",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "release" => Some(Self::Release),
            "beta" => Some(Self::Beta),
            _ => None,
        }
    }

    pub fn default_for_version(version: &Version) -> Self {
        if version.pre.is_empty() {
            Self::Release
        } else {
            Self::Beta
        }
    }

    pub fn allows_version(self, version: &Version) -> bool {
        self == Self::Beta || version.pre.is_empty()
    }

    pub fn allows_version_str(self, version: &str) -> bool {
        Version::parse(version.trim()).is_ok_and(|parsed| self.allows_version(&parsed))
    }
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UpdateCheckMode {
    Automatic,
    Manual,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateCheckStatus {
    Idle,
    UpToDate,
    Available,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AvailableUpdate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    // 仅随内部状态持久化，不向管理 API 暴露宿主身份。
    #[serde(skip)]
    pin: Option<ManifestPin>,
    pub version: Version,
    pub published_at: DateTime<Utc>,
    pub release_url: String,
    pub manifest_url: String,
    pub download_available: bool,
    pub download_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateFailure {
    pub code: String,
    pub message: String,
    pub attempted_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct UpdateStatus {
    pub current_version: Version,
    pub channel: UpdateChannel,
    pub check_status: UpdateCheckStatus,
    pub last_success_at: Option<DateTime<Utc>>,
    pub last_failure: Option<UpdateFailure>,
    pub available_update: Option<AvailableUpdate>,
    pub skipped: bool,
    pub download_supported: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseNotesEntry {
    pub version: Version,
    pub tag_name: String,
    pub prerelease: bool,
    pub published_at: DateTime<Utc>,
    pub release_url: String,
    pub format: String,
    pub default_locale: String,
    pub locales: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateReleaseNotes {
    pub current_version: Version,
    pub target_version: Option<Version>,
    pub channel: UpdateChannel,
    pub entries: Vec<ReleaseNotesEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateNotesError {
    pub code: &'static str,
    pub message: String,
}

impl UpdateNotesError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for UpdateNotesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for UpdateNotesError {}

#[derive(Debug, Clone, Deserialize)]
struct RemoteReleaseNotesItem {
    tag_name: String,
    version: Version,
    prerelease: bool,
    published_at: DateTime<Utc>,
    html_url: String,
    format: String,
    default_locale: String,
    #[serde(default)]
    locales: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
struct RemoteChangelogResponse {
    #[serde(default)]
    items: Vec<RemoteReleaseNotesItem>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedUpdateState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    manifest_pin: Option<ManifestPin>,
    #[serde(default)]
    channel: Option<UpdateChannel>,
    last_success_at: Option<DateTime<Utc>>,
    last_failure: Option<UpdateFailure>,
    available_update: Option<AvailableUpdate>,
}

#[derive(Debug, Clone)]
struct RemoteRelease {
    version: Version,
    prerelease: bool,
    published_at: DateTime<Utc>,
    release_url: String,
    manifest_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct ReleaseEntry {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    published_at: Option<DateTime<Utc>>,
    html_url: String,
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Clone, Deserialize)]
struct ReleaseAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Debug, Clone, Deserialize)]
struct UpdateManifest {
    version: Version,
    #[allow(dead_code)]
    pub_date: Option<DateTime<Utc>>,
    release_notes_url: String,
    platforms: UniquePlatforms,
}

#[derive(Debug, Clone)]
struct ManifestPlatform {
    url: String,
    signature: String,
}

impl<'de> Deserialize<'de> for ManifestPlatform {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Fields {
            url: String,
            signature: String,
        }
        let fields = Fields::deserialize(deserializer)?;
        Ok(Self {
            url: fields.url,
            signature: fields.signature,
        })
    }
}

#[derive(Debug, Clone)]
struct UniquePlatforms<T = ManifestPlatform>(BTreeMap<String, T>);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for UniquePlatforms<T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct UniquePlatformsVisitor<T>(std::marker::PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for UniquePlatformsVisitor<T> {
            type Value = UniquePlatforms<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a map with unique updater platform entries")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut values = BTreeMap::new();
                while let Some((platform, value)) = map.next_entry::<String, T>()? {
                    if values.insert(platform.clone(), value).is_some() {
                        return Err(serde::de::Error::custom(format!(
                            "duplicate updater platform entry: {platform}"
                        )));
                    }
                }
                Ok(UniquePlatforms(values))
            }
        }

        deserializer.deserialize_map(UniquePlatformsVisitor(std::marker::PhantomData))
    }
}

#[derive(Debug, Clone)]
struct SourceError {
    code: &'static str,
    message: String,
}

impl SourceError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[async_trait]
trait ReleaseSource: Send + Sync {
    async fn discover(
        &self,
        current: &Version,
        channel: UpdateChannel,
    ) -> Result<Option<AvailableUpdate>, SourceError> {
        self.discover_v1(current, channel).await
    }

    async fn discover_v1(
        &self,
        current: &Version,
        channel: UpdateChannel,
    ) -> Result<Option<AvailableUpdate>, SourceError> {
        let releases = self.releases().await?;
        let Some(release) = select_release(current, channel, releases) else {
            return Ok(None);
        };
        let Some(manifest_url) = release.manifest_url.clone() else {
            return Ok(Some(AvailableUpdate {
                notes: None,
                pin: None,
                version: release.version,
                published_at: release.published_at,
                release_url: release.release_url,
                manifest_url: String::new(),
                download_available: false,
                download_error: Some("Update manifest is missing from this Release".to_string()),
            }));
        };

        let manifest_result = self
            .manifest(&manifest_url)
            .await
            .and_then(|manifest| validate_manifest(&release, manifest));
        let (download_available, download_error) = match manifest_result {
            Ok(()) => (true, None),
            Err(error) => (false, Some(error.message)),
        };
        Ok(Some(AvailableUpdate {
            notes: None,
            pin: None,
            version: release.version,
            published_at: release.published_at,
            release_url: release.release_url,
            manifest_url,
            download_available,
            download_error,
        }))
    }

    async fn releases(&self) -> Result<Vec<RemoteRelease>, SourceError>;
    async fn manifest(&self, url: &str) -> Result<UpdateManifest, SourceError>;
    async fn changelog_range(
        &self,
        channel: UpdateChannel,
        from: &Version,
        to: &Version,
    ) -> Result<Vec<ReleaseNotesEntry>, SourceError>;
    async fn release_notes(&self, tag: &str) -> Result<ReleaseNotesEntry, SourceError>;
    fn validate_manifest_source(&self, url: &str) -> Result<(), SourceError>;
}

trait UpdateClock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

struct SystemClock;

impl UpdateClock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

#[derive(Debug)]
struct UpdaterBaseUrl(Url);

impl UpdaterBaseUrl {
    fn parse(value: Option<&str>, allow_http: bool) -> Result<Self, SourceError> {
        let value = value.unwrap_or(DEFAULT_UPDATE_SOURCE_URL).trim();
        let mut url = Url::parse(value).map_err(|error| {
            SourceError::new(
                "UPDATE_SOURCE_INVALID",
                format!("{UPDATE_SOURCE_ENV} is not a valid URL: {error}"),
            )
        })?;
        let scheme_allowed = url.scheme() == "https" || (allow_http && url.scheme() == "http");
        if !scheme_allowed || url.host_str().is_none() {
            return Err(SourceError::new(
                "UPDATE_SOURCE_INVALID",
                format!("{UPDATE_SOURCE_ENV} must be an absolute HTTPS URL"),
            ));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(SourceError::new(
                "UPDATE_SOURCE_INVALID",
                format!("{UPDATE_SOURCE_ENV} must not contain credentials"),
            ));
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(SourceError::new(
                "UPDATE_SOURCE_INVALID",
                format!("{UPDATE_SOURCE_ENV} must not contain a query or fragment"),
            ));
        }
        if !url.path().ends_with('/') {
            url.path_segments_mut()
                .map_err(|_| {
                    SourceError::new(
                        "UPDATE_SOURCE_INVALID",
                        format!("{UPDATE_SOURCE_ENV} must be a hierarchical URL"),
                    )
                })?
                .push("");
        }
        Ok(Self(url))
    }

    fn releases_url(&self, page: usize) -> Result<Url, SourceError> {
        let mut url = self.0.clone();
        url.path_segments_mut()
            .map_err(|_| {
                SourceError::new(
                    "UPDATE_SOURCE_INVALID",
                    format!("{UPDATE_SOURCE_ENV} must be a hierarchical URL"),
                )
            })?
            .pop_if_empty()
            .extend(["api", "v1", "releases"]);
        url.query_pairs_mut()
            .append_pair("per_page", &RELEASE_PAGE_SIZE.to_string())
            .append_pair("page", &page.to_string());
        Ok(url)
    }

    fn changelog_range_url(
        &self,
        channel: UpdateChannel,
        from: &Version,
        to: &Version,
    ) -> Result<Url, SourceError> {
        let mut url = self.0.clone();
        url.path_segments_mut()
            .map_err(|_| {
                SourceError::new(
                    "UPDATE_SOURCE_INVALID",
                    format!("{UPDATE_SOURCE_ENV} must be a hierarchical URL"),
                )
            })?
            .pop_if_empty()
            .extend(["api", "v1", "changelog"]);
        url.query_pairs_mut()
            .append_pair("channel", channel.as_str())
            .append_pair("from", &from.to_string())
            .append_pair("to", &to.to_string());
        Ok(url)
    }

    fn release_notes_url(&self, tag: &str) -> Result<Url, SourceError> {
        let mut url = self.0.clone();
        url.path_segments_mut()
            .map_err(|_| {
                SourceError::new(
                    "UPDATE_SOURCE_INVALID",
                    format!("{UPDATE_SOURCE_ENV} must be a hierarchical URL"),
                )
            })?
            .pop_if_empty()
            .extend(["api", "v1", "releases", tag, "notes"]);
        Ok(url)
    }

    fn validate_manifest_source(&self, value: &str) -> Result<(), SourceError> {
        let matches = Url::parse(value).is_ok_and(|url| {
            url.query().is_none()
                && url.fragment().is_none()
                && url
                    .as_str()
                    .strip_prefix(self.0.as_str())
                    .and_then(|path| path.strip_prefix("api/v1/releases/"))
                    .and_then(|path| path.strip_suffix("/manifest.json"))
                    .is_some_and(|tag| !tag.is_empty() && !tag.contains('/'))
        });
        if matches {
            Ok(())
        } else {
            Err(SourceError::new(
                "UPDATE_MANIFEST_SOURCE_MISMATCH",
                "Check for updates again to refresh download metadata for the configured update source",
            ))
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ManifestPin {
    manifest_sha256: String,
    edition: String,
    tag: String,
    // 固定请求的 feed 通道；清单签发通道由原始字节摘要绑定。
    channel: UpdateChannel,
}

#[derive(Deserialize)]
struct ChannelIdentity {
    edition: String,
    channel: UpdateChannel,
    tag: String,
    version: Version,
}

#[derive(Deserialize)]
struct ChannelLatest {
    notes: Option<String>,
    #[serde(flatten)]
    identity: ChannelIdentity,
    published_at: Option<DateTime<Utc>>,
    release_url: Option<String>,
    manifest_url: String,
    manifest_sha256: String,
    manifest_sig_url: String,
    #[serde(default)]
    assets: Vec<ChannelAsset>,
}

#[derive(Deserialize)]
struct ChannelAsset {
    name: String,
    url: String,
    sha256: String,
    size: u64,
}

#[derive(Deserialize)]
struct ChannelManifest {
    #[serde(flatten)]
    identity: ChannelIdentity,
    repo_id: u64,
    notes: String,
    pub_date: DateTime<Utc>,
    platforms: UniquePlatforms<ChannelPlatform>,
}

#[derive(Deserialize)]
struct ChannelPlatform {
    url: String,
    signature: String,
    sha256: String,
    size: u64,
}

fn parse_latest(bytes: &[u8]) -> Result<ChannelLatest, SourceError> {
    let json: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| invalid_feed())?;
    if !json.is_object()
        || json.get("assets").is_some_and(|assets| {
            !assets
                .as_array()
                .is_some_and(|items| items.iter().all(serde_json::Value::is_object))
        })
    {
        return Err(invalid_feed());
    }
    serde_json::from_slice(bytes).map_err(|_| invalid_feed())
}

fn parse_channel_manifest(
    bytes: &[u8],
) -> Result<(ChannelManifest, serde_json::Value), SourceError> {
    let json: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| invalid_feed())?;
    // Tauri 优先匹配顶层动态下载地址，不能让它绕过静态平台列表。
    if !json.is_object()
        || json.get("url").is_some()
        || json.get("signature").is_some()
        || !json["platforms"]
            .as_object()
            .is_some_and(|platforms| platforms.values().all(serde_json::Value::is_object))
    {
        return Err(invalid_feed());
    }
    // 从原始输入反序列化，保留 UniquePlatforms 对重复键的检查。
    let manifest = serde_json::from_slice(bytes).map_err(|_| invalid_feed())?;
    Ok((manifest, json))
}

fn invalid_feed() -> SourceError {
    SourceError::new("UPDATE_RESPONSE_INVALID", "Invalid channel update metadata")
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn valid_segment(segment: &str) -> bool {
    !matches!(segment, "" | "." | "..")
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+'))
}

struct ChannelFeed<'a> {
    root: String,
    expected_edition: Option<&'a str>,
}

impl<'a> ChannelFeed<'a> {
    fn new(
        base: &UpdaterBaseUrl,
        prefix: &str,
        expected_edition: Option<&'a str>,
    ) -> Result<Self, SourceError> {
        let prefix = prefix.strip_prefix('/').ok_or_else(invalid_feed)?;
        if !prefix.split('/').all(valid_segment) {
            return Err(invalid_feed());
        }
        Ok(Self {
            root: format!("{}{prefix}", base.0),
            expected_edition,
        })
    }

    fn validate_identity(&self, identity: &ChannelIdentity) -> Result<(), SourceError> {
        if identity.edition.trim().is_empty()
            || self
                .expected_edition
                .is_some_and(|edition| edition != identity.edition)
            || !identity.channel.allows_version(&identity.version)
            || identity.tag.strip_prefix('v') != Some(identity.version.to_string().as_str())
        {
            return Err(invalid_feed());
        }
        Ok(())
    }

    fn validate_latest(
        &self,
        latest: &ChannelLatest,
        channel: UpdateChannel,
    ) -> Result<(), SourceError> {
        self.validate_identity(&latest.identity)?;
        let root = format!("{}/{}", self.root, latest.identity.tag);
        if latest.identity.channel != channel
            || latest.manifest_url != format!("{root}/manifest.json")
            || latest.manifest_sig_url != format!("{root}/manifest.json.sig")
            || !valid_digest(&latest.manifest_sha256)
            || latest.release_url.as_ref().is_some_and(|value| {
                !Url::parse(value).is_ok_and(|url| {
                    url.scheme() == "https"
                        && url.username().is_empty()
                        && url.password().is_none()
                        && url.query().is_none()
                        && url.fragment().is_none()
                        && Url::parse(&self.root).is_ok_and(|base| base.origin() == url.origin())
                })
            })
            || latest.assets.iter().any(|a| {
                !valid_segment(&a.name)
                    || a.url != format!("{root}/assets/{}", a.name)
                    || !valid_digest(&a.sha256)
                    || a.size == 0
            })
        {
            return Err(invalid_feed());
        }
        Ok(())
    }

    fn validate_manifest(
        &self,
        manifest: &ChannelManifest,
        channel: UpdateChannel,
        version: &Version,
    ) -> Result<(), SourceError> {
        self.validate_identity(&manifest.identity)?;
        // 稳定版可晋升到 beta feed，反向不允许。
        if manifest.identity.channel != channel
            && !matches!(
                (channel, manifest.identity.channel),
                (UpdateChannel::Beta, UpdateChannel::Release)
            )
        {
            return Err(invalid_feed());
        }
        let platforms = &manifest.platforms.0;
        let prefix = format!("{}/{}/assets/", self.root, manifest.identity.tag);
        if manifest.repo_id == 0
            || &manifest.identity.version != version
            || platforms.len() != REQUIRED_PLATFORMS.len()
            || REQUIRED_PLATFORMS
                .iter()
                .any(|key| !platforms.contains_key(*key))
            || platforms.values().any(|asset| {
                asset.signature.trim().is_empty()
                    || !valid_digest(&asset.sha256)
                    || asset.size == 0
                    || !asset.url.strip_prefix(&prefix).is_some_and(valid_segment)
            })
        {
            return Err(invalid_feed());
        }
        Ok(())
    }
}

struct UpdaterReleaseSource {
    feed: ProductUpdateFeedConfig,
    storage: DynStorage,
    base_url: Option<String>,
    system_proxy_source: SystemProxySource,
    #[cfg(test)]
    allow_http: bool,
}

impl UpdaterReleaseSource {
    fn from_config(storage: DynStorage, config: &GatewayConfig) -> Self {
        Self {
            feed: config.product_update_feed.clone(),
            #[cfg(test)]
            allow_http: config
                .product_update_url()
                .and_then(|url| Url::parse(url).ok())
                .is_some_and(|url| url.host_str() == Some("127.0.0.1")),
            ..Self::new(
                storage,
                config.product_update_url().map(str::to_owned),
                config.system_proxy_source,
            )
        }
    }

    async fn download_manifest(
        &self,
        channel: UpdateChannel,
        update: &AvailableUpdate,
    ) -> Result<serde_json::Value, SourceError> {
        let feed = self.channel_feed()?.ok_or_else(invalid_feed)?;
        let pin = update.pin.as_ref().ok_or_else(invalid_feed)?;
        if pin.channel != channel
            || pin.tag != format!("v{}", update.version)
            || update.manifest_url != format!("{}/{}/manifest.json", feed.root, pin.tag)
        {
            return Err(invalid_feed());
        }
        let client = self.client().await?;
        let (_, raw) = self
            .channel_manifest(&feed, &client, &update.version, pin)
            .await?;
        Ok(raw)
    }

    fn new(
        storage: DynStorage,
        base_url: Option<String>,
        system_proxy_source: SystemProxySource,
    ) -> Self {
        Self {
            feed: ProductUpdateFeedConfig::default(),
            storage,
            base_url,
            system_proxy_source,
            #[cfg(test)]
            allow_http: false,
        }
    }

    #[cfg(test)]
    fn allows_http(&self) -> bool {
        self.allow_http
    }

    #[cfg(not(test))]
    fn allows_http(&self) -> bool {
        false
    }

    fn channel_feed(&self) -> Result<Option<ChannelFeed<'_>>, SourceError> {
        match &self.feed {
            ProductUpdateFeedConfig::CeReleasesV1 => Ok(None),
            ProductUpdateFeedConfig::ChannelLatest {
                path_prefix,
                expected_edition,
            } => {
                let base = UpdaterBaseUrl::parse(self.base_url.as_deref(), self.allows_http())?;
                ChannelFeed::new(&base, path_prefix, expected_edition.as_deref()).map(Some)
            }
        }
    }

    async fn channel_manifest(
        &self,
        feed: &ChannelFeed<'_>,
        client: &reqwest::Client,
        version: &Version,
        pin: &ManifestPin,
    ) -> Result<(ChannelManifest, serde_json::Value), SourceError> {
        let url = format!("{}/v{version}/manifest.json", feed.root);
        let bytes = self
            .get_limited(client, &url, MAX_MANIFEST_RESPONSE_BYTES)
            .await?;
        if pin.manifest_sha256 != hex::encode(Sha256::digest(&bytes)) {
            return Err(invalid_feed());
        }
        let (manifest, raw) = parse_channel_manifest(&bytes)?;
        feed.validate_manifest(&manifest, pin.channel, version)?;
        if pin.edition != manifest.identity.edition || pin.tag != manifest.identity.tag {
            return Err(invalid_feed());
        }
        Ok((manifest, raw))
    }

    async fn client(&self) -> Result<reqwest::Client, SourceError> {
        self.client_with_timeout(Duration::from_secs(15)).await
    }

    async fn client_with_timeout(&self, timeout: Duration) -> Result<reqwest::Client, SourceError> {
        let settings = self.storage.settings();
        let selection = update_proxy_mode(settings)
            .await
            .map_err(|error| SourceError::new("UPDATE_SETTINGS_UNAVAILABLE", error.to_string()))?;
        let resolved = ResolvedOutboundProxy::resolve_from_store(
            &selection,
            settings,
            self.system_proxy_source,
        )
        .await
        .map_err(|error| SourceError::new("UPDATE_PROXY_INVALID", error.to_string()))?;
        let configure = resolved
            .reqwest_client_config()
            .map_err(|error| SourceError::new("UPDATE_PROXY_INVALID", error.to_string()))?;
        let builder = configure(
            reqwest::Client::builder()
                .timeout(timeout)
                .user_agent(format!("Stravia/{}", env!("CARGO_PKG_VERSION"))),
        );
        let builder = match self.feed {
            ProductUpdateFeedConfig::CeReleasesV1 => builder,
            ProductUpdateFeedConfig::ChannelLatest { .. } => {
                builder.redirect(reqwest::redirect::Policy::none())
            }
        };
        builder
            .build()
            .map_err(|error| SourceError::new("UPDATE_CLIENT_FAILED", error.to_string()))
    }

    async fn get_limited(
        &self,
        client: &reqwest::Client,
        url: &str,
        limit: usize,
    ) -> Result<Vec<u8>, SourceError> {
        if !self.allows_http() {
            require_https(url, "request URL")?;
        }
        let response = client.get(url).send().await.map_err(|error| {
            SourceError::new("UPDATE_REQUEST_FAILED", format_connectivity_error(&error))
        })?;
        if !self.allows_http() {
            require_https(response.url().as_str(), "redirected request URL")?;
        }
        if !response.status().is_success() {
            return Err(SourceError::new(
                "UPDATE_UPSTREAM_FAILED",
                format!("Update source returned HTTP {}", response.status()),
            ));
        }
        if response
            .content_length()
            .is_some_and(|length| length > limit as u64)
        {
            return Err(SourceError::new(
                "UPDATE_RESPONSE_TOO_LARGE",
                format!("Update response exceeds {limit} bytes"),
            ));
        }

        let mut body = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| {
                SourceError::new("UPDATE_REQUEST_FAILED", format_connectivity_error(&error))
            })?;
            if body.len().saturating_add(chunk.len()) > limit {
                return Err(SourceError::new(
                    "UPDATE_RESPONSE_TOO_LARGE",
                    format!("Update response exceeds {limit} bytes"),
                ));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}

#[async_trait]
impl ReleaseSource for UpdaterReleaseSource {
    async fn discover(
        &self,
        current: &Version,
        channel: UpdateChannel,
    ) -> Result<Option<AvailableUpdate>, SourceError> {
        let Some(feed) = self.channel_feed()? else {
            return self.discover_v1(current, channel).await;
        };
        let client = self.client().await?;
        let url = format!("{}/{}/latest", feed.root, channel.as_str());
        let bytes = self
            .get_limited(&client, &url, MAX_RELEASE_RESPONSE_BYTES)
            .await?;
        let latest = parse_latest(&bytes)?;
        feed.validate_latest(&latest, channel)?;
        if !latest.identity.version.cmp_precedence(current).is_gt() {
            return Ok(None);
        }
        let pin = ManifestPin {
            manifest_sha256: latest.manifest_sha256,
            edition: latest.identity.edition,
            tag: latest.identity.tag,
            channel,
        };
        let (manifest, _) = self
            .channel_manifest(&feed, &client, &latest.identity.version, &pin)
            .await?;
        Ok(Some(AvailableUpdate {
            pin: Some(pin),
            notes: latest
                .notes
                .filter(|s| !s.trim().is_empty())
                .or_else(|| (!manifest.notes.trim().is_empty()).then_some(manifest.notes)),
            version: latest.identity.version,
            published_at: latest.published_at.unwrap_or(manifest.pub_date),
            release_url: latest.release_url.unwrap_or_default(),
            manifest_url: latest.manifest_url,
            download_available: true,
            download_error: None,
        }))
    }

    async fn releases(&self) -> Result<Vec<RemoteRelease>, SourceError> {
        let base_url = UpdaterBaseUrl::parse(self.base_url.as_deref(), self.allows_http())?;
        let client = self.client().await?;
        let mut releases = Vec::new();
        for page in 1..=MAX_RELEASE_PAGES {
            let url = base_url.releases_url(page)?;
            let bytes = self
                .get_limited(&client, url.as_str(), MAX_RELEASE_RESPONSE_BYTES)
                .await?;
            let page_releases: Vec<ReleaseEntry> = serde_json::from_slice(&bytes)
                .map_err(|error| SourceError::new("UPDATE_RESPONSE_INVALID", error.to_string()))?;
            let page_len = page_releases.len();
            releases.extend(page_releases.into_iter().filter_map(validate_release));
            if page_len < RELEASE_PAGE_SIZE {
                return Ok(releases);
            }
        }
        Err(SourceError::new(
            "UPDATE_RESPONSE_TOO_LARGE",
            "The update source returned more release pages than Stravia will inspect",
        ))
    }

    async fn manifest(&self, url: &str) -> Result<UpdateManifest, SourceError> {
        self.validate_manifest_source(url)?;
        let client = self.client().await?;
        let bytes = self
            .get_limited(&client, url, MAX_MANIFEST_RESPONSE_BYTES)
            .await?;
        serde_json::from_slice(&bytes)
            .map_err(|error| SourceError::new("UPDATE_MANIFEST_INVALID", error.to_string()))
    }

    async fn changelog_range(
        &self,
        channel: UpdateChannel,
        from: &Version,
        to: &Version,
    ) -> Result<Vec<ReleaseNotesEntry>, SourceError> {
        let base_url = UpdaterBaseUrl::parse(self.base_url.as_deref(), self.allows_http())?;
        let client = self.client().await?;
        let url = base_url.changelog_range_url(channel, from, to)?;
        let bytes = self
            .get_limited(&client, url.as_str(), MAX_NOTES_RESPONSE_BYTES)
            .await
            .map_err(map_notes_not_found)?;
        let payload: RemoteChangelogResponse = serde_json::from_slice(&bytes)
            .map_err(|error| SourceError::new("UPDATE_RESPONSE_INVALID", error.to_string()))?;
        payload
            .items
            .into_iter()
            .map(validate_release_notes_item)
            .collect()
    }

    async fn release_notes(&self, tag: &str) -> Result<ReleaseNotesEntry, SourceError> {
        let base_url = UpdaterBaseUrl::parse(self.base_url.as_deref(), self.allows_http())?;
        let client = self.client().await?;
        let url = base_url.release_notes_url(tag)?;
        let bytes = self
            .get_limited(&client, url.as_str(), MAX_NOTES_RESPONSE_BYTES)
            .await
            .map_err(map_notes_not_found)?;
        let item: RemoteReleaseNotesItem = serde_json::from_slice(&bytes)
            .map_err(|error| SourceError::new("UPDATE_RESPONSE_INVALID", error.to_string()))?;
        validate_release_notes_item(item)
    }

    fn validate_manifest_source(&self, url: &str) -> Result<(), SourceError> {
        if let Some(feed) = self.channel_feed()? {
            let version = url
                .strip_prefix(&format!("{}/v", feed.root))
                .and_then(|path| path.strip_suffix("/manifest.json"))
                .ok_or_else(invalid_feed)?;
            Version::parse(version).map_err(|_| invalid_feed())?;
            return Ok(());
        }
        UpdaterBaseUrl::parse(self.base_url.as_deref(), self.allows_http())?
            .validate_manifest_source(url)
    }
}

struct CachedReleaseNotes {
    channel: UpdateChannel,
    target_version: Version,
    fetched_at: DateTime<Utc>,
    notes: UpdateReleaseNotes,
}

pub(crate) struct UpdateService {
    storage: DynStorage,
    source: Arc<dyn ReleaseSource>,
    clock: Arc<dyn UpdateClock>,
    current_version: Version,
    download_supported: bool,
    enabled: bool,
    checks_enabled: bool,
    channel_latest: bool,
    state_key: std::borrow::Cow<'static, str>,
    skipped_key: std::borrow::Cow<'static, str>,
    check_lock: tokio::sync::Mutex<()>,
    last_completed_at: tokio::sync::Mutex<Option<Instant>>,
    notes_cache: tokio::sync::Mutex<Vec<CachedReleaseNotes>>,
}

impl UpdateService {
    pub(crate) fn updater(storage: DynStorage, config: &GatewayConfig) -> anyhow::Result<Self> {
        let current_version = match &config.product_version {
            Some(version) => version.clone(),
            None => Version::parse(env!("CARGO_PKG_VERSION"))
                .context("CARGO_PKG_VERSION must be valid SemVer")?,
        };
        let source = UpdaterReleaseSource::from_config(Arc::clone(&storage), config);
        let mut service = Self::new(
            storage,
            Arc::new(source),
            Arc::new(SystemClock),
            current_version,
            config.product_update_download_supported,
            !cfg!(debug_assertions),
        );
        service.enabled = config.product_updates_enabled;
        if let ProductUpdateFeedConfig::ChannelLatest {
            path_prefix,
            expected_edition,
        } = &config.product_update_feed
        {
            service.channel_latest = true;
            // 不将可能无效、含凭据的环境变量原文写入设置键。
            let identity =
                serde_json::to_vec(&(config.product_update_url(), path_prefix, expected_edition))?;
            let namespace = format!(
                "product_update_channel_latest:{}",
                hex::encode(Sha256::digest(identity))
            );
            service.state_key = format!("{namespace}:state").into();
            service.skipped_key = format!("{namespace}:skipped").into();
        }
        Ok(service)
    }

    fn new(
        storage: DynStorage,
        source: Arc<dyn ReleaseSource>,
        clock: Arc<dyn UpdateClock>,
        current_version: Version,
        download_supported: bool,
        checks_enabled: bool,
    ) -> Self {
        Self {
            storage,
            source,
            clock,
            current_version,
            enabled: true,
            download_supported,
            channel_latest: false,
            state_key: UPDATE_STATE_KEY.into(),
            skipped_key: SKIPPED_VERSION_KEY.into(),
            checks_enabled,
            check_lock: tokio::sync::Mutex::new(()),
            last_completed_at: tokio::sync::Mutex::new(None),
            notes_cache: tokio::sync::Mutex::new(Vec::new()),
        }
    }

    fn is_newer(&self, version: &Version) -> bool {
        if self.channel_latest {
            version.cmp_precedence(&self.current_version).is_gt()
        } else {
            version > &self.current_version
        }
    }

    pub(crate) async fn status(&self) -> anyhow::Result<UpdateStatus> {
        // 宿主禁用不同于调试构建：不读写历史候选，也不返回下载能力。
        if !self.enabled {
            return Ok(UpdateStatus {
                current_version: self.current_version.clone(),
                channel: self.current_channel().await?,
                check_status: UpdateCheckStatus::Idle,
                last_success_at: None,
                last_failure: None,
                available_update: None,
                skipped: false,
                download_supported: false,
            });
        }
        let state = self.load_state().await?;
        let channel = self.current_channel().await?;
        self.view(state, channel).await
    }

    #[cfg(test)]
    pub(crate) async fn set_channel(&self, channel: UpdateChannel) -> anyhow::Result<UpdateStatus> {
        self.change_channel(channel, self.revision().await?).await
    }
    async fn revision(&self) -> anyhow::Result<u64> {
        revision(self.storage.settings(), REVISION).await
    }
    async fn change_channel(
        &self,
        channel: UpdateChannel,
        expected: u64,
    ) -> anyhow::Result<UpdateStatus> {
        anyhow::ensure!(self.enabled, "Product updates are disabled");
        let _check = self.check_lock.lock().await;
        let previous = self.current_channel().await.context(PublishError::Read)?;
        let reset = serde_json::to_string(&PersistedUpdateState::default())?;
        let mut changes = vec![(UPDATE_CHANNEL_KEY, channel.as_str())];
        if channel != previous {
            changes.push((&self.state_key, &reset));
            if channel == UpdateChannel::Release
                && self
                    .storage
                    .settings()
                    .get(&self.skipped_key)
                    .await
                    .context(PublishError::Read)?
                    .and_then(|value| Version::parse(value.trim()).ok())
                    .is_some_and(|version| !version.pre.is_empty())
            {
                changes.push((&self.skipped_key, ""));
            }
        }
        publish(self.storage.settings(), REVISION, expected, &changes).await?;
        if channel != previous {
            *self.last_completed_at.lock().await = None;
            self.notes_cache.lock().await.clear();
        }
        self.status().await.context(PublishError::Committed)
    }

    pub(crate) async fn check(&self, mode: UpdateCheckMode) -> anyhow::Result<UpdateStatus> {
        if !self.enabled {
            return self.status().await;
        }
        let queued_at = Instant::now();
        let _check = self.check_lock.lock().await;
        let joined_existing_check = self
            .last_completed_at
            .lock()
            .await
            .is_some_and(|completed_at| completed_at >= queued_at);
        if joined_existing_check {
            return self.status().await;
        }

        let result = self.check_exclusive(mode, self.revision().await?).await;
        *self.last_completed_at.lock().await = Some(Instant::now());
        result
    }

    async fn check_exclusive(
        &self,
        mode: UpdateCheckMode,
        expected: u64,
    ) -> anyhow::Result<UpdateStatus> {
        let now = self.clock.now();
        let channel = self.current_channel().await?;
        let mut state = self.load_state().await?;
        let cached_channel_matches = match state.channel {
            Some(cached) => cached == channel,
            None => state
                .available_update
                .as_ref()
                .is_none_or(|update| channel.allows_version(&update.version)),
        };
        let cached_source_matches = state
            .available_update
            .as_ref()
            .filter(|update| !update.manifest_url.is_empty())
            .is_none_or(|update| {
                (!self.channel_latest || state.manifest_pin.is_some())
                    && self
                        .source
                        .validate_manifest_source(&update.manifest_url)
                        .is_ok()
            });
        if mode == UpdateCheckMode::Automatic && cached_source_matches && cached_channel_matches {
            // 与 view 一致：不高于已安装版本的历史候选不算待安装更新。
            let success_ttl = if state
                .available_update
                .as_ref()
                .is_some_and(|update| self.is_newer(&update.version))
            {
                AVAILABLE_UPDATE_CACHE_TTL
            } else {
                SUCCESS_CACHE_TTL
            };
            if state
                .last_success_at
                .is_some_and(|checked_at| now.signed_duration_since(checked_at) < success_ttl)
            {
                return self.view(state, channel).await;
            }
            if state.last_failure.as_ref().is_some_and(|failure| {
                now.signed_duration_since(failure.attempted_at) < FAILURE_RETRY_DELAY
            }) {
                return self.view(state, channel).await;
            }
        }
        if !cached_channel_matches {
            state = PersistedUpdateState::default();
        }
        if !self.checks_enabled {
            state.channel = Some(channel);
            state.last_failure = Some(UpdateFailure {
                code: "UPDATE_CHECK_DISABLED".to_string(),
                message: "Production update checks are disabled in debug and test builds"
                    .to_string(),
                attempted_at: now,
            });
            publish(
                self.storage.settings(),
                REVISION,
                expected,
                &[(&self.state_key, &serde_json::to_string(&state)?)],
            )
            .await?;
            return self
                .view(state, channel)
                .await
                .context(PublishError::Committed);
        }

        state.channel = Some(channel);
        match self.source.discover(&self.current_version, channel).await {
            Ok(mut available_update) => {
                state.manifest_pin = available_update.as_mut().and_then(|offer| offer.pin.take());
                state.last_success_at = Some(now);
                state.last_failure = None;
                state.available_update = available_update;
            }
            Err(error) => {
                state.last_failure = Some(UpdateFailure {
                    code: error.code.to_string(),
                    message: error.message,
                    attempted_at: now,
                });
            }
        }
        publish(
            self.storage.settings(),
            REVISION,
            expected,
            &[(&self.state_key, &serde_json::to_string(&state)?)],
        )
        .await?;
        self.notes_cache.lock().await.clear();
        self.view(state, channel)
            .await
            .context(PublishError::Committed)
    }

    pub(crate) async fn release_notes(
        &self,
        target_version: Option<&str>,
    ) -> Result<UpdateReleaseNotes, UpdateNotesError> {
        if !self.enabled {
            return Err(UpdateNotesError::new(
                "UPDATE_CHECK_DISABLED",
                "Product updates are disabled",
            ));
        }
        let channel = self.current_channel().await.map_err(|error| {
            UpdateNotesError::new("UPDATE_SETTINGS_UNAVAILABLE", error.to_string())
        })?;

        let requested = target_version.map(str::trim).filter(|raw| !raw.is_empty());
        let offer = if self.channel_latest || requested.is_none() {
            self.status()
                .await
                .map_err(|error| {
                    UpdateNotesError::new("UPDATE_STATE_UNAVAILABLE", error.to_string())
                })?
                .available_update
        } else {
            None
        };
        let target = match requested {
            Some(raw) => {
                let normalized = raw.strip_prefix('v').unwrap_or(raw);
                let parsed = Version::parse(normalized).map_err(|error| {
                    UpdateNotesError::new(
                        "UPDATE_VERSION_INVALID",
                        format!("Invalid version '{raw}': {error}"),
                    )
                })?;
                Some(parsed)
            }
            None => offer.as_ref().map(|update| update.version.clone()),
        };

        let Some(target) = target else {
            return Ok(UpdateReleaseNotes {
                current_version: self.current_version.clone(),
                target_version: None,
                channel,
                entries: Vec::new(),
            });
        };

        if !self.checks_enabled {
            return Err(UpdateNotesError::new(
                "UPDATE_CHECK_DISABLED",
                "Production update checks are disabled in debug and test builds",
            ));
        }

        if self.channel_latest {
            // 只展示发现时随候选保存的说明，不为其他版本或空说明发起未绑定摘要的请求。
            let mut entries = Vec::new();
            if let Some(offer) = offer.filter(|offer| offer.version == target)
                && let Some(notes) = offer.notes.filter(|text| !text.trim().is_empty())
            {
                entries.push(ReleaseNotesEntry {
                    tag_name: format!("v{target}"),
                    prerelease: !target.pre.is_empty(),
                    version: offer.version,
                    published_at: offer.published_at,
                    release_url: offer.release_url,
                    format: "markdown".into(),
                    default_locale: "en".into(),
                    locales: BTreeMap::from([("en".into(), notes)]),
                });
            }
            return Ok(UpdateReleaseNotes {
                current_version: self.current_version.clone(),
                target_version: Some(target),
                channel,
                entries,
            });
        }

        let now = self.clock.now();
        let ttl = chrono::Duration::from_std(RELEASE_NOTES_CACHE_TTL)
            .expect("release notes cache TTL fits chrono::Duration");
        {
            let cache = self.notes_cache.lock().await;
            if let Some(entry) = cache.iter().find(|entry| {
                entry.channel == channel
                    && entry.target_version == target
                    && now.signed_duration_since(entry.fetched_at) < ttl
            }) {
                return Ok(entry.notes.clone());
            }
        }

        let tag = format!("v{target}");
        let entries = if self.is_newer(&target) {
            let range = self
                .source
                .changelog_range(channel, &self.current_version, &target)
                .await
                .map_err(|error| UpdateNotesError::new(error.code, error.message))?;
            if range.is_empty() {
                match self.source.release_notes(&tag).await {
                    Ok(single) => vec![single],
                    Err(error) if error.code == "UPDATE_NOTES_UNAVAILABLE" => Vec::new(),
                    Err(error) => return Err(UpdateNotesError::new(error.code, error.message)),
                }
            } else {
                range
            }
        } else {
            vec![
                self.source
                    .release_notes(&tag)
                    .await
                    .map_err(|error| UpdateNotesError::new(error.code, error.message))?,
            ]
        };

        let notes = UpdateReleaseNotes {
            current_version: self.current_version.clone(),
            target_version: Some(target.clone()),
            channel,
            entries,
        };

        let mut cache = self.notes_cache.lock().await;
        cache.retain(|entry| !(entry.channel == channel && entry.target_version == target));
        if cache.len() >= MAX_NOTES_CACHE_ENTRIES {
            cache.remove(0);
        }
        cache.push(CachedReleaseNotes {
            channel,
            target_version: target,
            fetched_at: now,
            notes: notes.clone(),
        });

        Ok(notes)
    }

    pub(crate) async fn set_skipped_version(
        &self,
        version: Option<&str>,
    ) -> anyhow::Result<UpdateStatus> {
        self.change_skipped(version, self.revision().await?).await
    }
    async fn change_skipped(
        &self,
        version: Option<&str>,
        expected: u64,
    ) -> anyhow::Result<UpdateStatus> {
        anyhow::ensure!(self.enabled, "Product updates are disabled");
        let value = match version {
            Some(version) => Version::parse(version.trim())?.to_string(),
            None => String::new(),
        };
        publish(
            self.storage.settings(),
            REVISION,
            expected,
            &[(&self.skipped_key, &value)],
        )
        .await?;
        self.status().await.context(PublishError::Committed)
    }

    pub(crate) async fn current_channel(&self) -> anyhow::Result<UpdateChannel> {
        let Some(raw) = self.storage.settings().get(UPDATE_CHANNEL_KEY).await? else {
            return Ok(UpdateChannel::default_for_version(&self.current_version));
        };
        if raw.trim().is_empty() {
            return Ok(UpdateChannel::default_for_version(&self.current_version));
        }
        UpdateChannel::parse(&raw)
            .ok_or_else(|| anyhow::anyhow!("stored product update channel is invalid"))
    }

    async fn load_state(&self) -> anyhow::Result<PersistedUpdateState> {
        let Some(raw) = self.storage.settings().get(&self.state_key).await? else {
            return Ok(PersistedUpdateState::default());
        };
        if raw.trim().is_empty() {
            return Ok(PersistedUpdateState::default());
        }
        serde_json::from_str(&raw).context("stored product update state is invalid")
    }

    #[cfg(any(test, feature = "test-support"))]
    async fn save_state(&self, state: &PersistedUpdateState) -> anyhow::Result<()> {
        let value = serde_json::to_string(state)?;
        self.storage.settings().set(&self.state_key, &value).await
    }

    async fn view(
        &self,
        state: PersistedUpdateState,
        channel: UpdateChannel,
    ) -> anyhow::Result<UpdateStatus> {
        let state = if state.channel.is_some_and(|cached| cached != channel) {
            PersistedUpdateState::default()
        } else {
            state
        };
        // 更新缓存跨安装版本保留；历史候选不能继续作为已安装版本或当前通道的可用更新。
        let available_update = state
            .available_update
            .filter(|update| {
                self.is_newer(&update.version)
                    && channel.allows_version(&update.version)
                    && (!self.channel_latest || state.manifest_pin.is_some())
            })
            .map(|mut update| {
                update.pin = state.manifest_pin;
                if !update.manifest_url.is_empty()
                    && let Err(error) = self.source.validate_manifest_source(&update.manifest_url)
                {
                    // 历史检查结果仍可展示，但切换来源后不能绕过新的分发入口。
                    update.manifest_url.clear();
                    update.download_available = false;
                    update.download_error = Some(error.message);
                }
                update
            });
        let skipped_version = self
            .storage
            .settings()
            .get(&self.skipped_key)
            .await?
            .and_then(|value| Version::parse(value.trim()).ok());
        let skipped = available_update
            .as_ref()
            .is_some_and(|update| skipped_version.as_ref() == Some(&update.version));
        let check_status = if state.last_failure.is_some() {
            UpdateCheckStatus::Error
        } else if available_update.is_some() {
            UpdateCheckStatus::Available
        } else if state.last_success_at.is_some() {
            UpdateCheckStatus::UpToDate
        } else {
            UpdateCheckStatus::Idle
        };
        Ok(UpdateStatus {
            current_version: self.current_version.clone(),
            channel,
            check_status,
            last_success_at: state.last_success_at,
            last_failure: state.last_failure,
            available_update,
            skipped,
            download_supported: self.download_supported,
        })
    }

    /// 供桌面 E2E 持 check_lock 写入当前时钟的新鲜候选状态，与后台自动检查互斥并命中缓存。
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) async fn seed_e2e_available_update(
        &self,
        version: &str,
        release_url: &str,
        manifest_url: &str,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(self.enabled, "Product updates are disabled");
        let version = Version::parse(version)?;
        let _check = self.check_lock.lock().await;
        let channel = self.current_channel().await?;
        let now = self.clock.now();
        let state = PersistedUpdateState {
            channel: Some(channel),
            last_success_at: Some(now),
            last_failure: None,
            manifest_pin: None,
            available_update: Some(AvailableUpdate {
                notes: None,
                pin: None,
                version,
                published_at: now - chrono::Duration::days(1),
                release_url: release_url.to_string(),
                manifest_url: manifest_url.to_string(),
                download_available: true,
                download_error: None,
            }),
        };
        self.save_state(&state).await?;
        *self.last_completed_at.lock().await = Some(Instant::now());
        Ok(())
    }
}

impl AdminService {
    /// 重新获取并验证发现时固定的清单；调用方必须直接使用返回值，不再请求清单。
    pub async fn verified_product_update_manifest(
        &self,
        channel: UpdateChannel,
        update: &AvailableUpdate,
    ) -> anyhow::Result<serde_json::Value> {
        anyhow::ensure!(
            self.gw.config.product_updates_enabled
                && self.gw.config.product_update_download_supported,
            "Product updates are disabled"
        );
        UpdaterReleaseSource::from_config(self.gw.storage.clone(), &self.gw.config)
            .download_manifest(channel, update)
            .await
            .map_err(|error| anyhow::anyhow!(error.message))
    }

    pub async fn get_update_status(&self) -> anyhow::Result<UpdateStatus> {
        self.update_service().status().await
    }

    pub async fn check_for_updates(&self, mode: UpdateCheckMode) -> anyhow::Result<UpdateStatus> {
        self.update_service().check(mode).await
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn seed_e2e_available_update(
        &self,
        version: &str,
        release_url: &str,
        manifest_url: &str,
    ) -> anyhow::Result<()> {
        self.update_service()
            .seed_e2e_available_update(version, release_url, manifest_url)
            .await
    }

    pub async fn set_update_channel(&self, channel: UpdateChannel) -> anyhow::Result<UpdateStatus> {
        self.compare_update_channel(channel, self.update_revision().await?)
            .await
    }
    pub async fn update_revision(&self) -> anyhow::Result<u64> {
        self.update_service().revision().await
    }
    pub async fn compare_skipped(
        &self,
        version: Option<&str>,
        expected: u64,
    ) -> anyhow::Result<UpdateStatus> {
        self.update_service()
            .change_skipped(version, expected)
            .await
    }
    pub async fn compare_check(
        &self,
        mode: UpdateCheckMode,
        expected: u64,
    ) -> anyhow::Result<UpdateStatus> {
        let service = self.update_service();
        let _guard = service.check_lock.lock().await;
        if service.revision().await? != expected {
            return Err(PublishError::Conflict.into());
        }
        if !service.enabled {
            return service.status().await;
        }
        service.check_exclusive(mode, expected).await
    }
    pub async fn compare_update_channel(
        &self,
        channel: UpdateChannel,
        expected: u64,
    ) -> anyhow::Result<UpdateStatus> {
        let status = self
            .update_service()
            .change_channel(channel, expected)
            .await?;
        self.gw
            .marketplace
            .sync_official_prerelease(channel == UpdateChannel::Beta)
            .await
            .context(PublishError::Committed)?;
        self.gw.marketplace.spawn_source_refresh(
            &self.gw,
            stravia_core::plugin::marketplace::OFFICIAL_SOURCE_ID.to_owned(),
        );
        Ok(status)
    }

    pub async fn set_skipped_update_version(
        &self,
        version: Option<&str>,
    ) -> anyhow::Result<UpdateStatus> {
        self.update_service().set_skipped_version(version).await
    }

    pub async fn get_update_release_notes(
        &self,
        target_version: Option<&str>,
    ) -> Result<UpdateReleaseNotes, UpdateNotesError> {
        self.update_service().release_notes(target_version).await
    }
}

fn map_notes_not_found(error: SourceError) -> SourceError {
    if error.code == "UPDATE_UPSTREAM_FAILED" && error.message.contains("404") {
        SourceError::new(
            "UPDATE_NOTES_UNAVAILABLE",
            "Release notes are not available from the update source",
        )
    } else {
        error
    }
}

fn validate_release_notes_item(
    item: RemoteReleaseNotesItem,
) -> Result<ReleaseNotesEntry, SourceError> {
    require_https(&item.html_url, "Release notes URL")?;
    Ok(ReleaseNotesEntry {
        version: item.version,
        tag_name: item.tag_name,
        prerelease: item.prerelease,
        published_at: item.published_at,
        release_url: item.html_url,
        format: item.format,
        default_locale: item.default_locale,
        locales: item.locales,
    })
}

fn select_release(
    current: &Version,
    channel: UpdateChannel,
    releases: impl IntoIterator<Item = RemoteRelease>,
) -> Option<RemoteRelease> {
    releases
        .into_iter()
        .filter(|release| {
            release.version > *current && (channel == UpdateChannel::Beta || !release.prerelease)
        })
        .max_by(|left, right| left.version.cmp(&right.version))
}

fn validate_release(release: ReleaseEntry) -> Option<RemoteRelease> {
    if release.draft || require_https(&release.html_url, "Release URL").is_err() {
        return None;
    }
    let version = Version::parse(
        release
            .tag_name
            .strip_prefix('v')
            .unwrap_or(&release.tag_name),
    )
    .ok()?;
    if release.prerelease != !version.pre.is_empty() {
        return None;
    }
    let published_at = release.published_at?;
    let manifest_urls = release
        .assets
        .into_iter()
        .filter(|asset| asset.name == MANIFEST_ASSET_NAME)
        .map(|asset| asset.browser_download_url)
        .collect::<Vec<_>>();
    let manifest_url = match manifest_urls.as_slice() {
        [] => None,
        [url] if require_https(url, "manifest URL").is_ok() => Some(url.clone()),
        _ => return None,
    };
    Some(RemoteRelease {
        version,
        prerelease: release.prerelease,
        published_at,
        release_url: release.html_url,
        manifest_url,
    })
}

fn validate_manifest(release: &RemoteRelease, manifest: UpdateManifest) -> Result<(), SourceError> {
    if manifest.version != release.version {
        return Err(SourceError::new(
            "UPDATE_MANIFEST_VERSION_MISMATCH",
            format!(
                "Update manifest version {} does not match Release {}",
                manifest.version, release.version
            ),
        ));
    }
    require_https(&manifest.release_notes_url, "Release notes URL")?;
    if manifest.release_notes_url != release.release_url {
        return Err(SourceError::new(
            "UPDATE_MANIFEST_RELEASE_MISMATCH",
            "Update manifest Release notes URL does not match the selected Release",
        ));
    }

    let keys = manifest
        .platforms
        .0
        .keys()
        .map(String::as_str)
        .collect::<HashSet<_>>();
    for required in REQUIRED_PLATFORMS {
        if !keys.contains(required) {
            return Err(SourceError::new(
                "UPDATE_MANIFEST_PLATFORM_MISSING",
                format!("Update manifest is missing platform {required}"),
            ));
        }
    }
    if keys.len() != REQUIRED_PLATFORMS.len() {
        return Err(SourceError::new(
            "UPDATE_MANIFEST_PLATFORM_INVALID",
            "Update manifest contains an unsupported platform",
        ));
    }
    for (platform, asset) in manifest.platforms.0 {
        require_https(&asset.url, &format!("asset URL for {platform}"))?;
        if asset.signature.trim().is_empty() {
            return Err(SourceError::new(
                "UPDATE_MANIFEST_SIGNATURE_MISSING",
                format!("Update manifest signature is missing for {platform}"),
            ));
        }
    }
    Ok(())
}

fn require_https(url: &str, label: &str) -> Result<(), SourceError> {
    let parsed = reqwest::Url::parse(url).map_err(|error| {
        SourceError::new("UPDATE_URL_INVALID", format!("Invalid {label}: {error}"))
    })?;
    if parsed.scheme() != "https" || parsed.host_str().is_none() {
        return Err(SourceError::new(
            "UPDATE_URL_INVALID",
            format!("{label} must use HTTPS"),
        ));
    }
    Ok(())
}

fn format_connectivity_error(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        "Update source request timed out".to_string()
    } else if error.is_connect() {
        "Unable to connect to the update source".to_string()
    } else {
        error.to_string()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

    use axum::Router;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use stravia_core::storage::MemoryStorage;

    use super::*;

    const RELEASE_URL: &str = "https://github.com/Stravia-AI/StraviaPlatform/releases/tag/v1.2.0";
    const MANIFEST_URL: &str = "https://updates.example.com/api/v1/releases/v1.2.0/manifest.json";

    struct FakeClock(AtomicI64);

    impl FakeClock {
        fn new(now: &str) -> Self {
            Self(AtomicI64::new(
                DateTime::parse_from_rfc3339(now)
                    .unwrap()
                    .timestamp_millis(),
            ))
        }

        fn advance(&self, duration: chrono::Duration) {
            self.0
                .fetch_add(duration.num_milliseconds(), Ordering::SeqCst);
        }
    }

    impl UpdateClock for FakeClock {
        fn now(&self) -> DateTime<Utc> {
            DateTime::from_timestamp_millis(self.0.load(Ordering::SeqCst))
                .expect("fake clock timestamp is valid")
        }
    }

    enum ReleaseReply {
        Releases(Vec<RemoteRelease>),
        Error(&'static str),
    }

    struct FakeSource {
        replies: tokio::sync::Mutex<VecDeque<ReleaseReply>>,
        calls: AtomicUsize,
        manifest_calls: tokio::sync::Mutex<Vec<String>>,
        changelog_calls: AtomicUsize,
        single_note_calls: AtomicUsize,
        changelog_entries: tokio::sync::Mutex<Vec<ReleaseNotesEntry>>,
        single_note: tokio::sync::Mutex<Option<ReleaseNotesEntry>>,
        delay: Duration,
    }

    impl FakeSource {
        fn new(replies: impl IntoIterator<Item = ReleaseReply>) -> Self {
            Self {
                replies: tokio::sync::Mutex::new(replies.into_iter().collect()),
                calls: AtomicUsize::new(0),
                manifest_calls: tokio::sync::Mutex::new(Vec::new()),
                changelog_calls: AtomicUsize::new(0),
                single_note_calls: AtomicUsize::new(0),
                changelog_entries: tokio::sync::Mutex::new(Vec::new()),
                single_note: tokio::sync::Mutex::new(None),
                delay: Duration::ZERO,
            }
        }

        fn delayed(replies: impl IntoIterator<Item = ReleaseReply>) -> Self {
            Self {
                replies: tokio::sync::Mutex::new(replies.into_iter().collect()),
                calls: AtomicUsize::new(0),
                manifest_calls: tokio::sync::Mutex::new(Vec::new()),
                changelog_calls: AtomicUsize::new(0),
                single_note_calls: AtomicUsize::new(0),
                changelog_entries: tokio::sync::Mutex::new(Vec::new()),
                single_note: tokio::sync::Mutex::new(None),
                delay: Duration::from_millis(30),
            }
        }
    }

    #[async_trait]
    impl ReleaseSource for FakeSource {
        async fn releases(&self) -> Result<Vec<RemoteRelease>, SourceError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(self.delay).await;
            match self.replies.lock().await.pop_front().expect("fake reply") {
                ReleaseReply::Releases(releases) => Ok(releases),
                ReleaseReply::Error(message) => {
                    Err(SourceError::new("UPDATE_REQUEST_FAILED", message))
                }
            }
        }

        async fn manifest(&self, url: &str) -> Result<UpdateManifest, SourceError> {
            self.manifest_calls.lock().await.push(url.to_string());
            if let Some(tag) = url
                .strip_prefix("https://updates.example.com/api/v1/releases/")
                .and_then(|rest| rest.strip_suffix("/manifest.json"))
                && let Some(version) = tag.strip_prefix('v')
                && version != "1.2.0"
            {
                let release_url =
                    format!("https://github.com/Stravia-AI/StraviaPlatform/releases/tag/{tag}");
                return Ok(valid_manifest(version, &release_url));
            }
            Ok(valid_manifest("1.2.0", RELEASE_URL))
        }

        async fn changelog_range(
            &self,
            _channel: UpdateChannel,
            _from: &Version,
            _to: &Version,
        ) -> Result<Vec<ReleaseNotesEntry>, SourceError> {
            self.changelog_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.changelog_entries.lock().await.clone())
        }

        async fn release_notes(&self, tag: &str) -> Result<ReleaseNotesEntry, SourceError> {
            self.single_note_calls.fetch_add(1, Ordering::SeqCst);
            self.single_note.lock().await.clone().ok_or_else(|| {
                SourceError::new(
                    "UPDATE_NOTES_UNAVAILABLE",
                    format!("No release notes for {tag}"),
                )
            })
        }

        fn validate_manifest_source(&self, url: &str) -> Result<(), SourceError> {
            UpdaterBaseUrl::parse(Some("https://updates.example.com"), false)?
                .validate_manifest_source(url)
        }
    }

    fn release(version: &str, prerelease: bool) -> RemoteRelease {
        RemoteRelease {
            version: Version::parse(version).unwrap(),
            prerelease,
            published_at: DateTime::parse_from_rfc3339("2026-09-01T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            release_url: RELEASE_URL.to_string(),
            manifest_url: Some(MANIFEST_URL.to_string()),
        }
    }

    fn versioned_release(version: &str, prerelease: bool) -> RemoteRelease {
        let tag = format!("v{version}");
        RemoteRelease {
            version: Version::parse(version).unwrap(),
            prerelease,
            published_at: DateTime::parse_from_rfc3339("2026-09-01T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            release_url: format!(
                "https://github.com/Stravia-AI/StraviaPlatform/releases/tag/{tag}"
            ),
            manifest_url: Some(format!(
                "https://updates.example.com/api/v1/releases/{tag}/manifest.json"
            )),
        }
    }

    fn release_entry_json(tag: &str, manifest_url: &str) -> serde_json::Value {
        serde_json::json!({
            "tag_name": tag,
            "draft": false,
            "prerelease": false,
            "published_at": "2026-09-01T00:00:00Z",
            "html_url": format!("https://github.com/Stravia-AI/StraviaPlatform/releases/tag/{tag}"),
            "assets": [{
                "name": MANIFEST_ASSET_NAME,
                "browser_download_url": manifest_url,
            }],
        })
    }

    fn valid_manifest(version: &str, release_url: &str) -> UpdateManifest {
        UpdateManifest {
            version: Version::parse(version).unwrap(),
            pub_date: Some(Utc::now()),
            release_notes_url: release_url.to_string(),
            platforms: UniquePlatforms(
                REQUIRED_PLATFORMS
                    .into_iter()
                    .map(|platform| {
                        (
                            platform.to_string(),
                            ManifestPlatform {
                                url: format!("https://example.invalid/{platform}"),
                                signature: "signed".to_string(),
                            },
                        )
                    })
                    .collect(),
            ),
        }
    }

    async fn local_http_source(router: Router) -> (UpdaterReleaseSource, reqwest::Client, String) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
        let source = UpdaterReleaseSource {
            storage,
            feed: ProductUpdateFeedConfig::default(),
            base_url: None,
            allow_http: true,
            system_proxy_source: stravia_core::config::SystemProxySource::Environment,
        };
        let client = source.client().await.unwrap();
        (source, client, format!("http://{address}"))
    }

    fn service(source: Arc<FakeSource>, clock: Arc<FakeClock>, current: &str) -> UpdateService {
        let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
        UpdateService::new(
            storage,
            source,
            clock,
            Version::parse(current).unwrap(),
            true,
            true,
        )
    }

    #[tokio::test]
    async fn persisted_github_manifest_is_routed_through_the_configured_update_source() {
        let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
        storage
            .settings()
            .set(
                UPDATE_STATE_KEY,
                &serde_json::json!({
                    "last_success_at": "2026-09-01T00:00:00Z",
                    "last_failure": null,
                    "available_update": {
                        "version": "1.2.0",
                        "published_at": "2026-09-01T00:00:00Z",
                        "release_url": RELEASE_URL,
                        "manifest_url": "https://github.com/Stravia-AI/StraviaPlatform/releases/download/v1.2.0/stravia-updater.json",
                        "download_available": true,
                        "download_error": null
                    }
                })
                .to_string(),
            )
            .await
            .unwrap();
        let source = Arc::new(UpdaterReleaseSource::new(
            Arc::clone(&storage),
            Some("https://updates.example.com".to_string()),
            stravia_core::config::SystemProxySource::Environment,
        ));
        let service = UpdateService::new(
            Arc::clone(&storage),
            source,
            Arc::new(FakeClock::new("2026-09-01T00:01:00Z")),
            Version::parse("1.0.0").unwrap(),
            true,
            true,
        );

        let cached = service.status().await.unwrap().available_update.unwrap();
        assert!(!cached.download_available);
        assert!(cached.manifest_url.is_empty());

        let refreshed = UpdateService::new(
            storage,
            Arc::new(FakeSource::new([ReleaseReply::Releases(vec![release(
                "1.2.0", false,
            )])])),
            Arc::new(FakeClock::new("2026-09-01T00:01:00Z")),
            Version::parse("1.0.0").unwrap(),
            true,
            true,
        );
        let update = refreshed
            .check(UpdateCheckMode::Automatic)
            .await
            .unwrap()
            .available_update
            .unwrap();
        assert_eq!(update.manifest_url, MANIFEST_URL);
        assert!(update.download_available);
    }

    #[tokio::test]
    async fn cached_download_is_available_only_for_its_current_configured_source() {
        let existing = service(
            Arc::new(FakeSource::new([ReleaseReply::Releases(vec![release(
                "1.2.0", false,
            )])])),
            Arc::new(FakeClock::new("2026-09-01T00:00:00Z")),
            "1.0.0",
        );
        existing.check(UpdateCheckMode::Manual).await.unwrap();

        for (base, expected_download) in [
            (None, false),
            (Some("https://another-updater.example.com"), false),
            (Some("https://updates.example.com"), true),
        ] {
            let current = UpdateService::new(
                Arc::clone(&existing.storage),
                Arc::new(UpdaterReleaseSource::new(
                    Arc::clone(&existing.storage),
                    base.map(str::to_string),
                    stravia_core::config::SystemProxySource::Environment,
                )),
                Arc::new(FakeClock::new("2026-09-01T00:01:00Z")),
                Version::parse("1.0.0").unwrap(),
                true,
                true,
            );
            let update = current.status().await.unwrap().available_update.unwrap();
            assert_eq!(update.download_available, expected_download, "{base:?}");
            assert_eq!(
                update.manifest_url,
                if expected_download { MANIFEST_URL } else { "" },
                "{base:?}"
            );
        }
    }

    #[tokio::test]
    async fn disabled_host_ignores_cached_offers_and_never_contacts_the_source() {
        let source = Arc::new(FakeSource::new([]));
        let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
        let seed = UpdateService::updater(storage.clone(), &GatewayConfig::default()).unwrap();
        seed.seed_e2e_available_update("999.0.0", RELEASE_URL, MANIFEST_URL)
            .await
            .unwrap();
        let cached = storage.settings().get(UPDATE_STATE_KEY).await.unwrap();
        let service = UpdateService {
            source: source.clone(),
            checks_enabled: true,
            ..UpdateService::updater(
                storage.clone(),
                &GatewayConfig {
                    product_updates_enabled: false,
                    product_update_download_supported: true,
                    ..Default::default()
                },
            )
            .unwrap()
        };
        for status in [
            service.status().await.unwrap(),
            service.check(UpdateCheckMode::Automatic).await.unwrap(),
            service.check(UpdateCheckMode::Manual).await.unwrap(),
        ] {
            assert_eq!(status.check_status, UpdateCheckStatus::Idle);
            assert!(status.available_update.is_none());
            assert!(!status.download_supported);
        }
        assert!(service.release_notes(Some("999.0.0")).await.is_err());
        assert!(service.set_channel(UpdateChannel::Beta).await.is_err());
        assert!(service.set_skipped_version(Some("999.0.0")).await.is_err());
        assert_eq!(source.calls.load(Ordering::SeqCst), 0);
        assert_eq!(source.changelog_calls.load(Ordering::SeqCst), 0);
        assert_eq!(source.single_note_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            storage.settings().get(UPDATE_STATE_KEY).await.unwrap(),
            cached
        );
    }

    #[cfg(debug_assertions)]
    #[tokio::test]
    async fn debug_builds_report_update_checks_as_disabled() {
        let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
        let service = UpdateService::updater(storage, &GatewayConfig::default()).unwrap();

        let status = service.check(UpdateCheckMode::Manual).await.unwrap();
        assert_eq!(status.check_status, UpdateCheckStatus::Error);
        assert_eq!(
            status.last_failure.map(|failure| failure.code),
            Some("UPDATE_CHECK_DISABLED".to_string())
        );
    }

    #[cfg(debug_assertions)]
    #[tokio::test]
    async fn e2e_seeded_update_survives_subsequent_automatic_check_in_debug_build() {
        let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
        let service = UpdateService::updater(
            storage,
            &GatewayConfig {
                product_update_download_supported: true,
                update_source_url: Some("https://updates.example.com".to_string()),
                ..Default::default()
            },
        )
        .unwrap();

        service
            .seed_e2e_available_update(
                "9.9.9",
                "https://github.com/Stravia-AI/StraviaPlatform/releases/tag/v9.9.9",
                "https://updates.example.com/api/v1/releases/v9.9.9/manifest.json",
            )
            .await
            .unwrap();

        let status = service.check(UpdateCheckMode::Automatic).await.unwrap();
        assert_eq!(status.check_status, UpdateCheckStatus::Available);
        assert_eq!(status.last_failure, None);
        assert!(status.download_supported);
        let available = status.available_update.expect("seeded update preserved");
        assert_eq!(available.version, Version::new(9, 9, 9));
        assert!(available.download_available);
    }

    #[test]
    fn release_filter_rejects_drafts_invalid_tags_and_non_https_urls() {
        let release = |tag_name: &str, draft: bool, html_url: &str| ReleaseEntry {
            tag_name: tag_name.to_string(),
            draft,
            prerelease: false,
            published_at: DateTime::parse_from_rfc3339("2026-09-01T00:00:00Z")
                .ok()
                .map(|value| value.with_timezone(&Utc)),
            html_url: html_url.to_string(),
            assets: vec![],
        };

        assert!(validate_release(release("1.2.0", true, RELEASE_URL)).is_none());
        assert!(validate_release(release("not-semver", false, RELEASE_URL)).is_none());
        assert!(validate_release(release("1.2.0", false, "http://example.invalid")).is_none());
        let with_manifest = |manifest_url: &str| ReleaseEntry {
            tag_name: "1.2.0".to_string(),
            draft: false,
            prerelease: false,
            published_at: Some(
                DateTime::parse_from_rfc3339("2026-09-01T00:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc),
            ),
            html_url: RELEASE_URL.to_string(),
            assets: vec![ReleaseAsset {
                name: MANIFEST_ASSET_NAME.to_string(),
                browser_download_url: manifest_url.to_string(),
            }],
        };
        assert!(validate_release(with_manifest("http://example.invalid/manifest.json")).is_none());
        assert_eq!(
            validate_release(with_manifest(MANIFEST_URL))
                .unwrap()
                .manifest_url
                .as_deref(),
            Some(MANIFEST_URL)
        );
    }

    #[test]
    fn update_source_base_url_requires_https_and_builds_paginated_release_urls() {
        let base =
            UpdaterBaseUrl::parse(Some("https://updates.example.com/distribution"), false).unwrap();
        assert_eq!(
            base.releases_url(3).unwrap().as_str(),
            "https://updates.example.com/distribution/api/v1/releases?per_page=100&page=3"
        );

        let trailing =
            UpdaterBaseUrl::parse(Some("https://updates.example.com/distribution/"), false)
                .unwrap();
        assert_eq!(
            trailing.releases_url(1).unwrap().as_str(),
            "https://updates.example.com/distribution/api/v1/releases?per_page=100&page=1"
        );

        let root = UpdaterBaseUrl::parse(Some("https://updates.example.com/"), false).unwrap();
        assert_eq!(
            root.releases_url(1).unwrap().as_str(),
            "https://updates.example.com/api/v1/releases?per_page=100&page=1"
        );

        for invalid in [
            "",
            "  ",
            "http://updates.example.com",
            "updates.example.com",
            "https://user:secret@updates.example.com",
            "https://updates.example.com?token=1",
            "https://updates.example.com#fragment",
        ] {
            assert_eq!(
                UpdaterBaseUrl::parse(Some(invalid), false)
                    .unwrap_err()
                    .code,
                "UPDATE_SOURCE_INVALID",
                "{invalid}"
            );
        }
        assert!(UpdaterBaseUrl::parse(Some("http://127.0.0.1:8080"), true).is_ok());
    }

    #[tokio::test]
    async fn invalid_explicit_update_source_is_reported_as_a_check_failure() {
        for configured in [
            "",
            "  ",
            "http://updates.example.com",
            "updates.example.com",
        ] {
            let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
            let source = Arc::new(UpdaterReleaseSource::new(
                Arc::clone(&storage),
                Some(configured.to_string()),
                stravia_core::config::SystemProxySource::Environment,
            ));
            let service = UpdateService::new(
                storage,
                source,
                Arc::new(FakeClock::new("2026-09-05T00:00:00Z")),
                Version::parse("1.0.0").unwrap(),
                true,
                true,
            );

            let status = service.check(UpdateCheckMode::Manual).await.unwrap();
            assert_eq!(status.check_status, UpdateCheckStatus::Error);
            assert_eq!(
                status
                    .last_failure
                    .as_ref()
                    .map(|failure| failure.code.as_str()),
                Some("UPDATE_SOURCE_INVALID")
            );
            assert!(status.available_update.is_none());
        }
    }

    #[tokio::test]
    async fn discovery_fetches_the_service_manifest_and_keeps_the_github_release_url() {
        let available = release("1.2.0", false);
        let source = Arc::new(FakeSource::new([ReleaseReply::Releases(vec![available])]));
        let clock = Arc::new(FakeClock::new("2026-09-05T00:00:00Z"));
        let service = service(Arc::clone(&source), clock, "1.0.0");

        let status = service.check(UpdateCheckMode::Manual).await.unwrap();
        let update = status.available_update.expect("available update");
        assert_eq!(update.release_url, RELEASE_URL);
        assert_eq!(update.manifest_url, MANIFEST_URL);
        assert!(update.download_available);
        let manifest_calls = source.manifest_calls.lock().await;
        assert_eq!(manifest_calls.len(), 1);
        assert_eq!(manifest_calls[0], MANIFEST_URL);
    }

    fn channel_config(prefix: &str) -> GatewayConfig {
        GatewayConfig {
            product_update_feed: ProductUpdateFeedConfig::ChannelLatest {
                path_prefix: prefix.into(),
                expected_edition: Some("example".into()),
            },
            update_source_url: Some("https://updates.example.com/dist".into()),
            ..Default::default()
        }
    }

    fn channel_fixture(root: &str, channel: &str) -> (serde_json::Value, serde_json::Value) {
        use serde_json::json;
        let platforms = REQUIRED_PLATFORMS
            .into_iter()
            .map(|key| {
                (
                    key,
                    json!({
                        "url": format!("{root}/v1.2.0/assets/{key}.zip"), "signature": "signed",
                        "sha256": "a".repeat(64), "size": 100,
                    }),
                )
            })
            .collect::<BTreeMap<_, _>>();
        let manifest = json!({
            "edition": "example", "version": "1.2.0", "tag": "v1.2.0", "channel": channel,
            "repo_id": 42, "notes": "Notes", "pub_date": "2026-09-05T00:00:00Z", "platforms": platforms,
        });
        let latest = json!({
            "edition": "example", "version": "1.2.0", "tag": "v1.2.0", "channel": channel,
            "manifest_url": format!("{root}/v1.2.0/manifest.json"), "release_url": null,
            "manifest_sig_url": format!("{root}/v1.2.0/manifest.json.sig"),
            "manifest_sha256": hex::encode(Sha256::digest(manifest.to_string())),
        });
        (latest, manifest)
    }

    #[tokio::test]
    async fn channel_latest_requests_only_the_selected_channel_and_newer_manifest() {
        let router = Router::new()
            .route(
                "/dist/custom/beta/latest",
                get(|headers: axum::http::HeaderMap| async move {
                    let root = format!("http://{}/dist/custom", headers["host"].to_str().unwrap());
                    axum::Json(channel_fixture(&root, "beta").0)
                }),
            )
            .route(
                "/dist/custom/v1.2.0/manifest.json",
                get(|headers: axum::http::HeaderMap| async move {
                    let root = format!("http://{}/dist/custom", headers["host"].to_str().unwrap());
                    axum::Json(channel_fixture(&root, "beta").1)
                }),
            );
        let (mut source, _, base) = local_http_source(router).await;
        source.base_url = Some(format!("{base}/dist"));
        source.feed = channel_config("/custom").product_update_feed;
        let update = source
            .discover(&Version::new(1, 1, 0), UpdateChannel::Beta)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            update.manifest_url,
            format!("{base}/dist/custom/v1.2.0/manifest.json")
        );
        assert!(update.download_available);
        assert_eq!(update.notes.as_deref(), Some("Notes"));
        let verified = source
            .download_manifest(UpdateChannel::Beta, &update)
            .await
            .unwrap();
        assert_eq!(verified["version"], "1.2.0");
        let mut mismatched = update.clone();
        mismatched.pin.as_mut().unwrap().edition = "other".into();
        assert!(
            source
                .download_manifest(UpdateChannel::Beta, &mismatched)
                .await
                .is_err()
        );
        assert_eq!(
            update.published_at.to_rfc3339(),
            "2026-09-05T00:00:00+00:00"
        );
        for version in [Version::new(1, 2, 0), Version::new(2, 0, 0)] {
            assert!(
                source
                    .discover(&version, UpdateChannel::Beta)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[tokio::test]
    async fn beta_feed_revalidates_cached_release_without_rewriting_its_channel() {
        let reads = Arc::new(AtomicUsize::new(0));
        let router = Router::new()
            .route(
                "/custom/beta/latest",
                get(|headers: axum::http::HeaderMap| async move {
                    let root = format!("http://{}/custom", headers["host"].to_str().unwrap());
                    let mut latest = channel_fixture(&root, "release").0;
                    latest["channel"] = "beta".into();
                    axum::Json(latest)
                }),
            )
            .route(
                "/custom/v1.2.0/manifest.json",
                get(move |headers: axum::http::HeaderMap| {
                    let tampered = reads.fetch_add(1, Ordering::SeqCst) >= 2;
                    async move {
                        let root = format!("http://{}/custom", headers["host"].to_str().unwrap());
                        let mut manifest = channel_fixture(&root, "release").1;
                        if tampered {
                            manifest["channel"] = "beta".into();
                        }
                        axum::Json(manifest)
                    }
                }),
            );
        let (source, _, base) = local_http_source(router).await;
        let dir = tempfile::tempdir().unwrap();
        let config = GatewayConfig {
            data_dir: dir.path().to_owned(),
            update_source_url: Some(base),
            product_version: Some(Version::parse("1.2.0-beta.1").unwrap()),
            product_updates_enabled: true,
            product_update_download_supported: true,
            ..channel_config("/custom")
        };
        let service = UpdateService {
            checks_enabled: true,
            ..UpdateService::updater(source.storage.clone(), &config).unwrap()
        };
        let status = service.check(UpdateCheckMode::Manual).await.unwrap();
        assert_eq!(status.channel, UpdateChannel::Beta);
        assert_eq!(status.check_status, UpdateCheckStatus::Available);
        let gateway = stravia_core::Gateway::from_storage(config, source.storage)
            .await
            .unwrap();
        let admin = AdminService::new(gateway.clone());
        let cached = admin
            .get_update_status()
            .await
            .unwrap()
            .available_update
            .unwrap();
        assert_eq!(cached.version, Version::new(1, 2, 0));
        assert_eq!(cached.pin.as_ref().unwrap().channel, UpdateChannel::Beta);
        let mut mismatched = cached.clone();
        mismatched.pin.as_mut().unwrap().channel = UpdateChannel::Release;
        assert!(
            admin
                .verified_product_update_manifest(UpdateChannel::Beta, &mismatched)
                .await
                .is_err()
        );
        let verified = admin
            .verified_product_update_manifest(UpdateChannel::Beta, &cached)
            .await
            .unwrap();
        assert_eq!(verified["channel"], "release");
        assert!(
            admin
                .verified_product_update_manifest(UpdateChannel::Beta, &cached)
                .await
                .is_err()
        );
        gateway.shutdown().await;
    }

    #[test]
    fn channel_metadata_rejects_wrong_identity_and_untrusted_urls() {
        let root = "https://updates.example.com/dist/custom";
        let feed = ChannelFeed {
            root: root.into(),
            expected_edition: Some("example"),
        };
        let (latest, manifest) = channel_fixture(root, "release");
        assert_eq!(
            feed.validate_latest(
                &serde_json::from_value(latest.clone()).unwrap(),
                UpdateChannel::Beta
            )
            .unwrap_err()
            .code,
            "UPDATE_RESPONSE_INVALID"
        );
        for (key, value) in [
            ("edition", "other"),
            ("channel", "beta"),
            ("tag", "v1.0.0"),
            ("manifest_url", MANIFEST_URL),
            (
                "manifest_url",
                "https://other.invalid/dist/custom/v1.2.0/manifest.json",
            ),
            (
                "manifest_sig_url",
                "https://other.invalid/manifest.json.sig",
            ),
            ("release_url", RELEASE_URL),
            ("release_url", "blob:https://updates.example.com/release"),
        ] {
            let mut invalid = latest.clone();
            invalid[key] = value.into();
            assert!(
                feed.validate_latest(
                    &serde_json::from_value(invalid).unwrap(),
                    UpdateChannel::Release
                )
                .is_err(),
                "{key}"
            );
        }
        let validate = |raw: &serde_json::Value| {
            let (manifest, _) = parse_channel_manifest(&serde_json::to_vec(raw).unwrap())?;
            feed.validate_manifest(&manifest, UpdateChannel::Release, &Version::new(1, 2, 0))
        };
        validate(&manifest).unwrap();
        let mut missing_notes = manifest.clone();
        missing_notes.as_object_mut().unwrap().remove("notes");
        assert!(validate(&missing_notes).is_err());
        for (pointer, value) in [
            ("/edition", "other"),
            ("/channel", "beta"),
            ("/tag", "v1.2.1"),
            ("/platforms/windows-aarch64/signature", " "),
            (
                "/platforms/windows-aarch64/url",
                "https://other.invalid/file",
            ),
            (
                "/platforms/windows-aarch64/url",
                "https://updates.example.com/dist/custom/v1.2.0/assets/file?query",
            ),
        ] {
            let mut invalid = manifest.clone();
            *invalid.pointer_mut(pointer).unwrap() = value.into();
            assert_eq!(
                validate(&invalid).unwrap_err().code,
                "UPDATE_RESPONSE_INVALID",
                "{pointer}"
            );
        }
        let mut invalid = manifest.clone();
        let platform = &manifest["platforms"]["linux-x86_64"];
        invalid["platforms"]["linux-x86_64"] = serde_json::json!([
            platform["url"],
            platform["signature"],
            platform["sha256"],
            platform["size"]
        ]);
        assert!(validate(&invalid).is_err());
        invalid["platforms"] = serde_json::json!([]);
        assert!(validate(&invalid).is_err());
        assert!(parse_channel_manifest(b"[]").is_err());
        assert!(parse_latest(b"[]").is_err());
        let mut invalid = latest;
        invalid["assets"] = serde_json::json!([[
            "linux-x86_64.zip",
            platform["url"],
            platform["sha256"],
            platform["size"]
        ]]);
        assert!(parse_latest(&serde_json::to_vec(&invalid).unwrap()).is_err());
        let mut dynamic = manifest.clone();
        dynamic["url"] = "https://other.invalid/file".into();
        dynamic["signature"] = "signed".into();
        assert!(validate(&dynamic).is_err());
        let mut missing = manifest;
        missing["platforms"]
            .as_object_mut()
            .unwrap()
            .remove("darwin-x86_64");
        assert!(validate(&missing).is_err());
    }

    #[tokio::test]
    async fn channel_download_checks_original_bytes_after_cached_discovery() {
        let reads = Arc::new(AtomicUsize::new(0));
        let router = Router::new()
            .route(
                "/custom/release/latest",
                get(|headers: axum::http::HeaderMap| async move {
                    let root = format!("http://{}/custom", headers["host"].to_str().unwrap());
                    let mut latest = channel_fixture(&root, "release").0;
                    latest["notes"] = "Latest notes".into();
                    axum::Json(latest)
                }),
            )
            .route(
                "/custom/v1.2.0/manifest.json",
                get(move |headers: axum::http::HeaderMap| {
                    let reads = reads.clone();
                    async move {
                        let root = format!("http://{}/custom", headers["host"].to_str().unwrap());
                        let mut body = channel_fixture(&root, "release").1.to_string();
                        if reads.fetch_add(1, Ordering::SeqCst) > 0 {
                            // JSON 等价，但原始字节已不再匹配发现时的摘要。
                            body.push('\n');
                        }
                        body
                    }
                }),
            );
        let (mut source, _, base) = local_http_source(router).await;
        let mut config = channel_config("/custom");
        config.update_source_url = Some(base);
        config.product_version = Some(Version::new(0, 7, 9));
        source.base_url = config.update_source_url.clone();
        source.feed = config.product_update_feed.clone();
        let source = Arc::new(source);
        let storage = source.storage.clone();
        let service = UpdateService {
            source: source.clone(),
            checks_enabled: true,
            ..UpdateService::updater(storage.clone(), &config).unwrap()
        };
        let status = service.check(UpdateCheckMode::Manual).await.unwrap();
        assert_eq!(status.current_version, Version::new(0, 7, 9));
        assert_eq!(
            status.available_update.unwrap().notes.as_deref(),
            Some("Latest notes")
        );
        assert_eq!(
            service.release_notes(None).await.unwrap().entries[0].locales["en"],
            "Latest notes"
        );
        let restored = UpdateService {
            source: source.clone(),
            ..UpdateService::updater(storage, &config).unwrap()
        };
        let cached = restored.status().await.unwrap().available_update.unwrap();
        assert_eq!(cached.pin.as_ref().unwrap().tag, "v1.2.0");
        assert!(
            source
                .download_manifest(UpdateChannel::Release, &cached)
                .await
                .is_err()
        );
        assert!(
            source
                .discover(&Version::new(0, 7, 9), UpdateChannel::Release)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn channel_cache_respects_host_version_precedence_and_disabled_host() {
        let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
        let mut config = channel_config("/custom");
        config.product_version = Some(Version::new(0, 7, 9));
        let service = UpdateService::updater(storage.clone(), &config).unwrap();
        let version = Version::parse("0.8.0+z").unwrap();
        let now = Utc::now();
        let state = PersistedUpdateState {
            channel: Some(UpdateChannel::Release),
            last_success_at: Some(now - chrono::Duration::minutes(45)),
            last_failure: None,
            manifest_pin: Some(ManifestPin {
                manifest_sha256: "a".repeat(64),
                edition: "example".into(),
                tag: format!("v{version}"),
                channel: UpdateChannel::Release,
            }),
            available_update: Some(AvailableUpdate {
                manifest_url: format!(
                    "https://updates.example.com/dist/custom/v{version}/manifest.json"
                ),
                version,
                published_at: now,
                release_url: String::new(),
                notes: None,
                pin: None,
                download_available: true,
                download_error: None,
            }),
        };
        service.save_state(&state).await.unwrap();
        let candidate = service.status().await.unwrap().available_update.unwrap();
        let source = Arc::new(FakeSource::new([]));
        let service = UpdateService {
            source: source.clone(),
            checks_enabled: true,
            ..service
        };
        for target in [None, Some("0.8.0+z"), Some("0.9.0"), Some("0.7.9")] {
            assert!(
                service
                    .release_notes(target)
                    .await
                    .unwrap()
                    .entries
                    .is_empty()
            );
        }
        assert_eq!(source.changelog_calls.load(Ordering::SeqCst), 0);
        assert_eq!(source.single_note_calls.load(Ordering::SeqCst), 0);
        let prior = storage.settings().get(&service.state_key).await.unwrap();
        config.product_updates_enabled = false;
        config.product_update_download_supported = true;
        let disabled = UpdateService::updater(storage.clone(), &config).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let gateway = stravia_core::Gateway::from_storage(
            GatewayConfig {
                data_dir: dir.path().to_owned(),
                update_source_url: Some(String::new()),
                ..config.clone()
            },
            Arc::new(MemoryStorage::new(vec![], vec![], vec![])),
        )
        .await
        .unwrap();
        let error = AdminService::new(gateway.clone())
            .verified_product_update_manifest(UpdateChannel::Release, &candidate)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "Product updates are disabled");
        gateway.shutdown().await;
        for status in [
            disabled.status().await.unwrap(),
            disabled.check(UpdateCheckMode::Manual).await.unwrap(),
            disabled.check(UpdateCheckMode::Automatic).await.unwrap(),
        ] {
            assert_eq!(status.check_status, UpdateCheckStatus::Idle);
            assert!(status.available_update.is_none() && !status.download_supported);
        }
        assert!(disabled.release_notes(None).await.is_err());
        assert!(disabled.set_channel(UpdateChannel::Beta).await.is_err());
        assert!(disabled.set_skipped_version(Some("0.8.0")).await.is_err());
        config.product_updates_enabled = true;
        config.product_version = Some(Version::parse("0.8.0+a").unwrap());
        let installed = UpdateService::updater(storage.clone(), &config).unwrap();
        let status = installed.check(UpdateCheckMode::Automatic).await.unwrap();
        assert!(status.available_update.is_none());
        assert_eq!(status.check_status, UpdateCheckStatus::UpToDate);
        assert_eq!(
            storage.settings().get(&service.state_key).await.unwrap(),
            prior
        );
    }

    #[tokio::test]
    async fn channel_cache_is_isolated_from_default_and_other_prefixes() {
        let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
        let service =
            |config: &GatewayConfig| UpdateService::updater(storage.clone(), config).unwrap();
        let custom = service(&channel_config("/custom"));
        custom
            .save_state(&PersistedUpdateState {
                last_success_at: Some(Utc::now()),
                ..Default::default()
            })
            .await
            .unwrap();
        custom.set_skipped_version(Some("1.2.0")).await.unwrap();
        assert!(is_product_update_cache_key(&custom.state_key));
        assert!(is_product_update_cache_key(&custom.skipped_key));
        assert!(
            service(&channel_config("/custom"))
                .status()
                .await
                .unwrap()
                .last_success_at
                .is_some()
        );
        for config in [GatewayConfig::default(), channel_config("/another")] {
            let other = service(&config);
            assert!(other.status().await.unwrap().last_success_at.is_none());
            assert!(
                storage
                    .settings()
                    .get(&other.skipped_key)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[tokio::test]
    async fn update_source_reads_paginated_releases_from_configured_base() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let base = format!("http://{address}/distribution");
        let manifest_url =
            "https://updates.example.com/distribution/api/v1/releases/v2.0.0/manifest.json";
        let first_page = (1..=RELEASE_PAGE_SIZE)
            .map(|index| {
                release_entry_json(
                    &format!("v1.{index}.0"),
                    &format!(
                        "https://updates.example.com/distribution/api/v1/releases/v1.{index}.0/manifest.json"
                    ),
                )
            })
            .collect::<Vec<_>>();
        let pages = Arc::new(vec![
            first_page,
            vec![release_entry_json("v2.0.0", manifest_url)],
        ]);
        let requests = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let observed_requests = Arc::clone(&requests);
        let served_pages = Arc::clone(&pages);
        let router = Router::new().fallback(move |uri: axum::http::Uri| {
            let pages = Arc::clone(&served_pages);
            let requests = Arc::clone(&observed_requests);
            async move {
                requests.lock().await.push(match uri.query() {
                    Some(query) => format!("{}?{query}", uri.path()),
                    None => uri.path().to_string(),
                });
                let page = uri
                    .query()
                    .and_then(|query| query.split('&').find_map(|pair| pair.strip_prefix("page=")))
                    .and_then(|page| page.parse::<usize>().ok())
                    .unwrap_or(1);
                let body = pages
                    .get(page.saturating_sub(1))
                    .cloned()
                    .unwrap_or_default();
                axum::Json(body).into_response()
            }
        });
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
        let mut source = UpdaterReleaseSource::new(
            storage,
            Some(base),
            stravia_core::config::SystemProxySource::Environment,
        );
        source.allow_http = true;
        let releases = source.releases().await.unwrap();

        assert_eq!(releases.len(), RELEASE_PAGE_SIZE + 1);
        let selected = select_release(
            &Version::parse("0.5.3").unwrap(),
            UpdateChannel::Release,
            releases,
        )
        .unwrap();
        assert_eq!(selected.version, Version::parse("2.0.0").unwrap());
        assert_eq!(
            selected.release_url,
            "https://github.com/Stravia-AI/StraviaPlatform/releases/tag/v2.0.0"
        );
        assert_eq!(selected.manifest_url.as_deref(), Some(manifest_url));
        let requests = requests.lock().await;
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0],
            "/distribution/api/v1/releases?per_page=100&page=1"
        );
        assert_eq!(
            requests[1],
            "/distribution/api/v1/releases?per_page=100&page=2"
        );
    }

    #[tokio::test]
    async fn update_source_rejects_more_than_ten_release_pages() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let page = Arc::new(
            (1..=RELEASE_PAGE_SIZE)
                .map(|index| {
                    release_entry_json(
                        &format!("v1.{index}.0"),
                        "https://updates.example.com/api/v1/releases/v1/manifest.json",
                    )
                })
                .collect::<Vec<_>>(),
        );
        let requests = Arc::new(AtomicUsize::new(0));
        let served_page = Arc::clone(&page);
        let observed_requests = Arc::clone(&requests);
        let router = Router::new().fallback(move || {
            let page = Arc::clone(&served_page);
            let requests = Arc::clone(&observed_requests);
            async move {
                requests.fetch_add(1, Ordering::SeqCst);
                axum::Json(page.as_ref().clone()).into_response()
            }
        });
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
        let mut source = UpdaterReleaseSource::new(
            storage,
            Some(format!("http://{address}")),
            stravia_core::config::SystemProxySource::Environment,
        );
        source.allow_http = true;
        let error = source.releases().await.unwrap_err();

        assert_eq!(error.code, "UPDATE_RESPONSE_TOO_LARGE");
        assert_eq!(requests.load(Ordering::SeqCst), MAX_RELEASE_PAGES);
    }

    #[tokio::test]
    async fn update_source_reports_non_success_oversize_and_timeout() {
        let (source, client, url) = local_http_source(
            Router::new().route("/failure", get(|| async { StatusCode::BAD_GATEWAY })),
        )
        .await;
        let failure = source
            .get_limited(&client, &format!("{url}/failure"), 32)
            .await
            .unwrap_err();
        assert_eq!(failure.code, "UPDATE_UPSTREAM_FAILED");

        let (source, client, url) =
            local_http_source(Router::new().route("/large", get(|| async { "too large" }))).await;
        let oversize = source
            .get_limited(&client, &format!("{url}/large"), 4)
            .await
            .unwrap_err();
        assert_eq!(oversize.code, "UPDATE_RESPONSE_TOO_LARGE");

        let (source, _, url) = local_http_source(Router::new().route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                "late"
            }),
        ))
        .await;
        let client = source
            .client_with_timeout(Duration::from_millis(10))
            .await
            .unwrap();
        let timeout = source
            .get_limited(&client, &format!("{url}/slow"), 32)
            .await
            .unwrap_err();
        assert_eq!(timeout.code, "UPDATE_REQUEST_FAILED");
    }

    #[tokio::test]
    async fn update_proxy_flag_is_independent() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_url = format!("http://{}/probe", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route("/probe", get(|| async { "origin" })),
            )
            .await
            .unwrap();
        });

        let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
        let source = UpdaterReleaseSource {
            storage: Arc::clone(&storage),
            feed: ProductUpdateFeedConfig::default(),
            base_url: None,
            allow_http: true,
            system_proxy_source: stravia_core::config::SystemProxySource::Environment,
        };
        storage
            .settings()
            .set(
                stravia_core::outbound_proxy::UPDATE_PROXY_MODE_KEY,
                stravia_core::outbound_proxy::PROXY_MODE_NONE,
            )
            .await
            .unwrap();
        let set_proxy_config = async |url: &str| {
            storage
                .settings()
                .set(
                    stravia_core::outbound_proxy::SETTINGS_KEY,
                    &serde_json::to_string(&stravia_core::outbound_proxy::OutboundProxySettings {
                        proxies: vec![stravia_core::outbound_proxy::OutboundProxyEntry {
                            id: "p1".into(),
                            name: "Test".into(),
                            url: url.to_string(),
                        }],
                    })
                    .unwrap(),
                )
                .await
                .unwrap();
        };

        let unused_proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let unused_proxy_url = format!("http://{}", unused_proxy_listener.local_addr().unwrap());
        drop(unused_proxy_listener);

        set_proxy_config(&unused_proxy_url).await;
        let client = source.client().await.unwrap();
        let body = source.get_limited(&client, &origin_url, 32).await.unwrap();
        assert_eq!(body, b"origin");

        set_proxy_config("not a proxy URL").await;
        let client = source.client().await.unwrap();
        let body = source.get_limited(&client, &origin_url, 32).await.unwrap();
        assert_eq!(body, b"origin");

        storage
            .settings()
            .set(stravia_core::outbound_proxy::UPDATE_PROXY_MODE_KEY, "p1")
            .await
            .unwrap();
        let error = source.client().await.unwrap_err();
        assert_eq!(error.code, "UPDATE_PROXY_INVALID");
    }

    #[tokio::test]
    async fn update_proxy_routes_through_selected_proxy() {
        let proxy_requests = Arc::new(AtomicUsize::new(0));
        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_url = format!("http://{}", proxy_listener.local_addr().unwrap());
        let observed_proxy_requests = Arc::clone(&proxy_requests);
        let proxy = Router::new().fallback(move || {
            let requests = Arc::clone(&observed_proxy_requests);
            async move {
                requests.fetch_add(1, Ordering::SeqCst);
                "proxied"
            }
        });
        tokio::spawn(async move {
            axum::serve(proxy_listener, proxy).await.unwrap();
        });

        let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
        storage
            .settings()
            .set(
                stravia_core::outbound_proxy::SETTINGS_KEY,
                &serde_json::to_string(&stravia_core::outbound_proxy::OutboundProxySettings {
                    proxies: vec![stravia_core::outbound_proxy::OutboundProxyEntry {
                        id: "p1".into(),
                        name: "Local Proxy".into(),
                        url: proxy_url,
                    }],
                })
                .unwrap(),
            )
            .await
            .unwrap();
        storage
            .settings()
            .set(stravia_core::outbound_proxy::UPDATE_PROXY_MODE_KEY, "p1")
            .await
            .unwrap();
        let source = UpdaterReleaseSource {
            storage,
            feed: ProductUpdateFeedConfig::default(),
            base_url: None,
            allow_http: true,
            system_proxy_source: stravia_core::config::SystemProxySource::Environment,
        };
        let client = source.client().await.unwrap();

        let body = source
            .get_limited(&client, "http://example.invalid/start", 1024)
            .await
            .unwrap();
        assert_eq!(body, b"proxied");
        assert_eq!(proxy_requests.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn release_channel_selects_highest_newer_stable_release() {
        let selected = select_release(
            &Version::parse("1.0.0").unwrap(),
            UpdateChannel::Release,
            [
                release("1.2.0", false),
                release("1.3.0-rc.1", true),
                release("1.1.0", false),
            ],
        )
        .expect("a stable update should be available");
        assert_eq!(selected.version, Version::parse("1.2.0").unwrap());
    }

    #[test]
    fn beta_channel_selects_highest_newer_release_across_prerelease_and_stable() {
        let selected = select_release(
            &Version::parse("1.3.0-beta.1").unwrap(),
            UpdateChannel::Beta,
            [
                release("1.3.0-rc.1", true),
                release("1.3.0", false),
                release("1.2.9", false),
            ],
        )
        .expect("a later release should be available");
        assert_eq!(selected.version, Version::parse("1.3.0").unwrap());
    }

    #[tokio::test]
    async fn default_channel_follows_installed_version_and_persisted_channel_survives_upgrade() {
        let source = Arc::new(FakeSource::new([ReleaseReply::Releases(vec![
            versioned_release("1.4.0-beta.1", true),
        ])]));
        let clock = Arc::new(FakeClock::new("2026-09-05T00:00:00Z"));
        let stable = service(Arc::clone(&source), Arc::clone(&clock), "1.0.0");
        assert_eq!(
            stable.status().await.unwrap().channel,
            UpdateChannel::Release
        );

        let prerelease_default = service(Arc::clone(&source), Arc::clone(&clock), "1.3.0-beta.1");
        assert_eq!(
            prerelease_default.status().await.unwrap().channel,
            UpdateChannel::Beta
        );

        let opted_in = stable.set_channel(UpdateChannel::Beta).await.unwrap();
        assert_eq!(opted_in.channel, UpdateChannel::Beta);

        // 升级到正式版 1.3.0 后，显式保存的 Beta 通道仍保持生效并继续发现下一期 Beta。
        let upgraded = UpdateService::new(
            Arc::clone(&stable.storage),
            source,
            clock,
            Version::parse("1.3.0").unwrap(),
            true,
            true,
        );
        let status = upgraded.check(UpdateCheckMode::Manual).await.unwrap();
        assert_eq!(status.channel, UpdateChannel::Beta);
        assert_eq!(
            status.available_update.unwrap().version,
            Version::parse("1.4.0-beta.1").unwrap()
        );
    }

    #[tokio::test]
    async fn switching_channel_to_beta_invalidates_up_to_date_cache_and_discovers_prerelease() {
        let source = Arc::new(FakeSource::new([
            ReleaseReply::Releases(vec![versioned_release("1.1.0-beta.1", true)]),
            ReleaseReply::Releases(vec![versioned_release("1.1.0-beta.1", true)]),
        ]));
        let clock = Arc::new(FakeClock::new("2026-09-05T00:00:00Z"));
        let svc = service(Arc::clone(&source), Arc::clone(&clock), "1.0.0");

        let stable = svc.check(UpdateCheckMode::Automatic).await.unwrap();
        assert_eq!(stable.channel, UpdateChannel::Release);
        assert_eq!(stable.check_status, UpdateCheckStatus::UpToDate);
        assert!(stable.available_update.is_none());
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);

        let switched = svc.set_channel(UpdateChannel::Beta).await.unwrap();
        assert_eq!(switched.channel, UpdateChannel::Beta);
        assert_eq!(switched.check_status, UpdateCheckStatus::Idle);
        assert!(switched.last_success_at.is_none());

        // 切通道后不得继续命中此前 Release 通道的 24 小时 UpToDate 缓存。
        let beta = svc.check(UpdateCheckMode::Automatic).await.unwrap();
        assert_eq!(source.calls.load(Ordering::SeqCst), 2);
        assert_eq!(beta.channel, UpdateChannel::Beta);
        assert_eq!(beta.check_status, UpdateCheckStatus::Available);
        let candidate = beta.available_update.expect("beta candidate");
        assert_eq!(candidate.version, Version::parse("1.1.0-beta.1").unwrap());
        assert!(candidate.download_available);
    }

    #[tokio::test]
    async fn switching_from_beta_to_release_waits_for_next_stable_without_downgrading() {
        let source = Arc::new(FakeSource::new([
            ReleaseReply::Releases(vec![
                versioned_release("1.2.9", false),
                versioned_release("1.3.0-beta.2", true),
            ]),
            ReleaseReply::Releases(vec![
                versioned_release("1.2.9", false),
                versioned_release("1.3.0-beta.2", true),
            ]),
            ReleaseReply::Releases(vec![
                versioned_release("1.2.9", false),
                versioned_release("1.3.0-beta.2", true),
                versioned_release("1.3.0", false),
            ]),
        ]));
        let clock = Arc::new(FakeClock::new("2026-09-05T00:00:00Z"));
        let svc = service(Arc::clone(&source), Arc::clone(&clock), "1.3.0-beta.1");

        let beta = svc.check(UpdateCheckMode::Manual).await.unwrap();
        assert_eq!(beta.channel, UpdateChannel::Beta);
        assert_eq!(
            beta.available_update.unwrap().version,
            Version::parse("1.3.0-beta.2").unwrap()
        );
        svc.set_skipped_version(Some("1.3.0-beta.2")).await.unwrap();

        let switched = svc.set_channel(UpdateChannel::Release).await.unwrap();
        assert_eq!(switched.channel, UpdateChannel::Release);
        assert_eq!(switched.check_status, UpdateCheckStatus::Idle);
        assert!(switched.available_update.is_none());
        assert!(!switched.skipped);
        assert_eq!(
            svc.storage
                .settings()
                .get(SKIPPED_VERSION_KEY)
                .await
                .unwrap()
                .as_deref(),
            Some("")
        );

        let waiting = svc.check(UpdateCheckMode::Automatic).await.unwrap();
        assert_eq!(waiting.channel, UpdateChannel::Release);
        assert_eq!(waiting.check_status, UpdateCheckStatus::UpToDate);
        assert!(waiting.available_update.is_none());

        let graduated = svc.check(UpdateCheckMode::Manual).await.unwrap();
        assert_eq!(graduated.channel, UpdateChannel::Release);
        assert_eq!(graduated.check_status, UpdateCheckStatus::Available);
        assert_eq!(
            graduated.available_update.unwrap().version,
            Version::parse("1.3.0").unwrap()
        );
    }

    #[tokio::test]
    async fn invalid_persisted_channel_is_rejected_without_silent_fallback() {
        let svc = service(
            Arc::new(FakeSource::new([])),
            Arc::new(FakeClock::new("2026-09-05T00:00:00Z")),
            "1.0.0",
        );
        svc.storage
            .settings()
            .set(UPDATE_CHANNEL_KEY, "nightly")
            .await
            .unwrap();
        assert!(svc.status().await.is_err());
    }

    #[tokio::test]
    async fn installed_update_is_not_offered_from_persisted_cache() {
        let source = Arc::new(FakeSource::new([
            ReleaseReply::Releases(vec![release("1.2.0", false)]),
            ReleaseReply::Error("offline"),
        ]));
        let clock = Arc::new(FakeClock::new("2026-09-05T00:00:00Z"));
        let old = service(Arc::clone(&source), Arc::clone(&clock), "1.0.0");
        old.check(UpdateCheckMode::Manual).await.unwrap();
        old.set_skipped_version(Some("1.2.0")).await.unwrap();
        let installed = UpdateService::new(
            Arc::clone(&old.storage),
            source,
            clock,
            Version::parse("1.2.0").unwrap(),
            true,
            true,
        );

        for status in [
            installed.status().await.unwrap(),
            installed.check(UpdateCheckMode::Automatic).await.unwrap(),
        ] {
            assert!(status.available_update.is_none());
            assert_eq!(status.check_status, UpdateCheckStatus::UpToDate);
            assert!(!status.skipped);
        }
        let failed = installed.check(UpdateCheckMode::Manual).await.unwrap();
        assert_eq!(failed.check_status, UpdateCheckStatus::Error);
        assert!(failed.available_update.is_none());
        assert!(!failed.skipped);
    }

    #[tokio::test]
    async fn automatic_check_caches_up_to_date_for_one_hour_and_manual_bypasses_it() {
        let source = Arc::new(FakeSource::new([
            ReleaseReply::Releases(vec![release("1.2.0", false)]),
            ReleaseReply::Releases(vec![release("1.2.0", false)]),
            ReleaseReply::Releases(vec![release("1.2.0", false)]),
        ]));
        let clock = Arc::new(FakeClock::new("2026-09-05T00:00:00Z"));
        let service = service(Arc::clone(&source), Arc::clone(&clock), "1.2.0");

        let first = service.check(UpdateCheckMode::Automatic).await.unwrap();
        assert_eq!(first.check_status, UpdateCheckStatus::UpToDate);
        clock.advance(chrono::Duration::minutes(59));
        service.check(UpdateCheckMode::Automatic).await.unwrap();
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);

        service.check(UpdateCheckMode::Manual).await.unwrap();
        assert_eq!(source.calls.load(Ordering::SeqCst), 2);

        clock.advance(chrono::Duration::hours(1));
        service.check(UpdateCheckMode::Automatic).await.unwrap();
        assert_eq!(source.calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn automatic_check_replaces_a_cached_candidate_with_a_newer_release_after_thirty_minutes()
    {
        let source = Arc::new(FakeSource::new([
            ReleaseReply::Releases(vec![release("1.2.0", false)]),
            ReleaseReply::Releases(vec![release("1.2.0", false), release("1.3.0", false)]),
        ]));
        let clock = Arc::new(FakeClock::new("2026-09-05T00:00:00Z"));
        let service = service(Arc::clone(&source), Arc::clone(&clock), "1.0.0");

        let first = service.check(UpdateCheckMode::Automatic).await.unwrap();
        assert_eq!(
            first.available_update.unwrap().version,
            Version::parse("1.2.0").unwrap()
        );

        clock.advance(chrono::Duration::minutes(29));
        let cached = service.check(UpdateCheckMode::Automatic).await.unwrap();
        assert_eq!(
            cached.available_update.unwrap().version,
            Version::parse("1.2.0").unwrap()
        );
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);

        clock.advance(chrono::Duration::minutes(1));
        let refreshed = service.check(UpdateCheckMode::Automatic).await.unwrap();
        assert_eq!(source.calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            refreshed.available_update.unwrap().version,
            Version::parse("1.3.0").unwrap()
        );
    }

    #[tokio::test]
    async fn automatic_failure_is_limited_for_fifteen_minutes_and_preserves_cached_success() {
        let source = Arc::new(FakeSource::new([
            ReleaseReply::Releases(vec![release("1.2.0", false)]),
            ReleaseReply::Error("offline"),
            ReleaseReply::Releases(vec![release("1.2.0", false)]),
        ]));
        let clock = Arc::new(FakeClock::new("2026-09-05T00:00:00Z"));
        let service = service(Arc::clone(&source), Arc::clone(&clock), "1.0.0");

        service.check(UpdateCheckMode::Automatic).await.unwrap();
        clock.advance(chrono::Duration::hours(2));
        let failed = service.check(UpdateCheckMode::Automatic).await.unwrap();
        assert_eq!(failed.check_status, UpdateCheckStatus::Error);
        assert_eq!(
            failed.available_update.unwrap().version,
            Version::parse("1.2.0").unwrap()
        );

        clock.advance(chrono::Duration::minutes(14));
        service.check(UpdateCheckMode::Automatic).await.unwrap();
        assert_eq!(source.calls.load(Ordering::SeqCst), 2);
        clock.advance(chrono::Duration::minutes(1));
        service.check(UpdateCheckMode::Automatic).await.unwrap();
        assert_eq!(source.calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn skip_only_suppresses_the_exact_available_version() {
        let source = Arc::new(FakeSource::new([
            ReleaseReply::Releases(vec![release("1.2.0", false)]),
            ReleaseReply::Releases(vec![release("1.3.0", false)]),
        ]));
        let clock = Arc::new(FakeClock::new("2026-09-05T00:00:00Z"));
        let service = service(source, Arc::clone(&clock), "1.0.0");

        service.check(UpdateCheckMode::Manual).await.unwrap();
        let skipped = service.set_skipped_version(Some("1.2.0")).await.unwrap();
        assert!(skipped.skipped);

        clock.advance(chrono::Duration::minutes(1));
        let newer = service.check(UpdateCheckMode::Manual).await.unwrap();
        assert_eq!(
            newer.available_update.unwrap().version,
            Version::parse("1.3.0").unwrap()
        );
        assert!(!newer.skipped);
    }

    #[tokio::test]
    async fn concurrent_manual_checks_share_one_release_request() {
        let source = Arc::new(FakeSource::delayed([ReleaseReply::Releases(vec![
            release("1.2.0", false),
        ])]));
        let clock = Arc::new(FakeClock::new("2026-09-05T00:00:00Z"));
        let service = Arc::new(service(Arc::clone(&source), clock, "1.0.0"));

        let (left, right) = tokio::join!(
            service.check(UpdateCheckMode::Manual),
            service.check(UpdateCheckMode::Manual)
        );
        left.unwrap();
        right.unwrap();
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn manifest_rejects_duplicate_platform_entries() {
        let json = r#"{
          "version":"1.2.0",
          "release_notes_url":"https://example.invalid/release",
          "platforms":{
            "linux-x86_64":{"url":"https://example.invalid/a","signature":"a"},
            "linux-x86_64":{"url":"https://example.invalid/b","signature":"b"}
          }
        }"#;
        assert!(serde_json::from_str::<UpdateManifest>(json).is_err());
    }

    #[test]
    fn manifest_rejects_non_https_assets_and_incomplete_platforms() {
        let release = release("1.2.0", false);
        let mut manifest = valid_manifest("1.2.0", RELEASE_URL);
        manifest.platforms.0.get_mut("linux-x86_64").unwrap().url =
            "http://example.invalid/update".to_string();
        assert_eq!(
            validate_manifest(&release, manifest).unwrap_err().code,
            "UPDATE_URL_INVALID"
        );

        let mut incomplete = valid_manifest("1.2.0", RELEASE_URL);
        incomplete.platforms.0.remove("windows-aarch64");
        assert_eq!(
            validate_manifest(&release, incomplete).unwrap_err().code,
            "UPDATE_MANIFEST_PLATFORM_MISSING"
        );
    }

    #[test]
    fn manifest_requires_both_macos_architectures() {
        let release = release("1.2.0", false);
        for platform in ["darwin-aarch64", "darwin-x86_64"] {
            let mut manifest = valid_manifest("1.2.0", RELEASE_URL);
            manifest.platforms.0.remove(platform);
            assert_eq!(
                validate_manifest(&release, manifest).unwrap_err().code,
                "UPDATE_MANIFEST_PLATFORM_MISSING",
                "{platform}"
            );
        }
    }

    fn sample_notes_entry(version: &str, zh: &str, en: &str) -> ReleaseNotesEntry {
        let mut locales = BTreeMap::new();
        locales.insert("zh-CN".to_string(), zh.to_string());
        locales.insert("en".to_string(), en.to_string());
        ReleaseNotesEntry {
            version: Version::parse(version).unwrap(),
            tag_name: format!("v{version}"),
            prerelease: version.contains('-'),
            published_at: DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            release_url: format!(
                "https://github.com/Stravia-AI/StraviaPlatform/releases/tag/v{version}"
            ),
            format: "bilingual-v1".to_string(),
            default_locale: "en".to_string(),
            locales,
        }
    }

    #[test]
    fn updater_base_url_builds_notes_and_changelog_urls() {
        let base = UpdaterBaseUrl::parse(Some("https://updater.stravia.cn/prefix"), false).unwrap();
        let from = Version::parse("0.7.9").unwrap();
        let to = Version::parse("0.8.0").unwrap();
        assert_eq!(
            base.changelog_range_url(UpdateChannel::Release, &from, &to)
                .unwrap()
                .as_str(),
            "https://updater.stravia.cn/prefix/api/v1/changelog?channel=release&from=0.7.9&to=0.8.0"
        );
        assert_eq!(
            base.release_notes_url("v0.8.0").unwrap().as_str(),
            "https://updater.stravia.cn/prefix/api/v1/releases/v0.8.0/notes"
        );
    }

    #[tokio::test]
    async fn release_notes_fetches_range_caches_and_invalidates_on_channel_change() {
        let source = Arc::new(FakeSource::new([ReleaseReply::Releases(vec![
            versioned_release("1.2.0", false),
        ])]));
        *source.changelog_entries.lock().await = vec![
            sample_notes_entry("1.2.0", "## 更新亮点\n- 新版", "## Highlights\n- New"),
            sample_notes_entry("1.1.0", "## 更新亮点\n- 旧版", "## Highlights\n- Prev"),
        ];
        *source.single_note.lock().await = Some(sample_notes_entry(
            "1.0.0",
            "## 当前版本",
            "## Current version",
        ));
        let clock = Arc::new(FakeClock::new("2026-12-01T00:00:00Z"));
        let svc = service(Arc::clone(&source), Arc::clone(&clock), "1.0.0");

        // Before an available update exists, default query returns empty without network calls.
        let empty = svc.release_notes(None).await.unwrap();
        assert!(empty.target_version.is_none());
        assert!(empty.entries.is_empty());
        assert_eq!(source.changelog_calls.load(Ordering::SeqCst), 0);

        // Discover 1.2.0, then fetch notes twice within TTL -> only 1 upstream call.
        svc.check(UpdateCheckMode::Manual).await.unwrap();
        let first = svc.release_notes(None).await.unwrap();
        assert_eq!(first.target_version, Some(Version::parse("1.2.0").unwrap()));
        assert_eq!(first.entries.len(), 2);
        assert_eq!(
            first.entries[0].locales.get("zh-CN").map(String::as_str),
            Some("## 更新亮点\n- 新版")
        );
        let second = svc.release_notes(None).await.unwrap();
        assert_eq!(second, first);
        assert_eq!(source.changelog_calls.load(Ordering::SeqCst), 1);

        // Querying current version hits the single-tag endpoint instead of range.
        let current = svc.release_notes(Some("v1.0.0")).await.unwrap();
        assert_eq!(current.entries.len(), 1);
        assert_eq!(current.entries[0].version, Version::parse("1.0.0").unwrap());
        assert_eq!(source.single_note_calls.load(Ordering::SeqCst), 1);

        // Switching channels clears cached notes.
        svc.set_channel(UpdateChannel::Beta).await.unwrap();
        let after_switch = svc.release_notes(Some("1.2.0")).await.unwrap();
        assert_eq!(after_switch.channel, UpdateChannel::Beta);
        assert_eq!(source.changelog_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn updater_http_source_parses_bilingual_changelog_and_maps_404() {
        let router = Router::new()
            .route(
                "/api/v1/changelog",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "channel": "release",
                        "from": "0.7.9",
                        "to": "0.8.0",
                        "items": [{
                            "tag_name": "v0.8.0",
                            "version": "0.8.0",
                            "prerelease": false,
                            "published_at": "2026-12-01T00:00:00Z",
                            "html_url": "https://github.com/Stravia-AI/StraviaPlatform/releases/tag/v0.8.0",
                            "format": "bilingual-v1",
                            "default_locale": "en",
                            "locales": {
                                "zh-CN": "## 更新亮点\n\n- 中文更新说明",
                                "en": "## Highlights\n\n- English release notes"
                            }
                        }]
                    }))
                }),
            )
            .route(
                "/api/v1/releases/v0.7.0/notes",
                get(|| async { (StatusCode::NOT_FOUND, "not found").into_response() }),
            );
        let (mut source, _client, base_url) = local_http_source(router).await;
        source.base_url = Some(base_url);

        let entries = source
            .changelog_range(
                UpdateChannel::Release,
                &Version::parse("0.7.9").unwrap(),
                &Version::parse("0.8.0").unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].format, "bilingual-v1");
        assert_eq!(
            entries[0].locales.get("zh-CN").map(String::as_str),
            Some("## 更新亮点\n\n- 中文更新说明")
        );

        let missing = source.release_notes("v0.7.0").await.unwrap_err();
        assert_eq!(missing.code, "UPDATE_NOTES_UNAVAILABLE");
    }
}
