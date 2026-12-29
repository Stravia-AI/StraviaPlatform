<script lang="ts">
import { isCommitted, refreshSnapshots, verifyUncertain, writeOutcome } from '#lib/resource-writes.js'
import DateTimePicker from '#lib/components/date-time-picker.svelte'
import { localDateTime } from '#lib/local-date-time.js'
import SpendFields from '#lib/components/spend-fields.svelte'
import { resetTime, spendChanges, spendDraft } from '#lib/spend.js'
import { createSpendEditor } from '#lib/spend-editor.svelte.js'
import SpendSummary from '#lib/components/spend-summary.svelte'
import * as m from '#lib/paraglide/messages.js'
import * as Alert from '#lib/components/ui/alert/index.js'
import { resolve } from '$app/paths'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import CopyIcon from '@lucide/svelte/icons/copy'
import type { MouseEventHandler } from 'svelte/elements'
import { toast } from 'svelte-sonner'
import { admin, capabilitiesQueryOptions } from '#lib/admin-client.js'
import { untrack } from 'svelte'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { copyText } from '#lib/clipboard.js'
import { DraftBaseline, DraftGuard } from '#lib/draft-guard.svelte.js'

import { formatAmount } from '#lib/money.js'

import type { ApiKey, Project, UpdateApiKey } from '#lib/types.js'
import DraftDiscardDialog from '#lib/components/draft-discard-dialog.svelte'
import ExtensionSlot from '#lib/components/extension-slot.svelte'
import EditorActions from '@dawnroof/ui/components/editor-actions'
import PageHeader from '@dawnroof/ui/components/page-header'
import RoutePage from '@dawnroof/ui/components/route-page'
import SettingRow from '#lib/components/setting-row.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Button, buttonVariants } from '#lib/components/ui/button/index.js'
import SecretInput from '#lib/components/secret-input.svelte'
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import * as Sheet from '#lib/components/ui/sheet/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'
import { DEFAULT_PROJECT_ID } from '#lib/types/project.js'

interface KeyForm {
  key: string
  customKey: boolean
  shared: boolean
  name: string
  projectId: string
  rpmLimit: string
  quota: ReturnType<typeof spendDraft>
  expiresAt: string
  enabled: boolean
  transparentInjectionEnabled: boolean
  historyRecallEnabled: boolean
}

interface Props {
  open?: boolean
  apiKey?: ApiKey
  stale?: boolean
  refreshedKey?: ApiKey
  project?: Project
  initialProjectId?: string
  focusHistoryRecall?: boolean
  presentation?: 'sheet' | 'page'
  onSaved?: () => void | Promise<void>
}

let {
  open = $bindable(false),
  apiKey,
  stale = false,
  refreshedKey,
  project,
  initialProjectId,
  focusHistoryRecall,
  presentation = 'sheet',
  onSaved,
}: Props = $props()

const queryClient = useQueryClient()
const projectsQuery = createQuery(() => ({ queryKey: ['projects'], queryFn: admin.projects.list, enabled: !project }))
const projects = $derived(projectsQuery.data ?? [])
const capabilitiesQuery = createQuery(() => capabilitiesQueryOptions())
const capabilities = $derived(capabilitiesQuery.data?.capabilities ?? [])
// 仅推进已确认写入的基线，后台刷新不能覆盖剩余草稿。
let initial = $state.raw(untrack(() => apiKey))
let createdSecret = $state<string>()
let form = $state(keyForm())
const live = $derived(refreshedKey ?? apiKey)
let counter = $derived(live?.spend)
const savedQuota = $derived({
  spend: counter,
  spend_reset_policy: live?.spend_reset_policy,
  spend_limit: live?.spend_limit,
})
const spend = createSpendEditor(
  () => form.quota,
  () => (presentation === 'page' || open) && !createdSecret,
  () => savedQuota,
)
const changingProject = $derived(initial != null && form.projectId !== initial.project_id)
const historyRecallEnabled = $derived(!changingProject && form.historyRecallEnabled)
const selectedProjectLabel = $derived(
  projects.find((project) => project.id === form.projectId)?.name ??
    (changingProject ? form.projectId : (apiKey?.project_name ?? form.projectId)),
)
let saving = $state(false)
let saveError = $state('')
let resettingSpend = $state(false)
let resetConfirmOpen = $state(false)
let moveConfirmOpen = $state(false)
const secretResetKey = $derived(`${open}:${apiKey?.id ?? 'new'}`)
// 草稿离开保护：创建成功后密钥只读展示，不再是草稿。
const baseline = new DraftBaseline(() => form)
const guard = new DraftGuard({ dirty: () => !createdSecret && baseline.dirty, busy: () => saving })
const spendLimitIssue = $derived(spend.issue)

function keyForm(source: ApiKey | undefined = initial): KeyForm {
  return {
    key: '',
    customKey: false,
    shared: source?.ownership === 'shared',
    name: source?.name ?? '',
    projectId: project?.id ?? source?.project_id ?? initialProjectId ?? DEFAULT_PROJECT_ID,
    rpmLimit: source?.rpm_limit ? String(source.rpm_limit) : '',
    quota: spendDraft(source),
    expiresAt: localDateTime(source?.expires_at),
    enabled: source?.is_enabled ?? true,
    transparentInjectionEnabled: source?.transparent_injection_enabled ?? false,
    historyRecallEnabled: source?.history_recall_enabled ?? false,
  }
}

function setOpen(next: boolean): void {
  if (!next) {
    form = keyForm()
    baseline.reset()
  }
  open = next
}

const copyFormKey: MouseEventHandler<HTMLElement> = ({ currentTarget }) => void copySecret(form.key, currentTarget)
const copyCreatedKey: MouseEventHandler<HTMLElement> = ({ currentTarget }) =>
  void copySecret(createdSecret ?? '', currentTarget)

async function copySecret(secret: string, trigger: HTMLElement): Promise<void> {
  if (!secret) return
  try {
    await copyText(secret, trigger)
    toast.success(m.api_key_editor_api_key_copied())
  } catch {
    toast.error(m.api_key_editor_not_copy_api_key())
  }
}

async function resetSpent(): Promise<void> {
  if (stale || saving || !apiKey || resettingSpend) return
  resettingSpend = true
  try {
    counter = await admin.apiKeys.resetSpend(apiKey.id, project?.id)
    resetConfirmOpen = false
    if ((await refreshSnapshots(queryClient, [['api-keys']])) === 'stale') toast.warning(m.operation_refresh_failed())
    else toast.success(m.spend_reset_done())
  } catch (error) {
    if (!isCommitted(error)) {
      await verifyUncertain(queryClient, error, [['api-keys']])
      return void toast.error(localizeBackendErrorMessage(error))
    }
    resetConfirmOpen = false
    const result = await refreshSnapshots(queryClient, [['api-keys']])
    toast.warning(result === 'stale' ? m.operation_refresh_failed() : m.operation_committed())
  } finally {
    resettingSpend = false
  }
}

const spentLabel = $derived(
  !counter ? m.spend_not_recorded() : spend.symbol ? formatAmount(counter.spent, spend.symbol) : '—',
)
const lastResetLabel = $derived(counter?.reset_at ? resetTime(counter.reset_at) : m.spend_never_reset())

async function saveKey(moveConfirmed = false): Promise<void> {
  if (stale || resettingSpend || saving) return
  saveError = ''
  if (!form.name.trim()) {
    toast.error(m.api_key_editor_api_key_name_required())
    return
  }
  if (form.customKey && !form.key.trim()) {
    toast.error(m.api_key_editor_api_key_required())
    return
  }
  if (spendLimitIssue) {
    toast.error(spendLimitIssue)
    return
  }

  if (changingProject && !moveConfirmed) {
    moveConfirmOpen = true
    return
  }

  saving = true
  let savedExisting = false
  let partial = false
  let committed = false
  const keys = [['api-keys'], ['projects'], ['project']]
  const refresh = () => refreshSnapshots(queryClient, keys)
  try {
    const input = {
      key: initial || form.customKey ? form.key.trim() || undefined : undefined,
      name: form.name.trim(),
      project_id: project?.id ?? form.projectId,
      rpm_limit: form.rpmLimit === '' || form.rpmLimit == null ? null : Number(form.rpmLimit),
      ...spendChanges(form.quota, initial),
      transparent_injection_enabled: form.transparentInjectionEnabled,
      history_recall_enabled: historyRecallEnabled,
      expires_at: form.expiresAt ? new Date(form.expiresAt).toISOString() : undefined,
    }
    if (initial) {
      const apiKey = initial
      const { key, project_id, ...settings } = input
      const changes: UpdateApiKey = { ...settings, is_enabled: form.enabled }
      // Never replay an old binding or grant when editing unrelated fields.
      if (changingProject) delete changes.history_recall_enabled
      if (input.name === apiKey.name) delete changes.name
      if (input.rpm_limit === apiKey.rpm_limit) delete changes.rpm_limit
      if (form.enabled === apiKey.is_enabled) delete changes.is_enabled
      if (input.transparent_injection_enabled === apiKey.transparent_injection_enabled)
        delete changes.transparent_injection_enabled
      if (historyRecallEnabled === apiKey.history_recall_enabled) delete changes.history_recall_enabled
      if (form.expiresAt === localDateTime(apiKey.expires_at)) delete changes.expires_at
      else changes.expires_at = input.expires_at ?? null
      if (Object.keys(changes).length) {
        initial = await admin.apiKeys.update(apiKey.id, changes, project?.id)
        partial = true
      }
      if (changingProject) {
        initial = await admin.apiKeys.rebind(apiKey.id, project_id)
        form.historyRecallEnabled = initial.history_recall_enabled
        partial = true
      }
      moveConfirmOpen = false
      if (key) await admin.apiKeys.rotate(apiKey.id, key, project?.id)
      form.key = ''
      baseline.reset()
      if (presentation === 'sheet') open = false
      savedExisting = true
    } else {
      const created = await admin.apiKeys.create(form.shared ? { ...input, ownership: 'shared' } : input, project?.id)
      createdSecret = created.key
      baseline.reset()
    }
  } catch (error) {
    if (isCommitted(error)) {
      moveConfirmOpen = false
      committed = true
      form.key = ''
      baseline.reset()
      open = false
      savedExisting = !!apiKey
    } else {
      saveError = localizeBackendErrorMessage(error)
      if (partial) {
        moveConfirmOpen = false
        saveError = m.operation_partial() + ' ' + saveError
      }
      if (writeOutcome(error) === 'unknown') await verifyUncertain(queryClient, error, keys)
      else if (partial && (await refresh()) === 'stale') toast.warning(m.operation_refresh_failed())
      return
    }
  } finally {
    if (committed || savedExisting || createdSecret) {
      const result = await refresh()
      if (result === 'stale') toast.warning(m.operation_refresh_failed())
      else if (committed) toast.warning(m.operation_committed())
      else
        toast.success(
          savedExisting
            ? m.api_key_editor_api_key_saved()
            : m.api_key_editor_api_key_created_copy_now_not_shown_again(),
        )
    }
    saving = false
  }
  // 解除保存锁之后再离开：保存中守卫会拦截路由跳转；基线已重置，此时跳转不再算作丢弃草稿。
  if (savedExisting) await onSaved?.()
}
</script>

{#snippet keyFields()}
  <div
    class="grid min-w-0 grid-cols-1 items-start gap-6 @min-[64rem]/key-editor:grid-cols-[minmax(0,3fr)_minmax(0,2fr)] @min-[64rem]/key-editor:gap-8">
    <section class="route-section" aria-labelledby="key-basics">
      <h2 class="route-section-title" id="key-basics">{m.projects_basics()}</h2>
      <Field.Group class="gap-4">
        <Field.Field orientation="responsive">
          <Field.Label for="api-key-name">{m.common_name()}</Field.Label>
          <Input id="api-key-name" bind:value={form.name} required />
        </Field.Field>
        {#if !project}
          <Field.Field>
            <Field.Label for="api-key-project" hint={m.api_key_editor_project_hint()}>
              {m.api_key_editor_project()}
            </Field.Label>
            <Select.Root
              type="single"
              value={form.projectId}
              onValueChange={(value: string) => {
                if (value) form.projectId = value
              }}>
              <Select.Trigger id="api-key-project" class="w-full">
                <span class="truncate">{selectedProjectLabel}</span>
              </Select.Trigger>
              <Select.Content>
                {#each projects as project (project.id)}
                  <Select.Item value={project.id} label={project.name}>
                    <span>{project.name}</span>
                    {#if project.is_default}
                      <span class="ms-2 text-xs text-muted-foreground">({m.projects_default_badge()})</span>
                    {/if}
                  </Select.Item>
                {/each}
              </Select.Content>
            </Select.Root>
            {#if changingProject}
              <Field.Description role="status" id="api-key-history-reset">
                {m.api_key_editor_history_recall_reset()}
              </Field.Description>
            {/if}
          </Field.Field>
        {/if}
        {#if apiKey}
          <SettingRow
            title={form.shared ? m.api_key_ownership_shared() : m.api_key_ownership_personal()}
            description={m.api_key_ownership_fixed()}
            layout="inline"
            class="py-0" />
        {:else}
          <SettingRow
            title={m.api_key_ownership_shared()}
            description={m.api_key_ownership_hint()}
            layout="inline"
            class="py-0">
            {#snippet children({ titleId, descriptionId })}
              <Switch aria-labelledby={titleId} aria-describedby={descriptionId} bind:checked={form.shared} />
            {/snippet}
          </SettingRow>
          <SettingRow
            title={m.api_key_editor_custom_api_key()}
            hint={m.api_key_editor_custom_api_key_help()}
            layout="inline"
            class="py-0">
            {#snippet children({ titleId })}
              <Switch id="api-key-custom" aria-labelledby={titleId} bind:checked={form.customKey} />
            {/snippet}
          </SettingRow>
        {/if}
        {#if apiKey || form.customKey}
          <Field.Field class="motion-safe:animate-in motion-safe:fade-in motion-safe:duration-150">
            <Field.Label for="api-key-secret" hint={m.api_key_editor_api_key_help()}>
              {m.api_key_editor_api_key()}
            </Field.Label>
            <div class="w-full min-w-0">
              <SecretInput
                id="api-key-secret"
                class="font-technical"
                bind:value={form.key}
                resetKey={secretResetKey}
                showLabel={m.api_key_editor_show_api_key()}
                hideLabel={m.api_key_editor_hide_api_key()}
                autocomplete="off"
                required={!apiKey}>
                {#snippet actions()}
                  <InputGroup.Button type="button" onclick={copyFormKey} disabled={!form.key}>
                    <CopyIcon data-icon="inline-start" />{m.common_copy()}
                  </InputGroup.Button>
                {/snippet}
              </SecretInput>
            </div>
          </Field.Field>
        {/if}
      </Field.Group>
      <div class="mt-3 flex min-w-0 flex-col border-t">
        {#if apiKey}
          <SettingRow title={m.common_enabled_status()} layout="inline">
            {#snippet children({ titleId })}
              <Switch id="api-key-enabled" aria-labelledby={titleId} bind:checked={form.enabled} />
            {/snippet}
          </SettingRow>
        {/if}
        <SettingRow
          title={m.api_key_editor_transparent_injection()}
          description={m.api_key_editor_transparent_injection_help()}
          layout="inline">
          {#snippet children({ titleId, descriptionId })}
            <Switch
              id="api-key-transparent-injection"
              aria-labelledby={titleId}
              aria-describedby={descriptionId}
              bind:checked={form.transparentInjectionEnabled} />
          {/snippet}
        </SettingRow>
        <SettingRow
          title={m.api_key_editor_history_recall()}
          description={m.api_key_editor_history_recall_risk()}
          hint={m.api_key_editor_history_recall_help()}
          layout="inline">
          {#snippet children({ titleId, descriptionId })}
            <Switch
              id="api-key-history-recall"
              aria-labelledby={titleId}
              aria-describedby={changingProject ? 'api-key-history-reset' : descriptionId}
              checked={historyRecallEnabled}
              disabled={changingProject}
              onCheckedChange={(checked: boolean) => (form.historyRecallEnabled = checked)} />
          {/snippet}
        </SettingRow>
      </div>
    </section>
    <section
      class="route-section border-t pt-5 @min-[64rem]/key-editor:border-s @min-[64rem]/key-editor:border-t-0 @min-[64rem]/key-editor:pt-0 @min-[64rem]/key-editor:ps-6"
      aria-labelledby="key-quotas">
      <h2 class="route-section-title" id="key-quotas">{m.api_key_editor_quotas()}</h2>
      <Field.Group class="gap-4">
        <Field.Field size="number">
          <Field.Label for="api-key-rpm-limit" hint={m.api_key_editor_rpm_limit_help()}>
            {m.api_key_editor_requests_per_minute()}
          </Field.Label>
          <InputGroup.Root>
            <InputGroup.Input
              id="api-key-rpm-limit"
              bind:value={form.rpmLimit}
              min="1"
              step="1"
              type="number"
              placeholder={m.api_key_editor_unlimited()} />
            <InputGroup.Addon align="inline-end">
              <InputGroup.Text class="font-technical text-xs">{m.api_key_editor_rpm_unit()}</InputGroup.Text>
            </InputGroup.Addon>
          </InputGroup.Root>
        </Field.Field>
        <SpendFields id="api-key-spend-limit" bind:draft={form.quota} editor={spend} />
        <Field.Field size="datetime">
          <Field.Label for="api-key-expires" hint={m.api_key_editor_never_expires_placeholder()}>
            {m.api_key_editor_expires()}
          </Field.Label>
          <DateTimePicker id="api-key-expires" bind:value={form.expiresAt} />
        </Field.Field>
      </Field.Group>
      {#if apiKey}
        <div class="mt-4 flex min-w-0 flex-col border-t">
          <SettingRow title={m.spend_spent()} value={spentLabel} layout="inline" />
          <SpendSummary source={savedQuota} symbol={spend.symbol} />
          <SettingRow title={m.spend_last_reset()} value={lastResetLabel} layout="inline" />
          <SettingRow title={m.spend_reset()} layout="inline">
            {#snippet children({ titleId })}
              <Button
                type="button"
                variant="outline"
                size="sm"
                aria-describedby={titleId}
                disabled={stale || resettingSpend}
                onclick={() => (resetConfirmOpen = true)}>
                {#if resettingSpend}<Spinner data-icon="inline-start" />{/if}{m.spend_reset()}
              </Button>
            {/snippet}
          </SettingRow>
        </div>
      {/if}
    </section>
  </div>
{/snippet}

{#snippet toolPolicySlot()}
  <ExtensionSlot
    slot="api-key:tool-policies"
    {capabilities}
    props={{
      apiKeyId: apiKey?.id ?? null,
      transparentInjectionEnabled: form.transparentInjectionEnabled,
      capabilities,
    }} />
{/snippet}

{#snippet saveFailure()}
  {#if stale || saveError}
    <Alert.Root variant="destructive" role="alert">
      <Alert.Description>{stale ? m.operation_snapshot_stale() : saveError}</Alert.Description>
    </Alert.Root>
  {/if}
{/snippet}

{#snippet editorForm(pageMode: boolean)}
  <form
    class={pageMode ? 'flex min-w-0 flex-1 flex-col gap-6' : 'route-overlay-form'}
    onsubmit={(event) => {
      event.preventDefault()
      void saveKey()
    }}>
    {#if pageMode}
      <!-- 保存中整组字段只读：fieldset[disabled] 同时锁定输入框、开关与选择器。 -->
      <fieldset class="@container/key-editor m-0 min-w-0 border-0 p-0" disabled={saving}>
        {@render keyFields()}
      </fieldset>
      {@render toolPolicySlot()}
      {#if !moveConfirmOpen}{@render saveFailure()}{/if}
      <EditorActions>
        <Button href={resolve('admin/api-keys')} variant="outline" disabled={saving}>{m.common_cancel()}</Button>

        <Button type="submit" disabled={stale || resettingSpend || saving || !!spendLimitIssue}>
          {#if saving}<Spinner data-icon="inline-start" />{/if}{m.api_key_editor_save_api_key()}
        </Button>
      </EditorActions>
    {:else}
      <div class="route-overlay-body">
        <fieldset class="@container/key-editor m-0 min-w-0 border-0 p-0" disabled={saving}>
          {@render keyFields()}
        </fieldset>
        {@render toolPolicySlot()}
        {#if !moveConfirmOpen}{@render saveFailure()}{/if}
      </div>
      <Sheet.Footer>
        <Button type="button" variant="outline" disabled={saving} onclick={() => guard.request(() => setOpen(false))}>
          {m.common_cancel()}
        </Button><Button type="submit" disabled={stale || resettingSpend || saving || !!spendLimitIssue}>
          {#if saving}<Spinner data-icon="inline-start" />{/if}{m.api_key_editor_save_api_key()}
        </Button>
      </Sheet.Footer>
    {/if}
  </form>
{/snippet}

{#if presentation === 'page'}
  <RoutePage variant="settings" class="@min-[64rem]/shell-content:[--route-column-width:76rem]">
    <PageHeader title={apiKey?.name.trim() || apiKey?.id || m.api_key_editor_edit_api_key()} />
    {@render editorForm(true)}
  </RoutePage>
{:else}
  <Sheet.Root bind:open={() => open, guard.openChange(setOpen)}>
    <Sheet.Content
      side="right"
      locked={guard.busy}
      onOpenAutoFocus={(event: Event) => {
        if (!focusHistoryRecall || !apiKey) return
        event.preventDefault()
        document.getElementById('api-key-history-recall')?.focus()
      }}
      closeLabel={m.api_key_editor_close_api_key_editor()}>
      <Sheet.Header class="border-b">
        <Sheet.Title>{apiKey ? m.api_key_editor_edit_api_key() : m.common_create_api_key()}</Sheet.Title>
        {#if project}<Sheet.Description class="truncate">{project.name}</Sheet.Description>{/if}
      </Sheet.Header>

      {#if createdSecret}
        <div class="route-overlay-body">
          <Field.Group>
            <Field.Field>
              <Field.Label for="created-api-key">{m.api_key_editor_copy_api_key_now()}</Field.Label>
              <SecretInput
                id="created-api-key"
                class="font-technical"
                value={createdSecret}
                resetKey={secretResetKey}
                showLabel={m.api_key_editor_show_api_key()}
                hideLabel={m.api_key_editor_hide_api_key()}
                readonly>
                {#snippet actions()}
                  <InputGroup.Button type="button" onclick={copyCreatedKey}>
                    <CopyIcon data-icon="inline-start" />{m.common_copy()}
                  </InputGroup.Button>
                {/snippet}
              </SecretInput>
              <Field.Description>{m.api_key_editor_api_key_manage_later()}</Field.Description>
            </Field.Field>
          </Field.Group>
        </div>
        <Sheet.Footer>
          <Sheet.Close class={buttonVariants({ variant: 'default' })}>{m.api_key_editor_done()}</Sheet.Close>
        </Sheet.Footer>
      {:else}
        {@render editorForm(false)}
      {/if}
    </Sheet.Content>
  </Sheet.Root>
{/if}

<AlertDialog.Root bind:open={moveConfirmOpen} pending={saving}>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>{m.api_key_editor_move_title()}</AlertDialog.Title>
      <AlertDialog.Description class="wrap-anywhere">
        {#if apiKey}
          {m.api_key_editor_move_impact({
            name: apiKey.name || apiKey.id,
            source:
              projects.find((item) => item.id === apiKey.project_id)?.name ?? apiKey.project_name ?? apiKey.project_id,
            target: selectedProjectLabel,
          })}
        {/if}
      </AlertDialog.Description>
    </AlertDialog.Header>
    {@render saveFailure()}
    <AlertDialog.Footer>
      <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action disabled={stale} onclick={() => void saveKey(true)}>
        {m.api_key_editor_move()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>

<AlertDialog.Root bind:open={resetConfirmOpen} pending={resettingSpend}>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>{m.spend_reset_title()}</AlertDialog.Title>
      <AlertDialog.Description>
        {m.spend_reset_confirm({ name: apiKey?.name.trim() || apiKey?.id || '' })}
      </AlertDialog.Description>
    </AlertDialog.Header>
    <AlertDialog.Footer>
      <AlertDialog.Cancel onclick={() => (resetConfirmOpen = false)}>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action disabled={stale || resettingSpend} onclick={() => void resetSpent()}>
        {m.spend_reset()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>

<DraftDiscardDialog {guard} />
