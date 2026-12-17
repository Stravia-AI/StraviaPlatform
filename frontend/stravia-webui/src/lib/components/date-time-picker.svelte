<script lang="ts">
import CalendarIcon from '@lucide/svelte/icons/calendar'
import ClockIcon from '@lucide/svelte/icons/clock'
import { parseDate, type DateValue } from '@internationalized/date'
import { Button } from '#lib/components/ui/button/index.js'
import { Calendar } from '#lib/components/ui/calendar/index.js'
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import * as Popover from '#lib/components/ui/popover/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import { isLocalDate, isLocalTime, localDateTime, localTimestamp } from '#lib/local-date-time.js'
import * as m from '#lib/paraglide/messages.js'
import { getLocale } from '#lib/paraglide/runtime.js'

interface Props {
  id: string
  /** 本地日期、24 小时时刻或用 T 分隔的本地日期时间；空串表示未设置。 */
  value: string
  type?: 'date' | 'time' | 'datetime'
  seconds?: boolean
  minuteStep?: 1 | 15
  required?: boolean
  disabled?: boolean
  portalTarget?: HTMLElement
  'aria-invalid'?: boolean
  'aria-describedby'?: string
}

let {
  id,
  value = $bindable(),
  type = 'datetime',
  seconds = false,
  minuteStep = 1,
  required = false,
  disabled = false,
  portalTarget,
  'aria-invalid': invalid,
  'aria-describedby': describedBy,
}: Props = $props()

const label = $derived(type === 'date' ? m.picker_date() : type === 'time' ? m.picker_time() : m.picker_datetime())
const format = $derived(
  type === 'date' ? 'YYYY-MM-DD' : type === 'time' ? 'HH:mm' : seconds ? 'YYYY-MM-DD HH:mm:ss' : 'YYYY-MM-DD HH:mm',
)
const malformed = $derived(
  value !== '' &&
    (type === 'date'
      ? !isLocalDate(value)
      : type === 'time'
        ? !isLocalTime(value)
        : !Number.isFinite(localTimestamp(value, seconds))),
)
let input = $state<HTMLInputElement | null>(null)
$effect(() => {
  input?.setCustomValidity(malformed ? m.picker_invalid({ format }) : '')
})

// 弹层内的修改在确定前不影响表单、脏状态或重置预览。
let open = $state(false)
let day = $state.raw<DateValue>()
let clock = $state<string[]>([])
const units = $derived(
  seconds ? [m.picker_hour(), m.picker_minute(), m.picker_second()] : [m.picker_hour(), m.picker_minute()],
)

function setDraft(source: string) {
  const [date, time] = source.split('T')
  day = parseDate(date)
  clock = time.split(':')
  clock[1] = String(Math.floor(Number(clock[1]) / minuteStep) * minuteStep).padStart(2, '0')
  if (seconds) clock[2] ??= '00'
}

function changeOpen(next: boolean) {
  if (next) {
    const now = localDateTime(new Date(), seconds)
    if (!value || malformed) setDraft(now)
    else if (type === 'date') setDraft(`${value}T00:00`)
    else if (type === 'time') setDraft(`${now.slice(0, 10)}T${value}`)
    else setDraft(value)
  }
  open = next
}

function commit(selection: string) {
  value = selection
  open = false
}
</script>

<Popover.Root bind:open={() => open, changeOpen}>
  <InputGroup.Root>
    <InputGroup.Input
      {id}
      {required}
      {disabled}
      bind:ref={input}
      bind:value={() => value.replace('T', ' '), (next) => (value = String(next).replace(' ', 'T'))}
      placeholder={format}
      autocomplete="off"
      class="tabular-nums"
      aria-invalid={invalid || malformed}
      aria-describedby={describedBy}
      onkeydown={(event: KeyboardEvent) => {
        if (event.altKey && event.key === 'ArrowDown') {
          event.preventDefault()
          changeOpen(true)
        }
      }} />
    <InputGroup.Addon align="inline-end">
      <Popover.Trigger {disabled}>
        {#snippet child({ props })}
          <InputGroup.Button {...props} aria-label={label} size="icon-sm">
            {#if type === 'time'}<ClockIcon />{:else}<CalendarIcon />{/if}
          </InputGroup.Button>
        {/snippet}
      </Popover.Trigger>
    </InputGroup.Addon>
  </InputGroup.Root>
  <Popover.Content
    portalProps={{ to: portalTarget }}
    aria-label={label}
    align="end"
    collisionPadding={8}
    class="w-auto max-h-(--bits-popover-content-available-height) overflow-y-auto p-3">
    {#if type !== 'time'}
      <Calendar
        type="single"
        bind:value={day}
        locale={getLocale()}
        weekStartsOn={getLocale() === 'zh-CN' ? 1 : 0}
        captionLayout="dropdown"
        calendarLabel={label}
        fixedWeeks
        initialFocus
        preventDeselect
        class="p-0 [--cell-size:min(2.25rem,12vw)]" />
    {/if}
    {#if type !== 'date'}
      <div class="flex items-center justify-center gap-1.5 tabular-nums">
        {#each units as unit, index (unit)}
          {@const step = index === 1 ? minuteStep : 1}
          {#if index > 0}<span aria-hidden="true" class="text-muted-foreground">:</span>{/if}
          <Select.Root type="single" bind:value={clock[index]}>
            <Select.Trigger aria-label={unit} class="flex-1 min-w-16">{clock[index]}</Select.Trigger>
            <Select.Content class="min-w-16 max-h-52" portalProps={{ to: portalTarget }}>
              <Select.Group>
                {#each Array(index === 0 ? 24 : 60 / step) as _, n (n)}
                  {@const part = String(n * step).padStart(2, '0')}
                  <Select.Item value={part} label={part}>{part}</Select.Item>
                {/each}
              </Select.Group>
            </Select.Content>
          </Select.Root>
        {/each}
      </div>
    {/if}
    <div class="flex items-center gap-1 border-t pt-2">
      <Button variant="ghost" size="sm" onclick={() => setDraft(localDateTime(new Date(), seconds))}>
        {type === 'date' ? m.picker_today() : m.picker_now()}
      </Button>
      {#if !required}
        <Button variant="ghost" size="sm" onclick={() => commit('')}>{m.common_clear()}</Button>
      {/if}
      <Button
        size="sm"
        class="ms-auto"
        onclick={() => {
          const time = clock.join(':')
          commit(type === 'time' ? time : type === 'date' ? String(day) : `${String(day)}T${time}`)
        }}>
        {m.common_confirm()}
      </Button>
    </div>
  </Popover.Content>
</Popover.Root>
