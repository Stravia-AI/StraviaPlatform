<script lang="ts">
import { AlertDialog as AlertDialogPrimitive } from 'bits-ui'
import { buttonVariants, type ButtonVariant, type ButtonSize } from '#lib/components/ui/button/index.js'
import { cn } from '#lib/utils.js'

import { getAlertDialogContext } from './context.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

let {
  ref = $bindable(null),
  class: className,
  variant = 'default',
  size = 'default',
  onclick,
  children,
  disabled,
  ...restProps
}: AlertDialogPrimitive.ActionProps & { variant?: ButtonVariant; size?: ButtonSize } = $props()

const dialog = getAlertDialogContext()

function handleClick(event: Parameters<NonNullable<typeof onclick>>[0]): void {
  if (disabled || dialog?.pending) return
  onclick?.(event)
  if (!event.defaultPrevented) dialog?.closeAfterAction()
}
</script>

<AlertDialogPrimitive.Action
  bind:ref
  data-slot="alert-dialog-action"
  class={cn(buttonVariants({ variant, size }), 'cn-alert-dialog-action', className)}
  disabled={disabled || dialog?.pending}
  aria-busy={dialog?.pending || undefined}
  onclick={handleClick}
  {...restProps}>
  {#if dialog?.pending}<Spinner data-icon="inline-start" aria-label="" />{/if}
  {@render children?.()}
</AlertDialogPrimitive.Action>
