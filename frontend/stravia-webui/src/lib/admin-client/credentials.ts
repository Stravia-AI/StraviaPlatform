import { adminSdk } from '#lib/admin-sdk.js'
import {
  builtinSnapshot,
  customSnapshot,
  discoveryPage,
  reusePage,
  receipt,
  redactionData,
  ruleReceipt,
} from '#lib/redaction-snapshot.js'
import {
  redactionRules,
  redactionDisable,
  redactionTest,
  redactionCustomList,
  redactionCustomCreate,
  redactionCustomUpdate,
  redactionCustomDelete,
  redactionDiscoveryList,
  redactionDiscoveryHit,
  redactionDiscoveryReuses,
} from '#lib/generated/admin/index.js'
import type {
  CredentialMatch,
  CustomCredentialRuleInput,
  CredentialDiscoveryQuery,
  CredentialDiscoveryPage,
  CredentialHitDetail,
  CredentialHitReuseQuery,
  CredentialHitReuses,
} from '#lib/types.js'

export const credentialProtection = {
  rules: async (signal?: AbortSignal) =>
    builtinSnapshot(redactionData((await redactionRules({ ...adminSdk, signal })).data)),
  setDisabledRules: async (ruleIds: string[]) => {
    const data = redactionData((await redactionDisable({ ...adminSdk, body: { rule_ids: ruleIds } })).data)
    if (!Array.isArray(data.rule_ids) || !data.rule_ids.every((id) => typeof id === 'string'))
      throw new Error('Invalid rule IDs')
    return data
  },
  discoveries: async (query: CredentialDiscoveryQuery = {}, signal?: AbortSignal): Promise<CredentialDiscoveryPage> =>
    discoveryPage(redactionData((await redactionDiscoveryList({ ...adminSdk, query, signal })).data)),
  hit: async (
    id: string,
    index: number,
    options: { reveal?: boolean } = {},
    signal?: AbortSignal,
  ): Promise<CredentialHitDetail> => {
    const detail = redactionData(
      (
        await redactionDiscoveryHit({
          ...adminSdk,
          path: { id, index: String(index) },
          query: options.reveal ? { reveal: true } : {},
          signal,
        })
      ).data,
    )
    if (detail.state === 'unavailable') {
      if ('text' in detail) throw new Error('Unexpected unavailable hit text')
    } else {
      if (!options.reveal && detail.masked !== true) throw new Error('Expected masked hit')
      if (detail.state !== 'available' || typeof detail.text !== 'string' || !Array.isArray(detail.matches))
        throw new Error('Incomplete hit')
    }
    return detail
  },
  reuses: async (id: string, query: CredentialHitReuseQuery = {}, signal?: AbortSignal): Promise<CredentialHitReuses> =>
    reusePage(redactionData((await redactionDiscoveryReuses({ ...adminSdk, path: { id }, query, signal })).data)),
  test: async (text: string): Promise<{ matches: CredentialMatch[] }> =>
    redactionData((await redactionTest({ ...adminSdk, body: { text } })).data),
  customRules: {
    list: async (signal?: AbortSignal) =>
      customSnapshot(redactionData((await redactionCustomList({ ...adminSdk, signal })).data)),
    create: async (body: CustomCredentialRuleInput) =>
      ruleReceipt(redactionData((await redactionCustomCreate({ ...adminSdk, body })).data)),
    update: async (
      id: string,
      body: Omit<CustomCredentialRuleInput, 'spec'> & Partial<Pick<CustomCredentialRuleInput, 'spec'>>,
    ) => ruleReceipt(redactionData((await redactionCustomUpdate({ ...adminSdk, path: { id }, body })).data), id),
    delete: async (id: string) => {
      const result = receipt((await redactionCustomDelete({ ...adminSdk, path: { id } })).data)
      if (result.ok !== true || Object.keys(result).length !== 1) throw new Error('Invalid deletion receipt')
    },
  },
}
