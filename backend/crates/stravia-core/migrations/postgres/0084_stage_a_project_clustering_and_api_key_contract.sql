-- Stage A legacy API key policy fingerprint clustering and Contract cutover.
-- Groups pre-project API keys by their policy fingerprint
-- `(allow_all_models, sorted(api_key_models), effective history_recall)`:
--   * Keys matching the default unrestricted policy remain in the Default Project.
--   * Non-default keys with identical fingerprints are grouped into a single
--     migrated Project (`<key name>` for single-key groups, `Migrated Project #N`
--     for multi-key or blank-name groups, deduplicated iteratively against
--     existing and previously assigned Project names).
--   * Partial or empty legacy `transparent_injections` never emit
--     `override { enabled: false }` overrides so previously allowed explicit
--     and MCP capability calls are never tightened.
-- After backfilling `api_keys.project_id`, drops `api_key_models` and legacy
-- `api_keys` policy columns.

DO $$
DECLARE
    v_default_project_id TEXT;
    v_group RECORD;
    v_group_seq INTEGER := 0;
    v_multi_seq INTEGER := 0;
    v_project_id TEXT;
    v_base_name TEXT;
    v_candidate_name TEXT;
    v_suffix INTEGER;
BEGIN
    SELECT id INTO v_default_project_id
    FROM projects
    WHERE is_default = TRUE
    LIMIT 1;

    IF v_default_project_id IS NOT NULL THEN
        FOR v_group IN
            WITH key_models AS (
                SELECT
                    akm.api_key_id,
                    COALESCE(
                        jsonb_agg(akm.model_id ORDER BY akm.model_id),
                        '[]'::jsonb
                    ) AS sorted_models
                FROM (
                    SELECT DISTINCT api_key_id, model_id
                    FROM api_key_models
                ) akm
                GROUP BY akm.api_key_id
            ),
            key_flags AS (
                SELECT
                    k.id AS api_key_id,
                    k.name AS api_key_name,
                    k.created_at AS created_at,
                    k.allow_all_models AS allow_all_models,
                    CASE
                        WHEN k.allow_all_models THEN '[]'::jsonb
                        ELSE COALESCE(km.sorted_models, '[]'::jsonb)
                    END AS sorted_models,
                    (k.transparent_injection_enabled AND k.transparent_injections ? 'history_recall') AS has_hr
                FROM api_keys k
                LEFT JOIN key_models km ON km.api_key_id = k.id
                WHERE k.project_id = v_default_project_id
            ),
            key_overrides AS (
                SELECT
                    api_key_id,
                    api_key_name,
                    created_at,
                    allow_all_models,
                    sorted_models,
                    CASE
                        WHEN has_hr THEN jsonb_build_object(
                            'history_recall',
                            jsonb_build_object('mode', 'override', 'config', jsonb_build_object('enabled', true))
                        )
                        ELSE '{}'::jsonb
                    END AS feature_overrides_json
                FROM key_flags
            )
            SELECT
                allow_all_models,
                sorted_models,
                feature_overrides_json,
                COUNT(*)::INTEGER AS key_count,
                MIN(created_at) AS first_created_at,
                MIN(api_key_id) AS rep_key_id,
                MIN(api_key_name) AS single_key_name,
                array_agg(api_key_id ORDER BY api_key_id) AS key_ids
            FROM key_overrides
            WHERE NOT (allow_all_models AND feature_overrides_json = '{}'::jsonb)
            GROUP BY allow_all_models, sorted_models, feature_overrides_json
            ORDER BY MIN(created_at) ASC, MIN(api_key_id) ASC
        LOOP
            v_group_seq := v_group_seq + 1;
            v_project_id := 'migrated-stage-a-' || v_group_seq;

            IF v_group.key_count = 1 AND length(btrim(v_group.single_key_name)) > 0 THEN
                v_base_name := btrim(v_group.single_key_name);
            ELSE
                v_multi_seq := v_multi_seq + 1;
                v_base_name := 'Migrated Project #' || v_multi_seq;
            END IF;

            v_candidate_name := v_base_name;
            v_suffix := 1;
            WHILE EXISTS (
                SELECT 1 FROM projects WHERE lower(name) = lower(v_candidate_name)
            ) LOOP
                v_suffix := v_suffix + 1;
                v_candidate_name := v_base_name || ' (' || v_suffix || ')';
            END LOOP;

            INSERT INTO projects (
                id,
                name,
                description,
                is_default,
                is_enabled,
                allow_all_models,
                feature_overrides_json
            ) VALUES (
                v_project_id,
                v_candidate_name,
                '',
                FALSE,
                TRUE,
                v_group.allow_all_models,
                v_group.feature_overrides_json
            );

            IF NOT v_group.allow_all_models THEN
                INSERT INTO project_models (project_id, model_id)
                SELECT v_project_id, akm.model_id
                FROM api_key_models akm
                WHERE akm.api_key_id = v_group.rep_key_id
                ON CONFLICT (project_id, model_id) DO NOTHING;
            END IF;

            UPDATE api_keys
            SET project_id = v_project_id
            WHERE id = ANY(v_group.key_ids);
        END LOOP;
    END IF;
END $$;

-- Contract cutover: remove legacy API key policy table and columns.
DROP TABLE api_key_models;

ALTER TABLE api_keys DROP COLUMN mcp_access_enabled;
ALTER TABLE api_keys DROP COLUMN transparent_injections;
ALTER TABLE api_keys DROP COLUMN allow_all_models;
