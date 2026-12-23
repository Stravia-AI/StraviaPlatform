import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryObserver } from '@tanstack/svelte-query'
import {
  changeWorkerSlot,
  runWorkerWrite,
  workerWriteGuard,
  refreshWorkerSwitch,
  workerSwitchPending,
  refreshRotatedCredential,
  verifyWorkerFailure,
} from '../src/lib/admin-client'

for (const commit_state of ['committed', 'unknown', 'partial']) {
  test(`component ${commit_state}: stale reads and manual cache writes cannot unlock the original worker`, async () => {
    const client = new QueryClient()
    const queryKey = ['worker-components', 'a']
    const locked = workerWriteGuard(client, 'worker-components')
    let online = false
    const readComponents = () => (online ? 'verified' : Promise.reject<string>(new Error('offline')))
    const observer = new QueryObserver(client, {
      queryKey,
      initialData: 'old',
      staleTime: Infinity,
      retry: false,
      queryFn: readComponents,
    })
    const unsubscribe = observer.subscribe(() => {})
    try {
      let writes = 0
      const change = () =>
        runWorkerWrite(client, 'worker-components', 'a', () => {
          writes++
          return Promise.reject(Object.assign(new Error('Verify'), { status: 500, commit_state }))
        })
      expect(await change().catch((error: unknown) => error)).toMatchObject({ commit_state })
      client.setQueryData(queryKey, 'manual')
      expect(locked('a')).toBeTrue()
      expect(locked('b')).toBeFalse()
      await change()
      expect(writes).toBe(1)
      online = true
      await observer.refetch()
      expect(locked('a')).toBeFalse()
    } finally {
      unsubscribe()
      client.clear()
    }
  })
}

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

test('successful rotation stays locked when its read returns commit_state none', async () => {
  const client = new QueryClient()
  let online = false
  const list = new QueryObserver(client, {
    queryKey: ['workers'],
    initialData: ['current'],
    staleTime: Infinity,
    retry: false,
    queryFn: () => ['current'],
  })
  const readDetail = () =>
    online ? 'rotated' : Promise.reject<string>(Object.assign(new Error('read failed'), { commit_state: 'none' }))
  const detail = new QueryObserver(client, {
    queryKey: ['worker', 'current'],
    initialData: 'old',
    staleTime: Infinity,
    retry: false,
    queryFn: readDetail,
  })
  const endList = list.subscribe(() => {})
  let endDetail = detail.subscribe(() => {})
  try {
    expect(await refreshRotatedCredential(client, 'current')).toBeFalse()
    endDetail()
    expect(workerSwitchPending(client, 'current')).toBeTrue()
    expect(workerSwitchPending(client, 'other')).toBeFalse()
    await client.fetchQuery({ queryKey: ['worker', 'other'], queryFn: () => 'other' })
    client.setQueryData(['worker', 'current'], 'SSE')
    endDetail = detail.subscribe(() => {})
    expect(workerSwitchPending(client, 'current')).toBeTrue()
    expect(workerSwitchPending(client)).toBeTrue()
    online = true
    await detail.refetch()
    expect(workerSwitchPending(client)).toBeFalse()
    expect(client.getQueryData(['worker', 'current'])).toBe('rotated')
  } finally {
    endList()
    endDetail()
    client.clear()
  }
})

for (const remount of [false, true]) {
  test(`automatic detail 404 on ${remount ? 'remount' : 'initial verification'} clears only the missing worker`, async () => {
    const client = new QueryClient()
    let reads = 0
    const readList = () => {
      reads++
      return ['C']
    }
    const list = new QueryObserver(client, {
      queryKey: ['workers'],
      initialData: ['A', 'C'],
      queryFn: readList,
      staleTime: Infinity,
      retry: false,
    })
    const endList = list.subscribe(() => {})
    let missing = !remount
    const readDetail = () =>
      Promise.reject<string>(Object.assign(new Error('detail unavailable'), { status: missing ? 404 : 500 }))
    const detail = new QueryObserver(client, {
      queryKey: ['worker', 'A'],
      initialData: 'old',
      queryFn: readDetail,
      staleTime: Infinity,
      retry: false,
    })
    let endDetail = detail.subscribe(() => {})
    try {
      await refreshRotatedCredential(client, 'C')
      const before = reads
      await refreshRotatedCredential(client, 'A')
      if (remount) {
        endDetail()
        expect(workerSwitchPending(client, 'A')).toBeTrue()
        missing = true
        endDetail = detail.subscribe(() => {})
        await client
          .getQueryCache()
          .find({ queryKey: ['worker', 'A'] })
          ?.promise?.catch(() => undefined)
      }
      expect(workerSwitchPending(client, ['A', 'B'])).toBeFalse()
      expect(workerSwitchPending(client, 'C')).toBeTrue()
      expect(client.getQueryData(['worker', 'A'])).toBeNull()
      expect(reads).toBeGreaterThan(before + 1)
    } finally {
      endDetail()
      endList()
      client.clear()
    }
  })
}

for (const commit_state of ['committed', 'unknown']) {
  test(`rotation ${commit_state} retains the exact detail lock after GC, including a deleted worker`, async () => {
    const client = new QueryClient()
    let listReads = 0
    const readList = () => {
      listReads++
      return ['B']
    }
    const list = new QueryObserver(client, {
      queryKey: ['workers'],
      initialData: ['A', 'B'],
      queryFn: readList,
      staleTime: Infinity,
      retry: false,
    })
    const detail = new QueryObserver(client, {
      queryKey: ['worker', 'A'],
      initialData: 'old',
      staleTime: Infinity,
      retry: false,
      queryFn: () => Promise.reject<string>(new Error('offline')),
    })
    const endList = list.subscribe(() => {})
    const endDetail = detail.subscribe(() => {})
    const reads: string[] = []
    globalThis.fetch = Object.assign(
      (url: RequestInfo | URL) => {
        reads.push(url instanceof Request ? url.url : url.toString())
        return Promise.resolve(
          commit_state === 'committed'
            ? Response.json({ data: { id: 'A' } })
            : Response.json({ message: 'deleted', code: 'worker_not_found', commit_state: 'none' }, { status: 404 }),
        )
      },
      { preconnect: originalFetch.preconnect },
    )
    try {
      await verifyWorkerFailure(client, { status: 500, commit_state }, 'A', 'rotation')
      endDetail()
      client.removeQueries({ queryKey: ['worker', 'A'] })
      expect(workerSwitchPending(client, 'A')).toBeTrue()
      expect(workerSwitchPending(client, 'B')).toBeFalse()
      const before = listReads
      await refreshWorkerSwitch(client)
      expect(reads).toEqual(['/api/v1/workers/A'])
      expect(workerSwitchPending(client, 'A')).toBeFalse()
      if (commit_state === 'unknown') expect(listReads).toBeGreaterThan(before)
      else expect(client.getQueryData(['worker', 'A'])).toEqual({ id: 'A' })
    } finally {
      endDetail()
      endList()
      client.clear()
    }
  })
}
