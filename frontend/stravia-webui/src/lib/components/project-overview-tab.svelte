<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import ChevronsUpDownIcon from '@lucide/svelte/icons/chevrons-up-down'
import { toast } from 'svelte-sonner'

import { admin, currencyQueryOptions } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { formatLogTime } from '#lib/format.js'
import { effectiveModelDisplayName, logicalModelSecondaryId, sortLogicalModels } from '#lib/logical-model.js'
import { displayCurrency, formatAmount } from '#lib/money.js'
import type { Project, Route } from '#lib/types.js'
import SettingRow from '#lib/components/setting-row.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Command from '#lib/components/ui/command/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import * as Popover from '#lib/components/ui/popover/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'
import { Textarea } from '#lib/components/ui/textarea/index.js'

interface Props {
  project: Project
  models: Route[]
}

let { project, models }: Props = $props()

const queryClient = useQueryClient()
const currencyQuery = createQuery(() => currencyQueryOptions())
const display = $derived(displayCurrency(currencyQuery.data ?? null))

let formName = $state('')
let formDescription = $state('')
let formEnabled = $state(true)
let formRpmLimit = $state<string | number | null>('')
let formSpendLimit = $state('')
let formExpiresAt = $state('')
let formAllowAllModels = $state(true)
let formModelIds = $state<string[]>([])
let syncedProjectId = $state('')
let syncedUpdatedAt = $state('')

let saving = $state(false)
let resettingSpend = $state(false)
let resetConfirmOpen = $state(false)
let modelPickerOpen = $state(false)

const spendLimitIssue = $derived.by(() => {
  const value = String(formSpendLimit ?? '').trim()
  if (!value) return ''
  return /^(?:0|[1-9]\d*)(?:\.\d+)?$/.test(value) && Number(value) > 0 ? '' : m.spend_limit_invalid()
})

const sortedModels = $derived(sortLogicalModels(models))
const allowedModels = $derived(sortedModels.filter((model) => formModelIds.includes(model.id)))
const unallowedModels = $derived(sortedModels.filter((model) => !formModelIds.includes(model.id)))

const spentLabel = $derived(project.spend ? formatAmount(project.spend.spent, display.symbol) : m.spend_not_recorded())
const lastResetLabel = $derived(
  project.spend?.reset_at ? formatLogTime(project.spend.reset_at) : m.spend_never_reset(),
)

function toDateTimeLocal(value: string): string {
  const date = new Date(value)
  if (Number.isNaN(date.valueOf())) return ''
  const offset = date.getTimezoneOffset() * 60_000
  return new Date(date.valueOf() - offset).toISOString().slice(0, 16)
}

$effect(() => {
  if (project.id === syncedProjectId && project.updated_at === syncedUpdatedAt) return
  formName = project.name
  formDescription = project.description
  formEnabled = project.is_enabled
  formRpmLimit = project.rpm_limit ? String(project.rpm_limit) : ''
  formSpendLimit = project.spend_limit == null ? '' : String(project.spend_limit)
  formExpiresAt = project.expires_at ? toDateTimeLocal(project.expires_at) : ''
  formAllowAllModels = project.allow_all_models
  formModelIds = [...project.model_ids]
  syncedProjectId = project.id
  syncedUpdatedAt = project.updated_at
})

function setModelChecked(modelId: string, checked: boolean): void {
  if (checked) {
    if (!formModelIds.includes(modelId)) formModelIds = [...formModelIds, modelId]
    return
  }
  formModelIds = formModelIds.filter((id) => id !== modelId)
}

function setAllowAllModels(checked: boolean): void {
  formAllowAllModels = checked
  if (checked) {
    formModelIds = []
    modelPickerOpen = false
    return
  }
  formModelIds = project.allow_all_models ? models.map((model) => model.id) : [...project.model_ids]
}

async function saveOverview(event: SubmitEvent): Promise<void> {
  event.preventDefault()
  if (saving) return
  if (!formName.trim()) {
    toast.error(m.projects_name_required())
    return
  }
  if (spendLimitIssue) {
    toast.error(spendLimitIssue)
    return
  }
  saving = true
  try {
    const rpmText = String(formRpmLimit ?? '').trim()
    const spendText = String(formSpendLimit ?? '').trim()
    await admin.projects.update(project.id, {
      name: formName.trim(),
      description: formDescription.trim(),
      is_enabled: formEnabled,
      rpm_limit: rpmText ? Number(rpmText) : null,
      spend_limit: spendText || null,
      expires_at: formExpiresAt ? new Date(formExpiresAt).toISOString() : null,
      allow_all_models: formAllowAllModels,
      model_ids: formAllowAllModels ? [] : formModelIds,
    })
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: ['project', project.id] }),
      queryClient.invalidateQueries({ queryKey: ['projects'] }),
    ])
    toast.success(m.projects_saved())
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    saving = false
  }
}

async function resetSpent(): Promise<void> {
  if (resettingSpend) return
  resettingSpend = true
  try {
    await admin.projects.resetSpend(project.id)
    resetConfirmOpen = false
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: ['project', project.id] }),
      queryClient.invalidateQueries({ queryKey: ['projects'] }),
    ])
    toast.success(m.spend_reset_done())
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    resettingSpend = false
  }
}
</script>

<form class="space-y-6" onsubmit={saveOverview}>
  <Field.Group>
    <Field.Field>
      <Field.Label for="project-name">{m.projects_name()}</Field.Label>
      <Input id="project-name" bind:value={formName} required />
    </Field.Field>
    <Field.Field>
      <Field.Label for="project-description">{m.projects_description_label()}</Field.Label>
      <Textarea id="project-description" bind:value={formDescription} rows={3} />
    </Field.Field>
    <Field.Field size="number">
      <Field.Label for="project-rpm">{m.projects_rpm_limit()}</Field.Label>
      <InputGroup.Root>
        <InputGroup.Input
          id="project-rpm"
          bind:value={formRpmLimit}
          min="1"
          step="1"
          type="number"
          placeholder={m.api_key_editor_unlimited()} />
        <InputGroup.Addon align="inline-end">
          <InputGroup.Text class="font-technical text-xs">{m.api_key_editor_rpm_unit()}</InputGroup.Text>
        </InputGroup.Addon>
      </InputGroup.Root>
    </Field.Field>
    <Field.Field data-invalid={spendLimitIssue ? true : undefined}>
      <Field.Label for="project-spend">{m.projects_spend_limit()}</Field.Label>
      <InputGroup.Root>
        <InputGroup.Addon align="inline-start">
          <InputGroup.Text class="font-technical">{display.symbol}</InputGroup.Text>
        </InputGroup.Addon>
        <InputGroup.Input
          id="project-spend"
          bind:value={formSpendLimit}
          inputmode="decimal"
          class="font-technical"
          placeholder={m.api_key_editor_unlimited()}
          autocomplete="off" />
      </InputGroup.Root>
      {#if spendLimitIssue && formSpendLimit.length > 0}
        <Field.FieldError>{spendLimitIssue}</Field.FieldError>
      {/if}
    </Field.Field>
    <Field.Field size="datetime">
      <Field.Label for="project-expires">{m.projects_expires_at()}</Field.Label>
      <Input id="project-expires" type="datetime-local" bind:value={formExpiresAt} />
    </Field.Field>
  </Field.Group>

  <div class="flex flex-col">
    <SettingRow title={m.spend_spent()} value={spentLabel} layout="inline" />
    <SettingRow title={m.spend_last_reset()} value={lastResetLabel} layout="inline" />
    <SettingRow title={m.spend_reset()} layout="inline">
      {#snippet children({ titleId })}
        <Button
          type="button"
          variant="outline"
          size="sm"
          aria-describedby={titleId}
          disabled={resettingSpend}
          onclick={() => (resetConfirmOpen = true)}>
          {#if resettingSpend}<Spinner data-icon="inline-start" />{/if}{m.spend_reset()}
        </Button>
      {/snippet}
    </SettingRow>
    <SettingRow title={m.common_enabled_status()} layout="inline">
      {#snippet children({ titleId })}
        <Switch id="project-enabled" aria-labelledby={titleId} bind:checked={formEnabled} />
      {/snippet}
    </SettingRow>
    <SettingRow
      title={m.projects_allow_all_models()}
      description={m.projects_allow_all_models_help()}
      layout="inline">
      {#snippet children({ titleId, descriptionId })}
        <Switch
          id="project-allow-all-models"
          aria-labelledby={titleId}
          aria-describedby={descriptionId}
          checked={formAllowAllModels}
          onCheckedChange={setAllowAllModels} />
      {/snippet}
    </SettingRow>
    {#if !formAllowAllModels}
      <SettingRow title={m.projects_allowed_models()} layout="stacked" nested>
        <Popover.Root bind:open={modelPickerOpen}>
          <Popover.Trigger>
            {#snippet child({ props })}
              <Button
                {...props}
                id="project-model-picker"
                type="button"
                variant="outline"
                class="w-full min-w-0 justify-between font-normal"
                role="combobox"
                aria-label={m.api_key_editor_select_allowed_models()}
                aria-expanded={modelPickerOpen}>
                <span class="truncate text-left">
                  {m.api_key_editor_allowed_model_count({ count: allowedModels.length })}
                </span>
                <ChevronsUpDownIcon data-icon="inline-end" class="ml-auto opacity-50" />
              </Button>
            {/snippet}
          </Popover.Trigger>
          <Popover.Content align="start" class="w-(--bits-popover-anchor-width) p-0">
            <Command.Root label={m.api_key_editor_select_allowed_models()}>
              <Command.Input
                placeholder={m.api_key_editor_search_models()}
                aria-label={m.api_key_editor_search_models()} />
              <Command.List>
                <Command.Empty forceMount={sortedModels.length === 0}>
                  {m.api_key_editor_no_models_found()}
                </Command.Empty>
                {#if allowedModels.length > 0}
                  <Command.Group heading={m.projects_allowed_models()}>
                    {#each allowedModels as model (model.id)}
                      <Command.Item
                        value={model.id}
                        keywords={[effectiveModelDisplayName(model), model.model_id]}
                        data-checked
                        onSelect={() => setModelChecked(model.id, false)}>
                        <span class="min-w-0 flex-1 truncate">{effectiveModelDisplayName(model)}</span>
                        {#if logicalModelSecondaryId(model)}
                          <span class="truncate font-technical text-xs text-muted-foreground">{model.model_id}</span>
                        {/if}
                      </Command.Item>
                    {/each}
                  </Command.Group>
                {/if}
                {#if allowedModels.length > 0 && unallowedModels.length > 0}
                  <Command.Separator />
                {/if}
                {#if unallowedModels.length > 0}
                  <Command.Group heading={m.api_key_editor_unallowed_models()}>
                    {#each unallowedModels as model (model.id)}
                      <Command.Item
                        value={model.id}
                        keywords={[effectiveModelDisplayName(model), model.model_id]}
                        onSelect={() => setModelChecked(model.id, true)}>
                        <span class="min-w-0 flex-1 truncate">{effectiveModelDisplayName(model)}</span>
                        {#if logicalModelSecondaryId(model)}
                          <span class="truncate font-technical text-xs text-muted-foreground">{model.model_id}</span>
                        {/if}
                      </Command.Item>
                    {/each}
                  </Command.Group>
                {/if}
              </Command.List>
            </Command.Root>
          </Popover.Content>
        </Popover.Root>
      </SettingRow>
    {/if}
  </div>

  {#if project.is_default}
    <p class="text-xs text-muted-foreground">{m.projects_delete_default_protected()}</p>
  {/if}

  <div class="flex justify-end">
    <Button type="submit" disabled={saving}>
      {#if saving}<Spinner data-icon="inline-start" />{/if}{m.common_save()}
    </Button>
  </div>
</form>

<AlertDialog.Root bind:open={resetConfirmOpen}>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>{m.spend_reset_title()}</AlertDialog.Title>
      <AlertDialog.Description>
        {m.projects_spend_reset_confirm({ name: project.name })}
      </AlertDialog.Description>
    </AlertDialog.Header>
    <AlertDialog.Footer>
      <AlertDialog.Cancel onclick={() => (resetConfirmOpen = false)}>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action disabled={resettingSpend} onclick={() => void resetSpent()}>
        {m.spend_reset()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>
