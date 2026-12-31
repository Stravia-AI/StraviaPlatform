<script lang="ts">
import { refreshSnapshots, snapshotStale, writeOutcome } from '#lib/resource-writes.js'
import * as m from '#lib/paraglide/messages.js'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import PuzzleIcon from '@lucide/svelte/icons/puzzle'
import SearchIcon from '@lucide/svelte/icons/search'
import { onDestroy, untrack } from 'svelte'
import { toast } from 'svelte-sonner'
import { admin, invalidateRouteCatalogs } from '#lib/admin-client.js'
import { createUuid } from '#lib/uuid.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { DraftBaseline, DraftGuard } from '#lib/draft-guard.svelte.js'
import { localeState } from '#lib/localization.svelte.js'
import { resolvePluginText } from '#lib/plugin-text.js'
import { ProviderConnectionDraft, type ProviderConnectionSubmission } from '#lib/provider-connection-draft.svelte.js'

import {
  buildProviderOptions,
  defaultProviderName,
  optionDescription,
  optionDirectoryId,
  optionExternalPlugin,
  optionLabel,
  optionPluginSource,
  providerOptionMatches,
  type ProviderCopyDraft,
  type ProviderOption,
} from '#lib/provider-options.js'

import type { CreateProvider, Provider } from '#lib/types.js'
import DraftDiscardDialog from '#lib/components/draft-discard-dialog.svelte'
import ProviderConfigFields from '#lib/components/provider-config-fields.svelte'
import ProviderOAuthAuthorization from '#lib/components/provider-oauth-authorization.svelte'
import ProxySelect from '#lib/components/proxy-select.svelte'
import RpmLimitField from '#lib/components/rpm-limit-field.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Button, buttonVariants } from '#lib/components/ui/button/index.js'
import ProviderMark from '#lib/components/provider-mark.svelte'
import * as Field from '#lib/components/ui/field/index.js'
import * as Empty from '#lib/components/ui/empty/index.js'
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import * as Sheet from '#lib/components/ui/sheet/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import * as Tabs from '#lib/components/ui/tabs/index.js'
import * as Tooltip from '#lib/components/ui/tooltip/index.js'

interface Props {
  open?: boolean
  copyDraft?: ProviderCopyDraft
  onSaved?: (provider: Provider) => void
}

let { open = $bindable(false), copyDraft, onSaved }: Props = $props()
type Recovery =
  | { kind: 'unknown' | 'committed'; name: string; requestId: string }
  | { kind: 'publish' | 'refresh'; provider: Provider }
let recovery = $state.raw<Recovery>()
let retrying = $state(false)
let disposed = false
let step = $state<'select' | 'configure'>('select')
let search = $state('')
let lastOptionKey = $state('')
let refreshingServices = $state(false)

let oauthAuthorization = $state<{
  cancel: () => Promise<void>
  consume: () => void
  updateProxy: (proxyMode: string) => Promise<void>
}>()

const queryClient = useQueryClient()
const providerDescriptorsQuery = createQuery(() => ({
  queryKey: ['provider-descriptors', 'selectable'],
  queryFn: admin.providers.choices,
}))
const staleDescriptors = $derived.by(() =>
  snapshotStale(queryClient, ['provider-descriptors', 'selectable'], providerDescriptorsQuery),
)
const options = $derived(buildProviderOptions(providerDescriptorsQuery.data ?? []))
const lastOption = $derived(copyDraft?.option ?? options.find((option) => option.key === lastOptionKey))
const selectedOption = $derived(step === 'configure' ? lastOption : undefined)
const configFields = $derived(selectedOption?.metadata.config_fields ?? [])
const supportsConfigValidation = $derived(selectedOption?.channel.capabilities.includes('config_validation') ?? false)
const oauthProvider = $derived(Boolean(selectedOption?.channel.auth))
const providerOptions = $derived(options.filter((option) => providerOptionMatches(option, search, localeState.current)))

async function writeProvider(submission: ProviderConnectionSubmission): Promise<Provider> {
  const { target } = submission
  const credential: CreateProvider['credential'] = oauthProvider
    ? { type: 'none' }
    : Object.keys(submission.credentials).length > 0
      ? { type: 'fields', values: submission.credentials }
      : { type: 'none' }
  const input: CreateProvider = {
    name: submission.name,
    source: {
      type: 'custom',
      vendor: target.descriptor.provider_id,
      channel: target.channel.id,
      protocol: submission.protocol,
      base_url: submission.baseUrl,
    },
    credential,
    vendor_options: submission.options,
    proxy_mode: submission.proxyMode,
    ...(submission.rpmLimit !== undefined ? { rpm_limit: submission.rpmLimit } : {}),
  }
  if (copyDraft) {
    const requestId = createUuid()
    try {
      const result = await admin.providers.connectCopy(
        copyDraft.sourceId,
        requestId,
        copyDraft.copyTargets,
        input,
        submission.sessionId || undefined,
      )
      return result.provider
    } catch (error) {
      const outcome = writeOutcome(error)
      if (!disposed && outcome !== 'none') {
        recovery = { kind: outcome, name: submission.name, requestId }
      }
      throw error
    }
  }
  return oauthProvider && submission.sessionId
    ? admin.providers.createOAuth(submission.sessionId, input)
    : admin.providers.create(input)
}

async function finishConnection(provider: Provider): Promise<void> {
  baseline.reset()
  let refreshFailed = false
  try {
    const [result] = await Promise.all([
      refreshSnapshots(queryClient, [['providers']]),
      invalidateRouteCatalogs(queryClient, { throwOnError: true }),
    ])
    refreshFailed = result === 'stale'
  } catch (error) {
    refreshFailed = true
    toast.error(localizeBackendErrorMessage(error))
  }
  if (disposed) return
  if (refreshFailed) {
    recovery = { kind: 'refresh', provider }
    return
  }
  toast.success(m.provider_editor_service_connected())
  open = false
  onSaved?.(provider)
}

async function refreshConnection(): Promise<void> {
  if (!recovery || retrying || draft.submitting) return
  retrying = true
  try {
    if ('requestId' in recovery) {
      if (!copyDraft) return
      const provider = await admin.providers.copyStatus(copyDraft.sourceId, recovery.requestId)
      if (disposed) return
      oauthAuthorization?.consume()
      recovery = { kind: copyDraft.copyTargets ? 'publish' : 'refresh', provider }
    }
    if (recovery.kind === 'publish') {
      await admin.providers.publishBindings()
      recovery = { kind: 'refresh', provider: recovery.provider }
    }
    await finishConnection(recovery.provider)
  } catch (error) {
    toast.error(recovery?.kind === 'unknown' ? m.providers_copy_unknown() : localizeBackendErrorMessage(error))
  } finally {
    retrying = false
  }
}

const draft = new ProviderConnectionDraft({
  target: () =>
    selectedOption
      ? { kind: 'create', descriptor: selectedOption.metadata, channel: selectedOption.channel }
      : undefined,
  api: admin.providers,
  writer: { write: writeProvider },
  oauth: {
    cancel: () => oauthAuthorization?.cancel() ?? Promise.resolve(),
    consume: () => oauthAuthorization?.consume(),
    updateProxy: (proxyMode: string) => oauthAuthorization?.updateProxy(proxyMode) ?? Promise.resolve(),
  },
  hooks: {
    onSaved: finishConnection,
    onWriteUncertain: async () => {
      await refreshSnapshots(queryClient, [['providers']])
    },
  },
})

const oauthSessionSecretFields = $derived(
  draft.oauthReady ? configFields.filter((field) => field.secret && field.required).map((field) => field.key) : [],
)

const previewIssues = $derived(draft.preview?.issues ?? [])
const previewIssueError = $derived(
  previewIssues
    .filter((issue) => !issue.field)
    .map((issue) => resolvePluginText(issue.message, localeState.current))
    .join(' ') || (previewIssues.length > 0 ? m.provider_config_fix_issues_before_save() : ''),
)

// 草稿离开保护：选定服务后的字段（或已开始的 OAuth 授权）是草稿；提交期间（preview → write → refresh）锁定一切出口。
const baseline = new DraftBaseline(() => draft.fields)
const guard = new DraftGuard({
  dirty: () =>
    open &&
    !recovery &&
    step === 'configure' &&
    Boolean(selectedOption) &&
    (baseline.dirty || Boolean(draft.oauthSessionId)),
  busy: () => open && (draft.submitting || retrying),
})

// 副本固定源服务和通道，直接配置新连接。
$effect(() => {
  if (!open) return
  untrack(() => {
    step = 'select'
    lastOptionKey = ''
    baseline.reset()
    recovery = undefined
    if (copyDraft) chooseOption(copyDraft.option)
  })
})

onDestroy(() => {
  disposed = true
  draft.dispose()
})

$effect(() => {
  const error = draft.submitError

  if (error !== undefined && !recovery)
    toast.error(draft.locked ? m.provider_reload_before_write() : localizeBackendErrorMessage(error))
})

function handleOpenChange(nextOpen: boolean): void {
  open = nextOpen
  if (!nextOpen) draft.resetConnection()
}

function chooseOption(option: ProviderOption): void {
  const values: Record<string, unknown> = {}
  for (const field of option.metadata.config_fields) {
    if (!field.secret && field.default_json != null) values[field.key] = field.default_json
    else if (!field.secret && field.required && field.kind.type === 'bool') values[field.key] = false
  }
  const fields = {
    name: defaultProviderName(option),
    baseUrl: option.channel.default_base_url ?? '',
    protocol: option.channel.protocol ?? option.channel.protocols?.[0]?.value ?? '',
    proxyMode: 'system',
    rpmLimit: '',
    ...copyDraft?.fields,
    values: Object.assign(values, copyDraft?.fields.values),
  }

  lastOptionKey = option.key
  draft.resetConnection(fields)
  baseline.reset()
  step = 'configure'
}

function goBack(): void {
  draft.resetConnection()
  step = 'select'
}

function changeStep(value: string): void {
  if (value === 'select') guard.request(goBack)
  else if (step === 'select' && lastOption) chooseOption(lastOption)
}

async function refreshServices(): Promise<void> {
  refreshingServices = true
  try {
    await providerDescriptorsQuery.refetch()
  } finally {
    refreshingServices = false
  }
}

function handleProviderOptionKeydown(event: KeyboardEvent): void {
  if (!['ArrowLeft', 'ArrowRight', 'ArrowUp', 'ArrowDown'].includes(event.key)) return
  const current = event.currentTarget as HTMLButtonElement
  const grid = current.closest<HTMLElement>('[data-provider-grid]')
  if (!grid) return
  const cards = Array.from(grid.querySelectorAll<HTMLButtonElement>('[data-provider-option]')).filter(
    (card) => card.offsetParent !== null,
  )
  const currentIndex = cards.indexOf(current)
  if (currentIndex < 0 || cards.length < 2) return
  const firstTop = cards[0].getBoundingClientRect().top
  const nextRowIndex = cards.findIndex((card) => card.getBoundingClientRect().top > firstTop + 1)
  const columns = nextRowIndex < 0 ? cards.length : nextRowIndex
  const offset =
    event.key === 'ArrowLeft' ? -1 : event.key === 'ArrowRight' ? 1 : event.key === 'ArrowUp' ? -columns : columns
  const nextIndex = Math.max(0, Math.min(cards.length - 1, currentIndex + offset))
  if (nextIndex === currentIndex) return
  event.preventDefault()
  cards[nextIndex].focus()
}

function saveProvider(): void {
  if (!staleDescriptors) void draft.submit()
}
</script>

{#snippet providerOptionSource(option: ProviderOption)}
  <p class="flex min-w-0 flex-wrap items-baseline gap-x-2 gap-y-0.5 text-xs leading-relaxed text-muted-foreground">
    <span class="font-technical break-all">{optionDirectoryId(option)}</span>
    <span class="min-w-0 break-words">{optionPluginSource(option, localeState.current)}</span>
  </p>
{/snippet}

{#snippet providerOptionCard(option: ProviderOption)}
  {@const label = optionLabel(option, localeState.current)}
  {@const directoryId = optionDirectoryId(option)}
  {@const plugin = optionExternalPlugin(option)}
  <button
    type="button"
    data-provider-option
    class="flex min-h-14 min-w-0 items-center gap-3 rounded-lg border bg-card px-3 py-2 text-left transition-colors hover:border-brand/45 hover:bg-muted/40 focus-visible:outline-none focus-visible:ring-3 focus-visible:ring-ring/50"
    onkeydown={handleProviderOptionKeydown}
    onclick={() => chooseOption(option)}>
    <!-- 自定义入口固定用 Plug：目录里同名的 logo 是通用图形，不代表任何服务。 -->
    <ProviderMark
      icon={directoryId}
      name={label}
      svg={option.metadata.icon_svg}
      logo={directoryId === 'custom' ? undefined : directoryId} />
    <span class="min-w-0 flex-1">
      <span class="block truncate font-medium" title={label}>{label}</span>
      <span class="block truncate text-xs text-muted-foreground">{optionDescription(option, localeState.current)}</span>
    </span>
    {#if plugin}
      {@const source = optionPluginSource(option, localeState.current)}
      <Tooltip.Root>
        <Tooltip.Trigger tabindex={-1}>
          {#snippet child({ props })}
            <span {...props} class="shrink-0 text-muted-foreground">
              <PuzzleIcon class="size-3.5" aria-hidden="true" />
              <span class="sr-only">{source}</span>
            </span>
          {/snippet}
        </Tooltip.Trigger>
        <Tooltip.Content>{source}</Tooltip.Content>
      </Tooltip.Root>
    {/if}
  </button>
{/snippet}

<Sheet.Root bind:open={() => open, guard.openChange(handleOpenChange)}>
  <Sheet.Content
    side="right"
    width="clamp(40rem, 82vw, 56rem)"
    locked={guard.busy}
    closeLabel={m.provider_editor_close_service_setup()}>
    <Sheet.Header class="border-b">
      <Sheet.Title>{step === 'select' ? m.providers_add() : m.provider_editor_connection_details()}</Sheet.Title>
      <Tabs.Root value={step} onValueChange={changeStep} class="mt-3">
        <Tabs.List aria-label={m.provider_editor_connection_setup_steps()}>
          <Tabs.Trigger value="select" disabled={draft.submitting || !!copyDraft}>
            {m.provider_editor_choose_service()}
          </Tabs.Trigger>
          <Tabs.Trigger value="configure" disabled={!lastOption || draft.submitting}>
            {m.provider_editor_connection_details()}
          </Tabs.Trigger>
        </Tabs.List>
      </Tabs.Root>
    </Sheet.Header>

    {#if step === 'select'}
      <div class="route-overlay-body">
        <div
          data-provider-toolbar
          class="sticky -top-4 z-10 -mx-4 -mt-4 mb-4 flex items-center gap-2 border-b bg-popover px-4 py-4">
          <InputGroup.Root class="min-w-0 flex-1">
            <InputGroup.Input
              aria-label={m.provider_editor_search_services_sign_methods()}
              bind:value={search}
              placeholder={m.common_search_services()} />
            <InputGroup.Addon><SearchIcon /></InputGroup.Addon>
          </InputGroup.Root>
          <Button
            type="button"
            variant="outline"
            class="shrink-0"
            onclick={refreshServices}
            disabled={refreshingServices}>
            {#if refreshingServices}<Spinner data-icon="inline-start" />{:else}<RefreshCwIcon
                data-icon="inline-start" />{/if}
            {m.provider_editor_update_service_list()}
          </Button>
        </div>
        {#if providerDescriptorsQuery.isError}
          <Alert.Root variant="destructive">
            <Alert.Title>{m.provider_config_plugins_load_failed()}</Alert.Title>
            <Alert.Description>{localizeBackendErrorMessage(providerDescriptorsQuery.error)}</Alert.Description>
          </Alert.Root>
        {:else if providerDescriptorsQuery.isPending}
          <div class="grid min-h-48 place-items-center"><Spinner /></div>
        {:else if providerOptions.length > 0}
          <div
            data-provider-grid
            role="group"
            aria-label={m.provider_editor_available_services()}
            class="grid grid-cols-[repeat(auto-fill,minmax(min(100%,15.5rem),1fr))] gap-[clamp(0.5rem,1.5vw,0.75rem)] wrap-anywhere">
            {#each providerOptions as option (option.key)}{@render providerOptionCard(option)}{/each}
          </div>
        {:else}
          <Empty.Root class="min-h-48 border border-dashed">
            <Empty.Header>
              <Empty.Media variant="icon"><SearchIcon /></Empty.Media>
              <Empty.Title>
                {search.trim() ? m.common_no_matching_providers() : m.provider_config_no_plugins()}
              </Empty.Title>
              <Empty.Description>
                {search.trim()
                  ? m.provider_editor_try_another_service_name_sign_method()
                  : m.provider_config_no_plugins_help()}
              </Empty.Description>
            </Empty.Header>
            <Empty.Content>
              {#if search.trim()}
                <Button type="button" variant="outline" size="sm" onclick={() => (search = '')}>
                  {m.provider_editor_clear_search()}
                </Button>
              {:else}
                <Button href="/admin/vendor-plugins" variant="outline" size="sm">
                  {m.provider_config_manage_plugins()}
                </Button>
              {/if}
            </Empty.Content>
          </Empty.Root>
        {/if}
      </div>
      <Sheet.Footer class="justify-start">
        <Sheet.Close type="button" class={buttonVariants({ variant: 'outline' })}>
          {m.common_cancel()}
        </Sheet.Close>
      </Sheet.Footer>
    {:else if recovery}
      <div class="route-overlay-body">
        <Alert.Root variant="destructive" role="alert">
          <Alert.Title>{'name' in recovery ? recovery.name : recovery.provider.name}</Alert.Title>
          <Alert.Description>
            {recovery.kind === 'unknown'
              ? m.providers_copy_unknown()
              : copyDraft
                ? m.providers_copy_refresh_failed()
                : m.provider_reload_before_write()}
          </Alert.Description>
        </Alert.Root>
      </div>
      <Sheet.Footer>
        <Sheet.Close type="button" class={buttonVariants({ variant: 'outline' })} disabled={guard.busy}>
          {m.common_close()}
        </Sheet.Close>
        <Button disabled={guard.busy} onclick={refreshConnection}>
          {#if retrying}<Spinner data-icon="inline-start" />{/if}
          {m.common_refresh()}
        </Button>
      </Sheet.Footer>
    {:else if selectedOption}
      <form
        class="route-overlay-form"
        onsubmit={(event) => {
          event.preventDefault()
          saveProvider()
        }}>
        <div class="route-overlay-body @container/provider-form">
          <div class="mb-6">{@render providerOptionSource(selectedOption)}</div>
          <!-- 与连接设置一致：表单列够宽（≥42rem）时名称与 Base URL 同行。 -->
          <Field.Group
            class="grid gap-6 @2xl/provider-form:grid-cols-[minmax(0,16rem)_minmax(0,1fr)] @2xl/provider-form:gap-x-6">
            <Field.Field>
              <Field.Label for="provider-name">{m.common_connection_name()}</Field.Label>
              <Input
                id="provider-name"
                bind:value={draft.fields.name}
                required
                disabled={draft.submitting}
                oninput={() => draft.nameChanged()} />
            </Field.Field>
            <Field.Field>
              <Field.Label for="provider-base-url">{m.common_base_url()}</Field.Label>
              <Input
                id="provider-base-url"
                class="font-technical"
                bind:value={draft.fields.baseUrl}
                type="url"
                required={!supportsConfigValidation}
                disabled={draft.submitting}
                oninput={() => draft.configurationChanged()} />
            </Field.Field>
            {#if selectedOption.channel.protocols && selectedOption.channel.protocols.length > 1}
              {@const selectedProtocol = selectedOption.channel.protocols.find(
                (option) => option.value === draft.fields.protocol,
              )}
              <Field.Field>
                <Field.Label for="provider-protocol">{m.common_protocol()}</Field.Label>
                <Select.Root
                  type="single"
                  value={draft.fields.protocol}
                  disabled={draft.submitting || !!copyDraft}
                  onValueChange={(value: string) => {
                    draft.fields.protocol = value
                    draft.configurationChanged()
                  }}>
                  <Select.Trigger id="provider-protocol" class="w-full">
                    {selectedProtocol
                      ? resolvePluginText(selectedProtocol.label, localeState.current)
                      : draft.fields.protocol}
                  </Select.Trigger>
                  <Select.Content>
                    <Select.Group>
                      {#each selectedOption.channel.protocols as option (option.value)}
                        <Select.Item value={option.value}>
                          {resolvePluginText(option.label, localeState.current)}
                        </Select.Item>
                      {/each}
                    </Select.Group>
                  </Select.Content>
                </Select.Root>
              </Field.Field>
            {/if}
            <ProviderConfigFields
              vendorId={selectedOption.metadata.provider_id}
              fields={configFields}
              configGroups={selectedOption.metadata.config_groups}
              protocol={draft.fields.protocol || selectedOption.channel.protocol || ''}
              bind:values={draft.fields.values}
              satisfiedSecretFields={oauthSessionSecretFields}
              issues={previewIssues}
              idPrefix={`new-provider-${selectedOption.key}`}
              vendorName={selectedOption.metadata.display_name}
              disabled={draft.submitting}
              onChanged={draft.configurationChanged} />
          </Field.Group>

          {#if oauthProvider}
            <ProviderOAuthAuthorization
              class="mt-6"
              bind:this={oauthAuthorization}
              vendorId={selectedOption.metadata.provider_id}
              channel={selectedOption.channel.id}
              flow={selectedOption.channel.auth!.flow}
              supportsRefreshToken={Boolean(selectedOption.channel.auth?.supports_refresh_token)}
              configuration={draft.oauthConfiguration}
              proxyMode={draft.fields.proxyMode}
              mode="connect"
              providerName={defaultProviderName(selectedOption)}
              disabled={draft.submitting}
              onStateChange={(sessionId: string | undefined, ready: boolean) =>
                draft.oauthStateChanged(sessionId, ready)} />
          {/if}

          <SettingRow
            class="mt-4"
            title={m.common_proxy()}
            labelFor="provider-proxy-mode"
            description={m.common_proxy_selection_description()}
            controlSize="setting">
            {#snippet children({ titleId, descriptionId })}
              <ProxySelect
                id="provider-proxy-mode"
                value={draft.fields.proxyMode}
                disabled={draft.submitting}
                ariaLabelledby={titleId}
                ariaDescribedby={descriptionId}
                onchange={(next: string) => {
                  draft.fields.proxyMode = next
                  draft.proxyModeChanged()
                }} />
            {/snippet}
          </SettingRow>
          <RpmLimitField
            value={draft.fields.rpmLimit}
            disabled={draft.submitting || draft.locked}
            help={copyDraft ? m.providers_copy_rpm_help() : m.provider_editor_rpm_limit_help()}
            onChange={(value: string | null) => (draft.fields.rpmLimit = value)} />

          {#if previewIssueError}
            <p class="mt-6 text-sm text-destructive">{previewIssueError}</p>
          {/if}
        </div>

        <Sheet.Footer class="justify-between">
          {#if !copyDraft}
            <Button type="button" variant="outline" disabled={draft.submitting} onclick={() => guard.request(goBack)}>
              {m.provider_editor_back()}
            </Button>
          {/if}
          <div class="ms-auto flex items-center gap-2">
            <Sheet.Close type="button" class={buttonVariants({ variant: 'outline' })} disabled={draft.submitting}>
              {m.common_cancel()}
            </Sheet.Close>
            <Button type="submit" disabled={draft.submitting || staleDescriptors || !draft.submittable}>
              {#if draft.submitting}<Spinner data-icon="inline-start" />{/if}
              {m.provider_editor_connect()}
            </Button>
          </div>
        </Sheet.Footer>
      </form>
    {/if}
  </Sheet.Content>
</Sheet.Root>

<DraftDiscardDialog {guard} />
