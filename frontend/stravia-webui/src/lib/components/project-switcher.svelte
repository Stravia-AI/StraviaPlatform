<script lang="ts">
import { page } from '$app/state'
import { resolve } from '$app/paths'
import { createQuery } from '@tanstack/svelte-query'
import CheckIcon from '@lucide/svelte/icons/check'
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
import { Button } from './ui/button/index.js'
import * as Popover from './ui/popover/index.js'
import * as Sidebar from './ui/sidebar/index.js'

let {
  id,
  name,
  active,
  mobile,
  onselect,
}: {
  id: string
  name: string
  active: ReturnType<typeof projectNavigation>['active'] | undefined
  mobile: boolean
  onselect: () => void
} = $props()
let open = $state(false)
let searchInput = $state<HTMLInputElement | null>(null)
let search = $state('')
let recent = $state.raw<string[]>([])
const label = $derived(`${m.projects_switch()}: ${name}`)
const projects = createQuery(() => ({
  queryKey: ['projects'],
  queryFn: admin.projects.list,
  enabled: open,
  staleTime: 0,
}))
const term = $derived(search.trim().toLowerCase())
const matches = $derived.by(() => {
  const items = projects.data ?? []
  if (term) return items.filter((project) => projectSearchText(project).toLowerCase().includes(term))
  return recent.map((key) => items.find((item) => item.id === key)).filter((item) => item !== undefined)
})

function toggle(next: boolean) {
  if (next) {
    search = ''
    recent = [id, ...recentProjectIds().filter((key) => key !== id)]
  }
  open = next
}
function select() {
  open = false
  onselect()
}
</script>

<Popover.Root bind:open={() => open, toggle}>
  <Popover.Trigger>
    {#snippet child({ props })}
      <Sidebar.MenuButton {...props} aria-label={label} tooltipContent={label}>
        <FolderKanbanIcon />
        <span class="flex min-w-0 flex-1 items-center gap-2 font-medium">
          <span class="flex-1 truncate">{name}</span><ChevronsUpDownIcon
            class="size-4 shrink-0 text-muted-foreground" />
        </span>
      </Sidebar.MenuButton>
    {/snippet}
  </Popover.Trigger>
  <Popover.Content
    onOpenAutoFocus={(event: Event) => {
      event.preventDefault()
      searchInput?.focus()
    }}
    align="start"
    aria-label={m.projects_switch()}
    class="max-h-[min(70dvh,var(--bits-popover-content-available-height))] max-w-[calc(100vw-1rem)]">
    <Input
      bind:ref={searchInput}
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
      {#if !term}<p class="px-2 text-xs text-muted-foreground">{m.projects_recent()}</p>{/if}
      <div class="min-h-0 overflow-y-auto">
        {#each matches as item (item.id)}
          <a
            class="flex min-h-9 items-center gap-2 rounded-md px-2 hover:bg-accent focus-visible:bg-accent aria-current:font-medium aria-current:text-primary"
            aria-current={item.id === id ? 'true' : undefined}
            href={resolve(
              item.id === id
                ? page.url.pathname + page.url.search + page.url.hash
                : projectSwitchPath(item.id, active, page.url.searchParams),
            )}
            data-sveltekit-reset={mobile ? false : undefined}
            onclick={select}>
            <span class="flex-1 truncate">{item.name}</span>
            {#if item.id === id}<CheckIcon class="size-4" />{/if}
          </a>
        {:else}
          <p class="px-2 text-muted-foreground">{m.projects_no_matches()}</p>
        {/each}
      </div>
    {/if}
    <div class="grid border-t pt-1">
      <Button
        variant="ghost"
        class="justify-start"
        href="/projects"
        data-sveltekit-reset={mobile ? false : undefined}
        onclick={select}>
        <FolderKanbanIcon />{m.projects_all()}
      </Button>
      <Button
        variant="ghost"
        class="justify-start"
        href="/projects?create=1"
        data-sveltekit-reset={mobile ? false : undefined}
        onclick={select}>
        <PlusIcon />{m.projects_create()}
      </Button>
    </div>
  </Popover.Content>
</Popover.Root>
