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
import SparklesIcon from '@lucide/svelte/icons/sparkles'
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

const queryClient = useQueryClient()
const isOnline = $derived(worker.connection_state === 'online' && worker.admin_state !== 'revoked')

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
let moreTasksOpen = $state(false)
let filtersPopoverOpen = $state(false)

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
  (languageFilter !== 'all' ? 1 : 0) + (streamingOnly ? 1 : 0) + (showUnavailable && fitFilter !== 'all' ? 1 : 0),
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
      return 'bg-emerald-500'
    case 'warning':
      return 'bg-amber-500'
    case 'destructive':
      return 'bg-destructive'
    default:
      return 'bg-muted-foreground/40'
  }
}

function resetSecondaryFilters(): void {
  languageFilter = 'all'
  streamingOnly = false
  showUnavailable = false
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

    <!-- Flat LocModel-inspired 2-row filter header -->
    <div class="flex flex-col gap-2.5">
      <!-- Row 1: Hardware fit + primary task pills + overflow popover -->
      <div class="flex flex-wrap items-center gap-1.5">
        <SegmentedControl
          options={fitFilterOptions}
          value={fitFilter}
          ariaLabel={m.workers_discover_fit_filter_aria()}
          onValueChange={(val: DiscoverFitFilter) => {
            fitFilter = val
          }} />

        {#if availableCategories.length > 1}
          <span class="mx-1 h-4 w-px bg-border" aria-hidden="true"></span>
          <button
            type="button"
            class={cn(
              'inline-flex h-7 items-center gap-1 rounded-full border px-2.5 text-xs font-medium transition-colors',
              categoryFilter === 'all'
                ? 'border-foreground bg-foreground text-background'
                : 'border-border bg-background text-muted-foreground hover:border-foreground/40 hover:text-foreground',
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
                'inline-flex h-7 items-center gap-1 rounded-full border px-2.5 text-xs font-medium transition-colors',
                categoryFilter === cat.value
                  ? 'border-foreground bg-foreground text-background'
                  : 'border-border bg-background text-muted-foreground hover:border-foreground/40 hover:text-foreground',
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
          <span class="mx-1 h-4 w-px bg-border" aria-hidden="true"></span>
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

        {#if engineSummaries.length > 1}
          <span class="mx-1 h-4 w-px bg-border" aria-hidden="true"></span>
          <button
            type="button"
            class={cn(
              'inline-flex h-7 items-center rounded-md px-2 text-xs transition-colors',
              engineFilter === 'all'
                ? 'bg-muted font-medium text-foreground'
                : 'text-muted-foreground hover:bg-muted/60 hover:text-foreground',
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
                  ? 'bg-muted font-medium text-foreground'
                  : 'text-muted-foreground hover:bg-muted/60 hover:text-foreground',
              )}
              onclick={() => (engineFilter = engineFilter === eng.engine_id ? 'all' : eng.engine_id)}>
              <span>{eng.engine_id}</span>
              <span class="text-[10px] opacity-70 tabular-nums">{eng.model_count}</span>
            </button>
          {/each}
        {/if}
      </div>

      <!-- Row 2: Search + Sort + Secondary Filters Popover + Status & Refresh -->
      <div class="flex flex-wrap items-center justify-between gap-2">
        <div class="flex min-w-0 flex-1 flex-wrap items-center gap-2">
          <div class="relative min-w-52 flex-1 sm:max-w-72">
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
            <Select.Trigger class="h-8 w-36 text-xs" aria-label={m.workers_discover_sort_aria()}>
              {activeSortLabel}
            </Select.Trigger>
            <Select.Content>
              {#each sortOptions as opt (opt.value)}
                <Select.Item value={opt.value}>{opt.label}</Select.Item>
              {/each}
            </Select.Content>
          </Select.Root>

          <Popover.Root bind:open={filtersPopoverOpen}>
            <Popover.Trigger>
              {#snippet child({ props })}
                <Button
                  {...props}
                  type="button"
                  variant={activeSecondaryFilterCount > 0 ? 'secondary' : 'outline'}
                  size="sm"
                  class="h-8 gap-1.5 text-xs">
                  <SlidersHorizontalIcon class="size-3.5" />
                  <span>{m.workers_discover_filters_action()}</span>
                  {#if activeSecondaryFilterCount > 0}
                    <Badge variant="default" class="h-4 min-w-4 px-1 font-technical text-[10px] tabular-nums">
                      {activeSecondaryFilterCount}
                    </Badge>
                  {/if}
                </Button>
              {/snippet}
            </Popover.Trigger>
            <Popover.Content align="start" class="w-72 space-y-3 p-3.5">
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

        <div class="flex items-center gap-2">
          {#if discoverData}
            <span class="font-technical text-xs text-muted-foreground tabular-nums">
              {m.workers_discover_count_shown({ shown: filteredDiscoverItems.length, total: allDiscoverItems.length })}
              {#if engineVersionSummary}
                <span class="mx-1 opacity-50">·</span>{engineVersionSummary}
              {/if}
            </span>
          {/if}
          <Button
            type="button"
            variant="ghost"
            size="sm"
            class="h-8 px-2.5 text-xs"
            disabled={discoverQuery.isFetching || manualRefreshing}
            onclick={() => void handleForceRefresh()}>
            <RefreshCwIcon
              data-icon="inline-start"
              class={discoverQuery.isFetching || manualRefreshing ? 'animate-spin' : ''} />
            {m.common_refresh()}
          </Button>
        </div>
      </div>
    </div>

    <!-- Model List Body -->
    {#if discoverQuery.isPending}
      <div class="space-y-2.5">
        <Skeleton class="h-16 w-full" />
        <Skeleton class="h-16 w-full" />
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
      <div class="flex flex-col items-center gap-3 rounded-lg border border-dashed border-border py-12 text-center">
        <p class="text-sm text-muted-foreground">{m.workers_discover_empty()}</p>
        {#if fitFilter !== 'all'}
          <Button type="button" variant="outline" size="sm" onclick={() => (fitFilter = 'all')}>
            {m.workers_discover_show_all_fits()}
          </Button>
        {/if}
      </div>
    {:else}
      <!-- LocModel 4-column flat aligned list -->
      <div class="divide-y divide-border border-y" data-slot="discover-model-list">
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
          {@const cnMirror = hasCnMirror(selectedPkg)}

          <article
            class="grid grid-cols-1 gap-3 px-2 py-3.5 transition-colors hover:bg-muted/25 lg:grid-cols-[minmax(0,1fr)_13rem_11.5rem_8.5rem] lg:items-center lg:gap-4"
            data-discover-family={item.family}>
            <!-- Col 1: Identity, ≤3 badges, description, quiet metadata -->
            <div class="min-w-0 space-y-1">
              <div class="flex flex-wrap items-center gap-1.5">
                {#if effectiveRepo}
                  <button
                    type="button"
                    class="truncate text-left text-sm font-semibold text-foreground transition-colors hover:text-primary hover:underline"
                    onclick={() => openItemCard(item, selectedPkg)}>
                    {item.display_name}
                  </button>
                {:else}
                  <h3 class="truncate text-sm font-semibold text-foreground">{item.display_name}</h3>
                {/if}

                {#each item.tasks.slice(0, 2) as task (task)}
                  <Badge variant="outline" class="h-5 px-1.5 font-technical text-[10px] uppercase">{task}</Badge>
                {/each}

                {#if item.featured}
                  <Badge variant="secondary" class="h-5 gap-0.5 px-1.5 text-[10px] text-primary">
                    <SparklesIcon class="size-2.5" />{m.workers_discover_new_badge()}
                  </Badge>
                {:else if item.gated}
                  <Badge variant="outline" class="h-5 gap-0.5 border-warning/40 px-1.5 text-[10px] text-warning">
                    <LockIcon class="size-2.5" />{m.workers_license_gated_badge()}
                  </Badge>
                {:else if engineSummaries.length > 1}
                  <Badge variant="outline" class="h-5 px-1.5 font-technical text-[10px]">{item.engine_id}</Badge>
                {/if}

                {#if releaseDate}
                  <span class="font-technical text-[11px] text-muted-foreground/80 tabular-nums">{releaseDate}</span>
                {/if}
              </div>

              {#if item.description}
                <p class="line-clamp-2 text-xs leading-relaxed text-pretty text-muted-foreground">
                  {item.description}
                </p>
              {/if}

              <div class="flex flex-wrap items-center gap-x-2 gap-y-0.5 text-[11px] text-muted-foreground">
                <span class={licMeta.tone === 'warning' ? 'font-medium text-warning' : ''}>
                  {item.license_id || licMeta.label}
                </span>
                {#if item.supports_streaming}
                  <span aria-hidden="true">·</span>
                  <span>{m.workers_discover_streaming_badge()}</span>
                {/if}
                {#if item.languages.length > 0}
                  <span aria-hidden="true">·</span>
                  <span
                    class="font-technical"
                    title={item.languages.length > 3 ? item.languages.join(', ') : undefined}>
                    {item.languages.length > 3
                      ? m.workers_discover_languages_count({ count: item.languages.length })
                      : item.languages.join(', ')}
                  </span>
                {/if}
                {#if cnMirror}
                  <span aria-hidden="true">·</span>
                  <span class="inline-flex items-center gap-0.5">
                    <GlobeIcon class="size-3" />{m.workers_discover_mirror_cn_badge()}
                  </span>
                {/if}
                {#if item.gated && item.featured}
                  <span aria-hidden="true">·</span>
                  <span class="inline-flex items-center gap-0.5 text-warning">
                    <LockIcon class="size-3" />{m.workers_license_gated_badge()}
                  </span>
                {/if}
              </div>

              {#if !fitMeta.requiresEngineInstall && selectedPkg && selectedPkgFiles && !selectedPkgFiles.ok}
                <p class="text-[11px] text-muted-foreground/85">
                  {selectedPkg.download_block_reason && selectedPkg.download_block_reason !== 'metadata_missing'
                    ? selectedPkg.download_block_reason
                    : downloadFileBlockMessage(selectedPkgFiles.reason)}
                </p>
              {/if}
            </div>

            <!-- Col 2: Fixed-width quantization picker + size -->
            <div class="min-w-0">
              {#if item.packages.length > 1 && selectedPkg}
                <Select.Root
                  type="single"
                  value={selectedPkg.package_id}
                  onValueChange={(val: string) => setSelectedPackage(item.family, val)}>
                  <Select.Trigger class="h-8 w-full text-xs" aria-label={m.workers_discover_package_aria()}>
                    <span class="truncate font-technical">{selectedPkg.label || selectedPkg.package_id}</span>
                  </Select.Trigger>
                  <Select.Content>
                    {#each item.packages as pkg (pkg.package_id)}
                      <Select.Item value={pkg.package_id}>
                        <span class="font-technical">{pkg.label || pkg.package_id}</span>
                        <span class="ml-2 font-technical text-xs text-muted-foreground tabular-nums">
                          {formatPackageSize(pkg)}
                        </span>
                        {#if !isPackageDownloadable(item, pkg)}
                          <span class="ml-1.5 text-[11px] text-muted-foreground">
                            · {m.workers_discover_unsupported_badge()}
                          </span>
                        {/if}
                      </Select.Item>
                    {/each}
                  </Select.Content>
                </Select.Root>
              {:else if selectedPkg}
                <div class="truncate font-technical text-xs font-medium text-foreground">
                  {selectedPkg.label || selectedPkg.quant?.toUpperCase() || selectedPkg.package_id}
                </div>
              {/if}

              {#if selectedPkg}
                <div
                  class="mt-1 flex items-center gap-1.5 font-technical text-[11px] text-muted-foreground tabular-nums">
                  <span>{formatPackageSize(selectedPkg)}</span>
                  {#if !pkgDownloadable}
                    <span aria-hidden="true">·</span>
                    <span>{m.workers_discover_unsupported_badge()}</span>
                  {/if}
                </div>
              {/if}
            </div>

            <!-- Col 3: Aligned Hardware Fit + VRAM Utilization Bar -->
            <div class="min-w-0">
              <div class="flex items-center justify-between gap-2 text-xs">
                {#if fitMeta.tier === 'recommended' || fitMeta.tier === 'insufficient_memory'}
                  <StatusIndicator compact tone={fitMeta.tone} label={fitMeta.label} />
                {:else}
                  <Badge variant={fitMeta.tier === 'compatible' ? 'secondary' : 'outline'} class="h-5 text-[11px]">
                    {fitMeta.label}
                  </Badge>
                {/if}
                {#if activeFit.tier !== 'size_unknown' && activeFit.estimated_vram_bytes > 0}
                  <span class="font-technical text-[11px] text-muted-foreground tabular-nums">
                    {formatBytes(activeFit.estimated_vram_bytes)}
                    {#if vramBar}
                      <span class="opacity-70">({vramBar.actualPercent}%)</span>
                    {/if}
                  </span>
                {/if}
              </div>
              {#if vramBar}
                <div class="mt-1.5 h-1.5 w-full overflow-hidden rounded-full bg-muted">
                  <div
                    class={cn('h-full rounded-full transition-[width] duration-200', vramBarColor(vramBar.tone))}
                    style={`width: ${vramBar.barPercent}%`}>
                  </div>
                </div>
              {/if}
            </div>

            <!-- Col 4: Single Primary CTA + quiet Model Card icon button -->
            <div class="flex items-center justify-end gap-1.5">
              {#if effectiveRepo}
                <Button
                  type="button"
                  variant="ghost"
                  size="icon-sm"
                  aria-label={m.workers_discover_open_card_aria({ name: item.display_name })}
                  title={m.workers_models_action_card()}
                  onclick={() => openItemCard(item, selectedPkg)}>
                  <BookOpenIcon class="size-3.5 text-muted-foreground" />
                </Button>
              {/if}

              {#if fitMeta.requiresEngineInstall}
                <Button
                  variant="outline"
                  size="sm"
                  class="h-8 shrink-0 text-xs"
                  href={`${resolve('/workers/[id]', { id: worker.id })}?view=overview#worker-components`}>
                  <WrenchIcon data-icon="inline-start" />{m.workers_discover_install_engine_action()}
                </Button>
              {:else if activeJob}
                {@const pct = downloadProgressPercent(activeJob.downloaded_bytes, activeJob.total_bytes)}
                <Button
                  type="button"
                  variant="secondary"
                  size="sm"
                  class="h-8 shrink-0 text-xs"
                  onclick={() => onGoToDownloads?.()}>
                  <Spinner data-icon="inline-start" />
                  <span class="font-technical tabular-nums">
                    {activeJob.status === 'queued' || pct == null
                      ? m.workers_discover_queued_badge()
                      : m.workers_discover_downloading_badge({ percent: pct })}
                  </span>
                </Button>
              {:else if isInstalled}
                <Badge variant="secondary" class="h-7 shrink-0 gap-1 px-2.5 text-xs">
                  <CheckIcon class="size-3" />{m.workers_discover_installed_badge()}
                </Badge>
              {:else if selectedPkg}
                <Button
                  type="button"
                  variant={fitMeta.requiresSoftConfirm ? 'outline' : 'default'}
                  size="sm"
                  class="h-8 shrink-0 text-xs"
                  disabled={!isOnline || !selectedPkgFiles?.ok}
                  onclick={() => onDownloadPackage(item, selectedPkg)}>
                  <DownloadIcon data-icon="inline-start" />{m.workers_discover_download_action()}
                </Button>
              {/if}
            </div>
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
