<script lang="ts">
import type { ComponentProps } from 'svelte'
import Component from '@dawnroof/ui/components/secret-textarea'
import * as m from '#lib/paraglide/messages.js'

let { value = $bindable(), ref = $bindable(null), ...props }: ComponentProps<typeof Component> = $props()
</script>

<Component showLabel={m.common_show_secret()} hideLabel={m.common_hide_secret()} bind:value bind:ref {...props} />
