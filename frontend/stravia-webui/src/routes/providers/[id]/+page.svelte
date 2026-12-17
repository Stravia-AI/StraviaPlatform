<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { afterNavigate, goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { page } from '$app/state'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import ArrowLeftIcon from '@lucide/svelte/icons/arrow-left'
import PlusIcon from '@lucide/svelte/icons/plus'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'

import { ProviderAllowanceRead } from '#lib/provider-allowance-read.svelte.js'
import {
  allowanceStatus,
  allowanceTime,
  allowanceRefreshFailure,
  allowanceErrorMessage,
} from '#lib/provider-allowance-format.js'
import AllowanceReadings from '#lib/components/allowance-readings.svelte'
import { toast } from 'svelte-sonner'
import { getModelChanges, syncToast, syncErrorToast, modelChangeReason } from '#lib/model-changes.js'

import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { effectiveModelDisplayName, logicalModelSecondaryId } from '#lib/logical-model.js'
import { countLinkedModels } from '#lib/provider-list.js'
import { parseEnumParam } from '#lib/url-query-state.js'
import type { Provider, ProviderModelSyncSummary } from '#lib/types.js'
import PageHeader from '#lib/components/page-header.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import RoutePage from '#lib/components/route-page.svelte'
import ProviderAccountHoldPanel from '#lib/components/provider-account-hold-panel.svelte'
import ProviderConnectionView from '#lib/components/provider-connection-view.svelte'
import ProviderCostView from '#lib/components/provider-cost-view.svelte'
import ProviderMark from '#lib/components/provider-mark.svelte'
import ProviderModelCatalog from '#lib/components/provider-model-catalog.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import AccountHoldBadge from '#lib/components/account-hold-badge.svelte'
import AllowanceSuspension from '#lib/components/allowance-suspension.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { tabsListVariants, tabsTriggerVariants } from '#lib/components/ui/tabs/index.js'

const providerId = $derived(page.params.id ?? '')

const PROVIDER_DETAIL_VIEWS = ['connection', 'models', 'routes', 'cost', 'allowance'] as const
type ProviderDetailView = (typeof PROVIDER_DETAIL_VIEWS)[number]

const view = $derived(parseEnumParam(page.url.searchParams, 'view', PROVIDER_DETAIL_VIEWS, 'connection'))
const queryClient = useQueryClient()
const providersQuery = createQuery(() => ({
  queryKey: ['providers'],
  queryFn: admin.providers.list,
  refetchInterval: 15_000,
}))

const providerDescriptorsQuery = createQuery(() => ({
  queryKey: ['provider-descriptors'],
  queryFn: admin.providers.descriptors,
}))

const routesQuery = createQuery(() => ({ queryKey: ['models'], queryFn: admin.models.list }))
let syncStatus = $state<'idle' | 'syncing' | 'success' | 'error'>('idle')
let syncProviderId = $state('')
const changesSheet = getModelChanges()
let syncError = $state('')
let autoSyncStarted = $state(false)
let accountHoldExpanded = $state(true)
const provider = $derived(providersQuery.data?.find((item) => item.id === providerId))
const descriptor = $derived(providerDescriptorsQuery.data?.find((item) => item.provider_id === provider?.vendor))
const channel = $derived(descriptor?.channels.find((item) => item.id === provider?.channel))
const reading = new ProviderAllowanceRead(queryClient, { providers: admin.providers.list, ...admin.allowances }, true)
const allowance = $derived(reading.rows.get(providerId))

// A cached absence while revalidating is not an eligibility decision.
$effect(() => {
  if (
    provider &&
    view === 'allowance' &&
    !allowance &&
    reading.snapshot.hasTargets &&
    !reading.snapshot.fetching &&
    !reading.snapshot.loadError
  ) {
    void goto(resolve(`admin/providers/${encodeURIComponent(providerId)}?view=connection`), { replaceState: true })
  }
})

async function refreshAllowance() {
  const result = await reading.refreshProvider(providerId)
  if (result.status === 'failed') toast.error(localizeBackendErrorMessage(result.error))
  if (result.status === 'refreshed') {
    const failure = allowanceRefreshFailure(result.snapshot)
    if (failure) toast.error(failure)
    else toast.success(m.allowances_refreshed_provider({ provider: result.snapshot.provider_name }))
  }
}
const canDiscoverModels = $derived(channel?.capabilities.includes('model_discovery') ?? false)
const usesProviderModels = $derived(
  Boolean(
    channel?.capabilities.includes('infer') ||
    channel?.capabilities.includes('media_image') ||
    channel?.capabilities.includes('search'),
  ),
)
const effectiveView = $derived<ProviderDetailView>(view === 'models' && !usesProviderModels ? 'connection' : view)

const routeReferences = $derived(
  (routesQuery.data ?? []).flatMap((route) =>
    route.targets
      .filter((target) => target.backend_kind === 'provider' && target.provider_id === providerId)
      .map((target) => ({ route, target })),
  ),
)

const detailTabs: Array<{ id: ProviderDetailView; label: () => string; count?: number }> = $derived([
  { id: 'connection', label: m.provider_detail_tab_connection },
  ...(usesProviderModels ? [{ id: 'models' as const, label: m.provider_detail_tab_models }] : []),
  {
    id: 'routes',
    label: m.provider_detail_tab_routes,
    count: countLinkedModels(providerId, routesQuery.data ?? []) || undefined,
  },
  { id: 'cost', label: m.provider_detail_tab_cost },
  ...(allowance ? [{ id: 'allowance' as const, label: m.allowances_tab }] : []),
])

// Only a completed creation action starts discovery. Bookmarks, reloads and history never replay it.
let createdProvider = $state<string>()
afterNavigate(({ type, from, shallow }) => {
  if (!shallow)
    createdProvider = type === 'goto' && from?.route.id === '/providers' ? page.state.createdProvider : undefined
})
$effect(() => {
  if (createdProvider === providerId && provider && canDiscoverModels && !autoSyncStarted) {
    autoSyncStarted = true
    void syncModels()
  }
})

function handleProviderSaved(saved: Provider): void {
  queryClient.setQueryData<Provider[]>(['providers'], (items) =>
    items?.map((item) => (item.id === saved.id ? saved : item)),
  )
}

async function syncModels(id = providerId): Promise<ProviderModelSyncSummary | undefined> {
  if (id === providerId && !canDiscoverModels) return undefined
  if (id === providerId) {
    syncProviderId = id
    syncStatus = 'syncing'
    syncError = ''
  }
  try {
    const summary = await admin.providers.syncModels(id)
    if (id === providerId) syncStatus = 'success'
    await queryClient.invalidateQueries({ queryKey: ['provider-models', id] })
    await queryClient.invalidateQueries({ queryKey: ['provider-model-sync-state', id] })
    syncToast(summary, changesSheet.reveal, () => void syncModels(id))
    return summary
  } catch (error) {
    if (id === providerId) {
      syncStatus = 'error'
      syncError = modelChangeReason(localizeBackendErrorMessage(error))
    }
    syncErrorToast(error, changesSheet.reveal, () => void syncModels(id))
    await queryClient.invalidateQueries({ queryKey: ['provider-model-sync-state', id] })
    return undefined
  }
}
</script>

<svelte:head>
  <title>{provider ? provider.name.trim() || provider.id : m.common_model_service()} · Stravia</title>
</svelte:head>

{#if providersQuery.isPending}
  <RoutePage>
    <div class="grid min-h-72 place-items-center"><Spinner /></div>
  </RoutePage>
{:else if providersQuery.isError && !provider}
  <RoutePage>
    <PageHeader title={m.common_model_service_details()} />
    <RequestFailure
      title={m.providers_model_services_not_loaded()}
      message={localizeBackendErrorMessage(providersQuery.error)}
      retry={() => providersQuery.refetch()}
      retrying={providersQuery.isFetching} />
    <Button href="/admin/providers" variant="outline">
      <ArrowLeftIcon data-icon="inline-start" />{m.providers_back_model_services()}
    </Button>
  </RoutePage>
{:else if !provider}
  <RoutePage>
    <PageHeader title={m.providers_model_service_not_found()} />
    <Button href="/admin/providers" variant="outline">
      <ArrowLeftIcon data-icon="inline-start" />{m.providers_back_model_services()}
    </Button>
  </RoutePage>
{:else}
  <RoutePage resource={effectiveView === 'allowance' ? 'entry' : undefined}>
    <PageHeader title={provider.name.trim() || provider.id}>
      {#snippet meta()}
        {@const credentialInvalid = provider.credential_status === 'invalid'}
        {@const accountHold = provider.account_hold}
        <div class="flex flex-wrap items-center gap-2">
          <ProviderMark
            icon={descriptor?.catalog_id ?? provider.preset_key ?? provider.vendor ?? 'custom'}
            name={provider.name}
            logo={provider.id} />
          {#if provider.vendor}<TechnicalValue value={provider.vendor} copyable class="text-muted-foreground" />{/if}
          {#if provider.protocol && provider.protocol !== provider.vendor}<TechnicalValue
              value={provider.protocol}
              copyable
              class="text-muted-foreground" />{/if}
          <StatusIndicator
            compact
            label={provider.is_enabled ? m.common_enabled_status() : m.common_disabled_status()}
            tone={provider.is_enabled ? 'healthy' : 'neutral'} />
          {#if credentialInvalid}<StatusIndicator compact tone="error" label={m.providers_credential_invalid()} />{/if}
          {#if accountHold}
            <AccountHoldBadge
              hold={accountHold}
              expanded={accountHoldExpanded}
              onclick={() => (accountHoldExpanded = !accountHoldExpanded)} />
          {/if}
          {#if provider.allowance_suspension}<AllowanceSuspension suspension={provider.allowance_suspension} />{/if}
          {#if provider.model_allowance_suspension}
            <StatusIndicator
              compact
              tone="warning"
              label={provider.model_allowance_suspension === 'partial'
                ? m.model_allowance_partial()
                : m.model_allowance_all()} />
          {/if}
        </div>
      {/snippet}
      {#snippet actions()}
        {#if usesProviderModels}
          <Button variant="outline" href={`/admin/models/new?provider=${encodeURIComponent(provider.id)}`}>
            <PlusIcon data-icon="inline-start" />{m.providers_use_model()}
          </Button>
        {/if}
      {/snippet}
    </PageHeader>
    {#if providersQuery.isError}
      <RequestFailure
        title={m.providers_model_services_not_loaded()}
        message={localizeBackendErrorMessage(providersQuery.error)}
        retry={() => providersQuery.refetch()}
        retrying={providersQuery.isFetching} />
    {/if}
    {#if reading.snapshot.loadError}
      <RequestFailure
        title={m.allowances_load_failed()}
        message={localizeBackendErrorMessage(reading.snapshot.loadError)}
        retry={reading.retryTargets}
        retrying={reading.snapshot.fetching} />
    {/if}
    <nav class={tabsListVariants()} data-variant="default" aria-label={m.common_model_service_details()}>
      {#each detailTabs as item (item.id)}
        <a
          class={tabsTriggerVariants({ class: 'max-sm:gap-1 max-sm:px-1.5' })}
          data-state={effectiveView === item.id ? 'active' : 'inactive'}
          aria-label={item.id === 'allowance' && allowance?.summary.state === 'alert'
            ? item.label() + ' · ' + m.allowances_alerts()
            : undefined}
          aria-current={effectiveView === item.id ? 'page' : undefined}
          href={resolve(`admin/providers/${encodeURIComponent(providerId)}?view=${encodeURIComponent(item.id)}`)}>
          {item.label()}
          {#if item.id === 'allowance' && allowance?.summary.state === 'alert'}
            <span
              aria-hidden="true"
              class={allowance.summary.windows[0].risk === 3
                ? 'size-1.5 rotate-45 rounded-[1px] bg-destructive'
                : 'size-1.5 rounded-full bg-warning'}></span>
          {/if}
          {#if item.count}<Badge variant="secondary">{item.count}</Badge>{/if}
        </a>
      {/each}
    </nav>

    {#key providerId}
      {#if provider.account_hold}
        <ProviderAccountHoldPanel
          providerId={provider.id}
          providerName={provider.name.trim() || provider.id}
          hold={provider.account_hold}
          collapsible
          bind:open={accountHoldExpanded}
          class={effectiveView === 'connection' ? 'content-column' : 'w-full'} />
      {/if}
      {#if effectiveView === 'connection'}
        <ProviderConnectionView {provider} onSaved={handleProviderSaved} />
      {:else if effectiveView === 'cost'}
        <ProviderCostView {provider} allowance={provider.is_enabled ? allowance?.entry.snapshot : undefined} />
      {:else if effectiveView === 'allowance'}
        {#if allowance}
          {@const { entry, summary } = allowance}
          {@const snapshot = entry.snapshot}
          <section class="route-section @container flex flex-col gap-3" aria-labelledby="allowance-details">
            <div class="flex flex-wrap items-center gap-3">
              <h2 id="allowance-details" class="font-structural text-base font-semibold">{m.allowances_detail()}</h2>
              {#if snapshot?.plan_label}<span class="text-muted-foreground">{snapshot.plan_label}</span>{/if}
              <div class="ms-auto flex flex-wrap items-center gap-2">
                <Button variant="outline" href="/admin/providers/allowances">{m.allowances_title()}</Button>
                <Button
                  variant="outline"
                  href={resolve(`admin/providers/allowances?provider=${encodeURIComponent(providerId)}`)}>
                  {m.allowances_manage_connection()}
                </Button>
                <Button
                  variant="outline"
                  onclick={refreshAllowance}
                  disabled={!entry.canRefresh}
                  aria-busy={entry.refreshing}>
                  {#if entry.refreshing}<Spinner aria-hidden="true" data-icon="inline-start" />{:else}<RefreshCwIcon
                      data-icon="inline-start" />{/if}{m.common_refresh()}
                </Button>
              </div>
            </div>
            {#if summary.state === 'stale' || summary.state === 'failed' || summary.state === 'unchecked'}
              <StatusIndicator compact {...allowanceStatus(summary, entry.refreshing)} />
            {/if}
            <AllowanceReadings {summary} detail fetchedAt={snapshot?.fetched_at} guarded={snapshot?.guard_supported} />
            {#if entry.checkError}<p role="alert">{localizeBackendErrorMessage(entry.checkError)}</p>
            {:else if entry.credentialInvalid}<p>{m.allowances_credential_invalid()}</p>
            {:else if snapshot?.error}<p>{allowanceErrorMessage(snapshot.error.category)}</p>{/if}
            {#if summary.state === 'stale'}<p>{m.allowances_history()}</p>
            {:else if snapshot?.fetched_at}
              <p class="text-xs text-muted-foreground">
                {m.allowances_last_updated({ time: allowanceTime(snapshot.fetched_at) })}
                {#if summary.windows.some(({ item }) => item.kind !== 'balance')}
                  · {m.allowances_updated_hint()}{/if}
              </p>
            {/if}
            {#if snapshot?.missing_guarded_keys?.length}<p class="text-warning">{m.allowances_missing_guards()}</p>{/if}
          </section>
        {:else if reading.snapshot.loading || reading.snapshot.fetching}<Spinner
            aria-label={m.allowances_loading()} />{/if}
      {:else if effectiveView === 'models' && usesProviderModels}
        {#if syncProviderId === providerId && (syncStatus === 'syncing' || syncStatus === 'error')}
          <section class="rounded-xl border p-4" aria-live="polite">
            {#if syncStatus === 'syncing'}
              <div class="flex items-center gap-3">
                <Spinner />
                <div>
                  <p class="font-medium">{m.providers_syncing_models()}</p>
                  <p class="text-sm text-muted-foreground">
                    {m.providers_checking_service_latest_models_keep_using_page()}
                  </p>
                </div>
              </div>
            {:else if syncStatus === 'error'}
              <div class="flex flex-wrap items-center justify-between gap-3">
                <div>
                  <p class="font-medium text-destructive">
                    {autoSyncStarted
                      ? m.providers_connection_saved_but_models_couldn_t_synced()
                      : m.model_changes_failed()}
                  </p>
                  <p class="mt-1 text-sm text-muted-foreground">{syncError}</p>
                </div>
                <Button variant="outline" onclick={() => void syncModels()}>
                  <RefreshCwIcon data-icon="inline-start" />{m.common_try_again()}
                </Button>
              </div>
            {/if}
          </section>
        {/if}
        <ProviderModelCatalog
          providerId={provider.id}
          routes={routesQuery.data ?? []}
          routeReferencesReady={!routesQuery.isPending && !routesQuery.isError}
          onSync={canDiscoverModels ? syncModels : undefined} />
      {:else}
        <section class="route-section" aria-labelledby="provider-route-references-title">
          <h2 id="provider-route-references-title" class="sr-only">{m.providers_used_models()}</h2>
          {#if routesQuery.isPending}
            <div class="grid min-h-32 place-items-center"><Spinner /></div>
          {:else if routesQuery.isError}
            <div class="flex flex-wrap items-center justify-between gap-3 border-y py-4">
              <p class="text-sm text-destructive">
                {localizeBackendErrorMessage(routesQuery.error)}
              </p>
              <Button variant="outline" onclick={() => void routesQuery.refetch()}>
                <RefreshCwIcon data-icon="inline-start" />{m.common_retry()}
              </Button>
            </div>
          {:else if routeReferences.length === 0}
            <div class="flex flex-col items-center gap-3 rounded-xl border border-dashed px-4 py-10 text-center">
              <p class="text-sm text-muted-foreground">{m.providers_no_models_use_model_service_yet()}</p>
              {#if usesProviderModels}
                <Button
                  variant="outline"
                  href={resolve(`admin/providers/${encodeURIComponent(providerId)}?view=models`)}>
                  {m.providers_browse_service_models()}
                </Button>
              {/if}
            </div>
          {:else}
            <!-- 带列名的紧凑列：宽时表头 + 三列靠左，窄时每行用标签区分三个值。 -->
            {@const columns = '@min-[40rem]/route-references:grid-cols-[minmax(10rem,22rem)_minmax(10rem,26rem)_5rem]'}
            <div role="table" aria-label={m.providers_used_models()} class="@container/route-references border-y">
              <div
                role="row"
                class={[
                  'hidden gap-x-8 border-b py-2 text-xs font-medium text-muted-foreground @min-[40rem]/route-references:grid',
                  columns,
                ]}>
                <div role="columnheader">{m.providers_route_client_model()}</div>
                <div role="columnheader">{m.providers_route_upstream_model()}</div>
                <div role="columnheader">{m.providers_route_priority()}</div>
              </div>
              {#each routeReferences as reference (reference.target.id)}
                {@const sameId = reference.target.model === reference.route.model_id}
                <div
                  role="row"
                  class={[
                    'grid gap-x-8 gap-y-2 py-3 not-first:border-t @min-[40rem]/route-references:items-start',
                    columns,
                  ]}>
                  <div role="cell" class="min-w-0">
                    <span class="block text-xs text-muted-foreground @min-[40rem]/route-references:hidden">
                      {m.providers_route_client_model()}
                    </span>
                    <a
                      class="block font-medium hover:underline"
                      href={resolve(`admin/models/${encodeURIComponent(reference.route.model_id)}`)}>
                      <span class="block break-words">{effectiveModelDisplayName(reference.route)}</span>
                      {#if logicalModelSecondaryId(reference.route)}
                        <span class="block break-all font-technical text-xs font-normal text-muted-foreground">
                          {reference.route.model_id}
                        </span>
                      {/if}
                    </a>
                  </div>
                  <div role="cell" class="min-w-0">
                    <span class="block text-xs text-muted-foreground @min-[40rem]/route-references:hidden">
                      {m.providers_route_upstream_model()}
                    </span>
                    {#if sameId}
                      <span class="text-sm text-muted-foreground">{m.providers_route_same_id()}</span>
                    {:else}
                      <TechnicalValue value={reference.target.model} copyable />
                    {/if}
                  </div>
                  <div role="cell" class="min-w-0">
                    <span class="block text-xs text-muted-foreground @min-[40rem]/route-references:hidden">
                      {m.providers_route_priority()}
                    </span>
                    <Badge variant="outline" class="font-technical">{reference.target.priority}</Badge>
                  </div>
                </div>
              {/each}
            </div>
          {/if}
        </section>
      {/if}
    {/key}
  </RoutePage>
{/if}
