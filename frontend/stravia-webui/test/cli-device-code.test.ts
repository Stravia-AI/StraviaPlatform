import { describe, expect, test } from 'bun:test'
import {
  applyDeviceCodeEdit,
  buildCliLoginHref,
  classifyCliAuthorizeError,
  deviceCodeSegments,
  formatDeviceCode,
  isDeviceAuthorizeSearch,
} from '../src/lib/cli-device-code.js'

describe('cli device code formatting', () => {
  test('auto-uppercases and inserts a hyphen after five characters', () => {
    expect(formatDeviceCode('ab234cd567')).toBe('AB234-CD567')
    expect(formatDeviceCode('abcde')).toBe('ABCDE')
    expect(formatDeviceCode('abcdef')).toBe('ABCDE-F')
    expect(formatDeviceCode('wrong-00000')).toBe('WRONG-00000')
  })

  test('normalizes pasted whitespace, unicode dashes, prefixes, and extra characters', () => {
    expect(formatDeviceCode('  ab234 cd567 \n')).toBe('AB234-CD567')
    expect(formatDeviceCode('ab234–cd567')).toBe('AB234-CD567')
    expect(formatDeviceCode('ab234—cd567')).toBe('AB234-CD567')
    expect(formatDeviceCode('Code: ab234-cd567')).toBe('AB234-CD567')
    expect(formatDeviceCode('code：ab234 cd567899')).toBe('AB234-CD567')
  })

  test('handles backspacing directly over the auto-inserted hyphen', () => {
    expect(applyDeviceCodeEdit('ABCDE-FG', 'ABCDEFG')).toBe('ABCDF-G')
    expect(applyDeviceCodeEdit('ABCDE-F', 'ABCDE-')).toBe('ABCDE')
    expect(applyDeviceCodeEdit('ABCDE', 'ABCD')).toBe('ABCD')
  })

  test('splits normalized codes into two five-character segments', () => {
    expect(deviceCodeSegments('ab234cd567')).toEqual(['AB234', 'CD567'])
    expect(deviceCodeSegments('ab2')).toEqual(['AB2', ''])
  })
})

describe('cli authorize routing and error classification', () => {
  test('distinguishes device authorization queries from oauth callback queries', () => {
    expect(isDeviceAuthorizeSearch(new URLSearchParams('?device'))).toBe(true)
    expect(isDeviceAuthorizeSearch(new URLSearchParams('?device=1'))).toBe(true)
    expect(isDeviceAuthorizeSearch(new URLSearchParams('?client_id=stravia-cli&response_type=code'))).toBe(false)
    expect(isDeviceAuthorizeSearch(new URLSearchParams(''))).toBe(false)
  })

  test('preserves cli query string in login return link', () => {
    expect(buildCliLoginHref('?device')).toBe('/login?cli=%3Fdevice')
    expect(buildCliLoginHref('?client_id=stravia-cli&state=abc')).toBe(
      '/login?cli=%3Fclient_id%3Dstravia-cli%26state%3Dabc',
    )
    expect(buildCliLoginHref('')).toBe('/login')
  })

  test('classifies unauthorized, invalid-code, expired, and generic failures by phase', () => {
    const err = (status: number, message: string, code?: string) => Object.assign(new Error(message), { status, code })

    expect(classifyCliAuthorizeError(err(401, 'unauthorized'), 'consent')).toBe('unauthenticated')
    expect(classifyCliAuthorizeError(err(401, 'unauthorized'), 'verify')).toBe('unauthenticated')
    expect(classifyCliAuthorizeError(err(401, 'unauthorized'), 'device-authorize')).toBe('unauthenticated')
    expect(classifyCliAuthorizeError(err(400, 'invalid_grant'), 'verify')).toBe('invalid-code')
    expect(classifyCliAuthorizeError(err(400, 'invalid_grant'), 'device-authorize')).toBe('expired')
    expect(classifyCliAuthorizeError(err(400, 'invalid_grant'), 'consent')).toBe('expired')
    expect(classifyCliAuthorizeError(err(400, 'invalid_grant'), 'authorize')).toBe('expired')
    expect(classifyCliAuthorizeError(err(400, 'invalid_request'), 'consent')).toBe('failed')
    expect(classifyCliAuthorizeError(err(503, 'service_unavailable'), 'verify')).toBe('failed')
  })
})
