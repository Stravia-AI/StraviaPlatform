import type { FingerprintStatusProjection, ModelRoutingHoldInfo } from '#lib/generated/admin/types.gen.js'
import type { ProviderModelSummary } from '#lib/types/provider.js'
import type BlocksIcon from '@lucide/svelte/icons/blocks'
import type { Component } from 'svelte'
import type { CapabilitiesResponse } from '#lib/types/capabilities.js'
import type { Project } from '#lib/types/project.js'
import type { WebAccessSettings } from '#lib/types/web.js'
import type { WorkerDetailView } from '#lib/types/worker.js'

export const WEB_SEARCH_FETCH_EXTENSIONS_SLOT = 'web-search:fetch-extensions' as const
export const WORKER_DETAIL_TABS_SLOT = 'worker-detail:tabs' as const
export const PROJECT_DETAIL_TABS_SLOT = 'project-detail:tabs' as const
export const PROJECT_WEB_SEARCH_FETCH_EXTENSIONS_SLOT = 'project-web-search:fetch-extensions' as const
export const API_KEY_TOOL_POLICIES_SLOT = 'api-key:tool-policies' as const
export const FEATURE_DEFAULTS_SECTIONS_SLOT = 'feature-defaults:sections' as const
export const REQUEST_HISTORY_ACTIONS_SLOT = 'request-history:actions' as const
export const TOOL_DIAGNOSTICS_LINKS_SLOT = 'tool-diagnostics:links' as const
export const REQUEST_HISTORY_DETAIL_ACTIONS_SLOT = 'request-history:detail-actions' as const

export const PROVIDER_MODEL_CATALOG_AVAILABILITY_EXTRA_SLOT = 'provider-model-catalog:availability-extra'
export const PROVIDER_MODEL_CATALOG_FILTERS_SLOT = 'provider-model-catalog:filters'
export const PROVIDER_MODEL_EDITOR_VERIFICATION_EXTRA_SLOT = 'provider-model-editor:verification-extra'
export const PROVIDER_MODEL_EDITOR_VERIFICATION_RESULT_EXTRA_SLOT = 'provider-model-editor:verification-result-extra'

export interface ProviderModelCatalogAvailabilityExtraSlotProps {
  readonly providerId: string
  readonly model: Readonly<ProviderModelSummary>
  readonly reason?: string
  readonly allowanceUntil?: number
  readonly routingHold?: ModelRoutingHoldInfo
  readonly fingerprintStatus?: FingerprintStatusProjection
  readonly capabilities: readonly string[]
}

export interface ProviderModelCatalogFiltersSlotProps {
  readonly providerId: string
  readonly capabilities: readonly string[]
  readonly value: Readonly<Record<string, string>>
  /** Pass an empty value to remove a filter. The predicate also applies on desktop. */
  readonly onChange: (
    key: string,
    value: string,
    matches?: (row: ProviderModelCatalogAvailabilityExtraSlotProps) => boolean,
  ) => void
}

export interface ProviderModelEditorVerificationResultExtraSlotProps {
  readonly providerId: string
  readonly modelId: string
  readonly disabled: boolean
  readonly capabilities: readonly string[]
  readonly fingerprintStatus: FingerprintStatusProjection
  readonly onChanged: () => Promise<void>
}

export interface ProviderModelEditorVerificationExtraSlotProps extends ProviderModelEditorVerificationResultExtraSlotProps {
  readonly bankAvailable: boolean
}

export interface ToolDiagnosticsLinkProps {
  readonly kind: 'skill'
  readonly slug: string | null
}

export interface ExtensionSlotPropsMap {
  [TOOL_DIAGNOSTICS_LINKS_SLOT]: ToolDiagnosticsLinkProps
  [PROVIDER_MODEL_CATALOG_AVAILABILITY_EXTRA_SLOT]: ProviderModelCatalogAvailabilityExtraSlotProps
  [PROVIDER_MODEL_CATALOG_FILTERS_SLOT]: ProviderModelCatalogFiltersSlotProps
  [PROVIDER_MODEL_EDITOR_VERIFICATION_EXTRA_SLOT]: ProviderModelEditorVerificationExtraSlotProps
  [PROVIDER_MODEL_EDITOR_VERIFICATION_RESULT_EXTRA_SLOT]: ProviderModelEditorVerificationResultExtraSlotProps
  [WEB_SEARCH_FETCH_EXTENSIONS_SLOT]: WebSearchFetchExtensionSlotProps
  [WORKER_DETAIL_TABS_SLOT]: WorkerDetailTabSlotProps
  [PROJECT_DETAIL_TABS_SLOT]: ProjectDetailTabSlotProps
  [PROJECT_WEB_SEARCH_FETCH_EXTENSIONS_SLOT]: ProjectWebSearchFetchSlotProps
  [API_KEY_TOOL_POLICIES_SLOT]: ApiKeyToolPoliciesSlotProps
  [FEATURE_DEFAULTS_SECTIONS_SLOT]: Record<string, never>
  [REQUEST_HISTORY_ACTIONS_SLOT]: Record<string, never>
  [REQUEST_HISTORY_DETAIL_ACTIONS_SLOT]: { readonly requestId: string }
}

export type ExtensionSlotName = keyof ExtensionSlotPropsMap
export type SummarySlotName = 'shell:top' | `settings:${string}`
export type ProjectWebSearchFetchSlotProps = ProjectDetailTabSlotProps

export interface WebSearchFetchExtensionSlotProps {
  readonly settings: Readonly<WebAccessSettings> | undefined
  readonly saving: boolean
}

export interface WorkerDetailTabSlotProps {
  readonly worker: Readonly<WorkerDetailView>
  readonly capabilities: readonly string[]
}

export interface ProjectDetailTabSlotProps {
  readonly project: Readonly<Project>
  readonly capabilities: readonly string[]
}

export interface ApiKeyToolPoliciesSlotProps {
  readonly apiKeyId: string | null
  readonly transparentInjectionEnabled: boolean
  readonly capabilities: readonly string[]
}

export type ExtensionNavSection = 'setup' | 'advanced' | 'monitor' | 'system'

export type ExtensionCapabilityRequirement = string | readonly string[]

export interface ExtensionNavItem {
  id: string
  capability: ExtensionCapabilityRequirement
  section: ExtensionNavSection
  permitted?: (snapshot: Readonly<CapabilitiesResponse>) => boolean
  href: string
  label: () => string
  badge?: () => string
  order?: number
}

export interface ExtensionSettingsGroup {
  id: string
  capability: ExtensionCapabilityRequirement
  label: () => string
  description?: () => string
  order?: number
}

type Loader<Props extends object> = () => Promise<{ default: Component<Props> }>

interface SlotBase {
  id: string
  capability: ExtensionCapabilityRequirement
  order?: number
}

export interface SummarySlotContribution extends SlotBase {
  slot: SummarySlotName
  title?: () => string
  description?: () => string
  href?: string
}

export type TypedSlotContribution<K extends ExtensionSlotName = ExtensionSlotName> = {
  [S in K]: SlotBase & { slot: S; component: Loader<ExtensionSlotPropsMap[S]> }
}[K]

export type ExtensionSlotContribution = TypedSlotContribution | SummarySlotContribution

export interface WorkerDetailTabContribution {
  id: string
  /** URL query value for `?view=<view>` on `/workers/[id]`. */
  view: string
  capability: ExtensionCapabilityRequirement
  /** Optional capability requirement matched against `worker.available_capabilities`. */
  workerCapability?: ExtensionCapabilityRequirement
  label: () => string
  badge?: (worker: WorkerDetailView) => string | number | null | undefined
  order?: number
  component: Loader<WorkerDetailTabSlotProps>
}

export interface PublicRouteProps {
  readonly params: Readonly<Record<string, string>>
}

export interface ExtensionRouteProps extends PublicRouteProps {
  readonly capabilities: readonly string[]
  readonly capabilitiesData: Readonly<CapabilitiesResponse> | undefined
}

export interface ExtensionRoute<Props extends PublicRouteProps = ExtensionRouteProps> {
  id: string
  /** Route pattern relative to `/ext` for `routes`, or root-relative for `publicRoutes` (e.g. `/shared/:token`). */
  pattern: string
  /** Optional capability gate; when omitted on a public route, matches unconditionally once registered. */
  capability?: ExtensionCapabilityRequirement
  load: Loader<Props>
  breadcrumbLabel?: () => string
}

export interface PublicExtensionRoute extends ExtensionRoute<PublicRouteProps> {
  /** Match this static path and descendants on the catch-all page. Exact patterns take precedence. */
  matchPrefix?: boolean
}

export interface MatchedExtensionRoute<Props extends PublicRouteProps = ExtensionRouteProps> {
  route: ExtensionRoute<Props>
  params: Record<string, string>
}

export interface ProjectDetailTabContribution {
  id: string
  /** URL query value for `?view=<view>` on `/projects/[id]`. */
  view: string
  capability: ExtensionCapabilityRequirement
  label: () => string
  icon?: typeof BlocksIcon
  badge?: (project: Project) => string | number | null | undefined
  order?: number
  component: Loader<ProjectDetailTabSlotProps>
}

export interface LoginViewProps {
  cliQuery: string | null
  projectReturn: string | undefined
  onSignedIn: () => Promise<void>
}

export interface AccountSecurityProps {
  username: string
}

export interface WebUiExtensionModule {
  id: string
  loginView?: Loader<LoginViewProps>
  accountSecuritySlot?: Loader<AccountSecurityProps>
  /** Mounted alongside desktop startup before storage is ready. Render an overlay only while awaiting input. */
  desktopFirstRunGate?: Component
  navItems?: readonly ExtensionNavItem[]
  settingsGroups?: readonly ExtensionSettingsGroup[]
  slots?: readonly ExtensionSlotContribution[]
  workerDetailTabs?: readonly WorkerDetailTabContribution[]
  projectDetailTabs?: readonly ProjectDetailTabContribution[]
  routes?: readonly ExtensionRoute[]
  /** Standalone unauthenticated routes matched before admin auth redirect and AppShell. */
  publicRoutes?: readonly PublicExtensionRoute[]
}

function sortByOrder<T extends { id: string; order?: number }>(items: T[]): T[] {
  return items.sort((a, b) => (a.order ?? 100) - (b.order ?? 100) || a.id.localeCompare(b.id))
}

function matchesCapability(active: ReadonlySet<string>, requirement: ExtensionCapabilityRequirement): boolean {
  if (typeof requirement === 'string') {
    return active.has(requirement)
  }
  return requirement.some((cap) => active.has(cap))
}

function splitPathSegments(raw: string): string[] {
  const withoutQuery = raw.split(/[?#]/, 1)[0] ?? ''
  return withoutQuery.split('/').filter((segment) => segment.length > 0)
}

function decodeSegment(segment: string): string {
  try {
    return decodeURIComponent(segment)
  } catch {
    return segment
  }
}

function matchPattern(pattern: string, path: string): { params: Record<string, string>; staticCount: number } | null {
  const patternSegments = splitPathSegments(pattern)
  const pathSegments = splitPathSegments(path)
  if (patternSegments.length !== pathSegments.length) return null

  const params: Record<string, string> = {}
  let staticCount = 0

  for (let i = 0; i < patternSegments.length; i += 1) {
    const patternSeg = patternSegments[i]
    const pathSeg = pathSegments[i]
    if (patternSeg.startsWith(':') && patternSeg.length > 1) {
      params[patternSeg.slice(1)] = decodeSegment(pathSeg)
    } else if (patternSeg === pathSeg) {
      staticCount += 1
    } else {
      return null
    }
  }

  return { params, staticCount }
}

/**
 * Data-driven WebUI extension registry gated by `/api/v1/capabilities`.
 *
 * Community Edition builds register zero modules and never request optional extension endpoints.
 * External builds inject extension modules at build time via `#webui-extensions`.
 */
export class WebUiExtensionRegistry {
  #modules = new Map<string, WebUiExtensionModule>()

  register(module: WebUiExtensionModule): void {
    for (const key of ['desktopFirstRunGate', 'loginView', 'accountSecuritySlot'] as const) {
      if (module[key] && this[key] && !this.#modules.get(module.id)?.[key])
        throw new Error(`A ${key} is already registered`)
    }
    for (const route of module.publicRoutes ?? []) {
      if (route.matchPrefix && !/^(?:\/[a-zA-Z0-9_-]+)+$/.test(route.pattern)) {
        throw new Error(`Invalid public route prefix: ${route.id}`)
      }
    }
    this.#modules.set(module.id, module)
  }

  unregister(id: string): void {
    this.#modules.delete(id)
  }

  clear(): void {
    this.#modules.clear()
  }

  get loginView(): WebUiExtensionModule['loginView'] {
    for (const mod of this.#modules.values()) if (mod.loginView) return mod.loginView
    return undefined
  }

  get accountSecuritySlot(): WebUiExtensionModule['accountSecuritySlot'] {
    for (const mod of this.#modules.values()) if (mod.accountSecuritySlot) return mod.accountSecuritySlot
    return undefined
  }

  get desktopFirstRunGate(): Component | undefined {
    for (const mod of this.#modules.values()) {
      if (mod.desktopFirstRunGate) return mod.desktopFirstRunGate
    }
    return undefined
  }

  listModuleIds(): string[] {
    return [...this.#modules.keys()].sort()
  }

  hasCapability(capabilities: readonly string[], capability: ExtensionCapabilityRequirement): boolean {
    if (typeof capability === 'string') {
      return capabilities.includes(capability)
    }
    const active = new Set(capabilities)
    return capability.some((cap) => active.has(cap))
  }

  activeNavItems(
    capabilities: readonly string[],
    section?: ExtensionNavSection,
    snapshot?: Readonly<CapabilitiesResponse>,
  ): ExtensionNavItem[] {
    const active = new Set(capabilities)
    const items: ExtensionNavItem[] = []
    for (const mod of this.#modules.values()) {
      for (const item of mod.navItems ?? []) {
        if (!matchesCapability(active, item.capability)) continue
        if (section && item.section !== section) continue
        if (item.permitted && (!snapshot || !item.permitted(snapshot))) continue
        items.push(item)
      }
    }
    return sortByOrder(items)
  }

  activeSettingsGroups(capabilities: readonly string[]): ExtensionSettingsGroup[] {
    const active = new Set(capabilities)
    const groups: ExtensionSettingsGroup[] = []
    for (const mod of this.#modules.values()) {
      for (const group of mod.settingsGroups ?? []) {
        if (!matchesCapability(active, group.capability)) continue
        groups.push(group)
      }
    }
    return sortByOrder(groups)
  }

  activeSlots<S extends ExtensionSlotName>(capabilities: readonly string[], slot: S): TypedSlotContribution<S>[]
  activeSlots(capabilities: readonly string[], slot: SummarySlotName): SummarySlotContribution[]
  activeSlots(capabilities: readonly string[], slot: ExtensionSlotName | SummarySlotName): ExtensionSlotContribution[] {
    const active = new Set(capabilities)
    const contributions: ExtensionSlotContribution[] = []
    for (const mod of this.#modules.values()) {
      for (const contribution of mod.slots ?? []) {
        if (contribution.slot !== slot) continue
        if (!matchesCapability(active, contribution.capability)) continue
        contributions.push(contribution)
      }
    }
    return sortByOrder(contributions)
  }

  activeWorkerDetailTabs(
    capabilities: readonly string[],
    workerCapabilities: readonly string[] = [],
  ): WorkerDetailTabContribution[] {
    const active = new Set(capabilities)
    const activeWorkerCaps = new Set(workerCapabilities)
    const tabs: WorkerDetailTabContribution[] = []
    for (const mod of this.#modules.values()) {
      for (const tab of mod.workerDetailTabs ?? []) {
        if (!matchesCapability(active, tab.capability)) continue
        if (tab.workerCapability !== undefined && !matchesCapability(activeWorkerCaps, tab.workerCapability)) continue
        tabs.push(tab)
      }
    }
    return sortByOrder(tabs)
  }

  activeProjectDetailTabs(capabilities: readonly string[]): ProjectDetailTabContribution[] {
    const active = new Set(capabilities)
    const tabs: ProjectDetailTabContribution[] = []
    for (const mod of this.#modules.values()) {
      for (const tab of mod.projectDetailTabs ?? []) {
        if (!matchesCapability(active, tab.capability)) continue
        tabs.push(tab)
      }
    }
    return sortByOrder(tabs)
  }

  matchRoute(capabilities: readonly string[], path: string): MatchedExtensionRoute | null {
    const active = new Set(capabilities)
    const candidates: Array<{ route: ExtensionRoute; params: Record<string, string>; staticCount: number }> = []
    for (const mod of this.#modules.values()) {
      for (const route of mod.routes ?? []) {
        if (route.capability !== undefined && !matchesCapability(active, route.capability)) continue
        const matched = matchPattern(route.pattern, path)
        if (!matched) continue
        candidates.push({ route, params: matched.params, staticCount: matched.staticCount })
      }
    }
    if (candidates.length === 0) return null
    candidates.sort((a, b) => b.staticCount - a.staticCount || a.route.id.localeCompare(b.route.id))
    const winner = candidates[0]
    return { route: winner.route, params: winner.params }
  }

  /**
   * Matches standalone public routes before admin authentication redirect and AppShell wrapping.
   * When `activeCapabilities` is provided, routes declaring `capability` are gated against it;
   * when omitted (e.g. unauthenticated pre-login routing), registered public routes match by path.
   */
  matchPublicRoute(
    path: string,
    activeCapabilities?: readonly string[],
    isFallbackPage = true,
  ): MatchedExtensionRoute<PublicRouteProps> | null {
    const pathname = path.split(/[?#]/, 1)[0]
    if (/(?:^|\/)(?:\.|%2e){1,2}(?:\/|$)/i.test(pathname)) return null
    let prefix: PublicExtensionRoute | undefined
    const active = activeCapabilities !== undefined ? new Set(activeCapabilities) : null
    const candidates: Array<{
      route: ExtensionRoute<PublicRouteProps>
      params: Record<string, string>
      staticCount: number
    }> = []
    for (const mod of this.#modules.values()) {
      for (const route of mod.publicRoutes ?? []) {
        if (active !== null && route.capability !== undefined && !matchesCapability(active, route.capability)) {
          continue
        }
        if (route.matchPrefix) {
          if (
            isFallbackPage &&
            (!prefix ||
              route.pattern.length > prefix.pattern.length ||
              (route.pattern.length === prefix.pattern.length && route.id.localeCompare(prefix.id) < 0)) &&
            (pathname === route.pattern || pathname.startsWith(`${route.pattern}/`))
          ) {
            prefix = route
          }
          continue
        }
        const matched = matchPattern(route.pattern, path)
        if (!matched) continue
        candidates.push({ route, params: matched.params, staticCount: matched.staticCount })
      }
    }
    if (candidates.length === 0) return prefix ? { route: prefix, params: {} } : null
    candidates.sort((a, b) => b.staticCount - a.staticCount || a.route.id.localeCompare(b.route.id))
    const winner = candidates[0]
    return { route: winner.route, params: winner.params }
  }
}

export const webUiExtensions = new WebUiExtensionRegistry()
