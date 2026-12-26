<script lang="ts">
import ExtensionSlot from '#lib/components/extension-slot.svelte'
import type { ProviderModelCatalogFiltersSlotProps } from '#lib/extensions/registry.js'
import { states } from '../provider-model-fingerprint/state.js'
import * as m from '#lib/paraglide/messages.js'

import ModelSpecificationFilter from '#lib/components/model-specification-filter.svelte'
import type { SpecificationFilter } from '#lib/model-specification-filter.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import * as Sheet from '#lib/components/ui/sheet/index.js'
import { allCatalogFilterValue, catalogFilterOptions } from './filter-options'

interface Props {
  fingerprint: string
  extra: ProviderModelCatalogFiltersSlotProps
  open?: boolean
  availability: string
  source: string
  reference: string
  specification: SpecificationFilter
  onSpecificationChange: (value: SpecificationFilter) => void
  onFilterChange: (columnId: string, value: string) => void
  onClear: () => void
}

let {
  fingerprint = $bindable(),
  extra,
  open = $bindable(false),
  availability,
  source,
  reference,
  specification,
  onSpecificationChange,
  onFilterChange,
  onClear,
}: Props = $props()
const options = $derived(catalogFilterOptions())
</script>

{#snippet availabilitySelect(id: string)}
  <Select.Root
    type="single"
    bind:value={() => availability, (value: string) => onFilterChange('availability', value ?? allCatalogFilterValue)}>
    <Select.Trigger {id} class="w-full font-normal" aria-label={m.provider_model_catalog_model_availability()}>
      {options.availability.options.find((option) => option.value === availability)?.label ??
        options.availability.allLabel}
    </Select.Trigger>
    <Select.Content>
      <Select.Group>
        <Select.Item value={allCatalogFilterValue}>{options.availability.allLabel}</Select.Item>
        {#each options.availability.options as option (option.value)}
          <Select.Item value={option.value}>{option.label}</Select.Item>
        {/each}
      </Select.Group>
    </Select.Content>
  </Select.Root>
{/snippet}

{#snippet sourceSelect(id: string)}
  <Select.Root
    type="single"
    bind:value={() => source, (value: string) => onFilterChange('source_kind', value ?? allCatalogFilterValue)}>
    <Select.Trigger {id} class="w-full font-normal" aria-label={m.provider_model_catalog_how_models_were_added()}>
      {options.source.options.find((option) => option.value === source)?.label ?? options.source.allLabel}
    </Select.Trigger>
    <Select.Content>
      <Select.Group>
        <Select.Item value={allCatalogFilterValue}>{options.source.allLabel}</Select.Item>
        {#each options.source.options as option (option.value)}
          <Select.Item value={option.value}>{option.label}</Select.Item>
        {/each}
      </Select.Group>
    </Select.Content>
  </Select.Root>
{/snippet}

{#snippet referenceSelect(id: string)}
  <Select.Root
    type="single"
    bind:value={() => reference, (value: string) => onFilterChange('usage', value ?? allCatalogFilterValue)}>
    <Select.Trigger {id} class="w-full font-normal" aria-label={m.provider_model_catalog_model_usage()}>
      {options.reference.options.find((option) => option.value === reference)?.label ?? options.reference.allLabel}
    </Select.Trigger>
    <Select.Content>
      <Select.Group>
        <Select.Item value={allCatalogFilterValue}>{options.reference.allLabel}</Select.Item>
        {#each options.reference.options as option (option.value)}
          <Select.Item value={option.value}>{option.label}</Select.Item>
        {/each}
      </Select.Group>
    </Select.Content>
  </Select.Root>
{/snippet}

<Sheet.Root bind:open>
  <Sheet.Content side="right" width="24rem" closeLabel={m.provider_model_catalog_close_model_filters()}>
    <Sheet.Header class="border-b">
      <Sheet.Title>{m.provider_model_catalog_filter_models()}</Sheet.Title>
      <Sheet.Description>{m.provider_model_catalog_filter_models_description()}</Sheet.Description>
    </Sheet.Header>
    <div class="route-overlay-body">
      <Field.FieldGroup>
        <Field.Field>
          <Field.FieldLabel for="provider-model-availability-mobile">
            {m.provider_model_catalog_model_availability()}
          </Field.FieldLabel>
          {@render availabilitySelect('provider-model-availability-mobile')}
        </Field.Field>
        <Field.Field>
          <Field.FieldLabel for="provider-model-source-mobile">
            {m.provider_model_catalog_how_models_were_added()}
          </Field.FieldLabel>
          {@render sourceSelect('provider-model-source-mobile')}
        </Field.Field>
        <Field.Field>
          <Field.FieldLabel for="provider-model-reference-mobile">
            {m.provider_model_catalog_model_usage()}
          </Field.FieldLabel>
          {@render referenceSelect('provider-model-reference-mobile')}
        </Field.Field>
        <Field.Field>
          <Field.FieldLabel for="fp-filter">{m.fp_state()}</Field.FieldLabel>
          <Select.Root
            type="single"
            value={fingerprint}
            onValueChange={(value: string) => (fingerprint = value || allCatalogFilterValue)}>
            <Select.Trigger id="fp-filter" class="w-full font-normal" aria-label={m.fp_state()}>
              {states[fingerprint as keyof typeof states]?.() ?? options.availability.allLabel}
            </Select.Trigger>
            <Select.Content>
              <Select.Item value={allCatalogFilterValue}>{options.availability.allLabel}</Select.Item>
              {#each Object.entries(states) as [value, label] (value)}<Select.Item {value}>
                  {label()}
                </Select.Item>{/each}
            </Select.Content>
          </Select.Root>
        </Field.Field>
        <div class="contents empty:hidden">
          <ExtensionSlot slot="provider-model-catalog:filters" capabilities={extra.capabilities} props={extra} />
        </div>
        <Field.FieldSet>
          <Field.FieldLegend>{m.model_specification_title()}</Field.FieldLegend>
          <ModelSpecificationFilter value={specification} onChange={onSpecificationChange} />
        </Field.FieldSet>
      </Field.FieldGroup>
    </div>
    <Sheet.Footer>
      <Button variant="outline" onclick={onClear}>{m.provider_model_catalog_clear_filters()}</Button>
      <Sheet.Close class="rounded-md bg-primary px-3 py-2 text-primary-foreground">
        {m.provider_model_catalog_show_models()}
      </Sheet.Close>
    </Sheet.Footer>
  </Sheet.Content>
</Sheet.Root>
