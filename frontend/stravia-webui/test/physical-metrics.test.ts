import { describe, expect, test } from 'bun:test'
import {
  detectPhysicalMetricsVisibility,
  formatAudioDuration,
  formatCharCount,
  formatImageCount,
  formatPhysicalMetricsParts,
  formatPhysicalMetricsSummary,
} from '../src/lib/physical-metrics'

describe('physical metric visibility detection', () => {
  test('returns all false for pure cloud LLM traffic with zero or missing physical counters', () => {
    expect(
      detectPhysicalMetricsVisibility([
        null,
        undefined,
        { image_count: 0, input_characters: 0, audio_duration_ms: 0 },
        { image_count: null, input_characters: undefined, audio_duration_ms: 0 },
      ]),
    ).toEqual({
      images: false,
      inputCharacters: false,
      audioDuration: false,
      any: false,
    })
  })

  test('enables only the individual physical dimensions that have positive values', () => {
    expect(
      detectPhysicalMetricsVisibility([
        { image_count: 0, input_characters: 48_200, audio_duration_ms: 0 },
        { image_count: 0, input_characters: 0, audio_duration_ms: 204_000 },
      ]),
    ).toEqual({
      images: false,
      inputCharacters: true,
      audioDuration: true,
      any: true,
    })

    expect(detectPhysicalMetricsVisibility([{ image_count: 1 }])).toEqual({
      images: true,
      inputCharacters: false,
      audioDuration: false,
      any: true,
    })
  })
})

describe('physical metric formatters', () => {
  test('formats image counts cleanly in en-US and zh-CN and uses em-dash for non-positive values', () => {
    expect(formatImageCount(0, 'en-US')).toBe('—')
    expect(formatImageCount(null, 'en-US')).toBe('—')
    expect(formatImageCount(Number.NaN, 'en-US')).toBe('—')
    expect(formatImageCount(1, 'en-US')).toBe('1 image')
    expect(formatImageCount(14, 'en-US')).toBe('14 images')
    expect(formatImageCount(1, 'zh-CN')).toBe('1 张')
    expect(formatImageCount(14, 'zh-CN')).toBe('14 张')
  })

  test('formats compact input character counts in en-US and zh-CN', () => {
    expect(formatCharCount(0, 'en-US')).toBe('—')
    expect(formatCharCount(undefined, 'zh-CN')).toBe('—')
    expect(formatCharCount(48_200, 'en-US')).toBe('48.2K chars')
    expect(formatCharCount(850, 'zh-CN')).toBe('850 字符')
  })

  test('formats audio durations with millisecond, second, minute, and hour precision', () => {
    expect(formatAudioDuration(0, 'en-US')).toBe('—')
    expect(formatAudioDuration(-50, 'en-US')).toBe('—')
    expect(formatAudioDuration(null, 'en-US')).toBe('—')
    expect(formatAudioDuration(420, 'en-US')).toBe('420 ms')
    expect(formatAudioDuration(2_500, 'en-US')).toBe('2.5s')
    expect(formatAudioDuration(45_000, 'en-US')).toBe('45s')
    expect(formatAudioDuration(120_000, 'en-US')).toBe('2m')
    expect(formatAudioDuration(204_000, 'en-US')).toBe('3m 24s')
    expect(formatAudioDuration(3_600_000, 'en-US')).toBe('1h')
    expect(formatAudioDuration(4_320_000, 'en-US')).toBe('1h 12m')
    expect(formatAudioDuration(4_325_000, 'en-US')).toBe('1h 12m 5s')
  })

  test('composes combined physical summaries only for positive metrics', () => {
    expect(formatPhysicalMetricsSummary({ image_count: 0, input_characters: 0, audio_duration_ms: 0 }, 'en-US')).toBeNull()
    expect(
      formatPhysicalMetricsParts(
        { image_count: 3, input_characters: 48_200, audio_duration_ms: 204_000 },
        'en-US',
      ),
    ).toEqual(['3 images', '48.2K chars', '3m 24s'])
    expect(
      formatPhysicalMetricsSummary({ image_count: 0, input_characters: 48_200, audio_duration_ms: 204_000 }, 'en-US'),
    ).toBe('48.2K chars · 3m 24s')
  })
})
