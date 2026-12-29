<script lang="ts">
import type { ComponentProps } from 'svelte'
import { Help as Component } from '@dawnroof/ui/ui/field'
import * as m from '#lib/paraglide/messages.js'

let { ...props }: ComponentProps<typeof Component> = $props()
</script>

<Component label={m.common_field_help()} {...props} />
