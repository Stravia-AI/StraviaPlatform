-- 0106 的用途 CHECK 无法原地修改。迁移连接关闭外键并在升级前后审计；
-- 仅切表期间禁止 RENAME 改写仍按原表名引用的视图、触发器和外键。
-- 先复制原始行，再恢复索引与触发器，避免对历史尝试重放消费和统计。
PRAGMA legacy_alter_table = ON;

CREATE TABLE models_new (
    id                     TEXT PRIMARY KEY,
    model_id               TEXT NOT NULL,
    balance                TEXT NOT NULL DEFAULT 'traffic_equalization',
    is_enabled             INTEGER NOT NULL DEFAULT 1,
    priority               INTEGER DEFAULT 0,
    created_at             TEXT NOT NULL DEFAULT (datetime('now')),
    display_name           TEXT,
    default_thinking_level TEXT,
    billing_json           TEXT
        CHECK (
            billing_json IS NULL
            OR CASE WHEN json_valid(billing_json) THEN json_type(billing_json) = 'object' ELSE 0 END
        ),
    purpose                TEXT
        CHECK (purpose IS NULL OR purpose IN ('inference', 'image_generation', 'web_search', 'audio_speech', 'audio_transcription', 'embedding', 'rerank'))
);

INSERT INTO models_new (
    rowid, id, model_id, balance, is_enabled, priority, created_at, display_name,
    default_thinking_level, billing_json, purpose
)
SELECT
    rowid, id, model_id, balance, is_enabled, priority, created_at, display_name,
    default_thinking_level, billing_json, purpose
FROM models;

DROP TABLE models;
ALTER TABLE models_new RENAME TO models;

CREATE TABLE model_turn_observations_new (
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL REFERENCES inference_run_observations(id) ON DELETE CASCADE,
    interaction_id TEXT NOT NULL REFERENCES interaction_observations(id) ON DELETE CASCADE,
    route_id TEXT NOT NULL,
    model_display_name TEXT,
    api_key_id TEXT,
    api_key_name TEXT,
    status TEXT NOT NULL,
    started_at INTEGER NOT NULL,
    finished_at INTEGER,
    last_event_sequence INTEGER NOT NULL,
    estimated_input_tokens INTEGER
        CHECK (estimated_input_tokens IS NULL OR
               (typeof(estimated_input_tokens) = 'integer' AND estimated_input_tokens >= 0)),
    route_purpose TEXT
        CHECK (route_purpose IS NULL OR route_purpose IN ('inference', 'image_generation', 'web_search', 'audio_speech', 'audio_transcription', 'embedding', 'rerank')),
    project_id TEXT,
    project_name TEXT
);

INSERT INTO model_turn_observations_new (
    rowid, id, run_id, interaction_id, route_id, model_display_name, api_key_id, api_key_name,
    status, started_at, finished_at, last_event_sequence, estimated_input_tokens, route_purpose,
    project_id, project_name
)
SELECT
    rowid, id, run_id, interaction_id, route_id, model_display_name, api_key_id, api_key_name,
    status, started_at, finished_at, last_event_sequence, estimated_input_tokens, route_purpose,
    project_id, project_name
FROM model_turn_observations;

DROP TABLE model_turn_observations;
ALTER TABLE model_turn_observations_new RENAME TO model_turn_observations;

CREATE TABLE target_attempt_observations_new (
    id                  TEXT PRIMARY KEY,
    model_turn_id       TEXT NOT NULL REFERENCES model_turn_observations(id) ON DELETE CASCADE,
    run_id              TEXT NOT NULL REFERENCES inference_run_observations(id) ON DELETE CASCADE,
    interaction_id      TEXT NOT NULL REFERENCES interaction_observations(id) ON DELETE CASCADE,
    target_id           TEXT NOT NULL,
    backend_kind        TEXT NOT NULL DEFAULT 'provider' CHECK (backend_kind IN ('provider', 'worker')),
    provider_id         TEXT,
    provider_name       TEXT,
    worker_id           TEXT,
    worker_name         TEXT,
    engine_id           TEXT,
    upstream_model      TEXT NOT NULL,
    protocol            TEXT NOT NULL,
    status              TEXT NOT NULL,
    status_code         INTEGER,
    error_code          TEXT,
    started_at          INTEGER NOT NULL,
    finished_at         INTEGER,
    duration_ms         INTEGER,
    first_token_ms      INTEGER,
    input_tokens        INTEGER,
    output_tokens       INTEGER,
    cache_read_tokens   INTEGER,
    cache_write_tokens  INTEGER,
    reasoning_tokens    INTEGER,
    image_count         INTEGER CHECK (image_count IS NULL OR image_count >= 0),
    input_characters    INTEGER CHECK (input_characters IS NULL OR input_characters >= 0),
    audio_duration_ms   INTEGER CHECK (audio_duration_ms IS NULL OR audio_duration_ms >= 0),
    usage_recorded      INTEGER NOT NULL DEFAULT 0,
    last_event_sequence INTEGER NOT NULL,
    error_source        TEXT,
    error_message       TEXT,
    upstream_error_code TEXT,
    cost_basis          TEXT,
    cost_usd_nanos      INTEGER,
    cost_custom_nanos   INTEGER,
    billing_state       TEXT,
    billing_usd_nanos   INTEGER,
    billing_custom_nanos INTEGER,
    route_purpose TEXT
        CHECK (route_purpose IS NULL OR route_purpose IN ('inference', 'image_generation', 'web_search', 'audio_speech', 'audio_transcription', 'embedding', 'rerank')),
    project_id TEXT,
    CHECK (
        (
            backend_kind = 'provider'
            AND provider_id IS NOT NULL
            AND provider_name IS NOT NULL
            AND worker_id IS NULL
            AND worker_name IS NULL
            AND engine_id IS NULL
        )
        OR (
            backend_kind = 'worker'
            AND provider_id IS NULL
            AND provider_name IS NULL
            AND worker_id IS NOT NULL AND length(trim(worker_id)) > 0
            AND worker_name IS NOT NULL AND length(trim(worker_name)) > 0
            AND engine_id IS NOT NULL AND length(trim(engine_id)) > 0
        )
    )
);

INSERT INTO target_attempt_observations_new (
    rowid, id, model_turn_id, run_id, interaction_id, target_id, backend_kind, provider_id,
    provider_name, worker_id, worker_name, engine_id, upstream_model, protocol, status,
    status_code, error_code, started_at, finished_at, duration_ms, first_token_ms, input_tokens,
    output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, image_count,
    input_characters, audio_duration_ms, usage_recorded, last_event_sequence, error_source,
    error_message, upstream_error_code, cost_basis, cost_usd_nanos, cost_custom_nanos,
    billing_state, billing_usd_nanos, billing_custom_nanos, route_purpose, project_id
)
SELECT
    rowid, id, model_turn_id, run_id, interaction_id, target_id, backend_kind, provider_id,
    provider_name, worker_id, worker_name, engine_id, upstream_model, protocol, status,
    status_code, error_code, started_at, finished_at, duration_ms, first_token_ms, input_tokens,
    output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, image_count,
    input_characters, audio_duration_ms, usage_recorded, last_event_sequence, error_source,
    error_message, upstream_error_code, cost_basis, cost_usd_nanos, cost_custom_nanos,
    billing_state, billing_usd_nanos, billing_custom_nanos, route_purpose, project_id
FROM target_attempt_observations;

DROP TABLE target_attempt_observations;
ALTER TABLE target_attempt_observations_new RENAME TO target_attempt_observations;

PRAGMA legacy_alter_table = OFF;

-- 恢复路由唯一性及观测查询索引。
CREATE INDEX model_turns_interaction_idx ON model_turn_observations(interaction_id, started_at, id);

CREATE INDEX model_turns_run_status_idx ON model_turn_observations(run_id, status);

CREATE UNIQUE INDEX idx_models_route_id ON models(model_id);

CREATE INDEX target_attempts_analytics_idx
    ON target_attempt_observations(started_at, provider_id, upstream_model, target_id, status);

CREATE INDEX target_attempts_interaction_idx
    ON target_attempt_observations(interaction_id);

CREATE INDEX target_attempts_run_status_idx
    ON target_attempt_observations(run_id, status);

CREATE INDEX target_attempts_turn_idx
    ON target_attempt_observations(model_turn_id, started_at, id);

CREATE INDEX target_attempts_upstream_error_window_idx
    ON target_attempt_observations (started_at DESC, id)
    WHERE status='failed' AND error_source='upstream';

CREATE INDEX idx_target_attempts_worker_started
    ON target_attempt_observations (worker_id, started_at DESC)
    WHERE backend_kind = 'worker';

CREATE INDEX idx_model_turn_observations_project_id ON model_turn_observations (project_id);

-- 按 0106 的创建顺序恢复原有触发器，仅扩展 models 的用途校验。
CREATE TRIGGER models_contract_insert BEFORE INSERT ON models
WHEN NEW.balance NOT IN ('traffic_equalization', 'latency_preference')
    OR (NEW.default_thinking_level IS NOT NULL AND NEW.default_thinking_level NOT IN ('off', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'))
    OR typeof(NEW.is_enabled) <> 'integer' OR NEW.is_enabled NOT IN (0, 1)
    OR (NEW.purpose IS NOT NULL AND (typeof(NEW.purpose) <> 'text' OR NEW.purpose NOT IN ('inference', 'image_generation', 'web_search', 'audio_speech', 'audio_transcription', 'embedding', 'rerank')))
BEGIN SELECT RAISE(ABORT, 'invalid Route configuration'); END;

CREATE TRIGGER models_contract_update BEFORE UPDATE ON models
WHEN NEW.balance NOT IN ('traffic_equalization', 'latency_preference')
    OR (NEW.default_thinking_level IS NOT NULL AND NEW.default_thinking_level NOT IN ('off', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'))
    OR typeof(NEW.is_enabled) <> 'integer' OR NEW.is_enabled NOT IN (0, 1)
    OR (NEW.purpose IS NOT NULL AND (typeof(NEW.purpose) <> 'text' OR NEW.purpose NOT IN ('inference', 'image_generation', 'web_search', 'audio_speech', 'audio_transcription', 'embedding', 'rerank')))
BEGIN SELECT RAISE(ABORT, 'invalid Route configuration'); END;

CREATE TRIGGER target_attempt_observations_boolean_insert BEFORE INSERT ON target_attempt_observations
WHEN (typeof(NEW.usage_recorded) <> 'integer' OR NEW.usage_recorded NOT IN (0, 1))
BEGIN SELECT RAISE(ABORT, 'invalid boolean value'); END;

CREATE TRIGGER target_attempt_observations_boolean_update BEFORE UPDATE ON target_attempt_observations
WHEN (typeof(NEW.usage_recorded) <> 'integer' OR NEW.usage_recorded NOT IN (0, 1))
BEGIN SELECT RAISE(ABORT, 'invalid boolean value'); END;

CREATE TRIGGER api_key_spend_credit_insert AFTER INSERT ON target_attempt_observations
WHEN NEW.billing_state = 'charged'
BEGIN
    INSERT INTO api_key_spend (
        api_key_id,
        spent_custom_nanos,
        spent_usd_unconverted_nanos,
        reset_at,
        updated_at
    )
    SELECT
        t.api_key_id,
        CASE WHEN NEW.billing_custom_nanos IS NOT NULL THEN NEW.billing_custom_nanos ELSE 0 END,
        CASE WHEN NEW.billing_custom_nanos IS NULL THEN COALESCE(NEW.billing_usd_nanos, 0) ELSE 0 END,
        NULL,
        strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
    FROM model_turn_observations t
    WHERE t.id = NEW.model_turn_id
      AND t.api_key_id IS NOT NULL
      AND EXISTS (SELECT 1 FROM api_keys k WHERE k.id = t.api_key_id)
    ON CONFLICT(api_key_id) DO UPDATE SET
        spent_custom_nanos = api_key_spend.spent_custom_nanos + excluded.spent_custom_nanos,
        spent_usd_unconverted_nanos = api_key_spend.spent_usd_unconverted_nanos + excluded.spent_usd_unconverted_nanos,
        updated_at = excluded.updated_at;
END;

CREATE TRIGGER api_key_spend_credit_update AFTER UPDATE OF billing_state ON target_attempt_observations
WHEN NEW.billing_state = 'charged' AND OLD.billing_state IS NOT 'charged'
BEGIN
    INSERT INTO api_key_spend (
        api_key_id,
        spent_custom_nanos,
        spent_usd_unconverted_nanos,
        reset_at,
        updated_at
    )
    SELECT
        t.api_key_id,
        CASE WHEN NEW.billing_custom_nanos IS NOT NULL THEN NEW.billing_custom_nanos ELSE 0 END,
        CASE WHEN NEW.billing_custom_nanos IS NULL THEN COALESCE(NEW.billing_usd_nanos, 0) ELSE 0 END,
        NULL,
        strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
    FROM model_turn_observations t
    WHERE t.id = NEW.model_turn_id
      AND t.api_key_id IS NOT NULL
      AND EXISTS (SELECT 1 FROM api_keys k WHERE k.id = t.api_key_id)
    ON CONFLICT(api_key_id) DO UPDATE SET
        spent_custom_nanos = api_key_spend.spent_custom_nanos + excluded.spent_custom_nanos,
        spent_usd_unconverted_nanos = api_key_spend.spent_usd_unconverted_nanos + excluded.spent_usd_unconverted_nanos,
        updated_at = excluded.updated_at;
END;

CREATE TRIGGER stats_usage_turn_reclaim AFTER DELETE ON model_turn_observations
BEGIN
    DELETE FROM stats_usage_checkpoints
    WHERE source_kind = 'turn' AND source_id = OLD.id;
END;

CREATE TRIGGER stats_usage_attempt_reclaim AFTER DELETE ON target_attempt_observations
BEGIN
    DELETE FROM stats_usage_checkpoints
    WHERE source_kind = 'attempt' AND source_id = OLD.id;
END;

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

CREATE TRIGGER stats_model_breakdown_turn_insert
AFTER INSERT ON model_turn_observations
WHEN ((NEW.api_key_id IS NOT NULL AND NEW.api_key_id <> '') OR (NEW.project_id IS NOT NULL AND NEW.project_id <> '')) AND NEW.route_id <> ''
BEGIN
    INSERT INTO stats_model_facts (
        source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
        backend_kind, backend_id, api_key_id, project_id, backend_requests, subject_requests,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    )
    SELECT source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
        MAX(CASE WHEN filter_scope IN ('provider','worker') THEN filter_scope END),
        MAX(CASE WHEN filter_scope IN ('provider','worker') THEN filter_id END),
        MAX(CASE WHEN filter_scope = 'api_key' THEN filter_id END),
        MAX(CASE WHEN filter_scope = 'project' THEN filter_id END),
        MAX(CASE WHEN filter_scope IN ('provider','worker') THEN request_count END),
        MAX(CASE WHEN filter_scope IN ('api_key','project') THEN request_count END),
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    FROM stats_model_breakdown_turn_source WHERE source_id = NEW.id
    GROUP BY source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known;
END;

CREATE TRIGGER stats_model_breakdown_turn_update
AFTER UPDATE OF id, route_id, model_display_name, api_key_id, project_id, started_at ON model_turn_observations
WHEN OLD.id IS NOT NEW.id
  OR OLD.route_id IS NOT NEW.route_id
  OR OLD.model_display_name IS NOT NEW.model_display_name
  OR OLD.api_key_id IS NOT NEW.api_key_id
  OR OLD.project_id IS NOT NEW.project_id
  OR OLD.started_at IS NOT NEW.started_at
BEGIN
    -- 修订只冲回已经合并的旧贡献；新事实由后台或回收路径合并。
    UPDATE stats_model_breakdown_archive SET
        request_count = stats_model_breakdown_archive.request_count - r.request_count,
        input_tokens_sum = stats_model_breakdown_archive.input_tokens_sum - r.input_tokens_sum,
        input_tokens_known = stats_model_breakdown_archive.input_tokens_known - r.input_tokens_known,
        output_tokens_sum = stats_model_breakdown_archive.output_tokens_sum - r.output_tokens_sum,
        output_tokens_known = stats_model_breakdown_archive.output_tokens_known - r.output_tokens_known,
        cache_read_tokens_sum = stats_model_breakdown_archive.cache_read_tokens_sum - r.cache_read_tokens_sum,
        cache_read_tokens_known = stats_model_breakdown_archive.cache_read_tokens_known - r.cache_read_tokens_known,
        cache_write_tokens_sum = stats_model_breakdown_archive.cache_write_tokens_sum - r.cache_write_tokens_sum,
        cache_write_tokens_known = stats_model_breakdown_archive.cache_write_tokens_known - r.cache_write_tokens_known
    FROM stats_model_live AS r
    WHERE r.folded AND r.source_kind = 'turn' AND r.source_id = OLD.id
        AND (stats_model_breakdown_archive.filter_scope, stats_model_breakdown_archive.filter_id, stats_model_breakdown_archive.model_kind, stats_model_breakdown_archive.bucket_start, stats_model_breakdown_archive.provider_id, stats_model_breakdown_archive.model_key)
          = (r.filter_scope, r.filter_id, r.model_kind, r.bucket_start, r.provider_id, r.model_key);
    DELETE FROM stats_model_breakdown_archive
    WHERE request_count = 0 AND input_tokens_known = 0 AND output_tokens_known = 0
      AND cache_read_tokens_known = 0 AND cache_write_tokens_known = 0
      AND (filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) IN (
          SELECT filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key
          FROM stats_model_live WHERE folded AND source_kind = 'turn' AND source_id = OLD.id
      );
    DELETE FROM stats_model_facts WHERE source_kind = 'turn' AND source_id = OLD.id;
    INSERT INTO stats_model_facts (
        source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
        backend_kind, backend_id, api_key_id, project_id, backend_requests, subject_requests,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    )
    SELECT source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
        MAX(CASE WHEN filter_scope IN ('provider','worker') THEN filter_scope END),
        MAX(CASE WHEN filter_scope IN ('provider','worker') THEN filter_id END),
        MAX(CASE WHEN filter_scope = 'api_key' THEN filter_id END),
        MAX(CASE WHEN filter_scope = 'project' THEN filter_id END),
        MAX(CASE WHEN filter_scope IN ('provider','worker') THEN request_count END),
        MAX(CASE WHEN filter_scope IN ('api_key','project') THEN request_count END),
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    FROM stats_model_breakdown_turn_source WHERE source_id = NEW.id
    GROUP BY source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known;
END;

CREATE TRIGGER stats_model_breakdown_turn_reclaim
AFTER DELETE ON model_turn_observations
BEGIN
    INSERT INTO stats_model_breakdown_archive (
        filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key, label, request_count,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    )
    SELECT filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key, label, request_count,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    FROM stats_model_live WHERE NOT folded AND source_kind = 'turn' AND source_id = OLD.id
    ON CONFLICT (filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) DO UPDATE SET
        label = MAX(stats_model_breakdown_archive.label, excluded.label),
        request_count = stats_model_breakdown_archive.request_count + excluded.request_count,
        input_tokens_sum = stats_model_breakdown_archive.input_tokens_sum + excluded.input_tokens_sum,
        input_tokens_known = stats_model_breakdown_archive.input_tokens_known + excluded.input_tokens_known,
        output_tokens_sum = stats_model_breakdown_archive.output_tokens_sum + excluded.output_tokens_sum,
        output_tokens_known = stats_model_breakdown_archive.output_tokens_known + excluded.output_tokens_known,
        cache_read_tokens_sum = stats_model_breakdown_archive.cache_read_tokens_sum + excluded.cache_read_tokens_sum,
        cache_read_tokens_known = stats_model_breakdown_archive.cache_read_tokens_known + excluded.cache_read_tokens_known,
        cache_write_tokens_sum = stats_model_breakdown_archive.cache_write_tokens_sum + excluded.cache_write_tokens_sum,
        cache_write_tokens_known = stats_model_breakdown_archive.cache_write_tokens_known + excluded.cache_write_tokens_known;
    DELETE FROM stats_model_facts WHERE source_kind = 'turn' AND source_id = OLD.id;
END;

CREATE TRIGGER stats_model_breakdown_attempt_insert
AFTER INSERT ON target_attempt_observations
WHEN NEW.status = 'completed' OR (NEW.status = 'failed' AND NEW.error_source = 'upstream')
BEGIN
    INSERT INTO stats_model_facts (
        source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
        backend_kind, backend_id, api_key_id, project_id, backend_requests, subject_requests,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    )
    SELECT source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
        MAX(CASE WHEN filter_scope IN ('provider','worker') THEN filter_scope END),
        MAX(CASE WHEN filter_scope IN ('provider','worker') THEN filter_id END),
        MAX(CASE WHEN filter_scope = 'api_key' THEN filter_id END),
        MAX(CASE WHEN filter_scope = 'project' THEN filter_id END),
        MAX(CASE WHEN filter_scope IN ('provider','worker') THEN request_count END),
        MAX(CASE WHEN filter_scope IN ('api_key','project') THEN request_count END),
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    FROM stats_model_breakdown_attempt_source WHERE source_id = NEW.id
    GROUP BY source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known;
END;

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
    -- 修订只冲回已经合并的旧贡献；新事实由后台或回收路径合并。
    UPDATE stats_model_breakdown_archive SET
        request_count = stats_model_breakdown_archive.request_count - r.request_count,
        input_tokens_sum = stats_model_breakdown_archive.input_tokens_sum - r.input_tokens_sum,
        input_tokens_known = stats_model_breakdown_archive.input_tokens_known - r.input_tokens_known,
        output_tokens_sum = stats_model_breakdown_archive.output_tokens_sum - r.output_tokens_sum,
        output_tokens_known = stats_model_breakdown_archive.output_tokens_known - r.output_tokens_known,
        cache_read_tokens_sum = stats_model_breakdown_archive.cache_read_tokens_sum - r.cache_read_tokens_sum,
        cache_read_tokens_known = stats_model_breakdown_archive.cache_read_tokens_known - r.cache_read_tokens_known,
        cache_write_tokens_sum = stats_model_breakdown_archive.cache_write_tokens_sum - r.cache_write_tokens_sum,
        cache_write_tokens_known = stats_model_breakdown_archive.cache_write_tokens_known - r.cache_write_tokens_known
    FROM stats_model_live AS r
    WHERE r.folded AND r.source_kind = 'attempt' AND r.source_id = OLD.id
        AND (stats_model_breakdown_archive.filter_scope, stats_model_breakdown_archive.filter_id, stats_model_breakdown_archive.model_kind, stats_model_breakdown_archive.bucket_start, stats_model_breakdown_archive.provider_id, stats_model_breakdown_archive.model_key)
          = (r.filter_scope, r.filter_id, r.model_kind, r.bucket_start, r.provider_id, r.model_key);
    DELETE FROM stats_model_breakdown_archive
    WHERE request_count = 0 AND input_tokens_known = 0 AND output_tokens_known = 0
      AND cache_read_tokens_known = 0 AND cache_write_tokens_known = 0
      AND (filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) IN (
          SELECT filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key
          FROM stats_model_live WHERE folded AND source_kind = 'attempt' AND source_id = OLD.id
      );
    DELETE FROM stats_model_facts WHERE source_kind = 'attempt' AND source_id = OLD.id;
    INSERT INTO stats_model_facts (
        source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
        backend_kind, backend_id, api_key_id, project_id, backend_requests, subject_requests,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    )
    SELECT source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
        MAX(CASE WHEN filter_scope IN ('provider','worker') THEN filter_scope END),
        MAX(CASE WHEN filter_scope IN ('provider','worker') THEN filter_id END),
        MAX(CASE WHEN filter_scope = 'api_key' THEN filter_id END),
        MAX(CASE WHEN filter_scope = 'project' THEN filter_id END),
        MAX(CASE WHEN filter_scope IN ('provider','worker') THEN request_count END),
        MAX(CASE WHEN filter_scope IN ('api_key','project') THEN request_count END),
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    FROM stats_model_breakdown_attempt_source WHERE source_id = NEW.id
    GROUP BY source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known;
END;

CREATE TRIGGER stats_model_breakdown_attempt_reclaim
AFTER DELETE ON target_attempt_observations
BEGIN
    INSERT INTO stats_model_breakdown_archive (
        filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key, label, request_count,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    )
    SELECT filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key, label, request_count,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    FROM stats_model_live WHERE NOT folded AND source_kind = 'attempt' AND source_id = OLD.id
    ON CONFLICT (filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) DO UPDATE SET
        label = MAX(stats_model_breakdown_archive.label, excluded.label),
        request_count = stats_model_breakdown_archive.request_count + excluded.request_count,
        input_tokens_sum = stats_model_breakdown_archive.input_tokens_sum + excluded.input_tokens_sum,
        input_tokens_known = stats_model_breakdown_archive.input_tokens_known + excluded.input_tokens_known,
        output_tokens_sum = stats_model_breakdown_archive.output_tokens_sum + excluded.output_tokens_sum,
        output_tokens_known = stats_model_breakdown_archive.output_tokens_known + excluded.output_tokens_known,
        cache_read_tokens_sum = stats_model_breakdown_archive.cache_read_tokens_sum + excluded.cache_read_tokens_sum,
        cache_read_tokens_known = stats_model_breakdown_archive.cache_read_tokens_known + excluded.cache_read_tokens_known,
        cache_write_tokens_sum = stats_model_breakdown_archive.cache_write_tokens_sum + excluded.cache_write_tokens_sum,
        cache_write_tokens_known = stats_model_breakdown_archive.cache_write_tokens_known + excluded.cache_write_tokens_known;
    DELETE FROM stats_model_facts WHERE source_kind = 'attempt' AND source_id = OLD.id;
END;

CREATE TRIGGER stats_usage_batch_turn_revision
BEFORE UPDATE OF id, route_id, route_purpose, model_display_name, api_key_id, api_key_name, project_id, project_name, started_at, finished_at ON model_turn_observations
WHEN EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
  AND ((OLD.id, OLD.route_id, OLD.route_purpose, OLD.model_display_name, OLD.api_key_id,
        OLD.api_key_name, OLD.project_id, OLD.project_name, OLD.started_at)
      IS NOT (NEW.id, NEW.route_id, NEW.route_purpose, NEW.model_display_name, NEW.api_key_id,
        NEW.api_key_name, NEW.project_id, NEW.project_name, NEW.started_at)
      OR (OLD.finished_at IS NOT NULL AND NEW.finished_at IS NOT OLD.finished_at))
BEGIN
    DELETE FROM stats_usage_batch WHERE id = 1;
    INSERT INTO stats_usage_batch (id, immediate) VALUES (1, 1);
END;

CREATE TRIGGER stats_usage_batch_retry
BEFORE INSERT ON target_attempt_observations
WHEN EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
  AND (EXISTS (SELECT 1 FROM target_attempt_observations WHERE run_id = NEW.run_id)
    -- 先中断再首试：待刷新的 Run 会从最终视图看到后端，不能同时登记首次后端贡献。
    OR EXISTS (SELECT 1 FROM stats_usage_batch_sources WHERE source_kind = 'run' AND source_id = NEW.run_id)
    OR (NOT EXISTS (
          SELECT 1 FROM stats_usage_batch_sources WHERE source_kind = 'open_run' AND source_id = NEW.run_id
        ) AND NOT EXISTS (
          -- 准入可在更早的写批提交。首个上游尝试仍只有全局请求数需要继承。
          SELECT 1 FROM stats_usage_checkpoints c JOIN inference_run_observations r ON r.id = c.source_id
          WHERE c.source_kind = 'run' AND c.source_id = NEW.run_id AND r.finished_at IS NULL
          GROUP BY c.source_id HAVING COUNT(*) = 1 AND SUM(c.scope = 'global') = 1
        )))
BEGIN
    DELETE FROM stats_usage_batch WHERE id = 1;
    INSERT INTO stats_usage_batch (id, immediate) VALUES (1, 1);
END;

CREATE TRIGGER stats_usage_batch_attempt_revision
BEFORE UPDATE OF id, model_turn_id, run_id, project_id, backend_kind, provider_id, provider_name, worker_id, worker_name, engine_id, route_purpose, status, error_source, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, first_token_ms, duration_ms, image_count, input_characters, audio_duration_ms, cost_basis, cost_usd_nanos, cost_custom_nanos, billing_state, billing_usd_nanos, billing_custom_nanos ON target_attempt_observations
WHEN EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
  AND ((OLD.id, OLD.model_turn_id, OLD.run_id, OLD.project_id, OLD.backend_kind,
        OLD.provider_id, OLD.provider_name, OLD.worker_id, OLD.worker_name, OLD.route_purpose)
      IS NOT (NEW.id, NEW.model_turn_id, NEW.run_id, NEW.project_id, NEW.backend_kind,
        NEW.provider_id, NEW.provider_name, NEW.worker_id, NEW.worker_name, NEW.route_purpose)
      OR EXISTS (SELECT 1 FROM inference_run_observations WHERE id = NEW.run_id AND finished_at IS NOT NULL)
      OR (NOT EXISTS (
            SELECT 1 FROM stats_usage_batch_sources WHERE source_kind = 'open_run' AND source_id = NEW.run_id
          ) AND NOT EXISTS (
            SELECT 1 FROM stats_usage_batch_sources WHERE source_kind = 'backend' AND source_id = NEW.id
          ) AND NOT EXISTS (
            SELECT 1 FROM stats_usage_checkpoints
            WHERE source_kind = 'run' AND source_id = NEW.run_id
            GROUP BY source_id
            HAVING COUNT(*) = 2 AND SUM(scope = 'global') = 1
               AND SUM((scope, identity, label) IS (NEW.backend_kind, COALESCE(NEW.provider_id, NEW.worker_id),
                   COALESCE(NULLIF(COALESCE(NEW.provider_name, NEW.worker_name), ''), NEW.provider_id, NEW.worker_id))) = 1
          ))
      OR ((OLD.status <> 'running' OR OLD.duration_ms IS NOT NULL
        OR OLD.cost_usd_nanos IS NOT NULL OR OLD.cost_custom_nanos IS NOT NULL
        OR OLD.billing_state IN ('charged', 'unknown')) AND NEW.status = 'running')
      -- 重复修订可能改回已结算值。即使净差额为零，仍须保留中间的标签写入顺序。
      OR EXISTS (
            SELECT 1 FROM stats_usage_batch_sources WHERE source_kind = 'attempt' AND source_id = NEW.id
          ))
BEGIN
    DELETE FROM stats_usage_batch WHERE id = 1;
    INSERT INTO stats_usage_batch (id, immediate) VALUES (1, 1);
END;

CREATE TRIGGER stats_usage_turn_insert
AFTER INSERT ON model_turn_observations
WHEN NOT EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
BEGIN
    INSERT INTO stats_usage_batch_apply (source_kind, source_id) VALUES ('turn', NEW.id);
END;

CREATE TRIGGER stats_usage_batch_turn_insert
AFTER INSERT ON model_turn_observations
WHEN EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
BEGIN
    INSERT INTO stats_usage_batch_sources (source_kind, source_id) VALUES ('turn', NEW.id);
END;

CREATE TRIGGER stats_usage_turn_update
AFTER UPDATE OF id, route_id, route_purpose, model_display_name, api_key_id, api_key_name, project_id, project_name, started_at, finished_at ON model_turn_observations
WHEN (OLD.id IS NOT NEW.id
    OR OLD.route_id IS NOT NEW.route_id
    OR OLD.route_purpose IS NOT NEW.route_purpose
    OR OLD.model_display_name IS NOT NEW.model_display_name
    OR OLD.api_key_id IS NOT NEW.api_key_id
    OR OLD.api_key_name IS NOT NEW.api_key_name
    OR OLD.project_id IS NOT NEW.project_id
    OR OLD.project_name IS NOT NEW.project_name
    OR OLD.started_at IS NOT NEW.started_at
    OR OLD.finished_at IS NOT NEW.finished_at
) AND NOT EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
BEGIN
    DELETE FROM stats_usage_checkpoints
    WHERE source_kind = 'turn' AND source_id = NEW.id
      AND (OLD.id, OLD.route_id, OLD.api_key_id, OLD.project_id, OLD.started_at)
          IS NOT (NEW.id, NEW.route_id, NEW.api_key_id, NEW.project_id, NEW.started_at)
      AND (scope, identity, bucket_start) NOT IN (
          SELECT scope, identity, bucket_start FROM stats_usage_turn_source WHERE source_id = NEW.id
      );
    INSERT INTO stats_usage_batch_apply (source_kind, source_id) VALUES ('turn', NEW.id);
    INSERT INTO stats_usage_batch_apply (source_kind, source_id)
    SELECT 'attempt', id FROM target_attempt_observations
    WHERE model_turn_id = NEW.id AND (OLD.route_id IS NOT NEW.route_id OR OLD.route_purpose IS NOT NEW.route_purpose);
END;

CREATE TRIGGER stats_usage_batch_turn_update
AFTER UPDATE OF id, route_id, route_purpose, model_display_name, api_key_id, api_key_name, project_id, project_name, started_at, finished_at ON model_turn_observations
WHEN (OLD.id IS NOT NEW.id
    OR OLD.route_id IS NOT NEW.route_id
    OR OLD.route_purpose IS NOT NEW.route_purpose
    OR OLD.model_display_name IS NOT NEW.model_display_name
    OR OLD.api_key_id IS NOT NEW.api_key_id
    OR OLD.api_key_name IS NOT NEW.api_key_name
    OR OLD.project_id IS NOT NEW.project_id
    OR OLD.project_name IS NOT NEW.project_name
    OR OLD.started_at IS NOT NEW.started_at
    OR OLD.finished_at IS NOT NEW.finished_at
) AND EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
BEGIN
    DELETE FROM stats_usage_batch_sources WHERE source_kind = 'turn' AND source_id = NEW.id;
    INSERT INTO stats_usage_batch_sources (source_kind, source_id) VALUES ('turn', NEW.id);
END;

CREATE TRIGGER stats_usage_attempt_insert
AFTER INSERT ON target_attempt_observations
WHEN NOT EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
BEGIN
    INSERT INTO stats_usage_batch_apply (source_kind, source_id) VALUES ('attempt', NEW.id);
    INSERT INTO stats_usage_batch_apply (source_kind, source_id) VALUES ('run', NEW.run_id);
END;

CREATE TRIGGER stats_usage_batch_attempt_insert
AFTER INSERT ON target_attempt_observations
WHEN EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
BEGIN
    INSERT INTO stats_usage_batch_sources (source_kind, source_id)
    SELECT 'attempt', NEW.id WHERE (NEW.status <> 'running' OR NEW.duration_ms IS NOT NULL
        OR NEW.cost_usd_nanos IS NOT NULL OR NEW.cost_custom_nanos IS NOT NULL
        OR NEW.billing_state IN ('charged', 'unknown'));
    INSERT INTO stats_usage_batch_sources (source_kind, source_id) VALUES ('backend', NEW.id);
END;

CREATE TRIGGER stats_usage_attempt_update
AFTER UPDATE OF id, model_turn_id, run_id, project_id, backend_kind, provider_id, provider_name, worker_id, worker_name, engine_id, route_purpose, status, error_source, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, first_token_ms, duration_ms, image_count, input_characters, audio_duration_ms, cost_basis, cost_usd_nanos, cost_custom_nanos, billing_state, billing_usd_nanos, billing_custom_nanos ON target_attempt_observations
WHEN (OLD.id IS NOT NEW.id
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
) AND NOT EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
BEGIN
    DELETE FROM stats_usage_checkpoints
    WHERE source_kind = 'attempt' AND source_id = NEW.id
      AND (scope, identity, bucket_start) NOT IN (
        SELECT s.scope, s.identity, s.bucket_start FROM stats_usage_attempt_source AS s WHERE s.source_id = NEW.id
      );
    INSERT INTO stats_usage_batch_apply (source_kind, source_id) VALUES ('attempt', NEW.id);
    -- 未收尾且后端未变时，只要全局和此后端两条 Run 贡献完整，就没有待核对的
    -- 恢复证据、去重或名称。多后端、已清理的兄弟尝试、迟到修订仍按 Run 核对。
    INSERT INTO stats_usage_batch_apply (source_kind, source_id)
    SELECT 'run', NEW.run_id WHERE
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
        );
END;

CREATE TRIGGER stats_usage_batch_attempt_update
AFTER UPDATE OF id, model_turn_id, run_id, project_id, backend_kind, provider_id, provider_name, worker_id, worker_name, engine_id, route_purpose, status, error_source, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, first_token_ms, duration_ms, image_count, input_characters, audio_duration_ms, cost_basis, cost_usd_nanos, cost_custom_nanos, billing_state, billing_usd_nanos, billing_custom_nanos ON target_attempt_observations
WHEN (OLD.id IS NOT NEW.id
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
) AND EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
BEGIN
    DELETE FROM stats_usage_batch_sources WHERE source_kind = 'attempt' AND source_id = NEW.id;
    INSERT INTO stats_usage_batch_sources (source_kind, source_id)
    SELECT 'attempt', NEW.id WHERE (NEW.status <> 'running' OR NEW.duration_ms IS NOT NULL
        OR NEW.cost_usd_nanos IS NOT NULL OR NEW.cost_custom_nanos IS NOT NULL
        OR NEW.billing_state IN ('charged', 'unknown'));
END;

CREATE TRIGGER user_spend_credit_insert AFTER INSERT ON target_attempt_observations
WHEN NEW.billing_state = 'charged'
BEGIN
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
END;

CREATE TRIGGER user_spend_credit_update AFTER UPDATE OF billing_state ON target_attempt_observations
WHEN NEW.billing_state = 'charged' AND OLD.billing_state IS NOT 'charged'
BEGIN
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
END;

CREATE TABLE worker_text_route_spaces (
    route_id TEXT PRIMARY KEY NOT NULL REFERENCES models(id) ON DELETE CASCADE,
    space_id TEXT NOT NULL CHECK (typeof(space_id) = 'text' AND length(trim(space_id)) > 0)
);
