import { afterEach, expect, test } from 'bun:test'
import { onlineManager, QueryClient, QueryObserver } from '@tanstack/svelte-query'
import { admin, commitRoute, rereadCommittedRoute } from '../src/lib/admin-client'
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
      expect(projectSnapshotStale(client, queryKey, observer.getCurrentResult())).toBeTrue()
      expect([writes, advanced]).toEqual([1, 1])
    } finally {
      unsubscribe()
      client.clear()
      onlineManager.setOnline(online)
    }
  })
}
