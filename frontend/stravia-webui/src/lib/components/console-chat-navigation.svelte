<script lang="ts">
import { resolve } from '$app/paths'
import { page } from '$app/state'
import CheckIcon from '@lucide/svelte/icons/check'
import HistoryIcon from '@lucide/svelte/icons/history'
import MessageSquareIcon from '@lucide/svelte/icons/message-square'
import PlusIcon from '@lucide/svelte/icons/plus'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import type { ConsoleChat } from '#lib/console-chat.svelte.js'
import * as m from '#lib/paraglide/messages.js'
import { Button, buttonVariants } from '#lib/components/ui/button/index.js'
import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'
import * as Sidebar from '#lib/components/ui/sidebar/index.js'

let {
  chat,
  active,
  mobile,
  onNavigate,
}: { chat: ConsoleChat; active: boolean; mobile: boolean; onNavigate: (event: MouseEvent) => void } = $props()

const RECENT_LIMIT = 3
let anchor = $state<HTMLLIElement | null>(null)
let open = $state(false)
const currentId = $derived(chat.snapshot.currentConversation?.id)
const recent = $derived(chat.snapshot.conversations.slice(0, RECENT_LIMIT))
const historyActive = $derived(active && page.url.searchParams.get('view') === 'history')
const selectedId = $derived(active && !historyActive ? page.url.searchParams.get('conversation') : null)
const chatActive = $derived(active && !(open && (historyActive || recent.some((item) => item.id === selectedId))))

function conversationPath(id: string): string {
  return `${chat.path}?conversation=${encodeURIComponent(id)}`
}
</script>

{#snippet menuLink(href: string, label: string, current: boolean, generating = false)}
  <DropdownMenu.Item onclick={onNavigate}>
    {#snippet child({ props })}
      <a
        {...props}
        href={resolve(href)}
        aria-current={current ? 'page' : undefined}
        data-sveltekit-reset={mobile ? false : undefined}>
        <span class="min-w-0 flex-1 truncate" title={label}>{label}</span>
        {#if generating}
          <span role="status" aria-label={m.console_chat_generating()} class="size-1.5 shrink-0 rounded-full bg-primary"
          ></span>
        {/if}
        {#if current}<CheckIcon />{/if}
      </a>
    {/snippet}
  </DropdownMenu.Item>
{/snippet}

<Sidebar.MenuItem bind:ref={anchor} class="flex items-center gap-1 group-data-[collapsible=icon]:flex-col">
  <Sidebar.MenuButton isActive={chatActive} tooltipContent={m.console_chat_chat()} class="min-w-0 max-md:min-h-11">
    {#snippet child({ props })}
      <a
        {...props}
        href={resolve(currentId ? conversationPath(currentId) : chat.path)}
        aria-label={m.console_chat_chat()}
        aria-current={chatActive ? 'page' : undefined}
        data-sveltekit-reset={mobile ? false : undefined}
        onclick={onNavigate}>
        <MessageSquareIcon />
        <span>{m.console_chat_chat()}</span>
      </a>
    {/snippet}
  </Sidebar.MenuButton>
  <DropdownMenu.Root
    bind:open
    onOpenChange={(value: boolean) => {
      if (value) void chat.start()
    }}>
    <DropdownMenu.Trigger
      class={buttonVariants({ variant: 'ghost', size: 'icon', class: 'max-md:size-11' })}
      aria-label={m.console_chat_recent()}
      title={m.console_chat_recent()}>
      <HistoryIcon />
    </DropdownMenu.Trigger>
    <DropdownMenu.Content
      customAnchor={anchor}
      side={mobile ? 'top' : 'right'}
      sideOffset={mobile ? 4 : 16}
      align="end"
      class="max-h-(--bits-dropdown-menu-content-available-height) w-64 max-w-[calc(100vw-1rem)]"
      aria-label={m.console_chat_recent()}>
      <DropdownMenu.Group>
        <DropdownMenu.Label>{m.console_chat_recent()}</DropdownMenu.Label>
        {#if chat.snapshot.loading}
          <p role="status" class="px-3 py-2 text-sm text-muted-foreground">{m.common_loading()}</p>
        {:else if chat.snapshot.loadError}
          <p role="alert" class="px-3 py-2 text-sm break-words text-destructive">
            {localizeBackendErrorMessage(chat.snapshot.loadError)}
          </p>
        {:else if !recent.length}
          <p class="px-3 py-2 text-sm text-muted-foreground">{m.console_chat_empty()}</p>
        {:else}
          {#each recent as item (item.id)}
            {@render menuLink(
              conversationPath(item.id),
              item.title,
              item.id === selectedId,
              !!chat.snapshot.generations[item.id],
            )}
          {/each}
        {/if}
        <DropdownMenu.Separator />
        {@render menuLink(chat.path + '?view=history', m.console_chat_view_more(), historyActive)}
      </DropdownMenu.Group>
    </DropdownMenu.Content>
  </DropdownMenu.Root>
  <Button
    href={resolve(chat.path)}
    variant="ghost"
    size="icon"
    class="max-md:size-11"
    aria-label={m.console_chat_new()}
    title={m.console_chat_new()}
    data-sveltekit-reset={mobile ? false : undefined}
    onclick={onNavigate}>
    <PlusIcon />
  </Button>
</Sidebar.MenuItem>
