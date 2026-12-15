<script lang="ts" generics="T extends RowData">
import type { RowData } from '@tanstack/svelte-table'
import type { Snippet } from 'svelte'
import ArrowUpDownIcon from '@lucide/svelte/icons/arrow-up-down'
import ChevronDownIcon from '@lucide/svelte/icons/chevron-down'
import * as m from '#lib/paraglide/messages.js'
import { Button } from '#lib/components/ui/button/index.js'
import type { DataTableController } from '#lib/components/ui/data-table/index.js'
import ColumnMenu from '#lib/components/ui/data-table/column-menu.svelte'
import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'

let {
  controller,
  columns,
  children,
}: { controller: DataTableController<T> | undefined; columns?: 'table' | 'grid' | 'compact'; children?: Snippet } =
  $props()
const table = $derived(controller?.getTable())
</script>

{#if table && controller && columns}
  <div data-layout={columns} class="table-action [&_button]:min-h-(--resource-control-height)">
    <ColumnMenu {table} label={m.common_table_columns()} columnLabel={controller.columnLabel} />
  </div>
{/if}
{@render children?.()}
{#if table && controller}
  <div class="[&_button]:min-h-(--resource-control-height)">
    <DropdownMenu.Root>
      <DropdownMenu.Trigger>
        {#snippet child({ props })}
          <Button {...props} variant="outline">
            <ArrowUpDownIcon data-icon="inline-start" />{m.resource_sort()}<ChevronDownIcon data-icon="inline-end" />
          </Button>
        {/snippet}
      </DropdownMenu.Trigger>
      <DropdownMenu.Content align="end">
        {#each table.getAllLeafColumns().filter((column) => column.getCanSort()) as column (column.id)}
          {@const sorted = column.getIsSorted()}
          {@const label = controller.columnLabel(column)}
          <DropdownMenu.Item
            aria-label={controller.sortAriaLabel(column)}
            onSelect={() => column.toggleSorting(undefined, true)}>
            {label}
            {#if sorted}<span class="ms-auto font-technical">
                {column.getSortIndex() + 1}
                {sorted === 'asc' ? '↑' : '↓'}
              </span>{/if}
          </DropdownMenu.Item>
        {/each}
      </DropdownMenu.Content>
    </DropdownMenu.Root>
  </div>
{/if}

<style>
@container route-page (width <= 52rem) {
  .table-action[data-layout='table'] {
    display: none;
  }
}
@container route-page (width < 48rem) {
  .table-action[data-layout='compact'] {
    display: none;
  }
}
</style>
