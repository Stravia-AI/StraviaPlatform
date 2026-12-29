<script lang="ts" generics="T extends RowData">
import type { RowData } from '@tanstack/svelte-table'
import type { Snippet } from 'svelte'
import type { DataTableController } from '@dawnroof/ui/ui/data-table'
import Actions from '@dawnroof/ui/components/resource-table-actions'
import * as m from '#lib/paraglide/messages.js'
interface Props {
  controller: DataTableController<T> | undefined
  columns?: 'table' | 'grid' | 'compact'
  unified?: boolean
  children?: Snippet
}
let props: Props = $props()
</script>

<Actions
  {...props}
  labels={{ sort: m.resource_sort(), view: m.resource_table_view(), columns: m.common_table_columns() }} />
