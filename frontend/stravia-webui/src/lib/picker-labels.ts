import * as m from '#lib/paraglide/messages.js'
export function pickerLabels() {
  return {
    date: m.picker_date(),
    time: m.picker_time(),
    datetime: m.picker_datetime(),
    hour: m.picker_hour(),
    minute: m.picker_minute(),
    second: m.picker_second(),
    today: m.picker_today(),
    now: m.picker_now(),
    clear: m.common_clear(),
    confirm: m.common_confirm(),
    invalid: (format: string) => m.picker_invalid({ format }),
  }
}
