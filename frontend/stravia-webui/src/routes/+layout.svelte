<script lang="ts">
import TechnicalDetails from '#lib/components/technical-details.svelte'
import { backendErrorDetail } from '#lib/backend-error.js'
import RoutePage from '@dawnroof/ui/components/route-page'
import { browser } from '$app/env'
import { afterNavigate, goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { page } from '$app/state'
import { QueryClient, QueryClientProvider } from '@tanstack/svelte-query'
import { ModeWatcher } from 'mode-watcher'
import { useShellAppearance } from '#lib/shell-appearance.svelte.js'
import { provideDraftNavigation } from '#lib/draft-guard.svelte.js'
import { personalSettings } from '#lib/personal-settings.svelte.js'
import { untrack, type Snippet } from 'svelte'
import '../app.css'
import '#lib/components/shell.css'
import AppShell from '#lib/components/app-shell.svelte'
import { ensureBuildExtensionsRegistered } from '#lib/extensions/index.js'
import DesktopCliApproval from '#lib/components/desktop-cli-approval.svelte'
import DesktopStartup from '#lib/components/desktop-startup.svelte'
import ServerStartup from '#lib/components/server-startup.svelte'
import { connectServerStartup, initialServerStartupState } from '#lib/server-startup.js'
import type { ServerStartupState } from '#lib/server-startup.js'
import DesktopStartupNotices from '#lib/components/desktop-startup-notices.svelte'
import ProductUpdateOverlay from '#lib/components/product-update-overlay.svelte'
import ModelChangesSheet from '#lib/components/model-changes-sheet.svelte'
import { setModelChanges, type ModelChanges } from '#lib/model-changes.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Toaster } from '#lib/components/ui/sonner/index.js'
import * as Tooltip from '#lib/components/ui/tooltip/index.js'
import { projectPath, projectRoute } from '#lib/project-workspace.js'
import { projectReturn } from '#lib/admin-workspace.js'
import { setConnectSetup } from '#lib/connect-setup.js'
import { ConsoleChats, setConsoleChats } from '#lib/console-chat.svelte.js'
import type { ConnectSetup } from '#lib/connect-setup.js'

import { connectDesktopStartup, desktopFrontendFailure, initialDesktopStartupState } from '#lib/desktop-startup.js'

import type { DesktopStartupState } from '#lib/desktop-startup.js'
import { experimentalFeatures } from '#lib/experimental-features.svelte.js'
import { localeState } from '#lib/localization.svelte.js'
import * as m from '#lib/paraglide/messages.js'
import { admin, adminIdentityQuery, capabilitiesQueryOptions, isTauri } from '#lib/admin-client.js'
import { hasPermission } from '#lib/session-permissions.js'
import { getAuthState, restoreAuthentication } from '#lib/auth.js'
import { ProviderAllowanceRead } from '#lib/provider-allowance-read.svelte.js'

import {
  createDesktopUpdateBridge,
  ProductUpdateCoordinator,
  setProductUpdateCoordinator,
} from '#lib/product-update.svelte.js'

let { children }: { children: Snippet } = $props()
provideDraftNavigation()
const connectSetup = $state<ConnectSetup>({ draft: undefined, createKey: false })
setConnectSetup(connectSetup)
const chats = new ConsoleChats()
setConsoleChats(chats)
let modelChanges = $state<ModelChanges>()
setModelChanges({
  show: (providerId) => modelChanges?.show(providerId),
  reveal: (recordId) => modelChanges?.reveal(recordId),
})
const setupRoute = $derived(projectRoute(page.route.id, page.params.id))
const isSetupResource = $derived(
  setupRoute
    ? setupRoute.id === connectSetup.draft?.projectId && ['api-keys', 'features', 'models'].includes(setupRoute.task)
    : /^\/admin\/(providers|allowances|models)(\/|$)/.test(page.url.pathname),
)

afterNavigate(({ shallow, type }) => {
  if (shallow && type === 'goto') return

  if (!isSetupResource && setupRoute?.task !== 'connect') {
    connectSetup.draft = undefined
    connectSetup.createKey = false
  }
})

let authReady = $state(false)
const extensions = ensureBuildExtensionsRegistered()
const matchedPublicRoute = $derived(
  extensions.matchPublicRoute(page.url.pathname, undefined, page.route.id === '/[...path]'),
)
const isPublicExtensionRoute = $derived(matchedPublicRoute !== null)
const isPublicAuthRoute = $derived(['/login', '/setup', '/cli/authorize'].includes(page.url.pathname))
// The registry returns the same route object for parameter-only changes. Load once per matched route.
const publicRoute = $derived(matchedPublicRoute?.route)
const publicModule = $derived(publicRoute?.load())

let desktopStartup = $state.raw<DesktopStartupState>(initialDesktopStartupState)
let serverStartup = $state.raw<ServerStartupState>(initialServerStartupState)
let serverConnectionError = $state(false)
let serverAuthenticationError = $state<'unavailable' | 'forbidden'>()
const updatesReady = $derived(
  authReady && !isPublicAuthRoute && !isPublicExtensionRoute && (!isTauri || desktopStartup.status === 'ready'),
)
const serverSurfaceState = $derived<ServerStartupState>(
  serverStartup.status === 'ready' && !authReady
    ? {
        status: 'starting',
        progress: { phase: 'session', label: 'Checking authentication', completed: 0, total: null },
      }
    : serverStartup,
)

const desktopSurfaceState = $derived<DesktopStartupState>(
  desktopStartup.status === 'ready' && !authReady
    ? { ...desktopStartup, status: 'starting', stage: 'session', progress: null }
    : desktopStartup,
)

const queryClient = new QueryClient({
  defaultOptions: { queries: { refetchOnWindowFocus: false, retry: 1, staleTime: 10_000 } },
})

// 设置快照由用户显式重试，身份切换或视图卸载不能触发 Query 的第二次请求。
for (const scope of ['setting', 'outbound-proxy-settings', 'outbound-proxy-system', 'artifact-settings'])
  queryClient.setQueryDefaults([scope], { retry: false })

ProviderAllowanceRead.provide(queryClient, { providers: admin.providers.list, ...admin.allowances })

const updates = new ProductUpdateCoordinator(admin.updates, browser && isTauri ? createDesktopUpdateBridge() : null)

setProductUpdateCoordinator(updates)

$effect(() => {
  if (updatesReady) return personalSettings.connect()
})

// 登录页与初始化页不会触发更新查询；登录后通过 SPA 跳转离开公开鉴权页时再加载本地状态并触发自动检查。
$effect(() => {
  if (!updatesReady) return

  const controller = new AbortController()
  let active = true
  let disconnect: (() => void) | undefined

  void (async () => {
    try {
      if (!isTauri && !hasPermission(await queryClient.fetchQuery(capabilitiesQueryOptions()), 'platform:manage'))
        return
      if (!active) return
      await updates.load(controller.signal)
      if (!active) return

      const stop = await updates.connectDesktopBridge()
      if (!active) {
        stop()
        return
      }
      disconnect = stop

      if (import.meta.env.MODE !== 'desktop-e2e') await updates.automaticCheck()
    } catch {
      // Product update integration is optional and must not hide an otherwise ready gateway.
      console.warn('Stravia product update integration is unavailable')
    }
  })()

  return () => {
    active = false
    controller.abort()
    disconnect?.()
  }
})

// The WDIO plugin installs a desktop automation bridge as a module side effect, so desktop-e2e must load it before startup/auth work.
const desktopE2eBridge =
  browser && isTauri && import.meta.env.MODE === 'desktop-e2e' ? import('@wdio/tauri-plugin') : Promise.resolve()

useShellAppearance()
if (browser) {
  localeState.restore()
  experimentalFeatures.restore()
}

// 公开页不启动管理会话；通过站内导航离开公开页时再启动。
$effect(() => {
  if (!isPublicExtensionRoute) return untrack(startApplication)
})

function startApplication() {
  serverConnectionError = false
  serverAuthenticationError = undefined
  let disposed = false
  let applicationInitializationStarted = false
  let disconnectDesktopStartup: (() => void) | undefined
  let disconnectServerStartup: (() => void) | undefined

  const failDesktopStartup = (stage: 'session' | 'desktop', details: string) => {
    if (disposed) return

    authReady = false

    desktopStartup = { ...desktopFrontendFailure(stage, details), logPath: desktopStartup.logPath }
  }

  const initializeAuth = async (desktop: boolean) => {
    try {
      const state = await restoreAuthentication(await getAuthState())
      if (disposed) return false
      if (state.authenticated && state.mode === 'server') {
        queryClient.setQueryData(adminIdentityQuery.queryKey, { username: state.username })
      }
      const path = window.location.pathname
      const authenticationPage = path === '/login'
      const setupPage = path === '/setup'

      if (desktop && (state.mode !== 'desktop' || !state.authenticated)) {
        failDesktopStartup('session', 'frontend_auth_state_unavailable')
        return false
      }
      if (!desktop && state.mode === 'setup' && !setupPage) {
        window.location.replace('/setup')
        return false
      }
      if (!desktop && (state.mode === 'server' || state.mode === 'unavailable') && !state.authenticated) {
        if (!authenticationPage) {
          // Keep a project deep link on this login history entry, not in a cross-tab preference or a redirect parameter.
          const destination = projectReturn(page.url, undefined)
          if (destination) {
            await goto(resolve('/login'), { replace: true, persistState: true, state: { projectReturn: destination } })
            return true
          }
          window.location.replace(
            path === '/cli/authorize' ? `/login?cli=${encodeURIComponent(window.location.search)}` : '/login',
          )
          return false
        }
      }

      if (
        (state.mode === 'desktop' ||
          ((state.mode === 'server' || state.mode === 'unavailable') && state.authenticated)) &&
        (authenticationPage || setupPage) &&
        !(authenticationPage && !desktop && extensions.loginView)
      ) {
        const cli = authenticationPage && !desktop && page.url.searchParams.get('cli')
        const destination = authenticationPage ? (page.state.projectReturn ?? '/') : '/'
        window.location.replace(cli && cli.startsWith('?') ? `/cli/authorize${cli}` : destination)
        return false
      }
      if (state.authenticated) await personalSettings.refresh()
    } catch (cause) {
      if (disposed) return false
      if (desktop) {
        failDesktopStartup('session', 'frontend_auth_bootstrap_failed')
        return false
      }
      serverAuthenticationError = (cause as { status?: number } | null)?.status === 403 ? 'forbidden' : 'unavailable'
      return false
    }
    return true
  }

  const initializeApplication = async (desktop: boolean) => {
    if (applicationInitializationStarted || disposed) return

    applicationInitializationStarted = true

    if (!(await initializeAuth(desktop)) || disposed) return
    if (desktop && desktopStartup.status !== 'ready') return

    authReady = true
  }

  const applyDesktopStartup = (state: DesktopStartupState) => {
    if (disposed) return
    desktopStartup = state
    if (state.status === 'ready') {
      localeState.enableDesktopSync()
      void initializeApplication(true)
    } else authReady = false
  }

  const initializeDesktop = async () => {
    try {
      await desktopE2eBridge
    } catch {
      failDesktopStartup('desktop', 'desktop_e2e_bridge_failed')
      return
    }

    try {
      const disconnect = await connectDesktopStartup(applyDesktopStartup)
      if (disposed) disconnect()
      else disconnectDesktopStartup = disconnect
    } catch {
      failDesktopStartup('desktop', 'frontend_startup_bridge_failed')
    }
  }

  if (isTauri) void initializeDesktop()
  else {
    disconnectServerStartup = connectServerStartup(
      (state) => {
        if (disposed) return
        serverStartup = state
        if (state.status === 'ready') void initializeApplication(false)
      },
      () => {
        if (!disposed) serverConnectionError = true
      },
    )
  }

  return () => {
    disposed = true
    authReady = false
    disconnectDesktopStartup?.()
    disconnectServerStartup?.()
  }
}
</script>

<!-- beforeunload can still be cancelled by the user. Live chunks are already checkpointed locally. -->
<svelte:window onpagehide={() => void chats.stopAll()} />

<ModeWatcher defaultMode="system" modeStorageKey="stravia-theme" disableHeadScriptInjection synchronousModeChanges />

{#if matchedPublicRoute}
  <QueryClientProvider client={queryClient}>
    <Tooltip.Provider>
      <Toaster
        toastOptions={{
          class: 'pointer-events-none',
          classes: { actionButton: 'pointer-events-auto', cancelButton: 'pointer-events-auto' },
        }} />
      {#key publicRoute}
        {#await publicModule then mod}
          {#if mod && matchedPublicRoute}<mod.default params={matchedPublicRoute.params} />{/if}
        {:catch error}
          {@const summary = m.error_reason_module_load()}
          <RoutePage variant="standalone" class="h-svh overflow-y-auto">
            <p class="text-sm text-destructive" role="alert">{summary}</p>
            <TechnicalDetails {summary} detail={backendErrorDetail(error)} />
          </RoutePage>
        {/await}
      {/key}
    </Tooltip.Provider>
  </QueryClientProvider>
{:else if isTauri && (!authReady || desktopStartup.status !== 'ready')}
  <DesktopStartup state={desktopSurfaceState} />
  {#if desktopStartup.status === 'starting' && desktopStartup.stage === 'data_directory' && extensions.desktopFirstRunGate}
    <extensions.desktopFirstRunGate />
  {/if}
{:else if !isTauri && (!authReady || serverStartup.status !== 'ready' || serverConnectionError)}
  <ServerStartup
    state={serverSurfaceState}
    connectionError={serverConnectionError}
    authenticationError={serverAuthenticationError} />
{:else}
  <QueryClientProvider client={queryClient}>
    <Tooltip.Provider>
      <Toaster
        toastOptions={{
          class: 'pointer-events-none',
          classes: { actionButton: 'pointer-events-auto', cancelButton: 'pointer-events-auto' },
        }} />
      {#if authReady && !isTauri && page.route.id === '/login'}
        <div class="min-h-dvh w-full">{@render children()}</div>
      {:else if authReady}
        <ModelChangesSheet bind:this={modelChanges} />
        <ProductUpdateOverlay />
        {#if isTauri}<DesktopCliApproval />{/if}
        <AppShell>
          {#if isTauri}
            <DesktopStartupNotices state={desktopStartup} />
          {/if}
          {#if connectSetup.draft && isSetupResource}
            <div class="mb-6 flex flex-wrap items-center justify-between gap-3 border-b pb-4">
              <p class="text-sm text-muted-foreground">{m.connect_continue_setup_description()}</p>
              <Button
                href={resolve(projectPath(connectSetup.draft.projectId, 'connect'))}
                variant="outline"
                onclick={() => {
                  void queryClient.invalidateQueries({
                    queryKey: ['project-effective-config', connectSetup.draft?.projectId],
                  })
                }}>
                {m.connect_continue_setup()}
              </Button>
            </div>
          {/if}
          {@render children()}
        </AppShell>
      {/if}
    </Tooltip.Provider>
  </QueryClientProvider>
{/if}
