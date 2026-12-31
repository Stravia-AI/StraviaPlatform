import type { LayoutRequest, LayoutRoot } from './interaction-layout'

export const interactionNodeWidth = 288
export const interactionNodeHeight = 256
export const expandedNodeHeight = interactionNodeHeight + 56
export const capsuleHeight = 76
export const rootGap = 56
export const shelfWidth = 4 * interactionNodeWidth + 3 * rootGap

export function canonicalLayout(roots: LayoutRoot[], edges: LayoutRequest['edges']) {
  return {
    roots: roots
      .map((root) => ({ ...root, interactions: root.interactions.toSorted((a, b) => a.id.localeCompare(b.id)) }))
      .sort((a, b) => a.id.localeCompare(b.id)),
    edges: edges.toSorted((a, b) => a.source.localeCompare(b.source) || a.target.localeCompare(b.target)),
  }
}

export type ZoomTier = 'overview' | 'summary' | 'detail'
export function zoomTier(zoom: number, previous?: ZoomTier): ZoomTier {
  const threshold = (limit: number, above: boolean) => limit + (previous ? (above ? -0.015 : 0.015) : 0)
  if (zoom < threshold(0.35, previous !== 'overview')) return 'overview'
  return zoom < threshold(0.6, previous === 'detail') ? 'summary' : 'detail'
}

type Point = { x: number; y: number; height?: number }
const centerY = (p: Point) => p.y + (p.height ?? interactionNodeHeight) / 2

export function contextViewport(target: Point, previous: Point[], width: number, height: number, inset: number) {
  const left = Math.min(target.x, ...previous.map((p) => p.x))
  const right = Math.max(target.x, ...previous.map((p) => p.x)) + interactionNodeWidth
  const top = Math.min(target.y, ...previous.map((p) => p.y))
  const bottom = target.y + (target.height ?? interactionNodeHeight)
  const available = height - 2 * inset
  if ((right - left) * 0.72 <= width - 32 && previous.length > 1 && (bottom - top) * 0.72 > height - inset) {
    // 短视口优先完整展示最近两轮，不在顶栏下仅露出上一张卡的尾部。
    return contextViewport(target, previous.slice(0, 1), width, height, inset)
  }
  const zoom = Math.max(
    0.18,
    Math.min(
      1,
      (width - 32) / interactionNodeWidth,
      Math.max(0.72, Math.min((width - 32) / (right - left), available / (bottom - top))),
    ),
  )
  // 可读下限放不下完整三轮时，保证目标卡优先且不被控件遮挡。
  const x =
    width / 2 - ((right - left) * zoom <= width - 32 ? (left + right) / 2 : target.x + interactionNodeWidth / 2) * zoom
  const y = Math.min(height / 2 - ((top + bottom) / 2) * zoom, height - inset - bottom * zoom)
  return { x, y, zoom }
}
export function compensateViewport(
  before: ReadonlyMap<string, Point>,
  after: ReadonlyMap<string, Point>,
  camera: Point & { zoom: number },
  width: number,
  height: number,
  anchor?: { from: string; to: string },
  remap?: (id: string) => string,
) {
  let closest = Infinity
  let result = camera
  for (const [id, point] of before) {
    const pinned = anchor?.from === id
    const next = after.get(pinned ? anchor.to : (remap?.(id) ?? id))
    if (!next) continue
    const distance = pinned
      ? -1
      : Math.hypot(
          camera.x + (point.x + interactionNodeWidth / 2) * camera.zoom - width / 2,
          camera.y + centerY(point) * camera.zoom - height / 2,
        )
    if (distance >= closest) continue
    closest = distance
    result = {
      x: camera.x + (point.x - next.x) * camera.zoom,
      y: camera.y + (centerY(point) - centerY(next)) * camera.zoom,
      zoom: camera.zoom,
    }
  }
  return result
}
