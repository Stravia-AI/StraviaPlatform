import { createQuery } from '@tanstack/svelte-query'
import { createSnapshotWriter } from '#lib/snapshot-writer.js'
import { admin } from '#lib/admin-client.js'

export interface DestinationRpmLimit {
  provider_id: string
  model: string
  rpm_limit: number | null
}

export interface RpmConfig {
  preferred_wait_ms: number
  total_wait_ms: number
  queue_capacity: number
  destinations: DestinationRpmLimit[]
}

const rpmQueryKey = ['setting', 'rpm_admission']

async function loadRpm(): Promise<RpmConfig> {
  const value = await admin.settings.get('rpm_admission')
  return value === null
    ? { preferred_wait_ms: 5000, total_wait_ms: 30000, queue_capacity: 128, destinations: [] }
    : (JSON.parse(value) as RpmConfig)
}

/** Observe one RPM snapshot per page, shared across all visible and compact rows. */
export function createRpmQuery() {
  return createQuery(() => ({ queryKey: rpmQueryKey, queryFn: loadRpm }))
}

/** Serialize read/merge/write for the RPM setting only. Reject to the owning form on failure. */
export function createRpmWriter() {
  const write = createSnapshotWriter<RpmConfig>(() => rpmQueryKey)
  return (merge: (current: RpmConfig) => RpmConfig) =>
    write(async () => {
      const next = merge(await loadRpm())
      await admin.settings.set('rpm_admission', JSON.stringify(next))
      return next
    })
}
