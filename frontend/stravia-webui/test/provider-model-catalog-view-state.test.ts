import { describe, expect, test } from 'bun:test'
import { restoreCatalogViewState } from '../src/lib/components/provider-model-catalog/view-state.js'

describe('provider model catalog view state', () => {
  test('provider mismatch ignores navigation but keeps shared storage preferences without search', () => {
    const state = { providerId: 'a', search: 'local', columnFilters: [], sorting: [{ id: 'rpm', desc: true }] }
    expect(restoreCatalogViewState(state, 'b', 'navigation')).toBeUndefined()
    expect(restoreCatalogViewState(state, 'b', 'storage')).toEqual({ ...state, providerId: 'b', search: '' })
  })

  test('missing filters default to available, explicitly cleared filters stay cleared', () => {
    const state = { providerId: 'a' }
    const defaults = restoreCatalogViewState(undefined, 'a', 'storage')
    expect(defaults.columnFilters).toEqual([
      { id: 'availability', value: { operator: 'and', constraints: [{ matchMode: 'equals', value: 'available' }] } },
    ])
    expect(restoreCatalogViewState(state, 'a', 'navigation')).toEqual(defaults)
    expect(restoreCatalogViewState({ ...state, columnFilters: [] }, 'a', 'navigation')?.columnFilters).toEqual([])
  })

  test('storage and navigation validate the same columns, options and sort entries', () => {
    const state = {
      providerId: 'a',
      search: 'test',
      columnFilters: [
        { id: 'availability', value: { constraints: null } },
        { id: 'unknown', value: 'manual' },
        { id: 'source_kind', value: 'manual' },
      ],
      sorting: [
        { id: 'model', desc: false },
        { id: 'unknown', desc: true },
      ],
    }
    const restored = restoreCatalogViewState(state, 'a', 'storage')
    expect(restoreCatalogViewState(state, 'a', 'navigation')).toEqual(restored)
    expect(restored.search).toBe('test')
    expect(restored.columnFilters).toEqual([
      { id: 'source_kind', value: { operator: 'and', constraints: [{ matchMode: 'equals', value: 'manual' }] } },
    ])
    expect(restored.sorting).toEqual([{ id: 'model', desc: false }])
  })
})
