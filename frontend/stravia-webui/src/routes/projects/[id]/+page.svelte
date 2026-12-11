<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { page } from '$app/state'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import PlusIcon from '@lucide/svelte/icons/plus'
import Trash2Icon from '@lucide/svelte/icons/trash-2'
import { toast } from 'svelte-sonner'

import {
  admin,
  capabilitiesQueryOptions,
  isResourceConflictError,
} from '#lib/admin-client.js'
import type { ResourceConflictError } from '#lib/auth.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { capabilityStatus } from '#lib/capability-status.js'
import { ensureBuildExtensionsRegistered } from '#lib/extensions/index.js'
import { isAnyMediaGenerationEnabled } from '#lib/media-generation.js'
import type { ApiKey, Project } from '#lib/types.js'
import ApiKeyEditor from '#lib/components/api-key-editor.svelte'
import ExtensionSlot from '#lib/components/extension-slot.svelte'
import PageHeader from '#lib/components/page-header.svelte'
import ProjectOverviewTab from '#lib/components/project-overview-tab.svelte'
import ProjectAdvancedFeaturesTab from '#lib/components/project-advanced-features-tab.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Card from '#lib/components/ui/card/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import * as Tabs from '#lib/components/ui/tabs/index.js'

const extensions = ensureBuildExtensionsRegistered()
const queryClient = useQueryClient()
const projectId = $derived(page.params.id ?? '')

const capabilitiesQuery = createQuery(() => capabilitiesQueryOptions())
const capabilities = $derived(capabilitiesQuery.data?.capabilities ?? [])
const extensionTabs = $derived(extensions.activeProjectDetailTabs(capabilities))

const projectQuery = createQuery(() => ({
  queryKey: ['project', projectId],
  queryFn: () => admin.projects.get(projectId),
  enabled: Boolean(projectId),
}))
const apiKeysQuery = createQuery(() => ({
  queryKey: ['api-keys', { projectId }],
  queryFn: () => admin.apiKeys.listByProject(projectId),
  enabled: Boolean(projectId),
}))
const modelsQuery = createQuery(() => ({ queryKey: ['models'], queryFn: admin.models.list }))
const webSearchQuery = createQuery(() => ({ queryKey: ['web-search-config'], queryFn: admin.webSearch.config.get }))
const mediaUnderstandingQuery = createQuery(() => ({
  queryKey: ['media-understanding-config'],
  queryFn: admin.mediaUnderstanding.get,
}))
const mediaGenerationQuery = createQuery(() => ({
  queryKey: ['media-generation-config'],
  queryFn: admin.mediaGeneration.config.get,
}))

const webSearchStatus = $derived(capabilityStatus(webSearchQuery, (config) => config.enabled))
const mediaUnderstandingStatus = $derived(
  capabilityStatus(mediaUnderstandingQuery, (config) => config.image.enabled || config.audio.enabled),
)
const mediaGenerationStatus = $derived(capabilityStatus(mediaGenerationQuery, isAnyMediaGenerationEnabled))

const project = $derived(projectQuery.data)
const projectApiKeys = $derived(apiKeysQuery.data ?? [])
const models = $derived(modelsQuery.data ?? [])

const validViews = $derived(['overview', 'features', 'api-keys', ...extensionTabs.map((tab) => tab.view)])
const requestedView = $derived(page.url.searchParams.get('view') ?? 'overview')
const activeView = $derived(validViews.includes(requestedView) ? requestedView : 'overview')

let deleteOpen = $state(false)
let deleting = $state(false)
let conflictOpen = $state(false)
let conflictTitle = $state('')
let conflictMessage = $state('')
let conflictBlockers = $state<ResourceConflictError['blockers']>([])

let keyEditorOpen = $state(false)
let editingKey = $state<ApiKey>()
let keyEditorSession = $state(0)

function selectView(nextView: string): void {
  const url = new URL(page.url.href)
  if (nextView === 'overview') {
    url.searchParams.delete('view')
  } else {
    url.searchParams.set('view', nextView)
  }
  void goto(`${url.pathname}${url.search}`, { replaceState: true })
}

async function confirmDelete(): Promise<void> {
  if (!project || deleting) return
  deleting = true
  try {
    await admin.projects.delete(project.id)
    deleteOpen = false
    await queryClient.invalidateQueries({ queryKey: ['projects'] })
    toast.success(m.projects_deleted())
    await goto(resolve('/projects'))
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

function openKeyEditor(apiKey?: ApiKey): void {
  editingKey = apiKey
  keyEditorSession += 1
  keyEditorOpen = true
}

function canDeleteProject(target: Project): boolean {
  return !target.is_default && target.api_key_count === 0
}
</script>

<svelte:head><title>{project?.name ?? m.projects_detail_title()} · Stravia</title></svelte:head>

{#snippet headerActions()}
  {#if project}
    <div class="flex items-center gap-2">
      {#if project.is_default}
        <Badge variant="secondary">{m.projects_default_badge()}</Badge>
      {/if}
      <StatusIndicator
        compact
        label={project.is_enabled ? m.common_enabled_status() : m.common_disabled_status()}
        tone={project.is_enabled ? 'healthy' : 'neutral'} />
      {#if !project.is_default}
        <Button
          variant="outline"
          size="sm"
          disabled={!canDeleteProject(project)}
          title={project.api_key_count > 0
            ? m.projects_delete_has_keys({ count: project.api_key_count })
            : m.projects_delete()}
          onclick={() => (deleteOpen = true)}>
          <Trash2Icon data-icon="inline-start" />{m.projects_delete()}
        </Button>
      {/if}
    </div>
  {/if}
{/snippet}

<div class="route-page">
  {#if projectQuery.error}
    <PageHeader title={m.projects_detail_title()} />
    <RequestFailure
      title={m.projects_not_found()}
      message={localizeBackendErrorMessage(projectQuery.error)}
      retry={() => projectQuery.refetch()}
      retrying={projectQuery.isFetching} />
  {:else if projectQuery.isPending || !project}
    <PageHeader title={m.projects_detail_title()} />
    <div class="space-y-4 py-4">
      <Skeleton class="h-10 w-72" />
      <Skeleton class="h-48 w-full" />
    </div>
  {:else}
    <PageHeader title={project.name} description={project.description || undefined} actions={headerActions} />

    <Tabs.Root value={activeView} onValueChange={selectView} class="flex flex-1 flex-col gap-5">
      <Tabs.List>
        <Tabs.Trigger value="overview">{m.projects_tab_overview()}</Tabs.Trigger>
        <Tabs.Trigger value="features">{m.projects_tab_features()}</Tabs.Trigger>
        <Tabs.Trigger value="api-keys">
          {m.projects_tab_api_keys()}
          <Badge variant="secondary" class="ms-1.5 text-[11px]">{project.api_key_count}</Badge>
        </Tabs.Trigger>
        {#each extensionTabs as tab (tab.id)}
          {@const badge = tab.badge?.(project)}
          <Tabs.Trigger value={tab.view}>
            {tab.label()}
            {#if badge !== null && badge !== undefined && badge !== ''}
              <Badge variant="secondary" class="ms-1.5 text-[11px]">{badge}</Badge>
            {/if}
          </Tabs.Trigger>
        {/each}
      </Tabs.List>

      <Tabs.Content value="overview" class="max-w-2xl space-y-6">
        <ProjectOverviewTab {project} {models} />
      </Tabs.Content>

      <Tabs.Content value="features" class="max-w-3xl space-y-6">
        <ProjectAdvancedFeaturesTab {project} {capabilities} />
      </Tabs.Content>

      <Tabs.Content value="api-keys" class="space-y-4">
        <div class="flex items-start justify-between gap-4">
          <div>
            <h2 class="text-base font-medium">{m.projects_api_keys_heading()}</h2>
            <p class="mt-1 text-sm text-muted-foreground">{m.projects_api_keys_description()}</p>
          </div>
          <Button size="sm" onclick={() => openKeyEditor()}>
            <PlusIcon data-icon="inline-start" />{m.common_create_api_key()}
          </Button>
        </div>

        {#if apiKeysQuery.isPending}
          <Skeleton class="h-24 w-full" />
        {:else if projectApiKeys.length === 0}
          <p class="rounded-md border border-dashed p-6 text-center text-sm text-muted-foreground">
            {m.projects_api_keys_empty()}
          </p>
        {:else}
          <div class="divide-y rounded-md border">
            {#each projectApiKeys as apiKey (apiKey.id)}
              <div class="flex items-center justify-between gap-4 px-4 py-3">
                <div class="min-w-0">
                  <button
                    type="button"
                    class="truncate text-sm font-medium hover:underline"
                    onclick={() => openKeyEditor(apiKey)}>
                    {apiKey.name}
                  </button>
                  <p class="font-technical mt-0.5 text-xs text-muted-foreground">{apiKey.id}</p>
                </div>
                <StatusIndicator
                  compact
                  label={apiKey.is_enabled ? m.common_enabled_status() : m.common_disabled_status()}
                  tone={apiKey.is_enabled ? 'healthy' : 'neutral'} />
              </div>
            {/each}
          </div>
        {/if}
      </Tabs.Content>

      {#each extensionTabs as tab (tab.id)}
        <Tabs.Content value={tab.view}>
          {#await tab.component() then mod}
            {@const ExtensionTabComponent = mod.default}
            <ExtensionTabComponent {project} {capabilities} />
          {/await}
        </Tabs.Content>
      {/each}

      <div>
        <ExtensionSlot slot="project-detail:tabs" {capabilities} props={{ project, capabilities }} />
      </div>
    </Tabs.Root>
  {/if}
</div>

{#if project}
  {#key keyEditorSession}
    <ApiKeyEditor
      bind:open={keyEditorOpen}
      apiKey={editingKey}
      defaultProjectId={project.id}
      {models}
      {webSearchStatus}
      {mediaUnderstandingStatus}
      {mediaGenerationStatus}
      onSaved={async () => {
        await Promise.all([
          queryClient.invalidateQueries({ queryKey: ['project', project.id] }),
          queryClient.invalidateQueries({ queryKey: ['api-keys', { projectId: project.id }] }),
        ])
      }} />
  {/key}
{/if}

<AlertDialog.Root bind:open={deleteOpen}>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>{m.projects_delete_confirm_title()}</AlertDialog.Title>
      <AlertDialog.Description>
        {m.projects_delete_confirm_description({ name: project?.name ?? '' })}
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
