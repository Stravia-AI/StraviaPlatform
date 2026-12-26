<script lang="ts">
import type { ProviderModelCatalogAvailabilityExtraSlotProps } from '#lib/extensions/registry.js'
import ExtensionSlot from '#lib/components/extension-slot.svelte'
import * as Tooltip from '#lib/components/ui/tooltip/index.js'
import { formatLogTime } from '#lib/format.js'
import { localeState } from '#lib/localization.svelte.js'
import * as m from '#lib/paraglide/messages.js'
import { stateOf, states, reasons } from './state.js'
let { row, reason }: { row: ProviderModelCatalogAvailabilityExtraSlotProps; reason: string | null } = $props()
const hold = $derived(row.routingHold)
const status = $derived(row.fingerprintStatus)
const state = $derived(stateOf(status))
const summary = $derived.by(() => {
  const retry = hold?.retry_at_unix_ms
  const until = row.allowanceUntil
  return [
    hold && m.fp_paused(),
    hold?.reason,
    retry != null && m.fp_retry_at({ time: formatLogTime(new Date(retry), localeState.current) }),
    reason,
    until != null && m.model_allowance_until({ time: formatLogTime(new Date(until), localeState.current) }),
    state !== 'untested' && `${m.fp_state()} · ${states[state]()}`,
    state === 'inconclusive' && status?.last_inconclusive_reason && reasons[status.last_inconclusive_reason](),
  ]
    .filter(Boolean)
    .join(' · ')
})
</script>

<div
  class="flex max-h-5 w-full min-w-0 items-center overflow-hidden text-xs whitespace-nowrap text-muted-foreground [&:has([data-extension-slot]:not(:empty))>button]:hidden">
  <ExtensionSlot
    slot="provider-model-catalog:availability-extra"
    capabilities={row.capabilities}
    props={row}
    class="empty:hidden" />
  {#if summary}
    <Tooltip.Root>
      <Tooltip.Trigger
        type="button"
        class={['truncate text-start', (!!hold || state === 'mismatch') && 'text-warning']}>
        {summary}
      </Tooltip.Trigger>
      <Tooltip.Content class="max-w-xs whitespace-normal wrap-anywhere">{summary}</Tooltip.Content>
    </Tooltip.Root>
  {/if}
</div>
