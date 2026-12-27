import type * as Admin from '#lib/generated/admin/types.gen.js'
import type { NullableOptional } from './nullable-optional'

export type {
  UsageCoverage,
  ObservationEvent,
  /**
   * body：文本为字符串；JSON 单元为解析后的值。文本已按当前有效映射遮蔽。
   */
  ObservationContent,
  TraceManifest,
  DebugState,
  ErrorCause,
  ClearHistoryResult,
  DownloadTicket,
} from '#lib/generated/admin/types.gen.js'

export interface FailureDiagnostic extends Omit<Admin.FailureDiagnostic, 'source'> {
  source: 'platform' | 'upstream' | null
}

export type ClientErrorType = 'failed' | 'rejected'

export type ClientErrorQuery = Omit<ForestQuery, 'status'> & { type?: ClientErrorType }

export interface ClientErrorSummary extends Omit<
  NullableOptional<Admin.ClientErrorSummary>,
  'kind' | 'type' | 'error'
> {
  kind: 'rejection' | 'run'
  /** 终局错误的客户端分类；与记录种类（拒绝记录 / 运行）正交。 */
  type: ClientErrorType
  error: FailureDiagnostic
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

export interface ClientErrorPage extends Omit<Admin.ClientErrorPage, 'items'> {
  items: ClientErrorSummary[]
}

export interface ClientErrorDetail extends Omit<Admin.ClientErrorDetail, 'request'> {
  request: ClientErrorSummary
}

export type ExecutionBackendKind = 'provider' | 'worker'

export type UpstreamErrorOutcome = 'recovered' | 'caused_failure' | 'in_progress' | 'interrupted'

export type UpstreamErrorQuery = Omit<ForestQuery, 'status'> & { outcome?: UpstreamErrorOutcome }

export interface UpstreamErrorSummary extends Omit<
  NullableOptional<Admin.UpstreamErrorSummary>,
  'backend_kind' | 'error' | 'outcome'
> {
  backend_kind?: ExecutionBackendKind
  error: FailureDiagnostic
  outcome: UpstreamErrorOutcome
}

export interface UpstreamErrorPage extends Omit<Admin.UpstreamErrorPage, 'items'> {
  items: UpstreamErrorSummary[]
}

export interface UpstreamAttemptTiming extends Omit<
  NullableOptional<Admin.UpstreamAttemptTiming>,
  'backend_kind' | 'error_source'
> {
  backend_kind?: ExecutionBackendKind
  error_source: FailureDiagnostic['source']
}

export interface UpstreamErrorDetail extends Omit<Admin.UpstreamErrorDetail, 'error' | 'attempts'> {
  error: UpstreamErrorSummary
  /** 同一运行内的全部尝试，按开始时间升序。 */
  attempts: UpstreamAttemptTiming[]
}

export interface ConfirmedUsage extends Omit<
  Admin.ConfirmedUsage,
  'image_count' | 'input_characters' | 'audio_duration_ms'
> {
  image_count?: number | null
  input_characters?: number | null
  audio_duration_ms?: number | null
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

export interface ObservationContentsPage {
  contents: Admin.ObservationContent[]
}

/**
 * 内容端点的条件请求结果。正文按当前凭据映射遮蔽，ETag 随映射版本变化，
 * 因此客户端只缓存「ETag + 正文」，每次读取都带 `If-None-Match` 重新验证。
 */
export type ObservationContentsResponse =
  { status: 'not-modified' } | { status: 'modified'; etag: string | null; contents: Admin.ObservationContent[] }

export interface InteractionSummary {
  context_events: Admin.ObservationEvent[]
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

export interface ForestPage extends Omit<Admin.ForestPage, 'roots'> {
  roots: ForestRoot[]
}

export interface RootChangesQuery {
  filters: ForestQuery
  roots: {
    root_id: string
    after_sequence: number
    known_interactions: Pick<InteractionSummary, 'id' | 'last_event_sequence' | 'matched' | 'debug_status'>[]
  }[]
}

export interface RootChangesPage extends Omit<Admin.RootChangesPage, 'changes'> {
  changes: {
    root_id: string
    last_active_at: number
    interactions: InteractionSummary[]
    removed_interaction_ids: string[]
    removal_reason: 'deleted' | 'filter' | 'window' | null
  }[]
}

export interface ObservationChange extends Omit<Admin.ObservationChange, 'error_source'> {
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

export interface RunDetail extends Omit<Admin.RunDetail, 'usage' | 'linked_ops' | 'prefix_diagnostics'> {
  usage: ConfirmedUsage
  linked_ops?: LinkedPlatformOpRef[]
  prefix_diagnostics?: PrefixDiagnosticsCheckpoint[]
}

export interface LiveContentBlock extends Omit<Admin.LiveContentBlock, 'kind'> {
  kind: 'client_visible_content_delta' | 'model_thinking_delta'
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

export interface InteractionDetail extends Omit<Admin.InteractionDetail, 'interaction' | 'root' | 'runs'> {
  interaction: InteractionSummary
  root: ForestRoot
  runs: RunDetail[]
}

export interface PerformanceRecordingState extends Omit<Admin.PerformanceRecordingState, 'remaining_ms'> {
  remaining_ms: number | null
}

export type LinkedPlatformOpRef = NullableOptional<Admin.LinkedPlatformOpRef>

/** 调试包的运行环境，不是 Worker 的 Admin.RuntimeSnapshot。 */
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

export interface PlatformErrorSummary extends Omit<
  Admin.PlatformErrorSummary,
  'subject_id' | 'subject_name' | 'error_fingerprint' | 'error_code' | 'http_status' | 'message' | 'linked_run_id'
> {
  subject_id?: string | null
  subject_name?: string | null
  error_fingerprint?: string | null
  error_code?: string | null
  http_status?: number | null
  message?: string | null
  linked_run_id?: string | null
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

export interface PlatformErrorDetail extends Omit<
  Admin.PlatformErrorDetail,
  'summary' | 'runtime_snapshot' | 'error_fingerprint' | 'checkpoints' | 'tracing_window' | 'linked_run_id'
> {
  summary: PlatformErrorSummary
  runtime_snapshot: RuntimeSnapshot
  error_fingerprint?: string | null
  checkpoints: DecisionCheckpoint[]
  tracing_window: RingLogEntry[]
  linked_run_id?: string | null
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

export type BundleResourceKind = 'interaction' | 'rejected_request' | 'platform_op'

export interface BundleRequest {
  kind: BundleResourceKind
  resource_id: string
  through_sequence?: number
}

export type ObservationStreamUpdate =
  { type: 'event'; event: ObservationChange } | { type: 'reset_required'; snapshot_sequence: number }

export type ObservationLiveUpdate =
  | { type: 'live_content'; block: LiveContentBlock }
  | { type: 'live_snapshot'; blocks: LiveContentBlock[] }
  | { type: 'live_gap'; interaction_id: string; run_id: string; reason: string }
  | { type: 'live_finished'; interaction_id: string; run_id: string }
