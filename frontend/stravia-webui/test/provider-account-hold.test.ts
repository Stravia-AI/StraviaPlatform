import { describe, expect, test } from 'bun:test'
import { QueryClient, QueryObserver } from '@tanstack/svelte-query'

import { setLocale } from '../src/lib/paraglide/runtime'
import {
  accountHoldActionLabel,
  accountHoldDescription,
  accountHoldReasonLabel,
  accountHoldStatusTone,
  verificationLinks,
  safeExternalHttpUrl,
  storedAppealLinks,
  syncAccountHoldResolution,
} from '../src/lib/provider-account-hold'
import type {
  Provider,
  ProviderAccountHold,
  ProviderAllowanceSnapshot,
  ProviderAllowanceTarget,
} from '../src/lib/types'

function makeHold(overrides: Partial<ProviderAccountHold> = {}): ProviderAccountHold {
  return {
    reason: 'verification_required',
    held_at: '2026-12-01T10:00:00Z',
    updated_at: '2026-12-01T10:00:00Z',
    ...overrides,
  }
}

function makeProvider(id: string, hold: ProviderAccountHold | null): Provider {
  return {
    id,
    name: `Provider ${id}`,
    protocol: 'openai-compatible',
    base_url: 'https://api.example.test',
    proxy_mode: 'none',
    is_enabled: true,
    account_hold: hold,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  }
}

function makeAllowanceSnapshot(id: string, hold: ProviderAccountHold | null): ProviderAllowanceSnapshot {
  return {
    provider_id: id,
    guard_supported: false,
    missing_guarded_keys: [],
    suspension: null,
    account_hold: hold,
    provider_name: `Provider ${id}`,
    catalog_provider_id: 'google-antigravity',
    channel: 'antigravity',
    status: 'error',
    allowances: [],
    models: [],
  }
}

function makeAllowanceTarget(id: string, hold: ProviderAccountHold | null): ProviderAllowanceTarget {
  const snapshot = makeAllowanceSnapshot(id, hold)
  return {
    provider_id: id,
    guard_supported: false,
    suspension: null,
    account_hold: hold,
    provider_name: `Provider ${id}`,
    catalog_provider_id: 'google-antigravity',
    channel: 'antigravity',
    snapshot,
    refreshing: false,
  }
}

describe('safeExternalHttpUrl', () => {
  test('accepts absolute http and https URLs and trims surrounding whitespace', () => {
    expect(safeExternalHttpUrl('https://accounts.example.test/verify?plt=123')).toBe(
      'https://accounts.example.test/verify?plt=123',
    )
    expect(safeExternalHttpUrl('  http://support.example.test/help  ')).toBe('http://support.example.test/help')
  })

  test('rejects non-http schemes, relative URLs, embedded credentials, and control characters', () => {
    expect(safeExternalHttpUrl(undefined)).toBeUndefined()
    expect(safeExternalHttpUrl(null)).toBeUndefined()
    expect(safeExternalHttpUrl('')).toBeUndefined()
    expect(safeExternalHttpUrl('   ')).toBeUndefined()
    expect(safeExternalHttpUrl('javascript:alert(1)')).toBeUndefined()
    expect(safeExternalHttpUrl('data:text/html,<script>alert(1)</script>')).toBeUndefined()
    expect(safeExternalHttpUrl('file:///etc/passwd')).toBeUndefined()
    expect(safeExternalHttpUrl('ftp://example.test/file')).toBeUndefined()
    expect(safeExternalHttpUrl('/relative/path')).toBeUndefined()
    expect(safeExternalHttpUrl('https://user:pass@example.test/verify')).toBeUndefined()
    expect(safeExternalHttpUrl('https://user@example.test/verify')).toBeUndefined()
    expect(safeExternalHttpUrl('https://example.test/verify\nmalicious')).toBeUndefined()
    expect(safeExternalHttpUrl(`https://example.test/${'a'.repeat(4096)}`)).toBeUndefined()
    expect(safeExternalHttpUrl(`https://example.test/${'验'.repeat(1400)}`)).toBeUndefined()
    const unicode = `https://example.test/${'验'.repeat(500)}`
    expect(safeExternalHttpUrl(unicode)).toBe(new URL(unicode).href)
  })
})

describe('storedAppealLinks', () => {
  const action = 'https://antigravity.google.com/appeal'
  const help = 'https://support.example.test/appeal'

  test('keeps safe appeal fields independently and never substitutes a help link for the appeal', () => {
    const appeal = makeHold({ reason: 'appeal_required', action_url: action, learn_more_url: help })
    expect(storedAppealLinks(appeal)).toEqual({ actionUrl: action, learnMoreUrl: help })
    expect(storedAppealLinks({ ...appeal, action_url: 'javascript:alert(1)' })).toEqual({
      actionUrl: undefined,
      learnMoreUrl: help,
    })
    expect(storedAppealLinks({ ...appeal, learn_more_url: 'https://user@example.test/help' })).toEqual({
      actionUrl: action,
      learnMoreUrl: undefined,
    })
  })

  test('does not reuse verification challenges, suspended account URLs or legacy snapshots', () => {
    expect(storedAppealLinks()).toBeUndefined()
    for (const reason of ['verification_required', 'account_suspended'] as const) {
      expect(storedAppealLinks(makeHold({ reason, action_url: action, learn_more_url: help }))).toBeUndefined()
    }
  })
})

describe('verificationLinks', () => {
  test('validates each probe URL independently without substituting one for the other', () => {
    const url = 'https://accounts.example.test/appeal'
    expect(verificationLinks('javascript:alert(1)', url)).toEqual({ actionUrl: undefined, learnMoreUrl: url })
    expect(verificationLinks(url, undefined)).toEqual({ actionUrl: url, learnMoreUrl: undefined })
  })
})

describe('account hold labels and tones', () => {
  test('maps each reason to distinct tone and localized EN/ZH labels', async () => {
    expect(accountHoldStatusTone('verification_required')).toBe('warning')
    expect(accountHoldStatusTone('appeal_required')).toBe('warning')
    expect(accountHoldStatusTone('account_suspended')).toBe('error')

    try {
      await setLocale('en-US', { reload: false })
      expect(accountHoldReasonLabel('verification_required')).toBe('Verification required')
      expect(accountHoldReasonLabel('appeal_required')).toBe('Appeal required')
      expect(accountHoldReasonLabel('account_suspended')).toBe('Account suspended')
      expect(accountHoldActionLabel('verification_required')).toBe('Open verification')
      expect(accountHoldActionLabel('appeal_required')).toBe('Open appeal')
      expect(accountHoldActionLabel('account_suspended')).toBe('Open link')
      expect(accountHoldDescription('verification_required')).toContain('Refresh')

      await setLocale('zh-CN', { reload: false })
      expect(accountHoldReasonLabel('verification_required')).toBe('需要账号验证')
      expect(accountHoldReasonLabel('appeal_required')).toBe('需要提交申诉')
      expect(accountHoldReasonLabel('account_suspended')).toBe('账号已受限')
      expect(accountHoldActionLabel('verification_required')).toBe('打开验证页面')
      expect(accountHoldActionLabel('appeal_required')).toBe('打开申诉页面')
      expect(accountHoldActionLabel('account_suspended')).toBe('打开链接')
      expect(accountHoldDescription('appeal_required')).toContain('刷新')
    } finally {
      await setLocale('en-US', { reload: false })
    }
  })
})

describe('syncAccountHoldResolution', () => {
  test('successful account resume reports stale when an active allowance read fails', async () => {
    const client = new QueryClient()
    const observer = new QueryObserver(client, {
      queryKey: ['provider-allowances'],
      initialData: [],
      staleTime: Infinity,
      retry: false,
      queryFn: () => Promise.reject(new Error('offline')),
    })
    const stop = observer.subscribe(() => {})
    try {
      expect(
        await syncAccountHoldResolution(client, 'p1', { provider_id: 'p1', status: 'resumed', forced: true }),
      ).toBe('stale')
    } finally {
      stop()
      client.clear()
    }
  })

  test('updates cached provider and allowance queries on still_held and clears them on resumed', async () => {
    const initialHold = makeHold()
    const refreshedHold = makeHold({
      action_url: 'https://accounts.example.test/verify?plt=fresh',
      updated_at: '2026-12-01T10:15:00Z',
    })
    const client = new QueryClient()
    client.setQueryData(['providers'], [makeProvider('p1', initialHold), makeProvider('p2', null)])
    client.setQueryData(['provider', 'p1'], makeProvider('p1', initialHold))
    client.setQueryData(['provider-allowances'], [makeAllowanceTarget('p1', initialHold)])
    client.setQueryData(['provider-allowance', 'p1'], makeAllowanceSnapshot('p1', initialHold))

    await syncAccountHoldResolution(client, 'p1', {
      provider_id: 'p1',
      status: 'still_held',
      forced: false,
      account_hold: refreshedHold,
      message: 'Verification still required',
    })

    expect(client.getQueryData<Provider[]>(['providers'])?.[0].account_hold).toEqual(refreshedHold)
    expect(client.getQueryData<Provider>(['provider', 'p1'])?.account_hold).toEqual(refreshedHold)
    expect(client.getQueryData<ProviderAllowanceTarget[]>(['provider-allowances'])?.[0].account_hold).toEqual(
      refreshedHold,
    )
    expect(client.getQueryData<ProviderAllowanceTarget[]>(['provider-allowances'])?.[0].snapshot?.account_hold).toEqual(
      refreshedHold,
    )
    expect(client.getQueryData<ProviderAllowanceSnapshot>(['provider-allowance', 'p1'])?.account_hold).toEqual(
      refreshedHold,
    )

    await syncAccountHoldResolution(client, 'p1', { provider_id: 'p1', status: 'resumed', forced: true })

    expect(client.getQueryData<Provider[]>(['providers'])?.[0].account_hold).toBeNull()
    expect(client.getQueryData<Provider>(['provider', 'p1'])?.account_hold).toBeNull()
    expect(client.getQueryData<ProviderAllowanceTarget[]>(['provider-allowances'])?.[0].account_hold).toBeNull()
    expect(
      client.getQueryData<ProviderAllowanceTarget[]>(['provider-allowances'])?.[0].snapshot?.account_hold,
    ).toBeNull()
    expect(client.getQueryData<ProviderAllowanceSnapshot>(['provider-allowance', 'p1'])?.account_hold).toBeNull()

    client.clear()
  })
})
