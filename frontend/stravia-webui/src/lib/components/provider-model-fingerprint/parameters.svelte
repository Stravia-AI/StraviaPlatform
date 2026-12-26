<script lang="ts">
import ChevronRightIcon from '@lucide/svelte/icons/chevron-right'
import type {
  FingerprintBankModel,
  FingerprintStatusProjection,
  FingerprintTargetUpdate,
} from '#lib/generated/admin/types.gen.js'
import * as m from '#lib/paraglide/messages.js'
import SearchCombobox from '#lib/components/search-combobox.svelte'
import { idNameOption } from '#lib/search-combobox-option.js'
import * as Collapsible from '#lib/components/ui/collapsible/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import { automaticLabel } from './state.js'

let {
  form,
  status,
  models,
  disabled,
  onChange,
}: {
  form: FingerprintTargetUpdate
  status: FingerprintStatusProjection
  models: FingerprintBankModel[]
  disabled: boolean
  onChange: (form: FingerprintTargetUpdate) => void
} = $props()
const efforts = {
  off: m.console_chat_effort_off,
  minimal: m.console_chat_effort_minimal,
  low: m.console_chat_effort_low,
  medium: m.console_chat_effort_medium,
  high: m.console_chat_effort_high,
}
const options = $derived([
  { value: 'auto', label: automaticLabel(status) },
  ...models.map((model) => ({
    ...idNameOption({ id: model.id, name: model.display_name }),
    value: `manual:${model.id}`,
    keywords: [model.family_name, model.id],
  })),
])
</script>

<Field.Field>
  <Field.Label for="fp-target">{m.fp_target()}</Field.Label>
  <SearchCombobox
    id="fp-target"
    {disabled}
    {options}
    value={form.target_mode === 'auto' ? 'auto' : `manual:${form.manual_target_id}`}
    selectedLabel={form.manual_target_id ?? undefined}
    placeholder={m.fp_auto()}
    emptyText={m.models_table_no_results()}
    onValueChange={(value: string) =>
      onChange({
        ...form,
        target_mode: value === 'auto' ? 'auto' : 'manual',
        manual_target_id: value === 'auto' ? null : value.slice('manual:'.length),
      })} />
</Field.Field>
<Collapsible.Root class="border-t pt-2">
  <Collapsible.Trigger
    type="button"
    class="group flex w-full items-center gap-2 rounded-md py-2 text-left text-sm font-medium text-muted-foreground hover:text-foreground">
    <ChevronRightIcon
      class="size-4 motion-safe:transition-transform group-data-[state=open]:rotate-90"
      aria-hidden="true" />{m.fp_advanced()}
  </Collapsible.Trigger>
  <Collapsible.Content class="space-y-3">
    <div class="grid grid-cols-2 gap-3">
      <Field.Field>
        <Field.Label for="fp-top">{m.fp_top_k()}</Field.Label>
        <Input
          id="fp-top"
          {disabled}
          type="number"
          min={1}
          max={5}
          step={1}
          value={form.top_k}
          oninput={(event: Event & { currentTarget: HTMLInputElement }) =>
            onChange({ ...form, top_k: event.currentTarget.valueAsNumber })} />
      </Field.Field>
      <Field.Field>
        <Field.Label for="fp-confidence">{m.fp_confidence()}</Field.Label>
        <Input
          id="fp-confidence"
          {disabled}
          type="number"
          min={0}
          max={1}
          step="any"
          value={form.min_confidence}
          oninput={(event: Event & { currentTarget: HTMLInputElement }) =>
            onChange({ ...form, min_confidence: event.currentTarget.valueAsNumber })} />
      </Field.Field>
    </div>
    <p class="text-xs text-muted-foreground">{m.fp_threshold_hint()}</p>
    <Field.Field>
      <Field.Label for="fp-effort">{m.fp_effort()}</Field.Label>
      <Select.Root
        type="single"
        {disabled}
        value={form.reasoning_effort}
        onValueChange={(value) => {
          if (value) onChange({ ...form, reasoning_effort: value as keyof typeof efforts })
        }}>
        <Select.Trigger id="fp-effort" class="w-full">{efforts[form.reasoning_effort]()}</Select.Trigger>
        <Select.Content>
          {#each Object.entries(efforts) as [value, label] (value)}<Select.Item {value}>{label()}</Select.Item>{/each}
        </Select.Content>
      </Select.Root>
    </Field.Field>
  </Collapsible.Content>
</Collapsible.Root>
