<script lang="ts">
import { refreshSnapshots, snapshotStale, writeOutcome } from '#lib/resource-writes.js'
import { verifySnapshot, verifyingWrites } from '#lib/snapshot-policy.js'
import * as m from '#lib/paraglide/messages.js'
import { afterNavigate, goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { page } from '$app/state'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import ArrowLeftIcon from '@lucide/svelte/icons/arrow-left'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'

import { ProviderAllowanceRead } from '#lib/provider-allowance-read.svelte.js'
import { allowanceErrorMessage } from '#lib/provider-allowance-format.js'
import ProviderAllowanceView from '#lib/components/provider-allowance-view.svelte'
import { toast } from 'svelte-sonner'
import { getModelChanges, syncToast, syncErrorToast, modelChangeReason } from '#lib/model-changes.js'

import { admin, refreshProviderConnection } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { effectiveModelDisplayName, logicalModelSecondaryId } from '#lib/logical-model.js'
import { countLinkedModels } from '#lib/provider-list.js'
import { parseEnumParam } from '#lib/url-query-state.js'
import type { Provider, ProviderModelSyncSummary } from '#lib/types.js'
import PageHeader from '@dawnroof/ui/components/page-header'
import RequestFailure from '#lib/components/request-failure.svelte'
import RoutePage from '@dawnroof/ui/components/route-page'
import RouteTabs from '#lib/components/route-tabs.svelte'
import ProviderAccountHoldPanel from '#lib/components/provider-account-hold-panel.svelte'
import ProviderConnectionView from '#lib/components/provider-connection-view.svelte'
import ProviderCostView from '#lib/components/provider-cost-view.svelte'
import ProviderMark from '#lib/components/provider-mark.svelte'
import ProviderModelCatalog from '#lib/components/provider-model-catalog.svelte'
import StatusIndicator from '@dawnroof/ui/components/status-indicator'
import AccountHoldBadge from '#lib/components/account-hold-badge.svelte'
import AllowanceSuspension from '#lib/components/allowance-suspension.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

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
const changesSheet = getModelChanges()
// Returning to the same provider starts a new session, not the old in-flight sync.
class SyncSession {
  status = $state<'idle' | 'syncing' | 'success' | 'error'>('idle')
  error = $state('')
  automatic = $state(false)
  readonly id: string

  constructor(id: string) {
    this.id = id
  }
}
const syncSession = $derived(new SyncSession(providerId))
let accountHoldExpanded = $state(true)
const pendingVerification = verifyingWrites(queryClient, 'providers')
const staleProviders = $derived(pendingVerification.has(providerId))
const routeReferencesReady = $derived.by(() => {
  const ready = routesQuery.isSuccess
  const stale = snapshotStale(queryClient, ['models'], routesQuery)
  return ready && !stale
})
const provider = $derived(providersQuery.data?.find((item) => item.id === providerId))
const descriptor = $derived(providerDescriptorsQuery.data?.find((item) => item.provider_id === provider?.vendor))
const channel = $derived(descriptor?.channels.find((item) => item.id === (provider?.channel ?? 'default')))
const reading = ProviderAllowanceRead.use('provider')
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

const allowanceEntry = $derived(view === 'allowance' ? allowance?.entry : undefined)
const accountHold = $derived(allowanceEntry?.target.account_hold ?? provider?.account_hold)
const suspension = $derived(allowanceEntry ? allowanceEntry.target.suspension : provider?.allowance_suspension)
const legacyVerification = $derived.by(() => {
  const error = allowanceEntry?.snapshot?.error
  if (!accountHold && !allowanceEntry?.credentialInvalid && error?.category === 'verification_required') {
    return { kind: error.verification?.kind ?? 'verify' }
  }
})

async function refreshVerification() {
  const outcome = await reading.refreshProvider(providerId)
  if (outcome.status === 'failed') throw outcome.error
  if (outcome.status === 'ignored') return null

  const { snapshot } = outcome
  if (snapshot.error?.category === 'verification_required') return {}
  if (snapshot.error) {
    return { message: allowanceErrorMessage(snapshot.error.category) }
  }
  if (snapshot.status === 'fresh' && !snapshot.account_hold) {
    toast.success(m.allowances_refreshed_provider({ provider: snapshot.provider_name }))
  }
  return null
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

function detailHref(id: ProviderDetailView) {
  return `admin/providers/${encodeURIComponent(providerId)}?view=${encodeURIComponent(id)}` as const
}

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
  if (createdProvider === providerId && provider && canDiscoverModels && !syncSession.automatic) {
    syncSession.automatic = true
    void syncModels()
  }
})

async function verifyProviderWrite(id: string, saved?: Provider, partial = false) {
  await queryClient.cancelQueries({ queryKey: ['providers'], exact: true })
  if (saved)
    queryClient.setQueryData<Provider[]>(['providers'], (items) =>
      items?.map((item) => (item.id === id ? saved : item)),
    )
  // partial 已有可信的配置快照，需要保留当前草稿的授权失败提示和会话。
  if (!partial) return verifySnapshot(queryClient, 'providers', id, [['provider-models', id]])
  const result = await refreshProviderConnection(queryClient, id)
  if (result === 'stale') return verifySnapshot(queryClient, 'providers', id)
  return result
}

const pendingSync = verifyingWrites(queryClient, 'provider-model-sync-state')
async function syncModels(id = providerId, session = syncSession): Promise<ProviderModelSyncSummary | undefined> {
  if (pendingSync.has(id) || session.id !== id || session.status === 'syncing') return undefined
  // 通知跨页面保留；重试原连接时只更新发起操作的会话，不修改后来打开的页面。
  const retry = () => void syncModels(id, session)
  const syncKey = ['provider-model-sync-state', id]
  // 尚未读过状态时，不能把回读到的历史失败归到这次操作。已读但无记录则是有效的空基线。
  const baseline = queryClient.getQueryData<{ last_check: ProviderModelSyncSummary | null }>(syncKey)
  const previous = baseline ? (baseline.last_check?.record_id ?? null) : undefined
  session.status = 'syncing'
  session.error = ''
  try {
    const summary = await admin.providers.syncModels(id)
    // 同步期间可能已离开当前详情页：主查询失活时改为失效缓存并仅核实仍活跃的关联视图，避免误报刷新失败而吞掉完成提示。
    const syncActive = Boolean(queryClient.getQueryCache().find({ queryKey: syncKey, exact: true })?.isActive())
    const refreshKeys = [syncKey, ['provider-models', id], ['providers']]
    const refreshed = syncActive
      ? await verifySnapshot(queryClient, 'provider-model-sync-state', id, [['provider-models', id], ['providers']])
      : (await Promise.all(refreshKeys.map((queryKey) => queryClient.cancelQueries({ queryKey }))),
        await refreshSnapshots(queryClient, refreshKeys))
    if (refreshed === 'stale') {
      session.status = 'idle'
      toast.warning(m.operation_refresh_failed())
      return undefined
    }
    session.status = 'success'
    syncToast(summary, changesSheet.reveal, retry)
    return session === syncSession ? summary : undefined
  } catch (error) {
    const outcome = writeOutcome(error)
    if (outcome !== 'none') {
      session.status = 'idle'
      const result = await verifySnapshot(queryClient, 'provider-model-sync-state', id, [
        ['provider-models', id],
        ['providers'],
      ])
      toast.warning(
        outcome === 'unknown'
          ? m.providers_write_unknown()
          : result === 'stale'
            ? m.operation_refresh_failed()
            : m.operation_committed(),
      )
      return undefined
    }
    // 只展示本次手动同步新写入的失败记录，不信任错误正文中的诊断信息。
    await queryClient.cancelQueries({ queryKey: syncKey, exact: true })
    await queryClient.invalidateQueries({ queryKey: syncKey, exact: true, refetchType: 'none' })
    let failure: ProviderModelSyncSummary | undefined
    try {
      const { last_check } = await queryClient.fetchQuery({
        queryKey: syncKey,
        queryFn: ({ signal }) => admin.providers.syncState(id, signal),
        retry: false,
        networkMode: 'always',
      })
      if (
        previous !== undefined &&
        last_check?.source === 'manual_sync' &&
        last_check.outcome === 'failure' &&
        last_check.record_id &&
        last_check.record_id !== previous
      )
        failure = last_check
    } catch (readError) {
      toast.warning(localizeBackendErrorMessage(readError))
    }
    session.status = 'error'
    session.error = modelChangeReason(localizeBackendErrorMessage(error))
    if (failure) syncToast(failure, changesSheet.reveal, retry)
    else syncErrorToast(error, retry)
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
  <RoutePage class="route-tabbed provider-detail">
    <PageHeader inlineActionsOnMobile title={provider.name.trim() || provider.id}>
      {#snippet mark()}
        <ProviderMark
          class="size-full"
          icon={descriptor?.catalog_id ?? provider.preset_key ?? provider.vendor ?? 'custom'}
          name={provider.name}
          logo={provider.id} />
      {/snippet}
      {#snippet details()}
        {#if provider.vendor}<TechnicalValue value={provider.vendor} copyable class="text-muted-foreground" />{/if}
        {#if provider.protocol && provider.protocol !== provider.vendor}
          <TechnicalValue value={provider.protocol} copyable class="text-muted-foreground" />
        {/if}
      {/snippet}
      {#snippet meta()}
        {@const credentialInvalid = provider.credential_status === 'invalid'}
        <div class="flex min-w-0 flex-wrap items-center gap-2">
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
          {#if suspension}<AllowanceSuspension {suspension} />{/if}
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
    <RouteTabs label={m.common_model_service_details()} items={detailTabs} current={effectiveView} href={detailHref}>
      {#snippet suffix(item: (typeof detailTabs)[number])}
        {#if item.id === 'allowance' && allowance?.summary.state === 'alert'}
          <span class="sr-only"> · {m.allowances_alerts()}</span>
          <span
            aria-hidden="true"
            class={allowance.summary.windows[0].risk === 3
              ? 'me-0.5 size-1.5 rotate-45 rounded-[1px] bg-destructive'
              : 'size-1.5 rounded-full bg-warning'}></span>
        {/if}
        {#if item.count}
          <Badge variant="secondary" class="@max-[20rem]/route-page:sr-only">{item.count}</Badge>
        {/if}
      {/snippet}
    </RouteTabs>

    {#key providerId}
      {#if accountHold || legacyVerification}
        <ProviderAccountHoldPanel
          providerId={provider.id}
          providerName={provider.name.trim() || provider.id}
          hold={accountHold ?? undefined}
          {legacyVerification}
          refreshAllowance={legacyVerification ? refreshVerification : undefined}
          fallbackAccountLabel={allowanceEntry?.snapshot?.account_label}
          descriptionPrefix={allowanceEntry?.snapshot?.status === 'stale' ? m.allowances_stale_message() : undefined}
          disabled={allowanceEntry && !allowanceEntry.canRefresh}
          testId={allowanceEntry
            ? `allowance-${accountHold ? 'account-hold' : 'verification'}-${providerId}`
            : undefined}
          collapsible={Boolean(accountHold)}
          bind:open={accountHoldExpanded}
          class={effectiveView === 'connection'
            ? 'content-column'
            : effectiveView === 'allowance'
              ? 'content-column wrap-anywhere [--route-column-width:var(--entry-max-width)]'
              : 'w-full'} />
      {/if}
      {#if effectiveView === 'connection'}
        <ProviderConnectionView {provider} {staleProviders} {verifyProviderWrite} />
      {:else if effectiveView === 'cost'}
        <ProviderCostView {provider} allowance={provider.is_enabled ? allowance?.entry.snapshot : undefined} />
      {:else if effectiveView === 'allowance'}
        <RoutePage resource="entry">
          {#if allowance}
            <ProviderAllowanceView {allowance} {reading} />
          {:else if reading.snapshot.loading || reading.snapshot.fetching}
            <Spinner aria-label={m.allowances_loading()} />
          {/if}
        </RoutePage>
      {:else if effectiveView === 'models' && usesProviderModels}
        {#if syncSession.status === 'syncing' || syncSession.status === 'error'}
          <section class="rounded-xl border p-4" aria-live="polite">
            {#if syncSession.status === 'syncing'}
              <div class="flex items-center gap-3">
                <Spinner />
                <div>
                  <p class="font-medium">{m.providers_syncing_models()}</p>
                  <p class="text-sm text-muted-foreground">
                    {m.providers_checking_service_latest_models_keep_using_page()}
                  </p>
                </div>
              </div>
            {:else if syncSession.status === 'error'}
              <div class="flex flex-wrap items-center justify-between gap-3">
                <div>
                  <p class="font-medium text-destructive">
                    {syncSession.automatic
                      ? m.providers_connection_saved_but_models_couldn_t_synced()
                      : m.model_changes_failed()}
                  </p>
                  <p class="mt-1 text-sm text-muted-foreground">{syncSession.error}</p>
                </div>
                <Button variant="outline" onclick={() => void syncModels()}>
                  <RefreshCwIcon data-icon="inline-start" />{m.common_try_again()}
                </Button>
              </div>
            {/if}
          </section>
        {/if}
        <ProviderModelCatalog
          channelCapabilities={channel?.capabilities ?? []}
          connectionHref={resolve(detailHref('connection'))}
          {provider}
          providers={providersQuery.data ?? []}
          routes={routesQuery.data ?? []}
          {routeReferencesReady}
          syncing={syncSession.status === 'syncing'}
          onSync={syncModels} />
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
