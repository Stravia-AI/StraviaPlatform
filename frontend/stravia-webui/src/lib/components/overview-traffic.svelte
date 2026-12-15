<script lang="ts">
import { resolve } from '$app/paths'
import ArrowUpRightIcon from '@lucide/svelte/icons/arrow-up-right'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { formatCompactCount, formatDuration, formatNumber, formatPercent } from '#lib/format.js'
import { formatLowerBoundMoney, hasMoneyRecords } from '#lib/money.js'
import * as m from '#lib/paraglide/messages.js'
import { buildActivityGrid, buildAvailabilitySummary } from '#lib/stats-chart.js'
import type { StatsOverview, StatsSeries, StatsWindow } from '#lib/types.js'
import RequestFailure from './request-failure.svelte'
import TokenActivityGrid from './token-activity-grid.svelte'
import { Skeleton } from './ui/skeleton/index.js'

interface Reading<T> {
  data: T | undefined
  error: unknown
  isPending: boolean
  isFetching: boolean
  refetch: () => unknown
}

let {
  scope,
  overview,
  series,
  range,
  href,
}: {
  scope: 'global' | 'project'
  overview: Reading<StatsOverview>
  series: Reading<StatsSeries[]>
  range: StatsWindow
  href: string
} = $props()

const totals = $derived(overview.error ? undefined : overview.data)
const money = $derived(scope === 'global' ? totals?.actual_cost : totals?.billing)
let width = $state(0)
const activity = $derived.by(() => {
  const rows = series.data
  if (!rows?.length || !rows.some((row) => row.request_count > 0 || row.total_input_tokens || row.total_output_tokens))
    return
  return buildActivityGrid(rows, {
    startMs: range.start_at,
    endMs: range.end_at,
    bucketMs: rows[0].bucket_ms ?? 3600000,
    rowCount: 1,
  })
})
</script>

{#snippet failure(query: Reading<unknown>)}
  <RequestFailure
    title={m.common_unavailable()}
    message={localizeBackendErrorMessage(query.error)}
    retry={() => query.refetch()}
    retrying={query.isFetching} />
{/snippet}

{#snippet reading(label: string, value: string)}
  <div class="flex min-w-0 flex-col justify-between gap-1">
    <dt class="text-sm font-medium text-muted-foreground">{label}</dt>
    <dd
      class="font-technical text-lg leading-tight font-medium tabular-nums wrap-anywhere @min-[36rem]/route-page:text-xl">
      {value}
    </dd>
  </div>
{/snippet}

<section class="route-section overview-traffic" aria-label={m.common_usage_summary()}>
  <div class="col-span-full flex flex-wrap items-center justify-between gap-2">
    <h2 class="route-section-title">{m.stats_last_24h()}</h2>
    <a href={resolve(href)} class="inline-flex items-center gap-1 text-sm text-primary hover:underline">
      {m.app_shell_nav_usage()}<ArrowUpRightIcon class="size-4" />
    </a>
  </div>
  {#if overview.error}
    {@render failure(overview)}
  {:else if totals?.total_requests === 0 && !hasMoneyRecords(money)}
    <p class="border-t py-3 text-sm text-muted-foreground">{m.stats_send_first_request()}</p>
  {:else if totals}
    <dl class="grid min-w-0 grid-cols-2 gap-4 @min-[38rem]/route-page:grid-cols-4">
      {@render reading(m.common_total_requests(), formatNumber(totals.total_requests))}
      {@render reading(m.stats_final_success_rate(), formatPercent(buildAvailabilitySummary(totals).final))}
      {@render reading(m.overview_avg_first_token(), formatDuration(totals.avg_first_token_ms))}
      {@render reading(
        scope === 'global' ? m.cost_total() : m.stats_billed_usage(),
        hasMoneyRecords(money) ? formatLowerBoundMoney(money, totals.currency) : '—',
      )}
    </dl>
  {:else}
    <Skeleton class="h-28 @min-[38rem]/route-page:h-14" />
  {/if}
  {#if series.error || series.isPending || activity || totals?.total_requests !== 0}
    <section class="overview-activity" aria-label={m.stats_token_activity()}>
      {#if totals}
        <div class="mb-2 flex flex-wrap gap-x-6 gap-y-1 text-sm text-muted-foreground">
          <span>
            {m.stats_input_tokens()}
            <span class="font-technical font-medium text-foreground tabular-nums">
              {formatCompactCount(totals.total_input_tokens)}
            </span>
          </span>
          <span>
            {m.stats_output_tokens()}
            <span class="font-technical font-medium text-foreground tabular-nums">
              {formatCompactCount(totals.total_output_tokens)}
            </span>
          </span>
        </div>
      {/if}
      {#if series.error}
        {@render failure(series)}
      {:else if series.isPending}
        <Skeleton class="h-8" />
      {:else if activity}
        <div class="min-w-0" bind:clientWidth={width}>
          <TokenActivityGrid
            model={activity}
            cellPx={Math.max(2, Math.min(22, Math.floor((width + 4) / activity.colCount) - 4))} />
        </div>
      {:else}
        <p class="text-xs text-muted-foreground">{m.stats_no_token_data()}</p>
      {/if}
    </section>
  {/if}
</section>
