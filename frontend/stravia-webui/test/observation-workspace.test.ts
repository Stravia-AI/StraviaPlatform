import { observationData } from '../src/lib/observation-snapshot'
import { describe, expect, test } from 'bun:test'
import {
  ObservationWorkspaceController,
  type ObservationWorkspaceApi,
  type ObservationWorkspaceSnapshot,
  type ObservationWorkspaceSubscribe,
} from '../src/lib/observation-workspace'
import type {
  ConfirmedUsage,
  ClientErrorDetail,
  ClientErrorPage,
  ClientErrorSummary,
  UpstreamErrorPage,
  ForestPage,
  ForestRoot,
  InteractionDetail,
  InteractionSummary,
  LiveContentBlock,
  ObservationStreamUpdate,
  ObservationLiveUpdate,
  RootChangesPage,
  InteractionEventsPage,
  RunDetail,
} from '../src/lib/types/observation'

const usage: ConfirmedUsage = {
  input_tokens: 1,
  output_tokens: 2,
  cache_read_tokens: 0,
  cache_write_tokens: 0,
  reasoning_tokens: 0,
}

// 同一文本对应同一个 content_id：引用序列相同即预览没有变化。
const contentIds = new Map<string, number>()
function content(text: string): InteractionSummary['output'] {
  const id = contentIds.get(text) ?? contentIds.size + 1
  contentIds.set(text, id)
  const raw_len = new TextEncoder().encode(text).length
  return { refs: [{ content_id: id, raw_len }], raw_len }
}

function summary(id: string, extra: Partial<InteractionSummary> = {}): InteractionSummary {
  return {
    context_events: [],
    id,
    root_id: 'root1',
    parent_interaction_id: null,
    generation_root_id: null,
    first_route_id: 'route',
    first_model_display_name: null,
    status: 'completed',
    started_at: 1_000,
    last_active_at: 1_000,
    input: { refs: [], raw_len: 0 },
    output: { refs: [], raw_len: 0 },
    failed_request: false,
    client_output_delivered: true,
    usage,
    debug_status: 'none',
    observation_gap: false,
    matched: true,
    last_event_sequence: 1,
    ...extra,
  }
}

function root(id: string, interactions: InteractionSummary[], last_active_at = 1_000): ForestRoot {
  return { id, last_active_at, interactions }
}

function forestPage(roots: ForestRoot[], extra: Partial<ForestPage> = {}): ForestPage {
  return {
    anchor_at: 0,
    window_index: 0,
    window_start: 0,
    window_end: 0,
    roots,
    root_total: roots.length,
    next_cursor: null,
    snapshot_sequence: 10,
    ...extra,
  }
}

function detailFor(id: string, snapshotSequence = 10): InteractionDetail {
  return {
    older_events_cursor: null,
    interaction: summary(id),
    input_text: '',
    output_text: '',
    root: root('root1', [summary(id)]),
    runs: [],
    snapshot_sequence: snapshotSequence,
  }
}

function eventRun(sequences: number[]): RunDetail {
  return {
    id: 'r1',
    parent_run_id: null,
    generation_node_id: null,
    generation_parent_id: null,
    route_id: 'route',
    model_display_name: null,
    ingress_protocol: 'openai',
    status: 'completed',
    terminal_reason: null,
    user_interrupted: false,
    debug_enabled: false,
    client_output_committed: true,
    started_at: 1_000,
    finished_at: 2_000,
    delivery_completed_at: 2_000,
    usage,
    trace: null,
    events: sequences.map((sequence) => ({
      sequence,
      occurred_at: 1_000 + sequence,
      interaction_id: 'i1',
      run_id: 'r1',
      rejection_id: null,
      kind: 'platform_tool_finished',
      payload: { name: `tool${sequence}` },
    })),
  }
}

function clientErrorSummary(id: string): ClientErrorSummary {
  return {
    id,
    kind: 'run',
    type: 'failed',
    request_id: `req-${id}`,
    started_at: 2_000,
    duration_ms: 5,
    api_key_id: null,
    api_key_name: null,
    client: null,
    model: null,
    model_display_name: null,
    services: [],
    error: { source: 'upstream', code: 'boom', message: 'boom', status_code: 502, upstream_code: null },
    interaction_id: null,
    root_id: null,
    run_id: null,
    debug_status: 'none',
    observation_gap: false,
  }
}

function clientErrorDetail(id: string): ClientErrorDetail {
  return { request: clientErrorSummary(id), events: [], trace: null, snapshot_sequence: 0 }
}

function streamEvent(
  sequence: number,
  interactionId: string | null,
  occurred_at: number,
  kind = 'run_finished',
): ObservationStreamUpdate {
  return {
    type: 'event',
    event: {
      sequence,
      occurred_at,
      interaction_id: interactionId,
      run_id: 'r1',
      rejection_id: null,
      root_id: interactionId ? 'root1' : null,
      kind,
      boundary: kind === 'run_finished',
    },
  }
}

function block(id: string, interactionId: string, revision = 1): LiveContentBlock {
  return {
    block_id: id,
    interaction_id: interactionId,
    run_id: 'r1',
    kind: 'client_visible_content_delta',
    model_turn_id: null,
    attempt_id: null,
    occurred_at: 1_000,
    revision,
    text: 'delta',
  }
}

function deferred<T>() {
  let resolve!: (value: T) => void
  let reject!: (error: unknown) => void
  const promise = new Promise<T>((res, rej) => {
    resolve = res
    reject = rej
  })
  return { promise, resolve, reject }
}

interface Harness {
  cached: Set<string>
  disconnect(): void
  controller: ObservationWorkspaceController
  snap(): ObservationWorkspaceSnapshot
  emit(update: ObservationStreamUpdate | ObservationLiveUpdate): Promise<void>
  emitLive(scope: number, update: ObservationLiveUpdate): void
  scopes: { id: string; closed: boolean }[]
  advance(ms: number): Promise<void>
  calls: { method: string; args: unknown[] }[]
  errors: unknown[]
  focusLatestCalls: number[]
  focusNodeCalls: string[]
  subscription: { starts: number[]; setCursorCalls: number[]; closed: boolean }
  setNow(value: number): void
  now(): number
}

function harness(apiOverrides: Partial<ObservationWorkspaceApi> = {}): Harness {
  const calls: Harness['calls'] = []
  const errors: unknown[] = []
  const focusLatestCalls: number[] = []
  const focusNodeCalls: string[] = []
  const subscription = { starts: [] as number[], setCursorCalls: [] as number[], closed: false }
  let onUpdate: ((update: ObservationStreamUpdate) => void | Promise<void>) | undefined
  let now = 1_000_000
  const scopes: Harness['scopes'] = []
  const cached = new Set<string>()
  let liveConnection: ((connected: boolean) => void) | undefined
  const liveCallbacks: ((update: ObservationLiveUpdate) => void)[] = []
  let snap: ObservationWorkspaceSnapshot | undefined

  const impl: ObservationWorkspaceApi = {
    forest: () => Promise.resolve(forestPage([root('root1', [summary('i1', { last_event_sequence: 5 })], 999_000)])),
    changes: (query) =>
      Promise.resolve({
        snapshot_sequence: 100,
        root_total: 1,
        reset_required: false,
        changes: query.roots.map((item) => ({
          root_id: item.root_id,
          last_active_at: 999_500,
          interactions: [summary('i1', { last_event_sequence: 100 })],
          removed_interaction_ids: [],
          removal_reason: null,
        })),
      }),
    clientErrors: () => Promise.resolve({ items: [], total: 0, next_cursor: null, snapshot_sequence: 100 }),
    upstreamErrors: () => Promise.resolve({ items: [], total: 0, next_cursor: null, snapshot_sequence: 100 }),
    interaction: (id) => Promise.resolve(detailFor(id)),
    interactionEvents: () => Promise.resolve({ runs: [], snapshot_sequence: 10, next_cursor: null }),
    clientError: (_kind, id) => Promise.resolve(clientErrorDetail(id)),
    upstreamError: () => Promise.reject(new Error('no upstream detail fixture')),
    ...apiOverrides,
  }
  const api: ObservationWorkspaceApi = {
    changes: (query) => {
      calls.push({ method: 'changes', args: [query] })
      return impl.changes(query)
    },
    forest: (query) => {
      calls.push({ method: 'forest', args: [query] })
      return impl.forest(query)
    },
    clientErrors: (query) => {
      calls.push({ method: 'clientErrors', args: [query] })
      return impl.clientErrors(query)
    },
    upstreamErrors: (query) => {
      calls.push({ method: 'upstreamErrors', args: [query] })
      return impl.upstreamErrors(query)
    },
    interaction: (id, query) => {
      calls.push({ method: 'interaction', args: [id, query] })
      return impl.interaction(id, query)
    },
    interactionEvents: (id, query) => {
      calls.push({ method: 'interactionEvents', args: [id, query] })
      return impl.interactionEvents(id, query)
    },
    clientError: (kind, id) => {
      calls.push({ method: 'clientError', args: [kind, id] })
      return impl.clientError(kind, id)
    },
    upstreamError: (id) => {
      calls.push({ method: 'upstreamError', args: [id] })
      return impl.upstreamError(id)
    },
  }

  const subscribe: ObservationWorkspaceSubscribe = (sequence, update) => {
    subscription.starts.push(sequence)
    onUpdate = update
    return {
      close: () => {
        subscription.closed = true
      },
      setCursor: (sequence) => {
        subscription.setCursorCalls.push(sequence)
      },
    }
  }

  const controller = new ObservationWorkspaceController({
    api,
    subscribe,
    subscribeLive: (id, update, connected) => {
      liveConnection = connected
      const scope = { id, closed: false }
      scopes.push(scope)
      liveCallbacks.push(update)
      return {
        close: () => {
          scope.closed = true
        },
        setCursor: () => undefined,
      }
    },
    hooks: {
      clearContents: () => cached.clear(),
      focusLatest: () => {
        focusLatestCalls.push(1)
      },
      focusNode: (id) => {
        focusNodeCalls.push(id)
      },
      fitAfterAllLoaded: () => undefined,
      onError: (error) => errors.push(error),
    },
    onSnapshot: (snapshot) => {
      snap = snapshot
    },
    now: () => now,
  })

  return {
    controller,
    cached,
    disconnect: () => liveConnection?.(false),
    now: () => now,
    snap: () => {
      if (!snap) throw new Error('no snapshot published yet')
      return snap
    },
    emit: async (update) => {
      if (update.type.startsWith('live_')) liveCallbacks.at(-1)?.(update as ObservationLiveUpdate)
      else await onUpdate?.(update as ObservationStreamUpdate)
      for (let i = 0; i < 12; i += 1) await Promise.resolve()
    },
    emitLive: (scope, update) => liveCallbacks[scope]?.(update),
    scopes,
    advance: async (ms) => {
      now += ms
      controller.advanceClock()
      for (let i = 0; i < 12; i += 1) await Promise.resolve()
    },
    calls,
    errors,
    focusLatestCalls,
    focusNodeCalls,
    subscription,
    setNow: (value) => {
      now = value
    },
  }
}

describe('observation boundaries', () => {
  test('incomplete interaction and invalid service members cannot become snapshots', () => {
    const item = summary('i1')
    const forest = (member: InteractionSummary) => ({ data: forestPage([root('root1', [member])]) })
    expect(observationData(forest(item), 'forest')).toEqual(forest(item).data)
    for (const field of [
      'failed_request',
      'client_output_delivered',
      'last_event_sequence',
      'first_route_id',
      'usage',
      'debug_status',
      'observation_gap',
    ])
      expect(() => observationData(forest({ ...item, [field]: undefined }), 'forest')).toThrow()
    const request = clientErrorSummary('f1')
    const data = { items: [request], total: 1, snapshot_sequence: 1, next_cursor: null }
    expect(observationData({ data }, 'clientErrors')).toBe(data)
    for (const services of [[null], [{}], [{ id: 's', name: 1 }]]) {
      const bad = { ...request, services }
      expect(() => observationData({ data: { ...data, items: [bad] } }, 'clientErrors')).toThrow()
      expect(() =>
        observationData({ data: { ...clientErrorDetail('f1'), request: bad } }, 'clientError', 'f1', 'run'),
      ).toThrow()
    }
  })
  test('details require complete trace manifests and upstream attempt diagnostics', () => {
    const trace = {
      trace_id: 't',
      status: 'partial',
      enabled: true,
      bytes_written: 20,
      event_count: 1,
      reasons: ['interrupted'],
    }
    const attempt = {
      id: 'a',
      started_at: 5,
      duration_ms: null,
      status: 'failed',
      backend_kind: 'provider',
      provider_id: null,
      provider_name: null,
      upstream_model: null,
      status_code: 502,
      error_code: null,
      error_source: 'upstream',
    }
    const upstream = {
      error: { ...clientErrorSummary('f'), ...attempt, outcome: 'caused_failure' },
      events: [],
      snapshot_sequence: 1,
      trace,
      attempts: [attempt],
    }
    const detail = { ...detailFor('i'), runs: [{ ...eventRun([]), trace }] }
    expect(observationData({ data: upstream }, 'upstreamError', 'a')).toBe(upstream)
    expect(observationData({ data: detail }, 'interaction', 'i')).toBe(detail)
    for (const invalid of [
      { status: 'partial' },
      { ...trace, reasons: null },
      { ...trace, reasons: [null] },
      ...[-1, 0.5].flatMap((value) => [
        { ...trace, bytes_written: value },
        { ...trace, event_count: value },
      ]),
    ]) {
      expect(() => observationData({ data: { ...upstream, trace: invalid } }, 'upstreamError', 'a')).toThrow()
      expect(() =>
        observationData({ data: { ...clientErrorDetail('f'), trace: invalid } }, 'clientError', 'f', 'run'),
      ).toThrow()
      expect(() =>
        observationData({ data: { ...detail, runs: [{ ...eventRun([]), trace: invalid }] } }, 'interaction', 'i'),
      ).toThrow()
    }
    for (const invalid of [{ id: 'a' }, { ...attempt, backend_kind: undefined }, { ...attempt, duration_ms: 'bad' }])
      expect(() => observationData({ data: { ...upstream, attempts: [invalid] } }, 'upstreamError', 'a')).toThrow()
  })

  test('project changes retire old references until the restored forest arrives', async () => {
    const beta = deferred<ForestPage>()
    const alpha = forestPage([root('alpha', [summary('a', { input: content('Alpha input') })])])
    const h = harness({ forest: ({ project_id }) => (project_id === 'alpha' ? Promise.resolve(alpha) : beta.promise) })
    h.controller.restoreState({ projectFilter: 'alpha' })
    await h.controller.start()
    expect(h.snap().latestInteraction?.id).toBe('a')
    const pending = h.controller.applyFilters({ projectFilter: 'beta' })
    expect(h.snap().canvasRoots).toEqual([])
    expect(h.snap().latestInteraction).toBeUndefined()
    h.controller.restoreState({ projectFilter: 'alpha' })
    await h.controller.applyFilters()
    beta.resolve(forestPage([root('beta', [summary('b')])]))
    await pending
    expect(h.snap().canvasRoots).toEqual(alpha.roots)
    expect(h.snap().latestInteraction?.id).toBe('a')
    h.controller.dispose()
  })

  test('filter replacement cannot append through the prior cursor', async () => {
    const replacement = deferred<ForestPage>()
    let count = 0
    const h = harness({
      forest: () => (++count === 1 ? Promise.resolve(forestPage([], { next_cursor: 'old' })) : replacement.promise),
    })
    await h.controller.start()
    const pending = h.controller.applyFilters({ modelFilter: 'new' })
    const append = h.controller.loadNextRootBatch()
    replacement.resolve(forestPage([root('new', [summary('new')])]))
    await Promise.all([pending, append])
    expect(count).toBe(2)
    expect(h.snap().canvasRoots[0]?.id).toBe('new')
  })
  for (const first of ['forest', 'detail'])
    test(`authentication replays terminal event 11 between detail 10 and forest 12 (${first} first)`, async () => {
      const forest = deferred<ForestPage>()
      const detail = deferred<InteractionDetail>()
      const running = { ...detailFor('i1', 10), runs: [{ ...eventRun([10]), status: 'running', finished_at: null }] }
      let restoring = false
      const h = harness({
        forest: () => (restoring ? forest.promise : Promise.resolve(forestPage([], { snapshot_sequence: 9 }))),
        interaction: () => (restoring ? detail.promise : Promise.resolve(running)),
        interactionEvents: () => Promise.resolve({ runs: [eventRun([11])], snapshot_sequence: 11, next_cursor: null }),
      })
      await h.controller.start()
      await h.controller.selectInteraction(summary('i1'))
      restoring = true
      const recovery = h.controller.refreshAuthentication(Promise.resolve(true))
      const latest = forestPage([root('root1', [summary('i1', { last_event_sequence: 11 })])], {
        snapshot_sequence: 12,
      })
      if (first === 'forest') forest.resolve(latest)
      else detail.resolve(running)
      await h.advance(0)
      expect(h.subscription.starts).toEqual([9])
      if (first === 'forest') detail.resolve(running)
      else forest.resolve(latest)
      await recovery
      expect(h.subscription.starts).toEqual([9, 10])
      await h.emit(streamEvent(11, 'i1', 999_500))
      expect(h.snap().interactionDetail?.runs[0].status).toBe('completed')
      expect(h.snap().interactionDetail?.snapshot_sequence).toBe(11)
      h.controller.dispose()
    })

  test('reset replays from the oldest active snapshot', async () => {
    const h = harness({
      forest: () => Promise.resolve(forestPage([], { snapshot_sequence: 12 })),
      interaction: () => Promise.resolve(detailFor('i1', 11)),
      clientErrors: () => Promise.resolve({ items: [], total: 0, next_cursor: null, snapshot_sequence: 9 }),
    })
    await h.controller.start()
    await h.controller.selectInteraction(summary('i1'))
    await h.emit({ type: 'reset_required', snapshot_sequence: 8 })
    expect(h.subscription.setCursorCalls.at(-1)).toBe(11)
    await h.controller.tabChanged('client-errors')
    await h.emit({ type: 'reset_required', snapshot_sequence: 8 })
    expect(h.subscription.setCursorCalls.at(-1)).toBe(9)
  })
  test('only a current denial can clear a workspace', async () => {
    const old = deferred<InteractionDetail>()
    const denied = Object.assign(new Error('denied'), { status: 403 })
    const h = harness({
      interaction: (id) =>
        id === 'old' ? old.promise : id === 'new' ? Promise.resolve(detailFor(id)) : Promise.reject(denied),
    })
    await h.controller.start()
    const pending = h.controller.selectInteraction(summary('old'))
    await h.controller.selectInteraction(summary('new'))
    old.reject(denied)
    await pending
    expect(h.snap().interactionDetail?.interaction.id).toBe('new')
    await h.controller.selectInteraction(summary('forbidden'))
    expect(h.snap().interactionDetail).toBeUndefined()
    expect(h.snap().canvasRoots).toEqual([])
    expect(h.subscription.closed).toBe(true)
  })
  test('authentication clears displayed details and stops old live deliveries', async () => {
    const h = harness()
    await h.controller.start()
    await h.controller.selectInteraction(summary('i1'))
    expect(h.snap().interactionDetail?.interaction.id).toBe('i1')
    await h.emit({ type: 'live_content', block: block('before', 'i1') })
    await h.controller.refreshAuthentication(Promise.resolve(false))
    expect(h.scopes[0]?.closed).toBe(true)
    h.emitLive(0, { type: 'live_content', block: block('after', 'i1') })
    expect(h.snap().interactionDetail).toBeUndefined()
    expect(h.snap().selectedLiveBlocks).toEqual([])
  })

  test('authentication separates old and new client and upstream queries, including queued appends', async () => {
    const oldClient = deferred<ClientErrorPage>()
    const oldUpstream = deferred<UpstreamErrorPage>()
    const renewal = deferred<boolean>()
    let clientCalls = 0
    let upstreamCalls = 0
    const clientPage = (id: string) => ({
      items: [clientErrorSummary(id)],
      total: 1,
      next_cursor: id,
      snapshot_sequence: 10,
    })
    const upstreamPage = (id: string) => ({
      items: [
        {
          ...clientErrorSummary(id),
          run_id: 'run',
          provider_id: null,
          provider_name: null,
          upstream_model: null,
          outcome: 'recovered' as const,
        },
      ],
      total: 1,
      next_cursor: id,
      snapshot_sequence: 10,
    })
    const h = harness({
      clientErrors: () => (++clientCalls === 1 ? oldClient.promise : Promise.resolve(clientPage('new-client'))),
      upstreamErrors: () =>
        ++upstreamCalls === 1 ? oldUpstream.promise : Promise.resolve(upstreamPage('new-upstream')),
    })
    await h.controller.start()
    const pending = [
      h.controller.loadClientErrors(),
      h.controller.loadClientErrors(false),
      h.controller.loadUpstreamErrors(),
    ]
    const recovery = h.controller.refreshAuthentication(renewal.promise)
    renewal.resolve(true)
    await recovery
    const fresh = [h.controller.loadClientErrors(), h.controller.loadUpstreamErrors()]
    expect([clientCalls, upstreamCalls]).toEqual([2, 2])
    await Promise.all(fresh)
    oldClient.resolve(clientPage('old-client'))
    oldUpstream.resolve(upstreamPage('old-upstream'))
    await Promise.all(pending)
    expect(h.snap().clientErrors.map((item) => item.id)).toEqual(['new-client'])
    expect(h.snap().upstreamErrors.map((item) => item.id)).toEqual(['new-upstream'])
    expect(h.snap().clientErrorCursor).toBe('new-client')
    expect(h.snap().upstreamErrorCursor).toBe('new-upstream')
    expect([clientCalls, upstreamCalls]).toEqual([2, 2])
    h.controller.dispose()
  })

  test('authentication removes visible errors and discards a delayed background replacement', async () => {
    const old = deferred<ClientErrorPage>()
    let calls = 0
    const h = harness({
      clientErrors: () =>
        ++calls === 2
          ? old.promise
          : Promise.resolve({
              items: [clientErrorSummary(calls === 1 ? 'previous' : 'authorized')],
              total: 1,
              next_cursor: null,
              snapshot_sequence: 10,
            }),
    })
    h.controller.restoreState({ activeTab: 'client-errors' })
    await h.controller.start()
    await h.emit(streamEvent(11, 'i1', 999_500))
    expect(calls).toBe(2)
    const recovery = h.controller.refreshAuthentication(Promise.resolve(true))
    expect(h.snap().clientErrors).toEqual([])
    await recovery
    old.resolve({ items: [clientErrorSummary('late')], total: 1, next_cursor: 'stale', snapshot_sequence: 99 })
    await h.advance(0)
    expect(h.snap().clientErrors.map((item) => item.id)).toEqual(['authorized'])
    expect(h.snap().clientErrorCursor).toBeNull()
    h.controller.dispose()
  })

  test('a delayed forest and append cannot replace or join the new identity page', async () => {
    const old = deferred<ForestPage>()
    const oldAppend = deferred<ForestPage>()
    let calls = 0
    const h = harness({
      forest: (query) => {
        if (query.cursor === 'old') return oldAppend.promise
        if (query.cursor === 'fresh') return Promise.resolve(forestPage([root('more', [summary('more')])]))
        if (++calls === 2) return old.promise
        const id = calls === 1 ? 'old' : 'fresh'
        return Promise.resolve(forestPage([root(id, [summary(id)])], { next_cursor: id }))
      },
    })
    await h.controller.start()
    const append = h.controller.loadNextRootBatch()
    const replace = h.controller.reloadForest()
    const renewal = deferred<boolean>()
    const recovery = h.controller.refreshAuthentication(renewal.promise)
    old.resolve(forestPage([root('stale', [summary('stale')])], { snapshot_sequence: 99 }))
    await replace
    expect(h.snap().canvasRoots).toEqual([])
    renewal.resolve(true)
    await recovery
    const fresh = h.controller.loadNextRootBatch()
    expect(fresh).not.toBe(append)
    oldAppend.resolve(forestPage([root('stale-more', [summary('stale-more')])]))
    await Promise.all([fresh, append])
    expect(h.snap().canvasRoots.map((item) => item.id)).toEqual(['fresh', 'more'])
    h.controller.dispose()
  })

  test('a second 401 takes over while the first authorized detail is pending', async () => {
    const first = deferred<InteractionDetail>()
    const started = deferred<void>()
    let calls = 0
    const h = harness({
      interaction: () => {
        if (++calls === 2) {
          started.resolve()
          return first.promise
        }
        return Promise.resolve({ ...detailFor('i1'), output_text: calls === 1 ? 'original' : 'latest' })
      },
    })
    await h.controller.start()
    await h.controller.selectInteraction(summary('i1'))
    const recovery = h.controller.refreshAuthentication(Promise.resolve(true))
    await started.promise
    await h.controller.refreshAuthentication(Promise.resolve(true))
    expect(h.snap().interactionDetail?.output_text).toBe('latest')
    first.resolve({ ...detailFor('i1', 90), output_text: 'stale' })
    await recovery
    expect(h.snap().interactionDetail?.output_text).toBe('latest')
    expect(h.scopes).toEqual([
      { id: 'i1', closed: true },
      { id: 'i1', closed: false },
    ])
    await h.emit({ type: 'live_content', block: block('latest', 'i1') })
    expect(h.snap().selectedLiveBlocks[0]?.block_id).toBe('latest')
    h.controller.dispose()
  })

  test('a pre-refresh detail cannot reopen live or replace the authorized snapshot', async () => {
    const old = deferred<InteractionDetail>()
    const renewal = deferred<boolean>()
    let calls = 0
    const h = harness({
      interaction: () => (++calls === 1 ? old.promise : Promise.resolve({ ...detailFor('i1'), output_text: 'fresh' })),
    })
    await h.controller.start()
    const pending = h.controller.selectInteraction(summary('i1'))
    const recovery = h.controller.refreshAuthentication(renewal.promise)
    old.resolve({ ...detailFor('i1', 90), output_text: 'stale' })
    await pending
    expect(h.snap().interactionDetail).toBeUndefined()
    expect(h.scopes).toEqual([{ id: 'i1', closed: true }])
    renewal.resolve(true)
    await recovery
    expect(h.snap().interactionDetail?.output_text).toBe('fresh')
    expect(h.scopes.at(-1)?.closed).toBe(false)
    h.controller.dispose()
  })

  for (const mode of ['older', 'incremental'])
    test(`401 during ${mode} events restores the selected detail and live from a clean snapshot`, async () => {
      const page = deferred<InteractionEventsPage>()
      let calls = 0
      const h = harness({
        interaction: () =>
          Promise.resolve({
            ...detailFor('i1', ++calls === 1 ? 10 : 12),
            older_events_cursor: 9,
            runs: [eventRun([calls === 1 ? 10 : 12])],
          }),
        interactionEvents: () => page.promise,
      })
      await h.controller.start()
      await h.controller.selectInteraction(summary('i1'))
      const pending = mode === 'older' ? h.controller.loadOlderEvents() : h.emit(streamEvent(11, 'i1', 999_500))
      await h.advance(0)
      expect(h.calls.some((c) => c.method === 'interactionEvents')).toBe(true)
      await h.controller.refreshAuthentication(Promise.resolve(true))
      page.resolve({ runs: [eventRun([3])], snapshot_sequence: 11, next_cursor: null })
      await pending
      await h.advance(0)
      expect(h.snap().interactionDetail?.runs[0].events.map((e) => e.sequence)).toEqual([12])
      expect(h.scopes).toEqual([
        { id: 'i1', closed: true },
        { id: 'i1', closed: false },
      ])
      await h.emit({ type: 'live_content', block: block('fresh', 'i1') })
      expect(h.snap().selectedLiveBlocks[0]?.block_id).toBe('fresh')
      h.controller.dispose()
    })

  test('selection change and disconnection evict cached text and live revisions', async () => {
    const h = harness()
    await h.controller.start()
    await h.controller.selectInteraction(summary('i1'))
    h.cached.add('preview')
    await h.emit({ type: 'live_content', block: block('old', 'i1') })
    h.disconnect()
    expect(h.cached.size).toBe(0)
    expect(h.snap().selectedLiveBlocks).toEqual([])
    h.cached.add('preview')
    await h.emit({ type: 'live_content', block: block('new', 'i1') })
    await h.controller.selectInteraction(summary('i2'))
    expect(h.cached.size).toBe(0)
    expect(h.snap().selectedLiveBlocks).toEqual([])
  })
})

describe('start and forest paging', () => {
  test('start loads the forest, opens the stream at the page snapshot, and publishes roots', async () => {
    const h = harness()
    await h.controller.start()
    expect(h.calls.map((c) => c.method)).toEqual(['forest'])
    expect(h.snap().canvasRoots.map((r) => r.id)).toEqual(['root1'])
    expect(h.snap().loading).toBe(false)
    expect(h.snap().liveWindow).toBe(true)
  })

  test('forest failure lands on loadError instead of throwing', async () => {
    const h = harness({ forest: () => Promise.reject(new Error('offline')) })
    await h.controller.start()
    expect(h.snap().loadError).toBeInstanceOf(Error)
    expect(h.snap().loading).toBe(false)
  })

  test('a fixed window advances by its full span only once the end is no longer in the future', async () => {
    const h = harness()
    await h.controller.start()
    await h.controller.applyRange(880_001, 940_001)
    await h.controller.changeWindow(-1)
    await h.controller.applyRange(940_001, 1_000_001)
    expect(h.snap().windowEnd).toBe(940_001)
    expect(h.calls.filter((call) => call.method === 'forest')).toHaveLength(2)
    await h.advance(1)
    await h.controller.changeWindow(-1)
    expect(h.snap().windowStart).toBe(940_001)
    expect(h.snap().windowEnd).toBe(1_000_001)
    expect(h.snap().liveWindow).toBe(false)
  })

  test('stale forest responses are discarded after a window change', async () => {
    const first = deferred<ForestPage>()
    const second = deferred<ForestPage>()
    let call = 0
    const h = harness({
      forest: () => {
        call += 1
        return call === 1 ? first.promise : second.promise
      },
    })
    const started = h.controller.start()
    // 窗口切换抬 rangeVersion；第一页迟到后不得覆盖第二页。
    const changed = h.controller.changeWindow(1)
    first.resolve(forestPage([root('stale', [summary('old')])]))
    second.resolve(forestPage([root('fresh', [summary('new')])]))
    await Promise.all([started, changed])
    expect(h.snap().canvasRoots.map((r) => r.id)).toEqual(['fresh'])
    expect(h.snap().liveWindow).toBe(false)
  })
})

describe('stream updates', () => {
  test('a known event newer than the summary refetches and reconciles its root', async () => {
    const h = harness({
      changes: () =>
        Promise.resolve({
          changes: [
            {
              root_id: 'root1',
              last_active_at: 999_500,
              interactions: [summary('i1', { last_event_sequence: 6, last_active_at: 999_500 })],
              removed_interaction_ids: [],
              removal_reason: null,
            },
          ],
          root_total: 1,
          reset_required: false,
          snapshot_sequence: 11,
        }),
    })
    await h.controller.start()
    await h.emit(streamEvent(6, 'i1', 999_500))
    expect(h.calls.filter((c) => c.method === 'changes')).toHaveLength(1)
    expect(h.snap().canvasRoots[0].interactions[0].last_event_sequence).toBe(6)
  })

  test('an event already covered by the loaded summary is skipped', async () => {
    const h = harness()
    await h.controller.start()
    await h.emit(streamEvent(3, 'i1', 999_500))
    expect(h.calls.filter((c) => c.method === 'changes')).toHaveLength(0)
  })

  test('reset_required clears live state, refetches, and advances the stream cursor', async () => {
    const h = harness()
    await h.controller.start()
    await h.controller.selectInteraction(summary('i1'))
    await h.emit({ type: 'live_gap', interaction_id: 'i1', run_id: 'r1', reason: 'missed' })
    expect(h.snap().liveGaps).toEqual(['i1'])
    await h.emit({ type: 'reset_required', snapshot_sequence: 10 })
    expect(h.snap().liveGaps).toEqual([])
    expect(h.snap().interactionDetail?.interaction.id).toBe('i1')
    expect(h.subscription.setCursorCalls).toEqual([10])
  })

  test('live_content is retained per interaction and only the selected one surfaces', async () => {
    const h = harness()
    await h.controller.start()
    // 无scope不接收正文；其它交互的块永不露面。
    await h.emit({ type: 'live_content', block: block('b1', 'i1') })
    await h.emit({ type: 'live_content', block: block('b0', 'other') })
    expect(h.snap().selectedLiveBlocks).toEqual([])
    await h.controller.selectInteraction(summary('i1'))
    await h.emit({ type: 'live_content', block: block('b2', 'i1') })
    expect(h.snap().selectedLiveBlocks.map((b) => b.block_id)).toEqual(['b2'])
  })

  test('follow batches first visible roots only, and remains paused after closing the latest inspector', async () => {
    let sequence = 10
    let changed: InteractionSummary[] = []
    const h = harness({
      forest: () =>
        Promise.resolve(
          forestPage([
            root(
              'root1',
              [summary('i1', { last_event_sequence: 5 }), summary('i2', { last_event_sequence: 5 })],
              999_000,
            ),
          ]),
        ),
      changes: () =>
        Promise.resolve({
          snapshot_sequence: sequence,
          root_total: 1,
          reset_required: false,
          changes: [
            {
              root_id: changed[0].root_id,
              last_active_at: 999_500,
              interactions: changed,
              removed_interaction_ids: [],
              removal_reason: null,
            },
          ],
        }),
    })
    const update = async (...interactions: InteractionSummary[]) => {
      sequence += 1
      changed = interactions.map((item) => ({ ...item, last_event_sequence: sequence }))
      await h.emit(streamEvent(sequence, interactions[0].id, 999_500))
    }
    await h.controller.start()

    // 状态等非预览变化只刷新卡片，不移动视口。
    await update(summary('i1', { status: 'running' }))
    expect(h.focusNodeCalls).toEqual([])
    await update(summary('i2', { output: content('answer') }))
    await update(summary('i1', { input: content('question') }))
    await update(summary('child', { parent_interaction_id: 'i1' }))
    await update(
      summary('failure', { root_id: 'failed', status: 'failed', failed_request: true, client_output_delivered: false }),
    )
    await h.advance(200)
    expect(h.focusNodeCalls).toEqual([])
    const added = summary('i3', { root_id: 'r3', started_at: 999_900 })
    await update(added)
    await h.advance(100)
    await update(summary('i4', { root_id: 'r4', started_at: 999_800 }))
    await h.advance(99)
    expect(h.focusNodeCalls).toEqual([])
    await h.advance(1)
    expect(h.focusNodeCalls).toEqual(['i3'])
    await update({ ...added, output: content('hello') })
    await h.advance(200)
    expect(h.focusNodeCalls).toEqual(['i3'])
    expect(h.snap().latestInteraction?.id).toBe('i3')
    expect(h.snap().canvasRoots.map(({ id }) => id)).toEqual(['root1', 'r4', 'r3'])
    await h.controller.selectInteraction(added)
    h.controller.closeInspector()
    expect(h.snap().followPaused).toBe(true)
    await update(summary('i5', { root_id: 'r5' }))
    await h.advance(200)
    expect(h.snap().hasNewActivity).toBe(true)
    expect(h.focusNodeCalls).toEqual(['i3'])
    h.controller.resumeFollow()
    expect(h.snap().followPaused).toBe(false)
    expect(h.snap().hasNewActivity).toBe(false)
    await update(summary('i6', { root_id: 'r6' }))
    h.controller.pauseFollow()
    await h.advance(200)
    expect(h.focusNodeCalls).toEqual(['i3'])
  })

  test('active navigation pauses follow and targets the waiting turn rather than the root', async () => {
    const h = harness()
    await h.controller.start()
    const turn = summary('turn-3', { root_id: 'root-b', parent_interaction_id: 'turn-2', status: 'waiting_client' })
    await h.controller.focusActive(turn)
    expect(h.focusNodeCalls).toEqual(['turn-3'])
    expect(h.snap().followPaused).toBe(true)
    expect(h.snap().selectedInteraction).toBeUndefined()
  })

  test('live_gap routes capacity gaps away from save-failure gaps', async () => {
    const h = harness()
    await h.controller.start()
    await h.controller.selectInteraction(summary('i1'))
    await h.emit({ type: 'live_gap', interaction_id: 'i1', run_id: 'r1', reason: 'live_capacity' })
    await h.emit({ type: 'live_gap', interaction_id: 'i2', run_id: 'r1', reason: 'missed' })
    expect(h.snap().liveCapacityGaps).toEqual(['i1'])
    expect(h.snap().liveGaps).toEqual([])
  })
})

describe('selection races', () => {
  test('clearing a hidden workspace invalidates detail and stream ownership', async () => {
    const detail = deferred<InteractionDetail>()
    const h = harness({ interaction: () => detail.promise })
    await h.controller.start()
    const pending = h.controller.selectInteraction(summary('i1'))
    h.controller.clearSensitive()
    detail.resolve(detailFor('i1'))
    await pending
    expect(h.snap().interactionDetail).toBeUndefined()
    expect(h.snap().canvasRoots).toEqual([])
    expect(h.subscription.closed).toBe(true)
    expect(h.scopes[0].closed).toBe(true)
  })
  test('scope snapshots sync directly and closed or superseded scopes cannot supply body', async () => {
    const h = harness()
    await h.controller.start()
    expect(h.scopes).toEqual([])
    await h.controller.selectInteraction(summary('i1', { status: 'running' }))
    const epoch = h.snap().liveContentEpoch
    await h.emit({ type: 'live_snapshot', blocks: [block('a', 'i1')] })
    expect(h.snap().liveContentEpoch).toBe(epoch + 1)
    await h.controller.selectInteraction(summary('i2'))
    expect(h.scopes[0].closed).toBe(true)
    h.emitLive(0, { type: 'live_content', block: block('late', 'i1') })
    expect(h.snap().selectedLiveBlocks).toEqual([])
    await h.emit({ type: 'live_content', block: block('b', 'i2', 2) })
    await h.emit({ type: 'live_content', block: block('b', 'i2', 1) })
    expect(h.snap().selectedLiveBlocks[0].revision).toBe(2)
    await h.emit({ type: 'live_finished', interaction_id: 'i2', run_id: 'r1' })
    const terminalEpoch = h.snap().liveTerminalEpoch
    await h.emit({ type: 'live_finished', interaction_id: 'i2', run_id: 'r1' })
    expect(h.snap().liveTerminalEpoch).toBe(terminalEpoch)
    await h.emit({ type: 'live_content', block: block('b', 'i2', 3) })
    expect(h.snap().selectedLiveActive).toBe(false)
    expect(h.snap().selectedLiveBlocks[0].block_id).toBe('b')
    h.controller.closeInspector()
    h.emitLive(1, { type: 'live_snapshot', blocks: [block('b', 'i2')] })
    expect(h.snap().selectedLiveBlocks).toEqual([])
    expect(h.scopes[1].closed).toBe(true)
    h.controller.dispose()
  })
  test('a stale selection response cannot overwrite the newer selection', async () => {
    const first = deferred<InteractionDetail>()
    const second = deferred<InteractionDetail>()
    const h = harness({ interaction: (id) => (id === 'i1' ? first.promise : second.promise) })
    await h.controller.start()
    const p1 = h.controller.selectInteraction(summary('i1'))
    const p2 = h.controller.selectInteraction(summary('i2'))
    first.resolve(detailFor('i1'))
    second.resolve(detailFor('i2'))
    await Promise.all([p1, p2])
    expect(h.snap().selectedInteraction?.id).toBe('i2')
    expect(h.snap().interactionDetail?.interaction.id).toBe('i2')
  })

  test('closing the inspector invalidates an in-flight selection', async () => {
    const pending = deferred<InteractionDetail>()
    const h = harness({ interaction: () => pending.promise })
    await h.controller.start()
    const p = h.controller.selectInteraction(summary('i1'))
    h.controller.closeInspector()
    pending.resolve(detailFor('i1'))
    await p
    expect(h.snap().selectedInteraction).toBeUndefined()
    expect(h.snap().interactionDetail).toBeUndefined()
  })
})

describe('selected detail catch-up', () => {
  test('a notification beyond the detail snapshot still catches up from that snapshot', async () => {
    const h = harness({
      interactionEvents: () =>
        Promise.resolve({ runs: [eventRun([11, 12])], snapshot_sequence: 12, next_cursor: null }),
    })
    await h.controller.start()
    await h.controller.selectInteraction(summary('i1'))
    await h.emit(streamEvent(12, 'i1', 999_500))
    expect(h.snap().interactionDetail?.runs[0].events.map((event) => event.sequence)).toEqual([11, 12])
    expect(h.snap().interactionDetail?.snapshot_sequence).toBe(12)
    h.controller.dispose()
  })

  test('a notification arriving while the detail is loading is caught up after it lands', async () => {
    const detail = deferred<InteractionDetail>()
    const h = harness({
      interaction: () => detail.promise,
      interactionEvents: () =>
        Promise.resolve({ runs: [eventRun([11, 12])], snapshot_sequence: 12, next_cursor: null }),
    })
    await h.controller.start()
    const selection = h.controller.selectInteraction(summary('i1'))
    await h.emit(streamEvent(12, 'i1', 999_500))
    detail.resolve(detailFor('i1', 10))
    await selection
    expect(h.snap().interactionDetail?.runs[0].events.map((event) => event.sequence)).toEqual([11, 12])
    h.controller.dispose()
  })

  test('a deep link catches notifications received before its snapshot response', async () => {
    const detail = deferred<InteractionDetail>()
    const h = harness({
      interaction: () => detail.promise,
      interactionEvents: () =>
        Promise.resolve({ runs: [eventRun([11, 12])], snapshot_sequence: 12, next_cursor: null }),
    })
    await h.controller.start()
    const selection = h.controller.deepLinkInteraction('i1')
    await h.emit(streamEvent(12, 'i1', 999_500))
    detail.resolve(detailFor('i1', 10))
    await selection
    expect(h.snap().selectedInteraction?.id).toBe('i1')
    expect(h.snap().interactionDetail?.runs[0].events.map((event) => event.sequence)).toEqual([11, 12])
    h.controller.dispose()
  })

  test('reset during a pending deep link keeps its target and rejects the old snapshot', async () => {
    const pending = deferred<InteractionDetail>()
    let details = 0
    let forests = 0
    const h = harness({
      forest: () =>
        Promise.resolve(forestPage([root('root1', [summary('i1')])], { snapshot_sequence: ++forests === 1 ? 20 : 0 })),
      interaction: () => (++details === 1 ? pending.promise : Promise.resolve(detailFor('i1', 0))),
    })
    await h.controller.start()
    const selection = h.controller.deepLinkInteraction('i1')
    await h.emit({ type: 'reset_required', snapshot_sequence: 0 })
    pending.resolve({ ...detailFor('i1', 20), runs: [eventRun([20])] })
    await selection
    expect(h.snap().selectedInteraction?.id).toBe('i1')
    expect(h.snap().interactionDetail?.snapshot_sequence).toBe(0)
    expect(h.snap().interactionDetail?.runs).toEqual([])
    h.controller.dispose()
  })
})

describe('canvas derivations', () => {
  test('canvas epoch changes only with an accepted replacement, including unchanged topology', async () => {
    const page = forestPage([root('r', [summary('old')])])
    let next = deferred<ForestPage>()
    const h = harness({ forest: () => next.promise })
    next.resolve(page)
    await h.controller.start()
    for (const reload of [
      () => h.controller.changeWindow(1),
      () => h.controller.refreshAnchor(),
      () => h.controller.applyFilters({ modelFilter: 'Code' }),
      () => h.controller.applyFilters({ modelFilter: 'all' }),
      () => h.controller.refreshData(),
    ]) {
      const epoch = h.snap().canvasEpoch
      next = deferred<ForestPage>()
      const pending = reload()
      expect(h.snap().canvasEpoch).toBe(epoch)
      next.resolve(page)
      await pending
      expect(h.snap().canvasEpoch).toBe(epoch + 1)
    }
    h.controller.dispose()
  })

  test('canvas filtering excludes root thresholds and error-only filters across tabs', async () => {
    const h = harness()
    await h.controller.start()
    expect(h.snap().canvasFiltering).toBe(false)
    await h.controller.applyFilters({ minRunStop: 0 })
    await h.controller.tabChanged('client-errors')
    await h.controller.applyFilters({ clientErrorTypeFilter: 'rejected' })
    expect(h.snap().activeFilterCount).toBe(1)
    expect(h.snap().canvasFiltering).toBe(false)
    await h.controller.tabChanged('interactions')
    for (const key of [
      'providerFilter',
      'workerFilter',
      'modelFilter',
      'apiKeyFilter',
      'projectFilter',
      'statusFilter',
    ]) {
      await h.controller.applyFilters({ [key]: 'value' })
      expect(h.snap().canvasFiltering).toBe(true)
      await h.controller.applyFilters({ [key]: 'all' })
      expect(h.snap().canvasFiltering).toBe(false)
    }
    h.controller.dispose()
  })
  test('latest interaction prefers a running chain over a newer finished one', async () => {
    const h = harness({
      forest: () =>
        Promise.resolve(
          forestPage([
            root('root1', [
              summary('running', { status: 'running', last_active_at: 500 }),
              summary('finished', { last_active_at: 900 }),
            ]),
          ]),
        ),
    })
    await h.controller.start()
    expect(h.snap().latestInteraction?.id).toBe('running')
    h.controller.dispose()
  })

  test('latest interaction keeps the first member when activity timestamps tie', async () => {
    const h = harness({
      forest: () =>
        Promise.resolve(
          forestPage([
            root('root1', [summary('first', { last_active_at: 900 }), summary('second', { last_active_at: 900 })]),
          ]),
        ),
    })
    await h.controller.start()
    expect(h.snap().latestInteraction?.id).toBe('first')
    h.controller.dispose()
  })
})

describe('bounded refresh orchestration', () => {
  const changePage = (sequence: number, text: string): RootChangesPage => ({
    snapshot_sequence: sequence,
    root_total: 1,
    reset_required: false,
    changes: [
      {
        root_id: 'root1',
        last_active_at: 999_500,
        interactions: [summary('i1', { last_event_sequence: sequence, output: content(text) })],
        removed_interaction_ids: [],
        removal_reason: null,
      },
    ],
  })

  test('delta updates keep loaded root and sibling positions while new members append', async () => {
    const h = harness({
      forest: () =>
        Promise.resolve(
          forestPage([
            root('root1', [summary('first'), summary('i1'), summary('last')], 999_500),
            root('root2', [summary('other', { root_id: 'root2' })], 999_500),
          ]),
        ),
      changes: () =>
        Promise.resolve({
          ...changePage(11, 'updated'),
          root_total: 2,
          changes: [
            {
              ...changePage(11, 'updated').changes[0],
              interactions: [
                summary('new', { last_event_sequence: 11 }),
                summary('i1', { last_event_sequence: 11, output: content('updated') }),
              ],
            },
          ],
        }),
    })
    await h.controller.start()
    await h.emit(streamEvent(11, 'i1', 999_500))
    expect(h.snap().canvasRoots.map((root) => root.id)).toEqual(['root1', 'root2'])
    expect(h.snap().canvasRoots[0].interactions.map((item) => item.id)).toEqual(['first', 'i1', 'last', 'new'])
    expect(h.snap().canvasRoots[0].interactions[1].output).toEqual(content('updated'))
    h.controller.dispose()
  })

  test('continuous same-root notifications share the first fixed deadline', async () => {
    let requestedAt = 0
    const h = harness({
      changes: () => {
        requestedAt = h.now()
        return Promise.resolve(changePage(15, 'latest'))
      },
    })
    await h.controller.start()
    const startedAt = h.now()
    await h.emit(streamEvent(11, 'i1', 999_500, 'model_thinking'))
    await h.advance(60)
    await h.emit(streamEvent(12, 'sibling', 999_500, 'platform_tool_finished'))
    await h.advance(39)
    expect(h.calls.filter((call) => call.method === 'changes')).toHaveLength(0)
    await h.emit(streamEvent(15, 'i1', 999_500, 'model_thinking'))
    await h.advance(1)
    expect(h.calls.filter((call) => call.method === 'changes')).toHaveLength(1)
    expect(h.snap().canvasRoots[0].interactions[0].output).toEqual(content('latest'))
    expect(requestedAt - startedAt).toBe(100)
    console.log(`frontend_merge_wait_ms=${requestedAt - startedAt}`)
    h.controller.dispose()
  })

  test('reset completion waits for authoritative queries and failed rebuild exposes recovery without losing detail', async () => {
    const pending = deferred<ForestPage>()
    let forestCalls = 0
    const h = harness({
      forest: () =>
        ++forestCalls === 1 ? Promise.resolve(forestPage([root('root1', [summary('i1')], 999_500)])) : pending.promise,
    })
    await h.controller.start()
    await h.controller.selectInteraction(summary('i1'))
    let completed = false
    const reset = h.emit({ type: 'reset_required', snapshot_sequence: 11 }).then(
      () => {
        completed = true
      },
      (error) => {
        completed = true
        throw error
      },
    )
    await Promise.resolve()
    expect(completed).toBe(false)
    expect(h.subscription.setCursorCalls).toEqual([])
    pending.reject(new Error('snapshot unavailable'))
    const error: unknown = await reset.catch((reason: unknown) => reason)
    expect(error).toBeInstanceOf(Error)
    expect((error as Error).message).toBe('snapshot unavailable')
    expect(h.snap().interactionDetail?.interaction.id).toBe('i1')
    expect(h.snap().canvasRoots[0].interactions[0].id).toBe('i1')
    expect(h.snap().loadError).toBeInstanceOf(Error)
    expect(h.subscription.setCursorCalls).toEqual([])
    h.controller.dispose()
  })

  test('reset accepts a cleared forest watermark instead of retaining ghost roots', async () => {
    let calls = 0
    const stale = deferred<RootChangesPage>()
    const h = harness({
      changes: () => stale.promise,
      forest: () =>
        Promise.resolve(
          ++calls === 1
            ? forestPage([root('root1', [summary('i1', { last_event_sequence: 20 })], 999_500)], {
                snapshot_sequence: 20,
              })
            : forestPage([], { snapshot_sequence: 0 }),
        ),
    })
    await h.controller.start()
    await h.emit(streamEvent(21, 'i1', 999_500))
    await h.controller.refreshData()
    stale.resolve(changePage(21, 'deleted stale body'))
    await h.advance(0)
    expect(h.snap().canvasRoots).toEqual([])
    expect(h.snap().rootTotal).toBe(0)
    expect(h.subscription.setCursorCalls).toEqual([0])
    h.controller.dispose()
  })

  test('boundary notifications during an external rebuild stay pending without restarting recovery', async () => {
    const rebuild = deferred<ForestPage>()
    let forests = 0
    const initial = forestPage([root('root1', [summary('i1', { last_event_sequence: 20 })], 999_500)], {
      snapshot_sequence: 20,
    })
    const h = harness({
      forest: () => (++forests === 1 ? Promise.resolve(initial) : rebuild.promise),
      changes: () => Promise.resolve(changePage(23, 'latest after recovery')),
    })
    await h.controller.start()
    const recovery = h.controller.refreshData()
    await h.emit(streamEvent(21, 'i1', 999_501))
    await h.advance(100)
    await h.emit(streamEvent(22, 'i1', 999_502))
    await h.advance(100)
    await h.emit(streamEvent(23, 'i1', 999_503))
    expect(forests).toBe(2)
    expect(h.calls.filter((call) => call.method === 'changes')).toHaveLength(0)
    rebuild.resolve(initial)
    await recovery
    await h.advance(0)
    expect(forests).toBe(2)
    expect(h.calls.filter((call) => call.method === 'changes')).toHaveLength(1)
    expect(h.snap().canvasRoots[0].interactions[0].output).toEqual(content('latest after recovery'))
    h.controller.dispose()
  })

  test('lower-watermark reset rebuilds a surviving selection and replaces its body scope', async () => {
    let forestCalls = 0
    let detailCalls = 0
    const h = harness({
      forest: () =>
        Promise.resolve(
          forestPage([root('root1', [summary('i1')], 999_500)], { snapshot_sequence: ++forestCalls === 1 ? 20 : 0 }),
        ),
      interaction: () => Promise.resolve(detailFor('i1', ++detailCalls === 1 ? 20 : 0)),
    })
    await h.controller.start()
    await h.controller.selectInteraction(summary('i1'))
    await h.emit({ type: 'live_content', block: block('old-body', 'i1') })
    await h.emit({ type: 'reset_required', snapshot_sequence: 0 })
    expect(h.snap().interactionDetail?.snapshot_sequence).toBe(0)
    expect(h.scopes.map((scope) => scope.closed)).toEqual([true, false])
    await h.emit({ type: 'live_snapshot', blocks: [] })
    expect(h.snap().selectedLiveBlocks).toEqual([])
    h.controller.dispose()
  })

  test('reset detail HTTP 503 retains readable data and inspector retry rebuilds the complete scope', async () => {
    let details = 0
    const unavailable = Object.assign(new Error('detail unavailable'), { status: 503 })
    const h = harness({
      interaction: () =>
        ++details === 2 ? Promise.reject(unavailable) : Promise.resolve(detailFor('i1', details === 1 ? 20 : 0)),
    })
    await h.controller.start()
    await h.controller.selectInteraction(summary('i1'))
    const error: unknown = await h
      .emit({ type: 'reset_required', snapshot_sequence: 0 })
      .catch((reason: unknown) => reason)
    expect(error).toBe(unavailable)
    expect(h.snap().detailError).toBe(unavailable)
    expect(h.snap().interactionDetail?.snapshot_sequence).toBe(20)
    expect(h.scopes.map((scope) => scope.closed)).toEqual([true])
    expect(h.subscription.setCursorCalls).toEqual([])
    await h.controller.refreshSelectedDetail()
    expect(h.snap().detailError).toBeUndefined()
    expect(h.snap().loadError).toBeUndefined()
    expect(h.snap().interactionDetail?.snapshot_sequence).toBe(0)
    expect(h.scopes.map((scope) => scope.closed)).toEqual([true, false])
    expect(h.subscription.setCursorCalls).toEqual([0])
    h.controller.dispose()
  })

  test('reset failure-detail errors retain diagnostics and the same inspector retry restores them', async () => {
    let details = 0
    const unavailable = Object.assign(new Error('failure diagnostics unavailable'), { status: 503 })
    const h = harness({
      clientError: () => (++details === 2 ? Promise.reject(unavailable) : Promise.resolve(clientErrorDetail('f1'))),
    })
    await h.controller.start()
    await h.controller.selectClientError(clientErrorSummary('f1'))
    const error: unknown = await h
      .emit({ type: 'reset_required', snapshot_sequence: 0 })
      .catch((reason: unknown) => reason)
    expect(error).toBe(unavailable)
    expect(h.snap().clientErrorDetailError).toBe(unavailable)
    expect(h.snap().clientErrorDetail?.request.id).toBe('f1')
    expect(h.subscription.setCursorCalls).toEqual([])
    await h.controller.refreshSelectedDetail()
    expect(h.snap().clientErrorDetailError).toBeUndefined()
    expect(h.snap().loadError).toBeUndefined()
    expect(h.snap().clientErrorDetail?.request.id).toBe('f1')
    expect(h.subscription.setCursorCalls).toEqual([0])
    h.controller.dispose()
  })

  test('refreshData after switching away from client-errors clears stale hidden rows and retires 404 error selection', async () => {
    const missing = Object.assign(new Error('not found'), { status: 404 })
    let details = 0
    const h = harness({
      clientErrors: () =>
        Promise.resolve({ items: [clientErrorSummary('f1')], total: 1, next_cursor: null, snapshot_sequence: 10 }),
      clientError: () => (++details === 1 ? Promise.resolve(clientErrorDetail('f1')) : Promise.reject(missing)),
    })
    await h.controller.start()
    await h.controller.tabChanged('client-errors')
    expect(h.snap().clientErrors.map((item) => item.id)).toEqual(['f1'])
    await h.controller.selectClientError(clientErrorSummary('f1'))
    await h.controller.tabChanged('interactions')
    expect(h.snap().clientErrors.map((item) => item.id)).toEqual(['f1'])
    await h.controller.refreshData()
    expect(h.snap().clientErrors).toEqual([])
    expect(h.snap().selectedClientError).toBeUndefined()
    expect(h.snap().loadError).toBeUndefined()
    h.controller.dispose()
  })

  test('a live root that advances beyond the client clock while querying remains visible', async () => {
    const pending = deferred<RootChangesPage>()
    const h = harness({ changes: () => pending.promise })
    await h.controller.start()
    await h.emit(streamEvent(11, 'i1', 999_500))
    await h.advance(50)
    pending.resolve({
      ...changePage(11, 'server-ahead final'),
      changes: [
        {
          ...changePage(11, 'server-ahead final').changes[0],
          last_active_at: 1_050_000,
          interactions: [
            summary('i1', {
              last_active_at: 1_050_000,
              last_event_sequence: 11,
              output: content('server-ahead final'),
            }),
          ],
        },
      ],
    })
    await h.advance(0)
    expect(h.snap().canvasRoots[0].last_active_at).toBeGreaterThan(h.snap().windowEnd)
    expect(h.snap().canvasRoots[0].interactions[0].output).toEqual(content('server-ahead final'))
    expect(h.snap().migratedRoots.size).toBe(0)
    h.controller.dispose()
  })

  test('a reset detail HTTP 404 retires deleted selection and stops its body scope', async () => {
    let interactions = 0
    let forestCalls = 0
    const h = harness({
      forest: () =>
        Promise.resolve(
          ++forestCalls === 1
            ? forestPage([root('root1', [summary('i1')], 999_500)])
            : forestPage([], { snapshot_sequence: 11 }),
        ),
      interaction: () =>
        ++interactions === 1
          ? Promise.resolve(detailFor('i1'))
          : Promise.reject(Object.assign(new Error('not found'), { status: 404 })),
    })
    await h.controller.start()
    await h.controller.selectInteraction(summary('i1'))
    await h.emit({ type: 'live_content', block: block('deleted-body', 'i1') })
    await h.emit({ type: 'reset_required', snapshot_sequence: 11 })
    expect(h.snap().selectedInteraction).toBeUndefined()
    expect(h.snap().interactionDetail).toBeUndefined()
    expect(h.snap().selectedLiveBlocks).toEqual([])
    expect(h.snap().canvasRoots).toEqual([])
    expect(h.scopes.every((scope) => scope.closed)).toBe(true)
    expect(h.subscription.setCursorCalls).toEqual([11])
    h.controller.dispose()
  })

  test('filter removal keeps readable selection but deleted root closes the inspector', async () => {
    let calls = 0
    const h = harness({
      interactionEvents: () => Promise.resolve({ runs: [], snapshot_sequence: 100, next_cursor: null }),
      changes: () =>
        Promise.resolve({
          snapshot_sequence: 11 + calls++,
          root_total: 0,
          reset_required: false,
          changes: [
            {
              root_id: 'root1',
              last_active_at: 999_500,
              interactions: [],
              removed_interaction_ids: ['i1'],
              removal_reason: calls === 1 ? 'filter' : 'deleted',
            },
          ],
        }),
    })
    await h.controller.start()
    await h.controller.selectInteraction(summary('i1'))
    await h.emit(streamEvent(11, 'i1', 999_500))
    expect(h.snap().canvasRoots).toEqual([])
    expect(h.snap().interactionDetail?.interaction.id).toBe('i1')
    expect(h.scopes[0].closed).toBe(false)
    await h.emit(streamEvent(12, 'i1', 999_500))
    expect(h.snap().interactionDetail).toBeUndefined()
    expect(h.snap().selectedInteraction).toBeUndefined()
    expect(h.scopes[0].closed).toBe(true)
    h.controller.dispose()
  })

  test('selected incremental pagination fixes its upper bound and retains new in-flight notifications', async () => {
    const page = deferred<InteractionEventsPage>()
    let calls = 0
    const h = harness({
      interaction: () => Promise.resolve({ ...detailFor('i1'), runs: [eventRun([10])] }),
      interactionEvents: (_id, query) => {
        calls += 1
        if (calls === 1) return page.promise
        if (query.through_sequence === 12)
          return Promise.resolve({ runs: [eventRun([12])], snapshot_sequence: 12, next_cursor: null })
        return Promise.resolve({ runs: [eventRun([13])], snapshot_sequence: 13, next_cursor: null })
      },
    })
    await h.controller.start()
    await h.controller.selectInteraction(summary('i1'))
    await h.emit(streamEvent(11, 'i1', 999_500))
    await h.emit(streamEvent(13, 'i1', 999_500))
    page.resolve({ runs: [eventRun([11])], snapshot_sequence: 12, next_cursor: 11 })
    await h.advance(0)
    expect(h.snap().interactionDetail?.runs[0].events.map((event) => event.sequence)).toEqual([10, 11, 12])
    expect(h.snap().interactionDetail?.snapshot_sequence).toBe(12)
    await h.advance(100)
    expect(h.snap().interactionDetail?.runs[0].events.map((event) => event.sequence)).toEqual([10, 11, 12, 13])
    expect(h.snap().interactionDetail?.snapshot_sequence).toBe(13)
    h.controller.dispose()
  })

  test('a boundary flushes immediately but an in-flight response clears only covered notifications', async () => {
    const first = deferred<RootChangesPage>()
    const second = deferred<RootChangesPage>()
    let calls = 0
    const h = harness({ changes: () => (++calls === 1 ? first.promise : second.promise) })
    await h.controller.start()
    await h.emit(streamEvent(11, 'i1', 999_500))
    await h.emit(streamEvent(12, 'i1', 999_501))
    expect(calls).toBe(1)
    first.resolve(changePage(11, 'partial'))
    await h.advance(0)
    expect(h.snap().canvasRoots[0].interactions[0].output).toEqual(content('partial'))
    await h.advance(100)
    expect(calls).toBe(2)
    second.resolve(changePage(12, 'final'))
    await h.advance(0)
    expect(h.snap().canvasRoots[0].interactions[0].output).toEqual(content('final'))
    h.controller.dispose()
  })

  test('failed refresh preserves usable summaries and recover action covers pending notifications', async () => {
    let calls = 0
    const h = harness({
      changes: () =>
        ++calls === 1 ? Promise.reject(new Error('offline')) : Promise.resolve(changePage(12, 'recovered')),
    })
    await h.controller.start()
    await h.emit(streamEvent(12, 'i1', 999_500))
    expect(h.snap().loadError).toBeInstanceOf(Error)
    expect(h.snap().canvasRoots[0].interactions[0].last_event_sequence).toBe(5)
    await h.controller.reloadForest()
    await h.advance(0)
    expect(h.snap().loadError).toBeUndefined()
    expect(h.snap().canvasRoots[0].interactions[0].output).toEqual(content('recovered'))
    h.controller.dispose()
  })

  test('late delta from a former filter epoch cannot restore its members', async () => {
    const pending = deferred<RootChangesPage>()
    let forestCalls = 0
    const h = harness({
      changes: () => pending.promise,
      forest: () =>
        Promise.resolve(++forestCalls === 1 ? forestPage([root('root1', [summary('i1')], 999_500)]) : forestPage([])),
    })
    await h.controller.start()
    await h.emit(streamEvent(11, 'i1', 999_500))
    await h.controller.applyFilters({ providerFilter: 'new' })
    pending.resolve(changePage(11, 'stale'))
    await h.advance(0)
    expect(h.snap().canvasRoots).toEqual([])
    h.controller.dispose()
  })

  test('delta keeps unchanged context and honors changed matched flags and explicit filter removal', async () => {
    let calls = 0
    const h = harness({
      forest: () =>
        Promise.resolve(
          forestPage([
            root(
              'root1',
              [summary('i1'), summary('sibling', { matched: false }), summary('context', { matched: false })],
              999_500,
            ),
          ]),
        ),
      changes: () =>
        Promise.resolve(
          ++calls === 1
            ? {
                ...changePage(11, 'new'),
                changes: [
                  {
                    ...changePage(11, 'new').changes[0],
                    interactions: [
                      summary('i1', { matched: false, last_event_sequence: 11 }),
                      summary('sibling', { matched: true }),
                    ],
                  },
                ],
              }
            : {
                ...changePage(12, ''),
                root_total: 0,
                changes: [
                  {
                    root_id: 'root1',
                    last_active_at: 999_500,
                    interactions: [],
                    removed_interaction_ids: ['i1', 'sibling', 'context'],
                    removal_reason: 'filter',
                  },
                ],
              },
        ),
    })
    await h.controller.start()
    await h.emit(streamEvent(11, 'i1', 999_500))
    expect(h.snap().canvasRoots[0].interactions.map((item) => [item.id, item.matched])).toEqual([
      ['i1', false],
      ['sibling', true],
      ['context', false],
    ])
    await h.emit(streamEvent(12, 'i1', 999_500))
    expect(h.snap().canvasRoots).toEqual([])
    expect(h.snap().rootTotal).toBe(0)
    h.controller.dispose()
  })

  test('historical window removal preserves the loaded root until physical deletion', async () => {
    let calls = 0
    const h = harness({
      changes: () =>
        Promise.resolve({
          snapshot_sequence: ++calls + 10,
          root_total: 0,
          reset_required: false,
          changes: [
            {
              root_id: 'root1',
              last_active_at: 999_500,
              interactions:
                calls === 1 ? [summary('i1', { last_event_sequence: 11, output: content('migrated final') })] : [],
              removed_interaction_ids: calls === 1 ? [] : ['i1'],
              removal_reason: calls === 1 ? 'window' : 'deleted',
            },
          ],
        }),
    })
    await h.controller.start()
    await h.controller.changeWindow(1)
    await h.emit(streamEvent(11, 'i1', 999_500))
    expect(h.snap().canvasRoots[0].interactions.map((item) => item.id)).toEqual(['i1'])
    expect(h.snap().canvasRoots[0].interactions[0].output).toEqual(content('migrated final'))
    expect(h.snap().migratedRoots.has('root1')).toBe(true)
    await h.emit(streamEvent(12, 'i1', 999_500))
    expect(h.snap().canvasRoots).toEqual([])
    h.controller.dispose()
  })

  test('filter changes invalidate the error count even when old rows remain during a failed replacement', async () => {
    const replacement = deferred<ClientErrorPage>()
    const h = harness({
      clientErrors: (query) =>
        query.model
          ? replacement.promise
          : Promise.resolve({
              items: [clientErrorSummary('old')],
              total: 42,
              next_cursor: 'more',
              snapshot_sequence: 10,
            }),
    })
    await h.controller.start()
    await h.controller.tabChanged('client-errors')
    expect(h.snap().clientErrorTotal).toBe(42)
    const pending = h.controller.applyFilters({ modelFilter: 'new' })
    expect(h.snap().clientErrorTotal).toBe(0)
    expect(h.snap().clientErrorCursor).toBeUndefined()
    replacement.reject(new Error('list unavailable'))
    await pending
    expect(h.snap().clientErrorError).toBeDefined()
    expect(h.snap().clientErrorTotal).toBe(0)
    h.controller.dispose()
  })

  test('failures tab merges terminal notifications without querying hidden canvas roots', async () => {
    const first = deferred<import('../src/lib/types/observation').ClientErrorPage>()
    let failures = 0
    const h = harness({
      clientErrors: () =>
        ++failures === 1
          ? Promise.resolve({ items: [], total: 0, next_cursor: null, snapshot_sequence: 10 })
          : failures === 2
            ? first.promise
            : Promise.resolve({
                items: [clientErrorSummary('failed')],
                total: 1,
                next_cursor: null,
                snapshot_sequence: 12,
              }),
    })
    await h.controller.start()
    await h.controller.tabChanged('client-errors')
    await h.emit(streamEvent(11, 'i1', 999_500))
    await h.emit(streamEvent(12, 'other', 999_500))
    expect(failures).toBe(2)
    expect(h.calls.filter((call) => call.method === 'changes')).toHaveLength(0)
    first.resolve({ items: [], total: 0, next_cursor: null, snapshot_sequence: 11 })
    await h.advance(0)
    await h.advance(100)
    expect(h.snap().clientErrors.map((item) => item.id)).toEqual(['failed'])
    expect(h.snap().clientErrorTotal).toBe(1)
    h.controller.dispose()
  })

  test('direct client error links follow new failures without loading the forest first', async () => {
    let first = true
    const h = harness({
      clientErrors: () => {
        const items = first ? [] : [clientErrorSummary('late-failure')]
        first = false
        return Promise.resolve({ items, total: items.length, next_cursor: null, snapshot_sequence: 10 + items.length })
      },
    })
    h.controller.restoreState({ activeTab: 'client-errors' })
    await h.controller.start()
    await h.emit(streamEvent(11, 'i1', 999_500))
    await h.advance(100)
    expect(h.snap().clientErrors.map((item) => item.id)).toEqual(['late-failure'])
    h.controller.dispose()
  })

  test('live failure refresh keeps visible rows without entering the loading state', async () => {
    const refresh = deferred<ClientErrorPage>()
    let failures = 0
    const h = harness({
      clientErrors: () =>
        ++failures === 1
          ? Promise.resolve({ items: [clientErrorSummary('old')], total: 1, next_cursor: null, snapshot_sequence: 10 })
          : refresh.promise,
    })
    await h.controller.start()
    await h.controller.tabChanged('client-errors')
    expect(h.snap().clientErrorLoading).toBe(false)
    await h.emit(streamEvent(11, 'i1', 999_500))
    expect(failures).toBe(2)
    expect(h.snap().clientErrorLoading).toBe(false)
    expect(h.snap().clientErrors.map((item) => item.id)).toEqual(['old'])
    refresh.resolve({
      items: [clientErrorSummary('new'), clientErrorSummary('old')],
      total: 2,
      next_cursor: null,
      snapshot_sequence: 11,
    })
    await h.advance(0)
    expect(h.snap().clientErrorLoading).toBe(false)
    expect(h.snap().clientErrors.map((item) => item.id)).toEqual(['new', 'old'])
    h.controller.dispose()
  })

  test('a failed live refresh keeps the error visible while the next refresh is in flight', async () => {
    const retry = deferred<ClientErrorPage>()
    let failures = 0
    const h = harness({
      clientErrors: () => {
        failures += 1
        if (failures === 2) return Promise.reject(new Error('offline'))
        if (failures === 3) return retry.promise
        return Promise.resolve({
          items: [clientErrorSummary('old')],
          total: 1,
          next_cursor: null,
          snapshot_sequence: 10,
        })
      },
    })
    await h.controller.start()
    await h.controller.tabChanged('client-errors')
    await h.emit(streamEvent(11, 'i1', 999_500))
    expect(h.snap().clientErrorError).toBeInstanceOf(Error)
    await h.emit(streamEvent(12, 'i1', 999_500))
    expect(failures).toBe(3)
    expect(h.snap().clientErrorError).toBeInstanceOf(Error)
    expect(h.snap().clientErrors.map((item) => item.id)).toEqual(['old'])
    retry.resolve({ items: [clientErrorSummary('new')], total: 1, next_cursor: null, snapshot_sequence: 12 })
    await h.advance(0)
    expect(h.snap().clientErrorError).toBeUndefined()
    expect(h.snap().clientErrors.map((item) => item.id)).toEqual(['new'])
    h.controller.dispose()
  })

  test('load-more clicked during a live refresh runs after it from the refreshed cursor', async () => {
    const refresh = deferred<ClientErrorPage>()
    let failures = 0
    const h = harness({
      clientErrors: (query) => {
        failures += 1
        if (failures === 2) return refresh.promise
        if (query.cursor === 'c3')
          return Promise.resolve({
            items: [clientErrorSummary('f3')],
            total: 3,
            next_cursor: null,
            snapshot_sequence: 100,
          })
        return Promise.resolve({
          items: [clientErrorSummary('f1')],
          total: 3,
          next_cursor: 'c2',
          snapshot_sequence: 100,
        })
      },
    })
    await h.controller.start()
    await h.controller.tabChanged('client-errors')
    await h.emit(streamEvent(11, 'i1', 999_500))
    const more = h.controller.loadClientErrors(false)
    expect(failures).toBe(2)
    expect(h.snap().clientErrorTotal).toBe(3)
    refresh.resolve({
      items: [clientErrorSummary('f0'), clientErrorSummary('f1')],
      total: 3,
      next_cursor: 'c3',
      snapshot_sequence: 100,
    })
    await more
    expect(h.snap().clientErrors.map((item) => item.id)).toEqual(['f0', 'f1', 'f3'])
    expect(h.snap().clientErrorCursor).toBeNull()
    expect(h.snap().clientErrorLoading).toBe(false)
    h.controller.dispose()
  })

  test('a live refresh arriving during load-more runs after it instead of being merged into it', async () => {
    const more = deferred<ClientErrorPage>()
    let failures = 0
    const h = harness({
      clientErrors: (query) => {
        failures += 1
        if (failures === 1)
          return Promise.resolve({
            items: [clientErrorSummary('f1')],
            total: 2,
            next_cursor: 'c2',
            snapshot_sequence: 10,
          })
        if (failures === 2) return more.promise
        expect(query.cursor).toBeUndefined()
        return Promise.resolve({
          items: [clientErrorSummary('fresh'), clientErrorSummary('f1'), clientErrorSummary('f2')],
          total: 3,
          next_cursor: null,
          snapshot_sequence: 100,
        })
      },
    })
    await h.controller.start()
    await h.controller.tabChanged('client-errors')
    const pending = h.controller.loadClientErrors(false)
    expect(h.snap().clientErrorTotal).toBe(2)
    await h.emit(streamEvent(11, 'i1', 999_500))
    expect(failures).toBe(2)
    more.resolve({ items: [clientErrorSummary('f2')], total: 2, next_cursor: null, snapshot_sequence: 10 })
    await pending
    for (let i = 0; i < 20; i += 1) await Promise.resolve()
    expect(failures).toBe(3)
    expect(h.snap().clientErrors.map((item) => item.id)).toEqual(['fresh', 'f1', 'f2'])
    h.controller.dispose()
  })

  test('live refresh re-queries every loaded row so earlier load-more pages survive', async () => {
    const rows = (from: number, count: number) =>
      Array.from({ length: count }, (_, index) => clientErrorSummary(`f${from + index}`))
    const limits: number[] = []
    const h = harness({
      clientErrors: (query) => {
        limits.push(query.limit ?? 30)
        return Promise.resolve(
          query.cursor === 'c2'
            ? { items: rows(30, 10), total: 40, next_cursor: null, snapshot_sequence: 100 }
            : {
                items: rows(0, Math.min(query.limit ?? 30, 40)),
                total: 40,
                next_cursor: (query.limit ?? 30) < 40 ? 'c2' : null,
                snapshot_sequence: 100,
              },
        )
      },
    })
    await h.controller.start()
    await h.controller.tabChanged('client-errors')
    await h.controller.loadClientErrors(false)
    expect(h.snap().clientErrors).toHaveLength(40)
    await h.emit(streamEvent(11, 'i1', 999_500))
    expect(limits).toEqual([30, 30, 40])
    expect(h.snap().clientErrors).toHaveLength(40)
    expect(h.snap().clientErrorCursor).toBeNull()
    h.controller.dispose()
  })
})

describe('live window clock', () => {
  test('advanceClock expires old roots locally without refocusing', async () => {
    const h = harness({ forest: () => Promise.resolve(forestPage([root('old', [summary('i1')], 500_000)])) })
    await h.controller.start()
    expect(h.calls.filter((c) => c.method === 'forest')).toHaveLength(1)
    h.setNow(1_200_000)
    h.controller.advanceClock()
    await Promise.resolve()
    await Promise.resolve()
    expect(h.calls.filter((c) => c.method === 'forest')).toHaveLength(1)
    expect(h.snap().canvasRoots).toEqual([])
    expect(h.snap().rootTotal).toBe(0)
    expect(h.focusLatestCalls).toHaveLength(1)
    expect(h.snap().windowStart).toBe(600_000)
  })

  test('advanceClock is a no-op outside the live window', async () => {
    const h = harness()
    await h.controller.start()
    await h.controller.changeWindow(1)
    h.controller.advanceClock()
    await Promise.resolve()
    expect(h.calls.filter((c) => c.method === 'forest')).toHaveLength(2)
  })
})

describe('failures paging', () => {
  test('replace resets the list and load-more appends through the cursor', async () => {
    const h = harness({
      clientErrors: (query) =>
        Promise.resolve(
          query.cursor === undefined
            ? { items: [clientErrorSummary('f1')], total: 2, next_cursor: 'c2', snapshot_sequence: 0 }
            : { items: [clientErrorSummary('f2')], total: 2, next_cursor: null, snapshot_sequence: 0 },
        ),
    })
    await h.controller.loadClientErrors()
    await h.controller.loadClientErrors(false)
    expect(h.snap().clientErrors.map((f) => f.id)).toEqual(['f1', 'f2'])
    expect(h.snap().clientErrorCursor).toBeNull()
    const queries = h.calls
      .filter((c) => c.method === 'clientErrors')
      .map((c) => c.args[0] as { cursor?: string; live_window?: boolean })
    expect(queries[0].cursor).toBeUndefined()
    expect(queries[0].live_window).toBe(true)
    expect(queries[1].cursor).toBe('c2')
    expect(queries[1].live_window).toBe(true)
  })

  test('stalled and failed pages keep the previous rows and cursor until retry succeeds', async () => {
    const requests: (string | undefined)[] = []
    const h = harness({
      clientErrors: ({ cursor }) => {
        requests.push(cursor)
        const page = (id: string, next_cursor: string | null) =>
          Promise.resolve({ items: [clientErrorSummary(id)], total: 2, snapshot_sequence: 10, next_cursor })
        if (!cursor) return page('a', 'next')
        if (requests.length === 2) return Promise.reject(new Error('page unavailable'))
        if (requests.length === 3) return page('b', cursor)
        if (requests.length === 4) return page('a', 'changed')
        return page('b', null)
      },
    })
    await h.controller.loadClientErrors()
    for (let attempt = 0; attempt < 3; attempt++) {
      await h.controller.loadClientErrors(false)
      expect(h.snap().clientErrorAppendFailed).toBe(true)
      expect(h.snap().clientErrorError).toBeUndefined()
      expect(h.snap().clientErrors.map((item) => item.id)).toEqual(['a'])
      expect(h.snap().clientErrorCursor).toBe('next')
    }
    await h.controller.loadClientErrors(false)
    expect(requests).toEqual([undefined, 'next', 'next', 'next', 'next'])
    expect(h.snap().clientErrorAppendFailed).toBe(false)
    expect(h.snap().clientErrors.map((item) => item.id)).toEqual(['a', 'b'])
    expect(h.snap().clientErrorCursor).toBeNull()
    h.controller.dispose()
  })

  test('error tabs send live_window=false when viewing a historical range', async () => {
    const h = harness()
    await h.controller.tabChanged('client-errors')
    await h.controller.applyRange(1_000, 61_000)
    await h.controller.tabChanged('upstream-errors')
    const clientQueries = h.calls
      .filter((c) => c.method === 'clientErrors')
      .map((c) => c.args[0] as { live_window?: boolean })
    const upstreamQueries = h.calls
      .filter((c) => c.method === 'upstreamErrors')
      .map((c) => c.args[0] as { live_window?: boolean })
    expect(clientQueries[0].live_window).toBe(true)
    expect(clientQueries.at(-1)?.live_window).toBe(false)
    expect(upstreamQueries.at(-1)?.live_window).toBe(false)
  })
})

describe('hidden failure reveal', () => {
  const hidden = () => summary('hidden', { failed_request: true, client_output_delivered: false, status: 'completed' })

  test('a failed-and-undelivered interaction stays off the canvas until revealed', async () => {
    const h = harness({ forest: () => Promise.resolve(forestPage([root('root1', [hidden()])])) })
    await h.controller.start()
    expect(h.snap().canvasRoots).toEqual([])
  })

  test('deep-linking reveals the hidden interaction and selects it', async () => {
    const h = harness({
      forest: () => Promise.resolve(forestPage([root('root1', [hidden()])])),
      interaction: (id) =>
        Promise.resolve({ ...detailFor(id), interaction: hidden(), root: root('root1', [hidden()]) }),
    })
    await h.controller.start()
    await h.controller.deepLinkInteraction('hidden')
    expect(h.snap().selectedInteraction?.id).toBe('hidden')
    expect(
      h
        .snap()
        .canvasRoots.flatMap((r) => r.interactions)
        .map((i) => i.id),
    ).toEqual(['hidden'])
    expect(h.snap().followPaused).toBe(true)
  })
})

describe('selected path', () => {
  test('walks confirmed ancestors through the shared parent-edge index', async () => {
    const chain = [
      summary('i1', { last_event_sequence: 5 }),
      summary('i2', { parent_interaction_id: 'i1', started_at: 2_000 }),
      summary('i3', { parent_interaction_id: 'i2', started_at: 3_000 }),
    ]
    const h = harness({
      forest: () => Promise.resolve(forestPage([root('root1', chain)])),
      // detail 响应须返回链内节点本身；默认 detailFor 的 summary 没有 parent，会截断路径。
      interaction: (id) =>
        Promise.resolve({ ...detailFor(id), interaction: chain.find((item) => item.id === id) ?? summary(id) }),
    })
    await h.controller.start()
    await h.controller.selectInteraction(chain[2])
    expect([...h.snap().selectedPath].sort()).toEqual(['i1', 'i2', 'i3'])
    await h.controller.selectInteraction(chain[0])
    expect([...h.snap().selectedPath]).toEqual(['i1'])
  })
})

describe('state capture and restore', () => {
  test('restores active tab, filters, and window before start and loads the active tab directly', async () => {
    let forestCalls = 0
    let clientErrorCalls = 0
    const first = harness({
      forest: () => {
        forestCalls += 1
        return Promise.resolve(forestPage([]))
      },
      clientErrors: () => {
        clientErrorCalls += 1
        return Promise.resolve({ items: [], total: 0, next_cursor: null, snapshot_sequence: 1 })
      },
    })
    await first.controller.applyFilters({ providerFilter: 'p1', clientErrorTypeFilter: 'rejected' })
    await first.controller.followWindow(60 * 60_000)
    await first.controller.tabChanged('client-errors')
    const captured = first.controller.captureState()

    forestCalls = 0
    clientErrorCalls = 0
    const restored = harness({
      forest: () => {
        forestCalls += 1
        return Promise.resolve(forestPage([]))
      },
      clientErrors: () => {
        clientErrorCalls += 1
        return Promise.resolve({ items: [], total: 0, next_cursor: null, snapshot_sequence: 2 })
      },
    })
    restored.controller.restoreState(captured)
    await restored.controller.start()

    expect(restored.snap().activeTab).toBe('client-errors')
    expect(restored.snap().providerFilter).toBe('p1')
    expect(restored.snap().clientErrorTypeFilter).toBe('rejected')
    expect(restored.snap().durationMs).toBe(60 * 60_000)
    expect(clientErrorCalls).toBe(1)
    expect(forestCalls).toBe(0)
  })

  test('advanceClock preserves selectedLiveBlocks reference when live blocks are unchanged', async () => {
    const h = harness()
    await h.controller.start()
    const before = h.snap().selectedLiveBlocks
    h.controller.advanceClock()
    expect(h.snap().selectedLiveBlocks).toBe(before)
  })
})
