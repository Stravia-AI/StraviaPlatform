<script lang="ts">
import type { Snippet } from 'svelte'
import { routePurposeLabels } from '#lib/logical-model.js'
import * as m from '#lib/paraglide/messages.js'
import type { ProviderModelOperation, VendorCapability } from '#lib/types.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Checkbox } from '#lib/components/ui/checkbox/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { declarationOptions } from './operations.js'

let {
  channelCapabilities,
  value,
  disabled,
  onChange,
  pinned,
  presets = false,
}: {
  channelCapabilities: readonly VendorCapability[]
  value: ProviderModelOperation[]
  disabled: boolean
  onChange: (operations: ProviderModelOperation[]) => void
  pinned?: Snippet
  presets?: boolean
} = $props()

const uid = $props.id()
const choices = $derived(declarationOptions(channelCapabilities))
const shortcuts = $derived(
  (
    [
      { label: m.provider_declaration_chat(), operations: ['infer'] },
      { label: m.provider_declaration_search(), operations: ['infer', 'web_search'] },
      { label: m.provider_declaration_voice(), operations: ['audio_speech', 'audio_transcription'] },
    ] satisfies { label: string; operations: ProviderModelOperation[] }[]
  ).filter((preset) => preset.operations.every((op) => choices.some((choice) => choice.operation === op))),
)
</script>

<Field.FieldSet class="gap-3">
  <Field.FieldLegend class="flex flex-wrap items-center gap-2">
    {m.provider_declaration_purposes()}
    {@render pinned?.()}
  </Field.FieldLegend>
  {#if presets && shortcuts.length}
    <div class="flex flex-wrap gap-2">
      {#each shortcuts as preset (preset.label)}
        <Button type="button" variant="outline" size="sm" {disabled} onclick={() => onChange(preset.operations)}>
          {preset.label}
        </Button>
      {/each}
    </div>
  {/if}
  {#each choices as option (option.operation)}
    <Field.Field orientation="horizontal">
      <Checkbox
        id={`${uid}-${option.operation}`}
        {disabled}
        checked={value.includes(option.operation)}
        onCheckedChange={(checked) =>
          onChange(checked ? [...value, option.operation] : value.filter((op) => op !== option.operation))} />
      <Field.Label for={`${uid}-${option.operation}`}>{routePurposeLabels[option.purpose]()}</Field.Label>
    </Field.Field>
  {/each}
  <Field.Description>{m.provider_declaration_modalities()}</Field.Description>
</Field.FieldSet>
