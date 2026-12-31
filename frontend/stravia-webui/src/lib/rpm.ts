import { createQuery } from '@tanstack/svelte-query'
import { createSettingWrite } from '#lib/components/settings/setting-write.js'
import { admin } from '#lib/admin-client.js'

import type { RpmDestination, RpmOptions } from '#lib/generated/admin/types.gen.js'

export type RpmConfig = RpmOptions & { revision: number }
type Destination = Omit<RpmDestination, 'rpm_limit'>
type Source = Omit<Destination, 'model'>

function sameSource(a: Source, b: Source): boolean {
  return (
    a.provider_id === b.provider_id &&
    (a.worker_id ?? null) === (b.worker_id ?? null) &&
    (a.worker_engine_id ?? null) === (b.worker_engine_id ?? null)
  )
}

export function indexRpmLimits(items: RpmDestination[], source: Source): ReadonlyMap<string, number> {
  const limits = new Map<string, number>()
  for (const item of items) {
    if (sameSource(item, source) && item.rpm_limit !== null) limits.set(item.model, item.rpm_limit)
  }
  return limits
}

export function setRpmLimit(items: RpmDestination[], target: Destination, limit: number | null): RpmDestination[] {
  const index = items.findIndex((item) => sameSource(item, target) && item.model === target.model)
  if (index < 0) return limit === null ? items : [...items, { ...target, rpm_limit: limit }]
  return limit === null ? items.toSpliced(index, 1) : items.with(index, { ...items[index], rpm_limit: limit })
}

const rpmQueryKey = ['setting', 'rpm_admission']

/** Observe one RPM snapshot per page, shared across all visible and compact rows. */
export function createRpmQuery({ enabled = true } = {}) {
  return createQuery(() => ({
    enabled,
    queryKey: rpmQueryKey,
    queryFn: ({ signal }) => admin.settings.rpm(signal),
    retry: false,
  }))
}

/** 草稿和修订号来自同一次读取。核实只刷新缓存，不得把旧草稿嫁接到新版本。 */
export function createRpmWriter() {
  return createSettingWrite<RpmConfig, RpmConfig>(rpmQueryKey, admin.settings.saveRpm)
}
