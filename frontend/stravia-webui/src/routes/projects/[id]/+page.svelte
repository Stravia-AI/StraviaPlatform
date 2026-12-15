<script lang="ts">
import RoutePage from '#lib/components/route-page.svelte'
import { untrack } from 'svelte'
import { resolve } from '$app/paths'
import { createQuery } from '@tanstack/svelte-query'
import * as m from '#lib/paraglide/messages.js'
import OverviewList from '#lib/components/overview-list.svelte'
import OverviewTraffic from '#lib/components/overview-traffic.svelte'
import OverviewRequestShare from '#lib/components/overview-request-share.svelte'
import BoxesIcon from '@lucide/svelte/icons/boxes'
import KeyRoundIcon from '@lucide/svelte/icons/key-round'
import ArrowUpRightIcon from '@lucide/svelte/icons/arrow-up-right'
import { observationStatusTone } from '#lib/observation-event-summary.js'
import type { ModelStats } from '#lib/types.js'
import { formatAmount, displayCurrency } from '#lib/money.js'
import { formatLogTime, formatNumber } from '#lib/format.js'
import { clientErrorTypeLabel, observationStatusLabel } from '#lib/observation-labels.js'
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
const spent = $derived(project.spend?.spent)
const limit = $derived(project.spend_limit)
const exhausted = $derived(project.spend_available != null && Number(project.spend_available) === 0)
const series = createQuery(() => {
  const view = range
  return {
    queryKey: ['project-activity', projectId, view],
    queryFn: () => admin.stats.series(view, 3600, filter),
    gcTime: 0,
  }
})
const distribution = createQuery(() => {
  const view = range
  return {
    queryKey: ['project-distribution', projectId, view],
    queryFn: () => admin.stats.models(view, filter, 'route'),
    gcTime: 0,
  }
})
const ranking = $derived(distribution.data?.toSorted((a, b) => b.request_count - a.request_count) ?? [])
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
    .slice(0, observation.limit),
)
const windowQuery = $derived('?start_at=' + range.start_at + '&end_at=' + range.end_at)
const usage = $derived(path('stats') + windowQuery)
const logs = $derived(path('logs') + windowQuery)
const errorLog = $derived(logs + '&tab=client-errors')
const detail = (id: string) => logs + '&interaction=' + encodeURIComponent(id)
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

<RoutePage>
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
      <section class="route-section" aria-label={m.overview_project_access()}>
        <h2 class="route-section-title">{m.overview_project_access()}</h2>
        <div class="grid border-y @min-[26rem]/overview:grid-cols-2">
          {#each [{ task: 'models', label: m.project_models_title(), icon: BoxesIcon, count: models.error ? undefined : models.data?.length }, { task: 'api-keys', label: m.projects_tab_api_keys(), icon: KeyRoundIcon, count: keys.error ? undefined : (keys.data?.length ?? project.api_key_count) }] as entry (entry.task)}
            <a
              class="group flex min-w-0 items-center gap-2.5 py-3 text-sm hover:text-primary not-first:border-t @min-[26rem]/overview:first:pe-4 @min-[26rem]/overview:not-first:border-s @min-[26rem]/overview:not-first:border-t-0 @min-[26rem]/overview:not-first:ps-4"
              href={resolve(path(entry.task))}>
              <entry.icon class="size-4 shrink-0 text-muted-foreground" />
              <span class="group-hover:underline">{entry.label}</span>
              <span class="ms-auto font-technical text-lg font-medium tabular-nums">{formatNumber(entry.count)}</span>
              <ArrowUpRightIcon class="size-3.5 shrink-0 text-muted-foreground" />
            </a>
          {/each}
        </div>
        {#if project.rpm_limit != null || project.expires_at}
          <div class="mt-2 flex flex-wrap gap-x-5 gap-y-1 text-xs text-muted-foreground tabular-nums">
            {#if project.rpm_limit != null}<span>{m.projects_rpm_limit()} {formatNumber(project.rpm_limit)}</span>{/if}
            {#if project.expires_at}<span>{m.projects_expires_at()} {formatLogTime(project.expires_at)}</span>{/if}
          </div>
        {/if}
      </section>
      <section class="route-section" aria-label={m.logs_recent_requests()}>
        <div class="mb-2 flex flex-wrap items-center justify-between gap-2">
          <h2 class="route-section-title">{m.logs_recent_requests()}</h2>
          {@render shortcut(logs, m.app_shell_nav_request_history())}
        </div>
        {#if recent.error}{@render failure(recent)}
        {:else if recent.isPending}<Skeleton class="h-24" />
        {:else if interactions?.length}
          <div class="divide-y border-t">
            {#each interactions as request (request.id)}
              {@const tone = observationStatusTone(request.status)}
              {@render eventRow(
                detail(request.id),
                request.first_model_display_name || request.first_route_id,
                observationStatusLabel(request.status),
                request.started_at,
                tone === 'success' ? 'healthy' : tone,
              )}
            {/each}
          </div>
        {:else}<p class="text-sm text-muted-foreground">{m.logs_no_requests_recorded()}</p>{/if}
      </section>
      <section class="route-section" aria-label={m.observation_client_errors()}>
        <div class="mb-2 flex flex-wrap items-center justify-between gap-2">
          <h2 class="route-section-title">{m.observation_client_errors()}</h2>
          {@render shortcut(errorLog, m.overview_view_errors())}
        </div>
        {#if errors.error}{@render failure(errors)}
        {:else if errors.isPending}<Skeleton class="h-16" />
        {:else if errors.data?.items.length}
          <div class="divide-y border-t">
            {#each errors.data.items as error (error.kind + error.id)}
              {@render eventRow(
                error.interaction_id ? detail(error.interaction_id) : errorLog,
                error.model_display_name || error.model || error.request_id,
                clientErrorTypeLabel(error.type),
                error.started_at,
                'error',
              )}
            {/each}
          </div>
        {:else}<p class="text-sm text-muted-foreground">{m.observation_no_client_errors()}</p>{/if}
      </section>
    </div>
    <div class="overview-column">
      <section class="route-section" aria-label={m.projects_overview_budget()}>
        <div class="mb-2 flex flex-wrap items-center justify-between gap-2">
          <h2 class="route-section-title">{m.projects_overview_budget()}</h2>
        </div>
        <div class="grid grid-cols-2 gap-3 border-t pt-3 text-sm text-muted-foreground">
          <div>
            {m.spend_spent()}
            <p class="mt-1 font-technical text-lg font-medium text-foreground wrap-anywhere">{budgetValue(spent)}</p>
          </div>
          <div>
            {m.projects_spend_limit()}
            <p class="mt-1 font-technical text-lg font-medium text-foreground wrap-anywhere">{budgetValue(limit)}</p>
          </div>
        </div>
        {#if limit != null}
          {#if spent != null && Number(limit) > 0}
            <div class="mt-2 h-1.5 overflow-hidden rounded-sm bg-muted" aria-hidden="true">
              <div
                class={[
                  'h-full rounded-sm transition-[width,background-color] duration-300 ease-out',
                  exhausted ? 'bg-warning' : 'bg-primary',
                ]}
                style:width={`${Math.min(100, (Number(spent) * 100) / Number(limit))}%`}>
              </div>
            </div>
          {/if}
          <div class="mt-2 flex flex-wrap items-center justify-between gap-2 text-xs text-muted-foreground">
            {m.api_keys_available_balance()}
            <span class="font-technical text-foreground" class:text-warning={exhausted}>
              {budgetValue(project.spend_available)}
            </span>
          </div>
        {/if}
        {#if currency.error}{@render failure(currency)}{/if}
      </section>
      <OverviewList
        title={m.projects_overview_model_distribution()}
        query={distribution}
        rows={ranking}
        rowKey={(model: ModelStats) => model.model_id || model.canonical_id || model.model}
        empty={m.stats_no_model_traffic()}>
        {#snippet children(model: ModelStats, i: number)}
          <OverviewRequestShare
            name={model.model + (model.deleted ? ' · ' + m.stats_deleted_resource() : '')}
            modelId={model.model_id}
            href={model.model_id ? logs + '&model=' + encodeURIComponent(model.model_id) : usage}
            count={model.request_count}
            total={overview.error ? undefined : overview.data?.total_requests}
            rank={i + 1} />
        {/snippet}
      </OverviewList>
    </div>
  </div>
</RoutePage>

{#snippet shortcut(href: string, label: string)}
  <a class="inline-flex items-center gap-1 text-sm text-primary hover:underline" href={resolve(href)}>
    {label}<ArrowUpRightIcon class="size-4" />
  </a>
{/snippet}

{#snippet eventRow(
  href: string,
  name: string,
  label: string,
  timestamp: number,
  tone: 'healthy' | 'warning' | 'error' | 'neutral',
)}
  <a class="overview-link @container/event block py-2.5 hover:text-primary" href={resolve(href)}>
    <div
      class="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-x-3 text-sm @min-[26rem]/event:grid-cols-[minmax(0,1fr)_auto_auto]">
      <span class="truncate" title={name}>{name}</span>
      <span
        class="col-start-1 row-start-2 text-xs text-muted-foreground tabular-nums @min-[26rem]/event:col-start-auto @min-[26rem]/event:row-start-auto">
        {formatLogTime(timestamp)}
      </span>
      <StatusIndicator
        compact
        {tone}
        {label}
        class="col-start-2 row-start-1 @min-[26rem]/event:col-start-auto @min-[26rem]/event:row-start-auto" />
    </div>
  </a>
{/snippet}
