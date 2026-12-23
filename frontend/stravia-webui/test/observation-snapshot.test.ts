import { expect, test } from 'bun:test'
import { observationData } from '#lib/observation-snapshot.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'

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
