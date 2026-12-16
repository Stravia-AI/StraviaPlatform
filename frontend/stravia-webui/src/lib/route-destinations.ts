import * as m from '#lib/paraglide/messages.js'
import { priorityLanes } from '#lib/components/route-targets-form.js'
import type {
  Provider,
  ProviderTargetRuntimeStatus,
  Route,
  RouteSelectionStrategy,
  Target,
  TargetBackendKind,
  WorkerSummaryView,
} from '#lib/types.js'

/** First known reason an enabled target cannot accept new requests. */
export type TargetUnavailableReason =
  | 'provider_disabled'
  | 'credential_invalid'
  | 'account_held'
  | 'allowance_suspended'
  | 'worker_disabled'
  | 'worker_offline'
  | 'worker_not_accepting'
  | 'purpose_mismatch'

export type PreferredDestination =
  | { kind: 'single'; modelName: string; providerName: string; backendKind?: TargetBackendKind; engineId?: string }
  | { kind: 'multiple'; count: number; strategy: RouteSelectionStrategy }

/**
 * 模型列表「请求目标」列的结构化摘要。
 *
 * 只使用已加载的 Provider（启用状态、凭据失效、账号挂起与额度暂停）与 Worker 状态判断可用性；冷却与半开探测需要逐个模型轮询，
 * 留给模型编辑器展示。层按已启用 Target 的 priority 降序编号，层数不设上限。
 */
export interface RouteDestinationSummary {
  /** 首选层：优先级最高且含可用目标的层；全部不可用时为 null。 */
  preferred: PreferredDestination | null
  /** 首选层之前整层不可用的层数；按定义总是从第 1 层开始的连续区间。 */
  skippedLayers: number
  /** 首选层之后仍含可用目标的层数及其可用目标数。 */
  fallbackLayers: number
  fallbackTargets: number
  /** 首选层及之后的不可用目标数；被跳过各层的目标已由 skippedLayers 表达。 */
  unavailableTargets: number
  /** 没有首选层时按原因统计全部已启用目标；每个目标只计入优先级最高的一个原因。 */
  unavailableReasons: Record<TargetUnavailableReason, number>
}

/** 模型列表和编辑器共用的不可用原因；同一目标的运行时启停、凭据和额度状态优先于供应商快照。 */
export function providerUnavailableReason(provider: Provider, runtime?: ProviderTargetRuntimeStatus) {
  if (runtime?.provider_disabled ?? !provider.is_enabled) return 'provider_disabled'
  if (runtime?.credential_invalid ?? provider.credential_status === 'invalid') return 'credential_invalid'
  if (provider.account_hold) return 'account_held'
  if (runtime?.allowance_suspended ?? provider.allowance_suspension) return 'allowance_suspended'
  return null
}

function unavailableReason(
  target: Target,
  providers: ReadonlyMap<string, Provider>,
  workers: ReadonlyMap<string, WorkerSummaryView>,
): TargetUnavailableReason | 'backend_missing' | null {
  if (target.purpose_mismatch) return 'purpose_mismatch'
  if (target.backend_kind === 'worker') {
    const worker = workers.get(target.worker_id)
    if (!worker) return 'backend_missing'
    if (worker.admin_state === 'disabled' || worker.admin_state === 'revoked') return 'worker_disabled'
    if (worker.connection_state === 'offline') return 'worker_offline'
    if (worker.admin_state !== 'active' || worker.connection_state !== 'online') return 'worker_not_accepting'
    return null
  }
  const provider = providers.get(target.provider_id)
  // 两个查询之间 Provider 被删除时，目标已无法路由，但没有可向用户陈述的原因。
  return provider ? providerUnavailableReason(provider) : 'backend_missing'
}

export function summarizeRouteDestinations(
  route: Route,
  providers: readonly Provider[],
  workers: readonly WorkerSummaryView[] = [],
): RouteDestinationSummary {
  const providerById = new Map(providers.map((provider) => [provider.id, provider]))
  const workerById = new Map(workers.map((worker) => [worker.id, worker]))
  const lanes = priorityLanes(route.targets).map((lane) =>
    lane.targets.map((target) => ({ target, reason: unavailableReason(target, providerById, workerById) })),
  )
  const unavailableReasons: Record<TargetUnavailableReason, number> = {
    provider_disabled: 0,
    credential_invalid: 0,
    account_held: 0,
    allowance_suspended: 0,
    worker_disabled: 0,
    worker_offline: 0,
    worker_not_accepting: 0,
    purpose_mismatch: 0,
  }
  const preferredIndex = lanes.findIndex((lane) => lane.some(({ reason }) => reason === null))

  if (preferredIndex === -1) {
    for (const { reason } of lanes.flat()) if (reason && reason !== 'backend_missing') unavailableReasons[reason] += 1
    return {
      preferred: null,
      skippedLayers: 0,
      fallbackLayers: 0,
      fallbackTargets: 0,
      unavailableTargets: 0,
      unavailableReasons,
    }
  }

  const preferredTargets = lanes[preferredIndex].filter(({ reason }) => reason === null).map(({ target }) => target)
  let fallbackLayers = 0
  let fallbackTargets = 0
  let unavailableTargets = 0
  for (const [index, lane] of lanes.entries()) {
    if (index < preferredIndex) continue
    const available = lane.filter(({ reason }) => reason === null).length
    unavailableTargets += lane.length - available
    if (index > preferredIndex && available > 0) {
      fallbackLayers += 1
      fallbackTargets += available
    }
  }

  const [first] = preferredTargets
  return {
    preferred:
      preferredTargets.length === 1
        ? first.backend_kind === 'worker'
          ? {
              kind: 'single',
              modelName: first.model_name?.trim() || first.model,
              providerName: workerById.get(first.worker_id)?.name ?? first.worker_id,
              backendKind: 'worker',
              engineId: first.engine_id,
            }
          : {
              kind: 'single',
              modelName: first.model_name?.trim() || first.model,
              providerName: providerById.get(first.provider_id)?.name ?? first.provider_id,
              backendKind: 'provider',
            }
        : { kind: 'multiple', count: preferredTargets.length, strategy: route.balance },
    skippedLayers: preferredIndex,
    fallbackLayers,
    fallbackTargets,
    unavailableTargets,
    unavailableReasons,
  }
}

/** 排序用严重度：数值越大越需要处理。 */
export function routeDestinationSeverity(summary: RouteDestinationSummary): number {
  if (!summary.preferred) return 3
  if (summary.skippedLayers > 0) return 2
  if (summary.unavailableTargets > 0) return 1
  return 0
}

/** 已确认全不可用时的归因，只返回计数，不暴露目标身份。 */
export function destinationFailureLabels(reasons: RouteDestinationSummary['unavailableReasons']): string[] {
  const labels: string[] = []
  if (reasons.credential_invalid)
    labels.push(m.models_destinations_credential_invalid({ count: reasons.credential_invalid }))
  if (reasons.account_held) labels.push(m.models_destinations_account_held({ count: reasons.account_held }))
  if (reasons.provider_disabled)
    labels.push(m.models_destinations_provider_disabled({ count: reasons.provider_disabled }))
  if (reasons.allowance_suspended)
    labels.push(m.models_destinations_allowance_suspended({ count: reasons.allowance_suspended }))
  if (reasons.worker_disabled) labels.push(m.models_destinations_worker_disabled({ count: reasons.worker_disabled }))
  if (reasons.worker_offline) labels.push(m.models_destinations_worker_offline({ count: reasons.worker_offline }))
  if (reasons.worker_not_accepting)
    labels.push(m.models_destinations_worker_not_accepting({ count: reasons.worker_not_accepting }))
  if (reasons.purpose_mismatch) labels.push(m.route_purpose_mismatch())
  return labels
}
