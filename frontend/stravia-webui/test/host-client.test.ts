import { afterEach, expect, test } from 'bun:test'
import { HostApiError, hostRequest, normalizeApiError } from '#host/client'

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

for (const phase of ['dispatch', 'body']) {
  test(`deadline cancels a stalled ${phase}`, async () => {
    respond(() => (phase === 'dispatch' ? new Promise<Response>(() => {}) : new Response(new ReadableStream())))
    const request = hostRequest({ method: 'GET', path: '/items', timeoutMs: 20 })
    expect(await request.catch((error: unknown) => error)).toMatchObject({ name: 'TimeoutError' })
  })
}
