<script lang="ts">
import SpendSummary from '#lib/components/spend-summary.svelte'
import RoutePage from '@dawnroof/ui/components/route-page'
import '#lib/components/overview.css'
import { untrack } from 'svelte'
import { resolve } from '$app/paths'
import { createQuery } from '@tanstack/svelte-query'
import * as m from '#lib/paraglide/messages.js'
import OverviewList from '#lib/components/overview-list.svelte'
import OverviewTraffic from '#lib/components/overview-traffic.svelte'
import OverviewRequestShare from '#lib/components/overview-request-share.svelte'
import ArrowUpRightIcon from '@lucide/svelte/icons/arrow-up-right'
import type { ClientErrorGroup, ModelStats } from '#lib/types.js'
import { formatAmount, displayCurrency } from '#lib/money.js'
import { formatCompactCount, formatExactCount, formatLogTime, formatMinuteTime, formatNumber } from '#lib/format.js'
import UsageCount from '#lib/components/usage-count.svelte'
import { clientErrorTypeLabel } from '#lib/observation-labels.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { admin, capabilitiesQueryOptions, currencyQueryOptions } from '#lib/admin-client.js'
import { hasPermission } from '#lib/session-permissions.js'
import { adminPath } from '#lib/admin-workspace.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { eligibleConnectKeys, projectReadOnlyReason } from '#lib/connect.js'
import { getProjectWorkspace, projectPath } from '#lib/project-workspace.js'
import { overviewWindow } from '#lib/overview-window.svelte.js'
import PageHeader from '@dawnroof/ui/components/page-header'
import RequestFailure from '#lib/components/request-failure.svelte'
import StatusIndicator from '@dawnroof/ui/components/status-indicator'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'

const currentProject = getProjectWorkspace()
const project = $derived(currentProject())
// ProjectScope is keyed by project. Keep late responses bound to their original scope.
const projectId = untrack(() => currentProject().id)
const path = (task: string) => projectPath(projectId, task)

const permissions = createQuery(() => capabilitiesQueryOptions(projectId))
const canObserve = $derived(hasPermission(permissions.data, 'observation:read'))
const canManageProviders = $derived(hasPermission(permissions.data, 'provider:manage'))
const canManageProjects = $derived(hasPermission(permissions.data, 'project:write'))
const currentWindow = overviewWindow()
const range = $derived(currentWindow())
const filter = { project_ids: [projectId] }
const monitoring = { refetchInterval: 60_000, retry: false, gcTime: 0 } as const
const overview = createQuery(() => {
  const view = range
  return {
    queryKey: ['project-overview', projectId, view],
    queryFn: () => admin.stats.overview(view, filter),
    ...monitoring,
  }
})
const models = createQuery(() => ({
  queryKey: ['project-models', projectId],
  queryFn: () => admin.projects.models(projectId),
  staleTime: 0,
  gcTime: 0,
}))
const clients = $derived(
  models.data?.filter(
    (model) => model.is_enabled && (model.purpose === 'inference' || model.purpose === 'image_generation'),
  ),
)
const needsModel = $derived(clients?.length === 0 && !projectReadOnlyReason(project))
const providers = createQuery(() => ({
  queryKey: ['providers'],
  queryFn: admin.providers.list,
  enabled: canManageProviders && needsModel && project.allow_all_models,
  staleTime: 0,
}))
const keys = createQuery(() => ({
  queryKey: ['api-keys', { projectId }],
  queryFn: () => admin.apiKeys.listByProject(projectId),
  enabled: !!clients?.length && !projectReadOnlyReason(project),
  staleTime: 0,
  gcTime: 0,
}))
const allocation = adminPath('projects/' + encodeURIComponent(projectId))
const nextStep = $derived.by(() => {
  if (projectReadOnlyReason(project))
    return canManageProjects ? { href: allocation, label: m.projects_overview_review_access() } : undefined
  if (!clients) return
  if (!clients.length) {
    if (!project.allow_all_models)
      return canManageProjects ? { href: allocation, label: m.projects_overview_review_models() } : undefined
    if (!canManageProviders || !providers.data || providers.isFetching) return
    return providers.data.some((provider) => provider.is_enabled)
      ? { href: adminPath('models'), label: m.common_add_model() }
      : { href: adminPath('providers'), label: m.common_connect_model_service() }
  }
  if (!keys.data) return
  if (!eligibleConnectKeys(keys.data, clients, [project]).length)
    return { href: path('api-keys'), label: keys.data.length ? m.projects_tab_api_keys() : m.common_create_api_key() }
  if (overview.data?.total_requests === 0 && !Number(project.spend?.spent))
    return { href: path('connect'), label: m.app_shell_nav_connect_apps(), hint: m.projects_overview_client_hint() }
})
const setupFailure = $derived(
  models.error
    ? models
    : canManageProviders && needsModel && project.allow_all_models && providers.error
      ? providers
      : clients?.length && keys.error
        ? keys
        : undefined,
)

const currency = createQuery(() => ({ ...currencyQueryOptions(), enabled: !overview.data && overview.isError }))
const symbol = $derived(
  overview.data?.currency?.symbol ?? (currency.data === undefined ? undefined : displayCurrency(currency.data).symbol),
)
function budgetValue(amount: string | null | undefined) {
  if (amount === null) return m.api_key_editor_unlimited()
  return amount === undefined || !symbol ? '—' : formatAmount(amount, symbol)
}
const spent = $derived(project.spend?.spent)
const limit = $derived(project.spend_limit)
const exhausted = $derived(project.spend_available != null && Number(project.spend_available) === 0)
const series = createQuery(() => {
  const view = range
  return {
    queryKey: ['project-activity', projectId, view],
    queryFn: () => admin.stats.series(view, 900, filter),
    ...monitoring,
  }
})
const distribution = createQuery(() => {
  const view = range
  return {
    queryKey: ['project-distribution', projectId, view],
    queryFn: () => admin.stats.models(view, filter, 'route'),
    ...monitoring,
  }
})
const ranking = $derived(distribution.data?.toSorted((a, b) => b.request_count - a.request_count) ?? [])
const errors = createQuery(() => {
  const view = { ...range, project_id: projectId }
  return {
    queryKey: ['project-error-groups', view],
    enabled: canObserve,
    queryFn: ({ signal }) => admin.observations.clientErrorGroups(view, signal),
    ...monitoring,
  }
})
const windowQuery = $derived('?start_at=' + range.start_at + '&end_at=' + range.end_at)
const usage = $derived(path('stats') + windowQuery)
const logs = $derived(path('logs') + windowQuery)
const errorLog = $derived(logs + '&tab=client-errors')
function errorReason(group: ClientErrorGroup) {
  if (group.code === 'project_spend_limit_reached' || group.code === 'project_spend_limit')
    return m.overview_project_limit()
  if (group.code === 'api_key_spend_limit_reached' || group.code === 'spend_limit') return m.overview_key_limit()
  if (
    group.code === 'rate_limited' ||
    group.code === 'rate_limit_exceeded' ||
    (group.status_code === 429 && !group.code)
  )
    return m.projects_rate_limited()
  if (group.code === 'model_not_found') return m.models_model_not_found()
  if (group.code === 'invalid_request' || group.code === 'invalid_request_error') return m.overview_invalid_request()
  return group.code || (group.status_code ? `HTTP ${group.status_code}` : clientErrorTypeLabel(group.type))
}
</script>

<svelte:head><title>{project.name} · Stravia</title></svelte:head>

{#snippet headerMeta()}
  {#if project.is_default}<Badge variant="secondary">{m.projects_default_badge()}</Badge>{/if}
  <StatusIndicator
    compact
    label={project.is_enabled ? m.common_enabled_status() : m.common_disabled_status()}
    tone={project.is_enabled ? 'healthy' : 'neutral'} />
{/snippet}

{#snippet headerActions()}
  <Button href={resolve(path('settings'))} variant="ghost" size="sm">{m.projects_settings()}</Button>
  {#if nextStep?.href !== path('connect')}
    <Button href={resolve(path('connect'))} variant="default" size="sm">{m.app_shell_nav_connect_apps()}</Button>
  {/if}
{/snippet}

{#snippet failure(query: { error: unknown; refetch: () => unknown; isFetching: boolean })}
  <RequestFailure
    message={localizeBackendErrorMessage(query.error)}
    retry={() => query.refetch()}
    retrying={query.isFetching} />
{/snippet}

<RoutePage class="overview-page">
  <PageHeader
    title={project.name}
    description={project.description || undefined}
    meta={headerMeta}
    actions={headerActions} />
  {#if setupFailure}
    {@render failure(setupFailure)}
  {:else if nextStep}
    <section
      aria-label={m.projects_overview_setup()}
      class="route-section flex flex-wrap items-center justify-between gap-3 rounded-lg border p-4">
      <div>
        <h2 class="text-sm font-medium">{m.projects_overview_setup()}</h2>
        {#if nextStep.hint}<p class="text-sm text-muted-foreground">{nextStep.hint}</p>{/if}
      </div>
      <Button size="sm" href={resolve(nextStep.href)}>{nextStep.label}</Button>
    </section>
  {/if}

  <OverviewTraffic scope="project" {overview} {series} {range} href={usage} />
  <div class="overview-layout">
    <div class="overview-column">
      <OverviewList
        title={m.projects_overview_model_distribution()}
        query={distribution}
        rows={ranking}
        rowKey={(model: ModelStats) => model.model_id || model.canonical_id || model.model}
        empty={m.stats_no_model_traffic()}>
        {#snippet children(model: ModelStats)}
          <OverviewRequestShare
            name={model.model + (model.deleted ? ' · ' + m.stats_deleted_resource() : '')}
            href={canObserve && model.model_id ? logs + '&model=' + encodeURIComponent(model.model_id) : usage}
            count={model.request_count}
            total={overview.error ? undefined : overview.data?.total_requests} />
        {/snippet}
      </OverviewList>
    </div>
    <div class="overview-column">
      {#if canObserve}
        <section class="route-section" aria-label={m.overview_recent_issues()}>
          <div class="mb-2 flex flex-wrap items-center gap-2">
            <h2 class="route-section-title">{m.overview_recent_issues()}</h2>
            {#if errors.data && !errors.error}
              <span class="text-muted-foreground tabular-nums"><UsageCount value={errors.data.total} /></span>
            {/if}
            <a
              class="ms-auto inline-flex items-center gap-1 text-xs text-muted-foreground hover:text-brand"
              href={resolve(errorLog)}>
              {m.overview_view_errors()}<ArrowUpRightIcon class="size-3.5" />
            </a>
          </div>
          {#if errors.error}
            {@render failure(errors)}
          {:else if errors.isPending}
            <Skeleton class="h-16" />
          {:else if errors.data?.items.length}
            {#each errors.data.items as group (group)}
              {@const model = group.model_display_name || group.model || group.route_id || '—'}
              {@const href =
                errorLog +
                '&type=' +
                group.type +
                (group.route_id ? '&model=' + encodeURIComponent(group.route_id) : '')}
              <a
                href={resolve(href)}
                class="overview-link grid grid-cols-[minmax(0,1fr)_auto_auto] items-center gap-x-3 py-2 text-sm tabular-nums hover:text-brand @min-[24rem]/overview:grid-cols-[minmax(0,1fr)_minmax(0,1.25fr)_auto_4rem]">
                <span class="truncate" title={model}>{model}</span>
                <span
                  class="col-start-1 row-start-2 truncate text-muted-foreground @min-[24rem]/overview:col-auto @min-[24rem]/overview:row-auto"
                  title={[clientErrorTypeLabel(group.type), group.code, group.status_code].filter(Boolean).join(' · ')}>
                  {errorReason(group)}
                </span>
                <span title={m.usage_exact_value({ value: formatExactCount(group.count) })}>
                  {m.overview_issue_count({ count: formatCompactCount(group.count) })}
                </span>
                <time
                  class="text-end text-muted-foreground"
                  datetime={new Date(group.started_at).toISOString()}
                  title={formatLogTime(group.started_at)}>
                  {formatMinuteTime(group.started_at)}
                </time>
              </a>
            {/each}
          {:else}
            <p class="text-sm text-muted-foreground">{m.observation_no_client_errors()}</p>
          {/if}
        </section>
      {/if}
      <section class="route-section" aria-label={m.overview_project_access()}>
        <h2 class="route-section-title">{m.overview_project_access()}</h2>
        <div class="flex flex-wrap items-center gap-x-7 gap-y-3 text-sm tabular-nums">
          {#each [{ task: 'models', label: m.project_models_title(), count: models.error ? undefined : models.data?.length }, { task: 'api-keys', label: m.projects_tab_api_keys(), count: keys.error ? undefined : (keys.data?.length ?? project.api_key_count) }] as entry (entry.task)}
            <a class="overview-link flex items-baseline gap-2 hover:text-brand" href={resolve(path(entry.task))}>
              <span class="text-muted-foreground">{entry.label}</span>
              <span class="font-medium">{formatNumber(entry.count)}</span>
            </a>
          {/each}
          <span class="wrap-anywhere">
            <span class="me-2 text-muted-foreground">{m.projects_overview_budget()}</span>{budgetValue(limit)}
          </span>
          {#if project.rpm_limit != null}
            <span>
              <span class="me-2 text-muted-foreground">{m.projects_rpm_limit()}</span>{formatNumber(project.rpm_limit)}
            </span>
          {/if}
        </div>
        {#if limit != null}
          {#if spent != null && Number(limit) > 0}
            <div class="mt-3 h-1 overflow-hidden rounded-full bg-muted" aria-hidden="true">
              <div
                class={['h-full', exhausted ? 'bg-warning' : 'bg-brand']}
                style:width={`${Math.min(100, (Number(spent) * 100) / Number(limit))}%`}>
              </div>
            </div>
          {/if}
          <div class="my-2 flex flex-wrap justify-between gap-2 text-xs text-muted-foreground tabular-nums">
            <span>{m.projects_budget_spent()} {budgetValue(spent)}</span>
            <span class:text-warning={exhausted}>
              {m.projects_budget_remaining()}
              {budgetValue(project.spend_available)}
            </span>
          </div>
          <SpendSummary source={project} />
        {/if}
        {#if currency.error}{@render failure(currency)}{/if}
      </section>
    </div>
  </div>
</RoutePage>
