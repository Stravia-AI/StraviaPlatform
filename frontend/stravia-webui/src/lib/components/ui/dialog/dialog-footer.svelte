<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { Dialog as DialogPrimitive } from 'bits-ui'
import { Button } from '#lib/components/ui/button/index.js'
import { cn, type WithElementRef } from '#lib/utils.js'
import type { HTMLAttributes } from 'svelte/elements'

let {
  ref = $bindable(null),
  class: className,
  children,
  showCloseButton = false,
  ...restProps
}: WithElementRef<HTMLAttributes<HTMLDivElement>> & { showCloseButton?: boolean } = $props()
</script>

<div
  bind:this={ref}
  data-slot="dialog-footer"
  class={cn(
    '-mx-4 -mb-4 rounded-b-xl border-t bg-muted/50 p-4 flex flex-col-reverse gap-2 sm:flex-row sm:flex-wrap sm:justify-end [&>button]:h-auto [&>button]:min-h-8 [&>button]:max-w-full [&>button]:whitespace-normal',
    className,
  )}
  {...restProps}>
  {@render children?.()}
  {#if showCloseButton}
    <DialogPrimitive.Close>
      {#snippet child({ props })}
        <Button variant="outline" {...props}>{m.common_close()}</Button>
      {/snippet}
    </DialogPrimitive.Close>
  {/if}
</div>
