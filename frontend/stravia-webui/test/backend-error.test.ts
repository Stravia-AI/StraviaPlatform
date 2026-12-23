import { describe, expect, it } from 'bun:test'

import { batchBindErrorIndex, localizeBackendErrorMessage } from '#lib/backend-error.js'
import { decodeAdmin } from '#lib/auth.js'

it('does not expose unrecognized error details', () => {
  for (const code of [undefined, 'HTTP_503', 'unknown_code'])
    for (const locale of ['en-US', 'zh-CN'] as const) {
      expect(localizeBackendErrorMessage(Object.assign(new Error('private'), { code }), locale)).not.toContain(
        'private',
      )
    }
})
describe('batch binding errors', () => {
  it('explains missing upstream models and the allowed batch size in both locales', () => {
    const missing = { code: 'PROVIDER_MODEL_NOT_FOUND', params: { item_index: 1 } }
    expect(localizeBackendErrorMessage(missing, 'en-US')).toContain('upstream model was not found')
    expect(localizeBackendErrorMessage(missing, 'zh-CN')).toContain('找不到此上游模型')
    const size = { code: 'BATCH_BIND_INVALID_SIZE', params: { min: 1, max: 1024 } }
    expect(localizeBackendErrorMessage(size, 'en-US')).toContain('1 and 1,024')
    expect(localizeBackendErrorMessage(size, 'zh-CN')).toContain('1 至 1024')
    expect(batchBindErrorIndex(size)).toBeNull()
  })
  it('keeps the first submitted row and localizes the reason after HTTP decoding', async () => {
    const response = Response.json(
      { code: 'PROVIDER_MODEL_UNAVAILABLE', params: { item_index: 0 }, error: 'Provider Model unavailable' },
      { status: 409 },
    )
    const error = await decodeAdmin(response).catch((reason: unknown) => reason)
    expect(batchBindErrorIndex(error)).toBe(0)
    expect(localizeBackendErrorMessage(error, 'zh-CN')).toContain('不可用于新绑定')
    expect(localizeBackendErrorMessage(error, 'en-US')).toContain('unavailable for new bindings')
  })

  it('does not point at a row on refresh failure or malformed indexes', () => {
    const error = { code: 'BATCH_BIND_REFRESH_FAILED' }
    expect(batchBindErrorIndex(error)).toBeNull()
    expect(localizeBackendErrorMessage(error, 'zh-CN')).toContain('绑定已保存')
    expect(localizeBackendErrorMessage(error, 'en-US')).toContain('Bindings saved')
    for (const item_index of [null, '1', -1, 1.2]) {
      expect(batchBindErrorIndex({ code: 'ROUTE_BIND_FAILED', params: { item_index } })).toBeNull()
    }
  })
})

describe('localizeBackendErrorMessage invalid_input handling', () => {
  it('does not echo unclassified or HTTP transport messages', () => {
    for (const code of [undefined, 'UNKNOWN', 'HTTP_4', 'HTTP_400', 'HTTP_500', 'HTTP_999']) {
      const error = Object.assign(new Error('private'), { status: 400, code })
      for (const locale of ['en-US', 'zh-CN'] as const)
        expect(localizeBackendErrorMessage(error, locale)).not.toContain('private')
    }
    expect(
      localizeBackendErrorMessage(
        Object.assign(new Error('{"code":"invalid_input","message":"private"}'), { status: 400 }),
        'en-US',
      ),
    ).not.toContain('private')
  })

  it('preserves details for recognized business errors', () => {
    for (const code of ['invalid_input', 'WEB_PROVIDER_UNAVAILABLE', 'PROVIDER_MODEL_INVALID_CHANGES']) {
      const error = Object.assign(new Error('invalid model variant'), { status: 400, code })
      for (const locale of ['en-US', 'zh-CN'] as const)
        expect(localizeBackendErrorMessage(error, locale)).toContain('invalid model variant')
    }
  })

  it('preserves admin auth message for bare invalid_input auth responses', () => {
    const authErr = Object.assign(new Error('invalid_input'), { code: 'invalid_input', status: 400 })
    expect(localizeBackendErrorMessage(authErr, 'zh-CN')).toContain('用户名和密码')
    expect(localizeBackendErrorMessage(authErr, 'en-US')).toContain('username and password')

    const codeOnly = { code: 'invalid_input' }
    expect(localizeBackendErrorMessage(codeOnly, 'zh-CN')).toContain('用户名和密码')
  })
})

it('unknown upstream failures and JSON parse fragments are not displayed', () => {
  for (const error of [new SyntaxError('Unexpected private fragment'), { code: 'UNKNOWN', message: 'private' }]) {
    expect(localizeBackendErrorMessage(error, 'en-US')).toBe('Request failed')
    expect(localizeBackendErrorMessage(error, 'zh-CN')).not.toContain('private')
  }
})
