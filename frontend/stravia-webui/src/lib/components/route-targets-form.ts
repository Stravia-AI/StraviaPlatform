import { effortCandidates, thinkingControlWritable, type ThinkingControlContext } from '#lib/thinking-control.js'
import { isTextPurpose, TEXT_ENGINE, textModelMetadata } from '#lib/worker-text.js'
import type {
  CreateTarget,
  Provider,
  ProviderModelSummary,
  Route,
  RoutePurpose,
  TargetBackendKind,
  TargetConfigMode,
  ThinkingLevel,
  ThinkingLevelMapping,
  WorkerModelInventoryItem,
} from '#lib/types.js'

export interface RouteTargetForm {
  key: string
  id?: string
  backendKind: TargetBackendKind
  providerId: string
  workerId: string
  engineId: string
  model: string
  /** Provider Model / Worker Model 快照保存的展示名（库存未就绪前的回退名）。 */
  modelName?: string | null
  enabled: boolean
  priority: number
  firstTokenTimeoutSeconds: number
  targetRetryBudget: number
  targetCooldownSeconds: number
  /** Optional bounded wait queue timeout (ms) for Worker targets only; never serialized on Provider targets. */
  maxQueueWaitMs: number | null
  /** 同层同模型组内的配置归属：`shared` 跟随模型组共享配置，`custom` 单账号独立覆盖。 */
  configMode: TargetConfigMode
  inventory: ProviderModelSummary[]
  workerInventory: WorkerModelInventoryItem[]
  custom: boolean
  persisted: boolean
  loading: boolean
  loadError: string
  loadErrorCause?: unknown
  validationError: string
  thinkingLevelMap: ThinkingLevelMapping[]
}

export type RouteTargetsValidationError =
  | 'invalid-priority'
  | 'invalid-first-token-timeout'
  | 'invalid-retry-budget'
  | 'invalid-cooldown'
  | 'invalid-max-queue-wait'
  | 'incomplete-target'
  | 'no-enabled-target'

export interface RouteTargetLane<T extends PriorityLaneMember = RouteTargetForm> {
  priority: number
  targets: T[]
}

/** 编辑器表单与已保存 Target 共用的分层依据：仅已启用目标参与，同一 priority 为一层。 */
export interface PriorityLaneMember {
  enabled: boolean
  priority: number
}

export type RouteTargetInsertion =
  { position: 'top' } | { position: 'bottom' } | { position: 'between'; upperPriority: number; lowerPriority: number }

export type RouteTargetGroupScope = { enabled: true; priority: number } | { enabled: false }

export interface TargetGroupConfig {
  firstTokenTimeoutSeconds: number
  targetRetryBudget: number
  targetCooldownSeconds: number
  thinkingLevelMap: ThinkingLevelMapping[]
}

export type ProviderTypeDescriptor = Pick<Provider, 'id' | 'vendor' | 'preset_key' | 'protocol'>

export interface RouteTargetModelGroup {
  /** 稳定的复合分组键（包含供应商类型与模型 ID），用于列表渲染 key 与组识别。 */
  key: string
  providerType: string
  model: string
  scope: RouteTargetGroupScope
  targets: RouteTargetForm[]
  sharedTargets: RouteTargetForm[]
  customTargets: RouteTargetForm[]
  /** 优先取首个 `shared` 成员配置作为共享基线；若全组均为 `custom`，取首个成员用于预览与初始编辑。 */
  sharedConfig: TargetGroupConfig
}

export interface BatchAddCandidateEntry {
  provider: Provider
  alreadyInGroup: boolean
  alreadyInOtherScope: boolean
  hasSyncedModel: boolean
  selectable: boolean
}

export interface GroupThinkingCompatibilityIssue {
  level: ThinkingLevel
  effort: string
  incompatibleMembers: string[]
}

export interface GroupEffortSupportSummary {
  /** 当组内成员均未声明推理档位时为 `null`（允许自由输入）；否则为所有成员共同支持的交集。 */
  common: string[] | null
  /** 相比同组其他成员缺少某些档位的成员差异列表。 */
  differences: { label: string; missing: string[] }[]
}

export type SplitMergeStepAction = 'split-up' | 'merge-up' | 'split-down' | 'merge-down'

/**
 * 计算路由目标分组与批量加账号使用的供应商类型键（与后端 `target_group_provider_type` 保持一致）：
 * - 优先使用 `vendor`（供应商 profile 类型 ID）；
 * - `custom` 通用配置按线协议进一步区分，避免不同协议的自定义连接错误聚合；
 * - 历史或缺失 `vendor` 时依次回退 `preset_key`、`protocol`、连接 ID。
 */
export function targetGroupProviderType(provider: ProviderTypeDescriptor | undefined): string {
  if (!provider) return ''
  const vendor = provider.vendor?.trim()
  if (vendor) {
    if (vendor === 'custom') {
      const protocol = provider.protocol?.trim()
      return protocol ? `custom:${protocol}` : 'custom'
    }
    return vendor
  }
  const preset = provider.preset_key?.trim()
  if (preset) return preset
  const protocol = provider.protocol?.trim()
  return protocol || `provider:${provider.id.trim()}`
}

function buildProviderTypeMap(providers?: readonly ProviderTypeDescriptor[]): Map<string, string> | undefined {
  if (!providers) return undefined
  const map = new Map<string, string>()
  for (const provider of providers) {
    map.set(provider.id, targetGroupProviderType(provider))
  }
  return map
}

function resolveTargetBackendType(
  target: Pick<RouteTargetForm, 'backendKind' | 'providerId' | 'workerId' | 'engineId'>,
  providerTypeById?: ReadonlyMap<string, string>,
): string {
  if (target.backendKind === 'worker') {
    const workerId = target.workerId.trim()
    if (!workerId) return ''
    return `worker:${workerId}:${target.engineId.trim()}`
  }
  if (!providerTypeById) return ''
  const trimmed = target.providerId.trim()
  if (!trimmed) return ''
  return providerTypeById.get(trimmed) ?? `unknown:${trimmed}`
}

export function targetProviderType(
  target: Pick<RouteTargetForm, 'backendKind' | 'providerId' | 'workerId' | 'engineId'>,
  providers?: readonly ProviderTypeDescriptor[],
): string {
  return resolveTargetBackendType(target, buildProviderTypeMap(providers))
}

export function targetGroupKey(providerType: string, model: string): string {
  return `${providerType}\u0000${model.trim()}`
}

/** 筛选包含支持当前路由用途的可用模型的供应商；不按启用状态过滤，允许为已停用供应商预配目标。 */
export function providersForRoutePurpose(providers: readonly Provider[], purpose: RoutePurpose | null): Provider[] {
  if (!purpose || isTextPurpose(purpose)) return []
  return providers.filter((provider) => provider.model_inventory?.route_purposes.includes(purpose) ?? false)
}

/** 返回与指定供应商类型一致的供应商列表（用于批量加账号的库存拉取与候选范围）。 */
export function sameTypeProvidersForBatchAdd(providers: readonly Provider[], providerType: string): Provider[] {
  const expectedType = providerType.trim()
  if (!expectedType) return []
  return providers.filter((provider) => targetGroupProviderType(provider) === expectedType)
}

/** 判断是否存在同供应商类型且尚未绑定该模型到本路由的其他可用供应商。 */
export function hasOtherSameTypeProvidersForModel(
  availableProviders: readonly Provider[],
  providerType: string,
  existingInRouteIds: ReadonlySet<string>,
): boolean {
  const expectedType = providerType.trim()
  if (!expectedType) return false
  return availableProviders.some(
    (provider) => targetGroupProviderType(provider) === expectedType && !existingInRouteIds.has(provider.id),
  )
}

/** 返回受影响账号共同可用且支持当前用途的替换模型，排除同路由任一层已绑定的账号与模型组合。 */
export function groupModelAlternatives(
  targets: readonly RouteTargetForm[],
  members: readonly RouteTargetForm[],
  purpose: RoutePurpose | null,
): ProviderModelSummary[] {
  if (!purpose || !members.length || members.some((member) => member.backendKind !== 'provider')) return []
  const providerIds = new Set(members.map((member) => member.providerId))
  const occupied = new Set<string>()
  for (const target of targets) {
    if (target.backendKind === 'provider' && providerIds.has(target.providerId)) occupied.add(target.model.trim())
  }
  const eligible = (item: ProviderModelSummary) => item.available && item.route_purposes?.includes(purpose)
  let common = members[0].inventory.filter((item) => eligible(item) && !occupied.has(item.id))
  for (let i = 1; i < members.length && common.length; i++) {
    const supported = new Set<string>()
    for (const item of members[i].inventory) {
      if (eligible(item)) supported.add(item.id)
    }
    common = common.filter((item) => supported.has(item.id))
  }
  return common
}

/**
 * 筛选批量添加账号候选列表：
 * - 仅保留同一供应商类型；
 * - 仅保留已在当前组内、已在同路由其他层/停用区，或上游可用模型中包含该精确 model ID（且匹配路由用途）的账号；
 * - 不展示其他供应商类型或上游模型列表中不含该模型 ID 的供应商。
 */
export function filterBatchAddCandidates(params: {
  providers: readonly Provider[]
  providerType: string
  model: string
  purpose: RoutePurpose | null
  existingInGroupIds: ReadonlySet<string>
  existingInRouteIds: ReadonlySet<string>
  inventories: ReadonlyMap<string, ProviderModelSummary[] | null | undefined>
  search?: string
}): BatchAddCandidateEntry[] {
  const query = (params.search ?? '').trim().toLowerCase()
  const normalizedModel = params.model.trim()
  if (!normalizedModel) return []

  const candidates = sameTypeProvidersForBatchAdd(params.providers, params.providerType)
  const rows: BatchAddCandidateEntry[] = []

  for (const provider of candidates) {
    if (query && !provider.name.toLowerCase().includes(query) && !provider.id.toLowerCase().includes(query)) {
      continue
    }
    const alreadyInGroup = params.existingInGroupIds.has(provider.id)
    const alreadyInOtherScope = !alreadyInGroup && params.existingInRouteIds.has(provider.id)
    const inventory = params.inventories.get(provider.id)
    const matched = Array.isArray(inventory)
      ? inventory.find((item) => item.id === normalizedModel && item.available)
      : undefined
    const hasSyncedModel = Boolean(matched && (!params.purpose || matched.route_purposes?.includes(params.purpose)))

    if (!alreadyInGroup && !alreadyInOtherScope && !hasSyncedModel) continue

    const selectable = !alreadyInGroup && !alreadyInOtherScope && hasSyncedModel
    rows.push({ provider, alreadyInGroup, alreadyInOtherScope, hasSyncedModel, selectable })
  }

  return rows.toSorted((left, right) => {
    const rank = (entry: BatchAddCandidateEntry) => {
      if (entry.selectable) return 0
      if (entry.alreadyInGroup) return 1
      return 2
    }
    const rankDiff = rank(left) - rank(right)
    if (rankDiff !== 0) return rankDiff
    return left.provider.name.localeCompare(right.provider.name)
  })
}

export const THINKING_LEVELS: ThinkingLevel[] = ['off', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max']

export function routeSupportedThinkingLevels(targets: RouteTargetForm[]): ThinkingLevel[] {
  const enabled = targets.filter((target) => target.enabled)
  if (enabled.length === 0) return []
  return THINKING_LEVELS.filter((level) =>
    enabled.some((target) =>
      target.thinkingLevelMap.some((row) => row.level === level && row.control.type !== 'hidden'),
    ),
  )
}

export interface RouteTargetInsertionPlan {
  priority: number
  shift?: { direction: 'up' | 'down'; boundary: number }
}

const i32Minimum = -2_147_483_648
const i32Maximum = 2_147_483_647

/** Refresh a single model's generated rows. Keep manual choices even for levels absent in sparse details. */
export function mergeThinkingDefaults(
  current: readonly ThinkingLevelMapping[],
  defaults: readonly ThinkingLevelMapping[],
): ThinkingLevelMapping[] {
  if (!current.some((row) => row.source === 'overridden')) return cloneThinkingMap(defaults)
  const result: ThinkingLevelMapping[] = []
  for (const level of THINKING_LEVELS) {
    const override = current.find((row) => row.level === level && row.source === 'overridden')
    const row = override ?? defaults.find((row) => row.level === level)
    if (row) result.push({ ...row, control: { ...row.control } })
  }
  return result
}

/** A row reset writes only that level; regeneration replaces the entire map. Never share controls between drafts. */
export function applyThinkingReset(
  current: readonly ThinkingLevelMapping[],
  saved: readonly ThinkingLevelMapping[],
  level?: ThinkingLevel,
): ThinkingLevelMapping[] {
  if (!level) return cloneThinkingMap(saved)
  const rows: ThinkingLevelMapping[] = []
  for (const key of THINKING_LEVELS) {
    const row = (key === level ? saved : current).find((item) => item.level === key)
    if (row) rows.push({ ...row, control: { ...row.control } })
  }
  return rows
}

function cloneThinkingMap(rows: readonly ThinkingLevelMapping[]): ThinkingLevelMapping[] {
  return rows.map((row) => ({ ...row, control: { ...row.control } }))
}

export function extractTargetGroupConfig(target: RouteTargetForm): TargetGroupConfig {
  return {
    firstTokenTimeoutSeconds: target.firstTokenTimeoutSeconds,
    targetRetryBudget: target.targetRetryBudget,
    targetCooldownSeconds: target.targetCooldownSeconds,
    thinkingLevelMap: cloneThinkingMap(target.thinkingLevelMap),
  }
}

export function applyTargetGroupConfig(target: RouteTargetForm, config: TargetGroupConfig): void {
  target.firstTokenTimeoutSeconds = config.firstTokenTimeoutSeconds
  target.targetRetryBudget = config.targetRetryBudget
  target.targetCooldownSeconds = config.targetCooldownSeconds
  if (config.thinkingLevelMap.length > 0) {
    target.thinkingLevelMap = cloneThinkingMap(config.thinkingLevelMap)
  }
}

function matchesGroupScope(target: RouteTargetForm, scope: RouteTargetGroupScope): boolean {
  if (!scope.enabled) return !target.enabled
  return target.enabled && target.priority === scope.priority
}

function findSharedPeerInScope(
  targets: readonly RouteTargetForm[],
  scope: RouteTargetGroupScope,
  model: string,
  excludeKeys?: ReadonlySet<string>,
  providerType?: string,
  providerTypeById?: ReadonlyMap<string, string>,
): RouteTargetForm | undefined {
  const normalized = model.trim()
  if (!normalized) return undefined
  return targets.find(
    (candidate) =>
      !excludeKeys?.has(candidate.key) &&
      matchesGroupScope(candidate, scope) &&
      candidate.model.trim() === normalized &&
      candidate.configMode === 'shared' &&
      (!providerTypeById || resolveTargetBackendType(candidate, providerTypeById) === providerType),
  )
}

function nextTargetKey(targets: RouteTargetForm[]): string {
  const next =
    targets.reduce((maximum, target) => {
      const match = /^target-(\d+)$/.exec(target.key)
      return Math.max(maximum, match ? Number(match[1]) : 0)
    }, 0) + 1
  return `target-${next}`
}

function targetKeyOrder(target: RouteTargetForm): number {
  return Number(/^target-(\d+)$/.exec(target.key)?.[1] ?? Number.MAX_SAFE_INTEGER)
}

export function createRouteTarget(targets: RouteTargetForm[], values: Partial<RouteTargetForm> = {}): RouteTargetForm {
  return {
    key: nextTargetKey(targets),
    backendKind: 'provider',
    providerId: '',
    workerId: '',
    engineId: '',
    model: '',
    modelName: null,
    enabled: false,
    priority: 0,
    firstTokenTimeoutSeconds: 120,
    targetRetryBudget: 5,
    targetCooldownSeconds: 120,
    maxQueueWaitMs: null,
    configMode: 'shared',
    inventory: [],
    workerInventory: [],
    custom: false,
    persisted: false,
    loading: false,
    loadError: '',
    validationError: '',
    thinkingLevelMap: [],
    ...values,
  }
}

export function createRouteTargetForms(
  route: Route | undefined,
  initialProviderId: string,
  initialModelId: string,
): RouteTargetForm[] {
  const targets: RouteTargetForm[] = []
  if (route?.targets.length) {
    for (const target of route.targets) {
      if (target.backend_kind === 'worker') {
        targets.push(
          createRouteTarget(targets, {
            id: target.id,
            backendKind: 'worker',
            workerId: target.worker_id,
            engineId: target.engine_id,
            model: target.model,
            modelName: target.model_name ?? null,
            enabled: target.enabled ?? true,
            priority: target.priority,
            firstTokenTimeoutSeconds: millisecondsToSeconds(target.first_token_timeout_ms),
            targetRetryBudget: target.target_retry_budget,
            targetCooldownSeconds: millisecondsToSeconds(target.target_cooldown_ms),
            maxQueueWaitMs: target.max_queue_wait_ms ?? null,
            configMode: target.config_mode ?? 'shared',
            persisted: true,
            thinkingLevelMap: [],
          }),
        )
      } else {
        targets.push(
          createRouteTarget(targets, {
            id: target.id,
            backendKind: 'provider',
            providerId: target.provider_id,
            model: target.model,
            modelName: target.model_name ?? null,
            enabled: target.enabled ?? true,
            priority: target.priority,
            firstTokenTimeoutSeconds: millisecondsToSeconds(target.first_token_timeout_ms),
            targetRetryBudget: target.target_retry_budget,
            targetCooldownSeconds: millisecondsToSeconds(target.target_cooldown_ms),
            maxQueueWaitMs: null,
            configMode: target.config_mode ?? 'shared',
            persisted: true,
            thinkingLevelMap: cloneThinkingMap(target.thinking_level_map ?? []),
          }),
        )
      }
    }
    return targets
  }
  if (!initialProviderId || !initialModelId.trim()) return targets
  return [
    createRouteTarget(targets, {
      backendKind: 'provider',
      providerId: initialProviderId,
      model: initialModelId,
      enabled: true,
    }),
  ]
}

export function addRouteTarget(targets: RouteTargetForm[]): RouteTargetForm {
  const target = createRouteTarget(targets)
  targets.push(target)
  return target
}

export function removeRouteTarget(targets: RouteTargetForm[], index: number): boolean {
  const target = targets[index]
  if (!target) return false
  if (target.enabled && targets.filter((candidate) => candidate.enabled).length === 1) return false
  targets.splice(index, 1)
  return true
}

function validInteger(value: number, minimum = 0, maximum?: number): boolean {
  const number = Number(value)
  return Number.isInteger(number) && number >= minimum && (maximum === undefined || number <= maximum)
}

function validSeconds(value: number): boolean {
  const number = Number(value)
  const milliseconds = Math.round(number * 1000)
  return (
    Number.isFinite(number) &&
    number >= 0 &&
    Number.isSafeInteger(milliseconds) &&
    Math.abs(number * 1000 - milliseconds) < 1e-6
  )
}

/** 表单就地提示越界约束时与保存校验使用同一规则。 */
export const isValidTargetSeconds = validSeconds
export const isValidTargetRetryBudget = (value: number): boolean => validInteger(value)
export function isValidMaxQueueWaitMs(value: number | null | undefined): boolean {
  if (value === null || value === undefined) return true
  const number = Number(value)
  return Number.isInteger(number) && number >= 0 && Number.isSafeInteger(number)
}

export function isTargetConfigured(
  target: Pick<RouteTargetForm, 'backendKind' | 'providerId' | 'workerId' | 'engineId' | 'model'>,
): boolean {
  if (target.backendKind === 'worker') {
    return Boolean(target.workerId.trim() && target.engineId.trim() && target.model.trim())
  }
  return Boolean(target.providerId.trim() && target.model.trim())
}

function completeTarget(target: RouteTargetForm): boolean {
  return isTargetConfigured(target)
}

export function millisecondsToSeconds(milliseconds: number): number {
  return milliseconds / 1000
}

export function secondsToMilliseconds(seconds: number): number | undefined {
  if (!validSeconds(seconds)) return undefined
  return Math.round(Number(seconds) * 1000)
}

export function priorityLanes<T extends PriorityLaneMember>(targets: readonly T[]): RouteTargetLane<T>[] {
  const lanes = new Map<number, T[]>()
  for (const target of targets) {
    if (!target.enabled) continue
    const lane = lanes.get(target.priority)
    if (lane) lane.push(target)
    else lanes.set(target.priority, [target])
  }
  return [...lanes.entries()]
    .sort(([left], [right]) => right - left)
    .map(([priority, laneTargets]) => ({ priority, targets: laneTargets }))
}

/** 统计目标列表中去重后的后端数（Provider 按 providerId，Worker 按 workerId）。 */
export function countDistinctTargetAccounts(
  targets: readonly Pick<RouteTargetForm, 'backendKind' | 'providerId' | 'workerId'>[],
): number {
  const accounts = new Set<string>()
  for (const target of targets) {
    if (target.backendKind === 'worker') {
      const workerId = target.workerId.trim()
      if (workerId) accounts.add(`worker:${workerId}`)
    } else {
      const providerId = target.providerId.trim()
      if (providerId) accounts.add(`provider:${providerId}`)
    }
  }
  return accounts.size
}

/** 同一优先级层（或停用区）内按「后端类型 + 精确模型 ID」聚合为模型组，保留首次出现顺序。 */
export function groupLaneTargetsByModel(
  targets: readonly RouteTargetForm[],
  scope: RouteTargetGroupScope,
  providers?: readonly ProviderTypeDescriptor[],
): RouteTargetModelGroup[] {
  const providerTypeById = buildProviderTypeMap(providers)
  const groups = new Map<string, { providerType: string; model: string; members: RouteTargetForm[] }>()
  for (const target of targets) {
    const modelKey = target.model.trim()
    const providerType = resolveTargetBackendType(target, providerTypeById)
    const unconfigured =
      target.backendKind === 'worker'
        ? !isTargetConfigured(target)
        : !modelKey || (Boolean(providerTypeById) && !target.providerId.trim())
    const groupKey = unconfigured ? `unconfigured:${target.key}` : targetGroupKey(providerType, modelKey)
    const entry = groups.get(groupKey)
    if (entry) entry.members.push(target)
    else groups.set(groupKey, { providerType, model: modelKey, members: [target] })
  }
  return [...groups.entries()].map(([key, { providerType, model, members }]) => {
    const sharedTargets = members.filter((member) => member.configMode === 'shared')
    const customTargets = members.filter((member) => member.configMode === 'custom')
    const anchor = sharedTargets[0] ?? members[0]
    return {
      key,
      providerType,
      model,
      scope,
      targets: members,
      sharedTargets,
      customTargets,
      sharedConfig: extractTargetGroupConfig(anchor),
    }
  })
}

export function moveRouteTargetToLane(targets: RouteTargetForm[], key: string, priority: number): boolean {
  const target = targets.find((candidate) => candidate.key === key)
  if (!target || !completeTarget(target) || !validInteger(priority, i32Minimum, i32Maximum)) return false
  target.enabled = true
  target.priority = priority
  return true
}

/** 单目标移入指定层；若处于 `shared` 且目标层已存在同供应商类型同模型共享组，则自动继承目标组配置。 */
export function moveTargetToLaneWithInheritance(
  targets: RouteTargetForm[],
  key: string,
  priority: number,
  providers?: readonly ProviderTypeDescriptor[],
): { ok: boolean; inheritedFromGroup: boolean } {
  const target = targets.find((candidate) => candidate.key === key)
  if (!target || !completeTarget(target) || !validInteger(priority, i32Minimum, i32Maximum)) {
    return { ok: false, inheritedFromGroup: false }
  }
  const alreadyThere = target.enabled && target.priority === priority
  const providerTypeById = buildProviderTypeMap(providers)
  const providerType = resolveTargetBackendType(target, providerTypeById)
  const peer =
    !alreadyThere && target.configMode === 'shared'
      ? findSharedPeerInScope(
          targets,
          { enabled: true, priority },
          target.model,
          new Set([key]),
          providerType,
          providerTypeById,
        )
      : undefined
  target.enabled = true
  target.priority = priority
  if (peer) {
    applyTargetGroupConfig(target, extractTargetGroupConfig(peer))
    return { ok: true, inheritedFromGroup: true }
  }
  return { ok: true, inheritedFromGroup: false }
}

function planKeysInsertion(
  targets: RouteTargetForm[],
  movingKeys: ReadonlySet<string>,
  insertion: RouteTargetInsertion,
): RouteTargetInsertionPlan | undefined {
  const moving = targets.filter((candidate) => movingKeys.has(candidate.key))
  if (moving.length === 0 || moving.some((candidate) => !completeTarget(candidate))) return undefined
  const enabledPriorities = targets
    .filter((candidate) => candidate.enabled && !movingKeys.has(candidate.key))
    .map((candidate) => candidate.priority)
  if (enabledPriorities.length === 0) {
    return { priority: moving[0].priority }
  }

  if (insertion.position === 'top') {
    const maximum = Math.max(...enabledPriorities)
    return maximum === i32Maximum ? undefined : { priority: maximum + 1 }
  }
  if (insertion.position === 'bottom') {
    const minimum = Math.min(...enabledPriorities)
    return minimum === i32Minimum ? undefined : { priority: minimum - 1 }
  }

  const { upperPriority, lowerPriority } = insertion
  if (
    !validInteger(upperPriority, i32Minimum, i32Maximum) ||
    !validInteger(lowerPriority, i32Minimum, i32Maximum) ||
    upperPriority <= lowerPriority
  ) {
    return undefined
  }
  if (upperPriority - lowerPriority > 1) {
    return { priority: lowerPriority + Math.floor((upperPriority - lowerPriority) / 2) }
  }

  const minimum = Math.min(...enabledPriorities)
  if (minimum > i32Minimum) {
    return { priority: lowerPriority, shift: { direction: 'down', boundary: lowerPriority } }
  }
  const maximum = Math.max(...enabledPriorities)
  if (maximum < i32Maximum) {
    return { priority: upperPriority, shift: { direction: 'up', boundary: upperPriority } }
  }
  return undefined
}

export function planRouteTargetInsertion(
  targets: RouteTargetForm[],
  key: string,
  insertion: RouteTargetInsertion,
): RouteTargetInsertionPlan | undefined {
  return planKeysInsertion(targets, new Set([key]), insertion)
}

export function moveRouteTargetToInsertion(
  targets: RouteTargetForm[],
  key: string,
  insertion: RouteTargetInsertion,
): boolean {
  return moveModelGroupToInsertion(targets, [key], insertion)
}

/** 整组（或多选目标）插入新优先级层；完整保留组内 `shared` 与 `custom` 配置。 */
export function moveModelGroupToInsertion(
  targets: RouteTargetForm[],
  keys: readonly string[],
  insertion: RouteTargetInsertion,
): boolean {
  const movingSet = new Set(keys)
  const plan = planKeysInsertion(targets, movingSet, insertion)
  if (!plan) return false
  if (plan.shift) {
    for (const candidate of targets) {
      if (!candidate.enabled || movingSet.has(candidate.key)) continue
      if (plan.shift.direction === 'down' && candidate.priority <= plan.shift.boundary) candidate.priority -= 1
      if (plan.shift.direction === 'up' && candidate.priority >= plan.shift.boundary) candidate.priority += 1
    }
  }
  for (const candidate of targets) {
    if (!movingSet.has(candidate.key)) continue
    candidate.enabled = true
    candidate.priority = plan.priority
  }
  return true
}

/** 整组移入既有层；若目标层已存在同供应商类型同模型共享组，则迁入的 `shared` 成员同步目标组共享配置，`custom` 保留独立。 */
export function moveModelGroupToLane(
  targets: RouteTargetForm[],
  keys: readonly string[],
  targetPriority: number,
  providers?: readonly ProviderTypeDescriptor[],
): { ok: boolean; syncedShared: number } {
  const movingSet = new Set(keys)
  const moving = targets.filter((candidate) => movingSet.has(candidate.key))
  if (
    moving.length === 0 ||
    moving.some((candidate) => !completeTarget(candidate)) ||
    !validInteger(targetPriority, i32Minimum, i32Maximum)
  ) {
    return { ok: false, syncedShared: 0 }
  }
  const providerTypeById = buildProviderTypeMap(providers)
  const destScope: RouteTargetGroupScope = { enabled: true, priority: targetPriority }
  let syncedShared = 0
  for (const candidate of moving) {
    const alreadyThere = candidate.enabled && candidate.priority === targetPriority
    const providerType = resolveTargetBackendType(candidate, providerTypeById)
    const peer =
      !alreadyThere && candidate.configMode === 'shared'
        ? findSharedPeerInScope(targets, destScope, candidate.model, movingSet, providerType, providerTypeById)
        : undefined
    candidate.enabled = true
    candidate.priority = targetPriority
    if (peer) {
      applyTargetGroupConfig(candidate, extractTargetGroupConfig(peer))
      syncedShared += 1
    }
  }
  return { ok: true, syncedShared }
}

/** 整层互换两个相邻优先级层的 priority 值。 */
export function swapAdjacentLanes(targets: RouteTargetForm[], upperPriority: number, lowerPriority: number): boolean {
  if (upperPriority === lowerPriority) return false
  const upperTargets = targets.filter((candidate) => candidate.enabled && candidate.priority === upperPriority)
  const lowerTargets = targets.filter((candidate) => candidate.enabled && candidate.priority === lowerPriority)
  if (upperTargets.length === 0 || lowerTargets.length === 0) return false
  for (const candidate of upperTargets) candidate.priority = lowerPriority
  for (const candidate of lowerTargets) candidate.priority = upperPriority
  return true
}

/** 将下层全部已启用目标并入上层；若两侧存在同供应商类型同模型共享组，下层 `shared` 成员自动采用上层组配置。 */
export function mergeLaneIntoUpper(
  targets: RouteTargetForm[],
  lowerPriority: number,
  upperPriority: number,
  providers?: readonly ProviderTypeDescriptor[],
): { moved: number; syncedShared: number } {
  const lowerTargets = targets.filter((candidate) => candidate.enabled && candidate.priority === lowerPriority)
  if (lowerTargets.length === 0 || lowerPriority === upperPriority) return { moved: 0, syncedShared: 0 }
  const providerTypeById = buildProviderTypeMap(providers)
  const lowerKeys = new Set(lowerTargets.map((candidate) => candidate.key))
  const upperScope: RouteTargetGroupScope = { enabled: true, priority: upperPriority }
  let syncedShared = 0
  for (const candidate of lowerTargets) {
    const providerType = resolveTargetBackendType(candidate, providerTypeById)
    const upperPeer =
      candidate.configMode === 'shared'
        ? findSharedPeerInScope(targets, upperScope, candidate.model, lowerKeys, providerType, providerTypeById)
        : undefined
    candidate.priority = upperPriority
    if (upperPeer) {
      applyTargetGroupConfig(candidate, extractTargetGroupConfig(upperPeer))
      syncedShared += 1
    }
  }
  return { moved: lowerTargets.length, syncedShared }
}

/**
 * 单目标严格可逆的 Split ↔ Merge 半步上下移动状态机：
 * - 层内有其他成员 → 先拆成独立相邻层（split-up / split-down）；
 * - 独自一层 → 并入相邻层（merge-up / merge-down），并按 `shared` 规则继承目标同供应商类型同模型组配置。
 */
export function stepTargetSplitMerge(
  targets: RouteTargetForm[],
  key: string,
  direction: 'up' | 'down',
  providers?: readonly ProviderTypeDescriptor[],
): { ok: boolean; action?: SplitMergeStepAction; priority?: number; inheritedFromGroup?: boolean } {
  const target = targets.find((candidate) => candidate.key === key)
  if (!target || !target.enabled || !completeTarget(target)) return { ok: false }
  const lanes = priorityLanes(targets)
  const laneIndex = lanes.findIndex((lane) => lane.priority === target.priority)
  if (laneIndex < 0) return { ok: false }
  const currentLane = lanes[laneIndex]

  if (currentLane.targets.length > 1) {
    const insertion: RouteTargetInsertion =
      direction === 'up'
        ? laneIndex === 0
          ? { position: 'top' }
          : { position: 'between', upperPriority: lanes[laneIndex - 1].priority, lowerPriority: currentLane.priority }
        : laneIndex === lanes.length - 1
          ? { position: 'bottom' }
          : { position: 'between', upperPriority: currentLane.priority, lowerPriority: lanes[laneIndex + 1].priority }
    if (!moveRouteTargetToInsertion(targets, key, insertion)) return { ok: false }
    return {
      ok: true,
      action: direction === 'up' ? 'split-up' : 'split-down',
      priority: target.priority,
      inheritedFromGroup: false,
    }
  }

  const neighborIndex = direction === 'up' ? laneIndex - 1 : laneIndex + 1
  if (neighborIndex < 0 || neighborIndex >= lanes.length) return { ok: false }
  const destinationPriority = lanes[neighborIndex].priority
  const moved = moveTargetToLaneWithInheritance(targets, key, destinationPriority, providers)
  if (!moved.ok) return { ok: false }
  return {
    ok: true,
    action: direction === 'up' ? 'merge-up' : 'merge-down',
    priority: destinationPriority,
    inheritedFromGroup: moved.inheritedFromGroup,
  }
}

/**
 * 整组上下移层状态机：
 * - 若该层还有其他模型组 → 先拆成独立相邻层（split-up / split-down）；
 * - 若该模型组独占当前层 → 与相邻层互换（若相邻层有其他目标）或并入？
 *   按原型变体 C 契约：整组独占层时直接与相邻层整层互换，保证「整组上移/下移一层」符合直觉且严格可逆。
 */
export function stepModelGroup(
  targets: RouteTargetForm[],
  keys: readonly string[],
  direction: 'up' | 'down',
): { ok: boolean; action?: SplitMergeStepAction | 'swap'; priority?: number } {
  const movingSet = new Set(keys)
  const moving = targets.filter((candidate) => movingSet.has(candidate.key))
  if (moving.length === 0 || moving.some((candidate) => !candidate.enabled || !completeTarget(candidate))) {
    return { ok: false }
  }
  const priority = moving[0].priority
  if (moving.some((candidate) => candidate.priority !== priority)) return { ok: false }

  const lanes = priorityLanes(targets)
  const laneIndex = lanes.findIndex((lane) => lane.priority === priority)
  if (laneIndex < 0) return { ok: false }
  const currentLane = lanes[laneIndex]
  const hasOtherModelsInLane = currentLane.targets.some((candidate) => !movingSet.has(candidate.key))

  if (hasOtherModelsInLane) {
    const insertion: RouteTargetInsertion =
      direction === 'up'
        ? laneIndex === 0
          ? { position: 'top' }
          : { position: 'between', upperPriority: lanes[laneIndex - 1].priority, lowerPriority: currentLane.priority }
        : laneIndex === lanes.length - 1
          ? { position: 'bottom' }
          : { position: 'between', upperPriority: currentLane.priority, lowerPriority: lanes[laneIndex + 1].priority }
    if (!moveModelGroupToInsertion(targets, keys, insertion)) return { ok: false }
    return { ok: true, action: direction === 'up' ? 'split-up' : 'split-down', priority: moving[0].priority }
  }

  const neighborIndex = direction === 'up' ? laneIndex - 1 : laneIndex + 1
  if (neighborIndex < 0 || neighborIndex >= lanes.length) return { ok: false }
  const neighborPriority = lanes[neighborIndex].priority
  if (!swapAdjacentLanes(targets, priority, neighborPriority)) return { ok: false }
  return { ok: true, action: 'swap', priority: neighborPriority }
}

export function moveRouteTargetToDock(targets: RouteTargetForm[], key: string): boolean {
  const target = targets.find((candidate) => candidate.key === key)
  if (!target) return false
  if (!target.enabled) return true
  if (targets.filter((candidate) => candidate.enabled).length === 1) return false
  target.enabled = false
  return true
}

/** 整组停用；如果停用整组会导致没有剩余已启用目标则拒绝。 */
export function moveModelGroupToDock(targets: RouteTargetForm[], keys: readonly string[]): boolean {
  const movingSet = new Set(keys)
  const remainingEnabled = targets.filter((candidate) => candidate.enabled && !movingSet.has(candidate.key)).length
  if (remainingEnabled === 0) return false
  for (const candidate of targets) {
    if (movingSet.has(candidate.key)) candidate.enabled = false
  }
  return true
}

export function reorderRouteTargetBefore(targets: RouteTargetForm[], key: string, beforeKey: string): boolean {
  if (key === beforeKey) return false
  const from = targets.findIndex((target) => target.key === key)
  const before = targets.findIndex((target) => target.key === beforeKey)
  if (from < 0 || before < 0) return false
  const [target] = targets.splice(from, 1)
  const destination = targets.findIndex((candidate) => candidate.key === beforeKey)
  targets.splice(destination, 0, target)
  return true
}

/**
 * 更新某模型组的共享配置：默认仅同步所有 `configMode === 'shared'` 成员，保护已独立配置账号；
 * 当 `overwriteCustom: true` 时同时覆写所有 `custom` 成员并重置为 `shared`。
 * 传入 `providerType` 与 `providers` 时严格限定到同一供应商类型，避免波及同名模型的其他供应商组。
 * nextModel 必须是 groupModelAlternatives 中的候选；切换时清除旧目的地身份，并用新模型的映射替换旧映射。
 */
export function updateModelGroupConfig(
  targets: RouteTargetForm[],
  scope: RouteTargetGroupScope,
  model: string,
  nextConfig: TargetGroupConfig,
  options: {
    overwriteCustom?: boolean
    providerType?: string
    providers?: readonly ProviderTypeDescriptor[]
    nextModel?: string
  } = {},
): { updatedCount: number; overwrittenCustomCount: number } {
  const normalized = model.trim()
  const overwriteCustom = options.overwriteCustom ?? false
  const providerTypeById = options.providerType !== undefined ? buildProviderTypeMap(options.providers) : undefined
  let updatedCount = 0
  let overwrittenCustomCount = 0
  for (const candidate of targets) {
    if (!matchesGroupScope(candidate, scope) || candidate.model.trim() !== normalized) continue
    if (providerTypeById && resolveTargetBackendType(candidate, providerTypeById) !== options.providerType) {
      continue
    }
    if (candidate.configMode === 'custom') {
      if (!overwriteCustom) continue
      candidate.configMode = 'shared'
      overwrittenCustomCount += 1
    }
    if (options.nextModel && options.nextModel !== normalized) {
      candidate.model = options.nextModel
      candidate.modelName = candidate.inventory.find((item) => item.id === options.nextModel)?.name?.trim() || null
      candidate.custom = false
      candidate.validationError = ''
      candidate.loadError = ''
      candidate.id = undefined
      candidate.persisted = false
      candidate.thinkingLevelMap = []
    }
    applyTargetGroupConfig(candidate, nextConfig)
    updatedCount += 1
  }
  return { updatedCount, overwrittenCustomCount }
}

/** 切换单个目标的配置归属；切回 `shared` 时立即从同供应商类型同组其他 `shared` 成员同步配置。 */
export function setTargetConfigMode(
  targets: RouteTargetForm[],
  key: string,
  mode: TargetConfigMode,
  providers?: readonly ProviderTypeDescriptor[],
): { ok: boolean; syncedFromGroup: boolean } {
  const target = targets.find((candidate) => candidate.key === key)
  if (!target) return { ok: false, syncedFromGroup: false }
  if (target.configMode === mode) return { ok: true, syncedFromGroup: false }
  target.configMode = mode
  if (mode === 'shared') {
    const scope: RouteTargetGroupScope = target.enabled
      ? { enabled: true, priority: target.priority }
      : { enabled: false }
    const providerTypeById = buildProviderTypeMap(providers)
    const providerType = resolveTargetBackendType(target, providerTypeById)
    const peer = findSharedPeerInScope(targets, scope, target.model, new Set([key]), providerType, providerTypeById)
    if (peer) {
      applyTargetGroupConfig(target, extractTargetGroupConfig(peer))
      return { ok: true, syncedFromGroup: true }
    }
  }
  return { ok: true, syncedFromGroup: false }
}

/** 为新加入某层同供应商类型同模型组的账号继承现有共享组配置（若有）。 */
export function inheritGroupConfigForNewTarget(
  targets: readonly RouteTargetForm[],
  draft: RouteTargetForm,
  scope: RouteTargetGroupScope,
  providers?: readonly ProviderTypeDescriptor[],
): boolean {
  const providerTypeById = buildProviderTypeMap(providers)
  const providerType = resolveTargetBackendType(draft, providerTypeById)
  const peer = findSharedPeerInScope(targets, scope, draft.model, new Set([draft.key]), providerType, providerTypeById)
  if (!peer) return false
  draft.configMode = 'shared'
  applyTargetGroupConfig(draft, extractTargetGroupConfig(peer))
  return true
}

/** 结构化摘要（与文案/语言解耦），供模型组头紧凑展示。 */
export function summarizeTargetGroupConfig(config: TargetGroupConfig): {
  timeoutSeconds: number
  retryBudget: number
  cooldownSeconds: number
  enabledThinkingLevels: ThinkingLevel[]
} {
  const enabledThinkingLevels = THINKING_LEVELS.filter((level) =>
    config.thinkingLevelMap.some((row) => row.level === level && row.control.type !== 'hidden'),
  )
  return {
    timeoutSeconds: config.firstTokenTimeoutSeconds,
    retryBudget: config.targetRetryBudget,
    cooldownSeconds: config.targetCooldownSeconds,
    enabledThinkingLevels,
  }
}

/** 实时校验组配置的 7 档思考映射是否被受影响组内全部成员的上游能力所支持。 */
export function checkGroupThinkingCompatibility(
  members: readonly { label: string; context: ThinkingControlContext }[],
  thinkingLevelMap: readonly ThinkingLevelMapping[],
): GroupThinkingCompatibilityIssue[] {
  const issues: GroupThinkingCompatibilityIssue[] = []
  for (const row of thinkingLevelMap) {
    if (row.control.type === 'hidden') continue
    const incompatibleMembers = members
      .filter((member) => !thinkingControlWritable(row.control, member.context))
      .map((member) => member.label)
    if (incompatibleMembers.length > 0) {
      issues.push({ level: row.level, effort: row.control.value, incompatibleMembers })
    }
  }
  return issues
}

/** 计算组内所有受影响成员共同支持的推理档位交集，以及各成员相较同组并集缺失的档位。 */
export function commonGroupEffortSupport(
  members: readonly { label: string; context: ThinkingControlContext }[],
): GroupEffortSupportSummary {
  const declaredList = members.map((member) => ({ label: member.label, candidates: effortCandidates(member.context) }))
  const constrained = declaredList.filter(
    (item): item is { label: string; candidates: string[] } => item.candidates !== null,
  )
  if (constrained.length === 0) return { common: null, differences: [] }

  const union: string[] = []
  const unionLower = new Set<string>()
  for (const item of constrained) {
    for (const effort of item.candidates) {
      const key = effort.toLowerCase()
      if (!unionLower.has(key)) {
        unionLower.add(key)
        union.push(effort)
      }
    }
  }
  const common = union.filter((effort) => {
    const target = effort.toLowerCase()
    return constrained.every((item) => item.candidates.some((candidate) => candidate.toLowerCase() === target))
  })
  const differences: { label: string; missing: string[] }[] = []
  for (const item of constrained) {
    const missing = union.filter((effort) => {
      const target = effort.toLowerCase()
      return !item.candidates.some((candidate) => candidate.toLowerCase() === target)
    })
    if (missing.length > 0) {
      differences.push({ label: item.label, missing })
    }
  }
  return { common, differences }
}

function hasSharedGroupPeerWithThinkingMap(
  targets: readonly RouteTargetForm[],
  target: RouteTargetForm,
  providerTypeById?: ReadonlyMap<string, string>,
): boolean {
  if (target.configMode !== 'shared' || target.backendKind !== 'provider') return false
  const scope: RouteTargetGroupScope = target.enabled
    ? { enabled: true, priority: target.priority }
    : { enabled: false }
  const providerType = resolveTargetBackendType(target, providerTypeById)
  const peer = findSharedPeerInScope(
    targets,
    scope,
    target.model,
    new Set([target.key]),
    providerType,
    providerTypeById,
  )
  return Boolean(peer && peer.thinkingLevelMap.length > 0)
}

type TargetTimingFields = {
  model: string
  enabled: boolean
  priority: number
  first_token_timeout_ms?: number
  target_retry_budget: number
  target_cooldown_ms?: number
  config_mode?: TargetConfigMode
  thinking_level_map: ThinkingLevelMapping[]
}

function buildPolymorphicCreateTarget(
  backend:
    | { backend_kind: 'worker'; worker_id: string; engine_id: string; max_queue_wait_ms?: number | null }
    | { backend_kind: 'provider'; provider_id: string },
  fields: TargetTimingFields,
): CreateTarget {
  if (backend.backend_kind === 'worker') {
    return {
      backend_kind: 'worker',
      worker_id: backend.worker_id,
      engine_id: backend.engine_id,
      ...fields,
      ...(backend.max_queue_wait_ms != null ? { max_queue_wait_ms: backend.max_queue_wait_ms } : {}),
    }
  }
  return { backend_kind: 'provider', provider_id: backend.provider_id, ...fields }
}

/** 将已保存的路由目标序列化为更新接口所需的 `CreateTarget`（保留 worker / provider 判别字段）。 */
export function serializeRouteTarget(target: Route['targets'][number], purpose?: RoutePurpose | null): CreateTarget {
  const fields: TargetTimingFields = {
    model: target.model,
    enabled: target.enabled,
    priority: target.priority,
    first_token_timeout_ms: target.first_token_timeout_ms,
    target_retry_budget: target.target_retry_budget,
    target_cooldown_ms: target.target_cooldown_ms,
    config_mode: target.config_mode,
    thinking_level_map: purpose != null && purpose !== 'inference' ? [] : target.thinking_level_map,
  }
  if (target.backend_kind === 'worker') {
    return buildPolymorphicCreateTarget(
      {
        backend_kind: 'worker',
        worker_id: target.worker_id,
        engine_id: target.engine_id,
        max_queue_wait_ms: target.max_queue_wait_ms,
      },
      fields,
    )
  }
  return buildPolymorphicCreateTarget({ backend_kind: 'provider', provider_id: target.provider_id }, fields)
}

export function buildRouteTargets(
  targets: RouteTargetForm[],
  providers?: readonly ProviderTypeDescriptor[],
  options?: { purpose?: RoutePurpose | null },
): { targets: CreateTarget[]; error?: RouteTargetsValidationError } {
  if (targets.some((target) => !validInteger(target.priority, i32Minimum, i32Maximum)))
    return { targets: [], error: 'invalid-priority' }
  if (targets.some((target) => !validSeconds(target.firstTokenTimeoutSeconds)))
    return { targets: [], error: 'invalid-first-token-timeout' }
  if (targets.some((target) => !validInteger(target.targetRetryBudget)))
    return { targets: [], error: 'invalid-retry-budget' }
  if (targets.some((target) => !validSeconds(target.targetCooldownSeconds)))
    return { targets: [], error: 'invalid-cooldown' }
  if (targets.some((target) => target.backendKind === 'worker' && !isValidMaxQueueWaitMs(target.maxQueueWaitMs)))
    return { targets: [], error: 'invalid-max-queue-wait' }
  if (!targets.some((target) => target.enabled)) return { targets: [], error: 'no-enabled-target' }

  const allowThinkingMap = options?.purpose == null || options.purpose === 'inference'
  const providerTypeById = buildProviderTypeMap(providers)
  const cleanTargets = [...targets]
    .sort((left, right) => targetKeyOrder(left) - targetKeyOrder(right))
    .filter(isTargetConfigured)
    .map((target): CreateTarget => {
      if (target.backendKind === 'worker') {
        return buildPolymorphicCreateTarget(
          {
            backend_kind: 'worker',
            worker_id: target.workerId.trim(),
            engine_id: target.engineId.trim(),
            max_queue_wait_ms: target.maxQueueWaitMs != null ? Number(target.maxQueueWaitMs) : null,
          },
          {
            model: target.model.trim(),
            enabled: target.enabled,
            priority: Number(target.priority),
            first_token_timeout_ms: secondsToMilliseconds(target.firstTokenTimeoutSeconds),
            target_retry_budget: Number(target.targetRetryBudget),
            target_cooldown_ms: secondsToMilliseconds(target.targetCooldownSeconds),
            config_mode: target.configMode,
            thinking_level_map: [],
          },
        )
      }
      return buildPolymorphicCreateTarget(
        { backend_kind: 'provider', provider_id: target.providerId.trim() },
        {
          model: target.model.trim(),
          enabled: target.enabled,
          priority: Number(target.priority),
          first_token_timeout_ms: secondsToMilliseconds(target.firstTokenTimeoutSeconds),
          target_retry_budget: Number(target.targetRetryBudget),
          target_cooldown_ms: secondsToMilliseconds(target.targetCooldownSeconds),
          config_mode: target.configMode,
          thinking_level_map: !allowThinkingMap
            ? []
            : target.persisted || hasSharedGroupPeerWithThinkingMap(targets, target, providerTypeById)
              ? target.thinkingLevelMap
              : target.thinkingLevelMap.filter((row) => row.source === 'overridden'),
        },
      )
    })

  return cleanTargets.length === targets.length && cleanTargets.length > 0
    ? { targets: cleanTargets }
    : { targets: cleanTargets, error: 'incomplete-target' }
}

/** Composite selector key for a worker's installed model entry (`engine_id` + `model_id`). */
export function workerModelCompositeKey(engineId: string, modelId: string): string {
  return `${engineId}\u0000${modelId}`
}

export function parseWorkerModelCompositeKey(key: string): { engineId: string; modelId: string } | null {
  const separator = key.indexOf('\u0000')
  if (separator <= 0 || separator === key.length - 1) return null
  return { engineId: key.slice(0, separator), modelId: key.slice(separator + 1) }
}

export function workerModelSupportsPurpose(
  item: Pick<WorkerModelInventoryItem, 'engine_id' | 'capabilities'>,
  purpose: RoutePurpose | null,
): boolean {
  if (!purpose) return false
  if (isTextPurpose(purpose))
    return item.engine_id === TEXT_ENGINE && textModelMetadata(item.capabilities)?.purpose === purpose
  return item.capabilities.supported_purposes.includes(purpose)
}

export function isWorkerModelSelectable(item: WorkerModelInventoryItem, purpose: RoutePurpose | null): boolean {
  return (
    item.install_state === 'ready' &&
    item.selection_policy !== 'force_disabled' &&
    workerModelSupportsPurpose(item, purpose)
  )
}

export function formatBinaryBytes(bytes: number | null | undefined): string {
  if (bytes == null || !Number.isFinite(bytes) || bytes <= 0) return ''
  const units = ['B', 'KB', 'MB', 'GB', 'TB']
  let value = bytes
  let index = 0
  while (value >= 1024 && index < units.length - 1) {
    value /= 1024
    index += 1
  }
  return `${value >= 10 || index === 0 ? value.toFixed(0) : value.toFixed(1)} ${units[index]}`
}
