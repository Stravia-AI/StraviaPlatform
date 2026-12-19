<script lang="ts">
import { page } from '$app/state'
import { resolve } from '$app/paths'
import { createQuery } from '@tanstack/svelte-query'
import CheckIcon from '@lucide/svelte/icons/check'
import type { ProjectIcon } from '#lib/types.js'
import ProjectGlyph from './project-icon.svelte'
import type { Snippet } from 'svelte'
import FolderKanbanIcon from '@lucide/svelte/icons/folder-kanban'
import ChevronsUpDownIcon from '@lucide/svelte/icons/chevrons-up-down'
import PlusIcon from '@lucide/svelte/icons/plus'
import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import * as m from '#lib/paraglide/messages.js'
import { projectSearchText, recentProjectIds } from '#lib/project-selection.js'
import { projectSwitchPath, type projectNavigation } from '#lib/project-navigation.js'
import RequestFailure from './request-failure.svelte'
import { Input } from './ui/input/index.js'
import * as Item from './ui/item/index.js'
import { Button } from './ui/button/index.js'
import * as Popover from './ui/popover/index.js'

let {
  id,
  name,
  icon,
  active,
  mobile,
  tenant,
  identity,
}: {
  id: string
  name: string
  icon?: ProjectIcon
  active: ReturnType<typeof projectNavigation>['active']
  mobile: boolean
  tenant?: string
  identity?: Snippet
} = $props()
let open = $state(false)
let searchInput = $state<HTMLInputElement | null>(null)
let search = $state('')
let recent = $state.raw<string[]>([])
const label = $derived(`${m.projects_switch()}: ${name}`)
const address = $derived(page.shallow?.url ?? page.url)
const projects = createQuery(() => ({
  queryKey: ['projects'],
  queryFn: admin.projects.list,
  enabled: open,
  staleTime: 0,
}))
const term = $derived(search.trim().toLowerCase())
const matches = $derived.by(() => {
  const items = projects.data ?? []
  if (term)
    return [{ label: null, items: items.filter((project) => projectSearchText(project).toLowerCase().includes(term)) }]
  const visits = recent.map((key) => items.find((item) => item.id === key)).filter((item) => item !== undefined)
  const others = items.filter((item) => !recent.includes(item.id))
  return [
    { label: m.projects_recent(), items: visits },
    { label: m.projects_other(), items: others },
  ].filter((group) => group.items.length)
})

function toggle(next: boolean) {
  if (next) {
    search = ''
    recent = [id, ...recentProjectIds().filter((key) => key !== id)]
  }
  open = next
}
</script>

<Popover.Root bind:open={() => open, toggle}>
  <Popover.Trigger>
    {#snippet child({ props })}
      <Button
        {...props}
        variant="ghost"
        aria-label={tenant ? `${label} — ${tenant}` : label}
        title={label}
        class={[
          'h-(--shell-target) min-w-0 max-w-full',
          mobile
            ? 'justify-start gap-1 px-0'
            : 'border-sidebar-border bg-background/75 px-2 text-sidebar-foreground hover:border-sidebar-primary focus-visible:border-sidebar-primary aria-expanded:border-sidebar-primary',
        ]}>
        {#if mobile}
          <span class="min-w-0 truncate text-base" aria-current="page">{active.label()}</span>
        {:else}
          <span
            class="grid size-6 shrink-0 place-items-center rounded-md bg-sidebar-primary text-sidebar-primary-foreground">
            <ProjectGlyph {icon} class="size-4" />
          </span>
          {#if tenant}
            <span class="min-w-0 truncate font-medium">{tenant}</span>
            <span aria-hidden="true" class="text-muted-foreground">/</span>
          {/if}
          <span class="min-w-0 truncate font-semibold">{name}</span>
        {/if}
        <ChevronsUpDownIcon class="text-muted-foreground" />
      </Button>
    {/snippet}
  </Popover.Trigger>
  <Popover.Content
    onOpenAutoFocus={(event: Event) => {
      event.preventDefault()
      searchInput?.focus()
    }}
    align="start"
    aria-label={m.projects_switch()}
    class="w-80 max-h-[min(70dvh,var(--bits-popover-content-available-height))] max-w-[calc(100vw-1rem)] overflow-y-auto overscroll-contain">
    {#if mobile}<p class="truncate px-1 text-sm font-medium" title={name}>{name}</p>{/if}
    {#if identity || tenant}
      <div class="flex shrink-0 items-center justify-between gap-2 border-b px-1 pb-2">
        {@render identity?.()}
        {#if tenant}<span class="min-w-0 truncate text-xs text-muted-foreground">{tenant}</span>{/if}
      </div>
    {/if}
    <Input
      bind:ref={searchInput}
      class="shrink-0"
      type="search"
      aria-label={m.projects_search()}
      placeholder={m.projects_search()}
      bind:value={search} />
    {#if projects.isError}
      <RequestFailure
        title={m.projects_list_failed()}
        message={localizeBackendErrorMessage(projects.error)}
        retry={() => projects.refetch()}
        retrying={projects.isFetching} />
    {:else if projects.isPending}
      <p role="status">{m.common_loading()}</p>
    {:else if !projects.data?.length}
      <p>{m.projects_none_available()}</p>
    {:else}
      <div class="overflow-y-auto has-[a]:min-h-20 [@media(max-height:24rem)]:shrink-0">
        {#each matches as group (group.label)}
          {#if group.label}<p class="px-2 py-1 text-xs text-muted-foreground">{group.label}</p>{/if}
          {#each group.items as item (item.id)}
            <Item.Root
              size="xs"
              class="min-h-11 flex-nowrap px-2 py-1.5 hover:bg-accent focus-visible:bg-accent aria-current:bg-accent aria-current:font-medium aria-current:text-accent-foreground md:min-h-9 any-pointer-coarse:min-h-11">
              {#snippet child({ props })}
                <a
                  {...props}
                  aria-current={item.id === id ? 'true' : undefined}
                  href={resolve(
                    item.id === id
                      ? address.pathname + address.search + address.hash
                      : projectSwitchPath(item.id, active, address.searchParams),
                  )}
                  data-sveltekit-reset={mobile ? false : undefined}
                  onclick={() => (open = false)}>
                  <Item.Media variant="icon"><ProjectGlyph icon={item.icon} class="size-4" /></Item.Media>
                  <Item.Content class="min-w-0 wrap-anywhere">{item.name}</Item.Content>
                  {#if item.id === id}<CheckIcon class="size-4 shrink-0" />{/if}
                </a>
              {/snippet}
            </Item.Root>
          {:else}
            <p class="px-2 text-muted-foreground">{m.projects_no_matches()}</p>
          {/each}
        {/each}
      </div>
    {/if}
    <div class="grid shrink-0 border-t pt-1">
      <Button
        variant="ghost"
        class="justify-start max-md:min-h-11 any-pointer-coarse:min-h-11"
        href="/projects"
        data-sveltekit-reset={mobile ? false : undefined}
        onclick={() => (open = false)}>
        <FolderKanbanIcon />{m.projects_all()}
      </Button>
      <Button
        variant="ghost"
        class="justify-start max-md:min-h-11 any-pointer-coarse:min-h-11"
        href="/projects?create=1"
        data-sveltekit-reset={mobile ? false : undefined}
        onclick={() => (open = false)}>
        <PlusIcon />{m.projects_create()}
      </Button>
    </div>
  </Popover.Content>
</Popover.Root>
