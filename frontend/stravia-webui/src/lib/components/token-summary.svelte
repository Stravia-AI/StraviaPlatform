<script lang="ts">
import type { TokenUsage } from '#lib/stats-chart.js'
import { tokenMetrics } from './token-activity-shared.js'

let { usage }: { usage: TokenUsage } = $props()
</script>

<span class="flex min-w-0 flex-wrap gap-x-4 gap-y-1 text-muted-foreground tabular-nums">
  {#each tokenMetrics(usage) as metric (metric.label)}
    <span class="whitespace-nowrap">
      {metric.label} <strong class="font-medium text-foreground">{metric.value}</strong>
    </span>
  {/each}
</span>
