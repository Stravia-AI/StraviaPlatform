import { expect, test } from 'bun:test'
import {
  projectSpines,
  turnGraph,
  turnPath,
  capsuleSummary,
  shortcutTarget,
  updateVisiblePins,
} from '../src/lib/interaction-spine-collapse'
import { zoomTier, contextViewport, compensateViewport } from '../src/lib/interaction-node-geometry'
import { layoutForest } from '../src/lib/interaction-layout'
import type { InteractionSummary } from '../src/lib/types/observation'

function chain(length: number): InteractionSummary[] {
  return Array.from({ length }, (_, i) => ({
    id: `a${i}`,
    root_id: 'a0',
    parent_interaction_id: i ? `a${i - 1}` : null,
    generation_root_id: 'a0',
    started_at: i,
    last_active_at: i + 3,
    first_model_display_name: null,
    first_route_id: 'Code',
    status: 'completed',
    failed_request: false,
    client_output_delivered: true,
    observation_gap: false,
    matched: false,
    context_events: [],
    input: { refs: [], raw_len: 0 },
    output: { refs: [], raw_len: 0 },
    debug_status: 'none',
    last_event_sequence: 1,
    usage: {
      input_tokens: 100,
      output_tokens: 50,
      cache_read_tokens: 10,
      cache_write_tokens: 15,
      reasoning_tokens: 20,
    },
    tool_call_count: 1,
  }))
}
const options = { revealed: new Set<string>(), filtering: false, pins: new Set<string>(), expandAll: false }
test('reverse navigation falls back to the path end for an expired or off-branch highlight', () => {
  const graph = turnGraph(chain(4))
  const path = turnPath(graph.deepest)
  for (const key of ['e', 'f']) expect(shortcutTarget(path, 'expired', key, true)).toBeUndefined()
  expect(shortcutTarget(path, 'elsewhere', '[', false)).toBe('a2')
  expect(shortcutTarget(path, 'a0', '[', false)).toBeUndefined()
  path[3].item.failed_request = true
  expect(shortcutTarget(path, 'elsewhere', 'e', true)).toBe('a3')
  expect(shortcutTarget(path, 'a0', 'e', true)).toBe('a3')
})
test('pin retention uses the full loaded graph, not the folded or rendered subset', () => {
  const graph = turnGraph(chain(7))
  const pins = new Set(['expired', 'a2'])
  const { hidden } = projectSpines(graph, options)
  updateVisiblePins(pins, graph.turns, hidden)
  expect([...pins].sort()).toEqual(['a0', 'a2', 'a6'])
  const next = turnGraph(chain(10))
  const projected = projectSpines(next, { ...options, pins })
  expect(projected.hidden.has('a6')).toBe(false)
  expect(projected.hidden.has('a2')).toBe(false)
})
test('only folds three or more ordinary turns and preserves both ends and token accounting', () => {
  expect(projectSpines(turnGraph(chain(4)), options).hidden.size).toBe(0)
  const graph = turnGraph(chain(5).reverse())
  const p = projectSpines(graph, options)
  const capsule = p.hidden.get('a1')!
  expect(capsule.members.map((t) => t.number)).toEqual([2, 3, 4])
  expect(capsuleSummary(capsule.members)).toEqual({ start: 1, end: 6, tokens: 480, models: 'Code ×3', tools: 3 })
  expect(p.links.map((l) => [l.source, l.target])).toEqual([
    [capsule.id, 'a4'],
    ['a0', capsule.id],
  ])
})
test('status, selection, reveal, filter, branch and the latest causal window split runs', () => {
  const items = chain(40)
  items[4].failed_request = true
  items[8].status = 'waiting_client'
  items[12].status = 'running'
  items[16].observation_gap = true
  items[20].matched = true
  items.push({ ...items[32], id: 'fork', started_at: 31.5 })
  const g = turnGraph(items)
  const p = projectSpines(g, {
    ...options,
    filtering: true,
    selectedId: 'a24',
    revealed: new Set(['a28']),
    latestId: 'a39',
  })
  for (const n of [0, 4, 8, 12, 16, 20, 24, 28, 31, 37, 38, 39]) expect(p.hidden.has(`a${n}`)).toBe(false)
  expect(p.hidden.has('a2')).toBe(true)
  expect(projectSpines(g, options).hidden.has('a20')).toBe(true)
  expect(turnPath(g.active).at(-1)?.item.id).toBe('a12')
  expect(turnPath(g.deepest).length).toBe(40)
  expect(turnPath(g.turns.get('fork')).at(-2)?.item.id).toBe('a31')
})
test('native and inferred visual links survive across roots and protect their endpoints', () => {
  const items = chain(16)
  items[5].parent_link_kind = 'inferred'
  for (const item of items.slice(10)) item.root_id = 'b'
  items[10].parent_interaction_id = null
  items[10].context_events = [
    {
      sequence: 1,
      occurred_at: 10,
      interaction_id: 'a10',
      run_id: null,
      rejection_id: null,
      kind: 'native_compaction_associated',
      payload: { source_interaction_id: 'a9' },
    },
  ]
  const p = projectSpines(turnGraph(items), options)
  expect(p.links.filter((l) => l.kind !== 'confirmed')).toMatchObject([
    { source: 'a4', target: 'a5', kind: 'inferred' },
    { source: 'a9', target: 'a10', kind: 'native' },
  ])
  expect(p.capsules.size).toBe(3)
})
test('append pins previously visible turns until explicit collapse', () => {
  const pins = new Set(chain(7).map((i) => i.id))
  const g = turnGraph(chain(12))
  const p = projectSpines(g, { ...options, pins })
  expect([...p.hidden.keys()]).toEqual(['a7', 'a8', 'a9', 'a10'])
  expect(projectSpines(g, options).hidden.size).toBe(10)
  expect(projectSpines(g, { ...options, expandAll: true }).hidden.size).toBe(0)
})
test('mixed heights keep the capsule and first expanded turn at the same screen center', () => {
  const rows = layoutForest(
    {
      requestId: 1,
      roots: [{ id: 'a', startedAt: 1, interactions: [{ id: 'a' }, { id: 'b', height: 76 }, { id: 'c' }] }],
      edges: [
        { source: 'a', target: 'b' },
        { source: 'b', target: 'c' },
      ],
    },
    new Map(),
  )
  expect(rows.map((p) => p.y)).toEqual([0, 332, 484])
  const camera = compensateViewport(
    new Map(rows.map((p) => [p.id, p])),
    new Map([
      ['a', rows[0]],
      ['x', { ...rows[1], id: 'x', height: 256 }],
    ]),
    { x: 0, y: 0, zoom: 1 },
    288,
    256,
    { from: 'b', to: 'x' },
  )
  expect(camera.y).toBe(-90)
})
test('readable three-turn context prefers the target on narrow screens', () => {
  const previous = [
    { x: 0, y: 0 },
    { x: 0, y: 332 },
  ]
  const target = { x: 492, y: 664 }
  const camera = contextViewport(target, previous, 1440, 900, 60)
  expect(camera.zoom).toBeCloseTo(780 / 920)
  expect(camera.y).toBeCloseTo(60)
  const mobile = contextViewport(target, previous, 360, 600, 48)
  expect(mobile.zoom).toBe(0.72)
  expect(mobile.x + 636 * mobile.zoom).toBeCloseTo(180)
  expect(mobile.y + 920 * mobile.zoom).toBeCloseTo(552)
})
test('zoom tiers use a 0.03 hysteresis band', () => {
  expect([0.18, 0.35, 0.6].map((z) => zoomTier(z))).toEqual(['overview', 'summary', 'detail'])
  expect(zoomTier(0.36, 'overview')).toBe('overview')
  expect(zoomTier(0.34, 'summary')).toBe('summary')
  expect(zoomTier(0.59, 'detail')).toBe('detail')
  expect(zoomTier(0.61, 'summary')).toBe('summary')
})
