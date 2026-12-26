<script lang="ts">
import RoutePage from '#lib/components/route-page.svelte'
import '#lib/components/overview.css'
import { resolve } from '$app/paths'
import * as m from '#lib/paraglide/messages.js'
import { createQuery } from '@tanstack/svelte-query'
import { SvelteMap } from 'svelte/reactivity'
import { admin, capabilitiesQueryOptions, isTauri } from '#lib/admin-client.js'
import { isLocalAdmin } from '#lib/instance-window.js'
import OverviewInstanceWindow from '#lib/components/overview-instance-window.svelte'
import DesktopPortNotice from '#lib/components/desktop-port-notice.svelte'
import { adminPath } from '#lib/admin-workspace.js'
import { projectPath } from '#lib/project-workspace.js'
import { formatCompactCount, formatExactCount, formatNumber } from '#lib/format.js'
import { overviewWindow } from '#lib/overview-window.svelte.js'
import { STATS_TOP_N } from '#lib/stats-table.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Item from '#lib/components/ui/item/index.js'
import * as Table from '#lib/components/ui/table/index.js'
import PageHeader from '#lib/components/page-header.svelte'
import ArrowUpRightIcon from '@lucide/svelte/icons/arrow-up-right'
import ChevronRightIcon from '@lucide/svelte/icons/chevron-right'
import OverviewList from '#lib/components/overview-list.svelte'
import OverviewTraffic from '#lib/components/overview-traffic.svelte'
import OverviewResources from '#lib/components/overview-resources.svelte'
import OverviewRequestShare from '#lib/components/overview-request-share.svelte'
import { experimentalFeatures } from '#lib/experimental-features.svelte.js'
import { resolveWorkerStatus, workerDisplayName } from '#lib/workers.js'
import { accountHoldReasonLabel } from '#lib/provider-account-hold.js'
import { providerOAuthStatusLabel } from '#lib/provider-oauth.js'
import { allowanceNow } from '#lib/allowance-clock.js'
import { allowanceSpecialState, forecastBucket, summarizeAllowance } from '#lib/provider-allowance-summary.js'
import {
  allowanceDisplayKind,
  allowanceReading as formatReading,
  allowanceResetText,
  allowanceStatus,
  allowanceTime,
  compactAllowanceLabel,
} from '#lib/provider-allowance-format.js'
import { Progress } from '#lib/components/ui/progress/index.js'
import { localeState } from '#lib/localization.svelte.js'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import type { ProjectStats, Provider, ProviderAllowanceTarget, WorkerSummaryView } from '#lib/types.js'

const capabilities = createQuery(capabilitiesQueryOptions)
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
const connectionIssues = $derived.by(() => {
  const groups = new SvelteMap<string, Provider[]>()
  let count = 0
  for (const provider of providers.data ?? []) {
    const label = providerIssue(provider)
    if (!label) continue
    const group = groups.get(label)
    if (group) group.push(provider)
    else groups.set(label, [provider])
    count++
  }
  return { count, groups: Array.from(groups, ([label, items]) => ({ label, items })) }
})
function allowanceReading(target: ProviderAllowanceTarget) {
  const snapshot = target.snapshot
  const hold = target.account_hold ?? snapshot?.account_hold
  if (hold) return { label: accountHoldReasonLabel(hold.reason), tone: 'warning', priority: 5 } as const
  if (target.suspension || snapshot?.suspension)
    return { label: m.allowances_suspended(), tone: 'warning', priority: 5 } as const
  if (!snapshot)
    return {
      label: target.refreshing ? m.allowances_checking() : m.allowances_not_checked_yet(),
      tone: 'neutral',
      priority: 0,
    } as const
  if (snapshot.status === 'stale')
    return { label: m.allowances_status_stale(), tone: 'neutral', priority: 1, fetchedAt: snapshot.fetched_at } as const
  if (snapshot.status !== 'fresh' || snapshot.error)
    return { label: m.common_unavailable(), tone: 'neutral', priority: 1 } as const
  if (snapshot.missing_guarded_keys?.length)
    return { label: m.allowances_missing_guards(), tone: 'warning', priority: 2 } as const
  const summary = summarizeAllowance(snapshot)
  const first = summary.windows.find(({ item }) => !allowanceSpecialState(item))
  return { ...allowanceStatus(summary), window: first, priority: first?.risk ? 1 + first.risk : 0 }
}
// 连接暂停已在上方按原因汇总；只额外提示额度风险和无法取得的读数。
const readings = $derived.by(() => {
  const affected = new Set(connectionIssues.groups.flatMap((group) => group.items.map((item) => item.id)))
  return (allowances.data ?? [])
    .filter((target) => !affected.has(target.provider_id))
    .map((target) => ({ target, ...allowanceReading(target) }))
    .filter((reading) => reading.priority > 0 || reading.tone !== 'healthy')
    .sort((a, b) => b.priority - a.priority)
})
const currentWindow = overviewWindow()
const range = $derived(currentWindow())
const windowQuery = $derived('?start_at=' + range.start_at + '&end_at=' + range.end_at)
const logs = $derived(adminPath('logs') + windowQuery)
function usage<T>(name: string, load: (view: typeof range) => Promise<T>) {
  return createQuery(() => {
    const view = range
    return { queryKey: ['global-overview', name, view], queryFn: () => load(view), ...monitoring }
  })
}
const overview = usage('overview', admin.stats.overview)
const series = usage('series', (view) => admin.stats.series(view, 900))
const projects = usage('projects', admin.stats.projects)
const totals = $derived(overview.data)
const ranking = $derived(
  Array.isArray(projects.data) ? projects.data.toSorted((a, b) => b.request_count - a.request_count) : [],
)
</script>

<svelte:head><title>{m.admin_overview_title()} · Stravia</title></svelte:head>

{#snippet errorLink(label: string, count: number, reading: string, query: string)}
  <a
    class="overview-link group flex min-w-0 items-center gap-2 py-2 text-sm wrap-anywhere hover:text-primary"
    title={m.usage_exact_value({ value: formatExactCount(count) })}
    href={resolve(logs + query)}>
    <span>{label}</span>
    <span class="ms-auto text-end font-medium tabular-nums" class:text-destructive={count > 0}>
      {reading}
    </span>
    <ArrowUpRightIcon
      class="size-3.5 shrink-0 text-muted-foreground transition-colors duration-[140ms] group-hover:text-primary" />
  </a>
{/snippet}

{#snippet allowanceCells(reading: (typeof readings)[number])}
  {@const { target, label, tone } = reading}
  {@const window = 'window' in reading ? reading.window : undefined}
  {@const forecast = window && forecastBucket(window.item)}
  {@const name = target.provider_name || target.provider_id}
  {@const title = window?.model ? name + ' · ' + window.model : name}
  {@const id = 'reading-' + encodeURIComponent(target.provider_id)}
  <Table.Cell>
    <a
      class="font-medium after:absolute after:inset-0 after:z-10 hover:underline"
      href={resolve(adminPath('providers/' + encodeURIComponent(target.provider_id)) + '?view=allowance')}
      aria-label={title + ' · ' + label}
      aria-describedby={window ? `${id}-type ${id}-value ${id}-forecast ${id}-reset` : id}>
      {title}
    </a>
    {#if window && (window.risk === 1 || (window.model && window.risk > 0) || forecast === 'no_risk')}
      <div><StatusIndicator compact {tone} {label} /></div>
    {/if}
  </Table.Cell>
  {#if window}
    {@const { item, risk } = window}
    {@const { value, percent } = formatReading(item, 'remaining', localeState.current)}
    <Table.Cell id="{id}-type" class="@max-[42rem]/route-page:text-end">{compactAllowanceLabel(item)}</Table.Cell>
    <Table.Cell id="{id}-value" class="col-span-full">
      <div class="flex flex-col gap-1.5 @min-[42rem]/route-page:pe-4">
        <span>
          {#if !risk && percent != null && !item.remaining}
            {m.allowances_lowest_remaining({ value })}
          {:else if percent != null || (item.remaining && allowanceDisplayKind(item) !== 'balance')}
            <span class="@min-[42rem]/route-page:sr-only">{m.allowances_remaining()}</span> {value}
          {:else}
            {value}
          {/if}
        </span>
        {#if percent != null}
          <Progress value={Math.min(100, percent)} aria-hidden="true" />
        {/if}
      </div>
    </Table.Cell>
    <Table.Cell id="{id}-forecast">
      <span class="block text-xs text-muted-foreground @min-[42rem]/route-page:sr-only">
        {m.allowances_forecast_title()}
      </span>
      {#if forecast === 'will_exhaust'}
        <span class="text-warning">
          {item.forecast.exhausts_at != null
            ? allowanceTime(item.forecast.exhausts_at)
            : m.allowances_forecast_will_exhaust()}
        </span>
      {:else if forecast === 'exhausted'}
        <span class="text-destructive">{m.allowances_forecast_exhausted()}</span>
      {:else}
        <span class="text-muted-foreground">
          {forecast === 'no_risk' ? m.allowances_forecast_no_risk() : m.allowances_condition_unknown()}
        </span>
      {/if}
    </Table.Cell>
    <Table.Cell id="{id}-reset" class="text-end">
      <span class="block text-xs text-muted-foreground @min-[42rem]/route-page:sr-only">
        {m.admin_overview_reset_time()}
      </span>
      {item.reset_at != null ? allowanceResetText(item.reset_at, allowanceNow(), 'timeline') : '—'}
    </Table.Cell>
  {:else}
    <Table.Cell {id} colspan={4} class="col-span-full">
      <div class="flex flex-wrap items-center gap-x-3 gap-y-1">
        <StatusIndicator compact {tone} {label} />
        {#if 'fetchedAt' in reading && reading.fetchedAt}
          <span class="text-xs text-muted-foreground">
            {m.allowances_last_updated({ time: allowanceTime(reading.fetchedAt) })}
          </span>
        {/if}
      </div>
    </Table.Cell>
  {/if}
{/snippet}

<RoutePage class="overview-page">
  <PageHeader title={m.admin_overview_title()}>
    {#snippet actions()}
      <Button variant="ghost" size="sm" href={resolve(adminPath('projects'))}>{m.app_shell_nav_projects()}</Button>
      <Button variant="ghost" size="sm" href={resolve(adminPath('allowances'))}>
        {m.allowances_title()}
      </Button>
      <Button size="sm" href={resolve(adminPath('providers'))}>
        {m.allowances_manage_providers()}
      </Button>
    {/snippet}
  </PageHeader>
  {#if isTauri}<DesktopPortNotice />{/if}
  {#if capabilities.isSuccess && isLocalAdmin(capabilities.data)}<OverviewInstanceWindow />{/if}
  <OverviewTraffic scope="global" {overview} {series} {range} href={adminPath('stats') + windowQuery}>
    <OverviewResources />
  </OverviewTraffic>
  <div class="overview-summary">
    <div class="overview-column">
      <OverviewList
        title={m.admin_overview_ranking()}
        query={projects}
        rows={ranking}
        rowKey={(item: ProjectStats) => item.project_id}
        limit={STATS_TOP_N}
        empty={m.stats_no_project_traffic()}>
        {#snippet children(project: ProjectStats)}
          <OverviewRequestShare
            name={(project.project_name || project.project_id) +
              (project.deleted ? ' · ' + m.stats_deleted_resource() : '')}
            href={project.deleted || !project.project_id ? undefined : projectPath(project.project_id)}
            count={project.request_count}
            total={overview.error ? undefined : totals?.total_requests} />
        {/snippet}
      </OverviewList>
    </div>
    <div class="overview-column">
      <OverviewList
        title={m.admin_overview_connections()}
        query={providers}
        rows={connectionIssues.groups}
        rowKey={(group: (typeof connectionIssues.groups)[number]) => group.label}
        summary={m.overview_affected_providers({ count: connectionIssues.count })}
        limit={connectionIssues.groups.length}
        empty={providers.data?.length ? m.admin_overview_no_issues() : m.providers_no_model_services_connected()}>
        {#snippet children(group: (typeof connectionIssues.groups)[number])}
          <details class="group">
            <summary class="overview-link flex cursor-pointer items-center gap-2 py-2">
              <StatusIndicator compact tone="warning" label={group.label} />
              <span class="ms-auto tabular-nums">{formatNumber(group.items.length)}</span>
              <ChevronRightIcon class="size-3.5 text-muted-foreground group-open:rotate-90" />
            </summary>
            <div class="flex min-w-0 flex-wrap gap-x-5 gap-y-2 py-2 ps-3.5">
              {#each group.items as provider (provider.id)}
                {@const name = provider.name || provider.id}
                <a
                  class="inline-flex min-w-0 items-center gap-1 hover:text-primary hover:underline"
                  href={resolve(adminPath('providers/' + encodeURIComponent(provider.id)) + '?view=connection')}
                  aria-label={name + ' · ' + group.label}>
                  <span class="wrap-anywhere">{name}</span><ArrowUpRightIcon
                    class="size-3.5 shrink-0 text-muted-foreground" />
                </a>
              {/each}
            </div>
          </details>
        {/snippet}
      </OverviewList>
    </div>
    {#if !overview.error && totals}
      <section class="request-errors" aria-label={m.overview_request_errors()}>
        <div class="mb-2 flex flex-wrap items-center justify-between gap-x-3 gap-y-1">
          <h2 class="route-section-title">{m.overview_request_errors()}</h2>
          <span class="text-xs text-muted-foreground">{m.stats_last_24h()}</span>
        </div>
        <div class="error-links">
          {@render errorLink(
            m.admin_overview_failed(),
            totals.failed_request_count,
            m.overview_failed_requests({ count: formatCompactCount(totals.failed_request_count) }),
            '&tab=client-errors&type=failed',
          )}
          {@render errorLink(
            m.stats_upstream_errors(),
            totals.upstream_error_count,
            m.overview_error_attempts({ count: formatCompactCount(totals.upstream_error_count) }),
            '&tab=upstream-errors',
          )}
        </div>
      </section>
    {/if}
  </div>
  {#if allowances.isError || readings.length}
    <OverviewList
      title={m.allowances_title()}
      moreHref={adminPath('allowances')}
      query={allowances}
      rows={readings}
      rowKey={(item: (typeof readings)[number]) => item.target.provider_id}
      empty={m.allowances_empty_title()}
      children={allowanceCells}>
      {#snippet columns()}
        <Table.Head class="w-[23%]">{m.common_model_service()}</Table.Head>
        <Table.Head class="w-[16%]">{m.admin_overview_allowance_type()}</Table.Head>
        <Table.Head class="w-[26%]">{m.admin_overview_allowance_value()}</Table.Head>
        <Table.Head class="w-[18%]">{m.allowances_forecast_title()}</Table.Head>
        <Table.Head class="text-end">{m.admin_overview_reset_time()}</Table.Head>
      {/snippet}
    </OverviewList>
  {/if}
  {#if workersEnabled && (workers.isError || workers.data?.length)}
    <OverviewList
      title={m.app_shell_nav_workers()}
      query={workers}
      rows={workers.data ?? []}
      rowKey={(worker: WorkerSummaryView) => worker.id}
      empty={m.common_unavailable()}>
      {#snippet children(worker: WorkerSummaryView)}
        {@const status = resolveWorkerStatus(worker, localeState.current)}
        {@const name = workerDisplayName(worker)}
        <Item.Root class="gap-3 border-0 px-0">
          {#snippet child({ props })}
            <a
              {...props}
              href={resolve(adminPath('workers/' + encodeURIComponent(worker.id)))}
              aria-label={name + ' · ' + status.label}>
              <Item.Content>{name}</Item.Content>
              <StatusIndicator compact tone={status.tone} label={status.label} class="max-w-[65%]" />
            </a>
          {/snippet}
        </Item.Root>
      {/snippet}
    </OverviewList>
  {/if}
</RoutePage>
