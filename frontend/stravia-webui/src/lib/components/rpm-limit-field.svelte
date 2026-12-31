<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { maxRpmLimit, parseRpmLimit } from '#lib/rpm-limit.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'

let {
  value,
  onChange,
  help,
  disabled = false,
  placeholder = m.api_key_editor_unlimited(),
  error = '',
}: {
  value: string | null
  onChange: (value: string | null) => void
  help: string
  disabled?: boolean
  placeholder?: string
  error?: string
} = $props()
const id = $props.id()
const message = $derived(parseRpmLimit(value) === undefined ? m.rpm_limit_invalid() : error)
</script>

<Field.Field size="number" data-invalid={!!message} data-disabled={disabled}>
  <Field.Label for={`${id}-limit`}>{m.rpm_requests_per_minute()}</Field.Label>
  <Input
    id={`${id}-limit`}
    type="number"
    min="1"
    max={maxRpmLimit}
    step="1"
    {disabled}
    {placeholder}
    value={value ?? ''}
    aria-describedby={message ? `${id}-help ${id}-error` : `${id}-help`}
    aria-invalid={!!message}
    oninput={(event: Event & { currentTarget: HTMLInputElement }) => {
      const input = event.currentTarget
      onChange(input.validity.badInput ? null : input.value)
    }} />
  <Field.Description id={`${id}-help`}>{help}</Field.Description>
  {#if message}<Field.Error id={`${id}-error`}>{message}</Field.Error>{/if}
</Field.Field>
