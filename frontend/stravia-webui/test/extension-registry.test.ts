import { describe, expect, test } from 'bun:test'
import type { Component } from 'svelte'
import { bookmarkDestination } from '../src/lib/workspace-bookmarks'
import {
  API_KEY_TOOL_POLICIES_SLOT,
  ensureBuildExtensionsRegistered,
  WEB_SEARCH_FETCH_EXTENSIONS_SLOT,
  WORKER_DETAIL_TABS_SLOT,
  WebUiExtensionRegistry,
} from '#lib/extensions/index.js'

const dummyComponent: Component<object> = () => ({})

describe('WebUiExtensionRegistry', () => {
  test('a project tab bookmark waits for capabilities and never mounts a disabled extension', () => {
    const registry = new WebUiExtensionRegistry()
    registry.register({
      id: 'reports',
      projectDetailTabs: [
        {
          id: 'report',
          view: 'monthly report',
          label: () => 'Reports',
          capability: 'reports',
          component: () => Promise.resolve({ default: dummyComponent }),
        },
      ],
    })
    const url = new URL('https://example.org/projects/team?view=monthly+report#total')
    const route = { id: 'team', task: '' }
    expect(bookmarkDestination(url, route, undefined)).toBeNull()
    expect(bookmarkDestination(url, route, registry.activeProjectDetailTabs([]))).toBe('/projects/team#total')
    expect(bookmarkDestination(url, route, registry.activeProjectDetailTabs(['reports']))).toBe(
      '/projects/team/features?view=monthly+report#total',
    )
  })

  test('public prefixes only cover complete segments on the catch-all page', () => {
    const registry = new WebUiExtensionRegistry()
    const load = () => Promise.resolve({ default: dummyComponent })
    const pattern = '/p'
    registry.register({
      id: 'sample',
      publicRoutes: [
        { id: 'root', pattern, matchPrefix: true, load },
        { id: 'nested', pattern: `${pattern}/docs`, matchPrefix: true, load },
        { id: 'exact', pattern: `${pattern}/:slug`, load },
      ],
    })
    expect(registry.matchPublicRoute(pattern)?.route.id).toBe('root')
    expect(registry.matchPublicRoute(`${pattern}/demo/login`)?.route.id).toBe('root')
    expect(registry.matchPublicRoute(`${pattern}/docs/start`)?.route.id).toBe('nested')
    expect(registry.matchPublicRoute(`${pattern}/docs`)?.route.id).toBe('exact')
    for (const segment of ['.', '..', '%2e', '.%2E']) {
      expect(registry.matchPublicRoute(`${pattern}/${segment}/admin`)).toBeNull()
    }
    registry.register({ id: 'tie', publicRoutes: [{ id: 'first', pattern, matchPrefix: true, load }] })
    expect(registry.matchPublicRoute(pattern)?.route.id).toBe('first')
    for (const path of ['/projects', '/providers', '/login', '/cli/authorize', '/setup', '/']) {
      expect(registry.matchPublicRoute(path)).toBeNull()
    }
    for (const path of ['/login', '/cli/authorize', '/setup', '/admin']) {
      registry.register({
        id: 'collision',
        publicRoutes: [{ id: 'collision', pattern: path, matchPrefix: true, load }],
      })
      expect(registry.matchPublicRoute(path, undefined, false)).toBeNull()
    }
  })

  test('rejects unsafe public prefixes before registration', () => {
    const registry = new WebUiExtensionRegistry()
    for (const pattern of ['', '/', 'relative', '//host', '/a/..', '/a..b', '/%2e%2e', '/:any', '/a?b', '/a#b']) {
      expect(() =>
        registry.register({
          id: 'unsafe',
          publicRoutes: [
            { id: 'bad', pattern, matchPrefix: true, load: () => Promise.resolve({ default: dummyComponent }) },
          ],
        }),
      ).toThrow('Invalid public route prefix')
    }
    expect(registry.listModuleIds()).toEqual([])
  })

  test('authentication slots are unique and permission gates require a snapshot', () => {
    const registry = new WebUiExtensionRegistry()
    const load = () => Promise.resolve({ default: dummyComponent })
    registry.register({
      id: 'identity',
      loginView: load,
      accountSecuritySlot: load,
      navItems: [
        {
          id: 'tools',
          capability: 'tools',
          section: 'system',
          label: () => 'Tools',
          href: '/ext/tools',
          permitted: (data) => data.permissions?.includes('platform:manage') === true,
        },
      ],
    })
    expect(registry.loginView).toBe(load)
    expect(registry.accountSecuritySlot).toBe(load)
    expect(() => registry.register({ id: 'other', loginView: load })).toThrow('loginView')
    expect(() => registry.register({ id: 'other', accountSecuritySlot: load })).toThrow('accountSecuritySlot')
    const snapshot = {
      edition: 'ce' as const,
      capabilities: ['tools'],
      auth_mode: 'custom',
      license_tier: null,
      license_status: null,
      degraded_reason: null,
    }
    expect(registry.activeNavItems(['tools'])).toEqual([])
    expect(registry.activeNavItems(['tools'], 'system', snapshot)).toEqual([])
    expect(
      registry.activeNavItems(['tools'], 'system', { ...snapshot, permissions: ['platform:manage'] }),
    ).toHaveLength(1)
  })

  test('desktop startup can resolve a gate before capabilities are available', () => {
    const registry = new WebUiExtensionRegistry()
    registry.register({ id: 'other' })
    expect(registry.desktopFirstRunGate).toBeUndefined()
    registry.register({ id: 'desktop', desktopFirstRunGate: dummyComponent })
    expect(registry.desktopFirstRunGate).toBe(dummyComponent)
    expect(() => registry.register({ id: 'other', desktopFirstRunGate: dummyComponent })).toThrow('desktopFirstRunGate')
    registry.register({ id: 'desktop', desktopFirstRunGate: dummyComponent })
    registry.unregister('desktop')
    expect(registry.desktopFirstRunGate).toBeUndefined()
  })

  test('CE build entry registers zero modules', () => {
    const registry = ensureBuildExtensionsRegistered()
    expect(registry.listModuleIds()).toEqual([])
    expect(registry.activeNavItems(['license_status'])).toEqual([])
    expect(registry.activeSettingsGroups(['license_status'])).toEqual([])
    expect(registry.matchRoute(['audit_log', 'compliance_export'], '/reports')).toBeNull()
  })

  test('filters nav items, settings groups, and slots by active capabilities and orders deterministically', () => {
    const registry = new WebUiExtensionRegistry()
    registry.register({
      id: 'commercial-license',
      navItems: [
        {
          id: 'ee-audit',
          capability: 'audit_log',
          section: 'monitor',
          href: '/audit',
          label: () => 'Audit Log',
          order: 20,
        },
        {
          id: 'ee-license',
          capability: 'license_status',
          section: 'system',
          href: '/settings?view=license',
          label: () => 'License',
          order: 10,
        },
      ],
      settingsGroups: [{ id: 'license', capability: 'license_status', label: () => 'License', order: 50 }],
      slots: [
        {
          id: 'settings-license-banner',
          slot: 'settings:general:top',
          capability: 'license_status',
          title: () => 'Commercial License',
          order: 10,
        },
      ],
    })

    // CE capabilities: nothing active
    expect(registry.activeNavItems([])).toEqual([])
    expect(registry.activeSettingsGroups([])).toEqual([])
    expect(registry.activeSlots([], 'settings:general:top')).toEqual([])

    // Commercial with only license_status enabled
    expect(registry.activeNavItems(['license_status']).map((i) => i.id)).toEqual(['ee-license'])
    expect(registry.activeNavItems(['license_status'], 'monitor')).toEqual([])
    expect(registry.activeNavItems(['license_status'], 'system').map((i) => i.id)).toEqual(['ee-license'])
    expect(registry.activeSettingsGroups(['license_status']).map((g) => g.id)).toEqual(['license'])
    expect(registry.activeSlots(['license_status'], 'settings:general:top').map((s) => s.id)).toEqual([
      'settings-license-banner',
    ])

    // Unregister removes module cleanly
    registry.unregister('commercial-license')
    expect(registry.listModuleIds()).toEqual([])
  })

  test('supports array capability matching (ANY active capability matches)', () => {
    const registry = new WebUiExtensionRegistry()
    registry.register({
      id: 'commercial-reports',
      navItems: [
        {
          id: 'reports-hub',
          capability: ['audit_log', 'compliance_export'],
          section: 'advanced',
          href: '/ext/reports',
          label: () => 'Reports',
          order: 10,
        },
      ],
      settingsGroups: [
        { id: 'reports-settings', capability: ['audit_log', 'compliance_export'], label: () => 'Report Settings' },
      ],
      slots: [
        {
          id: 'reports-panel',
          slot: API_KEY_TOOL_POLICIES_SLOT,
          capability: ['audit_log', 'compliance_export'],
          component: () => Promise.resolve({ default: dummyComponent }),
          order: 10,
        },
      ],
    })

    expect(registry.hasCapability(['audit_log'], ['audit_log', 'compliance_export'])).toBe(true)
    expect(registry.hasCapability(['compliance_export'], ['audit_log', 'compliance_export'])).toBe(true)
    expect(registry.hasCapability(['other'], ['audit_log', 'compliance_export'])).toBe(false)
    expect(registry.hasCapability([], ['audit_log', 'compliance_export'])).toBe(false)

    expect(registry.activeNavItems([])).toEqual([])
    expect(registry.activeNavItems(['audit_log'], 'advanced').map((i) => i.id)).toEqual(['reports-hub'])
    expect(registry.activeNavItems(['compliance_export'], 'advanced').map((i) => i.id)).toEqual(['reports-hub'])
    expect(registry.activeSettingsGroups(['compliance_export']).map((g) => g.id)).toEqual(['reports-settings'])

    const slots = registry.activeSlots(['audit_log'], API_KEY_TOOL_POLICIES_SLOT)
    expect(slots.map((s) => s.id)).toEqual(['reports-panel'])
    expect(typeof slots[0]?.component).toBe('function')
  })

  test('matches exact and parameterized routes with capability gating and static precedence', () => {
    const registry = new WebUiExtensionRegistry()
    registry.register({
      id: 'commercial-reports',
      routes: [
        {
          id: 'reports-overview',
          pattern: '/reports',
          capability: ['audit_log', 'compliance_export'],
          load: () => Promise.resolve({ default: dummyComponent }),
          breadcrumbLabel: () => 'Reports',
        },
        {
          id: 'reports-item-detail',
          pattern: '/reports/items/:id',
          capability: ['audit_log', 'compliance_export'],
          load: () => Promise.resolve({ default: dummyComponent }),
          breadcrumbLabel: () => 'Report details',
        },
        {
          id: 'reports-item-new',
          pattern: '/reports/items/new',
          capability: ['audit_log', 'compliance_export'],
          load: () => Promise.resolve({ default: dummyComponent }),
        },
        {
          id: 'reports-group-detail',
          pattern: '/reports/groups/:id',
          capability: ['audit_log', 'compliance_export'],
          load: () => Promise.resolve({ default: dummyComponent }),
          breadcrumbLabel: () => 'Group details',
        },
      ],
    })

    // Unlicensed rejected
    expect(registry.matchRoute([], '/reports')).toBeNull()
    expect(registry.matchRoute(['unrelated_cap'], '/reports/items/item-1')).toBeNull()

    // Exact match
    const overview = registry.matchRoute(['audit_log'], '/reports')
    expect(overview?.route.id).toBe('reports-overview')
    expect(overview?.params).toEqual({})

    // Parameterized match with URL decoding
    const itemDetail = registry.matchRoute(['compliance_export'], '/reports/items/item%201')
    expect(itemDetail?.route.id).toBe('reports-item-detail')
    expect(itemDetail?.params).toEqual({ id: 'item 1' })

    const groupDetail = registry.matchRoute(['audit_log'], '/reports/groups/grp-42')
    expect(groupDetail?.route.id).toBe('reports-group-detail')
    expect(groupDetail?.params).toEqual({ id: 'grp-42' })

    // Static segment takes precedence over `:id`
    const itemNew = registry.matchRoute(['audit_log'], '/reports/items/new')
    expect(itemNew?.route.id).toBe('reports-item-new')
    expect(itemNew?.params).toEqual({})

    // Unknown path returns null
    expect(registry.matchRoute(['audit_log'], '/reports/unknown/path')).toBeNull()
  })

  test('supports web-search:fetch-extensions slot contract without registering anything in CE', () => {
    const registry = ensureBuildExtensionsRegistered()
    expect(WEB_SEARCH_FETCH_EXTENSIONS_SLOT).toBe('web-search:fetch-extensions')
    expect(registry.activeSlots(['web_fetch_ext'], WEB_SEARCH_FETCH_EXTENSIONS_SLOT)).toEqual([])

    const custom = new WebUiExtensionRegistry()
    custom.register({
      id: 'ext-fetch',
      slots: [
        {
          id: 'fetch-ext-panel',
          slot: WEB_SEARCH_FETCH_EXTENSIONS_SLOT,
          capability: 'web_fetch_ext',
          component: () => Promise.resolve({ default: dummyComponent }),
          order: 10,
        },
      ],
    })
    expect(custom.activeSlots([], WEB_SEARCH_FETCH_EXTENSIONS_SLOT)).toEqual([])
    expect(custom.activeSlots(['web_fetch_ext'], WEB_SEARCH_FETCH_EXTENSIONS_SLOT).map((s) => s.id)).toEqual([
      'fetch-ext-panel',
    ])
  })

  test('supports publicRoutes, worker-detail:tabs, and api-key:tool-policies seams with zero CE entries', () => {
    const ceRegistry = ensureBuildExtensionsRegistered()
    expect(WORKER_DETAIL_TABS_SLOT).toBe('worker-detail:tabs')
    expect(API_KEY_TOOL_POLICIES_SLOT).toBe('api-key:tool-policies')
    expect(ceRegistry.matchPublicRoute('/public/demo')).toBeNull()
    expect(ceRegistry.activeWorkerDetailTabs(['worker_ext'], ['cap_a'])).toEqual([])
    expect(ceRegistry.activeSlots(['worker_ext'], WORKER_DETAIL_TABS_SLOT)).toEqual([])
    expect(ceRegistry.activeSlots(['tool_ext'], API_KEY_TOOL_POLICIES_SLOT)).toEqual([])

    const custom = new WebUiExtensionRegistry()
    custom.register({
      id: 'sample-plugin',
      publicRoutes: [
        { id: 'public-item', pattern: '/public/:slug', load: () => Promise.resolve({ default: dummyComponent }) },
        { id: 'public-static', pattern: '/public/health', load: () => Promise.resolve({ default: dummyComponent }) },
        {
          id: 'public-gated',
          pattern: '/gated/:id',
          capability: 'public_portal',
          load: () => Promise.resolve({ default: dummyComponent }),
        },
      ],
      workerDetailTabs: [
        {
          id: 'worker-ext-tab-a',
          view: 'ext-a',
          capability: 'worker_ext',
          workerCapability: 'custom_engine',
          label: () => 'Custom Engine',
          order: 20,
          component: () => Promise.resolve({ default: dummyComponent }),
        },
        {
          id: 'worker-ext-tab-b',
          view: 'ext-b',
          capability: 'worker_ext',
          label: () => 'Diagnostics',
          order: 10,
          component: () => Promise.resolve({ default: dummyComponent }),
        },
      ],
      slots: [
        {
          id: 'tool-policies-panel',
          slot: API_KEY_TOOL_POLICIES_SLOT,
          capability: 'tool_ext',
          component: () => Promise.resolve({ default: dummyComponent }),
          order: 10,
        },
        {
          id: 'worker-tabs-extra',
          slot: WORKER_DETAIL_TABS_SLOT,
          capability: 'worker_ext',
          component: () => Promise.resolve({ default: dummyComponent }),
          order: 10,
        },
      ],
    })

    // publicRoutes match before auth (capabilities omitted) and honor static precedence
    expect(custom.matchPublicRoute('/public/health')?.route.id).toBe('public-static')
    const matchedSlug = custom.matchPublicRoute('/public/hello%20world')
    expect(matchedSlug?.route.id).toBe('public-item')
    expect(matchedSlug?.params).toEqual({ slug: 'hello world' })
    expect(custom.matchPublicRoute('/gated/42')?.route.id).toBe('public-gated')
    expect(custom.matchPublicRoute('/gated/42', [])).toBeNull()
    expect(custom.matchPublicRoute('/gated/42', ['public_portal'])?.params).toEqual({ id: '42' })

    // workerDetailTabs filter by both platform capability and optional workerCapability, sorted by order
    expect(custom.activeWorkerDetailTabs([], ['custom_engine'])).toEqual([])
    expect(custom.activeWorkerDetailTabs(['worker_ext'], []).map((t) => t.id)).toEqual(['worker-ext-tab-b'])
    expect(custom.activeWorkerDetailTabs(['worker_ext'], ['custom_engine']).map((t) => t.id)).toEqual([
      'worker-ext-tab-b',
      'worker-ext-tab-a',
    ])

    // Slot seams activate only when capability is present
    expect(custom.activeSlots([], API_KEY_TOOL_POLICIES_SLOT)).toEqual([])
    expect(custom.activeSlots(['tool_ext'], API_KEY_TOOL_POLICIES_SLOT).map((s) => s.id)).toEqual([
      'tool-policies-panel',
    ])
    expect(custom.activeSlots(['worker_ext'], WORKER_DETAIL_TABS_SLOT).map((s) => s.id)).toEqual(['worker-tabs-extra'])
  })
})
