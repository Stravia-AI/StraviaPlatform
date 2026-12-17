<script lang="ts">
import { ToggleGroup as ToggleGroupPrimitive } from 'bits-ui'
import type { ToggleVariants } from '#lib/components/ui/toggle/index.js'
import { setToggleGroupCtx } from './context.js'
import { cn } from '#lib/utils.js'

let {
  ref = $bindable(null),
  value = $bindable(),
  class: className,
  size = 'default',
  spacing = 0,
  orientation = 'horizontal',
  variant = 'default',
  ...restProps
}: ToggleGroupPrimitive.RootProps &
  ToggleVariants & { spacing?: number; orientation?: 'horizontal' | 'vertical' } = $props()

setToggleGroupCtx({
  get variant() {
    return variant
  },
  get size() {
    return size
  },
  get spacing() {
    return spacing
  },
})
</script>

<!--
Discriminated Unions + Destructing (required for bindable) do not
get along, so we shut typescript up by casting `value` to `never`.
-->
<ToggleGroupPrimitive.Root
  bind:value={value as never}
  bind:ref
  {orientation}
  data-slot="toggle-group"
  data-variant={variant}
  data-size={size}
  data-spacing={spacing}
  style={`--gap: ${spacing}`}
  class={cn(
    'rounded-lg data-[size=sm]:rounded-[min(var(--radius-md),10px)] group/toggle-group flex w-fit flex-row items-center gap-[calc(var(--spacing)*var(--gap))] data-[orientation=vertical]:flex-col data-[orientation=vertical]:items-stretch',
    className,
  )}
  {...restProps} />
