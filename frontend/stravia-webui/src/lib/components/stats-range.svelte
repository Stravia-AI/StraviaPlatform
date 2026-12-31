<script lang="ts">
import { onMount } from 'svelte'
import { toast } from 'svelte-sonner'
import type { StatsRangeValue } from '@dawnroof/ui/utils/stats-window'
import TimeWindowPicker from './time-window-picker.svelte'
import { localDateTime } from '#lib/local-date-time.js'
import { goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { page } from '$app/state'
import { HOUR_MS, STATS_PRESET_HOURS, type StatsRange } from '#lib/stats-view.js'
import { liveStatsWindow, statsPickerWindow } from '#lib/stats-window.js'
import { parseEnum } from '#lib/view-state-storage.js'
import * as m from '#lib/paraglide/messages.js'
let { range = $bindable(), projectScoped }: { range: StatsRange; projectScoped: boolean } = $props()

const selected = $derived({ live: range.live, startMs: range.window.start_at, endMs: range.window.end_at })
let limit = $state(liveStatsWindow(0).end_at)

function changeRange(value: StatsRangeValue): void {
  const window = statsPickerWindow(value)
  if (!window) {
    toast.error(m.stats_range_time_invalid())
    return
  }
  const { live } = value
  const duration = window.end_at - window.start_at
  const moved = range.live !== live || !live || range.window.end_at - range.window.start_at !== duration
  const hours = live ? (parseEnum(String(duration / HOUR_MS), STATS_PRESET_HOURS) ?? '') : ''
  range = { live, hours, window }
  if (!projectScoped || !moved) return
  const query = live ? 'duration_ms=' + duration : 'start_at=' + window.start_at + '&end_at=' + window.end_at
  void goto(resolve(page.url.pathname + '?' + query), { replace: true, reset: false })
}
function syncLimit(): void {
  if (document.hidden) return
  limit = liveStatsWindow(0).end_at
  if (range.live && limit !== range.window.end_at) changeRange(selected)
}
onMount(() => {
  const timer = setInterval(syncLimit, 30_000)
  return () => clearInterval(timer)
})
const presets = $derived([
  { durationMs: 6 * HOUR_MS, label: m.stats_last_6h() },
  { durationMs: 24 * HOUR_MS, label: m.stats_last_24h() },
  { durationMs: 72 * HOUR_MS, label: m.stats_last_3d() },
  { durationMs: 168 * HOUR_MS, label: m.stats_last_7d() },
  { durationMs: 360 * HOUR_MS, label: m.stats_last_15d() },
  { durationMs: 720 * HOUR_MS, label: m.stats_last_30d() },
  { durationMs: 2160 * HOUR_MS, label: m.stats_last_90d() },
  { durationMs: 8760 * HOUR_MS, label: m.stats_last_1y() },
])
</script>

<svelte:document onvisibilitychange={syncLimit} />
<TimeWindowPicker
  {presets}
  groupLabel={m.stats_select_time_range()}
  minuteStep={15}
  min={localDateTime(0)}
  max={localDateTime(limit)}
  bind:range={() => selected, changeRange}
  labels={{
    range: m.stats_date_time_range(),
    start: m.stats_range_start(),
    end: m.stats_range_end(),
    invalid: m.stats_range_time_invalid(),
    bounds: m.stats_range_future_invalid(),
    apply: m.stats_apply_range(),
    previous: m.stats_previous_window(),
    next: m.stats_next_window(),
  }} />
