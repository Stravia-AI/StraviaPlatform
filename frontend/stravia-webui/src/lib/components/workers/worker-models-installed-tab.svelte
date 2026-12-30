<script lang="ts">
import { needsVerification } from '#lib/resource-writes.js'
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'
import { useQueryClient } from '@tanstack/svelte-query'
import ArrowUpCircleIcon from '@lucide/svelte/icons/arrow-up-circle'
import BookOpenIcon from '@lucide/svelte/icons/book-open'
import FolderInputIcon from '@lucide/svelte/icons/folder-input'
import HardDriveIcon from '@lucide/svelte/icons/hard-drive'
import Link2Icon from '@lucide/svelte/icons/link-2'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import SearchIcon from '@lucide/svelte/icons/search'
import SlidersHorizontalIcon from '@lucide/svelte/icons/sliders-horizontal'
import Trash2Icon from '@lucide/svelte/icons/trash-2'
import { toast } from 'svelte-sonner'
import { onDestroy } from 'svelte'
import { SvelteSet } from 'svelte/reactivity'

import { admin, isResourceConflictError, workerWriteGuard, runWorkerWrite } from '#lib/admin-client.js'
import TechnicalDetails from '#lib/components/technical-details.svelte'
import { backendErrorDetail, localizeBackendErrorMessage } from '#lib/backend-error.js'
import { formatBytes } from '#lib/format.js'
import type { Route } from '#lib/types/route.js'
import type {
  ModelCheckUpdateResponse,
  ResourceBlocker,
  WorkerDetailView,
  WorkerModelInventoryItem,
  WorkerModelSourceKind,
} from '#lib/types/worker.js'
import { licenseClassPresentation, type ModelCardTarget } from '#lib/worker-models-workspace.js'
import {
  localizeWorkerTaskErrorCode,
  TEXT_ENGINE,
  isTextPurpose,
  textCapabilityLabels,
  textModelMetadata,
  workerBindingBlocker,
} from '#lib/worker-text.js'
import WorkerModelConfigSheet from './worker-model-config-sheet.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import ResourceConflictDialog from '#lib/components/ResourceConflictDialog.svelte'
import StatusIndicator from '@dawnroof/ui/components/status-indicator'
import TechnicalValue from '#lib/components/technical-value.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Checkbox } from '#lib/components/ui/checkbox/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

interface Props {
  worker: WorkerDetailView
  routes: Route[]
  enqueueing: boolean
  models: WorkerModelInventoryItem[]
  isPending: boolean
  isFetching: boolean
  isError: boolean
  error: unknown
  onRefetch: () => void | Promise<unknown>
  onOpenImportLocal: () => void
  onOpenBindRoute: (model: WorkerModelInventoryItem) => void
  onOpenModelCard: (target: ModelCardTarget) => void
  onDownloadUpdate: (model: WorkerModelInventoryItem, update: ModelCheckUpdateResponse) => void
  onGoToDiscover: () => void
}

let {
  worker,
  routes,
  enqueueing,
  models,
  isPending,
  isFetching,
  isError,
  error,
  onRefetch,
  onOpenImportLocal,
  onOpenBindRoute,
  onOpenModelCard,
  onDownloadUpdate,
  onGoToDiscover,
}: Props = $props()

const queryClient = useQueryClient()
const modelLocked = workerWriteGuard(queryClient, 'worker-models')
const verifying = $derived(modelLocked(worker.id))
const isOnline = $derived(worker.connection_state === 'online' && worker.admin_state !== 'revoked')

const boundRoutesByModelKey = $derived.by(() => {
  const map: Record<string, Route[]> = {}
  for (const route of routes) {
    for (const target of route.targets) {
      if (target.backend_kind === 'worker' && target.worker_id === worker.id) {
        const key = `${target.engine_id}::${target.model}`
        const list = map[key]
        if (list) {
          if (!list.some((r) => r.model_id === route.model_id)) list.push(route)
        } else {
          map[key] = [route]
        }
      }
    }
  }
  return map
})

let search = $state('')
let engineFilter = $state('all')

const engineOptions = $derived.by(() => {
  const seen: Record<string, true> = {}
  const list: string[] = []
  for (const item of models) {
    if (!seen[item.engine_id]) {
      seen[item.engine_id] = true
      list.push(item.engine_id)
    }
  }
  return list.sort()
})

const filteredModels = $derived.by(() => {
  const q = search.trim().toLowerCase()
  return models.filter((item) => {
    if (engineFilter !== 'all' && item.engine_id !== engineFilter) return false
    if (!q) return true
    const hay = [
      item.model_id,
      item.display_name ?? '',
      item.engine_id,
      item.source?.source_repo ?? '',
      ...(item.capabilities.supported_purposes ?? []),
      ...(item.capabilities.languages ?? []),
    ]
      .join(' ')
      .toLowerCase()
    return hay.includes(q)
  })
})

const totalDiskBytes = $derived(models.reduce((acc, item) => acc + Math.max(0, item.disk_bytes || 0), 0))

// Config Sheet
let configModel = $state.raw<WorkerModelInventoryItem | null>(null)
let configOpen = $state(false)

function openConfig(item: WorkerModelInventoryItem): void {
  configModel = item
  configOpen = true
}

// Check Update per model
const checkingUpdates = new SvelteSet<string>()
let updateResultByKey = $state.raw<Record<string, ModelCheckUpdateResponse>>({})
let disposed = false
onDestroy(() => {
  disposed = true
})

function updateKey(item: WorkerModelInventoryItem): string {
  const source = item.source
  return JSON.stringify([
    item.engine_id,
    item.model_id,
    source?.source_kind,
    source?.source_repo,
    source?.source_revision,
    source?.manifest_digest,
  ])
}

async function handleCheckUpdate(item: WorkerModelInventoryItem): Promise<void> {
  const key = updateKey(item)
  if (checkingUpdates.has(key)) return
  checkingUpdates.add(key)
  const current = () =>
    !disposed &&
    models.some(
      (model) => model.engine_id === item.engine_id && model.model_id === item.model_id && updateKey(model) === key,
    )
  try {
    const res = await admin.workers.models.checkUpdate(worker.id, item.engine_id, item.model_id)
    if (!current()) return
    updateResultByKey = { ...updateResultByKey, [key]: res }
    if (res.has_update) {
      toast.info(m.workers_models_update_found_toast({ name: item.display_name || item.model_id }))
    } else {
      toast.success(m.workers_models_up_to_date_toast({ name: item.display_name || item.model_id }))
    }
  } catch (err) {
    if (current()) toast.error(localizeBackendErrorMessage(err))
  } finally {
    checkingUpdates.delete(key)
  }
}

// Uninstall + 409 ResourceConflictDialog
let deleteTarget = $state<WorkerModelInventoryItem | null>(null)
let deleteConfirmOpen = $state(false)
let deleteRunGc = $state(true)
let deleting = $state(false)

let conflictOpen = $state(false)
let conflictTarget = $state<WorkerModelInventoryItem | null>(null)
let conflictBlockers = $state<ResourceBlocker[]>([])
let conflictRetrying = $state(false)

function closeDelete() {
  deleteConfirmOpen = false
  deleteTarget = null
}
function closeConflict() {
  conflictOpen = false
  conflictTarget = null
  conflictBlockers = []
}
function askDelete(item: WorkerModelInventoryItem): void {
  if (verifying || deleting || conflictRetrying) return
  closeConflict()
  deleteTarget = item
  deleteRunGc = true
  deleteConfirmOpen = true
}
async function executeDelete(item: WorkerModelInventoryItem, fromConflict = false) {
  if (verifying || deleting || conflictRetrying) return
  if (fromConflict) conflictRetrying = true
  else deleting = true
  try {
    await runWorkerWrite(queryClient, 'worker-models', worker.id, async () => {
      await admin.workers.models.delete(worker.id, item.engine_id, item.model_id, { run_gc: deleteRunGc })
      closeDelete()
      closeConflict()
      void queryClient.invalidateQueries({ queryKey: ['worker', worker.id] })
      if (!disposed) toast.success(m.workers_models_delete_success({ name: item.display_name || item.model_id }))
    })
  } catch (err) {
    if (disposed) return
    if (needsVerification(err)) {
      closeDelete()
      closeConflict()
    } else if (isResourceConflictError(err)) {
      closeDelete()
      conflictTarget = item
      conflictBlockers = err.blockers
      conflictOpen = true
      return
    }
    toast.error(localizeBackendErrorMessage(err))
  } finally {
    deleting = false
    conflictRetrying = false
  }
}

// Storage GC dialog (preview dry-run + execute)
let gcDialogOpen = $state(false)
let gcLoading = $state(false)
let gcRunning = $state(false)
let gcGeneration = 0
let gcPreview = $state.raw<{
  reclaimed_bytes: number
  removed_blob_count: number
  removed_staging_dirs: number
} | null>(null)
let gcError = $state('')
let gcErrorDetail = $state<string>()

async function openGcDialog(): Promise<void> {
  const generation = ++gcGeneration
  gcDialogOpen = true
  gcPreview = null
  gcError = ''
  gcErrorDetail = undefined
  gcLoading = true
  try {
    const res = await admin.workers.storageGc(worker.id, { dry_run: true, prune_stale_staging: true })
    if (generation !== gcGeneration) return
    if (res.error) {
      gcError = localizeWorkerTaskErrorCode(res.error.code, undefined, m.workers_models_gc_scan_failed())
      gcErrorDetail = backendErrorDetail(res.error)
    } else {
      gcPreview = res
    }
  } catch (err) {
    if (generation === gcGeneration) {
      gcError = localizeBackendErrorMessage(err, undefined, m.workers_models_gc_scan_failed())
      gcErrorDetail = backendErrorDetail(err)
    }
  } finally {
    if (generation === gcGeneration) gcLoading = false
  }
}

async function runStorageGc(): Promise<void> {
  if (verifying || gcRunning || gcLoading || !gcPreview) return
  gcRunning = true
  gcErrorDetail = undefined
  gcError = ''
  try {
    await runWorkerWrite(queryClient, 'worker-models', worker.id, async () => {
      const res = await admin.workers.storageGc(worker.id, { dry_run: false, prune_stale_staging: true })
      if (res.error) {
        gcError = localizeWorkerTaskErrorCode(res.error.code, undefined, m.workers_models_gc_run_failed())
        gcErrorDetail = backendErrorDetail(res.error)
        return
      }
      toast.success(
        m.workers_models_gc_success({
          bytes: formatBytes(res.reclaimed_bytes),
          blobs: res.removed_blob_count + res.removed_staging_dirs,
        }),
      )
      gcDialogOpen = false
      void queryClient.invalidateQueries({ queryKey: ['worker', worker.id] })
    })
  } catch (err) {
    if (needsVerification(err)) {
      gcPreview = null
      gcDialogOpen = false
      toast.error(localizeBackendErrorMessage(err))
    } else {
      gcError = localizeBackendErrorMessage(err, undefined, m.workers_models_gc_run_failed())
      gcErrorDetail = backendErrorDetail(err)
    }
  } finally {
    gcRunning = false
  }
}

function purposeBadgeLabel(purpose: string): string {
  switch (purpose) {
    case 'audio_transcription':
    case 'audio_translation':
      return 'STT'
    case 'audio_speech':
      return 'TTS'
    case 'audio_vad':
      return 'VAD'
    case 'audio_wake':
      return 'Wake'
    default:
      return purpose
  }
}

function sourceKindLabel(sourceKind: WorkerModelSourceKind | undefined): string {
  switch (sourceKind) {
    case 'engine_spec':
      return m.workers_models_source_curated()
    case 'hf':
      return 'Hugging Face'
    case 'modelscope':
      return 'ModelScope'
    case 'local':
      return m.workers_models_source_local()
    default:
      return m.workers_models_source_hub()
  }
}
</script>

<div class="flex flex-col gap-4" data-slot="worker-models-installed-tab">
  <!-- Toolbar -->
  <div class="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
    <div class="flex flex-1 flex-wrap items-center gap-2">
      <div class="relative min-w-48 flex-1 sm:max-w-72">
        <SearchIcon
          class="pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-muted-foreground" />
        <Input
          class="pl-8 text-xs"
          aria-label={m.workers_models_installed_search_placeholder()}
          placeholder={m.workers_models_installed_search_placeholder()}
          bind:value={search} />
      </div>

      {#if engineOptions.length > 1}
        <Select.Root
          type="single"
          value={engineFilter}
          onValueChange={(val: string) => {
            engineFilter = val
          }}>
          <Select.Trigger class="w-40 text-xs" aria-label={m.workers_models_col_engine()}>
            {engineFilter === 'all' ? m.workers_models_all_engines() : engineFilter}
          </Select.Trigger>
          <Select.Content>
            <Select.Item value="all">{m.workers_models_all_engines()}</Select.Item>
            {#each engineOptions as eng (eng)}
              <Select.Item value={eng}>{eng}</Select.Item>
            {/each}
          </Select.Content>
        </Select.Root>
      {/if}
    </div>

    <div class="flex flex-wrap items-center gap-2">
      <Button type="button" variant="outline" size="sm" disabled={verifying || !isOnline} onclick={onOpenImportLocal}>
        <FolderInputIcon data-icon="inline-start" />{m.workers_models_import_local_action()}
      </Button>
      <Button
        type="button"
        variant="outline"
        size="sm"
        disabled={verifying || !isOnline}
        onclick={() => void openGcDialog()}>
        <HardDriveIcon data-icon="inline-start" />{m.workers_models_gc_action()}
      </Button>
      <Button type="button" variant="outline" size="sm" disabled={isFetching} onclick={() => void onRefetch()}>
        {#if isFetching}
          <Spinner data-icon="inline-start" />
        {:else}
          <RefreshCwIcon data-icon="inline-start" />
        {/if}
        {m.common_refresh()}
      </Button>
    </div>
  </div>

  <!-- Summary line -->
  {#if !isPending && !isError && models.length > 0}
    <p class="font-technical text-xs text-muted-foreground tabular-nums">
      {m.workers_models_installed_disk_summary({ count: models.length, bytes: formatBytes(totalDiskBytes) })}
    </p>
  {/if}

  <!-- Content -->
  {#if isPending}
    <div class="flex flex-col gap-3 border-y py-4">
      <Skeleton class="h-14 w-full" />
      <Skeleton class="h-14 w-full" />
    </div>
  {:else if isError}
    <RequestFailure
      title={m.workers_models_load_failed()}
      message={localizeBackendErrorMessage(error)}
      retry={onRefetch}
      retrying={isFetching} />
  {:else if models.length === 0}
    <div class="flex flex-col items-start gap-3 border-y py-8">
      <p class="text-sm font-medium text-foreground">{m.workers_models_empty_title()}</p>
      <p class="text-xs text-muted-foreground">{m.workers_models_empty_desc()}</p>
      <div class="flex flex-wrap items-center gap-2">
        <Button type="button" size="sm" onclick={onGoToDiscover}>{m.workers_models_go_discover_action()}</Button>
        <Button type="button" variant="outline" size="sm" disabled={verifying || !isOnline} onclick={onOpenImportLocal}>
          <FolderInputIcon data-icon="inline-start" />{m.workers_models_import_local_action()}
        </Button>
      </div>
    </div>
  {:else if filteredModels.length === 0}
    <div class="border-y py-8 text-sm text-muted-foreground">
      {m.workers_models_filter_empty()}
    </div>
  {:else}
    <div class="divide-y divide-border border-y">
      {#each filteredModels as item (`${item.engine_id}::${item.model_id}`)}
        {@const key = `${item.engine_id}::${item.model_id}`}
        {@const boundRoutes = boundRoutesByModelKey[key] ?? []}
        {@const sourceKey = updateKey(item)}
        {@const checking = checkingUpdates.has(sourceKey)}
        {@const updateInfo = updateResultByKey[sourceKey]}
        {@const sourceRepo = item.source?.source_repo ?? null}
        {@const sourceRev = item.source?.source_revision ?? null}
        {@const licId = item.license_badge?.license_id ?? item.source?.license_id ?? null}
        {@const licClass = item.license_badge?.license_class ?? item.source?.license_class ?? null}
        {@const licMeta = licClass ? licenseClassPresentation(licClass) : null}
        {@const policyDisabled = item.selection_policy === 'force_disabled'}
        {@const blocker = workerBindingBlocker(worker, item)}
        {@const text = item.engine_id === TEXT_ENGINE ? textModelMetadata(item.capabilities) : null}

        <article class="flex flex-col gap-3 py-4" data-installed-model-id={item.model_id}>
          <div class="flex flex-col gap-3 lg:flex-row lg:items-start lg:justify-between">
            <div class="min-w-0 flex-1 space-y-1.5">
              <div class="flex flex-wrap items-center gap-2">
                <h3 class="text-sm font-semibold text-foreground">
                  {item.display_name?.trim() || item.model_id}
                </h3>
                <Badge variant="outline" size="compact" class="font-technical">{item.engine_id}</Badge>
                {#if item.source?.source_kind}
                  <Badge variant="secondary" size="compact">{sourceKindLabel(item.source.source_kind)}</Badge>
                {/if}
                <StatusIndicator
                  compact
                  tone={blocker ? 'warning' : 'healthy'}
                  label={policyDisabled
                    ? m.workers_models_policy_force_disabled()
                    : (blocker ?? m.workers_models_policy_auto())} />
                {#if licId}
                  <Badge
                    size="compact"
                    variant={licMeta?.tone === 'warning' ? 'warning' : 'secondary'}
                    class="font-technical">
                    {licId}
                  </Badge>
                {/if}
              </div>

              <div class="flex flex-wrap items-center gap-x-4 gap-y-1 text-xs text-muted-foreground">
                <TechnicalValue value={item.model_id} copyable />
                <span class="font-technical tabular-nums">{formatBytes(item.disk_bytes)}</span>
                {#if sourceRepo}
                  <span class="font-technical truncate">{sourceRepo}{sourceRev ? `@${sourceRev}` : ''}</span>
                {/if}
              </div>

              <!-- Capabilities + bound routes row -->
              <div class="flex flex-wrap items-center gap-1.5 pt-0.5 text-xs">
                {#each item.capabilities.supported_purposes as purpose (purpose)}
                  {#if !isTextPurpose(purpose)}
                    <Badge variant="outline" size="compact" class="font-technical">{purposeBadgeLabel(purpose)}</Badge>
                  {/if}
                {/each}
                {#if text}
                  {#each textCapabilityLabels(item.capabilities) as label (label)}
                    <Badge variant="outline" size="compact">{label}</Badge>
                  {/each}
                  <span class="text-muted-foreground wrap-anywhere">
                    {m.workers_text_model_space({ space: text.space_id })}
                  </span>
                {/if}
                {#if item.capabilities.supports_streaming}
                  <Badge variant="secondary" size="compact">{m.workers_discover_streaming_badge()}</Badge>
                {/if}
                {#if item.capabilities.languages.length > 0}
                  <span class="font-technical text-muted-foreground">
                    {item.capabilities.languages.slice(0, 6).join(', ')}{item.capabilities.languages.length > 6
                      ? ` +${item.capabilities.languages.length - 6}`
                      : ''}
                  </span>
                {/if}
                {#if item.capabilities.builtin_voices.length > 0}
                  <span class="font-technical text-muted-foreground">
                    · {m.workers_models_voices_count({ count: item.capabilities.builtin_voices.length })}
                  </span>
                {/if}
              </div>

              {#if boundRoutes.length > 0}
                <div class="flex flex-wrap items-center gap-1.5 pt-0.5 text-xs">
                  <span class="text-muted-foreground">{m.workers_models_bound_routes_label()}</span>
                  {#each boundRoutes as route (route.model_id)}
                    <a
                      href={resolve(`admin/models/${encodeURIComponent(route.model_id)}`)}
                      class="inline-flex items-center rounded-sm border border-border px-1.5 py-0.5 font-technical text-[11px] text-brand hover:bg-muted/50">
                      {route.model_id}
                    </a>
                  {/each}
                </div>
              {/if}
            </div>

            <!-- Action cluster -->
            <div class="flex flex-wrap items-center gap-1.5">
              <Button type="button" variant="outline" size="xs" disabled={verifying} onclick={() => openConfig(item)}>
                <SlidersHorizontalIcon data-icon="inline-start" />{m.workers_models_action_config()}
              </Button>
              <Button
                type="button"
                variant="outline"
                size="xs"
                disabled={!!blocker}
                onclick={() => onOpenBindRoute(item)}>
                <Link2Icon data-icon="inline-start" />{m.workers_models_action_bind()}
              </Button>
              {#if sourceRepo}
                <Button
                  type="button"
                  variant="outline"
                  size="xs"
                  onclick={() =>
                    onOpenModelCard({
                      hub: item.source?.source_kind === 'modelscope' ? 'modelscope' : 'huggingface',
                      repo_id: sourceRepo,
                      revision: sourceRev,
                      engine_id: item.engine_id,
                      display_name: item.display_name || item.model_id,
                    })}>
                  <BookOpenIcon data-icon="inline-start" />{m.workers_models_action_card()}
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  size="xs"
                  disabled={checking}
                  onclick={() => void handleCheckUpdate(item)}>
                  {#if checking}
                    <Spinner data-icon="inline-start" />
                  {:else}
                    <ArrowUpCircleIcon data-icon="inline-start" />
                  {/if}
                  {m.workers_models_action_check_update()}
                </Button>
              {/if}
              <Button
                type="button"
                variant="ghost"
                size="xs"
                class="text-destructive hover:text-destructive"
                disabled={verifying || !isOnline || deleting || conflictRetrying}
                onclick={() => askDelete(item)}>
                <Trash2Icon data-icon="inline-start" />{m.workers_models_action_uninstall()}
              </Button>
            </div>
          </div>

          <!-- Inline Check-Update result strip -->
          {#if updateInfo}
            <div
              class="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border bg-card px-3 py-2 text-xs">
              {#if updateInfo.has_update}
                <div class="flex flex-wrap items-center gap-2">
                  <StatusIndicator compact tone="warning" label={m.workers_models_update_available_badge()} />
                  <span class="font-technical text-muted-foreground tabular-nums">
                    {updateInfo.current_revision || '—'} → {updateInfo.remote_revision || 'latest'}
                    {#if updateInfo.net_download_bytes > 0}
                      · {formatBytes(updateInfo.net_download_bytes)}
                    {/if}
                  </span>
                </div>
                <Button
                  type="button"
                  size="xs"
                  disabled={enqueueing || !isOnline || checking}
                  onclick={() => onDownloadUpdate(item, updateInfo)}>
                  {m.workers_models_download_update_action()}
                </Button>
              {:else}
                <div class="flex flex-wrap items-center gap-2">
                  <StatusIndicator compact tone="healthy" label={m.workers_models_up_to_date_badge()} />
                  {#if updateInfo.remote_revision}
                    <span class="font-technical text-muted-foreground">{updateInfo.remote_revision}</span>
                  {/if}
                </div>
              {/if}
            </div>
          {/if}
        </article>
      {/each}
    </div>
  {/if}
</div>

<!-- Per-model Configuration Sheet (display_name, auto|force_disabled, TTS defaults_json) -->
<WorkerModelConfigSheet bind:open={configOpen} {worker} bind:model={configModel} />

<!-- Uninstall Model Confirmation AlertDialog -->
<AlertDialog.Root
  bind:open={
    () => deleteConfirmOpen,
    (value) => {
      if (!value) closeDelete()
    }
  }
  pending={deleting}>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>
        {m.workers_models_delete_confirm_title({ name: deleteTarget?.display_name || deleteTarget?.model_id || '' })}
      </AlertDialog.Title>
      <AlertDialog.Description>
        {m.workers_models_delete_confirm_desc()}
      </AlertDialog.Description>
    </AlertDialog.Header>

    <label class="flex cursor-pointer items-center gap-2 py-1 text-xs text-foreground">
      <Checkbox bind:checked={deleteRunGc} disabled={deleting} />
      <span>{m.workers_models_delete_run_gc_option()}</span>
    </label>

    <AlertDialog.Footer>
      <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action
        variant="destructive"
        disabled={verifying || !deleteTarget}
        onclick={() => deleteTarget && void executeDelete(deleteTarget)}>
        {m.workers_models_action_uninstall()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>

<!-- Shared ResourceConflictDialog on 409 resource_in_use -->
<ResourceConflictDialog
  bind:open={
    () => conflictOpen,
    (value) => {
      if (!value) closeConflict()
    }
  }
  title={m.workers_models_delete_conflict_title({
    name: conflictTarget?.display_name || conflictTarget?.model_id || '',
  })}
  description={m.workers_models_delete_conflict_desc()}
  blockers={conflictBlockers}
  retrying={conflictRetrying}
  onRetry={conflictTarget ? () => executeDelete(conflictTarget!, true) : undefined} />

<!-- Storage GC Preview & Run Dialog -->
<AlertDialog.Root
  bind:open={
    () => gcDialogOpen,
    (value) => {
      gcDialogOpen = value
      if (!value) {
        gcGeneration++
        gcPreview = null
      }
    }
  }
  pending={gcRunning}>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>{m.workers_models_gc_dialog_title()}</AlertDialog.Title>
      <AlertDialog.Description>{m.workers_models_gc_dialog_desc()}</AlertDialog.Description>
    </AlertDialog.Header>

    {#if gcLoading}
      <div class="flex items-center gap-2 py-3 text-xs text-muted-foreground">
        <Spinner />
        <span>{m.workers_models_gc_scanning()}</span>
      </div>
    {:else if gcPreview}
      <dl class="grid grid-cols-2 gap-3 rounded-lg border border-border bg-card p-3 text-xs">
        <div>
          <dt class="text-muted-foreground">{m.workers_models_gc_reclaimable()}</dt>
          <dd class="mt-0.5 font-technical text-sm font-semibold text-foreground tabular-nums">
            {formatBytes(gcPreview.reclaimed_bytes)}
          </dd>
        </div>
        <div>
          <dt class="text-muted-foreground">{m.workers_models_gc_unreferenced_blobs()}</dt>
          <dd class="mt-0.5 font-technical text-sm font-semibold text-foreground tabular-nums">
            {gcPreview.removed_blob_count + gcPreview.removed_staging_dirs}
          </dd>
        </div>
      </dl>
    {/if}

    {#if gcError}
      <p class="text-sm wrap-anywhere text-destructive" role="alert">{gcError}</p>
      <TechnicalDetails summary={gcError} detail={gcErrorDetail} />
      {#if !gcPreview}
        <Button type="button" variant="outline" onclick={() => void openGcDialog()}>{m.common_retry()}</Button>
      {/if}
    {/if}
    <AlertDialog.Footer>
      <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action disabled={verifying || gcLoading || !gcPreview} onclick={() => void runStorageGc()}>
        {m.workers_models_gc_confirm_action()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>
