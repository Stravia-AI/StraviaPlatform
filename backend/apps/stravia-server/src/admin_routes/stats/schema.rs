//! 仅描述 HTTP 序列化字段；Core 的统计行直接输出，不暴露内部累计列。
#![allow(dead_code)]
use utoipa::ToSchema;

#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct StatsData<T> {
    pub data: T,
}

#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
enum StatsCurrencyKind {
    Usd,
    Custom,
}

#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum StatsGroupBy {
    Route,
    Upstream,
}

#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum Edition {
    Ce,
    Commercial,
}

#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum LicenseTier {
    Pro,
    Enterprise,
}

#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum LicenseStatus {
    Valid,
    Missing,
    Expired,
    Invalid,
}

#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct CapabilitiesResponse {
    edition: Edition,
    #[schema(required)]
    license_tier: Option<LicenseTier>,
    #[schema(required)]
    license_status: Option<LicenseStatus>,
    capabilities: Vec<String>,
    #[schema(required)]
    degraded_reason: Option<String>,
    auth_mode: String,
    permissions: Option<Vec<String>>,
}

#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct WindowStatus {
    version: u8,
    window_seconds: i64,
    total: i64,
    #[schema(required)]
    limit: Option<i64>,
    #[schema(required)]
    available: Option<i64>,
    #[schema(required)]
    earliest_release_at_ms: Option<i64>,
}

#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct StatsMoney {
    amount: String,
    known_count: u64,
    unknown_count: u64,
}

#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct StatsCurrency {
    kind: StatsCurrencyKind,
    symbol: String,
}

#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SubscriptionValue {
    cost: StatsMoney,
    usage_equivalent_cost: StatsMoney,
    #[schema(required)]
    multiple: Option<String>,
}

#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct StatsOverview {
    total_requests: i64,
    #[schema(required)]
    total_input_tokens: Option<i64>,
    #[schema(required)]
    total_output_tokens: Option<i64>,
    #[schema(required)]
    total_cache_read_tokens: Option<i64>,
    #[schema(required)]
    total_cache_write_tokens: Option<i64>,
    #[schema(required)]
    total_reasoning_tokens: Option<i64>,
    #[schema(required)]
    avg_duration_ms: Option<f64>,
    #[schema(required)]
    avg_first_token_ms: Option<f64>,
    #[schema(required)]
    avg_output_tps: Option<f64>,
    terminal_request_count: i64,
    failed_request_count: i64,
    recovered_request_count: i64,
    recovery_known_request_count: i64,
    upstream_request_count: i64,
    upstream_error_count: i64,
    image_count: i64,
    input_characters: i64,
    audio_duration_ms: i64,
    audio_duration_known_count: i64,
    billing: StatsMoney,
    actual_cost: StatsMoney,
    #[schema(required)]
    subscription: Option<SubscriptionValue>,
    currency: StatsCurrency,
}

#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct StatsSeries {
    bucket_start: i64,
    bucket_ms: i64,
    request_count: i64,
    terminal_request_count: i64,
    failed_request_count: i64,
    recovered_request_count: i64,
    recovery_known_request_count: i64,
    upstream_request_count: i64,
    upstream_error_count: i64,
    #[schema(required)]
    total_input_tokens: Option<i64>,
    #[schema(required)]
    total_output_tokens: Option<i64>,
    #[schema(required)]
    total_cache_read_tokens: Option<i64>,
    #[schema(required)]
    total_cache_write_tokens: Option<i64>,
    #[schema(required)]
    total_reasoning_tokens: Option<i64>,
    #[schema(required)]
    avg_duration_ms: Option<f64>,
    #[schema(required)]
    avg_first_token_ms: Option<f64>,
    #[schema(required)]
    avg_output_tps: Option<f64>,
    image_count: i64,
    input_characters: i64,
    audio_duration_ms: i64,
    audio_duration_known_count: i64,
    actual_cost: StatsMoney,
    currency: StatsCurrency,
}

#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ModelStatsVariant {
    provider_id: String,
    provider: String,
    upstream_model: String,
    request_count: i64,
}

#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ModelStats {
    #[schema(required)]
    model_id: Option<String>,
    deleted: bool,
    model: String,
    request_count: i64,
    #[schema(required)]
    total_input_tokens: Option<i64>,
    #[schema(required)]
    total_output_tokens: Option<i64>,
    #[schema(required)]
    total_cache_read_tokens: Option<i64>,
    #[schema(required)]
    total_cache_write_tokens: Option<i64>,
    #[schema(required)]
    total_reasoning_tokens: Option<i64>,
    #[schema(required)]
    avg_duration_ms: Option<f64>,
    image_count: i64,
    input_characters: i64,
    audio_duration_ms: i64,
    audio_duration_known_count: i64,
    cost: StatsMoney,
    billing: StatsMoney,
    currency: StatsCurrency,
    #[schema(nullable = false)]
    canonical_id: Option<String>,
    #[schema(nullable = false)]
    variants: Option<Vec<ModelStatsVariant>>,
}

#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ProviderStats {
    #[schema(required)]
    provider_id: Option<String>,
    deleted: bool,
    provider: String,
    upstream_request_count: i64,
    upstream_error_count: i64,
    #[schema(required)]
    avg_duration_ms: Option<f64>,
    #[schema(required)]
    avg_output_tps: Option<f64>,
    #[schema(required)]
    cost: Option<StatsMoney>,
    #[schema(required)]
    subscription: Option<SubscriptionValue>,
    #[schema(required)]
    allocated_cost: Option<StatsMoney>,
    currency: StatsCurrency,
}

#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkerStats {
    #[schema(required)]
    worker_id: Option<String>,
    deleted: bool,
    worker_name: String,
    upstream_request_count: i64,
    upstream_error_count: i64,
    #[schema(required)]
    avg_duration_ms: Option<f64>,
    #[schema(required)]
    avg_output_tps: Option<f64>,
    image_count: i64,
    input_characters: i64,
    audio_duration_ms: i64,
    audio_duration_known_count: i64,
    #[schema(required)]
    cost: Option<StatsMoney>,
    #[schema(required)]
    subscription: Option<SubscriptionValue>,
    #[schema(required)]
    allocated_cost: Option<StatsMoney>,
    currency: StatsCurrency,
}

#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct UsageSourceStats {
    usage_source: String,
    #[schema(required)]
    owner_user_id: Option<String>,
    request_count: i64,
    #[schema(required)]
    total_input_tokens: Option<i64>,
    #[schema(required)]
    total_output_tokens: Option<i64>,
    cost: StatsMoney,
    billing: StatsMoney,
    currency: StatsCurrency,
}

#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ApiKeyStats {
    deleted: bool,
    #[schema(required)]
    owner_user_id: Option<String>,
    api_key_id: String,
    api_key_name: String,
    request_count: i64,
    #[schema(required)]
    total_input_tokens: Option<i64>,
    #[schema(required)]
    total_output_tokens: Option<i64>,
    #[schema(required)]
    cache_read_tokens: Option<i64>,
    #[schema(required)]
    cache_write_tokens: Option<i64>,
    #[schema(required)]
    reasoning_tokens: Option<i64>,
    last_used_at: i64,
    cost: StatsMoney,
    billing: StatsMoney,
    currency: StatsCurrency,
}

#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ProjectStats {
    deleted: bool,
    project_id: String,
    project_name: String,
    request_count: i64,
    #[schema(nullable = false, min_items = 24, max_items = 24)]
    hourly_requests: Option<Vec<i64>>,
    terminal_request_count: i64,
    failed_request_count: i64,
    recovered_request_count: i64,
    recovery_known_request_count: i64,
    upstream_request_count: i64,
    upstream_error_count: i64,
    #[schema(required)]
    total_input_tokens: Option<i64>,
    #[schema(required)]
    total_output_tokens: Option<i64>,
    #[schema(required)]
    cache_read_tokens: Option<i64>,
    #[schema(required)]
    cache_write_tokens: Option<i64>,
    #[schema(required)]
    reasoning_tokens: Option<i64>,
    last_used_at: i64,
    cost: StatsMoney,
    billing: StatsMoney,
    currency: StatsCurrency,
}

#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum ResourceRange {
    Hour,
    Day,
    Month,
}

#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ResourceInfo {
    #[schema(required)]
    hostname: Option<String>,
    #[schema(required)]
    os: Option<String>,
    logical_cpus: usize,
    #[schema(required)]
    memory_total_bytes: Option<u64>,
    #[schema(required)]
    data_disk_available_bytes: Option<u64>,
    container: bool,
    uptime_secs: u64,
}

#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Readings {
    #[schema(required)]
    host_cpu_percent: Option<f64>,
    #[schema(required)]
    service_cpu_percent: Option<f64>,
    #[schema(required)]
    host_memory_bytes: Option<f64>,
    #[schema(required)]
    service_memory_bytes: Option<f64>,
    #[schema(required)]
    host_read_bps: Option<f64>,
    #[schema(required)]
    host_write_bps: Option<f64>,
    #[schema(required)]
    service_read_bps: Option<f64>,
    #[schema(required)]
    service_write_bps: Option<f64>,
    #[schema(required)]
    host_rx_bps: Option<f64>,
    #[schema(required)]
    host_tx_bps: Option<f64>,
}

#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ResourcePoint {
    at: i64,
    avg: Readings,
    #[schema(required)]
    peak: Option<Readings>,
}

#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ResourceSnapshot {
    info: ResourceInfo,
    version: String,
    interval_ms: i64,
    sampled_at: i64,
    current: Readings,
    points: Vec<ResourcePoint>,
}
