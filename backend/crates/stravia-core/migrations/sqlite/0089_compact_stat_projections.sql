-- 先按来源键定位事实，再展开统计维度。避免每个维度重新关联轮次和尝试，
-- 仍由现有 checkpoint 差额触发器维护长期汇总，不重写历史、价格或计费。
DROP VIEW stats_usage_turn_source;
DROP VIEW stats_usage_attempt_source;
DROP VIEW stats_usage_run_source;
DROP VIEW stats_model_breakdown_attempt_source;

CREATE VIEW stats_usage_turn_source AS
WITH dimensions(kind) AS (VALUES ('global'), ('model'), ('api_key'), ('project_key'), ('project'))
SELECT
    'turn' AS source_kind,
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
    COALESCE(t.finished_at - t.started_at, 0) AS duration_ms_sum,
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
    'attempt' AS source_kind,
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
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND (a.cache_read_tokens IS NOT NULL OR a.effective_purpose <> 'inference') THEN CASE WHEN a.input_tokens > COALESCE(a.cache_read_tokens, 0) THEN a.input_tokens - COALESCE(a.cache_read_tokens, 0) ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND (a.cache_read_tokens IS NOT NULL OR a.effective_purpose <> 'inference') THEN 1 ELSE 0 END AS input_tokens_known,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN a.reasoning_tokens ELSE 0 END AS reasoning_tokens_sum,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN 1 ELSE 0 END AS reasoning_tokens_known,
    CASE WHEN d.kind IN ('provider','worker') THEN COALESCE(a.duration_ms, 0) ELSE 0 END AS duration_ms_sum,
    CASE WHEN d.kind IN ('provider','worker') AND a.duration_ms IS NOT NULL THEN 1 ELSE 0 END AS duration_ms_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.first_token_ms, 0) ELSE 0 END AS first_token_ms_sum,
    CASE WHEN a.status='completed' AND a.first_token_ms IS NOT NULL THEN 1 ELSE 0 END AS first_token_ms_count,
    CASE WHEN a.status='completed' THEN 1 ELSE 0 END AS successful_attempt_count,
    CASE WHEN a.status='completed' AND a.effective_purpose = 'inference' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS successful_output_known_count,
    CASE WHEN a.status='completed' AND a.effective_purpose = 'inference' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN 1 ELSE 0 END AS successful_duration_known_count,
    CASE WHEN a.status='completed' AND a.effective_purpose = 'inference' THEN COALESCE(a.output_tokens, 0) ELSE 0 END AS successful_output_sum,
    CASE WHEN a.status='completed' AND a.effective_purpose = 'inference' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN a.duration_ms ELSE 0 END AS successful_duration_sum,
    a.started_at AS last_used_at,
    CASE WHEN a.cost_custom_nanos IS NOT NULL THEN a.cost_custom_nanos ELSE 0 END AS cost_custom_nanos,
    CASE WHEN a.cost_custom_nanos IS NULL THEN COALESCE(a.cost_usd_nanos, 0) ELSE 0 END AS cost_usd_unconverted_nanos,
    CASE WHEN a.cost_usd_nanos IS NOT NULL THEN 1 ELSE 0 END AS cost_known_count,
    CASE WHEN a.status <> 'running' AND a.cost_basis IS NOT NULL AND a.cost_usd_nanos IS NULL THEN 1 ELSE 0 END AS cost_unknown_count,
    CASE WHEN a.cost_basis='usage' AND a.cost_custom_nanos IS NOT NULL THEN a.cost_custom_nanos ELSE 0 END AS payg_cost_custom_nanos,
    CASE WHEN a.cost_basis='usage' AND a.cost_custom_nanos IS NULL THEN COALESCE(a.cost_usd_nanos, 0) ELSE 0 END AS payg_cost_usd_unconverted_nanos,
    CASE WHEN a.cost_basis='usage' AND a.cost_usd_nanos IS NOT NULL THEN 1 ELSE 0 END AS payg_cost_known_count,
    CASE WHEN a.status <> 'running' AND a.cost_basis='usage' AND a.cost_usd_nanos IS NULL THEN 1 ELSE 0 END AS payg_cost_unknown_count,
    CASE WHEN a.billing_state='charged' AND a.billing_custom_nanos IS NOT NULL THEN a.billing_custom_nanos ELSE 0 END AS billing_custom_nanos,
    CASE WHEN a.billing_state='charged' AND a.billing_custom_nanos IS NULL THEN COALESCE(a.billing_usd_nanos, 0) ELSE 0 END AS billing_usd_unconverted_nanos,
    CASE WHEN a.billing_state='charged' THEN 1 ELSE 0 END AS billing_charged_count,
    CASE WHEN a.billing_state='unknown' THEN 1 ELSE 0 END AS billing_unknown_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.image_count, 0) ELSE 0 END AS image_count_sum,
    CASE WHEN a.status='completed' THEN COALESCE(a.input_characters, 0) ELSE 0 END AS input_characters_sum,
    CASE WHEN a.status='completed' THEN COALESCE(a.audio_duration_ms, 0) ELSE 0 END AS audio_duration_ms_sum,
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
    CASE d.kind WHEN 'global' THEN '' WHEN 'api_key' THEN r.api_key_id ELSE r.project_id END AS identity,
    (r.started_at / 900000) * 900000 AS bucket_start,
    CASE d.kind WHEN 'api_key' THEN r.api_key_id WHEN 'project' THEN r.project_id END AS entity_id,
    CASE d.kind WHEN 'global' THEN '' WHEN 'api_key' THEN COALESCE(NULLIF(r.api_key_name, ''), r.api_key_id)
        ELSE COALESCE(NULLIF(r.project_name, ''), (SELECT p.name FROM projects p WHERE p.id = r.project_id), r.project_id) END AS label,
    CASE WHEN d.kind = 'global' THEN 1 ELSE 0 END AS request_count,
    r.terminal_request_count AS terminal_request_count,
    CASE WHEN r.status = 'failed' THEN r.terminal_request_count ELSE 0 END AS failed_request_count,
    r.recovered_request_count,
    r.recovery_known_request_count,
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
FROM (
    SELECT r.id, r.started_at, i.api_key_id, i.api_key_name, i.project_id, i.project_name,
        -- 未结束时两项恢复指标必为零，不展开恢复证据子查询。
        CASE WHEN r.finished_at IS NULL THEN 0 ELSE recovery.recovered_request_count END AS recovered_request_count,
        CASE WHEN r.finished_at IS NULL THEN 0 ELSE recovery.recovery_known_request_count END AS recovery_known_request_count,
        r.status,
        -- 两项 IN 可直接比较，避免 SQLite 为每次触发建立临时集合。
        CASE WHEN r.finished_at IS NOT NULL AND r.rejected_before_target = 0
            AND (r.status IN ('completed', 'failed') OR r.status IN ('waiting_client', 'superseded'))
            AND (r.failure_json IS NOT NULL OR r.terminal_reason IS NULL OR (
                r.terminal_reason NOT IN ('cancelled', 'client_disconnected')
                AND r.terminal_reason NOT IN ('websocket_delivery_dropped', 'request_aborted')
            )) THEN 1 ELSE 0 END AS terminal_request_count
    FROM inference_run_observations r
    JOIN stats_usage_run_recovery_source recovery ON recovery.run_id = r.id
    LEFT JOIN interaction_observations i ON i.id = r.interaction_id
    -- r.id 唯一；在展开维度前固定恢复证据，同时允许来源键下推。
    GROUP BY r.id
) r
CROSS JOIN dimensions d
WHERE d.kind = 'global' OR (r.terminal_request_count = 1 AND (
    (d.kind = 'api_key' AND r.api_key_id <> '') OR (d.kind = 'project' AND r.project_id <> '')
))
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
    CASE WHEN m.kind = 'route' AND f.kind <> 'backend' THEN 0 ELSE 1 END AS request_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS input_tokens_known,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known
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

-- Run 与 Turn 仅修订各自拥有的列。尝试的金额、用量与模型明细仍按原差额结转。
DROP TRIGGER stats_usage_run_insert;
CREATE TRIGGER stats_usage_run_insert
AFTER INSERT ON inference_run_observations
BEGIN
    INSERT INTO stats_usage_checkpoints (
        source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
        terminal_request_count, failed_request_count, recovered_request_count,
        recovery_known_request_count, last_used_at
    )
    SELECT
        source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
        terminal_request_count, failed_request_count, recovered_request_count,
        recovery_known_request_count, last_used_at
    FROM stats_usage_run_source
    WHERE source_id = NEW.id
    ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
        (
            entity_id, label, request_count, terminal_request_count, failed_request_count,
            recovered_request_count, recovery_known_request_count, last_used_at
        ) = (
            excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
            excluded.failed_request_count, excluded.recovered_request_count,
            excluded.recovery_known_request_count, excluded.last_used_at
        )
    WHERE (
        stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label,
        stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count,
        stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count,
        stats_usage_checkpoints.recovery_known_request_count, stats_usage_checkpoints.last_used_at
    ) IS NOT (
        excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
        excluded.failed_request_count, excluded.recovered_request_count,
        excluded.recovery_known_request_count, excluded.last_used_at
    );
END;

DROP TRIGGER stats_usage_run_update;
CREATE TRIGGER stats_usage_run_update
AFTER UPDATE OF id, started_at, status, finished_at, failure_json, terminal_reason, rejected_before_target ON inference_run_observations
WHEN OLD.id IS NOT NEW.id
    OR OLD.started_at IS NOT NEW.started_at
    OR OLD.status IS NOT NEW.status
    OR OLD.finished_at IS NOT NEW.finished_at
    OR OLD.failure_json IS NOT NEW.failure_json
    OR OLD.terminal_reason IS NOT NEW.terminal_reason
    OR OLD.rejected_before_target IS NOT NEW.rejected_before_target
BEGIN
    DELETE FROM stats_usage_checkpoints
    WHERE source_kind = 'run' AND source_id = NEW.id
      -- 全局和后端键只取决于时间桶和尝试归属。常规收尾不必为删除再算一次恢复证据。
      AND CASE
          WHEN bucket_start <> (NEW.started_at / 900000) * 900000 THEN 1
          WHEN scope = 'global' THEN identity <> ''
          WHEN scope IN ('provider', 'worker') THEN (scope, identity) NOT IN (
              SELECT backend_kind, COALESCE(provider_id, worker_id)
              FROM target_attempt_observations WHERE run_id = NEW.id
          )
          ELSE (scope, identity, bucket_start) NOT IN (
              SELECT scope, identity, bucket_start FROM stats_usage_run_source WHERE source_id = NEW.id
          )
      END;
    INSERT INTO stats_usage_checkpoints (
        source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
        terminal_request_count, failed_request_count, recovered_request_count,
        recovery_known_request_count, last_used_at
    )
    SELECT
        source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
        terminal_request_count, failed_request_count, recovered_request_count,
        recovery_known_request_count, last_used_at
    FROM stats_usage_run_source
    WHERE source_id = NEW.id
    ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
        (
            entity_id, label, request_count, terminal_request_count, failed_request_count,
            recovered_request_count, recovery_known_request_count, last_used_at
        ) = (
            excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
            excluded.failed_request_count, excluded.recovered_request_count,
            excluded.recovery_known_request_count, excluded.last_used_at
        )
    WHERE (
        stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label,
        stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count,
        stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count,
        stats_usage_checkpoints.recovery_known_request_count, stats_usage_checkpoints.last_used_at
    ) IS NOT (
        excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
        excluded.failed_request_count, excluded.recovered_request_count,
        excluded.recovery_known_request_count, excluded.last_used_at
    );
END;

DROP TRIGGER stats_usage_turn_insert;
CREATE TRIGGER stats_usage_turn_insert
AFTER INSERT ON model_turn_observations
BEGIN
    INSERT INTO stats_usage_checkpoints (
        source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
        duration_ms_sum, duration_ms_count, last_used_at
    )
    SELECT
        source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
        duration_ms_sum, duration_ms_count, last_used_at
    FROM stats_usage_turn_source
    WHERE source_id = NEW.id
    ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
        (
            entity_id, label, request_count, duration_ms_sum, duration_ms_count, last_used_at
        ) = (
            excluded.entity_id, excluded.label, excluded.request_count, excluded.duration_ms_sum,
            excluded.duration_ms_count, excluded.last_used_at
        )
    WHERE (
        stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label,
        stats_usage_checkpoints.request_count, stats_usage_checkpoints.duration_ms_sum,
        stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.last_used_at
    ) IS NOT (
        excluded.entity_id, excluded.label, excluded.request_count, excluded.duration_ms_sum,
        excluded.duration_ms_count, excluded.last_used_at
    );
END;

DROP TRIGGER stats_usage_turn_update;
CREATE TRIGGER stats_usage_turn_update
AFTER UPDATE OF id, route_id, route_purpose, model_display_name, api_key_id, api_key_name, project_id, project_name, started_at, finished_at ON model_turn_observations
WHEN OLD.id IS NOT NEW.id
    OR OLD.route_id IS NOT NEW.route_id
    OR OLD.route_purpose IS NOT NEW.route_purpose
    OR OLD.model_display_name IS NOT NEW.model_display_name
    OR OLD.api_key_id IS NOT NEW.api_key_id
    OR OLD.api_key_name IS NOT NEW.api_key_name
    OR OLD.project_id IS NOT NEW.project_id
    OR OLD.project_name IS NOT NEW.project_name
    OR OLD.started_at IS NOT NEW.started_at
    OR OLD.finished_at IS NOT NEW.finished_at
BEGIN
    DELETE FROM stats_usage_checkpoints
    WHERE source_kind = 'turn' AND source_id = NEW.id
      AND (OLD.id, OLD.route_id, OLD.api_key_id, OLD.project_id, OLD.started_at)
          IS NOT (NEW.id, NEW.route_id, NEW.api_key_id, NEW.project_id, NEW.started_at)
      AND (scope, identity, bucket_start) NOT IN (
          SELECT scope, identity, bucket_start FROM stats_usage_turn_source WHERE source_id = NEW.id
      );
    INSERT INTO stats_usage_checkpoints (
        source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
        duration_ms_sum, duration_ms_count, last_used_at
    )
    SELECT
        source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
        duration_ms_sum, duration_ms_count, last_used_at
    FROM stats_usage_turn_source
    WHERE source_id = NEW.id
    ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
        (
            entity_id, label, request_count, duration_ms_sum, duration_ms_count, last_used_at
        ) = (
            excluded.entity_id, excluded.label, excluded.request_count, excluded.duration_ms_sum,
            excluded.duration_ms_count, excluded.last_used_at
        )
    WHERE (
        stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label,
        stats_usage_checkpoints.request_count, stats_usage_checkpoints.duration_ms_sum,
        stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.last_used_at
    ) IS NOT (
        excluded.entity_id, excluded.label, excluded.request_count, excluded.duration_ms_sum,
        excluded.duration_ms_count, excluded.last_used_at
    );
    INSERT INTO stats_usage_checkpoints (source_kind, source_id, scope, identity, bucket_start, entity_id,
            label, request_count, terminal_request_count, failed_request_count, recovered_request_count,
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
            audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count)
    SELECT source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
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
    WHERE (OLD.route_id IS NOT NEW.route_id OR OLD.route_purpose IS NOT NEW.route_purpose) AND source_id IN (SELECT a2.id FROM target_attempt_observations a2 WHERE a2.model_turn_id = NEW.id)
    ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
        (entity_id, label, request_count, terminal_request_count, failed_request_count,
            recovered_request_count, recovery_known_request_count, upstream_request_count,
            upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum,
            output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum,
            cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum,
            duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count,
            successful_output_known_count, successful_duration_known_count, successful_output_sum,
            successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos,
            cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos,
            payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos,
            billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum,
            input_characters_sum, audio_duration_ms_sum, audio_duration_known_count,
            tps_excluded_attempt_count) = (excluded.entity_id, excluded.label, excluded.request_count,
            excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count,
            excluded.recovery_known_request_count, excluded.upstream_request_count,
            excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known,
            excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum,
            excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
            excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known,
            excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum,
            excluded.first_token_ms_count, excluded.successful_attempt_count,
            excluded.successful_output_known_count, excluded.successful_duration_known_count,
            excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at,
            excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count,
            excluded.cost_unknown_count, excluded.payg_cost_custom_nanos,
            excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count,
            excluded.payg_cost_unknown_count, excluded.billing_custom_nanos,
            excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count,
            excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum,
            excluded.audio_duration_ms_sum, excluded.audio_duration_known_count,
            excluded.tps_excluded_attempt_count)
    WHERE (stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label,
            stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count,
            stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count,
            stats_usage_checkpoints.recovery_known_request_count,
            stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count,
            stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known,
            stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known,
            stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known,
            stats_usage_checkpoints.cache_write_tokens_sum, stats_usage_checkpoints.cache_write_tokens_known,
            stats_usage_checkpoints.reasoning_tokens_sum, stats_usage_checkpoints.reasoning_tokens_known,
            stats_usage_checkpoints.duration_ms_sum, stats_usage_checkpoints.duration_ms_count,
            stats_usage_checkpoints.first_token_ms_sum, stats_usage_checkpoints.first_token_ms_count,
            stats_usage_checkpoints.successful_attempt_count,
            stats_usage_checkpoints.successful_output_known_count,
            stats_usage_checkpoints.successful_duration_known_count,
            stats_usage_checkpoints.successful_output_sum, stats_usage_checkpoints.successful_duration_sum,
            stats_usage_checkpoints.last_used_at, stats_usage_checkpoints.cost_custom_nanos,
            stats_usage_checkpoints.cost_usd_unconverted_nanos, stats_usage_checkpoints.cost_known_count,
            stats_usage_checkpoints.cost_unknown_count, stats_usage_checkpoints.payg_cost_custom_nanos,
            stats_usage_checkpoints.payg_cost_usd_unconverted_nanos,
            stats_usage_checkpoints.payg_cost_known_count, stats_usage_checkpoints.payg_cost_unknown_count,
            stats_usage_checkpoints.billing_custom_nanos,
            stats_usage_checkpoints.billing_usd_unconverted_nanos,
            stats_usage_checkpoints.billing_charged_count, stats_usage_checkpoints.billing_unknown_count,
            stats_usage_checkpoints.image_count_sum, stats_usage_checkpoints.input_characters_sum,
            stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count,
            stats_usage_checkpoints.tps_excluded_attempt_count) IS NOT (excluded.entity_id, excluded.label,
            excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count,
            excluded.recovered_request_count, excluded.recovery_known_request_count,
            excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum,
            excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known,
            excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
            excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known,
            excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum,
            excluded.first_token_ms_count, excluded.successful_attempt_count,
            excluded.successful_output_known_count, excluded.successful_duration_known_count,
            excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at,
            excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count,
            excluded.cost_unknown_count, excluded.payg_cost_custom_nanos,
            excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count,
            excluded.payg_cost_unknown_count, excluded.billing_custom_nanos,
            excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count,
            excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum,
            excluded.audio_duration_ms_sum, excluded.audio_duration_known_count,
            excluded.tps_excluded_attempt_count);
END;

DROP TRIGGER stats_usage_attempt_update;
CREATE TRIGGER stats_usage_attempt_update
AFTER UPDATE OF id, model_turn_id, run_id, project_id, backend_kind, provider_id, provider_name, worker_id, worker_name, engine_id, route_purpose, status, error_source, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, first_token_ms, duration_ms, image_count, input_characters, audio_duration_ms, cost_basis, cost_usd_nanos, cost_custom_nanos, billing_state, billing_usd_nanos, billing_custom_nanos ON target_attempt_observations
WHEN OLD.id IS NOT NEW.id
    OR OLD.model_turn_id IS NOT NEW.model_turn_id
    OR OLD.run_id IS NOT NEW.run_id
    OR OLD.project_id IS NOT NEW.project_id
    OR OLD.backend_kind IS NOT NEW.backend_kind
    OR OLD.provider_id IS NOT NEW.provider_id
    OR OLD.provider_name IS NOT NEW.provider_name
    OR OLD.worker_id IS NOT NEW.worker_id
    OR OLD.worker_name IS NOT NEW.worker_name
    OR OLD.engine_id IS NOT NEW.engine_id
    OR OLD.route_purpose IS NOT NEW.route_purpose
    OR OLD.status IS NOT NEW.status
    OR OLD.error_source IS NOT NEW.error_source
    OR OLD.input_tokens IS NOT NEW.input_tokens
    OR OLD.output_tokens IS NOT NEW.output_tokens
    OR OLD.cache_read_tokens IS NOT NEW.cache_read_tokens
    OR OLD.cache_write_tokens IS NOT NEW.cache_write_tokens
    OR OLD.reasoning_tokens IS NOT NEW.reasoning_tokens
    OR OLD.first_token_ms IS NOT NEW.first_token_ms
    OR OLD.duration_ms IS NOT NEW.duration_ms
    OR OLD.image_count IS NOT NEW.image_count
    OR OLD.input_characters IS NOT NEW.input_characters
    OR OLD.audio_duration_ms IS NOT NEW.audio_duration_ms
    OR OLD.cost_basis IS NOT NEW.cost_basis
    OR OLD.cost_usd_nanos IS NOT NEW.cost_usd_nanos
    OR OLD.cost_custom_nanos IS NOT NEW.cost_custom_nanos
    OR OLD.billing_state IS NOT NEW.billing_state
    OR OLD.billing_usd_nanos IS NOT NEW.billing_usd_nanos
    OR OLD.billing_custom_nanos IS NOT NEW.billing_custom_nanos
BEGIN
    DELETE FROM stats_usage_checkpoints
    WHERE source_kind = 'attempt' AND source_id = NEW.id
      AND (scope, identity, bucket_start) NOT IN (
        SELECT s.scope, s.identity, s.bucket_start FROM stats_usage_attempt_source AS s WHERE s.source_id = NEW.id
      );
    INSERT INTO stats_usage_checkpoints (source_kind, source_id, scope, identity, bucket_start, entity_id,
            label, request_count, terminal_request_count, failed_request_count, recovered_request_count,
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
            audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count)
    SELECT source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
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
    WHERE source_id = NEW.id
    ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
        (entity_id, label, request_count, terminal_request_count, failed_request_count,
            recovered_request_count, recovery_known_request_count, upstream_request_count,
            upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum,
            output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum,
            cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum,
            duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count,
            successful_output_known_count, successful_duration_known_count, successful_output_sum,
            successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos,
            cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos,
            payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos,
            billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum,
            input_characters_sum, audio_duration_ms_sum, audio_duration_known_count,
            tps_excluded_attempt_count) = (excluded.entity_id, excluded.label, excluded.request_count,
            excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count,
            excluded.recovery_known_request_count, excluded.upstream_request_count,
            excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known,
            excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum,
            excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
            excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known,
            excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum,
            excluded.first_token_ms_count, excluded.successful_attempt_count,
            excluded.successful_output_known_count, excluded.successful_duration_known_count,
            excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at,
            excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count,
            excluded.cost_unknown_count, excluded.payg_cost_custom_nanos,
            excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count,
            excluded.payg_cost_unknown_count, excluded.billing_custom_nanos,
            excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count,
            excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum,
            excluded.audio_duration_ms_sum, excluded.audio_duration_known_count,
            excluded.tps_excluded_attempt_count)
    WHERE (stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label,
            stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count,
            stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count,
            stats_usage_checkpoints.recovery_known_request_count,
            stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count,
            stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known,
            stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known,
            stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known,
            stats_usage_checkpoints.cache_write_tokens_sum, stats_usage_checkpoints.cache_write_tokens_known,
            stats_usage_checkpoints.reasoning_tokens_sum, stats_usage_checkpoints.reasoning_tokens_known,
            stats_usage_checkpoints.duration_ms_sum, stats_usage_checkpoints.duration_ms_count,
            stats_usage_checkpoints.first_token_ms_sum, stats_usage_checkpoints.first_token_ms_count,
            stats_usage_checkpoints.successful_attempt_count,
            stats_usage_checkpoints.successful_output_known_count,
            stats_usage_checkpoints.successful_duration_known_count,
            stats_usage_checkpoints.successful_output_sum, stats_usage_checkpoints.successful_duration_sum,
            stats_usage_checkpoints.last_used_at, stats_usage_checkpoints.cost_custom_nanos,
            stats_usage_checkpoints.cost_usd_unconverted_nanos, stats_usage_checkpoints.cost_known_count,
            stats_usage_checkpoints.cost_unknown_count, stats_usage_checkpoints.payg_cost_custom_nanos,
            stats_usage_checkpoints.payg_cost_usd_unconverted_nanos,
            stats_usage_checkpoints.payg_cost_known_count, stats_usage_checkpoints.payg_cost_unknown_count,
            stats_usage_checkpoints.billing_custom_nanos,
            stats_usage_checkpoints.billing_usd_unconverted_nanos,
            stats_usage_checkpoints.billing_charged_count, stats_usage_checkpoints.billing_unknown_count,
            stats_usage_checkpoints.image_count_sum, stats_usage_checkpoints.input_characters_sum,
            stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count,
            stats_usage_checkpoints.tps_excluded_attempt_count) IS NOT (excluded.entity_id, excluded.label,
            excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count,
            excluded.recovered_request_count, excluded.recovery_known_request_count,
            excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum,
            excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known,
            excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
            excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known,
            excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum,
            excluded.first_token_ms_count, excluded.successful_attempt_count,
            excluded.successful_output_known_count, excluded.successful_duration_known_count,
            excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at,
            excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count,
            excluded.cost_unknown_count, excluded.payg_cost_custom_nanos,
            excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count,
            excluded.payg_cost_unknown_count, excluded.billing_custom_nanos,
            excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count,
            excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum,
            excluded.audio_duration_ms_sum, excluded.audio_duration_known_count,
            excluded.tps_excluded_attempt_count);
    -- 未收尾且后端未变时，只要全局和此后端两条 Run 贡献完整，就没有待核对的
    -- 恢复证据、去重或名称。多后端、已清理的兄弟尝试、迟到修订仍按 Run 核对。
    DELETE FROM stats_usage_checkpoints
    WHERE source_kind = 'run' AND source_id = NEW.run_id
      AND (
        (OLD.run_id, OLD.backend_kind, OLD.provider_id, OLD.provider_name, OLD.worker_id, OLD.worker_name)
            IS NOT (NEW.run_id, NEW.backend_kind, NEW.provider_id, NEW.provider_name, NEW.worker_id, NEW.worker_name)
        OR EXISTS (SELECT 1 FROM inference_run_observations WHERE id = NEW.run_id AND finished_at IS NOT NULL)
        OR NOT EXISTS (
            SELECT 1 FROM stats_usage_checkpoints
            WHERE source_kind = 'run' AND source_id = NEW.run_id
            GROUP BY source_id
            HAVING COUNT(*) = 2 AND SUM(scope = 'global') = 1
               AND SUM((scope, identity, label) IS (NEW.backend_kind, COALESCE(NEW.provider_id, NEW.worker_id),
                   COALESCE(NULLIF(COALESCE(NEW.provider_name, NEW.worker_name), ''), NEW.provider_id, NEW.worker_id))) = 1
        )
    )
      AND (scope, identity, bucket_start) NOT IN (
          SELECT scope, identity, bucket_start FROM stats_usage_run_source WHERE source_id = NEW.run_id
      );
    INSERT INTO stats_usage_checkpoints (
        source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
        terminal_request_count, failed_request_count, recovered_request_count,
        recovery_known_request_count, last_used_at
    )
    SELECT
        source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
        terminal_request_count, failed_request_count, recovered_request_count,
        recovery_known_request_count, last_used_at
    FROM stats_usage_run_source
    WHERE source_id = NEW.run_id AND (
        (OLD.run_id, OLD.backend_kind, OLD.provider_id, OLD.provider_name, OLD.worker_id, OLD.worker_name)
            IS NOT (NEW.run_id, NEW.backend_kind, NEW.provider_id, NEW.provider_name, NEW.worker_id, NEW.worker_name)
        OR EXISTS (SELECT 1 FROM inference_run_observations WHERE id = NEW.run_id AND finished_at IS NOT NULL)
        OR NOT EXISTS (
            SELECT 1 FROM stats_usage_checkpoints
            WHERE source_kind = 'run' AND source_id = NEW.run_id
            GROUP BY source_id
            HAVING COUNT(*) = 2 AND SUM(scope = 'global') = 1
               AND SUM((scope, identity, label) IS (NEW.backend_kind, COALESCE(NEW.provider_id, NEW.worker_id),
                   COALESCE(NULLIF(COALESCE(NEW.provider_name, NEW.worker_name), ''), NEW.provider_id, NEW.worker_id))) = 1
        )
    )
    ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
        (
            entity_id, label, request_count, terminal_request_count, failed_request_count,
            recovered_request_count, recovery_known_request_count, last_used_at
        ) = (
            excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
            excluded.failed_request_count, excluded.recovered_request_count,
            excluded.recovery_known_request_count, excluded.last_used_at
        )
    WHERE (
        stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label,
        stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count,
        stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count,
        stats_usage_checkpoints.recovery_known_request_count, stats_usage_checkpoints.last_used_at
    ) IS NOT (
        excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
        excluded.failed_request_count, excluded.recovered_request_count,
        excluded.recovery_known_request_count, excluded.last_used_at
    );
END;
