import { isPlainObject, parseEnum } from '#lib/view-state-storage.js'
import { filterMatchModes, type DataTableState } from './data-table.js'

const DATA_TABLE_STATE_VERSION = 1

function validFilter(entry: unknown): entry is DataTableState['columnFilters'][number] {
  if (!isPlainObject(entry) || typeof entry.id !== 'string' || !('value' in entry)) return false
  const { value } = entry
  // Custom filters own their payload; only the built-in group reserves `constraints`.
  if (!isPlainObject(value) || !('constraints' in value)) return true
  return (
    (value.operator === 'and' || value.operator === 'or') &&
    Array.isArray(value.constraints) &&
    value.constraints.length > 0 &&
    value.constraints.every(
      (item: unknown) =>
        isPlainObject(item) && 'value' in item && parseEnum(item.matchMode, filterMatchModes) !== undefined,
    )
  )
}

function ids(value: unknown): string[] | undefined {
  return Array.isArray(value) ? value.filter((id): id is string => typeof id === 'string') : undefined
}

function record<T>(value: unknown, valid: (item: unknown) => item is T): Record<string, T> | undefined {
  if (!isPlainObject(value)) return undefined
  return Object.fromEntries(Object.entries(value).filter((entry): entry is [string, T] => valid(entry[1])))
}

const isBoolean = (item: unknown): item is boolean => typeof item === 'boolean'

export function parseDataTableState(raw: string, stateKey: string): Partial<DataTableState> {
  const saved: unknown = JSON.parse(raw)
  if (!isPlainObject(saved) || saved.version !== DATA_TABLE_STATE_VERSION || !isPlainObject(saved.state)) {
    throw new Error(`Unsupported DataTable state stored under "${stateKey}".`)
  }
  const state = saved.state
  const { pagination, columnPinning, rowPinning, columnSizing } = state
  const result: Partial<DataTableState> = {
    grouping: ids(state.grouping),
    columnOrder: ids(state.columnOrder),
    rowSelection: record(state.rowSelection, (item): item is true => item === true),
    expanded: state.expanded === true ? true : record(state.expanded, isBoolean),
    columnVisibility: record(state.columnVisibility, isBoolean),
    columnSizing: record(
      columnSizing,
      (item): item is number => typeof item === 'number' && Number.isFinite(item) && item >= 0,
    ),
  }
  if (Array.isArray(state.sorting)) {
    result.sorting = state.sorting.filter(
      (entry: unknown): entry is DataTableState['sorting'][number] =>
        isPlainObject(entry) && typeof entry.id === 'string' && typeof entry.desc === 'boolean',
    )
  }
  if (Array.isArray(state.columnFilters)) result.columnFilters = state.columnFilters.filter(validFilter)
  if (typeof state.globalFilter === 'string') result.globalFilter = state.globalFilter
  if (isPlainObject(pagination)) {
    const { pageIndex, pageSize } = pagination
    if (
      typeof pageIndex === 'number' &&
      Number.isSafeInteger(pageIndex) &&
      pageIndex >= 0 &&
      typeof pageSize === 'number' &&
      Number.isSafeInteger(pageSize) &&
      pageSize > 0
    ) {
      result.pagination = { pageIndex, pageSize }
    }
  }
  if (isPlainObject(columnPinning)) {
    result.columnPinning = { start: ids(columnPinning.start) ?? [], end: ids(columnPinning.end) ?? [] }
  }
  if (isPlainObject(rowPinning)) {
    result.rowPinning = { top: ids(rowPinning.top) ?? [], bottom: ids(rowPinning.bottom) ?? [] }
  }
  return result
}

export function serializeDataTableState(state: DataTableState): string {
  return JSON.stringify({ version: DATA_TABLE_STATE_VERSION, state })
}
