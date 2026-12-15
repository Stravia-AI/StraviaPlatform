<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import ClipboardCopyIcon from '@lucide/svelte/icons/clipboard-copy'
import { onDestroy } from 'svelte'
import type { MouseEventHandler } from 'svelte/elements'
import { toast } from 'svelte-sonner'

import { copyText } from '#lib/clipboard.js'
import { cn } from '#lib/utils.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Tooltip from '#lib/components/ui/tooltip/index.js'

interface Props {
  value: string
  display?: string
  copyable?: boolean
  wrap?: boolean
  class?: string
}

let { value, display = value, copyable = false, wrap = false, class: className }: Props = $props()
let copied = $state(false)
let copiedTimer: ReturnType<typeof setTimeout> | undefined
let disposed = false

onDestroy(() => {
  disposed = true
  clearTimeout(copiedTimer)
})

const handleCopyValue: MouseEventHandler<HTMLElement> = ({ currentTarget }) => void copyValue(currentTarget)

async function copyValue(trigger: HTMLElement): Promise<void> {
  try {
    await copyText(value, trigger)
    if (disposed) return
    copied = true
    clearTimeout(copiedTimer)
    copiedTimer = setTimeout(() => (copied = false), 1200)
    toast.success(m.common_copied_clipboard())
  } catch {
    if (disposed) return
    toast.error(m.common_not_copy_clipboard())
  }
}
</script>

<span class={cn('flex min-w-0 gap-1', wrap ? 'items-start' : 'items-center')}>
  {#if wrap}
    <span
      class={cn(
        'font-technical min-w-0 flex-1 break-all text-left text-xs leading-5 tabular-nums transition-colors duration-[140ms] ease-[cubic-bezier(0.2,0,0,1)]',
        copied && 'text-signal',
        className,
      )}>
      {display}
    </span>
  {:else}
    <Tooltip.Root>
      <Tooltip.Trigger
        class={cn(
          'font-technical flex min-w-0 items-center truncate text-left text-xs tabular-nums transition-colors duration-[140ms] ease-[cubic-bezier(0.2,0,0,1)]',
          copied && 'text-signal',
          className,
        )}>
        {display}
      </Tooltip.Trigger>
      <Tooltip.Content class="max-w-[min(32rem,calc(100vw-2rem))] break-all font-mono text-xs">{value}</Tooltip.Content>
    </Tooltip.Root>
  {/if}
  {#if copyable}
    <Button
      type="button"
      size="icon-sm"
      variant="ghost"
      onclick={handleCopyValue}
      aria-label={m.technical_value_copy_full_value()}>
      <ClipboardCopyIcon />
    </Button>
  {/if}
</span>
