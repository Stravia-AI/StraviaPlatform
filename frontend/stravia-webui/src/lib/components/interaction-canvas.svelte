<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { mode } from 'mode-watcher'
import { onMount, tick, untrack } from 'svelte'
import { SvelteMap } from 'svelte/reactivity'
import ChevronDownIcon from '@lucide/svelte/icons/chevron-down'
import CrosshairIcon from '@lucide/svelte/icons/crosshair'
import LocateFixedIcon from '@lucide/svelte/icons/locate-fixed'
import MapIcon from '@lucide/svelte/icons/map'
import MinusIcon from '@lucide/svelte/icons/minus'
import PlusIcon from '@lucide/svelte/icons/plus'
import {
  MiniMap,
  Panel,
  Position,
  SvelteFlow,
  getNodesBounds,
  getViewportForBounds,
  useSvelteFlow,
  type Edge,
  type Node,
  type NodeHandle,
} from '@xyflow/svelte'
import '@xyflow/svelte/dist/style.css'

import { setInteractionCanvasState } from '#lib/interaction-canvas-context.js'
import {
  shortcutTarget,
  updateVisiblePins,
  turnGraph,
  turnPath,
  spineSession,
  expandGroup,
  collapseGroup,
  projectSpines,
  type Capsule,
} from '#lib/interaction-spine-collapse.js'
import InteractionCollapseNode from './interaction-collapse-node.svelte'
import InteractionTurnRail from './interaction-turn-rail.svelte'
import { formatLogTime } from '#lib/format.js'
import {
  canonicalLayout,
  capsuleHeight,
  contextViewport,
  resolveViewportTurn,
  zoomTier,
  type ZoomTier,
  compensateViewport,
  shelfWidth,
  interactionNodeWidth,
  expandedNodeHeight,
  interactionNodeHeight,
} from '#lib/interaction-node-geometry.js'
import type { LayoutPosition } from '#lib/interaction-layout.worker.js'
import {
  hasHistoricalFailure,
  interactionDisplayStatus,
  isActiveInteraction,
  navigationOrder,
} from '#lib/observation-chain-visibility.js'
import { observationStatusLabel } from '#lib/observation-labels.js'
import type { ForestRoot, InteractionNodeData, InteractionSummary, ObservationOutputPreview } from '#lib/types.js'
import InteractionChainName from './interaction-chain-name.svelte'
import InteractionCanvasGrid from '#lib/components/interaction-canvas-grid.svelte'
import InteractionNode from '#lib/components/interaction-node.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import { Progress } from '#lib/components/ui/progress/index.js'

type FlowInteractionNode = Node<InteractionNodeData, 'interaction' | 'collapse'>

interface Props {
  epoch: number
  filtering: boolean
  revealed: ReadonlySet<string>
  roots: ForestRoot[]
  chainNames: ReadonlyMap<string, string>
  selectedId?: string
  selectedOutputPreview?: ObservationOutputPreview
  selectedOutputActive?: boolean
  liveContentEpoch?: number
  selectedPath: Set<string>
  loadingMore: boolean
  nextCursor?: string | null
  latestId?: string
  followPaused: boolean
  newActivityAvailable: boolean
  fitProgress?: number
  onclear: () => void
  onselect: (interaction: InteractionSummary) => void
  onloadmore: () => void
  onfitall: () => void
  onactive: (interaction: InteractionSummary) => Promise<void>
  onmanualmove: () => void
  onfollow: () => void
}

let {
  roots,
  epoch,
  filtering,
  revealed,
  chainNames,
  selectedId,
  selectedOutputPreview,
  selectedOutputActive = false,
  liveContentEpoch = 0,
  selectedPath,
  loadingMore,
  nextCursor,
  latestId,
  followPaused,
  newActivityAvailable,
  fitProgress,
  onclear,
  onselect,
  onloadmore,
  onfitall,
  onactive,
  onmanualmove,
  onfollow,
}: Props = $props()

const { setViewport, zoomIn, zoomOut, getViewport, getNode } = useSvelteFlow<FlowInteractionNode, Edge>()
const nodeTypes = { interaction: InteractionNode, collapse: InteractionCollapseNode }
const minZoom = 0.18
const interactionNodeHandles: NodeHandle[] = [
  { type: 'target', position: Position.Top, x: interactionNodeWidth / 2 - 0.5, y: -0.5, width: 1, height: 1 },
  {
    type: 'source',
    position: Position.Bottom,
    x: interactionNodeWidth / 2 - 0.5,
    y: interactionNodeHeight - 0.5,
    width: 1,
    height: 1,
  },
]
const expandedHandles = interactionNodeHandles.map((handle) =>
  handle.type === 'source' ? { ...handle, y: expandedNodeHeight - 0.5 } : handle,
)
const capsuleHandles = interactionNodeHandles.map((handle) =>
  handle.type === 'source' ? { ...handle, y: capsuleHeight - 0.5 } : handle,
)
let tier = $state<ZoomTier>('overview')
let positions = $state.raw(new Map<string, LayoutPosition>())
let canvasElement = $state<HTMLDivElement>()
let minimapOpen = $state(false)
let panning = $state(false)
// 拖动或定位后，新卡片可能落在静止指针下。只有主动移动才恢复悬停。
let blockStationaryHover = false
let cameraSeq = 0
let previewLocks = 0
let activeOpen = $state(false)
// 只高亮定位目标，不写入 XYFlow 的 selected，避免触发检查器。
let activeTarget = $state<string>()
setInteractionCanvasState({
  get expanded() {
    return projection.expanded
  },
  collapse: collapseSection,
  get turns() {
    return graph.turns
  },
  get zoomTier() {
    return tier
  },
  get chainNames() {
    return chainNames
  },
  get highlightedId() {
    return activeTarget
  },
  lockPreview() {
    previewLocks++
    return () => {
      previewLocks--
    }
  },
  get suppressPreviewHover() {
    return panning || blockStationaryHover
  },
})
let requestId = 0
let requestedTopology = ''
let initialized = false
// 视口是否已定位过；首次取景瞬时完成，之后（含 roots 短暂清空再恢复）沿用视口并平滑过渡。
let hasFramedViewport = false
let worker: Worker | undefined
let pendingLayout = Promise.resolve()
let resolveLayout: (() => void) | undefined

let hasMatches = $derived(roots.some((root) => root.interactions.some((interaction) => interaction.matched)))
const activeItems = $derived(
  roots
    .flatMap((root) => root.interactions)
    .filter(isActiveInteraction)
    .sort(navigationOrder),
)

const graph = $derived(turnGraph(roots.flatMap((root) => root.interactions)))
const endpoint = $derived(graph.turns.get(selectedId ?? '') ?? graph.endpoint)
const path = $derived(turnPath(endpoint))
let canvasSize = $state<DOMRectReadOnly>()
let viewportCurrent = $state<string>()
let turnFrame: number | undefined
const railCurrent = $derived(
  path.some(({ item }) => item.id === selectedId)
    ? selectedId
    : path.some(({ item }) => item.id === activeTarget)
      ? activeTarget
      : viewportCurrent,
)

function syncViewportTurn() {
  if (turnFrame !== undefined) return
  turnFrame = requestAnimationFrame(() => {
    turnFrame = undefined
    if (!canvasSize) return
    const { width, height } = canvasSize
    const next = resolveViewportTurn(
      path,
      projection.hidden,
      positions,
      { ...getViewport(), width, height },
      viewportCurrent,
    )
    if (next !== viewportCurrent) viewportCurrent = next
  })
}

// 布局提交、路径切换和尺寸变化也可能改变命中项，不订阅相机或节点正文。
$effect(() => {
  void path
  void projection.hidden
  void positions
  void canvasSize
  syncViewportTurn()
})
// 会话记忆只在提交投影时追加；显式展开/收起通过替换会话触发布局。
let session = $derived(spineSession(epoch))
const plan = $derived.by(() => {
  const selected = session.hidden.get(selectedId ?? '')
  const pins = selected ? new Set([...session.pins, ...selected.members.map((t) => t.item.id)]) : session.pins
  return projectSpines(graph, { ...session, latestId, selectedId, filtering, revealed, pins })
})
let anchor: { from: string; to: string } | undefined
// 等待 worker 时沿用上一次投影，避免先卸载胶囊、下一帧才出现新卡片。
let committed = $state.raw<ReturnType<typeof projectSpines>>()
const projection = $derived(committed ?? plan)

// 选中正文更新不重建拓扑骨架。
let baseNodes = $derived.by<FlowInteractionNode[]>(() => {
  const result: FlowInteractionNode[] = []
  for (const root of roots) {
    for (const interaction of root.interactions) {
      const capsule = projection.hidden.get(interaction.id)
      if (capsule && capsule.members[0].item.id !== interaction.id) continue
      const id = capsule?.id ?? interaction.id
      const position = positions.get(id)
      // 布局未返回时不把新节点堆在原点；已知几何让裁剪不再依赖全量 DOM 测量。
      if (!position) continue
      const current = untrack(() => getNode(id))
      const title = interaction.first_model_display_name || interaction.first_route_id
      const statusLabel = observationStatusLabel(interactionDisplayStatus(interaction))
      const ariaLabel = hasHistoricalFailure(interaction)
        ? m.observation_interaction_previous_failure_label({ title, status: statusLabel })
        : `${title}, ${statusLabel}`
      if (
        !capsule &&
        current &&
        current.data.interaction === interaction &&
        current.height === position.height &&
        current.position.x === position.x &&
        current.position.y === position.y &&
        current.ariaLabel === ariaLabel
      ) {
        result.push(current)
        continue
      }
      result.push({
        id,
        type: capsule ? 'collapse' : 'interaction',
        position,
        width: interactionNodeWidth,
        height: position.height,
        handles: capsule ? capsuleHandles : projection.expanded.has(id) ? expandedHandles : interactionNodeHandles,
        measured: current?.height === position.height ? current.measured : undefined,
        data: {
          interaction,
          capsule,
          expand: expandCapsule,
          onSelectedPath: false,
          subdued: false,
          outputPreview: undefined,
          outputActive: false,
          outputSnapshotKey: 0,
        },
        selected: false,
        draggable: false,
        connectable: false,
        deletable: false,
        focusable: !capsule,
        selectable: !capsule,
        domAttributes: capsule ? undefined : { 'data-observation-key': `interaction:${interaction.id}` },
        ariaRole: capsule ? 'group' : 'button',
        ariaLabel: capsule ? undefined : ariaLabel,
      })
    }
  }
  return result
})

interface SelectionView {
  id: string | undefined
  path: Set<string>
  preview: ObservationOutputPreview | undefined
  active: boolean
  epoch: number
}

let styledNodes: FlowInteractionNode[] = []
let styledBase: FlowInteractionNode[] | undefined
let styledView: SelectionView | undefined

function styleNode(node: FlowInteractionNode, view: SelectionView): FlowInteractionNode {
  const selected = node.id === view.id
  const onSelectedPath = view.path.has(node.data.interaction.id)
  const subdued = (view.id != null && !onSelectedPath) || (!node.data.interaction.matched && hasMatches)
  const outputPreview = selected ? view.preview : undefined
  const outputActive = selected && view.active
  const outputSnapshotKey = selected ? view.epoch : 0
  if (
    node.selected === selected &&
    node.data.onSelectedPath === onSelectedPath &&
    node.data.subdued === subdued &&
    node.data.outputPreview === outputPreview &&
    node.data.outputActive === outputActive &&
    node.data.outputSnapshotKey === outputSnapshotKey
  )
    return node
  return {
    ...node,
    selected,
    data: { ...node.data, onSelectedPath, subdued, outputPreview, outputActive, outputSnapshotKey },
  }
}

let nodes = $derived.by<FlowInteractionNode[]>(() => {
  const base = baseNodes
  const view: SelectionView = {
    id: selectedId,
    path: selectedPath,
    preview: selectedOutputPreview,
    active: selectedOutputActive,
    epoch: liveContentEpoch,
  }
  const previous = styledView
  const baseChanged = base !== styledBase
  if (
    !baseChanged &&
    previous &&
    previous.id === view.id &&
    previous.path === view.path &&
    previous.active === view.active &&
    previous.epoch === view.epoch &&
    previous.preview?.text === view.preview?.text &&
    previous.preview?.start === view.preview?.start
  )
    return styledNodes

  const bodyOnly =
    !baseChanged &&
    previous &&
    previous.id === view.id &&
    previous.path === view.path &&
    previous.active === view.active
  if (bodyOnly) {
    // 不能从派生输入读回 getNodes()：它会经 nodesInitialized 再次求值此派生。
    const source = styledNodes
    const result = source.slice()
    const index = source.findIndex((node) => node.id === view.id)
    if (index >= 0) result[index] = styleNode(source[index], view)
    styledNodes = result
    styledBase = base
    styledView = view
    return result
  }

  // 骨架或选中变化：只重建样式有变化的节点；骨架变化时以新骨架为准。
  const source = baseChanged ? base : styledNodes
  const result = source.map((node) => styleNode(node, view))
  if (result.every((node, index) => node === styledNodes[index]) && result.length === styledNodes.length) {
    styledBase = base
    styledView = view
    return styledNodes
  }
  styledNodes = result
  styledBase = base
  styledView = view
  return result
})

// XYFlow 每次平移都会先列出视口内的节点，再追加可见连线的端点。
// 重排已获焦的 DOM 也会丢焦。键盘平移期间只保留最初挂载的窗口及其顺序，
// 不冻结节点数据，也不让 Tab 不断把新的屏外节点加入本轮遍历。
let keyboardOrder = $state.raw<string[] | null>(null)
const keyboardIndexes = $derived.by(() => {
  if (!keyboardOrder) return null
  const indexes = new SvelteMap(keyboardOrder.map((id) => [id, -1]))
  baseNodes.forEach(({ id }, index) => {
    if (indexes.has(id)) indexes.set(id, index)
  })
  return [...indexes.values()].filter((index) => index >= 0)
})
let renderedNodes = $derived(keyboardIndexes ? keyboardIndexes.map((index) => nodes[index]) : nodes)

let links = $derived(projection.links)
let previousEdges: Edge[] = []
let edges = $derived.by<Edge[]>(() => {
  const cached = new Map(previousEdges.map((edge) => [edge.id, edge]))
  const next = links
    .toSorted((a, b) => a.id.localeCompare(b.id))
    .map((link) => {
      const onPath = [link.source, link.target].every((id) =>
        selectedPath.has(projection.capsules.get(id)?.members[0].item.id ?? id),
      )
      const stroke =
        link.kind === 'native'
          ? 'var(--muted-foreground)'
          : onPath
            ? 'var(--brand)'
            : 'color-mix(in oklab, var(--muted-foreground) 42%, var(--border))'
      const dash = link.kind === 'native' ? '3 3' : link.kind === 'inferred' ? '8 5' : undefined
      const style = `stroke: ${stroke}; stroke-width: 1.5${dash ? `; stroke-dasharray: ${dash}` : ''}`
      const label = link.kind === 'native' ? m.observation_ancestry_native() : undefined
      const previous = cached.get(link.id)
      if (
        previous?.style === style &&
        previous.label === label &&
        previous.source === link.source &&
        previous.target === link.target
      )
        return previous
      return {
        id: link.id,
        source: link.source,
        target: link.target,
        type: 'smoothstep',
        label,
        selectable: false,
        focusable: false,
        style,
      }
    })
  if (next.length !== previousEdges.length || next.some((edge, index) => edge !== previousEdges[index]))
    previousEdges = next
  return previousEdges
})

function cameraDuration(duration: number): number {
  return matchMedia('(prefers-reduced-motion: reduce)').matches ? 0 : duration
}

async function acceptLayout(
  message: MessageEvent<import('#lib/interaction-layout.worker.js').LayoutResponse>,
): Promise<void> {
  if (message.data.requestId !== requestId) return
  const next = new Map(message.data.positions.map((position) => [position.id, position]))
  if (canvasElement && hasFramedViewport) {
    const camera = getViewport()
    const adjusted = compensateViewport(
      positions,
      next,
      camera,
      canvasElement.clientWidth,
      canvasElement.clientHeight,
      anchor && { from: anchor.from, to: plan.visibleId(anchor.to) },
      (id) => plan.visibleId(projection.capsules.get(id)?.members[0].item.id ?? id),
    )
    if (camera.x !== adjusted.x || camera.y !== adjusted.y) void setViewport(adjusted, { duration: 0 })
  }
  anchor = undefined
  commitPlan()
  positions = next
  await tick()
  if (message.data.requestId !== requestId) return
  resolveLayout?.()
  resolveLayout = undefined
  if (!initialized && nodes.length > 0) {
    initialized = true
    if (selectedId && positions.has(selectedId)) await focusNode(selectedId)
    else if (followPaused && revealed.size) await fitLoaded()
    else if (latestId) await focusNode(latestId, !followPaused, true)
    else await fitLoaded()
  }
}

function commitPlan() {
  updateVisiblePins(session.pins, graph.turns, plan.hidden)
  session.hidden = plan.hidden
  committed = plan
}

function requestLayout(): void {
  if (!worker) return
  const layoutRoots = roots.map((root) => ({
    id: root.id,
    startedAt: Math.min(...root.interactions.map((interaction) => interaction.started_at)),
    interactions: root.interactions.flatMap(({ id }) => {
      const capsule = plan.hidden.get(id)
      if (!capsule) return [{ id, height: plan.expanded.has(id) ? expandedNodeHeight : interactionNodeHeight }]
      return capsule.members[0].item.id === id ? [{ id: capsule.id, height: capsuleHeight }] : []
    }),
  }))
  const layoutEdges = plan.links.map(({ source, target }) => ({ source, target }))
  const layout = canonicalLayout(layoutRoots, layoutEdges)
  const topology = JSON.stringify(layout)
  if (topology === requestedTopology) {
    if (!resolveLayout) commitPlan()
    return
  }
  requestedTopology = topology
  if (!resolveLayout) pendingLayout = new Promise<void>((resolve) => (resolveLayout = resolve))
  requestId += 1
  worker.postMessage({ requestId, ...layout })
}

onMount(() => {
  worker = new Worker(new URL('../interaction-layout.worker.ts', import.meta.url), { type: 'module' })
  worker.onmessage = acceptLayout
  requestLayout()
  return () => {
    cameraSeq++
    if (turnFrame !== undefined) cancelAnimationFrame(turnFrame)
    worker?.terminate()
    resolveLayout?.()
  }
})

$effect(() => {
  if (!worker) return
  requestLayout()
})

async function fitLoaded(): Promise<void> {
  keyboardOrder = null
  const seq = ++cameraSeq
  await pendingLayout
  const instant = !hasFramedViewport
  await tick()
  if (seq !== cameraSeq || !canvasElement || nodes.length === 0) return
  hasFramedViewport = true
  const { clientWidth: width, clientHeight: height } = canvasElement
  const bounds = getNodesBounds(nodes)
  activeTarget = undefined
  // XYFlow 的数值边距是像素并向下取整；留出真实边距，避免贴边。
  const viewport = getViewportForBounds(bounds, width, height, minZoom, 1, 12)
  const { zoom } = viewport
  // 缩到下限仍放不下时，整图中心可能是空白。只在溢出的轴上对准实际卡片，保留另一轴的总览。
  if (zoom === minZoom && (bounds.width * zoom > width || bounds.height * zoom > height)) {
    const anchor =
      (selectedId ? positions.get(selectedId) : undefined) ??
      (latestId ? positions.get(latestId) : undefined) ??
      positions.get(nodes[0].id)!
    if (bounds.width * zoom > width) viewport.x = width / 2 - (anchor.x + interactionNodeWidth / 2) * zoom
    if (bounds.height * zoom > height) viewport.y = height / 2 - (anchor.y + anchor.height / 2) * zoom
  }
  // fitView 会等待全图完成 DOM 测量；虚拟画布直接用已知几何定位，不等待屏外节点。
  await setViewport(viewport, { duration: instant ? 0 : cameraDuration(240) })
}

/** Center the requested interaction in the rendered canvas after the inspector takes its space. */
export async function focusNode(id: string, automatic = false, context = automatic): Promise<void> {
  const blocked = () =>
    automatic &&
    (followPaused ||
      !!selectedId ||
      previewLocks > 0 ||
      (activeOpen && activeItems.length > 0) ||
      (!blockStationaryHover && !!canvasElement?.querySelector('.preview-trigger:hover')))
  if (blocked()) return
  activeTarget = automatic || context || id === selectedId ? undefined : id
  const capsule = plan.hidden.get(id) ?? projection.hidden.get(id)
  if (capsule) session = expandGroup(session, capsule)
  const seq = ++cameraSeq
  // 显式定位优先于首轮自动取景，避免新挂载画布覆盖目标节点。
  keyboardOrder = null
  initialized = true
  await tick()
  await pendingLayout
  const instant = !hasFramedViewport
  await tick()
  if (!canvasElement || seq !== cameraSeq || blocked()) return
  const target = positions.get(id)
  if (!target) {
    // 画布常驻挂载后可能在空画布上收到定位；首次取景的目标不在画布时交还总览，避免视口停在原点。
    if (!hasFramedViewport) {
      if (nodes.length > 0) await fitLoaded()
      else initialized = false
    }
    return
  }
  hasFramedViewport = true

  const centerX = target.x + interactionNodeWidth / 2
  const centerY = target.y + target.height / 2
  // 居中阅读时上下给运行状态和缩放按钮留出空间；整条链的总览由“适配全部”负责。
  const { clientWidth: width, clientHeight: height } = canvasElement
  const controls = canvasElement.querySelector<HTMLElement>('.canvas-controls')
  const insetY = controls ? height - controls.offsetTop + 4 : 16
  const shelf = roots.length >= 4 && width >= 850 && automatic
  const zoom = Math.max(
    minZoom,
    Math.min(
      1,
      (width - 32) / (shelf ? shelfWidth : interactionNodeWidth),
      (height - 2 * insetY) / (shelf ? 2 * interactionNodeHeight + 64 : target.height),
    ),
  )
  let camera = { x: width / 2 - centerX * zoom, y: height / 2 - centerY * zoom, zoom }
  if (shelf) {
    if (target.x + interactionNodeWidth <= shelfWidth) camera.x = (width - shelfWidth * zoom) / 2
    camera.y = Math.min(insetY, height - insetY - (target.y + target.height) * zoom)
  } else if (context) {
    const parent = graph.turns.get(id)?.parent
    if (parent?.parent) {
      const previous = [parent, parent.parent]
        .map((turn) => positions.get(projection.visibleId(turn.item.id)))
        .filter((p) => p !== undefined)
      camera = contextViewport(target, previous, width, height, insetY)
    }
  }
  blockStationaryHover = !instant
  await setViewport(camera, { duration: instant ? 0 : cameraDuration(260) })
}

function handleMoveStart(event: MouseEvent | TouchEvent | null): void {
  // 程序定位没有源事件；用户开始手动拖动/缩放时立刻暂停自动跟随，避免实时更新在拖拽中途抢走视口。
  if (!event) return
  cameraSeq++
  keyboardOrder = null
  activeTarget = undefined
  panning = true
  hasFramedViewport = true
  onmanualmove()
}

function handleMoveEnd(event: MouseEvent | TouchEvent | null): void {
  syncViewportTurn()
  if (event?.type === 'mouseup') blockStationaryHover = true
  panning = false
  // 程序定位没有源事件；结束回调可能晚于定位 Promise，不能依赖临时布尔标记。
  if (!event) return
  hasFramedViewport = true
  onmanualmove()
  if (!nextCursor || loadingMore || nodes.length === 0) return
  const viewport = getViewport()
  if (-viewport.y / viewport.zoom < 220) onloadmore()
}

// A click may open the split over the clicked node. Pan just enough to reveal it,
// then undo only our own adjustment when closing (never undo a user's pan or zoom).
type Camera = ReturnType<typeof getViewport>
let reveal: { before: Camera; after: Camera } | undefined
function previousCamera(current: Camera) {
  if (!reveal) return
  const { before, after } = reveal
  if (current.x === after.x && current.y === after.y && current.zoom === after.zoom) return before
}
$effect(() => {
  if (selectedId || !reveal) return
  const before = previousCamera(untrack(getViewport))
  reveal = undefined
  if (before) void setViewport(before)
})

// XYFlow 只要节点与视口相交就不再定位。Tab 也会进入卡片中的预览，
// 所以统一按所属节点的布局坐标平移，不受浏览器聚焦时临时滚动的影响。
function revealKeyboardFocus(event: FocusEvent): void {
  const target = event.target
  if (!canvasElement || !(target instanceof HTMLElement) || !target.matches(':focus-visible')) return
  const card = target.closest<HTMLElement>('.svelte-flow__node')
  if (!card?.dataset.id) return
  cameraSeq++
  onmanualmove()
  const position = positions.get(card.dataset.id)
  if (!position) return

  const { x, y, zoom } = getViewport()
  const offset = (start: number, size: number, extent: number) => {
    const space = extent - size * zoom
    // 留出焦点环；放大到整张卡片无法容纳时，仅在该轴上居中。
    const inset = Math.min(5 * zoom, space / 2)
    return Math.max(inset - start, Math.min(0, space - inset - start))
  }
  const dx = offset(x + position.x * zoom, interactionNodeWidth, canvasElement.clientWidth)
  const top = y + position.y * zoom
  let dy = offset(top, position.height, canvasElement.clientHeight)
  if (target !== card) {
    const controls = canvasElement.querySelector<HTMLElement>('.canvas-controls')
    const preview = target.getBoundingClientRect()
    const nodeRect = card.getBoundingClientRect()
    const left = x + position.x * zoom + dx + preview.left - nodeRect.left
    if (controls && left < controls.offsetLeft + controls.offsetWidth && left + preview.width > controls.offsetLeft) {
      const previewBottom = top + preview.bottom - nodeRect.top
      dy = Math.min(dy, controls.offsetTop - 4 - previewBottom)
    }
  }
  if (!dx && !dy) return
  keyboardOrder ??= Array.from(
    canvasElement.querySelectorAll<HTMLElement>('.svelte-flow__node[data-id]'),
    (node) => node.dataset.id!,
  )
  void setViewport({ x: x + dx, y: y + dy, zoom }, { duration: 0 })
}

function chooseNode(node: FlowInteractionNode): void {
  activeTarget = undefined
  if (node.type === 'collapse') return
  const interaction = node.data.interaction
  cameraSeq++
  onmanualmove()
  onselect(interaction)
  void tick().then(() => {
    if (!canvasElement || selectedId !== interaction.id) return
    const current = getViewport()
    const left = node.position.x * current.zoom + current.x
    const right = left + interactionNodeWidth * current.zoom
    const offset = Math.max(-left, Math.min(0, canvasElement.clientWidth - right))
    if (!offset) return
    const after = { ...current, x: current.x + offset }
    reveal = { before: previousCamera(current) ?? current, after }
    void setViewport(after)
  })
}

function resumeFollow(): void {
  activeTarget = undefined
  activeOpen = false
  onfollow()
  if (latestId) void focusNode(latestId, false, true)
}

async function expandCapsule(capsule: Capsule, keyboard: boolean) {
  onmanualmove()
  keyboardOrder = null
  const seq = ++cameraSeq
  const id = capsule.members[0].item.id
  anchor = { from: capsule.id, to: id }
  session = expandGroup(session, capsule)
  await tick()
  await pendingLayout
  if (keyboard && seq === cameraSeq)
    canvasElement
      ?.querySelector<HTMLElement>(`.svelte-flow__node[data-id="${CSS.escape(id)}"]`)
      ?.focus({ preventScroll: true })
}

function collapseSection(first: string) {
  cameraSeq++
  keyboardOrder = null
  onmanualmove()
  if (selectedId && session.groups.get(first)?.includes(selectedId)) onclear()
  session = collapseGroup(session, first)
  // 等布局提交时再解析目标，届时检查器已同步清除选中态。
  anchor = { from: first, to: first }
}

function setSpines(expandAll: boolean) {
  cameraSeq++
  keyboardOrder = null
  onmanualmove()
  if (!expandAll && projection.selectedWillFold) onclear()
  session = spineSession(epoch, expandAll)
}

function jump(id: string) {
  onmanualmove()
  activeOpen = false
  void focusNode(id)
}
let activeToggle: HTMLButtonElement
let activeList = $state<HTMLDivElement>()
async function navigateActive(event: KeyboardEvent) {
  if (event.key === 'Escape' && activeOpen) {
    event.preventDefault()
    activeOpen = false
    activeToggle.focus()
    return
  }
  if (event.key !== 'ArrowUp' && event.key !== 'ArrowDown') return
  event.preventDefault()
  activeOpen = true
  await tick()
  if (!activeList) return
  const buttons = Array.from(activeList.querySelectorAll('button'))
  const index = buttons.findIndex((button) => button === event.target)
  const next = event.key === 'ArrowDown' ? index + 1 : index <= 0 ? buttons.length - 1 : index - 1
  buttons[next % buttons.length]?.focus()
}

function shortcuts(event: KeyboardEvent) {
  if (
    event.defaultPrevented ||
    event.isComposing ||
    event.altKey ||
    event.metaKey ||
    event.ctrlKey ||
    !canvasElement?.offsetWidth ||
    canvasElement.closest('[inert]') ||
    document.querySelector(':modal,[role="dialog"][aria-modal="true"],[role="alertdialog"]')
  )
    return
  if (
    event.target instanceof HTMLElement &&
    (event.target.isContentEditable ||
      event.target.closest(
        'input,textarea,select,[role="textbox"],[role="combobox"],[role="dialog"],[role="menu"],[role="listbox"],[data-no-shortcut]',
      ))
  )
    return
  const key = event.key.toLowerCase()
  if (key === '0') {
    event.preventDefault()
    resumeFollow()
    return
  }
  if (!['[', ']', 'e', 'f'].includes(key) || !path.length) return
  event.preventDefault()
  const target = shortcutTarget(path, railCurrent ?? endpoint?.item.id, key, event.shiftKey)
  if (target) jump(target)
}

export async function fitAfterAllLoaded(): Promise<void> {
  await fitLoaded()
}
export async function focusLatest(): Promise<void> {
  if (latestId) await focusNode(latestId, true)
}
</script>

<svelte:window
  onkeydown={shortcuts}
  onpointerdowncapture={(event: PointerEvent) => {
    if (activeOpen && event.target instanceof Element && !activeToggle.parentElement?.contains(event.target))
      activeOpen = false
  }} />
<div
  bind:contentRect={canvasSize}
  bind:this={canvasElement}
  class="observation-canvas"
  data-zoom-tier={tier}
  data-panning={panning ? '' : undefined}
  onpointermovecapture={(event) => {
    // 首次移入时浏览器可能没有上一个坐标，movementX/Y 均为零。布局引起的 pointerenter 不会触发此处理器。
    if (!event.buttons) blockStationaryHover = false
  }}
  onfocusin={revealKeyboardFocus}
  onfocusout={(event) => {
    if (!(event.relatedTarget instanceof Element) || !event.currentTarget.contains(event.relatedTarget)) {
      keyboardOrder = null
    }
  }}
  aria-label={m.observation_interaction_canvas()}>
  <SvelteFlow
    onclickcapture={(event: MouseEvent) => {
      if (event.target instanceof Element && event.target.closest('.svelte-flow__panel')) keyboardOrder = null
    }}
    forceColorMode={mode.current}
    autoPanOnNodeFocus={false}
    bind:nodes={renderedNodes}
    bind:edges
    {nodeTypes}
    proOptions={{ hideAttribution: true }}
    nodesDraggable={false}
    nodesConnectable={false}
    elementsSelectable
    nodesFocusable
    edgesFocusable={false}
    deleteKey={null}
    selectionKey={null}
    multiSelectionKey={null}
    panOnDrag
    panOnScroll={false}
    zoomOnScroll
    zoomOnPinch
    zoomOnDoubleClick={false}
    preventScrolling
    onlyRenderVisibleElements={keyboardOrder === null}
    {minZoom}
    maxZoom={1.6}
    ariaLabelConfig={{
      'node.a11yDescription.default': m.observation_node_keyboard_help(),
      'node.a11yDescription.keyboardDisabled': m.observation_node_keyboard_help(),
    }}
    defaultEdgeOptions={{ type: 'smoothstep' }}
    onnodeclick={({ node }) => chooseNode(node)}
    onselectionchange={({ nodes: selected }) => {
      const node = selected[0]
      if (node && node.id !== selectedId) chooseNode(node)
    }}
    onmove={(_, viewport) => {
      tier = zoomTier(viewport.zoom, tier)
      if (!activeTarget) syncViewportTurn()
    }}
    onmovestart={handleMoveStart}
    onmoveend={handleMoveEnd}
    onpaneclick={() => {
      activeTarget = undefined
      onmanualmove()
    }}>
    <InteractionCanvasGrid gap={24} />
    {#if minimapOpen}
      <MiniMap
        pannable
        zoomable
        ariaLabel={m.observation_minimap()}
        nodeColor="var(--muted-foreground)"
        maskColor="color-mix(in oklab, var(--background) 70%, transparent)" />
    {/if}
    <Panel position="top-left" class="canvas-progress">
      <div class="active-control" data-no-shortcut>
        <button
          bind:this={activeToggle}
          type="button"
          aria-haspopup="dialog"
          onkeydown={navigateActive}
          class="active-toggle"
          aria-expanded={activeOpen && activeItems.length > 0}
          disabled={!activeItems.length}
          onclick={() => (activeOpen = !activeOpen)}>
          {m.observation_running_count({ count: activeItems.length })}<ChevronDownIcon size={14} />
        </button>
        {#if activeOpen && activeItems.length}
          <div
            bind:this={activeList}
            class="active-list"
            role="dialog"
            aria-label={m.observation_running_count({ count: activeItems.length })}>
            {#each activeItems as item (item.id)}
              <button
                type="button"
                onkeydown={navigateActive}
                onclick={() => {
                  activeOpen = false
                  activeTarget = item.id
                  void onactive(item)
                }}>
                <span class="active-name">
                  <span class="truncate">{item.first_model_display_name || item.first_route_id}</span>
                  <InteractionChainName {item} name={chainNames.get(item.root_id)} />
                </span>
                <span>{observationStatusLabel(interactionDisplayStatus(item))}</span>
                <span>{formatLogTime(item.started_at)}</span>
              </button>
            {/each}
          </div>
        {/if}
      </div>
      {#if loadingMore || fitProgress != null}
        <div class="canvas-loading-status">
          {#if loadingMore}<span>{m.observation_loading_more()}</span>{/if}
          {#if fitProgress != null}
            <Progress value={fitProgress} max={100} class="h-1.5 w-20" aria-label={m.observation_loading_all_roots()} />
          {/if}
        </div>
      {/if}
    </Panel>
    {#if projection.canCollapse}
      <Panel position="top-right" class="spine-controls flex gap-1">
        {#if projection.capsules.size}
          <Button variant="secondary" size="sm" onclick={() => setSpines(true)} title={m.observation_turn_help()}>
            {m.observation_expand_all()}
          </Button>
        {/if}
        {#if projection.hasExpanded}
          <Button variant="secondary" size="sm" onclick={() => setSpines(false)} title={m.observation_turn_help()}>
            {m.observation_collapse_spine()}
          </Button>
        {/if}
      </Panel>
    {/if}
    <Panel position="bottom-left" class="canvas-controls">
      <Button
        variant="secondary"
        size="icon"
        aria-label={m.observation_zoom_in()}
        onclick={() => {
          onmanualmove()
          void zoomIn({ duration: cameraDuration(120) })
        }}>
        <PlusIcon />
      </Button>
      <Button
        variant="secondary"
        size="icon"
        aria-label={m.observation_zoom_out()}
        onclick={() => {
          onmanualmove()
          void zoomOut({ duration: cameraDuration(120) })
        }}>
        <MinusIcon />
      </Button>
      <Button
        variant="secondary"
        size="icon"
        aria-label={m.observation_fit_all()}
        onclick={() => {
          onmanualmove()
          onfitall()
        }}>
        <CrosshairIcon />
      </Button>
      <Button
        variant="secondary"
        size="icon"
        aria-label={m.observation_return_running()}
        disabled={!latestId}
        onclick={resumeFollow}>
        <LocateFixedIcon />
      </Button>
      <Button
        variant="secondary"
        size="icon"
        aria-label={minimapOpen ? m.observation_hide_minimap() : m.observation_show_minimap()}
        onclick={() => (minimapOpen = !minimapOpen)}>
        {#if minimapOpen}<ChevronDownIcon />{:else}<MapIcon />{/if}
      </Button>
    </Panel>
    {#if followPaused && newActivityAvailable && !selectedId}
      <Panel position="top-center">
        <Button onclick={resumeFollow}>
          <span class="activity-mark" aria-hidden="true"></span>{m.observation_new_activity_follow()}
        </Button>
      </Panel>
    {/if}
  </SvelteFlow>
  {#if !minimapOpen}<InteractionTurnRail {path} hidden={projection.hidden} current={railCurrent} {jump} />{/if}
</div>

<style>
.observation-canvas {
  position: absolute;
  inset: 0;
  overflow: hidden;
  container-type: inline-size;
  contain: layout paint;
  /* 隔断全局 body 的 text-wrap: pretty 与 optimizeLegibility，避免虚拟化节点挂载时对卡片预览执行高开销排版。 */
  text-wrap: wrap;
  text-rendering: auto;
}
/* 焦点移入屏外卡片时只允许相机平移，避免浏览器先滚动容器再由 XYFlow 异步归零。
 * 继承根节点 color-scheme 并保持画布透明，避免 @xyflow/svelte 默认的 light-dark(transparent, #141414)
 * 在系统深色 + 应用亮色下把画布染黑，或在暗色下盖住当前主题纸面色。 */
.observation-canvas :global(.svelte-flow) {
  overflow: clip;
  color-scheme: inherit;
  --xy-background-color: transparent;
  --xy-minimap-background-color: var(--card);
  --xy-edge-label-background-color: var(--background);
  --xy-edge-label-color: var(--muted-foreground);
}
.observation-canvas[data-zoom-tier='overview'] :global(.svelte-flow__edge-path) {
  vector-effect: non-scaling-stroke;
}
.observation-canvas[data-zoom-tier='overview'] :global(.canvas-dot-grid-host) {
  opacity: 0.35;
}
/* 位移由 XYFlow 控制。减弱动画时全局极短过渡仍会把 transform 推迟一帧。 */
.observation-canvas :global(.svelte-flow__viewport),
.observation-canvas :global(.svelte-flow__node) {
  transition-property: none;
}
.observation-canvas :global(.svelte-flow__viewport) {
  will-change: transform;
}
.observation-canvas[data-panning] :global(.interaction-card) {
  transition: none;
}
.observation-canvas[data-panning] :global([data-status='running'] .status-dot) {
  animation-play-state: paused;
}
.observation-canvas :global(.svelte-flow__node) {
  border-radius: var(--radius);
}
.observation-canvas :global(.svelte-flow__node:focus) {
  outline: 2px solid var(--ring);
  outline-offset: 3px;
}
.observation-canvas :global(.canvas-controls) {
  display: flex;
  gap: 0.35rem;
}
.observation-canvas :global(.canvas-progress) {
  display: flex;
  align-items: center;
  gap: 0.65rem;
  font-variant-numeric: tabular-nums;
  color: var(--muted-foreground);
  font-family: var(--font-technical);
  font-size: 0.7rem;
}
.active-control {
  position: relative;
  flex: none;
}
.active-toggle,
.canvas-loading-status {
  border: 1px solid var(--border);
  border-radius: var(--radius);
  background: color-mix(in oklab, var(--background) 96%, transparent);
  padding: 0.45rem 0.65rem;
}
.canvas-loading-status,
.active-toggle,
.active-list button {
  display: flex;
  align-items: center;
  gap: 0.65rem;
}
.active-toggle,
.active-list button {
  cursor: pointer;
}
.active-toggle:enabled:hover {
  background: var(--accent);
}
.active-toggle:disabled {
  cursor: default;
}
.active-toggle[aria-expanded='true'] :global(svg) {
  transform: rotate(180deg);
}
.active-list {
  position: absolute;
  top: calc(100% + 0.35rem);
  left: 0;
  overscroll-behavior: contain;
  max-height: min(45vh, 18rem);
  overflow: auto;
  background: var(--popover);
  color: var(--popover-foreground);
  border: 1px solid var(--border);
  border-radius: var(--radius);
  padding: 0.25rem;
  width: min(26rem, 80vw);
}
.active-list button {
  width: 100%;
  padding: 0.45rem;
  text-align: left;
}
.active-name {
  display: flex;
  align-items: center;
  gap: 0.4rem;
  min-width: 0;
  flex: 1;
}
.active-list button:hover,
.active-list button:focus-visible {
  background: var(--accent);
}
@container observation (width < 34rem) {
  .observation-canvas :global(.spine-controls),
  .observation-canvas :global(.canvas-controls),
  .observation-canvas :global(.canvas-progress) {
    margin: 0.375rem;
  }
  .active-list button {
    flex-wrap: wrap;
    justify-content: space-between;
    row-gap: 0.25rem;
  }
  .active-name {
    flex-basis: 100%;
  }
  .active-toggle,
  .canvas-loading-status {
    padding: 0.25rem 0.5rem;
  }
}
.activity-mark {
  width: 0.45rem;
  height: 0.45rem;
  border-radius: 999px;
  background: var(--success);
}
@media (prefers-reduced-motion: reduce) {
  .activity-mark {
    animation: none;
  }
}
</style>
