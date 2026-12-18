-- OAuth 身份只在经过认证的根交互落快照，子轮次与尝试沿用它；不从私有数据引用反推执行主体。
-- 历史 Key 归属、用量桶、检查点及重置后的余额均保留。不重放账单，不扫描历史观测。
ALTER TABLE interaction_observations ADD COLUMN cli_user_id TEXT;

CREATE OR REPLACE FUNCTION user_spend_credit() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE' AND OLD.billing_state = 'charged' THEN
        RETURN NEW;
    END IF;
    INSERT INTO user_spend(user_id, spent_custom_nanos, spent_usd_unconverted_nanos)
    SELECT COALESCE(i.cli_user_id, o.owner_user_id), COALESCE(NEW.billing_custom_nanos, 0),
        CASE WHEN NEW.billing_custom_nanos IS NULL THEN COALESCE(NEW.billing_usd_nanos, 0) ELSE 0 END
    FROM model_turn_observations t
    LEFT JOIN interaction_observations i ON i.id = t.interaction_id
    LEFT JOIN personal_key_owners o ON o.api_key_id = t.api_key_id
    WHERE t.id = NEW.model_turn_id AND COALESCE(i.cli_user_id, o.owner_user_id) IS NOT NULL
    ON CONFLICT(user_id) DO UPDATE SET
        spent_custom_nanos = user_spend.spent_custom_nanos + excluded.spent_custom_nanos,
        spent_usd_unconverted_nanos = user_spend.spent_usd_unconverted_nanos + excluded.spent_usd_unconverted_nanos;
    RETURN NEW;
END $$;

-- 复用原有统计投影和差额更新。CLI 按根调用计请求（含无模型的网页请求），按真实尝试累计费用。
DROP VIEW stats_usage_turn_source;
DROP VIEW stats_usage_attempt_source;
DROP VIEW stats_usage_run_source;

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
LEFT JOIN interaction_observations i ON i.id = t.interaction_id
CROSS JOIN dimensions d
WHERE (d.kind NOT IN ('project', 'project_key') OR t.project_id <> '')
  AND (i.cli_user_id IS NULL OR d.kind NOT IN ('api_key','project_key','project'));

CREATE VIEW stats_usage_attempt_source AS
WITH dimensions(kind) AS (VALUES ('global'), ('model'), ('api_key'), ('project_key'), ('project'), ('provider'), ('worker'))
SELECT
    'attempt'::text AS source_kind,
    a.id AS source_id,
    CASE d.kind WHEN 'api_key' THEN CASE WHEN a.cli_user_id IS NULL THEN 'api_key' ELSE 'cli' END
        WHEN 'project_key' THEN (CASE WHEN a.cli_user_id IS NULL THEN 'project_api_key:' ELSE 'project_cli:' END) || a.project_id
        ELSE d.kind END AS scope,
    CASE d.kind WHEN 'global' THEN '' WHEN 'model' THEN a.route_id
        WHEN 'project' THEN a.project_id
        WHEN 'provider' THEN a.provider_id WHEN 'worker' THEN a.worker_id
        ELSE COALESCE(a.cli_user_id, a.api_key_id, '') END AS identity,
    (a.started_at / 900000) * 900000 AS bucket_start,
    CASE d.kind WHEN 'global' THEN NULL WHEN 'model' THEN NULLIF(a.route_id, '')
        WHEN 'project' THEN a.project_id
        WHEN 'provider' THEN NULLIF(a.provider_id, '') WHEN 'worker' THEN NULLIF(a.worker_id, '')
        ELSE COALESCE(a.cli_user_id, a.api_key_id) END AS entity_id,
    CASE d.kind WHEN 'global' THEN '' WHEN 'model' THEN COALESCE(NULLIF(a.model_display_name, ''), a.route_id)
        WHEN 'project' THEN COALESCE(NULLIF(a.project_name, ''),
            (SELECT p.name FROM projects p WHERE p.id = a.project_id), a.project_id)
        WHEN 'provider' THEN COALESCE(NULLIF(a.provider_name, ''), a.provider_id)
        WHEN 'worker' THEN COALESCE(NULLIF(a.worker_name, ''), a.worker_id)
        ELSE COALESCE(a.cli_user_id, NULLIF(a.api_key_name, ''), a.api_key_id, 'Unknown API Key') END AS label,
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
        i.cli_user_id, mt.project_name, mt.api_key_id, mt.api_key_name, mt.route_id, mt.started_at, mt.model_display_name,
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
    LEFT JOIN interaction_observations i ON i.id = mt.interaction_id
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
WITH dimensions(kind) AS (VALUES ('global'), ('api_key'), ('project'), ('cli'), ('project_cli'))
SELECT
    'run' AS source_kind,
    r.id AS source_id,
    CASE WHEN d.kind = 'project_cli' THEN 'project_cli:' || i.project_id ELSE d.kind END AS scope,
    CASE d.kind WHEN 'global' THEN '' WHEN 'api_key' THEN i.api_key_id WHEN 'project' THEN i.project_id ELSE i.cli_user_id END AS identity,
    (r.started_at / 900000) * 900000 AS bucket_start,
    CASE d.kind WHEN 'api_key' THEN i.api_key_id WHEN 'project' THEN i.project_id ELSE i.cli_user_id END AS entity_id,
    CASE d.kind WHEN 'global' THEN '' WHEN 'api_key' THEN COALESCE(NULLIF(i.api_key_name, ''), i.api_key_id)
        WHEN 'cli' THEN i.cli_user_id WHEN 'project_cli' THEN i.cli_user_id
        ELSE COALESCE(NULLIF(i.project_name, ''), (SELECT p.name FROM projects p WHERE p.id = i.project_id), i.project_id) END AS label,
    CASE WHEN d.kind = 'global' OR i.cli_user_id IS NOT NULL THEN 1 ELSE 0 END AS request_count,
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
WHERE d.kind = 'global' OR (i.cli_user_id IS NOT NULL AND d.kind IN ('cli','project_cli','project')) OR (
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
