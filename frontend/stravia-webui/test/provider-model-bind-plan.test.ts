import { describe, expect, test } from 'bun:test'

import {
  buildProviderBindInput,
  compatibleRoutesForPurpose,
  initialBindSelection,
  needsBindConfirmation,
  suggestedRouteIdForPurpose,
  unusedPurposesForProviderModel,
} from '../src/lib/components/provider-model-catalog/bind-plan.js'
import type { ProviderModelSummary, Route, RoutePurpose } from '../src/lib/types.js'

function makeModel(id: string, route_purposes: RoutePurpose[]): ProviderModelSummary {
  return {
    id,
    name: id,
    route_purposes,
    available: true,
    source_kind: 'discovered',
    snapshot_state: { type: 'imported', source: { type: 'discovery' }, pinned: [] },
    selection_policy: 'auto',
    specification: {},
    revision: 1,
  }
}

function makeRoute(
  modelId: string,
  purpose: RoutePurpose | null,
  targets: Array<{ providerId: string; model: string }> = [],
): Route {
  return {
    id: `route-${modelId}`,
    model_id: modelId,
    display_name: null,
    purpose,
    image_generation_bound: false,
    speech_generation_bound: false,
    web_search_bound: false,
    balance: 'traffic_equalization',
    target_provider: targets[0]?.providerId ?? '',
    target_model: targets[0]?.model ?? '',
    is_enabled: true,
    created_at: '2026-12-09T00:00:00Z',
    context_window: null,
    supports_image_input: false,
    supports_remote_compaction: false,
    supported_thinking_levels: [],
    default_thinking_level: null,
    billing: null,
    targets: targets.map((t, index) => ({
      id: `target-${modelId}-${index}`,
      backend_kind: 'provider',
      model_id: `route-${modelId}`,
      provider_id: t.providerId,
      model: t.model,
      enabled: true,
      priority: 1,
      first_token_timeout_ms: 120_000,
      target_retry_budget: 5,
      target_cooldown_ms: 120_000,
      config_mode: 'shared',
      created_at: '2026-12-09T00:00:00Z',
      thinking_level_map: [],
      route_purposes: purpose ? [purpose] : [],
      purpose_mismatch: false,
    })),
  }
}

describe('provider model catalog bind plan', () => {
  test('requires confirmation for multi-purpose models and same-ID purpose conflicts, skips for clean single-purpose', () => {
    const gpt = makeModel('gpt-5.4', ['inference', 'web_search'])
    const searchOnly = makeModel('gemini-3.5-flash-lite', ['web_search'])

    expect(needsBindConfirmation(gpt, [])).toBe(true)
    expect(needsBindConfirmation(searchOnly, [])).toBe(false)
    expect(needsBindConfirmation(searchOnly, [makeRoute('gemini-3.5-flash-lite', 'web_search')])).toBe(false)
    expect(needsBindConfirmation(searchOnly, [makeRoute('gemini-3.5-flash-lite', 'inference')])).toBe(true)
  })

  test('defaults to matching existing route purpose or first unused purpose', () => {
    const gpt = makeModel('gpt-5.4', ['inference', 'web_search'])
    const existingWebSearch = makeRoute('gpt-5.4', 'web_search', [{ providerId: 'p1', model: 'gpt-5.4' }])

    // Another provider adding gpt-5.4 defaults to existing gpt-5.4 (web_search)
    const selectionForP2 = initialBindSelection(gpt, [existingWebSearch], 'p2')
    expect(selectionForP2).toEqual({
      purpose: 'web_search',
      mode: 'existing',
      existingRouteId: 'gpt-5.4',
      newRouteId: 'gpt-5.4-web-search',
    })

    // Same provider p1 (already bound to web_search) defaults to unused inference with non-colliding ID
    expect(unusedPurposesForProviderModel(gpt, [existingWebSearch], 'p1')).toEqual(['inference'])
    const selectionForP1 = initialBindSelection(gpt, [existingWebSearch], 'p1')
    expect(selectionForP1).toEqual({
      purpose: 'inference',
      mode: 'create',
      existingRouteId: '',
      newRouteId: 'gpt-5.4-inference',
    })
  })

  test('suggests non-colliding route IDs and orders compatible routes with exact match first', () => {
    const routes = [
      makeRoute('gpt-5.4', 'inference'),
      makeRoute('gpt-5.4-web-search', 'web_search', [{ providerId: 'p1', model: 'gpt-5.4' }]),
      makeRoute('alpha-search', 'web_search'),
    ]

    expect(suggestedRouteIdForPurpose('gpt-5.4', 'web_search', routes)).toBe('gpt-5.4-web-search-2')
    expect(compatibleRoutesForPurpose(routes, 'p2', 'gpt-5.4', 'web_search').map((route) => route.model_id)).toEqual([
      'gpt-5.4-web-search',
      'alpha-search',
    ])
    expect(compatibleRoutesForPurpose(routes, 'p1', 'gpt-5.4', 'web_search').map((route) => route.model_id)).toEqual([
      'alpha-search',
    ])
  })

  test('omits route_id when binding to the default model ID so OneClick peer inheritance applies', () => {
    expect(
      buildProviderBindInput({
        providerId: 'p2',
        modelId: 'gpt-5.4',
        purpose: 'web_search',
        mode: 'existing',
        existingRouteId: 'gpt-5.4',
        newRouteId: 'gpt-5.4-web-search',
      }),
    ).toEqual({ backend_kind: 'provider', purpose: 'web_search', provider_id: 'p2', model: 'gpt-5.4' })

    expect(
      buildProviderBindInput({
        providerId: 'p2',
        modelId: 'gpt-5.4',
        purpose: 'web_search',
        mode: 'create',
        existingRouteId: '',
        newRouteId: 'gpt-5.4-web-search',
      }),
    ).toEqual({
      backend_kind: 'provider',
      route_id: 'gpt-5.4-web-search',
      purpose: 'web_search',
      provider_id: 'p2',
      model: 'gpt-5.4',
    })
  })
})
