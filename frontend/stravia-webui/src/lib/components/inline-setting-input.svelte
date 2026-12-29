<script lang="ts">
import type { ComponentProps } from 'svelte'
import Component from '@dawnroof/ui/components/inline-setting-input'
import * as m from '#lib/paraglide/messages.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
let { value = $bindable(), ...props }: ComponentProps<typeof Component> = $props()
</script>

<Component
  formatError={localizeBackendErrorMessage}
  saveLabel={m.common_save()}
  cancelLabel={m.common_cancel()}
  savedLabel={m.common_saved()}
  bind:value
  {...props} />
