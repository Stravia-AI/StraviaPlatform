<script lang="ts">
import { untrack } from 'svelte'
import { resolve } from '$app/paths'
import { createQuery } from '@tanstack/svelte-query'
import * as m from '#lib/paraglide/messages.js'
import { buildActivityGrid, buildAvailabilitySummary } from '#lib/stats-chart.js'
import { formatAmount, formatLowerBoundMoney, hasMoneyRecords, displayCurrency } from '#lib/money.js'
import { formatPercent, formatCompactCount, formatLogTime } from '#lib/format.js'
import { clientErrorTypeLabel, observationStatusLabel } from '#lib/observation-labels.js'
import MetricStrip from '#lib/components/metric-strip.svelte'
import TokenActivityBars from '#lib/components/token-activity-bars.svelte'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { admin, currencyQueryOptions } from '#lib/admin-client.js'
import { adminPath } from '#lib/admin-workspace.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { eligibleConnectKeys, projectReadOnlyReason } from '#lib/connect.js'
import { getProjectWorkspace, projectPath } from '#lib/project-workspace.js'
import { overviewWindow } from '#lib/overview-window.svelte.js'
import PageHeader from '#lib/components/page-header.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'

const currentProject = getProjectWorkspace()
const project = $derived(currentProject())
// ProjectScope is keyed by project. Keep late responses bound to their original scope.
const projectId = untrack(() => currentProject().id)
const path = (task: string) => projectPath(projectId, task)

const currentWindow = overviewWindow()
const range = $derived(currentWindow())
const filter = { project_ids: [projectId] }
const overview = createQuery(() => {
  const view = range
  return {
    queryKey: ['project-overview', projectId, view],
    queryFn: () => admin.stats.overview(view, filter),
    gcTime: 0,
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
  enabled: needsModel && project.allow_all_models,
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
  if (projectReadOnlyReason(project)) return { href: allocation, label: m.projects_overview_review_access() }
  if (!clients) return
  if (!clients.length) {
    if (!project.allow_all_models) return { href: allocation, label: m.projects_overview_review_models() }
    if (!providers.data || providers.isFetching) return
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
    : needsModel && project.allow_all_models && providers.error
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
const metrics = $derived.by(() => {
  const data = overview.data
  if (!data) return []
  return [
    {
      label: m.stats_billed_usage(),
      value: hasMoneyRecords(data.billing) ? formatLowerBoundMoney(data.billing, data.currency) : '—',
    },
    { label: m.common_total_requests(), value: formatCompactCount(data.total_requests) },
    { label: m.stats_input_tokens(), value: formatCompactCount(data.total_input_tokens) },
    { label: m.stats_output_tokens(), value: formatCompactCount(data.total_output_tokens) },
    { label: m.stats_final_success_rate(), value: formatPercent(buildAvailabilitySummary(data).final) },
  ]
})
const budget = $derived([
  { label: m.projects_spend_limit(), value: budgetValue(project.spend_limit) },
  { label: m.spend_spent(), value: budgetValue(project.spend?.spent) },
  { label: m.api_keys_available_balance(), value: budgetValue(project.spend_available) },
])
const series = createQuery(() => {
  const view = range
  return {
    queryKey: ['project-activity', projectId, view],
    queryFn: () => admin.stats.series(view, 3600, filter),
    gcTime: 0,
  }
})
let width = $state(0)
const grid = $derived(
  buildActivityGrid(series.data ?? [], {
    startMs: range.start_at,
    endMs: range.end_at,
    bucketMs: series.data?.[0]?.bucket_ms ?? 3600000,
    rowCount: 1,
  }),
)
const distribution = createQuery(() => {
  const view = range
  return {
    queryKey: ['project-distribution', projectId, view],
    queryFn: () => admin.stats.models(view, filter, 'route'),
    gcTime: 0,
  }
})
const observation = $derived({ ...range, project_id: projectId, limit: 5 })
const recent = createQuery(() => {
  const view = observation
  return { queryKey: ['project-recent', view], queryFn: () => admin.observations.forest(view), gcTime: 0 }
})
const errors = createQuery(() => {
  const view = observation
  return { queryKey: ['project-errors', view], queryFn: () => admin.observations.clientErrors(view), gcTime: 0 }
})
const interactions = $derived(
  recent.data?.roots
    .flatMap((root) => root.interactions)
    .sort((a, b) => b.started_at - a.started_at)
    .slice(0, 5),
)
const windowQuery = $derived('?start_at=' + range.start_at + '&end_at=' + range.end_at)
const usage = $derived(path('stats') + windowQuery)
const logs = $derived(path('logs') + windowQuery)
const errorLog = $derived(logs + '&tab=client-errors')
const detail = (id: string) => logs + '&interaction=' + encodeURIComponent(id)
</script>

<svelte:head><title>{project.name} · Stravia</title></svelte:head>

{#snippet headerActions()}
  <div class="flex flex-wrap items-center gap-2">
    {#if project.is_default}<Badge variant="secondary">{m.projects_default_badge()}</Badge>{/if}
    <StatusIndicator
      compact
      label={project.is_enabled ? m.common_enabled_status() : m.common_disabled_status()}
      tone={project.is_enabled ? 'healthy' : 'neutral'} />
    <Button href={resolve(path('settings'))} variant="outline" size="sm">{m.projects_settings()}</Button>
  </div>
{/snippet}

{#snippet failure(query: { error: unknown; refetch: () => unknown; isFetching: boolean })}
  <RequestFailure
    message={localizeBackendErrorMessage(query.error)}
    retry={() => query.refetch()}
    retrying={query.isFetching} />
{/snippet}

<div class="route-page">
  <PageHeader title={project.name} description={project.description || undefined} actions={headerActions} />
  <div class="flex flex-wrap gap-2">
    <Button href={resolve(path('models'))} variant="outline" size="sm">{m.project_models_title()}</Button>
    <Button href={resolve(path('api-keys'))} variant="outline" size="sm">{m.projects_tab_api_keys()}</Button>
    <Button href={resolve(path('connect'))} variant="outline" size="sm">{m.app_shell_nav_connect_apps()}</Button>
  </div>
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

  <section class="route-section" aria-label={m.projects_overview_budget()}>
    <h2 class="route-section-title">{m.projects_overview_budget()}</h2>
    <MetricStrip metrics={budget} label={m.projects_overview_budget()} />
    {#if currency.error}{@render failure(currency)}{/if}
  </section>
  <section class="route-section" aria-label={m.common_usage_summary()}>
    <div class="route-section-header">
      <h2 class="route-section-title">{m.stats_last_24h()}</h2>
      <Button variant="link" size="sm" href={resolve(usage)}>{m.app_shell_nav_usage()}</Button>
    </div>
    {#if overview.error}{@render failure(overview)}
    {:else}
      <MetricStrip
        {metrics}
        loading={overview.isPending}
        loadingLabel={m.stats_loading_analytics_metrics()}
        placeholderCount={5} />
      {#if overview.data?.total_requests === 0}<p class="text-sm text-muted-foreground">
          {m.stats_send_first_request()}
        </p>{/if}
    {/if}
  </section>
  <div class="grid gap-6 @min-[52rem]/route-page:grid-cols-2">
    <section class="route-section" aria-label={m.stats_token_activity()}>
      <h2 class="route-section-title">{m.stats_token_activity()}</h2>
      {#if series.error}{@render failure(series)}
      {:else if series.isPending}<Skeleton class="h-40" />
      {:else if !series.data?.length}<p class="text-sm text-muted-foreground">{m.stats_no_project_traffic()}</p>
      {:else}<div class="flex h-40 min-w-0 flex-col" bind:clientWidth={width}>
          <TokenActivityBars model={grid} widthPx={width} />
        </div>{/if}
    </section>
    <section class="route-section" aria-label={m.projects_overview_model_distribution()}>
      <h2 class="route-section-title">{m.projects_overview_model_distribution()}</h2>
      {#if distribution.error}{@render failure(distribution)}
      {:else if distribution.isPending}<Skeleton class="h-40" />
      {:else}
        {#each distribution.data?.slice(0, 5) ?? [] as model (model.canonical_id || model.model_id || model.model)}
          {@render row(
            model.model_id ? logs + '&model=' + encodeURIComponent(model.model_id) : usage,
            model.model + (model.deleted ? ' · ' + m.stats_deleted_resource() : ''),
            formatCompactCount(model.request_count),
          )}
        {:else}<p class="text-sm text-muted-foreground">{m.stats_no_model_traffic()}</p>{/each}
      {/if}
    </section>
    <section class="route-section" aria-label={m.logs_recent_requests()}>
      <div class="route-section-header">
        <h2 class="route-section-title">{m.logs_recent_requests()}</h2>
        <Button variant="link" size="sm" href={resolve(logs)}>{m.app_shell_nav_request_history()}</Button>
      </div>
      {#if recent.error}{@render failure(recent)}
      {:else if recent.isPending}<Skeleton class="h-40" />
      {:else}
        {#each interactions ?? [] as request (request.id)}
          {@render row(
            detail(request.id),
            request.first_model_display_name || request.first_route_id,
            observationStatusLabel(request.status),
            request.started_at,
          )}
        {:else}<p class="text-sm text-muted-foreground">{m.logs_no_requests_recorded()}</p>{/each}
      {/if}
    </section>
    <section class="route-section" aria-label={m.observation_client_errors()}>
      <h2 class="route-section-title">
        <a href={resolve(errorLog)} class="hover:underline">{m.observation_client_errors()}</a>
      </h2>
      {#if errors.error}{@render failure(errors)}
      {:else if errors.isPending}<Skeleton class="h-40" />
      {:else}
        {#each errors.data?.items ?? [] as error (error.kind + error.id)}
          {@render row(
            error.interaction_id ? detail(error.interaction_id) : errorLog,
            error.model_display_name || error.model || error.request_id,
            clientErrorTypeLabel(error.type),
            error.started_at,
          )}
        {:else}<p class="text-sm text-muted-foreground">{m.observation_no_client_errors()}</p>{/each}
      {/if}
    </section>
  </div>
</div>

{#snippet row(href: string, label: string, value: string, timestamp?: number)}
  <a class="flex min-w-0 items-center justify-between gap-3 border-b py-2 text-sm hover:underline" href={resolve(href)}>
    <span class="min-w-0">
      <span class="block truncate">{label}</span>
      {#if timestamp != null}<span class="text-xs text-muted-foreground tabular-nums">
          {formatLogTime(timestamp)}
        </span>{/if}
    </span>
    <span class="shrink-0 tabular-nums">{value}</span>
  </a>
{/snippet}
