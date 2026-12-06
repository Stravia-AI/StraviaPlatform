-- Ticket 07: freeze route_purpose on turn/attempt observations, guard avg_output_tps
-- denominator & non-inference net-input tokens, and track tps_excluded_attempt_count.

ALTER TABLE model_turn_observations ADD COLUMN route_purpose TEXT
    CHECK (route_purpose IS NULL OR route_purpose IN ('inference', 'image_generation', 'web_search', 'audio_speech', 'audio_transcription'));

ALTER TABLE target_attempt_observations ADD COLUMN route_purpose TEXT
    CHECK (route_purpose IS NULL OR route_purpose IN ('inference', 'image_generation', 'web_search', 'audio_speech', 'audio_transcription'));

ALTER TABLE stats_usage_buckets
    ADD COLUMN tps_excluded_attempt_count INTEGER NOT NULL DEFAULT 0
    CHECK (tps_excluded_attempt_count >= 0);

ALTER TABLE stats_usage_checkpoints
    ADD COLUMN tps_excluded_attempt_count INTEGER NOT NULL DEFAULT 0
    CHECK (tps_excluded_attempt_count >= 0);

DROP VIEW IF EXISTS stats_usage_turn_source;
DROP VIEW IF EXISTS stats_usage_attempt_source;
DROP VIEW IF EXISTS stats_usage_run_source;
DROP VIEW IF EXISTS stats_usage_rejection_source;

DROP TRIGGER IF EXISTS stats_usage_credit;
DROP TRIGGER IF EXISTS stats_usage_debit;
DROP TRIGGER IF EXISTS stats_usage_delta;
DROP TRIGGER IF EXISTS stats_usage_turn_insert;
DROP TRIGGER IF EXISTS stats_usage_turn_update;
DROP TRIGGER IF EXISTS stats_usage_turn_reclaim;
DROP TRIGGER IF EXISTS stats_usage_attempt_insert;
DROP TRIGGER IF EXISTS stats_usage_attempt_update;
DROP TRIGGER IF EXISTS stats_usage_attempt_reclaim;
DROP TRIGGER IF EXISTS stats_usage_run_insert;
DROP TRIGGER IF EXISTS stats_usage_run_update;
DROP TRIGGER IF EXISTS stats_usage_run_reclaim;
DROP TRIGGER IF EXISTS stats_usage_rejection_insert;
DROP TRIGGER IF EXISTS stats_usage_rejection_update;
DROP TRIGGER IF EXISTS stats_usage_rejection_reclaim;

CREATE VIEW stats_usage_turn_source AS
SELECT
    'turn' AS source_kind,
    t.id AS source_id,
    'global' AS scope,
    '' AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    NULL AS entity_id,
    '' AS label,
    0 AS request_count,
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
UNION ALL
SELECT
    'turn' AS source_kind,
    t.id AS source_id,
    'model' AS scope,
    t.route_id AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    NULLIF(t.route_id, '') AS entity_id,
    COALESCE(NULLIF(t.model_display_name, ''), t.route_id) AS label,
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
UNION ALL
SELECT
    'turn' AS source_kind,
    t.id AS source_id,
    'api_key' AS scope,
    COALESCE(t.api_key_id, '') AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    t.api_key_id AS entity_id,
    COALESCE(NULLIF(t.api_key_name, ''), t.api_key_id, 'Unknown API Key') AS label,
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
FROM model_turn_observations t;

CREATE VIEW stats_usage_attempt_source AS
SELECT
    'attempt' AS source_kind,
    a.id AS source_id,
    'global' AS scope,
    '' AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    NULL AS entity_id,
    '' AS label,
    0 AS request_count,
    0 AS terminal_request_count,
    0 AS failed_request_count,
    0 AS recovered_request_count,
    0 AS recovery_known_request_count,
    CASE WHEN a.status='completed' OR (a.status='failed' AND a.error_source='upstream') THEN 1 ELSE 0 END AS upstream_request_count,
    CASE WHEN a.status='failed' AND a.error_source='upstream' THEN 1 ELSE 0 END AS upstream_error_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND (a.cache_read_tokens IS NOT NULL OR (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) <> 'inference') THEN CASE WHEN a.input_tokens > COALESCE(a.cache_read_tokens, 0) THEN a.input_tokens - COALESCE(a.cache_read_tokens, 0) ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND (a.cache_read_tokens IS NOT NULL OR (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) <> 'inference') THEN 1 ELSE 0 END AS input_tokens_known,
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
    CASE WHEN a.status='completed' THEN COALESCE(a.first_token_ms, 0) ELSE 0 END AS first_token_ms_sum,
    CASE WHEN a.status='completed' AND a.first_token_ms IS NOT NULL THEN 1 ELSE 0 END AS first_token_ms_count,
    CASE WHEN a.status='completed' THEN 1 ELSE 0 END AS successful_attempt_count,
    CASE WHEN a.status='completed' AND (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) = 'inference' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS successful_output_known_count,
    CASE WHEN a.status='completed' AND (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) = 'inference' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN 1 ELSE 0 END AS successful_duration_known_count,
    CASE WHEN a.status='completed' AND (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) = 'inference' THEN COALESCE(a.output_tokens, 0) ELSE 0 END AS successful_output_sum,
    CASE WHEN a.status='completed' AND (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) = 'inference' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN a.duration_ms ELSE 0 END AS successful_duration_sum,
    t.started_at AS last_used_at,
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
    CASE WHEN a.status='completed' AND (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) <> 'inference' THEN 1 ELSE 0 END AS tps_excluded_attempt_count
FROM target_attempt_observations a JOIN model_turn_observations t ON t.id = a.model_turn_id

UNION ALL
SELECT
    'attempt' AS source_kind,
    a.id AS source_id,
    'model' AS scope,
    t.route_id AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    NULLIF(t.route_id, '') AS entity_id,
    COALESCE(NULLIF(t.model_display_name, ''), t.route_id) AS label,
    0 AS request_count,
    0 AS terminal_request_count,
    0 AS failed_request_count,
    0 AS recovered_request_count,
    0 AS recovery_known_request_count,
    0 AS upstream_request_count,
    0 AS upstream_error_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND (a.cache_read_tokens IS NOT NULL OR (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) <> 'inference') THEN CASE WHEN a.input_tokens > COALESCE(a.cache_read_tokens, 0) THEN a.input_tokens - COALESCE(a.cache_read_tokens, 0) ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND (a.cache_read_tokens IS NOT NULL OR (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) <> 'inference') THEN 1 ELSE 0 END AS input_tokens_known,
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
    CASE WHEN a.status='completed' THEN COALESCE(a.first_token_ms, 0) ELSE 0 END AS first_token_ms_sum,
    CASE WHEN a.status='completed' AND a.first_token_ms IS NOT NULL THEN 1 ELSE 0 END AS first_token_ms_count,
    CASE WHEN a.status='completed' THEN 1 ELSE 0 END AS successful_attempt_count,
    CASE WHEN a.status='completed' AND (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) = 'inference' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS successful_output_known_count,
    CASE WHEN a.status='completed' AND (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) = 'inference' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN 1 ELSE 0 END AS successful_duration_known_count,
    CASE WHEN a.status='completed' AND (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) = 'inference' THEN COALESCE(a.output_tokens, 0) ELSE 0 END AS successful_output_sum,
    CASE WHEN a.status='completed' AND (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) = 'inference' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN a.duration_ms ELSE 0 END AS successful_duration_sum,
    t.started_at AS last_used_at,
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
    CASE WHEN a.status='completed' AND (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) <> 'inference' THEN 1 ELSE 0 END AS tps_excluded_attempt_count
FROM target_attempt_observations a JOIN model_turn_observations t ON t.id = a.model_turn_id

UNION ALL
SELECT
    'attempt' AS source_kind,
    a.id AS source_id,
    'api_key' AS scope,
    COALESCE(t.api_key_id, '') AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    t.api_key_id AS entity_id,
    COALESCE(NULLIF(t.api_key_name, ''), t.api_key_id, 'Unknown API Key') AS label,
    0 AS request_count,
    0 AS terminal_request_count,
    0 AS failed_request_count,
    0 AS recovered_request_count,
    0 AS recovery_known_request_count,
    CASE WHEN a.status='completed' OR (a.status='failed' AND a.error_source='upstream') THEN 1 ELSE 0 END AS upstream_request_count,
    CASE WHEN a.status='failed' AND a.error_source='upstream' THEN 1 ELSE 0 END AS upstream_error_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND (a.cache_read_tokens IS NOT NULL OR (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) <> 'inference') THEN CASE WHEN a.input_tokens > COALESCE(a.cache_read_tokens, 0) THEN a.input_tokens - COALESCE(a.cache_read_tokens, 0) ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND (a.cache_read_tokens IS NOT NULL OR (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) <> 'inference') THEN 1 ELSE 0 END AS input_tokens_known,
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
    CASE WHEN a.status='completed' THEN COALESCE(a.first_token_ms, 0) ELSE 0 END AS first_token_ms_sum,
    CASE WHEN a.status='completed' AND a.first_token_ms IS NOT NULL THEN 1 ELSE 0 END AS first_token_ms_count,
    CASE WHEN a.status='completed' THEN 1 ELSE 0 END AS successful_attempt_count,
    CASE WHEN a.status='completed' AND (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) = 'inference' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS successful_output_known_count,
    CASE WHEN a.status='completed' AND (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) = 'inference' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN 1 ELSE 0 END AS successful_duration_known_count,
    CASE WHEN a.status='completed' AND (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) = 'inference' THEN COALESCE(a.output_tokens, 0) ELSE 0 END AS successful_output_sum,
    CASE WHEN a.status='completed' AND (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) = 'inference' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN a.duration_ms ELSE 0 END AS successful_duration_sum,
    t.started_at AS last_used_at,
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
    CASE WHEN a.status='completed' AND (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) <> 'inference' THEN 1 ELSE 0 END AS tps_excluded_attempt_count
FROM target_attempt_observations a JOIN model_turn_observations t ON t.id = a.model_turn_id

UNION ALL
SELECT
    'attempt' AS source_kind,
    a.id AS source_id,
    'provider' AS scope,
    a.provider_id AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    NULLIF(a.provider_id, '') AS entity_id,
    COALESCE(NULLIF(a.provider_name, ''), a.provider_id) AS label,
    0 AS request_count,
    0 AS terminal_request_count,
    0 AS failed_request_count,
    0 AS recovered_request_count,
    0 AS recovery_known_request_count,
    CASE WHEN a.status='completed' OR (a.status='failed' AND a.error_source='upstream') THEN 1 ELSE 0 END AS upstream_request_count,
    CASE WHEN a.status='failed' AND a.error_source='upstream' THEN 1 ELSE 0 END AS upstream_error_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND (a.cache_read_tokens IS NOT NULL OR (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) <> 'inference') THEN CASE WHEN a.input_tokens > COALESCE(a.cache_read_tokens, 0) THEN a.input_tokens - COALESCE(a.cache_read_tokens, 0) ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND (a.cache_read_tokens IS NOT NULL OR (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) <> 'inference') THEN 1 ELSE 0 END AS input_tokens_known,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN a.reasoning_tokens ELSE 0 END AS reasoning_tokens_sum,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN 1 ELSE 0 END AS reasoning_tokens_known,
    COALESCE(a.duration_ms, 0) AS duration_ms_sum,
    CASE WHEN a.duration_ms IS NOT NULL THEN 1 ELSE 0 END AS duration_ms_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.first_token_ms, 0) ELSE 0 END AS first_token_ms_sum,
    CASE WHEN a.status='completed' AND a.first_token_ms IS NOT NULL THEN 1 ELSE 0 END AS first_token_ms_count,
    CASE WHEN a.status='completed' THEN 1 ELSE 0 END AS successful_attempt_count,
    CASE WHEN a.status='completed' AND (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) = 'inference' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS successful_output_known_count,
    CASE WHEN a.status='completed' AND (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) = 'inference' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN 1 ELSE 0 END AS successful_duration_known_count,
    CASE WHEN a.status='completed' AND (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) = 'inference' THEN COALESCE(a.output_tokens, 0) ELSE 0 END AS successful_output_sum,
    CASE WHEN a.status='completed' AND (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) = 'inference' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN a.duration_ms ELSE 0 END AS successful_duration_sum,
    t.started_at AS last_used_at,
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
    CASE WHEN a.status='completed' AND (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) <> 'inference' THEN 1 ELSE 0 END AS tps_excluded_attempt_count
FROM target_attempt_observations a JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE a.backend_kind = 'provider'
UNION ALL
SELECT
    'attempt' AS source_kind,
    a.id AS source_id,
    'worker' AS scope,
    a.worker_id AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    NULLIF(a.worker_id, '') AS entity_id,
    COALESCE(NULLIF(a.worker_name, ''), a.worker_id) AS label,
    0 AS request_count,
    0 AS terminal_request_count,
    0 AS failed_request_count,
    0 AS recovered_request_count,
    0 AS recovery_known_request_count,
    CASE WHEN a.status='completed' OR (a.status='failed' AND a.error_source='upstream') THEN 1 ELSE 0 END AS upstream_request_count,
    CASE WHEN a.status='failed' AND a.error_source='upstream' THEN 1 ELSE 0 END AS upstream_error_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND (a.cache_read_tokens IS NOT NULL OR (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) <> 'inference') THEN CASE WHEN a.input_tokens > COALESCE(a.cache_read_tokens, 0) THEN a.input_tokens - COALESCE(a.cache_read_tokens, 0) ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND (a.cache_read_tokens IS NOT NULL OR (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) <> 'inference') THEN 1 ELSE 0 END AS input_tokens_known,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN a.reasoning_tokens ELSE 0 END AS reasoning_tokens_sum,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN 1 ELSE 0 END AS reasoning_tokens_known,
    COALESCE(a.duration_ms, 0) AS duration_ms_sum,
    CASE WHEN a.duration_ms IS NOT NULL THEN 1 ELSE 0 END AS duration_ms_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.first_token_ms, 0) ELSE 0 END AS first_token_ms_sum,
    CASE WHEN a.status='completed' AND a.first_token_ms IS NOT NULL THEN 1 ELSE 0 END AS first_token_ms_count,
    CASE WHEN a.status='completed' THEN 1 ELSE 0 END AS successful_attempt_count,
    CASE WHEN a.status='completed' AND (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) = 'inference' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS successful_output_known_count,
    CASE WHEN a.status='completed' AND (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) = 'inference' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN 1 ELSE 0 END AS successful_duration_known_count,
    CASE WHEN a.status='completed' AND (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) = 'inference' THEN COALESCE(a.output_tokens, 0) ELSE 0 END AS successful_output_sum,
    CASE WHEN a.status='completed' AND (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) = 'inference' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN a.duration_ms ELSE 0 END AS successful_duration_sum,
    t.started_at AS last_used_at,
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
    CASE WHEN a.status='completed' AND (COALESCE(
    a.route_purpose,
    t.route_purpose,
    (SELECT m.purpose FROM models m WHERE m.id = t.route_id LIMIT 1),
    CASE
        WHEN (a.image_count IS NOT NULL OR a.input_characters IS NOT NULL OR a.audio_duration_ms IS NOT NULL)
         AND a.input_tokens IS NULL AND a.output_tokens IS NULL
        THEN 'non_inference'
        ELSE 'inference'
    END
)) <> 'inference' THEN 1 ELSE 0 END AS tps_excluded_attempt_count
FROM target_attempt_observations a JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE a.backend_kind = 'worker';

CREATE VIEW stats_usage_run_source AS
SELECT
    'run' AS source_kind,
    r.id AS source_id,
    'global' AS scope,
    '' AS identity,
    (r.started_at / 900000) * 900000 AS bucket_start,
    NULL AS entity_id,
    '' AS label,
    1 AS request_count,
    CASE WHEN r.status IN ('completed','failed','waiting_client','superseded') AND r.finished_at IS NOT NULL AND (r.failure_json IS NOT NULL OR COALESCE(r.terminal_reason,'') NOT IN ('cancelled','client_disconnected','websocket_delivery_dropped','request_aborted')) AND r.rejected_before_target=0 THEN 1 ELSE 0 END AS terminal_request_count,
    CASE WHEN r.status='failed' AND r.finished_at IS NOT NULL AND (r.failure_json IS NOT NULL OR COALESCE(r.terminal_reason,'') NOT IN ('cancelled','client_disconnected','websocket_delivery_dropped','request_aborted')) AND r.rejected_before_target=0 THEN 1 ELSE 0 END AS failed_request_count,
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
JOIN stats_usage_run_recovery_source AS recovery ON recovery.run_id = r.id
UNION ALL
SELECT
    'run' AS source_kind,
    r.id AS source_id,
    'provider' AS scope,
    p.provider_id AS identity,
    (r.started_at / 900000) * 900000 AS bucket_start,
    NULLIF(p.provider_id, '') AS entity_id,
    COALESCE(NULLIF(p.provider_name, ''), p.provider_id) AS label,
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
    SELECT run_id, provider_id, MAX(provider_name) AS provider_name
    FROM target_attempt_observations
    WHERE backend_kind = 'provider'
    GROUP BY run_id, provider_id
) p ON p.run_id = r.id
UNION ALL
SELECT
    'run' AS source_kind,
    r.id AS source_id,
    'worker' AS scope,
    w.worker_id AS identity,
    (r.started_at / 900000) * 900000 AS bucket_start,
    NULLIF(w.worker_id, '') AS entity_id,
    COALESCE(NULLIF(w.worker_name, ''), w.worker_id) AS label,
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
    SELECT run_id, worker_id, MAX(worker_name) AS worker_name
    FROM target_attempt_observations
    WHERE backend_kind = 'worker'
    GROUP BY run_id, worker_id
) w ON w.run_id = r.id
UNION ALL
SELECT
    'run' AS source_kind,
    r.id AS source_id,
    'api_key' AS scope,
    i.api_key_id AS identity,
    (r.started_at / 900000) * 900000 AS bucket_start,
    i.api_key_id AS entity_id,
    COALESCE(NULLIF(i.api_key_name, ''), i.api_key_id) AS label,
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
    0 AS billing_unknown_count,
    0 AS image_count_sum,
    0 AS input_characters_sum,
    0 AS audio_duration_ms_sum,
    0 AS audio_duration_known_count,
    0 AS tps_excluded_attempt_count
FROM inference_run_observations r
JOIN interaction_observations i ON i.id = r.interaction_id
JOIN stats_usage_run_recovery_source AS recovery ON recovery.run_id = r.id
WHERE i.api_key_id IS NOT NULL AND i.api_key_id <> ''
  AND r.status IN ('completed','failed','waiting_client','superseded')
  AND r.finished_at IS NOT NULL
  AND (r.failure_json IS NOT NULL OR COALESCE(r.terminal_reason,'') NOT IN ('cancelled','client_disconnected','websocket_delivery_dropped','request_aborted'))
  AND r.rejected_before_target = 0;

CREATE VIEW stats_usage_rejection_source AS
SELECT
    'rejection' AS source_kind,
    r.id AS source_id,
    'global' AS scope,
    '' AS identity,
    (COALESCE(r.started_at, r.occurred_at) / 900000) * 900000 AS bucket_start,
    NULL AS entity_id,
    '' AS label,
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
    COALESCE(r.started_at, r.occurred_at) AS last_used_at,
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
FROM rejected_request_observations r;

CREATE TRIGGER stats_usage_credit AFTER INSERT ON stats_usage_checkpoints
BEGIN
INSERT INTO stats_usage_buckets (scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count)
VALUES (NEW.scope, NEW.identity, NEW.bucket_start, NEW.entity_id, NEW.label, NEW.request_count, NEW.terminal_request_count, NEW.failed_request_count, NEW.recovered_request_count, NEW.recovery_known_request_count, NEW.upstream_request_count, NEW.upstream_error_count, NEW.input_tokens_sum, NEW.input_tokens_known, NEW.output_tokens_sum, NEW.output_tokens_known, NEW.cache_read_tokens_sum, NEW.cache_read_tokens_known, NEW.cache_write_tokens_sum, NEW.cache_write_tokens_known, NEW.reasoning_tokens_sum, NEW.reasoning_tokens_known, NEW.duration_ms_sum, NEW.duration_ms_count, NEW.first_token_ms_sum, NEW.first_token_ms_count, NEW.successful_attempt_count, NEW.successful_output_known_count, NEW.successful_duration_known_count, NEW.successful_output_sum, NEW.successful_duration_sum, NEW.last_used_at, NEW.cost_custom_nanos, NEW.cost_usd_unconverted_nanos, NEW.cost_known_count, NEW.cost_unknown_count, NEW.payg_cost_custom_nanos, NEW.payg_cost_usd_unconverted_nanos, NEW.payg_cost_known_count, NEW.payg_cost_unknown_count, NEW.billing_custom_nanos, NEW.billing_usd_unconverted_nanos, NEW.billing_charged_count, NEW.billing_unknown_count, NEW.image_count_sum, NEW.input_characters_sum, NEW.audio_duration_ms_sum, NEW.audio_duration_known_count, NEW.tps_excluded_attempt_count)
ON CONFLICT (scope, identity, bucket_start) DO UPDATE SET
    request_count = stats_usage_buckets.request_count + excluded.request_count,
    terminal_request_count = stats_usage_buckets.terminal_request_count + excluded.terminal_request_count,
    failed_request_count = stats_usage_buckets.failed_request_count + excluded.failed_request_count,
    recovered_request_count = stats_usage_buckets.recovered_request_count + excluded.recovered_request_count,
    recovery_known_request_count = stats_usage_buckets.recovery_known_request_count + excluded.recovery_known_request_count,
    upstream_request_count = stats_usage_buckets.upstream_request_count + excluded.upstream_request_count,
    upstream_error_count = stats_usage_buckets.upstream_error_count + excluded.upstream_error_count,
    input_tokens_sum = stats_usage_buckets.input_tokens_sum + excluded.input_tokens_sum,
    input_tokens_known = stats_usage_buckets.input_tokens_known + excluded.input_tokens_known,
    output_tokens_sum = stats_usage_buckets.output_tokens_sum + excluded.output_tokens_sum,
    output_tokens_known = stats_usage_buckets.output_tokens_known + excluded.output_tokens_known,
    cache_read_tokens_sum = stats_usage_buckets.cache_read_tokens_sum + excluded.cache_read_tokens_sum,
    cache_read_tokens_known = stats_usage_buckets.cache_read_tokens_known + excluded.cache_read_tokens_known,
    cache_write_tokens_sum = stats_usage_buckets.cache_write_tokens_sum + excluded.cache_write_tokens_sum,
    cache_write_tokens_known = stats_usage_buckets.cache_write_tokens_known + excluded.cache_write_tokens_known,
    reasoning_tokens_sum = stats_usage_buckets.reasoning_tokens_sum + excluded.reasoning_tokens_sum,
    reasoning_tokens_known = stats_usage_buckets.reasoning_tokens_known + excluded.reasoning_tokens_known,
    duration_ms_sum = stats_usage_buckets.duration_ms_sum + excluded.duration_ms_sum,
    duration_ms_count = stats_usage_buckets.duration_ms_count + excluded.duration_ms_count,
    first_token_ms_sum = stats_usage_buckets.first_token_ms_sum + excluded.first_token_ms_sum,
    first_token_ms_count = stats_usage_buckets.first_token_ms_count + excluded.first_token_ms_count,
    successful_attempt_count = stats_usage_buckets.successful_attempt_count + excluded.successful_attempt_count,
    successful_output_known_count = stats_usage_buckets.successful_output_known_count + excluded.successful_output_known_count,
    successful_duration_known_count = stats_usage_buckets.successful_duration_known_count + excluded.successful_duration_known_count,
    successful_output_sum = stats_usage_buckets.successful_output_sum + excluded.successful_output_sum,
    successful_duration_sum = stats_usage_buckets.successful_duration_sum + excluded.successful_duration_sum,
    cost_custom_nanos = stats_usage_buckets.cost_custom_nanos + excluded.cost_custom_nanos,
    cost_usd_unconverted_nanos = stats_usage_buckets.cost_usd_unconverted_nanos + excluded.cost_usd_unconverted_nanos,
    cost_known_count = stats_usage_buckets.cost_known_count + excluded.cost_known_count,
    cost_unknown_count = stats_usage_buckets.cost_unknown_count + excluded.cost_unknown_count,
    payg_cost_custom_nanos = stats_usage_buckets.payg_cost_custom_nanos + excluded.payg_cost_custom_nanos,
    payg_cost_usd_unconverted_nanos = stats_usage_buckets.payg_cost_usd_unconverted_nanos + excluded.payg_cost_usd_unconverted_nanos,
    payg_cost_known_count = stats_usage_buckets.payg_cost_known_count + excluded.payg_cost_known_count,
    payg_cost_unknown_count = stats_usage_buckets.payg_cost_unknown_count + excluded.payg_cost_unknown_count,
    billing_custom_nanos = stats_usage_buckets.billing_custom_nanos + excluded.billing_custom_nanos,
    billing_usd_unconverted_nanos = stats_usage_buckets.billing_usd_unconverted_nanos + excluded.billing_usd_unconverted_nanos,
    billing_charged_count = stats_usage_buckets.billing_charged_count + excluded.billing_charged_count,
    billing_unknown_count = stats_usage_buckets.billing_unknown_count + excluded.billing_unknown_count,
    image_count_sum = stats_usage_buckets.image_count_sum + excluded.image_count_sum,
    input_characters_sum = stats_usage_buckets.input_characters_sum + excluded.input_characters_sum,
    audio_duration_ms_sum = stats_usage_buckets.audio_duration_ms_sum + excluded.audio_duration_ms_sum,
    audio_duration_known_count = stats_usage_buckets.audio_duration_known_count + excluded.audio_duration_known_count,
    tps_excluded_attempt_count = stats_usage_buckets.tps_excluded_attempt_count + excluded.tps_excluded_attempt_count,
    label = excluded.label,
    last_used_at = MAX(stats_usage_buckets.last_used_at, excluded.last_used_at);
END;

CREATE TRIGGER stats_usage_debit AFTER DELETE ON stats_usage_checkpoints
WHEN CASE OLD.source_kind
    WHEN 'attempt' THEN EXISTS (SELECT 1 FROM target_attempt_observations WHERE id = OLD.source_id)
    WHEN 'turn' THEN EXISTS (SELECT 1 FROM model_turn_observations WHERE id = OLD.source_id)
    WHEN 'run' THEN EXISTS (SELECT 1 FROM inference_run_observations WHERE id = OLD.source_id)
    ELSE EXISTS (SELECT 1 FROM rejected_request_observations WHERE id = OLD.source_id)
END
BEGIN
UPDATE stats_usage_buckets SET
    request_count = request_count - OLD.request_count,
    terminal_request_count = terminal_request_count - OLD.terminal_request_count,
    failed_request_count = failed_request_count - OLD.failed_request_count,
    recovered_request_count = recovered_request_count - OLD.recovered_request_count,
    recovery_known_request_count = recovery_known_request_count - OLD.recovery_known_request_count,
    upstream_request_count = upstream_request_count - OLD.upstream_request_count,
    upstream_error_count = upstream_error_count - OLD.upstream_error_count,
    input_tokens_sum = input_tokens_sum - OLD.input_tokens_sum,
    input_tokens_known = input_tokens_known - OLD.input_tokens_known,
    output_tokens_sum = output_tokens_sum - OLD.output_tokens_sum,
    output_tokens_known = output_tokens_known - OLD.output_tokens_known,
    cache_read_tokens_sum = cache_read_tokens_sum - OLD.cache_read_tokens_sum,
    cache_read_tokens_known = cache_read_tokens_known - OLD.cache_read_tokens_known,
    cache_write_tokens_sum = cache_write_tokens_sum - OLD.cache_write_tokens_sum,
    cache_write_tokens_known = cache_write_tokens_known - OLD.cache_write_tokens_known,
    reasoning_tokens_sum = reasoning_tokens_sum - OLD.reasoning_tokens_sum,
    reasoning_tokens_known = reasoning_tokens_known - OLD.reasoning_tokens_known,
    duration_ms_sum = duration_ms_sum - OLD.duration_ms_sum,
    duration_ms_count = duration_ms_count - OLD.duration_ms_count,
    first_token_ms_sum = first_token_ms_sum - OLD.first_token_ms_sum,
    first_token_ms_count = first_token_ms_count - OLD.first_token_ms_count,
    successful_attempt_count = successful_attempt_count - OLD.successful_attempt_count,
    successful_output_known_count = successful_output_known_count - OLD.successful_output_known_count,
    successful_duration_known_count = successful_duration_known_count - OLD.successful_duration_known_count,
    successful_output_sum = successful_output_sum - OLD.successful_output_sum,
    successful_duration_sum = successful_duration_sum - OLD.successful_duration_sum,
    cost_custom_nanos = cost_custom_nanos - OLD.cost_custom_nanos,
    cost_usd_unconverted_nanos = cost_usd_unconverted_nanos - OLD.cost_usd_unconverted_nanos,
    cost_known_count = cost_known_count - OLD.cost_known_count,
    cost_unknown_count = cost_unknown_count - OLD.cost_unknown_count,
    payg_cost_custom_nanos = payg_cost_custom_nanos - OLD.payg_cost_custom_nanos,
    payg_cost_usd_unconverted_nanos = payg_cost_usd_unconverted_nanos - OLD.payg_cost_usd_unconverted_nanos,
    payg_cost_known_count = payg_cost_known_count - OLD.payg_cost_known_count,
    payg_cost_unknown_count = payg_cost_unknown_count - OLD.payg_cost_unknown_count,
    billing_custom_nanos = billing_custom_nanos - OLD.billing_custom_nanos,
    billing_usd_unconverted_nanos = billing_usd_unconverted_nanos - OLD.billing_usd_unconverted_nanos,
    billing_charged_count = billing_charged_count - OLD.billing_charged_count,
    billing_unknown_count = billing_unknown_count - OLD.billing_unknown_count,
    image_count_sum = image_count_sum - OLD.image_count_sum,
    input_characters_sum = input_characters_sum - OLD.input_characters_sum,
    audio_duration_ms_sum = audio_duration_ms_sum - OLD.audio_duration_ms_sum,
    audio_duration_known_count = audio_duration_known_count - OLD.audio_duration_known_count,
    tps_excluded_attempt_count = tps_excluded_attempt_count - OLD.tps_excluded_attempt_count
WHERE scope = OLD.scope AND identity = OLD.identity AND bucket_start = OLD.bucket_start;
DELETE FROM stats_usage_buckets
WHERE scope = OLD.scope AND identity = OLD.identity AND bucket_start = OLD.bucket_start
    AND request_count = 0
    AND terminal_request_count = 0
    AND failed_request_count = 0
    AND recovered_request_count = 0
    AND recovery_known_request_count = 0
    AND upstream_request_count = 0
    AND upstream_error_count = 0
    AND input_tokens_sum = 0
    AND input_tokens_known = 0
    AND output_tokens_sum = 0
    AND output_tokens_known = 0
    AND cache_read_tokens_sum = 0
    AND cache_read_tokens_known = 0
    AND cache_write_tokens_sum = 0
    AND cache_write_tokens_known = 0
    AND reasoning_tokens_sum = 0
    AND reasoning_tokens_known = 0
    AND duration_ms_sum = 0
    AND duration_ms_count = 0
    AND first_token_ms_sum = 0
    AND first_token_ms_count = 0
    AND successful_attempt_count = 0
    AND successful_output_known_count = 0
    AND successful_duration_known_count = 0
    AND successful_output_sum = 0
    AND successful_duration_sum = 0
    AND cost_custom_nanos = 0
    AND cost_usd_unconverted_nanos = 0
    AND cost_known_count = 0
    AND cost_unknown_count = 0
    AND payg_cost_custom_nanos = 0
    AND payg_cost_usd_unconverted_nanos = 0
    AND payg_cost_known_count = 0
    AND payg_cost_unknown_count = 0
    AND billing_custom_nanos = 0
    AND billing_usd_unconverted_nanos = 0
    AND billing_charged_count = 0
    AND billing_unknown_count = 0
    AND image_count_sum = 0
    AND input_characters_sum = 0
    AND audio_duration_ms_sum = 0
    AND audio_duration_known_count = 0
    AND tps_excluded_attempt_count = 0;
END;

CREATE TRIGGER stats_usage_delta AFTER UPDATE ON stats_usage_checkpoints
BEGIN
INSERT INTO stats_usage_buckets (scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count)
VALUES (NEW.scope, NEW.identity, NEW.bucket_start, NEW.entity_id, NEW.label, NEW.request_count, NEW.terminal_request_count, NEW.failed_request_count, NEW.recovered_request_count, NEW.recovery_known_request_count, NEW.upstream_request_count, NEW.upstream_error_count, NEW.input_tokens_sum, NEW.input_tokens_known, NEW.output_tokens_sum, NEW.output_tokens_known, NEW.cache_read_tokens_sum, NEW.cache_read_tokens_known, NEW.cache_write_tokens_sum, NEW.cache_write_tokens_known, NEW.reasoning_tokens_sum, NEW.reasoning_tokens_known, NEW.duration_ms_sum, NEW.duration_ms_count, NEW.first_token_ms_sum, NEW.first_token_ms_count, NEW.successful_attempt_count, NEW.successful_output_known_count, NEW.successful_duration_known_count, NEW.successful_output_sum, NEW.successful_duration_sum, NEW.last_used_at, NEW.cost_custom_nanos, NEW.cost_usd_unconverted_nanos, NEW.cost_known_count, NEW.cost_unknown_count, NEW.payg_cost_custom_nanos, NEW.payg_cost_usd_unconverted_nanos, NEW.payg_cost_known_count, NEW.payg_cost_unknown_count, NEW.billing_custom_nanos, NEW.billing_usd_unconverted_nanos, NEW.billing_charged_count, NEW.billing_unknown_count, NEW.image_count_sum, NEW.input_characters_sum, NEW.audio_duration_ms_sum, NEW.audio_duration_known_count, NEW.tps_excluded_attempt_count)
ON CONFLICT (scope, identity, bucket_start) DO UPDATE SET
    request_count = stats_usage_buckets.request_count + excluded.request_count - OLD.request_count,
    terminal_request_count = stats_usage_buckets.terminal_request_count + excluded.terminal_request_count - OLD.terminal_request_count,
    failed_request_count = stats_usage_buckets.failed_request_count + excluded.failed_request_count - OLD.failed_request_count,
    recovered_request_count = stats_usage_buckets.recovered_request_count + excluded.recovered_request_count - OLD.recovered_request_count,
    recovery_known_request_count = stats_usage_buckets.recovery_known_request_count + excluded.recovery_known_request_count - OLD.recovery_known_request_count,
    upstream_request_count = stats_usage_buckets.upstream_request_count + excluded.upstream_request_count - OLD.upstream_request_count,
    upstream_error_count = stats_usage_buckets.upstream_error_count + excluded.upstream_error_count - OLD.upstream_error_count,
    input_tokens_sum = stats_usage_buckets.input_tokens_sum + excluded.input_tokens_sum - OLD.input_tokens_sum,
    input_tokens_known = stats_usage_buckets.input_tokens_known + excluded.input_tokens_known - OLD.input_tokens_known,
    output_tokens_sum = stats_usage_buckets.output_tokens_sum + excluded.output_tokens_sum - OLD.output_tokens_sum,
    output_tokens_known = stats_usage_buckets.output_tokens_known + excluded.output_tokens_known - OLD.output_tokens_known,
    cache_read_tokens_sum = stats_usage_buckets.cache_read_tokens_sum + excluded.cache_read_tokens_sum - OLD.cache_read_tokens_sum,
    cache_read_tokens_known = stats_usage_buckets.cache_read_tokens_known + excluded.cache_read_tokens_known - OLD.cache_read_tokens_known,
    cache_write_tokens_sum = stats_usage_buckets.cache_write_tokens_sum + excluded.cache_write_tokens_sum - OLD.cache_write_tokens_sum,
    cache_write_tokens_known = stats_usage_buckets.cache_write_tokens_known + excluded.cache_write_tokens_known - OLD.cache_write_tokens_known,
    reasoning_tokens_sum = stats_usage_buckets.reasoning_tokens_sum + excluded.reasoning_tokens_sum - OLD.reasoning_tokens_sum,
    reasoning_tokens_known = stats_usage_buckets.reasoning_tokens_known + excluded.reasoning_tokens_known - OLD.reasoning_tokens_known,
    duration_ms_sum = stats_usage_buckets.duration_ms_sum + excluded.duration_ms_sum - OLD.duration_ms_sum,
    duration_ms_count = stats_usage_buckets.duration_ms_count + excluded.duration_ms_count - OLD.duration_ms_count,
    first_token_ms_sum = stats_usage_buckets.first_token_ms_sum + excluded.first_token_ms_sum - OLD.first_token_ms_sum,
    first_token_ms_count = stats_usage_buckets.first_token_ms_count + excluded.first_token_ms_count - OLD.first_token_ms_count,
    successful_attempt_count = stats_usage_buckets.successful_attempt_count + excluded.successful_attempt_count - OLD.successful_attempt_count,
    successful_output_known_count = stats_usage_buckets.successful_output_known_count + excluded.successful_output_known_count - OLD.successful_output_known_count,
    successful_duration_known_count = stats_usage_buckets.successful_duration_known_count + excluded.successful_duration_known_count - OLD.successful_duration_known_count,
    successful_output_sum = stats_usage_buckets.successful_output_sum + excluded.successful_output_sum - OLD.successful_output_sum,
    successful_duration_sum = stats_usage_buckets.successful_duration_sum + excluded.successful_duration_sum - OLD.successful_duration_sum,
    cost_custom_nanos = stats_usage_buckets.cost_custom_nanos + excluded.cost_custom_nanos - OLD.cost_custom_nanos,
    cost_usd_unconverted_nanos = stats_usage_buckets.cost_usd_unconverted_nanos + excluded.cost_usd_unconverted_nanos - OLD.cost_usd_unconverted_nanos,
    cost_known_count = stats_usage_buckets.cost_known_count + excluded.cost_known_count - OLD.cost_known_count,
    cost_unknown_count = stats_usage_buckets.cost_unknown_count + excluded.cost_unknown_count - OLD.cost_unknown_count,
    payg_cost_custom_nanos = stats_usage_buckets.payg_cost_custom_nanos + excluded.payg_cost_custom_nanos - OLD.payg_cost_custom_nanos,
    payg_cost_usd_unconverted_nanos = stats_usage_buckets.payg_cost_usd_unconverted_nanos + excluded.payg_cost_usd_unconverted_nanos - OLD.payg_cost_usd_unconverted_nanos,
    payg_cost_known_count = stats_usage_buckets.payg_cost_known_count + excluded.payg_cost_known_count - OLD.payg_cost_known_count,
    payg_cost_unknown_count = stats_usage_buckets.payg_cost_unknown_count + excluded.payg_cost_unknown_count - OLD.payg_cost_unknown_count,
    billing_custom_nanos = stats_usage_buckets.billing_custom_nanos + excluded.billing_custom_nanos - OLD.billing_custom_nanos,
    billing_usd_unconverted_nanos = stats_usage_buckets.billing_usd_unconverted_nanos + excluded.billing_usd_unconverted_nanos - OLD.billing_usd_unconverted_nanos,
    billing_charged_count = stats_usage_buckets.billing_charged_count + excluded.billing_charged_count - OLD.billing_charged_count,
    billing_unknown_count = stats_usage_buckets.billing_unknown_count + excluded.billing_unknown_count - OLD.billing_unknown_count,
    image_count_sum = stats_usage_buckets.image_count_sum + excluded.image_count_sum - OLD.image_count_sum,
    input_characters_sum = stats_usage_buckets.input_characters_sum + excluded.input_characters_sum - OLD.input_characters_sum,
    audio_duration_ms_sum = stats_usage_buckets.audio_duration_ms_sum + excluded.audio_duration_ms_sum - OLD.audio_duration_ms_sum,
    audio_duration_known_count = stats_usage_buckets.audio_duration_known_count + excluded.audio_duration_known_count - OLD.audio_duration_known_count,
    tps_excluded_attempt_count = stats_usage_buckets.tps_excluded_attempt_count + excluded.tps_excluded_attempt_count - OLD.tps_excluded_attempt_count,
    label = excluded.label,
    last_used_at = MAX(stats_usage_buckets.last_used_at, excluded.last_used_at);
END;

CREATE TRIGGER stats_usage_turn_insert
AFTER INSERT ON model_turn_observations
BEGIN
INSERT INTO stats_usage_checkpoints (source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count)
SELECT source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count
FROM stats_usage_turn_source
WHERE source_id = NEW.id
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count) = (excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count, excluded.recovery_known_request_count, excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum, excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count, excluded.successful_output_known_count, excluded.successful_duration_known_count, excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count, excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count, excluded.payg_cost_unknown_count, excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum, excluded.audio_duration_ms_sum, excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count)
WHERE (stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label, stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count, stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count, stats_usage_checkpoints.recovery_known_request_count, stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count, stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known, stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known, stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known, stats_usage_checkpoints.cache_write_tokens_sum, stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum, stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum, stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum, stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count, stats_usage_checkpoints.successful_output_known_count, stats_usage_checkpoints.successful_duration_known_count, stats_usage_checkpoints.successful_output_sum, stats_usage_checkpoints.successful_duration_sum, stats_usage_checkpoints.last_used_at, stats_usage_checkpoints.cost_custom_nanos, stats_usage_checkpoints.cost_usd_unconverted_nanos, stats_usage_checkpoints.cost_known_count, stats_usage_checkpoints.cost_unknown_count, stats_usage_checkpoints.payg_cost_custom_nanos, stats_usage_checkpoints.payg_cost_usd_unconverted_nanos, stats_usage_checkpoints.payg_cost_known_count, stats_usage_checkpoints.payg_cost_unknown_count, stats_usage_checkpoints.billing_custom_nanos, stats_usage_checkpoints.billing_usd_unconverted_nanos, stats_usage_checkpoints.billing_charged_count, stats_usage_checkpoints.billing_unknown_count, stats_usage_checkpoints.image_count_sum, stats_usage_checkpoints.input_characters_sum, stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count, stats_usage_checkpoints.tps_excluded_attempt_count) IS NOT (excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count, excluded.recovery_known_request_count, excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum, excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count, excluded.successful_output_known_count, excluded.successful_duration_known_count, excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count, excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count, excluded.payg_cost_unknown_count, excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum, excluded.audio_duration_ms_sum, excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count);
END;

CREATE TRIGGER stats_usage_turn_reclaim AFTER DELETE ON model_turn_observations
BEGIN
    DELETE FROM stats_usage_checkpoints
    WHERE source_kind = 'turn' AND source_id = OLD.id;
END;

CREATE TRIGGER stats_usage_turn_update
AFTER UPDATE OF id, route_id, route_purpose, model_display_name, api_key_id, api_key_name, started_at, finished_at ON model_turn_observations
WHEN OLD.id IS NOT NEW.id
    OR OLD.route_id IS NOT NEW.route_id
    OR OLD.route_purpose IS NOT NEW.route_purpose
    OR OLD.model_display_name IS NOT NEW.model_display_name
    OR OLD.api_key_id IS NOT NEW.api_key_id
    OR OLD.api_key_name IS NOT NEW.api_key_name
    OR OLD.started_at IS NOT NEW.started_at
    OR OLD.finished_at IS NOT NEW.finished_at
BEGIN
DELETE FROM stats_usage_checkpoints
WHERE source_kind = 'turn' AND source_id = NEW.id
  AND (scope, identity, bucket_start) NOT IN (
    SELECT s.scope, s.identity, s.bucket_start FROM stats_usage_turn_source AS s WHERE s.source_id = NEW.id
  );
INSERT INTO stats_usage_checkpoints (source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count)
SELECT source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count
FROM stats_usage_turn_source
WHERE source_id = NEW.id
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count) = (excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count, excluded.recovery_known_request_count, excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum, excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count, excluded.successful_output_known_count, excluded.successful_duration_known_count, excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count, excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count, excluded.payg_cost_unknown_count, excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum, excluded.audio_duration_ms_sum, excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count)
WHERE (stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label, stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count, stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count, stats_usage_checkpoints.recovery_known_request_count, stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count, stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known, stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known, stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known, stats_usage_checkpoints.cache_write_tokens_sum, stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum, stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum, stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum, stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count, stats_usage_checkpoints.successful_output_known_count, stats_usage_checkpoints.successful_duration_known_count, stats_usage_checkpoints.successful_output_sum, stats_usage_checkpoints.successful_duration_sum, stats_usage_checkpoints.last_used_at, stats_usage_checkpoints.cost_custom_nanos, stats_usage_checkpoints.cost_usd_unconverted_nanos, stats_usage_checkpoints.cost_known_count, stats_usage_checkpoints.cost_unknown_count, stats_usage_checkpoints.payg_cost_custom_nanos, stats_usage_checkpoints.payg_cost_usd_unconverted_nanos, stats_usage_checkpoints.payg_cost_known_count, stats_usage_checkpoints.payg_cost_unknown_count, stats_usage_checkpoints.billing_custom_nanos, stats_usage_checkpoints.billing_usd_unconverted_nanos, stats_usage_checkpoints.billing_charged_count, stats_usage_checkpoints.billing_unknown_count, stats_usage_checkpoints.image_count_sum, stats_usage_checkpoints.input_characters_sum, stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count, stats_usage_checkpoints.tps_excluded_attempt_count) IS NOT (excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count, excluded.recovery_known_request_count, excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum, excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count, excluded.successful_output_known_count, excluded.successful_duration_known_count, excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count, excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count, excluded.payg_cost_unknown_count, excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum, excluded.audio_duration_ms_sum, excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count);
INSERT INTO stats_usage_checkpoints (source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count)
SELECT source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count
FROM stats_usage_attempt_source
WHERE (OLD.route_id IS NOT NEW.route_id OR OLD.route_purpose IS NOT NEW.route_purpose) AND source_id IN (SELECT a2.id FROM target_attempt_observations a2 WHERE a2.model_turn_id = NEW.id)
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count) = (excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count, excluded.recovery_known_request_count, excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum, excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count, excluded.successful_output_known_count, excluded.successful_duration_known_count, excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count, excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count, excluded.payg_cost_unknown_count, excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum, excluded.audio_duration_ms_sum, excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count)
WHERE (stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label, stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count, stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count, stats_usage_checkpoints.recovery_known_request_count, stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count, stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known, stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known, stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known, stats_usage_checkpoints.cache_write_tokens_sum, stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum, stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum, stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum, stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count, stats_usage_checkpoints.successful_output_known_count, stats_usage_checkpoints.successful_duration_known_count, stats_usage_checkpoints.successful_output_sum, stats_usage_checkpoints.successful_duration_sum, stats_usage_checkpoints.last_used_at, stats_usage_checkpoints.cost_custom_nanos, stats_usage_checkpoints.cost_usd_unconverted_nanos, stats_usage_checkpoints.cost_known_count, stats_usage_checkpoints.cost_unknown_count, stats_usage_checkpoints.payg_cost_custom_nanos, stats_usage_checkpoints.payg_cost_usd_unconverted_nanos, stats_usage_checkpoints.payg_cost_known_count, stats_usage_checkpoints.payg_cost_unknown_count, stats_usage_checkpoints.billing_custom_nanos, stats_usage_checkpoints.billing_usd_unconverted_nanos, stats_usage_checkpoints.billing_charged_count, stats_usage_checkpoints.billing_unknown_count, stats_usage_checkpoints.image_count_sum, stats_usage_checkpoints.input_characters_sum, stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count, stats_usage_checkpoints.tps_excluded_attempt_count) IS NOT (excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count, excluded.recovery_known_request_count, excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum, excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count, excluded.successful_output_known_count, excluded.successful_duration_known_count, excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count, excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count, excluded.payg_cost_unknown_count, excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum, excluded.audio_duration_ms_sum, excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count);
END;

CREATE TRIGGER stats_usage_attempt_insert
AFTER INSERT ON target_attempt_observations
BEGIN
INSERT INTO stats_usage_checkpoints (source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count)
SELECT source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count
FROM stats_usage_attempt_source
WHERE source_id = NEW.id
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count) = (excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count, excluded.recovery_known_request_count, excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum, excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count, excluded.successful_output_known_count, excluded.successful_duration_known_count, excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count, excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count, excluded.payg_cost_unknown_count, excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum, excluded.audio_duration_ms_sum, excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count)
WHERE (stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label, stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count, stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count, stats_usage_checkpoints.recovery_known_request_count, stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count, stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known, stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known, stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known, stats_usage_checkpoints.cache_write_tokens_sum, stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum, stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum, stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum, stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count, stats_usage_checkpoints.successful_output_known_count, stats_usage_checkpoints.successful_duration_known_count, stats_usage_checkpoints.successful_output_sum, stats_usage_checkpoints.successful_duration_sum, stats_usage_checkpoints.last_used_at, stats_usage_checkpoints.cost_custom_nanos, stats_usage_checkpoints.cost_usd_unconverted_nanos, stats_usage_checkpoints.cost_known_count, stats_usage_checkpoints.cost_unknown_count, stats_usage_checkpoints.payg_cost_custom_nanos, stats_usage_checkpoints.payg_cost_usd_unconverted_nanos, stats_usage_checkpoints.payg_cost_known_count, stats_usage_checkpoints.payg_cost_unknown_count, stats_usage_checkpoints.billing_custom_nanos, stats_usage_checkpoints.billing_usd_unconverted_nanos, stats_usage_checkpoints.billing_charged_count, stats_usage_checkpoints.billing_unknown_count, stats_usage_checkpoints.image_count_sum, stats_usage_checkpoints.input_characters_sum, stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count, stats_usage_checkpoints.tps_excluded_attempt_count) IS NOT (excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count, excluded.recovery_known_request_count, excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum, excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count, excluded.successful_output_known_count, excluded.successful_duration_known_count, excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count, excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count, excluded.payg_cost_unknown_count, excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum, excluded.audio_duration_ms_sum, excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count);
DELETE FROM stats_usage_checkpoints
WHERE source_kind = 'run' AND source_id = NEW.run_id
  AND (scope, identity, bucket_start) NOT IN (
    SELECT s.scope, s.identity, s.bucket_start FROM stats_usage_run_source AS s WHERE s.source_id = NEW.run_id
  );
INSERT INTO stats_usage_checkpoints (source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count)
SELECT source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count
FROM stats_usage_run_source
WHERE source_id = NEW.run_id
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count) = (excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count, excluded.recovery_known_request_count, excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum, excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count, excluded.successful_output_known_count, excluded.successful_duration_known_count, excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count, excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count, excluded.payg_cost_unknown_count, excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum, excluded.audio_duration_ms_sum, excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count)
WHERE (stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label, stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count, stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count, stats_usage_checkpoints.recovery_known_request_count, stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count, stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known, stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known, stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known, stats_usage_checkpoints.cache_write_tokens_sum, stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum, stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum, stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum, stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count, stats_usage_checkpoints.successful_output_known_count, stats_usage_checkpoints.successful_duration_known_count, stats_usage_checkpoints.successful_output_sum, stats_usage_checkpoints.successful_duration_sum, stats_usage_checkpoints.last_used_at, stats_usage_checkpoints.cost_custom_nanos, stats_usage_checkpoints.cost_usd_unconverted_nanos, stats_usage_checkpoints.cost_known_count, stats_usage_checkpoints.cost_unknown_count, stats_usage_checkpoints.payg_cost_custom_nanos, stats_usage_checkpoints.payg_cost_usd_unconverted_nanos, stats_usage_checkpoints.payg_cost_known_count, stats_usage_checkpoints.payg_cost_unknown_count, stats_usage_checkpoints.billing_custom_nanos, stats_usage_checkpoints.billing_usd_unconverted_nanos, stats_usage_checkpoints.billing_charged_count, stats_usage_checkpoints.billing_unknown_count, stats_usage_checkpoints.image_count_sum, stats_usage_checkpoints.input_characters_sum, stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count, stats_usage_checkpoints.tps_excluded_attempt_count) IS NOT (excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count, excluded.recovery_known_request_count, excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum, excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count, excluded.successful_output_known_count, excluded.successful_duration_known_count, excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count, excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count, excluded.payg_cost_unknown_count, excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum, excluded.audio_duration_ms_sum, excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count);
END;

CREATE TRIGGER stats_usage_attempt_reclaim AFTER DELETE ON target_attempt_observations
BEGIN
    DELETE FROM stats_usage_checkpoints
    WHERE source_kind = 'attempt' AND source_id = OLD.id;
END;

CREATE TRIGGER stats_usage_attempt_update
AFTER UPDATE OF id, model_turn_id, run_id, backend_kind, provider_id, provider_name, worker_id, worker_name, engine_id, route_purpose, status, error_source, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, first_token_ms, duration_ms, image_count, input_characters, audio_duration_ms, cost_basis, cost_usd_nanos, cost_custom_nanos, billing_state, billing_usd_nanos, billing_custom_nanos ON target_attempt_observations
WHEN OLD.id IS NOT NEW.id
    OR OLD.model_turn_id IS NOT NEW.model_turn_id
    OR OLD.run_id IS NOT NEW.run_id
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
INSERT INTO stats_usage_checkpoints (source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count)
SELECT source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count
FROM stats_usage_attempt_source
WHERE source_id = NEW.id
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count) = (excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count, excluded.recovery_known_request_count, excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum, excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count, excluded.successful_output_known_count, excluded.successful_duration_known_count, excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count, excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count, excluded.payg_cost_unknown_count, excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum, excluded.audio_duration_ms_sum, excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count)
WHERE (stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label, stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count, stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count, stats_usage_checkpoints.recovery_known_request_count, stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count, stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known, stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known, stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known, stats_usage_checkpoints.cache_write_tokens_sum, stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum, stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum, stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum, stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count, stats_usage_checkpoints.successful_output_known_count, stats_usage_checkpoints.successful_duration_known_count, stats_usage_checkpoints.successful_output_sum, stats_usage_checkpoints.successful_duration_sum, stats_usage_checkpoints.last_used_at, stats_usage_checkpoints.cost_custom_nanos, stats_usage_checkpoints.cost_usd_unconverted_nanos, stats_usage_checkpoints.cost_known_count, stats_usage_checkpoints.cost_unknown_count, stats_usage_checkpoints.payg_cost_custom_nanos, stats_usage_checkpoints.payg_cost_usd_unconverted_nanos, stats_usage_checkpoints.payg_cost_known_count, stats_usage_checkpoints.payg_cost_unknown_count, stats_usage_checkpoints.billing_custom_nanos, stats_usage_checkpoints.billing_usd_unconverted_nanos, stats_usage_checkpoints.billing_charged_count, stats_usage_checkpoints.billing_unknown_count, stats_usage_checkpoints.image_count_sum, stats_usage_checkpoints.input_characters_sum, stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count, stats_usage_checkpoints.tps_excluded_attempt_count) IS NOT (excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count, excluded.recovery_known_request_count, excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum, excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count, excluded.successful_output_known_count, excluded.successful_duration_known_count, excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count, excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count, excluded.payg_cost_unknown_count, excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum, excluded.audio_duration_ms_sum, excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count);
DELETE FROM stats_usage_checkpoints
WHERE source_kind = 'run' AND source_id = NEW.run_id
  AND (scope, identity, bucket_start) NOT IN (
    SELECT s.scope, s.identity, s.bucket_start FROM stats_usage_run_source AS s WHERE s.source_id = NEW.run_id
  );
INSERT INTO stats_usage_checkpoints (source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count)
SELECT source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count
FROM stats_usage_run_source
WHERE source_id = NEW.run_id
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count) = (excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count, excluded.recovery_known_request_count, excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum, excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count, excluded.successful_output_known_count, excluded.successful_duration_known_count, excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count, excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count, excluded.payg_cost_unknown_count, excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum, excluded.audio_duration_ms_sum, excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count)
WHERE (stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label, stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count, stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count, stats_usage_checkpoints.recovery_known_request_count, stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count, stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known, stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known, stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known, stats_usage_checkpoints.cache_write_tokens_sum, stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum, stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum, stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum, stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count, stats_usage_checkpoints.successful_output_known_count, stats_usage_checkpoints.successful_duration_known_count, stats_usage_checkpoints.successful_output_sum, stats_usage_checkpoints.successful_duration_sum, stats_usage_checkpoints.last_used_at, stats_usage_checkpoints.cost_custom_nanos, stats_usage_checkpoints.cost_usd_unconverted_nanos, stats_usage_checkpoints.cost_known_count, stats_usage_checkpoints.cost_unknown_count, stats_usage_checkpoints.payg_cost_custom_nanos, stats_usage_checkpoints.payg_cost_usd_unconverted_nanos, stats_usage_checkpoints.payg_cost_known_count, stats_usage_checkpoints.payg_cost_unknown_count, stats_usage_checkpoints.billing_custom_nanos, stats_usage_checkpoints.billing_usd_unconverted_nanos, stats_usage_checkpoints.billing_charged_count, stats_usage_checkpoints.billing_unknown_count, stats_usage_checkpoints.image_count_sum, stats_usage_checkpoints.input_characters_sum, stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count, stats_usage_checkpoints.tps_excluded_attempt_count) IS NOT (excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count, excluded.recovery_known_request_count, excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum, excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count, excluded.successful_output_known_count, excluded.successful_duration_known_count, excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count, excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count, excluded.payg_cost_unknown_count, excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum, excluded.audio_duration_ms_sum, excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count);
END;

CREATE TRIGGER stats_usage_run_insert
AFTER INSERT ON inference_run_observations
BEGIN
INSERT INTO stats_usage_checkpoints (source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count)
SELECT source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count
FROM stats_usage_run_source
WHERE source_id = NEW.id
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count) = (excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count, excluded.recovery_known_request_count, excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum, excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count, excluded.successful_output_known_count, excluded.successful_duration_known_count, excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count, excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count, excluded.payg_cost_unknown_count, excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum, excluded.audio_duration_ms_sum, excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count)
WHERE (stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label, stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count, stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count, stats_usage_checkpoints.recovery_known_request_count, stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count, stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known, stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known, stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known, stats_usage_checkpoints.cache_write_tokens_sum, stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum, stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum, stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum, stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count, stats_usage_checkpoints.successful_output_known_count, stats_usage_checkpoints.successful_duration_known_count, stats_usage_checkpoints.successful_output_sum, stats_usage_checkpoints.successful_duration_sum, stats_usage_checkpoints.last_used_at, stats_usage_checkpoints.cost_custom_nanos, stats_usage_checkpoints.cost_usd_unconverted_nanos, stats_usage_checkpoints.cost_known_count, stats_usage_checkpoints.cost_unknown_count, stats_usage_checkpoints.payg_cost_custom_nanos, stats_usage_checkpoints.payg_cost_usd_unconverted_nanos, stats_usage_checkpoints.payg_cost_known_count, stats_usage_checkpoints.payg_cost_unknown_count, stats_usage_checkpoints.billing_custom_nanos, stats_usage_checkpoints.billing_usd_unconverted_nanos, stats_usage_checkpoints.billing_charged_count, stats_usage_checkpoints.billing_unknown_count, stats_usage_checkpoints.image_count_sum, stats_usage_checkpoints.input_characters_sum, stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count, stats_usage_checkpoints.tps_excluded_attempt_count) IS NOT (excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count, excluded.recovery_known_request_count, excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum, excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count, excluded.successful_output_known_count, excluded.successful_duration_known_count, excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count, excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count, excluded.payg_cost_unknown_count, excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum, excluded.audio_duration_ms_sum, excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count);
END;

CREATE TRIGGER stats_usage_run_reclaim AFTER DELETE ON inference_run_observations
BEGIN
    DELETE FROM stats_usage_checkpoints
    WHERE source_kind = 'run' AND source_id = OLD.id;
END;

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
  AND (scope, identity, bucket_start) NOT IN (
    SELECT s.scope, s.identity, s.bucket_start FROM stats_usage_run_source AS s WHERE s.source_id = NEW.id
  );
INSERT INTO stats_usage_checkpoints (source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count)
SELECT source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count
FROM stats_usage_run_source
WHERE source_id = NEW.id
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count) = (excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count, excluded.recovery_known_request_count, excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum, excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count, excluded.successful_output_known_count, excluded.successful_duration_known_count, excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count, excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count, excluded.payg_cost_unknown_count, excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum, excluded.audio_duration_ms_sum, excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count)
WHERE (stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label, stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count, stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count, stats_usage_checkpoints.recovery_known_request_count, stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count, stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known, stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known, stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known, stats_usage_checkpoints.cache_write_tokens_sum, stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum, stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum, stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum, stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count, stats_usage_checkpoints.successful_output_known_count, stats_usage_checkpoints.successful_duration_known_count, stats_usage_checkpoints.successful_output_sum, stats_usage_checkpoints.successful_duration_sum, stats_usage_checkpoints.last_used_at, stats_usage_checkpoints.cost_custom_nanos, stats_usage_checkpoints.cost_usd_unconverted_nanos, stats_usage_checkpoints.cost_known_count, stats_usage_checkpoints.cost_unknown_count, stats_usage_checkpoints.payg_cost_custom_nanos, stats_usage_checkpoints.payg_cost_usd_unconverted_nanos, stats_usage_checkpoints.payg_cost_known_count, stats_usage_checkpoints.payg_cost_unknown_count, stats_usage_checkpoints.billing_custom_nanos, stats_usage_checkpoints.billing_usd_unconverted_nanos, stats_usage_checkpoints.billing_charged_count, stats_usage_checkpoints.billing_unknown_count, stats_usage_checkpoints.image_count_sum, stats_usage_checkpoints.input_characters_sum, stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count, stats_usage_checkpoints.tps_excluded_attempt_count) IS NOT (excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count, excluded.recovery_known_request_count, excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum, excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count, excluded.successful_output_known_count, excluded.successful_duration_known_count, excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count, excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count, excluded.payg_cost_unknown_count, excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum, excluded.audio_duration_ms_sum, excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count);
END;

CREATE TRIGGER stats_usage_rejection_insert
AFTER INSERT ON rejected_request_observations
BEGIN
INSERT INTO stats_usage_checkpoints (source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count)
SELECT source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count
FROM stats_usage_rejection_source
WHERE source_id = NEW.id
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count) = (excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count, excluded.recovery_known_request_count, excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum, excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count, excluded.successful_output_known_count, excluded.successful_duration_known_count, excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count, excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count, excluded.payg_cost_unknown_count, excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum, excluded.audio_duration_ms_sum, excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count)
WHERE (stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label, stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count, stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count, stats_usage_checkpoints.recovery_known_request_count, stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count, stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known, stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known, stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known, stats_usage_checkpoints.cache_write_tokens_sum, stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum, stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum, stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum, stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count, stats_usage_checkpoints.successful_output_known_count, stats_usage_checkpoints.successful_duration_known_count, stats_usage_checkpoints.successful_output_sum, stats_usage_checkpoints.successful_duration_sum, stats_usage_checkpoints.last_used_at, stats_usage_checkpoints.cost_custom_nanos, stats_usage_checkpoints.cost_usd_unconverted_nanos, stats_usage_checkpoints.cost_known_count, stats_usage_checkpoints.cost_unknown_count, stats_usage_checkpoints.payg_cost_custom_nanos, stats_usage_checkpoints.payg_cost_usd_unconverted_nanos, stats_usage_checkpoints.payg_cost_known_count, stats_usage_checkpoints.payg_cost_unknown_count, stats_usage_checkpoints.billing_custom_nanos, stats_usage_checkpoints.billing_usd_unconverted_nanos, stats_usage_checkpoints.billing_charged_count, stats_usage_checkpoints.billing_unknown_count, stats_usage_checkpoints.image_count_sum, stats_usage_checkpoints.input_characters_sum, stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count, stats_usage_checkpoints.tps_excluded_attempt_count) IS NOT (excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count, excluded.recovery_known_request_count, excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum, excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count, excluded.successful_output_known_count, excluded.successful_duration_known_count, excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count, excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count, excluded.payg_cost_unknown_count, excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum, excluded.audio_duration_ms_sum, excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count);
END;

CREATE TRIGGER stats_usage_rejection_reclaim AFTER DELETE ON rejected_request_observations
BEGIN
    DELETE FROM stats_usage_checkpoints
    WHERE source_kind = 'rejection' AND source_id = OLD.id;
END;

CREATE TRIGGER stats_usage_rejection_update
AFTER UPDATE OF id, started_at, occurred_at, status_code, code ON rejected_request_observations
WHEN OLD.id IS NOT NEW.id
    OR OLD.started_at IS NOT NEW.started_at
    OR OLD.occurred_at IS NOT NEW.occurred_at
    OR OLD.status_code IS NOT NEW.status_code
    OR OLD.code IS NOT NEW.code
BEGIN
DELETE FROM stats_usage_checkpoints
WHERE source_kind = 'rejection' AND source_id = NEW.id
  AND (scope, identity, bucket_start) NOT IN (
    SELECT s.scope, s.identity, s.bucket_start FROM stats_usage_rejection_source AS s WHERE s.source_id = NEW.id
  );
INSERT INTO stats_usage_checkpoints (source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count)
SELECT source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count
FROM stats_usage_rejection_source
WHERE source_id = NEW.id
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count) = (excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count, excluded.recovery_known_request_count, excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum, excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count, excluded.successful_output_known_count, excluded.successful_duration_known_count, excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count, excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count, excluded.payg_cost_unknown_count, excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum, excluded.audio_duration_ms_sum, excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count)
WHERE (stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label, stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count, stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count, stats_usage_checkpoints.recovery_known_request_count, stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count, stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known, stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known, stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known, stats_usage_checkpoints.cache_write_tokens_sum, stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum, stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum, stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum, stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count, stats_usage_checkpoints.successful_output_known_count, stats_usage_checkpoints.successful_duration_known_count, stats_usage_checkpoints.successful_output_sum, stats_usage_checkpoints.successful_duration_sum, stats_usage_checkpoints.last_used_at, stats_usage_checkpoints.cost_custom_nanos, stats_usage_checkpoints.cost_usd_unconverted_nanos, stats_usage_checkpoints.cost_known_count, stats_usage_checkpoints.cost_unknown_count, stats_usage_checkpoints.payg_cost_custom_nanos, stats_usage_checkpoints.payg_cost_usd_unconverted_nanos, stats_usage_checkpoints.payg_cost_known_count, stats_usage_checkpoints.payg_cost_unknown_count, stats_usage_checkpoints.billing_custom_nanos, stats_usage_checkpoints.billing_usd_unconverted_nanos, stats_usage_checkpoints.billing_charged_count, stats_usage_checkpoints.billing_unknown_count, stats_usage_checkpoints.image_count_sum, stats_usage_checkpoints.input_characters_sum, stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count, stats_usage_checkpoints.tps_excluded_attempt_count) IS NOT (excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count, excluded.recovery_known_request_count, excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum, excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count, excluded.successful_output_known_count, excluded.successful_duration_known_count, excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count, excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count, excluded.payg_cost_unknown_count, excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum, excluded.audio_duration_ms_sum, excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count);
END;

-- Backfill existing attempt checkpoints (and buckets via stats_usage_delta trigger) if upgrading non-empty data.
INSERT INTO stats_usage_checkpoints (source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count)
SELECT source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count
FROM stats_usage_attempt_source
WHERE 1=1
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count) = (excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count, excluded.recovery_known_request_count, excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum, excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count, excluded.successful_output_known_count, excluded.successful_duration_known_count, excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count, excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count, excluded.payg_cost_unknown_count, excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum, excluded.audio_duration_ms_sum, excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count)
WHERE (stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label, stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count, stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count, stats_usage_checkpoints.recovery_known_request_count, stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count, stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known, stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known, stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known, stats_usage_checkpoints.cache_write_tokens_sum, stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum, stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum, stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum, stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count, stats_usage_checkpoints.successful_output_known_count, stats_usage_checkpoints.successful_duration_known_count, stats_usage_checkpoints.successful_output_sum, stats_usage_checkpoints.successful_duration_sum, stats_usage_checkpoints.last_used_at, stats_usage_checkpoints.cost_custom_nanos, stats_usage_checkpoints.cost_usd_unconverted_nanos, stats_usage_checkpoints.cost_known_count, stats_usage_checkpoints.cost_unknown_count, stats_usage_checkpoints.payg_cost_custom_nanos, stats_usage_checkpoints.payg_cost_usd_unconverted_nanos, stats_usage_checkpoints.payg_cost_known_count, stats_usage_checkpoints.payg_cost_unknown_count, stats_usage_checkpoints.billing_custom_nanos, stats_usage_checkpoints.billing_usd_unconverted_nanos, stats_usage_checkpoints.billing_charged_count, stats_usage_checkpoints.billing_unknown_count, stats_usage_checkpoints.image_count_sum, stats_usage_checkpoints.input_characters_sum, stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count, stats_usage_checkpoints.tps_excluded_attempt_count) IS NOT (excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count, excluded.recovery_known_request_count, excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum, excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count, excluded.successful_output_known_count, excluded.successful_duration_known_count, excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count, excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count, excluded.payg_cost_unknown_count, excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum, excluded.audio_duration_ms_sum, excluded.audio_duration_known_count, excluded.tps_excluded_attempt_count);
