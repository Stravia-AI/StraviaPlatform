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

-- Update project_spend triggers to prefer request-time project_id snapshot over live api_keys.project_id.
DROP TRIGGER IF EXISTS project_spend_credit_insert;
DROP TRIGGER IF EXISTS project_spend_credit_update;

CREATE TRIGGER project_spend_credit_insert AFTER INSERT ON target_attempt_observations
WHEN NEW.billing_state = 'charged'
BEGIN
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
        strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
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
END;

CREATE TRIGGER project_spend_credit_update AFTER UPDATE OF billing_state ON target_attempt_observations
WHEN NEW.billing_state = 'charged' AND OLD.billing_state IS NOT 'charged'
BEGIN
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
        strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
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
END;

-- Rebuild stats source views with `project` scope / filter_scope.
DROP VIEW IF EXISTS stats_usage_turn_source;
DROP VIEW IF EXISTS stats_usage_attempt_source;
DROP VIEW IF EXISTS stats_usage_run_source;
DROP VIEW IF EXISTS stats_model_breakdown_turn_source;
DROP VIEW IF EXISTS stats_model_breakdown_attempt_source;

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
FROM model_turn_observations t
UNION ALL
SELECT
    'turn' AS source_kind,
    t.id AS source_id,
    'project' AS scope,
    t.project_id AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    t.project_id AS entity_id,
    COALESCE(NULLIF(t.project_name, ''), (SELECT p.name FROM projects p WHERE p.id = t.project_id), t.project_id) AS label,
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
WHERE t.project_id IS NOT NULL AND t.project_id <> '';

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
WHERE a.backend_kind = 'worker'
UNION ALL
SELECT
    'attempt' AS source_kind,
    a.id AS source_id,
    'project' AS scope,
    COALESCE(NULLIF(a.project_id, ''), t.project_id) AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    COALESCE(NULLIF(a.project_id, ''), t.project_id) AS entity_id,
    COALESCE(NULLIF(t.project_name, ''), (SELECT p.name FROM projects p WHERE p.id = COALESCE(NULLIF(a.project_id, ''), t.project_id)), COALESCE(NULLIF(a.project_id, ''), t.project_id)) AS label,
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

WHERE COALESCE(NULLIF(a.project_id, ''), t.project_id) IS NOT NULL AND COALESCE(NULLIF(a.project_id, ''), t.project_id) <> '';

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
  AND r.rejected_before_target = 0
UNION ALL
SELECT
    'run' AS source_kind,
    r.id AS source_id,
    'project' AS scope,
    i.project_id AS identity,
    (r.started_at / 900000) * 900000 AS bucket_start,
    i.project_id AS entity_id,
    COALESCE(NULLIF(i.project_name, ''), (SELECT p.name FROM projects p WHERE p.id = i.project_id), i.project_id) AS label,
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
  AND r.rejected_before_target = 0;

CREATE VIEW stats_model_breakdown_turn_source AS
SELECT
    'turn' AS source_kind,
    t.id AS source_id,
    'api_key' AS filter_scope,
    t.api_key_id AS filter_id,
    'route' AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    '' AS provider_id,
    t.route_id AS model_key,
    COALESCE(NULLIF(t.model_display_name, ''), t.route_id) AS label,
    1 AS request_count,
    0 AS input_tokens_sum,
    0 AS input_tokens_known,
    0 AS output_tokens_sum,
    0 AS output_tokens_known,
    0 AS cache_read_tokens_sum,
    0 AS cache_read_tokens_known,
    0 AS cache_write_tokens_sum,
    0 AS cache_write_tokens_known
FROM model_turn_observations t
WHERE t.api_key_id IS NOT NULL AND t.api_key_id <> ''
  AND t.route_id <> ''
UNION ALL
SELECT
    'turn' AS source_kind,
    t.id AS source_id,
    'project' AS filter_scope,
    t.project_id AS filter_id,
    'route' AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    '' AS provider_id,
    t.route_id AS model_key,
    COALESCE(NULLIF(t.model_display_name, ''), t.route_id) AS label,
    1 AS request_count,
    0 AS input_tokens_sum,
    0 AS input_tokens_known,
    0 AS output_tokens_sum,
    0 AS output_tokens_known,
    0 AS cache_read_tokens_sum,
    0 AS cache_read_tokens_known,
    0 AS cache_write_tokens_sum,
    0 AS cache_write_tokens_known
FROM model_turn_observations t
WHERE t.project_id IS NOT NULL AND t.project_id <> ''
  AND t.route_id <> '';

CREATE VIEW stats_model_breakdown_attempt_source AS
SELECT
    'attempt' AS source_kind,
    a.id AS source_id,
    'provider' AS filter_scope,
    a.provider_id AS filter_id,
    'upstream' AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    a.provider_id AS provider_id,
    a.upstream_model AS model_key,
    a.upstream_model AS label,
    1 AS request_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS input_tokens_known,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known
FROM target_attempt_observations a
JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE (a.status = 'completed' OR (a.status = 'failed' AND a.error_source = 'upstream'))
  AND a.backend_kind = 'provider' AND a.provider_id IS NOT NULL AND a.provider_id <> '' AND a.upstream_model <> ''
UNION ALL
SELECT
    'attempt' AS source_kind,
    a.id AS source_id,
    'provider' AS filter_scope,
    a.provider_id AS filter_id,
    'route' AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    '' AS provider_id,
    t.route_id AS model_key,
    COALESCE(NULLIF(t.model_display_name, ''), t.route_id) AS label,
    1 AS request_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS input_tokens_known,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known
FROM target_attempt_observations a
JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE (a.status = 'completed' OR (a.status = 'failed' AND a.error_source = 'upstream'))
  AND a.backend_kind = 'provider' AND a.provider_id IS NOT NULL AND a.provider_id <> '' AND t.route_id <> ''
UNION ALL
SELECT
    'attempt' AS source_kind,
    a.id AS source_id,
    'worker' AS filter_scope,
    a.worker_id AS filter_id,
    'upstream' AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    a.worker_id AS provider_id,
    a.upstream_model AS model_key,
    a.upstream_model AS label,
    1 AS request_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS input_tokens_known,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known
FROM target_attempt_observations a
JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE (a.status = 'completed' OR (a.status = 'failed' AND a.error_source = 'upstream'))
  AND a.backend_kind = 'worker' AND a.worker_id IS NOT NULL AND a.worker_id <> '' AND a.upstream_model <> ''
UNION ALL
SELECT
    'attempt' AS source_kind,
    a.id AS source_id,
    'worker' AS filter_scope,
    a.worker_id AS filter_id,
    'route' AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    '' AS provider_id,
    t.route_id AS model_key,
    COALESCE(NULLIF(t.model_display_name, ''), t.route_id) AS label,
    1 AS request_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS input_tokens_known,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known
FROM target_attempt_observations a
JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE (a.status = 'completed' OR (a.status = 'failed' AND a.error_source = 'upstream'))
  AND a.backend_kind = 'worker' AND a.worker_id IS NOT NULL AND a.worker_id <> '' AND t.route_id <> ''
UNION ALL
SELECT
    'attempt' AS source_kind,
    a.id AS source_id,
    'api_key' AS filter_scope,
    t.api_key_id AS filter_id,
    'upstream' AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    CASE WHEN a.backend_kind = 'worker' THEN a.worker_id ELSE a.provider_id END AS provider_id,
    a.upstream_model AS model_key,
    a.upstream_model AS label,
    1 AS request_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS input_tokens_known,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known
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
    'attempt' AS source_kind,
    a.id AS source_id,
    'api_key' AS filter_scope,
    t.api_key_id AS filter_id,
    'route' AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    '' AS provider_id,
    t.route_id AS model_key,
    COALESCE(NULLIF(t.model_display_name, ''), t.route_id) AS label,
    0 AS request_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS input_tokens_known,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known
FROM target_attempt_observations a
JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE a.status = 'completed'
  AND t.api_key_id IS NOT NULL AND t.api_key_id <> ''
  AND t.route_id <> ''
UNION ALL
SELECT
    'attempt' AS source_kind,
    a.id AS source_id,
    'project' AS filter_scope,
    COALESCE(NULLIF(a.project_id, ''), t.project_id) AS filter_id,
    'upstream' AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    CASE WHEN a.backend_kind = 'worker' THEN a.worker_id ELSE a.provider_id END AS provider_id,
    a.upstream_model AS model_key,
    a.upstream_model AS label,
    1 AS request_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS input_tokens_known,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known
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
    'attempt' AS source_kind,
    a.id AS source_id,
    'project' AS filter_scope,
    COALESCE(NULLIF(a.project_id, ''), t.project_id) AS filter_id,
    'route' AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    '' AS provider_id,
    t.route_id AS model_key,
    COALESCE(NULLIF(t.model_display_name, ''), t.route_id) AS label,
    0 AS request_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS input_tokens_known,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known
FROM target_attempt_observations a
JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE a.status = 'completed'
  AND COALESCE(NULLIF(a.project_id, ''), t.project_id) IS NOT NULL AND COALESCE(NULLIF(a.project_id, ''), t.project_id) <> ''
  AND t.route_id <> '';

-- Refresh update/insert triggers to watch `project_id` / `project_name`.
DROP TRIGGER IF EXISTS stats_usage_turn_update;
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

DROP TRIGGER IF EXISTS stats_usage_attempt_update;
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

DROP TRIGGER IF EXISTS stats_model_breakdown_turn_insert;
CREATE TRIGGER stats_model_breakdown_turn_insert
AFTER INSERT ON model_turn_observations
WHEN ((NEW.api_key_id IS NOT NULL AND NEW.api_key_id <> '') OR (NEW.project_id IS NOT NULL AND NEW.project_id <> '')) AND NEW.route_id <> ''
BEGIN
    INSERT INTO stats_model_breakdown_checkpoints (
        source_kind, source_id, filter_scope, filter_id, model_kind,
        bucket_start, provider_id, model_key, label, request_count,
        input_tokens_sum, input_tokens_known,
        output_tokens_sum, output_tokens_known,
        cache_read_tokens_sum, cache_read_tokens_known,
        cache_write_tokens_sum, cache_write_tokens_known
    )
    SELECT
        source_kind, source_id, filter_scope, filter_id, model_kind,
        bucket_start, provider_id, model_key, label, request_count,
        input_tokens_sum, input_tokens_known,
        output_tokens_sum, output_tokens_known,
        cache_read_tokens_sum, cache_read_tokens_known,
        cache_write_tokens_sum, cache_write_tokens_known
    FROM stats_model_breakdown_turn_source
    WHERE source_id = NEW.id
    ON CONFLICT (source_kind, source_id, filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) DO UPDATE SET
        label = excluded.label,
        request_count = excluded.request_count
    WHERE stats_model_breakdown_checkpoints.label IS NOT excluded.label
       OR stats_model_breakdown_checkpoints.request_count IS NOT excluded.request_count;
END;

DROP TRIGGER IF EXISTS stats_model_breakdown_turn_update;
CREATE TRIGGER stats_model_breakdown_turn_update
AFTER UPDATE OF id, route_id, model_display_name, api_key_id, project_id, started_at ON model_turn_observations
WHEN OLD.id IS NOT NEW.id
  OR OLD.route_id IS NOT NEW.route_id
  OR OLD.model_display_name IS NOT NEW.model_display_name
  OR OLD.api_key_id IS NOT NEW.api_key_id
  OR OLD.project_id IS NOT NEW.project_id
  OR OLD.started_at IS NOT NEW.started_at
BEGIN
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
    INSERT INTO stats_model_breakdown_checkpoints (
        source_kind, source_id, filter_scope, filter_id, model_kind,
        bucket_start, provider_id, model_key, label, request_count,
        input_tokens_sum, input_tokens_known,
        output_tokens_sum, output_tokens_known,
        cache_read_tokens_sum, cache_read_tokens_known,
        cache_write_tokens_sum, cache_write_tokens_known
    )
    SELECT
        source_kind, source_id, filter_scope, filter_id, model_kind,
        bucket_start, provider_id, model_key, label, request_count,
        input_tokens_sum, input_tokens_known,
        output_tokens_sum, output_tokens_known,
        cache_read_tokens_sum, cache_read_tokens_known,
        cache_write_tokens_sum, cache_write_tokens_known
    FROM stats_model_breakdown_turn_source
    WHERE source_id = NEW.id
    ON CONFLICT (source_kind, source_id, filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) DO UPDATE SET
        label = excluded.label,
        request_count = excluded.request_count
    WHERE stats_model_breakdown_checkpoints.label IS NOT excluded.label
       OR stats_model_breakdown_checkpoints.request_count IS NOT excluded.request_count;
END;

DROP TRIGGER IF EXISTS stats_model_breakdown_attempt_update;
CREATE TRIGGER stats_model_breakdown_attempt_update
AFTER UPDATE OF id, model_turn_id, project_id, backend_kind, provider_id, worker_id, upstream_model, status, error_source, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens ON target_attempt_observations
WHEN OLD.id IS NOT NEW.id
  OR OLD.model_turn_id IS NOT NEW.model_turn_id
  OR OLD.project_id IS NOT NEW.project_id
  OR OLD.backend_kind IS NOT NEW.backend_kind
  OR OLD.provider_id IS NOT NEW.provider_id
  OR OLD.worker_id IS NOT NEW.worker_id
  OR OLD.upstream_model IS NOT NEW.upstream_model
  OR OLD.status IS NOT NEW.status
  OR OLD.error_source IS NOT NEW.error_source
  OR OLD.input_tokens IS NOT NEW.input_tokens
  OR OLD.output_tokens IS NOT NEW.output_tokens
  OR OLD.cache_read_tokens IS NOT NEW.cache_read_tokens
  OR OLD.cache_write_tokens IS NOT NEW.cache_write_tokens
BEGIN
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
    INSERT INTO stats_model_breakdown_checkpoints (
        source_kind, source_id, filter_scope, filter_id, model_kind,
        bucket_start, provider_id, model_key, label, request_count,
        input_tokens_sum, input_tokens_known,
        output_tokens_sum, output_tokens_known,
        cache_read_tokens_sum, cache_read_tokens_known,
        cache_write_tokens_sum, cache_write_tokens_known
    )
    SELECT
        source_kind, source_id, filter_scope, filter_id, model_kind,
        bucket_start, provider_id, model_key, label, request_count,
        input_tokens_sum, input_tokens_known,
        output_tokens_sum, output_tokens_known,
        cache_read_tokens_sum, cache_read_tokens_known,
        cache_write_tokens_sum, cache_write_tokens_known
    FROM stats_model_breakdown_attempt_source
    WHERE source_id = NEW.id
    ON CONFLICT (source_kind, source_id, filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) DO UPDATE SET
        label = excluded.label,
        request_count = excluded.request_count,
        input_tokens_sum = excluded.input_tokens_sum,
        input_tokens_known = excluded.input_tokens_known,
        output_tokens_sum = excluded.output_tokens_sum,
        output_tokens_known = excluded.output_tokens_known,
        cache_read_tokens_sum = excluded.cache_read_tokens_sum,
        cache_read_tokens_known = excluded.cache_read_tokens_known,
        cache_write_tokens_sum = excluded.cache_write_tokens_sum,
        cache_write_tokens_known = excluded.cache_write_tokens_known
    WHERE stats_model_breakdown_checkpoints.label IS NOT excluded.label
       OR stats_model_breakdown_checkpoints.request_count IS NOT excluded.request_count
       OR stats_model_breakdown_checkpoints.input_tokens_sum IS NOT excluded.input_tokens_sum
       OR stats_model_breakdown_checkpoints.input_tokens_known IS NOT excluded.input_tokens_known
       OR stats_model_breakdown_checkpoints.output_tokens_sum IS NOT excluded.output_tokens_sum
       OR stats_model_breakdown_checkpoints.output_tokens_known IS NOT excluded.output_tokens_known
       OR stats_model_breakdown_checkpoints.cache_read_tokens_sum IS NOT excluded.cache_read_tokens_sum
       OR stats_model_breakdown_checkpoints.cache_read_tokens_known IS NOT excluded.cache_read_tokens_known
       OR stats_model_breakdown_checkpoints.cache_write_tokens_sum IS NOT excluded.cache_write_tokens_sum
       OR stats_model_breakdown_checkpoints.cache_write_tokens_known IS NOT excluded.cache_write_tokens_known;
END;
