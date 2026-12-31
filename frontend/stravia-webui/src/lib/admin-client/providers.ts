import type * as Admin from '#lib/generated/admin/types.gen.js'
import { refreshSnapshots } from '#lib/resource-writes.js'
import type { QueryClient } from '@tanstack/svelte-query'
import { adminSdk } from '#lib/admin-sdk.js'
import {
  providerList,
  providerCreate,
  providerModelList,
  providerModelCreate,
  providerModelSync,
  providerModelSyncState,
  providerModelUpdateSyncState,
  providerModelGet,
  providerModelUpdate,
  providerModelDelete,
  providerModelPrepare,
  providerModelSelect,
  providerModelRestoreSync,
  providerModelCapabilities,
  providerModelUnpause,
  providerModelUnpauseAll,
  providerAccountLinks,
  providerAccountResume,
  providerCostList,
  providerCostAppend,
  providerUpdate,
  providerDelete,
  providerPreview,
  providerPublishBindings,
  providerCreateOauth,
  providerCopy,
  providerCopyStatus,
  providerTest,
  providerTestModels,
  vendorList,
  catalogModels,
  modelChangeList,
  modelChangeGet,
  providerOauthStatus,
  providerOauthReconnect,
  providerOauthLogout,
  providerOauthBind,
  providerUpdateOauth,
  type ProviderModelChanges,
  type ProviderModelSpecification,
} from '#lib/generated/admin/index.js'
import type {
  NewProviderCostPlan,
  ProviderAccountHoldResumeResult,
  ProviderCostPlan,
  ProviderModelDetail,
  PreparedProviderModel,
  ProviderModelList,
  ProviderModelSelectionPolicy,
  ProviderModelSyncSummary,
  ProviderModelSyncState,
  UpdateProviderModelSyncState,
  ModelChangeQuery,
  ModelChangePage,
  ModelChangeRecord,
  CanonicalModelList,
  CreateProvider,
  Provider,
  ProviderOAuthStatusData,
  UpdateProvider,
  ProviderMetadata,
  ProviderConfigurationPreview,
  ProviderConfigurationPreviewInput,
  ProviderConnectionCheckInput,
  ProviderConnectionCheckResult,
} from '#lib/types.js'

// SDK 未描述部分凭据和插件字段的具体结构。
function providerView(value: Admin.ManagedProvider): Provider {
  return value as Provider
}

// SDK 将模型快照状态描述为 unknown；页面沿用领域模型。
function modelDetail(value: Admin.ProviderModelDetail): ProviderModelDetail {
  return value as ProviderModelDetail
}

export const modelChanges = {
  list: async (query: ModelChangeQuery = {}, signal?: AbortSignal): Promise<ModelChangePage> => {
    const { items, next_cursor } = (await modelChangeList({ ...adminSdk, query, signal })).data.data
    return { records: items as ModelChangeRecord[], next_cursor: next_cursor ?? null }
  },
  get: async (change_id: string, signal?: AbortSignal) =>
    (await modelChangeGet({ ...adminSdk, path: { change_id }, signal })).data.data as ModelChangeRecord,
}

export const providers = {
  descriptors: async ({ signal }: { signal?: AbortSignal } = {}) =>
    (await vendorList({ ...adminSdk, signal })).data.data.items as ProviderMetadata[],
  choices: async ({ signal }: { signal?: AbortSignal } = {}) =>
    (await vendorList({ ...adminSdk, signal, query: { selectable: true } })).data.data.items as ProviderMetadata[],
  list: async ({ signal }: { signal?: AbortSignal } = {}) =>
    (await providerList({ ...adminSdk, signal })).data.data.items as Provider[],
  create: async (body: CreateProvider) => providerView((await providerCreate({ ...adminSdk, body })).data.data),
  previewConfiguration: async (body: ProviderConfigurationPreviewInput, signal?: AbortSignal) =>
    (await providerPreview({ ...adminSdk, body, signal })).data.data as ProviderConfigurationPreview,
  connectCopy: async (
    provider_id: string,
    request_id: string,
    copy_targets: boolean,
    input: CreateProvider,
    session_id?: string,
  ) => {
    const receipt = (
      await providerCopy({ ...adminSdk, path: { provider_id }, body: { request_id, copy_targets, input, session_id } })
    ).data.data
    return { ...receipt, provider: providerView(receipt.provider) }
  },
  copyStatus: async (provider_id: string, request_id: string, signal?: AbortSignal) =>
    providerView(
      (await providerCopyStatus({ ...adminSdk, path: { provider_id, request_id }, signal })).data.data.provider,
    ),
  publishBindings: async () => {
    await providerPublishBindings(adminSdk)
  },
  update: async (provider_id: string, body: UpdateProvider) =>
    providerView((await providerUpdate({ ...adminSdk, path: { provider_id }, body })).data.data),
  updateOAuth: async (provider_id: string, input: UpdateProvider, session_id: string) => {
    const result = (await providerUpdateOauth({ ...adminSdk, path: { provider_id }, body: { input, session_id } })).data
      .data
    return { ...result, provider: providerView(result.provider) }
  },
  delete: async (provider_id: string) => {
    await providerDelete({ ...adminSdk, path: { provider_id } })
  },
  test: async (provider_id: string, body: ProviderConnectionCheckInput = {}, signal?: AbortSignal) =>
    (await providerTest({ ...adminSdk, path: { provider_id }, body, signal })).data
      .data as ProviderConnectionCheckResult,
  testModels: async (provider_id: string, signal?: AbortSignal) =>
    (await providerTestModels({ ...adminSdk, path: { provider_id }, signal })).data.data.items,
  /** Fetch safe links (including retained appeal URLs) without resuming or updating query caches. */
  accountHoldLinks: async (provider_id: string, signal?: AbortSignal) =>
    (await providerAccountLinks({ ...adminSdk, path: { provider_id }, signal })).data.data,
  resumeAccountHold: async (provider_id: string, force = false) =>
    (await providerAccountResume({ ...adminSdk, path: { provider_id }, body: { force } })).data
      .data as ProviderAccountHoldResumeResult,
  clearModelAllowanceSuspensions: async (provider_id: string, model_id: string) => {
    await providerModelUnpause({ ...adminSdk, path: { provider_id }, query: { model_id } })
  },
  unpauseAllModels: async (provider_id: string) => {
    await providerModelUnpauseAll({ ...adminSdk, path: { provider_id } })
  },
  costPlans: async (provider_id: string, signal?: AbortSignal) =>
    (await providerCostList({ ...adminSdk, path: { provider_id }, signal })).data.data.items as ProviderCostPlan[],
  appendCostPlan: async (provider_id: string, body: NewProviderCostPlan) =>
    (await providerCostAppend({ ...adminSdk, path: { provider_id }, body })).data.data as ProviderCostPlan,
  models: async (provider_id: string, signal?: AbortSignal): Promise<ProviderModelList> => {
    const { items, allowance_suspensions, fingerprint_statuses, model_routing_holds } = (
      await providerModelList({ ...adminSdk, path: { provider_id }, signal })
    ).data.data
    return { models: items, allowance_suspensions, fingerprint_statuses, model_routing_holds } as ProviderModelList
  },
  syncModels: async (provider_id: string) =>
    (await providerModelSync({ ...adminSdk, path: { provider_id } })).data.data as ProviderModelSyncSummary,
  syncState: async (provider_id: string, signal?: AbortSignal) =>
    (await providerModelSyncState({ ...adminSdk, path: { provider_id }, signal })).data.data as ProviderModelSyncState,
  updateSyncState: async (provider_id: string, body: UpdateProviderModelSyncState) =>
    (await providerModelUpdateSyncState({ ...adminSdk, path: { provider_id }, body })).data
      .data as ProviderModelSyncState,
  prepareModel: async (provider_id: string, model_id: string, template_id?: string, signal?: AbortSignal) =>
    (await providerModelPrepare({ ...adminSdk, path: { provider_id }, body: { model_id, template_id }, signal })).data
      .data as PreparedProviderModel,
  model: async (provider_id: string, model_id: string, signal?: AbortSignal) =>
    modelDetail(
      (await providerModelGet({ ...adminSdk, path: { provider_id }, query: { model_id }, signal })).data.data,
    ),
  createManualModel: async (provider_id: string, model_id: string, metadataJson: string, template_id?: string) =>
    modelDetail(
      (
        await providerModelCreate({
          ...adminSdk,
          path: { provider_id },
          body: { model_id, metadata: JSON.parse(metadataJson) as ProviderModelSpecification, template_id },
        })
      ).data.data,
    ),
  updateModel: async (provider_id: string, model_id: string, changes: ProviderModelChanges, revision: number) =>
    modelDetail(
      (await providerModelUpdate({ ...adminSdk, path: { provider_id }, body: { model_id, revision, changes } })).data
        .data,
    ),
  updateModelSelection: async (
    provider_id: string,
    model_id: string,
    policy: ProviderModelSelectionPolicy,
    revision: number,
  ) =>
    modelDetail(
      (await providerModelSelect({ ...adminSdk, path: { provider_id }, body: { model_id, policy, revision } })).data
        .data,
    ),
  restoreModelSync: async (provider_id: string, model_id: string, fields: string[], revision: number) =>
    modelDetail(
      (await providerModelRestoreSync({ ...adminSdk, path: { provider_id }, body: { model_id, revision, fields } }))
        .data.data,
    ),
  deleteManualModel: async (provider_id: string, model_id: string) => {
    await providerModelDelete({ ...adminSdk, path: { provider_id }, query: { model_id } })
  },
  capabilities: async (provider_id: string, model_id: string, signal?: AbortSignal) =>
    (await providerModelCapabilities({ ...adminSdk, path: { provider_id }, query: { model_id }, signal })).data.data,
  oauthStatus: async (provider_id: string, signal?: AbortSignal) =>
    (await providerOauthStatus({ ...adminSdk, path: { provider_id }, signal })).data.data as ProviderOAuthStatusData,
  reconnectOAuth: async (provider_id: string) => {
    await providerOauthReconnect({ ...adminSdk, path: { provider_id } })
  },
  logoutOAuth: async (provider_id: string) => {
    await providerOauthLogout({ ...adminSdk, path: { provider_id } })
  },
  bindOAuth: async (provider_id: string, session_id: string) => {
    await providerOauthBind({ ...adminSdk, path: { provider_id }, body: { session_id } })
  },
  createOAuth: async (session_id: string, input: CreateProvider) =>
    providerView((await providerCreateOauth({ ...adminSdk, body: { session_id, input } })).data.data.provider),
}

export const catalog = {
  canonicalModels: async (signal?: AbortSignal): Promise<CanonicalModelList> => {
    const { revision, generated_at, items } = (await catalogModels({ ...adminSdk, signal })).data.data
    return { revision, generated_at, models: items }
  },
}

// 失效前中止旧清单读取；非活动查询不会自动重取，不能让迟到的结果清掉失效标记。
export async function refreshProviderConnection(queryClient: QueryClient, id: string) {
  const models = ['provider-models', id]
  await queryClient.cancelQueries({ queryKey: models })
  return refreshSnapshots(queryClient, [['providers'], models])
}
