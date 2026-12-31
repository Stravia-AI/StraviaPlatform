import { describe, expect, test } from 'bun:test'

import {
  buildProviderOptions,
  optionExternalPlugin,
  providerCopyDraft,
  providerOptionMatches,
} from '../src/lib/provider-options'
import type { ProviderMetadata } from '../src/lib/types'
import { midConversationField } from './provider-mid-conversation'

function metadata(pluginId: string, overrides: Partial<ProviderMetadata> = {}): ProviderMetadata {
  return {
    provider_id: 'command-code',
    catalog_id: 'commandcode',
    display_name: 'CommandCode',
    description: null,
    plugin: { id: pluginId, name: `Plugin ${pluginId}` },
    channels: [{ id: 'default', name: { 'en-US': 'Default' }, capabilities: ['infer'] }],
    capabilities: ['infer'],
    config_fields: [],
    config_groups: [],
    network: { extra_origins: [], field_origins: [] },
    data_compat: { config_fields_format: 1, private_state_format: 1, credentials_format: 1, model_metadata_format: 1 },
    ...overrides,
  }
}

describe('provider options', () => {
  test('copies only declared mid-conversation modes to a custom connection', () => {
    const [custom, branded] = buildProviderOptions([
      metadata('base', { provider_id: 'custom', config_fields: [midConversationField] }),
      metadata('base'),
    ])
    for (const mode of ['auto', 'native', 'user_reminder', 'invalid']) {
      const source = {
        id: 'original',
        name: 'Original',
        vendor: 'custom',
        protocol: 'openai-compatible',
        proxy_mode: 'none',
        base_url: 'https://fixture.invalid/v1',
        is_enabled: true,
        created_at: '',
        updated_at: '',
        vendor_options: { mid_conversation_system: mode },
      }
      expect(providerCopyDraft(source, custom, [source], false).fields.values).toEqual(
        mode === 'invalid' ? {} : source.vendor_options,
      )
      expect(providerCopyDraft(source, branded, [source], false).fields.values).toEqual({})
    }
  })

  test('a copy suggests a free name and only carries safe settings into the new connection', () => {
    const [option] = buildProviderOptions([
      metadata('command-code', {
        config_fields: [
          {
            key: 'device_id',
            label: { 'en-US': 'Device' },
            kind: { type: 'string', multiline: false },
            required: false,
            secret: false,
          },
          {
            key: 'api_key',
            label: { 'en-US': 'API key' },
            kind: { type: 'string', multiline: false },
            required: true,
            secret: true,
          },
          { key: 'stream', label: { 'en-US': 'Stream' }, kind: { type: 'bool' }, required: true, secret: false },
        ],
      }),
    ])
    const source = {
      id: 'source',
      name: 'Account',
      protocol: 'openai',
      proxy_mode: 'none',
      rpm_limit: 99,
      is_enabled: true,
      created_at: '',
      updated_at: '',
      base_url: 'https://fixture.invalid/v1?key=private',
      vendor_options: { stream: false, device_id: 'old', api_key: 'old', token: 'old' },
    }
    const draft = providerCopyDraft(source, option, [source, { ...source, name: '  account COPY ' }], false)
    expect(draft.fields).toEqual({
      name: 'Account Copy2',
      protocol: 'openai',
      proxyMode: 'none',
      rpmLimit: '',
      baseUrl: '',
      values: { stream: false },
    })
    expect(draft.sourceId).toBe(source.id)
    expect(draft.copyTargets).toBe(false)
    expect(providerCopyDraft(source, option, [source], true).fields.rpmLimit).toBe('')
  })

  test('search matches the real provider id, directory id, and source plugin', () => {
    const [option, base] = buildProviderOptions([
      metadata('command-code', { plugin: { id: 'command-code', name: 'Community CLI' } }),
      metadata('base', { provider_id: 'openai', catalog_id: 'openai', display_name: 'OpenAI' }),
    ])

    for (const query of ['command-code', 'commandcode', ' Community CLI ']) {
      expect(providerOptionMatches(option, query, 'en-US')).toBe(true)
      expect(providerOptionMatches(base, query, 'en-US')).toBe(false)
    }
    expect(providerOptionMatches(base, 'base', 'zh-CN')).toBe(true)
    expect(providerOptionMatches(option, 'base', 'zh-CN')).toBe(false)
    expect(providerOptionMatches(option, 'other-plugin', 'en-US')).toBe(false)
  })

  test('only plugins other than the bundled base are surfaced as card sources', () => {
    const [external, base] = buildProviderOptions([
      metadata('command-code', { plugin: { id: 'command-code', name: 'Community CLI' } }),
      metadata('base', { plugin: { id: 'base', name: 'Stravia Base Providers' } }),
    ])

    expect(optionExternalPlugin(external)).toEqual({ id: 'command-code', name: 'Community CLI' })
    expect(optionExternalPlugin(base)).toBeUndefined()
  })
})
