<script lang="ts">
import SpendSummary from '#lib/components/spend-summary.svelte'
import UsageCount from './usage-count.svelte'
import { tokenUsage } from '#lib/stats-chart.js'
import { displayCurrency } from '#lib/money.js'
import { resolve } from '$app/paths'
import { createQuery } from '@tanstack/svelte-query'
import { admin, capabilitiesQueryOptions, currencyQueryOptions } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import { overviewWindow } from '#lib/overview-window.svelte.js'
import { renderSnippet } from '@tanstack/svelte-table'
import BoxesIcon from '@lucide/svelte/icons/boxes'
import ProjectIdentity from '#lib/components/project-identity.svelte'
import KeyRoundIcon from '@lucide/svelte/icons/key-round'
import PlugIcon from '@lucide/svelte/icons/plug'
import ResourceNoResults from '#lib/components/resource-no-results.svelte'
import ResourceTableActions from '#lib/components/resource-table-actions.svelte'
import ResourceToolbar from '#lib/components/resource-toolbar.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import { Badge } from '#lib/components/ui/badge/index.js'
import {
  DataTable,
  createDataTableColumnHelper,
  type DataTableController,
} from '#lib/components/ui/data-table/index.js'
import { formatNumber } from '#lib/format.js'
import { getDataTableLabels } from '#lib/data-table-labels.js'
import * as m from '#lib/paraglide/messages.js'
import { projectSearchText } from '#lib/project-selection.js'
import { projectPath } from '#lib/project-workspace.js'
import { createResourceSearch, enabledFilter } from '#lib/resource-search.svelte.js'
import type { Project, ProjectStats } from '#lib/types.js'

let { projects, recent, detailPath }: { projects: Project[]; recent: string[]; detailPath: (id: string) => string } =
  $props()
const capabilities = createQuery(capabilitiesQueryOptions)
const currency = createQuery(() => ({
  ...currencyQueryOptions(),
  enabled: projects.some((p) => p.spend_limit != null),
}))
const symbol = $derived(currency.isSuccess ? displayCurrency(currency.data).symbol : undefined)
const currentWindow = overviewWindow()
const range = $derived(currentWindow())
const queryString = $derived('?start_at=' + range.start_at + '&end_at=' + range.end_at)
// Only the single administrator can use the cross-project aggregate.
const canReadActivity = $derived(capabilities.isSuccess && capabilities.data.auth_mode === 'single_admin')
const activity = createQuery(() => {
  const view = range
  return {
    queryKey: ['global-overview', 'projects', view],
    queryFn: () => admin.stats.projects(view),
    enabled: canReadActivity,
    retry: false,
  }
})
const byProject = $derived.by(() => {
  const result = Object.create(null) as Record<string, ProjectStats | undefined>
  if (canReadActivity && activity.data) for (const row of activity.data) if (!row.deleted) result[row.project_id] = row
  return result
})
// 使用同一纵轴，筛选时不重新缩放；已删除和列表外项目不参与比较。
const peak = $derived.by(() => {
  let max = 0
  for (const project of projects) {
    const hours = byProject[project.id]?.hourly_requests
    if (hours) max = Math.max(max, ...hours)
  }
  return max
})
const search = createResourceSearch({
  scope: () => 'project-entry',
  rows: () => projects,
  text: projectSearchText,
  filters: () => [
    {
      id: 'recent',
      label: m.projects_recent(),
      options: [{ id: 'recent', label: m.projects_recent(), quick: true }],
      values: (project) => (recent.includes(project.id) ? 'recent' : null),
    },
    {
      id: 'default',
      label: m.projects_default_filter(),
      options: [{ id: 'default', label: m.projects_default_filter(), quick: true }],
      values: (project) => (project.is_default ? 'default' : null),
    },
    enabledFilter(projects, (project) => project.is_enabled),
  ],
})
let table = $state<DataTableController<Project>>()
const helper = createDataTableColumnHelper<Project>()
const columns = helper.columns([
  helper.accessor('name', {
    header: () => m.projects_name(),
    cell: ({ row }) => renderSnippet(entry, row.original),
    meta: { label: () => m.projects_name(), width: 'fill' },
  }),
])
const labels = $derived(getDataTableLabels())
</script>

{#snippet entry(project: Project)}
  {@const stats = byProject[project.id]}
  <div class="entry grid min-w-0 items-center gap-x-4 gap-y-1 text-sm">
    <ProjectIdentity {project} href={detailPath(project.id)}>
      {#snippet badges()}
        {#if recent.includes(project.id)}<Badge variant="secondary">{m.projects_recent()}</Badge>{/if}
        {#if !project.is_enabled}<StatusIndicator compact label={m.common_disabled_status()} />{/if}
      {/snippet}
      {#snippet summary()}
        {#if project.spend_limit === null}
          <span class="text-xs text-muted-foreground">{m.projects_spend_limit()}: {m.api_key_editor_unlimited()}</span>
        {:else if project.spend_limit !== undefined}
          <SpendSummary source={project} {symbol} projectBudget />
        {/if}
      {/snippet}
    </ProjectIdentity>
    <div
      data-slot="project-activity"
      class="activity relative [&_button]:relative flex min-w-0 flex-wrap items-end justify-between gap-x-3 gap-y-1.5 text-xs text-muted-foreground hover:text-primary">
      {#if stats}
        <span class="min-w-0 flex-1 wrap-anywhere">
          <a href={resolve(projectPath(project.id, 'stats') + queryString)} class="before:absolute before:inset-0">
            {m.projects_requests_day()}<span class="sr-only"> {stats.request_count} · {project.name}</span>
          </a>
          <strong class="block font-technical text-xl font-semibold leading-tight text-foreground tabular-nums">
            <UsageCount value={stats.request_count} />
          </strong>
        </span>
        {#if stats.hourly_requests}
          <svg
            viewBox="0 0 142 28"
            preserveAspectRatio="none"
            class="mb-1.5 h-7 w-1/2 max-w-[9.5rem] shrink-0 fill-primary/85"
            role="img"
            aria-label={m.projects_hourly_requests({ peak: formatNumber(Math.max(...stats.hourly_requests)) })}>
            {#each stats.hourly_requests as count, i (i)}
              {@const height = count ? Math.max(2, Math.round((count / peak) * 28)) : 2}
              <rect x={i * 6} y={28 - height} width="4" {height} rx="1.5" opacity={count ? 1 : 0.3} />
            {/each}
          </svg>
        {/if}
        {@const usage = tokenUsage(stats)}
        <span class="w-full">
          <span class="flex min-w-0 flex-wrap gap-x-4 gap-y-1 text-muted-foreground tabular-nums">
            {#each [{ label: m.stats_total_input(), value: usage.input }, { label: m.stats_output(), value: usage.output }, { label: m.stats_total_tokens(), value: usage.tokens }] as { label, value } (label)}
              <span class="whitespace-nowrap">
                {label} <strong class="font-medium text-foreground"><UsageCount {value} /></strong>
              </span>
            {/each}
          </span>
        </span>
      {:else}
        <a href={resolve(projectPath(project.id, 'stats') + queryString)} class="before:absolute before:inset-0">
          {m.app_shell_nav_usage()}<span class="sr-only"> · {project.name}</span>
        </a>
      {/if}
    </div>
    <div class="shortcuts flex flex-wrap items-center gap-x-4 text-xs text-muted-foreground @lg/route-page:ps-11">
      <a href={resolve(projectPath(project.id, 'api-keys'))}>
        <KeyRoundIcon />{m.app_shell_nav_api_keys()}
        <span class="font-technical">{formatNumber(project.api_key_count)}</span><span class="sr-only">
          · {project.name}
        </span>
      </a>
      <a href={resolve(projectPath(project.id, 'models'))}>
        <BoxesIcon />{m.project_models_title()}<span class="sr-only"> · {project.name}</span>
      </a>
      <a href={resolve(projectPath(project.id, 'connect'))} class="ms-auto @lg/route-page:ms-0">
        <PlugIcon />{m.app_shell_nav_connect_apps()}<span class="sr-only"> · {project.name}</span>
      </a>
    </div>
  </div>
{/snippet}

<ResourceToolbar {search} label={m.projects_search()} placeholder={m.projects_search_placeholder()}>
  {#snippet actions()}<div class="sort"><ResourceTableActions controller={table} /></div>{/snippet}
</ResourceToolbar>
{#if canReadActivity && activity.error}
  <RequestFailure
    title={m.stats_refresh_failed({ labels: m.projects_requests_day() })}
    message={localizeBackendErrorMessage(activity.error)}
    retry={() => activity.refetch()}
    retrying={activity.isFetching} />
{/if}
<DataTable
  bind:this={table}
  data={search.rows}
  {columns}
  {labels}
  ariaLabel={m.projects_all()}
  getRowId={(project: Project) => project.id}
  variant="entry"
  class="mt-3.5"
  stateKey="stravia:project-entry:v1"
  stateStorage="session">
  {#snippet empty()}<ResourceNoResults {search} />{/snippet}
</DataTable>

<style>
.entry {
  grid-template-columns: minmax(0, 1fr);
}
@container route-page (width >= 32rem) {
  .entry {
    grid-template-columns: minmax(0, 1fr) min(45%, 22rem);
  }
  .activity {
    grid-column: 2;
    grid-row: 1 / span 2;
    align-self: center;
  }
  .activity svg {
    width: 53%;
  }
  .shortcuts {
    grid-column: 1;
    grid-row: 2;
  }
}
@container route-page (width < 32rem) {
  .entry {
    row-gap: 0.75rem;
  }
  .shortcuts {
    border-top: 1px solid var(--border);
  }
}
.shortcuts a {
  display: inline-flex;
  min-width: 0;
  overflow-wrap: anywhere;
  min-height: 1.75rem;
  align-items: center;
  gap: 0.375rem;
}
.shortcuts a:hover {
  color: var(--primary);
}
.shortcuts :global(svg) {
  width: 0.875rem;
  height: 0.875rem;
}
@container route-page (width <= 52rem) {
  .sort {
    display: none;
  }
}
</style>
