<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import BookOpenIcon from '@lucide/svelte/icons/book-open'
import CheckIcon from '@lucide/svelte/icons/check'
import ChevronDownIcon from '@lucide/svelte/icons/chevron-down'
import DownloadIcon from '@lucide/svelte/icons/download'
import GlobeIcon from '@lucide/svelte/icons/globe'
import LockIcon from '@lucide/svelte/icons/lock'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import SearchIcon from '@lucide/svelte/icons/search'
import SlidersHorizontalIcon from '@lucide/svelte/icons/sliders-horizontal'
import TriangleAlertIcon from '@lucide/svelte/icons/triangle-alert'
import WrenchIcon from '@lucide/svelte/icons/wrench'

import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { formatBytes } from '#lib/format.js'
import { cn } from '#lib/utils.js'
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
  discoverLicenseDisplay,
  downloadFileBlockMessage,
  downloadProgressPercent,
  formatCompactPackageLabel,
  formatShortReleaseDate,
  hardwareFitPresentation,
  isActiveDownloadStatus,
  isItemDownloadable,
  isPackageDownloadable,
  licenseClassPresentation,
  matchesDiscoverFitFilter,
  pickDefaultDiscoverPackage,
  sortDiscoverItems,
  vramHeadroomBytes,
  vramUsageRatio,
  type DiscoverFitFilter,
  type DiscoverSortOrder,
  type LiveDownloadJob,
  type ModelCardTarget,
} from '#lib/worker-models-workspace.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Checkbox } from '#lib/components/ui/checkbox/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import * as Popover from '#lib/components/ui/popover/index.js'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'

type DiscoverSubMode = 'curated' | 'hub'

interface Props {
  mode?: DiscoverSubMode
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
  mode = 'curated',
  worker,
  installedModels,
  downloadJobs = [],
  onOpenModelCard,
  onDownloadPackage,
  onDownloadHubSelection,
  onOpenHubCredentials,
  onGoToDownloads,
}: Props = $props()

const VISIBLE_TASK_PILL_LIMIT = 6
const RAIL_TASK_INITIAL_LIMIT = 9

const queryClient = useQueryClient()
const isOnline = $derived(worker.connection_state === 'online' && worker.admin_state !== 'revoked')

// ── Mode 1: Fast Client-Filtered Catalog ──

let categoryFilter = $state<string>('all')
let engineFilter = $state<string>('all')
let taskFilter = $state<string>('all')
let languageFilter = $state<string>('all')
let streamingOnly = $state(false)
let cnMirrorOnly = $state(false)
let showUnavailable = $state(false)
let fitFilter = $state<DiscoverFitFilter>(DEFAULT_DISCOVER_FIT_FILTER)
let sortOrder = $state<DiscoverSortOrder>('recommended')
let queryText = $state('')
let selectedFamily = $state<string | null>(null)
let selectedPackageById = $state<Record<string, string>>({})
let manualRefreshing = $state(false)
let moreTasksOpen = $state(false)
let filtersPopoverOpen = $state(false)
let railTasksExpanded = $state(false)

// Fetch the full catalog ONCE per worker (5 min staleTime) and filter instantaneously in memory.
const discoverQuery = createQuery(() => ({
  queryKey: ['worker-models-discover', worker.id],
  queryFn: () => admin.workers.models.discover(worker.id),
  enabled: mode === 'curated',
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

const primaryTasks = $derived(availableTasks.slice(0, VISIBLE_TASK_PILL_LIMIT))
const overflowTasks = $derived(availableTasks.slice(VISIBLE_TASK_PILL_LIMIT))
const activeOverflowTask = $derived(overflowTasks.find((t) => t.value === taskFilter) ?? null)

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

const activeSecondaryFilterCount = $derived(
  (languageFilter !== 'all' ? 1 : 0) +
    (streamingOnly ? 1 : 0) +
    (cnMirrorOnly ? 1 : 0) +
    (showUnavailable && fitFilter !== 'all' ? 1 : 0),
)

const hasAnyActiveFilter = $derived(
  categoryFilter !== 'all' ||
    engineFilter !== 'all' ||
    taskFilter !== 'all' ||
    activeSecondaryFilterCount > 0 ||
    fitFilter !== DEFAULT_DISCOVER_FIT_FILTER ||
    queryText.trim().length > 0,
)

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
    if (cnMirrorOnly && !item.packages.some((pkg) => hasCnMirror(pkg))) return false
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

const activeDiscoverItem = $derived.by(() => {
  if (filteredDiscoverItems.length === 0) return null
  if (selectedFamily) {
    const found = filteredDiscoverItems.find((item) => item.family === selectedFamily)
    if (found) return found
  }
  return filteredDiscoverItems[0] ?? null
})

const railVisibleTasks = $derived(railTasksExpanded ? availableTasks : availableTasks.slice(0, RAIL_TASK_INITIAL_LIMIT))
const railHiddenTaskCount = $derived(Math.max(0, availableTasks.length - railVisibleTasks.length))

const sortOptions: { value: DiscoverSortOrder; label: string }[] = $derived([
  { value: 'recommended', label: m.workers_discover_sort_recommended() },
  { value: 'newest', label: m.workers_discover_sort_newest() },
  { value: 'smallest', label: m.workers_discover_sort_smallest() },
  { value: 'name', label: m.workers_discover_sort_name() },
])

const activeSortLabel = $derived(
  sortOptions.find((o) => o.value === sortOrder)?.label ?? m.workers_discover_sort_recommended(),
)

const engineVersionSummary = $derived.by(() => {
  if (engineSummaries.length === 0) return null
  if (engineSummaries.length === 1) {
    const e = engineSummaries[0]
    const ver = e.installed_version || discoverData?.engine_tag
    return ver ? `${e.display_name} ${ver}` : e.display_name
  }
  return null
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
      return 'bg-success'
    case 'warning':
      return 'bg-warning'
    case 'destructive':
      return 'bg-destructive'
    default:
      return 'bg-muted-foreground/40'
  }
}

function resetSecondaryFilters(): void {
  languageFilter = 'all'
  streamingOnly = false
  cnMirrorOnly = false
  showUnavailable = false
}

function resetAllFilters(): void {
  categoryFilter = 'all'
  engineFilter = 'all'
  taskFilter = 'all'
  fitFilter = DEFAULT_DISCOVER_FIT_FILTER
  queryText = ''
  resetSecondaryFilters()
}

function isItemInstalled(item: DiscoverModelItem, pkg: DiscoverModelPackage | null): boolean {
  return (
    (pkg != null && Boolean(installedKeys[`${item.engine_id}::${pkg.worker_model_id}`])) ||
    (item.source_repo != null && Boolean(installedKeys[`repo::${item.source_repo}`]))
  )
}

function handleIndexKeydown(event: KeyboardEvent): void {
  if (filteredDiscoverItems.length === 0) return
  if (event.key !== 'ArrowDown' && event.key !== 'ArrowUp' && event.key !== 'Home' && event.key !== 'End') return
  const currentIdx = activeDiscoverItem
    ? filteredDiscoverItems.findIndex((item) => item.family === activeDiscoverItem.family)
    : -1
  let nextIdx = currentIdx
  if (event.key === 'ArrowDown') {
    nextIdx = Math.min(filteredDiscoverItems.length - 1, currentIdx + 1)
  } else if (event.key === 'ArrowUp') {
    nextIdx = Math.max(0, currentIdx <= 0 ? 0 : currentIdx - 1)
  } else if (event.key === 'Home') {
    nextIdx = 0
  } else if (event.key === 'End') {
    nextIdx = filteredDiscoverItems.length - 1
  }
  const target = filteredDiscoverItems[nextIdx]
  if (!target || target.family === activeDiscoverItem?.family) return
  event.preventDefault()
  selectedFamily = target.family
  const listEl = event.currentTarget as HTMLElement | null
  const rowEl = listEl?.querySelector<HTMLElement>(`[data-discover-family="${CSS.escape(target.family)}"]`)
  rowEl?.scrollIntoView({ block: 'nearest' })
  rowEl?.focus({ preventScroll: true })
}

function openItemCard(item: DiscoverModelItem, pkg: DiscoverModelPackage | null): void {
  const effectiveRepo = pkg?.source_repo ?? item.source_repo
  if (!effectiveRepo) return
  onOpenModelCard({
    hub: 'huggingface',
    repo_id: effectiveRepo,
    revision: pkg?.source_revision ?? undefined,
    engine_family: item.family,
    display_name: item.display_name,
    discoverItem: item,
  })
}

const fitFilterOptions: { value: DiscoverFitFilter; label: string }[] = $derived([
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

<div class="flex flex-col gap-4" data-slot="worker-models-discover-tab">
  {#if !isOnline}
    <p class="text-xs text-muted-foreground">{m.workers_comp_disabled_offline()}</p>
  {/if}

  {#if mode === 'curated'}
    {#if discoverData?.source_degraded}
      <Alert.Root variant="warning" data-slot="discover-upstream-degraded">
        <TriangleAlertIcon class="size-4" />
        <Alert.Title>{m.workers_discover_upstream_degraded_title()}</Alert.Title>
        <Alert.Description>
          {m.workers_discover_upstream_degraded_desc()}
          {#if discoverData.degraded_reason}
            <span class="mt-1 block font-technical text-xs text-muted-foreground">{discoverData.degraded_reason}</span>
          {/if}
        </Alert.Description>
      </Alert.Root>
    {/if}

    <!-- Compact top facet strip for viewports narrower than xl (< 1280px) -->
    <div class="flex flex-wrap items-center gap-1.5 xl:hidden">
      <SegmentedControl
        options={fitFilterOptions}
        value={fitFilter}
        ariaLabel={m.workers_discover_fit_filter_aria()}
        onValueChange={(val: DiscoverFitFilter) => {
          fitFilter = val
        }} />

      {#if availableCategories.length > 1}
        <span class="mx-0.5 h-4 w-px bg-border" aria-hidden="true"></span>
        <button
          type="button"
          class={cn(
            'inline-flex h-7 items-center rounded-md border px-2 text-xs font-medium transition-colors',
            categoryFilter === 'all'
              ? 'border-primary/40 bg-primary/12 text-primary'
              : 'border-border text-muted-foreground hover:text-foreground',
          )}
          onclick={() => {
            categoryFilter = 'all'
            taskFilter = 'all'
          }}>
          {m.workers_discover_category_all()}
        </button>
        {#each availableCategories as cat (cat.value)}
          <button
            type="button"
            class={cn(
              'inline-flex h-7 items-center gap-1 rounded-md border px-2 text-xs font-medium transition-colors',
              categoryFilter === cat.value
                ? 'border-primary/40 bg-primary/12 text-primary'
                : 'border-border text-muted-foreground hover:text-foreground',
            )}
            onclick={() => {
              categoryFilter = cat.value
              taskFilter = 'all'
            }}>
            <span>{categoryLabel(cat.value)}</span>
            <span class="font-technical text-[10px] opacity-75 tabular-nums">{cat.count}</span>
          </button>
        {/each}
      {/if}

      {#if availableTasks.length > 0}
        <span class="mx-0.5 h-4 w-px bg-border" aria-hidden="true"></span>
        <button
          type="button"
          class={cn(
            'inline-flex h-7 items-center rounded-md px-2 text-xs font-medium transition-colors',
            taskFilter === 'all'
              ? 'bg-muted text-foreground'
              : 'text-muted-foreground hover:bg-muted/60 hover:text-foreground',
          )}
          onclick={() => (taskFilter = 'all')}>
          {m.workers_discover_all_tasks()}
        </button>
        {#each primaryTasks as t (t.value)}
          <button
            type="button"
            class={cn(
              'inline-flex h-7 items-center gap-1 rounded-md px-2 text-xs transition-colors',
              taskFilter === t.value
                ? 'bg-primary/15 font-medium text-primary'
                : 'text-muted-foreground hover:bg-muted/60 hover:text-foreground',
            )}
            onclick={() => (taskFilter = taskFilter === t.value ? 'all' : t.value)}>
            <span class="font-technical uppercase">{t.value}</span>
            <span class="font-technical text-[10px] opacity-70 tabular-nums">{t.count}</span>
          </button>
        {/each}

        {#if overflowTasks.length > 0}
          <Popover.Root bind:open={moreTasksOpen}>
            <Popover.Trigger>
              {#snippet child({ props })}
                <Button
                  {...props}
                  type="button"
                  variant={activeOverflowTask ? 'secondary' : 'ghost'}
                  size="sm"
                  class={cn(
                    'h-7 gap-1 px-2 text-xs',
                    activeOverflowTask ? 'font-medium text-primary' : 'text-muted-foreground',
                  )}>
                  {#if activeOverflowTask}
                    <span class="font-technical uppercase">{activeOverflowTask.value}</span>
                    <span class="font-technical text-[10px] opacity-70 tabular-nums">
                      {activeOverflowTask.count}
                    </span>
                  {:else}
                    <span>{m.workers_discover_more_tasks()}</span>
                    <span class="font-technical text-[10px] opacity-70 tabular-nums">+{overflowTasks.length}</span>
                  {/if}
                  <ChevronDownIcon class="size-3.5" />
                </Button>
              {/snippet}
            </Popover.Trigger>
            <Popover.Content align="start" class="w-64 p-2">
              <div class="flex flex-wrap gap-1">
                {#each overflowTasks as t (t.value)}
                  <button
                    type="button"
                    class={cn(
                      'inline-flex h-7 items-center gap-1 rounded-md px-2 text-xs transition-colors',
                      taskFilter === t.value
                        ? 'bg-primary/15 font-medium text-primary'
                        : 'text-muted-foreground hover:bg-muted hover:text-foreground',
                    )}
                    onclick={() => {
                      taskFilter = taskFilter === t.value ? 'all' : t.value
                      moreTasksOpen = false
                    }}>
                    <span class="font-technical uppercase">{t.value}</span>
                    <span class="font-technical text-[10px] opacity-70 tabular-nums">{t.count}</span>
                  </button>
                {/each}
              </div>
            </Popover.Content>
          </Popover.Root>
        {/if}
      {/if}

      <Popover.Root bind:open={filtersPopoverOpen}>
        <Popover.Trigger>
          {#snippet child({ props })}
            <Button
              {...props}
              type="button"
              variant={activeSecondaryFilterCount > 0 ? 'secondary' : 'outline'}
              size="sm"
              class="h-7 gap-1.5 px-2 text-xs">
              <SlidersHorizontalIcon class="size-3.5" />
              <span>{m.workers_discover_filters_action()}</span>
              {#if activeSecondaryFilterCount > 0}
                <span
                  class="inline-flex h-4 min-w-4 items-center justify-center rounded-sm bg-primary px-1 font-technical text-[10px] text-primary-foreground tabular-nums">
                  {activeSecondaryFilterCount}
                </span>
              {/if}
            </Button>
          {/snippet}
        </Popover.Trigger>
        <Popover.Content align="start" class="w-72 space-y-3 p-3.5">
          {#if engineSummaries.length > 1}
            <div class="space-y-1.5">
              <span class="block text-xs font-medium text-muted-foreground">{m.workers_discover_engine_all()}</span>
              <div class="flex flex-wrap gap-1">
                <button
                  type="button"
                  class={cn(
                    'inline-flex h-7 items-center rounded-md px-2 text-xs transition-colors',
                    engineFilter === 'all'
                      ? 'bg-primary/15 font-medium text-primary'
                      : 'text-muted-foreground hover:bg-muted',
                  )}
                  onclick={() => (engineFilter = 'all')}>
                  {m.workers_discover_engine_all()}
                </button>
                {#each engineSummaries as eng (eng.engine_id)}
                  <button
                    type="button"
                    class={cn(
                      'inline-flex h-7 items-center gap-1 rounded-md px-2 font-technical text-xs transition-colors',
                      engineFilter === eng.engine_id
                        ? 'bg-primary/15 font-medium text-primary'
                        : 'text-muted-foreground hover:bg-muted',
                    )}
                    onclick={() => (engineFilter = engineFilter === eng.engine_id ? 'all' : eng.engine_id)}>
                    <span>{eng.engine_id}</span>
                    <span class="text-[10px] opacity-70 tabular-nums">{eng.model_count}</span>
                  </button>
                {/each}
              </div>
            </div>
          {/if}

          {#if availableLanguages.length > 0}
            <div class="space-y-1.5">
              <span class="block text-xs font-medium text-muted-foreground">
                {m.workers_discover_filter_language()}
              </span>
              <Select.Root
                type="single"
                value={languageFilter}
                onValueChange={(val: string) => {
                  languageFilter = val
                }}>
                <Select.Trigger class="h-8 w-full text-xs" aria-label={m.workers_discover_filter_language()}>
                  {languageFilter === 'all' ? m.workers_discover_all_languages() : languageFilter}
                </Select.Trigger>
                <Select.Content>
                  <Select.Item value="all">{m.workers_discover_all_languages()}</Select.Item>
                  {#each availableLanguages as lang (lang)}
                    <Select.Item value={lang}>{lang}</Select.Item>
                  {/each}
                </Select.Content>
              </Select.Root>
            </div>
          {/if}

          <label class="flex cursor-pointer items-center justify-between gap-2 text-xs text-foreground">
            <span>{m.workers_discover_streaming_only()}</span>
            <Switch bind:checked={streamingOnly} />
          </label>

          <label class="flex cursor-pointer items-center justify-between gap-2 text-xs text-foreground">
            <span>{m.workers_discover_mirror_cn_only()}</span>
            <Switch bind:checked={cnMirrorOnly} />
          </label>

          {#if unavailableCount > 0 && fitFilter !== 'all'}
            <label
              class="flex cursor-pointer items-center gap-2 border-t pt-2.5 text-xs leading-snug text-muted-foreground">
              <Checkbox bind:checked={showUnavailable} />
              <span>{m.workers_discover_show_unavailable({ count: unavailableCount })}</span>
            </label>
          {/if}

          {#if activeSecondaryFilterCount > 0}
            <div class="border-t pt-2">
              <Button
                type="button"
                variant="ghost"
                size="sm"
                class="h-7 w-full text-xs"
                onclick={resetSecondaryFilters}>
                {m.workers_discover_filters_reset()}
              </Button>
            </div>
          {/if}
        </Popover.Content>
      </Popover.Root>
    </div>

    <!-- Zero-duplication 3-pane AC workbench: Left Facet Rail | Center Scan Index | Right Spec Inspector -->
    <div
      class="grid grid-cols-1 items-start border-t border-border lg:grid-cols-[minmax(0,1fr)_22.5rem] xl:grid-cols-[11.5rem_minmax(0,1fr)_25rem]"
      data-slot="discover-workbench">
      <!-- Pane 1: Persistent Left Facet Rail (xl+) -->
      <aside
        class="sticky top-4 hidden flex-col gap-4 border-r border-border py-3.5 pr-3.5 xl:flex"
        aria-label={m.workers_discover_filters_action()}>
        <!-- Hardware fit -->
        <div class="flex flex-col gap-0.5" role="radiogroup" aria-label={m.workers_discover_fit_filter_aria()}>
          <div class="mb-1 text-[11px] font-medium tracking-wider text-muted-foreground uppercase">
            {m.workers_discover_rail_fit()}
          </div>
          {#each fitFilterOptions as opt (opt.value)}
            <button
              type="button"
              role="radio"
              aria-checked={fitFilter === opt.value}
              class={cn(
                'flex h-7 w-full items-center justify-between rounded-md px-2 text-left text-xs transition-colors',
                fitFilter === opt.value
                  ? 'bg-primary/12 font-medium text-primary'
                  : 'text-muted-foreground hover:bg-muted/60 hover:text-foreground',
              )}
              onclick={() => (fitFilter = opt.value)}>
              <span class="truncate">{opt.label}</span>
            </button>
          {/each}
        </div>

        <!-- Categories (only when >1 category) -->
        {#if availableCategories.length > 1}
          <div class="flex flex-col gap-0.5 border-t border-border pt-3.5">
            <div class="mb-1 text-[11px] font-medium tracking-wider text-muted-foreground uppercase">
              {m.workers_discover_category_all()}
            </div>
            <button
              type="button"
              class={cn(
                'flex h-7 w-full items-center justify-between rounded-md px-2 text-left text-xs transition-colors',
                categoryFilter === 'all'
                  ? 'bg-primary/12 font-medium text-primary'
                  : 'text-muted-foreground hover:bg-muted/60 hover:text-foreground',
              )}
              onclick={() => {
                categoryFilter = 'all'
                taskFilter = 'all'
              }}>
              <span>{m.workers_discover_category_all()}</span>
              <span class="font-technical text-[11px] opacity-70 tabular-nums">{allDiscoverItems.length}</span>
            </button>
            {#each availableCategories as cat (cat.value)}
              <button
                type="button"
                class={cn(
                  'flex h-7 w-full items-center justify-between rounded-md px-2 text-left text-xs transition-colors',
                  categoryFilter === cat.value
                    ? 'bg-primary/12 font-medium text-primary'
                    : 'text-muted-foreground hover:bg-muted/60 hover:text-foreground',
                )}
                onclick={() => {
                  categoryFilter = cat.value
                  taskFilter = 'all'
                }}>
                <span class="truncate">{categoryLabel(cat.value)}</span>
                <span class="font-technical text-[11px] opacity-70 tabular-nums">{cat.count}</span>
              </button>
            {/each}
          </div>
        {/if}

        <!-- Tasks -->
        {#if availableTasks.length > 0}
          <div class="flex flex-col gap-0.5 border-t border-border pt-3.5">
            <div class="mb-1 text-[11px] font-medium tracking-wider text-muted-foreground uppercase">
              {m.workers_discover_filter_task()}
            </div>
            <button
              type="button"
              class={cn(
                'flex h-7 w-full items-center justify-between rounded-md px-2 text-left text-xs transition-colors',
                taskFilter === 'all'
                  ? 'bg-primary/12 font-medium text-primary'
                  : 'text-muted-foreground hover:bg-muted/60 hover:text-foreground',
              )}
              onclick={() => (taskFilter = 'all')}>
              <span>{m.workers_discover_all_tasks()}</span>
              <span class="font-technical text-[11px] opacity-70 tabular-nums">{allDiscoverItems.length}</span>
            </button>
            {#each railVisibleTasks as t (t.value)}
              <button
                type="button"
                class={cn(
                  'flex h-7 w-full items-center justify-between rounded-md px-2 text-left text-xs transition-colors',
                  taskFilter === t.value
                    ? 'bg-primary/12 font-medium text-primary'
                    : 'text-muted-foreground hover:bg-muted/60 hover:text-foreground',
                )}
                onclick={() => (taskFilter = taskFilter === t.value ? 'all' : t.value)}>
                <span class="truncate font-technical uppercase">{t.value}</span>
                <span class="font-technical text-[11px] opacity-70 tabular-nums">{t.count}</span>
              </button>
            {/each}
            {#if railHiddenTaskCount > 0}
              <button
                type="button"
                class="mt-0.5 flex h-7 w-full items-center justify-between rounded-md px-2 text-left text-xs text-muted-foreground transition-colors hover:bg-muted/60 hover:text-foreground"
                onclick={() => (railTasksExpanded = true)}>
                <span>{m.workers_discover_more_tasks()}</span>
                <span class="font-technical text-[11px] opacity-70 tabular-nums">+{railHiddenTaskCount}</span>
              </button>
            {/if}
          </div>
        {/if}

        <!-- Engines (only when >1 engine) -->
        {#if engineSummaries.length > 1}
          <div class="flex flex-col gap-0.5 border-t border-border pt-3.5">
            <div class="mb-1 text-[11px] font-medium tracking-wider text-muted-foreground uppercase">
              {m.workers_discover_engine_all()}
            </div>
            <button
              type="button"
              class={cn(
                'flex h-7 w-full items-center justify-between rounded-md px-2 text-left text-xs transition-colors',
                engineFilter === 'all'
                  ? 'bg-primary/12 font-medium text-primary'
                  : 'text-muted-foreground hover:bg-muted/60 hover:text-foreground',
              )}
              onclick={() => (engineFilter = 'all')}>
              <span>{m.workers_discover_engine_all()}</span>
            </button>
            {#each engineSummaries as eng (eng.engine_id)}
              <button
                type="button"
                class={cn(
                  'flex h-7 w-full items-center justify-between rounded-md px-2 text-left text-xs transition-colors',
                  engineFilter === eng.engine_id
                    ? 'bg-primary/12 font-medium text-primary'
                    : 'text-muted-foreground hover:bg-muted/60 hover:text-foreground',
                )}
                onclick={() => (engineFilter = engineFilter === eng.engine_id ? 'all' : eng.engine_id)}>
                <span class="truncate font-technical">{eng.engine_id}</span>
                <span class="font-technical text-[11px] opacity-70 tabular-nums">{eng.model_count}</span>
              </button>
            {/each}
          </div>
        {/if}

        <!-- Language select -->
        {#if availableLanguages.length > 0}
          <div class="flex flex-col gap-1.5 border-t border-border pt-3.5">
            <span class="text-[11px] font-medium tracking-wider text-muted-foreground uppercase">
              {m.workers_discover_filter_language()}
            </span>
            <Select.Root
              type="single"
              value={languageFilter}
              onValueChange={(val: string) => {
                languageFilter = val
              }}>
              <Select.Trigger class="h-8 w-full text-xs" aria-label={m.workers_discover_filter_language()}>
                <span class="truncate">
                  {languageFilter === 'all' ? m.workers_discover_all_languages() : languageFilter}
                </span>
              </Select.Trigger>
              <Select.Content>
                <Select.Item value="all">{m.workers_discover_all_languages()}</Select.Item>
                {#each availableLanguages as lang (lang)}
                  <Select.Item value={lang}>{lang}</Select.Item>
                {/each}
              </Select.Content>
            </Select.Root>
          </div>
        {/if}

        <!-- Capability toggles -->
        <div class="flex flex-col gap-2.5 border-t border-border pt-3.5">
          <div class="text-[11px] font-medium tracking-wider text-muted-foreground uppercase">
            {m.workers_discover_rail_capabilities()}
          </div>
          <label class="flex cursor-pointer items-center gap-2 text-xs text-muted-foreground hover:text-foreground">
            <Checkbox bind:checked={streamingOnly} />
            <span>{m.workers_discover_streaming_only()}</span>
          </label>
          <label class="flex cursor-pointer items-center gap-2 text-xs text-muted-foreground hover:text-foreground">
            <Checkbox bind:checked={cnMirrorOnly} />
            <span>{m.workers_discover_mirror_cn_only()}</span>
          </label>
          {#if unavailableCount > 0 && fitFilter !== 'all'}
            <label
              class="flex cursor-pointer items-start gap-2 text-xs leading-snug text-muted-foreground hover:text-foreground">
              <Checkbox bind:checked={showUnavailable} class="mt-0.5" />
              <span>{m.workers_discover_show_unavailable({ count: unavailableCount })}</span>
            </label>
          {/if}
        </div>

        {#if hasAnyActiveFilter}
          <div class="border-t border-border pt-2.5">
            <Button type="button" variant="ghost" size="sm" class="h-7 w-full text-xs" onclick={resetAllFilters}>
              {m.workers_discover_filters_reset()}
            </Button>
          </div>
        {/if}
      </aside>

      <!-- Pane 2: Center Ultra-Clean Scan Index -->
      <div class="min-w-0 flex-1 py-3.5 lg:pr-4 xl:px-4">
        <!-- Single-row Search + Sort + Refresh (never wraps awkwardly at 1100px–1440px) -->
        <div class="mb-3 flex items-center gap-2">
          <div class="relative min-w-0 flex-1">
            <SearchIcon
              class="pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-muted-foreground" />
            <Input
              type="search"
              bind:value={queryText}
              placeholder={m.workers_discover_search_placeholder()}
              class="h-8 pl-8 text-xs"
              aria-label={m.workers_discover_search_placeholder()} />
          </div>

          <Select.Root
            type="single"
            value={sortOrder}
            onValueChange={(val: string) => {
              sortOrder = val as DiscoverSortOrder
            }}>
            <Select.Trigger class="h-8 w-32 shrink-0 text-xs" aria-label={m.workers_discover_sort_aria()}>
              <span class="truncate">{activeSortLabel}</span>
            </Select.Trigger>
            <Select.Content>
              {#each sortOptions as opt (opt.value)}
                <Select.Item value={opt.value}>{opt.label}</Select.Item>
              {/each}
            </Select.Content>
          </Select.Root>

          <Button
            type="button"
            variant="ghost"
            size="icon-sm"
            class="size-8 shrink-0"
            aria-label={m.common_refresh()}
            title={m.common_refresh()}
            disabled={discoverQuery.isFetching || manualRefreshing}
            onclick={() => void handleForceRefresh()}>
            <RefreshCwIcon class={cn('size-3.5', (discoverQuery.isFetching || manualRefreshing) && 'animate-spin')} />
          </Button>
        </div>

        <!-- Index Body -->
        {#if discoverQuery.isPending}
          <div class="space-y-2 border-t border-border pt-3">
            <Skeleton class="h-12 w-full" />
            <Skeleton class="h-12 w-full" />
            <Skeleton class="h-12 w-full" />
            <Skeleton class="h-12 w-full" />
            <Skeleton class="h-12 w-full" />
          </div>
        {:else if discoverQuery.isError}
          <RequestFailure
            title={m.workers_discover_load_failed()}
            message={localizeBackendErrorMessage(discoverQuery.error)}
            retry={() => void handleForceRefresh()}
            retrying={discoverQuery.isFetching || manualRefreshing} />
        {:else if filteredDiscoverItems.length === 0}
          <div class="flex flex-col items-center gap-3 rounded-lg border border-dashed border-border py-12 text-center">
            <p class="text-sm text-muted-foreground">{m.workers_discover_empty()}</p>
            <div class="flex flex-wrap items-center justify-center gap-2">
              {#if fitFilter !== 'all'}
                <Button type="button" variant="outline" size="sm" onclick={() => (fitFilter = 'all')}>
                  {m.workers_discover_show_all_fits()}
                </Button>
              {/if}
              {#if hasAnyActiveFilter}
                <Button type="button" variant="ghost" size="sm" onclick={resetAllFilters}>
                  {m.workers_discover_filters_reset()}
                </Button>
              {/if}
            </div>
          </div>
        {:else}
          <!-- Column Header with quiet result count & engine tag -->
          <div
            class="grid grid-cols-[minmax(0,1fr)_4.5rem] items-center gap-3 border-y border-border px-2.5 py-1.5 text-[11px] font-medium text-muted-foreground">
            <div class="flex min-w-0 items-center gap-2">
              <span class="tracking-wider uppercase">{m.workers_discover_col_model()}</span>
              {#if discoverData}
                <span class="truncate font-technical text-[11px] font-normal text-muted-foreground/80 tabular-nums">
                  {m.workers_discover_count_shown({
                    shown: filteredDiscoverItems.length,
                    total: allDiscoverItems.length,
                  })}
                  {#if engineVersionSummary}
                    <span class="mx-1 opacity-45">·</span>{engineVersionSummary}
                  {/if}
                </span>
              {/if}
            </div>
            <span class="text-right tracking-wider uppercase">{m.workers_discover_col_vram()}</span>
          </div>

          <!-- Scan Index Rows (Zero Duplication: Identity + Exception Signals + VRAM %) -->
          <div
            class="divide-y divide-border border-b border-border"
            role="listbox"
            tabindex="0"
            aria-label={m.workers_discover_mode_curated()}
            data-slot="discover-model-list"
            onkeydown={handleIndexKeydown}>
            {#each filteredDiscoverItems as item (item.family)}
              {@const selectedPkg = resolveSelectedPackage(item)}
              {@const activeFit = selectedPkg?.hardware_fit ?? item.hardware_fit}
              {@const fitMeta = hardwareFitPresentation(activeFit.tier)}
              {@const vramBar = vramUsageRatio(activeFit)}
              {@const activeJob = selectedPkg
                ? activeJobByModelKey[`${item.engine_id}::${selectedPkg.worker_model_id}`]
                : undefined}
              {@const isInstalled = isItemInstalled(item, selectedPkg)}
              {@const isSelected = activeDiscoverItem?.family === item.family}
              {@const secondaryTasks = item.tasks.filter((t) => t !== taskFilter).slice(0, 2)}

              <button
                type="button"
                role="option"
                aria-selected={isSelected}
                data-discover-family={item.family}
                class={cn(
                  'relative grid w-full grid-cols-[minmax(0,1fr)_4.5rem] items-center gap-3 px-2.5 py-2.5 text-left transition-colors focus-visible:z-10 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring/60',
                  isSelected
                    ? 'bg-primary/10 before:absolute before:inset-y-0 before:left-0 before:w-0.5 before:bg-primary'
                    : 'hover:bg-muted/40',
                )}
                onclick={() => (selectedFamily = item.family)}>
                <div class="min-w-0">
                  <div class="flex items-center gap-1.5">
                    <span class="truncate text-[13px] font-semibold text-foreground">{item.display_name}</span>
                    {#if item.featured}
                      <span
                        class="inline-flex h-4 shrink-0 items-center rounded-sm bg-primary/12 px-1.5 text-[10px] font-medium text-primary">
                        {m.workers_discover_new_badge()}
                      </span>
                    {/if}
                    {#if activeJob}
                      {@const pct = downloadProgressPercent(activeJob.downloaded_bytes, activeJob.total_bytes)}
                      <span
                        class="inline-flex h-4 shrink-0 items-center gap-1 rounded-sm bg-primary/12 px-1.5 font-technical text-[10px] font-medium text-primary tabular-nums">
                        {activeJob.status === 'queued' || pct == null ? m.workers_discover_queued_badge() : `${pct}%`}
                      </span>
                    {:else if isInstalled}
                      <span
                        class="inline-flex h-4 shrink-0 items-center gap-0.5 rounded-sm bg-success/12 px-1.5 text-[10px] font-medium text-success">
                        <CheckIcon class="size-2.5" />{m.workers_discover_installed_badge()}
                      </span>
                    {/if}
                    {#if item.license_class === 'non_commercial'}
                      <span
                        class="inline-flex h-4 shrink-0 items-center rounded-sm bg-warning/15 px-1.5 text-[10px] font-medium text-warning">
                        {m.workers_discover_non_commercial_short()}
                      </span>
                    {:else if item.gated}
                      <span
                        class="inline-flex h-4 shrink-0 items-center gap-0.5 rounded-sm bg-warning/15 px-1.5 text-[10px] font-medium text-warning">
                        <LockIcon class="size-2.5" />{m.workers_license_gated_badge()}
                      </span>
                    {/if}
                  </div>

                  <div class="mt-0.5 flex flex-wrap items-center gap-x-1.5 gap-y-0.5 text-[11px] text-muted-foreground">
                    {#if secondaryTasks.length > 0}
                      <span class="font-technical uppercase">{secondaryTasks.join(' · ')}</span>
                    {/if}
                    {#if item.languages.length > 0}
                      {#if secondaryTasks.length > 0}
                        <span class="opacity-45" aria-hidden="true">·</span>
                      {/if}
                      {#if item.languages.length > 3}
                        <span class="tabular-nums">
                          {m.workers_discover_languages_count({ count: item.languages.length })}
                        </span>
                      {:else}
                        <span class="font-technical">{item.languages.join(' / ')}</span>
                      {/if}
                    {/if}
                    {#if engineSummaries.length > 1}
                      <span class="opacity-45" aria-hidden="true">·</span>
                      <span class="font-technical">{item.engine_id}</span>
                    {/if}
                  </div>
                </div>

                <div class="flex items-center justify-end gap-1.5">
                  <span class="route-status route-status--compact" data-tone={fitMeta.tone} title={fitMeta.label}>
                    <span class="route-status__mark" aria-hidden="true"></span>
                    <span class="sr-only">{fitMeta.label}</span>
                  </span>
                  <span
                    class={cn(
                      'font-technical text-xs tabular-nums',
                      vramBar?.tone === 'destructive'
                        ? 'font-medium text-destructive'
                        : vramBar?.tone === 'warning'
                          ? 'font-medium text-warning'
                          : 'text-foreground',
                    )}>
                    {vramBar ? `${vramBar.actualPercent}%` : '—'}
                  </span>
                </div>
              </button>
            {/each}
          </div>
        {/if}
      </div>

      <!-- Pane 3: Right Unified Spec, Quantization & Download Inspector -->
      <aside
        class="border-t border-border py-4 lg:sticky lg:top-4 lg:border-t-0 lg:border-l lg:pl-5"
        data-slot="discover-inspector"
        aria-live="polite">
        {#if activeDiscoverItem}
          {@const item = activeDiscoverItem}
          {@const selectedPkg = resolveSelectedPackage(item)}
          {@const selectedPkgFiles = selectedPkg ? buildFilesFromDiscoverPackage(item, selectedPkg) : null}
          {@const activeFit = selectedPkg?.hardware_fit ?? item.hardware_fit}
          {@const fitMeta = hardwareFitPresentation(activeFit.tier)}
          {@const vramBar = vramUsageRatio(activeFit)}
          {@const headroom = vramHeadroomBytes(activeFit)}
          {@const lic = discoverLicenseDisplay(item.license_id, item.license_class)}
          {@const releaseDate = formatShortReleaseDate(item.released_at)}
          {@const activeJob = selectedPkg
            ? activeJobByModelKey[`${item.engine_id}::${selectedPkg.worker_model_id}`]
            : undefined}
          {@const isInstalled = isItemInstalled(item, selectedPkg)}
          {@const effectiveRepo = selectedPkg?.source_repo ?? item.source_repo}
          {@const cnMirror = hasCnMirror(selectedPkg)}
          {@const compactVariantLabel = selectedPkg ? formatCompactPackageLabel(item.display_name, selectedPkg) : ''}

          <div class="flex flex-col gap-4">
            <!-- Header: Title, Source Repo, Full Description (single occurrence on screen) -->
            <div class="space-y-1.5">
              <h3 class="text-base leading-snug font-semibold text-balance text-foreground">
                {item.display_name}
              </h3>
              {#if effectiveRepo || releaseDate}
                <div class="flex flex-wrap items-center gap-x-1.5 font-technical text-[11px] text-muted-foreground">
                  {#if effectiveRepo}
                    <span class="break-all">{effectiveRepo}</span>
                  {/if}
                  {#if effectiveRepo && releaseDate}
                    <span class="opacity-45" aria-hidden="true">·</span>
                  {/if}
                  {#if releaseDate}
                    <span class="tabular-nums">{releaseDate}</span>
                  {/if}
                </div>
              {/if}
              {#if item.description}
                <p class="pt-0.5 text-xs leading-relaxed text-pretty text-muted-foreground">
                  {item.description}
                </p>
              {/if}
            </div>

            <!-- Unified Hardware Headroom + Quantization Instrument Card -->
            <div class="overflow-hidden rounded-lg border border-border bg-card/60">
              <!-- Headroom Gauge -->
              <div class="border-b border-border bg-muted/25 px-3.5 py-3">
                <div class="flex items-center justify-between gap-2 text-xs">
                  <StatusIndicator compact tone={fitMeta.tone} label={fitMeta.label} />
                  {#if headroom}
                    <span
                      class={cn(
                        'font-technical text-[11px] tabular-nums',
                        headroom.exceeded ? 'font-medium text-destructive' : 'text-muted-foreground',
                      )}>
                      {headroom.exceeded
                        ? m.workers_discover_headroom_exceeded({
                            bytes: formatBytes(Math.abs(headroom.remainingBytes)),
                          })
                        : m.workers_discover_headroom_remaining({ bytes: formatBytes(headroom.remainingBytes) })}
                    </span>
                  {:else if activeFit.available_memory_bytes && activeFit.available_memory_bytes > 0}
                    <span class="font-technical text-[11px] text-muted-foreground tabular-nums">
                      {m.workers_discover_headroom_ceiling({ bytes: formatBytes(activeFit.available_memory_bytes) })}
                    </span>
                  {/if}
                </div>

                {#if vramBar}
                  <div class="relative mt-2.5 h-2 w-full overflow-hidden rounded-full bg-muted">
                    <div
                      class={cn('h-full rounded-full transition-[width] duration-200', vramBarColor(vramBar.tone))}
                      style={`width: ${vramBar.barPercent}%`}>
                    </div>
                    <span class="pointer-events-none absolute inset-y-0 left-1/4 w-px bg-border/80" aria-hidden="true"
                    ></span>
                    <span class="pointer-events-none absolute inset-y-0 left-1/2 w-px bg-border/80" aria-hidden="true"
                    ></span>
                    <span
                      class="pointer-events-none absolute inset-y-0 left-[80%] w-px bg-warning/75"
                      aria-hidden="true"></span>
                  </div>
                {/if}
              </div>

              <!-- Quantization Package Table (single source of truth for Disk & VRAM bytes) -->
              {#if item.packages.length > 0}
                <div
                  class="grid grid-cols-[minmax(0,1fr)_4.5rem_4.5rem] items-center gap-2 border-b border-border/70 px-3.5 py-1.5 text-[10px] font-medium tracking-wider text-muted-foreground uppercase">
                  <span>{m.workers_discover_col_quant()}</span>
                  <span class="text-right">{m.workers_discover_col_disk()}</span>
                  <span class="text-right">{m.workers_discover_col_vram()}</span>
                </div>

                <div class="divide-y divide-border/60" role="radiogroup" aria-label={m.workers_discover_package_aria()}>
                  {#each item.packages as pkg (pkg.package_id)}
                    {@const isPkgSelected = selectedPkg?.package_id === pkg.package_id}
                    {@const pkgBar = vramUsageRatio(pkg.hardware_fit)}
                    {@const pkgDownloadable = isPackageDownloadable(item, pkg)}
                    {@const shortLabel = formatCompactPackageLabel(item.display_name, pkg)}

                    <button
                      type="button"
                      role="radio"
                      aria-checked={isPkgSelected}
                      title={pkg.label || pkg.package_id}
                      class={cn(
                        'grid w-full grid-cols-[minmax(0,1fr)_4.5rem_4.5rem] items-center gap-2 px-3.5 py-2 text-left text-xs transition-colors',
                        isPkgSelected ? 'bg-primary/10' : 'hover:bg-muted/40',
                      )}
                      onclick={() => setSelectedPackage(item.family, pkg.package_id)}>
                      <span class="flex min-w-0 items-center gap-2">
                        <span
                          class={cn(
                            'size-3 shrink-0 rounded-full border transition-colors',
                            isPkgSelected ? 'border-4 border-primary bg-background' : 'border-muted-foreground/50',
                          )}
                          aria-hidden="true"></span>
                        <span class="min-w-0">
                          <span
                            class={cn(
                              'block truncate font-technical text-xs',
                              isPkgSelected ? 'font-medium text-foreground' : 'text-foreground/85',
                            )}>
                            {shortLabel}
                          </span>
                          {#if !pkgDownloadable}
                            <span class="block text-[10px] text-muted-foreground">
                              {m.workers_discover_unsupported_badge()}
                            </span>
                          {/if}
                        </span>
                      </span>

                      <span class="text-right font-technical text-[11px] text-muted-foreground tabular-nums">
                        {formatPackageSize(pkg)}
                      </span>

                      <span
                        class={cn(
                          'text-right font-technical text-[11px] tabular-nums',
                          pkgBar?.tone === 'destructive'
                            ? 'font-medium text-destructive'
                            : pkgBar?.tone === 'warning'
                              ? 'font-medium text-warning'
                              : 'text-foreground',
                        )}>
                        {pkg.hardware_fit.tier !== 'size_unknown' && pkg.hardware_fit.estimated_vram_bytes > 0
                          ? formatBytes(pkg.hardware_fit.estimated_vram_bytes)
                          : '—'}
                      </span>
                    </button>
                  {/each}
                </div>
              {/if}

              {#if !fitMeta.requiresEngineInstall && selectedPkg && selectedPkgFiles && !selectedPkgFiles.ok}
                <div
                  class="border-t border-border bg-muted/30 px-3.5 py-2 text-[11px] leading-snug text-muted-foreground">
                  {selectedPkg.download_block_reason && selectedPkg.download_block_reason !== 'metadata_missing'
                    ? selectedPkg.download_block_reason
                    : downloadFileBlockMessage(selectedPkgFiles.reason)}
                </div>
              {/if}
            </div>

            <!-- Structured Properties (License / Features / Languages) -->
            <dl class="divide-y divide-border/70 border-y border-border text-xs">
              <div class="grid grid-cols-[4.5rem_minmax(0,1fr)] items-baseline gap-2.5 py-2">
                <dt class="text-muted-foreground">{m.workers_discover_prop_license()}</dt>
                <dd class="flex flex-wrap items-center gap-1.5">
                  <span class={lic.isRestrictedWarning ? 'font-medium text-warning' : 'text-foreground'}>
                    {lic.label}
                  </span>
                  {#if item.gated}
                    <span
                      class="inline-flex h-4.5 items-center gap-0.5 rounded-sm bg-warning/15 px-1.5 text-[10px] font-medium text-warning">
                      <LockIcon class="size-2.5" />{m.workers_license_gated_badge()}
                    </span>
                  {/if}
                </dd>
              </div>

              <div class="grid grid-cols-[4.5rem_minmax(0,1fr)] items-center gap-2.5 py-2">
                <dt class="text-muted-foreground">{m.workers_discover_prop_features()}</dt>
                <dd class="flex flex-wrap items-center gap-1.5">
                  <span class="inline-flex h-5 items-center rounded-sm bg-muted px-1.5 text-[11px] text-foreground/85">
                    {item.supports_streaming
                      ? m.workers_discover_streaming_badge()
                      : m.workers_discover_offline_badge()}
                  </span>
                  <span
                    class="inline-flex h-5 items-center gap-1 rounded-sm bg-muted px-1.5 text-[11px] text-foreground/85">
                    {#if cnMirror}
                      <GlobeIcon class="size-3 text-muted-foreground" />{m.workers_discover_mirror_cn_badge()}
                    {:else}
                      {m.workers_discover_upstream_source_badge()}
                    {/if}
                  </span>
                </dd>
              </div>

              {#if item.languages.length > 0}
                <div class="grid grid-cols-[4.5rem_minmax(0,1fr)] items-start gap-2.5 py-2">
                  <dt class="pt-0.5 text-muted-foreground">{m.workers_discover_prop_languages()}</dt>
                  <dd class="flex flex-wrap gap-1" title={item.languages.join(', ')}>
                    {#each item.languages.slice(0, 10) as lang (lang)}
                      <span
                        class="inline-flex h-5 items-center rounded-sm border border-border/80 bg-muted/40 px-1.5 font-technical text-[11px] text-foreground/85">
                        {lang}
                      </span>
                    {/each}
                    {#if item.languages.length > 10}
                      <span
                        class="inline-flex h-5 items-center rounded-sm bg-muted px-1.5 font-technical text-[11px] text-muted-foreground tabular-nums">
                        +{item.languages.length - 10}
                      </span>
                    {/if}
                  </dd>
                </div>
              {/if}
            </dl>

            <!-- Action Footer (sole primary button on the screen) -->
            <div class="flex flex-col gap-2">
              {#if fitMeta.requiresEngineInstall}
                <Button
                  variant="outline"
                  class="h-9 w-full text-xs"
                  href={`${resolve(`admin/workers/${encodeURIComponent(worker.id)}`)}?view=overview#worker-components`}>
                  <WrenchIcon data-icon="inline-start" />{m.workers_discover_install_engine_action()}
                </Button>
              {:else if activeJob}
                {@const pct = downloadProgressPercent(activeJob.downloaded_bytes, activeJob.total_bytes)}
                <Button
                  type="button"
                  variant="secondary"
                  class="h-9 w-full text-xs"
                  onclick={() => onGoToDownloads?.()}>
                  <Spinner data-icon="inline-start" />
                  <span class="font-technical tabular-nums">
                    {activeJob.status === 'queued' || pct == null
                      ? m.workers_discover_queued_badge()
                      : m.workers_discover_downloading_badge({ percent: pct })}
                  </span>
                </Button>
              {:else if isInstalled}
                <div
                  class="flex h-9 w-full items-center justify-center gap-1.5 rounded-md border border-success/30 bg-success/10 text-xs font-medium text-success">
                  <CheckIcon class="size-3.5" />{m.workers_discover_installed_badge()}
                </div>
              {:else if selectedPkg}
                <Button
                  type="button"
                  variant={fitMeta.requiresSoftConfirm ? 'outline' : 'default'}
                  class="h-9 w-full text-xs"
                  disabled={!isOnline || !selectedPkgFiles?.ok}
                  onclick={() => onDownloadPackage(item, selectedPkg)}>
                  <DownloadIcon data-icon="inline-start" />
                  <span class="truncate">
                    {compactVariantLabel
                      ? m.workers_discover_download_variant_action({ variant: compactVariantLabel })
                      : m.workers_discover_download_action()}
                  </span>
                </Button>
              {/if}

              {#if effectiveRepo}
                <Button
                  type="button"
                  variant="ghost"
                  size="sm"
                  class="h-8 w-full text-xs text-muted-foreground hover:text-foreground"
                  aria-label={m.workers_discover_open_card_aria({ name: item.display_name })}
                  onclick={() => openItemCard(item, selectedPkg)}>
                  <BookOpenIcon data-icon="inline-start" />{m.workers_discover_open_full_card()}
                </Button>
              {/if}
            </div>
          </div>
        {:else if !discoverQuery.isPending && !discoverQuery.isError}
          <div class="py-12 text-center text-xs text-muted-foreground">
            {m.workers_discover_inspector_empty()}
          </div>
        {/if}
      </aside>
    </div>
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
