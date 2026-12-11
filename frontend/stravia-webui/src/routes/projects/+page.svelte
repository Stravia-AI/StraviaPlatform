<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { renderSnippet } from '@tanstack/svelte-table'
import MoreHorizontalIcon from '@lucide/svelte/icons/more-horizontal'
import PlusIcon from '@lucide/svelte/icons/plus'
import { toast } from 'svelte-sonner'

import { admin, currencyQueryOptions, isResourceConflictError } from '#lib/admin-client.js'
import type { ResourceConflictError } from '#lib/auth.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { getDataTableLabels } from '#lib/data-table-labels.js'
import { displayCurrency, formatCostAmount } from '#lib/money.js'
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
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import * as Sheet from '#lib/components/ui/sheet/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'
import { Textarea } from '#lib/components/ui/textarea/index.js'

const queryClient = useQueryClient()
const projectsQuery = createQuery(() => ({ queryKey: ['projects'], queryFn: admin.projects.list }))
const currencyQuery = createQuery(() => currencyQueryOptions())
const display = $derived(displayCurrency(currencyQuery.data ?? null))
const projects = $derived(projectsQuery.data ?? [])
const tableLabels = $derived(getDataTableLabels())

let createOpen = $state(false)
let createName = $state('')
let createDescription = $state('')
let createEnabled = $state(true)
let createRpmLimit = $state<string | number | null>('')
let createSpendLimit = $state('')
let creating = $state(false)

let deleteTarget = $state<Project>()
let deleteOpen = $state(false)
let deleting = $state(false)
let conflictOpen = $state(false)
let conflictTitle = $state('')
let conflictMessage = $state('')
let conflictBlockers = $state<ResourceConflictError['blockers']>([])

const projectColumnHelper = createDataTableColumnHelper<Project>()
const projectColumns = projectColumnHelper.columns([
  projectColumnHelper.accessor('name', {
    header: () => m.projects_name(),
    cell: (context) => renderSnippet(projectNameCell, context),
    meta: { label: () => m.projects_name(), width: 'fill' },
    size: 240,
  }),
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
    meta: {
      label: () => m.projects_quotas(),
      cellClass: 'font-technical whitespace-nowrap text-xs text-muted-foreground tabular-nums',
      width: 'compact',
    },
    size: 180,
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
    project.spend_available == null
      ? m.api_key_editor_unlimited()
      : formatCostAmount(project.spend_available, display.symbol)
  return `${rpm} · ${spend}`
}

function openCreate(): void {
  createName = ''
  createDescription = ''
  createEnabled = true
  createRpmLimit = ''
  createSpendLimit = ''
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
    const rpmText = String(createRpmLimit ?? '').trim()
    const spendText = String(createSpendLimit ?? '').trim()
    const created = await admin.projects.create({
      name: createName.trim(),
      description: createDescription.trim(),
      is_enabled: createEnabled,
      rpm_limit: rpmText ? Number(rpmText) : null,
      spend_limit: spendText || null,
    })
    createOpen = false
    await queryClient.invalidateQueries({ queryKey: ['projects'] })
    toast.success(m.projects_created())
    await goto(resolve('/projects/[id]', { id: created.id }))
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    creating = false
  }
}

function handleRowClick({ event, original }: DataTableRowPointerEvent<Project>): void {
  if (event.target instanceof Element && event.target.closest('a, button, [role="button"]')) return
  void goto(resolve('/projects/[id]', { id: original.id }))
}

function askDelete(project: Project): void {
  if (project.is_default) {
    toast.error(m.projects_delete_default_protected())
    return
  }
  deleteTarget = project
  deleteOpen = true
}

async function confirmDelete(): Promise<void> {
  if (!deleteTarget || deleting) return
  deleting = true
  try {
    await admin.projects.delete(deleteTarget.id)
    deleteOpen = false
    deleteTarget = undefined
    await queryClient.invalidateQueries({ queryKey: ['projects'] })
    toast.success(m.projects_deleted())
  } catch (error) {
    if (isResourceConflictError(error)) {
      deleteOpen = false
      conflictTitle = m.projects_delete()
      conflictMessage = localizeBackendErrorMessage(error)
      conflictBlockers = error.blockers
      conflictOpen = true
    } else {
      toast.error(localizeBackendErrorMessage(error))
    }
  } finally {
    deleting = false
  }
}
</script>

<svelte:head><title>{m.projects_title()} · Stravia</title></svelte:head>

{#snippet createAction()}
  <Button onclick={openCreate}><PlusIcon data-icon="inline-start" />{m.projects_create()}</Button>
{/snippet}

{#snippet projectNameCell(context: DataTableCellContext<Project>)}
  {@const project = context.row.original}
  <div class="min-w-0">
    <div class="flex items-center gap-2">
      <a
        href={resolve('/projects/[id]', { id: project.id })}
        class="truncate font-medium text-foreground underline-offset-2 hover:underline">
        {project.name}
      </a>
      {#if project.is_default}
        <Badge variant="secondary" class="shrink-0 text-[11px]">{m.projects_default_badge()}</Badge>
      {/if}
    </div>
    {#if project.description}
      <p class="mt-0.5 truncate text-xs text-muted-foreground">{project.description}</p>
    {/if}
  </div>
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
          <DropdownMenu.Item onSelect={() => void goto(resolve('/projects/[id]', { id: project.id }))}>
            {m.common_edit()}
          </DropdownMenu.Item>
        </DropdownMenu.Group>
        {#if !project.is_default}
          <DropdownMenu.Separator />
          <DropdownMenu.Group>
            <DropdownMenu.Item
              variant="destructive"
              disabled={project.api_key_count > 0}
              onSelect={() => askDelete(project)}>
              {m.projects_delete()}
            </DropdownMenu.Item>
          </DropdownMenu.Group>
        {/if}
      </DropdownMenu.Content>
    </DropdownMenu.Root>
  </div>
{/snippet}

<div class="route-page">
  <PageHeader title={m.projects_title()} description={m.projects_description()} actions={createAction} />

  <section class="route-section">
    {#if projectsQuery.error}
      <RequestFailure
        title={m.projects_title()}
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
    {:else}
      <div class="route-desktop-table min-h-0 flex-1">
        <DataTable
          workbench
          data={projects}
          columns={projectColumns}
          labels={tableLabels}
          getRowId={getProjectRowId}
          ariaLabel={m.projects_title()}
          stripedRows
          stickyHeader
          stateKey="stravia:projects:table-v1"
          onRowClick={handleRowClick} />
      </div>
    {/if}
  </section>
</div>

<Sheet.Root bind:open={createOpen}>
  <Sheet.Content class="sm:max-w-lg">
    <Sheet.Header>
      <Sheet.Title>{m.projects_create()}</Sheet.Title>
      <Sheet.Description>{m.projects_create_description()}</Sheet.Description>
    </Sheet.Header>
    <form class="flex flex-1 flex-col gap-5 overflow-y-auto px-6 py-4" onsubmit={submitCreate}>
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
          <Switch bind:checked={createEnabled} />
        </div>
        <Field.Field size="number">
          <Field.Label for="project-create-rpm">{m.projects_rpm_limit()}</Field.Label>
          <InputGroup.Root>
            <InputGroup.Input
              id="project-create-rpm"
              bind:value={createRpmLimit}
              min="1"
              step="1"
              type="number"
              placeholder={m.api_key_editor_unlimited()} />
            <InputGroup.Addon align="inline-end">
              <InputGroup.Text class="font-technical text-xs">{m.api_key_editor_rpm_unit()}</InputGroup.Text>
            </InputGroup.Addon>
          </InputGroup.Root>
        </Field.Field>
        <Field.Field>
          <Field.Label for="project-create-spend">{m.projects_spend_limit()}</Field.Label>
          <InputGroup.Root>
            <InputGroup.Addon align="inline-start">
              <InputGroup.Text class="font-technical">{display.symbol}</InputGroup.Text>
            </InputGroup.Addon>
            <InputGroup.Input
              id="project-create-spend"
              bind:value={createSpendLimit}
              inputmode="decimal"
              class="font-technical"
              placeholder={m.api_key_editor_unlimited()}
              autocomplete="off" />
          </InputGroup.Root>
        </Field.Field>
      </Field.Group>
      <div class="mt-auto flex justify-end gap-2 pt-4">
        <Button type="button" variant="outline" onclick={() => (createOpen = false)}>
          {m.common_cancel()}
        </Button>
        <Button type="submit" disabled={creating}>{m.projects_create()}</Button>
      </div>
    </form>
  </Sheet.Content>
</Sheet.Root>

<AlertDialog.Root bind:open={deleteOpen}>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>{m.projects_delete_confirm_title()}</AlertDialog.Title>
      <AlertDialog.Description>
        {m.projects_delete_confirm_description({ name: deleteTarget?.name ?? '' })}
      </AlertDialog.Description>
    </AlertDialog.Header>
    <AlertDialog.Footer>
      <AlertDialog.Cancel disabled={deleting}>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action variant="destructive" disabled={deleting} onclick={() => void confirmDelete()}>
        {m.projects_delete()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>

<AlertDialog.Root bind:open={conflictOpen}>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>{conflictTitle}</AlertDialog.Title>
      <AlertDialog.Description>{conflictMessage}</AlertDialog.Description>
    </AlertDialog.Header>
    {#if conflictBlockers.length > 0}
      <ul class="space-y-1 text-sm">
        {#each conflictBlockers as blocker (blocker.id)}
          <li class="flex items-center justify-between rounded border px-3 py-1.5">
            <span class="truncate font-medium">{blocker.label}</span>
            <span class="font-technical text-xs text-muted-foreground">{blocker.kind}</span>
          </li>
        {/each}
      </ul>
    {/if}
    <AlertDialog.Footer>
      <AlertDialog.Action onclick={() => (conflictOpen = false)}>{m.common_close()}</AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>
