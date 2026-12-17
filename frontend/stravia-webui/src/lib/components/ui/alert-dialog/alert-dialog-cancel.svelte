<script lang="ts">
import { AlertDialog as AlertDialogPrimitive } from 'bits-ui'
import { buttonVariants, type ButtonVariant, type ButtonSize } from '#lib/components/ui/button/index.js'
import { cn } from '#lib/utils.js'
import { getAlertDialogContext } from './context.js'

const dialog = getAlertDialogContext()

let {
  ref = $bindable(null),
  class: className,
  variant = 'outline',
  size = 'default',
  disabled,
  ...restProps
}: AlertDialogPrimitive.CancelProps & { variant?: ButtonVariant; size?: ButtonSize } = $props()
</script>

<AlertDialogPrimitive.Cancel
  bind:ref
  data-slot="alert-dialog-cancel"
  disabled={disabled || dialog?.pending}
  class={cn(buttonVariants({ variant, size }), 'cn-alert-dialog-cancel', className)}
  {...restProps} />
