<script lang="ts">
import type { RedactionRule } from '#lib/generated/admin/types.gen.js'
import * as m from '#lib/paraglide/messages.js'
import { toast } from 'svelte-sonner'
import TypeIcon from '@lucide/svelte/icons/case-sensitive'
import RegexIcon from '@lucide/svelte/icons/regex'
import TrashIcon from '@lucide/svelte/icons/trash-2'

import { redactionError } from '#lib/backend-error.js'
import {
  customRuleFieldError,
  draftFromRule,
  draftToInput,
  emptyDraft,
  isFieldError,
  type CustomRuleField,
  type CustomRuleFieldError,
} from '#lib/credential-custom-rule.js'
import type { CustomCredentialRule, CustomCredentialRuleInput } from '#lib/types.js'
import CustomRuleDeleteDialog from '#lib/components/custom-rule-delete-dialog.svelte'
import FormSheet from '#lib/components/form-sheet.svelte'
import SecretTextarea from '#lib/components/secret-textarea.svelte'
import * as Accordion from '#lib/components/ui/accordion/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'
import * as Tabs from '#lib/components/ui/tabs/index.js'

type Rule = RedactionRule | CustomCredentialRule
interface Props {
  createTitle: string
  /** 按调用方所在范围写入并刷新规则；新建时 id 为 null，失败时抛出原始后端错误。 */
  onsave: (id: string | null, input: CustomCredentialRuleInput) => Promise<void | 'warned'>
  /** 仅全局规则从编辑器发起删除，项目规则从列表操作。 */
  ondelete?: (id: string) => Promise<void | 'warned'>
  locked?: (id: string) => boolean
  focusAfterDelete?: () => void
}

let { createTitle, onsave, ondelete, locked, focusAfterDelete }: Props = $props()
const id = $props.id()

let open = $state(false)
let rule = $state.raw<Rule | null>(null)
let draft = $state(emptyDraft())
let fieldError = $state.raw<CustomRuleFieldError | null>(null)
let formError = $state('')
let saving = $state(false)
let deleteTarget = $state.raw<Rule | null>(null)
let deleting = $state(false)
let advanced = $state('')
// 每次打开都重新遮蔽敏感文本。
let session = $state(0)
const busy = $derived(saving || deleting)
const verifying = $derived(locked?.(rule?.id ?? 'create') ?? false)

/** 传入规则进入编辑；传 null 新建。草稿在打开时一次性建立，关闭后丢弃。 */
export function show(target: Rule | null): void {
  if (busy) return
  deleteTarget = null
  rule = target
  draft = !target
    ? emptyDraft()
    : 'spec' in target
      ? draftFromRule(target)
      : {
          ...emptyDraft(),
          name: target.name,
          description: target.description,
          enabled: target.enabled,
          mode: target.mode,
        }
  advanced = draft.minEntropy ? 'advanced' : ''
  fieldError = null
  formError = ''
  session += 1
  open = true
}

function control(field: CustomRuleField) {
  const invalid = fieldError?.field === field
  return {
    id: `${id}-${field}`,
    disabled: busy,
    autocomplete: 'off' as const,
    'aria-invalid': invalid,
    'aria-describedby': invalid ? `${id}-${field}-error` : undefined,
  }
}

function showInvalid(error: CustomRuleFieldError): void {
  fieldError = error
  if (error.field === 'min_entropy') advanced = 'advanced'
}

async function save(): Promise<void> {
  if (busy) return
  formError = ''
  const input = draftToInput(draft)
  if (isFieldError(input)) return showInvalid(input)
  saving = true
  fieldError = null
  try {
    const outcome = await onsave(rule?.id ?? null, input)
    if (outcome !== 'warned') toast.success(m.credential_custom_saved())
    open = false
  } catch (error) {
    const invalid = customRuleFieldError(error)
    if (invalid) return showInvalid(invalid)
    formError = redactionError(error)
  } finally {
    saving = false
  }
}
</script>

{#snippet errorFor(field: CustomRuleField)}
  {#if fieldError?.field === field}
    <Field.Error id="{id}-{field}-error">{fieldError.message}</Field.Error>
  {/if}
{/snippet}

<FormSheet
  bind:open
  width="36rem"
  title={rule ? m.credential_custom_edit() : createTitle}
  submitLabel={rule ? m.credential_custom_save() : m.credential_custom_create()}
  description={rule && 'mode' in rule ? m.credential_custom_keep_definition() : undefined}
  draft={() => draft}
  saving={busy}
  submitDisabled={verifying}
  error={formError}
  onsubmit={save}>
  <Field.Group>
    <Field.Field data-invalid={fieldError?.field === 'name'} data-disabled={busy}>
      <Field.Label for="{id}-name">{m.credential_protection_rule_name()}</Field.Label>
      <Input {...control('name')} bind:value={draft.name} placeholder={m.credential_custom_name_placeholder()} />
      {@render errorFor('name')}
    </Field.Field>

    <Field.Field data-disabled={busy}>
      <Field.Label id="{id}-mode" hint={draft.mode === 'simple' ? m.credential_custom_mode_simple_help() : undefined}>
        {m.credential_custom_mode()}
      </Field.Label>
      <Tabs.Root bind:value={draft.mode} class="gap-4">
        <Tabs.List aria-labelledby="{id}-mode">
          <Tabs.Trigger value="simple" disabled={busy}>
            <TypeIcon />{m.credential_custom_mode_simple()}
          </Tabs.Trigger>
          <Tabs.Trigger value="pattern" disabled={busy}>
            <RegexIcon />{m.credential_custom_mode_pattern()}
          </Tabs.Trigger>
        </Tabs.List>
        <Tabs.Content value="simple">
          <Field.Field data-invalid={fieldError?.field === 'text'} data-disabled={busy}>
            <Field.Label for="{id}-text" hint={m.credential_custom_text_help()}>
              {m.credential_custom_text()}
            </Field.Label>
            <SecretTextarea
              {...control('text')}
              bind:value={draft.text}
              resetKey={session}
              rows={4}
              spellcheck={false}
              autocapitalize="off" />
            {@render errorFor('text')}
          </Field.Field>
        </Tabs.Content>
        <Tabs.Content value="pattern" class="flex flex-col gap-4">
          <Field.Field data-invalid={fieldError?.field === 'regex'} data-disabled={busy}>
            <Field.Label for="{id}-regex" hint={m.credential_custom_regex_help()}>
              {m.credential_protection_rule_expression()}
            </Field.Label>
            <Input
              {...control('regex')}
              class="font-technical"
              bind:value={draft.regex}
              spellcheck={false}
              autocapitalize="off" />
            {@render errorFor('regex')}
          </Field.Field>
          <Field.Field data-invalid={fieldError?.field === 'secret_group'} data-disabled={busy}>
            <Field.Label for="{id}-secret_group" hint={m.credential_custom_group_help()}>
              {m.credential_custom_group()}
            </Field.Label>
            <Input
              {...control('secret_group')}
              class="font-technical w-28"
              inputmode="numeric"
              bind:value={draft.secretGroup} />
            {@render errorFor('secret_group')}
          </Field.Field>
          <Field.Field data-invalid={fieldError?.field === 'keywords'} data-disabled={busy}>
            <Field.Label for="{id}-keywords" hint={m.credential_custom_keywords_help()}>
              {m.credential_protection_keywords()}
            </Field.Label>
            <Input
              {...control('keywords')}
              class="font-technical"
              bind:value={draft.keywords}
              placeholder={m.credential_custom_keywords_placeholder()}
              spellcheck={false}
              autocapitalize="off" />
            {@render errorFor('keywords')}
          </Field.Field>
          <Accordion.Root type="single" bind:value={advanced} disabled={busy}>
            <Accordion.Item value="advanced">
              <Accordion.Trigger>{m.common_advanced()}</Accordion.Trigger>
              <Accordion.Content>
                <Field.Field data-invalid={fieldError?.field === 'min_entropy'} data-disabled={busy}>
                  <Field.Label for="{id}-min_entropy" hint={m.credential_custom_min_entropy_help()}>
                    {m.credential_custom_min_entropy()}
                  </Field.Label>
                  <Input
                    {...control('min_entropy')}
                    class="font-technical w-28"
                    inputmode="decimal"
                    bind:value={draft.minEntropy} />
                  {@render errorFor('min_entropy')}
                </Field.Field>
              </Accordion.Content>
            </Accordion.Item>
          </Accordion.Root>
        </Tabs.Content>
      </Tabs.Root>
    </Field.Field>

    <Field.Field data-invalid={fieldError?.field === 'description'} data-disabled={busy}>
      <Field.Label for="{id}-description" hint={m.credential_custom_description_help()}>
        {m.credential_custom_description()}
      </Field.Label>
      <Input {...control('description')} bind:value={draft.description} />
      {@render errorFor('description')}
    </Field.Field>
    <Field.Field orientation="horizontal" data-disabled={busy}>
      <Field.Content>
        <Field.Label for="{id}-enabled">{m.credential_custom_enabled()}</Field.Label>
        <Field.Description id="{id}-enabled-help">{m.credential_custom_enabled_help()}</Field.Description>
      </Field.Content>
      <Switch id="{id}-enabled" bind:checked={draft.enabled} disabled={busy} aria-describedby="{id}-enabled-help" />
    </Field.Field>
  </Field.Group>
  {#snippet actions()}
    {#if rule && ondelete}
      <Button variant="outline" class="me-auto" disabled={busy || verifying} onclick={() => (deleteTarget = rule)}>
        <TrashIcon data-icon="inline-start" />{m.credential_custom_delete()}
      </Button>
    {/if}
  {/snippet}
</FormSheet>

{#if ondelete}
  {@const remove = ondelete}
  <CustomRuleDeleteDialog
    bind:target={deleteTarget}
    bind:pending={deleting}
    disabled={verifying}
    {focusAfterDelete}
    ondelete={async (id: string) => {
      const outcome = await remove(id)
      open = false
      return outcome
    }} />
{/if}
