import dagre from '@dagrejs/dagre'

import {
  rootGap,
  shelfWidth,
  interactionNodeWidth as nodeWidth,
  interactionNodeHeight as nodeHeight,
} from './interaction-node-geometry'
export interface LayoutPosition {
  height: number
  id: string
  rootId: string
  x: number
  y: number
}

export interface LayoutRoot {
  id: string
  startedAt: number
  interactions: { id: string; height?: number }[]
}

export interface LayoutRequest {
  requestId: number
  roots: LayoutRoot[]
  edges: { source: string; target: string }[]
}

export interface LayoutResponse {
  requestId: number
  positions: LayoutPosition[]
}

export interface CachedLayout {
  topology: string
  positions: LayoutPosition[]
  width: number
  slot?: { x: number; y: number }
}

export function layoutForest(request: LayoutRequest, layouts: Map<string, CachedLayout>): LayoutPosition[] {
  const positions: LayoutPosition[] = []
  let columnX = 0
  let rowY = 0
  let rowHeight = 0
  let previousSlot: CachedLayout['slot']
  let retainSlots = true
  const roots = new Map(request.roots.map((root) => [root.id, root]))
  const nodeRoots = new Map(
    request.roots.flatMap((root) => root.interactions.map((interaction) => [interaction.id, root.id] as const)),
  )
  // 根节点只按观察关联做无向连通分组，用并查集替代 graphlib（其 Graph 默认泛型是 any）。
  const rootParent = new Map(request.roots.map((root) => [root.id, root.id]))
  const findRoot = (id: string): string => {
    let root = id
    let next = rootParent.get(root)
    while (next !== undefined && next !== root) {
      root = next
      next = rootParent.get(root)
    }
    return root
  }
  const rootEdges = new Map<string, LayoutRequest['edges']>()
  for (const edge of request.edges) {
    const source = nodeRoots.get(edge.source)
    const target = nodeRoots.get(edge.target)
    if (!source || !target) continue
    rootParent.set(findRoot(source), findRoot(target))
    const edges = rootEdges.get(source)
    if (edges) edges.push(edge)
    else rootEdges.set(source, [edge])
  }
  const componentMap = new Map<string, string[]>()
  for (const root of request.roots) {
    const key = findRoot(root.id)
    const component = componentMap.get(key)
    if (component) component.push(root.id)
    else componentMap.set(key, [root.id])
  }
  // 观察关联只合并画布布局分组，不改写后端的执行父链或根节点身份。
  // 按组内最早请求从左到右、从上到下排列；不用 last_active_at，避免运行中的链左右跳动。
  const groups = [...componentMap.values()]
    .map((ids) => ({
      id: [...ids].sort()[0],
      startedAt: Math.min(...ids.map((id) => roots.get(id)?.startedAt ?? 0)),
      interactions: ids.flatMap((id) => roots.get(id)?.interactions ?? []),
      edges: ids.flatMap((id) => rootEdges.get(id) ?? []),
    }))
    .toSorted((left, right) => left.startedAt - right.startedAt || left.id.localeCompare(right.id))
  const retainedIds = new Set(groups.map((group) => group.id))
  for (const id of layouts.keys()) if (!retainedIds.has(id)) layouts.delete(id)

  for (const root of groups) {
    const edges = root.edges
    const topology = JSON.stringify({ interactions: root.interactions, edges })
    let layout = layouts.get(root.id)
    if (!layout || layout.topology !== topology) {
      const graph = new dagre.graphlib.Graph()
      graph.setGraph({ rankdir: 'TB', ranksep: 76, nodesep: 40, marginx: 0, marginy: 0 })
      graph.setDefaultEdgeLabel(() => ({}))
      for (const interaction of root.interactions)
        graph.setNode(interaction.id, { width: nodeWidth, height: interaction.height ?? nodeHeight })
      for (const edge of edges) graph.setEdge(edge.source, edge.target)
      dagre.layout(graph)
      const laidOut = root.interactions.map((interaction) => {
        const point = graph.node(interaction.id) as { x: number; y: number }
        const height = interaction.height ?? nodeHeight
        return { id: interaction.id, rootId: root.id, height, x: point.x - nodeWidth / 2, y: point.y - height / 2 }
      })
      const minX = Math.min(...laidOut.map((position) => position.x))
      const maxX = Math.max(...laidOut.map((position) => position.x + nodeWidth))
      const relativePositions = laidOut.map((position) => ({ ...position, x: position.x - minX }))
      layout = { topology, positions: relativePositions, width: maxX - minX }
      layouts.set(root.id, layout)
    }
    // 淘汰时沿用幸存组的列和换行边界；整行消失才收回行高。插入历史或树变宽时重新装箱。
    const slot = layout.slot
    retainSlots &&=
      !!slot && (!previousSlot || slot.y > previousSlot.y || (slot.y === previousSlot.y && slot.x > previousSlot.x))
    if (columnX && (columnX + layout.width > shelfWidth || (retainSlots && previousSlot?.y !== slot?.y))) {
      rowY += rowHeight + 64
      columnX = rowHeight = 0
    }
    if (retainSlots && slot) columnX = slot.x
    previousSlot = slot
    layout.slot = { x: columnX, y: rowY }
    for (const position of layout.positions) {
      positions.push({ ...position, x: columnX + position.x, y: rowY + position.y })
      rowHeight = Math.max(rowHeight, position.y + position.height)
    }
    columnX += layout.width + rootGap
  }

  return positions
}
