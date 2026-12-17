<script lang="ts">
import { onMount } from 'svelte'
import { goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { page } from '$app/state'
import { liveStatsWindow, parseLocalStatsDateTime } from '#lib/stats-window.js'
import { localDateTime } from '#lib/local-date-time.js'
import { HOUR_MS, STATS_PRESET_HOURS, type StatsRange } from '#lib/stats-view.js'
import { parseEnum } from '#lib/view-state-storage.js'
import * as Dialog from '#lib/components/ui/dialog/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import DateTimePicker from '#lib/components/date-time-picker.svelte'
import * as m from '#lib/paraglide/messages.js'
import { Button } from '#lib/components/ui/button/index.js'
import TimeWindowControls from '#lib/components/time-window-controls.svelte'

let { range = $bindable(), projectScoped }: { range: StatsRange; projectScoped: boolean } = $props()
const { live, window, hours } = $derived(range)
const spanMs = $derived(window.end_at - window.start_at)
let rangeOpen = $state(false)
let draftStart = $state('')
let draftEnd = $state('')
const draftStartMs = $derived(parseLocalStatsDateTime(draftStart))
const draftEndMs = $derived(parseLocalStatsDateTime(draftEnd))
// 每个问题就地显示在出问题的字段下；整刻钟规则本身只在对话框说明里出现一次。
const startIssue = $derived(draftStartMs == null ? m.stats_range_time_invalid() : null)
const endIssue = $derived.by(() => {
  if (draftEndMs == null) return m.stats_range_time_invalid()
  if (draftStartMs != null && draftEndMs <= draftStartMs) return m.stats_range_order_invalid()
  if (draftEndMs > liveStatsWindow(spanMs).end_at) return m.stats_range_future_invalid()
  return null
})
const validDraftRange = $derived(startIssue == null && endIssue == null)
onMount(() => {
  const timer = setInterval(() => {
    if (!live || document.hidden) return
    const current = liveStatsWindow(spanMs)
    if (current.end_at !== window.end_at) range = { ...range, window: current }
  }, 30_000)
  return () => {
    clearInterval(timer)
  }
})
function changeRange(next: StatsRange): void {
  range = next
  if (!projectScoped) return
  const { window: bounds } = next
  const query = next.live
    ? 'duration_ms=' + (bounds.end_at - bounds.start_at)
    : 'start_at=' + bounds.start_at + '&end_at=' + bounds.end_at
  void goto(resolve(page.url.pathname + '?' + query), { replace: true, reset: false })
}
function selectPreset(value: string): void {
  const preset = parseEnum(value, STATS_PRESET_HOURS)
  if (!preset) return
  changeRange({ hours: preset, live: true, window: liveStatsWindow(Number(preset) * HOUR_MS) })
}
function shiftWindow(direction: -1 | 1): void {
  const start_at = window.start_at + direction * spanMs
  const end_at = start_at + spanMs
  if (start_at < 0 || end_at > liveStatsWindow(spanMs).end_at) return
  changeRange({ hours, live: false, window: { start_at, end_at } })
}
function returnLive(): void {
  changeRange({ hours, live: true, window: liveStatsWindow(spanMs) })
}
function openRange(): void {
  draftStart = localDateTime(window.start_at)
  draftEnd = localDateTime(window.end_at)
  rangeOpen = true
}
function applyRange(): void {
  if (!validDraftRange || draftStartMs == null || draftEndMs == null) return
  changeRange({ hours: '', live: false, window: { start_at: draftStartMs, end_at: draftEndMs } })
  rangeOpen = false
}
const windowPresets = $derived([
  { value: '6', label: m.stats_last_6h() },
  { value: '24', label: m.stats_last_24h() },
  { value: '72', label: m.stats_last_3d() },
  { value: '168', label: m.stats_last_7d() },
  { value: '360', label: m.stats_last_15d() },
  { value: '720', label: m.stats_last_30d() },
  { value: '2160', label: m.stats_last_90d() },
  { value: '8760', label: m.stats_last_1y() },
])
const selectedPresetLabel = $derived(
  windowPresets.find((preset) => preset.value === hours)?.label ?? m.observation_custom_range(),
)
</script>

<TimeWindowControls
  presets={windowPresets}
  value={hours}
  selectedLabel={selectedPresetLabel}
  startMs={window.start_at}
  endMs={window.end_at}
  {live}
  selectLabel={m.stats_select_time_range()}
  rangeLabel={m.stats_date_time_range()}
  olderLabel={m.stats_previous_window()}
  newerLabel={m.stats_next_window()}
  olderDisabled={window.start_at < spanMs}
  newerDisabled={window.end_at + spanMs > liveStatsWindow(spanMs).end_at}
  onpreset={selectPreset}
  onolder={() => shiftWindow(-1)}
  onnewer={() => shiftWindow(1)}
  onrange={openRange}
  trailing={liveAction} />
{#snippet liveAction()}
  {#if !live}<Button variant="ghost" size="sm" onclick={returnLive}>{m.stats_return_live()}</Button>{/if}
{/snippet}
<Dialog.Root bind:open={rangeOpen}>
  <Dialog.Content>
    <Dialog.Header>
      <Dialog.Title>{m.stats_date_time_range()}</Dialog.Title>
      <Dialog.Description>{m.stats_range_help()}</Dialog.Description>
    </Dialog.Header>
    <form
      class="flex flex-col gap-4"
      onsubmit={(event) => {
        event.preventDefault()
        applyRange()
      }}>
      <Field.FieldGroup>
        <Field.Field data-invalid={startIssue != null || undefined}>
          <Field.FieldLabel for="stats-start">{m.stats_range_start()}</Field.FieldLabel>
          <DateTimePicker
            id="stats-start"
            minuteStep={15}
            required
            bind:value={draftStart}
            aria-invalid={startIssue != null}
            aria-describedby={startIssue ? 'stats-start-error' : undefined} />
          {#if startIssue}<Field.FieldError id="stats-start-error">{startIssue}</Field.FieldError>{/if}
        </Field.Field>
        <Field.Field data-invalid={endIssue != null || undefined}>
          <Field.FieldLabel for="stats-end">{m.stats_range_end()}</Field.FieldLabel>
          <DateTimePicker
            id="stats-end"
            minuteStep={15}
            required
            bind:value={draftEnd}
            aria-invalid={endIssue != null}
            aria-describedby={endIssue ? 'stats-end-error' : undefined} />
          {#if endIssue}<Field.FieldError id="stats-end-error">{endIssue}</Field.FieldError>{/if}
        </Field.Field>
      </Field.FieldGroup>
      <Dialog.Footer>
        <Button type="button" variant="outline" onclick={() => (rangeOpen = false)}>{m.common_cancel()}</Button>
        <Button type="submit" disabled={!validDraftRange}>{m.stats_apply_range()}</Button>
      </Dialog.Footer>
    </form>
  </Dialog.Content>
</Dialog.Root>
