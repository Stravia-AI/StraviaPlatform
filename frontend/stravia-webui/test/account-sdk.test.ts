import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryObserver } from '@tanstack/svelte-query'
import {
  accountNeedsVerification,
  admin,
  pendingProviderWrites,
  workerNeedsVerification,
  verifyProviderSnapshot,
} from '../src/lib/admin-client'

const originalFetch = globalThis.fetch
afterEach(() => {
  globalThis.fetch = originalFetch
})

test('a conflict requires a new baseline even when this request did not commit', () => {
  const conflict = { status: 409, code: 'resource_in_use', commit_state: 'none' }
  expect(accountNeedsVerification(conflict)).toBe(true)
  expect(workerNeedsVerification(conflict)).toBe(false)
  expect(accountNeedsVerification({ status: 400, commit_state: 'none' })).toBe(false)
})

test('currency verification rejects incomplete balances and mixed success envelopes', async () => {
  const key = {
    id: 'k',
    project_id: 'p',
    rpm_limit: null,
    spend_limit: null,
    spend_available: null,
    spend_reset_policy: null,
    spend: { spent: '0', reset_at: null, next_reset_at: null },
  }
  let item = key
  let mixed = true
  globalThis.fetch = Object.assign(
    (input: RequestInfo | URL) => {
      const url = input instanceof Request ? input.url : input.toString()
      return Promise.resolve(
        Response.json(
          url.includes('/stats/')
            ? mixed
              ? { error: { code: 'BAD' }, data: [] }
              : { data: [] }
            : { data: { items: [item], total: 1 } },
        ),
      )
    },
    { preconnect: originalFetch.preconnect },
  )
  const client = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: Infinity } } })
  const primary = new QueryObserver(client, {
    queryKey: ['currency'],
    initialData: null,
    queryFn: () => Promise.resolve(null),
  })
  const keys = new QueryObserver(client, { queryKey: ['api-keys'], initialData: [], queryFn: admin.apiKeys.list })
  const stats = new QueryObserver(client, {
    queryKey: ['stats-series'],
    initialData: [],
    queryFn: () => admin.stats.series(),
  })
  const stop = [primary.subscribe(() => {}), keys.subscribe(() => {}), stats.subscribe(() => {})]
  const verify = () => verifyProviderSnapshot(client, 'currency', 'custom', [['api-keys'], ['stats-series']])
  const pending = pendingProviderWrites(client, 'currency')
  try {
    expect(await verify()).toBe('stale')
    expect(stats.getCurrentResult().isRefetchError).toBe(true)
    expect(pending.has('custom')).toBe(true)
    mixed = false
    expect(await verify()).toBe('refreshed')
    for (const field of ['spend_available', 'spend_reset_policy', 'reset_at', 'next_reset_at']) {
      item = structuredClone(key)
      Reflect.deleteProperty(field.endsWith('_at') ? item.spend : item, field)
      expect(await verify()).toBe('stale')
      expect(pending.has('custom')).toBe(true)
      item = key
      expect(await verify()).toBe('refreshed')
    }
  } finally {
    stop.forEach((off) => off())
    client.clear()
  }
})
test('invalid account, key and stats snapshots cannot verify a write', async () => {
  const { readPreferences } = await import('../src/lib/account-preferences')
  let data: unknown
  globalThis.fetch = Object.assign(() => Promise.resolve(Response.json({ data })), {
    preconnect: originalFetch.preconnect,
  })
  const prefs = {
    owner: 'a',
    theme: null,
    palette: null,
    locale: null,
    number_scale: null,
    background: null,
    custom: null,
    experimental: null,
  }
  for (const field of ['theme', 'palette', 'locale', 'number_scale', 'background']) {
    data = { ...prefs, [field]: 'invalid' }
    expect(await readPreferences().catch((error: unknown) => error)).toBeInstanceOf(Error)
  }
  data = { ...prefs, custom: { revision: 'a', name: 'a', highlight: -1, position: 0 } }
  expect(await readPreferences().catch((error: unknown) => error)).toBeInstanceOf(Error)
  for (const rate of ['0', '-1', 'NaN', '1e2', 'Infinity']) {
    data = { custom: { symbol: 'A', configured_at: '2026-01-01T00:00:00Z', first_rate: '1', usd_rate: rate } }
    expect(await admin.currency.get().catch((error: unknown) => error)).toBeInstanceOf(Error)
  }
  for (const day of [-1, 0, 32]) {
    data = {
      user_id: 'a',
      can_manage: true,
      spend_limit: '10',
      spend_available: '9',
      spend: { spent: '1', reset_at: null, next_reset_at: null },
      spend_reset_policy: { type: 'monthly', day, time: '12:00', timezone: 'UTC' },
    }
    expect(await admin.userSpend.get().catch((error: unknown) => error)).toBeInstanceOf(Error)
  }
  for (data of [
    { items: [null], total: 1 },
    { items: [], total: -1 },
    { items: [{}], total: 1 },
  ])
    expect(await admin.apiKeys.list().catch((error: unknown) => error)).toBeInstanceOf(Error)
  for (data of [[null], [{}], [{ request_count: -1 }]])
    for (const read of [admin.stats.series, admin.stats.models, admin.stats.apiKeys, admin.stats.providers])
      expect(await read().catch((error: unknown) => error)).toBeInstanceOf(Error)
  const client = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: Infinity } } })
  const main = new QueryObserver(client, {
    queryKey: ['currency'],
    initialData: null,
    queryFn: () => Promise.resolve(null),
  })
  const secondary = new QueryObserver(client, { queryKey: ['api-keys'], initialData: [], queryFn: admin.apiKeys.list })
  const stop = [main.subscribe(() => {}), secondary.subscribe(() => {})]
  try {
    data = { items: [], total: -1 }
    expect(await verifyProviderSnapshot(client, 'currency', 'custom', [['api-keys']])).toBe('stale')
    const pending = pendingProviderWrites(client, 'currency')
    expect(pending.has('custom')).toBe(true)
    data = { items: [], total: 0 }
    await secondary.refetch()
    expect(pending.has('custom')).toBe(false)
  } finally {
    stop.forEach((off) => off())
    client.clear()
  }
})
