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
-- `api_keys` policy columns, and rebuilds SQLite boolean check triggers.

CREATE TEMP TABLE _stage_a_key_fp AS
WITH default_project AS (
    SELECT id FROM projects WHERE is_default = 1 LIMIT 1
),
key_models AS (
    SELECT
        api_key_id,
        COALESCE(
            (
                SELECT json_group_array(model_id)
                FROM (
                    SELECT DISTINCT akm2.model_id
                    FROM api_key_models akm2
                    WHERE akm2.api_key_id = akm.api_key_id
                    ORDER BY akm2.model_id
                )
            ),
            '[]'
        ) AS sorted_models
    FROM api_key_models akm
    GROUP BY api_key_id
),
key_flags AS (
    SELECT
        k.id AS api_key_id,
        k.name AS api_key_name,
        k.created_at AS created_at,
        k.allow_all_models AS allow_all_models,
        CASE
            WHEN k.allow_all_models = 1 THEN '[]'
            ELSE COALESCE(km.sorted_models, '[]')
        END AS sorted_models,
        CASE
            WHEN k.transparent_injection_enabled = 1 AND EXISTS (
                SELECT 1 FROM json_each(k.transparent_injections) WHERE value = 'history_recall'
            ) THEN 1 ELSE 0
        END AS has_hr
    FROM api_keys k
    LEFT JOIN key_models km ON km.api_key_id = k.id
    WHERE k.project_id = (SELECT id FROM default_project)
),
key_overrides AS (
    SELECT
        api_key_id,
        api_key_name,
        created_at,
        allow_all_models,
        sorted_models,
        CASE
            WHEN has_hr = 1 THEN '{"history_recall":{"mode":"override","config":{"enabled":true}}}'
            ELSE '{}'
        END AS feature_overrides_json
    FROM key_flags
)
SELECT
    api_key_id,
    api_key_name,
    created_at,
    allow_all_models,
    sorted_models,
    feature_overrides_json,
    CASE
        WHEN allow_all_models = 1 AND feature_overrides_json = '{}' THEN 1
        ELSE 0
    END AS matches_default
FROM key_overrides;

CREATE TEMP TABLE _stage_a_groups AS
WITH RECURSIVE raw_groups AS (
    SELECT
        allow_all_models,
        sorted_models,
        feature_overrides_json,
        COUNT(*) AS key_count,
        MIN(created_at) AS first_created_at,
        MIN(api_key_id) AS rep_key_id,
        MIN(api_key_name) AS single_key_name
    FROM _stage_a_key_fp
    WHERE matches_default = 0
    GROUP BY allow_all_models, sorted_models, feature_overrides_json
),
ordered_groups AS (
    SELECT
        ROW_NUMBER() OVER (ORDER BY first_created_at ASC, rep_key_id ASC) AS group_seq,
        CASE
            WHEN key_count = 1 AND length(trim(single_key_name)) > 0 THEN 0
            ELSE ROW_NUMBER() OVER (
                PARTITION BY CASE WHEN key_count = 1 AND length(trim(single_key_name)) > 0 THEN 0 ELSE 1 END
                ORDER BY first_created_at ASC, rep_key_id ASC
            )
        END AS fallback_seq,
        allow_all_models,
        sorted_models,
        feature_overrides_json,
        rep_key_id,
        single_key_name
    FROM raw_groups
),
named_groups AS (
    SELECT
        group_seq,
        'migrated-stage-a-' || group_seq AS project_id,
        CASE
            WHEN fallback_seq = 0 THEN trim(single_key_name)
            ELSE 'Migrated Project #' || fallback_seq
        END AS base_name,
        allow_all_models,
        sorted_models,
        feature_overrides_json,
        rep_key_id
    FROM ordered_groups
),
existing_names AS (
    SELECT COALESCE(
        (SELECT char(31) || group_concat(lower(name), char(31)) || char(31) FROM projects),
        char(31)
    ) AS used_names
),
dedup_walk(group_seq, suffix, base_name, candidate_name, used_names, is_taken) AS (
    SELECT
        ng.group_seq,
        1 AS suffix,
        ng.base_name,
        ng.base_name AS candidate_name,
        en.used_names,
        CASE
            WHEN instr(en.used_names, char(31) || lower(ng.base_name) || char(31)) > 0 THEN 1
            ELSE 0
        END AS is_taken
    FROM named_groups ng
    CROSS JOIN existing_names en
    WHERE ng.group_seq = 1

    UNION ALL

    SELECT
        CASE WHEN w.is_taken = 1 THEN w.group_seq ELSE next_ng.group_seq END AS group_seq,
        CASE WHEN w.is_taken = 1 THEN w.suffix + 1 ELSE 1 END AS suffix,
        CASE WHEN w.is_taken = 1 THEN w.base_name ELSE next_ng.base_name END AS base_name,
        CASE
            WHEN w.is_taken = 1 THEN w.base_name || ' (' || (w.suffix + 1) || ')'
            ELSE next_ng.base_name
        END AS candidate_name,
        CASE
            WHEN w.is_taken = 1 THEN w.used_names
            ELSE w.used_names || lower(w.candidate_name) || char(31)
        END AS used_names,
        CASE
            WHEN w.is_taken = 1 THEN
                CASE
                    WHEN instr(w.used_names, char(31) || lower(w.base_name || ' (' || (w.suffix + 1) || ')') || char(31)) > 0 THEN 1
                    ELSE 0
                END
            ELSE
                CASE
                    WHEN instr(w.used_names || lower(w.candidate_name) || char(31), char(31) || lower(next_ng.base_name) || char(31)) > 0 THEN 1
                    ELSE 0
                END
        END AS is_taken
    FROM dedup_walk w
    LEFT JOIN named_groups next_ng
      ON w.is_taken = 0
     AND next_ng.group_seq = w.group_seq + 1
    WHERE w.is_taken = 1 OR next_ng.group_seq IS NOT NULL
)
SELECT
    ng.project_id,
    w.candidate_name AS project_name,
    ng.allow_all_models,
    ng.sorted_models,
    ng.feature_overrides_json,
    ng.rep_key_id
FROM dedup_walk w
JOIN named_groups ng ON ng.group_seq = w.group_seq
WHERE w.is_taken = 0;

INSERT INTO projects (
    id,
    name,
    description,
    is_default,
    is_enabled,
    allow_all_models,
    feature_overrides_json
)
SELECT
    project_id,
    project_name,
    '',
    0,
    1,
    allow_all_models,
    feature_overrides_json
FROM _stage_a_groups;

INSERT OR IGNORE INTO project_models (project_id, model_id)
SELECT
    g.project_id,
    akm.model_id
FROM _stage_a_groups g
JOIN api_key_models akm ON akm.api_key_id = g.rep_key_id
WHERE g.allow_all_models = 0;

UPDATE api_keys
SET project_id = (
    SELECT g.project_id
    FROM _stage_a_key_fp fp
    JOIN _stage_a_groups g
      ON g.allow_all_models = fp.allow_all_models
     AND g.sorted_models = fp.sorted_models
     AND g.feature_overrides_json = fp.feature_overrides_json
    WHERE fp.api_key_id = api_keys.id
      AND fp.matches_default = 0
)
WHERE EXISTS (
    SELECT 1
    FROM _stage_a_key_fp fp
    WHERE fp.api_key_id = api_keys.id
      AND fp.matches_default = 0
);

DROP TABLE _stage_a_groups;
DROP TABLE _stage_a_key_fp;

-- Contract cutover: remove legacy API key policy table and columns, and
-- rebuild SQLite boolean check triggers on `api_keys`.
DROP TABLE api_key_models;

DROP TRIGGER IF EXISTS api_keys_boolean_insert;
DROP TRIGGER IF EXISTS api_keys_boolean_update;

ALTER TABLE api_keys DROP COLUMN mcp_access_enabled;
ALTER TABLE api_keys DROP COLUMN transparent_injections;
ALTER TABLE api_keys DROP COLUMN allow_all_models;

CREATE TRIGGER api_keys_boolean_insert BEFORE INSERT ON api_keys
WHEN (typeof(NEW.is_enabled) <> 'integer' OR NEW.is_enabled NOT IN (0, 1))
  OR (typeof(NEW.transparent_injection_enabled) <> 'integer' OR NEW.transparent_injection_enabled NOT IN (0, 1))
BEGIN SELECT RAISE(ABORT, 'invalid boolean value'); END;

CREATE TRIGGER api_keys_boolean_update BEFORE UPDATE ON api_keys
WHEN (typeof(NEW.is_enabled) <> 'integer' OR NEW.is_enabled NOT IN (0, 1))
  OR (typeof(NEW.transparent_injection_enabled) <> 'integer' OR NEW.transparent_injection_enabled NOT IN (0, 1))
BEGIN SELECT RAISE(ABORT, 'invalid boolean value'); END;
