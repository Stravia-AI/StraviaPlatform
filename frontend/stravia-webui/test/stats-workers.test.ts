import { describe, expect, test } from 'bun:test'
import {
  applyStatsSelectionChange,
  clearStatsSelection,
  deriveStatsFilter,
  shouldShowWorkersStatsSection,
  toggleStatsSelection,
  workerStatsSubtext,
} from '../src/lib/stats-workers'

describe('stats workers progressive visibility', () => {
  test('hides workers section completely when zero workers are registered and no worker traffic exists', () => {
    expect(shouldShowWorkersStatsSection(0, 0)).toBe(false)
  })

  test('shows workers section when at least one worker is registered even without traffic', () => {
    expect(shouldShowWorkersStatsSection(1, 0)).toBe(true)
  })

  test('shows workers section when historical/deleted worker stats exist even with zero registered workers', () => {
    expect(shouldShowWorkersStatsSection(0, 2)).toBe(true)
  })
})

describe('mutually exclusive stats cross-filtering', () => {
  test('project bookmarks survive empty traffic and inactive table updates until explicitly deselected', () => {
    let state = toggleStatsSelection(clearStatsSelection(), 'apiKeys', 'key-a', true)
    state = applyStatsSelectionChange(state, 'projects', { quiet: true, active: true })
    state = applyStatsSelectionChange(state, 'apiKeys', {})
    expect(deriveStatsFilter(state, { apiKeyIds: [] })).toEqual({ project_ids: ['active', 'quiet'] })
    state = toggleStatsSelection(state, 'projects', 'active', false)
    expect(deriveStatsFilter(state, {})).toEqual({ project_ids: ['quiet'] })
    state = toggleStatsSelection(state, 'projects', 'quiet', false)
    expect(deriveStatsFilter(state, {})).toBeUndefined()
  })

  test('selecting a worker clears previously selected providers or api keys', () => {
    let state = clearStatsSelection()
    state = toggleStatsSelection(state, 'providers', 'prov-openai', true)
    expect(deriveStatsFilter(state, { providerIds: ['prov-openai'], workerIds: ['w-gpu-1'] })).toEqual({
      provider_ids: ['prov-openai'],
    })

    state = toggleStatsSelection(state, 'workers', 'w-gpu-1', true)
    expect(state.providers).toEqual({})
    expect(state.apiKeys).toEqual({})
    expect(state.workers).toEqual({ 'w-gpu-1': true })
    expect(deriveStatsFilter(state, { providerIds: ['prov-openai'], workerIds: ['w-gpu-1'] })).toEqual({
      worker_ids: ['w-gpu-1'],
    })
  })

  test('selecting an api key or provider clears worker selection', () => {
    let state = toggleStatsSelection(clearStatsSelection(), 'workers', 'w-gpu-1', true)
    state = applyStatsSelectionChange(state, 'apiKeys', { 'key-1': true, 'key-2': true })
    expect(state.workers).toEqual({})
    expect(deriveStatsFilter(state, { apiKeyIds: ['key-1', 'key-2'], workerIds: ['w-gpu-1'] })).toEqual({
      api_key_ids: ['key-1', 'key-2'],
    })

    state = applyStatsSelectionChange(state, 'providers', { 'prov-1': true })
    expect(state.apiKeys).toEqual({})
    expect(state.workers).toEqual({})
    expect(deriveStatsFilter(state, { providerIds: ['prov-1'] })).toEqual({ provider_ids: ['prov-1'] })
  })

  test('deselecting the last selected worker returns to unfiltered overview', () => {
    let state = toggleStatsSelection(clearStatsSelection(), 'workers', 'w-gpu-1', true)
    state = toggleStatsSelection(state, 'workers', 'w-gpu-1', false)
    expect(deriveStatsFilter(state, { workerIds: ['w-gpu-1'] })).toBeUndefined()
  })

  test('intersects selected worker_ids with loaded rows while preserving selection while loading', () => {
    const state = applyStatsSelectionChange(clearStatsSelection(), 'workers', { 'w-b': true, 'w-a': true })
    expect(deriveStatsFilter(state, {})).toEqual({ worker_ids: ['w-a', 'w-b'] })
    expect(deriveStatsFilter(state, { workerIds: ['w-b'] })).toEqual({ worker_ids: ['w-b'] })
    expect(deriveStatsFilter(state, { workerIds: [] })).toBeUndefined()
  })
})

describe('worker stats identity subtext', () => {
  test('combines distinct worker_id and active component IDs without repeating identical names', () => {
    expect(
      workerStatsSubtext(
        { worker_id: 'w-gpu-1', worker_name: 'Local GPU Box' },
        {
          installed_components: [
            { component_id: 'kokoro', active: true, version: '1.0' },
            { component_id: 'faster-whisper', active: true, version: '1.0' },
            { component_id: 'inactive-engine', active: false, version: '1.0' },
          ],
        },
      ),
    ).toBe('w-gpu-1 · kokoro, faster-whisper')

    expect(workerStatsSubtext({ worker_id: 'w-gpu-1', worker_name: 'w-gpu-1' }, null)).toBeNull()
  })
})
