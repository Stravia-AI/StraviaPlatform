import { createQuery, skipToken } from '@tanstack/svelte-query'
import { admin, currencyQueryOptions } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { displayCurrency } from '#lib/money.js'
import * as m from '#lib/paraglide/messages.js'
import { resetDelay, resetPolicy, samePolicy, spendIssue, type SpendDraft } from '#lib/spend.js'
import type { Project, SpendResetPolicy } from '#lib/types.js'

// Discard partial input and cancel obsolete previews, including when the sheet closes.
async function preview(policy: SpendResetPolicy, signal: AbortSignal): Promise<string> {
  const { promise, resolve } = Promise.withResolvers<void>()
  const timer = setTimeout(resolve, 250)
  const cancel = () => {
    clearTimeout(timer)
    resolve()
  }
  signal.addEventListener('abort', cancel, { once: true })
  await promise
  signal.removeEventListener('abort', cancel)
  signal.throwIfAborted()
  return (await admin.previewSpendReset(policy, signal)).next_reset_at
}

/**
 * Observe the open draft, current saved schedule and server counter without modifying the draft.
 * A capped amount requires a known currency. New schedules require a successful Core preview.
 * Failures are exposed for inline retry and block submission until resolved.
 */
export function createSpendEditor(
  draft: () => SpendDraft,
  active: () => boolean,
  current?: () => Pick<Project, 'spend_reset_policy' | 'spend'> | undefined,
) {
  const currency = createQuery(() => ({ ...currencyQueryOptions(), enabled: active() }))
  const symbol = $derived(currency.isSuccess ? displayCurrency(currency.data).symbol : undefined)
  const policy = $derived(resetPolicy(draft()))
  // The enclosing resource query refreshes the saved projection at the next boundary.
  const stored = $derived.by(() => {
    const saved = current?.()
    return policy && samePolicy(policy, saved?.spend_reset_policy ?? null) ? saved?.spend?.next_reset_at : null
  })
  const schedule = createQuery(() => {
    const input = active() && symbol && !stored ? policy : null
    return {
      queryKey: ['spend-preview', input],
      queryFn: input ? ({ signal }) => preview(input, signal) : skipToken,
      staleTime: 0,
      gcTime: 0,
      retry: false,
      refetchIntervalInBackground: true,
      refetchInterval: (query) => resetDelay(query.state.data),
    }
  })
  const issue = $derived.by(() => {
    const value = draft()
    if (value.mode === 'unlimited') return ''
    if (!symbol) return currency.error ? m.currency_not_loaded() : m.common_loading()
    const error = spendIssue(value)
    if (error || !policy || stored) return error
    if (schedule.error) return m.spend_preview_failed({ reason: localizeBackendErrorMessage(schedule.error) })
    return schedule.data ? '' : m.common_loading()
  })
  return {
    currency,
    schedule,
    get symbol() {
      return symbol
    },
    get policy() {
      return policy
    },
    get next() {
      return stored ?? schedule.data
    },
    get issue() {
      return issue
    },
  }
}
