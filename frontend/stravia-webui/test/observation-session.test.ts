import { expect, test } from 'bun:test'
import { admin } from '../src/lib/admin-client'
import { authenticationRefresh, AuthenticationRefreshEvent } from '../src/lib/auth'
import { bindObservationVisibility, observationRequests } from '../src/lib/observation-session-visibility'
import { ObservationWorkspaceController } from '../src/lib/observation-workspace'

for (const [route, expected] of [
  [undefined, 'team'],
  ['beta', 'beta'],
] as const) {
  test(`${route ?? 'global'} logs send project ${expected} on lists, detail and incremental changes`, async () => {
    const original = globalThis.fetch
    const projects: (string | null)[] = []
    const { api } = observationRequests(route)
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
        () => api.changes({ filters, roots: [] }),
      ]) {
        expect(await read().catch((error: unknown) => error)).toMatchObject({ status: 403 })
      }
      expect(projects).toEqual([expected, expected, expected, expected, expected])
    } finally {
      globalThis.fetch = original
    }
  })
}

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
