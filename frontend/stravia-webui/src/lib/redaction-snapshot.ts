import type {
  CredentialDiscoveryPage,
  CredentialDiscoveryReuses,
  CredentialRuleCatalog,
  RedactionRule,
} from './generated/admin/types.gen.js'

const text = (value: unknown) => typeof value === 'string'
const nullable = (value: unknown) => value === null || text(value)
function complete<T extends { id: string; name: string; enabled: boolean; description: string }>(
  rows: T[],
  valid: (row: T) => boolean,
) {
  if (!Array.isArray(rows)) return false
  const ids = new Set<string>()
  for (const row of rows) {
    if (
      !row ||
      !text(row.id) ||
      !row.id.trim() ||
      ids.has(row.id) ||
      !text(row.name) ||
      !text(row.description) ||
      typeof row.enabled !== 'boolean' ||
      !valid(row)
    )
      return false
    ids.add(row.id)
  }
  return true
}
export function builtinSnapshot(data: CredentialRuleCatalog) {
  if (
    !data ||
    !text(data.prefilter) ||
    !text(data.filter) ||
    !data.rules?.length ||
    !complete(
      data.rules,
      (r) =>
        text(r.target) &&
        nullable(r.regex) &&
        nullable(r.path) &&
        Number.isSafeInteger(r.secret_group) &&
        r.secret_group >= 0 &&
        Array.isArray(r.keywords) &&
        r.keywords.every(text) &&
        text(r.filter) &&
        Array.isArray(r.components) &&
        r.components.every((c) => c && text(c.id) && text(c.within) && typeof c.optional === 'boolean') &&
        typeof r.skip_report === 'boolean' &&
        Number.isSafeInteger(r.specificity) &&
        text(r.confidence),
    )
  )
    throw new Error('Incomplete rule catalog')
  return data
}
export function customSnapshot(data: RedactionRule[]) {
  if (
    !complete(
      data,
      (r) =>
        !!r.name.trim() &&
        (r.mode === 'simple' || r.mode === 'pattern') &&
        Number.isSafeInteger(r.created_at) &&
        Number.isSafeInteger(r.updated_at) &&
        !('spec' in r),
    )
  )
    throw new Error('Incomplete custom rules')
  return data
}

// 生成 SDK 仅做静态类型推导；成功状态码不代表收到完整的成功回执。
function rejectErrors(value: unknown): void {
  if (!value || typeof value !== 'object') return
  if (Array.isArray(value)) {
    for (const item of value) rejectErrors(item)
    return
  }
  for (const [key, item] of Object.entries(value)) {
    if (item != null && ['error', 'task_error', 'TaskError', 'commit_state'].includes(key))
      throw new Error('Invalid receipt')
    rejectErrors(item)
  }
}
export function receipt<T extends object>(value: T): T {
  if (!value || typeof value !== 'object' || Array.isArray(value)) throw new Error('Invalid receipt')
  rejectErrors(value)
  return value
}
export function redactionData<T extends object>(response: { data: T }): T {
  const value = receipt(response).data
  if (
    !value ||
    typeof value !== 'object' ||
    (Array.isArray(value) && value.some((item) => !item || typeof item !== 'object' || Array.isArray(item)))
  )
    throw new Error('Invalid receipt')
  return value
}
function pageShape(page: CredentialDiscoveryPage | CredentialDiscoveryReuses) {
  return (
    Array.isArray(page.items) &&
    nullable(page.next_cursor) &&
    page.items.every((row) => row && text(row.interaction_id) && nullable(row.run_id) && nullable(row.api_key_name))
  )
}
export function discoveryPage(page: CredentialDiscoveryPage) {
  if (
    !pageShape(page) ||
    !page.items.every(
      (row) =>
        text(row.id) &&
        Number.isSafeInteger(row.created_at) &&
        typeof row.linkable === 'boolean' &&
        Number.isSafeInteger(row.omitted_hits) &&
        Array.isArray(row.rule_sets) &&
        row.rule_sets.every(text) &&
        Array.isArray(row.rule_ids) &&
        row.rule_ids.every(text) &&
        Array.isArray(row.hits) &&
        row.hits.every((hit) => hit && text(hit.rule_id) && text(hit.source_type)),
    )
  )
    throw new Error('Incomplete discovery page')
  return page
}
export function reusePage(page: CredentialDiscoveryReuses) {
  if (
    !pageShape(page) ||
    typeof page.linkable !== 'boolean' ||
    !Number.isSafeInteger(page.total) ||
    !page.items.every((row) => text(row.source_type) && Number.isSafeInteger(row.last_reused_at))
  )
    throw new Error('Incomplete reuse page')
  return page
}
export function ruleReceipt(rule: RedactionRule, id?: string) {
  customSnapshot([rule])
  if (id !== undefined && rule.id !== id) throw new Error('Unexpected rule')
  return rule
}
