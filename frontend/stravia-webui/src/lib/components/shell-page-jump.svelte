<script lang="ts">
import { resolve } from '$app/paths'
import CheckIcon from '@lucide/svelte/icons/check'
import SearchIcon from '@lucide/svelte/icons/search'
import { isMacOsPlatform } from '#lib/desktop-worker.js'
import * as m from '#lib/paraglide/messages.js'
import { Button } from './ui/button/index.js'
import * as Command from './ui/command/index.js'
import * as Popover from './ui/popover/index.js'

let {
  open = $bindable(false),
  items,
  compact,
}: {
  open: boolean
  compact: boolean
  items: { href: string; label: () => string; icon: typeof SearchIcon; current: boolean }[]
} = $props()

const shortcut = isMacOsPlatform() ? '⌘ K' : 'Ctrl K'
let input = $state<HTMLInputElement | null>(null)
</script>

<Popover.Root bind:open>
  <Popover.Trigger>
    {#snippet child({ props })}
      <Button
        {...props}
        variant="ghost"
        aria-label={m.app_shell_jump()}
        aria-keyshortcuts="Control+k Meta+k"
        title={`${m.app_shell_jump()} (${shortcut})`}
        class={[
          'size-(--shell-target) px-0',
          !compact &&
            'w-[clamp(11.5rem,16vw,15rem)] justify-start border-sidebar-border bg-background/70 px-2.5 text-muted-foreground',
        ]}>
        <SearchIcon />
        {#if !compact}
          <span class="truncate">{m.app_shell_jump()}</span>
          <kbd
            class="ms-auto shrink-0 rounded border border-sidebar-border bg-background px-1.5 font-technical text-xs">
            {shortcut}
          </kbd>
        {/if}
      </Button>
    {/snippet}
  </Popover.Trigger>
  <Popover.Content
    align="end"
    aria-label={m.app_shell_jump()}
    class="w-88 max-w-[calc(100vw-1rem)] p-0"
    onOpenAutoFocus={(event: Event) => {
      event.preventDefault()
      input?.focus()
    }}>
    <Command.Root
      label={m.app_shell_jump()}
      filter={(_: string, query: string, keywords?: string[]) =>
        keywords?.some((label) => label.toLowerCase().includes(query.trim().toLowerCase())) ? 1 : 0}>
      <Command.Input bind:ref={input} placeholder={m.app_shell_jump()} aria-label={m.app_shell_jump()} />
      <Command.List class="max-h-[min(22rem,calc(var(--bits-popover-content-available-height)-3.5rem))]">
        <Command.Empty>{m.app_shell_jump_empty()}</Command.Empty>
        <Command.Group>
          {#each items as item (item.href)}
            {@const label = item.label()}
            <Command.LinkItem
              class="max-md:min-h-11 any-pointer-coarse:min-h-11"
              href={resolve(item.href)}
              value={item.href}
              keywords={[label]}
              aria-current={item.current ? 'page' : undefined}
              onSelect={() => (open = false)}>
              <item.icon />
              <span class="truncate">{label}</span>
              {#if item.current}<CheckIcon class="ms-auto text-primary" />{/if}
            </Command.LinkItem>
          {/each}
        </Command.Group>
      </Command.List>
    </Command.Root>
  </Popover.Content>
</Popover.Root>
