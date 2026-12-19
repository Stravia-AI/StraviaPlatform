import { describe, expect, test } from 'bun:test'

import { localizeBackendErrorMessage } from '#lib/backend-error.js'

describe('route purpose recovery errors', () => {
  test('preserves Core error destination and route identities through encoded error messages', () => {
    const params = {
      provider_id: 'provider-unique-937',
      model_id: 'model-unique-482',
      route_id: 'route-unique-651',
      purpose: 'image_generation',
    }
    for (const locale of ['en-US', 'zh-CN'] as const) {
      for (const code of ['ROUTE_PURPOSE_MISMATCH', 'ROUTE_PURPOSE_UNREGISTERED']) {
        const error = new Error(JSON.stringify({ code, params, message: 'RAW_TARGET_SENTINEL' }))
        const message = localizeBackendErrorMessage(error, locale)
        expect(message).toContain(params.provider_id)
        expect(message).toContain(params.model_id)
        expect(message).not.toContain('RAW_TARGET_SENTINEL')
        if (code === 'ROUTE_PURPOSE_MISMATCH') {
          const searchError = new Error(JSON.stringify({ code, params: { ...params, purpose: 'web_search' } }))
          expect(localizeBackendErrorMessage(searchError, locale)).toContain(
            locale === 'en-US' ? 'Web Search' : '联网搜索',
          )
        }
      }
      for (const code of ['ROUTE_PURPOSE_UNCONFIGURED', 'ROUTE_NOT_FOUND']) {
        const error = new Error(JSON.stringify({ code, params, message: 'RAW_ROUTE_SENTINEL' }))
        const message = localizeBackendErrorMessage(error, locale)
        expect(message).toContain(params.route_id)
        expect(message).not.toContain('RAW_ROUTE_SENTINEL')
      }
      const workerParams = {
        worker_id: 'worker-gpu-1',
        engine_id: 'kokoro-tts',
        model_id: 'kokoro-82m',
        purpose: 'audio_speech',
      }
      for (const code of ['ROUTE_PURPOSE_MISMATCH', 'ROUTE_PURPOSE_UNREGISTERED']) {
        const error = new Error(JSON.stringify({ code, params: workerParams, message: 'RAW_WORKER_SENTINEL' }))
        const message = localizeBackendErrorMessage(error, locale)
        expect(message).toContain(workerParams.worker_id)
        expect(message).toContain(workerParams.engine_id)
        expect(message).toContain(workerParams.model_id)
        expect(message).not.toContain('RAW_WORKER_SENTINEL')
      }
    }
  })

  test('localizes historical, worker, and conflict error codes without leaking backend fallback messages', () => {
    const codes = [
      'resource_in_use',
      'WORKER_NOT_FOUND',
      'WORKER_MODEL_NOT_FOUND',
      'WORKER_MODEL_UNAVAILABLE',
      'THINKING_MAP_NOT_SUPPORTED',
      'ROUTE_PURPOSE_UNCONFIGURED',
      'ROUTE_PURPOSE_UNREGISTERED',
      'ROUTE_PURPOSE_MISMATCH',
      'route_purpose_unconfigured',
      'route_purpose_unavailable',
      'route_purpose_mismatch',
      'WEB_SEARCH_ROUTE_UNAVAILABLE',
      'target_purpose_mismatch',
      'media_generation_route_purpose_mismatch',
      'media_generation_targets_purpose_mismatch',
    ]
    for (const locale of ['en-US', 'zh-CN'] as const) {
      for (const code of codes) {
        const error = { code, message: `UNLOCALIZED_BACKEND_FALLBACK_${code}` }
        expect(localizeBackendErrorMessage(error, locale)).not.toContain(error.message)
      }
      const drift = localizeBackendErrorMessage({ code: 'media_generation_targets_purpose_mismatch' }, locale)
      const missing = localizeBackendErrorMessage({ code: 'media_generation_targets_missing' }, locale)
      expect(drift).not.toBe(missing)
      const workerMissing = localizeBackendErrorMessage(
        { code: 'WORKER_NOT_FOUND', params: { worker_id: 'w-42' } },
        locale,
      )
      expect(workerMissing).toContain('w-42')
      const workerModelMissing = localizeBackendErrorMessage(
        { code: 'WORKER_MODEL_NOT_FOUND', params: { worker_id: 'w-42', engine_id: 'whisper', model_id: 'large-v3' } },
        locale,
      )
      expect(workerModelMissing).toContain('w-42')
      expect(workerModelMissing).toContain('whisper')
      expect(workerModelMissing).toContain('large-v3')
    }
  })

  test('localizes refresh-token and exchange auth error codes in English and Chinese', () => {
    const authCodes = [
      'AUTH_EXCHANGE_REJECTED',
      'AUTH_EXCHANGE_RETRYABLE',
      'AUTH_CODE_EXCHANGE_FAILED',
      'AUTH_PROFILE_FAILED',
      'AUTH_PERMISSIONS_FAILED',
      'AUTH_IDENTITY_MISMATCH',
      'AUTH_LICENSES_FAILED',
      'AUTH_LICENSE_DENIED',
      'AUTH_LICENSE_SELECTION_REQUIRED',
      'AUTH_LICENSE_SERVICE_DISABLED',
      'AUTH_NO_LICENSE',
      'AUTH_REFRESH_TOKEN_REQUIRED',
      'AUTH_REFRESH_TOKEN_INVALID',
      'AUTH_REFRESH_TOKEN_NOT_SUPPORTED',
    ]
    for (const locale of ['en-US', 'zh-CN'] as const) {
      const rendered = new Set<string>()
      for (const code of authCodes) {
        const error = new Error(JSON.stringify({ code, message: `RAW_AUTH_INTERNAL_${code}` }))
        const message = localizeBackendErrorMessage(error, locale)
        expect(message).not.toContain(`RAW_AUTH_INTERNAL_${code}`)
        expect(message.length).toBeGreaterThan(0)
        rendered.add(message)
      }
      expect(rendered.size).toBe(authCodes.length)
    }
  })
})
