import * as m from '#lib/paraglide/messages.js'
import { untrack } from 'svelte'
import { useQueryClient, type QueryClient } from '@tanstack/svelte-query'

/** Options have stable, scope-local IDs. Return no value for unknown facts, and distinct IDs for multi-valued fields. */
export interface ResourceFilter<T> {
  id: string
  label: string
  /** Offer a searchable add control and removable selections instead of inline choices. */
  picker?: { placeholder: string; emptyText: string }
  options: readonly { id: string; label: string; quick?: boolean }[]
  values: (row: T) => string | readonly string[] | null | undefined
}

/** Expose independent administrative status only when the scope contains both states. */
export function enabledFilter<T>(rows: T[], enabled: (row: T) => boolean): ResourceFilter<T> {
  return {
    id: 'enabled',
    label: m.common_status(),
    values: (row) => String(enabled(row)),
    options: [
      { id: 'true', label: m.common_enabled_status() },
      { id: 'false', label: m.common_disabled_status() },
    ].filter((option) => rows.some((row) => String(enabled(row)) === option.id)),
  }
}

interface Selection {
  group: string
  id: string
  label: string
}

interface FilterOption extends Selection {
  quick?: boolean
  selected: boolean
  count: number
}

interface FilterGroup {
  id: string
  label: string
  picker?: ResourceFilter<unknown>['picker']
  options: FilterOption[]
  selected: string[]
}

class View {
  query = $state('')
  selected = $state.raw<Selection[]>([])
  mainTop = 0
  tableTop = 0
  pagination?: { pageIndex: number; pageSize: number }

  constructor(previous?: View) {
    // 主动重访沿用最近条件；后续编辑不能改写前一条历史。选项和分页均按整值替换。
    if (!previous) return
    this.query = previous.query
    this.selected = previous.selected
    this.mainTop = previous.mainTop
    this.tableTop = previous.tableTop
    this.pagination = previous.pagination
  }
}

// Memory only: never put a typed search, even an unsuccessful one, into history or preferences.
const views = new WeakMap<QueryClient, { scope: string; key?: string; view: View }[]>()
function viewFor(client: QueryClient, scope: string) {
  const key = window.navigation?.currentEntry?.key
  const recent = views.get(client) ?? []
  const index = recent.findIndex((entry) => entry.scope === scope && entry.key === key)
  const entry =
    index === -1
      ? { scope, key, view: untrack(() => new View(recent.findLast((item) => item.scope === scope)?.view)) }
      : recent.splice(index, 1)[0]
  if (recent.length >= 32) recent.shift()
  recent.push(entry)
  views.set(client, recent)
  return entry.view
}

function normalize(text: string) {
  return text.normalize('NFKC').toLowerCase().trim().replace(/\s+/gu, ' ')
}

/**
 * Create in component setup. Supply a unique resource/workspace/project/source/tab scope,
 * its complete authorized rows (before sorting or paging), and only safe search fields.
 * Selection, counts and matching rows follow the current scope synchronously. No IO.
 */
export function createResourceSearch<T>(config: {
  scope: () => string
  rows: () => T[]
  text: (row: T) => string
  filters: () => ResourceFilter<T>[]
}) {
  const client = useQueryClient()
  const view = $derived(viewFor(client, config.scope()))
  const rows = $derived.by(config.rows)
  const filters = $derived.by(config.filters)
  const terms = $derived(normalize(view.query))
  const text = $derived(rows.map((row) => normalize(config.text(row))))
  const facets = $derived(
    rows.map((row) =>
      filters.map((group) => {
        const value = group.values(row)
        return value == null ? [] : typeof value === 'string' ? [value] : value
      }),
    ),
  )
  const result = $derived.by(() => {
    const selected = Map.groupBy(view.selected, (item) => item.group)
    const counts = filters.map((): Record<string, number> => Object.create(null) as Record<string, number>)
    const words = terms ? terms.split(' ') : []
    const matched: T[] = []
    // An absent selected facet cannot match. Don't broaden results during a refresh.
    const missingGroup = view.selected.some((item) => !filters.some((group) => group.id === item.group))
    const rowCount = missingGroup ? 0 : rows.length
    // Missing exactly one group still contributes to that group's alternatives.
    rows: for (let i = 0; i < rowCount; i++) {
      if (words.length && !words.every((word) => text[i].includes(word))) continue
      const fields = facets[i]
      let failed = -1
      for (let g = 0; g < fields.length; g++) {
        const options = selected.get(filters[g].id)
        if (!options || options.some((option) => fields[g].includes(option.id))) continue
        if (failed !== -1) continue rows
        failed = g
      }
      if (failed === -1) matched.push(rows[i])
      for (let g = 0; g < fields.length; g++) {
        if (failed !== -1 && g !== failed) continue
        for (const id of fields[g]) counts[g][id] = (counts[g][id] ?? 0) + 1
      }
    }
    const groups: FilterGroup[] = filters.map((group, index) => {
      const ids = selected.get(group.id)?.map((item) => item.id) ?? []
      return {
        id: group.id,
        label: group.label,
        picker: group.picker,
        selected: ids,
        options: group.options.map((option) => ({
          ...option,
          group: group.id,
          selected: ids.includes(option.id),
          count: counts[index][option.id] ?? 0,
        })),
      }
    })
    // A refresh can remove an option (or its whole group). Keep it removable in both views.
    for (const [id, items] of selected) {
      let group = groups.find((candidate) => candidate.id === id)
      if (!group) {
        group = { id, label: m.resource_filter(), options: [], selected: items.map((item) => item.id) }
        groups.push(group)
      }
      for (const item of items) {
        if (!group.options.some((option) => option.id === item.id))
          group.options.push({ ...item, selected: true, count: 0 })
      }
    }
    return { matched, groups }
  })
  const chipGroups = $derived.by(() => {
    const visible: FilterGroup[] = []
    for (const group of result.groups) {
      const options = group.options.filter((option) => option.quick || option.selected)
      if (options.length) visible.push({ ...group, options })
    }
    return visible
  })
  return {
    get view() {
      return view
    },
    get rows() {
      return result.matched
    },
    get total() {
      return rows.length
    },
    get groups() {
      return result.groups
    },
    get chipGroups() {
      return chipGroups
    },
    get active() {
      return Boolean(terms || view.selected.length)
    },
    /** Replace one facet's selected IDs from either control, leaving every other facet untouched. */
    setGroup(group: FilterGroup, ids: string[]) {
      const next = view.selected.filter((item) => item.group !== group.id)
      for (const id of ids) {
        const option = group.options.find((option) => option.id === id)
        if (option) next.push({ group: group.id, id, label: option.label })
      }
      view.selected = next
    },
    toggle({ group, id, label }: Selection) {
      const remaining = view.selected.filter((item) => item.group !== group || item.id !== id)
      if (remaining.length === view.selected.length) remaining.push({ group, id, label })
      view.selected = remaining
    },
    reset: () => {
      view.selected = []
    },
    clear: () => {
      view.query = ''
      view.selected = []
    },
  }
}

/** Read-only result lists and shared keyword/selection actions for resource toolbars. */
export type ResourceSearch = ReturnType<typeof createResourceSearch>
