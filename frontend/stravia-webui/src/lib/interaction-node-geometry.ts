import type { LayoutRequest, LayoutRoot } from './interaction-layout'

export const interactionNodeWidth = 288
export const interactionNodeHeight = 256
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

type Point = { x: number; y: number }
export function compensateViewport(
  before: ReadonlyMap<string, Point>,
  after: ReadonlyMap<string, Point>,
  camera: Point & { zoom: number },
  width: number,
  height: number,
) {
  let closest = Infinity
  let result = camera
  for (const [id, point] of before) {
    const next = after.get(id)
    if (!next) continue
    const distance = Math.hypot(
      camera.x + (point.x + interactionNodeWidth / 2) * camera.zoom - width / 2,
      camera.y + (point.y + interactionNodeHeight / 2) * camera.zoom - height / 2,
    )
    if (distance >= closest) continue
    closest = distance
    result = {
      x: camera.x + (point.x - next.x) * camera.zoom,
      y: camera.y + (point.y - next.y) * camera.zoom,
      zoom: camera.zoom,
    }
  }
  return result
}
