<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { goto, snapshot } from '$app/navigation'
import { resolve } from '$app/paths'
import { createResourceSearch } from '#lib/resource-search.svelte.js'
import ResourceToolbar from '#lib/components/resource-toolbar.svelte'
import ProviderMark from '#lib/components/provider-mark.svelte'
import { allowanceCardReadings } from '#lib/provider-allowance-card.js'
import { allowanceNow } from '#lib/allowance-clock.js'
import AllowanceReset from '#lib/components/allowance-reset.svelte'
import * as Card from '#lib/components/ui/card/index.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import { onMount } from 'svelte'
import ChevronDownIcon from '@lucide/svelte/icons/chevron-down'
import ChevronRightIcon from '@lucide/svelte/icons/chevron-right'
import ShieldCheckIcon from '@lucide/svelte/icons/shield-check'
import SlidersHorizontalIcon from '@lucide/svelte/icons/sliders-horizontal'
import GaugeIcon from '@lucide/svelte/icons/gauge'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Progress } from '#lib/components/ui/progress/index.js'
import * as Collapsible from '#lib/components/ui/collapsible/index.js'
import * as Empty from '#lib/components/ui/empty/index.js'
import * as Alert from '#lib/components/ui/alert/index.js'
import MoreHorizontalIcon from '@lucide/svelte/icons/more-horizontal'
import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import { SvelteMap, SvelteSet } from 'svelte/reactivity'
import { toast } from 'svelte-sonner'

import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { formatLogTime } from '#lib/format.js'
import { localeState } from '#lib/localization.svelte.js'
import {
  allowanceDisplayKind,
  allowanceLabel,
  allowancePeriod,
  allowanceReading,
  allowanceResetText,
  allowanceStateOptions,
  allowanceStatus,
  allowanceTime,
  allowanceWindowAlert,
  allowanceErrorMessage,
  allowanceRefreshFailure,
  allowanceStaleMessage,
  compactAllowanceLabel,
  formatAllowancePercent,
} from '#lib/provider-allowance-format.js'
import { ProviderAllowanceRead, type AllowanceRow } from '#lib/provider-allowance-read.svelte.js'
import type { ProviderAllowanceReadEntry } from '#lib/provider-allowance-read.js'
import {
  allowanceSpecialState,
  effectiveAllowanceCondition,
  forecastBucket,
  nextRelevantResetAt,
  type AllowanceWindow,
  summarizeAllowance,
  summarizeForecast,
  usableRemainingPercent,
  worstAllowanceCondition,
} from '#lib/provider-allowance-summary.js'
import type {
  Allowance,
  AllowanceCondition,
  ProviderAccountHold,
  ProviderAllowanceSnapshot,
  ProviderAllowanceStatus,
  ProviderAllowanceTarget,
} from '#lib/types.js'
import PageHeader from '#lib/components/page-header.svelte'
import RoutePage from '#lib/components/route-page.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import { Badge, type BadgeVariant } from '#lib/components/ui/badge/index.js'
import * as ToggleGroup from '#lib/components/ui/toggle-group/index.js'
import { Button, buttonVariants } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import * as Tabs from '#lib/components/ui/tabs/index.js'
import * as Tooltip from '#lib/components/ui/tooltip/index.js'
import AccountHoldBadge from '#lib/components/account-hold-badge.svelte'
import AllowanceSuspension from '#lib/components/allowance-suspension.svelte'
import { cn } from '#lib/utils.js'
import { isPlainObject, parseEnum, parseString, readViewState, writeViewState } from '#lib/view-state-storage.js'

interface VisibleProvider extends ProviderAllowanceReadEntry {
  summary: AllowanceRow['summary']
  allowances: Allowance[]
  nextReset?: number
  lastReset?: number
}

interface VisibleAllowance {
  snapshot: ProviderAllowanceSnapshot
  allowance: Allowance
  model?: string
}

type AllowanceValueMode = 'remaining' | 'used'

interface AllowancesSnapshot {
  catalogFilter: string
  conditionFilter: 'all' | AllowanceCondition
  freshnessFilter: 'all' | ProviderAllowanceStatus
  expandedModels: string[]
  order: string
}

interface AllowancesPersistedFilters {
  catalogFilter: string
  conditionFilter: 'all' | AllowanceCondition
  freshnessFilter: 'all' | ProviderAllowanceStatus
}

// 仅是本机展示偏好，不进入管理面配置
const VALUE_MODE_STORAGE_KEY = 'stravia:allowances:value-mode'
const FILTERS_STORAGE_KEY = 'stravia:allowances:filters-v1'
const CONDITION_FILTERS = ['all', 'normal', 'tight', 'exhausted'] as const
const FRESHNESS_FILTERS = ['all', 'fresh', 'stale', 'error'] as const
const TIMELINE_PREVIEW_LIMIT = 10
const TIMELINE_PREVIEW_WINDOW_MS = 7 * 24 * 60 * 60 * 1000

function parseAllowancesFilters(value: unknown): Partial<AllowancesPersistedFilters> | undefined {
  if (!isPlainObject(value)) return undefined
  const parsed: Partial<AllowancesPersistedFilters> = {}

  const catalogFilter = parseString(value.catalogFilter)
  if (catalogFilter) parsed.catalogFilter = catalogFilter
  const conditionFilter = parseEnum(value.conditionFilter, CONDITION_FILTERS)
  if (conditionFilter !== undefined) parsed.conditionFilter = conditionFilter
  const freshnessFilter = parseEnum(value.freshnessFilter, FRESHNESS_FILTERS)
  if (freshnessFilter !== undefined) parsed.freshnessFilter = freshnessFilter
  return parsed
}

const storedFilters = readViewState(FILTERS_STORAGE_KEY, parseAllowancesFilters)
const reading = ProviderAllowanceRead.use('overview')
const readState = $derived(reading.snapshot)
let catalogFilter = $state(storedFilters?.catalogFilter ?? 'all')
let conditionFilter = $state<'all' | AllowanceCondition>(storedFilters?.conditionFilter ?? 'all')
let freshnessFilter = $state<'all' | ProviderAllowanceStatus>(storedFilters?.freshnessFilter ?? 'all')
let valueMode = $state<AllowanceValueMode>('remaining')
const expandedModels = new SvelteSet<string>()
let order = $state('risk')
let filtersOpen = $state(false)
let insight = $state<'timeline' | 'forecast' | null>(null)
let timelineExpanded = $state(false)
let exhaustedOpen = $state(false)
let willExhaustOpen = $state(false)
let hoveredAllowanceId = $state<string | null>(null)
let focusedAllowanceId = $state<string | null>(null)

snapshot<AllowancesSnapshot>({
  id: 'allowances',
  capture: () => ({ catalogFilter, conditionFilter, freshnessFilter, expandedModels: [...expandedModels], order }),
  restore: (value) => {
    order = value.order

    catalogFilter = value.catalogFilter
    conditionFilter = value.conditionFilter
    freshnessFilter = value.freshnessFilter
    expandedModels.clear()
    for (const id of value.expandedModels) expandedModels.add(id)
  },
})

$effect(() => {
  writeViewState<AllowancesPersistedFilters>(FILTERS_STORAGE_KEY, { catalogFilter, conditionFilter, freshnessFilter })
})

onMount(() => {
  if (localStorage.getItem(VALUE_MODE_STORAGE_KEY) === 'used') valueMode = 'used'
})

function changeValueMode(next: string): void {
  // Tabs 回调给出 string；收窄为 ValueMode
  if (next !== 'remaining' && next !== 'used') return
  valueMode = next
  localStorage.setItem(VALUE_MODE_STORAGE_KEY, next)
}

const collator = $derived(new Intl.Collator(localeState.current, { sensitivity: 'base', numeric: true }))
const hasEntries = $derived(readState.entries.length > 0)
const entries = $derived(readState.entries)
function visibleEntry({ entry, summary }: AllowanceRow, condition: 'all' | AllowanceCondition): VisibleProvider {
  let allowances = entry.snapshot?.allowances ?? []
  if (condition !== 'all' && entry.snapshot) {
    // 条件筛选只比较账户窗口；模型不参与账户汇总、守护或重置定位。
    const blocked = allowances.some(
      (item) => !allowanceSpecialState(item) && effectiveAllowanceCondition(item) === 'exhausted',
    )
    allowances =
      condition === 'normal' && blocked
        ? []
        : allowances.filter((item) => !allowanceSpecialState(item) && effectiveAllowanceCondition(item) === condition)
    summary = summarizeAllowance({
      ...entry.snapshot,
      status: summary.state === 'stale' ? 'stale' : entry.snapshot.status,
      allowances,
      models: [],
    })
  }
  // 只有未来时间参与排序；所有窗口都到期时，提示中仍可查看最近一次上报的重置时刻。
  let nextReset = summary.earliestReset
  let lastReset: number | undefined
  if (nextReset != null && nextReset <= timelineNow) {
    nextReset = undefined
    for (const { item } of summary.windows) {
      if (item.reset_at == null || item.blocked_by || allowanceSpecialState(item)) continue
      if (item.reset_at <= timelineNow) {
        if (lastReset == null || item.reset_at > lastReset) lastReset = item.reset_at
      } else if (nextReset == null || item.reset_at < nextReset) nextReset = item.reset_at
    }
  }
  return { ...entry, summary, allowances, nextReset, lastReset }
}
const periods = $derived({
  '5h': m.allowances_period_five_hour(),
  daily: m.allowances_period_daily(),
  weekly: m.allowances_period_weekly(),
  monthly: m.allowances_period_monthly(),
  billing_cycle: m.allowances_label_billing_cycle(),
})
const search = createResourceSearch({
  scope: () => 'admin/allowances',
  rows: () => {
    const result: VisibleProvider[] = []
    for (const row of reading.rows.values()) {
      const { target, snapshot } = row.entry
      if (catalogFilter !== 'all' && catalogValue(target) !== catalogFilter) continue
      if (freshnessFilter !== 'all' && snapshot && snapshot.status !== freshnessFilter) continue
      const provider = visibleEntry(row, conditionFilter)
      if (conditionFilter !== 'all' && snapshot && !provider.allowances.length) continue
      result.push(provider)
    }
    return result
  },
  text: ({ target, summary }) =>
    [
      target.provider_name,
      target.provider_id,
      target.catalog_provider_id,
      target.channel,
      allowanceStatus(summary).label,
      ...summary.windows.map(({ item, model }) => {
        const slot = allowancePeriod(item)
        const label = `${model ?? ''} ${allowanceLabel(item)}`
        if (slot) return `${label} ${slot.pool ?? ''} ${slot.period} ${periods[slot.period]}`
        return allowanceDisplayKind(item) === 'unlimited' ? `${label} ${m.allowances_unlimited()}` : label
      }),
    ].join(' '),
  filters: () => [
    { id: 'state', label: m.common_status(), options: allowanceStateOptions(), values: (row) => row.summary.state },
  ],
})
function resetFilters() {
  search.reset()
  catalogFilter = conditionFilter = freshnessFilter = 'all'
}
const sorts = $derived([
  { id: 'risk', label: m.allowances_sort_risk() },
  { id: 'reset', label: m.allowances_sort_reset() },
  { id: 'name', label: m.common_name() },
])
const states = $derived.by(() => {
  const options = search.groups[0].options
  return [
    {
      id: 'all',
      group: 'state',
      selected: !search.view.selected.length,
      label: m.allowances_all(),
      count: options.reduce((total, option) => total + option.count, 0),
    },
    ...options.filter((option) => option.selected || option.count),
  ]
})
const hasFilters = $derived(catalogFilter !== 'all' || conditionFilter !== 'all' || freshnessFilter !== 'all')
const catalogOptions = $derived.by(() => {
  const options = new SvelteMap<string, string>()
  for (const entry of entries) {
    const value = catalogValue(entry.target)
    options.set(value, `${entry.target.catalog_provider_id} / ${entry.target.channel}`)
  }
  return [...options]
    .map(([value, label]) => ({ value, label }))
    .sort((left, right) => collator.compare(left.label, right.label))
})
const catalogFilterLabel = $derived(
  catalogFilter === 'all'
    ? m.allowances_filter_catalog_all()
    : m.allowances_filter_catalog_value({
        value: catalogOptions.find((option) => option.value === catalogFilter)?.label ?? catalogFilter,
      }),
)
const conditionFilterLabel = $derived(
  conditionFilter === 'all'
    ? m.allowances_filter_condition_all()
    : m.allowances_filter_condition_value({ value: conditionLabel(conditionFilter) }),
)
const freshnessFilterLabel = $derived(
  freshnessFilter === 'all'
    ? m.allowances_filter_freshness_all()
    : m.allowances_filter_freshness_value({ value: statusPresentation(freshnessFilter).label }),
)
function rank({ summary }: VisibleProvider) {
  if (summary.state === 'alert') return summary.windows[0].risk
  return summary.state === 'normal' ? 0 : -1
}
const visibleProviders = $derived.by((): VisibleProvider[] => {
  return search.rows.toSorted((a, b) => {
    if (order === 'risk' && rank(a) !== rank(b)) return rank(b) - rank(a)
    if (order === 'reset' && a.nextReset !== b.nextReset) return (a.nextReset ?? Infinity) - (b.nextReset ?? Infinity)
    return (
      collator.compare(a.target.provider_name, b.target.provider_name) ||
      a.target.provider_id.localeCompare(b.target.provider_id)
    )
  })
})
const allResolved = $derived(visibleProviders.every((entry) => !entry.pending))
const modelOnly = $derived(
  visibleProviders.length > 0 &&
    visibleProviders.every((provider) => !provider.allowances.length && provider.summary.windows.length > 0),
)
const visibleAllowances = $derived.by(() => {
  const active: VisibleAllowance[] = []
  if (readState.loadError) return active
  for (const { snapshot, allowances, checkError, refreshError } of visibleProviders) {
    if (snapshot?.status !== 'fresh' || snapshot.error || checkError || refreshError) continue
    for (const allowance of allowances) {
      if (!allowanceSpecialState(allowance)) active.push({ snapshot, allowance })
    }
  }
  return active
})
const overallCondition = $derived(
  worstAllowanceCondition(visibleAllowances.map(({ allowance }) => effectiveAllowanceCondition(allowance))),
)
const lowestRemaining = $derived.by(() => {
  const values = visibleAllowances
    .map(({ allowance }) => usableRemainingPercent(allowance))
    .filter((value): value is number => value != null && Number.isFinite(value))
  return values.length ? Math.min(...values) : undefined
})
const timeline = $derived.by(() =>
  visibleAllowances
    .filter(
      (item): item is VisibleAllowance & { allowance: Allowance & { reset_at: number } } =>
        item.allowance.reset_at != null &&
        (!item.allowance.blocked_by ||
          item.allowance.reset_at >=
            (item.snapshot.allowances.find((parent) => parent.key === item.allowance.blocked_by)?.reset_at ??
              Infinity)),
    )
    .sort(
      (left, right) =>
        left.allowance.reset_at - right.allowance.reset_at ||
        collator.compare(left.snapshot.provider_name, right.snapshot.provider_name) ||
        collator.compare(allowanceLabel(left.allowance), allowanceLabel(right.allowance)),
    ),
)
const timelineNow = $derived(allowanceNow())
// 展示范围与预报统计分开；过去的重置时间仍可能携带有效的耗尽证据。
const futureTimeline = $derived(timeline.filter(({ allowance }) => allowance.reset_at > timelineNow))
const upcoming = $derived(
  futureTimeline.filter(({ allowance }) => allowance.reset_at <= timelineNow + TIMELINE_PREVIEW_WINDOW_MS),
)
const timelinePreview = $derived(upcoming.slice(0, TIMELINE_PREVIEW_LIMIT))
const displayedTimeline = $derived(timelineExpanded ? futureTimeline : timelinePreview)
const highlightedAllowanceId = $derived.by(() => {
  const id = (insight === 'timeline' && hoveredAllowanceId) || focusedAllowanceId
  return displayedTimeline.some(({ allowance }) => windowIds.get(allowance) === id) ? id : null
})
const summaryResetAt = $derived(
  nextRelevantResetAt(futureTimeline.map(({ allowance }) => allowance)) ?? timeline.at(-1)?.allowance.reset_at,
)
const emptyWindows = $derived.by(() =>
  visibleAllowances
    .filter(({ allowance }) => effectiveAllowanceCondition(allowance) === 'exhausted')
    .sort(
      (left, right) =>
        (left.allowance.reset_at ?? Number.POSITIVE_INFINITY) -
          (right.allowance.reset_at ?? Number.POSITIVE_INFINITY) ||
        collator.compare(left.snapshot.provider_name, right.snapshot.provider_name) ||
        collator.compare(allowanceLabel(left.allowance), allowanceLabel(right.allowance)),
    ),
)
const forecastSummary = $derived.by(() => {
  const readings = visibleProviders.flatMap(({ summary, snapshot }) =>
    !snapshot || readState.loadError || !['alert', 'normal', 'unknown'].includes(summary.state)
      ? []
      : summary.windows.map(({ item, model }) => ({ snapshot, allowance: item, model })),
  )
  const counts = summarizeForecast(readings.map(({ allowance }) => allowance))
  const exhaustedItems = readings.filter(({ allowance }) => forecastBucket(allowance) === 'exhausted')
  const willExhaustItems = readings.filter(({ allowance }) => forecastBucket(allowance) === 'will_exhaust')
  return { ...counts, exhaustedItems, willExhaustItems }
})
const latestFetchedAt = $derived.by(() => {
  const timestamps = entries
    .map((entry) => entry.snapshot?.fetched_at)
    .filter((value): value is string => Boolean(value))
    .sort()
  return timestamps.at(-1)
})

function allowancePrefix(providerId: string): string {
  return `allowance-${encodeURIComponent(providerId)}:`
}

// 不同计量可共用守护键。用单位、币种保持刷新后的定位，只有仍然重名时才依赖上游顺序。
const windowIds = $derived.by(() => {
  const ids = new SvelteMap<Allowance, string>()
  for (const { target, snapshot } of entries) {
    if (!snapshot) continue
    const prefix = allowancePrefix(target.provider_id)
    const counts = new SvelteMap<string, number>()
    for (const item of snapshot.allowances) {
      const amount = item.limit ?? item.remaining ?? item.used
      const identity = `${encodeURIComponent(item.key)}:${encodeURIComponent(amount?.unit ?? '')}:${encodeURIComponent(amount?.currency ?? '')}`
      const occurrence = counts.get(identity) ?? 0
      counts.set(identity, occurrence + 1)
      ids.set(item, `${prefix}${identity}:${occurrence}`)
    }
  }
  return ids
})

function locateAllowance(id: string): void {
  const target = document.getElementById(id)
  if (!target) return
  hoveredAllowanceId = null
  target.focus({ preventScroll: true })
  target.scrollIntoView({ block: 'center', behavior: 'instant' })
}

function catalogValue(target: Pick<ProviderAllowanceTarget, 'catalog_provider_id' | 'channel'>): string {
  return `${target.catalog_provider_id}::${target.channel}`
}

async function refreshAll(): Promise<void> {
  const outcome = await reading.refreshAll()
  if (outcome.status === 'failed') toast.error(localizeBackendErrorMessage(outcome.error))
  else if (outcome.status === 'incomplete') toast.error(allowanceRefreshFailure(outcome.snapshot)!)
  else if (outcome.status === 'refreshed') toast.success(m.allowances_refreshed_all())
}

async function refreshProvider(provider: VisibleProvider): Promise<void> {
  const outcome = await reading.refreshProvider(provider.target.provider_id)
  if (outcome.status === 'failed') toast.error(localizeBackendErrorMessage(outcome.error))
  else if (outcome.status === 'refreshed') {
    const failure = allowanceRefreshFailure(outcome.snapshot)
    if (failure) toast.error(failure)
    else toast.success(m.allowances_refreshed_provider({ provider: provider.target.provider_name }))
  }
}

function statusPresentation(status: ProviderAllowanceStatus): { label: string; variant: BadgeVariant } {
  switch (status) {
    case 'fresh':
      return { label: m.allowances_status_fresh(), variant: 'secondary' }
    case 'stale':
      return { label: m.allowances_status_stale(), variant: 'outline' }
    case 'error':
      return { label: m.allowances_status_error(), variant: 'destructive' }
  }
}

function rowStatusPresentation(
  snapshot: ProviderAllowanceSnapshot,
  accountHold: ProviderAccountHold | null,
): { label: string; variant: BadgeVariant } | undefined {
  if (snapshot.status === 'fresh') return undefined
  if (snapshot.status === 'error') {
    if (accountHold) return undefined
    if (snapshot.error?.category === 'verification_required') {
      return {
        label:
          snapshot.error.verification?.kind === 'appeal'
            ? m.allowances_status_appeal_required()
            : m.allowances_status_verification_required(),
        variant: 'warning',
      }
    }
  }
  return statusPresentation(snapshot.status)
}

function conditionLabel(condition: AllowanceCondition | undefined): string {
  switch (condition) {
    case 'normal':
      return m.allowances_condition_normal()
    case 'tight':
      return m.allowances_condition_tight()
    case 'exhausted':
      return m.allowances_condition_exhausted()
    default:
      return m.allowances_condition_unknown()
  }
}

function forecastItemCopy(item: VisibleAllowance): string {
  const provider = item.snapshot.provider_name
  const label = item.model ? `${item.model} · ${allowanceLabel(item.allowance)}` : allowanceLabel(item.allowance)
  if (forecastBucket(item.allowance) === 'exhausted') {
    return item.allowance.forecast.exhausts_at == null
      ? m.allowances_forecast_exhausted_item({ provider, item: label })
      : m.allowances_forecast_exhausted_at({
          provider,
          item: label,
          time: formatLogTime(item.allowance.forecast.exhausts_at, localeState.current),
        })
  }
  return item.allowance.forecast.exhausts_at == null
    ? `${provider} · ${label}`
    : m.allowances_forecast_exhausts_at({
        provider,
        item: label,
        time: formatLogTime(item.allowance.forecast.exhausts_at, localeState.current),
      })
}

function meterToneClass(condition: AllowanceCondition | undefined): string {
  switch (condition) {
    case 'exhausted':
      return '[&_[data-slot=progress-indicator]]:bg-destructive'
    case 'tight':
      return '[&_[data-slot=progress-indicator]]:bg-warning'
    default:
      return ''
  }
}

function conditionStatusTone(condition: AllowanceCondition | undefined): 'healthy' | 'warning' | 'error' | 'neutral' {
  switch (condition) {
    case 'normal':
      return 'healthy'
    case 'tight':
      return 'warning'
    case 'exhausted':
      return 'error'
    default:
      return 'neutral'
  }
}

function providerViewPath(providerId: string, view: 'connection' | 'allowance'): string {
  return `/admin/providers/${encodeURIComponent(providerId)}?view=${view}`
}

function openAllowance(providerId: string): void {
  void goto(resolve(providerViewPath(providerId, 'allowance')))
}
</script>

<svelte:head><title>{m.allowances_title()} · Stravia</title></svelte:head>

{#snippet windowReading(provider: VisibleProvider, window: AllowanceWindow, label: string)}
  {@const { item, model } = window}
  {@const historical = provider.summary.state === 'stale'}
  {@const readingValue = allowanceReading(item, valueMode, localeState.current)}
  {@const id = model ? undefined : windowIds.get(item)}
  {@const alert = historical ? undefined : allowanceWindowAlert(window)}
  {@const parent =
    item.blocked_by && provider.summary.windows.find((w) => w.model === model && w.item.key === item.blocked_by)?.item}
  {@const percent = historical ? undefined : item.blocked_by ? 0 : readingValue.percent}
  {@const stacked = percent != null && !allowancePeriod(item)}
  <li
    {id}
    tabindex="-1"
    onfocus={() => (focusedAllowanceId = id ?? null)}
    onblur={() => (focusedAllowanceId = null)}
    data-highlighted={highlightedAllowanceId === id ? 'true' : undefined}
    class={cn('min-w-0 scroll-m-4 rounded-sm', highlightedAllowanceId === id && 'bg-accent ring-2 ring-primary')}>
    <!-- 两侧槽位不随周期名、百分比精度或守护图标变化，长读数只在自己的槽位内换行。 -->
    <div
      class={cn(
        'grid min-w-0 items-center gap-x-2',
        percent == null ? 'grid-cols-[minmax(0,1fr)_minmax(0,auto)]' : 'grid-cols-[3.5rem_minmax(0,1fr)_5rem]',
      )}>
      <span class={cn('min-w-0 text-xs text-muted-foreground wrap-anywhere', stacked && 'col-span-full')}>{label}</span>
      {#if percent != null}
        <Progress
          value={Math.min(100, Math.max(0, percent))}
          class={cn('h-1 w-full shrink-0', stacked && 'col-start-2', meterToneClass(effectiveAllowanceCondition(item)))}
          aria-hidden="true" />
      {/if}
      <span
        class={cn(
          'font-technical inline-flex min-w-0 items-center justify-end gap-1 text-end font-semibold tabular-nums wrap-anywhere',
          historical || item.blocked_by
            ? 'text-muted-foreground'
            : alert?.tone === 'error'
              ? 'text-destructive'
              : alert && 'text-warning',
        )}>
        {#if !model && provider.snapshot?.guard_supported && item.guarded}
          <ShieldCheckIcon class="size-3 shrink-0 text-primary" aria-hidden="true" />
          <span class="sr-only">{m.allowances_guard_enabled()}</span>
        {/if}
        <span class="min-w-0 text-balance">{readingValue.value}</span>
      </span>
    </div>
    {#if parent}
      <p class="text-xs text-muted-foreground">{m.allowances_blocked_by({ window: allowanceLabel(parent) })}</p>
    {:else if alert}
      <div class="flex flex-wrap items-center justify-between gap-x-2 text-xs text-muted-foreground">
        <StatusIndicator compact {...alert} />
        {#if item.reset_at != null}
          <AllowanceReset at={item.reset_at} onclick={() => openAllowance(provider.target.provider_id)} />
        {/if}
      </div>
    {/if}
  </li>
{/snippet}

{#snippet readingList(provider: VisibleProvider, windows: AllowanceWindow[], label?: string)}
  {#if windows.length}
    <ul aria-label={label} class="grid min-w-0 gap-1">
      {#each windows as window (window.model ? window.item : windowIds.get(window.item))}
        {@render windowReading(
          provider,
          window,
          window.model ? `${window.model} · ${allowanceLabel(window.item)}` : allowanceLabel(window.item),
        )}
      {/each}
    </ul>
  {/if}
{/snippet}

{#snippet cardReadings(provider: VisibleProvider, readings: ReturnType<typeof allowanceCardReadings>)}
  {@const providerId = provider.target.provider_id}
  {#if provider.pending}
    <div class="flex min-h-10 items-center" data-testid={`allowance-loading-${providerId}`}>
      <Spinner aria-label={m.allowances_loading()} />
    </div>
  {:else if provider.failed && provider.summary.state !== 'held'}
    <div class="relative z-10 flex flex-wrap items-center gap-3" data-testid={`allowance-failed-${providerId}`}>
      <span class="inline-flex items-center gap-1.5 text-sm text-destructive" role="status">
        <span class="size-1.5 shrink-0 rotate-45 rounded-[1px] bg-destructive" aria-hidden="true"></span>
        {m.allowances_load_failed()}
      </span>
      {#if provider.canRefresh || provider.canRetry}
        <Button variant="outline" size="sm" onclick={() => void refreshProvider(provider)}>
          {m.common_retry()}
        </Button>
      {/if}
    </div>
  {:else if provider.unchecked}
    <div class="flex min-h-10 items-center" data-testid={`allowance-unchecked-${providerId}`}>
      <span class="text-sm text-muted-foreground">{m.allowances_not_checked_yet()}</span>
    </div>
  {:else if provider.summary.windows.length}
    {#each readings.groups as group (group.id)}
      <div role="group" aria-label={group.name ?? m.allowances_primary_pool()} class="grid min-w-0 gap-0.5">
        {#if group.name}<span class="text-xs font-medium wrap-anywhere">{group.name}</span>{/if}
        <ul class="grid min-w-0 gap-0.5">
          {#each group.readings as { period, window } (period)}
            {@render windowReading(
              provider,
              window,
              !group.name && group.readings.length === 1 ? allowanceLabel(window.item) : periods[period],
            )}
          {/each}
        </ul>
      </div>
    {/each}
    {@render readingList(provider, readings.singles)}
    {@render readingList(provider, readings.measured, m.allowances_measured())}
    {@render readingList(provider, readings.balances, m.allowances_balances())}
    {#if readings.disabledCount}
      <span class="text-xs text-muted-foreground">
        {m.allowances_disabled_count({ count: readings.disabledCount })}
      </span>
    {/if}
    {#if !search.view.query && (readings.hiddenModels || expandedModels.has(providerId))}
      <Button
        variant="link"
        size="sm"
        class="relative z-10 h-auto justify-self-start px-0"
        aria-expanded={expandedModels.has(providerId)}
        onclick={() => {
          if (expandedModels.has(providerId)) expandedModels.delete(providerId)
          else expandedModels.add(providerId)
        }}>
        {readings.hiddenModels
          ? m.allowances_more_models({ count: readings.hiddenModels })
          : m.allowances_less_models()}
      </Button>
    {/if}
  {:else if provider.summary.state === 'unknown'}
    <span class="text-sm text-muted-foreground">{m.allowances_condition_unknown()}</span>
  {/if}
{/snippet}

{#snippet providerInlineAlerts(provider: VisibleProvider)}
  {@const snapshot = provider.snapshot}
  {@const accountHold = snapshot?.account_hold ?? provider.target.account_hold ?? null}
  {@const hasVerificationPanel =
    Boolean(accountHold) || (!provider.credentialInvalid && snapshot?.error?.category === 'verification_required')}
  {#if provider.credentialInvalid}
    <Alert.Root
      variant={snapshot?.status === 'stale' ? 'warning' : 'destructive'}
      role="status"
      data-testid={`allowance-credential-invalid-${provider.target.provider_id}`}>
      <Alert.Description>
        {#if snapshot?.status === 'stale'}{m.allowances_stale_message()}
        {/if}
        {m.allowances_credential_invalid()}
        <Button variant="link" size="sm" href={providerViewPath(provider.target.provider_id, 'connection')}>
          {m.allowances_manage_providers()}
        </Button>
      </Alert.Description>
    </Alert.Root>
  {/if}
  {#if !hasVerificationPanel && !provider.credentialInvalid && snapshot?.error}
    <Alert.Root variant={snapshot.status === 'stale' ? 'warning' : 'destructive'} role="status">
      <Alert.Description>
        {snapshot.status === 'stale' ? `${allowanceStaleMessage(snapshot.error.category)} ` : ''}{allowanceErrorMessage(
          snapshot.error.category,
        )}
      </Alert.Description>
    </Alert.Root>
  {/if}
{/snippet}

{#snippet valueModeTabs()}
  <Tabs.Root bind:value={() => valueMode, changeValueMode}>
    <Tabs.List aria-label={m.allowances_value_mode()}>
      <Tabs.Trigger value="remaining">{m.allowances_remaining()}</Tabs.Trigger>
      <Tabs.Trigger value="used">{m.allowances_used()}</Tabs.Trigger>
    </Tabs.List>
  </Tabs.Root>
{/snippet}

{#snippet providerActions(provider: VisibleProvider)}
  {@const providerId = provider.target.provider_id}
  {@const refreshingProvider = provider.refreshing}
  <div class="flex items-center">
    <Button
      size="icon-sm"
      variant="ghost"
      onclick={() => refreshProvider(provider)}
      disabled={!provider.canRefresh}
      aria-label={m.allowances_refresh_provider({ provider: provider.target.provider_name })}>
      {#if refreshingProvider}<Spinner aria-label={m.allowances_loading()} />{:else}<RefreshCwIcon />{/if}
    </Button>
    <DropdownMenu.Root>
      <DropdownMenu.Trigger>
        {#snippet child({ props })}
          <Button
            {...props}
            size="icon-sm"
            variant="ghost"
            aria-label={m.providers_more_actions_value({ name: provider.target.provider_name || providerId })}>
            <MoreHorizontalIcon />
          </Button>
        {/snippet}
      </DropdownMenu.Trigger>
      <DropdownMenu.Content align="end" class="w-48">
        <DropdownMenu.Group>
          {#if !provider.credentialInvalid}
            <DropdownMenu.Item>
              {#snippet child({ props })}
                <a {...props} href={resolve(providerViewPath(providerId, 'connection'))}>
                  {m.provider_detail_tab_connection()}
                </a>
              {/snippet}
            </DropdownMenu.Item>
          {/if}
          <DropdownMenu.Item>
            {#snippet child({ props })}
              <a {...props} href={resolve(providerViewPath(providerId, 'allowance'))}>
                {m.allowances_tab()}
              </a>
            {/snippet}
          </DropdownMenu.Item>
        </DropdownMenu.Group>
      </DropdownMenu.Content>
    </DropdownMenu.Root>
  </div>
{/snippet}

{#snippet providerCard(provider: VisibleProvider)}
  {@const providerId = provider.target.provider_id}
  {@const name = provider.target.provider_name || providerId}
  {@const snapshot = provider.snapshot}
  {@const resetAt = provider.nextReset ?? provider.lastReset}
  {@const suspension = snapshot ? snapshot.suspension : provider.target.suspension}
  {@const accountHold = snapshot?.account_hold ?? provider.target.account_hold ?? null}
  {@const presentation = snapshot ? rowStatusPresentation(snapshot, accountHold) : undefined}
  {@const readings = allowanceCardReadings(
    provider.summary,
    expandedModels.has(providerId) || Boolean(search.view.query),
  )}
  {@const stale =
    provider.summary.state === 'stale' || provider.checkError || provider.refreshError || readState.loadError}
  <li class="min-w-0" data-testid={`allowance-provider-${providerId}`}>
    <Card.Root
      size="sm"
      class={cn(
        'allowance-card relative isolate h-full gap-2 transition-colors hover:ring-primary/40',
        highlightedAllowanceId?.startsWith(allowancePrefix(providerId)) && 'ring-primary',
      )}>
      <a
        href={resolve(providerViewPath(providerId, 'allowance'))}
        class="absolute inset-0 z-1 rounded-xl focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring"
        aria-label={m.allowances_provider_details({ provider: name })}></a>
      <Card.Header class="gap-x-1 gap-y-0">
        <Card.Title class="flex min-w-0 items-center gap-2">
          <ProviderMark icon={provider.target.catalog_provider_id} logo={providerId} {name} />
          <div class="grid min-w-0 gap-0.5">
            <h3 class="min-w-0 font-semibold wrap-anywhere">{name}</h3>
            <div class="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1 text-xs text-muted-foreground empty:hidden">
              {#if snapshot?.plan_label}
                <span
                  class="wrap-anywhere"
                  data-testid={`allowance-plan-${providerId}`}
                  aria-label={m.allowances_plan({ plan: snapshot.plan_label })}>
                  {snapshot.plan_label}
                </span>
              {/if}
              {#if readings.alertCount}
                <StatusIndicator
                  compact
                  label={m.allowances_alert_count({ count: readings.alertCount })}
                  tone={provider.summary.windows[0].risk === 3 ? 'error' : 'warning'} />
              {:else if provider.summary.state === 'normal'}
                <span>{m.allowances_condition_normal()}</span>
              {/if}
              {#if presentation}<Badge variant={presentation.variant}>
                  {presentation.label}
                </Badge>{/if}
              {#if provider.checkError || provider.refreshError}<span class="text-warning">
                  {provider.summary.state === 'held' ? m.allowances_load_failed() : m.allowances_failed()}
                </span>{/if}
            </div>
          </div>
        </Card.Title>
        <Card.Action class="relative z-10 -me-1">{@render providerActions(provider)}</Card.Action>
      </Card.Header>
      <Card.Content class="grid min-w-0 gap-1.5">
        {#if accountHold || suspension}
          <div class="flex flex-wrap items-center gap-1">
            {#if accountHold}<span class="relative z-10 inline-flex">
                <AccountHoldBadge hold={accountHold} onclick={() => openAllowance(providerId)} />
              </span>{/if}
            {#if suspension}<span class="relative z-10 inline-flex"><AllowanceSuspension {suspension} /></span>{/if}
          </div>
        {/if}
        {@render cardReadings(provider, readings)}
        {#if provider.credentialInvalid || snapshot?.error}
          <div class={cn('grid min-w-0 gap-1 empty:hidden', provider.credentialInvalid && 'relative z-10')}>
            {@render providerInlineAlerts(provider)}
          </div>
        {/if}
      </Card.Content>
      <Card.Footer class="mt-auto min-h-8 gap-2 px-3 py-1.5">
        <div class="flex min-w-0 flex-1 flex-wrap items-center gap-x-2 text-xs text-muted-foreground tabular-nums">
          {#if stale && snapshot?.fetched_at}
            <span>{m.allowances_previous({ value: formatLogTime(snapshot.fetched_at, localeState.current) })}</span>
          {:else if resetAt != null}
            <AllowanceReset at={resetAt} mode="next" onclick={() => openAllowance(providerId)} />
          {:else if snapshot?.fetched_at}
            <span>{m.allowances_last_updated({ time: allowanceTime(snapshot.fetched_at) })}</span>
          {:else}
            <span>{m.allowances_never_updated()}</span>
          {/if}
          {#if snapshot?.resets != null}
            <span
              class="ms-auto"
              data-testid={`allowance-reset-count-${providerId}`}
              aria-label={m.allowances_free_resets({ count: String(snapshot.resets.remaining) })}>
              {m.allowances_free_resets_compact({ count: String(snapshot.resets.remaining) })}
            </span>
          {/if}
        </div>
        <ChevronRightIcon class="size-3.5 shrink-0 text-muted-foreground" aria-hidden="true" />
      </Card.Footer>
    </Card.Root>
  </li>
{/snippet}

<RoutePage empty={!readState.loading && !readState.loadError && !hasEntries}>
  <PageHeader title={m.allowances_title()}>
    {#snippet meta()}
      {#if !readState.loading && hasEntries}
        <span class="font-technical text-xs text-muted-foreground tabular-nums">
          {latestFetchedAt
            ? m.allowances_last_updated({ time: formatLogTime(latestFetchedAt, localeState.current) })
            : m.allowances_never_updated()}
        </span>
      {/if}
    {/snippet}
    {#snippet actions()}
      {#if hasEntries}
        <Button onclick={refreshAll} disabled={readState.refreshAllDisabled}>
          {#if readState.refreshingAll}<Spinner
              data-icon="inline-start"
              aria-label={m.allowances_loading()} />{:else}<RefreshCwIcon />{/if}
          {m.allowances_refresh_all()}
        </Button>
      {/if}
    {/snippet}
  </PageHeader>

  {#if readState.loading}
    <div class="allowance-grid" aria-label={m.allowances_loading()}>
      {#each [1, 2, 3, 4] as slot (slot)}<Skeleton class="h-48 w-full" />{/each}
    </div>
  {:else if readState.loadError && !hasEntries}
    <RequestFailure
      title={m.allowances_load_failed()}
      message={localizeBackendErrorMessage(readState.loadError)}
      retry={() => reading.retryTargets()}
      retrying={readState.fetching} />
  {:else if !hasEntries}
    <section class="route-section">
      <Empty.Root class="mx-auto my-auto w-full max-w-xl py-10">
        <Empty.Header>
          <Empty.Media variant="icon"><GaugeIcon /></Empty.Media><Empty.Title role="heading" aria-level={2}>
            {m.allowances_empty_title()}
          </Empty.Title><Empty.Description>{m.allowances_empty_description()}</Empty.Description>
        </Empty.Header><Empty.Content>
          <Button variant="outline" href="/admin/providers">{m.allowances_manage_providers()}</Button>
        </Empty.Content>
      </Empty.Root>
    </section>
  {:else}
    {#if readState.loadError}<RequestFailure
        title={m.allowances_stale_message()}
        message={localizeBackendErrorMessage(readState.loadError)}
        retry={() => reading.retryTargets()}
        retrying={readState.fetching} />{/if}

    <section
      class="route-section @container grid min-w-0 gap-2.5 [--resource-control-height:2rem]"
      aria-label={m.allowances_title()}>
      <ResourceToolbar
        {search}
        searchOnly
        label={m.allowances_search_label()}
        placeholder={m.allowances_search_placeholder()}>
        {#snippet actions()}
          <Button
            variant="outline"
            size="icon"
            class="size-9 @2xl:hidden"
            aria-label={m.resource_filter() + ' · ' + m.resource_sort()}
            aria-expanded={filtersOpen}
            aria-controls="allowance-filters"
            data-selected={hasFilters || filtersOpen}
            onclick={() => (filtersOpen = !filtersOpen)}>
            <SlidersHorizontalIcon />
          </Button>
          <div
            id="allowance-filters"
            class={cn(
              'order-last min-w-0 w-full grid-cols-2 gap-2 @2xl:grid @2xl:grid-cols-4 @4xl:order-none @4xl:w-auto @4xl:flex',
              filtersOpen ? 'grid' : 'hidden',
            )}>
            <Select.Root type="single" bind:value={catalogFilter}>
              <Select.Trigger
                class="min-w-0 w-full justify-between @4xl:w-auto @4xl:max-w-48"
                aria-label={catalogFilterLabel}>
                <span class="truncate">{catalogFilterLabel}</span>
              </Select.Trigger>
              <Select.Content>
                <Select.Group>
                  <Select.Item value="all">{m.allowances_filter_catalog_all()}</Select.Item>
                  {#each catalogOptions as option (option.value)}
                    <Select.Item value={option.value}>{option.label}</Select.Item>
                  {/each}
                </Select.Group>
              </Select.Content>
            </Select.Root>
            <Select.Root type="single" bind:value={conditionFilter}>
              <Select.Trigger
                class="min-w-0 w-full justify-between @4xl:w-auto @4xl:max-w-48"
                aria-label={conditionFilterLabel}>
                <span class="truncate">{conditionFilterLabel}</span>
              </Select.Trigger>
              <Select.Content>
                <Select.Group>
                  <Select.Item value="all">{m.allowances_filter_condition_all()}</Select.Item>
                  <Select.Item value="normal">{m.allowances_condition_normal()}</Select.Item>
                  <Select.Item value="tight">{m.allowances_condition_tight()}</Select.Item>
                  <Select.Item value="exhausted">{m.allowances_condition_exhausted()}</Select.Item>
                </Select.Group>
              </Select.Content>
            </Select.Root>
            <Select.Root type="single" bind:value={freshnessFilter}>
              <Select.Trigger
                class="min-w-0 w-full justify-between @4xl:w-auto @4xl:max-w-48"
                aria-label={freshnessFilterLabel}>
                <span class="truncate">{freshnessFilterLabel}</span>
              </Select.Trigger>
              <Select.Content>
                <Select.Group>
                  <Select.Item value="all">{m.allowances_filter_freshness_all()}</Select.Item>
                  <Select.Item value="fresh">{m.allowances_status_fresh()}</Select.Item>
                  <Select.Item value="stale">{m.allowances_status_stale()}</Select.Item>
                  <Select.Item value="error">{m.allowances_status_error()}</Select.Item>
                </Select.Group>
              </Select.Content>
            </Select.Root>
            <Select.Root type="single" bind:value={order}>
              <Select.Trigger aria-label={sorts.find((s) => s.id === order)?.label} class="min-w-0 w-full @4xl:w-auto">
                {sorts.find((s) => s.id === order)?.label}
              </Select.Trigger>
              <Select.Content>
                <Select.Group>
                  {#each sorts as sort (sort.id)}<Select.Item value={sort.id}>{sort.label}</Select.Item>{/each}
                </Select.Group>
              </Select.Content>
            </Select.Root>
          </div>
        {/snippet}
      </ResourceToolbar>
      <div class="flex min-w-0 flex-wrap items-center justify-between gap-x-4 gap-y-2">
        <div class="flex flex-wrap items-center gap-1.5">
          <ToggleGroup.Root
            type="multiple"
            variant="filter"
            size="chip"
            spacing={2}
            class="flex-wrap"
            aria-label={m.common_status()}
            bind:value={
              () => states.filter((state) => state.selected).map((state) => state.id),
              (values: string[]) => {
                const group = search.groups[0]
                if (group.selected.length && values.includes('all')) search.reset()
                else
                  search.setGroup(
                    group,
                    values.filter((id) => id !== 'all'),
                  )
              }
            }>
            {#each states as option (option.id)}
              <ToggleGroup.Item value={option.id}>{option.label} {option.count}</ToggleGroup.Item>
            {/each}
          </ToggleGroup.Root>
          {#if hasFilters}<Button variant="link" size="xs" onclick={resetFilters}>{m.resource_reset()}</Button>{/if}
        </div>
        <div class="ms-auto">{@render valueModeTabs()}</div>
      </div>
      {#if !modelOnly && visibleProviders.length}
        <section
          class="route-section flex min-w-0 flex-wrap items-center gap-x-4 gap-y-1.5 text-xs text-muted-foreground"
          aria-labelledby="allowance-summary-title">
          <h2 id="allowance-summary-title" class="sr-only">{m.allowances_summary_title()}</h2>
          <div class="flex items-center gap-2">
            <span>{m.allowances_account()}</span>
            {#if allResolved}
              <StatusIndicator
                compact
                label={conditionLabel(overallCondition)}
                tone={conditionStatusTone(overallCondition)} />
            {/if}
          </div>
          {#if !allResolved}
            <div class="flex items-center gap-2 text-sm text-muted-foreground">
              <Spinner aria-label={m.allowances_loading()} />
            </div>
          {:else}
            <div class="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1 text-sm">
              <p class="font-technical tabular-nums">
                {lowestRemaining == null
                  ? m.allowances_lowest_remaining({ value: '–' })
                  : m.allowances_lowest_remaining({
                      value: formatAllowancePercent(lowestRemaining, localeState.current),
                    })}
              </p>
              {#if summaryResetAt != null}
                <p class="font-technical tabular-nums"><AllowanceReset at={summaryResetAt} mode="next" /></p>
              {/if}
              {#if emptyWindows.length > 0}
                <Collapsible.Root open={exhaustedOpen} onOpenChange={(open: boolean) => (exhaustedOpen = open)}>
                  <Collapsible.Trigger
                    class="inline-flex cursor-pointer items-center gap-1 rounded-md text-sm text-destructive transition-colors duration-[140ms] hover:underline"
                    aria-expanded={exhaustedOpen}>
                    <ChevronDownIcon
                      class={cn('size-3.5 transition-transform duration-[140ms]', exhaustedOpen && 'rotate-180')}
                      aria-hidden="true" />
                    {m.allowances_exhausted_windows({ count: emptyWindows.length })}
                  </Collapsible.Trigger>
                  {#if exhaustedOpen}
                    <Collapsible.Content>
                      <ul class="mt-1 grid gap-1 text-sm" data-testid="allowance-empty-windows">
                        {#each emptyWindows as item (windowIds.get(item.allowance))}
                          <li>
                            {item.snapshot.provider_name} · {allowanceLabel(item.allowance)}
                            {#if item.allowance.reset_at != null}
                              <span class="font-technical text-muted-foreground tabular-nums">
                                · <AllowanceReset at={item.allowance.reset_at} />
                              </span>
                            {/if}
                          </li>
                        {/each}
                      </ul>
                    </Collapsible.Content>
                  {/if}
                </Collapsible.Root>
              {/if}
            </div>
          {/if}
          <div class="flex min-w-0 flex-wrap items-center gap-1 sm:ms-auto">
            <Button
              variant="ghost"
              size="sm"
              aria-label={m.allowances_timeline_title()}
              aria-expanded={insight === 'timeline'}
              onclick={() => {
                hoveredAllowanceId = null
                insight = insight === 'timeline' ? null : 'timeline'
              }}>
              {m.allowances_timeline_title()}
              {#if allResolved}<span class="text-xs tabular-nums text-muted-foreground">
                  {m.allowances_upcoming_count({ count: upcoming.length })}
                </span>{/if}
              <ChevronDownIcon data-icon="inline-end" class={insight === 'timeline' ? 'rotate-180' : undefined} />
            </Button>
            <Button
              variant="ghost"
              size="sm"
              aria-expanded={insight === 'forecast'}
              aria-label={m.allowances_forecast_title()}
              onclick={() => {
                hoveredAllowanceId = null
                insight = insight === 'forecast' ? null : 'forecast'
              }}>
              {m.allowances_forecast_title()}
              {#if allResolved}<span class={cn('tabular-nums', forecastSummary.willExhaust && 'text-warning')}>
                  {forecastSummary.willExhaust}
                </span>{/if}
              <ChevronDownIcon data-icon="inline-end" class={insight === 'forecast' ? 'rotate-180' : undefined} />
            </Button>
          </div>
        </section>
        {#if insight === 'timeline'}
          <section class="route-section border-y py-3" aria-labelledby="allowance-timeline-title">
            <h2 id="allowance-timeline-title" class="route-section-title">{m.allowances_timeline_title()}</h2>
            <div id="allowance-reset-timeline">
              {#if !allResolved}
                <div class="flex items-center gap-2">
                  <Spinner aria-label={m.allowances_loading()} />
                </div>
              {:else if futureTimeline.length === 0}
                <p class="text-sm text-muted-foreground">{m.allowances_timeline_empty()}</p>
              {:else if displayedTimeline.length === 0}
                <p class="text-sm text-muted-foreground">{m.allowances_timeline_preview_empty()}</p>
              {:else}
                <ol
                  class="grid max-h-72 grid-cols-1 gap-x-5 overflow-y-auto @2xl:grid-cols-2 @5xl:grid-cols-3"
                  aria-label={m.allowances_timeline_title()}>
                  {#each displayedTimeline as item (windowIds.get(item.allowance))}
                    {@const id = windowIds.get(item.allowance)!}
                    {@const time = allowanceResetText(item.allowance.reset_at, timelineNow, 'timeline')}
                    <li class="min-w-0">
                      <Tooltip.Root>
                        <Tooltip.Trigger
                          type="button"
                          class={buttonVariants({
                            variant: 'ghost',
                            class:
                              'h-auto min-h-6 w-full justify-start px-2 py-0.5 text-start font-normal whitespace-normal pointer-coarse:min-h-10',
                          })}
                          aria-controls={id}
                          aria-label={m.allowances_timeline_locate({
                            provider: item.snapshot.provider_name,
                            item: allowanceLabel(item.allowance),
                            time,
                          })}
                          onpointerenter={(event: PointerEvent) => {
                            if (event.pointerType !== 'touch') hoveredAllowanceId = id
                          }}
                          onpointerleave={() => (hoveredAllowanceId = null)}
                          onfocus={() => (focusedAllowanceId = id)}
                          onblur={() => (focusedAllowanceId = null)}
                          onclick={() => locateAllowance(id)}>
                          <span class="grid w-full min-w-0 grid-cols-[auto_minmax(0,1fr)] items-baseline gap-x-3">
                            <span class="font-technical text-xs text-muted-foreground tabular-nums">{time}</span>
                            <span class="line-clamp-2 text-sm break-words">
                              {item.snapshot.provider_name} · {compactAllowanceLabel(item.allowance)}
                            </span>
                          </span>
                        </Tooltip.Trigger>
                        <Tooltip.Content role="tooltip">
                          {m.allowances_reset_at({ time: formatLogTime(item.allowance.reset_at) })}
                        </Tooltip.Content>
                      </Tooltip.Root>
                    </li>
                  {/each}
                </ol>
              {/if}
              {#if allResolved && futureTimeline.length > timelinePreview.length}
                <Button
                  variant="ghost"
                  class="mt-2 w-full"
                  aria-expanded={timelineExpanded}
                  aria-controls="allowance-reset-timeline"
                  onclick={() => (timelineExpanded = !timelineExpanded)}>
                  {#if timelineExpanded}
                    <ChevronRightIcon data-icon="inline-start" class="-rotate-90" />
                    {m.allowances_timeline_collapse()}
                  {:else}
                    <ChevronDownIcon data-icon="inline-start" />
                    {m.allowances_timeline_expand()}
                  {/if}
                </Button>
              {/if}
            </div>
          </section>
        {:else if insight === 'forecast'}
          <section class="route-section grid gap-2 border-y py-3" aria-labelledby="allowance-forecast-title">
            <div class="flex items-center gap-1.5">
              <h2 id="allowance-forecast-title" class="route-section-title">{m.allowances_forecast_title()}</h2>
              <Field.Help hint={m.allowances_forecast_basis()} />
            </div>
            {#if !allResolved}
              <div class="flex items-center gap-2">
                <Spinner aria-label={m.allowances_loading()} />
              </div>
            {:else}
              <ul class="grid max-w-lg grid-cols-3 gap-x-4 gap-y-2">
                <li
                  class="grid gap-0.5"
                  data-testid="allowance-forecast-exhausted"
                  aria-label={m.allowances_forecast_exhausted_count({ count: forecastSummary.exhausted })}>
                  <span
                    class={cn(
                      'font-technical text-lg font-semibold tabular-nums',
                      forecastSummary.exhausted > 0 ? 'text-destructive' : 'text-muted-foreground',
                    )}>
                    {forecastSummary.exhausted}
                  </span>
                  <span class="text-xs text-muted-foreground">{m.allowances_forecast_exhausted()}</span>
                </li>
                <li
                  class="grid gap-0.5"
                  data-testid="allowance-forecast-will-exhaust"
                  aria-label={m.allowances_forecast_will_exhaust_count({ count: forecastSummary.willExhaust })}>
                  <span
                    class={cn(
                      'font-technical text-lg font-semibold tabular-nums',
                      forecastSummary.willExhaust > 0 ? 'text-warning' : 'text-muted-foreground',
                    )}>
                    {forecastSummary.willExhaust}
                  </span>
                  <span class="text-xs text-muted-foreground">{m.allowances_forecast_will_exhaust()}</span>
                </li>
                <li
                  class="grid gap-0.5"
                  data-testid="allowance-forecast-no-risk"
                  aria-label={m.allowances_forecast_no_risk_count({ count: forecastSummary.noRisk })}>
                  <span class="font-technical text-lg font-semibold tabular-nums">{forecastSummary.noRisk}</span>
                  <span class="text-xs text-muted-foreground">{m.allowances_forecast_no_risk()}</span>
                </li>
                {#if forecastSummary.unknown > 0}
                  <li class="col-span-3 text-xs text-muted-foreground" data-testid="allowance-forecast-unknown">
                    {m.allowances_forecast_unknown_count({ count: forecastSummary.unknown })}
                  </li>
                {/if}
              </ul>
              <p class="font-technical mt-1 text-sm tabular-nums">
                {forecastSummary.lowestProjected != null
                  ? m.allowances_forecast_lowest({
                      value: formatAllowancePercent(forecastSummary.lowestProjected, localeState.current),
                    })
                  : forecastSummary.exhausted > 0
                    ? m.allowances_forecast_windows_exhausted()
                    : m.allowances_forecast_no_projection()}
              </p>
              {#if forecastSummary.exhaustedItems.length > 0 || forecastSummary.willExhaustItems.length > 0}
                {#if willExhaustOpen}
                  <ul class="mt-2 grid gap-1 text-sm" data-testid="allowance-forecast-items">
                    {#each [...forecastSummary.exhaustedItems, ...forecastSummary.willExhaustItems] as item (item.allowance)}
                      <li>
                        {forecastItemCopy(item)}
                        {#if forecastBucket(item.allowance) === 'exhausted' && item.allowance.reset_at != null}
                          · <AllowanceReset at={item.allowance.reset_at} />
                        {/if}
                      </li>
                    {/each}
                  </ul>
                {/if}
                <button
                  type="button"
                  class="mt-1 inline-flex cursor-pointer items-center gap-1 justify-self-start rounded-md text-sm text-muted-foreground transition-colors duration-[140ms] hover:text-foreground hover:underline"
                  aria-expanded={willExhaustOpen}
                  onclick={() => (willExhaustOpen = !willExhaustOpen)}>
                  {#if willExhaustOpen}
                    {m.allowances_forecast_collapse()}
                  {:else}
                    {m.allowances_forecast_show_items({
                      count: forecastSummary.exhaustedItems.length + forecastSummary.willExhaustItems.length,
                    })}
                  {/if}
                </button>
              {/if}
            {/if}
          </section>
        {/if}
      {/if}
    </section>
    <section class="route-section -mt-4" aria-label={m.allowances_cards_title()}>
      {#if visibleProviders.length === 0}
        <Empty.Root class="p-8">
          <Empty.Header><Empty.Description>{m.allowances_filter_empty()}</Empty.Description></Empty.Header>
          <Empty.Content>
            <Button
              variant="outline"
              onclick={() => {
                resetFilters()
                search.view.query = ''
              }}>
              {m.resource_clear()}
            </Button>
          </Empty.Content>
        </Empty.Root>
      {:else}
        <ul class="allowance-grid" aria-label={m.allowances_cards_title()}>
          {#each visibleProviders as provider (provider.target.provider_id)}
            {@render providerCard(provider)}
          {/each}
        </ul>
      {/if}
    </section>
  {/if}
</RoutePage>

<style>
.allowance-grid {
  display: grid;
  grid-template-columns: minmax(0, 1fr);
  gap: 0.875rem;
}
@container route-page (min-width: 37rem) {
  .allowance-grid {
    grid-template-columns: repeat(2, minmax(0, 1fr));
  }
}
@container route-page (min-width: 56rem) {
  .allowance-grid {
    grid-template-columns: repeat(3, minmax(0, 1fr));
  }
}
@container route-page (min-width: 76rem) {
  .allowance-grid {
    grid-template-columns: repeat(4, minmax(0, 1fr));
  }
}
:global(html[data-background]:not([data-background='none'])) .allowance-grid :global(.allowance-card) {
  background: color-mix(in oklab, var(--card) 58%, transparent);
  backdrop-filter: blur(12px);
}
.allowance-grid :global([data-slot='card-footer']) {
  background: transparent;
}
</style>
