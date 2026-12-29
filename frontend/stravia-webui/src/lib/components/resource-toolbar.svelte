<script lang="ts" generics="T extends RowData">
import type { RowData } from '@tanstack/svelte-table'
import type { Snippet } from 'svelte'
import CheckIcon from '@lucide/svelte/icons/check'
import SearchIcon from '@lucide/svelte/icons/search'
import SlidersHorizontalIcon from '@lucide/svelte/icons/sliders-horizontal'
import XIcon from '@lucide/svelte/icons/x'
import * as m from '#lib/paraglide/messages.js'
import { cn } from '#lib/utils.js'
import ResourceCount from '#lib/components/resource-count.svelte'
import ResourceTableActions from '#lib/components/resource-table-actions.svelte'
import SearchCombobox from '#lib/components/search-combobox.svelte'
import { consumeCompositionKey } from '#lib/composition-key.js'
import { idNameOption } from '#lib/search-combobox-option.js'
import type { ResourceSearch } from '#lib/resource-search.svelte.js'
import { Button } from '#lib/components/ui/button/index.js'
import type { DataTableController } from '#lib/components/ui/data-table/index.js'
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import * as Popover from '#lib/components/ui/popover/index.js'
import * as Sheet from '#lib/components/ui/sheet/index.js'
import * as ToggleGroup from '#lib/components/ui/toggle-group/index.js'

let {
  search,
  label,
  placeholder = label,
  actions,
  table,
  columns,
  extraFilter,
  resetExtraFilter,
  searchOnly = false,
  unifiedView = false,
}: {
  search: ResourceSearch
  label: string
  placeholder?: string
  extraFilter?: Snippet
  resetExtraFilter?: () => void
  searchOnly?: boolean
  actions?: Snippet
  table?: DataTableController<T>
  columns?: 'table' | 'grid' | 'compact'
  unifiedView?: boolean
} = $props()
const id = $props.id()
let width = $state(0)
let input = $state<HTMLInputElement | null>(null)
let open = $state(false)
let composing = false
const narrow = $derived(width < 600)
const Root = $derived(narrow ? Sheet.Root : Popover.Root)
const Trigger = $derived(narrow ? Sheet.Trigger : Popover.Trigger)
const selected = $derived(search.view.selected.length)
const hasChips = $derived(!searchOnly && search.chipGroups.length > 0)
const groups = $derived(
  search.groups.filter(
    (group) =>
      group.options.length > 1 ||
      group.options.some((option) => option.quick || option.selected || (group.picker && option.count < search.total)),
  ),
)

function inputKeydown(event: KeyboardEvent) {
  if (consumeCompositionKey(event, composing)) return
  if (
    event.key !== 'Escape' ||
    open ||
    event.defaultPrevented ||
    event.altKey ||
    event.metaKey ||
    event.ctrlKey ||
    event.shiftKey
  )
    return
  event.stopPropagation()
  event.preventDefault()
  if (search.view.query) search.view.query = ''
  else input?.blur()
}

function focusShortcut(event: KeyboardEvent) {
  if (
    event.defaultPrevented ||
    event.altKey ||
    event.metaKey ||
    event.ctrlKey ||
    event.shiftKey ||
    event.isComposing ||
    event.keyCode === 229 ||
    open
  )
    return
  if (event.key !== '/' || !input?.getClientRects().length || !(event.target instanceof Element)) return
  if (
    event.target.closest(
      'input,textarea,select,canvas,[contenteditable]:not([contenteditable=false]),[data-no-shortcut],[role=textbox],[role=combobox],[role=dialog],[role=alertdialog],[role=menu]',
    )
  )
    return
  event.preventDefault()
  input.focus()
}

// Results can scroll in the shell (narrow list) or in the table's viewport.
function rememberPosition(node: HTMLElement) {
  const view = search.view
  const main = node.closest<HTMLElement>('.shell-main')
  if (!main) return
  const frame = requestAnimationFrame(() => {
    const viewport = main.querySelector<HTMLElement>('[data-slot="data-table-viewport"] [data-scroll-area-viewport]')
    if (view.mainTop) main.scrollTop = view.mainTop
    if (view.tableTop && viewport) viewport.scrollTop = view.tableTop
  })
  function save(event: Event) {
    if (event.target === main && main) view.mainTop = main.scrollTop
    if (
      event.target instanceof HTMLElement &&
      event.target.matches('[data-slot="data-table-viewport"] [data-scroll-area-viewport]')
    )
      view.tableTop = event.target.scrollTop
  }
  main.addEventListener('scroll', save, true)
  return () => {
    cancelAnimationFrame(frame)
    main.removeEventListener('scroll', save, true)
  }
}
</script>

<svelte:window onkeydown={focusShortcut} />

{#snippet choices(group: ResourceSearch['groups'][number], inPanel = false)}
  {@const options = inPanel && group.picker ? group.options.filter((option) => option.selected) : group.options}
  <ToggleGroup.Root
    type="multiple"
    variant="filter"
    size="chip"
    spacing={2}
    rovingFocus={false}
    class={inPanel ? 'max-w-full flex-wrap' : 'contents'}
    aria-label={group.label}
    bind:value={() => group.selected, (ids: string[]) => search.setGroup(group, ids)}>
    {#each options as option (option.id)}
      <ToggleGroup.Item
        value={option.id}
        aria-label={option.label + ' ' + option.count}
        class={cn(
          inPanel ? (narrow ? 'min-h-10' : 'min-h-7') : 'min-h-(--resource-condition-height)',
          narrow && !inPanel && 'px-1.5',
        )}
        disabled={!option.count && !option.selected}>
        <span class="min-w-0 wrap-anywhere">{option.label}</span>
        <span class="font-technical tabular-nums">{option.count}</span>
        {#if option.selected}
          {#if inPanel}<CheckIcon data-icon="inline-end" />{:else}<XIcon data-icon="inline-end" />{/if}
        {/if}
      </ToggleGroup.Item>
    {/each}
  </ToggleGroup.Root>
{/snippet}

{#snippet chipList()}
  {#if hasChips}
    {#each search.chipGroups as group (group.id)}
      {@render choices(group)}
    {/each}
  {/if}
  {#if search.active}
    <Button size="xs" variant="link" class={narrow ? 'px-0.5' : undefined} onclick={search.clear}>
      {m.common_clear()}
    </Button>
  {/if}
{/snippet}

{#snippet panel()}
  <div class="flex flex-wrap items-center gap-2 border-b px-4 py-2.5">
    {#if narrow}<Sheet.Title>{m.resource_filter()}</Sheet.Title>{:else}<h2
        class="font-structural text-sm font-semibold">
        {m.resource_filter()}
      </h2>{/if}
    <div class="ms-auto flex items-center gap-2">
      {#if narrow && table}
        <ResourceTableActions controller={table} columns={columns === 'grid' ? columns : undefined} />
      {/if}
      <Button size="icon" variant="ghost" aria-label={m.common_close()} onclick={() => (open = false)}>
        <XIcon />
      </Button>
    </div>
  </div>
  <div class="flex min-h-0 flex-col gap-4 overflow-y-auto overscroll-contain p-4">
    {@render extraFilter?.()}
    {#each groups as group (group.id)}
      <div class="flex min-w-0 flex-col gap-1.5">
        <h3 class="text-xs font-medium">{group.label}</h3>
        {#if group.picker}
          <SearchCombobox
            id={id + '-' + group.id}
            value=""
            placeholder={group.picker.placeholder}
            ariaLabel={group.picker.placeholder}
            emptyText={group.picker.emptyText}
            options={group.options
              .filter((option) => !option.selected)
              .map((option) => ({
                ...idNameOption({ id: option.id, name: option.label }),
                label: option.label + ' ' + option.count,
                disabled: !option.count,
              }))}
            onValueChange={(value) => {
              const option = group.options.find((option) => option.id === value)
              if (option) search.toggle(option)
            }} />
        {/if}
        {#if !group.picker || group.selected.length}
          {@render choices(group, true)}
        {/if}
      </div>
    {/each}
  </div>
  <div
    class="flex shrink-0 flex-wrap items-center justify-between gap-2 border-t px-4 pt-3 pb-[calc(0.75rem+env(safe-area-inset-bottom))]">
    <Button
      variant="ghost"
      disabled={!selected && !resetExtraFilter}
      onclick={() => {
        search.reset()
        if (resetExtraFilter) {
          // 外部条件可能切换搜索范围；同时清除切换后恢复的筛选。
          resetExtraFilter()
          search.reset()
        }
      }}>
      {m.resource_reset()}
    </Button>
    <Button onclick={() => (open = false)}>{m.resource_view({ count: search.rows.length })}</Button>
  </div>
{/snippet}

<div
  bind:clientWidth={width}
  {@attach rememberPosition}
  class="resource-toolbar flex min-w-0 flex-wrap items-center gap-2"
  class:narrow>
  <div
    class={cn(
      'search-controls flex min-w-0 flex-[1_0_min(100%,14rem)] items-center gap-2 @3xl/route-page:max-w-[26rem]',
      narrow && 'basis-44',
    )}>
    {#key search.view}
      <InputGroup.Root
        aria-label={label}
        class={cn('@container/search', narrow ? 'h-9' : 'h-(--resource-control-height)')}>
        <InputGroup.Input
          class="text-sm"
          bind:ref={input}
          value={search.view.query}
          aria-label={label}
          aria-keyshortcuts="/"
          {placeholder}
          autocomplete="off"
          onkeydown={inputKeydown}
          onblur={() => (composing = false)}
          oncompositionstart={() => (composing = true)}
          oncompositionend={() => {
            composing = false
            if (input) search.view.query = input.value
          }}
          oninput={(event: Event) => {
            if (input && !composing && !(event instanceof InputEvent && event.isComposing))
              search.view.query = input.value
          }} />
        <InputGroup.Addon><SearchIcon /></InputGroup.Addon>
        {#if search.view.query}
          <InputGroup.Addon align="inline-end">
            <InputGroup.Button
              size="icon-sm"
              aria-label={m.resource_clear_search()}
              onclick={() => {
                search.view.query = ''
                input?.focus()
              }}>
              <XIcon />
            </InputGroup.Button>
          </InputGroup.Addon>
        {:else if !narrow}
          <InputGroup.Addon align="inline-end" class="hidden @3xs/search:flex">
            <kbd class="rounded-sm border bg-muted px-1.5 text-xs">/</kbd>
          </InputGroup.Addon>
        {/if}
      </InputGroup.Root>
    {/key}
    {#if !searchOnly && (extraFilter || groups.length || (narrow && table))}
      <Root bind:open>
        <Trigger>
          {#snippet child({ props })}
            <Button
              {...props}
              aria-label={m.resource_filter()}
              variant="outline"
              class={cn('px-2', narrow ? 'h-9 min-w-9' : 'h-(--resource-control-height)')}
              data-selected={selected > 0}>
              <SlidersHorizontalIcon />
              {#if !narrow}{m.resource_filter()}{/if}
              {#if selected}<span class="rounded-sm bg-brand px-1 text-xs text-brand-foreground tabular-nums">
                  {selected}
                </span>{/if}
            </Button>
          {/snippet}
        </Trigger>
        {#if narrow}
          <Sheet.Content
            side="bottom"
            aria-describedby={undefined}
            class="max-h-[85svh] rounded-t-xl"
            showCloseButton={false}>
            {@render panel()}
          </Sheet.Content>
        {:else}
          <Popover.Content
            align="start"
            aria-label={m.resource_filter()}
            class="max-h-[min(85svh,var(--bits-popover-content-available-height))] w-[23rem] gap-0 rounded-xl p-0 shadow-popover"
            sideOffset={8}
            collisionPadding={12}>
            {@render panel()}
          </Popover.Content>
        {/if}
      </Root>
    {/if}
  </div>
  {#if unifiedView && !narrow}
    {#if hasChips || search.active}
      <div class="flex max-w-full flex-wrap items-center gap-2">
        {@render chipList()}
      </div>
    {/if}
    {#if table || actions}
      <div class="ms-auto flex flex-wrap items-center gap-2">
        {#if table}
          <ResourceTableActions controller={table} {columns} unified children={actions} />
        {:else}
          {@render actions?.()}
        {/if}
      </div>
    {/if}
  {:else}
    {#if table && !narrow}
      <ResourceTableActions controller={table} {columns} children={actions} />
    {:else}
      {@render actions?.()}
    {/if}
    {#if hasChips || search.active || !unifiedView}
      <div class={narrow && hasChips ? 'mt-0.5 flex w-full flex-wrap items-center gap-1.5' : 'contents'}>
        {#if hasChips || search.active}
          <div class={narrow ? 'contents' : 'flex max-w-full flex-wrap items-center gap-2'}>
            {@render chipList()}
          </div>
        {/if}
        {#if !unifiedView}
          <ResourceCount {search} class={cn('ms-auto whitespace-nowrap', narrow && 'text-[0.6875rem]')} />
        {/if}
      </div>
    {/if}
  {/if}
</div>

<style>
@container route-page (width > 52rem) {
  :global([data-resource='comparison']) .resource-toolbar {
    column-gap: 0.75rem;
  }
  :global([data-resource='comparison']) .search-controls {
    max-width: 22rem;
    gap: 0.375rem;
  }
}

.resource-toolbar.narrow {
  --resource-condition-height: 2rem;
}

.resource-toolbar :global(button[data-selected='true']) {
  background: var(--accent);
  color: var(--accent-foreground);
}
</style>
