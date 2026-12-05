import type { QueryClient } from '@tanstack/svelte-query'
import * as m from '#lib/paraglide/messages.js'
import type {
  AccountHoldReason,
  Provider,
  ProviderAccountHold,
  ProviderAccountHoldResumeResult,
  ProviderAllowanceSnapshot,
  ProviderAllowanceTarget,
} from '#lib/types.js'

function hasControlChar(value: string): boolean {
  for (let index = 0; index < value.length; index += 1) {
    const code = value.charCodeAt(index)
    if (code <= 0x1f || code === 0x7f) return true
  }
  return false
}

/**
 * Validate an external URL for safe `<a href>` rendering.
 * Only absolute `http:` / `https:` URLs without embedded credentials or control characters are accepted.
 */
export function safeExternalHttpUrl(value: string | null | undefined): string | undefined {
  if (typeof value !== 'string') return undefined
  const trimmed = value.trim()
  if (!trimmed || hasControlChar(trimmed)) return undefined
  try {
    const parsed = new URL(trimmed)
    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') return undefined
    if (!parsed.hostname || parsed.username || parsed.password) return undefined
    return trimmed
  } catch {
    return undefined
  }
}

export function accountHoldReasonLabel(reason: AccountHoldReason): string {
  switch (reason) {
    case 'verification_required':
      return m.account_hold_reason_verification_required()
    case 'appeal_required':
      return m.account_hold_reason_appeal_required()
    case 'account_suspended':
      return m.account_hold_reason_account_suspended()
  }
}

export function accountHoldStatusTone(reason: AccountHoldReason): 'warning' | 'error' {
  return reason === 'account_suspended' ? 'error' : 'warning'
}

export function accountHoldDescription(reason: AccountHoldReason): string {
  switch (reason) {
    case 'verification_required':
      return m.account_hold_description_verification()
    case 'appeal_required':
      return m.account_hold_description_appeal()
    case 'account_suspended':
      return m.account_hold_description_suspended()
  }
}

export function accountHoldActionLabel(reason: AccountHoldReason): string {
  switch (reason) {
    case 'verification_required':
      return m.account_hold_open_verification()
    case 'appeal_required':
      return m.account_hold_open_appeal()
    case 'account_suspended':
      return m.account_hold_open_link()
  }
}

export function accountHoldLinkInputLabel(reason: AccountHoldReason): string {
  switch (reason) {
    case 'verification_required':
      return m.allowances_verification_link_label()
    case 'appeal_required':
      return m.allowances_verification_appeal_link_label()
    case 'account_suspended':
      return m.account_hold_link_label()
  }
}

export function verificationLinks(
  action?: string | null,
  help?: string | null,
): { actionUrl?: string; learnMoreUrl?: string } {
  return { actionUrl: safeExternalHttpUrl(action), learnMoreUrl: safeExternalHttpUrl(help) }
}

/**
 * Sync TanStack Query caches after `resumeAccountHold` resolves and invalidate all affected queries.
 */
export async function syncAccountHoldResolution(
  queryClient: QueryClient,
  providerId: string,
  result: ProviderAccountHoldResumeResult,
): Promise<void> {
  const nextHold: ProviderAccountHold | null = result.status === 'still_held' ? (result.account_hold ?? null) : null

  if (queryClient.getQueryData<Provider[]>(['providers']) !== undefined) {
    queryClient.setQueryData<Provider[]>(['providers'], (current) =>
      current?.map((provider) => (provider.id === providerId ? { ...provider, account_hold: nextHold } : provider)),
    )
  }

  if (queryClient.getQueryData<Provider>(['provider', providerId]) !== undefined) {
    queryClient.setQueryData<Provider>(['provider', providerId], (current) =>
      current ? { ...current, account_hold: nextHold } : current,
    )
  }

  if (queryClient.getQueryData<ProviderAllowanceTarget[]>(['provider-allowances']) !== undefined) {
    queryClient.setQueryData<ProviderAllowanceTarget[]>(['provider-allowances'], (current) =>
      current?.map((target) =>
        target.provider_id === providerId
          ? {
              ...target,
              account_hold: nextHold,
              snapshot: target.snapshot ? { ...target.snapshot, account_hold: nextHold } : target.snapshot,
            }
          : target,
      ),
    )
  }

  if (queryClient.getQueryData<ProviderAllowanceSnapshot | null>(['provider-allowance', providerId]) != null) {
    queryClient.setQueryData<ProviderAllowanceSnapshot | null>(['provider-allowance', providerId], (current) =>
      current ? { ...current, account_hold: nextHold } : current,
    )
  }

  await Promise.all([
    queryClient.invalidateQueries({ queryKey: ['providers'] }),
    queryClient.invalidateQueries({ queryKey: ['provider', providerId] }),
    queryClient.invalidateQueries({ queryKey: ['provider-allowances'] }),
    queryClient.invalidateQueries({ queryKey: ['provider-allowance', providerId] }),
  ])
}
