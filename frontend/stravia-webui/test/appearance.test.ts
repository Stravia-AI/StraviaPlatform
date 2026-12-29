import { describe, expect, test } from 'bun:test'

import {
  CUSTOM_BACKGROUND_MAX_BYTES,
  computeScaledDimensions,
  isWithinSourceDimensionBudget,
  parseBackground,
  resolvePalette,
  parsePalette,
  readImageDimensions,
  validateCustomBackgroundFile,
} from '../src/lib/appearance'

describe('local appearance preferences', () => {
  test('canonical accents round-trip through the existing account vocabulary', () => {
    for (const [legacy, accent] of Object.entries({
      steel: 'dawn',
      sky: 'glaze',
      teal: 'celadon',
      emerald: 'moss',
      amber: 'daybreak',
      coral: 'terracotta',
      rose: 'camellia',
      iris: 'indigo',
    })) {
      expect(accent).toBe(resolvePalette(legacy))
      expect(legacy).toBe(parsePalette(accent))
    }
    expect(resolvePalette('ink')).toBe('ink')
  })
  test('restores palette and background independently when one preference is stale', () => {
    expect(parsePalette('teal')).toBe('teal')
    expect(parseBackground('teal')).toBe('none')
    expect(parsePalette('winter')).toBe('steel')
    expect(parseBackground('winter')).toBe('winter')
    expect(parseBackground('custom')).toBe('custom')
  })

  test('rejects missing, inherited, removed, malformed and non-bundled values', () => {
    for (const value of [
      null,
      undefined,
      '',
      'solid',
      'dots',
      'cadence',
      'constructor',
      '__proto__',
      'iris ',
      'DOTS',
      'custom ',
      'url(https://example.org)',
    ]) {
      expect(parsePalette(value)).toBe('steel')
      expect(parseBackground(value)).toBe('none')
    }
  })

  test('validates custom background file format and size bounds', () => {
    expect(validateCustomBackgroundFile({ type: 'image/png', size: 1024 })).toBeNull()
    expect(validateCustomBackgroundFile({ type: 'image/jpeg', size: CUSTOM_BACKGROUND_MAX_BYTES })).toBeNull()
    expect(validateCustomBackgroundFile({ type: 'image/webp', size: 1 })).toBeNull()
    expect(validateCustomBackgroundFile({ type: 'image/png', size: 0 })).toBe('empty')
    expect(validateCustomBackgroundFile({ type: 'image/png', size: Number.NaN })).toBe('empty')
    expect(validateCustomBackgroundFile({ type: 'image/svg+xml', size: 512 })).toBe('unsupported_format')
    expect(validateCustomBackgroundFile({ type: 'text/plain', size: 512 })).toBe('unsupported_format')
    expect(validateCustomBackgroundFile({ type: 'image/png', size: CUSTOM_BACKGROUND_MAX_BYTES + 1 })).toBe('too_large')
  })

  test('scales oversized custom background dimensions proportionally without upscaling', () => {
    expect(computeScaledDimensions(1920, 1080, 2560)).toEqual({ width: 1920, height: 1080 })
    expect(computeScaledDimensions(5120, 2880, 2560)).toEqual({ width: 2560, height: 1440 })
    expect(computeScaledDimensions(2000, 4000, 2560)).toEqual({ width: 1280, height: 2560 })
    expect(computeScaledDimensions(0, 100, 2560)).toEqual({ width: 0, height: 0 })
    expect(computeScaledDimensions(Number.NaN, 100, 2560)).toEqual({ width: 0, height: 0 })
  })

  test('reads PNG, JPEG, and WebP header dimensions and enforces source pixel budget', () => {
    // Minimal 12001x12001 PNG IHDR header (would exceed decompression safety budget).
    const hugePng = new Uint8Array(24)
    hugePng.set([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a], 0)
    hugePng.set([0x49, 0x48, 0x44, 0x52], 12)
    new DataView(hugePng.buffer).setUint32(16, 12001, false)
    new DataView(hugePng.buffer).setUint32(20, 12001, false)
    expect(readImageDimensions(hugePng, 'image/png')).toEqual({ width: 12001, height: 12001 })
    expect(isWithinSourceDimensionBudget(12001, 12001)).toBe(false)
    expect(isWithinSourceDimensionBudget(7000, 7000)).toBe(false)
    expect(isWithinSourceDimensionBudget(3840, 2160)).toBe(true)

    // Minimal JPEG with SOF0 marker declaring 1920x1080.
    const jpeg = new Uint8Array([
      0xff, 0xd8, 0xff, 0xc0, 0x00, 0x0b, 0x08, 0x04, 0x38, 0x07, 0x80, 0x03, 0x01, 0x11, 0x00,
    ])
    expect(readImageDimensions(jpeg, 'image/jpeg')).toEqual({ width: 1920, height: 1080 })

    // Minimal WebP VP8X header declaring 2560x1440.
    const webp = new Uint8Array(30)
    webp.set([0x52, 0x49, 0x46, 0x46], 0)
    webp.set([0x57, 0x45, 0x42, 0x50], 8)
    webp.set([0x56, 0x50, 0x38, 0x58], 12)
    const wMinus1 = 2559
    const hMinus1 = 1439
    webp.set([wMinus1 & 0xff, (wMinus1 >> 8) & 0xff, (wMinus1 >> 16) & 0xff], 24)
    webp.set([hMinus1 & 0xff, (hMinus1 >> 8) & 0xff, (hMinus1 >> 16) & 0xff], 27)
    expect(readImageDimensions(webp, 'image/webp')).toEqual({ width: 2560, height: 1440 })
  })
})
