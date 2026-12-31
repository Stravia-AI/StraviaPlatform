import { describe, expect, test } from 'bun:test'

import {
  buildProviderBindInput,
  compatibleRoutesForPurpose,
  confirmProviderBind,
  findCompatibleMatchingRoute,
  needsDeclaration,
  initialBindSelection,
  modelResolver,
  needsBindConfirmation,
  suggestedRouteIdForPurpose,
  unusedPurposesForProviderModel,
} from '../src/lib/components/provider-model-catalog/bind-plan.js'
import { batchBindInput, batchBindRows } from '../src/lib/components/provider-model-catalog/batch-bind-plan.js'
import {
  declarationChanges,
  declarationOptions,
  modalityCellChanges,
  selectedPurposes,
  withDeclaredOperations,
} from '../src/lib/components/provider-model-catalog/operations.js'
import { buildProviderModelChanges, emptyPriceForm } from '../src/lib/components/price-form.js'
import type { Provider, ProviderModelOperation, ProviderModelSummary, Route, RoutePurpose } from '../src/lib/types.js'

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

const account: Provider = {
  id: 'current',
  name: 'Current',
  vendor: 'custom',
  protocol: 'openai-compatible',
  base_url: 'https://example.invalid',
  proxy_mode: 'none',
  is_enabled: true,
  created_at: '2026-01-01T00:00:00Z',
  updated_at: '2026-01-01T00:00:00Z',
}

describe('provider operation declaration', () => {
  test('projects only required fields, preserving other modalities and non-routing tags', () => {
    const metadata = { features: ['vision'], modalities: { input: ['pdf'], output: ['audio'] } }
    const operations: ProviderModelOperation[] = ['infer', 'audio_transcription', 'audio_speech', 'image_generation']
    const draft = withDeclaredOperations(metadata, operations)
    expect(draft.features).toEqual(['vision'])
    const { changes } = buildProviderModelChanges(metadata, draft, emptyPriceForm(), emptyPriceForm(), new Set())
    expect(changes).toEqual({
      operations,
      'modalities.input': ['pdf', 'text', 'audio'],
      'modalities.output': ['audio', 'text', 'image'],
    })
    expect(metadata.modalities).toEqual({ input: ['pdf'], output: ['audio'] })
    expect(declarationChanges(['web_search'])).toEqual({ operations: ['web_search'] })
    expect(declarationChanges(['image_generation'])).toEqual({
      operations: ['image_generation'],
      'modalities.output': ['image'],
    })
    expect(declarationChanges(['audio_speech'])).toEqual({
      operations: ['audio_speech'],
      'modalities.input': ['text'],
      'modalities.output': ['audio'],
    })
    expect(declarationChanges(['audio_transcription'])).toEqual({
      operations: ['audio_transcription'],
      'modalities.input': ['audio'],
      'modalities.output': ['text'],
    })
    expect(declarationChanges(['infer'], { input: [], output: ['text'] })).toEqual({ operations: ['infer'] })
  })

  test('adding search does not pin an existing inference output', () => {
    const initial = { operations: ['infer'] as ProviderModelOperation[], modalities: { output: ['text'] } }
    const operations: ProviderModelOperation[] = ['infer', 'web_search']
    const cost = emptyPriceForm()
    const result = buildProviderModelChanges(initial, { ...initial, operations }, cost, cost, new Set(['operations']))
    expect(result.changes).toEqual({ operations })
  })

  test('only the final selection supplements explicitly edited modalities', () => {
    const modalities = { output: ['audio'] }
    const draft = { operations: ['infer'] as ProviderModelOperation[], modalities }
    const cost = emptyPriceForm()
    const submit = () => buildProviderModelChanges({}, draft, cost, cost, new Set(['operations'])).changes
    expect(submit()['modalities.output']).toEqual(['audio', 'text'])
    draft.operations = ['image_generation']
    expect(submit()['modalities.output']).toEqual(['audio', 'image'])
    expect(modalityCellChanges(undefined, modalities, draft.operations)).toEqual(submit())
    draft.operations = ['web_search']
    expect(submit()).toEqual({ operations: ['web_search'], 'modalities.output': ['audio'] })
  })

  test('inline edits distinguish omitted directions from an explicit empty selection', () => {
    expect(modalityCellChanges(undefined, {})).toEqual({})
    expect(modalityCellChanges(undefined, { input: [] })).toEqual({ 'modalities.input': [] })
    expect(modalityCellChanges({ output: [] }, { output: [] })).toEqual({})
  })

  test('adding another purpose preserves a manually edited route and destination mode', () => {
    const routes = [makeRoute('m', 'inference')]
    const current = { purpose: 'inference', mode: 'create', newRouteId: 'custom', existingRouteId: 'm' } as const
    const model = makeModel('m', ['inference', 'image_generation'])
    expect(initialBindSelection(model, routes, 'p', modelResolver([model]), undefined, current)).toEqual(current)
  })

  test('an empty saved purpose list allows a fresh declaration on retry', async () => {
    let saved: RoutePurpose[] | undefined
    let saves = 0
    const attempt = () =>
      confirmProviderBind({
        purpose: 'inference',
        operations: ['infer'],
        saved,
        load: () => Promise.resolve({ metadata: {}, revision: saves + 1 }),
        update: () => Promise.resolve({ route_purposes: ++saves === 1 ? [] : (['inference'] as RoutePurpose[]) }),
        onSaved: (value) => {
          saved = value
        },
        bind: () => Promise.resolve('bound'),
      })
    expect(await attempt()).toBeUndefined()
    expect(saved).toBeUndefined()
    expect(await attempt()).toBe('bound')
    expect(saves).toBe(2)
  })

  test('preserves absent directions and explicit empty declarations without pinning unrelated fields', () => {
    const initial = { schema_version: 2, operations: [], features: ['vision'], modalities: { output: ['image'] } }
    const cost = emptyPriceForm()
    const draft = withDeclaredOperations(initial, ['infer'])
    expect(draft.modalities).toEqual({ output: ['image', 'text'] })
    expect(buildProviderModelChanges(initial, draft, cost, cost, new Set()).changes).toEqual({
      operations: ['infer'],
      'modalities.output': ['image', 'text'],
    })
    expect(buildProviderModelChanges(draft, { ...draft, operations: [] }, cost, cost, new Set()).changes).toEqual({
      operations: [],
    })
    expect(buildProviderModelChanges(initial, { ...initial, name: 'Edited' }, cost, cost, new Set()).changes).toEqual({
      name: 'Edited',
    })
  })

  test('filters declaration options by channel and counts only available models with no usable purpose', () => {
    const available = (capabilities: Parameters<typeof declarationOptions>[0]) =>
      selectedPurposes(declarationOptions(capabilities).map((item) => item.operation))
    const direct: RoutePurpose[] = ['inference', 'image_generation', 'audio_speech', 'audio_transcription']
    expect(available(['media_image'])).toEqual(direct)
    expect(available(['infer'])).toEqual(direct)
    expect(available(['search'])).toEqual([
      'inference',
      'image_generation',
      'web_search',
      'audio_speech',
      'audio_transcription',
    ])
    const models = [
      makeModel('a', []),
      makeModel('b', ['rerank']),
      makeModel('c', ['inference']),
      { ...makeModel('d', []), available: false },
    ]
    expect(models.filter(needsDeclaration).length).toBe(2)
    expect(batchBindRows(account, [account], models, []).map((row) => row.model.id)).toEqual(['c'])
  })

  test('binds only after a confirmed save, retrying without another write', async () => {
    const order: string[] = []
    let saved: RoutePurpose[] | undefined
    const attempt = () =>
      confirmProviderBind({
        purpose: 'inference',
        operations: ['infer'],
        saved,
        load: () => Promise.resolve({ metadata: { modalities: { input: [], output: ['image'] } }, revision: 3 }),
        update: (changes, revision) => {
          expect(revision).toBe(3)
          expect(changes).toEqual({ operations: ['infer'], 'modalities.output': ['image', 'text'] })
          order.push('save')
          return Promise.resolve({ route_purposes: ['inference'] as RoutePurpose[] })
        },
        onSaved: (value) => {
          saved = value
        },
        bind: () => {
          order.push('bind')
          if (order.length === 2) return Promise.reject(new Error('conflict'))
          return Promise.resolve('bound')
        },
      })
    expect(await attempt().catch((error: Error) => error.message)).toBe('conflict')
    expect(await attempt()).toBe('bound')
    expect(order).toEqual(['save', 'bind', 'bind'])
  })

  test('no bind on rejected save or when the server excludes the requested purpose', async () => {
    let rejected = true
    let binds = 0
    const attempt = () =>
      confirmProviderBind({
        purpose: 'inference',
        operations: ['infer'],
        load: () => Promise.resolve({ metadata: {}, revision: 1 }),
        update: () => {
          if (rejected) return Promise.reject(new Error('stale'))
          return Promise.resolve({ route_purposes: ['web_search'] as RoutePurpose[] })
        },
        onSaved: (purposes) => expect(purposes).toEqual(['web_search']),
        bind: () => Promise.resolve(++binds),
      })
    expect(await attempt().catch((error: Error) => error.message)).toBe('stale')
    rejected = false
    expect(await attempt()).toBeUndefined()
    expect(binds).toBe(0)
  })
})

describe('batch binding', () => {
  test('a missing purpose never binds even when a route has the exact model ID', () => {
    const routes = [makeRoute('unknown', 'inference')]
    for (const model of [makeModel('unknown', []), makeModel('unknown', ['embedding', 'rerank'])]) {
      expect(findCompatibleMatchingRoute(model, routes)).toBeUndefined()
      expect(needsBindConfirmation(model, routes)).toBe(true)
      expect(initialBindSelection(model, routes, account.id, modelResolver([model]))).toBeNull()
      expect(batchBindRows(account, [account], [model], routes)).toEqual([])
    }
  })

  test('qualified aliases only use their own namespace in single and batch plans', () => {
    const models = ['a/model', 'b/model'].map((id) => makeModel(id, ['inference', 'web_search']))
    const resolve = modelResolver(models)
    const routes = [makeRoute('shared', 'inference', [{ providerId: account.id, model: 'B/MODEL' }])]
    expect(compatibleRoutesForPurpose(routes, account.id, 'a/model', 'inference', resolve)).toEqual(routes)
    expect(compatibleRoutesForPurpose(routes, account.id, 'b/model', 'inference', resolve)).toEqual([])
    expect(unusedPurposesForProviderModel(models[0], routes, account.id, resolve)).toEqual(['inference', 'web_search'])
    expect(batchBindRows(account, [account], models, routes).map((row) => [row.model.id, row.purpose])).toEqual([
      ['a/model', 'inference'],
      ['a/model', 'web_search'],
      ['b/model', 'web_search'],
    ])
    expect(resolve('model')).toBeUndefined()
    expect(resolve('other/model')).toBeUndefined()
    expect(resolve('A/MODEL')).toBe('a/model')
    expect(modelResolver([{ id: 'Model' }, { id: 'vendor/model' }])('other/model')).toBeUndefined()
    expect(modelResolver([{ id: 'vendor/model' }])('MODEL')).toBe('vendor/model')
  })

  test('preserves separate inventory identities within a route and across peer aliases', () => {
    const peer = { ...account, id: 'peer' }
    const route = makeRoute('main', 'inference', [
      { providerId: peer.id, model: 'one/Chat' },
      { providerId: peer.id, model: 'two/chat' },
    ])
    const alias = makeRoute('alias', 'inference', [{ providerId: peer.id, model: 'two/chat' }])
    const models = ['one/Chat', 'two/chat'].map((id) => makeModel(id, ['inference']))
    expect(
      batchBindRows(account, [account, peer], models, [route, alias]).map((row) => [row.routeId, row.model.id]),
    ).toEqual([
      ['main', 'one/Chat'],
      ['main', 'two/chat'],
      ['alias', 'two/chat'],
    ])
  })

  test('groups aliases by provider type, deduplicates lanes and submits signed priorities even for exact route IDs', () => {
    const peer = { ...account, id: 'peer' }
    const other = { ...account, id: 'other', protocol: 'anthropic-messages' }
    const model = makeModel('chat', ['inference'])
    const route = makeRoute('chat', 'inference', [
      { providerId: peer.id, model: 'chat' },
      { providerId: other.id, model: 'chat' },
      { providerId: 'off', model: 'chat' },
    ])
    route.targets[0].priority = -7
    route.targets[1].priority = 15
    route.targets[2].priority = 99
    route.targets[2].enabled = false
    const alias = makeRoute('alias', 'inference', [{ providerId: peer.id, model: 'chat' }])
    const used = makeRoute('used', 'inference', [{ providerId: account.id, model: 'vendor/CHAT' }])
    const rows = batchBindRows(account, [account, peer, other], [model], [route, alias, used])
    expect(rows.map((row) => row.routeId)).toEqual(['chat', 'alias'])
    expect(rows[0].lanes.map((lane) => lane.priority)).toEqual([15, -7])
    expect(rows[0].defaultLaneIndex).toBe(1)
    expect(batchBindInput(rows[0])).toMatchObject({ route_id: 'chat', priority: -7, provider_id: account.id })
    expect(batchBindInput(rows[0], 15)).toMatchObject({ route_id: 'chat', priority: 15 })
    expect(batchBindInput(rows[1])).toMatchObject({ route_id: 'alias', model: 'chat' })
  })

  test('defaults to the highest enabled exact peer in mixed lanes, otherwise the first lane', () => {
    const peer = { ...account, id: 'peer' }
    const lower = { ...account, id: 'lower' }
    const off = { ...account, id: 'off' }
    const other = { ...account, id: 'other', vendor: 'other' }
    const route = makeRoute('chat', 'inference', [
      { providerId: lower.id, model: 'chat' },
      { providerId: other.id, model: 'chat' },
      { providerId: off.id, model: 'chat' },
      { providerId: account.id, model: 'different' },
      { providerId: other.id, model: 'mixed' },
      { providerId: peer.id, model: 'chat' },
    ])
    const priorities = [-20, 10, 99, 4, -8, -8]
    route.targets.forEach((target, i) => (target.priority = priorities[i]))
    route.targets[2].enabled = false
    const plan = () => batchBindRows(account, [peer, lower, off, other], [makeModel('chat', ['inference'])], [route])[0]
    expect(plan().defaultLaneIndex).toBe(2)
    expect(batchBindInput(plan())).toMatchObject({ priority: -8 })
    route.targets[0].enabled = false
    route.targets[5].model = 'vendor/CHAT'
    expect(batchBindInput(plan())).toMatchObject({ route_id: 'chat', priority: 10 })
  })

  test('omits priority for an existing route with no enabled lanes', () => {
    const peer = { ...account, id: 'peer' }
    const route = makeRoute('chat', 'inference', [{ providerId: peer.id, model: 'chat' }])
    route.targets[0].enabled = false
    const [row] = batchBindRows(account, [peer], [makeModel('chat', ['inference'])], [route])
    expect(row.lanes).toEqual([])
    expect(row.defaultLaneIndex).toBe(0)
    const input = batchBindInput(row)
    expect(input.route_id).toBe('chat')
    expect(input).not.toHaveProperty('priority')
  })

  test('mixes peers with unbound models, skips unavailable or already bound inputs, and avoids purpose collisions', () => {
    const peer = { ...account, id: 'peer' }
    const other = { ...account, id: 'other', protocol: 'anthropic-messages' }
    const routes = [
      makeRoute('shared', 'inference', [{ providerId: peer.id, model: 'a' }]),
      makeRoute('unrelated', 'inference', [{ providerId: other.id, model: 'b' }]),
      makeRoute('used', 'inference', [{ providerId: account.id, model: 'used' }]),
    ]
    const models = [
      makeModel('a', ['inference']),
      makeModel('b', ['inference', 'web_search']),
      makeModel('used', ['inference']),
      { ...makeModel('hidden', ['inference']), available: false },
    ]
    const rows = batchBindRows(account, [account, peer, other], models, routes)
    expect(rows.map((row) => [row.routeId, row.sameProvider])).toEqual([
      ['shared', true],
      ['b', false],
      ['b-web-search', false],
    ])
    expect(rows[1].defaultLaneIndex).toBe(0)
    expect(rows[1].lanes).toEqual([])
    expect(batchBindInput(rows[1])).toEqual({
      backend_kind: 'provider',
      model: 'b',
      purpose: 'inference',
      provider_id: account.id,
    })
    expect(batchBindInput(rows[2])).toMatchObject({ route_id: 'b-web-search', purpose: 'web_search' })
    expect(batchBindRows(account, [account], models.slice(0, 1), [])[0].routeId).toBe('a')
  })
})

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
    const selectionForP2 = initialBindSelection(gpt, [existingWebSearch], 'p2', modelResolver([gpt]))
    expect(selectionForP2).toEqual({
      purpose: 'web_search',
      mode: 'existing',
      existingRouteId: 'gpt-5.4',
      newRouteId: 'gpt-5.4-web-search',
    })

    // Same provider p1 (already bound to web_search) defaults to unused inference with non-colliding ID
    expect(unusedPurposesForProviderModel(gpt, [existingWebSearch], 'p1', modelResolver([gpt]))).toEqual(['inference'])
    const selectionForP1 = initialBindSelection(gpt, [existingWebSearch], 'p1', modelResolver([gpt]))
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

    expect(suggestedRouteIdForPurpose('gpt-5.4', 'web_search', new Set(routes.map((r) => r.model_id)))).toBe(
      'gpt-5.4-web-search-2',
    )
    expect(
      compatibleRoutesForPurpose(routes, 'p2', 'gpt-5.4', 'web_search', modelResolver([{ id: 'gpt-5.4' }])).map(
        (route) => route.model_id,
      ),
    ).toEqual(['gpt-5.4-web-search', 'alpha-search'])
    expect(
      compatibleRoutesForPurpose(routes, 'p1', 'gpt-5.4', 'web_search', modelResolver([{ id: 'gpt-5.4' }])).map(
        (route) => route.model_id,
      ),
    ).toEqual(['alpha-search'])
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
