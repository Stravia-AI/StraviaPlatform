import { writeOutcome } from '#lib/resource-writes.js'
import { modelIdFromCatalogId } from './catalog-model-id'
import type { ProviderModelSubmission } from './components/price-form'
import type {
  PreparedProviderModel,
  ProviderModelDetail,
  ProviderModelChanges,
  ProviderModelMetadata,
  ProviderModelSelectionPolicy,
} from './types'

export function setModelLimit(metadata: ProviderModelMetadata, field: 'context' | 'output', value: string): void {
  metadata.limit ??= {}
  metadata.limit[field] = value === '' ? null : Number(value)
}

export function validOutputLimit(value: number | null | undefined): boolean {
  return value == null || (Number.isSafeInteger(value) && value >= 1)
}

function modelNotFound(error: unknown): boolean {
  return (
    !!error &&
    typeof error === 'object' &&
    'status' in error &&
    error.status === 404 &&
    'code' in error &&
    error.code === 'PROVIDER_MODEL_NOT_FOUND'
  )
}

export type ProviderModelEditingOperation = 'save' | 'selection' | 'restore' | 'delete'
export interface ProviderModelEditingApi {
  model(providerId: string, modelId: string, signal?: AbortSignal): Promise<ProviderModelDetail>
  prepareModel(
    providerId: string,
    modelId: string,
    templateId?: string,
    signal?: AbortSignal,
  ): Promise<PreparedProviderModel>
  createManualModel(
    providerId: string,
    modelId: string,
    metadataJson: string,
    templateId?: string,
  ): Promise<ProviderModelDetail>
  updateModel(
    providerId: string,
    modelId: string,
    changes: ProviderModelChanges,
    revision: number,
  ): Promise<ProviderModelDetail>
  updateModelSelection(
    providerId: string,
    modelId: string,
    policy: ProviderModelSelectionPolicy,
    revision: number,
  ): Promise<ProviderModelDetail>
  restoreModelSync(
    providerId: string,
    modelId: string,
    fields: string[],
    revision: number,
  ): Promise<ProviderModelDetail>
  deleteManualModel(providerId: string, modelId: string): Promise<void>
}
export interface ProviderModelEditingSnapshot {
  providerId: string
  modelId: string
  detail?: ProviderModelDetail
  draft: boolean
  drawerOpen: boolean
  loading: boolean
  preparing: boolean
  busy: boolean
  /** The detail footer saves two independent resources; only successful writes clear their section. */
  specificationDirty: boolean
  rpmDirty: boolean
  dirty: boolean
  discardOpen: boolean
  deleteOpen: boolean
  readError: unknown
  writeError: unknown
  refreshError: unknown
}
export interface ProviderModelEditingDeps {
  api: ProviderModelEditingApi
  navigate(modelId?: string): Promise<void>
  refresh(operation: ProviderModelEditingOperation): Promise<void>
  onSuccess(operation: ProviderModelEditingOperation): void
  onError(error: unknown, phase: 'read' | 'write' | 'refresh' | 'navigation'): void
  settleEditor(): Promise<void>
  onSnapshot?(snapshot: ProviderModelEditingSnapshot): void
}

export class ProviderModelEditingController {
  readonly #deps: ProviderModelEditingDeps
  #state: ProviderModelEditingSnapshot = {
    providerId: '',
    modelId: '',
    draft: false,
    drawerOpen: false,
    loading: false,
    preparing: false,
    busy: false,
    specificationDirty: false,
    rpmDirty: false,
    dirty: false,
    discardOpen: false,
    deleteOpen: false,
    readError: undefined,
    writeError: undefined,
    refreshError: undefined,
  }
  #epoch = 0
  #read = new AbortController()
  #reloadDetail: 'unknown-create' | 'required' | undefined
  #disposed = false
  #discarding = false
  #pending: { action: () => void | Promise<void>; specificationOnly: boolean } | undefined
  #refreshOperation: ProviderModelEditingOperation | undefined
  #templateId: string | undefined

  constructor(deps: ProviderModelEditingDeps) {
    this.#deps = deps
  }
  get snapshot(): ProviderModelEditingSnapshot {
    return this.#state
  }
  #patch(patch: Partial<ProviderModelEditingSnapshot>): void {
    if (this.#disposed) return
    this.#state = { ...this.#state, ...patch }
    this.#state.dirty = this.#state.specificationDirty || this.#state.rpmDirty
    this.#deps.onSnapshot?.(this.#state)
  }
  #current(epoch: number): boolean {
    return !this.#disposed && epoch === this.#epoch
  }
  #clear(providerId = ''): void {
    this.#read.abort()
    this.#read = new AbortController()
    this.#reloadDetail = undefined
    ++this.#epoch
    this.#templateId = undefined
    this.#pending = undefined
    this.#refreshOperation = undefined
    this.#patch({
      providerId,
      modelId: '',
      detail: undefined,
      draft: false,
      drawerOpen: false,
      loading: false,
      preparing: false,
      specificationDirty: false,
      rpmDirty: false,
      discardOpen: false,
      deleteOpen: false,
      readError: undefined,
      writeError: undefined,
      refreshError: undefined,
    })
  }
  async #navigate(modelId?: string): Promise<void> {
    try {
      await this.#deps.navigate(modelId)
    } catch (error) {
      if (!this.#disposed) this.#deps.onError(error, 'navigation')
    }
  }
  async #action(action: () => void | Promise<void>): Promise<void> {
    try {
      await action()
    } catch (error) {
      if (!this.#disposed) this.#deps.onError(error, 'navigation')
    }
  }
  /** Ask once before leaving either dirty section. */
  requestLeave(action: () => void | Promise<void>): void {
    this.#requestDiscard(action, false)
  }
  #requestDiscard(action: () => void | Promise<void>, specificationOnly: boolean): void {
    if (this.#disposed || this.#state.busy || this.#discarding || this.#pending) return
    if (specificationOnly ? this.#state.specificationDirty : this.#state.dirty) {
      this.#pending = { action, specificationOnly }
      this.#patch({ discardOpen: true })
    } else void this.#action(action)
  }
  keepEditing(): void {
    if (this.#state.busy || this.#discarding) return
    this.#pending = undefined
    this.#patch({ discardOpen: false })
  }
  async confirmDiscard(): Promise<void> {
    if (this.#disposed || this.#state.busy || this.#discarding || !this.#pending) return
    const { action, specificationOnly } = this.#pending
    this.#pending = undefined
    this.#discarding = true
    const detail = this.#state.detail
    this.#patch({
      specificationDirty: false,
      rpmDirty: specificationOnly && this.#state.rpmDirty,
      discardOpen: false,
      writeError: undefined,
      detail: detail ? { ...detail, metadata: structuredClone(detail.metadata) } : undefined,
    })
    try {
      await this.#deps.settleEditor()
    } catch (error) {
      this.#deps.onError(error, 'navigation')
      return
    } finally {
      this.#discarding = false
    }
    if (!this.#disposed) await this.#action(action)
  }
  /** Update the specification draft while its editor is unlocked. */
  markDirty(specificationDirty: boolean): void {
    if (!this.#state.busy && !this.#state.preparing && !this.#discarding && this.#state.detail)
      this.#patch({ specificationDirty })
  }
  /** An RPM save can finish while a concurrent specification save is refreshing. */
  markRpmDirty(rpmDirty: boolean): void {
    if (!this.#discarding && this.#state.detail) this.#patch({ rpmDirty })
  }
  async select(providerId: string, modelId: string): Promise<void> {
    if (this.#disposed || this.#state.busy || this.#discarding) return
    if (providerId === this.#state.providerId && modelId === this.#state.modelId) return
    if (this.#state.dirty) {
      this.requestLeave(() => this.select(providerId, modelId))
      return
    }
    this.#clear(providerId)
    if (!modelId) return
    const epoch = this.#epoch
    this.#patch({ modelId, drawerOpen: false, loading: true })
    try {
      const detail = await this.#deps.api.model(providerId, modelId, this.#read.signal)
      if (this.#current(epoch)) this.#patch({ detail })
    } catch (error) {
      if (this.#current(epoch)) {
        this.#patch({ readError: error })
        this.#deps.onError(error, 'read')
      }
    } finally {
      if (this.#current(epoch)) this.#patch({ loading: false })
    }
  }
  async retry(): Promise<void> {
    if (this.#disposed || this.#state.busy || this.#state.loading || this.#state.preparing || !this.#state.modelId)
      return
    if (this.#state.dirty) {
      this.requestLeave(() => this.retry())
      return
    }
    const { providerId, modelId } = this.#state
    this.#clear(providerId)
    await this.select(providerId, modelId)
  }
  close(): void {
    this.requestLeave(async () => {
      this.#clear()
      await this.#navigate()
    })
  }
  setDrawerOpen(open: boolean): void {
    if (!open) this.close()
    else if (!this.#state.busy && !this.#state.preparing) this.#patch({ drawerOpen: true })
  }
  async prepareManual(providerId: string, templateId: string, existingModelIds: readonly string[]): Promise<boolean> {
    if (this.#disposed || this.#state.busy || this.#state.preparing || this.#discarding || !templateId.trim())
      return false
    if (this.#state.dirty) {
      this.requestLeave(async () => {
        await this.prepareManual(providerId, templateId, existingModelIds)
      })
      return false
    }
    this.#clear(providerId)
    const epoch = this.#epoch
    const modelId = modelIdFromCatalogId(templateId)
    this.#patch({ modelId, preparing: true })
    try {
      const prepared = await this.#deps.api.prepareModel(providerId, modelId, templateId, this.#read.signal)
      if (!this.#current(epoch)) return false
      const draft = !existingModelIds.includes(prepared.id)
      const detail: ProviderModelDetail = draft
        ? {
            ...prepared,
            snapshot_state: {
              type: 'edited',
              source: prepared.snapshot_state.type === 'imported' ? prepared.snapshot_state.source : null,
            },
            available: true,
            source_kind: 'manual',
            pinned_fields: [],
            restorable_fields: [],
            route_purposes: [],
            selection_policy: 'auto',
            revision: 0,
            created_at: '',
            updated_at: '',
          }
        : await this.#deps.api.model(providerId, prepared.id, this.#read.signal)
      if (!this.#current(epoch)) return false
      this.#templateId = templateId
      this.#patch({ modelId: detail.id, detail, draft, drawerOpen: draft })
      await this.#navigate(detail.id)
      return this.#current(epoch)
    } catch (error) {
      if (this.#current(epoch)) {
        this.#patch({ modelId: '', readError: error })
        this.#deps.onError(error, 'read')
      }
      return false
    } finally {
      if (this.#current(epoch)) this.#patch({ preparing: false })
    }
  }
  async #refresh(operation: ProviderModelEditingOperation): Promise<void> {
    this.#refreshOperation = operation
    this.#patch({ refreshError: undefined })
    try {
      await this.#deps.refresh(operation)
      if (this.#reloadDetail && !this.#disposed) {
        const { providerId, detail } = this.#state
        if (detail) {
          let saved: ProviderModelDetail
          try {
            saved = await this.#deps.api.model(providerId, detail.id, this.#read.signal)
          } catch (error) {
            if (this.#disposed) return
            if (this.#reloadDetail !== 'unknown-create' || !modelNotFound(error)) throw error
            // 仅单项核实确认未创建时允许用户重新提交，保留当前草稿和模板。
            this.#reloadDetail = undefined
            this.#refreshOperation = undefined
            this.#patch({ writeError: 'creation-not-saved', refreshError: undefined })
            return
          }
          if (this.#disposed) return
          this.#reloadDetail = undefined
          this.#patch({
            detail:
              operation === 'selection'
                ? {
                    ...detail,
                    selection_policy: saved.selection_policy,
                    available: saved.available,
                    revision: saved.revision,
                    route_purposes: saved.route_purposes,
                  }
                : saved,
            draft: false,
            specificationDirty: operation === 'selection' && this.#state.specificationDirty,
          })
        }
      }
      if (!this.#disposed) this.#refreshOperation = undefined
    } catch (error) {
      if (!this.#disposed) {
        this.#patch({ refreshError: error })
        this.#deps.onError(error, 'refresh')
      }
    }
  }
  async #write(
    operation: ProviderModelEditingOperation,
    write: (providerId: string, detail: ProviderModelDetail) => Promise<ProviderModelDetail | void>,
  ): Promise<void> {
    if (
      this.#disposed ||
      this.#state.busy ||
      this.#state.loading ||
      this.#state.preparing ||
      this.#discarding ||
      this.#refreshOperation ||
      !this.#state.detail
    )
      return
    const { providerId, detail, draft } = this.#state
    const epoch = this.#epoch
    this.#pending = undefined
    this.#patch({ busy: true, discardOpen: false, writeError: undefined })
    try {
      let saved: ProviderModelDetail | void
      try {
        saved = await write(providerId, detail)
      } catch (error) {
        const outcome = writeOutcome(error)
        if (outcome !== 'none') {
          if (this.#current(epoch)) {
            if (operation === 'delete') this.#clear(providerId)
            else
              this.#reloadDetail =
                operation === 'save' && draft && outcome === 'unknown' ? 'unknown-create' : 'required'
            this.#deps.onError(error, 'write')
          }
          await this.#refresh(operation)
          if (operation === 'delete' && !this.#disposed) await this.#navigate()
          return
        }
        if (this.#current(epoch)) {
          if (operation !== 'delete') this.#patch({ writeError: error })
          this.#deps.onError(error, 'write')
        }
        return
      }
      if (!this.#current(epoch)) {
        await this.#refresh(operation)
        return
      }
      if (operation === 'delete') this.#clear(providerId)
      else if (saved)
        this.#patch(
          operation === 'selection'
            ? {
                detail: {
                  ...detail,
                  available: saved.available,
                  route_purposes: saved.route_purposes,
                  selection_policy: saved.selection_policy,
                  revision: saved.revision,
                },
              }
            : {
                detail: saved,
                draft: false,
                specificationDirty: false,
                drawerOpen: draft ? false : this.#state.drawerOpen,
              },
        )
      this.#deps.onSuccess(operation)
      await this.#refresh(operation)
      if (operation === 'delete' && !this.#disposed) await this.#navigate()
    } finally {
      this.#patch({ busy: false })
    }
  }
  save(submission: ProviderModelSubmission): Promise<void> {
    const templateId = this.#templateId
    return this.#write('save', (providerId, detail) =>
      submission.kind === 'create'
        ? this.#deps.api.createManualModel(providerId, detail.id, submission.metadataJson, templateId)
        : Object.keys(submission.changes).length === 0
          ? Promise.resolve(detail)
          : this.#deps.api.updateModel(providerId, detail.id, submission.changes, detail.revision),
    )
  }
  changeSelection(policy: ProviderModelSelectionPolicy): Promise<void> {
    if (this.#state.draft || this.#state.detail?.selection_policy === policy) return Promise.resolve()
    return this.#write('selection', (providerId, detail) =>
      this.#deps.api.updateModelSelection(providerId, detail.id, policy, detail.revision),
    )
  }
  restore(fields: string[]): void {
    if (this.#state.draft || fields.length === 0) return
    this.#requestDiscard(
      () =>
        this.#write('restore', (providerId, detail) =>
          this.#deps.api.restoreModelSync(providerId, detail.id, fields, detail.revision),
        ),
      true,
    )
  }
  requestDelete(): void {
    this.requestLeave(() => {
      this.#patch({ deleteOpen: true })
    })
  }
  setDeleteOpen(open: boolean): void {
    if (!this.#state.busy) this.#patch({ deleteOpen: open })
  }
  delete(): Promise<void> {
    if (!this.#state.deleteOpen || this.#state.draft || this.#state.detail?.source_kind !== 'manual')
      return Promise.resolve()
    return this.#write('delete', (providerId, detail) => this.#deps.api.deleteManualModel(providerId, detail.id))
  }
  async refresh(): Promise<void> {
    if (this.#disposed || this.#state.busy || this.#state.preparing || !this.#refreshOperation) return
    const operation = this.#refreshOperation
    this.#patch({ busy: true })
    try {
      await this.#refresh(operation)
    } finally {
      this.#patch({ busy: false })
    }
  }
  dispose(): void {
    this.#clear()
    this.#patch({ busy: false })
    this.#disposed = true
    ++this.#epoch
  }
}
