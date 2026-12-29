<script lang="ts">
import type { Snippet } from 'svelte'
import Component from '@dawnroof/ui/components/request-failure'
import * as m from '#lib/paraglide/messages.js'

interface Props {
  title?: string
  message: string
  retry?: () => unknown
  retrying?: boolean
  class?: string
  children?: Snippet
}

let props: Props = $props()
</script>

<Component retryLabel={m.common_retry()} {...props} />
