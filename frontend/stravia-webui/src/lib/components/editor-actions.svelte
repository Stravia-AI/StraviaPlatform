<script lang="ts">
import type { Snippet } from 'svelte'

let { children, 'data-slot': slot }: { children: Snippet; 'data-slot'?: string } = $props()
let stuck = $state(false)

// Tab 聚焦由壳层 main 滚动。按钮换行、字号和安全区都会改变操作栏实际遮挡的高度。
function reserveActionSpace(actions: HTMLElement) {
  const main = actions.closest<HTMLElement>('.shell-main')
  if (!main) return
  const scrollHost = main
  const parent = actions.parentElement

  // 项目功能分区可同时有未保存的操作栏。收起其中一栏时，另一栏仍需保留滚动空间。
  function updateHeight(removed?: HTMLElement) {
    let height = 0
    for (const bar of scrollHost.querySelectorAll<HTMLElement>('[data-editor-actions]')) {
      if (bar !== removed) height = Math.max(height, bar.offsetHeight)
    }
    if (height) scrollHost.style.setProperty('--editor-actions-height', `${height}px`)
    else scrollHost.style.removeProperty('--editor-actions-height')
  }

  let frame = 0
  function updateStuck() {
    frame = 0
    if (!parent) {
      stuck = false
      return
    }
    const style = getComputedStyle(parent)
    const bottomInset = (parseFloat(style.paddingBottom) || 0) + (parseFloat(style.borderBottomWidth) || 0)
    const parentBottom = parent.getBoundingClientRect().bottom - bottomInset
    stuck = parentBottom - actions.getBoundingClientRect().bottom > 1
  }

  function scheduleStuckCheck() {
    if (!frame) frame = requestAnimationFrame(updateStuck)
  }

  const observer = new ResizeObserver(() => {
    // 原生滚动条会占用页面两侧的留白，浮层背景只能延伸到可滚动区域的内缘。
    const left = scrollHost.getBoundingClientRect().left + scrollHost.clientLeft - scrollHost.scrollLeft
    const bar = actions.getBoundingClientRect()
    const space = Math.max(0, Math.min(bar.left - left, left + scrollHost.clientWidth - bar.right))
    actions.style.setProperty('--action-bleed', `${space}px`)
    updateHeight()
    scheduleStuckCheck()
  })
  observer.observe(actions, { box: 'border-box' })
  observer.observe(scrollHost)
  if (parent) observer.observe(parent)
  scrollHost.addEventListener('scroll', scheduleStuckCheck, { passive: true })
  updateHeight()
  updateStuck()

  return () => {
    if (frame) cancelAnimationFrame(frame)
    scrollHost.removeEventListener('scroll', scheduleStuckCheck)
    observer.disconnect()
    updateHeight(actions)
  }
}
</script>

<!-- 操作栏自身保留安全区和文档流高度；未吸底时透明融于页面，吸底遮挡下方字段时浮起为圆角毛玻璃条。 -->
<div
  data-slot={slot}
  data-editor-actions
  data-stuck={stuck ? 'true' : undefined}
  {@attach reserveActionSpace}
  class="editor-actions sticky bottom-0 z-20 mt-auto flex min-w-0 flex-wrap items-center justify-end gap-2 border-t border-border/70 pt-3 pb-[max(var(--page-inset),env(safe-area-inset-bottom))]">
  {@render children()}
</div>

<style>
.editor-actions {
  transition: border-color 180ms ease-out;
}

.editor-actions::before {
  position: absolute;
  inset-block-start: 0.125rem;
  inset-block-end: calc(max(var(--page-inset), env(safe-area-inset-bottom)) - 0.625rem);
  inset-inline: calc(-1 * min(0.75rem, var(--action-bleed, 0px)));
  z-index: -1;
  border: 1px solid transparent;
  border-radius: var(--radius-xl);
  background: transparent;
  pointer-events: none;
  content: '';
  transition:
    background-color 180ms ease-out,
    border-color 180ms ease-out,
    box-shadow 180ms ease-out;
}

.editor-actions[data-stuck='true'] {
  border-top-color: transparent;
}

.editor-actions[data-stuck='true']::before {
  border-color: color-mix(in oklch, var(--border) 85%, transparent);
  background: color-mix(in oklch, var(--popover) 86%, transparent);
  backdrop-filter: blur(14px);
  box-shadow: var(--shadow-md);
}

:global(.shell-main.shell-scrollbar:has([data-editor-actions])) {
  padding-bottom: 0;
  scroll-padding-bottom: calc(var(--editor-actions-height) + 0.5rem);
}
</style>
