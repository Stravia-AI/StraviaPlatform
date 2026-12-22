<script lang="ts" module>
import type { ProviderCostDraftFields } from '#lib/provider-cost-draft.js'
import type { CustomCurrency, NewProviderCostPlan, ProviderCostPlan } from '#lib/types.js'

export interface ProviderCostPlanEditorProps {
  open: boolean
  /** 当前生效的成本方式；与草稿相同时没有可保存的变更。 */
  plan: ProviderCostPlan | null | undefined
  /** 采用建议时带入的草稿；为空时从当前生效记录起步。 */
  prefill?: ProviderCostDraftFields | null
  customCurrency: CustomCurrency | null
  /** 追加一条生效记录；失败 throw，Sheet 保留输入并显示原因。 */
  onsave: (input: NewProviderCostPlan) => Promise<boolean>
}
</script>

<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { untrack } from 'svelte'
import { toast } from 'svelte-sonner'

import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import FormSheet from '#lib/components/form-sheet.svelte'
import * as Field from '#lib/components/ui/field/index.js'
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import { currencyForKind } from '#lib/money.js'
import { costDraftFromPlan, costDraftIssue, costDraftMatchesPlan, costPlanInput } from '#lib/provider-cost-draft.js'
import type { CostBasis, CurrencyKind, SubscriptionPeriod } from '#lib/types.js'

let { open = $bindable(false), plan, prefill = null, customCurrency, onsave }: ProviderCostPlanEditorProps = $props()

const idPrefix = $props.id()
const basisLabelId = `${idPrefix}-basis`
const basisDescriptionId = `${idPrefix}-basis-description`
const periodLabelId = `${idPrefix}-period`

let saving = $state(false)
let fields = $state<ProviderCostDraftFields>(untrack(() => costDraftFromPlan(plan)))
let attempted = $state(false)
let error = $state('')
let amountInput = $state<HTMLInputElement | null>(null)

const issue = $derived(costDraftIssue(fields))
const showIssue = $derived(Boolean(issue) && (fields.amount.length > 0 || attempted))
// 与当前生效记录相同则无可保存内容；从建议带入的草稿即使未被编辑也与当前记录不同，可直接保存。
const unchanged = $derived(costDraftMatchesPlan(fields, plan))
const basisHelp = $derived(
  fields.basis === 'subscription'
    ? m.cost_basis_subscription_help()
    : fields.basis === 'none'
      ? m.cost_basis_none_help()
      : m.cost_basis_usage_help(),
)
const symbol = $derived(currencyForKind(fields.currency, customCurrency).symbol)
const basisOptions = $derived<readonly SegmentedControlOption<CostBasis>[]>([
  { value: 'usage', label: m.cost_basis_usage() },
  { value: 'subscription', label: m.cost_basis_subscription() },
  { value: 'none', label: m.cost_basis_none() },
])
const periodOptions = $derived<readonly SegmentedControlOption<SubscriptionPeriod>[]>([
  { value: 'month', label: m.cost_period_month() },
  { value: 'year', label: m.cost_period_year() },
])

let wasOpen = false
$effect.pre(() => {
  const isOpen = open
  if (isOpen && !wasOpen) untrack(loadDraft)
  wasOpen = isOpen
})

function loadDraft(): void {
  fields = prefill ? { ...prefill } : costDraftFromPlan(plan)
  attempted = false
  error = ''
}

function setBasis(value: CostBasis): void {
  if (value === fields.basis) return
  const previous = fields.basis
  fields.basis = value
  // 新建订阅价格时沿用展示币种；已有价格写法保持不变。
  if (value === 'subscription' && previous !== 'subscription' && !fields.amount) {
    fields.currency = customCurrency ? 'custom' : 'usd'
  }
  attempted = false
  error = ''
}

function setPeriod(value: SubscriptionPeriod): void {
  if (value !== fields.period) fields.period = value
}

function setCurrency(value: string): void {
  if (value && value !== fields.currency) fields.currency = value as CurrencyKind
}

async function submit(): Promise<void> {
  if (saving || unchanged) return
  const input = costPlanInput(fields)
  if (!input) {
    attempted = true
    amountInput?.focus()
    return
  }
  saving = true
  error = ''
  try {
    if (!(await onsave(input))) return
    open = false
    toast.success(m.cost_plan_saved())
  } catch (cause) {
    error = localizeBackendErrorMessage(cause)
  } finally {
    saving = false
  }
}
</script>

<FormSheet
  bind:open
  title={m.cost_plan_edit_title()}
  submitLabel={m.common_save()}
  {saving}
  {error}
  draft={() => fields}
  submitDisabled={unchanged}
  onsubmit={submit}
  initialFocus={() => (fields.basis === 'subscription' && !fields.amount ? amountInput : null)}>
  <Field.Group>
    <Field.Field>
      <Field.Label id={basisLabelId} hint={m.cost_plan_effective_help()}>{m.cost_plan_basis()}</Field.Label>
      <SegmentedControl
        class="w-full *:data-[slot=segmented-control-item]:flex-auto"
        options={basisOptions}
        value={fields.basis}
        onValueChange={setBasis}
        ariaLabelledby={basisLabelId}
        ariaDescribedby={basisDescriptionId}
        disabled={saving} />
      <Field.Description id={basisDescriptionId}>{basisHelp}</Field.Description>
    </Field.Field>

    {#if fields.basis === 'subscription'}
      <Field.Field>
        <Field.Label id={periodLabelId}>{m.cost_plan_period()}</Field.Label>
        <SegmentedControl
          class="w-full *:data-[slot=segmented-control-item]:flex-auto"
          options={periodOptions}
          value={fields.period}
          onValueChange={setPeriod}
          ariaLabelledby={periodLabelId}
          disabled={saving} />
      </Field.Field>

      <Field.Field data-invalid={showIssue || undefined}>
        <Field.Label for="provider-cost-amount">{m.cost_plan_price()}</Field.Label>
        <InputGroup.Root>
          <InputGroup.Addon align="inline-start">
            <InputGroup.Text class="font-technical">{symbol}</InputGroup.Text>
          </InputGroup.Addon>
          <InputGroup.Input
            id="provider-cost-amount"
            bind:ref={amountInput}
            bind:value={fields.amount}
            inputmode="decimal"
            autocomplete="off"
            class="font-technical"
            placeholder="0.00"
            disabled={saving}
            aria-invalid={showIssue || undefined}
            aria-describedby={idPrefix + '-amount-hint'}
            oninput={() => (attempted = false)} />
          <InputGroup.Addon align="inline-end">
            <InputGroup.Text>
              {fields.period === 'year' ? m.cost_plan_per_year() : m.cost_plan_per_month()}
            </InputGroup.Text>
          </InputGroup.Addon>
        </InputGroup.Root>
        {#if showIssue}<Field.Error id={idPrefix + '-amount-hint'}>{issue}</Field.Error>{:else}<Field.Description
            id={idPrefix + '-amount-hint'}>
            {m.cost_plan_price_help()}
          </Field.Description>{/if}
      </Field.Field>

      {#if customCurrency}
        <Field.Field>
          <Field.Label for="provider-cost-currency">{m.cost_plan_currency()}</Field.Label>
          <Select.Root type="single" value={fields.currency} onValueChange={setCurrency} disabled={saving}>
            <Select.Trigger id="provider-cost-currency" class="w-full" aria-label={m.cost_plan_currency()}>
              {fields.currency === 'custom' ? customCurrency.symbol : m.pricing_currency_usd()}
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
    {/if}
  </Field.Group>
</FormSheet>
