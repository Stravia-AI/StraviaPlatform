<script lang="ts">
import { resolve } from '$app/paths'
import * as m from '#lib/paraglide/messages.js'
import { createQuery } from '@tanstack/svelte-query'
import { admin, isTauri } from '#lib/admin-client.js'
import DesktopPortNotice from '#lib/components/desktop-port-notice.svelte'
import { adminPath } from '#lib/admin-workspace.js'
import { projectPath } from '#lib/project-workspace.js'
import { formatCompactCount, formatNumber } from '#lib/format.js'
import { formatLowerBoundMoney, hasMoneyRecords } from '#lib/money.js'
import { overviewWindow } from '#lib/overview-window.svelte.js'
import { STATS_TOP_N, visibleStatsRows } from '#lib/stats-table.js'
import { buildActivityGrid } from '#lib/stats-chart.js'
import PageHeader from '#lib/components/page-header.svelte'
import MetricStrip from '#lib/components/metric-strip.svelte'
import TokenActivityBars from '#lib/components/token-activity-bars.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'

import { experimentalFeatures } from '#lib/experimental-features.svelte.js'
import { resolveWorkerStatus, workerDisplayName } from '#lib/workers.js'
import { accountHoldReasonLabel } from '#lib/provider-account-hold.js'
import { providerOAuthStatusLabel } from '#lib/provider-oauth.js'
import {
  effectiveAllowanceCondition,
  usableRemainingPercent,
  worstAllowanceCondition,
  forecastBucket,
} from '#lib/provider-allowance-summary.js'
import { formatAllowancePercent } from '#lib/provider-allowance-format.js'
import { localeState } from '#lib/localization.svelte.js'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import type { Provider, ProviderAllowanceTarget } from '#lib/types.js'
import type { Snippet } from 'svelte'

const monitoring = { refetchInterval: 60_000, retry: false } as const
const workersEnabled = $derived(experimentalFeatures.isEnabled('workers'))
const workers = createQuery(() => ({
  ...monitoring,
  queryKey: ['workers'],
  queryFn: admin.workers.list,
  enabled: workersEnabled,
  refetchInterval: 30_000,
}))
const providers = createQuery(() => ({ ...monitoring, queryKey: ['providers'], queryFn: admin.providers.list }))
const allowances = createQuery(() => ({
  ...monitoring,
  queryKey: ['provider-allowances'],
  queryFn: admin.allowances.list,
}))

function providerIssue(provider: Provider) {
  if (provider.account_hold) return accountHoldReasonLabel(provider.account_hold.reason)
  if (provider.credential_status === 'invalid') return m.providers_credential_invalid()
  if (provider.oauth_status && provider.oauth_status !== 'connected')
    return providerOAuthStatusLabel(provider.oauth_status)
  if (provider.oauth_last_error) return m.provider_connection_oauth_error()
  if (provider.allowance_suspension) return m.allowances_suspended()
  if (provider.model_allowance_suspension)
    return provider.model_allowance_suspension === 'all' ? m.model_allowance_all() : m.model_allowance_partial()
  const outcome = provider.model_inventory?.last_check?.outcome
  if (outcome === 'failure') return m.providers_inventory_failed()
  if (outcome === 'partial_success') return m.providers_inventory_partial()
  if (!provider.credential_status && !provider.oauth_status) return m.common_unavailable()
}
const issues = $derived(
  (providers.data ?? []).flatMap((provider) => {
    const label = providerIssue(provider)
    return label ? [{ provider, label }] : []
  }),
)
function allowanceLabel(target: ProviderAllowanceTarget) {
  const snapshot = target.snapshot
  const hold = target.account_hold ?? snapshot?.account_hold
  if (hold) return accountHoldReasonLabel(hold.reason)
  if (target.suspension || snapshot?.suspension) return m.allowances_suspended()
  if (!snapshot) return m.allowances_not_checked_yet()
  if (snapshot.status === 'stale') return m.allowances_status_stale()
  if (snapshot.status !== 'fresh' || snapshot.error) return m.common_unavailable()
  if (snapshot.missing_guarded_keys?.length) return m.allowances_missing_guards()
  const all = snapshot.models.length
    ? [...snapshot.allowances, ...snapshot.models.flatMap((model) => model.allowances)]
    : snapshot.allowances
  const conditions = all.map(effectiveAllowanceCondition)
  const worst = worstAllowanceCondition(conditions)
  if (worst === 'exhausted') return m.allowances_condition_exhausted()
  if (worst === 'tight') return m.allowances_condition_tight()
  if (all.some((item) => forecastBucket(item) === 'will_exhaust')) return m.allowances_forecast_will_exhaust()
  const remaining = all.reduce((min, item) => Math.min(min, usableRemainingPercent(item) ?? Infinity), Infinity)
  if (Number.isFinite(remaining))
    return m.allowances_lowest_remaining({ value: formatAllowancePercent(remaining, localeState.current) })
  return worst === 'normal' && !conditions.includes(undefined)
    ? m.allowances_condition_normal()
    : m.allowances_condition_unknown()
}
const currentWindow = overviewWindow()
const range = $derived(currentWindow())
const logRange = $derived('&start_at=' + range.start_at + '&end_at=' + range.end_at)
interface QueryState {
  isError: boolean
  isPending: boolean
  isFetching: boolean
  refetch: () => unknown
}
const hourSeconds = 3600
function usage<T>(name: string, load: (view: typeof range) => Promise<T>) {
  return createQuery(() => {
    const view = range
    return { queryKey: ['global-overview', name, view], queryFn: () => load(view), ...monitoring }
  })
}
const overview = usage('overview', admin.stats.overview)
const series = usage('series', (view) => admin.stats.series(view, hourSeconds))
const projects = usage('projects', admin.stats.projects)
const totals = $derived(overview.data)
const metrics = $derived(
  totals
    ? [
        {
          label: m.cost_total(),
          value: hasMoneyRecords(totals.actual_cost) ? formatLowerBoundMoney(totals.actual_cost, totals.currency) : '—',
        },
        { label: m.common_total_requests(), value: formatNumber(totals.total_requests) },
        { label: m.stats_input_tokens(), value: formatCompactCount(totals.total_input_tokens) },
        { label: m.stats_output_tokens(), value: formatCompactCount(totals.total_output_tokens) },
      ]
    : [],
)
let width = $state(0)
const activity = $derived(
  buildActivityGrid(series.data ?? [], {
    startMs: range.start_at,
    endMs: range.end_at,
    bucketMs: series.data?.[0]?.bucket_ms ?? hourSeconds * 1000,
    rowCount: 1,
  }),
)
let expanded = $state(false)
const ranking = $derived((projects.data?.slice() ?? []).sort((a, b) => b.request_count - a.request_count))
const visible = $derived(expanded ? ranking : visibleStatsRows(ranking, false))
</script>

{#snippet retry(query: { refetch: () => unknown; isFetching: boolean })}
  <div role="alert" class="flex items-center gap-2 text-sm text-destructive">
    {m.common_unavailable()}<Button
      variant="outline"
      size="sm"
      disabled={query.isFetching}
      onclick={() => query.refetch()}>
      {m.common_retry()}
    </Button>
  </div>
{/snippet}
{#snippet period()}<span class="text-sm text-muted-foreground">{m.stats_last_24h()}</span>{/snippet}
{#snippet panel(title: string, query: QueryState, content: Snippet)}
  <section class="route-section" aria-label={title}>
    <h2 class="route-section-title">{title}</h2>
    {#if query.isError}{@render retry(query)}{:else if query.isPending}<Skeleton class="h-10" />{:else}<div
        class="divide-y text-sm">
        {@render content()}
      </div>{/if}
  </section>
{/snippet}
{#snippet resource(
  href: string,
  name: string,
  label: string,
  tone: 'neutral' | 'error' | 'healthy' | 'warning' = 'neutral',
)}
  <a
    href={resolve(href)}
    aria-label={name + ' · ' + label}
    class="flex min-h-10 items-center justify-between gap-3 py-1 hover:text-primary hover:underline">
    <span class="min-w-0 truncate">{name}</span><StatusIndicator {tone} {label} />
  </a>
{/snippet}
{#snippet allowanceRows()}
  {#each allowances.data ?? [] as target (target.provider_id)}
    {@render resource(
      adminPath('providers/allowances') + '?provider=' + encodeURIComponent(target.provider_id),
      target.provider_name || target.provider_id,
      allowanceLabel(target),
    )}
  {:else}<p class="text-muted-foreground">{m.allowances_empty_title()}</p>{/each}
{/snippet}
{#snippet connectionRows()}
  {#each issues as { provider, label } (provider.id)}
    {@render resource(
      adminPath('providers/' + encodeURIComponent(provider.id)) + '?view=connection',
      provider.name || provider.id,
      label,
      'warning',
    )}
  {:else}<p class="text-muted-foreground">
      {providers.data?.length ? m.admin_overview_no_issues() : m.providers_no_model_services_connected()}
    </p>{/each}
{/snippet}
{#snippet workerRows()}
  {#each workers.data ?? [] as worker (worker.id)}
    {@const status = resolveWorkerStatus(worker, localeState.current)}
    {@render resource(
      adminPath('workers/' + encodeURIComponent(worker.id)),
      workerDisplayName(worker),
      status.label,
      status.tone,
    )}
  {/each}
{/snippet}
<div class="route-page">
  <PageHeader title={m.admin_overview_title()} meta={period} />
  {#if isTauri}<DesktopPortNotice />{/if}
  {#if overview.isError}<section aria-label={m.common_usage_summary()}>{@render retry(overview)}</section>
  {:else}<MetricStrip
      {metrics}
      label={m.common_usage_summary()}
      loading={overview.isPending}
      loadingLabel={m.stats_loading_analytics_metrics()}
      placeholderCount={4} />
  {/if}
  {#if !overview.isError && totals}
    <div class="flex flex-wrap gap-x-6 gap-y-2 text-sm">
      <a
        class="inline-flex min-h-10 items-center gap-2 hover:underline"
        href={resolve(adminPath('logs') + '?tab=client-errors&type=failed' + logRange)}>
        {m.admin_overview_failed()}
        <span class="font-technical" class:text-destructive={totals.failed_request_count > 0}>
          {formatNumber(totals.failed_request_count)}
        </span>
      </a>
      <a
        class="inline-flex min-h-10 items-center gap-2 hover:underline"
        href={resolve(adminPath('logs') + '?tab=upstream-errors' + logRange)}>
        {m.stats_upstream_errors()}
        <span class="font-technical" class:text-destructive={totals.upstream_error_count > 0}>
          {formatNumber(totals.upstream_error_count)}
        </span>
      </a>
    </div>
  {/if}
  <section class="route-section" aria-labelledby="activity">
    <div class="route-section-header">
      <h2 class="route-section-title" id="activity">{m.stats_token_activity()}</h2>
      <Button variant="ghost" size="sm" href={resolve(adminPath('stats'))}>{m.stats_usage_statistics()}</Button>
    </div>
    {#if series.isError}{@render retry(series)}{:else if series.isPending}<Skeleton class="h-40" />{:else}<div
        class="h-40 min-w-0"
        bind:clientWidth={width}>
        <TokenActivityBars model={activity} widthPx={width} />
      </div>{/if}
  </section>
  <div class="grid gap-8 @min-[60rem]/route-page:grid-cols-2">
    <section class="route-section" aria-labelledby="ranking">
      <div class="route-section-header">
        <h2 class="route-section-title" id="ranking">{m.admin_overview_ranking()}</h2>
        {#if !projects.isError && ranking.length > STATS_TOP_N}
          <div class="flex items-center gap-2 text-xs text-muted-foreground">
            {#if !expanded}{m.stats_top_range({ count: STATS_TOP_N, total: ranking.length })}{/if}
            <Button size="sm" variant="ghost" aria-expanded={expanded} onclick={() => (expanded = !expanded)}>
              {expanded ? m.stats_show_top({ count: STATS_TOP_N }) : m.stats_view_all({ total: ranking.length })}
            </Button>
          </div>
        {/if}
      </div>
      {#if projects.isError}{@render retry(projects)}{:else if projects.isPending}<Skeleton class="h-24" />{:else}
        <ol class="divide-y text-sm">
          {#each visible as project, index (project.project_id)}
            <li class="flex min-h-10 items-center gap-3">
              <span class="font-technical text-muted-foreground">{index + 1}</span>
              {#if project.deleted || !project.project_id}<span class="truncate">
                  {project.project_name || project.project_id}{project.deleted
                    ? ' · ' + m.stats_deleted_resource()
                    : ''}
                </span>
              {:else}<a class="truncate text-primary hover:underline" href={resolve(projectPath(project.project_id))}>
                  {project.project_name || project.project_id}
                </a>{/if}
              <span class="font-technical ml-auto tabular-nums">{formatNumber(project.request_count)}</span>
            </li>
          {:else}<li class="text-muted-foreground">{m.stats_no_project_traffic()}</li>{/each}
        </ol>{/if}
    </section>
    <div class="flex min-w-0 flex-col gap-8">
      {@render panel(m.admin_overview_connections(), providers, connectionRows)}
      {@render panel(m.allowances_title(), allowances, allowanceRows)}
      {#if workersEnabled && (workers.isError || workers.data?.length)}{@render panel(
          m.app_shell_nav_workers(),
          workers,
          workerRows,
        )}{/if}
    </div>
  </div>
</div>
