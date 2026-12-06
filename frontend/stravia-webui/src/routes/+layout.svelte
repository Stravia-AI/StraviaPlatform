<script lang="ts">
import { browser } from '$app/env'
import { afterNavigate } from '$app/navigation'
import { resolve } from '$app/paths'
import { page } from '$app/state'
import { QueryClient, QueryClientProvider } from '@tanstack/svelte-query'
import { ModeWatcher } from 'mode-watcher'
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
import { setConnectSetup } from '#lib/connect-setup.js'
import { createConsoleChat, setConsoleChat } from '#lib/console-chat.svelte.js'
import { apiKeyExpiryTime } from '#lib/connect.js'
import type { ConnectSetup } from '#lib/connect-setup.js'

import { connectDesktopStartup, desktopFrontendFailure, initialDesktopStartupState } from '#lib/desktop-startup.js'

import type { DesktopStartupState } from '#lib/desktop-startup.js'
import { experimentalFeatures } from '#lib/experimental-features.svelte.js'
import { localeState } from '#lib/localization.svelte.js'
import * as m from '#lib/paraglide/messages.js'
import { admin, isTauri } from '#lib/admin-client.js'
import { getAuthState, restoreAuthentication } from '#lib/auth.js'

import {
  createDesktopUpdateBridge,
  ProductUpdateCoordinator,
  setProductUpdateCoordinator,
} from '#lib/product-update.svelte.js'

let { children }: { children: Snippet } = $props()
const connectSetup = $state<ConnectSetup>({ draft: undefined, createKey: false })
setConnectSetup(connectSetup)
const chat = createConsoleChat()
setConsoleChat(chat)
let modelChanges = $state<ModelChanges>()
setModelChanges({
  show: (providerId) => modelChanges?.show(providerId),
  reveal: (recordId) => modelChanges?.reveal(recordId),
})
const isSetupResource = $derived(/^\/(providers|models|api-keys|web-search)(\/|$)/.test(page.url.pathname))

afterNavigate(({ from, shallow, type }) => {
  if (shallow && type === 'goto') return

  if (!isSetupResource && page.url.pathname !== resolve('connect')) {
    connectSetup.draft = undefined
    connectSetup.createKey = false
  }

  if (
    authReady &&
    page.url.pathname !== '/login' &&
    page.url.pathname !== '/setup' &&
    from &&
    /^\/(login|providers|models|api-keys)(\/|$)/.test(from.url.pathname)
  ) {
    void chat.start().then(() => chat.refreshCatalog())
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

$effect(() => {
  if (authReady && !isPublicAuthRoute && !isPublicExtensionRoute) void chat.start()
})
$effect(() => {
  if (!browser || !authReady) return
  const expiry = Math.min(...chat.snapshot.keyCandidates.map((key) => apiKeyExpiryTime(key.expires_at)))
  if (!Number.isFinite(expiry)) return
  // 在已知有效期边界重新派生，不轮询目录；远期 Key 遵守浏览器定时器上限。
  const timer = window.setTimeout(
    () => chat.refreshEligibility(),
    Math.min(Math.max(0, expiry - Date.now()), 2_147_483_647),
  )
  return () => window.clearTimeout(timer)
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

const updates = new ProductUpdateCoordinator(admin.updates, browser && isTauri ? createDesktopUpdateBridge() : null)

setProductUpdateCoordinator(updates)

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
  localeState.restore()
  experimentalFeatures.restore()
}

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

<svelte:window onpagehide={() => void chat.stopAll()} onbeforeunload={() => void chat.stopAll()} />

<ModeWatcher defaultMode="system" modeStorageKey="stravia-theme" />

{#if matchedPublicRoute}
  <QueryClientProvider client={queryClient}>
    <Tooltip.Provider>
      <Toaster
        toastOptions={{
          class: 'pointer-events-none',
          classes: { actionButton: 'pointer-events-auto', cancelButton: 'pointer-events-auto' },
        }} />
      {#if publicRouteError}
        <div class="grid min-h-[100svh] place-items-center p-6">
          <p class="text-sm text-destructive">
            {publicRouteError instanceof Error ? publicRouteError.message : m.workers_detail_load_failed()}
          </p>
        </div>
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
                href={resolve('connect')}
                variant="outline"
                onclick={() => {
                  void queryClient.invalidateQueries({ queryKey: ['models'] })
                  void queryClient.invalidateQueries({ queryKey: ['api-keys'] })
                  void queryClient.invalidateQueries({ queryKey: ['web-search-config'] })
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
