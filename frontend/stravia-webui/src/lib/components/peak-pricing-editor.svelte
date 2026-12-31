<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { localeState } from '#lib/localization.svelte.js'
import TimezoneSelect from '@dawnroof/ui/components/timezone-select'
import PlusIcon from '@lucide/svelte/icons/plus'
import Trash2Icon from '@lucide/svelte/icons/trash-2'
import { tick } from 'svelte'

import { Button } from '#lib/components/ui/button/index.js'
import { Checkbox } from '#lib/components/ui/checkbox/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import DateTimePicker from './date-time-picker.svelte'
import { Input } from '#lib/components/ui/input/index.js'
import { isoWeekdays, peakFormPrefill, type PeakForm } from './price-form.js'

interface Props {
  value: PeakForm | null
  disabled?: boolean
  idPrefix?: string
  onTouch?: () => void
  class?: string
}

let { value = $bindable(), disabled = false, idPrefix = 'price', onTouch, class: className }: Props = $props()

function addPeak(): void {
  value = peakFormPrefill()
  onTouch?.()
  void tick().then(() => document.getElementById(`${idPrefix}-peak-timezone`)?.focus())
}

function selectTimezone(peak: PeakForm, timezone: string): void {
  if (peak.timezone === timezone) return
  peak.timezone = timezone
  onTouch?.()
}

function removePeak(): void {
  value = null
  onTouch?.()
}

function toggleWeekday(peak: PeakForm, day: number, checked: boolean): void {
  peak.weekdays = checked
    ? [...new Set([...peak.weekdays, day])].sort()
    : peak.weekdays.filter((candidate) => candidate !== day)
  onTouch?.()
}

function addRange(peak: PeakForm): void {
  peak.ranges.push({ start: '', end: '' })
  onTouch?.()
}

function removeRange(peak: PeakForm, index: number): void {
  peak.ranges.splice(index, 1)
  onTouch?.()
}

function weekdayLabel(day: number): string {
  switch (day) {
    case 1:
      return m.pricing_weekday_mon()
    case 2:
      return m.pricing_weekday_tue()
    case 3:
      return m.pricing_weekday_wed()
    case 4:
      return m.pricing_weekday_thu()
    case 5:
      return m.pricing_weekday_fri()
    case 6:
      return m.pricing_weekday_sat()
    default:
      return m.pricing_weekday_sun()
  }
}
</script>

<div class={['flex flex-col gap-3', className]} data-peak-pricing-editor>
  <div class="flex flex-wrap items-center justify-between gap-2">
    <p class="flex items-center gap-2 text-sm font-medium">
      {m.pricing_peak_title()}
      <Field.Help hint={m.pricing_peak_help()} />
    </p>
    {#if value}
      <Button type="button" variant="ghost" size="sm" {disabled} onclick={removePeak}>
        <Trash2Icon data-icon="inline-start" />{m.pricing_peak_remove()}
      </Button>
    {/if}
  </div>

  {#if value}
    {@const peak = value}
    <div class="grid gap-3 grid-cols-[repeat(auto-fit,minmax(min(100%,12rem),1fr))]">
      <Field.Field orientation="vertical">
        <Field.Label for={`${idPrefix}-peak-timezone`}>{m.pricing_peak_timezone()}</Field.Label>
        <TimezoneSelect
          id={`${idPrefix}-peak-timezone`}
          bind:value={() => peak.timezone, (timezone: string) => selectTimezone(peak, timezone)}
          defaultToBrowser={false}
          aria-invalid={!peak.timezone.trim()}
          locale={localeState.current}
          labels={{
            placeholder: m.pricing_peak_timezone_placeholder(),
            search: m.pricing_peak_timezone_search(),
            clear: m.pricing_peak_timezone_clear(),
            empty: m.pricing_peak_timezone_empty(),
            currentGroup: m.pricing_peak_timezone_detected(),
            currentBadge: m.pricing_peak_timezone_current(),
            groups: {
              Africa: m.pricing_peak_timezone_africa(),
              America: m.pricing_peak_timezone_america(),
              Antarctica: m.pricing_peak_timezone_antarctica(),
              Arctic: m.pricing_peak_timezone_arctic(),
              Asia: m.pricing_peak_timezone_asia(),
              Atlantic: m.pricing_peak_timezone_atlantic(),
              Australia: m.pricing_peak_timezone_australia(),
              Etc: m.pricing_peak_timezone_etc(),
              Europe: m.pricing_peak_timezone_europe(),
              Indian: m.pricing_peak_timezone_indian(),
              Pacific: m.pricing_peak_timezone_pacific(),
            },
          }}
          {disabled} />
      </Field.Field>
      <Field.Field orientation="vertical">
        <Field.Label for={`${idPrefix}-peak-multiplier`}>{m.pricing_peak_multiplier()}</Field.Label>
        <Input
          id={`${idPrefix}-peak-multiplier`}
          class="font-technical tabular-nums"
          inputmode="decimal"
          bind:value={peak.multiplier}
          oninput={() => onTouch?.()}
          {disabled} />
      </Field.Field>
    </div>
    <Field.Field orientation="vertical">
      <Field.Label>{m.pricing_peak_weekdays()}</Field.Label>
      <div class="flex flex-wrap gap-x-4 gap-y-2" role="group" aria-label={m.pricing_peak_weekdays()}>
        {#each isoWeekdays as day (day)}
          {@const weekdayCheckboxId = `${idPrefix}-peak-weekday-${day}`}
          <div class="flex items-center gap-1.5 text-sm">
            <Checkbox
              id={weekdayCheckboxId}
              checked={peak.weekdays.includes(day)}
              {disabled}
              onCheckedChange={(checked) => toggleWeekday(peak, day, Boolean(checked))} />
            <label for={weekdayCheckboxId} class="cursor-pointer select-none">{weekdayLabel(day)}</label>
          </div>
        {/each}
      </div>
    </Field.Field>
    <div class="flex flex-col gap-3">
      <div class="flex items-center justify-between gap-2">
        <span class="text-sm font-medium">{m.pricing_peak_ranges()}</span>
        <Button type="button" variant="outline" size="sm" {disabled} onclick={() => addRange(peak)}>
          <PlusIcon data-icon="inline-start" />{m.pricing_peak_add_range()}
        </Button>
      </div>
      {#each peak.ranges as range, index (range)}
        <div class="flex flex-wrap items-end gap-3">
          <Field.Field orientation="vertical" class="min-w-32 flex-1">
            <Field.Label for={`${idPrefix}-peak-range-${index}-start`}>{m.pricing_peak_range_start()}</Field.Label>
            <DateTimePicker
              id={`${idPrefix}-peak-range-${index}-start`}
              type="time"
              required
              bind:value={
                () => range.start,
                (time: string) => {
                  range.start = time
                  onTouch?.()
                }
              }
              {disabled} />
          </Field.Field>
          <Field.Field orientation="vertical" class="min-w-32 flex-1">
            <Field.Label for={`${idPrefix}-peak-range-${index}-end`}>
              {m.pricing_peak_range_end()}{range.end === '24:00' ? ' (24:00)' : ''}
            </Field.Label>
            <!-- 终点为午夜时，选择器用 00:00 表示，定价规则用 24:00 表示当天结束。 -->
            <DateTimePicker
              id={`${idPrefix}-peak-range-${index}-end`}
              type="time"
              required
              bind:value={
                () => (range.end === '24:00' ? '00:00' : range.end),
                (time: string) => {
                  range.end = time === '00:00' ? '24:00' : time
                  onTouch?.()
                }
              }
              {disabled} />
          </Field.Field>
          <Button
            type="button"
            variant="ghost"
            size="icon"
            class="mb-0.5"
            aria-label={m.pricing_peak_remove_range({ range: index + 1 })}
            {disabled}
            onclick={() => removeRange(peak, index)}>
            <Trash2Icon />
          </Button>
        </div>
      {/each}
    </div>
  {:else}
    <Button type="button" variant="outline" size="sm" class="self-start" {disabled} onclick={addPeak}>
      <PlusIcon data-icon="inline-start" />{m.pricing_peak_add()}
    </Button>
  {/if}
</div>
