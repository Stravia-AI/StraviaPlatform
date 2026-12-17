import { createQuery } from '@tanstack/svelte-query'
import type { ComponentProps } from 'svelte'
import { admin } from '#lib/admin-client.js'
import { formatList } from '#lib/format.js'
import * as m from '#lib/paraglide/messages.js'
import { accountHoldReasonLabel, accountHoldStatusTone } from '#lib/provider-account-hold.js'
import { providerUnavailableReason, type TargetUnavailableReason } from '#lib/route-destinations.js'
import type { Provider, TargetRuntimeStatus } from '#lib/types.js'
import type { RouteTargetForm } from '../route-targets-form.js'
import type TargetStatusMark from './target-status-mark.svelte'

type TargetMark = ComponentProps<typeof TargetStatusMark>
const TARGET_STATUS_REFRESH_MS = 2_000

/** Poll the persisted route only. A status can describe a draft only while every destination ID still matches. */
export function createTargetRuntime(
  routeId: () => string,
  providers: () => ReadonlyMap<string, Provider>,
  targetPurposeMismatch: (target: RouteTargetForm) => boolean,
) {
  const targetStatusesQuery = createQuery(() => ({
    queryKey: ['model-target-statuses', routeId()],
    queryFn: () => admin.models.targetStatuses(routeId()),
    enabled: Boolean(routeId()),
    refetchInterval: (query) => (query.state.status === 'error' ? false : TARGET_STATUS_REFRESH_MS),
    retry: false,
  }))
  const targetStatusesFailed = $derived(Boolean(routeId()) && targetStatusesQuery.isError)
  const targetStatusMap = $derived.by(() => {
    const statuses = Object.create(null) as Record<string, TargetRuntimeStatus>
    if (targetStatusesFailed) return statuses
    for (const status of targetStatusesQuery.data ?? []) {
      if (status.target_id) statuses[status.target_id] = status
    }
    return statuses
  })

  function targetRuntimeStatus(target: RouteTargetForm): TargetRuntimeStatus | undefined {
    if (!target.persisted || !target.id) return undefined
    const status = targetStatusMap[target.id]
    const modelId = target.model.trim()
    if (!status || status.model !== modelId) return undefined
    if (target.backendKind === 'worker') {
      if (status.backend_kind !== 'worker') return undefined
      if (status.worker_id !== target.workerId || status.engine_id !== target.engineId) return undefined
      return status
    }
    if (status.backend_kind !== 'provider' || status.provider_id !== target.providerId) return undefined
    return status
  }

  function targetStateLabel(state: TargetRuntimeStatus['state'], cooldownMs: number | null): string {
    const label = {
      available: m.model_editor_target_status_available(),
      cooling_down: m.model_editor_target_status_cooling_down(),
      half_open: m.model_editor_target_status_half_open(),
      probing: m.model_editor_target_status_probing(),
    }[state]
    const seconds = cooldownMs === null ? 0 : Math.ceil(cooldownMs / 1000)
    return state === 'cooling_down' && seconds > 0
      ? m.model_editor_target_status_cooldown_remaining({ label, seconds })
      : label
  }

  function targetProviderReason(target: RouteTargetForm, runtime = targetRuntimeStatus(target)) {
    if (target.backendKind !== 'provider') return null
    const provider = providers().get(target.providerId)
    const status = runtime?.backend_kind === 'provider' ? runtime : undefined
    if (!provider) return status?.provider_disabled ? 'provider_disabled' : null
    return providerUnavailableReason(provider, status)
  }

  function targetStatus(
    target: RouteTargetForm,
    status: TargetRuntimeStatus | undefined,
    reason: TargetUnavailableReason | null,
  ): TargetMark | undefined {
    if (targetPurposeMismatch(target)) {
      const mismatch = m.route_purpose_mismatch()
      const label =
        !target.enabled && reason === 'provider_disabled'
          ? formatList([m.model_editor_target_status_provider_disabled(), mismatch])
          : mismatch
      return { tone: 'error', label }
    }
    if (reason === 'provider_disabled')
      return { tone: 'neutral', label: m.model_editor_target_status_provider_disabled() }
    if (!target.enabled || !status) return
    if (status.backend_kind === 'worker') {
      if (!status.worker_online) return { tone: 'error', label: m.model_editor_target_status_worker_offline() }
      const ready = status.model_ready && status.state === 'available'
      const label = !status.model_ready
        ? m.model_editor_target_status_worker_model_unavailable()
        : ready
          ? m.model_editor_target_status_worker_ready()
          : targetStateLabel(status.state, status.cooldown_remaining_ms)
      return {
        tone: ready ? 'healthy' : 'warning',
        label: `${label} · ${m.model_editor_target_status_worker_queue({ count: status.active_queue_depth })}`,
      }
    }
    const provider = providers().get(status.provider_id)
    if (!provider) return
    switch (reason) {
      case 'credential_invalid':
        return { tone: 'error', label: m.model_editor_target_status_credential_invalid() }
      case 'account_held': {
        const { reason: hold } = provider.account_hold!
        return { tone: accountHoldStatusTone(hold), label: accountHoldReasonLabel(hold) }
      }
      case 'allowance_suspended':
        return { tone: 'warning', label: m.allowances_suspended() }
      case null:
        return {
          tone: status.state === 'available' ? 'healthy' : 'warning',
          label: targetStateLabel(status.state, status.cooldown_remaining_ms),
        }
    }
  }

  function targetPresentation(target: RouteTargetForm) {
    const runtime = targetRuntimeStatus(target)
    const reason = targetProviderReason(target, runtime)
    return { providerDisabled: reason === 'provider_disabled', mark: targetStatus(target, runtime, reason) }
  }
  return {
    targetStatusesQuery,
    get failed() {
      return targetStatusesFailed
    },
    targetPresentation,
    targetProviderReason,
  }
}
