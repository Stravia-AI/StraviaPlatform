<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'
import ArrowUpRightIcon from '@lucide/svelte/icons/arrow-up-right'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import { onDestroy, untrack } from 'svelte'

import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { routePurposeLabels } from '#lib/logical-model.js'
import { isTextPurpose, TEXT_ENGINE, textErrorHint } from '#lib/worker-text.js'
import { formatBytes, formatCompactCount, formatDuration, formatLogTime } from '#lib/format.js'
import type { WorkerDetailView, WorkerTaskItem, WorkerTaskKind } from '#lib/types/worker.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import StatusIndicator from '@dawnroof/ui/components/status-indicator'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Progress } from '#lib/components/ui/progress/index.js'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

interface Props {
  worker: WorkerDetailView
  /** Incrementing signal bumped by SSE (`worker_tasks_changed` / `model_download` / `component_job`). */
  refreshSignal?: number
}

let { worker, refreshSignal = 0 }: Props = $props()

const PAGE_LIMIT = 50
type ScopeFilter = 'all' | 'active'
type KindFilter = 'all' | WorkerTaskKind

let items = $state<WorkerTaskItem[]>([])
let nextCursor = $state<string | null>(null)
let hasMore = $state(false)
let loading = $state(true)
let loadingMore = $state(false)
let error = $state<unknown>(null)

let scopeFilter = $state<ScopeFilter>('all')
let kindFilter = $state<KindFilter>('all')

let fetchGeneration = 0
let controller: AbortController | undefined
onDestroy(() => {
  fetchGeneration++
  controller?.abort()
})

async function loadFirstPage(showSkeleton: boolean): Promise<void> {
  const gen = ++fetchGeneration
  controller?.abort()
  controller = new AbortController()
  loadingMore = false
  if (showSkeleton) loading = true
  error = null
  try {
    const page = await admin.workers.listTasks(worker.id, { limit: PAGE_LIMIT }, controller?.signal)
    if (gen !== fetchGeneration) return
    items = page.items
    nextCursor = page.next_cursor ?? null
    hasMore = page.has_more
  } catch (cause) {
    if (gen !== fetchGeneration) return
    error = cause
  } finally {
    if (gen === fetchGeneration) loading = false
  }
}

async function loadMore(): Promise<void> {
  if (loadingMore || !hasMore || !nextCursor) return
  const gen = fetchGeneration
  loadingMore = true
  try {
    const page = await admin.workers.listTasks(worker.id, { cursor: nextCursor, limit: PAGE_LIMIT }, controller?.signal)
    if (gen !== fetchGeneration) return
    const seen = new Set(items.map((item) => `${item.kind}:${item.id}`))
    const appended = page.items.filter((item) => !seen.has(`${item.kind}:${item.id}`))
    items = [...items, ...appended]
    nextCursor = page.next_cursor ?? null
    hasMore = page.has_more
  } catch (cause) {
    if (gen !== fetchGeneration) return
    error = cause
  } finally {
    if (gen === fetchGeneration) loadingMore = false
  }
}

let loadedWorkerId = ''
let lastRefreshSignal = untrack(() => refreshSignal)

$effect(() => {
  const id = worker.id
  if (id !== loadedWorkerId) {
    loadedWorkerId = id
    void loadFirstPage(true)
  }
})

$effect(() => {
  if (refreshSignal > lastRefreshSignal) {
    lastRefreshSignal = refreshSignal
    if (loadedWorkerId === worker.id) {
      void loadFirstPage(false)
    }
  }
})

const scopeOptions: SegmentedControlOption<ScopeFilter>[] = $derived([
  { value: 'all', label: m.workers_tasks_scope_all() },
  { value: 'active', label: m.workers_tasks_scope_active() },
])

const kindFilterLabels = $derived<Record<KindFilter, string>>({
  all: m.workers_tasks_kind_all(),
  inference_task: m.workers_tasks_kind_inference(),
  model_download: m.workers_tasks_kind_download(),
  component_job: m.workers_tasks_kind_component(),
  target_attempt: m.workers_tasks_kind_attempt(),
})

const visibleItems = $derived(
  items.filter((item) => {
    if (scopeFilter === 'active' && !item.active) return false
    if (kindFilter !== 'all' && item.kind !== kindFilter) return false
    return true
  }),
)

function kindBadgeLabel(kind: WorkerTaskKind): string {
  switch (kind) {
    case 'inference_task':
      return m.workers_tasks_kind_inference()
    case 'model_download':
      return m.workers_tasks_kind_download()
    case 'component_job':
      return m.workers_tasks_kind_component()
    case 'target_attempt':
      return m.workers_tasks_kind_attempt()
  }
}

function taskStatusPresentation(item: WorkerTaskItem): {
  tone: 'healthy' | 'warning' | 'error' | 'neutral'
  label: string
} {
  const normalized = item.status.toLowerCase()
  if (normalized === 'cancelled' || normalized === 'canceled' || item.error_code === 'cancelled') {
    return { tone: 'neutral', label: m.workers_tasks_status_cancelled() }
  }
  if (normalized === 'failed' || normalized === 'error' || item.error_code) {
    return { tone: 'error', label: m.workers_tasks_status_failed() }
  }
  if (normalized === 'running' || normalized === 'in_flight' || normalized === 'active') {
    return { tone: 'healthy', label: m.workers_tasks_status_running() }
  }
  if (normalized === 'queued' || normalized === 'paused') {
    return {
      tone: 'warning',
      label: normalized === 'paused' ? m.workers_tasks_status_paused() : m.workers_tasks_status_queued(),
    }
  }
  if (normalized === 'completed' || normalized === 'succeeded' || normalized === 'ok' || normalized === 'success') {
    return { tone: 'healthy', label: m.workers_tasks_status_completed() }
  }
  return { tone: item.active ? 'healthy' : 'neutral', label: item.status }
}

function downloadProgressPercent(item: WorkerTaskItem): number | null {
  if (item.downloaded_bytes == null || item.total_bytes == null || item.total_bytes <= 0) return null
  return Math.min(100, Math.max(0, Math.round((item.downloaded_bytes / item.total_bytes) * 100)))
}

function formatPhysicalMetrics(item: WorkerTaskItem): string[] {
  const parts: string[] = []
  if (item.duration_ms != null && item.duration_ms > 0) parts.push(formatDuration(item.duration_ms))
  if (item.image_count != null && item.image_count > 0) {
    parts.push(m.workers_tasks_metric_images({ count: item.image_count }))
  }
  if (item.input_characters != null && item.input_characters > 0) {
    parts.push(m.workers_tasks_metric_chars({ count: formatCompactCount(item.input_characters) }))
  }
  if (item.audio_duration_ms != null && item.audio_duration_ms > 0) {
    parts.push(m.workers_tasks_metric_audio({ duration: formatDuration(item.audio_duration_ms) }))
  }
  return parts
}
</script>

<section class="route-section" aria-labelledby="worker-tasks-heading">
  <div class="route-section-header">
    <h2 id="worker-tasks-heading" class="route-section-title">{m.workers_tab_tasks()}</h2>
    <div class="flex flex-wrap items-center gap-2">
      <SegmentedControl
        options={scopeOptions}
        value={scopeFilter}
        ariaLabel={m.workers_tasks_scope_aria()}
        onValueChange={(value: ScopeFilter) => {
          scopeFilter = value
        }} />

      <Select.Root
        type="single"
        value={kindFilter}
        onValueChange={(value) => {
          kindFilter = (value as KindFilter) || 'all'
        }}>
        <Select.Trigger class="h-8 w-40 text-xs" aria-label={m.workers_tasks_kind_aria()}>
          {kindFilterLabels[kindFilter]}
        </Select.Trigger>
        <Select.Content>
          <Select.Item value="all">{kindFilterLabels.all}</Select.Item>
          <Select.Item value="inference_task">{kindFilterLabels.inference_task}</Select.Item>
          <Select.Item value="model_download">{kindFilterLabels.model_download}</Select.Item>
          <Select.Item value="component_job">{kindFilterLabels.component_job}</Select.Item>
          <Select.Item value="target_attempt">{kindFilterLabels.target_attempt}</Select.Item>
        </Select.Content>
      </Select.Root>

      <Button type="button" variant="outline" size="sm" disabled={loading} onclick={() => void loadFirstPage(false)}>
        <RefreshCwIcon data-icon="inline-start" class={loading ? 'animate-spin' : undefined} />
        {m.common_refresh()}
      </Button>
    </div>
  </div>

  {#if loading}
    <div class="flex flex-col border-y" aria-label={m.workers_tasks_loading()}>
      {#each Array(4) as _, index (index)}
        <div class="grid grid-cols-[1fr_2fr_1fr_1fr] gap-4 border-b p-3 last:border-b-0">
          <Skeleton class="h-5" /><Skeleton class="h-5" /><Skeleton class="h-5" /><Skeleton class="h-5" />
        </div>
      {/each}
    </div>
  {:else if error}
    <RequestFailure
      title={m.workers_tasks_load_failed()}
      message={localizeBackendErrorMessage(error)}
      retry={() => void loadFirstPage(true)}
      retrying={loading} />
  {:else if visibleItems.length === 0}
    <div class="flex flex-col items-center gap-2 rounded-xl border border-dashed px-4 py-10 text-center">
      <p class="text-sm text-muted-foreground">
        {items.length === 0 ? m.workers_tasks_empty() : m.workers_tasks_filter_empty()}
      </p>
    </div>
  {:else}
    {@const columns =
      '@min-[52rem]/worker-tasks:grid-cols-[8rem_7.5rem_minmax(12rem,2fr)_minmax(8rem,1fr)_9.5rem_4.5rem]'}
    <div role="table" aria-label={m.workers_tab_tasks()} class="@container/worker-tasks border-y">
      <div
        role="row"
        class={[
          'hidden gap-x-5 border-b py-2 text-xs font-medium text-muted-foreground @min-[52rem]/worker-tasks:grid',
          columns,
        ]}>
        <div role="columnheader">{m.workers_tasks_col_kind()}</div>
        <div role="columnheader">{m.common_status()}</div>
        <div role="columnheader">{m.workers_tasks_col_subject()}</div>
        <div role="columnheader">{m.workers_tasks_col_metrics()}</div>
        <div role="columnheader">{m.workers_tasks_col_time()}</div>
        <div role="columnheader" class="text-right">{m.workers_tasks_col_trace()}</div>
      </div>

      {#each visibleItems as item (`${item.kind}:${item.id}:${item.timestamp_ms}`)}
        {@const statusMeta = taskStatusPresentation(item)}
        {@const pct = downloadProgressPercent(item)}
        {@const metrics = formatPhysicalMetrics(item)}
        <div
          role="row"
          class={['grid gap-x-5 gap-y-2 py-3 not-first:border-t @min-[52rem]/worker-tasks:items-center', columns]}>
          <div role="cell">
            <Badge size="compact" variant="outline" class="font-normal">{kindBadgeLabel(item.kind)}</Badge>
          </div>

          <div role="cell">
            <StatusIndicator compact tone={statusMeta.tone} label={statusMeta.label} />
          </div>

          <div role="cell" class="min-w-0 space-y-1">
            <div class="flex flex-wrap items-center gap-x-2 gap-y-0.5">
              {#if item.model_id}
                <span class="font-technical text-xs font-medium break-all text-foreground">{item.model_id}</span>
              {:else}
                <span class="font-technical text-xs text-foreground">{item.id}</span>
              {/if}
              {#if isTextPurpose(item.route_purpose)}
                <Badge size="compact" variant="outline">{routePurposeLabels[item.route_purpose]()}</Badge>
              {/if}
              {#if item.engine_id}
                <span class="font-technical text-[11px] text-muted-foreground">{item.engine_id}</span>
              {/if}
              {#if item.stage}
                <Badge size="compact" variant="secondary" class="font-technical">{item.stage}</Badge>
              {/if}
            </div>
            {#if pct !== null}
              <div class="flex max-w-xs items-center gap-2">
                <Progress value={pct} max={100} class="h-1.5 flex-1" />
                <span class="font-technical text-[11px] text-muted-foreground tabular-nums">
                  {pct}% ({formatBytes(item.downloaded_bytes)} / {formatBytes(item.total_bytes)})
                </span>
              </div>
            {/if}
            {#if item.error_code || item.error_message}
              <p class="text-xs text-destructive break-words">
                {#if item.engine_id === TEXT_ENGINE || isTextPurpose(item.route_purpose)}
                  {textErrorHint(item.error_code) ?? ''}
                {/if}
                {#if item.error_code}<span class="font-technical">{item.error_code}</span>{#if item.error_message}:
                  {/if}{/if}{item.error_message ?? ''}
              </p>
            {/if}
          </div>

          <div role="cell" class="font-technical text-xs text-muted-foreground tabular-nums">
            {metrics.length > 0 ? metrics.join(' · ') : '—'}
          </div>

          <div role="cell" class="font-technical text-xs text-muted-foreground tabular-nums">
            {formatLogTime(item.timestamp_ms)}
          </div>

          <div role="cell" class="flex @min-[52rem]/worker-tasks:justify-end">
            {#if item.interaction_id}
              <Button
                variant="ghost"
                size="xs"
                href={resolve(`admin/logs?interaction=${encodeURIComponent(item.interaction_id)}`)}>
                {m.workers_tasks_open_log()}
                <ArrowUpRightIcon data-icon="inline-end" />
              </Button>
            {:else}
              <span class="text-xs text-muted-foreground">—</span>
            {/if}
          </div>
        </div>
      {/each}
    </div>

    {#if hasMore}
      <div class="mt-4 flex justify-center">
        <Button type="button" variant="outline" size="sm" disabled={loadingMore} onclick={() => void loadMore()}>
          {#if loadingMore}<Spinner data-icon="inline-start" />{/if}
          {m.workers_tasks_load_more()}
        </Button>
      </div>
    {/if}
  {/if}
</section>
