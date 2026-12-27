import { snapshotStale } from '#lib/resource-writes.js'
import { verifySnapshot, verifyingWrites } from '#lib/snapshot-policy.js'
import { afterEach, expect, test } from 'bun:test'
import { onlineManager, QueryClient, QueryObserver } from '@tanstack/svelte-query'
import { admin, commitRoute, rereadCommittedRoute, refreshProviderConnection } from '../src/lib/admin-client'

const originalFetch = globalThis.fetch
const requestUrl = (input: RequestInfo | URL) => (input instanceof Request ? input.url : String(input))
afterEach(() => {
  globalThis.fetch = originalFetch
})

test('route patch uses the public ID and preserves explicit clears; empty delete has no JSON body', async () => {
  const requests: unknown[] = []
  globalThis.fetch = Object.assign(
    (url: RequestInfo | URL, init?: RequestInit) => {
      requests.push([requestUrl(url), init?.method, init?.body, new Headers(init?.headers).get('X-Stravia-CSRF')])
      return Promise.resolve(
        init?.method === 'DELETE'
          ? new Response(null, { status: 204 })
          : Response.json({ data: { model_id: 'A/a', id: 'record' } }),
      )
    },
    { preconnect: originalFetch.preconnect },
  )
  const route = await admin.models.update('A/a', { billing: null })
  await admin.models.delete(route.model_id)
  expect(requests).toEqual([
    ['/api/v1/models/A%2Fa', 'PATCH', '{"billing":null}', '1'],
    ['/api/v1/models/A%2Fa', 'DELETE', undefined, '1'],
  ])
})

test('failed recovery after a committed mapping invalidates the inactive detail and list', async () => {
  const client = new QueryClient({ defaultOptions: { queries: { staleTime: Infinity } } })
  client.setQueryData(['models'], ['old'])
  client.setQueryData(['models', 'chat'], 'old')
  const requests: string[] = []
  globalThis.fetch = Object.assign(
    (url: RequestInfo | URL, init?: RequestInit) => {
      requests.push(`${init?.method} ${requestUrl(url)}`)
      return Promise.resolve(Response.json({ message: 'Unavailable' }, { status: 503 }))
    },
    { preconnect: originalFetch.preconnect },
  )
  try {
    await Promise.resolve(expect(rereadCommittedRoute(client, 'chat')).rejects.toBeDefined())
    expect(requests).toEqual(['GET /api/v1/models/chat'])
    for (const queryKey of [['models'], ['models', 'chat']]) {
      expect(await client.fetchQuery({ queryKey, queryFn: () => Promise.resolve('fresh') })).toBe('fresh')
    }
  } finally {
    client.clear()
  }
})

for (const mode of ['paused', 'failed'] as const) {
  test(`committed batch advances once and locks a ${mode} read`, async () => {
    const client = new QueryClient()
    const queryKey = ['models']
    const observer = new QueryObserver(client, {
      queryKey,
      initialData: 'old',
      staleTime: Infinity,
      retry: false,
      queryFn: (): Promise<string> => Promise.reject(new Error('read failed')),
    })
    const unsubscribe = observer.subscribe(() => {})
    const online = onlineManager.isOnline()
    let writes = 0
    let advanced = 0
    globalThis.fetch = Object.assign(
      () => {
        writes++
        return Promise.resolve(
          Response.json(
            { code: 'BATCH_BIND_REFRESH_FAILED', message: 'Saved', commit_state: 'committed', retryable: false },
            { status: 500 },
          ),
        )
      },
      { preconnect: originalFetch.preconnect },
    )
    try {
      onlineManager.setOnline(mode !== 'paused')
      const result = await commitRoute(
        client,
        () => admin.models.bindBatch([{ backend_kind: 'provider', provider_id: 'p', model: 'model' }]),
        [],
        () => {
          advanced++
        },
      )
      expect(result.warning).toBe('stale')
      expect(result.committed).toBeTrue()
      expect(snapshotStale(client, queryKey, observer.getCurrentResult())).toBeTrue()
      expect([writes, advanced]).toEqual([1, 1])
    } finally {
      unsubscribe()
      client.clear()
      onlineManager.setOnline(online)
    }
  })
}

test('saving a connection aborts an inactive inventory read and cannot resurrect old models', async () => {
  const client = new QueryClient({ defaultOptions: { queries: { staleTime: Infinity, retry: false } } })
  const queryKey = ['provider-models', 'actions']
  const started = Promise.withResolvers<void>()
  const response = Promise.withResolvers<Response>()
  let signal: AbortSignal | null | undefined
  globalThis.fetch = Object.assign(
    async (_url: RequestInfo | URL, init?: RequestInit) => {
      signal = init?.signal
      started.resolve()
      return response.promise
    },
    { preconnect: originalFetch.preconnect },
  )
  try {
    const pending = client.fetchQuery({ queryKey, queryFn: ({ signal }) => admin.providers.models('actions', signal) })
    const settled = Promise.allSettled([pending])
    await started.promise
    await refreshProviderConnection(client, 'actions')
    expect(signal?.aborted).toBeTrue()
    response.resolve(Response.json({ data: { models: [{ id: 'old' }] } }))
    expect((await settled)[0].status).toBe('rejected')
    expect(
      await client.fetchQuery({ queryKey, queryFn: () => Promise.resolve({ models: [{ id: 'fresh' }] }) }),
    ).toEqual({ models: [{ id: 'fresh' }] })
  } finally {
    client.clear()
  }
})

test('provider verification survives observer replacement and only a real list read clears it', async () => {
  const client = new QueryClient()
  const other = new QueryClient()
  const key = ['providers']
  try {
    await verifySnapshot(client, 'providers', 'a')
    await verifySnapshot(client, 'providers', 'b')
    client.setQueryData(key, [{ id: 'cached' }])
    await other.fetchQuery({ queryKey: key, queryFn: () => Promise.resolve([]) })
    await client.fetchQuery({ queryKey: ['providers', 'a'], queryFn: () => Promise.resolve([]) })
    await Promise.resolve(
      expect(
        client.fetchQuery({ queryKey: key, queryFn: () => Promise.reject(new Error('offline')), retry: false }),
      ).rejects.toThrow('offline'),
    )
    expect([...verifyingWrites(client, 'providers')]).toEqual(['a', 'b'])
    await client.fetchQuery({ queryKey: key, queryFn: () => Promise.resolve([{ id: 'a' }]) })
    expect(verifyingWrites(client, 'providers').size).toBe(0)
  } finally {
    client.clear()
    other.clear()
  }
})

test('switching to basis none disables the statistics read without stranding the cost editor', async () => {
  const client = new QueryClient()
  const plans = ['provider-cost-plans', 'p']
  const stats = ['stats-providers', 'provider-cost', 'p', '7']
  const primary = new QueryObserver(client, {
    queryKey: plans,
    initialData: 'usage',
    staleTime: Infinity,
    queryFn: () => Promise.resolve('none'),
  })
  const options = { queryKey: stats, initialData: 0, staleTime: Infinity, queryFn: () => Promise.resolve(1) }
  const secondary = new QueryObserver(client, options)
  const off = [primary.subscribe(() => {}), secondary.subscribe(() => {})]
  try {
    const verification = verifySnapshot(client, 'provider-cost-plans', 'p', [['stats-providers']])
    secondary.setOptions({ ...options, enabled: false })
    expect(await verification).toBe('refreshed')
    expect(client.getQueryData(plans)).toBe('none')
    expect(verifyingWrites(client, 'provider-cost-plans').has('p')).toBe(false)
    expect(client.getQueryState(stats)?.isInvalidated).toBe(true)
    secondary.setOptions(options)
    await secondary.getCurrentQuery().promise
    expect(client.getQueryData(stats)).toBe(1)
  } finally {
    off.forEach((stop) => stop())
    client.clear()
  }
})

test('leaving a failed allowance view releases the verified provider lock and keeps allowance invalidated', async () => {
  const client = new QueryClient()
  const providers = ['providers']
  const allowance = ['provider-allowance', 'p']
  const primary = new QueryObserver(client, {
    queryKey: providers,
    initialData: 0,
    staleTime: Infinity,
    queryFn: () => Promise.resolve(1),
  })
  const secondary = new QueryObserver(client, {
    queryKey: allowance,
    initialData: 0,
    staleTime: Infinity,
    retry: false,
    queryFn: () => Promise.reject(new Error('offline')),
  })
  const stop = primary.subscribe(() => {})
  const leave = secondary.subscribe(() => {})
  try {
    expect(await verifySnapshot(client, 'providers', 'p', [allowance])).toBe('stale')
    expect(verifyingWrites(client, 'providers').has('p')).toBe(true)
    expect(client.getQueryData(providers)).toBe(1)
    leave()
    expect(verifyingWrites(client, 'providers').has('p')).toBe(false)
    expect(client.getQueryState(allowance)?.isInvalidated).toBe(true)
    expect(
      await client.fetchQuery({ queryKey: allowance, staleTime: Infinity, queryFn: () => Promise.resolve(1) }),
    ).toBe(1)
  } finally {
    leave()
    stop()
    client.clear()
  }
})

for (const mode of ['error', 'paused'] as const) {
  test(`provider verification waits for every affected read after ${mode}`, async () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    const primary = ['provider-cost-plans', 'p']
    const secondary = ['providers']
    const pending = verifyingWrites(client, 'provider-cost-plans')
    let fail = false
    const first = new QueryObserver(client, {
      queryKey: primary,
      queryFn: () => Promise.resolve([]),
      networkMode: 'always',
      initialData: [],
      staleTime: Infinity,
    })
    const readSecondary = () => (fail ? Promise.reject(new Error('offline')) : Promise.resolve([]))
    const second = new QueryObserver(client, {
      queryKey: secondary,
      queryFn: readSecondary,
      initialData: [],
      staleTime: Infinity,
    })
    const off = [first.subscribe(() => {}), second.subscribe(() => {})]
    const online = onlineManager.isOnline()
    try {
      fail = mode === 'error'
      onlineManager.setOnline(mode !== 'paused')
      expect(await verifySnapshot(client, 'provider-cost-plans', 'p', [secondary])).toBe('stale')
      expect(pending.has('p')).toBe(true)
      await first.refetch()
      client.setQueryData(secondary, [])
      expect(pending.has('p')).toBe(true)
      fail = false
      onlineManager.setOnline(true)
      await client.cancelQueries({ queryKey: secondary })
      await second.refetch()
      expect(pending.has('p')).toBe(false)
    } finally {
      off.forEach((stop) => stop())
      client.clear()
      onlineManager.setOnline(online)
    }
  })
}
