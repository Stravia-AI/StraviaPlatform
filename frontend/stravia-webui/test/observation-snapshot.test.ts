import { expect, test } from 'bun:test'
import contractFixture from './fixtures/prefix-diagnostics-contract.json'
import { observationData } from '#lib/observation-snapshot.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { observationEmptyOutputLabel } from '#lib/observation-labels.js'
import { setLocale } from '#lib/paraglide/runtime.js'

test('diagnostic snapshots reject external links, partial recording states and mixed errors', () => {
  const ticket = {
    download_url: `/api/v1/observations/debug-bundles/${'a'.repeat(64)}`,
    expires_at: 100,
    through_sequence: 1,
  }
  expect(observationData({ data: ticket }, 'ticket')).toBe(ticket)
  for (const download_url of [
    'https://example.invalid/download',
    ticket.download_url + '?new=1',
    '/api/v1/observations/debug-bundles/..',
  ])
    expect(() => observationData({ data: { ...ticket, download_url } }, 'ticket')).toThrow()
  const recording = { enabled: false, remaining_ms: 0, max_duration_secs: 900, started_at: null, expires_at: null }
  expect(observationData({ data: recording }, 'recording')).toBe(recording)
  for (const data of [
    { ...recording, enabled: true },
    { ...recording, remaining_ms: -1 },
    { ...recording, expires_at: undefined },
    { ...recording, TaskError: 'private' },
  ])
    expect(() => observationData({ data }, 'recording')).toThrow()
  expect(localizeBackendErrorMessage({ code: 'HTTP_422', message: 'private' }, 'en-US')).not.toContain('private')
})

test('platform detail checks each closed checkpoint including nested values', () => {
  const runtime_snapshot = { os: 'linux', arch: 'x64', stravia_version: '1' }
  const detail = {
    summary: {
      id: 'op',
      trace_id: 't',
      domain: 'mcp',
      occurred_at: 1,
      pinned_at: 2,
      promotion_reason: 'error',
      debug_status: 'pinned',
      bytes_written: 1,
      http_status: null,
      subject_id: null,
      subject_name: null,
      message: null,
      error_code: null,
      error_fingerprint: null,
      linked_run_id: null,
    },
    trace: { trace_id: 't', enabled: true, status: 'pinned', bytes_written: 1, event_count: 1, reasons: [] },
    runtime_snapshot,
    error_chain: [],
    tracing_window: [],
    error_fingerprint: null,
    linked_run_id: null,
  }
  const valid = [
    { checkpoint: 'runtime_snapshot', runtime_snapshot },
    { checkpoint: 'ingress_parse', protocol: 'http' },
    { checkpoint: 'attribution', matched_rule: 'r' },
    { checkpoint: 'hook_and_redaction', hooks: [] },
    { checkpoint: 'routing_selection', route_id: 'a' },
    { checkpoint: 'protocol_and_projection', stage: 'parse' },
    { checkpoint: 'timing_and_headers', troubleshooting_headers: [['a', 'b']] },
    { checkpoint: 'linked_platform_op', op_id: 'op', domain: 'd', reason: 'r' },
    { checkpoint: 'platform_step', step: 'start', outcome: 'ok', details: { x: '1' } },
    {
      checkpoint: 'prefix_diagnostics',
      controls_hash_prefix: '0123456789abcdef',
      total_items: 4,
      total_units: 6,
      matched_prefix_units: 4,
      divergence_item_index: 2,
      affinity_source: 'prefix_cache',
      trajectory_epoch: 1,
      provider_switched: true,
      protected_reasoning_stripped_count: 1,
      configuration_updates_removed_count: 0,
      mid_conv_system_downgraded_count: 1,
      inline_boundary_preserved: true,
      continuation_trimmed_items: 0,
    },
    {
      checkpoint: 'prefix_diagnostics',
      controls_hash_prefix: 'fedcba9876543210',
      total_items: 1,
      total_units: 1,
      trajectory_epoch: 0,
      provider_switched: false,
      protected_reasoning_stripped_count: 0,
      configuration_updates_removed_count: 0,
      inline_boundary_preserved: false,
      continuation_trimmed_items: 0,
    },
  ]
  const read = (checkpoints: unknown[]) => observationData({ data: { ...detail, checkpoints } }, 'platformError', 'op')
  expect(read(valid)).toEqual({ ...detail, checkpoints: valid })
  expect(read([contractFixture.full, contractFixture.minimal])).toEqual({
    ...detail,
    checkpoints: [contractFixture.full, contractFixture.minimal],
  })
  for (const item of [
    ...valid.map((x) => ({ ...x, extra: 'private' })),
    { checkpoint: 'constructor' },
    { checkpoint: 'platform_step' },
    { ...valid[0], runtime_snapshot: { ...runtime_snapshot, raw: 'private' } },
    { ...valid[2], rejected_candidates: [{}] },
    { ...valid[3], hooks: [{ duration_ms: -1 }] },
    { ...valid[4], candidates: [{ eligible: 1 }] },
    { ...valid[5], stream_event_reconciliation: {} },
    { ...valid[6], troubleshooting_headers: [['a']] },
    { ...valid[8], details: { x: 1 } },
    { ...valid[9], matched_prefix_units: -1 },
    { ...valid[10], provider_switched: 'false' },
  ])
    expect(() => read([item])).toThrow()
})

test('mixed and truncated snapshots never become the next baseline', () => {
  const data = {
    snapshot_sequence: 1,
    anchor_at: 1,
    window_index: 0,
    window_start: 0,
    window_end: 1,
    roots: [],
    next_cursor: null,
    root_total: 0,
  }
  expect(observationData({ data }, 'forest')).toBe(data)
  for (const response of [
    { data, error: 'private' },
    { data: {} },
    { data: { ...data, window_end: undefined } },
    { data: { ...data, roots: [{}] } },
    { data: { ...data, error: {} } },
  ])
    expect(() => observationData(response, 'forest')).toThrow()
  for (const error of [new Error('private'), { code: 'unrecognized', message: 'private' }])
    expect(localizeBackendErrorMessage(error, 'en-US')).not.toContain('private')
})

test('interaction summary validates optional tool_call_count and thinking_count', () => {
  const baseSummary = {
    id: 'interaction-1',
    root_id: 'root-1',
    parent_interaction_id: null,
    generation_root_id: null,
    first_route_id: 'route-1',
    first_model_display_name: 'GPT-4o',
    started_at: 1000,
    last_event_sequence: 5,
    last_active_at: 2000,
    matched: true,
    failed_request: false,
    client_output_delivered: true,
    observation_gap: false,
    debug_status: 'none',
    status: 'completed',
    usage: {
      input_tokens: 10,
      output_tokens: 20,
      cache_read_tokens: 0,
      cache_write_tokens: 0,
      reasoning_tokens: 0,
      total_tokens: 30,
    },
    input: { raw_len: 0, refs: [] },
    output: { raw_len: 0, refs: [] },
    context_events: [],
  }
  const wrap = (summary: Record<string, unknown>) => ({
    snapshot_sequence: 1,
    anchor_at: 1,
    window_index: 0,
    window_start: 0,
    window_end: 1,
    roots: [{ id: 'root-1', last_active_at: 2000, interactions: [summary] }],
    next_cursor: null,
    root_total: 1,
  })

  expect(observationData({ data: wrap(baseSummary) }, 'forest')).toBeDefined()
  expect(
    observationData({ data: wrap({ ...baseSummary, tool_call_count: 0, thinking_count: 0 }) }, 'forest'),
  ).toBeDefined()
  expect(
    observationData({ data: wrap({ ...baseSummary, tool_call_count: 3, thinking_count: 2 }) }, 'forest'),
  ).toBeDefined()

  for (const invalid of [
    { ...baseSummary, tool_call_count: -1 },
    { ...baseSummary, thinking_count: -2 },
    { ...baseSummary, tool_call_count: 1.5 },
    { ...baseSummary, thinking_count: '2' },
    { ...baseSummary, tool_call_count: null },
  ]) {
    expect(() => observationData({ data: wrap(invalid) }, 'forest')).toThrow()
  }
})

test('observationEmptyOutputLabel formats delivered tool call and thinking counts in en-US and zh-CN', async () => {
  try {
    await setLocale('en-US', { reload: false })
    expect(observationEmptyOutputLabel({ client_output_delivered: false, tool_call_count: 3, thinking_count: 2 })).toBe(
      'No output sent to the client yet.',
    )
    expect(observationEmptyOutputLabel({ client_output_delivered: true })).toBe(
      'Output delivered; there is no text to show.',
    )
    expect(observationEmptyOutputLabel({ client_output_delivered: true, tool_call_count: 0, thinking_count: 0 })).toBe(
      'Output delivered; there is no text to show.',
    )
    expect(observationEmptyOutputLabel({ client_output_delivered: true, tool_call_count: 1 })).toBe(
      'Output delivered (1 tool call)',
    )
    expect(observationEmptyOutputLabel({ client_output_delivered: true, tool_call_count: 3 })).toBe(
      'Output delivered (3 tool calls)',
    )
    expect(observationEmptyOutputLabel({ client_output_delivered: true, thinking_count: 1 })).toBe(
      'Output delivered (1 thinking block)',
    )
    expect(observationEmptyOutputLabel({ client_output_delivered: true, thinking_count: 2 })).toBe(
      'Output delivered (2 thinking blocks)',
    )
    expect(observationEmptyOutputLabel({ client_output_delivered: true, tool_call_count: 1, thinking_count: 1 })).toBe(
      'Output delivered (1 tool call, 1 thinking)',
    )
    expect(observationEmptyOutputLabel({ client_output_delivered: true, tool_call_count: 2, thinking_count: 3 })).toBe(
      'Output delivered (2 tool calls, 3 thinking)',
    )

    await setLocale('zh-CN', { reload: false })
    expect(observationEmptyOutputLabel({ client_output_delivered: false, tool_call_count: 2 })).toBe(
      '尚无发送给客户端的输出。',
    )
    expect(observationEmptyOutputLabel({ client_output_delivered: true })).toBe('已交付输出，没有可显示的文本。')
    expect(observationEmptyOutputLabel({ client_output_delivered: true, tool_call_count: 2 })).toBe(
      '已交付输出（2 次工具调用）',
    )
    expect(observationEmptyOutputLabel({ client_output_delivered: true, thinking_count: 1 })).toBe(
      '已交付输出（1 段思考）',
    )
    expect(observationEmptyOutputLabel({ client_output_delivered: true, tool_call_count: 2, thinking_count: 1 })).toBe(
      '已交付输出（2 次工具调用，1 段思考）',
    )
  } finally {
    await setLocale('en-US', { reload: false })
  }
})

test('interaction detail snapshot accepts backend-projected RunDetail.prefix_diagnostics and rejects malformed items', () => {
  const usage = {
    input_tokens: 10,
    output_tokens: 20,
    cache_read_tokens: 5,
    cache_write_tokens: 0,
    reasoning_tokens: 0,
    image_count: null,
    input_characters: null,
    audio_duration_ms: null,
    coverage: 'exact',
  }
  const baseRun = {
    id: 'run-1',
    parent_run_id: null,
    generation_node_id: 'gen-1',
    generation_parent_id: null,
    route_id: 'gpt-5',
    model_display_name: 'GPT-5',
    ingress_protocol: 'responses',
    status: 'completed',
    terminal_reason: null,
    user_interrupted: false,
    debug_enabled: true,
    client_output_committed: true,
    started_at: 1000,
    finished_at: 2000,
    delivery_completed_at: 2000,
    usage,
    events: [],
    trace: null,
  }
  const interactionSummary = {
    id: 'int-1',
    root_id: 'root-1',
    parent_interaction_id: null,
    generation_root_id: null,
    first_route_id: 'gpt-5',
    first_model_display_name: 'GPT-5',
    started_at: 1000,
    last_event_sequence: 5,
    last_active_at: 2000,
    matched: true,
    failed_request: false,
    client_output_delivered: true,
    observation_gap: false,
    debug_status: 'rolling',
    status: 'completed',
    usage,
    input: { raw_len: 5, refs: [] },
    output: { raw_len: 5, refs: [] },
    context_events: [],
  }
  const wrapDetail = (runOverrides: Record<string, unknown>) => ({
    older_events_cursor: null,
    interaction: interactionSummary,
    root: { id: 'root-1', last_active_at: 2000, interactions: [interactionSummary] },
    input_text: 'hello',
    output_text: 'world',
    runs: [{ ...baseRun, ...runOverrides }],
    live_blocks: [],
    snapshot_sequence: 1,
  })

  // 无 prefix_diagnostics（历史或无 trace）保持兼容。
  expect(observationData({ data: wrapDetail({}) }, 'interaction', 'int-1')).toBeDefined()
  const unmeasured = {
    ...contractFixture.minimal,
    matched_prefix_units: null,
    divergence_item_index: null,
    affinity_source: null,
    mid_conv_system_downgraded_count: null,
  }
  expect(
    observationData({ data: wrapDetail({ prefix_diagnostics: [unmeasured] }) }, 'interaction', 'int-1'),
  ).toBeDefined()
  // 真实后端序列化契约 fixture 必须通过 closed-schema 校验（详情与增量分页均通过）。
  expect(
    observationData(
      { data: wrapDetail({ prefix_diagnostics: [contractFixture.full, contractFixture.minimal] }) },
      'interaction',
      'int-1',
    ),
  ).toBeDefined()
  expect(
    observationData(
      {
        data: {
          runs: [{ ...baseRun, prefix_diagnostics: [contractFixture.full] }],
          snapshot_sequence: 2,
          next_cursor: null,
        },
      },
      'events',
    ),
  ).toBeDefined()
  // 缺少 total_items 或夹带未知字段必须被拒绝。
  const missingTotalItems = Object.fromEntries(
    Object.entries(contractFixture.minimal).filter(([key]) => key !== 'total_items'),
  )
  expect(() =>
    observationData({ data: wrapDetail({ prefix_diagnostics: [missingTotalItems] }) }, 'interaction', 'int-1'),
  ).toThrow()
  expect(() =>
    observationData(
      { data: wrapDetail({ prefix_diagnostics: [{ ...contractFixture.minimal, leaked: 'secret' }] }) },
      'interaction',
      'int-1',
    ),
  ).toThrow()
})
