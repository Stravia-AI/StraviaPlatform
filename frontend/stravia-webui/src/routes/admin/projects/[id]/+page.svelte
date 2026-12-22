<script lang="ts">
import SpendFields from '#lib/components/spend-fields.svelte'
import { resetTime, spendChanges, spendDraft } from '#lib/spend.js'
import { createSpendEditor } from '#lib/spend-editor.svelte.js'
import SpendSummary from '#lib/components/spend-summary.svelte'
import * as m from '#lib/paraglide/messages.js'
import * as Alert from '#lib/components/ui/alert/index.js'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import ChevronsUpDownIcon from '@lucide/svelte/icons/chevrons-up-down'
import { toast } from 'svelte-sonner'

import { DraftBaseline, DraftGuard } from '#lib/draft-guard.svelte.js'
import DraftDiscardDialog from '#lib/components/draft-discard-dialog.svelte'
import { admin } from '#lib/admin-client.js'
import { recoverCommittedProject } from '#lib/project-commit.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { effectiveModelDisplayName, logicalModelSecondaryId, sortLogicalModels } from '#lib/logical-model.js'
import { formatAmount } from '#lib/money.js'
import type { Project, ProjectIcon, UpdateProject } from '#lib/types.js'
import SettingRow from '#lib/components/setting-row.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Command from '#lib/components/ui/command/index.js'
import ProjectIconPicker from '#lib/components/project-icon-picker.svelte'
import * as Field from '#lib/components/ui/field/index.js'
import { Textarea } from '#lib/components/ui/textarea/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import * as Popover from '#lib/components/ui/popover/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'
import { untrack } from 'svelte'
import { getProjectStale, getProjectWorkspace } from '#lib/project-workspace.js'
import EditorActions from '#lib/components/editor-actions.svelte'
import PageHeader from '#lib/components/page-header.svelte'
import RoutePage from '#lib/components/route-page.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'

const current = getProjectWorkspace()
const isStale = getProjectStale()
const stale = $derived(isStale())
const project = $derived(current())
const modelsQuery = createQuery(() => ({ queryKey: ['models'], queryFn: admin.models.list, staleTime: 0 }))
const models = $derived(modelsQuery.data ?? [])

const queryClient = useQueryClient()

let initial: Project
let formIcon = $state<ProjectIcon>('orbit')
let readingIcon = $state(false)
let formName = $state('')
let formDescription = $state('')
let formRpmLimit = $state<number | undefined>()
let quota = $state(spendDraft())
let formAllowAllModels = $state(true)
let formModelIds = $state<string[]>([])

let saving = $state(false)
let saveError = $state('')
let resettingSpend = $state(false)
let resetConfirmOpen = $state(false)
let modelPickerOpen = $state(false)

const baseline = new DraftBaseline(() => [
  formIcon,
  formName,
  formDescription,
  formRpmLimit,
  quota,
  formAllowAllModels,
  formModelIds,
])
const guard = new DraftGuard({ dirty: () => baseline.dirty, busy: () => saving || resettingSpend || readingIcon })

const spend = createSpendEditor(
  () => quota,
  () => true,
  () => project,
)
const spendLimitIssue = $derived(spend.issue)

const sortedModels = $derived(sortLogicalModels(models))
const allowedModels = $derived(sortedModels.filter((model) => formModelIds.includes(model.id)))
const unallowedModels = $derived(sortedModels.filter((model) => !formModelIds.includes(model.id)))

const spentLabel = $derived(
  !project.spend ? m.spend_not_recorded() : spend.symbol ? formatAmount(project.spend.spent, spend.symbol) : '—',
)
const lastResetLabel = $derived(
  project.spend?.reset_at ? resetTime(project.spend.reset_at) : m.projects_budget_never_reset(),
)

function reset(project: Project) {
  saveError = ''
  initial = project
  formIcon = project.icon ?? 'orbit'
  formName = project.name
  formDescription = project.description
  formRpmLimit = project.rpm_limit ?? undefined
  quota = spendDraft(project)
  formAllowAllModels = project.allow_all_models
  formModelIds = [...project.model_ids]
  baseline.reset()
}

$effect(() => {
  const latest = project
  if (!stale && untrack(() => !baseline.dirty)) reset(latest)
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
  formModelIds = initial.allow_all_models ? models.map((model) => model.id) : [...initial.model_ids]
}

// 只提交相对打开时快照有变化的字段，避免改名时覆盖其他操作更新的资源范围。
function projectChanges(): UpdateProject {
  const changes: UpdateProject = spendChanges(quota, initial)
  if (formIcon !== (initial.icon ?? 'orbit')) changes.icon = formIcon
  if (formName !== initial.name) changes.name = formName.trim()
  if (formDescription !== initial.description) changes.description = formDescription.trim()
  if ((formRpmLimit ?? null) !== initial.rpm_limit) changes.rpm_limit = formRpmLimit ?? null
  if (
    formAllowAllModels !== initial.allow_all_models ||
    formModelIds.length !== initial.model_ids.length ||
    formModelIds.some((id, i) => id !== initial.model_ids[i])
  ) {
    changes.allow_all_models = formAllowAllModels
    changes.model_ids = formAllowAllModels ? [] : formModelIds
  }
  return changes
}

async function saveProject(event: SubmitEvent): Promise<void> {
  event.preventDefault()
  if (stale || guard.busy || !baseline.dirty) return
  if (!formName.trim()) {
    toast.error(m.projects_name_required())
    return
  }
  if (spendLimitIssue) {
    toast.error(spendLimitIssue)
    return
  }
  const changes = projectChanges()
  if (!Object.keys(changes).length) return
  saveError = ''
  saving = true
  const id = project.id
  try {
    const updated = await admin.projects.update(id, changes)
    reset(updated)
    queryClient.setQueryData(['project', updated.id], updated)
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: ['project-models', updated.id] }),
      queryClient.invalidateQueries({ queryKey: ['projects'] }),
    ])
    toast.success(m.projects_saved())
  } catch (error) {
    const result = await recoverCommittedProject(error, queryClient, { action: 'update', id }, () => {
      baseline.reset()
      toast.warning(m.projects_committed_read_failed())
    })
    if (result === 'uncommitted') saveError = localizeBackendErrorMessage(error)
    else if (result === 'stale') toast.warning(m.projects_refresh_failed())
  } finally {
    saving = false
  }
}

async function resetSpent(): Promise<void> {
  if (stale || guard.busy) return
  resettingSpend = true
  const id = project.id
  try {
    await admin.projects.resetSpend(id)
    resetConfirmOpen = false
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: ['project', project.id] }),
      queryClient.invalidateQueries({ queryKey: ['projects'] }),
    ])
    toast.success(m.projects_budget_reset_done())
  } catch (error) {
    const result = await recoverCommittedProject(error, queryClient, { action: 'reset', id }, () => {
      resetConfirmOpen = false
      toast.warning(m.projects_reset_committed_read_failed())
    })
    if (result === 'uncommitted') toast.error(localizeBackendErrorMessage(error))
    else if (result === 'stale') toast.warning(m.projects_refresh_failed())
  } finally {
    resettingSpend = false
  }
}
</script>

<DraftDiscardDialog {guard} />
<svelte:head><title>{m.projects_edit()} · {project.name} · Stravia</title></svelte:head>
<RoutePage variant="settings" class="@min-[64rem]/shell-content:[--route-column-width:76rem]">
  <PageHeader title={m.projects_edit()} />
  <form class="flex flex-1 flex-col gap-6" onsubmit={saveProject}>
    <fieldset
      disabled={stale || guard.busy}
      class="grid min-w-0 grid-cols-1 items-start gap-6 @min-[64rem]/route-page:grid-cols-[minmax(0,1fr)_minmax(0,44%)] @min-[64rem]/route-page:gap-x-8">
      <div class="flex min-w-0 flex-col gap-6">
        <section class="route-section" aria-labelledby="project-basics">
          <h2 class="route-section-title" id="project-basics">{m.projects_basics()}</h2>
          <Field.Group class="gap-4">
            <div
              class="grid min-w-0 items-start gap-4 @min-[38rem]/field-group:grid-cols-[minmax(0,1.4fr)_minmax(0,1fr)]">
              <ProjectIconPicker bind:value={formIcon} bind:reading={readingIcon} disabled={guard.busy} />
              <Field.Field>
                <Field.Label for="project-name">{m.projects_name()}</Field.Label>
                <Input id="project-name" bind:value={formName} required />
              </Field.Field>
            </div>
            <Field.Field>
              <Field.Label for="project-description">{m.projects_description_label()}</Field.Label>
              <Textarea id="project-description" bind:value={formDescription} rows={2} class="min-h-16" />
            </Field.Field>
          </Field.Group>
        </section>
        <section class="route-section border-t pt-5" aria-labelledby="project-access">
          <h2 class="route-section-title" id="project-access">{m.projects_model_access()}</h2>
          <SettingRow title={m.projects_allow_all_models()} hint={m.projects_allow_all_models_help()} layout="inline">
            {#snippet children({ titleId })}
              <Switch
                id="project-allow-all-models"
                aria-labelledby={titleId}
                disabled={guard.busy || !modelsQuery.isSuccess}
                checked={formAllowAllModels}
                onCheckedChange={setAllowAllModels} />
            {/snippet}
          </SettingRow>
          {#if modelsQuery.isError && !modelsQuery.data}
            <RequestFailure
              message={localizeBackendErrorMessage(modelsQuery.error)}
              retry={() => modelsQuery.refetch()}
              retrying={modelsQuery.isFetching} />
          {:else if modelsQuery.isPending}
            <p role="status">{m.common_loading()}</p>
          {:else if !formAllowAllModels}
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
        </section>
      </div>
      <section
        class="route-section @min-[64rem]/route-page:border-s @min-[64rem]/route-page:ps-6"
        aria-labelledby="project-quotas">
        <h2 class="route-section-title" id="project-quotas">{m.projects_quotas()}</h2>
        <SettingRow title={m.projects_rpm_limit()} labelFor="project-rpm" controlSize="number">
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
        </SettingRow>
        <SpendFields id="project-spend" projectBudget bind:draft={quota} editor={spend} />
        <SettingRow title={m.projects_budget_spent()} value={spentLabel} layout="inline" />
        <SpendSummary source={project} symbol={spend.symbol} projectBudget />
        <SettingRow title={m.projects_budget_last_reset()} value={lastResetLabel} layout="inline" />
        <SettingRow title={m.projects_budget_reset()} layout="inline">
          {#snippet children({ titleId })}
            <Button
              type="button"
              variant="outline"
              size="sm"
              aria-describedby={titleId}
              disabled={guard.busy}
              onclick={() => (resetConfirmOpen = true)}>
              {#if resettingSpend}<Spinner data-icon="inline-start" />{/if}{m.projects_budget_reset_action()}
            </Button>
          {/snippet}
        </SettingRow>
      </section>
    </fieldset>
    {#if stale || saveError}<Alert.Root variant="destructive" role="alert">
        <Alert.Description>{stale ? m.projects_snapshot_stale() : saveError}</Alert.Description>
      </Alert.Root>{/if}
    <EditorActions>
      <Button
        type="button"
        variant="outline"
        disabled={!baseline.dirty || guard.busy}
        onclick={() => guard.request(() => reset(project))}>
        {m.common_cancel()}
      </Button>
      <Button type="submit" disabled={stale || !baseline.dirty || guard.busy || !!spendLimitIssue}>
        {#if saving}<Spinner data-icon="inline-start" />{/if}{m.common_save()}
      </Button>
    </EditorActions>
  </form>
</RoutePage>

<AlertDialog.Root bind:open={resetConfirmOpen} pending={resettingSpend}>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>{m.projects_budget_reset_title()}</AlertDialog.Title>
      <AlertDialog.Description>
        {m.projects_spend_reset_confirm({ name: project.name })}
      </AlertDialog.Description>
    </AlertDialog.Header>
    <AlertDialog.Footer>
      <AlertDialog.Cancel onclick={() => (resetConfirmOpen = false)}>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action disabled={resettingSpend} onclick={() => void resetSpent()}>
        {m.projects_budget_reset_action()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>
