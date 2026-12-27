import type * as Admin from '#lib/generated/admin/types.gen.js'
import { adminSdk } from '#lib/admin-sdk.js'
import type { NodePolicy as WorkerPolicyInput } from '#lib/generated/admin/types.gen.js'
import {
  workerModelList,
  workerModelDiscover,
  workerModelHubResolve,
  workerModelCard,
  workerModelAcceptLicense,
  workerModelProbeLocal,
  workerModelImportLocal,
  workerModelUpdate,
  workerModelDelete,
  workerModelCheckUpdate,
  workerDownloadList,
  workerDownloadEnqueue,
  workerDownloadPause,
  workerDownloadResume,
  workerDownloadRetry,
  workerDownloadCancel,
  workerStorageGc,
  workerComponentList,
  workerComponentInstall,
  workerComponentPreflight,
  workerComponentUninstall,
  workerDownloadSettingsGet,
  workerDownloadSettingsUpdate,
  workerHubCredentialsGet,
  workerHubCredentialsPut,
  workerHubCredentialsDelete,
  type ComponentInstallApiRequestWritable,
  type ComponentPreflightApiRequest,
  type WorkerComponentUninstallData,
  type HubCredentialInputWritable,
  workerSwitchRemote,
  workerList,
  workerCreate,
  workerGet,
  workerUpdate,
  workerDelete,
  workerDrain,
  workerActivate,
  workerDisable,
  workerRevoke,
  workerEnrollmentList,
  workerEnrollmentIssue,
  workerEnrollmentRevoke,
  workerCredentialsRotate,
  workerTasks,
  workerTelemetry,
} from '#lib/generated/admin/index.js'
import type {
  CreateWorkerRequest,
  CreateWorkerResponse,
  DeleteWorkerModelQuery,
  DrainWorkerRequest,
  EnqueueModelDownloadRequest,
  HubResolveApiRequest,
  HubResolveApiResponse,
  ImportLocalModelsApiRequest,
  IssueEnrollmentTokenRequest,
  ModelCardApiRequest,
  ModelCardApiResponse,
  ModelCheckUpdateResponse,
  ModelImportLocalResponse,
  ModelProbeLocalResponse,
  ProbeLocalModelsApiRequest,
  RecordLicenseAcceptanceRequest,
  RotateWorkerCredentialResponse,
  StorageGcApiRequest,
  StorageGcResponse,
  UpdateWorkerModelRequest,
  UpdateWorkerRequest,
  WorkerDetailView,
  WorkerDownloadSettings,
  WorkerEnrollmentTokenView,
  WorkerModelDiscoverQuery,
  WorkerModelDiscoverResponse,
  WorkerModelDownloadJobRecord,
  WorkerModelInventoryItem,
  WorkerSummaryView,
  WorkerTasksPage,
  WorkerTasksQuery,
  WorkerTelemetryHistoryView,
  WorkerTelemetryHistoryWindow,
} from '#lib/types.js'

// 节点策略是整体替换，表单中清空的可选值应省略，不发送 null。
function workerInput<T extends UpdateWorkerRequest>(input: T) {
  const policy = input.node_policy
  const node_policy = policy
    ? (Object.fromEntries(Object.entries(policy).filter(([, value]) => value != null)) as WorkerPolicyInput)
    : undefined
  return { ...input, node_policy }
}

// 页面按完整的硬件快照读取设备列表，SDK 允许省略该列表。
function workerDetail(value: Admin.WorkerDetailView): WorkerDetailView {
  return value as WorkerDetailView
}

// 下载任务在页面中使用对象形式的 request_spec_json，SDK 仅声明 unknown。
function downloadJob(value: Admin.WorkerModelDownloadJobRecord): WorkerModelDownloadJobRecord {
  return value as WorkerModelDownloadJobRecord
}

export const workers = {
  list: async ({ signal }: { signal?: AbortSignal } = {}): Promise<WorkerSummaryView[]> =>
    (await workerList({ ...adminSdk, signal })).data.data.items,
  switchRemote: async (current_worker_id: string, target_worker_id: string, signal?: AbortSignal) => {
    await workerSwitchRemote({ ...adminSdk, body: { current_worker_id, target_worker_id }, signal })
  },
  create: async (input: CreateWorkerRequest, signal?: AbortSignal) =>
    (await workerCreate({ ...adminSdk, body: workerInput(input), signal })).data.data as CreateWorkerResponse,
  update: async (worker_id: string, input: UpdateWorkerRequest, signal?: AbortSignal) =>
    workerDetail(
      (await workerUpdate({ ...adminSdk, path: { worker_id }, body: workerInput(input), signal })).data.data,
    ),
  delete: async (worker_id: string, signal?: AbortSignal) => {
    await workerDelete({ ...adminSdk, path: { worker_id }, signal })
  },
  drain: async (worker_id: string, body: DrainWorkerRequest = {}, signal?: AbortSignal) =>
    workerDetail((await workerDrain({ ...adminSdk, path: { worker_id }, body, signal })).data.data),
  get: async (worker_id: string, signal?: AbortSignal) =>
    workerDetail((await workerGet({ ...adminSdk, path: { worker_id }, signal })).data.data),
  activate: async (worker_id: string, signal?: AbortSignal) =>
    workerDetail((await workerActivate({ ...adminSdk, path: { worker_id }, signal })).data.data),
  disable: async (worker_id: string, signal?: AbortSignal) =>
    workerDetail((await workerDisable({ ...adminSdk, path: { worker_id }, signal })).data.data),
  revoke: async (worker_id: string, signal?: AbortSignal) =>
    workerDetail((await workerRevoke({ ...adminSdk, path: { worker_id }, signal })).data.data),
  rotateCredentials: async (worker_id: string, signal?: AbortSignal): Promise<RotateWorkerCredentialResponse> =>
    (await workerCredentialsRotate({ ...adminSdk, path: { worker_id }, signal })).data.data,
  enrollmentTokens: {
    list: async (worker_id: string, signal?: AbortSignal): Promise<WorkerEnrollmentTokenView[]> =>
      (await workerEnrollmentList({ ...adminSdk, path: { worker_id }, signal })).data.data.items,
    create: async (worker_id: string, body: IssueEnrollmentTokenRequest = {}, signal?: AbortSignal) =>
      (await workerEnrollmentIssue({ ...adminSdk, path: { worker_id }, body, signal })).data.data,
    revoke: async (worker_id: string, token_id: string, signal?: AbortSignal) => {
      await workerEnrollmentRevoke({ ...adminSdk, path: { worker_id, token_id }, signal })
    },
  },
  downloadSettings: {
    get: async ({ signal }: { signal?: AbortSignal } = {}) =>
      (await workerDownloadSettingsGet({ ...adminSdk, signal })).data.data,
    update: async (body: WorkerDownloadSettings, signal?: AbortSignal) =>
      (await workerDownloadSettingsUpdate({ ...adminSdk, body, signal })).data.data,
  },
  hubCredentials: {
    get: async ({ signal }: { signal?: AbortSignal } = {}) =>
      (await workerHubCredentialsGet({ ...adminSdk, signal })).data.data,
    put: async (body: HubCredentialInputWritable, signal?: AbortSignal) =>
      (await workerHubCredentialsPut({ ...adminSdk, body, signal })).data.data,
    delete: async (hub: HubCredentialInputWritable['hub'], signal?: AbortSignal) => {
      await workerHubCredentialsDelete({ ...adminSdk, path: { hub }, signal })
    },
  },
  listTasks: async (worker_id: string, query: WorkerTasksQuery = {}, signal?: AbortSignal): Promise<WorkerTasksPage> =>
    (
      await workerTasks({
        ...adminSdk,
        path: { worker_id },
        query: { cursor: query.cursor ?? undefined, limit: query.limit ?? undefined },
        signal,
      })
    ).data.data,
  telemetryHistory: async (
    worker_id: string,
    window: WorkerTelemetryHistoryWindow = '1h',
    signal?: AbortSignal,
  ): Promise<WorkerTelemetryHistoryView> =>
    (await workerTelemetry({ ...adminSdk, path: { worker_id }, query: { window }, signal })).data.data,
  components: {
    list: async (worker_id: string, signal?: AbortSignal) =>
      (await workerComponentList({ ...adminSdk, path: { worker_id }, signal })).data.data,
    preflight: async (
      worker_id: string,
      component_id: string,
      body: ComponentPreflightApiRequest = {},
      signal?: AbortSignal,
    ) => (await workerComponentPreflight({ ...adminSdk, path: { worker_id, component_id }, body, signal })).data.data,
    install: async (
      worker_id: string,
      component_id: string,
      body: ComponentInstallApiRequestWritable = {},
      signal?: AbortSignal,
    ) => (await workerComponentInstall({ ...adminSdk, path: { worker_id, component_id }, body, signal })).data.data,
    uninstall: async (
      worker_id: string,
      component_id: string,
      query: WorkerComponentUninstallData['query'] = {},
      signal?: AbortSignal,
    ) => (await workerComponentUninstall({ ...adminSdk, path: { worker_id, component_id }, query, signal })).data.data,
  },
  models: {
    list: async (worker_id: string, signal?: AbortSignal) =>
      (await workerModelList({ ...adminSdk, path: { worker_id }, signal })).data.data as WorkerModelInventoryItem[],
    update: async (
      worker_id: string,
      engine_id: string,
      model_id: string,
      body: UpdateWorkerModelRequest,
      signal?: AbortSignal,
    ) =>
      (await workerModelUpdate({ ...adminSdk, path: { worker_id, engine_id, model_id }, body, signal })).data
        .data as WorkerModelInventoryItem,
    delete: async (
      worker_id: string,
      engine_id: string,
      model_id: string,
      query: DeleteWorkerModelQuery = {},
      signal?: AbortSignal,
    ) => (await workerModelDelete({ ...adminSdk, path: { worker_id, engine_id, model_id }, query, signal })).data.data,
    checkUpdate: async (
      worker_id: string,
      engine_id: string,
      model_id: string,
      signal?: AbortSignal,
    ): Promise<ModelCheckUpdateResponse> =>
      (await workerModelCheckUpdate({ ...adminSdk, path: { worker_id, engine_id, model_id }, signal })).data.data,
    probeLocal: async (
      worker_id: string,
      body: ProbeLocalModelsApiRequest,
      signal?: AbortSignal,
    ): Promise<ModelProbeLocalResponse> =>
      (await workerModelProbeLocal({ ...adminSdk, path: { worker_id }, body, signal })).data.data,
    importLocal: async (worker_id: string, body: ImportLocalModelsApiRequest, signal?: AbortSignal) =>
      (await workerModelImportLocal({ ...adminSdk, path: { worker_id }, body, signal })).data
        .data as ModelImportLocalResponse,
    discover: async (worker_id: string, query: WorkerModelDiscoverQuery = {}, signal?: AbortSignal) =>
      (await workerModelDiscover({ ...adminSdk, path: { worker_id }, query, signal })).data
        .data as WorkerModelDiscoverResponse,
    hubResolve: async (
      worker_id: string,
      body: HubResolveApiRequest,
      signal?: AbortSignal,
    ): Promise<HubResolveApiResponse> =>
      (await workerModelHubResolve({ ...adminSdk, path: { worker_id }, body, signal })).data.data,
    card: async (worker_id: string, body: ModelCardApiRequest, signal?: AbortSignal): Promise<ModelCardApiResponse> =>
      (await workerModelCard({ ...adminSdk, path: { worker_id }, body, signal })).data.data,
    acceptLicense: async (worker_id: string, body: RecordLicenseAcceptanceRequest, signal?: AbortSignal) =>
      (await workerModelAcceptLicense({ ...adminSdk, path: { worker_id }, body, signal })).data.data,
  },
  storageGc: async (
    worker_id: string,
    body: StorageGcApiRequest = {},
    signal?: AbortSignal,
  ): Promise<StorageGcResponse> =>
    (await workerStorageGc({ ...adminSdk, path: { worker_id }, body, signal })).data.data,
  downloads: {
    list: async (worker_id: string, signal?: AbortSignal) =>
      (await workerDownloadList({ ...adminSdk, path: { worker_id }, signal })).data
        .data as WorkerModelDownloadJobRecord[],
    enqueue: async (worker_id: string, body: EnqueueModelDownloadRequest, signal?: AbortSignal) =>
      downloadJob((await workerDownloadEnqueue({ ...adminSdk, path: { worker_id }, body, signal })).data.data),
    pause: async (worker_id: string, job_id: string, signal?: AbortSignal) =>
      downloadJob((await workerDownloadPause({ ...adminSdk, path: { worker_id, job_id }, signal })).data.data),
    resume: async (worker_id: string, job_id: string, signal?: AbortSignal) =>
      downloadJob((await workerDownloadResume({ ...adminSdk, path: { worker_id, job_id }, signal })).data.data),
    retry: async (worker_id: string, job_id: string, signal?: AbortSignal) =>
      downloadJob((await workerDownloadRetry({ ...adminSdk, path: { worker_id, job_id }, signal })).data.data),
    cancel: async (worker_id: string, job_id: string, signal?: AbortSignal) =>
      downloadJob((await workerDownloadCancel({ ...adminSdk, path: { worker_id, job_id }, signal })).data.data),
  },
}
