import { isCommitted, refreshSnapshots, snapshotStale } from '#lib/resource-writes.js'
import { afterEach, expect, test } from 'bun:test'
import { projectCapabilitiesFixture } from '../e2e/prepare-app'
import { admin } from '../src/lib/admin-client'
import { adminSdk } from '../src/lib/admin-sdk'
import { cliDecideApproval, cliInspectApproval } from '../src/lib/generated/admin/index'
import { onlineManager, QueryClient, QueryObserver } from '@tanstack/svelte-query'
import { recoverCommittedProject, refreshProject } from '../src/lib/project-commit'
import { decodeAdmin, isResourceConflictError } from '../src/lib/auth'

const originalFetch = globalThis.fetch
const requestUrl = (input: RequestInfo | URL) => (input instanceof Request ? input.url : String(input))
afterEach(() => {
  globalThis.fetch = originalFetch
})

test('approval SDK leaves 401 recovery to the page and never repeats a decision', async () => {
  const calls: string[] = []
  globalThis.fetch = Object.assign(
    (input: RequestInfo | URL, init?: RequestInit) => {
      calls.push(`${init?.method} ${requestUrl(input)}`)
      if (init?.method === 'POST') expect(new Headers(init.headers).get('x-stravia-csrf')).toBe('1')
      return Promise.resolve(Response.json({ error: 'unauthorized' }, { status: 401 }))
    },
    { preconnect: originalFetch.preconnect },
  )
  const options = { ...adminSdk, path: { id: 'review' } }
  await Promise.resolve(expect(cliInspectApproval(options)).rejects.toMatchObject({ status: 401 }))
  await Promise.resolve(
    expect(cliDecideApproval({ ...options, body: { approved: true } })).rejects.toMatchObject({ status: 401 }),
  )
  expect(calls).toEqual(['GET /api/v1/cli/v2/approvals/review', 'POST /api/v1/cli/v2/approvals/review'])
})

test('project updates preserve an explicit null, encode the ID, and retain browser authentication', async () => {
  let observed: RequestInit | undefined
  let url: string | undefined
  globalThis.fetch = Object.assign(
    (input: RequestInfo | URL, init?: RequestInit) => {
      url = requestUrl(input)
      observed = init
      return Promise.resolve(Response.json({ data: { id: 'team / a', icon: 'orbit', rpm_limit: null } }))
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
  globalThis.fetch = Object.assign(() => Promise.resolve(Response.json(failure, { status: 500 })), {
    preconnect: originalFetch.preconnect,
  })
  await Promise.resolve(expect(admin.projects.delete('team')).rejects.toMatchObject(failure))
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
    const readSnapshot = () => {
      started.resolve()
      return read.promise
    }
    const observer = new QueryObserver(client, {
      queryKey,
      initialData: 'A',
      staleTime: Infinity,
      retry: false,
      queryFn: readSnapshot,
    })
    const stale = () => snapshotStale(client, queryKey, observer.getCurrentResult())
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
      queryFn: () => Promise.reject(new Error('offline')),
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

test('key selectors consume pages and only explicit actions deliver secrets', async () => {
  const seen: string[] = []
  const secret = crypto.randomUUID()
  globalThis.fetch = Object.assign(
    (input: RequestInfo | URL, init?: RequestInit) => {
      const url = requestUrl(input)
      seen.push(`${init?.method} ${url}`)
      if (init?.method === 'POST') expect(new Headers(init.headers).get('X-Stravia-CSRF')).toBe('1')
      const preview = { id: 'a', key_preview: '••••••••' }
      return Promise.resolve(
        Response.json({
          data:
            url.includes('/reveal') || url.includes('/rotate')
              ? { key: secret }
              : url.includes('/api-keys/')
                ? preview
                : { items: [preview], total: 1 },
        }),
      )
    },
    { preconnect: originalFetch.preconnect },
  )
  expect(await admin.apiKeys.listByProject('team')).toMatchObject([{ id: 'a', key_preview: '••••••••' }])
  expect(await admin.apiKeys.get('team', 'a')).not.toHaveProperty('key')
  await admin.apiKeys.update('a', { rpm_limit: null }, 'team')
  expect(await admin.apiKeys.reveal('a', 'team')).toBe(secret)
  expect(await admin.apiKeys.rotate('a', secret, 'team')).toBe(secret)
  await admin.apiKeys.rebind('a', 'new')
  expect(seen).toEqual([
    'GET /api/v1/api-keys?project_id=team',
    'GET /api/v1/api-keys/a?project_id=team',
    'PATCH /api/v1/api-keys/a?project_id=team',
    'POST /api/v1/api-keys/a/reveal?project_id=team',
    'POST /api/v1/api-keys/a/rotate?project_id=team',
    'POST /api/v1/api-keys/a/rebind',
  ])
})
test('project capabilities and redaction use encoded project and rule IDs', async () => {
  const seen: string[] = []
  globalThis.fetch = Object.assign(
    (input: RequestInfo | URL, init?: RequestInit) => {
      const url = requestUrl(input)
      seen.push(`${init?.method} ${url}`)
      if (init?.method === 'DELETE') return Promise.resolve(Response.json({ ok: true }))
      return Promise.resolve(
        Response.json({ data: url.endsWith('/capabilities') ? projectCapabilitiesFixture('a/b') : {} }),
      )
    },
    { preconnect: originalFetch.preconnect },
  )
  const rule = { name: 'example', description: '', enabled: true, spec: { mode: 'simple' as const, text: 'test' } }
  const { customRules } = admin.projects.redaction
  await admin.projects.effectiveConfig('a/b')
  await customRules.list('a/b')
  await customRules.create('a/b', rule)
  await customRules.update('a/b', 'c/d', rule)
  await customRules.delete('a/b', 'c/d')
  await admin.projects.redaction.test('a/b', 'test')
  const base = '/api/v1/projects/a%2Fb'
  const rules = base + '/redaction/custom-rules'
  expect(seen).toEqual([
    `GET ${base}/capabilities`,
    `GET ${rules}`,
    `POST ${rules}`,
    `PUT ${rules}/c%2Fd`,
    `DELETE ${rules}/c%2Fd`,
    `POST ${base}/redaction/test`,
  ])
})

for (const queryKey of [
  ['api-keys', { projectId: 'one' }],
  ['project-effective-config', 'one'],
  ['project-redaction-custom-rules', 'one'],
] as const) {
  test(`committed ${queryKey[0]} locks invalidated snapshots during offline and failed refresh`, async () => {
    const client = new QueryClient()
    const online = onlineManager.isOnline()
    const failed = Promise.withResolvers<void>()
    const observer = new QueryObserver(client, {
      queryKey,
      initialData: 'old',
      staleTime: Infinity,
      retry: false,
      queryFn: () => Promise.reject(new Error('read failed')),
    })
    client.mount()
    const unsubscribe = observer.subscribe((state) => {
      if (state.isRefetchError) failed.resolve()
    })
    try {
      expect(isCommitted({ commit_state: 'committed' })).toBeTrue()
      expect(isCommitted({ commit_state: 'unknown' })).toBeFalse()
      onlineManager.setOnline(false)
      expect(await refreshSnapshots(client, [[queryKey[0]]])).toBe('stale')
      expect(snapshotStale(client, queryKey, observer.getCurrentResult())).toBeTrue()
      onlineManager.setOnline(true)
      await failed.promise
      expect(snapshotStale(client, queryKey, observer.getCurrentResult())).toBeTrue()
    } finally {
      unsubscribe()
      client.unmount()
      client.clear()
      onlineManager.setOnline(online)
    }
  })
}
