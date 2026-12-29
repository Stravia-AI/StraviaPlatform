<script lang="ts">
import Range from '@dawnroof/ui/components/stats-range'
import type { StatsRangeValue } from '@dawnroof/ui/utils/stats-window'
import { formatLogTime } from '#lib/format.js'
import { localeState } from '#lib/localization.svelte.js'
import { pickerLabels } from '#lib/picker-labels.js'
import { goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { page } from '$app/state'
import { HOUR_MS, STATS_PRESET_HOURS, type StatsRange } from '#lib/stats-view.js'
import { parseEnum } from '#lib/view-state-storage.js'
import * as m from '#lib/paraglide/messages.js'
let { range = $bindable(), projectScoped }: { range: StatsRange; projectScoped: boolean } = $props()

function changeRange({ live, startMs, endMs }: StatsRangeValue): void {
  const duration = endMs - startMs
  const moved = range.live !== live || !live || range.window.end_at - range.window.start_at !== duration
  const hours = live ? (parseEnum(String(duration / HOUR_MS), STATS_PRESET_HOURS) ?? '') : ''
  range = { live, hours, window: { start_at: startMs, end_at: endMs } }
  if (!projectScoped || !moved) return
  const query = live ? 'duration_ms=' + duration : 'start_at=' + startMs + '&end_at=' + endMs
  void goto(resolve(page.url.pathname + '?' + query), { replace: true, reset: false })
}
const presets = $derived([
  { hours: 6, label: m.stats_last_6h() },
  { hours: 24, label: m.stats_last_24h() },
  { hours: 72, label: m.stats_last_3d() },
  { hours: 168, label: m.stats_last_7d() },
  { hours: 360, label: m.stats_last_15d() },
  { hours: 720, label: m.stats_last_30d() },
  { hours: 2160, label: m.stats_last_90d() },
  { hours: 8760, label: m.stats_last_1y() },
])
// Range 按时长匹配选项；历史窗口的同长实时入口由「返回实时」提供。
const availablePresets = $derived(
  range.live ? presets : presets.filter(({ hours }) => hours * HOUR_MS !== range.window.end_at - range.window.start_at),
)
</script>

<Range
  presets={availablePresets}
  formatTime={formatLogTime}
  locale={localeState.current}
  bind:range={() => ({ live: range.live, startMs: range.window.start_at, endMs: range.window.end_at }), changeRange}
  labels={{
    custom: m.observation_custom_range(),
    range: m.stats_date_time_range(),
    returnLive: m.stats_return_live(),
    help: m.stats_range_help(),
    start: m.stats_range_start(),
    end: m.stats_range_end(),
    invalid: m.stats_range_time_invalid(),
    order: m.stats_range_order_invalid(),
    future: m.stats_range_future_invalid(),
    cancel: m.common_cancel(),
    apply: m.stats_apply_range(),
    close: m.common_close(),
    select: m.stats_select_time_range(),
    older: m.stats_previous_window(),
    newer: m.stats_next_window(),
    live: m.observation_live(),
    picker: pickerLabels(),
  }} />
