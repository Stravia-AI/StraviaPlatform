<script lang="ts">
import type { ComponentProps } from 'svelte'
import { Layout as Component } from '@dawnroof/ui/ui/dialog'
import * as m from '#lib/paraglide/messages.js'

let { ref = $bindable(null), ...props }: ComponentProps<typeof Component> = $props()
</script>

<Component closeLabel={m.common_close()} bind:ref {...props} />
