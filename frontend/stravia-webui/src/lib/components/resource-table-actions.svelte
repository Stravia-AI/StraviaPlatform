<script lang="ts" generics="T extends RowData">
import type { RowData } from '@tanstack/svelte-table'
import type { Snippet } from 'svelte'
import ArrowUpDownIcon from '@lucide/svelte/icons/arrow-up-down'
import ChevronDownIcon from '@lucide/svelte/icons/chevron-down'
import Columns3Icon from '@lucide/svelte/icons/columns-3'
import * as m from '#lib/paraglide/messages.js'
import { cn } from '#lib/utils.js'
import { Button } from '#lib/components/ui/button/index.js'
import type { DataTableController } from '#lib/components/ui/data-table/index.js'
import ColumnMenu from '#lib/components/ui/data-table/column-menu.svelte'
import ColumnMenuItems from '#lib/components/ui/data-table/column-menu-items.svelte'
import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'

let {
  controller,
  columns,
  unified = false,
  children,
}: {
  controller: DataTableController<T> | undefined
  columns?: 'table' | 'grid' | 'compact'
  unified?: boolean
  children?: Snippet
} = $props()
const table = $derived(controller?.getTable())
const sortableColumns = $derived(table ? table.getAllLeafColumns().filter((column) => column.getCanSort()) : [])
const hideableColumns = $derived(table ? table.getAllLeafColumns().filter((column) => column.getCanHide()) : [])
const responsiveColumns = $derived(columns === 'table' || columns === 'compact')
</script>

{#snippet sortItems(compact = false)}
  {#if controller}
    {#each sortableColumns as column (column.id)}
      {@const sorted = column.getIsSorted()}
      {@const label = controller.columnLabel(column)}
      <DropdownMenu.Item
        class={compact ? 'py-1.5 pr-2 pl-1.5' : undefined}
        aria-label={controller.sortAriaLabel(column)}
        onSelect={() => column.toggleSorting(undefined, true)}>
        {label}
        {#if sorted}<span class="ms-auto font-technical">
            {column.getSortIndex() + 1}
            {sorted === 'asc' ? '↑' : '↓'}
          </span>{/if}
      </DropdownMenu.Item>
    {/each}
  {/if}
{/snippet}

{#snippet sortMenu()}
  <DropdownMenu.Root>
    <DropdownMenu.Trigger>
      {#snippet child({ props })}
        <Button {...props} variant="outline">
          <ArrowUpDownIcon data-icon="inline-start" />{m.resource_sort()}<ChevronDownIcon data-icon="inline-end" />
        </Button>
      {/snippet}
    </DropdownMenu.Trigger>
    <DropdownMenu.Content align="end">
      <DropdownMenu.Group>
        {@render sortItems()}
      </DropdownMenu.Group>
    </DropdownMenu.Content>
  </DropdownMenu.Root>
{/snippet}

{#if unified}
  {#if table && controller && columns && hideableColumns.length > 0}
    <div
      data-layout={columns}
      class={cn(responsiveColumns && 'table-action', '[&_button]:min-h-(--resource-control-height)')}>
      <DropdownMenu.Root>
        <DropdownMenu.Trigger>
          {#snippet child({ props })}
            <Button {...props} variant="outline">
              <Columns3Icon data-icon="inline-start" />{m.resource_table_view()}<ChevronDownIcon
                data-icon="inline-end" />
            </Button>
          {/snippet}
        </DropdownMenu.Trigger>
        <DropdownMenu.Content
          align="end"
          class="max-h-(--bits-dropdown-menu-content-available-height) w-max max-w-[calc(100vw-2rem)] min-w-48">
          {#if sortableColumns.length > 0}
            <DropdownMenu.Group>
              <DropdownMenu.Label>{m.resource_sort()}</DropdownMenu.Label>
              {@render sortItems(true)}
            </DropdownMenu.Group>
            <DropdownMenu.Separator />
          {/if}
          <ColumnMenuItems {table} label={m.common_table_columns()} columnLabel={controller.columnLabel} />
        </DropdownMenu.Content>
      </DropdownMenu.Root>
    </div>
    {#if responsiveColumns && sortableColumns.length > 0}
      <div data-layout={columns} class="sort-fallback [&_button]:min-h-(--resource-control-height)">
        {@render sortMenu()}
      </div>
    {/if}
  {:else if table && controller && sortableColumns.length > 0}
    <div class="[&_button]:min-h-(--resource-control-height)">
      {@render sortMenu()}
    </div>
  {/if}
  {@render children?.()}
{:else}
  {#if table && controller && columns}
    <div data-layout={columns} class="table-action [&_button]:min-h-(--resource-control-height)">
      <ColumnMenu {table} label={m.common_table_columns()} columnLabel={controller.columnLabel} />
    </div>
  {/if}
  {@render children?.()}
  {#if table && controller}
    <div class="[&_button]:min-h-(--resource-control-height)">
      {@render sortMenu()}
    </div>
  {/if}
{/if}

<style>
.sort-fallback {
  display: none;
}

@container route-page (width <= 52rem) {
  .table-action[data-layout='table'] {
    display: none;
  }

  .sort-fallback[data-layout='table'] {
    display: block;
  }
}

@container route-page (width < 48rem) {
  .table-action[data-layout='compact'] {
    display: none;
  }

  .sort-fallback[data-layout='compact'] {
    display: block;
  }
}
</style>
