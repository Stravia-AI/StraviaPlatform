import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryObserver } from '@tanstack/svelte-query'
import { changeWorkerSlot, refreshWorkerSwitch, workerSwitchPending } from '../src/lib/admin-client'

const originalFetch = globalThis.fetch
afterEach(() => {
  globalThis.fetch = originalFetch
})

for (const intent of [{ kind: 'release' }, { kind: 'switch', target: 'target' }] as const) {
  for (const commit_state of ['committed', 'unknown']) {
    test(`worker slot ${intent.kind} ${commit_state} cannot replay until a real workers read succeeds`, async () => {
      const client = new QueryClient()
      const queryKey = ['workers']
      let reads = 0
      let online = false
      const readWorkers = () => {
        reads++
        return online ? 'verified' : Promise.reject<string>(new Error('offline'))
      }
      const observer = new QueryObserver(client, {
        queryKey,
        initialData: 'old',
        staleTime: Infinity,
        retry: false,
        queryFn: readWorkers,
      })
      const unsubscribe = observer.subscribe(() => {})
      const writes: string[] = []
      globalThis.fetch = Object.assign(
        (url: RequestInfo | URL, init?: RequestInit) => {
          writes.push(`${init?.method} ${url instanceof Request ? url.url : url.toString()}`)
          return Promise.resolve(
            Response.json(
              { code: 'INTERNAL_ERROR', message: 'Verify', commit_state, retryable: false },
              { status: 500 },
            ),
          )
        },
        { preconnect: originalFetch.preconnect },
      )
      try {
        expect(await changeWorkerSlot(client, 'current', intent)).toBe('stale')
        expect(reads).toBe(1)
        unsubscribe()
        client.setQueryData(queryKey, 'optimistic')
        expect(workerSwitchPending(client)).toBeTrue()
        expect(await changeWorkerSlot(client, 'current', intent)).toBe('stale')
        const resume = observer.subscribe(() => {})
        try {
          online = true
          await refreshWorkerSwitch(client)
          expect(client.getQueryData(queryKey)).toBe('verified')
          expect(workerSwitchPending(client)).toBeFalse()
          expect(writes).toEqual([
            intent.kind === 'release'
              ? 'POST /api/v1/workers/current/disable'
              : 'POST /api/v1/workers/actions/switch-remote',
          ])
        } finally {
          resume()
        }
      } finally {
        unsubscribe()
        client.clear()
      }
    })
  }
}
