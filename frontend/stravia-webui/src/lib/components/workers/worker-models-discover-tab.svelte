<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import BookOpenIcon from '@lucide/svelte/icons/book-open'
import CheckIcon from '@lucide/svelte/icons/check'
import CpuIcon from '@lucide/svelte/icons/cpu'
import DownloadIcon from '@lucide/svelte/icons/download'
import KeyRoundIcon from '@lucide/svelte/icons/key-round'
import LockIcon from '@lucide/svelte/icons/lock'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import SearchIcon from '@lucide/svelte/icons/search'
import SparklesIcon from '@lucide/svelte/icons/sparkles'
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
  downloadProgressPercent,
  formatShortReleaseDate,
  hardwareFitPresentation,
  isActiveDownloadStatus,
  isItemDownloadable,
  isPackageDownloadable,
  licenseClassPresentation,
  matchesDiscoverFitFilter,
  pickDefaultDiscoverPackage,
  sortDiscoverItems,
  vramUsageRatio,
  type DiscoverFitFilter,
  type DiscoverSortOrder,
  type LiveDownloadJob,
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
  downloadJobs?: LiveDownloadJob[]
  onOpenModelCard: (target: ModelCardTarget) => void
  onDownloadPackage: (item: DiscoverModelItem, pkg: DiscoverModelPackage) => void
  onDownloadHubSelection: (
    resolved: HubResolvedRepoView,
    filenames: string[],
    workerModelId: string,
    engineId: string,
  ) => void
  onOpenHubCredentials: () => void
  onGoToDownloads?: () => void
}

let {
  worker,
  installedModels,
  downloadJobs = [],
  onOpenModelCard,
  onDownloadPackage,
  onDownloadHubSelection,
  onOpenHubCredentials,
  onGoToDownloads,
}: Props = $props()

const queryClient = useQueryClient()
const isOnline = $derived(worker.connection_state === 'online' && worker.admin_state !== 'revoked')

let subMode = $state<DiscoverSubMode>('curated')

const subModeOptions: SegmentedControlOption<DiscoverSubMode>[] = $derived([
  { value: 'curated', label: m.workers_discover_mode_curated() },
  { value: 'hub', label: m.workers_discover_mode_hub() },
])

// ── Mode 1: Fast Client-Filtered Catalog ──

let categoryFilter = $state<string>('all')
let engineFilter = $state<string>('all')
let taskFilter = $state<string>('all')
let languageFilter = $state<string>('all')
let streamingOnly = $state(false)
let showUnavailable = $state(false)
let fitFilter = $state<DiscoverFitFilter>(DEFAULT_DISCOVER_FIT_FILTER)
let sortOrder = $state<DiscoverSortOrder>('recommended')
let queryText = $state('')
let selectedPackageById = $state<Record<string, string>>({})
let manualRefreshing = $state(false)

// Fetch the full catalog ONCE per worker (5 min staleTime) and filter instantaneously in memory.
const discoverQuery = createQuery(() => ({
  queryKey: ['worker-models-discover', worker.id],
  queryFn: () => admin.workers.models.discover(worker.id),
  enabled: subMode === 'curated',
  staleTime: 5 * 60_000,
}))

async function handleForceRefresh(): Promise<void> {
  if (manualRefreshing) return
  manualRefreshing = true
  try {
    const fresh = await admin.workers.models.discover(worker.id, { refresh: true })
    queryClient.setQueryData(['worker-models-discover', worker.id], fresh)
  } catch {
    await discoverQuery.refetch()
  } finally {
    manualRefreshing = false
  }
}

const discoverData = $derived(discoverQuery.data)
const allDiscoverItems = $derived(discoverData?.items ?? [])
const engineSummaries = $derived(discoverData?.engines ?? [])

// Hardware context summary for top strip
const hardwareSummary = $derived.by(() => {
  const hw = worker.hardware_snapshot
  if (!hw) return null
  const primaryGpu = hw.gpu_devices.reduce<(typeof hw.gpu_devices)[number] | null>((best, g) => {
    if (!best || g.total_vram_bytes > best.total_vram_bytes) return g
    return best
  }, null)
  if (primaryGpu && primaryGpu.total_vram_bytes > 0) {
    return m.workers_discover_hardware_gpu({ name: primaryGpu.name, vram: formatBytes(primaryGpu.total_vram_bytes) })
  }
  return m.workers_discover_hardware_cpu({ ram: formatBytes(hw.total_memory_bytes) })
})

const installedKeys = $derived.by(() => {
  const map: Record<string, true> = {}
  for (const item of installedModels) {
    map[`${item.engine_id}::${item.model_id}`] = true
    if (item.source?.source_repo) map[`repo::${item.source.source_repo}`] = true
  }
  return map
})

const activeJobByModelKey = $derived.by(() => {
  const map: Record<string, LiveDownloadJob> = {}
  for (const job of downloadJobs) {
    if (!isActiveDownloadStatus(job.status)) continue
    map[`${job.engine_id}::${job.worker_model_id}`] = job
  }
  return map
})

const availableCategories = $derived.by(() => {
  if (discoverData?.facets?.categories?.length) {
    return discoverData.facets.categories
  }
  const counts: Record<string, number> = {}
  for (const item of allDiscoverItems) {
    const cat = item.category || 'audio'
    counts[cat] = (counts[cat] ?? 0) + 1
  }
  return Object.entries(counts).map(([value, count]) => ({ value, count }))
})

const availableTasks = $derived.by(() => {
  const counts: Record<string, number> = {}
  for (const item of allDiscoverItems) {
    if (categoryFilter !== 'all' && (item.category || 'audio') !== categoryFilter) continue
    if (engineFilter !== 'all' && item.engine_id !== engineFilter) continue
    if (!showUnavailable && !isItemDownloadable(item)) continue
    for (const task of item.tasks) {
      counts[task] = (counts[task] ?? 0) + 1
    }
  }
  const priority = ['tts', 'asr', 'clone', 'music', 'edit', 'design', 'chat', 'embedding', 'image', 'video']
  return Object.entries(counts)
    .map(([value, count]) => ({ value, count }))
    .sort((a, b) => {
      const ia = priority.indexOf(a.value)
      const ib = priority.indexOf(b.value)
      if (ia !== -1 && ib !== -1) return ia - ib
      if (ia !== -1) return -1
      if (ib !== -1) return 1
      return b.count - a.count
    })
})

const availableLanguages = $derived.by(() => {
  if (discoverData?.facets?.languages?.length) return discoverData.facets.languages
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

const unavailableCount = $derived(allDiscoverItems.filter((item) => !isItemDownloadable(item)).length)

const filteredDiscoverItems = $derived.by(() => {
  const q = queryText.trim().toLowerCase()
  const matched = allDiscoverItems.filter((item) => {
    if (categoryFilter !== 'all' && (item.category || 'audio') !== categoryFilter) return false
    if (engineFilter !== 'all' && item.engine_id !== engineFilter) return false
    if (taskFilter !== 'all' && !item.tasks.includes(taskFilter)) return false
    if (languageFilter !== 'all' && !item.languages.some((l) => l.toLowerCase() === languageFilter.toLowerCase())) {
      return false
    }
    if (streamingOnly && !item.supports_streaming) return false
    if (!showUnavailable && fitFilter !== 'all' && !isItemDownloadable(item)) return false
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
  return sortDiscoverItems(matched, sortOrder)
})

const featuredItems = $derived.by(() => {
  if (queryText.trim()) return []
  return filteredDiscoverItems.filter((item) => Boolean(item.featured) && isItemDownloadable(item)).slice(0, 6)
})

function categoryLabel(category: string): string {
  switch (category) {
    case 'audio':
      return m.workers_discover_category_audio()
    case 'text':
      return m.workers_discover_category_text()
    case 'image':
      return m.workers_discover_category_image()
    case 'video':
      return m.workers_discover_category_video()
    default:
      return category.toUpperCase()
  }
}

function resolveSelectedPackage(item: DiscoverModelItem): DiscoverModelPackage | null {
  if (item.packages.length === 0) return null
  const chosenId = selectedPackageById[item.family]
  if (chosenId) {
    const match = item.packages.find((p) => p.package_id === chosenId)
    if (match) return match
  }
  return pickDefaultDiscoverPackage(item)
}

function setSelectedPackage(family: string, packageId: string): void {
  selectedPackageById = { ...selectedPackageById, [family]: packageId }
}

function formatPackageSize(pkg: DiscoverModelPackage): string {
  return pkg.weight_bytes > 0 ? formatBytes(pkg.weight_bytes) : m.workers_discover_size_unknown()
}

function hasCnMirror(pkg: DiscoverModelPackage | null): boolean {
  return Boolean(pkg?.available_hubs?.includes('modelscope'))
}

function vramBarColor(tone: 'healthy' | 'warning' | 'destructive' | 'neutral'): string {
  switch (tone) {
    case 'healthy':
      return 'bg-emerald-500'
    case 'warning':
      return 'bg-amber-500'
    case 'destructive':
      return 'bg-destructive'
    default:
      return 'bg-muted-foreground/40'
  }
}

const fitFilterOptions: SegmentedControlOption<DiscoverFitFilter>[] = $derived([
  { value: 'suitable', label: m.workers_discover_fit_filter_suitable() },
  { value: 'recommended', label: m.workers_discover_fit_filter_recommended() },
  { value: 'all', label: m.workers_discover_fit_filter_all() },
])

// ── Mode 2: Search Model Hub ──

let hubKind = $state<HubKind>('modelscope')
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
  { value: 'modelscope', label: 'ModelScope' },
  { value: 'huggingface', label: 'Hugging Face' },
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
  <!-- Top Bar: Mode switcher + Hardware Context + Actions -->
  <div class="flex flex-wrap items-center justify-between gap-3">
    <div class="flex flex-wrap items-center gap-3">
      <SegmentedControl
        options={subModeOptions}
        value={subMode}
        ariaLabel={m.workers_discover_mode_aria()}
        onValueChange={(val: DiscoverSubMode) => {
          subMode = val
        }} />

      {#if hardwareSummary}
        <div
          class="inline-flex items-center gap-1.5 rounded-md border border-border/70 bg-muted/40 px-2.5 py-1 font-technical text-xs text-muted-foreground tabular-nums">
          <CpuIcon class="size-3.5 shrink-0 text-foreground/70" />
          <span>{hardwareSummary}</span>
        </div>
      {/if}
    </div>

    <div class="flex items-center gap-2">
      <Button type="button" variant="outline" size="sm" onclick={onOpenHubCredentials}>
        <KeyRoundIcon data-icon="inline-start" />{m.workers_download_settings_action()}
      </Button>
      {#if subMode === 'curated'}
        <Button
          type="button"
          variant="outline"
          size="sm"
          disabled={discoverQuery.isFetching || manualRefreshing}
          onclick={() => void handleForceRefresh()}>
          {#if discoverQuery.isFetching || manualRefreshing}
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
    <!-- Extensible Category & Engine Bar + Filters -->
    <div class="flex flex-col gap-3 rounded-lg border border-border bg-card/50 p-3">
      <!-- Category & Engine pills (auto-expands for future text/image/video & engines) -->
      {#if availableCategories.length > 1 || engineSummaries.length > 0 || availableTasks.length > 0}
        <div class="flex flex-wrap items-center justify-between gap-2 border-b border-border/60 pb-2.5">
          <div class="flex flex-wrap items-center gap-1.5">
            {#if availableCategories.length > 1}
              <Button
                type="button"
                size="xs"
                variant={categoryFilter === 'all' ? 'default' : 'ghost'}
                onclick={() => {
                  categoryFilter = 'all'
                  taskFilter = 'all'
                }}>
                {m.workers_discover_category_all()}
              </Button>
              {#each availableCategories as cat (cat.value)}
                <Button
                  type="button"
                  size="xs"
                  variant={categoryFilter === cat.value ? 'default' : 'ghost'}
                  onclick={() => {
                    categoryFilter = cat.value
                    taskFilter = 'all'
                  }}>
                  <span>{categoryLabel(cat.value)}</span>
                  <span class="ml-1 font-technical text-[11px] opacity-70 tabular-nums">{cat.count}</span>
                </Button>
              {/each}
              <span class="mx-1 h-4 w-px bg-border" aria-hidden="true"></span>
            {/if}

            <!-- Task sub-chips -->
            <Button
              type="button"
              size="xs"
              variant={taskFilter === 'all' ? 'secondary' : 'ghost'}
              onclick={() => (taskFilter = 'all')}>
              {m.workers_discover_all_tasks()}
            </Button>
            {#each availableTasks as t (t.value)}
              <Button
                type="button"
                size="xs"
                variant={taskFilter === t.value ? 'secondary' : 'ghost'}
                class="font-technical uppercase"
                onclick={() => (taskFilter = t.value)}>
                <span>{t.value}</span>
                <span class="ml-1 text-[11px] opacity-70 tabular-nums">{t.count}</span>
              </Button>
            {/each}
          </div>

          <!-- Engine pills -->
          {#if engineSummaries.length > 1}
            <div class="flex flex-wrap items-center gap-1">
              <Button
                type="button"
                size="xs"
                variant={engineFilter === 'all' ? 'secondary' : 'ghost'}
                onclick={() => (engineFilter = 'all')}>
                {m.workers_discover_engine_all()}
              </Button>
              {#each engineSummaries as eng (eng.engine_id)}
                <Button
                  type="button"
                  size="xs"
                  variant={engineFilter === eng.engine_id ? 'secondary' : 'ghost'}
                  class="font-technical"
                  onclick={() => (engineFilter = eng.engine_id)}>
                  {eng.display_name}
                  {#if eng.installed_version}
                    <span class="ml-1 opacity-70">{eng.installed_version}</span>
                  {/if}
                </Button>
              {/each}
            </div>
          {:else if engineSummaries.length === 1}
            <Badge variant="outline" class="font-technical text-[11px]">
              {engineSummaries[0].display_name}
              {#if engineSummaries[0].installed_version || discoverData?.engine_tag}
                · {engineSummaries[0].installed_version || discoverData?.engine_tag}
              {/if}
            </Badge>
          {/if}
        </div>
      {/if}

      <!-- Search + Secondary Filters + Sort -->
      <div class="flex flex-wrap items-center gap-2.5">
        <div class="relative min-w-48 flex-1 sm:max-w-72">
          <SearchIcon
            class="pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-muted-foreground" />
          <Input
            class="pl-8 text-xs"
            aria-label={m.workers_discover_search_placeholder()}
            placeholder={m.workers_discover_search_placeholder()}
            bind:value={queryText} />
        </div>

        {#if availableLanguages.length > 0 || languageFilter !== 'all'}
          <Select.Root
            type="single"
            value={languageFilter}
            onValueChange={(val: string) => {
              languageFilter = val
            }}>
            <Select.Trigger class="w-32 text-xs" aria-label={m.workers_discover_filter_language()}>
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

        <Select.Root
          type="single"
          value={sortOrder}
          onValueChange={(val: string) => {
            sortOrder = val as DiscoverSortOrder
          }}>
          <Select.Trigger class="w-36 text-xs" aria-label={m.workers_discover_sort_aria()}>
            {#if sortOrder === 'newest'}
              {m.workers_discover_sort_newest()}
            {:else if sortOrder === 'smallest'}
              {m.workers_discover_sort_smallest()}
            {:else if sortOrder === 'name'}
              {m.workers_discover_sort_name()}
            {:else}
              {m.workers_discover_sort_recommended()}
            {/if}
          </Select.Trigger>
          <Select.Content>
            <Select.Item value="recommended">{m.workers_discover_sort_recommended()}</Select.Item>
            <Select.Item value="newest">{m.workers_discover_sort_newest()}</Select.Item>
            <Select.Item value="smallest">{m.workers_discover_sort_smallest()}</Select.Item>
            <Select.Item value="name">{m.workers_discover_sort_name()}</Select.Item>
          </Select.Content>
        </Select.Root>

        <label class="flex cursor-pointer items-center gap-2 px-1 text-xs text-foreground">
          <Switch bind:checked={streamingOnly} />
          <span>{m.workers_discover_streaming_only()}</span>
        </label>
      </div>

      <div class="flex flex-wrap items-center justify-between gap-2 border-t border-border/70 pt-2.5">
        <div class="flex flex-wrap items-center gap-3">
          <SegmentedControl
            options={fitFilterOptions}
            value={fitFilter}
            ariaLabel={m.workers_discover_fit_filter_aria()}
            onValueChange={(val: DiscoverFitFilter) => {
              fitFilter = val
            }} />

          {#if unavailableCount > 0 && fitFilter !== 'all'}
            <label class="flex cursor-pointer items-center gap-1.5 text-xs text-muted-foreground">
              <Checkbox bind:checked={showUnavailable} />
              <span>{m.workers_discover_show_unavailable({ count: unavailableCount })}</span>
            </label>
          {/if}
        </div>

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
      <div class="grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-3">
        <Skeleton class="h-36 w-full rounded-lg" />
        <Skeleton class="h-36 w-full rounded-lg" />
        <Skeleton class="h-36 w-full rounded-lg" />
      </div>
      <div class="flex flex-col gap-3 border-y py-4">
        <Skeleton class="h-16 w-full" />
        <Skeleton class="h-16 w-full" />
      </div>
    {:else if discoverQuery.isError}
      <RequestFailure
        title={m.workers_discover_load_failed()}
        message={localizeBackendErrorMessage(discoverQuery.error)}
        retry={() => void handleForceRefresh()}
        retrying={discoverQuery.isFetching || manualRefreshing} />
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
      <!-- Featured Shelf: Per-category newly released models that run smoothly on THIS hardware -->
      {#if featuredItems.length > 0}
        <section class="flex flex-col gap-3" data-slot="discover-featured-shelf">
          <div class="flex items-center gap-2">
            <SparklesIcon class="size-4 text-primary" />
            <h2 class="text-sm font-semibold text-foreground">{m.workers_discover_featured_title()}</h2>
          </div>

          <div class="grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-3">
            {#each featuredItems as item (item.family)}
              {@const pkg = resolveSelectedPackage(item)}
              {@const pkgFiles = pkg ? buildFilesFromDiscoverPackage(item, pkg) : null}
              {@const activeFit = pkg?.hardware_fit ?? item.hardware_fit}
              {@const vramBar = vramUsageRatio(activeFit)}
              {@const releaseDate = formatShortReleaseDate(item.released_at)}
              {@const activeJob = pkg ? activeJobByModelKey[`${item.engine_id}::${pkg.worker_model_id}`] : undefined}
              {@const isInstalled =
                (pkg != null && Boolean(installedKeys[`${item.engine_id}::${pkg.worker_model_id}`])) ||
                (item.source_repo != null && Boolean(installedKeys[`repo::${item.source_repo}`]))}

              <article
                class="flex flex-col justify-between gap-3 rounded-lg border border-border/80 bg-card p-3.5 transition-colors hover:border-border"
                data-featured-family={item.family}>
                <div class="space-y-2">
                  <div class="flex items-start justify-between gap-2">
                    <div class="min-w-0">
                      <h3 class="truncate text-sm font-semibold text-foreground">{item.display_name}</h3>
                      <div class="mt-1 flex flex-wrap items-center gap-1.5">
                        {#each item.tasks.slice(0, 3) as task (task)}
                          <Badge variant="outline" class="font-technical text-[10px] uppercase">{task}</Badge>
                        {/each}
                        {#if pkg?.quant}
                          <Badge variant="secondary" class="font-technical text-[10px] uppercase">{pkg.quant}</Badge>
                        {/if}
                        {#if hasCnMirror(pkg)}
                          <Badge variant="secondary" class="text-[10px]">{m.workers_discover_mirror_cn_badge()}</Badge>
                        {/if}
                      </div>
                    </div>
                    {#if releaseDate}
                      <span class="shrink-0 font-technical text-[11px] text-muted-foreground tabular-nums">
                        {releaseDate}
                      </span>
                    {/if}
                  </div>

                  {#if item.description}
                    <p class="line-clamp-2 text-xs text-muted-foreground">{item.description}</p>
                  {/if}

                  {#if pkg}
                    <div class="space-y-1 pt-0.5">
                      <div
                        class="flex items-center justify-between font-technical text-[11px] text-muted-foreground tabular-nums">
                        <span>{formatPackageSize(pkg)}</span>
                        {#if vramBar}
                          <span>
                            {m.workers_card_est_vram_short({ bytes: formatBytes(activeFit.estimated_vram_bytes) })}
                            ({vramBar.actualPercent}%)
                          </span>
                        {/if}
                      </div>
                      {#if vramBar}
                        <div class="h-1.5 w-full overflow-hidden rounded-full bg-muted">
                          <div
                            class={['h-full rounded-full transition-all', vramBarColor(vramBar.tone)]}
                            style={`width: ${vramBar.barPercent}%`}>
                          </div>
                        </div>
                      {/if}
                    </div>
                  {/if}
                </div>

                <div class="flex items-center justify-between gap-2 border-t border-border/60 pt-2.5">
                  {#if pkg?.source_repo || item.source_repo}
                    <Button
                      type="button"
                      variant="ghost"
                      size="xs"
                      onclick={() =>
                        onOpenModelCard({
                          hub: 'huggingface',
                          repo_id: (pkg?.source_repo ?? item.source_repo)!,
                          revision: pkg?.source_revision ?? undefined,
                          engine_family: item.family,
                          display_name: item.display_name,
                          discoverItem: item,
                        })}>
                      <BookOpenIcon data-icon="inline-start" />{m.workers_models_action_card()}
                    </Button>
                  {:else}
                    <span></span>
                  {/if}

                  {#if isInstalled}
                    <Badge variant="secondary" class="gap-1 text-xs">
                      <CheckIcon class="size-3" />{m.workers_discover_installed_badge()}
                    </Badge>
                  {:else if activeJob}
                    {@const pct = downloadProgressPercent(activeJob.downloaded_bytes, activeJob.total_bytes)}
                    <Button type="button" variant="outline" size="xs" onclick={() => onGoToDownloads?.()}>
                      <Spinner data-icon="inline-start" />
                      <span class="font-technical tabular-nums">
                        {activeJob.status === 'queued' || pct == null
                          ? m.workers_discover_queued_badge()
                          : m.workers_discover_downloading_badge({ percent: pct })}
                      </span>
                    </Button>
                  {:else if pkg}
                    <Button
                      type="button"
                      size="xs"
                      disabled={!isOnline || !pkgFiles?.ok}
                      onclick={() => onDownloadPackage(item, pkg)}>
                      <DownloadIcon data-icon="inline-start" />{m.workers_discover_download_action()}
                    </Button>
                  {/if}
                </div>
              </article>
            {/each}
          </div>
        </section>
      {/if}

      <!-- Full Compact List -->
      <div class="divide-y divide-border border-y">
        {#each filteredDiscoverItems as item (item.family)}
          {@const selectedPkg = resolveSelectedPackage(item)}
          {@const selectedPkgFiles = selectedPkg ? buildFilesFromDiscoverPackage(item, selectedPkg) : null}
          {@const activeFit = selectedPkg?.hardware_fit ?? item.hardware_fit}
          {@const fitMeta = hardwareFitPresentation(activeFit.tier)}
          {@const vramBar = vramUsageRatio(activeFit)}
          {@const licMeta = licenseClassPresentation(item.license_class)}
          {@const releaseDate = formatShortReleaseDate(item.released_at)}
          {@const activeJob = selectedPkg
            ? activeJobByModelKey[`${item.engine_id}::${selectedPkg.worker_model_id}`]
            : undefined}
          {@const isInstalled =
            (selectedPkg != null && Boolean(installedKeys[`${item.engine_id}::${selectedPkg.worker_model_id}`])) ||
            (item.source_repo != null && Boolean(installedKeys[`repo::${item.source_repo}`]))}
          {@const effectiveRepo = selectedPkg?.source_repo ?? item.source_repo}
          {@const pkgDownloadable = selectedPkg ? isPackageDownloadable(item, selectedPkg) : false}

          <article class="flex flex-col gap-3 py-4" data-discover-family={item.family}>
            <div class="flex flex-col gap-3 lg:flex-row lg:items-start lg:justify-between">
              <div class="min-w-0 flex-1 space-y-1.5">
                <div class="flex flex-wrap items-center gap-2">
                  <h3 class="text-sm font-semibold text-foreground">{item.display_name}</h3>
                  <Badge variant="outline" class="font-technical text-[11px]">{item.engine_id}</Badge>

                  {#if item.featured}
                    <Badge variant="default" class="gap-1 text-[11px]">
                      <SparklesIcon class="size-3" />{m.workers_discover_featured_badge()}
                    </Badge>
                  {/if}

                  {#if fitMeta.tier === 'recommended' || fitMeta.tier === 'insufficient_memory'}
                    <StatusIndicator compact tone={fitMeta.tone} label={fitMeta.label} />
                  {:else}
                    <Badge variant={fitMeta.tier === 'compatible' ? 'secondary' : 'outline'} class="text-[11px]">
                      {fitMeta.label}
                    </Badge>
                  {/if}

                  {#if hasCnMirror(selectedPkg)}
                    <Badge variant="secondary" class="text-[11px]">{m.workers_discover_mirror_cn_badge()}</Badge>
                  {/if}

                  {#if selectedPkg && !pkgDownloadable && selectedPkg.download_block_reason}
                    <Badge variant="outline" class="text-[11px] text-muted-foreground">
                      {m.workers_discover_unsupported_badge()}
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

                <div class="flex flex-wrap items-center gap-x-4 gap-y-1.5 text-xs text-muted-foreground">
                  {#if effectiveRepo}
                    <TechnicalValue value={effectiveRepo} />
                  {/if}
                  {#if releaseDate}
                    <span class="font-technical tabular-nums">
                      {m.workers_discover_released_label({ date: releaseDate })}
                    </span>
                  {/if}
                  {#if activeFit.tier !== 'size_unknown' && activeFit.estimated_vram_bytes > 0}
                    <span class="inline-flex items-center gap-2 font-technical tabular-nums">
                      <span>
                        {m.workers_card_est_vram_short({ bytes: formatBytes(activeFit.estimated_vram_bytes) })}
                        {#if activeFit.available_memory_bytes != null}
                          / {formatBytes(activeFit.available_memory_bytes)}
                        {/if}
                      </span>
                      {#if vramBar}
                        <span class="inline-block h-1.5 w-14 overflow-hidden rounded-full bg-muted align-middle">
                          <span
                            class={['block h-full rounded-full', vramBarColor(vramBar.tone)]}
                            style={`width: ${vramBar.barPercent}%`}>
                          </span>
                        </span>
                      {/if}
                    </span>
                  {/if}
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

              <!-- Package picker + Card + Inline Download / Progress / Install Engine CTA -->
              <div class="flex flex-wrap items-center gap-2">
                {#if item.packages.length > 1 && selectedPkg}
                  <Select.Root
                    type="single"
                    value={selectedPkg.package_id}
                    onValueChange={(val: string) => setSelectedPackage(item.family, val)}>
                    <Select.Trigger
                      class="w-auto min-w-48 max-w-full gap-2 text-xs"
                      aria-label={m.workers_discover_package_aria()}>
                      <span class="truncate font-technical tabular-nums">
                        {selectedPkg.label || selectedPkg.package_id} ({formatPackageSize(selectedPkg)})
                      </span>
                    </Select.Trigger>
                    <Select.Content>
                      {#each item.packages as pkg (pkg.package_id)}
                        <Select.Item value={pkg.package_id}>
                          {pkg.label || pkg.package_id} · {formatPackageSize(pkg)}
                          {#if !isPackageDownloadable(item, pkg)}
                            · {m.workers_discover_unsupported_badge()}
                          {/if}
                        </Select.Item>
                      {/each}
                    </Select.Content>
                  </Select.Root>
                {:else if selectedPkg}
                  <span class="font-technical text-xs text-muted-foreground tabular-nums">
                    {selectedPkg.quant ? `${selectedPkg.quant.toUpperCase()} · ` : ''}{formatPackageSize(selectedPkg)}
                  </span>
                {/if}

                {#if effectiveRepo}
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    onclick={() =>
                      onOpenModelCard({
                        hub: 'huggingface',
                        repo_id: effectiveRepo,
                        revision: selectedPkg?.source_revision ?? undefined,
                        engine_family: item.family,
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
                {:else if activeJob}
                  {@const pct = downloadProgressPercent(activeJob.downloaded_bytes, activeJob.total_bytes)}
                  <Button type="button" variant="outline" size="sm" onclick={() => onGoToDownloads?.()}>
                    <Spinner data-icon="inline-start" />
                    <span class="font-technical tabular-nums">
                      {activeJob.status === 'queued' || pct == null
                        ? m.workers_discover_queued_badge()
                        : m.workers_discover_downloading_badge({ percent: pct })}
                    </span>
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
              <p class="text-xs text-muted-foreground">
                {selectedPkg.download_block_reason && selectedPkg.download_block_reason !== 'metadata_missing'
                  ? selectedPkg.download_block_reason
                  : downloadFileBlockMessage(selectedPkgFiles.reason)}
              </p>
            {/if}
          </article>
        {/each}
      </div>
    {/if}
  {:else}
    <!-- Mode 2: Search Model Hub (ModelScope / Hugging Face) -->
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
            placeholder="audio-cpp/audio.cpp-gguf" />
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
