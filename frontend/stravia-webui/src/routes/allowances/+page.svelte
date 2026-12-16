<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { snapshot } from '$app/navigation'
import { page } from '$app/state'
import { createResourceSearch } from '#lib/resource-search.svelte.js'
import ResourceToolbar from '#lib/components/resource-toolbar.svelte'
import ProviderMark from '#lib/components/provider-mark.svelte'
import { allowanceMatrix } from '#lib/provider-allowance-matrix.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import { onMount } from 'svelte'
import { useQueryClient } from '@tanstack/svelte-query'
import ChevronDownIcon from '@lucide/svelte/icons/chevron-down'
import ChevronRightIcon from '@lucide/svelte/icons/chevron-right'
import CircleHelpIcon from '@lucide/svelte/icons/circle-help'
import ShieldCheckIcon from '@lucide/svelte/icons/shield-check'
import SlidersHorizontalIcon from '@lucide/svelte/icons/sliders-horizontal'
import GaugeIcon from '@lucide/svelte/icons/gauge'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Progress } from '#lib/components/ui/progress/index.js'
import * as Collapsible from '#lib/components/ui/collapsible/index.js'
import * as Accordion from '#lib/components/ui/accordion/index.js'
import * as Empty from '#lib/components/ui/empty/index.js'
import * as Alert from '#lib/components/ui/alert/index.js'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import { SvelteMap, SvelteSet } from 'svelte/reactivity'
import { toast } from 'svelte-sonner'

import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { formatDate, formatLogTime, formatMonthDay, formatTime } from '#lib/format.js'
import { localeState } from '#lib/localization.svelte.js'
import { verificationLinks } from '#lib/provider-account-hold.js'
import {
  allowanceDisplayKind,
  allowanceLabel,
  allowancePeriod,
  allowanceReading,
  allowanceStateOptions,
  allowanceStatus,
  allowanceTime,
  allowanceWindowAlert,
  allowanceErrorMessage,
  allowanceRefreshFailure,
  formatAllowancePercent,
} from '#lib/provider-allowance-format.js'
import { ProviderAllowanceRead, type AllowanceRow } from '#lib/provider-allowance-read.svelte.js'
import type { ProviderAllowanceReadEntry } from '#lib/provider-allowance-read.js'
import {
  allowanceSpecialState,
  effectiveAllowanceCondition,
  forecastBucket,
  nextRelevantResetAt,
  projectedRemainingPercent,
  type AllowanceWindow,
  summarizeAllowance,
  summarizeForecast,
  usableRemainingPercent,
  worstAllowanceCondition,
} from '#lib/provider-allowance-summary.js'
import type {
  Allowance,
  AllowanceCondition,
  ModelAllowance,
  ProviderAccountHold,
  ProviderAllowanceSnapshot,
  ProviderAllowanceStatus,
  ProviderAllowanceTarget,
} from '#lib/types.js'
import PageHeader from '#lib/components/page-header.svelte'
import RoutePage from '#lib/components/route-page.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import { Badge, type BadgeVariant } from '#lib/components/ui/badge/index.js'
import { Button, buttonVariants } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'
import * as Table from '#lib/components/ui/table/index.js'
import * as Tabs from '#lib/components/ui/tabs/index.js'
import * as Tooltip from '#lib/components/ui/tooltip/index.js'
import AccountHoldBadge from '#lib/components/account-hold-badge.svelte'
import AllowanceSuspension from '#lib/components/allowance-suspension.svelte'
import ProviderAccountHoldPanel from '#lib/components/provider-account-hold-panel.svelte'
import { cn } from '#lib/utils.js'
import { isPlainObject, parseEnum, parseString, readViewState, writeViewState } from '#lib/view-state-storage.js'

interface VisibleProvider extends ProviderAllowanceReadEntry {
  summary: AllowanceRow['summary']
  allowances: Allowance[]
}

interface VisibleAllowance {
  snapshot: ProviderAllowanceSnapshot
  allowance: Allowance
}

type AllowanceValueMode = 'remaining' | 'used'

interface AllowancesSnapshot {
  catalogFilter: string
  conditionFilter: 'all' | AllowanceCondition
  freshnessFilter: 'all' | ProviderAllowanceStatus
  expandedProviderIds: string[]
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
const reading = new ProviderAllowanceRead(useQueryClient(), { providers: admin.providers.list, ...admin.allowances })
const readState = $derived(reading.snapshot)
let catalogFilter = $state(storedFilters?.catalogFilter ?? 'all')
let conditionFilter = $state<'all' | AllowanceCondition>(storedFilters?.conditionFilter ?? 'all')
let freshnessFilter = $state<'all' | ProviderAllowanceStatus>(storedFilters?.freshnessFilter ?? 'all')
let valueMode = $state<AllowanceValueMode>('remaining')
const expandedProviderIds = new SvelteSet<string>()
// A connection deep link takes precedence without replacing the saved matrix filters.
const focusedProvider = $derived(page.url.searchParams.get('provider'))
let order = $state('risk')
let filtersOpen = $state(false)
let focusedExpanded = $derived(Boolean(focusedProvider))
let timelineExpanded = $state(false)
let exhaustedOpen = $state(false)
let willExhaustOpen = $state(false)
let hoveredAllowanceId = $state<string | null>(null)
let focusedAllowanceId = $state<string | null>(null)

snapshot<AllowancesSnapshot>({
  id: 'allowances',
  capture: () => ({
    catalogFilter,
    conditionFilter,
    freshnessFilter,
    expandedProviderIds: [...expandedProviderIds],
    order,
  }),
  restore: (value) => {
    order = value.order

    catalogFilter = value.catalogFilter
    conditionFilter = value.conditionFilter
    freshnessFilter = value.freshnessFilter
    expandedProviderIds.clear()
    for (const providerId of value.expandedProviderIds) {
      expandedProviderIds.add(providerId)
    }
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

function setProviderExpanded(providerId: string, open: boolean): void {
  if (focusedProvider) focusedExpanded = open
  else if (open) expandedProviderIds.add(providerId)
  else expandedProviderIds.delete(providerId)
}

const collator = $derived(new Intl.Collator(localeState.current, { sensitivity: 'base', numeric: true }))
const hasEntries = $derived(readState.entries.length > 0)
const entries = $derived(readState.entries)
function visibleEntry({ entry, summary }: AllowanceRow, condition: 'all' | AllowanceCondition): VisibleProvider {
  const allowances = entry.snapshot?.allowances ?? []
  if (condition === 'all' || !entry.snapshot) return { ...entry, summary, allowances }
  // 条件筛选只比较账户窗口；模型不参与账户汇总、守护或重置定位。
  const matched = allowances.filter(
    (item) => !allowanceSpecialState(item) && effectiveAllowanceCondition(item) === condition,
  )
  return {
    ...entry,
    allowances: matched,
    summary: summarizeAllowance({
      ...entry.snapshot,
      status: summary.state === 'stale' ? 'stale' : entry.snapshot.status,
      allowances: matched,
      models: [],
    }),
  }
}
const periods = $derived({
  '5h': m.allowances_period_five_hour(),
  daily: m.allowances_period_daily(),
  weekly: m.allowances_period_weekly(),
  monthly: m.allowances_period_monthly(),
  billing_cycle: m.allowances_label_billing_cycle(),
})
const search = createResourceSearch({
  scope: () => 'admin/providers/allowances',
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
  if (focusedProvider) {
    const row = reading.rows.get(focusedProvider)
    return row ? [visibleEntry(row, 'all')] : []
  }
  return search.rows.toSorted((a, b) => {
    if (order === 'risk' && rank(a) !== rank(b)) return rank(b) - rank(a)
    if (order === 'reset' && a.summary.earliestReset !== b.summary.earliestReset)
      return (a.summary.earliestReset ?? Infinity) - (b.summary.earliestReset ?? Infinity)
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
const valueModeLabel = $derived(valueMode === 'used' ? m.allowances_used() : m.allowances_remaining())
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
        item.allowance.reset_at != null,
    )
    .sort(
      (left, right) =>
        left.allowance.reset_at - right.allowance.reset_at ||
        collator.compare(left.snapshot.provider_name, right.snapshot.provider_name) ||
        collator.compare(allowanceLabel(left.allowance), allowanceLabel(right.allowance)),
    ),
)
const timelineNow = $derived.by(() => {
  // 时间窗口跟随读取快照更新，不因搜索、展开或悬停重算，也不增加独立计时器。
  void readState
  return Date.now()
})
// 展示范围与预报统计分开；过去的重置时间仍可能携带有效的耗尽证据。
const futureTimeline = $derived(timeline.filter(({ allowance }) => allowance.reset_at > timelineNow))
const timelinePreview = $derived(
  futureTimeline
    .filter(({ allowance }) => allowance.reset_at <= timelineNow + TIMELINE_PREVIEW_WINDOW_MS)
    .slice(0, TIMELINE_PREVIEW_LIMIT),
)
const displayedTimeline = $derived(timelineExpanded ? futureTimeline : timelinePreview)
const highlightedAllowanceId = $derived.by(() => {
  const id = hoveredAllowanceId ?? focusedAllowanceId
  return displayedTimeline.some(({ allowance }) => windowIds.get(allowance) === id) ? id : null
})
const nextResetAt = $derived(nextRelevantResetAt(visibleAllowances.map(({ allowance }) => allowance)))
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
  const counts = summarizeForecast(timeline.map(({ allowance }) => allowance))
  const exhaustedItems = timeline.filter(({ allowance }) => forecastBucket(allowance) === 'exhausted')
  const willExhaustItems = timeline.filter(({ allowance }) => forecastBucket(allowance) === 'will_exhaust')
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

async function requestVerificationLinks(provider: VisibleProvider) {
  const outcome = await reading.refreshProvider(provider.target.provider_id)
  if (outcome.status === 'failed') throw outcome.error
  if (outcome.status === 'ignored') return null

  const { snapshot } = outcome
  if (snapshot.error?.category === 'verification_required') {
    const verification = snapshot.error.verification
    return verificationLinks(verification?.url, verification?.learn_more_url)
  }
  if (snapshot.error) {
    return { message: allowanceErrorMessage(snapshot.error.category) }
  }
  if (snapshot.status === 'fresh' && !snapshot.account_hold) {
    toast.success(m.allowances_refreshed_provider({ provider: provider.target.provider_name }))
  }
  return null
}

function resetGrantReason(grant: {
  id: string
  remaining: number
  usable: boolean
  unavailable_reason?: string | null
  expires_at?: number | null
}): string | undefined {
  if (grant.expires_at != null && grant.expires_at <= Date.now()) return m.allowances_grant_expired()
  if (grant.remaining === 0) return m.allowances_grant_exhausted()
  if (grant.usable) return undefined
  switch (grant.unavailable_reason) {
    case 'expired':
      return m.allowances_grant_expired()
    case 'not_started':
      return m.allowances_grant_not_started()
    case 'paused':
      return m.allowances_grant_paused()
    case 'not_limited':
      return m.allowances_grant_not_limited()
    case 'cooldown':
      return m.allowances_grant_cooldown()
    case 'ineligible':
      return m.allowances_grant_ineligible()
    case 'exhausted':
      return m.allowances_grant_exhausted()
    default:
      return m.allowances_grant_unavailable()
  }
}

async function resetGrant(provider: VisibleProvider, grantId: string): Promise<void> {
  const result = await reading.resetProvider(provider.target.provider_id, grantId)
  if (result.status === 'ignored') return
  if (result.status === 'failed') {
    const unknownRequest =
      result.error != null &&
      typeof result.error === 'object' &&
      'code' in result.error &&
      result.error.code === 'PROVIDER_ALLOWANCE_RESET_UNKNOWN_REQUEST'
    toast.error(unknownRequest ? m.allowances_reset_unknown_request() : m.allowances_reset_uncertain())
    if (result.refreshError) toast.warning(m.allowances_reset_uncertain_refresh_failed())
    return
  }
  switch (result.outcome) {
    case 'reset':
      toast.success(m.allowances_reset_success())
      break
    case 'already_used':
      toast.info(m.allowances_reset_already_used())
      break
    case 'not_limited':
      toast.info(m.allowances_reset_not_limited())
      break
    case 'cooldown':
      toast.info(m.allowances_reset_cooldown())
      break
    case 'ineligible':
      toast.info(m.allowances_reset_ineligible())
      break
    case 'unavailable':
      toast.info(m.allowances_reset_unavailable())
      break
  }
  if (result.refreshError) toast.warning(m.allowances_reset_refresh_failed())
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
): { label: string; variant: BadgeVariant; className?: string } | undefined {
  if (snapshot.status === 'fresh') return undefined
  if (snapshot.status === 'error') {
    if (accountHold) return undefined
    if (snapshot.error?.category === 'verification_required') {
      return {
        label:
          snapshot.error.verification?.kind === 'appeal'
            ? m.allowances_status_appeal_required()
            : m.allowances_status_verification_required(),
        variant: 'outline',
        className: 'border-warning/40 text-warning',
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
  const label = allowanceLabel(item.allowance)
  const reset = item.allowance.reset_at
  if (forecastBucket(item.allowance) === 'exhausted') {
    return item.allowance.forecast.exhausts_at == null
      ? m.allowances_forecast_exhausted_item_resets({
          provider,
          item: label,
          reset: formatLogTime(reset, localeState.current),
        })
      : m.allowances_forecast_exhausted_at_resets({
          provider,
          item: label,
          time: formatLogTime(item.allowance.forecast.exhausts_at, localeState.current),
          reset: formatLogTime(reset, localeState.current),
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

function conditionTextClass(condition: AllowanceCondition | undefined): string {
  return condition === 'exhausted' ? 'text-destructive' : condition === 'tight' ? 'text-warning' : ''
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

function resetDisplay(allowance: Allowance): string {
  return allowance.reset_at != null ? formatLogTime(allowance.reset_at, localeState.current) : '–'
}

function triggeredSuspension(provider: VisibleProvider, allowance: Allowance): boolean {
  return Boolean(provider.snapshot?.suspension?.triggered_keys.includes(allowance.key))
}
</script>

<svelte:head><title>{m.allowances_title()} · Stravia</title></svelte:head>

{#snippet conditionMark(condition: AllowanceCondition | undefined)}
  {#if condition === 'tight'}
    <span class="sr-only">{conditionLabel(condition)}</span>
  {:else if condition === 'exhausted'}
    <span class="size-1.5 shrink-0 rotate-45 rounded-[1px] bg-destructive" aria-hidden="true"></span>
    <span class="sr-only">{conditionLabel(condition)}</span>
  {/if}
{/snippet}

{#snippet allowanceValue(allowance: Allowance, value: string, historical: boolean)}
  {@const special = allowanceSpecialState(allowance)}
  {@const muted = historical || special === 'disabled'}
  {@const condition = historical || special ? undefined : effectiveAllowanceCondition(allowance)}
  <span
    class={cn(
      'font-technical inline-flex items-center gap-1.5 tabular-nums',
      'min-w-0 whitespace-normal wrap-anywhere',
      muted ? 'text-muted-foreground' : conditionTextClass(condition),
    )}>
    {@render conditionMark(condition)}{value}
  </span>
{/snippet}

{#snippet allowanceMeter(allowance: Allowance, percent: number | undefined, className: string, decorative: boolean)}
  {#if percent != null}
    <Progress
      value={Math.min(100, Math.max(0, percent))}
      class={cn('h-1.5 shrink-0', meterToneClass(effectiveAllowanceCondition(allowance)), className)}
      aria-hidden={decorative ? 'true' : undefined}
      aria-label={decorative ? undefined : `${allowanceLabel(allowance)} ${valueModeLabel}`} />
  {/if}
{/snippet}

{#snippet windowReading(provider: VisibleProvider, window: AllowanceWindow, standalone: boolean)}
  {@const { item, model } = window}
  {@const historical = provider.summary.state === 'stale'}
  {@const special = allowanceSpecialState(item)}
  {@const muted = historical || special === 'disabled'}
  {@const readingValue = allowanceReading(item, valueMode, localeState.current)}
  {@const id = model ? undefined : windowIds.get(item)}
  <div
    {id}
    tabindex="-1"
    onfocus={() => (focusedAllowanceId = id ?? null)}
    onblur={() => (focusedAllowanceId = null)}
    data-highlighted={highlightedAllowanceId === id ? 'true' : undefined}
    class={cn(
      'flex min-w-0 scroll-m-4 flex-col gap-1 rounded-sm',
      muted && 'text-muted-foreground',
      highlightedAllowanceId === id && 'bg-accent ring-2 ring-primary ring-offset-2 ring-offset-background',
    )}>
    <div class="flex min-w-0 flex-wrap items-baseline justify-end gap-x-2 gap-y-0.5">
      {#if standalone}
        <span class="me-auto min-w-0 text-xs wrap-anywhere">
          {model ? `${model} · ${allowanceLabel(item)}` : allowanceLabel(item)}
        </span>
      {/if}
      <span
        class={cn(
          'font-technical inline-flex min-w-0 flex-wrap items-center justify-end gap-1 text-right text-sm font-semibold tabular-nums wrap-anywhere',
          !historical && !special && conditionTextClass(effectiveAllowanceCondition(item)),
        )}>
        {#if !model && provider.snapshot?.guard_supported && item.guarded}
          <ShieldCheckIcon class="size-3 shrink-0 text-primary" aria-hidden="true" />
          <span class="sr-only">{m.allowances_guard_enabled()}</span>
        {/if}
        {readingValue.value}
      </span>
    </div>
    {#if !muted}{@render allowanceMeter(item, readingValue.percent, 'w-full h-1', true)}{/if}
  </div>
{/snippet}

{#snippet windowAlert(window: AllowanceWindow, label?: string)}
  {@const alert = allowanceWindowAlert(window)}
  {#if alert}
    <div class="flex flex-wrap items-center gap-x-2 gap-y-0.5 text-xs text-muted-foreground">
      {#if label}<span class="font-medium text-foreground wrap-anywhere">{label}</span>{/if}
      <StatusIndicator compact {...alert} />
      {#if window.item.reset_at != null}
        <span>{m.allowances_reset_at({ time: allowanceTime(window.item.reset_at) })}</span>
      {/if}
    </div>
  {/if}
{/snippet}

{#snippet readingList(provider: VisibleProvider, windows: AllowanceWindow[], showAlerts: boolean, label?: string)}
  {#if windows.length}
    <ul
      aria-label={label}
      class={cn(
        'grid min-w-0 grid-cols-1 gap-x-5 gap-y-3 not-first:border-t not-first:pt-3',
        !label && windows.length > 1 ? '@sm:grid-cols-[repeat(auto-fill,11.5rem)]' : 'max-w-[34.5rem]',
      )}>
      {#each windows as window (window.model ? window.item : windowIds.get(window.item))}
        <li class="flex min-w-0 flex-col gap-1.5">
          {@render windowReading(provider, window, true)}
          {#if showAlerts && window.risk}{@render windowAlert(window)}{/if}
        </li>
      {/each}
    </ul>
  {/if}
{/snippet}

{#snippet allowanceChips(provider: VisibleProvider, matrix: ReturnType<typeof allowanceMatrix>)}
  {@const providerId = provider.target.provider_id}
  {#if provider.pending}
    <div class="flex min-h-10 items-center" data-testid={`allowance-loading-${providerId}`}>
      <Spinner aria-label={m.allowances_loading()} />
    </div>
  {:else if provider.failed}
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
    <div class="@container grid min-w-0 gap-2">
      {#if matrix.rows.length}
        {@const many = matrix.columns.length > 2}
        <div class={cn('min-w-0', many ? 'max-w-[46rem]' : 'max-w-[34.5rem]')}>
          <Table.Root class={cn('table-fixed', many && 'block @xl:table')} aria-label={m.allowances_matrix_title()}>
            <Table.Header class={many ? 'sr-only @xl:not-sr-only' : undefined}>
              <Table.Row class="hover:bg-transparent">
                <Table.Head
                  scope="col"
                  class={cn('h-6 ps-0 text-xs text-muted-foreground', many ? 'w-[23%]' : 'w-[36%]')}>
                  {valueModeLabel}
                </Table.Head>
                {#each matrix.columns as period (period)}
                  <Table.Head
                    scope="col"
                    class="h-6 px-1 text-end text-xs whitespace-normal text-muted-foreground @md:px-2">
                    {periods[period]}
                  </Table.Head>
                {/each}
              </Table.Row>
            </Table.Header>
            <Table.Body class={many ? 'block @xl:table-row-group' : undefined}>
              {#each matrix.rows as row (row.id)}
                <Table.Row
                  class={cn(
                    'border-border/50 hover:bg-transparent',
                    many && 'grid @xl:table-row',
                    many && (matrix.columns.length === 4 ? 'grid-cols-2 @sm:grid-cols-4' : 'grid-cols-3'),
                    matrix.columns.length === 5 && '@sm:grid-cols-5',
                  )}>
                  <Table.Head
                    scope="row"
                    class="col-span-full h-auto py-2 ps-0 pe-1 text-xs whitespace-normal wrap-anywhere @md:text-sm">
                    {row.name ?? m.allowances_primary_pool()}
                  </Table.Head>
                  {#each matrix.columns as period (period)}
                    {@const window = row.cells[period]}
                    <Table.Cell class="px-1 py-2 text-end whitespace-normal @md:px-2">
                      {#if many}
                        <span aria-hidden="true" class="block text-xs text-muted-foreground @xl:hidden">
                          {periods[period]}
                        </span>
                      {/if}
                      {#if window}
                        {@render windowReading(provider, window, false)}
                      {:else}<span class="text-muted-foreground">—</span>{/if}
                    </Table.Cell>
                  {/each}
                </Table.Row>
              {/each}
            </Table.Body>
          </Table.Root>
        </div>
        {#if matrix.alertCount}
          {#each matrix.rows as row (row.id)}
            {#each matrix.columns as period (period)}
              {@const window = row.cells[period]}
              {#if window?.risk}
                {@render windowAlert(window, `${row.name ?? m.allowances_primary_pool()} · ${periods[period]}`)}
              {/if}
            {/each}
          {/each}
        {/if}
      {/if}
      {@render readingList(provider, matrix.singles, matrix.alertCount > 0)}
      {@render readingList(provider, matrix.measured, matrix.alertCount > 0, m.allowances_measured())}
      {@render readingList(provider, matrix.balances, matrix.alertCount > 0, m.allowances_balances())}
      {#if matrix.hiddenModels}
        <Button
          variant="link"
          size="sm"
          class="relative z-10 justify-self-start px-0"
          onclick={() => setProviderExpanded(providerId, true)}>
          {m.allowances_more_models({ count: matrix.hiddenModels })}
        </Button>
      {/if}
    </div>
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
        <Button
          variant="link"
          size="sm"
          href={`/admin/providers/${encodeURIComponent(provider.target.provider_id)}?view=connection`}>
          {m.allowances_manage_providers()}
        </Button>
      </Alert.Description>
    </Alert.Root>
  {/if}
  {#if !hasVerificationPanel && !provider.credentialInvalid && snapshot?.error}
    <Alert.Root variant={snapshot.status === 'stale' ? 'warning' : 'destructive'} role="status">
      <Alert.Description>
        {snapshot.status === 'stale' ? `${m.allowances_stale_message()} ` : ''}{allowanceErrorMessage(
          snapshot.error.category,
        )}
      </Alert.Description>
    </Alert.Root>
  {/if}
{/snippet}

{#snippet providerExpandedAlerts(provider: VisibleProvider)}
  {@const snapshot = provider.snapshot}
  {@const accountHold = snapshot?.account_hold ?? provider.target.account_hold ?? null}
  {@const legacyVerification =
    !accountHold && !provider.credentialInvalid && snapshot?.error?.category === 'verification_required'
      ? { kind: snapshot.error.verification?.kind ?? 'verify' }
      : undefined}
  {#if accountHold || legacyVerification}
    <ProviderAccountHoldPanel
      providerId={provider.target.provider_id}
      providerName={provider.target.provider_name}
      hold={accountHold ?? undefined}
      {legacyVerification}
      requestAllowanceLinks={legacyVerification ? () => requestVerificationLinks(provider) : undefined}
      disabled={!provider.canRefresh}
      fallbackAccountLabel={snapshot?.account_label}
      descriptionPrefix={snapshot?.status === 'stale' ? m.allowances_stale_message() : undefined}
      testId={`allowance-${accountHold ? 'account-hold' : 'verification'}-${provider.target.provider_id}`} />
  {/if}
  {#if snapshot?.missing_guarded_keys?.length}
    <Alert.Root variant="warning">
      <Alert.Title>{m.allowances_missing_guards()}</Alert.Title>
      <Alert.Description>
        {#each snapshot.missing_guarded_keys as key (key)}
          <div class="flex flex-wrap items-center gap-2">
            <span class="font-technical break-all">{key}</span>
            <Button
              variant="outline"
              size="sm"
              disabled={!provider.canSaveGuards}
              aria-busy={provider.savingGuards}
              onclick={() => reading.setGuard(snapshot.provider_id, key, false)}>
              {#if provider.savingGuards}<Spinner
                  aria-hidden="true" />{m.allowances_guard_saving()}{:else}{m.allowances_remove_guard({ key })}{/if}
            </Button>
          </div>
        {/each}
      </Alert.Description>
    </Alert.Root>
  {/if}
  {#if provider.checkError != null}
    <Alert.Root variant="warning" role="status">
      <Alert.Description>{localizeBackendErrorMessage(provider.checkError)}</Alert.Description>
    </Alert.Root>
  {/if}
  {#if provider.refreshError != null}
    <Alert.Root variant="warning" role="status">
      <Alert.Description>
        {m.allowances_guard_refresh_failed()}
        {localizeBackendErrorMessage(provider.refreshError)}
      </Alert.Description>
    </Alert.Root>
  {/if}
  {#if provider.guardError != null}
    <Alert.Root variant="destructive">
      <Alert.Description>{localizeBackendErrorMessage(provider.guardError)}</Alert.Description>
    </Alert.Root>
  {/if}
{/snippet}

{#snippet guardControl(provider: VisibleProvider, snapshot: ProviderAllowanceSnapshot, allowance: Allowance)}
  <span class="inline-flex items-center gap-2">
    <span class="hidden text-xs text-muted-foreground @xl:inline">{m.allowances_guard_column()}</span>
    <Tooltip.Root delayDuration={0}>
      <Tooltip.Trigger
        type="button"
        class="inline-flex shrink-0 items-center justify-center rounded-md text-muted-foreground transition-colors duration-[140ms] ease-[cubic-bezier(0.2,0,0,1)] hover:text-foreground"
        aria-label={m.allowances_guard_help_label()}>
        <CircleHelpIcon class="size-3.5" />
      </Tooltip.Trigger>
      <Tooltip.Content class="max-w-80 text-pretty">{m.allowances_guard_help()}</Tooltip.Content>
    </Tooltip.Root>
    <Switch
      bind:checked={
        () => allowance.guarded,
        (checked: boolean) => {
          void reading.setGuard(snapshot.provider_id, allowance.key, checked)
        }
      }
      disabled={!provider.canSaveGuards}
      aria-busy={provider.savingGuards}
      aria-label={m.allowances_guard_item({ item: allowanceLabel(allowance) })} />
  </span>
{/snippet}

{#snippet windowForecast(item: Allowance)}
  {@const projected = projectedRemainingPercent(item)}
  {#if forecastBucket(item) === 'will_exhaust'}
    <span class="text-xs text-warning">
      {item.forecast.exhausts_at == null
        ? m.allowances_forecast_will_exhaust()
        : m.allowances_depleted_by({ time: allowanceTime(item.forecast.exhausts_at) })}
    </span>
  {:else if projected != null}
    <span class="text-xs text-muted-foreground">
      {m.allowances_projected({ value: formatAllowancePercent(projected, localeState.current) })}
    </span>
  {/if}
{/snippet}

{#snippet allowanceDetailTable(provider: VisibleProvider)}
  {@const snapshot = provider.snapshot}
  {@const guardSnapshot = snapshot?.guard_supported ? snapshot : undefined}
  <Table.Root
    class="block table-fixed @2xl:table"
    aria-label={m.allowances_provider_details({ provider: provider.target.provider_name })}>
    <colgroup class="hidden @2xl:table-column-group">
      <col />
      <col class="w-24 @md:w-44" />
      <col class="hidden w-48 @2xl:table-column" />
      {#if guardSnapshot}<col class="w-52" />{/if}
    </colgroup>
    <Table.Header class="sr-only">
      <Table.Row>
        <Table.Head>{m.allowances_item()}</Table.Head>
        <Table.Head>{valueModeLabel}</Table.Head>
        <Table.Head class="hidden @2xl:table-cell">{m.allowances_reset()}</Table.Head>
        {#if guardSnapshot}<Table.Head>{m.allowances_guard_column()}</Table.Head>{/if}
      </Table.Row>
    </Table.Header>
    <Table.Body class="block @2xl:table-row-group">
      {#each provider.allowances as allowance (windowIds.get(allowance))}
        {@const triggered = triggeredSuspension(provider, allowance)}
        {@const historical = provider.summary.state === 'stale'}
        {@const readingValue = allowanceReading(allowance, valueMode, localeState.current)}
        <Table.Row
          class={cn(
            'grid grid-cols-[minmax(0,1fr)_auto] items-center py-1 last:border-b-0 hover:bg-muted/30 @2xl:table-row @2xl:h-8 @2xl:py-0',
            triggered && 'bg-warning/10 hover:bg-warning/15',
          )}>
          <Table.Cell class="col-span-2 ps-0 py-1 whitespace-normal">
            <div class="flex min-w-0 flex-wrap items-center gap-2">
              <span class="min-w-0 break-words font-medium">{allowanceLabel(allowance)}</span>
              {#if triggered}<Badge variant="outline">{m.allowances_suspension_trigger()}</Badge>{/if}
              {#if !historical && !allowanceSpecialState(allowance)}{@render windowForecast(allowance)}{/if}
              {#if allowance.reset_at != null}
                <span class="font-technical text-xs text-muted-foreground tabular-nums @2xl:hidden">
                  {m.allowances_reset_at({ time: resetDisplay(allowance) })}
                </span>
              {/if}
            </div>
          </Table.Cell>
          <Table.Cell class="py-1">
            <div class="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1">
              {@render allowanceValue(allowance, readingValue.value, historical)}
              {#if !historical}{@render allowanceMeter(
                  allowance,
                  readingValue.percent,
                  'hidden w-16 @md:block',
                  false,
                )}{/if}
            </div>
          </Table.Cell>
          <Table.Cell class="font-technical hidden py-1 text-muted-foreground tabular-nums @2xl:table-cell">
            {resetDisplay(allowance)}
          </Table.Cell>
          {#if guardSnapshot}
            <Table.Cell class="py-1">{@render guardControl(provider, guardSnapshot, allowance)}</Table.Cell>
          {/if}
        </Table.Row>
      {/each}
    </Table.Body>
  </Table.Root>
{/snippet}

{#snippet providerRow(provider: VisibleProvider)}
  {@const providerId = provider.target.provider_id}
  {@const snapshot = provider.snapshot}
  {@const suspension = snapshot ? snapshot.suspension : provider.target.suspension}
  {@const accountHold = snapshot?.account_hold ?? provider.target.account_hold ?? null}
  {@const presentation = snapshot ? rowStatusPresentation(snapshot, accountHold) : undefined}
  {@const refreshingProvider = provider.refreshing}
  {@const expanded = focusedProvider ? focusedExpanded : expandedProviderIds.has(providerId)}
  {@const matrix = allowanceMatrix(provider.summary, expanded || Boolean(focusedProvider || search.view.query))}
  {@const hasVerificationPanel =
    Boolean(accountHold) || (!provider.credentialInvalid && snapshot?.error?.category === 'verification_required')}
  {@const hasInlineAlerts = provider.credentialInvalid || (!hasVerificationPanel && Boolean(snapshot?.error))}
  {@const hasExpandedAlerts =
    hasVerificationPanel ||
    provider.checkError != null ||
    Boolean(snapshot?.missing_guarded_keys?.length) ||
    provider.guardError != null ||
    provider.refreshError != null}
  <li class="@container border-b border-border/60" data-testid={`allowance-provider-${providerId}`}>
    <Collapsible.Root open={expanded} onOpenChange={(open: boolean) => setProviderExpanded(providerId, open)}>
      <div
        class={cn(
          'relative grid grid-cols-[minmax(0,1fr)_auto] items-center gap-x-4 gap-y-2.5 px-1 py-3.5 @md:px-3 transition-colors duration-[140ms] hover:bg-muted/30 @2xl:grid-cols-[minmax(14rem,38%)_minmax(0,1fr)_auto] @2xl:items-start',
          expanded ? 'rounded-t-lg bg-muted/20' : 'rounded-lg',
          highlightedAllowanceId?.startsWith(allowancePrefix(providerId)) && 'bg-accent/40',
        )}>
        <div class="flex min-w-0 items-start gap-2.5">
          <ProviderMark
            icon={provider.target.catalog_provider_id}
            logo={providerId}
            name={provider.target.provider_name || providerId} />
          <div class="flex min-w-0 flex-wrap items-center gap-x-2.5 gap-y-1">
            <h3 class="min-w-0 w-full font-semibold wrap-anywhere">
              <!-- 伸展命中区让整行可点击展开；行内其他控件以 z-10 浮于其上 -->
              <Collapsible.Trigger
                class="flex min-w-0 cursor-pointer items-center gap-1 rounded-sm text-start after:absolute after:inset-0 after:z-1 after:content-['']"
                aria-label={m.allowances_provider_details({ provider: provider.target.provider_name || providerId })}>
                {provider.target.provider_name || providerId}
                <ChevronRightIcon
                  class={cn(
                    'size-3.5 shrink-0 text-muted-foreground transition-transform duration-[140ms]',
                    expanded && 'rotate-90',
                  )}
                  aria-hidden="true" />
              </Collapsible.Trigger>
            </h3>
            {#if snapshot?.plan_label || matrix.alertCount}
              <div class="flex w-full min-w-0 flex-wrap items-center gap-x-2 gap-y-1 text-xs text-muted-foreground">
                {#if snapshot?.plan_label}
                  <span
                    class="wrap-anywhere"
                    data-testid={`allowance-plan-${providerId}`}
                    aria-label={m.allowances_plan({ plan: snapshot.plan_label })}>
                    {snapshot.plan_label}
                  </span>
                {/if}
                {#if matrix.alertCount}
                  <StatusIndicator
                    compact
                    label={m.allowances_alert_count({ count: matrix.alertCount })}
                    tone={provider.summary.windows[0].risk === 3 ? 'error' : 'warning'} />
                {/if}
              </div>
            {/if}
            {#if !provider.credentialInvalid}
              <Button
                variant="link"
                size="xs"
                class="relative z-10 h-auto p-0"
                href={`/admin/providers/${encodeURIComponent(providerId)}?view=connection`}>
                {m.provider_detail_tab_connection()}
              </Button>
            {/if}
            <Button
              variant="link"
              size="xs"
              class="relative z-10 h-auto p-0"
              href={`/admin/providers/${encodeURIComponent(providerId)}?view=allowance`}>
              {m.allowances_tab()}
            </Button>
            {#if provider.summary.state === 'normal'}
              <StatusIndicator compact class="text-xs" {...allowanceStatus(provider.summary)} />
            {/if}
            {#if accountHold}
              <span class="relative z-10 inline-flex">
                <AccountHoldBadge
                  hold={accountHold}
                  {expanded}
                  onclick={() => setProviderExpanded(providerId, !expanded)} />
              </span>
            {/if}
            {#if suspension}
              <span class="relative z-10 inline-flex"><AllowanceSuspension {suspension} /></span>
            {/if}
            {#if presentation}
              <Badge variant={presentation.variant} class={presentation.className}>{presentation.label}</Badge>
            {/if}
            {#if snapshot?.resets != null}
              <span
                class="text-xs text-muted-foreground tabular-nums"
                data-testid={`allowance-reset-count-${providerId}`}
                aria-label={m.allowances_free_resets({ count: String(snapshot.resets.remaining) })}>
                {m.allowances_free_resets_compact({ count: String(snapshot.resets.remaining) })}
              </span>
            {/if}
          </div>
        </div>
        <div class="col-span-2 min-w-0 @2xl:col-span-1 @2xl:col-start-2 @2xl:row-start-1">
          {@render allowanceChips(provider, matrix)}
        </div>
        <Button
          size="icon"
          class="relative z-10 col-start-2 row-start-1 text-muted-foreground hover:text-foreground @2xl:col-start-3"
          variant="ghost"
          onclick={() => refreshProvider(provider)}
          disabled={!provider.canRefresh}
          aria-label={m.allowances_refresh_provider({ provider: provider.target.provider_name })}>
          {#if refreshingProvider}<Spinner
              data-icon="inline-start"
              aria-label={m.allowances_loading()} />{:else}<RefreshCwIcon />{/if}
        </Button>
      </div>
      {#if provider.checkError || provider.refreshError}<span class="px-3 text-xs text-warning">
          {m.allowances_failed()}
        </span>{/if}
      {#if (snapshot?.status === 'stale' || provider.checkError || provider.refreshError || readState.loadError) && snapshot?.fetched_at}
        <p class="px-3 pb-2 text-xs text-muted-foreground">
          {m.allowances_previous({ value: formatLogTime(snapshot.fetched_at, localeState.current) })}
        </p>
      {/if}
      {#if hasInlineAlerts}
        <div class="grid gap-2 px-2 pb-3 @md:ps-8">{@render providerInlineAlerts(provider)}</div>
      {/if}
      <!-- Collapsible.Content 收起时仍保留隐藏 DOM；只在展开时渲染详情，避免每行常驻一份明细与开关 -->
      {#if expanded}
        <Collapsible.Content class="rounded-b-lg border-t bg-muted/10 px-2 pb-2 @md:ps-8">
          {#if hasExpandedAlerts}
            <div class="grid gap-2 pt-2.5">{@render providerExpandedAlerts(provider)}</div>
          {/if}
          <Collapsible.Root>
            {#if snapshot?.account_label || snapshot?.resets?.grants.length}
              <div class="flex min-h-10 min-w-0 items-center gap-2">
                <div class="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1 text-xs text-muted-foreground">
                  {#if snapshot.account_label}
                    <dl class="flex min-w-0 flex-wrap items-baseline gap-x-2">
                      <dt class="sr-only">{m.allowances_detail_account()}</dt>
                      <dd class="break-all" data-testid={`allowance-account-${providerId}`}>
                        {snapshot.account_label}
                      </dd>
                    </dl>
                  {/if}
                </div>
                {#if snapshot?.resets && snapshot.resets.grants.length > 0}
                  <!-- 保留 40px 命中区，不撑大按钮的可见高度与焦点轮廓。 -->
                  <Collapsible.Trigger
                    class="group relative inline-flex h-6 shrink-0 items-center gap-1 rounded-sm text-xs font-medium after:absolute after:inset-x-0 after:-inset-y-2 after:content-['']">
                    <ChevronRightIcon class="size-3.5 shrink-0 group-data-[state=open]:rotate-90" aria-hidden="true" />
                    {m.allowances_reset_grants()}
                  </Collapsible.Trigger>
                {/if}
              </div>
            {/if}
            {#if provider.pendingResetGrantId && !provider.resetting}
              {@const pendingGrantId = provider.pendingResetGrantId}
              <div class="flex flex-wrap items-center gap-2 py-2" role="status">
                <p>{m.allowances_grant_pending()}</p>
                {#if !provider.canReset}<p>{m.allowances_grant_stale()}</p>{/if}
                <AlertDialog.Root>
                  <AlertDialog.Trigger
                    disabled={!provider.canReset || provider.resetting}
                    class={buttonVariants({ variant: 'outline', size: 'sm' })}>
                    {m.allowances_grant_retry()}
                  </AlertDialog.Trigger>
                  <AlertDialog.Content
                    onOpenAutoFocus={(event: Event) => {
                      event.preventDefault()
                      document.getElementById(`allowance-retry-cancel-${providerId}`)?.focus()
                    }}>
                    <AlertDialog.Header>
                      <AlertDialog.Title>
                        {m.allowances_grant_retry_title({ provider: provider.target.provider_name })}
                      </AlertDialog.Title>
                      <AlertDialog.Description>{m.allowances_grant_retry_description()}</AlertDialog.Description>
                    </AlertDialog.Header>
                    <AlertDialog.Footer>
                      <AlertDialog.Cancel id={`allowance-retry-cancel-${providerId}`}>
                        {m.allowances_grant_cancel()}
                      </AlertDialog.Cancel>
                      <AlertDialog.Action variant="destructive" onclick={() => resetGrant(provider, pendingGrantId)}>
                        {m.allowances_grant_retry()}
                      </AlertDialog.Action>
                    </AlertDialog.Footer>
                  </AlertDialog.Content>
                </AlertDialog.Root>
              </div>
            {/if}
            {#if snapshot?.resets && snapshot.resets.grants.length > 0}
              {#if provider.resetting}
                <p class="py-2 text-sm" role="status">{m.allowances_grant_busy()}</p>
              {:else if !provider.canReset && !provider.pendingResetGrantId}
                <p class="py-2 text-sm" role="status">{m.allowances_grant_stale()}</p>
              {/if}
              <Collapsible.Content>
                <Table.Root class="block table-fixed @2xl:table" aria-label={m.allowances_reset_grants()}>
                  <colgroup class="hidden @2xl:table-column-group">
                    <col />
                    <col class="w-24 @md:w-44" />
                    <col class="hidden w-48 @2xl:table-column" />
                    <col class="w-52" />
                  </colgroup>
                  <Table.Header class="sr-only">
                    <Table.Row>
                      <Table.Head>{m.allowances_reset_grants()}</Table.Head>
                      <Table.Head>{m.allowances_remaining()}</Table.Head>
                      <Table.Head class="hidden @2xl:table-cell">{m.allowances_grant_expiry()}</Table.Head>
                      <Table.Head>{m.allowances_grant_action()}</Table.Head>
                    </Table.Row>
                  </Table.Header>
                  <Table.Body class="block @2xl:table-row-group">
                    {#each snapshot.resets.grants as grant (grant.id)}
                      {@const reason = resetGrantReason(grant)}
                      <Table.Row
                        class="grid grid-cols-[minmax(0,1fr)_auto] items-center py-1 last:border-b-0 hover:bg-muted/30 @2xl:table-row @2xl:h-8 @2xl:py-0">
                        <Table.Cell class="col-span-2 ps-0 py-1 whitespace-normal">
                          <div class="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
                            <span class="min-w-0 break-words font-medium">{grant.label}</span>
                            {#if reason}<span class="text-xs">{reason}</span>{/if}
                            <span class="font-technical text-xs text-muted-foreground tabular-nums @2xl:hidden">
                              {grant.expires_at != null
                                ? m.allowances_grant_until({
                                    time: formatLogTime(grant.expires_at, localeState.current),
                                  })
                                : m.allowances_grant_no_expiry()}
                            </span>
                          </div>
                        </Table.Cell>
                        <Table.Cell class="font-technical py-1 tabular-nums">
                          {m.allowances_free_resets_compact({ count: String(grant.remaining) })}
                        </Table.Cell>
                        <Table.Cell
                          class="font-technical hidden py-1 text-muted-foreground tabular-nums @2xl:table-cell">
                          {grant.expires_at != null
                            ? m.allowances_grant_until({ time: formatLogTime(grant.expires_at, localeState.current) })
                            : m.allowances_grant_no_expiry()}
                        </Table.Cell>
                        <Table.Cell class="py-0.5">
                          <AlertDialog.Root>
                            <AlertDialog.Trigger
                              disabled={!provider.canReset ||
                                provider.resetting ||
                                Boolean(provider.pendingResetGrantId) ||
                                reason != null}
                              class={buttonVariants({ variant: 'outline', size: 'xs' })}>
                              {m.allowances_grant_reset()}
                            </AlertDialog.Trigger>
                            <AlertDialog.Content
                              onOpenAutoFocus={(event: Event) => {
                                event.preventDefault()
                                document.getElementById(`allowance-reset-cancel-${providerId}-${grant.id}`)?.focus()
                              }}>
                              <AlertDialog.Header>
                                <AlertDialog.Title>
                                  {m.allowances_grant_confirm_title({
                                    provider: provider.target.provider_name,
                                    grant: grant.label,
                                  })}
                                </AlertDialog.Title>
                                <AlertDialog.Description>
                                  {m.allowances_grant_confirm_description()}
                                </AlertDialog.Description>
                              </AlertDialog.Header>
                              <AlertDialog.Footer>
                                <AlertDialog.Cancel id={`allowance-reset-cancel-${providerId}-${grant.id}`}>
                                  {m.allowances_grant_cancel()}
                                </AlertDialog.Cancel>
                                <AlertDialog.Action
                                  variant="destructive"
                                  onclick={() => resetGrant(provider, grant.id)}>
                                  {m.allowances_grant_confirm()}
                                </AlertDialog.Action>
                              </AlertDialog.Footer>
                            </AlertDialog.Content>
                          </AlertDialog.Root>
                        </Table.Cell>
                      </Table.Row>
                    {/each}
                  </Table.Body>
                </Table.Root>
              </Collapsible.Content>
            {/if}
          </Collapsible.Root>
          {#if provider.allowances.length > 0}
            {@render allowanceDetailTable(provider)}
          {/if}
          {#if snapshot && snapshot.models.length > 0}
            <Collapsible.Root class="mt-1">
              <Collapsible.Trigger
                class="inline-flex items-center gap-1 text-sm font-medium"
                aria-label={m.allowances_show_model_allowances({ provider: provider.target.provider_name })}>
                {m.allowances_model_allowances()}<ChevronDownIcon class="size-3.5" />
              </Collapsible.Trigger>
              <Collapsible.Content class="mt-2 max-w-2xl">
                {@render modelRows(snapshot.models, provider.summary.state === 'stale')}
              </Collapsible.Content>
            </Collapsible.Root>
          {/if}
        </Collapsible.Content>
      {/if}
    </Collapsible.Root>
  </li>
{/snippet}

{#snippet compactAllowanceRows(allowances: Allowance[], historical: boolean)}
  <div class="grid gap-2">
    {#each allowances as allowance (allowance)}
      <div class="grid gap-2 rounded-md border bg-muted/20 p-3 text-sm sm:grid-cols-[minmax(0,1fr)_auto_auto]">
        <div class="grid min-w-0 gap-1 wrap-anywhere">
          <span class="font-medium">{allowanceLabel(allowance)}</span>
          {#if !historical && !allowanceSpecialState(allowance)}{@render windowForecast(allowance)}{/if}
        </div>
        {@render allowanceValue(
          allowance,
          allowanceReading(allowance, valueMode, localeState.current).value,
          historical,
        )}
        <span class="font-technical text-muted-foreground tabular-nums">
          {allowance.reset_at != null ? m.allowances_reset_at({ time: resetDisplay(allowance) }) : '–'}
        </span>
      </div>
    {/each}
  </div>
{/snippet}

{#snippet modelRows(models: ModelAllowance[], historical: boolean)}
  <Accordion.Root type="multiple" class="grid gap-2">
    {#each models as model (model.model)}
      <Accordion.Item value={model.model}>
        <Accordion.Trigger><span class="min-w-0 break-all">{model.model}</span></Accordion.Trigger>
        <Accordion.Content>{@render compactAllowanceRows(model.allowances, historical)}</Accordion.Content>
      </Accordion.Item>
    {/each}
  </Accordion.Root>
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
      {#if focusedProvider}
        <Button variant="outline" href="/admin/providers/allowances">{m.allowances_title()}</Button>
      {:else if hasEntries}
        <Button variant="outline" href="/admin/providers">{m.providers_back_model_services()}</Button>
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
    <div class="allowances-split grid min-w-0 gap-6" aria-label={m.allowances_loading()}>
      <div class="grid min-w-0 content-start gap-6">
        <div class="grid gap-2"><Skeleton class="h-9 w-full" /><Skeleton class="h-9 w-full" /></div>
        <Skeleton class="h-96 w-full" />
      </div>
      <div class="grid content-start gap-8"><Skeleton class="h-40 w-full" /><Skeleton class="h-24 w-full" /></div>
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
      {#if !focusedProvider}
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
                <Select.Trigger
                  aria-label={sorts.find((s) => s.id === order)?.label}
                  class="min-w-0 w-full @4xl:w-auto">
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
      {/if}
      <div class="flex min-w-0 flex-wrap items-center justify-between gap-x-4 gap-y-2">
        {#if !focusedProvider}
          <div class="flex flex-wrap items-center gap-1.5">
            {#each states as option (option.id)}
              <Button
                size="xs"
                variant="outline"
                aria-pressed={option.selected}
                class="h-8 gap-1.5 px-1.5 text-xs tabular-nums aria-pressed:border-primary/60 aria-pressed:bg-accent @2xl:h-[1.625rem] @lg:px-2"
                onclick={() => {
                  search.reset()
                  if (option.id !== 'all') search.toggle(option)
                }}>
                {option.label}
                {option.count}
              </Button>
            {/each}
            {#if hasFilters}<Button variant="link" size="xs" onclick={resetFilters}>{m.resource_reset()}</Button>{/if}
          </div>
        {/if}
        <div class="ms-auto">
          <Tabs.Root bind:value={() => valueMode, changeValueMode}>
            <Tabs.List aria-label={m.allowances_value_mode()}>
              <Tabs.Trigger value="remaining">{m.allowances_remaining()}</Tabs.Trigger>
              <Tabs.Trigger value="used">{m.allowances_used()}</Tabs.Trigger>
            </Tabs.List>
          </Tabs.Root>
        </div>
      </div>
    </section>
    <div class="allowances-split -mt-4 grid min-w-0 gap-6">
      <div class="min-w-0">
        <section class="allowance-matrix-section route-section min-w-0" aria-labelledby="allowance-matrix-title">
          <h2 id="allowance-matrix-title" class="sr-only">{m.allowances_matrix_title()}</h2>
          {#if visibleProviders.length === 0}
            <Empty.Root class="p-8">
              <Empty.Header><Empty.Description>{m.allowances_filter_empty()}</Empty.Description></Empty.Header>
              {#if !focusedProvider}<Empty.Content>
                  <Button
                    variant="outline"
                    onclick={() => {
                      resetFilters()
                      search.view.query = ''
                    }}>
                    {m.resource_clear()}
                  </Button>
                </Empty.Content>{/if}
            </Empty.Root>
          {:else}
            <ul class="border-t border-border/60" aria-label={m.allowances_matrix_title()}>
              {#each visibleProviders as provider (provider.target.provider_id)}
                {@render providerRow(provider)}
              {/each}
            </ul>
          {/if}
        </section>
      </div>

      {#if !modelOnly && visibleProviders.length}
        <aside
          class="allowances-rail grid min-w-0 content-start gap-6 border-t border-border/60 pt-4"
          aria-label={m.allowances_account()}>
          <section class="route-section min-w-0" aria-labelledby="allowance-summary-title">
            <h2 id="allowance-summary-title" class="route-section-title">
              {m.allowances_account()}<span class="sr-only"> · {m.allowances_summary_title()}</span>
            </h2>
            {#if !allResolved}
              <div class="flex items-center gap-2 text-sm text-muted-foreground">
                <Spinner aria-label={m.allowances_loading()} />
              </div>
            {:else}
              <div class="grid gap-1.5 text-sm">
                <StatusIndicator
                  compact
                  label={conditionLabel(overallCondition)}
                  tone={conditionStatusTone(overallCondition)} />
                <p class="font-technical tabular-nums">
                  {lowestRemaining == null
                    ? m.allowances_lowest_remaining({ value: '–' })
                    : m.allowances_lowest_remaining({
                        value: formatAllowancePercent(lowestRemaining, localeState.current),
                      })}
                </p>
                <p class="font-technical tabular-nums">
                  {nextResetAt == null
                    ? m.allowances_no_upcoming_reset()
                    : m.allowances_next_reset({ time: allowanceTime(nextResetAt) })}
                </p>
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
                        <!-- 汇总只定位例外：明细按需展开，不复制矩阵内容 -->
                        <ul class="mt-1 grid gap-1 text-sm" data-testid="allowance-empty-windows">
                          {#each emptyWindows as item (windowIds.get(item.allowance))}
                            <li>
                              {item.snapshot.provider_name} · {allowanceLabel(item.allowance)}
                              {#if item.allowance.reset_at != null}
                                <span class="font-technical text-muted-foreground tabular-nums">
                                  · {m.allowances_reset_at({
                                    time: formatLogTime(item.allowance.reset_at, localeState.current),
                                  })}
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
          </section>
          <section class="route-section" aria-labelledby="allowance-timeline-title">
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
                <ol aria-label={m.allowances_timeline_title()}>
                  {#each displayedTimeline as item, index (windowIds.get(item.allowance))}
                    {@const id = windowIds.get(item.allowance)!}
                    {@const startsDay =
                      index === 0 ||
                      formatDate(item.allowance.reset_at, localeState.current) !==
                        formatDate(displayedTimeline[index - 1].allowance.reset_at, localeState.current)}
                    <li class={cn(startsDay && index > 0 && 'mt-4')}>
                      <!-- 同一天只标一次日期，条目只留时刻；完整时间进入定位按钮的可访问名称 -->
                      {#if startsDay}
                        <p class="px-2 pb-1 text-xs font-medium text-muted-foreground">
                          {formatMonthDay(item.allowance.reset_at, localeState.current)}
                        </p>
                      {/if}
                      <Button
                        variant="ghost"
                        class="h-auto w-full justify-start px-2 py-1.5 text-start font-normal whitespace-normal"
                        aria-controls={id}
                        aria-label={m.allowances_timeline_locate({
                          provider: item.snapshot.provider_name,
                          item: allowanceLabel(item.allowance),
                          time: formatLogTime(item.allowance.reset_at, localeState.current),
                        })}
                        onpointerenter={(event: PointerEvent) => {
                          if (event.pointerType !== 'touch') hoveredAllowanceId = id
                        }}
                        onpointerleave={() => (hoveredAllowanceId = null)}
                        onfocus={() => (focusedAllowanceId = id)}
                        onblur={() => (focusedAllowanceId = null)}
                        onclick={() => locateAllowance(id)}>
                        <span class="grid w-full min-w-0 grid-cols-[auto_minmax(0,1fr)] items-baseline gap-x-3">
                          <span class="font-technical text-xs text-muted-foreground tabular-nums">
                            {formatTime(item.allowance.reset_at, localeState.current)}
                          </span>
                          <span class="line-clamp-2 text-sm break-words">
                            {item.snapshot.provider_name} · {allowanceLabel(item.allowance)}
                          </span>
                        </span>
                      </Button>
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

          <section class="route-section" aria-labelledby="allowance-forecast-title">
            <div class="flex items-center gap-1.5">
              <h2 id="allowance-forecast-title" class="route-section-title">{m.allowances_forecast_title()}</h2>
              <Field.Help hint={m.allowances_forecast_basis()} />
            </div>
            {#if !allResolved}
              <div class="flex items-center gap-2">
                <Spinner aria-label={m.allowances_loading()} />
              </div>
            {:else}
              <!-- 预报三张小卡改为紧凑计数行；截断只属于时间轴，这里统计全部可见额度 -->
              <ul class="grid grid-cols-3 gap-x-4 gap-y-2">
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
              <p class="font-technical mt-3 text-sm tabular-nums">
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
                    {#each [...forecastSummary.exhaustedItems, ...forecastSummary.willExhaustItems] as item (windowIds.get(item.allowance))}
                      <li>{forecastItemCopy(item)}</li>
                    {/each}
                  </ul>
                {/if}
                <button
                  type="button"
                  class="mt-1 inline-flex cursor-pointer items-center gap-1 rounded-md text-sm text-muted-foreground transition-colors duration-[140ms] hover:text-foreground hover:underline"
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
        </aside>
      {/if}
    </div>
  {/if}
</RoutePage>

<style>
/* 并排结构按工作区宽度切换，不按 viewport：主列取剩余宽度，侧栏有界 20–24rem。 */
@container route-page (min-width: 64rem) {
  .allowances-split {
    grid-template-columns: minmax(0, 1fr) clamp(20rem, 24%, 24rem);
    align-items: start;
    column-gap: 2.5rem;
  }
}
</style>
