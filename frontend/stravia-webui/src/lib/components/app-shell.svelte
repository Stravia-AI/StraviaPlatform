<script lang="ts">
import { spendRefresh } from '#lib/spend.js'
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'
import { goto, onNavigate } from '$app/navigation'
import { page } from '$app/state'
import { createQuery, skipToken } from '@tanstack/svelte-query'
import ArrowLeftIcon from '@lucide/svelte/icons/arrow-left'
import BlocksIcon from '@lucide/svelte/icons/blocks'
import ChartNoAxesCombinedIcon from '@lucide/svelte/icons/chart-no-axes-combined'
import ChevronDownIcon from '@lucide/svelte/icons/chevron-down'
import ChevronRightIcon from '@lucide/svelte/icons/chevron-right'
import CogIcon from '@lucide/svelte/icons/cog'
import CpuIcon from '@lucide/svelte/icons/cpu'
import FolderKanbanIcon from '@lucide/svelte/icons/folder-kanban'
import GaugeIcon from '@lucide/svelte/icons/gauge'
import GlobeIcon from '@lucide/svelte/icons/globe'
import KeyRoundIcon from '@lucide/svelte/icons/key-round'
import MenuIcon from '@lucide/svelte/icons/menu'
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
import { admin, adminIdentityQuery, capabilitiesQueryOptions, isTauri } from '#lib/admin-client.js'
import { logout } from '#lib/auth.js'
import { getConsoleChats } from '#lib/console-chat.svelte.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import type { ExperimentalFeatureId } from '#lib/experimental-features.js'
import { experimentalFeatures } from '#lib/experimental-features.svelte.js'
import { ensureBuildExtensionsRegistered, type ExtensionNavSection } from '#lib/extensions/index.js'
import { createWindowChrome } from '#lib/window-chrome.js'
import { projectRoute, workspaceProject } from '#lib/project-workspace.js'
import { rememberProject } from '#lib/project-selection.js'
import { featureTemplates } from '#lib/feature-templates.js'
import { adminPath, projectReturn } from '#lib/admin-workspace.js'
import { bookmarkDestination } from '#lib/workspace-bookmarks.js'
import { projectNavigation } from '#lib/project-navigation.js'
import ProjectSwitcher from '#lib/components/project-switcher.svelte'
import ProjectLaunch from '#lib/components/project-launch.svelte'
import ProjectScope from '#lib/components/project-scope.svelte'
import ConsoleChatNavigation from '#lib/components/console-chat-navigation.svelte'
import BrandMark from '#lib/components/brand-mark.svelte'
import BrandWordmark from '#lib/components/brand-wordmark.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import ShellPageJump from '#lib/components/shell-page-jump.svelte'
import WindowControls from '#lib/components/window-controls.svelte'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Sidebar from '#lib/components/ui/sidebar/index.js'
import * as Breadcrumb from '#lib/components/ui/breadcrumb/index.js'
import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'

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
let jumpOpen = $state(false)
let navigationPanel = $state<HTMLElement | null>(null)
let navigationTrigger = $state<HTMLButtonElement | null>(null)
let isDesktopNavigation = $state(false)
let sidebarCollapsed = $state(false)
let isWindowMaximized = $state(false)
let isWindowFullscreen = $state(false)
const showWindowFrame = $derived(
  windowChrome.controls === 'custom' && windowMaterial === 'opaque' && !isWindowMaximized,
)
const showNativeTrafficLights = $derived(windowChrome.controls === 'native' && !isWindowFullscreen)
let signedOut = $state(false)
const hasNavigation = $derived(!signedOut && shellMode === 'navigation')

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
const showAccount = $derived(
  hasNavigation && !isTauri && capabilitiesQuery.isSuccess && capabilitiesQuery.data.auth_mode !== 'single_admin',
)
const auth = createQuery(() => ({ ...adminIdentityQuery, enabled: showAccount }))
const username = $derived(showAccount && auth.isSuccess ? auth.data?.username?.trim() : undefined)
const initial = $derived(username && new Intl.Segmenter().segment(username).containing(0)?.segment.toUpperCase())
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
  return {
    queryKey: ['project', id],
    queryFn: id ? () => admin.projects.get(id) : skipToken,
    staleTime: 0,
    ...spendRefresh,
  }
})
const inaccessibleProject = $derived.by(() => {
  const error = projectQuery.error
  return (
    !!error &&
    (error.message === 'project not found' || ('status' in error && (error.status === 403 || error.status === 404)))
  )
})
const project = $derived(
  projectQuery.isError && (!managedId || !projectQuery.data || inaccessibleProject)
    ? undefined
    : workspaceProject(managedId ? { id: managedId, task: '' } : route, projectQuery.data),
)
const chat = $derived.by(() => {
  const id = route && project?.id
  return id ? untrack(() => chats.forProject(id)) : null
})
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
  if (route && inaccessibleProject && !projectQuery.isFetching) {
    void goto(resolve('/projects?unavailable'), { replace: true })
  }
})

const projectTabs = $derived(extensions.activeProjectDetailTabs(capabilities))
const projectNav = $derived(
  route ? projectNavigation(route, page.params.feature ? null : page.url.searchParams.get('view'), projectTabs) : null,
)
// 跳转只列当前工作空间已有的页面，沿用侧栏的能力、实验功能和扩展筛选。
const jumpItems = $derived.by(() => {
  if (!jumpOpen) return []
  if (route) {
    if (!project || !projectNav) return []
    const { items, active } = projectNav
    return items.map((item) => ({ ...item, current: item === active }))
  }
  const overview = {
    href: adminPath(),
    label: m.app_shell_nav_admin,
    icon: GlobeIcon,
    current: inAdmin && !currentPath,
  }
  if (!inAdmin) {
    return [
      { href: '/projects', label: m.projects_all, icon: FolderKanbanIcon, current: currentPath === '/projects' },
      overview,
    ]
  }
  return [
    overview,
    ...navigationGroups.flatMap((group) =>
      group.items.map((item) => ({ ...item, href: workspaceHref(item.href), current: isCurrent(item.href) })),
    ),
  ]
})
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
  if (projectNav) return [{ label: projectNav.active.label() }]
  if (activeTemplate)
    return [{ label: m.feature_defaults_title(), href: adminPath('features') }, { label: activeTemplate.label() }]
  if (!inAdmin && currentPath === '/projects') return [{ label: m.projects_all() }]
  if (currentPath === '/account') return [{ label: m.account_personal_settings() }]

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
  const key = event.key.toLowerCase()
  if (
    !hasNavigation ||
    !isDesktopNavigation ||
    event.defaultPrevented ||
    event.altKey ||
    event.shiftKey ||
    (!event.ctrlKey && !event.metaKey) ||
    (key !== 'b' && key !== 'k')
  ) {
    return
  }

  const target = event.target
  if (
    target instanceof Element &&
    target.closest(
      "input,textarea,select,[contenteditable]:not([contenteditable='false']),[data-no-shortcut],[role='dialog'],[role='alertdialog'],[role='menu']",
    )
  ) {
    return
  }

  event.preventDefault()
  if (key === 'k') jumpOpen = true
  else setSidebarCollapsed(!sidebarCollapsed)
}

function focusNavigation(event: Event): void {
  event.preventDefault()
  // Global administration's return link remains the drawer entry point even though it is pinned below the menu.
  const entry = inAdmin ? 'nav [data-sidebar="footer"] a' : 'nav button, nav a'
  queueMicrotask(() => navigationPanel?.querySelector<HTMLElement>(entry)?.focus())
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
    else jumpOpen = false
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

{#snippet avatar()}
  <span
    aria-hidden="true"
    class="grid size-6 shrink-0 place-items-center rounded-full bg-sidebar-accent-foreground text-xs font-semibold text-sidebar-accent">
    {initial}
  </span>
{/snippet}

{#snippet identity()}
  <div class="flex min-w-0 items-center gap-2">
    {@render avatar()}
    <span class="min-w-0 text-sm font-medium break-all text-foreground">{username}</span>
  </div>
{/snippet}

{#snippet projectMenu()}
  {#if project && projectNav}
    {#each projectNav.groups as group (group.label)}
      <Sidebar.Group>
        {#if group.label}<Sidebar.GroupLabel>{group.label()}</Sidebar.GroupLabel>{/if}
        <Sidebar.Menu class="gap-1">
          {#each group.items as item (item.href)}
            {@const current = projectNav.active === item}
            {@const badge = project && item.badge?.(project)}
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
            </Sidebar.MenuItem>
          {/each}
        </Sidebar.Menu>
      </Sidebar.Group>
    {/each}
  {/if}
{/snippet}

{#snippet navigation()}
  <nav class="shell-navigation flex min-h-0 flex-1 flex-col" aria-label={m.app_shell_primary_navigation()}>
    <Sidebar.Content class="group-data-[collapsible=icon]:[scrollbar-width:none]">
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
    </Sidebar.Content>
    <Sidebar.Footer class="shrink-0 overflow-hidden border-t border-sidebar-border">
      <Sidebar.Menu class="gap-1">
        {#if chat}
          {#key chat}
            <ConsoleChatNavigation
              {chat}
              active={route?.task === 'chat'}
              mobile={!isDesktopNavigation}
              onNavigate={() => (navigationOpen = false)} />
          {/key}
        {/if}
        {#if inAdmin}
          {@render workspaceLink(
            returnTask ?? '/projects',
            returnTask ? m.app_shell_nav_return() : m.projects_all(),
            ArrowLeftIcon,
          )}
        {:else}
          {@render workspaceLink(adminPath(), m.app_shell_nav_admin(), GlobeIcon)}
        {/if}
      </Sidebar.Menu>
    </Sidebar.Footer>
  </nav>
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
          <Icon />
          <span class="flex min-w-0 flex-1 items-center gap-2">
            <span class="truncate">{label}</span>
            {#if !inAdmin && href === adminPath()}<ChevronRightIcon class="ms-auto size-4 shrink-0" />{/if}
          </span>
        </a>
      {/snippet}
    </Sidebar.MenuButton>
  </Sidebar.MenuItem>
{/snippet}

{#snippet instanceMenu()}
  <Sidebar.Group>
    <Sidebar.Menu>
      {@render workspaceLink(adminPath(), m.app_shell_nav_admin(), GaugeIcon, currentPath === '')}
    </Sidebar.Menu>
  </Sidebar.Group>
  {@render resourceGroups()}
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

{#snippet personalMenu()}
  <DropdownMenu.Root>
    <DropdownMenu.Trigger>
      {#snippet child({ props })}
        <Button
          {...props}
          aria-label={m.account_menu()}
          title={username || m.account_menu()}
          variant="ghost"
          class={['size-11 gap-1.5 px-0 md:size-8', username && 'lg:w-auto lg:px-2']}>
          {#if username}
            {@render avatar()}
            <span class="hidden max-w-28 truncate lg:block">{username}</span>
            <ChevronDownIcon class="hidden lg:block" />
          {:else}
            <UserRoundIcon class="size-5 md:size-4.5" />
          {/if}
        </Button>
      {/snippet}
    </DropdownMenu.Trigger>
    <DropdownMenu.Content align="end" class={['max-w-[calc(100vw-1rem)]', username ? 'w-56' : 'w-44']}>
      <DropdownMenu.Group>
        {#if username}
          <DropdownMenu.Label class="py-2">{@render identity()}</DropdownMenu.Label>
          <DropdownMenu.Separator />
        {/if}
        <DropdownMenu.Item>
          {#snippet child({ props })}
            <a
              {...props}
              href={resolve('/account')}
              data-sveltekit-reset={!isDesktopNavigation ? false : undefined}
              aria-current={currentPath === '/account' ? 'page' : undefined}>
              <UserRoundIcon />{m.account_personal_settings()}
            </a>
          {/snippet}
        </DropdownMenu.Item>
        {#if !isTauri}
          <DropdownMenu.Item onSelect={() => void signOut()}>
            <SignOutIcon />{m.app_shell_sign_out()}
          </DropdownMenu.Item>
        {/if}
      </DropdownMenu.Group>
    </DropdownMenu.Content>
  </DropdownMenu.Root>
{/snippet}

<Sidebar.Provider
  bind:open={() => !sidebarCollapsed, (open) => setSidebarCollapsed(!open)}
  bind:openMobile={navigationOpen}
  isMobile={!isDesktopNavigation}
  style={`--sidebar-top: var(--shell-titlebar-height); --sidebar-surface: ${translucentChrome ? 'transparent' : 'var(--sidebar)'}`}
  class={[
    'shell-root relative flex h-svh min-h-0 flex-col overflow-hidden text-foreground',
    translucentChrome ? 'bg-transparent' : 'bg-background',
    showWindowFrame ? 'shell-window-frame' : '',
  ]}>
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <header
    class={[
      'shell-titlebar relative z-40 flex shrink-0 select-none items-stretch bg-(--shell-chrome-bg)',
      hasNavigation ? 'h-14 md:h-(--shell-titlebar-height)' : 'h-(--shell-titlebar-height)',
    ]}
    onmousedown={(event) => windowChrome.startDrag(event)}
    ondblclick={(event) => windowChrome.toggleMaximize(event)}>
    <div
      class={[
        'flex shrink-0 items-center gap-1 px-1 transition-[width,padding] duration-200 ease-[cubic-bezier(0.2,0,0,1)] md:px-(--shell-gutter)',
        hasNavigation && !sidebarCollapsed && 'md:w-(--sidebar-width)',
        hasNavigation &&
          sidebarCollapsed &&
          (showNativeTrafficLights ? 'md:w-[calc(5rem+var(--sidebar-width-icon))]' : 'md:w-(--sidebar-width-icon)'),
        showNativeTrafficLights && 'ps-20 md:ps-20',
      ]}>
      {#if !hasNavigation || (isDesktopNavigation && !sidebarCollapsed)}
        <div class="shell-brand flex min-w-0 items-center gap-2 ps-1 pe-2" aria-label="Stravia 观策行">
          <BrandMark class="size-7" state="launch" />
          <BrandWordmark class="text-lg" />
        </div>
      {/if}
      {#if hasNavigation}
        <Button
          bind:ref={navigationTrigger}
          type="button"
          variant="ghost"
          class="relative ms-auto size-11 shrink-0 rounded-md p-1 text-sidebar-foreground hover:bg-(--shell-control-hover) hover:text-sidebar-foreground aria-expanded:bg-transparent aria-expanded:text-sidebar-foreground aria-expanded:hover:bg-(--shell-control-hover) md:size-8"
          size="icon-sm"
          onclick={handleNavigationTrigger}
          aria-expanded={isDesktopNavigation ? !sidebarCollapsed : navigationOpen}
          aria-label={navigationTriggerLabel}
          title={navigationTriggerLabel}>
          {#if isDesktopNavigation}<PanelLeftIcon />{:else}<MenuIcon class="size-5" />{/if}
        </Button>
      {/if}
    </div>

    <div class="flex min-w-0 flex-1 items-center md:px-(--page-inset)">
      {#if hasNavigation && breadcrumbItems.length > 0}
        <Breadcrumb.Root class="@container/crumbs min-w-0 flex-1" aria-label={m.app_shell_breadcrumb()}>
          <Breadcrumb.List class="flex-nowrap gap-1.5 md:gap-2">
            {#if route && projectNav}
              <Breadcrumb.Item class="min-w-0 max-w-[min(55%,24rem)] shrink-0">
                <ProjectSwitcher
                  id={route.id}
                  name={project?.name.trim() || route.id}
                  icon={project?.icon}
                  active={projectNav.active}
                  identity={username ? identity : undefined}
                  mobile={!isDesktopNavigation} />
              </Breadcrumb.Item>
              <Breadcrumb.Separator class="shrink-0 opacity-65" />
            {/if}
            {#if breadcrumbItems.length > 1}
              <Breadcrumb.Item class="shrink-0 @[26rem]/crumbs:hidden">
                <DropdownMenu.Root>
                  <DropdownMenu.Trigger>
                    {#snippet child({ props })}
                      <Button
                        {...props}
                        variant="ghost"
                        size="icon"
                        class="size-11 md:size-8"
                        aria-label={m.app_shell_breadcrumb()}>
                        <Breadcrumb.Ellipsis />
                      </Button>
                    {/snippet}
                  </DropdownMenu.Trigger>
                  <DropdownMenu.Content align="start" class="max-w-[calc(100vw-1rem)]">
                    <DropdownMenu.Group>
                      {#each breadcrumbItems as item (item.href)}
                        {@const href = item.href}
                        {#if href}
                          <DropdownMenu.Item class="min-h-11 wrap-anywhere md:min-h-8">
                            {#snippet child({ props })}
                              <a {...props} href={resolve(href)}>{item.label}</a>
                            {/snippet}
                          </DropdownMenu.Item>
                        {/if}
                      {/each}
                    </DropdownMenu.Group>
                  </DropdownMenu.Content>
                </DropdownMenu.Root>
              </Breadcrumb.Item>
              <Breadcrumb.Separator class="shrink-0 opacity-65 @[26rem]/crumbs:hidden" />
            {/if}
            {#each breadcrumbItems as item (item.href)}
              {#if item.href}
                <Breadcrumb.Item class="hidden min-w-0 @[26rem]/crumbs:inline-flex">
                  <Breadcrumb.Link class="min-w-0 truncate" href={resolve(item.href)} title={item.label}>
                    {item.label}
                  </Breadcrumb.Link>
                </Breadcrumb.Item>
                <Breadcrumb.Separator class="hidden shrink-0 opacity-65 @[26rem]/crumbs:block" />
              {:else}
                <Breadcrumb.Item class="min-w-0">
                  <Breadcrumb.Page
                    class="line-clamp-2 font-medium wrap-anywhere md:block md:truncate"
                    title={item.label}>
                    {item.label}
                  </Breadcrumb.Page>
                </Breadcrumb.Item>
              {/if}
            {/each}
          </Breadcrumb.List>
        </Breadcrumb.Root>
      {/if}
    </div>
    {#if hasNavigation}
      <div class="flex shrink-0 items-center gap-2 pe-1 md:pe-(--shell-gutter)">
        {#if isDesktopNavigation}
          <ShellPageJump bind:open={jumpOpen} items={jumpItems} />
        {/if}
        {@render personalMenu()}
      </div>
    {/if}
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
          <Sidebar.Header class="border-b border-sidebar-border p-4 pe-14">
            <div class="shell-brand flex items-center gap-3">
              <BrandMark class="size-8" />
              <div>
                <p><BrandWordmark class="text-lg" /></p>
                <p class="text-sm text-muted-foreground">{m.app_shell_local_ai_gateway()}</p>
              </div>
            </div>
          </Sidebar.Header>
        {/if}
        {@render navigation()}
      </Sidebar.Root>

      <div
        class="relative min-w-0 flex-1 overflow-hidden [container-type:inline-size] after:pointer-events-none after:absolute after:inset-0 after:z-30 after:shadow-[inset_0_1px_0_0_var(--shell-main-border)] md:me-(--shell-gutter) md:mb-(--shell-gutter) md:rounded-lg md:after:rounded-lg md:after:shadow-[inset_0_0_0_1px_var(--shell-main-border)]">
        <main
          class="shell-main shell-wallpaper shell-scrollbar h-full min-w-0 overflow-y-auto bg-background py-(--page-inset)">
          <div class="shell-content">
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
              {#if projectQuery.error}
                <RequestFailure
                  title={m.projects_load_failed()}
                  message={localizeBackendErrorMessage(projectQuery.error)}
                  retry={() => projectQuery.refetch()}
                  retrying={projectQuery.isFetching} />
              {/if}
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
      class="relative flex min-h-0 flex-1 flex-col overflow-hidden [container-type:inline-size] after:pointer-events-none after:absolute after:inset-0 after:z-30 after:shadow-[inset_0_1px_0_0_var(--shell-main-border)]">
      <div class="shell-standalone shell-wallpaper grid min-h-0 min-w-0 flex-1 overflow-y-auto bg-background">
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

.shell-brand :global(.brand-mark) {
  color: var(--sidebar-primary);
}

.shell-brand :global([data-unit='middle']) {
  color: var(--sidebar-foreground);
}

.shell-navigation {
  container-type: inline-size;
}

.shell-navigation :global([data-sidebar='menu-button']) {
  position: relative;
  min-height: 2rem;
  padding-inline: 0.75rem;
  gap: 0.625rem;
  transition:
    background-color 140ms ease-out,
    color 140ms ease-out;
}

.shell-navigation :global([data-sidebar='menu-button'] > svg) {
  color: color-mix(in oklab, currentColor 78%, transparent);
}

.shell-navigation :global([data-sidebar='menu-button'][data-active='true']) {
  background-color: var(--sidebar-primary);
  color: var(--sidebar-primary-foreground);
  font-weight: 600;
}

.shell-navigation :global([data-sidebar='menu-button'][data-active='true'] > svg) {
  color: inherit;
  stroke-width: 2.25;
}

/* Three beats stay inside the leading gutter, clear of badges and the compact rail's icon axis. */
.shell-navigation :global([data-sidebar='menu-button'][data-active='true'])::before {
  content: '';
  position: absolute;
  inset-inline-start: 0.25rem;
  width: 2px;
  height: 4px;
  border-radius: 1px;
  background: currentColor;
  box-shadow:
    0 -6px,
    0 6px;
  transform: skewY(-24deg);
}

.shell-navigation :global([data-sidebar='menu-item']:has([data-sidebar='menu-badge']) [data-sidebar='menu-button']) {
  padding-inline-end: 3rem;
}

@media (width < 48rem) {
  .shell-titlebar {
    padding-inline: env(safe-area-inset-left) env(safe-area-inset-right);
    margin-top: env(safe-area-inset-top);
  }

  .shell-navigation :global([data-sidebar='menu-button']) {
    min-height: 2.75rem;
  }

  .shell-main {
    padding-bottom: max(var(--page-inset), env(safe-area-inset-bottom));
    padding-inline: env(safe-area-inset-left) env(safe-area-inset-right);
  }

  :global(html[data-background='custom']) .shell-main:has(:global(.route-page[data-variant='canvas'])) {
    scrollbar-gutter: auto;
  }
}

@media (prefers-reduced-motion: no-preference) {
  .shell-content > :global(.route-page),
  .shell-navigation :global([data-sidebar='menu-button'][data-active='true'])::before {
    animation: arrive 160ms cubic-bezier(0.2, 0, 0, 1);
  }
}

@keyframes arrive {
  from {
    opacity: 0.65;
  }
}

/* The scroll pane owns the artwork; route surfaces and sticky controls retain their opaque tokens. */
:global(html[data-background]:not([data-background='none'])) .shell-standalone > :global(main) {
  background-color: transparent;
}

:global(html[data-background='winter']) .shell-wallpaper {
  --scene: url('../../assets/backgrounds/winter-mobile-light.webp');
  --scene-height: min(34cqi, 18svh, 10rem);
  padding-top: var(--scene-height);
  background-image:
    linear-gradient(transparent calc(var(--scene-height) * 0.68), var(--background) var(--scene-height)), var(--scene);
  /* Anchor the 1000×360 scene around eye level as the available height contracts. */
  background-position:
    top,
    right 0 top calc(var(--scene-height) * 0.38 - 12cqi);
  background-size:
    100% 100%,
    100% auto;
  background-attachment: local;
  background-repeat: no-repeat;
}

:global(html.dark[data-background='winter']) .shell-wallpaper {
  --scene: url('../../assets/backgrounds/winter-mobile-dark.webp');
}

:global(html[data-background='custom']) .shell-wallpaper {
  --custom-veil: color-mix(in oklab, var(--background) 82%, transparent);
  background-image: linear-gradient(var(--custom-veil), var(--custom-veil)), var(--custom-scene);
  background-position: center;
  background-size: cover;
  background-attachment: scroll;
  background-repeat: no-repeat;
}

:global(html.dark[data-background='custom']) .shell-wallpaper {
  --custom-veil: color-mix(in oklab, var(--background) 85%, transparent);
}

@media (width < 85rem) {
  /* Chromium 会从 local 背景的绘制区域扣除两侧预留的滚动条，导致横幅右侧空出两条滚动条的宽度。 */
  :global(html[data-background='winter']) .shell-main {
    scrollbar-gutter: auto;
  }

  /* 内容宽度仍以外框为准；实际滚动条占用末端留白，不让长页面的内容向左偏移。 */
  :global(html[data-background='winter']) .shell-main .shell-content {
    margin-inline-start: var(--page-inset);
    max-width: calc(100% - var(--page-inset));
  }
}

/* Leave room for a full table viewport after the portrait, even with the navigation expanded. */
@media (min-width: 85rem) {
  :global(html[data-background='winter']) .shell-wallpaper {
    --scene: url('../../assets/backgrounds/winter-light.webp');
    --veil: color-mix(in oklab, var(--background) 88%, transparent);
    --veil-90: color-mix(in oklab, var(--veil) 90%, transparent);
    --veil-68: color-mix(in oklab, var(--veil) 68%, transparent);
    --veil-36: color-mix(in oklab, var(--veil) 36%, transparent);
    --veil-12: color-mix(in oklab, var(--veil) 12%, transparent);
    --edge-top: color-mix(in oklab, var(--background) 38%, transparent);
    --edge-bottom-mid: color-mix(in oklab, var(--background) 45%, transparent);
    padding-top: 0;
    padding-right: 18.5cqi;
    background-image:
      linear-gradient(
        to right,
        var(--veil) 66%,
        var(--veil-90) 73%,
        var(--veil-68) 79%,
        var(--veil-36) 84%,
        var(--veil-12) 88.5%,
        transparent 93%
      ),
      linear-gradient(to bottom, var(--edge-top) 0%, transparent 9cqi),
      linear-gradient(transparent 42cqi, var(--edge-bottom-mid) 49cqi, var(--background) 55.5cqi), var(--scene);
    background-position: top right;
    background-size:
      100% 100%,
      100% 100%,
      100% 100%,
      100% auto;
    background-attachment: scroll;
  }

  :global(html.dark[data-background='winter']) .shell-wallpaper {
    --scene: url('../../assets/backgrounds/winter-dark.webp');
    --veil: color-mix(in oklab, var(--background) 92%, transparent);
    --edge-top: color-mix(in oklab, var(--background) 48%, transparent);
  }

  :global(html[data-background='winter']) .shell-main {
    padding-top: var(--page-inset);
  }

  :global(html[data-background='winter']) .shell-main .shell-content {
    width: min(100%, var(--content-max-width), 81.5cqi - 2 * var(--page-inset));
  }
}

.shell-scrollbar,
.shell-navigation :global([data-sidebar='content']) {
  scrollbar-gutter: stable both-edges;
}

.shell-navigation :global([data-sidebar='content']::-webkit-scrollbar) {
  width: var(--shell-gutter);
}

/* 原生滚动条占用的宽度算在留白内，覆盖式滚动条和无滚动条时也保持相同边界。 */
.shell-navigation :global([data-sidebar='group']) {
  padding-inline: max(0px, calc(var(--shell-gutter) + 50% - 50cqi));
}

.shell-content {
  container: shell-content / inline-size;
  display: flex;
  flex-direction: column;
  width: min(100%, var(--content-max-width), 100cqi - 2 * var(--page-inset));
  min-height: 100%;
  margin-inline: auto;
}
</style>
