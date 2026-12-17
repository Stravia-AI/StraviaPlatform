import { describe, expect, test } from 'bun:test'

import {
  buildRouteTargets,
  checkGroupThinkingCompatibility,
  commonGroupEffortSupport,
  countDistinctTargetAccounts,
  createRouteTarget,
  createRouteTargetForms,
  filterBatchAddCandidates,
  groupLaneTargetsByModel,
  groupModelAlternatives,
  hasOtherSameTypeProvidersForModel,
  inheritGroupConfigForNewTarget,
  mergeLaneIntoUpper,
  mergeThinkingDefaults,
  millisecondsToSeconds,
  moveModelGroupToDock,
  moveModelGroupToInsertion,
  moveModelGroupToLane,
  moveRouteTargetToDock,
  moveRouteTargetToInsertion,
  moveRouteTargetToLane,
  moveTargetToLaneWithInheritance,
  planRouteTargetInsertion,
  priorityLanes,
  reorderRouteTargetBefore,
  routeSupportedThinkingLevels,
  sameTypeProvidersForBatchAdd,
  secondsToMilliseconds,
  serializeRouteTarget,
  setTargetConfigMode,
  stepModelGroup,
  stepTargetSplitMerge,
  summarizeTargetGroupConfig,
  swapAdjacentLanes,
  targetGroupProviderType,
  THINKING_LEVELS,
  updateModelGroupConfig,
  type RouteTargetForm,
} from '../src/lib/components/route-targets-form'
import type { Provider, ProviderModelSummary, Route, ThinkingLevel, ThinkingLevelMapping } from '../src/lib/types'

function routeWithTargets(): Route {
  return {
    id: 'route-id',
    purpose: 'inference',
    web_search_bound: false,
    model_id: 'route',
    display_name: null,
    balance: 'traffic_equalization',
    target_provider: 'provider-a',
    target_model: 'model-a',
    is_enabled: true,
    created_at: '',
    supported_thinking_levels: [],
    supports_remote_compaction: false,
    targets: [
      {
        id: 'target-b',
        backend_kind: 'provider',
        purpose_mismatch: false,
        route_purposes: ['inference'],
        model_id: 'route-id',
        provider_id: 'provider-b',
        model: 'model-b',
        enabled: true,
        priority: 100_000,
        first_token_timeout_ms: 90_000,
        target_retry_budget: 2,
        target_cooldown_ms: 180_000,
        created_at: '',
        thinking_level_map: [],
      },
      {
        id: 'target-a',
        backend_kind: 'provider',
        purpose_mismatch: false,
        route_purposes: ['inference'],
        model_id: 'route-id',
        provider_id: 'provider-a',
        model: 'model-a',
        enabled: false,
        priority: 0,
        first_token_timeout_ms: 60_000,
        target_retry_budget: 5,
        target_cooldown_ms: 120_000,
        created_at: '',
        thinking_level_map: [],
      },
    ],
  }
}

describe('route targets form', () => {
  test('restores enabled state and displays failure durations in seconds', () => {
    const targets = createRouteTargetForms(routeWithTargets(), '', '')
    const added = createRouteTarget(targets)

    expect(targets.map((target) => target.id)).toEqual(['target-b', 'target-a'])
    expect(targets[0]).toMatchObject({
      priority: 100_000,
      enabled: true,
      firstTokenTimeoutSeconds: 90,
      targetRetryBudget: 2,
      targetCooldownSeconds: 180,
    })
    expect(targets.map((target) => target.key)).toEqual(['target-1', 'target-2'])
    expect(added.key).toBe('target-3')
    expect(added).toMatchObject({
      enabled: false,
      priority: 0,
      firstTokenTimeoutSeconds: 120,
      targetRetryBudget: 5,
      targetCooldownSeconds: 120,
    })
  })

  test('creating a target does not freeze generated thinking defaults', () => {
    const target = createRouteTarget([], {
      providerId: 'provider-a',
      model: 'model-a',
      enabled: true,
      thinkingLevelMap: [
        { level: 'medium', control: { type: 'effort', value: 'medium' }, source: 'generated' },
        { level: 'high', control: { type: 'effort', value: 'high' }, source: 'overridden' },
      ],
    })
    expect(buildRouteTargets([target]).targets[0].thinking_level_map?.map((row) => row.level)).toEqual(['high'])
    target.persisted = true
    expect(buildRouteTargets([target]).targets[0].thinking_level_map?.map((row) => row.level)).toEqual([
      'medium',
      'high',
    ])
  })

  test('a sparse model refresh fills defaults without losing manual efforts or hidden levels', () => {
    const target = createRouteTarget([], {
      providerId: 'provider-a',
      model: 'model-a',
      enabled: true,
      thinkingLevelMap: [
        { level: 'off', control: { type: 'hidden' }, source: 'overridden' },
        { level: 'high', control: { type: 'effort', value: 'deep' }, source: 'overridden' },
        { level: 'max', control: { type: 'effort', value: 'max' }, source: 'generated' },
      ],
    })
    target.thinkingLevelMap = mergeThinkingDefaults(target.thinkingLevelMap, [
      { level: 'medium', control: { type: 'effort', value: 'medium' }, source: 'generated' },
      { level: 'high', control: { type: 'hidden' }, source: 'generated' },
    ])
    expect(routeSupportedThinkingLevels([target])).toEqual(['medium', 'high'])
    expect(buildRouteTargets([target]).targets[0].thinking_level_map).toEqual([
      { level: 'off', control: { type: 'hidden' }, source: 'overridden' },
      { level: 'high', control: { type: 'effort', value: 'deep' }, source: 'overridden' },
    ])
  })

  test('groups enabled targets by descending signed priority', () => {
    const targets = createRouteTargetForms(routeWithTargets(), '', '')
    const peer = createRouteTarget(targets, {
      providerId: 'provider-c',
      model: 'model-c',
      enabled: true,
      priority: 100_000,
    })
    targets.push(peer)

    expect(
      priorityLanes(targets).map((lane) => ({
        priority: lane.priority,
        keys: lane.targets.map((target) => target.key),
      })),
    ).toEqual([{ priority: 100_000, keys: ['target-1', 'target-3'] }])
  })

  test('keeps same-lane layout order out of the write payload', () => {
    const targets = createRouteTargetForms(routeWithTargets(), '', '')
    targets[1].enabled = true
    targets[1].priority = targets[0].priority

    expect(reorderRouteTargetBefore(targets, 'target-2', 'target-1')).toBe(true)
    expect(priorityLanes(targets)[0].targets.map((target) => target.key)).toEqual(['target-2', 'target-1'])
    const payload = buildRouteTargets(targets).targets
    expect(
      payload.map((target) => (target.backend_kind === 'provider' ? target.provider_id : target.worker_id)),
    ).toEqual(['provider-b', 'provider-a'])
    expect(payload.every((target) => !('id' in target))).toBe(true)
  })

  test('moves targets into lanes and creates top and bottom priorities', () => {
    const targets = createRouteTargetForms(routeWithTargets(), '', '')
    expect(moveRouteTargetToLane(targets, 'target-2', 100_000)).toBe(true)
    expect(targets[1]).toMatchObject({ enabled: true, priority: 100_000 })

    targets[1].enabled = false
    expect(planRouteTargetInsertion(targets, 'target-2', { position: 'top' })?.priority).toBe(100_001)
    expect(moveRouteTargetToInsertion(targets, 'target-2', { position: 'top' })).toBe(true)
    expect(targets[1]).toMatchObject({ enabled: true, priority: 100_001 })
    expect(targets[0].priority).toBe(100_000)

    expect(moveRouteTargetToInsertion(targets, 'target-2', { position: 'bottom' })).toBe(true)
    expect(targets[1].priority).toBe(99_999)
    expect(targets[0].priority).toBe(100_000)
  })

  test('inserts a target between lanes using an available priority', () => {
    const targets = [createRouteTarget([], { providerId: 'provider-a', model: 'model-a', enabled: true, priority: 10 })]
    targets.push(createRouteTarget(targets, { providerId: 'provider-b', model: 'model-b', enabled: true, priority: 0 }))
    targets.push(
      createRouteTarget(targets, { providerId: 'provider-c', model: 'model-c', enabled: false, priority: -20 }),
    )
    const insertion = { position: 'between' as const, upperPriority: 10, lowerPriority: 0 }

    expect(planRouteTargetInsertion(targets, 'target-3', insertion)?.priority).toBe(5)
    expect(moveRouteTargetToInsertion(targets, 'target-3', insertion)).toBe(true)
    expect(targets.map((target) => target.priority)).toEqual([10, 0, 5])
  })

  test('opens space between adjacent lanes without changing their order', () => {
    const targets = [createRouteTarget([], { providerId: 'provider-a', model: 'model-a', enabled: true, priority: 1 })]
    targets.push(createRouteTarget(targets, { providerId: 'provider-b', model: 'model-b', enabled: true, priority: 0 }))
    targets.push(
      createRouteTarget(targets, { providerId: 'provider-c', model: 'model-c', enabled: true, priority: -4 }),
    )
    targets.push(
      createRouteTarget(targets, { providerId: 'provider-d', model: 'model-d', enabled: false, priority: 12 }),
    )
    const insertion = { position: 'between' as const, upperPriority: 1, lowerPriority: 0 }

    expect(planRouteTargetInsertion(targets, 'target-4', insertion)?.priority).toBe(0)
    expect(moveRouteTargetToInsertion(targets, 'target-4', insertion)).toBe(true)
    expect(targets.map((target) => target.priority)).toEqual([1, -1, -5, 0])
    expect(priorityLanes(targets).map((lane) => lane.priority)).toEqual([1, 0, -1, -5])
  })

  test('uses saved priority for the first lane and protects the last enabled target', () => {
    const targets = createRouteTargetForms(routeWithTargets(), '', '')
    targets[0].enabled = false
    targets[1].priority = -7

    expect(moveRouteTargetToInsertion(targets, 'target-2', { position: 'top' })).toBe(true)
    expect(targets[1]).toMatchObject({ enabled: true, priority: -7 })
    expect(moveRouteTargetToDock(targets, 'target-2')).toBe(false)
    expect(targets[1].enabled).toBe(true)
  })

  test('rejects incomplete activation and i32 edge overflow', () => {
    const targets = [
      createRouteTarget([], { providerId: 'provider-a', model: 'model-a', enabled: true, priority: i32Max }),
    ]
    targets.push(createRouteTarget(targets, { enabled: false }))
    expect(moveRouteTargetToLane(targets, 'target-2', 0)).toBe(false)
    targets[1].providerId = 'provider-b'
    targets[1].model = 'model-b'
    expect(moveRouteTargetToInsertion(targets, 'target-2', { position: 'top' })).toBe(false)
  })

  test('converts seconds and milliseconds with millisecond precision', () => {
    expect(millisecondsToSeconds(60_000)).toBe(60)
    expect(secondsToMilliseconds(0.5)).toBe(500)
    expect(secondsToMilliseconds(0)).toBe(0)
    expect(secondsToMilliseconds(1.234)).toBe(1234)
    expect(secondsToMilliseconds(1.2344)).toBeUndefined()
  })

  test('accepts signed i32 priorities and rejects invalid controls', () => {
    const targets = createRouteTargetForms(undefined, 'provider-a', 'model-a')
    targets[0].priority = -1
    expect(buildRouteTargets(targets).error).toBeUndefined()
    targets[0].priority = i32Min
    expect(buildRouteTargets(targets).error).toBeUndefined()
    targets[0].priority = i32Max
    expect(buildRouteTargets(targets).error).toBeUndefined()
    targets[0].priority = i32Max + 1
    expect(buildRouteTargets(targets).error).toBe('invalid-priority')
    targets[0].priority = 0
    targets[0].targetRetryBudget = -1
    expect(buildRouteTargets(targets).error).toBe('invalid-retry-budget')
  })

  test('requires at least one enabled complete target', () => {
    const targets = createRouteTargetForms(undefined, 'provider-a', 'model-a')
    targets[0].enabled = false
    expect(buildRouteTargets(targets).error).toBe('no-enabled-target')
  })

  test('supported thinking levels are the union across enabled targets in canonical order', () => {
    expect(routeSupportedThinkingLevels([])).toEqual([])

    const map = (hidden: ThinkingLevel[]): ThinkingLevelMapping[] =>
      THINKING_LEVELS.map((level) => ({
        level,
        control: hidden.includes(level) ? { type: 'hidden' } : { type: 'effort', value: level },
        source: 'generated',
      }))
    const targets = [
      createRouteTarget([], {
        providerId: 'provider-a',
        model: 'model-a',
        enabled: true,
        thinkingLevelMap: map(['max']),
      }),
    ]
    targets.push(
      createRouteTarget(targets, {
        providerId: 'provider-b',
        model: 'model-b',
        enabled: true,
        thinkingLevelMap: map(['xhigh', 'max']),
      }),
    )

    // 'xhigh' is offered by provider-a alone; 'max' by neither.
    expect(routeSupportedThinkingLevels(targets)).toEqual(['off', 'minimal', 'low', 'medium', 'high', 'xhigh'])

    targets[0].enabled = false
    expect(routeSupportedThinkingLevels(targets)).toEqual(['off', 'minimal', 'low', 'medium', 'high'])

    targets[1].enabled = false
    expect(routeSupportedThinkingLevels(targets)).toEqual([])
  })

  test('groups targets by model, updates shared members while protecting custom, and supports overwrite', () => {
    const map = (value: string): ThinkingLevelMapping[] =>
      THINKING_LEVELS.map((level) => ({
        level,
        control: level === 'medium' ? { type: 'effort', value } : { type: 'hidden' },
        source: 'overridden',
      }))

    const targets: RouteTargetForm[] = []
    targets.push(
      createRouteTarget(targets, {
        providerId: 'p1',
        model: 'gemini-4-neon',
        enabled: true,
        priority: 10,
        firstTokenTimeoutSeconds: 300,
        targetRetryBudget: 5,
        targetCooldownSeconds: 120,
        configMode: 'shared',
        thinkingLevelMap: map('medium'),
      }),
    )
    targets.push(
      createRouteTarget(targets, {
        providerId: 'p2',
        model: 'gemini-4-neon',
        enabled: true,
        priority: 10,
        firstTokenTimeoutSeconds: 300,
        targetRetryBudget: 5,
        targetCooldownSeconds: 120,
        configMode: 'shared',
        thinkingLevelMap: map('medium'),
      }),
    )
    targets.push(
      createRouteTarget(targets, {
        providerId: 'p3',
        model: 'gemini-4-neon',
        enabled: true,
        priority: 10,
        firstTokenTimeoutSeconds: 60,
        targetRetryBudget: 3,
        targetCooldownSeconds: 90,
        configMode: 'custom',
        thinkingLevelMap: map('low'),
      }),
    )
    targets.push(
      createRouteTarget(targets, {
        providerId: 'p4',
        model: 'claude-4-6-opus',
        enabled: true,
        priority: 10,
        configMode: 'shared',
      }),
    )

    const groups = groupLaneTargetsByModel(targets, { enabled: true, priority: 10 })
    expect(groups.map((group) => [group.model, group.sharedTargets.length, group.customTargets.length])).toEqual([
      ['gemini-4-neon', 2, 1],
      ['claude-4-6-opus', 1, 0],
    ])
    expect(summarizeTargetGroupConfig(groups[0].sharedConfig)).toEqual({
      timeoutSeconds: 300,
      retryBudget: 5,
      cooldownSeconds: 120,
      enabledThinkingLevels: ['medium'],
    })

    const nextConfig = {
      firstTokenTimeoutSeconds: 180,
      targetRetryBudget: 4,
      targetCooldownSeconds: 60,
      thinkingLevelMap: map('high'),
    }
    const partial = updateModelGroupConfig(targets, { enabled: true, priority: 10 }, 'gemini-4-neon', nextConfig)
    expect(partial).toEqual({ updatedCount: 2, overwrittenCustomCount: 0 })
    expect(targets[0].firstTokenTimeoutSeconds).toBe(180)
    expect(targets[1].firstTokenTimeoutSeconds).toBe(180)
    expect(targets[2].firstTokenTimeoutSeconds).toBe(60)
    expect(targets[2].configMode).toBe('custom')

    const syncedBack = setTargetConfigMode(targets, targets[2].key, 'shared')
    expect(syncedBack).toEqual({ ok: true, syncedFromGroup: true })
    expect(targets[2].firstTokenTimeoutSeconds).toBe(180)
    expect(targets[2].targetRetryBudget).toBe(4)

    targets[2].configMode = 'custom'
    targets[2].firstTokenTimeoutSeconds = 45
    const overwrite = updateModelGroupConfig(
      targets,
      { enabled: true, priority: 10 },
      'gemini-4-neon',
      { ...nextConfig, firstTokenTimeoutSeconds: 240 },
      { overwriteCustom: true },
    )
    expect(overwrite).toEqual({ updatedCount: 3, overwrittenCustomCount: 1 })
    expect(targets.map((target) => target.configMode)).toEqual(['shared', 'shared', 'shared', 'shared'])
    expect(targets[2].firstTokenTimeoutSeconds).toBe(240)

    const added = createRouteTarget(targets, { providerId: 'p5', model: 'gemini-4-neon', enabled: true, priority: 10 })
    expect(inheritGroupConfigForNewTarget(targets, added, { enabled: true, priority: 10 })).toBe(true)
    expect(added.firstTokenTimeoutSeconds).toBe(240)
    expect(added.configMode).toBe('shared')

    const payload = buildRouteTargets(targets)
    expect(payload.error).toBeUndefined()
    expect(payload.targets.map((target) => target.config_mode)).toEqual(['shared', 'shared', 'shared', 'shared'])
  })

  test('layer swap, merge into upper, split-merge step, and whole-group moves preserve invariants', () => {
    const targets: RouteTargetForm[] = []
    targets.push(
      createRouteTarget(targets, {
        providerId: 'p1',
        model: 'model-a',
        enabled: true,
        priority: 2,
        firstTokenTimeoutSeconds: 300,
        configMode: 'shared',
      }),
    )
    targets.push(
      createRouteTarget(targets, {
        providerId: 'p2',
        model: 'model-b',
        enabled: true,
        priority: 2,
        firstTokenTimeoutSeconds: 200,
        configMode: 'shared',
      }),
    )
    targets.push(
      createRouteTarget(targets, {
        providerId: 'p3',
        model: 'model-a',
        enabled: true,
        priority: 1,
        firstTokenTimeoutSeconds: 90,
        configMode: 'shared',
      }),
    )
    targets.push(
      createRouteTarget(targets, {
        providerId: 'p4',
        model: 'model-a',
        enabled: true,
        priority: 1,
        firstTokenTimeoutSeconds: 45,
        configMode: 'custom',
      }),
    )

    // Split p2 down out of lane 2, then merge it back up: strictly reversible.
    const split = stepTargetSplitMerge(targets, targets[1].key, 'down')
    expect(split.ok).toBe(true)
    expect(split.action).toBe('split-down')
    expect(priorityLanes(targets).length).toBe(3)

    const mergedBack = stepTargetSplitMerge(targets, targets[1].key, 'up')
    expect(mergedBack.ok).toBe(true)
    expect(mergedBack.action).toBe('merge-up')
    expect(priorityLanes(targets).length).toBe(2)

    // Swap top & bottom lanes.
    const lanesBefore = priorityLanes(targets)
    expect(swapAdjacentLanes(targets, lanesBefore[0].priority, lanesBefore[1].priority)).toBe(true)
    expect(priorityLanes(targets)[0].targets.map((t) => t.providerId)).toEqual(['p3', 'p4'])

    // Swap back, then merge lower lane into upper: shared p3 inherits upper model-a's 300s, custom p4 keeps 45s!
    const lanesSwapped = priorityLanes(targets)
    expect(swapAdjacentLanes(targets, lanesSwapped[0].priority, lanesSwapped[1].priority)).toBe(true)
    const lanesRestored = priorityLanes(targets)
    const merged = mergeLaneIntoUpper(targets, lanesRestored[1].priority, lanesRestored[0].priority)
    expect(merged).toEqual({ moved: 2, syncedShared: 1 })
    expect(targets[2].firstTokenTimeoutSeconds).toBe(300)
    expect(targets[3].firstTokenTimeoutSeconds).toBe(45)
    expect(targets[3].configMode).toBe('custom')

    // Whole model-a group steps down into its own new lane, keeping custom p4 intact.
    const groupKeys = [targets[0].key, targets[2].key, targets[3].key]
    const groupStep = stepModelGroup(targets, groupKeys, 'down')
    expect(groupStep.ok).toBe(true)
    expect(groupStep.action).toBe('split-down')
    expect(priorityLanes(targets).length).toBe(2)
    expect(targets[3].firstTokenTimeoutSeconds).toBe(45)

    // Whole group move into top lane & insertion & dock protection.
    const topPriority = priorityLanes(targets)[0].priority
    expect(moveModelGroupToLane(targets, groupKeys, topPriority).ok).toBe(true)
    expect(moveModelGroupToInsertion(targets, groupKeys, { position: 'bottom' })).toBe(true)
    expect(moveModelGroupToDock(targets, groupKeys)).toBe(true)
    // Cannot dock the last remaining enabled target p2.
    expect(moveModelGroupToDock(targets, [targets[1].key])).toBe(false)

    // Single target lane move inherits destination shared peer config.
    const singleMove = moveTargetToLaneWithInheritance(targets, targets[2].key, topPriority)
    expect(singleMove).toEqual({ ok: true, inheritedFromGroup: false })
  })

  test('checks cross-member thinking effort intersection and compatibility warnings', () => {
    const members = [
      {
        label: 'Account A',
        context: { protocol: 'anthropic-messages', reasoningEfforts: ['low', 'medium', 'high', 'max'] },
      },
      { label: 'Account B', context: { protocol: 'anthropic-messages', reasoningEfforts: ['low', 'medium', 'high'] } },
    ]
    const support = commonGroupEffortSupport(members)
    expect(support.common).toEqual(['low', 'medium', 'high'])
    expect(support.differences).toEqual([{ label: 'Account B', missing: ['max'] }])

    const issues = checkGroupThinkingCompatibility(members, [
      { level: 'high', control: { type: 'effort', value: 'high' }, source: 'generated' },
      { level: 'max', control: { type: 'effort', value: 'max' }, source: 'overridden' },
    ])
    expect(issues).toEqual([{ level: 'max', effort: 'max', incompatibleMembers: ['Account B'] }])
  })

  test('counts distinct non-empty provider accounts across model groups in a layer', () => {
    const targets: RouteTargetForm[] = []
    targets.push(
      createRouteTarget(targets, { providerId: 'opencode', model: 'big-pickle', enabled: true, priority: 10 }),
    )
    targets.push(
      createRouteTarget(targets, { providerId: 'opencode', model: 'flint-40b-free', enabled: true, priority: 10 }),
    )
    expect(countDistinctTargetAccounts(targets)).toBe(1)

    targets.push(
      createRouteTarget(targets, { providerId: 'openrouter', model: 'big-pickle', enabled: true, priority: 10 }),
    )
    targets.push(
      createRouteTarget(targets, { providerId: '  opencode  ', model: 'other', enabled: true, priority: 10 }),
    )
    targets.push(createRouteTarget(targets, { providerId: '   ', model: 'draft', enabled: false, priority: 0 }))
    expect(countDistinctTargetAccounts(targets)).toBe(2)
    expect(countDistinctTargetAccounts([])).toBe(0)
  })

  test('groups targets by provider type + model id and isolates config inheritance across provider types', () => {
    const providers = [
      { id: 'codex-1', vendor: 'openai-codex', preset_key: 'openai', protocol: 'openai-responses' },
      { id: 'codex-2', vendor: 'openai-codex', preset_key: 'openai', protocol: 'openai-responses' },
      { id: 'gateway-1', vendor: 'gateway', preset_key: 'openrouter', protocol: 'openai-compatible' },
      { id: 'custom-anth', vendor: 'custom', preset_key: null, protocol: 'anthropic-messages' },
      { id: 'custom-oai', vendor: 'custom', preset_key: null, protocol: 'openai-compatible' },
    ] as const

    expect(targetGroupProviderType(providers[0])).toBe('openai-codex')
    expect(targetGroupProviderType(providers[2])).toBe('gateway')
    expect(targetGroupProviderType(providers[3])).toBe('custom:anthropic-messages')
    expect(targetGroupProviderType(providers[4])).toBe('custom:openai-compatible')

    const targets: RouteTargetForm[] = []
    const codexA = createRouteTarget(targets, {
      providerId: 'codex-1',
      model: 'gpt-5',
      enabled: true,
      priority: 0,
      firstTokenTimeoutSeconds: 45,
      configMode: 'shared',
    })
    targets.push(codexA)
    const codexB = createRouteTarget(targets, {
      providerId: 'codex-2',
      model: 'gpt-5',
      enabled: true,
      priority: 0,
      firstTokenTimeoutSeconds: 45,
      configMode: 'shared',
    })
    targets.push(codexB)
    const gatewayA = createRouteTarget(targets, {
      providerId: 'gateway-1',
      model: 'gpt-5',
      enabled: true,
      priority: 0,
      firstTokenTimeoutSeconds: 120,
      configMode: 'shared',
    })
    targets.push(gatewayA)
    const customAnth = createRouteTarget(targets, {
      providerId: 'custom-anth',
      model: 'gpt-5',
      enabled: true,
      priority: 0,
      firstTokenTimeoutSeconds: 90,
      configMode: 'shared',
    })
    targets.push(customAnth)
    const customOai = createRouteTarget(targets, {
      providerId: 'custom-oai',
      model: 'gpt-5',
      enabled: true,
      priority: 0,
      firstTokenTimeoutSeconds: 60,
      configMode: 'shared',
    })
    targets.push(customOai)

    const groups = groupLaneTargetsByModel(targets, { enabled: true, priority: 0 }, providers)
    expect(groups.map((group) => [group.providerType, group.model, group.targets.length])).toEqual([
      ['openai-codex', 'gpt-5', 2],
      ['gateway', 'gpt-5', 1],
      ['custom:anthropic-messages', 'gpt-5', 1],
      ['custom:openai-compatible', 'gpt-5', 1],
    ])

    // 更新 openai-codex 组配置不会波及同模型 ID 的 gateway 或 custom 组
    const updated = updateModelGroupConfig(
      targets,
      { enabled: true, priority: 0 },
      'gpt-5',
      { firstTokenTimeoutSeconds: 30, targetRetryBudget: 4, targetCooldownSeconds: 20, thinkingLevelMap: [] },
      { providerType: 'openai-codex', providers },
    )
    expect(updated).toEqual({ updatedCount: 2, overwrittenCustomCount: 0 })
    expect(codexA.firstTokenTimeoutSeconds).toBe(30)
    expect(codexB.firstTokenTimeoutSeconds).toBe(30)
    expect(gatewayA.firstTokenTimeoutSeconds).toBe(120)
    expect(customAnth.firstTokenTimeoutSeconds).toBe(90)
    expect(customOai.firstTokenTimeoutSeconds).toBe(60)

    // 跨供应商类型加入同层时，不继承异类型共享组配置
    const incomingGateway = createRouteTarget(targets, {
      providerId: 'custom-oai',
      model: 'gpt-5',
      enabled: true,
      priority: 10,
      firstTokenTimeoutSeconds: 75,
      configMode: 'shared',
    })
    targets.push(incomingGateway)
    const inherited = inheritGroupConfigForNewTarget(
      [codexA, codexB],
      incomingGateway,
      { enabled: true, priority: 0 },
      providers,
    )
    expect(inherited).toBe(false)
    expect(incomingGateway.firstTokenTimeoutSeconds).toBe(75)

    // 合并下层进入上层时，仅与同供应商类型共享组同步
    const lowerCustomAnth = createRouteTarget(targets, {
      providerId: 'custom-anth',
      model: 'gpt-5',
      enabled: true,
      priority: 10,
      firstTokenTimeoutSeconds: 15,
      configMode: 'shared',
    })
    targets.push(lowerCustomAnth)
    const merged = mergeLaneIntoUpper(targets, 10, 0, providers)
    expect(merged).toEqual({ moved: 2, syncedShared: 2 })
    expect(incomingGateway.firstTokenTimeoutSeconds).toBe(60)
    expect(lowerCustomAnth.firstTokenTimeoutSeconds).toBe(90)
  })

  const makeModel = (
    id: string,
    opts: { name?: string; available?: boolean; route_purposes?: ProviderModelSummary['route_purposes'] } = {},
  ): ProviderModelSummary => ({
    id,
    name: opts.name ?? id,
    available: opts.available ?? true,
    source_kind: 'discovered',
    snapshot_state: { type: 'unregistered' },
    selection_policy: 'auto',
    specification: {},
    revision: 1,
    route_purposes: opts.route_purposes ?? ['inference'],
  })

  test('group upgrades require a common available model, excluding bindings even in the disabled area', () => {
    const members = createRouteTargetForms(routeWithTargets(), '', '')
    const [a, b] = members
    b.enabled = true
    b.priority = a.priority
    b.model = a.model
    b.configMode = 'custom'
    a.inventory = ['old', 'busy', 'other-purpose', 'missing', 'upgrade'].map((id) => makeModel(id))
    b.inventory = [
      makeModel('old', { available: false }),
      makeModel('busy'),
      makeModel('other-purpose', { route_purposes: ['image_generation'] }),
      makeModel('upgrade', { name: 'New B' }),
    ]
    const targets = [...members, createRouteTarget(members, { providerId: b.providerId, model: 'busy' })]
    expect(groupModelAlternatives(targets, members, 'inference').map((item) => item.id)).toEqual(['upgrade'])
    expect(groupModelAlternatives(targets, members, null)).toEqual([])

    const result = updateModelGroupConfig(
      targets,
      { enabled: true, priority: a.priority },
      a.model,
      { firstTokenTimeoutSeconds: 30, targetRetryBudget: 3, targetCooldownSeconds: 60, thinkingLevelMap: [] },
      { nextModel: 'upgrade', overwriteCustom: true },
    )
    expect(result).toEqual({ updatedCount: 2, overwrittenCustomCount: 1 })
    expect(b.modelName).toBe('New B')
    expect(b.id).toBeUndefined()
    expect(buildRouteTargets(targets).targets.map((target) => [target.model, target.enabled])).toEqual([
      ['upgrade', true],
      ['upgrade', true],
      ['busy', false],
    ])
  })

  test('filters batch-add candidates to same provider type with synced available matching-purpose model', () => {
    const makeProvider = (overrides: Partial<Provider> & { id: string; name: string }): Provider => ({
      protocol: 'openai-responses',
      base_url: 'https://example.test',
      proxy_mode: 'none',
      is_enabled: true,
      vendor: 'openai-codex',
      preset_key: 'openai',
      created_at: '2026-08-17T00:00:00Z',
      updated_at: '2026-08-17T00:00:00Z',
      ...overrides,
    })

    const providers: Provider[] = [
      makeProvider({ id: 'codex-in-group', name: 'Codex In Group' }),
      makeProvider({ id: 'codex-other-lane', name: 'Codex Other Lane' }),
      makeProvider({ id: 'codex-eligible', name: 'Codex Eligible' }),
      makeProvider({ id: 'codex-no-model', name: 'Codex Missing Model' }),
      makeProvider({ id: 'codex-unavailable', name: 'Codex Unavailable Model' }),
      makeProvider({ id: 'codex-wrong-purpose', name: 'Codex Image Gen Only' }),
      makeProvider({
        id: 'gateway-same-model',
        name: 'Gateway Same Model',
        vendor: 'gateway',
        protocol: 'openai-compatible',
      }),
      makeProvider({
        id: 'custom-other-proto',
        name: 'Custom Anthropic',
        vendor: 'custom',
        protocol: 'anthropic-messages',
      }),
    ]

    const inventories = new Map<string, ProviderModelSummary[] | null>([
      ['codex-in-group', [makeModel('gpt-5')]],
      ['codex-other-lane', [makeModel('gpt-5')]],
      ['codex-eligible', [makeModel('gpt-5'), makeModel('gpt-5-mini')]],
      ['codex-no-model', [makeModel('gpt-4.1')]],
      ['codex-unavailable', [makeModel('gpt-5', { available: false })]],
      ['codex-wrong-purpose', [makeModel('gpt-5', { route_purposes: ['image_generation'] })]],
      ['gateway-same-model', [makeModel('gpt-5')]],
      ['custom-other-proto', [makeModel('gpt-5')]],
    ])

    expect(sameTypeProvidersForBatchAdd(providers, 'openai-codex').map((p) => p.id)).toEqual([
      'codex-in-group',
      'codex-other-lane',
      'codex-eligible',
      'codex-no-model',
      'codex-unavailable',
      'codex-wrong-purpose',
    ])

    const candidates = filterBatchAddCandidates({
      providers,
      providerType: 'openai-codex',
      model: 'gpt-5',
      purpose: 'inference',
      existingInGroupIds: new Set(['codex-in-group']),
      existingInRouteIds: new Set(['codex-in-group', 'codex-other-lane']),
      inventories,
    })

    expect(
      candidates.map((entry) => [entry.provider.id, entry.selectable, entry.alreadyInGroup, entry.alreadyInOtherScope]),
    ).toEqual([
      ['codex-eligible', true, false, false],
      ['codex-in-group', false, true, false],
      ['codex-other-lane', false, false, true],
    ])

    expect(
      hasOtherSameTypeProvidersForModel(providers, 'openai-codex', new Set(['codex-in-group', 'codex-other-lane'])),
    ).toBe(true)
    expect(hasOtherSameTypeProvidersForModel(providers, 'gateway', new Set(['gateway-same-model']))).toBe(false)
  })

  test('serializes mixed Provider + Worker targets with explicit backend_kind and conditional max_queue_wait_ms', () => {
    const providerTarget = createRouteTarget([], {
      backendKind: 'provider',
      providerId: 'openai-1',
      model: 'gpt-4o-mini-tts',
      enabled: true,
      priority: 10,
      maxQueueWaitMs: 9999,
      thinkingLevelMap: [{ level: 'high', control: { type: 'effort', value: 'high' }, source: 'overridden' }],
    })
    const workerTarget = createRouteTarget([providerTarget], {
      backendKind: 'worker',
      workerId: 'gpu-1',
      engineId: 'kokoro-tts',
      model: 'kokoro-82m',
      enabled: true,
      priority: 10,
      maxQueueWaitMs: 5000,
    })

    const built = buildRouteTargets([providerTarget, workerTarget], undefined, { purpose: 'audio_speech' })
    expect(built.error).toBeUndefined()
    expect(built.targets).toHaveLength(2)

    const [first, second] = built.targets
    expect(first.backend_kind).toBe('provider')
    expect('max_queue_wait_ms' in first).toBe(false)
    expect(first.thinking_level_map).toEqual([])

    expect(second).toMatchObject({
      backend_kind: 'worker',
      worker_id: 'gpu-1',
      engine_id: 'kokoro-tts',
      model: 'kokoro-82m',
      max_queue_wait_ms: 5000,
      thinking_level_map: [],
    })

    // Reject negative or fractional max_queue_wait_ms on worker targets.
    workerTarget.maxQueueWaitMs = -10
    expect(buildRouteTargets([providerTarget, workerTarget], undefined, { purpose: 'audio_speech' }).error).toBe(
      'invalid-max-queue-wait',
    )
    workerTarget.maxQueueWaitMs = 1.5
    expect(buildRouteTargets([providerTarget, workerTarget], undefined, { purpose: 'audio_speech' }).error).toBe(
      'invalid-max-queue-wait',
    )
    workerTarget.maxQueueWaitMs = null
    const withoutWait = buildRouteTargets([providerTarget, workerTarget], undefined, { purpose: 'audio_speech' })
    expect(withoutWait.error).toBeUndefined()
    expect('max_queue_wait_ms' in withoutWait.targets[1]).toBe(false)
  })

  test('hydrates mixed Provider + Worker targets from a persisted route and separates worker groups', () => {
    const mixedRoute: Route = {
      ...routeWithTargets(),
      purpose: 'audio_transcription',
      targets: [
        {
          id: 'target-w',
          backend_kind: 'worker',
          purpose_mismatch: false,
          route_purposes: ['audio_transcription'],
          model_id: 'route-id',
          worker_id: 'gpu-node-1',
          engine_id: 'faster-whisper',
          model: 'whisper-large-v3',
          model_name: 'Whisper Large v3',
          enabled: true,
          priority: 10,
          first_token_timeout_ms: 30_000,
          target_retry_budget: 2,
          target_cooldown_ms: 60_000,
          max_queue_wait_ms: 15_000,
          created_at: '',
          thinking_level_map: [],
        },
        {
          id: 'target-p',
          backend_kind: 'provider',
          purpose_mismatch: false,
          route_purposes: ['audio_transcription'],
          model_id: 'route-id',
          provider_id: 'openai-1',
          model: 'whisper-large-v3',
          enabled: true,
          priority: 10,
          first_token_timeout_ms: 30_000,
          target_retry_budget: 2,
          target_cooldown_ms: 60_000,
          created_at: '',
          thinking_level_map: [],
        },
      ],
    }

    const forms = createRouteTargetForms(mixedRoute, '', '')
    expect(forms).toHaveLength(2)
    expect(forms[0]).toMatchObject({
      backendKind: 'worker',
      workerId: 'gpu-node-1',
      engineId: 'faster-whisper',
      model: 'whisper-large-v3',
      maxQueueWaitMs: 15_000,
    })
    expect(forms[1]).toMatchObject({
      backendKind: 'provider',
      providerId: 'openai-1',
      model: 'whisper-large-v3',
      maxQueueWaitMs: null,
    })
    expect(countDistinctTargetAccounts(forms)).toBe(2)

    const groups = groupLaneTargetsByModel(forms, { enabled: true, priority: 10 }, [
      { id: 'openai-1', preset_key: 'openai', protocol: 'openai-compatible' },
    ])
    expect(groups).toHaveLength(2)
    expect(groups.map((group) => group.providerType)).toEqual(['worker:gpu-node-1:faster-whisper', 'openai'])

    const serialized = mixedRoute.targets.map((target) => serializeRouteTarget(target, mixedRoute.purpose))
    expect(serialized).toEqual([
      {
        backend_kind: 'worker',
        worker_id: 'gpu-node-1',
        engine_id: 'faster-whisper',
        model: 'whisper-large-v3',
        enabled: true,
        priority: 10,
        first_token_timeout_ms: 30_000,
        target_retry_budget: 2,
        target_cooldown_ms: 60_000,
        config_mode: undefined,
        max_queue_wait_ms: 15_000,
        thinking_level_map: [],
      },
      {
        backend_kind: 'provider',
        provider_id: 'openai-1',
        model: 'whisper-large-v3',
        enabled: true,
        priority: 10,
        first_token_timeout_ms: 30_000,
        target_retry_budget: 2,
        target_cooldown_ms: 60_000,
        config_mode: undefined,
        thinking_level_map: [],
      },
    ])
  })

  test('serializeRouteTarget strips legacy thinking_level_map for non-inference routes and keeps it for inference', () => {
    const legacyTarget: Route['targets'][number] = {
      id: 't-legacy',
      backend_kind: 'provider',
      model_id: 'route-search',
      provider_id: 'antigravity-4',
      model: 'gemini-3.5-flash-lite',
      enabled: true,
      priority: 1,
      first_token_timeout_ms: 120_000,
      target_retry_budget: 5,
      target_cooldown_ms: 120_000,
      config_mode: 'shared',
      created_at: '2026-12-09T00:00:00Z',
      thinking_level_map: [{ level: 'off', control: { type: 'hidden' }, source: 'generated' }],
      route_purposes: ['web_search'],
      purpose_mismatch: false,
    }

    expect(serializeRouteTarget(legacyTarget, 'web_search').thinking_level_map).toEqual([])
    expect(serializeRouteTarget(legacyTarget, 'image_generation').thinking_level_map).toEqual([])
    expect(serializeRouteTarget(legacyTarget, 'inference').thinking_level_map).toEqual(legacyTarget.thinking_level_map)
  })
})

const i32Min = -2_147_483_648
const i32Max = 2_147_483_647
