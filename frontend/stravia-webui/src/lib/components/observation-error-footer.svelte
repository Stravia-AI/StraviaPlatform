<script lang="ts">
import { Button } from '#lib/components/ui/button/index.js'
import { formatNumber } from '#lib/format.js'
import * as m from '#lib/paraglide/messages.js'

let {
  loaded,
  total,
  hasMore,
  loading,
  onloadmore,
}: { loaded: number; total: number; hasMore: boolean; loading: boolean; onloadmore: () => void } = $props()
</script>

{#if total > 0}
  <div class="flex shrink-0 flex-wrap items-center justify-center gap-2 border-t px-3 py-2">
    <span role="status" class="text-xs text-muted-foreground tabular-nums">
      {hasMore
        ? m.observation_showing_count({ loaded: formatNumber(loaded), total: formatNumber(total) })
        : m.observation_all_shown({ total: formatNumber(total) })}
    </span>
    {#if hasMore}
      <Button variant="outline" disabled={loading} aria-busy={loading} onclick={onloadmore}>
        {loading ? m.observation_loading_more() : m.observation_load_more()}
      </Button>
    {/if}
  </div>
{/if}
