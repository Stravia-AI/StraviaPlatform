import { test, expect } from 'bun:test'
import { projectCapabilitiesFixture } from '../e2e/prepare-app'
import { accessSnapshot, searchSnapshot, routeSnapshot, projectWebSnapshot } from '../src/lib/web-snapshot.js'

test('incomplete web GETs cannot establish a baseline', () => {
  for (const value of [
    undefined,
    null,
    {},
    { revision: 0, enabled: false, updated_at: '' },
    { revision: 1, enabled: true, updated_at: '', backend: { kind: 'external', route_id: null } },
  ])
    expect(() => searchSnapshot(value as never)).toThrow()
  expect(() =>
    accessSnapshot({ search_provider_ids: ['p', 'p'], fetch_provider_ids: [], fetch_proxy_mode: 'none' }),
  ).toThrow()
  expect(() => routeSnapshot([{} as never])).toThrow()
  expect(() => projectWebSnapshot({ project_id: 'x' } as never, 'x')).toThrow()
  expect(searchSnapshot({ enabled: false, revision: 0, updated_at: '', backend: null }).revision).toBe(0)
})

test('web routes keep distinct fragments but reject a duplicate resource ID', () => {
  const first = { id: '1', display_name: 'Bearer', model_id: 'org/search#v1', available: true }
  const second = { ...first, model_id: 'org/search#v2' }
  expect(() => routeSnapshot([first, second])).toThrow()
  expect(routeSnapshot([first, { ...second, id: '2' }]).map((route) => route.model_id)).toEqual([
    'org/search#v1',
    'org/search#v2',
  ])
})
test('fetch must follow search unless explicitly overridden, and audio model lists must be arrays', () => {
  const value = projectCapabilitiesFixture('team')
  const read = () => projectWebSnapshot(value as never, 'team')
  value.web_fetch.effective.enabled = true
  expect(read).toThrow()
  const override = { mode: 'override', config: { enabled: false } }
  value.web_fetch = { ...value.web_fetch, mode: 'override', override }
  expect(read).toThrow()
  override.config.enabled = true
  expect(read().web_fetch.effective.enabled).toBe(true)
  for (const eligible_text_models of [null, {}, 'bad', [null]]) {
    Object.assign(value.media_understanding.audio.effective, { eligible_text_models })
    expect(read).toThrow()
  }
})

test('malformed audio cannot release project verification', () => {
  for (const patch of [
    { mode: undefined },
    { mode: 'unknown' },
    { eligible_stt_routes: undefined },
    { eligible_text_models: undefined },
    { thinking_level: 'unknown' },
    { max_audio_duration_sec: 0 },
    { max_audio_duration_sec: 4294967296 },
    { max_audio_duration_sec: -1 },
    { max_audio_duration_sec: 0.5 },
    { default_prompt: 1 },
  ]) {
    const value = projectCapabilitiesFixture('team')
    Object.assign(value.media_understanding.audio.effective, patch)
    expect(() => projectWebSnapshot(value as never, 'team')).toThrow()
  }
})
test('project web snapshots require the complete effective value and well typed overrides', () => {
  const valid = projectCapabilitiesFixture('team')
  expect(projectWebSnapshot(valid as never, 'team').web_search.effective.revision).toBe(1)
  const override = { mode: 'override', config: { enabled: false, backend: { kind: 'external', route_id: 42 } } }
  for (const patch of [
    { effective: { enabled: false } },
    { global_enabled: 'true' },
    { mode: 'override', override },
    { effective: { ...valid.web_search.effective, revision: -1 } },
  ]) {
    expect(() =>
      projectWebSnapshot({ ...valid, web_search: { ...valid.web_search, ...patch } } as never, 'team'),
    ).toThrow()
  }
})
