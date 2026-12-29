<script lang="ts">
import type { ComponentProps } from 'svelte'
import { Label as Component } from '@dawnroof/ui/ui/field'
import * as m from '#lib/paraglide/messages.js'

let { ref = $bindable(null), ...props }: ComponentProps<typeof Component> = $props()
</script>

<Component hintLabel={m.common_field_help()} bind:ref {...props} />
