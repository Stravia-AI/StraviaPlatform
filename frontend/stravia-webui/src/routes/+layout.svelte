<script lang="ts">
import RoutePage from '#lib/components/route-page.svelte'
import { browser } from '$app/env'
import { afterNavigate } from '$app/navigation'
import { resolve } from '$app/paths'
import { page } from '$app/state'
import { QueryClient, QueryClientProvider } from '@tanstack/svelte-query'
import { mode, ModeWatcher } from 'mode-watcher'
import { appearance } from '#lib/appearance.svelte.js'
import { personalSettings } from '#lib/personal-settings.svelte.js'
import { onMount, untrack } from 'svelte'
import type { Component, Snippet } from 'svelte'
import '../app.css'
import AppShell from '#lib/components/app-shell.svelte'
import { ensureBuildExtensionsRegistered } from '#lib/extensions/index.js'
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
import { setConnectSetup } from '#lib/connect-setup.js'
import { ConsoleChats, setConsoleChats } from '#lib/console-chat.svelte.js'
import type { ConnectSetup } from '#lib/connect-setup.js'

import { connectDesktopStartup, desktopFrontendFailure, initialDesktopStartupState } from '#lib/desktop-startup.js'

import type { DesktopStartupState } from '#lib/desktop-startup.js'
import { experimentalFeatures } from '#lib/experimental-features.svelte.js'
import { localeState } from '#lib/localization.svelte.js'
import * as m from '#lib/paraglide/messages.js'
import { admin, adminIdentityQuery, isTauri } from '#lib/admin-client.js'
import { getAuthState, restoreAuthentication } from '#lib/auth.js'
import { ProviderAllowanceRead } from '#lib/provider-allowance-read.svelte.js'

import {
  createDesktopUpdateBridge,
  ProductUpdateCoordinator,
  setProductUpdateCoordinator,
} from '#lib/product-update.svelte.js'

let { children }: { children: Snippet } = $props()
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
const matchedPublicRoute = $derived(extensions.matchPublicRoute(page.url.pathname))
const isPublicExtensionRoute = $derived(matchedPublicRoute !== null)
const isPublicAuthRoute = $derived(page.url.pathname === '/login' || page.url.pathname === '/setup')
// eslint-disable-next-line @typescript-eslint/no-explicit-any
let loadedPublicRoute = $state<{ id: string; component: Component<any> } | null>(null)
let publicRouteError = $state<unknown>(null)

$effect(() => {
  const current = matchedPublicRoute
  if (!current) {
    loadedPublicRoute = null
    publicRouteError = null
    return
  }
  const route = current.route
  if (untrack(() => loadedPublicRoute?.id === route.id)) {
    publicRouteError = null
    return
  }
  let cancelled = false
  loadedPublicRoute = null
  publicRouteError = null
  void route
    .load()
    .then((mod) => {
      if (cancelled) return
      loadedPublicRoute = { id: route.id, component: mod.default }
    })
    .catch((error: unknown) => {
      if (cancelled) return
      publicRouteError = error
    })
  return () => {
    cancelled = true
  }
})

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

ProviderAllowanceRead.provide(queryClient, { providers: admin.providers.list, ...admin.allowances })

const updates = new ProductUpdateCoordinator(admin.updates, browser && isTauri ? createDesktopUpdateBridge() : null)

setProductUpdateCoordinator(updates)

$effect(() => {
  if (updatesReady) return personalSettings.connect()
})

// 登录页与初始化页不会触发更新查询；登录后通过 SPA 跳转离开公开鉴权页时再加载本地状态并触发自动检查。
$effect(() => {
  if (!updatesReady) return

  let active = true
  let disconnect: (() => void) | undefined

  void (async () => {
    try {
      await updates.load()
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
    disconnect?.()
  }
})

// The WDIO plugin installs a desktop automation bridge as a module side effect, so desktop-e2e must load it before startup/auth work.
const desktopE2eBridge =
  browser && isTauri && import.meta.env.MODE === 'desktop-e2e' ? import('@wdio/tauri-plugin') : Promise.resolve()

if (browser) {
  appearance.restore()
  document.documentElement.style.removeProperty('background-color')
  localeState.restore()
  experimentalFeatures.restore()
}

// 首次挂载只记录表面色。保留 ModeWatcher 对文字和控件的即时换色，仅让壳层底色补间。
let previousPaint: { mode: string; palette: string; paper: string; sidebar: string } | undefined
$effect(() => {
  const scheme = mode.current
  if (!scheme) return
  const root = document.documentElement
  const style = getComputedStyle(root)
  const next = {
    mode: scheme,
    palette: appearance.palette,
    paper: style.getPropertyValue('--background').trim(),
    sidebar: style.getPropertyValue('--sidebar').trim(),
  }
  document.querySelector('meta[name="theme-color"]')?.setAttribute('content', next.paper)
  const previous = previousPaint
  previousPaint = next
  if (!previous || (previous.mode === scheme && previous.palette === next.palette)) return
  if (matchMedia('(prefers-reduced-motion: reduce)').matches) return

  const animations: Animation[] = []
  const sameMode = previous.mode === scheme
  function blend(selector: string, before: string, after: string) {
    // 跨明暗从接近新纸面的亮度开始，避免经过灰底灰字。末帧自动回到当前 CSS 表面。
    const from = sameMode ? before : `color-mix(in oklab, ${after}, ${before} 7%)`
    for (const surface of document.querySelectorAll(selector)) {
      animations.push(surface.animate([{ backgroundColor: from, offset: 0 }], { duration: 170, easing: 'ease-out' }))
    }
  }
  if (root.dataset.background === 'none') blend('.shell-wallpaper', previous.paper, next.paper)
  if (!root.classList.contains('window-material')) {
    blend('.shell-titlebar, [data-slot="sidebar-inner"]', previous.sidebar, next.sidebar)
  }
  return () => {
    for (const animation of animations) animation.cancel()
  }
})

onMount(() => {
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
    if (extensions.matchPublicRoute(window.location.pathname)) {
      return false
    }
    try {
      const state = await restoreAuthentication(await getAuthState())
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
          window.location.replace('/login')
          return false
        }
      }

      if (
        (state.mode === 'desktop' ||
          ((state.mode === 'server' || state.mode === 'unavailable') && state.authenticated)) &&
        (authenticationPage || setupPage)
      ) {
        window.location.replace('/')

        return false
      }
      if (state.authenticated) await personalSettings.refresh()
    } catch (cause) {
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

  if (extensions.matchPublicRoute(window.location.pathname)) {
    return () => {
      disposed = true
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
    disconnectDesktopStartup?.()
    disconnectServerStartup?.()
  }
})
</script>

<svelte:window onpagehide={() => void chats.stopAll()} onbeforeunload={() => void chats.stopAll()} />

<ModeWatcher defaultMode="system" modeStorageKey="stravia-theme" disableHeadScriptInjection synchronousModeChanges />

{#if matchedPublicRoute}
  <QueryClientProvider client={queryClient}>
    <Tooltip.Provider>
      <Toaster
        toastOptions={{
          class: 'pointer-events-none',
          classes: { actionButton: 'pointer-events-auto', cancelButton: 'pointer-events-auto' },
        }} />
      {#if publicRouteError}
        <RoutePage variant="standalone" class="h-svh overflow-y-auto">
          <p class="text-sm text-destructive">
            {publicRouteError instanceof Error ? publicRouteError.message : m.workers_detail_load_failed()}
          </p>
        </RoutePage>
      {:else if loadedPublicRoute && loadedPublicRoute.id === matchedPublicRoute.route.id}
        {@const PublicRouteComponent = loadedPublicRoute.component}
        <PublicRouteComponent params={matchedPublicRoute.params} />
      {/if}
    </Tooltip.Provider>
  </QueryClientProvider>
{:else if isTauri && (!authReady || desktopStartup.status !== 'ready')}
  <DesktopStartup state={desktopSurfaceState} />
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
      {#if authReady}
        <ModelChangesSheet bind:this={modelChanges} />
        <ProductUpdateOverlay />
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
