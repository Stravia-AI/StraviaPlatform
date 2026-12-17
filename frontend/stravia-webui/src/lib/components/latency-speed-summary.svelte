<script lang="ts">
import CircleHelpIcon from '@lucide/svelte/icons/circle-help'

import * as m from '#lib/paraglide/messages.js'
import { formatNumber } from '#lib/format.js'
import type { StatsOverview } from '#lib/types.js'
import * as Tooltip from '#lib/components/ui/tooltip/index.js'

let { overview }: { overview?: Pick<StatsOverview, 'avg_first_token_ms' | 'avg_output_tps'> } = $props()
const hintId = $props.id()
let open = $state(false)
const firstToken = $derived(overview?.avg_first_token_ms)
const outputTps = $derived(overview?.avg_output_tps)
</script>

<div class="flex min-w-0 items-center gap-1">
  <dl class="grid grid-cols-[minmax(0,auto)_auto] gap-x-2 gap-y-0.5 text-sm tabular-nums">
    <dt class="flex items-center gap-2 text-muted-foreground">
      <span class="w-4 shrink-0 border-t-2 border-chart-2" aria-hidden="true"></span>
      {m.stats_first_token_latency()}
    </dt>
    <dd class="font-technical text-right font-medium whitespace-nowrap">
      {firstToken == null ? '—' : `${formatNumber(firstToken / 1000)} s`}
    </dd>
    <dt class="flex items-center gap-2 text-muted-foreground">
      <span class="w-4 shrink-0 border-t-2 border-dashed border-chart-1" aria-hidden="true"></span>
      {m.stats_tps()}
    </dt>
    <dd class="font-technical text-right font-medium whitespace-nowrap">
      {outputTps == null ? '—' : `${formatNumber(outputTps)} tok/s`}
    </dd>
  </dl>
  <Tooltip.Root bind:open delayDuration={0} disableCloseOnTriggerClick>
    <Tooltip.Trigger
      type="button"
      class="inline-flex shrink-0 items-center justify-center rounded-md text-muted-foreground hover:text-foreground"
      aria-label={m.stats_latency_speed_help()}
      aria-describedby={hintId}
      onclick={() => (open = true)}>
      <CircleHelpIcon class="size-4" />
    </Tooltip.Trigger>
    <Tooltip.Content id={hintId} role="tooltip" class="max-w-[min(20rem,calc(100vw-2rem))] text-pretty">
      {m.stats_latency_speed_definition()}
    </Tooltip.Content>
  </Tooltip.Root>
</div>
