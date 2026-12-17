<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import * as Sheet from '#lib/components/ui/sheet/index.js'
import { onDestroy, tick, type Snippet } from 'svelte'

import type { ObservationInspectorLayout } from '#lib/observation-workspace.svelte.js'

interface Props extends ObservationInspectorLayout {
  selection: string
  canvas?: boolean
  children: Snippet
  onclose: () => void
}
let {
  selection,
  canvas = false,
  children,
  width,
  containerWidth,
  onwidthchange,
  onwidthcommit,
  onclose,
  portalTarget,
}: Props = $props()
const MIN_REM = 28
const MAX_REM = 56
const CANVAS_MIN_REM = 18
const KEY_STEP_REM = 1
// Both table and stacked list can expose the same record. Wait for the split to
// collapse before choosing the visible trigger, without scrolling a panned canvas.
function trigger(key: string): HTMLElement | undefined {
  const candidates = document.querySelectorAll<HTMLElement>(`[data-observation-key="${CSS.escape(key)}"]`)
  for (const element of candidates) if (element.getClientRects().length) return element
}
let returnKey = ''
let resizing = $state(false)
let panel = $state<HTMLElement>()
let body = $state<HTMLElement>()

// Move the existing inspector into the modal, not a second render of the snippet.
// The virtualizer, expanded rows and paused live reader belong to the selection.
function hostInspector(host: HTMLElement) {
  if (!body || !panel) return
  const content = body
  const dock = panel
  host.append(content)
  return () => dock.append(content)
}
let stopResize: (() => void) | undefined

function remPx(): number {
  return (typeof document !== 'undefined' && parseFloat(getComputedStyle(document.documentElement).fontSize)) || 16
}

const maxRem = $derived(containerWidth > 0 ? Math.min(MAX_REM, containerWidth / remPx() - CANVAS_MIN_REM) : MAX_REM)
// Side by side only when both the panel and a usable canvas fit in the workspace, not by viewport.
const stacked = $derived(maxRem < MIN_REM)
const appliedRem = $derived(Math.max(MIN_REM, Math.min(width, maxRem)))

$effect(() => {
  returnKey = selection
  if (stacked) stopResize?.()
  else {
    if (!canvas) trigger(selection)?.scrollIntoView({ block: 'nearest' })
    panel?.focus({ preventScroll: true })
  }
})

onDestroy(() => {
  stopResize?.()
  if (
    !stacked &&
    typeof document !== 'undefined' &&
    (document.activeElement === document.body || panel?.contains(document.activeElement))
  )
    restoreFocus()
})

function restoreFocus(): void {
  void tick().then(() => {
    const element = trigger(returnKey)
    if (!canvas) element?.scrollIntoView({ block: 'nearest' })
    element?.focus({ preventScroll: true })
  })
}

function handleKey(event: KeyboardEvent): void {
  // 浮层可在同一次按键传播中先还原焦点；关闭归属应取按键发生时的目标。
  if (
    event.defaultPrevented ||
    stacked ||
    event.key !== 'Escape' ||
    !(event.target instanceof Node) ||
    !panel?.contains(event.target)
  )
    return
  event.preventDefault()
  onclose()
}

function clampRem(value: number): number {
  return Math.min(maxRem, Math.max(MIN_REM, value))
}

function beginResize(event: PointerEvent): void {
  event.preventDefault()
  stopResize?.()
  resizing = true
  const startX = event.clientX
  const startWidth = appliedRem
  const rem = remPx()
  const handle = event.currentTarget instanceof HTMLElement ? event.currentTarget : null
  const pointerId = event.pointerId
  if (handle && typeof handle.setPointerCapture === 'function') {
    try {
      handle.setPointerCapture(pointerId)
    } catch {
      // 合成指针事件可能不支持 pointer capture，回退到 window 监听。
    }
  }
  let latestRem = startWidth
  let rafId = 0
  let dirty = false
  const flush = () => {
    rafId = 0
    if (!dirty) return
    dirty = false
    onwidthchange(latestRem)
  }
  const move = (next: PointerEvent) => {
    const candidate = clampRem(startWidth + (startX - next.clientX) / rem)
    if (candidate === latestRem) return
    latestRem = candidate
    dirty = true
    if (rafId === 0) rafId = requestAnimationFrame(flush)
  }
  const stop = () => {
    if (rafId !== 0) {
      cancelAnimationFrame(rafId)
      rafId = 0
    }
    if (dirty) {
      dirty = false
      onwidthchange(latestRem)
    }
    resizing = false
    if (handle && typeof handle.hasPointerCapture === 'function' && handle.hasPointerCapture(pointerId)) {
      try {
        handle.releasePointerCapture(pointerId)
      } catch {
        // 节点卸载或指针已失效时忽略释放异常。
      }
    }
    window.removeEventListener('pointermove', move)
    window.removeEventListener('pointerup', stop)
    window.removeEventListener('pointercancel', stop)
    stopResize = undefined
    onwidthcommit(latestRem)
  }
  stopResize = stop
  window.addEventListener('pointermove', move)
  window.addEventListener('pointerup', stop, { once: true })
  window.addEventListener('pointercancel', stop, { once: true })
}

function resizeWithKeyboard(event: KeyboardEvent): void {
  if (event.key !== 'ArrowLeft' && event.key !== 'ArrowRight') return
  event.preventDefault()
  const next = clampRem(appliedRem + (event.key === 'ArrowRight' ? KEY_STEP_REM : -KEY_STEP_REM))
  onwidthchange(next)
  onwidthcommit(next)
}
</script>

<svelte:window onkeydown={handleKey} />
{#if stacked}
  <Sheet.Root
    open
    onOpenChange={(open) => {
      if (!open) onclose()
    }}>
    <Sheet.Content
      portalProps={{ to: portalTarget }}
      side="right"
      width="100%"
      showCloseButton={false}
      aria-describedby={undefined}
      onCloseAutoFocus={(event: Event) => {
        event.preventDefault()
        if (stacked) restoreFocus()
        else panel?.focus()
      }}>
      <Sheet.Title class="sr-only">{m.observation_details()}</Sheet.Title>
      <div class="contents" {@attach hostInspector}></div>
    </Sheet.Content>
  </Sheet.Root>
{/if}
<aside
  hidden={stacked}
  bind:this={panel}
  tabindex="-1"
  class={['inspector', { resizing }]}
  style:--inspector-width={`${appliedRem}rem`}
  aria-label={m.observation_details()}>
  <div
    class="resize-handle"
    aria-label={m.observation_resize_inspector()}
    aria-orientation="horizontal"
    role="slider"
    aria-valuenow={Math.round(appliedRem * 10) / 10}
    aria-valuemin={MIN_REM}
    aria-valuemax={Math.max(MIN_REM, Math.round(maxRem * 10) / 10)}
    tabindex="0"
    onpointerdown={beginResize}
    onkeydown={resizeWithKeyboard}>
  </div>
  <div class="contents" bind:this={body}>{@render children()}</div>
</aside>

<style>
.inspector {
  position: relative;
  flex-shrink: 0;
  z-index: 5;
  display: flex;
  width: var(--inspector-width);
  max-width: 100%;
  flex-direction: column;
  border-inline-start: 1px solid var(--border);
  background: var(--background);
}
.inspector[hidden] {
  display: none;
}
.resize-handle {
  position: absolute;
  z-index: 1;
  inset-block: 0;
  inset-inline-start: -0.35rem;
  width: 0.7rem;
  cursor: col-resize;
  background: transparent;
}
.resize-handle:focus-visible {
  outline-offset: -3px;
}
.resizing {
  user-select: none;
  contain: layout style;
}
.resizing > :not(.resize-handle) {
  pointer-events: none;
}
</style>
