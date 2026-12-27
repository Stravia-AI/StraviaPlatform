import { adminSdk } from '#lib/admin-sdk.js'
import * as snapshot from '#lib/media-snapshot.js'
import {
  mediaGenerationGet,
  mediaGenerationUpdate,
  mediaGenerationEligibleRoutes,
  mediaUnderstandingGet,
  mediaUnderstandingUpdate,
} from '#lib/generated/admin/index.js'
import { accessSnapshot, searchSnapshot, routeSnapshot } from '#lib/web-snapshot.js'
import {
  webProviderKindList,
  webProviderList,
  webProviderCreate,
  webProviderGet,
  webProviderUpdate,
  webProviderDelete,
  webProviderTest,
  webAccessGet,
  webAccessUpdate,
  webSearchGet,
  webSearchUpdate,
  webSearchExternalRoutes,
} from '#lib/generated/admin/index.js'
import type {
  CreateWebProvider,
  UpdateWebProvider,
  WebAccessSettings,
  UpdateWebSearchConfig,
  MediaUnderstandingConfigView,
  MediaUnderstandingKind,
  UpdateMediaUnderstandingConfig,
  MediaGenerationConfig,
  MediaGenerationConfigView,
  MediaGenerationKind,
  EligibleMediaGenerationRoute,
} from '#lib/types.js'

export const webAccess = {
  kinds: { list: async () => (await webProviderKindList(adminSdk)).data.data },
  providers: {
    list: async () => (await webProviderList(adminSdk)).data.data,
    get: async (id: string) => (await webProviderGet({ ...adminSdk, path: { id } })).data.data,
    create: async (body: CreateWebProvider) => (await webProviderCreate({ ...adminSdk, body })).data.data,
    update: async (id: string, body: UpdateWebProvider) =>
      (await webProviderUpdate({ ...adminSdk, path: { id }, body })).data.data,
    delete: async (id: string) => {
      await webProviderDelete({ ...adminSdk, path: { id } })
    },
    test: async (id: string) => (await webProviderTest({ ...adminSdk, path: { id } })).data.data,
  },
  settings: {
    get: async () => accessSnapshot((await webAccessGet(adminSdk)).data.data),
    update: async (body: WebAccessSettings) => accessSnapshot((await webAccessUpdate({ ...adminSdk, body })).data.data),
  },
}

export const webSearch = {
  config: {
    get: async () => searchSnapshot((await webSearchGet(adminSdk)).data.data),
    update: async (input: UpdateWebSearchConfig) =>
      searchSnapshot(
        (
          await webSearchUpdate({
            ...adminSdk,
            body: {
              ...input,
              backend: input.backend ? { kind: 'external', route_id: input.backend.route_id ?? null } : null,
            },
          })
        ).data.data,
      ),
  },
  externalRoutes: async () => routeSnapshot((await webSearchExternalRoutes(adminSdk)).data.data),
}

export const mediaUnderstanding = {
  get: async (): Promise<MediaUnderstandingConfigView> =>
    snapshot.understanding(snapshot.unwrap((await mediaUnderstandingGet(adminSdk)).data)),
  update: async (kind: MediaUnderstandingKind, input: UpdateMediaUnderstandingConfig & { revision: number }) =>
    snapshot.understanding(
      snapshot.unwrap((await mediaUnderstandingUpdate({ ...adminSdk, path: { kind }, body: input })).data),
    ),
}

export const mediaGeneration = {
  config: {
    get: async (): Promise<MediaGenerationConfigView> =>
      snapshot.generation(snapshot.unwrap((await mediaGenerationGet(adminSdk)).data)),
    update: async (input: MediaGenerationConfig & { revision: number }) =>
      snapshot.generation(snapshot.unwrap((await mediaGenerationUpdate({ ...adminSdk, body: input })).data)),
  },
  eligibleRoutes: async (kind: MediaGenerationKind = 'image'): Promise<EligibleMediaGenerationRoute[]> =>
    snapshot.generationRoutes(
      snapshot.unwrap((await mediaGenerationEligibleRoutes({ ...adminSdk, query: { kind } })).data),
    ),
}
