<script lang="ts">
import { createQuery } from '@tanstack/svelte-query'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'

import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import * as Sheet from '#lib/components/ui/sheet/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { formatCompactCount, formatDuration, formatNumber } from '#lib/format.js'
import { localeState } from '#lib/localization.svelte.js'
import * as m from '#lib/paraglide/messages.js'
import {
  RESOURCE_POLL_MS,
  RESOURCE_RANGES,
  RESOURCE_RANGE_SPAN_MS,
  RESOURCE_TRAFFIC_BUCKET_SECONDS,
  RESOURCE_TRAFFIC_POLL_MS,
  buildTrafficCorrelationDataset,
  decomposeUptime,
  formatAxisBytes,
  formatAxisPercent,
  formatAxisRate,
  formatBinaryBytes,
  formatRateBps,
  formatResourceAxisTick,
  formatResourcePercent,
  formatResourceTooltipTime,
  hasDistinctPeakSeries,
  memoryUsagePercent,
  resolveDetailTimeDomain,
  resourceGapThresholdMs,
  type TrendSeriesDef,
} from '#lib/runtime-resources.js'
import { STATS_QUARTER_MS, liveStatsWindow } from '#lib/stats-window.js'
import type { Readings, ResourceRange, ResourceSnapshot } from '#lib/types/runtime-resources.js'
import ResourceTrendChart from './resource-trend-chart.svelte'

interface Props {
  open?: boolean
  liveSnapshot: ResourceSnapshot | null | undefined
  liveError: unknown
  liveIsPending: boolean
  liveIsFetching: boolean
  onRetryLive: () => unknown
}

let { open = $bindable(false), liveSnapshot, liveError, liveIsPending, liveIsFetching, onRetryLive }: Props = $props()

const initialAnchorMs = Math.floor(Date.now() / STATS_QUARTER_MS) * STATS_QUARTER_MS

let selectedRange = $state<ResourceRange>('hour')
let hoverAtMs = $state<number | null>(null)

const locale = $derived(localeState.current)

const rangeOptions = $derived<SegmentedControlOption<ResourceRange>[]>(
  RESOURCE_RANGES.map((value) => ({
    value,
    label:
      value === 'hour'
        ? m.runtime_resources_range_hour()
        : value === 'day'
          ? m.runtime_resources_range_day()
          : m.runtime_resources_range_month(),
  })),
)

// History query only runs for day/month when the sheet is open; hour reuses the live 5s query directly.
const historyRange = $derived<Exclude<ResourceRange, 'hour'>>(selectedRange === 'month' ? 'month' : 'day')
const historyQuery = createQuery(() => {
  const range = historyRange
  return {
    queryKey: ['runtime-resources', range] as const,
    queryFn: () => admin.stats.runtimeResources(range),
    enabled: open && selectedRange !== 'hour',
    refetchInterval: RESOURCE_POLL_MS[range],
    refetchIntervalInBackground: false,
    staleTime: range === 'month' ? 60_000 : 30_000,
    retry: false,
  }
})

// Anchor traffic window to 15-minute quarter boundaries so 5s live ticks do not churn the traffic query.
const trafficAnchorMs = $derived(
  liveSnapshot?.sampled_at != null
    ? Math.floor(liveSnapshot.sampled_at / STATS_QUARTER_MS) * STATS_QUARTER_MS
    : initialAnchorMs,
)
const trafficWindow = $derived(liveStatsWindow(RESOURCE_RANGE_SPAN_MS[selectedRange], trafficAnchorMs))
const trafficBucketSeconds = $derived(RESOURCE_TRAFFIC_BUCKET_SECONDS[selectedRange])
const trafficBucketMs = $derived(trafficBucketSeconds * 1_000)

const trafficQuery = createQuery(() => {
  const range = selectedRange
  const view = trafficWindow
  const bucket = trafficBucketSeconds
  return {
    queryKey: ['runtime-resources-traffic', range, view, bucket] as const,
    queryFn: () => admin.stats.series(view, bucket),
    enabled: open,
    refetchInterval: RESOURCE_TRAFFIC_POLL_MS[range],
    refetchIntervalInBackground: false,
    staleTime: 30_000,
    retry: false,
  }
})

const activeSnapshot = $derived(selectedRange === 'hour' ? liveSnapshot : historyQuery.data)
const activeError = $derived(selectedRange === 'hour' ? liveError : historyQuery.error)
const activeIsPending = $derived(selectedRange === 'hour' ? liveIsPending : historyQuery.isPending)
const activeIsFetching = $derived(selectedRange === 'hour' ? liveIsFetching : historyQuery.isFetching)

function retryActiveHistory() {
  if (selectedRange === 'hour') {
    onRetryLive()
  } else {
    void historyQuery.refetch()
  }
}

const headerSnapshot = $derived(liveSnapshot ?? activeSnapshot ?? null)
const headerInfo = $derived(headerSnapshot?.info ?? null)

const systemIdentityParts = $derived.by(() => {
  if (!headerInfo) return []
  const parts: string[] = []
  if (headerInfo.hostname) parts.push(headerInfo.hostname)
  if (headerInfo.os) parts.push(headerInfo.os)
  if (headerInfo.container) parts.push(m.runtime_resources_container())
  if (headerInfo.logical_cpus > 0) parts.push(m.runtime_resources_cores({ count: headerInfo.logical_cpus }))
  if (headerInfo.memory_total_bytes != null) parts.push(formatBinaryBytes(headerInfo.memory_total_bytes, locale))
  return parts
})

const uptimeLabel = $derived.by(() => {
  const parts = decomposeUptime(headerInfo?.uptime_secs)
  if (!parts) return null
  if (parts.days > 0) return m.runtime_resources_uptime_days_hours({ days: parts.days, hours: parts.hours })
  if (parts.hours > 0) return m.runtime_resources_uptime_hours_minutes({ hours: parts.hours, minutes: parts.minutes })
  if (parts.minutes > 0) return m.runtime_resources_uptime_minutes({ minutes: parts.minutes })
  return m.runtime_resources_uptime_under_minute()
})

const cadenceLabel = $derived(
  selectedRange === 'hour'
    ? m.runtime_resources_cadence_hour()
    : selectedRange === 'day'
      ? m.runtime_resources_cadence_day()
      : m.runtime_resources_cadence_month(),
)

const trafficBucketLabel = $derived(
  selectedRange === 'hour'
    ? m.runtime_resources_traffic_bucket_15m()
    : selectedRange === 'day'
      ? m.runtime_resources_traffic_bucket_1h()
      : m.runtime_resources_traffic_bucket_1d(),
)

const displayPoints = $derived(activeSnapshot?.points ?? [])
const gapThresholdMs = $derived(resourceGapThresholdMs(activeSnapshot?.interval_ms, selectedRange))
const showPeakBandHint = $derived(selectedRange !== 'hour' && hasDistinctPeakSeries(displayPoints))
const chartXDomain = $derived(
  resolveDetailTimeDomain(
    displayPoints,
    activeSnapshot?.sampled_at ?? liveSnapshot?.sampled_at,
    selectedRange,
    trafficWindow,
  ),
)
const pointTimestamps = $derived(displayPoints.map((pt) => pt.at))

function resourceSeries(key: keyof Readings, label: string, primary: boolean): TrendSeriesDef {
  return {
    key,
    label,
    color: primary ? 'var(--primary)' : 'var(--muted-foreground)',
    areaFill: primary,
    values: displayPoints.map((point) => point.avg[key]),
    peaks: selectedRange === 'hour' ? undefined : displayPoints.map((point) => point.peak?.[key] ?? null),
  }
}

function comparison(metric: 'cpu_percent' | 'memory_bytes' | 'read_bps' | 'write_bps') {
  return [
    resourceSeries(`host_${metric}`, m.runtime_resources_col_host(), false),
    resourceSeries(`service_${metric}`, m.runtime_resources_col_service(), true),
  ]
}

// 读、写峰值可能发生在不同时间，不可相加当成一次 I/O 峰值。
const charts = $derived([
  {
    title: m.runtime_resources_metric_cpu(),
    series: comparison('cpu_percent'),
    floor: 10,
    cap: 100,
    tick: formatAxisPercent,
    value: formatResourcePercent,
  },
  {
    title: m.runtime_resources_metric_memory(),
    series: comparison('memory_bytes'),
    floor: 1024 * 1024,
    tick: formatAxisBytes,
    value: formatBinaryBytes,
  },
  {
    title: m.runtime_resources_metric_disk_read(),
    series: comparison('read_bps'),
    floor: 1000,
    tick: formatAxisRate,
    value: formatRateBps,
  },
  {
    title: m.runtime_resources_metric_disk_write(),
    series: comparison('write_bps'),
    floor: 1000,
    tick: formatAxisRate,
    value: formatRateBps,
  },
  {
    title: m.runtime_resources_metric_network(),
    subtitle: m.runtime_resources_host_only(),
    series: [
      resourceSeries('host_rx_bps', m.runtime_resources_series_rx(), true),
      resourceSeries('host_tx_bps', m.runtime_resources_series_tx(), false),
    ],
    floor: 1000,
    tick: formatAxisRate,
    value: formatRateBps,
  },
])

const trafficDataset = $derived(
  trafficQuery.data ? buildTrafficCorrelationDataset(trafficQuery.data, trafficWindow, trafficBucketMs) : null,
)

// Anchor each traffic bucket midpoint inside the unified chart domain so the live open bucket is never clipped.
const trafficTimestamps = $derived(
  trafficDataset ? trafficDataset.points.map((pt) => Math.min(pt.at + trafficBucketMs / 2, chartXDomain[1])) : [],
)

const trafficRequestSeries = $derived<TrendSeriesDef[]>([
  {
    key: 'requests',
    label: m.runtime_resources_traffic_requests(),
    color: 'var(--chart-1)',
    areaFill: true,
    values: trafficDataset ? trafficDataset.points.map((pt) => pt.requests) : [],
  },
])

const trafficTokenSeries = $derived<TrendSeriesDef[]>([
  {
    key: 'tokens',
    label: m.runtime_resources_traffic_tokens(),
    color: 'var(--chart-2)',
    areaFill: true,
    values: trafficDataset ? trafficDataset.points.map((pt) => pt.tokens) : [],
  },
])

const trafficLatencySeries = $derived<TrendSeriesDef[]>([
  {
    key: 'latency',
    label: m.runtime_resources_traffic_latency(),
    color: 'var(--signal)',
    values: trafficDataset ? trafficDataset.points.map((pt) => pt.firstTokenMs) : [],
  },
])

const liveHostMemPct = $derived(
  memoryUsagePercent(liveSnapshot?.current.host_memory_bytes, liveSnapshot?.info.memory_total_bytes),
)
const liveServiceMemPct = $derived(
  memoryUsagePercent(liveSnapshot?.current.service_memory_bytes, liveSnapshot?.info.memory_total_bytes),
)

function formatXTick(ms: number): string {
  return formatResourceAxisTick(ms, selectedRange, locale)
}

function formatTooltipTime(ms: number): string {
  return formatResourceTooltipTime(ms, selectedRange, locale)
}

function formatTrafficBucketTooltip(ms: number): string {
  if (!trafficDataset) return formatTooltipTime(ms)
  const idx = trafficTimestamps.indexOf(ms)
  const pt = idx >= 0 ? trafficDataset.points[idx] : null
  if (!pt) return formatTooltipTime(ms)
  if (selectedRange === 'month') return formatResourceAxisTick(pt.at, 'month', locale)
  if (selectedRange === 'day') {
    return `${formatResourceTooltipTime(pt.at, 'day', locale)} – ${formatResourceAxisTick(pt.bucketEnd, 'day', locale)}`
  }
  return `${formatResourceAxisTick(pt.at, 'hour', locale)} – ${formatResourceAxisTick(pt.bucketEnd, 'hour', locale)}`
}

function setHover(ms: number | null) {
  hoverAtMs = ms
}

function handleRangeChange(next: ResourceRange) {
  selectedRange = next
  hoverAtMs = null
}
</script>

{#snippet readingCell(value: string, sub?: string | null)}
  <span
    class={[
      'font-technical text-sm font-medium tabular-nums',
      value === '—' ? 'text-muted-foreground' : 'text-foreground',
    ]}>
    {value}
  </span>
  {#if sub}
    <span class="ms-1.5 font-technical text-xs text-muted-foreground tabular-nums">{sub}</span>
  {/if}
{/snippet}

<Sheet.Root
  bind:open
  onOpenChange={(nextOpen) => {
    if (!nextOpen) hoverAtMs = null
  }}>
  <Sheet.Content side="right" closeLabel={m.common_close()} class="w-full! gap-0 overflow-hidden p-0 sm:max-w-3xl!">
    <Sheet.Header class="border-b border-border/70 px-5 py-4">
      <div class="flex flex-wrap items-center gap-x-3 gap-y-1 pe-8">
        <Sheet.Title>{m.runtime_resources_detail_title()}</Sheet.Title>
        <span class="inline-flex items-center gap-1.5 text-xs text-muted-foreground">
          <span class={['size-1.5 shrink-0 rounded-full', liveError ? 'bg-warning' : 'bg-success']} aria-hidden="true"
          ></span>
          <span>{m.runtime_resources_live_interval()}</span>
        </span>
      </div>
      {#if systemIdentityParts.length > 0}
        <Sheet.Description class="font-technical text-xs">
          {systemIdentityParts.join(' · ')}
        </Sheet.Description>
      {:else}
        <Sheet.Description class="sr-only">{m.runtime_resources_title()}</Sheet.Description>
      {/if}
      {#if headerSnapshot}
        <div class="mt-1 flex flex-wrap items-center gap-x-4 gap-y-1 text-xs text-muted-foreground tabular-nums">
          {#if headerSnapshot.version}
            <span class="font-technical">{m.runtime_resources_version({ version: headerSnapshot.version })}</span>
          {/if}
          {#if uptimeLabel}
            <span>{uptimeLabel}</span>
          {/if}
          {#if headerInfo?.data_disk_available_bytes != null}
            <span class="font-technical">
              {m.runtime_resources_data_disk_available({
                value: formatBinaryBytes(headerInfo.data_disk_available_bytes, locale),
              })}
            </span>
          {/if}
          {#if liveSnapshot?.sampled_at != null}
            <span class="font-technical">
              {m.runtime_resources_last_sampled({
                time: formatResourceTooltipTime(liveSnapshot.sampled_at, 'hour', locale),
              })}
            </span>
          {/if}
        </div>
      {/if}
    </Sheet.Header>

    <div class="flex min-h-0 flex-1 flex-col gap-6 overflow-y-auto overscroll-contain px-5 py-5">
      <!-- Section 1: Live monitoring readings (decoupled from selected historical window) -->
      <section class="flex min-w-0 flex-col gap-2.5" aria-label={m.runtime_resources_section_live()}>
        <div class="flex flex-wrap items-center justify-between gap-2">
          <h3 class="text-sm font-semibold text-foreground">{m.runtime_resources_section_live()}</h3>
          {#if liveError && liveSnapshot}
            <div class="flex items-center gap-2 text-xs text-destructive">
              <span>{m.runtime_resources_refresh_failed()}</span>
              <Button type="button" variant="ghost" size="xs" disabled={liveIsFetching} onclick={() => onRetryLive()}>
                {#if liveIsFetching}<Spinner data-icon="inline-start" />{/if}
                {m.common_retry()}
              </Button>
            </div>
          {/if}
        </div>

        {#if liveError && !liveSnapshot}
          <RequestFailure
            title={m.common_unavailable()}
            message={localizeBackendErrorMessage(liveError)}
            retry={onRetryLive}
            retrying={liveIsFetching} />
        {:else if liveIsPending && liveSnapshot === undefined}
          <Skeleton class="h-32" />
        {:else if liveSnapshot === null}
          <p class="border-t border-border/60 py-3 text-xs text-muted-foreground">
            {m.runtime_resources_warming_up()}
          </p>
        {:else if liveSnapshot}
          {@const cur = liveSnapshot.current}
          <div class="border-t border-border/60">
            <div
              class="grid grid-cols-3 wrap-anywhere gap-x-3 border-b border-border/50 py-2 text-xs text-muted-foreground">
              <span>{m.runtime_resources_col_metric()}</span>
              <span>{m.runtime_resources_col_host()}</span>
              <span>{m.runtime_resources_col_service()}</span>
            </div>
            <div class="divide-y divide-border/50">
              <div class="grid grid-cols-3 wrap-anywhere items-baseline gap-x-3 py-2 text-sm">
                <span class="text-muted-foreground">{m.runtime_resources_metric_cpu()}</span>
                <div class="min-w-0">{@render readingCell(formatResourcePercent(cur.host_cpu_percent, locale))}</div>
                <div class="min-w-0">{@render readingCell(formatResourcePercent(cur.service_cpu_percent, locale))}</div>
              </div>
              <div class="grid grid-cols-3 wrap-anywhere items-baseline gap-x-3 py-2 text-sm">
                <span class="text-muted-foreground">{m.runtime_resources_metric_memory()}</span>
                <div class="min-w-0">
                  {@render readingCell(
                    formatBinaryBytes(cur.host_memory_bytes, locale),
                    liveHostMemPct != null ? formatResourcePercent(liveHostMemPct, locale) : null,
                  )}
                </div>
                <div class="min-w-0">
                  {@render readingCell(
                    formatBinaryBytes(cur.service_memory_bytes, locale),
                    liveServiceMemPct != null ? formatResourcePercent(liveServiceMemPct, locale) : null,
                  )}
                </div>
              </div>
              <div class="grid grid-cols-3 wrap-anywhere items-baseline gap-x-3 py-2 text-sm">
                <span class="text-muted-foreground">{m.runtime_resources_metric_disk_read()}</span>
                <div class="min-w-0">{@render readingCell(formatRateBps(cur.host_read_bps, locale))}</div>
                <div class="min-w-0">{@render readingCell(formatRateBps(cur.service_read_bps, locale))}</div>
              </div>
              <div class="grid grid-cols-3 wrap-anywhere items-baseline gap-x-3 py-2 text-sm">
                <span class="text-muted-foreground">{m.runtime_resources_metric_disk_write()}</span>
                <div class="min-w-0">{@render readingCell(formatRateBps(cur.host_write_bps, locale))}</div>
                <div class="min-w-0">{@render readingCell(formatRateBps(cur.service_write_bps, locale))}</div>
              </div>
              <div class="grid grid-cols-3 wrap-anywhere items-baseline gap-x-3 py-2 text-sm">
                <span class="text-muted-foreground">{m.runtime_resources_metric_network_rx()}</span>
                <div class="min-w-0">{@render readingCell(formatRateBps(cur.host_rx_bps, locale))}</div>
                <div class="min-w-0 text-xs text-muted-foreground">{m.runtime_resources_host_only()}</div>
              </div>
              <div class="grid grid-cols-3 wrap-anywhere items-baseline gap-x-3 py-2 text-sm">
                <span class="text-muted-foreground">{m.runtime_resources_metric_network_tx()}</span>
                <div class="min-w-0">{@render readingCell(formatRateBps(cur.host_tx_bps, locale))}</div>
                <div class="min-w-0 text-xs text-muted-foreground">{m.runtime_resources_host_only()}</div>
              </div>
            </div>
          </div>
        {/if}
      </section>

      <!-- Section 2: Historical Trends with range switcher -->
      <section
        class="flex min-w-0 flex-col gap-4 border-t border-border/70 pt-5"
        aria-label={m.runtime_resources_section_history()}>
        <div class="flex flex-wrap items-center justify-between gap-3">
          <div class="flex min-w-0 flex-col gap-0.5">
            <h3 class="text-sm font-semibold text-foreground">{m.runtime_resources_section_history()}</h3>
            <p class="text-xs text-muted-foreground">{cadenceLabel}</p>
          </div>
          <div class="flex flex-wrap items-center gap-2">
            <SegmentedControl
              options={rangeOptions}
              value={selectedRange}
              onValueChange={handleRangeChange}
              ariaLabel={m.runtime_resources_range_label()}
              busy={activeIsFetching} />
            <Button
              type="button"
              variant="ghost"
              size="icon-sm"
              aria-label={m.common_refresh()}
              disabled={activeIsFetching}
              onclick={retryActiveHistory}>
              {#if activeIsFetching}
                <Spinner />
              {:else}
                <RefreshCwIcon />
              {/if}
            </Button>
          </div>
        </div>

        {#if activeError && activeSnapshot != null}
          <div
            class="flex flex-wrap items-center justify-between gap-2 border-y border-destructive/30 py-2 text-xs text-destructive">
            <span>{m.runtime_resources_history_refresh_failed()} · {localizeBackendErrorMessage(activeError)}</span>
            <Button type="button" variant="outline" size="xs" disabled={activeIsFetching} onclick={retryActiveHistory}>
              {#if activeIsFetching}<Spinner data-icon="inline-start" />{/if}
              {m.common_retry()}
            </Button>
          </div>
        {/if}

        {#if activeError && !activeSnapshot}
          <RequestFailure
            title={m.common_unavailable()}
            message={localizeBackendErrorMessage(activeError)}
            retry={retryActiveHistory}
            retrying={activeIsFetching} />
        {:else if activeIsPending && activeSnapshot === undefined}
          <div class="flex flex-col gap-4">
            <Skeleton class="h-36" />
            <Skeleton class="h-36" />
          </div>
        {:else if activeSnapshot === null || displayPoints.length === 0}
          <p class="py-4 text-xs text-muted-foreground">{m.runtime_resources_no_history()}</p>
        {:else}
          {#if showPeakBandHint}
            <p class="text-xs text-muted-foreground">{m.runtime_resources_peak_band_hint()}</p>
          {/if}

          <div class="flex flex-col gap-5">
            {#each charts as chart (chart.title)}
              <ResourceTrendChart
                title={chart.title}
                subtitle={chart.subtitle}
                ariaLabel={chart.title}
                series={chart.series}
                timestamps={pointTimestamps}
                xDomain={chartXDomain}
                {gapThresholdMs}
                yFloor={chart.floor}
                yMaxCap={chart.cap}
                formatYTick={(v: number) => chart.tick(v, locale)}
                formatValue={(v: number | null) => chart.value(v, locale)}
                {formatXTick}
                {formatTooltipTime}
                {hoverAtMs}
                onHoverChange={setHover}
                emptyLabel={m.runtime_resources_no_history()} />
            {/each}
          </div>
        {/if}
      </section>

      <!-- Section 3: Same-window traffic correlation (Requests, Tokens, Latency) -->
      <section
        class="flex min-w-0 flex-col gap-4 border-t border-border/70 pt-5"
        aria-label={m.runtime_resources_section_traffic()}>
        <div class="flex flex-wrap items-baseline justify-between gap-2">
          <div class="flex flex-wrap items-baseline gap-x-2.5 gap-y-0.5">
            <h3 class="text-sm font-semibold text-foreground">{m.runtime_resources_section_traffic()}</h3>
            <span class="text-xs text-muted-foreground">{trafficBucketLabel}</span>
          </div>
          {#if trafficDataset}
            <div
              class="flex flex-wrap items-center gap-x-4 gap-y-1 font-technical text-xs text-muted-foreground tabular-nums">
              <span>
                {m.runtime_resources_traffic_requests()}
                <strong class="font-medium text-foreground">
                  {formatNumber(trafficDataset.totalRequests, locale)}
                </strong>
              </span>
              <span>
                {m.runtime_resources_traffic_tokens()}
                <strong class="font-medium text-foreground">
                  {trafficDataset.totalTokens != null ? formatCompactCount(trafficDataset.totalTokens, locale) : '—'}
                </strong>
              </span>
            </div>
          {/if}
        </div>

        {#if trafficQuery.error && trafficDataset != null}
          <div
            class="flex flex-wrap items-center justify-between gap-2 border-y border-destructive/30 py-2 text-xs text-destructive">
            <span>{localizeBackendErrorMessage(trafficQuery.error)}</span>
            <Button
              type="button"
              variant="outline"
              size="xs"
              disabled={trafficQuery.isFetching}
              onclick={() => void trafficQuery.refetch()}>
              {#if trafficQuery.isFetching}<Spinner data-icon="inline-start" />{/if}
              {m.common_retry()}
            </Button>
          </div>
        {/if}

        {#if trafficQuery.error && trafficDataset === null}
          <RequestFailure
            title={m.common_unavailable()}
            message={localizeBackendErrorMessage(trafficQuery.error)}
            retry={() => void trafficQuery.refetch()}
            retrying={trafficQuery.isFetching} />
        {:else if trafficQuery.isPending && trafficDataset === null}
          <Skeleton class="h-36" />
        {:else if !trafficDataset || !trafficDataset.hasAnyTraffic}
          <p class="py-2 text-xs text-muted-foreground">{m.runtime_resources_traffic_empty()}</p>
        {:else}
          <div class="flex flex-col gap-4">
            <ResourceTrendChart
              title={m.runtime_resources_traffic_requests()}
              ariaLabel={m.runtime_resources_traffic_requests()}
              series={trafficRequestSeries}
              timestamps={trafficTimestamps}
              xDomain={chartXDomain}
              gapThresholdMs={trafficBucketMs * 1.5}
              hoverSnapMs={trafficBucketMs}
              yFloor={1}
              height={112}
              formatYTick={(v: number) => formatCompactCount(v, locale)}
              formatValue={(v: number | null) => (v == null ? '—' : formatNumber(Math.round(v), locale))}
              {formatXTick}
              formatTooltipTime={formatTrafficBucketTooltip}
              {hoverAtMs}
              onHoverChange={setHover}
              emptyLabel={m.runtime_resources_traffic_empty()} />

            <ResourceTrendChart
              title={m.runtime_resources_traffic_tokens()}
              ariaLabel={m.runtime_resources_traffic_tokens()}
              series={trafficTokenSeries}
              timestamps={trafficTimestamps}
              xDomain={chartXDomain}
              gapThresholdMs={trafficBucketMs * 1.5}
              hoverSnapMs={trafficBucketMs}
              yFloor={1}
              height={112}
              formatYTick={(v: number) => formatCompactCount(v, locale)}
              formatValue={(v: number | null) => (v == null ? '—' : formatCompactCount(v, locale))}
              {formatXTick}
              formatTooltipTime={formatTrafficBucketTooltip}
              {hoverAtMs}
              onHoverChange={setHover}
              emptyLabel={m.runtime_resources_traffic_empty()} />

            <ResourceTrendChart
              title={m.runtime_resources_traffic_latency()}
              ariaLabel={m.runtime_resources_traffic_latency()}
              series={trafficLatencySeries}
              timestamps={trafficTimestamps}
              xDomain={chartXDomain}
              gapThresholdMs={trafficBucketMs * 1.5}
              hoverSnapMs={trafficBucketMs}
              yFloor={100}
              height={112}
              formatYTick={(v: number) => formatDuration(v, locale)}
              formatValue={(v: number | null) => (v == null ? '—' : formatDuration(v, locale))}
              {formatXTick}
              formatTooltipTime={formatTrafficBucketTooltip}
              {hoverAtMs}
              onHoverChange={setHover}
              emptyLabel={m.runtime_resources_traffic_empty()} />
          </div>
        {/if}
      </section>
    </div>
  </Sheet.Content>
</Sheet.Root>
