import type * as Admin from '#lib/generated/admin/types.gen.js'
import { accountData, checkedKeyPage } from '#lib/account-response.js'
import { adminSdk } from '#lib/admin-sdk.js'
import * as snapshot from '#lib/media-snapshot.js'
import { projectWebSnapshot } from '#lib/web-snapshot.js'
import {
  apiKeyList,
  apiKeyCreate,
  apiKeyGet,
  apiKeyUpdate,
  apiKeyDelete,
  apiKeyRotate,
  apiKeyRebind,
  apiKeyReveal,
  apiKeyResetSpend,
  projectModels,
  projectCapabilities,
  projectSetWebFetch,
  projectSetWebSearch,
  projectSetMediaUnderstandingImage,
  projectSetMediaUnderstandingAudio,
  projectSetMediaGenerationImage,
  projectSetMediaGenerationSpeech,
  projectSetReversibleRedaction,
  projectRedactionList,
  projectRedactionCreate,
  projectRedactionUpdate,
  projectRedactionDelete,
  projectRedactionTest,
  projectCreate,
  projectDelete,
  projectGet,
  projectList,
  projectResetSpend,
  projectUpdate,
  type ProjectView,
} from '#lib/generated/admin/index.js'
import type {
  ApiKey,
  ApiKeySpend,
  AudioUnderstandingOverride,
  CreateProject,
  EffectiveProjectConfigView,
  FeatureOverride,
  ImageUnderstandingOverride,
  MediaGenerationCapabilityConfig,
  Project,
  ProjectModel,
  ReversibleRedactionProjectOverride,
  UpdateProject,
  WebSearchOverride,
  CustomCredentialRule,
  CustomCredentialRuleInput,
  CreateApiKey,
  UpdateApiKey,
} from '#lib/types.js'

// OpenAPI 的 string 不能表达 TypeScript 的模板字面量；在 UI 边界收窄内置图标和 PNG。
function checkIcon(value: ProjectView): asserts value is ProjectView & Pick<Project, 'icon'> {
  const icon = value.icon
  if (
    icon !== undefined &&
    !['orbit', 'folder', 'box', 'code', 'rocket', 'globe', 'layers', 'flask-conical'].includes(icon) &&
    !icon.startsWith('data:image/png;base64,')
  ) {
    throw new Error('Invalid project icon')
  }
}

function projectView(value: ProjectView): Project {
  checkIcon(value)
  return value
}

function keyOptions(id: string, projectId?: string) {
  return { ...adminSdk, path: { api_key_id: id }, query: { project_id: projectId } }
}

// SDK 将覆盖模式描述为 string；Web 配置读取和写回仍交由 projectWebSnapshot 核验。
function effectiveConfig(value: Admin.ProjectCapabilities): EffectiveProjectConfigView {
  return value as EffectiveProjectConfigView
}

export const projects = {
  /** Active client models for this project. Rejects unavailable projects instead of querying global settings. */
  models: async (id: string) =>
    (await projectModels({ ...adminSdk, path: { project_id: id } })).data.data as ProjectModel[],
  list: async () => (await projectList(adminSdk)).data.data.items.map(projectView),
  get: async (id: string) => projectView((await projectGet({ ...adminSdk, path: { project_id: id } })).data.data),
  create: async (body: CreateProject) => projectView((await projectCreate({ ...adminSdk, body })).data.data),
  update: async (id: string, body: UpdateProject) =>
    projectView((await projectUpdate({ ...adminSdk, path: { project_id: id }, body })).data.data),
  delete: async (id: string) => {
    await projectDelete({ ...adminSdk, path: { project_id: id } })
  },
  resetSpend: async (id: string): Promise<ApiKeySpend> =>
    (await projectResetSpend({ ...adminSdk, path: { project_id: id } })).data.data,
  effectiveConfig: async (id: string) =>
    projectWebSnapshot(
      effectiveConfig(snapshot.unwrap((await projectCapabilities({ ...adminSdk, path: { project_id: id } })).data)),
      id,
    ),
  features: {
    updateWebFetch: async (id: string, body: FeatureOverride<{ enabled: boolean }>) =>
      projectWebSnapshot(
        effectiveConfig((await projectSetWebFetch({ ...adminSdk, path: { project_id: id }, body })).data.data),
        id,
      ),
    updateWebSearch: async (id: string, body: FeatureOverride<WebSearchOverride>) =>
      projectWebSnapshot(
        effectiveConfig((await projectSetWebSearch({ ...adminSdk, path: { project_id: id }, body })).data.data),
        id,
      ),
    updateMediaUnderstandingImage: async (id: string, body: FeatureOverride<ImageUnderstandingOverride>) =>
      projectWebSnapshot(
        effectiveConfig(
          snapshot.unwrap(
            (await projectSetMediaUnderstandingImage({ ...adminSdk, path: { project_id: id }, body })).data,
          ),
        ),
        id,
      ),
    updateMediaUnderstandingAudio: async (id: string, body: FeatureOverride<AudioUnderstandingOverride>) =>
      projectWebSnapshot(
        effectiveConfig(
          snapshot.unwrap(
            (await projectSetMediaUnderstandingAudio({ ...adminSdk, path: { project_id: id }, body })).data,
          ),
        ),
        id,
      ),
    updateMediaGenerationImage: async (id: string, body: FeatureOverride<MediaGenerationCapabilityConfig>) =>
      projectWebSnapshot(
        effectiveConfig(
          snapshot.unwrap((await projectSetMediaGenerationImage({ ...adminSdk, path: { project_id: id }, body })).data),
        ),
        id,
      ),
    updateMediaGenerationSpeech: async (id: string, body: FeatureOverride<MediaGenerationCapabilityConfig>) =>
      projectWebSnapshot(
        effectiveConfig(
          snapshot.unwrap(
            (await projectSetMediaGenerationSpeech({ ...adminSdk, path: { project_id: id }, body })).data,
          ),
        ),
        id,
      ),
    updateReversibleRedaction: async (id: string, body: FeatureOverride<ReversibleRedactionProjectOverride>) =>
      effectiveConfig((await projectSetReversibleRedaction({ ...adminSdk, path: { project_id: id }, body })).data.data),
  },
  redaction: {
    customRules: {
      list: async (project_id: string): Promise<CustomCredentialRule[]> =>
        (await projectRedactionList({ ...adminSdk, path: { project_id } })).data.data,
      create: async (project_id: string, body: CustomCredentialRuleInput): Promise<CustomCredentialRule> =>
        (await projectRedactionCreate({ ...adminSdk, path: { project_id }, body })).data.data,
      update: async (
        project_id: string,
        rule_id: string,
        body: CustomCredentialRuleInput,
      ): Promise<CustomCredentialRule> =>
        (await projectRedactionUpdate({ ...adminSdk, path: { project_id, rule_id }, body })).data.data,
      delete: async (project_id: string, rule_id: string) => {
        await projectRedactionDelete({ ...adminSdk, path: { project_id, rule_id } })
      },
    },
    test: async (project_id: string, text: string) =>
      (await projectRedactionTest({ ...adminSdk, path: { project_id }, body: { text } })).data.data,
  },
}

export const apiKeys = {
  list: async (): Promise<ApiKey[]> => checkedKeyPage(accountData((await apiKeyList(adminSdk)).data)),
  listByProject: async (project_id: string): Promise<ApiKey[]> =>
    checkedKeyPage(accountData((await apiKeyList({ ...adminSdk, query: { project_id } })).data)),
  get: async (projectId: string, id: string): Promise<ApiKey> => (await apiKeyGet(keyOptions(id, projectId))).data.data,
  create: async (body: CreateApiKey, project_id?: string) =>
    (await apiKeyCreate({ ...adminSdk, query: { project_id }, body })).data.data,
  update: async (id: string, body: UpdateApiKey, projectId?: string): Promise<ApiKey> =>
    (await apiKeyUpdate({ ...keyOptions(id, projectId), body })).data.data,
  rotate: async (id: string, key: string, projectId?: string) =>
    (await apiKeyRotate({ ...keyOptions(id, projectId), body: { key } })).data.data.key,
  reveal: async (id: string, projectId?: string, signal?: AbortSignal) =>
    (await apiKeyReveal({ ...keyOptions(id, projectId), signal })).data.data.key,
  rebind: async (id: string, project_id: string): Promise<ApiKey> =>
    (await apiKeyRebind({ ...adminSdk, path: { api_key_id: id }, body: { project_id } })).data.data,
  delete: async (id: string, projectId?: string) => {
    await apiKeyDelete(keyOptions(id, projectId))
  },
  resetSpend: async (id: string, projectId?: string): Promise<ApiKeySpend> =>
    (await apiKeyResetSpend(keyOptions(id, projectId))).data.data,
}
