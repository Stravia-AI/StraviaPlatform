import type { DisplayCurrency, MoneyAmount } from './money'

export interface StatsWindow {
  /** Paired UTC epoch milliseconds, covering [start_at, end_at). */
  start_at: number
  end_at: number
}

/**
 * 总览、时间序列与模型分布的维度筛选；三者互斥，因为长期汇总桶只按单一维度累计。
 * `api_key_ids` 具备完整请求级与上游尝试级指标；`provider_ids` / `worker_ids` 仅提供上游尝试级指标。
 */
export type StatsFilter =
  | { provider_ids: readonly string[] }
  | { api_key_ids: readonly string[] }
  | { worker_ids: readonly string[] }
  | { project_ids: readonly string[] }

export interface PhysicalMetricsTotals {
  image_count?: number
  input_characters?: number
  audio_duration_ms?: number
  audio_duration_known_count?: number
}

export interface GatewayStatus {
  status: string
  version: string
}

export interface StatsOverview extends PhysicalMetricsTotals {
  total_requests: number
  /** 已完成或最终失败、非取消、且不是错误的请求。 */
  terminal_request_count: number
  /** 已终结请求中最终失败的请求。 */
  failed_request_count: number
  /** 已终结请求中曾因失败触发自动重试或切换、最终成功的请求。 */
  recovered_request_count: number
  /** 自动恢复判定已知的已终结请求数；等于 terminal_request_count 时恢复统计完整。 */
  recovery_known_request_count: number
  /** 已得到上游判定结果的 Target 尝试。 */
  upstream_request_count: number
  /** 上游来源的终态失败尝试。 */
  upstream_error_count: number
  total_input_tokens: number | null
  total_output_tokens: number | null
  total_cache_read_tokens: number | null
  total_cache_write_tokens: number | null
  total_reasoning_tokens: number | null
  avg_duration_ms: number | null
  avg_first_token_ms: number | null
  /** 成功 Target attempts 的总输出 / 总完整耗时（tok/s）；任一样本缺输出或耗时为 null。 */
  avg_output_tps: number | null
  currency: DisplayCurrency
  /** Internal charges, independent of provider cost. */
  billing: MoneyAmount
  actual_cost: MoneyAmount
  /** 窗口内存在订阅生效段时的整体订阅对比；否则为 null。 */
  subscription: SubscriptionValue | null
}

export interface StatsSeries extends PhysicalMetricsTotals {
  /** Effective presentation grain after whole-range coarsening, in milliseconds. */
  bucket_ms: number
  /** Absolute presentation bucket start (epoch ms), anchored to the selected start. */
  bucket_start: number
  request_count: number
  terminal_request_count: number
  failed_request_count: number
  /** 该桶内曾因失败触发自动重试或切换、最终成功的请求。 */
  recovered_request_count: number
  /** 该桶内自动恢复判定已知的已终结请求数。 */
  recovery_known_request_count: number
  upstream_request_count: number
  upstream_error_count: number
  total_input_tokens: number | null
  total_output_tokens: number | null
  total_cache_read_tokens: number | null
  total_cache_write_tokens: number | null
  total_reasoning_tokens: number | null
  avg_duration_ms: number | null
  avg_first_token_ms: number | null
  /** 与 overview 相同的完整覆盖口径，仅统计该时间桶的成功 Target attempts。 */
  avg_output_tps: number | null
  currency: DisplayCurrency
  actual_cost: MoneyAmount
}

/** 模型分布统计的聚合维度：`route` 按网关路由模型，`upstream` 按底层调用模型。 */
export type StatsModelGroupBy = 'route' | 'upstream'

export interface ModelStatsVariant {
  provider_id: string
  provider: string
  upstream_model: string
  request_count: number
}

export interface ModelStats extends PhysicalMetricsTotals {
  model_id: string | null
  deleted: boolean
  model: string
  request_count: number
  total_input_tokens: number | null
  total_output_tokens: number | null
  total_cache_read_tokens?: number | null
  total_cache_write_tokens?: number | null
  total_reasoning_tokens: number | null
  avg_duration_ms: number | null
  currency: DisplayCurrency
  cost: MoneyAmount
  billing: MoneyAmount
  canonical_id?: string | null
  variants?: ModelStatsVariant[]
}

export interface ProviderStats {
  provider_id: string | null
  deleted: boolean
  provider: string
  /** 该供应商的 Target 尝试数；重试会使其高于客户端请求数。 */
  upstream_request_count: number
  /** 该供应商来源的上游错误尝试数。 */
  upstream_error_count: number
  avg_duration_ms: number | null
  /** 已完成请求的输出 Token 总速（tok/s）；未完整报告输出或耗时为 null。 */
  avg_output_tps: number | null
  currency: DisplayCurrency
  /** 窗口内该供应商所有已记录成本的尝试的按量成本；订阅尝试为等价按量成本。不计算成本且没有订阅时为 null。 */
  cost: MoneyAmount | null
  /** 窗口内与订阅生效段重叠时的订阅对比；否则为 null。 */
  subscription: SubscriptionValue | null
  /** 窗口内分摊到该供应商的成本：按量尝试的实际成本加订阅在窗口内的摊销；不计算成本且没有订阅时为 null。 */
  allocated_cost: MoneyAmount | null
}

/** 订阅供应商在同一窗口内的成本对比，金额与倍数均由 Core 计算。 */
export interface SubscriptionValue {
  /** 按天线性摊销到窗口内的订阅费用。 */
  cost: MoneyAmount
  /** 同一窗口内订阅供应商尝试的等价按量成本；存在未知尝试时只是下限。 */
  usage_equivalent_cost: MoneyAmount
  /** usage_equivalent_cost ÷ cost 的十进制字符串（最多 4 位小数）；订阅费用为 0 或不可表示时为 null。 */
  multiple: string | null
}

export interface WorkerStats {
  worker_id: string | null
  deleted: boolean
  worker_name: string
  /** 该 Worker 的上游请求数：已完成尝试 + 上游错误；重试会重复计入。 */
  upstream_request_count: number
  /** 该 Worker 的上游错误数：失败且来源为上游的尝试。 */
  upstream_error_count: number
  avg_duration_ms: number | null
  /** 已完成 inference attempt 的输出 Token 总速（tok/s）；非推理尝试不污染分母。 */
  avg_output_tps: number | null
  image_count: number
  input_characters: number
  audio_duration_ms: number
  audio_duration_known_count: number
  currency: DisplayCurrency
  /** 窗口内该 Worker 全部受追踪尝试的成本；未追踪成本时为 null。 */
  cost: MoneyAmount | null
  /** 该 Worker 的订阅价值对比；无订阅时为 null。 */
  subscription: SubscriptionValue | null
  /** 窗口内分摊到该 Worker 的成本；未追踪成本时为 null。 */
  allocated_cost: MoneyAmount | null
}

export interface ApiKeyStats {
  deleted: boolean
  /** Stable personal billing identity; shared keys have no personal owner. */
  owner_user_id: string | null
  api_key_id: string
  api_key_name: string
  request_count: number
  total_input_tokens: number | null
  total_output_tokens: number | null
  cache_read_tokens: number | null
  cache_write_tokens: number | null
  reasoning_tokens: number | null
  last_used_at: number
  currency: DisplayCurrency
  cost: MoneyAmount
  billing: MoneyAmount
}

export interface ProjectStats {
  deleted: boolean
  project_id: string
  project_name: string
  request_count: number
  /** 24 consecutive hours from start_at, only for a one-day window. */
  hourly_requests?: number[]
  terminal_request_count: number
  failed_request_count: number
  recovered_request_count: number
  recovery_known_request_count: number
  upstream_request_count: number
  upstream_error_count: number
  total_input_tokens: number | null
  total_output_tokens: number | null
  cache_read_tokens: number | null
  cache_write_tokens: number | null
  reasoning_tokens: number | null
  last_used_at: number
  currency: DisplayCurrency
  cost: MoneyAmount
  billing: MoneyAmount
}
