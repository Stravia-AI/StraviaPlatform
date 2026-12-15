<script lang="ts">
import { cn, type WithElementRef } from '#lib/utils.js'
import type { HTMLAttributes } from 'svelte/elements'

let {
  ref = $bindable(null),
  class: className,
  children,
  ...restProps
}: WithElementRef<HTMLAttributes<HTMLDivElement>> = $props()
</script>

<div
  bind:this={ref}
  data-slot="empty"
  class={cn(
    'gap-4 rounded-xl border-dashed px-3 py-6 sm:px-6 flex w-full min-w-0 flex-1 flex-col items-center justify-center text-center text-balance wrap-anywhere',
    className,
  )}
  {...restProps}>
  {@render children?.()}
</div>
