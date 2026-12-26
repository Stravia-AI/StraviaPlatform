<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import type { InteractionSummary } from '#lib/types.js'

let { item, name }: { item: InteractionSummary; name: string | undefined } = $props()
</script>

{#if name}
  <bdi
    class="chain-name"
    title={`${m.observation_root_id()}: ${item.root_id}\n${m.observation_interaction_id()}: ${item.id}`}>
    {name}
  </bdi>
{/if}

<style>
.chain-name {
  display: inline-block;
  flex: none;
  max-width: min(60%, 9rem);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  vertical-align: middle;
  border-radius: calc(var(--radius) * 0.6);
  padding: 0 0.3rem;
  font: 500 0.6875rem/1rem var(--font-technical);
  background: color-mix(in oklab, var(--primary) 9%, var(--card));
  color: color-mix(in oklab, var(--primary) 80%, var(--foreground));
}
</style>
