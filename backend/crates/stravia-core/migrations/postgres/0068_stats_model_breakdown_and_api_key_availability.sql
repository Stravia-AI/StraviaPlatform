-- 补齐 API Key 维度请求成功率与上游错误率统计，并新增模型分布窄桶表
-- （支持按筛选范围与路由模型 / 底层调用模型两个维度高速查询）。

-- 1. 更新 stats_usage_attempt_source：为 api_key 维度补齐 upstream_request_count / upstream_error_count。
DROP VIEW stats_usage_attempt_source;

CREATE VIEW stats_usage_attempt_source AS
SELECT
    'attempt'::TEXT AS source_kind,
    a.id AS source_id,
    'global'::TEXT AS scope,
    ''::TEXT AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    NULL::TEXT AS entity_id,
    ''::TEXT AS label,
    0 AS request_count,
    0 AS terminal_request_count,
    0 AS failed_request_count,
    0 AS recovered_request_count,
    0 AS recovery_known_request_count,
    CASE WHEN a.status='completed' OR (a.status='failed' AND a.error_source='upstream') THEN 1 ELSE 0 END AS upstream_request_count,
    CASE WHEN a.status='failed' AND a.error_source='upstream' THEN 1 ELSE 0 END AS upstream_error_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS input_tokens_known,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN a.reasoning_tokens ELSE 0 END AS reasoning_tokens_sum,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN 1 ELSE 0 END AS reasoning_tokens_known,
    0 AS duration_ms_sum,
    0 AS duration_ms_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.first_token_ms,0) ELSE 0 END AS first_token_ms_sum,
    CASE WHEN a.status='completed' AND a.first_token_ms IS NOT NULL THEN 1 ELSE 0 END AS first_token_ms_count,
    CASE WHEN a.status='completed' THEN 1 ELSE 0 END AS successful_attempt_count,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS successful_output_known_count,
    CASE WHEN a.status='completed' AND a.duration_ms IS NOT NULL THEN 1 ELSE 0 END AS successful_duration_known_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.output_tokens,0) ELSE 0 END AS successful_output_sum,
    CASE WHEN a.status='completed' THEN COALESCE(a.duration_ms,0) ELSE 0 END AS successful_duration_sum,
    t.started_at AS last_used_at,
    CASE WHEN a.cost_custom_nanos IS NOT NULL THEN a.cost_custom_nanos ELSE 0 END AS cost_custom_nanos,
    CASE WHEN a.cost_custom_nanos IS NULL THEN COALESCE(a.cost_usd_nanos,0) ELSE 0 END AS cost_usd_unconverted_nanos,
    CASE WHEN a.cost_usd_nanos IS NOT NULL THEN 1 ELSE 0 END AS cost_known_count,
    CASE WHEN a.status <> 'running' AND a.cost_basis IS NOT NULL AND a.cost_usd_nanos IS NULL THEN 1 ELSE 0 END AS cost_unknown_count,
    CASE WHEN a.cost_basis='usage' AND a.cost_custom_nanos IS NOT NULL THEN a.cost_custom_nanos ELSE 0 END AS payg_cost_custom_nanos,
    CASE WHEN a.cost_basis='usage' AND a.cost_custom_nanos IS NULL THEN COALESCE(a.cost_usd_nanos,0) ELSE 0 END AS payg_cost_usd_unconverted_nanos,
    CASE WHEN a.cost_basis='usage' AND a.cost_usd_nanos IS NOT NULL THEN 1 ELSE 0 END AS payg_cost_known_count,
    CASE WHEN a.status <> 'running' AND a.cost_basis='usage' AND a.cost_usd_nanos IS NULL THEN 1 ELSE 0 END AS payg_cost_unknown_count,
    CASE WHEN a.billing_state='charged' AND a.billing_custom_nanos IS NOT NULL THEN a.billing_custom_nanos ELSE 0 END AS billing_custom_nanos,
    CASE WHEN a.billing_state='charged' AND a.billing_custom_nanos IS NULL THEN COALESCE(a.billing_usd_nanos,0) ELSE 0 END AS billing_usd_unconverted_nanos,
    CASE WHEN a.billing_state='charged' THEN 1 ELSE 0 END AS billing_charged_count,
    CASE WHEN a.billing_state='unknown' THEN 1 ELSE 0 END AS billing_unknown_count
FROM target_attempt_observations a JOIN model_turn_observations t ON t.id=a.model_turn_id
UNION ALL
SELECT
    'attempt'::TEXT AS source_kind,
    a.id AS source_id,
    'model'::TEXT AS scope,
    t.route_id AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    NULLIF(t.route_id,'') AS entity_id,
    COALESCE(NULLIF(t.model_display_name,''),t.route_id) AS label,
    0 AS request_count,
    0 AS terminal_request_count,
    0 AS failed_request_count,
    0 AS recovered_request_count,
    0 AS recovery_known_request_count,
    0 AS upstream_request_count,
    0 AS upstream_error_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS input_tokens_known,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN a.reasoning_tokens ELSE 0 END AS reasoning_tokens_sum,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN 1 ELSE 0 END AS reasoning_tokens_known,
    0 AS duration_ms_sum,
    0 AS duration_ms_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.first_token_ms,0) ELSE 0 END AS first_token_ms_sum,
    CASE WHEN a.status='completed' AND a.first_token_ms IS NOT NULL THEN 1 ELSE 0 END AS first_token_ms_count,
    CASE WHEN a.status='completed' THEN 1 ELSE 0 END AS successful_attempt_count,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS successful_output_known_count,
    CASE WHEN a.status='completed' AND a.duration_ms IS NOT NULL THEN 1 ELSE 0 END AS successful_duration_known_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.output_tokens,0) ELSE 0 END AS successful_output_sum,
    CASE WHEN a.status='completed' THEN COALESCE(a.duration_ms,0) ELSE 0 END AS successful_duration_sum,
    t.started_at AS last_used_at,
    CASE WHEN a.cost_custom_nanos IS NOT NULL THEN a.cost_custom_nanos ELSE 0 END AS cost_custom_nanos,
    CASE WHEN a.cost_custom_nanos IS NULL THEN COALESCE(a.cost_usd_nanos,0) ELSE 0 END AS cost_usd_unconverted_nanos,
    CASE WHEN a.cost_usd_nanos IS NOT NULL THEN 1 ELSE 0 END AS cost_known_count,
    CASE WHEN a.status <> 'running' AND a.cost_basis IS NOT NULL AND a.cost_usd_nanos IS NULL THEN 1 ELSE 0 END AS cost_unknown_count,
    CASE WHEN a.cost_basis='usage' AND a.cost_custom_nanos IS NOT NULL THEN a.cost_custom_nanos ELSE 0 END AS payg_cost_custom_nanos,
    CASE WHEN a.cost_basis='usage' AND a.cost_custom_nanos IS NULL THEN COALESCE(a.cost_usd_nanos,0) ELSE 0 END AS payg_cost_usd_unconverted_nanos,
    CASE WHEN a.cost_basis='usage' AND a.cost_usd_nanos IS NOT NULL THEN 1 ELSE 0 END AS payg_cost_known_count,
    CASE WHEN a.status <> 'running' AND a.cost_basis='usage' AND a.cost_usd_nanos IS NULL THEN 1 ELSE 0 END AS payg_cost_unknown_count,
    CASE WHEN a.billing_state='charged' AND a.billing_custom_nanos IS NOT NULL THEN a.billing_custom_nanos ELSE 0 END AS billing_custom_nanos,
    CASE WHEN a.billing_state='charged' AND a.billing_custom_nanos IS NULL THEN COALESCE(a.billing_usd_nanos,0) ELSE 0 END AS billing_usd_unconverted_nanos,
    CASE WHEN a.billing_state='charged' THEN 1 ELSE 0 END AS billing_charged_count,
    CASE WHEN a.billing_state='unknown' THEN 1 ELSE 0 END AS billing_unknown_count
FROM target_attempt_observations a JOIN model_turn_observations t ON t.id=a.model_turn_id
UNION ALL
SELECT
    'attempt'::TEXT AS source_kind,
    a.id AS source_id,
    'api_key'::TEXT AS scope,
    COALESCE(t.api_key_id,'') AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    t.api_key_id AS entity_id,
    COALESCE(NULLIF(t.api_key_name,''),t.api_key_id,'Unknown API Key') AS label,
    0 AS request_count,
    0 AS terminal_request_count,
    0 AS failed_request_count,
    0 AS recovered_request_count,
    0 AS recovery_known_request_count,
    CASE WHEN a.status='completed' OR (a.status='failed' AND a.error_source='upstream') THEN 1 ELSE 0 END AS upstream_request_count,
    CASE WHEN a.status='failed' AND a.error_source='upstream' THEN 1 ELSE 0 END AS upstream_error_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS input_tokens_known,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN a.reasoning_tokens ELSE 0 END AS reasoning_tokens_sum,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN 1 ELSE 0 END AS reasoning_tokens_known,
    0 AS duration_ms_sum,
    0 AS duration_ms_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.first_token_ms,0) ELSE 0 END AS first_token_ms_sum,
    CASE WHEN a.status='completed' AND a.first_token_ms IS NOT NULL THEN 1 ELSE 0 END AS first_token_ms_count,
    CASE WHEN a.status='completed' THEN 1 ELSE 0 END AS successful_attempt_count,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS successful_output_known_count,
    CASE WHEN a.status='completed' AND a.duration_ms IS NOT NULL THEN 1 ELSE 0 END AS successful_duration_known_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.output_tokens,0) ELSE 0 END AS successful_output_sum,
    CASE WHEN a.status='completed' THEN COALESCE(a.duration_ms,0) ELSE 0 END AS successful_duration_sum,
    t.started_at AS last_used_at,
    CASE WHEN a.cost_custom_nanos IS NOT NULL THEN a.cost_custom_nanos ELSE 0 END AS cost_custom_nanos,
    CASE WHEN a.cost_custom_nanos IS NULL THEN COALESCE(a.cost_usd_nanos,0) ELSE 0 END AS cost_usd_unconverted_nanos,
    CASE WHEN a.cost_usd_nanos IS NOT NULL THEN 1 ELSE 0 END AS cost_known_count,
    CASE WHEN a.status <> 'running' AND a.cost_basis IS NOT NULL AND a.cost_usd_nanos IS NULL THEN 1 ELSE 0 END AS cost_unknown_count,
    CASE WHEN a.cost_basis='usage' AND a.cost_custom_nanos IS NOT NULL THEN a.cost_custom_nanos ELSE 0 END AS payg_cost_custom_nanos,
    CASE WHEN a.cost_basis='usage' AND a.cost_custom_nanos IS NULL THEN COALESCE(a.cost_usd_nanos,0) ELSE 0 END AS payg_cost_usd_unconverted_nanos,
    CASE WHEN a.cost_basis='usage' AND a.cost_usd_nanos IS NOT NULL THEN 1 ELSE 0 END AS payg_cost_known_count,
    CASE WHEN a.status <> 'running' AND a.cost_basis='usage' AND a.cost_usd_nanos IS NULL THEN 1 ELSE 0 END AS payg_cost_unknown_count,
    CASE WHEN a.billing_state='charged' AND a.billing_custom_nanos IS NOT NULL THEN a.billing_custom_nanos ELSE 0 END AS billing_custom_nanos,
    CASE WHEN a.billing_state='charged' AND a.billing_custom_nanos IS NULL THEN COALESCE(a.billing_usd_nanos,0) ELSE 0 END AS billing_usd_unconverted_nanos,
    CASE WHEN a.billing_state='charged' THEN 1 ELSE 0 END AS billing_charged_count,
    CASE WHEN a.billing_state='unknown' THEN 1 ELSE 0 END AS billing_unknown_count
FROM target_attempt_observations a JOIN model_turn_observations t ON t.id=a.model_turn_id
UNION ALL
SELECT
    'attempt'::TEXT AS source_kind,
    a.id AS source_id,
    'provider'::TEXT AS scope,
    a.provider_id AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    NULLIF(a.provider_id,'') AS entity_id,
    COALESCE(NULLIF(a.provider_name,''),a.provider_id) AS label,
    0 AS request_count,
    0 AS terminal_request_count,
    0 AS failed_request_count,
    0 AS recovered_request_count,
    0 AS recovery_known_request_count,
    CASE WHEN a.status='completed' OR (a.status='failed' AND a.error_source='upstream') THEN 1 ELSE 0 END AS upstream_request_count,
    CASE WHEN a.status='failed' AND a.error_source='upstream' THEN 1 ELSE 0 END AS upstream_error_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS input_tokens_known,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN a.reasoning_tokens ELSE 0 END AS reasoning_tokens_sum,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN 1 ELSE 0 END AS reasoning_tokens_known,
    COALESCE(a.duration_ms,0) AS duration_ms_sum,
    CASE WHEN a.duration_ms IS NOT NULL THEN 1 ELSE 0 END AS duration_ms_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.first_token_ms,0) ELSE 0 END AS first_token_ms_sum,
    CASE WHEN a.status='completed' AND a.first_token_ms IS NOT NULL THEN 1 ELSE 0 END AS first_token_ms_count,
    CASE WHEN a.status='completed' THEN 1 ELSE 0 END AS successful_attempt_count,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS successful_output_known_count,
    CASE WHEN a.status='completed' AND a.duration_ms IS NOT NULL THEN 1 ELSE 0 END AS successful_duration_known_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.output_tokens,0) ELSE 0 END AS successful_output_sum,
    CASE WHEN a.status='completed' THEN COALESCE(a.duration_ms,0) ELSE 0 END AS successful_duration_sum,
    t.started_at AS last_used_at,
    CASE WHEN a.cost_custom_nanos IS NOT NULL THEN a.cost_custom_nanos ELSE 0 END AS cost_custom_nanos,
    CASE WHEN a.cost_custom_nanos IS NULL THEN COALESCE(a.cost_usd_nanos,0) ELSE 0 END AS cost_usd_unconverted_nanos,
    CASE WHEN a.cost_usd_nanos IS NOT NULL THEN 1 ELSE 0 END AS cost_known_count,
    CASE WHEN a.status <> 'running' AND a.cost_basis IS NOT NULL AND a.cost_usd_nanos IS NULL THEN 1 ELSE 0 END AS cost_unknown_count,
    CASE WHEN a.cost_basis='usage' AND a.cost_custom_nanos IS NOT NULL THEN a.cost_custom_nanos ELSE 0 END AS payg_cost_custom_nanos,
    CASE WHEN a.cost_basis='usage' AND a.cost_custom_nanos IS NULL THEN COALESCE(a.cost_usd_nanos,0) ELSE 0 END AS payg_cost_usd_unconverted_nanos,
    CASE WHEN a.cost_basis='usage' AND a.cost_usd_nanos IS NOT NULL THEN 1 ELSE 0 END AS payg_cost_known_count,
    CASE WHEN a.status <> 'running' AND a.cost_basis='usage' AND a.cost_usd_nanos IS NULL THEN 1 ELSE 0 END AS payg_cost_unknown_count,
    CASE WHEN a.billing_state='charged' AND a.billing_custom_nanos IS NOT NULL THEN a.billing_custom_nanos ELSE 0 END AS billing_custom_nanos,
    CASE WHEN a.billing_state='charged' AND a.billing_custom_nanos IS NULL THEN COALESCE(a.billing_usd_nanos,0) ELSE 0 END AS billing_usd_unconverted_nanos,
    CASE WHEN a.billing_state='charged' THEN 1 ELSE 0 END AS billing_charged_count,
    CASE WHEN a.billing_state='unknown' THEN 1 ELSE 0 END AS billing_unknown_count
FROM target_attempt_observations a JOIN model_turn_observations t ON t.id=a.model_turn_id;

-- 2. 更新 stats_usage_run_source：新增 api_key 终态请求分支（request_count=0，避免与 turn_source 重复计数）。
DROP VIEW stats_usage_run_source;

CREATE VIEW stats_usage_run_source AS
SELECT
    'run'::TEXT AS source_kind,
    r.id AS source_id,
    'global'::TEXT AS scope,
    ''::TEXT AS identity,
    (r.started_at / 900000) * 900000 AS bucket_start,
    NULL::TEXT AS entity_id,
    ''::TEXT AS label,
    1 AS request_count,
    CASE WHEN r.status IN ('completed','failed','waiting_client','superseded') AND r.finished_at IS NOT NULL AND (r.failure_json IS NOT NULL OR COALESCE(r.terminal_reason,'') NOT IN ('cancelled','client_disconnected','websocket_delivery_dropped','request_aborted')) AND NOT r.rejected_before_target THEN 1 ELSE 0 END AS terminal_request_count,
    CASE WHEN r.status='failed' AND r.finished_at IS NOT NULL AND (r.failure_json IS NOT NULL OR COALESCE(r.terminal_reason,'') NOT IN ('cancelled','client_disconnected','websocket_delivery_dropped','request_aborted')) AND NOT r.rejected_before_target THEN 1 ELSE 0 END AS failed_request_count,
    recovery.recovered_request_count,
    recovery.recovery_known_request_count,
    0 AS upstream_request_count,
    0 AS upstream_error_count,
    0 AS input_tokens_sum,
    0 AS input_tokens_known,
    0 AS output_tokens_sum,
    0 AS output_tokens_known,
    0 AS cache_read_tokens_sum,
    0 AS cache_read_tokens_known,
    0 AS cache_write_tokens_sum,
    0 AS cache_write_tokens_known,
    0 AS reasoning_tokens_sum,
    0 AS reasoning_tokens_known,
    0 AS duration_ms_sum,
    0 AS duration_ms_count,
    0 AS first_token_ms_sum,
    0 AS first_token_ms_count,
    0 AS successful_attempt_count,
    0 AS successful_output_known_count,
    0 AS successful_duration_known_count,
    0 AS successful_output_sum,
    0 AS successful_duration_sum,
    r.started_at AS last_used_at,
    0 AS cost_custom_nanos,
    0 AS cost_usd_unconverted_nanos,
    0 AS cost_known_count,
    0 AS cost_unknown_count,
    0 AS payg_cost_custom_nanos,
    0 AS payg_cost_usd_unconverted_nanos,
    0 AS payg_cost_known_count,
    0 AS payg_cost_unknown_count,
    0 AS billing_custom_nanos,
    0 AS billing_usd_unconverted_nanos,
    0 AS billing_charged_count,
    0 AS billing_unknown_count
FROM inference_run_observations r
JOIN stats_usage_run_recovery_source AS recovery ON recovery.run_id = r.id
UNION ALL
SELECT
    'run'::TEXT AS source_kind,
    r.id AS source_id,
    'provider'::TEXT AS scope,
    p.provider_id AS identity,
    (r.started_at / 900000) * 900000 AS bucket_start,
    NULLIF(p.provider_id,'') AS entity_id,
    COALESCE(NULLIF(p.provider_name,''),p.provider_id) AS label,
    1 AS request_count,
    0 AS terminal_request_count,
    0 AS failed_request_count,
    0 AS recovered_request_count,
    0 AS recovery_known_request_count,
    0 AS upstream_request_count,
    0 AS upstream_error_count,
    0 AS input_tokens_sum,
    0 AS input_tokens_known,
    0 AS output_tokens_sum,
    0 AS output_tokens_known,
    0 AS cache_read_tokens_sum,
    0 AS cache_read_tokens_known,
    0 AS cache_write_tokens_sum,
    0 AS cache_write_tokens_known,
    0 AS reasoning_tokens_sum,
    0 AS reasoning_tokens_known,
    0 AS duration_ms_sum,
    0 AS duration_ms_count,
    0 AS first_token_ms_sum,
    0 AS first_token_ms_count,
    0 AS successful_attempt_count,
    0 AS successful_output_known_count,
    0 AS successful_duration_known_count,
    0 AS successful_output_sum,
    0 AS successful_duration_sum,
    r.started_at AS last_used_at,
    0 AS cost_custom_nanos,
    0 AS cost_usd_unconverted_nanos,
    0 AS cost_known_count,
    0 AS cost_unknown_count,
    0 AS payg_cost_custom_nanos,
    0 AS payg_cost_usd_unconverted_nanos,
    0 AS payg_cost_known_count,
    0 AS payg_cost_unknown_count,
    0 AS billing_custom_nanos,
    0 AS billing_usd_unconverted_nanos,
    0 AS billing_charged_count,
    0 AS billing_unknown_count
FROM inference_run_observations r JOIN (SELECT run_id,provider_id,MAX(provider_name) AS provider_name FROM target_attempt_observations GROUP BY run_id,provider_id) p ON p.run_id=r.id
UNION ALL
SELECT
    'run'::TEXT AS source_kind,
    r.id AS source_id,
    'api_key'::TEXT AS scope,
    i.api_key_id AS identity,
    (r.started_at / 900000) * 900000 AS bucket_start,
    i.api_key_id AS entity_id,
    COALESCE(NULLIF(i.api_key_name,''),i.api_key_id) AS label,
    0 AS request_count,
    1 AS terminal_request_count,
    CASE WHEN r.status='failed' THEN 1 ELSE 0 END AS failed_request_count,
    recovery.recovered_request_count,
    recovery.recovery_known_request_count,
    0 AS upstream_request_count,
    0 AS upstream_error_count,
    0 AS input_tokens_sum,
    0 AS input_tokens_known,
    0 AS output_tokens_sum,
    0 AS output_tokens_known,
    0 AS cache_read_tokens_sum,
    0 AS cache_read_tokens_known,
    0 AS cache_write_tokens_sum,
    0 AS cache_write_tokens_known,
    0 AS reasoning_tokens_sum,
    0 AS reasoning_tokens_known,
    0 AS duration_ms_sum,
    0 AS duration_ms_count,
    0 AS first_token_ms_sum,
    0 AS first_token_ms_count,
    0 AS successful_attempt_count,
    0 AS successful_output_known_count,
    0 AS successful_duration_known_count,
    0 AS successful_output_sum,
    0 AS successful_duration_sum,
    r.started_at AS last_used_at,
    0 AS cost_custom_nanos,
    0 AS cost_usd_unconverted_nanos,
    0 AS cost_known_count,
    0 AS cost_unknown_count,
    0 AS payg_cost_custom_nanos,
    0 AS payg_cost_usd_unconverted_nanos,
    0 AS payg_cost_known_count,
    0 AS payg_cost_unknown_count,
    0 AS billing_custom_nanos,
    0 AS billing_usd_unconverted_nanos,
    0 AS billing_charged_count,
    0 AS billing_unknown_count
FROM inference_run_observations r
JOIN interaction_observations i ON i.id = r.interaction_id
JOIN stats_usage_run_recovery_source AS recovery ON recovery.run_id = r.id
WHERE i.api_key_id IS NOT NULL AND i.api_key_id <> ''
  AND r.status IN ('completed','failed','waiting_client','superseded')
  AND r.finished_at IS NOT NULL
  AND (r.failure_json IS NOT NULL OR COALESCE(r.terminal_reason,'') NOT IN ('cancelled','client_disconnected','websocket_delivery_dropped','request_aborted'))
  AND NOT r.rejected_before_target;

-- 3. 保留期明细回填 api_key 维度的 run 终态指标与 attempt 上游指标。
INSERT INTO stats_usage_checkpoints (
    source_kind, source_id, scope, identity, bucket_start, entity_id, label,
    request_count, terminal_request_count, failed_request_count,
    recovered_request_count, recovery_known_request_count,
    upstream_request_count, upstream_error_count,
    input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known,
    cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known,
    reasoning_tokens_sum, reasoning_tokens_known,
    duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count,
    successful_attempt_count, successful_output_known_count, successful_duration_known_count,
    successful_output_sum, successful_duration_sum, last_used_at,
    cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count,
    payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count,
    billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count
)
SELECT
    'run', r.id, 'api_key', i.api_key_id, (r.started_at / 900000) * 900000,
    i.api_key_id, COALESCE(NULLIF(i.api_key_name,''),i.api_key_id),
    0, 1, CASE WHEN r.status='failed' THEN 1 ELSE 0 END,
    recovery.recovered_request_count, recovery.recovery_known_request_count,
    0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, r.started_at,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0
FROM inference_run_observations r
JOIN interaction_observations i ON i.id = r.interaction_id
JOIN stats_usage_run_recovery_source AS recovery ON recovery.run_id = r.id
WHERE i.api_key_id IS NOT NULL AND i.api_key_id <> ''
  AND r.status IN ('completed','failed','waiting_client','superseded')
  AND r.finished_at IS NOT NULL
  AND (r.failure_json IS NOT NULL OR COALESCE(r.terminal_reason,'') NOT IN ('cancelled','client_disconnected','websocket_delivery_dropped','request_aborted'))
  AND NOT r.rejected_before_target
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO NOTHING;

UPDATE stats_usage_checkpoints AS c
SET upstream_request_count = src.upstream_request_count,
    upstream_error_count = src.upstream_error_count
FROM (
    SELECT
        a.id AS source_id,
        COALESCE(t.api_key_id,'') AS identity,
        (t.started_at / 900000) * 900000 AS bucket_start,
        CASE WHEN a.status='completed' OR (a.status='failed' AND a.error_source='upstream') THEN 1 ELSE 0 END AS upstream_request_count,
        CASE WHEN a.status='failed' AND a.error_source='upstream' THEN 1 ELSE 0 END AS upstream_error_count
    FROM target_attempt_observations a
    JOIN model_turn_observations t ON t.id = a.model_turn_id
    WHERE a.status = 'completed' OR (a.status = 'failed' AND a.error_source = 'upstream')
) AS src
WHERE c.source_kind = 'attempt'
  AND c.source_id = src.source_id
  AND c.scope = 'api_key'
  AND c.identity = src.identity
  AND c.bucket_start = src.bucket_start
  AND (c.upstream_request_count <> src.upstream_request_count
       OR c.upstream_error_count <> src.upstream_error_count);

-- 4. 新增模型分布窄桶表与检查点表（永久保留长期桶，明细清理仅回收检查点）。
CREATE TABLE stats_model_breakdown_buckets (
    filter_scope  TEXT NOT NULL,
    filter_id     TEXT NOT NULL,
    model_kind    TEXT NOT NULL,
    bucket_start  BIGINT NOT NULL,
    provider_id   TEXT NOT NULL,
    model_key     TEXT NOT NULL,
    label         TEXT NOT NULL,
    request_count BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key)
);

CREATE INDEX stats_model_breakdown_window_idx
    ON stats_model_breakdown_buckets (filter_scope, model_kind, bucket_start);

CREATE TABLE stats_model_breakdown_checkpoints (
    source_kind   TEXT NOT NULL,
    source_id     TEXT NOT NULL,
    filter_scope  TEXT NOT NULL,
    filter_id     TEXT NOT NULL,
    model_kind    TEXT NOT NULL,
    bucket_start  BIGINT NOT NULL,
    provider_id   TEXT NOT NULL,
    model_key     TEXT NOT NULL,
    label         TEXT NOT NULL,
    request_count BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (source_kind, source_id, filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key)
);

CREATE VIEW stats_model_breakdown_turn_source AS
SELECT
    'turn'::TEXT AS source_kind,
    t.id AS source_id,
    'api_key'::TEXT AS filter_scope,
    t.api_key_id AS filter_id,
    'route'::TEXT AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    ''::TEXT AS provider_id,
    t.route_id AS model_key,
    COALESCE(NULLIF(t.model_display_name, ''), t.route_id) AS label,
    1::BIGINT AS request_count
FROM model_turn_observations t
WHERE t.api_key_id IS NOT NULL AND t.api_key_id <> ''
  AND t.route_id <> '';

CREATE VIEW stats_model_breakdown_attempt_source AS
SELECT
    'attempt'::TEXT AS source_kind,
    a.id AS source_id,
    'provider'::TEXT AS filter_scope,
    a.provider_id AS filter_id,
    'upstream'::TEXT AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    a.provider_id AS provider_id,
    a.upstream_model AS model_key,
    a.upstream_model AS label,
    1::BIGINT AS request_count
FROM target_attempt_observations a
JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE (a.status = 'completed' OR (a.status = 'failed' AND a.error_source = 'upstream'))
  AND a.provider_id <> '' AND a.upstream_model <> ''
UNION ALL
SELECT
    'attempt'::TEXT AS source_kind,
    a.id AS source_id,
    'provider'::TEXT AS filter_scope,
    a.provider_id AS filter_id,
    'route'::TEXT AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    ''::TEXT AS provider_id,
    t.route_id AS model_key,
    COALESCE(NULLIF(t.model_display_name, ''), t.route_id) AS label,
    1::BIGINT AS request_count
FROM target_attempt_observations a
JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE (a.status = 'completed' OR (a.status = 'failed' AND a.error_source = 'upstream'))
  AND a.provider_id <> '' AND t.route_id <> ''
UNION ALL
SELECT
    'attempt'::TEXT AS source_kind,
    a.id AS source_id,
    'api_key'::TEXT AS filter_scope,
    t.api_key_id AS filter_id,
    'upstream'::TEXT AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    a.provider_id AS provider_id,
    a.upstream_model AS model_key,
    a.upstream_model AS label,
    1::BIGINT AS request_count
FROM target_attempt_observations a
JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE (a.status = 'completed' OR (a.status = 'failed' AND a.error_source = 'upstream'))
  AND a.provider_id <> '' AND a.upstream_model <> ''
  AND t.api_key_id IS NOT NULL AND t.api_key_id <> '';

CREATE FUNCTION stats_model_breakdown_credit() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO stats_model_breakdown_buckets (
        filter_scope, filter_id, model_kind, bucket_start,
        provider_id, model_key, label, request_count
    ) VALUES (
        NEW.filter_scope, NEW.filter_id, NEW.model_kind, NEW.bucket_start,
        NEW.provider_id, NEW.model_key, NEW.label, NEW.request_count
    )
    ON CONFLICT (filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) DO UPDATE SET
        label = EXCLUDED.label,
        request_count = stats_model_breakdown_buckets.request_count + EXCLUDED.request_count;
    RETURN NULL;
END;
$$;

CREATE FUNCTION stats_model_breakdown_delta() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO stats_model_breakdown_buckets (
        filter_scope, filter_id, model_kind, bucket_start,
        provider_id, model_key, label, request_count
    ) VALUES (
        NEW.filter_scope, NEW.filter_id, NEW.model_kind, NEW.bucket_start,
        NEW.provider_id, NEW.model_key, NEW.label, NEW.request_count - OLD.request_count
    )
    ON CONFLICT (filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) DO UPDATE SET
        label = EXCLUDED.label,
        request_count = stats_model_breakdown_buckets.request_count + EXCLUDED.request_count;
    DELETE FROM stats_model_breakdown_buckets
    WHERE filter_scope = NEW.filter_scope
      AND filter_id = NEW.filter_id
      AND model_kind = NEW.model_kind
      AND bucket_start = NEW.bucket_start
      AND provider_id = NEW.provider_id
      AND model_key = NEW.model_key
      AND request_count <= 0;
    RETURN NULL;
END;
$$;

CREATE FUNCTION stats_model_breakdown_debit() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF (OLD.source_kind = 'attempt' AND EXISTS (SELECT 1 FROM target_attempt_observations WHERE id = OLD.source_id))
       OR (OLD.source_kind <> 'attempt' AND EXISTS (SELECT 1 FROM model_turn_observations WHERE id = OLD.source_id))
    THEN
        UPDATE stats_model_breakdown_buckets
        SET request_count = request_count - OLD.request_count
        WHERE filter_scope = OLD.filter_scope
          AND filter_id = OLD.filter_id
          AND model_kind = OLD.model_kind
          AND bucket_start = OLD.bucket_start
          AND provider_id = OLD.provider_id
          AND model_key = OLD.model_key;
        DELETE FROM stats_model_breakdown_buckets
        WHERE filter_scope = OLD.filter_scope
          AND filter_id = OLD.filter_id
          AND model_kind = OLD.model_kind
          AND bucket_start = OLD.bucket_start
          AND provider_id = OLD.provider_id
          AND model_key = OLD.model_key
          AND request_count <= 0;
    END IF;
    RETURN NULL;
END;
$$;

CREATE FUNCTION stats_model_breakdown_turn_refresh() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        DELETE FROM stats_model_breakdown_checkpoints
        WHERE source_kind = 'turn' AND source_id = OLD.id
          AND NOT EXISTS (
              SELECT 1 FROM stats_model_breakdown_turn_source AS s
              WHERE s.source_id = NEW.id
                AND s.filter_scope = stats_model_breakdown_checkpoints.filter_scope
                AND s.filter_id = stats_model_breakdown_checkpoints.filter_id
                AND s.model_kind = stats_model_breakdown_checkpoints.model_kind
                AND s.bucket_start = stats_model_breakdown_checkpoints.bucket_start
                AND s.provider_id = stats_model_breakdown_checkpoints.provider_id
                AND s.model_key = stats_model_breakdown_checkpoints.model_key
          );
    END IF;
    INSERT INTO stats_model_breakdown_checkpoints (
        source_kind, source_id, filter_scope, filter_id, model_kind,
        bucket_start, provider_id, model_key, label, request_count
    )
    SELECT
        source_kind, source_id, filter_scope, filter_id, model_kind,
        bucket_start, provider_id, model_key, label, request_count
    FROM stats_model_breakdown_turn_source
    WHERE source_id = NEW.id
    ON CONFLICT (source_kind, source_id, filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) DO UPDATE SET
        label = EXCLUDED.label,
        request_count = EXCLUDED.request_count
    WHERE (stats_model_breakdown_checkpoints.label, stats_model_breakdown_checkpoints.request_count)
          IS DISTINCT FROM (EXCLUDED.label, EXCLUDED.request_count);
    RETURN NULL;
END;
$$;

CREATE FUNCTION stats_model_breakdown_turn_reclaim() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM stats_model_breakdown_checkpoints
    WHERE source_kind = 'turn' AND source_id = OLD.id;
    RETURN NULL;
END;
$$;

CREATE FUNCTION stats_model_breakdown_attempt_refresh() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        DELETE FROM stats_model_breakdown_checkpoints
        WHERE source_kind = 'attempt' AND source_id = OLD.id
          AND NOT EXISTS (
              SELECT 1 FROM stats_model_breakdown_attempt_source AS s
              WHERE s.source_id = NEW.id
                AND s.filter_scope = stats_model_breakdown_checkpoints.filter_scope
                AND s.filter_id = stats_model_breakdown_checkpoints.filter_id
                AND s.model_kind = stats_model_breakdown_checkpoints.model_kind
                AND s.bucket_start = stats_model_breakdown_checkpoints.bucket_start
                AND s.provider_id = stats_model_breakdown_checkpoints.provider_id
                AND s.model_key = stats_model_breakdown_checkpoints.model_key
          );
    END IF;
    INSERT INTO stats_model_breakdown_checkpoints (
        source_kind, source_id, filter_scope, filter_id, model_kind,
        bucket_start, provider_id, model_key, label, request_count
    )
    SELECT
        source_kind, source_id, filter_scope, filter_id, model_kind,
        bucket_start, provider_id, model_key, label, request_count
    FROM stats_model_breakdown_attempt_source
    WHERE source_id = NEW.id
    ON CONFLICT (source_kind, source_id, filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) DO UPDATE SET
        label = EXCLUDED.label,
        request_count = EXCLUDED.request_count
    WHERE (stats_model_breakdown_checkpoints.label, stats_model_breakdown_checkpoints.request_count)
          IS DISTINCT FROM (EXCLUDED.label, EXCLUDED.request_count);
    RETURN NULL;
END;
$$;

CREATE FUNCTION stats_model_breakdown_attempt_reclaim() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM stats_model_breakdown_checkpoints
    WHERE source_kind = 'attempt' AND source_id = OLD.id;
    RETURN NULL;
END;
$$;

CREATE TRIGGER stats_model_breakdown_credit
AFTER INSERT ON stats_model_breakdown_checkpoints
FOR EACH ROW EXECUTE FUNCTION stats_model_breakdown_credit();

CREATE TRIGGER stats_model_breakdown_delta
AFTER UPDATE ON stats_model_breakdown_checkpoints
FOR EACH ROW EXECUTE FUNCTION stats_model_breakdown_delta();

CREATE TRIGGER stats_model_breakdown_debit
AFTER DELETE ON stats_model_breakdown_checkpoints
FOR EACH ROW EXECUTE FUNCTION stats_model_breakdown_debit();

CREATE TRIGGER stats_model_breakdown_turn_insert
AFTER INSERT ON model_turn_observations
FOR EACH ROW
WHEN (NEW.api_key_id IS NOT NULL AND NEW.api_key_id <> '' AND NEW.route_id <> '')
EXECUTE FUNCTION stats_model_breakdown_turn_refresh();

CREATE TRIGGER stats_model_breakdown_turn_update
AFTER UPDATE OF id, route_id, model_display_name, api_key_id, started_at ON model_turn_observations
FOR EACH ROW
WHEN (OLD.id IS DISTINCT FROM NEW.id
   OR OLD.route_id IS DISTINCT FROM NEW.route_id
   OR OLD.model_display_name IS DISTINCT FROM NEW.model_display_name
   OR OLD.api_key_id IS DISTINCT FROM NEW.api_key_id
   OR OLD.started_at IS DISTINCT FROM NEW.started_at)
EXECUTE FUNCTION stats_model_breakdown_turn_refresh();

CREATE TRIGGER stats_model_breakdown_turn_reclaim
AFTER DELETE ON model_turn_observations
FOR EACH ROW EXECUTE FUNCTION stats_model_breakdown_turn_reclaim();

CREATE TRIGGER stats_model_breakdown_attempt_insert
AFTER INSERT ON target_attempt_observations
FOR EACH ROW
WHEN (NEW.status = 'completed' OR (NEW.status = 'failed' AND NEW.error_source = 'upstream'))
EXECUTE FUNCTION stats_model_breakdown_attempt_refresh();

CREATE TRIGGER stats_model_breakdown_attempt_update
AFTER UPDATE OF id, model_turn_id, provider_id, upstream_model, status, error_source ON target_attempt_observations
FOR EACH ROW
WHEN (OLD.id IS DISTINCT FROM NEW.id
   OR OLD.model_turn_id IS DISTINCT FROM NEW.model_turn_id
   OR OLD.provider_id IS DISTINCT FROM NEW.provider_id
   OR OLD.upstream_model IS DISTINCT FROM NEW.upstream_model
   OR OLD.status IS DISTINCT FROM NEW.status
   OR OLD.error_source IS DISTINCT FROM NEW.error_source)
EXECUTE FUNCTION stats_model_breakdown_attempt_refresh();

CREATE TRIGGER stats_model_breakdown_attempt_reclaim
AFTER DELETE ON target_attempt_observations
FOR EACH ROW EXECUTE FUNCTION stats_model_breakdown_attempt_reclaim();

-- 5. 保留期内明细回填模型分布窄桶。
INSERT INTO stats_model_breakdown_checkpoints (
    source_kind, source_id, filter_scope, filter_id, model_kind,
    bucket_start, provider_id, model_key, label, request_count
)
SELECT
    source_kind, source_id, filter_scope, filter_id, model_kind,
    bucket_start, provider_id, model_key, label, request_count
FROM stats_model_breakdown_turn_source
ON CONFLICT (source_kind, source_id, filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) DO NOTHING;

INSERT INTO stats_model_breakdown_checkpoints (
    source_kind, source_id, filter_scope, filter_id, model_kind,
    bucket_start, provider_id, model_key, label, request_count
)
SELECT
    source_kind, source_id, filter_scope, filter_id, model_kind,
    bucket_start, provider_id, model_key, label, request_count
FROM stats_model_breakdown_attempt_source
ON CONFLICT (source_kind, source_id, filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) DO NOTHING;
