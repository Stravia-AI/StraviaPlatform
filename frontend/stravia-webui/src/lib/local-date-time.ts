function pad(value: number): string {
  return String(value).padStart(2, '0')
}

/** 将绝对时刻转为本地表单值；未设置或无效时返回空串。 */
export function localDateTime(value: Date | string | number | null | undefined, seconds = false): string {
  if (value == null) return ''
  const date = value instanceof Date ? value : new Date(value)
  if (!Number.isFinite(date.getTime())) return ''
  const day = `${String(date.getFullYear()).padStart(4, '0')}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}`
  const time = `${pad(date.getHours())}:${pad(date.getMinutes())}`
  return `${day}T${time}${seconds ? `:${pad(date.getSeconds())}` : ''}`
}

/** 校验公历日期，不受本地夏令时影响，不允许日期溢出到下个月。 */
export function isLocalDate(value: string): boolean {
  if (!/^\d{4}-\d{2}-\d{2}$/.test(value) || value.startsWith('0000')) return false
  const date = new Date(value)
  return Number.isFinite(date.getTime()) && date.getUTCDate() === Number(value.slice(8))
}

/** 校验 24 小时制 HH:mm；秒级字段也接受省略秒的输入。 */
export function isLocalTime(value: string, seconds = false): boolean {
  return /^(?:[01]\d|2[0-3]):[0-5]\d$/.test(value) || (seconds && /^(?:[01]\d|2[0-3]):[0-5]\d:[0-5]\d$/.test(value))
}

/** 拒绝部分输入、溢出日期以及夏令时跳过的本地时刻。 */
export function localTimestamp(value: string, seconds = false): number {
  if (value[10] !== 'T' || !isLocalTime(value.slice(11), seconds) || !isLocalDate(value.slice(0, 10))) return NaN
  const timestamp = new Date(value).getTime()
  return localDateTime(timestamp, value.length === 19) === value ? timestamp : NaN
}
