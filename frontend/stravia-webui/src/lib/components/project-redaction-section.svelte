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
import StatusIndicator from '#lib/components/status-indicator.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Card from '#lib/components/ui/card/index.js'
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

$effect(() => {
  const key = `${projectId}:${JSON.stringify(effective)}`
  if (key === syncedKey) return
  mode = effective.mode
  enabled = effective.effective.enabled
  disabledBuiltin = [...effective.effective.disabled_builtin_rules]
  globalCustomOverrides = { ...effective.effective.global_custom_rule_overrides }
  syncedKey = key
  baseline.reset()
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

<Card.Root>
  <Card.Header>
    <div class="flex flex-wrap items-center justify-between gap-2">
      <div>
        <Card.Title>{m.reversible_redaction_title()}</Card.Title>
        <Card.Description>{m.projects_redaction_description()}</Card.Description>
      </div>
      <div class="flex items-center gap-2">
        <Badge variant={effective.mode === 'override' ? 'default' : 'secondary'}>
          {effective.mode === 'override' ? m.projects_features_mode_override() : m.projects_features_mode_inherit()}
        </Badge>
        <StatusIndicator
          label={effective.effective.enabled ? m.common_enabled_status() : m.common_disabled_status()}
          tone={effective.effective.enabled ? 'healthy' : 'neutral'} />
      </div>
    </div>
  </Card.Header>

  <Card.Content class="space-y-6">
    <!-- Mode & Policy Override -->
    <div class="space-y-4">
      <div class="flex flex-wrap items-center gap-2">
        <Button
          type="button"
          size="sm"
          variant={mode === 'inherit' ? 'default' : 'outline'}
          onclick={() => (mode = 'inherit')}>
          {m.projects_features_mode_inherit()}
        </Button>
        <Button
          type="button"
          size="sm"
          variant={mode === 'override' ? 'default' : 'outline'}
          onclick={() => (mode = 'override')}>
          {m.projects_features_mode_override()}
        </Button>
      </div>

      {#if mode === 'inherit'}
        <p class="text-sm text-muted-foreground">
          {m.projects_features_inherit_summary({
            status:
              (effective.global_enabled ?? effective.effective.enabled)
                ? m.common_enabled_status()
                : m.common_disabled_status(),
          })}
        </p>
      {:else}
        <div class="space-y-5 rounded-md border p-4">
          <div class="flex items-center justify-between gap-4">
            <div class="text-sm font-medium">{m.common_enabled_status()}</div>
            <Switch bind:checked={enabled} />
          </div>

          <!-- Built-in rules -->
          <div class="space-y-2 border-t pt-4">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div>
                <div class="text-sm font-medium">{m.projects_redaction_builtin_rules()}</div>
                <p class="text-xs text-muted-foreground">{m.projects_redaction_builtin_rules_hint()}</p>
              </div>
              <Badge variant="secondary">
                {m.projects_redaction_disabled_count({ count: String(disabledBuiltin.length) })}
              </Badge>
            </div>
            <Input bind:value={builtinSearch} placeholder={m.projects_redaction_builtin_search()} class="max-w-sm" />
            <div class="max-h-56 divide-y overflow-y-auto rounded-md border">
              {#each filteredBuiltinRules as rule (rule.id)}
                {@const isEnabled = !disabledBuiltinSet.has(rule.id)}
                <div class="flex items-center justify-between gap-3 px-3 py-2 text-sm">
                  <div class="min-w-0">
                    <div class="truncate font-medium">{rule.name}</div>
                    <div class="truncate font-mono text-xs text-muted-foreground">{rule.id}</div>
                  </div>
                  <Switch
                    checked={isEnabled}
                    onCheckedChange={(checked: boolean) => toggleBuiltinRule(rule.id, checked)} />
                </div>
              {/each}
            </div>
          </div>

          <!-- Global custom rules overrides -->
          <div class="space-y-2 border-t pt-4">
            <div>
              <div class="text-sm font-medium">{m.projects_redaction_global_custom_rules()}</div>
              <p class="text-xs text-muted-foreground">{m.projects_redaction_global_custom_rules_hint()}</p>
            </div>
            {#if globalCustomRules.length === 0}
              <p class="text-xs text-muted-foreground">{m.projects_redaction_global_custom_rules_empty()}</p>
            {:else}
              <div class="divide-y rounded-md border">
                {#each globalCustomRules as rule (rule.id)}
                  {@const choice = globalRuleChoice(rule.id)}
                  <div class="flex flex-wrap items-center justify-between gap-2 px-3 py-2 text-sm">
                    <div class="min-w-0">
                      <div class="truncate font-medium">{rule.name}</div>
                      <div class="truncate font-mono text-xs text-muted-foreground">{rule.id}</div>
                    </div>
                    <div class="flex items-center gap-1">
                      <Button
                        type="button"
                        size="sm"
                        variant={choice === 'inherit' ? 'default' : 'outline'}
                        onclick={() => setGlobalRuleChoice(rule.id, 'inherit')}>
                        {m.projects_redaction_state_inherit({
                          status: rule.enabled ? m.common_enabled_status() : m.common_disabled_status(),
                        })}
                      </Button>
                      <Button
                        type="button"
                        size="sm"
                        variant={choice === 'on' ? 'default' : 'outline'}
                        onclick={() => setGlobalRuleChoice(rule.id, 'on')}>
                        {m.projects_redaction_state_force_on()}
                      </Button>
                      <Button
                        type="button"
                        size="sm"
                        variant={choice === 'off' ? 'default' : 'outline'}
                        onclick={() => setGlobalRuleChoice(rule.id, 'off')}>
                        {m.projects_redaction_state_force_off()}
                      </Button>
                    </div>
                  </div>
                {/each}
              </div>
            {/if}
          </div>
        </div>
      {/if}

      <div class="flex justify-end">
        <Button type="button" size="sm" disabled={savingOverride} onclick={saveOverride}>
          {#if savingOverride}<Spinner class="mr-1" />{/if}
          {m.common_save()}
        </Button>
      </div>
    </div>

    <!-- Project-internal custom rules -->
    <div class="space-y-3 border-t pt-5">
      <div class="flex flex-wrap items-center justify-between gap-2">
        <div>
          <h4 class="text-sm font-medium">{m.projects_redaction_project_rules_title()}</h4>
          <p class="text-xs text-muted-foreground">{m.projects_redaction_project_rules_description()}</p>
        </div>
        <Button type="button" size="sm" variant="outline" onclick={() => openRuleSheet(null)}>
          <PlusIcon class="mr-1 size-4" />
          {m.projects_redaction_project_rules_add()}
        </Button>
      </div>

      {#if projectCustomRulesQuery.isPending}
        <Spinner />
      {:else if projectCustomRules.length === 0}
        <p class="text-sm text-muted-foreground">{m.projects_redaction_project_rules_empty()}</p>
      {:else}
        <div class="divide-y rounded-md border">
          {#each projectCustomRules as rule (rule.id)}
            <div class="flex flex-wrap items-center justify-between gap-3 px-3 py-2.5 text-sm">
              <div class="min-w-0 flex-1">
                <div class="flex items-center gap-2">
                  <span class="truncate font-medium">{rule.name}</span>
                  <Badge variant="outline">
                    {rule.spec.mode === 'simple'
                      ? m.credential_custom_mode_simple()
                      : m.credential_custom_mode_pattern()}
                  </Badge>
                </div>
                {#if rule.description}
                  <p class="truncate text-xs text-muted-foreground">{rule.description}</p>
                {/if}
                <div class="truncate font-mono text-xs text-muted-foreground">{rule.id}</div>
              </div>
              <div class="flex items-center gap-2">
                <Switch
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
    </div>

    <!-- Dry-run match tester -->
    <div class="space-y-3 border-t pt-5">
      <div>
        <h4 class="text-sm font-medium">{m.projects_redaction_test_title()}</h4>
        <p class="text-xs text-muted-foreground">{m.projects_redaction_test_description()}</p>
      </div>
      <Textarea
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
        <Button type="button" size="sm" variant="secondary" disabled={testing} onclick={runProjectTest}>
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
    </div>
  </Card.Content>
</Card.Root>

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
