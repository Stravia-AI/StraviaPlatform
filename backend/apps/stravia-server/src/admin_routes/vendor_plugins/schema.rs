//! 插件管理响应的传输契约。Core 保持与 HTTP、utoipa 无关。
#![allow(dead_code)]
use utoipa::ToSchema;

#[derive(serde::Serialize, ToSchema)]
pub(super) struct PluginData<T> {
    pub(super) data: T,
}

#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
enum PluginSource {
    Builtin,
    Local,
    Marketplace,
}
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
enum AutoUpdateState {
    UpToDate,
    Preparing,
    ManualRequired,
    HostIncompatible,
    Failed,
}

#[derive(ToSchema)]
pub(super) struct PluginInstallOrigin {
    source_id: String,
    repository_id: u64,
    repository: String,
    public_key_fingerprint: String,
    trust_revision: i64,
    release_id: u64,
    release_tag: String,
    release_url: String,
    catalog_sha256: String,
    artifact_sha256: String,
}

#[derive(ToSchema)]
pub(super) struct PluginProvider {
    id: String,
    name: String,
}

#[derive(ToSchema)]
pub(super) struct PluginNetworkPermission {
    origin: String,
    #[schema(required)]
    provider_id: Option<String>,
    #[schema(required)]
    configuration_field: Option<String>,
    added: bool,
}

#[derive(ToSchema)]
pub(super) struct PluginDataDiscard {
    provider: PluginProvider,
    kinds: Vec<String>,
    recovery_actions: Vec<String>,
}

#[derive(ToSchema)]
pub(super) struct PluginBindingImpact {
    route_id: String,
    provider_id: String,
    upstream_model: String,
    capability: String,
}

#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct PluginPreview {
    id: String,
    vendor_id: String,
    name: String,
    #[schema(required)]
    author: Option<String>,
    #[schema(required)]
    previous_version: Option<String>,
    new_version: String,
    target_source: PluginSource,
    #[schema(required)]
    origin: Option<PluginInstallOrigin>,
    #[schema(required)]
    previous_origin: Option<PluginInstallOrigin>,
    is_downgrade: bool,
    inherits_credentials: bool,
    affected_providers: Vec<PluginProvider>,
    /// 仅指本次升级移除且要求管理员先清理的通道连接。
    #[schema(required = false)]
    retired_channel_providers: Vec<PluginProvider>,
    network_permissions: Vec<PluginNetworkPermission>,
    removed_network_permissions: Vec<String>,
    discarded_data: Vec<PluginDataDiscard>,
    affected_bindings: Vec<PluginBindingImpact>,
    cancels_active_operations: bool,
    active_operations: usize,
    affected_auth_sessions: usize,
    #[schema(required = false)]
    icon_svg: Option<String>,
}

#[derive(ToSchema)]
pub(super) struct PluginSummary {
    vendor_id: String,
    name: String,
    version: String,
    source: PluginSource,
    #[schema(required)]
    origin: Option<PluginInstallOrigin>,
    digest: String,
    installed_at: i64,
    status: String,
    #[schema(required)]
    error: Option<String>,
    #[schema(required)]
    builtin_version: Option<String>,
    capabilities: Vec<String>,
    affected_bindings: Vec<PluginBindingImpact>,
    #[schema(required)]
    pending_update: Option<PluginPreview>,
    #[schema(required = false)]
    icon_svg: Option<String>,
}

#[derive(ToSchema)]
pub(super) struct BundledPluginSummary {
    vendor_id: String,
    name: String,
    version: String,
    #[schema(required)]
    pending_update: Option<PluginPreview>,
    #[schema(required = false)]
    icon_svg: Option<String>,
}

#[derive(ToSchema)]
pub(super) struct CatalogRelease {
    vendor_id: String,
    version: String,
    display_name: String,
    #[schema(required = false)]
    description: Option<String>,
    authors: Vec<String>,
    #[schema(required = false)]
    icon_svg: Option<String>,
    published_at: String,
    compatibility: PluginCompatibility,
    artifact: PluginArtifact,
    component: PluginComponentDigest,
}

#[derive(ToSchema)]
pub(super) struct PluginCompatibility {
    host_version_req: String,
    wit_version: String,
    canonical_format_version: u32,
}

#[derive(ToSchema)]
enum PluginCompression {
    #[serde(rename = "zstd")]
    Zstd,
}
#[derive(ToSchema)]
enum PluginMediaType {
    #[serde(rename = "application/zstd")]
    Zstd,
}
#[derive(ToSchema)]
pub(super) struct PluginArtifact {
    filename: String,
    compression: PluginCompression,
    media_type: PluginMediaType,
    size: u64,
    sha256: String,
}

#[derive(ToSchema)]
pub(super) struct PluginComponentDigest {
    size: u64,
    sha256: String,
}

#[derive(ToSchema)]
pub(super) struct PluginSourceSummary {
    id: String,
    repository_id: u64,
    repository: String,
    url: String,
    official: bool,
    public_key: String,
    fingerprint: String,
    trust_revision: i64,
    enabled: bool,
    include_prerelease: bool,
    /// 来源级自动更新开关，默认关闭；随 `source_json` 持久化，缺失即关闭。
    #[schema(required = false)]
    auto_update: bool,
    #[schema(required)]
    mirrored: Option<bool>,
    #[schema(required)]
    checked_at: Option<i64>,
    #[schema(required)]
    succeeded_at: Option<i64>,
    #[schema(required)]
    error: Option<MarketplaceError>,
    #[schema(required = false)]
    refreshing: bool,
}

#[derive(ToSchema)]
pub(super) struct SourcePreview {
    preview_id: String,
    id: String,
    repository_id: u64,
    repository: String,
    url: String,
    public_key: String,
    fingerprint: String,
    mirrored: bool,
    releases: Vec<CatalogRelease>,
    #[schema(required)]
    previous_fingerprint: Option<String>,
}

#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct MarketplaceError {
    code: String,
    message: String,
}

#[derive(ToSchema)]
pub(super) struct MarketplaceView {
    sources: Vec<PluginSourceSummary>,
    entries: Vec<MarketplaceEntry>,
    bundled: Vec<BundledPluginSummary>,
    update_count: usize,
    refreshing: bool,
    auto_updates: Vec<AutoUpdateStatus>,
    /// Vendor IDs awaiting evaluation under the current automatic update policy. Previous results may still be displayed.
    pending_auto_updates: Vec<String>,
}

#[derive(ToSchema)]
pub(super) struct MarketplaceEntry {
    source_id: String,
    vendor_id: String,
    releases: Vec<MarketplaceRelease>,
    incomplete: bool,
    conflict: bool,
    #[schema(required)]
    latest: Option<MarketplaceRelease>,
    #[schema(required)]
    update: Option<MarketplaceRelease>,
}

#[derive(ToSchema)]
pub(super) struct MarketplaceRelease {
    vendor_id: String,
    version: String,
    display_name: String,
    #[schema(required = false)]
    description: Option<String>,
    authors: Vec<String>,
    #[schema(required = false)]
    icon_svg: Option<String>,
    published_at: String,
    compatibility: PluginCompatibility,
    artifact: PluginArtifact,
    component: PluginComponentDigest,
    release_id: u64,
    release_tag: String,
    release_url: String,
    catalog_sha256: String,
    compatible: bool,
    #[schema(required)]
    incompatibility: Option<String>,
    prerelease: bool,
    conflict: bool,
}

#[derive(ToSchema)]
pub(super) struct AutoUpdateStatus {
    vendor_id: String,
    source_id: String,
    installed_version: String,
    #[schema(required)]
    target_version: Option<String>,
    state: AutoUpdateState,
    #[schema(required)]
    reason: Option<MarketplaceError>,
}

#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct PreviewInstallRequest {
    source_id: String,
    release_id: u64,
    vendor_id: String,
    version: String,
    catalog_sha256: String,
}

#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct MarketplaceProgress {
    stage: String,
    #[schema(required = false)]
    received: Option<u64>,
    #[schema(required = false)]
    total: Option<u64>,
}

#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ConfirmPluginUpdate {
    preview_id: String,
    allow_data_discard: bool,
}

/// SSE 的 event 指定 data 的类型，不再套 JSON 字符串。
#[derive(ToSchema)]
#[serde(untagged)]
#[allow(clippy::large_enum_variant)]
pub(super) enum InstallEvent {
    Progress(MarketplaceProgress),
    Preview(PluginPreview),
    Error(MarketplaceError),
}
