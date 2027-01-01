import { adminSdk } from '#lib/admin-sdk.js'
import { readReport, reports } from '#lib/report-response.js'
import * as snapshot from '#lib/media-snapshot.js'
import {
  platformLlmGet,
  platformLlmUpdate,
  platformLlmConversationTitle,
  platformLlmProviderConfigGroup,
} from '#lib/generated/admin/index.js'
import { systemCapabilities, systemStatus } from '#lib/generated/admin/index.js'
import { getAuthState, restoreAuthentication } from '#lib/auth.js'
import { instanceSettings, productUpdates } from '#lib/instance-settings.js'
import type { UpdateChannel } from '#lib/product-update.js'
import type {
  ConversationTitleInput,
  ConversationTitleResult,
  GenerateProviderConfigGroupInput,
  GenerateProviderConfigGroupResult,
  PlatformLlmConfigView,
  UpdatePlatformLlmConfig,
} from '#lib/types.js'

export const settings = { ...instanceSettings, status: () => readReport(systemStatus(adminSdk), reports.status) }

export const updates = productUpdates

export const platformLlm = {
  get: async (): Promise<PlatformLlmConfigView> =>
    snapshot.taskModel(snapshot.unwrap((await platformLlmGet(adminSdk)).data)),
  update: async (data: UpdatePlatformLlmConfig) =>
    snapshot.taskModel(snapshot.unwrap((await platformLlmUpdate({ ...adminSdk, body: data })).data)),
  generateConversationTitle: async (data: ConversationTitleInput): Promise<ConversationTitleResult> =>
    snapshot.title(snapshot.unwrap((await platformLlmConversationTitle({ ...adminSdk, body: data })).data)),
  generateProviderConfigGroup: async (
    data: GenerateProviderConfigGroupInput,
  ): Promise<GenerateProviderConfigGroupResult> =>
    snapshot.group(snapshot.unwrap((await platformLlmProviderConfigGroup({ ...adminSdk, body: data })).data)),
}

export const capabilities = { get: () => readReport(systemCapabilities(adminSdk), reports.capabilities) }

// 仅缓存已登录账号的显示信息，不把会话或权限判断放入查询缓存。
export const adminIdentityQuery = {
  queryKey: ['admin-identity'] as const,
  queryFn: async () => {
    const state = await restoreAuthentication(await getAuthState())
    return state.mode === 'server' && state.authenticated ? { username: state.username } : null
  },
}

export const capabilitiesQueryKey = ['capabilities'] as const

export function capabilitiesQueryOptions(projectId?: string) {
  return {
    queryKey: projectId ? ([...capabilitiesQueryKey, projectId] as const) : capabilitiesQueryKey,
    queryFn: projectId
      ? () => readReport(systemCapabilities({ ...adminSdk, query: { project_id: projectId } }), reports.capabilities)
      : capabilities.get,
    staleTime: 60_000,
    retry: false,
  }
}

export function productUpdateNotesQueryOptions(
  channel: UpdateChannel,
  targetVersion: string | undefined,
  enabled: boolean,
) {
  const normalizedVersion = targetVersion?.trim() || undefined
  return {
    queryKey: ['product-update-notes', channel, normalizedVersion] as const,
    queryFn: ({ signal }: { signal: AbortSignal }) => updates.notes(normalizedVersion, signal),
    enabled,
    staleTime: 5 * 60_000,
    retry: false,
  }
}

export const platformLlmQueryKey = ['platform-llm-config'] as const

export function platformLlmQueryOptions() {
  return { queryKey: platformLlmQueryKey, queryFn: platformLlm.get, staleTime: 60_000 }
}
