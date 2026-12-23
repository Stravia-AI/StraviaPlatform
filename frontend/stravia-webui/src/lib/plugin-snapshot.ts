import type {
  MarketplaceError,
  MarketplaceView,
  PluginPreview,
  PluginSourceSummary,
  PluginSummary,
  MarketplaceRelease,
  PluginInstallOrigin,
  PluginBindingImpact,
} from './generated/admin/types.gen.js'

// SDK 仅提供静态类型。缺 data、空正文、残缺条目都不能替换管理基线。
function checked<T>(data: T, valid: (value: T) => boolean): T {
  if (!data || !valid(data)) throw new Error('Incomplete plugin snapshot')
  return data
}
function list<T>(items: T[], valid: (value: T) => boolean, key?: (value: T) => string) {
  if (!Array.isArray(items)) return false
  const seen = key && items.length > 1 ? new Set<string>() : undefined
  for (const item of items) {
    if (item == null || !valid(item)) return false
    if (key && seen) {
      const id = key(item)
      if (seen.has(id)) return false
      seen.add(id)
    }
  }
  return true
}
const text = (value: string) => typeof value === 'string'
const nullableText = (value: string | null) => value === null || text(value)
const optionalText = (value: string | null | undefined) => value === undefined || nullableText(value)
const flag = (value: boolean) => typeof value === 'boolean'
const id = (value: string) => text(value) && value.trim().length > 0
const diagnostic = (value: MarketplaceError | null) =>
  value === null || (value && id(value.code) && text(value.message))
const timestamp = (value: number | null) => value === null || Number.isSafeInteger(value)
function source(s: PluginSourceSummary) {
  return (
    id(s.id) &&
    Number.isSafeInteger(s.repository_id) &&
    id(s.repository) &&
    id(s.url) &&
    flag(s.official) &&
    text(s.public_key) &&
    text(s.fingerprint) &&
    Number.isSafeInteger(s.trust_revision) &&
    flag(s.enabled) &&
    flag(s.include_prerelease) &&
    (s.auto_update === undefined || flag(s.auto_update)) &&
    (s.refreshing === undefined || flag(s.refreshing)) &&
    (s.mirrored === null || flag(s.mirrored)) &&
    timestamp(s.checked_at) &&
    timestamp(s.succeeded_at) &&
    diagnostic(s.error)
  )
}
function origin(o: PluginInstallOrigin | null) {
  return (
    o === null ||
    (o &&
      id(o.source_id) &&
      Number.isSafeInteger(o.repository_id) &&
      text(o.repository) &&
      text(o.public_key_fingerprint) &&
      Number.isSafeInteger(o.trust_revision) &&
      Number.isSafeInteger(o.release_id) &&
      text(o.release_tag) &&
      text(o.release_url) &&
      text(o.catalog_sha256) &&
      text(o.artifact_sha256))
  )
}
function binding(item: PluginBindingImpact) {
  return id(item.route_id) && id(item.provider_id) && text(item.upstream_model) && text(item.capability)
}
function preview(item: PluginPreview | null) {
  return (
    item === null ||
    (item &&
      id(item.id) &&
      id(item.vendor_id) &&
      text(item.name) &&
      optionalText(item.icon_svg) &&
      nullableText(item.author) &&
      nullableText(item.previous_version) &&
      text(item.new_version) &&
      ['local', 'builtin', 'marketplace'].includes(item.target_source) &&
      origin(item.origin) &&
      origin(item.previous_origin) &&
      flag(item.is_downgrade) &&
      flag(item.inherits_credentials) &&
      list(
        item.affected_providers,
        (p) => id(p.id) && text(p.name),
        (p) => p.id,
      ) &&
      (item.retired_channel_providers === undefined ||
        list(
          item.retired_channel_providers,
          (p) => id(p.id) && text(p.name),
          (p) => p.id,
        )) &&
      list(
        item.network_permissions,
        (p) => text(p.origin) && flag(p.added) && nullableText(p.provider_id) && nullableText(p.configuration_field),
        (p) => `${p.origin}:${p.provider_id ?? ''}:${p.configuration_field ?? ''}`,
      ) &&
      list(item.removed_network_permissions, text, (origin) => origin) &&
      list(
        item.discarded_data,
        (d) => id(d.provider?.id) && text(d.provider.name) && list(d.kinds, text) && list(d.recovery_actions, text),
        (d) => d.provider.id,
      ) &&
      list(
        item.affected_bindings,
        binding,
        (b) => `${b.route_id}:${b.provider_id}:${b.capability}:${b.upstream_model}`,
      ) &&
      flag(item.cancels_active_operations) &&
      Number.isSafeInteger(item.active_operations) &&
      Number.isSafeInteger(item.affected_auth_sessions))
  )
}
function release(r: MarketplaceRelease) {
  return (
    id(r.vendor_id) &&
    id(r.version) &&
    text(r.display_name) &&
    optionalText(r.icon_svg) &&
    optionalText(r.description) &&
    list(r.authors, text) &&
    text(r.published_at) &&
    text(r.compatibility?.host_version_req) &&
    text(r.compatibility.wit_version) &&
    Number.isSafeInteger(r.compatibility.canonical_format_version) &&
    text(r.artifact?.filename) &&
    r.artifact.compression === 'zstd' &&
    r.artifact.media_type === 'application/zstd' &&
    Number.isSafeInteger(r.artifact.size) &&
    text(r.artifact.sha256) &&
    Number.isSafeInteger(r.component?.size) &&
    text(r.component.sha256) &&
    Number.isSafeInteger(r.release_id) &&
    text(r.release_tag) &&
    text(r.release_url) &&
    text(r.catalog_sha256) &&
    flag(r.compatible) &&
    flag(r.conflict) &&
    nullableText(r.incompatibility) &&
    flag(r.prerelease)
  )
}
export function sourceSnapshot(data: PluginSourceSummary[]) {
  return checked(data, (items) => list(items, source, (s) => s.id))
}
export function pluginSnapshot(data: PluginSummary[]) {
  return checked(data, (items) =>
    list(
      items,
      (p) =>
        id(p.vendor_id) &&
        text(p.name) &&
        optionalText(p.icon_svg) &&
        id(p.version) &&
        ['local', 'builtin', 'marketplace'].includes(p.source) &&
        origin(p.origin) &&
        text(p.digest) &&
        Number.isSafeInteger(p.installed_at) &&
        text(p.status) &&
        nullableText(p.error) &&
        nullableText(p.builtin_version) &&
        list(p.capabilities, text) &&
        list(p.affected_bindings, binding) &&
        preview(p.pending_update),
      (p) => p.vendor_id,
    ),
  )
}
export function marketSnapshot(data: MarketplaceView) {
  return checked(
    data,
    (m) =>
      flag(m.refreshing) &&
      list(m.pending_auto_updates, id, (vendor) => vendor) &&
      Number.isSafeInteger(m.update_count) &&
      list(m.sources, source, (s) => s.id) &&
      list(
        m.entries,
        (e) =>
          id(e.source_id) &&
          id(e.vendor_id) &&
          flag(e.incomplete) &&
          flag(e.conflict) &&
          list(e.releases, release, (r) => `${r.release_id}:${r.version}`) &&
          (e.latest === null || release(e.latest)) &&
          (e.update === null || release(e.update)),
        (e) => `${e.source_id}:${e.vendor_id}`,
      ) &&
      list(
        m.bundled,
        (p) =>
          id(p.vendor_id) && text(p.name) && optionalText(p.icon_svg) && id(p.version) && preview(p.pending_update),
        (p) => p.vendor_id,
      ) &&
      list(
        m.auto_updates,
        (u) =>
          id(u.vendor_id) &&
          id(u.source_id) &&
          id(u.installed_version) &&
          nullableText(u.target_version) &&
          ['up_to_date', 'preparing', 'manual_required', 'host_incompatible', 'failed'].includes(u.state) &&
          diagnostic(u.reason),
        (u) => u.vendor_id,
      ),
  )
}
