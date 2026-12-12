<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { renderSnippet } from '@tanstack/svelte-table'
import MoreHorizontalIcon from '@lucide/svelte/icons/more-horizontal'
import PlusIcon from '@lucide/svelte/icons/plus'
import SearchIcon from '@lucide/svelte/icons/search'
import { tick } from 'svelte'
import { toast } from 'svelte-sonner'
import { admin, currencyQueryOptions, invalidateRouteCatalogs } from '#lib/admin-client.js'
import { resumeModelAllowances } from '#lib/model-allowance-suspension.js'
import { getModelChanges } from '#lib/model-changes.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { accountHoldReasonLabel } from '#lib/provider-account-hold.js'
import { providerOAuthStatusLabel } from '#lib/provider-oauth.js'
import { getDataTableLabels } from '#lib/data-table-labels.js'
import { formatLogTime } from '#lib/format.js'
import { effectiveModelDisplayName, logicalModelSecondaryId } from '#lib/logical-model.js'
import {
  countLinkedModels,
  providerCostSortValue,
  providerCostState,
  providerInventorySortValue,
  providerInventoryState,
  type ProviderListRow,
} from '#lib/provider-list.js'
import { liveStatsWindow } from '#lib/stats-window.js'
import {
  providerConnectionCheckFailureMessage,
  providerConnectionCheckSuccessMessage,
  providerConnectionCheckUnsupportedMessage,
} from '#lib/provider-connection-check.js'

import type {
  ImageCapabilityDrift,
  Provider,
  ProviderDescriptor,
  ProviderOAuthStatus,
  Route,
  VendorChannelDescriptor,
} from '#lib/types.js'
import PageHeader from '#lib/components/page-header.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import ProviderEditor from '#lib/components/provider-editor.svelte'
import ProviderOAuthAuthorization from '#lib/components/provider-oauth-authorization.svelte'
import ProviderMark from '#lib/components/provider-mark.svelte'
import { serializeRouteTarget } from '#lib/components/route-targets-form.js'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import AccountHoldBadge from '#lib/components/account-hold-badge.svelte'
import AllowanceSuspension from '#lib/components/allowance-suspension.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Checkbox } from '#lib/components/ui/checkbox/index.js'
import {
  DataTable,
  createDataTableColumnHelper,
  type DataTableCellContext,
  type DataTableRowPointerEvent,
} from '#lib/components/ui/data-table/index.js'

import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'
import * as Dialog from '#lib/components/ui/dialog/index.js'
import * as Empty from '#lib/components/ui/empty/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'

const queryClient = useQueryClient()
// 成本列固定展示近 30 天；详情页的成本页签提供 24 小时 / 7 天 / 30 天切换。
const COST_WINDOW_MS = 30 * 86_400_000
const providersQuery = createQuery(() => ({
  queryKey: ['providers'],
  queryFn: admin.providers.list,
  refetchInterval: 15_000,
}))
const modelsQuery = createQuery(() => ({ queryKey: ['models'], queryFn: admin.models.list }))
const currencyQuery = createQuery(() => currencyQueryOptions())
const statsQuery = createQuery(() => ({
  queryKey: ['stats-providers', 'provider-list'],
  queryFn: () => admin.stats.providers(liveStatsWindow(COST_WINDOW_MS)),
  refetchInterval: 60_000,
}))

const profileDescriptorsQuery = createQuery(() => ({
  queryKey: ['provider-descriptors'],
  queryFn: admin.providers.descriptors,
}))
const capabilityDriftsQuery = createQuery(() => ({
  queryKey: ['image-capability-drifts'],
  queryFn: admin.providers.capabilityDrifts,
  refetchInterval: 60_000,
}))

let editorOpen = $state(false)
// 桌面表格与窄屏列表共用同一搜索状态。
let query = $state('')
const changesSheet = getModelChanges()
let deleteTarget = $state<Provider>()
let deleteOpen = $state(false)
let deleting = $state(false)
let removingTargetId = $state<string>()
let targetDeletionError = $state('')
let copyTarget = $state<Provider>()
let copyOpen = $state(false)
let appendTargets = $state(false)
let actingProviderId = $state<string>()
let resumingProviderIds = $state<string[]>([])
let reauthorizationTarget = $state<Provider>()
let reauthorizationOpen = $state(false)
let reauthorizationSessionId = $state<string>()
let reauthorizationBinding = $state(false)
let reauthorizationError = $state('')
let reauthorization = $state<{ begin: () => Promise<void>; consume: () => void }>()
const providers = $derived(providersQuery.data ?? [])
const providersEmpty = $derived(providersQuery.isSuccess && providers.length === 0)
const normalizedQuery = $derived(query.trim().toLocaleLowerCase())
const statsByProvider = $derived(
  new Map((statsQuery.data ?? []).flatMap((row) => (row.provider_id ? [[row.provider_id, row] as const] : []))),
)
const rows = $derived<ProviderListRow[]>(
  providers.map((provider) => ({
    provider,
    linkedModelCount: modelsQuery.data ? countLinkedModels(provider.id, modelsQuery.data) : null,
    stats: statsByProvider.get(provider.id) ?? null,
  })),
)
const visibleRows = $derived(rows.filter((row) => providerSearchText(row.provider).includes(normalizedQuery)))
const models = $derived(modelsQuery.data ?? [])
const providerDependenciesUnavailable = $derived(modelsQuery.isPending || modelsQuery.isError)

const driftsByProvider = $derived.by(() => {
  const grouped: Record<string, ImageCapabilityDrift[]> = {}
  for (const drift of capabilityDriftsQuery.data ?? []) {
    const existing = grouped[drift.provider_id]
    if (existing) existing.push(drift)
    else grouped[drift.provider_id] = [drift]
  }
  return grouped
})
const providerColumnHelper = createDataTableColumnHelper<ProviderListRow>()
const providerColumns = providerColumnHelper.columns([
  providerColumnHelper.accessor((row) => row.provider.name, {
    id: 'name',
    header: () => m.common_model_service(),
    cell: (context) => renderSnippet(providerIdentityCell, context),
    meta: { label: () => m.common_model_service() },
    size: 260,
  }),
  providerColumnHelper.accessor((row) => row.provider.protocol, {
    id: 'protocol',
    header: () => m.common_protocol(),
    cell: (context) => renderSnippet(providerProtocolCell, context),
    meta: { label: () => m.common_protocol(), width: 'compact' },
    size: 150,
  }),
  providerColumnHelper.accessor((row) => row.provider.is_enabled, {
    id: 'is_enabled',
    header: () => m.common_status(),
    cell: (context) => renderSnippet(providerStatusCell, context),
    meta: { label: () => m.common_status(), width: 'fill' },
    size: 200,
  }),
  providerColumnHelper.accessor((row) => providerInventorySortValue(row.provider), {
    id: 'upstream_models',
    header: () => m.provider_detail_tab_models(),
    cell: (context) => renderSnippet(providerInventoryCell, context),
    meta: { label: () => m.provider_detail_tab_models(), width: 'compact' },
    size: 150,
  }),
  providerColumnHelper.accessor((row) => row.linkedModelCount ?? -1, {
    id: 'linked_models',
    header: () => m.provider_detail_tab_routes(),
    cell: (context) => renderSnippet(providerLinkedModelsCell, context),
    meta: { label: () => m.provider_detail_tab_routes(), width: 'compact' },
    size: 110,
  }),
  providerColumnHelper.accessor(providerCostSortValue, {
    id: 'cost',
    header: () => m.providers_cost_column(),
    cell: (context) => renderSnippet(providerCostCell, context),
    meta: { label: () => m.providers_cost_column(), width: 'compact' },
    size: 150,
  }),
  providerColumnHelper.display({
    id: 'actions',
    header: () => m.common_actions(),
    cell: (context) => renderSnippet(providerActionsCell, context),
    enableHiding: false,
    enableSorting: false,
    meta: { label: () => m.common_actions(), align: 'end', exportable: false, width: 'compact' },
    size: 88,
  }),
])
const providerTableLabels = $derived({
  ...getDataTableLabels(),
  search: m.providers_table_search(),
  noResults: m.providers_table_no_results(),
})

function profileDescriptor(provider: Provider): ProviderDescriptor | undefined {
  return profileDescriptorsQuery.data?.find((descriptor) => descriptor.provider_id === provider.vendor)
}

function providerChannel(provider: Provider): VendorChannelDescriptor | undefined {
  return profileDescriptor(provider)?.channels.find((channel) => channel.id === provider.channel)
}

function providerIcon(provider: Provider): string {
  return profileDescriptor(provider)?.catalog_id ?? provider.preset_key ?? provider.vendor ?? 'custom'
}

function canDiscoverModels(provider: Provider): boolean {
  return providerChannel(provider)?.capabilities.includes('model_discovery') ?? false
}

function providerViewPath(provider: Provider, view: 'models' | 'routes' | 'cost'): string {
  return `admin/providers/${encodeURIComponent(provider.id)}?view=${view}`
}

function providerRowSearchText(row: ProviderListRow): string {
  return providerSearchText(row.provider)
}

// vendor 技术名与 Base URL 不在行内常驻，但仍可搜索。
function providerSearchText(provider: Provider): string {
  return [
    provider.name,
    provider.vendor,
    provider.protocol,
    provider.base_url,
    provider.is_enabled ? m.common_enabled_status() : m.common_disabled_status(),
    provider.account_hold ? accountHoldReasonLabel(provider.account_hold.reason) : undefined,
  ]
    .filter(Boolean)
    .join(' ')
    .toLocaleLowerCase()
}

function oauthStatusLabel(status: ProviderOAuthStatus | undefined): string | undefined {
  return status ? providerOAuthStatusLabel(status) : undefined
}

async function resumeProviderModels(provider: Provider): Promise<void> {
  if (resumingProviderIds.includes(provider.id)) return
  resumingProviderIds.push(provider.id)
  try {
    await resumeModelAllowances(queryClient, provider.id)
  } finally {
    resumingProviderIds = resumingProviderIds.filter((id) => id !== provider.id)
  }
}

function openCreate(): void {
  editorOpen = true
}

function openProvider(provider: Provider, event: MouseEvent): void {
  if (event.target instanceof Element && event.target.closest('a, button, [role="button"]')) return
  void goto(resolve(`admin/providers/${encodeURIComponent(provider.id)}?view=connection`))
}

function getProviderRowId(row: ProviderListRow): string {
  return row.provider.id
}

function handleProviderTableRowClick({ event, original }: DataTableRowPointerEvent<ProviderListRow>): void {
  openProvider(original.provider, event)
}

function providerReferences(provider: Provider): Array<{ route: Route; target: Route['targets'][number] }> {
  return models.flatMap((route) =>
    route.targets
      .filter((target) => target.backend_kind === 'provider' && target.provider_id === provider.id)
      .map((target) => ({ route, target })),
  )
}

function providerSaved(provider: Provider): void {
  const view = canDiscoverModels(provider) ? 'models' : 'connection'
  void goto(resolve(`admin/providers/${encodeURIComponent(provider.id)}?view=${view}`), {
    state: { createdProvider: provider.id },
  })
}

function askDelete(provider: Provider): void {
  if (deleting || actingProviderId === provider.id) return
  deleteTarget = provider
  targetDeletionError = ''
  deleteOpen = true
}

async function deleteModelTarget(route: Route, targetId: string): Promise<void> {
  if (removingTargetId || providerDependenciesUnavailable || route.targets.length <= 1) return
  removingTargetId = targetId
  targetDeletionError = ''
  try {
    const latest = await admin.models.get(route.model_id)
    queryClient.setQueryData<Route[]>(['models'], (current) =>
      current?.map((model) => (model.id === latest.id ? latest : model)),
    )
    if (!latest.targets.some((target) => target.id === targetId)) {
      targetDeletionError = m.providers_destination_changed()
      return
    }
    if (latest.targets.length <= 1) {
      targetDeletionError = m.providers_last_destination_required()
      return
    }
    // unbind 会在最后一个目标消失时删除模型；更新模型始终要求保留目标。
    const updated = await admin.models.update(latest.model_id, {
      targets: latest.targets
        .filter((target) => target.id !== targetId)
        .map((target) => serializeRouteTarget(target, latest.purpose)),
    })
    queryClient.setQueryData<Route[]>(['models'], (current) =>
      current?.map((model) => (model.id === updated.id ? updated : model)),
    )
    toast.success(m.providers_destination_deleted())
    await invalidateRouteCatalogs(queryClient)
  } catch (error) {
    targetDeletionError = localizeBackendErrorMessage(error)
  } finally {
    removingTargetId = undefined
  }
}

function askCopy(provider: Provider): void {
  copyTarget = provider
  appendTargets = false
  copyOpen = true
}

async function reauthorizeProvider(provider: Provider): Promise<void> {
  reauthorizationTarget = provider
  reauthorizationSessionId = undefined
  reauthorizationError = ''
  reauthorizationOpen = true
  await tick()
  await reauthorization?.begin()
}

function authorizationChanged(sessionId: string | undefined, ready: boolean): void {
  reauthorizationSessionId = ready ? sessionId : undefined
  reauthorizationError = ''
  if (ready) void bindAuthorization()
}

async function bindAuthorization(): Promise<void> {
  const provider = reauthorizationTarget
  const sessionId = reauthorizationSessionId
  if (!provider || !sessionId || reauthorizationBinding) return
  reauthorizationBinding = true
  reauthorizationError = ''
  try {
    await admin.providers.bindOAuth(provider.id, sessionId)
    reauthorization?.consume()
    // 先刷新子组件会话状态，避免关闭浮层时把已绑定的会话当作未完成授权取消。
    await tick()
    reauthorizationOpen = false
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: ['providers'] }),
      queryClient.invalidateQueries({ queryKey: ['provider-allowances'] }),
      queryClient.invalidateQueries({ queryKey: ['provider-allowance', provider.id] }),
    ])
    toast.success(m.providers_reauthorization_complete())
  } catch (error) {
    reauthorizationError = localizeBackendErrorMessage(error)
  } finally {
    reauthorizationBinding = false
  }
}

async function toggleProvider(provider: Provider): Promise<void> {
  actingProviderId = provider.id
  try {
    await admin.providers.update(provider.id, { is_enabled: !provider.is_enabled })
    await queryClient.invalidateQueries({ queryKey: ['providers'] })
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    actingProviderId = undefined
  }
}

async function testProvider(provider: Provider): Promise<void> {
  actingProviderId = provider.id
  try {
    const result = await admin.providers.test(provider.id)
    if (result.status === 'passed') {
      toast.success(providerConnectionCheckSuccessMessage(result))
    } else if (result.status === 'unsupported') {
      toast.info(providerConnectionCheckUnsupportedMessage())
    } else if (result.status === 'failed') {
      toast.error(providerConnectionCheckFailureMessage(result))
    }
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    actingProviderId = undefined
  }
}

async function deleteProvider(): Promise<void> {
  if (!deleteTarget || deleting) return
  const providerId = deleteTarget.id
  deleting = true
  actingProviderId = providerId
  try {
    await admin.providers.delete(providerId)
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: ['providers'] }),
      queryClient.invalidateQueries({ queryKey: ['models'] }),
      queryClient.invalidateQueries({ queryKey: ['api-keys'] }),
    ])
    toast.success(m.providers_model_service_deleted())
    deleteOpen = false
    deleteTarget = undefined
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    deleting = false
    actingProviderId = undefined
  }
}

async function copyProvider(): Promise<void> {
  if (!copyTarget) return
  actingProviderId = copyTarget.id
  try {
    await admin.providers.copy(copyTarget.id, { append_targets: appendTargets })
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: ['providers'] }),
      queryClient.invalidateQueries({ queryKey: ['models'] }),
    ])
    toast.success(m.providers_model_service_duplicated())
    copyOpen = false
    copyTarget = undefined
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    actingProviderId = undefined
  }
}
</script>

{#snippet modelChangesAction()}
  <Button data-model-changes-trigger variant="outline" size="sm" onclick={() => changesSheet.show()}>
    {m.model_changes_title()}
  </Button>
{/snippet}

<svelte:head><title>{m.common_model_services()} · Stravia</title></svelte:head>

{#snippet providerPageActions()}
  <Button variant="outline" href="/admin/providers/allowances">{m.allowances_matrix_title()}</Button>
  <Button onclick={openCreate}><PlusIcon data-icon="inline-start" />{m.providers_add()}</Button>
{/snippet}

{#snippet providerActions(provider: Provider)}
  {@const channel = providerChannel(provider)}
  <DropdownMenu.Root>
    <DropdownMenu.Trigger>
      {#snippet child({ props })}
        <Button
          {...props}
          size="icon"
          variant="ghost"
          aria-label={m.providers_more_actions_value({ name: provider.name })}
          aria-busy={resumingProviderIds.includes(provider.id)}>
          {#if resumingProviderIds.includes(provider.id)}<Spinner />{:else}<MoreHorizontalIcon />{/if}
        </Button>
      {/snippet}
    </DropdownMenu.Trigger>
    <DropdownMenu.Content class="w-52" align="end">
      <DropdownMenu.Group>
        {#if provider.model_allowance_suspension}
          <DropdownMenu.Item
            onSelect={() => void resumeProviderModels(provider)}
            disabled={resumingProviderIds.includes(provider.id)}>
            {m.model_allowance_resume_all()}
          </DropdownMenu.Item>
        {/if}
        {#if channel?.auth}
          <DropdownMenu.Item
            onSelect={() => void reauthorizeProvider(provider)}
            disabled={actingProviderId === provider.id || reauthorizationBinding}>
            {m.providers_reauthorize()}
          </DropdownMenu.Item>
        {/if}
        <DropdownMenu.Item
          onSelect={() => void testProvider(provider)}
          disabled={actingProviderId === provider.id}
          title={m.providers_connection_check_saved_hint()}>
          {m.providers_test_connection()}
        </DropdownMenu.Item>
        <DropdownMenu.Item onSelect={() => void toggleProvider(provider)} disabled={actingProviderId === provider.id}>
          {provider.is_enabled ? m.providers_disable_service() : m.providers_enable_service()}
        </DropdownMenu.Item>
        <DropdownMenu.Item onSelect={() => askCopy(provider)}>
          {m.providers_duplicate_service_action()}
        </DropdownMenu.Item>
      </DropdownMenu.Group>
      <DropdownMenu.Separator />
      <DropdownMenu.Group>
        <DropdownMenu.Item
          variant="destructive"
          disabled={deleting || actingProviderId === provider.id}
          onSelect={() => askDelete(provider)}>
          {m.providers_delete_service()}
        </DropdownMenu.Item>
      </DropdownMenu.Group>
    </DropdownMenu.Content>
  </DropdownMenu.Root>
{/snippet}

{#snippet providerIdentityCell(context: DataTableCellContext<ProviderListRow>)}
  {@const provider = context.row.original.provider}
  {@const drifts = driftsByProvider[provider.id] ?? []}
  <div class="flex max-w-60 items-center gap-3">
    <ProviderMark icon={providerIcon(provider)} name={provider.name} logo={provider.id} />
    <div class="min-w-0">
      <p class="truncate font-medium" title={provider.name}>{provider.name}</p>
      {#if drifts.length > 0}
        <Badge
          class="mt-1"
          variant="destructive"
          title={drifts.map((drift) => `${drift.upstream_model}: ${drift.safe_message}`).join('\n')}>
          {m.providers_model_compatibility_warnings({ count: drifts.length })}
        </Badge>
      {/if}
    </div>
  </div>
{/snippet}

{#snippet providerProtocolCell(context: DataTableCellContext<ProviderListRow>)}
  <Badge variant="outline">{context.row.original.provider.protocol || m.provider_config_custom_protocol()}</Badge>
{/snippet}

{#snippet inventoryValue(provider: Provider)}
  {@const inventory = providerInventoryState(provider, canDiscoverModels(provider))}
  {#if inventory.kind === 'unknown' || inventory.kind === 'none'}
    <span class="text-muted-foreground">—</span>
  {:else if inventory.kind === 'unsynced'}
    <span class="text-muted-foreground">{m.providers_inventory_unsynced()}</span>
  {:else}
    <a
      class="flex flex-wrap items-center gap-x-2 gap-y-0.5 hover:underline"
      href={resolve(providerViewPath(provider, 'models'))}
      title={inventory.checkedAt
        ? m.providers_inventory_last_checked({ time: formatLogTime(inventory.checkedAt) })
        : undefined}>
      {#if inventory.total > 0 || inventory.status === 'ok'}
        <span
          class="font-technical tabular-nums"
          aria-label={m.providers_inventory_counts_aria({ available: inventory.available, total: inventory.total })}>
          {inventory.available} / {inventory.total}
        </span>
      {/if}
      {#if inventory.status === 'syncing'}
        <StatusIndicator compact label={m.providers_inventory_syncing()} />
      {:else if inventory.status === 'failure'}
        <StatusIndicator compact tone="warning" label={m.providers_inventory_failed()} />
      {:else if inventory.status === 'partial_success'}
        <StatusIndicator compact tone="warning" label={m.providers_inventory_partial()} />
      {/if}
    </a>
  {/if}
{/snippet}

{#snippet linkedModelsValue(row: ProviderListRow)}
  {#if row.linkedModelCount === null}
    <span class="text-muted-foreground">—</span>
  {:else if row.linkedModelCount === 0}
    <span class="text-muted-foreground">{m.providers_linked_models_none()}</span>
  {:else}
    <a class="font-technical tabular-nums hover:underline" href={resolve(providerViewPath(row.provider, 'routes'))}>
      {row.linkedModelCount}
    </a>
  {/if}
{/snippet}

{#snippet costValue(row: ProviderListRow)}
  {@const cost = providerCostState(row, {
    statsStatus: statsQuery.status,
    currencyStatus: currencyQuery.status,
    customCurrency: currencyQuery.data ?? null,
  })}
  {#if cost.kind === 'loading'}
    <Skeleton class="h-4 w-16" />
  {:else if cost.kind === 'unavailable'}
    <span class="text-muted-foreground">{m.providers_cost_not_loaded()}</span>
  {:else if cost.kind === 'untracked'}
    <span class="text-muted-foreground">{m.cost_basis_none()}</span>
  {:else}
    <a class="flex flex-col hover:underline" href={resolve(providerViewPath(row.provider, 'cost'))}>
      {#if cost.kind === 'usage'}
        <span class="font-technical tabular-nums">{cost.amount ?? '—'}</span>
      {:else}
        <span class="font-technical tabular-nums">{cost.price}</span>
        <span class="text-xs text-muted-foreground">
          {cost.multiple ? m.providers_cost_value_multiple({ multiple: cost.multiple }) : m.cost_basis_subscription()}
        </span>
      {/if}
    </a>
  {/if}
{/snippet}

{#snippet providerInventoryCell(context: DataTableCellContext<ProviderListRow>)}
  {@render inventoryValue(context.row.original.provider)}
{/snippet}

{#snippet providerLinkedModelsCell(context: DataTableCellContext<ProviderListRow>)}
  {@render linkedModelsValue(context.row.original)}
{/snippet}

{#snippet providerCostCell(context: DataTableCellContext<ProviderListRow>)}
  {@render costValue(context.row.original)}
{/snippet}

{#snippet providerStatusCell(context: DataTableCellContext<ProviderListRow>)}
  {@const provider = context.row.original.provider}
  {@const credentialInvalid = provider.credential_status === 'invalid'}
  {@const accountHold = provider.account_hold}
  <div class="flex flex-wrap items-center gap-x-2 gap-y-1">
    {#if credentialInvalid || !provider.is_enabled || (!accountHold && !provider.allowance_suspension && provider.model_allowance_suspension !== 'all')}
      <StatusIndicator
        compact
        label={credentialInvalid && provider.is_enabled
          ? m.providers_credential_invalid()
          : provider.is_enabled
            ? m.common_enabled_status()
            : m.common_disabled_status()}
        tone={credentialInvalid && provider.is_enabled ? 'error' : provider.is_enabled ? 'healthy' : 'neutral'} />
    {/if}
    {#if accountHold}<AccountHoldBadge hold={accountHold} />{/if}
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
  {#if credentialInvalid && !provider.is_enabled}
    <p class="mt-1 text-xs text-destructive">{m.providers_credential_invalid()}</p>
  {/if}
  {#if profileDescriptorsQuery.isPending}
    <p class="mt-1 text-xs text-muted-foreground">{m.common_loading()}</p>
  {:else if profileDescriptorsQuery.isError}
    <p class="mt-1 text-xs text-destructive">{m.provider_config_plugins_load_failed()}</p>
  {:else if !profileDescriptor(provider)}
    <p class="mt-1 text-xs text-destructive">{m.provider_config_plugin_missing()}</p>
  {:else if !providerChannel(provider)}
    <p class="mt-1 text-xs text-destructive">{m.provider_config_channel_missing()}</p>
  {:else}
    {@render oauthRecovery(provider)}
  {/if}
{/snippet}

{#snippet oauthRecovery(provider: Provider)}
  {@const label = oauthStatusLabel(provider.oauth_status)}
  {#if label && providerChannel(provider)?.auth}
    <div class="mt-1 flex flex-wrap items-center gap-x-2 text-xs text-muted-foreground">
      <span>{label}</span>
      <Button
        class="h-auto p-0 text-xs"
        variant="link"
        disabled={actingProviderId === provider.id || reauthorizationBinding}
        onclick={() => void reauthorizeProvider(provider)}>
        {m.providers_reauthorize()}
      </Button>
    </div>
  {/if}
{/snippet}

{#snippet providerActionsCell(context: DataTableCellContext<ProviderListRow>)}
  <div class="flex justify-end gap-1">
    {@render providerActions(context.row.original.provider)}
  </div>
{/snippet}

<div class={['route-page', providersEmpty ? 'route-page-empty' : 'providers-page']}>
  <PageHeader title={m.common_model_services()} actions={providers.length > 0 ? providerPageActions : undefined} />

  <section class={['route-section', !providersEmpty && 'providers-workspace']} aria-labelledby="provider-table-title">
    <h2 id="provider-table-title" class="sr-only">{m.providers_connected_services()}</h2>

    {#if providersQuery.isError}
      <RequestFailure
        title={m.providers_model_services_not_loaded()}
        message={localizeBackendErrorMessage(providersQuery.error)}
        retry={() => providersQuery.refetch()}
        retrying={providersQuery.isFetching} />
    {/if}

    {#if providersQuery.isPending}
      <div class="flex flex-col gap-0 border-y" aria-label={m.providers_loading_model_services()}>
        {#each Array(5) as _, index (index)}
          <div class="grid grid-cols-[2fr_1fr_3fr_1fr] gap-4 border-b p-3 last:border-b-0">
            <Skeleton class="h-6" /><Skeleton class="h-6" /><Skeleton class="h-6" /><Skeleton class="h-6" />
          </div>
        {/each}
      </div>
    {:else if providersQuery.data && providers.length === 0}
      <Empty.Root class="mx-auto my-auto w-full max-w-xl py-10">
        <Empty.Header><Empty.Title>{m.providers_no_model_services_connected()}</Empty.Title></Empty.Header>
        <Empty.Content><Button onclick={openCreate}>{m.providers_add_first()}</Button></Empty.Content>
      </Empty.Root>
    {:else if providersQuery.data}
      <div class="route-desktop-table min-h-0 flex-1">
        <DataTable
          workbench
          data={rows}
          columns={providerColumns}
          labels={providerTableLabels}
          getRowId={getProviderRowId}
          ariaLabel={m.providers_table_aria_label()}
          globalFilterEnabled
          bind:globalFilter={query}
          globalFilterText={providerRowSearchText}
          globalFilterPlaceholder={m.providers_table_search()}
          columnToggle
          toolbarLast={modelChangesAction}
          stripedRows
          stickyHeader
          sortMode="multiple"
          resizableColumns
          reorderableColumns
          stateKey="providers-data-table-v2"
          onRowClick={handleProviderTableRowClick} />
      </div>

      <div class="route-mobile-list">
        <div class="mb-3 flex flex-col gap-2">
          <InputGroup.Root class="w-full min-w-0">
            <InputGroup.Input
              bind:value={query}
              aria-label={m.providers_table_search()}
              placeholder={m.providers_table_search()} />
            <InputGroup.Addon><SearchIcon /></InputGroup.Addon>
          </InputGroup.Root>
          <div class="flex justify-end">{@render modelChangesAction()}</div>
        </div>
        {#if visibleRows.length === 0}
          <p class="py-6 text-center text-sm text-muted-foreground" role="status">{m.providers_table_no_results()}</p>
        {/if}
        {#each visibleRows as row (row.provider.id)}
          {@const provider = row.provider}
          {@const drifts = driftsByProvider[provider.id] ?? []}
          {@const credentialInvalid = provider.credential_status === 'invalid'}
          <div class="route-mobile-row">
            <div class="min-w-0">
              <div class="flex items-center gap-3">
                <ProviderMark icon={providerIcon(provider)} name={provider.name} logo={provider.id} />
                <div class="min-w-0">
                  <p class="truncate font-medium">{provider.name}</p>
                  <p class="mt-1 text-xs text-muted-foreground">
                    {provider.protocol || m.provider_config_custom_protocol()}
                  </p>
                </div>
              </div>
              <div class="mt-1 flex flex-wrap items-center gap-x-2 gap-y-1">
                {#if credentialInvalid || !provider.is_enabled || (!provider.account_hold && !provider.allowance_suspension && provider.model_allowance_suspension !== 'all')}
                  <StatusIndicator
                    compact
                    label={credentialInvalid && provider.is_enabled
                      ? m.providers_credential_invalid()
                      : provider.is_enabled
                        ? m.common_enabled_status()
                        : m.common_disabled_status()}
                    tone={credentialInvalid && provider.is_enabled
                      ? 'error'
                      : provider.is_enabled
                        ? 'healthy'
                        : 'neutral'} />
                {/if}
                {#if provider.account_hold}<AccountHoldBadge hold={provider.account_hold} />{/if}
                {#if provider.allowance_suspension}<AllowanceSuspension
                    suspension={provider.allowance_suspension} />{/if}
                {#if provider.model_allowance_suspension}
                  <StatusIndicator
                    compact
                    tone="warning"
                    label={provider.model_allowance_suspension === 'partial'
                      ? m.model_allowance_partial()
                      : m.model_allowance_all()} />
                {/if}
              </div>
              {#if credentialInvalid && !provider.is_enabled}
                <p class="mt-1 text-xs text-destructive">{m.providers_credential_invalid()}</p>
              {/if}
              {@render oauthRecovery(provider)}
              <dl class="mt-2 flex flex-wrap gap-x-4 gap-y-2 text-xs">
                <div class="flex items-center gap-1.5">
                  <dt class="text-muted-foreground">{m.provider_detail_tab_models()}</dt>
                  <dd>{@render inventoryValue(provider)}</dd>
                </div>
                <div class="flex items-center gap-1.5">
                  <dt class="text-muted-foreground">{m.provider_detail_tab_routes()}</dt>
                  <dd>{@render linkedModelsValue(row)}</dd>
                </div>
                <div class="flex items-center gap-1.5">
                  <dt class="text-muted-foreground">{m.providers_cost_column()}</dt>
                  <dd>{@render costValue(row)}</dd>
                </div>
              </dl>
              {#if drifts.length > 0}
                <Badge
                  class="mt-2"
                  variant="destructive"
                  title={drifts.map((drift) => `${drift.upstream_model}: ${drift.safe_message}`).join('\n')}>
                  {m.providers_model_compatibility_warnings({ count: drifts.length })}
                </Badge>
              {/if}
            </div>
            <div class="flex items-start gap-1">
              <Button
                variant="ghost"
                size="sm"
                href={`/admin/providers/${encodeURIComponent(provider.id)}?view=connection`}>
                {m.providers_open()}
              </Button>
              {@render providerActions(provider)}
            </div>
          </div>
        {/each}
      </div>
    {/if}
  </section>
</div>

<ProviderEditor bind:open={editorOpen} onSaved={providerSaved} />

<Dialog.Root
  open={reauthorizationOpen}
  onOpenChange={(open: boolean) => {
    if (!reauthorizationBinding) reauthorizationOpen = open
  }}>
  <Dialog.Content>
    <Dialog.Header>
      <Dialog.Title>{m.providers_reauthorize()}</Dialog.Title>
      <Dialog.Description>{reauthorizationTarget?.name}</Dialog.Description>
    </Dialog.Header>
    {#if reauthorizationOpen && reauthorizationTarget}
      {@const channel = providerChannel(reauthorizationTarget)}
      {#if channel?.auth && reauthorizationTarget.vendor}
        <ProviderOAuthAuthorization
          bind:this={reauthorization}
          vendorId={reauthorizationTarget.vendor}
          channel={channel.id}
          flow={channel.auth.flow}
          supportsRefreshToken={Boolean(channel.auth?.supports_refresh_token)}
          configuration={{
            provider_id: reauthorizationTarget.id,
            base_url: reauthorizationTarget.base_url,
            protocol: reauthorizationTarget.protocol,
            options: reauthorizationTarget.vendor_options ?? {},
            credentials: {},
          }}
          proxyMode={reauthorizationTarget.proxy_mode}
          mode="reconnect"
          disabled={reauthorizationBinding}
          onStateChange={authorizationChanged} />
      {/if}
      {#if reauthorizationError}
        <p class="text-sm text-destructive" role="alert">{reauthorizationError}</p>
        <Button disabled={reauthorizationBinding} onclick={() => void bindAuthorization()}>
          {m.common_retry()}
        </Button>
      {/if}
    {/if}
  </Dialog.Content>
</Dialog.Root>

<AlertDialog.Root
  bind:open={
    () => deleteOpen,
    (open: boolean) => {
      if (!deleting && !removingTargetId) deleteOpen = open
    }
  }>
  {@const references = deleteTarget ? providerReferences(deleteTarget) : []}
  <AlertDialog.Content
    class="gap-3"
    onEscapeKeydown={(event: KeyboardEvent) => (deleting || !!removingTargetId) && event.preventDefault()}>
    <AlertDialog.Header>
      <AlertDialog.Title>
        {deleteTarget && providerDependenciesUnavailable
          ? m.providers_not_check_where_value_used({ name: deleteTarget.name })
          : deleteTarget && references.length > 0
            ? m.providers_cannot_delete_value({ name: deleteTarget.name })
            : m.providers_delete_named_service({ name: deleteTarget?.name ?? m.common_model_service() })}
      </AlertDialog.Title>
      <AlertDialog.Description>
        {providerDependenciesUnavailable
          ? m.providers_stravia_not_check_which_models_use_service_try()
          : references.length > 0
            ? m.providers_model_destinations_in_use({ count: references.length })
            : m.providers_no_models_use_service_deleting_cannot_undone()}
      </AlertDialog.Description>
    </AlertDialog.Header>
    {#if references.length > 0}
      <ul class="max-h-80 divide-y overflow-y-auto border-y">
        {#each references as reference (reference.target.id)}
          <li class="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-x-2 gap-y-1 py-2">
            <p class="min-w-0 wrap-anywhere font-medium">
              {effectiveModelDisplayName(reference.route)}
              {#if logicalModelSecondaryId(reference.route)}
                · {reference.route.model_id}{/if}
              · {reference.target.model}
            </p>
            <div class="flex items-center gap-1">
              <Button
                variant="ghost"
                size="sm"
                class="px-2"
                href={resolve(`admin/models/${encodeURIComponent(reference.route.model_id)}`)}
                disabled={!!removingTargetId}
                aria-label={`${effectiveModelDisplayName(reference.route)} · ${reference.target.model} · ${m.providers_change_service()}`}>
                {m.providers_change_service()}
              </Button>
              <Button
                variant="destructive"
                size="sm"
                class="px-2"
                disabled={providerDependenciesUnavailable || !!removingTargetId || reference.route.targets.length <= 1}
                aria-busy={removingTargetId === reference.target.id}
                onclick={() => void deleteModelTarget(reference.route, reference.target.id)}>
                {m.providers_delete_destination()}
              </Button>
            </div>
            {#if reference.route.targets.length <= 1}
              <p class="col-span-2 text-xs text-muted-foreground">{m.providers_last_destination_required()}</p>
            {/if}
          </li>
        {/each}
      </ul>
      <p class="text-xs text-muted-foreground">{m.providers_delete_destination_effect()}</p>
    {/if}
    {#if targetDeletionError}
      <p class="text-sm text-destructive" role="alert">{targetDeletionError}</p>
    {/if}
    <AlertDialog.Footer>
      <AlertDialog.Cancel disabled={deleting || !!removingTargetId}>{m.common_cancel()}</AlertDialog.Cancel>
      {#if deleteTarget && references.length > 0 && deleteTarget.is_enabled}
        <Button
          variant="outline"
          disabled={!!removingTargetId}
          onclick={() => deleteTarget && void toggleProvider(deleteTarget)}>
          {m.providers_disable_service_instead()}
        </Button>
      {/if}
      <AlertDialog.Action
        variant="destructive"
        disabled={deleting || !!removingTargetId || providerDependenciesUnavailable || references.length > 0}
        aria-busy={deleting}
        onclick={(event: MouseEvent) => {
          event.preventDefault()
          void deleteProvider()
        }}>
        {#if deleting}<Spinner data-icon="inline-start" />{/if}
        {m.providers_delete_service_label()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>

<AlertDialog.Root bind:open={copyOpen}>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>{m.providers_duplicate_model_service()}</AlertDialog.Title>
      <AlertDialog.Description>
        {copyTarget ? m.providers_create_disabled_copy_value_so_review_use({ name: copyTarget.name }) : ''}
      </AlertDialog.Description>
    </AlertDialog.Header>
    <Field.Field orientation="horizontal">
      <Checkbox id="append-model-targets" bind:checked={appendTargets} />
      <Field.Label for="append-model-targets">{m.providers_add_copy_same_models()}</Field.Label>
    </Field.Field>
    <AlertDialog.Footer>
      <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action onclick={() => void copyProvider()}>
        {m.providers_duplicate_service_short_action()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>

<style>
.providers-page {
  /* 与壳层一致，标题与工具栏按内容占位，其余高度留给服务列表。 */
  height: calc(100svh - 5rem);
}
.providers-workspace {
  display: flex;
  flex: 1;
  min-height: 24rem;
  flex-direction: column;
}
@container route-page (max-width: 52rem) {
  .providers-workspace {
    flex: none;
    min-height: 0;
  }
}
@media (max-width: 767px) {
  .providers-page {
    height: calc(100svh - 4.5rem);
  }
}
</style>
