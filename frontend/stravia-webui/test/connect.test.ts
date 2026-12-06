import { describe, expect, test } from 'bun:test'

import { CLI_TOOLS, apiKeyAllowsModel, buildCode, defineClientModel, maskApiKey } from '../src/lib/connect'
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

  test('respects explicit allow_all_models and allows empty restricted allowlists', () => {
    expect(apiKeyAllowsModel({ allow_all_models: true, model_ids: [] }, 'model-id')).toBe(true)
    expect(apiKeyAllowsModel({ allow_all_models: false, model_ids: [] }, 'model-id')).toBe(false)
    expect(apiKeyAllowsModel({ allow_all_models: false, model_ids: ['model-id'] }, 'model-id')).toBe(true)
    expect(apiKeyAllowsModel({ allow_all_models: false, model_ids: ['other-model-id'] }, 'model-id')).toBe(false)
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

  test('falls back to Route ID for display', () => {
    const route = {
      id: 'route',
      purpose: 'inference',
      image_generation_bound: false,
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
})
