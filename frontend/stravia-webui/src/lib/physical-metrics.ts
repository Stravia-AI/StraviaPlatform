import { formatCompactCount } from '#lib/format.js'
import * as m from '#lib/paraglide/messages.js'
import { getLocale, type Locale } from '#lib/paraglide/runtime.js'

export interface PhysicalMetricsSample {
  image_count?: number | null
  input_characters?: number | null
  audio_duration_ms?: number | null
}

export interface PhysicalMetricsVisibility {
  images: boolean
  inputCharacters: boolean
  audioDuration: boolean
  any: boolean
}

const oneDecimalFormatters: Record<Locale, Intl.NumberFormat> = {
  'en-US': new Intl.NumberFormat('en-US', { maximumFractionDigits: 1 }),
  'zh-CN': new Intl.NumberFormat('zh-CN', { maximumFractionDigits: 1 }),
}

function isPositiveFinite(value: number | null | undefined): value is number {
  return typeof value === 'number' && Number.isFinite(value) && value > 0
}

export function detectPhysicalMetricsVisibility(
  samples: readonly (PhysicalMetricsSample | null | undefined)[],
): PhysicalMetricsVisibility {
  let images = false
  let inputCharacters = false
  let audioDuration = false
  for (const sample of samples) {
    if (!sample) continue
    if (isPositiveFinite(sample.image_count)) images = true
    if (isPositiveFinite(sample.input_characters)) inputCharacters = true
    if (isPositiveFinite(sample.audio_duration_ms)) audioDuration = true
    if (images && inputCharacters && audioDuration) break
  }
  return { images, inputCharacters, audioDuration, any: images || inputCharacters || audioDuration }
}

export function formatImageCount(count: number | null | undefined, locale: Locale = getLocale()): string {
  if (!isPositiveFinite(count)) return '—'
  const whole = Math.floor(count)
  if (whole <= 0) return '—'
  const formatted = formatCompactCount(whole, locale)
  return whole === 1
    ? m.stats_physical_images_one({ count: formatted }, { locale })
    : m.stats_physical_images({ count: formatted }, { locale })
}

export function formatCharCount(count: number | null | undefined, locale: Locale = getLocale()): string {
  if (!isPositiveFinite(count)) return '—'
  const whole = Math.floor(count)
  if (whole <= 0) return '—'
  return m.stats_physical_chars({ count: formatCompactCount(whole, locale) }, { locale })
}

/** 格式化音频时长为紧凑等宽读数（如 `420 ms`、`2.5s`、`45s`、`3m 24s`、`1h 12m`）。 */
export function formatAudioDuration(ms: number | null | undefined, locale: Locale = getLocale()): string {
  if (!isPositiveFinite(ms)) return '—'
  const roundedMs = Math.round(ms)
  if (roundedMs < 1_000) return `${roundedMs} ms`
  if (roundedMs < 10_000 && roundedMs % 1_000 !== 0) {
    return `${oneDecimalFormatters[locale].format(roundedMs / 1_000)}s`
  }
  const totalSeconds = Math.round(roundedMs / 1_000)
  if (totalSeconds < 60) return `${totalSeconds}s`
  if (totalSeconds < 3_600) {
    const minutes = Math.floor(totalSeconds / 60)
    const seconds = totalSeconds % 60
    return seconds > 0 ? `${minutes}m ${seconds}s` : `${minutes}m`
  }
  const hours = Math.floor(totalSeconds / 3_600)
  const minutes = Math.floor((totalSeconds % 3_600) / 60)
  const seconds = totalSeconds % 60
  if (minutes === 0 && seconds === 0) return `${hours}h`
  if (seconds === 0) return `${hours}h ${minutes}m`
  return `${hours}h ${minutes}m ${seconds}s`
}

export function formatPhysicalMetricsParts(
  sample: PhysicalMetricsSample | null | undefined,
  locale: Locale = getLocale(),
): string[] {
  if (!sample) return []
  const parts: string[] = []
  if (isPositiveFinite(sample.image_count)) parts.push(formatImageCount(sample.image_count, locale))
  if (isPositiveFinite(sample.input_characters)) parts.push(formatCharCount(sample.input_characters, locale))
  if (isPositiveFinite(sample.audio_duration_ms)) parts.push(formatAudioDuration(sample.audio_duration_ms, locale))
  return parts
}

export function formatPhysicalMetricsSummary(
  sample: PhysicalMetricsSample | null | undefined,
  locale: Locale = getLocale(),
): string | null {
  const parts = formatPhysicalMetricsParts(sample, locale)
  return parts.length > 0 ? parts.join(' · ') : null
}
