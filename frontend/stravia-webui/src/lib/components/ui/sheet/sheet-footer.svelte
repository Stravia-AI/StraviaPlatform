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

<div bind:this={ref} data-slot="sheet-footer" class={cn('route-overlay-footer mt-auto', className)} {...restProps}>
  {@render children?.()}
</div>

<style>
@layer components {
  .route-overlay-footer {
    display: flex;
    flex: none;
    min-width: 0;
    max-height: 40dvh;
    overflow: auto;
    overflow-wrap: anywhere;
    overscroll-behavior: contain;
    flex-direction: row;
    flex-wrap: wrap;
    align-items: center;
    justify-content: flex-end;
    gap: 0.5rem;
    border-top: 1px solid var(--border);
    background: var(--popover);
    padding: 0.75rem max(1rem, env(safe-area-inset-right)) max(0.75rem, env(safe-area-inset-bottom))
      max(1rem, env(safe-area-inset-left));
  }

  .route-overlay-footer > :global(*) {
    min-width: 0;
    max-width: 100%;
  }
}

/* Sheet 按钮沿用常规高度下限，长译文可以换行，不受 Button 默认高度和 nowrap 限制。 */
@layer utilities {
  .route-overlay-footer :global(:is(button, a)) {
    max-width: 100%;
    height: auto;
    min-height: 2rem;
    white-space: normal;
    overflow-wrap: anywhere;
  }
}
</style>
