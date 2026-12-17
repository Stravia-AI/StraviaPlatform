<script lang="ts">
import { RadioGroup as RadioGroupPrimitive } from 'bits-ui'
import { cn } from '#lib/utils.js'
import { tabsListVariants } from '#lib/components/ui/tabs/variants.js'

let {
  ref = $bindable(null),
  class: className,
  value = $bindable(''),
  variant = 'default',
  ...restProps
}: RadioGroupPrimitive.RootProps & { variant?: 'default' | 'segmented' } = $props()
</script>

<RadioGroupPrimitive.Root
  bind:ref
  bind:value
  data-slot={variant === 'segmented' ? 'segmented-control' : 'radio-group'}
  data-variant="default"
  class={cn(
    variant === 'segmented'
      ? tabsListVariants({ class: 'min-h-8 border border-border/60 bg-muted/75 p-0.5 dark:bg-background/70' })
      : 'grid gap-2 w-full',
    className,
  )}
  {...restProps} />
