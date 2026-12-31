<script lang="ts">
import type { HTMLInputAttributes } from 'svelte/elements'
import * as InputGroup from '#lib/components/ui/input-group/index.js'

let {
  unit,
  value = $bindable(),
  ...props
}: Omit<HTMLInputAttributes, 'type' | 'value' | 'files'> & { unit: string; value?: string | number } = $props()
</script>

<InputGroup.Root>
  <InputGroup.Input
    {...props}
    type="number"
    step="1"
    bind:value
    class="[appearance:textfield] [&::-webkit-inner-spin-button]:appearance-none [&::-webkit-outer-spin-button]:appearance-none" />
  <InputGroup.Addon align="inline-end"><InputGroup.Text>{unit}</InputGroup.Text></InputGroup.Addon>
</InputGroup.Root>
