import { describe, expect, test } from 'bun:test'
import { QueryClient } from '@tanstack/svelte-query'

import {
  ProviderAllowanceReadController,
  type ProviderAllowanceReadApi,
  type ProviderAllowanceReadSnapshot,
} from '../src/lib/provider-allowance-read'
import type { Provider, ProviderAllowanceSnapshot, ProviderAllowanceTarget } from '../src/lib/types'

interface Deferred<T> {
  promise: Promise<T>
  resolve(value: T): void
  reject(reason?: unknown): void
}

function target(id: string, refreshing = true): ProviderAllowanceTarget {
  return {
    provider_id: id,
    provider_name: id,
    catalog_provider_id: 'test-vendor',
    channel: 'default',
    guard_supported: true,
    suspension: null,
    refreshing,
  }
}

function allowance(id: string, plan = 'confirmed'): ProviderAllowanceSnapshot {
  const fields = target(id)
  return {
    ...fields,
    plan_label: plan,
    status: 'fresh',
    missing_guarded_keys: ['missing'],
    allowances: [
      {
        key: 'quota',
        guarded: true,
        label: 'Quota',
        kind: 'quota_window',
        remaining: { value: 10, unit: 'requests' },
        forecast: { status: 'no_risk' },
      },
    ],
    models: [],
  }
}

function invalidAllowance(id: string): ProviderAllowanceSnapshot {
  return {
    ...allowance(id),
    status: 'error',
    error: {
      category: 'authentication',
      message: 'Credential invalid; allowance fetching is paused until the credential is updated.',
    },
  }
}

function harness(
  ids: string[],
  overrides: Partial<ProviderAllowanceReadApi> = {},
  staleTime = 0,
  storage?: Pick<Storage, 'getItem' | 'setItem' | 'removeItem'>,
) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: Infinity, staleTime } } })
  const calls = { reads: [] as string[], refreshes: [] as string[], guards: [] as { id: string; keys: string[] }[] }
  const deferreds: { finish(): void }[] = []
  function deferred<T>(fallback: T) {
    const request = Promise.withResolvers<T>()
    deferreds.push({ finish: () => request.resolve(fallback) })
    return request
  }
  const providers: Array<Pick<Provider, 'id' | 'credential_status'>> = ids.map((id) => ({
    id,
    credential_status: 'ok',
  }))
  const listeners = new Set<() => void>()
  const guardInvoked = Promise.withResolvers<void>()
  const batchInvoked = Promise.withResolvers<void>()
  let notifications = 0
  const controller = new ProviderAllowanceReadController({
    client,
    storage,
    now: () => 4_000_000_000_000,
    api: {
      providers: overrides.providers ?? (() => Promise.resolve(providers)),
      list: overrides.list ?? (() => Promise.resolve(ids.map((id) => target(id)))),
      get: (id) => {
        calls.reads.push(id)
        return overrides.get?.(id) ?? Promise.resolve(allowance(id))
      },
      refresh: (id) => {
        calls.refreshes.push(id)
        if (calls.refreshes.length === ids.length) batchInvoked.resolve()
        return overrides.refresh?.(id) ?? Promise.resolve(allowance(id, 'refreshed'))
      },
      reset: overrides.reset ?? (() => Promise.resolve({ outcome: 'reset' })),
      replaceGuards: (id, keys) => {
        calls.guards.push({ id, keys })
        guardInvoked.resolve()
        return (
          overrides.replaceGuards?.(id, keys) ?? Promise.resolve({ keys, target: { ...target(id), refreshing: true } })
        )
      },
    },
    onSnapshot: () => {
      notifications += 1
      for (const listener of [...listeners]) listener()
    },
  })
  function waitFor(predicate: (snapshot: ProviderAllowanceReadSnapshot) => boolean): Promise<void> {
    if (predicate(controller.snapshot)) return Promise.resolve()
    const signal = Promise.withResolvers<void>()
    const listener = () => {
      if (!predicate(controller.snapshot)) return
      listeners.delete(listener)
      signal.resolve()
    }
    listeners.add(listener)
    return signal.promise
  }
  function entry(id: string) {
    const result = controller.snapshot.entries.find((entry) => entry.target.provider_id === id)
    if (!result) throw new Error(`Missing allowance entry ${id}`)
    return result
  }
  async function ready() {
    controller.start()
    await waitFor(
      (snapshot) =>
        snapshot.entries.length === ids.length && snapshot.entries.every((entry) => entry.snapshot && !entry.pending),
    )
  }
  async function cleanup() {
    controller.dispose()
    for (const request of deferreds) request.finish()
    await client.cancelQueries()
    client.clear()
  }
  return {
    client,
    controller,
    calls,
    deferred,
    waitFor,
    entry,
    ready,
    cleanup,
    guardInvoked,
    batchInvoked,
    notifications: () => notifications,
  }
}

describe('provider allowance reset', () => {
  function resetAllowance(id: string): ProviderAllowanceSnapshot {
    return {
      ...allowance(id),
      resets: {
        remaining: 2,
        grants: [
          { id: 'grant', label: 'Grant', remaining: 1, usable: true, expires_at: null, unavailable_reason: null },
          { id: 'other', label: 'Other', remaining: 1, usable: true, expires_at: null, unavailable_reason: null },
        ],
      },
    }
  }

  function storage() {
    const values = new Map<string, string>()
    return {
      getItem: (key: string) => values.get(key) ?? null,
      setItem: (key: string, value: string) => {
        values.set(key, value)
      },
      removeItem: (key: string) => {
        values.delete(key)
      },
    }
  }

  test('blocks double submission and reports success separately from refresh failure', async () => {
    const pending = Promise.withResolvers<{ outcome: 'reset' }>()
    const invoked = Promise.withResolvers<void>()
    const refreshError = new Error('refresh failed')
    const requests: string[] = []
    const h = harness(
      ['one'],
      {
        get: (id) => Promise.resolve(resetAllowance(id)),
        reset: async (_id, request) => {
          requests.push(request.request_id)
          invoked.resolve()
          return pending.promise
        },
        refresh: () => Promise.reject(refreshError),
      },
      0,
      storage(),
    )
    try {
      await h.ready()
      await h.waitFor(() => h.entry('one').canReset)
      const first = h.controller.resetProvider('one', 'grant')
      await invoked.promise
      expect(h.entry('one').resetting).toBe(true)
      expect(await h.controller.resetProvider('one', 'grant')).toEqual({ status: 'ignored' })
      pending.resolve({ outcome: 'reset' })
      expect(await first).toEqual({ status: 'completed', outcome: 'reset', refreshError })
      expect(requests).toHaveLength(1)
      expect(h.calls.refreshes).toEqual(['one'])
      expect(h.entry('one').canReset).toBe(false)
    } finally {
      await h.cleanup()
    }
  })

  test('does not submit stale, unsupported, unusable or unpersisted resets', async () => {
    const requests: string[] = []
    const h = harness(
      ['one'],
      {
        get: (id) => Promise.resolve(resetAllowance(id)),
        reset: (_id, request) => {
          requests.push(request.request_id)
          return Promise.resolve({ outcome: 'reset' })
        },
      },
      0,
      {
        getItem: () => null,
        setItem: () => {
          throw new Error('storage unavailable')
        },
        removeItem: () => {},
      },
    )
    try {
      await h.ready()
      await h.waitFor(() => h.entry('one').canReset)
      const snapshot = resetAllowance('one')
      h.client.setQueryData(['provider-allowance', 'one'], { ...snapshot, status: 'stale' })
      expect(await h.controller.resetProvider('one', 'grant')).toEqual({ status: 'ignored' })
      h.client.setQueryData(['provider-allowance', 'one'], { ...snapshot, resets: undefined })
      expect(await h.controller.resetProvider('one', 'grant')).toEqual({ status: 'ignored' })
      h.client.setQueryData(['provider-allowance', 'one'], {
        ...snapshot,
        resets: { remaining: 1, grants: [{ ...snapshot.resets!.grants[0], usable: false }] },
      })
      expect(await h.controller.resetProvider('one', 'grant')).toEqual({ status: 'ignored' })
      h.client.setQueryData(['provider-allowance', 'one'], snapshot)
      const result = await h.controller.resetProvider('one', 'grant')
      expect(result.status).toBe('failed')
      expect(requests).toEqual([])
      expect(h.calls.refreshes).toEqual([])
    } finally {
      await h.cleanup()
    }
  })

  test('keeps the pending request after an unknown retry and retries it in the same controller', async () => {
    const saved = storage()
    const requests: Array<{ grant_id: string; request_id: string; retry?: boolean }> = []
    const timeout = new Error('timeout')
    const unknown = Object.assign(new Error('unknown reset request'), {
      code: 'PROVIDER_ALLOWANCE_RESET_UNKNOWN_REQUEST',
    })
    const h = harness(
      ['one'],
      {
        get: (id) => Promise.resolve(resetAllowance(id)),
        refresh: (id) => Promise.resolve(resetAllowance(id)),
        reset: (_id, request) => {
          requests.push(request)
          return Promise.reject(requests.length === 1 ? timeout : unknown)
        },
      },
      0,
      saved,
    )
    try {
      await h.ready()
      await h.waitFor(() => h.entry('one').canReset)
      expect(await h.controller.resetProvider('one', 'grant')).toEqual({ status: 'failed', error: timeout })
      const pending = saved.getItem('provider-allowance-reset:one')
      expect(pending).not.toBeNull()
      await h.waitFor(() => h.entry('one').canReset)
      expect(await h.controller.resetProvider('one', 'grant')).toEqual({ status: 'failed', error: unknown })
      expect(saved.getItem('provider-allowance-reset:one')).toBe(pending)
      expect(h.entry('one').pendingResetGrantId).toBe('grant')
      await h.waitFor(() => h.entry('one').canReset)
      expect(await h.controller.resetProvider('one', 'other')).toEqual({ status: 'ignored' })
      expect(await h.controller.resetProvider('one', 'grant')).toEqual({ status: 'failed', error: unknown })
      expect(saved.getItem('provider-allowance-reset:one')).toBe(pending)
      expect(requests).toHaveLength(3)
      expect(requests.map((request) => request.retry)).toEqual([false, true, true])
      expect(requests.map((request) => request.request_id)).toEqual([
        requests[0].request_id,
        requests[0].request_id,
        requests[0].request_id,
      ])
      expect(requests.map((request) => request.grant_id)).toEqual(['grant', 'grant', 'grant'])
    } finally {
      await h.cleanup()
    }
  })

  test('reuses an uncertain request across controller instances and blocks another grant', async () => {
    const saved = storage()
    const requests: Array<{ request_id: string; retry?: boolean }> = []
    const error = new Error('timeout')
    const api: Partial<ProviderAllowanceReadApi> = {
      get: (id) => Promise.resolve(resetAllowance(id)),
      refresh: (id) => Promise.resolve(resetAllowance(id)),
      reset: (_id, request) => {
        requests.push(request)
        if (requests.length === 1) return Promise.reject(error)
        return Promise.resolve({ outcome: 'already_used' })
      },
    }
    const first = harness(['one'], api, 0, saved)
    try {
      await first.ready()
      await first.waitFor(() => first.entry('one').canReset)
      expect(await first.controller.resetProvider('one', 'grant')).toEqual({ status: 'failed', error })
      expect(first.entry('one').pendingResetGrantId).toBe('grant')
    } finally {
      await first.cleanup()
    }
    const second = harness(
      ['one'],
      { ...api, get: (id) => Promise.resolve({ ...resetAllowance(id), resets: { remaining: 0, grants: [] } }) },
      0,
      saved,
    )
    try {
      await second.ready()
      await second.waitFor(() => second.entry('one').canReset)
      expect(second.entry('one').pendingResetGrantId).toBe('grant')
      expect(await second.controller.resetProvider('one', 'other')).toEqual({ status: 'ignored' })
      expect(await second.controller.resetProvider('one', 'grant')).toEqual({
        status: 'completed',
        outcome: 'already_used',
      })
      expect(requests).toHaveLength(2)
      expect(requests[0].retry).toBe(false)
      expect(requests[1].retry).toBe(true)
      expect(requests[1].request_id).toBe(requests[0].request_id)
      expect(requests[0].request_id).toMatch(/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i)
      expect(second.entry('one').pendingResetGrantId).toBeUndefined()
    } finally {
      await second.cleanup()
    }
  })
})

describe('provider allowance reads', () => {
  test('does not fetch individual held or verification-required accounts on load', async () => {
    const heldAt = '2026-12-01T10:05:00Z'
    const held = {
      ...target('held'),
      account_hold: { reason: 'verification_required' as const, held_at: heldAt, updated_at: heldAt },
    }
    const legacy: ProviderAllowanceSnapshot = {
      ...allowance('legacy'),
      status: 'error',
      error: {
        category: 'verification_required',
        message: 'Account verification required',
        verification: { kind: 'verify', url: 'https://accounts.example.test/verify?token=cached' },
      },
    }
    const freshUrl = 'https://accounts.example.test/verify?token=fresh'
    const fresh: ProviderAllowanceSnapshot = {
      ...legacy,
      error: {
        category: 'verification_required',
        message: 'Account verification required',
        verification: { kind: 'verify', url: freshUrl },
      },
    }
    const h = harness(['healthy', 'held', 'legacy'], {
      list: () => Promise.resolve([target('healthy'), held, { ...target('legacy'), snapshot: legacy }]),
      refresh: () => Promise.resolve(fresh),
    })
    try {
      h.controller.start()
      await h.waitFor((state) =>
        state.entries.some((entry) => entry.target.provider_id === 'healthy' && entry.snapshot),
      )
      expect(h.calls.reads).toEqual(['healthy'])
      expect(h.calls.refreshes).toEqual([])

      const outcome = await h.controller.refreshProvider('legacy')
      expect(outcome.status === 'refreshed' && outcome.snapshot.error?.verification?.url).toBe(freshUrl)
      expect(h.calls.reads).toEqual(['healthy'])
    } finally {
      await h.cleanup()
    }
  })

  test('invalid credentials pause only that provider and newer credential evidence resumes reads', async () => {
    const h = harness(['invalid', 'healthy'], {
      providers: () =>
        Promise.resolve([
          { id: 'invalid', credential_status: 'invalid' },
          { id: 'healthy', credential_status: 'ok' },
        ]),
    })
    try {
      h.controller.start()
      await h.waitFor(
        (snapshot) =>
          snapshot.entries.length === 2 && h.entry('invalid').credentialInvalid && !!h.entry('healthy').snapshot,
      )
      expect(h.calls.reads).toEqual(['healthy'])
      expect(await h.controller.refreshProvider('invalid')).toEqual({ status: 'ignored' })
      expect(await h.controller.refreshAll()).toEqual({ status: 'refreshed' })
      expect(h.calls.refreshes).toEqual(['healthy'])
      h.client.setQueryData(
        ['providers'],
        [
          { id: 'invalid', credential_status: 'ok' },
          { id: 'healthy', credential_status: 'ok' },
        ],
        { updatedAt: 4_000_000_000_001 },
      )
      await h.waitFor(() => !h.entry('invalid').credentialInvalid && h.entry('invalid').snapshot?.status === 'fresh')
      expect(h.calls.reads).toEqual(['healthy', 'invalid'])
      expect(h.entry('healthy').snapshot?.plan_label).toBe('refreshed')
    } finally {
      await h.cleanup()
    }
  })

  test('an invalid allowance response is remembered until newer provider evidence arrives', async () => {
    let invalidReads = 0
    const h = harness(['a', 'b'], {
      get: (id) =>
        Promise.resolve(
          id === 'a' && ++invalidReads === 1 ? invalidAllowance(id) : allowance(id, 'credential repaired'),
        ),
    })
    try {
      await h.ready()
      expect(h.entry('a').credentialInvalid).toBe(true)
      await h.controller.retryProvider('a')
      expect(await h.controller.refreshProvider('a')).toEqual({ status: 'ignored' })
      expect(h.calls.reads).toEqual(['a', 'b'])
      expect((await h.controller.refreshProvider('b')).status).toBe('refreshed')
      h.client.setQueryData(
        ['providers'],
        [
          { id: 'a', credential_status: 'ok' },
          { id: 'b', credential_status: 'ok' },
        ],
        { updatedAt: 4_000_000_000_001 },
      )
      await h.waitFor(
        () => !h.entry('a').credentialInvalid && h.entry('a').snapshot?.plan_label === 'credential repaired',
      )
      expect(h.calls.reads.filter((id) => id === 'a')).toEqual(['a', 'a'])
      expect(h.calls.refreshes).toEqual(['b'])
    } finally {
      await h.cleanup()
    }
  })

  test('guard saves and manual refresh exclude each other per provider without blocking another provider', async () => {
    const saved = allowance('a', 'saved')
    saved.allowances[0].guarded = false
    const h = harness(['a', 'b'], {
      replaceGuards: () => save.promise,
      refresh: (id) => (id === 'a' ? refresh.promise : Promise.resolve(allowance(id, 'other refreshed'))),
    })
    const save = h.deferred({ keys: ['missing'], target: { ...target('a'), snapshot: saved, refreshing: true } })
    const refresh = h.deferred(allowance('a', 'refreshed'))
    try {
      await h.ready()
      const saving = h.controller.setGuard('a', 'quota', false)
      await h.guardInvoked.promise
      expect(await h.controller.refreshProvider('a')).toEqual({ status: 'ignored' })
      expect((await h.controller.refreshProvider('b')).status).toBe('refreshed')
      save.resolve({ keys: ['missing'], target: { ...target('a'), snapshot: saved, refreshing: true } })
      await saving
      const refreshing = h.controller.refreshProvider('a')
      await h.waitFor(() => h.entry('a').refreshing)
      await h.controller.setGuard('a', 'quota', false)
      expect(h.calls.guards).toHaveLength(1)
      refresh.resolve(allowance('a', 'refreshed'))
      expect((await refreshing).status).toBe('refreshed')
      expect(h.entry('b').snapshot?.plan_label).toBe('other refreshed')
    } finally {
      await h.cleanup()
    }
  })

  test('unknown guard write blocks another save while its readback fails', async () => {
    let reads = 0
    let writes = 0
    const h = harness(['a'], {
      get: () => {
        if (++reads > 1) return Promise.reject(new Error('offline'))
        return Promise.resolve(allowance('a'))
      },
      replaceGuards: () => {
        writes++
        return Promise.reject(Object.assign(new Error('write failed'), { commit_state: 'unknown' }))
      },
    })
    try {
      await h.ready()
      await h.controller.setGuard('a', 'quota', false)
      await h.waitFor(() => Boolean(h.entry('a').refreshError))
      expect(h.entry('a').canSaveGuards).toBe(false)
      await h.controller.setGuard('a', 'quota', false)
      expect(writes).toBe(1)
    } finally {
      await h.cleanup()
    }
  })

  test('guard edits preserve missing keys and a failed save preserves confirmed guards', async () => {
    const error = Object.assign(new Error('guard write rejected'), { status: 400 })
    const h = harness(['a'], { replaceGuards: () => Promise.reject(error) }, 10_000)
    try {
      await h.ready()
      await h.controller.setGuard('a', 'quota', false)
      expect(h.calls.guards).toEqual([{ id: 'a', keys: ['missing'] }])
      expect(h.entry('a').guardError).toBe(error)
      expect(h.entry('a').snapshot?.allowances[0].guarded).toBe(true)
      expect(h.entry('a').snapshot?.missing_guarded_keys).toEqual(['missing'])
      await h.controller.setGuard('a', 'new', true)
      expect(new Set(h.calls.guards[1].keys)).toEqual(new Set(['quota', 'missing', 'new']))
      expect(h.entry('a').snapshot?.allowances[0].guarded).toBe(true)
      expect(h.calls.reads).toEqual(['a'])
    } finally {
      await h.cleanup()
    }
  })

  test('a cancelled late GET cannot overwrite saved guards or remember stale invalid credentials', async () => {
    let reads = 0
    const lateStarted = Promise.withResolvers<void>()
    const h = harness(['a'], {
      get: () => {
        reads += 1
        if (reads === 2) {
          lateStarted.resolve()
          return late.promise
        }
        return Promise.resolve(reads === 1 ? allowance('a') : saved)
      },
      replaceGuards: () => save.promise,
    })
    const late = h.deferred(invalidAllowance('a'))
    const saved = allowance('a', 'saved guards')
    saved.allowances[0].guarded = false
    const save = h.deferred({ keys: ['missing'], target: { ...target('a'), snapshot: saved, refreshing: true } })
    try {
      await h.ready()
      const retry = h.controller.retryProvider('a')
      await lateStarted.promise
      await h.waitFor(() => h.entry('a').refreshing)
      const saving = h.controller.setGuard('a', 'quota', false)
      await h.guardInvoked.promise
      save.resolve({ keys: ['missing'], target: { ...target('a'), snapshot: saved, refreshing: true } })
      await saving
      late.resolve(invalidAllowance('a'))
      await retry
      expect(h.entry('a').snapshot?.plan_label).toBe('saved guards')
      expect(h.entry('a').snapshot?.allowances[0].guarded).toBe(false)
      expect(h.entry('a').credentialInvalid).toBe(false)
      expect((await h.controller.refreshProvider('a')).status).toBe('refreshed')
      expect(h.calls.refreshes).toEqual(['a'])
    } finally {
      await h.cleanup()
    }
  })

  test('PUT confirmation unlocks editing while GET and metadata remain pending', async () => {
    let reads = 0
    let lists = 0
    const h = harness(['a'], {
      get: () => (++reads === 1 ? Promise.resolve(allowance('a')) : background.promise),
      list: () => (++lists === 1 ? Promise.resolve([target('a')]) : metadata.promise),
      replaceGuards: () => save.promise,
    })
    const save = h.deferred({ keys: ['missing'], target: { ...target('a'), refreshing: true } })
    const final = allowance('a', 'fresh evidence')
    final.allowances[0].guarded = false
    final.suspension = { suspended_at: '2026-09-01T12:00:00Z', triggered_keys: ['missing'], earliest_reset_at: null }
    const background = h.deferred(final)
    const metadata = h.deferred([{ ...target('a'), suspension: final.suspension, snapshot: final }])
    try {
      await h.ready()
      const saving = h.controller.setGuard('a', 'quota', false)
      await h.guardInvoked.promise
      expect(h.entry('a').savingGuards).toBe(true)
      expect(h.entry('a').snapshot?.allowances[0].guarded).toBe(true)
      save.resolve({ keys: ['missing'], target: { ...target('a'), refreshing: true } })
      await saving
      expect(h.entry('a').savingGuards).toBe(false)
      expect(h.entry('a').canSaveGuards).toBe(true)
      expect(h.entry('a').snapshot?.allowances[0].guarded).toBe(false)
      expect(h.entry('a').snapshot?.plan_label).toBe('confirmed')
      expect(h.entry('a').refreshing).toBe(true)
      background.resolve(final)
      await h.waitFor(() => h.entry('a').snapshot?.plan_label === 'fresh evidence')
      expect(h.entry('a').snapshot?.suspension).toEqual(final.suspension)
      expect(h.entry('a').canSaveGuards).toBe(true)
      expect(h.calls.refreshes).toEqual([])
      metadata.resolve([{ ...target('a'), suspension: final.suspension, snapshot: final }])
    } finally {
      await h.cleanup()
    }
  })

  test('successive saves retain the latest confirmed keys and suspension against late GET', async () => {
    let reads = 0
    const paused = allowance('a')
    paused.suspension = { suspended_at: '2026-09-01T12:00:00Z', triggered_keys: ['quota'], earliest_reset_at: null }
    const obsolete = { ...invalidAllowance('a'), suspension: paused.suspension }
    const h = harness(['a'], {
      get: () => (++reads === 1 ? Promise.resolve(paused) : reads === 2 ? firstRead.promise : lastRead.promise),
      replaceGuards: (_id, keys) =>
        Promise.resolve({
          keys: keys.filter((key) => key !== 'missing'),
          target: { ...target('a'), refreshing: true },
        }),
    })
    const firstRead = h.deferred(obsolete)
    const final = allowance('a', 'last evidence')
    final.allowances[0].guarded = false
    final.missing_guarded_keys = ['new']
    const lastRead = h.deferred(final)
    try {
      await h.ready()
      await h.controller.setGuard('a', 'quota', false)
      expect(h.entry('a').snapshot?.missing_guarded_keys).toEqual([])
      await h.controller.setGuard('a', 'new', true)
      expect(h.entry('a').snapshot?.missing_guarded_keys).toEqual(['new'])
      expect(h.calls.guards[1].keys).toEqual(['new'])
      firstRead.resolve(obsolete)
      await firstRead.promise
      expect(h.entry('a').credentialInvalid).toBe(false)
      expect(h.entry('a').snapshot?.suspension).toBeNull()
      expect(h.entry('a').target.suspension).toBeNull()
      expect(h.entry('a').snapshot?.missing_guarded_keys).toEqual(['new'])
      expect(h.entry('a').canSaveGuards).toBe(true)
      lastRead.resolve(final)
      await h.waitFor(() => h.entry('a').snapshot?.plan_label === 'last evidence')
      expect(h.entry('a').credentialInvalid).toBe(false)
      expect(h.entry('a').snapshot?.missing_guarded_keys).toEqual(['new'])
    } finally {
      await h.cleanup()
    }
  })

  test('a failed second save resumes the first confirmed background read with production stale time', async () => {
    let reads = 0
    let saves = 0
    const initialRead = Promise.withResolvers<void>()
    const resumedRead = Promise.withResolvers<void>()
    const error = Object.assign(new Error('second guard write rejected'), { status: 400 })
    const final = allowance('a', 'fresh exhausted evidence')
    final.missing_guarded_keys = []
    final.allowances[0].remaining = { value: 0, unit: 'requests' }
    final.allowances[0].condition = 'exhausted'
    final.suspension = { suspended_at: '2026-09-01T12:00:00Z', triggered_keys: ['quota'], earliest_reset_at: null }
    const h = harness(
      ['a'],
      {
        get: () => {
          reads += 1
          if (reads === 1) return Promise.resolve(allowance('a'))
          if (reads === 2) initialRead.resolve()
          else resumedRead.resolve()
          return background.promise
        },
        replaceGuards: (_id, keys) =>
          ++saves === 1
            ? Promise.resolve({ keys, target: { ...target('a'), refreshing: true } })
            : Promise.reject(error),
      },
      10_000,
    )
    const background = h.deferred(final)
    try {
      await h.ready()
      await h.controller.setGuard('a', 'missing', false)
      await initialRead.promise
      expect(h.entry('a').snapshot?.allowances[0].guarded).toBe(true)
      expect(h.entry('a').snapshot?.missing_guarded_keys).toEqual([])
      expect(h.entry('a').snapshot?.suspension).toBeNull()
      await h.controller.setGuard('a', 'quota', false)
      await resumedRead.promise
      expect(h.entry('a').guardError).toBe(error)
      expect(h.entry('a').canSaveGuards).toBe(true)
      expect(h.entry('a').snapshot?.allowances[0].guarded).toBe(true)
      expect(h.entry('a').snapshot?.missing_guarded_keys).toEqual([])
      background.resolve(final)
      await h.waitFor(() => h.entry('a').snapshot?.plan_label === 'fresh exhausted evidence')
      expect(h.entry('a').snapshot?.suspension).toEqual(final.suspension)
      expect(h.entry('a').snapshot?.allowances[0].remaining?.value).toBe(0)
      expect(h.entry('a').snapshot?.allowances[0].guarded).toBe(true)
      expect(h.entry('a').snapshot?.missing_guarded_keys).toEqual([])
      expect(h.entry('a').guardError).toBe(error)
      expect(h.calls.refreshes).toEqual([])
    } finally {
      await h.cleanup()
    }
  })

  test('background metadata failure is distinct from a successful guard write', async () => {
    let lists = 0
    let reads = 0
    const error = new Error('background metadata unavailable')
    const saved = allowance('a')
    saved.allowances[0].guarded = false
    const h = harness(['a'], {
      get: () => Promise.resolve(++reads === 1 ? allowance('a') : saved),
      list: () => (++lists !== 2 ? Promise.resolve([target('a')]) : Promise.reject(error)),
    })
    try {
      await h.ready()
      await h.controller.setGuard('a', 'quota', false)
      await h.waitFor(() => h.entry('a').refreshError != null)
      expect(h.entry('a').guardError).toBeUndefined()
      expect(h.entry('a').refreshError).toBe(error)
      expect(h.entry('a').snapshot?.allowances[0].guarded).toBe(false)
      expect(h.entry('a').canSaveGuards).toBe(false)
      await h.controller.refreshProvider('a')
      expect(h.entry('a').canSaveGuards).toBe(true)
    } finally {
      await h.cleanup()
    }
  })

  test('bulk refresh runs at most four requests at once', async () => {
    let active = 0,
      peak = 0
    const ids = ['a', 'b', 'c', 'd', 'e', 'f']
    const h = harness(ids, {
      refresh: async (id) => {
        peak = Math.max(peak, ++active)
        await Promise.resolve()
        active--
        return allowance(id)
      },
    })
    try {
      await h.ready()
      expect(await h.controller.refreshAll()).toEqual({ status: 'refreshed' })
      expect(peak).toBe(4)
    } finally {
      await h.cleanup()
    }
  })

  test('batch refresh publishes successes and reports the first failure in target order', async () => {
    const failures = [new Error('first target failed'), new Error('third target failed')]
    const requests: Record<string, Deferred<ProviderAllowanceSnapshot>> = {}
    const h = harness(['a', 'b', 'c'], { refresh: (id) => requests[id].promise })
    for (const id of ['a', 'b', 'c']) requests[id] = h.deferred(allowance(id))
    try {
      await h.ready()
      const refreshing = h.controller.refreshAll()
      await h.batchInvoked.promise
      requests.c.reject(failures[1])
      requests.b.resolve(allowance('b', 'batch success'))
      await h.waitFor(() => h.entry('b').snapshot?.plan_label === 'batch success')
      requests.a.reject(failures[0])
      expect(await refreshing).toEqual({ status: 'failed', error: failures[0] })
      expect(h.entry('a').snapshot?.plan_label).toBe('confirmed')
      expect(h.entry('b').snapshot?.plan_label).toBe('batch success')
      expect(h.entry('c').snapshot?.plan_label).toBe('confirmed')
      expect(h.controller.snapshot.refreshingAll).toBe(false)
    } finally {
      await h.cleanup()
    }
  })

  test('disposing during initialization, reads, or writes suppresses late view notifications and keeps shared cache', async () => {
    const initialization = Promise.withResolvers<ProviderAllowanceTarget[]>()
    const init = harness(['a'], { list: () => initialization.promise })
    let reads = 0
    const active = harness(['a', 'b'], {
      get: (id) => (id === 'a' && ++reads > 1 ? read.promise : Promise.resolve(allowance(id))),
      refresh: () => write.promise,
    })
    const read = active.deferred(allowance('a', 'late read'))
    const write = active.deferred(allowance('b', 'late write'))
    try {
      init.client.setQueryData(['shared-cache'], { retained: true })
      init.controller.start()
      init.controller.dispose()
      const initNotifications = init.notifications()
      initialization.resolve([target('a')])
      await initialization.promise
      await init.client.cancelQueries()
      expect(init.notifications()).toBe(initNotifications)
      expect(init.client.getQueryData<{ retained: boolean }>(['shared-cache'])).toEqual({ retained: true })
      expect(await init.controller.refreshAll()).toEqual({ status: 'ignored' })

      await active.ready()
      const retry = active.controller.retryProvider('a')
      await active.waitFor(() => active.entry('a').refreshing)
      const refreshing = active.controller.refreshProvider('b')
      await active.waitFor(() => active.entry('b').refreshing)
      active.controller.dispose()
      const notifications = active.notifications()
      read.resolve(allowance('a', 'late read'))
      write.resolve(allowance('b', 'late write'))
      await retry
      expect(await refreshing).toEqual({ status: 'ignored' })
      expect(active.notifications()).toBe(notifications)
      expect(await active.controller.refreshProvider('a')).toEqual({ status: 'ignored' })
      await active.controller.setGuard('a', 'quota', false)
      expect(active.calls.guards).toEqual([])
    } finally {
      initialization.resolve([target('a')])
      await init.cleanup()
      await active.cleanup()
    }
  })

  test('leaving stops background requests and the provider tab resumes only batch reads', async () => {
    let batches = 0
    const h = harness(['a'], {
      list: () => {
        batches++
        return Promise.resolve([target('a')])
      },
    })
    try {
      await h.ready()
      h.controller.stop()
      await h.client.invalidateQueries({ queryKey: ['provider-allowances'] })
      expect(batches).toBe(1)
      h.controller.start('provider')
      await h.waitFor((state) => !state.fetching && batches === 2)
      expect(h.calls.reads).toEqual(['a'])
      h.controller.stop()
      h.controller.start('overview')
      await h.waitFor(() => h.calls.reads.length === 2 && !h.entry('a').refreshing)
      expect(h.calls.reads).toEqual(['a', 'a'])
    } finally {
      await h.cleanup()
    }
  })

  test('pure read: cached or uncached idle targets never trigger GET /{id}', async () => {
    const cached = allowance('cached', 'from-cache')
    const h = harness(['cached', 'unchecked'], {
      list: () =>
        Promise.resolve([
          { ...target('cached', false), snapshot: cached },
          { ...target('unchecked', false), snapshot: undefined },
        ]),
    })
    try {
      h.controller.start()
      await h.waitFor((snapshot) => snapshot.entries.length === 2 && !snapshot.loading)
      await Promise.resolve()
      expect(h.calls.reads).toEqual([])
      expect(h.entry('cached').snapshot?.plan_label).toBe('from-cache')
      expect(h.entry('cached').pending).toBe(false)
      expect(h.entry('cached').unchecked).toBe(false)
      expect(h.entry('unchecked').snapshot).toBeUndefined()
      expect(h.entry('unchecked').pending).toBe(false)
      expect(h.entry('unchecked').unchecked).toBe(true)
      expect(h.entry('unchecked').refreshing).toBe(false)
      expect(h.entry('unchecked').canRefresh).toBe(true)
    } finally {
      await h.cleanup()
    }
  })

  test('refreshing target joins GET /{id} and settles to unchecked if backend returns null', async () => {
    const inFlight = Promise.withResolvers<ProviderAllowanceSnapshot | null>()
    const h = harness(['a'], { list: () => Promise.resolve([target('a', true)]), get: () => inFlight.promise })
    try {
      h.controller.start()
      await h.waitFor((snapshot) => snapshot.entries.length === 1 && h.entry('a').pending)
      expect(h.calls.reads).toEqual(['a'])
      expect(h.entry('a').refreshing).toBe(true)
      expect(h.entry('a').unchecked).toBe(false)
      inFlight.resolve(null)
      await h.waitFor(() => !h.entry('a').pending && !h.entry('a').refreshing)
      expect(h.entry('a').unchecked).toBe(true)
      expect(h.entry('a').snapshot).toBeUndefined()
    } finally {
      inFlight.resolve(null)
      await h.cleanup()
    }
  })

  test('a late retry cannot overwrite manual refresh or invalidate credentials', async () => {
    let reads = 0
    const delayed = Promise.withResolvers<ProviderAllowanceSnapshot>()
    const h = harness(['a'], { get: () => (++reads === 1 ? Promise.resolve(allowance('a')) : delayed.promise) })
    try {
      await h.ready()
      const retry = h.controller.retryProvider('a')
      await h.waitFor(() => h.entry('a').refreshing)
      expect((await h.controller.refreshProvider('a')).status).toBe('refreshed')
      delayed.resolve(invalidAllowance('a'))
      await retry
      expect(h.entry('a').snapshot?.plan_label).toBe('refreshed')
      expect(h.entry('a').credentialInvalid).toBe(false)
    } finally {
      delayed.resolve(allowance('a'))
      await h.cleanup()
    }
  })

  test('a failed manual check survives unchanged cache but yields to a newer successful sample', async () => {
    let snapshot = { ...allowance('a', 'initial'), fetched_at: '2026-09-02T11:30:00Z' }
    const failure = new Error('offline')
    const h = harness(['a'], {
      list: () => Promise.resolve([{ ...target('a', false), snapshot }]),
      refresh: () => Promise.reject(failure),
      get: () => Promise.resolve(snapshot),
    })
    try {
      h.controller.start()
      await h.waitFor((state) => state.entries[0]?.canRefresh === true)
      await h.controller.refreshProvider('a')
      await h.controller.retryTargets()
      expect(h.entry('a').checkError).toBe(failure)
      await h.controller.setGuard('a', 'quota', false)
      expect(h.entry('a').checkError).toBe(failure)
      snapshot = { ...snapshot, fetched_at: '2026-09-02T12:00:00Z' }
      await h.controller.retryTargets()
      expect(h.entry('a').checkError).toBeUndefined()
    } finally {
      await h.cleanup()
    }
  })

  test('manual refresh survives stale list metadata refetch and yields to strictly newer background sample', async () => {
    const initial: ProviderAllowanceSnapshot = {
      ...allowance('a', 'initial'),
      status: 'stale',
      fetched_at: '2026-09-02T11:30:00Z',
    }
    const refreshed: ProviderAllowanceSnapshot = {
      ...allowance('a', 'refreshed'),
      status: 'fresh',
      fetched_at: '2026-09-02T11:30:00Z',
    }
    const newerBackground: ProviderAllowanceSnapshot = {
      ...allowance('a', 'background'),
      status: 'fresh',
      fetched_at: '2026-09-02T12:00:00Z',
    }
    let listSnapshot = initial
    const h = harness(['a'], {
      list: () => Promise.resolve([{ ...target('a', false), snapshot: listSnapshot }]),
      refresh: () => Promise.resolve(refreshed),
    })
    try {
      h.controller.start()
      await h.waitFor((snapshot) => snapshot.entries.length === 1 && !snapshot.loading)
      expect(h.entry('a').snapshot?.plan_label).toBe('initial')

      expect((await h.controller.refreshProvider('a')).status).toBe('refreshed')
      // 即使 list 元数据刷新仍返回旧时间戳快照，也不应回退刚发布的手动刷新结果。
      expect(h.entry('a').snapshot?.plan_label).toBe('refreshed')

      // 后台 30m 采样产出更新的 fetched_at 后，被动列表刷新应自动接管。
      listSnapshot = newerBackground
      await h.controller.retryTargets()
      await h.waitFor(() => h.entry('a').snapshot?.plan_label === 'background')
    } finally {
      await h.cleanup()
    }
  })

  test('passive list refresh updates verification error snapshots without fetched_at', async () => {
    const verificationError = (url: string): ProviderAllowanceSnapshot => ({
      ...target('a', false),
      account_label: 'verify-user@example.test',
      status: 'error',
      missing_guarded_keys: [],
      allowances: [],
      models: [],
      error: {
        category: 'verification_required',
        message: 'Account verification required',
        verification: { kind: 'verify', url, learn_more_url: 'https://support.example.test/accounts/verify' },
      },
    })
    const initialError = verificationError('https://accounts.example.test/verify?plt=initial')
    const manualError = verificationError('https://accounts.example.test/verify?plt=manual')
    const backgroundError = verificationError('https://accounts.example.test/verify?plt=background')
    let listSnapshot = initialError
    const h = harness(['a'], {
      list: () => Promise.resolve([{ ...target('a', false), snapshot: listSnapshot }]),
      refresh: () => {
        listSnapshot = manualError
        return Promise.resolve(manualError)
      },
    })
    try {
      h.controller.start()
      await h.waitFor((snapshot) => snapshot.entries.length === 1 && !snapshot.loading)
      expect(h.entry('a').credentialInvalid).toBe(false)
      expect(h.entry('a').canRefresh).toBe(true)
      expect(h.entry('a').snapshot?.error?.verification?.url).toBe('https://accounts.example.test/verify?plt=initial')

      expect((await h.controller.refreshProvider('a')).status).toBe('refreshed')
      expect(h.entry('a').snapshot?.error?.verification?.url).toBe('https://accounts.example.test/verify?plt=manual')

      // 两个快照都没有 fetched_at 时，被动列表刷新拿到更新时间戳的 targetSnapshot 后应同步最新验证链接。
      h.client.setQueryData(['provider-allowance', 'a'], manualError, { updatedAt: Date.now() - 10_000 })
      listSnapshot = backgroundError
      await h.controller.retryTargets()
      await h.waitFor(
        () => h.entry('a').snapshot?.error?.verification?.url === 'https://accounts.example.test/verify?plt=background',
      )
      expect(h.entry('a').snapshot?.account_label).toBe('verify-user@example.test')

      // 当手动刷新快照比列表元数据更新时，旧列表快照不应覆盖新的验证链接。
      h.client.setQueryData(['provider-allowance', 'a'], manualError, { updatedAt: Date.now() + 60_000 })
      listSnapshot = initialError
      await h.controller.retryTargets()
      expect(h.entry('a').snapshot?.error?.verification?.url).toBe('https://accounts.example.test/verify?plt=manual')
    } finally {
      await h.cleanup()
    }
  })

  test('passive list refresh reconciles account_hold even when cached snapshot fetched_at is unchanged', async () => {
    const fixedFetchedAt = '2026-12-01T10:00:00Z'
    const hold = {
      reason: 'verification_required' as const,
      action_url: 'https://accounts.example.test/verify?plt=hold',
      held_at: '2026-12-01T10:05:00Z',
      updated_at: '2026-12-01T10:05:00Z',
    }
    let currentHold: typeof hold | null = hold
    const makeSnapshot = (): ProviderAllowanceSnapshot => ({
      ...allowance('a', 'cached'),
      fetched_at: fixedFetchedAt,
      account_hold: currentHold,
    })
    const h = harness(['a'], {
      list: () => Promise.resolve([{ ...target('a', false), account_hold: currentHold, snapshot: makeSnapshot() }]),
      refresh: () => Promise.resolve(makeSnapshot()),
    })
    try {
      h.controller.start()
      await h.waitFor((snapshot) => snapshot.entries.length === 1 && !snapshot.loading)
      // Populate observer snapshot cache via manual refresh so observerSnapshot has the same fetched_at.
      expect((await h.controller.refreshProvider('a')).status).toBe('refreshed')
      expect(h.entry('a').target.account_hold).toEqual(hold)
      expect(h.entry('a').snapshot?.account_hold).toEqual(hold)

      // Simulate manual reset clearing account_hold without changing fetched_at on the cached snapshot.
      h.client.setQueryData(['provider-allowance', 'a'], makeSnapshot(), { updatedAt: Date.now() - 10_000 })
      currentHold = null
      await h.controller.retryTargets()
      await h.waitFor(() => h.entry('a').target.account_hold === null)
      expect(h.entry('a').snapshot?.account_hold).toBeNull()
    } finally {
      await h.cleanup()
    }
  })

  test('uncached held target is never marked unchecked until hold clears', async () => {
    const hold = {
      reason: 'appeal_required' as const,
      held_at: '2026-12-01T10:05:00Z',
      updated_at: '2026-12-01T10:05:00Z',
    }
    let currentHold: typeof hold | null = hold
    const h = harness(['held'], {
      list: () => Promise.resolve([{ ...target('held', false), account_hold: currentHold, snapshot: undefined }]),
    })
    try {
      h.controller.start()
      await h.waitFor((snapshot) => snapshot.entries.length === 1 && !snapshot.loading)
      expect(h.calls.reads).toEqual([])
      expect(h.entry('held').target.account_hold).toEqual(hold)
      expect(h.entry('held').snapshot).toBeUndefined()
      expect(h.entry('held').pending).toBe(false)
      expect(h.entry('held').unchecked).toBe(false)

      // 解除账号限制且仍无缓存快照时，恢复为未检测状态以便用户知晓尚未拉取额度。
      currentHold = null
      await h.controller.retryTargets()
      await h.waitFor(() => h.entry('held').target.account_hold === null)
      expect(h.entry('held').unchecked).toBe(true)
    } finally {
      await h.cleanup()
    }
  })
})
