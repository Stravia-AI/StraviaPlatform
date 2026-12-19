<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import UsageCount from './usage-count.svelte'

let { tokens }: { tokens: number | null | undefined } = $props()
</script>

<span class="flex min-w-0 flex-wrap gap-x-4 gap-y-1 text-muted-foreground tabular-nums">
  <span class="whitespace-nowrap">
    {m.stats_activity_token()} <strong class="font-medium text-foreground"><UsageCount value={tokens} /></strong>
  </span>
</span>
