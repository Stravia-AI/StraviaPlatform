import type * as Api from '#lib/generated/admin/types.gen.js'
import * as m from '#lib/paraglide/messages.js'

// 生成客户端只做 JSON 解析，空 200 也会变成 {}。逐字段校验，SDK 新增必填字段时由类型检查提示。
type Check = (value: unknown) => boolean
export function validReportObject(value: unknown): value is Record<string, unknown> {
  return (
    !!value &&
    typeof value === 'object' &&
    !Array.isArray(value) &&
    !('error' in value) &&
    !('TaskError' in value) &&
    !('task_error' in value)
  )
}
function shape<T>(fields: Record<keyof T, Check>): Check {
  const entries = Object.entries<Check>(fields)
  return (value) => {
    return validReportObject(value) && entries.every(([name, check]) => check(value[name]))
  }
}
const number = Number.isFinite
const integer = Number.isInteger
const text: Check = (value) => typeof value === 'string'
const boolean: Check = (value) => typeof value === 'boolean'
const nullable =
  (check: Check): Check =>
  (value) =>
    value === null || check(value)
const list =
  (check: Check): Check =>
  (value) =>
    Array.isArray(value) && value.every(check)
const optional =
  (check: Check): Check =>
  (value) =>
    value === undefined || check(value)
const choice =
  (...choices: string[]): Check =>
  (value) =>
    typeof value === 'string' && choices.includes(value)
const count = nullable(integer)
const metric = nullable(number)
const money = shape<Api.StatsMoney>({ amount: text, known_count: integer, unknown_count: integer })
const currency = shape<Api.StatsCurrency>({ kind: choice('usd', 'custom'), symbol: text })
const subscription = nullable(
  shape<Api.SubscriptionValue>({ cost: money, usage_equivalent_cost: money, multiple: nullable(text) }),
)
const physical = {
  image_count: integer,
  input_characters: integer,
  audio_duration_ms: integer,
  audio_duration_known_count: integer,
}
const requests = {
  terminal_request_count: integer,
  failed_request_count: integer,
  recovered_request_count: integer,
  recovery_known_request_count: integer,
  upstream_request_count: integer,
  upstream_error_count: integer,
}
const tokens = {
  total_input_tokens: count,
  total_output_tokens: count,
  total_cache_read_tokens: count,
  total_cache_write_tokens: count,
  total_reasoning_tokens: count,
}
const usage = {
  ...physical,
  ...requests,
  ...tokens,
  avg_duration_ms: metric,
  avg_first_token_ms: metric,
  avg_output_tps: metric,
  actual_cost: money,
  currency,
}
const subject = {
  deleted: boolean,
  request_count: integer,
  total_input_tokens: count,
  total_output_tokens: count,
  cache_read_tokens: count,
  cache_write_tokens: count,
  reasoning_tokens: count,
  last_used_at: integer,
  cost: money,
  billing: money,
  currency,
}
const upstream = {
  deleted: boolean,
  upstream_request_count: integer,
  upstream_error_count: integer,
  avg_duration_ms: metric,
  avg_output_tps: metric,
  cost: nullable(money),
  allocated_cost: nullable(money),
  subscription,
  currency,
}
const variant = shape<Api.ModelStatsVariant>({
  provider_id: text,
  provider: text,
  upstream_model: text,
  request_count: integer,
})
const readings = shape<Api.Readings>({
  host_cpu_percent: metric,
  service_cpu_percent: metric,
  host_memory_bytes: metric,
  service_memory_bytes: metric,
  host_read_bps: metric,
  host_write_bps: metric,
  service_read_bps: metric,
  service_write_bps: metric,
  host_rx_bps: metric,
  host_tx_bps: metric,
})
const info = shape<Api.ResourceInfo>({
  hostname: nullable(text),
  os: nullable(text),
  logical_cpus: integer,
  memory_total_bytes: count,
  data_disk_available_bytes: count,
  container: boolean,
  uptime_secs: integer,
})
const point = shape<Api.ResourcePoint>({ at: integer, avg: readings, peak: nullable(readings) })
const envelope = (data: Check) => shape<{ data: unknown }>({ data })
export const reports = {
  runtimeResources: envelope(
    nullable(
      shape<Api.ResourceSnapshot>({
        info,
        version: text,
        interval_ms: integer,
        sampled_at: integer,
        current: readings,
        points: list(point),
      }),
    ),
  ),
  overview: envelope(shape<Api.StatsOverview>({ ...usage, total_requests: integer, billing: money, subscription })),
  series: envelope(
    list(shape<Api.StatsSeries>({ ...usage, bucket_start: integer, bucket_ms: integer, request_count: integer })),
  ),
  projects: envelope(
    list(
      shape<Api.ProjectStats>({
        ...subject,
        ...requests,
        project_id: text,
        project_name: text,
        hourly_requests: optional((value) => Array.isArray(value) && value.length === 24 && value.every(integer)),
      }),
    ),
  ),
  apiKeys: envelope(
    list(shape<Api.ApiKeyStats>({ ...subject, api_key_id: text, api_key_name: text, owner_user_id: nullable(text) })),
  ),
  models: envelope(
    list(
      shape<Api.ModelStats>({
        ...physical,
        ...tokens,
        model_id: nullable(text),
        model: text,
        deleted: boolean,
        request_count: integer,
        avg_duration_ms: metric,
        cost: money,
        billing: money,
        currency,
        canonical_id: optional(text),
        variants: optional(list(variant)),
      }),
    ),
  ),
  providers: envelope(list(shape<Api.ProviderStats>({ ...upstream, provider_id: nullable(text), provider: text }))),
  workers: envelope(
    list(shape<Api.WorkerStats>({ ...upstream, ...physical, worker_id: nullable(text), worker_name: text })),
  ),
  status: shape<Api.GatewayStatus>({ status: text, version: text }),
  capabilities: shape<Api.CapabilitiesResponse>({
    edition: choice('ce', 'commercial'),
    auth_mode: text,
    capabilities: list(text),
    degraded_reason: nullable(text),
    license_tier: nullable(choice('pro', 'enterprise')),
    license_status: nullable(choice('valid', 'missing', 'expired', 'invalid')),
  }),
}

export async function readReport<T>(pending: Promise<{ data: T; response: Response }>, check: Check): Promise<T> {
  let result
  try {
    result = await pending
  } catch (error) {
    if (!(error instanceof SyntaxError)) throw error
  }
  if (result?.response.status !== 200 || !check(result.data)) throw new Error(m.frontend_error_invalid_admin_json())
  return result.data
}
