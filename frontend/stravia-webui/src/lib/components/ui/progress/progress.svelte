<script lang="ts">
import { Progress as ProgressPrimitive } from 'bits-ui'
import { cn, type WithoutChildrenOrChild } from '#lib/utils.js'

let {
  ref = $bindable(null),
  class: className,
  max = 100,
  value,
  ...restProps
}: WithoutChildrenOrChild<ProgressPrimitive.RootProps> = $props()
</script>

<ProgressPrimitive.Root
  bind:ref
  data-slot="progress"
  class={cn('h-1 rounded-full bg-muted relative flex w-full items-center overflow-x-hidden', className)}
  {value}
  {max}
  {...restProps}>
  {#if value == null}
    <div
      data-slot="progress-indicator"
      data-indeterminate=""
      class="bg-primary/25 h-full w-full motion-safe:animate-pulse">
    </div>
  {:else}
    {@const ratio = Math.min(100, Math.max(0, (100 * value) / (max ?? 100)))}
    <div
      data-slot="progress-indicator"
      class="bg-primary h-full w-full motion-safe:transition-transform"
      style:transform={`translateX(-${100 - ratio}%)`}>
    </div>
  {/if}
</ProgressPrimitive.Root>
