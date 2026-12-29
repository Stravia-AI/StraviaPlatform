<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import type { ProviderAccountHold } from '#lib/types.js'
import { formatLogTime } from '#lib/format.js'
import { localeState } from '#lib/localization.svelte.js'
import { accountHoldReasonLabel, accountHoldStatusTone } from '#lib/provider-account-hold.js'
import { cn } from '#lib/utils.js'
import { badgeVariants } from '#lib/components/ui/badge/index.js'
import StatusIndicator from '@dawnroof/ui/components/status-indicator'
import * as Tooltip from '#lib/components/ui/tooltip/index.js'

interface Props {
  hold: ProviderAccountHold
  expanded?: boolean
  onclick?: () => void
  class?: string
}

let { hold, expanded, onclick, class: className }: Props = $props()

const hintId = $props.id()
let open = $state(false)

const label = $derived(accountHoldReasonLabel(hold.reason))
const tone = $derived(accountHoldStatusTone(hold.reason))

function handleClick(): void {
  if (onclick) {
    open = false
    onclick()
  } else {
    open = true
  }
}
</script>

<Tooltip.Root bind:open delayDuration={0} disableCloseOnTriggerClick={!onclick}>
  <Tooltip.Trigger
    type="button"
    class={cn(
      badgeVariants({ variant: tone === 'error' ? 'destructive' : 'warning' }),
      onclick ? 'cursor-pointer' : 'cursor-help',
      className,
    )}
    aria-label={label}
    aria-expanded={onclick ? expanded : undefined}
    aria-describedby={hintId}
    onclick={handleClick}
    data-testid="provider-account-hold-badge"
    data-hold-reason={hold.reason}>
    <StatusIndicator compact {tone} {label} />
  </Tooltip.Trigger>
  <Tooltip.Content id={hintId} role="tooltip" sideOffset={4} class="max-w-[min(22rem,calc(100vw-2rem))]">
    <div class="grid gap-1.5">
      <p class="font-technical tabular-nums">
        {m.account_hold_held_since({ time: formatLogTime(hold.held_at, localeState.current) })}
      </p>
      {#if hold.account_label}
        <p class="font-technical break-words [overflow-wrap:anywhere]">{hold.account_label}</p>
      {/if}
      <p class="text-pretty">{m.account_hold_tooltip_paused()}</p>
    </div>
  </Tooltip.Content>
</Tooltip.Root>
