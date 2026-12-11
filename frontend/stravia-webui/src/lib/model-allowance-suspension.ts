import type { QueryClient } from '@tanstack/svelte-query'
import { toast } from 'svelte-sonner'
import { admin } from '#lib/admin-client.js'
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
  modelId?: string,
): Promise<void> {
  try {
    await admin.providers.clearModelAllowanceSuspensions(providerId, modelId)
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
    return
  }
  const modelListKey = ['provider-models', providerId]
  const providersKey = ['providers']
  const keys = [
    providersKey,
    modelListKey,
    ['model-target-statuses'],
  ]
  await Promise.all(keys.map((queryKey) => client.cancelQueries({ queryKey })))
  const results = await Promise.allSettled(
    keys.map((queryKey) => client.invalidateQueries({ queryKey }, { throwOnError: true })),
  )
  const statusKey = modelId === undefined ? providersKey : modelListKey
  if (results.some((result) => result.status === 'rejected') || client.getQueryState(statusKey)?.isInvalidated) {
    toast.warning(m.model_allowance_resume_refresh_failed())
    return
  }
  const stillPaused = modelId === undefined
    ? client.getQueryData<Provider[]>(providersKey)?.some((provider) =>
      provider.id === providerId && provider.model_allowance_suspension != null)
    : (client.getQueryData<ProviderModelList>(modelListKey)?.allowance_suspensions?.[modelId] ?? 0) > Date.now()
  if (stillPaused) toast.warning(m.model_allowance_still_paused())
  else toast.success(m.model_allowance_resumed())
}
