<script lang="ts">
import Component from '@dawnroof/ui/components/safe-markdown'
import * as m from '#lib/paraglide/messages.js'

interface Props {
  markdown: string
  /** Optional server-reported count of external images stripped before transfer. */
  blockedExternalImages?: number
  class?: string
}

let props: Props = $props()
</script>

<Component
  blockedImageLabel={(count: number) => m.workers_card_blocked_images({ count })}
  emptyLabel={m.workers_card_readme_empty()}
  {...props} />
