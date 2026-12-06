<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import type { ProviderAccountHold } from '#lib/types.js'
import { formatLogTime } from '#lib/format.js'
import { localeState } from '#lib/localization.svelte.js'
import { accountHoldReasonLabel, accountHoldStatusTone } from '#lib/provider-account-hold.js'
import { cn } from '#lib/utils.js'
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
      'relative inline-flex shrink-0 items-center gap-1.5 rounded-md border px-2 py-0.5 text-start text-xs leading-4 font-medium whitespace-nowrap transition-colors duration-[140ms] ease-[cubic-bezier(0.2,0,0,1)]',
      onclick ? 'cursor-pointer' : 'cursor-help',
      tone === 'error'
        ? 'border-destructive/40 bg-destructive/10 text-destructive hover:bg-destructive/15'
        : 'border-warning/40 bg-warning/10 text-warning hover:bg-warning/15',
      className,
    )}
    aria-label={label}
    aria-expanded={onclick ? expanded : undefined}
    aria-describedby={hintId}
    onclick={handleClick}
    data-testid="provider-account-hold-badge"
    data-hold-reason={hold.reason}>
    {#if tone === 'error'}
      <span class="size-1.5 shrink-0 rotate-45 rounded-[1px] bg-destructive" aria-hidden="true"></span>
    {:else}
      <span class="h-0.5 w-2.5 shrink-0 rounded-full bg-warning" aria-hidden="true"></span>
    {/if}
    <span>{label}</span>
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
