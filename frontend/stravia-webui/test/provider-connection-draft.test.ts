import { describe, expect, test } from 'bun:test'

import {
  ProviderConnectionDraftController,
  retainProviderInputs,
  savedProviderOptions,
  visibleProviderConfigFields,
  type ProviderConnectionDraftFields,
  type ProviderConnectionDraftTarget,
  type ProviderConnectionSubmission,
} from '../src/lib/provider-connection-draft'
import type {
  Provider,
  ProviderConfigurationPreview,
  ProviderConfigurationPreviewInput,
  ProviderDescriptor,
  VendorChannelDescriptor,
  VendorConfigField,
} from '../src/lib/types'

test('protocol changes hide fields and their stale dependent values without clearing the draft', () => {
  const fields: VendorConfigField[] = [
    {
      key: 'reasoning_field',
      label: { 'en-US': 'Reasoning field' },
      kind: { type: 'string', multiline: false },
      required: false,
      secret: false,
      visible_when: { field: '$protocol', equals: 'openai-compatible' },
    },
    {
      key: 'custom_reasoning_field',
      label: { 'en-US': 'Custom reasoning field' },
      kind: { type: 'string', multiline: false },
      required: true,
      secret: false,
      visible_when: { field: 'reasoning_field', equals: 'custom' },
    },
    {
      key: 'ensure_reasoning_field',
      label: { 'en-US': 'Fill missing reasoning' },
      kind: { type: 'bool' },
      required: false,
      secret: false,
      visible_when: { field: '$protocol', equals: 'openai-compatible' },
    },
  ]
  const values = { reasoning_field: 'custom', custom_reasoning_field: 'analysis_text', ensure_reasoning_field: true }
  expect(visibleProviderConfigFields(fields, values, 'openai-compatible').map((field) => field.key)).toEqual([
    'reasoning_field',
    'custom_reasoning_field',
    'ensure_reasoning_field',
  ])
  expect(visibleProviderConfigFields(fields, values, 'anthropic-messages')).toEqual([])
  expect(values.custom_reasoning_field).toBe('analysis_text')
  values.reasoning_field = 'reasoning_content'
  expect(visibleProviderConfigFields(fields, values, 'openai-compatible').map((field) => field.key)).toEqual([
    'reasoning_field',
    'ensure_reasoning_field',
  ])
})

const channel: VendorChannelDescriptor = {
  id: 'default',
  name: { 'en-US': 'Default' },
  auth: { flow: 'authorization_code' },
  protocol: 'openai',
  capabilities: ['infer', 'config_validation'],
}

const descriptor: ProviderDescriptor = {
  provider_id: 'test-vendor',
  catalog_id: null,
  display_name: 'Test Vendor',
  description: null,
  channels: [channel],
  capabilities: [],
  config_fields: [
    {
      key: 'api_key',
      label: { 'en-US': 'API key' },
      kind: { type: 'string', multiline: false },
      required: true,
      secret: true,
    },
    {
      key: 'region',
      label: { 'en-US': 'Region' },
      kind: { type: 'string', multiline: false },
      required: false,
      secret: false,
    },
  ],
  config_groups: [],
  network: { extra_origins: [], field_origins: [] },
  data_compat: { config_fields_format: 0, private_state_format: 0, credentials_format: 0, model_metadata_format: 0 },
}

const existingProvider: Provider = {
  id: 'provider-1',
  name: 'Existing',
  vendor: 'test-vendor',
  channel: 'default',
  protocol: 'openai',
  base_url: 'https://existing.example.com',
  proxy_mode: 'none',
  rpm_limit: 45,
  vendor_options: { region: 'us' },
  configured_credential_fields: ['api_key'],
  is_enabled: true,
  created_at: '',
  updated_at: '',
}

const savedProvider: Provider = { ...existingProvider, name: 'Saved Name', base_url: 'https://normalized.example.com' }

function createController(
  init: {
    edit?: boolean
    oauth?: boolean
    cancel?: () => Promise<void>
    refresh?: () => Promise<void>
    fields?: Partial<ProviderConnectionDraftFields>
    preview?: (input: ProviderConfigurationPreviewInput) => Promise<ProviderConfigurationPreview>
    write?: (submission: ProviderConnectionSubmission) => Promise<Provider>
    partial?: boolean
  } = {},
) {
  const target: ProviderConnectionDraftTarget = init.edit
    ? { kind: 'edit', provider: existingProvider, descriptor, channel }
    : { kind: 'create', descriptor, channel: init.oauth ? channel : { ...channel, auth: null } }
  const savedSignal = Promise.withResolvers<Provider>()
  const calls = {
    previews: [] as ProviderConfigurationPreviewInput[],
    writes: [] as ProviderConnectionSubmission[],
    cancels: 0,
    consumes: 0,
    proxyUpdates: [] as string[],
    saved: [] as Provider[],
    savedWhileSubmitting: [] as boolean[],
    invalidations: 0,
    partials: [] as { provider: Provider; error: unknown }[],
  }
  const controller = new ProviderConnectionDraftController({
    fields: {
      name: 'Draft Name',
      baseUrl: ' https://raw.example.com ',
      protocol: '',
      proxyMode: 'none',
      rpmLimit: init.edit ? '45' : '',
      values: { api_key: 'sk-test', region: 'us' },
      ...init.fields,
    },
    target: () => target,
    api: {
      previewConfiguration: (input) => {
        calls.previews.push(input)
        return init.preview
          ? init.preview(input)
          : Promise.resolve({ base_url: input.base_url, issues: [], network_permissions: [] })
      },
    },
    writer: {
      write: (submission) => {
        calls.writes.push(submission)
        if (init.partial)
          return Promise.resolve({
            provider: savedProvider,
            commit_state: 'partial' as const,
            provider_id: savedProvider.id,
            session_id: submission.sessionId!,
          })
        return init.write ? init.write(submission) : Promise.resolve(savedProvider)
      },
    },
    oauth: {
      cancel: () => {
        calls.cancels += 1
        return init.cancel?.() ?? Promise.resolve()
      },
      consume: () => {
        calls.consumes += 1
      },
      updateProxy: (proxyMode) => {
        calls.proxyUpdates.push(proxyMode)
        return Promise.resolve()
      },
    },
    hooks: {
      onSaved: (provider) => {
        calls.savedWhileSubmitting.push(controller.snapshot.submitting)
        calls.saved.push(provider)
        savedSignal.resolve(provider)
        return init.refresh?.()
      },
      onWriteUncertain: () => {
        calls.invalidations++
        return Promise.resolve()
      },
      onPartialSave: (provider, error) => {
        calls.partials.push({ provider, error })
      },
    },
  })
  return { controller, calls, savedSignal }
}

describe('provider connection draft', () => {
  test('RPM is optional, positive int32 and independent of preview and authorization', async () => {
    for (const rpmLimit of [null, '0', '-1', '1.2', 'NaN', '2147483648']) {
      const { controller, calls } = createController({ fields: { rpmLimit } })
      expect(await controller.submit()).toBe('ignored')
      expect(calls.writes).toEqual([])
    }
    for (const oauth of [false, true]) {
      const { controller, calls } = createController({ oauth })
      if (oauth) controller.oauthStateChanged('session', true)
      controller.fields.rpmLimit = '2147483647'
      expect(await controller.submit()).toBe('saved')
      expect(calls.writes[0].rpmLimit).toBe(2147483647)
      expect(calls.writes[0].sessionId).toBe(oauth ? 'session' : undefined)
      expect(calls.previews[0]).not.toHaveProperty('rpm_limit')
      expect(calls.cancels).toBe(0)
    }
  })

  test('RPM edits omit unchanged values, clear explicitly and restore verified values', async () => {
    for (const [rpmLimit, expected] of [
      ['45', undefined],
      ['', null],
      ['9', 9],
    ] as const) {
      const { controller, calls } = createController({ edit: true, fields: { rpmLimit } })
      expect(await controller.submit()).toBe('saved')
      if (expected === undefined) expect(calls.writes[0]).not.toHaveProperty('rpmLimit')
      else expect(calls.writes[0].rpmLimit).toBe(expected)
      expect(controller.fields.rpmLimit).toBe('45')
      controller.applyVerifiedProvider({ ...savedProvider, rpm_limit: null })
      expect(controller.fields.rpmLimit).toBe('')
    }
  })

  test('discard clears the shared draft and blocks submitting the previous selection', async () => {
    const { controller, calls } = createController({ fields: { protocol: 'openai' } })
    const fields = controller.fields
    controller.resetConnection()
    expect(fields).toEqual({ name: '', baseUrl: '', protocol: '', proxyMode: 'system', rpmLimit: '', values: {} })
    expect(await controller.submit()).toBe('ignored')
    expect(calls.previews).toEqual([])
    expect(calls.writes).toEqual([])
  })

  test('connection checks and OAuth never treat saved options as credentials', () => {
    const provider = {
      ...existingProvider,
      vendor_options: { region: 'us', mid_conversation_system: 'native', api_key: 'legacy-option' },
    }
    const target = { kind: 'edit', provider, descriptor, channel } as const
    const values = savedProviderOptions(provider, descriptor.config_fields)
    expect(values).toEqual({ region: 'us' })
    const { controller } = createController({ edit: true, fields: { values } })
    expect(controller.unknownOptionKeys(target)).toEqual(['mid_conversation_system', 'api_key'])
    expect(controller.submittable(controller.fields, target)).toBe(false)
    const check = () => controller.connectionCheckInput(target).configuration
    const oauth = () => controller.oauthConfiguration(controller.fields, target)
    for (const input of [check(), oauth()]) {
      expect(input?.provider_id).toBe(provider.id)
      expect(input?.options).toEqual({ region: 'us' })
      expect(input?.credentials).toEqual({})
    }
    controller.fields.values = { region: 'eu', api_key: 'new-input', undeclared: true }
    controller.configurationChanged(['region', 'api_key'])
    for (const input of [check(), oauth()]) {
      expect(input?.options).toEqual({ region: 'eu' })
      expect(input?.credentials).toEqual({ api_key: 'new-input' })
    }
  })

  test('descriptor refresh cannot turn options into credentials or expose former secrets as options', () => {
    const refreshed = {
      ...descriptor,
      config_fields: descriptor.config_fields.map((field) => ({ ...field, secret: !field.secret })),
    }
    const target = { kind: 'edit', provider: existingProvider, descriptor: refreshed, channel } as const
    const { controller } = createController({ edit: true })
    controller.fields.values = retainProviderInputs(
      controller.fields.values,
      descriptor.config_fields,
      refreshed.config_fields,
    )
    expect(controller.fields.values).toEqual({})
    expect(controller.unknownOptionKeys(target)).toEqual(['region'])
    expect(controller.submittable(controller.fields, target)).toBe(false)
    for (const input of [
      controller.connectionCheckInput(target).configuration,
      controller.oauthConfiguration(controller.fields, target),
    ]) {
      expect(input?.options).toEqual({})
      expect(input?.credentials).toEqual({})
    }
    controller.fields.values.region = 'new-input'
    expect(controller.connectionCheckInput(target).configuration?.credentials).toEqual({ region: 'new-input' })
    expect(controller.oauthConfiguration(controller.fields, target).credentials).toEqual({ region: 'new-input' })
    const remaining = retainProviderInputs(
      { ...controller.fields.values, api_key: 'edited-option' },
      refreshed.config_fields,
      refreshed.config_fields.filter((field) => !field.secret),
    )
    expect(remaining).toEqual({ api_key: 'edited-option' })
  })

  test('discards a stale preview response and never writes', async () => {
    const previewRequest = Promise.withResolvers<ProviderConfigurationPreview>()
    const { controller, calls } = createController({ preview: () => previewRequest.promise })

    const outcome = controller.submit()
    expect(calls.previews).toHaveLength(1)
    controller.configurationChanged()
    previewRequest.resolve({ base_url: 'https://new.example.com', issues: [], network_permissions: [] })

    expect(await outcome).toBe('aborted')
    expect(controller.snapshot.preview).toBeUndefined()
    expect(calls.writes).toHaveLength(0)
    expect(controller.snapshot.submitting).toBe(false)
  })

  test('a late cancellation cannot erase the new OAuth session or its renamed draft', async () => {
    const cancel = Promise.withResolvers<void>()
    const { controller, calls } = createController({ oauth: true, cancel: () => cancel.promise })
    controller.oauthStateChanged('old', true)
    controller.resetConnection()
    expect(await controller.submit()).toBe('ignored')
    controller.oauthStateChanged('new', false)
    expect(await controller.submit()).toBe('ignored')
    controller.oauthStateChanged('new', true)
    controller.fields.name = 'Renamed'
    controller.nameChanged()
    cancel.resolve()
    await cancel.promise
    expect(await controller.submit()).toBe('saved')
    expect(calls.writes).toHaveLength(1)
    expect(calls.writes[0]).toMatchObject({ name: 'Renamed', sessionId: 'new' })
  })

  test('ready records oauth session without auto-submitting until explicit submit', async () => {
    const writeRequest = Promise.withResolvers<Provider>()
    const writeInvoked = Promise.withResolvers<void>()
    const { controller, calls, savedSignal } = createController({
      oauth: true,
      write: () => {
        writeInvoked.resolve()
        return writeRequest.promise
      },
    })

    controller.oauthStateChanged('oauth-1', true)
    controller.oauthStateChanged('oauth-1', true)
    expect(calls.writes).toHaveLength(0)
    expect(controller.snapshot.oauthSessionId).toBe('oauth-1')
    expect(controller.snapshot.oauthReady).toBe(true)
    expect(controller.snapshot.submitting).toBe(false)

    const submit = controller.submit()
    await writeInvoked.promise
    expect(await controller.submit()).toBe('ignored')
    writeRequest.resolve(savedProvider)
    await savedSignal.promise
    expect(await submit).toBe('saved')

    expect(calls.writes).toHaveLength(1)
    expect(calls.writes[0].sessionId).toBe('oauth-1')
    expect(calls.saved).toHaveLength(1)
    expect(calls.consumes).toBe(1)
    expect(controller.snapshot.submitting).toBe(false)
  })

  test('write succeeded but bind failed is partial success and keeps the raw draft', async () => {
    const { controller, calls } = createController({
      edit: true,
      partial: true,
      fields: { baseUrl: ' https://edited.example.com ' },
    })
    controller.oauthStateChanged('oauth-7', true)
    expect(await controller.submit()).toBe('partial')
    expect(await controller.submit()).toBe('ignored')
    expect(calls.writes).toHaveLength(1)
    expect(calls.writes[0].sessionId).toBe('oauth-7')
    expect(calls.partials).toHaveLength(1)
    expect(calls.partials[0].provider.id).toBe('provider-1')
    expect(controller.snapshot.partialSaveError).toMatchObject({ commit_state: 'partial', session_id: 'oauth-7' })
    expect(controller.snapshot.submitError).toBeUndefined()
    expect(controller.fields.baseUrl).toBe(' https://edited.example.com ')
    expect(controller.fields.name).toBe('Draft Name')
    expect(calls.consumes).toBe(0)
    expect(calls.saved).toHaveLength(0)
    expect(controller.snapshot.submitting).toBe(false)
  })

  test('submit lock covers preview, write and asynchronous refresh', async () => {
    const refresh = Promise.withResolvers<void>()
    const writeRequest = Promise.withResolvers<Provider>()
    const writeInvoked = Promise.withResolvers<void>()
    const { controller, calls, savedSignal } = createController({
      refresh: () => refresh.promise,
      write: () => {
        writeInvoked.resolve()
        return writeRequest.promise
      },
    })

    const submit = controller.submit()
    await writeInvoked.promise
    expect(controller.snapshot.submitting).toBe(true)
    expect(await controller.submit()).toBe('ignored')
    writeRequest.resolve(savedProvider)

    await savedSignal.promise
    expect(await controller.submit()).toBe('ignored')
    expect(calls.writes).toHaveLength(1)
    refresh.resolve()
    expect(await submit).toBe('saved')
    expect(calls.savedWhileSubmitting).toEqual([true])
    expect(controller.snapshot.submitting).toBe(false)
  })

  test('configuration change cancels oauth even before a session id exists', () => {
    const { controller, calls } = createController()

    controller.configurationChanged()

    expect(calls.cancels).toBe(1)
    expect(controller.snapshot.oauthSessionId).toBeUndefined()
  })

  test('edit save with a pending session skips bind and keeps the session alive', async () => {
    const { controller, calls } = createController({ edit: true })

    controller.oauthStateChanged('oauth-3', false)
    expect(await controller.submit()).toBe('saved')

    expect(calls.writes[0].sessionId).toBeUndefined()
    expect(calls.consumes).toBe(0)
    expect(controller.snapshot.oauthSessionId).toBe('oauth-3')
    expect(controller.fields.baseUrl).toBe('https://normalized.example.com')
    expect(controller.fields.name).toBe('Saved Name')
  })

  test('verified partial save advances the baseline without dropping the unbound OAuth session', async () => {
    const { controller, calls } = createController({ edit: true, partial: true })
    controller.oauthStateChanged('unbound', true)
    expect(await controller.submit()).toBe('partial')
    controller.applyVerifiedProvider(savedProvider)
    expect(controller.snapshot.locked).toBe(false)
    expect(controller.fields.name).toBe(savedProvider.name)
    expect(controller.snapshot.oauthSessionId).toBe('unbound')
    expect(controller.snapshot.oauthReady).toBe(true)
    expect(calls.cancels).toBe(0)
    expect(calls.consumes).toBe(0)
    expect(calls.writes).toHaveLength(1)
  })

  test('dispose ignores late oauth readiness and refuses further submit', async () => {
    const { controller, calls } = createController()

    controller.dispose()
    controller.oauthStateChanged('oauth-9', true)
    expect(await controller.submit()).toBe('ignored')

    expect(calls.writes).toHaveLength(0)
  })

  test('identical ready report after a failed submit does not auto-retry', async () => {
    const writeRequest = Promise.withResolvers<Provider>()
    const writeInvoked = Promise.withResolvers<void>()
    const { controller, calls } = createController({
      write: () => {
        writeInvoked.resolve()
        return writeRequest.promise
      },
    })

    const submit = controller.submit()
    // ready 在提交期间到达：记录最新 session 供 write 使用。
    controller.oauthStateChanged('oauth-1', true)
    await writeInvoked.promise
    writeRequest.reject(new Error('write exploded'))
    expect(await submit).toBe('failed')
    expect(controller.snapshot.submitError).toBeInstanceOf(Error)

    // 相同的 ready 上报去重：一次 ready 只自动提交一次，失败不自动重试。
    controller.oauthStateChanged('oauth-1', true)
    expect(calls.writes).toHaveLength(1)
    expect(controller.snapshot.submitting).toBe(false)
  })

  for (const state of ['committed', 'unknown']) {
    test(`${state} writes cannot be submitted again even after editing`, async () => {
      const { controller, calls } = createController({
        edit: true,
        write: () => Promise.reject(Object.assign(new Error('write outcome'), { status: 500, commit_state: state })),
      })
      expect(await controller.submit()).toBe('failed')
      expect(calls.invalidations).toBe(1)
      controller.resetConnection()
      expect(controller.snapshot.locked).toBe(true)
      expect(controller.fields.name).toBe('Draft Name')
      controller.nameChanged()
      expect(await controller.submit()).toBe('ignored')
      expect(calls.writes).toHaveLength(1)
    })
  }

  test('a failed refresh never replays a committed write', async () => {
    const { controller, calls } = createController({ refresh: () => Promise.reject(new Error('read failed')) })
    expect(await controller.submit()).toBe('failed')
    expect(await controller.submit()).toBe('ignored')
    expect(calls.writes).toHaveLength(1)
  })

  test('dispose during an in-flight write aborts without firing onSaved', async () => {
    const writeRequest = Promise.withResolvers<Provider>()
    const writeInvoked = Promise.withResolvers<void>()
    const { controller, calls } = createController({
      write: () => {
        writeInvoked.resolve()
        return writeRequest.promise
      },
    })

    const submit = controller.submit()
    await writeInvoked.promise
    controller.dispose()
    writeRequest.resolve(savedProvider)

    expect(await submit).toBe('aborted')
    expect(calls.saved).toHaveLength(0)
    expect(calls.partials).toHaveLength(0)
  })

  test('preview issues stop before write and stay visible on the snapshot', async () => {
    const { controller, calls } = createController({
      preview: () =>
        Promise.resolve({
          base_url: 'https://raw.example.com',
          issues: [{ field: null, code: 'invalid', message: { 'en-US': 'bad config' } }],
          network_permissions: [],
        }),
    })

    expect(await controller.submit()).toBe('issues')
    expect(calls.writes).toHaveLength(0)
    expect(controller.snapshot.preview?.issues).toHaveLength(1)
    expect(controller.snapshot.submitting).toBe(false)
  })
})
