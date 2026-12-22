import { createQuery, useIsMutating, useQueryClient } from '@tanstack/svelte-query'
import { SvelteMap } from 'svelte/reactivity'
import { createSnapshotWriter } from '#lib/snapshot-writer.js'
import type { ProviderModelSyncState } from '#lib/types/provider.js'
import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { resumeModelAllowances } from '#lib/model-allowance-suspension.js'
import { createRpmQuery } from '#lib/rpm.js'

/** Create once inside the provider-keyed workspace. All layouts observe the same inventory and limits. */
export function createInventory(providerId: string, syncing: () => boolean) {
  const client = useQueryClient()
  const syncKey = ['provider-model-sync-state', providerId]
  const modelsKey = ['provider-models', providerId]
  const writeSyncState = createSnapshotWriter<ProviderModelSyncState>(() => syncKey)
  const preferenceWrites = useIsMutating({ mutationKey: syncKey, exact: true })
  let preferenceError = $state('')
  let failedPreference = false
  let resumingModelId = $state<string | null>(null)
  let allowanceNow = $state(Date.now())

  const syncStateQuery = createQuery(() => ({
    queryKey: syncKey,
    queryFn: () => admin.providers.syncState(providerId),
    refetchInterval: (query) => (query.state.data?.in_progress || syncing() ? 5_000 : 30_000),
  }))
  const modelsQuery = createQuery(() => ({
    queryKey: modelsKey,
    queryFn: ({ signal }) => admin.providers.models(providerId, signal),
    refetchInterval: (query) =>
      syncStateQuery.data?.in_progress ||
      syncing() ||
      Object.keys(query.state.data?.allowance_suspensions ?? {}).length > 0
        ? 15_000
        : 60_000,
  }))
  const rpmQuery = createRpmQuery()
  const limits = $derived.by(() => {
    const index = new SvelteMap<string, number>()
    for (const item of rpmQuery.data?.destinations ?? []) {
      if (item.provider_id === providerId && item.rpm_limit) index.set(item.model, item.rpm_limit)
    }
    return index
  })

  // Expire the local pause at the first deadline, even between polling reads.
  $effect(() => {
    let earliest = Infinity
    for (const until of Object.values(modelsQuery.data?.allowance_suspensions ?? {})) {
      if (until > allowanceNow && until < earliest) earliest = until
    }
    if (!Number.isFinite(earliest)) return
    const timer = setTimeout(
      () => {
        allowanceNow = Date.now()
        void client.invalidateQueries({ queryKey: modelsKey })
        void client.invalidateQueries({ queryKey: ['providers'] })
        void client.invalidateQueries({ queryKey: ['model-target-statuses'] })
      },
      Math.min(Math.max(0, earliest - Date.now()), 2_147_483_647),
    )
    return () => clearTimeout(timer)
  })

  async function saveAutomaticSync(enabled = failedPreference): Promise<void> {
    if (preferenceWrites.current) return
    preferenceError = ''
    try {
      await writeSyncState(() => admin.providers.updateSyncState(providerId, { automatic_sync: enabled }))
    } catch (error) {
      failedPreference = enabled
      preferenceError = localizeBackendErrorMessage(error)
    }
  }

  return {
    modelsQuery,
    syncStateQuery,
    rpmQuery,
    saveAutomaticSync,
    get preferenceSaving() {
      return preferenceWrites.current > 0
    },
    get preferenceError() {
      return preferenceError
    },
    get resumingModelId() {
      return resumingModelId
    },
    rpmLimit(modelId: string) {
      return limits.get(modelId)
    },
    allowanceUntil(modelId: string) {
      const until = modelsQuery.data?.allowance_suspensions?.[modelId]
      return until !== undefined && until > allowanceNow ? until : undefined
    },
    async resumeModel(modelId: string) {
      if (resumingModelId !== null) return
      resumingModelId = modelId
      try {
        await resumeModelAllowances(client, providerId, modelId)
      } finally {
        resumingModelId = null
      }
    },
  }
}
