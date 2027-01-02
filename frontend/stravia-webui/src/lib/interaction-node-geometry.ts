import type { Turn, Capsule } from './interaction-spine-collapse'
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

/** 只在轨道所属路径中找最靠近视口中心的可见刻度，距离与交集均按屏幕像素计算。 */
export function resolveViewportTurn(
  path: readonly Turn[],
  hidden: ReadonlyMap<string, Capsule>,
  positions: ReadonlyMap<string, Required<Point>>,
  { x, y, zoom, width, height }: { x: number; y: number; zoom: number; width: number; height: number },
  previousId?: string,
): string | undefined {
  if (zoom <= 0 || width <= 0 || height <= 0) return
  const w = interactionNodeWidth * zoom
  let bestId: string | undefined
  let bestDistance = Infinity
  let previousDistance = Infinity
  const previousMark = previousId && (hidden.get(previousId)?.members[0].item.id ?? previousId)
  for (const { item } of path) {
    const capsule = hidden.get(item.id)
    if (capsule && capsule.members[0].item.id !== item.id) continue
    const pos = positions.get(capsule?.id ?? item.id)
    if (!pos) continue
    const left = x + pos.x * zoom
    const top = y + pos.y * zoom
    const h = pos.height * zoom
    if (Math.min(width, left + w) - Math.max(0, left) < 12 || Math.min(height, top + h) - Math.max(0, top) < 12)
      continue
    const distance = Math.hypot(left + w / 2 - width / 2, top + h / 2 - height / 2)
    if (item.id === previousMark) previousDistance = distance
    if (distance < bestDistance) {
      bestDistance = distance
      bestId = item.id
    }
  }
  // 上一刻度仍可见时，新刻度至少再近 24px 才切换。
  return bestId && previousDistance <= bestDistance + 24 ? previousMark : bestId
}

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
