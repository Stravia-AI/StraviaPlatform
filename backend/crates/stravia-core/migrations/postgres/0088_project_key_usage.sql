-- Keep key identity unchanged, partition the additional scope by request-time project.
-- As in 0083, the ordinary credit/delta/debit triggers own all bucket arithmetic.
-- Only the API key branches emit a second row; run availability has no key report columns.
DROP VIEW stats_usage_turn_source;
DROP VIEW stats_usage_attempt_source;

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
    CASE WHEN dimensions.scoped = 1 THEN 'project_api_key:' || t.project_id ELSE 'api_key' END AS scope,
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
FROM model_turn_observations t
CROSS JOIN (SELECT 0 AS scoped UNION ALL SELECT 1) dimensions
WHERE dimensions.scoped = 0 OR t.project_id <> ''
UNION ALL
SELECT
    'turn'::text AS source_kind,
    t.id AS source_id,
    'project'::text AS scope,
    t.project_id AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    t.project_id AS entity_id,
    COALESCE(NULLIF(t.project_name, ''::text), (SELECT p.name FROM projects p WHERE p.id = t.project_id), t.project_id) AS label,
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
WHERE t.project_id IS NOT NULL AND t.project_id <> ''::text;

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
    CASE WHEN dimensions.scoped = 1 THEN 'project_api_key:' || COALESCE(NULLIF(a.project_id, ''), t.project_id) ELSE 'api_key' END AS scope,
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
CROSS JOIN (SELECT 0 AS scoped UNION ALL SELECT 1) dimensions
WHERE dimensions.scoped = 0 OR COALESCE(NULLIF(a.project_id, ''), t.project_id) <> ''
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
WHERE a.backend_kind = 'worker'
UNION ALL
SELECT
    'attempt'::text AS source_kind,
    a.id AS source_id,
    'project'::text AS scope,
    COALESCE(NULLIF(a.project_id, ''::text), t.project_id) AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    COALESCE(NULLIF(a.project_id, ''::text), t.project_id) AS entity_id,
    COALESCE(NULLIF(t.project_name, ''::text), (SELECT p.name FROM projects p WHERE p.id = COALESCE(NULLIF(a.project_id, ''::text), t.project_id)), COALESCE(NULLIF(a.project_id, ''::text), t.project_id)) AS label,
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

WHERE COALESCE(NULLIF(a.project_id, ''::text), t.project_id) IS NOT NULL AND COALESCE(NULLIF(a.project_id, ''::text), t.project_id) <> ''::text;

-- The startup hook copied retained pairs in committed batches before this cutover.
DROP TABLE IF EXISTS project_key_usage_cursor;
