<script lang="ts">
import { isCommitted, refreshSnapshots, snapshotStale, verifyUncertain } from '#lib/resource-writes.js'
import { spendRefresh } from '#lib/spend.js'
import SpendSummary from '#lib/components/spend-summary.svelte'
import * as m from '#lib/paraglide/messages.js'
import { goto } from '$app/navigation'
import { page } from '$app/state'
import { resolve } from '$app/paths'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { renderSnippet } from '@tanstack/svelte-table'
import MoreHorizontalIcon from '@lucide/svelte/icons/more-horizontal'
import PlusIcon from '@lucide/svelte/icons/plus'
import { toast } from 'svelte-sonner'
import { onDestroy, onMount } from 'svelte'
import { SvelteSet } from 'svelte/reactivity'

import { admin, currencyQueryOptions } from '#lib/admin-client.js'
import { getConnectSetup } from '#lib/connect-setup.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { getDataTableLabels } from '#lib/data-table-labels.js'
import { formatLogTime, formatMinuteTime, formatMonthDay } from '#lib/format.js'
import UsageCount from './usage-count.svelte'
import { displayCurrency, formatCostAmount } from '#lib/money.js'
import type { ApiKey, Project } from '#lib/types.js'
import ApiKeyEditor from '#lib/components/api-key-editor.svelte'
import PageHeader from '@dawnroof/ui/components/page-header'
import RoutePage from '@dawnroof/ui/components/route-page'
import RequestFailure from '#lib/components/request-failure.svelte'
import StatusIndicator from '@dawnroof/ui/components/status-indicator'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import {
  DataTable,
  createDataTableColumnHelper,
  type DataTableCellContext,
  type DataTableController,
} from '#lib/components/ui/data-table/index.js'
import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'
import * as Empty from '#lib/components/ui/empty/index.js'
import * as Item from '#lib/components/ui/item/index.js'
import CopyIcon from '@lucide/svelte/icons/copy'
import KeyRoundIcon from '@lucide/svelte/icons/key-round'
import { copyText } from '#lib/clipboard.js'
import { liveStatsWindow } from '#lib/stats-window.js'
import ResourceToolbar from '#lib/components/resource-toolbar.svelte'
import ResourceNoResults from '#lib/components/resource-no-results.svelte'
import { createResourceSearch, enabledFilter } from '#lib/resource-search.svelte.js'
import * as Select from '#lib/components/ui/select/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'

let {
  project,
  filterProjectId,
  focusHistoryRecall,
  editKeyId,
}: { project?: Project; filterProjectId?: string; focusHistoryRecall?: boolean; editKeyId?: string | null } = $props()
const projectId = $derived(project?.id)
const queryClient = useQueryClient()
const connectSetup = getConnectSetup()
onMount(() => {
  if (projectId && connectSetup.draft?.projectId === projectId && connectSetup.createKey) {
    connectSetup.createKey = false
    openCreate()
  } else if (projectId && editKeyId) {
    void openEditor(undefined, editKeyId)
  }
})
function filterByProject(value: string) {
  const url = new URL(page.url.href)
  if (!value || value === '__all__') url.searchParams.delete('project_id')
  else url.searchParams.set('project_id', value)
  void goto(resolve(url.pathname + url.search + url.hash), { reset: false })
}
const projectsQuery = createQuery(() => ({ queryKey: ['projects'], queryFn: admin.projects.list, enabled: !project }))
const projects = $derived(projectsQuery.data ?? [])
const scopeId = $derived(projectId ?? filterProjectId)
let editorRequest = 0
let disposed = false
let now = $state(Date.now())
onMount(() => {
  const timer = setInterval(() => (now = Date.now()), 30_000)
  return () => clearInterval(timer)
})
onDestroy(() => {
  disposed = true
})
// Match the complete authorized set locally. Never send typed text to the API or its query cache.
const apiKeysQuery = createQuery(() => {
  const id = scopeId
  return {
    queryKey: id !== undefined ? ['api-keys', { projectId: id }] : ['api-keys'],
    queryFn: () => (id !== undefined ? admin.apiKeys.listByProject(id) : admin.apiKeys.list()),
    ...spendRefresh,
    staleTime: 0,
  }
})
const stale = $derived(
  snapshotStale(queryClient, scopeId === undefined ? ['api-keys'] : ['api-keys', { projectId: scopeId }], apiKeysQuery),
)
const apiKeys = $derived(apiKeysQuery.data ?? [])
const activityQuery = createQuery(() => {
  const id = scopeId
  return {
    queryKey: ['stats-api-keys', '24h', id],
    queryFn: () => admin.stats.apiKeys(liveStatsWindow(86_400_000), id),
    enabled: !!apiKeysQuery.data?.length,
    refetchInterval: 30_000,
  }
})
const activityById = $derived(new Map(activityQuery.data?.map((item) => [item.api_key_id, item])))
const currencyQuery = createQuery(() => currencyQueryOptions())
const symbol = $derived(currencyQuery.isSuccess ? displayCurrency(currencyQuery.data).symbol : undefined)
let editorOpen = $state(false)
let editorApiKey = $state<ApiKey>()
let openedRows: ApiKey[] | undefined
// 刷新列表时保留当前编辑草稿。
const refreshedKey = $derived(
  editorOpen && editorApiKey && apiKeysQuery.data !== openedRows
    ? apiKeys.find((item) => item.id === editorApiKey?.id)
    : undefined,
)
let editorSession = $state(0)
let deleteTarget = $state<ApiKey>()
let deleteOpen = $state(false)
const actingKeyIds = new SvelteSet<string>()

let table = $state<DataTableController<ApiKey>>()
let pagination = $state({ pageIndex: 0, pageSize: 25 })
const projectNames = $derived(new Map(projects.map((item) => [item.id, item.name])))
function owner(key: ApiKey) {
  return project?.name || key.project_name || projectNames.get(key.project_id) || key.project_id
}
const search = createResourceSearch({
  scope: () => (project ? 'projects/' + project.id + '/api-keys' : 'admin/api-keys/' + (filterProjectId ?? '')),
  rows: () => apiKeys,
  text: (key) => key.name + ' ' + owner(key) + ' ' + key.project_id,
  filters: () => [
    {
      id: 'rpm',
      label: m.api_keys_limits(),
      options: [
        { id: 'limited', label: m.api_keys_limited(), quick: true },
        { id: 'unlimited', label: m.api_keys_unlimited(), quick: true },
      ],
      values: (key) => (key.rpm_limit == null ? 'unlimited' : 'limited'),
    },
    enabledFilter(apiKeys, (key) => key.is_enabled),
  ],
})
const visibleKeys = $derived(
  table
    ?.getTable()
    .getCenterRows()
    .map((row) => row.original) ?? search.rows,
)
const selectedProjectFilterLabel = $derived(
  filterProjectId
    ? (projects.find((item) => item.id === filterProjectId)?.name ?? filterProjectId)
    : m.api_keys_filter_all_projects(),
)
const resourcesEmpty = $derived(!filterProjectId && apiKeysQuery.data?.length === 0)
const tableLabels = $derived(getDataTableLabels())
const apiKeyColumnHelper = createDataTableColumnHelper<ApiKey>()
const columns = apiKeyColumnHelper.columns([
  apiKeyColumnHelper.accessor('name', {
    header: () => m.common_name(),
    cell: (context) => renderSnippet(nameCell, context),
    enableHiding: false,
    meta: { label: () => m.common_name(), cellClass: 'whitespace-normal', width: 'fill' },
    size: 160,
  }),
  apiKeyColumnHelper.accessor(owner, {
    id: 'project',
    header: () => m.api_keys_project(),
    cell: (context) => renderSnippet(projectCell, context),
    meta: { label: () => m.api_keys_project(), width: 'compact' },
    size: 132,
  }),
  apiKeyColumnHelper.accessor('rpm_limit', {
    cell: (context) => limitsLabel(context.row.original),
    id: 'limits',
    header: () => m.api_keys_limits(),
    meta: {
      label: () => m.api_keys_limits(),
      cellClass: 'font-technical whitespace-normal text-xs leading-5 text-muted-foreground tabular-nums',
      width: 'compact',
    },
    size: 102,
  }),
  apiKeyColumnHelper.accessor(
    (apiKey) => (apiKey.spend_available == null ? Infinity : Number(apiKey.spend_available)),
    {
      id: 'availableBalance',
      header: () => m.api_keys_available_balance(),
      cell: (context) => renderSnippet(balanceCell, context.row.original),
      meta: {
        label: () => m.api_keys_available_balance(),
        cellClass: 'font-technical whitespace-normal wrap-anywhere tabular-nums',
        width: 'compact',
      },
      size: 124,
    },
  ),
  apiKeyColumnHelper.accessor('expires_at', {
    header: () => m.api_keys_expires(),
    cell: (context) => renderSnippet(expiryCell, context),
    meta: {
      label: () => m.api_keys_expires(),
      cellClass: 'font-technical whitespace-normal wrap-anywhere text-xs tabular-nums',
      width: 'compact',
    },
    size: 112,
  }),
  apiKeyColumnHelper.accessor('is_enabled', {
    header: () => m.common_status(),
    cell: (context) => renderSnippet(apiKeyStatusCell, context),
    meta: { label: () => m.common_status(), width: 'compact' },
    size: 110,
  }),
  apiKeyColumnHelper.display({
    id: 'actions',
    header: () => m.common_actions(),
    cell: (context) => renderSnippet(apiKeyActionsCell, context),
    enableHiding: false,
    enableSorting: false,
    meta: { label: () => m.common_actions(), align: 'end', exportable: false, width: 'compact' },
    size: 88,
  }),
])

const apiKeyColumns = $derived(project ? columns.filter((column) => column.id !== 'project') : columns)

function getApiKeyRowId(apiKey: ApiKey): string {
  return apiKey.id
}

function expirationLabel(expiresAt: string | null | undefined): string {
  if (!expiresAt) return m.api_keys_never()
  return Number.isNaN(new Date(expiresAt).valueOf()) ? m.api_keys_invalid_date() : formatLogTime(expiresAt)
}

function limitsLabel(apiKey: ApiKey): string {
  return m.api_keys_rpm_value({ limit: apiKey.rpm_limit ?? m.api_key_editor_unlimited() })
}

// 可用余额 = 消费上限 − 已消费，由 Core 在展示币种下算好；没有上限的密钥不受余额约束。
function balanceLabel(apiKey: ApiKey): string {
  return apiKey.spend_available == null
    ? m.api_key_editor_unlimited()
    : symbol
      ? formatCostAmount(apiKey.spend_available, symbol)
      : '—'
}

function openCreate(): void {
  void openEditor()
}

async function recoverKeyDetail(error: unknown) {
  if (disposed) return
  toast.error(localizeBackendErrorMessage(error))
  await apiKeysQuery.refetch()
}

async function openEditor(apiKey?: ApiKey, id = apiKey?.id): Promise<void> {
  const request = ++editorRequest
  try {
    const detail = id && projectId ? await admin.apiKeys.get(projectId, id) : apiKey
    if (disposed || request !== editorRequest) return
    editorApiKey = detail
    openedRows = apiKeysQuery.data
    editorSession += 1
    editorOpen = true
  } catch (error) {
    if (disposed || request !== editorRequest) return
    await recoverKeyDetail(error)
  }
}

function askDelete(apiKey: ApiKey): void {
  deleteTarget = apiKey
  deleteOpen = true
}

async function toggleKey(apiKey: ApiKey): Promise<void> {
  if (stale || actingKeyIds.has(apiKey.id)) return
  actingKeyIds.add(apiKey.id)
  try {
    await admin.apiKeys.update(apiKey.id, { is_enabled: !apiKey.is_enabled }, projectId)
    if ((await refreshSnapshots(queryClient, [['api-keys']])) === 'stale' && !disposed)
      toast.warning(m.operation_refresh_failed())
  } catch (error) {
    if (isCommitted(error)) {
      const result = await refreshSnapshots(queryClient, [['api-keys']])
      if (!disposed) toast.warning(result === 'stale' ? m.operation_refresh_failed() : m.operation_committed())
    } else {
      await verifyUncertain(queryClient, error, [['api-keys']])
      if (!disposed) toast.error(localizeBackendErrorMessage(error))
    }
  } finally {
    actingKeyIds.delete(apiKey.id)
  }
}

async function deleteKey(): Promise<void> {
  if (stale || !deleteTarget || actingKeyIds.has(deleteTarget.id)) return
  const id = deleteTarget.id
  actingKeyIds.add(id)
  try {
    let committed = false
    try {
      await admin.apiKeys.delete(id, projectId)
    } catch (error) {
      if (!isCommitted(error)) {
        await verifyUncertain(queryClient, error, [['api-keys']])
        if (!disposed) toast.error(localizeBackendErrorMessage(error))
        return
      }
      committed = true
    }
    deleteOpen = false
    deleteTarget = undefined
    const result = await refreshSnapshots(queryClient, [['api-keys'], ['projects'], ['project']])
    if (disposed) return
    if (result === 'stale') toast.warning(m.operation_refresh_failed())
    else if (committed) toast.warning(m.operation_committed())
    else toast.success(m.api_keys_api_key_deleted())
  } finally {
    actingKeyIds.delete(id)
  }
}
</script>

<svelte:head><title>{m.api_keys_api_keys()} · Stravia</title></svelte:head>

{#snippet createKeyAction()}
  <div class="flex min-w-0 flex-wrap items-center gap-2">
    {#if !project && projects.length > 0}
      <Select.Root type="single" value={filterProjectId ?? '__all__'} onValueChange={filterByProject}>
        <Select.Trigger
          class="h-auto min-h-(--resource-control-height) w-44 max-w-full text-xs"
          aria-label={m.api_keys_project()}>
          <span class="whitespace-normal wrap-anywhere">{selectedProjectFilterLabel}</span>
        </Select.Trigger>
        <Select.Content>
          <Select.Item value="__all__" label={m.api_keys_filter_all_projects()}>
            {m.api_keys_filter_all_projects()}
          </Select.Item>
          {#each projects as project (project.id)}
            <Select.Item value={project.id} label={project.name}>{project.name}</Select.Item>
          {/each}
        </Select.Content>
      </Select.Root>
    {/if}
    <Button onclick={openCreate}><PlusIcon data-icon="inline-start" />{m.common_create_api_key()}</Button>
  </div>
{/snippet}

{#snippet keyActions(apiKey: ApiKey)}
  {#if apiKey.id}
    <Button
      size="icon-sm"
      variant="ghost"
      aria-label={m.api_keys_copy({ name: apiKey.name || apiKey.id })}
      onclick={async (event: MouseEvent & { currentTarget: HTMLElement }) => {
        const trigger = event.currentTarget
        const secret = admin.apiKeys.reveal(apiKey.id, projectId).then((value) => {
          if (disposed || !value) throw new Error('Key unavailable')
          return value
        })
        try {
          await copyText(secret, trigger)
          if (!disposed) toast.success(m.api_key_editor_api_key_copied())
        } catch {
          // WebKit 的 write 可能先于 reveal 失败，分别处理权限与剪贴板错误。
          try {
            await secret
          } catch (error) {
            return recoverKeyDetail(error)
          }
          if (!disposed) toast.error(m.api_key_editor_not_copy_api_key())
        }
      }}>
      <CopyIcon />
    </Button>
  {/if}
  <DropdownMenu.Root>
    <DropdownMenu.Trigger>
      {#snippet child({ props })}
        <Button
          {...props}
          size="icon-sm"
          variant="ghost"
          aria-label={m.api_keys_more_actions_value({ name: apiKey.name || apiKey.id })}>
          <MoreHorizontalIcon />
        </Button>
      {/snippet}
    </DropdownMenu.Trigger>
    <DropdownMenu.Content class="w-48" align="end">
      <DropdownMenu.Group>
        <DropdownMenu.Item onSelect={() => void toggleKey(apiKey)} disabled={stale || actingKeyIds.has(apiKey.id)}>
          {apiKey.is_enabled ? m.api_keys_disable_api_key() : m.api_keys_enable_api_key()}
        </DropdownMenu.Item>
      </DropdownMenu.Group>
      <DropdownMenu.Separator />
      <DropdownMenu.Group>
        <DropdownMenu.Item
          variant="destructive"
          disabled={stale || actingKeyIds.has(apiKey.id)}
          onSelect={() => askDelete(apiKey)}>
          {m.api_keys_delete_api_key()}
        </DropdownMenu.Item>
      </DropdownMenu.Group>
    </DropdownMenu.Content>
  </DropdownMenu.Root>
{/snippet}

{#snippet projectCell(context: DataTableCellContext<ApiKey>)}
  {@render ownerLink(context.row.original)}
{/snippet}

{#snippet ownerLink(apiKey: ApiKey)}
  <a
    href={resolve('/projects/[id]', { id: apiKey.project_id })}
    class="inline-flex items-center text-sm whitespace-normal wrap-anywhere underline-offset-2 hover:underline">
    {owner(apiKey)}
  </a>
{/snippet}

{#snippet balanceCell(apiKey: ApiKey)}
  <span>{balanceLabel(apiKey)}</span>
  <SpendSummary source={apiKey} {symbol} />
{/snippet}

{#snippet activity(apiKey: ApiKey)}
  {@const stats = activityById.get(apiKey.id)}
  <span class="text-xs leading-4 text-muted-foreground tabular-nums">
    {#if activityQuery.isPending}
      {m.common_loading()}
    {:else if activityQuery.error}
      {m.api_keys_activity_unavailable()}
    {:else if !stats || stats.request_count === 0}
      {m.api_keys_not_used()}
    {:else}
      <UsageCount value={stats.request_count} display={(count: string) => m.api_keys_requests({ count })} />
      {#if stats.last_used_at}
        <span class="inline-block max-w-full">
          · {m.api_keys_last_used({
            time: formatMonthDay(stats.last_used_at) + ' ' + formatMinuteTime(stats.last_used_at),
          })}
        </span>{/if}
    {/if}
  </span>
{/snippet}

{#snippet identity(apiKey: ApiKey)}
  {@const mask = apiKey.key_preview}
  <button
    type="button"
    data-row-primary
    class="cursor-pointer text-start text-sm font-medium whitespace-normal wrap-anywhere"
    onclick={() => void openEditor(apiKey)}>
    {apiKey.name || apiKey.id}
  </button>
  <Badge variant="secondary">
    {apiKey.ownership === 'shared' ? m.api_key_ownership_shared() : m.api_key_ownership_personal()}
  </Badge>
  {#if mask}<span class="font-technical text-xs text-muted-foreground" aria-label={m.api_keys_masked_api_key()}>
      {mask}
    </span>{/if}
{/snippet}

{#snippet nameCell(context: DataTableCellContext<ApiKey>)}
  <Item.Root size="xs" class="items-start flex-nowrap border-0 p-0">
    <Item.Media variant="icon" class="size-7 rounded-md bg-accent text-brand">
      <KeyRoundIcon />
    </Item.Media>
    <Item.Content>
      <Item.Title>{@render identity(context.row.original)}</Item.Title>
      {@render activity(context.row.original)}
    </Item.Content>
  </Item.Root>
{/snippet}

{#snippet expiryCell(context: DataTableCellContext<ApiKey>)}
  {@render expiry(context.row.original)}
{/snippet}
{#snippet expiry(apiKey: ApiKey)}
  {#if apiKey.expires_at && Date.parse(apiKey.expires_at) <= now}
    <StatusIndicator compact tone="warning" label={m.api_keys_expired()} />
  {/if}
  <span>{expirationLabel(apiKey.expires_at)}</span>
{/snippet}

{#snippet apiKeyStatusCell(context: DataTableCellContext<ApiKey>)}
  {@render status(context.row.original)}
{/snippet}
{#snippet status(apiKey: ApiKey)}
  <StatusIndicator
    compact
    label={apiKey.is_enabled ? m.common_enabled_status() : m.common_disabled_status()}
    tone={apiKey.is_enabled ? 'healthy' : 'neutral'} />
{/snippet}

{#snippet apiKeyActionsCell(context: DataTableCellContext<ApiKey>)}
  <div class="flex justify-end gap-1">{@render keyActions(context.row.original)}</div>
{/snippet}

<RoutePage resource="list" variant="table" empty={resourcesEmpty}>
  <PageHeader
    title={m.api_keys_api_keys()}
    actions={!resourcesEmpty && (project || filterProjectId || apiKeys.length) ? createKeyAction : undefined} />

  <section
    class={['route-section', !resourcesEmpty && 'route-table-workspace gap-3']}
    aria-labelledby="api-key-table-title">
    <h2 id="api-key-table-title" class="sr-only">{m.api_keys_client_credentials()}</h2>

    {#if activityQuery.error && apiKeys.length}
      <RequestFailure
        title={m.api_keys_activity_unavailable()}
        message={localizeBackendErrorMessage(activityQuery.error)}
        retry={() => activityQuery.refetch()}
        retrying={activityQuery.isFetching} />
    {/if}
    {#if stale}<p role="alert">{m.operation_snapshot_stale()}</p>{/if}
    {#if apiKeysQuery.error}
      <RequestFailure
        title={m.api_keys_api_keys_not_loaded()}
        message={localizeBackendErrorMessage(apiKeysQuery.error)}
        retry={() => apiKeysQuery.refetch()}
        retrying={apiKeysQuery.isFetching} />
    {/if}

    {#if apiKeysQuery.isPending}
      <div class="flex flex-col border-y" aria-label={m.api_keys_loading_api_keys()}>
        {#each Array(5) as _, index (index)}<div
            class="grid grid-cols-[2fr_2fr_3fr_1fr] gap-4 border-b p-3 last:border-b-0">
            <Skeleton class="h-6" /><Skeleton class="h-6" /><Skeleton class="h-6" /><Skeleton class="h-6" />
          </div>{/each}
      </div>
    {:else if resourcesEmpty}
      <Empty.Root class="mx-auto my-auto w-full max-w-xl border-0 py-10">
        <Empty.Header><Empty.Title>{m.api_keys_no_api_keys_created()}</Empty.Title></Empty.Header><Empty.Content>
          <Button onclick={openCreate}>{m.api_keys_create_first_api_key()}</Button>
        </Empty.Content>
      </Empty.Root>
    {:else if apiKeysQuery.data && !apiKeys.length}
      <Empty.Root class="border-0">
        <Empty.Header><Empty.Title>{m.api_keys_no_matches()}</Empty.Title></Empty.Header>
      </Empty.Root>
    {:else if apiKeysQuery.data !== undefined}
      <ResourceToolbar {search} {table} columns="table" label={m.api_keys_search()} />
      {#snippet empty()}<ResourceNoResults {search} />{/snippet}
      <div class="route-desktop-table min-h-0 flex-1">
        <DataTable
          variant="list"
          workbench
          bind:this={table}
          data={search.rows}
          {empty}
          size="small"
          paginator={!!project && (search.rows.length > 25 || pagination.pageSize !== 25)}
          bind:pagination
          onStateRestore={() => {
            // 同一个项目有多次访问时，当前历史条目的页码优先于表格最近保存的页码。
            if (search.view.pagination) pagination = search.view.pagination
          }}
          onStateSave={() => (search.view.pagination = pagination)}
          columns={apiKeyColumns}
          labels={tableLabels}
          getRowId={getApiKeyRowId}
          ariaLabel={m.api_keys_client_credentials()}
          stickyHeader
          sortMode="multiple"
          resizableColumns
          stateKey={project ? 'stravia:project-api-keys:' + project.id : 'stravia:api-keys:table-v2'} />
      </div>
      <div class="route-mobile-list">
        {#each visibleKeys as apiKey (apiKey.id)}
          <div class="route-mobile-row">
            <Item.Root class="col-span-full flex-nowrap items-start border-0 p-0">
              <Item.Content class="flex-row flex-wrap items-center gap-x-3 gap-y-1.5 text-xs text-muted-foreground">
                <Item.Title class="text-foreground">{@render identity(apiKey)}</Item.Title>
                {#if !project}{@render ownerLink(apiKey)}{/if}
                <span class="font-technical">{limitsLabel(apiKey)}</span>
                <span>{m.api_keys_available_balance()}: {balanceLabel(apiKey)}</span>
                <SpendSummary source={apiKey} {symbol} />
                {@render status(apiKey)}
                {@render expiry(apiKey)}
                <div class="mt-1 w-full">{@render activity(apiKey)}</div>
              </Item.Content>
              <Item.Actions class="gap-1">{@render keyActions(apiKey)}</Item.Actions>
            </Item.Root>
          </div>
        {:else}
          {@render empty()}
        {/each}
        {#if project && search.rows.length > pagination.pageSize}
          <div class="mt-3 flex flex-wrap justify-end gap-2">
            <Button variant="outline" disabled={!pagination.pageIndex} onclick={() => table?.getTable().previousPage()}>
              {m.common_previous()}
            </Button>
            <Button
              variant="outline"
              disabled={(pagination.pageIndex + 1) * pagination.pageSize >= search.rows.length}
              onclick={() => table?.getTable().nextPage()}>
              {m.common_next()}
            </Button>
          </div>
        {/if}
      </div>
    {/if}
  </section>
</RoutePage>

{#key editorSession}
  <ApiKeyEditor
    {stale}
    {project}
    initialProjectId={filterProjectId}
    {focusHistoryRecall}
    bind:open={editorOpen}
    {refreshedKey}
    apiKey={editorApiKey} />
{/key}

<AlertDialog.Root bind:open={deleteOpen} pending={!!deleteTarget && actingKeyIds.has(deleteTarget.id)}>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>
        {deleteTarget ? m.api_keys_delete_named_key({ name: deleteTarget.name }) : m.api_keys_delete_api_key_question()}
      </AlertDialog.Title>
      <AlertDialog.Description>
        {deleteTarget ? m.api_keys_delete_value_clients_using_lose_access_immediately({ name: deleteTarget.name }) : ''}
      </AlertDialog.Description>
    </AlertDialog.Header>
    <AlertDialog.Footer>
      <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action disabled={stale} variant="destructive" onclick={() => void deleteKey()}>
        {m.api_keys_delete_api_key_label()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>
