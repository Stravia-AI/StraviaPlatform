<script lang="ts">
import type { Snippet } from 'svelte'
import ChevronDownIcon from '@lucide/svelte/icons/chevron-down'
import { formatList } from '#lib/format.js'
import { routePurposeLabels } from '#lib/logical-model.js'
import * as m from '#lib/paraglide/messages.js'
import type { ProviderModelOperation, VendorCapability } from '#lib/types.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Checkbox } from '#lib/components/ui/checkbox/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import * as Popover from '#lib/components/ui/popover/index.js'
import { declarationOptions, selectedPurposes } from './operations.js'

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
const summary = $derived(formatList(selectedPurposes(value).map((purpose) => routePurposeLabels[purpose]())))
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

{#snippet checkboxes()}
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
{/snippet}

{#if presets}
  <Field.FieldSet class="gap-3">
    <Field.FieldLegend>{m.provider_declaration_purposes()}</Field.FieldLegend>
    {#if shortcuts.length}
      <div class="flex flex-wrap gap-2">
        {#each shortcuts as preset (preset.label)}
          <Button type="button" variant="outline" size="sm" {disabled} onclick={() => onChange(preset.operations)}>
            {preset.label}
          </Button>
        {/each}
      </div>
    {/if}
    {@render checkboxes()}
    <Field.Description>{m.provider_declaration_modalities()}</Field.Description>
  </Field.FieldSet>
{:else}
  <Field.Field>
    <div class="flex min-h-6 flex-wrap items-center justify-between gap-1">
      <Field.Label for={uid} hint={m.provider_declaration_modalities()}>
        {m.provider_declaration_purposes()}
      </Field.Label>
      {@render pinned?.()}
    </div>
    <Popover.Root>
      <Popover.Trigger>
        {#snippet child({ props })}
          <Button
            {...props}
            id={uid}
            type="button"
            variant="outline"
            class="w-full min-w-0 justify-between font-normal"
            {disabled}>
            {#if summary}
              <span class="truncate">{summary}</span>
            {:else}
              <span class="truncate text-muted-foreground">{m.route_purpose_placeholder()}</span>
            {/if}
            <ChevronDownIcon data-icon="inline-end" class="text-muted-foreground" />
          </Button>
        {/snippet}
      </Popover.Trigger>
      <Popover.Content
        aria-label={m.provider_declaration_purposes()}
        align="start"
        class="w-(--bits-popover-anchor-width) min-w-56 max-w-[calc(100vw-2rem)] max-h-(--bits-popover-content-available-height) overflow-y-auto">
        {@render checkboxes()}
      </Popover.Content>
    </Popover.Root>
  </Field.Field>
{/if}
