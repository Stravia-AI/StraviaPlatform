import { describe, expect, it } from 'bun:test'

import { localizeBackendErrorMessage } from '#lib/backend-error.js'

describe('localizeBackendErrorMessage invalid_input handling', () => {
  it('surfaces real backend detail for non-auth invalid_input errors instead of auth username/password text', () => {
    const err = Object.assign(
      new Error(
        'no upstream release asset found for variant `cuda` (os=Some("linux"), arch=Some("x86_64")) in release `v0.9.7`',
      ),
      { code: 'invalid_input', status: 400 },
    )

    const zh = localizeBackendErrorMessage(err, 'zh-CN')
    expect(zh).toContain('no upstream release asset found for variant `cuda`')
    expect(zh).not.toContain('用户名和密码')

    const en = localizeBackendErrorMessage(err, 'en-US')
    expect(en).toContain('no upstream release asset found for variant `cuda`')
    expect(en).not.toContain('username and password')
  })

  it('preserves admin auth message for bare invalid_input auth responses', () => {
    const authErr = Object.assign(new Error('invalid_input'), { code: 'invalid_input', status: 400 })
    expect(localizeBackendErrorMessage(authErr, 'zh-CN')).toContain('用户名和密码')
    expect(localizeBackendErrorMessage(authErr, 'en-US')).toContain('username and password')

    const codeOnly = { code: 'invalid_input' }
    expect(localizeBackendErrorMessage(codeOnly, 'zh-CN')).toContain('用户名和密码')
  })
})
