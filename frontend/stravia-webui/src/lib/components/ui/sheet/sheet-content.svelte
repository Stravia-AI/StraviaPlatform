<script lang="ts" module>
export type Side = 'top' | 'right' | 'bottom' | 'left'
</script>

<script lang="ts">
import { Dialog as SheetPrimitive, mergeProps } from 'bits-ui'
import XIcon from '@lucide/svelte/icons/x'
import { Button } from '#lib/components/ui/button/index.js'
import { cn, type WithoutChildrenOrChild } from '#lib/utils.js'
import SheetOverlay from './sheet-overlay.svelte'
import SheetPortal from './sheet-portal.svelte'
import type { Snippet } from 'svelte'
import type { ComponentProps } from 'svelte'

let {
  ref = $bindable(null),
  class: className,
  side = 'right',
  width = '32rem',
  showCloseButton = true,
  locked = false,
  closeLabel = 'Close',
  portalProps,
  children,
  ...restProps
}: WithoutChildrenOrChild<SheetPrimitive.ContentProps> & {
  portalProps?: WithoutChildrenOrChild<ComponentProps<typeof SheetPortal>>
  side?: Side
  /** Preferred CSS width of left/right sheets, capped at the viewport. */
  width?: string
  showCloseButton?: boolean
  locked?: boolean
  closeLabel?: string
  children: Snippet
} = $props()
</script>

<SheetPortal {...portalProps}>
  <SheetOverlay />
  <SheetPrimitive.Content
    bind:ref
    data-slot="sheet-content"
    data-side={side}
    class={cn(
      'fixed z-50 flex min-w-0 max-w-full max-h-dvh flex-col overflow-hidden wrap-anywhere bg-popover bg-clip-padding text-sm text-popover-foreground shadow-lg transition duration-[180ms] ease-[cubic-bezier(0.2,0,0,1)]',
      'data-open:animate-in data-open:fade-in-0 data-closed:animate-out data-closed:fade-out-0',
      side === 'left' &&
        'inset-y-0 left-0 h-dvh w-(--sheet-width) border-r data-open:slide-in-from-left-10 data-closed:slide-out-to-left-10',
      side === 'right' &&
        'inset-y-0 right-0 h-dvh w-(--sheet-width) border-l data-open:slide-in-from-right-10 data-closed:slide-out-to-right-10',
      side === 'top' && 'inset-x-0 top-0 border-b data-open:slide-in-from-top-10 data-closed:slide-out-to-top-10',
      side === 'bottom' &&
        'inset-x-0 bottom-0 border-t data-open:slide-in-from-bottom-10 data-closed:slide-out-to-bottom-10',
      showCloseButton && '[&_[data-slot=sheet-title]]:pe-8',
      className,
    )}
    {...mergeProps({ style: { '--sheet-width': width } }, restProps)}
    escapeKeydownBehavior={locked ? 'ignore' : (restProps.escapeKeydownBehavior ?? 'close')}
    interactOutsideBehavior={locked ? 'ignore' : (restProps.interactOutsideBehavior ?? 'close')}>
    {@render children?.()}
    {#if showCloseButton}
      <SheetPrimitive.Close data-slot="sheet-close" disabled={locked}>
        {#snippet child({ props })}
          <Button
            variant="ghost"
            class="absolute top-[max(0.5rem,env(safe-area-inset-top))] right-[max(0.5rem,env(safe-area-inset-right))]"
            size="icon"
            {...props}>
            <XIcon />
            <span class="sr-only">{closeLabel}</span>
          </Button>
        {/snippet}
      </SheetPrimitive.Close>
    {/if}
  </SheetPrimitive.Content>
</SheetPortal>

<style>
@layer components {
  :global {
    .route-overlay-form {
      display: flex;
      min-width: 0;
      min-height: 0;
      flex: 1;
      flex-direction: column;
    }

    .route-overlay-body {
      min-width: 0;
      min-height: 0;
      flex: 1;
      overflow: auto;
      overflow-wrap: anywhere;
      overscroll-behavior: contain;
      scroll-padding-block: 1rem;
      padding: 1rem;
      padding-inline: max(1rem, env(safe-area-inset-left)) max(1rem, env(safe-area-inset-right));
    }

    .route-overlay-body:not(:has(~ .route-overlay-footer)) {
      padding-bottom: max(1rem, env(safe-area-inset-bottom));
    }
  }
}
</style>
