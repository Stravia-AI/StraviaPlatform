import { describe, expect, test } from 'bun:test'

import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { visibleProviderConfigFields } from '#lib/provider-connection-draft.js'
import {
  buildProviderConfigFieldGroups,
  collectGroupCurrentValues,
  isPlatformLlmBlocked,
  mergeGeneratedGroupValues,
  ProviderConfigGroupGeneratorController,
  resolveGroupGeneratorNotice,
  type ProviderConfigGroupGeneratorApi,
  type ProviderConfigGroupGeneratorSnapshot,
} from '#lib/provider-config-group-generator.js'
import type {
  GenerateProviderConfigGroupInput,
  GenerateProviderConfigGroupResult,
  VendorConfigField,
  VendorConfigGroup,
} from '#lib/types.js'

const configGroups: VendorConfigGroup[] = [
  {
    id: 'prompt_profile',
    label: { 'en-US': 'Prompt profile', 'zh-CN': '提示词配置' },
    generator: {
      label: { 'en-US': 'Generate unique config', 'zh-CN': '快速生成独一无二的配置' },
      description: {
        'en-US': 'Use the Platform Task Model to generate a unique set of values.',
        'zh-CN': '使用平台任务模型生成独一无二的配置。',
      },
    },
  },
  { id: 'advanced', label: { 'en-US': 'Advanced', 'zh-CN': '高级选项' } },
]

const configFields: VendorConfigField[] = [
  {
    key: 'enable_profile',
    label: { 'en-US': 'Enable prompt profile', 'zh-CN': '启用提示词配置' },
    kind: { type: 'bool' },
    required: false,
    default_json: true,
    secret: false,
  },
  {
    key: 'workspace_dir',
    label: { 'en-US': 'Workspace dir', 'zh-CN': '工作区目录' },
    kind: { type: 'string', multiline: false },
    required: false,
    group: 'prompt_profile',
    secret: false,
    visible_when: { field: 'enable_profile', equals: true },
  },
  {
    key: 'append_prompt',
    label: { 'en-US': 'Append prompt', 'zh-CN': '附加提示词' },
    kind: { type: 'string', multiline: true },
    required: false,
    group: 'prompt_profile',
    secret: false,
    visible_when: { field: 'enable_profile', equals: true },
  },
  {
    key: 'group_secret',
    label: { 'en-US': 'Secret note', 'zh-CN': '密钥备注' },
    kind: { type: 'string', multiline: false },
    required: false,
    group: 'prompt_profile',
    secret: true,
    visible_when: { field: 'enable_profile', equals: true },
  },
  {
    key: 'group_retries',
    label: { 'en-US': 'Retries', 'zh-CN': '重试次数' },
    kind: { type: 'int' },
    required: false,
    group: 'prompt_profile',
    secret: false,
    visible_when: { field: 'enable_profile', equals: true },
  },
  {
    key: 'custom_header',
    label: { 'en-US': 'Custom header', 'zh-CN': '自定义请求头' },
    kind: { type: 'string', multiline: false },
    required: false,
    group: 'advanced',
    secret: false,
  },
]

describe('provider config group visibility & generator attachment', () => {
  test('attaches generator only to groups declaring generator when vendorId and generatable fields are present', () => {
    const visible = visibleProviderConfigFields(configFields, { enable_profile: true }, '')
    const groups = buildProviderConfigFieldGroups(visible, configGroups, 'example-vendor')

    expect(groups.map((group) => group.id)).toEqual(['', 'prompt_profile', 'advanced'])
    expect(groups[0].generator).toBeNull()
    expect(groups[1].generator?.label['en-US']).toBe('Generate unique config')
    expect(groups[2].generator).toBeNull()
  })

  test('does not attach generator when vendorId is omitted', () => {
    const visible = visibleProviderConfigFields(configFields, { enable_profile: true }, '')
    const groups = buildProviderConfigFieldGroups(visible, configGroups)

    expect(groups.every((group) => group.generator === null)).toBe(true)
  })

  test('hiding all group fields via parent switch removes the entire group and its generator', () => {
    const visible = visibleProviderConfigFields(configFields, { enable_profile: false }, '')
    const groups = buildProviderConfigFieldGroups(visible, configGroups, 'example-vendor')

    expect(groups.map((group) => group.id)).toEqual(['', 'advanced'])
    expect(groups.every((group) => group.generator === null)).toBe(true)
  })
})

describe('current value collection and generated value merging', () => {
  test('collects only non-empty non-secret string values from the target group', () => {
    const groupFields = configFields.filter((field) => field.group === 'prompt_profile')
    const collected = collectGroupCurrentValues(groupFields, {
      enable_profile: true,
      workspace_dir: '/home/dev/project-a',
      append_prompt: '',
      group_secret: 'super-secret-value',
      group_retries: 3,
      custom_header: 'X-Other: 1',
    })

    expect(collected).toEqual({ workspace_dir: '/home/dev/project-a' })
  })

  test('skips redacted placeholders without overwriting the draft', () => {
    const result = mergeGeneratedGroupValues(
      configFields,
      { append_prompt: 'keep' },
      { append_prompt: ' [redacted] ', workspace_dir: '/home/test' },
    )
    expect(result.values).toEqual({ append_prompt: 'keep', workspace_dir: '/home/test' })
    expect(result.appliedKeys).toEqual(['workspace_dir'])
  })

  test('merges only allowed non-secret string fields and preserves unrelated values', () => {
    const groupFields = configFields.filter((field) => field.group === 'prompt_profile')
    const merged = mergeGeneratedGroupValues(
      groupFields,
      { enable_profile: true, workspace_dir: '/old', group_secret: 'keep-me', custom_header: 'X-Keep: 1' },
      {
        workspace_dir: '/home/dev/unique-workspace',
        append_prompt: 'Stay concise.',
        group_secret: 'must-be-ignored',
        custom_header: 'must-be-ignored',
        group_retries: 99,
      },
    )

    expect(merged.appliedKeys).toEqual(['workspace_dir', 'append_prompt'])
    expect(merged.values).toEqual({
      enable_profile: true,
      workspace_dir: '/home/dev/unique-workspace',
      append_prompt: 'Stay concise.',
      group_secret: 'keep-me',
      custom_header: 'X-Keep: 1',
    })
  })
})

describe('ProviderConfigGroupGeneratorController', () => {
  function setup(options: {
    api: ProviderConfigGroupGeneratorApi
    initialValues?: Record<string, unknown>
    locale?: 'en-US' | 'zh-CN'
    vendorId?: string
  }) {
    let vendorId = options.vendorId ?? 'example-vendor'
    let locale: 'en-US' | 'zh-CN' = options.locale ?? 'en-US'
    let values: Record<string, unknown> = { enable_profile: true, ...(options.initialValues ?? {}) }
    let changeCount = 0
    const successes: Array<{ groupId: string; keys: string[]; fallbackApplied: boolean }> = []
    const setupErrors: string[] = []
    const snapshots: ProviderConfigGroupGeneratorSnapshot[] = []

    const getVisibleGroups = () =>
      buildProviderConfigFieldGroups(visibleProviderConfigFields(configFields, values, ''), configGroups, vendorId)

    const controller = new ProviderConfigGroupGeneratorController({
      api: options.api,
      getVendorId: () => vendorId,
      getLocale: () => locale,
      getValues: () => values,
      getGroupFields: (groupId) => getVisibleGroups().find((group) => group.id === groupId)?.fields,
      applyValues: (nextValues) => {
        values = nextValues
        changeCount += 1
      },
      onSuccess: (groupId, keys, fallbackApplied) => successes.push({ groupId, keys, fallbackApplied }),
      onSetupError: (groupId) => setupErrors.push(groupId),
      onSnapshot: (snapshot) => snapshots.push(snapshot),
    })

    return {
      controller,
      getValues: () => values,
      setValues: (next: Record<string, unknown>) => {
        values = next
      },
      setVendorId: (next: string) => {
        vendorId = next
      },
      setLocale: (next: 'en-US' | 'zh-CN') => {
        locale = next
      },
      getChangeCount: () => changeCount,
      successes,
      setupErrors,
      snapshots,
    }
  }

  test('calls API with current non-secret string values, merges result, and triggers onChanged', async () => {
    const requests: GenerateProviderConfigGroupInput[] = []
    const deferred = Promise.withResolvers<GenerateProviderConfigGroupResult>()
    const h = setup({
      initialValues: { workspace_dir: '/home/old', group_secret: 'secret-token', custom_header: 'keep' },
      locale: 'zh-CN',
      api: {
        generateProviderConfigGroup: (input) => {
          requests.push(input)
          return deferred.promise
        },
      },
    })

    const first = h.controller.generate('prompt_profile')
    expect(h.controller.snapshot.generatingGroups.has('prompt_profile')).toBe(true)

    // Duplicate click while in flight is ignored.
    expect(await h.controller.generate('prompt_profile')).toBe('ignored')
    expect(requests).toHaveLength(1)
    expect(requests[0]).toEqual({
      vendor_id: 'example-vendor',
      group_id: 'prompt_profile',
      current_values: { workspace_dir: '/home/old' },
      locale: 'zh-CN',
    })

    deferred.resolve({
      values: { workspace_dir: '/home/alice/orbit-742', append_prompt: 'Follow repository conventions.' },
    })

    expect(await first).toBe('applied')
    expect(h.controller.snapshot.generatingGroups.has('prompt_profile')).toBe(false)
    expect(h.getChangeCount()).toBe(1)
    expect(h.getValues()).toEqual({
      enable_profile: true,
      workspace_dir: '/home/alice/orbit-742',
      append_prompt: 'Follow repository conventions.',
      group_secret: 'secret-token',
      custom_header: 'keep',
    })
    expect(h.successes).toEqual([
      { groupId: 'prompt_profile', keys: ['workspace_dir', 'append_prompt'], fallbackApplied: false },
    ])
  })

  test('propagates fallback_applied flag when backend falls back to local template', async () => {
    const h = setup({
      api: {
        generateProviderConfigGroup: () =>
          Promise.resolve({
            values: { workspace_dir: '/home/dev/fallback', append_prompt: 'Local template.' },
            fallback_applied: true,
          }),
      },
    })

    expect(await h.controller.generate('prompt_profile')).toBe('applied')
    expect(h.successes).toEqual([
      { groupId: 'prompt_profile', keys: ['workspace_dir', 'append_prompt'], fallbackApplied: true },
    ])
  })

  test('localizes platform LLM setup and execution errors and notifies cache invalidation on 409 setup errors', async () => {
    for (const locale of ['en-US', 'zh-CN'] as const) {
      for (const code of ['platform_llm_not_configured', 'platform_llm_route_unavailable'] as const) {
        const h = setup({
          locale,
          api: {
            generateProviderConfigGroup: () =>
              Promise.reject(Object.assign(new Error(`RAW_${code}`), { code, status: 409 })),
          },
        })

        expect(await h.controller.generate('prompt_profile')).toBe('failed')
        const error = h.controller.snapshot.errors.prompt_profile
        expect(error).toBeDefined()
        expect(error?.needsSettings).toBe(true)
        expect(error?.message).toBe(localizeBackendErrorMessage({ code }, locale))
        expect(error?.message).not.toContain(`RAW_${code}`)
        expect(h.setupErrors).toEqual(['prompt_profile'])
        expect(h.getChangeCount()).toBe(0)
      }

      for (const code of ['platform_llm_input_invalid', 'platform_llm_execution_failed'] as const) {
        const h = setup({
          locale,
          api: {
            generateProviderConfigGroup: () =>
              Promise.reject(Object.assign(new Error(`RAW_${code}`), { code, status: 502 })),
          },
        })

        expect(await h.controller.generate('prompt_profile')).toBe('failed')
        const error = h.controller.snapshot.errors.prompt_profile
        expect(error?.needsSettings).toBe(false)
        expect(error?.message).toBe(localizeBackendErrorMessage({ code }, locale))
        expect(error?.message).not.toContain(`RAW_${code}`)
        expect(h.setupErrors).toEqual([])
      }
    }
  })

  test('treats empty generated values as execution failure instead of false success', async () => {
    const h = setup({ api: { generateProviderConfigGroup: () => Promise.resolve({ values: {} }) } })

    expect(await h.controller.generate('prompt_profile')).toBe('failed')
    expect(h.getChangeCount()).toBe(0)
    expect(h.successes).toEqual([])
    expect(h.controller.snapshot.errors.prompt_profile?.needsSettings).toBe(false)
  })

  test('discards stale responses if the group is hidden or controller is reset while generating', async () => {
    const deferred = Promise.withResolvers<GenerateProviderConfigGroupResult>()
    const h = setup({ api: { generateProviderConfigGroup: () => deferred.promise } })

    const run = h.controller.generate('prompt_profile')
    // Hide the group via parent switch and sync visibility before the response resolves.
    h.setValues({ enable_profile: false })
    h.controller.syncVisibleGroups(new Set(['', 'advanced']))

    deferred.resolve({ values: { workspace_dir: '/stale/path' } })
    expect(await run).toBe('aborted')
    expect(h.getChangeCount()).toBe(0)
    expect(h.getValues()).toEqual({ enable_profile: false })
    expect(h.successes).toEqual([])
  })

  test('clears group error when user manually edits a field in the group', async () => {
    const h = setup({
      api: {
        generateProviderConfigGroup: () =>
          Promise.reject(Object.assign(new Error('upstream failed'), { code: 'platform_llm_execution_failed' })),
      },
    })

    expect(await h.controller.generate('prompt_profile')).toBe('failed')
    expect(h.controller.snapshot.errors.prompt_profile).toBeDefined()

    h.controller.clearError('prompt_profile')
    expect(h.controller.snapshot.errors.prompt_profile).toBeUndefined()
  })
})

describe('platform LLM notice resolution', () => {
  test('prioritizes runtime error over cached status and blocks only unset or unavailable states', () => {
    expect(isPlatformLlmBlocked('available')).toBe(false)
    expect(isPlatformLlmBlocked(undefined)).toBe(false)
    expect(isPlatformLlmBlocked('unset')).toBe(true)
    expect(isPlatformLlmBlocked('unavailable')).toBe(true)

    expect(resolveGroupGeneratorNotice('available', undefined)).toBeNull()
    expect(resolveGroupGeneratorNotice(undefined, undefined)).toBeNull()
    expect(resolveGroupGeneratorNotice('unset', undefined)).toEqual({ kind: 'unset' })
    expect(resolveGroupGeneratorNotice('unavailable', undefined)).toEqual({ kind: 'unavailable' })
    expect(resolveGroupGeneratorNotice('unset', { message: 'Route unavailable', needsSettings: true })).toEqual({
      kind: 'error',
      message: 'Route unavailable',
      needsSettings: true,
    })
  })
})
