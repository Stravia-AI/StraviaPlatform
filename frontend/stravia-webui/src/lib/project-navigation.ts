import MessageSquareIcon from '@lucide/svelte/icons/message-square'
import ChartNoAxesCombinedIcon from '@lucide/svelte/icons/chart-no-axes-combined'
import BlocksIcon from '@lucide/svelte/icons/blocks'
import BoxesIcon from '@lucide/svelte/icons/boxes'
import GaugeIcon from '@lucide/svelte/icons/gauge'
import ScrollTextIcon from '@lucide/svelte/icons/scroll-text'
import KeyRoundIcon from '@lucide/svelte/icons/key-round'
import RadioTowerIcon from '@lucide/svelte/icons/radio-tower'
import SettingsIcon from '@lucide/svelte/icons/settings'
import * as m from '#lib/paraglide/messages.js'
import type { ProjectDetailTabContribution } from './extensions/registry'
import { projectPath, type ProjectRoute } from './project-workspace'

interface ProjectTask {
  task: string
  label: () => string
  icon: typeof GaugeIcon
  featureView?: string
  badge?: ProjectDetailTabContribution['badge']
}

/** Only register tasks with mounted pages. The empty task is the workspace landing page. */
const tasks: readonly ProjectTask[] = [
  { task: '', label: m.projects_overview, icon: GaugeIcon },
  { task: 'connect', label: m.app_shell_nav_connect_apps, icon: RadioTowerIcon },
  { task: 'chat', label: m.console_chat_chat, icon: MessageSquareIcon },
  { task: 'models', label: m.project_models_title, icon: BoxesIcon },
  { task: 'api-keys', label: m.projects_tab_api_keys, icon: KeyRoundIcon },
  { task: 'features', label: m.projects_tab_features, icon: BlocksIcon },
  { task: 'logs', label: m.app_shell_nav_request_history, icon: ScrollTextIcon },
  { task: 'stats', label: m.app_shell_nav_usage, icon: ChartNoAxesCombinedIcon },
  { task: 'settings', label: m.projects_settings, icon: SettingsIcon },
]

function taskPath(id: string, item: ProjectTask): string {
  return item.featureView
    ? `${projectPath(id, 'features')}?view=${encodeURIComponent(item.featureView)}`
    : projectPath(id, item.task)
}

/** Rebuild only portable sub-tasks and complete time windows; object IDs never cross projects. */
export function projectSwitchPath(
  id: string,
  active: ProjectTask | undefined,
  query: Pick<URLSearchParams, 'get' | 'has'>,
): string {
  if (!active) return projectPath(id)
  const path = taskPath(id, active)
  const tab = query.get('tab')
  if (active.task === 'chat' && query.get('view') === 'history') return path + '?view=history'
  if (active.task === 'connect' && (tab === 'code' || tab === 'mcp')) return path + '?tab=' + tab
  if (active.task !== 'stats' && active.task !== 'logs') return path
  const next = new URLSearchParams()
  if (active.task === 'logs' && (tab === 'client-errors' || tab === 'upstream-errors')) next.set('tab', tab)
  if (!query.has('start_at') && !query.has('end_at')) {
    const duration = Number(query.get('duration_ms'))
    if (Number.isSafeInteger(duration) && duration > 0) next.set('duration_ms', String(duration))
  } else {
    const start = Number(query.get('start_at'))
    const end = Number(query.get('end_at'))
    if (
      query.get('start_at')?.trim() &&
      Number.isSafeInteger(start) &&
      Number.isSafeInteger(end) &&
      start >= 0 &&
      end > start
    ) {
      next.set('start_at', String(start))
      next.set('end_at', String(end))
    }
  }
  return next.size ? path + '?' + next.toString() : path
}

/** Resolve the sidebar and breadcrumb together, including capability-gated views of the existing editor. */
export function projectNavigation(
  route: ProjectRoute,
  view: string | null,
  tabs: readonly Pick<ProjectDetailTabContribution, 'view' | 'label' | 'badge'>[],
) {
  const items = [
    ...tasks,
    ...tabs.map((tab) => ({
      task: 'features',
      featureView: tab.view,
      label: tab.label,
      badge: tab.badge,
      icon: BlocksIcon,
    })),
  ].map((item) => ({ ...item, href: taskPath(route.id, item) }))
  const extension = route.task === 'features' && view ? items.find((item) => item.featureView === view) : undefined
  const active = extension ?? items.find((item) => item.task === route.task) ?? items[0]
  const groups = [
    { label: null, items: items.filter(({ task }) => !task || task === 'connect' || task === 'chat') },
    {
      label: m.app_shell_nav_setup,
      items: items.filter(({ task }) => ['models', 'api-keys', 'features', 'settings'].includes(task)),
    },
    { label: m.app_shell_nav_observability, items: items.filter(({ task }) => task === 'logs' || task === 'stats') },
  ]
  return { items, active, groups }
}
