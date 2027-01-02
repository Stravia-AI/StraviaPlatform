<script lang="ts">
import RoutePage from '@dawnroof/ui/components/route-page'
import ChevronRightIcon from '@lucide/svelte/icons/chevron-right'
import XIcon from '@lucide/svelte/icons/x'
import { untrack, type Snippet } from 'svelte'
import { page } from '$app/state'
import { liveStatsWindow } from '#lib/stats-window.js'
import { restoreStatsView, saveStatsView, HOUR_MS, type StatsTableView, type StatsRange } from '#lib/stats-view.js'
import { createStatsQueries } from '#lib/stats-queries.svelte.js'
import StatsRangeControls from './stats-range.svelte'
import StatsBreakdowns from './stats-breakdowns.svelte'
import * as Field from '#lib/components/ui/field/index.js'
import * as Popover from '#lib/components/ui/popover/index.js'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import * as Tooltip from '#lib/components/ui/tooltip/index.js'
import * as m from '#lib/paraglide/messages.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { formatExactCount, formatLatency, formatList, formatLogTime, formatPercent, formatTime } from '#lib/format.js'
import { formatAudioDuration, formatCharCount, formatImageCount } from '#lib/physical-metrics.js'
import {
  buildActivityGrid,
  buildAvailabilityChart,
  buildAvailabilitySummary,
  buildLatencyChart,
  planActivityGrid,
  seriesBucketSeconds,
  sumTokenBreakdown,
  tokenBreakdown,
  tokenTotal,
  separateInputTokens,
  type AvailabilityMode,
  type DonutSlice,
  type TokenCategoryKey,
} from '#lib/stats-chart.js'
import { formatLowerBoundMoney, formatMoney, hasMoneyRecords } from '#lib/money.js'
import { clearStatsSelection, type StatsSelectionState } from '#lib/stats-workers.js'
import type { ApiKeyStats, ProjectStats, ModelStats, StatsModelGroupBy, StatsOverview } from '#lib/types.js'
import MetricStrip from '#lib/components/metric-strip.svelte'
import AvailabilityChart from '#lib/components/availability-chart.svelte'
import AvailabilitySummary from '#lib/components/availability-summary.svelte'
import LatencySpeedChart from '#lib/components/latency-speed-chart.svelte'
import LatencySpeedSummary from '#lib/components/latency-speed-summary.svelte'
import StatsDonut from '#lib/components/stats-donut.svelte'
import TokenActivityBars from '#lib/components/token-activity-bars.svelte'
import TokenActivityGrid from '#lib/components/token-activity-grid.svelte'
import TokenActivityLegend from '#lib/components/token-activity-legend.svelte'
import UsageCount from './usage-count.svelte'
import TokenSummary from './token-summary.svelte'
import PageHeader from '@dawnroof/ui/components/page-header'
import StatusIndicator from '@dawnroof/ui/components/status-indicator'
import { Button } from '#lib/components/ui/button/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'

// The workspace shell keys this page by resolved project. Never recover scope from saved filters.
let { projectId }: { projectId?: string } = $props()
const projectScoped = $derived(projectId !== undefined)
const storedView = untrack(() => restoreStatsView(projectScoped, page.url.searchParams))
let range = $state.raw<StatsRange>({
  hours: storedView?.hours ?? '24',
  live: storedView?.live ?? true,
  window: storedView?.window ?? liveStatsWindow(24 * HOUR_MS),
})
const { hours, live, window } = $derived(range)
const spanMs = $derived(window.end_at - window.start_at)
let modelGroupBy = $state<StatsModelGroupBy>(
  untrack(() => (projectScoped ? 'route' : (storedView?.modelGroupBy ?? 'route'))),
)
let tables = $state<StatsTableView>({
  usageTab: untrack(() => (projectScoped ? 'api-keys' : (storedView?.usageTab ?? 'api-keys'))),
  providerSorting: storedView?.providerSorting ?? [],
  apiKeySorting: storedView?.apiKeySorting ?? [],
  projectSorting: storedView?.projectSorting ?? [],
  workerSorting: storedView?.workerSorting ?? [],
  showAllProviders: storedView?.showAllProviders ?? false,
  showAllApiKeys: storedView?.showAllApiKeys ?? false,
  showAllProjects: storedView?.showAllProjects ?? false,
  showAllWorkers: storedView?.showAllWorkers ?? false,
})
$effect(() => {
  saveStatsView(projectScoped, { hours, spanMs, live, window: live ? undefined : window, modelGroupBy, ...tables })
})
let openModelTooltipKey = $state<string | null>(null)
let hoveredModelKey = $state<string | null>(null)
let selectedModelKey = $state<string | null>(null)
let otherModelsOpen = $state(false)
const hoursNumber = $derived(spanMs / HOUR_MS)
const trendBucketSeconds = $derived(seriesBucketSeconds(spanMs))
let activityWidth = $state(0)
let activityHeight = $state(0)
const activityPlan = $derived(
  planActivityGrid({
    startMs: window.start_at,
    endMs: window.end_at,
    widthPx: activityWidth,
    heightPx: activityHeight,
  }),
)

function initialSelection(): StatsSelectionState {
  const state = clearStatsSelection()
  if (projectScoped) return state
  const query = page.url.searchParams
  const ids = query.get('project_ids') ?? query.get('project_id')
  if (ids)
    state.projects = Object.fromEntries(
      ids
        .split(',')
        .filter(Boolean)
        .map((id) => [id, true]),
    )
  return state
}
let selection = $state.raw(untrack(initialSelection))
function clearSelection(): void {
  selection = clearStatsSelection()
}
const queries = createStatsQueries({
  get projectId() {
    return projectId
  },
  get window() {
    return window
  },
  get modelGroupBy() {
    return modelGroupBy
  },
  get trendBucketSeconds() {
    return trendBucketSeconds
  },
  get selection() {
    return selection
  },
  get activityPlan() {
    return activityPlan
  },
  get activityEnabled() {
    return activityWidth > 0 && activityHeight > 0
  },
})
const { overviewQuery, seriesQuery, modelsQuery, activityQuery, retryAll } = queries
const statsFilter = $derived(queries.statsFilter)
const filteredByProviders = $derived(statsFilter != null && 'provider_ids' in statsFilter)
const filteredByWorkers = $derived(statsFilter != null && 'worker_ids' in statsFilter)
const filteredByProjects = $derived(statsFilter != null && 'project_ids' in statsFilter)
const filtered = $derived(statsFilter != null)
const selectedCount = $derived(
  statsFilter == null
    ? 0
    : 'provider_ids' in statsFilter
      ? statsFilter.provider_ids.length
      : 'worker_ids' in statsFilter
        ? statsFilter.worker_ids.length
        : 'project_ids' in statsFilter
          ? statsFilter.project_ids.length
          : statsFilter.api_key_ids.length,
)

const activityGrid = $derived(buildActivityGrid(activityQuery.data ?? [], activityPlan))
const overview = $derived(overviewQuery.data)
const hasTraffic = $derived((overview?.total_requests ?? 0) > 0)
const modelStats = $derived(modelsQuery.data ?? [])
const seriesStats = $derived(seriesQuery.data ?? [])
const latencyChart = $derived(buildLatencyChart(seriesStats, seriesStats[0]?.bucket_ms ?? trendBucketSeconds * 1_000))
const hasLatencyMetrics = $derived(latencyChart.some((point) => point.firstToken != null || point.outputTps != null))
// 未筛选与按 API 密钥筛选均展示请求级成功率；按供应商或执行节点筛选时展示上游尝试成功率。
const availabilityMode = $derived<AvailabilityMode>(filteredByProviders || filteredByWorkers ? 'upstream' : 'request')
const availabilityChart = $derived(
  buildAvailabilityChart(seriesStats, seriesStats[0]?.bucket_ms ?? trendBucketSeconds * 1_000),
)
const availabilitySummary = $derived(
  overview ? buildAvailabilitySummary(overview) : { final: null, firstPass: null, upstreamAttemptSuccess: null },
)
const hasAvailability = $derived(
  availabilityChart.some((point) =>
    availabilityMode === 'upstream' ? point.upstreamAttemptSuccess != null : point.final != null,
  ),
)

// 环形图按固定槽位对齐补间：同一分项在数据切换前后留在同一槽位，才能平滑变形而不是整圈重绘。
const TOKEN_PALETTE = ['var(--brand)', 'var(--usage-mid)', 'var(--usage-soft)', 'var(--activity-low)']
const MODEL_PALETTE = [...TOKEN_PALETTE, 'var(--muted)']
const MODEL_OTHER_SLOT = MODEL_PALETTE.length - 1
const modelGroupByOptions = $derived<readonly SegmentedControlOption<StatsModelGroupBy>[]>([
  { value: 'route', label: m.stats_model_group_route() },
  { value: 'upstream', label: m.stats_model_group_upstream() },
])
const modelShareHint = $derived(
  modelGroupBy === 'upstream' ? m.stats_share_upstream_attempts() : m.stats_share_all_requests(),
)

function modelSliceKey(item: ModelStats, index: number): string {
  return item.canonical_id || item.model_id || item.model || `model-${index}`
}

function modelDisplayLabel(item: ModelStats): string {
  const name = item.model || item.canonical_id || item.model_id || '—'
  return `${name}${item.deleted ? ` · ${m.stats_deleted_resource()}` : ''}`
}

const topModelEntries = $derived(
  modelStats.slice(0, MODEL_OTHER_SLOT).map((item, slot) => ({ key: modelSliceKey(item, slot), item, slot })),
)
const otherModelStats = $derived(modelStats.slice(MODEL_OTHER_SLOT))
const modelSlices = $derived.by((): DonutSlice[] => {
  const slices: DonutSlice[] = topModelEntries.map(({ key, item, slot }) => ({
    key,
    label: modelDisplayLabel(item),
    value: item.request_count,
    slot,
  }))
  const rest = otherModelStats.reduce((total, item) => total + item.request_count, 0)
  if (rest > 0) slices.push({ key: '__other__', label: m.stats_other(), value: rest, slot: MODEL_OTHER_SLOT })
  return slices
})
const modelTotal = $derived(modelSlices.reduce((total, slice) => total + slice.value, 0))

function modelForSlice(key: string): ModelStats | undefined {
  return topModelEntries.find((entry) => entry.key === key)?.item
}

// 窗口或筛选变化后，旧选中的模型若不在当前分项中自动失效，无需用 effect 同步。
const validSelectedModelKey = $derived(
  selectedModelKey != null &&
    selectedModelKey !== '__other__' &&
    modelSlices.some((slice) => slice.key === selectedModelKey)
    ? selectedModelKey
    : null,
)
const activeModelKey = $derived(hoveredModelKey ?? validSelectedModelKey)
const activeModelInfo = $derived.by(() => {
  if (activeModelKey == null) return null
  if (activeModelKey === '__other__') {
    return otherModelStats.length > 0 ? { label: m.stats_other(), tokens: sumTokenBreakdown(otherModelStats) } : null
  }
  const item = modelForSlice(activeModelKey)
  return item ? { label: modelDisplayLabel(item), tokens: sumTokenBreakdown([item]) } : null
})
const tokenBreakdownNote = $derived(activeModelInfo?.label ?? null)

function toggleModelSelection(key: string): void {
  if (key === '__other__') return
  selectedModelKey = validSelectedModelKey === key ? null : key
}

function handleModelSliceSelect(slice: DonutSlice): void {
  if (slice.key === '__other__') {
    if (otherModelStats.length > 0) otherModelsOpen = true
    return
  }
  toggleModelSelection(slice.key)
}

const TOKEN_ORDER: readonly TokenCategoryKey[] = ['input', 'output', 'cache-read', 'cache-write']
// 图例只写分项名；“Token”是这块面板的共同单位，不在每一项后重复。
function tokenLabel(key: TokenCategoryKey): string {
  switch (key) {
    case 'input':
      return m.stats_input()
    case 'output':
      return m.stats_output()
    case 'cache-read':
      return m.stats_cache_read()
    case 'cache-write':
      return m.stats_cache_write()
  }
}
// 悬停或选中模型时展示该模型的 Token 构成；默认展示整窗总览。
const tokenSource = $derived(activeModelInfo != null ? activeModelInfo.tokens : overview)
// 未上报的类别不计入占比，避免把"未报告"显示成 0%。
const tokenPie = $derived.by((): { slices: DonutSlice[]; total: number } | null => {
  const source = tokenSource
  if (source == null) return null
  const slices = tokenBreakdown(source).map(({ key, value }) => ({
    key,
    label: tokenLabel(key),
    value,
    slot: TOKEN_ORDER.indexOf(key),
  }))
  return { slices, total: slices.reduce((sum, slice) => sum + slice.value, 0) }
})
// 没有任何成本记录（例如所有供应商都不计算成本）时显示中性的「—」，不把无数据画成 0。
function billedUsage(row: ApiKeyStats | ProjectStats | StatsOverview | undefined): string {
  return hasMoneyRecords(row?.billing) ? formatLowerBoundMoney(row.billing, row.currency) : '—'
}
function overviewCostValue(stats: StatsOverview | undefined): string {
  return hasMoneyRecords(stats?.actual_cost) ? formatMoney(stats.actual_cost, stats.currency) : '—'
}

const tokens = $derived(overview && tokenTotal(overview))
const metrics = $derived.by(() => {
  const items = [
    { label: m.common_total_requests(), value: overview?.total_requests },
    { label: m.stats_billed_usage(), value: billedUsage(overview) },
    ...(projectScoped ? [] : [{ label: m.cost_total(), value: overviewCostValue(overview) }]),
    { label: m.stats_total_tokens(), value: tokens },
    {
      label: m.stats_input(),
      value: separateInputTokens(overview?.total_input_tokens, overview?.total_cache_write_tokens),
    },
    { label: m.stats_output(), value: overview?.total_output_tokens },
    { label: m.stats_cache_read(), value: overview?.total_cache_read_tokens },
    { label: m.stats_cache_write(), value: overview?.total_cache_write_tokens },
    { label: m.common_avg_latency(), value: formatLatency(overview?.avg_duration_ms) },
  ]
  if ((overview?.image_count ?? 0) > 0) {
    items.push({ label: m.stats_images(), value: formatImageCount(overview?.image_count) })
  }
  if ((overview?.input_characters ?? 0) > 0) {
    items.push({ label: m.stats_input_characters(), value: formatCharCount(overview?.input_characters) })
  }
  if ((overview?.audio_duration_ms ?? 0) > 0) {
    items.push({ label: m.stats_audio_duration(), value: formatAudioDuration(overview?.audio_duration_ms) })
  }
  return items
})
function formatBucket(value: number | Date): string {
  return hoursNumber <= 24 ? formatTime(value) : formatLogTime(value)
}
</script>

<svelte:head><title>{m.stats_usage()} · Stravia</title></svelte:head>

{#snippet rangeAction()}
  <StatsRangeControls bind:range {projectScoped} />
{/snippet}
{#snippet liveMeta()}
  <StatusIndicator
    compact
    label={queries.analyticsFetching ? m.stats_updating_30s() : live ? m.stats_live_30s() : m.stats_fixed_window()}
    tone={queries.anyError ? 'error' : 'healthy'} />
  {@render filterBanner()}
{/snippet}

{#snippet queryFailure(error: unknown, retry: () => unknown, retrying: boolean)}
  <RequestFailure message={localizeBackendErrorMessage(error)} {retry} {retrying} />
{/snippet}

{#snippet stateLine(text: string)}
  <p class="py-2 text-sm text-muted-foreground">{text}</p>
{/snippet}

<!-- 筛选状态放在标题行：它出现与消失不能改变页面高度，否则下方表格会在点击瞬间被推开，下一次点选落空。 -->
{#snippet filterBanner()}
  {#if filtered && !projectScoped}
    <div class="flex items-center gap-x-2 text-sm" role="status">
      <span class="font-medium">
        {filteredByProviders
          ? m.stats_filtered_by_providers({ count: selectedCount })
          : filteredByWorkers
            ? m.stats_filtered_by_workers({ count: selectedCount })
            : filteredByProjects
              ? m.stats_filtered_by_projects({ count: selectedCount })
              : m.stats_filtered_by_api_keys({ count: selectedCount })}
      </span>
      <Button type="button" variant="ghost" size="sm" onclick={clearSelection}>{m.stats_selection_clear()}</Button>
    </div>
  {/if}
{/snippet}

<!-- 说明只在标题行内截断，绝不换行：它出现与消失不能改变标题行高度，否则指针下的图形会被挤到别处。 -->
{#snippet sectionTitle(id: string, title: string, hint?: string, note?: string | null)}
  <div class="flex min-w-0 items-center gap-x-2">
    <div class="flex shrink-0 items-center gap-1.5">
      <h2 tabindex="-1" {id} class="route-section-title">{title}</h2>
      {#if hint}<Field.Help {hint} />{/if}
    </div>
    {#if note}
      <span class="min-w-0 truncate text-xs text-muted-foreground tabular-nums" title={note}>
        {note}
      </span>
    {/if}
  </div>
{/snippet}
<RoutePage class="usage-workspace">
  <PageHeader title={m.stats_usage_statistics()} meta={liveMeta} actions={rangeAction} />
  <div class="usage-report">
    {#if queries.anyError}
      <RequestFailure
        title={m.stats_some_usage_data_not_refreshed()}
        message={localizeBackendErrorMessage(queries.anyError)}>
        <p>{m.stats_refresh_failed({ labels: formatList(queries.failedAnalyticsLabels) })}</p>
        <p>{m.stats_refresh_error_help()}</p>
        <Button type="button" variant="outline" disabled={queries.analyticsFetching} onclick={retryAll}>
          {m.stats_retry_all()}
        </Button>
      </RequestFailure>
    {/if}

    {#if overviewQuery.isPending}
      <MetricStrip
        report
        loading
        loadingLabel={m.stats_loading_analytics_metrics()}
        placeholderCount={projectScoped ? 8 : 9} />
    {:else if overviewQuery.error && overviewQuery.data === undefined}
      <section class="route-section" aria-labelledby="analytics-summary-error">
        <h2 tabindex="-1" id="analytics-summary-error" class="route-section-title">
          {m.stats_usage_summary_unavailable()}
        </h2>
        {@render queryFailure(overviewQuery.error, overviewQuery.refetch, overviewQuery.isFetching)}
      </section>
    {:else}
      <MetricStrip report {metrics} label={m.common_usage_summary()} />
      {#if overview && !hasTraffic}
        <p class="text-sm text-muted-foreground">{m.stats_send_first_request()}</p>
      {/if}
    {/if}

    <div class="report-band trends">
      <section class="route-section flex flex-col" aria-labelledby="token-activity-title">
        <div class="route-section-header gap-x-3 gap-y-1.5">
          {@render sectionTitle('token-activity-title', m.stats_token_activity(), m.stats_token_activity_help())}
          {#if activityPlan.mode === 'grid'}
            <TokenActivityLegend />
          {/if}
          {#if overview && hasTraffic}
            <div class="w-full text-xs"><TokenSummary {tokens} /></div>
          {/if}
        </div>
        <div
          class={[
            'h-40 min-w-0 flex flex-col',
            activityPlan.mode === 'grid' && '@min-[80rem]/route-page:justify-center',
          ]}
          bind:clientWidth={activityWidth}
          bind:clientHeight={activityHeight}
          aria-busy={activityQuery.isPending}
          data-activity-start={activityPlan.startMs}
          data-activity-end={activityPlan.endMs}
          data-activity-bucket={activityPlan.bucketMs}
          data-activity-mode={activityPlan.mode}>
          {#if activityQuery.error && activityQuery.data === undefined}
            {@render queryFailure(activityQuery.error, activityQuery.refetch, activityQuery.isFetching)}
          {:else if activityWidth === 0 || activityHeight === 0 || activityQuery.isPending}
            <Skeleton class="h-full w-full" />
          {:else if activityPlan.mode === 'bar'}
            <TokenActivityBars model={activityGrid} widthPx={activityWidth} />
          {:else}
            <TokenActivityGrid model={activityGrid} cellPx={activityPlan.cellPx} />
          {/if}
        </div>
      </section>

      <section class="route-section flex flex-col" aria-labelledby="latency-trend-title">
        <div class="route-section-header">
          {@render sectionTitle('latency-trend-title', m.stats_latency_speed())}
          <LatencySpeedSummary {overview} />
        </div>
        <div class="min-w-0" aria-busy={seriesQuery.isPending || overviewQuery.isPending}>
          {#if seriesQuery.error && seriesQuery.data === undefined}
            {@render queryFailure(seriesQuery.error, seriesQuery.refetch, seriesQuery.isFetching)}
          {:else if seriesQuery.isPending}<Skeleton class="h-40" />
          {:else if hasLatencyMetrics}<div class="h-40 min-w-0">
              <LatencySpeedChart data={latencyChart} {formatBucket} />
            </div>{:else}{@render stateLine(m.stats_no_latency_speed_data())}{/if}
        </div>
      </section>
    </div>

    <!-- 占比分区：Token 构成保持紧凑，Models 留出完整模型名与变体徽章空间，其余宽度交给请求成功率趋势。 -->
    <div
      class="report-band @min-[39rem]/route-page:grid-cols-2 @min-[80rem]/route-page:grid-cols-[minmax(0,1fr)_minmax(15rem,20rem)_minmax(20rem,28rem)]">
      <section
        class="route-section @min-[39rem]/route-page:col-span-2 @min-[80rem]/route-page:col-span-1"
        aria-labelledby="availability-title">
        <div class="route-section-header">
          {@render sectionTitle(
            'availability-title',
            availabilityMode === 'upstream' ? m.stats_upstream_availability() : m.stats_availability(),
          )}
          <AvailabilitySummary summary={availabilitySummary} mode={availabilityMode} />
        </div>
        <div class="min-w-0" aria-busy={seriesQuery.isPending || overviewQuery.isPending}>
          {#if seriesQuery.error && seriesQuery.data === undefined}
            {@render queryFailure(seriesQuery.error, seriesQuery.refetch, seriesQuery.isFetching)}
          {:else if seriesQuery.isPending}<Skeleton class="h-40" />
          {:else if hasAvailability}<div class="h-40 min-w-0">
              <AvailabilityChart points={availabilityChart} mode={availabilityMode} {formatBucket} />
            </div>{:else}{@render stateLine(
              availabilityMode === 'upstream'
                ? m.stats_no_upstream_availability_data()
                : m.stats_no_availability_data(),
            )}{/if}
        </div>
      </section>

      <section class="route-section" aria-labelledby="token-breakdown-title">
        <div class="route-section-header min-h-7 flex-nowrap items-center gap-x-2">
          <div class="min-w-0 flex-1">
            {@render sectionTitle(
              'token-breakdown-title',
              m.stats_token_breakdown(),
              m.stats_token_breakdown_share(),
              tokenBreakdownNote,
            )}
          </div>
          {#if validSelectedModelKey != null}
            <button
              type="button"
              class="inline-flex size-6 shrink-0 items-center justify-center rounded-md text-muted-foreground transition-[background-color,color,transform] duration-[140ms] ease-[cubic-bezier(0.2,0,0,1)] hover:bg-accent hover:text-foreground active:scale-[0.96]"
              aria-label={m.stats_clear_model_selection()}
              title={m.stats_clear_model_selection()}
              onclick={() => (selectedModelKey = null)}>
              <XIcon class="size-3.5" aria-hidden="true" />
            </button>
          {/if}
        </div>
        <div class="min-h-40" aria-busy={activeModelInfo ? modelsQuery.isPending : overviewQuery.isPending}>
          {#if overviewQuery.error && overview === undefined && !activeModelInfo}
            {@render queryFailure(overviewQuery.error, overviewQuery.refetch, overviewQuery.isFetching)}
          {:else if overviewQuery.isPending && !activeModelInfo}<Skeleton class="h-40" />
          {:else if tokenPie && tokenPie.total > 0}
            <StatsDonut slices={tokenPie.slices} palette={TOKEN_PALETTE} ariaLabel={m.stats_token_breakdown()}>
              {#snippet center(active: DonutSlice | null)}
                <span class="pointer-events-auto font-technical text-xl font-medium tabular-nums">
                  <UsageCount value={active?.value ?? tokenPie.total} digits={3} />
                </span>
              {/snippet}
            </StatsDonut>
          {:else}{@render stateLine(
              activeModelInfo
                ? tokenPie && tokenPie.slices.length > 0
                  ? m.stats_zero_tokens()
                  : m.stats_token_usage_unavailable()
                : !hasTraffic
                  ? m.stats_no_token_data()
                  : tokenPie && tokenPie.slices.length > 0
                    ? m.stats_zero_tokens()
                    : m.stats_token_usage_unavailable(),
            )}{/if}
        </div>
      </section>

      <section class="route-section" aria-labelledby="analytics-model-title">
        <div class="route-section-header min-h-7 items-center gap-x-3 gap-y-2">
          <div class="min-w-20 flex-1">
            {@render sectionTitle('analytics-model-title', m.common_models(), modelShareHint)}
          </div>
          {#if !projectScoped}<SegmentedControl
              options={modelGroupByOptions}
              value={modelGroupBy}
              onValueChange={(value: StatsModelGroupBy) => {
                modelGroupBy = value
                openModelTooltipKey = null
                hoveredModelKey = null
                selectedModelKey = null
                otherModelsOpen = false
              }}
              ariaLabel={m.stats_model_group_by_label()}
              class="min-h-7 shrink-0 **:data-[slot=segmented-control-item]:min-h-5.5 **:data-[slot=segmented-control-item]:px-2 **:data-[slot=segmented-control-item]:text-xs" />{/if}
        </div>
        <div class="min-h-40" aria-busy={modelsQuery.isPending}>
          {#if modelsQuery.error && modelsQuery.data === undefined}
            {@render queryFailure(modelsQuery.error, modelsQuery.refetch, modelsQuery.isFetching)}
          {:else if modelsQuery.isPending}<Skeleton class="h-40" />
          {:else if modelSlices.length > 0}
            <StatsDonut
              slices={modelSlices}
              palette={MODEL_PALETTE}
              ariaLabel={modelShareHint}
              wrapLabel
              selectedKey={validSelectedModelKey}
              onactivechange={(slice: DonutSlice | null) => (hoveredModelKey = slice?.key ?? null)}
              onselect={handleModelSliceSelect}>
              {#snippet center(active: DonutSlice | null)}
                <span class="pointer-events-auto font-technical text-xl font-medium tabular-nums">
                  <UsageCount value={active?.value ?? modelTotal} digits={3} />
                </span>
              {/snippet}
              {#snippet legendExtra(slice: DonutSlice)}
                {#if slice.key === '__other__' && otherModelStats.length > 0}
                  <span
                    class="font-technical mt-px inline-flex shrink-0 items-center gap-0.5 rounded-sm border border-border/70 bg-background/70 px-1 text-[11px] leading-4 whitespace-nowrap text-muted-foreground tabular-nums dark:bg-background/50">
                    +{otherModelStats.length}
                    <ChevronRightIcon class="size-3" aria-hidden="true" />
                  </span>
                {:else if modelGroupBy === 'upstream'}
                  {@const variants = modelForSlice(slice.key)?.variants ?? []}
                  {#if variants.length > 1}
                    <span
                      class="font-technical mt-px shrink-0 rounded-sm border border-border/70 bg-background/70 px-1 text-[11px] leading-4 whitespace-nowrap text-muted-foreground tabular-nums dark:bg-background/50"
                      aria-label={m.stats_model_merged_variants_count({ count: variants.length })}>
                      ×{variants.length}
                    </span>
                  {/if}
                {/if}
              {/snippet}
              {#snippet legendItem(slice: DonutSlice, renderRow: Snippet<[boolean]>)}
                {@const item = slice.key === '__other__' ? undefined : modelForSlice(slice.key)}
                {@const variants = modelGroupBy === 'upstream' ? (item?.variants ?? []) : []}
                {#if slice.key === '__other__' && otherModelStats.length > 0}
                  <Popover.Root bind:open={otherModelsOpen}>
                    <Popover.Trigger
                      type="button"
                      class="flex w-full min-w-0 cursor-pointer items-start gap-2 rounded-sm px-1.5 py-1 text-left outline-none focus-visible:ring-2 focus-visible:ring-ring/50"
                      aria-label={m.stats_other_models_trigger({ count: otherModelStats.length })}>
                      {@render renderRow(false)}
                    </Popover.Trigger>
                    <Popover.Content
                      align="end"
                      sideOffset={6}
                      collisionPadding={16}
                      class="flex w-88 max-w-[calc(100vw-2rem)] flex-col gap-0 p-0 shadow-popover"
                      role="dialog"
                      aria-label={m.stats_other_models_title({ count: otherModelStats.length })}>
                      <Popover.Header
                        class="flex flex-row items-baseline justify-between gap-2 border-b border-border/60 px-3.5 py-2.5">
                        <Popover.Title class="text-sm font-semibold">
                          {m.stats_other_models_title({ count: otherModelStats.length })}
                        </Popover.Title>
                        <span class="font-technical shrink-0 text-xs text-muted-foreground tabular-nums">
                          <UsageCount value={slice.value} /> · {formatPercent(
                            modelTotal > 0 ? slice.value / modelTotal : 0,
                          )}
                        </span>
                      </Popover.Header>
                      <ul class="max-h-72 divide-y divide-border/50 overflow-y-auto px-3.5 py-1">
                        {#each otherModelStats as otherItem, index (`${modelSliceKey(otherItem, index + MODEL_OTHER_SLOT)}:${index}`)}
                          {@const share = modelTotal > 0 ? otherItem.request_count / modelTotal : 0}
                          {@const otherVariants = modelGroupBy === 'upstream' ? (otherItem.variants ?? []) : []}
                          <li class="py-2">
                            <div class="flex items-baseline gap-2">
                              <span
                                class="min-w-0 flex-1 break-words text-xs font-medium leading-snug text-foreground"
                                title={modelDisplayLabel(otherItem)}>
                                {modelDisplayLabel(otherItem)}
                              </span>
                              {#if otherVariants.length > 1}
                                <span
                                  class="font-technical shrink-0 rounded-sm border border-border/70 bg-muted/60 px-1 text-[11px] leading-4 text-muted-foreground tabular-nums"
                                  aria-label={m.stats_model_merged_variants_count({ count: otherVariants.length })}>
                                  ×{otherVariants.length}
                                </span>
                              {/if}
                              <span class="font-technical shrink-0 text-xs text-foreground tabular-nums">
                                <UsageCount value={otherItem.request_count} />
                              </span>
                              <span
                                class="font-technical w-12 shrink-0 text-right text-xs text-muted-foreground tabular-nums">
                                {formatPercent(share)}
                              </span>
                            </div>
                            {#if otherVariants.length > 0}
                              <ul class="mt-1 space-y-0.5 border-l border-border/70 pl-2.5">
                                {#each otherVariants as variant, vIndex (`${variant.provider_id}:${variant.upstream_model}:${vIndex}`)}
                                  <li
                                    class="flex items-baseline justify-between gap-2 text-[11px] text-muted-foreground">
                                    <span
                                      class="min-w-0 truncate"
                                      title={`${variant.provider || variant.provider_id} · ${variant.upstream_model}`}>
                                      <span class="font-medium text-foreground/80">
                                        {variant.provider || variant.provider_id}
                                      </span>
                                      <span> · </span>
                                      <span class="font-technical">{variant.upstream_model}</span>
                                    </span>
                                    <span class="font-technical shrink-0 tabular-nums">
                                      {formatExactCount(variant.request_count)}
                                    </span>
                                  </li>
                                {/each}
                              </ul>
                            {/if}
                          </li>
                        {/each}
                      </ul>
                    </Popover.Content>
                  </Popover.Root>
                {:else if item && variants.length > 0}
                  <Tooltip.Root
                    bind:open={
                      () => openModelTooltipKey === slice.key,
                      (open) => {
                        if (open) openModelTooltipKey = slice.key
                        else if (openModelTooltipKey === slice.key) openModelTooltipKey = null
                      }
                    }
                    delayDuration={0}
                    disableCloseOnTriggerClick>
                    <Tooltip.Trigger
                      type="button"
                      aria-pressed={validSelectedModelKey === slice.key}
                      class="flex w-full min-w-0 cursor-pointer items-start gap-2 rounded-sm px-1.5 py-1 text-left outline-none focus-visible:ring-2 focus-visible:ring-ring/50"
                      onclick={() => toggleModelSelection(slice.key)}>
                      {@render renderRow(false)}
                    </Tooltip.Trigger>
                    <Tooltip.Content class="block max-w-[min(24rem,calc(100vw-2rem))] px-3 py-2 text-left">
                      <div class="flex min-w-0 flex-col gap-1.5">
                        <div class="flex items-baseline justify-between gap-3">
                          <span class="min-w-0 font-medium break-words">{modelDisplayLabel(item)}</span>
                          <span class="font-technical shrink-0 text-background/75 tabular-nums whitespace-nowrap">
                            {formatExactCount(item.request_count)} · {formatPercent(
                              modelTotal > 0 ? item.request_count / modelTotal : 0,
                            )}
                          </span>
                        </div>
                        <div class="border-t border-background/15 pt-1.5">
                          <p class="mb-1 text-[11px] text-background/70">{m.stats_model_variants_heading()}</p>
                          <ul class="space-y-1">
                            {#each variants as variant, vIndex (`${variant.provider_id}:${variant.upstream_model}:${vIndex}`)}
                              <li class="flex items-baseline justify-between gap-3 text-xs">
                                <span class="min-w-0 break-all">
                                  <span class="font-medium">{variant.provider || variant.provider_id}</span>
                                  <span class="text-background/60"> · </span>
                                  <span class="font-technical text-background/85">{variant.upstream_model}</span>
                                </span>
                                <span class="font-technical shrink-0 text-right tabular-nums">
                                  {formatExactCount(variant.request_count)}
                                </span>
                              </li>
                            {/each}
                          </ul>
                        </div>
                      </div>
                    </Tooltip.Content>
                  </Tooltip.Root>
                {:else}
                  <button
                    type="button"
                    aria-pressed={validSelectedModelKey === slice.key}
                    class="flex w-full min-w-0 cursor-pointer items-start gap-2 rounded-sm px-1.5 py-1 text-left outline-none focus-visible:ring-2 focus-visible:ring-ring/50"
                    onclick={() => toggleModelSelection(slice.key)}>
                    {@render renderRow(true)}
                  </button>
                {/if}
              {/snippet}
            </StatsDonut>
          {:else}{@render stateLine(
              modelGroupBy === 'upstream' ? m.stats_no_upstream_model_traffic() : m.stats_no_model_traffic(),
            )}{/if}
        </div>
      </section>
    </div>

    <!-- 明细表格区：80rem 起与上方图表同步切为两栏，左侧承接供给/媒体窄表，右侧承接密钥/项目消费切换表。 -->
    <div
      class={[
        'report-band stats-tables items-start',
        !projectScoped && '@min-[80rem]/route-page:grid-cols-[minmax(0,2fr)_minmax(0,3fr)]',
      ]}>
      <StatsBreakdowns
        {queries}
        {projectScoped}
        {modelGroupBy}
        {sectionTitle}
        {queryFailure}
        {stateLine}
        {billedUsage}
        bind:tables
        bind:selection />
    </div>
  </div>
</RoutePage>

<style>
/* 热力格、图例与圆环共用色阶。只混入无彩色，避免表面色改变品牌色相。 */
:global(.usage-workspace.route-page) {
  --usage-mid: color-mix(in oklch, var(--brand) 68%, #fff);
  --usage-soft: color-mix(in oklch, var(--brand) 42%, #fff);
  --activity-low: color-mix(in oklch, var(--brand) 22%, #fff);
  --activity-high: color-mix(in oklch, var(--brand) 86%, #141414);
  --activity-edge-empty: color-mix(in oklch, var(--foreground) 8%, transparent);
  --activity-edge-active: color-mix(in oklch, var(--foreground) 10%, transparent);
  gap: 1.625rem;
}
:global(:root.dark .usage-workspace.route-page) {
  --usage-mid: color-mix(in oklch, var(--brand) 70%, #1a1a1a);
  --usage-soft: color-mix(in oklch, var(--brand) 44%, #1a1a1a);
  --activity-low: color-mix(in oklch, var(--brand) 24%, #1a1a1a);
  --activity-high: color-mix(in oklch, var(--brand) 86%, #f5f5f5);
}
:global(.usage-workspace .route-page-header) {
  flex-wrap: wrap;
  row-gap: 1rem;
}
:global(.usage-workspace .route-page-header > *) {
  max-width: 100%;
}
:global(.usage-workspace .range-label) {
  white-space: normal;
  overflow-wrap: anywhere;
}
@container route-page (width >= 48rem) {
  :global(.usage-workspace .route-page-header) {
    align-items: center;
  }
}
.usage-report {
  display: grid;
  grid-template-columns: minmax(0, 1fr);
  gap: 1.5rem;
}
.usage-report :global(.route-metric-strip) {
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 1rem 0.75rem;
}
.usage-report :global(.route-metric-strip__item) {
  display: grid;
  grid-template-rows: subgrid;
  grid-row: span 2;
  row-gap: 0;
}
.usage-report :global(.route-metric-strip__item .font-technical) {
  font-size: clamp(1.125rem, 1rem + 0.35cqi, 1.3125rem);
}
@container route-page (39rem <= width < 80rem) {
  .usage-report :global(.route-metric-strip) {
    grid-template-columns: repeat(4, minmax(0, 1fr));
  }
  .usage-report :global(.route-metric-strip:has(> :nth-child(9):last-child)) {
    grid-template-columns: repeat(3, minmax(0, 1fr));
  }
}
@container route-page (width >= 80rem) {
  .usage-report :global(.route-metric-strip) {
    grid-template-columns: repeat(auto-fit, minmax(7.75rem, 1fr));
  }
}
.report-band,
.usage-report > section {
  border-block-start: 1px solid var(--border);
  padding-block-start: 1.375rem;
}
.report-band {
  display: grid;
  gap: 1.25rem clamp(1.5rem, 3cqi, 3rem);
}
.trends {
  grid-template-columns: minmax(0, 1fr);
  border-block-start: 0;
  padding-block-start: 0;
}
.trends .route-section-header {
  row-gap: 0.375rem;
}
@container route-page (width >= 80rem) {
  .trends {
    grid-template-columns: repeat(2, minmax(0, 1fr));
    row-gap: 0;
  }
  .trends > section {
    display: grid;
    grid-template-rows: subgrid;
    grid-row: span 2;
  }
}
h2 {
  scroll-margin-block-start: 1rem;
  font-size: 1rem;
  font-weight: 600;
}
.usage-report :global([data-slot='data-table-viewport']) {
  border: 0;
}
/* 数值列按内容取宽，排序按钮不再叠加单元格的水平内边距，余量留给名称列。 */
.usage-report :global(th button) {
  padding-inline: 0.125rem;
  gap: 0.25rem;
}
@container data-table (width <= 65rem) {
  .usage-report :global(:is(th, td)) {
    padding-inline: 0.3125rem;
  }
  .usage-report :global(:is(th, td):first-child) {
    padding-inline-start: 0.625rem;
  }
  .usage-report :global(:is(th, td):last-child) {
    padding-inline-end: 0.625rem;
  }
}
@container data-table (width < 76rem) {
  .usage-report :global(th) {
    white-space: normal;
  }
  .usage-report :global(th button) {
    min-width: min-content;
    height: auto;
    flex-shrink: 1;
    font-size: 0.75rem;
    line-height: 1.4;
    text-align: inherit;
    white-space: normal;
    word-break: keep-all;
  }
}
</style>
