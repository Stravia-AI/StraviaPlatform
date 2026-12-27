<script lang="ts">
import { isCommitted, refreshSnapshots, snapshotStale, verifyUncertain } from '#lib/resource-writes.js'
import * as m from '#lib/paraglide/messages.js'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { untrack } from 'svelte'
import { SvelteMap, SvelteSet } from 'svelte/reactivity'
import { toast } from 'svelte-sonner'
import PencilIcon from '@lucide/svelte/icons/pencil'
import PlusIcon from '@lucide/svelte/icons/plus'
import ScanTextIcon from '@lucide/svelte/icons/scan-text'
import TrashIcon from '@lucide/svelte/icons/trash-2'

import { DraftBaseline, DraftGuard } from '#lib/draft-guard.svelte.js'
import DraftDiscardDialog from '#lib/components/draft-discard-dialog.svelte'
import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { credentialRulesQuery, customCredentialRulesQuery } from '#lib/credential-protection-queries.js'
import type {
  CredentialMatch,
  CustomCredentialRule,
  CustomCredentialRuleInput,
  EffectiveProjectConfigView,
  EffectiveReversibleRedactionView,
  FeatureOverrideMode,
} from '#lib/types.js'
import CredentialMatchItem from '#lib/components/credential-match-item.svelte'
import CustomRuleSheet from '#lib/components/custom-rule-sheet.svelte'
import CustomRuleDeleteDialog from '#lib/components/custom-rule-delete-dialog.svelte'
import ProjectFeatureSection from '#lib/components/project-feature-section.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { SegmentedControl } from '#lib/components/ui/segmented-control/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'
import * as Tabs from '#lib/components/ui/tabs/index.js'
import { Textarea } from '#lib/components/ui/textarea/index.js'

interface Props {
  projectId: string
  effective: EffectiveReversibleRedactionView
  /** 与其他能力共享项目配置快照；按序提交并同步已发布的快照。 */
  commit: (
    write: () => Promise<EffectiveProjectConfigView>,
    sync: (next: EffectiveProjectConfigView) => void,
    success: string,
  ) => Promise<void>
}

let { projectId, effective, commit }: Props = $props()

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
let mode = $state<FeatureOverrideMode>('inherit')
let enabled = $state(false)
let disabledBuiltin = $state<string[]>([])
let globalCustomOverrides = $state<Record<string, boolean>>({})
let builtinSearch = $state('')
let savingOverride = $state(false)
let overrideError = $state('')
const baseline = new DraftBaseline(() => [mode, enabled, disabledBuiltin, globalCustomOverrides])

function resetOverride(view: EffectiveReversibleRedactionView = effective): void {
  overrideError = ''
  mode = view.mode
  enabled = view.effective.enabled
  disabledBuiltin = [...view.effective.disabled_builtin_rules]
  globalCustomOverrides = { ...view.effective.global_custom_rule_overrides }
  baseline.reset()
}

// ProjectScope 按项目重建。后台刷新同一项目时，不覆盖未保存的覆写。
$effect(() => {
  const view = effective
  if (!untrack(() => baseline.dirty)) resetOverride(view)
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
  if (savingOverride) return
  savingOverride = true
  overrideError = ''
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
    const scope = projectId
    await commit(
      () => admin.projects.features.updateReversibleRedaction(scope, payload),
      (next) => resetOverride(next.reversible_redaction),
      m.projects_redaction_override_saved(),
    )
  } catch (error) {
    overrideError = localizeBackendErrorMessage(error)
  } finally {
    savingOverride = false
  }
}

let customSheet = $state<{ show: (rule: CustomCredentialRule | null) => void }>()
let addRuleButton = $state<HTMLButtonElement | null>(null)
let deleteTarget = $state.raw<CustomCredentialRule | null>(null)
let ruleDeleting = $state(false)
let togglingRule = $state(false)

const guard = new DraftGuard({
  dirty: () => baseline.dirty,
  busy: () => savingOverride || ruleDeleting || togglingRule,
})

const rulesStale = $derived(
  snapshotStale(queryClient, ['project-redaction-custom-rules', projectId], projectCustomRulesQuery),
)
async function writeRule(write: () => Promise<unknown>): Promise<void | 'warned'> {
  if (rulesStale) throw new Error(m.operation_snapshot_stale())
  const scope = projectId
  let committed = false
  try {
    await write()
  } catch (error) {
    if (!isCommitted(error)) {
      await verifyUncertain(queryClient, error, [['project-redaction-custom-rules', scope]])
      throw error
    }
    committed = true
  }
  const result = await refreshSnapshots(queryClient, [['project-redaction-custom-rules', scope]])
  if (result === 'stale' || committed) {
    toast.warning(result === 'stale' ? m.operation_refresh_failed() : m.operation_committed())
    return 'warned'
  }
}

function saveProjectRule(id: string | null, input: CustomCredentialRuleInput) {
  const scope = projectId
  return writeRule(() =>
    id === null
      ? admin.projects.redaction.customRules.create(scope, input)
      : admin.projects.redaction.customRules.update(scope, id, input),
  )
}

async function toggleProjectRule(rule: CustomCredentialRule, nextEnabled: boolean): Promise<void> {
  if (togglingRule) return
  togglingRule = true
  try {
    const outcome = await saveProjectRule(rule.id, {
      name: rule.name,
      description: rule.description,
      enabled: nextEnabled,
      spec: rule.spec,
    })
    if (outcome !== 'warned') toast.success(m.credential_custom_saved())
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    togglingRule = false
  }
}

function deleteProjectRule(id: string) {
  const scope = projectId
  return writeRule(() => admin.projects.redaction.customRules.delete(scope, id))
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

<Tabs.Root activationMode="manual" value="settings" class="min-w-0 gap-0">
  <div class="route-tab-bar">
    <Tabs.List variant="line" class="route-tabs" aria-label={m.reversible_redaction_title()}>
      <Tabs.Trigger value="settings">{m.projects_redaction_settings()}</Tabs.Trigger>
      <Tabs.Trigger value="rules">{m.projects_redaction_project_rules_title()}</Tabs.Trigger>
      <Tabs.Trigger value="test">{m.credential_protection_test_tab()}</Tabs.Trigger>
    </Tabs.List>
  </div>
  <Tabs.Content value="settings" class="content-column @container/feature">
    <ProjectFeatureSection
      title={m.reversible_redaction_title()}
      view={effective}
      bind:mode
      bind:enabled
      dirty={baseline.dirty}
      saving={savingOverride}
      error={overrideError}
      save={saveOverride}
      cancel={() => guard.request(() => resetOverride())}>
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
                  disabled={savingOverride}
                  onCheckedChange={(checked: boolean) => toggleBuiltinRule(rule.id, checked)} />
              </div>
            {/each}
          </div>
        {/if}
        <div class="my-5 flex flex-col gap-3">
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
                    disabled={savingOverride}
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
  <Tabs.Content value="rules" class="content-column flex flex-col gap-3 pt-4">
    <div class="flex justify-end">
      <Button
        disabled={rulesStale}
        bind:ref={addRuleButton}
        type="button"
        size="sm"
        onclick={() => customSheet?.show(null)}>
        <PlusIcon data-icon="inline-start" />
        {m.projects_redaction_project_rules_add()}
      </Button>
    </div>

    {#if projectCustomRulesQuery.isError}
      <RequestFailure
        message={localizeBackendErrorMessage(projectCustomRulesQuery.error)}
        retry={() => projectCustomRulesQuery.refetch()}
        retrying={projectCustomRulesQuery.isFetching} />
    {:else if rulesStale}
      <p role="alert">{m.operation_snapshot_stale()}</p>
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
                disabled={rulesStale || togglingRule}
                onCheckedChange={(checked: boolean) => void toggleProjectRule(rule, checked)} />
              <Button
                type="button"
                size="icon"
                variant="ghost"
                aria-label={m.credential_custom_edit()}
                disabled={rulesStale || togglingRule}
                onclick={() => customSheet?.show(rule)}>
                <PencilIcon />
              </Button>
              <Button
                type="button"
                size="icon"
                variant="ghost"
                aria-label={m.credential_custom_delete()}
                disabled={rulesStale || togglingRule}
                onclick={() => (deleteTarget = rule)}>
                <TrashIcon />
              </Button>
            </div>
          </div>
        {/each}
      </div>
    {/if}
  </Tabs.Content>
  <Tabs.Content value="test" class="content-column flex flex-col gap-3 pt-4">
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

<CustomRuleSheet
  bind:this={customSheet}
  createTitle={m.projects_redaction_project_rules_add()}
  onsave={saveProjectRule} />
<CustomRuleDeleteDialog
  bind:target={deleteTarget}
  bind:pending={ruleDeleting}
  ondelete={deleteProjectRule}
  focusAfterDelete={() => addRuleButton?.focus()} />
