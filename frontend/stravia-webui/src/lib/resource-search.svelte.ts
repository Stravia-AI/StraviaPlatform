import * as m from '#lib/paraglide/messages.js'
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
class View {
  query = $state('')
  selected = $state.raw<Selection[]>([])
  mainTop = 0
  tableTop = 0
}

// Memory only: never put a typed search, even an unsuccessful one, into history or preferences.
const views = new WeakMap<QueryClient, { scope: string; view: View }[]>()
function viewFor(client: QueryClient, scope: string) {
  const recent = views.get(client) ?? []
  const index = recent.findIndex((entry) => entry.scope === scope)
  const entry = index === -1 ? { scope, view: new View() } : recent.splice(index, 1)[0]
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
    // Missing exactly one group still contributes to that group's alternatives.
    rows: for (let i = 0; i < rows.length; i++) {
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
    const groups = filters.map((group, index) => ({
      id: group.id,
      label: group.label,
      picker: group.picker,
      options: group.options.map((option) => ({
        ...option,
        group: group.id,
        selected: selected.get(group.id)?.some((item) => item.id === option.id) ?? false,
        count: counts[index][option.id] ?? 0,
      })),
    }))
    const chips = groups.flatMap((group) => group.options.filter((option) => option.quick))
    for (const group of groups)
      for (const option of group.options) if (!option.quick && option.selected) chips.push(option)
    // Keep a removable chip when a selected option disappears during a refresh.
    for (const item of view.selected) {
      if (!chips.some((chip) => chip.group === item.group && chip.id === item.id))
        chips.push({ ...item, selected: true, count: 0 })
    }
    return { matched, groups, chips }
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
    get chips() {
      return result.chips
    },
    get active() {
      return Boolean(terms || view.selected.length)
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
