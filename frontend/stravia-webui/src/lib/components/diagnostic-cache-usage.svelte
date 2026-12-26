<script lang="ts">
import { formatPercent } from '#lib/format.js'
import { diagnosticCacheRatio } from '#lib/observation-prefix-diagnostics.js'
import * as m from '#lib/paraglide/messages.js'
import type { ConfirmedUsage } from '#lib/types/observation.js'
import UsageCount from './usage-count.svelte'

let { usage }: { usage: ConfirmedUsage } = $props()
const ratio = $derived(diagnosticCacheRatio(usage))
const counts = $derived([
  [m.observation_usage_cache_read(), usage.cache_read_tokens],
  [m.observation_usage_cache_write(), usage.cache_write_tokens],
] as const)
</script>

<dl class="flex flex-wrap gap-x-4 gap-y-1.5 text-xs tabular-nums" data-prefix-layer="cache">
  {#each counts as [label, value] (label)}
    <div class="flex items-center gap-1.5">
      <dt class="text-muted-foreground">{label}</dt>
      <dd><UsageCount {value} /></dd>
    </div>
  {/each}
  {#if ratio !== null}
    <div class="flex items-center gap-1.5">
      <dt class="text-muted-foreground">{m.observation_diag_rate()}</dt>
      <dd class="font-technical">{formatPercent(ratio)}</dd>
    </div>
  {/if}
</dl>
