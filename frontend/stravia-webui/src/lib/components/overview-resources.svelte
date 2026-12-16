<script lang="ts">
import { createQuery } from '@tanstack/svelte-query'
import ArrowUpRightIcon from '@lucide/svelte/icons/arrow-up-right'

import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { localeState } from '#lib/localization.svelte.js'
import * as m from '#lib/paraglide/messages.js'
import {
  RESOURCE_POLL_MS,
  decomposeUptime,
  diskTotalBps,
  formatBinaryBytes,
  formatRateBps,
  formatResourcePercent,
  RESOURCE_RANGE_SPAN_MS,
  resourceGapThresholdMs,
} from '#lib/runtime-resources.js'
import ResourceDetailSheet from './runtime-resources/resource-detail-sheet.svelte'
import ResourceSparkline from './runtime-resources/resource-sparkline.svelte'

let detailOpen = $state(false)
const locale = $derived(localeState.current)

const liveQuery = createQuery(() => ({
  queryKey: ['runtime-resources', 'hour'] as const,
  queryFn: () => admin.stats.runtimeResources('hour'),
  refetchInterval: RESOURCE_POLL_MS.hour,
  refetchIntervalInBackground: false,
  retry: false,
}))

const snapshot = $derived(liveQuery.data)
const info = $derived(snapshot?.info ?? null)
const current = $derived(snapshot?.current ?? null)

const metaLine = $derived.by(() => {
  if (!info) return null
  const parts: string[] = []
  if (info.hostname) parts.push(info.hostname)
  if (info.os) parts.push(info.os)
  if (info.container) parts.push(m.runtime_resources_container())
  if (info.logical_cpus > 0) parts.push(m.runtime_resources_cores({ count: info.logical_cpus }))
  if (info.memory_total_bytes != null) parts.push(formatBinaryBytes(info.memory_total_bytes, locale))
  return parts.length > 0 ? parts.join(' · ') : null
})

const uptimeText = $derived.by(() => {
  const parts = decomposeUptime(info?.uptime_secs)
  if (!parts) return null
  if (parts.days > 0) return m.runtime_resources_uptime_days_hours({ days: parts.days, hours: parts.hours })
  if (parts.hours > 0) return m.runtime_resources_uptime_hours_minutes({ hours: parts.hours, minutes: parts.minutes })
  if (parts.minutes > 0) return m.runtime_resources_uptime_minutes({ minutes: parts.minutes })
  return m.runtime_resources_uptime_under_minute()
})

const gapThresholdMs = $derived(resourceGapThresholdMs(snapshot?.interval_ms, 'hour'))
const sparkPoints = $derived(snapshot?.points ?? [])
const sparkDomain = $derived<[number, number] | null>(
  snapshot ? [snapshot.sampled_at - RESOURCE_RANGE_SPAN_MS.hour, snapshot.sampled_at] : null,
)
const sparkTimestamps = $derived(sparkPoints.map((pt) => pt.at))

const hostCpuSpark = $derived(sparkPoints.map((pt) => pt.avg.host_cpu_percent))
const serviceCpuSpark = $derived(sparkPoints.map((pt) => pt.avg.service_cpu_percent))
const hostMemSpark = $derived(sparkPoints.map((pt) => pt.avg.host_memory_bytes))
const serviceMemSpark = $derived(sparkPoints.map((pt) => pt.avg.service_memory_bytes))
const hostDiskSpark = $derived(sparkPoints.map((pt) => diskTotalBps(pt.avg, 'host')))
const serviceDiskSpark = $derived(sparkPoints.map((pt) => diskTotalBps(pt.avg, 'service')))

const cpuHostText = $derived(formatResourcePercent(current?.host_cpu_percent, locale))
const cpuServiceText = $derived(formatResourcePercent(current?.service_cpu_percent, locale))
const memHostText = $derived(formatBinaryBytes(current?.host_memory_bytes, locale))
const memServiceText = $derived(formatBinaryBytes(current?.service_memory_bytes, locale))
const diskHostText = $derived(formatRateBps(diskTotalBps(current, 'host'), locale))
const diskServiceText = $derived(formatRateBps(diskTotalBps(current, 'service'), locale))
</script>

{#snippet metricRow(
  label: string,
  hostValue: string,
  serviceValue: string,
  hostSeries: readonly (number | null)[],
  serviceSeries: readonly (number | null)[],
  yMaxCap?: number,
  yFloor = 1,
)}
  <div
    class="grid grid-cols-[minmax(4.25rem,0.9fr)_minmax(4.5rem,1fr)_minmax(4.5rem,1fr)] items-center gap-x-3 py-2.5 @min-[23rem]/resources:grid-cols-[minmax(4.25rem,0.9fr)_minmax(4.75rem,1fr)_minmax(4.75rem,1fr)_minmax(4.75rem,1.25fr)]">
    <span class="truncate text-sm text-foreground">{label}</span>
    <span
      class={[
        'truncate font-technical text-sm font-medium tabular-nums',
        hostValue === '—' ? 'text-muted-foreground' : 'text-foreground',
      ]}
      title={hostValue}>
      {hostValue}
    </span>
    <span
      class={[
        'truncate font-technical text-sm font-medium tabular-nums',
        serviceValue === '—' ? 'text-muted-foreground' : 'text-foreground',
      ]}
      title={serviceValue}>
      {serviceValue}
    </span>
    <div class="hidden min-w-0 justify-end @min-[23rem]/resources:flex">
      <ResourceSparkline
        timestamps={sparkTimestamps}
        hostValues={hostSeries}
        serviceValues={serviceSeries}
        xDomain={sparkDomain}
        {gapThresholdMs}
        {yMaxCap}
        {yFloor}
        ariaLabel={`${label} · ${m.runtime_resources_range_hour()}`}
        emptyLabel={m.runtime_resources_sparkline_empty()} />
    </div>
  </div>
{/snippet}

<section
  class="route-section @container/resources flex min-w-0 flex-col gap-3"
  aria-label={m.runtime_resources_title()}>
  <div class="flex flex-wrap items-start justify-between gap-x-3 gap-y-1">
    <div class="min-w-0">
      <h2 class="route-section-title">{m.runtime_resources_title()}</h2>
      {#if metaLine}
        <p class="mt-0.5 truncate font-technical text-xs text-muted-foreground" title={metaLine}>{metaLine}</p>
      {/if}
    </div>
    <div class="flex shrink-0 items-center gap-1.5 pt-0.5 text-xs text-muted-foreground">
      {#if liveQuery.error && snapshot}
        <span class="size-1.5 shrink-0 rounded-full bg-warning" aria-hidden="true"></span>
        <span class="text-destructive">{m.runtime_resources_refresh_failed()}</span>
        <Button
          type="button"
          variant="ghost"
          size="xs"
          class="h-5 px-1.5"
          disabled={liveQuery.isFetching}
          onclick={() => void liveQuery.refetch()}>
          {#if liveQuery.isFetching}<Spinner data-icon="inline-start" />{/if}
          {m.common_retry()}
        </Button>
      {:else if snapshot}
        <span class="size-1.5 shrink-0 rounded-full bg-success" aria-hidden="true"></span>
        <span>{m.runtime_resources_live_interval()}</span>
      {/if}
    </div>
  </div>

  {#if liveQuery.error && !snapshot}
    <RequestFailure
      title={m.common_unavailable()}
      message={localizeBackendErrorMessage(liveQuery.error)}
      retry={() => void liveQuery.refetch()}
      retrying={liveQuery.isFetching} />
  {:else if liveQuery.isPending && snapshot === undefined}
    <div class="flex flex-col gap-2.5 border-t border-border/60 pt-3">
      <Skeleton class="h-7" />
      <Skeleton class="h-7" />
      <Skeleton class="h-7" />
    </div>
  {:else if snapshot === null}
    <div class="flex flex-col gap-3 border-t border-border/60 pt-3">
      <p class="text-sm text-muted-foreground">{m.runtime_resources_warming_up()}</p>
      <div class="flex justify-end">
        <button
          type="button"
          class="inline-flex items-center gap-1 rounded-sm text-xs font-medium text-muted-foreground transition-colors hover:text-primary focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
          onclick={() => (detailOpen = true)}>
          <span>{m.runtime_resources_view_detail()}</span>
          <ArrowUpRightIcon class="size-3.5" />
        </button>
      </div>
    </div>
  {:else if snapshot}
    <div class="min-w-0">
      <div
        class="grid grid-cols-[minmax(4.25rem,0.9fr)_minmax(4.5rem,1fr)_minmax(4.5rem,1fr)] gap-x-3 border-b border-border/60 pb-2 text-xs text-muted-foreground @min-[23rem]/resources:grid-cols-[minmax(4.25rem,0.9fr)_minmax(4.75rem,1fr)_minmax(4.75rem,1fr)_minmax(4.75rem,1.25fr)]">
        <span class="truncate">{m.runtime_resources_col_metric()}</span>
        <span class="truncate">{m.runtime_resources_col_host()}</span>
        <span class="truncate">{m.runtime_resources_col_service()}</span>
        <span class="hidden truncate @min-[23rem]/resources:block">{m.runtime_resources_range_hour()}</span>
      </div>

      <div class="divide-y divide-border/50">
        {@render metricRow(
          m.runtime_resources_metric_cpu(),
          cpuHostText,
          cpuServiceText,
          hostCpuSpark,
          serviceCpuSpark,
          100,
          10,
        )}
        {@render metricRow(
          m.runtime_resources_metric_memory(),
          memHostText,
          memServiceText,
          hostMemSpark,
          serviceMemSpark,
          info?.memory_total_bytes ?? undefined,
          1024 * 1024,
        )}
        {@render metricRow(
          m.runtime_resources_metric_disk_io(),
          diskHostText,
          diskServiceText,
          hostDiskSpark,
          serviceDiskSpark,
          undefined,
          1_000,
        )}
      </div>

      <div
        class="mt-1 flex flex-wrap items-center justify-between gap-x-3 gap-y-1 border-t border-border/50 pt-2.5 text-xs text-muted-foreground">
        <span class="truncate">{uptimeText ?? ''}</span>
        <button
          type="button"
          class="ms-auto inline-flex items-center gap-1 rounded-sm font-medium text-muted-foreground transition-colors hover:text-primary focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
          onclick={() => (detailOpen = true)}>
          <span>{m.runtime_resources_view_detail()}</span>
          <ArrowUpRightIcon class="size-3.5" />
        </button>
      </div>
    </div>
  {/if}
</section>

<ResourceDetailSheet
  bind:open={detailOpen}
  liveSnapshot={snapshot}
  liveError={liveQuery.error}
  liveIsPending={liveQuery.isPending}
  liveIsFetching={liveQuery.isFetching}
  onRetryLive={() => void liveQuery.refetch()} />
