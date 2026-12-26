<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import SparklesIcon from '@lucide/svelte/icons/sparkles'
import { onDestroy, untrack } from 'svelte'
import { toast } from 'svelte-sonner'
import { admin, platformLlmQueryKey, platformLlmQueryOptions } from '#lib/admin-client.js'
import { localeState } from '#lib/localization.svelte.js'
import { resolvePluginText, restatesLabel } from '#lib/plugin-text.js'
import {
  buildProviderConfigFieldGroups,
  isPlatformLlmBlocked,
  ProviderConfigGroupGeneratorController,
  resolveGroupGeneratorNotice,
  type ProviderConfigGroupGeneratorSnapshot,
} from '#lib/provider-config-group-generator.js'
import { visibleProviderConfigFields } from '#lib/provider-connection-draft.js'
import { settingsGroupHref } from '#lib/settings-groups.js'
import type {
  ProviderValidationIssue,
  VendorConfigField,
  VendorConfigGroup,
  VendorConfigGroupGenerator,
} from '#lib/types.js'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Button, buttonVariants } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import SecretInput from '#lib/components/secret-input.svelte'
import SecretTextarea from '#lib/components/secret-textarea.svelte'
import * as Select from '#lib/components/ui/select/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'
import { Textarea } from '#lib/components/ui/textarea/index.js'

interface Props {
  fields: VendorConfigField[]
  configGroups?: VendorConfigGroup[]
  vendorId?: string
  values?: Record<string, unknown>
  protocol?: string
  configuredSecretFields?: string[]
  satisfiedSecretFields?: string[]
  issues?: ProviderValidationIssue[]
  idPrefix: string
  /** 供应商显示名；只复述「供应商 + label」的插件说明不会显示。 */
  vendorName?: string
  disabled?: boolean
  onChanged?: (fieldKeys: readonly string[]) => void
}

let {
  fields,
  configGroups = [],
  vendorId = '',
  values = $bindable({}),
  protocol = '',
  configuredSecretFields = [],
  satisfiedSecretFields = [],
  issues = [],
  idPrefix,
  vendorName = '',
  disabled = false,
  onChanged,
}: Props = $props()

const queryClient = useQueryClient()
const availableSecretFields = $derived(new Set([...configuredSecretFields, ...satisfiedSecretFields]))
const visibleFields = $derived(visibleProviderConfigFields(fields, values, protocol, availableSecretFields))
const unmatchedIssues = $derived(
  issues.filter((issue) => issue.field && !visibleFields.some((field) => field.key === issue.field)),
)
const groups = $derived(buildProviderConfigFieldGroups(visibleFields, configGroups, vendorId))
const hasAnyGenerator = $derived(groups.some((group) => group.generator !== null))
const platformLlmQuery = createQuery(() => ({ ...platformLlmQueryOptions(), enabled: hasAnyGenerator, retry: false }))
const platformLlmStatus = $derived(platformLlmQuery.isSuccess ? platformLlmQuery.data.status : undefined)
const platformLlmBlocked = $derived(isPlatformLlmBlocked(platformLlmStatus))

let generatorSnapshot = $state.raw<ProviderConfigGroupGeneratorSnapshot>({ generatingGroups: new Set(), errors: {} })

const generatorController = new ProviderConfigGroupGeneratorController({
  api: admin.platformLlm,
  getVendorId: () => vendorId,
  getLocale: () => localeState.current,
  getValues: () => values,
  getGroupFields: (groupId) => groups.find((group) => group.id === groupId)?.fields,
  applyValues: (nextValues, appliedKeys) => {
    values = nextValues
    onChanged?.(appliedKeys)
  },
  onSuccess: (_groupId, _appliedKeys, fallbackApplied) => {
    if (fallbackApplied) toast.warning(m.provider_config_group_generated_fallback())
    else toast.success(m.provider_config_group_generated())
  },
  onSetupError: () => {
    void queryClient.invalidateQueries({ queryKey: platformLlmQueryKey })
  },
  onSnapshot: (snapshot) => {
    generatorSnapshot = snapshot
  },
})

$effect(() => {
  void vendorId
  void idPrefix
  untrack(() => generatorController.reset())
})

$effect(() => {
  const visibleGroupIds = new Set(groups.map((group) => group.id))
  untrack(() => generatorController.syncVisibleGroups(visibleGroupIds))
})

onDestroy(() => generatorController.dispose())

/** 可选说明只进问号；复述 label 的说明没有信息量，直接省略。 */
function fieldHint(field: VendorConfigField): string | undefined {
  if (!field.description) return undefined
  const description = resolvePluginText(field.description, localeState.current)
  const label = resolvePluginText(field.label, localeState.current)
  return restatesLabel(description, label, vendorName) ? undefined : description
}

function generatorHint(generator: VendorConfigGroupGenerator): string | undefined {
  if (!generator.description) return undefined
  const description = resolvePluginText(generator.description, localeState.current).trim()
  if (!description) return undefined
  const label = resolvePluginText(generator.label, localeState.current).trim()
  return restatesLabel(description, label, vendorName) ? undefined : description
}

function fieldIssues(key: string): ProviderValidationIssue[] {
  return issues.filter((issue) => issue.field === key)
}

function fieldValue(field: VendorConfigField): unknown {
  if (Object.prototype.hasOwnProperty.call(values, field.key)) return values[field.key]
  if (field.secret && availableSecretFields.has(field.key)) return undefined
  return field.default_json ?? undefined
}

function stringValue(field: VendorConfigField): string {
  const value = fieldValue(field)
  return typeof value === 'string' || typeof value === 'number' ? String(value) : ''
}

function setValue(field: VendorConfigField, value: unknown): void {
  if (field.group) generatorController.clearError(field.group)
  values = { ...values, [field.key]: value }
  onChanged?.([field.key])
}

function setText(field: VendorConfigField, value: string): void {
  if (field.kind.type === 'int' || field.kind.type === 'decimal') {
    if (value === '') {
      setValue(field, undefined)
      return
    }
    const parsed = Number(value)
    const valid = Number.isFinite(parsed) && (field.kind.type === 'decimal' || Number.isInteger(parsed))
    setValue(field, valid ? parsed : value)
    return
  }
  setValue(field, value)
}
</script>

{#snippet platformLlmSettingsLink()}
  <a
    href={resolve(settingsGroupHref('general', 'platform-llm'))}
    class={buttonVariants({ variant: 'link', size: 'sm', class: 'h-auto p-0' })}>
    {m.provider_config_group_open_platform_llm_settings()}
  </a>
{/snippet}

{#each groups as group (group.id)}
  {@const groupLabel = group.label ? resolvePluginText(group.label, localeState.current) : ''}
  {@const isGenerating = generatorSnapshot.generatingGroups.has(group.id)}
  {@const groupError = generatorSnapshot.errors[group.id]}
  {@const notice = group.generator ? resolveGroupGeneratorNotice(platformLlmStatus, groupError) : null}
  {@const groupTitleId = group.generator && groupLabel ? `${idPrefix}-group-${group.id}-title` : undefined}
  {@const statusNoticeId = notice ? `${idPrefix}-group-${group.id}-generator-status` : undefined}
  {@const fieldDisabled = disabled || isGenerating}
  <Field.Set class={['col-span-full', group.generator && 'gap-3']} aria-labelledby={groupTitleId}>
    {#if group.generator}
      {@const generatorLabel = resolvePluginText(group.generator.label, localeState.current)}
      {@const hint = generatorHint(group.generator)}
      <div class="flex flex-wrap items-center justify-between gap-x-4 gap-y-2">
        {#if groupLabel}
          <span id={groupTitleId} data-slot="field-legend" class="min-w-0 text-[0.875rem] font-semibold">
            {groupLabel}
          </span>
        {/if}
        <div class={['flex max-w-full shrink-0 items-center gap-1.5', !groupLabel && 'ms-auto']}>
          <Button
            type="button"
            variant="outline"
            size="sm"
            data-config-group-generator={group.id}
            onclick={() => void generatorController.generate(group.id)}
            disabled={disabled || isGenerating || platformLlmBlocked}
            aria-busy={isGenerating}
            aria-describedby={statusNoticeId}>
            {#if isGenerating}
              <Spinner data-icon="inline-start" />
            {:else}
              <SparklesIcon data-icon="inline-start" />
            {/if}
            <span class="grid">
              <span class={['col-start-1 row-start-1', isGenerating && 'invisible']}>{generatorLabel}</span>
              {#if isGenerating}
                <span class="col-start-1 row-start-1">{m.provider_config_group_generating()}</span>
              {/if}
            </span>
          </Button>
          {#if hint}
            <Field.Help {hint} />
          {/if}
        </div>
      </div>

      {#if notice?.kind === 'error'}
        <Alert.Root id={statusNoticeId} variant="destructive">
          <Alert.Description class="flex flex-wrap items-baseline gap-x-2 gap-y-1">
            <span>{notice.message}</span>
            {#if notice.needsSettings}
              {@render platformLlmSettingsLink()}
            {/if}
          </Alert.Description>
        </Alert.Root>
      {:else if notice?.kind === 'unavailable'}
        <Alert.Root id={statusNoticeId} variant="warning" role="status">
          <Alert.Description class="flex flex-wrap items-baseline gap-x-2 gap-y-1">
            <span>{m.provider_config_group_generator_unavailable()}</span>
            {@render platformLlmSettingsLink()}
          </Alert.Description>
        </Alert.Root>
      {:else if notice?.kind === 'unset'}
        <div id={statusNoticeId} class="flex flex-wrap items-baseline gap-x-2 gap-y-1 text-sm" role="status">
          <span class="text-muted-foreground">{m.provider_config_group_generator_not_configured()}</span>
          {@render platformLlmSettingsLink()}
        </div>
      {/if}
    {:else if groupLabel}
      <Field.Legend>{groupLabel}</Field.Legend>
    {/if}
    <!-- 短控件最多两列并排，密钥、多行文本与开关卡片独占整行；不足两列的宽度时自然回到单列。 -->
    <Field.Group
      class="grid gap-x-6 gap-y-4 grid-cols-[repeat(auto-fill,minmax(max(min(100%,20rem),calc((100%-1.5rem)/2)),1fr))]">
      {#each group.fields as field (field.key)}
        {@const controlId = `${idPrefix}-${field.key}`}
        {@const currentIssues = fieldIssues(field.key)}
        {@const invalid = currentIssues.length > 0}
        {#if field.kind.type === 'bool' && !field.secret}
          <Field.Field
            orientation="horizontal"
            class="col-span-full justify-between rounded-lg border px-3 py-2"
            data-invalid={invalid || undefined}>
            <div>
              <Field.Label for={controlId} hint={fieldHint(field)}>
                {resolvePluginText(field.label, localeState.current)}
              </Field.Label>
              {#if field.required}<Field.Description>{m.provider_config_required()}</Field.Description>{/if}
            </div>
            <Switch
              id={controlId}
              checked={fieldValue(field) === true}
              disabled={fieldDisabled}
              aria-invalid={invalid || undefined}
              onCheckedChange={(checked: boolean) => setValue(field, checked)} />
            {#each currentIssues as issue, index (`${issue.field}:${issue.code}:${index}`)}
              <Field.Error>{resolvePluginText(issue.message, localeState.current)}</Field.Error>
            {/each}
          </Field.Field>
        {:else}
          <Field.Field
            class={field.secret || (field.kind.type === 'string' && field.kind.multiline) ? 'col-span-full' : undefined}
            data-invalid={invalid || undefined}>
            <Field.Label for={controlId} hint={fieldHint(field)}>
              {resolvePluginText(field.label, localeState.current)}
            </Field.Label>
            {#if field.kind.type === 'bool'}
              <Select.Root
                type="single"
                value={typeof fieldValue(field) === 'boolean' ? String(fieldValue(field)) : ''}
                disabled={fieldDisabled}
                onValueChange={(value: string) => setValue(field, value === 'true')}>
                <Select.Trigger id={controlId} class="w-full" aria-invalid={invalid || undefined}>
                  {typeof fieldValue(field) === 'boolean'
                    ? fieldValue(field) === true
                      ? m.provider_config_enabled_value()
                      : m.provider_config_disabled_value()
                    : availableSecretFields.has(field.key)
                      ? m.provider_config_secret_configured_placeholder()
                      : m.provider_config_choose_value()}
                </Select.Trigger>
                <Select.Content>
                  <Select.Group>
                    <Select.Item value="true">{m.provider_config_enabled_value()}</Select.Item>
                    <Select.Item value="false">{m.provider_config_disabled_value()}</Select.Item>
                  </Select.Group>
                </Select.Content>
              </Select.Root>
            {:else if field.kind.type === 'enum'}
              {@const selectedEnumOption = field.kind.options.find((option) => option.value === stringValue(field))}
              <Select.Root
                type="single"
                value={stringValue(field)}
                disabled={fieldDisabled}
                onValueChange={(value: string) => setValue(field, value)}>
                <Select.Trigger id={controlId} class="w-full" aria-invalid={invalid || undefined}>
                  {field.secret && availableSecretFields.has(field.key) && !stringValue(field)
                    ? m.provider_config_secret_configured_placeholder()
                    : selectedEnumOption
                      ? resolvePluginText(selectedEnumOption.label, localeState.current)
                      : m.provider_config_choose_value()}
                </Select.Trigger>
                <Select.Content>
                  <Select.Group>
                    {#each field.kind.options as option (option.value)}
                      <Select.Item value={option.value}>
                        {resolvePluginText(option.label, localeState.current)}
                      </Select.Item>
                    {/each}
                  </Select.Group>
                </Select.Content>
              </Select.Root>
            {:else if field.kind.type === 'string' && field.kind.multiline && field.secret}
              <SecretTextarea
                id={controlId}
                value={stringValue(field)}
                resetKey={`${idPrefix}:${field.key}`}
                required={field.required && !availableSecretFields.has(field.key)}
                disabled={fieldDisabled}
                maxlength={field.max_length ?? undefined}
                aria-invalid={invalid || undefined}
                autocomplete="off"
                placeholder={availableSecretFields.has(field.key)
                  ? m.provider_config_secret_configured_placeholder()
                  : undefined}
                oninput={(event: Event & { currentTarget: HTMLTextAreaElement }) =>
                  setText(field, event.currentTarget.value)} />
            {:else if field.kind.type === 'string' && field.kind.multiline}
              <Textarea
                id={controlId}
                class="min-h-28 font-technical"
                value={stringValue(field)}
                required={field.required}
                disabled={fieldDisabled}
                maxlength={field.max_length ?? undefined}
                aria-invalid={invalid || undefined}
                oninput={(event: Event & { currentTarget: HTMLTextAreaElement }) =>
                  setText(field, event.currentTarget.value)} />
            {:else if field.secret}
              <SecretInput
                id={controlId}
                class="font-technical"
                value={stringValue(field)}
                resetKey={`${idPrefix}:${field.key}`}
                required={field.required && !availableSecretFields.has(field.key)}
                disabled={fieldDisabled}
                maxlength={field.max_length ?? undefined}
                pattern={field.pattern ?? undefined}
                aria-invalid={invalid || undefined}
                autocomplete="off"
                placeholder={availableSecretFields.has(field.key)
                  ? m.provider_config_secret_configured_placeholder()
                  : undefined}
                oninput={(event: Event & { currentTarget: HTMLInputElement }) =>
                  setText(field, event.currentTarget.value)} />
            {:else}
              <Input
                id={controlId}
                class="font-technical"
                type={field.kind.type === 'int' || field.kind.type === 'decimal' ? 'number' : 'text'}
                value={stringValue(field)}
                required={field.required}
                disabled={fieldDisabled}
                min={field.min ?? undefined}
                max={field.max ?? undefined}
                step={field.kind.type === 'int' ? 1 : field.kind.type === 'decimal' ? 'any' : undefined}
                maxlength={field.max_length ?? undefined}
                pattern={field.pattern ?? undefined}
                aria-invalid={invalid || undefined}
                oninput={(event: Event & { currentTarget: HTMLInputElement }) =>
                  setText(field, event.currentTarget.value)} />
            {/if}
            {#each currentIssues as issue, index (`${issue.field}:${issue.code}:${index}`)}
              <Field.Error>{resolvePluginText(issue.message, localeState.current)}</Field.Error>
            {/each}
          </Field.Field>
        {/if}
      {/each}
    </Field.Group>
  </Field.Set>
{/each}

{#if unmatchedIssues.length > 0}
  <ul class="col-span-full flex list-disc flex-col gap-1 pl-5 text-sm text-destructive">
    {#each unmatchedIssues as issue, index (`${issue.field}:${issue.code}:${index}`)}
      <li>{resolvePluginText(issue.message, localeState.current)}</li>
    {/each}
  </ul>
{/if}
