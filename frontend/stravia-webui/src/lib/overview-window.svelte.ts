import { onMount } from 'svelte'
import { liveStatsWindow } from '#lib/stats-window.js'

/** Read the latest 24 hours of stats buckets; advance only when the open bucket changes. */
export function overviewWindow() {
  const day = 86_400_000
  let range = $state.raw(liveStatsWindow(day))
  onMount(() => {
    const timer = setInterval(() => {
      const next = liveStatsWindow(day)
      if (next.end_at !== range.end_at) range = next
    }, 60_000)
    return () => clearInterval(timer)
  })
  return () => range
}
