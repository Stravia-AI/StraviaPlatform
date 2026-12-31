<script lang="ts">
import { snapshotStale } from '#lib/resource-writes.js'
import * as m from '#lib/paraglide/messages.js'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { onDestroy, untrack } from 'svelte'
import { toast } from 'svelte-sonner'
import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { DraftBaseline, DraftGuard } from '#lib/draft-guard.svelte.js'
import { localeState } from '#lib/localization.svelte.js'
import { resolvePluginText } from '#lib/plugin-text.js'
import {
  mergeProviderValidationIssues,
  providerConnectionCheckBaseUrlIssues,
  providerConnectionCheckConfigurationIssues,
  providerConnectionCheckFailureMessage,
  providerConnectionCheckFieldIssues,
  providerConnectionCheckSuccessMessage,
  providerConnectionCheckUnsupportedMessage,
} from '#lib/provider-connection-check.js'
import { retainProviderInputs, savedProviderOptions } from '#lib/provider-connection-draft.js'
import { ProviderConnectionDraft, type ProviderConnectionSubmission } from '#lib/provider-connection-draft.svelte.js'
import type { Provider, ProviderValidationIssue, UpdateProvider } from '#lib/types.js'
import DraftDiscardDialog from '#lib/components/draft-discard-dialog.svelte'
import EditorActions from '@dawnroof/ui/components/editor-actions'
import FormSection from '@dawnroof/ui/components/form-section'
import ProviderConfigFields from '#lib/components/provider-config-fields.svelte'
import ProviderConnectionStatus from '#lib/components/provider-connection-status.svelte'
import ProviderOAuthAuthorization from '#lib/components/provider-oauth-authorization.svelte'
import ProxySelect from '#lib/components/proxy-select.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import RpmLimitField from '#lib/components/rpm-limit-field.svelte'
import SettingRow from '#lib/components/setting-row.svelte'

interface Props {
  provider: Provider
  staleProviders: boolean
  verifyProviderWrite: (id: string, saved?: Provider, partial?: boolean) => Promise<'refreshed' | 'stale'>
}

let { provider, staleProviders, verifyProviderWrite }: Props = $props()
const initialProvider = untrack(() => provider)
const queryClient = useQueryClient()
let testing = $state(false)
let connectionError = $state('')
let connectionNotice = $state('')
let testIssues = $state<ProviderValidationIssue[]>([])
let testGeneration = 0
let testRequest: AbortController | undefined

let oauthAuthorization = $state<{
  cancel: () => Promise<void>
  consume: () => void
  updateProxy: (proxyMode: string) => Promise<void>
}>()

const providerDescriptorsQuery = createQuery(() => ({
  queryKey: ['provider-descriptors'],
  queryFn: admin.providers.descriptors,
}))

const vendorId = $derived(provider.vendor ?? '')
const descriptor = $derived(providerDescriptorsQuery.data?.find((item) => item.provider_id === vendorId))
const channel = $derived(descriptor?.channels.find((item) => item.id === provider.channel))
const configFields = $derived(descriptor?.config_fields ?? [])
const savedOptions = $derived(savedProviderOptions(provider, configFields))
const configuredSecretFields = $derived(provider.configured_credential_fields ?? [])
const oauthProvider = $derived(Boolean(channel?.auth))
const supportsDiscovery = $derived(channel?.capabilities.includes('model_discovery') ?? false)
const supportsConfigValidation = $derived(channel?.capabilities.includes('config_validation') ?? false)

async function updateProvider(submission: ProviderConnectionSubmission) {
  const input: UpdateProvider = {
    name: submission.name,
    base_url: submission.baseUrl,
    proxy_mode: submission.proxyMode,
    ...(submission.rpmLimit !== undefined ? { rpm_limit: submission.rpmLimit } : {}),
    vendor_options: submission.options,
    ...(Object.keys(submission.credentials).length > 0 ? { adapter_credentials: submission.credentials } : {}),
  }

  return submission.sessionId
    ? admin.providers.updateOAuth(provider.id, input, submission.sessionId)
    : admin.providers.update(provider.id, input)
}

const draft = new ProviderConnectionDraft({
  fields: {
    name: initialProvider.name,
    baseUrl: initialProvider.base_url,
    protocol: initialProvider.protocol,
    proxyMode: initialProvider.proxy_mode,
    rpmLimit: String(initialProvider.rpm_limit ?? ''),
    values: {},
  },

  target: () => (descriptor && channel ? { kind: 'edit', provider, descriptor, channel } : undefined),
  api: admin.providers,
  writer: { write: updateProvider },
  oauth: {
    cancel: () => oauthAuthorization?.cancel() ?? Promise.resolve(),
    consume: () => oauthAuthorization?.consume(),
    updateProxy: (proxyMode: string) => oauthAuthorization?.updateProxy(proxyMode) ?? Promise.resolve(),
  },
  hooks: {
    onSaved: async (saved) => {
      baseline.reset()
      invalidateConnectionCheck()
      if ((await verifyProviderWrite(initialProvider.id, saved)) === 'stale')
        throw new Error(m.provider_reload_before_write())
      toast.success(m.provider_connection_view_connection_settings_saved())
    },
    onPartialSave: async (saved) => {
      baseline.reset()
      invalidateConnectionCheck()
      await verifyProviderWrite(initialProvider.id, saved, true)
    },
    onWriteUncertain: async (outcome) => {
      invalidateConnectionCheck()
      await verifyProviderWrite(initialProvider.id)
      toast.error(outcome === 'committed' ? m.providers_write_committed() : m.providers_write_unknown())
    },
  },
})

const previewIssues = $derived(draft.preview?.issues ?? [])
const previewIssueError = $derived(
  previewIssues
    .filter((issue) => !issue.field)
    .map((issue) => resolvePluginText(issue.message, localeState.current))
    .join(' ') || (previewIssues.length > 0 ? m.provider_config_fix_issues_before_save() : ''),
)

const connectionIssues = $derived(mergeProviderValidationIssues(previewIssues, testIssues))
const baseUrlIssues = $derived(providerConnectionCheckBaseUrlIssues(connectionIssues))
const configurationIssues = $derived(providerConnectionCheckConfigurationIssues(connectionIssues))

const submitMessage = $derived(
  draft.partialSaveError !== undefined
    ? m.provider_config_saved_auth_bind_failed()
    : draft.locked
      ? m.provider_reload_before_write()
      : draft.submitError !== undefined
        ? localizeBackendErrorMessage(draft.submitError)
        : '',
)

const formError = $derived([connectionError, submitMessage, previewIssueError].filter(Boolean).join(' '))
const baseline = new DraftBaseline(() => draft.fields)
const busy = $derived(draft.submitting)
const stale = $derived.by(() => {
  const descriptors = snapshotStale(queryClient, ['provider-descriptors'], providerDescriptorsQuery)
  const connections = staleProviders
  return descriptors || connections
})
const readOnly = $derived(busy || draft.locked || staleProviders)
const dirty = $derived(baseline.dirty)
const guard = new DraftGuard({ dirty: () => dirty || (draft.oauthReady && !draft.partialSaveError), busy: () => busy })

// 仅在这条连接从待核实变为已核实时替换字段；查询观察者可能晚于缓存收到新值。
// 不能重挂载授权组件或调用 resetConnection，否则会取消仍在等待中的 OAuth。
let awaitingVerification = false
$effect.pre(() => {
  if (staleProviders) {
    awaitingVerification = true
    return
  }
  if (!awaitingVerification || busy) return
  const verified = queryClient.getQueryData<Provider[]>(['providers'])?.find((item) => item.id === provider.id)
  if (!verified || verified !== provider) return
  awaitingVerification = false
  untrack(() => {
    invalidateConnectionCheck()
    draft.applyVerifiedProvider(verified)
    baseline.reset()
  })
})

onDestroy(() => {
  invalidateConnectionCheck()
  draft.dispose()
})

// 在新控件读取草稿前移除失效输入；保留其他编辑，撤销依赖旧配置的授权。
let previousFields: typeof configFields = []
$effect.pre(() => {
  const current = configFields
  untrack(() => {
    const retained = retainProviderInputs(draft.fields.values, previousFields, current)
    previousFields = current
    if (retained === draft.fields.values) return
    const clean = !baseline.dirty
    draft.fields.values = retained
    draft.configurationChanged()
    if (clean) baseline.reset()
  })
})

$effect(() => {
  if (!descriptor) return
  const additions: Record<string, unknown> = {}
  for (const field of descriptor.config_fields) {
    if (field.secret || Object.hasOwn(draft.fields.values, field.key)) continue
    if (Object.hasOwn(savedOptions, field.key)) additions[field.key] = savedOptions[field.key]
    else if (field.default_json != null) additions[field.key] = field.default_json
    else if (field.required && field.kind.type === 'bool') additions[field.key] = false
  }
  if (Object.keys(additions).length > 0) {
    // 描述符到达后补齐已保存选项与默认值，不计为用户改动。
    const clean = untrack(() => !baseline.dirty)
    draft.fields.values = { ...additions, ...draft.fields.values }
    if (clean) untrack(() => baseline.reset())
  }
})

/**
 * 草稿、目标或 OAuth 快照变化后，进行中的检查结果不得再写回当前界面。
 * 递增代际同时收起旧反馈，允许用户立即用新草稿重新检查。
 */
function invalidateConnectionCheck(): void {
  testRequest?.abort()
  testGeneration += 1
  testing = false
  testIssues = []
  connectionError = ''
  connectionNotice = ''
}

$effect(() => {
  void provider.id
  void provider.updated_at
  void descriptor
  untrack(invalidateConnectionCheck)
})

// 取消：把连接草稿还原为已保存状态，并放弃进行中的授权；有改动时先经过离开确认。
function revert(): void {
  if (stale || draft.locked) return
  invalidateConnectionCheck()
  draft.resetConnection({
    name: provider.name,
    baseUrl: provider.base_url,
    protocol: provider.protocol,
    proxyMode: provider.proxy_mode,
    rpmLimit: String(provider.rpm_limit ?? ''),
    values: { ...savedOptions },
  })
  baseline.reset()
}

function save(): void {
  invalidateConnectionCheck()
  if (busy) return
  if (!stale) void draft.submit()
}

function nameChanged(): void {
  invalidateConnectionCheck()
  draft.nameChanged()
}

function configurationChanged(fieldKeys?: readonly string[]): void {
  invalidateConnectionCheck()
  draft.configurationChanged(fieldKeys)
}

function proxyModeChanged(next: string): void {
  invalidateConnectionCheck()
  draft.fields.proxyMode = next
  draft.proxyModeChanged()
}

function oauthStateChanged(sessionId: string | undefined, ready: boolean): void {
  invalidateConnectionCheck()
  draft.oauthStateChanged(sessionId, ready)
}

async function testConnection(): Promise<void> {
  if (testing || readOnly || !descriptor || !channel) return
  const input = draft.connectionCheckInput({ kind: 'edit', provider, descriptor, channel })
  invalidateConnectionCheck()
  testing = true
  const generation = testGeneration
  try {
    testRequest = new AbortController()
    const result = await admin.providers.test(provider.id, input, testRequest.signal)
    if (generation !== testGeneration) return
    if (result.status === 'passed') {
      toast.success(providerConnectionCheckSuccessMessage(result))
    } else if (result.status === 'unsupported') {
      connectionNotice = providerConnectionCheckUnsupportedMessage()
    } else if (result.status === 'failed') {
      testIssues = providerConnectionCheckFieldIssues(result)
      connectionError = providerConnectionCheckFailureMessage(result)
    }
  } catch (error) {
    if (generation !== testGeneration) return
    connectionError = localizeBackendErrorMessage(error)
  } finally {
    if (generation === testGeneration) testing = false
  }
}
</script>

<section class="route-section" aria-labelledby="provider-connection-title">
  <!-- 页签已经写明「连接设置」，可见标题只会重复；保留语义标题供辅助技术定位。 -->
  <h2 id="provider-connection-title" class="sr-only">{m.provider_connection_view_connection_settings()}</h2>

  {#if providerDescriptorsQuery.isError}
    <Alert.Root variant="destructive" class="mb-4">
      <Alert.Title>{m.provider_config_plugin_unavailable()}</Alert.Title>
      <Alert.Description>{localizeBackendErrorMessage(providerDescriptorsQuery.error)}</Alert.Description>
    </Alert.Root>
  {:else if !providerDescriptorsQuery.isPending && !descriptor}
    <Alert.Root variant="destructive" class="mb-4">
      <Alert.Title>{m.provider_config_plugin_missing()}</Alert.Title>
      <Alert.Description>{m.provider_config_plugin_missing_help({ vendor: vendorId || '—' })}</Alert.Description>
    </Alert.Root>
  {:else if descriptor && !channel}
    <Alert.Root variant="destructive" class="mb-4">
      <Alert.Title>{m.provider_config_channel_missing()}</Alert.Title>
      <Alert.Description>
        {m.provider_config_channel_missing_help({ channel: provider.channel ?? '—' })}
      </Alert.Description>
    </Alert.Root>
  {/if}

  <!-- 只有真实状态才占用辅助列，连接字段始终保持可读宽度。 -->
  <div
    class="mx-auto grid w-full max-w-(--content-column-max-width) items-start gap-6 @min-[64rem]/route-page:has-[>aside]:max-w-(--page-heading-max-width) @min-[64rem]/route-page:has-[>aside]:grid-cols-[minmax(0,2fr)_minmax(0,1fr)] @min-[64rem]/route-page:gap-x-8">
    <form
      class="@container/provider-form flex min-w-0 flex-col gap-6"
      onsubmit={(event) => {
        event.preventDefault()
        save()
      }}>
      <FormSection title={m.provider_connection_view_section_connection()}>
        <!-- 表单列够宽（≥42rem）时名称与 Base URL 同行：名称取 16rem，地址占余下宽度。 -->
        <Field.Group
          class="@2xl/provider-form:grid @2xl/provider-form:grid-cols-[minmax(0,16rem)_minmax(0,1fr)] @2xl/provider-form:gap-x-6">
          <Field.Field>
            <Field.Label for="provider-name">{m.common_connection_name()}</Field.Label>
            <Input
              id="provider-name"
              bind:value={draft.fields.name}
              required
              disabled={readOnly}
              oninput={nameChanged} />
          </Field.Field>
          <Field.Field data-invalid={baseUrlIssues.length > 0 || undefined}>
            <Field.Label for="provider-base-url">{m.common_base_url()}</Field.Label>
            <Input
              id="provider-base-url"
              class="font-technical"
              bind:value={draft.fields.baseUrl}
              type="url"
              required={!supportsConfigValidation}
              disabled={readOnly}
              aria-invalid={baseUrlIssues.length > 0 || undefined}
              oninput={() => configurationChanged()} />
            {#each baseUrlIssues as issue, index (`${issue.field}:${issue.code}:${index}`)}
              <Field.Error>{resolvePluginText(issue.message, localeState.current)}</Field.Error>
            {/each}
          </Field.Field>
          {#if descriptor && channel}
            <ProviderConfigFields
              vendorId={descriptor.provider_id}
              fields={configFields}
              configGroups={descriptor.config_groups}
              protocol={provider.protocol}
              bind:values={draft.fields.values}
              {configuredSecretFields}
              issues={configurationIssues}
              idPrefix={`provider-config-${provider.id}`}
              vendorName={descriptor.display_name}
              disabled={readOnly}
              onChanged={configurationChanged} />
          {/if}
        </Field.Group>

        {#if draft.unknownOptionKeys.length > 0}
          <Alert.Root>
            <Alert.Title>{m.provider_config_legacy_values_retained()}</Alert.Title>
            <Alert.Description>
              {m.provider_config_legacy_values_retained_help({ fields: draft.unknownOptionKeys.join(', ') })}
            </Alert.Description>
          </Alert.Root>
        {/if}

        {#if oauthProvider && descriptor && channel}
          <ProviderOAuthAuthorization
            bind:this={oauthAuthorization}
            vendorId={descriptor.provider_id}
            channel={channel.id}
            flow={channel.auth!.flow}
            supportsRefreshToken={Boolean(channel.auth?.supports_refresh_token)}
            configuration={draft.oauthConfiguration}
            proxyMode={draft.fields.proxyMode}
            mode="reconnect"
            disabled={readOnly}
            onStateChange={oauthStateChanged} />
        {/if}
      </FormSection>

      <FormSection title={m.provider_connection_view_section_network()}>
        <!-- 代理选择属于连接草稿：随「保存连接」一起提交，不即时生效。 -->
        <SettingRow
          title={m.common_proxy()}
          labelFor="provider-proxy-mode"
          description={m.common_proxy_selection_description()}
          controlSize="setting">
          {#snippet children({ titleId, descriptionId })}
            <ProxySelect
              id="provider-proxy-mode"
              value={draft.fields.proxyMode}
              disabled={readOnly}
              ariaLabelledby={titleId}
              ariaDescribedby={descriptionId}
              onchange={proxyModeChanged} />
          {/snippet}
        </SettingRow>
        <RpmLimitField
          value={draft.fields.rpmLimit}
          disabled={readOnly}
          help={m.provider_editor_rpm_limit_help()}
          onChange={(value: string | null) => (draft.fields.rpmLimit = value)} />
      </FormSection>

      {#if formError || connectionNotice}
        <p
          class={formError ? 'text-sm text-destructive' : 'text-sm text-muted-foreground'}
          role={formError ? 'alert' : 'status'}>
          {formError || connectionNotice}
        </p>
      {/if}
      <!-- 固定操作区：在文档流中保留空间，不覆盖最后一个字段；取消在前、保存在后。 -->
      <EditorActions>
        {#if descriptor && channel}
          <Button
            type="button"
            variant="outline"
            class="me-auto"
            data-provider-connection-check
            onclick={() => void testConnection()}
            disabled={testing || readOnly}
            aria-busy={testing}
            aria-describedby="provider-connection-check-hint">
            {#if testing}<Spinner data-icon="inline-start" />{/if}
            <!-- 保留按钮宽度：检查中标签替换为「测试中…」，原标签只占位不朗读。 -->
            <span class="grid">
              <span class="col-start-1 row-start-1 {testing ? 'invisible' : ''}">{m.providers_test_connection()}</span>
              {#if testing}
                <span class="col-start-1 row-start-1">{m.providers_connection_check_testing()}</span>
              {/if}
            </span>
          </Button>
          <span id="provider-connection-check-hint" class="sr-only">{m.providers_connection_check_draft_hint()}</span>
        {/if}
        <Button
          type="button"
          variant="outline"
          onclick={() => guard.request(revert)}
          disabled={busy || draft.locked || stale || (!dirty && !draft.oauthSessionId)}>
          {m.common_cancel()}
        </Button>
        <Button type="submit" disabled={busy || stale || !draft.submittable}>
          {#if busy}<Spinner data-icon="inline-start" />{/if}
          {m.provider_connection_view_save_connection()}
        </Button>
      </EditorActions>
    </form>
    <ProviderConnectionStatus {provider} oauth={oauthProvider} discovery={supportsDiscovery} />
  </div>
</section>

<DraftDiscardDialog {guard} />
