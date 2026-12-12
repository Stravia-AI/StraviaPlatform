<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import ChevronsUpDownIcon from '@lucide/svelte/icons/chevrons-up-down'
import { toast } from 'svelte-sonner'

import { DraftBaseline, DraftGuard } from '#lib/draft-guard.svelte.js'
import DraftDiscardDialog from '#lib/components/draft-discard-dialog.svelte'
import { admin, currencyQueryOptions } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { formatLogTime } from '#lib/format.js'
import { effectiveModelDisplayName, logicalModelSecondaryId, sortLogicalModels } from '#lib/logical-model.js'
import { displayCurrency, formatAmount } from '#lib/money.js'
import type { Project } from '#lib/types.js'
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
import { untrack } from 'svelte'
import { getProjectWorkspace } from '#lib/project-workspace.js'
import PageHeader from '#lib/components/page-header.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'

const current = getProjectWorkspace()
const project = $derived(current())
const modelsQuery = createQuery(() => ({ queryKey: ['models'], queryFn: admin.models.list, staleTime: 0 }))
const models = $derived(modelsQuery.data ?? [])

const queryClient = useQueryClient()
const currencyQuery = createQuery(() => currencyQueryOptions())
const display = $derived(displayCurrency(currencyQuery.data ?? null))

let formRpmLimit = $state<number | undefined>()
let formSpendLimit = $state('')
let formExpiresAt = $state('')
let formAllowAllModels = $state(true)
let formModelIds = $state<string[]>([])

let saving = $state(false)
let resettingSpend = $state(false)
let resetConfirmOpen = $state(false)
let modelPickerOpen = $state(false)

const baseline = new DraftBaseline(() => [
  formRpmLimit,
  formSpendLimit,
  formExpiresAt,
  formAllowAllModels,
  formModelIds,
])
const guard = new DraftGuard({ dirty: () => baseline.dirty, busy: () => saving || resettingSpend })

const spendLimitIssue = $derived.by(() => {
  const value = String(formSpendLimit ?? '').trim()
  if (!value) return ''
  return /^(?:0|[1-9]\d*)(?:\.\d+)?$/.test(value) && Number(value) > 0 ? '' : m.spend_limit_invalid()
})

const sortedModels = $derived(sortLogicalModels(models))
const allowedModels = $derived(sortedModels.filter((model) => formModelIds.includes(model.id)))
const unallowedModels = $derived(sortedModels.filter((model) => !formModelIds.includes(model.id)))

const spentLabel = $derived(project.spend ? formatAmount(project.spend.spent, display.symbol) : m.spend_not_recorded())
const lastResetLabel = $derived(project.spend?.reset_at ? formatLogTime(project.spend.reset_at) : m.spend_never_reset())

function toDateTimeLocal(value: string): string {
  const date = new Date(value)
  if (Number.isNaN(date.valueOf())) return ''
  const offset = date.getTimezoneOffset() * 60_000
  return new Date(date.valueOf() - offset).toISOString().slice(0, 16)
}

function reset(project: Project) {
  formRpmLimit = project.rpm_limit ?? undefined
  formSpendLimit = project.spend_limit == null ? '' : String(project.spend_limit)
  formExpiresAt = project.expires_at ? toDateTimeLocal(project.expires_at) : ''
  formAllowAllModels = project.allow_all_models
  formModelIds = [...project.model_ids]
  baseline.reset()
}

$effect(() => {
  const latest = project
  if (untrack(() => !baseline.dirty)) reset(latest)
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

async function saveAllocation(event: SubmitEvent): Promise<void> {
  event.preventDefault()
  if (guard.busy || !baseline.dirty) return
  if (spendLimitIssue) {
    toast.error(spendLimitIssue)
    return
  }
  saving = true
  try {
    const spendText = String(formSpendLimit ?? '').trim()
    const updated = await admin.projects.update(project.id, {
      rpm_limit: formRpmLimit ?? null,
      spend_limit: spendText || null,
      expires_at:
        project.expires_at && formExpiresAt === toDateTimeLocal(project.expires_at)
          ? project.expires_at
          : formExpiresAt
            ? new Date(formExpiresAt).toISOString()
            : null,
      allow_all_models: formAllowAllModels,
      model_ids: formAllowAllModels ? [] : formModelIds,
    })
    reset(updated)
    queryClient.setQueryData(['project', updated.id], updated)
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: ['project-models', updated.id] }),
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
  if (guard.busy) return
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

<DraftDiscardDialog {guard} />
<svelte:head><title>{project.name} · {m.projects_allocate()} · Stravia</title></svelte:head>
<div class="route-page route-page-column">
  <PageHeader title={project.name} description={m.projects_allocate()} />
  {#if modelsQuery.isError && !modelsQuery.data}
    <RequestFailure
      message={localizeBackendErrorMessage(modelsQuery.error)}
      retry={() => modelsQuery.refetch()}
      retrying={modelsQuery.isFetching} />
  {:else if modelsQuery.isPending}
    <p role="status">{m.common_loading()}</p>
  {:else}
    <form class="space-y-6" onsubmit={saveAllocation}>
      <fieldset disabled={guard.busy} class="min-w-0 space-y-6">
        <Field.Group>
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
                disabled={guard.busy}
                onclick={() => (resetConfirmOpen = true)}>
                {#if resettingSpend}<Spinner data-icon="inline-start" />{/if}{m.spend_reset()}
              </Button>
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
                disabled={guard.busy}
                checked={formAllowAllModels}
                onCheckedChange={setAllowAllModels} />
            {/snippet}
          </SettingRow>
          {#if !formAllowAllModels}
            <SettingRow title={m.projects_allowed_models()} layout="stacked" nested>
              {#if formModelIds.length === 0}<p class="text-sm text-muted-foreground">
                  {m.projects_no_models_allowed()}
                </p>{/if}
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
                                <span class="truncate font-technical text-xs text-muted-foreground">
                                  {model.model_id}
                                </span>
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
                                <span class="truncate font-technical text-xs text-muted-foreground">
                                  {model.model_id}
                                </span>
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
      </fieldset>
      <div class="sticky bottom-0 z-20 flex justify-end gap-2 border-t bg-background py-2">
        <Button
          type="button"
          variant="outline"
          disabled={!baseline.dirty || guard.busy}
          onclick={() => guard.request(() => reset(project))}>
          {m.common_cancel()}
        </Button>
        <Button type="submit" disabled={!baseline.dirty || guard.busy}>
          {#if saving}<Spinner data-icon="inline-start" />{/if}{m.common_save()}
        </Button>
      </div>
    </form>
  {/if}
</div>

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
