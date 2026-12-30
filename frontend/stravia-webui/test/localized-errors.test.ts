import { expect, test } from 'bun:test'
import { backendErrorDetail, localizePlatformActivityError } from '../src/lib/backend-error'
import { LocalizedTargetError, localizeTargetError } from '../src/lib/components/model-editor/target-loader'
import * as m from '../src/lib/paraglide/messages.js'
import { localizeDesktopSettingsError } from '../src/lib/desktop-client'
import { localizeWorkerTaskErrorCode } from '../src/lib/worker-text'

test('committed thinking changes require a reload instead of a retry even while writes are locked', () => {
  const fallback = m.model_editor_group_action_failed()
  const failure = LocalizedTargetError.refreshFailed(new TypeError('Failed to fetch'))
  expect(localizeTargetError(failure, fallback)).toEqual({
    summary: m.operation_refresh_failed(),
    rawDetail: 'Failed to fetch',
  })
  expect(localizeTargetError(LocalizedTargetError.refreshFailed(), fallback).summary).toBe(m.operation_refresh_failed())
  expect(localizeTargetError(new TypeError('Failed to fetch'), fallback).summary).toBe(fallback)
})

test('worker tasks distinguish recovery actions, backend errors and stage-specific fallbacks', () => {
  const message = (code: string) => localizeWorkerTaskErrorCode(code, 'en-US')
  expect(message('queue_timeout')).toBe(message('slot_busy'))
  expect(message('oom')).toContain('Free up resources')
  expect(message('unsupported_parameter')).toBe('The task input is invalid or unsupported.')
  expect(message('entitlement_denied')).toBe(message('capability_disabled'))
  expect(message('MEDIA_UNDERSTANDING_STT_ROUTE_UNAVAILABLE')).toContain('Audio Transcription')
  expect(message('internal_error')).toContain('Review technical details')
  expect(localizeWorkerTaskErrorCode('cancelled', 'zh-CN')).toBe('任务已取消。')
  for (const code of [undefined, 'unknown', 'future_code']) {
    expect(localizeWorkerTaskErrorCode(code, 'en-US', 'Scan failed')).toBe('Scan failed')
  }
})

test('desktop settings separate localized actions from system diagnostics', () => {
  const port = (code: string) => localizeDesktopSettingsError({ code, message: 'OS error' }, 'port', 'zh-CN')
  expect(port('bindFailed').summary).toBe('无法绑定此端口。')
  expect(port('storeWriteFailed').summary).toBe('无法保存端口。')
  expect(port('invalidPort').summary).toContain('65535')
  expect(port('noFixedPort').summary).toContain('检查端口占用')
  expect(port('bindFailed').rawDetail).toBe('OS error')
  expect(localizeDesktopSettingsError('autostart is unavailable', 'startup', 'zh-CN').summary).toContain(
    '不支持配置开机自动启动',
  )
  const denied = localizeDesktopSettingsError(new Error('access denied'), 'startup', 'en-US')
  expect(denied.summary).toContain('Check system permissions')
  expect(denied.rawDetail).toBe('access denied')
  expect(
    localizeDesktopSettingsError('Client settings are only available in Stravia Desktop.', 'clientQuery', 'en-US')
      .rawDetail,
  ).toBeUndefined()
})

test('web tools share error aliases but distinguish unknown search and fetch failures', () => {
  const search = (code: string) => localizePlatformActivityError('web_search', code, 'en-US')
  expect(search('too_many_requests')).toBe(search('rate_limited'))
  expect(search('invalid_tool_input')).toBe('Invalid request parameters.')
  expect(search('timeout')).toContain('timed out')
  expect(search('disabled')).toContain('disabled')
  expect(search('upstream_error')).toContain('unavailable')
  expect(search('future_code')).toContain('Web search failed')
  expect(localizePlatformActivityError('web_fetch', 'unsupported', 'zh-CN')).toBe('暂不支持读取此目标内容。')
  expect(localizePlatformActivityError('web_fetch', 'future_code', 'zh-CN')).toContain('读取网页失败')
})

test('technical details preserve task diagnostics without exposing HTTP response bodies', () => {
  expect(backendErrorDetail({ code: 'oom', message: 'out of memory' })).toBe('oom: out of memory')
  expect(backendErrorDetail(new TypeError('Failed to fetch'))).toBe('Failed to fetch')
  expect(backendErrorDetail(Object.assign(new Error('private response'), { status: 500 }))).toBe('HTTP 500')
})
