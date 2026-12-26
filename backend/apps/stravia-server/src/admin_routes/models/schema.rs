use serde::Serialize;
use stravia_api_contract::OffsetPage;
use utoipa::ToSchema;

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RoutePurposeView {
    Inference,
    ImageGeneration,
    AudioSpeech,
    AudioTranscription,
    WebSearch,
    Embedding,
    Rerank,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RouteBalance {
    TrafficEqualization,
    LatencyPreference,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RouteLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MappingOrigin {
    Generated,
    Overridden,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TargetMode {
    Shared,
    Custom,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TargetState {
    Available,
    CoolingDown,
    HalfOpen,
    Probing,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RouteCurrency {
    Usd,
    Custom,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RoutePriceField {
    Input,
    Output,
    CacheRead,
    CacheWrite,
    Tiers,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum RouteControl {
    Effort { value: String },
    Hidden,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
pub struct RouteMapping {
    level: RouteLevel,
    control: RouteControl,
    source: MappingOrigin,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
pub struct RoutePeakWindow {
    start: String,
    end: String,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
pub struct RoutePeak {
    timezone: String,
    weekdays: Vec<u8>,
    ranges: Vec<RoutePeakWindow>,
    multiplier: String,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
pub struct RoutePrices {
    input: Option<String>,
    output: Option<String>,
    cache_read: Option<String>,
    cache_write: Option<String>,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
pub struct RouteTierThreshold {
    #[serde(rename = "type")]
    kind: String,
    size: u64,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
pub struct RouteTier {
    input: Option<String>,
    output: Option<String>,
    cache_read: Option<String>,
    cache_write: Option<String>,
    tier: RouteTierThreshold,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
pub struct RouteTokenPrice {
    input: Option<String>,
    output: Option<String>,
    cache_read: Option<String>,
    cache_write: Option<String>,
    context_over_200k: Option<RoutePrices>,
    #[schema(nullable = false)]
    tiers: Option<Vec<RouteTier>>,
    #[schema(nullable = false)]
    custom_currency_fields: Option<Vec<RoutePriceField>>,
    peak: Option<RoutePeak>,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case", tag = "mode")]
#[allow(clippy::large_enum_variant, clippy::enum_variant_names)]
pub enum RouteBilling {
    PerCall {
        amount: String,
        currency: RouteCurrency,
    },
    PerImage {
        amount: String,
        currency: RouteCurrency,
        peak: Option<RoutePeak>,
    },
    PerMillionCharacters {
        amount: String,
        currency: RouteCurrency,
        peak: Option<RoutePeak>,
    },
    PerAudioMinute {
        amount: String,
        currency: RouteCurrency,
        peak: Option<RoutePeak>,
    },
    PerToken {
        price: RouteTokenPrice,
    },
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RouteProviderKind {
    Provider,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RouteWorkerKind {
    Worker,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(untagged)]
pub enum RouteTargetInput {
    Provider(RouteProviderTargetInput),
    Worker(RouteWorkerTargetInput),
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RouteProviderTargetInput {
    backend_kind: RouteProviderKind,
    provider_id: String,
    model: String,
    #[schema(nullable = false)]
    enabled: Option<bool>,
    priority: Option<i32>,
    first_token_timeout_ms: Option<i64>,
    target_retry_budget: Option<i32>,
    target_cooldown_ms: Option<i64>,
    config_mode: Option<TargetMode>,
    #[schema(nullable = false)]
    thinking_level_map: Option<Vec<RouteMapping>>,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RouteWorkerTargetInput {
    backend_kind: RouteWorkerKind,
    worker_id: String,
    engine_id: String,
    model: String,
    #[schema(nullable = false)]
    enabled: Option<bool>,
    priority: Option<i32>,
    first_token_timeout_ms: Option<i64>,
    target_retry_budget: Option<i32>,
    target_cooldown_ms: Option<i64>,
    config_mode: Option<TargetMode>,
    #[schema(nullable = false)]
    thinking_level_map: Option<Vec<RouteMapping>>,
    max_queue_wait_ms: Option<u64>,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case", tag = "backend_kind")]
pub enum RouteTargetView {
    Provider {
        provider_id: String,
        model: String,
        id: String,
        /// Internal model_record_id for project bindings. Never use as the public route_id.
        model_id: String,
        #[schema(required)]
        model_name: Option<String>,
        purpose_mismatch: bool,
        route_purposes: Vec<RoutePurposeView>,
        enabled: bool,
        priority: i32,
        first_token_timeout_ms: i64,
        target_retry_budget: i32,
        target_cooldown_ms: i64,
        config_mode: TargetMode,
        created_at: String,
        thinking_level_map: Vec<RouteMapping>,
    },
    Worker {
        worker_id: String,
        engine_id: String,
        model: String,
        id: String,
        /// Internal model_record_id for project bindings. Never use as the public route_id.
        model_id: String,
        #[schema(required)]
        model_name: Option<String>,
        purpose_mismatch: bool,
        route_purposes: Vec<RoutePurposeView>,
        enabled: bool,
        priority: i32,
        first_token_timeout_ms: i64,
        target_retry_budget: i32,
        target_cooldown_ms: i64,
        config_mode: TargetMode,
        created_at: String,
        thinking_level_map: Vec<RouteMapping>,
        #[schema(nullable = false)]
        max_queue_wait_ms: Option<u64>,
    },
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(untagged)]
pub enum RouteBindInput {
    Provider(RouteProviderBindInput),
    Worker(RouteWorkerBindInput),
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RouteProviderBindInput {
    backend_kind: RouteProviderKind,
    /// Case-sensitive public Route ID sent by clients as model, not the internal model_record_id.
    route_id: Option<String>,
    purpose: Option<RoutePurposeView>,
    provider_id: String,
    model: String,
    priority: Option<i32>,
    first_token_timeout_ms: Option<i64>,
    target_retry_budget: Option<i32>,
    target_cooldown_ms: Option<i64>,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RouteWorkerBindInput {
    backend_kind: RouteWorkerKind,
    /// Case-sensitive public Route ID sent by clients as model, not the internal model_record_id.
    route_id: Option<String>,
    purpose: Option<RoutePurposeView>,
    worker_id: String,
    engine_id: String,
    model: String,
    priority: Option<i32>,
    first_token_timeout_ms: Option<i64>,
    target_retry_budget: Option<i32>,
    target_cooldown_ms: Option<i64>,
    max_queue_wait_ms: Option<u64>,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(untagged)]
pub enum RouteUnbindInput {
    Provider(RouteProviderUnbindInput),
    Worker(RouteWorkerUnbindInput),
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RouteProviderUnbindInput {
    backend_kind: RouteProviderKind,
    /// Case-sensitive public Route ID sent by clients as model, not the internal model_record_id.
    route_id: String,
    provider_id: String,
    model: String,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RouteWorkerUnbindInput {
    backend_kind: RouteWorkerKind,
    /// Case-sensitive public Route ID sent by clients as model, not the internal model_record_id.
    route_id: String,
    worker_id: String,
    engine_id: String,
    model: String,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case", tag = "backend_kind")]
pub enum RouteTargetStatusView {
    Provider {
        provider_id: String,
        model: String,
        target_id: String,
        state: TargetState,
        #[schema(required)]
        cooldown_remaining_ms: Option<u64>,
        provider_disabled: bool,
        credential_invalid: bool,
        allowance_suspended: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        model_routing_hold: Option<stravia_core::gateway::ModelRoutingHoldInfo>,
    },
    Worker {
        worker_id: String,
        engine_id: String,
        model: String,
        target_id: String,
        state: TargetState,
        #[schema(required)]
        cooldown_remaining_ms: Option<u64>,
        worker_online: bool,
        model_ready: bool,
        active_queue_depth: u32,
    },
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RouteBindings {
    #[schema(min_items = 1, max_items = 1024)]
    items: Vec<RouteBindInput>,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RouteSnapshotInput {
    provider_id: String,
    model: String,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NewRoute {
    /// Case-sensitive public Route ID sent by clients as model, not the internal model_record_id.
    model_id: String,
    purpose: RoutePurposeView,
    balance: Option<RouteBalance>,
    targets: Vec<RouteTargetInput>,
    #[schema(nullable = false, default = true)]
    is_enabled: Option<bool>,
    display_name: Option<String>,
    default_thinking_level: Option<RouteLevel>,
    billing: Option<RouteBilling>,
    /// Create missing manual snapshots only for matching targets, in the route transaction.
    #[schema(nullable = false)]
    snapshots: Option<Vec<RouteSnapshotInput>>,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RoutePatch {
    /// Case-sensitive public Route ID sent by clients as model, not the internal model_record_id.
    #[schema(nullable = false)]
    model_id: Option<String>,
    #[schema(nullable = false)]
    purpose: Option<RoutePurposeView>,
    #[schema(nullable = false)]
    balance: Option<RouteBalance>,
    #[schema(nullable = false)]
    targets: Option<Vec<RouteTargetInput>>,
    #[schema(nullable = false)]
    is_enabled: Option<bool>,
    display_name: Option<String>,
    default_thinking_level: Option<RouteLevel>,
    billing: Option<RouteBilling>,
    /// Create missing manual snapshots only for matching targets, in the route transaction.
    #[schema(nullable = false)]
    snapshots: Option<Vec<RouteSnapshotInput>>,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
pub struct ManagedRoute {
    /// Internal model_record_id for project bindings. Never use as the public route_id.
    id: String,
    /// Case-sensitive public Route ID sent by clients as model, not the internal model_record_id.
    model_id: String,
    #[schema(required)]
    purpose: Option<RoutePurposeView>,
    balance: RouteBalance,
    is_enabled: bool,
    web_search_bound: bool,
    target_provider: String,
    #[schema(required)]
    target_model: Option<String>,
    created_at: String,
    supported_thinking_levels: Vec<RouteLevel>,
    #[schema(required)]
    context_window: Option<u64>,
    max_output_tokens: Option<u32>,
    supports_image_input: bool,
    supports_remote_compaction: bool,
    targets: Vec<RouteTargetView>,
    #[schema(required)]
    display_name: Option<String>,
    #[schema(required)]
    default_thinking_level: Option<RouteLevel>,
    #[schema(required)]
    billing: Option<RouteBilling>,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ResetRouteLevel {
    level: RouteLevel,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ResetGroupLevel {
    enabled: bool,
    priority: i32,
    model: String,
    provider_type: Option<String>,
    #[schema(nullable = false)]
    include_custom: Option<bool>,
    level: RouteLevel,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RegenerateGroup {
    enabled: bool,
    priority: i32,
    model: String,
    provider_type: Option<String>,
    #[schema(nullable = false)]
    include_custom: Option<bool>,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
pub struct RouteResult {
    #[schema(required)]
    data: ManagedRoute,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
pub struct UnbindResult {
    #[schema(required)]
    data: Option<ManagedRoute>,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
pub struct RoutesResult {
    #[schema(required)]
    data: OffsetPage<ManagedRoute>,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
pub struct TargetStatuses {
    #[schema(required)]
    data: OffsetPage<RouteTargetStatusView>,
}
