import type * as Admin from '#lib/generated/admin/types.gen.js'

export type {
  GatewayStatus,
  ModelStatsVariant,
  /**
   * upstream_request_count：该供应商的 Target 尝试数；重试会使其高于客户端请求数。
   * upstream_error_count：该供应商来源的上游错误尝试数。
   * avg_output_tps：已完成请求的输出 Token 总速（tok/s）；未完整报告输出或耗时为 null。
   * cost：窗口内该供应商所有已记录成本的尝试的按量成本；订阅尝试为等价按量成本。不计算成本且没有订阅时为 null。
   * subscription：窗口内与订阅生效段重叠时的订阅对比；否则为 null。
   * allocated_cost：窗口内分摊到该供应商的成本：按量尝试的实际成本加订阅在窗口内的摊销；不计算成本且没有订阅时为 null。
   */
  ProviderStats,
  /** 订阅供应商在同一窗口内的成本对比，金额与倍数均由 Core 计算。 */
  /**
   * cost：按天线性摊销到窗口内的订阅费用。
   * usage_equivalent_cost：同一窗口内订阅供应商尝试的等价按量成本；存在未知尝试时只是下限。
   * multiple：usage_equivalent_cost ÷ cost 的十进制字符串（最多 4 位小数）；订阅费用为 0 或不可表示时为 null。
   */
  SubscriptionValue,
  /**
   * upstream_request_count：该 Worker 的上游请求数：已完成尝试 + 上游错误；重试会重复计入。
   * upstream_error_count：该 Worker 的上游错误数：失败且来源为上游的尝试。
   * avg_output_tps：已完成 inference attempt 的输出 Token 总速（tok/s）；非推理尝试不污染分母。
   * cost：窗口内该 Worker 全部受追踪尝试的成本；未追踪成本时为 null。
   * subscription：该 Worker 的订阅价值对比；无订阅时为 null。
   * allocated_cost：窗口内分摊到该 Worker 的成本；未追踪成本时为 null。
   */
  WorkerStats,
  /**
   * owner_user_id：Stable personal billing identity; shared keys have no personal owner.
   */
  ApiKeyStats,
} from '#lib/generated/admin/types.gen.js'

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

// 历史快照可能没有物理用量；缺失与计数为零不同。
export type PhysicalMetricsTotals = Partial<
  Pick<Admin.StatsOverview, 'image_count' | 'input_characters' | 'audio_duration_ms' | 'audio_duration_known_count'>
>

type WithPhysicalMetrics<T> = Omit<T, keyof PhysicalMetricsTotals> & PhysicalMetricsTotals

export type StatsOverview = WithPhysicalMetrics<Admin.StatsOverview>

export type StatsSeries = WithPhysicalMetrics<Admin.StatsSeries>

/** 模型分布统计的聚合维度：`route` 按网关路由模型，`upstream` 按底层调用模型。 */
export type StatsModelGroupBy = 'route' | 'upstream'

export interface ModelStats extends Omit<
  WithPhysicalMetrics<Admin.ModelStats>,
  'total_cache_read_tokens' | 'total_cache_write_tokens' | 'canonical_id'
> {
  total_cache_read_tokens?: number | null
  total_cache_write_tokens?: number | null
  canonical_id?: string | null
}

export interface ProjectStats extends Omit<Admin.ProjectStats, 'hourly_requests'> {
  /** 24 consecutive hours from start_at, only for a one-day window. */
  hourly_requests?: number[]
}
