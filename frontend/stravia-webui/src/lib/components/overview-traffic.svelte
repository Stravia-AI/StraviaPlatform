<script lang="ts">
import { resolve } from '$app/paths'
import ArrowUpRightIcon from '@lucide/svelte/icons/arrow-up-right'
import type { Snippet } from 'svelte'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { formatCompactCount, formatDuration, formatNumber, formatPercent } from '#lib/format.js'
import { formatLowerBoundMoney, hasMoneyRecords } from '#lib/money.js'
import * as m from '#lib/paraglide/messages.js'
import { buildAvailabilitySummary } from '#lib/stats-chart.js'
import type { StatsOverview, StatsSeries, StatsWindow } from '#lib/types.js'
import OverviewTrafficChart from './overview-traffic-chart.svelte'
import RequestFailure from './request-failure.svelte'
import { Skeleton } from './ui/skeleton/index.js'
import * as Tabs from './ui/tabs/index.js'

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
  children,
}: {
  scope: 'global' | 'project'
  overview: Reading<StatsOverview>
  series: Reading<StatsSeries[]>
  range: StatsWindow
  href: string
  children?: Snippet
} = $props()

const totals = $derived(overview.error ? undefined : overview.data)
const money = $derived(scope === 'global' ? totals?.actual_cost : totals?.billing)
const empty = $derived(totals?.total_requests === 0 && !hasMoneyRecords(money))
const metrics = $derived([
  { value: 'requests', label: m.overview_traffic_requests() },
  { value: 'tokens', label: m.overview_traffic_tokens() },
] as const)
</script>

{#snippet failure(query: Reading<unknown>)}
  <RequestFailure
    title={m.common_unavailable()}
    message={localizeBackendErrorMessage(query.error)}
    retry={() => query.refetch()}
    retrying={query.isFetching} />
{/snippet}

{#snippet reading(label: string, value: string)}
  <div class="min-w-0">
    <dt>{label}</dt>
    <dd>{value}</dd>
  </div>
{/snippet}

<section class="traffic" aria-label={m.common_usage_summary()}>
  {#if overview.error}
    {@render failure(overview)}
  {:else if empty}
    <p class="text-sm text-muted-foreground">{m.stats_send_first_request()}</p>
  {:else if totals}
    <dl>
      {@render reading(m.common_total_requests(), formatNumber(totals.total_requests))}
      {@render reading(m.stats_final_success_rate(), formatPercent(buildAvailabilitySummary(totals).final))}
      {@render reading(m.overview_avg_first_token(), formatDuration(totals.avg_first_token_ms))}
      {@render reading(
        scope === 'global' ? m.overview_upstream_cost() : m.stats_billed_usage(),
        hasMoneyRecords(money) ? formatLowerBoundMoney(money, totals.currency) : '—',
      )}
    </dl>
  {:else}
    <Skeleton class="h-28 @min-[38rem]/route-page:h-16" />
  {/if}

  <div class="panels" class:split={!!children}>
    <section class="trend" aria-label={m.overview_traffic_trend()}>
      <Tabs.Root value="requests">
        <header>
          <h2>{m.overview_traffic_trend()}</h2>
          <div class="controls">
            <Tabs.List variant="line" aria-label={m.overview_traffic_trend()}>
              {#each metrics as metric (metric.value)}
                <Tabs.Trigger value={metric.value}>{metric.label}</Tabs.Trigger>
              {/each}
            </Tabs.List>
            <a href={resolve(href)} aria-label={m.app_shell_nav_usage()} title={m.app_shell_nav_usage()}>
              {m.stats_last_24h()}<ArrowUpRightIcon class="size-4" />
            </a>
          </div>
        </header>
        {#each metrics as metric (metric.value)}
          <Tabs.Content value={metric.value}>
            {#if metric.value === 'tokens' && totals && !empty}
              <div class="flex flex-wrap gap-x-6 gap-y-1 text-sm text-muted-foreground tabular-nums">
                <span>{m.stats_input_tokens()} <strong>{formatCompactCount(totals.total_input_tokens)}</strong></span>
                <span>{m.stats_output_tokens()} <strong>{formatCompactCount(totals.total_output_tokens)}</strong></span>
              </div>
            {/if}
            {#if series.error}
              {@render failure(series)}
            {:else if series.isPending}
              <Skeleton class="h-44" />
            {:else if series.data?.some((row) => row.request_count > 0)}
              <OverviewTrafficChart
                rows={series.data}
                {range}
                tokens={metric.value === 'tokens'}
                label={metric.label} />
            {:else}
              <p class="py-4 text-sm text-muted-foreground">
                {metric.value === 'tokens' ? m.stats_no_token_data() : m.overview_no_request_data()}
              </p>
            {/if}
          </Tabs.Content>
        {/each}
      </Tabs.Root>
    </section>
    {@render children?.()}
  </div>
</section>

<style>
.traffic {
  container: traffic / inline-size;
  display: grid;
  min-width: 0;
  grid-template-columns: minmax(0, 1fr);
  gap: clamp(1.75rem, 3vw, 2.75rem);
  color: var(--foreground);
}

dl,
.panels {
  display: grid;
  gap: 2rem clamp(1.5rem, 4.5cqi, 4rem);
  grid-template-columns: minmax(0, 1fr);
}

dl {
  grid-template-columns: repeat(2, minmax(0, 1fr));
  row-gap: 1.25rem;
  align-items: end;
}

dt {
  font-size: clamp(0.875rem, 1.4cqi, 1rem);
  color: color-mix(in oklab, var(--foreground) 70%, var(--muted-foreground));
}

dd {
  margin-top: 0.35rem;
  font-size: clamp(1.4rem, 3.45cqi, 2.875rem);
  font-weight: 500;
  line-height: 1.15;
  letter-spacing: -0.028em;
  font-variant-numeric: tabular-nums;
  overflow-wrap: anywhere;
}

.trend {
  container: trend / inline-size;
  min-width: 0;
}

header,
.controls,
a {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
}

header {
  justify-content: space-between;
  gap: 0.5rem;
}

h2 {
  font-size: clamp(1.125rem, 1rem + 0.85cqi, 1.5rem);
  line-height: 1.4;
  font-weight: 550;
}

.controls {
  gap: 0.5rem clamp(0.25rem, 2cqi, 1.25rem);
}

a {
  gap: 0.25rem;
  font-size: 0.875rem;
  color: var(--muted-foreground);
}

a:hover {
  color: var(--primary);
  text-decoration: underline;
}

strong {
  font-weight: 500;
  color: var(--foreground);
}

@container traffic (min-width: 38rem) {
  dl {
    grid-template-columns: repeat(4, minmax(0, 1fr));
  }
}

@container traffic (min-width: 56rem) {
  .split {
    grid-template-columns: minmax(0, 53fr) minmax(0, 47fr);
  }
}

@container trend (max-width: 24rem) {
  .controls {
    width: 100%;
    justify-content: space-between;
  }
}
</style>
