<script lang="ts">
import { cn, type WithElementRef } from '#lib/utils.js'
import type { Snippet } from 'svelte'
import type { HTMLAttributes } from 'svelte/elements'

let {
  ref = $bindable(null),
  children,
  child,
  class: className,
  ...restProps
}: WithElementRef<HTMLAttributes<HTMLElement>> & { child?: Snippet<[{ props: Record<string, unknown> }]> } = $props()

const mergedProps = $derived({
  class: cn(
    'h-7 gap-3 px-3 text-xs font-medium tracking-wide text-sidebar-foreground/70 after:h-px after:flex-1 after:bg-sidebar-border/65 ring-sidebar-ring transition-[margin,opacity] duration-200 ease-[cubic-bezier(0.2,0,0,1)] group-data-[collapsible=icon]:-mt-7 group-data-[collapsible=icon]:opacity-0 focus-visible:ring-2 [&>svg]:size-4 flex shrink-0 items-center outline-hidden [&>svg]:shrink-0',
    className,
  ),
  'data-slot': 'sidebar-group-label',
  'data-sidebar': 'group-label',
  ...restProps,
})
</script>

{#if child}
  {@render child({ props: mergedProps })}
{:else}
  <div bind:this={ref} {...mergedProps}>
    {@render children?.()}
  </div>
{/if}
