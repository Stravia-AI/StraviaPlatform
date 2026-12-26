import {
  type Check as FieldCheck,
  type Row,
  arrayOf,
  nullable,
  nullableSafeInteger as nullableInteger,
  nullableText,
  row,
  text,
} from './response-checks.js'

// 只有完整的快照才能替换工作区基线；SDK 的静态类型不能验证服务端实际返回的 JSON。
function rows(value: unknown, valid: (item: Row) => boolean): boolean {
  return Array.isArray(value) && value.every((item: unknown) => row(item) && valid(item))
}
const integer = Number.isSafeInteger
const identified = (item: Row) => typeof item.id === 'string' && item.id.length > 0
const usage = (v: unknown) =>
  row(v) &&
  nullableInteger(v.input_tokens) &&
  nullableInteger(v.output_tokens) &&
  nullableInteger(v.cache_read_tokens) &&
  nullableInteger(v.cache_write_tokens) &&
  nullableInteger(v.reasoning_tokens)
const event = (item: Row) =>
  integer(item.sequence) &&
  integer(item.occurred_at) &&
  nullableText(item.interaction_id) &&
  nullableText(item.run_id) &&
  nullableText(item.rejection_id) &&
  text(item.kind) &&
  'payload' in item
const summary = (value: unknown) =>
  row(value) && integer(value.raw_len) && rows(value.refs, (ref) => integer(ref.content_id) && integer(ref.raw_len))
const optionalNonNegativeInteger = (value: unknown) =>
  value === undefined || (typeof value === 'number' && integer(value) && value >= 0)
const interaction = (item: Row) =>
  identified(item) &&
  text(item.root_id) &&
  nullableText(item.parent_interaction_id) &&
  nullableText(item.generation_root_id) &&
  text(item.first_route_id) &&
  nullableText(item.first_model_display_name) &&
  integer(item.started_at) &&
  integer(item.last_event_sequence) &&
  integer(item.last_active_at) &&
  typeof item.matched === 'boolean' &&
  typeof item.failed_request === 'boolean' &&
  typeof item.client_output_delivered === 'boolean' &&
  optionalNonNegativeInteger(item.tool_call_count) &&
  optionalNonNegativeInteger(item.thinking_count) &&
  typeof item.observation_gap === 'boolean' &&
  text(item.debug_status) &&
  text(item.status) &&
  usage(item.usage) &&
  summary(item.input) &&
  summary(item.output) &&
  rows(item.context_events, event)
const root = (item: Row) => identified(item) && integer(item.last_active_at) && rows(item.interactions, interaction)
const trace = (value: unknown) =>
  value === null ||
  (row(value) &&
    text(value.trace_id) &&
    typeof value.enabled === 'boolean' &&
    text(value.status) &&
    typeof value.bytes_written === 'number' &&
    integer(value.bytes_written) &&
    value.bytes_written >= 0 &&
    typeof value.event_count === 'number' &&
    integer(value.event_count) &&
    value.event_count >= 0 &&
    Array.isArray(value.reasons) &&
    value.reasons.every(text))
const attempt = (item: Row) =>
  identified(item) &&
  integer(item.started_at) &&
  nullableInteger(item.duration_ms) &&
  text(item.status) &&
  text(item.backend_kind) &&
  nullableText(item.provider_id) &&
  nullableText(item.provider_name) &&
  nullableText(item.upstream_model) &&
  nullableInteger(item.status_code) &&
  nullableText(item.error_code) &&
  nullableText(item.error_source)
const run = (item: Row) =>
  identified(item) &&
  usage(item.usage) &&
  text(item.status) &&
  nullableText(item.parent_run_id) &&
  nullableText(item.generation_node_id) &&
  nullableText(item.generation_parent_id) &&
  text(item.route_id) &&
  nullableText(item.model_display_name) &&
  text(item.ingress_protocol) &&
  nullableText(item.terminal_reason) &&
  typeof item.user_interrupted === 'boolean' &&
  typeof item.debug_enabled === 'boolean' &&
  typeof item.client_output_committed === 'boolean' &&
  integer(item.started_at) &&
  nullableInteger(item.finished_at) &&
  nullableInteger(item.delivery_completed_at) &&
  trace(item.trace) &&
  rows(item.events, event) &&
  (item.prefix_diagnostics === undefined || rows(item.prefix_diagnostics, checkpointFields.prefix_diagnostics))
const failure = (item: Row) =>
  identified(item) &&
  integer(item.started_at) &&
  nullableInteger(item.duration_ms) &&
  text(item.request_id) &&
  nullableText(item.api_key_id) &&
  nullableText(item.api_key_name) &&
  nullableText(item.client) &&
  nullableText(item.model) &&
  nullableText(item.model_display_name) &&
  nullableText(item.interaction_id) &&
  nullableText(item.root_id) &&
  nullableText(item.run_id) &&
  text(item.debug_status) &&
  typeof item.observation_gap === 'boolean' &&
  row(item.error) &&
  nullableText(item.error.code) &&
  nullableText(item.error.message) &&
  nullableText(item.error.source) &&
  nullableInteger(item.error.status_code) &&
  nullableText(item.error.upstream_code)
const clientFailure = (item: Row) =>
  failure(item) &&
  (item.kind === 'run' || item.kind === 'rejection') &&
  (item.type === 'failed' || item.type === 'rejected') &&
  rows(item.services, (service) => identified(service) && text(service.name))
const upstreamFailure = (item: Row) =>
  failure(item) &&
  text(item.outcome) &&
  text(item.backend_kind) &&
  nullableText(item.provider_id) &&
  nullableText(item.provider_name) &&
  nullableText(item.upstream_model)
const page = (data: Row) => integer(data.total) && (data.next_cursor === null || typeof data.next_cursor === 'string')
const snapshot = (data: Row) => integer(data.snapshot_sequence)
const cursor = (value: unknown) => value === null || integer(value)

const count = (v: unknown) => typeof v === 'number' && integer(v) && v >= 0
function closed(required: Record<string, FieldCheck>, optional: Record<string, FieldCheck> = {}): FieldCheck {
  return (value) =>
    row(value) &&
    Object.keys(required).every((k) => Object.hasOwn(value, k) && required[k](value[k])) &&
    Object.keys(value).every((k) => Object.hasOwn(required, k) || (Object.hasOwn(optional, k) && optional[k](value[k])))
}
function mapOf(check: FieldCheck): FieldCheck {
  return (value) => row(value) && Object.values(value).every(check)
}
const runtimeSnapshot = closed(
  { os: text, arch: text, stravia_version: text },
  {
    provider_id: text,
    vendor_id: text,
    plugin_id: text,
    plugin_version: text,
    plugin_digest: text,
    route_summary: text,
  },
)
const counts = mapOf(count)
const checkpointFields: Record<string, FieldCheck> = {
  runtime_snapshot: closed({ checkpoint: text, runtime_snapshot: runtimeSnapshot }),
  ingress_parse: closed(
    { checkpoint: text, protocol: text },
    { unknown_field_paths: arrayOf(text), validation_error_path: text, validation_error_code: text },
  ),
  attribution: closed(
    { checkpoint: text, matched_rule: text },
    {
      parent_run_id: text,
      interaction_id: text,
      rejected_candidates: arrayOf(closed({ candidate_id: text, reason: text })),
    },
  ),
  hook_and_redaction: closed(
    { checkpoint: text },
    {
      hooks: arrayOf(
        closed({ hook_id: text, duration_ms: count, action: text }, { modified_pointer_paths: arrayOf(text) }),
      ),
      redaction_rule_hits: arrayOf(closed({ rule_id: text, replacement_count: count })),
    },
  ),
  routing_selection: closed(
    { checkpoint: text, route_id: text },
    {
      strategy: text,
      affinity_hit: text,
      candidates: arrayOf(
        closed(
          { target_id: text, eligible: (v) => typeof v === 'boolean' },
          { provider_id: text, model_id: text, exclusion_reason: text },
        ),
      ),
      selected_target_id: text,
      failover_reason: text,
    },
  ),
  protocol_and_projection: closed(
    { checkpoint: text, stage: text },
    {
      lossy_warnings: arrayOf(closed({ field_path: text, action: text, reason: text })),
      stream_event_reconciliation: closed({
        upstream_counts: counts,
        canonical_counts: counts,
        client_projected_counts: counts,
      }),
    },
  ),
  timing_and_headers: closed(
    { checkpoint: text },
    {
      milestones: arrayOf(closed({ stage: text, occurred_at_ms: integer, elapsed_ms: integer }, { attempt_id: text })),
      troubleshooting_headers: arrayOf((v) => Array.isArray(v) && v.length === 2 && v.every(text)),
    },
  ),
  linked_platform_op: closed({ checkpoint: text, op_id: text, domain: text, reason: text }, { subject_id: text }),
  platform_step: closed({ checkpoint: text, step: text, outcome: text }, { details: mapOf(text) }),
  prefix_diagnostics: closed(
    {
      checkpoint: text,
      controls_hash_prefix: text,
      total_items: count,
      total_units: count,
      trajectory_epoch: count,
      provider_switched: (v) => typeof v === 'boolean',
      protected_reasoning_stripped_count: count,
      configuration_updates_removed_count: count,
      inline_boundary_preserved: (v) => typeof v === 'boolean',
      continuation_trimmed_items: count,
    },
    {
      matched_prefix_units: nullable(count),
      divergence_item_index: nullable(count),
      affinity_source: nullableText,
      mid_conv_system_downgraded_count: nullable(count),
    },
  ),
}
function checkpoint(item: Row): boolean {
  const kind = item.checkpoint
  return text(kind) && Object.hasOwn(checkpointFields, kind) && checkpointFields[kind](item)
}

const platformSummary = (item: Row) =>
  identified(item) &&
  text(item.trace_id) &&
  text(item.domain) &&
  integer(item.occurred_at) &&
  integer(item.pinned_at) &&
  text(item.promotion_reason) &&
  text(item.debug_status) &&
  count(item.bytes_written) &&
  nullableInteger(item.http_status) &&
  ['subject_id', 'subject_name', 'message', 'error_code', 'error_fingerprint', 'linked_run_id'].every((k) =>
    nullableText(item[k]),
  )

const observationSnapshot = {
  debug: (data: Row) =>
    Object.keys(data).length === 8 &&
    typeof data.always_on === 'boolean' &&
    [
      'rolling_window_secs',
      'rolling_bytes',
      'pinned_bytes',
      'retained_bytes',
      'pinned_error_count',
      'partial_trace_count',
      'retention_days',
    ].every((k) => count(data[k])),
  history: (data: Row) =>
    Object.keys(data).length === 3 &&
    count(data.deleted_interactions) &&
    count(data.deleted_rejections) &&
    count(data.skipped_active),
  recording: (data: Row) =>
    Object.keys(data).length === 5 &&
    count(data.remaining_ms) &&
    count(data.max_duration_secs) &&
    (data.enabled === true
      ? count(data.started_at) &&
        count(data.expires_at) &&
        Number(data.expires_at) > Number(data.started_at) &&
        Number(data.remaining_ms) <= Number(data.max_duration_secs) * 1000
      : data.enabled === false && data.started_at === null && data.expires_at === null && data.remaining_ms === 0),
  platformErrors: (data: Row) =>
    count(data.total) && nullableText(data.next_cursor) && rows(data.items, platformSummary),
  platformError: (data: Row, id?: string) =>
    row(data.summary) &&
    data.summary.id === id &&
    platformSummary(data.summary) &&
    runtimeSnapshot(data.runtime_snapshot) &&
    nullableText(data.error_fingerprint) &&
    nullableText(data.linked_run_id) &&
    data.trace !== null &&
    trace(data.trace) &&
    rows(data.checkpoints, checkpoint) &&
    rows(
      data.error_chain,
      (x) =>
        text(x.layer) &&
        text(x.component) &&
        text(x.code) &&
        text(x.kind) &&
        typeof x.retryable === 'boolean' &&
        text(x.message),
    ) &&
    rows(data.tracing_window, (x) => integer(x.timestamp_ms) && text(x.level) && text(x.target) && text(x.message)),
  ticket: (data: Row) =>
    Object.keys(data).length === 3 &&
    typeof data.download_url === 'string' &&
    /^\/api\/v1\/observations\/debug-bundles\/[a-f0-9]{64}$/.test(data.download_url) &&
    count(data.expires_at) &&
    count(data.through_sequence),
  forest: (data: Row) =>
    snapshot(data) &&
    integer(data.root_total) &&
    integer(data.anchor_at) &&
    integer(data.window_index) &&
    integer(data.window_start) &&
    integer(data.window_end) &&
    (data.next_cursor === null || typeof data.next_cursor === 'string') &&
    rows(data.roots, root),
  changes: (data: Row) =>
    snapshot(data) &&
    integer(data.root_total) &&
    typeof data.reset_required === 'boolean' &&
    rows(
      data.changes,
      (item) =>
        typeof item.root_id === 'string' &&
        integer(item.last_active_at) &&
        rows(item.interactions, interaction) &&
        Array.isArray(item.removed_interaction_ids) &&
        item.removed_interaction_ids.every((id) => typeof id === 'string') &&
        'removal_reason' in item,
    ),
  interaction: (data: Row, id?: string) =>
    snapshot(data) &&
    row(data.interaction) &&
    data.interaction.id === id &&
    interaction(data.interaction) &&
    row(data.root) &&
    root(data.root) &&
    rows(data.runs, run) &&
    cursor(data.older_events_cursor) &&
    typeof data.input_text === 'string' &&
    typeof data.output_text === 'string',
  events: (data: Row) => snapshot(data) && rows(data.runs, run) && cursor(data.next_cursor),
  contents: (data: Row) =>
    rows(
      data.contents,
      (item) =>
        integer(item.content_id) &&
        integer(item.raw_len) &&
        'body' in item &&
        (item.format === 'json' || (item.format === 'text' && typeof item.body === 'string')),
    ),
  groups: (data: Row) =>
    integer(data.total) &&
    rows(
      data.items,
      (item) =>
        nullableText(item.route_id) &&
        nullableText(item.model) &&
        nullableText(item.model_display_name) &&
        nullableText(item.code) &&
        nullableInteger(item.status_code) &&
        integer(item.count) &&
        integer(item.started_at) &&
        (item.type === 'failed' || item.type === 'rejected'),
    ),
  clientErrors: (data: Row) => snapshot(data) && page(data) && rows(data.items, clientFailure),
  upstreamErrors: (data: Row) => snapshot(data) && page(data) && rows(data.items, upstreamFailure),
  clientError: (data: Row, id?: string, kind?: string) =>
    snapshot(data) &&
    row(data.request) &&
    data.request.id === id &&
    data.request.kind === kind &&
    clientFailure(data.request) &&
    trace(data.trace) &&
    rows(data.events, event),
  upstreamError: (data: Row, id?: string) =>
    snapshot(data) &&
    row(data.error) &&
    data.error.id === id &&
    upstreamFailure(data.error) &&
    rows(data.attempts, attempt) &&
    trace(data.trace) &&
    rows(data.events, event),
}

export function observationData<T>(
  envelope: unknown,
  key: keyof typeof observationSnapshot,
  id?: string,
  kind?: string,
): T {
  if (
    !row(envelope) ||
    Object.keys(envelope).length !== 1 ||
    'error' in envelope ||
    !row(envelope.data) ||
    'TaskError' in envelope.data ||
    'task_error' in envelope.data ||
    'commit_state' in envelope.data ||
    ('error' in envelope.data && key !== 'upstreamError') ||
    !observationSnapshot[key](envelope.data, id, kind)
  )
    throw new Error('Invalid observation snapshot')
  return envelope.data as T
}
