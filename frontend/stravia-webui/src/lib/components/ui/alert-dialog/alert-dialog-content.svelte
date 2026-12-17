<script lang="ts">
import { AlertDialog as AlertDialogPrimitive } from 'bits-ui'
import { cn, type WithoutChild, type WithoutChildrenOrChild } from '#lib/utils.js'
import AlertDialogOverlay from './alert-dialog-overlay.svelte'
import AlertDialogPortal from './alert-dialog-portal.svelte'
import type { ComponentProps } from 'svelte'
import { getAlertDialogContext } from './context.js'

const dialog = getAlertDialogContext()

let {
  ref = $bindable(null),
  class: className,
  size = 'default',
  portalProps,
  ...restProps
}: WithoutChild<AlertDialogPrimitive.ContentProps> & {
  size?: 'default' | 'sm'
  portalProps?: WithoutChildrenOrChild<ComponentProps<typeof AlertDialogPortal>>
} = $props()
</script>

<AlertDialogPortal {...portalProps}>
  <AlertDialogOverlay />
  <AlertDialogPrimitive.Content
    bind:ref
    data-slot="alert-dialog-content"
    data-size={size}
    class={cn(
      'gap-4 rounded-xl bg-popover p-4 text-popover-foreground ring-1 ring-foreground/10 duration-[180ms] ease-[cubic-bezier(0.2,0,0,1)] data-[size=default]:max-w-xs data-[size=sm]:max-w-xs data-[size=default]:sm:max-w-sm data-open:animate-in data-open:fade-in-0 data-open:zoom-in-98 data-closed:animate-out data-closed:fade-out-0 data-closed:zoom-out-98 group/alert-dialog-content fixed top-1/2 left-1/2 z-60 grid grid-cols-[minmax(0,1fr)] w-[calc(100%-2rem)] max-h-[calc(100dvh-2rem)] overflow-y-auto overscroll-contain wrap-anywhere -translate-x-1/2 -translate-y-1/2 outline-none',
      className,
    )}
    {...restProps}
    escapeKeydownBehavior={dialog?.pending ? 'ignore' : restProps.escapeKeydownBehavior} />
</AlertDialogPortal>
