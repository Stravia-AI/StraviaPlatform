<script lang="ts">
import type { ComponentProps } from 'svelte'
import { Previous as Component } from '@dawnroof/ui/ui/pagination'
import * as m from '#lib/paraglide/messages.js'

let { ref = $bindable(null), ...props }: ComponentProps<typeof Component> = $props()
</script>

<Component label={m.common_previous()} bind:ref {...props} />
