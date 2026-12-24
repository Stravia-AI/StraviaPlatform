import { createQuery } from '@tanstack/svelte-query'
import { createSettingWrite } from '#lib/components/settings/setting-write.js'
import { admin } from '#lib/admin-client.js'

export interface DestinationRpmLimit {
  provider_id: string
  model: string
  rpm_limit: number | null
}

export interface RpmConfig {
  revision: number
  preferred_wait_ms: number
  total_wait_ms: number
  queue_capacity: number
  destinations: DestinationRpmLimit[]
}

const rpmQueryKey = ['setting', 'rpm_admission']

/** Observe one RPM snapshot per page, shared across all visible and compact rows. */
export function createRpmQuery() {
  return createQuery(() => ({
    queryKey: rpmQueryKey,
    queryFn: ({ signal }) => admin.settings.rpm(signal),
    retry: false,
  }))
}

/** 草稿和修订号来自同一次读取。核实只刷新缓存，不得把旧草稿嫁接到新版本。 */
export function createRpmWriter() {
  return createSettingWrite<RpmConfig, RpmConfig>(rpmQueryKey, admin.settings.saveRpm)
}
