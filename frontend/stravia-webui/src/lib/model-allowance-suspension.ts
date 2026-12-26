import type { QueryClient } from '@tanstack/svelte-query'
import { toast } from 'svelte-sonner'
import { providerWriteOutcome } from '#lib/provider-connection-draft.js'
import { admin, pendingProviderWrites, verifyProviderSnapshot } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import * as m from '#lib/paraglide/messages.js'
import type { Provider, ProviderModelList } from '#lib/types.js'

/**
 * Clear one/all upstream-model pauses without changing provider-wide allowance guards.
 * Discards pre-write reads so background polling cannot restore cleared evidence.
 */
export async function resumeModelAllowances(
  client: QueryClient,
  providerId: string,
  modelId: string | null,
): Promise<void> {
  const scope = modelId === null ? 'providers' : 'provider-models'
  const pending = pendingProviderWrites(client, scope)
  if (pending.has(providerId)) return
  let outcome: ReturnType<typeof providerWriteOutcome> = 'none'
  try {
    if (modelId === null) await admin.providers.unpauseAllModels(providerId)
    else await admin.providers.clearModelAllowanceSuspensions(providerId, modelId)
  } catch (error) {
    outcome = providerWriteOutcome(error)
    if (outcome === 'none') {
      toast.error(localizeBackendErrorMessage(error))
      return
    }
  }
  const modelListKey = ['provider-models', providerId]
  const providersKey = ['providers']
  const result = await verifyProviderSnapshot(client, scope, providerId, [
    modelId === null ? modelListKey : providersKey,
    ['model-target-statuses'],
  ])
  if (outcome === 'unknown') {
    toast.warning(m.providers_write_unknown())
    return
  }
  if (result === 'stale') {
    toast.warning(m.model_allowance_resume_refresh_failed())
    return
  }
  const stillPaused =
    modelId === null
      ? client
          .getQueryData<Provider[]>(providersKey)
          ?.some((provider) => provider.id === providerId && provider.model_allowance_suspension != null)
      : (client.getQueryData<ProviderModelList>(modelListKey)?.allowance_suspensions?.[modelId] ?? 0) > Date.now()
  if (stillPaused) toast.warning(m.model_allowance_still_paused())
  else toast.success(m.model_allowance_resumed())
}
