import { getContext, setContext } from 'svelte'

export interface InteractionCanvasState {
  readonly chainNames: ReadonlyMap<string, string>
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
