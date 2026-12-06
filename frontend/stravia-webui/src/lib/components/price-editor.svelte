<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import PlusIcon from '@lucide/svelte/icons/plus'
import Trash2Icon from '@lucide/svelte/icons/trash-2'
import { tick } from 'svelte'

import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import PeakPricingEditor from './peak-pricing-editor.svelte'
import {
  basePriceFields,
  priceFieldLabel,
  validatePriceForm,
  type BasePriceFieldName,
  type PriceCurrency,
  type PriceForm,
  type PriceTouchField,
} from './price-form.js'

interface Props {
  value: PriceForm
  /** `null` hides every currency control; USD is the only choice. */
  customCurrency?: { symbol: string } | null
  disabled?: boolean
  idPrefix?: string
  pinnedFields?: ReadonlySet<string>
  restorableFields?: ReadonlySet<string>
  onRestore?: (field: string) => void
  onFieldTouch?: (field: PriceTouchField) => void
  /** Shows the Provider Model pricing removal action when provided. */
  onRemove?: () => void
}

let {
  value = $bindable(),
  customCurrency = null,
  disabled = false,
  idPrefix = 'price',
  pinnedFields,
  restorableFields,
  onRestore,
  onFieldTouch,
  onRemove,
}: Props = $props()

const priceGrid = 'grid gap-3 grid-cols-[repeat(auto-fill,minmax(max(min(100%,10rem),calc((100%-2.25rem)/4)),1fr))]'
const errors = $derived(validatePriceForm(value))
const currencyOptions = $derived<readonly SegmentedControlOption<PriceCurrency>[]>([
  { value: 'usd', label: m.pricing_currency_usd() },
  { value: 'custom', label: customCurrency?.symbol ?? '' },
])

function touch(field: PriceTouchField): void {
  onFieldTouch?.(field)
}

function setCurrency(field: BasePriceFieldName, currency: PriceCurrency): void {
  value.base[field].currency = currency
  touch(field)
}

function setTiersCurrency(currency: PriceCurrency): void {
  value.tiersCurrency = currency
  touch('tiers')
}

function addTier(): void {
  value.tiers.push({ threshold: '', prices: { input: '', output: '', cache_read: '', cache_write: '' } })
  touch('tiers')
  void tick().then(() => document.getElementById(`${idPrefix}-tier-${value.tiers.length - 1}`)?.focus())
}

function removeTier(index: number): void {
  value.tiers.splice(index, 1)
  touch('tiers')
}
</script>

{#snippet currencyToggle(
  current: PriceCurrency,
  label: string,
  onSelect: (currency: PriceCurrency) => void,
  className?: string,
)}
  <SegmentedControl
    options={currencyOptions}
    value={current}
    onValueChange={onSelect}
    ariaLabel={m.pricing_currency_for({ field: label })}
    {disabled}
    class={className} />
{/snippet}

{#snippet pinControl(field: string, label: string)}
  {#if pinnedFields?.has(field)}
    <span class="flex shrink-0 items-center gap-1">
      <Badge variant="outline" class="px-1.5 py-0 text-[0.6875rem]">{m.provider_model_editor_pinned()}</Badge>
      <Button
        type="button"
        variant="ghost"
        size="sm"
        class="h-6 px-1.5 text-xs"
        disabled={disabled || !restorableFields?.has(field)}
        title={restorableFields?.has(field) ? undefined : m.provider_model_editor_restore_unavailable()}
        aria-label={`${m.provider_model_editor_restore_sync()} ${label}`}
        onclick={() => onRestore?.(field)}>
        {m.provider_model_editor_restore_sync()}
      </Button>
    </span>
  {/if}
{/snippet}

<div class="flex flex-col gap-3" data-price-editor>
  <div class="flex flex-wrap items-center justify-between gap-2">
    <p class="flex items-center gap-2 text-sm font-medium">
      {m.provider_model_editor_base_pricing()}
      <Field.Help hint={m.pricing_unit_help()} />
    </p>
    {#if onRemove}
      <Button type="button" variant="ghost" size="sm" {disabled} onclick={onRemove}>
        <Trash2Icon data-icon="inline-start" />{m.common_remove()}
      </Button>
    {/if}
  </div>

  <div class={priceGrid}>
    {#each basePriceFields as field (field)}
      {@const label = priceFieldLabel(field)}
      <Field.Field orientation="vertical">
        <div class="flex min-h-6 flex-wrap items-center justify-between gap-1">
          <Field.Label for={`${idPrefix}-${field}`}>{label}</Field.Label>
          {@render pinControl(`cost.${field}`, label)}
        </div>
        <Input
          id={`${idPrefix}-${field}`}
          class="font-technical"
          inputmode="decimal"
          bind:value={value.base[field].amount}
          oninput={() => touch(field)}
          placeholder="0.00"
          {disabled} />
        {#if customCurrency}
          {@render currencyToggle(
            value.base[field].currency,
            label,
            (currency) => setCurrency(field, currency),
            'w-full *:data-[slot=segmented-control-item]:flex-1',
          )}
        {/if}
      </Field.Field>
    {/each}
  </div>

  <div class="flex flex-col gap-3 border-t border-dashed pt-4">
    <div class="flex flex-wrap items-center justify-between gap-2">
      <p class="flex items-center gap-2 text-sm font-medium">
        {m.pricing_tiers_title()}
        <Field.Help hint={m.pricing_tiers_help()} />
        {@render pinControl('cost.tiers', m.pricing_tiers_title())}
      </p>
      {#if customCurrency}
        <div class="flex flex-wrap items-center gap-2">
          <span class="text-xs text-muted-foreground">{m.pricing_tiers_currency()}</span>
          {@render currencyToggle(value.tiersCurrency, m.pricing_tiers_title(), setTiersCurrency)}
        </div>
      {/if}
    </div>

    {#each value.tiers as tier, index (index)}
      <div class="flex flex-col gap-3 border-t border-dashed pt-4 first:border-t-0 first:pt-0">
        <div class="flex items-end justify-between gap-3">
          <Field.Field orientation="vertical" class="max-w-64">
            <Field.Label for={`${idPrefix}-tier-${index}`}>
              {m.provider_model_editor_tier_value_context_threshold({ index: index + 1 })}
            </Field.Label>
            <Input
              id={`${idPrefix}-tier-${index}`}
              inputmode="numeric"
              class="font-technical"
              bind:value={tier.threshold}
              oninput={() => touch('tiers')}
              {disabled} />
          </Field.Field>
          <Button
            type="button"
            variant="ghost"
            size="icon"
            class="shrink-0"
            aria-label={m.provider_model_editor_remove_tier()}
            {disabled}
            onclick={() => removeTier(index)}>
            <Trash2Icon />
          </Button>
        </div>
        <div class={priceGrid}>
          {#each basePriceFields as field (field)}
            <Field.Field orientation="vertical">
              <Field.Label for={`${idPrefix}-tier-${index}-${field}`}>{priceFieldLabel(field)}</Field.Label>
              <Input
                id={`${idPrefix}-tier-${index}-${field}`}
                class="font-technical"
                inputmode="decimal"
                bind:value={tier.prices[field]}
                oninput={() => touch('tiers')}
                placeholder="0.00"
                {disabled} />
            </Field.Field>
          {/each}
        </div>
      </div>
    {/each}

    <Button type="button" variant="outline" size="sm" class="self-start" {disabled} onclick={addTier}>
      <PlusIcon data-icon="inline-start" />{m.provider_model_editor_pricing_tier()}
    </Button>
  </div>

  <PeakPricingEditor
    bind:value={value.peak}
    {disabled}
    {idPrefix}
    onTouch={() => touch('peak')}
    class="border-t border-dashed pt-4" />

  {#if errors.length > 0}
    <ul class="list-disc space-y-1 pl-5 text-sm text-destructive" role="alert">
      {#each errors as error (error)}
        <li>{error}</li>
      {/each}
    </ul>
  {/if}
</div>
