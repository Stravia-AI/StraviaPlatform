import { describe, expect, test } from 'bun:test'

import { canonicalLayout, compensateViewport } from '../src/lib/interaction-node-geometry'
import { layoutForest, type CachedLayout, type LayoutRequest } from '../src/lib/interaction-layout'

function request(roots: LayoutRequest['roots'], edges: LayoutRequest['edges'] = []): LayoutRequest {
  return { requestId: 1, roots, edges }
}

function xOf(positions: { id: string; x: number }[], id: string): number {
  const position = positions.find((item) => item.id === id)
  if (!position) throw new Error(`missing ${id}`)
  return position.x
}

describe('interaction layout columns', () => {
  test('normalizes topology and keeps the nearest surviving card at its screen position', () => {
    const roots = [...'abcd'].map((id) => ({ id, startedAt: 10, interactions: [{ id }] }))
    const edges = [
      { source: 'a', target: 'b' },
      { source: 'a', target: 'c' },
    ]
    expect(canonicalLayout(roots, edges)).toEqual(canonicalLayout(roots.toReversed(), edges.toReversed()))
    const before = new Map([
      ['a', { x: 0, y: 0 }],
      ['b', { x: 344, y: 320 }],
    ])
    const after = new Map([
      ['a', { x: 0, y: 0 }],
      ['b', { x: 0, y: 0 }],
    ])
    expect(compensateViewport(before, after, { x: 0, y: 0, zoom: 0.5 }, 480, 440)).toEqual({
      x: 172,
      y: 160,
      zoom: 0.5,
    })
  })

  test('an oversized tree occupies its own row and clears the next row', () => {
    const children = [...'abcdef'].map((id) => ({ id }))
    const positions = layoutForest(
      request(
        [
          { id: 'tree', startedAt: 1, interactions: [{ id: 'parent' }, ...children] },
          { id: 'next', startedAt: 2, interactions: [{ id: 'next' }] },
        ],
        children.map(({ id }) => ({ source: 'parent', target: id })),
      ),
      new Map(),
    )
    expect(positions.at(-1)).toMatchObject({ id: 'next', x: 0, y: 652 })
    expect(new Set(positions.slice(1, -1).map((p) => p.x)).size).toBe(6)
  })

  test('reclaims a narrowed group width before positioning the next root', () => {
    const roots: LayoutRequest['roots'] = [
      { id: 'tree', startedAt: 50, interactions: Array.from({ length: 8 }, (_, index) => ({ id: `turn-${index}` })) },
      { id: 'next', startedAt: 100, interactions: [{ id: 'next' }] },
    ]
    const cache = new Map<string, CachedLayout>()
    layoutForest(request(roots), cache)
    const connected = request(
      roots,
      Array.from({ length: 7 }, (_, index) => ({ source: `turn-${index}`, target: `turn-${index + 1}` })),
    )
    const retained = layoutForest(connected, cache)
    const fresh = layoutForest(connected, new Map())
    expect(xOf(retained, 'next')).toBe(xOf(fresh, 'next'))
  })

  test('wraps tied roots in four columns, retaining slots until a row empties', () => {
    const roots = [...'abcdefghi'].map((id) => ({ id, startedAt: 10, interactions: [{ id }] }))
    const cache = new Map<string, CachedLayout>()
    const initial = layoutForest(request(roots.toReversed()), cache)
    expect(initial.map(({ id, x, y }) => [id, x, y]).slice(0, 5)).toEqual([
      ['a', 0, 0],
      ['b', 344, 0],
      ['c', 688, 0],
      ['d', 1032, 0],
      ['e', 0, 320],
    ])
    expect(layoutForest(request(roots.slice(1)), cache)).toEqual(initial.slice(1))
    expect(layoutForest(request(roots.slice(4)), cache)[0]).toMatchObject({ id: 'e', x: 0, y: 0 })
  })

  test('places the oldest root request in the leftmost column', () => {
    const positions = layoutForest(
      request([
        { id: 'old', startedAt: 100, interactions: [{ id: 'old' }] },
        { id: 'new', startedAt: 300, interactions: [{ id: 'new' }] },
        { id: 'mid', startedAt: 200, interactions: [{ id: 'mid' }] },
      ]),
      new Map(),
    )
    expect(xOf(positions, 'new')).toBeGreaterThan(xOf(positions, 'mid'))
    expect(xOf(positions, 'mid')).toBeGreaterThan(xOf(positions, 'old'))
  })

  test('keeps a newer isolated root right of an older linked group', () => {
    const positions = layoutForest(
      request(
        [
          { id: 'old-a', startedAt: 100, interactions: [{ id: 'old-a' }] },
          { id: 'old-b', startedAt: 150, interactions: [{ id: 'old-b' }] },
          { id: 'new', startedAt: 300, interactions: [{ id: 'new' }] },
        ],
        [{ source: 'old-a', target: 'old-b' }],
      ),
      new Map(),
    )
    expect(xOf(positions, 'new')).toBeGreaterThan(xOf(positions, 'old-a'))
    expect(xOf(positions, 'new')).toBeGreaterThan(xOf(positions, 'old-b'))
  })

  test('places a linked group by its earliest root request', () => {
    const positions = layoutForest(
      request(
        [
          { id: 'new', startedAt: 300, interactions: [{ id: 'new' }] },
          { id: 'old', startedAt: 100, interactions: [{ id: 'old' }] },
          { id: 'mid', startedAt: 200, interactions: [{ id: 'mid' }] },
        ],
        [{ source: 'new', target: 'old' }],
      ),
      new Map(),
    )
    expect(xOf(positions, 'new')).toBeLessThan(xOf(positions, 'mid'))
    expect(xOf(positions, 'old')).toBeLessThan(xOf(positions, 'mid'))
  })
})
