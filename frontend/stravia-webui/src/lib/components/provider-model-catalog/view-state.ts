import type { ColumnFiltersState, SortingState } from '@tanstack/svelte-table'
import type { DataTableFilterGroup } from '../ui/data-table/data-table.js'
import { specificationFilterCount, type SpecificationFilter } from '#lib/model-specification-filter.js'
import {
  isPlainObject,
  parseColumnFiltersState,
  parseEnum,
  parseFiniteNumber,
  parseSortingState,
  parseString,
} from '#lib/view-state-storage.js'

const CATALOG_FILTER_COLUMN_IDS = ['availability', 'source_kind', 'usage', 'specification'] as const
const CATALOG_SORTING_COLUMN_IDS = [
  'model',
  'specification',
  'output',
  'modalities',
  'efforts',
  'availability',
  'rpm',
  'source_kind',
  'usage',
] as const
const CATALOG_FILTER_OPTIONS = {
  availability: ['available', 'unavailable'],
  source_kind: ['discovered', 'manual'],
  usage: ['referenced', 'unreferenced'],
} as const
const FILTER_OPERATORS = ['and', 'or'] as const

export interface ProviderModelCatalogViewState {
  providerId: string
  search: string
  columnFilters: ColumnFiltersState
  sorting: SortingState
}

function defaultCatalogColumnFilters(): ColumnFiltersState {
  return [
    {
      id: 'availability',
      value: {
        operator: 'and',
        constraints: [{ value: 'available', matchMode: 'equals' }],
      } satisfies DataTableFilterGroup,
    },
  ]
}

function parseStringList(value: unknown): string[] | undefined {
  if (!Array.isArray(value)) return undefined
  const list: string[] = []
  for (const item of value) {
    if (typeof item !== 'string') return undefined
    list.push(item)
  }
  return list
}

function parseSpecificationFilter(value: unknown): SpecificationFilter | undefined {
  if (!isPlainObject(value)) return undefined
  const context = value.context == null ? undefined : parseFiniteNumber(value.context)
  if (value.context != null && context === undefined) return undefined
  const inputModalities = parseStringList(value.inputModalities)
  const outputModalities = parseStringList(value.outputModalities)
  const reasoningEfforts = parseStringList(value.reasoningEfforts)
  if (!inputModalities || !outputModalities || !reasoningEfforts) return undefined
  const filter: SpecificationFilter = {
    ...(context !== undefined ? { context } : {}),
    inputModalities,
    outputModalities,
    reasoningEfforts,
  }
  return specificationFilterCount(filter) > 0 ? filter : undefined
}

function parseSelectColumnFilterValue<T extends string>(
  value: unknown,
  allowed: readonly T[],
): DataTableFilterGroup | undefined {
  const direct = parseEnum(value, allowed)
  if (direct) {
    return { operator: 'and', constraints: [{ value: direct, matchMode: 'equals' }] }
  }
  if (!isPlainObject(value) || !Array.isArray(value.constraints)) return undefined
  const operator = parseEnum(value.operator, FILTER_OPERATORS) ?? 'and'
  const constraints: DataTableFilterGroup['constraints'] = []
  for (const entry of value.constraints) {
    if (!isPlainObject(entry)) continue
    const option = parseEnum(entry.value, allowed)
    if (!option) continue
    constraints.push({ value: option, matchMode: 'equals' })
  }
  return constraints.length > 0 ? { operator, constraints } : undefined
}

function parseCatalogColumnFilters(value: unknown): ColumnFiltersState | undefined {
  const entries = parseColumnFiltersState(value, CATALOG_FILTER_COLUMN_IDS)
  if (!entries) return undefined
  const result: ColumnFiltersState = []
  for (const entry of entries) {
    if (entry.id === 'specification') {
      const spec = parseSpecificationFilter(entry.value)
      if (spec) result.push({ id: 'specification', value: spec })
    } else if (entry.id === 'availability' || entry.id === 'source_kind' || entry.id === 'usage') {
      const group = parseSelectColumnFilterValue(entry.value, CATALOG_FILTER_OPTIONS[entry.id])
      if (group) result.push({ id: entry.id, value: group })
    }
  }
  return result
}

export function restoreCatalogViewState(
  value: unknown,
  providerId: string,
  source: 'storage',
): ProviderModelCatalogViewState
export function restoreCatalogViewState(
  value: unknown,
  providerId: string,
  source: 'navigation',
): ProviderModelCatalogViewState | undefined
export function restoreCatalogViewState(
  value: unknown,
  providerId: string,
  source: 'storage' | 'navigation',
): ProviderModelCatalogViewState | undefined {
  const state = isPlainObject(value) ? value : {}
  const sameProvider = state.providerId === providerId
  // Stored sorting and filters are shared across providers; navigation belongs to one provider only.
  if (!sameProvider && source === 'navigation') return undefined
  return {
    providerId,
    search: sameProvider ? (parseString(state.search) ?? '') : '',
    columnFilters: parseCatalogColumnFilters(state.columnFilters) ?? defaultCatalogColumnFilters(),
    sorting: parseSortingState(state.sorting, CATALOG_SORTING_COLUMN_IDS) ?? [],
  }
}
