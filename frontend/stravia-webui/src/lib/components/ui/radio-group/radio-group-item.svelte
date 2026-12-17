<script lang="ts">
import { RadioGroup as RadioGroupPrimitive } from 'bits-ui'
import CircleIcon from '@lucide/svelte/icons/circle'
import { cn } from '#lib/utils.js'
import { tabsTriggerVariants } from '#lib/components/ui/tabs/variants.js'

let { ref = $bindable(null), class: className, children, ...restProps }: RadioGroupPrimitive.ItemProps = $props()
</script>

{#if children}
  <RadioGroupPrimitive.Item
    bind:ref
    data-slot="segmented-control-item"
    class={cn(
      tabsTriggerVariants(),
      'min-h-6.5 px-2.5 py-0 aria-checked:border-border/70 aria-checked:bg-card aria-checked:text-foreground aria-checked:shadow-xs dark:aria-checked:border-border/90',
      className,
    )}
    {children}
    {...restProps} />
{:else}
  <RadioGroupPrimitive.Item
    bind:ref
    data-slot="radio-group-item"
    class={cn(
      'border-input dark:bg-input/30 data-checked:bg-primary data-checked:text-primary-foreground dark:data-checked:bg-primary data-checked:border-primary aria-invalid:aria-checked:border-primary aria-invalid:border-destructive focus-visible:border-ring focus-visible:ring-ring/50 aria-invalid:ring-destructive/20 dark:aria-invalid:ring-destructive/40 dark:aria-invalid:border-destructive/50 flex size-4 rounded-full focus-visible:ring-3 aria-invalid:ring-3 group-has-[:focus-visible]/field-label:ring-0 group-has-[:focus-visible]/field-label:not-data-checked:border-input group-has-[:focus-visible]/field-label:data-checked:border-primary group/radio-group-item peer relative aspect-square shrink-0 border outline-none after:absolute after:-inset-x-3 after:-inset-y-2 disabled:cursor-not-allowed disabled:opacity-50',
      className,
    )}
    {...restProps}>
    {#snippet children({ checked })}
      <div data-slot="radio-group-indicator" class="flex size-4 items-center justify-center">
        {#if checked}
          <CircleIcon
            class="bg-primary-foreground absolute top-1/2 left-1/2 size-2 -translate-x-1/2 -translate-y-1/2 rounded-full" />
        {/if}
      </div>
    {/snippet}
  </RadioGroupPrimitive.Item>
{/if}
