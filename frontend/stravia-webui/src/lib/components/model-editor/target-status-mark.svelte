<script lang="ts">
import * as Tooltip from '#lib/components/ui/tooltip/index.js'

let { tone, label }: { tone: 'healthy' | 'warning' | 'error' | 'neutral'; label: string } = $props()
let open = $state(false)
</script>

<Tooltip.Root bind:open delayDuration={0} disableCloseOnTriggerClick disableHoverableContent>
  <Tooltip.Trigger
    type="button"
    class="route-status route-status--compact size-5 shrink-0 cursor-help justify-center rounded-md pointer-coarse:size-7"
    data-tone={tone}
    aria-label={label}
    onclick={() => (open = true)}>
    <span class="route-status__mark" aria-hidden="true"></span>
  </Tooltip.Trigger>
  <Tooltip.Content role="tooltip" sideOffset={4}>{label}</Tooltip.Content>
</Tooltip.Root>
