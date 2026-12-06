import { describe, expect, test } from 'bun:test'

import { isResourceConflictError, parseResourceBlockers, ResourceConflictError } from '../src/lib/auth'
import { isRouteBindingError, localizeBackendErrorMessage } from '../src/lib/backend-error'
import { blockerDisplayId, blockerHref, blockerKindLabel, groupBlockersByKind } from '../src/lib/resource-conflict'
import type { ResourceBlocker } from '../src/lib/types/worker'

describe('resource conflict parsing and helpers', () => {
  test('parses structured 409 resource_in_use blockers', () => {
    const blockers = parseResourceBlockers({
      blockers: [
        { kind: 'route', id: 'tts-main', label: 'TTS Main', detail: 'Priority 0' },
        { kind: 'media_generation', id: 'image', label: 'Image generation' },
        { kind: 'bad-missing-label', id: 'x' },
      ],
    })
    expect(blockers).toEqual([
      { kind: 'route', id: 'tts-main', label: 'TTS Main', detail: 'Priority 0' },
      { kind: 'media_generation', id: 'image', label: 'Image generation', detail: null },
    ])

    const err = new ResourceConflictError('Route is still in use', blockers, { blockers })
    expect(isResourceConflictError(err)).toBe(true)
    expect(err.status).toBe(409)
    expect(err.code).toBe('resource_in_use')
    expect(err.blockers).toHaveLength(2)
    expect(isResourceConflictError(new Error('other'))).toBe(false)
  })

  test('maps blocker kinds to exact management jump links', () => {
    const cases: Array<[ResourceBlocker, string | null]> = [
      [{ kind: 'route', id: 'voice/tts-1', label: 'Voice TTS' }, '/models/voice%2Ftts-1'],
      [{ kind: 'media_generation', id: 'image', label: 'Media Gen' }, '/media-generation'],
      [{ kind: 'media_understanding', id: 'audio', label: 'Media Understanding' }, '/media-understanding'],
      [{ kind: 'web_search', id: 'external', label: 'Web Search' }, '/web-search'],
      [{ kind: 'worker', id: 'gpu-node-1', label: 'GPU Node 1' }, '/workers/gpu-node-1'],
      [{ kind: 'provider', id: 'openai-1', label: 'OpenAI' }, '/providers/openai-1'],
      [{ kind: 'api_key', id: 'key-1', label: 'Prod Key' }, '/api-keys/key-1'],
      [{ kind: 'extension_profile', id: 'ext-1', label: 'Extension' }, null],
    ]
    for (const [blocker, expected] of cases) {
      expect(blockerHref(blocker)).toBe(expected)
    }
  })

  test('groups blockers by kind preserving first-seen order and suppresses duplicate display ids', () => {
    const blockers: ResourceBlocker[] = [
      { kind: 'media_generation', id: 'image', label: 'Media Generation' },
      { kind: 'route', id: 'tts-1', label: 'tts-1' },
      { kind: 'media_generation', id: 'tts', label: 'TTS Slot' },
      { kind: 'route', id: 'tts-2', label: 'Voice Route' },
    ]
    const groups = groupBlockersByKind(blockers)
    expect(groups.map((group) => group.kind)).toEqual(['media_generation', 'route'])
    expect(groups[0].items).toHaveLength(2)
    expect(groups[1].items).toHaveLength(2)
    expect(blockerDisplayId(blockers[1])).toBeNull()
    expect(blockerDisplayId(blockers[3])).toBe('tts-2')
  })

  test('provides localized labels for all known blocker kinds in en-US and zh-CN', () => {
    const kinds = [
      'route',
      'media_generation',
      'media_understanding',
      'web_search',
      'worker',
      'provider',
      'api_key',
      'extension_profile',
      'unknown_kind',
    ]
    for (const locale of ['en-US', 'zh-CN'] as const) {
      for (const kind of kinds) {
        const label = blockerKindLabel(kind, locale)
        expect(label.trim().length).toBeGreaterThan(0)
      }
    }
  })

  test('distinguishes speech_generation vs image_generation media_generation blockers in backend error localization', () => {
    const imageErr = new ResourceConflictError(
      'Route is still in use',
      [{ kind: 'media_generation', id: 'image', label: 'Media Generation (Image)' }],
      { blockers: [{ kind: 'media_generation', id: 'image', label: 'Media Generation (Image)' }] },
    )
    const speechErr = new ResourceConflictError(
      'Route is still in use',
      [{ kind: 'media_generation', id: 'speech', label: 'Media Generation (Speech)' }],
      { blockers: [{ kind: 'media_generation', id: 'speech', label: 'Media Generation (Speech)' }] },
    )

    expect(isRouteBindingError(imageErr)).toBe(true)
    expect(isRouteBindingError(speechErr)).toBe(true)
    const imageMsg = localizeBackendErrorMessage(imageErr)
    const speechMsg = localizeBackendErrorMessage(speechErr)
    expect(imageMsg).not.toBe(speechMsg)
    expect(speechMsg.toLowerCase()).toMatch(/speech|语音/)
    expect(imageMsg.toLowerCase()).toMatch(/image|图片/)
  })
})
