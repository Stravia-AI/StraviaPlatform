import { expect, test } from 'bun:test'
import { admin } from '../src/lib/admin-client'
import { authenticationRefresh, AuthenticationRefreshEvent } from '../src/lib/auth'
import {
  bindDiagnosticVisibility,
  platformErrorSelection,
  bindObservationVisibility,
  observationRequests,
} from '../src/lib/observation-session-visibility'
import { ObservationWorkspaceController } from '../src/lib/observation-workspace'

test('diagnostic writes never replay or echo the error body after a 401', async () => {
  const original = globalThis.fetch
  const calls: string[] = []
  globalThis.fetch = Object.assign(
    (input: RequestInfo | URL, init?: RequestInit) => {
      const path = input instanceof Request ? input.url : input.toString()
      if (path.endsWith('/auth/state')) return Promise.resolve(Response.json({ authenticated: true }))
      calls.push(`${init?.method} ${path}`)
      expect(new Headers(init?.headers).get('x-stravia-csrf')).toBe('1')
      return Promise.resolve(Response.json({ message: 'private', commit_state: 'none' }, { status: 401 }))
    },
    { preconnect: original.preconnect },
  )
  try {
    for (const request of [
      () => admin.observations.issueBundleTicket('interaction', 'id', undefined, 'team'),
      () => admin.observations.clearDebug(),
      () => admin.observations.clearHistory(),
      () => admin.performance.setRecording(true),
    ]) {
      const error: unknown = await request().catch((reason: unknown) => reason)
      expect(error).toMatchObject({ status: 401, commit_state: 'none' })
      expect(String(error)).not.toContain('private')
    }
    expect(calls).toEqual([
      'POST /api/v1/observations/interactions/id/debug-bundle-tickets?project_id=team',
      'DELETE /api/v1/observations/debug',
      'DELETE /api/v1/observations/history',
      'PUT /api/v1/performance/recording',
    ])
  } finally {
    globalThis.fetch = original
  }
})

for (const [route, expected] of [
  [undefined, 'team'],
  ['beta', 'beta'],
] as const) {
  test(`${route ?? 'global'} logs send project ${expected} on lists, detail and incremental changes`, async () => {
    const original = globalThis.fetch
    const projects: (string | null)[] = []
    const { api, contents } = observationRequests(route, () => 'team')
    const filters = Object.freeze({ project_id: 'team' })
    globalThis.fetch = ((input: string | URL | Request, init?: RequestInit) => {
      const url = new URL(input instanceof Request ? input.url : input, 'https://local.invalid')
      if (url.pathname.endsWith('/interactions/changes')) {
        if (typeof init?.body !== 'string') throw new Error('Expected a JSON changes request')
        const body = JSON.parse(init.body) as { filters: { project_id: string } }
        projects.push(body.filters.project_id)
      } else projects.push(url.searchParams.get('project_id'))
      return Promise.resolve(new Response(null, { status: 403 }))
    }) as typeof fetch
    try {
      for (const read of [
        () => api.clientErrors(filters),
        () => api.upstreamErrors(filters),
        () => api.forest(filters),
        () => api.interaction('i1', filters),
        () => api.interactionEvents('i1', { after_sequence: 1 }),
        () => api.clientError('rejection', 'id'),
        () => api.upstreamError('id'),

        () => api.changes({ filters, roots: [] }),
      ]) {
        expect(await read().catch((error: unknown) => error)).toMatchObject({ status: 403 })
      }
      expect(await contents(['i1'], [1], null, () => {}).catch((error: unknown) => error)).toBeInstanceOf(Error)
      expect(projects).toEqual(Array<string>(9).fill(expected))
    } finally {
      globalThis.fetch = original
    }
  })
}

test('platform error selection invalidates late tickets across A → B → A and close', async () => {
  const select = platformErrorSelection()
  const first = select('a')!
  const ticket = Promise.withResolvers<void>()
  const navigation = ticket.promise.then(() => first.current())
  select('b')
  const current = select('a')!
  ticket.resolve()
  expect(await navigation).toBe(false)
  expect(current.current()).toBe(true)
  select(null)
  expect(current.current()).toBe(false)
})

for (const recovery of ['manual', 'visibility'])
  test(`diagnostic ${recovery} recovery after failed renewal restores the active session`, async () => {
    const page = Object.assign(new EventTarget(), { hidden: false })
    const requests = observationRequests()
    let visible = false
    let retry: (() => void) | undefined
    const unbind = bindDiagnosticVisibility(
      requests,
      (ready, _, resume) => {
        visible = ready
        retry = resume
      },
      page,
    )
    try {
      const first = requests.signal
      const renewal = Promise.reject<boolean>(new Error('offline'))
      authenticationRefresh.dispatchEvent(new AuthenticationRefreshEvent(renewal))
      await renewal.catch(() => false)
      expect(first.aborted).toBe(true)
      expect(visible).toBe(false)
      const resume = retry
      expect(resume).toBeDefined()
      if (recovery === 'manual') resume?.()
      else {
        page.hidden = true
        page.dispatchEvent(new Event('visibilitychange'))
        resume?.()
        expect(visible).toBe(false)
        page.hidden = false
        page.dispatchEvent(new Event('visibilitychange'))
      }
      expect(visible).toBe(true)
      expect(requests.signal.aborted).toBe(false)
      expect(retry).toBeUndefined()
    } finally {
      unbind()
    }
  })

test('diagnostic identity changes isolate cached generations and only latest visible renewal resumes', async () => {
  const page = Object.assign(new EventTarget(), { hidden: false })
  const requests = observationRequests()
  const epochs: number[] = []
  const bind = () =>
    bindDiagnosticVisibility(
      requests,
      (ready, epoch) => {
        if (ready) epochs.push(epoch)
      },
      page,
    )
  const unbind = bind()
  const first = requests.signal
  const slow = Promise.withResolvers<boolean>()
  const latest = Promise.withResolvers<boolean>()
  authenticationRefresh.dispatchEvent(new AuthenticationRefreshEvent(slow.promise))
  authenticationRefresh.dispatchEvent(new AuthenticationRefreshEvent(latest.promise))
  slow.resolve(true)
  await slow.promise
  await Promise.resolve()
  expect(requests.signal.aborted).toBe(true)
  latest.reject(new Error('offline'))
  await latest.promise.catch(() => false)
  expect(first.aborted).toBe(true)
  expect(requests.signal.aborted).toBe(false)
  expect(epochs).toHaveLength(1)
  for (const result of [false, true]) {
    const renewal = Promise.resolve(result)
    authenticationRefresh.dispatchEvent(new AuthenticationRefreshEvent(renewal))
    await renewal
    await Promise.resolve()
    expect(requests.signal.aborted).toBe(false)
  }
  unbind()
  const dispose = bind()
  expect(new Set(epochs).size).toBe(3)
  dispose()
})

for (const hideAt of ['before 401', 'during renewal', 'dispose during renewal']) {
  test(`observation HTTP never replays after ${hideAt}`, async () => {
    const page = Object.assign(new EventTarget(), { hidden: false })
    const scope = observationRequests('project-a')
    const original = globalThis.fetch
    const first = Promise.withResolvers<Response>()
    const sent = Promise.withResolvers<void>()
    const renewing = Promise.withResolvers<void>()
    const state = Promise.withResolvers<Response>()
    const resumed = Promise.withResolvers<number>()
    const failed = Promise.withResolvers<unknown>()
    let reads = 0
    let renewals = 0
    let subscriptions = 0
    globalThis.fetch = ((input: string | URL | Request) => {
      const url = new URL(input instanceof Request ? input.url : input, 'https://local.invalid')
      if (url.pathname === '/api/v1/auth/state') {
        renewals++
        renewing.resolve()
        return state.promise
      }
      expect(url.pathname).toBe('/api/v1/observations/interactions')
      expect(url.searchParams.get('project_id')).toBe('project-a')
      if (++reads === 1) {
        sent.resolve()
        // 故意让已中止的 HTTP 仍交付 401，验证传输层不会再次调用 fetch。
        return first.promise
      }
      return Promise.resolve(
        Response.json({
          data: {
            snapshot_sequence: 12,
            anchor_at: 0,
            window_index: 0,
            window_start: 0,
            window_end: 1,
            roots: [],
            root_total: 0,
            next_cursor: null,
          },
        }),
      )
    }) as typeof fetch
    const workspace = new ObservationWorkspaceController({
      api: {
        ...scope.api,
        forest: (query) => {
          const response = scope.api.forest(query)
          if (!reads) void response.then(failed.resolve, failed.resolve)
          return response
        },
      },
      subscribe: (sequence) => {
        subscriptions++
        resumed.resolve(sequence)
        return {
          close: () => {
            subscriptions--
          },
          setCursor: () => {
            throw new Error('Unexpected cursor change')
          },
        }
      },
      subscribeLive: () => {
        throw new Error('Unexpected live subscription')
      },
      hooks: {
        focusLatest: () => undefined,
        focusNode: () => undefined,
        fitAfterAllLoaded: () => undefined,
        onError: (error) => {
          throw error
        },
      },
    })
    const unbind = bindObservationVisibility(workspace, page, scope)
    const hide = () => {
      page.hidden = true
      page.dispatchEvent(new Event('visibilitychange'))
    }
    try {
      await sent.promise
      if (hideAt === 'before 401') hide()
      first.resolve(new Response(null, { status: 401 }))
      await renewing.promise
      if (hideAt === 'during renewal') hide()
      if (hideAt === 'dispose during renewal') {
        unbind()
        workspace.dispose()
      }
      state.resolve(Response.json({ authenticated: true }))
      expect(await failed.promise).toMatchObject({ name: 'AbortError' })
      expect([reads, renewals, subscriptions]).toEqual([1, 1, 0])
      if (hideAt === 'dispose during renewal') return
      page.hidden = false
      page.dispatchEvent(new Event('visibilitychange'))
      expect(await resumed.promise).toBe(12)
      expect([reads, renewals, subscriptions]).toEqual([2, 1, 1])
    } finally {
      unbind()
      workspace.dispose()
      globalThis.fetch = original
    }
  })
}

for (const hideBeforeRefresh of [true, false]) {
  test(`401 renewal stays idle when hidden ${hideBeforeRefresh ? 'before' : 'during'} refresh, then resumes once`, async () => {
    const page = Object.assign(new EventTarget(), { hidden: hideBeforeRefresh })
    const renewal = Promise.withResolvers<boolean>()
    const resumed = Promise.withResolvers<void>()
    let requests = 0
    let subscriptions = 0
    let clears = 0
    const workspace = new ObservationWorkspaceController({
      api: {
        ...admin.observations,
        forest: () =>
          Promise.resolve({
            snapshot_sequence: ++requests,
            anchor_at: 0,
            window_index: 0,
            window_start: 0,
            window_end: 1,
            roots: [],
            root_total: 0,
            next_cursor: null,
          }),
      },
      subscribe: (sequence) => {
        subscriptions++
        resumed.resolve()
        return {
          close: () => {
            subscriptions--
          },
          setCursor: () => {
            throw new Error(`Unexpected cursor change after ${sequence}`)
          },
        }
      },
      subscribeLive: () => {
        throw new Error('Unexpected live subscription')
      },
      hooks: {
        focusLatest: () => undefined,
        focusNode: () => undefined,
        fitAfterAllLoaded: () => undefined,
        onError: (error) => {
          throw error
        },
        clearContents: () => {
          clears++
        },
      },
    })
    const unbind = bindObservationVisibility(workspace, page, observationRequests())
    try {
      const previousClears = clears
      authenticationRefresh.dispatchEvent(new AuthenticationRefreshEvent(renewal.promise))
      if (!hideBeforeRefresh) {
        page.hidden = true
        page.dispatchEvent(new Event('visibilitychange'))
      }
      renewal.resolve(true)
      await renewal.promise
      expect(clears).toBeGreaterThan(previousClears)
      const initial = hideBeforeRefresh ? 0 : 1
      expect(requests).toBe(initial)
      expect(subscriptions).toBe(0)
      page.hidden = false
      page.dispatchEvent(new Event('visibilitychange'))
      await resumed.promise
      expect(requests).toBe(initial + 1)
      expect(subscriptions).toBe(1)
    } finally {
      unbind()
      workspace.dispose()
    }
  })
}
