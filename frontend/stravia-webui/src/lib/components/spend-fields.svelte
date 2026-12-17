<script lang="ts">
import type { createSpendEditor } from '#lib/spend-editor.svelte.js'
import DateTimePicker from '#lib/components/date-time-picker.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import { formatAmount } from '#lib/money.js'
import * as m from '#lib/paraglide/messages.js'
import { amountIssue, resetTime, type SpendDraft } from '#lib/spend.js'
import { cn } from '#lib/utils.js'

let {
  id,
  draft = $bindable(),
  editor,
  projectBudget = false,
}: { id: string; projectBudget?: boolean; draft: SpendDraft; editor: ReturnType<typeof createSpendEditor> } = $props()
const modes = $derived({
  unlimited: m.api_key_editor_unlimited(),
  fixed: m.spend_fixed(),
  monthly: m.spend_monthly(),
  interval_days: m.spend_interval(),
})
const periodic = $derived(draft.mode === 'monthly' || draft.mode === 'interval_days')
const issue = $derived(amountIssue(draft))
const policy = $derived(editor.policy)

function changeMode(mode: string) {
  if (mode === 'unlimited' || mode === 'fixed' || mode === 'monthly' || mode === 'interval_days') {
    draft.mode = mode
    if (mode === 'unlimited') draft.amount = ''
  }
}

function setAmount(value: unknown) {
  draft.amount = String(value)
  if (draft.amount.trim() && draft.mode === 'unlimited') changeMode('fixed')
}
</script>

<Field.Group class="gap-3">
  <Field.Group class="grid grid-cols-1 items-start gap-3 @min-[22rem]/field-group:grid-cols-2">
    <Field.Field>
      <Field.Label for={`${id}-mode`} hint={m.spend_cycle_help()}>
        {projectBudget ? m.projects_budget_cycle() : m.spend_cycle()}
      </Field.Label>
      <Select.Root type="single" value={draft.mode} onValueChange={changeMode}>
        <Select.Trigger id={`${id}-mode`} class="w-full">
          <span class="truncate">{modes[draft.mode]}</span>
        </Select.Trigger>
        <Select.Content>
          <Select.Group>
            {#each Object.entries(modes) as [value, label] (value)}
              <Select.Item {value} {label}>{label}</Select.Item>
            {/each}
          </Select.Group>
        </Select.Content>
      </Select.Root>
    </Field.Field>
    {#if editor.currency.error}
      <RequestFailure
        class="col-span-full"
        title={m.currency_not_loaded()}
        message={localizeBackendErrorMessage(editor.currency.error)}
        retry={() => editor.currency.refetch()}
        retrying={editor.currency.isFetching} />
    {:else if !editor.symbol}
      <Field.Description role="status">{m.common_loading()}</Field.Description>
    {:else}
      <Field.Field data-invalid={!!issue}>
        <Field.Label
          for={id}
          hint={`${m.spend_limit_help()} ${projectBudget ? m.projects_budget_admission_help() : m.spend_limit_admission_help()}`}>
          {projectBudget ? m.projects_spend_limit() : m.spend_limit()}
        </Field.Label>
        <InputGroup.Root>
          <InputGroup.Addon align="inline-start"><InputGroup.Text>{editor.symbol}</InputGroup.Text></InputGroup.Addon>
          <InputGroup.Input
            {id}
            bind:value={() => draft.amount, setAmount}
            onchange={() => {
              if (!draft.amount.trim()) changeMode('unlimited')
            }}
            aria-invalid={!!issue}
            inputmode="decimal"
            class="font-technical"
            placeholder={m.api_key_editor_unlimited()}
            autocomplete="off" />
        </InputGroup.Root>
        {#if issue}<Field.Error>{issue}</Field.Error>{/if}
      </Field.Field>
    {/if}
  </Field.Group>
  {#if periodic}
    {@const monthly = draft.mode === 'monthly'}
    {#if draft.original?.local === null && draft.mode === draft.original.saved.type}
      <Field.Description>{m.spend_conversion_unavailable()}</Field.Description>
      <Button variant="outline" size="sm" class="self-start" onclick={() => (draft.original = undefined)}>
        {m.spend_replace_schedule()}
      </Button>
    {:else}
      <Field.Group
        class={cn(
          'grid grid-cols-1 gap-3 @min-[22rem]/field-group:grid-cols-2',
          !monthly && '@min-[29rem]/field-group:grid-cols-[1fr_1.45fr_1fr]',
        )}>
        {#if monthly}
          <Field.Field>
            <Field.Label for={`${id}-day`} hint={m.spend_short_month()}>{m.spend_day()}</Field.Label>
            <Input id={`${id}-day`} type="number" min={1} max={31} step={1} required bind:value={draft.day} />
          </Field.Field>
        {:else}
          <Field.Field>
            <Field.Label for={`${id}-days`}>{m.spend_days()}</Field.Label>
            <Input id={`${id}-days`} type="number" min={1} max={36500} step={1} required bind:value={draft.days} />
          </Field.Field>
          <Field.Field>
            <Field.Label for={`${id}-date`} hint={m.spend_anchor_help()}>{m.spend_first_date()}</Field.Label>
            <DateTimePicker id={`${id}-date`} type="date" required bind:value={draft.firstDate} />
          </Field.Field>
        {/if}
        <Field.Field>
          <Field.Label for={`${id}-time`}>{m.spend_time()}</Field.Label>
          <DateTimePicker id={`${id}-time`} type="time" required bind:value={draft.time} />
        </Field.Field>
      </Field.Group>
    {/if}
    {#if editor.symbol && policy && editor.schedule.error}
      <RequestFailure
        message={m.spend_preview_failed({ reason: localizeBackendErrorMessage(editor.schedule.error) })}
        retry={() => editor.schedule.refetch()}
        retrying={editor.schedule.isFetching} />
    {:else if editor.symbol && !issue}
      <Field.Description role="status" class="wrap-anywhere">
        {#if !policy}{m.spend_schedule_invalid()}
        {:else if !editor.next}{m.common_loading()}
        {:else}{m.spend_preview({
            time: resetTime(editor.next),
            amount: formatAmount(draft.amount.trim(), editor.symbol),
          })}
        {/if}
      </Field.Description>
    {/if}
  {/if}
</Field.Group>
