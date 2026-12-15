<script lang="ts" generics="T">
import type { Snippet } from 'svelte'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import * as m from '#lib/paraglide/messages.js'
import RequestFailure from './request-failure.svelte'
import { Button } from './ui/button/index.js'
import { Skeleton } from './ui/skeleton/index.js'

let {
  title,
  query,
  rows,
  rowKey,
  children,
  empty,
  summary,
  limit = 5,
}: {
  title: string
  query: { error: unknown; isPending: boolean; isFetching: boolean; refetch: () => unknown }
  rows: readonly T[]
  rowKey: (row: T) => string
  children: Snippet<[T, number]>
  empty: string
  summary?: string
  limit?: number
} = $props()
let expanded = $state(false)
const visible = $derived(!expanded && rows.length > limit ? rows.slice(0, limit) : rows)
</script>

<section class="route-section" aria-label={title}>
  <div class="mb-2 flex flex-wrap items-center justify-between gap-x-3 gap-y-1">
    <h2 class="route-section-title">{title}</h2>
    {#if !query.error && !query.isPending && rows.length}
      <div class="flex flex-wrap items-center gap-2 text-xs text-muted-foreground tabular-nums">
        {#if rows.length > limit}
          {#if !expanded}{m.stats_top_range({ count: limit, total: rows.length })}{/if}
          <Button
            size="xs"
            variant="link"
            class="px-0"
            aria-expanded={expanded}
            aria-label={expanded ? undefined : m.stats_view_all({ total: rows.length })}
            onclick={() => (expanded = !expanded)}>
            {expanded ? m.stats_show_top({ count: limit }) : m.overview_view_all()}
          </Button>
        {:else}
          {summary ?? m.resource_count({ total: rows.length })}
        {/if}
      </div>
    {/if}
  </div>
  {#if query.error}
    <RequestFailure
      title={m.common_unavailable()}
      message={localizeBackendErrorMessage(query.error)}
      retry={() => query.refetch()}
      retrying={query.isFetching} />
  {:else if query.isPending}
    <Skeleton class="h-16" />
  {:else if rows.length}
    <ul class="divide-y border-t text-sm">
      {#each visible as row, i (rowKey(row))}
        <li>{@render children(row, i)}</li>
      {/each}
    </ul>
  {:else}
    <p class="text-sm text-muted-foreground">{empty}</p>
  {/if}
</section>
