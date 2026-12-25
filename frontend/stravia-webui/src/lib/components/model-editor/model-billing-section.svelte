<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { currencyForKind } from '#lib/money.js'
import {
  billingModeLabel,
  billingUnitHelp,
  billingUnitSuffix,
  isUnitBillingMode,
  orderedBillingModesForPurpose,
  supportsUnitPeakPricing,
  validateUnitBillingAmount,
  type RouteBillingDraft,
  type RouteBillingMode,
} from '#lib/route-billing-form.js'
import type { CurrencyKind, CustomCurrency, RoutePurpose } from '#lib/types.js'
import PeakPricingEditor from '#lib/components/peak-pricing-editor.svelte'
import PriceEditor from '#lib/components/price-editor.svelte'
import * as Field from '#lib/components/ui/field/index.js'
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import * as Select from '#lib/components/ui/select/index.js'

interface Props {
  billing: RouteBillingDraft
  billingTouched: boolean
  billingErrors: string[]
  purpose: RoutePurpose | null
  customCurrency: CustomCurrency | null
  saving: boolean
}

let {
  billing = $bindable(),
  billingTouched = $bindable(),
  billingErrors = $bindable(),
  purpose,
  customCurrency,
  saving,
}: Props = $props()

const billingModes = $derived(orderedBillingModesForPurpose(purpose))
const billingAmountIssue = $derived(isUnitBillingMode(billing.mode) ? validateUnitBillingAmount(billing.amount) : '')
</script>

<section
  class="route-section @container/billing @min-[64rem]/route-page:border-s @min-[64rem]/route-page:ps-6"
  aria-labelledby="route-billing-title">
  <div class="route-section-header">
    <div class="flex min-w-0 items-center gap-2">
      <h2 id="route-billing-title" class="route-section-title">{m.billing_section()}</h2>
      <Field.Help hint={m.billing_help()} />
    </div>
  </div>
  <Field.Group>
    <Field.Field size="setting">
      <Field.FieldLabel for="route-billing-mode">{m.billing_mode()}</Field.FieldLabel>
      <Select.Root
        type="single"
        value={billing.mode}
        disabled={saving}
        onValueChange={(value: string) => {
          if (!value) return
          const nextMode = value as RouteBillingMode
          billing.mode = nextMode
          if (!supportsUnitPeakPricing(nextMode)) {
            billing.peak = null
          }
          billingErrors = []
        }}>
        <Select.Trigger id="route-billing-mode" class="w-full" aria-label={m.billing_mode()}>
          {billingModeLabel(billing.mode)}
        </Select.Trigger>
        <Select.Content>
          <Select.Group>
            {#each billingModes as mode (mode)}
              <Select.Item value={mode}>{billingModeLabel(mode)}</Select.Item>
            {/each}
          </Select.Group>
        </Select.Content>
      </Select.Root>
    </Field.Field>
  </Field.Group>
  <p id="route-billing-mode-help" class="mt-3 text-sm text-muted-foreground">{m.billing_charged_to_key_help()}</p>
  {#if isUnitBillingMode(billing.mode)}
    {@const unitSuffix = billingUnitSuffix(billing.mode)}
    {@const unitHelp = billingUnitHelp(billing.mode)}
    <div class="mt-4 grid gap-4 @min-[24rem]/billing:grid-cols-2">
      <Field.Field
        size="setting"
        data-invalid={billingAmountIssue && (billingTouched || billing.amount.length > 0) ? true : undefined}>
        <Field.FieldLabel for="route-billing-amount">{m.billing_amount()}</Field.FieldLabel>
        <InputGroup.Root>
          <InputGroup.Addon align="inline-start">
            <InputGroup.Text class="font-technical">
              {currencyForKind(billing.currency, customCurrency).symbol}
            </InputGroup.Text>
          </InputGroup.Addon>
          <InputGroup.Input
            id="route-billing-amount"
            bind:value={billing.amount}
            oninput={() => (billingTouched = true)}
            inputmode="decimal"
            class="font-technical tabular-nums"
            placeholder="0.00"
            autocomplete="off"
            disabled={saving} />
          <InputGroup.Addon align="inline-end">
            <InputGroup.Text class="font-technical text-xs">{unitSuffix}</InputGroup.Text>
          </InputGroup.Addon>
        </InputGroup.Root>
        <Field.FieldDescription>{unitHelp}</Field.FieldDescription>
        {#if billingAmountIssue && (billingTouched || billing.amount.length > 0)}
          <Field.FieldError>{billingAmountIssue}</Field.FieldError>
        {/if}
      </Field.Field>
      {#if customCurrency}
        <Field.Field size="setting">
          <Field.FieldLabel for="route-billing-currency">{m.billing_currency()}</Field.FieldLabel>
          <Select.Root
            type="single"
            value={billing.currency}
            disabled={saving}
            onValueChange={(value: string) => value && (billing.currency = value as CurrencyKind)}>
            <Select.Trigger id="route-billing-currency" class="w-full" aria-label={m.billing_currency()}>
              {billing.currency === 'custom' ? customCurrency.symbol : m.pricing_currency_usd()}
            </Select.Trigger>
            <Select.Content>
              <Select.Group>
                <Select.Item value="usd">{m.pricing_currency_usd()}</Select.Item>
                <Select.Item value="custom">{customCurrency.symbol}</Select.Item>
              </Select.Group>
            </Select.Content>
          </Select.Root>
        </Field.Field>
      {/if}
    </div>
    {#if supportsUnitPeakPricing(billing.mode)}
      <PeakPricingEditor
        bind:value={billing.peak}
        disabled={saving}
        idPrefix="route-billing-unit"
        onTouch={() => (billingTouched = true)}
        class="mt-4 border-t border-dashed pt-4" />
    {/if}
    {#if billingErrors.length > 0}
      <ul class="mt-3 list-disc pl-5 text-sm text-destructive" role="alert">
        {#each billingErrors as issue (issue)}<li>{issue}</li>{/each}
      </ul>
    {/if}
  {:else if billing.mode === 'per_token'}
    <div class="mt-4">
      <PriceEditor bind:value={billing.price} {customCurrency} idPrefix="route-billing-price" disabled={saving} />
      {#if billingErrors.length > 0}
        <ul class="mt-3 list-disc pl-5 text-sm text-destructive" role="alert">
          {#each billingErrors as issue (issue)}<li>{issue}</li>{/each}
        </ul>
      {/if}
    </div>
  {/if}
</section>
