//! 传输契约只描述线上字段，不为存储类型引入 OpenAPI 依赖。
#![expect(
    dead_code,
    reason = "传输投影由 ToSchema 读取，运行时直接序列化业务类型"
)]
use serde::Serialize;
use serde_json::Value;
use utoipa::ToSchema;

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
