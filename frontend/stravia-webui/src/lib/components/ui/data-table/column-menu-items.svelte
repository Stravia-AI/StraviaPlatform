<script lang="ts" generics="TData extends RowData">
import type { Column, RowData } from '@tanstack/svelte-table'

import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'
import { dataTableFeatures, type DataTable } from './data-table.js'

interface Props {
  table: DataTable<TData>
  label: string
  columnLabel: (column: Column<typeof dataTableFeatures, TData, unknown>) => string
}

let { table, label, columnLabel }: Props = $props()

const columns = $derived(table.getAllLeafColumns().filter((column) => column.getCanHide()))
</script>

{#if columns.length > 0}
  <DropdownMenu.Group>
    <DropdownMenu.Label>{label}</DropdownMenu.Label>
    {#each columns as column (column.id)}
      <DropdownMenu.CheckboxItem
        bind:checked={() => column.getIsVisible(), (value) => column.toggleVisibility(Boolean(value))}>
        {columnLabel(column)}
      </DropdownMenu.CheckboxItem>
    {/each}
  </DropdownMenu.Group>
{/if}
