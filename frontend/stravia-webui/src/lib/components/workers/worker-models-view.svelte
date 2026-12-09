<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { page } from '$app/state'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import KeyRoundIcon from '@lucide/svelte/icons/key-round'
import { untrack } from 'svelte'
import { toast } from 'svelte-sonner'

import { admin, isLicenseAcceptanceRequiredError } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { INTERACTIVE_TOAST_OPTIONS } from '#lib/components/ui/sonner/options.js'
import { formatBytes } from '#lib/format.js'
import type {
  DiscoverModelItem,
  DiscoverModelPackage,
  EnqueueModelDownloadRequest,
  HardwareFitEstimate,
  HubKind,
  HubResolvedRepoView,
  HubResolvedVariant,
  ModelCardApiResponse,
  ModelCheckUpdateResponse,
  WorkerDetailView,
  WorkerModelInventoryItem,
  WorkerModelLicenseClass,
  WorkerSseEvent,
} from '#lib/types/worker.js'
import {
  buildCardVariantDownloadRequest,
  buildFilesFromDiscoverPackage,
  buildFilesFromHubSelection,
  buildFilesFromUpdateCheck,
  downloadFileBlockMessage,
  isActiveDownloadStatus,
  patchDownloadJobsFromSse,
  type LicenseGateContext,
  type LiveDownloadJob,
  type ModelCardTarget,
} from '#lib/worker-models-workspace.js'
import WorkerBindRouteDialog from './worker-bind-route-dialog.svelte'
import WorkerDownloadSettingsSheet from './worker-download-settings-sheet.svelte'
import WorkerImportLocalDialog from './worker-import-local-dialog.svelte'
import WorkerLicenseGateDialog from './worker-license-gate-dialog.svelte'
import WorkerModelCardSheet from './worker-model-card-sheet.svelte'
import WorkerModelsDiscoverTab from './worker-models-discover-tab.svelte'
import WorkerModelsDownloadsTab from './worker-models-downloads-tab.svelte'
import WorkerModelsInstalledTab from './worker-models-installed-tab.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Tabs from '#lib/components/ui/tabs/index.js'

type ModelsTab = 'installed' | 'discover' | 'hub' | 'downloads'

interface PendingDownloadIntent {
  displayName: string
  payload: EnqueueModelDownloadRequest
  hardwareFit?: HardwareFitEstimate | null
  licenseUrl?: string | null
  hub?: HubKind | null
  repoId?: string | null
  licenseId?: string | null
  licenseClass?: WorkerModelLicenseClass | null
  gated?: boolean
  gatedTokenConfigured?: boolean
  /** Keep current tab (e.g. Discover) so users can queue multiple downloads smoothly. */
  stayOnCurrentTab?: boolean
}

interface Props {
  worker: WorkerDetailView
  /** Monotonic wrapper from the worker detail page's single SSE subscription. */
  latestEvent?: { seq: number; event: WorkerSseEvent } | null
}

let { worker, latestEvent = null }: Props = $props()

const queryClient = useQueryClient()

function parseInitialTab(): ModelsTab {
  const raw = page.url.searchParams.get('tab')?.trim()
  if (raw === 'discover' || raw === 'hub' || raw === 'downloads' || raw === 'installed') return raw
  return 'installed'
}

let activeTab = $state<ModelsTab>(parseInitialTab())

// ── Queries ──

const modelsQuery = createQuery(() => ({
  queryKey: ['worker-models', worker.id],
  queryFn: () => admin.workers.models.list(worker.id),
}))

const downloadsQuery = createQuery(() => ({
  queryKey: ['worker-downloads', worker.id],
  queryFn: () => admin.workers.downloads.list(worker.id),
}))

const installedModels = $derived<WorkerModelInventoryItem[]>(modelsQuery.data ?? [])
const downloadJobs = $derived<LiveDownloadJob[]>(downloadsQuery.data ?? [])
const activeDownloadCount = $derived(downloadJobs.filter((job) => isActiveDownloadStatus(job.status)).length)

// ── Live SSE Patching ──

let lastHandledSeq = 0

$effect(() => {
  const incoming = latestEvent
  if (!incoming || incoming.seq === lastHandledSeq) return
  lastHandledSeq = incoming.seq
  const event = incoming.event
  if (event.type === 'model_download') {
    let needsRefetch = false
    let completedModel: string | null = null
    queryClient.setQueryData<LiveDownloadJob[]>(['worker-downloads', worker.id], (current) => {
      const patched = patchDownloadJobsFromSse(current ?? [], event.payload)
      needsRefetch = patched.needsRefetch
      completedModel = patched.completedModel
      return patched.jobs
    })
    if (needsRefetch) {
      void queryClient.invalidateQueries({ queryKey: ['worker-downloads', worker.id] })
    }
    if (completedModel) {
      toast.success(m.workers_downloads_completed_toast({ model: completedModel }))
      void queryClient.invalidateQueries({ queryKey: ['worker-models', worker.id] })
      void queryClient.invalidateQueries({ queryKey: ['worker', worker.id] })
    }
  } else if (event.type === 'worker_models_changed') {
    void queryClient.invalidateQueries({ queryKey: ['worker-models', worker.id] })
  }
})

// ── Hoisted Overlays ──

let importOpen = $state(false)
let downloadSettingsOpen = $state(false)

let bindOpen = $state(false)
let bindModel = $state<WorkerModelInventoryItem | null>(null)

let cardOpen = $state(false)
let cardTarget = $state<ModelCardTarget | null>(null)

let memoryConfirmOpen = $state(false)
let memoryConfirmIntent = $state<PendingDownloadIntent | null>(null)

let licenseGateOpen = $state(false)
let licenseGateContext = $state<LicenseGateContext | null>(null)
let licenseGateIntent = $state<PendingDownloadIntent | null>(null)
let licenseSubmitting = $state(false)
let licenseError = $state<unknown>(null)

let enqueueing = $state(false)

function openBindForModel(model: WorkerModelInventoryItem): void {
  bindModel = model
  bindOpen = true
}

function openModelCard(target: ModelCardTarget): void {
  cardTarget = target
  cardOpen = true
}

function upsertJobInCache(job: LiveDownloadJob): void {
  queryClient.setQueryData<LiveDownloadJob[]>(['worker-downloads', worker.id], (current) => {
    const list = current ?? []
    const idx = list.findIndex((item) => item.id === job.id)
    if (idx === -1) return [job, ...list]
    const next = list.slice()
    next[idx] = { ...next[idx], ...job }
    return next
  })
}

async function submitDownloadIntent(intent: PendingDownloadIntent, skipMemoryPrompt = false): Promise<void> {
  if (enqueueing) return

  // Soft confirmation when hardware_fit.tier === 'insufficient_memory'
  if (!skipMemoryPrompt && intent.hardwareFit?.tier === 'insufficient_memory') {
    memoryConfirmIntent = intent
    memoryConfirmOpen = true
    return
  }

  enqueueing = true
  try {
    const created = await admin.workers.downloads.enqueue(worker.id, intent.payload)
    upsertJobInCache(created)
    void queryClient.invalidateQueries({ queryKey: ['worker', worker.id] })
    cardOpen = false
    if (!intent.stayOnCurrentTab) {
      activeTab = 'downloads'
    }
    toast.success(
      m.workers_downloads_enqueued_toast({ model: created.worker_model_id }),
      intent.stayOnCurrentTab
        ? {
            ...INTERACTIVE_TOAST_OPTIONS,
            action: {
              label: m.workers_discover_view_downloads(),
              onClick: () => {
                activeTab = 'downloads'
              },
            },
          }
        : undefined,
    )
  } catch (err) {
    if (isLicenseAcceptanceRequiredError(err)) {
      licenseGateIntent = intent
      licenseError = null
      licenseGateContext = {
        modelDisplayName: intent.displayName,
        modelSourceKey: err.modelSourceKey,
        licenseId: err.licenseId || intent.licenseId || 'unknown',
        licenseClass: err.licenseClass,
        licenseUrl: err.licenseUrl ?? intent.licenseUrl,
        hub: intent.hub,
        repoId: intent.repoId ?? intent.payload.source_metadata?.source_repo ?? null,
        gated: err.gated,
        gatedTokenConfigured: err.gatedTokenConfigured,
      }
      licenseGateOpen = true
    } else {
      toast.error(localizeBackendErrorMessage(err))
    }
  } finally {
    enqueueing = false
  }
}

async function handleAcceptLicenseAndDownload(): Promise<void> {
  const ctx = untrack(() => licenseGateContext)
  const intent = untrack(() => licenseGateIntent)
  if (!ctx || !intent || licenseSubmitting) return

  licenseSubmitting = true
  licenseError = null
  try {
    await admin.workers.models.acceptLicense(worker.id, {
      model_source_key: ctx.modelSourceKey,
      license_id: ctx.licenseId,
    })
    licenseGateOpen = false
    licenseGateContext = null
    licenseGateIntent = null
    // Enqueue immediately now that acceptance is recorded
    await submitDownloadIntent(intent, true)
  } catch (err) {
    licenseError = err
  } finally {
    licenseSubmitting = false
  }
}

async function confirmInsufficientMemoryDownload(): Promise<void> {
  const intent = memoryConfirmIntent
  memoryConfirmOpen = false
  memoryConfirmIntent = null
  if (intent) {
    await submitDownloadIntent(intent, true)
  }
}

// ── Entry points from child tabs & Model Card Sheet ──

function handleDownloadDiscoverPackage(item: DiscoverModelItem, pkg: DiscoverModelPackage): void {
  const resolved = buildFilesFromDiscoverPackage(item, pkg)
  if (!resolved.ok) {
    toast.error(downloadFileBlockMessage(resolved.reason))
    return
  }
  const effectiveRepo = pkg.source_repo ?? item.source_repo ?? null
  const effectiveRevision = pkg.source_revision ?? 'main'
  const payload: EnqueueModelDownloadRequest = {
    engine_id: item.engine_id,
    worker_model_id: pkg.worker_model_id,
    files: resolved.files,
    source_metadata: {
      source_kind: 'engine_spec',
      source_repo: effectiveRepo,
      source_revision: effectiveRevision,
      license_id: item.license_id ?? null,
      license_class: item.license_class,
      gated: item.gated,
    },
    model_source_key: item.model_source_key,
    license_id: item.license_id ?? undefined,
    license_class: item.license_class,
    license_url: item.license_url ?? undefined,
    gated: item.gated,
    hub: 'huggingface',
  }
  void submitDownloadIntent({
    displayName: `${item.display_name} (${pkg.label || pkg.package_id})`,
    payload,
    hardwareFit: pkg.hardware_fit,
    licenseUrl: item.license_url,
    hub: 'huggingface',
    repoId: effectiveRepo,
    licenseId: item.license_id,
    licenseClass: item.license_class,
    gated: item.gated,
    stayOnCurrentTab: activeTab === 'discover',
  })
}

function handleDownloadCardVariant(card: ModelCardApiResponse, variant: HubResolvedVariant): void {
  const built = buildCardVariantDownloadRequest(
    card,
    variant,
    cardTarget?.engine_family ?? cardTarget?.discoverItem?.engine_id,
  )
  if (!built.ok) {
    toast.error(downloadFileBlockMessage(built.reason))
    return
  }
  void submitDownloadIntent({
    displayName: `${card.repo_id} · ${variant.filename}`,
    payload: built.payload,
    hardwareFit: variant.hardware_fit,
    licenseUrl: card.license_url,
    hub: card.hub,
    repoId: card.repo_id,
    licenseId: card.license_id,
    licenseClass: card.license_class,
    gated: card.gated,
    gatedTokenConfigured: card.gated_token_configured,
  })
}

function handleDownloadHubSelection(
  resolved: HubResolvedRepoView,
  filenames: string[],
  workerModelId: string,
  engineId: string,
): void {
  const filesResult = buildFilesFromHubSelection(resolved, filenames)
  if (!filesResult.ok) {
    toast.error(downloadFileBlockMessage(filesResult.reason))
    return
  }
  // Check worst-case hardware fit among selected files
  const selectedVariants = resolved.variants.filter((v) => filenames.includes(v.filename))
  const worstFit =
    selectedVariants.find((v) => v.hardware_fit.tier === 'insufficient_memory')?.hardware_fit ??
    selectedVariants[0]?.hardware_fit ??
    null

  const payload: EnqueueModelDownloadRequest = {
    engine_id: engineId,
    worker_model_id: workerModelId,
    files: filesResult.files,
    source_metadata: {
      source_kind: resolved.hub === 'modelscope' ? 'modelscope' : 'hf',
      source_repo: resolved.repo_id,
      source_revision: resolved.revision ?? 'main',
      license_id: resolved.license_id ?? null,
      license_class: resolved.license_class,
      gated: resolved.gated,
    },
    model_source_key: resolved.model_source_key,
    license_id: resolved.license_id ?? undefined,
    license_class: resolved.license_class,
    gated: resolved.gated,
    hub: resolved.hub,
  }
  void submitDownloadIntent({
    displayName: resolved.repo_id,
    payload,
    hardwareFit: worstFit,
    hub: resolved.hub,
    repoId: resolved.repo_id,
    licenseId: resolved.license_id,
    licenseClass: resolved.license_class,
    gated: resolved.gated,
    gatedTokenConfigured: resolved.gated_token_configured,
  })
}

function handleDownloadModelUpdate(model: WorkerModelInventoryItem, update: ModelCheckUpdateResponse): void {
  const filesResult = buildFilesFromUpdateCheck(model, update)
  if (!filesResult.ok) {
    toast.error(
      filesResult.reason === 'no_files'
        ? m.workers_models_update_no_files()
        : downloadFileBlockMessage(filesResult.reason),
    )
    return
  }
  const hub: HubKind = model.source?.source_kind === 'modelscope' ? 'modelscope' : 'huggingface'
  const payload: EnqueueModelDownloadRequest = {
    engine_id: model.engine_id,
    worker_model_id: model.model_id,
    files: filesResult.files,
    source_metadata: model.source
      ? { ...model.source, source_revision: update.remote_revision ?? model.source.source_revision ?? 'main' }
      : undefined,
    license_id: model.license_badge?.license_id ?? model.source?.license_id ?? undefined,
    license_class: model.license_badge?.license_class ?? model.source?.license_class ?? undefined,
    gated: Boolean(model.license_badge?.gated ?? model.source?.gated),
    hub,
  }
  void submitDownloadIntent({
    displayName: model.display_name || model.model_id,
    payload,
    hub,
    repoId: model.source?.source_repo ?? null,
    licenseId: model.license_badge?.license_id ?? model.source?.license_id ?? null,
    licenseClass: model.license_badge?.license_class ?? model.source?.license_class ?? null,
  })
}
</script>

<section
  class="route-section flex flex-col gap-4"
  data-slot="worker-models-workspace"
  aria-label={m.workers_tab_models()}>
  <Tabs.Root bind:value={activeTab}>
    <div class="flex flex-wrap items-center justify-between gap-3">
      <Tabs.List aria-label={m.workers_tab_models()}>
        <Tabs.Trigger value="installed" data-models-tab="installed">
          <span>{m.workers_models_tab_installed()}</span>
          {#if installedModels.length > 0}
            <Badge variant="secondary" class="font-technical tabular-nums">{installedModels.length}</Badge>
          {/if}
        </Tabs.Trigger>
        <Tabs.Trigger value="discover" data-models-tab="discover">
          <span>{m.workers_models_tab_discover()}</span>
        </Tabs.Trigger>
        <Tabs.Trigger value="hub" data-models-tab="hub">
          <span>{m.workers_discover_mode_hub()}</span>
        </Tabs.Trigger>
        <Tabs.Trigger value="downloads" data-models-tab="downloads">
          <span>{m.workers_models_tab_downloads()}</span>
          {#if activeDownloadCount > 0}
            <Badge variant="default" class="font-technical tabular-nums">{activeDownloadCount}</Badge>
          {:else if downloadJobs.length > 0}
            <Badge variant="secondary" class="font-technical tabular-nums">{downloadJobs.length}</Badge>
          {/if}
        </Tabs.Trigger>
      </Tabs.List>

      <Button type="button" variant="outline" size="sm" onclick={() => (downloadSettingsOpen = true)}>
        <KeyRoundIcon data-icon="inline-start" />{m.workers_download_settings_action()}
      </Button>
    </div>

    <Tabs.Content value="installed" class="pt-4">
      <WorkerModelsInstalledTab
        {worker}
        models={installedModels}
        isPending={modelsQuery.isPending}
        isFetching={modelsQuery.isFetching}
        isError={modelsQuery.isError}
        error={modelsQuery.error}
        onRefetch={() => modelsQuery.refetch()}
        onOpenImportLocal={() => (importOpen = true)}
        onOpenBindRoute={openBindForModel}
        onOpenModelCard={openModelCard}
        onDownloadUpdate={handleDownloadModelUpdate}
        onGoToDiscover={() => (activeTab = 'discover')} />
    </Tabs.Content>

    <Tabs.Content value="discover" class="pt-4">
      <WorkerModelsDiscoverTab
        mode="curated"
        {worker}
        {installedModels}
        {downloadJobs}
        onOpenModelCard={openModelCard}
        onDownloadPackage={handleDownloadDiscoverPackage}
        onDownloadHubSelection={handleDownloadHubSelection}
        onOpenHubCredentials={() => (downloadSettingsOpen = true)}
        onGoToDownloads={() => (activeTab = 'downloads')} />
    </Tabs.Content>

    <Tabs.Content value="hub" class="pt-4">
      <WorkerModelsDiscoverTab
        mode="hub"
        {worker}
        {installedModels}
        {downloadJobs}
        onOpenModelCard={openModelCard}
        onDownloadPackage={handleDownloadDiscoverPackage}
        onDownloadHubSelection={handleDownloadHubSelection}
        onOpenHubCredentials={() => (downloadSettingsOpen = true)}
        onGoToDownloads={() => (activeTab = 'downloads')} />
    </Tabs.Content>

    <Tabs.Content value="downloads" class="pt-4">
      <WorkerModelsDownloadsTab
        {worker}
        jobs={downloadJobs}
        {installedModels}
        isPending={downloadsQuery.isPending}
        isFetching={downloadsQuery.isFetching}
        isError={downloadsQuery.isError}
        error={downloadsQuery.error}
        onRefetch={() => downloadsQuery.refetch()}
        onJobUpdated={upsertJobInCache}
        onOpenDownloadSettings={() => (downloadSettingsOpen = true)}
        onOpenBindRoute={openBindForModel}
        onGoToDiscover={() => (activeTab = 'discover')} />
    </Tabs.Content>
  </Tabs.Root>
</section>

<!-- Hoisted Model Card Drawer (SafeMarkdown, zero {@html}, zero external <img>) -->
<WorkerModelCardSheet
  bind:open={cardOpen}
  {worker}
  target={cardTarget}
  onDownloadPackage={handleDownloadDiscoverPackage}
  onDownloadCardVariant={handleDownloadCardVariant}
  onOpenHubCredentials={() => (downloadSettingsOpen = true)} />

<!-- Hoisted License Acceptance Gate Dialog (HTTP 412 license_acceptance_required) -->
<WorkerLicenseGateDialog
  bind:open={licenseGateOpen}
  context={licenseGateContext}
  submitting={licenseSubmitting}
  error={licenseError}
  onAccept={handleAcceptLicenseAndDownload}
  onConfigureHubToken={() => (downloadSettingsOpen = true)} />

<!-- Hoisted Insufficient Memory Soft-Confirmation AlertDialog -->
<AlertDialog.Root
  open={memoryConfirmOpen}
  onOpenChange={(nextOpen: boolean) => {
    memoryConfirmOpen = nextOpen
    if (!nextOpen) memoryConfirmIntent = null
  }}>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>{m.workers_fit_memory_confirm_title()}</AlertDialog.Title>
      <AlertDialog.Description>
        {m.workers_fit_memory_confirm_desc({
          name: memoryConfirmIntent?.displayName ?? '',
          estimated: formatBytes(memoryConfirmIntent?.hardwareFit?.estimated_vram_bytes ?? 0),
          available:
            memoryConfirmIntent?.hardwareFit?.available_memory_bytes != null
              ? formatBytes(memoryConfirmIntent.hardwareFit.available_memory_bytes)
              : '—',
        })}
      </AlertDialog.Description>
    </AlertDialog.Header>
    <AlertDialog.Footer>
      <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action onclick={() => void confirmInsufficientMemoryDownload()}>
        {m.workers_fit_memory_confirm_action()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>

<!-- Hoisted Import Local Model Dialog -->
<WorkerImportLocalDialog bind:open={importOpen} {worker} />

<!-- Hoisted Bind to Route Dialog (locked to chosen installed model) -->
<WorkerBindRouteDialog bind:open={bindOpen} {worker} preselectedModel={bindModel} lockModel />

<!-- Hoisted Download & Hub Credentials Settings Sheet -->
<WorkerDownloadSettingsSheet bind:open={downloadSettingsOpen} />
