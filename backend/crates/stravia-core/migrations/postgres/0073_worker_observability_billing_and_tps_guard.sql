-- Ticket 07: freeze route_purpose on turn/attempt observations, guard avg_output_tps
-- denominator & non-inference net-input tokens, and track tps_excluded_attempt_count.

ALTER TABLE model_turn_observations ADD COLUMN route_purpose TEXT
    CHECK (route_purpose IS NULL OR route_purpose IN ('inference', 'image_generation', 'web_search', 'audio_speech', 'audio_transcription'));

ALTER TABLE target_attempt_observations ADD COLUMN route_purpose TEXT
    CHECK (route_purpose IS NULL OR route_purpose IN ('inference', 'image_generation', 'web_search', 'audio_speech', 'audio_transcription'));

ALTER TABLE stats_usage_buckets
    ADD COLUMN tps_excluded_attempt_count BIGINT NOT NULL DEFAULT 0
    CHECK (tps_excluded_attempt_count >= 0);

ALTER TABLE stats_usage_checkpoints
    ADD COLUMN tps_excluded_attempt_count BIGINT NOT NULL DEFAULT 0
    CHECK (tps_excluded_attempt_count >= 0);

DROP VIEW IF EXISTS stats_usage_turn_source;
CREATE VIEW stats_usage_turn_source AS
SELECT
    'turn'::text AS source_kind,
    t.id AS source_id,
    'global'::text AS scope,
    ''::text AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    NULL::text AS entity_id,
    ''::text AS label,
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
UNION ALL
SELECT
    'turn'::text AS source_kind,
    t.id AS source_id,
    'model'::text AS scope,
    t.route_id AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    NULLIF(t.route_id, ''::text) AS entity_id,
    COALESCE(NULLIF(t.model_display_name, ''::text), t.route_id) AS label,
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
UNION ALL
SELECT
    'turn'::text AS source_kind,
    t.id AS source_id,
    'api_key'::text AS scope,
    COALESCE(t.api_key_id, ''::text) AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    t.api_key_id AS entity_id,
    COALESCE(NULLIF(t.api_key_name, ''::text), t.api_key_id, 'Unknown API Key'::text) AS label,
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
FROM model_turn_observations t;

DROP VIEW IF EXISTS stats_usage_attempt_source;
CREATE VIEW stats_usage_attempt_source AS
SELECT
    'attempt'::text AS source_kind,
    a.id AS source_id,
    'global'::text AS scope,
    ''::text AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    NULL::text AS entity_id,
    ''::text AS label,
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
)) <> 'inference') THEN CASE WHEN a.input_tokens > COALESCE(a.cache_read_tokens, (0)::bigint) THEN a.input_tokens - COALESCE(a.cache_read_tokens, (0)::bigint) ELSE (0)::bigint END ELSE (0)::bigint END AS input_tokens_sum,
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
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE (0)::bigint END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE (0)::bigint END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE (0)::bigint END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN a.reasoning_tokens ELSE (0)::bigint END AS reasoning_tokens_sum,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN 1 ELSE 0 END AS reasoning_tokens_known,
    0 AS duration_ms_sum,
    0 AS duration_ms_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.first_token_ms, (0)::bigint) ELSE (0)::bigint END AS first_token_ms_sum,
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
)) = 'inference' THEN COALESCE(a.output_tokens, (0)::bigint) ELSE (0)::bigint END AS successful_output_sum,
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
)) = 'inference' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN a.duration_ms ELSE (0)::bigint END AS successful_duration_sum,
    t.started_at AS last_used_at,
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
    'attempt'::text AS source_kind,
    a.id AS source_id,
    'model'::text AS scope,
    t.route_id AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    NULLIF(t.route_id, ''::text) AS entity_id,
    COALESCE(NULLIF(t.model_display_name, ''::text), t.route_id) AS label,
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
)) <> 'inference') THEN CASE WHEN a.input_tokens > COALESCE(a.cache_read_tokens, (0)::bigint) THEN a.input_tokens - COALESCE(a.cache_read_tokens, (0)::bigint) ELSE (0)::bigint END ELSE (0)::bigint END AS input_tokens_sum,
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
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE (0)::bigint END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE (0)::bigint END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE (0)::bigint END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN a.reasoning_tokens ELSE (0)::bigint END AS reasoning_tokens_sum,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN 1 ELSE 0 END AS reasoning_tokens_known,
    0 AS duration_ms_sum,
    0 AS duration_ms_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.first_token_ms, (0)::bigint) ELSE (0)::bigint END AS first_token_ms_sum,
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
)) = 'inference' THEN COALESCE(a.output_tokens, (0)::bigint) ELSE (0)::bigint END AS successful_output_sum,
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
)) = 'inference' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN a.duration_ms ELSE (0)::bigint END AS successful_duration_sum,
    t.started_at AS last_used_at,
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
    'attempt'::text AS source_kind,
    a.id AS source_id,
    'api_key'::text AS scope,
    COALESCE(t.api_key_id, ''::text) AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    t.api_key_id AS entity_id,
    COALESCE(NULLIF(t.api_key_name, ''::text), t.api_key_id, 'Unknown API Key'::text) AS label,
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
)) <> 'inference') THEN CASE WHEN a.input_tokens > COALESCE(a.cache_read_tokens, (0)::bigint) THEN a.input_tokens - COALESCE(a.cache_read_tokens, (0)::bigint) ELSE (0)::bigint END ELSE (0)::bigint END AS input_tokens_sum,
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
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE (0)::bigint END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE (0)::bigint END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE (0)::bigint END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN a.reasoning_tokens ELSE (0)::bigint END AS reasoning_tokens_sum,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN 1 ELSE 0 END AS reasoning_tokens_known,
    0 AS duration_ms_sum,
    0 AS duration_ms_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.first_token_ms, (0)::bigint) ELSE (0)::bigint END AS first_token_ms_sum,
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
)) = 'inference' THEN COALESCE(a.output_tokens, (0)::bigint) ELSE (0)::bigint END AS successful_output_sum,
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
)) = 'inference' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN a.duration_ms ELSE (0)::bigint END AS successful_duration_sum,
    t.started_at AS last_used_at,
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
    'attempt'::text AS source_kind,
    a.id AS source_id,
    'provider'::text AS scope,
    a.provider_id AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    NULLIF(a.provider_id, ''::text) AS entity_id,
    COALESCE(NULLIF(a.provider_name, ''::text), a.provider_id) AS label,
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
)) <> 'inference') THEN CASE WHEN a.input_tokens > COALESCE(a.cache_read_tokens, (0)::bigint) THEN a.input_tokens - COALESCE(a.cache_read_tokens, (0)::bigint) ELSE (0)::bigint END ELSE (0)::bigint END AS input_tokens_sum,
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
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE (0)::bigint END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE (0)::bigint END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE (0)::bigint END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN a.reasoning_tokens ELSE (0)::bigint END AS reasoning_tokens_sum,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN 1 ELSE 0 END AS reasoning_tokens_known,
    COALESCE(a.duration_ms, (0)::bigint) AS duration_ms_sum,
    CASE WHEN a.duration_ms IS NOT NULL THEN 1 ELSE 0 END AS duration_ms_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.first_token_ms, (0)::bigint) ELSE (0)::bigint END AS first_token_ms_sum,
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
)) = 'inference' THEN COALESCE(a.output_tokens, (0)::bigint) ELSE (0)::bigint END AS successful_output_sum,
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
)) = 'inference' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN a.duration_ms ELSE (0)::bigint END AS successful_duration_sum,
    t.started_at AS last_used_at,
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
    'attempt'::text AS source_kind,
    a.id AS source_id,
    'worker'::text AS scope,
    a.worker_id AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    NULLIF(a.worker_id, ''::text) AS entity_id,
    COALESCE(NULLIF(a.worker_name, ''::text), a.worker_id) AS label,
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
)) <> 'inference') THEN CASE WHEN a.input_tokens > COALESCE(a.cache_read_tokens, (0)::bigint) THEN a.input_tokens - COALESCE(a.cache_read_tokens, (0)::bigint) ELSE (0)::bigint END ELSE (0)::bigint END AS input_tokens_sum,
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
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE (0)::bigint END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE (0)::bigint END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE (0)::bigint END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN a.reasoning_tokens ELSE (0)::bigint END AS reasoning_tokens_sum,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN 1 ELSE 0 END AS reasoning_tokens_known,
    COALESCE(a.duration_ms, (0)::bigint) AS duration_ms_sum,
    CASE WHEN a.duration_ms IS NOT NULL THEN 1 ELSE 0 END AS duration_ms_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.first_token_ms, (0)::bigint) ELSE (0)::bigint END AS first_token_ms_sum,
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
)) = 'inference' THEN COALESCE(a.output_tokens, (0)::bigint) ELSE (0)::bigint END AS successful_output_sum,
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
)) = 'inference' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN a.duration_ms ELSE (0)::bigint END AS successful_duration_sum,
    t.started_at AS last_used_at,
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

DROP VIEW IF EXISTS stats_usage_run_source;
CREATE VIEW stats_usage_run_source AS
SELECT
    'run'::text AS source_kind,
    r.id AS source_id,
    'global'::text AS scope,
    ''::text AS identity,
    (r.started_at / 900000) * 900000 AS bucket_start,
    NULL::text AS entity_id,
    ''::text AS label,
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
    'run'::text AS source_kind,
    r.id AS source_id,
    'provider'::text AS scope,
    p.provider_id AS identity,
    (r.started_at / 900000) * 900000 AS bucket_start,
    NULLIF(p.provider_id, ''::text) AS entity_id,
    COALESCE(NULLIF(p.provider_name, ''::text), p.provider_id) AS label,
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
    'run'::text AS source_kind,
    r.id AS source_id,
    'worker'::text AS scope,
    w.worker_id AS identity,
    (r.started_at / 900000) * 900000 AS bucket_start,
    NULLIF(w.worker_id, ''::text) AS entity_id,
    COALESCE(NULLIF(w.worker_name, ''::text), w.worker_id) AS label,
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
    'run'::text AS source_kind,
    r.id AS source_id,
    'api_key'::text AS scope,
    i.api_key_id AS identity,
    (r.started_at / 900000) * 900000 AS bucket_start,
    i.api_key_id AS entity_id,
    COALESCE(NULLIF(i.api_key_name, ''::text), i.api_key_id) AS label,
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
  AND NOT r.rejected_before_target;

DROP VIEW IF EXISTS stats_usage_rejection_source;
CREATE VIEW stats_usage_rejection_source AS
SELECT
    'rejection'::text AS source_kind,
    r.id AS source_id,
    'global'::text AS scope,
    ''::text AS identity,
    (COALESCE(r.started_at, r.occurred_at) / 900000) * 900000 AS bucket_start,
    NULL::text AS entity_id,
    ''::text AS label,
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

CREATE OR REPLACE FUNCTION stats_usage_credit() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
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
    last_used_at = GREATEST(stats_usage_buckets.last_used_at, excluded.last_used_at);
    RETURN NEW;
END $$;

CREATE OR REPLACE FUNCTION stats_usage_debit() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
    source_present boolean;
BEGIN
    SELECT CASE OLD.source_kind
        WHEN 'attempt' THEN EXISTS (SELECT 1 FROM target_attempt_observations WHERE id = OLD.source_id)
        WHEN 'turn' THEN EXISTS (SELECT 1 FROM model_turn_observations WHERE id = OLD.source_id)
        WHEN 'run' THEN EXISTS (SELECT 1 FROM inference_run_observations WHERE id = OLD.source_id)
        ELSE EXISTS (SELECT 1 FROM rejected_request_observations WHERE id = OLD.source_id)
    END INTO source_present;
    IF source_present THEN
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
    END IF;
    RETURN OLD;
END $$;

CREATE OR REPLACE FUNCTION stats_usage_delta() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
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
    last_used_at = GREATEST(stats_usage_buckets.last_used_at, excluded.last_used_at);
    RETURN NEW;
END $$;

CREATE OR REPLACE FUNCTION stats_usage_turn_change() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        DELETE FROM stats_usage_checkpoints
        WHERE source_kind = 'turn' AND source_id = OLD.id;
        RETURN OLD;
    END IF;
    IF TG_OP = 'UPDATE' THEN
        DELETE FROM stats_usage_checkpoints
        WHERE source_kind = 'turn' AND source_id = NEW.id
          AND (scope, identity, bucket_start) NOT IN (
            SELECT s.scope, s.identity, s.bucket_start FROM stats_usage_turn_source AS s WHERE s.source_id = NEW.id
          );
    END IF;
INSERT INTO stats_usage_checkpoints (source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count)
SELECT source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count
FROM stats_usage_turn_source
WHERE source_id = NEW.id
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count) = (EXCLUDED.entity_id, EXCLUDED.label, EXCLUDED.request_count, EXCLUDED.terminal_request_count, EXCLUDED.failed_request_count, EXCLUDED.recovered_request_count, EXCLUDED.recovery_known_request_count, EXCLUDED.upstream_request_count, EXCLUDED.upstream_error_count, EXCLUDED.input_tokens_sum, EXCLUDED.input_tokens_known, EXCLUDED.output_tokens_sum, EXCLUDED.output_tokens_known, EXCLUDED.cache_read_tokens_sum, EXCLUDED.cache_read_tokens_known, EXCLUDED.cache_write_tokens_sum, EXCLUDED.cache_write_tokens_known, EXCLUDED.reasoning_tokens_sum, EXCLUDED.reasoning_tokens_known, EXCLUDED.duration_ms_sum, EXCLUDED.duration_ms_count, EXCLUDED.first_token_ms_sum, EXCLUDED.first_token_ms_count, EXCLUDED.successful_attempt_count, EXCLUDED.successful_output_known_count, EXCLUDED.successful_duration_known_count, EXCLUDED.successful_output_sum, EXCLUDED.successful_duration_sum, EXCLUDED.last_used_at, EXCLUDED.cost_custom_nanos, EXCLUDED.cost_usd_unconverted_nanos, EXCLUDED.cost_known_count, EXCLUDED.cost_unknown_count, EXCLUDED.payg_cost_custom_nanos, EXCLUDED.payg_cost_usd_unconverted_nanos, EXCLUDED.payg_cost_known_count, EXCLUDED.payg_cost_unknown_count, EXCLUDED.billing_custom_nanos, EXCLUDED.billing_usd_unconverted_nanos, EXCLUDED.billing_charged_count, EXCLUDED.billing_unknown_count, EXCLUDED.image_count_sum, EXCLUDED.input_characters_sum, EXCLUDED.audio_duration_ms_sum, EXCLUDED.audio_duration_known_count, EXCLUDED.tps_excluded_attempt_count)
WHERE (stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label, stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count, stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count, stats_usage_checkpoints.recovery_known_request_count, stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count, stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known, stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known, stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known, stats_usage_checkpoints.cache_write_tokens_sum, stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum, stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum, stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum, stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count, stats_usage_checkpoints.successful_output_known_count, stats_usage_checkpoints.successful_duration_known_count, stats_usage_checkpoints.successful_output_sum, stats_usage_checkpoints.successful_duration_sum, stats_usage_checkpoints.last_used_at, stats_usage_checkpoints.cost_custom_nanos, stats_usage_checkpoints.cost_usd_unconverted_nanos, stats_usage_checkpoints.cost_known_count, stats_usage_checkpoints.cost_unknown_count, stats_usage_checkpoints.payg_cost_custom_nanos, stats_usage_checkpoints.payg_cost_usd_unconverted_nanos, stats_usage_checkpoints.payg_cost_known_count, stats_usage_checkpoints.payg_cost_unknown_count, stats_usage_checkpoints.billing_custom_nanos, stats_usage_checkpoints.billing_usd_unconverted_nanos, stats_usage_checkpoints.billing_charged_count, stats_usage_checkpoints.billing_unknown_count, stats_usage_checkpoints.image_count_sum, stats_usage_checkpoints.input_characters_sum, stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count, stats_usage_checkpoints.tps_excluded_attempt_count) IS DISTINCT FROM (EXCLUDED.entity_id, EXCLUDED.label, EXCLUDED.request_count, EXCLUDED.terminal_request_count, EXCLUDED.failed_request_count, EXCLUDED.recovered_request_count, EXCLUDED.recovery_known_request_count, EXCLUDED.upstream_request_count, EXCLUDED.upstream_error_count, EXCLUDED.input_tokens_sum, EXCLUDED.input_tokens_known, EXCLUDED.output_tokens_sum, EXCLUDED.output_tokens_known, EXCLUDED.cache_read_tokens_sum, EXCLUDED.cache_read_tokens_known, EXCLUDED.cache_write_tokens_sum, EXCLUDED.cache_write_tokens_known, EXCLUDED.reasoning_tokens_sum, EXCLUDED.reasoning_tokens_known, EXCLUDED.duration_ms_sum, EXCLUDED.duration_ms_count, EXCLUDED.first_token_ms_sum, EXCLUDED.first_token_ms_count, EXCLUDED.successful_attempt_count, EXCLUDED.successful_output_known_count, EXCLUDED.successful_duration_known_count, EXCLUDED.successful_output_sum, EXCLUDED.successful_duration_sum, EXCLUDED.last_used_at, EXCLUDED.cost_custom_nanos, EXCLUDED.cost_usd_unconverted_nanos, EXCLUDED.cost_known_count, EXCLUDED.cost_unknown_count, EXCLUDED.payg_cost_custom_nanos, EXCLUDED.payg_cost_usd_unconverted_nanos, EXCLUDED.payg_cost_known_count, EXCLUDED.payg_cost_unknown_count, EXCLUDED.billing_custom_nanos, EXCLUDED.billing_usd_unconverted_nanos, EXCLUDED.billing_charged_count, EXCLUDED.billing_unknown_count, EXCLUDED.image_count_sum, EXCLUDED.input_characters_sum, EXCLUDED.audio_duration_ms_sum, EXCLUDED.audio_duration_known_count, EXCLUDED.tps_excluded_attempt_count);
    IF TG_OP = 'UPDATE' AND (OLD.route_id IS DISTINCT FROM NEW.route_id OR OLD.route_purpose IS DISTINCT FROM NEW.route_purpose) THEN
INSERT INTO stats_usage_checkpoints (source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count)
SELECT source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count
FROM stats_usage_attempt_source
WHERE source_id IN (SELECT a2.id FROM target_attempt_observations a2 WHERE a2.model_turn_id = NEW.id)
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count) = (EXCLUDED.entity_id, EXCLUDED.label, EXCLUDED.request_count, EXCLUDED.terminal_request_count, EXCLUDED.failed_request_count, EXCLUDED.recovered_request_count, EXCLUDED.recovery_known_request_count, EXCLUDED.upstream_request_count, EXCLUDED.upstream_error_count, EXCLUDED.input_tokens_sum, EXCLUDED.input_tokens_known, EXCLUDED.output_tokens_sum, EXCLUDED.output_tokens_known, EXCLUDED.cache_read_tokens_sum, EXCLUDED.cache_read_tokens_known, EXCLUDED.cache_write_tokens_sum, EXCLUDED.cache_write_tokens_known, EXCLUDED.reasoning_tokens_sum, EXCLUDED.reasoning_tokens_known, EXCLUDED.duration_ms_sum, EXCLUDED.duration_ms_count, EXCLUDED.first_token_ms_sum, EXCLUDED.first_token_ms_count, EXCLUDED.successful_attempt_count, EXCLUDED.successful_output_known_count, EXCLUDED.successful_duration_known_count, EXCLUDED.successful_output_sum, EXCLUDED.successful_duration_sum, EXCLUDED.last_used_at, EXCLUDED.cost_custom_nanos, EXCLUDED.cost_usd_unconverted_nanos, EXCLUDED.cost_known_count, EXCLUDED.cost_unknown_count, EXCLUDED.payg_cost_custom_nanos, EXCLUDED.payg_cost_usd_unconverted_nanos, EXCLUDED.payg_cost_known_count, EXCLUDED.payg_cost_unknown_count, EXCLUDED.billing_custom_nanos, EXCLUDED.billing_usd_unconverted_nanos, EXCLUDED.billing_charged_count, EXCLUDED.billing_unknown_count, EXCLUDED.image_count_sum, EXCLUDED.input_characters_sum, EXCLUDED.audio_duration_ms_sum, EXCLUDED.audio_duration_known_count, EXCLUDED.tps_excluded_attempt_count)
WHERE (stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label, stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count, stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count, stats_usage_checkpoints.recovery_known_request_count, stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count, stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known, stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known, stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known, stats_usage_checkpoints.cache_write_tokens_sum, stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum, stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum, stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum, stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count, stats_usage_checkpoints.successful_output_known_count, stats_usage_checkpoints.successful_duration_known_count, stats_usage_checkpoints.successful_output_sum, stats_usage_checkpoints.successful_duration_sum, stats_usage_checkpoints.last_used_at, stats_usage_checkpoints.cost_custom_nanos, stats_usage_checkpoints.cost_usd_unconverted_nanos, stats_usage_checkpoints.cost_known_count, stats_usage_checkpoints.cost_unknown_count, stats_usage_checkpoints.payg_cost_custom_nanos, stats_usage_checkpoints.payg_cost_usd_unconverted_nanos, stats_usage_checkpoints.payg_cost_known_count, stats_usage_checkpoints.payg_cost_unknown_count, stats_usage_checkpoints.billing_custom_nanos, stats_usage_checkpoints.billing_usd_unconverted_nanos, stats_usage_checkpoints.billing_charged_count, stats_usage_checkpoints.billing_unknown_count, stats_usage_checkpoints.image_count_sum, stats_usage_checkpoints.input_characters_sum, stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count, stats_usage_checkpoints.tps_excluded_attempt_count) IS DISTINCT FROM (EXCLUDED.entity_id, EXCLUDED.label, EXCLUDED.request_count, EXCLUDED.terminal_request_count, EXCLUDED.failed_request_count, EXCLUDED.recovered_request_count, EXCLUDED.recovery_known_request_count, EXCLUDED.upstream_request_count, EXCLUDED.upstream_error_count, EXCLUDED.input_tokens_sum, EXCLUDED.input_tokens_known, EXCLUDED.output_tokens_sum, EXCLUDED.output_tokens_known, EXCLUDED.cache_read_tokens_sum, EXCLUDED.cache_read_tokens_known, EXCLUDED.cache_write_tokens_sum, EXCLUDED.cache_write_tokens_known, EXCLUDED.reasoning_tokens_sum, EXCLUDED.reasoning_tokens_known, EXCLUDED.duration_ms_sum, EXCLUDED.duration_ms_count, EXCLUDED.first_token_ms_sum, EXCLUDED.first_token_ms_count, EXCLUDED.successful_attempt_count, EXCLUDED.successful_output_known_count, EXCLUDED.successful_duration_known_count, EXCLUDED.successful_output_sum, EXCLUDED.successful_duration_sum, EXCLUDED.last_used_at, EXCLUDED.cost_custom_nanos, EXCLUDED.cost_usd_unconverted_nanos, EXCLUDED.cost_known_count, EXCLUDED.cost_unknown_count, EXCLUDED.payg_cost_custom_nanos, EXCLUDED.payg_cost_usd_unconverted_nanos, EXCLUDED.payg_cost_known_count, EXCLUDED.payg_cost_unknown_count, EXCLUDED.billing_custom_nanos, EXCLUDED.billing_usd_unconverted_nanos, EXCLUDED.billing_charged_count, EXCLUDED.billing_unknown_count, EXCLUDED.image_count_sum, EXCLUDED.input_characters_sum, EXCLUDED.audio_duration_ms_sum, EXCLUDED.audio_duration_known_count, EXCLUDED.tps_excluded_attempt_count);
    END IF;
    RETURN NEW;
END $$;

CREATE OR REPLACE FUNCTION stats_usage_attempt_change() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        DELETE FROM stats_usage_checkpoints
        WHERE source_kind = 'attempt' AND source_id = OLD.id;
        RETURN OLD;
    END IF;
    PERFORM 1 FROM inference_run_observations WHERE id = NEW.run_id FOR UPDATE;
    IF TG_OP = 'UPDATE' THEN
        DELETE FROM stats_usage_checkpoints
        WHERE source_kind = 'attempt' AND source_id = NEW.id
          AND (scope, identity, bucket_start) NOT IN (
            SELECT s.scope, s.identity, s.bucket_start FROM stats_usage_attempt_source AS s WHERE s.source_id = NEW.id
          );
    END IF;
INSERT INTO stats_usage_checkpoints (source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count)
SELECT source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count
FROM stats_usage_attempt_source
WHERE source_id = NEW.id
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count) = (EXCLUDED.entity_id, EXCLUDED.label, EXCLUDED.request_count, EXCLUDED.terminal_request_count, EXCLUDED.failed_request_count, EXCLUDED.recovered_request_count, EXCLUDED.recovery_known_request_count, EXCLUDED.upstream_request_count, EXCLUDED.upstream_error_count, EXCLUDED.input_tokens_sum, EXCLUDED.input_tokens_known, EXCLUDED.output_tokens_sum, EXCLUDED.output_tokens_known, EXCLUDED.cache_read_tokens_sum, EXCLUDED.cache_read_tokens_known, EXCLUDED.cache_write_tokens_sum, EXCLUDED.cache_write_tokens_known, EXCLUDED.reasoning_tokens_sum, EXCLUDED.reasoning_tokens_known, EXCLUDED.duration_ms_sum, EXCLUDED.duration_ms_count, EXCLUDED.first_token_ms_sum, EXCLUDED.first_token_ms_count, EXCLUDED.successful_attempt_count, EXCLUDED.successful_output_known_count, EXCLUDED.successful_duration_known_count, EXCLUDED.successful_output_sum, EXCLUDED.successful_duration_sum, EXCLUDED.last_used_at, EXCLUDED.cost_custom_nanos, EXCLUDED.cost_usd_unconverted_nanos, EXCLUDED.cost_known_count, EXCLUDED.cost_unknown_count, EXCLUDED.payg_cost_custom_nanos, EXCLUDED.payg_cost_usd_unconverted_nanos, EXCLUDED.payg_cost_known_count, EXCLUDED.payg_cost_unknown_count, EXCLUDED.billing_custom_nanos, EXCLUDED.billing_usd_unconverted_nanos, EXCLUDED.billing_charged_count, EXCLUDED.billing_unknown_count, EXCLUDED.image_count_sum, EXCLUDED.input_characters_sum, EXCLUDED.audio_duration_ms_sum, EXCLUDED.audio_duration_known_count, EXCLUDED.tps_excluded_attempt_count)
WHERE (stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label, stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count, stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count, stats_usage_checkpoints.recovery_known_request_count, stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count, stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known, stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known, stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known, stats_usage_checkpoints.cache_write_tokens_sum, stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum, stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum, stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum, stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count, stats_usage_checkpoints.successful_output_known_count, stats_usage_checkpoints.successful_duration_known_count, stats_usage_checkpoints.successful_output_sum, stats_usage_checkpoints.successful_duration_sum, stats_usage_checkpoints.last_used_at, stats_usage_checkpoints.cost_custom_nanos, stats_usage_checkpoints.cost_usd_unconverted_nanos, stats_usage_checkpoints.cost_known_count, stats_usage_checkpoints.cost_unknown_count, stats_usage_checkpoints.payg_cost_custom_nanos, stats_usage_checkpoints.payg_cost_usd_unconverted_nanos, stats_usage_checkpoints.payg_cost_known_count, stats_usage_checkpoints.payg_cost_unknown_count, stats_usage_checkpoints.billing_custom_nanos, stats_usage_checkpoints.billing_usd_unconverted_nanos, stats_usage_checkpoints.billing_charged_count, stats_usage_checkpoints.billing_unknown_count, stats_usage_checkpoints.image_count_sum, stats_usage_checkpoints.input_characters_sum, stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count, stats_usage_checkpoints.tps_excluded_attempt_count) IS DISTINCT FROM (EXCLUDED.entity_id, EXCLUDED.label, EXCLUDED.request_count, EXCLUDED.terminal_request_count, EXCLUDED.failed_request_count, EXCLUDED.recovered_request_count, EXCLUDED.recovery_known_request_count, EXCLUDED.upstream_request_count, EXCLUDED.upstream_error_count, EXCLUDED.input_tokens_sum, EXCLUDED.input_tokens_known, EXCLUDED.output_tokens_sum, EXCLUDED.output_tokens_known, EXCLUDED.cache_read_tokens_sum, EXCLUDED.cache_read_tokens_known, EXCLUDED.cache_write_tokens_sum, EXCLUDED.cache_write_tokens_known, EXCLUDED.reasoning_tokens_sum, EXCLUDED.reasoning_tokens_known, EXCLUDED.duration_ms_sum, EXCLUDED.duration_ms_count, EXCLUDED.first_token_ms_sum, EXCLUDED.first_token_ms_count, EXCLUDED.successful_attempt_count, EXCLUDED.successful_output_known_count, EXCLUDED.successful_duration_known_count, EXCLUDED.successful_output_sum, EXCLUDED.successful_duration_sum, EXCLUDED.last_used_at, EXCLUDED.cost_custom_nanos, EXCLUDED.cost_usd_unconverted_nanos, EXCLUDED.cost_known_count, EXCLUDED.cost_unknown_count, EXCLUDED.payg_cost_custom_nanos, EXCLUDED.payg_cost_usd_unconverted_nanos, EXCLUDED.payg_cost_known_count, EXCLUDED.payg_cost_unknown_count, EXCLUDED.billing_custom_nanos, EXCLUDED.billing_usd_unconverted_nanos, EXCLUDED.billing_charged_count, EXCLUDED.billing_unknown_count, EXCLUDED.image_count_sum, EXCLUDED.input_characters_sum, EXCLUDED.audio_duration_ms_sum, EXCLUDED.audio_duration_known_count, EXCLUDED.tps_excluded_attempt_count);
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
    (entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count) = (EXCLUDED.entity_id, EXCLUDED.label, EXCLUDED.request_count, EXCLUDED.terminal_request_count, EXCLUDED.failed_request_count, EXCLUDED.recovered_request_count, EXCLUDED.recovery_known_request_count, EXCLUDED.upstream_request_count, EXCLUDED.upstream_error_count, EXCLUDED.input_tokens_sum, EXCLUDED.input_tokens_known, EXCLUDED.output_tokens_sum, EXCLUDED.output_tokens_known, EXCLUDED.cache_read_tokens_sum, EXCLUDED.cache_read_tokens_known, EXCLUDED.cache_write_tokens_sum, EXCLUDED.cache_write_tokens_known, EXCLUDED.reasoning_tokens_sum, EXCLUDED.reasoning_tokens_known, EXCLUDED.duration_ms_sum, EXCLUDED.duration_ms_count, EXCLUDED.first_token_ms_sum, EXCLUDED.first_token_ms_count, EXCLUDED.successful_attempt_count, EXCLUDED.successful_output_known_count, EXCLUDED.successful_duration_known_count, EXCLUDED.successful_output_sum, EXCLUDED.successful_duration_sum, EXCLUDED.last_used_at, EXCLUDED.cost_custom_nanos, EXCLUDED.cost_usd_unconverted_nanos, EXCLUDED.cost_known_count, EXCLUDED.cost_unknown_count, EXCLUDED.payg_cost_custom_nanos, EXCLUDED.payg_cost_usd_unconverted_nanos, EXCLUDED.payg_cost_known_count, EXCLUDED.payg_cost_unknown_count, EXCLUDED.billing_custom_nanos, EXCLUDED.billing_usd_unconverted_nanos, EXCLUDED.billing_charged_count, EXCLUDED.billing_unknown_count, EXCLUDED.image_count_sum, EXCLUDED.input_characters_sum, EXCLUDED.audio_duration_ms_sum, EXCLUDED.audio_duration_known_count, EXCLUDED.tps_excluded_attempt_count)
WHERE (stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label, stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count, stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count, stats_usage_checkpoints.recovery_known_request_count, stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count, stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known, stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known, stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known, stats_usage_checkpoints.cache_write_tokens_sum, stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum, stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum, stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum, stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count, stats_usage_checkpoints.successful_output_known_count, stats_usage_checkpoints.successful_duration_known_count, stats_usage_checkpoints.successful_output_sum, stats_usage_checkpoints.successful_duration_sum, stats_usage_checkpoints.last_used_at, stats_usage_checkpoints.cost_custom_nanos, stats_usage_checkpoints.cost_usd_unconverted_nanos, stats_usage_checkpoints.cost_known_count, stats_usage_checkpoints.cost_unknown_count, stats_usage_checkpoints.payg_cost_custom_nanos, stats_usage_checkpoints.payg_cost_usd_unconverted_nanos, stats_usage_checkpoints.payg_cost_known_count, stats_usage_checkpoints.payg_cost_unknown_count, stats_usage_checkpoints.billing_custom_nanos, stats_usage_checkpoints.billing_usd_unconverted_nanos, stats_usage_checkpoints.billing_charged_count, stats_usage_checkpoints.billing_unknown_count, stats_usage_checkpoints.image_count_sum, stats_usage_checkpoints.input_characters_sum, stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count, stats_usage_checkpoints.tps_excluded_attempt_count) IS DISTINCT FROM (EXCLUDED.entity_id, EXCLUDED.label, EXCLUDED.request_count, EXCLUDED.terminal_request_count, EXCLUDED.failed_request_count, EXCLUDED.recovered_request_count, EXCLUDED.recovery_known_request_count, EXCLUDED.upstream_request_count, EXCLUDED.upstream_error_count, EXCLUDED.input_tokens_sum, EXCLUDED.input_tokens_known, EXCLUDED.output_tokens_sum, EXCLUDED.output_tokens_known, EXCLUDED.cache_read_tokens_sum, EXCLUDED.cache_read_tokens_known, EXCLUDED.cache_write_tokens_sum, EXCLUDED.cache_write_tokens_known, EXCLUDED.reasoning_tokens_sum, EXCLUDED.reasoning_tokens_known, EXCLUDED.duration_ms_sum, EXCLUDED.duration_ms_count, EXCLUDED.first_token_ms_sum, EXCLUDED.first_token_ms_count, EXCLUDED.successful_attempt_count, EXCLUDED.successful_output_known_count, EXCLUDED.successful_duration_known_count, EXCLUDED.successful_output_sum, EXCLUDED.successful_duration_sum, EXCLUDED.last_used_at, EXCLUDED.cost_custom_nanos, EXCLUDED.cost_usd_unconverted_nanos, EXCLUDED.cost_known_count, EXCLUDED.cost_unknown_count, EXCLUDED.payg_cost_custom_nanos, EXCLUDED.payg_cost_usd_unconverted_nanos, EXCLUDED.payg_cost_known_count, EXCLUDED.payg_cost_unknown_count, EXCLUDED.billing_custom_nanos, EXCLUDED.billing_usd_unconverted_nanos, EXCLUDED.billing_charged_count, EXCLUDED.billing_unknown_count, EXCLUDED.image_count_sum, EXCLUDED.input_characters_sum, EXCLUDED.audio_duration_ms_sum, EXCLUDED.audio_duration_known_count, EXCLUDED.tps_excluded_attempt_count);
    RETURN NEW;
END $$;

CREATE OR REPLACE FUNCTION stats_usage_run_change() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        DELETE FROM stats_usage_checkpoints
        WHERE source_kind = 'run' AND source_id = OLD.id;
        RETURN OLD;
    END IF;
    IF TG_OP = 'UPDATE' THEN
        DELETE FROM stats_usage_checkpoints
        WHERE source_kind = 'run' AND source_id = NEW.id
          AND (scope, identity, bucket_start) NOT IN (
            SELECT s.scope, s.identity, s.bucket_start FROM stats_usage_run_source AS s WHERE s.source_id = NEW.id
          );
    END IF;
INSERT INTO stats_usage_checkpoints (source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count)
SELECT source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count
FROM stats_usage_run_source
WHERE source_id = NEW.id
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count) = (EXCLUDED.entity_id, EXCLUDED.label, EXCLUDED.request_count, EXCLUDED.terminal_request_count, EXCLUDED.failed_request_count, EXCLUDED.recovered_request_count, EXCLUDED.recovery_known_request_count, EXCLUDED.upstream_request_count, EXCLUDED.upstream_error_count, EXCLUDED.input_tokens_sum, EXCLUDED.input_tokens_known, EXCLUDED.output_tokens_sum, EXCLUDED.output_tokens_known, EXCLUDED.cache_read_tokens_sum, EXCLUDED.cache_read_tokens_known, EXCLUDED.cache_write_tokens_sum, EXCLUDED.cache_write_tokens_known, EXCLUDED.reasoning_tokens_sum, EXCLUDED.reasoning_tokens_known, EXCLUDED.duration_ms_sum, EXCLUDED.duration_ms_count, EXCLUDED.first_token_ms_sum, EXCLUDED.first_token_ms_count, EXCLUDED.successful_attempt_count, EXCLUDED.successful_output_known_count, EXCLUDED.successful_duration_known_count, EXCLUDED.successful_output_sum, EXCLUDED.successful_duration_sum, EXCLUDED.last_used_at, EXCLUDED.cost_custom_nanos, EXCLUDED.cost_usd_unconverted_nanos, EXCLUDED.cost_known_count, EXCLUDED.cost_unknown_count, EXCLUDED.payg_cost_custom_nanos, EXCLUDED.payg_cost_usd_unconverted_nanos, EXCLUDED.payg_cost_known_count, EXCLUDED.payg_cost_unknown_count, EXCLUDED.billing_custom_nanos, EXCLUDED.billing_usd_unconverted_nanos, EXCLUDED.billing_charged_count, EXCLUDED.billing_unknown_count, EXCLUDED.image_count_sum, EXCLUDED.input_characters_sum, EXCLUDED.audio_duration_ms_sum, EXCLUDED.audio_duration_known_count, EXCLUDED.tps_excluded_attempt_count)
WHERE (stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label, stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count, stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count, stats_usage_checkpoints.recovery_known_request_count, stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count, stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known, stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known, stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known, stats_usage_checkpoints.cache_write_tokens_sum, stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum, stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum, stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum, stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count, stats_usage_checkpoints.successful_output_known_count, stats_usage_checkpoints.successful_duration_known_count, stats_usage_checkpoints.successful_output_sum, stats_usage_checkpoints.successful_duration_sum, stats_usage_checkpoints.last_used_at, stats_usage_checkpoints.cost_custom_nanos, stats_usage_checkpoints.cost_usd_unconverted_nanos, stats_usage_checkpoints.cost_known_count, stats_usage_checkpoints.cost_unknown_count, stats_usage_checkpoints.payg_cost_custom_nanos, stats_usage_checkpoints.payg_cost_usd_unconverted_nanos, stats_usage_checkpoints.payg_cost_known_count, stats_usage_checkpoints.payg_cost_unknown_count, stats_usage_checkpoints.billing_custom_nanos, stats_usage_checkpoints.billing_usd_unconverted_nanos, stats_usage_checkpoints.billing_charged_count, stats_usage_checkpoints.billing_unknown_count, stats_usage_checkpoints.image_count_sum, stats_usage_checkpoints.input_characters_sum, stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count, stats_usage_checkpoints.tps_excluded_attempt_count) IS DISTINCT FROM (EXCLUDED.entity_id, EXCLUDED.label, EXCLUDED.request_count, EXCLUDED.terminal_request_count, EXCLUDED.failed_request_count, EXCLUDED.recovered_request_count, EXCLUDED.recovery_known_request_count, EXCLUDED.upstream_request_count, EXCLUDED.upstream_error_count, EXCLUDED.input_tokens_sum, EXCLUDED.input_tokens_known, EXCLUDED.output_tokens_sum, EXCLUDED.output_tokens_known, EXCLUDED.cache_read_tokens_sum, EXCLUDED.cache_read_tokens_known, EXCLUDED.cache_write_tokens_sum, EXCLUDED.cache_write_tokens_known, EXCLUDED.reasoning_tokens_sum, EXCLUDED.reasoning_tokens_known, EXCLUDED.duration_ms_sum, EXCLUDED.duration_ms_count, EXCLUDED.first_token_ms_sum, EXCLUDED.first_token_ms_count, EXCLUDED.successful_attempt_count, EXCLUDED.successful_output_known_count, EXCLUDED.successful_duration_known_count, EXCLUDED.successful_output_sum, EXCLUDED.successful_duration_sum, EXCLUDED.last_used_at, EXCLUDED.cost_custom_nanos, EXCLUDED.cost_usd_unconverted_nanos, EXCLUDED.cost_known_count, EXCLUDED.cost_unknown_count, EXCLUDED.payg_cost_custom_nanos, EXCLUDED.payg_cost_usd_unconverted_nanos, EXCLUDED.payg_cost_known_count, EXCLUDED.payg_cost_unknown_count, EXCLUDED.billing_custom_nanos, EXCLUDED.billing_usd_unconverted_nanos, EXCLUDED.billing_charged_count, EXCLUDED.billing_unknown_count, EXCLUDED.image_count_sum, EXCLUDED.input_characters_sum, EXCLUDED.audio_duration_ms_sum, EXCLUDED.audio_duration_known_count, EXCLUDED.tps_excluded_attempt_count);
    RETURN NEW;
END $$;

CREATE OR REPLACE FUNCTION stats_usage_rejection_change() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        DELETE FROM stats_usage_checkpoints
        WHERE source_kind = 'rejection' AND source_id = OLD.id;
        RETURN OLD;
    END IF;
    IF TG_OP = 'UPDATE' THEN
        DELETE FROM stats_usage_checkpoints
        WHERE source_kind = 'rejection' AND source_id = NEW.id
          AND (scope, identity, bucket_start) NOT IN (
            SELECT s.scope, s.identity, s.bucket_start FROM stats_usage_rejection_source AS s WHERE s.source_id = NEW.id
          );
    END IF;
INSERT INTO stats_usage_checkpoints (source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count)
SELECT source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count
FROM stats_usage_rejection_source
WHERE source_id = NEW.id
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count) = (EXCLUDED.entity_id, EXCLUDED.label, EXCLUDED.request_count, EXCLUDED.terminal_request_count, EXCLUDED.failed_request_count, EXCLUDED.recovered_request_count, EXCLUDED.recovery_known_request_count, EXCLUDED.upstream_request_count, EXCLUDED.upstream_error_count, EXCLUDED.input_tokens_sum, EXCLUDED.input_tokens_known, EXCLUDED.output_tokens_sum, EXCLUDED.output_tokens_known, EXCLUDED.cache_read_tokens_sum, EXCLUDED.cache_read_tokens_known, EXCLUDED.cache_write_tokens_sum, EXCLUDED.cache_write_tokens_known, EXCLUDED.reasoning_tokens_sum, EXCLUDED.reasoning_tokens_known, EXCLUDED.duration_ms_sum, EXCLUDED.duration_ms_count, EXCLUDED.first_token_ms_sum, EXCLUDED.first_token_ms_count, EXCLUDED.successful_attempt_count, EXCLUDED.successful_output_known_count, EXCLUDED.successful_duration_known_count, EXCLUDED.successful_output_sum, EXCLUDED.successful_duration_sum, EXCLUDED.last_used_at, EXCLUDED.cost_custom_nanos, EXCLUDED.cost_usd_unconverted_nanos, EXCLUDED.cost_known_count, EXCLUDED.cost_unknown_count, EXCLUDED.payg_cost_custom_nanos, EXCLUDED.payg_cost_usd_unconverted_nanos, EXCLUDED.payg_cost_known_count, EXCLUDED.payg_cost_unknown_count, EXCLUDED.billing_custom_nanos, EXCLUDED.billing_usd_unconverted_nanos, EXCLUDED.billing_charged_count, EXCLUDED.billing_unknown_count, EXCLUDED.image_count_sum, EXCLUDED.input_characters_sum, EXCLUDED.audio_duration_ms_sum, EXCLUDED.audio_duration_known_count, EXCLUDED.tps_excluded_attempt_count)
WHERE (stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label, stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count, stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count, stats_usage_checkpoints.recovery_known_request_count, stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count, stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known, stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known, stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known, stats_usage_checkpoints.cache_write_tokens_sum, stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum, stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum, stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum, stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count, stats_usage_checkpoints.successful_output_known_count, stats_usage_checkpoints.successful_duration_known_count, stats_usage_checkpoints.successful_output_sum, stats_usage_checkpoints.successful_duration_sum, stats_usage_checkpoints.last_used_at, stats_usage_checkpoints.cost_custom_nanos, stats_usage_checkpoints.cost_usd_unconverted_nanos, stats_usage_checkpoints.cost_known_count, stats_usage_checkpoints.cost_unknown_count, stats_usage_checkpoints.payg_cost_custom_nanos, stats_usage_checkpoints.payg_cost_usd_unconverted_nanos, stats_usage_checkpoints.payg_cost_known_count, stats_usage_checkpoints.payg_cost_unknown_count, stats_usage_checkpoints.billing_custom_nanos, stats_usage_checkpoints.billing_usd_unconverted_nanos, stats_usage_checkpoints.billing_charged_count, stats_usage_checkpoints.billing_unknown_count, stats_usage_checkpoints.image_count_sum, stats_usage_checkpoints.input_characters_sum, stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count, stats_usage_checkpoints.tps_excluded_attempt_count) IS DISTINCT FROM (EXCLUDED.entity_id, EXCLUDED.label, EXCLUDED.request_count, EXCLUDED.terminal_request_count, EXCLUDED.failed_request_count, EXCLUDED.recovered_request_count, EXCLUDED.recovery_known_request_count, EXCLUDED.upstream_request_count, EXCLUDED.upstream_error_count, EXCLUDED.input_tokens_sum, EXCLUDED.input_tokens_known, EXCLUDED.output_tokens_sum, EXCLUDED.output_tokens_known, EXCLUDED.cache_read_tokens_sum, EXCLUDED.cache_read_tokens_known, EXCLUDED.cache_write_tokens_sum, EXCLUDED.cache_write_tokens_known, EXCLUDED.reasoning_tokens_sum, EXCLUDED.reasoning_tokens_known, EXCLUDED.duration_ms_sum, EXCLUDED.duration_ms_count, EXCLUDED.first_token_ms_sum, EXCLUDED.first_token_ms_count, EXCLUDED.successful_attempt_count, EXCLUDED.successful_output_known_count, EXCLUDED.successful_duration_known_count, EXCLUDED.successful_output_sum, EXCLUDED.successful_duration_sum, EXCLUDED.last_used_at, EXCLUDED.cost_custom_nanos, EXCLUDED.cost_usd_unconverted_nanos, EXCLUDED.cost_known_count, EXCLUDED.cost_unknown_count, EXCLUDED.payg_cost_custom_nanos, EXCLUDED.payg_cost_usd_unconverted_nanos, EXCLUDED.payg_cost_known_count, EXCLUDED.payg_cost_unknown_count, EXCLUDED.billing_custom_nanos, EXCLUDED.billing_usd_unconverted_nanos, EXCLUDED.billing_charged_count, EXCLUDED.billing_unknown_count, EXCLUDED.image_count_sum, EXCLUDED.input_characters_sum, EXCLUDED.audio_duration_ms_sum, EXCLUDED.audio_duration_known_count, EXCLUDED.tps_excluded_attempt_count);
    RETURN NEW;
END $$;

DROP TRIGGER stats_usage_turn_update ON model_turn_observations;
CREATE TRIGGER stats_usage_turn_update
    AFTER UPDATE OF id, route_id, route_purpose, model_display_name, api_key_id, api_key_name, started_at, finished_at
    ON model_turn_observations
    FOR EACH ROW
    WHEN (
        OLD.id IS DISTINCT FROM NEW.id
        OR OLD.route_id IS DISTINCT FROM NEW.route_id
        OR OLD.route_purpose IS DISTINCT FROM NEW.route_purpose
        OR OLD.model_display_name IS DISTINCT FROM NEW.model_display_name
        OR OLD.api_key_id IS DISTINCT FROM NEW.api_key_id
        OR OLD.api_key_name IS DISTINCT FROM NEW.api_key_name
        OR OLD.started_at IS DISTINCT FROM NEW.started_at
        OR OLD.finished_at IS DISTINCT FROM NEW.finished_at
    )
    EXECUTE FUNCTION stats_usage_turn_change();

DROP TRIGGER stats_usage_attempt_update ON target_attempt_observations;
CREATE TRIGGER stats_usage_attempt_update
    AFTER UPDATE OF id, model_turn_id, run_id, backend_kind, provider_id, provider_name, worker_id, worker_name, engine_id, route_purpose, status, error_source, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, first_token_ms, duration_ms, image_count, input_characters, audio_duration_ms, cost_basis, cost_usd_nanos, cost_custom_nanos, billing_state, billing_usd_nanos, billing_custom_nanos
    ON target_attempt_observations
    FOR EACH ROW
    WHEN (
        (old.id IS DISTINCT FROM new.id)
        OR (old.model_turn_id IS DISTINCT FROM new.model_turn_id)
        OR (old.run_id IS DISTINCT FROM new.run_id)
        OR (old.backend_kind IS DISTINCT FROM new.backend_kind)
        OR (old.provider_id IS DISTINCT FROM new.provider_id)
        OR (old.provider_name IS DISTINCT FROM new.provider_name)
        OR (old.worker_id IS DISTINCT FROM new.worker_id)
        OR (old.worker_name IS DISTINCT FROM new.worker_name)
        OR (old.engine_id IS DISTINCT FROM new.engine_id)
        OR (old.route_purpose IS DISTINCT FROM new.route_purpose)
        OR (old.status IS DISTINCT FROM new.status)
        OR (old.error_source IS DISTINCT FROM new.error_source)
        OR (old.input_tokens IS DISTINCT FROM new.input_tokens)
        OR (old.output_tokens IS DISTINCT FROM new.output_tokens)
        OR (old.cache_read_tokens IS DISTINCT FROM new.cache_read_tokens)
        OR (old.cache_write_tokens IS DISTINCT FROM new.cache_write_tokens)
        OR (old.reasoning_tokens IS DISTINCT FROM new.reasoning_tokens)
        OR (old.first_token_ms IS DISTINCT FROM new.first_token_ms)
        OR (old.duration_ms IS DISTINCT FROM new.duration_ms)
        OR (old.image_count IS DISTINCT FROM new.image_count)
        OR (old.input_characters IS DISTINCT FROM new.input_characters)
        OR (old.audio_duration_ms IS DISTINCT FROM new.audio_duration_ms)
        OR (old.cost_basis IS DISTINCT FROM new.cost_basis)
        OR (old.cost_usd_nanos IS DISTINCT FROM new.cost_usd_nanos)
        OR (old.cost_custom_nanos IS DISTINCT FROM new.cost_custom_nanos)
        OR (old.billing_state IS DISTINCT FROM new.billing_state)
        OR (old.billing_usd_nanos IS DISTINCT FROM new.billing_usd_nanos)
        OR (old.billing_custom_nanos IS DISTINCT FROM new.billing_custom_nanos)
    )
    EXECUTE FUNCTION stats_usage_attempt_change();

-- Backfill existing attempt checkpoints (and buckets via stats_usage_delta trigger) if upgrading non-empty data.
INSERT INTO stats_usage_checkpoints (source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count)
SELECT source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count
FROM stats_usage_attempt_source
WHERE TRUE
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (entity_id, label, request_count, terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count) = (EXCLUDED.entity_id, EXCLUDED.label, EXCLUDED.request_count, EXCLUDED.terminal_request_count, EXCLUDED.failed_request_count, EXCLUDED.recovered_request_count, EXCLUDED.recovery_known_request_count, EXCLUDED.upstream_request_count, EXCLUDED.upstream_error_count, EXCLUDED.input_tokens_sum, EXCLUDED.input_tokens_known, EXCLUDED.output_tokens_sum, EXCLUDED.output_tokens_known, EXCLUDED.cache_read_tokens_sum, EXCLUDED.cache_read_tokens_known, EXCLUDED.cache_write_tokens_sum, EXCLUDED.cache_write_tokens_known, EXCLUDED.reasoning_tokens_sum, EXCLUDED.reasoning_tokens_known, EXCLUDED.duration_ms_sum, EXCLUDED.duration_ms_count, EXCLUDED.first_token_ms_sum, EXCLUDED.first_token_ms_count, EXCLUDED.successful_attempt_count, EXCLUDED.successful_output_known_count, EXCLUDED.successful_duration_known_count, EXCLUDED.successful_output_sum, EXCLUDED.successful_duration_sum, EXCLUDED.last_used_at, EXCLUDED.cost_custom_nanos, EXCLUDED.cost_usd_unconverted_nanos, EXCLUDED.cost_known_count, EXCLUDED.cost_unknown_count, EXCLUDED.payg_cost_custom_nanos, EXCLUDED.payg_cost_usd_unconverted_nanos, EXCLUDED.payg_cost_known_count, EXCLUDED.payg_cost_unknown_count, EXCLUDED.billing_custom_nanos, EXCLUDED.billing_usd_unconverted_nanos, EXCLUDED.billing_charged_count, EXCLUDED.billing_unknown_count, EXCLUDED.image_count_sum, EXCLUDED.input_characters_sum, EXCLUDED.audio_duration_ms_sum, EXCLUDED.audio_duration_known_count, EXCLUDED.tps_excluded_attempt_count)
WHERE (stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label, stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count, stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count, stats_usage_checkpoints.recovery_known_request_count, stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count, stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known, stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known, stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known, stats_usage_checkpoints.cache_write_tokens_sum, stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum, stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum, stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum, stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count, stats_usage_checkpoints.successful_output_known_count, stats_usage_checkpoints.successful_duration_known_count, stats_usage_checkpoints.successful_output_sum, stats_usage_checkpoints.successful_duration_sum, stats_usage_checkpoints.last_used_at, stats_usage_checkpoints.cost_custom_nanos, stats_usage_checkpoints.cost_usd_unconverted_nanos, stats_usage_checkpoints.cost_known_count, stats_usage_checkpoints.cost_unknown_count, stats_usage_checkpoints.payg_cost_custom_nanos, stats_usage_checkpoints.payg_cost_usd_unconverted_nanos, stats_usage_checkpoints.payg_cost_known_count, stats_usage_checkpoints.payg_cost_unknown_count, stats_usage_checkpoints.billing_custom_nanos, stats_usage_checkpoints.billing_usd_unconverted_nanos, stats_usage_checkpoints.billing_charged_count, stats_usage_checkpoints.billing_unknown_count, stats_usage_checkpoints.image_count_sum, stats_usage_checkpoints.input_characters_sum, stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count, stats_usage_checkpoints.tps_excluded_attempt_count) IS DISTINCT FROM (EXCLUDED.entity_id, EXCLUDED.label, EXCLUDED.request_count, EXCLUDED.terminal_request_count, EXCLUDED.failed_request_count, EXCLUDED.recovered_request_count, EXCLUDED.recovery_known_request_count, EXCLUDED.upstream_request_count, EXCLUDED.upstream_error_count, EXCLUDED.input_tokens_sum, EXCLUDED.input_tokens_known, EXCLUDED.output_tokens_sum, EXCLUDED.output_tokens_known, EXCLUDED.cache_read_tokens_sum, EXCLUDED.cache_read_tokens_known, EXCLUDED.cache_write_tokens_sum, EXCLUDED.cache_write_tokens_known, EXCLUDED.reasoning_tokens_sum, EXCLUDED.reasoning_tokens_known, EXCLUDED.duration_ms_sum, EXCLUDED.duration_ms_count, EXCLUDED.first_token_ms_sum, EXCLUDED.first_token_ms_count, EXCLUDED.successful_attempt_count, EXCLUDED.successful_output_known_count, EXCLUDED.successful_duration_known_count, EXCLUDED.successful_output_sum, EXCLUDED.successful_duration_sum, EXCLUDED.last_used_at, EXCLUDED.cost_custom_nanos, EXCLUDED.cost_usd_unconverted_nanos, EXCLUDED.cost_known_count, EXCLUDED.cost_unknown_count, EXCLUDED.payg_cost_custom_nanos, EXCLUDED.payg_cost_usd_unconverted_nanos, EXCLUDED.payg_cost_known_count, EXCLUDED.payg_cost_unknown_count, EXCLUDED.billing_custom_nanos, EXCLUDED.billing_usd_unconverted_nanos, EXCLUDED.billing_charged_count, EXCLUDED.billing_unknown_count, EXCLUDED.image_count_sum, EXCLUDED.input_characters_sum, EXCLUDED.audio_duration_ms_sum, EXCLUDED.audio_duration_known_count, EXCLUDED.tps_excluded_attempt_count);
