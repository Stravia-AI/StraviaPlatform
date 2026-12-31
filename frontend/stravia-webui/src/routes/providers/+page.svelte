<script lang="ts">
import { refreshSnapshots, snapshotStale, writeOutcome } from '#lib/resource-writes.js'
import { verifyingWrites } from '#lib/snapshot-policy.js'
import * as m from '#lib/paraglide/messages.js'
import { goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { renderSnippet } from '@tanstack/svelte-table'
import MoreHorizontalIcon from '@lucide/svelte/icons/more-horizontal'
import PlusIcon from '@lucide/svelte/icons/plus'
import { ProviderAllowanceRead } from '#lib/provider-allowance-read.svelte.js'
import { allowanceErrorMessage, allowanceStateOptions, allowanceStatus } from '#lib/provider-allowance-format.js'
import AllowanceReadings from '#lib/components/allowance-readings.svelte'
import ChevronRightIcon from '@lucide/svelte/icons/chevron-right'
import ResourceCount from '#lib/components/resource-count.svelte'
import ResourceToolbar from '#lib/components/resource-toolbar.svelte'
import ResourceNoResults from '#lib/components/resource-no-results.svelte'
import { createResourceSearch, enabledFilter, type ResourceFilter } from '#lib/resource-search.svelte.js'
import { tick, untrack } from 'svelte'
import { toast } from 'svelte-sonner'
import {
  admin,
  currencyQueryOptions,
  commitRoute,
  isResourceConflictError,
  type ResourceBlocker,
} from '#lib/admin-client.js'
import ResourceConflictDialog from '#lib/components/ResourceConflictDialog.svelte'
import { resumeModelAllowances } from '#lib/model-allowance-suspension.js'
import { getModelChanges } from '#lib/model-changes.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { accountHoldReasonLabel } from '#lib/provider-account-hold.js'
import { providerOAuthStatusLabel } from '#lib/provider-oauth.js'
import { savedProviderOptions } from '#lib/provider-connection-draft.js'
import { buildProviderOptions, providerCopyDraft, type ProviderCopyDraft } from '#lib/provider-options.js'
import { getDataTableLabels } from '#lib/data-table-labels.js'
import { formatLogTime } from '#lib/format.js'
import UsageCount from '#lib/components/usage-count.svelte'
import { effectiveModelDisplayName, logicalModelSecondaryId } from '#lib/logical-model.js'
import {
  providerCostSortValue,
  providerCostState,
  providerInventoryState,
  type ProviderListRow,
} from '#lib/provider-list.js'
import { liveStatsWindow } from '#lib/stats-window.js'
import {
  providerConnectionCheckFailureMessage,
  providerConnectionCheckSuccessMessage,
  providerConnectionCheckUnsupportedMessage,
} from '#lib/provider-connection-check.js'

import type { Provider, ProviderDescriptor, ProviderOAuthStatus, VendorChannelDescriptor } from '#lib/types.js'
import PageHeader from '@dawnroof/ui/components/page-header'
import RoutePage from '@dawnroof/ui/components/route-page'
import RequestFailure from '#lib/components/request-failure.svelte'
import ProviderEditor from '#lib/components/provider-editor.svelte'
import ProviderOAuthAuthorization from '#lib/components/provider-oauth-authorization.svelte'
import ProviderMark from '#lib/components/provider-mark.svelte'
import StatusIndicator from '@dawnroof/ui/components/status-indicator'
import AccountHoldBadge from '#lib/components/account-hold-badge.svelte'
import AllowanceSuspension from '#lib/components/allowance-suspension.svelte'
import * as Tooltip from '#lib/components/ui/tooltip/index.js'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Checkbox } from '#lib/components/ui/checkbox/index.js'
import {
  DataTable,
  createDataTableColumnHelper,
  type DataTableCellContext,
  type DataTableController,
} from '#lib/components/ui/data-table/index.js'

import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'
import * as Dialog from '#lib/components/ui/dialog/index.js'
import * as Empty from '#lib/components/ui/empty/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'

const queryClient = useQueryClient()
const verifying = verifyingWrites(queryClient, 'providers')
// 成本列固定展示近 30 天；详情页的成本页签提供 24 小时 / 7 天 / 30 天切换。
const COST_WINDOW_MS = 30 * 86_400_000
const providersQuery = createQuery(() => ({
  queryKey: ['providers'],
  queryFn: admin.providers.list,
  refetchInterval: 15_000,
}))
const reading = ProviderAllowanceRead.use('provider')
const providers = $derived(providersQuery.data ?? [])
const eligible = $derived(providers.some((provider) => reading.rows.has(provider.id)))
const hasReadings = $derived(
  providers.some(({ id }) => {
    const row = reading.rows.get(id)
    return row && row.summary.state !== 'unchecked'
  }),
)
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

let editorOpen = $state(false)
let copyDraft = $state.raw<ProviderCopyDraft>()
let table = $state<DataTableController<ProviderListRow>>()
const changesSheet = getModelChanges()
let deleteTarget = $state<Provider>()
let deleteOpen = $state(false)
let refreshingImpact = $state(false)
let conflictOpen = $state(false)
let conflictBlockers = $state.raw<ResourceBlocker[]>([])
let deleting = $state(false)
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
const providersEmpty = $derived(providersQuery.isSuccess && providers.length === 0)
// Activity and cost are independent windows. Absence of an activity row is not zero errors.
const activityQuery = createQuery(() => ({
  queryKey: ['stats-providers', 'provider-list', '24h'],
  queryFn: () => admin.stats.providers(liveStatsWindow(86_400_000)),
  refetchInterval: 60_000,
}))
const activityByProvider = $derived(new Map(activityQuery.data?.map((row) => [row.provider_id, row])))
const statsByProvider = $derived(
  new Map((statsQuery.data ?? []).flatMap((row) => (row.provider_id ? [[row.provider_id, row] as const] : []))),
)
const rows = $derived<ProviderListRow[]>(
  providers.map((provider) => ({
    provider,
    inventory: providerInventoryState(provider, providerChannel(provider)?.capabilities.includes('model_discovery')),
    stats: statsByProvider.get(provider.id) ?? null,
  })),
)
const search = createResourceSearch({
  scope: () => 'admin/providers',
  rows: () => rows,
  text: (row) => providerSearchText(row.provider),
  filters: providerFilters,
})
// Remove a retired group only after a successful result, never while a retry is pending.
$effect(() => {
  if (
    !eligible &&
    providersQuery.isSuccess &&
    reading.snapshot.hasTargets &&
    !reading.snapshot.fetching &&
    !reading.snapshot.loadError
  ) {
    for (const option of search.view.selected) if (option.group === 'allowance') search.toggle(option)
  }
})
const visibleRows = $derived(
  table
    ?.getTable()
    .getCenterRows()
    .map((row) => row.original) ?? search.rows,
)
const models = $derived(modelsQuery.data ?? [])
const staleProviders = $derived.by(() => snapshotStale(queryClient, ['providers'], providersQuery))
const providerDependenciesUnavailable = $derived.by(() => {
  const { isPending, isError, isPaused } = modelsQuery
  const stale = staleProviders
  return isPending || isError || isPaused || stale || refreshingImpact
})
const deleteImpact = $derived.by(() => {
  if (!deleteOpen || !deleteTarget) return []
  const providerId = deleteTarget.id
  return models.flatMap((route) => {
    const removed = route.targets.filter(
      (target) => target.backend_kind === 'provider' && target.provider_id === providerId,
    )
    if (!removed.length) return []
    const deletesModel = !route.targets.some(
      (target) => target.enabled && (target.backend_kind === 'worker' || target.provider_id !== providerId),
    )
    return [{ route, targets: deletesModel ? route.targets : removed, deletesModel }]
  })
})
const deletedModelCount = $derived(deleteImpact.filter((item) => item.deletesModel).length)
const deletedTargetCount = $derived(deleteImpact.reduce((total, item) => total + item.targets.length, 0))

// 比例换算成表格的默认像素宽度，避免第一次拖动或键盘调宽从最小值起算。手动列宽仍由 DataTable 优先恢复。
let tableWidth = $state(0)
const providerColumnHelper = createDataTableColumnHelper<ProviderListRow>()
const providerColumns = $derived(
  providerColumnHelper.columns([
    providerColumnHelper.accessor((row) => row.provider.name, {
      id: 'name',
      enableHiding: false,
      header: () => m.common_model_service(),
      cell: (context) => renderSnippet(providerIdentityCell, context),
      meta: { label: () => m.common_model_service(), width: 'fill' },
      size: 148,
    }),
    // Protocol stays available in the sorting menu, never as a visible or selectable column.
    providerColumnHelper.accessor((row) => row.provider.protocol, {
      id: 'protocol',
      header: () => m.common_protocol(),
      enableHiding: false,
      meta: { label: () => m.common_protocol() },
    }),
    ...(hasReadings
      ? [
          providerColumnHelper.display({
            id: 'allowance',
            header: () => m.providers_remaining_allowance(),
            enableSorting: false,
            cell: (context) => renderSnippet(providerAllowanceCell, context),
            meta: { label: () => m.providers_remaining_allowance() },
            size: Math.max(264, tableWidth * 0.32),
          }),
        ]
      : []),
    providerColumnHelper.accessor(
      ({ inventory }) => (inventory.kind === 'inventory' ? (inventory.available ?? -1) : -1),
      {
        id: 'upstream_models',
        header: () => m.resource_inventory(),
        cell: (context) => renderSnippet(providerInventoryCell, context),
        meta: { label: () => m.resource_inventory(), align: 'center', headerClass: '[&>div]:justify-center' },
        size: Math.max(88, tableWidth * 0.09),
      },
    ),
    providerColumnHelper.accessor(providerCostSortValue, {
      id: 'cost',
      header: () => m.providers_cost_column(),
      cell: (context) => renderSnippet(providerCostCell, context),
      meta: { label: () => m.providers_cost_column(), align: 'end', cellClass: '[&>*]:ms-auto' },
      size: Math.max(118, tableWidth * 0.12),
    }),
    providerColumnHelper.accessor((row) => row.provider.is_enabled, {
      id: 'is_enabled',
      header: () => m.common_status(),
      cell: (context) => renderSnippet(providerStatusCell, context),
      meta: { label: () => m.common_status() },
      size: Math.max(130, tableWidth * 0.14),
    }),
    providerColumnHelper.display({
      id: 'actions',
      header: () => '',
      cell: (context) => renderSnippet(providerActionsCell, context),
      enableHiding: false,
      enableSorting: false,
      meta: { label: () => m.common_actions(), align: 'end', exportable: false, width: 'compact' },
      size: 48,
    }),
  ]),
)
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

function providerViewPath(provider: Provider, view: 'connection' | 'models' | 'routes' | 'cost' | 'allowance'): string {
  return `admin/providers/${encodeURIComponent(provider.id)}?view=${view}`
}

function providerFilters(): ResourceFilter<ProviderListRow>[] {
  const protocols = new Set(providers.map((provider) => provider.protocol).filter(Boolean))
  return [
    {
      id: 'activity',
      label: m.resource_upstream(),
      options: [
        { id: 'none', label: m.resource_no_errors() },
        { id: 'errors', label: m.resource_errors(), quick: true },
      ],
      values: ({ provider }) => {
        const errors = activityByProvider.get(provider.id)?.upstream_error_count
        return errors == null ? null : errors > 0 ? 'errors' : 'none'
      },
    },
    ...(eligible
      ? [
          {
            id: 'allowance',
            label: m.allowances_tab(),
            options: allowanceStateOptions().filter(
              (option) =>
                option.quick ||
                providers.some((provider) => reading.rows.get(provider.id)?.summary.state === option.id),
            ),
            values: ({ provider }) => reading.rows.get(provider.id)?.summary.state,
          } satisfies ResourceFilter<ProviderListRow>,
        ]
      : []),
    {
      id: 'inventory',
      label: m.resource_inventory(),
      options: [
        { id: 'none', label: m.resource_none() },
        { id: 'single', label: m.resource_single() },
        { id: 'multiple', label: m.resource_multiple() },
      ],
      values: ({ inventory }) => {
        if (inventory.kind !== 'inventory' || inventory.available == null) return null
        return inventory.available > 1 ? 'multiple' : inventory.available === 1 ? 'single' : 'none'
      },
    },
    {
      id: 'protocol',
      label: m.common_protocol(),
      options: Array.from(protocols, (id) => ({ id, label: id })),
      values: (row) => row.provider.protocol,
    },
    enabledFilter(rows, (row) => row.provider.is_enabled),
  ]
}

// vendor 技术名与 Base URL 不在行内常驻，但仍可搜索。
function providerSearchText(provider: Provider): string {
  // Do not index URL userinfo, query parameters, or fragments.
  const endpoint = URL.parse(provider.base_url)
  const allowance = reading.rows.get(provider.id)
  return [
    provider.id,
    allowance ? allowanceStatus(allowance.summary, allowance.entry.refreshing).label : undefined,
    allowance?.summary.state === 'alert' ? m.allowances_alerts() : undefined,
    provider.name,
    provider.vendor,
    provider.protocol,
    endpoint ? endpoint.origin + endpoint.pathname : undefined,
    provider.allowance_suspension ? m.allowances_suspended() : undefined,
    provider.credential_status === 'invalid' ? m.providers_credential_invalid() : undefined,
    oauthStatusLabel(provider.oauth_status),
    provider.model_allowance_suspension === 'partial'
      ? m.model_allowance_partial()
      : provider.model_allowance_suspension === 'all'
        ? m.model_allowance_all()
        : undefined,
    provider.is_enabled ? m.common_enabled_status() : m.common_disabled_status(),
    provider.account_hold ? accountHoldReasonLabel(provider.account_hold.reason) : undefined,
  ].join(' ')
}

function hasProviderRestriction(provider: Provider): boolean {
  return Boolean(
    provider.credential_status === 'invalid' ||
    provider.account_hold ||
    provider.allowance_suspension ||
    provider.model_allowance_suspension,
  )
}

function oauthStatusLabel(status: ProviderOAuthStatus | undefined): string | undefined {
  return status ? providerOAuthStatusLabel(status) : undefined
}

async function resumeProviderModels(provider: Provider): Promise<void> {
  if (resumingProviderIds.includes(provider.id)) return
  resumingProviderIds.push(provider.id)
  try {
    await resumeModelAllowances(queryClient, provider.id, null)
  } finally {
    resumingProviderIds = resumingProviderIds.filter((id) => id !== provider.id)
  }
}

function openCreate(): void {
  copyDraft = undefined
  editorOpen = true
}

function getProviderRowId(row: ProviderListRow): string {
  return row.provider.id
}

function providerSaved(provider: Provider): void {
  const view = canDiscoverModels(provider) ? 'models' : 'connection'
  void goto(resolve(`admin/providers/${encodeURIComponent(provider.id)}?view=${view}`), {
    state: { createdProvider: provider.id },
  })
}

async function refreshImpact(): Promise<void> {
  if (refreshingImpact) return
  refreshingImpact = true
  try {
    await modelsQuery.refetch()
  } finally {
    refreshingImpact = false
  }
}

function askDelete(provider: Provider): void {
  if (deleting || actingProviderId === provider.id) return
  deleteTarget = provider
  deleteOpen = true
  void refreshImpact()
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
}

// ready 只上报一次。等待列表恢复，不在明确拒绝后自动重放。
$effect(() => {
  if (
    reauthorizationOpen &&
    reauthorizationSessionId &&
    !staleProviders &&
    !reauthorizationError &&
    !reauthorizationBinding
  )
    untrack(() => void bindAuthorization())
})

async function bindAuthorization(): Promise<void> {
  const provider = reauthorizationTarget
  const sessionId = reauthorizationSessionId
  if (!provider || !sessionId || reauthorizationBinding || staleProviders) return
  reauthorizationBinding = true
  reauthorizationError = ''
  try {
    let warning = ''
    try {
      await admin.providers.bindOAuth(provider.id, sessionId)
    } catch (error) {
      const outcome = writeOutcome(error)
      if (outcome === 'none') throw error
      warning =
        outcome === 'committed' ? m.providers_reauthorization_committed() : m.providers_reauthorization_unknown()
    }
    reauthorizationSessionId = undefined
    reauthorization?.consume()
    // 先刷新子组件会话状态，避免关闭浮层时把已绑定的会话当作未完成授权取消。
    await tick()
    reauthorizationOpen = false
    const stale =
      (await refreshSnapshots(queryClient, [
        ['providers'],
        ['provider-allowances'],
        ['provider-allowance', provider.id],
      ])) === 'stale'
    if (warning) toast.error(warning)
    else if (stale) toast.error(m.providers_reauthorization_stale())
    else toast.success(m.providers_reauthorization_complete())
  } catch (error) {
    reauthorizationError = localizeBackendErrorMessage(error)
  } finally {
    reauthorizationBinding = false
  }
}

function reportProviderWrite(outcome: 'unknown' | 'committed' | undefined, stale: boolean) {
  if (outcome === 'unknown') toast.error(m.providers_write_unknown())
  else if (outcome === 'committed') toast.error(m.providers_write_committed())
  else if (stale) toast.error(m.providers_write_stale())
}

async function toggleProvider(provider: Provider): Promise<void> {
  if (staleProviders || actingProviderId) return
  actingProviderId = provider.id
  try {
    let outcome: 'unknown' | 'committed' | undefined
    try {
      await admin.providers.update(provider.id, { is_enabled: !provider.is_enabled })
    } catch (error) {
      const state = writeOutcome(error)
      if (state === 'none') throw error
      outcome = state
    }
    reportProviderWrite(outcome, (await refreshSnapshots(queryClient, [['providers']])) === 'stale')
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
  if (!deleteTarget || deleting || providerDependenciesUnavailable) return
  const providerId = deleteTarget.id
  deleting = true
  actingProviderId = providerId
  try {
    let unknown = false
    const { warning, committed } = await commitRoute(queryClient, async () => {
      try {
        await admin.providers.delete(providerId)
      } catch (error) {
        if (isResourceConflictError(error) || writeOutcome(error) !== 'unknown') throw error
        // 响应丢失不能证明删除失败；刷新所有可能变化的依赖并关闭旧确认框。
        unknown = true
      }
    }, [['providers'], ['projects'], ['api-keys'], ['web-search-config'], ['media-understanding-config']])
    if (unknown || warning)
      reportProviderWrite(unknown ? 'unknown' : committed ? 'committed' : undefined, warning === 'stale')
    else toast.success(m.providers_model_service_deleted())
    deleteOpen = false
    deleteTarget = undefined
  } catch (error) {
    if (isResourceConflictError(error)) {
      deleteOpen = false
      conflictBlockers = error.blockers
      conflictOpen = true
      return
    }
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    deleting = false
    actingProviderId = undefined
  }
}

function configureCopy(): void {
  if (!copyTarget) return
  const metadata = profileDescriptorsQuery.data?.find((entry) => entry.provider_id === copyTarget?.vendor)
  const option = metadata && buildProviderOptions([metadata]).find((entry) => entry.channel.id === copyTarget?.channel)
  if (!option) {
    toast.error(m.provider_config_channel_missing())
    return
  }
  copyDraft = providerCopyDraft(copyTarget, option, providers, appendTargets)
  copyOpen = false
  editorOpen = true
}
</script>

{#snippet providerCount()}
  {#if providers.length}<ResourceCount {search} />{/if}
{/snippet}

{#snippet modelChangesAction()}
  <Button data-model-changes-trigger variant="ghost" class="px-2.5" onclick={() => changesSheet.show()}>
    {m.model_changes_title()}
  </Button>
{/snippet}

<svelte:head><title>{m.common_model_services()} · Stravia</title></svelte:head>

{#snippet providerPageActions()}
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
          aria-label={m.providers_more_actions_value({ name: provider.name.trim() || provider.id })}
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
            disabled={resumingProviderIds.includes(provider.id) ||
              verifying.has(provider.id) ||
              providersQuery.isPaused}>
            {m.model_allowance_resume_all()}
          </DropdownMenu.Item>
        {/if}
        {#if channel?.auth}
          <DropdownMenu.Item
            onSelect={() => void reauthorizeProvider(provider)}
            disabled={staleProviders || actingProviderId === provider.id || reauthorizationBinding}>
            {m.providers_reauthorize()}
          </DropdownMenu.Item>
        {/if}
        <DropdownMenu.Item
          onSelect={() => void testProvider(provider)}
          disabled={staleProviders || actingProviderId === provider.id}
          title={m.providers_connection_check_saved_hint()}>
          {m.providers_test_connection()}
        </DropdownMenu.Item>
        <DropdownMenu.Item
          onSelect={() => void toggleProvider(provider)}
          disabled={staleProviders || actingProviderId === provider.id}>
          {provider.is_enabled ? m.providers_disable_service() : m.providers_enable_service()}
        </DropdownMenu.Item>
        <DropdownMenu.Item onSelect={() => askCopy(provider)} disabled={staleProviders || !channel}>
          {m.providers_duplicate_service_action()}
        </DropdownMenu.Item>
      </DropdownMenu.Group>
      <DropdownMenu.Separator />
      <DropdownMenu.Group>
        <DropdownMenu.Item
          variant="destructive"
          disabled={staleProviders || deleting || actingProviderId === provider.id}
          onSelect={() => askDelete(provider)}>
          {m.providers_delete_service()}
        </DropdownMenu.Item>
      </DropdownMenu.Group>
    </DropdownMenu.Content>
  </DropdownMenu.Root>
{/snippet}

{#snippet activity(provider: Provider)}
  {@const stats = activityByProvider.get(provider.id)}
  <p class="text-xs text-muted-foreground tabular-nums">
    {#if stats?.upstream_request_count == null}
      {m.providers_activity_unavailable()}
    {:else}
      <UsageCount value={stats.upstream_request_count} display={(count: string) => m.providers_activity({ count })} />
    {/if}
    {#if stats && stats.upstream_error_count > 0}
      · <span class="inline-block text-destructive">
        <UsageCount
          value={stats.upstream_error_count}
          display={(count: string) => m.providers_activity_errors({ count })} />
      </span>
    {/if}
  </p>
{/snippet}

{#snippet identity(provider: Provider, desktop: boolean)}
  <div class={['flex min-w-0 gap-2', desktop ? 'items-center' : 'items-start']}>
    <ProviderMark icon={providerIcon(provider)} name={provider.name} logo={provider.id} />
    <div class="grid min-w-0 gap-1">
      <div class={['flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1', !desktop && 'min-h-8']}>
        <a
          data-row-primary
          class="min-w-0 wrap-anywhere font-medium"
          href={resolve(providerViewPath(provider, 'connection'))}>
          {provider.name.trim() || provider.id}
        </a>
        {#if provider.rpm_limit != null}<Badge size="compact" variant="secondary">
            {m.rpm_value({ limit: provider.rpm_limit })}
          </Badge>{/if}
        {#if !desktop}{@render enabledStatus(provider)}{/if}
      </div>
      {#if desktop}{@render activity(provider)}{/if}
    </div>
  </div>
{/snippet}

{#snippet providerIdentityCell(context: DataTableCellContext<ProviderListRow>)}
  {@render identity(context.row.original.provider, true)}
{/snippet}

{#snippet providerAllowanceCell(context: DataTableCellContext<ProviderListRow>)}
  {@render allowanceLink(context.row.original.provider)}
{/snippet}

{#snippet allowanceLink(provider: Provider, mobile = false)}
  {@const row = reading.rows.get(provider.id)}
  {#if row && row.summary.state !== 'unchecked'}
    {@const { entry, summary } = row}
    {@const resetAt = summary.state === 'stale' ? undefined : summary.windows[0]?.item.reset_at}
    {@const category = summary.state === 'held' ? undefined : entry.snapshot?.error?.category}
    {@const reason =
      category === 'visibility_disabled' || category === 'no_data' || category === 'permission_denied'
        ? allowanceErrorMessage(category)
        : undefined}
    {#snippet link(props: Record<string, unknown>)}
      <a
        {...props}
        data-slot="allowance-link"
        class={[
          'flex min-w-0 items-center gap-2 rounded-sm leading-4 hover:text-brand',
          mobile ? 'col-span-full' : 'me-2',
        ]}
        aria-label={m.allowances_provider_details({ provider: provider.name || provider.id }) +
          ' · ' +
          (reason ?? allowanceStatus(summary).label)}
        href={resolve(providerViewPath(provider, 'allowance'))}>
        <div class="min-w-0 flex-1">
          {#if mobile}<span class="mb-1 block text-xs text-muted-foreground">
              {m.providers_remaining_allowance()}
            </span>{/if}
          <AllowanceReadings {summary} fetchedAt={entry.snapshot?.fetched_at} />
          {#if reason}<span class="block truncate text-xs text-muted-foreground" title={reason}>{reason}</span>{/if}
        </div>
        <ChevronRightIcon class="size-3.5 shrink-0 text-muted-foreground" />
      </a>
    {/snippet}
    {#if resetAt != null}
      <Tooltip.Root>
        <Tooltip.Trigger>
          {#snippet child({ props }: { props: Record<string, unknown> })}{@render link(props)}{/snippet}
        </Tooltip.Trigger>
        <Tooltip.Content role="tooltip">{m.allowances_reset_at({ time: formatLogTime(resetAt) })}</Tooltip.Content>
      </Tooltip.Root>
    {:else}
      {@render link({})}
    {/if}
  {/if}
{/snippet}

{#snippet inventoryValue(row: ProviderListRow, centered = false)}
  {@const inventory = row.inventory}
  {#if inventory.kind === 'unknown'}
    <span class="text-muted-foreground">—</span>
  {:else if inventory.kind === 'unsynced'}
    <span class="text-muted-foreground">{m.providers_inventory_unsynced()}</span>
  {:else}
    <a
      class={[
        'flex w-fit max-w-full flex-wrap items-center gap-x-2 gap-y-0.5 hover:underline',
        centered && 'mx-auto justify-center',
      ]}
      href={resolve(providerViewPath(row.provider, 'models'))}
      title={inventory.checkedAt
        ? m.providers_inventory_last_checked({ time: formatLogTime(inventory.checkedAt) })
        : undefined}>
      {#if inventory.available != null}
        <span class="font-technical tabular-nums">{inventory.available}</span>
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
    <a
      class="flex w-fit items-center text-muted-foreground hover:underline"
      href={resolve(providerViewPath(row.provider, 'cost'))}
      aria-label={m.cost_basis_none()}>
      —
    </a>
  {:else}
    <a
      class="flex w-fit max-w-full flex-col justify-center wrap-anywhere hover:underline"
      href={resolve(providerViewPath(row.provider, 'cost'))}>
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
  {@render inventoryValue(context.row.original, true)}
{/snippet}

{#snippet providerCostCell(context: DataTableCellContext<ProviderListRow>)}
  {@render costValue(context.row.original)}
{/snippet}

{#snippet providerStatusCell(context: DataTableCellContext<ProviderListRow>)}
  {@render providerStatus(context.row.original.provider)}
{/snippet}

{#snippet enabledStatus(provider: Provider)}
  {@const label = provider.is_enabled ? m.common_enabled_status() : m.common_disabled_status()}
  {#if hasProviderRestriction(provider) || (provider.oauth_status && provider.oauth_status !== 'connected')}
    <span class="block text-xs text-muted-foreground">{label}</span>
  {:else}
    <StatusIndicator compact {label} tone={provider.is_enabled ? 'healthy' : 'neutral'} />
  {/if}
{/snippet}

{#snippet providerStatus(provider: Provider, mobile = false)}
  {#if hasProviderRestriction(provider)}
    <div class="flex flex-wrap items-center gap-x-2 gap-y-0.5">
      {#if provider.credential_status === 'invalid'}<StatusIndicator
          compact
          tone="error"
          label={m.providers_credential_invalid()} />{/if}
      {#if provider.account_hold}<AccountHoldBadge
          hold={provider.account_hold}
          class="max-w-full whitespace-normal" />{/if}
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
  {#if !mobile}{@render enabledStatus(provider)}{/if}
{/snippet}

{#snippet oauthRecovery(provider: Provider)}
  {@const label = oauthStatusLabel(provider.oauth_status)}
  {#if label && providerChannel(provider)?.auth}
    <div class="mt-1 flex flex-wrap items-center gap-x-2 text-xs text-muted-foreground">
      <span>{label}</span>
      <Button
        class="h-auto p-0 text-xs"
        variant="link"
        disabled={staleProviders || actingProviderId === provider.id || reauthorizationBinding}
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

<RoutePage variant="table" resource="comparison" empty={providersEmpty}>
  <PageHeader
    title={m.common_model_services()}
    meta={providerCount}
    actions={providers.length > 0 ? providerPageActions : undefined} />

  <section
    class={['route-section gap-3', !providersEmpty && 'route-table-workspace']}
    aria-labelledby="provider-table-title">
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
      {#if reading.snapshot.loadError}
        <RequestFailure
          title={m.allowances_load_failed()}
          message={localizeBackendErrorMessage(reading.snapshot.loadError)}
          retry={reading.retryTargets}
          retrying={reading.snapshot.fetching} />
      {/if}
      {#if activityQuery.error}
        <RequestFailure
          title={m.stats_refresh_failed({ labels: m.resource_upstream() })}
          message={localizeBackendErrorMessage(activityQuery.error)}
          retry={() => activityQuery.refetch()}
          retrying={activityQuery.isFetching} />
      {/if}
      <ResourceToolbar
        {search}
        {table}
        columns="table"
        unifiedView
        label={m.providers_table_search()}
        placeholder={eligible ? m.resource_provider_allowance_placeholder() : m.resource_provider_placeholder()}
        actions={modelChangesAction} />
      {#snippet empty()}<ResourceNoResults {search} />{/snippet}
      <div bind:clientWidth={tableWidth} class="route-desktop-table min-h-0 flex-1">
        <DataTable
          variant="list"
          bind:this={table}
          workbench
          data={search.rows}
          {empty}
          columns={providerColumns}
          labels={providerTableLabels}
          getRowId={getProviderRowId}
          ariaLabel={m.providers_table_aria_label()}
          stickyHeader
          sortMode="multiple"
          resizableColumns
          reorderableColumns
          columnVisibility={{ protocol: false }}
          stateKey="providers-data-table-v3" />
      </div>

      <div class="route-mobile-list">
        {#if visibleRows.length === 0}{@render empty()}{/if}
        {#each visibleRows as row (row.provider.id)}
          {@const provider = row.provider}
          <div class="route-mobile-row">
            {@render identity(provider, false)}
            <div class="self-start">{@render providerActions(provider)}</div>
            <div class="col-span-full ps-9 not-has-[>_*]:hidden">{@render providerStatus(provider, true)}</div>
            <dl class="col-span-full grid grid-cols-2 gap-3 text-xs">
              <div>
                <dt class="text-muted-foreground">{m.resource_inventory()}</dt>
                <dd>{@render inventoryValue(row)}</dd>
              </div>
              <div>
                <dt class="text-muted-foreground">{m.providers_cost_column()}</dt>
                <dd>{@render costValue(row)}</dd>
              </div>
            </dl>
            <div class="col-span-full">{@render activity(provider)}</div>
            {@render allowanceLink(provider, true)}
          </div>
        {/each}
      </div>
    {/if}
  </section>
</RoutePage>

<ProviderEditor bind:open={editorOpen} {copyDraft} onSaved={providerSaved} />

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
      {@const descriptor = profileDescriptor(reauthorizationTarget)}
      {@const channel = providerChannel(reauthorizationTarget)}
      {#if descriptor && channel?.auth && reauthorizationTarget.vendor}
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
            options: savedProviderOptions(reauthorizationTarget, descriptor.config_fields),
            credentials: {},
          }}
          proxyMode={reauthorizationTarget.proxy_mode}
          mode="reconnect"
          disabled={reauthorizationBinding}
          onStateChange={authorizationChanged} />
      {/if}
      {#if reauthorizationSessionId && staleProviders && !reauthorizationBinding}
        <Button onclick={() => void providersQuery.refetch()} disabled={providersQuery.isFetching}>
          {m.common_refresh()}
        </Button>
      {:else if reauthorizationError && reauthorizationSessionId}
        <p class="text-sm text-destructive" role="alert">{reauthorizationError}</p>
        <Button disabled={staleProviders || reauthorizationBinding} onclick={() => void bindAuthorization()}>
          {m.common_retry()}
        </Button>
      {/if}
    {/if}
  </Dialog.Content>
</Dialog.Root>

<ResourceConflictDialog
  bind:open={conflictOpen}
  title={m.resource_conflict_delete_route_title({ name: deleteTarget?.name ?? m.common_model_service() })}
  description={m.providers_delete_blocked()}
  blockers={conflictBlockers} />

<AlertDialog.Root bind:open={deleteOpen} pending={deleting}>
  <AlertDialog.Content class="gap-3 data-[size=default]:sm:max-w-md">
    <AlertDialog.Header>
      <AlertDialog.Title>
        {m.providers_delete_named_service({ name: deleteTarget?.name ?? m.common_model_service() })}
      </AlertDialog.Title>
      <AlertDialog.Description>
        {#if refreshingImpact || modelsQuery.isPending}
          {m.common_loading()}
        {:else if modelsQuery.isError}
          {m.providers_stravia_not_check_which_models_use_service_try()}
        {:else if deletedModelCount}
          {m.providers_delete_impact({ targets: deletedTargetCount, models: deletedModelCount })}
        {:else if deletedTargetCount}
          {m.providers_delete_targets_only({ targets: deletedTargetCount })}
        {:else}
          {m.providers_no_models_use_service_deleting_cannot_undone()}
        {/if}
      </AlertDialog.Description>
    </AlertDialog.Header>
    {#if modelsQuery.isError && !refreshingImpact}
      <Button variant="outline" onclick={() => void refreshImpact()}>
        {m.common_retry()}
      </Button>
    {:else if deleteImpact.length && (!providerDependenciesUnavailable || deleting)}
      <ul class="max-h-80 divide-y overflow-y-auto border-y">
        {#each deleteImpact as { route, targets, deletesModel } (route.id)}
          <li class="flex min-w-0 flex-col gap-1 py-2">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <span class="min-w-0 text-sm font-medium wrap-anywhere">
                {effectiveModelDisplayName(route)}
                {#if logicalModelSecondaryId(route)}
                  · {route.model_id}{/if}
              </span>
              <Badge variant={deletesModel ? 'destructive' : 'secondary'}>
                {deletesModel ? m.providers_delete_entire_model() : m.providers_keep_model()}
              </Badge>
            </div>
            {#each targets as target (target.id)}
              <span class="font-technical text-xs wrap-anywhere text-muted-foreground">
                {#if target.backend_kind === 'worker'}
                  {target.worker_id} / {target.engine_id} ·
                {:else if target.provider_id !== deleteTarget?.id}
                  {providers.find((provider) => provider.id === target.provider_id)?.name ?? target.provider_id} ·
                {/if}
                {target.model}{target.enabled ? '' : ` · ${m.common_disabled_status()}`}
              </span>
            {/each}
          </li>
        {/each}
      </ul>
    {/if}
    <AlertDialog.Footer>
      <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action
        variant="destructive"
        disabled={providerDependenciesUnavailable}
        onclick={() => void deleteProvider()}>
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
        {copyTarget ? m.providers_copy_setup({ name: copyTarget.name }) : ''}
      </AlertDialog.Description>
    </AlertDialog.Header>
    <Field.Field orientation="horizontal">
      <Checkbox id="append-model-targets" bind:checked={appendTargets} />
      <Field.Label for="append-model-targets">{m.providers_add_copy_same_models()}</Field.Label>
    </Field.Field>
    <AlertDialog.Footer>
      <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action onclick={configureCopy}>{m.providers_copy_next()}</AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>
