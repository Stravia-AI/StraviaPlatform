import { isPlatformLlmSetupError, localizeBackendErrorMessage } from '#lib/backend-error.js'
import type { Locale } from '#lib/paraglide/runtime.js'
import type {
  GenerateProviderConfigGroupInput,
  GenerateProviderConfigGroupResult,
  LocalizedText,
  PlatformLlmStatus,
  VendorConfigField,
  VendorConfigGroup,
  VendorConfigGroupGenerator,
} from '#lib/types.js'

export interface ProviderConfigFieldGroup {
  id: string
  label: LocalizedText | null
  fields: VendorConfigField[]
  generator: VendorConfigGroupGenerator | null
}

export interface GroupGenerationError {
  message: string
  needsSettings: boolean
}

export type GroupGeneratorNotice =
  { kind: 'error'; message: string; needsSettings: boolean } | { kind: 'unavailable' } | { kind: 'unset' } | null

export interface ProviderConfigGroupGeneratorSnapshot {
  generatingGroups: ReadonlySet<string>
  errors: Readonly<Record<string, GroupGenerationError>>
}

export interface ProviderConfigGroupGeneratorApi {
  generateProviderConfigGroup(input: GenerateProviderConfigGroupInput): Promise<GenerateProviderConfigGroupResult>
}

export interface ProviderConfigGroupGeneratorDeps {
  api: ProviderConfigGroupGeneratorApi
  getVendorId: () => string
  getLocale: () => Locale
  getValues: () => Record<string, unknown>
  getGroupFields: (groupId: string) => readonly VendorConfigField[] | undefined
  /** 应用合并后的草稿，并通知调用方本次回填了哪些字段。 */
  applyValues: (nextValues: Record<string, unknown>, appliedKeys: readonly string[]) => void
  onSuccess?: (groupId: string, appliedKeys: string[], fallbackApplied: boolean) => void
  onSetupError?: (groupId: string) => void
  onSnapshot?: (snapshot: ProviderConfigGroupGeneratorSnapshot) => void
}

export type GroupGenerationOutcome = 'applied' | 'ignored' | 'aborted' | 'failed'

function isGeneratableField(field: VendorConfigField): boolean {
  return !field.secret && field.kind.type === 'string'
}

export function hasGeneratableGroupFields(groupFields: readonly VendorConfigField[]): boolean {
  return groupFields.some(isGeneratableField)
}

/**
 * 将可见配置字段按分组归类，并仅在传入 vendorId、分组声明了 generator 且分组内存在可生成的非密钥字符串字段时挂载生成器。
 */
export function buildProviderConfigFieldGroups(
  visibleFields: readonly VendorConfigField[],
  configGroups: readonly VendorConfigGroup[],
  vendorId?: string,
): ProviderConfigFieldGroup[] {
  const groupMetaById = new Map(configGroups.map((group) => [group.id, group]))
  const grouped = new Map<string, VendorConfigField[]>()

  for (const field of visibleFields) {
    const id = field.group ?? ''
    const current = grouped.get(id)
    if (current) current.push(field)
    else grouped.set(id, [field])
  }

  const normalizedVendorId = vendorId?.trim() ?? ''
  const result: ProviderConfigFieldGroup[] = []

  for (const [id, fields] of grouped) {
    const meta = id ? groupMetaById.get(id) : undefined
    const generator = normalizedVendorId && meta?.generator && hasGeneratableGroupFields(fields) ? meta.generator : null
    result.push({ id, label: meta?.label ?? null, fields, generator })
  }

  return result
}

/** 仅提取该分组当前可见的非密钥字符串值，供后端生成与当前配置不同的新组合。 */
export function collectGroupCurrentValues(
  groupFields: readonly VendorConfigField[],
  values: Readonly<Record<string, unknown>>,
): Record<string, string> {
  const current: Record<string, string> = {}
  for (const field of groupFields) {
    if (!isGeneratableField(field)) continue
    const raw = Object.prototype.hasOwnProperty.call(values, field.key) ? values[field.key] : field.default_json
    if (typeof raw === 'string' && raw.length > 0) current[field.key] = raw
  }
  return current
}

/** 仅把属于该分组的非密钥字符串字段回填进草稿，保留其他字段与密钥原值。 */
export function mergeGeneratedGroupValues(
  groupFields: readonly VendorConfigField[],
  currentValues: Readonly<Record<string, unknown>>,
  generatedValues: Readonly<Record<string, unknown>>,
): { values: Record<string, unknown>; appliedKeys: string[] } {
  const allowedKeys = new Set(groupFields.filter(isGeneratableField).map((field) => field.key))
  const nextValues: Record<string, unknown> = { ...currentValues }
  const appliedKeys: string[] = []

  for (const [key, value] of Object.entries(generatedValues)) {
    if (!allowedKeys.has(key) || typeof value !== 'string' || value.trim() === '[redacted]') continue
    nextValues[key] = value
    appliedKeys.push(key)
  }

  return { values: nextValues, appliedKeys }
}

export function isPlatformLlmBlocked(status: PlatformLlmStatus | undefined): boolean {
  return status === 'unset' || status === 'unavailable'
}

export function resolveGroupGeneratorNotice(
  platformLlmStatus: PlatformLlmStatus | undefined,
  error: GroupGenerationError | undefined,
): GroupGeneratorNotice {
  if (error) return { kind: 'error', message: error.message, needsSettings: error.needsSettings }
  if (platformLlmStatus === 'unavailable') return { kind: 'unavailable' }
  if (platformLlmStatus === 'unset') return { kind: 'unset' }
  return null
}

/**
 * 配置分组生成请求的状态机：按分组防重复提交、在切换供应商/隐藏分组/卸载时丢弃过期响应，
 * 并统一处理回填、错误本地化与平台任务模型缓存失效通知。
 */
export class ProviderConfigGroupGeneratorController {
  readonly #deps: ProviderConfigGroupGeneratorDeps
  readonly #generatingGroups = new Set<string>()
  readonly #errors = new Map<string, GroupGenerationError>()
  readonly #groupEpochs = new Map<string, number>()
  #epoch = 0
  #disposed = false
  #snapshot: ProviderConfigGroupGeneratorSnapshot = { generatingGroups: new Set(), errors: {} }

  constructor(deps: ProviderConfigGroupGeneratorDeps) {
    this.#deps = deps
  }

  get snapshot(): ProviderConfigGroupGeneratorSnapshot {
    return this.#snapshot
  }

  async generate(groupId: string): Promise<GroupGenerationOutcome> {
    if (this.#disposed) return 'ignored'
    const vendorId = this.#deps.getVendorId().trim()
    const groupFields = this.#deps.getGroupFields(groupId)
    if (!vendorId || !groupFields || !hasGeneratableGroupFields(groupFields) || this.#generatingGroups.has(groupId)) {
      return 'ignored'
    }

    const epoch = this.#epoch
    const groupEpoch = this.#groupEpochs.get(groupId) ?? 0
    const locale = this.#deps.getLocale()
    const currentValues = collectGroupCurrentValues(groupFields, this.#deps.getValues())

    this.#generatingGroups.add(groupId)
    this.#errors.delete(groupId)
    this.#emit()

    try {
      const result = await this.#deps.api.generateProviderConfigGroup({
        vendor_id: vendorId,
        group_id: groupId,
        current_values: currentValues,
        locale,
      })

      const latestFields = this.#deps.getGroupFields(groupId)
      if (!this.#isCurrent(epoch, groupId, groupEpoch) || !latestFields) {
        if (this.#generatingGroups.delete(groupId)) this.#emit()
        return 'aborted'
      }

      const merged = mergeGeneratedGroupValues(latestFields, this.#deps.getValues(), result.values ?? {})
      if (merged.appliedKeys.length === 0) {
        throw Object.assign(new Error('No valid configuration values returned'), {
          code: 'platform_llm_execution_failed',
        })
      }

      this.#generatingGroups.delete(groupId)
      this.#errors.delete(groupId)
      this.#deps.applyValues(merged.values, merged.appliedKeys)
      this.#emit()
      this.#deps.onSuccess?.(groupId, merged.appliedKeys, Boolean(result.fallback_applied))
      return 'applied'
    } catch (error) {
      const latestFields = this.#deps.getGroupFields(groupId)
      if (!this.#isCurrent(epoch, groupId, groupEpoch) || !latestFields) {
        if (this.#generatingGroups.delete(groupId)) this.#emit()
        return 'aborted'
      }

      const needsSettings = isPlatformLlmSetupError(error)
      const message = localizeBackendErrorMessage(error, locale)
      this.#generatingGroups.delete(groupId)
      this.#errors.set(groupId, { message, needsSettings })
      this.#emit()
      if (needsSettings) this.#deps.onSetupError?.(groupId)
      return 'failed'
    }
  }

  clearError(groupId: string): void {
    if (this.#errors.delete(groupId)) this.#emit()
  }

  /** 分组因父开关或协议变化被隐藏时，丢弃其进行中的请求并清理错误。 */
  syncVisibleGroups(visibleGroupIds: ReadonlySet<string>): void {
    let changed = false
    for (const groupId of [...this.#generatingGroups]) {
      if (visibleGroupIds.has(groupId)) continue
      this.#generatingGroups.delete(groupId)
      this.#groupEpochs.set(groupId, (this.#groupEpochs.get(groupId) ?? 0) + 1)
      changed = true
    }
    for (const groupId of [...this.#errors.keys()]) {
      if (visibleGroupIds.has(groupId)) continue
      this.#errors.delete(groupId)
      changed = true
    }
    if (changed) this.#emit()
  }

  reset(): void {
    const hadState = this.#generatingGroups.size > 0 || this.#errors.size > 0
    this.#epoch += 1
    this.#generatingGroups.clear()
    this.#errors.clear()
    this.#groupEpochs.clear()
    if (hadState) this.#emit()
  }

  dispose(): void {
    this.#disposed = true
    this.#epoch += 1
    this.#generatingGroups.clear()
    this.#errors.clear()
    this.#groupEpochs.clear()
  }

  #isCurrent(epoch: number, groupId: string, groupEpoch: number): boolean {
    return !this.#disposed && this.#epoch === epoch && (this.#groupEpochs.get(groupId) ?? 0) === groupEpoch
  }

  #emit(): void {
    if (this.#disposed) return
    this.#snapshot = { generatingGroups: new Set(this.#generatingGroups), errors: Object.fromEntries(this.#errors) }
    this.#deps.onSnapshot?.(this.#snapshot)
  }
}
