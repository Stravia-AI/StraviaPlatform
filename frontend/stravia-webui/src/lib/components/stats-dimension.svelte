<script lang="ts" generics="T extends RowData">
import type { Snippet } from 'svelte'
import type { RowData, RowSelectionState, SortingState } from '@tanstack/svelte-table'
import { DataTable, type DataTableCell, type DataTableColumn } from '#lib/components/ui/data-table/index.js'
import { getDataTableLabels } from '#lib/data-table-labels.js'
import { sortStatsRows, visibleStatsRows, type StatsSortValue } from '#lib/stats-table.js'
import {
  applyStatsSelectionChange,
  toggleStatsSelection,
  type StatsSelectionState,
  type StatsSelectionDimension,
} from '#lib/stats-workers.js'

interface Props {
  dimension: StatsSelectionDimension
  rows: T[]
  columns: DataTableColumn<T>[]
  ariaLabel: string
  getRowId: (row: T) => string
  rowSelectable: (row: T) => boolean
  cellClass?: (cell: DataTableCell<T>) => string | undefined
  sortValues: Readonly<Record<string, (row: T) => StatsSortValue>>
  sorting: SortingState
  showAll: boolean
  selection: StatsSelectionState
  readOnly?: boolean
  mobile: Snippet<[T]>
}
let {
  dimension,
  rows,
  columns,
  ariaLabel,
  getRowId,
  rowSelectable,
  cellClass,
  sortValues,
  sorting = $bindable(),
  showAll,
  selection = $bindable(),
  readOnly = false,
  mobile,
}: Props = $props()
const labels = $derived(getDataTableLabels())
const sorted = $derived(sorting.length ? sortStatsRows(rows, sorting, sortValues) : rows)
const visible = $derived(showAll ? sorted : visibleStatsRows(sorted, false))
// 表格不渲染复选框列，选中态由行底色（加 aria-selected / aria-pressed）表达；
// `data-[state=selected]` 变体只命中被选中的行，所以对所有行返回同一个类即可。
const selectedRowClass = (): string => 'data-[state=selected]:bg-accent'
function replaceSelection(next: RowSelectionState): void {
  selection = applyStatsSelectionChange(selection, dimension, next)
}
function toggle(id: string): void {
  selection = toggleStatsSelection(selection, dimension, id, !selection[dimension][id])
}
</script>

<div class="route-desktop-table">
  <DataTable
    data={visible}
    {columns}
    {labels}
    {getRowId}
    {ariaLabel}
    {cellClass}
    manualSorting
    bind:sorting
    selectionMode={readOnly ? 'none' : 'multiple'}
    showSelectionControl={false}
    metaKeySelection={false}
    {rowSelectable}
    rowClass={selectedRowClass}
    bind:rowSelection={() => selection[dimension], replaceSelection} />
</div>
<div class="route-mobile-list">
  {#each visible as row (getRowId(row))}
    {@const id = getRowId(row)}
    {#if !readOnly && rowSelectable(row)}
      {@const selected = selection[dimension][id] === true}
      <div
        class={['route-mobile-row cursor-pointer wrap-anywhere', selected && 'bg-accent']}
        role="button"
        tabindex="0"
        aria-pressed={selected}
        onclick={() => toggle(id)}
        onkeydown={(event) => {
          if (event.key !== 'Enter' && event.key !== ' ') return
          event.preventDefault()
          toggle(id)
        }}>
        {@render mobile(row)}
      </div>
    {:else}
      <div class="route-mobile-row wrap-anywhere">{@render mobile(row)}</div>
    {/if}
  {/each}
</div>
