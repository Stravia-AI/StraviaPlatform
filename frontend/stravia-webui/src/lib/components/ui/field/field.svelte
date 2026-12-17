<script lang="ts" module>
import { tv, type VariantProps } from 'tailwind-variants'

import type { FieldControlSize } from './field-sizes.js'

/** The field itself is the query container, including in grids and narrow sheets. */
export const fieldVariants = tv({
  base: 'flex w-full min-w-0 gap-2 wrap-anywhere [&>.sr-only]:w-auto',
  variants: {
    orientation: {
      vertical: 'flex-col',
      horizontal:
        'flex-row items-center [flex-wrap:inherit] [justify-content:inherit] has-[>[data-slot=field-content]]:items-start [&>[data-slot=field-label]]:flex-auto has-[>[data-slot=field-content]]:[&>:is([role=checkbox],[role=radio])]:mt-px',
      responsive:
        'flex-col @lg/field:grid @lg/field:grid-cols-[minmax(0,1fr)_minmax(0,2fr)] @lg/field:items-center @lg/field:[&>:is([data-slot=field-description],[data-slot=field-error])]:col-start-2',
    },
  },
  defaultVariants: { orientation: 'vertical' },
})

export type FieldOrientation = VariantProps<typeof fieldVariants>['orientation']
export type FieldSize = FieldControlSize
</script>

<script lang="ts">
import { cn, type WithElementRef } from '#lib/utils.js'
import { fieldControlWidths } from './field-sizes.js'
import type { HTMLAttributes } from 'svelte/elements'

let {
  ref = $bindable(null),
  class: className,
  orientation = 'vertical',
  size,
  children,
  ...restProps
}: WithElementRef<HTMLAttributes<HTMLDivElement>> & { orientation?: FieldOrientation; size?: FieldSize } = $props()
</script>

<div
  bind:this={ref}
  role="group"
  data-slot="field"
  data-orientation={orientation}
  data-size={size}
  style:--field-control-width={size ? fieldControlWidths[size] : undefined}
  class={cn('group/field @container/field w-full min-w-0 data-[invalid=true]:text-destructive', className)}
  {...restProps}>
  <div data-slot="field-layout" class={fieldVariants({ orientation })}>
    {@render children?.()}
  </div>
</div>

<style>
@layer utilities {
  /* size 应覆盖 Select 等控件默认的 max-w-full，不限制名称、说明与错误。 */
  [data-size]
    > [data-slot='field-layout']
    > :global(:not([data-slot='field-label'], [data-slot='field-description'], [data-slot='field-error'])) {
    max-width: min(100%, var(--field-control-width));
  }
}
</style>
