<script lang="ts">
import CopyIcon from '@lucide/svelte/icons/copy'
import SearchIcon from '@lucide/svelte/icons/search'
import { createQuery } from '@tanstack/svelte-query'
import { toast } from 'svelte-sonner'
import { admin, currencyQueryOptions, proxyBase } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { copyText } from '#lib/clipboard.js'
import PageHeader from '#lib/components/page-header.svelte'
import { tokenPriceGroups } from '#lib/components/price-form.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { formatNumber } from '#lib/format.js'
import { effectiveModelDisplayName } from '#lib/logical-model.js'
import { specificationModality } from '#lib/model-specification.js'
import { currencyForKind } from '#lib/money.js'
import * as m from '#lib/paraglide/messages.js'
import { projectModelExample } from '#lib/project-models.js'
import { getProjectWorkspace } from '#lib/project-workspace.js'
import { billingUnitSuffix } from '#lib/route-billing-form.js'
import type { ProjectModel, RouteBilling } from '#lib/types.js'

const project = getProjectWorkspace()
const directory = createQuery(() => {
  const id = project().id
  return { queryKey: ['project-models', id], queryFn: () => admin.projects.models(id), gcTime: 0, staleTime: 0 }
})
const currency = createQuery(() => currencyQueryOptions())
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

function modalityNames(values?: string[]) {
  return (
    values?.map((value) => specificationModality(value).label()).join(' · ') || m.model_specification_not_registered()
  )
}

async function copyExample(model: ProjectModel, button: HTMLElement) {
  try {
    const host = await proxyBase()
    if (!button.isConnected) return
    await copyText(projectModelExample(model, host), button)
    toast.success(m.common_copied_clipboard())
  } catch {
    toast.error(m.common_not_copy_clipboard())
  }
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
    {#if billing.mode === 'per_token'}
      <span class="text-muted-foreground">{m.pricing_unit_help()}</span>
      {#each tokenPriceGroups(billing.price, currency.data?.symbol) as group (group.label)}
        <div class="mt-1 flex flex-wrap gap-x-3 gap-y-1">
          <span>{group.label}</span>
          {#each group.prices as item (item.key)}
            <span>{item.label} <span class="font-technical">{item.symbol}{item.value}</span></span>
          {/each}
        </div>
      {:else}
        {m.billing_unknown()}
      {/each}
    {:else}
      <span class="font-technical">{currencyForKind(billing.currency, currency.data).symbol}{billing.amount}</span>
      {billingUnitSuffix(billing.mode)}
    {/if}
    {#if peak}
      <div class="mt-1">
        {m.pricing_peak_title()} ×{peak.multiplier} · {peak.weekdays.map((day) => weekdays[day - 1]()).join(', ')} · {peak.ranges
          .map((range) => range.start + '–' + range.end)
          .join(', ')} ({peak.timezone})
      </div>
    {/if}
  {/if}
{/snippet}

<div class="route-page">
  <PageHeader title={m.project_models_title()} />
  <section class="route-section">
    {#if directory.error || currency.error}
      <RequestFailure
        title={m.project_models_failed()}
        message={localizeBackendErrorMessage(directory.error ?? currency.error)}
        retry={() => Promise.all([directory.refetch(), currency.refetch()])}
        retrying={directory.isFetching || currency.isFetching} />
    {:else if directory.isPending || currency.isPending}
      <Skeleton class="h-24 w-full" />
    {:else if !directory.data?.length}
      <p class="text-sm text-muted-foreground">{m.project_models_empty()}</p>
    {:else}
      <InputGroup.Root class="mb-4 max-w-sm">
        <InputGroup.Input
          type="search"
          bind:value={search}
          aria-label={m.provider_model_catalog_search_models()}
          placeholder={m.api_key_editor_search_models()} />
        <InputGroup.Addon><SearchIcon /></InputGroup.Addon>
      </InputGroup.Root>
      <div class="divide-y border-y">
        {#each matches as model (model.id)}
          {@const name = effectiveModelDisplayName(model)}
          <article
            aria-label={name}
            class="flex flex-wrap items-start justify-between gap-4 py-5 text-sm [overflow-wrap:anywhere]">
            <div class="min-w-0 flex-1 basis-96">
              <h2 class="text-base font-semibold">{name}</h2>
              <p class="mt-1 text-muted-foreground">
                {m.model_specification_model_id()} ·
                <code class="font-technical select-all text-foreground">{model.model_id}</code>
              </p>
              <dl
                class="mt-4 grid grid-cols-2 gap-3 sm:grid-cols-3 [&_dt]:mb-1 [&_dt]:text-xs [&_dt]:text-muted-foreground">
                <div>
                  <dt>{m.model_specification_input_modalities()}</dt>
                  <dd>{modalityNames(model.modalities?.input)}</dd>
                </div>
                <div>
                  <dt>{m.model_specification_output_modalities()}</dt>
                  <dd>{modalityNames(model.modalities?.output)}</dd>
                </div>
                <div>
                  <dt>{m.model_specification_context()}</dt>
                  <dd class="tabular-nums">
                    {model.context_window == null
                      ? m.model_specification_not_registered()
                      : m.model_specification_token_value({ value: formatNumber(model.context_window) })}
                  </dd>
                </div>
                <div class="col-span-full">
                  <dt>{m.project_models_price()}</dt>
                  <dd>{@render price(model.billing)}</dd>
                </div>
              </dl>
            </div>
            <Button
              variant="outline"
              size="sm"
              onclick={(event: MouseEvent & { currentTarget: HTMLElement }) => copyExample(model, event.currentTarget)}>
              <CopyIcon data-icon="inline-start" />{m.project_models_copy()}
            </Button>
          </article>
        {:else}
          <p class="py-5 text-sm text-muted-foreground" role="status">{m.models_table_no_results()}</p>
        {/each}
      </div>
    {/if}
  </section>
</div>
