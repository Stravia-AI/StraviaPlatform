<script lang="ts">
import { snapshotStale } from '#lib/resource-writes.js'
import SpendFields from '#lib/components/spend-fields.svelte'
import { spendRefresh, spendChanges, spendDraft } from '#lib/spend.js'
import { createSpendEditor } from '#lib/spend-editor.svelte.js'
import ProjectEntryList from '#lib/components/project-entry-list.svelte'
import RoutePage from '@dawnroof/ui/components/route-page'
import * as m from '#lib/paraglide/messages.js'
import FormSheet from '#lib/components/form-sheet.svelte'
import { recentProjectIds } from '#lib/project-selection.js'
import { canDeleteProject, projectPath } from '#lib/project-workspace.js'
import { page } from '$app/state'
import { goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import MoreHorizontalIcon from '@lucide/svelte/icons/more-horizontal'
import PlusIcon from '@lucide/svelte/icons/plus'
import { toast } from 'svelte-sonner'

import { hasPermission } from '#lib/session-permissions.js'
import { adminPath } from '#lib/admin-workspace.js'
import { selectedProjectPath } from '#lib/workspace-bookmarks.js'
import { projectNavigation } from '#lib/project-navigation.js'
import { recoverCommittedProject, refreshProject } from '#lib/project-commit.js'
import { ensureBuildExtensionsRegistered } from '#lib/extensions/index.js'
import { admin, capabilitiesQueryOptions, isResourceConflictError } from '#lib/admin-client.js'
import type { ResourceConflictError } from '#lib/auth.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import ProjectManagementList from '#lib/components/project-management-list.svelte'
import type { Project } from '#lib/types.js'
import PageHeader from '@dawnroof/ui/components/page-header'
import RequestFailure from '#lib/components/request-failure.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'
import * as Empty from '#lib/components/ui/empty/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'
import { Textarea } from '#lib/components/ui/textarea/index.js'

let { governance = false }: { governance?: boolean } = $props()
const title = $derived(governance ? m.projects_title() : m.projects_all())
const recent = recentProjectIds()
const queryClient = useQueryClient()
const projectsQuery = createQuery(() => ({
  queryKey: ['projects'],
  queryFn: admin.projects.list,
  staleTime: 0,
  ...spendRefresh,
}))
const stale = $derived(snapshotStale(queryClient, ['projects'], projectsQuery))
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

const capabilities = createQuery(() => capabilitiesQueryOptions())
const canManage = $derived(hasPermission(capabilities.data, 'project:write'))
let createOpen = $state(page.url.searchParams.get('create') === '1')
let createName = $state('')
let createDescription = $state('')
let createEnabled = $state(true)
let creating = $state(false)
let quota = $state(spendDraft())
const spend = createSpendEditor(
  () => quota,
  () => canManage && createOpen,
)
let createError = $state('')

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
const extensionLinks = $derived.by(() => {
  if (!conflict || !deleteTarget) return []
  const tabs = extensions.activeProjectDetailTabs(capabilities.data?.capabilities ?? [])
  const { items } = projectNavigation({ id: deleteTarget.id, task: '' }, null, tabs)
  return items.filter((item) => item.featureView)
})

function openCreate(): void {
  createName = ''
  createDescription = ''
  createEnabled = true
  quota = spendDraft()
  createError = ''
  createOpen = true
}

async function submitCreate(): Promise<void> {
  createError = ''
  if (stale || creating) return
  if (!createName.trim()) {
    createError = m.projects_name_required()
    return
  }
  const issue = spend.issue
  if (issue) {
    createError = issue
    return
  }
  creating = true
  try {
    const created = await admin.projects.create({
      name: createName.trim(),
      description: createDescription.trim(),
      is_enabled: createEnabled,
      ...spendChanges(quota),
    })
    createOpen = false
    if ((await refreshProject(queryClient, { action: 'create' })) === 'stale')
      return void toast.warning(m.projects_refresh_failed())
    toast.success(m.projects_created())
    creating = false
    await goto(resolve(selectedProjectPath(created.id, page.url.searchParams)))
  } catch (error) {
    const result = await recoverCommittedProject(error, queryClient, { action: 'create' }, () => {
      createOpen = false
    })
    if (result === 'uncommitted') createError = localizeBackendErrorMessage(error)
    else toast.warning(result === 'stale' ? m.projects_refresh_failed() : m.projects_committed_read_failed())
  } finally {
    creating = false
  }
}

async function toggleProject(project: Project): Promise<void> {
  if (stale || saving) return
  saving = true
  try {
    const updated = await admin.projects.update(project.id, { is_enabled: !project.is_enabled })
    queryClient.setQueryData(['project', project.id], updated)
    if ((await refreshProject(queryClient, { action: 'update', id: project.id })) === 'stale')
      return void toast.warning(m.projects_refresh_failed())
    toast.success(m.projects_saved())
  } catch (error) {
    const result = await recoverCommittedProject(error, queryClient, { action: 'update', id: project.id }, () => {
      toast.warning(m.projects_committed_read_failed())
    })
    if (result === 'uncommitted') toast.error(localizeBackendErrorMessage(error))
    else if (result === 'stale') toast.warning(m.projects_refresh_failed())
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
  if (
    stale ||
    !deleteTarget ||
    !canDeleteProject(deleteTarget) ||
    conflict ||
    confirmation !== deleteTarget.name ||
    deleting
  )
    return
  deleting = true
  const id = deleteTarget.id
  try {
    await admin.projects.delete(id)
    deleteOpen = false
    const result = await refreshProject(queryClient, { action: 'delete', id })
    if (result === 'stale') toast.warning(m.projects_deleted_refresh_failed())
    else toast.success(m.projects_deleted())
  } catch (error) {
    const result = await recoverCommittedProject(error, queryClient, { action: 'delete', id }, () => {
      deleteOpen = false
    })
    if (result !== 'uncommitted') {
      toast.warning(result === 'stale' ? m.projects_deleted_refresh_failed() : m.projects_deleted_notification_failed())
      return
    }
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
  {#if canManage}<Button disabled={stale} onclick={openCreate}>
      <PlusIcon data-icon="inline-start" />{m.projects_create()}
    </Button>{/if}
{/snippet}

{#snippet projectActions(project: Project)}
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
          <DropdownMenu.Item disabled={stale || saving} onSelect={() => void toggleProject(project)}>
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
            <DropdownMenu.Item variant="destructive" disabled={stale || saving} onSelect={() => askDelete(project)}>
              {m.projects_delete()}
            </DropdownMenu.Item>
          {/if}
        </DropdownMenu.Group>
      </DropdownMenu.Content>
    </DropdownMenu.Root>
  </div>
{/snippet}

<RoutePage
  variant={governance ? 'table' : 'workspace'}
  resource={governance ? 'list' : 'entry'}
  empty={!projectsQuery.isPending && !projectsQuery.error && !projects.length}>
  <PageHeader {title} actions={createAction} />

  {#if page.url.searchParams.has('unavailable')}<p role="alert">{m.projects_unavailable()}</p>{/if}
  <section class={['route-section', governance && 'route-table-workspace gap-3']}>
    {#if stale}<p role="alert">{m.projects_snapshot_stale()}</p>{/if}
    {#if projectsQuery.error}
      <RequestFailure
        title={m.projects_list_failed()}
        message={localizeBackendErrorMessage(projectsQuery.error)}
        retry={() => projectsQuery.refetch()}
        retrying={projectsQuery.isFetching} />
    {/if}
    {#if projectsQuery.isPending}
      <div class="flex flex-col border-y" role="status" aria-label={m.common_loading()}>
        {#each Array(3) as _, index (index)}
          <div class="grid grid-cols-[2fr_1fr_1fr_1fr] gap-4 border-b p-3 last:border-b-0">
            <Skeleton class="h-6" /><Skeleton class="h-6" /><Skeleton class="h-6" /><Skeleton class="h-6" />
          </div>
        {/each}
      </div>
    {:else if !projects.length && !projectsQuery.error}
      <Empty.Root class="mx-auto my-auto w-full max-w-xl border-0 py-10">
        <Empty.Header>
          <Empty.Title>{canManage ? m.projects_none_available() : m.projects_request_access()}</Empty.Title>
          {#if !canManage}<Button href={resolve('/account')} variant="outline">
              {m.account_personal_settings()}
            </Button>{/if}
        </Empty.Header>
      </Empty.Root>
    {:else if projects.length && !governance}
      <ProjectEntryList {projects} {recent} {detailPath} />
    {:else if projects.length && governance}
      <ProjectManagementList {projects} {detailPath} actions={projectActions} />
    {/if}
  </section>
</RoutePage>

{#if canManage}
  <FormSheet
    bind:open={createOpen}
    title={m.projects_create()}
    description={m.projects_create_description()}
    draft={() => [createName, createDescription, createEnabled, quota]}
    saving={creating}
    error={createError}
    submitLabel={m.projects_create()}
    submitDisabled={stale || !!spend.issue}
    onsubmit={submitCreate}>
    <Field.Group>
      <Field.Field>
        <Field.Label for="project-create-name">{m.projects_name()}</Field.Label>
        <Input id="project-create-name" bind:value={createName} placeholder={m.projects_name_placeholder()} required />
      </Field.Field>
      <Field.Field>
        <Field.Label for="project-create-description">{m.projects_description_label()}</Field.Label>
        <Textarea
          id="project-create-description"
          bind:value={createDescription}
          placeholder={m.projects_description_placeholder()}
          rows={3} />
      </Field.Field>
      <SpendFields id="project-create-spend" projectBudget bind:draft={quota} editor={spend} />
      <div class="flex items-center justify-between gap-4 py-1">
        <span class="text-sm font-medium">{m.common_enabled_status()}</span>
        <Switch aria-label={m.common_enabled_status()} bind:checked={createEnabled} />
      </div>
    </Field.Group>
  </FormSheet>
{/if}

<AlertDialog.Root bind:open={deleteOpen} pending={deleting}>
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
            disabled={stale || deleting || confirmation !== deleteTarget.name}
            onclick={confirmDelete}>
            {m.projects_delete()}
          </Button>
        </AlertDialog.Footer>
      {/if}
    </AlertDialog.Content>
  {/if}
</AlertDialog.Root>
