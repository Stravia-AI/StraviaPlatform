-- 先按来源键定位事实，再展开统计维度。避免每个维度重新关联轮次和尝试，
-- 仍由现有 checkpoint 差额触发器维护长期汇总，不重写历史、价格或计费。
DROP VIEW stats_usage_turn_source;
DROP VIEW stats_usage_attempt_source;
DROP VIEW stats_usage_run_source;
DROP VIEW stats_model_breakdown_attempt_source;

CREATE VIEW stats_usage_turn_source AS
WITH dimensions(kind) AS (VALUES ('global'), ('model'), ('api_key'), ('project_key'), ('project'))
SELECT
    'turn'::text AS source_kind,
    t.id AS source_id,
    CASE d.kind WHEN 'project_key' THEN 'project_api_key:' || t.project_id
        ELSE d.kind END AS scope,
    CASE d.kind WHEN 'global' THEN '' WHEN 'model' THEN t.route_id
        WHEN 'project' THEN t.project_id
        ELSE COALESCE(t.api_key_id, '') END AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    CASE d.kind WHEN 'global' THEN NULL WHEN 'model' THEN NULLIF(t.route_id, '')
        WHEN 'project' THEN t.project_id
        ELSE t.api_key_id END AS entity_id,
    CASE d.kind WHEN 'global' THEN '' WHEN 'model' THEN COALESCE(NULLIF(t.model_display_name, ''), t.route_id)
        WHEN 'project' THEN COALESCE(NULLIF(t.project_name, ''),
            (SELECT p.name FROM projects p WHERE p.id = t.project_id), t.project_id)
        ELSE COALESCE(NULLIF(t.api_key_name, ''), t.api_key_id, 'Unknown API Key') END AS label,
    CASE WHEN d.kind = 'global' THEN 0 ELSE 1 END AS request_count,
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
    COALESCE(t.finished_at - t.started_at, (0)::bigint) AS duration_ms_sum,
    CASE WHEN t.finished_at IS NOT NULL THEN 1 ELSE 0 END AS duration_ms_count,
    0 AS first_token_ms_sum,
    0 AS first_token_ms_count,
    0 AS successful_attempt_count,
    0 AS successful_output_known_count,
    0 AS successful_duration_known_count,
    0 AS successful_output_sum,
    0 AS successful_duration_sum,
    t.started_at AS last_used_at,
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
    0 AS billing_unknown_count,
    0 AS image_count_sum,
    0 AS input_characters_sum,
    0 AS audio_duration_ms_sum,
    0 AS audio_duration_known_count,
    0 AS tps_excluded_attempt_count
FROM model_turn_observations t
CROSS JOIN dimensions d
WHERE (d.kind NOT IN ('project', 'project_key') OR t.project_id <> '');

CREATE VIEW stats_usage_attempt_source AS
WITH dimensions(kind) AS (VALUES ('global'), ('model'), ('api_key'), ('project_key'), ('project'), ('provider'), ('worker'))
SELECT
    'attempt'::text AS source_kind,
    a.id AS source_id,
    CASE d.kind WHEN 'project_key' THEN 'project_api_key:' || a.project_id
        ELSE d.kind END AS scope,
    CASE d.kind WHEN 'global' THEN '' WHEN 'model' THEN a.route_id
        WHEN 'project' THEN a.project_id
        WHEN 'provider' THEN a.provider_id WHEN 'worker' THEN a.worker_id
        ELSE COALESCE(a.api_key_id, '') END AS identity,
    (a.started_at / 900000) * 900000 AS bucket_start,
    CASE d.kind WHEN 'global' THEN NULL WHEN 'model' THEN NULLIF(a.route_id, '')
        WHEN 'project' THEN a.project_id
        WHEN 'provider' THEN NULLIF(a.provider_id, '') WHEN 'worker' THEN NULLIF(a.worker_id, '')
        ELSE a.api_key_id END AS entity_id,
    CASE d.kind WHEN 'global' THEN '' WHEN 'model' THEN COALESCE(NULLIF(a.model_display_name, ''), a.route_id)
        WHEN 'project' THEN COALESCE(NULLIF(a.project_name, ''),
            (SELECT p.name FROM projects p WHERE p.id = a.project_id), a.project_id)
        WHEN 'provider' THEN COALESCE(NULLIF(a.provider_name, ''), a.provider_id)
        WHEN 'worker' THEN COALESCE(NULLIF(a.worker_name, ''), a.worker_id)
        ELSE COALESCE(NULLIF(a.api_key_name, ''), a.api_key_id, 'Unknown API Key') END AS label,
    0 AS request_count,
    0 AS terminal_request_count,
    0 AS failed_request_count,
    0 AS recovered_request_count,
    0 AS recovery_known_request_count,
    CASE WHEN d.kind <> 'model' AND (a.status='completed' OR (a.status='failed' AND a.error_source='upstream')) THEN 1 ELSE 0 END AS upstream_request_count,
    CASE WHEN d.kind <> 'model' AND a.status='failed' AND a.error_source='upstream' THEN 1 ELSE 0 END AS upstream_error_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND (a.cache_read_tokens IS NOT NULL OR a.effective_purpose <> 'inference') THEN CASE WHEN a.input_tokens > COALESCE(a.cache_read_tokens, (0)::bigint) THEN a.input_tokens - COALESCE(a.cache_read_tokens, (0)::bigint) ELSE (0)::bigint END ELSE (0)::bigint END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND (a.cache_read_tokens IS NOT NULL OR a.effective_purpose <> 'inference') THEN 1 ELSE 0 END AS input_tokens_known,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE (0)::bigint END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE (0)::bigint END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE (0)::bigint END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN a.reasoning_tokens ELSE (0)::bigint END AS reasoning_tokens_sum,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN 1 ELSE 0 END AS reasoning_tokens_known,
    CASE WHEN d.kind IN ('provider','worker') THEN COALESCE(a.duration_ms, 0) ELSE 0 END AS duration_ms_sum,
    CASE WHEN d.kind IN ('provider','worker') AND a.duration_ms IS NOT NULL THEN 1 ELSE 0 END AS duration_ms_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.first_token_ms, (0)::bigint) ELSE (0)::bigint END AS first_token_ms_sum,
    CASE WHEN a.status='completed' AND a.first_token_ms IS NOT NULL THEN 1 ELSE 0 END AS first_token_ms_count,
    CASE WHEN a.status='completed' THEN 1 ELSE 0 END AS successful_attempt_count,
    CASE WHEN a.status='completed' AND a.effective_purpose = 'inference' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS successful_output_known_count,
    CASE WHEN a.status='completed' AND a.effective_purpose = 'inference' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN 1 ELSE 0 END AS successful_duration_known_count,
    CASE WHEN a.status='completed' AND a.effective_purpose = 'inference' THEN COALESCE(a.output_tokens, (0)::bigint) ELSE (0)::bigint END AS successful_output_sum,
    CASE WHEN a.status='completed' AND a.effective_purpose = 'inference' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN a.duration_ms ELSE (0)::bigint END AS successful_duration_sum,
    a.started_at AS last_used_at,
    CASE WHEN a.cost_custom_nanos IS NOT NULL THEN a.cost_custom_nanos ELSE (0)::bigint END AS cost_custom_nanos,
    CASE WHEN a.cost_custom_nanos IS NULL THEN COALESCE(a.cost_usd_nanos, (0)::bigint) ELSE (0)::bigint END AS cost_usd_unconverted_nanos,
    CASE WHEN a.cost_usd_nanos IS NOT NULL THEN 1 ELSE 0 END AS cost_known_count,
    CASE WHEN a.status <> 'running' AND a.cost_basis IS NOT NULL AND a.cost_usd_nanos IS NULL THEN 1 ELSE 0 END AS cost_unknown_count,
    CASE WHEN a.cost_basis='usage' AND a.cost_custom_nanos IS NOT NULL THEN a.cost_custom_nanos ELSE (0)::bigint END AS payg_cost_custom_nanos,
    CASE WHEN a.cost_basis='usage' AND a.cost_custom_nanos IS NULL THEN COALESCE(a.cost_usd_nanos, (0)::bigint) ELSE (0)::bigint END AS payg_cost_usd_unconverted_nanos,
    CASE WHEN a.cost_basis='usage' AND a.cost_usd_nanos IS NOT NULL THEN 1 ELSE 0 END AS payg_cost_known_count,
    CASE WHEN a.status <> 'running' AND a.cost_basis='usage' AND a.cost_usd_nanos IS NULL THEN 1 ELSE 0 END AS payg_cost_unknown_count,
    CASE WHEN a.billing_state='charged' AND a.billing_custom_nanos IS NOT NULL THEN a.billing_custom_nanos ELSE (0)::bigint END AS billing_custom_nanos,
    CASE WHEN a.billing_state='charged' AND a.billing_custom_nanos IS NULL THEN COALESCE(a.billing_usd_nanos, (0)::bigint) ELSE (0)::bigint END AS billing_usd_unconverted_nanos,
    CASE WHEN a.billing_state='charged' THEN 1 ELSE 0 END AS billing_charged_count,
    CASE WHEN a.billing_state='unknown' THEN 1 ELSE 0 END AS billing_unknown_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.image_count, (0)::bigint) ELSE (0)::bigint END AS image_count_sum,
    CASE WHEN a.status='completed' THEN COALESCE(a.input_characters, (0)::bigint) ELSE (0)::bigint END AS input_characters_sum,
    CASE WHEN a.status='completed' THEN COALESCE(a.audio_duration_ms, (0)::bigint) ELSE (0)::bigint END AS audio_duration_ms_sum,
    CASE WHEN a.status='completed' AND a.audio_duration_ms IS NOT NULL THEN 1 ELSE 0 END AS audio_duration_known_count,
    CASE WHEN a.status='completed' AND a.effective_purpose <> 'inference' THEN 1 ELSE 0 END AS tps_excluded_attempt_count
FROM (
    SELECT a.id, a.status, a.error_source, a.backend_kind, a.provider_id, a.provider_name,
        a.worker_id, a.worker_name, a.first_token_ms, a.duration_ms, a.input_tokens, a.output_tokens,
        a.cache_read_tokens, a.cache_write_tokens, a.reasoning_tokens, a.cost_custom_nanos, a.cost_usd_nanos,
        a.cost_basis, a.billing_custom_nanos, a.billing_usd_nanos, a.billing_state, a.image_count,
        a.input_characters, a.audio_duration_ms, COALESCE(NULLIF(a.project_id, ''), mt.project_id) AS project_id,
        mt.project_name, mt.api_key_id, mt.api_key_name, mt.route_id, mt.started_at, mt.model_display_name,
        COALESCE(
        a.route_purpose,
        mt.route_purpose,
        (SELECT m.purpose FROM models m WHERE m.id = mt.route_id LIMIT 1),
        CASE
            WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
             AND a.input_tokens IS NULL AND a.output_tokens IS NULL
            THEN 'non_inference'
            ELSE 'inference'
        END
    ) AS effective_purpose
    FROM target_attempt_observations a
    JOIN model_turn_observations mt ON mt.id = a.model_turn_id
) a
CROSS JOIN dimensions d
WHERE (d.kind NOT IN ('project', 'project_key') OR a.project_id <> '')
  AND (d.kind NOT IN ('provider','worker') OR d.kind = a.backend_kind)
  -- 未产生时长或金额的进行中尝试，唯一变动只是最近活动时间。Run 已记录
  -- 上游请求，等终态再写尝试贡献，可省去整组全零检查点及后续差额更新。
  AND (a.status <> 'running' OR a.duration_ms IS NOT NULL
       OR a.cost_usd_nanos IS NOT NULL OR a.cost_custom_nanos IS NOT NULL
       OR a.billing_state IN ('charged','unknown'));

CREATE VIEW stats_usage_run_source AS
WITH dimensions(kind) AS (VALUES ('global'), ('api_key'), ('project'))
SELECT
    'run' AS source_kind,
    r.id AS source_id,
    d.kind AS scope,
    CASE d.kind WHEN 'global' THEN '' WHEN 'api_key' THEN i.api_key_id ELSE i.project_id END AS identity,
    (r.started_at / 900000) * 900000 AS bucket_start,
    CASE d.kind WHEN 'api_key' THEN i.api_key_id WHEN 'project' THEN i.project_id END AS entity_id,
    CASE d.kind WHEN 'global' THEN '' WHEN 'api_key' THEN COALESCE(NULLIF(i.api_key_name, ''), i.api_key_id)
        ELSE COALESCE(NULLIF(i.project_name, ''), (SELECT p.name FROM projects p WHERE p.id = i.project_id), i.project_id) END AS label,
    CASE WHEN d.kind = 'global' THEN 1 ELSE 0 END AS request_count,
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
    0 AS billing_unknown_count,
    0 AS image_count_sum,
    0 AS input_characters_sum,
    0 AS audio_duration_ms_sum,
    0 AS audio_duration_known_count,
    0 AS tps_excluded_attempt_count
FROM inference_run_observations r
-- 只对当前 Run 求一次恢复证据，避免被维度展开复制相关子查询。
CROSS JOIN LATERAL (
    SELECT recovered_request_count, recovery_known_request_count
    FROM stats_usage_run_recovery_source WHERE run_id = r.id
    OFFSET 0
) recovery
LEFT JOIN interaction_observations i ON i.id = r.interaction_id
CROSS JOIN dimensions d
WHERE d.kind = 'global' OR (
    ((d.kind = 'api_key' AND i.api_key_id <> '') OR (d.kind = 'project' AND i.project_id <> ''))
    AND r.status IN ('completed','failed','waiting_client','superseded')
    AND r.finished_at IS NOT NULL
    AND (r.failure_json IS NOT NULL OR COALESCE(r.terminal_reason,'') NOT IN ('cancelled','client_disconnected','websocket_delivery_dropped','request_aborted'))
    AND NOT r.rejected_before_target
)
UNION ALL
SELECT
    'run' AS source_kind,
    r.id AS source_id,
    a.backend_kind AS scope,
    a.backend_id AS identity,
    (r.started_at / 900000) * 900000 AS bucket_start,
    NULLIF(a.backend_id, '') AS entity_id,
    COALESCE(NULLIF(MAX(a.backend_name), ''), a.backend_id) AS label,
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
    0 AS billing_unknown_count,
    0 AS image_count_sum,
    0 AS input_characters_sum,
    0 AS audio_duration_ms_sum,
    0 AS audio_duration_known_count,
    0 AS tps_excluded_attempt_count
FROM inference_run_observations r
JOIN (
    SELECT run_id, backend_kind,
        CASE backend_kind WHEN 'provider' THEN provider_id ELSE worker_id END AS backend_id,
        CASE backend_kind WHEN 'provider' THEN provider_name ELSE worker_name END AS backend_name
    FROM target_attempt_observations WHERE backend_kind IN ('provider', 'worker')
) a ON a.run_id = r.id
GROUP BY r.id, r.started_at, a.backend_kind, a.backend_id;

CREATE VIEW stats_model_breakdown_attempt_source AS
WITH filters(kind) AS (VALUES ('backend'), ('api_key'), ('project')),
     models(kind) AS (VALUES ('upstream'), ('route'))
SELECT
    'attempt' AS source_kind,
    a.id AS source_id,
    CASE f.kind WHEN 'backend' THEN a.backend_kind ELSE f.kind END AS filter_scope,
    CASE f.kind WHEN 'backend' THEN a.backend_id WHEN 'api_key' THEN t.api_key_id
        ELSE COALESCE(NULLIF(a.project_id, ''), t.project_id) END AS filter_id,
    m.kind AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    CASE m.kind WHEN 'upstream' THEN a.backend_id ELSE '' END AS provider_id,
    CASE m.kind WHEN 'upstream' THEN a.upstream_model ELSE t.route_id END AS model_key,
    CASE m.kind WHEN 'upstream' THEN a.upstream_model ELSE COALESCE(NULLIF(t.model_display_name, ''), t.route_id) END AS label,
    CASE WHEN m.kind = 'route' AND f.kind <> 'backend' THEN 0 ELSE 1 END::bigint AS request_count,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END)::BIGINT AS input_tokens_sum,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS input_tokens_known,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END)::BIGINT AS output_tokens_sum,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS output_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END)::BIGINT AS cache_read_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_read_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END)::BIGINT AS cache_write_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_write_tokens_known
FROM (
    SELECT id, model_turn_id, project_id, backend_kind, upstream_model, status,
        CASE backend_kind WHEN 'provider' THEN provider_id WHEN 'worker' THEN worker_id END AS backend_id,
        input_tokens, output_tokens, cache_read_tokens, cache_write_tokens
    FROM target_attempt_observations
    WHERE status = 'completed' OR (status = 'failed' AND error_source = 'upstream')
) a
JOIN model_turn_observations t ON t.id = a.model_turn_id
CROSS JOIN filters f CROSS JOIN models m
WHERE (f.kind <> 'backend' OR a.backend_id <> '')
  AND (f.kind <> 'api_key' OR t.api_key_id <> '')
  AND (f.kind <> 'project' OR COALESCE(NULLIF(a.project_id, ''), t.project_id) <> '')
  AND ((m.kind = 'upstream' AND a.upstream_model <> '' AND a.backend_id <> '')
      OR (m.kind = 'route' AND t.route_id <> '' AND (a.status = 'completed' OR f.kind = 'backend')));

-- 只有等待客户端的 Run 参与过期扫描。其他 Run 的每次流式活动不再维护时间索引。
DROP INDEX inference_runs_status_idx;
CREATE INDEX inference_runs_waiting_active_idx
    ON inference_run_observations(last_active_at) WHERE status = 'waiting_client';

-- 先按来源定位，再物化至多一组维度，删除失效键与写入现键复用同一结果。
-- 两个写集按键互斥；来源仍在时删除的维度仍由 debit 在事务内冲回。
CREATE FUNCTION stats_usage_refresh_run(run_key text, prune boolean) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    WITH projected AS MATERIALIZED (
        SELECT
            source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
            terminal_request_count, failed_request_count, recovered_request_count,
            recovery_known_request_count, last_used_at
        FROM stats_usage_run_source WHERE source_id = run_key
    ), removed AS (
        DELETE FROM stats_usage_checkpoints
        WHERE prune AND source_kind = 'run' AND source_id = run_key
          AND (scope, identity, bucket_start) NOT IN (
              SELECT scope, identity, bucket_start FROM projected
          )
    )
    INSERT INTO stats_usage_checkpoints AS c (
        source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
        terminal_request_count, failed_request_count, recovered_request_count,
        recovery_known_request_count, last_used_at
    )
    SELECT * FROM projected
    ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
        (
            entity_id, label, request_count, terminal_request_count, failed_request_count,
            recovered_request_count, recovery_known_request_count, last_used_at
        ) = (
            excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
            excluded.failed_request_count, excluded.recovered_request_count,
            excluded.recovery_known_request_count, excluded.last_used_at
        )
    WHERE c.* IS DISTINCT FROM excluded.*;
END $$;

CREATE OR REPLACE FUNCTION stats_usage_run_change() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        DELETE FROM stats_usage_checkpoints WHERE source_kind = 'run' AND source_id = OLD.id;
        RETURN OLD;
    END IF;
    IF TG_OP = 'INSERT' AND NEW.finished_at IS NULL AND NOT EXISTS (
        SELECT FROM target_attempt_observations WHERE run_id = NEW.id
    ) AND NOT EXISTS (
        SELECT FROM stats_usage_checkpoints WHERE source_kind = 'run' AND source_id = NEW.id
    ) THEN
        INSERT INTO stats_usage_checkpoints (
            source_kind, source_id, scope, identity, bucket_start, label, request_count, last_used_at
        ) VALUES ('run', NEW.id, 'global', '', (NEW.started_at / 900000) * 900000, '', 1, NEW.started_at);
    ELSE
        PERFORM stats_usage_refresh_run(NEW.id, TG_OP = 'UPDATE');
    END IF;
    RETURN NEW;
END $$;

CREATE OR REPLACE FUNCTION stats_usage_attempt_change() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    run_finished boolean;
    run_started bigint;
    backend_id text;
    backend_label text;
BEGIN
    IF TG_OP = 'DELETE' THEN
        DELETE FROM stats_usage_checkpoints WHERE source_kind = 'attempt' AND source_id = OLD.id;
        RETURN OLD;
    END IF;
    backend_id := COALESCE(NEW.provider_id, NEW.worker_id);
    backend_label := COALESCE(NULLIF(COALESCE(NEW.provider_name, NEW.worker_name), ''), backend_id);
    SELECT finished_at IS NOT NULL, started_at INTO run_finished, run_started
    FROM inference_run_observations WHERE id = NEW.run_id FOR UPDATE;

    -- 进行中的尝试没有贡献时，新增无需读视图；修订仍须撤销先前的贡献。
    IF TG_OP = 'UPDATE' OR NEW.status <> 'running' OR NEW.duration_ms IS NOT NULL
        OR NEW.cost_usd_nanos IS NOT NULL OR NEW.cost_custom_nanos IS NOT NULL
        OR NEW.billing_state IN ('charged', 'unknown') THEN
        WITH projected AS MATERIALIZED (
            SELECT
                source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
                terminal_request_count, failed_request_count, recovered_request_count,
                recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum,
                input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
                cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known,
                reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count,
                first_token_ms_sum, first_token_ms_count, successful_attempt_count,
                successful_output_known_count, successful_duration_known_count, successful_output_sum,
                successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos,
                cost_known_count, cost_unknown_count, payg_cost_custom_nanos,
                payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count,
                billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count,
                billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum,
                audio_duration_known_count, tps_excluded_attempt_count
            FROM stats_usage_attempt_source WHERE source_id = NEW.id
        ), removed AS (
            DELETE FROM stats_usage_checkpoints
            WHERE TG_OP = 'UPDATE' AND source_kind = 'attempt' AND source_id = NEW.id
              AND (scope, identity, bucket_start) NOT IN (
                  SELECT scope, identity, bucket_start FROM projected
              )
        )
        INSERT INTO stats_usage_checkpoints AS c (
            source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
            terminal_request_count, failed_request_count, recovered_request_count,
            recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum,
            input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
            cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum,
            reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum,
            first_token_ms_count, successful_attempt_count, successful_output_known_count,
            successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at,
            cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count,
            payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count,
            payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos,
            billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum,
            audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count
        )
        SELECT * FROM projected
        ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
            (
                entity_id, label, request_count, terminal_request_count, failed_request_count,
                recovered_request_count, recovery_known_request_count, upstream_request_count,
                upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum,
                output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum,
                cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum,
                duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count,
                successful_output_known_count, successful_duration_known_count, successful_output_sum,
                successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos,
                cost_known_count, cost_unknown_count, payg_cost_custom_nanos,
                payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count,
                billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count,
                billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum,
                audio_duration_known_count, tps_excluded_attempt_count
            ) = (
                excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
                excluded.failed_request_count, excluded.recovered_request_count,
                excluded.recovery_known_request_count, excluded.upstream_request_count,
                excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known,
                excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum,
                excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
                excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum,
                excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count,
                excluded.first_token_ms_sum, excluded.first_token_ms_count,
                excluded.successful_attempt_count, excluded.successful_output_known_count,
                excluded.successful_duration_known_count, excluded.successful_output_sum,
                excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos,
                excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count,
                excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos,
                excluded.payg_cost_known_count, excluded.payg_cost_unknown_count,
                excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos,
                excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum,
                excluded.input_characters_sum, excluded.audio_duration_ms_sum,
                excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count
            )
        WHERE c.* IS DISTINCT FROM excluded.*;
    END IF;

    -- 仅一次尝试且尚未收尾：此后端的去重与 MAX 名称等价于本行。
    -- 只接受全局已入账、没有其他旧维度的状态，其余均按当前来源重新核对。
    IF NOT run_finished AND NOT EXISTS (
        SELECT FROM target_attempt_observations WHERE run_id = NEW.run_id AND id <> NEW.id
    ) AND EXISTS (
        SELECT FROM stats_usage_checkpoints
        WHERE source_kind = 'run' AND source_id = NEW.run_id
        HAVING count(*) FILTER (WHERE scope = 'global') = 1
           AND bool_and(bucket_start = (run_started / 900000) * 900000 AND (
               scope = 'global' OR (scope, identity, label) = (NEW.backend_kind, backend_id, backend_label)
           ))
    ) THEN
        INSERT INTO stats_usage_checkpoints (
            source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, last_used_at
        )
        SELECT 'run', NEW.run_id, NEW.backend_kind, backend_id, (run_started / 900000) * 900000,
            NULLIF(backend_id, ''), backend_label, 1, run_started
        WHERE NOT EXISTS (
            SELECT FROM stats_usage_checkpoints WHERE source_kind = 'run' AND source_id = NEW.run_id
              AND scope = NEW.backend_kind
        )
        ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
            label = excluded.label
        WHERE stats_usage_checkpoints.label IS DISTINCT FROM excluded.label;
    ELSE
        PERFORM stats_usage_refresh_run(NEW.run_id, TRUE);
    END IF;
    RETURN NEW;
END $$;

CREATE OR REPLACE FUNCTION stats_usage_turn_change() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        DELETE FROM stats_usage_checkpoints WHERE source_kind = 'turn' AND source_id = OLD.id;
        RETURN OLD;
    END IF;
    WITH projected AS MATERIALIZED (
        SELECT
            source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
            duration_ms_sum, duration_ms_count, last_used_at
        FROM stats_usage_turn_source WHERE source_id = NEW.id
    ), removed AS (
        DELETE FROM stats_usage_checkpoints
        WHERE TG_OP = 'UPDATE' AND source_kind = 'turn' AND source_id = NEW.id
          AND (scope, identity, bucket_start) NOT IN (
              SELECT scope, identity, bucket_start FROM projected
          )
    )
    INSERT INTO stats_usage_checkpoints AS c (
        source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
        duration_ms_sum, duration_ms_count, last_used_at
    )
    SELECT * FROM projected
    ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
        (
            entity_id, label, request_count, duration_ms_sum, duration_ms_count, last_used_at
        ) = (
            excluded.entity_id, excluded.label, excluded.request_count, excluded.duration_ms_sum,
            excluded.duration_ms_count, excluded.last_used_at
        )
    WHERE c.* IS DISTINCT FROM excluded.*;
    IF TG_OP = 'UPDATE' AND (OLD.route_id IS DISTINCT FROM NEW.route_id
                             OR OLD.route_purpose IS DISTINCT FROM NEW.route_purpose) THEN
        INSERT INTO stats_usage_checkpoints AS c (
            source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
            terminal_request_count, failed_request_count, recovered_request_count,
            recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum,
            input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
            cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum,
            reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum,
            first_token_ms_count, successful_attempt_count, successful_output_known_count,
            successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at,
            cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count,
            payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count,
            payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos,
            billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum,
            audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count
        )
        SELECT
            source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
            terminal_request_count, failed_request_count, recovered_request_count,
            recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum,
            input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
            cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum,
            reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum,
            first_token_ms_count, successful_attempt_count, successful_output_known_count,
            successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at,
            cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count,
            payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count,
            payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos,
            billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum,
            audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count
        FROM stats_usage_attempt_source
        WHERE source_id IN (SELECT id FROM target_attempt_observations WHERE model_turn_id = NEW.id)
        ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
            (
                entity_id, label, request_count, terminal_request_count, failed_request_count,
                recovered_request_count, recovery_known_request_count, upstream_request_count,
                upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum,
                output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum,
                cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum,
                duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count,
                successful_output_known_count, successful_duration_known_count, successful_output_sum,
                successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos,
                cost_known_count, cost_unknown_count, payg_cost_custom_nanos,
                payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count,
                billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count,
                billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum,
                audio_duration_known_count, tps_excluded_attempt_count
            ) = (
                excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
                excluded.failed_request_count, excluded.recovered_request_count,
                excluded.recovery_known_request_count, excluded.upstream_request_count,
                excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known,
                excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum,
                excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
                excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum,
                excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count,
                excluded.first_token_ms_sum, excluded.first_token_ms_count,
                excluded.successful_attempt_count, excluded.successful_output_known_count,
                excluded.successful_duration_known_count, excluded.successful_output_sum,
                excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos,
                excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count,
                excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos,
                excluded.payg_cost_known_count, excluded.payg_cost_unknown_count,
                excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos,
                excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum,
                excluded.input_characters_sum, excluded.audio_duration_ms_sum,
                excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count
            )
        WHERE c.* IS DISTINCT FROM excluded.*;
    END IF;
    RETURN NEW;
END $$;

-- 直接 SQL 可能在同一条 UPSERT 中交错插入、修订命中同一桶的不同来源，
-- 保留原行触发顺序（尤其是最后写入的名称）。来源触发器内改按语句入账。
DROP TRIGGER stats_usage_credit ON stats_usage_checkpoints;
CREATE TRIGGER stats_usage_credit AFTER INSERT ON stats_usage_checkpoints
FOR EACH ROW WHEN (pg_trigger_depth() = 0) EXECUTE FUNCTION stats_usage_credit();

CREATE FUNCTION stats_usage_credit_projection() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF pg_trigger_depth() = 1 OR NOT EXISTS (SELECT FROM inserted) THEN
        RETURN NULL;
    END IF;
    -- 通常每个来源只投影一次每个桶。轮次改路由时会一起修订多次尝试，
    -- 同桶增量须先合并，保留原来首次创建的身份、最后写入的名称和最大时间。
    IF EXISTS (SELECT FROM inserted GROUP BY scope, identity, bucket_start HAVING count(*) > 1) THEN
        INSERT INTO stats_usage_buckets AS b (
            scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count,
            failed_request_count, recovered_request_count, recovery_known_request_count,
            upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known,
            output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known,
            cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum,
            reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum,
            first_token_ms_count, successful_attempt_count, successful_output_known_count,
            successful_duration_known_count, successful_output_sum, successful_duration_sum,
            last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count,
            cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos,
            payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos,
            billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count,
            image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count,
            tps_excluded_attempt_count
        )
        SELECT scope, identity, bucket_start, (array_agg(entity_id))[1],
            (array_agg(label))[count(*)],
            sum(request_count), sum(terminal_request_count), sum(failed_request_count),
            sum(recovered_request_count), sum(recovery_known_request_count),
            sum(upstream_request_count), sum(upstream_error_count), sum(input_tokens_sum),
            sum(input_tokens_known), sum(output_tokens_sum), sum(output_tokens_known),
            sum(cache_read_tokens_sum), sum(cache_read_tokens_known), sum(cache_write_tokens_sum),
            sum(cache_write_tokens_known), sum(reasoning_tokens_sum), sum(reasoning_tokens_known),
            sum(duration_ms_sum), sum(duration_ms_count), sum(first_token_ms_sum),
            sum(first_token_ms_count), sum(successful_attempt_count),
            sum(successful_output_known_count), sum(successful_duration_known_count),
            sum(successful_output_sum), sum(successful_duration_sum), max(last_used_at),
            sum(cost_custom_nanos), sum(cost_usd_unconverted_nanos), sum(cost_known_count),
            sum(cost_unknown_count), sum(payg_cost_custom_nanos), sum(payg_cost_usd_unconverted_nanos),
            sum(payg_cost_known_count), sum(payg_cost_unknown_count), sum(billing_custom_nanos),
            sum(billing_usd_unconverted_nanos), sum(billing_charged_count), sum(billing_unknown_count),
            sum(image_count_sum), sum(input_characters_sum), sum(audio_duration_ms_sum),
            sum(audio_duration_known_count), sum(tps_excluded_attempt_count)
        FROM inserted
        GROUP BY scope, identity, bucket_start
        ORDER BY scope, identity, bucket_start
        ON CONFLICT (scope, identity, bucket_start) DO UPDATE SET
            request_count = b.request_count + excluded.request_count,
            terminal_request_count = b.terminal_request_count + excluded.terminal_request_count,
            failed_request_count = b.failed_request_count + excluded.failed_request_count,
            recovered_request_count = b.recovered_request_count + excluded.recovered_request_count,
            recovery_known_request_count = b.recovery_known_request_count + excluded.recovery_known_request_count,
            upstream_request_count = b.upstream_request_count + excluded.upstream_request_count,
            upstream_error_count = b.upstream_error_count + excluded.upstream_error_count,
            input_tokens_sum = b.input_tokens_sum + excluded.input_tokens_sum,
            input_tokens_known = b.input_tokens_known + excluded.input_tokens_known,
            output_tokens_sum = b.output_tokens_sum + excluded.output_tokens_sum,
            output_tokens_known = b.output_tokens_known + excluded.output_tokens_known,
            cache_read_tokens_sum = b.cache_read_tokens_sum + excluded.cache_read_tokens_sum,
            cache_read_tokens_known = b.cache_read_tokens_known + excluded.cache_read_tokens_known,
            cache_write_tokens_sum = b.cache_write_tokens_sum + excluded.cache_write_tokens_sum,
            cache_write_tokens_known = b.cache_write_tokens_known + excluded.cache_write_tokens_known,
            reasoning_tokens_sum = b.reasoning_tokens_sum + excluded.reasoning_tokens_sum,
            reasoning_tokens_known = b.reasoning_tokens_known + excluded.reasoning_tokens_known,
            duration_ms_sum = b.duration_ms_sum + excluded.duration_ms_sum,
            duration_ms_count = b.duration_ms_count + excluded.duration_ms_count,
            first_token_ms_sum = b.first_token_ms_sum + excluded.first_token_ms_sum,
            first_token_ms_count = b.first_token_ms_count + excluded.first_token_ms_count,
            successful_attempt_count = b.successful_attempt_count + excluded.successful_attempt_count,
            successful_output_known_count = b.successful_output_known_count + excluded.successful_output_known_count,
            successful_duration_known_count = b.successful_duration_known_count + excluded.successful_duration_known_count,
            successful_output_sum = b.successful_output_sum + excluded.successful_output_sum,
            successful_duration_sum = b.successful_duration_sum + excluded.successful_duration_sum,
            cost_custom_nanos = b.cost_custom_nanos + excluded.cost_custom_nanos,
            cost_usd_unconverted_nanos = b.cost_usd_unconverted_nanos + excluded.cost_usd_unconverted_nanos,
            cost_known_count = b.cost_known_count + excluded.cost_known_count,
            cost_unknown_count = b.cost_unknown_count + excluded.cost_unknown_count,
            payg_cost_custom_nanos = b.payg_cost_custom_nanos + excluded.payg_cost_custom_nanos,
            payg_cost_usd_unconverted_nanos = b.payg_cost_usd_unconverted_nanos + excluded.payg_cost_usd_unconverted_nanos,
            payg_cost_known_count = b.payg_cost_known_count + excluded.payg_cost_known_count,
            payg_cost_unknown_count = b.payg_cost_unknown_count + excluded.payg_cost_unknown_count,
            billing_custom_nanos = b.billing_custom_nanos + excluded.billing_custom_nanos,
            billing_usd_unconverted_nanos = b.billing_usd_unconverted_nanos + excluded.billing_usd_unconverted_nanos,
            billing_charged_count = b.billing_charged_count + excluded.billing_charged_count,
            billing_unknown_count = b.billing_unknown_count + excluded.billing_unknown_count,
            image_count_sum = b.image_count_sum + excluded.image_count_sum,
            input_characters_sum = b.input_characters_sum + excluded.input_characters_sum,
            audio_duration_ms_sum = b.audio_duration_ms_sum + excluded.audio_duration_ms_sum,
            audio_duration_known_count = b.audio_duration_known_count + excluded.audio_duration_known_count,
            tps_excluded_attempt_count = b.tps_excluded_attempt_count + excluded.tps_excluded_attempt_count,
            label = excluded.label,
            last_used_at = GREATEST(b.last_used_at, excluded.last_used_at);
    ELSE
        INSERT INTO stats_usage_buckets AS b (
            scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count,
            failed_request_count, recovered_request_count, recovery_known_request_count,
            upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known,
            output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known,
            cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum,
            reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum,
            first_token_ms_count, successful_attempt_count, successful_output_known_count,
            successful_duration_known_count, successful_output_sum, successful_duration_sum,
            last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count,
            cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos,
            payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos,
            billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count,
            image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count,
            tps_excluded_attempt_count
        )
        SELECT
            scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count,
            failed_request_count, recovered_request_count, recovery_known_request_count,
            upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known,
            output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known,
            cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum,
            reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum,
            first_token_ms_count, successful_attempt_count, successful_output_known_count,
            successful_duration_known_count, successful_output_sum, successful_duration_sum,
            last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count,
            cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos,
            payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos,
            billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count,
            image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count,
            tps_excluded_attempt_count
        FROM inserted
        ON CONFLICT (scope, identity, bucket_start) DO UPDATE SET
            request_count = b.request_count + excluded.request_count,
            terminal_request_count = b.terminal_request_count + excluded.terminal_request_count,
            failed_request_count = b.failed_request_count + excluded.failed_request_count,
            recovered_request_count = b.recovered_request_count + excluded.recovered_request_count,
            recovery_known_request_count = b.recovery_known_request_count + excluded.recovery_known_request_count,
            upstream_request_count = b.upstream_request_count + excluded.upstream_request_count,
            upstream_error_count = b.upstream_error_count + excluded.upstream_error_count,
            input_tokens_sum = b.input_tokens_sum + excluded.input_tokens_sum,
            input_tokens_known = b.input_tokens_known + excluded.input_tokens_known,
            output_tokens_sum = b.output_tokens_sum + excluded.output_tokens_sum,
            output_tokens_known = b.output_tokens_known + excluded.output_tokens_known,
            cache_read_tokens_sum = b.cache_read_tokens_sum + excluded.cache_read_tokens_sum,
            cache_read_tokens_known = b.cache_read_tokens_known + excluded.cache_read_tokens_known,
            cache_write_tokens_sum = b.cache_write_tokens_sum + excluded.cache_write_tokens_sum,
            cache_write_tokens_known = b.cache_write_tokens_known + excluded.cache_write_tokens_known,
            reasoning_tokens_sum = b.reasoning_tokens_sum + excluded.reasoning_tokens_sum,
            reasoning_tokens_known = b.reasoning_tokens_known + excluded.reasoning_tokens_known,
            duration_ms_sum = b.duration_ms_sum + excluded.duration_ms_sum,
            duration_ms_count = b.duration_ms_count + excluded.duration_ms_count,
            first_token_ms_sum = b.first_token_ms_sum + excluded.first_token_ms_sum,
            first_token_ms_count = b.first_token_ms_count + excluded.first_token_ms_count,
            successful_attempt_count = b.successful_attempt_count + excluded.successful_attempt_count,
            successful_output_known_count = b.successful_output_known_count + excluded.successful_output_known_count,
            successful_duration_known_count = b.successful_duration_known_count + excluded.successful_duration_known_count,
            successful_output_sum = b.successful_output_sum + excluded.successful_output_sum,
            successful_duration_sum = b.successful_duration_sum + excluded.successful_duration_sum,
            cost_custom_nanos = b.cost_custom_nanos + excluded.cost_custom_nanos,
            cost_usd_unconverted_nanos = b.cost_usd_unconverted_nanos + excluded.cost_usd_unconverted_nanos,
            cost_known_count = b.cost_known_count + excluded.cost_known_count,
            cost_unknown_count = b.cost_unknown_count + excluded.cost_unknown_count,
            payg_cost_custom_nanos = b.payg_cost_custom_nanos + excluded.payg_cost_custom_nanos,
            payg_cost_usd_unconverted_nanos = b.payg_cost_usd_unconverted_nanos + excluded.payg_cost_usd_unconverted_nanos,
            payg_cost_known_count = b.payg_cost_known_count + excluded.payg_cost_known_count,
            payg_cost_unknown_count = b.payg_cost_unknown_count + excluded.payg_cost_unknown_count,
            billing_custom_nanos = b.billing_custom_nanos + excluded.billing_custom_nanos,
            billing_usd_unconverted_nanos = b.billing_usd_unconverted_nanos + excluded.billing_usd_unconverted_nanos,
            billing_charged_count = b.billing_charged_count + excluded.billing_charged_count,
            billing_unknown_count = b.billing_unknown_count + excluded.billing_unknown_count,
            image_count_sum = b.image_count_sum + excluded.image_count_sum,
            input_characters_sum = b.input_characters_sum + excluded.input_characters_sum,
            audio_duration_ms_sum = b.audio_duration_ms_sum + excluded.audio_duration_ms_sum,
            audio_duration_known_count = b.audio_duration_known_count + excluded.audio_duration_known_count,
            tps_excluded_attempt_count = b.tps_excluded_attempt_count + excluded.tps_excluded_attempt_count,
            label = excluded.label,
            last_used_at = GREATEST(b.last_used_at, excluded.last_used_at)
        -- 全局轮次刚开始时没有计数，若 Run 已推进最近使用时间，不写空版本。
        WHERE b.label <> excluded.label OR b.last_used_at < excluded.last_used_at
           OR excluded.request_count <> 0
           OR excluded.terminal_request_count <> 0
           OR excluded.failed_request_count <> 0
           OR excluded.recovered_request_count <> 0
           OR excluded.recovery_known_request_count <> 0
           OR excluded.upstream_request_count <> 0
           OR excluded.upstream_error_count <> 0
           OR excluded.input_tokens_sum <> 0
           OR excluded.input_tokens_known <> 0
           OR excluded.output_tokens_sum <> 0
           OR excluded.output_tokens_known <> 0
           OR excluded.cache_read_tokens_sum <> 0
           OR excluded.cache_read_tokens_known <> 0
           OR excluded.cache_write_tokens_sum <> 0
           OR excluded.cache_write_tokens_known <> 0
           OR excluded.reasoning_tokens_sum <> 0
           OR excluded.reasoning_tokens_known <> 0
           OR excluded.duration_ms_sum <> 0
           OR excluded.duration_ms_count <> 0
           OR excluded.first_token_ms_sum <> 0
           OR excluded.first_token_ms_count <> 0
           OR excluded.successful_attempt_count <> 0
           OR excluded.successful_output_known_count <> 0
           OR excluded.successful_duration_known_count <> 0
           OR excluded.successful_output_sum <> 0
           OR excluded.successful_duration_sum <> 0
           OR excluded.cost_custom_nanos <> 0
           OR excluded.cost_usd_unconverted_nanos <> 0
           OR excluded.cost_known_count <> 0
           OR excluded.cost_unknown_count <> 0
           OR excluded.payg_cost_custom_nanos <> 0
           OR excluded.payg_cost_usd_unconverted_nanos <> 0
           OR excluded.payg_cost_known_count <> 0
           OR excluded.payg_cost_unknown_count <> 0
           OR excluded.billing_custom_nanos <> 0
           OR excluded.billing_usd_unconverted_nanos <> 0
           OR excluded.billing_charged_count <> 0
           OR excluded.billing_unknown_count <> 0
           OR excluded.image_count_sum <> 0
           OR excluded.input_characters_sum <> 0
           OR excluded.audio_duration_ms_sum <> 0
           OR excluded.audio_duration_known_count <> 0
           OR excluded.tps_excluded_attempt_count <> 0;
    END IF;
    RETURN NULL;
END $$;

CREATE TRIGGER stats_usage_credit_projection AFTER INSERT ON stats_usage_checkpoints
REFERENCING NEW TABLE AS inserted FOR EACH STATEMENT EXECUTE FUNCTION stats_usage_credit_projection();
