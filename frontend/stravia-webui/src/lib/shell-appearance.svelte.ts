import { browser } from '$app/env'
import { mode } from 'mode-watcher'
import { appearance } from '#lib/appearance.svelte.js'

/** Restore the personal palette before first paint and keep host surfaces in sync until layout teardown. */
export function useShellAppearance() {
  if (browser) {
    appearance.restore()
    document.documentElement.style.removeProperty('background-color')
  }
  // 首次挂载只记录表面色。保留 ModeWatcher 对文字和控件的即时换色，仅让壳层底色补间。
  let previousPaint: { mode: string; palette: string; paper: string; sidebar: string } | undefined
  $effect(() => {
    const scheme = mode.current
    if (!scheme) return
    const root = document.documentElement
    const style = getComputedStyle(root)
    const next = {
      mode: scheme,
      palette: appearance.palette,
      paper: style.getPropertyValue('--background').trim(),
      sidebar: style.getPropertyValue('--sidebar').trim(),
    }
    document.querySelector('meta[name="theme-color"]')?.setAttribute('content', next.paper)
    const previous = previousPaint
    previousPaint = next
    if (!previous || (previous.mode === scheme && previous.palette === next.palette)) return
    if (matchMedia('(prefers-reduced-motion: reduce)').matches) return

    const animations: Animation[] = []
    const sameMode = previous.mode === scheme
    function blend(selector: string, before: string, after: string) {
      // 跨明暗从接近新纸面的亮度开始，避免经过灰底灰字。末帧自动回到当前 CSS 表面。
      const from = sameMode ? before : `color-mix(in oklab, ${after}, ${before} 7%)`
      for (const surface of document.querySelectorAll(selector)) {
        animations.push(surface.animate([{ backgroundColor: from, offset: 0 }], { duration: 170, easing: 'ease-out' }))
      }
    }
    if (root.dataset.background === 'none') blend('.shell-wallpaper', previous.paper, next.paper)
    if (!root.classList.contains('window-material')) {
      blend('.shell-titlebar, [data-slot="sidebar-inner"]', previous.sidebar, next.sidebar)
    }
    return () => {
      for (const animation of animations) animation.cancel()
    }
  })
}
