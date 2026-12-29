import { describe, expect, test } from 'bun:test'
import { Virtualizer } from '@tanstack/svelte-virtual'
import { measureVirtualRow, registerVirtualRow, virtualSegments } from '../src/lib/virtual-list'

const items = [
  { id: 'a1', group: 'a' },
  { id: 'a2', group: 'a' },
  { id: 'b1', group: 'b' },
  { id: 'solo' },
  { id: 'a3', group: 'a' },
]
const keyOf = (item: (typeof items)[number]) => item.id
const groupOf = (item: (typeof items)[number]) => item.group
const entries = (indexes: number[]) => indexes.map((index) => ({ index, start: index * 10, key: items[index].id }))

describe('virtualSegments', () => {
  test('puts every row in its own segment without a group', () => {
    const segments = virtualSegments(entries([0, 1, 2]), items, keyOf)
    expect(segments.map((segment) => [segment.key, segment.start, segment.rows.map((row) => row.key)])).toEqual([
      ['row:a1', 0, ['a1']],
      ['row:a2', 10, ['a2']],
      ['row:b1', 20, ['b1']],
    ])
  })

  test('merges adjacent rows of one group at the first row offset', () => {
    const segments = virtualSegments(entries([1, 2, 3]), items, keyOf, groupOf)
    expect(segments.map((segment) => [segment.key, segment.group, segment.start, segment.rows.length])).toEqual([
      ['group:a', 'a', 10, 1],
      ['group:b', 'b', 20, 1],
      ['row:solo', undefined, 30, 1],
    ])
    expect(virtualSegments(entries([0, 1]), items, keyOf, groupOf)[0].rows.map((row) => row.index)).toEqual([0, 1])
  })

  test('keeps suffixed names distinct from repeated segments', () => {
    const segments = virtualSegments(entries([0, 2, 4]), items, keyOf, (row) => (row.group === 'b' ? 'a#1' : row.group))
    expect(segments.map((segment) => segment.key)).toEqual(['group:a', 'group:a#1', '1:group:a'])
  })

  test('splits a group around a retained row that is not adjacent', () => {
    const segments = virtualSegments(entries([0, 1, 4]), items, keyOf, groupOf)
    expect(segments.map((segment) => [segment.key, segment.rows.map((row) => row.index)])).toEqual([
      ['group:a', [0, 1]],
      ['1:group:a', [4]],
    ])
  })

  test('drops entries whose row is gone or was replaced', () => {
    const stale = [
      { index: 0, start: 0, key: 'a1' },
      { index: 1, start: 10, key: 'moved' },
      { index: 9, start: 90, key: 'a1' },
    ]
    expect(virtualSegments(stale, items, keyOf, groupOf).map((segment) => segment.rows.map((row) => row.key))).toEqual([
      ['a1'],
    ])
  })
})

function fakeRowNode(index: number): HTMLElement {
  return {
    isConnected: true,
    dataset: { index: String(index) },
    getAttribute: (name: string) => (name === 'data-index' ? String(index) : null),
  } as unknown as HTMLElement
}

describe('registerVirtualRow', () => {
  test('keeps fold-spanning prepended rows eligible for first-measure scroll compensation after scrolling settles', () => {
    const estimate = 72
    const actual = 89.703125
    const paddingStart = 56
    const virtualizer = new Virtualizer<HTMLElement, HTMLElement>({
      count: 14,
      getScrollElement: () => null,
      getItemKey: (index) => `run-${27 + index}`,
      estimateSize: () => estimate,
      paddingStart,
      paddingEnd: 16,
      anchorTo: 'end',
      followOnAppend: true,
      observeElementRect: () => undefined,
      observeElementOffset: () => undefined,
      scrollToFn: () => undefined,
      measureElement: measureVirtualRow,
    })
    virtualizer.scrollElement = {
      scrollTop: 0,
      scrollHeight: 2405,
      clientHeight: 500,
      scrollTo: () => undefined,
    } as unknown as HTMLElement
    virtualizer.scrollRect = { width: 500, height: 500 }
    virtualizer.scrollOffset = 0
    virtualizer.isScrolling = false
    for (let i = 0; i < 14; i++) virtualizer.itemSizeCache.set(`run-${27 + i}`, actual)
    virtualizer.setOptions({ ...virtualizer.options, count: 27, getItemKey: (index) => `run-${14 + index}` })

    for (let index = 6; index <= 12; index++) registerVirtualRow(virtualizer, fakeRowNode(index))
    expect(virtualizer.options.useCachedMeasurements).toBe(false)
    expect(virtualizer.itemSizeCache.has('run-26')).toBe(false)

    // 模拟 ResizeObserver 在绘制前上报真实行高：跨视口顶边的 run-26 必须作为首测完成补偿。
    for (let index = 6; index <= 12; index++) virtualizer.resizeItem(index, actual)

    const anchor = virtualizer.getVirtualItems().find((item) => item.key === 'run-27')
    expect(anchor).toBeDefined()
    expect(anchor!.start - (virtualizer.scrollOffset ?? 0)).toBeCloseTo(paddingStart, 5)
    expect(virtualizer.itemSizeCache.get('run-26')).toBe(actual)
  })

  test('still records a real measurement matching the estimate so later growth spanning the fold does not drag scroll', () => {
    const virtualizer = new Virtualizer<HTMLElement, HTMLElement>({
      count: 10,
      getScrollElement: () => null,
      getItemKey: (index) => `msg-${index}`,
      estimateSize: () => 72,
      anchorTo: 'end',
      observeElementRect: () => undefined,
      observeElementOffset: () => undefined,
      scrollToFn: () => undefined,
      measureElement: measureVirtualRow,
    })
    virtualizer.scrollElement = {
      scrollTop: 50,
      scrollHeight: 1000,
      clientHeight: 400,
      scrollTo: () => undefined,
    } as unknown as HTMLElement
    virtualizer.scrollRect = { width: 400, height: 400 }
    virtualizer.scrollOffset = 50
    virtualizer.isScrolling = false
    virtualizer.getVirtualItems()

    registerVirtualRow(virtualizer, fakeRowNode(0))
    expect(virtualizer.itemSizeCache.has('msg-0')).toBe(false)

    // 首次真实测量恰好等于估算值时仍应入缓存；后续在视口下方流式增长不得牵动滚动条。
    virtualizer.resizeItem(0, 72)
    expect(virtualizer.itemSizeCache.get('msg-0')).toBe(72)
    virtualizer.resizeItem(0, 120)
    expect(virtualizer.scrollOffset).toBe(50)
  })
})
