<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'
import { goto, onNavigate } from '$app/navigation'
import { page } from '$app/state'
import { createQuery, skipToken } from '@tanstack/svelte-query'
import ArrowLeftIcon from '@lucide/svelte/icons/arrow-left'
import BlocksIcon from '@lucide/svelte/icons/blocks'
import ChartNoAxesCombinedIcon from '@lucide/svelte/icons/chart-no-axes-combined'
import CogIcon from '@lucide/svelte/icons/cog'
import CpuIcon from '@lucide/svelte/icons/cpu'
import FolderKanbanIcon from '@lucide/svelte/icons/folder-kanban'
import GaugeIcon from '@lucide/svelte/icons/gauge'
import KeyRoundIcon from '@lucide/svelte/icons/key-round'
import MessageSquareIcon from '@lucide/svelte/icons/message-square'
import ListTreeIcon from '@lucide/svelte/icons/list-tree'
import PanelLeftIcon from '@lucide/svelte/icons/panel-left'
import PackageOpenIcon from '@lucide/svelte/icons/package-open'
import PlugZapIcon from '@lucide/svelte/icons/plug-zap'
import ScrollTextIcon from '@lucide/svelte/icons/scroll-text'
import UserRoundIcon from '@lucide/svelte/icons/user-round'
import SignOutIcon from '@lucide/svelte/icons/log-out'
import { userPrefersMode } from 'mode-watcher'
import { onMount, tick, untrack } from 'svelte'
import type { Snippet } from 'svelte'
import { toast } from 'svelte-sonner'
import { admin, capabilitiesQueryOptions, isTauri } from '#lib/admin-client.js'
import { logout } from '#lib/auth.js'
import { getConsoleChats } from '#lib/console-chat.svelte.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import type { ExperimentalFeatureId } from '#lib/experimental-features.js'
import { experimentalFeatures } from '#lib/experimental-features.svelte.js'
import { ensureBuildExtensionsRegistered, type ExtensionNavSection } from '#lib/extensions/index.js'
import { createWindowChrome } from '#lib/window-chrome.js'
import { projectPath, projectRoute, workspaceProject } from '#lib/project-workspace.js'
import { rememberProject } from '#lib/project-selection.js'
import { featureTemplates } from '#lib/feature-templates.js'
import { adminPath, projectReturn } from '#lib/admin-workspace.js'
import { bookmarkDestination } from '#lib/workspace-bookmarks.js'
import { projectNavigation } from '#lib/project-navigation.js'
import ProjectSwitcher from '#lib/components/project-switcher.svelte'
import ProjectLaunch from '#lib/components/project-launch.svelte'
import ProjectScope from '#lib/components/project-scope.svelte'
import BrandMark from '#lib/components/brand-mark.svelte'
import BrandWordmark from '#lib/components/brand-wordmark.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import WindowControls from '#lib/components/window-controls.svelte'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Sidebar from '#lib/components/ui/sidebar/index.js'
import * as Breadcrumb from '#lib/components/ui/breadcrumb/index.js'

let { children }: { children: Snippet } = $props()
const chats = getConsoleChats()
const shellMode = $derived(
  page.url.pathname === '/login' ||
    page.url.pathname === '/setup' ||
    page.error != null ||
    page.route.id === '/[...path]'
    ? ('titlebar-only' as const)
    : ('navigation' as const),
)
const SIDEBAR_STORAGE_KEY = 'stravia-sidebar-state'
const windowChrome = createWindowChrome()
const windowMaterial = windowChrome.material
const translucentChrome = windowMaterial !== 'opaque'
let navigationOpen = $state(false)
let navigationPanel = $state<HTMLElement | null>(null)
let navigationTrigger = $state<HTMLButtonElement | null>(null)
let isDesktopNavigation = $state(false)
let sidebarCollapsed = $state(false)
let conversationGroupHovered = $state(false)
let conversationGroupFocused = $state(false)
let isWindowMaximized = $state(false)
let isWindowFullscreen = $state(false)
const showWindowFrame = $derived(
  windowChrome.controls === 'custom' && windowMaterial === 'opaque' && !isWindowMaximized,
)
const showNativeTrafficLights = $derived(windowChrome.controls === 'native' && !isWindowFullscreen)
let signedOut = $state(false)
const hasNavigation = $derived(!signedOut && shellMode === 'navigation')

const statusQuery = createQuery(() => ({
  queryKey: ['gateway-status'],
  queryFn: admin.settings.status,
  enabled: hasNavigation,
  refetchInterval: 10_000,
}))

const marketplaceQuery = createQuery(() => ({
  queryKey: ['plugin-marketplace'],
  queryFn: admin.pluginMarketplace.get,
  enabled: hasNavigation,
  refetchInterval: 60_000,
}))
const marketplaceUpdateCount = $derived(marketplaceQuery.data?.update_count ?? 0)

// 版本能力决定哪些扩展入口出现；社区版构建不注册任何扩展模块，导航与今天完全一致。
const extensions = ensureBuildExtensionsRegistered()
const capabilitiesQuery = createQuery(() => ({ ...capabilitiesQueryOptions(), enabled: hasNavigation }))
const capabilities = $derived(capabilitiesQuery.data?.capabilities ?? [])
const shellTopSlots = $derived.by(() =>
  extensions
    .activeSlots(capabilities, 'shell:top')
    .map((contribution) => ({
      id: contribution.id,
      title: contribution.title?.().trim() || null,
      description: contribution.description?.().trim() || null,
      href: contribution.href,
    }))
    .filter((contribution) => contribution.title !== null || contribution.description !== null),
)

const gatewayRunning = $derived(statusQuery.data?.status === 'running')

const gatewayTone = $derived(
  gatewayRunning ? ('healthy' as const) : statusQuery.isError ? ('error' as const) : ('neutral' as const),
)

const inAdmin = $derived(page.url.pathname === '/admin' || page.url.pathname.startsWith('/admin/'))
const currentPath = $derived(inAdmin ? page.url.pathname.slice('/admin'.length) : page.url.pathname)

// Persist only on this history entry: reload/back restore their own origin, a fresh deep link has none.
const returnTask = $derived(page.state.projectReturn)
onNavigate(({ type, to }) => {
  if (!to || type === 'popstate') return
  const source = projectReturn(page.shallow?.url ?? page.url, returnTask)
  const { pathname, search, hash } = to.url
  if (!source || !(pathname === '/admin' || pathname.startsWith('/admin/'))) return
  return () => {
    if (page.state.projectReturn === source) return
    void goto(resolve(pathname + search + hash), {
      replace: true,
      reset: false,
      shallow: true,
      state: { ...page.state, projectReturn: source },
      persistState: true,
    })
  }
})

function workspaceHref(href: string): string {
  return adminPath(href.slice(1))
}
const route = $derived(hasNavigation ? projectRoute(page.route.id, page.params.id) : null)
const managedId = $derived(page.route.id === '/admin/projects/[id]' ? page.params.id : undefined)
const projectId = $derived(route?.id ?? managedId)
const projectQuery = createQuery(() => {
  const id = projectId
  return { queryKey: ['project', id], queryFn: id ? () => admin.projects.get(id) : skipToken, staleTime: 0 }
})
const project = $derived(
  projectQuery.isError
    ? undefined
    : workspaceProject(managedId ? { id: managedId, task: '' } : route, projectQuery.data),
)
const conversationRouteActive = $derived(route?.task === 'chat')
const chat = $derived.by(() => {
  const id = route && project?.id
  return id ? untrack(() => chats.forProject(id)) : null
})
const recentConversationsId = $props.id()
const showRecentConversations = $derived(
  !isDesktopNavigation ||
    (!sidebarCollapsed && (conversationRouteActive || conversationGroupHovered || conversationGroupFocused)),
)
const RECENT_CONVERSATION_LIMIT = 3
const recentConversations = $derived(chat?.snapshot.conversations.slice(0, RECENT_CONVERSATION_LIMIT) ?? [])
$effect(() => {
  if (chat && showRecentConversations && !conversationRouteActive) void chat.start()
})

// 对话区只高亮当前可见的最具体一项；子项被折叠隐藏或当前对话不在最近列表时，回退到父项。
const activeConversationId = $derived.by(() => {
  if (!conversationRouteActive || !showRecentConversations || page.url.searchParams.get('view') === 'history')
    return null

  const id = page.url.searchParams.get('conversation')

  return recentConversations.some((conversation) => conversation.id === id) ? id : null
})

const allConversationsActive = $derived(
  conversationRouteActive && showRecentConversations && page.url.searchParams.get('view') === 'history',
)
const chatNavigationActive = $derived(conversationRouteActive && !activeConversationId && !allConversationsActive)
const breadcrumbProviderId = $derived(page.route.id === '/providers/[id]' ? (page.params.id ?? '') : '')
const breadcrumbWorkerId = $derived(page.route.id === '/workers/[id]' ? (page.params.id ?? '') : '')

const navigationTriggerLabel = $derived(
  isDesktopNavigation
    ? sidebarCollapsed
      ? m.app_shell_expand_navigation()
      : m.app_shell_collapse_navigation()
    : m.app_shell_open_navigation(),
)

$effect(() => {
  const themePreference = userPrefersMode.current

  windowChrome.syncTheme(themePreference === 'system' ? null : themePreference)
})

interface NavigationItem {
  href: string
  label: () => string
  icon: typeof CogIcon
  beta?: boolean
  experimentalFeature?: ExperimentalFeatureId
  /** 扩展入口提供的短标记；内置入口不使用。 */
  badge?: () => string
}

interface NavigationGroup {
  section?: ExtensionNavSection
  label: () => string
  items: NavigationItem[]
}

const builtInNavigationGroups = $derived<NavigationGroup[]>([
  {
    label: m.app_shell_nav_resources,
    items: [
      { href: '/projects', label: m.app_shell_nav_projects, icon: FolderKanbanIcon },
      { href: '/api-keys', label: m.app_shell_nav_api_keys, icon: KeyRoundIcon },
    ],
  },
  {
    section: 'setup',
    label: m.app_shell_nav_infrastructure,
    items: [
      { href: '/providers', label: m.app_shell_nav_model_services, icon: PlugZapIcon },
      { href: '/workers', label: m.app_shell_nav_workers, icon: CpuIcon, experimentalFeature: 'workers' },
      { href: '/models', label: m.app_shell_nav_models, icon: ListTreeIcon },
    ],
  },

  {
    section: 'advanced',
    label: m.app_shell_nav_platform,
    items: [
      { href: '/features', label: m.feature_defaults_title, icon: BlocksIcon },
      { href: '/vendor-plugins', label: m.app_shell_nav_vendor_plugins, icon: PackageOpenIcon },
    ],
  },

  {
    section: 'monitor',
    label: m.app_shell_nav_observability,
    items: [
      { href: '/logs', label: m.app_shell_nav_request_history, icon: ScrollTextIcon },
      { href: '/stats', label: m.app_shell_nav_usage, icon: ChartNoAxesCombinedIcon },
    ],
  },

  {
    section: 'system',
    label: m.app_shell_nav_system,
    items: [{ href: '/settings', label: m.app_shell_nav_settings, icon: CogIcon }],
  },
])

// 能力开启的扩展入口接在所属分组的内置项之后，侧栏与 breadcrumb 共用同一份导航。
const navigationGroups = $derived(
  builtInNavigationGroups.map((group) => ({
    ...group,
    items: [
      ...group.items.filter(
        (item) => !item.experimentalFeature || experimentalFeatures.isEnabled(item.experimentalFeature),
      ),
      ...(group.section ? extensions.activeNavItems(capabilities, group.section) : []).map(
        ({ href, label, badge }): NavigationItem => ({ href, label, badge, icon: BlocksIcon }),
      ),
    ],
  })),
)

type BreadcrumbItem = { label: string; href?: string }

const breadcrumbProvidersQuery = createQuery(() => ({
  queryKey: ['providers'],
  queryFn: admin.providers.list,
  enabled: Boolean(breadcrumbProviderId),
}))
const breadcrumbWorkersQuery = createQuery(() => ({
  queryKey: ['workers'],
  queryFn: admin.workers.list,
  enabled: Boolean(breadcrumbWorkerId) && experimentalFeatures.isEnabled('workers'),
}))
const visitedId = $derived(route && !projectQuery.isFetching ? project?.id : undefined)
$effect(() => {
  if (visitedId) rememberProject(visitedId)
})

$effect(() => {
  const error = projectQuery.error
  if (!route || !error || projectQuery.isFetching) return
  // Desktop exposes the Core error directly; HTTP also carries a response status.
  if (error.message === 'project not found' || ('status' in error && (error.status === 403 || error.status === 404))) {
    void goto(resolve('/projects?unavailable'), { replace: true })
  }
})

const projectTabs = $derived(extensions.activeProjectDetailTabs(capabilities))
const projectNav = $derived(
  route && project
    ? projectNavigation(route, page.params.feature ? null : page.url.searchParams.get('view'), projectTabs)
    : null,
)
const bookmark = $derived(bookmarkDestination(page.url, route, capabilitiesQuery.data ? projectTabs : undefined))
$effect(() => {
  if (bookmark) void goto(resolve(bookmark), { replace: true })
})
const activeTemplate = $derived(inAdmin ? featureTemplates.find((item) => item.href === currentPath) : undefined)
const breadcrumbItems = $derived.by((): BreadcrumbItem[] => {
  const items = taskBreadcrumbs()
  if (!inAdmin) return items
  const label = m.app_shell_nav_admin()
  return items.length ? [{ label, href: adminPath() }, ...items] : [{ label }]
})

function taskBreadcrumbs(): BreadcrumbItem[] {
  if (route) {
    const active = projectNav?.active
    const label = project?.name.trim() || route.id
    return active ? [{ label, href: projectPath(route.id) }, { label: active.label() }] : [{ label }]
  }
  if (activeTemplate)
    return [{ label: m.feature_defaults_title(), href: adminPath('features') }, { label: activeTemplate.label() }]
  if (!inAdmin && currentPath === '/projects') return [{ label: m.projects_all() }]
  if (currentPath === '/account') return [{ label: m.account_personal_settings() }]
  if (currentPath === '/conversations') return [{ label: m.console_chat_legacy() }]

  const navigationItem = findNavigationItem(currentPath)

  if (currentPath.startsWith('/ext/')) {
    const matchedExtension = extensions.matchRoute(capabilities, currentPath.slice('/ext'.length))
    if (navigationItem) {
      const parent = { label: navigationItem.label() }
      const itemPath = navigationHrefPath(navigationItem.href)
      if (currentPath === itemPath) return [parent]
      const leafLabel = matchedExtension?.route.breadcrumbLabel?.()
      return leafLabel ? [{ ...parent, href: workspaceHref(navigationItem.href) }, { label: leafLabel }] : [parent]
    }
    const leafLabel = matchedExtension?.route.breadcrumbLabel?.()
    return leafLabel ? [{ label: leafLabel }] : []
  }

  if (!navigationItem) return []

  const parent = { label: navigationItem.label() }

  if (currentPath === navigationHrefPath(navigationItem.href)) return [parent]

  if (managedId) return [{ ...parent, href: adminPath('projects') }, { label: project?.name.trim() || managedId }]
  if (currentPath === '/providers/allowances') {
    return [{ ...parent, href: adminPath('providers') }, { label: m.allowances_title() }]
  }
  if (breadcrumbProviderId) {
    const providerName =
      breadcrumbProvidersQuery.data?.find((provider) => provider.id === breadcrumbProviderId)?.name ??
      m.common_model_service_details()
    return [{ ...parent, href: workspaceHref(navigationItem.href) }, { label: providerName }]
  }
  if (breadcrumbWorkerId) {
    const matchedWorker = breadcrumbWorkersQuery.data?.find((worker) => worker.id === breadcrumbWorkerId)
    const workerName = matchedWorker?.name.trim() || matchedWorker?.id || m.workers_detail_title()
    return [{ ...parent, href: workspaceHref(navigationItem.href) }, { label: workerName }]
  }
  if (page.route.id === '/models/[id]') {
    return [{ ...parent, href: workspaceHref(navigationItem.href) }, { label: m.common_edit() }]
  }
  if (page.route.id === '/api-keys/[id]') {
    return [{ ...parent, href: workspaceHref(navigationItem.href) }, { label: m.common_edit() }]
  }
  if (page.route.id === '/models/new') {
    return [{ ...parent, href: workspaceHref(navigationItem.href) }, { label: m.app_shell_create() }]
  }

  return [parent]
}

function navigationHrefPath(href: string): string {
  return href.split(/[?#]/, 1)[0] ?? href
}

function findNavigationItem(pathname: string): NavigationItem | undefined {
  for (const group of navigationGroups) {
    for (const item of group.items) {
      const itemPath = navigationHrefPath(item.href)
      if (pathname === itemPath || pathname.startsWith(`${itemPath}/`)) {
        return item
      }
    }
  }
  return undefined
}

function gatewayLabel(compact: boolean): string {
  if (gatewayRunning) return compact ? m.app_shell_running() : m.common_stravia_running()
  return compact ? m.common_unavailable() : m.app_shell_stravia_unavailable()
}

function isCurrent(href: string): boolean {
  if (activeTemplate && href === '/features') return true
  const itemPath = navigationHrefPath(href)
  return itemPath === '/' ? currentPath === '/' : currentPath === itemPath || currentPath.startsWith(`${itemPath}/`)
}

async function signOut(): Promise<void> {
  try {
    await logout()
    // Unmount the workspace before leaving: even a delayed login page must not show the old session.
    signedOut = true
    await tick()
    window.location.replace(resolve('/login'))
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  }
}

function setSidebarCollapsed(collapsed: boolean): void {
  sidebarCollapsed = collapsed
  localStorage.setItem(SIDEBAR_STORAGE_KEY, collapsed ? 'collapsed' : 'expanded')
}

function handleNavigationTrigger(): void {
  if (isDesktopNavigation) setSidebarCollapsed(!sidebarCollapsed)
  else navigationOpen = true
}

function handleGlobalKeydown(event: KeyboardEvent): void {
  if (
    !hasNavigation ||
    !isDesktopNavigation ||
    event.defaultPrevented ||
    event.altKey ||
    event.shiftKey ||
    (!event.ctrlKey && !event.metaKey) ||
    event.key.toLowerCase() !== 'b'
  ) {
    return
  }

  const target = event.target
  if (
    target instanceof Element &&
    target.closest("input,textarea,select,[contenteditable]:not([contenteditable='false']),[data-no-shortcut]")
  ) {
    return
  }

  event.preventDefault()
  setSidebarCollapsed(!sidebarCollapsed)
}

function focusNavigation(event: Event): void {
  event.preventDefault()
  queueMicrotask(() => navigationPanel?.querySelector<HTMLElement>('nav button, nav a')?.focus())
}

function restoreNavigationFocus(event: Event): void {
  event.preventDefault()
  navigationTrigger?.focus()
}

onMount(() => {
  const media = window.matchMedia('(min-width: 768px)')
  const syncNavigationMode = () => {
    isDesktopNavigation = media.matches

    if (media.matches) navigationOpen = false
  }

  syncNavigationMode()
  media.addEventListener('change', syncNavigationMode)
  sidebarCollapsed = localStorage.getItem(SIDEBAR_STORAGE_KEY) === 'collapsed'

  let releaseWindowMaterial: (() => void) | undefined
  if (translucentChrome) {
    const root = document.documentElement
    const owners = Number.parseInt(root.dataset.windowMaterialOwners ?? '0', 10) || 0
    root.dataset.windowMaterialOwners = String(owners + 1)
    root.dataset.windowMaterial = windowMaterial
    root.classList.add('window-material')
    releaseWindowMaterial = () => {
      const remaining = Math.max(0, (Number.parseInt(root.dataset.windowMaterialOwners ?? '1', 10) || 1) - 1)
      if (remaining === 0) {
        delete root.dataset.windowMaterialOwners
        delete root.dataset.windowMaterial
        root.classList.remove('window-material')
      } else {
        root.dataset.windowMaterialOwners = String(remaining)
      }
    }
  }

  let disposed = false
  let stopWindowObservation: (() => void) | undefined
  if (windowChrome.controls === 'custom') {
    void windowChrome
      .observeMaximized((maximized) => (isWindowMaximized = maximized))
      .then((stop) => {
        if (disposed) stop()
        else stopWindowObservation = stop
      })
  } else if (windowChrome.controls === 'native') {
    void windowChrome
      .observeFullscreen((fullscreen) => (isWindowFullscreen = fullscreen))
      .then((stop) => {
        if (disposed) stop()
        else stopWindowObservation = stop
      })
  }

  return () => {
    disposed = true
    media.removeEventListener('change', syncNavigationMode)
    releaseWindowMaterial?.()
    stopWindowObservation?.()
  }
})
</script>

<svelte:window onkeydown={handleGlobalKeydown} />

<svelte:head>
  {#if route && !project}<title>{m.common_loading()} · Stravia</title>{/if}
</svelte:head>

{#snippet projectMenu()}
  {#if projectId}
    <Sidebar.Group>
      <Sidebar.Menu>
        <Sidebar.MenuItem>
          <ProjectSwitcher
            id={projectId}
            name={project?.name.trim() || projectId}
            active={projectNav?.active}
            mobile={!isDesktopNavigation}
            onselect={() => (navigationOpen = false)} />
        </Sidebar.MenuItem>
      </Sidebar.Menu>
    </Sidebar.Group>
  {/if}
  {#if projectNav}
    {#each projectNav.groups as group (group.label)}
      <Sidebar.Group>
        {#if group.label}<Sidebar.GroupLabel>{group.label()}</Sidebar.GroupLabel>{/if}
        <Sidebar.Menu class="gap-1">
          {#each group.items as item (item.href)}
            {@const current = projectNav.active === item}
            {@const badge = project && item.badge?.(project)}
            {#if item.task === 'chat'}{@render conversationMenu(item.href)}{:else}
              <Sidebar.MenuItem>
                <Sidebar.MenuButton isActive={current} tooltipContent={item.label()}>
                  {#snippet child({ props })}
                    <a
                      {...props}
                      href={resolve(item.href)}
                      aria-label={item.label()}
                      aria-current={current ? 'page' : undefined}
                      data-sveltekit-reset={!isDesktopNavigation ? false : undefined}
                      onclick={() => (navigationOpen = false)}>
                      <item.icon />
                      <span>{item.label()}</span>
                    </a>
                  {/snippet}
                </Sidebar.MenuButton>
                {#if badge != null}<Sidebar.MenuBadge>
                    <Badge variant="secondary">{badge}</Badge>
                  </Sidebar.MenuBadge>{/if}
              </Sidebar.MenuItem>{/if}
          {/each}
        </Sidebar.Menu>
      </Sidebar.Group>
    {/each}
  {/if}
{/snippet}

{#snippet navigation()}
  <Sidebar.Content
    class={sidebarCollapsed && isDesktopNavigation ? 'navigation-scrollbar-compact' : 'navigation-scrollbar'}>
    <nav class="flex min-h-full flex-col" aria-label={m.app_shell_primary_navigation()}>
      {#if route}
        {@render projectMenu()}
      {:else if inAdmin}
        {@render instanceMenu()}
      {:else}
        <Sidebar.Group>
          <Sidebar.Menu>
            {@render workspaceLink('/projects', m.projects_all(), FolderKanbanIcon, currentPath === '/projects')}
          </Sidebar.Menu>
        </Sidebar.Group>
      {/if}
      {#if !inAdmin}
        <Sidebar.Group>
          <Sidebar.Menu>
            {@render workspaceLink(
              '/conversations',
              m.console_chat_legacy(),
              MessageSquareIcon,
              currentPath === '/conversations',
            )}
          </Sidebar.Menu>
        </Sidebar.Group>
        <Sidebar.Group class="mt-auto">
          <Sidebar.Menu>
            {@render workspaceLink(adminPath(), m.app_shell_nav_admin(), GaugeIcon)}
          </Sidebar.Menu>
        </Sidebar.Group>
      {/if}
    </nav>
  </Sidebar.Content>
{/snippet}

{#snippet workspaceLink(href: string, label: string, Icon: typeof GaugeIcon, active = false)}
  <Sidebar.MenuItem>
    <Sidebar.MenuButton isActive={active} tooltipContent={label}>
      {#snippet child({ props })}
        <a
          {...props}
          href={resolve(href)}
          aria-label={label}
          aria-current={active ? 'page' : undefined}
          data-sveltekit-reset={!isDesktopNavigation ? false : undefined}
          onclick={() => (navigationOpen = false)}>
          <Icon /><span class="truncate">{label}</span>
        </a>
      {/snippet}
    </Sidebar.MenuButton>
  </Sidebar.MenuItem>
{/snippet}

{#snippet instanceMenu()}
  <Sidebar.Group>
    <Sidebar.Menu>
      {@render workspaceLink(
        returnTask ?? '/projects',
        returnTask ? m.app_shell_nav_return() : m.projects_all(),
        ArrowLeftIcon,
      )}
      {@render workspaceLink(adminPath(), m.app_shell_nav_admin(), GaugeIcon, currentPath === '')}
    </Sidebar.Menu>
  </Sidebar.Group>
  {@render resourceGroups()}
{/snippet}

{#snippet conversationMenu(href: string)}
  <Sidebar.MenuItem>
    <Sidebar.GroupContent
      role="group"
      aria-label={m.console_chat_chat()}
      onmouseenter={() => (conversationGroupHovered = true)}
      onmouseleave={() => (conversationGroupHovered = false)}
      onfocusin={() => (conversationGroupFocused = true)}
      onfocusout={(event: FocusEvent & { currentTarget: HTMLDivElement }) => {
        conversationGroupFocused =
          event.relatedTarget instanceof Node && event.currentTarget.contains(event.relatedTarget)
      }}>
      <Sidebar.MenuButton isActive={chatNavigationActive} tooltipContent={m.console_chat_chat()}>
        {#snippet child({ props })}
          <a
            {...props}
            href={resolve(href)}
            aria-label={m.console_chat_chat()}
            aria-expanded={isDesktopNavigation && !sidebarCollapsed ? showRecentConversations : undefined}
            aria-controls={isDesktopNavigation && !sidebarCollapsed ? recentConversationsId : undefined}
            aria-current={chatNavigationActive ? 'page' : undefined}
            onclick={() => (navigationOpen = false)}>
            <MessageSquareIcon />
            <span>{m.console_chat_chat()}</span>
          </a>
        {/snippet}
      </Sidebar.MenuButton>
      {#if showRecentConversations}
        <ul id={recentConversationsId} class="mt-1 flex flex-col gap-1 ps-3">
          {#each recentConversations as conversation (conversation.id)}
            <li>
              <a
                class={[
                  'flex min-w-0 items-center gap-2 rounded-md px-3 py-2 text-sm transition-[background-color,color] duration-[140ms]',
                  activeConversationId === conversation.id
                    ? 'bg-sidebar-accent font-medium text-sidebar-accent-foreground shadow-[inset_0_0_0_1px_var(--shell-nav-active-border)]'
                    : 'hover:bg-(--shell-nav-hover) hover:text-sidebar-foreground',
                ]}
                href={resolve(`${href}?conversation=${encodeURIComponent(conversation.id)}`)}
                aria-current={activeConversationId === conversation.id ? 'page' : undefined}
                onclick={() => (navigationOpen = false)}>
                <span class="min-w-0 flex-1 truncate">{conversation.title}</span>
                {#if chat?.snapshot.generations[conversation.id]}<span
                    role="status"
                    class="text-xs"
                    aria-label={m.console_chat_generating()}>
                    ●
                  </span>{/if}
              </a>
            </li>
          {/each}
          <li>
            <a
              href={resolve(href + '?view=history')}
              class={[
                'flex items-center rounded-md px-3 py-2 text-sm transition-[background-color,color] duration-[140ms]',
                allConversationsActive
                  ? 'bg-sidebar-accent font-medium text-sidebar-accent-foreground shadow-[inset_0_0_0_1px_var(--shell-nav-active-border)]'
                  : 'hover:bg-(--shell-nav-hover) hover:text-sidebar-foreground',
              ]}
              aria-current={allConversationsActive ? 'page' : undefined}
              onclick={() => (navigationOpen = false)}>
              {m.console_chat_view_more()}
            </a>
          </li>
        </ul>
      {/if}
    </Sidebar.GroupContent>
  </Sidebar.MenuItem>
{/snippet}

{#snippet resourceGroups()}
  {#each navigationGroups as group (group.label)}
    <Sidebar.Group>
      <Sidebar.GroupLabel class="pointer-events-none">{group.label()}</Sidebar.GroupLabel>
      <Sidebar.GroupContent>
        <Sidebar.Menu class="gap-1">
          {#each group.items as item (item.href)}
            {@const label = item.label()}
            {@const current = isCurrent(item.href)}
            <Sidebar.MenuItem>
              <Sidebar.MenuButton isActive={current} tooltipContent={label}>
                {#snippet child({ props })}
                  <a
                    {...props}
                    href={resolve(workspaceHref(item.href))}
                    aria-label={item.href === '/vendor-plugins' && marketplaceUpdateCount > 0
                      ? `${label} — ${m.settings_update_status_available()} (${marketplaceUpdateCount})`
                      : item.beta
                        ? `${label} ${m.common_beta()}`
                        : item.badge
                          ? `${label} ${item.badge()}`
                          : label}
                    data-sveltekit-reset={!isDesktopNavigation ? false : undefined}
                    data-sveltekit-keepfocus={!isDesktopNavigation}
                    aria-current={current ? 'page' : undefined}
                    onclick={() => {
                      navigationOpen = false
                    }}>
                    <item.icon />
                    <span>{label}</span>
                  </a>
                {/snippet}
              </Sidebar.MenuButton>
              {#if item.beta}
                <Sidebar.MenuBadge><Badge variant="secondary">{m.common_beta()}</Badge></Sidebar.MenuBadge>
              {:else if item.badge}
                <Sidebar.MenuBadge><Badge variant="secondary">{item.badge()}</Badge></Sidebar.MenuBadge>
              {:else if item.href === '/vendor-plugins' && marketplaceUpdateCount > 0}
                <Sidebar.MenuBadge aria-hidden="true">
                  <Badge variant="secondary">{marketplaceUpdateCount}</Badge>
                </Sidebar.MenuBadge>
              {/if}
            </Sidebar.MenuItem>
          {/each}
        </Sidebar.Menu>
      </Sidebar.GroupContent>
    </Sidebar.Group>
  {/each}
{/snippet}

<Sidebar.Provider
  bind:open={() => !sidebarCollapsed, (open) => setSidebarCollapsed(!open)}
  bind:openMobile={navigationOpen}
  isMobile={!isDesktopNavigation}
  style={`--sidebar-top: 2.5rem; --sidebar-surface: ${translucentChrome ? 'transparent' : 'var(--sidebar)'}`}
  class={[
    'shell-root relative flex h-svh min-h-0 flex-col overflow-hidden text-foreground',
    translucentChrome ? 'bg-transparent' : 'bg-background',
    showWindowFrame ? 'shell-window-frame' : '',
  ]}>
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <header
    class="relative z-40 flex h-10 shrink-0 select-none items-stretch bg-(--shell-chrome-bg)"
    onmousedown={(event) => windowChrome.startDrag(event)}
    ondblclick={(event) => windowChrome.toggleMaximize(event)}>
    <div
      class={[
        'flex min-w-0 items-center gap-1 px-1 transition-[width,padding] duration-200 ease-[cubic-bezier(0.2,0,0,1)]',
        hasNavigation ? (sidebarCollapsed ? (showNativeTrafficLights ? 'md:w-32' : 'md:w-12') : 'md:w-64') : 'w-auto',
        showNativeTrafficLights ? 'ps-20' : '',
      ]}>
      {#if !hasNavigation || !isDesktopNavigation || !sidebarCollapsed}
        <div class="flex min-w-0 items-center gap-2 pe-2" aria-label="Stravia 观策行">
          <BrandMark class="size-6" state="launch" />
          <BrandWordmark class="text-sm" />
        </div>
      {/if}
      {#if hasNavigation}
        <Button
          bind:ref={navigationTrigger}
          type="button"
          variant="ghost"
          class="relative me-2 ms-auto shrink-0 rounded-md p-1 text-sidebar-foreground hover:bg-(--shell-control-hover) hover:text-sidebar-foreground aria-expanded:bg-transparent aria-expanded:text-sidebar-foreground aria-expanded:hover:bg-(--shell-control-hover) aria-expanded:hover:text-sidebar-foreground"
          size="icon-sm"
          onclick={handleNavigationTrigger}
          aria-expanded={isDesktopNavigation ? !sidebarCollapsed : navigationOpen}
          aria-label={navigationTriggerLabel}
          title={navigationTriggerLabel}>
          <PanelLeftIcon />
        </Button>
      {/if}
    </div>

    <div class="flex min-w-0 flex-1 items-center px-4">
      {#if hasNavigation && breadcrumbItems.length > 0}
        <Breadcrumb.Root class="min-w-0" aria-label={m.app_shell_breadcrumb()}>
          <Breadcrumb.List class="flex-nowrap gap-2">
            {#each breadcrumbItems as item, index (`${item.href ?? 'current'}-${item.label}`)}
              {#if index > 0}<Breadcrumb.Separator>/</Breadcrumb.Separator>{/if}
              <Breadcrumb.Item class="min-w-0">
                {#if item.href}
                  <Breadcrumb.Link class="inline-flex min-w-0 items-center truncate" href={resolve(item.href)}>
                    {item.label}
                  </Breadcrumb.Link>
                {:else}
                  <Breadcrumb.Page class="truncate">{item.label}</Breadcrumb.Page>
                {/if}
              </Breadcrumb.Item>
            {/each}
          </Breadcrumb.List>
        </Breadcrumb.Root>
      {/if}
    </div>
    {#if windowChrome.controls === 'custom'}
      <WindowControls
        isMaximized={isWindowMaximized}
        minimizeLabel={m.app_shell_minimize_window()}
        maximizeLabel={m.app_shell_maximize_window()}
        restoreLabel={m.app_shell_restore_window()}
        closeLabel={m.app_shell_close_window()}
        onMinimize={windowChrome.minimize}
        onToggleMaximize={() => windowChrome.toggleMaximize()}
        onClose={windowChrome.close} />
    {/if}
  </header>

  {#if hasNavigation}
    <div class="flex min-h-0 flex-1 bg-(--shell-chrome-bg)">
      <Sidebar.Root
        bind:ref={navigationPanel}
        collapsible="icon"
        title={m.app_shell_primary_navigation()}
        description={m.app_shell_local_ai_gateway()}
        closeLabel={m.app_shell_close_navigation()}
        onOpenAutoFocus={focusNavigation}
        onCloseAutoFocus={restoreNavigationFocus}>
        {#if !isDesktopNavigation}
          <Sidebar.Header class="border-b p-4">
            <div class="flex items-center gap-2">
              <BrandMark class="size-8" />
              <div>
                <p><BrandWordmark /></p>
                <p class="text-sm text-muted-foreground">{m.app_shell_local_ai_gateway()}</p>
              </div>
            </div>
          </Sidebar.Header>
        {/if}
        {@render navigation()}
        <Sidebar.Footer class="border-t border-sidebar-border">
          {@const compact = isDesktopNavigation && sidebarCollapsed}
          <StatusIndicator
            class={compact ? 'justify-center [&>span:last-child]:sr-only' : ''}
            compact
            label={gatewayLabel(compact)}
            tone={gatewayTone} />
          <nav aria-label={m.account_menu()}>
            <Sidebar.Menu>
              {@render workspaceLink(
                '/account',
                m.account_personal_settings(),
                UserRoundIcon,
                currentPath === '/account',
              )}
              {#if !isTauri}
                <Sidebar.MenuItem>
                  <Sidebar.MenuButton
                    type="button"
                    onclick={() => void signOut()}
                    aria-label={m.app_shell_sign_out()}
                    tooltipContent={m.app_shell_sign_out()}>
                    <SignOutIcon />
                    <span>{m.app_shell_sign_out()}</span>
                  </Sidebar.MenuButton>
                </Sidebar.MenuItem>
              {/if}
            </Sidebar.Menu>
          </nav>
          {#if isTauri && !compact}
            <p class="px-3 py-2 text-xs text-muted-foreground">{m.app_shell_local_desktop_session()}</p>
          {/if}
        </Sidebar.Footer>
      </Sidebar.Root>

      <div
        class="relative min-w-0 flex-1 overflow-hidden p-0 after:pointer-events-none after:absolute after:inset-0 after:z-30 after:shadow-[inset_0_1px_0_0_var(--shell-main-border)] md:pr-2 md:pb-2 md:after:right-2 md:after:bottom-2 md:after:rounded-lg md:after:shadow-[inset_0_0_0_1px_var(--shell-main-border)]">
        <main
          class="shell-main shell-scrollbar flex h-full min-w-0 flex-col overflow-y-auto bg-background p-4 md:rounded-lg">
          <div class="mx-auto w-full max-w-(--content-max-width)">
            {#if capabilitiesQuery.isError || shellTopSlots.length > 0}
              <div class="mb-4 flex min-w-0 flex-col gap-2" data-slot="shell-notices">
                {#if capabilitiesQuery.isError}
                  <RequestFailure
                    title={m.app_shell_capabilities_load_failed_title()}
                    message={m.app_shell_capabilities_load_failed_description()}
                    retry={() => capabilitiesQuery.refetch()}
                    retrying={capabilitiesQuery.isFetching}>
                    <p class="font-technical text-xs break-words text-muted-foreground">
                      {localizeBackendErrorMessage(capabilitiesQuery.error)}
                    </p>
                  </RequestFailure>
                {/if}
                {#if shellTopSlots.length > 0}
                  <div class="flex min-w-0 flex-col gap-2" data-extension-slot="shell:top">
                    {#each shellTopSlots as contribution (contribution.id)}
                      <div
                        class="flex min-w-0 flex-col gap-0.5 rounded-lg border bg-card px-3 py-2.5 text-sm"
                        data-extension-contribution={contribution.id}>
                        {#if contribution.title && contribution.href}
                          <a
                            class="w-fit font-medium break-words text-pretty text-primary underline-offset-4 hover:underline"
                            href={resolve(contribution.href)}>
                            {contribution.title}
                          </a>
                        {:else if contribution.title}
                          <p class="font-medium break-words text-pretty">{contribution.title}</p>
                        {/if}
                        {#if contribution.description}
                          {#if !contribution.title && contribution.href}
                            <a
                              class="w-fit text-xs break-words text-pretty text-primary underline-offset-4 hover:underline"
                              href={resolve(contribution.href)}>
                              {contribution.description}
                            </a>
                          {:else}
                            <p class="text-xs break-words text-pretty text-muted-foreground">
                              {contribution.description}
                            </p>
                          {/if}
                        {/if}
                      </div>
                    {/each}
                  </div>
                {/if}
              </div>
            {/if}
            {#if bookmark !== undefined}
              <p role="status">{m.common_loading()}</p>
            {:else if page.route.id === '/' && !page.url.searchParams.has('conversation')}
              <ProjectLaunch />
            {:else if !route && !managedId}
              {@render children()}
            {:else if project}
              {#key project.id}
                <ProjectScope {project}>{@render children()}</ProjectScope>
              {/key}
            {:else if projectQuery.isPending}
              <p role="status" class="text-sm text-muted-foreground">{m.common_loading()}</p>
            {:else}
              <RequestFailure
                title={m.projects_load_failed()}
                message={projectQuery.error ? localizeBackendErrorMessage(projectQuery.error) : (projectId ?? '')}
                retry={() => projectQuery.refetch()}
                retrying={projectQuery.isFetching}>
                <Button href={resolve('/projects')} variant="outline" size="sm">{m.projects_all()}</Button>
              </RequestFailure>
            {/if}
          </div>
        </main>
      </div>
    </div>
  {:else if !signedOut}
    <div
      class="relative flex min-h-0 flex-1 flex-col overflow-hidden after:pointer-events-none after:absolute after:inset-0 after:z-30 after:shadow-[inset_0_1px_0_0_var(--shell-main-border)]">
      <div class="grid min-h-0 flex-1 overflow-y-auto bg-background">
        {#if bookmark === undefined}{@render children()}{/if}
      </div>
    </div>
  {/if}
</Sidebar.Provider>

<style>
:global(.shell-root) {
  /* Keep inner route overflow from enlarging the document scroll area; main owns navigation-page scrolling. */
  contain: size layout;
}

.shell-scrollbar {
  scrollbar-gutter: stable both-edges;
}

:global(.navigation-scrollbar) {
  scrollbar-gutter: stable both-edges;
}

:global(.navigation-scrollbar-compact) {
  scrollbar-width: none;
}

:global(.navigation-scrollbar-compact::-webkit-scrollbar) {
  display: none;
}
</style>
