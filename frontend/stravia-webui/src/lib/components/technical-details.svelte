<script lang="ts">
import * as m from '#lib/paraglide/messages.js'

let { summary, detail }: { summary: string; detail?: string | null } = $props()
</script>

{#if detail && detail !== summary}
  <details class="mt-1 text-xs font-normal text-muted-foreground">
    <summary class="cursor-pointer">{m.common_technical_details()}</summary>
    <p class="font-technical break-words">{detail}</p>
  </details>
{/if}
