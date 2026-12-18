<script lang="ts">
import SpendSummary from '#lib/components/spend-summary.svelte'
import type { Snippet } from 'svelte'
import ProjectIdentity from '#lib/components/project-identity.svelte'
import { createQuery } from '@tanstack/svelte-query'
import { renderSnippet } from '@tanstack/svelte-table'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import { currencyQueryOptions } from '#lib/admin-client.js'
import { getDataTableLabels } from '#lib/data-table-labels.js'
import { displayCurrency, formatAmount } from '#lib/money.js'
import * as m from '#lib/paraglide/messages.js'
import { projectSearchText } from '#lib/project-selection.js'
import { createResourceSearch, enabledFilter } from '#lib/resource-search.svelte.js'
import type { Project } from '#lib/types.js'
import ResourceToolbar from '#lib/components/resource-toolbar.svelte'
import ResourceTableActions from '#lib/components/resource-table-actions.svelte'
import ResourceNoResults from '#lib/components/resource-no-results.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import * as Item from '#lib/components/ui/item/index.js'
import {
  DataTable,
  createDataTableColumnHelper,
  type DataTableController,
} from '#lib/components/ui/data-table/index.js'

let {
  projects,
  detailPath,
  actions,
}: { projects: Project[]; detailPath: (id: string) => string; actions: Snippet<[Project]> } = $props()
const currency = createQuery(currencyQueryOptions)
const display = $derived(currency.isSuccess ? displayCurrency(currency.data) : undefined)
const labels = $derived(getDataTableLabels())
let table = $state<DataTableController<Project>>()
const search = createResourceSearch({
  scope: () => 'admin/projects',
  rows: () => projects,
  text: projectSearchText,
  filters: () => [
    {
      id: 'budget',
      label: m.projects_spend_limit(),
      values: (project) => (project.spend_limit != null ? 'limited' : undefined),
      options: [{ id: 'limited', label: m.projects_spend_capped(), quick: true }],
    },
    {
      id: 'rpm',
      label: m.projects_rpm_limit(),
      values: (project) => (project.rpm_limit != null ? 'limited' : undefined),
      options: [{ id: 'limited', label: m.projects_rate_limited(), quick: true }],
    },
    enabledFilter(projects, (project) => project.is_enabled),
  ],
})
const visibleProjects = $derived(
  table
    ?.getTable()
    .getCenterRows()
    .map((row) => row.original) ?? search.rows,
)
const column = createDataTableColumnHelper<Project>()
const columns = column.columns([
  column.accessor('name', {
    header: () => m.projects_name(),
    cell: (context) => renderSnippet(identity, context.row.original),
    meta: { label: () => m.projects_name(), width: 'fill' },
    size: 150,
  }),
  column.accessor('api_key_count', {
    header: () => m.projects_api_keys_count(),
    meta: { label: () => m.projects_api_keys_count(), cellClass: 'font-technical tabular-nums', width: 'compact' },
    size: 110,
  }),
  column.accessor((project) => project.rpm_limit ?? undefined, {
    id: 'quotas',
    header: () => m.projects_quotas(),
    cell: (context) => renderSnippet(quotas, context.row.original),
    sortUndefined: 'last',
    meta: { label: () => m.projects_quotas(), width: 'compact' },
    size: 170,
  }),
  column.accessor((project) => (project.spend ? Number(project.spend.spent) : undefined), {
    id: 'spent',
    header: () => m.projects_spend_summary(),
    cell: (context) => renderSnippet(spend, context.row.original),
    sortUndefined: 'last',
    meta: { label: () => m.projects_spend_summary(), width: 'compact' },
    size: 216,
  }),
  column.accessor('is_enabled', {
    header: () => m.common_status(),
    cell: (context) => renderSnippet(status, context.row.original),
    meta: { label: () => m.common_status(), width: 'compact' },
    size: 90,
  }),
  column.display({
    id: 'actions',
    header: () => m.common_actions(),
    cell: (context) => renderSnippet(actions, context.row.original),
    enableHiding: false,
    enableSorting: false,
    meta: { label: () => m.common_actions(), align: 'end', exportable: false, width: 'compact' },
    size: 70,
  }),
])
</script>

{#snippet identity(project: Project)}
  <ProjectIdentity {project} href={detailPath(project.id)} />
{/snippet}

{#snippet quotas(project: Project)}
  <span class="font-technical tabular-nums text-muted-foreground">
    {m.api_keys_rpm_value({ limit: project.rpm_limit ?? m.api_key_editor_unlimited() })} ·
    {project.spend_limit === undefined
      ? m.spend_not_recorded()
      : project.spend_limit === null
        ? m.api_key_editor_unlimited()
        : display
          ? formatAmount(project.spend_limit, display.symbol)
          : '—'}
  </span>
  <SpendSummary source={project} />
{/snippet}

{#snippet spend(project: Project)}
  {@const spent = project.spend?.spent}
  {@const left = project.spend_available}
  <div class="flex flex-wrap items-center gap-x-1.5 gap-y-1 tabular-nums">
    {#if !display}—{:else if spent == null}{m.spend_not_recorded()}{:else}<span class="font-technical">
        {formatAmount(spent, display.symbol)}
      </span>{/if}
    {#if display && left != null}
      {#if spent != null && Number(project.spend_limit) > 0}
        <span class="h-1.5 w-12 overflow-hidden rounded-full bg-muted" aria-hidden="true">
          <span
            class="block h-full rounded-full bg-primary"
            style:width={`${Math.min(100, (Number(spent) * 100) / Number(project.spend_limit))}%`}></span>
        </span>
      {/if}
      <span class="text-xs text-muted-foreground">
        {m.projects_remaining({ amount: formatAmount(left, display.symbol) })}
      </span>
      {#if Number(left) === 0}<span class="text-xs text-warning">{m.projects_exhausted()}</span>{/if}
    {:else if display && spent != null && project.spend_limit != null}
      <span class="text-xs text-muted-foreground">{m.projects_remaining({ amount: m.spend_not_recorded() })}</span>
    {/if}
  </div>
{/snippet}

{#snippet status(project: Project)}
  <StatusIndicator
    compact
    label={project.is_enabled ? m.common_enabled_status() : m.common_disabled_status()}
    tone={project.is_enabled ? 'healthy' : 'neutral'} />
{/snippet}

<ResourceToolbar {search} label={m.projects_search()} placeholder={m.projects_quota_search()}>
  {#snippet actions()}<ResourceTableActions controller={table} />{/snippet}
</ResourceToolbar>
{#if currency.error}
  <RequestFailure
    title={m.currency_not_loaded()}
    message={localizeBackendErrorMessage(currency.error)}
    retry={() => currency.refetch()}
    retrying={currency.isFetching} />
{/if}
{#snippet empty()}<ResourceNoResults {search} />{/snippet}
<div class="route-desktop-table min-h-0 flex-1 [--resource-row-height:3.5rem]">
  <DataTable
    variant="list"
    workbench
    stickyHeader
    bind:this={table}
    data={search.rows}
    {columns}
    {labels}
    {empty}
    getRowId={(project: Project) => project.id}
    ariaLabel={m.projects_title()}
    sortMode="multiple"
    stateKey="stravia:projects:table-v1" />
</div>
<div class="route-mobile-list">
  {#each visibleProjects as project (project.id)}
    <article aria-label={project.name} class="route-mobile-row px-2">
      <Item.Root size="xs" class="col-span-full flex-nowrap border-0 p-0">
        {@render identity(project)}
        <Item.Actions class="shrink-0 gap-1">{@render status(project)}{@render actions(project)}</Item.Actions>
      </Item.Root>
      <dl
        class="col-span-full grid grid-cols-[auto_minmax(0,1fr)] items-center gap-x-3 gap-y-2 text-xs text-muted-foreground">
        <dt>{m.projects_api_keys_count()}</dt>
        <dd class="justify-self-end font-technical text-sm text-foreground tabular-nums">{project.api_key_count}</dd>
        <dt>{m.projects_quotas()}</dt>
        <dd class="text-right text-sm">{@render quotas(project)}</dd>
        <dt>{m.projects_spend_summary()}</dt>
        <dd class="justify-self-end text-sm text-foreground">{@render spend(project)}</dd>
      </dl>
    </article>
  {:else}
    {@render empty()}
  {/each}
</div>
