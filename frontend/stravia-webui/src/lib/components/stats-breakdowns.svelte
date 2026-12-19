<script lang="ts">
import type { Snippet } from 'svelte'
import { keyLabeler } from '#lib/key-label.js'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import * as m from '#lib/paraglide/messages.js'
import { renderSnippet, type SortingState } from '@tanstack/svelte-table'
import { getDataTableLabels } from '#lib/data-table-labels.js'
import {
  formatCompactCount,
  formatCompactLogTime,
  formatDuration,
  formatLogTime,
  formatPercent,
  formatTps,
} from '#lib/format.js'
import {
  detectPhysicalMetricsVisibility,
  formatAudioDuration,
  formatCharCount,
  formatImageCount,
  formatPhysicalMetricsSummary,
} from '#lib/physical-metrics.js'
import { formatMoney, hasMoneyRecords } from '#lib/money.js'
import { tokenTotal, totalInputTokens } from '#lib/stats-chart.js'
import { STATS_TOP_N, sortStatsRows, visibleStatsRows, type StatsSortValue } from '#lib/stats-table.js'
import { workerStatsSubtext, shouldShowWorkersStatsSection, type StatsSelectionState } from '#lib/stats-workers.js'
import type {
  ApiKeyStats,
  ProjectStats,
  ModelStats,
  ProviderStats,
  StatsModelGroupBy,
  WorkerStats,
} from '#lib/types.js'
import type { WorkerSummaryView } from '#lib/types/worker.js'
import { Button } from '#lib/components/ui/button/index.js'
import { DataTable, createDataTableColumnHelper, type DataTableCell } from '#lib/components/ui/data-table/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import StatsDimension from './stats-dimension.svelte'
import type { createStatsQueries } from '#lib/stats-queries.svelte.js'
import type { StatsTableView, StatsUsageTab } from '#lib/stats-view.js'

let {
  queries,
  selection = $bindable(),
  tables = $bindable(),
  projectScoped,
  modelGroupBy,
  billedUsage,
  sectionTitle,
  stateLine,
  queryFailure,
}: {
  queries: ReturnType<typeof createStatsQueries>
  selection: StatsSelectionState
  tables: StatsTableView
  projectScoped: boolean
  modelGroupBy: StatsModelGroupBy
  billedUsage: (row: ApiKeyStats | ProjectStats) => string
  sectionTitle: Snippet<[string, string, string?]>
  stateLine: Snippet<[string]>
  queryFailure: Snippet<[unknown, () => unknown, boolean]>
} = $props()
const {
  providersQuery,
  projectsStatsQuery,
  apiKeysQuery,
  workersStatsQuery,
  workersListQuery,
  workersEnabled,
  keyProjectId,
} = $derived(queries)
const filtered = $derived(queries.statsFilter != null)
const overview = $derived(queries.overviewQuery.data)
const modelStats = $derived(queries.modelsQuery.data ?? [])
const activeUsageTab = $derived<StatsUsageTab>(projectScoped ? 'api-keys' : tables.usageTab)
const usageTabOptions = $derived<readonly SegmentedControlOption<StatsUsageTab>[]>([
  { value: 'api-keys', label: m.app_shell_nav_api_keys() },
  { value: 'projects', label: m.app_shell_nav_projects() },
])
const usageSectionTitleId = $derived(activeUsageTab === 'projects' ? 'analytics-project-title' : 'analytics-key-title')
const providerStats = $derived(providersQuery.data ?? [])
const apiKeyStats = $derived(apiKeysQuery.data ?? [])
const projectStats = $derived(projectsStatsQuery.data ?? [])
const registeredWorkers = $derived(workersEnabled ? (workersListQuery.data ?? []) : [])
const registeredWorkersById = $derived(
  new Map<string, WorkerSummaryView>(registeredWorkers.map((worker) => [worker.id, worker])),
)
const workerStats = $derived(workersEnabled ? (workersStatsQuery.data ?? []) : [])
const showWorkersSection = $derived(
  workersEnabled &&
    (workersStatsQuery.isError || shouldShowWorkersStatsSection(registeredWorkers.length, workerStats.length)),
)
const tableLabels = $derived(getDataTableLabels())
const providerSelectable = (provider: ProviderStats): boolean =>
  provider.provider_id != null && provider.provider_id !== ''
const workerSelectable = (worker: WorkerStats): boolean => worker.worker_id != null && worker.worker_id !== ''
function providerLabel(provider: ProviderStats): string {
  return `${provider.provider || provider.provider_id || '—'}${provider.deleted ? ` · ${m.stats_deleted_resource()}` : ''}`
}
const keyLabel = $derived(
  keyLabeler(
    apiKeyStats,
    (key) => key.api_key_name,
    (key) => key.api_key_id,
  ),
)
function apiKeyLabel(apiKey: ApiKeyStats): string {
  const label = keyLabel(apiKey)
  const ownership = apiKey.owner_user_id ? m.api_key_ownership_personal() : m.api_key_ownership_shared()
  return [label, apiKey.api_key_id && ownership, apiKey.deleted && m.stats_deleted_resource()]
    .filter(Boolean)
    .join(' · ')
}
function projectLabel(project: ProjectStats): string {
  return `${project.project_name || project.project_id}${project.deleted ? ` · ${m.stats_deleted_resource()}` : ''}`
}
function workerLabel(worker: WorkerStats): string {
  return `${worker.worker_name || worker.worker_id || '—'}${worker.deleted ? ` · ${m.stats_deleted_resource()}` : ''}`
}
function modelLabel(item: ModelStats): string {
  return `${item.model || item.model_id || '—'}${item.deleted ? ` · ${m.stats_deleted_resource()}` : ''}`
}
let modelMediaSorting = $state.raw<SortingState>([])
let showAllPhysicalModels = $state(false)
// 上游错误率按该供应商自身的尝试计；没有上游请求时保持未知（“—”），不补成 0%。
function upstreamErrorRate(provider: ProviderStats | WorkerStats): number | null {
  return provider.upstream_request_count > 0 ? provider.upstream_error_count / provider.upstream_request_count : null
}

function formatUpstreamErrorRate(provider: ProviderStats | WorkerStats): string {
  const rate = upstreamErrorRate(provider)
  return rate == null ? '—' : formatPercent(rate)
}
function workerCostAmount(worker: WorkerStats): WorkerStats['allocated_cost'] {
  return worker.allocated_cost ?? worker.cost
}

function formatWorkerCost(worker: WorkerStats): string {
  const amount = workerCostAmount(worker)
  return hasMoneyRecords(amount) ? formatMoney(amount, worker.currency) : '—'
}
type SortValues<T> = Record<string, (row: T) => StatsSortValue>
const providerSortValues: SortValues<ProviderStats> = {
  provider: providerLabel,
  upstream_request_count: (provider) => provider.upstream_request_count,
  upstream_error_count: (provider) => provider.upstream_error_count,
  errorRate: upstreamErrorRate,
  avg_output_tps: (provider) => provider.avg_output_tps,
  allocated_cost: (provider) => (provider.allocated_cost ? Number(provider.allocated_cost.amount) : null),
}
const workerSortValues: SortValues<WorkerStats> = {
  worker: workerLabel,
  upstream_request_count: (worker) => worker.upstream_request_count,
  upstream_error_count: (worker) => worker.upstream_error_count,
  avg_duration_ms: (worker) => worker.avg_duration_ms,
  image_count: (worker) => worker.image_count,
  input_characters: (worker) => worker.input_characters,
  audio_duration_ms: (worker) => worker.audio_duration_ms,
  allocated_cost: (worker) => {
    const amount = workerCostAmount(worker)
    return hasMoneyRecords(amount) ? Number(amount.amount) : null
  },
}
const workerPhysicalVisibility = $derived(detectPhysicalMetricsVisibility(workerStats))
// 物理指标仅在未筛选的路由模型统计中返回；筛选或切换底层模型聚合时不展示该表，避免占位数据闪现。
const physicalModelStats = $derived(
  filtered || modelGroupBy !== 'route' ? [] : modelStats.filter((item) => detectPhysicalMetricsVisibility([item]).any),
)
const modelPhysicalVisibility = $derived(detectPhysicalMetricsVisibility(physicalModelStats))
const physicalModelRows = $derived(
  sortStatsRows(physicalModelStats, modelMediaSorting, {
    model: modelLabel,
    request_count: (item) => item.request_count,
    image_count: (item) => item.image_count ?? 0,
    input_characters: (item) => item.input_characters ?? 0,
    audio_duration_ms: (item) => item.audio_duration_ms ?? 0,
    avg_duration_ms: (item) => item.avg_duration_ms,
    cost: (item) => (hasMoneyRecords(item.cost) ? Number(item.cost.amount) : null),
  }),
)
const visiblePhysicalModels = $derived(visibleStatsRows(physicalModelRows, showAllPhysicalModels))
// 零个上游错误保持中性色；只有真实错误才使用 destructive。
function providerCellClass(cell: DataTableCell<ProviderStats>): string | undefined {
  const provider = cell.row.original
  if (cell.column.id === 'upstream_error_count' && provider.upstream_error_count > 0) return 'text-destructive'
  return undefined
}
function workerCellClass(cell: DataTableCell<WorkerStats>): string | undefined {
  if (cell.column.id === 'upstream_error_count' && cell.row.original.upstream_error_count > 0) return 'text-destructive'
  return undefined
}
const providerStatsColumnHelper = createDataTableColumnHelper<ProviderStats>()
const providerStatsColumns = providerStatsColumnHelper.columns([
  providerStatsColumnHelper.accessor(providerLabel, {
    id: 'provider',
    header: () => m.common_model_service(),
    meta: { label: () => m.common_model_service(), headerClass: 'w-full', cellClass: 'font-medium' },
  }),
  providerStatsColumnHelper.accessor('upstream_request_count', {
    header: () => m.common_request_count_label(),
    cell: (context) => formatCompactCount(context.getValue()),
    meta: { label: () => m.common_request_count_label(), align: 'end', cellClass: 'font-technical tabular-nums' },
  }),
  providerStatsColumnHelper.accessor('upstream_error_count', {
    header: () => m.stats_error_count(),
    meta: { label: () => m.stats_error_count(), align: 'end', cellClass: 'font-technical tabular-nums' },
  }),
  providerStatsColumnHelper.accessor(formatUpstreamErrorRate, {
    id: 'errorRate',
    header: () => m.stats_error_rate(),
    cell: (context) => context.getValue(),
    meta: { label: () => m.stats_error_rate(), align: 'end', cellClass: 'font-technical tabular-nums' },
  }),
  providerStatsColumnHelper.accessor('avg_output_tps', {
    header: () => m.stats_output_speed(),
    cell: (context) => formatTps(context.getValue()),
    meta: { label: () => m.stats_output_speed(), align: 'end', cellClass: 'font-technical tabular-nums' },
  }),
  providerStatsColumnHelper.accessor((provider) => formatMoney(provider.allocated_cost, provider.currency), {
    id: 'allocated_cost',
    header: () => m.cost_provider(),
    cell: (context) => context.getValue(),
    meta: { label: () => m.cost_provider(), align: 'end', cellClass: 'font-technical tabular-nums' },
  }),
])

type UsageRow = ApiKeyStats | ProjectStats
function usageLabel(row: UsageRow): string {
  return 'project_id' in row ? projectLabel(row) : apiKeyLabel(row)
}
function usageId(row: UsageRow): string {
  return 'project_id' in row ? row.project_id : row.api_key_id
}
const usageSortValues: SortValues<UsageRow> = {
  apiKey: usageLabel,
  project: usageLabel,
  request_count: (row) => row.request_count,
  total_input_tokens: totalInputTokens,
  total_output_tokens: (row) => row.total_output_tokens,
  total_tokens: tokenTotal,
  cache_read_tokens: (row) => row.cache_read_tokens,
  cache_write_tokens: (row) => row.cache_write_tokens,
  billing: (row) => (hasMoneyRecords(row.billing) ? Number(row.billing.amount) : null),
  last_used_at: (row) => row.last_used_at,
}
const projects = $derived(activeUsageTab === 'projects')
const usageTitle = $derived(projects ? m.stats_project_usage() : m.stats_api_key_usage())
const usageQuery = $derived(projects ? projectsStatsQuery : apiKeysQuery)
const usageStats = $derived(projects ? projectStats : apiKeyStats)
const incomplete = $derived(
  !projects &&
    keyProjectId !== undefined &&
    overview &&
    apiKeyStats.reduce((total, key) => total + key.request_count, 0) < overview.total_requests,
)
const usageColumn = $derived(projects ? m.common_project() : m.common_api_key())
const usageHelper = createDataTableColumnHelper<UsageRow>()
const usageColumns = $derived(
  usageHelper.columns([
    usageHelper.accessor(usageLabel, {
      id: projects ? 'project' : 'apiKey',
      header: () => usageColumn,
      meta: {
        label: () => usageColumn,
        headerClass: 'w-full',
        cellClass: 'font-medium whitespace-normal wrap-anywhere',
      },
    }),
    usageHelper.accessor('request_count', {
      header: () => m.common_request_count_label(),
      cell: (context) => formatCompactCount(context.getValue()),
      meta: { label: () => m.common_request_count_label(), align: 'end', cellClass: 'font-technical tabular-nums' },
    }),
    usageHelper.accessor(totalInputTokens, {
      id: 'total_input_tokens',
      header: () => m.stats_total_input(),
      cell: (context) => formatCompactCount(context.getValue()),
      meta: { label: () => m.stats_total_input(), align: 'end', cellClass: 'font-technical tabular-nums' },
    }),
    usageHelper.accessor('total_output_tokens', {
      header: () => m.stats_output(),
      cell: (context) => formatCompactCount(context.getValue()),
      meta: { label: () => m.stats_output_tokens(), align: 'end', cellClass: 'font-technical tabular-nums' },
    }),
    usageHelper.accessor(tokenTotal, {
      id: 'total_tokens',
      header: () => m.stats_total_tokens(),
      cell: (context) => formatCompactCount(context.getValue()),
      meta: { label: () => m.stats_total_tokens(), align: 'end', cellClass: 'font-technical tabular-nums' },
    }),
    usageHelper.accessor('cache_read_tokens', {
      header: () => m.stats_cache_read(),
      cell: (context) => formatCompactCount(context.getValue()),
      meta: { label: () => m.stats_cache_read_tokens(), align: 'end', cellClass: 'font-technical tabular-nums' },
    }),
    usageHelper.accessor('cache_write_tokens', {
      header: () => m.stats_cache_write(),
      cell: (context) => formatCompactCount(context.getValue()),
      meta: { label: () => m.stats_cache_write_tokens(), align: 'end', cellClass: 'font-technical tabular-nums' },
    }),
    usageHelper.accessor('billing', {
      header: () => m.stats_billed_usage(),
      cell: (context) => billedUsage(context.row.original),
      meta: { label: () => m.stats_billed_usage(), align: 'end', cellClass: 'font-technical tabular-nums' },
    }),
    usageHelper.accessor('last_used_at', {
      header: () => m.stats_last_used(),
      cell: (context) => renderSnippet(lastUsedCell, context.getValue()),
      meta: {
        label: () => m.stats_last_used(),
        align: 'end',
        cellClass: 'font-technical text-xs text-muted-foreground tabular-nums whitespace-nowrap',
      },
    }),
  ]),
)
const workerStatsColumnHelper = createDataTableColumnHelper<WorkerStats>()
const workerStatsColumns = $derived(
  workerStatsColumnHelper.columns([
    workerStatsColumnHelper.accessor(workerLabel, {
      id: 'worker',
      header: () => m.stats_worker(),
      cell: ({ row }) => renderSnippet(workerIdentityCell, row.original),
      meta: { label: () => m.stats_worker(), headerClass: 'w-full', cellClass: 'font-medium' },
    }),
    workerStatsColumnHelper.accessor('upstream_request_count', {
      header: () => m.common_request_count_label(),
      cell: (context) => formatCompactCount(context.getValue()),
      meta: { label: () => m.common_request_count_label(), align: 'end', cellClass: 'font-technical tabular-nums' },
    }),
    workerStatsColumnHelper.accessor('upstream_error_count', {
      header: () => m.stats_error_count(),
      meta: { label: () => m.stats_error_count(), align: 'end', cellClass: 'font-technical tabular-nums' },
    }),
    workerStatsColumnHelper.accessor('avg_duration_ms', {
      header: () => m.common_avg_latency(),
      cell: (context) => formatDuration(context.getValue()),
      meta: { label: () => m.common_avg_latency(), align: 'end', cellClass: 'font-technical tabular-nums' },
    }),
    ...(workerPhysicalVisibility.images
      ? [
          workerStatsColumnHelper.accessor('image_count', {
            header: () => m.stats_images(),
            cell: (context) => formatImageCount(context.getValue()),
            meta: { label: () => m.stats_images(), align: 'end', cellClass: 'font-technical tabular-nums' },
          }),
        ]
      : []),
    ...(workerPhysicalVisibility.inputCharacters
      ? [
          workerStatsColumnHelper.accessor('input_characters', {
            header: () => m.stats_input_characters(),
            cell: (context) => formatCharCount(context.getValue()),
            meta: { label: () => m.stats_input_characters(), align: 'end', cellClass: 'font-technical tabular-nums' },
          }),
        ]
      : []),
    ...(workerPhysicalVisibility.audioDuration
      ? [
          workerStatsColumnHelper.accessor('audio_duration_ms', {
            header: () => m.stats_audio_duration(),
            cell: (context) => formatAudioDuration(context.getValue()),
            meta: { label: () => m.stats_audio_duration(), align: 'end', cellClass: 'font-technical tabular-nums' },
          }),
        ]
      : []),
    workerStatsColumnHelper.accessor(formatWorkerCost, {
      id: 'allocated_cost',
      header: () => m.stats_worker_cost(),
      cell: (context) => context.getValue(),
      meta: { label: () => m.stats_worker_cost(), align: 'end', cellClass: 'font-technical tabular-nums' },
    }),
  ]),
)
const modelMediaColumnHelper = createDataTableColumnHelper<ModelStats>()
const modelMediaColumns = $derived(
  modelMediaColumnHelper.columns([
    modelMediaColumnHelper.accessor(modelLabel, {
      id: 'model',
      header: () => m.common_model(),
      meta: { label: () => m.common_model(), headerClass: 'w-full', cellClass: 'font-technical font-medium' },
    }),
    modelMediaColumnHelper.accessor('request_count', {
      header: () => m.common_request_count_label(),
      cell: (context) => formatCompactCount(context.getValue()),
      meta: { label: () => m.common_request_count_label(), align: 'end', cellClass: 'font-technical tabular-nums' },
    }),
    ...(modelPhysicalVisibility.images
      ? [
          modelMediaColumnHelper.accessor((item) => item.image_count ?? 0, {
            id: 'image_count',
            header: () => m.stats_images(),
            cell: (context) => formatImageCount(context.getValue()),
            meta: { label: () => m.stats_images(), align: 'end', cellClass: 'font-technical tabular-nums' },
          }),
        ]
      : []),
    ...(modelPhysicalVisibility.inputCharacters
      ? [
          modelMediaColumnHelper.accessor((item) => item.input_characters ?? 0, {
            id: 'input_characters',
            header: () => m.stats_input_characters(),
            cell: (context) => formatCharCount(context.getValue()),
            meta: { label: () => m.stats_input_characters(), align: 'end', cellClass: 'font-technical tabular-nums' },
          }),
        ]
      : []),
    ...(modelPhysicalVisibility.audioDuration
      ? [
          modelMediaColumnHelper.accessor((item) => item.audio_duration_ms ?? 0, {
            id: 'audio_duration_ms',
            header: () => m.stats_audio_duration(),
            cell: (context) => formatAudioDuration(context.getValue()),
            meta: { label: () => m.stats_audio_duration(), align: 'end', cellClass: 'font-technical tabular-nums' },
          }),
        ]
      : []),
    modelMediaColumnHelper.accessor('avg_duration_ms', {
      header: () => m.common_avg_latency(),
      cell: (context) => formatDuration(context.getValue()),
      meta: { label: () => m.common_avg_latency(), align: 'end', cellClass: 'font-technical tabular-nums' },
    }),
    modelMediaColumnHelper.accessor(
      (item) => (hasMoneyRecords(item.cost) ? formatMoney(item.cost, item.currency) : '—'),
      {
        id: 'cost',
        header: () => m.stats_worker_cost(),
        cell: (context) => context.getValue(),
        meta: { label: () => m.stats_worker_cost(), align: 'end', cellClass: 'font-technical tabular-nums' },
      },
    ),
  ]),
)
function getProviderStatsRowId(provider: ProviderStats): string {
  // Unattributed rows are display-only. Their labels must never alias a real filter ID.
  return provider.provider_id || `\0${provider.provider}`
}
function getWorkerStatsRowId(worker: WorkerStats): string {
  return worker.worker_id || `\0${worker.worker_name}`
}

function getModelMediaRowId(item: ModelStats): string {
  return item.model_id ?? item.model
}
</script>

{#snippet comparisonScope(projectKeys = false)}
  {#if filtered && !projectScoped}
    <span class="text-xs text-muted-foreground">
      {projectKeys ? m.stats_project_keys() : m.stats_window_comparison()}
    </span>
  {/if}
{/snippet}

{#snippet lastUsedCell(value: number | string | null | undefined)}
  <span title={value != null ? formatLogTime(value) : undefined}>{formatCompactLogTime(value)}</span>
{/snippet}

{#snippet workerIdentityCell(worker: WorkerStats)}
  {@const subtext = workerStatsSubtext(worker, worker.worker_id ? registeredWorkersById.get(worker.worker_id) : null)}
  <div class="min-w-0 max-w-44">
    <p class="font-medium wrap-anywhere" title={workerLabel(worker)}>{workerLabel(worker)}</p>
    {#if subtext}
      <p class="font-technical text-xs text-muted-foreground wrap-anywhere" title={subtext}>{subtext}</p>
    {/if}
  </div>
{/snippet}
{#snippet topRange(total: number, showAll: boolean, toggle: () => void)}
  {#if total > STATS_TOP_N}
    <div class="flex max-w-full min-w-0 flex-wrap items-center gap-x-3 gap-y-1">
      {#if !showAll}
        <span class="font-technical text-xs text-muted-foreground tabular-nums">
          {m.stats_top_range({ count: STATS_TOP_N, total })}
        </span>
      {/if}
      <Button type="button" variant="ghost" size="sm" onclick={toggle}>
        {showAll ? m.stats_show_top({ count: STATS_TOP_N }) : m.stats_view_all({ total })}
      </Button>
    </div>
  {/if}
{/snippet}
{#if !projectScoped}
  <div class="stats-supply-column">
    <section class="route-section" aria-labelledby="analytics-provider-title">
      <div class="route-section-header min-h-7 items-center gap-x-3 gap-y-2">
        <div class="flex min-w-0 flex-1 flex-wrap items-center gap-x-2.5 gap-y-1">
          {@render sectionTitle('analytics-provider-title', m.common_model_services(), m.cost_provider_help())}
          {@render comparisonScope()}
        </div>
        {@render topRange(
          providerStats.length,
          tables.showAllProviders,
          () => (tables.showAllProviders = !tables.showAllProviders),
        )}
      </div>
      {#if providersQuery.error && providersQuery.data === undefined}
        {@render queryFailure(providersQuery.error, providersQuery.refetch, providersQuery.isFetching)}
      {:else if providersQuery.isPending}<Skeleton class="h-40" />
      {:else if providerStats.length === 0}
        {@render stateLine(m.stats_no_model_service_traffic())}
      {:else}
        <StatsDimension
          dimension="providers"
          rows={providerStats}
          columns={providerStatsColumns}
          ariaLabel={m.common_model_services()}
          getRowId={getProviderStatsRowId}
          rowSelectable={providerSelectable}
          cellClass={providerCellClass}
          sortValues={providerSortValues}
          bind:sorting={tables.providerSorting}
          showAll={tables.showAllProviders}
          bind:selection>
          {#snippet mobile(provider: ProviderStats)}
            <div class="min-w-0">
              <p class="font-medium wrap-anywhere">{providerLabel(provider)}</p>
              <p class="font-technical mt-1 text-xs text-muted-foreground">
                {formatTps(provider.avg_output_tps)} ·
                <span class={provider.upstream_error_count > 0 ? 'text-destructive' : undefined}>
                  {provider.upstream_error_count}
                  {m.stats_errors()}
                </span>
                · {formatUpstreamErrorRate(provider)}
              </p>
              <p class="font-technical mt-1 text-xs text-muted-foreground">
                {m.cost_provider()}: {formatMoney(provider.allocated_cost, provider.currency)}
              </p>
            </div>
            <p class="font-technical tabular-nums">{formatCompactCount(provider.upstream_request_count)}</p>
          {/snippet}
        </StatsDimension>
      {/if}
    </section>

    {#if showWorkersSection}
      <section
        class="route-section stats-sub-section"
        aria-labelledby="analytics-worker-title"
        data-stats-workers-section="">
        <div class="route-section-header min-h-7 items-center gap-x-3 gap-y-2">
          <div class="flex min-w-0 flex-1 flex-wrap items-center gap-x-2.5 gap-y-1">
            {@render sectionTitle('analytics-worker-title', m.stats_workers(), m.stats_workers_help())}
            {@render comparisonScope()}
          </div>
          {@render topRange(
            workerStats.length,
            tables.showAllWorkers,
            () => (tables.showAllWorkers = !tables.showAllWorkers),
          )}
        </div>
        {#if workersStatsQuery.error && workersStatsQuery.data === undefined}
          {@render queryFailure(workersStatsQuery.error, workersStatsQuery.refetch, workersStatsQuery.isFetching)}
        {:else if workersStatsQuery.isPending}<Skeleton class="h-40" />
        {:else if workerStats.length === 0}
          {@render stateLine(m.stats_no_worker_traffic())}
        {:else}
          <StatsDimension
            dimension="workers"
            rows={workerStats}
            columns={workerStatsColumns}
            ariaLabel={m.stats_workers()}
            getRowId={getWorkerStatsRowId}
            rowSelectable={workerSelectable}
            cellClass={workerCellClass}
            sortValues={workerSortValues}
            bind:sorting={tables.workerSorting}
            showAll={tables.showAllWorkers}
            bind:selection>
            {#snippet mobile(worker: WorkerStats)}
              {@const physicalSummary = formatPhysicalMetricsSummary(worker)}
              <div class="min-w-0">
                {@render workerIdentityCell(worker)}
                <p class="font-technical mt-1 text-xs text-muted-foreground tabular-nums">
                  {formatDuration(worker.avg_duration_ms)} ·
                  <span class={worker.upstream_error_count > 0 ? 'text-destructive' : undefined}>
                    {worker.upstream_error_count}
                    {m.stats_errors()}
                  </span>
                  · {formatUpstreamErrorRate(worker)}
                </p>
                {#if physicalSummary}
                  <p class="font-technical mt-1 text-xs text-muted-foreground tabular-nums">
                    {physicalSummary}
                  </p>
                {/if}
                <p class="font-technical mt-1 text-xs text-muted-foreground tabular-nums">
                  {m.stats_worker_cost()}: {formatWorkerCost(worker)}
                </p>
              </div>
              <p class="font-technical tabular-nums">{formatCompactCount(worker.upstream_request_count)}</p>
            {/snippet}
          </StatsDimension>
        {/if}
      </section>
    {/if}

    {#if !filtered && modelGroupBy === 'route' && physicalModelStats.length > 0}
      <section
        class="route-section stats-sub-section"
        aria-labelledby="analytics-model-media-title"
        data-stats-model-media-section="">
        <div class="route-section-header min-h-7 items-center gap-x-3 gap-y-2">
          {@render sectionTitle('analytics-model-media-title', m.stats_model_media_usage())}
          {@render topRange(
            physicalModelStats.length,
            showAllPhysicalModels,
            () => (showAllPhysicalModels = !showAllPhysicalModels),
          )}
        </div>
        <div class="route-desktop-table">
          <DataTable
            data={visiblePhysicalModels}
            columns={modelMediaColumns}
            labels={tableLabels}
            getRowId={getModelMediaRowId}
            ariaLabel={m.stats_model_media_usage()}
            manualSorting
            bind:sorting={modelMediaSorting} />
        </div>
        <div class="route-mobile-list">
          {#each visiblePhysicalModels as item (item.model_id ?? item.model)}{@const physicalSummary =
              formatPhysicalMetricsSummary(item)}
            <div class="route-mobile-row">
              <div class="min-w-0">
                <p class="font-technical font-medium wrap-anywhere">{modelLabel(item)}</p>
                {#if physicalSummary}
                  <p class="font-technical mt-1 text-xs text-muted-foreground tabular-nums">{physicalSummary}</p>
                {/if}
                <p class="font-technical mt-1 text-xs text-muted-foreground tabular-nums">
                  {formatDuration(item.avg_duration_ms)} · {m.stats_worker_cost()}:
                  {hasMoneyRecords(item.cost) ? formatMoney(item.cost, item.currency) : '—'}
                </p>
              </div>
              <p class="font-technical tabular-nums">{formatCompactCount(item.request_count)}</p>
            </div>{/each}
        </div>
      </section>
    {/if}
  </div>
{/if}

<section
  class={['route-section', projectScoped ? 'col-span-full' : 'stats-usage-section']}
  aria-labelledby={usageSectionTitleId}>
  <div class="route-section-header min-h-7 items-center gap-x-3 gap-y-2">
    <div class="flex min-w-0 flex-1 flex-wrap items-center gap-x-2.5 gap-y-1">
      <h2 tabindex="-1" id={usageSectionTitleId} class="route-section-title">
        {usageTitle}
      </h2>
      {@render comparisonScope(activeUsageTab === 'api-keys' && keyProjectId !== undefined)}
    </div>
    <div class="flex max-w-full min-w-0 flex-wrap items-center gap-x-3 gap-y-1.5">
      {#if activeUsageTab === 'projects'}
        {@render topRange(
          projectStats.length,
          tables.showAllProjects,
          () => (tables.showAllProjects = !tables.showAllProjects),
        )}
      {:else}
        {@render topRange(
          apiKeyStats.length,
          tables.showAllApiKeys,
          () => (tables.showAllApiKeys = !tables.showAllApiKeys),
        )}
      {/if}
      {#if !projectScoped}
        <SegmentedControl
          options={usageTabOptions}
          value={tables.usageTab}
          onValueChange={(value: StatsUsageTab) => {
            tables.usageTab = value
          }}
          ariaLabel={m.stats_usage_group_by_label()}
          class="min-h-7 max-w-full shrink-0 **:data-[slot=segmented-control-item]:min-h-5.5 **:data-[slot=segmented-control-item]:px-2 **:data-[slot=segmented-control-item]:text-xs" />
      {/if}
    </div>
  </div>

  {#if usageQuery.error && usageQuery.data === undefined}
    {@render queryFailure(usageQuery.error, usageQuery.refetch, usageQuery.isFetching)}
  {:else if usageQuery.isPending}
    <Skeleton class="h-40" />
  {:else}
    {#if incomplete}
      {@render stateLine(m.stats_incomplete_key_usage())}
    {:else if usageStats.length === 0}
      {@render stateLine(projects ? m.stats_no_project_traffic() : m.stats_no_api_key_traffic())}
    {/if}
    {#if usageStats.length}
      {#key activeUsageTab}
        <StatsDimension
          dimension={projects ? 'projects' : 'apiKeys'}
          rows={usageStats}
          columns={usageColumns}
          ariaLabel={usageTitle}
          getRowId={usageId}
          rowSelectable={(row: UsageRow) => usageId(row) !== ''}
          readOnly={projectScoped}
          sortValues={usageSortValues}
          bind:sorting={
            () => (projects ? tables.projectSorting : tables.apiKeySorting),
            (next: SortingState) => {
              if (projects) tables.projectSorting = next
              else tables.apiKeySorting = next
            }
          }
          showAll={projects ? tables.showAllProjects : tables.showAllApiKeys}
          bind:selection>
          {#snippet mobile(row: UsageRow)}
            <div class="min-w-0">
              <p class="font-medium wrap-anywhere">{usageLabel(row)}</p>
              <p class="font-technical mt-1 text-xs text-muted-foreground">
                {m.stats_total_input()}
                {formatCompactCount(totalInputTokens(row))} · {m.stats_output()}
                {formatCompactCount(row.total_output_tokens)} · {m.stats_total_tokens()}
                {formatCompactCount(tokenTotal(row))} ·
                {m.observation_usage_cache_read()}
                {formatCompactCount(row.cache_read_tokens)} · {m.observation_usage_cache_write()}
                {formatCompactCount(row.cache_write_tokens)}
              </p>
              <p class="font-technical mt-1 text-xs text-muted-foreground">
                {@render lastUsedCell(row.last_used_at)}
                · {m.stats_billed_usage()}: {billedUsage(row)}
              </p>
            </div>
            <p class="font-technical tabular-nums">{formatCompactCount(row.request_count)}</p>
          {/snippet}
        </StatsDimension>
      {/key}
    {/if}
  {/if}
</section>

<style>
h2 {
  scroll-margin-block-start: 1rem;
  font-size: 1rem;
  font-weight: 600;
}
.stats-supply-column {
  display: flex;
  min-width: 0;
  flex-direction: column;
  gap: 1.5rem;
}
.stats-sub-section {
  border-block-start: 1px solid var(--border);
  padding-block-start: 1.375rem;
}
@container route-page (width < 80rem) {
  .stats-usage-section {
    border-block-start: 1px solid var(--border);
    padding-block-start: 1.375rem;
  }
}
.route-mobile-row {
  overflow-wrap: anywhere;
}
</style>
