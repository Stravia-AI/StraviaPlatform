import {
  accountData,
  checkedCurrency,
  checkedRpm,
  checkedSpend,
  present,
  requireAccountResult,
} from '#lib/account-response.js'
import { adminSdk } from '#lib/admin-sdk.js'
import {
  currencyGet,
  currencySet,
  spendPreview,
  userQuotaRpmGet,
  userQuotaRpmUpdate,
  userQuotaSpendGet,
  userQuotaSpendUpdate,
} from '#lib/generated/admin/index.js'
import type { SpendResetPolicy, CustomCurrency } from '#lib/types.js'

/** Resolve the next UTC boundary without saving; rejects invalid schedules and aborted requests. */

export const previewSpendReset = async (body: SpendResetPolicy, signal: AbortSignal) => {
  const data = accountData((await spendPreview({ ...adminSdk, body, signal })).data)
  requireAccountResult(present(data?.next_reset_at) && Number.isFinite(Date.parse(data.next_reset_at)))
  return data
}

export const userSpend = {
  get: async () => checkedSpend(accountData((await userQuotaSpendGet(adminSdk)).data)),
  removeLimit: async () =>
    checkedSpend(accountData((await userQuotaSpendUpdate({ ...adminSdk, body: { spend_limit: null } })).data), true),
}

export const userRpm = {
  get: async () => checkedRpm(accountData((await userQuotaRpmGet(adminSdk)).data)),
  removeLimit: async () =>
    checkedRpm(accountData((await userQuotaRpmUpdate({ ...adminSdk, body: { rpm_limit: null } })).data), true),
}

export const currency = {
  get: async (): Promise<CustomCurrency | null> =>
    checkedCurrency(accountData((await currencyGet(adminSdk)).data).custom),
  save: async (body: { symbol: string; usd_rate: string }): Promise<CustomCurrency | null> =>
    checkedCurrency(accountData((await currencySet({ ...adminSdk, body })).data).custom, true),
}

export const currencyQueryKey = ['currency'] as const

export function currencyQueryOptions() {
  return { queryKey: currencyQueryKey, queryFn: currency.get, staleTime: 60_000 }
}
