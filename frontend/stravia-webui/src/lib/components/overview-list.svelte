<script lang="ts" generics="T">
import type { Snippet } from 'svelte'
import { resolve } from '$app/paths'
import ArrowUpRightIcon from '@lucide/svelte/icons/arrow-up-right'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import * as m from '#lib/paraglide/messages.js'
import RequestFailure from './request-failure.svelte'
import { Button } from './ui/button/index.js'
import * as Item from './ui/item/index.js'
import * as Table from './ui/table/index.js'
import { Skeleton } from './ui/skeleton/index.js'

let {
  title,
  query,
  rows,
  rowKey,
  columns,
  children,
  empty,
  summary,
  moreHref,
  limit = 5,
}: {
  title: string
  query: { error: unknown; isPending: boolean; isFetching: boolean; refetch: () => unknown }
  rows: readonly T[]
  rowKey: (row: T) => string
  /** 提供表头时，children 渲染对应单元格，主链接负责整行导航。 */
  columns?: Snippet
  children: Snippet<[T]>
  empty: string
  summary?: string
  /** 有独立列表页时，标题栏直接导航，不在概览内展开。 */
  moreHref?: string
  limit?: number
} = $props()
let expanded = $state(false)
const visible = $derived(!expanded && rows.length > limit ? rows.slice(0, limit) : rows)
</script>

<section class="route-section" aria-label={title}>
  <Item.Root class="mb-2 justify-between gap-x-3 gap-y-1 border-0 p-0">
    <h2 class="route-section-title min-w-0 wrap-anywhere">{title}</h2>
    {#if moreHref}
      <a class="overview-link me-1 inline-flex items-center gap-1 text-xs text-primary" href={resolve(moreHref)}>
        {m.overview_view_more()}<ArrowUpRightIcon class="size-3.5" />
      </a>
    {:else if !query.error && !query.isPending && rows.length}
      <Item.Actions class="flex-wrap text-xs text-muted-foreground tabular-nums">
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
      </Item.Actions>
    {/if}
  </Item.Root>
  {#if query.error}
    <RequestFailure
      title={m.common_unavailable()}
      message={localizeBackendErrorMessage(query.error)}
      retry={() => query.refetch()}
      retrying={query.isFetching} />
  {:else if query.isPending}
    <Skeleton class="h-16" />
  {:else if rows.length && columns}
    <Table.Root class="overview-table" aria-label={title}>
      <Table.Header>
        <Table.Row>{@render columns()}</Table.Row>
      </Table.Header>
      <Table.Body>
        {#each visible as row (rowKey(row))}
          <Table.Row class="relative isolate">{@render children(row)}</Table.Row>
        {/each}
      </Table.Body>
    </Table.Root>
  {:else if rows.length}
    <ul class="text-sm">
      {#each visible as row (rowKey(row))}
        <li>{@render children(row)}</li>
      {/each}
    </ul>
  {:else}
    <p class="text-sm text-muted-foreground">{empty}</p>
  {/if}
</section>
