<script lang="ts">
import { useViewport } from '@xyflow/svelte'

let { gap = 24, dotRadius = 0.75 }: { gap?: number; dotRadius?: number } = $props()

const viewport = useViewport()
let layer = $state<HTMLDivElement>()
let appliedZoom = -1

// 用固定尺寸的 CSS radial-gradient 平铺层配合 translate3d 跟随平移：
// 平移期间 zoom 不变，背景图与尺寸保持静态，浏览器仅在 GPU 合成层移动，不触发整屏 SVG 重绘光栅化。
$effect(() => {
  const el = layer
  if (!el) return
  const { x, y, zoom } = viewport.current
  const scaledGap = Math.max(4, gap * zoom)
  if (zoom !== appliedZoom) {
    appliedZoom = zoom
    el.style.setProperty('--grid-gap', `${scaledGap}px`)
    el.style.setProperty('--grid-dot', `${Math.max(0.5, dotRadius * zoom)}px`)
  }
  const offsetX = ((x % scaledGap) + scaledGap) % scaledGap
  const offsetY = ((y % scaledGap) + scaledGap) % scaledGap
  el.style.transform = `translate3d(${offsetX}px, ${offsetY}px, 0)`
})
</script>

<div class="svelte-flow__container canvas-dot-grid-host" aria-hidden="true">
  <div bind:this={layer} class="canvas-dot-grid"></div>
</div>

<style>
.canvas-dot-grid-host {
  position: absolute;
  inset: 0;
  z-index: -1;
  overflow: hidden;
  pointer-events: none;
}
.canvas-dot-grid {
  position: absolute;
  inset: calc(-1 * var(--grid-gap, 24px));
  background-image: radial-gradient(
    circle,
    var(--border) var(--grid-dot, 0.75px),
    transparent calc(var(--grid-dot, 0.75px) + 0.5px)
  );
  background-size: var(--grid-gap, 24px) var(--grid-gap, 24px);
  will-change: transform;
}
</style>
