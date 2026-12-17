<script lang="ts">
import { ToggleGroup as ToggleGroupPrimitive } from 'bits-ui'
import { type ToggleVariants, toggleVariants } from '#lib/components/ui/toggle/index.js'
import { cn } from '#lib/utils.js'
import { getToggleGroupCtx } from './context.js'

let {
  ref = $bindable(null),
  value,
  class: className,
  size,
  variant,
  ...restProps
}: ToggleGroupPrimitive.ItemProps & ToggleVariants = $props()

const ctx = getToggleGroupCtx()
</script>

<ToggleGroupPrimitive.Item
  bind:ref
  data-slot="toggle-group-item"
  data-variant={ctx.variant || variant}
  data-size={ctx.size || size}
  data-spacing={ctx.spacing}
  class={cn(
    toggleVariants({ variant: ctx.variant || variant, size: ctx.size || size }),
    'shrink-0 focus:z-10 focus-visible:z-10',
    ctx.spacing === 0 && [
      'rounded-none px-2 has-data-[icon=inline-end]:pr-1.5 has-data-[icon=inline-start]:pl-1.5',
      'data-[orientation=horizontal]:first:rounded-l-lg data-[orientation=horizontal]:last:rounded-r-lg data-[orientation=vertical]:first:rounded-t-lg data-[orientation=vertical]:last:rounded-b-lg',
      'data-[orientation=horizontal]:data-[variant=outline]:not-first:border-l-0 data-[orientation=vertical]:data-[variant=outline]:not-first:border-t-0',
    ],
    className,
  )}
  {value}
  {...restProps} />
