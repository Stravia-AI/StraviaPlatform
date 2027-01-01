import { goto, onNavigate } from '$app/navigation'
import { resolve } from '$app/paths'
import { page } from '$app/state'
import { createQuery, skipToken } from '@tanstack/svelte-query'
import * as m from '#lib/paraglide/messages.js'
import { admin, capabilitiesQueryOptions } from '#lib/admin-client.js'
import BlocksIcon from '@lucide/svelte/icons/blocks'
import ChartNoAxesCombinedIcon from '@lucide/svelte/icons/chart-no-axes-combined'
import CogIcon from '@lucide/svelte/icons/cog'
import CpuIcon from '@lucide/svelte/icons/cpu'
import FolderKanbanIcon from '@lucide/svelte/icons/folder-kanban'
import GlobeIcon from '@lucide/svelte/icons/globe'
import KeyRoundIcon from '@lucide/svelte/icons/key-round'
import ListTreeIcon from '@lucide/svelte/icons/list-tree'
import PackageOpenIcon from '@lucide/svelte/icons/package-open'
import PlugZapIcon from '@lucide/svelte/icons/plug-zap'
import ScrollTextIcon from '@lucide/svelte/icons/scroll-text'
import WalletIcon from '@lucide/svelte/icons/wallet'
import { spendRefresh } from '#lib/spend.js'
import type { ExperimentalFeatureId } from '#lib/experimental-features.js'
import { experimentalFeatures } from '#lib/experimental-features.svelte.js'
import { ensureBuildExtensionsRegistered, type ExtensionNavSection } from '#lib/extensions/index.js'
import { projectRoute, workspaceProject } from '#lib/project-workspace.js'
import { rememberProject } from '#lib/project-selection.js'
import { featureTemplates } from '#lib/feature-templates.js'
import { adminPath, projectReturn } from '#lib/admin-workspace.js'
import { bookmarkDestination } from '#lib/workspace-bookmarks.js'
import { projectNavigation } from '#lib/project-navigation.js'
import { hasPermission } from '#lib/session-permissions.js'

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

const builtInNavigationGroups: NavigationGroup[] = [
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
      { href: '/allowances', label: m.app_shell_nav_allowances, icon: WalletIcon },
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
]

function workspaceHref(href: string): string {
  return adminPath(href.slice(1))
}

/** Resolve this shell’s scoped page, links and breadcrumbs. Call during setup; queries and redirects follow the current address. */
export function useWorkspaceNavigation(enabled: () => boolean, jumping: () => boolean) {
  const hasNavigation = $derived(enabled())
  // 版本能力决定哪些扩展入口出现；社区版构建不注册任何扩展模块，导航与今天完全一致。
  const extensions = ensureBuildExtensionsRegistered()
  const route = $derived(hasNavigation ? projectRoute(page.route.id, page.params.id) : null)
  const capabilitiesQuery = createQuery(() => ({ ...capabilitiesQueryOptions(route?.id), enabled: hasNavigation }))
  const canManage = $derived(hasPermission(capabilitiesQuery.data, 'platform:manage'))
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

  const managedId = $derived(hasNavigation && page.route.id === '/admin/projects/[id]' ? page.params.id : undefined)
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
  // A previous visit may still be cached after access was revoked. Do not mount a task or its queries until this entry resolves.
  const project = $derived(
    !projectQuery.isFetchedAfterMount || (projectQuery.isError && (!managedId || inaccessibleProject))
      ? undefined
      : workspaceProject(managedId ? { id: managedId, task: '' } : route, projectQuery.data),
  )
  const breadcrumbProviderId = $derived(page.route.id === '/providers/[id]' ? (page.params.id ?? '') : '')
  const breadcrumbWorkerId = $derived(page.route.id === '/workers/[id]' ? (page.params.id ?? '') : '')
  // 能力开启的扩展入口接在所属分组的内置项之后，侧栏与 breadcrumb 共用同一份导航。
  const navigationGroups = $derived(
    builtInNavigationGroups.map((group) => ({
      ...group,
      items: [
        ...group.items.filter(
          (item) => !item.experimentalFeature || experimentalFeatures.isEnabled(item.experimentalFeature),
        ),
        ...(group.section ? extensions.activeNavItems(capabilities, group.section, capabilitiesQuery.data) : []).map(
          ({ href, label, badge }): NavigationItem => ({ href, label, badge, icon: BlocksIcon }),
        ),
      ],
    })),
  )

  type BreadcrumbItem = { label: string; href?: string; standaloneLabel?: string }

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
    if (route && projectQuery.isFetchedAfterMount && inaccessibleProject && !projectQuery.isFetching) {
      void goto(resolve('/projects?unavailable'), { replace: true })
    }
  })

  const projectTabs = $derived(extensions.activeProjectDetailTabs(capabilities))
  const projectNav = $derived(
    route
      ? projectNavigation(
          route,
          page.params.feature ? null : page.url.searchParams.get('view'),
          projectTabs,
          hasPermission(capabilitiesQuery.data, 'observation:read'),
        )
      : null,
  )
  // 跳转只列当前工作空间已有的页面，沿用侧栏的能力、实验功能和扩展筛选。
  const jumpItems = $derived.by(() => {
    if (!jumping()) return []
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
        ...(canManage ? [overview] : []),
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
    const list = { ...parent, href: workspaceHref(navigationItem.href) }
    if (page.route.id === '/models/[id]') {
      return [list, { label: m.common_edit(), standaloneLabel: m.app_shell_edit_model() }]
    }
    if (page.route.id === '/api-keys/[id]') {
      return [list, { label: m.common_edit(), standaloneLabel: m.api_key_editor_edit_api_key() }]
    }
    if (page.route.id === '/models/new') {
      return [list, { label: m.app_shell_create(), standaloneLabel: m.common_add_model() }]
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
  return {
    projectQuery,
    capabilitiesQuery,
    workspaceHref,
    isCurrent,
    get current() {
      return {
        route,
        managedId,
        projectId,
        project,
        projectNav,
        canManage,
        inAdmin,
        currentPath,
        returnTask,
        bookmark,
        navigationGroups,
        jumpItems,
        breadcrumbItems,
        shellTopSlots,
      }
    },
  }
}
