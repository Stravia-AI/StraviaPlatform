<script lang="ts">
import type { ComponentProps } from 'svelte'
import Component from '@dawnroof/ui/components/date-time-picker'

import { localeState } from '#lib/localization.svelte.js'
import { pickerLabels } from '#lib/picker-labels.js'
let { value = $bindable(), ...props }: ComponentProps<typeof Component> = $props()
</script>

<Component locale={localeState.current} labels={pickerLabels()} bind:value {...props} />
