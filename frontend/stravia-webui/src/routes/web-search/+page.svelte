<script lang="ts">
import { snapshotWriter } from '#lib/snapshot-policy.js'
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { toast } from 'svelte-sonner'

import { admin, capabilitiesQueryOptions, PROXY_MODE_SYSTEM } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { WEB_SEARCH_FETCH_EXTENSIONS_SLOT } from '#lib/extensions/index.js'
import { effectiveModelDisplayName, logicalModelOption, sortLogicalModels } from '#lib/logical-model.js'
import type { ExternalSearchRoute, WebAccessSettings, WebSearchBackend, WebSearchConfig } from '#lib/types.js'
import ExtensionSlot from '#lib/components/extension-slot.svelte'
import PageHeader from '#lib/components/page-header.svelte'
import RoutePage from '#lib/components/route-page.svelte'
import ProxySelect from '#lib/components/proxy-select.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import SearchCombobox from '#lib/components/search-combobox.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import FormSheet from '#lib/components/form-sheet.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'

const queryClient = useQueryClient()
const searchWriter = snapshotWriter(queryClient, 'web-search-config')
const accessWriter = snapshotWriter(queryClient, 'web-access-settings')
const configQuery = createQuery(() => ({ queryKey: ['web-search-config'], queryFn: admin.webSearch.config.get }))
const externalRoutesQuery = createQuery(() => ({
  queryKey: ['web-search-external-routes'],
  queryFn: admin.webSearch.externalRoutes,
}))
const webAccessSettingsQuery = createQuery(() => ({
  queryKey: ['web-access-settings'],
  queryFn: admin.webAccess.settings.get,
}))
const capabilitiesQuery = createQuery(() => capabilitiesQueryOptions())

// 保存中的选择先显示；请求结束后回到服务器确认值（成功即新值，失败即旧值）。
let pendingRoute = $state<string | null | undefined>(undefined)
let toggleSaving = $state(false)
let toggleError = $state('')
let routeSaving = $state(false)
let routeError = $state('')
let clearOpen = $state(false)
let clearSaving = $state(false)
let clearError = $state('')
let pendingFetchProxyMode = $state<string | undefined>(undefined)
let fetchProxySaving = $state(false)
let fetchProxyError = $state('')

// 任一完整配置写入进行中：总开关、路由选择与解除绑定 Sheet 串行，避免用同一 revision 并发提交。
const writing = $derived(toggleSaving || routeSaving || clearSaving || searchWriter.locked() || configQuery.isError)
const proxyLocked = $derived(fetchProxySaving || accessWriter.locked() || webAccessSettingsQuery.isError)
let clearTarget = $state<string | null>(null)
const config = $derived(configQuery.data)
const capabilities = $derived(capabilitiesQuery.data?.capabilities ?? [])
const webAccessSettings = $derived(webAccessSettingsQuery.data)
const savedFetchProxyMode = $derived(webAccessSettings?.fetch_proxy_mode.trim() || PROXY_MODE_SYSTEM)
const fetchProxyDraft = $derived(pendingFetchProxyMode ?? savedFetchProxyMode)
const routesPending = $derived(externalRoutesQuery.isPending)
const routesError = $derived(externalRoutesQuery.isError)
const routesReady = $derived(externalRoutesQuery.isSuccess)
const externalRoutes = $derived(externalRoutesQuery.data ?? [])
const boundRouteId = $derived(config?.backend?.route_id ?? null)
const routeDraft = $derived(pendingRoute === undefined ? boundRouteId : pendingRoute)

const availableRoutes = $derived.by(() => {
  // 在提前返回前订阅查询状态与数据，避免未绑定路由时漏掉后续更新。
  const pending = routesPending
  const errored = routesError
  const ready = routesReady
  const routes = externalRoutes
  if (pending || errored || !ready) return []
  return routes.filter((route) => route.available)
})

const boundRoute = $derived.by(() => {
  const pending = routesPending
  const errored = routesError
  const ready = routesReady
  const routes = externalRoutes
  if (!boundRouteId || pending || errored || !ready) return undefined
  return routes.find((route) => route.model_id === boundRouteId)
})

const boundRouteUnavailable = $derived.by(() => {
  const pending = routesPending
  const errored = routesError
  const ready = routesReady
  const routes = externalRoutes
  if (!boundRouteId || pending || errored || !ready) return false
  return !routes.some((route) => route.model_id === boundRouteId && route.available)
})

const canEnable = $derived.by(() => {
  const pending = routesPending
  const errored = routesError
  const ready = routesReady
  const routes = externalRoutes
  if (!boundRouteId || pending || errored || !ready) return false
  return routes.some((route) => route.model_id === boundRouteId && route.available)
})

// 已保存但不再可用的 Route 仍可识别，但不能被新选；已移除的历史值补成禁用占位项。
const displayedRoutes = $derived.by((): ExternalSearchRoute[] => {
  const routes = sortLogicalModels(externalRoutes)
  const selectedId = routeDraft
  if (!selectedId || routes.some((route) => route.model_id === selectedId)) return routes
  return [...routes, { id: selectedId, model_id: selectedId, display_name: selectedId, available: false }]
})

const routeOptions = $derived(
  displayedRoutes.map((route) => ({
    ...logicalModelOption({ id: route.model_id, model_id: route.model_id, display_name: route.display_name }),
    disabled: !route.available,
  })),
)

const clearSummary = $derived(boundRoute ? effectiveModelDisplayName(boundRoute) : (boundRouteId ?? ''))

interface ConfigPatch {
  enabled?: boolean
  backend?: WebSearchBackend
}

/**
 * 完整配置写入：始终以提交瞬间已确认的配置为底，只覆盖本次要改的字段。
 * 失败（含 revision 冲突）时先刷新服务器确认值，再把错误交回调用方处理。
 */
async function writeConfig(patch: ConfigPatch): Promise<WebSearchConfig> {
  const current = configQuery.data
  if (!current) throw new Error(m.web_search_settings_not_loaded())
  return searchWriter.save('', () =>
    admin.webSearch.config.update({
      revision: current.revision,
      enabled: patch.enabled ?? current.enabled,
      backend: patch.backend ?? current.backend,
      updated_at: current.updated_at,
    }),
  )
}

async function toggleEnabled(enabled: boolean): Promise<void> {
  const current = configQuery.data
  if (!current || writing || enabled === current.enabled || (enabled && !canEnable)) return
  toggleSaving = true
  toggleError = ''
  try {
    await writeConfig({ enabled })
  } catch (error) {
    toggleError = localizeBackendErrorMessage(error)
  } finally {
    toggleSaving = false
  }
}

async function persistRoute(routeId: string): Promise<void> {
  const current = configQuery.data
  if (!current || writing) return
  pendingRoute = routeId
  routeSaving = true
  routeError = ''
  try {
    await writeConfig({ backend: { kind: 'external', route_id: routeId } })
    pendingRoute = undefined
    toggleError = ''
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: ['models'] }),
      queryClient.invalidateQueries({ queryKey: ['web-search-external-routes'] }),
    ])
  } catch (error) {
    // 即时保存失败：选择回到服务器确认值，错误留在当前位置以便重试。
    pendingRoute = undefined
    routeError = localizeBackendErrorMessage(error)
  } finally {
    routeSaving = false
  }
}

function chooseRoute(value: string): void {
  if (writing || !value) return
  const route = externalRoutes.find((item) => item.model_id === value)
  if (!route?.available) return
  if (value === routeDraft && !routeError) return
  void persistRoute(value)
}

function openClear(): void {
  if (writing || !boundRouteId) return
  clearError = ''
  clearTarget = boundRouteId
  clearOpen = true
}

async function unlinkRoute(): Promise<void> {
  if (writing || !boundRouteId || clearTarget !== boundRouteId) return
  clearSaving = true
  clearError = ''
  try {
    // 解除绑定同时关闭功能，显式确认后才生效。
    await writeConfig({ enabled: false, backend: { kind: 'external', route_id: null } })
    pendingRoute = undefined
    routeError = ''
    toggleError = ''
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: ['models'] }),
      queryClient.invalidateQueries({ queryKey: ['web-search-external-routes'] }),
    ])
    clearOpen = false
    toast.success(m.web_search_settings_saved())
  } catch (error) {
    clearError = localizeBackendErrorMessage(error)
    if (clearTarget !== boundRouteId || searchWriter.locked()) {
      clearOpen = false
      routeError = clearError
    }
  } finally {
    clearSaving = false
  }
}

async function selectFetchProxyMode(nextMode: string): Promise<void> {
  const current = webAccessSettingsQuery.data
  if (!current || proxyLocked) return
  if (nextMode === savedFetchProxyMode && !fetchProxyError) return
  pendingFetchProxyMode = nextMode
  fetchProxySaving = true
  fetchProxyError = ''
  try {
    const input: WebAccessSettings = {
      search_provider_ids: current.search_provider_ids,
      fetch_provider_ids: current.fetch_provider_ids,
      fetch_proxy_mode: nextMode,
    }
    await accessWriter.save('', () => admin.webAccess.settings.update(input))
    pendingFetchProxyMode = undefined
  } catch (error) {
    // 即时保存失败：选择回到服务器确认值，错误留在当前位置以便重试。
    pendingFetchProxyMode = undefined
    fetchProxyError = localizeBackendErrorMessage(error)
  } finally {
    fetchProxySaving = false
  }
}
</script>

<svelte:head><title>{m.web_search_title()} · Stravia</title></svelte:head>

<RoutePage variant="settings">
  <PageHeader title={m.web_search_title()} />

  <section id="web-search" class="route-section" aria-labelledby="web-search-section-title">
    <h2 id="web-search-section-title" class="sr-only">{m.web_search_title()}</h2>
    {#if searchWriter.failure() && !toggleError && !routeError && !clearError && !writing}
      <Alert.Root variant="destructive">
        <Alert.Description>{localizeBackendErrorMessage(searchWriter.failure())}</Alert.Description>
      </Alert.Root>
    {/if}
    {#if configQuery.isError}
      <RequestFailure
        title={m.web_search_settings_not_loaded()}
        message={localizeBackendErrorMessage(configQuery.error)}
        retry={() => configQuery.refetch()}
        retrying={configQuery.isFetching} />
    {/if}
    {#if configQuery.isPending}
      <div class="flex flex-col gap-4" aria-label={m.common_settings_loading()} aria-busy="true">
        <Skeleton class="h-12" />
        <Skeleton class="h-12" />
      </div>
    {/if}
    {#if config}
      {@const savedConfig = config}
      <div>
        <SettingRow
          title={m.web_search_enable()}
          hint={m.web_search_enable_help()}
          description={!savedConfig.enabled && !canEnable && routesReady
            ? m.web_search_enable_prerequisite()
            : undefined}
          layout="inline">
          {#snippet children({ titleId, descriptionId })}
            {#if toggleSaving}<Spinner aria-label={m.web_search_saving_enabled_state()} />{/if}
            <Switch
              bind:checked={() => savedConfig.enabled, (value: boolean) => void toggleEnabled(value)}
              disabled={writing || (!savedConfig.enabled && !canEnable)}
              aria-busy={toggleSaving}
              aria-labelledby={titleId}
              aria-describedby={descriptionId} />
          {/snippet}
        </SettingRow>
        {#if toggleError}
          <Alert.Root variant="destructive" class="my-3">
            <Alert.Description>{toggleError}</Alert.Description>
          </Alert.Root>
        {/if}

        <SettingRow
          title={m.web_search_external_route()}
          hint={m.web_search_route_hint()}
          labelFor="web-search-route"
          layout="stacked"
          description={routesReady && availableRoutes.length === 0 && !boundRouteId
            ? m.web_search_no_eligible_routes()
            : undefined}>
          <div class="flex w-full min-w-0 flex-wrap items-center gap-2 @min-[28rem]/setting-row:flex-nowrap">
            {#if routesPending}
              <Skeleton class="h-9 w-full min-w-0 flex-1" aria-label={m.web_search_routes_loading()} aria-busy="true" />
            {:else}
              <SearchCombobox
                id="web-search-route"
                class="w-full min-w-0 @min-[28rem]/setting-row:w-auto @min-[28rem]/setting-row:flex-1"
                value={routeDraft ?? ''}
                options={routeOptions}
                placeholder={m.web_search_select_external_route()}
                emptyText={m.common_no_matching_models()}
                disabled={writing || routesError || (!boundRouteId && availableRoutes.length === 0)}
                onValueChange={chooseRoute} />
              {#if routeSaving}
                <Spinner class="shrink-0" aria-label={m.web_search_saving_route()} />
              {/if}
              {#if routesReady && availableRoutes.length === 0 && !boundRouteId}
                <Button type="button" variant="outline" size="sm" class="shrink-0" href={resolve('admin/models')}>
                  {m.connect_add_a_model()}
                </Button>
              {/if}
              {#if boundRouteId}
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  class="shrink-0"
                  disabled={writing}
                  onclick={openClear}>
                  {m.web_search_unlink_external_route()}
                </Button>
              {/if}
            {/if}
          </div>
        </SettingRow>
        {#if routesError}
          <RequestFailure
            class="my-3"
            title={m.web_search_external_routes_not_loaded()}
            message={localizeBackendErrorMessage(externalRoutesQuery.error)}
            retry={() => externalRoutesQuery.refetch()}
            retrying={externalRoutesQuery.isFetching} />
        {/if}
        {#if boundRouteUnavailable}
          <Alert.Root variant="warning" role="status" class="my-3 gap-1.5">
            <StatusIndicator compact tone="warning" label={m.common_unavailable()} class="w-fit" />
            <Alert.Description class="flex flex-wrap items-baseline gap-x-2 gap-y-1">
              <span>{m.web_search_external_route_unavailable()}</span>
              <a
                href={resolve('admin/models')}
                class="shrink-0 font-medium text-primary underline underline-offset-3 hover:text-primary/80">
                {m.web_search_manage_models()}
              </a>
            </Alert.Description>
          </Alert.Root>
        {/if}
        {#if routeError}
          <Alert.Root variant="destructive" class="my-3">
            <Alert.Description>{routeError}</Alert.Description>
          </Alert.Root>
        {/if}
      </div>
    {/if}
  </section>

  <section id="web-fetch" class="route-section" aria-labelledby="web-fetch-section-title">
    <h2 id="web-fetch-section-title" class="route-section-title">{m.web_search_fetch_title()}</h2>
    {#if webAccessSettingsQuery.isError}
      <RequestFailure
        title={m.web_search_fetch_settings_not_loaded()}
        message={localizeBackendErrorMessage(webAccessSettingsQuery.error)}
        retry={() => void webAccessSettingsQuery.refetch()}
        retrying={webAccessSettingsQuery.isFetching} />
    {:else if webAccessSettingsQuery.isPending}
      <div class="flex flex-col gap-4" aria-label={m.common_settings_loading()} aria-busy="true">
        <Skeleton class="h-12" />
      </div>
    {:else if webAccessSettings}
      <div>
        <SettingRow
          title={m.web_search_fetch_proxy()}
          hint={m.web_search_fetch_proxy_hint()}
          labelFor="web-fetch-proxy-mode"
          controlSize="setting">
          {#snippet children({ titleId })}
            {#if fetchProxySaving}
              <Spinner class="shrink-0" aria-label={m.web_search_fetch_proxy_saving()} />
            {/if}
            <ProxySelect
              id="web-fetch-proxy-mode"
              class="flex-1"
              value={fetchProxyDraft}
              disabled={proxyLocked}
              ariaLabelledby={titleId}
              onchange={(next: string) => void selectFetchProxyMode(next)} />
          {/snippet}
        </SettingRow>
        {#if fetchProxyError || (accessWriter.failure() && !proxyLocked)}
          <Alert.Root variant="destructive" class="my-3">
            <Alert.Description>
              {fetchProxyError || localizeBackendErrorMessage(accessWriter.failure())}
            </Alert.Description>
          </Alert.Root>
        {/if}
      </div>
    {/if}

    <ExtensionSlot
      class="mt-4"
      slot={WEB_SEARCH_FETCH_EXTENSIONS_SLOT}
      {capabilities}
      props={{ settings: webAccessSettings, saving: proxyLocked }} />
  </section>
</RoutePage>

<FormSheet
  bind:open={clearOpen}
  title={m.web_search_unlink_external_route()}
  submitLabel={m.web_search_unlink_route_submit()}
  footerNote={m.web_search_unlink_external_impact()}
  submitDisabled={writing || !boundRouteId || clearTarget !== boundRouteId}
  saving={clearSaving}
  error={clearError}
  draft={() => null}
  onsubmit={unlinkRoute}>
  <SettingRow title={m.web_search_external_route()} value={clearSummary} layout="inline" />
</FormSheet>
