import { parseAbsolute } from '@internationalized/date'
import { validRpmLimit } from './rpm-limit.js'
import { adminSdk } from './admin-sdk.js'
import {
  settingsGet,
  settingsUpdate,
  settingsSystemProxy,
  settingsProbe,
  updatesGet,
  updatesNotes,
  updatesCheck,
  updatesChannel,
  updatesSkippedVersion,
  systemExtensions,
} from './generated/admin/index.js'
import type { SettingChange, SettingSnapshot, ProductStatus } from './generated/admin/types.gen.js'
import { unwrap } from './media-snapshot.js'
import type { ArtifactSettings, ProxySettings, ProxyIpProbeRequest, SystemProxySummary } from './admin-client.js'
import type { UpdateChannel, UpdateStatus, UpdateReleaseNotes } from './product-update.js'

function ensure(condition: unknown): asserts condition {
  if (!condition) throw new SyntaxError('Invalid settings snapshot')
}
const text = (value: unknown) => typeof value === 'string'
const identifier = (value: unknown) => text(value) && value.length > 0 && value.trim() === value
const nullable = (value: unknown) => value === null || text(value)
const uint = (value: unknown) => Number.isSafeInteger(value) && Number(value) >= 0
const bool = (value: unknown) => typeof value === 'boolean'
const safeUrl = (value: string) => {
  if (!value) return true
  try {
    const url = new URL(value)
    return !url.username && !url.password && !url.search && !url.hash
  } catch {
    return false
  }
}
function checked(snapshot: SettingSnapshot, key: string) {
  ensure(uint(snapshot.revision) && snapshot.setting.key === key)
  const { value, key: kind } = snapshot.setting
  switch (kind) {
    case 'outbound_proxy': {
      const seen = new Set<string>()
      ensure(Array.isArray(value.proxies))
      for (const p of value.proxies) {
        ensure(
          text(p.id) &&
            p.id.trim() &&
            !seen.has(p.id) &&
            text(p.name) &&
            text(p.url) &&
            p.url &&
            safeUrl(p.url) &&
            bool(p.has_credentials),
        )
        seen.add(p.id)
      }
      break
    }
    case 'artifact_settings': {
      const compression = value.image_compression
      ensure(
        text(value.client_base_url) &&
          safeUrl(value.client_base_url) &&
          bool(value.external_signed_downloads) &&
          bool(value.worker_s3_presigned_downloads) &&
          nullable(value.file_public_base_url) &&
          (!value.file_public_base_url || safeUrl(value.file_public_base_url)),
      )
      ensure(
        [compression.enabled, compression.tool_results_static, compression.budget_watermark].every(bool) &&
          [
            compression.min_source_bytes,
            compression.max_edge,
            compression.jpeg_quality,
            compression.trigger_total_bytes,
            compression.target_total_bytes,
            compression.keep_recent_turns,
          ].every(uint),
      )
      const bucket = value.s3
      ensure(
        bucket === null ||
          (text(bucket.endpoint) &&
            safeUrl(bucket.endpoint) &&
            text(bucket.bucket) &&
            text(bucket.region) &&
            (bucket.credentials_expires_at === null || uint(bucket.credentials_expires_at)) &&
            !('secret_access_key' in bucket) &&
            !('access_key_id' in bucket) &&
            !('session_token' in bucket)),
      )
      break
    }
    case 'rpm_admission':
      ensure(
        [value.queue_capacity, value.total_wait_ms, value.preferred_wait_ms].every(uint) &&
          value.queue_capacity > 0 &&
          value.total_wait_ms >= value.preferred_wait_ms &&
          Array.isArray(value.destinations) &&
          value.destinations.every(
            (d) =>
              identifier(d.model) &&
              (d.rpm_limit === null || validRpmLimit(d.rpm_limit)) &&
              (d.worker_id == null && d.worker_engine_id == null
                ? identifier(d.provider_id)
                : d.provider_id === '' && identifier(d.worker_id) && identifier(d.worker_engine_id)),
          ),
      )
      break
    case 'log_retention_days':
      ensure(uint(value) && value > 0)
      break
    case 'reversible_redaction_enabled':
      ensure(bool(value))
      break
    case 'update_proxy_mode':
      ensure(text(value) && value.trim())
      break
    case 'platform_tool_display':
      ensure(value === 'off' || value === 'auto')
      break
    default:
      throw new SyntaxError('Invalid setting')
  }
  return snapshot
}
type Key = SettingSnapshot['setting']['key']
async function load(key: Key, signal?: AbortSignal) {
  return checked(unwrap((await settingsGet({ ...adminSdk, path: { key }, signal })).data), key)
}
async function save(revision: number, setting: SettingChange['setting']) {
  ensure(uint(revision))
  const result = checked(
    unwrap((await settingsUpdate({ ...adminSdk, path: { key: setting.key }, body: { revision, setting } })).data),
    setting.key,
  )
  ensure(result.revision > revision)
  return result
}
function proxy({ setting, revision }: SettingSnapshot): ProxySettings {
  ensure(setting.key === 'outbound_proxy')
  return { ...setting.value, revision }
}
function artifacts({ setting, revision }: SettingSnapshot): ArtifactSettings {
  ensure(setting.key === 'artifact_settings')
  const bucket = setting.value.s3
  return {
    ...setting.value,
    revision,
    s3: bucket ? { ...bucket, access_key_id: '', secret_access_key: '', session_token: null } : null,
  }
}
function rpm({ setting, revision }: SettingSnapshot) {
  ensure(setting.key === 'rpm_admission')
  return { ...setting.value, revision }
}
export const instanceSettings = {
  get: load,
  set: save,
  proxy: async ({ signal }: { signal?: AbortSignal } = {}) => proxy(await load('outbound_proxy', signal)),
  saveProxy: async ({ revision, proxies }: ProxySettings) =>
    proxy(
      await save(revision, {
        key: 'outbound_proxy',
        value: {
          proxies: proxies.map(({ id, name, url, has_credentials }) => ({
            id,
            name,
            url,
            keep_credentials: has_credentials || undefined,
          })),
        },
      }),
    ),
  artifacts: async ({ signal }: { signal?: AbortSignal } = {}) => artifacts(await load('artifact_settings', signal)),
  saveArtifacts: async ({ revision, s3, ...value }: ArtifactSettings) =>
    artifacts(
      await save(revision, {
        key: 'artifact_settings',
        value: {
          ...value,
          s3: s3
            ? { ...s3, access_key_id: s3.access_key_id || null, secret_access_key: s3.secret_access_key || null }
            : null,
        },
      }),
    ),
  rpm: async (signal?: AbortSignal) => rpm(await load('rpm_admission', signal)),
  saveRpm: async ({ revision, ...value }: ReturnType<typeof rpm>) =>
    rpm(await save(revision, { key: 'rpm_admission', value })),
  systemProxy: async ({ signal }: { signal?: AbortSignal } = {}): Promise<SystemProxySummary> => {
    const v = unwrap((await settingsSystemProxy({ ...adminSdk, signal })).data)
    ensure(
      (v.source === 'env' || v.source === 'os') &&
        nullable(v.detected_url) &&
        (!v.detected_url || safeUrl(v.detected_url)),
    )
    return { source: v.source, detected_url: v.detected_url }
  },
  probeProxy: async (body: ProxyIpProbeRequest, signal?: AbortSignal) => {
    const v = unwrap((await settingsProbe({ ...adminSdk, body, signal })).data)
    ensure(
      text(v.probed_at) &&
        uint(v.total_services) &&
        Array.isArray(v.failed_services) &&
        v.failed_services.every(text) &&
        Array.isArray(v.groups) &&
        v.groups.every(
          (g) => text(g.ip) && nullable(g.country_code) && Array.isArray(g.services) && g.services.every(text),
        ),
    )
    return v
  },
  extensions: async (signal?: AbortSignal) => {
    const list = unwrap((await systemExtensions({ ...adminSdk, signal })).data)
    ensure(
      Array.isArray(list) &&
        list.every(
          (x) =>
            text(x.id) &&
            (x.capability === 'protocol_endpoint' ||
              (x.capability === 'vendor_plugin' && [x.version, x.source, x.status].every(text))),
        ),
    )
    return list
  },
}
function timestamp(value: string) {
  ensure(text(value))
  parseAbsolute(value, 'UTC')
  return Number.isFinite(Date.parse(value))
}
function status(v: ProductStatus, previous?: number): UpdateStatus {
  ensure(
    uint(v.revision) &&
      (previous === undefined || v.revision > previous) &&
      text(v.current_version) &&
      ['beta', 'release'].includes(v.channel) &&
      ['idle', 'error', 'available', 'up-to-date'].includes(v.check_status) &&
      (v.last_success_at === null || timestamp(v.last_success_at)) &&
      bool(v.download_supported) &&
      bool(v.skipped),
  )
  const failure = v.last_failure,
    offer = v.available_update
  ensure(failure === null || ([failure.code, failure.message].every(text) && timestamp(failure.attempted_at)))
  ensure(
    offer === null ||
      ([offer.version, offer.manifest_url, offer.release_url].every(text) &&
        timestamp(offer.published_at) &&
        bool(offer.download_available) &&
        nullable(offer.download_error)),
  )
  return v
}
export const productUpdates = {
  get: async (signal?: AbortSignal) => status(unwrap((await updatesGet({ ...adminSdk, signal })).data)),
  notes: async (version?: string, signal?: AbortSignal): Promise<UpdateReleaseNotes> => {
    const v = unwrap((await updatesNotes({ ...adminSdk, signal, query: { version } })).data)
    ensure(
      text(v.current_version) &&
        nullable(v.target_version) &&
        ['beta', 'release'].includes(v.channel) &&
        Array.isArray(v.entries) &&
        v.entries.every(
          (e) =>
            [e.version, e.tag_name, e.published_at, e.release_url, e.format, e.default_locale].every(text) &&
            bool(e.prerelease) &&
            timestamp(e.published_at) &&
            !!e.locales &&
            typeof e.locales === 'object' &&
            !Array.isArray(e.locales) &&
            Object.values(e.locales).every(text),
        ),
    )
    return v
  },
  check: async (mode: 'automatic' | 'manual', revision: number) =>
    status(unwrap((await updatesCheck({ ...adminSdk, body: { mode, revision } })).data)),
  setChannel: async (channel: UpdateChannel, revision: number) =>
    status(unwrap((await updatesChannel({ ...adminSdk, body: { channel, revision } })).data), revision),
  skip: async (version: string | null, revision: number) =>
    status(unwrap((await updatesSkippedVersion({ ...adminSdk, body: { version, revision } })).data), revision),
}
