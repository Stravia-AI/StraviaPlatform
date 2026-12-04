import { describe, expect, test } from 'bun:test'
import { QueryClient } from '@tanstack/svelte-query'

import { setLocale } from '../src/lib/paraglide/runtime'
import {
  accountHoldActionLabel,
  accountHoldDescription,
  accountHoldReasonLabel,
  accountHoldStatusTone,
  resolveEffectiveAccountHoldLinks,
  safeExternalHttpUrl,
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
  })
})

describe('resolveEffectiveAccountHoldLinks', () => {
  test('prefers hold URLs, falls back to allowance verification URLs, filters unsafe URLs, and deduplicates', () => {
    const hold = makeHold({
      action_url: 'javascript:alert(1)',
      learn_more_url: 'https://support.example.test/hold-help',
    })
    expect(
      resolveEffectiveAccountHoldLinks(hold, {
        kind: 'verify',
        url: 'https://accounts.example.test/verify?token=abc',
        learn_more_url: 'https://support.example.test/fallback-help',
      }),
    ).toEqual({
      actionUrl: 'https://accounts.example.test/verify?token=abc',
      learnMoreUrl: 'https://support.example.test/hold-help',
    })

    // Deduplicates learnMoreUrl when identical to actionUrl.
    expect(
      resolveEffectiveAccountHoldLinks(
        makeHold({
          action_url: 'https://accounts.example.test/appeal',
          learn_more_url: 'https://accounts.example.test/appeal',
        }),
      ),
    ).toEqual({ actionUrl: 'https://accounts.example.test/appeal', learnMoreUrl: undefined })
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
      expect(accountHoldDescription('verification_required', false)).toContain('Verify & Resume')

      await setLocale('zh-CN', { reload: false })
      expect(accountHoldReasonLabel('verification_required')).toBe('需要账号验证')
      expect(accountHoldReasonLabel('appeal_required')).toBe('需要提交申诉')
      expect(accountHoldReasonLabel('account_suspended')).toBe('账号已受限')
      expect(accountHoldActionLabel('verification_required')).toBe('打开验证页面')
      expect(accountHoldActionLabel('appeal_required')).toBe('打开申诉页面')
      expect(accountHoldActionLabel('account_suspended')).toBe('打开链接')
      expect(accountHoldDescription('appeal_required', false)).toContain('验证并恢复')
    } finally {
      await setLocale('en-US', { reload: false })
    }
  })
})

describe('syncAccountHoldResolution', () => {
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
