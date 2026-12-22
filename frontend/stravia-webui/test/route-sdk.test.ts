import { afterEach, expect, test } from 'bun:test'
import { onlineManager, QueryClient, QueryObserver } from '@tanstack/svelte-query'
import {
  admin,
  commitRoute,
  rereadCommittedRoute,
  refreshProviderConnection,
  pendingProviderWrites,
} from '../src/lib/admin-client'
import { projectSnapshotStale } from '../src/lib/project-commit'

const originalFetch = globalThis.fetch
afterEach(() => {
  globalThis.fetch = originalFetch
})

test('route patch uses the public ID and preserves explicit clears; empty delete has no JSON body', async () => {
  const requests: unknown[] = []
  globalThis.fetch = Object.assign(
    async (url: RequestInfo | URL, init?: RequestInit) => {
      requests.push([String(url), init?.method, init?.body, new Headers(init?.headers).get('X-Stravia-CSRF')])
      return init?.method === 'DELETE'
        ? new Response(null, { status: 204 })
        : Response.json({ data: { model_id: 'A/a', id: 'record' } })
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
    async (url: RequestInfo | URL, init?: RequestInit) => {
      requests.push(`${init?.method} ${url}`)
      return Response.json({ message: 'Unavailable' }, { status: 503 })
    },
    { preconnect: originalFetch.preconnect },
  )
  try {
    await expect(rereadCommittedRoute(client, 'chat')).rejects.toBeDefined()
    expect(requests).toEqual(['GET /api/v1/models/chat'])
    for (const queryKey of [['models'], ['models', 'chat']]) {
      expect(await client.fetchQuery({ queryKey, queryFn: async () => 'fresh' })).toBe('fresh')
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
      queryFn: async (): Promise<string> => {
        throw new Error('read failed')
      },
    })
    const unsubscribe = observer.subscribe(() => {})
    const online = onlineManager.isOnline()
    let writes = 0
    let advanced = 0
    globalThis.fetch = Object.assign(
      async () => {
        writes++
        return Response.json(
          { code: 'BATCH_BIND_REFRESH_FAILED', message: 'Saved', commit_state: 'committed', retryable: false },
          { status: 500 },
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
      expect(projectSnapshotStale(client, queryKey, observer.getCurrentResult())).toBeTrue()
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
    expect(await client.fetchQuery({ queryKey, queryFn: async () => ({ models: [{ id: 'fresh' }] }) })).toEqual({
      models: [{ id: 'fresh' }],
    })
  } finally {
    client.clear()
  }
})

test('provider verification survives observer replacement and only a real list read clears it', async () => {
  const client = new QueryClient()
  const other = new QueryClient()
  const key = ['providers']
  try {
    pendingProviderWrites(client).add('a')
    pendingProviderWrites(client).add('b')
    client.setQueryData(key, [{ id: 'cached' }])
    await other.fetchQuery({ queryKey: key, queryFn: async () => [] })
    await client.fetchQuery({ queryKey: ['providers', 'a'], queryFn: async () => [] })
    await expect(
      client.fetchQuery({
        queryKey: key,
        queryFn: async () => {
          throw new Error('offline')
        },
        retry: false,
      }),
    ).rejects.toThrow('offline')
    expect([...pendingProviderWrites(client)]).toEqual(['a', 'b'])
    await client.fetchQuery({ queryKey: key, queryFn: async () => [{ id: 'a' }] })
    expect(pendingProviderWrites(client).size).toBe(0)
  } finally {
    client.clear()
    other.clear()
  }
})
