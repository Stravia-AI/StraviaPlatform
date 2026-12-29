<script lang="ts">
import Component from '@dawnroof/ui/components/technical-value'
import * as m from '#lib/paraglide/messages.js'
import { toast } from 'svelte-sonner'
interface Props {
  value: string
  display?: string
  copyable?: boolean
  wrap?: boolean
  class?: string
}

let props: Props = $props()
</script>

<Component
  copyLabel={m.technical_value_copy_full_value()}
  copiedLabel={m.common_copied_clipboard()}
  onCopied={() => toast.success(m.common_copied_clipboard())}
  onCopyError={() => toast.error(m.common_not_copy_clipboard())}
  {...props} />
