import type {
  CustomCurrency,
  UserSpend,
  StatsOverview,
  StatsSeries,
  ModelStats,
  ProviderStats,
  ApiKeyStats,
  MoneyAmount,
} from '#lib/types.js'
import type { OffsetPageKeyPreview } from '#lib/generated/admin/types.gen.js'

// SDK 的静态类型不能证明 HTTP 200 已完整送达。拒绝同时携带错误和成功数据的回执。
export function requireAccountResult(valid: unknown): asserts valid {
  if (!valid) throw new Error('Invalid account response')
}
export function accountReceipt<T extends object>(value: T): T {
  requireAccountResult(
    value &&
      typeof value === 'object' &&
      !Array.isArray(value) &&
      !['error', 'code', 'commit_state', 'task_error', 'TaskError', 'taskError'].some(
        (key) => Reflect.get(value, key) != null,
      ),
  )
  return value
}
export function accountData<T>(response: { data: T }): T {
  const { data } = accountReceipt(response)
  requireAccountResult(data !== undefined)
  if (data !== null && typeof data === 'object') accountReceipt(data)
  return data
}
export function present(value: unknown): value is string {
  return typeof value === 'string' && value.trim().length > 0
}
export function checkedCurrency(custom: CustomCurrency | null, writing = false) {
  if (!writing && custom === null) return null
  requireAccountResult(
    custom &&
      present(custom.symbol) &&
      validRate(custom.usd_rate) &&
      validRate(custom.first_rate) &&
      present(custom.configured_at) &&
      Number.isFinite(Date.parse(custom.configured_at)),
  )
  return custom
}
export function checkedRpm(data: { rpm_limit: number | null }, removing = false) {
  requireAccountResult(
    data &&
      (data.rpm_limit === null ||
        (!removing && Number.isInteger(data.rpm_limit) && data.rpm_limit > 0 && data.rpm_limit <= 2147483647)),
  )
  return data
}
function hasSpendSnapshot(data: Pick<UserSpend, 'spend' | 'spend_limit' | 'spend_available' | 'spend_reset_policy'>) {
  const optional = (value: unknown) => value === null || present(value)
  const policy = data.spend_reset_policy
  return (
    (data.spend_limit === null || validRate(data.spend_limit)) &&
    (data.spend_available === null || decimal(data.spend_available)) &&
    decimal(data.spend?.spent) &&
    optional(data.spend.reset_at) &&
    optional(data.spend.next_reset_at) &&
    (policy === null ||
      (policy &&
        present(policy.time) &&
        present(policy.timezone) &&
        (policy.type === 'monthly'
          ? Number.isInteger(policy.day) && policy.day >= 1 && policy.day <= 31
          : policy.type === 'interval_days' &&
            Number.isInteger(policy.days) &&
            policy.days >= 1 &&
            policy.days <= 36500 &&
            present(policy.first_reset_date))))
  )
}
export function checkedSpend(data: UserSpend, removing = false) {
  requireAccountResult(
    data &&
      present(data.user_id) &&
      typeof data.can_manage === 'boolean' &&
      hasSpendSnapshot(data) &&
      (!removing || (data.spend_limit === null && data.spend_reset_policy === null)),
  )
  return data
}
function decimal(value: unknown): value is string {
  return present(value) && /^-?\d+(?:\.\d+)?$/.test(value) && Number.isFinite(Number(value))
}
export function validRate(value: unknown) {
  return decimal(value) && Number(value) > 0
}
function count(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= 0
}
// 选择器只需要稳定 ID；币种核实还必须收到完整的金额与额度。
export function hasKeyBalances(value: unknown) {
  if (!Array.isArray(value)) return false
  return value.every(
    (item: OffsetPageKeyPreview['items'][number]) =>
      item &&
      present(item.id) &&
      present(item.project_id) &&
      hasSpendSnapshot(item) &&
      (item.rpm_limit === null || (count(item.rpm_limit) && item.rpm_limit > 0)),
  )
}
export function checkedKeyPage(page: OffsetPageKeyPreview) {
  requireAccountResult(
    page &&
      Array.isArray(page.items) &&
      count(page.total) &&
      page.total >= page.items.length &&
      page.items.every(
        (item) =>
          item &&
          present(item.id) &&
          (!('spend' in item || 'spend_limit' in item || 'spend_available' in item || 'spend_reset_policy' in item) ||
            hasSpendSnapshot(item)) &&
          (item.rpm_limit == null || (count(item.rpm_limit) && item.rpm_limit > 0)),
      ),
  )
  return page.items
}
function money(value: MoneyAmount) {
  return value && decimal(value.amount) && count(value.known_count) && count(value.unknown_count)
}
function statsRow(row: StatsOverview | StatsSeries | ProviderStats | ModelStats | ApiKeyStats) {
  return (
    row &&
    (row.currency?.kind === 'usd' || row.currency?.kind === 'custom') &&
    present(row.currency.symbol) &&
    Object.entries(row).every(
      ([key, value]) =>
        (!key.endsWith('_count') && !key.endsWith('_tokens')) ||
        (key.endsWith('_tokens') && value === null) ||
        count(value),
    )
  )
}
export function checkedOverview(row: StatsOverview) {
  requireAccountResult(
    statsRow(row) &&
      count(row.total_requests) &&
      count(row.terminal_request_count) &&
      count(row.failed_request_count) &&
      money(row.billing) &&
      money(row.actual_cost),
  )
  return row
}
function rows<T extends StatsSeries | ProviderStats | ModelStats | ApiKeyStats>(
  items: T[],
  valid: (item: T) => boolean,
) {
  requireAccountResult(Array.isArray(items) && items.every((row) => statsRow(row) && valid(row)))
  return items
}
export const checkedSeries = (items: StatsSeries[]) =>
  rows(
    items,
    (row) =>
      count(row.request_count) &&
      count(row.bucket_start) &&
      count(row.bucket_ms) &&
      row.bucket_ms > 0 &&
      money(row.actual_cost),
  )
export const checkedModels = (items: ModelStats[]) =>
  rows(
    items,
    (row) =>
      present(row.model) &&
      count(row.request_count) &&
      money(row.cost) &&
      money(row.billing) &&
      (row.variants === undefined ||
        (Array.isArray(row.variants) &&
          row.variants.every((v) => v && count(v.request_count) && present(v.provider_id)))),
  )
export const checkedProviders = (items: ProviderStats[]) =>
  rows(
    items,
    (row) =>
      present(row.provider) &&
      count(row.upstream_request_count) &&
      count(row.upstream_error_count) &&
      (row.cost === null || money(row.cost)) &&
      (row.allocated_cost === null || money(row.allocated_cost)),
  )
export const checkedApiKeyStats = (items: ApiKeyStats[]) =>
  rows(items, (row) => present(row.api_key_id) && count(row.request_count) && money(row.cost) && money(row.billing))
