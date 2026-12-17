<script lang="ts">
import { allowanceNow } from '#lib/allowance-clock.js'
import * as Tooltip from '#lib/components/ui/tooltip/index.js'
import { formatLogTime } from '#lib/format.js'
import * as m from '#lib/paraglide/messages.js'
import { allowanceResetText } from '#lib/provider-allowance-format.js'

let { at, mode, onclick }: { at: number; mode?: 'window' | 'next' | 'estimated'; onclick?: () => void } = $props()
</script>

<Tooltip.Root>
  <Tooltip.Trigger
    type="button"
    class={['text-start tabular-nums', onclick ? 'relative z-10 cursor-pointer' : 'cursor-help']}
    {onclick}>
    {allowanceResetText(at, allowanceNow(), mode)}
  </Tooltip.Trigger>
  <Tooltip.Content role="tooltip">{m.allowances_reset_at({ time: formatLogTime(at) })}</Tooltip.Content>
</Tooltip.Root>
