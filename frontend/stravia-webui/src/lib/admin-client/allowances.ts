import { adminSdk } from '#lib/admin-sdk.js'
import {
  providerAllowanceList,
  providerAllowanceGet,
  providerAllowanceRefresh,
  providerAllowanceReset,
  providerAllowanceGuards,
} from '#lib/generated/admin/index.js'
import type {
  ProviderAllowanceSnapshot,
  ProviderAllowanceGuardUpdate,
  ProviderAllowanceTarget,
  ProviderAllowanceResetRequest,
} from '#lib/types.js'

export const allowances = {
  list: async ({ signal }: { signal?: AbortSignal } = {}) =>
    (await providerAllowanceList({ ...adminSdk, signal })).data.data.items as ProviderAllowanceTarget[],
  get: async (provider_id: string, signal?: AbortSignal) =>
    (await providerAllowanceGet({ ...adminSdk, path: { provider_id }, signal })).data
      .data as ProviderAllowanceSnapshot | null,
  refresh: async (provider_id: string) =>
    (await providerAllowanceRefresh({ ...adminSdk, path: { provider_id } })).data.data as ProviderAllowanceSnapshot,
  reset: async (provider_id: string, body: ProviderAllowanceResetRequest) =>
    (await providerAllowanceReset({ ...adminSdk, path: { provider_id }, body })).data.data,
  replaceGuards: async (provider_id: string, keys: string[]) =>
    (await providerAllowanceGuards({ ...adminSdk, path: { provider_id }, body: { keys } })).data
      .data as ProviderAllowanceGuardUpdate,
}
