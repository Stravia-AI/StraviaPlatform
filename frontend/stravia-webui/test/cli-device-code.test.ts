import { describe, expect, test } from 'bun:test'
import {
  applyDeviceCodeEdit,
  buildCliLoginHref,
  classifyCliAuthorizeError,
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

  test('counts only ASCII letters and digits before casing and positioning the caret', () => {
    expect(formatDeviceCode('ßﬃıſＡ１')).toBe('')
    expect(applyDeviceCodeEdit('AB234-CD', 'ABß234-CD', { selectionStart: 3 })).toEqual({ value: 'AB234-CD', caret: 2 })
    const prefix = 'Code：a中b🙂234-'
    const pasted = `${prefix}ßcd56７789`
    for (const [selectionStart, caret] of [
      [prefix.length, 6],
      [prefix.length + 2, 7],
      [pasted.length, 11],
    ]) {
      expect(applyDeviceCodeEdit('', pasted, { selectionStart, inputType: 'insertFromPaste' })).toEqual({
        value: 'AB234-CD567',
        caret,
      })
    }
  })

  test('distinguishes backward backspace vs forward delete over the auto-inserted hyphen', () => {
    // ABCDE-|FG + Backspace -> removes E, keeps caret before shifted F
    expect(
      applyDeviceCodeEdit('ABCDE-FG', 'ABCDEFG', { selectionStart: 5, inputType: 'deleteContentBackward' }),
    ).toEqual({ value: 'ABCDF-G', caret: 4 })

    // ABCDE-|F + Backspace -> removes E, collapses to 5 chars with caret before F
    expect(applyDeviceCodeEdit('ABCDE-F', 'ABCDEF', { selectionStart: 5, inputType: 'deleteContentBackward' })).toEqual(
      { value: 'ABCDF', caret: 4 },
    )

    // ABCDE|-FG + Delete -> removes F (never E), keeps caret before hyphen for repeated Delete
    expect(
      applyDeviceCodeEdit('ABCDE-FG', 'ABCDEFG', { selectionStart: 5, inputType: 'deleteContentForward' }),
    ).toEqual({ value: 'ABCDE-G', caret: 5 })

    // ABCDE|-F + Delete -> removes F, leaves ABCDE intact with caret at end
    expect(applyDeviceCodeEdit('ABCDE-F', 'ABCDEF', { selectionStart: 5, inputType: 'deleteContentForward' })).toEqual({
      value: 'ABCDE',
      caret: 5,
    })

    // Unknown inputType removing only hyphen does not destructively drop characters
    expect(applyDeviceCodeEdit('ABCDE-FG', 'ABCDEFG', { selectionStart: 5 })).toEqual({ value: 'ABCDE-FG', caret: 5 })
  })

  test('preserves caret position during mid-string edits, deletions, and paste', () => {
    // Typing lowercase in the middle of segment 1 keeps caret right after inserted char
    expect(applyDeviceCodeEdit('ABCDE-FG', 'ABxCDE-FG', { selectionStart: 3, inputType: 'insertText' })).toEqual({
      value: 'ABXCD-EFG',
      caret: 3,
    })

    // Typing the 6th character crosses the hyphen and advances caret past the new char
    expect(applyDeviceCodeEdit('ABCDE', 'ABCDEf', { selectionStart: 6, inputType: 'insertText' })).toEqual({
      value: 'ABCDE-F',
      caret: 7,
    })

    // Backspacing F in ABCDE-F|G keeps caret after the hyphen (ABCDE-|G)
    expect(
      applyDeviceCodeEdit('ABCDE-FG', 'ABCDE-G', { selectionStart: 6, inputType: 'deleteContentBackward' }),
    ).toEqual({ value: 'ABCDE-G', caret: 6 })

    // Backspacing the only char in segment 2 drops the trailing hyphen cleanly
    expect(applyDeviceCodeEdit('ABCDE-F', 'ABCDE-', { selectionStart: 6, inputType: 'deleteContentBackward' })).toEqual(
      { value: 'ABCDE', caret: 5 },
    )

    // Pasting a prefixed code places caret at the end of the normalized code
    expect(applyDeviceCodeEdit('', 'Code: ab234 cd567', { selectionStart: 17, inputType: 'insertFromPaste' })).toEqual({
      value: 'AB234-CD567',
      caret: 11,
    })

    // Mid-segment 2 edit keeps caret in segment 2
    expect(applyDeviceCodeEdit('AB234-CD56', 'AB234-CxD56', { selectionStart: 8, inputType: 'insertText' })).toEqual({
      value: 'AB234-CXD56',
      caret: 8,
    })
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
