<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'
import { createQuery } from '@tanstack/svelte-query'
import BookOpenIcon from '@lucide/svelte/icons/book-open'
import CheckIcon from '@lucide/svelte/icons/check'
import DownloadIcon from '@lucide/svelte/icons/download'
import KeyRoundIcon from '@lucide/svelte/icons/key-round'
import LockIcon from '@lucide/svelte/icons/lock'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import SearchIcon from '@lucide/svelte/icons/search'
import TriangleAlertIcon from '@lucide/svelte/icons/triangle-alert'
import WrenchIcon from '@lucide/svelte/icons/wrench'

import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { formatBytes } from '#lib/format.js'
import type {
  DiscoverModelItem,
  DiscoverModelPackage,
  HubKind,
  HubResolvedRepoView,
  WorkerDetailView,
  WorkerModelInventoryItem,
} from '#lib/types/worker.js'
import {
  buildFilesFromDiscoverPackage,
  buildFilesFromHubSelection,
  buildHubWorkerModelId,
  DEFAULT_DISCOVER_FIT_FILTER,
  downloadFileBlockMessage,
  hardwareFitPresentation,
  licenseClassPresentation,
  matchesDiscoverFitFilter,
  type DiscoverFitFilter,
  type ModelCardTarget,
} from '#lib/worker-models-workspace.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Checkbox } from '#lib/components/ui/checkbox/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'

type DiscoverSubMode = 'curated' | 'hub'

interface Props {
  worker: WorkerDetailView
  installedModels: WorkerModelInventoryItem[]
  onOpenModelCard: (target: ModelCardTarget) => void
  onDownloadPackage: (item: DiscoverModelItem, pkg: DiscoverModelPackage) => void
  onDownloadHubSelection: (
    resolved: HubResolvedRepoView,
    filenames: string[],
    workerModelId: string,
    engineId: string,
  ) => void
  onOpenHubCredentials: () => void
}

let {
  worker,
  installedModels,
  onOpenModelCard,
  onDownloadPackage,
  onDownloadHubSelection,
  onOpenHubCredentials,
}: Props = $props()

const isOnline = $derived(worker.connection_state === 'online' && worker.admin_state !== 'revoked')

let subMode = $state<DiscoverSubMode>('curated')

const subModeOptions: SegmentedControlOption<DiscoverSubMode>[] = $derived([
  { value: 'curated', label: m.workers_discover_mode_curated() },
  { value: 'hub', label: m.workers_discover_mode_hub() },
])

// ── Mode 1: Engine Compatible List ──

let taskFilter = $state<string>('all')
let languageFilter = $state<string>('all')
let streamingOnly = $state(false)
// Default to 'suitable' (recommended + compatible) so worker-ready models surface first!
let fitFilter = $state<DiscoverFitFilter>(DEFAULT_DISCOVER_FIT_FILTER)
let queryText = $state('')
let selectedPackageById = $state<Record<string, string>>({})

const discoverQuery = createQuery(() => ({
  queryKey: ['worker-models-discover', worker.id, taskFilter, languageFilter, streamingOnly],
  queryFn: () =>
    admin.workers.models.discover(worker.id, {
      task: taskFilter === 'all' ? undefined : taskFilter,
      language: languageFilter === 'all' ? undefined : languageFilter,
      streaming: streamingOnly ? true : undefined,
    }),
  enabled: subMode === 'curated',
}))

const discoverData = $derived(discoverQuery.data)
const allDiscoverItems = $derived(discoverData?.items ?? [])

const installedKeys = $derived.by(() => {
  const map: Record<string, true> = {}
  for (const item of installedModels) {
    map[`${item.engine_id}::${item.model_id}`] = true
    if (item.source?.source_repo) map[`repo::${item.source.source_repo}`] = true
  }
  return map
})

const availableLanguages = $derived.by(() => {
  const seen: Record<string, true> = {}
  const list: string[] = []
  for (const item of allDiscoverItems) {
    for (const lang of item.languages) {
      if (!seen[lang]) {
        seen[lang] = true
        list.push(lang)
      }
    }
  }
  return list.sort()
})

const filteredDiscoverItems = $derived.by(() => {
  const q = queryText.trim().toLowerCase()
  return allDiscoverItems.filter((item) => {
    if (!matchesDiscoverFitFilter(item.hardware_fit.tier, fitFilter)) return false
    if (!q) return true
    const hay = [
      item.display_name,
      item.family,
      item.description,
      item.source_repo ?? '',
      item.engine_id,
      ...item.tasks,
      ...item.languages,
    ]
      .join(' ')
      .toLowerCase()
    return hay.includes(q)
  })
})

function resolveSelectedPackage(item: DiscoverModelItem): DiscoverModelPackage | null {
  if (item.packages.length === 0) return null
  const chosenId = selectedPackageById[item.family]
  if (chosenId) {
    const match = item.packages.find((p) => p.package_id === chosenId)
    if (match) return match
  }
  return (
    item.packages.find((p) => p.hardware_fit.tier === 'recommended') ??
    item.packages.find((p) => p.hardware_fit.tier === 'compatible') ??
    item.packages[0]
  )
}

function setSelectedPackage(family: string, packageId: string): void {
  selectedPackageById = { ...selectedPackageById, [family]: packageId }
}

const fitFilterOptions: SegmentedControlOption<DiscoverFitFilter>[] = $derived([
  { value: 'suitable', label: m.workers_discover_fit_filter_suitable() },
  { value: 'recommended', label: m.workers_discover_fit_filter_recommended() },
  { value: 'all', label: m.workers_discover_fit_filter_all() },
])

// ── Mode 2: Search Model Hub ──

let hubKind = $state<HubKind>('huggingface')
let hubRepoId = $state('')
let hubRevision = $state('')
let hubEngineFamily = $state('audio.cpp')
let hubEndpointBaseUrl = $state('')
let hubDelegateToWorker = $state(false)

let hubResolving = $state(false)
let hubError = $state('')
let hubRepos = $state<HubResolvedRepoView[]>([])
let hubSelectedRepoId = $state<string | null>(null)
let hubWorkerModelId = $state('')
let hubSelectedFiles = $state<Record<string, boolean>>({})

const hubResolved = $derived(hubRepos.find((r) => r.repo_id === hubSelectedRepoId) ?? hubRepos[0] ?? null)

const hubKindOptions: SegmentedControlOption<HubKind>[] = $derived([
  { value: 'huggingface', label: 'Hugging Face' },
  { value: 'modelscope', label: 'ModelScope' },
])

const selectedHubFilenames = $derived(
  (hubResolved?.variants ?? []).filter((v) => Boolean(hubSelectedFiles[v.filename])).map((v) => v.filename),
)

const selectedHubTotalBytes = $derived(
  (hubResolved?.variants ?? [])
    .filter((v) => Boolean(hubSelectedFiles[v.filename]))
    .reduce((acc, v) => acc + v.size_bytes, 0),
)

const selectedHubFilesResult = $derived(
  hubResolved ? buildFilesFromHubSelection(hubResolved, selectedHubFilenames) : null,
)

function selectResolvedRepo(repo: HubResolvedRepoView): void {
  hubSelectedRepoId = repo.repo_id
  const downloadableVariants = repo.variants.filter((v) => buildFilesFromHubSelection(repo, [v.filename]).ok)
  const firstPreferred =
    downloadableVariants.find((v) => v.hardware_fit.tier === 'recommended') ??
    downloadableVariants.find((v) => v.hardware_fit.tier === 'compatible') ??
    downloadableVariants[0]
  if (firstPreferred) {
    hubSelectedFiles = { [firstPreferred.filename]: true }
    hubWorkerModelId = buildHubWorkerModelId(repo.hub, repo.repo_id, [firstPreferred.filename])
  } else {
    hubSelectedFiles = {}
    hubWorkerModelId = buildHubWorkerModelId(repo.hub, repo.repo_id, [])
  }
}

async function handleHubResolve(event: SubmitEvent): Promise<void> {
  event.preventDefault()
  const trimmed = hubRepoId.trim()
  if (!trimmed || hubResolving) return

  const looksLikeRepoId = trimmed.includes('/') && !trimmed.includes(' ')
  hubResolving = true
  hubError = ''
  hubRepos = []
  hubSelectedRepoId = null
  hubSelectedFiles = {}
  try {
    const resp = await admin.workers.models.hubResolve(worker.id, {
      hub: hubKind,
      ...(looksLikeRepoId ? { repo_id: trimmed } : { query: trimmed }),
      revision: hubRevision.trim() || undefined,
      endpoint_base_url: hubEndpointBaseUrl.trim() || undefined,
      delegate_to_worker: hubDelegateToWorker,
    })
    hubRepos = resp.repos
    if (resp.repos.length > 0) {
      selectResolvedRepo(resp.repos[0])
    }
  } catch (err) {
    hubError = localizeBackendErrorMessage(err)
  } finally {
    hubResolving = false
  }
}

function toggleHubFile(filename: string, checked: boolean): void {
  const next = { ...hubSelectedFiles, [filename]: checked }
  hubSelectedFiles = next
  if (hubResolved) {
    const chosen = hubResolved.variants.filter((v) => Boolean(next[v.filename])).map((v) => v.filename)
    hubWorkerModelId = buildHubWorkerModelId(hubResolved.hub, hubResolved.repo_id, chosen)
  }
}

function triggerHubDownload(): void {
  if (!hubResolved || selectedHubFilenames.length === 0) return
  const targetModelId =
    hubWorkerModelId.trim() || buildHubWorkerModelId(hubResolved.hub, hubResolved.repo_id, selectedHubFilenames)
  const targetEngineId = hubEngineFamily.trim() || 'audio.cpp'
  onDownloadHubSelection(hubResolved, selectedHubFilenames, targetModelId, targetEngineId)
}
</script>

<div class="flex flex-col gap-5" data-slot="worker-models-discover-tab">
  <!-- Mode switcher -->
  <div class="flex flex-wrap items-center justify-between gap-3">
    <SegmentedControl
      options={subModeOptions}
      value={subMode}
      ariaLabel={m.workers_discover_mode_aria()}
      onValueChange={(val: DiscoverSubMode) => {
        subMode = val
      }} />

    <div class="flex items-center gap-2">
      <Button type="button" variant="outline" size="sm" onclick={onOpenHubCredentials}>
        <KeyRoundIcon data-icon="inline-start" />{m.workers_download_settings_action()}
      </Button>
      {#if subMode === 'curated'}
        <Button
          type="button"
          variant="outline"
          size="sm"
          disabled={discoverQuery.isFetching}
          onclick={() => void discoverQuery.refetch()}>
          {#if discoverQuery.isFetching}
            <Spinner data-icon="inline-start" />
          {:else}
            <RefreshCwIcon data-icon="inline-start" />
          {/if}
          {m.common_refresh()}
        </Button>
      {/if}
    </div>
  </div>

  {#if !isOnline}
    <p class="text-xs text-muted-foreground">{m.workers_comp_disabled_offline()}</p>
  {/if}

  {#if subMode === 'curated'}
    <!-- Mode 1: Engine Compatible List -->
    <div class="flex flex-col gap-3 rounded-lg border border-border bg-card/50 p-3">
      <div class="flex flex-wrap items-center gap-2.5">
        <div class="relative min-w-48 flex-1 sm:max-w-64">
          <SearchIcon
            class="pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-muted-foreground" />
          <Input
            class="pl-8 text-xs"
            aria-label={m.workers_discover_search_placeholder()}
            placeholder={m.workers_discover_search_placeholder()}
            bind:value={queryText} />
        </div>

        <Select.Root
          type="single"
          value={taskFilter}
          onValueChange={(val: string) => {
            taskFilter = val
          }}>
          <Select.Trigger class="w-32 text-xs" aria-label={m.workers_discover_filter_task()}>
            {taskFilter === 'all' ? m.workers_discover_all_tasks() : taskFilter.toUpperCase()}
          </Select.Trigger>
          <Select.Content>
            <Select.Item value="all">{m.workers_discover_all_tasks()}</Select.Item>
            <Select.Item value="tts">TTS</Select.Item>
            <Select.Item value="asr">ASR</Select.Item>
          </Select.Content>
        </Select.Root>

        {#if availableLanguages.length > 0 || languageFilter !== 'all'}
          <Select.Root
            type="single"
            value={languageFilter}
            onValueChange={(val: string) => {
              languageFilter = val
            }}>
            <Select.Trigger class="w-36 text-xs" aria-label={m.workers_discover_filter_language()}>
              {languageFilter === 'all' ? m.workers_discover_all_languages() : languageFilter}
            </Select.Trigger>
            <Select.Content>
              <Select.Item value="all">{m.workers_discover_all_languages()}</Select.Item>
              {#each availableLanguages as lang (lang)}
                <Select.Item value={lang}>{lang}</Select.Item>
              {/each}
            </Select.Content>
          </Select.Root>
        {/if}

        <label class="flex cursor-pointer items-center gap-2 px-1 text-xs text-foreground">
          <Switch bind:checked={streamingOnly} />
          <span>{m.workers_discover_streaming_only()}</span>
        </label>
      </div>

      <div class="flex flex-wrap items-center justify-between gap-2 border-t border-border/70 pt-2.5">
        <SegmentedControl
          options={fitFilterOptions}
          value={fitFilter}
          ariaLabel={m.workers_discover_fit_filter_aria()}
          onValueChange={(val: DiscoverFitFilter) => {
            fitFilter = val
          }} />
        {#if discoverData}
          <span class="font-technical text-xs text-muted-foreground tabular-nums">
            {m.workers_discover_count_shown({ shown: filteredDiscoverItems.length, total: allDiscoverItems.length })}
          </span>
        {/if}
      </div>
    </div>

    {#if discoverData?.source_degraded}
      <Alert.Root variant="warning" data-slot="discover-upstream-degraded">
        <TriangleAlertIcon />
        <Alert.Title>{m.workers_discover_upstream_degraded_title()}</Alert.Title>
        <Alert.Description>
          {m.workers_discover_upstream_degraded_desc()}
          {#if discoverData.degraded_reason}
            <span class="mt-1 block font-technical text-xs text-muted-foreground">{discoverData.degraded_reason}</span>
          {/if}
        </Alert.Description>
      </Alert.Root>
    {/if}

    {#if discoverQuery.isPending}
      <div class="flex flex-col gap-3 border-y py-4">
        <Skeleton class="h-20 w-full" />
        <Skeleton class="h-20 w-full" />
      </div>
    {:else if discoverQuery.isError}
      <RequestFailure
        title={m.workers_discover_load_failed()}
        message={localizeBackendErrorMessage(discoverQuery.error)}
        retry={() => discoverQuery.refetch()}
        retrying={discoverQuery.isFetching} />
    {:else if filteredDiscoverItems.length === 0}
      <div class="flex flex-col items-start gap-2 border-y py-8 text-sm text-muted-foreground">
        <p>{m.workers_discover_empty()}</p>
        {#if fitFilter !== 'all'}
          <Button type="button" variant="outline" size="xs" onclick={() => (fitFilter = 'all')}>
            {m.workers_discover_show_all_fits()}
          </Button>
        {/if}
      </div>
    {:else}
      <div class="divide-y divide-border border-y">
        {#each filteredDiscoverItems as item (item.family)}
          {@const selectedPkg = resolveSelectedPackage(item)}
          {@const selectedPkgFiles = selectedPkg ? buildFilesFromDiscoverPackage(item, selectedPkg) : null}
          {@const activeFit = selectedPkg?.hardware_fit ?? item.hardware_fit}
          {@const fitMeta = hardwareFitPresentation(activeFit.tier)}
          {@const licMeta = licenseClassPresentation(item.license_class)}
          {@const isInstalled =
            (selectedPkg != null && Boolean(installedKeys[`${item.engine_id}::${selectedPkg.worker_model_id}`])) ||
            (item.source_repo != null && Boolean(installedKeys[`repo::${item.source_repo}`]))}

          <article class="flex flex-col gap-3 py-4" data-discover-family={item.family}>
            <div class="flex flex-col gap-3 lg:flex-row lg:items-start lg:justify-between">
              <div class="min-w-0 flex-1 space-y-1.5">
                <div class="flex flex-wrap items-center gap-2">
                  <h3 class="text-sm font-semibold text-foreground">{item.display_name}</h3>
                  <Badge variant="outline" class="font-technical text-[11px]">{item.engine_id}</Badge>

                  {#if fitMeta.tier === 'recommended' || fitMeta.tier === 'insufficient_memory'}
                    <StatusIndicator compact tone={fitMeta.tone} label={fitMeta.label} />
                  {:else}
                    <Badge variant={fitMeta.tier === 'compatible' ? 'secondary' : 'outline'} class="text-[11px]">
                      {fitMeta.label}
                    </Badge>
                  {/if}

                  <Badge variant={licMeta.tone === 'warning' ? 'outline' : 'secondary'} class="text-[11px]">
                    {item.license_id || licMeta.label}
                  </Badge>

                  {#if item.gated}
                    <Badge variant="outline" class="gap-1 border-warning/40 text-[11px] text-warning">
                      <LockIcon class="size-3" />{m.workers_license_gated_badge()}
                    </Badge>
                  {/if}

                  {#if isInstalled}
                    <Badge variant="secondary" class="gap-1 text-[11px]">
                      <CheckIcon class="size-3" />{m.workers_discover_installed_badge()}
                    </Badge>
                  {/if}
                </div>

                {#if item.description}
                  <p class="text-xs text-muted-foreground">{item.description}</p>
                {/if}

                <div class="flex flex-wrap items-center gap-x-4 gap-y-1 text-xs text-muted-foreground">
                  {#if item.source_repo}
                    <TechnicalValue value={item.source_repo} />
                  {/if}
                  <span class="font-technical tabular-nums">
                    {m.workers_card_est_vram_short({ bytes: formatBytes(activeFit.estimated_vram_bytes) })}
                    {#if activeFit.available_memory_bytes != null}
                      / {formatBytes(activeFit.available_memory_bytes)}
                    {/if}
                  </span>
                </div>

                <div class="flex flex-wrap items-center gap-1.5 text-xs">
                  {#each item.tasks as task (task)}
                    <Badge variant="outline" class="font-technical text-[11px] uppercase">{task}</Badge>
                  {/each}
                  {#if item.supports_streaming}
                    <Badge variant="secondary" class="text-[11px]">{m.workers_discover_streaming_badge()}</Badge>
                  {/if}
                  {#if item.languages.length > 0}
                    <span class="font-technical text-muted-foreground">{item.languages.join(', ')}</span>
                  {/if}
                </div>
              </div>

              <!-- Package picker + Card + Download / Install Engine CTA -->
              <div class="flex flex-wrap items-center gap-2">
                {#if item.packages.length > 1 && selectedPkg}
                  <Select.Root
                    type="single"
                    value={selectedPkg.package_id}
                    onValueChange={(val: string) => setSelectedPackage(item.family, val)}>
                    <Select.Trigger
                      class="w-auto min-w-44 max-w-full gap-2 text-xs"
                      aria-label={m.workers_discover_package_aria()}>
                      <span class="truncate">
                        {selectedPkg.label || selectedPkg.package_id} ({formatBytes(selectedPkg.weight_bytes)})
                      </span>
                    </Select.Trigger>
                    <Select.Content>
                      {#each item.packages as pkg (pkg.package_id)}
                        <Select.Item value={pkg.package_id}>
                          {pkg.label || pkg.package_id} · {formatBytes(pkg.weight_bytes)}
                        </Select.Item>
                      {/each}
                    </Select.Content>
                  </Select.Root>
                {:else if selectedPkg}
                  <span class="font-technical text-xs text-muted-foreground tabular-nums">
                    {selectedPkg.quant ? `${selectedPkg.quant} · ` : ''}{formatBytes(selectedPkg.weight_bytes)}
                  </span>
                {/if}

                {#if item.source_repo}
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    onclick={() =>
                      onOpenModelCard({
                        hub: 'huggingface',
                        repo_id: item.source_repo!,
                        engine_family: item.engine_id,
                        display_name: item.display_name,
                        discoverItem: item,
                      })}>
                    <BookOpenIcon data-icon="inline-start" />{m.workers_models_action_card()}
                  </Button>
                {/if}

                {#if fitMeta.requiresEngineInstall}
                  <Button
                    variant="outline"
                    size="sm"
                    href={`${resolve('/workers/[id]', { id: worker.id })}?view=overview#worker-components`}>
                    <WrenchIcon data-icon="inline-start" />{m.workers_discover_install_engine_action()}
                  </Button>
                {:else if selectedPkg}
                  <Button
                    type="button"
                    variant={fitMeta.requiresSoftConfirm ? 'outline' : 'default'}
                    size="sm"
                    disabled={!isOnline || !selectedPkgFiles?.ok}
                    onclick={() => onDownloadPackage(item, selectedPkg)}>
                    <DownloadIcon data-icon="inline-start" />{m.workers_discover_download_action()}
                  </Button>
                {/if}
              </div>
            </div>
            {#if !fitMeta.requiresEngineInstall && selectedPkg && selectedPkgFiles && !selectedPkgFiles.ok}
              <p class="text-xs text-muted-foreground">{downloadFileBlockMessage(selectedPkgFiles.reason)}</p>
            {/if}
          </article>
        {/each}
      </div>
    {/if}
  {:else}
    <!-- Mode 2: Search Model Hub (Hugging Face / ModelScope) -->
    <form
      class="flex flex-col gap-4 rounded-lg border border-border bg-card/50 p-4"
      data-slot="hub-resolve-form"
      onsubmit={handleHubResolve}>
      <div class="flex flex-wrap items-center justify-between gap-3">
        <SegmentedControl
          options={hubKindOptions}
          value={hubKind}
          ariaLabel={m.workers_hub_select_aria()}
          onValueChange={(val: HubKind) => {
            hubKind = val
          }} />

        <label class="flex cursor-pointer items-center gap-2 text-xs text-foreground">
          <Checkbox bind:checked={hubDelegateToWorker} disabled={hubResolving} />
          <span>{m.workers_hub_delegate_to_worker()}</span>
        </label>
      </div>

      <div class="grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-4">
        <Field.Field class="sm:col-span-2">
          <Field.Label for="hub-repo-id">{m.workers_hub_repo_label()}</Field.Label>
          <Input
            id="hub-repo-id"
            class="font-technical text-xs"
            disabled={hubResolving}
            bind:value={hubRepoId}
            placeholder="hexgrad/Kokoro-82M" />
        </Field.Field>

        <Field.Field>
          <Field.Label for="hub-revision">{m.workers_hub_revision_label()}</Field.Label>
          <Input
            id="hub-revision"
            class="font-technical text-xs"
            disabled={hubResolving}
            bind:value={hubRevision}
            placeholder="main" />
        </Field.Field>

        <Field.Field>
          <Field.Label for="hub-engine-family">{m.workers_import_engine_label()}</Field.Label>
          <Input
            id="hub-engine-family"
            class="font-technical text-xs"
            disabled={hubResolving}
            bind:value={hubEngineFamily}
            placeholder="audio.cpp" />
        </Field.Field>
      </div>

      <div class="flex flex-col gap-3 sm:flex-row sm:items-end sm:justify-between">
        <Field.Field class="flex-1 sm:max-w-md">
          <Field.Label for="hub-endpoint-base">{m.workers_hub_endpoint_label()}</Field.Label>
          <Input
            id="hub-endpoint-base"
            class="font-technical text-xs"
            disabled={hubResolving}
            bind:value={hubEndpointBaseUrl}
            placeholder="https://hf-mirror.com" />
        </Field.Field>

        <Button type="submit" size="sm" disabled={hubResolving || !hubRepoId.trim()}>
          {#if hubResolving}
            <Spinner data-icon="inline-start" />
          {:else}
            <SearchIcon data-icon="inline-start" />
          {/if}
          {m.workers_hub_resolve_action()}
        </Button>
      </div>
    </form>

    {#if hubError}
      <p class="text-sm text-destructive" role="alert">{hubError}</p>
    {/if}

    {#if hubRepos.length > 1}
      <div class="flex flex-wrap items-center gap-2">
        {#each hubRepos as repo (repo.repo_id)}
          <Button
            type="button"
            variant={hubResolved?.repo_id === repo.repo_id ? 'default' : 'outline'}
            size="xs"
            class="font-technical text-xs"
            onclick={() => selectResolvedRepo(repo)}>
            {repo.repo_id}
          </Button>
        {/each}
      </div>
    {/if}

    {#if hubResolved}
      {@const resolvedLic = licenseClassPresentation(hubResolved.license_class)}
      <section class="flex flex-col gap-4 rounded-lg border border-border bg-card p-4" data-slot="hub-resolved-repo">
        <div class="flex flex-col gap-3 sm:flex-row sm:items-start sm:justify-between">
          <div class="min-w-0 flex-1 space-y-1.5">
            <div class="flex flex-wrap items-center gap-2">
              <h3 class="text-sm font-semibold text-foreground">{hubResolved.repo_id}</h3>
              {#if hubResolved.revision}
                <Badge variant="outline" class="font-technical text-[11px]">{hubResolved.revision}</Badge>
              {/if}
              <Badge variant={resolvedLic.tone === 'warning' ? 'outline' : 'secondary'} class="text-[11px]">
                {hubResolved.license_id || resolvedLic.label}
              </Badge>
              {#if hubResolved.gated}
                <Badge variant="outline" class="gap-1 border-warning/40 text-[11px] text-warning">
                  <LockIcon class="size-3" />{m.workers_license_gated_badge()}
                </Badge>
              {/if}
            </div>

            {#if hubResolved.gated && !hubResolved.gated_token_configured}
              <div class="flex flex-wrap items-center gap-2 text-xs text-warning">
                <span>{m.workers_license_gated_missing_note()}</span>
                <Button type="button" variant="outline" size="xs" onclick={onOpenHubCredentials}>
                  {m.workers_license_configure_token()}
                </Button>
              </div>
            {/if}
          </div>

          <Button
            type="button"
            variant="outline"
            size="sm"
            onclick={() =>
              onOpenModelCard({
                hub: hubResolved.hub,
                repo_id: hubResolved.repo_id,
                revision: hubResolved.revision,
                engine_family: hubEngineFamily.trim() || undefined,
                endpoint_base_url: hubEndpointBaseUrl.trim() || undefined,
                delegate_to_worker: hubDelegateToWorker,
                display_name: hubResolved.repo_id,
              })}>
            <BookOpenIcon data-icon="inline-start" />{m.workers_models_action_card()}
          </Button>
        </div>

        {#if hubResolved.variants.length === 0}
          <p class="text-xs text-muted-foreground">{m.workers_hub_no_compatible_files()}</p>
        {:else}
          <div class="flex flex-col gap-3">
            <Field.Field class="max-w-md">
              <Field.Label for="hub-worker-model-id">{m.workers_import_model_id_label()}</Field.Label>
              <Input id="hub-worker-model-id" class="font-technical text-xs" bind:value={hubWorkerModelId} />
            </Field.Field>

            <div class="divide-y divide-border rounded-lg border border-border">
              {#each hubResolved.variants as variant, variantIdx (variant.filename)}
                {@const varFit = hardwareFitPresentation(variant.hardware_fit.tier)}
                {@const varFiles = buildFilesFromHubSelection(hubResolved, [variant.filename])}
                {@const variantCheckboxId = `hub-variant-${variantIdx}`}
                <div class="flex flex-wrap items-center justify-between gap-3 px-3 py-2.5 hover:bg-muted/30">
                  <div class="flex min-w-0 flex-1 items-start gap-2.5">
                    <Checkbox
                      id={variantCheckboxId}
                      checked={Boolean(hubSelectedFiles[variant.filename])}
                      disabled={!varFiles.ok}
                      onCheckedChange={(checked: boolean | 'indeterminate') =>
                        toggleHubFile(variant.filename, checked === true)}
                      class="mt-0.5" />
                    <label
                      for={variantCheckboxId}
                      class={['min-w-0 flex-1 space-y-0.5', varFiles.ok ? 'cursor-pointer' : 'cursor-not-allowed']}>
                      <div class="flex flex-wrap items-center gap-2">
                        <span class="font-technical text-xs font-medium text-foreground wrap-anywhere">
                          {variant.filename}
                        </span>
                        {#if varFit.tier === 'recommended' || varFit.tier === 'insufficient_memory'}
                          <StatusIndicator compact tone={varFit.tone} label={varFit.label} />
                        {:else}
                          <Badge variant={varFit.tier === 'compatible' ? 'secondary' : 'outline'} class="text-[11px]">
                            {varFit.label}
                          </Badge>
                        {/if}
                      </div>
                      <p class="font-technical text-[11px] text-muted-foreground tabular-nums">
                        {formatBytes(variant.size_bytes)} · {m.workers_card_est_vram_short({
                          bytes: formatBytes(variant.hardware_fit.estimated_vram_bytes),
                        })}
                        {#if variant.checksum}
                          · {variant.checksum.kind}
                        {/if}
                      </p>
                      {#if !varFiles.ok}
                        <p class="text-xs text-muted-foreground">{downloadFileBlockMessage(varFiles.reason)}</p>
                      {/if}
                    </label>
                  </div>
                </div>
              {/each}
            </div>

            <div class="flex flex-wrap items-center justify-between gap-2">
              <span class="font-technical text-xs text-muted-foreground tabular-nums">
                {m.workers_hub_selected_summary({
                  count: selectedHubFilenames.length,
                  bytes: formatBytes(selectedHubTotalBytes),
                })}
              </span>
              <Button
                type="button"
                size="sm"
                disabled={!isOnline || !selectedHubFilesResult?.ok}
                onclick={triggerHubDownload}>
                <DownloadIcon data-icon="inline-start" />{m.workers_hub_download_selected()}
              </Button>
            </div>
          </div>
        {/if}
      </section>
    {/if}
  {/if}
</div>
