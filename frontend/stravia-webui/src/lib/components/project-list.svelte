<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { DraftBaseline, DraftGuard } from '#lib/draft-guard.svelte.js'
import DraftDiscardDialog from '#lib/components/draft-discard-dialog.svelte'
import { recentProjectIds, projectSearchText } from '#lib/project-selection.js'
import { canDeleteProject, projectPath } from '#lib/project-workspace.js'
import { page } from '$app/state'
import { goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { renderSnippet } from '@tanstack/svelte-table'
import MoreHorizontalIcon from '@lucide/svelte/icons/more-horizontal'
import PlusIcon from '@lucide/svelte/icons/plus'
import { toast } from 'svelte-sonner'

import { adminPath } from '#lib/admin-workspace.js'
import { selectedProjectPath } from '#lib/workspace-bookmarks.js'
import { projectNavigation } from '#lib/project-navigation.js'
import { ensureBuildExtensionsRegistered } from '#lib/extensions/index.js'
import { admin, capabilitiesQueryOptions, currencyQueryOptions, isResourceConflictError } from '#lib/admin-client.js'
import type { ResourceConflictError } from '#lib/auth.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { getDataTableLabels } from '#lib/data-table-labels.js'
import { displayCurrency, formatAmount } from '#lib/money.js'
import type { Project } from '#lib/types.js'
import PageHeader from '#lib/components/page-header.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import {
  DataTable,
  createDataTableColumnHelper,
  type DataTableCellContext,
  type DataTableRowPointerEvent,
} from '#lib/components/ui/data-table/index.js'
import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import * as Sheet from '#lib/components/ui/sheet/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'
import { Textarea } from '#lib/components/ui/textarea/index.js'

let { governance = false }: { governance?: boolean } = $props()
const title = $derived(governance ? m.projects_title() : m.projects_all())
const recent = recentProjectIds()
const queryClient = useQueryClient()
const projectsQuery = createQuery(() => ({ queryKey: ['projects'], queryFn: admin.projects.list, staleTime: 0 }))
const currencyQuery = createQuery(() => ({ ...currencyQueryOptions(), enabled: governance }))
const display = $derived(displayCurrency(currencyQuery.data ?? null))
const projects = $derived.by(() => {
  const items = projectsQuery.data ?? []
  if (governance || !recent.length) return items
  const rank = (id: string) => {
    const index = recent.indexOf(id)
    return index < 0 ? recent.length : index
  }
  return items.toSorted((a, b) => rank(a.id) - rank(b.id))
})

function detailPath(id: string) {
  return governance ? adminPath(`projects/${encodeURIComponent(id)}`) : selectedProjectPath(id, page.url.searchParams)
}
const tableLabels = $derived(getDataTableLabels())

let createOpen = $state(page.url.searchParams.get('create') === '1')
let createName = $state('')
let createDescription = $state('')
let createEnabled = $state(true)
let creating = $state(false)
const baseline = new DraftBaseline(() => [createName, createDescription, createEnabled])
const guard = new DraftGuard({ dirty: () => createOpen && baseline.dirty, busy: () => creating })

let deleteTarget = $state<Project>()
let deleteOpen = $state(false)
let deleting = $state(false)
let confirmation = $state('')
let saving = $state(false)
let conflict = $state.raw<ResourceConflictError>()
const hasKeys = $derived(
  Boolean(deleteTarget?.api_key_count || conflict?.blockers.some((item) => item.kind === 'api_key')),
)
const extensions = ensureBuildExtensionsRegistered()
const capabilities = createQuery(() => ({ ...capabilitiesQueryOptions(), enabled: !!conflict }))
const extensionLinks = $derived.by(() => {
  if (!conflict || !deleteTarget) return []
  const tabs = extensions.activeProjectDetailTabs(capabilities.data?.capabilities ?? [])
  const { items } = projectNavigation({ id: deleteTarget.id, task: '' }, null, tabs)
  return items.filter((item) => item.featureView)
})

const projectColumnHelper = createDataTableColumnHelper<Project>()
const projectColumns = projectColumnHelper.columns([
  projectColumnHelper.accessor('name', {
    header: () => m.projects_name(),
    cell: (context) => renderSnippet(projectNameCell, context),
    meta: { label: () => m.projects_name(), width: 'fill' },
    size: 240,
  }),
])
const managementColumns = projectColumnHelper.columns([
  ...projectColumns,
  projectColumnHelper.accessor('api_key_count', {
    header: () => m.projects_api_keys_count(),
    meta: {
      label: () => m.projects_api_keys_count(),
      cellClass: 'font-technical tabular-nums text-sm',
      width: 'compact',
    },
    size: 110,
  }),
  projectColumnHelper.accessor((project) => limitsLabel(project), {
    id: 'quotas',
    header: () => m.projects_quotas(),
    cell: (context) => renderSnippet(projectQuotaCell, context),
    meta: {
      label: () => m.projects_quotas(),
      cellClass: 'font-technical whitespace-nowrap text-xs text-muted-foreground tabular-nums',
      width: 'compact',
    },
    size: 180,
  }),
  projectColumnHelper.accessor((project) => (project.spend ? Number(project.spend.spent) : undefined), {
    id: 'spent',
    header: () => m.spend_spent(),
    cell: (context) => renderSnippet(projectSpendCell, context),
    meta: { label: () => m.spend_spent(), cellClass: 'font-technical tabular-nums text-sm', width: 'compact' },
    size: 120,
  }),
  projectColumnHelper.accessor('is_enabled', {
    header: () => m.common_status(),
    cell: (context) => renderSnippet(projectStatusCell, context),
    meta: { label: () => m.common_status(), width: 'compact' },
    size: 120,
  }),
  projectColumnHelper.display({
    id: 'actions',
    header: () => m.common_actions(),
    cell: (context) => renderSnippet(projectActionsCell, context),
    enableHiding: false,
    enableSorting: false,
    meta: { label: () => m.common_actions(), align: 'end', exportable: false, width: 'compact' },
    size: 64,
  }),
])

function getProjectRowId(project: Project): string {
  return project.id
}

function limitsLabel(project: Project): string {
  const rpm = m.api_keys_rpm_value({ limit: project.rpm_limit ?? m.api_key_editor_unlimited() })
  const spend =
    project.spend_limit == null ? m.api_key_editor_unlimited() : formatAmount(project.spend_limit, display.symbol)
  return `${rpm} · ${spend}`
}

function openCreate(): void {
  createName = ''
  createDescription = ''
  createEnabled = true
  createOpen = true
}

async function submitCreate(event: SubmitEvent): Promise<void> {
  event.preventDefault()
  if (creating) return
  if (!createName.trim()) {
    toast.error(m.projects_name_required())
    return
  }
  creating = true
  try {
    const created = await admin.projects.create({
      name: createName.trim(),
      description: createDescription.trim(),
      is_enabled: createEnabled,
    })
    createOpen = false
    await queryClient.invalidateQueries({ queryKey: ['projects'] })
    toast.success(m.projects_created())
    creating = false
    await goto(resolve(selectedProjectPath(created.id, page.url.searchParams)))
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    creating = false
  }
}

function handleRowClick({ event, original }: DataTableRowPointerEvent<Project>): void {
  if (event.target instanceof Element && event.target.closest('a, button, [role="button"]')) return
  void goto(resolve(detailPath(original.id)))
}

async function toggleProject(project: Project): Promise<void> {
  if (saving) return
  saving = true
  try {
    const updated = await admin.projects.update(project.id, { is_enabled: !project.is_enabled })
    queryClient.setQueryData(['project', project.id], updated)
    await queryClient.invalidateQueries({ queryKey: ['projects'] })
    toast.success(m.projects_saved())
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    saving = false
  }
}

function askDelete(project: Project): void {
  deleteTarget = project
  confirmation = ''
  conflict = undefined
  deleteOpen = true
}

async function confirmDelete(): Promise<void> {
  if (!deleteTarget || !canDeleteProject(deleteTarget) || conflict || confirmation !== deleteTarget.name || deleting)
    return
  deleting = true
  const id = deleteTarget.id
  try {
    await admin.projects.delete(id)
    deleteOpen = false
    queryClient.removeQueries({ queryKey: ['project', id] })
    await queryClient.invalidateQueries({ queryKey: ['projects'] })
    toast.success(m.projects_deleted())
  } catch (error) {
    if (isResourceConflictError(error)) {
      conflict = error
      void queryClient.invalidateQueries({ queryKey: ['projects'] })
    } else {
      toast.error(localizeBackendErrorMessage(error))
    }
  } finally {
    deleting = false
  }
}
</script>

<svelte:head><title>{title} · Stravia</title></svelte:head>

{#snippet createAction()}
  <Button onclick={openCreate}><PlusIcon data-icon="inline-start" />{m.projects_create()}</Button>
{/snippet}

{#snippet projectNameCell(context: DataTableCellContext<Project>)}
  {@const project = context.row.original}
  <div class="min-w-0">
    <div class="flex items-center gap-2">
      <a
        href={resolve(detailPath(project.id))}
        class="truncate font-medium text-foreground underline-offset-2 hover:underline">
        {project.name}
      </a>
      {#if !governance && recent.includes(project.id)}
        <Badge variant="secondary" class="shrink-0">{m.projects_recent()}</Badge>
      {/if}
      {#if project.is_default}
        <Badge variant="secondary" class="shrink-0 text-[11px]">{m.projects_default_badge()}</Badge>
      {/if}
    </div>
    {#if project.description}
      <p class="mt-0.5 truncate text-xs text-muted-foreground">{project.description}</p>
    {/if}
  </div>
{/snippet}

{#snippet projectSpendCell(context: DataTableCellContext<Project>)}
  {@const spend = context.row.original.spend}
  {spend ? formatAmount(spend.spent, display.symbol) : m.spend_not_recorded()}
{/snippet}

{#snippet projectQuotaCell(context: DataTableCellContext<Project>)}
  {limitsLabel(context.row.original)}
{/snippet}

{#snippet projectStatusCell(context: DataTableCellContext<Project>)}
  {@const project = context.row.original}
  <StatusIndicator
    compact
    label={project.is_enabled ? m.common_enabled_status() : m.common_disabled_status()}
    tone={project.is_enabled ? 'healthy' : 'neutral'} />
{/snippet}

{#snippet projectActionsCell(context: DataTableCellContext<Project>)}
  {@const project = context.row.original}
  <div class="flex justify-end">
    <DropdownMenu.Root>
      <DropdownMenu.Trigger>
        {#snippet child({ props })}
          <Button
            {...props}
            size="icon-sm"
            variant="ghost"
            aria-label={m.api_keys_more_actions_value({ name: project.name })}>
            <MoreHorizontalIcon />
          </Button>
        {/snippet}
      </DropdownMenu.Trigger>
      <DropdownMenu.Content class="w-48" align="end">
        <DropdownMenu.Group>
          <DropdownMenu.Item onSelect={() => void goto(resolve(projectPath(project.id)))}>
            {m.projects_enter()}
          </DropdownMenu.Item>
          <DropdownMenu.Item onSelect={() => void goto(resolve(detailPath(project.id)))}>
            {m.common_edit()}
          </DropdownMenu.Item>
          <DropdownMenu.Item disabled={saving} onSelect={() => void toggleProject(project)}>
            {project.is_enabled ? m.projects_disable() : m.projects_enable()}
          </DropdownMenu.Item>
        </DropdownMenu.Group>
        <DropdownMenu.Separator />
        <DropdownMenu.Group>
          {#if project.is_default}
            <DropdownMenu.Label class="whitespace-normal text-muted-foreground">
              {m.projects_delete_default_protected()}
            </DropdownMenu.Label>
          {:else}
            <DropdownMenu.Item variant="destructive" disabled={saving} onSelect={() => askDelete(project)}>
              {m.projects_delete()}
            </DropdownMenu.Item>
          {/if}
        </DropdownMenu.Group>
      </DropdownMenu.Content>
    </DropdownMenu.Root>
  </div>
{/snippet}

<div class="route-page">
  <PageHeader {title} description={governance ? m.projects_description() : undefined} actions={createAction} />

  {#if page.url.searchParams.has('unavailable')}<p role="alert">{m.projects_unavailable()}</p>{/if}
  <section class="route-section">
    {#if projectsQuery.error}
      <RequestFailure
        title={m.projects_list_failed()}
        message={localizeBackendErrorMessage(projectsQuery.error)}
        retry={() => projectsQuery.refetch()}
        retrying={projectsQuery.isFetching} />
    {:else if projectsQuery.isPending}
      <div class="flex flex-col border-y">
        {#each Array(3) as _, index (index)}
          <div class="grid grid-cols-[2fr_1fr_1fr_1fr] gap-4 border-b p-3 last:border-b-0">
            <Skeleton class="h-6" /><Skeleton class="h-6" /><Skeleton class="h-6" /><Skeleton class="h-6" />
          </div>
        {/each}
      </div>
    {:else if !projects.length}
      <p class="text-sm text-muted-foreground">{m.projects_none_available()}</p>
    {:else}
      <div class="min-h-0 flex-1">
        <DataTable
          workbench
          data={projects}
          columns={governance ? managementColumns : projectColumns}
          globalFilterEnabled
          globalFilterPlaceholder={m.projects_search()}
          globalFilterText={projectSearchText}
          labels={tableLabels}
          getRowId={getProjectRowId}
          ariaLabel={title}
          stripedRows
          stickyHeader
          stateKey={governance ? 'stravia:projects:table-v1' : undefined}
          onRowClick={handleRowClick} />
      </div>
    {/if}
  </section>
</div>

<Sheet.Root bind:open={() => createOpen, guard.openChange((next) => (createOpen = next))}>
  <Sheet.Content locked={guard.busy} class="sm:max-w-lg">
    <Sheet.Header>
      <Sheet.Title>{m.projects_create()}</Sheet.Title>
      <Sheet.Description>{m.projects_create_description()}</Sheet.Description>
    </Sheet.Header>
    <form class="flex flex-1 flex-col gap-5 overflow-y-auto px-6 py-4" onsubmit={submitCreate}>
      <fieldset class="contents" disabled={creating}>
        <Field.Group>
          <Field.Field>
            <Field.Label for="project-create-name">{m.projects_name()}</Field.Label>
            <Input
              id="project-create-name"
              bind:value={createName}
              placeholder={m.projects_name_placeholder()}
              required />
          </Field.Field>
          <Field.Field>
            <Field.Label for="project-create-description">{m.projects_description_label()}</Field.Label>
            <Textarea
              id="project-create-description"
              bind:value={createDescription}
              placeholder={m.projects_description_placeholder()}
              rows={3} />
          </Field.Field>
          <div class="flex items-center justify-between gap-4 py-1">
            <span class="text-sm font-medium">{m.common_enabled_status()}</span>
            <Switch aria-label={m.common_enabled_status()} bind:checked={createEnabled} />
          </div>
        </Field.Group>
      </fieldset>
      <div class="mt-auto flex justify-end gap-2 pt-4">
        <Button
          type="button"
          variant="outline"
          disabled={creating}
          onclick={() => guard.request(() => (createOpen = false))}>
          {m.common_cancel()}
        </Button>
        <Button type="submit" disabled={creating}>{m.projects_create()}</Button>
      </div>
    </form>
  </Sheet.Content>
</Sheet.Root>
<DraftDiscardDialog {guard} />

<AlertDialog.Root
  bind:open={
    () => deleteOpen,
    (open) => {
      if (!deleting) deleteOpen = open
    }
  }>
  {#if deleteTarget}
    <AlertDialog.Content class="max-h-[90dvh] overflow-auto wrap-anywhere">
      {#if !canDeleteProject(deleteTarget) || conflict}
        <AlertDialog.Header>
          <AlertDialog.Title>{m.projects_delete_blocked({ name: deleteTarget.name })}</AlertDialog.Title>
          <AlertDialog.Description>
            {#if deleteTarget.api_key_count}
              {m.projects_delete_has_keys({ count: deleteTarget.api_key_count })}
            {:else}
              {m.projects_delete_references()}
            {/if}
          </AlertDialog.Description>
        </AlertDialog.Header>
        {#if conflict}
          <ul class="grid gap-2 text-sm">
            {#each conflict.blockers as blocker (`${blocker.kind}:${blocker.id}`)}
              <li>
                <span class="font-medium">{blocker.label}</span> · {blocker.kind}
                {#if blocker.detail}<p class="text-muted-foreground">{blocker.detail}</p>{/if}
              </li>
            {/each}
          </ul>
        {/if}
        {#if hasKeys}
          <Button href={projectPath(deleteTarget.id, 'api-keys')} variant="outline">{m.projects_manage_keys()}</Button>
        {:else}
          {#each extensionLinks as link (link.href)}
            <Button href={link.href} variant="outline">{link.label()}</Button>
          {:else}
            <Button href={projectPath(deleteTarget.id)} variant="outline">{m.projects_enter()}</Button>
          {/each}
        {/if}
        <AlertDialog.Footer>
          <AlertDialog.Cancel>{m.common_close()}</AlertDialog.Cancel>
        </AlertDialog.Footer>
      {:else}
        <AlertDialog.Header>
          <AlertDialog.Title>{m.projects_delete_confirm_title()}</AlertDialog.Title>
          <AlertDialog.Description>
            {m.projects_delete_confirm_description({ name: deleteTarget.name })}
          </AlertDialog.Description>
        </AlertDialog.Header>
        <Field.Field>
          <Field.Label for="project-delete-name">{m.projects_delete_name()}</Field.Label>
          <Input id="project-delete-name" bind:value={confirmation} autocomplete="off" disabled={deleting} />
        </Field.Field>
        <AlertDialog.Footer>
          <AlertDialog.Cancel disabled={deleting}>{m.common_cancel()}</AlertDialog.Cancel>
          <Button
            variant="destructive"
            disabled={deleting || confirmation !== deleteTarget.name}
            onclick={confirmDelete}>
            {m.projects_delete()}
          </Button>
        </AlertDialog.Footer>
      {/if}
    </AlertDialog.Content>
  {/if}
</AlertDialog.Root>
