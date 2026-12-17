-- Persist request-time `project_id` snapshots on observation tables, prefer
-- snapshot attribution in `project_spend` triggers, and emit `project` scope
-- rows into `stats_usage_buckets` and `stats_model_breakdown_buckets`.

ALTER TABLE interaction_observations ADD COLUMN project_id TEXT;
ALTER TABLE interaction_observations ADD COLUMN project_name TEXT;
CREATE INDEX idx_interaction_observations_project_id ON interaction_observations (project_id);

ALTER TABLE model_turn_observations ADD COLUMN project_id TEXT;
ALTER TABLE model_turn_observations ADD COLUMN project_name TEXT;
CREATE INDEX idx_model_turn_observations_project_id ON model_turn_observations (project_id);

ALTER TABLE target_attempt_observations ADD COLUMN project_id TEXT;

ALTER TABLE rejected_request_observations ADD COLUMN project_id TEXT;
ALTER TABLE rejected_request_observations ADD COLUMN project_name TEXT;
CREATE INDEX idx_rejected_request_observations_project_id ON rejected_request_observations (project_id);

-- Update project_spend trigger function to prefer request-time project_id snapshot over live api_keys.project_id.
CREATE OR REPLACE FUNCTION project_spend_credit() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.billing_state = 'charged'
        AND (TG_OP = 'INSERT' OR OLD.billing_state IS DISTINCT FROM 'charged') THEN
        INSERT INTO project_spend (
            project_id,
            spent_custom_nanos,
            spent_usd_unconverted_nanos,
            reset_at,
            updated_at
        )
        SELECT
            COALESCE(NULLIF(NEW.project_id, ''), NULLIF(t.project_id, ''), k.project_id),
            CASE WHEN NEW.billing_custom_nanos IS NOT NULL THEN NEW.billing_custom_nanos ELSE 0 END,
            CASE WHEN NEW.billing_custom_nanos IS NULL THEN COALESCE(NEW.billing_usd_nanos, 0) ELSE 0 END,
            NULL,
            to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS"Z"')
        FROM model_turn_observations t
        LEFT JOIN api_keys k ON k.id = t.api_key_id
        WHERE t.id = NEW.model_turn_id
          AND COALESCE(NULLIF(NEW.project_id, ''), NULLIF(t.project_id, ''), k.project_id) IS NOT NULL
          AND EXISTS (
              SELECT 1 FROM projects p
              WHERE p.id = COALESCE(NULLIF(NEW.project_id, ''), NULLIF(t.project_id, ''), k.project_id)
          )
        ON CONFLICT(project_id) DO UPDATE SET
            spent_custom_nanos = project_spend.spent_custom_nanos + excluded.spent_custom_nanos,
            spent_usd_unconverted_nanos = project_spend.spent_usd_unconverted_nanos + excluded.spent_usd_unconverted_nanos,
            updated_at = excluded.updated_at;
    END IF;
    RETURN NEW;
END $$;

-- Rebuild stats source views with `project` scope / filter_scope.
DROP VIEW IF EXISTS stats_usage_turn_source;
DROP VIEW IF EXISTS stats_usage_attempt_source;
DROP VIEW IF EXISTS stats_usage_run_source;
DROP VIEW IF EXISTS stats_model_breakdown_turn_source;
DROP VIEW IF EXISTS stats_model_breakdown_attempt_source;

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
FROM model_turn_observations t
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
  AND NOT r.rejected_before_target
UNION ALL
SELECT
    'run'::text AS source_kind,
    r.id AS source_id,
    'project'::text AS scope,
    i.project_id AS identity,
    (r.started_at / 900000) * 900000 AS bucket_start,
    i.project_id AS entity_id,
    COALESCE(NULLIF(i.project_name, ''::text), (SELECT p.name FROM projects p WHERE p.id = i.project_id), i.project_id) AS label,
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
WHERE i.project_id IS NOT NULL AND i.project_id <> ''
  AND r.status IN ('completed','failed','waiting_client','superseded')
  AND r.finished_at IS NOT NULL
  AND (r.failure_json IS NOT NULL OR COALESCE(r.terminal_reason,'') NOT IN ('cancelled','client_disconnected','websocket_delivery_dropped','request_aborted'))
  AND NOT r.rejected_before_target;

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
    1::BIGINT AS request_count,
    0::BIGINT AS input_tokens_sum,
    0::BIGINT AS input_tokens_known,
    0::BIGINT AS output_tokens_sum,
    0::BIGINT AS output_tokens_known,
    0::BIGINT AS cache_read_tokens_sum,
    0::BIGINT AS cache_read_tokens_known,
    0::BIGINT AS cache_write_tokens_sum,
    0::BIGINT AS cache_write_tokens_known
FROM model_turn_observations t
WHERE t.api_key_id IS NOT NULL AND t.api_key_id <> ''
  AND t.route_id <> ''
UNION ALL
SELECT
    'turn'::TEXT AS source_kind,
    t.id AS source_id,
    'project'::TEXT AS filter_scope,
    t.project_id AS filter_id,
    'route'::TEXT AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    ''::TEXT AS provider_id,
    t.route_id AS model_key,
    COALESCE(NULLIF(t.model_display_name, ''), t.route_id) AS label,
    1::BIGINT AS request_count,
    0::BIGINT AS input_tokens_sum,
    0::BIGINT AS input_tokens_known,
    0::BIGINT AS output_tokens_sum,
    0::BIGINT AS output_tokens_known,
    0::BIGINT AS cache_read_tokens_sum,
    0::BIGINT AS cache_read_tokens_known,
    0::BIGINT AS cache_write_tokens_sum,
    0::BIGINT AS cache_write_tokens_known
FROM model_turn_observations t
WHERE t.project_id IS NOT NULL AND t.project_id <> ''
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
    1::BIGINT AS request_count,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END)::BIGINT AS input_tokens_sum,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS input_tokens_known,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END)::BIGINT AS output_tokens_sum,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS output_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END)::BIGINT AS cache_read_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_read_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END)::BIGINT AS cache_write_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_write_tokens_known
FROM target_attempt_observations a
JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE (a.status = 'completed' OR (a.status = 'failed' AND a.error_source = 'upstream'))
  AND a.backend_kind = 'provider' AND a.provider_id IS NOT NULL AND a.provider_id <> '' AND a.upstream_model <> ''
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
    1::BIGINT AS request_count,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END)::BIGINT AS input_tokens_sum,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS input_tokens_known,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END)::BIGINT AS output_tokens_sum,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS output_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END)::BIGINT AS cache_read_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_read_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END)::BIGINT AS cache_write_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_write_tokens_known
FROM target_attempt_observations a
JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE (a.status = 'completed' OR (a.status = 'failed' AND a.error_source = 'upstream'))
  AND a.backend_kind = 'provider' AND a.provider_id IS NOT NULL AND a.provider_id <> '' AND t.route_id <> ''
UNION ALL
SELECT
    'attempt'::TEXT AS source_kind,
    a.id AS source_id,
    'worker'::TEXT AS filter_scope,
    a.worker_id AS filter_id,
    'upstream'::TEXT AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    a.worker_id AS provider_id,
    a.upstream_model AS model_key,
    a.upstream_model AS label,
    1::BIGINT AS request_count,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END)::BIGINT AS input_tokens_sum,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS input_tokens_known,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END)::BIGINT AS output_tokens_sum,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS output_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END)::BIGINT AS cache_read_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_read_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END)::BIGINT AS cache_write_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_write_tokens_known
FROM target_attempt_observations a
JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE (a.status = 'completed' OR (a.status = 'failed' AND a.error_source = 'upstream'))
  AND a.backend_kind = 'worker' AND a.worker_id IS NOT NULL AND a.worker_id <> '' AND a.upstream_model <> ''
UNION ALL
SELECT
    'attempt'::TEXT AS source_kind,
    a.id AS source_id,
    'worker'::TEXT AS filter_scope,
    a.worker_id AS filter_id,
    'route'::TEXT AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    ''::TEXT AS provider_id,
    t.route_id AS model_key,
    COALESCE(NULLIF(t.model_display_name, ''), t.route_id) AS label,
    1::BIGINT AS request_count,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END)::BIGINT AS input_tokens_sum,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS input_tokens_known,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END)::BIGINT AS output_tokens_sum,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS output_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END)::BIGINT AS cache_read_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_read_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END)::BIGINT AS cache_write_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_write_tokens_known
FROM target_attempt_observations a
JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE (a.status = 'completed' OR (a.status = 'failed' AND a.error_source = 'upstream'))
  AND a.backend_kind = 'worker' AND a.worker_id IS NOT NULL AND a.worker_id <> '' AND t.route_id <> ''
UNION ALL
SELECT
    'attempt'::TEXT AS source_kind,
    a.id AS source_id,
    'api_key'::TEXT AS filter_scope,
    t.api_key_id AS filter_id,
    'upstream'::TEXT AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    CASE WHEN a.backend_kind = 'worker' THEN a.worker_id ELSE a.provider_id END AS provider_id,
    a.upstream_model AS model_key,
    a.upstream_model AS label,
    1::BIGINT AS request_count,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END)::BIGINT AS input_tokens_sum,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS input_tokens_known,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END)::BIGINT AS output_tokens_sum,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS output_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END)::BIGINT AS cache_read_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_read_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END)::BIGINT AS cache_write_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_write_tokens_known
FROM target_attempt_observations a
JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE (a.status = 'completed' OR (a.status = 'failed' AND a.error_source = 'upstream'))
  AND (
      (a.backend_kind = 'provider' AND a.provider_id IS NOT NULL AND a.provider_id <> '')
      OR (a.backend_kind = 'worker' AND a.worker_id IS NOT NULL AND a.worker_id <> '')
  )
  AND a.upstream_model <> ''
  AND t.api_key_id IS NOT NULL AND t.api_key_id <> ''
UNION ALL
SELECT
    'attempt'::TEXT AS source_kind,
    a.id AS source_id,
    'api_key'::TEXT AS filter_scope,
    t.api_key_id AS filter_id,
    'route'::TEXT AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    ''::TEXT AS provider_id,
    t.route_id AS model_key,
    COALESCE(NULLIF(t.model_display_name, ''), t.route_id) AS label,
    0::BIGINT AS request_count,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END)::BIGINT AS input_tokens_sum,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS input_tokens_known,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END)::BIGINT AS output_tokens_sum,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS output_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END)::BIGINT AS cache_read_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_read_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END)::BIGINT AS cache_write_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_write_tokens_known
FROM target_attempt_observations a
JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE a.status = 'completed'
  AND t.api_key_id IS NOT NULL AND t.api_key_id <> ''
  AND t.route_id <> ''
UNION ALL
SELECT
    'attempt'::TEXT AS source_kind,
    a.id AS source_id,
    'project'::TEXT AS filter_scope,
    COALESCE(NULLIF(a.project_id, ''), t.project_id) AS filter_id,
    'upstream'::TEXT AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    CASE WHEN a.backend_kind = 'worker' THEN a.worker_id ELSE a.provider_id END AS provider_id,
    a.upstream_model AS model_key,
    a.upstream_model AS label,
    1::BIGINT AS request_count,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END)::BIGINT AS input_tokens_sum,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS input_tokens_known,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END)::BIGINT AS output_tokens_sum,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS output_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END)::BIGINT AS cache_read_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_read_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END)::BIGINT AS cache_write_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_write_tokens_known
FROM target_attempt_observations a
JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE (a.status = 'completed' OR (a.status = 'failed' AND a.error_source = 'upstream'))
  AND (
      (a.backend_kind = 'provider' AND a.provider_id IS NOT NULL AND a.provider_id <> '')
      OR (a.backend_kind = 'worker' AND a.worker_id IS NOT NULL AND a.worker_id <> '')
  )
  AND a.upstream_model <> ''
  AND COALESCE(NULLIF(a.project_id, ''), t.project_id) IS NOT NULL AND COALESCE(NULLIF(a.project_id, ''), t.project_id) <> ''
UNION ALL
SELECT
    'attempt'::TEXT AS source_kind,
    a.id AS source_id,
    'project'::TEXT AS filter_scope,
    COALESCE(NULLIF(a.project_id, ''), t.project_id) AS filter_id,
    'route'::TEXT AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    ''::TEXT AS provider_id,
    t.route_id AS model_key,
    COALESCE(NULLIF(t.model_display_name, ''), t.route_id) AS label,
    0::BIGINT AS request_count,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END)::BIGINT AS input_tokens_sum,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS input_tokens_known,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END)::BIGINT AS output_tokens_sum,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS output_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END)::BIGINT AS cache_read_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_read_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END)::BIGINT AS cache_write_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_write_tokens_known
FROM target_attempt_observations a
JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE a.status = 'completed'
  AND COALESCE(NULLIF(a.project_id, ''), t.project_id) IS NOT NULL AND COALESCE(NULLIF(a.project_id, ''), t.project_id) <> ''
  AND t.route_id <> '';

-- Refresh update/insert triggers to watch `project_id` / `project_name`.
DROP TRIGGER stats_usage_turn_update ON model_turn_observations;
CREATE TRIGGER stats_usage_turn_update
    AFTER UPDATE OF id, route_id, route_purpose, model_display_name, api_key_id, api_key_name, project_id, project_name, started_at, finished_at
    ON model_turn_observations
    FOR EACH ROW
    WHEN (
        OLD.id IS DISTINCT FROM NEW.id
        OR OLD.route_id IS DISTINCT FROM NEW.route_id
        OR OLD.route_purpose IS DISTINCT FROM NEW.route_purpose
        OR OLD.model_display_name IS DISTINCT FROM NEW.model_display_name
        OR OLD.api_key_id IS DISTINCT FROM NEW.api_key_id
        OR OLD.api_key_name IS DISTINCT FROM NEW.api_key_name
        OR OLD.project_id IS DISTINCT FROM NEW.project_id
        OR OLD.project_name IS DISTINCT FROM NEW.project_name
        OR OLD.started_at IS DISTINCT FROM NEW.started_at
        OR OLD.finished_at IS DISTINCT FROM NEW.finished_at
    )
    EXECUTE FUNCTION stats_usage_turn_change();

DROP TRIGGER stats_usage_attempt_update ON target_attempt_observations;
CREATE TRIGGER stats_usage_attempt_update
    AFTER UPDATE OF id, model_turn_id, run_id, project_id, backend_kind, provider_id, provider_name, worker_id, worker_name, engine_id, route_purpose, status, error_source, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, first_token_ms, duration_ms, image_count, input_characters, audio_duration_ms, cost_basis, cost_usd_nanos, cost_custom_nanos, billing_state, billing_usd_nanos, billing_custom_nanos
    ON target_attempt_observations
    FOR EACH ROW
    WHEN (
        (old.id IS DISTINCT FROM new.id)
        OR (old.model_turn_id IS DISTINCT FROM new.model_turn_id)
        OR (old.run_id IS DISTINCT FROM new.run_id)
        OR (old.project_id IS DISTINCT FROM new.project_id)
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

DROP TRIGGER stats_model_breakdown_turn_insert ON model_turn_observations;
CREATE TRIGGER stats_model_breakdown_turn_insert
    AFTER INSERT ON model_turn_observations
    FOR EACH ROW
    WHEN (
        ((NEW.api_key_id IS NOT NULL AND NEW.api_key_id <> '') OR (NEW.project_id IS NOT NULL AND NEW.project_id <> ''))
        AND NEW.route_id <> ''
    )
    EXECUTE FUNCTION stats_model_breakdown_turn_refresh();

DROP TRIGGER stats_model_breakdown_turn_update ON model_turn_observations;
CREATE TRIGGER stats_model_breakdown_turn_update
    AFTER UPDATE OF id, route_id, model_display_name, api_key_id, project_id, started_at
    ON model_turn_observations
    FOR EACH ROW
    WHEN (
        OLD.id IS DISTINCT FROM NEW.id
        OR OLD.route_id IS DISTINCT FROM NEW.route_id
        OR OLD.model_display_name IS DISTINCT FROM NEW.model_display_name
        OR OLD.api_key_id IS DISTINCT FROM NEW.api_key_id
        OR OLD.project_id IS DISTINCT FROM NEW.project_id
        OR OLD.started_at IS DISTINCT FROM NEW.started_at
    )
    EXECUTE FUNCTION stats_model_breakdown_turn_refresh();

DROP TRIGGER stats_model_breakdown_attempt_update ON target_attempt_observations;
CREATE TRIGGER stats_model_breakdown_attempt_update
    AFTER UPDATE OF id, model_turn_id, project_id, backend_kind, provider_id, worker_id, upstream_model, status, error_source, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens
    ON target_attempt_observations
    FOR EACH ROW
    WHEN (
        OLD.id IS DISTINCT FROM NEW.id
        OR OLD.model_turn_id IS DISTINCT FROM NEW.model_turn_id
        OR OLD.project_id IS DISTINCT FROM NEW.project_id
        OR OLD.backend_kind IS DISTINCT FROM NEW.backend_kind
        OR OLD.provider_id IS DISTINCT FROM NEW.provider_id
        OR OLD.worker_id IS DISTINCT FROM NEW.worker_id
        OR OLD.upstream_model IS DISTINCT FROM NEW.upstream_model
        OR OLD.status IS DISTINCT FROM NEW.status
        OR OLD.error_source IS DISTINCT FROM NEW.error_source
        OR OLD.input_tokens IS DISTINCT FROM NEW.input_tokens
        OR OLD.output_tokens IS DISTINCT FROM NEW.output_tokens
        OR OLD.cache_read_tokens IS DISTINCT FROM NEW.cache_read_tokens
        OR OLD.cache_write_tokens IS DISTINCT FROM NEW.cache_write_tokens
    )
    EXECUTE FUNCTION stats_model_breakdown_attempt_refresh();
