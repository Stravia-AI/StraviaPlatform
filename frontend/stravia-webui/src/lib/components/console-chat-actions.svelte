<script lang="ts">
import EllipsisIcon from '@lucide/svelte/icons/ellipsis'
import { getConsoleChat } from '#lib/console-chat.svelte.js'
import type { ConsoleConversation } from '#lib/console-chat-types.js'
import * as m from '#lib/paraglide/messages.js'
import { buttonVariants } from '#lib/components/ui/button/index.js'
import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'
import { getConversationDialogs } from '#lib/console-chat-dialogs.js'

let { conversation = null, clearAll = false }: { conversation?: ConsoleConversation | null; clearAll?: boolean } =
  $props()
const chat = getConsoleChat()
const dialogs = getConversationDialogs()
let trigger = $state<HTMLButtonElement | null>(null)
</script>

<div class="flex flex-wrap items-center gap-1">
  {#if clearAll}
    {#if chat.snapshot.conversations.length}
      <DropdownMenu.Root>
        <DropdownMenu.Trigger
          bind:ref={trigger}
          aria-label={m.common_more_actions()}
          class={buttonVariants({ variant: 'outline', size: 'icon' })}>
          <EllipsisIcon />
        </DropdownMenu.Trigger>
        <DropdownMenu.Content align="end">
          <DropdownMenu.Group>
            <DropdownMenu.Item variant="destructive" onSelect={() => dialogs.remove(null, trigger)}>
              {m.console_chat_clear()}
            </DropdownMenu.Item>
          </DropdownMenu.Group>
        </DropdownMenu.Content>
      </DropdownMenu.Root>
    {/if}
  {:else if conversation}
    <DropdownMenu.Root>
      <DropdownMenu.Trigger
        bind:ref={trigger}
        aria-label={m.console_chat_actions()}
        class={buttonVariants({ variant: 'ghost', size: 'icon' })}>
        <EllipsisIcon />
      </DropdownMenu.Trigger>
      <DropdownMenu.Content align="end">
        <DropdownMenu.Group>
          <DropdownMenu.Item onSelect={() => conversation && dialogs.rename(conversation, trigger)}>
            {m.console_chat_rename()}
          </DropdownMenu.Item>
          <DropdownMenu.Item
            variant="destructive"
            onSelect={() => conversation && dialogs.remove(conversation, trigger)}>
            {m.console_chat_delete()}
          </DropdownMenu.Item>
        </DropdownMenu.Group>
      </DropdownMenu.Content>
    </DropdownMenu.Root>
  {/if}
</div>
