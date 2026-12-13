import { describe, expect, test } from 'bun:test'

import {
  CLI_TOOLS,
  apiKeyAllowsModel,
  apiKeyHasWebSearch,
  buildCode,
  cliToolSupportsModel,
  cliToolSupportsWebSearchNotice,
  connectWebSearchNoticeState,
  defineClientModel,
  isNonLoopbackHttpUrl,
  maskApiKey,
} from '../src/lib/connect'
import type { Route } from '../src/lib/types'

describe('Connect clients', () => {
  test('uses the expected gateway protocol for each Connect Client', () => {
    expect(CLI_TOOLS.find((tool) => tool.id === 'claude-code')?.protocol).toBe('anthropic-messages')
    expect(CLI_TOOLS.find((tool) => tool.id === 'antigravity')?.protocol).toBe('openai-compatible')
    for (const tool of CLI_TOOLS) {
      if (tool.id === 'claude-code' || tool.id === 'antigravity') continue
      expect(tool.protocol).toBe('open-responses')
    }
  })

  test('excludes image generation from chat mappings while retaining OpenCode image output', () => {
    expect(cliToolSupportsModel('codex-cli', 'image_generation')).toBe(false)
    expect(cliToolSupportsModel('claude-code', 'image_generation')).toBe(false)
    expect(cliToolSupportsModel('opencode', 'image_generation')).toBe(true)
    expect(cliToolSupportsModel('opencode', 'inference')).toBe(true)
  })

  test('derives route access from the API key project', () => {
    const projectsById = new Map([
      ['proj-all', { allow_all_models: true, model_ids: [] }],
      ['proj-restricted', { allow_all_models: false, model_ids: ['model-a'] }],
      ['proj-empty', { allow_all_models: false, model_ids: [] }],
    ])
    expect(apiKeyAllowsModel({ project_id: 'proj-all' }, 'model-a', projectsById)).toBe(true)
    expect(apiKeyAllowsModel({ project_id: 'proj-restricted' }, 'model-a', projectsById)).toBe(true)
    expect(apiKeyAllowsModel({ project_id: 'proj-restricted' }, 'model-b', projectsById)).toBe(false)
    expect(apiKeyAllowsModel({ project_id: 'proj-empty' }, 'model-a', projectsById)).toBe(false)
    expect(apiKeyAllowsModel({ project_id: 'proj-missing' }, 'model-a', projectsById)).toBe(false)
  })

  test('masks API Keys consistently without exposing most of the prefix', () => {
    expect(maskApiKey('sk-d787f8575abcdef4482')).toBe('sk-d78••••••••4482')
    expect(maskApiKey('sk-short-key')).toBe('••••••••••••')
  })

  test('keeps code examples unchanged for every language', () => {
    const base = {
      protocol: 'open-responses' as const,
      model: 'gpt-5.6-sol',
      apiKey: 'sk-client',
      host: 'http://localhost:5174',
    }

    expect(buildCode({ ...base, language: 'curl' })).toContain('http://localhost:5174/v1/responses')
    expect(buildCode({ ...base, language: 'python' })).toContain('client.responses.create')
    expect(buildCode({ ...base, language: 'typescript' })).toContain('client.responses.create')
  })

  test('builds OpenAI and Gemini image generation code examples with selected parameters', () => {
    const t2iCurl = buildCode({
      protocol: 'openai-images-generations',
      model: 'nano-img',
      apiKey: 'sk-img-key',
      host: 'http://localhost:5174',
      language: 'curl',
      imageOptions: { size: '1792x1024', responseFormat: 'url', background: 'transparent', n: 3 },
    })
    expect(t2iCurl).toContain('http://localhost:5174/v1/images/generations')
    expect(t2iCurl).toContain('"size":"1792x1024"')
    expect(t2iCurl).toContain('"background":"transparent"')
    expect(t2iCurl).toContain('"response_format":"url"')
    expect(t2iCurl).toContain('"n":3')

    const editCurl = buildCode({
      protocol: 'openai-images-edits',
      model: 'nano-img',
      apiKey: 'sk-img-key',
      host: 'http://localhost:5174',
      language: 'curl',
      imageOptions: { size: '2048x2048', responseFormat: 'b64_json', background: 'transparent', n: 2 },
    })
    expect(editCurl).toContain('http://localhost:5174/v1/images/edits')
    expect(editCurl).toContain('-F "image[]=@./reference.png"')
    expect(editCurl).toContain('-F "background=transparent"')
    expect(editCurl).toContain('-F "n=2"')

    const defaultGenCurl = buildCode({
      protocol: 'openai-images-generations',
      model: 'nano-img',
      apiKey: 'sk-img-key',
      host: 'http://localhost:5174',
      language: 'curl',
    })
    expect(defaultGenCurl).not.toContain('"background"')

    const geminiStreamCurl = buildCode({
      protocol: 'google-gemini-image',
      model: 'gemini-img',
      apiKey: 'sk-img-key',
      host: 'http://localhost:5174',
      language: 'curl',
      imageOptions: {
        geminiMode: 'image-to-image',
        geminiAspectRatio: '2:3',
        geminiImageSize: '2K',
        geminiCandidateCount: 2,
        geminiStream: true,
      },
    })
    expect(geminiStreamCurl).toContain('http://localhost:5174/v1beta/models/gemini-img:streamGenerateContent?alt=sse')
    expect(geminiStreamCurl).toContain('"inlineData"')
    expect(geminiStreamCurl).toContain('"aspectRatio":"2:3"')
    expect(geminiStreamCurl).toContain('"imageSize":"2K"')
    expect(geminiStreamCurl).toContain('"candidateCount":2')

    const geminiPy = buildCode({
      protocol: 'google-gemini-image',
      model: 'gemini-img',
      apiKey: 'sk-img-key',
      host: 'http://localhost:5174',
      language: 'python',
      imageOptions: { geminiMode: 'image-to-image', geminiStream: true },
    })
    expect(geminiPy).toContain('generate_content_stream')
    expect(geminiPy).toContain('types.Part.from_bytes')
  })

  test('falls back to Route ID for display', () => {
    const route = {
      id: 'route',
      purpose: 'inference',
      web_search_bound: false,
      model_id: 'shared-model',
      display_name: 'Shared Model',
      balance: 'traffic_equalization',
      target_provider: 'provider-a',
      target_model: 'upstream-a',
      is_enabled: true,
      created_at: '2026-08-05T00:00:00Z',
      supported_thinking_levels: ['off', 'low', 'high'],
      context_window: 128_000,
      supports_image_input: true,
      supports_remote_compaction: false,
      targets: [],
    } satisfies Route
    const unnamed = { ...route, id: 'unnamed', model_id: 'custom/unnamed', display_name: null } satisfies Route

    expect(defineClientModel(unnamed).displayName).toBe('custom/unnamed')
  })

  test('detects non-loopback plain HTTP gateway URLs for Antigravity', () => {
    expect(isNonLoopbackHttpUrl('http://localhost:8080')).toBe(false)
    expect(isNonLoopbackHttpUrl('http://api.localhost:8080')).toBe(false)
    expect(isNonLoopbackHttpUrl('http://127.0.0.1:8080')).toBe(false)
    expect(isNonLoopbackHttpUrl('http://127.0.1.1:8080')).toBe(false)
    expect(isNonLoopbackHttpUrl('http://[::1]:8080')).toBe(false)
    expect(isNonLoopbackHttpUrl('https://gateway.example.com')).toBe(false)
    expect(isNonLoopbackHttpUrl('https://192.168.1.20:8080')).toBe(false)
    expect(isNonLoopbackHttpUrl('not-a-url')).toBe(false)

    expect(isNonLoopbackHttpUrl('http://192.168.1.20:8080')).toBe(true)
    expect(isNonLoopbackHttpUrl('http://gateway.example.com')).toBe(true)
    expect(isNonLoopbackHttpUrl('http://0.0.0.0:8080')).toBe(true)
  })

  test('derives web search notice states from platform status and API key grant', () => {
    const withGrant = { transparent_injection_enabled: true }
    const withoutGrant = { transparent_injection_enabled: false }

    expect(apiKeyHasWebSearch(withGrant)).toBe(true)
    expect(apiKeyHasWebSearch(withoutGrant)).toBe(false)

    expect(connectWebSearchNoticeState('enabled', withGrant)).toBe('ready')
    expect(connectWebSearchNoticeState('enabled', withoutGrant)).toBe('missing_key')
    expect(connectWebSearchNoticeState('enabled', undefined)).toBe('unknown')

    expect(connectWebSearchNoticeState('disabled', withGrant)).toBe('missing_platform')
    expect(connectWebSearchNoticeState('disabled', withoutGrant)).toBe('missing_both')
    expect(connectWebSearchNoticeState('disabled', undefined)).toBe('missing_platform')

    expect(connectWebSearchNoticeState('loading', withoutGrant)).toBe('missing_key')
    expect(connectWebSearchNoticeState('loading', withGrant)).toBe('loading')
    expect(connectWebSearchNoticeState('loading', undefined)).toBe('loading')

    expect(connectWebSearchNoticeState('unavailable', withoutGrant)).toBe('missing_key')
    expect(connectWebSearchNoticeState('unavailable', withGrant)).toBe('unknown')
    expect(connectWebSearchNoticeState('unavailable', undefined)).toBe('unknown')

    expect(cliToolSupportsWebSearchNotice('codex-cli')).toBe(true)
    expect(cliToolSupportsWebSearchNotice('claude-code')).toBe(true)
    expect(cliToolSupportsWebSearchNotice('antigravity')).toBe(true)
    expect(cliToolSupportsWebSearchNotice('opencode')).toBe(false)
  })
})
