<script lang="ts">
import type { ComponentProps } from 'svelte'
import { Spinner as Component } from '@dawnroof/ui/ui/spinner'
import * as m from '#lib/paraglide/messages.js'

let { ...props }: ComponentProps<typeof Component> = $props()
</script>

<Component label={m.common_loading()} {...props} />
