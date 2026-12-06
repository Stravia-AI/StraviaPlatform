import { describe, expect, test } from 'bun:test'

import { setLocale } from '../src/lib/paraglide/runtime'
import {
  formatRouteDestinations,
  routeDestinationSeverity,
  summarizeRouteDestinations,
} from '../src/lib/route-destinations'
import type {
  Provider,
  ProviderAccountHold,
  ProviderTarget,
  Route,
  Target,
  WorkerSummaryView,
  WorkerTarget,
} from '../src/lib/types'

function provider(id: string, overrides: Partial<Provider> = {}): Provider {
  return {
    id,
    name: `Service ${id}`,
    protocol: 'openai-compatible',
    base_url: 'http://127.0.0.1',
    proxy_mode: 'none',
    is_enabled: true,
    created_at: '',
    updated_at: '',
    ...overrides,
  }
}

function worker(id: string, overrides: Partial<WorkerSummaryView> = {}): WorkerSummaryView {
  return {
    id,
    deployment_mode: 'remote',
    name: `Worker ${id}`,
    notes: '',
    tags: [],
    admin_state: 'active',
    connection_state: 'online',
    installed_components: [],
    installed_model_count: 1,
    route_count: 1,
    active_task_count: 0,
    active_download_count: 0,
    created_at: 0,
    updated_at: 0,
    ...overrides,
  }
}

function target(providerId: string, priority: number, overrides: Partial<ProviderTarget> = {}): ProviderTarget {
  return {
    id: `${providerId}-${priority}`,
    backend_kind: 'provider',
    purpose_mismatch: false,
    route_purposes: ['inference'],
    model_id: 'route-id',
    provider_id: providerId,
    model: `model-${providerId}`,
    enabled: true,
    priority,
    first_token_timeout_ms: 60_000,
    target_retry_budget: 5,
    target_cooldown_ms: 120_000,
    created_at: '',
    thinking_level_map: [],
    ...overrides,
  }
}

function workerTarget(
  workerId: string,
  engineId: string,
  priority: number,
  overrides: Partial<WorkerTarget> = {},
): WorkerTarget {
  return {
    id: `${workerId}-${engineId}-${priority}`,
    backend_kind: 'worker',
    purpose_mismatch: false,
    route_purposes: ['audio_speech'],
    model_id: 'route-id',
    worker_id: workerId,
    engine_id: engineId,
    model: 'kokoro-82m',
    enabled: true,
    priority,
    first_token_timeout_ms: 60_000,
    target_retry_budget: 3,
    target_cooldown_ms: 120_000,
    max_queue_wait_ms: 5000,
    created_at: '',
    thinking_level_map: [],
    ...overrides,
  }
}

function route(targets: Target[]): Route {
  return {
    id: 'route-id',
    purpose: 'inference',
    image_generation_bound: false,
    web_search_bound: false,
    model_id: 'route',
    balance: 'traffic_equalization',
    target_provider: '',
    target_model: null,
    is_enabled: true,
    created_at: '',
    supported_thinking_levels: [],
    supports_remote_compaction: false,
    targets,
  }
}

const invalid = { credential_status: 'invalid' }
const accountHold: ProviderAccountHold = {
  reason: 'verification_required',
  held_at: '2026-12-01T10:00:00Z',
  updated_at: '2026-12-01T10:00:00Z',
}
const held = { account_hold: accountHold }
const suspended = { allowance_suspension: { suspended_at: '', triggered_keys: ['weekly'], earliest_reset_at: null } }

describe('summarizeRouteDestinations', () => {
  test('single preferred target uses the Provider Model name and counts lower layers as fallback', () => {
    const summary = summarizeRouteDestinations(
      route([
        target('a', 10, { model_name: 'GPT Luna' }),
        target('b', 0),
        target('c', 0),
        target('d', -5),
        target('e', 99, { enabled: false }),
      ]),
      ['a', 'b', 'c', 'd', 'e'].map((id) => provider(id)),
    )

    expect(summary.preferred).toEqual({
      kind: 'single',
      backendKind: 'provider',
      modelName: 'GPT Luna',
      providerName: 'Service a',
    })
    expect(summary.skippedLayers).toBe(0)
    expect(summary.fallbackLayers).toBe(2)
    expect(summary.fallbackTargets).toBe(3)
    expect(summary.unavailableTargets).toBe(0)
    expect(routeDestinationSeverity(summary)).toBe(0)
  })

  test('falls back to the upstream model ID when the name is not registered', () => {
    const summary = summarizeRouteDestinations(route([target('a', 0, { model_name: '  ' })]), [provider('a')])

    expect(summary.preferred).toEqual({
      kind: 'single',
      backendKind: 'provider',
      modelName: 'model-a',
      providerName: 'Service a',
    })
  })

  test('several available targets in the preferred layer report the count and strategy', () => {
    const summary = summarizeRouteDestinations(route([target('a', 0), target('b', 0), target('c', 0)]), [
      provider('a'),
      provider('b'),
      provider('c', invalid),
    ])

    expect(summary.preferred).toEqual({ kind: 'multiple', count: 2, strategy: 'traffic_equalization' })
    expect(summary.unavailableTargets).toBe(1)
    expect(routeDestinationSeverity(summary)).toBe(1)
  })

  test('skips any number of fully unavailable leading layers as one contiguous range', () => {
    const summary = summarizeRouteDestinations(
      route([target('a', 40), target('b', 30), target('c', 20), target('d', 10), target('e', 0), target('f', -10)]),
      [
        provider('a', { is_enabled: false }),
        provider('b', invalid),
        provider('c', suspended),
        provider('d'),
        provider('e', invalid),
        provider('f'),
      ],
    )

    expect(summary.preferred).toEqual({
      kind: 'single',
      backendKind: 'provider',
      modelName: 'model-d',
      providerName: 'Service d',
    })
    expect(summary.skippedLayers).toBe(3)
    // 第 5 层整层不可用不单独列层号，只计入不可用目标；第 6 层仍是后备。
    expect(summary.fallbackLayers).toBe(1)
    expect(summary.fallbackTargets).toBe(1)
    expect(summary.unavailableTargets).toBe(1)
    expect(routeDestinationSeverity(summary)).toBe(2)
  })

  test('without any available target counts each enabled target under one reason', () => {
    const summary = summarizeRouteDestinations(
      route([target('a', 1), target('b', 0), target('c', 0), target('d', 0), target('e', 0, { enabled: false })]),
      [
        provider('a', { is_enabled: false, credential_status: 'invalid' }),
        provider('b', { ...invalid, ...held }),
        provider('c', { ...held, ...suspended }),
        provider('d', suspended),
        provider('e'),
      ],
    )

    expect(summary.preferred).toBeNull()
    expect(summary.unavailableReasons).toEqual({
      provider_disabled: 1,
      credential_invalid: 1,
      account_held: 1,
      allowance_suspended: 1,
      purpose_mismatch: 0,
      worker_disabled: 0,
      worker_offline: 0,
    })
    expect(routeDestinationSeverity(summary)).toBe(3)
  })

  test('summarizes mixed Provider and Worker targets including offline and disabled workers', () => {
    const summary = summarizeRouteDestinations(
      route([
        workerTarget('w-offline', 'kokoro', 20),
        workerTarget('w-online', 'kokoro', 10, { model_name: 'Kokoro 82M' }),
        target('p-fallback', 0, { model_name: 'OpenAI TTS' }),
      ]),
      [provider('p-fallback')],
      [
        worker('w-offline', { connection_state: 'offline' }),
        worker('w-online', { name: 'GPU Node 1', connection_state: 'online' }),
      ],
    )

    expect(summary.preferred).toEqual({
      kind: 'single',
      backendKind: 'worker',
      modelName: 'Kokoro 82M',
      providerName: 'GPU Node 1',
      engineId: 'kokoro',
    })
    expect(summary.skippedLayers).toBe(1)
    expect(summary.fallbackLayers).toBe(1)

    const offlineOnly = summarizeRouteDestinations(
      route([workerTarget('w-offline', 'kokoro', 0)]),
      [],
      [worker('w-offline', { connection_state: 'offline' })],
    )
    expect(offlineOnly.preferred).toBeNull()
    expect(offlineOnly.unavailableReasons.worker_offline).toBe(1)

    const disabledOnly = summarizeRouteDestinations(
      route([workerTarget('w-disabled', 'whisper', 0)]),
      [],
      [worker('w-disabled', { admin_state: 'disabled' })],
    )
    expect(disabledOnly.preferred).toBeNull()
    expect(disabledOnly.unavailableReasons.worker_disabled).toBe(1)
  })

  test('skips a leading layer whose only provider has an account hold and formats account_held reasons in EN and ZH', async () => {
    const skippedSummary = summarizeRouteDestinations(route([target('a', 10), target('b', 0)]), [
      provider('a', held),
      provider('b'),
    ])
    expect(skippedSummary.preferred).toEqual({
      kind: 'single',
      backendKind: 'provider',
      modelName: 'model-b',
      providerName: 'Service b',
    })
    expect(skippedSummary.skippedLayers).toBe(1)
    expect(routeDestinationSeverity(skippedSummary)).toBe(2)

    const allHeld = summarizeRouteDestinations(route([target('a', 10), target('b', 0)]), [
      provider('a', held),
      provider('b', { ...held, ...suspended }),
    ])
    expect(allHeld.preferred).toBeNull()
    expect(allHeld.unavailableReasons.account_held).toBe(2)
    expect(allHeld.unavailableReasons.allowance_suspended).toBe(0)

    try {
      await setLocale('en-US', { reload: false })
      expect(formatRouteDestinations(allHeld)).toEqual({
        primary: 'No available destination',
        details: [{ text: 'Account on hold: 2', tone: 'muted' }],
      })

      await setLocale('zh-CN', { reload: false })
      expect(formatRouteDestinations(allHeld)).toEqual({
        primary: '没有可用的请求目标',
        details: [{ text: '账号挂起 2', tone: 'muted' }],
      })
    } finally {
      await setLocale('en-US', { reload: false })
    }
  })
})
