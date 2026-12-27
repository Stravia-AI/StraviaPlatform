import { describe, expect, test } from 'bun:test'

import {
  dataTableCellText,
  dataTableColumnWidthDeclarations,
  isFilterValueActive,
  matchesDataTableFilter,
} from '../src/lib/components/ui/data-table/data-table'

import { parseDataTableState } from '../src/lib/components/ui/data-table/state-persistence'

describe('data table state recovery', () => {
  test('active and matching constraints agree for empty ranges and zero', () => {
    const group = { operator: 'or', constraints: [{ value: [null, ''], matchMode: 'between' }] }
    expect(isFilterValueActive(group)).toBe(false)
    expect(matchesDataTableFilter(2, group)).toBe(true)
    const active = { ...group, constraints: [...group.constraints, { value: 0, matchMode: 'equals' }] }
    expect(isFilterValueActive(active)).toBe(true)
    expect(matchesDataTableFilter(2, active)).toBe(false)
    expect(matchesDataTableFilter(0, active)).toBe(true)
  })

  test('drops broken entries and malformed groups without losing custom values', () => {
    const valid = [
      { id: 'spec', value: { context: 4096, inputModalities: ['text'] } },
      { id: 'range', value: [0, null] },
      { id: 'status', value: { operator: 'or', constraints: [{ matchMode: 'equals', value: false }] } },
    ]
    const state = {
      columnFilters: [
        null,
        {},
        { id: 1, value: 'x' },
        { id: 'x' },
        { id: 'x', value: { constraints: null } },
        { id: 'x', value: { operator: 'and', constraints: [null] } },
        { id: 'x', value: { operator: 'or', constraints: [{ matchMode: 'unknown', value: 1 }] } },
        { id: 'x', value: { operator: 'bad', constraints: [{ matchMode: 'equals', value: 1 }] } },
        ...valid,
      ],
      sorting: [null, { id: 'x', desc: 'true' }, { id: 'status', desc: false }],
      columnPinning: { start: ['spec', 3], end: null },
      rowSelection: { a: true, b: false, c: 'true' },
      rowPinning: { top: 'broken', bottom: [null, 'a'] },
      pagination: { pageIndex: -1, pageSize: 0 },
    }
    const restored = parseDataTableState(JSON.stringify({ version: 1, state }), 'test')
    expect(restored.columnFilters).toEqual(valid)
    expect(restored.sorting).toEqual([{ id: 'status', desc: false }])
    expect(restored.rowPinning?.bottom).toEqual(['a'])
    expect(restored.rowPinning?.top).toEqual([])
    expect(restored.columnPinning).toEqual({ start: ['spec'], end: [] })
    expect(restored.rowSelection).toEqual({ a: true })
    expect(restored.pagination).toBeUndefined()
  })
})

describe('data table column width semantics', () => {
  test('fill columns absorb leftover width and keep their size as a floor', () => {
    expect(dataTableColumnWidthDeclarations({ width: 'fill', size: 280, explicit: false, resizable: false })).toEqual([
      'min-width:280px',
    ])
  })

  test('compact columns shrink to content and keep their size as a floor', () => {
    expect(dataTableColumnWidthDeclarations({ width: 'compact', size: 90, explicit: false, resizable: false })).toEqual(
      ['width:1%', 'min-width:90px'],
    )
  })

  test('semantic widths also apply when the table is resizable', () => {
    expect(dataTableColumnWidthDeclarations({ width: 'fill', size: 280, explicit: false, resizable: true })).toEqual([
      'min-width:280px',
    ])
    expect(dataTableColumnWidthDeclarations({ width: 'compact', size: 64, explicit: false, resizable: true })).toEqual([
      'width:1%',
      'min-width:64px',
    ])
  })

  test('pinned or user-resized columns keep the exact width regardless of the semantic', () => {
    expect(dataTableColumnWidthDeclarations({ width: 'compact', size: 200, explicit: true, resizable: true })).toEqual([
      'width:200px',
    ])
    expect(dataTableColumnWidthDeclarations({ width: 'fill', size: 400, explicit: true, resizable: false })).toEqual([
      'width:400px',
    ])
  })

  test('columns without a semantic keep the legacy sizing', () => {
    expect(dataTableColumnWidthDeclarations({ size: 150, explicit: false, resizable: false })).toEqual([])
    expect(dataTableColumnWidthDeclarations({ size: 150, explicit: false, resizable: true })).toEqual(['width:150px'])
  })
})

describe('data table cell text', () => {
  test('renders empty, primitive and structured values for filtering and export', () => {
    expect(dataTableCellText(null)).toBe('')
    expect(dataTableCellText(undefined)).toBe('')
    expect(dataTableCellText('name')).toBe('name')
    expect(dataTableCellText(12)).toBe('12')
    expect(dataTableCellText(false)).toBe('false')
    expect(dataTableCellText({ a: 1 })).toBe('{"a":1}')
  })
})
