<script lang="ts">
import { cn, type WithElementRef } from '#lib/utils.js'
import type { HTMLAttributes } from 'svelte/elements'

let {
  ref = $bindable(null),
  class: className,
  children,
  ...restProps
}: WithElementRef<HTMLAttributes<HTMLTableRowElement>> = $props()
</script>

<tr
  bind:this={ref}
  data-slot="table-row"
  class={cn(
    'border-b transition-colors duration-[140ms] hover:bg-accent/50 has-[:focus-visible]:bg-accent/50 focus-visible:-outline-offset-2 data-[state=selected]:bg-accent',
    className,
  )}
  {...restProps}>
  {@render children?.()}
</tr>
