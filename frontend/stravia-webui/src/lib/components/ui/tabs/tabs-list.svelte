<script lang="ts">
import type { ComponentProps } from 'svelte'
import { List } from '@dawnroof/ui/ui/tabs'
import { observeTabStrip } from './observe-tab-strip.js'

let { ref = $bindable(null), ...props }: ComponentProps<typeof List> = $props()

$effect(() => {
  if (ref instanceof HTMLElement) return observeTabStrip(ref)
})
</script>

<List bind:ref {...props} />
