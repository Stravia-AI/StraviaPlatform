<script lang="ts">
import ArrowUpRightIcon from '@lucide/svelte/icons/arrow-up-right'
import BookOpenTextIcon from '@lucide/svelte/icons/book-open-text'
import { toast } from 'svelte-sonner'
import { Button } from '#lib/components/ui/button/index.js'
import * as Dialog from '#lib/components/ui/dialog/index.js'
import * as Sidebar from '#lib/components/ui/sidebar/index.js'
import { experimentalFeatures } from '#lib/experimental-features.svelte.js'
import { isLocalAdmin } from '#lib/instance-window.js'
import { openExternalUrl, websiteUrl } from '#lib/open-external.js'
import * as m from '#lib/paraglide/messages.js'
import type { CapabilitiesResponse } from '#lib/types.js'

let { capabilities, sidebar = false }: { capabilities?: CapabilitiesResponse; sidebar?: boolean } = $props()

async function openWebsite() {
  try {
    await openExternalUrl(websiteUrl)
  } catch {
    toast.error(m.allowances_verification_open_failed(), { description: websiteUrl })
  }
}
</script>

{#if capabilities?.edition === 'ce' && isLocalAdmin(capabilities) && experimentalFeatures.isEnabled('learn-ee')}
  <Dialog.Root>
    {#if sidebar}
      <Sidebar.MenuItem>
        <Dialog.Trigger>
          {#snippet child({ props })}
            <Sidebar.MenuButton
              {...props}
              aria-label={m.settings_about_learn_ee()}
              tooltipContent={m.settings_about_learn_ee()}>
              <BookOpenTextIcon />
              <span>{m.settings_about_learn_ee()}</span>
            </Sidebar.MenuButton>
          {/snippet}
        </Dialog.Trigger>
      </Sidebar.MenuItem>
    {:else}
      <Dialog.Trigger>
        {#snippet child({ props })}
          <Button {...props} variant="outline" size="sm">{m.settings_about_learn_ee()}</Button>
        {/snippet}
      </Dialog.Trigger>
    {/if}
    <Dialog.Content>
      <Dialog.Header>
        <Dialog.Title>{m.settings_about_learn_ee()}</Dialog.Title>
        <Dialog.Description>{m.settings_about_ee_install()}</Dialog.Description>
      </Dialog.Header>
      <Dialog.Footer>
        <Button variant="outline" title={websiteUrl} onclick={() => void openWebsite()}>
          {m.settings_about_website()}
          <ArrowUpRightIcon data-icon="inline-end" />
        </Button>
      </Dialog.Footer>
    </Dialog.Content>
  </Dialog.Root>
{/if}
