<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { createQuery } from '@tanstack/svelte-query'
import DownloadIcon from '@lucide/svelte/icons/download'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import XIcon from '@lucide/svelte/icons/x'
import { toast } from 'svelte-sonner'

import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { formatBytes, formatLogTime } from '#lib/format.js'
import { navigateToBundle } from '#lib/observation-stream.js'
import type { PlatformErrorSummary } from '#lib/types.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Empty from '#lib/components/ui/empty/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import * as Sheet from '#lib/components/ui/sheet/index.js'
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
}: {
  initialOpId?: string | null
  initialDomain?: string | null
  initialSubjectId?: string | null
  startAt?: number
  endAt?: number
} = $props()

let domainFilter = $state<string>('all')
let subjectFilter = $derived<string | null>(initialSubjectId ?? null)
let extraItems = $state<PlatformErrorSummary[]>([])
let extraNextCursor = $state<string | null | undefined>(undefined)
let loadingMore = $state(false)
let selectedOpId = $state<string | null>(null)
let downloading = $state(false)

$effect(() => {
  if (initialDomain && DOMAINS.includes(initialDomain as (typeof DOMAINS)[number])) {
    domainFilter = initialDomain
  }
})

$effect(() => {
  if (initialOpId) {
    selectedOpId = initialOpId
  }
})

const listQuery = createQuery(() => ({
  queryKey: ['platform-errors', domainFilter, subjectFilter, startAt, endAt],
  queryFn: () => {
    extraItems = []
    extraNextCursor = undefined
    return admin.observations.platformErrors({
      domain: domainFilter === 'all' ? undefined : domainFilter,
      subject_id: subjectFilter ?? undefined,
      start_at: startAt,
      end_at: endAt,
      limit: 100,
    })
  },
}))

const visibleItems = $derived.by(() => {
  const base = listQuery.data?.items ?? []
  if (extraItems.length === 0) return base
  const seen = new Set(base.map((item) => item.id))
  return [...base, ...extraItems.filter((item) => !seen.has(item.id))]
})

const nextCursor = $derived(extraNextCursor !== undefined ? extraNextCursor : (listQuery.data?.next_cursor ?? null))

async function loadMore(): Promise<void> {
  if (loadingMore || !nextCursor) return
  loadingMore = true
  try {
    const page = await admin.observations.platformErrors({
      domain: domainFilter === 'all' ? undefined : domainFilter,
      subject_id: subjectFilter ?? undefined,
      start_at: startAt,
      end_at: endAt,
      cursor: nextCursor,
      limit: 100,
    })
    extraItems = [...extraItems, ...page.items]
    extraNextCursor = page.next_cursor ?? null
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    loadingMore = false
  }
}

const detailQuery = createQuery(() => ({
  queryKey: ['platform-error-detail', selectedOpId],
  queryFn: () => admin.observations.platformError(selectedOpId!),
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
</script>

<div class="flex h-full flex-col gap-3 p-4">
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
        <Select.Content>
          {#each DOMAINS as domain (domain)}
            <Select.Item value={domain}>
              {domainLabel(domain)}
            </Select.Item>
          {/each}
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
    <div class="flex-1 overflow-auto">
      <table class="w-full border-collapse text-left text-xs" aria-label={m.observation_platform_errors()}>
        <thead class="sticky top-0 border-b border-border bg-background text-muted-foreground">
          <tr>
            <th class="px-3 py-2 font-medium">{m.observation_platform_error_pinned_at()}</th>
            <th class="px-3 py-2 font-medium">{m.observation_platform_error_domain()}</th>
            <th class="px-3 py-2 font-medium">{m.observation_platform_error_subject()}</th>
            <th class="px-3 py-2 font-medium">{m.observation_platform_error_summary()}</th>
          </tr>
        </thead>
        <tbody class="divide-y divide-border">
          {#each visibleItems as row (row.id)}
            <tr class="hover:bg-muted/40">
              <td class="whitespace-nowrap px-3 py-2 font-technical tabular-nums text-muted-foreground">
                {formatLogTime(row.pinned_at)}
              </td>
              <td class="whitespace-nowrap px-3 py-2">
                <Badge variant="outline" class="text-xs">{domainLabel(row.domain)}</Badge>
              </td>
              <td class="whitespace-nowrap px-3 py-2 font-technical">
                {row.subject_name ?? row.subject_id ?? '—'}
              </td>
              <td class="max-w-0 truncate px-3 py-2">
                <button
                  type="button"
                  class="flex w-full items-center gap-1.5 truncate text-left hover:underline focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                  onclick={() => selectRow(row)}>
                  {#if row.http_status}
                    <Badge variant="destructive" class="font-technical text-xs">{row.http_status}</Badge>
                  {/if}
                  {#if row.error_code}
                    <span class="font-technical text-muted-foreground">{row.error_code}</span>
                  {/if}
                  <span class="truncate">{row.message ?? '—'}</span>
                </button>
              </td>
            </tr>
          {/each}
        </tbody>
      </table>
      {#if nextCursor}
        <div class="flex justify-center py-3">
          <Button variant="outline" size="sm" disabled={loadingMore} aria-busy={loadingMore} onclick={() => void loadMore()}>
            {#if loadingMore}<Spinner class="size-3.5" />{/if}
            {m.observation_platform_error_load_more()}
          </Button>
        </div>
      {/if}
    </div>
  {/if}
</div>

<Sheet.Root
  open={selectedOpId !== null}
  onOpenChange={(open) => {
    if (!open) selectedOpId = null
  }}>
  <Sheet.Content class="flex w-full max-w-[40rem] flex-col gap-4 overflow-y-auto p-6">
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
      <Sheet.Header>
        <div class="flex items-start justify-between gap-3">
          <div>
            <Sheet.Title class="text-base">{domainLabel(detail.summary.domain)}</Sheet.Title>
            <Sheet.Description class="mt-1">
              {detail.summary.message ?? detail.summary.error_code ?? detail.summary.id}
            </Sheet.Description>
          </div>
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
      </Sheet.Header>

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
          <pre class="max-h-48 overflow-auto rounded-md border border-border bg-muted/20 p-2.5 font-technical text-[11px]">{JSON.stringify(detail.checkpoints, null, 2)}</pre>
        </section>
      {/if}

      <section class="space-y-2">
        <h3 class="text-xs font-medium text-muted-foreground">{m.observation_platform_error_runtime()}</h3>
        <pre class="overflow-x-auto rounded-md border border-border bg-muted/20 p-2.5 font-technical text-[11px]">{JSON.stringify(detail.runtime_snapshot, null, 2)}</pre>
      </section>

      {#if detail.tracing_window.length}
        <section class="space-y-2">
          <h3 class="text-xs font-medium text-muted-foreground">{m.observation_platform_error_logs()}</h3>
          <div class="max-h-60 overflow-auto rounded-md border border-border bg-muted/20 p-2 font-technical text-[11px]">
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
  </Sheet.Content>
</Sheet.Root>
