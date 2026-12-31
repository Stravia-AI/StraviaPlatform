import { canvasLinks, type CanvasLink } from './interaction-canvas-links'
import { isActiveInteraction } from './observation-chain-visibility'
import type { InteractionSummary } from '#lib/types.js'

export function abnormal(item: InteractionSummary) {
  return item.failed_request || item.observation_gap || item.status === 'failed'
}

export interface Turn {
  item: InteractionSummary
  number: number
  parent?: Turn
  children: Turn[]
  boundary?: CanvasLink['kind']
  depth: number
}

// 只沿视觉父边走，不修改检查器使用的执行链。父节点总是先于子节点编号。
export function turnGraph(items: InteractionSummary[]) {
  const links = canvasLinks(items)
  const ordered = items.toSorted((a, b) => a.started_at - b.started_at || a.id.localeCompare(b.id))
  const turns = new Map<string, Turn>(ordered.map((item) => [item.id, { item, number: 0, depth: 0, children: [] }]))
  for (const { source, target, kind } of links) {
    const parent = turns.get(source)!
    const child = turns.get(target)!
    parent.children.push(child)
    child.parent = parent
    if (kind !== 'confirmed') {
      parent.boundary = kind
      child.boundary = kind
    }
  }
  const counts = new Map<string, number>()
  const queue: Turn[] = []
  let active: Turn | undefined
  let activePath: Turn | undefined
  let deepest: Turn | undefined
  function visit(turn: Turn, cycle: boolean) {
    const { item, parent } = turn
    turn.number = (counts.get(item.root_id) ?? 0) + 1
    counts.set(item.root_id, turn.number)
    if (cycle || parent?.depth === 0) {
      turn.depth = 0
      return
    }
    turn.depth = (parent?.depth ?? 0) + 1
    if (isActiveInteraction(item)) {
      if (!active || active.item.last_active_at <= item.last_active_at) active = turn
      if (turn.depth >= 3 && (!activePath || activePath.item.last_active_at <= item.last_active_at)) activePath = turn
    }
    if (
      !turn.children.length &&
      (!deepest ||
        deepest.depth < turn.depth ||
        (deepest.depth === turn.depth && deepest.item.last_active_at < item.last_active_at))
    )
      deepest = turn
  }
  for (const turn of turns.values()) {
    // 时间相同或乱序时先补祖先；异常环不参与折叠。
    if (turn.number) continue
    let current: Turn | undefined = turn
    while (current && current.number === 0) {
      current.number = -1
      queue.push(current)
      current = current.parent
    }
    const cycle = current?.number === -1
    while (queue.length) visit(queue.pop()!, cycle)
  }
  const endpoint = activePath ?? (deepest && deepest.depth >= 3 ? deepest : (active ?? deepest))
  return { turns, links, active, deepest, endpoint }
}

export function turnPath(end?: Turn) {
  const path: Turn[] = []
  for (let turn = end; turn?.depth; turn = turn.parent) path.push(turn)
  return path.reverse()
}

export function shortcutTarget(path: Turn[], current: string | undefined, key: string, shift: boolean) {
  const index = path.findIndex((turn) => turn.item.id === current)
  // 活跃列表可以定位到主路径以外的分支；此时从当前路径末尾继续。
  const start = index < 0 ? path.length - 1 : index
  if (key === '[' || key === ']') return path[start + (key === '[' ? -1 : 1)]?.item.id
  for (let n = 1; n <= path.length; n++) {
    const offset = start + (shift ? -n : n)
    const turn = path[((offset % path.length) + path.length) % path.length]
    if ((key === 'e' && abnormal(turn.item)) || (key === 'f' && turn.children.length > 1)) return turn.item.id
  }
}

export interface Capsule {
  id: string
  members: Turn[]
}

export function spineSession(epoch: number, expandAll = false) {
  return {
    epoch,
    expandAll,
    pins: new Set<string>(),
    hidden: new Map<string, Capsule>(),
    groups: new Map<string, string[]>(),
  }
}

export function expandGroup(session: ReturnType<typeof spineSession>, capsule: Capsule) {
  const ids = capsule.members.map((turn) => turn.item.id)
  const groups = new Map(session.groups).set(ids[0], ids)
  return { ...session, groups, pins: new Set([...session.pins, ...ids]) }
}

export function collapseGroup(session: ReturnType<typeof spineSession>, first: string) {
  const groups = new Map(session.groups)
  const pins = new Set(session.pins)
  for (const id of groups.get(first) ?? []) pins.delete(id)
  groups.delete(first)
  return { ...session, groups, pins }
}

export function updateVisiblePins(
  pins: Set<string>,
  turns: ReadonlyMap<string, Turn>,
  hidden: ReadonlyMap<string, Capsule>,
) {
  // 淘汰以完整图为准，不能用折叠或视口裁剪后的节点集合。
  for (const id of pins) if (!turns.has(id)) pins.delete(id)
  for (const id of turns.keys()) if (!hidden.has(id)) pins.add(id)
}

export function projectSpines(
  graph: ReturnType<typeof turnGraph>,
  options: {
    latestId?: string
    selectedId?: string
    revealed: ReadonlySet<string>
    filtering: boolean
    pins: ReadonlySet<string>
    expandAll: boolean
    groups?: ReadonlyMap<string, string[]>
  },
) {
  const { turns } = graph
  const hidden = new Map<string, Capsule>()
  const capsules = new Map<string, Capsule>()
  const latest = turns.get(options.latestId ?? '')
  const context = [latest, latest?.parent, latest?.parent?.parent]
  function eligible(turn: Turn) {
    const { item, parent, children } = turn
    return (
      turn.depth > 0 &&
      parent &&
      parent.item.root_id === item.root_id &&
      children.length === 1 &&
      children[0].item.root_id === item.root_id &&
      !turn.boundary &&
      item.id !== item.root_id &&
      turn.number !== 1 &&
      !context.includes(turn) &&
      !options.revealed.has(item.id) &&
      !isActiveInteraction(item) &&
      !abnormal(item) &&
      !(options.filtering && item.matched) &&
      !item.context_events?.some((event) => event.kind === 'compaction_operation')
    )
  }
  const collapsible = new Set<string>()
  const expanded = new Map<string, { start: number; end: number }>()
  function fold(members: Turn[]) {
    if (members.length < 3) return
    const id = `collapse:${members[0].item.id}`
    const capsule = { id, members }
    capsules.set(id, capsule)
    for (const turn of members) hidden.set(turn.item.id, capsule)
  }
  // 先按保护边界找完整段，再按已展示轮次切分，保证实时追加不会收回正在阅读的卡。
  for (const turn of turns.values()) {
    if (!eligible(turn) || (turn.parent && eligible(turn.parent))) continue
    let run: Turn[] = []
    const segment: Turn[] = []
    for (let current = turn; eligible(current); current = current.children[0]) segment.push(current)
    if (segment.length < 3) continue
    for (const current of segment) {
      const id = current.item.id
      collapsible.add(id)
      if (options.expandAll || options.pins.has(id) || options.selectedId === id) {
        fold(run)
        run = []
      } else run.push(current)
    }
    fold(run)
  }
  for (const [first, ids] of options.groups ?? []) {
    const start = turns.get(first)?.number
    const end = turns.get(ids[ids.length - 1])?.number
    if (start && end && ids.some((id) => collapsible.has(id))) expanded.set(first, { start, end })
  }
  const visibleId = (id: string) => hidden.get(id)?.id ?? id
  const links: CanvasLink[] = []
  for (const link of graph.links) {
    const source = visibleId(link.source),
      target = visibleId(link.target)
    if (source !== target) links.push({ ...link, source, target })
  }
  return {
    hidden,
    capsules,
    links,
    visibleId,
    expanded,
    canCollapse: collapsible.size > 0,
    hasExpanded: collapsible.size > hidden.size,
    selectedWillFold: options.selectedId != null && collapsible.has(options.selectedId),
  }
}

export function capsuleSummary(members: Turn[]) {
  const models = new Map<string, number>()
  let tokens: number | null = null
  let tools = 0
  let start = Infinity,
    end = -Infinity
  for (const { item } of members) {
    const model = item.first_model_display_name || item.first_route_id
    models.set(model, (models.get(model) ?? 0) + 1)
    const { input_tokens, cache_read_tokens, output_tokens } = item.usage
    for (const value of [input_tokens, cache_read_tokens, output_tokens])
      if (value != null) tokens = (tokens ?? 0) + value
    tools += item.tool_call_count ?? 0
    start = Math.min(start, item.started_at)
    end = Math.max(end, item.last_active_at)
  }
  return {
    tokens,
    tools,
    start,
    end,
    models: [...models]
      .sort((a, b) => b[1] - a[1])
      .map(([name, n]) => `${name} ×${n}`)
      .join(' · '),
  }
}
