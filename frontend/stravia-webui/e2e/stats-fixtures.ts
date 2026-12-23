import type * as Api from '../src/lib/generated/admin/types.gen'

const money = { amount: '0', known_count: 0, unknown_count: 0 }
const currency = { kind: 'usd' as const, symbol: '$' }
const physical = { image_count: 0, input_characters: 0, audio_duration_ms: 0, audio_duration_known_count: 0 }
const tokens = {
  total_input_tokens: null,
  total_output_tokens: null,
  total_cache_read_tokens: null,
  total_cache_write_tokens: null,
  total_reasoning_tokens: null,
}
const requests = {
  terminal_request_count: 0,
  failed_request_count: 0,
  recovered_request_count: 0,
  recovery_known_request_count: 0,
  upstream_request_count: 0,
  upstream_error_count: 0,
}
const usage = {
  ...physical,
  ...tokens,
  ...requests,
  avg_duration_ms: null,
  avg_first_token_ms: null,
  avg_output_tps: null,
  actual_cost: money,
  currency,
}
const subject = {
  request_count: 0,
  total_input_tokens: null,
  total_output_tokens: null,
  cache_read_tokens: null,
  cache_write_tokens: null,
  reasoning_tokens: null,
  last_used_at: 0,
  deleted: false,
  cost: money,
  billing: money,
  currency,
}
const upstream = {
  deleted: false,
  upstream_request_count: 0,
  upstream_error_count: 0,
  avg_duration_ms: null,
  avg_output_tps: null,
  cost: null,
  subscription: null,
  allocated_cost: null,
  currency,
}
export const emptyStats = {
  overview: { ...usage, total_requests: 0, billing: money, subscription: null } satisfies Api.StatsOverview,
  series: { ...usage, bucket_start: 0, bucket_ms: 900000, request_count: 0 } satisfies Api.StatsSeries,
  project: { ...subject, ...requests, project_id: 'default', project_name: '' } satisfies Api.ProjectStats,
  apiKey: { ...subject, api_key_id: '', api_key_name: '', owner_user_id: null } satisfies Api.ApiKeyStats,
  provider: { ...upstream, provider_id: null, provider: '' } satisfies Api.ProviderStats,
  worker: { ...upstream, ...physical, worker_id: null, worker_name: '' } satisfies Api.WorkerStats,
  model: {
    ...physical,
    ...tokens,
    model_id: null,
    model: '',
    request_count: 0,
    deleted: false,
    avg_duration_ms: null,
    cost: money,
    billing: money,
    currency,
  } satisfies Api.ModelStats,
  readings: {
    host_cpu_percent: null,
    service_cpu_percent: null,
    host_memory_bytes: null,
    service_memory_bytes: null,
    host_read_bps: null,
    host_write_bps: null,
    service_read_bps: null,
    service_write_bps: null,
    host_rx_bps: null,
    host_tx_bps: null,
  } satisfies Api.Readings,
}
