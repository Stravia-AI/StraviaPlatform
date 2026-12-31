<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { maxRpmLimit, parseRpmLimit } from '#lib/rpm-limit.js'
import * as Field from '#lib/components/ui/field/index.js'
import SettingRow, { type SettingRowIds } from './setting-row.svelte'
import RpmNumberInput from './rpm-number-input.svelte'

let {
  value,
  onChange,
  help,
  model = false,
  disabled = false,
  placeholder = m.api_key_editor_unlimited(),
  error = '',
}: {
  value: string | null
  onChange: (value: string | null) => void
  help: string
  model?: boolean
  disabled?: boolean
  placeholder?: string
  error?: string
} = $props()
const id = $props.id()
const message = $derived(parseRpmLimit(value) === undefined ? m.rpm_limit_invalid() : error)
</script>

{#snippet control(descriptionId: string | undefined)}
  <RpmNumberInput
    id={`${id}-limit`}
    unit={model ? m.api_key_editor_rpm_unit() : m.rpm_requests_per_minute()}
    min="1"
    max={maxRpmLimit}
    {disabled}
    {placeholder}
    value={value ?? ''}
    aria-describedby={message ? `${descriptionId} ${id}-error` : descriptionId}
    aria-invalid={!!message}
    oninput={(event: Event & { currentTarget: HTMLInputElement }) => {
      const input = event.currentTarget
      onChange(input.validity.badInput ? null : input.value)
    }} />
  {#if message}<Field.Error id={`${id}-error`}>{message}</Field.Error>{/if}
{/snippet}

<Field.Field data-invalid={!!message} data-disabled={disabled ? '' : undefined}>
  {#if model}
    <Field.Label for={`${id}-limit`}>{m.rpm_model_limit()}</Field.Label>
    {@render control(`${id}-help`)}
    <Field.Description id={`${id}-help`}>{help}</Field.Description>
  {:else}
    <SettingRow
      title={m.rpm_column()}
      labelFor={`${id}-limit`}
      description={help}
      controlSize="setting"
      class="group-data-disabled/field:[&_label]:opacity-50 group-data-[invalid=true]/field:[&_label]:text-destructive">
      {#snippet children({ descriptionId }: SettingRowIds)}
        <div class="flex w-full min-w-0 flex-col gap-1">{@render control(descriptionId)}</div>
      {/snippet}
    </SettingRow>
  {/if}
</Field.Field>
