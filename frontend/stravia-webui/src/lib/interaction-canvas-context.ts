import { getContext, setContext } from 'svelte'

export interface InteractionCanvasState {
  readonly chainNames: ReadonlyMap<string, string>
  readonly zoomTier: import('./interaction-node-geometry').ZoomTier
  readonly turns: ReadonlyMap<string, import('./interaction-spine-collapse').Turn>
  readonly expanded: ReadonlyMap<string, { start: number; end: number }>
  collapse(first: string): void
  readonly highlightedId?: string
  readonly suppressPreviewHover: boolean
  lockPreview(): () => void
}

const INTERACTION_CANVAS_CONTEXT = Symbol('interaction-canvas-state')

export function setInteractionCanvasState(state: InteractionCanvasState): void {
  setContext(INTERACTION_CANVAS_CONTEXT, state)
}

export function getInteractionCanvasState(): InteractionCanvasState | undefined {
  return getContext<InteractionCanvasState | undefined>(INTERACTION_CANVAS_CONTEXT)
}
