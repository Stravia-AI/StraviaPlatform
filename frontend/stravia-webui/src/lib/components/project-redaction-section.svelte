<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { SvelteMap, SvelteSet } from 'svelte/reactivity'
import { toast } from 'svelte-sonner'
import PencilIcon from '@lucide/svelte/icons/pencil'
import PlusIcon from '@lucide/svelte/icons/plus'
import ScanTextIcon from '@lucide/svelte/icons/scan-text'
import TrashIcon from '@lucide/svelte/icons/trash-2'
import TypeIcon from '@lucide/svelte/icons/case-sensitive'
import RegexIcon from '@lucide/svelte/icons/regex'

import { DraftBaseline, DraftGuard } from '#lib/draft-guard.svelte.js'
import DraftDiscardDialog from '#lib/components/draft-discard-dialog.svelte'
import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { credentialRulesQuery, customCredentialRulesQuery } from '#lib/credential-protection-queries.js'
import {
  customRuleFieldError,
  draftFromRule,
  draftToInput,
  emptyDraft,
  isFieldError,
  type CustomRuleField,
  type CustomRuleFieldError,
} from '#lib/credential-custom-rule.js'
import type {
  CredentialMatch,
  CustomCredentialRule,
  EffectiveReversibleRedactionView,
  FeatureOverrideMode,
} from '#lib/types.js'
import CredentialMatchItem from '#lib/components/credential-match-item.svelte'
import SecretTextarea from '#lib/components/secret-textarea.svelte'
import ProjectFeatureSection from '#lib/components/project-feature-section.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { SegmentedControl } from '#lib/components/ui/segmented-control/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import * as Sheet from '#lib/components/ui/sheet/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'
import * as Tabs from '#lib/components/ui/tabs/index.js'
import { Textarea } from '#lib/components/ui/textarea/index.js'

interface Props {
  projectId: string
  effective: EffectiveReversibleRedactionView
}

let { projectId, effective }: Props = $props()

const queryClient = useQueryClient()

const builtinCatalogQuery = createQuery(() => credentialRulesQuery())
const globalCustomRulesQuery = createQuery(() => customCredentialRulesQuery())
const projectCustomRulesQuery = createQuery(() => ({
  queryKey: ['project-redaction-custom-rules', projectId],
  queryFn: () => admin.projects.redaction.customRules.list(projectId),
  enabled: Boolean(projectId),
}))

const builtinRules = $derived(builtinCatalogQuery.data?.rules ?? [])
const globalCustomRules = $derived(globalCustomRulesQuery.data ?? [])
const projectCustomRules = $derived(projectCustomRulesQuery.data ?? [])

// Override draft state
let syncedKey = $state('')
let mode = $state<FeatureOverrideMode>('inherit')
let enabled = $state(false)
let disabledBuiltin = $state<string[]>([])
let globalCustomOverrides = $state<Record<string, boolean>>({})
let builtinSearch = $state('')
let savingOverride = $state(false)
const baseline = new DraftBaseline(() => [mode, enabled, disabledBuiltin, globalCustomOverrides])

let tab = $state('settings')
function changeTab(next: string): void {
  if (next === tab) return
  guard.request(() => {
    resetOverride()
    tab = next
  })
}

function resetOverride(): void {
  mode = effective.mode
  enabled = effective.effective.enabled
  disabledBuiltin = [...effective.effective.disabled_builtin_rules]
  globalCustomOverrides = { ...effective.effective.global_custom_rule_overrides }
  baseline.reset()
}

$effect(() => {
  const key = `${projectId}:${JSON.stringify(effective)}`
  if (key === syncedKey) return
  syncedKey = key
  resetOverride()
})

const disabledBuiltinSet = $derived(new Set(disabledBuiltin))
const filteredBuiltinRules = $derived.by(() => {
  const q = builtinSearch.trim().toLowerCase()
  if (!q) return builtinRules
  return builtinRules.filter(
    (rule) =>
      rule.id.toLowerCase().includes(q) ||
      rule.name.toLowerCase().includes(q) ||
      rule.description.toLowerCase().includes(q),
  )
})

function toggleBuiltinRule(ruleId: string, nextEnabled: boolean): void {
  const next = new SvelteSet(disabledBuiltin)
  if (nextEnabled) {
    next.delete(ruleId)
  } else {
    next.add(ruleId)
  }
  disabledBuiltin = [...next].sort()
}

type GlobalCustomOverrideChoice = 'inherit' | 'on' | 'off'

function globalRuleChoice(ruleId: string): GlobalCustomOverrideChoice {
  if (!(ruleId in globalCustomOverrides)) return 'inherit'
  return globalCustomOverrides[ruleId] ? 'on' : 'off'
}

function setGlobalRuleChoice(ruleId: string, choice: GlobalCustomOverrideChoice): void {
  const next = { ...globalCustomOverrides }
  if (choice === 'inherit') {
    delete next[ruleId]
  } else {
    next[ruleId] = choice === 'on'
  }
  globalCustomOverrides = next
}

async function saveOverride(): Promise<void> {
  savingOverride = true
  try {
    const hasLoadedGlobalRules = globalCustomRulesQuery.isSuccess
    const validGlobalIds = new Set(globalCustomRules.map((r) => r.id))
    const cleanedGlobalOverrides: Record<string, boolean> = {}
    for (const [id, val] of Object.entries(globalCustomOverrides)) {
      if (!hasLoadedGlobalRules || validGlobalIds.has(id)) {
        cleanedGlobalOverrides[id] = val
      }
    }
    const payload =
      mode === 'inherit'
        ? ({ mode: 'inherit' } as const)
        : ({
            mode: 'override',
            config: {
              enabled,
              disabled_builtin_rules: [...disabledBuiltin].sort(),
              global_custom_rule_overrides: cleanedGlobalOverrides,
            },
          } as const)
    const updated = await admin.projects.features.updateReversibleRedaction(projectId, payload)
    queryClient.setQueryData(['project-effective-config', projectId], updated)
    toast.success(m.projects_redaction_override_saved())
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    savingOverride = false
  }
}

// Project custom rule sheet state
let sheetOpen = $state(false)
let editingRule = $state.raw<CustomCredentialRule | null>(null)
let ruleDraft = $state(emptyDraft())
let ruleFieldError = $state.raw<CustomRuleFieldError | null>(null)
let ruleFormError = $state('')
let ruleSaving = $state(false)
let ruleSession = $state(0)
let deleteTarget = $state.raw<CustomCredentialRule | null>(null)
let ruleDeleting = $state(false)
let togglingRuleId = $state<string | null>(null)

const ruleBaseline = new DraftBaseline(() => ruleDraft)
const guard = new DraftGuard({
  dirty: () => baseline.dirty || (sheetOpen && ruleBaseline.dirty),
  busy: () => savingOverride || ruleSaving || ruleDeleting || togglingRuleId !== null,
})

function openRuleSheet(target: CustomCredentialRule | null): void {
  editingRule = target
  ruleDraft = target ? draftFromRule(target) : emptyDraft()
  ruleBaseline.reset()
  ruleFieldError = null
  ruleFormError = ''
  ruleSession += 1
  sheetOpen = true
}

function errorFor(field: CustomRuleField): string | undefined {
  return ruleFieldError?.field === field ? ruleFieldError.message : undefined
}

async function saveProjectRule(): Promise<void> {
  if (ruleSaving) return
  const input = draftToInput(ruleDraft)
  if (isFieldError(input)) {
    ruleFieldError = input
    return
  }
  ruleSaving = true
  ruleFieldError = null
  ruleFormError = ''
  try {
    if (editingRule) {
      await admin.projects.redaction.customRules.update(projectId, editingRule.id, input)
    } else {
      await admin.projects.redaction.customRules.create(projectId, input)
    }
    await queryClient.invalidateQueries({ queryKey: ['project-redaction-custom-rules', projectId] })
    toast.success(m.credential_custom_saved())
    sheetOpen = false
  } catch (error) {
    ruleFieldError = customRuleFieldError(error)
    if (!ruleFieldError) ruleFormError = localizeBackendErrorMessage(error)
  } finally {
    ruleSaving = false
  }
}

async function toggleProjectRule(rule: CustomCredentialRule, nextEnabled: boolean): Promise<void> {
  togglingRuleId = rule.id
  try {
    await admin.projects.redaction.customRules.update(projectId, rule.id, {
      name: rule.name,
      description: rule.description,
      enabled: nextEnabled,
      spec: rule.spec,
    })
    await queryClient.invalidateQueries({ queryKey: ['project-redaction-custom-rules', projectId] })
    toast.success(m.credential_custom_saved())
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    togglingRuleId = null
  }
}

async function confirmDeleteProjectRule(): Promise<void> {
  if (!deleteTarget || ruleDeleting) return
  ruleDeleting = true
  try {
    await admin.projects.redaction.customRules.delete(projectId, deleteTarget.id)
    await queryClient.invalidateQueries({ queryKey: ['project-redaction-custom-rules', projectId] })
    toast.success(m.credential_custom_deleted())
    deleteTarget = null
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    ruleDeleting = false
  }
}

// Dry-run test state
let testInput = $state('')
let testing = $state(false)
let testRan = $state(false)
let testMatches = $state.raw<CredentialMatch[]>([])
let testError = $state('')
let testTextareaEl = $state<HTMLTextAreaElement | null>(null)

const ruleNames = $derived.by(() => {
  const map = new SvelteMap<string, string>()
  for (const r of builtinRules) map.set(r.id, r.name)
  for (const r of globalCustomRules) map.set(r.id, r.name)
  for (const r of projectCustomRules) map.set(r.id, r.name)
  return map
})

async function runProjectTest(): Promise<void> {
  if (testing) return
  testing = true
  testError = ''
  try {
    const result = await admin.projects.redaction.test(projectId, testInput)
    testMatches = result.matches
    testRan = true
  } catch (error) {
    testError = localizeBackendErrorMessage(error)
  } finally {
    testing = false
  }
}

function selectMatch(match: CredentialMatch): void {
  if (!testTextareaEl) return
  testTextareaEl.focus()
  testTextareaEl.setSelectionRange(match.start, match.end)
}
</script>

<DraftDiscardDialog {guard} />

<!-- 关闭草稿确认框时焦点会回到目标页签，不应再次触发切换。 -->
<Tabs.Root activationMode="manual" bind:value={() => tab, changeTab} class="min-w-0 gap-0">
  <Tabs.List variant="line" aria-label={m.reversible_redaction_title()}>
    <Tabs.Trigger value="settings">{m.projects_redaction_settings()}</Tabs.Trigger>
    <Tabs.Trigger value="rules">{m.projects_redaction_project_rules_title()}</Tabs.Trigger>
    <Tabs.Trigger value="test">{m.credential_protection_test_tab()}</Tabs.Trigger>
  </Tabs.List>
  <Tabs.Content value="settings" class="min-w-0">
    <ProjectFeatureSection
      title={m.reversible_redaction_title()}
      view={effective}
      bind:mode
      bind:enabled
      dirty={baseline.dirty}
      saving={savingOverride}
      save={saveOverride}
      cancel={resetOverride}>
      {#if mode === 'override'}
        <div class="mt-5 flex flex-wrap items-center justify-between gap-3">
          <div class="flex items-center gap-2">
            <h3 class="route-section-title">{m.projects_redaction_builtin_rules()}</h3>
            <Field.Help hint={m.credential_protection_rule_disable_effect()} />
            {#if disabledBuiltin.length}
              <span class="text-xs text-muted-foreground">
                {m.projects_redaction_disabled_count({ count: String(disabledBuiltin.length) })}
              </span>
            {/if}
          </div>
          <Input
            type="search"
            bind:value={builtinSearch}
            aria-label={m.credential_protection_catalog_search()}
            placeholder={m.projects_redaction_builtin_search()}
            class="w-full @lg/feature:w-64" />
        </div>
        {#if builtinCatalogQuery.isError}
          <RequestFailure
            message={m.credential_protection_catalog_failed()}
            retry={() => builtinCatalogQuery.refetch()}
            retrying={builtinCatalogQuery.isFetching} />
        {:else if builtinCatalogQuery.isPending}
          <Spinner class="my-4" />
        {:else if !filteredBuiltinRules.length}
          <p class="py-4 text-sm text-muted-foreground">
            {builtinRules.length
              ? m.credential_protection_catalog_no_results()
              : m.credential_protection_catalog_empty()}
          </p>
        {:else}
          <div class="mt-3 max-h-60 @lg/feature:max-h-80 divide-y overflow-y-auto overscroll-contain border-y pe-2">
            {#each filteredBuiltinRules as rule (rule.id)}
              <div class="flex items-center justify-between gap-3 py-2.5 text-sm">
                <div
                  class="grid min-w-0 flex-1 items-baseline gap-x-3 gap-y-0.5 [overflow-wrap:anywhere] @lg/feature:grid-cols-2">
                  <span>{rule.name}</span>
                  {#if rule.name !== rule.id}
                    <span
                      class="font-technical text-xs text-muted-foreground @lg/feature:block"
                      class:hidden={!builtinSearch.trim()}>
                      {rule.id}
                    </span>
                  {/if}
                </div>
                <Switch
                  aria-label={m.credential_protection_rule_toggle({ name: rule.name })}
                  checked={!disabledBuiltinSet.has(rule.id)}
                  onCheckedChange={(checked: boolean) => toggleBuiltinRule(rule.id, checked)} />
              </div>
            {/each}
          </div>
        {/if}
        <div class="my-5 space-y-3">
          <h3 class="route-section-title">{m.projects_redaction_global_custom_rules()}</h3>
          {#if globalCustomRulesQuery.isError}
            <RequestFailure
              message={localizeBackendErrorMessage(globalCustomRulesQuery.error)}
              retry={() => globalCustomRulesQuery.refetch()}
              retrying={globalCustomRulesQuery.isFetching} />
          {:else if globalCustomRulesQuery.isPending}
            <Spinner />
          {:else if !globalCustomRules.length}
            <p class="text-sm text-muted-foreground">{m.projects_redaction_global_custom_rules_empty()}</p>
          {:else}
            <div class="divide-y border-t">
              {#each globalCustomRules as rule (rule.id)}
                <div class="flex flex-wrap items-center justify-between gap-2 py-3 text-sm">
                  <span class="min-w-0 [overflow-wrap:anywhere]">{rule.name}</span>
                  <SegmentedControl
                    ariaLabel={rule.name}
                    value={globalRuleChoice(rule.id)}
                    options={[
                      {
                        value: 'inherit',
                        label: m.projects_redaction_state_inherit({
                          status: rule.enabled ? m.common_enabled_status() : m.common_disabled_status(),
                        }),
                      },
                      { value: 'on', label: m.projects_redaction_state_force_on() },
                      { value: 'off', label: m.projects_redaction_state_force_off() },
                    ]}
                    onValueChange={(choice: GlobalCustomOverrideChoice) => setGlobalRuleChoice(rule.id, choice)} />
                </div>
              {/each}
            </div>
          {/if}
        </div>
      {/if}
    </ProjectFeatureSection>
  </Tabs.Content>
  <Tabs.Content value="rules" class="flex min-w-0 flex-col gap-3 pt-4">
    <div class="flex justify-end">
      <Button type="button" size="sm" onclick={() => openRuleSheet(null)}>
        <PlusIcon data-icon="inline-start" />
        {m.projects_redaction_project_rules_add()}
      </Button>
    </div>

    {#if projectCustomRulesQuery.isError}
      <RequestFailure
        message={localizeBackendErrorMessage(projectCustomRulesQuery.error)}
        retry={() => projectCustomRulesQuery.refetch()}
        retrying={projectCustomRulesQuery.isFetching} />
    {:else if projectCustomRulesQuery.isPending}
      <Spinner />
    {:else if projectCustomRules.length === 0}
      <p class="text-sm text-muted-foreground">{m.projects_redaction_project_rules_empty()}</p>
    {:else}
      <div class="divide-y border-y">
        {#each projectCustomRules as rule (rule.id)}
          <div class="flex flex-wrap items-center justify-between gap-3 py-2.5 text-sm">
            <div class="min-w-0 flex-1">
              <div class="flex items-center gap-2">
                <span class="truncate font-medium">{rule.name}</span>
                <Badge variant="outline">
                  {rule.spec.mode === 'simple' ? m.credential_custom_mode_simple() : m.credential_custom_mode_pattern()}
                </Badge>
              </div>
              {#if rule.description}
                <p class="truncate text-xs text-muted-foreground">{rule.description}</p>
              {/if}
              <div class="truncate font-mono text-xs text-muted-foreground">{rule.id}</div>
            </div>
            <div class="flex items-center gap-2">
              <Switch
                aria-label={m.credential_protection_rule_toggle({ name: rule.name })}
                checked={rule.enabled}
                disabled={togglingRuleId === rule.id}
                onCheckedChange={(checked: boolean) => void toggleProjectRule(rule, checked)} />
              <Button
                type="button"
                size="icon"
                variant="ghost"
                aria-label={m.credential_custom_edit()}
                onclick={() => openRuleSheet(rule)}>
                <PencilIcon class="size-4" />
              </Button>
              <Button
                type="button"
                size="icon"
                variant="ghost"
                aria-label={m.credential_custom_delete()}
                onclick={() => (deleteTarget = rule)}>
                <TrashIcon class="size-4" />
              </Button>
            </div>
          </div>
        {/each}
      </div>
    {/if}
  </Tabs.Content>
  <Tabs.Content value="test" class="flex min-w-0 flex-col gap-3 pt-4">
    <Textarea
      aria-label={m.credential_protection_tester_input()}
      bind:ref={testTextareaEl}
      bind:value={testInput}
      rows={4}
      placeholder={m.projects_redaction_test_placeholder()}
      spellcheck={false} />
    <div class="flex items-center justify-between gap-2">
      <div class="text-xs text-muted-foreground">
        {#if testRan}
          {testMatches.length > 0
            ? m.projects_redaction_test_matches_count({ count: String(testMatches.length) })
            : m.projects_redaction_test_no_matches()}
        {/if}
      </div>
      <Button type="button" size="sm" disabled={testing || !testInput.trim()} onclick={runProjectTest}>
        {#if testing}<Spinner class="mr-1" />{:else}<ScanTextIcon class="mr-1 size-4" />{/if}
        {m.projects_redaction_test_run()}
      </Button>
    </div>
    {#if testError}
      <Alert.Root variant="destructive">
        <Alert.Description>{testError}</Alert.Description>
      </Alert.Root>
    {/if}
    {#if testMatches.length > 0}
      <ul class="space-y-2">
        {#each testMatches as match, idx (`${match.rule_id}-${match.start}-${idx}`)}
          <CredentialMatchItem {match} {ruleNames} onselect={selectMatch} />
        {/each}
      </ul>
    {/if}
  </Tabs.Content>
</Tabs.Root>

<!-- Project custom rule editor sheet -->
<Sheet.Root bind:open={sheetOpen}>
  <Sheet.Content
    locked={ruleSaving}
    closeLabel={m.common_close()}
    class="gap-0 data-[side=right]:w-full data-[side=right]:sm:max-w-xl">
    <Sheet.Header class="border-b pr-12">
      <Sheet.Title>{editingRule ? m.credential_custom_edit() : m.projects_redaction_project_rules_add()}</Sheet.Title>
    </Sheet.Header>
    <form
      class="flex min-h-0 flex-1 flex-col"
      autocomplete="off"
      onsubmit={(event) => {
        event.preventDefault()
        void saveProjectRule()
      }}>
      <div class="flex-1 overflow-y-auto px-4 py-5">
        <Field.Group>
          <Field.Field orientation="vertical" data-invalid={!!errorFor('name')}>
            <Field.Label for="proj-custom-rule-name">{m.credential_protection_rule_name()}</Field.Label>
            <Input
              id="proj-custom-rule-name"
              bind:value={ruleDraft.name}
              placeholder={m.credential_custom_name_placeholder()}
              disabled={ruleSaving} />
            <Field.Error>{errorFor('name')}</Field.Error>
          </Field.Field>

          <Field.Field orientation="vertical">
            <Field.Label for="proj-custom-rule-desc">{m.credential_custom_description()}</Field.Label>
            <Input id="proj-custom-rule-desc" bind:value={ruleDraft.description} disabled={ruleSaving} />
          </Field.Field>

          <div class="flex items-center justify-between gap-4">
            <div class="text-sm font-medium">{m.common_enabled_status()}</div>
            <Switch bind:checked={ruleDraft.enabled} disabled={ruleSaving} />
          </div>

          <Field.Field orientation="vertical">
            <Field.Label>{m.credential_custom_mode()}</Field.Label>
            <Tabs.Root bind:value={ruleDraft.mode} class="gap-4">
              <Tabs.List>
                <Tabs.Trigger value="simple" disabled={ruleSaving}>
                  <TypeIcon />{m.credential_custom_mode_simple()}
                </Tabs.Trigger>
                <Tabs.Trigger value="pattern" disabled={ruleSaving}>
                  <RegexIcon />{m.credential_custom_mode_pattern()}
                </Tabs.Trigger>
              </Tabs.List>

              <Tabs.Content value="simple" class="flex flex-col gap-4">
                <Field.Field orientation="vertical" data-invalid={!!errorFor('text')}>
                  <Field.Label for="proj-custom-rule-text">{m.credential_custom_text()}</Field.Label>
                  <SecretTextarea
                    id="proj-custom-rule-text"
                    bind:value={ruleDraft.text}
                    resetKey={ruleSession}
                    rows={4}
                    spellcheck={false}
                    autocapitalize="off"
                    disabled={ruleSaving} />
                  <Field.Error>{errorFor('text')}</Field.Error>
                </Field.Field>
              </Tabs.Content>

              <Tabs.Content value="pattern" class="flex flex-col gap-4">
                <Field.Field orientation="vertical" data-invalid={!!errorFor('regex')}>
                  <Field.Label for="proj-custom-rule-regex">{m.credential_protection_rule_expression()}</Field.Label>
                  <Input
                    id="proj-custom-rule-regex"
                    class="font-technical"
                    bind:value={ruleDraft.regex}
                    spellcheck={false}
                    autocapitalize="off"
                    disabled={ruleSaving} />
                  <Field.Error>{errorFor('regex')}</Field.Error>
                </Field.Field>
                <Field.Field orientation="vertical" data-invalid={!!errorFor('secret_group')}>
                  <Field.Label for="proj-custom-rule-group">{m.credential_custom_group()}</Field.Label>
                  <Input
                    id="proj-custom-rule-group"
                    class="font-technical w-28"
                    inputmode="numeric"
                    bind:value={ruleDraft.secretGroup}
                    disabled={ruleSaving} />
                  <Field.Error>{errorFor('secret_group')}</Field.Error>
                </Field.Field>
                <Field.Field orientation="vertical" data-invalid={!!errorFor('keywords')}>
                  <Field.Label for="proj-custom-rule-keywords">{m.credential_protection_keywords()}</Field.Label>
                  <Input
                    id="proj-custom-rule-keywords"
                    bind:value={ruleDraft.keywords}
                    placeholder={m.credential_custom_keywords_placeholder()}
                    disabled={ruleSaving} />
                  <Field.Error>{errorFor('keywords')}</Field.Error>
                </Field.Field>
                <Field.Field orientation="vertical" data-invalid={!!errorFor('min_entropy')}>
                  <Field.Label for="proj-custom-rule-entropy">{m.credential_custom_min_entropy()}</Field.Label>
                  <Input
                    id="proj-custom-rule-entropy"
                    class="font-technical w-28"
                    inputmode="decimal"
                    bind:value={ruleDraft.minEntropy}
                    disabled={ruleSaving} />
                  <Field.Error>{errorFor('min_entropy')}</Field.Error>
                </Field.Field>
              </Tabs.Content>
            </Tabs.Root>
          </Field.Field>

          {#if ruleFormError}
            <Alert.Root variant="destructive">
              <Alert.Description>{ruleFormError}</Alert.Description>
            </Alert.Root>
          {/if}
        </Field.Group>
      </div>
      <Sheet.Footer class="border-t">
        <Button type="button" variant="outline" disabled={ruleSaving} onclick={() => (sheetOpen = false)}>
          {m.common_cancel()}
        </Button>
        <Button type="submit" disabled={ruleSaving}>
          {#if ruleSaving}<Spinner class="mr-1" />{/if}
          {m.common_save()}
        </Button>
      </Sheet.Footer>
    </form>
  </Sheet.Content>
</Sheet.Root>

<AlertDialog.Root open={deleteTarget !== null} onOpenChange={(open) => !open && (deleteTarget = null)}>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>{m.credential_custom_delete_title({ name: deleteTarget?.name ?? '' })}</AlertDialog.Title>
      <AlertDialog.Description>{m.credential_custom_delete_description()}</AlertDialog.Description>
    </AlertDialog.Header>
    <AlertDialog.Footer>
      <AlertDialog.Cancel disabled={ruleDeleting}>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action variant="destructive" disabled={ruleDeleting} onclick={confirmDeleteProjectRule}>
        {#if ruleDeleting}<Spinner class="mr-1" />{/if}
        {m.credential_custom_delete()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>
