//! 传输契约只描述线上字段，不为存储类型引入 OpenAPI 依赖。
#![expect(
    dead_code,
    reason = "传输投影由 ToSchema 读取，运行时直接序列化业务类型"
)]
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use utoipa::ToSchema;

#[derive(ToSchema)]
#[schema(value_type=String,format=Binary)]
pub struct DiagnosticArchive(Vec<u8>);

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DebugState {
    always_on: bool,
    rolling_window_secs: u64,
    rolling_bytes: u64,
    pinned_bytes: u64,
    retained_bytes: u64,
    pinned_error_count: u64,
    partial_trace_count: u64,
    retention_days: u32,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ClearHistoryResult {
    deleted_interactions: u64,
    deleted_rejections: u64,
    skipped_active: u64,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DownloadTicket {
    download_url: String,
    expires_at: i64,
    through_sequence: i64,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PerformanceRecordingState {
    enabled: bool,
    #[schema(required)]
    started_at: Option<i64>,
    #[schema(required)]
    expires_at: Option<i64>,
    remaining_ms: u64,
    max_duration_secs: u64,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PlatformErrorSummary {
    id: String,
    trace_id: String,
    domain: String,
    #[schema(required)]
    subject_id: Option<String>,
    #[schema(required)]
    subject_name: Option<String>,
    occurred_at: i64,
    pinned_at: i64,
    promotion_reason: String,
    #[schema(required)]
    error_fingerprint: Option<String>,
    #[schema(required)]
    error_code: Option<String>,
    #[schema(required)]
    http_status: Option<u16>,
    #[schema(required)]
    message: Option<String>,
    #[schema(required)]
    linked_run_id: Option<String>,
    debug_status: String,
    bytes_written: u64,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PlatformErrorPage {
    items: Vec<PlatformErrorSummary>,
    total: usize,
    #[schema(required)]
    next_cursor: Option<String>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CandidateRejection {
    candidate_id: String,
    reason: String,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct HookCheckpoint {
    hook_id: String,
    duration_ms: u64,
    action: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    modified_pointer_paths: Vec<String>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RedactionRuleHit {
    rule_id: String,
    replacement_count: u64,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RoutingCandidateDecision {
    target_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model_id: Option<String>,
    eligible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exclusion_reason: Option<String>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LossyWarning {
    field_path: String,
    action: String,
    reason: String,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StreamEventReconciliation {
    upstream_counts: BTreeMap<String, u64>,
    canonical_counts: BTreeMap<String, u64>,
    client_projected_counts: BTreeMap<String, u64>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StageMilestone {
    stage: String,
    occurred_at_ms: i64,
    elapsed_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    attempt_id: Option<String>,
}

#[derive(Serialize, ToSchema)]
#[serde(tag = "checkpoint", rename_all = "snake_case")]
pub enum DecisionCheckpoint {
    /// 入口宿主或实际执行的组件；重试、切换供应商时按尝试保留。
    RuntimeSnapshot {
        runtime_snapshot: Box<PlatformRuntimeSnapshot>,
    },
    /// 1. 入站解析检查点
    IngressParse {
        protocol: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unknown_field_paths: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        validation_error_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        validation_error_code: Option<String>,
    },
    /// 2. 归属判定检查点
    Attribution {
        matched_rule: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_run_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interaction_id: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        rejected_candidates: Vec<CandidateRejection>,
    },
    /// 3. Hook 与可逆脱敏检查点（不含秘密明文）
    HookAndRedaction {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        hooks: Vec<HookCheckpoint>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        redaction_rule_hits: Vec<RedactionRuleHit>,
    },
    /// 4. 路由选路检查点
    RoutingSelection {
        route_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strategy: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        affinity_hit: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        candidates: Vec<RoutingCandidateDecision>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selected_target_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failover_reason: Option<String>,
    },
    /// 5. 协议转换与客户端投影检查点
    ProtocolAndProjection {
        stage: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        lossy_warnings: Vec<LossyWarning>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stream_event_reconciliation: Option<StreamEventReconciliation>,
    },
    /// 6. 耗时瀑布与关键排障头摘要
    TimingAndHeaders {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        milestones: Vec<StageMilestone>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        troubleshooting_headers: Vec<[String; 2]>,
    },
    /// 跨操作因果关联检查点
    LinkedPlatformOp {
        op_id: String,
        domain: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subject_id: Option<String>,
        reason: String,
    },
    /// 平台操作内部状态转换检查点（OAuth CAS/租约、额度暂停裁决、插件网络策略拦截等）
    PlatformStep {
        step: String,
        outcome: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        details: BTreeMap<String, String>,
    },
    /// 7. 前缀轨迹与缓存失效分层诊断（ADR-0119 Phase 3）
    PrefixDiagnostics {
        controls_hash_prefix: String,
        #[serde(default)]
        total_items: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        matched_prefix_units: Option<u32>,
        total_units: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        divergence_item_index: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        affinity_source: Option<String>,
        trajectory_epoch: u64,
        provider_switched: bool,
        protected_reasoning_stripped_count: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mid_conv_system_downgraded_count: Option<u32>,
        configuration_updates_removed_count: u32,
        inline_boundary_preserved: bool,
        continuation_trimmed_items: u32,
    },
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PlatformErrorDetail {
    summary: PlatformErrorSummary,
    runtime_snapshot: PlatformRuntimeSnapshot,
    #[schema(required)]
    error_fingerprint: Option<String>,
    error_chain: Vec<ErrorCause>,
    checkpoints: Vec<DecisionCheckpoint>,
    tracing_window: Vec<RingLogEntry>,
    #[schema(required)]
    linked_run_id: Option<String>,
    trace: TraceManifest,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PlatformRuntimeSnapshot {
    stravia_version: String,
    os: String,
    arch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vendor_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plugin_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plugin_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plugin_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    route_summary: Option<String>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ErrorCause {
    layer: String,
    component: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plugin_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plugin_digest: Option<String>,
    code: String,
    kind: String,
    retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    http_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    upstream_code: Option<String>,
    message: String,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RingLogEntry {
    timestamp_ms: i64,
    level: String,
    target: String,
    message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    op_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    fields: BTreeMap<String, String>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PerformanceTimeline {
    #[serde(rename = "displayTimeUnit")]
    display_time_unit: String,
    metadata: Value,
    #[serde(rename = "traceEvents")]
    trace_events: Vec<Value>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ObservationResult<T> {
    data: T,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ContentPage {
    contents: Vec<ObservationContent>,
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
enum ObservationContentFormat {
    Text,
    Json,
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum ParentLinkKind {
    Confirmed,
    Inferred,
}

#[derive(Serialize, ToSchema)]
#[serde(untagged)]
pub enum ObservationFrame {
    Change(ObservationChange),
    Reset(ObservationReset),
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ObservationReset {
    reset_required: bool,
    snapshot_sequence: i64,
}

#[derive(Serialize, ToSchema)]
#[serde(untagged)]
pub enum LiveFrame {
    Content(LiveContentBlock),
    Snapshot(LiveSnapshot),
    Gap(LiveGap),
    Finished(LiveFinished),
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LiveSnapshot {
    blocks: Vec<LiveContentBlock>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LiveGap {
    interaction_id: String,
    run_id: String,
    reason: String,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LiveFinished {
    interaction_id: String,
    run_id: String,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfirmedUsage {
    #[schema(required)]
    input_tokens: Option<i64>,
    #[schema(required)]
    output_tokens: Option<i64>,
    #[schema(required)]
    cache_read_tokens: Option<i64>,
    #[schema(required)]
    cache_write_tokens: Option<i64>,
    #[schema(required)]
    reasoning_tokens: Option<i64>,
    #[schema(required = false, nullable = false)]
    image_count: Option<i64>,
    #[schema(required = false, nullable = false)]
    input_characters: Option<i64>,
    #[schema(required = false, nullable = false)]
    audio_duration_ms: Option<i64>,
    #[schema(required = false, nullable = false)]
    coverage: Option<UsageCoverage>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UsageCoverage {
    attempt_count: i64,
    missing_input_tokens: i64,
    missing_output_tokens: i64,
    missing_cache_read_tokens: i64,
    missing_cache_write_tokens: i64,
    missing_reasoning_tokens: i64,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FailureDiagnostic {
    #[schema(required)]
    source: Option<String>,
    #[schema(required)]
    code: Option<String>,
    #[schema(required)]
    message: Option<String>,
    #[schema(required)]
    status_code: Option<u16>,
    #[schema(required)]
    upstream_code: Option<String>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ClientErrorService {
    id: String,
    name: String,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ClientErrorSummary {
    id: String,
    kind: String,
    r#type: String,
    request_id: String,
    started_at: i64,
    #[schema(required)]
    duration_ms: Option<i64>,
    #[schema(required)]
    api_key_id: Option<String>,
    #[schema(required)]
    api_key_name: Option<String>,
    #[schema(required = false, nullable = false)]
    project_id: Option<String>,
    #[schema(required = false, nullable = false)]
    project_name: Option<String>,
    #[schema(required)]
    client: Option<String>,
    #[schema(required)]
    model: Option<String>,
    #[schema(required)]
    model_display_name: Option<String>,
    services: Vec<ClientErrorService>,
    error: FailureDiagnostic,
    #[schema(required)]
    interaction_id: Option<String>,
    #[schema(required)]
    root_id: Option<String>,
    #[schema(required)]
    run_id: Option<String>,
    debug_status: String,
    observation_gap: bool,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ClientErrorPage {
    items: Vec<ClientErrorSummary>,
    total: i64,
    #[schema(required)]
    next_cursor: Option<String>,
    snapshot_sequence: i64,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ClientErrorDetail {
    request: ClientErrorSummary,
    events: Vec<ObservationEvent>,
    #[schema(required)]
    trace: Option<TraceManifest>,
    snapshot_sequence: i64,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ClientErrorGroupSummary {
    #[schema(required)]
    route_id: Option<String>,
    #[schema(required)]
    model: Option<String>,
    #[schema(required)]
    model_display_name: Option<String>,
    r#type: String,
    #[schema(required)]
    code: Option<String>,
    #[schema(required)]
    status_code: Option<u16>,
    count: i64,
    started_at: i64,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ClientErrorGroupPage {
    items: Vec<ClientErrorGroupSummary>,
    total: i64,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpstreamErrorSummary {
    id: String,
    run_id: String,
    #[schema(required)]
    interaction_id: Option<String>,
    #[schema(required)]
    root_id: Option<String>,
    request_id: String,
    started_at: i64,
    #[schema(required)]
    duration_ms: Option<i64>,
    backend_kind: String,
    #[schema(required)]
    provider_id: Option<String>,
    #[schema(required)]
    provider_name: Option<String>,
    #[schema(required = false, nullable = false)]
    worker_id: Option<String>,
    #[schema(required = false, nullable = false)]
    worker_name: Option<String>,
    #[schema(required = false, nullable = false)]
    engine_id: Option<String>,
    #[schema(required)]
    upstream_model: Option<String>,
    #[schema(required = false, nullable = false)]
    image_count: Option<i64>,
    #[schema(required = false, nullable = false)]
    input_characters: Option<i64>,
    #[schema(required = false, nullable = false)]
    audio_duration_ms: Option<i64>,
    #[schema(required)]
    model: Option<String>,
    #[schema(required)]
    model_display_name: Option<String>,
    #[schema(required)]
    api_key_id: Option<String>,
    #[schema(required)]
    api_key_name: Option<String>,
    #[schema(required = false, nullable = false)]
    project_id: Option<String>,
    #[schema(required = false, nullable = false)]
    project_name: Option<String>,
    #[schema(required)]
    client: Option<String>,
    error: FailureDiagnostic,
    outcome: String,
    debug_status: String,
    observation_gap: bool,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpstreamErrorPage {
    items: Vec<UpstreamErrorSummary>,
    total: i64,
    #[schema(required)]
    next_cursor: Option<String>,
    snapshot_sequence: i64,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpstreamAttemptTiming {
    id: String,
    started_at: i64,
    #[schema(required)]
    duration_ms: Option<i64>,
    status: String,
    backend_kind: String,
    #[schema(required)]
    provider_id: Option<String>,
    #[schema(required)]
    provider_name: Option<String>,
    #[schema(required = false, nullable = false)]
    worker_id: Option<String>,
    #[schema(required = false, nullable = false)]
    worker_name: Option<String>,
    #[schema(required = false, nullable = false)]
    engine_id: Option<String>,
    #[schema(required)]
    upstream_model: Option<String>,
    #[schema(required = false, nullable = false)]
    image_count: Option<i64>,
    #[schema(required = false, nullable = false)]
    input_characters: Option<i64>,
    #[schema(required = false, nullable = false)]
    audio_duration_ms: Option<i64>,
    #[schema(required)]
    status_code: Option<i64>,
    #[schema(required)]
    error_code: Option<String>,
    #[schema(required)]
    error_source: Option<String>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpstreamErrorDetail {
    error: UpstreamErrorSummary,
    attempts: Vec<UpstreamAttemptTiming>,
    events: Vec<ObservationEvent>,
    #[schema(required)]
    trace: Option<TraceManifest>,
    snapshot_sequence: i64,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ObservationEvent {
    sequence: i64,
    occurred_at: i64,
    #[schema(required)]
    interaction_id: Option<String>,
    #[schema(required)]
    run_id: Option<String>,
    #[schema(required)]
    rejection_id: Option<String>,
    kind: String,
    payload: Value,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ObservationChange {
    sequence: i64,
    occurred_at: i64,
    #[schema(required)]
    interaction_id: Option<String>,
    #[schema(required)]
    root_id: Option<String>,
    #[schema(required)]
    run_id: Option<String>,
    #[schema(required)]
    rejection_id: Option<String>,
    kind: String,
    boundary: bool,
    #[schema(required = false, nullable = false)]
    error_source: Option<String>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LiveContentBlock {
    block_id: String,
    interaction_id: String,
    run_id: String,
    kind: String,
    #[schema(required)]
    model_turn_id: Option<String>,
    #[schema(required)]
    attempt_id: Option<String>,
    occurred_at: i64,
    #[schema(required = false, nullable = false)]
    receive_order: Option<u64>,
    revision: u64,
    text: String,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ForestQuery {
    start_at: Option<i64>,
    end_at: Option<i64>,
    #[schema(required = false)]
    live_window: bool,
    anchor_at: Option<i64>,
    window_index: Option<u32>,
    cursor: Option<String>,
    limit: Option<u32>,
    provider: Option<String>,
    worker: Option<String>,
    model: Option<String>,
    api_key: Option<String>,
    project_id: Option<String>,
    status: Option<String>,
    min_runs: Option<i64>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ContentRef {
    content_id: i64,
    raw_len: i64,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ContentSummary {
    refs: Vec<ContentRef>,
    raw_len: i64,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ObservationContent {
    content_id: i64,
    format: ObservationContentFormat,
    raw_len: i64,
    body: Value,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct InteractionSummary {
    #[schema(required = false, nullable = false)]
    usage_source: Option<String>,
    #[schema(required = false, nullable = false)]
    owner_user_id: Option<String>,
    context_events: Vec<ObservationEvent>,
    id: String,
    root_id: String,
    #[schema(required)]
    parent_interaction_id: Option<String>,
    #[schema(required = false, nullable = false)]
    parent_link_kind: Option<ParentLinkKind>,
    #[schema(required)]
    generation_root_id: Option<String>,
    first_route_id: String,
    #[schema(required)]
    first_model_display_name: Option<String>,
    #[schema(required = false, nullable = false)]
    project_id: Option<String>,
    #[schema(required = false, nullable = false)]
    project_name: Option<String>,
    status: String,
    started_at: i64,
    last_active_at: i64,
    input: ContentSummary,
    output: ContentSummary,
    failed_request: bool,
    client_output_delivered: bool,
    #[schema(required = false)]
    tool_call_count: u64,
    #[schema(required = false)]
    thinking_count: u64,
    usage: ConfirmedUsage,
    debug_status: String,
    observation_gap: bool,
    matched: bool,
    last_event_sequence: i64,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ForestRoot {
    id: String,
    last_active_at: i64,
    interactions: Vec<InteractionSummary>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ForestPage {
    anchor_at: i64,
    window_index: u32,
    window_start: i64,
    window_end: i64,
    roots: Vec<ForestRoot>,
    root_total: i64,
    #[schema(required)]
    next_cursor: Option<String>,
    snapshot_sequence: i64,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RootChangesQuery {
    filters: ForestQuery,
    roots: Vec<RootChangesBaseline>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RootChangesBaseline {
    root_id: String,
    after_sequence: i64,
    known_interactions: Vec<KnownInteraction>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct KnownInteraction {
    id: String,
    last_event_sequence: i64,
    matched: bool,
    debug_status: String,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RootChangesPage {
    snapshot_sequence: i64,
    root_total: i64,
    reset_required: bool,
    changes: Vec<RootChange>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RootChange {
    root_id: String,
    last_active_at: i64,
    interactions: Vec<InteractionSummary>,
    removed_interaction_ids: Vec<String>,
    #[schema(required)]
    removal_reason: Option<String>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TraceManifest {
    trace_id: String,
    enabled: bool,
    status: String,
    bytes_written: u64,
    event_count: u64,
    reasons: Vec<String>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RunDetail {
    id: String,
    #[schema(required)]
    parent_run_id: Option<String>,
    #[schema(required)]
    generation_node_id: Option<String>,
    #[schema(required)]
    generation_parent_id: Option<String>,
    route_id: String,
    #[schema(required)]
    model_display_name: Option<String>,
    ingress_protocol: String,
    status: String,
    #[schema(required)]
    terminal_reason: Option<String>,
    user_interrupted: bool,
    debug_enabled: bool,
    client_output_committed: bool,
    started_at: i64,
    #[schema(required)]
    finished_at: Option<i64>,
    #[schema(required)]
    delivery_completed_at: Option<i64>,
    usage: ConfirmedUsage,
    events: Vec<ObservationEvent>,
    #[schema(required)]
    trace: Option<TraceManifest>,
    #[schema(required = false, nullable = false)]
    linked_ops: Vec<LinkedPlatformOpRef>,
    #[schema(required = false, nullable = false)]
    prefix_diagnostics: Vec<DecisionCheckpoint>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct InteractionDetail {
    interaction: InteractionSummary,
    root: ForestRoot,
    runs: Vec<RunDetail>,
    input_text: String,
    output_text: String,
    snapshot_sequence: i64,
    #[schema(required)]
    older_events_cursor: Option<i64>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct InteractionEventsPage {
    runs: Vec<RunDetail>,
    snapshot_sequence: i64,
    #[schema(required)]
    next_cursor: Option<i64>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RejectionSummary {
    id: String,
    occurred_at: i64,
    method: String,
    path: String,
    ingress_protocol: String,
    stage: String,
    code: String,
    status_code: u16,
    #[schema(required = false, nullable = false)]
    project_id: Option<String>,
    #[schema(required = false, nullable = false)]
    project_name: Option<String>,
    debug_enabled: bool,
    debug_status: String,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RejectionPage {
    items: Vec<RejectionSummary>,
    total: i64,
    #[schema(required)]
    next_cursor: Option<String>,
    snapshot_sequence: i64,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RejectionDetail {
    rejection: RejectionSummary,
    events: Vec<ObservationEvent>,
    #[schema(required)]
    trace: Option<TraceManifest>,
    snapshot_sequence: i64,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LinkedPlatformOpRef {
    op_id: String,
    domain: String,
    #[schema(required = false, nullable = false)]
    subject_id: Option<String>,
    reason: String,
}
