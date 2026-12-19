<script lang="ts">
import { toast } from 'svelte-sonner'
import { copyText } from '#lib/clipboard.js'
import { formatCompactCount, formatExactCount } from '#lib/format.js'
import * as m from '#lib/paraglide/messages.js'
import * as Tooltip from './ui/tooltip/index.js'

let {
  value,
  digits = 4,
  display,
}: { value: number | null | undefined; digits?: 3 | 4; display?: (count: string) => string } = $props()
const compact = $derived(formatCompactCount(value, digits))
const exact = $derived(formatExactCount(value))
let open = $state(false)
let copied = $state<number>()

async function copy(event: MouseEvent & { currentTarget: HTMLElement }) {
  event.stopPropagation()
  if (value == null) return
  const count = value
  open = true
  try {
    await copyText(String(count), event.currentTarget)
    copied = count
    toast.success(m.common_copied_clipboard())
  } catch {
    toast.error(m.common_not_copy_clipboard())
  }
}
</script>

{#if exact === '—'}
  {display ? display(exact) : exact}
{:else}
  <Tooltip.Root
    bind:open
    delayDuration={150}
    disableCloseOnTriggerClick
    onOpenChange={(next) => {
      if (!next) copied = undefined
    }}>
    <Tooltip.Trigger
      type="button"
      class="nodrag"
      aria-label={display ? display(exact) : m.usage_copy_exact_value({ value: exact })}
      onclick={copy}
      onkeydown={(event: KeyboardEvent) => {
        if (event.key === 'Enter' || event.key === ' ') event.stopPropagation()
      }}>
      {display ? display(compact) : compact}
    </Tooltip.Trigger>
    <Tooltip.Content class="pointer-events-none">
      <span>{m.usage_exact_value({ value: exact })}</span>
      <span>{copied === value ? m.common_copied() : m.usage_copy_exact()}</span>
    </Tooltip.Content>
  </Tooltip.Root>
{/if}
