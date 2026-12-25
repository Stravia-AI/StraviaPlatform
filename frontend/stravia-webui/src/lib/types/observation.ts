export interface FailureDiagnostic {
  source: 'platform' | 'upstream' | null
  code: string | null
  message: string | null
  status_code: number | null
  upstream_code: string | null
}

export type ClientErrorType = 'failed' | 'rejected'

export type ClientErrorQuery = Omit<ForestQuery, 'status'> & { type?: ClientErrorType }

export interface ClientErrorSummary {
  id: string
  kind: 'rejection' | 'run'
  /** 终局错误的客户端分类；与记录种类（拒绝记录 / 运行）正交。 */
  type: ClientErrorType
  request_id: string
  started_at: number
  duration_ms: number | null
  api_key_id: string | null
  api_key_name: string | null
  project_id?: string | null
  project_name?: string | null
  client: string | null
  model: string | null
  model_display_name: string | null
  services: { id: string; name: string }[]
  error: FailureDiagnostic
  interaction_id: string | null
  root_id: string | null
  run_id: string | null
  debug_status: string
  observation_gap: boolean
}

export interface ClientErrorGroup {
  route_id: string | null
  model: string | null
  model_display_name: string | null
  type: ClientErrorType
  code: string | null
  status_code: number | null
  count: number
  started_at: number
}

export interface ClientErrorPage {
  items: ClientErrorSummary[]
  total: number
  next_cursor: string | null
  snapshot_sequence: number
}

export interface ClientErrorDetail {
  request: ClientErrorSummary
  events: ObservationEvent[]
  trace: TraceManifest | null
  snapshot_sequence: number
}

export type ExecutionBackendKind = 'provider' | 'worker'

export type UpstreamErrorOutcome = 'recovered' | 'caused_failure' | 'in_progress' | 'interrupted'

export type UpstreamErrorQuery = Omit<ForestQuery, 'status'> & { outcome?: UpstreamErrorOutcome }

export interface UpstreamErrorSummary {
  /** Target attempt id。 */
  id: string
  run_id: string
  interaction_id: string | null
  root_id: string | null
  request_id: string
  started_at: number
  duration_ms: number | null
  backend_kind?: ExecutionBackendKind
  provider_id: string | null
  provider_name: string | null
  worker_id?: string | null
  worker_name?: string | null
  engine_id?: string | null
  /** 实际发往上游的模型。 */
  upstream_model: string | null
  image_count?: number | null
  input_characters?: number | null
  audio_duration_ms?: number | null
  /** 客户端请求的路由模型。 */
  model: string | null
  model_display_name: string | null
  api_key_id: string | null
  api_key_name: string | null
  project_id?: string | null
  project_name?: string | null
  client: string | null
  error: FailureDiagnostic
  outcome: UpstreamErrorOutcome
  debug_status: string
  observation_gap: boolean
}

export interface UpstreamErrorPage {
  items: UpstreamErrorSummary[]
  total: number
  next_cursor: string | null
  snapshot_sequence: number
}

export interface UpstreamAttemptTiming {
  id: string
  started_at: number
  duration_ms: number | null
  status: string
  backend_kind?: ExecutionBackendKind
  provider_id: string | null
  provider_name: string | null
  worker_id?: string | null
  worker_name?: string | null
  engine_id?: string | null
  upstream_model: string | null
  image_count?: number | null
  input_characters?: number | null
  audio_duration_ms?: number | null
  status_code: number | null
  error_code: string | null
  error_source: FailureDiagnostic['source']
}

export interface UpstreamErrorDetail {
  error: UpstreamErrorSummary
  /** 同一运行内的全部尝试，按开始时间升序。 */
  attempts: UpstreamAttemptTiming[]
  events: ObservationEvent[]
  trace: TraceManifest | null
  snapshot_sequence: number
}

export interface ConfirmedUsage {
  /** 管理输入已按 attempt 扣除缓存读取；原始上游事件不使用此展示契约。 */
  input_tokens: number | null
  output_tokens: number | null
  cache_read_tokens: number | null
  cache_write_tokens: number | null
  reasoning_tokens: number | null
  image_count?: number | null
  input_characters?: number | null
  audio_duration_ms?: number | null
  coverage?: UsageCoverage
}

export interface UsageCoverage {
  attempt_count: number
  missing_input_tokens: number
  missing_output_tokens: number
  missing_cache_read_tokens: number
  missing_cache_write_tokens: number
  missing_reasoning_tokens: number
}

export interface ObservationEvent {
  sequence: number
  occurred_at: number
  interaction_id: string | null
  run_id: string | null
  rejection_id: string | null
  kind: string
  payload: unknown
}

export interface ForestQuery {
  live_window?: boolean
  start_at?: number
  end_at?: number
  anchor_at?: number
  window_index?: number
  cursor?: string
  limit?: number
  provider?: string
  worker?: string
  model?: string
  api_key?: string
  project_id?: string
  status?: string
  min_runs?: number
}

export interface ObservationOutputPreview {
  text: string
  /** 完整已接收输出中的 UTF-16 起点；尾窗滑动无需保留或复制前文。 */
  start: number
}

export interface InteractionNodeData extends Record<string, unknown> {
  interaction: InteractionSummary
  onSelectedPath: boolean
  subdued: boolean
  outputPreview?: ObservationOutputPreview
  outputActive?: boolean
  outputSnapshotKey?: number
}

/** Observation 引用的一份正文；`raw_len` 是原始字节数，不是字符数。 */
export interface ObservationContentRef {
  content_id: number
  raw_len: number
}

/** 有序正文引用；拼接顺序即 `refs` 顺序。列表与变更接口只返回引用，正文经内容端点按需读取。 */
export interface ObservationContentSummary {
  refs: ObservationContentRef[]
  /** 各引用原始字节数之和，不含拼接分隔符。 */
  raw_len: number
}

export interface ObservationContent {
  content_id: number
  format: 'text' | 'json'
  raw_len: number
  /** 文本为字符串；JSON 单元为解析后的值。文本已按当前有效映射遮蔽。 */
  body: unknown
}

export interface ObservationContentsPage {
  contents: ObservationContent[]
}

/**
 * 内容端点的条件请求结果。正文按当前凭据映射遮蔽，ETag 随映射版本变化，
 * 因此客户端只缓存「ETag + 正文」，每次读取都带 `If-None-Match` 重新验证。
 */
export type ObservationContentsResponse =
  { status: 'not-modified' } | { status: 'modified'; etag: string | null; contents: ObservationContent[] }

export interface InteractionSummary {
  context_events: ObservationEvent[]
  id: string
  root_id: string
  parent_interaction_id: string | null
  parent_link_kind?: 'confirmed' | 'inferred' | null
  generation_root_id: string | null
  first_route_id: string
  first_model_display_name: string | null
  status: string
  started_at: number
  last_active_at: number
  input: ObservationContentSummary
  output: ObservationContentSummary
  failed_request: boolean
  client_output_delivered: boolean
  tool_call_count?: number
  thinking_count?: number
  usage: ConfirmedUsage
  debug_status: string
  observation_gap: boolean
  matched: boolean
  last_event_sequence: number
}

export interface ForestRoot {
  id: string
  last_active_at: number
  interactions: InteractionSummary[]
}

export interface ForestPage {
  anchor_at: number
  window_index: number
  window_start: number
  window_end: number
  roots: ForestRoot[]
  root_total: number
  next_cursor: string | null
  snapshot_sequence: number
}

export interface RootChangesQuery {
  filters: ForestQuery
  roots: {
    root_id: string
    after_sequence: number
    known_interactions: Pick<InteractionSummary, 'id' | 'last_event_sequence' | 'matched' | 'debug_status'>[]
  }[]
}

export interface RootChangesPage {
  snapshot_sequence: number
  root_total: number
  reset_required: boolean
  changes: {
    root_id: string
    last_active_at: number
    interactions: InteractionSummary[]
    removed_interaction_ids: string[]
    removal_reason: 'deleted' | 'filter' | 'window' | null
  }[]
}

export interface ObservationChange {
  sequence: number
  occurred_at: number
  interaction_id: string | null
  root_id: string | null
  run_id: string | null
  rejection_id: string | null
  kind: string
  boundary: boolean
  /** 仅有错误的上游尝试结束时携带（`target_attempt_finished` 或合并了最后一次尝试的 `model_turn_finished`）；上游错误列表据此判断是否需要静默刷新。 */
  error_source?: FailureDiagnostic['source']
}

export type ToolExecutionLocation =
  'platform_local' | 'local' | 'worker_offloaded' | 'remote_worker' | 'fallback_to_platform'

export type WebFetchStage = 'stage1_builtin_http' | 'stage2_web_provider' | 'audio_stt_bridge'

export interface PlatformToolDiagnostics {
  execution_location?: ToolExecutionLocation | (string & {}) | null
  worker_id?: string | null
  worker_name?: string | null
  web_provider_id?: string | null
  fetch_stage?: WebFetchStage | (string & {}) | null
  fallback_reason?: string | null
  attempts?: number | null
  transferred_bytes?: number | null
}

export interface PlatformToolFinishedPayload {
  model_turn_id: string
  tool_id: string
  status: string
  duration_ms: number
  content?: unknown
  diagnostics?: PlatformToolDiagnostics | null
}

export interface TraceManifest {
  trace_id: string
  enabled: boolean
  status: string
  bytes_written: number
  event_count: number
  reasons: string[]
}

export interface RunDetail {
  id: string
  parent_run_id: string | null
  generation_node_id: string | null
  generation_parent_id: string | null
  route_id: string
  model_display_name: string | null
  ingress_protocol: string
  status: string
  terminal_reason: string | null
  user_interrupted: boolean
  debug_enabled: boolean
  client_output_committed: boolean
  started_at: number
  finished_at: number | null
  delivery_completed_at: number | null
  usage: ConfirmedUsage
  events: ObservationEvent[]
  trace: TraceManifest | null
  linked_ops?: LinkedPlatformOpRef[]
  prefix_diagnostics?: PrefixDiagnosticsCheckpoint[]
}

export interface LiveContentBlock {
  block_id: string
  interaction_id: string
  run_id: string
  kind: 'client_visible_content_delta' | 'model_thinking_delta'
  model_turn_id: string | null
  attempt_id: string | null
  occurred_at: number
  receive_order?: number
  revision: number
  text: string
}

export interface InteractionEventsQuery {
  after_sequence?: number
  before_sequence?: number
  through_sequence?: number
  limit?: number
}

export interface InteractionEventsPage {
  runs: RunDetail[]
  snapshot_sequence: number
  next_cursor: number | null
}

export interface InteractionDetail {
  older_events_cursor: number | null
  interaction: InteractionSummary
  /** 根 Run 最新的完整用户输入（多个文本单元以换行连接）。 */
  input_text: string
  /** 完整可见输出（块内以空行连接，模型轮次之间以空行分隔）。 */
  output_text: string
  root: ForestRoot
  runs: RunDetail[]
  snapshot_sequence: number
}

export interface DebugState {
  always_on: boolean
  rolling_window_secs: number
  rolling_bytes: number
  pinned_bytes: number
  retained_bytes: number
  pinned_error_count: number
  partial_trace_count: number
  retention_days: number
}

export interface PerformanceRecordingState {
  enabled: boolean
  started_at: number | null
  expires_at: number | null
  remaining_ms: number | null
  max_duration_secs: number
}

export interface LinkedPlatformOpRef {
  op_id: string
  domain: string
  subject_id?: string | null
  reason: string
}

export interface ErrorCause {
  layer: string
  component: string
  plugin_id?: string | null
  plugin_digest?: string | null
  code: string
  kind: string
  retryable: boolean
  http_status?: number | null
  upstream_code?: string | null
  message: string
}

export interface RuntimeSnapshot {
  stravia_version: string
  os: string
  arch: string
  provider_id?: string | null
  vendor_id?: string | null
  plugin_id?: string | null
  plugin_digest?: string | null
  route_summary?: string | null
}

export interface RingLogEntry {
  timestamp_ms: number
  level: string
  target: string
  message: string
  fields?: Record<string, string>
}

export interface PlatformErrorSummary {
  id: string
  trace_id: string
  domain: string
  subject_id?: string | null
  subject_name?: string | null
  occurred_at: number
  pinned_at: number
  promotion_reason: string
  error_fingerprint?: string | null
  error_code?: string | null
  http_status?: number | null
  message?: string | null
  linked_run_id?: string | null
  debug_status: string
  bytes_written: number
}

export type PrefixAffinitySource = 'conversation' | 'prefix_cache' | 'continuation' | 'last_selected' | (string & {})

export interface PrefixDiagnosticsCheckpoint {
  checkpoint: 'prefix_diagnostics'
  /** Layer 1：规范控制段哈希前 16 位十六进制摘要。 */
  controls_hash_prefix: string
  total_items: number
  total_units: number
  matched_prefix_units?: number | null
  divergence_item_index?: number | null
  affinity_source?: PrefixAffinitySource | null
  /** Layer 2：执行轨迹世代与 Egress 改写计数。 */
  trajectory_epoch: number
  provider_switched: boolean
  protected_reasoning_stripped_count: number
  configuration_updates_removed_count: number
  mid_conv_system_downgraded_count?: number | null
  inline_boundary_preserved: boolean
  continuation_trimmed_items: number
}

export type DecisionCheckpoint = PrefixDiagnosticsCheckpoint | { checkpoint: string; [key: string]: unknown }

export interface PlatformErrorDetail {
  summary: PlatformErrorSummary
  runtime_snapshot: RuntimeSnapshot
  error_fingerprint?: string | null
  error_chain: ErrorCause[]
  checkpoints: DecisionCheckpoint[]
  tracing_window: RingLogEntry[]
  linked_run_id?: string | null
  trace: TraceManifest
}

export interface PlatformErrorPage {
  items: PlatformErrorSummary[]
  next_cursor: string | null
  total: number
}

export interface PlatformErrorQuery {
  domain?: string
  subject_id?: string
  start_at?: number
  end_at?: number
  cursor?: string
  limit?: number
}

export interface ClearHistoryResult {
  deleted_interactions: number
  deleted_rejections: number
  skipped_active: number
}

export type BundleResourceKind = 'interaction' | 'rejected_request' | 'platform_op'

export interface BundleRequest {
  kind: BundleResourceKind
  resource_id: string
  through_sequence?: number
}

export interface DownloadTicket {
  download_url: string
  expires_at: number
  through_sequence: number
}

export type ObservationStreamUpdate =
  { type: 'event'; event: ObservationChange } | { type: 'reset_required'; snapshot_sequence: number }

export type ObservationLiveUpdate =
  | { type: 'live_content'; block: LiveContentBlock }
  | { type: 'live_snapshot'; blocks: LiveContentBlock[] }
  | { type: 'live_gap'; interaction_id: string; run_id: string; reason: string }
  | { type: 'live_finished'; interaction_id: string; run_id: string }
