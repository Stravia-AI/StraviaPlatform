<script lang="ts">
import { untrack } from 'svelte'
import type { ObservationInspectorLayout } from '#lib/observation-workspace.svelte.js'
import * as m from '#lib/paraglide/messages.js'
import { createQuery } from '@tanstack/svelte-query'
import { renderSnippet } from '@tanstack/svelte-table'
import DownloadIcon from '@lucide/svelte/icons/download'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import XIcon from '@lucide/svelte/icons/x'
import { toast } from 'svelte-sonner'

import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { getDataTableLabels } from '#lib/data-table-labels.js'
import { formatBytes, formatLogTime } from '#lib/format.js'
import { navigateToBundle } from '#lib/observation-stream.js'
import type { PlatformErrorSummary } from '#lib/types.js'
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
import * as Select from '#lib/components/ui/select/index.js'
import ObservationInspectorFrame from '#lib/components/observation-inspector-frame.svelte'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

const DOMAINS = [
  'all',
  'oauth_refresh',
  'oauth_session',
  'provider_connection_check',
  'provider_model_sync',
  'provider_allowance',
  'plugin_lifecycle',
  'mcp',
  'process_crash',
] as const

function domainLabel(domain: string): string {
  switch (domain) {
    case 'all':
      return m.observation_platform_error_domain_all()
    case 'oauth_refresh':
      return m.observation_platform_error_domain_oauth_refresh()
    case 'oauth_session':
      return m.observation_platform_error_domain_oauth_session()
    case 'provider_connection_check':
      return m.observation_platform_error_domain_provider_connection_check()
    case 'provider_model_sync':
      return m.observation_platform_error_domain_provider_model_sync()
    case 'provider_allowance':
      return m.observation_platform_error_domain_provider_allowance()
    case 'plugin_lifecycle':
      return m.observation_platform_error_domain_plugin_lifecycle()
    case 'mcp':
    case 'mcp_builtin':
      return m.observation_platform_error_domain_mcp()
    case 'process_crash':
      return m.observation_platform_error_domain_process_crash()
    default:
      return domain
  }
}

let {
  initialOpId = null,
  initialDomain = null,
  initialSubjectId = null,
  startAt,
  endAt,
  live = false,
  durationMs,
  active = true,
  inspectorLayout,
}: {
  inspectorLayout: ObservationInspectorLayout
  initialOpId?: string | null
  initialDomain?: string | null
  initialSubjectId?: string | null
  startAt?: number
  endAt?: number
  live?: boolean
  durationMs?: number
  active?: boolean
} = $props()

let domainFilter = $derived<string>(
  initialDomain && DOMAINS.includes(initialDomain as (typeof DOMAINS)[number]) ? initialDomain : 'all',
)
let subjectFilter = $derived<string | null>(initialSubjectId ?? null)
let extraPage = $state<{ scopeKey: string; items: PlatformErrorSummary[]; nextCursor: string | null } | null>(null)
let loadingMore = $state(false)
let selectedOpId = $state<string | null>(null)
let downloading = $state(false)

$effect(() => {
  if (initialOpId) selectedOpId = initialOpId
})

function closeDetail(): void {
  selectedOpId = null
}

// 实时模式下窗口每 1s 随页面时钟滑动，queryKey 按窗口模式与时长稳定，避免每秒重建查询闪现骨架屏；
// 查询实际执行时再读取当前边界，且实时窗口不传上界 end_at。
const listQueryKey = $derived(
  live
    ? (['platform-errors', domainFilter, subjectFilter, 'live', durationMs ?? null] as const)
    : (['platform-errors', domainFilter, subjectFilter, 'fixed', startAt ?? null, endAt ?? null] as const),
)
const listScopeKey = $derived(listQueryKey.join('\0'))
let previousScope: string | undefined
$effect(() => {
  if (!active || (previousScope && previousScope !== listScopeKey)) closeDetail()
  previousScope = listScopeKey
})

function currentWindowBounds(): { start_at?: number; end_at?: number } {
  return live ? { start_at: startAt } : { start_at: startAt, end_at: endAt }
}

const listQuery = createQuery(() => {
  const queryKey = listQueryKey
  return {
    queryKey,
    enabled: active,
    staleTime: 0,
    queryFn: async ({ queryKey: key }) => {
      const [, domain, subject] = key
      const page = await admin.observations.platformErrors({
        domain: domain === 'all' ? undefined : domain,
        subject_id: subject ?? undefined,
        ...currentWindowBounds(),
        limit: 100,
      })
      if (extraPage?.scopeKey === key.join('\0')) {
        extraPage = null
      }
      return page
    },
  }
})

const visibleItems = $derived.by(() => {
  const base = listQuery.data?.items ?? []
  if (!extraPage || extraPage.scopeKey !== listScopeKey || extraPage.items.length === 0) return base
  const seen = new Set(base.map((item) => item.id))
  return [...base, ...extraPage.items.filter((item) => !seen.has(item.id))]
})

const nextCursor = $derived(
  extraPage?.scopeKey === listScopeKey ? extraPage.nextCursor : (listQuery.data?.next_cursor ?? null),
)

// 实时窗口滑动使已展示条目滑出左边界时，静默重查一次以移除过期条目（保留当前列表，不闪骨架屏）。
$effect(() => {
  if (!active || !live || startAt === undefined) return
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
  if (loadingMore || !nextCursor) return
  const scopeKey = listScopeKey
  const cursor = nextCursor
  loadingMore = true
  try {
    const page = await admin.observations.platformErrors({
      domain: domainFilter === 'all' ? undefined : domainFilter,
      subject_id: subjectFilter ?? undefined,
      ...currentWindowBounds(),
      cursor,
      limit: 100,
    })
    if (scopeKey !== listScopeKey) return
    const previous = extraPage?.scopeKey === scopeKey ? extraPage.items : []
    extraPage = { scopeKey, items: [...previous, ...page.items], nextCursor: page.next_cursor ?? null }
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    loadingMore = false
  }
}

const detailQuery = createQuery(() => ({
  queryKey: ['platform-error-detail', selectedOpId],
  queryFn: ({ queryKey }) => admin.observations.platformError(queryKey[1]!),
  enabled: selectedOpId !== null,
}))

async function downloadBundle(opId: string): Promise<void> {
  if (downloading) return
  downloading = true
  try {
    const ticket = await admin.observations.issueBundleTicket('platform_op', opId)
    await navigateToBundle(ticket)
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    downloading = false
  }
}

function selectRow(row: PlatformErrorSummary): void {
  selectedOpId = row.id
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
  <Badge variant="outline" class="text-xs">{domainLabel(row.domain)}</Badge>
{/snippet}

{#snippet summaryCell(row: PlatformErrorSummary)}
  <div class="flex min-w-0 items-center gap-1.5">
    {#if row.http_status}
      <Badge variant="destructive" class="shrink-0 font-technical text-xs">{row.http_status}</Badge>
    {/if}
    {#if row.error_code}
      <span class="shrink-0 font-technical text-xs text-muted-foreground">{row.error_code}</span>
    {/if}
    <span class="truncate" title={row.message ?? row.error_code ?? undefined}>{row.message ?? '—'}</span>
  </div>
{/snippet}

<div class="flex h-full min-h-0 min-w-0 flex-1 flex-col gap-3 py-3">
  <div class="flex flex-wrap items-center justify-between gap-2">
    <div class="flex flex-wrap items-center gap-2">
      <Select.Root
        type="single"
        value={domainFilter}
        onValueChange={(value: string) => {
          domainFilter = value || 'all'
        }}>
        <Select.Trigger class="h-8 w-52 text-xs">
          {domainLabel(domainFilter)}
        </Select.Trigger>
        <Select.Content portalProps={{ to: inspectorLayout.portalTarget }}>
          <Select.Group>
            {#each DOMAINS as domain (domain)}
              <Select.Item value={domain}>
                {domainLabel(domain)}
              </Select.Item>
            {/each}
          </Select.Group>
        </Select.Content>
      </Select.Root>
      {#if subjectFilter}
        <Badge variant="secondary" class="gap-1 font-technical text-xs">
          <span>{m.observation_platform_error_subject_filter({ subject: subjectFilter })}</span>
          <button
            type="button"
            class="rounded-sm p-0.5 hover:bg-muted focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            aria-label={m.observation_platform_error_clear_subject_filter()}
            onclick={() => {
              subjectFilter = null
            }}>
            <XIcon class="size-3" />
          </button>
        </Badge>
      {/if}
    </div>
    <Button
      variant="ghost"
      size="icon-sm"
      aria-label={m.observation_platform_error_refresh()}
      disabled={listQuery.isFetching}
      onclick={() => {
        void listQuery.refetch()
      }}>
      <RefreshCwIcon class={['size-3.5', listQuery.isFetching && 'animate-spin']} />
    </Button>
  </div>

  {#if listQuery.error}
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
      {#if nextCursor}
        <div class="flex shrink-0 justify-center border-t border-border py-3">
          <Button
            variant="outline"
            size="sm"
            disabled={loadingMore}
            aria-busy={loadingMore}
            onclick={() => void loadMore()}>
            {#if loadingMore}<Spinner class="size-3.5" />{/if}
            {m.observation_platform_error_load_more()}
          </Button>
        </div>
      {/if}
    </div>
  {/if}
</div>

{#if selectedOpId}
  <ObservationInspectorFrame {...inspectorLayout} selection={`platform:${selectedOpId}`} onclose={closeDetail}>
    <header class="flex items-center justify-between gap-3 border-b p-4">
      <h2 class="font-structural text-lg font-semibold">
        {detailQuery.data ? domainLabel(detailQuery.data.summary.domain) : m.observation_platform_errors()}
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
                    <Badge variant="outline" class="font-technical text-[11px]">{cause.layer}/{cause.component}</Badge>
                    <span class="font-technical font-medium">{cause.code}</span>
                    {#if cause.http_status}
                      <Badge variant="destructive" class="font-technical text-[11px]">{cause.http_status}</Badge>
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
.platform-error-row:focus-visible {
  background: color-mix(in oklab, var(--muted) 45%, var(--background));
}
.platform-error-row:focus-visible {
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
