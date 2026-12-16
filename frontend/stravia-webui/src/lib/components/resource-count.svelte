<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import type { ResourceSearch } from '#lib/resource-search.svelte.js'
import { cn } from '#lib/utils.js'

let { search, class: className }: { search: ResourceSearch; class?: string } = $props()
</script>

<span role="status" class={cn('text-xs text-muted-foreground tabular-nums', className)}>
  {search.active
    ? m.resource_matches({ count: search.rows.length, total: search.total })
    : m.resource_count({ total: search.total })}
</span>
