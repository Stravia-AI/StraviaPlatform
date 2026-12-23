import { expect, test } from 'bun:test'
import { observationData } from '#lib/observation-snapshot.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'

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
  ]
  const read = (checkpoints: unknown[]) => observationData({ data: { ...detail, checkpoints } }, 'platformError', 'op')
  expect(read(valid)).toEqual({ ...detail, checkpoints: valid })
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
