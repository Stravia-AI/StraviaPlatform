import { afterEach, expect, spyOn, test } from 'bun:test'
import { buildAdminWsUrl, HostApiError, hostRequest, normalizeApiError } from '#host/client'

const original = globalThis.fetch
afterEach(() => {
  globalThis.fetch = original
})

function respond(handler: (init: RequestInit) => Response | Promise<Response>) {
  globalThis.fetch = Object.assign(async (_: unknown, init?: RequestInit) => handler(init ?? {}), {
    preconnect: original.preconnect,
  })
}

test('writes send JSON, CSRF and idempotency headers and return response metadata on request', async () => {
  respond((init) => {
    const headers = new Headers(init.headers)
    expect(headers.get('Content-Type')).toBe('application/json')
    expect(headers.get('X-Stravia-CSRF')).toBe('1')
    expect(headers.get('Cache-Control')).toBe('no-store')
    expect(headers.get('Idempotency-Key')).toBe('operation-1')
    expect(init.body).toBe('{"count":1}')
    return Response.json({ data: 42 }, { status: 202, headers: { 'Retry-After': '5' } })
  })
  const result = await hostRequest<number>({
    method: 'POST',
    path: '/items',
    body: { count: 1 },
    idempotencyKey: 'operation-1',
    rawEnvelope: true,
  })
  expect(result.data).toBe(42)
  expect(result.status).toBe(202)
  expect(result.headers.get('Retry-After')).toBe('5')
})

test('multipart bodies keep their boundary and a 401 never replays a write by default', async () => {
  const body = new FormData()
  body.append('name', 'test')
  let calls = 0
  respond((init) => {
    calls++
    expect(init.body).toBe(body)
    expect(new Headers(init.headers).has('Content-Type')).toBeFalse()
    return Response.json({ error: 'unauthorized' }, { status: 401 })
  })
  const request = hostRequest({ method: 'PUT', path: '/items', body, headers: { 'Content-Type': 'application/json' } })
  expect(await request.catch((error: unknown) => error)).toMatchObject({ status: 401, code: 'unauthorized' })
  expect(calls).toBe(1)
})

test('normalizes structured errors and transitional shapes', async () => {
  respond(() =>
    Response.json(
      {
        code: 'conflict',
        message: 'Changed',
        commit_state: 'none',
        params: { revision: 2 },
        retryable: false,
        field: 'id',
      },
      { status: 409 },
    ),
  )
  const request = hostRequest({ method: 'GET', path: '/items' })
  expect(await request.catch((error: unknown) => error)).toMatchObject({
    name: 'HostApiError',
    status: 409,
    code: 'conflict',
    message: 'Changed',
    commitState: 'none',
    params: { revision: 2 },
    retryable: false,
    field: 'id',
  })
  const nested = normalizeApiError({ error: { code: 'unknown_item', message: 'Missing' } }, 404)
  expect(nested).toBeInstanceOf(HostApiError)
  expect(nested.code).toBe('unknown_item')
  expect(nested.message).toBe('Missing')
})

async function failure(request: Promise<unknown>): Promise<unknown> {
  return request.then(
    () => {
      throw new Error('Expected request failure')
    },
    (error: unknown) => error,
  )
}

test('Retry-After stays raw and independent of explicit milliseconds', async () => {
  const date = 'Wed, 21 Oct 2015 07:28:00 GMT'
  respond(() => Response.json({ error: { retry_after_ms: 0 } }, { status: 429, headers: { 'Retry-After': date } }))
  expect(await failure(hostRequest({ method: 'GET', path: '/items' }))).toMatchObject({
    retryAfter: date,
    retryAfterMs: 0,
  })
  respond(() => new Response(null, { status: 503, headers: { 'Retry-After': '5' } }))
  const error = await failure(hostRequest({ method: 'GET', path: '/items' }))
  expect(error).toMatchObject({ retryAfter: '5' })
  if (!(error instanceof HostApiError)) throw error
  expect(error.retryAfterMs).toBeUndefined()
  expect(normalizeApiError({ error: { retry_after: '3' } }).retryAfter).toBe('3')
})

test('blank retry hints fall back to the body or stay absent', async () => {
  respond(() => Response.json({ error: { retry_after: ' 7 ' } }, { status: 429, headers: { 'Retry-After': '  ' } }))
  expect(await failure(hostRequest({ method: 'GET', path: '/items' }))).toMatchObject({ retryAfter: '7' })
  expect(normalizeApiError({ retry_after: '  ' }).retryAfter).toBeUndefined()
  expect(normalizeApiError({ retry_after: ' 3 ' }, 429, '  ').retryAfter).toBe('3')
})

test('plain text failures keep lowercase retry-after headers', async () => {
  respond(() => new Response('Unavailable', { status: 503, headers: { 'retry-after': '9' } }))
  expect(await failure(hostRequest({ method: 'GET', path: '/items' }))).toMatchObject({
    code: 'request_failed',
    retryAfter: '9',
  })
})

test('API paths stay inside the admin base for requests and streams', async () => {
  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window')
  const location = { origin: 'https://example.org:8080' }
  Object.defineProperty(globalThis, 'window', { configurable: true, value: { location } })
  let calls = 0
  respond(() => {
    calls++
    return Response.json({ data: true })
  })
  try {
    for (const path of [
      'events/ws',
      '//example.org/ws',
      '/../../v1/ws',
      '/%2e%2e/v1/ws',
      '/events%2fws',
      '/events%2Fws',
      '/events%2\tfws',
      '/%2e%2e%2\tfsecret',
      '/events\r/ws',
      '/events\n/ws',
      '/events\x00/ws',
      '/events\x1f/ws',
      '/events\x7f/ws',
      '/\\..\\..\\secret',
      '/ws?a=1#frag',
    ]) {
      expect(await failure(hostRequest({ method: 'POST', path }))).toBeInstanceOf(TypeError)
      expect(await failure(buildAdminWsUrl(path))).toBeInstanceOf(TypeError)
    }
    expect(calls).toBe(0)
    expect(await hostRequest({ method: 'GET', path: '/api/v1' })).toBeTrue()
    expect(await buildAdminWsUrl('/events/ws?topic=a%23b')).toBe('wss://example.org:8080/api/v1/events/ws?topic=a%23b')
    expect(await buildAdminWsUrl('/events/ws?topic=a%2Fb')).toBe('wss://example.org:8080/api/v1/events/ws?topic=a%2Fb')
    expect(await hostRequest({ method: 'GET', path: '/items?q=%2e%2e%2f%09' })).toBeTrue()
    location.origin = 'http://localhost'
    expect(await buildAdminWsUrl('/')).toBe('ws://localhost/api/v1/')
    location.origin = 'ftp://example.org'
    expect(await failure(buildAdminWsUrl('/ws'))).toBeInstanceOf(TypeError)
  } finally {
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow)
    else Reflect.deleteProperty(globalThis, 'window')
  }
})

test('reads omit CSRF and accept empty responses', async () => {
  respond((init) => {
    expect(new Headers(init.headers).has('X-Stravia-CSRF')).toBeFalse()
    return new Response(null, { status: 204 })
  })
  for (const method of ['GET', 'HEAD'] as const)
    expect(await hostRequest({ method, path: '/items?page=2' })).toBeUndefined()
})

test('non-JSON responses distinguish malformed success from HTTP failure', async () => {
  for (const [status, body] of [
    [200, 'bad'],
    [502, 'bad'],
    [503, null],
  ] as const) {
    respond(() => new Response(body, { status }))
    expect(await failure(hostRequest({ method: 'GET', path: '/items' }))).toMatchObject({
      status,
      code: status === 200 ? 'invalid_json' : 'request_failed',
    })
  }
})

test('successful domain records may contain empty error fields but envelopes cannot mix data and errors', async () => {
  for (const error of ['', '  ', false]) {
    const item = { id: 'job1', status: 'failed', error }
    respond(() => Response.json(item))
    expect(await hostRequest({ method: 'GET', path: '/items' })).toEqual(item)
  }
  for (const key of ['error', 'code', 'commit_state', 'TaskError', 'task_error', 'taskError']) {
    respond(() => Response.json({ data: {}, [key]: 'failure' }))
    expect(await failure(hostRequest({ method: 'GET', path: '/items' }))).toBeInstanceOf(HostApiError)
  }
  for (const item of [{ error: 'failure' }, { error: { code: 'failure' } }, { data: {}, error: false }]) {
    respond(() => Response.json(item))
    expect(await failure(hostRequest({ method: 'GET', path: '/items' }))).toBeInstanceOf(HostApiError)
  }
})

test('blank error fields fall back and retry hints and blockers are validated', () => {
  const blocker = { kind: 'item', id: '1', label: 'Item', detail: null }
  expect(
    normalizeApiError({ code: ' ', message: '', error: ' fallback ', retry_after_ms: 0, blockers: [blocker, {}] }),
  ).toMatchObject({ code: 'fallback', message: 'fallback', retryAfterMs: 0, blockers: [blocker] })
  for (const retry_after_ms of [NaN, Infinity, -1]) {
    const error = normalizeApiError({ code: ' ', message: ' ', error: ' ', retry_after_ms })
    expect(error.retryAfterMs).toBeUndefined()
    expect(error.code).toBe('request_failed')
    expect(error.message).toBe(error.code)
  }
})

test('invalid deadlines and pre-aborted signals never dispatch', async () => {
  let calls = 0
  respond(() => {
    calls++
    return Response.json({})
  })
  for (const timeoutMs of [0, -1, NaN, Infinity]) {
    expect(await failure(hostRequest({ method: 'GET', path: '/items', timeoutMs }))).toBeInstanceOf(RangeError)
  }
  expect(await failure(hostRequest({ method: 'GET', path: '/items', signal: AbortSignal.abort() }))).toMatchObject({
    name: 'AbortError',
  })
  expect(calls).toBe(0)
})

test('abort interrupts pending work and releases the deadline on cancellation and success', async () => {
  const controller = new AbortController()
  const cleared = spyOn(globalThis, 'clearTimeout')
  try {
    respond((init) => {
      controller.abort()
      expect(init.signal?.aborted).toBeTrue()
      return new Promise<Response>(() => {})
    })
    expect(await failure(hostRequest({ method: 'GET', path: '/items', signal: controller.signal }))).toMatchObject({
      name: 'AbortError',
    })
    expect(cleared).toHaveBeenCalled()
    cleared.mockClear()
    respond(() => Response.json({ data: 'ok' }))
    expect(await hostRequest({ method: 'GET', path: '/items' })).toBe('ok')
    expect(cleared).toHaveBeenCalled()
  } finally {
    cleared.mockRestore()
  }
})

for (const phase of ['dispatch', 'body']) {
  test(`deadline cancels a stalled ${phase}`, async () => {
    respond(() => (phase === 'dispatch' ? new Promise<Response>(() => {}) : new Response(new ReadableStream())))
    const request = hostRequest({ method: 'GET', path: '/items', timeoutMs: 20 })
    expect(await request.catch((error: unknown) => error)).toMatchObject({ name: 'TimeoutError' })
  })
}
