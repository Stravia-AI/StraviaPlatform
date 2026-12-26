import { rejects } from 'node:assert/strict'
import { afterEach, expect, test } from 'bun:test'
import { admin, pendingProviderWrites } from '../src/lib/admin-client'
import { QueryClient, QueryObserver } from '@tanstack/svelte-query'
import { commitSetting } from '../src/lib/components/settings/setting-write'
import { ProductUpdateController } from '../src/lib/product-update'
const original = globalThis.fetch
afterEach(() => {
  globalThis.fetch = original
})
function respond(send: (init?: RequestInit) => Response) {
  globalThis.fetch = Object.assign((_input: RequestInfo | URL, init?: RequestInit) => Promise.resolve(send(init)), {
    preconnect: original.preconnect,
  })
}
test('settings require a complete typed snapshot with the requested key and no credentials', async () => {
  const setting = {
    key: 'outbound_proxy',
    value: { proxies: [{ id: 'p', name: 'test', url: 'http://localhost', has_credentials: true }] },
  }
  for (const data of [
    {},
    { setting },
    { revision: 0, setting: { ...setting, key: 'log_retention_days' } },
    { revision: 0, setting: { ...setting, value: JSON.stringify(setting.value) } },
    {
      revision: 0,
      setting: { ...setting, value: { proxies: [{ ...setting.value.proxies[0], url: 'http://user@localhost' }] } },
    },
  ]) {
    respond(() => Response.json({ data }))
    await rejects(admin.settings.proxy())
  }
  respond(() => Response.json({ data: { revision: 0, setting } }))
  const proxy = await admin.settings.proxy()
  let submitted: unknown
  respond((init) => {
    if (typeof init?.body !== 'string') throw new TypeError('Expected JSON')
    submitted = JSON.parse(init.body)
    return Response.json({ data: { revision: 1, setting } })
  })
  expect((await admin.settings.saveProxy(proxy)).revision).toBe(1)
  expect(submitted).toEqual({
    revision: 0,
    setting: {
      key: 'outbound_proxy',
      value: { proxies: [{ id: 'p', name: 'test', url: 'http://localhost', keep_credentials: true }] },
    },
  })
})
test('hidden queries do not send a settings operation', async () => {
  let sent = 0
  respond(() => {
    sent++
    return new Response()
  })
  const c = new AbortController()
  c.abort()
  await rejects(admin.settings.proxy({ signal: c.signal }))
  await rejects(admin.settings.rpm(c.signal))
  await rejects(admin.updates.notes(undefined, c.signal))
  await rejects(admin.updates.get(c.signal))
  expect(sent).toBe(0)
})
test('an unauthorized initial status read never triggers another GET or automatic check', async () => {
  let calls = 0
  globalThis.fetch = Object.assign(
    (input: RequestInfo | URL) => {
      const path = input instanceof Request ? input.url : input.toString()
      if (path.endsWith('/auth/state')) return Promise.resolve(Response.json({ authenticated: false }))
      if (path.endsWith('/auth/refresh')) return Promise.resolve(new Response(null, { status: 503 }))
      calls++
      return Promise.resolve(Response.json({ code: 'unauthorized', commit_state: 'none' }, { status: 401 }))
    },
    { preconnect: original.preconnect },
  )
  const updates = new ProductUpdateController(admin.updates)
  await updates.load()
  await updates.automaticCheck()
  expect(calls).toBe(1)
  expect(updates.state.phase).toBe('error')
})
test('update snapshots reject impossible times, malformed translations and unchanged revisions', async () => {
  const valid = {
    revision: 3,
    current_version: '1.0.0',
    channel: 'release',
    check_status: 'idle',
    last_success_at: '2026-09-05T00:00:00Z',
    last_failure: null,
    available_update: null,
    skipped: false,
    download_supported: false,
  }
  for (const last_success_at of ['2026-02-30T00:00:00Z', 'not a date', '2026']) {
    respond(() => Response.json({ data: { ...valid, last_success_at } }))
    await rejects(admin.updates.get())
  }
  respond(() => Response.json({ data: valid }))
  await rejects(admin.updates.setChannel('release', 3))
  await rejects(admin.updates.skip(null, 3))
  expect((await admin.updates.skip(null, 2)).revision).toBe(3)
  for (const locales of ['notes', ['notes'], null, { en: 3 }]) {
    const entry = {
      version: '1',
      tag_name: 'v1',
      published_at: valid.last_success_at,
      release_url: '',
      format: 'md',
      default_locale: 'en',
      prerelease: false,
      locales,
    }
    respond(() => Response.json({ data: { ...valid, target_version: null, entries: [entry] } }))
    await rejects(admin.updates.notes())
  }
})
for (const failure of [
  { status: 409, commit_state: 'none' },
  { status: 500, commit_state: 'unknown' },
])
  test(`RPM ${failure.status} verification never holds a queued save open`, async () => {
    const client = new QueryClient()
    const key = 'rpm_admission'
    const pending = pendingProviderWrites(client, 'setting')
    const gate = Promise.withResolvers<number>()
    const started = Promise.withResolvers<void>()
    const readback = () => {
      started.resolve()
      return gate.promise
    }
    const observer = new QueryObserver(client, {
      queryKey: ['setting', key],
      initialData: 1,
      staleTime: Infinity,
      queryFn: readback,
    })
    const stop = observer.subscribe(() => {})
    try {
      await rejects(
        commitSetting(client, 'setting', key, () => Promise.reject(Object.assign(new Error('write failed'), failure))),
      )
      await started.promise
      let writes = 0
      const save = () => Promise.resolve(++writes)
      await rejects(commitSetting(client, 'setting', key, save))
      expect(writes).toBe(0)
      expect(await commitSetting(client, 'setting', 'log_retention_days', save)).toBe(1)
      gate.resolve(2)
      await client.getQueryCache().find({ queryKey: ['setting', key] })?.promise
      expect(pending.has(key)).toBe(false)
      expect(await commitSetting(client, 'setting', key, save)).toBe(2)
    } finally {
      stop()
      client.clear()
    }
  })
