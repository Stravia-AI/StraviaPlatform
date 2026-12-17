<script lang="ts">
import { AlertDialog as AlertDialogPrimitive } from 'bits-ui'

import { setAlertDialogContext } from './context.js'

let {
  open = $bindable(false),
  pending,
  ...restProps
}: AlertDialogPrimitive.RootProps & {
  /** 传入后改为异步确认，调用方在成功时关闭，失败时保持可重试。 */
  pending?: boolean
} = $props()

setAlertDialogContext({
  get pending() {
    return pending === true
  },
  closeAfterAction: () => {
    if (pending === undefined) open = false
  },
})
</script>

<AlertDialogPrimitive.Root
  bind:open={
    () => open,
    (next) => {
      if (!pending) open = next
    }
  }
  {...restProps} />
