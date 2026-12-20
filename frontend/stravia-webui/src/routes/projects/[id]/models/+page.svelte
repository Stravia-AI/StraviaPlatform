<script lang="ts">
import RoutePage from '#lib/components/route-page.svelte'
import ArrowRightIcon from '@lucide/svelte/icons/arrow-right'
import ChevronDownIcon from '@lucide/svelte/icons/chevron-down'
import SearchIcon from '@lucide/svelte/icons/search'
import { createQuery } from '@tanstack/svelte-query'
import { admin, currencyQueryOptions } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import ModelMark from '#lib/components/model-mark.svelte'
import PageHeader from '#lib/components/page-header.svelte'
import { tokenPriceGroups } from '#lib/components/price-form.js'
import UsageCount from '#lib/components/usage-count.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import * as Popover from '#lib/components/ui/popover/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { formatNumber } from '#lib/format.js'
import { effectiveModelDisplayName } from '#lib/logical-model.js'
import { specificationModality } from '#lib/model-specification.js'
import { currencyForKind } from '#lib/money.js'
import * as m from '#lib/paraglide/messages.js'
import { getProjectWorkspace } from '#lib/project-workspace.js'
import { billingUnitSuffix } from '#lib/route-billing-form.js'
import type { RouteBilling } from '#lib/types.js'

const project = getProjectWorkspace()
const directory = createQuery(() => {
  const id = project().id
  return { queryKey: ['project-models', id], queryFn: () => admin.projects.models(id), gcTime: 0, staleTime: 0 }
})
const currency = createQuery(() => currencyQueryOptions())
// Track both queries before combining them: a short-circuit can miss the faster query's completion.
const loading = $derived.by(() => {
  const modelsPending = directory.isPending
  const currencyPending = currency.isPending
  return modelsPending || currencyPending
})
let search = $state('')
const matches = $derived.by(() => {
  const models = directory.data ?? []
  const query = search.trim().toLowerCase()
  return query
    ? models.filter(
        (model) => model.model_id.toLowerCase().includes(query) || model.display_name?.toLowerCase().includes(query),
      )
    : models
})
const searchable = $derived(!loading && !directory.error && !currency.error && !!directory.data?.length)

function modalityNames(values?: string[]) {
  return (
    values?.map((value) => specificationModality(value).label()).join(' · ') || m.model_specification_not_registered()
  )
}

const weekdays = [
  m.pricing_weekday_mon,
  m.pricing_weekday_tue,
  m.pricing_weekday_wed,
  m.pricing_weekday_thu,
  m.pricing_weekday_fri,
  m.pricing_weekday_sat,
  m.pricing_weekday_sun,
]
</script>

{#snippet price(billing: RouteBilling | null)}
  {#if !billing}
    {m.billing_not_billed()}
  {:else}
    {@const peak =
      billing.mode === 'per_token' ? billing.price.peak : billing.mode === 'per_call' ? null : billing.peak}
    {#if billing.mode !== 'per_token'}
      <span>
        <span class="font-technical">
          {currencyForKind(billing.currency, currency.data).symbol}{billing.amount}
        </span>{billingUnitSuffix(billing.mode)}
      </span>
    {/if}
    {#if billing.mode === 'per_token' || peak}
      <Popover.Root>
        <Popover.Trigger class="inline-flex items-center gap-1 rounded-sm text-primary hover:underline">
          {billing.mode === 'per_token' ? m.billing_mode_per_token() : m.pricing_peak_title()}
          <ChevronDownIcon class="size-3.5" />
        </Popover.Trigger>
        <Popover.Content
          align="end"
          aria-label={m.project_models_price()}
          class="max-h-(--bits-floating-content-available-height) max-w-[calc(100vw-2rem)] overflow-y-auto p-3 [overflow-wrap:anywhere]">
          {#if billing.mode === 'per_token'}
            <span class="text-xs text-muted-foreground">{m.project_models_token_unit()}</span>
            {#each tokenPriceGroups(billing.price, currency.data?.symbol) as group (`${group.label}:${group.threshold}`)}
              <div>
                <h3 class="mb-1 font-medium">
                  {group.label}{#if group.threshold != null}
                    · <UsageCount value={group.threshold} />{/if}
                </h3>
                {#each group.prices as item (item.key)}
                  <div class="flex justify-between gap-3">
                    <span class="text-muted-foreground">{item.label}</span>
                    <span class="font-technical">{item.symbol}{item.value}</span>
                  </div>
                {/each}
              </div>
            {:else}
              {m.billing_unknown()}
            {/each}
          {/if}
          {#if peak}
            <div>
              {m.pricing_peak_title()} ×{peak.multiplier} · {peak.weekdays.map((day) => weekdays[day - 1]()).join(', ')} ·
              {peak.ranges.map((range) => range.start + '–' + range.end).join(', ')} ({peak.timezone})
            </div>
          {/if}
        </Popover.Content>
      </Popover.Root>
    {/if}
  {/if}
{/snippet}

{#snippet searchBox()}
  <InputGroup.Root class="w-full @3xl:w-72">
    <InputGroup.Input
      type="search"
      bind:value={search}
      aria-label={m.provider_model_catalog_search_models()}
      placeholder={m.api_key_editor_search_models()} />
    <InputGroup.Addon><SearchIcon /></InputGroup.Addon>
  </InputGroup.Root>
{/snippet}

<RoutePage>
  <PageHeader title={m.project_models_title()} actions={searchable ? searchBox : undefined}>
    {#snippet meta()}
      {#if searchable && directory.data}
        <span class="text-xs text-muted-foreground tabular-nums" role="status">
          {search.trim()
            ? m.resource_matches({ count: matches.length, total: directory.data.length })
            : m.resource_count({ total: matches.length })}
        </span>
      {/if}
    {/snippet}
  </PageHeader>
  <section class="route-section">
    {#if directory.error || currency.error}
      <RequestFailure
        title={m.project_models_failed()}
        message={localizeBackendErrorMessage(directory.error ?? currency.error)}
        retry={() => Promise.all([directory.refetch(), currency.refetch()])}
        retrying={directory.isFetching || currency.isFetching} />
    {:else if loading}
      <div class="model-grid">
        {#each [0, 1, 2] as slot (slot)}
          <Skeleton class="h-32" />
        {/each}
      </div>
    {:else if !directory.data?.length}
      <p class="text-sm text-muted-foreground">{m.project_models_empty()}</p>
    {:else}
      <div class="model-grid">
        {#each matches as model (model.id)}
          {@const name = effectiveModelDisplayName(model)}
          <article
            aria-label={name}
            class="flex min-w-0 flex-col gap-3 rounded-lg border bg-card p-3.5 text-sm [overflow-wrap:anywhere]">
            <div class="flex items-center gap-2.5">
              <ModelMark modelId={model.model_id} />
              <div class="min-w-0 flex-1">
                <h2 class="font-semibold leading-snug" class:select-all={name === model.model_id}>{name}</h2>
                {#if name !== model.model_id}
                  <code class="font-technical block select-all text-xs text-muted-foreground">{model.model_id}</code>
                {/if}
              </div>
            </div>
            <div class="mt-auto flex flex-wrap items-center gap-x-2 gap-y-1 text-xs">
              <span>
                <span class="sr-only">{m.model_specification_input_modalities()}: </span>{modalityNames(
                  model.modalities?.input,
                )}
              </span>
              <ArrowRightIcon class="size-3.5 text-muted-foreground" aria-hidden="true" />
              <span>
                <span class="sr-only">{m.model_specification_output_modalities()}: </span>{modalityNames(
                  model.modalities?.output,
                )}
              </span>
            </div>
            <div
              class="flex flex-wrap items-center justify-between gap-x-3 gap-y-1 border-t pt-2 text-xs text-muted-foreground">
              <span class="tabular-nums">
                {m.model_specification_context_value({
                  value:
                    model.context_window == null
                      ? m.model_specification_not_registered()
                      : m.model_specification_token_value({ value: formatNumber(model.context_window) }),
                })}
              </span>
              <div class="flex flex-wrap items-center gap-x-2 gap-y-1">
                <span class="sr-only">{m.project_models_price()}: </span>
                {@render price(model.billing)}
              </div>
            </div>
          </article>
        {:else}
          <p class="col-span-full text-sm text-muted-foreground" role="status">{m.models_table_no_results()}</p>
        {/each}
      </div>
    {/if}
  </section>
</RoutePage>

<style>
.model-grid {
  display: grid;
  grid-template-columns: repeat(auto-fill, minmax(min(100%, 19rem), 1fr));
  gap: 0.75rem;
}
</style>
