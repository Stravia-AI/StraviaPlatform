import { admin } from '../src/lib/admin-client'
import { ObservationContents } from '../src/lib/observation-contents'
import { afterEach, expect, mock, test } from 'bun:test'
import {
  authenticatedFetch,
  authenticationRefresh,
  logout,
  restoreAuthentication,
  type AuthState,
} from '../src/lib/auth'

const originalFetch = globalThis.fetch
const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window')
const signedOut: AuthState = { mode: 'server', authenticated: false, setup_authorized: false, username: null }
const signedIn: AuthState = { ...signedOut, authenticated: true, username: 'admin' }

function requestUrl(input: string | URL | Request): string {
  if (typeof input === 'string') return input
  return input instanceof URL ? input.href : input.url
}

function stateResponse(state: AuthState): Response {
  return Response.json(state)
}

function errorResponse(status: number): Response {
  return Response.json({ error: { code: `failure_${status}`, message: 'Request failed' } }, { status })
}

afterEach(() => {
  globalThis.fetch = originalFetch
  if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow)
  else Reflect.deleteProperty(globalThis, 'window')
})

for (const endpoint of ['/auth/state', '/auth/refresh']) {
  for (const status of [503, 403]) {
    test(`restore propagates ${status} from ${endpoint}`, async () => {
      globalThis.fetch = ((input: string | URL | Request) => {
        const path = requestUrl(input)
        return Promise.resolve(path.endsWith(endpoint) ? errorResponse(status) : stateResponse(signedOut))
      }) as typeof fetch
      const error: unknown = await restoreAuthentication(signedOut).catch((error: unknown) => error)
      expect(error).toMatchObject({ status, code: `failure_${status}` })
    })
  }

  test(`restore propagates network errors from ${endpoint}`, async () => {
    const failure = new TypeError('network unavailable')
    globalThis.fetch = ((input: string | URL | Request) => {
      return requestUrl(input).endsWith(endpoint) ? Promise.reject(failure) : Promise.resolve(stateResponse(signedOut))
    }) as typeof fetch
    const error: unknown = await restoreAuthentication(signedOut).catch((error: unknown) => error)
    expect(error).toBe(failure)
  })
}

for (const status of [200, 403])
  test(`contents 401 replay ${status} keeps the reader and drops the previous validator`, async () => {
    let calls = 0
    let denied = false
    const refs = [{ content_id: 1, raw_len: 3 }]
    const options = { separator: '', edge: 'head', limit: 10 } as const
    const cache = new ObservationContents(
      (interactions, ids, etag, onReplay) => admin.observations.contents(interactions, ids, etag, undefined, onReplay),
      undefined,
      () => {
        denied = true
      },
    )
    authenticationRefresh.addEventListener('start', () => cache.refreshAuthentication(), { once: true })
    globalThis.fetch = ((input: string | URL | Request, init?: RequestInit) => {
      if (requestUrl(input).endsWith('/auth/state')) {
        expect(cache.peekPreview('i1', refs, options)).toBeNull()
        return Promise.resolve(stateResponse(signedIn))
      }
      calls++
      expect(new Headers(init?.headers).get('If-None-Match')).toBe(calls === 2 ? 'v1' : null)
      if (calls === 2) return Promise.resolve(errorResponse(401))
      if (calls === 3 && status === 403) return Promise.resolve(errorResponse(403))
      return Promise.resolve(
        Response.json(
          { data: { contents: [{ content_id: 1, format: 'text', raw_len: 3, body: calls === 1 ? 'old' : 'new' }] } },
          { headers: { ETag: `v${calls}` } },
        ),
      )
    }) as typeof fetch
    expect(await cache.preview('i1', refs, options)).toBe('old')
    const replay = cache.preview('i1', refs, options)
    if (status === 200) expect(await replay).toBe('new')
    else expect(await replay.catch((error: unknown) => error)).toMatchObject({ status: 403 })
    expect(denied).toBe(status === 403)
    expect(cache.peekPreview('i1', refs, options)).toBe(status === 200 ? 'new' : null)
    expect(calls).toBe(3)
  })

test('a 401 on B cannot rebind a pending A or let it replace the fresh preview', async () => {
  const late = Promise.withResolvers<Response>()
  const started = Promise.withResolvers<void>()
  const cache = new ObservationContents((interactions, ids, etag, onReplay) =>
    admin.observations.contents(interactions, ids, etag, undefined, onReplay),
  )
  const refs = [{ content_id: 1, raw_len: 3 }]
  const options = { separator: '', edge: 'head', limit: 20 } as const
  let a = 0,
    b = 0
  authenticationRefresh.addEventListener('start', () => cache.refreshAuthentication(), { once: true })
  const body = (id: number, value: string) =>
    Response.json(
      { data: { contents: [{ content_id: id, format: 'text', raw_len: value.length, body: value }] } },
      { headers: { ETag: value } },
    )
  globalThis.fetch = ((input: string | URL | Request) => {
    const url = requestUrl(input)
    if (url.endsWith('/auth/state')) return Promise.resolve(stateResponse(signedIn))
    if (url.includes('ids=1')) {
      if (++a === 1) {
        started.resolve()
        return late.promise
      }
      return Promise.resolve(body(1, 'fresh'))
    }
    return Promise.resolve(++b === 1 ? errorResponse(401) : body(2, 'replayed'))
  }) as typeof fetch
  const stale = cache.preview('i1', refs, options).catch((error: unknown) => error)
  await started.promise
  expect(await cache.read('i2', [{ content_id: 2, raw_len: 8 }], '')).toBe('replayed')
  const fresh = cache.preview('i1', refs, options)
  await Promise.resolve()
  late.resolve(body(1, 'stale'))
  expect(await fresh).toBe('fresh')
  expect(await stale).toBeInstanceOf(Error)
  expect(cache.peekPreview('i1', refs, options)).toBe('fresh')
  expect([a, b]).toEqual([2, 2])
})

test('401 invalidates sensitive consumers before the authenticated request is replayed', async () => {
  let authorized = false
  let cached = true
  authenticationRefresh.addEventListener(
    'start',
    () => {
      cached = false
    },
    { once: true },
  )
  globalThis.fetch = ((input: string | URL | Request) => {
    if (requestUrl(input).endsWith('/auth/state')) {
      expect(cached).toBe(false)
      authorized = true
      return Promise.resolve(stateResponse(signedIn))
    }
    return Promise.resolve(authorized ? new Response(null, { status: 204 }) : errorResponse(401))
  }) as typeof fetch
  expect((await authenticatedFetch('/observations/contents?ids=1')).status).toBe(204)
  expect(cached).toBe(false)
})

function mockRequests(send: (path: string, init?: RequestInit) => Response) {
  globalThis.fetch = Object.assign(
    (input: RequestInfo | URL, init?: RequestInit) => Promise.resolve(send(requestUrl(input), init)),
    { preconnect: originalFetch.preconnect },
  )
}

test('instance reads renew and retry once while writes only renew', async () => {
  let renewals = 0
  const requests: string[] = []
  const setting = { key: 'log_retention_days', value: 30 } as const
  mockRequests((path, init) => {
    if (path.endsWith('/auth/state')) return stateResponse(signedOut)
    if (path.endsWith('/auth/refresh')) {
      renewals++
      return new Response(null, { status: 204 })
    }
    const request = `${init?.method} ${path}`
    const replay = requests.includes(request)
    requests.push(request)
    if (!replay) return Response.json({ code: 'unauthorized', commit_state: 'none' }, { status: 401 })
    return Response.json({
      data: path.endsWith('/updates')
        ? {
            revision: 3,
            current_version: '1.0.0',
            channel: 'release',
            check_status: 'idle',
            last_success_at: null,
            last_failure: null,
            available_update: null,
            skipped: false,
            download_supported: false,
          }
        : { revision: 0, setting },
    })
  })
  expect((await admin.settings.get(setting.key)).revision).toBe(0)
  expect((await admin.updates.get()).revision).toBe(3)
  for (const write of [
    () => admin.settings.set(0, setting),
    () => admin.updates.check('manual', 0),
    () => admin.settings.probeProxy({ proxy_mode: 'none' }),
  ]) {
    const error: unknown = await write().catch((reason: unknown) => reason)
    expect(error).toMatchObject({ status: 401, commit_state: 'none' })
  }
  expect(renewals).toBe(5)
  expect(requests).toHaveLength(7)
})

for (const [method, status] of [
  ['PUT', 200],
  ['PUT', 401],
  ['PUT', 409],
  ['PUT', 500],
  ['GET', 401],
  ['HEAD', 401],
] as const) {
  test(`renew-only ${method} preserves ${status} across a concurrent refresh`, async () => {
    const started = Promise.withResolvers<void>()
    const pending = Promise.withResolvers<Response>()
    let requests = 0
    let renewals = 0
    let reads = 0
    globalThis.fetch = Object.assign(
      (input: RequestInfo | URL) => {
        const path = requestUrl(input)
        if (path.endsWith('/auth/state')) return Promise.resolve(stateResponse(signedOut))
        if (path.endsWith('/auth/refresh')) {
          renewals++
          return Promise.resolve(new Response(null, { status: 204 }))
        }
        if (path.endsWith('/updates')) return Promise.resolve(++reads === 1 ? errorResponse(401) : new Response())
        requests++
        started.resolve()
        return pending.promise
      },
      { preconnect: originalFetch.preconnect },
    )
    const result = authenticatedFetch('/settings/log_retention_days', { method }, 'renew-only')
    await started.promise
    expect((await authenticatedFetch('/updates')).status).toBe(200)
    const payload = status === 200 ? { revision: 1 } : { commit_state: status === 500 ? 'committed' : 'none' }
    pending.resolve(Response.json(payload, { status }))
    const response = await result
    expect(response.status).toBe(status)
    expect(await response.json()).toEqual(payload)
    expect(requests).toBe(1)
    expect(renewals).toBe(1)
  })
}

test('expired settings write requires login without replay', async () => {
  const navigation = Promise.withResolvers<string>()
  await mock.module('$app/navigation', () => ({ goto: navigation.resolve }))
  Object.defineProperty(globalThis, 'window', { configurable: true, value: { location: { pathname: '/settings' } } })
  let writes = 0
  mockRequests((path, init) => {
    if (path.endsWith('/auth/state')) return stateResponse(signedOut)
    if (init?.method === 'PUT') writes++
    return errorResponse(401)
  })
  const error: unknown = await admin.settings
    .set(0, { key: 'log_retention_days', value: 30 })
    .catch((reason: unknown) => reason)
  expect(String(error)).toContain('Authentication required')
  expect(await navigation.promise).toBe('/login')
  expect(writes).toBe(1)
})

test('restore refreshes and returns the authenticated state', async () => {
  let refreshed = false
  globalThis.fetch = ((input: string | URL | Request) => {
    if (requestUrl(input).endsWith('/auth/refresh')) {
      refreshed = true
      return Promise.resolve(new Response(null, { status: 204 }))
    }
    return Promise.resolve(stateResponse(refreshed ? signedIn : signedOut))
  }) as typeof fetch
  expect(await restoreAuthentication(signedOut)).toEqual(signedIn)
})

test('a refresh 401 leaves restoration signed out and allows login handling', async () => {
  Object.defineProperty(globalThis, 'window', { configurable: true, value: { location: { pathname: '/login' } } })
  globalThis.fetch = ((input: string | URL | Request) => {
    const path = requestUrl(input)
    if (path.endsWith('/auth/state')) return Promise.resolve(stateResponse(signedOut))
    return Promise.resolve(errorResponse(401))
  }) as typeof fetch
  expect(await restoreAuthentication(signedOut)).toEqual(signedOut)
  expect((await authenticatedFetch('/protected')).status).toBe(401)
})

test('authenticated requests propagate renewal failures instead of requiring login', async () => {
  const failure = errorResponse(503)
  globalThis.fetch = ((input: string | URL | Request) => {
    const path = requestUrl(input)
    if (path.endsWith('/auth/state')) return Promise.resolve(stateResponse(signedOut))
    if (path.endsWith('/auth/refresh')) return Promise.resolve(failure)
    return Promise.resolve(errorResponse(401))
  }) as typeof fetch
  const error: unknown = await authenticatedFetch('/protected').catch((error: unknown) => error)
  expect(error).toMatchObject({ status: 503, code: 'failure_503' })
})

for (const path of [
  '/platform-llm/conversation-title',
  '/platform-llm/provider-config-group',
  '/connect-clients/prompts',
]) {
  test(`only pre-dispatch expiration can replay ${path}`, async () => {
    for (const [code, commit_state, calls] of [
      ['unauthorized', 'none', 2],
      ['unauthorized', 'unknown', 1],
      ['platform_llm_unauthorized', 'none', 1],
      ['unauthorized', 'committed', 1],
    ] as const) {
      let sent = 0
      globalThis.fetch = ((input: string | URL | Request) =>
        Promise.resolve(
          requestUrl(input).endsWith(path) && ++sent === 1
            ? Response.json({ code, commit_state }, { status: 401 })
            : stateResponse(signedIn),
        )) as typeof fetch
      const response = await authenticatedFetch(path, { method: 'POST' })
      expect(response.status).toBe(calls === 2 ? 200 : 401)
      expect(sent).toBe(calls)
    }
  })
}
for (const reason of ['logout', 'hide'])
  test(`no retry after ${reason} during renewal`, async () => {
    const started = Promise.withResolvers<void>()
    const state = Promise.withResolvers<Response>()
    const controller = new AbortController()
    let sent = 0
    globalThis.fetch = ((input: string | URL | Request) => {
      if (requestUrl(input).endsWith('/auth/state')) {
        started.resolve()
        return state.promise
      }
      if (requestUrl(input).endsWith('/auth/logout')) return Promise.resolve(new Response(null, { status: 204 }))
      sent++
      return Promise.resolve(errorResponse(401))
    }) as typeof fetch
    const attempt = authenticatedFetch('/connect-clients/preview', { signal: controller.signal })
    await started.promise
    if (reason === 'logout') await logout()
    else controller.abort()
    state.resolve(stateResponse(signedIn))
    expect(await attempt.catch((error: unknown) => error)).toMatchObject({ name: 'AbortError' })
    expect(sent).toBe(1)
  })

test('concurrent restorations share a single refresh', async () => {
  const started = Promise.withResolvers<void>()
  const refresh = Promise.withResolvers<Response>()
  let refreshCalls = 0
  let refreshed = false
  globalThis.fetch = ((input: string | URL | Request) => {
    if (requestUrl(input).endsWith('/auth/refresh')) {
      refreshCalls++
      started.resolve()
      return refresh.promise
    }
    return Promise.resolve(stateResponse(refreshed ? signedIn : signedOut))
  }) as typeof fetch
  const first = restoreAuthentication(signedOut)
  const second = restoreAuthentication(signedOut)
  await started.promise
  refreshed = true
  refresh.resolve(new Response(null, { status: 204 }))
  expect(await Promise.all([first, second])).toEqual([signedIn, signedIn])
  expect(refreshCalls).toBe(1)
})

test('a refreshed SDK read may replay but pre-refresh responses cannot populate the new session', async () => {
  const { admin } = await import('../src/lib/admin-client')
  const started = Promise.withResolvers<void>()
  const stale = Promise.withResolvers<Response>()
  let attempts = 0
  globalThis.fetch = Object.assign(
    async (input: RequestInfo | URL) => {
      const path = requestUrl(input)
      if (path.endsWith('/auth/state')) return stateResponse(signedOut)
      if (path.endsWith('/auth/refresh')) return new Response(null, { status: 204 })
      if (path.endsWith('/currency')) {
        started.resolve()
        return stale.promise
      }
      return ++attempts === 1 ? errorResponse(401) : Response.json({ data: { rpm_limit: 22 } })
    },
    { preconnect: originalFetch.preconnect },
  )
  const old = admin.currency.get()
  await started.promise
  expect(await admin.userRpm.get()).toEqual({ rpm_limit: 22 })
  stale.resolve(Response.json({ data: { custom: null } }))
  expect(await old.catch((error: unknown) => error)).toMatchObject({ name: 'AbortError' })
})

test('observations.contents accepts weak/strong ETag equivalence on 304 and rejects missing or mismatched ETag', async () => {
  const { admin } = await import('../src/lib/admin-client')
  let replyHeaders: HeadersInit = {}
  const sent: Array<string | null> = []
  const load = (etag: string | null) => admin.observations.contents(['i1', 'i2'], [1], etag)
  globalThis.fetch = ((input: string | URL | Request, init?: RequestInit) => {
    expect(new URL(requestUrl(input), 'http://localhost').searchParams.get('interaction_ids')).toBe('i1,i2')
    sent.push(new Headers(init?.headers).get('If-None-Match'))
    return Promise.resolve(new Response(null, { status: 304, headers: replyHeaders }))
  }) as typeof fetch

  replyHeaders = { ETag: '"etag-abc"' }
  expect(await load('W/"etag-abc"')).toEqual({ status: 'not-modified' })
  expect(await load('"etag-abc"')).toEqual({ status: 'not-modified' })

  replyHeaders = { ETag: 'W/"etag-abc"' }
  expect(await load('"etag-abc"')).toEqual({ status: 'not-modified' })
  expect(await load('W/"etag-abc"')).toEqual({ status: 'not-modified' })

  replyHeaders = { ETag: '"etag-other"' }
  expect(await load('W/"etag-abc"').catch((error: unknown) => error)).toBeInstanceOf(Error)
  expect(await load('W/"etag-abc"').catch((error: unknown) => (error as Error).message)).toContain('304')

  replyHeaders = {}
  expect(await load('W/"etag-abc"').catch((error: unknown) => (error as Error).message)).toContain('304')

  replyHeaders = { ETag: '"etag-abc"' }
  expect(await load(null).catch((error: unknown) => (error as Error).message)).toContain('304')

  expect(sent).toEqual([
    'W/"etag-abc"',
    '"etag-abc"',
    '"etag-abc"',
    'W/"etag-abc"',
    'W/"etag-abc"',
    'W/"etag-abc"',
    'W/"etag-abc"',
    null,
  ])
})
