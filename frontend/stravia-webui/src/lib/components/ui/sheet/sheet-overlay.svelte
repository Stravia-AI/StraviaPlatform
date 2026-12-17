<script lang="ts">
import { Dialog as SheetPrimitive } from 'bits-ui'
import { cn } from '#lib/utils.js'

let { ref = $bindable(null), class: className, ...restProps }: SheetPrimitive.OverlayProps = $props()
</script>

<SheetPrimitive.Overlay
  bind:ref
  data-slot="sheet-overlay"
  onmousedown={(event) => event.preventDefault()}
  class={cn(
    'bg-black/30 duration-[180ms] data-open:animate-in data-open:fade-in-0 data-closed:animate-out data-closed:fade-out-0 fixed inset-0 z-50',
    className,
  )}
  {...restProps} />
