<script lang="ts">
import { onMount, untrack } from 'svelte'
import {
  bindDiagnosticVisibility,
  observationRequests,
  platformErrorSelection,
} from '#lib/observation-session-visibility.js'
import * as m from '#lib/paraglide/messages.js'
import { platformErrorDomainLabel } from '#lib/observation-labels.js'
import { appendObservationPage } from '#lib/observation-workspace.js'
import type { ObservationInspectorLayout } from '#lib/observation-workspace.svelte.js'
import { createQuery } from '@tanstack/svelte-query'
import { renderSnippet } from '@tanstack/svelte-table'
import DownloadIcon from '@lucide/svelte/icons/download'
import XIcon from '@lucide/svelte/icons/x'
import { toast } from 'svelte-sonner'

import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { getDataTableLabels } from '#lib/data-table-labels.js'
import { formatBytes, formatLogTime } from '#lib/format.js'
import { extractPrefixDiagnosticsList } from '#lib/observation-prefix-diagnostics.js'
import { navigateToBundle } from '#lib/observation-stream.js'
import type { PlatformErrorPage, PlatformErrorSummary } from '#lib/types/observation.js'
import DiagnosticModeSwitch from './diagnostic-mode-switch.svelte'
import { diagnosticMode } from '#lib/observation-diagnostic-mode.js'
import PrefixDiagnosticsPanel from '#lib/components/prefix-diagnostics-panel.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import {
  DataTable,
  createDataTableColumnHelper,
  type DataTableRow,
  type DataTableRowPointerEvent,
} from '#lib/components/ui/data-table/index.js'
import * as Empty from '#lib/components/ui/empty/index.js'
import ObservationErrorFooter from '#lib/components/observation-error-footer.svelte'
import ObservationErrorSummary from '#lib/components/observation-error-summary.svelte'
import ObservationInspectorFrame from '#lib/components/observation-inspector-frame.svelte'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

let {
  initialOpId = null,
  domainFilter,
  subjectFilter,
  startAt,
  endAt,
  live = false,
  durationMs,
  active = true,
  inspectorLayout,
}: {
  inspectorLayout: ObservationInspectorLayout
  initialOpId?: string | null
  domainFilter: string
  subjectFilter: string | null
  startAt?: number
  endAt?: number
  live?: boolean
  durationMs?: number
  active?: boolean
} = $props()

let extraPage = $state.raw<(PlatformErrorPage & { scopeKey: string }) | null>(null)
let pageRequest = $state.raw<AbortController>()
let appendFailed = $state(false)
const select = platformErrorSelection()
let selection = $state.raw<ReturnType<typeof select>>(null)
const selectedOpId = $derived(selection?.id ?? null)
let retrySession = $state.raw<(() => void) | undefined>()
let downloading = $state(false)
let visible = $state(false)
let authEpoch = $state(0)
const requests = observationRequests()
onMount(() =>
  bindDiagnosticVisibility(requests, (ready, epoch, retry) => {
    retrySession = retry
    authEpoch = epoch
    visible = ready
    if (!ready) {
      extraPage = null
      closeDetail()
    }
  }),
)

$effect(() => {
  if (initialOpId) selection = select(initialOpId)
})

function closeDetail(): void {
  selection = select(null)
}

// 实时模式下窗口每 1s 随页面时钟滑动，queryKey 按窗口模式与时长稳定，避免每秒重建查询闪现骨架屏；
// 查询实际执行时再读取当前边界，且实时窗口不传上界 end_at。
const listQueryKey = $derived(
  live
    ? (['platform-errors', domainFilter, subjectFilter, 'live', durationMs ?? null, authEpoch] as const)
    : (['platform-errors', domainFilter, subjectFilter, 'fixed', startAt ?? null, endAt ?? null, authEpoch] as const),
)
const listScopeKey = $derived(listQueryKey.join('\0'))
let previousScope: string | undefined
$effect(() => {
  if (!active || (previousScope && previousScope !== listScopeKey)) closeDetail()
  if (previousScope !== listScopeKey) appendFailed = false
  previousScope = listScopeKey
  return () => {
    pageRequest?.abort()
    pageRequest = undefined
  }
})

function currentWindowBounds(): { start_at?: number; end_at?: number } {
  return live ? { start_at: startAt } : { start_at: startAt, end_at: endAt }
}

const listQuery = createQuery(() => {
  const queryKey = listQueryKey
  return {
    queryKey,
    enabled: active && visible,
    staleTime: 0,
    queryFn: async ({ queryKey: key, signal }) => {
      const [, domain, subject] = key
      const page = await admin.observations.platformErrors(
        {
          domain: domain === 'all' ? undefined : domain,
          subject_id: subject ?? undefined,
          ...currentWindowBounds(),
          limit: 100,
        },
        AbortSignal.any([signal, requests.signal]),
      )
      if (signal.aborted) return page
      if (key.join('\0') === listScopeKey) pageRequest?.abort()
      if (extraPage?.scopeKey === key.join('\0')) {
        extraPage = null
      }
      return page
    },
  }
})

const currentExtra = $derived(extraPage?.scopeKey === listScopeKey ? extraPage : null)
const latestPage = $derived(currentExtra ?? listQuery.data)
const nextCursor = $derived(latestPage?.next_cursor)
const visibleItems = $derived(latestPage?.items ?? [])

// 工具栏读取与当前列表相同的分页结果，不再维护第二份计数或查询。
export const results = {
  get loaded() {
    return visibleItems.length
  },
  get total() {
    return visible && listQuery.isSuccess ? (latestPage?.total ?? 0) : 0
  },
  get refreshing() {
    return listQuery.isFetching
  },
  async refresh() {
    if (retrySession) {
      retrySession()
      return
    }
    if (visible) await listQuery.refetch()
  },
}

// 实时窗口滑动使已展示条目滑出左边界时，静默重查一次以移除过期条目（保留当前列表，不闪骨架屏）。
$effect(() => {
  if (!visible || !active || !live || startAt === undefined) return
  const items = untrack(() => visibleItems)
  if (
    items.length > 0 &&
    !untrack(() => listQuery.isFetching) &&
    !untrack(() => listQuery.isError) &&
    items.some((item) => item.pinned_at < startAt)
  ) {
    void listQuery.refetch()
  }
})

async function loadMore(): Promise<void> {
  if (!active || !visible || pageRequest || listQuery.isFetching || !nextCursor) return
  const request = new AbortController()
  pageRequest = request
  const signal = AbortSignal.any([request.signal, requests.signal])
  const scopeKey = listScopeKey
  const cursor = nextCursor
  appendFailed = false
  try {
    const page = await admin.observations.platformErrors(
      {
        domain: domainFilter === 'all' ? undefined : domainFilter,
        subject_id: subjectFilter ?? undefined,
        ...currentWindowBounds(),
        cursor,
        limit: 100,
      },
      signal,
    )
    if (signal.aborted || scopeKey !== listScopeKey) return
    const items = appendObservationPage(visibleItems, cursor, page, (item) => item.id)
    if (!items) appendFailed = true
    else extraPage = { ...page, scopeKey, items }
  } catch {
    if (!signal.aborted && scopeKey === listScopeKey) appendFailed = true
  } finally {
    if (pageRequest === request) pageRequest = undefined
  }
}

const detailQuery = createQuery(() => ({
  queryKey: ['platform-error-detail', selectedOpId, authEpoch] as const,
  queryFn: ({ queryKey, signal }) =>
    admin.observations.platformError(queryKey[1]!, AbortSignal.any([signal, requests.signal])),
  enabled: active && visible && selectedOpId !== null,
}))

async function downloadBundle(opId: string): Promise<void> {
  const target = selection
  if (!visible || downloading || target?.id !== opId) return
  const signal = requests.signal
  const current = () => !signal.aborted && target.current()
  downloading = true
  try {
    const ticket = await admin.observations.issueBundleTicket('platform_op', opId, undefined, undefined, signal)
    await navigateToBundle(ticket, current)
  } catch (error) {
    if (current()) toast.error(localizeBackendErrorMessage(error))
  } finally {
    downloading = false
  }
}

function selectRow(row: PlatformErrorSummary): void {
  if (selectedOpId !== row.id) selection = select(row.id)
}

const labels = $derived(getDataTableLabels())
const helper = createDataTableColumnHelper<PlatformErrorSummary>()

const subjectLabel = (row: PlatformErrorSummary): string => row.subject_name ?? row.subject_id ?? '—'
const summaryLabel = (row: PlatformErrorSummary): string => row.message ?? row.error_code ?? '—'

const columns = helper.columns([
  helper.accessor('pinned_at', {
    header: () => m.observation_platform_error_pinned_at(),
    cell: ({ row }) => renderSnippet(pinnedTimeCell, row.original),
    size: 149,
    enableSorting: false,
    meta: { width: 'compact', cellClass: 'font-technical text-xs tabular-nums' },
  }),
  helper.accessor('domain', {
    header: () => m.observation_platform_error_domain(),
    cell: ({ row }) => renderSnippet(domainCell, row.original),
    size: 136,
    enableSorting: false,
    meta: { width: 'compact' },
  }),
  helper.accessor(subjectLabel, {
    id: 'subject',
    header: () => m.observation_platform_error_subject(),
    size: 140,
    enableSorting: false,
    cell: ({ row }) => renderSnippet(clippedCell, subjectLabel(row.original)),
    meta: { width: 'compact', cellClass: 'max-w-0 font-technical text-xs' },
  }),
  helper.accessor(summaryLabel, {
    id: 'summary',
    header: () => m.observation_platform_error_summary(),
    size: 240,
    enableSorting: false,
    cell: ({ row }) => renderSnippet(summaryCell, row.original),
    meta: { width: 'fill', cellClass: 'max-w-0' },
  }),
])
</script>

{#snippet clippedCell(value: string)}
  <span class="block truncate" title={value}>{value}</span>
{/snippet}

{#snippet pinnedTimeCell(row: PlatformErrorSummary)}
  <button
    type="button"
    aria-current={selectedOpId === row.id ? 'true' : undefined}
    data-observation-key={`platform:${row.id}`}
    class="text-start underline-offset-4 hover:underline"
    onclick={(event) => {
      event.stopPropagation()
      selectRow(row)
    }}>
    {formatLogTime(row.pinned_at)}
  </button>
{/snippet}

{#snippet domainCell(row: PlatformErrorSummary)}
  <Badge variant="outline" class="text-xs">{platformErrorDomainLabel(row.domain)}</Badge>
{/snippet}

{#snippet summaryCell(row: PlatformErrorSummary)}
  <ObservationErrorSummary message={row.message} code={row.error_code} status={row.http_status} />
{/snippet}

<div class="flex h-full min-h-0 min-w-0 flex-1 flex-col">
  {#if retrySession}
    <RequestFailure
      title={m.observation_platform_errors()}
      message={m.frontend_error_authentication_required()}
      retry={retrySession} />
  {:else if listQuery.error}
    <RequestFailure
      title={m.observation_platform_errors()}
      message={localizeBackendErrorMessage(listQuery.error)}
      retry={() => {
        void listQuery.refetch()
      }}
      retrying={listQuery.isFetching} />
  {:else if listQuery.isPending}
    <div class="flex flex-col gap-2" aria-busy="true" aria-label={m.observation_loading_platform_errors()}>
      <Skeleton class="h-10 w-full" />
      <Skeleton class="h-10 w-full" />
      <Skeleton class="h-10 w-full" />
    </div>
  {:else if !visibleItems.length}
    <div class="flex flex-1 items-center justify-center">
      <Empty.Root>
        <Empty.Header>
          <Empty.Title>{m.observation_no_platform_errors()}</Empty.Title>
          <Empty.Description>{m.observation_no_platform_errors_description()}</Empty.Description>
        </Empty.Header>
      </Empty.Root>
    </div>
  {:else}
    <div class="platform-error-table">
      <div class="desktop-table">
        <DataTable
          data={visibleItems}
          {columns}
          {labels}
          loading={listQuery.isFetching && visibleItems.length === 0}
          ariaLabel={m.observation_platform_errors()}
          getRowId={(row: PlatformErrorSummary) => row.id}
          class="isolate flex-1"
          workbench
          stickyHeader
          selectionMode="single"
          selectOnRowClick={false}
          onRowSelect={(row: DataTableRow<PlatformErrorSummary>) => selectRow(row.original)}
          onRowClick={({ row }: DataTableRowPointerEvent<PlatformErrorSummary>) => selectRow(row.original)} />
      </div>
      <!-- 窄工作区：先操作域与时间，再展示错误摘要与主体／大小事实。 -->
      <ul
        class="mobile-list"
        aria-label={m.observation_platform_errors()}
        aria-busy={(listQuery.isFetching && visibleItems.length === 0) || undefined}>
        {#each visibleItems as row (row.id)}
          <!-- 行本身只响应指针；键盘用户通过行内时间按钮打开详情，避免在按钮内嵌套按钮。 -->
          <!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions -->
          <li class="platform-error-row" onclick={() => selectRow(row)}>
            <div class="row-head">
              {@render domainCell(row)}
              <div class="row-head-meta">
                {#if row.http_status}
                  <Badge variant="destructive" class="font-technical text-xs">{row.http_status}</Badge>
                {/if}
                {@render pinnedTimeCell(row)}
              </div>
            </div>
            <p class="row-summary">{summaryLabel(row)}</p>
            <dl class="row-facts">
              <dt>{m.observation_platform_error_subject()}</dt>
              <dd class="font-technical">{subjectLabel(row)}</dd>
              {#if row.error_code}
                <dt>{m.observation_platform_error_summary()}</dt>
                <dd class="font-technical">{row.error_code}</dd>
              {/if}
              <dt>{m.observation_platform_error_size()}</dt>
              <dd class="font-technical tabular-nums">{formatBytes(row.bytes_written)}</dd>
            </dl>
          </li>
        {/each}
      </ul>
      <ObservationErrorFooter
        items={visibleItems}
        active={active && visible && !listQuery.isFetching}
        failed={appendFailed}
        total={results.total}
        hasMore={nextCursor != null}
        loading={!!pageRequest}
        onloadmore={() => void loadMore()} />
    </div>
  {/if}
</div>

{#if selectedOpId}
  <ObservationInspectorFrame {...inspectorLayout} selection={`platform:${selectedOpId}`} onclose={closeDetail}>
    <header class="flex items-center justify-between gap-3 border-b p-4">
      <h2 class="font-structural text-lg font-semibold">
        {detailQuery.data ? platformErrorDomainLabel(detailQuery.data.summary.domain) : m.observation_platform_errors()}
      </h2>
      <Button variant="ghost" size="icon" aria-label={m.common_close()} onclick={closeDetail}><XIcon /></Button>
    </header>
    <div class="flex min-h-0 flex-1 flex-col gap-4 overflow-y-auto p-4 [overflow-wrap:anywhere]">
      {#if detailQuery.isPending}
        <div class="flex flex-col gap-3" aria-busy="true">
          <Skeleton class="h-6 w-48" />
          <Skeleton class="h-24 w-full" />
          <Skeleton class="h-32 w-full" />
        </div>
      {:else if detailQuery.error}
        <RequestFailure
          title={m.observation_platform_errors()}
          message={localizeBackendErrorMessage(detailQuery.error)}
          retry={() => {
            void detailQuery.refetch()
          }}
          retrying={detailQuery.isFetching} />
      {:else if detailQuery.data}
        {@const detail = detailQuery.data}
        <div class="flex flex-wrap items-start justify-between gap-3">
          <p>
            {detail.summary.message ?? detail.summary.error_code ?? detail.summary.id}
          </p>
          <Button
            variant="outline"
            size="sm"
            disabled={downloading}
            aria-busy={downloading}
            onclick={() => {
              void downloadBundle(detail.summary.id)
            }}>
            {#if downloading}<Spinner class="size-3.5" />{:else}<DownloadIcon class="size-3.5" />{/if}
            {m.observation_platform_error_download_bundle()}
          </Button>
        </div>

        <dl class="grid grid-cols-2 gap-x-4 gap-y-2 rounded-md border border-border p-3 text-xs">
          <div>
            <dt class="text-muted-foreground">{m.observation_platform_error_op_id()}</dt>
            <dd><TechnicalValue value={detail.summary.id} copyable /></dd>
          </div>
          <div>
            <dt class="text-muted-foreground">{m.observation_platform_error_pinned_at()}</dt>
            <dd class="font-technical tabular-nums">{formatLogTime(detail.summary.pinned_at)}</dd>
          </div>
          <div>
            <dt class="text-muted-foreground">{m.observation_platform_error_subject()}</dt>
            <dd class="font-technical">{detail.summary.subject_name ?? detail.summary.subject_id ?? '—'}</dd>
          </div>
          <div>
            <dt class="text-muted-foreground">{m.observation_platform_error_size()}</dt>
            <dd class="font-technical tabular-nums">{formatBytes(detail.summary.bytes_written)}</dd>
          </div>
          {#if detail.summary.error_fingerprint}
            <div class="col-span-2">
              <dt class="text-muted-foreground">{m.observation_platform_error_fingerprint()}</dt>
              <dd><TechnicalValue value={detail.summary.error_fingerprint} copyable /></dd>
            </div>
          {/if}
        </dl>

        {#if detail.error_chain.length}
          <section class="space-y-2">
            <h3 class="text-xs font-medium text-muted-foreground">{m.observation_platform_error_chain()}</h3>
            <ol class="space-y-2">
              {#each detail.error_chain as cause, index (index)}
                <li class="rounded-md border border-border bg-muted/20 p-2.5 text-xs">
                  <div class="flex flex-wrap items-center gap-1.5">
                    <Badge size="compact" variant="outline" class="font-technical">
                      {cause.layer}/{cause.component}
                    </Badge>
                    <span class="font-technical font-medium">{cause.code}</span>
                    {#if cause.http_status}
                      <Badge size="compact" variant="destructive" class="font-technical">{cause.http_status}</Badge>
                    {/if}
                  </div>
                  <p class="mt-1.5 whitespace-pre-wrap break-words font-technical text-[11px] text-foreground/90">
                    {cause.message}
                  </p>
                </li>
              {/each}
            </ol>
          </section>
        {/if}

        {#if detail.checkpoints.length}
          {@const prefixDiagnosticsList = extractPrefixDiagnosticsList(detail.checkpoints)}
          {#if prefixDiagnosticsList.length}
            <section class="flex flex-col gap-3">
              <div class="flex justify-end"><DiagnosticModeSwitch /></div>
              {#each prefixDiagnosticsList as diag, idx (`${detail.summary.id}:${idx}:${diag.controls_hash_prefix}:${diag.trajectory_epoch}`)}
                <PrefixDiagnosticsPanel
                  mode={$diagnosticMode}
                  diagnostics={diag}
                  attemptLabel={prefixDiagnosticsList.length > 1
                    ? m.observation_prefix_diagnostics_attempt_label({ index: idx + 1 })
                    : undefined} />
              {/each}
            </section>
          {/if}
          <section class="space-y-2">
            <h3 class="text-xs font-medium text-muted-foreground">{m.observation_platform_error_checkpoints()}</h3>
            <pre
              class="max-h-48 overflow-auto rounded-md border border-border bg-muted/20 p-2.5 font-technical text-[11px]">{JSON.stringify(
                detail.checkpoints,
                null,
                2,
              )}</pre>
          </section>
        {/if}

        <section class="space-y-2">
          <h3 class="text-xs font-medium text-muted-foreground">{m.observation_platform_error_runtime()}</h3>
          <pre
            class="overflow-x-auto rounded-md border border-border bg-muted/20 p-2.5 font-technical text-[11px]">{JSON.stringify(
              detail.runtime_snapshot,
              null,
              2,
            )}</pre>
        </section>

        {#if detail.tracing_window.length}
          <section class="space-y-2">
            <h3 class="text-xs font-medium text-muted-foreground">{m.observation_platform_error_logs()}</h3>
            <div
              class="max-h-60 overflow-auto rounded-md border border-border bg-muted/20 p-2 font-technical text-[11px]">
              {#each detail.tracing_window as entry, index (index)}
                <div class="py-0.5">
                  <span class="text-muted-foreground">{formatLogTime(entry.timestamp_ms)}</span>
                  <span class="mx-1 font-medium">{entry.level}</span>
                  <span class="text-muted-foreground">{entry.target}</span>
                  <span class="ml-1">{entry.message}</span>
                </div>
              {/each}
            </div>
          </section>
        {/if}
      {/if}
    </div>
  </ObservationInspectorFrame>
{/if}

<style>
.platform-error-table {
  container: failure-results / inline-size;
  display: flex;
  flex: 1;
  flex-direction: column;
  min-height: 0;
  overflow: hidden;
}
.desktop-table {
  display: flex;
  flex: 1;
  flex-direction: column;
  min-height: 0;
}
.mobile-list {
  display: none;
  min-height: 0;
  flex: 1;
  list-style: none;
  margin: 0;
  padding: 0;
  overflow-y: auto;
  border-radius: var(--radius-lg);
}
.platform-error-row {
  display: flex;
  min-width: 0;
  flex-direction: column;
  gap: 0.35rem;
  border-bottom: 1px solid var(--border);
  padding: 0.85rem 0.75rem;
  cursor: pointer;
}
.platform-error-row:hover,
.platform-error-row:focus-within {
  background: color-mix(in oklab, var(--muted) 45%, var(--background));
}
.platform-error-row:focus-within {
  outline: 2px solid var(--ring);
  outline-offset: -2px;
}
.row-head {
  display: flex;
  min-width: 0;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 0.25rem 0.75rem;
}
.row-head-meta {
  display: flex;
  flex: 1 1 auto;
  min-width: 0;
  flex-wrap: wrap;
  align-items: center;
  justify-content: flex-end;
  gap: 0.4rem;
  margin-inline-start: auto;
}
.row-head :global(button) {
  flex: none;
  font-family: var(--font-technical);
  font-size: 0.75rem;
  font-variant-numeric: tabular-nums;
  color: var(--muted-foreground);
}
.row-summary {
  font-size: 0.8125rem;
  overflow-wrap: anywhere;
}
.row-facts {
  display: grid;
  grid-template-columns: max-content minmax(0, 1fr);
  gap: 0.15rem 0.75rem;
  margin: 0;
  font-size: 0.75rem;
}
.row-facts dt {
  color: var(--muted-foreground);
}
.row-facts dd {
  min-width: 0;
  overflow-wrap: anywhere;
}
/* 按所在工作区宽度切换，与 client-error-table / route-mobile-list 断点一致。 */
@container failure-results (max-width: 52rem) {
  .desktop-table {
    display: none;
  }
  .mobile-list {
    display: block;
  }
}
</style>
