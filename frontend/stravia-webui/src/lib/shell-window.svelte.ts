import { onMount } from 'svelte'
import { userPrefersMode } from 'mode-watcher'
import { createWindowChrome } from '#lib/window-chrome.js'

/** Bind titlebar state to this startup or application surface and release it on unmount. */
export function useShellWindow() {
  const windowChrome = createWindowChrome()
  const windowMaterial = windowChrome.material
  const translucentChrome = windowMaterial !== 'opaque'
  let isWindowMaximized = $state(false)
  let isWindowFullscreen = $state(false)
  const showWindowFrame = $derived(
    windowChrome.controls === 'custom' && windowMaterial === 'opaque' && !isWindowMaximized,
  )
  const showNativeTrafficLights = $derived(windowChrome.controls === 'native' && !isWindowFullscreen)
  $effect(() => {
    const themePreference = userPrefersMode.current
    windowChrome.syncTheme(themePreference === 'system' ? null : themePreference)
  })

  onMount(() => {
    if (windowChrome.controls === 'none') return
    // Startup and application surfaces may briefly overlap during the hand-off.
    let releaseWindowMaterial: (() => void) | undefined
    if (translucentChrome) {
      const root = document.documentElement
      const owners = Number.parseInt(root.dataset.windowMaterialOwners ?? '0', 10) || 0
      root.dataset.windowMaterialOwners = String(owners + 1)
      root.dataset.windowMaterial = windowMaterial
      root.classList.add('window-material')
      releaseWindowMaterial = () => {
        const remaining = Math.max(0, (Number.parseInt(root.dataset.windowMaterialOwners ?? '1', 10) || 1) - 1)
        if (remaining === 0) {
          delete root.dataset.windowMaterialOwners
          delete root.dataset.windowMaterial
          root.classList.remove('window-material')
        } else {
          root.dataset.windowMaterialOwners = String(remaining)
        }
      }
    }
    let disposed = false
    let stopObservation: (() => void) | undefined
    const observing =
      windowChrome.controls === 'custom'
        ? windowChrome.observeMaximized((maximized) => (isWindowMaximized = maximized))
        : windowChrome.observeFullscreen((fullscreen) => (isWindowFullscreen = fullscreen))
    void observing.then((stop) => {
      if (disposed) stop()
      else stopObservation = stop
    })
    return () => {
      disposed = true
      releaseWindowMaterial?.()
      stopObservation?.()
    }
  })
  return {
    windowChrome,
    translucentChrome,
    get maximized() {
      return isWindowMaximized
    },
    get showFrame() {
      return showWindowFrame
    },
    get trafficLights() {
      return showNativeTrafficLights
    },
  }
}
