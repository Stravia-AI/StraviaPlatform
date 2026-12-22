import { afterEach, expect, test } from 'bun:test'
import { admin } from '../src/lib/admin-client'
import { onlineManager, QueryClient, QueryObserver } from '@tanstack/svelte-query'
import { projectSnapshotStale, recoverCommittedProject, refreshProject } from '../src/lib/project-commit'
import { decodeAdmin, isResourceConflictError } from '../src/lib/auth'

const originalFetch = globalThis.fetch
afterEach(() => {
  globalThis.fetch = originalFetch
})

test('project updates preserve an explicit null, encode the ID, and retain browser authentication', async () => {
  let observed: RequestInit | undefined
  let url: string | undefined
  globalThis.fetch = Object.assign(
    async (input: RequestInfo | URL, init?: RequestInit) => {
      url = String(input)
      observed = init
      return Response.json({ data: { id: 'team / a', icon: 'orbit', rpm_limit: null } })
    },
    { preconnect: originalFetch.preconnect },
  )
  const project = await admin.projects.update('team / a', { rpm_limit: null })
  expect(project.rpm_limit).toBeNull()
  expect(url).toBe('/api/v1/projects/team%20%2F%20a')
  expect(observed?.credentials).toBe('same-origin')
  expect(observed?.method).toBe('PATCH')
  expect(observed?.body).toBe('{"rpm_limit":null}')
  const headers = new Headers(observed?.headers)
  expect(headers.get('X-Stravia-CSRF')).toBe('1')
  expect(headers.has('Authorization')).toBeFalse()
})

test('a committed project change remains distinguishable from a pre-write rejection', async () => {
  const failure = { code: 'PROJECT_COMMITTED', message: 'Reload projects', commit_state: 'committed', retryable: false }
  globalThis.fetch = Object.assign(async () => Response.json(failure, { status: 500 }), {
    preconnect: originalFetch.preconnect,
  })
  await expect(admin.projects.delete('team')).rejects.toMatchObject(failure)
})

test('resource conflicts retain blockers and commit metadata, pre-write rejection keeps the draft', async () => {
  const failure = {
    code: 'resource_in_use',
    message: 'Assigned',
    commit_state: 'none',
    retryable: false,
    field: 'id',
    blockers: [{ kind: 'api_key', id: 'one', label: 'Assigned', detail: null }],
  }
  const error: unknown = await decodeAdmin(Response.json(failure, { status: 409 })).catch((cause: unknown) => cause)
  expect(isResourceConflictError(error)).toBeTrue()
  expect(error).toMatchObject(failure)
  const client = new QueryClient()
  client.setQueryData(['projects'], ['team'])
  expect(
    await recoverCommittedProject(error, client, { action: 'delete', id: 'team' }, () => {
      throw new Error('should keep the draft')
    }),
  ).toBe('uncommitted')
  expect(client.getQueryState(['projects'])?.isInvalidated).toBeFalse()
  client.clear()
})

test('committed reset dismisses confirmation and invalidates the affected project and list only', async () => {
  const client = new QueryClient()
  for (const key of [['projects'], ['project', 'team'], ['project', 'other']]) client.setQueryData(key, 'cached')
  let open = true
  const handled = await recoverCommittedProject(
    { commit_state: 'committed' },
    client,
    { action: 'reset', id: 'team' },
    () => {
      open = false
    },
  )
  expect(handled).toBe('refreshed')
  expect(open).toBeFalse()
  expect(client.getQueryState(['projects'])?.isInvalidated).toBeTrue()
  expect(client.getQueryState(['project', 'team'])?.isInvalidated).toBeTrue()
  expect(client.getQueryState(['project', 'other'])?.isInvalidated).toBeFalse()
  client.clear()
})

for (const action of ['update', 'delete'] as const) {
  test(`committed ${action} keeps the paused snapshot locked through reconnect until GET succeeds`, async () => {
    const client = new QueryClient()
    const online = onlineManager.isOnline()
    const queryKey = action === 'delete' ? ['projects'] : ['project', 'team']
    const read = Promise.withResolvers<string>()
    const started = Promise.withResolvers<void>()
    const finished = Promise.withResolvers<void>()
    const observer = new QueryObserver(client, {
      queryKey,
      initialData: 'A',
      staleTime: Infinity,
      retry: false,
      queryFn: () => {
        started.resolve()
        return read.promise
      },
    })
    const stale = () => projectSnapshotStale(client, queryKey, observer.getCurrentResult())
    client.mount()
    const unsubscribe = observer.subscribe((result) => {
      if (result.data === 'B') finished.resolve()
    })
    try {
      onlineManager.setOnline(false)
      expect(await refreshProject(client, { action, id: 'team' })).toBe('stale')
      expect(observer.getCurrentResult().fetchStatus).toBe('paused')
      expect(stale()).toBeTrue()
      onlineManager.setOnline(true)
      await started.promise
      expect(observer.getCurrentResult()).toMatchObject({
        fetchStatus: 'fetching',
        data: 'A',
        isRefetchError: false,
        isPaused: false,
      })
      expect(stale()).toBeTrue()
      read.resolve('B')
      await finished.promise
      expect(observer.getCurrentResult().data).toBe('B')
      expect(stale()).toBeFalse()
    } finally {
      unsubscribe()
      client.unmount()
      client.clear()
      onlineManager.setOnline(online)
    }
  })
  test(`committed ${action} reports a failed read even with a cached snapshot`, async () => {
    const client = new QueryClient()
    const queryKey = action === 'delete' ? ['projects'] : ['project', 'team']
    const observer = new QueryObserver(client, {
      queryKey,
      initialData: 'A',
      staleTime: Infinity,
      retry: false,
      queryFn: async () => {
        throw new Error('offline')
      },
    })
    const unsubscribe = observer.subscribe(() => {})
    let closed = false
    try {
      expect(
        await recoverCommittedProject({ commit_state: 'committed' }, client, { action, id: 'team' }, () => {
          closed = true
        }),
      ).toBe('stale')
      expect(closed).toBeTrue()
      expect(observer.getCurrentResult()).toMatchObject({ data: 'A', isRefetchError: true })
    } finally {
      unsubscribe()
      client.clear()
    }
  })
}
